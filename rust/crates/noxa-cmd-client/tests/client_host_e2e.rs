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
use noxa_client::app::{AppConfig, ConnectTabResult};
use noxa_client::desktop::{
    DisplayCapturePower, DisplayCapturePowerBackend, GamingOverlayBackend, GamingOverlayController,
    GamingOverlayMonitor, GamingOverlaySnapshot, GamingOverlayWindow, NATIVE_TOAST_PREFIX,
    ToastBackend, UPDATE_HANDOVER_ENV, UPDATE_SUPERVISOR_ARGUMENT, WinToast, WinToastAppData,
    WinToastError, WinToastUserData,
};
use noxa_client::e2ee::{DECRYPT_FAILED_TEXT, MISSING_KEY_TEXT};
use noxa_client::identity::IdentityManager;
use noxa_client::settings::default_settings;
use noxa_client::tofu::KnownServers;
use noxa_cmd_client::audio_cues::{
    AudioCueResolver, MAX_AUDIO_CUE_BYTES, NullAudioPlayback, RecordingAudioPlayback,
    is_safe_wav_relpath, is_valid_wav_header,
};
use noxa_cmd_client::bridge::{
    BRIDGE_EVENT_CHANNEL_CAPACITY, BridgeAsyncOutcome, BridgeConfig, BridgeEvent, BridgeEventSink,
    ClientUiBridge,
};
use noxa_cmd_client::cli::{CliCommand, ClientLaunchConfig, parse_cli_args, parse_protocol_url};
use noxa_cmd_client::host::{
    DesktopWindowHost, HeadlessWindowHost, dispatch_cli, run_client_app, run_client_app_with_env,
};
use noxa_config::Config;
use noxa_server::{
    AuthBackend, BackendError, ChatContentExtension, ChatKeyManager, ChatKeySealer, ChatStore,
    ContentStoreError, Deps, ExtensionDispatcher, ScopeKeyStore, StaticRoleAuthority, TcpServer,
};
use noxa_state::{Channel, Manager as StateManager};
use noxa_store::{ChatMessage, LegacyChatRow, PinnedMessage, ScopeKey};
use noxa_tlscert::ensure as ensure_tls_cert;
use noxa_ui::{
    ActiveCallState, CenterViewMode, ChannelKind, ChannelTreeItem, ComposerScope, DialogState,
    E2eeBadgeState, LinkedDeviceEntry, ReplyPreview, ServerTabState, SettingsTab, SpeechLocale,
    ThemeId, UiAction, UpdaterPhase,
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

    // --noxa-update-supervisor detection, strict arg rejection, and honest refusal
    let parsed = parse_cli_args(&["noxa-client", UPDATE_SUPERVISOR_ARGUMENT]).expect("parse");
    assert!(matches!(parsed, CliCommand::UpdateSupervisor { .. }));
    assert!(parse_cli_args(&["noxa-client", UPDATE_SUPERVISOR_ARGUMENT, "--extra"]).is_err());
    let mut sup_out = Vec::new();
    assert!(
        dispatch_cli(&["noxa-client", UPDATE_SUPERVISOR_ARGUMENT], &mut sup_out)
            .await
            .is_err()
    );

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
    assert!(diag_text.contains("tray=false"));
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

    // Reject invalid protocol URLs (wrong scheme, spaces, quotes, backslash, userinfo, port 0)
    assert!(parse_protocol_url("https://example.com").is_err());
    assert!(parse_protocol_url("noxa://").is_err());
    assert!(parse_protocol_url("noxa://host with space").is_err());
    assert!(parse_protocol_url("noxa://host\"--flag").is_err());
    assert!(parse_protocol_url("noxa://user:pass@example.com:9987").is_err());
    assert!(parse_protocol_url("noxa://@example.com:9987").is_err());
    assert!(parse_protocol_url("noxa://example.com:0").is_err());

    // Non-ASCII positional arg must return Err rather than panicking on UTF-8 boundary
    assert!(parse_cli_args(&["noxa-client", "你好你好"]).is_err());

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

    // 2. Server rules prompt forces login/rules overlay visible & accept clears it
    bridge.apply_app_event(
        "server_rules",
        &json!({
            "hash": "rules-v2",
            "text": "Be kind and verify safety numbers.",
            "accepted": false
        }),
    );
    assert!(bridge.ui_state().show_login);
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

    // While deafened, non-deafen sound cues are suppressed; undeafen before testing DM cue
    audio.clear();
    bridge.dispatch_ui_action(UiAction::SetPttActive(true));
    assert!(bridge.tray().status().speaking);
    assert!(audio.played().is_empty());
    bridge.dispatch_ui_action(UiAction::SetPttActive(false));
    assert!(!bridge.tray().status().speaking);

    bridge.dispatch_ui_action(UiAction::ToggleDeafen);
    assert!(!bridge.tray().status().deafened);
    audio.clear();

    // 5. Chat & DM projection + NativeToastManager + audio cues (strict scope separation)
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
    // Currently viewing Channel 10 -> DM does NOT bleed into channel messages
    assert_eq!(srv.messages.len(), 0);
    assert_eq!(srv.dm_conversations.len(), 1);
    assert_eq!(srv.dm_conversations[0].unread_count, 1);
    assert_eq!(bridge.tray().status().unread, 1);
    assert_eq!(toast_backend.shown_count(), 1);
    assert!(audio.played().iter().any(|(c, _)| c.id == "dm"));

    // Selecting DM swaps messages to DM scope and clears unread count
    bridge.dispatch_ui_action(UiAction::SelectDmConversation("uid-peer".to_owned()));
    assert_eq!(
        bridge.ui_state().active_server().unwrap().center_mode,
        CenterViewMode::DirectMessages
    );
    assert_eq!(bridge.ui_state().active_server().unwrap().messages.len(), 1);
    assert_eq!(
        bridge.ui_state().active_server().unwrap().messages[0].text,
        "Hey, are you ready?"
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
    assert_eq!(tofu.previous_fingerprint.as_deref(), Some(stale_fp));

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

    // Verify local cryptographic decryption set E2eeBadgeState::Encrypted
    let live_msg = bridge
        .ui_state()
        .active_server()
        .and_then(|srv| srv.messages.iter().find(|m| m.text == msg_text))
        .expect("live decrypted message");
    assert_eq!(live_msg.e2ee_state, E2eeBadgeState::Encrypted);

    // Verify server ChatStore persisted encrypted ciphertext (never plaintext)
    {
        let stored = chat_store.messages.lock().unwrap();
        assert!(!stored.is_empty(), "expected stored encrypted message");
        assert!(stored.values().all(|row| {
            row.key_id > 0 && row.body_enc != msg_text && !row.body_enc.contains(msg_text)
        }));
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

// =========================================================================
// 5. Targeted Regression Tests (Review Findings NH-1..NH-15 & CodeRabbit)
// =========================================================================

#[tokio::test]
async fn rendered_ui_toggles_do_not_double_toggle() {
    let host = Arc::new(HeadlessWindowHost::default());
    let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(
        Arc::clone(&host) as Arc<dyn DesktopWindowHost>
    ));

    bridge.ui_state_mut().show_login = false;
    bridge.ui_state_mut().servers.push(ServerTabState {
        tab_id: "tab-1".to_owned(),
        label: "Test".to_owned(),
        connected: true,
        active_channel_id: 10,
        voice_channel_id: 10,
        details_open: false,
        stage_fullscreen: false,
        channels: vec![ChannelTreeItem {
            id: 10,
            name: "Lobby".to_owned(),
            kind: ChannelKind::Voice,
            collapsed: false,
            ..Default::default()
        }],
        active_call: Some(ActiveCallState {
            label: "Lobby".to_owned(),
            ..Default::default()
        }),
        ..Default::default()
    });

    // Simulate `NoxaUiShell::render_ui` pre-flipping each of the 8 booleans
    // before emitting its UiAction and routing through `dispatch_rendered_ui_action`.
    bridge
        .ui_state_mut()
        .active_server_mut()
        .unwrap()
        .active_call
        .as_mut()
        .unwrap()
        .mic_muted = true;
    bridge.dispatch_rendered_ui_action(UiAction::ToggleMicMute);
    assert!(
        bridge
            .ui_state()
            .active_server()
            .unwrap()
            .active_call
            .as_ref()
            .unwrap()
            .mic_muted
    );
    assert!(bridge.tray().status().muted);

    bridge
        .ui_state_mut()
        .active_server_mut()
        .unwrap()
        .active_call
        .as_mut()
        .unwrap()
        .deafened = true;
    bridge.dispatch_rendered_ui_action(UiAction::ToggleDeafen);
    assert!(
        bridge
            .ui_state()
            .active_server()
            .unwrap()
            .active_call
            .as_ref()
            .unwrap()
            .deafened
    );
    assert!(bridge.tray().status().deafened);

    bridge
        .ui_state_mut()
        .active_server_mut()
        .unwrap()
        .active_call
        .as_mut()
        .unwrap()
        .camera_on = true;
    bridge.dispatch_rendered_ui_action(UiAction::ToggleCamera);
    assert!(
        bridge
            .ui_state()
            .active_server()
            .unwrap()
            .active_call
            .as_ref()
            .unwrap()
            .camera_on
    );

    bridge
        .ui_state_mut()
        .active_server_mut()
        .unwrap()
        .active_call
        .as_mut()
        .unwrap()
        .screen_sharing = true;
    bridge.dispatch_rendered_ui_action(UiAction::ToggleScreenShare);
    assert!(
        bridge
            .ui_state()
            .active_server()
            .unwrap()
            .active_call
            .as_ref()
            .unwrap()
            .screen_sharing
    );

    bridge
        .ui_state_mut()
        .active_server_mut()
        .unwrap()
        .active_call
        .as_mut()
        .unwrap()
        .low_bandwidth = true;
    bridge.dispatch_rendered_ui_action(UiAction::ToggleLowBandwidth);
    assert!(
        bridge
            .ui_state()
            .active_server()
            .unwrap()
            .active_call
            .as_ref()
            .unwrap()
            .low_bandwidth
    );

    bridge.ui_state_mut().active_server_mut().unwrap().channels[0].collapsed = true;
    bridge.dispatch_rendered_ui_action(UiAction::ToggleChannelCollapse(10));
    assert!(bridge.ui_state().active_server().unwrap().channels[0].collapsed);

    bridge
        .ui_state_mut()
        .active_server_mut()
        .unwrap()
        .details_open = true;
    bridge.dispatch_rendered_ui_action(UiAction::ToggleDetailsPanel);
    assert!(bridge.ui_state().active_server().unwrap().details_open);

    bridge
        .ui_state_mut()
        .active_server_mut()
        .unwrap()
        .stage_fullscreen = true;
    bridge.dispatch_rendered_ui_action(UiAction::ToggleStageFullscreen);
    assert!(bridge.ui_state().active_server().unwrap().stage_fullscreen);

    // Confirm step_frame runs cleanly with the toggled state intact.
    let report = host.step_frame(&mut bridge, 0, 1.0 / 60.0, [1280.0, 800.0]);
    assert!(report.shapes_count > 0);
    assert!(bridge.ui_state().active_server().unwrap().details_open);
    bridge.shutdown().await;
}

#[test]
fn audio_cue_load_wav_bytes_rejects_oversized_non_wav_and_symlink() {
    let dir = temp_test_dir("audio-cue-hardening");
    let sounds = dir.join("sounds");
    std::fs::create_dir_all(&sounds).expect("mkdir sounds");

    // Non-ASCII and colon path validation
    assert!(!is_safe_wav_relpath("sounds/你好.wav"));
    assert!(!is_safe_wav_relpath("sounds/C:evil.wav"));

    // Non-WAV payload rejected
    let bad_wav = sounds.join("bad.wav");
    std::fs::write(&bad_wav, b"NOT_A_WAV_FILE_HEADER").expect("write bad.wav");

    // >8 MiB file rejected
    let big_wav = sounds.join("big.wav");
    let mut big = Vec::with_capacity(MAX_AUDIO_CUE_BYTES + 32);
    big.extend_from_slice(b"RIFF\x24\x00\x00\x00WAVE");
    big.resize(MAX_AUDIO_CUE_BYTES + 16, 0u8);
    std::fs::write(&big_wav, &big).expect("write big.wav");

    // Valid WAV file accepted
    let ok_wav = sounds.join("ok.wav");
    std::fs::write(&ok_wav, b"RIFF\x04\x00\x00\x00WAVEfmt ").expect("write ok.wav");

    let resolver = AudioCueResolver::from_assets_dir(dir.clone());
    assert!(resolver.load_wav_bytes("sounds/ok.wav").is_ok());
    assert!(resolver.load_wav_bytes("sounds/bad.wav").is_err());
    assert!(resolver.load_wav_bytes("sounds/big.wav").is_err());

    // Symlink inside assets dir rejected (Unix CI / Docker)
    #[cfg(unix)]
    {
        let link = sounds.join("link.wav");
        std::os::unix::fs::symlink(&ok_wav, &link).expect("create symlink");
        assert!(
            resolver.load_wav_bytes("sounds/link.wav").is_err(),
            "symlink WAV must be rejected"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn per_channel_and_dm_message_scope_isolation() {
    let host = Arc::new(HeadlessWindowHost::default());
    let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(
        Arc::clone(&host) as Arc<dyn DesktopWindowHost>
    ));

    bridge.apply_app_event(
        "snapshot",
        &json!({
            "server_name": "ScopeTest",
            "root_channels": [
                { "id": 1, "name": "General", "clients": [], "children": [] },
                { "id": 2, "name": "Random", "clients": [], "children": [] }
            ]
        }),
    );

    // Active channel is 1
    assert_eq!(
        bridge.ui_state().active_server().unwrap().active_channel_id,
        1
    );

    bridge.apply_app_event(
        "chat_message",
        &json!({ "id": 101, "channel_id": 1, "from": "Alice", "text": "hello ch1" }),
    );
    bridge.apply_app_event(
        "chat_message",
        &json!({ "id": 102, "channel_id": 2, "from": "Bob", "text": "hello ch2" }),
    );
    bridge.apply_app_event(
        "dm_message",
        &json!({ "id": 103, "from_unique_id": "uid-carol", "from": "Carol", "text": "hello dm", "direct": true }),
    );

    // Channel 1 sees ONLY ch1 message
    let ch1_msgs = &bridge.ui_state().active_server().unwrap().messages;
    assert_eq!(ch1_msgs.len(), 1);
    assert_eq!(ch1_msgs[0].text, "hello ch1");

    // Switch to Channel 2 -> sees ONLY ch2 message
    bridge.dispatch_ui_action(UiAction::SelectChannel(2));
    let ch2_msgs = &bridge.ui_state().active_server().unwrap().messages;
    assert_eq!(ch2_msgs.len(), 1);
    assert_eq!(ch2_msgs[0].text, "hello ch2");

    // Switch to DM with uid-carol -> sees ONLY DM message
    bridge.dispatch_ui_action(UiAction::SelectDmConversation("uid-carol".to_owned()));
    let dm_msgs = &bridge.ui_state().active_server().unwrap().messages;
    assert_eq!(dm_msgs.len(), 1);
    assert_eq!(dm_msgs[0].text, "hello dm");

    // Switch back to Channel 1 -> original cached history restored cleanly
    bridge.dispatch_ui_action(UiAction::SelectChannel(1));
    let back_msgs = &bridge.ui_state().active_server().unwrap().messages;
    assert_eq!(back_msgs.len(), 1);
    assert_eq!(back_msgs[0].text, "hello ch1");

    bridge.shutdown().await;
}

#[tokio::test]
async fn unverified_e2e_flag_and_undecrypted_ciphertext_never_marked_encrypted() {
    let host = Arc::new(HeadlessWindowHost::default());
    let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(
        Arc::clone(&host) as Arc<dyn DesktopWindowHost>
    ));

    bridge.apply_app_event(
        "snapshot",
        &json!({
            "server_name": "E2eeTest",
            "root_channels": [{ "id": 1, "name": "General", "clients": [], "children": [] }]
        }),
    );

    // 1. Server-supplied `"e2e": true` without local decryption must NEVER be Encrypted
    bridge.apply_app_event(
        "chat_message",
        &json!({ "id": 201, "channel_id": 1, "from": "Mallory", "text": "spoofed", "e2e": true }),
    );
    // 2. Encrypted message without local key must render MISSING_KEY_TEXT, not raw ciphertext
    bridge.apply_app_event(
        "chat_message",
        &json!({
            "id": 202,
            "channel_id": 1,
            "from": "Alice",
            "text": "U0VDUkVUX0NJUEhFUlRFWFQ=",
            "enc": true,
            "key_id": 7
        }),
    );
    // 3. Encrypted message with key_id == 0 must render MISSING_KEY_TEXT and Warning
    bridge.apply_app_event(
        "chat_message",
        &json!({
            "id": 203,
            "channel_id": 1,
            "from": "Bob",
            "text": "RAW_BASE64_BLOB",
            "enc": true,
            "key_id": 0
        }),
    );

    let msgs = &bridge.ui_state().active_server().unwrap().messages;
    assert_eq!(msgs.len(), 3);
    for msg in msgs {
        assert_ne!(msg.e2ee_state, E2eeBadgeState::Encrypted);
        assert_eq!(msg.e2ee_state, E2eeBadgeState::Warning);
        assert!(!msg.text.contains("U0VDUkVUX0NJUEhFUlRFWFQ="));
        assert!(!msg.text.contains("RAW_BASE64_BLOB"));
        assert!(msg.text == MISSING_KEY_TEXT || msg.text == DECRYPT_FAILED_TEXT);
    }

    bridge.shutdown().await;
}

#[tokio::test]
async fn tab_close_index_closed_tab_send_outcomes_and_overlapping_sends() {
    let host = Arc::new(HeadlessWindowHost::default());
    let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(
        Arc::clone(&host) as Arc<dyn DesktopWindowHost>
    ));

    bridge.ui_state_mut().show_login = false;
    bridge.ui_state_mut().servers = vec![
        ServerTabState {
            tab_id: "tab-a".to_owned(),
            label: "A".to_owned(),
            connected: true,
            ..Default::default()
        },
        ServerTabState {
            tab_id: "tab-b".to_owned(),
            label: "B".to_owned(),
            connected: true,
            ..Default::default()
        },
        ServerTabState {
            tab_id: "tab-c".to_owned(),
            label: "C".to_owned(),
            connected: true,
            ..Default::default()
        },
    ];
    bridge.ui_state_mut().active_server_idx = 2; // Active = tab-c

    // Closing index 0 (tab-a) must keep active_server pointing at tab-c (now idx 1)
    bridge.dispatch_ui_action(UiAction::CloseServerTab(0));
    assert_eq!(bridge.ui_state().active_server_idx, 1);
    assert_eq!(bridge.ui_state().active_server().unwrap().tab_id, "tab-c");

    // Send outcome for closed tab-a must NOT mutate tab-b or tab-c
    let tx = bridge.event_sender();
    tx.try_send(BridgeEvent::AsyncOutcome(
        BridgeAsyncOutcome::SendMessageFailed {
            tab_id: "tab-a".to_owned(),
            send_seq: 1,
            text: "stale closed tab draft".to_owned(),
            reply_to: None,
            error: "disconnected".to_owned(),
        },
    ))
    .expect("enqueue");
    bridge.drain_events();
    assert!(
        bridge
            .ui_state()
            .active_server()
            .unwrap()
            .composer_text
            .is_empty()
    );
    assert!(
        bridge
            .ui_state()
            .active_server()
            .unwrap()
            .send_error
            .is_none()
    );

    // Overlapping sends on tab-c: send #1 fails, send #2 succeeds — send #1's
    // carried reply_to is preserved and older success does not wipe newer error.
    let reply = ReplyPreview {
        message_id: 99,
        author_name: "Alice".to_owned(),
        excerpt: "quoted".to_owned(),
    };
    bridge
        .ui_state_mut()
        .active_server_mut()
        .unwrap()
        .last_submitted_draft = Some(("newer draft".to_owned(), Some(reply.clone())));
    // Simulate older send_seq 10 succeeding after a newer send_seq 20 is in flight
    tx.try_send(BridgeEvent::AsyncOutcome(
        BridgeAsyncOutcome::SendMessageSucceeded {
            tab_id: "tab-c".to_owned(),
            send_seq: 10,
        },
    ))
    .expect("enqueue");
    bridge.drain_events();
    // Because send_seq 10 != latest_send_seq, newer draft was NOT cleared
    assert!(
        bridge
            .ui_state()
            .active_server()
            .unwrap()
            .last_submitted_draft
            .is_some()
    );

    // Failed send restores its own carried reply_to without clobbering unrelated state
    tx.try_send(BridgeEvent::AsyncOutcome(
        BridgeAsyncOutcome::SendMessageFailed {
            tab_id: "tab-c".to_owned(),
            send_seq: 11,
            text: "failed text".to_owned(),
            reply_to: Some(reply.clone()),
            error: "timeout".to_owned(),
        },
    ))
    .expect("enqueue");
    bridge.drain_events();
    let srv = bridge.ui_state().active_server().unwrap();
    assert_eq!(srv.composer_text, "failed text");
    assert_eq!(srv.reply_to.as_ref().map(|r| r.message_id), Some(99));

    bridge.shutdown().await;
}

#[tokio::test]
async fn join_voice_failed_rolls_back_optimistic_state_and_honest_stubs() {
    let data_dir = temp_test_dir("rollback-and-honesty");
    let host = Arc::new(HeadlessWindowHost::default());
    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    cfg.app_config = AppConfig {
        config_dir: Some(data_dir.clone()),
        identity_manager: Some(IdentityManager::new(&data_dir, "default", "off", None)),
        ..AppConfig::default()
    };
    // Deep link with `#secret-invite-token` must NOT leak fragment into UI toast
    cfg.deep_link_url =
        Some("noxa://voice.example.com:9987/invite/42#secret-invite-token".to_owned());

    let mut bridge = ClientUiBridge::new(cfg);
    assert!(
        bridge
            .ui_state()
            .toasts
            .iter()
            .all(|t| !t.body.contains("secret-invite-token")),
        "invite token fragment must never leak into UI toast"
    );

    // Simulate JoinVoiceFailed rollback via async outcome
    bridge.apply_app_event(
        "snapshot",
        &json!({
            "server_name": "VoiceRollback",
            "root_channels": [
                { "id": 10, "name": "Lobby", "clients": [], "children": [] },
                { "id": 20, "name": "Private", "clients": [], "children": [] }
            ]
        }),
    );
    bridge.dispatch_ui_action(UiAction::JoinVoiceChannel(10));
    assert_eq!(
        bridge.ui_state().active_server().unwrap().voice_channel_id,
        10
    );

    // Simulate a subsequent failed join to channel 20 rolling back to channel 10
    let tab_id = bridge.ui_state().active_server().unwrap().tab_id.clone();
    let prev_call = bridge
        .ui_state()
        .active_server()
        .unwrap()
        .active_call
        .clone();
    bridge.dispatch_ui_action(UiAction::JoinVoiceChannel(20));
    assert_eq!(
        bridge.ui_state().active_server().unwrap().voice_channel_id,
        20
    );
    // Obtain current voice_seq by triggering JoinVoiceFailed with matching seq:
    // Offline JoinVoiceChannel incremented voice_seq once for snapshot (1), once for ch10 (2), once for ch20 (3).
    bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::JoinVoiceFailed {
                tab_id,
                channel_id: 20,
                prev_voice_channel_id: 10,
                prev_active_call: prev_call,
                voice_seq: 3,
                error: "channel password required".to_owned(),
            },
        ))
        .expect("enqueue");
    bridge.drain_events();
    assert_eq!(
        bridge.ui_state().active_server().unwrap().voice_channel_id,
        10
    );
    assert!(bridge.ui_state().active_server().unwrap().channels[0].is_current_voice);
    assert!(!bridge.ui_state().active_server().unwrap().channels[1].is_current_voice);

    // ExportIdentity must NOT write plaintext identity-backup.json
    bridge.dispatch_ui_action(UiAction::ExportIdentity);
    assert!(!data_dir.join("identity-backup.json").exists());

    // RevokeDevice must NOT mutate linked_devices when backend isn't wired
    bridge
        .ui_state_mut()
        .settings_draft
        .linked_devices
        .push(LinkedDeviceEntry {
            device_id: "dev-1".to_owned(),
            label: "Laptop".to_owned(),
            ..Default::default()
        });
    bridge.dispatch_ui_action(UiAction::RevokeDevice("dev-1".to_owned()));
    assert_eq!(bridge.ui_state().settings_draft.linked_devices.len(), 1);

    // StartUpdateDownload & RestartToApplyUpdate must report error instead of faking/quitting
    bridge.dispatch_ui_action(UiAction::StartUpdateDownload);
    assert_eq!(bridge.ui_state().updater.phase, UpdaterPhase::Error);
    bridge.dispatch_ui_action(UiAction::RestartToApplyUpdate);
    assert_eq!(bridge.ui_state().updater.phase, UpdaterPhase::Error);
    assert!(!host.is_close_requested());

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn data_dir_isolation_concurrent_single_instance_lock_and_max_frames_zero() {
    let parent_dir = temp_test_dir("data-dir-parent");
    let data_dir = parent_dir.join("custom-profile");
    let cfg = ClientLaunchConfig {
        data_dir: Some(data_dir.clone()),
        assets_dir: Some(repo_root_dir().join("client/frontend/src/assets")),
        headless: true,
        max_frames: 2,
        ..Default::default()
    };

    // 1. --data-dir creates client.log inside data_dir, NOT parent_dir/noxa/client.log
    let host = Arc::new(HeadlessWindowHost::default());
    let outcome = run_client_app(&cfg, host).await.expect("run with data_dir");
    assert!(outcome.single_instance_acquired);
    assert!(
        data_dir.join("client.log").is_file(),
        "expected client.log inside explicit --data-dir"
    );
    assert!(
        !parent_dir.join("noxa").join("client.log").exists(),
        "must not write client.log under parent/noxa"
    );

    // 2. Concurrent FileSingleInstanceLock contention returns single_instance_acquired == false
    let held_lock = noxa_client::desktop::FileSingleInstanceLock::try_acquire(
        &data_dir.join("noxa-client.lock"),
    )
    .expect("acquire lock")
    .expect("lock available");
    let host_contended = Arc::new(HeadlessWindowHost::default());
    let contended = run_client_app(&cfg, host_contended)
        .await
        .expect("contended run returns cleanly");
    assert!(!contended.single_instance_acquired);
    assert_eq!(contended.summary.frames_rendered, 0);
    drop(held_lock);

    // 3. HeadlessWindowHost::run_headless_loop with max_frames == 0 runs until host.close()
    let loop_host = Arc::new(HeadlessWindowHost::default());
    let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(
        Arc::clone(&loop_host) as Arc<dyn DesktopWindowHost>
    ));
    let close_host = Arc::clone(&loop_host);
    let closer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        close_host.close();
    });
    let summary = loop_host
        .run_headless_loop(&mut bridge, 0, Duration::from_millis(2))
        .await;
    closer.await.expect("closer joined");
    assert!(summary.close_requested);
    assert!(
        summary.frames_rendered > 1,
        "max_frames == 0 must not clamp to 1 frame (rendered {})",
        summary.frames_rendered
    );
    bridge.shutdown().await;

    let _ = std::fs::remove_dir_all(&parent_dir);
}

