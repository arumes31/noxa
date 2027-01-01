//! Desktop window host abstraction (`DesktopWindowHost`), deterministic
//! software `egui::Context` headless runner (`HeadlessWindowHost`), updater
//! supervisor entrypoint, and complete `run_client_app` lifecycle.

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use egui::{RawInput, Rect, pos2};
use noxa_client::desktop::{
    BalloonNotifier, CaptureBoost, CpuSampler, DisplayCapturePower, GamingOverlayController,
    SecondInstanceData, StartupMode, StartupRequest, TrayBackend, UPDATE_SUPERVISOR_ARGUMENT,
    WINDOW_TITLE, build_window_launch_options, capture_launch, detect_startup_mode,
    prepare_startup,
};
use noxa_client::identity::IdentityManager;
use noxa_client::login_passwords::LoginPasswordStore;
use noxa_client::runtime::probe_connections;
use noxa_client::security::external_url::external_url;
use noxa_client::security::logrotate::DailyLogWriter;
use noxa_client::settings::load_settings_at;
use noxa_client::tofu::KnownServers;
use noxa_client_updater::recovery::stop_updated_client;
use noxa_client_updater::{
    AppliedClientUpdate, CancelToken, Error as UpdaterError, ExclusiveRename, ProcessLauncher,
    RecoveryManager, StartupConfirmation, StartupVerificationConfig, UpdateReadiness,
    UpdaterConfig, UpdaterEngine, WindowHandoff, canonical_executable, confirm_update_readiness,
    decline_incoming_handover, hash_update_executable, plain_windows_path,
    restored_child_environment, try_lock_target_install,
};
use noxa_client_win32::{InstanceLink, ProcessIdentity, WatchedProcess};
use noxa_ui::UiAction;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tracing::{info, warn};

use crate::audio_cues::{
    AudioCueResolver, AudioPlaybackBackend, NullAudioPlayback, default_native_audio_playback,
};
use crate::bridge::{BridgeConfig, ClientUiBridge};
use crate::cli::{CliCommand, ClientDiagnostics, ClientLaunchConfig, USAGE, parse_cli_args};
use crate::e2ee_hooks::HostE2eeHooks;
use crate::instance::{
    ClaimSlot, LaunchInbox, PREVIOUS_VERSION_TIMEOUT, adopt_when_free, instance_id,
    sweep_update_leftovers, try_claim,
};
use crate::native_window::{EframeWindowHost, run_eframe_host_with_ready_hook};
use crate::quic_dialer::QuinnQuicDialer;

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
    fn set_os_tray(&self, _active: bool) {}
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
                actions_emitted.extend(bridge.render_ui(ui, dt_secs));
            })
        };
        // Headless mode has no GPU texture uploader; acknowledge font/atlas
        // texture deltas before dropping `FullOutput` so `epaint` does not panic.
        full_output.textures_delta.clear();

        let mut actions_recorded = Vec::with_capacity(actions_emitted.len());
        for action in actions_emitted {
            actions_recorded.push(redact_action_for_report(&action));
            bridge.dispatch_rendered_ui_action(action);
        }

        let repaint_requested = full_output
            .viewport_output
            .values()
            .any(|vp| vp.repaint_delay < Duration::from_secs(3600));

        FrameStepReport {
            frame_index,
            events_drained,
            actions_emitted: actions_recorded,
            shapes_count: full_output.shapes.len(),
            repaint_requested,
        }
    }

    /// Runs the deterministic headless event & frame loop until `max_frames`
    /// have been rendered (`0` = run until `close()` is requested).
    pub async fn run_headless_loop(
        &self,
        bridge: &mut ClientUiBridge,
        max_frames: usize,
        frame_dt: Duration,
    ) -> HeadlessRunSummary {
        let dt_secs = frame_dt.as_secs_f32().max(1.0 / 120.0);
        let mut frames_rendered = 0usize;
        let mut total_events_drained = 0usize;
        let mut total_actions_dispatched = 0usize;

        loop {
            if self.is_close_requested() {
                break;
            }
            if max_frames > 0 && frames_rendered >= max_frames {
                break;
            }
            let report = self.step_frame(bridge, frames_rendered, dt_secs, [1280.0, 800.0]);
            frames_rendered += 1;
            total_events_drained += report.events_drained;
            total_actions_dispatched += report.actions_emitted.len();
            tokio::task::yield_now().await;
            if (max_frames == 0 || frames_rendered < max_frames) && !frame_dt.is_zero() {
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

/// Maximum bounded byte length accepted for the supervisor JSON plan on stdin.
pub const MAX_SUPERVISOR_PLAN_BYTES: usize = 64 * 1024;
/// Maximum allowed timeout duration (10 minutes) in an [`UpdateSupervisorPlan`]
/// to prevent `Instant::now() + timeout` overflow panics.
pub const MAX_SUPERVISOR_TIMEOUT_MS: u64 = 10 * 60 * 1000;
/// Bounds how long the supervisor waits for the old client to close, and all
/// attempts to start a restored one (`updateHandoffTimeout` in the Go client).
const SUPERVISOR_HANDOFF_TIMEOUT: Duration = Duration::from_secs(90);
const RESTORED_START_ATTEMPTS: u32 = 6;
/// The Go client waits 20 s for the acknowledgement, file checks included.
const INSTALL_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

mod sha256_serde {
    use super::*;

    pub fn serialize<S: Serializer>(bytes: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        let mut hex = String::with_capacity(64);
        for b in bytes {
            let _ = write!(hex, "{b:02x}");
        }
        s.serialize_str(&hex)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum HashRepr {
            Hex(String),
            Bytes(Vec<u8>),
        }
        match HashRepr::deserialize(d)? {
            HashRepr::Hex(s) => {
                let s = s.trim();
                if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(serde::de::Error::custom("expected 64-char hex SHA-256"));
                }
                let mut out = [0u8; 32];
                for i in 0..32 {
                    out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
                        .map_err(serde::de::Error::custom)?;
                }
                Ok(out)
            }
            HashRepr::Bytes(v) => v
                .try_into()
                .map_err(|_| serde::de::Error::custom("expected 32-byte SHA-256 array")),
        }
    }
}

/// Bounded JSON handoff plan read by `--noxa-update-supervisor` from stdin.
/// Accepts both snake_case (Rust) and camelCase (legacy Go client) field names
/// so existing Go desktop clients can auto-update cleanly into Rust releases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateSupervisorPlan {
    pub version: u32,
    pub target: PathBuf,
    pub previous: PathBuf,
    #[serde(alias = "oldHash", with = "sha256_serde")]
    pub old_hash: [u8; 32],
    #[serde(alias = "newHash", with = "sha256_serde")]
    pub new_hash: [u8; 32],
    /// The client that hands over; it must have closed before its replacement
    /// starts, because both use the same data.
    #[serde(default)]
    pub parent: Option<ProcessIdentity>,
    #[serde(default, alias = "armedAddress")]
    pub armed_address: String,
    #[serde(default, alias = "armedNonce")]
    pub armed_nonce: String,
    #[serde(default, alias = "startupTimeoutMs")]
    pub startup_timeout_ms: Option<u64>,
    #[serde(default, alias = "startupStabilityMs")]
    pub startup_stability_ms: Option<u64>,
    #[serde(default, alias = "stopTimeoutMs")]
    pub stop_timeout_ms: Option<u64>,
}

fn reject_symlink_and_require_regular_file(path: &Path, label: &str) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{label} invalid: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err(format!("{label} must not be a symlink"));
    }
    if !meta.file_type().is_file() {
        return Err(format!("{label} must be a regular file"));
    }
    Ok(())
}

