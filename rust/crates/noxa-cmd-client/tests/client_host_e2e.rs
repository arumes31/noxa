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
    AudioMode, AudioPacket, Camera, CaptureConfig, CaptureError, CaptureStats, CapturedFrame,
    DisplayCapturePower, DisplayCapturePowerBackend, EncoderInfo, GamingOverlayBackend,
    GamingOverlayController, GamingOverlayMonitor, GamingOverlaySnapshot, GamingOverlayWindow,
    MonitorTarget, NATIVE_TOAST_PREFIX, NativeAudioSession, NativeCaptureBackend,
    NativeCaptureSession, OverlayImage, Scene, Source, ToastBackend, UPDATE_HANDOVER_ENV,
    UPDATE_SUPERVISOR_ARGUMENT, WinToast, WinToastAppData, WinToastError, WinToastUserData,
    WindowTarget,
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
    ClientUiBridge, LocalRatchetBridgeEvent,
};
use noxa_cmd_client::cli::{
    CliCommand, ClientDiagnostics, ClientLaunchConfig, parse_cli_args, parse_protocol_url,
};
use noxa_cmd_client::e2ee_hooks::HostE2eeHooks;
use noxa_cmd_client::host::{
    DesktopWindowHost, HeadlessRunSummary, HeadlessWindowHost, UpdateSupervisorPlan, dispatch_cli,
    prepare_client_session, run_client_app, run_client_app_with_env, run_update_supervisor_with,
};
use noxa_cmd_client::native_window::{
    DEFAULT_WINDOW_SIZE, EframeWindowHost, MIN_WINDOW_SIZE, NoxaEframeApp, build_native_options,
    build_native_options_with_tray,
};
use noxa_config::Config;
use noxa_linkpreview::{
    HttpRequest, HttpResponse, Service as LinkPreviewService, Transport, TransportFuture,
};
use noxa_server::{
    AuthBackend, BackendError, ChatContentExtension, ChatKeyManager, ChatKeySealer, ChatStore,
    CompositeExtensionDispatcher, ContentStoreError, Deps, ExtensionDispatcher,
    FilesAssetsExtension, ScopeKeyStore, StaticRoleAuthority, TcpServer,
};
use noxa_state::{Channel, Manager as StateManager};
use noxa_store::{ChatMessage, LegacyChatRow, PinnedMessage, ScopeKey};
use noxa_tlscert::ensure as ensure_tls_cert;
use noxa_ui::{
    ActiveCallState, CenterViewMode, ChannelKind, ChannelTreeItem, ComposerScope, ConversationKey,
    DialogState, E2eeBadgeState, LinkedDeviceEntry, PreviewKey, PreviewProvider, PreviewState,
    ReplyPreview, ServerTabState, SettingsTab, SpeechLocale, ThemeId, UiAction, UpdaterPhase,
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

    let mut out = Vec::new();
    dispatch_cli(&["noxa-client", "--licenses"], &mut out)
        .await
        .expect("licences");
    let text = String::from_utf8(out).expect("utf8");
    for part in [
        "The Sora Project Authors",
        "The Outfit Project Authors",
        "The JetBrains Mono Project Authors",
        "UBUNTU FONT LICENCE",
        "John Slegers",
        "Kenney",
        "Xiph.Org",
        "The WebRTC Project Authors",
        "Alakazam Labs",
        "Apache License",
        "Third-party Rust crates",
    ] {
        assert!(text.contains(part), "{part}");
    }

    // --noxa-update-supervisor detection, strict arg rejection, and empty-plan rejection
    let parsed = parse_cli_args(&["noxa-client", UPDATE_SUPERVISOR_ARGUMENT]).expect("parse");
    assert!(matches!(parsed, CliCommand::UpdateSupervisor { .. }));
    assert!(parse_cli_args(&["noxa-client", UPDATE_SUPERVISOR_ARGUMENT, "--extra"]).is_err());
    let mut sup_out = Vec::new();
    let empty_plan: &[u8] = b"";
    assert!(
        run_update_supervisor_with(
            &[UPDATE_SUPERVISOR_ARGUMENT.to_owned()],
            &mut &empty_plan[..],
            std::path::Path::new("noxa-client.exe"),
            &[],
            &noxa_client_updater::OsProcessLauncher,
            Arc::new(noxa_client_updater::DefaultExclusiveRename),
            &mut sup_out,
        )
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
    assert!(diag_text.contains(&format!("tray={}", noxa_client_win32::has_os_tray())));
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
    assert!(parse_cli_args(&["noxa-client", "--headless", "你好你好"]).is_err());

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

    assert!(parse_cli_args(&["noxa-client", "--headless", "--unknown-flag"]).is_err());
    assert!(parse_cli_args(&["noxa-client", "--data-dir"]).is_err());
    assert!(parse_cli_args(&["noxa-client", "--connect"]).is_err());
    assert!(parse_cli_args(&["noxa-client", "random-positional-arg", "--headless"]).is_err());

    // A window start opens anyway: the user has no console to read an error.
    for bad in [
        "noxa://",
        "noxa://user:pass@example.com",
        "你好你好",
        "-Embedding",
    ] {
        match parse_cli_args(&["noxa-client", bad, "--minimized"]) {
            Ok(CliCommand::Run(cfg)) => {
                assert!(cfg.arguments_ignored && cfg.minimized, "{bad}");
                assert!(cfg.protocol_url.is_none(), "{bad}");
            }
            other => panic!("{bad} ended the start: {other:?}"),
        }
    }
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

#[derive(Default)]
struct RecordingPowerBackend {
    awake: AtomicBool,
    shut_down: AtomicBool,
}

impl DisplayCapturePowerBackend for RecordingPowerBackend {
    fn create(&self) -> Result<usize, String> {
        self.awake.store(true, Ordering::Release);
        Ok(1)
    }
    fn set(&self, _handle: usize, _kind: u32) -> Result<(), String> {
        Ok(())
    }
    fn clear(&self, _handle: usize, _kind: u32) -> Result<(), String> {
        Ok(())
    }
    fn close(&self, _handle: usize) -> Result<(), String> {
        self.awake.store(false, Ordering::Release);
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

struct FakeCapture;

impl NativeCaptureSession for FakeCapture {
    fn request_keyframe(&self) {}
    fn set_paused(&self, _: bool) {}
    fn set_fps(&self, _: i32) {}
    fn set_bitrate(&self, _: i64) {}
    fn set_max_size(&self, _: i32, _: i32) {}
    fn set_scene(&self, _: Scene, _: Vec<OverlayImage>) {}
    fn info(&self) -> EncoderInfo {
        EncoderInfo::default()
    }
    fn stats(&self) -> CaptureStats {
        CaptureStats::default()
    }
    fn close(&self) {}
}

impl NativeCaptureBackend for FakeCapture {
    fn supported(&self) -> bool {
        true
    }
    fn monitors(&self) -> Vec<MonitorTarget> {
        Vec::new()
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
        (true, false)
    }
    fn thumbnails(&self, _: &[Source], _: i32, _: i32, _: Duration) -> HashMap<Source, Vec<u8>> {
        HashMap::new()
    }
    fn start(
        &self,
        _: CaptureConfig,
        _: Box<dyn Fn(CapturedFrame) + Send + Sync>,
    ) -> Result<Box<dyn NativeCaptureSession>, CaptureError> {
        Ok(Box::new(FakeCapture))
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

#[tokio::test]
async fn every_capture_of_the_bridge_keeps_the_computer_awake_until_it_ends() {
    let power = Arc::new(RecordingPowerBackend::default());
    let mut cfg = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
    cfg.display_power = Some(Arc::new(DisplayCapturePower::new(
        Arc::clone(&power) as Arc<dyn DisplayCapturePowerBackend>
    )));
    cfg.native_capture_backend = Some(Arc::new(FakeCapture));
    let mut bridge = ClientUiBridge::new(cfg);
    let awake = async |expected: bool| {
        for _ in 0..1000 {
            if power.awake.load(Ordering::Acquire) == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("awake is not {expected}");
    };
    let start = |bridge: &ClientUiBridge| {
        let capture = bridge.native_capture();
        capture
            .start(CaptureConfig::default(), Box::new(|_| {}))
            .unwrap()
    };

    let share = start(&bridge);
    awake(true).await;
    share.close();
    awake(false).await;

    // The app is closed while a share still runs.
    let _share = start(&bridge);
    awake(true).await;
    bridge.shutdown().await;
    assert!(!power.awake.load(Ordering::Acquire));
}

#[tokio::test]
async fn bridge_projection_actions_controllers_settings_and_shutdown() {
    let data_dir = temp_test_dir("bridge-unit");
    let host = Arc::new(HeadlessWindowHost::default());
    let audio = Arc::new(RecordingAudioPlayback::new());
    let toast_backend = RecordingToastBackend::new();
    let (overlay_backend, overlay_win) = RecordingOverlayBackend::new();
    let power_backend = Arc::new(RecordingPowerBackend::default());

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
    // Undeafening leaves the microphone muted, which silences message sounds.
    bridge.dispatch_ui_action(UiAction::ToggleMicMute);
    assert!(!bridge.tray().status().muted);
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
        server_password: String::new(),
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
        server_password: String::new(),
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

    // A guest sees typing in the server chat, unless the writer hides it.
    let guest_dir = temp_test_dir("live-guest");
    let guest_host = Arc::new(HeadlessWindowHost::default());
    let mut guest_cfg = BridgeConfig::with_host(guest_host as Arc<dyn DesktopWindowHost>);
    guest_cfg.app_config = AppConfig {
        settings: {
            let mut s = default_settings();
            s.disable_quic = true;
            s
        },
        settings_path: Some(guest_dir.join("settings.json")),
        config_dir: Some(guest_dir.clone()),
        known_servers: Some(Arc::clone(&known_servers)),
        identity_manager: Some(IdentityManager::new(&guest_dir, "default", "off", None)),
        ..AppConfig::default()
    };
    let mut guest = ClientUiBridge::new(guest_cfg);
    guest.dispatch_ui_action(UiAction::ConnectSubmit {
        addr: addr.clone(),
        nickname: "Guest".to_owned(),
        display_name: "Guest".to_owned(),
        password: String::new(),
        server_password: String::new(),
        remember_password: false,
        guest_mode: true,
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !guest
        .ui_state()
        .active_server()
        .is_some_and(|s| s.connected && !s.channels.is_empty())
    {
        guest.drain_events();
        assert!(
            tokio::time::Instant::now() < deadline,
            "guest did not connect: {:?}",
            guest.ui_state().login.error
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    guest.dispatch_ui_action(UiAction::SetComposerScope(ComposerScope::Server));
    bridge.dispatch_ui_action(UiAction::SetComposerScope(ComposerScope::Server));
    for (hide, draft) in [(true, "secret"), (false, "open")] {
        bridge
            .app()
            .update_settings(|s| s.hide_chat_activity = hide)
            .unwrap();
        bridge
            .ui_state_mut()
            .active_server_mut()
            .unwrap()
            .composer_text = String::new();
        bridge.drain_events();
        bridge
            .ui_state_mut()
            .active_server_mut()
            .unwrap()
            .composer_text = draft.to_owned();
        let mut seen = false;
        for _ in 0..75 {
            bridge.drain_events();
            guest.drain_events();
            let srv = guest.ui_state().active_server().unwrap();
            seen |= srv.channel_typing_peers == ["RustDesktop"];
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(seen, !hide, "hide_chat_activity = {hide}");
    }
    guest.shutdown().await;
    let _ = std::fs::remove_dir_all(&guest_dir);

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

    // The camera is not shown as on before it runs.
    bridge.dispatch_rendered_ui_action(UiAction::ToggleCamera);
    assert!(
        !bridge
            .ui_state()
            .active_server()
            .unwrap()
            .active_call
            .as_ref()
            .unwrap()
            .camera_on
    );

    // Screen share opens the Screen Share Picker modal instead of toggling live immediately.
    bridge.dispatch_rendered_ui_action(UiAction::ToggleScreenShare);
    assert_eq!(bridge.ui_state().dialog, DialogState::ScreenSharePicker);
    assert!(
        !bridge
            .ui_state()
            .active_server()
            .unwrap()
            .active_call
            .as_ref()
            .unwrap()
            .screen_sharing
    );
    bridge.dispatch_ui_action(UiAction::CloseDialog);
    // Stopping an active screen share turns it off.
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
        !bridge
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
            conversation: ConversationKey::Channel(0),
            text: "stale closed tab draft".to_owned(),
            reply_to: None,
            error: "disconnected".to_owned(),
            in_outbox: false,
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
            conversation: ConversationKey::Channel(0),
            text: "failed text".to_owned(),
            reply_to: Some(reply.clone()),
            error: "timeout".to_owned(),
            in_outbox: false,
        },
    ))
    .expect("enqueue");
    bridge.drain_events();
    let srv = bridge.ui_state().active_server().unwrap();
    assert_eq!(srv.composer_text, "failed text");
    assert_eq!(srv.reply_to.as_ref().map(|r| r.message_id), Some(99));

    // A private message that failed after the user moved on to a channel must not
    // show up in that channel's composer.
    let srv = bridge.ui_state_mut().active_server_mut().unwrap();
    srv.composer_text.clear();
    srv.reply_to = None;
    srv.send_error = None;
    tx.try_send(BridgeEvent::AsyncOutcome(
        BridgeAsyncOutcome::SendMessageFailed {
            tab_id: "tab-c".to_owned(),
            send_seq: 12,
            conversation: ConversationKey::Direct("uid-alice".to_owned()),
            text: "private words".to_owned(),
            reply_to: None,
            error: "timeout".to_owned(),
            in_outbox: false,
        },
    ))
    .expect("enqueue");
    bridge.drain_events();
    let srv = bridge.ui_state_mut().active_server_mut().unwrap();
    assert_eq!(srv.composer_text, "");
    assert_eq!(srv.send_error, None);
    srv.active_dm_id = Some("uid-alice".to_owned());
    srv.center_mode = CenterViewMode::DirectMessages;
    srv.sync_composer();
    assert_eq!(srv.composer_text, "private words");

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
                prev_active_call: prev_call.map(Box::new),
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
async fn native_eframe_host_config_single_instance_flag_and_tracing_log() {
    let data_dir = temp_test_dir("native-eframe-and-log");

    // 1. ADR-001 native eframe viewport configuration & ViewportCommand queue
    let opts = build_native_options(noxa_client::desktop::WINDOW_TITLE, false);
    assert_eq!(opts.viewport.decorations, Some(false));
    assert_eq!(
        opts.viewport.inner_size,
        Some(egui::vec2(DEFAULT_WINDOW_SIZE[0], DEFAULT_WINDOW_SIZE[1]))
    );
    assert_eq!(
        opts.viewport.min_inner_size,
        Some(egui::vec2(MIN_WINDOW_SIZE[0], MIN_WINDOW_SIZE[1]))
    );
    assert_eq!(
        opts.viewport.title.as_deref(),
        Some(noxa_client::desktop::WINDOW_TITLE)
    );
    assert_eq!(opts.viewport.visible, None);

    let hidden_opts = build_native_options(noxa_client::desktop::WINDOW_TITLE, true);
    assert_eq!(hidden_opts.viewport.visible, None);

    let tray_hidden_opts =
        build_native_options_with_tray(noxa_client::desktop::WINDOW_TITLE, true, true);
    assert_eq!(tray_hidden_opts.viewport.visible, Some(false));

    let native_host = EframeWindowHost::default();
    native_host.minimize();
    assert!(native_host.is_minimized());
    assert!(native_host.toggle_maximize());
    assert!(native_host.is_maximized());
    native_host.start_drag();
    assert_eq!(native_host.drag_count(), 1);
    native_host.set_always_on_top(true);
    assert!(native_host.is_always_on_top());
    native_host.flash();
    assert_eq!(native_host.flash_count(), 1);
    // Without a real OS tray backend, hide_to_tray minimizes instead of hiding invisibly.
    native_host.hide_to_tray();
    assert!(!native_host.is_hidden());
    assert!(native_host.is_minimized());
    native_host.show_from_tray();
    assert!(!native_host.is_hidden());
    assert!(!native_host.is_minimized());
    native_host.focus();
    assert_eq!(native_host.focus_count(), 1);
    native_host.close();
    assert!(native_host.is_close_requested());

    let cmds = native_host.drain_viewport_commands();
    assert!(cmds.contains(&egui::ViewportCommand::Minimized(true)));
    assert!(!cmds.contains(&egui::ViewportCommand::Visible(false)));
    assert!(cmds.contains(&egui::ViewportCommand::Maximized(true)));
    assert!(cmds.contains(&egui::ViewportCommand::StartDrag));
    assert!(cmds.contains(&egui::ViewportCommand::WindowLevel(
        egui::WindowLevel::AlwaysOnTop
    )));
    assert!(cmds.contains(&egui::ViewportCommand::Close));

    // When a real OS tray backend is attached (Wave C2), hide_to_tray hides the viewport.
    let tray_host = EframeWindowHost::default().with_os_tray(true);
    tray_host.hide_to_tray();
    assert!(tray_host.is_hidden());
    assert!(
        tray_host
            .drain_viewport_commands()
            .contains(&egui::ViewportCommand::Visible(false))
    );

    assert!(
        native_host
            .open_external_url("https://example.com/noxa")
            .is_ok()
    );
    assert!(
        native_host
            .open_external_url("javascript:alert(1)")
            .is_err()
    );
    assert!(native_host.open_external_url("file:///etc/passwd").is_err());
    assert_eq!(native_host.opened_urls(), vec!["https://example.com/noxa"]);

    let diag = ClientDiagnostics::collect(&ClientLaunchConfig::default(), None);
    assert!(diag.capabilities.native_gpu_surface);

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
                attempt_id: 0,
                reconnect_tab_id: None,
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
                attempt_id: 0,
                reconnect_tab_id: None,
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
    // Desktop theme is always normalized to "midnight" (`normalize_settings`), so mutate a
    // persisted user preference (`ui_font`) to verify the save committed alongside preserved recents.
    let mut edited = stale_settings;
    edited.ui_font = "sora".to_owned();
    bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(edited)));
    let committed = bridge.app().get_settings();
    assert_eq!(committed.ui_font, "sora");
    assert_eq!(committed.theme, ThemeId::Midnight.as_str());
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

// =========================================================================
// 7. Wave C1 Regression Tests: E2EE DM + olm_pending, Encrypted Identity
//    Export, Linked-Device Revocation, and Update Supervisor Lifecycle
// =========================================================================

#[tokio::test]
async fn wave_c1_e2ee_dm_send_receive_and_olm_pending_consumer() {
    use noxa_client::e2ee::{open_dm, seal_dm, signed_e2e_key_record};
    use noxa_client::identity::Identity;
    use noxa_client::runtime::{
        ConnCapabilities, ConnConfig, ConnManager, DialedStream, TransportKind, read_frame_async,
        write_frame_async,
    };
    use noxa_netproto::{
        ChatSend, KeyRequest, KeyResponse, MSG_CHAT_SEND, MSG_KEY_REQUEST, MSG_KEY_RESPONSE,
        decode, encode,
    };

    let data_dir = temp_test_dir("wave-c1-e2ee-dm");
    let id_mgr = IdentityManager::new(&data_dir, "default", "off", None);
    let (alice_id, _) = id_mgr.active_identity().expect("alice identity");
    let alice_uid = alice_id.unique_id().expect("alice uid");
    let (alice_x_pub, _alice_x_priv) = alice_id.x25519().expect("alice x25519");
    let alice_record = signed_e2e_key_record(&alice_id, &alice_uid).expect("alice record");

    let bob_id = Identity::generate("bob").expect("bob identity");
    let bob_uid = bob_id.unique_id().expect("bob uid");
    let (_bob_x_pub, bob_x_priv) = bob_id.x25519().expect("bob x25519");
    let bob_record = signed_e2e_key_record(&bob_id, &bob_uid).expect("bob record");

    let hooks = HostE2eeHooks::new(&data_dir, id_mgr.deletion_fence());
    let host = Arc::new(HeadlessWindowHost::default());
    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>)
        .with_e2ee_hooks(Arc::clone(&hooks));
    cfg.app_config.config_dir = Some(data_dir.clone());
    cfg.app_config.identity_manager = Some(id_mgr);

    let mut bridge = ClientUiBridge::new(cfg);
    assert!(
        bridge.dm_e2ee_supported(),
        "HostE2eeHooks must enable dm_e2ee_supported"
    );

    // Attach a real duplex ConnManager stream to Alice's App tab.
    let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
    let cm = ConnManager::new(ConnConfig {
        tab_id: "tab-dm".to_owned(),
        identity: Some(alice_id.clone()),
        ..ConnConfig::default()
    });
    cm.configure_session_for_test(
        "127.0.0.1:9987",
        "cid-alice",
        &alice_uid,
        "dev-alice",
        "legacy",
        ConnCapabilities {
            olm: false,
            dm_devices: false,
            ..ConnCapabilities::default()
        },
    );
    let _epoch = cm.attach_stream(DialedStream {
        stream: Box::new(client_io),
        transport: TransportKind::TcpTls,
        remote_addr: Some("127.0.0.1:9987".to_owned()),
    });
    let tab_id =
        bridge
            .app()
            .register_tab_with_cm(Arc::clone(&cm), "127.0.0.1:9987", "Alice", "", true);

    bridge.ui_state_mut().show_login = false;
    bridge.ui_state_mut().servers = vec![ServerTabState {
        tab_id: tab_id.clone(),
        label: "E2EE DM Test".to_owned(),
        connected: true,
        active_channel_id: 1,
        channels: vec![ChannelTreeItem {
            id: 1,
            name: "General".to_owned(),
            ..Default::default()
        }],
        ..Default::default()
    }];
    bridge.ui_state_mut().active_server_idx = 0;

    // Mock server handles MSG_KEY_REQUEST (returning Bob's signed key record)
    // and captures MSG_CHAT_SEND to prove ciphertext-only transmission.
    let bob_record_for_srv = bob_record.clone();
    let bob_uid_for_srv = bob_uid.clone();
    let server_task = tokio::spawn(async move {
        let mut captured_send: Option<ChatSend> = None;
        while let Ok(frame) = read_frame_async(&mut server_io).await {
            let mt = noxa_netproto::MessageType(frame.msg_type);
            if mt == MSG_KEY_REQUEST {
                let req = decode::<KeyRequest>(Some(&frame)).expect("decode KeyRequest");
                assert_eq!(req.unique_id, bob_uid_for_srv);
                let resp = KeyResponse {
                    unique_id: bob_uid_for_srv.clone(),
                    public_key: bob_record_for_srv.clone(),
                    ..Default::default()
                };
                let resp_frame = encode(MSG_KEY_RESPONSE, &resp).expect("encode KeyResponse");
                write_frame_async(&mut server_io, &resp_frame)
                    .await
                    .expect("write KeyResponse");
            } else if mt == MSG_CHAT_SEND {
                let send = decode::<ChatSend>(Some(&frame)).expect("decode ChatSend");
                captured_send = Some(send);
                break;
            }
        }
        captured_send
    });

    // 1. Alice sends an E2EE DM to Bob through ClientUiBridge -> App -> HostE2eeHooks
    bridge.dispatch_ui_action(UiAction::OpenDirectMessages);
    assert_eq!(
        bridge.ui_state().active_server().unwrap().center_mode,
        CenterViewMode::DirectMessages
    );
    bridge.dispatch_ui_action(UiAction::SendMessage {
        channel_id: 0,
        dm_id: Some(bob_uid.clone()),
        scope: ComposerScope::Direct,
        text: "secret e2ee dm payload".to_owned(),
        reply_to_id: None,
    });

    let sent = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server task timed out")
        .expect("server task join")
        .expect("server received MSG_CHAT_SEND");
    assert!(sent.enc, "DM must be sent with enc=true");
    assert_eq!(sent.to_unique_id, bob_uid);
    assert!(
        !sent.text.contains("secret e2ee dm payload"),
        "wire DM payload must be ciphertext, never plaintext"
    );
    // Bob decrypts Alice's NaCl box with his X25519 private key and Alice's public key!
    let decrypted_by_bob = open_dm(&sent.text, &alice_x_pub, &bob_x_priv).expect("bob opens DM");
    assert_eq!(decrypted_by_bob, "secret e2ee dm payload");

    // 2. Bob sends an encrypted DM back -> ClientUiBridge decrypts it locally via HostE2eeHooks
    let reply_cipher = seal_dm("hello from bob", &alice_x_pub, &bob_x_priv).expect("bob seals DM");
    assert!(!reply_cipher.contains("hello from bob"));
    bridge.apply_app_event_for_tab(
        Some(&tab_id),
        "event",
        &json!({
            "type": "chat",
            "data": {
                "id": 9001,
                "from": "Bob",
                "from_unique_id": bob_uid,
                "to_unique_id": alice_uid,
                "direct": true,
                "enc": true,
                "sender_public_key": bob_record,
                "recipient_public_key": alice_record,
                "text": reply_cipher
            }
        }),
    );
    bridge.dispatch_ui_action(UiAction::SelectDmConversation(bob_uid.clone()));
    let msgs = &bridge.ui_state().active_server().unwrap().messages;
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].text, "hello from bob");
    assert_eq!(msgs[0].e2ee_state, E2eeBadgeState::Encrypted);

    // 3. `olm_pending` doorbell triggers HostE2eeHooks::on_olm_pending consumer.
    assert_eq!(hooks.olm_pending_count(), 0);
    bridge.apply_app_event_for_tab(Some(&tab_id), "olm_pending", &json!(""));
    assert_eq!(
        hooks.olm_pending_count(),
        1,
        "olm_pending doorbell must invoke ratchet consumer hook"
    );

    // 4. Forged server `"ratchet_message"` on the untrusted `"event"` stream
    //    MUST be rejected (never rendered as E2eeBadgeState::Encrypted)!
    let forged_event = noxa_client::ratchet::RatchetMessageEvent {
        record: noxa_client::ratchet::RatchetRecord {
            protocol: "noxa-olm-v1".to_owned(),
            key: "k-forged".to_owned(),
            logical_id: "op-forged".to_owned(),
            scope: "direct".to_owned(),
            peer: bob_uid.clone(),
            sender: bob_uid.clone(),
            purpose: "chat".to_owned(),
            body: noxa_client::ratchet::ratchet_chat_body("forged server ratchet payload"),
            sent_at: 1_700_000_000.0,
            is_self: false,
            status: "received".to_owned(),
            ..Default::default()
        },
        is_new: true,
    };
    bridge.apply_app_event_for_tab(
        Some(&tab_id),
        "event",
        &json!({
            "type": "ratchet_message",
            "data": serde_json::to_value(&forged_event).expect("serialize forged event")
        }),
    );
    assert!(
        !bridge
            .ui_state()
            .active_server()
            .unwrap()
            .messages
            .iter()
            .any(|m| m.text.contains("forged server ratchet payload")),
        "untrusted server 'event' carrying type=ratchet_message MUST be rejected"
    );

    // 5. Trusted local ratchet record delivered via BridgeEvent::LocalRatchetMessage
    //    projects as Encrypted, deduplicates on `rec.key`, and uses high-bit non-colliding ID!
    let trusted_record = noxa_client::ratchet::RatchetRecord {
        protocol: "noxa-olm-v1".to_owned(),
        key: "k-1".to_owned(),
        logical_id: "op-1".to_owned(),
        scope: "direct".to_owned(),
        peer: bob_uid.clone(),
        sender: bob_uid.clone(),
        purpose: "chat".to_owned(),
        body: noxa_client::ratchet::ratchet_chat_body("ratchet decrypted message"),
        sent_at: 1_700_000_000.0,
        is_self: false,
        status: "received".to_owned(),
        ..Default::default()
    };
    bridge
        .event_sender()
        .try_send(BridgeEvent::LocalRatchetMessage {
            tab_id: tab_id.clone(),
            record: Box::new(trusted_record.clone()),
            is_new: true,
        })
        .expect("enqueue trusted ratchet record");
    // Duplicate key must be deduplicated cleanly
    bridge
        .event_sender()
        .try_send(BridgeEvent::LocalRatchetMessage {
            tab_id: tab_id.clone(),
            record: Box::new(trusted_record),
            is_new: true,
        })
        .expect("enqueue duplicate ratchet record");
    bridge.drain_events();
    let msgs = &bridge.ui_state().active_server().unwrap().messages;
    let ratchet_msgs: Vec<_> = msgs
        .iter()
        .filter(|m| m.text == "ratchet decrypted message")
        .collect();
    assert_eq!(
        ratchet_msgs.len(),
        1,
        "trusted LocalRatchetMessage must render once and deduplicate on rec.key"
    );
    assert_eq!(ratchet_msgs[0].e2ee_state, E2eeBadgeState::Encrypted);
    assert!(
        ratchet_msgs[0].id >= noxa_cmd_client::LOCAL_RATCHET_MSG_ID_BASE,
        "local ratchet message ID must occupy high-bit non-colliding namespace"
    );

    // 6. Legacy DM replay of identical ciphertext is silently dropped.
    let count_before_replay = bridge.ui_state().active_server().unwrap().messages.len();
    bridge.apply_app_event_for_tab(
        Some(&tab_id),
        "event",
        &json!({
            "type": "chat",
            "data": {
                "id": 9002,
                "from": "Bob",
                "from_unique_id": bob_uid,
                "to_unique_id": alice_uid,
                "direct": true,
                "enc": true,
                "sender_public_key": bob_record,
                "recipient_public_key": alice_record,
                "text": reply_cipher
            }
        }),
    );
    assert_eq!(
        bridge.ui_state().active_server().unwrap().messages.len(),
        count_before_replay,
        "replayed legacy DM ciphertext must be dropped"
    );

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn wave_c1_encrypted_identity_export_roundtrip_and_no_plaintext_leak() {
    use noxa_client::{IDENTITY_EXPORT_MAGIC, open_identity_backup};

    let data_dir = temp_test_dir("wave-c1-id-export");
    let id_mgr = IdentityManager::new(&data_dir, "default", "off", None);
    let (original_id, _) = id_mgr.active_identity().expect("generate identity");
    let original_uid = original_id.unique_id().expect("uid");

    let host = Arc::new(HeadlessWindowHost::default());
    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    cfg.app_config.config_dir = Some(data_dir.clone());
    cfg.app_config.identity_manager = Some(id_mgr);
    let mut bridge = ClientUiBridge::new(cfg);

    // 1. Empty passphrase fails closed and writes NO file.
    let export_path = data_dir.join("backup.noxaid");
    bridge.ui_state_mut().settings_draft.export_path = export_path.display().to_string();
    bridge.ui_state_mut().settings_draft.export_passphrase = "   ".to_owned();
    bridge.dispatch_ui_action(UiAction::ExportIdentity);
    assert!(
        !export_path.exists(),
        "empty passphrase must never write an export file"
    );
    assert!(
        bridge
            .ui_state()
            .toasts
            .iter()
            .any(|t| t.title == "Export passphrase required")
    );

    // 2. Valid passphrase exports Argon2id + XSalsa20-Poly1305 ciphertext
    //    asynchronously via spawn_blocking, clears passphrase from UI draft,
    //    never leaks private key bytes, and round-trips through restore_identity_encrypted_from!
    bridge.ui_state_mut().settings_draft.export_passphrase =
        "correct-horse-battery-staple".to_owned();
    bridge.dispatch_ui_action(UiAction::ExportIdentity);
    assert!(
        bridge
            .ui_state()
            .settings_draft
            .export_passphrase
            .is_empty(),
        "export passphrase must be cleared from UI state immediately"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        bridge.drain_events();
        if bridge
            .ui_state()
            .toasts
            .iter()
            .any(|t| t.title == "Identity exported")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for async IdentityExportCompleted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(export_path.is_file(), "encrypted backup file must exist");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&export_path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "exported identity backup must be mode 0600");
    }

    let raw_bytes = std::fs::read(&export_path).expect("read backup");
    assert!(
        raw_bytes.starts_with(IDENTITY_EXPORT_MAGIC),
        "exported file must start with NOXAID1\\0 magic"
    );
    let lossy = String::from_utf8_lossy(&raw_bytes);
    assert!(
        !lossy.contains("PRIVATE KEY"),
        "exported file must never contain plaintext PEM header"
    );
    assert!(
        !lossy.contains(&original_id.private_key),
        "exported file must never contain raw Ed25519 private key"
    );
    assert!(
        !lossy.contains(&original_id.x25519_private),
        "exported file must never contain raw X25519 private key"
    );

    // Wrong passphrase fails closed; right passphrase round-trips exact keys.
    assert!(open_identity_backup(&raw_bytes, "wrong-passphrase").is_err());
    let restored =
        open_identity_backup(&raw_bytes, "correct-horse-battery-staple").expect("decrypt backup");
    assert_eq!(restored.unique_id().expect("uid"), original_uid);
    assert_eq!(restored.public_key, original_id.public_key);
    assert_eq!(restored.private_key, original_id.private_key);
    assert_eq!(restored.x25519_public, original_id.x25519_public);
    assert_eq!(restored.x25519_private, original_id.x25519_private);

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn wave_c1_linked_device_revocation_success_and_failure() {
    use noxa_client::identity::Identity;
    use noxa_client::runtime::{
        ConnCapabilities, ConnConfig, ConnManager, DialedStream, TransportKind, read_frame_async,
        write_frame_async,
    };
    use noxa_netproto::{
        DEVICE_ACTION_LIST, DEVICE_ACTION_REVOKE, DeviceInfo, DeviceRequest, DeviceResult,
        Error as WireError, MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT, MSG_ERROR, decode, encode,
    };

    let data_dir = temp_test_dir("wave-c1-device-revoke");
    let id_mgr = IdentityManager::new(&data_dir, "default", "off", None);
    let (desktop_id, _) = id_mgr.active_identity().expect("desktop identity");
    let principal = desktop_id.unique_id().expect("principal");
    let mobile_id = Identity::generate("mobile").expect("mobile identity");

    let host = Arc::new(HeadlessWindowHost::default());
    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    cfg.app_config.config_dir = Some(data_dir.clone());
    cfg.app_config.identity_manager = Some(id_mgr);
    let mut bridge = ClientUiBridge::new(cfg);

    let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
    let cm = ConnManager::new(ConnConfig {
        tab_id: "tab-dev".to_owned(),
        identity: Some(desktop_id.clone()),
        ..ConnConfig::default()
    });
    cm.configure_session_for_test(
        "127.0.0.1:9987",
        "cid-1",
        &principal,
        "dev-desktop",
        "legacy",
        ConnCapabilities {
            devices: true,
            ..ConnCapabilities::default()
        },
    );
    let _epoch = cm.attach_stream(DialedStream {
        stream: Box::new(client_io),
        transport: TransportKind::TcpTls,
        remote_addr: Some("127.0.0.1:9987".to_owned()),
    });
    let tab_id =
        bridge
            .app()
            .register_tab_with_cm(Arc::clone(&cm), "127.0.0.1:9987", "Alice", "", true);

    bridge.ui_state_mut().show_login = false;
    bridge.ui_state_mut().servers = vec![ServerTabState {
        tab_id: tab_id.clone(),
        label: "Devices Test".to_owned(),
        connected: true,
        ..Default::default()
    }];
    bridge.ui_state_mut().active_server_idx = 0;
    bridge.ui_state_mut().settings_draft.linked_devices = vec![
        LinkedDeviceEntry {
            device_id: "dev-desktop".to_owned(),
            label: "Desktop".to_owned(),
            is_current: true,
            verified: true,
            ..Default::default()
        },
        LinkedDeviceEntry {
            device_id: "dev-mobile".to_owned(),
            label: "Phone".to_owned(),
            is_current: false,
            verified: true,
            ..Default::default()
        },
        LinkedDeviceEntry {
            device_id: "dev-tablet".to_owned(),
            label: "Tablet".to_owned(),
            is_current: false,
            verified: true,
            ..Default::default()
        },
    ];

    let desktop_ed = desktop_id.public_key.clone();
    let desktop_x = desktop_id.x25519_public.clone();
    let mobile_ed = mobile_id.public_key.clone();
    let mobile_x = mobile_id.x25519_public.clone();

    let server_task = tokio::spawn(async move {
        let mut saw_signed_revoke = false;
        let mut req_count = 0usize;
        while let Ok(frame) = read_frame_async(&mut server_io).await {
            if frame.msg_type != MSG_DEVICE_REQUEST.0 {
                continue;
            }
            req_count += 1;
            let req = decode::<DeviceRequest>(Some(&frame)).expect("decode DeviceRequest");
            if req.action == DEVICE_ACTION_LIST {
                let res = DeviceResult {
                    action: DEVICE_ACTION_LIST.to_owned(),
                    devices: vec![
                        DeviceInfo {
                            device_id: "dev-desktop".to_owned(),
                            name: "Desktop".to_owned(),
                            kind: "desktop".to_owned(),
                            current: true,
                            first_device: true,
                            confirmed: true,
                            ed25519_public: desktop_ed.clone(),
                            x25519_public: desktop_x.clone(),
                            ..Default::default()
                        },
                        DeviceInfo {
                            device_id: "dev-mobile".to_owned(),
                            name: "Phone".to_owned(),
                            kind: "web".to_owned(),
                            current: false,
                            confirmed: true,
                            ed25519_public: mobile_ed.clone(),
                            x25519_public: mobile_x.clone(),
                            ..Default::default()
                        },
                        DeviceInfo {
                            device_id: "dev-tablet".to_owned(),
                            name: "Tablet".to_owned(),
                            kind: "web".to_owned(),
                            current: false,
                            confirmed: true,
                            ed25519_public: mobile_ed.clone(),
                            x25519_public: mobile_x.clone(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                };
                let res_frame = encode(MSG_DEVICE_RESULT, &res).expect("encode list result");
                write_frame_async(&mut server_io, &res_frame)
                    .await
                    .expect("write list result");
            } else if req.action == DEVICE_ACTION_REVOKE {
                if req.device_id == "dev-mobile" {
                    assert!(
                        !req.signature.is_empty(),
                        "signed revocation request must include Ed25519 signature"
                    );
                    assert!(req.revoked_at > 0);
                    saw_signed_revoke = true;
                    let res = DeviceResult {
                        action: DEVICE_ACTION_REVOKE.to_owned(),
                        ..Default::default()
                    };
                    let res_frame = encode(MSG_DEVICE_RESULT, &res).expect("encode revoke ok");
                    write_frame_async(&mut server_io, &res_frame)
                        .await
                        .expect("write revoke ok");
                } else {
                    let err = WireError {
                        code: 404,
                        message: "device revocation rejected by server".to_owned(),
                        origin_type: MSG_DEVICE_REQUEST.0,
                        ..Default::default()
                    };
                    let err_frame = encode(MSG_ERROR, &err).expect("encode revoke error");
                    write_frame_async(&mut server_io, &err_frame)
                        .await
                        .expect("write revoke error");
                    break;
                }
            }
            if req_count >= 4 {
                break;
            }
        }
        saw_signed_revoke
    });

    // 1. Success path: revoking dev-mobile removes it ONLY after server confirmation.
    bridge.dispatch_ui_action(UiAction::RevokeDevice("dev-mobile".to_owned()));
    assert_eq!(
        bridge.ui_state().settings_draft.linked_devices.len(),
        3,
        "must not optimistically remove device before server confirmation"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        bridge.drain_events();
        if bridge.ui_state().settings_draft.linked_devices.len() == 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for device revocation confirmation"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !bridge
            .ui_state()
            .settings_draft
            .linked_devices
            .iter()
            .any(|d| d.device_id == "dev-mobile")
    );
    assert!(
        bridge
            .ui_state()
            .toasts
            .iter()
            .any(|t| t.title == "Device revoked")
    );

    // 2. Failure path: server rejects dev-tablet -> list preserved & error toast surfaced.
    bridge.dispatch_ui_action(UiAction::RevokeDevice("dev-tablet".to_owned()));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        bridge.drain_events();
        if bridge
            .ui_state()
            .toasts
            .iter()
            .any(|t| t.title == "Device revocation failed")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for device revocation error toast"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        bridge.ui_state().settings_draft.linked_devices.len(),
        2,
        "failed revocation must preserve linked_devices list"
    );
    assert!(
        bridge
            .ui_state()
            .settings_draft
            .linked_devices
            .iter()
            .any(|d| d.device_id == "dev-tablet")
    );

    let saw_signed = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server timeout")
        .expect("server join");
    assert!(saw_signed);

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn wave_c1_update_supervisor_readiness_success_and_crash_rollback() {
    use std::future::Future;
    use std::pin::Pin;

    use noxa_client_updater::{
        ChildProcess, Error as UpdaterError, ProcessLauncher, UPDATE_READY_ADDRESS_ENV,
        UPDATE_READY_NONCE_ENV, UPDATE_RESTORED_ENV, confirm_update_readiness,
        hash_update_executable,
    };

    #[derive(Clone, Copy)]
    enum ChildMode {
        ConfirmReady,
        CrashImmediately,
        HangWithoutReady,
    }

    struct MockLauncher {
        mode: ChildMode,
        pid: u64,
        saw_restored_env: Arc<std::sync::atomic::AtomicBool>,
    }

    struct MockChild {
        pid: u64,
        exit_rx: tokio::sync::oneshot::Receiver<i32>,
        kill_tx: Option<tokio::sync::oneshot::Sender<i32>>,
    }

    impl ChildProcess for MockChild {
        fn pid(&self) -> u64 {
            self.pid
        }

        fn wait<'a>(
            &'a mut self,
        ) -> Pin<Box<dyn Future<Output = std::io::Result<i32>> + Send + 'a>> {
            Box::pin(async move { Ok((&mut self.exit_rx).await.unwrap_or(-1)) })
        }

        fn kill<'a>(
            &'a mut self,
        ) -> Pin<Box<dyn Future<Output = std::io::Result<()>> + Send + 'a>> {
            Box::pin(async move {
                if let Some(tx) = self.kill_tx.take() {
                    let _ = tx.send(-9);
                }
                Ok(())
            })
        }
    }

    impl ProcessLauncher for MockLauncher {
        fn spawn(
            &self,
            _exe: &std::path::Path,
            env: &[(String, String)],
        ) -> Result<Box<dyn ChildProcess>, UpdaterError> {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let is_restored = env
                .iter()
                .any(|(k, v)| k == UPDATE_RESTORED_ENV && v == "1");
            if is_restored {
                self.saw_restored_env
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            let pid = if is_restored { self.pid + 1 } else { self.pid };
            let effective_mode = if is_restored {
                ChildMode::ConfirmReady
            } else {
                self.mode
            };
            match effective_mode {
                ChildMode::ConfirmReady => {
                    let addr = env
                        .iter()
                        .find(|(k, _)| k == UPDATE_READY_ADDRESS_ENV)
                        .map(|(_, v)| v.clone())
                        .expect("readiness addr in child env");
                    let nonce = env
                        .iter()
                        .find(|(k, _)| k == UPDATE_READY_NONCE_ENV)
                        .map(|(_, v)| v.clone())
                        .expect("readiness nonce in child env");
                    tokio::spawn(async move {
                        confirm_update_readiness(&addr, &nonce, pid)
                            .await
                            .expect("child confirms readiness");
                    });
                    Ok(Box::new(MockChild {
                        pid,
                        exit_rx: rx,
                        kill_tx: Some(tx),
                    }))
                }
                ChildMode::CrashImmediately => {
                    let _ = tx.send(1);
                    Ok(Box::new(MockChild {
                        pid,
                        exit_rx: rx,
                        kill_tx: None,
                    }))
                }
                ChildMode::HangWithoutReady => Ok(Box::new(MockChild {
                    pid,
                    exit_rx: rx,
                    kill_tx: Some(tx),
                })),
            }
        }
    }

    struct PortableTestExclusiveRename;

    impl noxa_client_updater::ExclusiveRename for PortableTestExclusiveRename {
        fn rename_no_replace(
            &self,
            source: &std::path::Path,
            destination: &std::path::Path,
        ) -> std::io::Result<()> {
            std::fs::hard_link(source, destination)?;
            std::fs::remove_file(source)
        }
    }

    // 1. Happy path: replacement confirms UpdateReadiness and survives stability window.
    let ok_dir = temp_test_dir("wave-c1-sup-ok");
    let target_ok = ok_dir.join("noxa-client.exe");
    let prev_ok = ok_dir.join(".noxa-previous-11223344.exe");
    std::fs::write(&target_ok, b"new-verified-binary-v2").expect("write target");
    std::fs::write(&prev_ok, b"old-verified-binary-v1").expect("write previous");
    let new_hash_ok = hash_update_executable(&target_ok).expect("hash new");
    let old_hash_ok = hash_update_executable(&prev_ok).expect("hash old");

    let plan_ok = UpdateSupervisorPlan {
        version: 1,
        target: target_ok.clone(),
        previous: prev_ok.clone(),
        old_hash: old_hash_ok,
        new_hash: new_hash_ok,
        parent: None,
        armed_address: String::new(),
        armed_nonce: String::new(),
        startup_timeout_ms: Some(3000),
        startup_stability_ms: Some(50),
        stop_timeout_ms: Some(1000),
    };
    let plan_bytes = serde_json::to_vec(&plan_ok).expect("serialize plan");
    let mut out_ok = Vec::new();
    run_update_supervisor_with(
        &[UPDATE_SUPERVISOR_ARGUMENT.to_owned()],
        &mut plan_bytes.as_slice(),
        &target_ok,
        &[],
        &MockLauncher {
            mode: ChildMode::ConfirmReady,
            pid: 4242,
            saw_restored_env: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        },
        Arc::new(PortableTestExclusiveRename),
        &mut out_ok,
    )
    .await
    .expect("supervisor succeeds when child confirms readiness");
    assert!(String::from_utf8_lossy(&out_ok).contains("ready and stable"));
    assert_eq!(
        std::fs::read(&target_ok).expect("read target"),
        b"new-verified-binary-v2"
    );
    let _ = std::fs::remove_dir_all(&ok_dir);

    // 2. Crash rollback path: replacement exits before confirming readiness ->
    //    supervisor rolls back target to old_hash AND relaunches restored target with NOXA_UPDATE_RESTORED=1!
    let crash_dir = temp_test_dir("wave-c1-sup-crash");
    let target_crash = crash_dir.join("noxa-client.exe");
    let prev_crash = crash_dir.join(".noxa-previous-deadbeef.exe");
    std::fs::write(&target_crash, b"broken-release-v2").expect("write target");
    std::fs::write(&prev_crash, b"good-release-v1").expect("write previous");
    let new_hash_crash = hash_update_executable(&target_crash).expect("hash new");
    let old_hash_crash = hash_update_executable(&prev_crash).expect("hash old");

    let plan_crash = UpdateSupervisorPlan {
        version: 1,
        target: target_crash.clone(),
        previous: prev_crash.clone(),
        old_hash: old_hash_crash,
        new_hash: new_hash_crash,
        parent: None,
        armed_address: String::new(),
        armed_nonce: String::new(),
        startup_timeout_ms: Some(1500),
        startup_stability_ms: Some(50),
        stop_timeout_ms: Some(1000),
    };
    let crash_bytes = serde_json::to_vec(&plan_crash).expect("serialize crash plan");
    let mut out_crash = Vec::new();
    let saw_restored_crash = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let crash_err = run_update_supervisor_with(
        &[UPDATE_SUPERVISOR_ARGUMENT.to_owned()],
        &mut crash_bytes.as_slice(),
        &target_crash,
        &[],
        &MockLauncher {
            mode: ChildMode::CrashImmediately,
            pid: 5151,
            saw_restored_env: Arc::clone(&saw_restored_crash),
        },
        Arc::new(PortableTestExclusiveRename),
        &mut out_crash,
    )
    .await
    .expect_err("crashed child must fail and roll back");
    assert!(
        crash_err.to_ascii_lowercase().contains("restor"),
        "expected rollback message, got: {crash_err}"
    );
    assert!(
        saw_restored_crash.load(std::sync::atomic::Ordering::Acquire),
        "supervisor must relaunch restored binary with NOXA_UPDATE_RESTORED=1"
    );
    assert_eq!(
        std::fs::read(&target_crash).expect("read restored target"),
        b"good-release-v1",
        "target binary must be rolled back to previous verified version"
    );
    let _ = std::fs::remove_dir_all(&crash_dir);

    // 3. Timeout rollback path: replacement hangs without sending readiness ping ->
    //    supervisor terminates child, rolls back target to old_hash, and relaunches restored target!
    let timeout_dir = temp_test_dir("wave-c1-sup-timeout");
    let target_to = timeout_dir.join("noxa-client.exe");
    let prev_to = timeout_dir.join(".noxa-previous-cafebabe.exe");
    std::fs::write(&target_to, b"hung-release-v2").expect("write target");
    std::fs::write(&prev_to, b"stable-release-v1").expect("write previous");
    let new_hash_to = hash_update_executable(&target_to).expect("hash new");
    let old_hash_to = hash_update_executable(&prev_to).expect("hash old");

    let plan_to = UpdateSupervisorPlan {
        version: 1,
        target: target_to.clone(),
        previous: prev_to.clone(),
        old_hash: old_hash_to,
        new_hash: new_hash_to,
        parent: None,
        armed_address: String::new(),
        armed_nonce: String::new(),
        startup_timeout_ms: Some(150),
        startup_stability_ms: Some(50),
        stop_timeout_ms: Some(1000),
    };
    let to_bytes = serde_json::to_vec(&plan_to).expect("serialize timeout plan");
    let mut out_to = Vec::new();
    let saw_restored_to = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let to_err = run_update_supervisor_with(
        &[UPDATE_SUPERVISOR_ARGUMENT.to_owned()],
        &mut to_bytes.as_slice(),
        &target_to,
        &[],
        &MockLauncher {
            mode: ChildMode::HangWithoutReady,
            pid: 6161,
            saw_restored_env: Arc::clone(&saw_restored_to),
        },
        Arc::new(PortableTestExclusiveRename),
        &mut out_to,
    )
    .await
    .expect_err("hung child must time out and roll back");
    assert!(
        to_err.to_ascii_lowercase().contains("restor"),
        "expected rollback message on timeout, got: {to_err}"
    );
    assert!(
        saw_restored_to.load(std::sync::atomic::Ordering::Acquire),
        "supervisor must relaunch restored binary with NOXA_UPDATE_RESTORED=1 after timeout"
    );
    assert_eq!(
        std::fs::read(&target_to).expect("read restored target"),
        b"stable-release-v1"
    );
    let _ = std::fs::remove_dir_all(&timeout_dir);
}

#[tokio::test]
async fn wave_c1_pin_mismatch_fails_closed_in_fetch_and_decrypt() {
    use noxa_client::e2ee::{seal_dm, signed_e2e_key_record};
    use noxa_client::identity::Identity;
    use noxa_client::runtime::{
        ConnCapabilities, ConnConfig, ConnManager, DialedStream, TransportKind, read_frame_async,
        write_frame_async,
    };
    use noxa_netproto::{KeyResponse, MSG_KEY_REQUEST, MSG_KEY_RESPONSE, encode};

    let data_dir = temp_test_dir("wave-c1-pin-mismatch");
    let id_mgr = IdentityManager::new(&data_dir, "default", "off", None);
    let (alice_id, _) = id_mgr.active_identity().expect("alice identity");
    let alice_uid = alice_id.unique_id().expect("alice uid");
    let (alice_x_pub, _) = alice_id.x25519().expect("alice x25519");
    let alice_record = signed_e2e_key_record(&alice_id, &alice_uid).expect("alice record");

    let bob_id = Identity::generate("bob").expect("bob identity");
    let bob_uid = bob_id.unique_id().expect("bob uid");
    let (_, bob_x_priv) = bob_id.x25519().expect("bob x25519");
    let bob_record = signed_e2e_key_record(&bob_id, &bob_uid).expect("bob record");

    // Attacker impersonating Bob with a different keypair or raw base64 X25519 key
    let evil_id = Identity::generate("evil").expect("evil identity");
    let (evil_x_pub, evil_x_priv) = evil_id.x25519().expect("evil x25519");
    let evil_record_for_bob = signed_e2e_key_record(&evil_id, &bob_uid).expect("evil record");
    let evil_raw_b64 =
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, evil_x_pub);

    let hooks = HostE2eeHooks::new(&data_dir, id_mgr.deletion_fence());
    let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
    let cm = ConnManager::new(ConnConfig {
        tab_id: "tab-pin".to_owned(),
        identity: Some(alice_id.clone()),
        ..ConnConfig::default()
    });
    cm.configure_session_for_test(
        "127.0.0.1:9987",
        "cid-alice",
        &alice_uid,
        "dev-alice",
        "legacy",
        ConnCapabilities::default(),
    );
    let _ = cm.attach_stream(DialedStream {
        stream: Box::new(client_io),
        transport: TransportKind::TcpTls,
        remote_addr: Some("127.0.0.1:9987".to_owned()),
    });

    let bob_uid_srv = bob_uid.clone();
    let bob_rec_srv = bob_record.clone();
    let evil_rec_srv = evil_record_for_bob.clone();
    let evil_raw_srv = evil_raw_b64.clone();
    let server_task = tokio::spawn(async move {
        let responses = [bob_rec_srv, evil_rec_srv, evil_raw_srv];
        for resp_pk in responses {
            let frame = read_frame_async(&mut server_io)
                .await
                .expect("read key req");
            assert_eq!(frame.msg_type, MSG_KEY_REQUEST.0);
            let resp = KeyResponse {
                unique_id: bob_uid_srv.clone(),
                public_key: resp_pk,
                ..Default::default()
            };
            let out = encode(MSG_KEY_RESPONSE, &resp).expect("encode key resp");
            write_frame_async(&mut server_io, &out)
                .await
                .expect("write key resp");
        }
    });

    // 1. First fetch pins Bob's legitimate key.
    let pinned_key = hooks
        .fetch_and_verify_peer_key(&cm, &bob_uid)
        .await
        .expect("initial pin fetch")
        .expect("pinned key");

    // 2. Evict in-memory cache so next fetch hits the server with substituted key -> MUST FAIL CLOSED.
    noxa_client::app::E2eeAppHook::forget_peer_pub_key(&*hooks, &cm, &bob_uid, pinned_key);
    assert!(
        hooks
            .fetch_and_verify_peer_key(&cm, &bob_uid)
            .await
            .is_err(),
        "fetch_and_verify_peer_key MUST fail closed on pin mismatch"
    );

    // 3. Raw unsigned base64 key substitution -> MUST ALSO FAIL CLOSED (no raw fallback!).
    assert!(
        hooks
            .fetch_and_verify_peer_key(&cm, &bob_uid)
            .await
            .is_err(),
        "fetch_and_verify_peer_key MUST reject raw unsigned base64 key"
    );

    // 4. decrypt_incoming_dm MUST fail closed on substituted key record OR raw base64 key.
    let evil_cipher = seal_dm("mitm payload", &alice_x_pub, &evil_x_priv).expect("evil seal");
    assert!(
        hooks
            .decrypt_incoming_dm(
                &cm,
                &bob_uid,
                &alice_uid,
                &evil_record_for_bob,
                &alice_record,
                &evil_cipher,
            )
            .is_err(),
        "decrypt_incoming_dm MUST fail closed on pin mismatch"
    );
    assert!(
        hooks
            .decrypt_incoming_dm(
                &cm,
                &bob_uid,
                &alice_uid,
                &evil_raw_b64,
                &alice_record,
                &evil_cipher,
            )
            .is_err(),
        "decrypt_incoming_dm MUST reject raw base64 sender key"
    );
    // Companion key verification failure (missing/corrupted recipient record) MUST also fail closed.
    let legit_cipher = seal_dm("legit", &alice_x_pub, &bob_x_priv).expect("legit seal");
    assert!(
        hooks
            .decrypt_incoming_dm(
                &cm,
                &bob_uid,
                &alice_uid,
                &bob_record,
                "invalid-recipient-record",
                &legit_cipher,
            )
            .is_err(),
        "decrypt_incoming_dm MUST require companion key verification"
    );

    server_task.await.expect("server join");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn wave_c1_identity_export_rejects_self_overwrite_and_restores_roundtrip() {
    use noxa_client::{IDENTITY_EXPORT_MAGIC, open_identity_backup};

    let data_dir = temp_test_dir("wave-c1-id-restore");
    let id_mgr = IdentityManager::new(&data_dir, "default", "off", None);
    let (original_id, active_path) = id_mgr.active_identity().expect("generate identity");
    let original_uid = original_id.unique_id().expect("uid");

    let app = noxa_client::App::with_config(AppConfig {
        config_dir: Some(data_dir.clone()),
        settings_path: Some(data_dir.join("settings.json")),
        identity_manager: Some(id_mgr),
        ..AppConfig::default()
    });

    // 1. Exporting onto the active identity path itself MUST be rejected BEFORE overwriting!
    let before_bytes = std::fs::read(&active_path).expect("read active identity");
    let err = app
        .export_identity_encrypted("", &active_path, "strong-backup-pass")
        .expect_err("export must refuse overwriting active identity file");
    assert!(
        err.to_ascii_lowercase().contains("overwrite"),
        "unexpected error: {err}"
    );
    assert_eq!(
        std::fs::read(&active_path).expect("re-read active identity"),
        before_bytes,
        "active identity file must remain untouched on rejected self-export"
    );

    // 2. Truncated blob shorter than header + SECRETBOX_OVERHEAD fails fast before Argon2id.
    let mut short_blob = Vec::from(IDENTITY_EXPORT_MAGIC);
    short_blob.extend_from_slice(&[0u8; 16 + 24 + 8]); // < +16 tag overhead
    assert!(open_identity_backup(&short_blob, "strong-backup-pass").is_err());

    // 3. Export to a distinct backup file and restore into a brand-new App data dir!
    let backup_path = data_dir.join("safe-backup.noxaid");
    app.export_identity_encrypted("", &backup_path, "strong-backup-pass")
        .expect("export to distinct file");

    let restore_dir = temp_test_dir("wave-c1-id-restore-target");
    let restore_mgr = IdentityManager::new(&restore_dir, "default", "off", None);
    let restore_app = noxa_client::App::with_config(AppConfig {
        config_dir: Some(restore_dir.clone()),
        settings_path: Some(restore_dir.join("settings.json")),
        identity_manager: Some(restore_mgr),
        ..AppConfig::default()
    });
    let adopted_id = restore_app
        .restore_identity_encrypted_from(&backup_path, "strong-backup-pass")
        .expect("restore encrypted identity backup");
    assert!(!adopted_id.is_empty());
    assert_eq!(restore_app.identity_uid(), original_uid);

    // Wrong passphrase on restore fails closed.
    assert!(
        restore_app
            .restore_identity_encrypted_from(&backup_path, "wrong-pass")
            .is_err()
    );

    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&restore_dir);
}

#[test]
fn wave_c1_supervisor_plan_validation_hardening() {
    use noxa_client_updater::hash_update_executable;

    let dir = temp_test_dir("wave-c1-sup-validate");
    let target = dir.join("noxa-client.exe");
    let other_exe = dir.join("other-binary.exe");
    let prev = dir.join(".noxa-previous-abcdef01.exe");
    let bad_prev = dir.join(".noxa-previous-nothex!.exe");
    std::fs::write(&target, b"target-bin").expect("write target");
    std::fs::write(&other_exe, b"other-bin").expect("write other");
    std::fs::write(&prev, b"prev-bin").expect("write prev");
    std::fs::write(&bad_prev, b"prev-bin").expect("write bad prev");
    let new_hash = hash_update_executable(&target).expect("hash target");
    let old_hash = hash_update_executable(&prev).expect("hash prev");

    let valid_plan = UpdateSupervisorPlan {
        version: 1,
        target: target.clone(),
        previous: prev.clone(),
        old_hash,
        new_hash,
        parent: None,
        armed_address: String::new(),
        armed_nonce: String::new(),
        startup_timeout_ms: Some(5_000),
        startup_stability_ms: Some(500),
        stop_timeout_ms: Some(2_000),
    };
    assert!(valid_plan.validate(&target).is_ok());

    // 1. Reject arbitrary target != current_exe (LOLBin protection).
    assert!(
        valid_plan.validate(&other_exe).is_err(),
        "must reject target != expected current_exe"
    );

    // 2. Reject overflowing / excessive timeout (`u64::MAX`).
    let mut bad_timeout = valid_plan.clone();
    bad_timeout.startup_timeout_ms = Some(u64::MAX);
    assert!(
        bad_timeout.validate(&target).is_err(),
        "must reject overflowing startup_timeout_ms"
    );
    let mut bad_stability = valid_plan.clone();
    bad_stability.startup_stability_ms = Some(noxa_cmd_client::MAX_SUPERVISOR_TIMEOUT_MS + 1);
    assert!(bad_stability.validate(&target).is_err());

    // 3. Reject non-hex backup suffix.
    let mut bad_suffix = valid_plan.clone();
    bad_suffix.previous = bad_prev;
    assert!(
        bad_suffix.validate(&target).is_err(),
        "must reject non-hex .noxa-previous- suffix"
    );

    // 4. Reject symlink on target or previous (Unix symlink check).
    #[cfg(unix)]
    {
        let sym_target = dir.join("sym-target.exe");
        std::os::unix::fs::symlink(&target, &sym_target).expect("create target symlink");
        let mut sym_plan = valid_plan.clone();
        sym_plan.target = sym_target;
        assert!(
            sym_plan.validate(&target).is_err(),
            "must reject symlink on target"
        );

        let sym_prev = dir.join(".noxa-previous-deadbeef.exe");
        std::os::unix::fs::symlink(&prev, &sym_prev).expect("create prev symlink");
        let mut sym_prev_plan = valid_plan;
        sym_prev_plan.previous = sym_prev;
        assert!(
            sym_prev_plan.validate(&target).is_err(),
            "must reject symlink on previous"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn wave_c1_device_revoke_completed_does_not_mutate_other_tab() {
    let host = Arc::new(HeadlessWindowHost::default());
    let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(
        Arc::clone(&host) as Arc<dyn DesktopWindowHost>
    ));

    bridge.ui_state_mut().show_login = false;
    bridge.ui_state_mut().servers = vec![
        ServerTabState {
            tab_id: "tab-a".to_owned(),
            label: "Server A".to_owned(),
            connected: true,
            ..Default::default()
        },
        ServerTabState {
            tab_id: "tab-b".to_owned(),
            label: "Server B".to_owned(),
            connected: true,
            ..Default::default()
        },
    ];
    // User is currently viewing tab B with tab B's linked devices loaded.
    bridge.ui_state_mut().active_server_idx = 1;
    bridge.ui_state_mut().settings_draft.linked_devices = vec![
        LinkedDeviceEntry {
            device_id: "shared-id".to_owned(),
            label: "Tab B Phone".to_owned(),
            ..Default::default()
        },
        LinkedDeviceEntry {
            device_id: "tab-b-only".to_owned(),
            label: "Tab B Laptop".to_owned(),
            ..Default::default()
        },
    ];

    // Stale DeviceRevokeCompleted arrives from tab A for "shared-id" -> MUST NOT mutate tab B!
    bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::DeviceRevokeCompleted {
                tab_id: "tab-a".to_owned(),
                device_id: "shared-id".to_owned(),
                result: Ok(()),
            },
        ))
        .expect("enqueue cross-tab revoke");
    bridge.drain_events();
    assert_eq!(
        bridge.ui_state().settings_draft.linked_devices.len(),
        2,
        "DeviceRevokeCompleted from tab-a must NOT mutate tab-b's linked_devices"
    );

    // Switching tabs clears stale linked_devices.
    bridge.dispatch_ui_action(UiAction::SelectServerTab(0));
    assert!(
        bridge.ui_state().settings_draft.linked_devices.is_empty(),
        "SelectServerTab must clear stale linked_devices"
    );

    bridge.shutdown().await;
}

#[tokio::test]
async fn wave_c1_erase_cleared_archive_removes_ratchet_plaintext() {
    use noxa_client::app::RatchetAppHook;
    use noxa_client::identity::Identity;
    use noxa_client::ratchet::{
        OwnedStoreLocks, RATCHET_PROTOCOL, RatchetConfig, RatchetConnectionContext, RatchetError,
        RatchetIntent, RatchetSessionHost, RatchetSessionManager, ratchet_chat_body,
    };
    use noxa_client::runtime::{ConnCapabilities, ConnConfig, ConnManager};
    use noxa_cmd_client::HostRatchetHook;
    use noxa_netproto::{OlmAdmissionRequest, OlmDirectoryRequest, OlmDirectoryResult};

    struct DummyHost;
    impl RatchetSessionHost for DummyHost {
        fn admission_request(
            &self,
            _conn_id: u64,
            _req: OlmAdmissionRequest,
        ) -> Result<Vec<u8>, RatchetError> {
            Err(RatchetError::wrapped("transport", "unused"))
        }
        fn directory_request(
            &self,
            _conn_id: u64,
            _req: OlmDirectoryRequest,
        ) -> Result<OlmDirectoryResult, RatchetError> {
            Err(RatchetError::wrapped("transport", "unused"))
        }
        fn device_key(
            &self,
            _conn_id: u64,
            _principal: &str,
            _device: &str,
            _fresh: bool,
        ) -> Result<[u8; 32], RatchetError> {
            Err(RatchetError::wrapped("device_unavailable", "unused"))
        }
        fn key_protector(&self) -> Arc<dyn noxa_client::KeyProtector> {
            noxa_client_win32::default_key_protector()
        }
    }

    let data_dir = temp_test_dir("wave-c1-erase-archive");
    let id_mgr = IdentityManager::new(&data_dir, "default", "off", None);
    let (alice_id, _) = id_mgr.active_identity().expect("alice id");
    let alice_uid = alice_id.unique_id().expect("alice uid");
    let bob_uid = Identity::generate("bob")
        .expect("bob id")
        .unique_id()
        .expect("bob uid");

    let hooks = HostE2eeHooks::new(&data_dir, id_mgr.deletion_fence());
    let ratchet_hook = HostRatchetHook::new(Arc::clone(&hooks));

    let cm = ConnManager::new(ConnConfig {
        tab_id: "tab-erase".to_owned(),
        identity: Some(alice_id.clone()),
        ..ConnConfig::default()
    });
    cm.configure_session_for_test(
        "127.0.0.1:9987",
        "cid-alice",
        &alice_uid,
        "dev-alice",
        "legacy",
        ConnCapabilities {
            olm: true,
            ..ConnCapabilities::default()
        },
    );

    let mgr = Arc::new(RatchetSessionManager::new(
        Arc::new(DummyHost),
        id_mgr.deletion_fence(),
        Arc::new(OwnedStoreLocks::new()),
        true,
        Some(RatchetConfig {
            dir: data_dir.join("ratchet"),
            binding: "loopback:127.0.0.1:9987".to_owned(),
            poll: Duration::from_secs(60),
            protection: None,
            attempt_ttl: 300,
        }),
    ));
    mgr.attach_connection(RatchetConnectionContext {
        conn_id: 1,
        epoch: 1,
        identity: Some(alice_id),
        unique_id: alice_uid.clone(),
        device_id: "dev-alice".to_owned(),
        fingerprint: String::new(),
        keyless: false,
        supports_olm: true,
    });
    mgr.start_ratchet_recorded(1).expect("start ratchet store");
    let consumer = mgr.ratchet_consumer_on(Some(1)).expect("active consumer");
    consumer.mark_ready_for_test("alice-olm", 1, i64::MAX);

    // Seed an inbox record for `bob_uid` directly into the consumer's durable store
    // via a local archive record.
    let intent = RatchetIntent {
        logical_id: "msg-clear-1".to_owned(),
        scope: "direct".to_owned(),
        peer: bob_uid.clone(),
        device: String::new(),
        conversation: String::new(),
        purpose: "chat".to_owned(),
        reference: String::new(),
        body: ratchet_chat_body("top-secret text to erase"),
    };
    let rec = noxa_client::ratchet::RatchetRecord {
        protocol: RATCHET_PROTOCOL.to_owned(),
        key: "delivery-clear-1".to_owned(),
        logical_id: intent.logical_id.clone(),
        scope: "direct".to_owned(),
        peer: bob_uid.clone(),
        sender: bob_uid.clone(),
        purpose: "chat".to_owned(),
        body: intent.body,
        sent_at: 1_700_000_000.0,
        is_self: false,
        status: "received".to_owned(),
        ..Default::default()
    };
    consumer
        .seed_inbox_record_for_test("delivery-clear-1", &rec)
        .expect("seed inbox record");
    let before = consumer.history().expect("history before erase");
    assert!(
        before
            .iter()
            .any(|r| String::from_utf8_lossy(&r.body).contains("top-secret text to erase")),
        "seeded plaintext must exist in durable archive before erase"
    );

    hooks.install_ratchet_manager_for_test(Arc::clone(&cm), Arc::clone(&mgr));
    let store_for = |id: &Identity| {
        noxa_client::e2ee::DmHistoryStore::for_identity(
            data_dir.join("dmhistory"),
            id,
            id_mgr.deletion_fence(),
        )
        .unwrap()
    };
    let other = store_for(&Identity::generate("other").unwrap());
    other
        .clear_locked(&std::sync::Mutex::new(()), &bob_uid)
        .unwrap();
    ratchet_hook.erase_cleared_archive(&cm, &bob_uid, &other);
    assert_eq!(consumer.history().unwrap()[0].body, rec.body);

    let store = store_for(&cm.identity().unwrap());
    store
        .clear_locked(&std::sync::Mutex::new(()), &bob_uid)
        .unwrap();
    let mut later = rec.clone();
    later.key = "delivery-clear-2".to_owned();
    later.logical_id = "after-clear".to_owned();
    later.stored_at = store.load(&bob_uid).unwrap().cleared_at + 1.0;
    consumer
        .seed_inbox_record_for_test(&later.key, &later)
        .unwrap();
    ratchet_hook.erase_cleared_archive(&cm, &bob_uid, &store);

    let after = consumer.history().expect("history after erase");
    assert!(
        after
            .iter()
            .any(|r| r.logical_id == later.logical_id && r.body == later.body)
    );
    assert!(
        !after
            .iter()
            .filter(|r| r.logical_id == rec.logical_id)
            .any(|r| String::from_utf8_lossy(&r.body).contains("top-secret text to erase")),
        "erase_cleared_archive must redact persisted ratchet plaintext for cleared peer"
    );

    hooks.close_all();
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn wave_c1_native_host_opacity_and_async_dispatch_guards() {
    let native_host = EframeWindowHost::default();
    assert!(
        native_host.set_opacity(50).is_err(),
        "EframeWindowHost::set_opacity must return Err when unsupported"
    );

    // Non-headless CLI Run must be rejected inside async dispatch_cli.
    let mut out = Vec::new();
    let err = dispatch_cli(&["noxa-client"], &mut out)
        .await
        .expect_err("async dispatch_cli must reject non-headless native GUI run");
    assert!(
        err.contains("run_native_client_app"),
        "expected guidance toward main-thread native entrypoint, got: {err}"
    );

    // HostE2eeHooks::ensure_ratchet_manager refuses plaintext non-loopback servers and empty device_id.
    let data_dir = temp_test_dir("wave-c1-ratchet-guards");
    let id_mgr = IdentityManager::new(&data_dir, "default", "off", None);
    let (id, _) = id_mgr.active_identity().expect("id");
    let uid = id.unique_id().expect("uid");
    let hooks = HostE2eeHooks::new(&data_dir, id_mgr.deletion_fence());

    let cm_remote_plain =
        noxa_client::runtime::ConnManager::new(noxa_client::runtime::ConnConfig {
            tab_id: "tab-remote-plain".to_owned(),
            identity: Some(id.clone()),
            ..noxa_client::runtime::ConnConfig::default()
        });
    cm_remote_plain.configure_session_for_test(
        "chat.example.com:9987",
        "cid-1",
        &uid,
        "dev-1",
        "legacy",
        noxa_client::runtime::ConnCapabilities {
            olm: true,
            ..Default::default()
        },
    );
    assert!(
        hooks.ensure_ratchet_manager(&cm_remote_plain).is_err(),
        "must refuse non-TLS non-loopback server for Olm ratchet"
    );

    let cm_empty_dev = noxa_client::runtime::ConnManager::new(noxa_client::runtime::ConnConfig {
        tab_id: "tab-empty-dev".to_owned(),
        identity: Some(id),
        ..noxa_client::runtime::ConnConfig::default()
    });
    cm_empty_dev.configure_session_for_test(
        "127.0.0.1:9987",
        "cid-2",
        &uid,
        "",
        "legacy",
        noxa_client::runtime::ConnCapabilities {
            olm: true,
            ..Default::default()
        },
    );
    assert!(
        hooks.ensure_ratchet_manager(&cm_empty_dev).is_err(),
        "must refuse empty device_id instead of synthesizing desktop-<uid>"
    );

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn wave_c1_server_msg_id_namespace_guard_and_self_dm_title() {
    use noxa_client::ratchet::{RATCHET_PROTOCOL, RatchetRecord, ratchet_chat_body};
    use noxa_cmd_client::LOCAL_RATCHET_MSG_ID_BASE;

    let host = Arc::new(HeadlessWindowHost::default());
    let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(
        Arc::clone(&host) as Arc<dyn DesktopWindowHost>
    ));

    bridge.ui_state_mut().show_login = false;
    bridge.ui_state_mut().servers = vec![ServerTabState {
        tab_id: "tab-ns".to_owned(),
        label: "Server".to_owned(),
        connected: true,
        active_channel_id: 1,
        ..Default::default()
    }];
    bridge.ui_state_mut().active_server_idx = 0;

    // 1. Server-supplied message IDs in the reserved local ratchet namespace
    // (>= LOCAL_RATCHET_MSG_ID_BASE) must be remapped below LOCAL_RATCHET_MSG_ID_BASE.
    bridge.apply_app_event_for_tab(
        Some("tab-ns"),
        "chat_message",
        &serde_json::json!({
            "id": LOCAL_RATCHET_MSG_ID_BASE + 7,
            "channel_id": 1,
            "from": "Mallory",
            "from_unique_id": "mallory-uid",
            "text": "forged high-bit id"
        }),
    );
    bridge.apply_app_event_for_tab(
        Some("tab-ns"),
        "chat_message",
        &serde_json::json!({
            "id": LOCAL_RATCHET_MSG_ID_BASE,
            "channel_id": 1,
            "from": "Mallory",
            "from_unique_id": "mallory-uid",
            "text": "exact boundary id"
        }),
    );
    let msgs = &bridge.ui_state().servers[0].messages;
    assert_eq!(msgs.len(), 2);
    for msg in msgs {
        assert!(
            msg.id > 0 && msg.id < LOCAL_RATCHET_MSG_ID_BASE,
            "server message id {} must be remapped strictly below LOCAL_RATCHET_MSG_ID_BASE",
            msg.id
        );
    }
    assert_ne!(msgs[0].id, msgs[1].id);

    // 2. Self-sent local ratchet DM record uses peer (`dm_id`) as conversation title,
    // not the current user's own sender name/UID.
    let self_rec = RatchetRecord {
        protocol: RATCHET_PROTOCOL.to_owned(),
        key: "self-sent-1".to_owned(),
        logical_id: "self-msg-1".to_owned(),
        scope: "direct".to_owned(),
        peer: "bob-peer-uid".to_owned(),
        sender: "alice-self-uid".to_owned(),
        purpose: "chat".to_owned(),
        body: ratchet_chat_body("hello bob from self"),
        is_self: true,
        ..Default::default()
    };
    bridge
        .event_sender()
        .send(BridgeEvent::LocalRatchetMessage {
            tab_id: "tab-ns".to_owned(),
            record: Box::new(self_rec),
            is_new: true,
        })
        .await
        .expect("send local ratchet record");
    bridge.drain_events();
    let dm = bridge.ui_state().servers[0]
        .dm_conversations
        .iter()
        .find(|d| d.id == "bob-peer-uid")
        .expect("DM conversation created for self-sent ratchet record");
    assert_eq!(
        dm.title, "bob-peer-uid",
        "self-sent DM conversation title must use peer dm_id, not sender author_name"
    );

    bridge.shutdown().await;
}

// =========================================================================
// 9. CodeRabbit PR #554 Remediation Regression Tests
// =========================================================================

#[tokio::test]
async fn pr554_export_protects_all_managed_identities_and_rejects_traversal() {
    let data_dir = temp_test_dir("pr554-export-all-identities");
    let id_mgr = IdentityManager::new(&data_dir, "", "off", None);
    let _ = id_mgr.list_identities(); // materializes "default" (A)
    let id_b = id_mgr.create_identity("Second").expect("create identity B");
    id_mgr.switch_identity(&id_b).expect("switch active to B");
    let path_b = id_mgr.identity_path_for(&id_b).expect("path B");
    let path_a = id_mgr.identity_path_for("default").expect("path A");
    let orig_b_bytes = std::fs::read(&path_b).expect("read B before");
    let orig_a_bytes = std::fs::read(&path_a).expect("read A before");

    let app = noxa_client::app::App::with_config(AppConfig {
        config_dir: Some(data_dir.clone()),
        identity_manager: Some(id_mgr),
        ..AppConfig::default()
    });

    // 1. With identity B active, exporting identity A onto B's managed file must fail
    //    without modifying B's identity file.
    let err = app
        .export_identity_encrypted("default", &path_b, "strong-passphrase")
        .expect_err("must refuse overwriting another managed identity file");
    assert!(err.contains("refusing"), "unexpected error: {err}");
    assert_eq!(
        std::fs::read(&path_b).expect("read B after"),
        orig_b_bytes,
        "identity B file must remain untouched"
    );

    // 2. Non-existent intermediate directory traversal onto managed identity A must fail
    //    without creating `new/` or touching `default.json`.
    let new_dir = data_dir.join("identities").join("new");
    let traversal = new_dir.join("..").join("default.json");
    let trav_err = app
        .export_identity_encrypted("default", &traversal, "strong-passphrase")
        .expect_err("must refuse traversal path onto default.json");
    assert!(
        trav_err.contains("refusing"),
        "unexpected error: {trav_err}"
    );
    assert!(
        !new_dir.exists(),
        "intermediate `new/` directory must not be created"
    );
    assert_eq!(
        std::fs::read(&path_a).expect("read A after"),
        orig_a_bytes,
        "default.json must remain untouched"
    );

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn pr554_rejects_unauthenticated_server_mutations_on_encrypted_dm() {
    use noxa_client::e2ee::{seal_dm, signed_e2e_key_record};
    use noxa_client::identity::Identity;
    use noxa_client::runtime::{ConnCapabilities, ConnConfig, ConnManager};

    let data_dir = temp_test_dir("pr554-dm-server-mutation");
    let id_mgr = IdentityManager::new(&data_dir, "default", "off", None);
    let (alice_id, _) = id_mgr.active_identity().expect("alice id");
    let alice_uid = alice_id.unique_id().expect("alice uid");
    let (alice_x_pub, _) = alice_id.x25519().expect("alice x25519");
    let alice_record = signed_e2e_key_record(&alice_id, &alice_uid).expect("alice record");

    let bob_id = Identity::generate("bob").expect("bob id");
    let bob_uid = bob_id.unique_id().expect("bob uid");
    let (_, bob_x_priv) = bob_id.x25519().expect("bob x25519");
    let bob_record = signed_e2e_key_record(&bob_id, &bob_uid).expect("bob record");

    let hooks = HostE2eeHooks::new(&data_dir, id_mgr.deletion_fence());
    let host = Arc::new(HeadlessWindowHost::default());
    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>)
        .with_e2ee_hooks(Arc::clone(&hooks));
    cfg.app_config = AppConfig {
        config_dir: Some(data_dir.clone()),
        identity_manager: Some(id_mgr),
        ..AppConfig::default()
    };
    let mut bridge = ClientUiBridge::new(cfg);

    let cm = ConnManager::new(ConnConfig {
        tab_id: "tab-dm-sec".to_owned(),
        identity: Some(alice_id.clone()),
        ..ConnConfig::default()
    });
    cm.configure_session_for_test(
        "127.0.0.1:9987",
        "cid-alice",
        &alice_uid,
        "dev-alice",
        "legacy",
        ConnCapabilities::default(),
    );
    let tab_id =
        bridge
            .app()
            .register_tab_with_cm(Arc::clone(&cm), "127.0.0.1:9987", "Alice", "", true);
    bridge.ui_state_mut().show_login = false;
    bridge.ui_state_mut().servers = vec![ServerTabState {
        tab_id: tab_id.clone(),
        label: "Server".to_owned(),
        connected: true,
        active_channel_id: 1,
        ..Default::default()
    }];
    bridge.ui_state_mut().active_server_idx = 0;

    // Seed an ordinary plaintext channel message (ID 50) and a legacy decrypted E2EE DM (ID 9001).
    bridge.apply_app_event_for_tab(
        Some(&tab_id),
        "chat_message",
        &json!({ "id": 50, "channel_id": 1, "from": "Alice", "text": "plain channel msg" }),
    );
    let cipher = seal_dm("authentic secret DM", &alice_x_pub, &bob_x_priv).expect("seal dm");
    bridge.apply_app_event_for_tab(
        Some(&tab_id),
        "event",
        &json!({
            "type": "chat",
            "data": {
                "id": 9001,
                "from": "Bob",
                "from_unique_id": bob_uid,
                "to_unique_id": alice_uid,
                "direct": true,
                "enc": true,
                "sender_public_key": bob_record,
                "recipient_public_key": alice_record,
                "text": cipher
            }
        }),
    );

    // Switch view to Bob's DM and verify decrypted message.
    bridge.dispatch_ui_action(UiAction::SelectDmConversation(bob_uid.clone()));
    assert_eq!(bridge.ui_state().servers[0].messages.len(), 1);
    assert_eq!(
        bridge.ui_state().servers[0].messages[0].text,
        "authentic secret DM"
    );
    assert_eq!(
        bridge.ui_state().servers[0].messages[0].e2ee_state,
        E2eeBadgeState::Encrypted
    );

    // Unauthenticated server `chat_edited` (enc: false) targeting DM ID 9001 MUST BE REJECTED.
    bridge.apply_app_event_for_tab(
        Some(&tab_id),
        "event",
        &json!({
            "type": "chat_edited",
            "data": {
                "message_id": 9001,
                "enc": false,
                "body": "server-injected forged text"
            }
        }),
    );
    let dm_msg = &bridge.ui_state().servers[0].messages[0];
    assert_eq!(dm_msg.text, "authentic secret DM");
    assert!(!dm_msg.edited);
    assert_eq!(dm_msg.e2ee_state, E2eeBadgeState::Encrypted);

    // Unauthenticated server `chat_deleted` targeting DM ID 9001 MUST BE REJECTED.
    bridge.apply_app_event_for_tab(
        Some(&tab_id),
        "event",
        &json!({
            "type": "chat_deleted",
            "data": { "message_id": 9001 }
        }),
    );
    assert_eq!(bridge.ui_state().servers[0].messages.len(), 1);
    assert_eq!(
        bridge.ui_state().servers[0].messages[0].text,
        "authentic secret DM"
    );

    // Ordinary non-encrypted channel edit and delete continue working normally.
    bridge.apply_app_event_for_tab(
        Some(&tab_id),
        "event",
        &json!({
            "type": "chat_edited",
            "data": { "message_id": 50, "channel_id": 1, "body": "edited channel msg" }
        }),
    );
    bridge.dispatch_ui_action(UiAction::SelectChannel(1));
    assert_eq!(bridge.ui_state().servers[0].messages.len(), 1);
    assert_eq!(
        bridge.ui_state().servers[0].messages[0].text,
        "edited channel msg"
    );
    assert!(bridge.ui_state().servers[0].messages[0].edited);

    bridge.apply_app_event_for_tab(
        Some(&tab_id),
        "event",
        &json!({
            "type": "chat_deleted",
            "data": { "message_id": 50 }
        }),
    );
    assert!(bridge.ui_state().servers[0].messages.is_empty());

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn pr554_ratchet_edit_delete_lossless_delivery_and_history_replay_no_spam() {
    use noxa_client::ratchet::{RATCHET_PROTOCOL, RatchetRecord, ratchet_chat_body};

    let host = Arc::new(HeadlessWindowHost::default());
    let recorder = Arc::new(RecordingAudioPlayback::default());
    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    cfg.audio_cues =
        AudioCueResolver::discover(Some(&repo_root_dir().join("client/frontend/src/assets")));
    cfg.audio_playback = Arc::clone(&recorder) as Arc<dyn noxa_cmd_client::AudioPlaybackBackend>;
    let mut bridge = ClientUiBridge::new(cfg);

    bridge.ui_state_mut().show_login = false;
    bridge.ui_state_mut().servers = vec![ServerTabState {
        tab_id: "tab-r".to_owned(),
        label: "Server".to_owned(),
        connected: true,
        active_channel_id: 1,
        ..Default::default()
    }];
    bridge.ui_state_mut().active_server_idx = 0;

    // 1. Replayed history (`is_new: false`) projects messages WITHOUT unreads, toasts, or "dm" sound.
    let hist_rec = RatchetRecord {
        protocol: RATCHET_PROTOCOL.to_owned(),
        key: "hist-k-1".to_owned(),
        logical_id: "hist-op-1".to_owned(),
        scope: "direct".to_owned(),
        peer: "bob-uid".to_owned(),
        sender: "bob-uid".to_owned(),
        purpose: "chat".to_owned(),
        body: ratchet_chat_body("archived message 1"),
        is_self: false,
        ..Default::default()
    };
    bridge
        .local_ratchet_sender()
        .send(LocalRatchetBridgeEvent {
            tab_id: "tab-r".to_owned(),
            record: Box::new(hist_rec),
            is_new: false,
        })
        .expect("send history replay");
    bridge.drain_events();

    let srv = &bridge.ui_state().servers[0];
    let bob_dm = srv
        .dm_conversations
        .iter()
        .find(|d| d.id == "bob-uid")
        .expect("history DM conversation created");
    assert_eq!(
        bob_dm.unread_count, 0,
        "history replay must not increment dm unread_count"
    );
    assert_eq!(
        srv.unread_count, 0,
        "history replay must not increment server unread_count"
    );
    assert_eq!(
        bridge.ui_state().unread_notifications,
        0,
        "history replay must not increment unread_notifications"
    );
    assert!(
        bridge.ui_state().toasts.is_empty(),
        "history replay must not push toasts"
    );
    assert!(
        recorder.played().is_empty(),
        "history replay must not play dm sound"
    );

    // 2. Saturate the 4096-capacity bounded server event queue completely, then send
    //    live local ratchet records over the dedicated lossless unbounded channel -> ZERO DROPS!
    for i in 0..BRIDGE_EVENT_CHANNEL_CAPACITY {
        bridge
            .event_sender()
            .try_send(BridgeEvent::AppEvent {
                origin_tab_id: Some("tab-r".to_owned()),
                name: "noop_spam".to_owned(),
                payload: json!(i),
            })
            .expect("fill bounded queue");
    }
    assert!(
        bridge
            .event_sender()
            .try_send(BridgeEvent::AppEvent {
                origin_tab_id: Some("tab-r".to_owned()),
                name: "overflow".to_owned(),
                payload: json!(0),
            })
            .is_err(),
        "bounded queue must be full"
    );

    let live_rec = RatchetRecord {
        protocol: RATCHET_PROTOCOL.to_owned(),
        key: "live-k-2".to_owned(),
        logical_id: "live-op-2".to_owned(),
        scope: "direct".to_owned(),
        peer: "bob-uid".to_owned(),
        sender: "bob-uid".to_owned(),
        purpose: "chat".to_owned(),
        body: ratchet_chat_body("live second message"),
        is_self: false,
        ..Default::default()
    };
    bridge
        .local_ratchet_sender()
        .send(LocalRatchetBridgeEvent {
            tab_id: "tab-r".to_owned(),
            record: Box::new(live_rec),
            is_new: true,
        })
        .expect("lossless send succeeds even while bounded queue is full");
    bridge.drain_events();

    let srv = &bridge.ui_state().servers[0];
    let bob_dm = srv
        .dm_conversations
        .iter()
        .find(|d| d.id == "bob-uid")
        .expect("bob dm");
    assert_eq!(
        bob_dm.unread_count, 1,
        "live message must increment unread_count"
    );
    assert_eq!(
        srv.unread_count, 1,
        "live message must increment server unread_count"
    );
    assert_eq!(bridge.ui_state().unread_notifications, 1);
    assert!(!bridge.ui_state().toasts.is_empty());

    // Switch into Bob's DM and verify both messages exist.
    bridge.dispatch_ui_action(UiAction::SelectDmConversation("bob-uid".to_owned()));
    assert_eq!(bridge.ui_state().servers[0].messages.len(), 2);

    // 3. Authenticated ratchet `"edit"` via `reference_key` updates body + `edited = true` + preview!
    let edit_rec = RatchetRecord {
        protocol: RATCHET_PROTOCOL.to_owned(),
        key: "edit-k-2".to_owned(),
        logical_id: "edit-op-2".to_owned(),
        scope: "direct".to_owned(),
        peer: "bob-uid".to_owned(),
        sender: "bob-uid".to_owned(),
        purpose: "edit".to_owned(),
        reference_key: "live-k-2".to_owned(),
        body: ratchet_chat_body("live second message (edited)"),
        is_self: false,
        ..Default::default()
    };
    bridge
        .local_ratchet_sender()
        .send(LocalRatchetBridgeEvent {
            tab_id: "tab-r".to_owned(),
            record: Box::new(edit_rec),
            is_new: true,
        })
        .expect("send ratchet edit");
    bridge.drain_events();

    let msgs = &bridge.ui_state().servers[0].messages;
    assert_eq!(msgs[1].text, "live second message (edited)");
    assert!(msgs[1].edited);
    assert_eq!(
        bridge.ui_state().servers[0]
            .dm_conversations
            .iter()
            .find(|d| d.id == "bob-uid")
            .unwrap()
            .last_preview,
        "live second message (edited)"
    );

    // 4. Authenticated ratchet `"delete"` (using `reference` fallback when `reference_key` is empty)
    //    removes the message and rolls back conversation preview to the remaining message!
    let delete_rec = RatchetRecord {
        protocol: RATCHET_PROTOCOL.to_owned(),
        key: "del-k-2".to_owned(),
        logical_id: "del-op-2".to_owned(),
        scope: "direct".to_owned(),
        peer: "bob-uid".to_owned(),
        sender: "bob-uid".to_owned(),
        purpose: "delete".to_owned(),
        reference: "live-op-2".to_owned(),
        body: b"{}".to_vec(),
        is_self: false,
        ..Default::default()
    };
    bridge
        .local_ratchet_sender()
        .send(LocalRatchetBridgeEvent {
            tab_id: "tab-r".to_owned(),
            record: Box::new(delete_rec),
            is_new: true,
        })
        .expect("send ratchet delete");
    bridge.drain_events();

    assert_eq!(bridge.ui_state().servers[0].messages.len(), 1);
    assert_eq!(
        bridge.ui_state().servers[0].messages[0].text,
        "archived message 1"
    );
    assert_eq!(
        bridge.ui_state().servers[0]
            .dm_conversations
            .iter()
            .find(|d| d.id == "bob-uid")
            .unwrap()
            .last_preview,
        "archived message 1"
    );

    bridge.shutdown().await;
}

#[tokio::test]
async fn pr554_group_ratchet_conversation_preserves_is_group_and_routes_via_send_group() {
    use noxa_client::app::RatchetAppHook;
    use noxa_client::identity::Identity;
    use noxa_client::ratchet::{
        ConversationSendResult, RATCHET_PROTOCOL, RatchetRecord, ratchet_chat_body,
    };
    use noxa_client::runtime::{BoxFuture, ConnCapabilities, ConnConfig, ConnManager};

    struct SpyRatchetHook {
        group_sends: Mutex<Vec<(String, String)>>,
        direct_sends: Mutex<Vec<(String, String)>>,
    }

    impl RatchetAppHook for SpyRatchetHook {
        fn is_configured(&self, _cm: &ConnManager) -> bool {
            true
        }
        fn send_direct<'a>(
            &'a self,
            _cm: &'a ConnManager,
            _pinned_epoch: Option<u64>,
            _operation_id: &'a str,
            target: &'a str,
            text: &'a str,
            _ttl: i64,
        ) -> BoxFuture<'a, Result<(), (String, bool)>> {
            self.direct_sends
                .lock()
                .unwrap()
                .push((target.to_owned(), text.to_owned()));
            Box::pin(async { Ok(()) })
        }
        fn send_group<'a>(
            &'a self,
            _cm: &'a ConnManager,
            group_id: &'a str,
            _reference: &'a str,
            text: &'a str,
        ) -> BoxFuture<'a, Result<ConversationSendResult, String>> {
            self.group_sends
                .lock()
                .unwrap()
                .push((group_id.to_owned(), text.to_owned()));
            Box::pin(async {
                Ok(ConversationSendResult {
                    protocol: RATCHET_PROTOCOL.to_owned(),
                    status: "accepted".to_owned(),
                    ..Default::default()
                })
            })
        }
    }

    let spy = Arc::new(SpyRatchetHook {
        group_sends: Mutex::new(Vec::new()),
        direct_sends: Mutex::new(Vec::new()),
    });
    let host = Arc::new(HeadlessWindowHost::default());
    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    cfg.app_config.ratchet_hook = Some(Arc::clone(&spy) as Arc<dyn RatchetAppHook>);
    let mut bridge = ClientUiBridge::new(cfg);

    let alice_id = Identity::generate("alice").expect("alice");
    let alice_uid = alice_id.unique_id().expect("alice uid");
    let cm = ConnManager::new(ConnConfig {
        tab_id: "tab-grp".to_owned(),
        identity: Some(alice_id),
        ..ConnConfig::default()
    });
    cm.configure_session_for_test(
        "127.0.0.1:9987",
        "cid-alice",
        &alice_uid,
        "dev-alice",
        "legacy",
        ConnCapabilities {
            olm: true,
            ..Default::default()
        },
    );
    let tab_id =
        bridge
            .app()
            .register_tab_with_cm(Arc::clone(&cm), "127.0.0.1:9987", "Alice", "", true);
    bridge.ui_state_mut().show_login = false;
    bridge.ui_state_mut().servers = vec![ServerTabState {
        tab_id: tab_id.clone(),
        label: "Server".to_owned(),
        connected: true,
        ..Default::default()
    }];
    bridge.ui_state_mut().active_server_idx = 0;

    let group_id = "11111111-2222-4333-8444-555555555555";
    let grp_rec = RatchetRecord {
        protocol: RATCHET_PROTOCOL.to_owned(),
        key: "grp-k-1".to_owned(),
        logical_id: "grp-op-1".to_owned(),
        scope: "group".to_owned(),
        conversation: group_id.to_owned(),
        sender: "bob-uid".to_owned(),
        purpose: "chat".to_owned(),
        body: ratchet_chat_body("hello private group"),
        is_self: false,
        ..Default::default()
    };
    bridge
        .local_ratchet_sender()
        .send(LocalRatchetBridgeEvent {
            tab_id,
            record: Box::new(grp_rec),
            is_new: true,
        })
        .expect("send group record");
    bridge.drain_events();

    let conv = bridge.ui_state().servers[0]
        .dm_conversations
        .iter()
        .find(|d| d.id == group_id)
        .expect("group conversation created");
    assert!(
        conv.is_group,
        "group ratchet message must preserve is_group = true"
    );
    assert!(
        conv.peer_uid.is_empty(),
        "group conversation must not set peer_uid"
    );

    // Select the group conversation and reply via UiAction::SendMessage -> MUST route to send_group!
    bridge.dispatch_ui_action(UiAction::SelectDmConversation(group_id.to_owned()));
    bridge.dispatch_ui_action(UiAction::SendMessage {
        channel_id: 0,
        dm_id: Some(group_id.to_owned()),
        scope: ComposerScope::Direct,
        text: "replying to group".to_owned(),
        reply_to_id: None,
    });
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        bridge.drain_events();
        if !spy.group_sends.lock().unwrap().is_empty() {
            break;
        }
    }

    assert_eq!(
        *spy.group_sends.lock().unwrap(),
        vec![(group_id.to_owned(), "replying to group".to_owned())],
        "replies to group conversations must route through send_group / send_ratchet_group"
    );
    assert!(
        spy.direct_sends.lock().unwrap().is_empty(),
        "replies to group conversations must NOT route through send_direct"
    );

    bridge.shutdown().await;
}

#[tokio::test]
async fn pr554_check_outbox_cancelable_blocks_pending_and_allows_resolved_or_ack() {
    use noxa_client::app::RatchetAppHook;
    use noxa_client::app::chat_tools::ChatOutboxEntry;
    use noxa_client::identity::Identity;
    use noxa_client::ratchet::{
        OwnedStoreLocks, RatchetConfig, RatchetConnectionContext, RatchetError, RatchetSessionHost,
        RatchetSessionManager,
    };
    use noxa_client::runtime::{ConnCapabilities, ConnConfig, ConnManager};
    use noxa_cmd_client::HostRatchetHook;
    use noxa_netproto::{OlmAdmissionRequest, OlmDirectoryRequest, OlmDirectoryResult};

    struct DummyHost;
    impl RatchetSessionHost for DummyHost {
        fn admission_request(
            &self,
            _conn_id: u64,
            _req: OlmAdmissionRequest,
        ) -> Result<Vec<u8>, RatchetError> {
            Err(RatchetError::wrapped("transport", "unused"))
        }
        fn directory_request(
            &self,
            _conn_id: u64,
            _req: OlmDirectoryRequest,
        ) -> Result<OlmDirectoryResult, RatchetError> {
            Err(RatchetError::wrapped("transport", "unused"))
        }
        fn device_key(
            &self,
            _conn_id: u64,
            _principal: &str,
            _device: &str,
            _fresh: bool,
        ) -> Result<[u8; 32], RatchetError> {
            Err(RatchetError::wrapped("device_unavailable", "unused"))
        }
        fn key_protector(&self) -> Arc<dyn noxa_client::KeyProtector> {
            noxa_client_win32::default_key_protector()
        }
    }

    let data_dir = temp_test_dir("pr554-outbox-cancelable");
    let id_mgr = IdentityManager::new(&data_dir, "default", "off", None);
    let (alice_id, _) = id_mgr.active_identity().expect("alice id");
    let alice_uid = alice_id.unique_id().expect("alice uid");
    let bob_uid = Identity::generate("bob")
        .expect("bob id")
        .unique_id()
        .expect("bob uid");

    let hooks = HostE2eeHooks::new(&data_dir, id_mgr.deletion_fence());
    let ratchet_hook = HostRatchetHook::new(Arc::clone(&hooks));

    let cm = ConnManager::new(ConnConfig {
        tab_id: "tab-outbox".to_owned(),
        identity: Some(alice_id.clone()),
        ..ConnConfig::default()
    });
    cm.configure_session_for_test(
        "127.0.0.1:9987",
        "cid-alice",
        &alice_uid,
        "dev-alice",
        "legacy",
        ConnCapabilities {
            olm: true,
            ..Default::default()
        },
    );

    let attempted_entry = ChatOutboxEntry {
        id: "op-pending-1".to_owned(),
        scope: "direct".to_owned(),
        target: bob_uid.clone(),
        text: "uncertain dm".to_owned(),
        state: "uncertain".to_owned(),
        attempted: true,
        ..Default::default()
    };

    // 1. Without an attached/ready ratchet consumer, canceling an attempted direct entry fails closed.
    let offline_err = ratchet_hook
        .check_outbox_cancelable(&cm, &attempted_entry)
        .await
        .expect_err("attempted direct entry without consumer must fail closed");
    assert!(
        offline_err.contains("may still be delivered"),
        "unexpected error: {offline_err}"
    );

    // 2. Never-attempted direct entry remains cancellable offline.
    let unattempted_entry = ChatOutboxEntry {
        attempted: false,
        ..attempted_entry.clone()
    };
    assert!(
        ratchet_hook
            .check_outbox_cancelable(&cm, &unattempted_entry)
            .await
            .is_ok()
    );

    // 3. Attach a real durable ratchet store with a committed `"pending"` attempt -> MUST REJECT cancel.
    let tls_fp = "a".repeat(64);
    let mgr = Arc::new(RatchetSessionManager::new(
        Arc::new(DummyHost),
        id_mgr.deletion_fence(),
        Arc::new(OwnedStoreLocks::new()),
        true,
        Some(RatchetConfig {
            dir: data_dir.join("ratchet"),
            binding: format!("tls-sha256:{tls_fp}"),
            poll: Duration::from_secs(60),
            protection: None,
            attempt_ttl: 300,
        }),
    ));
    mgr.attach_connection(RatchetConnectionContext {
        conn_id: 1,
        epoch: 1,
        identity: Some(alice_id),
        unique_id: alice_uid.clone(),
        device_id: "dev-alice".to_owned(),
        fingerprint: tls_fp,
        keyless: false,
        supports_olm: true,
    });
    mgr.start_ratchet_recorded(1).expect("start ratchet");
    let consumer = mgr.ratchet_consumer_on(Some(1)).expect("consumer");
    let attempt_id = consumer
        .seed_pending_attempt_for_test("op-pending-1", &bob_uid)
        .expect("seed pending attempt");
    hooks.install_ratchet_manager_for_test(Arc::clone(&cm), Arc::clone(&mgr));

    let pending_err = ratchet_hook
        .check_outbox_cancelable(&cm, &attempted_entry)
        .await
        .expect_err("pending durable attempt must block cancel");
    assert!(
        pending_err.contains("may still be delivered"),
        "unexpected error: {pending_err}"
    );

    // 4. Once the attempt resolves to a terminal receipt (`"accepted"`), cancel succeeds.
    consumer
        .resolve_attempt_for_test(&attempt_id, "op-pending-1", "accepted")
        .expect("resolve attempt");
    assert!(
        ratchet_hook
            .check_outbox_cancelable(&cm, &attempted_entry)
            .await
            .is_ok(),
        "resolved attempt must be cancelable"
    );

    hooks.close_all();
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn pr554_native_mode_defers_updater_readiness_until_first_frame() {
    use noxa_client_updater::{
        CancelToken, UPDATE_READY_ADDRESS_ENV, UPDATE_READY_NONCE_ENV, UpdateReadiness,
    };

    let data_dir = temp_test_dir("pr554-deferred-readiness");
    let readiness = UpdateReadiness::bind().await.expect("bind readiness");
    let addr = readiness.address();
    let nonce = readiness.nonce().to_owned();

    let host = Arc::new(EframeWindowHost::default());
    let cfg = ClientLaunchConfig {
        data_dir: Some(data_dir.clone()),
        headless: false,
        ..Default::default()
    };

    let session = prepare_client_session(
        &cfg,
        Arc::clone(&host) as Arc<dyn DesktopWindowHost>,
        Arc::new(NullAudioPlayback),
        |k| match k {
            k if k == UPDATE_READY_ADDRESS_ENV => Some(addr.clone()),
            k if k == UPDATE_READY_NONCE_ENV => Some(nonce.clone()),
            _ => None,
        },
    )
    .await
    .expect("prepare native session");

    let confirmation = session
        .pending_startup_confirmation
        .expect("native mode must defer StartupConfirmation instead of confirming during prepare");
    let bridge = session.bridge.expect("bridge created");

    // Readiness listener must STILL be waiting before first frame renders.
    let short_cancel = CancelToken::with_timeout(Duration::from_millis(60));
    assert!(
        readiness
            .wait(&short_cancel, u64::from(std::process::id()))
            .await
            .is_err(),
        "updater readiness must NOT be confirmed before first eframe render"
    );

    // Wire the deferred confirmation onto NoxaEframeApp and render the first frame.
    let rt_handle = tokio::runtime::Handle::current();
    let summary = Arc::new(Mutex::new(HeadlessRunSummary {
        frames_rendered: 0,
        total_events_drained: 0,
        total_actions_dispatched: 0,
        close_requested: false,
    }));
    let mut app = NoxaEframeApp::new(bridge, host, rt_handle.clone(), Arc::clone(&summary))
        .with_on_first_frame(Box::new(move || {
            rt_handle.spawn(async move {
                let _ = confirmation.confirm(u64::from(std::process::id())).await;
            });
        }));

    let wait_cancel = CancelToken::with_timeout(Duration::from_secs(5));
    let wait_task = tokio::spawn({
        let my_pid = u64::from(std::process::id());
        async move { readiness.wait(&wait_cancel, my_pid).await }
    });

    let ctx = egui::Context::default();
    let raw_input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_max(
            egui::pos2(0.0, 0.0),
            egui::pos2(1280.0, 800.0),
        )),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw_input, |ui| {
        app.render_ui_frame(ui);
    });
    out.textures_delta.clear();

    assert_eq!(summary.lock().unwrap().frames_rendered, 1);
    wait_task
        .await
        .expect("join wait task")
        .expect("first rendered eframe frame must confirm updater readiness");

    drop(app);
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_loopback_quic_connect_tofu_auth_chat_and_tcp_fallback() {
    use noxa_client::runtime::TransportKind;
    use noxa_cmd_client::QuinnQuicDialer;

    let srv_dir = temp_test_dir("live-quic-server");
    let cli_dir = temp_test_dir("live-quic-client");

    let identity_manager = IdentityManager::new(&cli_dir, "default", "off", None);
    let (client_id, _) = identity_manager
        .active_identity()
        .expect("create client identity");
    let client_uid = client_id.unique_id().expect("client uid");
    let auth = Arc::new(InMemoryAuth {
        user: User {
            id: 77,
            unique_id: client_uid,
            nickname: "QuicDesktop".to_owned(),
            display_name: "QuicDesktop".to_owned(),
            is_bot: false,
        },
        password: "live-quic-password".to_owned(),
        public_key: client_id.public_key.clone(),
    });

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
        channel_id: 20,
        name: "QUIC Lobby".to_owned(),
        topic: "Live QUIC E2E".to_owned(),
        ..Default::default()
    });
    let bc = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());
    let authority = Arc::new(StaticRoleAuthority::new(RolePolicy {
        revision: 1,
        owner_id: 77,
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
            channel_id: 20,
            ..Default::default()
        }],
        ..Default::default()
    }));

    // 1. Find an ephemeral loopback port that is free for BOTH UDP and TCP so we
    //    can run a TCP sentinel and live QUIC listener on the exact same port
    //    (proving stale-pin QUIC TOFU mismatch never triggers TCP fallback).
    //    Probe UDP first because Windows Hyper-V/WSL reserves contiguous UDP
    //    excluded ranges that TCP ephemeral allocation can land inside.
    let (tcp_sentinel, addr) = {
        let mut chosen = None;
        // Named ports below the range the system hands out: that one may be
        // full of ports reserved for TCP.
        let first = std::process::id() % 5000;
        for step in 0..500 {
            let port = 20_000 + u16::try_from((first + step * 17) % 10_000).unwrap();
            let Ok(udp) = std::net::UdpSocket::bind(("127.0.0.1", port)) else {
                continue;
            };
            let local = udp.local_addr().expect("udp probe local addr");
            if let Ok(tcp) = tokio::net::TcpListener::bind(local).await {
                drop(udp);
                chosen = Some((tcp, local.to_string()));
                break;
            }
        }
        chosen.expect("find shared free TCP+UDP loopback port")
    };
    let tcp_accepts = Arc::new(AtomicUsize::new(0));
    let tcp_accepts_worker = Arc::clone(&tcp_accepts);
    let tcp_sentinel_task = tokio::spawn(async move {
        while let Ok((stream, _)) = tcp_sentinel.accept().await {
            tcp_accepts_worker.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });

    let mut srv_cfg = Config::default();
    srv_cfg.tcp_addr = addr.clone();
    srv_cfg.tls_enabled = true;
    srv_cfg.quic_enabled = true;
    srv_cfg.dev_mode = true;
    srv_cfg.allow_anonymous = true;
    srv_cfg.chat_rate_msgs = 100;
    srv_cfg.chat_rate_window_seconds = 3;
    srv_cfg.chat_max_length = 4096;

    let server = TcpServer::new(
        srv_cfg,
        Deps {
            auth: Some(Arc::clone(&auth) as Arc<dyn AuthBackend>),
            state: Some(Arc::clone(&sm)),
            broadcast: Some(bc),
            scope_keys: Some(Arc::clone(&scope_keys) as Arc<dyn ScopeKeyStore>),
            chat_kek: Some(Arc::clone(&kek)),
            chat_key_sealer: Some(Arc::clone(&chat_keys) as Arc<dyn ChatKeySealer>),
            authority: Some(Arc::clone(&authority) as _),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Deps::default()
        },
    );
    let quic_cert = noxa_tlscert::Certificate {
        chain: tls_cert.chain.clone(),
        key: tls_cert.key.clone_key(),
    };
    let tcp_cert = noxa_tlscert::Certificate {
        chain: tls_cert.chain.clone(),
        key: tls_cert.key.clone_key(),
    };
    server.use_tls_material(tls_cert, server_fp.clone());
    server.mark_running_for_external();

    let (quic_ready_tx, quic_ready_rx) = tokio::sync::oneshot::channel();
    let quic_srv = Arc::clone(&server);
    let quic_addr = addr.clone();
    let quic_task = tokio::spawn(async move {
        let _ = quic_srv
            .run_quic_listener(&quic_addr, &quic_cert, Some(quic_ready_tx))
            .await;
    });
    let bound_quic = tokio::time::timeout(Duration::from_secs(5), quic_ready_rx)
        .await
        .expect("quic listener ready timeout")
        .expect("quic listener bound");
    assert_eq!(bound_quic.to_string(), addr);

    // 2. Seed stale TOFU pin so first QUIC dial proves fail-closed TOFU mismatch
    //    over QUIC (must NOT silently fall back to TCP!).
    let ks_path = cli_dir.join("known_servers.json");
    let known_servers = Arc::new(KnownServers::load_at(&ks_path));
    let stale_fp = "11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11";
    known_servers
        .trust(&addr, stale_fp)
        .expect("seed stale tofu fingerprint");

    let host = Arc::new(HeadlessWindowHost::default());
    let mut settings = default_settings();
    settings.disable_quic = false;

    let mut bcfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    bcfg.app_config = AppConfig {
        settings,
        settings_path: Some(cli_dir.join("settings.json")),
        config_dir: Some(cli_dir.clone()),
        known_servers: Some(Arc::clone(&known_servers)),
        identity_manager: Some(identity_manager),
        quic_dialer: Some(Arc::new(QuinnQuicDialer::new())),
        ..AppConfig::default()
    };
    let mut bridge = ClientUiBridge::new(bcfg);

    bridge.dispatch_ui_action(UiAction::ConnectSubmit {
        addr: addr.clone(),
        nickname: "QuicDesktop".to_owned(),
        display_name: "QuicDesktop".to_owned(),
        password: "live-quic-password".to_owned(),
        server_password: String::new(),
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
            "timed out waiting for QUIC TOFU mismatch prompt; login.error={:?}",
            bridge.ui_state().login.error
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let tofu = bridge
        .ui_state()
        .login
        .tofu_prompt
        .clone()
        .expect("tofu prompt");
    assert!(tofu.is_mismatch());
    assert_eq!(tofu.fingerprint, server_fp);
    // Allow any errant delayed TCP fallback beyond the QUIC head-start window to show up.
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(
        tcp_accepts.load(Ordering::SeqCst),
        0,
        "stale-pin QUIC TOFU mismatch must NOT trigger TCP fallback before TofuAccept"
    );

    // 3. Trust fingerprint -> connects over live QUIC (`TransportKind::Quic`)!
    bridge.dispatch_ui_action(UiAction::TofuAccept {
        server_addr: tofu.server_addr,
        fingerprint: tofu.fingerprint,
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        bridge.drain_events();
        if let Some(srv) = bridge.ui_state().active_server()
            && srv.connected
            && srv.channels.iter().any(|c| c.id == 20)
            && bridge
                .app()
                .cm_load()
                .is_some_and(|cm| cm.scope_keys().current(0).is_some())
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for QUIC snapshot; login.error={:?}",
            bridge.ui_state().login.error
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let cm = bridge.app().cm_load().expect("active ConnManager");
    assert_eq!(
        cm.transport_kind(),
        Some(TransportKind::Quic),
        "expected active transport to be QUIC"
    );
    assert_eq!(
        tcp_accepts.load(Ordering::SeqCst),
        0,
        "accepted QUIC connection should not have dialed TCP"
    );

    // 4. Send and receive encrypted chat message over live QUIC!
    let msg_text = "Hello live QUIC noXa desktop!";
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
            "timed out waiting for QUIC chat echo"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    bridge.shutdown().await;
    let _ = server.shutdown(Duration::from_secs(5)).await;
    let _ = quic_task.await;
    tcp_sentinel_task.abort();

    // 5. Boot a TCP-only server (QUIC blocked/disabled on server) and verify
    //    QuinnQuicDialer automatically falls back to TCP/TLS 1.3 (`TransportKind::TcpTls`)!
    let mut tcp_only_cfg = Config::default();
    tcp_only_cfg.tcp_addr = "127.0.0.1:0".to_owned();
    tcp_only_cfg.tls_enabled = true;
    tcp_only_cfg.quic_enabled = false;
    tcp_only_cfg.dev_mode = true;
    tcp_only_cfg.allow_anonymous = true;

    let tcp_server = TcpServer::new(
        tcp_only_cfg,
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&sm)),
            broadcast: Some(Broadcaster::new(
                Some(Arc::clone(&sm)),
                Observers::default(),
            )),
            scope_keys: Some(scope_keys as Arc<dyn ScopeKeyStore>),
            chat_kek: Some(kek),
            chat_key_sealer: Some(chat_keys as Arc<dyn ChatKeySealer>),
            authority: Some(authority),
            extension_dispatcher: Some(ext as Arc<dyn ExtensionDispatcher>),
            ..Deps::default()
        },
    );
    tcp_server.use_tls_material(tcp_cert, server_fp.clone());
    let tcp_run = Arc::clone(&tcp_server);
    let tcp_task = tokio::spawn(async move { tcp_run.start().await });
    tcp_server.wait_started().await;
    let tcp_addr = tcp_server.local_addr().expect("bound tcp addr").to_string();

    known_servers
        .trust(&tcp_addr, &server_fp)
        .expect("trust tcp fallback server");

    let fb_id_mgr = IdentityManager::new(&cli_dir, "default", "off", None);
    let fb_host = Arc::new(HeadlessWindowHost::default());
    let mut fb_settings = default_settings();
    fb_settings.disable_quic = false; // QUIC enabled on client, blocked/absent on server

    let mut fb_cfg = BridgeConfig::with_host(Arc::clone(&fb_host) as Arc<dyn DesktopWindowHost>);
    fb_cfg.app_config = AppConfig {
        settings: fb_settings,
        settings_path: Some(cli_dir.join("settings.json")),
        config_dir: Some(cli_dir.clone()),
        known_servers: Some(known_servers),
        identity_manager: Some(fb_id_mgr),
        quic_dialer: Some(Arc::new(QuinnQuicDialer::with_timeout(
            Duration::from_millis(250),
        ))),
        ..AppConfig::default()
    };
    let mut fb_bridge = ClientUiBridge::new(fb_cfg);

    fb_bridge.dispatch_ui_action(UiAction::ConnectSubmit {
        addr: tcp_addr,
        nickname: "QuicDesktop".to_owned(),
        display_name: "QuicDesktop".to_owned(),
        password: "live-quic-password".to_owned(),
        server_password: String::new(),
        remember_password: false,
        guest_mode: false,
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        fb_bridge.drain_events();
        if fb_bridge
            .ui_state()
            .active_server()
            .is_some_and(|srv| srv.connected)
            && fb_bridge.app().cm_load().is_some()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for TCP fallback connect; login.error={:?}",
            fb_bridge.ui_state().login.error
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let fb_cm = fb_bridge.app().cm_load().expect("fallback ConnManager");
    assert_eq!(
        fb_cm.transport_kind(),
        Some(TransportKind::TcpTls),
        "expected automatic fallback to TcpTls when QUIC is unavailable"
    );

    fb_bridge.shutdown().await;
    let _ = tcp_server.shutdown(Duration::from_secs(5)).await;
    let _ = tcp_task.await;
    let _ = std::fs::remove_dir_all(&srv_dir);
    let _ = std::fs::remove_dir_all(&cli_dir);
}

#[tokio::test]
async fn wave_c2a_eframe_window_control_and_tray_commands() {
    use noxa_client::desktop::WindowControlBackend;

    struct RecordingWindowControl {
        last_opacity: Mutex<Option<i32>>,
        flashes: AtomicUsize,
    }
    impl WindowControlBackend for RecordingWindowControl {
        fn flash_window_once(&self) -> Result<(), String> {
            self.flashes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn set_window_opacity(&self, pct: i32) -> Result<(), String> {
            *self.last_opacity.lock().unwrap() = Some(pct);
            Ok(())
        }
    }

    let wc = Arc::new(RecordingWindowControl {
        last_opacity: Mutex::new(None),
        flashes: AtomicUsize::new(0),
    });
    let host = Arc::new(
        EframeWindowHost::default()
            .with_os_tray(true)
            .with_window_control(Arc::clone(&wc) as Arc<dyn WindowControlBackend>),
    );
    host.set_opacity(65)
        .expect("set_opacity should succeed when WindowControlBackend is attached");
    assert_eq!(host.opacity(), 65);
    assert_eq!(*wc.last_opacity.lock().unwrap(), Some(65));
    host.flash();
    assert_eq!(wc.flashes.load(Ordering::Relaxed), 1);

    let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(
        Arc::clone(&host) as Arc<dyn DesktopWindowHost>
    ));
    let tx = bridge.event_sender();
    tx.try_send(BridgeEvent::TrayCommand {
        event: "tray_toggle_window".to_owned(),
        payload: None,
    })
    .unwrap();
    bridge.drain_events();
    assert!(host.is_hidden());
    assert!(!bridge.tray().visible());

    // Left-click tray show_window command syncs TrayController.visible AND shows/focuses host.
    tx.try_send(BridgeEvent::TrayCommand {
        event: "tray_show_window".to_owned(),
        payload: None,
    })
    .unwrap();
    bridge.drain_events();
    assert!(!host.is_hidden());
    assert!(bridge.tray().visible());
    assert!(host.focus_count() >= 1);

    // Persisted window_opacity (< 100) is applied on the first native frame render.
    let mut opacity_settings = default_settings();
    opacity_settings.window_opacity = 72;
    let opacity_wc = Arc::new(RecordingWindowControl {
        last_opacity: Mutex::new(None),
        flashes: AtomicUsize::new(0),
    });
    let opacity_host = Arc::new(
        EframeWindowHost::default()
            .with_window_control(Arc::clone(&opacity_wc) as Arc<dyn WindowControlBackend>),
    );
    let mut opacity_cfg =
        BridgeConfig::with_host(Arc::clone(&opacity_host) as Arc<dyn DesktopWindowHost>);
    opacity_cfg.app_config.settings = opacity_settings;
    let opacity_bridge = ClientUiBridge::new(opacity_cfg);
    let summary = Arc::new(Mutex::new(HeadlessRunSummary {
        frames_rendered: 0,
        total_events_drained: 0,
        total_actions_dispatched: 0,
        close_requested: false,
    }));
    let mut app = NoxaEframeApp::new(
        opacity_bridge,
        Arc::clone(&opacity_host),
        tokio::runtime::Handle::current(),
        summary,
    );
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        app.render_ui_frame(ui);
    });
    out.textures_delta.clear();
    assert_eq!(*opacity_wc.last_opacity.lock().unwrap(), Some(72));
    assert_eq!(opacity_host.opacity(), 72);
    drop(app);

    tx.try_send(BridgeEvent::TrayCommand {
        event: "tray_quit".to_owned(),
        payload: None,
    })
    .unwrap();
    bridge.drain_events();
    assert!(host.is_close_requested());
    bridge.shutdown().await;
}

#[tokio::test]
async fn login_password_store_saves_post_auth_and_respects_remember_flag() {
    use noxa_client::login_passwords::{LoginPasswordStore, LoginPasswords};
    use noxa_client::{KeyProtectError, KeyProtector};
    use zeroize::Zeroizing;

    struct FakeProtector;
    impl KeyProtector for FakeProtector {
        fn available(&self) -> bool {
            true
        }
        fn protection_name(&self) -> &str {
            "test-protector"
        }
        fn protect(&self, plain: &[u8]) -> Result<Vec<u8>, KeyProtectError> {
            Ok(plain.iter().map(|b| b ^ 0x5A).collect())
        }
        fn unprotect(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyProtectError> {
            Ok(Zeroizing::new(blob.iter().map(|b| b ^ 0x5A).collect()))
        }
    }

    let dir = temp_test_dir("login-pw-intent");
    let store = LoginPasswordStore::new(dir.join("pw"), Arc::new(FakeProtector));
    let host = Arc::new(HeadlessWindowHost::default());
    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    cfg.login_password_store = Some(store.clone());
    let mut bridge = ClientUiBridge::new(cfg);

    // 1. Submitting with remember_password = true must NOT persist before auth succeeds.
    bridge.dispatch_ui_action(UiAction::ConnectSubmit {
        addr: "127.0.0.1:1".to_owned(),
        nickname: "alice".to_owned(),
        display_name: "Alice".to_owned(),
        password: "secret-password".to_owned(),
        server_password: String::new(),
        remember_password: true,
        guest_mode: false,
    });
    assert!(
        store.load("127.0.0.1:1", "alice").unwrap().is_empty(),
        "password must NOT be saved before authentication succeeds"
    );

    // 2. A stale ConnectCompleted with mismatched attempt_id must NOT consume
    //    or persist the newer attempt's credentials.
    bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::ConnectCompleted {
                attempt_id: 999,
                reconnect_tab_id: None,
                addr: "127.0.0.1:1".to_owned(),
                nickname: "alice".to_owned(),
                result: ConnectTabResult {
                    tab_id: "tab-stale".to_owned(),
                    error: String::new(),
                    ..Default::default()
                },
            },
        ))
        .unwrap();
    bridge.drain_events();
    assert!(
        store.load("127.0.0.1:1", "alice").unwrap().is_empty(),
        "stale attempt_id must NOT consume or persist a newer attempt's password"
    );

    // 3. Simulating ConnectCompleted with the matching attempt_id persists the password.
    bridge
        .event_sender()
        .try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::ConnectCompleted {
                attempt_id: 1,
                reconnect_tab_id: None,
                addr: "127.0.0.1:1".to_owned(),
                nickname: "alice".to_owned(),
                result: ConnectTabResult {
                    tab_id: "tab-1".to_owned(),
                    error: String::new(),
                    ..Default::default()
                },
            },
        ))
        .unwrap();
    bridge.drain_events();
    assert_eq!(
        store.load("127.0.0.1:1", "alice").unwrap().password,
        "secret-password"
    );

    // 3. Re-submitting with remember_password = false deletes stored credentials.
    store
        .save(
            "127.0.0.1:2",
            "bob",
            &LoginPasswords {
                password: "old-password".to_owned(),
                server_password: String::new(),
            },
        )
        .unwrap();
    bridge.dispatch_ui_action(UiAction::ConnectSubmit {
        addr: "127.0.0.1:2".to_owned(),
        nickname: "bob".to_owned(),
        display_name: "Bob".to_owned(),
        password: String::new(),
        server_password: String::new(),
        remember_password: false,
        guest_mode: false,
    });
    assert!(
        store.load("127.0.0.1:2", "bob").unwrap().is_empty(),
        "unchecking remember_password must delete stored credentials"
    );

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn native_notification_privacy_and_disable_settings_enforced() {
    use noxa_client::desktop::{BalloonBackend, SilentBalloonData};

    struct RecordingBalloon {
        sent: Mutex<Vec<(String, String)>>,
    }
    impl BalloonBackend for RecordingBalloon {
        fn show_silent_balloon(&self, data: &SilentBalloonData) -> Result<(), String> {
            let title = String::from_utf16_lossy(
                data.title_utf16
                    .split(|&u| u == 0)
                    .next()
                    .unwrap_or_default(),
            );
            let body = String::from_utf16_lossy(
                data.info_utf16
                    .split(|&u| u == 0)
                    .next()
                    .unwrap_or_default(),
            );
            self.sent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((title, body));
            Ok(())
        }
    }

    let dir = temp_test_dir("pr557-notify-privacy");
    let balloon = Arc::new(RecordingBalloon {
        sent: Mutex::new(Vec::new()),
    });
    let host = Arc::new(HeadlessWindowHost::default());
    let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    cfg.balloon_notifier = Some(Arc::new(noxa_client::desktop::BalloonNotifier::new(
        Arc::clone(&balloon) as Arc<dyn BalloonBackend>,
    )));
    cfg.app_config = AppConfig {
        settings: default_settings(),
        settings_path: Some(dir.join("settings.json")),
        config_dir: Some(dir.clone()),
        ..AppConfig::default()
    };
    let mut bridge = ClientUiBridge::new(cfg);

    let toast_event = || BridgeEvent::AppEvent {
        origin_tab_id: Some("tab-1".to_owned()),
        name: "toast".to_owned(),
        payload: serde_json::json!({
            "title": "Bob",
            "body": "Top secret body",
            "tone": "info"
        }),
    };

    // 1. windows_notifications = Some(false) must suppress native balloon fallback completely.
    bridge
        .app()
        .update_settings(|s| {
            s.windows_notifications = Some(false);
            s.native_notification_previews = Some(true);
        })
        .unwrap();
    bridge.event_sender().try_send(toast_event()).unwrap();
    bridge.drain_events();
    assert!(
        balloon.sent.lock().unwrap().is_empty(),
        "windows_notifications=false must suppress native notification delivery"
    );

    // 2. native_notification_previews = Some(false) must redact sender and body.
    bridge
        .app()
        .update_settings(|s| {
            s.windows_notifications = Some(true);
            s.native_notification_previews = Some(false);
        })
        .unwrap();
    bridge.event_sender().try_send(toast_event()).unwrap();
    bridge.drain_events();
    let sent = balloon.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "noXa");
    assert_eq!(sent[0].1, "New message");

    // 3. native_notification_previews = Some(true) delivers full title and body.
    bridge
        .app()
        .update_settings(|s| {
            s.windows_notifications = Some(true);
            s.native_notification_previews = Some(true);
        })
        .unwrap();
    bridge.event_sender().try_send(toast_event()).unwrap();
    bridge.drain_events();
    let sent = balloon.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].0, "Bob");
    assert_eq!(sent[1].1, "Top secret body");

    // 4. Snooze holds native notifications back until it ends.
    bridge.dispatch_ui_action(UiAction::SnoozeNotifications(30));
    bridge.event_sender().try_send(toast_event()).unwrap();
    bridge.drain_events();
    assert_eq!(balloon.sent.lock().unwrap().len(), 2);
    bridge.dispatch_ui_action(UiAction::SnoozeNotifications(0));
    bridge.event_sender().try_send(toast_event()).unwrap();
    bridge.drain_events();
    assert_eq!(balloon.sent.lock().unwrap().len(), 3);

    bridge.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn bare_hostname_srv_failover_and_tofu_pinning_e2e() {
    use noxa_client::security::srv::{SrvLookupError, SrvRecord};

    let srv_dir = temp_test_dir("srv-e2e-server");
    let cli_dir = temp_test_dir("srv-e2e-client");

    let identity_manager = IdentityManager::new(&cli_dir, "default", "off", None);
    let (client_id, _) = identity_manager
        .active_identity()
        .expect("create client identity");
    let client_uid = client_id.unique_id().expect("client uid");
    let auth = Arc::new(InMemoryAuth {
        user: User {
            id: 77,
            unique_id: client_uid,
            nickname: "SrvTester".to_owned(),
            display_name: "SrvTester".to_owned(),
            is_bot: false,
        },
        password: "srv-test-password".to_owned(),
        public_key: client_id.public_key.clone(),
    });

    let cert_path = srv_dir.join("server.crt");
    let key_path = srv_dir.join("server.key");
    let (tls_cert, server_fp) = ensure_tls_cert(
        &srv_dir,
        Some(&cert_path),
        Some(&key_path),
        &["127.0.0.1", "localhost"],
    )
    .expect("ensure tls cert");

    let kek = Arc::new(load_kek_ring(&srv_dir.join("chat-master.key"), "", true).unwrap());
    let scope_keys = Arc::new(InMemoryScopeKeyStore::default());
    let chat_keys = Arc::new(ChatKeyManager::new(
        Some(Arc::clone(&scope_keys) as Arc<dyn ScopeKeyStore>),
        Some(Arc::clone(&kek)),
        None,
    ));
    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 1,
        name: "Lobby".to_owned(),
        ..Default::default()
    });
    let bc = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());
    let authority = Arc::new(StaticRoleAuthority::new(RolePolicy {
        revision: 1,
        owner_id: 77,
        everyone_id: 1,
        roles: vec![Role {
            id: 1,
            name: "@everyone".to_owned(),
            permissions: vec![Capability::CONNECT, Capability::VIEW_CHANNEL],
            ..Default::default()
        }],
        channels: vec![ChannelPolicy {
            channel_id: 1,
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
            ..Deps::default()
        },
    );
    server.use_tls_material(tls_cert, server_fp.clone());
    let srv_run = Arc::clone(&server);
    let server_task = tokio::spawn(async move { srv_run.start().await });
    server.wait_started().await;
    let live_port = server.local_addr().expect("bound server addr").port();

    // Allocate an immediately closed port as the dead primary SRV target to verify failover.
    let dead_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind dead port");
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    // Seed a stale TOFU pin under the logical default-port address `wowcraft.pw:12333`.
    let known_servers = Arc::new(KnownServers::load_at(cli_dir.join("known_servers.json")));
    let stale_fp = "11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11";
    known_servers
        .trust("wowcraft.pw:12333", stale_fp)
        .expect("seed stale pin for bare hostname");

    let srv_calls = Arc::new(AtomicUsize::new(0));
    let srv_calls_cb = Arc::clone(&srv_calls);
    let srv_lookup: noxa_client::security::srv::SrvLookupFn =
        Arc::new(move |service, proto, host| {
            srv_calls_cb.fetch_add(1, Ordering::SeqCst);
            if service == "noxa" && proto == "tcp" && host == "wowcraft.pw" {
                Ok(vec![
                    Some(SrvRecord {
                        target: "127.0.0.1".to_owned(),
                        port: dead_port,
                        priority: 1,
                        weight: 0,
                    }),
                    Some(SrvRecord {
                        target: "127.0.0.1".to_owned(),
                        port: live_port,
                        priority: 5,
                        weight: 0,
                    }),
                ])
            } else {
                Err(SrvLookupError::NotFound)
            }
        });

    let host = Arc::new(HeadlessWindowHost::default());
    let mut settings = default_settings();
    settings.disable_quic = true;
    let mut bcfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    bcfg.app_config = AppConfig {
        settings,
        settings_path: Some(cli_dir.join("settings.json")),
        config_dir: Some(cli_dir.clone()),
        known_servers: Some(Arc::clone(&known_servers)),
        identity_manager: Some(identity_manager),
        srv_lookup: Some(srv_lookup),
        ..AppConfig::default()
    };
    let mut bridge = ClientUiBridge::new(bcfg);

    // Connect using bare hostname "wowcraft.pw" (no port): must resolve SRV, fail over
    // past dead_port to live_port, and trigger TOFU mismatch against "wowcraft.pw:12333".
    bridge.dispatch_ui_action(UiAction::ConnectSubmit {
        addr: "wowcraft.pw".to_owned(),
        nickname: "SrvTester".to_owned(),
        display_name: "SrvTester".to_owned(),
        password: "srv-test-password".to_owned(),
        server_password: String::new(),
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
            "timed out waiting for SRV TOFU mismatch prompt; login.error={:?}",
            bridge.ui_state().login.error
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let prompt = bridge
        .ui_state()
        .login
        .tofu_prompt
        .clone()
        .expect("tofu prompt");
    assert_eq!(prompt.server_addr, "wowcraft.pw");
    assert_eq!(
        prompt.previous_fingerprint.as_deref(),
        Some(stale_fp),
        "lookup_previous_fingerprint must canonicalize bare hostname to :12333"
    );
    assert_eq!(prompt.fingerprint, server_fp);
    assert!(srv_calls.load(Ordering::SeqCst) >= 1);

    // Accept the new certificate for bare hostname "wowcraft.pw" -> must pin under
    // "wowcraft.pw:12333" (NOT the SRV target 127.0.0.1:<live_port>) and connect cleanly.
    bridge.dispatch_ui_action(UiAction::TofuAccept {
        server_addr: "wowcraft.pw".to_owned(),
        fingerprint: server_fp.clone(),
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        bridge.drain_events();
        if !bridge.ui_state().show_login && bridge.ui_state().servers.len() == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for SRV login after TofuAccept; login.error={:?}",
            bridge.ui_state().login.error
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let pinned = known_servers.servers();
    assert_eq!(
        pinned.get("wowcraft.pw:12333").map(String::as_str),
        Some(server_fp.as_str()),
        "TOFU pin must be keyed by logical destination wowcraft.pw:12333"
    );
    assert!(
        !pinned.contains_key(&format!("127.0.0.1:{live_port}")),
        "TOFU pin must never be keyed by the DNS SRV target host:port"
    );

    bridge.shutdown().await;
    let _ = server.shutdown(Duration::from_secs(5)).await;
    let _ = server_task.await;
    let _ = std::fs::remove_dir_all(&srv_dir);
    let _ = std::fs::remove_dir_all(&cli_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_update_check_respects_settings_and_stays_quiet_on_error() {
    use noxa_client_updater::{UpdaterConfig, UpdaterEngine};

    // 1. Disabled in settings -> does not spawn a startup check.
    let host1 = Arc::new(HeadlessWindowHost::new("StartupUpdateOff"));
    let mut cfg1 = BridgeConfig::with_host(host1);
    cfg1.app_config.settings.updates_auto_check = false;
    cfg1.app_config.settings.updates_auto_install = false;
    cfg1.updater = Some(Arc::new(UpdaterEngine::new(UpdaterConfig {
        repo: "invalid-repo-without-slash".to_owned(),
        ..UpdaterConfig::default()
    })));
    let mut bridge1 = ClientUiBridge::new(cfg1);
    assert!(
        !bridge1.trigger_startup_update_check(),
        "must not check when both updates_auto_check and updates_auto_install are false"
    );
    bridge1.shutdown().await;

    // 2. Enabled in settings, immediate validation error -> spawns once, MUST deliver
    //    the quiet outcome cleanly without popping an error toast or modal.
    let host2 = Arc::new(HeadlessWindowHost::new("StartupUpdateQuietErr"));
    let mut cfg2 = BridgeConfig::with_host(host2);
    cfg2.app_config.settings.updates_auto_check = true;
    cfg2.updater = Some(Arc::new(UpdaterEngine::new(UpdaterConfig {
        repo: "invalid-repo-without-slash".to_owned(),
        ..UpdaterConfig::default()
    })));
    let mut bridge2 = ClientUiBridge::new(cfg2);
    assert!(bridge2.trigger_startup_update_check());
    assert!(
        !bridge2.trigger_startup_update_check(),
        "second call must be idempotent no-op"
    );
    let mut drained = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if bridge2.drain_events() > 0 {
            drained = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        drained,
        "quiet startup update check must deliver its UpdateCheckCompleted outcome"
    );
    assert_eq!(bridge2.ui_state().updater.phase, UpdaterPhase::Idle);
    assert_eq!(bridge2.ui_state().dialog, DialogState::None);
    assert!(
        bridge2.ui_state().toasts.is_empty(),
        "quiet startup update check failure must not pop an error toast: {:?}",
        bridge2.ui_state().toasts
    );

    // 3. Closing the Updater modal via Escape/backdrop (`CloseDialog` after dialog
    //    was already cleared by `noxa-ui`) must still disarm `auto_install_secs`.
    bridge2.ui_state_mut().updater.phase = UpdaterPhase::Available;
    bridge2.ui_state_mut().updater.auto_install_secs = Some(5.0);
    bridge2.ui_state_mut().dialog = DialogState::None; // simulates `noxa-ui` pre-clearing dialog
    bridge2.dispatch_ui_action(UiAction::CloseDialog);
    assert!(
        bridge2.ui_state().updater.auto_install_secs.is_none(),
        "CloseDialog must clear auto_install_secs even when dialog was already cleared"
    );
    bridge2.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_auth_ok_triggers_quiet_update_check_when_enabled() {
    use noxa_client_updater::{UpdaterConfig, UpdaterEngine};

    // 1. Enabled (`updates_check_on_reconnect = true`): reconnecting tab receiving
    //    `auth_ok` triggers a quiet background update check without error toasts.
    let host_on = Arc::new(HeadlessWindowHost::new("ReconnectUpdateOn"));
    let mut cfg_on = BridgeConfig::with_host(host_on);
    cfg_on.app_config.settings.updates_check_on_reconnect = true;
    cfg_on.app_config.settings.updates_auto_check = false;
    cfg_on.app_config.settings.updates_auto_install = false;
    cfg_on.updater = Some(Arc::new(UpdaterEngine::new(UpdaterConfig {
        repo: "invalid-repo-without-slash".to_owned(),
        ..UpdaterConfig::default()
    })));
    let mut bridge_on = ClientUiBridge::new(cfg_on);
    bridge_on.ui_state_mut().servers.push(ServerTabState {
        tab_id: "tab-1".to_owned(),
        addr: "wowcraft.pw:12333".to_owned(),
        nickname: "Daniel".to_owned(),
        connected: false,
        reconnecting: true,
        ..Default::default()
    });
    bridge_on.ui_state_mut().active_server_idx = 0;

    bridge_on.apply_app_event("auth_ok", &json!({"tab_id": "tab-1"}));
    assert!(!bridge_on.ui_state().servers[0].reconnecting);
    assert!(bridge_on.ui_state().servers[0].connected);
    assert_eq!(
        bridge_on.update_check_seq(),
        1,
        "reconnect auth_ok with updates_check_on_reconnect=true must spawn a quiet update check"
    );

    let mut drained = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if bridge_on.drain_events() > 0 {
            drained = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        drained,
        "quiet reconnect update check must deliver its UpdateCheckCompleted outcome"
    );
    assert_eq!(bridge_on.ui_state().updater.phase, UpdaterPhase::Idle);
    assert!(
        bridge_on.ui_state().toasts.is_empty(),
        "quiet reconnect update check failure must not pop an error toast: {:?}",
        bridge_on.ui_state().toasts
    );

    // Quiet check must NOT run while the Updater modal is already open.
    bridge_on.ui_state_mut().dialog = DialogState::Updater;
    assert!(
        !bridge_on.trigger_quiet_update_check(),
        "quiet background check must skip when Updater modal is open"
    );
    bridge_on.shutdown().await;

    // 2. Disabled (`updates_check_on_reconnect = false`): reconnecting tab receiving
    //    `auth_ok` must NOT trigger a background update check.
    let host_off = Arc::new(HeadlessWindowHost::new("ReconnectUpdateOff"));
    let mut cfg_off = BridgeConfig::with_host(host_off);
    cfg_off.app_config.settings.updates_check_on_reconnect = false;
    cfg_off.app_config.settings.updates_auto_check = false;
    cfg_off.app_config.settings.updates_auto_install = false;
    cfg_off.updater = Some(Arc::new(UpdaterEngine::new(UpdaterConfig {
        repo: "invalid-repo-without-slash".to_owned(),
        ..UpdaterConfig::default()
    })));
    let mut bridge_off = ClientUiBridge::new(cfg_off);
    bridge_off.ui_state_mut().servers.push(ServerTabState {
        tab_id: "tab-2".to_owned(),
        addr: "wowcraft.pw:12333".to_owned(),
        nickname: "Daniel".to_owned(),
        connected: false,
        reconnecting: true,
        ..Default::default()
    });
    bridge_off.ui_state_mut().active_server_idx = 0;

    bridge_off.apply_app_event("auth_ok", &json!({"tab_id": "tab-2"}));
    assert_eq!(
        bridge_off.update_check_seq(),
        0,
        "reconnect auth_ok with updates_check_on_reconnect=false must not spawn an update check"
    );
    bridge_off.shutdown().await;
}

#[tokio::test]
async fn wave2_admin_invites_and_server_switch_clear_stale_state() {
    use noxa_ui::{AdminTab, ChannelKind, ChannelTreeItem, DialogState, WebhookEntry};

    let host = Arc::new(HeadlessWindowHost::new("Wave2AdminScope"));
    let mut bridge = ClientUiBridge::new(BridgeConfig::with_host(host));
    bridge.ui_state_mut().servers.push(ServerTabState {
        tab_id: "srv-a".to_owned(),
        addr: "a.example:12333".to_owned(),
        nickname: "Daniel".to_owned(),
        connected: true,
        active_channel_id: 10,
        channels: vec![
            ChannelTreeItem {
                id: 10,
                name: "Alpha".to_owned(),
                kind: ChannelKind::Voice,
                ..Default::default()
            },
            ChannelTreeItem {
                id: 20,
                name: "Beta".to_owned(),
                kind: ChannelKind::Voice,
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    bridge.ui_state_mut().servers.push(ServerTabState {
        tab_id: "srv-b".to_owned(),
        addr: "b.example:12333".to_owned(),
        nickname: "Daniel".to_owned(),
        connected: true,
        active_channel_id: 30,
        ..Default::default()
    });
    bridge.ui_state_mut().active_server_idx = 0;

    // 1. Seed an invite URL on Channel 10 (Alpha), then select Channel 20 (Beta) and
    //    open Channel Invites. Channel 10's secret URL must never survive under Channel 20.
    bridge.dispatch_ui_action(UiAction::OpenAdminPanel(AdminTab::ChannelInvites));
    bridge.ui_state_mut().admin_panel.invite_url =
        "noxa://a.example:12333/invite/10#secret-alpha".to_owned();
    bridge.ui_state_mut().admin_panel.invite_active = true;
    bridge
        .ui_state_mut()
        .admin_panel
        .webhooks
        .push(WebhookEntry {
            id: "77".to_owned(),
            name: "ServerAHook".to_owned(),
            channel_name: "Alpha".to_owned(),
            enabled: true,
        });

    bridge.dispatch_ui_action(UiAction::SelectChannel(20));
    bridge.dispatch_ui_action(UiAction::OpenAdminPanel(AdminTab::ChannelInvites));
    assert_eq!(bridge.ui_state().dialog, DialogState::Admin);
    assert_eq!(bridge.ui_state().admin_panel.invite_channel_id, 20);
    assert!(
        bridge.ui_state().admin_panel.invite_url.is_empty(),
        "switching to channel 20 must clear channel 10's invite_url"
    );
    assert!(!bridge.ui_state().admin_panel.invite_active);

    // 2. Activating Server B (even via direct active_server_idx transition + drain_events,
    //    as happens on notification activation) must invalidate Server A's admin records.
    bridge.ui_state_mut().active_server_idx = 1;
    bridge.drain_events();
    assert!(
        bridge.ui_state().admin_panel.webhooks.is_empty(),
        "activating server B must clear server A's cached webhooks"
    );
    assert_eq!(bridge.ui_state().admin_panel.invite_channel_id, 0);
    assert!(bridge.ui_state().admin_panel.invite_url.is_empty());

    bridge.shutdown().await;
}

// =========================================================================
// Link previews
// =========================================================================

/// Web pages for the server's preview service, and every address it asked for.
#[derive(Default)]
struct FakeWeb {
    requests: Mutex<Vec<String>>,
}

impl FakeWeb {
    fn seen(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Transport for FakeWeb {
    fn round_trip<'a>(&'a self, req: HttpRequest) -> TransportFuture<'a> {
        self.requests.lock().unwrap().push(req.url.to_string());
        let (content_type, body) = if req.url.path().ends_with(".jpg") {
            let gray = vec![120u8; 64 * 48 * 4];
            (
                "image/jpeg",
                noxa_client_win32::encode_bgra_thumbnail_jpeg(&gray, 64, 48, 80).unwrap(),
            )
        } else if req.url.path().contains("oembed") {
            (
                "application/json",
                br#"{"title":"Fake video","author_name":"Fake channel"}"#.to_vec(),
            )
        } else {
            (
                "text/html",
                b"<html><head><title>Fake page</title></head></html>".to_vec(),
            )
        };
        Box::pin(async move {
            Ok(HttpResponse {
                status: 200,
                content_type: Some(content_type.to_owned()),
                location: None,
                body,
                final_url: req.url,
            })
        })
    }
}

/// Draws and handles frames like the window does until `done`, at most ten seconds.
async fn frames_until(
    host: &HeadlessWindowHost,
    bridge: &mut ClientUiBridge,
    what: &str,
    done: impl Fn(&ClientUiBridge) -> bool,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !done(bridge) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out: {what}; login={:?} previews={:?}",
            bridge.ui_state().login.error,
            bridge.ui_state().active_server().map(|s| &s.link_previews),
        );
        host.step_frame(bridge, 0, 1.0 / 60.0, [1280.0, 800.0]);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_link_previews_only_for_channels_and_only_when_enabled() {
    let srv_dir = temp_test_dir("previews-server");
    let cli_dir = temp_test_dir("previews-client");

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
            nickname: "PreviewUser".to_owned(),
            display_name: "PreviewUser".to_owned(),
            is_bot: false,
        },
        password: "live-loopback-password".to_owned(),
        public_key: client_id.public_key.clone(),
    });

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
    let web = Arc::new(FakeWeb::default());
    let ext = Arc::new(CompositeExtensionDispatcher::new(vec![
        Arc::new(ext_val) as Arc<dyn ExtensionDispatcher>,
        Arc::new(FilesAssetsExtension::new().with_link_preview_service(
            LinkPreviewService::with_transport(Arc::clone(&web) as Arc<dyn Transport>),
        )),
    ]));

    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 10,
        name: "Lobby".to_owned(),
        topic: "".to_owned(),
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

    let ks_path = cli_dir.join("known_servers.json");
    let known_servers = Arc::new(KnownServers::load_at(&ks_path));
    known_servers
        .trust(&addr, &server_fp)
        .expect("trust server");

    let host = Arc::new(HeadlessWindowHost::default());
    let mut settings = default_settings();
    settings.disable_quic = true;

    let mut bcfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    bcfg.app_config = AppConfig {
        settings,
        settings_path: Some(cli_dir.join("settings.json")),
        config_dir: Some(cli_dir.clone()),
        known_servers: Some(Arc::clone(&known_servers)),
        identity_manager: Some(identity_manager),
        ..AppConfig::default()
    };
    let mut bridge = ClientUiBridge::new(bcfg);

    bridge.dispatch_ui_action(UiAction::ConnectSubmit {
        addr,
        nickname: "PreviewUser".to_owned(),
        display_name: "PreviewUser".to_owned(),
        password: "live-loopback-password".to_owned(),
        server_password: String::new(),
        remember_password: false,
        guest_mode: false,
    });
    frames_until(&host, &mut bridge, "connect", |b| {
        b.ui_state().active_server().is_some_and(|s| s.connected)
            && b.app()
                .cm_load()
                .is_some_and(|cm| cm.scope_keys().current(0).is_some())
    })
    .await;

    const PAGE: &str = "https://page.example/article";
    const PICTURE: &str = "https://img.example/cat.jpg";
    let key = |provider, resource: &str| PreviewKey {
        provider,
        resource: resource.to_owned(),
    };
    let (page, picture, video) = (
        key(PreviewProvider::Web, PAGE),
        key(PreviewProvider::Image, PICTURE),
        key(PreviewProvider::YouTube, "dQw4w9WgXcQ"),
    );
    let load = |bridge: &mut ClientUiBridge, message_id: u64, key: &PreviewKey| {
        let tab_id = bridge.ui_state().active_server().unwrap().tab_id.clone();
        bridge.dispatch_ui_action(UiAction::LoadLinkPreview {
            tab_id,
            message_id,
            key: key.clone(),
        });
    };
    let ready = |b: &ClientUiBridge, key: &PreviewKey| {
        b.ui_state()
            .active_server()
            .and_then(|s| s.link_previews.entries.get(key))
            .is_some_and(|e| matches!(e.state, PreviewState::Ready(_)))
    };

    // 1. A channel message: the video card loads by itself, page and picture on demand.
    let text = format!("{PAGE} {PICTURE} https://youtu.be/dQw4w9WgXcQ");
    bridge
        .ui_state_mut()
        .active_server_mut()
        .unwrap()
        .composer_scope = ComposerScope::Server;
    bridge.dispatch_ui_action(UiAction::SendMessage {
        channel_id: 0,
        dm_id: None,
        scope: ComposerScope::Server,
        text: text.clone(),
        reply_to_id: None,
    });
    frames_until(&host, &mut bridge, "video card", |b| ready(b, &video)).await;
    assert_eq!(
        web.seen().len(),
        2,
        "metadata and picture: {:?}",
        web.seen()
    );
    let entry = bridge
        .ui_state()
        .active_server()
        .unwrap()
        .link_previews
        .entries[&video]
        .clone();
    let PreviewState::Ready(content) = &entry.state else {
        panic!("{entry:?}");
    };
    assert_eq!(
        (content.title.as_str(), content.author.as_str()),
        ("Fake video", "Fake channel")
    );
    assert!(entry.image.is_some() || entry.texture.is_some());

    let message_id = bridge
        .ui_state()
        .active_server()
        .and_then(|s| s.messages.iter().find(|m| m.text == text))
        .expect("sent message")
        .id;
    load(&mut bridge, message_id, &page);
    load(&mut bridge, message_id, &picture);
    frames_until(&host, &mut bridge, "page and picture", |b| {
        ready(b, &page) && ready(b, &picture)
    })
    .await;
    assert_eq!(web.seen().len(), 4, "{:?}", web.seen());

    // 2. Links that are not in the message are refused.
    load(
        &mut bridge,
        message_id,
        &key(PreviewProvider::Web, "https://other.example/"),
    );
    load(
        &mut bridge,
        message_id + 999,
        &key(PreviewProvider::Web, PAGE),
    );

    // 3. The same kind of links in a private message: no request, not even when asked for.
    bridge.apply_app_event(
        "dm_message",
        &json!({
            "id": 103,
            "from_unique_id": "uid-carol",
            "from": "Carol",
            "text": "https://secret.example/x https://youtu.be/aaaaaaaaaaa",
            "direct": true
        }),
    );
    bridge.dispatch_ui_action(UiAction::SelectDmConversation("uid-carol".to_owned()));
    for _ in 0..20 {
        host.step_frame(&mut bridge, 0, 1.0 / 60.0, [1280.0, 800.0]);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let dm = bridge
        .ui_state()
        .active_server()
        .and_then(|s| {
            s.messages
                .iter()
                .find(|m| m.text.contains("secret.example"))
        })
        .expect("private message on screen")
        .id;
    load(
        &mut bridge,
        dm,
        &key(PreviewProvider::Web, "https://secret.example/x"),
    );
    load(
        &mut bridge,
        dm,
        &key(PreviewProvider::YouTube, "aaaaaaaaaaa"),
    );

    // 4. Turned off in the settings: the cards go away and nothing is requested.
    let mut off = bridge.app().get_settings();
    off.link_previews = Some(false);
    bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(off)));
    {
        let srv = bridge.ui_state_mut().active_server_mut().unwrap();
        srv.center_mode = CenterViewMode::ChannelChat;
    }
    bridge.dispatch_ui_action(UiAction::SelectChannel(10));
    bridge.dispatch_ui_action(UiAction::SendMessage {
        channel_id: 0,
        dm_id: None,
        scope: ComposerScope::Server,
        text: "https://youtu.be/bbbbbbbbbbb".to_owned(),
        reply_to_id: None,
    });
    bridge
        .ui_state_mut()
        .active_server_mut()
        .unwrap()
        .composer_scope = ComposerScope::Server;
    frames_until(&host, &mut bridge, "message without previews", |b| {
        b.ui_state()
            .active_server()
            .is_some_and(|s| s.messages.iter().any(|m| m.text.contains("bbbbbbbbbbb")))
    })
    .await;
    let hidden = bridge
        .ui_state()
        .active_server()
        .and_then(|s| s.messages.iter().find(|m| m.text.contains("bbbbbbbbbbb")))
        .unwrap()
        .id;
    load(
        &mut bridge,
        hidden,
        &key(PreviewProvider::YouTube, "bbbbbbbbbbb"),
    );
    for _ in 0..200 {
        host.step_frame(&mut bridge, 0, 1.0 / 60.0, [1280.0, 800.0]);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        bridge
            .ui_state()
            .active_server()
            .unwrap()
            .link_previews
            .entries
            .is_empty()
    );
    assert_eq!(web.seen().len(), 4, "no further request: {:?}", web.seen());

    // The same card is requested as soon as the setting is on again.
    let mut on = bridge.app().get_settings();
    on.link_previews = Some(true);
    bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(on)));
    load(
        &mut bridge,
        hidden,
        &key(PreviewProvider::YouTube, "bbbbbbbbbbb"),
    );
    frames_until(&host, &mut bridge, "preview after turning on", |_| {
        web.seen().len() > 4
    })
    .await;

    bridge.shutdown().await;
    server
        .shutdown(Duration::from_secs(5))
        .await
        .expect("server shutdown");
    server_task.await.unwrap().expect("server exited cleanly");
    let _ = std::fs::remove_dir_all(&srv_dir);
    let _ = std::fs::remove_dir_all(&cli_dir);
}
