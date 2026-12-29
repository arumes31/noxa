//! Headless client startup bootstrap, launch configuration, and window/tray
//! initialization plan (port of `client/main.go`).

use std::path::{Path, PathBuf};

use crate::config_migration::migrate_legacy_config;
use crate::desktop::system::{LaunchState, SINGLE_INSTANCE_ID, capture_launch};
use crate::fs_util::user_config_dir;
use crate::security::logrotate::DailyLogWriter;

/// Default desktop window title.
pub const WINDOW_TITLE: &str = "noXa";
/// Default desktop window width.
pub const DEFAULT_WINDOW_WIDTH: u32 = 1024;
/// Default desktop window height.
pub const DEFAULT_WINDOW_HEIGHT: u32 = 768;
/// Default window background color (R, G, B, A) matching `main.go`.
pub const DEFAULT_WINDOW_BG_RGBA: (u8, u8, u8, u8) = (27, 38, 54, 1);

/// High-level execution mode determined from CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupMode {
    /// Normal desktop client startup.
    Normal,
    /// Updater supervisor mode (handled before opening UI/log files).
    UpdateSupervisor { args: Vec<String> },
}

/// Window creation options derived from launch state and platform conventions
/// (headless equivalent of Wails `options.App`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowLaunchOptions {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub frameless: bool,
    pub start_hidden: bool,
    pub single_instance_id: Option<String>,
    pub background_rgba: (u8, u8, u8, u8),
}

/// Inputs to [`prepare_startup`].
#[derive(Debug, Clone, Default)]
pub struct StartupRequest {
    pub args: Vec<String>,
    pub config_root: Option<PathBuf>,
    pub started_after_update: bool,
    pub incoming_handover: bool,
    pub update_startup_pending: bool,
    pub is_windows: bool,
}

impl StartupRequest {
    /// Returns a request initialized for the current host OS.
    pub fn for_host() -> Self {
        Self {
            is_windows: cfg!(target_os = "windows"),
            ..Self::default()
        }
    }
}

/// Result of headless startup preparation before entering the desktop event loop.
pub struct StartupPlan {
    pub mode: StartupMode,
    pub launch: LaunchState,
    pub config_dir: Option<PathBuf>,
    pub log_writer: Option<DailyLogWriter>,
    pub consume_update_reconnect: bool,
    pub window: WindowLaunchOptions,
}

/// Exact CLI flag that enters hidden updater supervisor mode (`client/updater_handoff_windows.go`).
pub const UPDATE_SUPERVISOR_ARGUMENT: &str = "--noxa-update-supervisor";

/// Detects whether CLI arguments request the hidden updater supervisor mode.
pub fn detect_startup_mode<S: AsRef<str>>(args: &[S]) -> StartupMode {
    let raw: Vec<String> = args.iter().map(|s| s.as_ref().to_string()).collect();
    if raw.len() == 1 && raw[0] == UPDATE_SUPERVISOR_ARGUMENT {
        return StartupMode::UpdateSupervisor { args: raw };
    }
    StartupMode::Normal
}

/// Computes the desktop window launch options from launch state and platform.
pub fn build_window_launch_options(
    launch: &LaunchState,
    incoming_handover: bool,
    is_windows: bool,
) -> WindowLaunchOptions {
    let single_instance_id = if launch.single_instance_enabled && is_windows {
        Some(SINGLE_INSTANCE_ID.to_string())
    } else {
        None
    };
    WindowLaunchOptions {
        title: WINDOW_TITLE.to_string(),
        width: DEFAULT_WINDOW_WIDTH,
        height: DEFAULT_WINDOW_HEIGHT,
        frameless: is_windows,
        start_hidden: incoming_handover || launch.launch_hidden,
        single_instance_id,
        background_rgba: DEFAULT_WINDOW_BG_RGBA,
    }
}

/// Runs the headless startup sequence from `client/main.go`:
/// 1. Detects supervisor mode (returning early without migrating/logging).
/// 2. Migrates legacy config under `<UserConfigDir>` when present.
/// 3. Opens the rotating `client.log` under `<UserConfigDir>/noxa`.
/// 4. Captures launch args and single-instance policy from environment.
/// 5. Computes whether launch reconnect state should be consumed and builds
///    [`WindowLaunchOptions`].
pub fn prepare_startup<F>(req: StartupRequest, getenv: F) -> Result<StartupPlan, String>
where
    F: Fn(&str) -> Option<String>,
{
    let mode = detect_startup_mode(&req.args);
    let launch = capture_launch(
        &req.args,
        req.started_after_update,
        req.incoming_handover,
        getenv,
    );
    let window = build_window_launch_options(&launch, req.incoming_handover, req.is_windows);
    if !matches!(mode, StartupMode::Normal) {
        return Ok(StartupPlan {
            mode,
            launch,
            config_dir: None,
            log_writer: None,
            consume_update_reconnect: false,
            window,
        });
    }

    let root = match req.config_root {
        Some(dir) => Some(dir),
        None => user_config_dir().ok(),
    };

    let mut log_writer = None;
    let mut config_dir = None;
    if let Some(dir) = root {
        migrate_legacy_config(&dir).map_err(|err| format!("cannot migrate noXa profile: {err}"))?;
        let app_dir = dir.join("noxa");
        log_writer = DailyLogWriter::new(&app_dir, "client.log").ok();
        config_dir = Some(app_dir);
    }

    Ok(StartupPlan {
        mode,
        launch,
        config_dir,
        log_writer,
        consume_update_reconnect: !req.update_startup_pending,
        window,
    })
}

/// Resolves the default `client.log` directory beneath a config root.
pub fn client_log_dir(config_root: &Path) -> PathBuf {
    config_root.join("noxa")
}
