#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use noxa_auth::{Ban, User, verify_login_challenge};
use noxa_authorization::{Capability, ChannelPolicy, Role, RolePolicy};
use noxa_broadcast::{Broadcaster, Observers};
use noxa_chatcrypto::load_kek_ring;
use noxa_client::app::AppConfig;
use noxa_client::desktop::{
    DisplayCapturePower, DisplayCapturePowerBackend, GamingOverlayBackend, GamingOverlayController,
    GamingOverlayMonitor, GamingOverlaySnapshot, GamingOverlayWindow, NATIVE_TOAST_PREFIX,
    ToastBackend, UPDATE_SUPERVISOR_ARGUMENT, WinToast, WinToastAppData, WinToastError,
    WinToastUserData,
};
use noxa_client::identity::IdentityManager;
use noxa_client::settings::default_settings;
use noxa_client::tofu::KnownServers;
use noxa_cmd_client::audio_cues::{
    AudioCueResolver, RecordingAudioPlayback, is_safe_wav_relpath, is_valid_wav_header,
};
use noxa_cmd_client::bridge::{BridgeConfig, ClientUiBridge};
use noxa_cmd_client::cli::{CliCommand, ClientLaunchConfig, parse_cli_args, parse_protocol_url};
use noxa_cmd_client::host::{DesktopWindowHost, HeadlessWindowHost, dispatch_cli, run_client_app};
use noxa_config::Config;
use noxa_server::{
    AuthBackend, BackendError, ChatContentExtension, ChatKeyManager, ChatKeySealer, ChatStore,
    ContentStoreError, Deps, ExtensionDispatcher, ScopeKeyStore, StaticRoleAuthority, TcpServer,
};
use noxa_state::{Channel, Manager as StateManager};
use noxa_store::{ChatMessage, LegacyChatRow, PinnedMessage, ScopeKey};
use noxa_tlscert::ensure as ensure_tls_cert;
use noxa_ui::{
    CenterViewMode, ComposerScope, DialogState, SettingsTab, SpeechLocale, ThemeId, UiAction,
};
use serde_json::json;
use time::OffsetDateTime;

