//! Voice from microphone to speaker: the real server with its TURN relay and
//! PostgreSQL, and four complete clients without windows. Only the sound
//! devices are pretend ones; every microphone hears its own tone, so what a
//! speaker plays tells who is heard. Cameras and screens show one colour each.
//!
//! Needs `NOXA_TEST_DATABASE_URL` (a PostgreSQL where databases can be
//! created) and the binaries `noxa-server`, `noxa-migrate`, `noxa-adduser` and
//! `noxa-role-setup`, next to the test's target directory or in
//! `NOXA_TEST_BIN_DIR`; skipped without the first.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::Write as _;
use std::net::{TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_client::app::AppConfig;
use noxa_client::app::ContactVerification;
use noxa_client::desktop::{
    AudioMode, AudioPacket, Camera, CaptureConfig, CaptureError, CapturedFrame,
    FlagRegistrationHandle, HotkeyBackend, HotkeyPressCallback, HotkeyRegistrationHandle,
    HotkeySpec, MonitorTarget, NativeAudioSession, NativeCaptureBackend, NativeCaptureSession,
    PixelRect, Source, ToastActivationCallback, ToastBackend, WinToast, WinToastAppData,
    WinToastError, WindowTarget,
};
use noxa_client::identity::IdentityManager;
use noxa_client::settings::{Settings, default_settings};
use noxa_client::tofu::KnownServers;
use noxa_client::{KeyProtectError, KeyProtector};
use noxa_client_audio::pretend::PretendDevices;
use noxa_client_media::Slot;
use noxa_client_media::quality::Level;
use noxa_client_updater::{UpdateReconnectEnvelope, UpdaterConfig, UpdaterEngine};
use noxa_client_video::convert::bgra_to_nv12;
use noxa_client_video::quality::SharePreset;
use noxa_client_video::vp8::Vp8Backend;
use noxa_client_video::{
    CameraBackend, CameraFeed, CameraFormat, CameraPicture, CodecBackend, EncodeSession, Nv12Frame,
    PictureSource, PipelineConfig, VideoCodec, YuvMatrix,
};
use noxa_cmd_client::bridge::{BridgeConfig, ClientUiBridge, OwnVideo, VideoSink};
use noxa_cmd_client::e2ee_hooks::HostE2eeHooks;
use noxa_cmd_client::host::{DesktopWindowHost as _, HeadlessWindowHost};
use noxa_netproto::MediaLimits;
use noxa_store::{Store, quote_identifier};
use noxa_ui::{
    ActiveCallState, CallConnectionPhase, CenterViewMode, DialogState, MicrophoneState,
    ServerTabState, StreamWatch, UiAction, VideoTileState,
};
use zeroize::Zeroizing;

const NAMES: [&str; 4] = ["Ada", "Ben", "Cleo", "Dan"];
const PASSWORD: &str = "voice-e2e-password";
const TONES: [f32; 4] = [500.0, 800.0, 1200.0, 1900.0];
const LONG: u64 = 120;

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
    toasts: Arc<Toasts>,
    host: Arc<HeadlessWindowHost>,
}

/// The notifications of Windows: what is shown, by tag, and every one so far.
#[derive(Default)]
struct Toasts {
    open: Mutex<Vec<String>>,
    shown: Mutex<Vec<String>>,
}

impl ToastBackend for Toasts {
    fn set_callback(&self, _: Option<ToastActivationCallback>) {}
    fn register(&self, _: &WinToastAppData) -> Result<(), WinToastError> {
        Ok(())
    }
    fn show(&self, _: &str, toast: &WinToast) -> Result<(), WinToastError> {
        self.open.lock().unwrap().push(toast.tag.clone());
        self.shown.lock().unwrap().push(toast.xml.clone());
        Ok(())
    }
    fn remove(&self, _: &str, _: &str, tag: &str) -> Result<(), WinToastError> {
        self.open.lock().unwrap().retain(|t| t != tag);
        Ok(())
    }
    fn clear(&self, _: &str) -> Result<(), WinToastError> {
        Ok(())
    }
}

impl Client {
    fn new(dir: &Path, index: usize, relay_only: bool, activation: &str) -> Self {
        Self::with(dir, index, relay_only, activation, |_| {})
    }

    fn with(
        dir: &Path,
        index: usize,
        relay_only: bool,
        activation: &str,
        change: impl FnOnce(&mut BridgeConfig),
    ) -> Self {
        let name = NAMES[index];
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
        let host = Arc::new(HeadlessWindowHost::default());
        let mut config = BridgeConfig::with_host(Arc::clone(&host) as _);
        config.video_codecs = codecs(index);
        config.camera_backend = Arc::new(Devices(index));
        config.native_capture_backend = Some(Arc::new(Devices(index)));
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
        let toasts = Arc::new(Toasts::default());
        config.toast_backend = Some(Arc::clone(&toasts) as _);
        config.voice_relay_only = relay_only;
        config.audio_starter = Some(Arc::new(move |capture, playback, on_packet, on_event| {
            start.start(capture, playback, on_packet, on_event)
        }));
        change(&mut config);
        let bridge = ClientUiBridge::new(config);
        assert!(bridge.toasts().init("noxa-client", ""));
        Self {
            name,
            bridge,
            devices,
            toasts,
            host,
        }
    }

    /// The notification of the call that rings, the only one on the screen.
    fn ringing_toast(&self) -> String {
        assert_eq!(self.toasts.open.lock().unwrap().len(), 1);
        self.toasts.shown.lock().unwrap().last().unwrap().clone()
    }