struct BoundedPlanReader<R> {
    inner: R,
    read: usize,
    limit: usize,
    exceeded: bool,
}

impl<R: Read> Read for BoundedPlanReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.read > self.limit {
            self.exceeded = true;
            return Ok(0);
        }
        let remaining = (self.limit + 1) - self.read;
        let max_len = buf.len().min(remaining);
        let n = self.inner.read(&mut buf[..max_len])?;
        self.read += n;
        if self.read > self.limit {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "update supervisor plan exceeds maximum size",
            ));
        }
        Ok(n)
    }
}

impl UpdateSupervisorPlan {
    /// Validates plan version, timeout bounds, non-symlink regular file
    /// requirements, exact self-executable confinement (`target == expected_target_exe`),
    /// updater-owned `.noxa-previous-<hex>.exe` backup confinement, and on-disk
    /// SHA-256 digests for both `target` and `previous`.
    ///
    /// Returns the validated canonical `(target_canon, previous_canon)` paths.
    pub fn validate(&self, expected_target_exe: &Path) -> Result<(PathBuf, PathBuf), String> {
        if self.version != 1 {
            return Err(format!(
                "unsupported update supervisor plan version: {}",
                self.version
            ));
        }
        for (field, val) in [
            ("startup_timeout_ms", self.startup_timeout_ms),
            ("startup_stability_ms", self.startup_stability_ms),
            ("stop_timeout_ms", self.stop_timeout_ms),
        ] {
            if let Some(ms) = val
                && ms > MAX_SUPERVISOR_TIMEOUT_MS
            {
                return Err(format!(
                    "update supervisor {field} ({ms}ms) exceeds maximum allowed ({MAX_SUPERVISOR_TIMEOUT_MS}ms)"
                ));
            }
        }
        reject_symlink_and_require_regular_file(&self.target, "target executable")?;
        reject_symlink_and_require_regular_file(&self.previous, "previous backup executable")?;

        let target_canon = canonical_executable(&self.target)
            .map_err(|e| format!("target executable invalid: {e}"))?;
        let previous_canon = canonical_executable(&self.previous)
            .map_err(|e| format!("previous backup executable invalid: {e}"))?;
        let expected_canon = canonical_executable(expected_target_exe)
            .map_err(|e| format!("current executable invalid: {e}"))?;
        if target_canon != expected_canon {
            return Err(
                "invalid updater-owned executable path: target does not match running executable"
                    .to_owned(),
            );
        }
        if target_canon == previous_canon {
            return Err(
                "invalid updater-owned executable paths: target equals previous".to_owned(),
            );
        }
        let target_parent = target_canon
            .parent()
            .ok_or_else(|| "target executable has no parent directory".to_owned())?;
        let previous_parent = previous_canon
            .parent()
            .ok_or_else(|| "previous backup has no parent directory".to_owned())?;
        let prev_name = previous_canon
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "invalid previous backup filename".to_owned())?;
        let Some(hex_suffix) = prev_name
            .strip_prefix(".noxa-previous-")
            .and_then(|s| s.strip_suffix(".exe"))
        else {
            return Err("invalid updater-owned backup path".to_owned());
        };
        if target_parent != previous_parent
            || hex_suffix.is_empty()
            || !hex_suffix.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("invalid updater-owned backup path".to_owned());
        }
        self.validate_files(&target_canon, &previous_canon)?;
        Ok((target_canon, previous_canon))
    }

    fn validate_files(&self, target: &Path, previous: &Path) -> Result<(), String> {
        let actual_new = hash_update_executable(target)
            .map_err(|e| format!("hash replacement executable: {e}"))?;
        if actual_new != self.new_hash {
            return Err("verified replacement executable changed".to_owned());
        }
        let actual_old = hash_update_executable(previous)
            .map_err(|e| format!("hash previous executable: {e}"))?;
        if actual_old != self.old_hash {
            return Err("verified previous executable changed".to_owned());
        }
        Ok(())
    }

    fn timing(&self) -> StartupVerificationConfig {
        let mut timing = StartupVerificationConfig::default();
        if let Some(ms) = self.startup_timeout_ms {
            timing.startup_timeout = Duration::from_millis(ms.min(MAX_SUPERVISOR_TIMEOUT_MS));
        }
        if let Some(ms) = self.startup_stability_ms {
            timing.startup_stability = Duration::from_millis(ms.min(MAX_SUPERVISOR_TIMEOUT_MS));
        }
        if let Some(ms) = self.stop_timeout_ms {
            timing.stop_timeout = Duration::from_millis(ms.min(MAX_SUPERVISOR_TIMEOUT_MS));
        }
        timing
    }
}

pub(crate) fn ensure_production_exclusive_rename_supported(
    is_supported: bool,
) -> Result<(), String> {
    if !is_supported {
        return Err("update supervisor rollback is not supported on this platform yet".to_owned());
    }
    Ok(())
}

/// Runs updater supervisor handoff mode (`--noxa-update-supervisor`), reading
/// the bounded [`UpdateSupervisorPlan`] JSON from stdin and supervising the
/// replacement child via [`RecoveryManager::launch_updated_client`].
///
/// The supervisor NEVER confirms the replacement client's readiness itself —
/// only the launched replacement child calls [`StartupConfirmation::confirm`].
pub async fn run_update_supervisor(args: &[String], out: &mut impl Write) -> Result<(), String> {
    // Fail closed before launching an unrecoverable replacement on platforms
    // without an atomic no-replace rename backend (Linux uses renameat2,
    // Windows uses Win32ExclusiveRename MoveFileExW(src, dst, 0)).
    ensure_production_exclusive_rename_supported(cfg!(any(
        target_os = "linux",
        target_os = "windows"
    )))?;
    let log_dir = noxa_client::fs_util::user_config_dir().map(|dir| dir.join("noxa"));
    let _log_guard = log_dir
        .and_then(|dir| DailyLogWriter::new(&dir, "client.log"))
        .ok()
        .map(attach_daily_log_writer);
    let current_exe =
        std::env::current_exe().map_err(|e| format!("locate current executable: {e}"))?;
    let stdin = std::io::stdin();
    let mut handle = stdin.lock();
    let env: Vec<(String, String)> = std::env::vars().collect();
    let result = run_update_supervisor_with(
        args,
        &mut handle,
        &current_exe,
        &env,
        &noxa_client_win32::ForegroundLauncher,
        noxa_client_win32::default_exclusive_rename(),
        out,
    )
    .await;
    if let Err(err) = &result {
        warn!(error = %err, "update supervisor failed");
    }
    result
}