fn temp_test_dir(prefix: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "noxa-cmd-client-{prefix}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn repo_root_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("rust dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

// =========================================================================
// 1. CLI Parsing, Diagnostics, Supervisor Mode & Protocol URL Tests
// =========================================================================

#[tokio::test]
async fn cli_version_help_supervisor_and_diagnostics() {
    // --version and -version
    for flag in ["--version", "-version"] {
        let mut out = Vec::new();
        dispatch_cli(&["noxa-client", flag], &mut out)
            .await
            .expect("version dispatch");
        let text = String::from_utf8(out).expect("utf8");
        assert_eq!(text.trim(), noxa_version::string());
    }

    // --noxa-update-supervisor detection & clean execution
    let parsed = parse_cli_args(&["noxa-client", UPDATE_SUPERVISOR_ARGUMENT]).expect("parse");
    assert!(matches!(parsed, CliCommand::UpdateSupervisor { .. }));
    let mut sup_out = Vec::new();
    dispatch_cli(&["noxa-client", UPDATE_SUPERVISOR_ARGUMENT], &mut sup_out)
        .await
        .expect("supervisor dispatch");
    let sup_text = String::from_utf8(sup_out).expect("utf8");
    assert!(sup_text.contains("update supervisor completed"));

    // --print-diagnostics includes version, paths, catalog counts, capabilities, no secrets
    let data_dir = temp_test_dir("diag");
    let assets_dir = repo_root_dir().join("client/frontend/src/assets");
    let mut diag_out = Vec::new();
    dispatch_cli(
        &[
            "noxa-client",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--assets-dir",
            assets_dir.to_str().unwrap(),
            "--print-diagnostics",
        ],
        &mut diag_out,
    )
    .await
    .expect("diagnostics dispatch");
    let diag_text = String::from_utf8(diag_out).expect("utf8");
    assert!(diag_text.contains(&noxa_version::string()));
    assert!(diag_text.contains("sound_cues:         33"));
    assert!(diag_text.contains("speech_cues_en:     129"));
    assert!(diag_text.contains("speech_cues_de:     129"));
    assert!(diag_text.contains("headless_egui=true"));
    assert!(!diag_text.contains("PRIVATE KEY"));
    assert!(!diag_text.contains("password"));

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn cli_protocol_url_and_invalid_args() {
    let url = parse_protocol_url("noxa://voice.example.com:9987/invite/42#tok123")
        .expect("valid protocol url");
    assert_eq!(url.server_addr, "voice.example.com:9987");
    assert_eq!(url.path, "/invite/42");
    assert_eq!(url.fragment.as_deref(), Some("tok123"));

    let upper = parse_protocol_url("NOXA://127.0.0.1:4433").expect("case-insensitive scheme");
    assert_eq!(upper.server_addr, "127.0.0.1:4433");

    // Reject invalid protocol URLs (wrong scheme, spaces, quotes, backslash, userinfo)
    assert!(parse_protocol_url("https://example.com").is_err());
    assert!(parse_protocol_url("noxa://").is_err());
    assert!(parse_protocol_url("noxa://host with space").is_err());
    assert!(parse_protocol_url("noxa://host\"--flag").is_err());
    assert!(parse_protocol_url("noxa://user:pass@example.com:9987").is_err());

    // CLI parsing accepts valid noxa:// and --connect, rejects unknown flags & garbage
    let cmd = parse_cli_args(&[
        "noxa-client",
        "--headless",
        "--connect",
        "127.0.0.1:9987",
        "noxa://example.com:9987/invite/1",
    ])
    .expect("parse valid args");
    match cmd {
        CliCommand::Run(cfg) => {
            assert!(cfg.headless);
            assert_eq!(cfg.connect_addr.as_deref(), Some("127.0.0.1:9987"));
            assert_eq!(
                cfg.protocol_url.as_ref().map(|u| u.server_addr.as_str()),
                Some("example.com:9987")
            );
        }
        other => panic!("expected Run, got {other:?}"),
    }

    assert!(parse_cli_args(&["noxa-client", "--unknown-flag"]).is_err());
    assert!(parse_cli_args(&["noxa-client", "--data-dir"]).is_err());
    assert!(parse_cli_args(&["noxa-client", "--connect"]).is_err());
    assert!(parse_cli_args(&["noxa-client", "random-positional-arg"]).is_err());
}

#[tokio::test]
async fn cli_headless_smoke_run_and_single_instance_lock() {
    let data_dir = temp_test_dir("headless-smoke");
    let cfg = ClientLaunchConfig {
        data_dir: Some(data_dir.clone()),
        assets_dir: Some(repo_root_dir().join("client/frontend/src/assets")),
        headless: true,
        max_frames: 3,
        ..Default::default()
    };
    let host = Arc::new(HeadlessWindowHost::default());
    let outcome = run_client_app(&cfg, host).await.expect("run client app");
    assert!(outcome.single_instance_acquired);
    assert_eq!(outcome.summary.frames_rendered, 3);
    assert_eq!(outcome.data_dir, data_dir);

    // After clean shutdown, lock is released so a subsequent run also acquires it.
    let host2 = Arc::new(HeadlessWindowHost::default());
    let outcome2 = run_client_app(&cfg, host2).await.expect("second run");
    assert!(outcome2.single_instance_acquired);
    assert_eq!(outcome2.summary.frames_rendered, 3);

    let _ = std::fs::remove_dir_all(&data_dir);
}

// =========================================================================
// 2. Local Audio & Speech WAV Asset Resolver Tests
// =========================================================================

#[test]
fn audio_cue_resolver_maps_catalog_and_blocks_traversal() {
    let resolver = AudioCueResolver::from_repo_root(&repo_root_dir());
    assert_eq!(AudioCueResolver::catalog_counts(), (33, 129, 129));

    let dm = resolver.resolve_sound("dm").expect("resolve dm sound");
    assert_eq!(dm.relative_asset_path, "sounds/dm.wav");
    assert!(dm.resolved_path.as_ref().is_some_and(|p| p.is_file()));
    let wav = resolver
        .load_wav_bytes(&dm.relative_asset_path)
        .expect("load real dm.wav");
    assert!(is_valid_wav_header(&wav));

    let speech_en = resolver
        .resolve_speech(SpeechLocale::En, "connected")
        .or_else(|| {
            noxa_ui::SPEECH_CATALOG_EN
                .first()
                .and_then(|c| resolver.resolve_speech(SpeechLocale::En, c.id))
        })
        .expect("resolve EN speech cue");
    assert!(speech_en.relative_asset_path.starts_with("speech/en/"));
    let en_bytes = resolver
        .load_wav_bytes(&speech_en.relative_asset_path)
        .expect("load real EN speech wav");
    assert!(is_valid_wav_header(&en_bytes));

    let speech_de = noxa_ui::SPEECH_CATALOG_DE
        .first()
        .and_then(|c| resolver.resolve_speech(SpeechLocale::De, c.id))
        .expect("resolve DE speech cue");
    assert!(speech_de.relative_asset_path.starts_with("speech/de/"));
    let de_bytes = resolver
        .load_wav_bytes(&speech_de.relative_asset_path)
        .expect("load real DE speech wav");
    assert!(is_valid_wav_header(&de_bytes));

    // Path traversal & invalid extension rejection
    assert!(!is_safe_wav_relpath("../sounds/dm.wav"));
    assert!(!is_safe_wav_relpath("/etc/passwd.wav"));
    assert!(!is_safe_wav_relpath("sounds\\dm.wav"));
    assert!(!is_safe_wav_relpath("sounds/dm.txt"));
    assert!(!is_safe_wav_relpath("sounds/.hidden.wav"));
    assert!(resolver.load_wav_bytes("../sounds/dm.wav").is_err());
    assert!(resolver.load_wav_bytes("sounds/not_real.wav").is_err());
}

// =========================================================================
// 3. Full ClientUiBridge Unit & Desktop Controller Integration Tests
// =========================================================================

struct RecordingToastBackend {
    shown: Mutex<Vec<WinToast>>,
    callback: Mutex<Option<noxa_client::desktop::ToastActivationCallback>>,
}

impl RecordingToastBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            shown: Mutex::new(Vec::new()),
            callback: Mutex::new(None),
        })
    }

    fn shown_count(&self) -> usize {
        self.shown.lock().unwrap().len()
    }
}