// =========================================================================
// 6. CodeRabbit PR #549 Remediation Regression Tests
// =========================================================================

#[tokio::test]
async fn non_headless_launch_rejected_single_instance_flag_and_tracing_log() {
    let data_dir = temp_test_dir("non-headless-and-log");

    // 1. Non-headless launch must return an explicit unsupported-mode error directing to --headless.
    let non_headless_cfg = ClientLaunchConfig {
        data_dir: Some(data_dir.join("should-not-exist")),
        headless: false,
        max_frames: 2,
        ..Default::default()
    };
    let host = Arc::new(HeadlessWindowHost::default());
    let err = run_client_app(&non_headless_cfg, host)
        .await
        .expect_err("non-headless startup must fail explicitly");
    assert!(
        err.contains("--headless"),
        "expected error directing to --headless, got: {err}"
    );
    assert!(!data_dir.join("should-not-exist").exists());

    // CLI dispatcher without --headless must also fail explicitly.
    let mut cli_out = Vec::new();
    let cli_err = dispatch_cli(
        &["noxa-client", "--data-dir", data_dir.to_str().unwrap()],
        &mut cli_out,
    )
    .await
    .expect_err("CLI default non-headless run must fail");
    assert!(cli_err.contains("--headless"));

    // 2. When single_instance_allowed() bypasses lock acquisition (e.g. updater handover env),
    //    single_instance_acquired must reflect actual lock guard state (false), NOT hardcoded true.
    let headless_cfg = ClientLaunchConfig {
        data_dir: Some(data_dir.clone()),
        assets_dir: Some(repo_root_dir().join("client/frontend/src/assets")),
        headless: true,
        max_frames: 1,
        ..Default::default()
    };
    let handover_host = Arc::new(HeadlessWindowHost::default());
    let outcome = run_client_app_with_env(
        &headless_cfg,
        handover_host,
        Arc::new(NullAudioPlayback),
        |k| (k == UPDATE_HANDOVER_ENV).then(|| "1".to_owned()),
    )
    .await
    .expect("headless run with handover env");
    assert!(
        !outcome.single_instance_acquired,
        "single_instance_acquired must be false when lock acquisition was bypassed"
    );

    // 3. DailyLogWriter is wired to the tracing subscriber and records startup/shutdown events.
    let log_text =
        std::fs::read_to_string(data_dir.join("client.log")).expect("read client.log output");
    assert!(
        log_text.contains("starting noxa-client headless host")
            && log_text.contains("noxa-client headless host shutdown complete"),
        "expected tracing events in client.log, got: {log_text:?}"
    );

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn chat_edited_body_chat_unpinned_and_chat_reaction_map_projection() {
    let data_dir = temp_test_dir("chat-events-proj");
    let host = Arc::new(HeadlessWindowHost::default());
    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    cfg.app_config = AppConfig {
        config_dir: Some(data_dir.clone()),
        identity_manager: Some(IdentityManager::new(&data_dir, "default", "off", None)),
        ..AppConfig::default()
    };
    let mut bridge = ClientUiBridge::new(cfg);

    bridge.apply_app_event(
        "snapshot",
        &json!({
            "server_name": "ChatEvents",
            "root_channels": [{ "id": 1, "name": "General", "clients": [], "children": [] }]
        }),
    );

    bridge.apply_app_event(
        "chat_message",
        &json!({ "id": 77, "channel_id": 1, "from": "Alice", "text": "original text" }),
    );

    // 1. chat_edited reads decrypted `body` (never replaces text with "")
    bridge.apply_app_event(
        "event",
        &json!({
            "type": "chat_edited",
            "data": {
                "message_id": 77,
                "channel_id": 1,
                "body": "decrypted edited body"
            }
        }),
    );
    let msg = &bridge.ui_state().active_server().unwrap().messages[0];
    assert_eq!(msg.text, "decrypted edited body");
    assert!(msg.edited);

    // 2. chat_pinned pins and chat_unpinned unpins
    bridge.apply_app_event(
        "event",
        &json!({
            "type": "chat_pinned",
            "data": { "message_id": 77, "channel_id": 1, "by": "uid-mod" }
        }),
    );
    assert!(bridge.ui_state().active_server().unwrap().messages[0].pinned);

    bridge.apply_app_event(
        "event",
        &json!({
            "type": "chat_unpinned",
            "data": { "message_id": 77, "channel_id": 1, "by": "uid-mod" }
        }),
    );
    assert!(!bridge.ui_state().active_server().unwrap().messages[0].pinned);

    // 3. chat_reaction uses server's `reactions` map and `added`/`by` without double-counting
    let self_uid = bridge.app().identity_uid();
    assert!(!self_uid.is_empty());
    bridge.apply_app_event(
        "event",
        &json!({
            "type": "chat_reaction",
            "data": {
                "message_id": 77,
                "channel_id": 1,
                "reactions": { "👍": 2, "🔥": 1 },
                "by": self_uid,
                "added": true,
                "emoji": "👍"
            }
        }),
    );
    let reactions = &bridge.ui_state().active_server().unwrap().messages[0].reactions;
    assert_eq!(reactions.len(), 2);
    let thumbs = reactions.iter().find(|r| r.emoji == "👍").unwrap();
    assert_eq!(thumbs.count, 2);
    assert!(thumbs.reacted_by_self);

    // Removing self's 👍 drops count to 1 and clears reacted_by_self; 🔥 absent from map is removed
    bridge.apply_app_event(
        "event",
        &json!({
            "type": "chat_reaction",
            "data": {
                "message_id": 77,
                "channel_id": 1,
                "reactions": { "👍": 1 },
                "by": self_uid,
                "added": false,
                "emoji": "👍"
            }
        }),
    );
    let reactions = &bridge.ui_state().active_server().unwrap().messages[0].reactions;
    assert_eq!(reactions.len(), 1);
    assert_eq!(reactions[0].emoji, "👍");
    assert_eq!(reactions[0].count, 1);
    assert!(!reactions[0].reacted_by_self);

    // Removing the last reaction removes the chip cleanly
    bridge.apply_app_event(
        "event",
        &json!({
            "type": "chat_reaction",
            "data": {
                "message_id": 77,
                "channel_id": 1,
                "reactions": {},
                "by": "uid-other",
                "added": false,
                "emoji": "👍"
            }
        }),
    );
    assert!(
        bridge.ui_state().active_server().unwrap().messages[0]
            .reactions
            .is_empty()
    );

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn speaking_and_audio_state_resolve_client_id_to_member_unique_id() {
    let host = Arc::new(HeadlessWindowHost::default());
    let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(
        Arc::clone(&host) as Arc<dyn DesktopWindowHost>
    ));

    bridge.apply_app_event(
        "snapshot",
        &json!({
            "server_name": "VoiceIdMap",
            "root_channels": [
                {
                    "id": 10,
                    "name": "Voice",
                    "clients": [
                        {
                            "client_id": "client-42",
                            "unique_id": "uid-peer-42",
                            "nickname": "Bob",
                            "channel_id": 10,
                            "speaking": false,
                            "muted": false,
                            "deafened": false
                        }
                    ],
                    "children": []
                }
            ]
        }),
    );

    // Server sends speaking_changed & audio_state_changed with ONLY `client_id`
    bridge.apply_app_event(
        "event",
        &json!({
            "type": "speaking_changed",
            "data": { "client_id": "client-42", "channel_id": 10, "speaking": true }
        }),
    );
    assert!(bridge.ui_state().active_server().unwrap().members[0].speaking);

    bridge.apply_app_event(
        "event",
        &json!({
            "type": "audio_state_changed",
            "data": { "client_id": "client-42", "muted": true, "deafened": true }
        }),
    );
    let m = &bridge.ui_state().active_server().unwrap().members[0];
    assert!(m.muted);
    assert!(m.deafened);

    bridge.shutdown().await;
}

#[tokio::test]
async fn replayed_duplicate_message_suppresses_notifications_and_dm_send_disabled_without_hooks() {
    let host = Arc::new(HeadlessWindowHost::default());
    let audio = Arc::new(RecordingAudioPlayback::new());
    let toast_backend = RecordingToastBackend::new();

    let mut settings = default_settings();
    settings.play_sounds = true;
    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    cfg.app_config.settings = settings;
    cfg.audio_cues = AudioCueResolver::from_repo_root(&repo_root_dir());
    cfg.audio_playback = Arc::clone(&audio) as Arc<dyn noxa_cmd_client::AudioPlaybackBackend>;
    cfg.toast_backend = Some(Arc::clone(&toast_backend) as Arc<dyn ToastBackend>);

    let mut bridge = ClientUiBridge::new(cfg);
    assert!(bridge.toasts().init("noxa-client", ""));
    assert!(
        !bridge.dm_e2ee_supported(),
        "default headless bridge has no E2EE DM hooks"
    );

    bridge.apply_app_event(
        "snapshot",
        &json!({
            "server_name": "ReplayTest",
            "root_channels": [{ "id": 1, "name": "General", "clients": [], "children": [] }]
        }),
    );

    let dm_payload = json!({
        "id": 901,
        "from_unique_id": "uid-alice",
        "from": "Alice",
        "text": "hello once",
        "direct": true
    });
    bridge.apply_app_event("dm_message", &dm_payload);
    assert_eq!(bridge.ui_state().unread_notifications, 1);
    assert_eq!(
        bridge.ui_state().active_server().unwrap().dm_conversations[0].unread_count,
        1
    );
    assert_eq!(toast_backend.shown_count(), 1);
    assert_eq!(
        audio.played().iter().filter(|(c, _)| c.id == "dm").count(),
        1
    );

    // Replaying the exact same message (e.g. tab-switch journal replay) must NOT re-trigger
    // unread increments, toasts, or sound cues.
    bridge.apply_app_event("dm_message", &dm_payload);
    assert_eq!(bridge.ui_state().unread_notifications, 1);
    assert_eq!(
        bridge.ui_state().active_server().unwrap().dm_conversations[0].unread_count,
        1
    );
    assert_eq!(toast_backend.shown_count(), 1);
    assert_eq!(
        audio.played().iter().filter(|(c, _)| c.id == "dm").count(),
        1
    );

    // Without E2EE DM hooks, OpenDirectMessages and DM SendMessage report explicit error
    // without mutating composer scope/state or attempting doomed send.
    bridge.dispatch_ui_action(UiAction::OpenDirectMessages);
    assert_eq!(
        bridge.ui_state().active_server().unwrap().center_mode,
        CenterViewMode::ChannelChat
    );
    assert!(
        bridge
            .ui_state()
            .toasts
            .iter()
            .any(|t| t.title == "Direct messages unavailable")
    );

    bridge
        .ui_state_mut()
        .active_server_mut()
        .unwrap()
        .composer_text = "keep my draft".to_owned();
    bridge.dispatch_ui_action(UiAction::SendMessage {
        channel_id: 0,
        dm_id: Some("uid-alice".to_owned()),
        scope: ComposerScope::Direct,
        text: "keep my draft".to_owned(),
        reply_to_id: None,
    });
    assert_eq!(
        bridge.ui_state().active_server().unwrap().composer_text,
        "keep my draft"
    );
    assert!(
        bridge
            .ui_state()
            .active_server()
            .unwrap()
            .send_error
            .as_deref()
            .is_some_and(|e| e.contains("E2EE direct-message"))
    );

    bridge.shutdown().await;
}

#[tokio::test]
async fn origin_tab_routing_overflow_resync_toast_origin_stale_connect_and_rules_matching() {
    let host = Arc::new(HeadlessWindowHost::default());
    let toast_backend = RecordingToastBackend::new();
    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    cfg.toast_backend = Some(Arc::clone(&toast_backend) as Arc<dyn ToastBackend>);
    let mut bridge = ClientUiBridge::new(cfg);
    assert!(bridge.toasts().init("noxa-client", ""));

    bridge.ui_state_mut().show_login = false;
    bridge.ui_state_mut().servers = vec![
        ServerTabState {
            tab_id: "tab-a".to_owned(),
            label: "ServerA".to_owned(),
            connected: true,
            active_channel_id: 1,
            channels: vec![ChannelTreeItem {
                id: 1,
                name: "General".to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ServerTabState {
            tab_id: "tab-b".to_owned(),
            label: "ServerB".to_owned(),
            connected: true,
            active_channel_id: 1,
            channels: vec![ChannelTreeItem {
                id: 1,
                name: "General".to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        },
    ];
    bridge.ui_state_mut().active_server_idx = 1; // Active = tab-b

    // 1. Queued AppEvent originating from tab-a must NOT project into active tab-b!
    bridge
        .event_sender()
        .try_send(BridgeEvent::AppEvent {
            origin_tab_id: Some("tab-a".to_owned()),
            name: "event".to_owned(),
            payload: json!({
                "type": "chat",
                "data": { "id": 301, "channel_id": 1, "from": "Alice", "text": "only in tab-a" }
            }),
        })
        .expect("enqueue");
    bridge.drain_events();
    assert_eq!(bridge.ui_state().servers[0].messages.len(), 1);
    assert_eq!(
        bridge.ui_state().servers[0].messages[0].text,
        "only in tab-a"
    );
    assert!(
        bridge.ui_state().servers[1].messages.is_empty(),
        "tab-a event must never bleed into active tab-b"
    );

    // 2. Event queue overflow flag triggers resync + warning toast on drain_events()
    let (full_tx, mut _full_rx) = tokio::sync::mpsc::channel(1);
    let sink = BridgeEventSink::new(full_tx);
    noxa_client::runtime::EventSink::emit(&sink, "ping", json!({}));
    noxa_client::runtime::EventSink::emit(&sink, "ping", json!({}));
    assert!(
        sink.overflow_flag().load(Ordering::Acquire),
        "overflow flag must be set when try_send hits Full"
    );

    bridge.event_overflow_flag().store(true, Ordering::Release);
    bridge.drain_events();
    assert!(!bridge.event_overflow_flag().load(Ordering::Acquire));
    assert!(
        bridge
            .ui_state()
            .toasts
            .iter()
            .any(|t| t.title == "Event queue overflow")
    );

    // 3. Native toast activation routes to originating tab-a (not active tab-b),
    //    and drops with error toast once tab-a is closed.
    bridge.apply_app_event_for_tab(
        Some("tab-a"),
        "dm_message",
        &json!({
            "id": 401,
            "from_unique_id": "uid-alice",
            "from": "Alice",
            "text": "ping from tab-a",
            "direct": true
        }),
    );
    let toast_xml = toast_backend
        .shown
        .lock()
        .unwrap()
        .last()
        .expect("shown toast")
        .xml
        .clone();
    let open_marker = format!("{NATIVE_TOAST_PREFIX}open:");
    let start = toast_xml.find(&open_marker).expect("open marker") + open_marker.len();
    let token = toast_xml[start..start + 32].to_owned();

    // Activate open -> switches from tab-b back to originating tab-a
    bridge.toasts().handle_activation(
        &format!("{NATIVE_TOAST_PREFIX}open:{token}"),
        &[] as &[WinToastUserData],
        std::time::Instant::now(),
    );
    bridge.drain_events();
    assert_eq!(bridge.ui_state().active_server().unwrap().tab_id, "tab-a");
    assert_eq!(
        bridge
            .ui_state()
            .active_server()
            .unwrap()
            .active_dm_id
            .as_deref(),
        Some("uid-alice")
    );

    // Issue a second DM toast on tab-a, close tab-a, and activate -> must NOT touch tab-b
    bridge.apply_app_event_for_tab(
        Some("tab-a"),
        "dm_message",
        &json!({
            "id": 402,
            "from_unique_id": "uid-alice",
            "from": "Alice",
            "text": "second ping",
            "direct": true
        }),
    );
    let toast_xml2 = toast_backend
        .shown
        .lock()
        .unwrap()
        .last()
        .expect("second toast")
        .xml
        .clone();
    let start2 = toast_xml2.find(&open_marker).expect("open marker 2") + open_marker.len();
    let token2 = toast_xml2[start2..start2 + 32].to_owned();

    bridge.dispatch_ui_action(UiAction::CloseServerTab(0));
    assert_eq!(bridge.ui_state().servers.len(), 1);
    assert_eq!(bridge.ui_state().active_server().unwrap().tab_id, "tab-b");

    bridge.toasts().handle_activation(
        &format!("{NATIVE_TOAST_PREFIX}open:{token2}"),
        &[] as &[WinToastUserData],
        std::time::Instant::now(),
    );
    bridge.drain_events();
    assert_eq!(
        bridge.ui_state().active_server().unwrap().center_mode,
        CenterViewMode::ChannelChat
    );
    assert!(
        bridge
            .ui_state()
            .toasts
            .iter()
            .any(|t| t.title == "Notification expired")
    );

    // 4. Stale ConnectCompleted for closed tab-a must NOT recreate a ghost tab!
    bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::ConnectCompleted {
                addr: "old.example:9987".to_owned(),
                nickname: "Ghost".to_owned(),
                result: ConnectTabResult {
                    tab_id: "tab-a".to_owned(),
                    error: String::new(),
                    ..Default::default()
                },
            },
        ))
        .expect("enqueue stale connect");
    bridge.drain_events();
    assert_eq!(bridge.ui_state().servers.len(), 1);
    assert!(
        !bridge
            .ui_state()
            .servers
            .iter()
            .any(|s| s.tab_id == "tab-a")
    );

    // 5. RulesAcceptResult must match both originating tab_id and version
    bridge.apply_app_event_for_tab(
        Some("tab-b"),
        "server_rules",
        &json!({ "hash": "rules-v5", "text": "Follow the rules.", "accepted": false }),
    );
    assert!(bridge.ui_state().login.rules_prompt.is_some());

    // Wrong version -> ignored
    bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::RulesAcceptResult {
                tab_id: "tab-b".to_owned(),
                version: "rules-v4".to_owned(),
                result: Ok(()),
            },
        ))
        .expect("enqueue wrong version");
    // Wrong tab -> ignored
    bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::RulesAcceptResult {
                tab_id: "tab-a".to_owned(),
                version: "rules-v5".to_owned(),
                result: Ok(()),
            },
        ))
        .expect("enqueue wrong tab");
    bridge.drain_events();
    assert!(
        bridge.ui_state().login.rules_prompt.is_some(),
        "mismatched tab_id or version must not clear active rules prompt"
    );

    // Exact (tab-b, rules-v5) -> clears rules prompt
    bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::RulesAcceptResult {
                tab_id: "tab-b".to_owned(),
                version: "rules-v5".to_owned(),
                result: Ok(()),
            },
        ))
        .expect("enqueue matching rules accept");
    bridge.drain_events();
    assert!(bridge.ui_state().login.rules_prompt.is_none());
    assert!(!bridge.ui_state().show_login);

    bridge.shutdown().await;
}

