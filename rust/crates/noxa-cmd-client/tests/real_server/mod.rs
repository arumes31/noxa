//! The real server with PostgreSQL and complete clients without windows.
//! Nothing between them is pretended, so tests with it are the proof that
//! client and server agree on every request.
//!
//! Needs `NOXA_TEST_DATABASE_URL` (a PostgreSQL where databases can be
//! created) and the binaries `noxa-server`, `noxa-migrate`, `noxa-adduser` and
//! `noxa-role-setup`, next to the test's target directory or in
//! `NOXA_TEST_BIN_DIR`; skipped without the first.

// Each test file uses its own part of this.
#![allow(dead_code)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use noxa_client::app::AppConfig;
use noxa_client::identity::IdentityManager;
use noxa_client::ratchet::{RatchetConsumer, RatchetSessionManager};
use noxa_client::runtime::ConnManager;
use noxa_client::settings::default_settings;
use noxa_client::tofu::KnownServers;
use noxa_cmd_client::bridge::{BridgeConfig, ClientUiBridge};
use noxa_cmd_client::e2ee_hooks::HostE2eeHooks;
use noxa_cmd_client::host::HeadlessWindowHost;
use noxa_netproto::device_approval_transcript;
use noxa_store::{DEVICE_KIND_DESKTOP, NewDevice, Store, quote_identifier};
use noxa_ui::{ComposerScope, UiAction};

const PASSWORD: &str = "olm-e2e-password";
pub const LONG: Duration = Duration::from_secs(240);

fn binary(name: &str) -> PathBuf {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if let Some(dir) = std::env::var_os("NOXA_TEST_BIN_DIR") {
        return PathBuf::from(dir).join(file);
    }
    // target/<profile>, wherever cargo put this test below it.
    let mut dir = std::env::current_exe().unwrap();
    while !dir.join(&file).is_file() {
        assert!(dir.pop(), "build {name} first, see the top of this file");
    }
    dir.join(file)
}

fn address() -> String {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    free.local_addr().unwrap().to_string()
}

/// A busy machine can miss the short limit of the first connection.
async fn open_store(url: &str) -> Store {
    let end = Instant::now() + LONG;
    loop {
        match Store::new(url, 2, 1, LONG).await {
            Ok(store) => return store,
            Err(err) => assert!(Instant::now() < end, "{err}"),
        }
    }
}

pub struct Server {
    dir: PathBuf,
    env: Vec<(&'static str, String)>,
    address: String,
    child: Option<Child>,
}

impl Server {
    fn new(dir: &Path, database: &str) -> Self {
        let path = |name: &str| dir.join(name).display().to_string();
        let tcp = address();
        let env = vec![
            ("NOXA_DATABASE_URL", database.to_owned()),
            ("NOXA_DEV_MODE", "true".to_owned()),
            ("NOXA_TCP_ADDR", tcp.clone()),
            ("NOXA_UDP_ADDR", address()),
            ("NOXA_FILE_ADDR", address()),
            ("NOXA_HEALTH_ADDR", address()),
            ("NOXA_QUERY_ADDR", address()),
            ("NOXA_GRPC_ADDR", address()),
            ("NOXA_WEBRTC_UDP_ADDR", address()),
            ("NOXA_FILE_ROOT", path("files")),
            ("NOXA_TLS_DIR", path("tls")),
            ("NOXA_PII_KEY_FILE", path("pii.key")),
            ("NOXA_CHAT_MASTER_KEY_FILE", path("chat.key")),
        ];
        Self {
            dir: dir.to_owned(),
            env,
            address: tcp,
            child: None,
        }
    }

    fn command(&self, name: &str) -> Command {
        let mut command = Command::new(binary(name));
        command.current_dir(&self.dir).envs(self.env.clone());
        command
    }