impl ToastBackend for RecordingToastBackend {
    fn register(&self, _data: &WinToastAppData) -> Result<(), WinToastError> {
        Ok(())
    }

    fn show(&self, _app_id: &str, toast: &WinToast) -> Result<(), WinToastError> {
        self.shown.lock().unwrap().push(toast.clone());
        Ok(())
    }

    fn remove(&self, _app_id: &str, _group: &str, _tag: &str) -> Result<(), WinToastError> {
        Ok(())
    }

    fn clear(&self, _app_id: &str) -> Result<(), WinToastError> {
        Ok(())
    }

    fn set_callback(&self, cb: Option<noxa_client::desktop::ToastActivationCallback>) {
        *self.callback.lock().unwrap() = cb;
    }
}

struct RecordingOverlayWindow {
    updates: Mutex<Vec<GamingOverlaySnapshot>>,
    closed: AtomicBool,
}

impl GamingOverlayWindow for RecordingOverlayWindow {
    fn update(&self, snapshot: GamingOverlaySnapshot) {
        self.updates.lock().unwrap().push(snapshot);
    }

    fn preview(&self, snapshot: GamingOverlaySnapshot) {
        self.updates.lock().unwrap().push(snapshot);
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }
}

struct RecordingOverlayBackend {
    window: Arc<RecordingOverlayWindow>,
}