/// Injectable variant of [`run_update_supervisor`] for deterministic lifecycle
/// and rollback testing.
pub async fn run_update_supervisor_with(
    args: &[String],
    input: &mut impl Read,
    expected_target_exe: &Path,
    base_env: &[(String, String)],
    launcher: &dyn ProcessLauncher,
    renamer: Arc<dyn ExclusiveRename>,
    out: &mut impl Write,
) -> Result<(), String> {
    if args.len() != 1 || args[0] != UPDATE_SUPERVISOR_ARGUMENT {
        return Err(format!(
            "invalid update supervisor arguments: expected solely {UPDATE_SUPERVISOR_ARGUMENT}"
        ));
    }

    // Stream-deserialize exactly one JSON object within MAX_SUPERVISOR_PLAN_BYTES
    // so an open parent stdin pipe cannot deadlock waiting for EOF.
    let mut bounded = BoundedPlanReader {
        inner: input,
        read: 0,
        limit: MAX_SUPERVISOR_PLAN_BYTES,
        exceeded: false,
    };
    let mut de = serde_json::Deserializer::from_reader(&mut bounded);
    let plan = match UpdateSupervisorPlan::deserialize(&mut de) {
        Ok(plan) => plan,
        Err(err) => {
            if bounded.exceeded {
                return Err("update supervisor plan exceeds maximum size".to_owned());
            }
            if bounded.read == 0 {
                return Err("read update supervisor plan: empty input".to_owned());
            }
            return Err(format!("parse update supervisor plan: {err}"));
        }
    };

    // Before the acknowledgement: without it the old client keeps running. Held
    // until the outcome is known, so nobody touches the files checked below.
    let _install_lock = lock_install_dir(expected_target_exe, INSTALL_LOCK_TIMEOUT).await?;
    let (target_canon, previous_canon) = plan.validate(expected_target_exe)?;
    // The old client renamed its running image to the backup, so its process
    // must report that path. Opened before the acknowledgement below, while the
    // old client certainly still runs.
    let parent = plan
        .parent
        .map(|identity| WatchedProcess::open(identity, &previous_canon))
        .transpose()?;

    if !plan.armed_address.is_empty() || !plan.armed_nonce.is_empty() {
        confirm_update_readiness(
            &plan.armed_address,
            &plan.armed_nonce,
            u64::from(std::process::id()),
        )
        .await
        .map_err(|e| format!("confirm update supervisor armed state: {e}"))?;
    }

    if let Some(parent) = parent {
        let exited = tokio::task::spawn_blocking(move || parent.wait(SUPERVISOR_HANDOFF_TIMEOUT))
            .await
            .map_err(|e| format!("wait for the previous client: {e}"))??;
        if !exited {
            return Err("the previous client did not close; its executable is retained".to_owned());
        }
        plan.validate_files(&target_canon, &previous_canon)?;
    }
    let recovery = RecoveryManager::new().with_exclusive_rename(renamer);
    recovery.set_pending_for_test(Some(AppliedClientUpdate {
        target: target_canon.clone(),
        previous: previous_canon,
        old_hash: plan.old_hash,
        new_hash: plan.new_hash,
        handoff: false,
        // This process runs from that image, and a restored Go client reads it to
        // identify its parent.
        retain_failed_image: true,
    }));

    let timing = plan.timing();
    match recovery
        .launch_updated_client(&target_canon, base_env, launcher, timing)
        .await
    {
        Ok(()) => {
            info!(target = %target_canon.display(), "update supervisor: replacement client ready and stable");
            writeln!(
                out,
                "noxa-client update supervisor: replacement ready and stable"
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        }
        Err(err @ UpdaterError::Restored { .. }) => {
            warn!(error = %err, "update supervisor: replacement rolled back, relaunching restored binary");
            match launch_restored_client(
                &target_canon,
                plan.old_hash,
                base_env,
                launcher,
                timing,
                SUPERVISOR_HANDOFF_TIMEOUT,
            )
            .await
            {
                Ok(()) => Err(format!(
                    "update supervisor failed: {err}; original app relaunched and confirmed ready"
                )),
                Err(restore_err) => Err(format!(
                    "update supervisor failed: {err}; restored app could not start: {restore_err}"
                )),
            }
        }
        Err(err) => {
            warn!(error = %err, "update supervisor: replacement startup failed");
            Err(format!("update supervisor failed: {err}"))
        }
    }
}

async fn lock_install_dir(target: &Path, timeout: Duration) -> Result<std::fs::File, String> {
    let dir = target
        .parent()
        .ok_or("update target has no parent directory")?;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let reason = match try_lock_target_install(dir) {
            Ok(Some(lock)) => return Ok(lock),
            Ok(None) => "another update is in progress".to_owned(),
            Err(err) => err.to_string(),
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("lock the install folder: {reason}"));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Starts the restored client, up to six times with growing pauses: the failed
/// one may still hold its data for a moment.
async fn launch_restored_client(
    target_canon: &Path,
    expected_old_hash: [u8; 32],
    base_env: &[(String, String)],
    launcher: &dyn ProcessLauncher,
    timing: StartupVerificationConfig,
    budget: Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + budget;
    let mut attempt = 0;
    loop {
        let actual = hash_update_executable(target_canon)
            .map_err(|e| format!("verify restored executable hash: {e}"))?;
        if actual != expected_old_hash {
            return Err("restored executable hash mismatch".to_owned());
        }
        attempt += 1;
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let timing = StartupVerificationConfig {
            startup_timeout: timing.startup_timeout.min(left),
            ..timing
        };
        let err = match launch_restored_attempt(target_canon, base_env, launcher, timing).await {
            Ok(()) => return Ok(()),
            // Never start a second client beside one that still runs.
            Err(RestoredStartError::StillRunning(err)) => return Err(err),
            Err(RestoredStartError::Stopped(err)) => err,
        };
        warn!(attempt, error = %err, "update supervisor: restored client did not start");
        let pause = Duration::from_secs(1 << (attempt - 1));
        if attempt == RESTORED_START_ATTEMPTS || tokio::time::Instant::now() + pause >= deadline {
            return Err(format!("{err} (after {attempt} attempts)"));
        }
        tokio::time::sleep(pause).await;
    }
}

enum RestoredStartError {
    Stopped(String),
    StillRunning(String),
}

async fn launch_restored_attempt(
    target_canon: &Path,
    base_env: &[(String, String)],
    launcher: &dyn ProcessLauncher,
    timing: StartupVerificationConfig,
) -> Result<(), RestoredStartError> {
    let readiness = UpdateReadiness::bind().await.map_err(|e| {
        RestoredStartError::Stopped(format!("bind restored readiness listener: {e}"))
    })?;
    let restored_env =
        restored_child_environment(base_env, &readiness.address(), readiness.nonce());
    let mut child = launcher
        .spawn(target_canon, &restored_env)
        .map_err(|e| RestoredStartError::Stopped(format!("spawn restored executable: {e}")))?;
    let child_pid = child.pid();
    let cancel = CancelToken::with_timeout(timing.startup_timeout);
    let wait_res = tokio::select! {
        res = readiness.wait(&cancel, child_pid) => {
            res.map_err(|e| format!("restored app did not confirm startup: {e}"))
        }
        status = child.wait() => {
            match status {
                Ok(code) => {
                    return Err(RestoredStartError::Stopped(format!(
                        "restored app exited before startup completed (status {code})"
                    )));
                }
                Err(e) => Err(format!("restored app wait failed: {e}")),
            }
        }
    };
    let Err(err) = wait_res else {
        return Ok(());
    };
    cancel.cancel();
    match stop_updated_client(&mut *child, timing.stop_timeout).await {
        Ok(()) => Err(RestoredStartError::Stopped(err)),
        Err(stop_err) => Err(RestoredStartError::StillRunning(format!(
            "{err}; could not stop it: {stop_err}"
        ))),
    }
}

/// Prepared host startup resources shared between native `eframe` and headless runs.
pub struct PreparedClientSession {
    pub data_dir: PathBuf,
    pub single_instance_acquired: bool,
    pub start_hidden: bool,
    pub bridge: Option<ClientUiBridge>,
    /// Deferred post-update readiness handshake for native `eframe` mode;
    /// confirmed only after the first successful GPU frame render.
    pub pending_startup_confirmation: Option<StartupConfirmation>,
    _single_instance_guard: ClaimSlot,
    _log_guard: Option<DailyLogGuard>,
}

/// Prepares data directory, rotating `client.log`, single-instance lock,
/// settings, TOFU pins, `IdentityManager`, real E2EE/Ratchet hooks, updater,
/// audio cues, `ClientUiBridge`, and post-update readiness confirmation.
pub async fn prepare_client_session<F>(
    cfg: &ClientLaunchConfig,
    host: Arc<dyn DesktopWindowHost>,
    audio_playback: Arc<dyn AudioPlaybackBackend>,
    getenv: F,
) -> Result<PreparedClientSession, String>
where
    F: Fn(&str) -> Option<String>,
{
    let confirmation = StartupConfirmation::from_env(&getenv);
    let started_after_update = confirmation.started_after_update(false);

    let (data_dir, single_instance_enabled, start_hidden, log_writer) =
        if let Some(ref explicit_dir) = cfg.data_dir {
            if matches!(
                detect_startup_mode(&cfg.raw_args),
                StartupMode::UpdateSupervisor { .. }
            ) {
                return Err(
                    "update supervisor mode must be dispatched before run_client_app".to_owned(),
                );
            }
            std::fs::create_dir_all(explicit_dir)
                .map_err(|e| format!("create data dir {}: {e}", explicit_dir.display()))?;
            let launch = capture_launch(&cfg.raw_args, started_after_update, false, &getenv);
            let window = build_window_launch_options(&launch, false, cfg!(target_os = "windows"));
            let writer = DailyLogWriter::new(explicit_dir, "client.log").ok();
            (
                explicit_dir.clone(),
                launch.single_instance_enabled,
                window.start_hidden,
                writer,
            )
        } else {
            let mut startup_req = StartupRequest::for_host();
            startup_req.args = cfg.raw_args.clone();
            startup_req.config_root = None;
            startup_req.started_after_update = started_after_update;

            let plan = prepare_startup(startup_req, &getenv)?;
            if matches!(plan.mode, StartupMode::UpdateSupervisor { .. }) {
                return Err(
                    "update supervisor mode must be dispatched before run_client_app".to_owned(),
                );
            }
            let data_dir = match plan.config_dir {
                Some(dir) => dir,
                None => cfg.resolved_data_dir()?,
            };
            std::fs::create_dir_all(&data_dir)
                .map_err(|e| format!("create data dir {}: {e}", data_dir.display()))?;
            (
                data_dir,
                plan.launch.single_instance_enabled,
                plan.window.start_hidden,
                plan.log_writer,
            )
        };

    let log_guard = log_writer.map(attach_daily_log_writer);
    if cfg.arguments_ignored {
        // Not the arguments themselves: a link can carry an invitation secret.
        warn!("ignored a start argument that is not a valid link or option");
    }

    let single_instance_guard = ClaimSlot::default();
    let not_started = |log_guard| PreparedClientSession {
        data_dir: data_dir.clone(),
        single_instance_acquired: false,
        start_hidden,
        bridge: None,
        pending_startup_confirmation: None,
        _single_instance_guard: ClaimSlot::default(),
        _log_guard: log_guard,
    };
    if decline_incoming_handover(&getenv, u64::from(std::process::id())).await {
        info!("declined the live handover; the previous version restarts into this one");
        return Ok(not_started(log_guard));
    }

    let lock_path = data_dir.join("noxa-client.lock");
    let instance = instance_id(cfg.data_dir.as_deref());
    let launch_inbox = Arc::new(LaunchInbox::default());
    if single_instance_enabled {
        let Some(claim) = try_claim(&lock_path, &instance, &launch_inbox)? else {
            warn!(path = %lock_path.display(), "another noxa-client instance is running");
            let launch = SecondInstanceData {
                args: cfg.raw_args.clone(),
                working_directory: std::env::current_dir()
                    .map(|dir| dir.display().to_string())
                    .unwrap_or_default(),
            };
            if !InstanceLink::notify_first(&instance, &launch) {
                warn!("the running client did not take over this start");
            }
            return Ok(not_started(log_guard));
        };
        *single_instance_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(claim);
    }
    let single_instance_acquired = single_instance_enabled;

    if cfg.headless {
        info!(
            data_dir = %data_dir.display(),
            single_instance_acquired,
            max_frames = cfg.max_frames,
            "starting noxa-client headless host"
        );
    } else {
        info!(
            data_dir = %data_dir.display(),
            single_instance_acquired,
            "starting noxa-client native eframe host"
        );
    }

    if start_hidden && cfg.headless {
        host.hide_to_tray();
    }

    let settings_path = data_dir.join("settings.json");
    let settings = load_settings_at(&settings_path);
    let known_servers = Arc::new(KnownServers::load_at(data_dir.join("known_servers.json")));
    let key_protector = noxa_client_win32::default_key_protector();
    let identity_manager = IdentityManager::new(
        &data_dir,
        settings.active_identity.clone(),
        settings.identity_key_protection.clone(),
        Some(Arc::clone(&key_protector)),
    );
    let e2ee_hooks = HostE2eeHooks::new_with_key_protector(
        &data_dir,
        identity_manager.deletion_fence(),
        Arc::clone(&key_protector),
    );
    let login_password_store =
        LoginPasswordStore::new(data_dir.join("login-passwords"), Arc::clone(&key_protector));

    let updater = Some(Arc::new(
        UpdaterEngine::new(UpdaterConfig::default())
            .with_exclusive_rename(noxa_client_win32::default_exclusive_rename())
            .with_launcher(Arc::new(noxa_client_win32::ForegroundLauncher))
            .with_window_backend(Arc::new(noxa_client_win32::Win32WindowPlacement)),
    ));

    let audio_cues = AudioCueResolver::discover(cfg.assets_dir.as_deref());

    let mut bridge_cfg = BridgeConfig::with_host(Arc::clone(&host)).with_e2ee_hooks(e2ee_hooks);
    bridge_cfg.app_config.settings = settings.clone();
    bridge_cfg.app_config.settings_path = Some(settings_path);
    bridge_cfg.app_config.config_dir = Some(data_dir.clone());
    bridge_cfg.app_config.known_servers = Some(known_servers);
    bridge_cfg.app_config.identity_manager = Some(identity_manager);
    bridge_cfg.app_config.quic_dialer = Some(Arc::new(QuinnQuicDialer::new()));
    bridge_cfg.app_config.srv_lookup = Some(noxa_client_win32::default_srv_lookup());
    bridge_cfg.audio_cues = audio_cues;
    bridge_cfg.audio_playback = audio_playback;
    bridge_cfg.updater = updater.clone();
    bridge_cfg.launch_inbox = Some(Arc::clone(&launch_inbox));
    bridge_cfg.update_launch_envelope =
        getenv(noxa_client_updater::UPDATE_RECONNECT_ENV).filter(|_| started_after_update);
    noxa_client_win32::console::forget_env(noxa_client_updater::UPDATE_RECONNECT_ENV);
    bridge_cfg.update_restored = confirmation.update_restored();
    bridge_cfg.launch_hidden = start_hidden;
    bridge_cfg.initial_server_addr = cfg.initial_server_addr().map(str::to_owned);
    bridge_cfg.deep_link_url = cfg.protocol_url.as_ref().map(|u| u.raw.clone());
    bridge_cfg.login_password_store = Some(login_password_store);

    if !cfg.headless {
        let platform = noxa_client_win32::build_platform_backends(None);
        if cfg.data_dir.is_none()
            && let Ok(exe) = std::env::current_exe().map(|exe| plain_windows_path(&exe))
            && let Some(exe_str) = exe.to_str()
        {
            let _ = platform
                .desktop_integration
                .register_desktop_integration(exe_str);
        }
        bridge_cfg.file_dialogs = Some(Arc::new(noxa_client_win32::SystemFileDialogs));
        bridge_cfg.taskbar_backend = Some(platform.taskbar_backend);
        bridge_cfg.hotkeys_backend = Some(platform.hotkey_backend);
        bridge_cfg.desktop_integration = Some(platform.desktop_integration);
        bridge_cfg.display_power = Some(Arc::new(DisplayCapturePower::new(
            platform.display_power_backend,
        )));
        bridge_cfg.priority_boost =
            Some(Arc::new(CaptureBoost::new(platform.priority_boost_backend)));
        bridge_cfg.cpu_sampler = Some(Arc::new(CpuSampler::new(platform.cpu_backend)));
        bridge_cfg.balloon_notifier =
            Some(Arc::new(BalloonNotifier::new(platform.balloon_backend)));
        bridge_cfg.gaming_overlay = Some(Arc::new(GamingOverlayController::new(
            platform.gaming_overlay_backend,
        )));
        bridge_cfg.toast_backend = Some(platform.toast_backend);
        bridge_cfg.native_capture_backend = Some(platform.native_capture_backend);
        if noxa_client_win32::has_os_tray() {
            bridge_cfg.os_tray_factory =
                Some(Box::new(
                    |callbacks| match noxa_client_win32::Win32TrayBackend::new(callbacks) {
                        Ok(tray) => Some(tray as Arc<dyn TrayBackend>),
                        Err(err) => {
                            warn!(error = %err, "failed to initialize native OS tray backend");
                            None
                        }
                    },
                ));
        }
    }

    if !single_instance_enabled && let Some(updater) = &updater {
        // The previous version still runs: no connection until its data is free.
        updater.transition().set_startup_pending(true);
        let updater = Arc::clone(updater);
        let host = Arc::clone(&host);
        let slot = Arc::clone(&single_instance_guard);
        let inbox = Arc::clone(&launch_inbox);
        tokio::spawn(async move {
            adopt_when_free(
                &lock_path,
                &instance,
                &inbox,
                &slot,
                PREVIOUS_VERSION_TIMEOUT,
                || updater.transition().set_startup_pending(false),
                || host.close(),
            )
            .await;
        });
    }
    if cfg.data_dir.is_none()
        && let Some(updater) = updater
    {
        tokio::spawn(sweep_update_leftovers(updater));
    }

    let mut bridge = ClientUiBridge::new(bridge_cfg);
    bridge.keep_session_across_updates(key_protector);
    if !cfg.headless
        && cfg.data_dir.is_none()
        && let Ok(exe) = std::env::current_exe().map(|exe| plain_windows_path(&exe))
        && let Some(exe_str) = exe.to_str()
    {
        // Windows answers slowly; the first window must not wait for it.
        let toasts = Arc::clone(bridge.toasts());
        let (exe, icon) = (exe_str.to_owned(), notification_icon(&data_dir));
        std::thread::spawn(move || toasts.init(&exe, &icon));
    }
    if !cfg.headless {
        let check_connections = connection_checker(Arc::clone(bridge.app()));
        let wake_voice = bridge.voice_waker();
        watch_wake_up(move || {
            check_connections();
            wake_voice();
        });
    }
    let _ = host.set_opacity(settings.window_opacity);
    host.set_always_on_top(settings.always_on_top);

    let pending_startup_confirmation = if started_after_update {
        if cfg.headless {
            confirmation
                .confirm(u64::from(std::process::id()))
                .await
                .map_err(|e| format!("confirm post-update startup readiness: {e}"))?;
            info!("confirmed post-update startup readiness with parent updater");
            None
        } else {
            // Defer confirmation in native eframe mode until the first GPU
            // frame renders successfully so GPU/window init failures still
            // trigger updater rollback.
            Some(confirmation)
        }
    } else {
        None
    };

    Ok(PreparedClientSession {
        data_dir,
        single_instance_acquired,
        start_hidden,
        bridge: Some(bridge),
        pending_startup_confirmation,
        _single_instance_guard: single_instance_guard,
        _log_guard: log_guard,
    })
}

/// Runs the native `eframe 0.38.1` (`glow`) GPU desktop window host
/// synchronously on the OS main thread (outside any Tokio runtime).
pub fn run_native_client_app(cfg: &ClientLaunchConfig) -> Result<ClientRunOutcome, String> {
    let playback =
        default_native_audio_playback(AudioCueResolver::discover(cfg.assets_dir.as_deref()));
    run_native_client_app_with(cfg, playback, |k| std::env::var(k).ok())
}

/// Injectable variant of [`run_native_client_app`] forwarding custom
/// [`AudioPlaybackBackend`] and environment lookup dependencies into the
/// native host session.
pub fn run_native_client_app_with<F>(
    cfg: &ClientLaunchConfig,
    audio_playback: Arc<dyn AudioPlaybackBackend>,
    getenv: F,
) -> Result<ClientRunOutcome, String>
where
    F: Fn(&str) -> Option<String>,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err(
            "run_native_client_app must be called synchronously on the OS main thread outside a Tokio runtime"
                .to_owned(),
        );
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("initialize async runtime for native window host: {e}"))?;
    run_native_client_app_on_runtime(cfg, &runtime, audio_playback, getenv)
}

