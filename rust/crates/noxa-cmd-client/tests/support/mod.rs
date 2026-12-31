//! A real server with scripted answers and a headless client for bridge tests.
// Each test binary compiles its own copy and uses a part of it.
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use noxa_auth::{Ban, User, verify_login_challenge};
use noxa_authorization::{Capability, ChannelPolicy, Role, RolePolicy};
use noxa_broadcast::{Broadcaster, Observers};
use noxa_client::app::AppConfig;
use noxa_client::identity::IdentityManager;
use noxa_client::settings::load_settings_at;
use noxa_client::tofu::KnownServers;
use noxa_client_win32::{FileDialogs, FileKind};
use noxa_cmd_client::audio_cues::RecordingAudioPlayback;
use noxa_cmd_client::bridge::{BridgeConfig, ClientUiBridge};
use noxa_cmd_client::e2ee_hooks::HostE2eeHooks;
use noxa_cmd_client::host::{DesktopWindowHost, HeadlessWindowHost};
use noxa_config::Config;
use noxa_netproto::{Frame, MessageType};
use noxa_server::{
    AuthBackend, BackendError, Client, Deps, DispatchError, ExtensionDispatcher,
    StaticRoleAuthority, TcpServer,
};
use noxa_state::{Channel, Manager as StateManager};
use noxa_tlscert::ensure as ensure_tls_cert;
use noxa_ui::UiAction;

pub const PASSWORD: &str = "bridge-test-password";
pub const CHANNEL: i64 = 10;

pub fn temp_dir(prefix: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "noxa-{prefix}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

/// What the server does with a request.
pub enum Reply {
    Silence,
    Answer(Frame),
    /// Answers by the content of the request.
    With(Box<dyn Fn(&Frame) -> Frame + Send>),
}

/// Records every request that reaches the server and answers as scripted.
/// Requests without a script are refused.
#[derive(Default)]
pub struct Script {
    pub seen: Mutex<Vec<(MessageType, Vec<u8>)>>,
    pub replies: Mutex<HashMap<MessageType, Reply>>,
    /// Public keys of other people, by account ID.
    pub keys: Mutex<HashMap<String, String>>,
}

impl Script {
    pub fn on(&self, request: MessageType, reply: Reply) {
        self.replies.lock().unwrap().insert(request, reply);
    }

    pub fn count(&self, request: MessageType) -> usize {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter(|(mt, _)| *mt == request).count()
    }
}

#[async_trait]
impl ExtensionDispatcher for Script {
    async fn dispatch(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        msg_type: MessageType,
        frame: &Frame,
    ) -> Result<bool, DispatchError> {
        self.seen
            .lock()
            .unwrap()
            .push((msg_type, frame.payload.clone()));
        let answer = match self.replies.lock().unwrap().get(&msg_type) {
            Some(Reply::Answer(frame)) => Some(frame.clone()),
            Some(Reply::With(answer)) => Some(answer(frame)),
            Some(Reply::Silence) => return Ok(true),
            None => None,
        };
        if let Some(frame) = answer {
            server
                .write_frame_with_ceiling(client, &frame, Duration::from_secs(5))
                .await?;
        } else {
            server
                .send_error_for(client, msg_type, 403, "refused by the test server")
                .await?;
        }
        Ok(true)
    }

    fn capabilities(&self, _server: &TcpServer) -> Vec<&'static str> {
        vec![
            noxa_netproto::CAPABILITY_AUDIO_STATE,
            noxa_netproto::CAPABILITY_DEVICES,
            noxa_netproto::CAPABILITY_LINK_PREVIEW,
            noxa_netproto::CAPABILITY_STREAM_VIDEO_QUALITY,
        ]
    }
}

struct OneUser {
    script: Arc<Script>,
    user: User,
    public_key: String,
}

#[async_trait]
impl AuthBackend for OneUser {
    async fn authenticate_identifier(
        &self,
        identifier: &str,
        password: &str,
    ) -> Result<Option<User>, BackendError> {
        let known = identifier == self.user.nickname || identifier == self.user.unique_id;
        Ok((known && password == PASSWORD).then(|| self.user.clone()))
    }

    async fn authenticate_identity_challenge(
        &self,
        unique_id: &str,
        server_binding: &str,
        challenge: &[u8],
        signature: &[u8],
    ) -> Result<(String, bool), BackendError> {
        self.lookup_user(unique_id).await?;
        let ok =
            verify_login_challenge(&self.public_key, server_binding, challenge, signature).is_ok();
        Ok((self.public_key.clone(), ok))
    }

    async fn lookup_user(&self, unique_id: &str) -> Result<User, BackendError> {
        if unique_id == self.user.unique_id {
            Ok(self.user.clone())
        } else {
            Err(BackendError::UserNotFound)
        }
    }

    async fn lookup_user_by_public_key(&self, public_key: &str) -> Result<User, BackendError> {
        if public_key == self.public_key {
            Ok(self.user.clone())
        } else {
            Err(BackendError::UserNotFound)
        }
    }