impl RecordingOverlayBackend {
    fn new() -> (Arc<Self>, Arc<RecordingOverlayWindow>) {
        let window = Arc::new(RecordingOverlayWindow {
            updates: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        (
            Arc::new(Self {
                window: Arc::clone(&window),
            }),
            window,
        )
    }
}

impl GamingOverlayBackend for RecordingOverlayBackend {
    fn available(&self) -> bool {
        true
    }

    fn monitors(&self) -> Vec<GamingOverlayMonitor> {
        vec![GamingOverlayMonitor {
            id: "primary".to_owned(),
            name: "Primary".to_owned(),
            primary: true,
            width: 1920,
            height: 1080,
            ..Default::default()
        }]
    }

    fn create_window(&self) -> Result<Arc<dyn GamingOverlayWindow>, String> {
        Ok(Arc::clone(&self.window) as Arc<dyn GamingOverlayWindow>)
    }
}

struct RecordingPowerBackend {
    shut_down: AtomicBool,
}

impl DisplayCapturePowerBackend for RecordingPowerBackend {
    fn create(&self) -> Result<usize, String> {
        Ok(1)
    }
    fn set(&self, _handle: usize, _kind: u32) -> Result<(), String> {
        Ok(())
    }
    fn clear(&self, _handle: usize, _kind: u32) -> Result<(), String> {
        Ok(())
    }
    fn close(&self, _handle: usize) -> Result<(), String> {
        Ok(())
    }
    fn state(&self) -> Result<(u64, bool), String> {
        Ok((0, false))
    }
    fn shutdown(&self) -> Result<(), String> {
        self.shut_down.store(true, Ordering::Release);
        Ok(())
    }
}

#[tokio::test]
async fn bridge_projection_actions_controllers_settings_and_shutdown() {
    let data_dir = temp_test_dir("bridge-unit");
    let host = Arc::new(HeadlessWindowHost::default());
    let audio = Arc::new(RecordingAudioPlayback::new());
    let toast_backend = RecordingToastBackend::new();
    let (overlay_backend, overlay_win) = RecordingOverlayBackend::new();
    let power_backend = Arc::new(RecordingPowerBackend {
        shut_down: AtomicBool::new(false),
    });

    let mut settings = default_settings();
    settings.gaming_overlay = true;
    settings.play_sounds = true;
    let settings_path = data_dir.join("settings.json");

    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    cfg.app_config = AppConfig {
        settings,
        settings_path: Some(settings_path.clone()),
        config_dir: Some(data_dir.clone()),
        known_servers: Some(Arc::new(KnownServers::load_at(
            data_dir.join("known_servers.json"),
        ))),
        identity_manager: Some(IdentityManager::new(&data_dir, "default", "off", None)),
        ..AppConfig::default()
    };
    cfg.audio_cues = AudioCueResolver::from_repo_root(&repo_root_dir());
    cfg.audio_playback = Arc::clone(&audio) as Arc<dyn noxa_cmd_client::AudioPlaybackBackend>;
    cfg.toast_backend = Some(Arc::clone(&toast_backend) as Arc<dyn ToastBackend>);
    cfg.gaming_overlay = Some(Arc::new(GamingOverlayController::new(overlay_backend)));
    cfg.display_power = Some(Arc::new(DisplayCapturePower::new(
        Arc::clone(&power_backend) as Arc<dyn DisplayCapturePowerBackend>,
    )));

    let mut bridge = ClientUiBridge::new(cfg);
    assert!(bridge.toasts().init("noxa-client", ""));

    // 1. TOFU mismatch & rejection
    bridge.apply_app_event(
        "tofu_mismatch",
        &json!({
            "server_addr": "voice.test:9987",
            "fingerprint": "aa:bb:cc",
            "previous_fingerprint": "11:22:33"
        }),
    );
    let tofu = bridge
        .ui_state()
        .login
        .tofu_prompt
        .as_ref()
        .expect("tofu prompt populated");
    assert!(tofu.is_mismatch());
    assert_eq!(tofu.previous_fingerprint.as_deref(), Some("11:22:33"));

    bridge.dispatch_ui_action(UiAction::TofuReject {
        server_addr: "voice.test:9987".to_owned(),
    });
    assert!(bridge.ui_state().login.tofu_prompt.is_none());
    assert!(bridge.ui_state().login.error.is_some());

    // 2. Server rules prompt & accept
    bridge.apply_app_event(
        "server_rules",
        &json!({
            "hash": "rules-v2",
            "text": "Be kind and verify safety numbers.",
            "accepted": false
        }),
    );
    assert_eq!(
        bridge
            .ui_state()
            .login
            .rules_prompt
            .as_ref()
            .map(|r| r.version.as_str()),
        Some("rules-v2")
    );
    bridge.dispatch_ui_action(UiAction::AcceptServerRules {
        version: "rules-v2".to_owned(),
    });
    assert!(bridge.ui_state().login.rules_prompt.is_none());

    // 3. Snapshot -> channel tree + members + voice state
    bridge.apply_app_event(
        "snapshot",
        &json!({
            "server_name": "Arctic Guild",
            "server_version": "0.7.1",
            "root_channels": [
                {
                    "id": 10,
                    "parent_id": 0,
                    "name": "Lobby",
                    "topic": "Welcome",
                    "clients": [
                        {
                            "client_id": "c-peer",
                            "unique_id": "uid-peer",
                            "nickname": "PeerAlice",
                            "channel_id": 10,
                            "speaking": true
                        }
                    ],
                    "children": [
                        {
                            "id": 11,
                            "parent_id": 10,
                            "name": "Raid",
                            "clients": [],
                            "children": []
                        }
                    ]
                }
            ]
        }),
    );
    assert!(!bridge.ui_state().show_login);
    let srv = bridge.ui_state().active_server().expect("active server");
    assert_eq!(srv.label, "Arctic Guild");
    assert_eq!(srv.channels.len(), 2);
    assert_eq!(srv.channels[1].depth, 1);
    assert_eq!(srv.members.len(), 1);
    assert!(srv.members[0].speaking);

    // 4. Join voice, mute, deafen, PTT -> syncs TrayController + GamingOverlayController + audio cues
    bridge.dispatch_ui_action(UiAction::JoinVoiceChannel(10));
    assert!(bridge.tray().status().in_channel);
    assert!(!overlay_win.updates.lock().unwrap().is_empty());

    bridge.dispatch_ui_action(UiAction::ToggleMicMute);
    assert!(bridge.tray().status().muted);

    bridge.dispatch_ui_action(UiAction::ToggleDeafen);
    assert!(bridge.tray().status().deafened);
    assert!(bridge.tray().status().muted);

    bridge.dispatch_ui_action(UiAction::SetPttActive(true));
    assert!(bridge.tray().status().speaking);
    bridge.dispatch_ui_action(UiAction::SetPttActive(false));
    assert!(!bridge.tray().status().speaking);

    // 5. Chat & DM projection + NativeToastManager + audio cues
    bridge.apply_app_event(
        "dm_message",
        &json!({
            "id": 501,
            "from_unique_id": "uid-peer",
            "from": "PeerAlice",
            "text": "Hey, are you ready?",
            "direct": true
        }),
    );
    let srv = bridge.ui_state().active_server().expect("srv");
    assert_eq!(srv.messages.len(), 1);
    assert_eq!(srv.dm_conversations.len(), 1);
    assert_eq!(srv.dm_conversations[0].unread_count, 1);
    assert_eq!(bridge.tray().status().unread, 1);
    assert_eq!(toast_backend.shown_count(), 1);
    assert!(audio.played().iter().any(|(c, _)| c.id == "dm"));

    // Selecting DM clears unread count
    bridge.dispatch_ui_action(UiAction::SelectDmConversation("uid-peer".to_owned()));
    assert_eq!(
        bridge.ui_state().active_server().unwrap().center_mode,
        CenterViewMode::DirectMessages
    );
    assert_eq!(bridge.tray().status().unread, 0);

    // 6. Settings save + persistence + revert
    bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::AppearanceThemes));
    assert_eq!(bridge.ui_state().dialog, DialogState::Settings);
    bridge.dispatch_ui_action(UiAction::ApplyTheme(ThemeId::ConsoleDark));
    bridge.dispatch_ui_action(UiAction::CloseDialog);
    // Cancel reverted uncommitted theme change
    assert_ne!(
        bridge.ui_state().settings_draft.settings.theme,
        ThemeId::ConsoleDark.as_str()
    );