    fn press(&mut self, toast: &str, button: &str) {
        let marker = format!("noxa-toast:v1:{button}:");
        let at = toast.find(&marker).expect("the button exists") + marker.len();
        let arguments = format!("{marker}{}", &toast[at..at + 32]);
        let toasts = self.bridge.toasts();
        toasts.handle_activation(&arguments, &[], Instant::now());
        self.bridge.drain_events();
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

/// Ben's computer has no video hardware, so everybody has to use VP8 for Ben.
fn codecs(index: usize) -> Arc<dyn CodecBackend> {
    if index == 1 {
        Arc::new(Vp8Backend)
    } else {
        noxa_client_win32::default_codec_backend()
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

/// Whether the display of `who` says that the microphone is open. Checks that
/// this is what `listener` gets.
async fn agree(what: &str, clients: &mut [Client], who: usize, listener: usize) -> bool {
    let end = Instant::now() + Duration::from_secs(LONG);
    loop {
        rest(clients, Duration::from_millis(500)).await;
        clients[listener].devices.forget_heard();
        rest(clients, Duration::from_millis(500)).await;
        let call = clients[who].call();
        let ready = matches!(
            clients[who].bridge.ui_state().voice.microphone,
            MicrophoneState::Ready { .. }
        );
        let shown = clients[who].live()
            && ready
            && call.is_some_and(|c| c.ptt_active && !c.mic_muted && !c.deafened);
        let sound = clients[listener].devices.heard();
        let heard = !sound.is_empty() && level(&sound, TONES[who]) > 0.01;
        if shown == heard {
            return shown;
        }
        // Only sound that is still on its way may be missing.
        assert!(
            shown && Instant::now() < end,
            "{what}: shown {shown}, heard {heard}\n{}\n{}",
            clients[who].describe(),
            clients[listener].describe()
        );
    }
}

/// Every combination of mute, deafen and push-to-talk; ends with all off.
async fn all_combinations(what: &str, clients: &mut [Client], who: usize, listener: usize) {
    for bits in 0..8 {
        let (muted, deafened, pressed) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
        clients[who].act(UiAction::SetPttActive(pressed));
        if muted {
            clients[who].act(UiAction::ToggleMicMute);
        }
        if deafened {
            clients[who].act(UiAction::ToggleDeafen);
        }
        let what = format!("{what}: muted {muted}, deafened {deafened}, pressed {pressed}");
        let open = agree(&what, clients, who, listener).await;
        assert_eq!(open, pressed && !muted && !deafened, "{what}");
        if deafened {
            clients[who].act(UiAction::ToggleDeafen);
        }
        if muted {
            clients[who].act(UiAction::ToggleMicMute);
        }
    }
    clients[who].act(UiAction::SetPttActive(false));
    assert!(!agree(what, clients, who, listener).await, "{what}");
}

async fn log_in(clients: &mut [Client], i: usize, address: String) {
    let name = clients[i].name.to_owned();
    let submit = UiAction::ConnectSubmit {
        addr: address,
        nickname: name.clone(),
        display_name: name,
        password: PASSWORD.to_owned(),
        server_password: String::new(),
        remember_password: false,
        guest_mode: false,
    };
    let tabs = clients[i].bridge.ui_state().servers.len();
    clients[i].act(submit.clone());
    until("login", clients, |clients| {
        let client = &mut clients[i];
        if let Some(prompt) = client.bridge.ui_state().login.tofu_prompt.clone() {
            client.act(UiAction::TofuAccept {
                server_addr: prompt.server_addr,
                fingerprint: prompt.fingerprint,
            });
        }
        // A busy machine may answer too late.
        let error = client.bridge.ui_state().login.error.clone();
        if error.is_some_and(|e| e.contains("timeout")) {
            client.act(submit.clone());
        }
        let state = client.bridge.ui_state();
        state.servers.len() > tabs
            && state
                .active_server()
                .is_some_and(|s| s.connected && s.channels.iter().any(|c| c.name == "Public2"))
    })
    .await;
}

/// Hides nothing; the envelope never leaves the test.
struct PlainProtector;

impl KeyProtector for PlainProtector {
    fn available(&self) -> bool {
        true
    }
    fn protection_name(&self) -> &str {
        "test"
    }
    fn protect(&self, plain: &[u8]) -> Result<Vec<u8>, KeyProtectError> {
        Ok(plain.to_vec())
    }
    fn unprotect(&self, data: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyProtectError> {
        Ok(Zeroizing::new(data.to_vec()))
    }
}

/// What an update hands over for somebody who is deafened in `channel` and was
/// not muted before.
fn handed_over(dir: &Path, name: &str, address: &str, channel: i64) -> String {
    let (id, _) = IdentityManager::new(dir.join(name), "default", "off", None)
        .active_identity()
        .unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let mut saved = UpdateReconnectEnvelope::default();
    saved.version = 1;
    saved.expires = now.as_secs() as i64 + 300;
    saved.addr = address.to_owned();
    saved.nickname = name.to_owned();
    saved.channel_id = channel;
    saved.identity.public_key.clone_from(&id.public_key);
    saved.identity.private_key.clone_from(&id.private_key);
    saved.identity.x25519_public.clone_from(&id.x25519_public);
    saved.identity.x25519_private.clone_from(&id.x25519_private);
    saved.identity.security_counter = id.security_counter;
    saved.identity.security_level = id.security_level;
    saved.passwords.password = PASSWORD.to_owned();
    saved.muted = true;
    saved.deafened = true;
    saved.muted_before_deafen = false;
    STANDARD.encode(serde_json::to_vec(&saved).unwrap())
}

/// Restarts Cleo as an update does. Her window stands still meanwhile, as a
/// minimised one can, so nothing but the session itself keeps her silent.
async fn update_cleo(dir: &Path, clients: &mut Vec<Client>, address: &str, channel: i64) {
    let cleo_in = |all: &[Client]| {
        let members = all[0].server().members.iter();
        let ids = members
            .filter(|m| m.nickname == NAMES[2] && m.voice_channel_id == channel)
            .map(|m| m.client_id.clone());
        ids.collect::<Vec<_>>()
    };
    // The server may list a lost session for a while; only a new one counts.
    let before = cleo_in(clients);
    let mut old = clients.remove(1);
    old.bridge.shutdown().await;
    drop(old);
    let envelope = handed_over(dir, NAMES[2], address, channel);
    let mut cleo = Client::with(dir, 2, false, "continuous", |config| {
        config.updater = Some(Arc::new(UpdaterEngine::new(UpdaterConfig {
            repo: "invalid-repo-without-slash".to_owned(),
            ..UpdaterConfig::default()
        })));
        config.update_launch_envelope = Some(envelope);
    });
    cleo.bridge
        .keep_session_across_updates(Arc::new(PlainProtector));
    rest(clients, Duration::from_millis(500)).await;
    clients[0].devices.forget_heard();
    cleo.bridge.drain_events();
    let mut there: Option<Instant> = None;
    until("silent after the update", clients, |clients| {
        let sound = clients[0].devices.heard();
        assert!(
            sound.is_empty() || level(&sound, TONES[2]) < 0.01,
            "the microphone opened after the update"
        );
        if there.is_none() && cleo_in(clients).iter().any(|id| !before.contains(id)) {
            there = Some(Instant::now());
        }
        there.is_some_and(|since| since.elapsed() > Duration::from_secs(8))
    })
    .await;
    clients.push(cleo);
    until("live after the update", clients, |all| all[1].live()).await;
    let call = clients[1].call().unwrap();
    assert!(call.mic_muted && call.deafened);
    // She is as she was before she deafened herself: audible.
    clients[1].act(UiAction::ToggleDeafen);
    assert!(!clients[1].call().unwrap().mic_muted);
    until_audible("after undeafening", clients).await;
}

/// Waits until Ada hears Cleo.
async fn until_audible(what: &str, clients: &mut [Client]) {
    clients[0].devices.forget_heard();
    until(what, clients, |all| {
        let sound = all[0].devices.heard();
        !sound.is_empty() && level(&sound, TONES[2]) > 0.01
    })
    .await;
}

fn unique_id(clients: &[Client], name: &str) -> String {
    let members = &clients[0].server().members;
    let member = members.iter().find(|m| m.nickname == name);
    member.unwrap().unique_id.clone()
}

/// The first client moves another one into its channel.
async fn move_along(clients: &mut [Client], who: usize) {
    let to = clients[0].server().voice_channel_id;
    let members = &clients[who].server().members;
    let id = members
        .iter()
        .find(|m| m.is_self)
        .unwrap()
        .client_id
        .clone();
    clients[0].act(UiAction::MoveMemberToMyChannel { client_id: id });
    until("moved along", clients, |all| {
        all[who].live() && all[who].server().voice_channel_id == to
    })
    .await;
}

async fn restart(server: &mut Server, clients: &mut [Client]) {
    server.stop();
    until("lost", clients, |all| all.iter().all(|c| !c.live())).await;
    server.start().await;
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

/// A keyboard whose push-to-talk key the test presses.
#[derive(Default)]
struct Keyboard(Mutex<Option<HotkeyPressCallback>>);

impl HotkeyBackend for Keyboard {
    fn passive_available(&self) -> bool {
        true
    }
    fn register(
        &self,
        action: &str,
        _: &HotkeySpec,
        on_press: HotkeyPressCallback,
    ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
        if action == "ptt" {
            *self.0.lock().unwrap() = Some(on_press);
        }
        Ok(FlagRegistrationHandle::new())
    }
}

/// Without a runtime no voice runs; this is about what counts as pressed.
#[test]
fn typing_never_presses_push_to_talk_and_nothing_keeps_it_pressed() {
    let keyboard = Arc::new(Keyboard::default());
    let mut config = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
    config.app_config.settings = default_settings();
    config.app_config.settings.hotkey_ptt = "F13".to_owned();
    config.hotkeys_backend = Some(Arc::clone(&keyboard) as Arc<dyn HotkeyBackend>);
    let mut bridge = ClientUiBridge::new(config);
    bridge.ui_state_mut().servers.push(ServerTabState {
        active_call: Some(ActiveCallState::default()),
        ..ServerTabState::default()
    });
    let ctx = egui::Context::default();
    bridge.attach_repaint_context(ctx.clone());
    let key = |down: bool| keyboard.0.lock().unwrap().as_ref().unwrap()(down);
    let mut mouse_down = false;
    // One frame of the window; tells whether push-to-talk is pressed.
    let mut frame = |bridge: &mut ClientUiBridge, focused: bool, typing: bool, mouse: bool| {
        let mut input = egui::RawInput {
            focused,
            ..Default::default()
        };
        if mouse != std::mem::replace(&mut mouse_down, mouse) {
            input.events.push(egui::Event::PointerButton {
                pos: egui::pos2(5.0, 500.0),
                button: egui::PointerButton::Primary,
                pressed: mouse,
                modifiers: egui::Modifiers::default(),
            });
        }
        let mut text = String::new();
        let mut output = ctx.run_ui(input, |ui| {
            let field = ui.text_edit_singleline(&mut text);
            if typing {
                field.request_focus();
            } else {
                field.surrender_focus();
            }
            bridge.drain_events();
        });
        output.textures_delta.clear();
        let server = &bridge.ui_state().servers[0];
        server.active_call.as_ref().unwrap().ptt_active
    };

    frame(&mut bridge, true, true, false);
    frame(&mut bridge, true, true, false);
    key(true);
    assert!(!frame(&mut bridge, true, true, false), "typing");
    key(false);
    frame(&mut bridge, true, false, false);
    key(true);
    assert!(frame(&mut bridge, true, false, false), "not typing");
    // A click into a field while talking: letting go still counts.
    assert!(frame(&mut bridge, true, true, false));
    key(false);
    assert!(!frame(&mut bridge, true, true, false), "let go");
    // In another program the fields of this window do not matter.
    frame(&mut bridge, false, true, false);
    key(true);
    assert!(frame(&mut bridge, false, true, false), "in the background");
    key(false);
    frame(&mut bridge, true, false, false);

    // The button on the screen: the mouse, the window or a dialog lets go.
    for lost in ["mouse", "window", "dialog"] {
        frame(&mut bridge, true, false, true);
        bridge.dispatch_ui_action(UiAction::SetPttActive(true));
        assert!(frame(&mut bridge, true, false, true), "{lost}: held");
        if lost == "dialog" {
            bridge.ui_state_mut().dialog = DialogState::Settings;
        }
        assert!(
            !frame(&mut bridge, lost != "window", false, lost != "mouse"),
            "{lost}"
        );
        bridge.ui_state_mut().dialog = DialogState::None;
        frame(&mut bridge, true, false, false);
    }
}

/// Sound is made in real time: two of these tests at once get in each other's way.
static ALONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A running server with accounts for everybody; Ada owns it.
struct Stage {
    _alone: tokio::sync::MutexGuard<'static, ()>,
    server: Server,
    dir: PathBuf,
    drop_database: String,
    admin: Store,
}

impl Stage {
    async fn clear(mut self, clients: Vec<Client>) {
        for mut client in clients {
            client.bridge.shutdown().await;
        }
        self.server.stop();
        let sql = self.admin.pool().get().await.unwrap();
        let _ = sql.batch_execute(&self.drop_database).await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `None` without a database.
async fn stage() -> Option<Stage> {
    let alone = ALONE.lock().await;
    let base = std::env::var("NOXA_TEST_DATABASE_URL").unwrap_or_default();
    if base.trim().is_empty() {
        eprintln!("NOXA_TEST_DATABASE_URL not set; skipping the voice end-to-end test");
        return None;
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
    // Guests get no relay, which a private call needs.
    for name in NAMES {
        server.tool("noxa-adduser", &["-nickname", name, "-password-stdin"]);
    }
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
    {
        // Without a role that may connect everywhere nobody can be called.
        let store = Store::new(url.as_str(), 1, 1, Duration::from_secs(60))
            .await
            .unwrap();
        let sql = store.pool().get().await.unwrap();
        sql.execute(
            "INSERT INTO auth_member_roles (user_id, role_id)
             SELECT u.id, r.id FROM users u, auth_roles r WHERE r.name = 'Member'",
            &[],
        )
        .await
        .unwrap();
    }
    server.start().await;
    Some(Stage {
        _alone: alone,
        server,
        dir,
        drop_database: format!("DROP DATABASE {quoted} WITH (FORCE)"),
        admin,
    })
}

/// All four, logged in.
async fn everybody(dir: &Path, address: &str) -> Vec<Client> {
    // Ada owns the server, Ben talks by push-to-talk, Dan has only the relay.
    let mut clients = vec![
        Client::new(dir, 0, false, "continuous"),
        Client::new(dir, 1, false, "ptt"),
        Client::new(dir, 2, false, "continuous"),
        Client::new(dir, 3, true, "continuous"),
    ];
    for i in 0..clients.len() {
        // One after the other: the server limits logins per address.
        log_in(&mut clients, i, address.to_owned()).await;
    }
    clients
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn voice_works_from_microphone_to_speaker() {
    let Some(mut stage) = stage().await else {
        return;
    };
    let (dir, server) = (stage.dir.clone(), &mut stage.server);

    let mut clients = everybody(&dir, &server.address).await;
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
    until("shown as speaking", &mut clients, |all| {
        let members = &all[0].server().members;
        let speaking = |name: &str| members.iter().any(|m| m.nickname == name && m.speaking);
        speaking("Cleo") && speaking("Dan") && !speaking("Ben")
    })
    .await;

    // Push-to-talk.
    clients[1].act(UiAction::SetPttActive(true));
    hears(
        "push-to-talk is pressed",
        &mut clients,
        [&[1, 2, 3], &[0, 2, 3], &[0, 1, 3], &[0, 1, 2]],
    )
    .await;
    clients[1].act(UiAction::SetPttActive(false));

    // After sleep voice connects anew: the server gets another offer.
    let offers = || {
        let log = std::fs::read_to_string(dir.join("server.log")).unwrap();
        log.matches("webrtc offer handled").count()
    };
    let before = offers();
    clients[0].bridge.voice_waker()();
    until("a new offer", &mut clients, |_| offers() > before).await;
    hears(
        "after sleep",
        &mut clients,
        [&[2, 3], &[0, 2, 3], &[0, 3], &[0, 2]],
    )
    .await;

    // Invisible people have no encrypted voice; visible again starts it once.
    let show_as = |status: &str| UiAction::SetStatus {
        expires_at: 0,
        status: status.to_owned(),
        message: String::new(),
    };
    clients[0].act(show_as("invisible"));
    until("no voice while invisible", &mut clients, |all| {
        all[0].bridge.ui_state().voice.error.is_some()
    })
    .await;
    clients[0].act(show_as("online"));
    until("visible again", &mut clients, |all| all[0].live()).await;
    let before = offers();
    for _ in 0..2 {
        clients[0].act(UiAction::ToggleMicMute);
        rest(&mut clients, Duration::from_secs(1)).await;
    }
    assert_eq!(offers(), before, "muting started another session");
    hears(
        "visible again",
        &mut clients,
        [&[2, 3], &[0, 2, 3], &[0, 3], &[0, 2]],
    )
    .await;

    // A priority speaker is known to everybody, and lets go of it again.
    for active in [true, false] {
        let action = noxa_ui::VoiceAction::SetPrioritySpeaker(active);
        clients[0].act(UiAction::Voice(action));
        until("priority speaker", &mut clients, |all| {
            let shown = |c: &Client| {
                let members = &c.server().members;
                let ada = members.iter().find(|m| m.nickname == "Ada");
                ada.is_some_and(|m| m.priority_speaker == active)
            };
            all.iter().all(shown) && all[0].bridge.ui_state().voice.priority_speaker == active
        })
        .await;
    }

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

    // Saved settings work at once: Ada hears nothing, Cleo needs a key.
    let save = |client: &mut Client, change: &dyn Fn(&mut Settings)| {
        let mut settings = client.bridge.app().get_settings();
        change(&mut settings);
        client.act(UiAction::SaveSettings(Box::new(settings)));
    };
    save(&mut clients[0], &|s| s.volume = 0);
    save(&mut clients[2], &|s| s.activation_mode = "ptt".to_owned());
    hears(
        "volume and activation mode",
        &mut clients,
        [&[], &[0], &[0], &[]],
    )
    .await;
    save(&mut clients[0], &|s| s.volume = 100);
    save(&mut clients[2], &|s| {
        s.activation_mode = "vad".to_owned();
        s.vad_threshold = 1.0;
    });
    hears("voice activation", &mut clients, [&[2], &[0, 2], &[0], &[]]).await;
    save(&mut clients[2], &|s| {
        s.activation_mode = "continuous".to_owned();
    });

    // The owner moves Cleo along: a move that the client did not ask for.
    clients[0].act(UiAction::JoinVoiceChannel(second));
    until("moved", &mut clients, |all| {
        all[0].live() && all[0].server().voice_channel_id == second
    })
    .await;
    move_along(&mut clients, 2).await;
    hears(
        "two channels do not hear each other",
        &mut clients,
        [&[2], &[], &[0], &[]],
    )
    .await;

    // Leaving stops the microphone; joining again does not end deafening.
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
        "joined again, still deafened",
        &mut clients,
        [&[2], &[], &[0], &[]],
    )
    .await;
    assert!(clients[3].call().unwrap().deafened);
    clients[3].act(UiAction::ToggleDeafen);
    hears(
        "no longer deafened",
        &mut clients,
        [&[2, 3], &[], &[0, 3], &[0, 2]],
    )
    .await;

    // The server restarts: channel and mute state come back by themselves.
    clients[2].act(UiAction::ToggleMicMute);
    rest(&mut clients, Duration::from_millis(500)).await;
    restart(server, &mut clients).await;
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
    let cleo_id = unique_id(&clients, "Cleo");
    clients[0].act(UiAction::StartPrivateCall {
        peer_uid: cleo_id.clone(),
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
    assert_eq!(
        clients[0].call().unwrap().verification,
        ContactVerification::Unverified
    );
    assert!(matches!(
        clients[0].bridge.ui_state().dialog,
        DialogState::SafetyNumber { .. }
    ));
    clients[0].act(UiAction::VerifyCallSafetyNumber);
    rest(&mut clients, Duration::from_millis(100)).await;
    assert_eq!(
        clients[0].call().unwrap().verification,
        ContactVerification::Verified
    );
    assert_eq!(
        clients[2].call().unwrap().verification,
        ContactVerification::Unverified
    );

    // Blocking works at once in both directions, and unblocking undoes it.
    let block = |blocked| UiAction::SetUserBlocked {
        unique_id: cleo_id.clone(),
        blocked,
    };
    clients[0].act(block(true));
    hears("blocked in the call", &mut clients, [&[], &[], &[], &[]]).await;
    assert!(clients[0].call().is_some_and(|c| c.is_private_call));
    clients[0].act(block(false));
    hears(
        "unblocked in the call",
        &mut clients,
        [&[2], &[], &[0], &[]],
    )
    .await;

    clients[2].act(UiAction::DisconnectVoice);
    until("hung up", &mut clients, |all| {
        all[0].call().is_none() && all[2].call().is_none()
    })
    .await;
    hears("after the call", &mut clients, [&[], &[], &[], &[]]).await;

    // Whatever happens: the microphone is open exactly when the display says
    // so. Ben talks, by push-to-talk.
    let press = || UiAction::SetPttActive(true);
    clients[2].act(UiAction::JoinVoiceChannel(first));
    until("in one channel", &mut clients, |all| {
        all[1].live() && all[2].live() && all[2].server().voice_channel_id == first
    })
    .await;
    all_combinations("in the channel", &mut clients, 1, 2).await;

    // The microphone goes away while Ben talks. No other one opens by itself.
    let microphone = |what: &'static str, wanted: MicrophoneState| {
        (what, move |all: &mut [Client]| {
            all[1].bridge.ui_state().voice.microphone == wanted
        })
    };
    let ready = |device: &str| MicrophoneState::Ready {
        device: device.to_owned(),
    };
    let retry = || UiAction::Voice(noxa_ui::VoiceAction::Retry);
    clients[1].act(press());
    assert!(agree("before the loss", &mut clients, 1, 2).await);
    clients[1].devices.set_microphones(&["headset"]);
    let lost = MicrophoneState::Disconnected {
        device: "microphone".to_owned(),
    };
    let (what, seen) = microphone("unplugged", lost);
    until(what, &mut clients, seen).await;
    assert!(!agree("unplugged", &mut clients, 1, 2).await);
    hears(
        "without a microphone Ben still listens",
        &mut clients,
        [&[], &[2], &[], &[]],
    )
    .await;

    // Windows refuses it, then there is none at all.
    clients[1].devices.deny_microphones(true);
    clients[1].act(retry());
    let (what, seen) = microphone("denied", MicrophoneState::Denied);
    until(what, &mut clients, seen).await;
    assert!(!agree("denied", &mut clients, 1, 2).await);
    clients[1].devices.deny_microphones(false);
    clients[1].devices.set_microphones(&[]);
    clients[1].act(retry());
    let (what, seen) = microphone("missing", MicrophoneState::Missing);
    until(what, &mut clients, seen).await;
    assert!(!agree("missing", &mut clients, 1, 2).await);
    clients[1].act(UiAction::SetPttActive(false));

    // The user chooses another one, which then really is the one in use.
    clients[1]
        .devices
        .set_microphones(&["microphone", "headset"]);
    save(&mut clients[1], &|s| {
        s.capture_device_id = "headset".to_owned();
    });
    let (what, seen) = microphone("another one", ready("headset"));
    until(what, &mut clients, seen).await;
    all_combinations("with the headset", &mut clients, 1, 2).await;
    clients[1].act(press());
    assert!(agree("talking into the headset", &mut clients, 1, 2).await);
    save(&mut clients[1], &|s| s.capture_device_id = String::new());
    let (what, seen) = microphone("the default one again", ready("microphone"));
    until(what, &mut clients, seen).await;
    agree("changed while talking", &mut clients, 1, 2).await;
    clients[1].act(UiAction::SetPttActive(false));

    let ben = unique_id(&clients, "Ben");
    let ring = |uid: &str| UiAction::StartPrivateCall {
        peer_uid: uid.to_owned(),
        video: false,
    };
    let ringing = |all: &mut [Client]| all[1].call().is_some_and(|c| c.incoming_ringing);
    clients[1].act(press());
    clients[0].act(ring(&ben));
    until("it rings", &mut clients, ringing).await;
    assert!(agree("held while it rings", &mut clients, 1, 2).await);
    clients[1].act(UiAction::SetPttActive(false));
    all_combinations("while it rings", &mut clients, 1, 2).await;
    let declined = clients[1].ringing_toast();
    assert!(declined.contains("Incoming private call from Ada"));
    clients[1].press(&declined, "decline");
    until("declined", &mut clients, |all| {
        all[0].call().is_none() && all[1].live() && !all[1].call().unwrap().is_private_call
    })
    .await;
    clients[1].act(press());
    assert!(agree("after the ringing", &mut clients, 1, 2).await);
    let silent = |all: &mut [Client]| all[1].toasts.open.lock().unwrap().is_empty();
    until("the notification went", &mut clients, silent).await;

    // Ada gives up: so does the notification, and it answers nothing later.
    clients[0].act(ring(&ben));
    until("it rings once more", &mut clients, ringing).await;
    let missed = clients[1].ringing_toast();
    clients[0].act(UiAction::DisconnectVoice);
    until("given up", &mut clients, |all| {
        !all[1].call().unwrap().is_private_call && silent(all)
    })
    .await;

    // Muted before the call, muted in the call.
    clients[1].act(UiAction::ToggleMicMute);
    clients[0].act(ring(&ben));
    until("it rings again", &mut clients, ringing).await;
    let toast = clients[1].ringing_toast();
    let call = clients[1].call().unwrap().call_id.clone();
    // The buttons of other calls do nothing to this one.
    for (old, button) in [
        (&missed, "answer"),
        (&missed, "decline"),
        (&declined, "answer"),
    ] {
        clients[1].press(old, button);
    }
    rest(&mut clients, Duration::from_millis(500)).await;
    assert!(
        clients[1]
            .call()
            .is_some_and(|c| c.incoming_ringing && c.call_id == call)
    );
    assert_eq!(clients[1].bridge.ui_state().dialog, DialogState::None);
    assert!(!clients[0].live());
    clients[1].press(&toast, "answer");
    confirm(&mut clients[1]);
    until("the second call is live", &mut clients, |all| {
        all[..2]
            .iter()
            .all(|c| c.live() && c.call().unwrap().is_private_call)
    })
    .await;
    assert_eq!(clients[1].call().unwrap().call_id, call);
    until("answered, so it is gone", &mut clients, silent).await;
    let call = clients[1].call().unwrap();
    assert!(call.mic_muted && !call.ptt_active);
    assert!(!agree("a call of a muted user", &mut clients, 1, 0).await);
    clients[1].act(UiAction::SetPttActive(false));
    clients[1].act(UiAction::ToggleMicMute);
    all_combinations("in the call", &mut clients, 1, 0).await;
    clients[1].act(UiAction::DisconnectVoice);
    until("hung up again", &mut clients, |all| {
        all[0].call().is_none() && all[1].call().is_none()
    })
    .await;

    // What was pressed for one channel is not open in the next.
    clients[0].act(UiAction::JoinVoiceChannel(second));
    clients[2].act(UiAction::JoinVoiceChannel(second));
    clients[1].act(UiAction::JoinVoiceChannel(first));
    until("in two channels", &mut clients, |all| {
        all[..3].iter().all(Client::live) && all[2].server().voice_channel_id == second
    })
    .await;
    clients[1].act(press());
    rest(&mut clients, Duration::from_millis(300)).await;
    assert!(clients[1].call().unwrap().ptt_active);
    move_along(&mut clients, 1).await;
    assert!(!agree("moved while talking", &mut clients, 1, 2).await);
    clients[1].act(UiAction::SetPttActive(false));
    all_combinations("after the move", &mut clients, 1, 2).await;

    // Another tab in front: voice belongs to the tab that is shown.
    clients[1].act(press());
    assert!(agree("before the other tab", &mut clients, 1, 2).await);
    let other = server.address.replace("127.0.0.1", "localhost");
    clients[1].act(UiAction::OpenAddServer);
    log_in(&mut clients, 1, other).await;
    assert!(!agree("in the other tab", &mut clients, 1, 2).await);
    clients[1].act(UiAction::SelectServerTab(0));
    until("back in the first tab", &mut clients, |all| {
        all[1].live() && all[1].server().voice_channel_id == second
    })
    .await;
    assert!(!agree("back from the other tab", &mut clients, 1, 2).await);
    clients[1].act(UiAction::SetPttActive(false));
    all_combinations("after the tab change", &mut clients, 1, 2).await;
    clients[1].act(UiAction::CloseServerTab(1));

    clients[1].act(press());
    clients[1].act(UiAction::ToggleMicMute);
    rest(&mut clients, Duration::from_millis(500)).await;
    restart(server, &mut clients).await;
    until("back after the second restart", &mut clients, |all| {
        all[1].live() && all[2].live()
    })
    .await;
    assert!(clients[1].call().unwrap().mic_muted);
    assert!(!agree("after the restart", &mut clients, 1, 2).await);
    clients[1].act(UiAction::SetPttActive(false));
    clients[1].act(UiAction::ToggleMicMute);
    all_combinations("after the restart", &mut clients, 1, 2).await;

    stage.clear(clients).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_microphone_stays_closed_after_an_update() {
    let Some(stage) = stage().await else {
        return;
    };
    let (dir, address) = (stage.dir.clone(), stage.server.address.clone());
    let mut clients = vec![
        Client::new(&dir, 0, false, "continuous"),
        Client::new(&dir, 2, false, "continuous"),
    ];
    for i in 0..clients.len() {
        log_in(&mut clients, i, address.clone()).await;
    }
    let channel = clients[0].channel("Public1");
    for client in &mut clients {
        client.act(UiAction::JoinVoiceChannel(channel));
    }
    until("both are live", &mut clients, |all| {
        all.iter().all(Client::live)
    })
    .await;
    until_audible("before the update", &mut clients).await;
    update_cleo(&dir, &mut clients, &address, channel).await;
    stage.clear(clients).await;
}

/// A camera or screen of one colour, `0xRRGGBB`.
struct Colour(Arc<AtomicU32>);

impl PictureSource for Colour {
    fn poll(&mut self) -> Result<Option<(i32, i32)>, CaptureError> {
        Ok(Some((320, 180)))
    }

    fn render(
        &mut self,
        _: PixelRect,
        (w, h): (i32, i32),
        matrix: YuvMatrix,
    ) -> Result<Nv12Frame, CaptureError> {
        let [_, r, g, b] = self.0.load(Ordering::Relaxed).to_be_bytes();
        let (w, h) = (w as usize, h as usize);
        Ok(bgra_to_nv12(&[b, g, r, 255].repeat(w * h), w, h, matrix).unwrap())
    }
}

fn start_colour(
    index: usize,
    colour: &Arc<AtomicU32>,
    codec: VideoCodec,
    bitrate: i64,
    sink: VideoSink,
) -> Result<Box<dyn NativeCaptureSession>, CaptureError> {
    eprintln!("{} sends {}", NAMES[index], codec.as_str());
    let config = PipelineConfig {
        codec: Some(codec),
        fps: 15,
        bitrate,
        ..PipelineConfig::default()
    };
    let colour = Colour(Arc::clone(colour));
    let open = move || Ok(Box::new(colour) as Box<dyn PictureSource>);
    let session = EncodeSession::start(config, codecs(index), open, sink)?;
    Ok(Box::new(session))
}

/// Something a client shares, without a device.
struct Painted(usize, Arc<AtomicU32>);

impl OwnVideo for Painted {
    fn top(&self, _: MediaLimits, _: bool) -> Level {
        Level {
            max_width: 1920,
            max_height: 1080,
            fps: 15,
            bitrate: 2_500_000,
        }
    }

    fn open(
        &self,
        codec: VideoCodec,
        level: Level,
        _: MediaLimits,
        sink: VideoSink,
    ) -> Result<Box<dyn NativeCaptureSession>, CaptureError> {
        start_colour(self.0, &self.1, codec, level.bitrate, sink)
    }
}

/// What a client shares and what it shows, to be changed while it runs.
fn colour(index: usize, start: u32) -> (Arc<AtomicU32>, Arc<dyn OwnVideo>) {
    let shown = Arc::new(AtomicU32::new(start));
    let video = Arc::new(Painted(index, Arc::clone(&shown)));
    (shown, video)
}

const CAMERA: u32 = 0x00c8_28c8;
const MONITOR: u32 = 0x0028_c8c8;

/// The pretend camera and screen of a client; each shows one colour.
struct Devices(usize);

struct Lens(Instant);

impl CameraFeed for Lens {
    fn latest(&self, seq: u64) -> Result<Option<CameraPicture>, CaptureError> {
        let now = self.0.elapsed().as_millis() as u64 / 50 + 1;
        let [_, r, g, b] = CAMERA.to_be_bytes();
        Ok((now > seq).then(|| CameraPicture {
            seq: now,
            width: 320,
            height: 180,
            bgra: Arc::new([b, g, r, 255].repeat(320 * 180)),
        }))
    }
}

impl CameraBackend for Devices {
    fn cameras(&self) -> Vec<Camera> {
        vec![Camera {
            id: "lens".to_owned(),
            name: "Pretend camera".to_owned(),
        }]
    }

    fn open(&self, _: &str, _: CameraFormat) -> Result<Box<dyn CameraFeed>, CaptureError> {
        Ok(Box::new(Lens(Instant::now())))
    }
}

impl NativeCaptureBackend for Devices {
    fn supported(&self) -> bool {
        true
    }

    fn monitors(&self) -> Vec<MonitorTarget> {
        vec![MonitorTarget {
            width: 320,
            height: 180,
            primary: true,
            ..MonitorTarget::default()
        }]
    }

    fn windows(&self) -> Vec<WindowTarget> {
        Vec::new()
    }

    fn cameras(&self) -> Vec<Camera> {
        Vec::new()
    }

    fn foreground_window(&self) -> u64 {
        0
    }

    fn window_state(&self, _: u64) -> (bool, bool) {
        (false, false)
    }

    fn thumbnails(&self, _: &[Source], _: i32, _: i32, _: Duration) -> HashMap<Source, Vec<u8>> {
        HashMap::new()
    }

    fn start(
        &self,
        config: CaptureConfig,
        on_frame: Box<dyn Fn(CapturedFrame) + Send + Sync>,
    ) -> Result<Box<dyn NativeCaptureSession>, CaptureError> {
        let codec = if config.vp8 {
            VideoCodec::Vp8
        } else {
            VideoCodec::H264
        };
        let sink: VideoSink = Box::new(move |frame| {
            on_frame(CapturedFrame {
                data: frame.data,
                keyframe: frame.keyframe,
                seq_header: Vec::new(),
                captured: frame.captured,
                width: frame.width as i32,
                height: frame.height as i32,
            });
        });
        let colour = Arc::new(AtomicU32::new(MONITOR));
        start_colour(self.0, &colour, codec, config.bitrate, sink)
    }

    fn start_audio(
        &self,
        _: AudioMode,
        _: u64,
        _: Box<dyn Fn(AudioPacket) + Send + Sync>,
    ) -> Result<Box<dyn NativeAudioSession>, CaptureError> {
        Err(CaptureError::AudioUnsupported)
    }
}

impl Client {
    fn tile(&self, owner: &str, slot: Slot) -> Option<&VideoTileState> {
        let mut tiles = self.server().video_tiles.iter();
        tiles.find(|t| t.owner_name == owner && t.id.ends_with(&format!("|{}", slot.as_str())))
    }

    fn watch(&mut self, owner: &str, slot: Slot, watch: bool) {
        let tile_id = self.tile(owner, slot).expect("a tile").id.clone();
        self.act(UiAction::WatchStream { tile_id, watch });
    }

    /// How many cameras and screens of other people are shown or offered.
    fn others(&self) -> usize {
        let tiles = self.server().video_tiles.iter();
        tiles.filter(|t| t.watch != StreamWatch::Own).count()
    }

    fn is(&self, owner: &str, slot: Slot, watch: StreamWatch) -> bool {
        self.tile(owner, slot).is_some_and(|t| t.watch == watch)
    }

    /// Without a window nobody else says that the tiles are on it.
    fn look_at_stage(&mut self) {
        if let Some(server) = self.bridge.ui_state_mut().active_server_mut() {
            server.center_mode = CenterViewMode::Stage;
            for tile in &mut server.video_tiles {
                tile.shown = Some([320, 180]);
            }
        }
    }

    fn shows(&self, owner: &str, slot: Slot, colour: u32) -> bool {
        let picture = self.tile(owner, slot).and_then(|t| t.picture.as_ref());
        picture.is_some_and(|p| {
            let middle = ((p.height / 2 * p.width + p.width / 2) * 4) as usize;
            let expected = &colour.to_be_bytes()[1..];
            let seen = p.rgba[middle..].iter().zip(expected);
            (p.width, p.height) == (320, 180) && seen.take(3).all(|(a, b)| a.abs_diff(*b) < 24)
        })
    }
}

/// Waits until each of these sees this colour.
async fn see(what: &str, clients: &mut [Client], expected: &[(usize, &str, Slot, u32)]) {
    let mut last = Vec::new();
    let end = Instant::now() + Duration::from_secs(60);
    until(what, clients, |all| {
        all.iter_mut().for_each(Client::look_at_stage);
        let missing = expected
            .iter()
            .filter(|(i, who, slot, colour)| !all[*i].shows(who, *slot, *colour));
        last = missing
            .map(|m| format!("{m:?}: {:?}", all[m.0].tile(m.1, m.2)))
            .collect();
        assert!(Instant::now() < end, "{what}: missing {last:#?}");
        last.is_empty()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cameras_and_screens_reach_those_who_watch() {
    const RED: u32 = 0x00c8_2828;
    const GREEN: u32 = 0x0028_b428;
    const BLUE: u32 = 0x0028_28c8;
    const GREY: u32 = 0x0080_8080;
    const YELLOW: u32 = 0x00c8_c828;
    use Slot::{Cam, Screen};

    let Some(stage) = stage().await else {
        return;
    };
    let mut everybody = everybody(&stage.dir, &stage.server.address).await;
    let clients = &mut everybody[..];
    let first = clients[0].channel("Public1");
    for client in clients.iter_mut() {
        client.act(UiAction::JoinVoiceChannel(first));
    }
    until("voice active", clients, |all| all.iter().all(Client::live)).await;

    // A camera is offered to the others and shown to nobody who did not ask.
    let (camera, source) = colour(0, RED);
    clients[0].bridge.share_video(Cam, Some(source));
    until("the camera is offered", clients, |all| {
        all[1..]
            .iter()
            .all(|c| c.is("Ada", Cam, StreamWatch::Offered))
    })
    .await;
    assert_eq!(clients[0].others(), 0);
    assert!(clients[0].is("Ada", Cam, StreamWatch::Own));
    for i in [2, 3] {
        clients[i].watch("Ada", Cam, true);
    }
    see(
        "the camera",
        clients,
        &[(2, "Ada", Cam, RED), (3, "Ada", Cam, RED)],
    )
    .await;
    assert!(clients[1].tile("Ada", Cam).unwrap().picture.is_none());

    // More streams at once, of two people; Ben can only open VP8.
    let (screen, source) = colour(0, GREEN);
    clients[0].bridge.share_video(Screen, Some(source));
    let (_, source) = colour(2, BLUE);
    clients[2].bridge.share_video(Cam, Some(source));
    until("all are offered", clients, |all| {
        all[1].server().video_tiles.len() == 3
            && all[2].is("Ada", Screen, StreamWatch::Offered)
            && all[0].is("Cleo", Cam, StreamWatch::Offered)
    })
    .await;
    clients[0].watch("Cleo", Cam, true);
    clients[2].watch("Ada", Screen, true);
    for (owner, slot) in [("Ada", Cam), ("Ada", Screen), ("Cleo", Cam)] {
        clients[1].watch(owner, slot, true);
    }
    see(
        "all streams",
        clients,
        &[
            (0, "Cleo", Cam, BLUE),
            (1, "Ada", Cam, RED),
            (1, "Ada", Screen, GREEN),
            (1, "Cleo", Cam, BLUE),
            (2, "Ada", Cam, RED),
            (2, "Ada", Screen, GREEN),
            (3, "Ada", Cam, RED),
        ],
    )
    .await;
    camera.store(YELLOW, Ordering::Relaxed);
    let yellow = [1, 2, 3].map(|i| (i, "Ada", Cam, YELLOW));
    see("the camera moves", clients, &yellow).await;
    let ada = clients[2]
        .server()
        .members
        .iter()
        .find(|m| m.nickname == "Ada");
    assert!(ada.unwrap().watching_stream);

    // What a hidden window would show is not decoded.
    clients[2].host.hide_to_tray();
    rest(clients, Duration::from_secs(1)).await;
    let before = clients[2].tile("Ada", Cam).unwrap().picture.clone();
    camera.store(RED, Ordering::Relaxed);
    see(
        "the others go on",
        clients,
        &[(1, "Ada", Cam, RED), (3, "Ada", Cam, RED)],
    )
    .await;
    rest(clients, Duration::from_secs(1)).await;
    assert!(before.is_some() && before == clients[2].tile("Ada", Cam).unwrap().picture);
    clients[2].host.show_from_tray();
    see("shown again", clients, &[(2, "Ada", Cam, RED)]).await;

    // A viewer's connection is made anew: the same streams go on by themselves.
    clients[2].bridge.voice_waker()();
    rest(clients, Duration::from_secs(2)).await;
    camera.store(GREY, Ordering::Relaxed);
    see(
        "after sleep",
        clients,
        &[(2, "Ada", Cam, GREY), (2, "Ada", Screen, GREEN)],
    )
    .await;

    // Blocking takes the streams away; afterwards they are offered again.
    let ada_id = unique_id(clients, "Ada");
    let block = |blocked| UiAction::SetUserBlocked {
        unique_id: ada_id.clone(),
        blocked,
    };
    clients[2].act(block(true));
    until("nothing of blocked people", clients, |all| {
        all[2].others() == 0
    })
    .await;
    rest(clients, Duration::from_secs(4)).await;
    assert_eq!(clients[2].others(), 0);
    clients[2].act(block(false));
    until("offered after unblocking", clients, |all| {
        all[2].is("Ada", Cam, StreamWatch::Offered)
    })
    .await;
    clients[2].watch("Ada", Cam, true);
    see("watched again", clients, &[(2, "Ada", Cam, GREY)]).await;

    // Stopped by the viewer, and by the one who shares.
    clients[2].watch("Ada", Cam, false);
    until("not watched", clients, |all| {
        let tile = all[2].tile("Ada", Cam).unwrap();
        tile.watch == StreamWatch::Offered && tile.picture.is_none()
    })
    .await;
    clients[0].bridge.share_video(Cam, None);
    until("ended for the viewers only", clients, |all| {
        all[1].is("Ada", Cam, StreamWatch::Ended)
            && all[3].is("Ada", Cam, StreamWatch::Ended)
            && all[2].tile("Ada", Cam).is_none()
    })
    .await;
    clients[1].watch("Ada", Cam, false);
    until("dismissed", clients, |all| {
        all[1].tile("Ada", Cam).is_none()
    })
    .await;
    screen.store(BLUE, Ordering::Relaxed);
    see("the screen goes on", clients, &[(1, "Ada", Screen, BLUE)]).await;

    // Another tab, and out of the channel and back.
    let other = stage.server.address.replace("127.0.0.1", "localhost");
    clients[1].act(UiAction::OpenAddServer);
    log_in(clients, 1, other).await;
    until("no streams in either tab", clients, |all| {
        let tabs = &all[1].bridge.ui_state().servers;
        tabs.iter().all(|s| s.video_tiles.is_empty())
    })
    .await;
    clients[1].act(UiAction::SelectServerTab(0));
    until("offered in the first tab", clients, |all| {
        all[1].is("Ada", Screen, StreamWatch::Offered)
    })
    .await;
    clients[1].act(UiAction::CloseServerTab(1));
    clients[3].act(UiAction::DisconnectVoice);
    until("left", clients, |all| {
        all[3].server().video_tiles.is_empty()
    })
    .await;
    clients[3].act(UiAction::JoinVoiceChannel(first));
    until("offered after joining", clients, |all| {
        all[3].is("Ada", Screen, StreamWatch::Offered)
    })
    .await;

    // The buttons: nothing runs before they are pressed, and with others in
    // the channel nothing ends before it was asked.
    let first_call = |c: &Client| c.call().unwrap().clone();
    assert!(!first_call(&clients[3]).live);
    clients[3].act(UiAction::ToggleCamera);
    clients[3].act(UiAction::StartScreenShare {
        source_id: "monitor:0".to_owned(),
        audio: AudioMode::System,
        quality: SharePreset::Hd,
        ceiling: 0,
        region: None,
    });
    until("both are offered", clients, |all| {
        let call = first_call(&all[3]);
        let free = !call.camera_busy && !call.screen_busy;
        call.live
            && free
            && all[1].is("Dan", Cam, StreamWatch::Offered)
            && all[1].is("Dan", Screen, StreamWatch::Offered)
    })
    .await;
    clients[1].watch("Dan", Cam, true);
    clients[1].watch("Dan", Screen, true);
    let chosen = [(1, "Dan", Screen, MONITOR)];
    see("the chosen screen", clients, &chosen).await;
    until("the camera", clients, |all| {
        all.iter_mut().for_each(Client::look_at_stage);
        let seen = |client: &Client| client.tile("Dan", Cam).unwrap().picture.is_some();
        seen(&all[1]) && seen(&all[3])
    })
    .await;
    clients[3].act(UiAction::ToggleScreenShare);
    assert!(first_call(&clients[3]).screen_sharing);
    confirm(&mut clients[3]);
    clients[3].act(UiAction::ToggleCamera);
    confirm(&mut clients[3]);
    until("both are off", clients, |all| {
        let call = first_call(&all[3]);
        !call.live
            && !call.camera_on
            && !call.screen_sharing
            && all[1].is("Dan", Cam, StreamWatch::Ended)
            && all[1].is("Dan", Screen, StreamWatch::Ended)
    })
    .await;

    // In a private call the pictures come without asking, in both directions.
    clients[0].act(UiAction::StartPrivateCall {
        peer_uid: unique_id(clients, "Cleo"),
        video: false,
    });
    confirm(&mut clients[0]);
    until("it rings", clients, |all| {
        all[2].call().is_some_and(|c| c.incoming_ringing)
    })
    .await;
    let call = clients[2].call().unwrap().call_id.clone();
    clients[2].act(UiAction::AcceptPrivateCall(call));
    confirm(&mut clients[2]);
    until("the call is live", clients, |all| {
        [0, 2]
            .iter()
            .all(|i| all[*i].live() && all[*i].call().unwrap().is_private_call)
    })
    .await;
    // Whatever was shared in the channel has ended with it.
    until("nothing of the channel", clients, |all| {
        all[0].server().video_tiles.is_empty() && all[2].server().video_tiles.is_empty()
    })
    .await;
    let (camera, source) = colour(0, RED);
    clients[0].bridge.share_video(Cam, Some(source));
    let (screen, source) = colour(2, GREEN);
    clients[2].bridge.share_video(Screen, Some(source));
    let both = [(2, "Ada", Cam, RED), (0, "Cleo", Screen, GREEN)];
    see("pictures in the call", clients, &both).await;
    assert!(clients[2].is("Ada", Cam, StreamWatch::Direct));
    camera.store(BLUE, Ordering::Relaxed);
    see("the call goes on", clients, &[(2, "Ada", Cam, BLUE)]).await;
    clients[2].act(block(true));
    until("blocked in the call", clients, |all| all[2].others() == 0).await;
    // Ada only sees that the picture stops: the connection is lost to her, and
    // the call would end if that lasted.
    rest(clients, Duration::from_millis(500)).await;
    screen.store(YELLOW, Ordering::Relaxed);
    for _ in 0..20 {
        clients[0].look_at_stage();
        rest(clients, Duration::from_millis(100)).await;
        assert!(!clients[0].shows("Cleo", Screen, YELLOW));
    }
    clients[2].act(block(false));
    let both = [(2, "Ada", Cam, BLUE), (0, "Cleo", Screen, YELLOW)];
    see("unblocked in the call", clients, &both).await;
    clients[0].bridge.share_video(Cam, None);
    until("the camera of the call is off", clients, |all| {
        all[2].others() == 0 && all[0].tile("Ada", Cam).is_none()
    })
    .await;
    clients[2].act(UiAction::DisconnectVoice);
    until("hung up", clients, |all| {
        all[0].call().is_none() && all[0].server().video_tiles.is_empty()
    })
    .await;

    stage.clear(everybody).await;
}