/// Runs the native `eframe 0.38.1` GPU desktop window host synchronously on
/// the OS main thread using a caller-owned multi-threaded `tokio::runtime::Runtime`
/// for session preparation and background tasks.
pub fn run_native_client_app_on_runtime<F>(
    cfg: &ClientLaunchConfig,
    runtime: &tokio::runtime::Runtime,
    audio_playback: Arc<dyn AudioPlaybackBackend>,
    getenv: F,
) -> Result<ClientRunOutcome, String>
where
    F: Fn(&str) -> Option<String>,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err(
            "run_native_client_app_on_runtime must not be called from inside an active Tokio runtime context"
                .to_owned(),
        );
    }
    // Start with `has_os_tray = false` and only enable hide-to-tray (`Visible(false)`)
    // after `prepare_client_session` confirms the native OS tray backend initialized.
    let host = Arc::new(
        EframeWindowHost::new(WINDOW_TITLE)
            .with_window_control(noxa_client_win32::default_window_control_backend()),
    );
    let update_window = getenv(noxa_client_updater::UPDATE_WINDOW_ENV);
    let session = runtime.block_on(prepare_client_session(
        cfg,
        Arc::clone(&host) as Arc<dyn DesktopWindowHost>,
        audio_playback,
        getenv,
    ))?;

    let PreparedClientSession {
        data_dir,
        single_instance_acquired,
        start_hidden,
        bridge,
        pending_startup_confirmation,
        _single_instance_guard,
        _log_guard,
    } = session;

    let Some(mut bridge) = bridge else {
        return Ok(ClientRunOutcome {
            data_dir,
            single_instance_acquired,
            summary: HeadlessRunSummary {
                frames_rendered: 0,
                total_events_drained: 0,
                total_actions_dispatched: 0,
                close_requested: false,
            },
        });
    };

    bridge.report_last_crash();
    install_crash_hook(data_dir.clone());

    if pending_startup_confirmation.is_none() {
        let _guard = runtime.enter();
        bridge.trigger_startup_update_check();
    }

    host.set_update_window(WindowHandoff::new(
        update_window,
        pending_startup_confirmation.is_some(),
    ));

    let os_tray_active = bridge.has_os_tray();
    host.set_os_tray(os_tray_active);
    if start_hidden && os_tray_active {
        host.hide_to_tray();
    }

    let rt_handle = runtime.handle().clone();
    let on_first_frame: Option<Box<dyn FnOnce() + Send>> =
        pending_startup_confirmation.map(|confirmation| {
            let rt = rt_handle.clone();
            Box::new(move || {
                rt.spawn(async move {
                    match confirmation.confirm(u64::from(std::process::id())).await {
                        Ok(()) => {
                            info!(
                                "confirmed post-update startup readiness with parent updater after first frame"
                            );
                        }
                        Err(err) => {
                            warn!(
                                error = %err,
                                "failed to confirm post-update startup readiness after first frame"
                            );
                        }
                    }
                });
            }) as Box<dyn FnOnce() + Send>
        });

    let title = host.title().to_owned();
    let summary = run_eframe_host_with_ready_hook(
        &title,
        start_hidden,
        host,
        bridge,
        rt_handle,
        on_first_frame,
    )?;
    info!(
        frames = summary.frames_rendered,
        events = summary.total_events_drained,
        "noxa-client native host shutdown complete"
    );
    drop(_log_guard);
    drop(_single_instance_guard);

    Ok(ClientRunOutcome {
        data_dir,
        single_instance_acquired,
        summary,
    })
}