    let mut next_settings = bridge.app().get_settings();
    next_settings.theme = ThemeId::ArcticDark.as_str().to_owned();
    next_settings.window_opacity = 85;
    next_settings.always_on_top = true;
    bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(next_settings)));
    assert_eq!(host.opacity(), 85);
    assert!(host.is_always_on_top());
    assert!(settings_path.is_file());

    // 7. Window controls & external URL validation
    bridge.dispatch_ui_action(UiAction::WindowMinimize);
    assert!(host.is_minimized());
    bridge.dispatch_ui_action(UiAction::WindowToggleMaximize);
    assert!(host.is_maximized());
    assert!(bridge.ui_state().window_maximized);
    bridge.dispatch_ui_action(UiAction::WindowStartDrag);
    assert_eq!(host.drag_count(), 1);

    bridge.dispatch_ui_action(UiAction::OpenLinkUrl("https://example.com/docs".to_owned()));
    bridge.dispatch_ui_action(UiAction::OpenLinkUrl("javascript:alert(1)".to_owned()));
    bridge.dispatch_ui_action(UiAction::OpenLinkUrl("file:///etc/passwd".to_owned()));
    assert_eq!(host.opened_urls(), vec!["https://example.com/docs"]);

    // Close-to-tray keeps window alive when enabled, closes when disabled
    let _ = bridge.app().update_settings(|s| s.close_to_tray = true);
    bridge.dispatch_ui_action(UiAction::WindowClose);
    assert!(host.is_hidden());
    assert!(!host.is_close_requested());

    let _ = bridge.app().update_settings(|s| s.close_to_tray = false);
    bridge.dispatch_ui_action(UiAction::WindowClose);
    assert!(host.is_close_requested());

    // 8. Native toast activation routes to DM view
    bridge.toasts().handle_activation(
        &format!("{NATIVE_TOAST_PREFIX}open:expired"),
        &[] as &[WinToastUserData],
        std::time::Instant::now(),
    );
    assert!(host.focus_count() >= 1);

    // 9. Password redaction in Debug output
    let submit = UiAction::ConnectSubmit {
        addr: "127.0.0.1:1".to_owned(),
        nickname: "alice".to_owned(),
        display_name: "Alice".to_owned(),
        password: "super-secret-password".to_owned(),
        remember_password: false,
        guest_mode: false,
    };
    let dbg_str = format!("{submit:?}");
    assert!(!dbg_str.contains("super-secret-password"));
    assert!(dbg_str.contains("[REDACTED]"));

    // 10. Render a full egui frame through HeadlessWindowHost
    let report = host.step_frame(&mut bridge, 0, 1.0 / 60.0, [1280.0, 800.0]);
    assert!(report.shapes_count > 0);

    // 11. Clean shutdown
    bridge.shutdown().await;
    assert!(overlay_win.closed.load(Ordering::Acquire));
    assert!(power_backend.shut_down.load(Ordering::Acquire));

    let _ = std::fs::remove_dir_all(&data_dir);
}

// =========================================================================
// 4. LIVE LOOPBACK TLS 1.3 E2E TEST (noxa-server <-> ClientUiBridge + egui)
// =========================================================================

#[derive(Default)]
struct InMemoryScopeKeyStore {
    next_id: Mutex<HashMap<i64, u32>>,
    rows: Mutex<HashMap<(i64, u32), ScopeKey>>,
}

#[async_trait]
impl ScopeKeyStore for InMemoryScopeKeyStore {
    async fn count_scope_keys(&self) -> Result<i64, BackendError> {
        Ok(self.rows.lock().unwrap().len() as i64)
    }

    async fn alloc_scope_key_id(&self, scope: i64) -> Result<u32, BackendError> {
        let mut map = self.next_id.lock().unwrap();
        let entry = map.entry(scope).or_insert(1);
        let id = *entry;
        *entry += 1;
        Ok(id)
    }

    async fn current_scope_key(&self, scope: i64) -> Result<Option<ScopeKey>, BackendError> {
        let map = self.rows.lock().unwrap();
        Ok(map
            .iter()
            .filter(|((s, _), v)| *s == scope && v.retired_at.is_none())
            .map(|(_, v)| v.clone())
            .next())
    }

    async fn get_scope_key(
        &self,
        scope: i64,
        key_id: u32,
    ) -> Result<Option<ScopeKey>, BackendError> {
        Ok(self.rows.lock().unwrap().get(&(scope, key_id)).cloned())
    }

    async fn insert_scope_key(
        &self,
        scope: i64,
        key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        self.rows.lock().unwrap().insert(
            (scope, key_id),
            ScopeKey {
                key_id,
                wrapped: wrapped.to_vec(),
                kek_id,
                created_at: OffsetDateTime::now_utc(),
                retired_at: None,
            },
        );
        Ok(())
    }