    fn tool(&self, name: &str, args: &[&str]) {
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
        assert!(
            output.status.success(),
            "{name}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("server.log")).unwrap_or_default()
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    /// Serves the web app from the next start on.
    pub fn with_web_app(&mut self) {
        self.env.extend([
            ("NOXA_WEB_ENABLED", "true".to_owned()),
            ("NOXA_WEB_ADDR", address()),
            ("NOXA_WEB_PUBLIC_URL", "https://chat.example".to_owned()),
            ("NOXA_WEB_TRUSTED_PROXIES", "127.0.0.1/32".to_owned()),
            ("NOXA_WEB_PUSH_ENABLED", "false".to_owned()),
        ]);
    }

    pub async fn start(&mut self) {
        let log = std::fs::File::create(self.dir.join("server.log")).unwrap();
        let mut command = self.command("noxa-server");
        command.stdout(log.try_clone().unwrap()).stderr(log);
        self.child = Some(command.spawn().unwrap());
        let end = Instant::now() + LONG;
        while tokio::net::TcpStream::connect(&self.address).await.is_err() {
            let ended = self.child.as_mut().unwrap().try_wait().unwrap();
            assert!(
                ended.is_none() && Instant::now() < end,
                "the server did not start: {}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Server {
    pub fn stop(&mut self) {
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

pub struct Client {
    folder: &'static str,
    nickname: &'static str,
    pub bridge: ClientUiBridge,
    pub hooks: Arc<HostE2eeHooks>,
}

fn identity(dir: &Path, folder: &str) -> IdentityManager {
    let dir = dir.join(folder);
    std::fs::create_dir_all(&dir).unwrap();
    IdentityManager::new(&dir, "default", "off", None)
}

impl Drop for Client {
    fn drop(&mut self) {
        self.hooks.close_all();
    }
}

impl Client {
    fn new(dir: &Path, folder: &'static str, nickname: &'static str) -> Self {
        let identity = identity(dir, folder);
        let dir = dir.join(folder);
        let mut settings = default_settings();
        settings.disable_quic = true;
        let hooks = HostE2eeHooks::new(&dir, identity.deletion_fence());
        let mut config = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
        config.e2ee_hooks = Some(Arc::clone(&hooks));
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
        Self {
            folder,
            nickname,
            bridge: ClientUiBridge::new(config),
            hooks,
        }
    }

    pub fn cm(&self) -> Arc<ConnManager> {
        let tab = &self.bridge.ui_state().active_server().unwrap().tab_id;
        self.bridge.app().require_tab_cm(tab).unwrap()
    }

    pub async fn ratchet(&self) -> Arc<RatchetSessionManager> {
        let (hooks, cm) = (Arc::clone(&self.hooks), self.cm());
        tokio::task::spawn_blocking(move || hooks.ensure_ratchet_manager(&cm).unwrap())
            .await
            .unwrap()
    }

    /// Texts of the shown conversation.
    pub fn texts(&self) -> Vec<&str> {
        let server = self.bridge.ui_state().active_server();
        server.map_or_else(Vec::new, |s| {
            s.messages.iter().map(|m| m.text.as_str()).collect()
        })
    }

    pub fn open(&mut self, peer: &str) {
        self.bridge
            .dispatch_ui_action(UiAction::OpenMemberDm(peer.to_owned()));
    }

    pub fn send(&mut self, peer: &str, text: &str) {
        self.bridge.dispatch_ui_action(UiAction::SendMessage {
            channel_id: 0,
            dm_id: Some(peer.to_owned()),
            scope: ComposerScope::Direct,
            text: text.to_owned(),
            reply_to_id: None,
        });
    }

    fn describe(&self) -> String {
        let state = self.bridge.ui_state();
        format!(
            "{}: texts {:?}\n  login error {:?} toasts {:?}",
            self.folder,
            self.texts(),
            state.login.error,
            state
                .toasts
                .iter()
                .map(|t| (&t.title, &t.body))
                .collect::<Vec<_>>(),
        )
    }
}

pub async fn until(
    what: &str,
    server: &Server,
    clients: &mut [Client],
    mut done: impl FnMut(&mut [Client]) -> bool,
) {
    let end = Instant::now() + LONG;
    loop {
        for client in clients.iter_mut() {
            client.bridge.drain_events();
        }
        if done(clients) {
            return;
        }
        if Instant::now() > end {
            let all: Vec<_> = clients.iter().map(Client::describe).collect();
            panic!("timed out: {what}\n{}\n{}", all.join("\n"), server.log());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub async fn login(server: &Server, clients: &mut [Client], i: usize) {
    let submit = |client: &mut Client| {
        client.bridge.dispatch_ui_action(UiAction::ConnectSubmit {
            addr: server.address.clone(),
            nickname: client.nickname.to_owned(),
            display_name: client.nickname.to_owned(),
            password: PASSWORD.to_owned(),
            server_password: String::new(),
            remember_password: false,
            guest_mode: false,
        });
        Instant::now()
    };
    let mut submitted = submit(&mut clients[i]);
    until("login", server, clients, |clients| {
        // Hashing the password on a busy machine can outlast the client's limit.
        let form = &clients[i].bridge.ui_state().login;
        if form.error.is_some() && !form.connecting && submitted.elapsed().as_secs() > 20 {
            submitted = submit(&mut clients[i]);
        }
        let bridge = &mut clients[i].bridge;
        if let Some(prompt) = bridge.ui_state().login.tofu_prompt.clone() {
            bridge.dispatch_ui_action(UiAction::TofuAccept {
                server_addr: prompt.server_addr,
                fingerprint: prompt.fingerprint,
            });
        }
        bridge
            .ui_state()
            .active_server()
            .is_some_and(|s| s.connected && !s.channels.is_empty())
    })
    .await;
}

/// Waits until client `i` can send and receive secure messages.
pub async fn secure(server: &Server, clients: &mut [Client], i: usize) {
    let consumer = started(server, clients, i).await;
    // The first pass publishes the keys in the background; join it.
    let ready = tokio::task::spawn_blocking(move || consumer.drain().map(drop));
    if let Err(err) = ready.await.unwrap() {
        panic!("the keys were not published: {err}\n{}", server.log());
    }
}

/// Waits until the login of client `i` started secure messaging.
pub async fn started(server: &Server, clients: &mut [Client], i: usize) -> Arc<RatchetConsumer> {
    // A new device registers itself after its first login.
    until("this device has an id", server, clients, |clients| {
        !clients[i].cm().session_snapshot().device_id.is_empty()
    })
    .await;
    let end = Instant::now() + LONG;
    // Only look: `Client::ratchet` would start what the login must start.
    loop {
        let client = &clients[i];
        if let Some(consumer) = client.hooks.active_ratchet_consumer(&client.cm()) {
            return consumer;
        }
        assert!(
            Instant::now() < end,
            "the login did not start secure messaging\n{}",
            server.log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A new database with the accounts Ada (owner) and Ben, and a server on it.
pub struct World {
    pub server: Server,
    pub store: Store,
    pub dir: PathBuf,
    /// Account ids: the public one and the one in the database.
    pub ada: (String, i64),
    pub ben: (String, i64),
    // Last: the server and the store end before their database goes.
    _scratch: Scratch,
}

/// The database and the folder of one test, removed however the test ends.
struct Scratch {
    base: String,
    database: String,
    dir: PathBuf,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let drop = format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            quote_identifier(&self.database)
        );
        let base = std::mem::take(&mut self.base);
        // A runtime cannot block on itself, so another thread does it.
        let done = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                let store = Store::new(&base, 1, 1, LONG)
                    .await
                    .map_err(|e| e.to_string())?;
                let sql = store.pool().get().await.map_err(|e| e.to_string())?;
                sql.batch_execute(&drop).await.map_err(|e| e.to_string())
            })
        })
        .join();
        if !matches!(done, Ok(Ok(()))) {
            eprintln!("the database {} stays behind: {done:?}", self.database);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl World {
    /// `None` without `NOXA_TEST_DATABASE_URL`.
    #[allow(dead_code)] // Not every test that includes this file needs it.
    pub async fn new() -> Option<Self> {
        Self::with_people(&["Ada", "Ben"]).await
    }

    /// `people` start with Ada and Ben in the order of the alphabet. They are
    /// created here because a running server keeps the database to itself.
    pub async fn with_people(people: &[&str]) -> Option<Self> {
        let base = std::env::var("NOXA_TEST_DATABASE_URL").unwrap_or_default();
        if base.trim().is_empty() {
            assert!(
                std::env::var_os("NOXA_TEST_REQUIRE_DATABASE").is_none(),
                "NOXA_TEST_DATABASE_URL is required here"
            );
            eprintln!("NOXA_TEST_DATABASE_URL not set; skipping the test with a real server");
            return None;
        }
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let database = format!("noxa_rs_olm_{}", stamp.as_nanos());
        let admin = open_store(&base).await;
        let create = format!("CREATE DATABASE {}", quote_identifier(&database));
        let sql = admin.pool().get().await.unwrap();
        sql.batch_execute(&create).await.unwrap();
        drop(sql);
        let dir = std::env::temp_dir().join(&database);
        let scratch = Scratch {
            base: base.clone(),
            database: database.clone(),
            dir: dir.clone(),
        };
        let mut url = url::Url::parse(&base).unwrap();
        url.set_path(&format!("/{database}"));
        std::fs::create_dir_all(&dir).unwrap();

        let mut server = Server::new(&dir, url.as_str());
        server.tool("noxa-migrate", &["-timeout", "10m"]);
        for &name in people {
            server.tool("noxa-adduser", &["-nickname", name, "-password-stdin"]);
        }
        let store = open_store(url.as_str()).await;
        let sql = store.pool().get().await.unwrap();
        let users = "SELECT unique_id, id FROM users ORDER BY nickname";
        let users = sql.query(users, &[]).await.unwrap();
        drop(sql);
        let [ada, ben] = [0, 1].map(|i: usize| (users[i].get(0), users[i].get(1)));
        let (ada, ben): ((String, i64), (String, i64)) = (ada, ben);
        let key = dir.join("chat.key").display().to_string();
        server.tool(
            "noxa-role-setup",
            &[
                "-owner-uid",
                &ada.0,
                "-activate",
                "-confirm",
                "ACTIVATE-ROLES-V1",
                "-chat-master-key-file",
                &key,
                "-query-timeout",
                "5m",
            ],
        );
        server.start().await;
        Some(Self {
            server,
            store,
            dir,
            ada,
            ben,
            _scratch: scratch,
        })
    }

    pub fn client(&self, folder: &'static str, nickname: &'static str) -> Client {
        Client::new(&self.dir, folder, nickname)
    }

    /// Brings the identity of the client in `from` to the new one in `to`, as an
    /// identity backup does.
    pub fn restore_identity(&self, from: &str, to: &str) {
        let (backup, _) = identity(&self.dir, from).active_identity().unwrap();
        let there = identity(&self.dir, to);
        there.adopt_imported_identity(backup, "Ada").unwrap();
    }

    /// Ends a device of Ada, as signing it out does.
    pub async fn sign_out(&self, device: &str) {
        let gone = self.store.revoke_device(&self.ada.0, device, "user");
        gone.await.unwrap();
    }

    /// A second device of Ada in `folder`, approved by the one in `ada`.
    pub async fn approve_second_device(&self, first_device: String, folder: &str) {
        let (first, _) = identity(&self.dir, "ada").active_identity().unwrap();
        let (second, _) = identity(&self.dir, folder).active_identity().unwrap();
        let approval = device_approval_transcript(
            &self.ada.0,
            &first_device,
            &second.public_key,
            &second.x25519_public,
        );
        let signature = noxa_auth::sign_challenge(&first.private_key, &approval).unwrap();
        let device = NewDevice {
            principal: self.ada.0.clone(),
            user_id: self.ada.1,
            kind: DEVICE_KIND_DESKTOP.to_owned(),
            name: "Second".to_owned(),
            ed25519_public: second.public_key.clone(),
            x25519_public: second.x25519_public.clone(),
            approved_by: first_device,
            approval_signature: signature.to_vec(),
            ..NewDevice::default()
        };
        self.store.add_device(device, 10).await.unwrap();
    }
}