/// Runs the complete desktop client lifecycle:
/// - Default (`!cfg.headless`): launches the native `eframe 0.38.1` GPU window host.
/// - `--headless`: runs the deterministic software `egui::Context` [`HeadlessWindowHost`].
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
    run_client_app_with_env(cfg, host, audio_playback, |k| std::env::var(k).ok()).await
}

/// Same as [`run_client_app_with_playback`] with an injectable environment
/// lookup closure (useful for deterministic single-instance / updater-env tests).
pub async fn run_client_app_with_env<F>(
    cfg: &ClientLaunchConfig,
    host: Arc<HeadlessWindowHost>,
    audio_playback: Arc<dyn AudioPlaybackBackend>,
    getenv: F,
) -> Result<ClientRunOutcome, String>
where
    F: Fn(&str) -> Option<String>,
{
    if !cfg.headless {
        return Err(
            "native GPU window mode cannot run inside async run_client_app_with_env; invoke run_native_client_app / run_native_client_app_with on the OS main thread or pass --headless"
                .to_owned(),
        );
    }

    let session = prepare_client_session(
        cfg,
        Arc::clone(&host) as Arc<dyn DesktopWindowHost>,
        audio_playback,
        getenv,
    )
    .await?;

    let PreparedClientSession {
        data_dir,
        single_instance_acquired,
        bridge,
        _single_instance_guard,
        _log_guard,
        ..
    } = session;

    let Some(mut bridge) = bridge else {
        return Ok(ClientRunOutcome {
            data_dir,
            single_instance_acquired,
            summary: HeadlessRunSummary {
                frames_rendered: 0,
                total_events_drained: 0,
                total_actions_dispatched: 0,
                close_requested: false,
            },
        });
    };

    let max_frames = cfg.max_frames;
    let ctrl_c_task = if max_frames == 0 {
        let host_for_sig = Arc::clone(&host);
        Some(tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                host_for_sig.close();
            }
        }))
    } else {
        None
    };

    let summary = host
        .run_headless_loop(&mut bridge, max_frames, Duration::from_millis(16))
        .await;

    if let Some(task) = ctrl_c_task {
        task.abort();
    }

    bridge.shutdown().await;
    info!(
        frames = summary.frames_rendered,
        events = summary.total_events_drained,
        "noxa-client headless host shutdown complete"
    );
    drop(_log_guard);
    drop(_single_instance_guard);

    Ok(ClientRunOutcome {
        data_dir,
        single_instance_acquired,
        summary,
    })
}