    async fn rotate_scope_key(
        &self,
        scope: i64,
        new_key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        let mut map = self.rows.lock().unwrap();
        let now = OffsetDateTime::now_utc();
        for ((s, _), row) in map.iter_mut() {
            if *s == scope && row.retired_at.is_none() {
                row.retired_at = Some(now);
            }
        }
        map.insert(
            (scope, new_key_id),
            ScopeKey {
                key_id: new_key_id,
                wrapped: wrapped.to_vec(),
                kek_id,
                created_at: now,
                retired_at: None,
            },
        );
        Ok(())
    }
}

#[derive(Default)]
struct InMemoryChatStore {
    next_id: AtomicUsize,
    messages: Mutex<HashMap<i64, ChatMessage>>,
}

#[async_trait]
impl ChatStore for InMemoryChatStore {
    async fn store_chat_message(
        &self,
        channel_id: i64,
        from_unique_id: &str,
        from_nickname: &str,
        body_enc: &str,
        key_id: u32,
        reply_to_id: i64,
        client_msg_id: &str,
    ) -> Result<(i64, bool), ContentStoreError> {
        let id = (self.next_id.fetch_add(1, Ordering::Relaxed) + 1) as i64;
        let now = OffsetDateTime::now_utc();
        self.messages.lock().unwrap().insert(
            id,
            ChatMessage {
                id,
                channel_id,
                from_unique_id: from_unique_id.to_owned(),
                from_nickname: from_nickname.to_owned(),
                body_enc: body_enc.to_owned(),
                key_id,
                reply_to_id,
                client_msg_id: client_msg_id.to_owned(),
                sent_at: now,
                edited_at: None,
                deleted_at: None,
                version: 1,
            },
        );
        Ok((id, true))
    }

    async fn chat_history(
        &self,
        _channel_id: i64,
        _before_id: i64,
        _limit: i64,
    ) -> Result<Vec<ChatMessage>, ContentStoreError> {
        Ok(Vec::new())
    }

    async fn chat_history_after(
        &self,
        _channel_id: i64,
        _after_id: i64,
        _limit: i64,
    ) -> Result<Vec<ChatMessage>, ContentStoreError> {
        Ok(Vec::new())
    }

    async fn chat_history_around(
        &self,
        _channel_id: i64,
        _around_id: i64,
        _limit: i64,
    ) -> Result<Vec<ChatMessage>, ContentStoreError> {
        Ok(Vec::new())
    }

    async fn get_chat_message(&self, id: i64) -> Result<Option<ChatMessage>, ContentStoreError> {
        Ok(self.messages.lock().unwrap().get(&id).cloned())
    }

    async fn edit_chat_message(
        &self,
        _id: i64,
        _body_enc: &str,
        _key_id: u32,
        _expected_version: u64,
    ) -> Result<u64, ContentStoreError> {
        Ok(2)
    }

    async fn delete_chat_message(&self, _id: i64) -> Result<(), ContentStoreError> {
        Ok(())
    }

    async fn pin_chat_message(
        &self,
        _channel_id: i64,
        _message_id: i64,
        _pinned_by: &str,
    ) -> Result<(), ContentStoreError> {
        Ok(())
    }

    async fn unpin_chat_message(
        &self,
        _channel_id: i64,
        _message_id: i64,
    ) -> Result<(), ContentStoreError> {
        Ok(())
    }

    async fn chat_pins(&self, _channel_id: i64) -> Result<Vec<PinnedMessage>, ContentStoreError> {
        Ok(Vec::new())
    }

    async fn toggle_reaction(
        &self,
        _message_id: i64,
        _unique_id: &str,
        _emoji: &str,
    ) -> Result<(HashMap<String, i64>, bool), ContentStoreError> {
        Ok((HashMap::new(), true))
    }

    async fn reactions_for(
        &self,
        _ids: &[i64],
    ) -> Result<HashMap<i64, HashMap<String, i64>>, ContentStoreError> {
        Ok(HashMap::new())
    }

    async fn get_server_setting(&self, _key: &str) -> Result<(String, u32), ContentStoreError> {
        Ok((String::new(), 0))
    }

    async fn set_server_setting(
        &self,
        _key: &str,
        _value: &str,
        _key_id: u32,
    ) -> Result<(), ContentStoreError> {
        Ok(())
    }

    async fn legacy_plaintext_page(
        &self,
        _after_id: i64,
        _limit: i64,
    ) -> Result<Vec<LegacyChatRow>, ContentStoreError> {
        Ok(Vec::new())
    }

    async fn set_chat_ciphertext(
        &self,
        _id: i64,
        _body_enc: &str,
        _key_id: u32,
    ) -> Result<(), ContentStoreError> {
        Ok(())
    }

    async fn purge_legacy_plaintext(&self) -> Result<i64, ContentStoreError> {
        Ok(0)
    }

    async fn count_plaintext_bodies(&self) -> Result<i64, ContentStoreError> {
        Ok(0)
    }

    async fn validate_chat_no_plaintext(&self) -> Result<(), ContentStoreError> {
        Ok(())
    }
}

struct InMemoryAuth {
    user: User,
    password: String,
    public_key: String,
}