#[tokio::test]
async fn recent_servers_preserved_across_save_settings_and_role_policy_update() {
    let data_dir = temp_test_dir("recents-and-roles");
    let host = Arc::new(HeadlessWindowHost::default());
    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    cfg.app_config = AppConfig {
        settings: default_settings(),
        settings_path: Some(data_dir.join("settings.json")),
        config_dir: Some(data_dir.clone()),
        ..AppConfig::default()
    };
    let mut bridge = ClientUiBridge::new(cfg);

    // Snapshot settings before a recent server is added by ConnectCompleted
    let stale_settings = bridge.ui_state().settings_draft.settings.clone();
    assert!(stale_settings.recents.is_empty());

    // Simulate ConnectCompleted adding a recent server
    bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::ConnectCompleted {
                addr: "guild.example:9987".to_owned(),
                nickname: "Alice".to_owned(),
                result: ConnectTabResult {
                    tab_id: "tab-1".to_owned(),
                    error: String::new(),
                    ..Default::default()
                },
            },
        ))
        .expect("enqueue connect");
    bridge.drain_events();
    assert_eq!(bridge.app().get_settings().recents.len(), 1);
    assert_eq!(bridge.ui_state().login.recents.len(), 1);
    assert_eq!(bridge.ui_state().settings_draft.settings.recents.len(), 1);

    // Saving an unrelated setting (even from stale_settings without recents) preserves recents!
    let mut edited = stale_settings;
    edited.theme = ThemeId::ConsoleDark.as_str().to_owned();
    bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(edited)));
    let committed = bridge.app().get_settings();
    assert_eq!(committed.theme, ThemeId::ConsoleDark.as_str());
    assert_eq!(
        committed.recents.len(),
        1,
        "SaveSettings must preserve recent servers added outside settings_draft"
    );
    assert_eq!(committed.recents[0].addr, "guild.example:9987");

    // Role update without loaded role policy must fail with explicit error instead of
    // submitting expected_revision = 0 and empty Role fields.
    bridge.dispatch_ui_action(UiAction::SaveRolePermissions {
        role_id: "2".to_owned(),
        capabilities: vec![("send_messages".to_owned(), true)],
    });
    assert!(
        bridge
            .ui_state()
            .admin_panel
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("not been loaded"))
    );

    // Load authoritative RoleState for tab-1, then verify update preserves fields & rollback works
    let role_state = noxa_netproto::RoleState {
        policy: RolePolicy {
            revision: 7,
            owner_id: 1,
            everyone_id: 1,
            roles: vec![Role {
                id: 2,
                name: "Moderator".to_owned(),
                position: 1,
                color: "#33aa66".to_owned(),
                deletion_protected: true,
                permissions: vec![Capability::CONNECT],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    bridge.apply_role_state("tab-1", &role_state);
    assert_eq!(bridge.ui_state().admin_panel.roles.len(), 1);
    assert_eq!(bridge.ui_state().admin_panel.roles[0].name, "Moderator");

    // Simulate failed RoleUpdateCompleted rolling back optimistic UI capabilities
    bridge.ui_state_mut().admin_panel.roles[0].capabilities =
        vec![("send_messages".to_owned(), true)];
    bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::RoleUpdateCompleted {
                tab_id: "tab-1".to_owned(),
                role_id: "2".to_owned(),
                updated_role: Role {
                    id: 2,
                    name: "Moderator".to_owned(),
                    position: 1,
                    color: "#33aa66".to_owned(),
                    deletion_protected: true,
                    permissions: vec![Capability::SEND_MESSAGES],
                    ..Default::default()
                },
                previous_capabilities: vec![("connect".to_owned(), true)],
                result: Err("role revision conflict".to_owned()),
            },
        ))
        .expect("enqueue role conflict");
    bridge.drain_events();
    assert_eq!(
        bridge.ui_state().admin_panel.roles[0].capabilities,
        vec![("connect".to_owned(), true)],
        "failed role update must roll back optimistic UI capabilities"
    );

    // Verify BridgeEventSink channel capacity constant is respected
    assert_eq!(BRIDGE_EVENT_CHANNEL_CAPACITY, 4096);

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&data_dir);
}
