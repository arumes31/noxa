//! Voice from microphone to speaker: the real server with its TURN relay and
//! PostgreSQL, and four complete clients without windows. Only the sound
//! devices are pretend ones; every microphone hears its own tone, so what a
//! speaker plays tells who is heard.
//!
//! Needs `NOXA_TEST_DATABASE_URL` (a PostgreSQL where databases can be
//! created) and the binaries `noxa-server`, `noxa-migrate`, `noxa-adduser` and
//! `noxa-role-setup`, next to the test's target directory or in
//! `NOXA_TEST_BIN_DIR`; skipped without the first.
#![forbid(unsafe_code)]

use std::io::Write as _;
use std::net::{TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use noxa_client::app::AppConfig;
use noxa_client::identity::IdentityManager;
use noxa_client::settings::default_settings;
use noxa_client::tofu::KnownServers;
use noxa_client_audio::pretend::PretendDevices;
use noxa_cmd_client::bridge::{BridgeConfig, ClientUiBridge};
use noxa_cmd_client::e2ee_hooks::HostE2eeHooks;
use noxa_cmd_client::host::HeadlessWindowHost;
use noxa_store::{Store, quote_identifier};
use noxa_ui::{ActiveCallState, CallConnectionPhase, DialogState, ServerTabState, UiAction};

const PASSWORD: &str = "voice-e2e-password";
const TONES: [f32; 4] = [500.0, 800.0, 1200.0, 1900.0];
const LONG: u64 = 60;

fn binary(name: &str) -> PathBuf {
    let dir = std::env::var_os("NOXA_TEST_BIN_DIR").map_or_else(
        || {
            // target/<profile>, wherever cargo put this test below it.
            let mut dir = std::env::current_exe().unwrap();
            while !dir
                .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
                .is_file()
            {
                assert!(dir.pop(), "build {name} first, see the top of this file");
            }
            dir
        },
        PathBuf::from,
    );
    dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

fn free_port() -> u16 {
    loop {
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        if UdpSocket::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

struct Server {
    dir: PathBuf,
    env: Vec<(String, String)>,
    address: String,
    child: Option<Child>,
}

impl Server {
    fn new(dir: &Path, database: &str) -> Self {
        let [tcp, web, turn, file, health, query, grpc] = std::array::from_fn(|_| free_port());
        let at = |port: u16| format!("127.0.0.1:{port}");
        let path = |name: &str| dir.join(name).display().to_string();
        let env = [
            ("DATABASE_URL", database.to_owned()),
            ("DEV_MODE", "true".to_owned()),
            ("ALLOW_ANONYMOUS", "true".to_owned()),
            ("LOG_LEVEL", "info".to_owned()),
            ("TCP_ADDR", at(tcp)),
            ("UDP_ADDR", at(free_port())),
            ("FILE_ADDR", at(file)),
            ("HEALTH_ADDR", at(health)),
            ("QUERY_ADDR", at(query)),
            ("GRPC_ADDR", at(grpc)),
            ("FILE_ROOT", path("files")),
            ("TLS_DIR", path("tls")),
            ("PII_KEY_FILE", path("pii.key")),
            ("CHAT_MASTER_KEY_FILE", path("chat.key")),
            ("WEBRTC_UDP_ADDR", at(web)),
            ("TURN_MANAGED", "true".to_owned()),
            ("TURN_LISTEN_ADDR", at(turn)),
            ("TURN_PUBLIC_IP", "127.0.0.1".to_owned()),
            ("TURN_RELAY_MIN_PORT", "30000".to_owned()),
            ("TURN_RELAY_MAX_PORT", "39999".to_owned()),
            ("TURN_CREDENTIALS_TTL", "1h".to_owned()),
            ("TURN_URIS", format!("turn:127.0.0.1:{turn}?transport=udp")),
        ];
        Self {
            dir: dir.to_owned(),
            env: env
                .into_iter()
                .map(|(k, v)| (format!("NOXA_{k}"), v))
                .collect(),
            address: at(tcp),
            child: None,
        }
    }

    fn command(&self, name: &str) -> Command {
        let mut command = Command::new(binary(name));
        command.current_dir(&self.dir).envs(self.env.clone());
        command
    }

    fn tool(&self, name: &str, args: &[&str]) -> String {
        let mut child = self
            .command(name)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Only noxa-adduser reads it.
        let _ = writeln!(child.stdin.take().unwrap(), "{PASSWORD}");
        let output = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{name}: {text}{errors}");
        text
    }

    async fn start(&mut self) {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("server.log"))
            .unwrap();
        let mut command = self.command("noxa-server");
        command.stdout(log.try_clone().unwrap()).stderr(log);
        self.child = Some(command.spawn().unwrap());
        let end = Instant::now() + Duration::from_secs(LONG);
        while tokio::net::TcpStream::connect(&self.address).await.is_err() {
            let ended = self.child.as_mut().unwrap().try_wait().unwrap();
            assert!(
                ended.is_none() && Instant::now() < end,
                "the server did not start: {}",
                std::fs::read_to_string(self.dir.join("server.log")).unwrap()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Client {
    name: &'static str,
    bridge: ClientUiBridge,
    devices: PretendDevices,
}

impl Client {
    fn new(dir: &Path, index: usize, relay_only: bool, activation: &str) -> Self {
        let name = ["Ada", "Ben", "Cleo", "Dan"][index];
        let dir = dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = default_settings();
        settings.disable_quic = true;
        settings.activation_mode = activation.to_owned();
        settings.ptt_release_delay_ms = 0;
        // The pretend microphone hears nothing but a tone.
        settings.noise_suppression = false;
        settings.echo_cancellation = false;
        let identity = IdentityManager::new(&dir, "default", "off", None);
        let devices = PretendDevices::new(TONES[index]);
        let start = devices.clone();
        let mut config = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
        config.e2ee_hooks = Some(HostE2eeHooks::new(&dir, identity.deletion_fence()));
        config.app_config = AppConfig {
            settings,
            settings_path: Some(dir.join("settings.json")),
            config_dir: Some(dir.clone()),
            known_servers: Some(Arc::new(KnownServers::load_at(
                dir.join("known_servers.json"),
            ))),
            identity_manager: Some(identity),
            ..AppConfig::default()
        };
        config.voice_relay_only = relay_only;
        config.audio_starter = Some(Arc::new(move |capture, playback, on_packet, on_event| {
            start.start(capture, playback, on_packet, on_event)
        }));
        Self {
            name,
            bridge: ClientUiBridge::new(config),
            devices,
        }
    }

    fn act(&mut self, action: UiAction) {
        self.bridge.dispatch_ui_action(action);
    }

    fn server(&self) -> &ServerTabState {
        self.bridge
            .ui_state()
            .active_server()
            .expect("a server tab")
    }

    fn call(&self) -> Option<&ActiveCallState> {
        self.bridge.ui_state().active_server()?.active_call.as_ref()
    }

    fn live(&self) -> bool {
        self.call()
            .is_some_and(|c| c.connection_phase == CallConnectionPhase::Media)
    }

    fn channel(&self, name: &str) -> i64 {
        let channels = &self.server().channels;
        let channel = channels.iter().find(|c| c.name == name);
        channel.unwrap_or_else(|| panic!("no channel {name}")).id
    }

    fn describe(&self) -> String {
        let state = self.bridge.ui_state();
        format!(
            "{}: channel {:?} call {:?}\n  voice {:?}\n  login error {:?} toasts {:?}",
            self.name,
            state.active_server().map(|s| s.voice_channel_id),
            self.call(),
            state.voice,
            state.login.error,
            state
                .toasts
                .iter()
                .map(|t| (&t.title, &t.body))
                .collect::<Vec<_>>(),
        )
    }
}

/// How much of `tone` is in the sound (Goertzel).
fn level(sound: &[f32], tone: f32) -> f32 {
    let factor = 2.0 * (std::f32::consts::TAU * tone / 48_000.0).cos();
    let (mut one, mut two) = (0.0_f32, 0.0_f32);
    for sample in sound {
        (one, two) = (sample + factor * one - two, one);
    }
    let power = one * one + two * two - factor * one * two;
    power.max(0.0).sqrt() * 2.0 / sound.len() as f32
}

async fn until(what: &str, clients: &mut [Client], mut done: impl FnMut(&mut [Client]) -> bool) {
    let end = Instant::now() + Duration::from_secs(LONG);
    loop {
        for client in clients.iter_mut() {
            client.bridge.drain_events();
        }
        if done(clients) {
            return;
        }
        if Instant::now() > end {
            let all: Vec<_> = clients.iter().map(Client::describe).collect();
            panic!("timed out: {what}\n{}", all.join("\n"));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Runs the clients for a while.
async fn rest(clients: &mut [Client], time: Duration) {
    let end = Instant::now() + time;
    until("rest", clients, |_| Instant::now() >= end).await;
}

/// Waits until everyone hears exactly the listed others.
async fn hears(what: &str, clients: &mut [Client], expected: [&[usize]; 4]) {
    let end = Instant::now() + Duration::from_secs(LONG);
    loop {
        // What still plays from before does not count.
        rest(clients, Duration::from_millis(400)).await;
        for client in clients.iter() {
            client.devices.forget_heard();
        }
        rest(clients, Duration::from_millis(1000)).await;
        let heard: Vec<Vec<usize>> = clients
            .iter()
            .map(|client| {
                let sound = client.devices.heard();
                let loud = |i: &usize| !sound.is_empty() && level(&sound, TONES[*i]) > 0.01;
                (0..TONES.len()).filter(loud).collect()
            })
            .collect();
        if heard.iter().zip(expected).all(|(a, b)| a == b) {
            return;
        }
        if Instant::now() > end {
            let all: Vec<_> = clients.iter().map(Client::describe).collect();
            panic!(
                "{what}: heard {heard:?}, not {expected:?}\n{}",
                all.join("\n")
            );
        }
    }
}

fn confirm(client: &mut Client) {
    let DialogState::Confirm(dialog) = client.bridge.ui_state().dialog.clone() else {
        panic!("{} was not asked: {}", client.name, client.describe());
    };
    client.act(UiAction::ConfirmDialogResult {
        id: dialog.id,
        confirmed: true,
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn voice_works_from_microphone_to_speaker() {
    let base = std::env::var("NOXA_TEST_DATABASE_URL").unwrap_or_default();
    if base.trim().is_empty() {
        eprintln!("NOXA_TEST_DATABASE_URL not set; skipping the voice end-to-end test");
        return;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let database = format!("noxa_rs_voice_{stamp}");
    let admin = Store::new(&base, 2, 1, Duration::from_secs(60))
        .await
        .unwrap();
    let sql = admin.pool().get().await.unwrap();
    let quoted = quote_identifier(&database);
    sql.batch_execute(&format!("CREATE DATABASE {quoted}"))
        .await
        .unwrap();
    let mut url = url::Url::parse(&base).unwrap();
    url.set_path(&format!("/{database}"));
    let dir = std::env::temp_dir().join(&database);
    std::fs::create_dir_all(&dir).unwrap();

    let mut server = Server::new(&dir, url.as_str());
    server.tool("noxa-migrate", &["-timeout", "2m"]);
    server.tool("noxa-adduser", &["-nickname", "Ada", "-password-stdin"]);
    let owner: String = {
        let store = Store::new(url.as_str(), 1, 1, Duration::from_secs(60))
            .await
            .unwrap();
        let sql = store.pool().get().await.unwrap();
        let row = sql
            .query_one("SELECT unique_id FROM users WHERE nickname = 'Ada'", &[])
            .await
            .unwrap();
        row.get(0)
    };
    let confirm_roles = ["-activate", "-confirm", "ACTIVATE-ROLES-V1"];
    let key = dir.join("chat.key").display().to_string();
    let mut args = vec!["-owner-uid", &*owner];
    args.extend(confirm_roles);
    args.extend(["-chat-master-key-file", &*key]);
    server.tool("noxa-role-setup", &args);
    server.start().await;

    // Ada owns the server, Ben talks by push-to-talk, Dan has only the relay.
    let mut clients = vec![
        Client::new(&dir, 0, false, "continuous"),
        Client::new(&dir, 1, false, "ptt"),
        Client::new(&dir, 2, false, "continuous"),
        Client::new(&dir, 3, true, "continuous"),
    ];
    for (i, client) in clients.iter_mut().enumerate() {
        let name = client.name.to_owned();
        client.act(UiAction::ConnectSubmit {
            addr: server.address.clone(),
            nickname: name.clone(),
            display_name: name,
            password: if i == 0 { PASSWORD } else { "" }.to_owned(),
            server_password: String::new(),
            remember_password: false,
            guest_mode: i != 0,
        });
    }
    until("login", &mut clients, |clients| {
        for client in clients.iter_mut() {
            if let Some(prompt) = client.bridge.ui_state().login.tofu_prompt.clone() {
                client.act(UiAction::TofuAccept {
                    server_addr: prompt.server_addr,
                    fingerprint: prompt.fingerprint,
                });
            }
        }
        clients.iter().all(|c| {
            let server = c.bridge.ui_state().active_server();
            server.is_some_and(|s| s.connected && s.channels.iter().any(|c| c.name == "Public2"))
        })
    })
    .await;
    let (first, second) = (clients[0].channel("Public1"), clients[0].channel("Public2"));

    // Join: connected is only said once the media is, keys included.
    for client in &mut clients {
        client.act(UiAction::JoinVoiceChannel(first));
        assert!(!client.live());
    }
    until("voice active", &mut clients, |all| {
        all.iter().all(Client::live)
    })
    .await;
    hears(
        "everyone hears the others, but push-to-talk is not pressed",
        &mut clients,
        [&[2, 3], &[0, 2, 3], &[0, 3], &[0, 2]],
    )
    .await;
    assert!(clients[3].bridge.ui_state().voice.network.relayed);
    assert!(!clients[0].bridge.ui_state().voice.network.relayed);
    let ada = clients[0].server();
    let speaking = |name: &str| ada.members.iter().any(|m| m.nickname == name && m.speaking);
    assert!(speaking("Cleo") && speaking("Dan") && !speaking("Ben"));

    // Push-to-talk.
    clients[1].act(UiAction::SetPttActive(true));
    hears(
        "push-to-talk is pressed",
        &mut clients,
        [&[1, 2, 3], &[0, 2, 3], &[0, 1, 3], &[0, 1, 2]],
    )
    .await;
    clients[1].act(UiAction::SetPttActive(false));

    // Mute and deafen.
    clients[2].act(UiAction::ToggleMicMute);
    clients[3].act(UiAction::ToggleDeafen);
    hears("muted and deafened", &mut clients, [&[], &[0], &[0], &[]]).await;
    until("the others see it", &mut clients, |all| {
        let members = &all[0].server().members;
        let is = |name: &str| members.iter().find(|m| m.nickname == name).unwrap();
        is("Cleo").muted && is("Dan").deafened
    })
    .await;
    clients[2].act(UiAction::ToggleMicMute);

    // Volume of one person, only for the one who set it.
    let cleo = clients[0]
        .server()
        .members
        .iter()
        .find(|m| m.nickname == "Cleo")
        .unwrap()
        .unique_id
        .clone();
    clients[0].act(UiAction::Voice(noxa_ui::VoiceAction::SetUserMuted {
        unique_id: cleo.clone(),
        muted: true,
    }));
    hears(
        "one person muted locally",
        &mut clients,
        [&[], &[0, 2], &[0], &[]],
    )
    .await;
    clients[0].act(UiAction::Voice(noxa_ui::VoiceAction::SetUserMuted {
        unique_id: cleo,
        muted: false,
    }));

    // The owner moves Cleo along: a move that the client did not ask for.
    clients[0].act(UiAction::JoinVoiceChannel(second));
    until("moved", &mut clients, |all| {
        all[0].live() && all[0].server().voice_channel_id == second
    })
    .await;
    let id = clients[2]
        .server()
        .members
        .iter()
        .find(|m| m.is_self)
        .unwrap()
        .client_id
        .clone();
    clients[0].act(UiAction::MoveMemberToMyChannel { client_id: id });
    until("Cleo is moved", &mut clients, |all| {
        all[2].live() && all[2].server().voice_channel_id == second
    })
    .await;
    hears(
        "two channels do not hear each other",
        &mut clients,
        [&[2], &[], &[0], &[]],
    )
    .await;

    // Leaving stops the microphone; joining again ends deafening.
    clients[3].act(UiAction::DisconnectVoice);
    clients[0].act(UiAction::DisconnectVoice);
    until("left", &mut clients, |all| {
        [0, 3]
            .iter()
            .all(|i| all[*i].call().is_none() && all[*i].server().voice_channel_id == 0)
    })
    .await;
    hears("left", &mut clients, [&[], &[], &[], &[]]).await;
    clients[0].act(UiAction::JoinVoiceChannel(second));
    clients[3].act(UiAction::JoinVoiceChannel(second));
    hears(
        "joined again",
        &mut clients,
        [&[2, 3], &[], &[0, 3], &[0, 2]],
    )
    .await;

    // The server restarts: channel and mute state come back by themselves.
    clients[2].act(UiAction::ToggleMicMute);
    rest(&mut clients, Duration::from_millis(500)).await;
    server.stop();
    until("lost", &mut clients, |all| all.iter().all(|c| !c.live())).await;
    server.start().await;
    until("back in the channel", &mut clients, |all| {
        [0, 2, 3]
            .iter()
            .all(|i| all[*i].live() && all[*i].server().voice_channel_id == second)
    })
    .await;
    hears(
        "after the reconnect",
        &mut clients,
        [&[3], &[], &[0, 3], &[0]],
    )
    .await;
    assert!(clients[2].call().unwrap().mic_muted);
    clients[2].act(UiAction::ToggleMicMute);

    // A private call takes both out of their channels, after a question.
    let uid = |clients: &[Client], name: &str| {
        let members = &clients[0].server().members;
        let member = members.iter().find(|m| m.nickname == name).unwrap();
        member.unique_id.clone()
    };
    let cleo = uid(&clients, "Cleo");
    clients[0].act(UiAction::StartPrivateCall {
        peer_uid: cleo,
        video: false,
    });
    confirm(&mut clients[0]);
    until("it rings", &mut clients, |all| {
        all[2].call().is_some_and(|c| c.incoming_ringing)
    })
    .await;
    let call = clients[2].call().unwrap().call_id.clone();
    clients[2].act(UiAction::AcceptPrivateCall(call));
    confirm(&mut clients[2]);
    until("the call is live", &mut clients, |all| {
        [0, 2].iter().all(|i| {
            let call = all[*i].call();
            all[*i].live() && call.is_some_and(|c| c.is_private_call && c.safety_number.is_some())
        })
    })
    .await;
    hears("in the call", &mut clients, [&[2], &[], &[0], &[]]).await;
    let (ada, cleo) = (clients[0].call().unwrap(), clients[2].call().unwrap());
    assert_eq!(ada.safety_number, cleo.safety_number);

    // The number is shown first and only then confirmed.
    clients[0].act(UiAction::VerifyCallSafetyNumber);
    rest(&mut clients, Duration::from_millis(100)).await;
    assert!(!clients[0].call().unwrap().e2ee_verified);
    assert!(matches!(
        clients[0].bridge.ui_state().dialog,
        DialogState::SafetyNumber { .. }
    ));
    clients[0].act(UiAction::VerifyCallSafetyNumber);
    rest(&mut clients, Duration::from_millis(100)).await;
    assert!(clients[0].call().unwrap().e2ee_verified);
    assert!(!clients[2].call().unwrap().e2ee_verified);

    clients[2].act(UiAction::DisconnectVoice);
    until("hung up", &mut clients, |all| {
        all[0].call().is_none() && all[2].call().is_none()
    })
    .await;
    hears("after the call", &mut clients, [&[], &[], &[], &[]]).await;

    for client in &mut clients {
        client.bridge.shutdown().await;
    }
    server.stop();
    let _ = sql
        .batch_execute(&format!("DROP DATABASE {quoted} WITH (FORCE)"))
        .await;
    let _ = std::fs::remove_dir_all(&dir);
}