#[async_trait]
impl AuthBackend for InMemoryAuth {
    async fn authenticate_identifier(
        &self,
        identifier: &str,
        password: &str,
    ) -> Result<Option<User>, BackendError> {
        if (identifier == self.user.nickname || identifier == self.user.unique_id)
            && password == self.password
        {
            Ok(Some(self.user.clone()))
        } else {
            Ok(None)
        }
    }

    async fn authenticate_identity_challenge(
        &self,
        unique_id: &str,
        server_binding: &str,
        challenge: &[u8],
        signature: &[u8],
    ) -> Result<(String, bool), BackendError> {
        if unique_id != self.user.unique_id {
            return Err(BackendError::UserNotFound);
        }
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

    async fn get_e2e_public_key(&self, _unique_id: &str) -> Result<String, BackendError> {
        Ok(String::new())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_loopback_tls13_connect_tofu_snapshot_chat_disconnect() {
    let srv_dir = temp_test_dir("live-server");
    let cli_dir = temp_test_dir("live-client");

    // Pre-initialize the client's Ed25519 + X25519 identity so the loopback
    // server recognizes its identity key during live TLS 1.3 authentication.
    let identity_manager = IdentityManager::new(&cli_dir, "default", "off", None);
    let (client_id, _) = identity_manager
        .active_identity()
        .expect("create client identity");
    let client_uid = client_id.unique_id().expect("client uid");
    let auth = Arc::new(InMemoryAuth {
        user: User {
            id: 42,
            unique_id: client_uid,
            nickname: "RustDesktop".to_owned(),
            display_name: "RustDesktop".to_owned(),
            is_bot: false,
        },
        password: "live-loopback-password".to_owned(),
        public_key: client_id.public_key.clone(),
    });

    // 1. Provision real self-signed TLS 1.3 cert & chat KEK ring
    let cert_path = srv_dir.join("server.crt");
    let key_path = srv_dir.join("server.key");
    let (tls_cert, server_fp) = ensure_tls_cert(
        &srv_dir,
        Some(&cert_path),
        Some(&key_path),
        &["127.0.0.1", "localhost"],
    )
    .expect("ensure tls cert");

    let kek_path = srv_dir.join("chat-master.key");
    let kek = Arc::new(load_kek_ring(&kek_path, "", true).expect("load kek ring"));
    let scope_keys = Arc::new(InMemoryScopeKeyStore::default());
    let chat_keys = Arc::new(ChatKeyManager::new(
        Some(Arc::clone(&scope_keys) as Arc<dyn ScopeKeyStore>),
        Some(Arc::clone(&kek)),
        None,
    ));
    let chat_store = Arc::new(InMemoryChatStore::default());

    let mut ext_val = ChatContentExtension::new();
    ext_val.chat_keys = Some(Arc::clone(&chat_keys));
    ext_val.chat_store = Some(Arc::clone(&chat_store) as Arc<dyn ChatStore>);
    let ext = Arc::new(ext_val);

    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 10,
        name: "Lobby".to_owned(),
        topic: "Live Rust Loopback E2E".to_owned(),
        ..Default::default()
    });
    let bc = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());

    let authority = Arc::new(StaticRoleAuthority::new(RolePolicy {
        revision: 1,
        owner_id: 42,
        everyone_id: 1,
        roles: vec![Role {
            id: 1,
            name: "@everyone".to_owned(),
            permissions: vec![
                Capability::CONNECT,
                Capability::VIEW_CHANNEL,
                Capability::SEND_MESSAGES,
                Capability::READ_HISTORY,
            ],
            ..Default::default()
        }],
        channels: vec![ChannelPolicy {
            channel_id: 10,
            ..Default::default()
        }],
        ..Default::default()
    }));

    let mut srv_cfg = Config::default();
    srv_cfg.tcp_addr = "127.0.0.1:0".to_owned();
    srv_cfg.tls_enabled = true;
    srv_cfg.quic_enabled = false;
    srv_cfg.dev_mode = true;
    srv_cfg.allow_anonymous = true;
    srv_cfg.chat_rate_msgs = 100;
    srv_cfg.chat_rate_window_seconds = 3;
    srv_cfg.chat_max_length = 4096;

