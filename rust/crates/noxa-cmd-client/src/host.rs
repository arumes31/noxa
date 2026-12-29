//! Desktop window host abstraction (`DesktopWindowHost`), deterministic
//! software `egui::Context` headless runner (`HeadlessWindowHost`), updater
//! supervisor entrypoint, and complete `run_client_app` lifecycle.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use egui::{RawInput, Rect, pos2};
use noxa_client::app::AppConfig;
use noxa_client::desktop::{
    FileSingleInstanceLock, StartupMode, StartupRequest, WINDOW_TITLE, prepare_startup,
};
use noxa_client::identity::IdentityManager;
use noxa_client::security::external_url::external_url;
use noxa_client::settings::load_settings_at;
use noxa_client::tofu::KnownServers;
use noxa_client_updater::{StartupConfirmation, UpdaterConfig, UpdaterEngine};
use noxa_ui::UiAction;
use tracing::{info, warn};

use crate::audio_cues::{AudioCueResolver, AudioPlaybackBackend, NullAudioPlayback};
use crate::bridge::{BridgeConfig, ClientUiBridge};
use crate::cli::{CliCommand, ClientDiagnostics, ClientLaunchConfig, USAGE, parse_cli_args};

/// Platform desktop window surface contract.
///
/// [`HeadlessWindowHost`] implements this trait for deterministic software
/// `egui` rendering in CI and tests; a native GPU surface (`eframe`/Win32)
/// plugs into this exact trait on real desktop hardware.
pub trait DesktopWindowHost: Send + Sync {
    fn title(&self) -> &str;
    fn minimize(&self);
    fn toggle_maximize(&self) -> bool;
    fn close(&self);
    fn focus(&self);
    fn hide_to_tray(&self);
    fn show_from_tray(&self);
    fn set_opacity(&self, pct: i32) -> Result<(), String>;
    fn set_always_on_top(&self, on: bool);
    fn start_drag(&self);
    fn flash(&self);
    fn open_external_url(&self, url: &str) -> Result<(), String>;
    fn open_local_folder(&self, dir: &Path) -> Result<(), String>;

    fn is_close_requested(&self) -> bool;
    fn is_minimized(&self) -> bool;
    fn is_maximized(&self) -> bool;
    fn is_hidden(&self) -> bool;
    fn is_always_on_top(&self) -> bool;
    fn opacity(&self) -> i32;
    fn focus_count(&self) -> u64;
    fn flash_count(&self) -> u64;
}

/// Summary of a single rendered headless `egui` frame.
#[derive(Debug, Clone)]
pub struct FrameStepReport {
    pub frame_index: usize,
    pub events_drained: usize,
    pub actions_emitted: Vec<UiAction>,
    pub shapes_count: usize,
    pub repaint_requested: bool,
}

/// Summary of a full [`HeadlessWindowHost::run_headless_loop`] run.
#[derive(Debug, Clone)]
pub struct HeadlessRunSummary {
    pub frames_rendered: usize,
    pub total_events_drained: usize,
    pub total_actions_dispatched: usize,
    pub close_requested: bool,
}

/// Outcome of [`run_client_app`].
#[derive(Debug, Clone)]
pub struct ClientRunOutcome {
    pub data_dir: PathBuf,
    pub single_instance_acquired: bool,
    pub summary: HeadlessRunSummary,
}

/// Deterministic pure-Rust headless window host driving `egui::Context::run_ui`
/// with [`noxa_ui::NoxaUiShell`] and recording all window-control mutations.
pub struct HeadlessWindowHost {
    title: String,
    egui_ctx: Mutex<egui::Context>,
    close_requested: AtomicBool,
    minimized: AtomicBool,
    maximized: AtomicBool,
    hidden: AtomicBool,
    always_on_top: AtomicBool,
    opacity: AtomicI32,
    focus_count: AtomicU64,
    flash_count: AtomicU64,
    drag_count: AtomicU64,
    opened_urls: Mutex<Vec<String>>,
    opened_folders: Mutex<Vec<PathBuf>>,
}

impl Default for HeadlessWindowHost {
    fn default() -> Self {
        Self::new(WINDOW_TITLE)
    }
}