    async fn lookup_active_ban(
        &self,
        _unique_id: &str,
        _ip: &str,
    ) -> Result<Option<Ban>, BackendError> {
        Ok(None)
    }

    async fn bind_public_key(
        &self,
        _user_id: i64,
        _public_key: &str,
        _proven: bool,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_e2e_public_key(
        &self,
        _user_id: i64,
        _public_key: &str,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn get_e2e_public_key(&self, unique_id: &str) -> Result<String, BackendError> {
        let keys = self.script.keys.lock().unwrap();
        Ok(keys.get(unique_id).cloned().unwrap_or_default())
    }
}

pub struct TestServer {
    pub script: Arc<Script>,
    pub addr: String,
    pub fingerprint: String,
    server: Arc<TcpServer>,
    dir: PathBuf,
}

impl TestServer {
    pub async fn stop(&self) {
        let _ = self.server.shutdown(Duration::from_secs(5)).await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// File dialogs in which nobody chooses a file.
#[derive(Default)]
pub struct Dialogs(AtomicUsize);

impl Dialogs {
    /// How often one was opened.
    pub fn asked(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

impl FileDialogs for Dialogs {
    fn pick_files(&self, _: &str, _: FileKind) -> Result<Vec<PathBuf>, String> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(Vec::new())
    }

    fn pick_folder(&self, _: &str) -> Result<Option<PathBuf>, String> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(None)
    }

    fn save_file(&self, _: &str, _: &str) -> Result<Option<PathBuf>, String> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(None)
    }

    fn open_file(&self, _: &Path) -> Result<(), String> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

/// A headless client whose identity owns every server it starts.
pub struct TestClient {
    pub bridge: ClientUiBridge,
    pub host: Arc<HeadlessWindowHost>,
    pub audio: Arc<RecordingAudioPlayback>,
    pub dialogs: Arc<Dialogs>,
    pub dir: PathBuf,
    /// Shown to others instead of the account name "Owner".
    pub display_name: String,
    user: User,
    public_key: String,
    known: Arc<KnownServers>,
}

impl TestClient {
    pub fn new(prefix: &str) -> Self {
        Self::with(prefix, |cfg| {
            cfg.app_config.settings.reconnect_on_loss = false;
        })
    }

    pub fn with(prefix: &str, change: impl FnOnce(&mut BridgeConfig)) -> Self {
        Self::start(temp_dir(prefix), change)
    }

    /// A client that can also send private and group messages.
    pub fn with_private_messages(prefix: &str) -> Self {
        Self::with(prefix, |cfg| {
            let app = &mut cfg.app_config;
            app.settings.reconnect_on_loss = false;
            let fence = app.identity_manager.as_ref().unwrap().deletion_fence();
            let dir = app.config_dir.as_ref().unwrap();
            cfg.e2ee_hooks = Some(HostE2eeHooks::new(dir, fence));
        })
    }

    /// A client with the data of `dir`, which may come from an earlier one.
    pub fn start(dir: PathBuf, change: impl FnOnce(&mut BridgeConfig)) -> Self {
        let identities = IdentityManager::new(&dir, "default", "off", None);
        let (identity, _) = identities.active_identity().expect("client identity");
        let user = User {
            id: 42,
            unique_id: identity.unique_id().expect("client uid"),
            nickname: "Owner".to_owned(),
            display_name: "Owner".to_owned(),
            is_bot: false,
        };
        let known = Arc::new(KnownServers::load_at(dir.join("known_servers.json")));
        let host = Arc::new(HeadlessWindowHost::default());
        let mut settings = load_settings_at(&dir.join("settings.json"));
        settings.disable_quic = true;
        let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
        let audio = Arc::new(RecordingAudioPlayback::new());
        cfg.audio_playback = Arc::clone(&audio) as _;
        let dialogs = Arc::new(Dialogs::default());
        cfg.file_dialogs = Some(Arc::clone(&dialogs) as Arc<dyn FileDialogs>);
        cfg.app_config = AppConfig {
            settings,
            settings_path: Some(dir.join("settings.json")),
            config_dir: Some(dir.clone()),
            known_servers: Some(Arc::clone(&known)),
            identity_manager: Some(identities),
            ..AppConfig::default()
        };
        change(&mut cfg);
        Self {
            bridge: ClientUiBridge::new(cfg),
            host,
            audio,
            dialogs,
            public_key: identity.public_key.clone(),
            display_name: "Owner".to_owned(),
            dir,
            user,
            known,
        }
    }

    /// Tells the tab, as the server does after a join, that its own client moved.
    pub fn own_client_moved(&mut self, tab: &str, channel_id: i64) {
        let me = self.bridge.app().tab_cm_by_id(tab).unwrap();
        let data = serde_json::json!({
            "client_id": me.client_id_snapshot(),
            "channel_id": channel_id,
        });
        self.bridge.apply_app_event_for_tab(
            Some(tab),
            "event",
            &serde_json::json!({"type": "user_moved", "data": data}),
        );
    }

    /// How often the own arrival in a channel was spoken or played.
    pub fn own_joins_heard(audio: &RecordingAudioPlayback) -> usize {
        let played = audio.played();
        let join = |s: &str| s.contains("channel_join");
        played
            .iter()
            .filter(|(cue, _)| join(cue.id) || join(&cue.relative_asset_path))
            .count()
    }

    pub async fn until_own_join_is_heard(&mut self) {
        let audio = Arc::clone(&self.audio);
        self.until("the announcement", 15, move |_| {
            Self::own_joins_heard(&audio) == 1
        })
        .await;
    }

    /// Starts a server, connects a new tab to it and returns the tab's ID.
    pub async fn connect(&mut self, change: impl FnOnce(&mut Deps)) -> (TestServer, String) {
        let dir = temp_dir("bridge-server");
        let (cert, fingerprint) = ensure_tls_cert(
            &dir,
            Some(&dir.join("server.crt")),
            Some(&dir.join("server.key")),
            &["127.0.0.1", "localhost"],
        )
        .expect("test certificate");
        let state = Arc::new(StateManager::new());
        state.add_channel(Channel {
            channel_id: CHANNEL,
            name: "Lobby".to_owned(),
            ..Default::default()
        });
        let script = Arc::new(Script::default());
        let mut deps = Deps {
            auth: Some(Arc::new(OneUser {
                script: Arc::clone(&script),
                user: self.user.clone(),
                public_key: self.public_key.clone(),
            })),
            broadcast: Some(Broadcaster::new(
                Some(Arc::clone(&state)),
                Observers::default(),
            )),
            state: Some(state),
            authority: Some(Arc::new(StaticRoleAuthority::new(RolePolicy {
                revision: 1,
                owner_id: self.user.id,
                everyone_id: 1,
                roles: vec![Role {
                    id: 1,
                    name: "@everyone".to_owned(),
                    permissions: vec![Capability::CONNECT, Capability::VIEW_CHANNEL],
                    ..Default::default()
                }],
                channels: vec![ChannelPolicy {
                    channel_id: CHANNEL,
                    ..Default::default()
                }],
                ..Default::default()
            }))),
            extension_dispatcher: Some(Arc::clone(&script) as Arc<dyn ExtensionDispatcher>),
            ..Deps::default()
        };
        change(&mut deps);
        let mut cfg = Config::default();
        cfg.tcp_addr = "127.0.0.1:0".to_owned();
        cfg.tls_enabled = true;
        cfg.quic_enabled = false;
        cfg.dev_mode = true;
        cfg.allow_anonymous = true;
        let server = TcpServer::new(cfg, deps);
        server.use_tls_material(cert, fingerprint.clone());
        let run = Arc::clone(&server);
        tokio::spawn(async move { run.start().await });
        server.wait_started().await;
        let addr = server.local_addr().expect("server address").to_string();
        let server = TestServer {
            script,
            addr: addr.clone(),
            fingerprint,
            server,
            dir,
        };
        let tab_id = self.join(&server, &addr, false).await;
        (server, tab_id)
    }

    /// Connects a new tab to a running server through `addr`.
    pub async fn join(&mut self, server: &TestServer, addr: &str, guest: bool) -> String {
        self.known
            .trust(addr, &server.fingerprint)
            .expect("trust server");
        self.sign_in(addr, guest).await
    }

    /// Signs in by hand to a server that is already trusted.
    pub async fn sign_in(&mut self, addr: &str, guest: bool) -> String {
        let addr = addr.to_owned();
        let name = if guest { "Guest" } else { "Owner" }.to_owned();
        self.bridge.dispatch_ui_action(UiAction::ConnectSubmit {
            addr: addr.clone(),
            display_name: if guest {
                name.clone()
            } else {
                self.display_name.clone()
            },
            nickname: name,
            password: if guest {
                String::new()
            } else {
                PASSWORD.to_owned()
            },
            server_password: String::new(),
            remember_password: false,
            guest_mode: guest,
        });
        let want = addr.clone();
        self.until("the connection", 20, move |bridge| {
            // The channels can arrive before the login is reported as done.
            let ui = bridge.ui_state();
            !ui.login.connecting
                && ui.active_server().is_some_and(|s| {
                    s.connected && s.addr == want && s.channels.iter().any(|c| c.id == CHANNEL)
                })
        })
        .await;
        let tab = self.bridge.ui_state().active_server().unwrap();
        tab.tab_id.clone()
    }

    /// Handles events until `done`; fails with the visible messages when it takes too long.
    pub async fn until(
        &mut self,
        what: &str,
        secs: u64,
        mut done: impl FnMut(&ClientUiBridge) -> bool,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            self.bridge.drain_events();
            if done(&self.bridge) {
                return;
            }
            let ui = self.bridge.ui_state();
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}; login error {:?}, admin status {:?}, toasts {:?}",
                ui.login.error,
                ui.admin_panel.status_message,
                ui.toasts
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub fn tab_connected(&self, tab_id: &str) -> bool {
        self.bridge
            .app()
            .tab_cm_by_id(tab_id)
            .is_some_and(|cm| cm.connected())
    }

    pub async fn close(mut self) {
        self.bridge.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