    let server = TcpServer::new(
        srv_cfg,
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&sm)),
            broadcast: Some(bc),
            scope_keys: Some(Arc::clone(&scope_keys) as Arc<dyn ScopeKeyStore>),
            chat_kek: Some(kek),
            chat_key_sealer: Some(Arc::clone(&chat_keys) as Arc<dyn ChatKeySealer>),
            authority: Some(authority),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Deps::default()
        },
    );
    server.use_tls_material(tls_cert, server_fp.clone());

    let srv_run = Arc::clone(&server);
    let server_task = tokio::spawn(async move { srv_run.start().await });
    server.wait_started().await;
    let addr = server.local_addr().expect("bound server addr").to_string();

    // 2. Seed stale TOFU pin so first UiAction::ConnectSubmit proves live TOFU mismatch handling
    let ks_path = cli_dir.join("known_servers.json");
    let known_servers = Arc::new(KnownServers::load_at(&ks_path));
    let stale_fp = "00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00";
    known_servers
        .trust(&addr, stale_fp)
        .expect("seed stale tofu fingerprint");

    let host = Arc::new(HeadlessWindowHost::default());
    let mut settings = default_settings();
    settings.disable_quic = true;
    settings.play_sounds = true;

    let mut bcfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    bcfg.app_config = AppConfig {
        settings,
        settings_path: Some(cli_dir.join("settings.json")),
        config_dir: Some(cli_dir.clone()),
        known_servers: Some(Arc::clone(&known_servers)),
        identity_manager: Some(identity_manager),
        ..AppConfig::default()
    };
    bcfg.audio_cues = AudioCueResolver::from_repo_root(&repo_root_dir());
    let mut bridge = ClientUiBridge::new(bcfg);

    // 3. Dispatch UiAction::ConnectSubmit -> expect live TLS 1.3 TOFU mismatch prompt
    bridge.dispatch_ui_action(UiAction::ConnectSubmit {
        addr: addr.clone(),
        nickname: "RustDesktop".to_owned(),
        display_name: "RustDesktop".to_owned(),
        password: "live-loopback-password".to_owned(),
        remember_password: false,
        guest_mode: false,
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        bridge.drain_events();
        if bridge.ui_state().login.tofu_prompt.is_some() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for TOFU mismatch prompt; login.error={:?}",
            bridge.ui_state().login.error
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let tofu_frame = host.step_frame(&mut bridge, 0, 1.0 / 60.0, [1280.0, 800.0]);
    assert!(tofu_frame.shapes_count > 0);

    let tofu = bridge
        .ui_state()
        .login
        .tofu_prompt
        .clone()
        .expect("tofu prompt");
    assert!(tofu.is_mismatch());
    assert_eq!(tofu.fingerprint, server_fp);

    // 4. Trust the presented fingerprint via UiAction::TofuAccept -> auto-connects & receives live MSG_SNAPSHOT + global scope key
    bridge.dispatch_ui_action(UiAction::TofuAccept {
        server_addr: tofu.server_addr,
        fingerprint: tofu.fingerprint,
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        bridge.drain_events();
        if let Some(srv) = bridge.ui_state().active_server()
            && srv.connected
            && srv.channels.iter().any(|c| c.id == 10 && c.name == "Lobby")
            && bridge
                .app()
                .cm_load()
                .is_some_and(|cm| cm.scope_keys().current(0).is_some())
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for live snapshot & scope key; login.error={:?} active_srv={:?} has_key={} last_snap={:?}",
            bridge.ui_state().login.error,
            bridge.ui_state().active_server().map(|s| (
                s.tab_id.clone(),
                s.connected,
                s.channels.len()
            )),
            bridge
                .app()
                .cm_load()
                .is_some_and(|cm| cm.scope_keys().current(0).is_some()),
            bridge.app().cm_load().map(|cm| cm.last_snapshot()),
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let snap_frame = host.step_frame(&mut bridge, 1, 1.0 / 60.0, [1280.0, 800.0]);
    assert!(snap_frame.shapes_count > 0);

    assert!(!bridge.ui_state().show_login);
    assert!(bridge.tray().status().connected);

    // 5. Send a live encrypted global chat message via UiAction::SendMessage & verify live round-trip into UiState!
    let msg_text = "Hello live TLS 1.3 noXa desktop!";
    bridge.dispatch_ui_action(UiAction::SendMessage {
        channel_id: 0,
        dm_id: None,
        scope: ComposerScope::Server,
        text: msg_text.to_owned(),
        reply_to_id: None,
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        bridge.drain_events();
        if bridge
            .ui_state()
            .active_server()
            .is_some_and(|srv| srv.messages.iter().any(|m| m.text == msg_text))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for live chat round-trip; send_error={:?} msgs={:?}",
            bridge
                .ui_state()
                .active_server()
                .and_then(|s| s.send_error.clone()),
            bridge.ui_state().active_server().map(|s| &s.messages)
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let final_frame = host.step_frame(&mut bridge, 2, 1.0 / 60.0, [1280.0, 800.0]);
    assert!(final_frame.shapes_count > 0);

    // 6. Disconnect via UiAction::CloseServerTab(0) and shut down cleanly
    bridge.dispatch_ui_action(UiAction::CloseServerTab(0));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        bridge.drain_events();
        if bridge.ui_state().servers.is_empty() && !bridge.app().connected() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for disconnect"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let disc_frame = host.step_frame(&mut bridge, 3, 1.0 / 60.0, [1280.0, 800.0]);
    assert!(disc_frame.shapes_count > 0);
    assert!(bridge.ui_state().show_login);
    assert!(!bridge.tray().status().connected);

    bridge.shutdown().await;
    server
        .shutdown(Duration::from_secs(5))
        .await
        .expect("server shutdown");
    server_task.await.unwrap().expect("server exited cleanly");

    let _ = std::fs::remove_dir_all(&srv_dir);
    let _ = std::fs::remove_dir_all(&cli_dir);
}