impl HeadlessWindowHost {
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            egui_ctx: Mutex::new(egui::Context::default()),
            close_requested: AtomicBool::new(false),
            minimized: AtomicBool::new(false),
            maximized: AtomicBool::new(false),
            hidden: AtomicBool::new(false),
            always_on_top: AtomicBool::new(false),
            opacity: AtomicI32::new(100),
            focus_count: AtomicU64::new(0),
            flash_count: AtomicU64::new(0),
            drag_count: AtomicU64::new(0),
            opened_urls: Mutex::new(Vec::new()),
            opened_folders: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn drag_count(&self) -> u64 {
        self.drag_count.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn opened_urls(&self) -> Vec<String> {
        self.opened_urls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[must_use]
    pub fn opened_folders(&self) -> Vec<PathBuf> {
        self.opened_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Executes one deterministic frame: drains queued `App`/desktop events,
    /// renders `NoxaUiShell::render_ui` inside `egui::Context::run_ui`, and
    /// dispatches every emitted `UiAction` back through `bridge`.
    pub fn step_frame(
        &self,
        bridge: &mut ClientUiBridge,
        frame_index: usize,
        dt_secs: f32,
        viewport_size: [f32; 2],
    ) -> FrameStepReport {
        let events_drained = bridge.drain_events();
        let raw_input = RawInput {
            screen_rect: Some(Rect::from_min_max(
                pos2(0.0, 0.0),
                pos2(viewport_size[0], viewport_size[1]),
            )),
            predicted_dt: dt_secs,
            ..Default::default()
        };

        let mut actions_emitted = Vec::new();
        let mut full_output = {
            let ctx = self.egui_ctx.lock().unwrap_or_else(|e| e.into_inner());
            ctx.run_ui(raw_input, |ui| {
                actions_emitted = bridge.render_ui(ui, dt_secs);
            })
        };
        // Headless mode has no GPU texture uploader; acknowledge font/atlas
        // texture deltas before dropping `FullOutput` so `epaint` does not panic.
        full_output.textures_delta.clear();

        for action in actions_emitted.iter().cloned() {
            bridge.dispatch_ui_action(action);
        }

        let repaint_requested = full_output
            .viewport_output
            .values()
            .any(|vp| vp.repaint_delay < Duration::from_secs(3600));

        FrameStepReport {
            frame_index,
            events_drained,
            actions_emitted,
            shapes_count: full_output.shapes.len(),
            repaint_requested,
        }
    }

    /// Runs the deterministic headless event & frame loop until `max_frames`
    /// have been rendered or `close()` is requested.
    pub async fn run_headless_loop(
        &self,
        bridge: &mut ClientUiBridge,
        max_frames: usize,
        frame_dt: Duration,
    ) -> HeadlessRunSummary {
        let limit = if max_frames == 0 { 1 } else { max_frames };
        let dt_secs = frame_dt.as_secs_f32().max(1.0 / 120.0);
        let mut frames_rendered = 0usize;
        let mut total_events_drained = 0usize;
        let mut total_actions_dispatched = 0usize;

        for idx in 0..limit {
            if self.is_close_requested() {
                break;
            }
            let report = self.step_frame(bridge, idx, dt_secs, [1280.0, 800.0]);
            frames_rendered += 1;
            total_events_drained += report.events_drained;
            total_actions_dispatched += report.actions_emitted.len();
            tokio::task::yield_now().await;
            if idx + 1 < limit && !frame_dt.is_zero() {
                tokio::time::sleep(frame_dt.min(Duration::from_millis(5))).await;
            }
        }

        // Final event drain before exit.
        total_events_drained += bridge.drain_events();

        HeadlessRunSummary {
            frames_rendered,
            total_events_drained,
            total_actions_dispatched,
            close_requested: self.is_close_requested(),
        }
    }
}

impl DesktopWindowHost for HeadlessWindowHost {
    fn title(&self) -> &str {
        &self.title
    }

    fn minimize(&self) {
        self.minimized.store(true, Ordering::Release);
    }

    fn toggle_maximize(&self) -> bool {
        let prev = self.maximized.fetch_xor(true, Ordering::AcqRel);
        !prev
    }

    fn close(&self) {
        self.close_requested.store(true, Ordering::Release);
    }

    fn focus(&self) {
        self.minimized.store(false, Ordering::Release);
        self.hidden.store(false, Ordering::Release);
        self.focus_count.fetch_add(1, Ordering::AcqRel);
    }

    fn hide_to_tray(&self) {
        self.hidden.store(true, Ordering::Release);
    }

    fn show_from_tray(&self) {
        self.hidden.store(false, Ordering::Release);
        self.minimized.store(false, Ordering::Release);
    }

    fn set_opacity(&self, pct: i32) -> Result<(), String> {
        let clamped = pct.clamp(20, 100);
        self.opacity.store(clamped, Ordering::Release);
        Ok(())
    }

    fn set_always_on_top(&self, on: bool) {
        self.always_on_top.store(on, Ordering::Release);
    }

    fn start_drag(&self) {
        self.drag_count.fetch_add(1, Ordering::AcqRel);
    }

    fn flash(&self) {
        self.flash_count.fetch_add(1, Ordering::AcqRel);
    }

    fn open_external_url(&self, url: &str) -> Result<(), String> {
        let validated =
            external_url(url).ok_or_else(|| format!("refused unsafe external URL: {url:?}"))?;
        self.opened_urls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(validated);
        Ok(())
    }

    fn open_local_folder(&self, dir: &Path) -> Result<(), String> {
        if !dir.is_dir() {
            return Err(format!("folder does not exist: {}", dir.display()));
        }
        self.opened_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(dir.to_path_buf());
        Ok(())
    }

    fn is_close_requested(&self) -> bool {
        self.close_requested.load(Ordering::Acquire)
    }

    fn is_minimized(&self) -> bool {
        self.minimized.load(Ordering::Acquire)
    }

    fn is_maximized(&self) -> bool {
        self.maximized.load(Ordering::Acquire)
    }

    fn is_hidden(&self) -> bool {
        self.hidden.load(Ordering::Acquire)
    }

    fn is_always_on_top(&self) -> bool {
        self.always_on_top.load(Ordering::Acquire)
    }

    fn opacity(&self) -> i32 {
        self.opacity.load(Ordering::Acquire)
    }

    fn focus_count(&self) -> u64 {
        self.focus_count.load(Ordering::Acquire)
    }

    fn flash_count(&self) -> u64 {
        self.flash_count.load(Ordering::Acquire)
    }
}

/// Runs updater supervisor handoff mode (`--noxa-update-supervisor`).
///
/// Confirms readiness with the parent updater process via
/// [`StartupConfirmation`] when updater environment variables are present, and
/// exits cleanly otherwise.
pub async fn run_update_supervisor(args: &[String], out: &mut impl Write) -> Result<(), String> {
    let confirmation = StartupConfirmation::from_env(|k| std::env::var(k).ok());
    if confirmation.started_after_update(false) {
        confirmation
            .confirm(u64::from(std::process::id()))
            .await
            .map_err(|e| format!("updater supervisor readiness handshake failed: {e}"))?;
        info!("updater supervisor readiness handshake completed");
    }
    writeln!(
        out,
        "noxa-client update supervisor completed ({} arg(s))",
        args.len()
    )
    .map_err(|e| e.to_string())
}

/// Runs the complete desktop client lifecycle using `host`:
/// 1. Single-instance lock acquisition (`FileSingleInstanceLock`).
/// 2. Startup preparation (`prepare_startup`, config dir, rotating log).
/// 3. Settings, TOFU `KnownServers`, and `IdentityManager` load.
/// 4. `ClientUiBridge` + `UpdaterEngine` + `AudioCueResolver` initialization.
/// 5. Headless `egui` event/frame loop execution.
/// 6. Clean ordered shutdown of `App`, `DisplayCapturePower`, `HotkeyManager`,
///    and `GamingOverlayController`.
pub async fn run_client_app(
    cfg: &ClientLaunchConfig,
    host: Arc<HeadlessWindowHost>,
) -> Result<ClientRunOutcome, String> {
    run_client_app_with_playback(cfg, host, Arc::new(NullAudioPlayback)).await
}

/// Same as [`run_client_app`] with an injectable [`AudioPlaybackBackend`].
pub async fn run_client_app_with_playback(
    cfg: &ClientLaunchConfig,
    host: Arc<HeadlessWindowHost>,
    audio_playback: Arc<dyn AudioPlaybackBackend>,
) -> Result<ClientRunOutcome, String> {
    let data_dir = cfg.resolved_data_dir()?;
    std::fs::create_dir_all(&data_dir)
        .map_err(|e| format!("create data dir {}: {e}", data_dir.display()))?;

    let confirmation = StartupConfirmation::from_env(|k| std::env::var(k).ok());
    let started_after_update = confirmation.started_after_update(false);

    let mut startup_req = StartupRequest::for_host();
    startup_req.args = cfg.raw_args.clone();
    startup_req.config_root = data_dir.parent().map(Path::to_path_buf);
    startup_req.started_after_update = started_after_update;

    let plan = prepare_startup(startup_req, |k| std::env::var(k).ok())?;
    if matches!(plan.mode, StartupMode::UpdateSupervisor { .. }) {
        return Err("update supervisor mode must be dispatched before run_client_app".to_owned());
    }

    let lock_path = data_dir.join("noxa-client.lock");
    let _single_instance_guard = if plan.launch.single_instance_enabled {
        match FileSingleInstanceLock::try_acquire(&lock_path) {
            Ok(Some(lock)) => Some(lock),
            Ok(None) => {
                warn!(path = %lock_path.display(), "another noxa-client instance holds the lock");
                return Ok(ClientRunOutcome {
                    data_dir,
                    single_instance_acquired: false,
                    summary: HeadlessRunSummary {
                        frames_rendered: 0,
                        total_events_drained: 0,
                        total_actions_dispatched: 0,
                        close_requested: false,
                    },
                });
            }
            Err(err) => return Err(format!("acquire single-instance lock: {err}")),
        }
    } else {
        None
    };

    if plan.window.start_hidden {
        host.hide_to_tray();
    }

    let settings_path = data_dir.join("settings.json");
    let settings = load_settings_at(&settings_path);
    let known_servers = Arc::new(KnownServers::load_at(data_dir.join("known_servers.json")));
    let identity_manager = IdentityManager::new(
        &data_dir,
        settings.active_identity.clone(),
        settings.identity_key_protection.clone(),
        None,
    );

    let updater = Some(Arc::new(UpdaterEngine::new(UpdaterConfig::default())));

    let audio_cues = AudioCueResolver::discover(cfg.assets_dir.as_deref());

    let mut bridge_cfg = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
    bridge_cfg.app_config = AppConfig {
        settings: settings.clone(),
        settings_path: Some(settings_path),
        config_dir: Some(data_dir.clone()),
        known_servers: Some(known_servers),
        identity_manager: Some(identity_manager),
        ..AppConfig::default()
    };
    bridge_cfg.audio_cues = audio_cues;
    bridge_cfg.audio_playback = audio_playback;
    bridge_cfg.updater = updater;
    bridge_cfg.launch_hidden = plan.window.start_hidden;
    bridge_cfg.initial_server_addr = cfg.initial_server_addr().map(str::to_owned);
    bridge_cfg.deep_link_url = cfg.protocol_url.as_ref().map(|u| u.raw.clone());

    let mut bridge = ClientUiBridge::new(bridge_cfg);
    let _ = host.set_opacity(settings.window_opacity);
    host.set_always_on_top(settings.always_on_top);

    let max_frames = if cfg.headless {
        cfg.max_frames
    } else {
        // Without a native GPU window backend attached yet, run the deterministic
        // software frame pass cleanly instead of blocking forever in non-interactive shells.
        cfg.max_frames.max(1)
    };
    let summary = host
        .run_headless_loop(&mut bridge, max_frames, Duration::from_millis(16))
        .await;

    bridge.shutdown().await;
    drop(plan.log_writer);

    Ok(ClientRunOutcome {
        data_dir,
        single_instance_acquired: true,
        summary,
    })
}

/// Top-level CLI dispatcher invoked by `src/main.rs` and CLI integration tests.
pub async fn dispatch_cli<S: AsRef<str>>(argv: &[S], out: &mut impl Write) -> Result<(), String> {
    match parse_cli_args(argv)? {
        CliCommand::Version => {
            writeln!(out, "{}", noxa_version::string()).map_err(|e| e.to_string())
        }
        CliCommand::Help => write!(out, "{USAGE}").map_err(|e| e.to_string()),
        CliCommand::UpdateSupervisor { args } => run_update_supervisor(&args, out).await,
        CliCommand::PrintDiagnostics(cfg) => {
            let resolver = AudioCueResolver::discover(cfg.assets_dir.as_deref());
            let diag =
                ClientDiagnostics::collect(&cfg, resolver.assets_root().map(Path::to_path_buf));
            write!(out, "{diag}").map_err(|e| e.to_string())
        }
        CliCommand::Run(cfg) => {
            let host = Arc::new(HeadlessWindowHost::new(WINDOW_TITLE));
            let outcome = run_client_app(&cfg, host).await?;
            if cfg.headless {
                writeln!(
                    out,
                    "noxa-client headless run complete: frames={} events={} actions={} data_dir={}",
                    outcome.summary.frames_rendered,
                    outcome.summary.total_events_drained,
                    outcome.summary.total_actions_dispatched,
                    outcome.data_dir.display(),
                )
                .map_err(|e| e.to_string())?;
            }
            Ok(())
        }
    }
}