struct DailyLogTracingHub {
    next_span_id: AtomicU64,
    next_writer_id: AtomicU64,
    writers: Mutex<Vec<(u64, Arc<DailyLogWriter>)>>,
}

impl DailyLogTracingHub {
    fn new() -> Self {
        Self {
            next_span_id: AtomicU64::new(1),
            next_writer_id: AtomicU64::new(1),
            writers: Mutex::new(Vec::new()),
        }
    }

    fn register(&self, writer: Arc<DailyLogWriter>) -> u64 {
        let id = self.next_writer_id.fetch_add(1, Ordering::Relaxed);
        self.writers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, writer));
        id
    }

    fn unregister(&self, id: u64) -> Option<Arc<DailyLogWriter>> {
        let mut guard = self.writers.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .position(|(wid, _)| *wid == id)
            .map(|idx| guard.remove(idx).1)
    }

    fn snapshot_writers(&self) -> Vec<Arc<DailyLogWriter>> {
        self.writers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(_, w)| Arc::clone(w))
            .collect()
    }
}

struct DailyLogSubscriber(&'static DailyLogTracingHub);

struct DailyLogVisitor {
    message: String,
    fields: String,
}

impl tracing::field::Visit for DailyLogVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            let _ = write!(self.fields, " {}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            let _ = write!(self.fields, " {}={value}", field.name());
        }
    }
}

/// Calls `on_wake_up` each time the computer wakes up from sleep. It runs on a
/// system thread and must return quickly.
fn watch_wake_up(on_wake_up: impl Fn() + Send + Sync + 'static) {
    let watch = noxa_client_win32::PowerWatch::start(move |event| {
        if event == noxa_client::desktop::PBT_APMRESUMEAUTOMATIC {
            on_wake_up();
        }
    });
    match watch {
        // It is needed as long as the process runs.
        Ok(watch) => {
            let _ = Box::leak(Box::new(watch));
        }
        Err(error) if cfg!(target_os = "windows") => warn!(%error, "no wake-up watch"),
        Err(_) => {}
    }
}

/// After sleep the connections are often dead without anyone noticing: this
/// checks all of them, so that a dead one reconnects within seconds.
fn connection_checker(app: Arc<noxa_client::app::App>) -> impl Fn() + Send + Sync + 'static {
    let runtime = tokio::runtime::Handle::current();
    move || {
        info!("the computer woke up, checking the connections");
        let connections = app.all_tab_managers();
        runtime.spawn(async move { probe_connections(&connections).await });
    }
}

impl tracing::Subscriber for DailyLogSubscriber {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.level() <= &tracing::Level::INFO
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let raw = self.0.next_span_id.fetch_add(1, Ordering::Relaxed).max(1);
        tracing::span::Id::from_u64(raw)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let writers = self.0.snapshot_writers();
        if writers.is_empty() {
            return;
        }
        let meta = event.metadata();
        let mut visitor = DailyLogVisitor {
            message: String::new(),
            fields: String::new(),
        };
        event.record(&mut visitor);
        let mut line = String::with_capacity(64 + visitor.message.len() + visitor.fields.len());
        let _ = writeln!(
            line,
            "{} [{}] {}: {}{}",
            log_time(time::OffsetDateTime::now_utc()),
            meta.level(),
            meta.target(),
            visitor.message,
            visitor.fields
        );
        for writer in writers {
            let mut w = &*writer;
            let _ = w.write_all(line.as_bytes());
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// Writes the picture that Windows shows next to our notifications. It is
/// rewritten on every start, so an update replaces it.
fn notification_icon(data_dir: &Path) -> String {
    let path = data_dir.join("notification-icon.png");
    match std::fs::write(&path, noxa_client::desktop::EMBEDDED_TRAY_ICON_192_PNG) {
        Ok(()) => path.to_string_lossy().into_owned(),
        // Windows then shows its default picture.
        Err(_) => String::new(),
    }
}

/// UTC, in the form of the previous client (`log.LstdFlags|Lmicroseconds|LUTC`).
fn log_time(now: time::OffsetDateTime) -> String {
    format!(
        "{:04}/{:02}/{:02} {:02}:{:02}:{:02}.{:06}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        now.microsecond()
    )
}

/// Records every panic in `crash.log` for [`ClientUiBridge::report_last_crash`].
fn install_crash_hook(dir: PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Never through `tracing`: the panicking thread may hold the log's lock.
        let thread = std::thread::current();
        let _ = noxa_client::app::write_crash_log(
            &dir,
            thread.name().unwrap_or("unnamed"),
            &info.to_string(),
        );
        previous(info);
    }));
}

struct DailyLogGuard {
    hub: &'static DailyLogTracingHub,
    id: u64,
}

impl Drop for DailyLogGuard {
    fn drop(&mut self) {
        if let Some(writer) = self.hub.unregister(self.id) {
            let _ = writer.close();
        }
    }
}

fn attach_daily_log_writer(writer: DailyLogWriter) -> DailyLogGuard {
    static HUB: OnceLock<DailyLogTracingHub> = OnceLock::new();
    let hub = HUB.get_or_init(DailyLogTracingHub::new);
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        let _ = tracing::subscriber::set_global_default(DailyLogSubscriber(hub));
    });
    let id = hub.register(Arc::new(writer));
    DailyLogGuard { hub, id }
}

fn redact_action_for_report(action: &UiAction) -> UiAction {
    match action {
        UiAction::ConnectSubmit {
            addr,
            nickname,
            display_name,
            password: _,
            server_password: _,
            remember_password,
            guest_mode,
        } => UiAction::ConnectSubmit {
            addr: addr.clone(),
            nickname: nickname.clone(),
            display_name: display_name.clone(),
            password: String::new(),
            server_password: String::new(),
            remember_password: *remember_password,
            guest_mode: *guest_mode,
        },
        other => other.clone(),
    }
}

/// Top-level CLI dispatcher invoked by `src/main.rs` and CLI integration tests.
pub async fn dispatch_cli<S: AsRef<str>>(argv: &[S], out: &mut impl Write) -> Result<(), String> {
    match parse_cli_args(argv)? {
        CliCommand::Version => {
            writeln!(out, "{}", noxa_version::string()).map_err(|e| e.to_string())
        }
        CliCommand::Licenses => {
            let crates = include_str!(concat!(env!("OUT_DIR"), "/crate_notices.txt"));
            write!(out, "{}{crates}", noxa_client::notices::THIRD_PARTY_NOTICES)
                .map_err(|e| e.to_string())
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
            if cfg.headless {
                let host = Arc::new(HeadlessWindowHost::new(WINDOW_TITLE));
                let outcome = run_client_app(&cfg, host).await?;
                writeln!(
                    out,
                    "noxa-client headless run complete: frames={} events={} actions={} data_dir={}",
                    outcome.summary.frames_rendered,
                    outcome.summary.total_events_drained,
                    outcome.summary.total_actions_dispatched,
                    outcome.data_dir.display(),
                )
                .map_err(|e| e.to_string())?;
            } else {
                return Err(
                    "native GPU window mode must be started on the OS main thread via run_native_client_app / run_native_client_app_on_runtime (not async dispatch_cli)"
                        .to_owned(),
                );
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use noxa_client::runtime::{
        ConnConfig, ConnManager, DialedStream, TransportKind, read_frame_async,
    };
    use noxa_netproto::{MSG_PING, MessageType};

    use super::{
        BridgeConfig, ClientUiBridge, DesktopWindowHost, HeadlessWindowHost,
        ensure_production_exclusive_rename_supported,
    };

    #[tokio::test]
    async fn waking_up_checks_every_connection() {
        let app = noxa_client::app::App::new();
        let mut servers = Vec::new();
        for tab in ["a", "b"] {
            let cm = ConnManager::new(ConnConfig {
                heartbeat_interval: Duration::ZERO,
                ..Default::default()
            });
            let (client, server) = tokio::io::duplex(1024);
            cm.attach_stream(DialedStream {
                stream: Box::new(client),
                transport: TransportKind::TcpTls,
                remote_addr: None,
            });
            app.register_tab_with_cm(cm, tab, "me", "", false);
            servers.push(server);
        }
        super::connection_checker(app)();
        for server in &mut servers {
            let ping = tokio::time::timeout(Duration::from_secs(5), read_frame_async(server));
            let ping = ping.await.expect("a ping on every connection").unwrap();
            assert_eq!(MessageType(ping.msg_type), MSG_PING);
        }
    }

    #[test]
    fn production_exclusive_rename_fails_closed_on_non_linux() {
        assert!(ensure_production_exclusive_rename_supported(true).is_ok());
        let err = ensure_production_exclusive_rename_supported(false)
            .expect_err("non-Linux production supervisor must fail closed");
        assert!(
            err.contains("not supported on this platform"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn log_lines_start_with_a_sortable_time() {
        let at = time::OffsetDateTime::from_unix_timestamp(1_798_702_383).unwrap()
            + time::Duration::microseconds(42);
        assert_eq!(super::log_time(at), "2026/12/31 07:33:03.000042");
    }

    #[test]
    fn a_panic_is_recorded_and_reported_once() {
        let dir = std::env::temp_dir().join(format!("noxa-crash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        super::install_crash_hook(dir.clone());
        let joined = std::thread::Builder::new()
            .name("noxa-crash-test".to_owned())
            .spawn(|| panic!("broken https://chat.example.test/app?token=opaque_secret_value"))
            .unwrap()
            .join();
        // It also gets the panics of other tests in this process.
        let _ = std::panic::take_hook();
        assert!(joined.is_err());

        let mut cfg = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
        cfg.app_config.config_dir = Some(dir.clone());
        let mut bridge = ClientUiBridge::new(cfg);
        let log = std::fs::read_to_string(dir.join("crash.log")).unwrap();
        assert!(log.contains("panic in noxa-crash-test: "), "{log}");
        assert!(log.contains("host.rs"), "{log}");
        assert!(!log.contains("opaque_secret_value"), "{log}");
        let toasts = |bridge: &ClientUiBridge| bridge.ui_state().toasts.len();
        let before = toasts(&bridge);
        bridge.report_last_crash();
        assert_eq!(toasts(&bridge), before + 1);
        bridge.report_last_crash();
        assert_eq!(toasts(&bridge), before + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct SilentClient;

    impl noxa_client_updater::ChildProcess for SilentClient {
        fn pid(&self) -> u64 {
            1
        }
        fn wait<'a>(
            &'a mut self,
        ) -> std::pin::Pin<Box<dyn Future<Output = std::io::Result<i32>> + Send + 'a>> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(3)).await;
                Ok(1)
            })
        }
        fn kill<'a>(
            &'a mut self,
        ) -> std::pin::Pin<Box<dyn Future<Output = std::io::Result<()>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct SilentLauncher;

    impl noxa_client_updater::ProcessLauncher for SilentLauncher {
        fn spawn(
            &self,
            _exe: &std::path::Path,
            _env: &[(String, String)],
        ) -> Result<Box<dyn noxa_client_updater::ChildProcess>, noxa_client_updater::Error>
        {
            Ok(Box::new(SilentClient))
        }
    }

    #[tokio::test]
    async fn one_silent_restored_client_cannot_use_more_than_the_whole_budget() {
        let exe = std::env::temp_dir().join(format!("noxa-budget-{}", std::process::id()));
        std::fs::write(&exe, b"old").unwrap();
        let hash = noxa_client_updater::hash_update_executable(&exe).unwrap();
        let timing = noxa_client_updater::StartupVerificationConfig {
            startup_timeout: Duration::from_secs(600),
            startup_stability: Duration::ZERO,
            stop_timeout: Duration::from_secs(5),
        };
        let err = super::launch_restored_client(
            &exe,
            hash,
            &[],
            &SilentLauncher,
            timing,
            Duration::from_millis(300),
        )
        .await
        .unwrap_err();
        std::fs::remove_file(&exe).unwrap();
        // Without the limit the client ends by itself first.
        assert!(err.contains("did not confirm startup"), "{err}");
    }

    #[test]
    fn bridge_wires_default_native_capture_backend() {
        let host: Arc<dyn DesktopWindowHost> = Arc::new(HeadlessWindowHost::default());
        let mut cfg = BridgeConfig::with_host(host);
        cfg.native_capture_backend = Some(noxa_client_win32::default_native_capture_backend());
        let bridge = ClientUiBridge::new(cfg);
        assert_eq!(
            bridge.native_capture().supported(),
            cfg!(target_os = "windows")
        );
    }
}
