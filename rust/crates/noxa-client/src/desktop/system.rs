//! Desktop integration, window controls, CPU sampling, display-capture power
//! leases, process priority boost, Mark-of-the-Web (MOTW), local folder
//! opening, and single-instance coordination.
//!
//! Port of:
//! - `client/desktop_integration.go`, `desktop_other.go`, `desktop_windows.go`
//! - `client/cpu_other.go`, `cpu_windows.go`
//! - `client/display_capture_power.go`, `display_capture_power_other.go`,
//!   `display_capture_power_windows.go`
//! - `client/flash.go`, `flash_stub.go`, `flash_windows.go`
//! - `client/motw_other.go`, `motw_windows.go`
//! - `client/opacity_other.go`, `opacity_windows.go`, `opacity_windows_32.go`
//! - `client/open_folder_other.go`, `open_folder_windows.go`
//! - `client/priority_boost.go`, `priority_boost_other.go`, `priority_boost_windows.go`
//! - `client/single_instance_windows.go`

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
#[cfg(target_os = "windows")]
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

// ---------------------------------------------------------------------------
// Desktop integration & single-instance constants
// ---------------------------------------------------------------------------

pub const AUTOSTART_RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const AUTOSTART_VALUE_NAME: &str = "noXa";
pub const MINIMIZED_ARGUMENT: &str = "--minimized";
pub const DEEP_LINK_SCHEME: &str = "noxa://";
pub const DEEP_LINK_MAX_LENGTH: usize = 512;
pub const DEEP_LINK_EVENT: &str = "deep_link";
pub const SINGLE_INSTANCE_ID: &str = "noxa-desktop-8f3c2a61";
pub const PROTOCOL_KEY: &str = r"Software\Classes\noxa";
pub const PROTOCOL_COMMAND_KEY: &str = r"Software\Classes\noxa\shell\open\command";
pub const PROTOCOL_DESCRIPTION: &str = "URL:noXa Protocol";

/// Wails `WMCOPYDATA_SINGLE_INSTANCE_DATA`.
pub const SINGLE_INSTANCE_COPY_KIND: usize = 1542;
/// Bounds a forwarded launch payload in UTF-16 code units.
pub const SINGLE_INSTANCE_COPY_MAX: usize = 32 * 1024;
pub const SINGLE_INSTANCE_ADOPT_RETRY: Duration = Duration::from_millis(500);
pub const WAILS_INSTANCE_PREFIX: &str = "wails-app-";

pub const UPDATE_HANDOVER_ENV: &str = "NOXA_UPDATE_HANDOVER";
pub const UPDATE_READY_ADDRESS_ENV: &str = "NOXA_UPDATE_READY_ADDRESS";
pub const UPDATE_READY_NONCE_ENV: &str = "NOXA_UPDATE_READY_NONCE";
pub const UPDATE_RECONNECT_ENV: &str = "NOXA_UPDATE_RECONNECT";
pub const UPDATE_WINDOW_ENV: &str = "NOXA_UPDATE_WINDOW";
pub const UPDATE_STARTUP_PENDING_MESSAGE: &str =
    "update is completing; please wait for noXa to restart";

const UPDATER_ENV_VARS: &[&str] = &[
    UPDATE_HANDOVER_ENV,
    UPDATE_READY_ADDRESS_ENV,
    UPDATE_READY_NONCE_ENV,
    UPDATE_RECONNECT_ENV,
    UPDATE_WINDOW_ENV,
];

/// Launch-time desktop flags captured once before update env cleanup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchState {
    pub launch_hidden: bool,
    pub launch_deep_link: String,
    pub single_instance_enabled: bool,
    pub single_instance_adopt: bool,
}

/// Captures launch arguments and single-instance policy before any update
/// bootstrap clears its environment variables.
pub fn capture_launch<F>(
    args: &[String],
    started_after_update: bool,
    incoming_handover: bool,
    getenv: F,
) -> LaunchState
where
    F: Fn(&str) -> Option<String>,
{
    let (minimized, link) = read_launch_args(args);
    // A clicked link must open a visible confirmation, so it wins over --minimized.
    let launch_hidden = minimized && link.is_empty();
    let single_instance_enabled =
        single_instance_allowed(started_after_update, incoming_handover, getenv);
    LaunchState {
        launch_hidden,
        launch_deep_link: link,
        single_instance_enabled,
        single_instance_adopt: !single_instance_enabled,
    }
}

/// Reports `--minimized` and the first acceptable `noxa://` URL.
pub fn read_launch_args<S: AsRef<str>>(args: &[S]) -> (bool, String) {
    let mut minimized = false;
    let mut link = String::new();
    for arg in args {
        let s = arg.as_ref();
        if s == MINIMIZED_ARGUMENT {
            minimized = true;
        }
        if link.is_empty() {
            let candidate = deep_link_arg(s);
            if !candidate.is_empty() {
                link = candidate;
            }
        }
    }
    (minimized, link)
}

/// Accepts only a bounded `noxa://` URL of printable ASCII without quotes or
/// backslashes.
pub fn deep_link_arg(arg: &str) -> String {
    if arg.len() <= DEEP_LINK_SCHEME.len() || arg.len() > DEEP_LINK_MAX_LENGTH {
        return String::new();
    }
    if !arg
        .get(..DEEP_LINK_SCHEME.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(DEEP_LINK_SCHEME))
    {
        return String::new();
    }
    for b in arg.bytes() {
        if !(0x21..=0x7e).contains(&b) || b == b'"' || b == b'\\' {
            return String::new();
        }
    }
    arg.to_string()
}

/// Exempts updater-launched processes from grabbing the single-instance lock
/// immediately at startup; they adopt the lock after the old process exits.
pub fn single_instance_allowed<F>(after_update: bool, handover: bool, getenv: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    if after_update || handover {
        return false;
    }
    for name in UPDATER_ENV_VARS {
        if getenv(name).is_some_and(|v| !v.is_empty()) {
            return false;
        }
    }
    true
}

fn is_valid_command_executable(exe: &str) -> bool {
    !exe.is_empty() && !exe.chars().any(|c| c.is_control() || c == '"')
}

/// Formats the per-user HKCU Run autostart command line.
/// Returns `""` if `exe` is empty or contains quotes/control characters.
pub fn autostart_command(exe: &str) -> String {
    if !is_valid_command_executable(exe) {
        return String::new();
    }
    format!("\"{exe}\" {MINIMIZED_ARGUMENT}")
}

/// Formats the per-user `noxa://` protocol open command line.
/// Returns `""` if `exe` is empty or contains quotes/control characters.
pub fn protocol_command(exe: &str) -> String {
    if !is_valid_command_executable(exe) {
        return String::new();
    }
    format!("\"{exe}\" \"%1\"")
}

/// Registry entries required to register the `noxa://` URL protocol under HKCU.
/// Returns an empty list if `exe` fails validation.
pub fn protocol_registry_entries(exe: &str) -> Vec<(String, String, String)> {
    let cmd = protocol_command(exe);
    if cmd.is_empty() {
        return Vec::new();
    }
    vec![
        (
            PROTOCOL_KEY.to_string(),
            String::new(),
            PROTOCOL_DESCRIPTION.to_string(),
        ),
        (
            PROTOCOL_KEY.to_string(),
            "URL Protocol".to_string(),
            String::new(),
        ),
        (PROTOCOL_COMMAND_KEY.to_string(), String::new(), cmd),
    ]
}

/// Payload forwarded from a second desktop instance (Wails `SecondInstanceData`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondInstanceData {
    #[serde(default, alias = "Args")]
    pub args: Vec<String>,
    #[serde(default, alias = "WorkingDirectory")]
    pub working_directory: String,
}

/// Decodes Wails' `WM_COPYDATA` UTF-16 JSON payload with kind and length bounds.
pub fn parse_second_instance_copy(kind: usize, payload: &[u16]) -> Option<SecondInstanceData> {
    if kind != SINGLE_INSTANCE_COPY_KIND || payload.len() > SINGLE_INSTANCE_COPY_MAX {
        return None;
    }
    let trimmed = match payload.iter().position(|&c| c == 0) {
        Some(pos) => &payload[..pos],
        None => payload,
    };
    let decoded = String::from_utf16_lossy(trimmed);
    serde_json::from_str::<SecondInstanceData>(&decoded).ok()
}

/// Holds a deep link until the frontend signals readiness via `take`.
#[derive(Default)]
pub struct DeepLinkInbox {
    state: Mutex<DeepLinkState>,
}

#[derive(Default)]
struct DeepLinkState {
    ready: bool,
    pending: String,
}

impl DeepLinkInbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Delivers a deep link. If the frontend is ready, invokes `emit`
    /// immediately; otherwise stores the latest link for [`Self::take`].
    pub fn deliver<F>(&self, link: &str, emit: F)
    where
        F: FnOnce(&str, &str),
    {
        if link.is_empty() {
            return;
        }
        let ready = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.ready {
                // shortcut: only the newest link before startup is kept; queue more if multi-link launches matter.
                guard.pending = link.to_string();
            }
            guard.ready
        };
        if ready {
            emit(DEEP_LINK_EVENT, link);
        }
    }

    /// Marks the inbox ready and returns any queued pre-startup link.
    pub fn take(&self) -> String {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.ready = true;
        std::mem::take(&mut guard.pending)
    }
}

/// Platform backend for Windows desktop integration (HKCU Run, `noxa://`
/// protocol registration, and single-instance lock adoption).
pub trait DesktopIntegrationBackend: Send + Sync {
    fn start_with_windows_enabled(&self) -> bool;
    fn set_start_with_windows(&self, enabled: bool) -> Result<(), String>;
    fn register_desktop_integration(&self, exe: &str) -> Result<(), String>;
    fn try_adopt_single_instance(
        &self,
        unique_id: &str,
        on_second_instance: Arc<dyn Fn(SecondInstanceData) + Send + Sync>,
    ) -> bool;
}

/// Portable non-Windows backend matching `client/desktop_other.go`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopDesktopIntegrationBackend;

impl DesktopIntegrationBackend for NoopDesktopIntegrationBackend {
    fn start_with_windows_enabled(&self) -> bool {
        false
    }

    fn set_start_with_windows(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }

    fn register_desktop_integration(&self, _exe: &str) -> Result<(), String> {
        Ok(())
    }

    fn try_adopt_single_instance(
        &self,
        _unique_id: &str,
        _on_second_instance: Arc<dyn Fn(SecondInstanceData) + Send + Sync>,
    ) -> bool {
        true
    }
}

/// Safe file-lock based single-instance coordinator for headless / cross-platform
/// testing and single-instance handoff adoption without `unsafe`.
pub struct FileSingleInstanceLock {
    _file: File,
    path: PathBuf,
}

impl FileSingleInstanceLock {
    /// Attempts to acquire an exclusive non-blocking lock on `lock_path`.
    /// Returns `Ok(None)` when another process already holds the lock.
    pub fn try_acquire(lock_path: &Path) -> std::io::Result<Option<Self>> {
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(lock_path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                _file: file,
                path: lock_path.to_path_buf(),
            })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(err)) => Err(err),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Coordinates the Windows desktop lifecycle (`runWindowsDesktop` in
/// `desktop_windows.go`): the tray only starts once `start_tray` is invoked by
/// the primary instance's startup callback, and is torn down cleanly on exit.
pub fn run_windows_desktop<W, R, Q>(run_window: W, run_tray: R, quit_tray: Q)
where
    W: FnOnce(Arc<dyn Fn() + Send + Sync>),
    R: FnOnce(Arc<dyn Fn() + Send + Sync>) + Send + 'static,
    Q: FnOnce(),
{
    let start_once = Arc::new(Once::new());
    let started = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let run_tray_slot = Arc::new(Mutex::new(Some(run_tray)));

    let start_once_cb = Arc::clone(&start_once);
    let started_cb = Arc::clone(&started);
    let start_tray: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        start_once_cb.call_once(|| {
            started_cb.store(true, Ordering::SeqCst);
            let Some(tray_fn) = run_tray_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            else {
                return;
            };
            let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
            let ready_once = Arc::new(Once::new());
            let ready_tx_shared = Arc::new(Mutex::new(Some(ready_tx)));
            let signal_ready: Arc<dyn Fn() + Send + Sync> = {
                let ready_once = Arc::clone(&ready_once);
                let ready_tx_shared = Arc::clone(&ready_tx_shared);
                Arc::new(move || {
                    ready_once.call_once(|| {
                        if let Some(tx) = ready_tx_shared
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take()
                        {
                            let _ = tx.send(());
                        }
                    });
                })
            };
            // Drop local sender holder before spawning/waiting so a panicking
            // tray worker disconnects `ready_rx` instead of deadlocking startup.
            drop(ready_tx_shared);
            struct UnwindSignalGuard {
                signal_ready: Arc<dyn Fn() + Send + Sync>,
                done_tx: std::sync::mpsc::Sender<()>,
            }
            impl Drop for UnwindSignalGuard {
                fn drop(&mut self) {
                    (self.signal_ready)();
                    let _ = self.done_tx.send(());
                }
            }
            let done_tx = done_tx.clone();
            std::thread::spawn(move || {
                let _guard = UnwindSignalGuard {
                    signal_ready: Arc::clone(&signal_ready),
                    done_tx,
                };
                tray_fn(signal_ready);
            });
            let _ = ready_rx.recv();
        });
    });

    run_window(start_tray);
    start_once.call_once(|| {});
    if started.load(Ordering::SeqCst) {
        quit_tray();
        let _ = done_rx.recv();
    }
}

// ---------------------------------------------------------------------------
// System CPU utilization (`cpu_other.go`, `cpu_windows.go`)
// ---------------------------------------------------------------------------

/// Cumulative kernel/user/idle system time counters (100 ns FILETIME ticks).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SystemTimes {
    pub idle: u64,
    pub kernel: u64,
    pub user: u64,
}

/// Combines Windows FILETIME high and low 32-bit halves into a 64-bit tick count.
pub fn filetime_value(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

/// Platform provider for aggregate host CPU times.
pub trait CpuTimeBackend: Send + Sync {
    fn system_times(&self) -> Option<SystemTimes>;
}

/// Non-Windows stub matching `client/cpu_other.go`.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedCpuBackend;

impl CpuTimeBackend for UnsupportedCpuBackend {
    fn system_times(&self) -> Option<SystemTimes> {
        None
    }
}

/// Stateful host CPU utilization sampler matching `SystemCPUPercent`.
pub struct CpuSampler {
    backend: Arc<dyn CpuTimeBackend>,
    prev: Mutex<Option<SystemTimes>>,
}

impl CpuSampler {
    pub fn new(backend: Arc<dyn CpuTimeBackend>) -> Self {
        Self {
            backend,
            prev: Mutex::new(None),
        }
    }

    pub fn unsupported() -> Self {
        Self::new(Arc::new(UnsupportedCpuBackend))
    }

    /// Returns aggregate CPU percentage (`0.0..=100.0`) since the previous
    /// sample, or `-1.0` on the first sample or when unavailable.
    pub fn sample_percent(&self) -> f64 {
        let mut guard = self.prev.lock().unwrap_or_else(|e| e.into_inner());
        let Some(cur) = self.backend.system_times() else {
            return -1.0;
        };
        let Some(prev) = *guard else {
            *guard = Some(cur);
            return -1.0;
        };
        if prev.kernel == 0 && prev.user == 0 {
            *guard = Some(cur);
            return -1.0;
        }
        let idle_delta = cur.idle.wrapping_sub(prev.idle);
        let total_delta = cur
            .kernel
            .wrapping_sub(prev.kernel)
            .wrapping_add(cur.user.wrapping_sub(prev.user));
        *guard = Some(cur);
        if total_delta == 0 || idle_delta > total_delta {
            return 0.0;
        }
        100.0 * ((total_delta - idle_delta) as f64) / (total_delta as f64)
    }
}

// ---------------------------------------------------------------------------
// Display capture power leases (`display_capture_power*.go`)
// ---------------------------------------------------------------------------

pub const DISPLAY_CAPTURE_LEASE_TTL: Duration = Duration::from_secs(120);
pub const MAX_DISPLAY_CAPTURE_LEASES: usize = 16;

/// Win32 `PowerRequestDisplayRequired` (`0`).
pub const DISPLAY_CAPTURE_DISPLAY_REQUIRED: u32 = 0;
/// Win32 `PowerRequestSystemRequired` (`1`).
pub const DISPLAY_CAPTURE_SYSTEM_REQUIRED: u32 = 1;

/// Win32 `PBT_APMSUSPEND`.
pub const PBT_APMSUSPEND: u32 = 4;
/// Win32 `PBT_APMRESUMESUSPEND` (interactive resume).
pub const PBT_APMRESUMESUSPEND: u32 = 7;
/// Win32 `PBT_APMRESUMEAUTOMATIC` (unattended wake).
pub const PBT_APMRESUMEAUTOMATIC: u32 = 18;

pub const ERR_DISPLAY_CAPTURE_POWER_UNSUPPORTED: &str =
    "native display capture keep-awake is unsupported on this platform";

/// Lock-free suspend/resume epoch and interactive-resume blocker matching
/// `windowsDisplayCapturePower.powerEvent` / `state`.
#[derive(Debug, Default)]
pub struct PowerTransitionTracker {
    transition: AtomicU64,
}

impl PowerTransitionTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a Win32 suspend/resume event (`PBT_APMSUSPEND` = 4,
    /// `PBT_APMRESUMESUSPEND` = 7, `PBT_APMRESUMEAUTOMATIC` = 18).
    /// Other event kinds are ignored.
    pub fn record_event(&self, kind: u32) {
        if kind != PBT_APMSUSPEND && kind != PBT_APMRESUMESUSPEND && kind != PBT_APMRESUMEAUTOMATIC
        {
            return;
        }
        let mut old = self.transition.load(Ordering::Acquire);
        loop {
            let mut next = (old & !1).wrapping_add(2);
            if kind != PBT_APMRESUMESUSPEND {
                next |= 1;
            }
            match self.transition.compare_exchange_weak(
                old,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(cur) => old = cur,
            }
        }
    }

    /// Returns `(generation_epoch, blocked_until_interactive_resume)`.
    pub fn snapshot(&self) -> (u64, bool) {
        let state = self.transition.load(Ordering::Acquire);
        (state >> 1, (state & 1) != 0)
    }
}

/// Platform backend for display-capture keep-awake power requests.
pub trait DisplayCapturePowerBackend: Send + Sync {
    fn create(&self) -> Result<usize, String>;
    fn set(&self, handle: usize, kind: u32) -> Result<(), String>;
    fn clear(&self, handle: usize, kind: u32) -> Result<(), String>;
    fn close(&self, handle: usize) -> Result<(), String>;
    fn state(&self) -> Result<(u64, bool), String>;
    fn shutdown(&self) -> Result<(), String>;
}

/// Non-Windows stub matching `display_capture_power_other.go`.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedDisplayCapturePower;

impl DisplayCapturePowerBackend for UnsupportedDisplayCapturePower {
    fn create(&self) -> Result<usize, String> {
        Err(ERR_DISPLAY_CAPTURE_POWER_UNSUPPORTED.to_string())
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
        Err(ERR_DISPLAY_CAPTURE_POWER_UNSUPPORTED.to_string())
    }

    fn shutdown(&self) -> Result<(), String> {
        Ok(())
    }
}

type ClockFn = Arc<dyn Fn() -> Instant + Send + Sync>;
type BoostHookFn = Arc<dyn Fn(bool) + Send + Sync>;
pub type PowerCancelFn = Box<dyn FnOnce() + Send>;
pub type PowerScheduleFn =
    Arc<dyn Fn(Duration, Box<dyn FnOnce() + Send>) -> PowerCancelFn + Send + Sync>;

struct DisplayCapturePowerInner {
    leases: HashMap<String, Instant>,
    handle: usize,
    closed: bool,
    timer_epoch: u64,
    cancel_timer: Option<PowerCancelFn>,
    power_epoch: u64,
    power_seen: bool,
    lease_seq: u64,
}

struct DisplayCapturePowerCore {
    backend: Arc<dyn DisplayCapturePowerBackend>,
    now: ClockFn,
    boost: Option<BoostHookFn>,
    schedule: Option<PowerScheduleFn>,
    inner: Mutex<DisplayCapturePowerInner>,
}

fn default_power_scheduler() -> PowerScheduleFn {
    Arc::new(|delay: Duration, callback: Box<dyn FnOnce() + Send>| {
        let state = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_state = Arc::clone(&state);
        let _ = std::thread::Builder::new()
            .name("noxa-power-lease".to_string())
            .spawn(move || {
                let (lock, cvar) = &*worker_state;
                let mut cancelled = lock.lock().unwrap_or_else(|e| e.into_inner());
                let deadline = Instant::now() + delay;
                while !*cancelled {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    if rem.is_zero() {
                        break;
                    }
                    let (guard, timeout) = cvar
                        .wait_timeout(cancelled, rem)
                        .unwrap_or_else(|e| e.into_inner());
                    cancelled = guard;
                    if timeout.timed_out() {
                        break;
                    }
                }
                if *cancelled {
                    return;
                }
                drop(cancelled);
                callback();
            });
        Box::new(move || {
            let (lock, cvar) = &*state;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cvar.notify_all();
        })
    })
}

/// Lease-counted display/system keep-awake manager with power-transition
/// invalidation, bounded lease count (16), deadline scheduling, and
/// priority-boost linkage.
pub struct DisplayCapturePower {
    core: Arc<DisplayCapturePowerCore>,
}

impl Drop for DisplayCapturePower {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

impl DisplayCapturePower {
    pub fn new(backend: Arc<dyn DisplayCapturePowerBackend>) -> Self {
        Self::with_hooks(backend, Arc::new(Instant::now), None)
    }

    pub fn with_hooks(
        backend: Arc<dyn DisplayCapturePowerBackend>,
        now: ClockFn,
        boost: Option<BoostHookFn>,
    ) -> Self {
        Self::with_scheduler(backend, now, boost, Some(default_power_scheduler()))
    }

    pub fn with_scheduler(
        backend: Arc<dyn DisplayCapturePowerBackend>,
        now: ClockFn,
        boost: Option<BoostHookFn>,
        schedule: Option<PowerScheduleFn>,
    ) -> Self {
        Self {
            core: Arc::new(DisplayCapturePowerCore {
                backend,
                now,
                boost,
                schedule,
                inner: Mutex::new(DisplayCapturePowerInner {
                    leases: HashMap::new(),
                    handle: 0,
                    closed: false,
                    timer_epoch: 0,
                    cancel_timer: None,
                    power_epoch: 0,
                    power_seen: false,
                    lease_seq: 0,
                }),
            }),
        }
    }

    pub fn unsupported() -> Self {
        Self::new(Arc::new(UnsupportedDisplayCapturePower))
    }

    /// Acquires a new keep-awake lease for an active display capture.
    pub fn acquire(&self) -> Result<String, String> {
        let mut guard = self.core.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Err("display capture power manager is closed".to_string());
        }
        let result = self.core.acquire_locked(&mut guard);
        self.core.arm_locked(&mut guard);
        result
    }

    /// Renews an active lease; expired or missing leases return an error.
    pub fn refresh(&self, id: &str) -> Result<(), String> {
        let mut guard = self.core.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Err("display capture power manager is closed".to_string());
        }
        let now = (self.core.now)();
        let mut errs = Vec::new();
        if let Err(e) = self.core.expire_locked(&mut guard, now) {
            errs.push(Some(e));
        }
        if !guard.leases.is_empty()
            && let Err(e) = self.core.synchronize_power_locked(&mut guard)
        {
            errs.push(Some(e));
        }
        if !guard.leases.contains_key(id) {
            self.core.arm_locked(&mut guard);
            errs.insert(
                0,
                Some("display capture lease is missing or expired".to_string()),
            );
            return Err(join_errors(errs));
        }
        guard
            .leases
            .insert(id.to_string(), now + DISPLAY_CAPTURE_LEASE_TTL);
        self.core.arm_locked(&mut guard);
        if errs.is_empty() {
            Ok(())
        } else {
            Err(join_errors(errs))
        }
    }

    /// Releases a single lease idempotently and clears the OS power request
    /// when the last lease ends.
    pub fn release(&self, id: &str) -> Result<(), String> {
        let mut guard = self.core.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Ok(());
        }
        guard.leases.remove(id);
        let now = (self.core.now)();
        let res = self.core.expire_locked(&mut guard, now);
        self.core.arm_locked(&mut guard);
        res
    }

    /// Explicitly sweeps expired leases (useful for deterministic clocks/tests).
    pub fn sweep_expired(&self) -> Result<(), String> {
        let mut guard = self.core.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Ok(());
        }
        let now = (self.core.now)();
        let res = self.core.expire_locked(&mut guard, now);
        self.core.arm_locked(&mut guard);
        res
    }

    /// Returns the earliest expiration instant among currently tracked leases.
    pub fn next_expiry(&self) -> Option<Instant> {
        let guard = self.core.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return None;
        }
        guard.leases.values().copied().min()
    }

    /// Returns the number of currently tracked leases.
    pub fn active_lease_count(&self) -> usize {
        self.core
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .leases
            .len()
    }

    /// Closes all active leases, releases the OS power request, and shuts down
    /// the backend.
    pub fn shutdown(&self) -> Result<(), String> {
        let mut guard = self.core.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Ok(());
        }
        guard.closed = true;
        guard.timer_epoch = guard.timer_epoch.wrapping_add(1);
        if let Some(cancel) = guard.cancel_timer.take() {
            cancel();
        }
        guard.leases.clear();
        if let Some(boost) = &self.core.boost {
            boost(false);
        }
        let close_err = self.core.close_handle_locked(&mut guard).err();
        let shut_err = self.core.backend.shutdown().err();
        if close_err.is_none() && shut_err.is_none() {
            Ok(())
        } else {
            Err(join_errors(vec![close_err, shut_err]))
        }
    }
}

impl DisplayCapturePowerCore {
    fn acquire_locked(&self, guard: &mut DisplayCapturePowerInner) -> Result<String, String> {
        let now = (self.now)();
        self.expire_locked(guard, now)?;
        self.synchronize_power_locked(guard)?;
        if guard.leases.len() >= MAX_DISPLAY_CAPTURE_LEASES {
            return Err("too many display capture leases".to_string());
        }
        if guard.handle == 0 {
            let handle = self.backend.create()?;
            if handle == 0 {
                return Err("display capture power backend returned an empty handle".to_string());
            }
            if let Err(err) = self.backend.set(handle, DISPLAY_CAPTURE_SYSTEM_REQUIRED) {
                let close_err = self.backend.close(handle).err();
                return Err(join_errors(vec![Some(err), close_err]));
            }
            if let Err(err) = self.backend.set(handle, DISPLAY_CAPTURE_DISPLAY_REQUIRED) {
                let clear_err = self
                    .backend
                    .clear(handle, DISPLAY_CAPTURE_SYSTEM_REQUIRED)
                    .err();
                let close_err = self.backend.close(handle).err();
                return Err(join_errors(vec![Some(err), clear_err, close_err]));
            }
            guard.handle = handle;
        }
        let acquired_epoch = guard.power_epoch;
        self.synchronize_power_locked(guard)?;
        if guard.power_epoch != acquired_epoch || guard.handle == 0 {
            return Err("power changed while acquiring display capture lease".to_string());
        }
        let id = self.next_lease_id(guard);
        guard
            .leases
            .insert(id.clone(), now + DISPLAY_CAPTURE_LEASE_TTL);
        Ok(id)
    }

    fn arm_locked(self: &Arc<Self>, guard: &mut DisplayCapturePowerInner) {
        if let Some(boost) = &self.boost {
            boost(!guard.closed && !guard.leases.is_empty());
        }
        guard.timer_epoch = guard.timer_epoch.wrapping_add(1);
        let epoch = guard.timer_epoch;
        if let Some(cancel) = guard.cancel_timer.take() {
            cancel();
        }
        if guard.closed || guard.leases.is_empty() {
            return;
        }
        let Some(schedule) = &self.schedule else {
            return;
        };
        let Some(earliest) = guard.leases.values().copied().min() else {
            return;
        };
        let delay = earliest.saturating_duration_since((self.now)());
        let weak = Arc::downgrade(self);
        guard.cancel_timer = Some(schedule(
            delay,
            Box::new(move || {
                if let Some(core) = weak.upgrade() {
                    core.on_timer(epoch);
                }
            }),
        ));
    }

    fn on_timer(self: &Arc<Self>, epoch: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || guard.timer_epoch != epoch {
            return;
        }
        let now = (self.now)();
        if let Err(err) = self.expire_locked(&mut guard, now) {
            warn!(error = %err, "display capture power cleanup");
        }
        self.arm_locked(&mut guard);
    }

    fn close_handle_locked(&self, guard: &mut DisplayCapturePowerInner) -> Result<(), String> {
        let handle = guard.handle;
        guard.handle = 0;
        if handle == 0 {
            return Ok(());
        }
        let e1 = self
            .backend
            .clear(handle, DISPLAY_CAPTURE_DISPLAY_REQUIRED)
            .err();
        let e2 = self
            .backend
            .clear(handle, DISPLAY_CAPTURE_SYSTEM_REQUIRED)
            .err();
        let e3 = self.backend.close(handle).err();
        if e1.is_none() && e2.is_none() && e3.is_none() {
            Ok(())
        } else {
            Err(join_errors(vec![e1, e2, e3]))
        }
    }

    fn expire_locked(
        &self,
        guard: &mut DisplayCapturePowerInner,
        now: Instant,
    ) -> Result<(), String> {
        guard.leases.retain(|_, deadline| now < *deadline);
        if guard.leases.is_empty() {
            return self.close_handle_locked(guard);
        }
        Ok(())
    }

    fn synchronize_power_locked(&self, guard: &mut DisplayCapturePowerInner) -> Result<(), String> {
        let (epoch, blocked) = match self.backend.state() {
            Ok(v) => v,
            Err(err) => {
                guard.leases.clear();
                let close_err = self.close_handle_locked(guard).err();
                return Err(join_errors(vec![Some(err), close_err]));
            }
        };
        let mut close_err = None;
        if blocked || (guard.power_seen && epoch != guard.power_epoch) {
            guard.leases.clear();
            close_err = self.close_handle_locked(guard).err();
        }
        guard.power_epoch = epoch;
        guard.power_seen = true;
        if blocked {
            return Err(join_errors(vec![
                Some("display capture power is suspended until interactive resume".to_string()),
                close_err,
            ]));
        }
        if let Some(err) = close_err {
            return Err(err);
        }
        Ok(())
    }

    fn next_lease_id(&self, guard: &mut DisplayCapturePowerInner) -> String {
        let mut rnd = [0u8; 16];
        if getrandom::fill(&mut rnd).is_ok() {
            return hex::encode(rnd);
        }
        guard.lease_seq += 1;
        format!("lease-{:016x}", guard.lease_seq)
    }
}

fn join_errors(errs: Vec<Option<String>>) -> String {
    errs.into_iter().flatten().collect::<Vec<_>>().join("; ")
}

// ---------------------------------------------------------------------------
// Process CPU/GPU priority boost (`priority_boost*.go`)
// ---------------------------------------------------------------------------

/// `D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH` (requires no admin privileges).
pub const GPU_PRIORITY_HIGH: i32 = 4;
/// Sentinel indicating GPU priority could not be queried and must stay untouched.
pub const GPU_PRIORITY_UNTOUCHED: i32 = -1;
/// `STATUS_INVALID_PARAMETER` returned for processes without a GPU context.
pub const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;

pub const PRIORITY_IDLE_CLASS: u32 = 0x0000_0040;
pub const PRIORITY_BELOW_NORMAL_CLASS: u32 = 0x0000_4000;
pub const PRIORITY_NORMAL_CLASS: u32 = 0x0000_0020;
pub const PRIORITY_ABOVE_NORMAL_CLASS: u32 = 0x0000_8000;

/// Saved CPU and GPU priorities for restoring a boosted process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoostedProcess {
    pub cpu: u32,
    pub gpu: i32,
}

/// Computes the boosted `(cpu, gpu)` priority pair without ever lowering a
/// process that is already running above the boost threshold.
pub fn compute_boosted_priorities(cpu: u32, gpu: i32) -> (u32, i32) {
    let new_cpu = if cpu == PRIORITY_NORMAL_CLASS
        || cpu == PRIORITY_BELOW_NORMAL_CLASS
        || cpu == PRIORITY_IDLE_CLASS
    {
        PRIORITY_ABOVE_NORMAL_CLASS
    } else {
        cpu
    };
    let new_gpu = if gpu != GPU_PRIORITY_UNTOUCHED {
        gpu.max(GPU_PRIORITY_HIGH)
    } else {
        gpu
    };
    (new_cpu, new_gpu)
}

/// Platform backend for applying or restoring process CPU/GPU priority boost.
pub trait PriorityBoostBackend: Send + Sync {
    fn apply(&self, on: bool) -> Result<(), String>;
}

/// Non-Windows stub matching `priority_boost_other.go`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopPriorityBoostBackend;

impl PriorityBoostBackend for NoopPriorityBoostBackend {
    fn apply(&self, _on: bool) -> Result<(), String> {
        Ok(())
    }
}

/// Reference-counted named-holder priority boost controller matching
/// `client/priority_boost.go`.
pub struct CaptureBoost {
    backend: Arc<dyn PriorityBoostBackend>,
    state: Mutex<CaptureBoostState>,
}

#[derive(Default)]
struct CaptureBoostState {
    holders: BTreeSet<String>,
    logged: HashSet<String>,
}

impl CaptureBoost {
    pub fn new(backend: Arc<dyn PriorityBoostBackend>) -> Self {
        Self {
            backend,
            state: Mutex::new(CaptureBoostState::default()),
        }
    }

    pub fn noop() -> Self {
        Self::new(Arc::new(NoopPriorityBoostBackend))
    }

    /// Sets or clears a named boost holder. Applies boost while at least one
    /// holder is active and restores once the last holder ends.
    pub fn set(&self, reason: &str, on: bool) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let was = !guard.holders.is_empty();
        if on {
            guard.holders.insert(reason.to_string());
        } else {
            guard.holders.remove(reason);
        }
        let now = !guard.holders.is_empty();
        if (now || was)
            && let Err(err) = self.backend.apply(now)
            && !guard.logged.contains(&err)
            && guard.logged.len() < 32
        {
            guard.logged.insert(err.clone());
            warn!(error = %err, "capture priority boost");
        }
    }

    /// Returns whether any boost holder is currently active.
    pub fn active(&self) -> bool {
        !self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .holders
            .is_empty()
    }

    /// Returns the number of unique logged failure messages (bounded at 32).
    pub fn logged_error_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .logged
            .len()
    }
}

// ---------------------------------------------------------------------------
// Window lookup, taskbar flash & opacity (`flash*.go`, `opacity*.go`)
// ---------------------------------------------------------------------------

pub const WS_EX_LAYERED: u32 = 0x0008_0000;
pub const LWA_ALPHA: u32 = 0x0000_0002;
pub const OPACITY_FLOOR: i32 = 20;
pub const WAILS_WINDOW_CLASS: &str = "wailsWindow";

/// Normalizes window opacity percentage (`0` or `>100` -> `100`, `<20` -> `20`),
/// matching `setWindowOpacity` in `opacity_windows.go`.
pub fn normalize_window_opacity(mut pct: i32) -> i32 {
    if pct <= 0 || pct > 100 {
        pct = 100;
    }
    if pct < OPACITY_FLOOR {
        pct = OPACITY_FLOOR;
    }
    pct
}

/// Converts a window opacity percentage to a Win32 `LWA_ALPHA` byte (`0..=255`).
pub fn opacity_to_alpha(pct: i32) -> u8 {
    let clamped = normalize_window_opacity(pct);
    ((clamped * 255) / 100) as u8
}

/// Descriptor of a top-level window inspected during process window discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowCandidate {
    pub hwnd: usize,
    pub pid: u32,
    pub class_name: String,
    pub visible: bool,
    pub is_gaming_overlay: bool,
}

/// Selects the first matching window for `pid`, excluding gaming overlay
/// windows (port of `collectMainWindow` / `findMainWindow` / `findOpacityWindow`).
pub fn select_window_for_process(
    candidates: &[WindowCandidate],
    pid: u32,
    class_filter: Option<&str>,
    include_hidden: bool,
) -> Option<usize> {
    for w in candidates {
        if w.hwnd == 0 || w.is_gaming_overlay || w.pid != pid {
            continue;
        }
        if let Some(required) = class_filter
            && !required.is_empty()
            && w.class_name != required
        {
            continue;
        }
        if !include_hidden && !w.visible {
            continue;
        }
        return Some(w.hwnd);
    }
    None
}

/// Platform backend for window flash and layered-window opacity controls.
pub trait WindowControlBackend: Send + Sync {
    fn flash_window_once(&self) -> Result<(), String>;
    fn set_window_opacity(&self, pct: i32) -> Result<(), String>;
}

/// Portable no-op backend matching `flash_stub.go` / `opacity_other.go`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopWindowControlBackend;

impl WindowControlBackend for NoopWindowControlBackend {
    fn flash_window_once(&self) -> Result<(), String> {
        Ok(())
    }

    fn set_window_opacity(&self, _pct: i32) -> Result<(), String> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Mark-of-the-Web (`motw_other.go`, `motw_windows.go`)
// ---------------------------------------------------------------------------

/// NTFS Zone.Identifier ADS body marking a downloaded file as Internet zone.
pub const ZONE_IDENTIFIER: &str = "[ZoneTransfer]\r\nZoneId=3\r\n";

/// Errors returned when validating a Mark-of-the-Web target path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MotwPathError {
    Empty,
    ContainsNul,
    RelativeTraversal,
    DriveRelative,
    ContainsStreamColon,
    MissingFileName,
}

impl fmt::Display for MotwPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "MOTW target path is empty",
            Self::ContainsNul => "MOTW target path contains NUL byte",
            Self::RelativeTraversal => "MOTW target path must not contain parent traversal",
            Self::DriveRelative => "MOTW target path must not be drive-relative",
            Self::ContainsStreamColon => "MOTW target path must not already specify an ADS colon",
            Self::MissingFileName => "MOTW target path must name a file",
        })
    }
}

impl std::error::Error for MotwPathError {}

/// Validates `path` strictly before constructing an NTFS `:Zone.Identifier`
/// alternate data stream path. Preserves native `OsString`/`PathBuf` bytes
/// losslessly, accepts standard (`C:\...`) and verbatim (`\\?\C:\...`) Windows
/// drive prefixes, rejects drive-relative paths (`C:foo`), NUL bytes, parent
/// `..` segments (including backslash-delimited on non-Windows), directory-only
/// paths, and embedded ADS colons.
pub fn validate_motw_target_path(path: &Path) -> Result<PathBuf, MotwPathError> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() {
        return Err(MotwPathError::Empty);
    }
    if bytes.contains(&0) {
        return Err(MotwPathError::ContainsNul);
    }
    if path.components().any(|c| matches!(c, Component::ParentDir))
        || bytes
            .split(|&b| b == b'/' || b == b'\\')
            .any(|seg| seg == b"..")
    {
        return Err(MotwPathError::RelativeTraversal);
    }
    if bytes.ends_with(b"/") || bytes.ends_with(b"\\") || path.file_name().is_none() {
        return Err(MotwPathError::MissingFileName);
    }
    let last_seg = bytes
        .rsplit(|&b| b == b'/' || b == b'\\')
        .next()
        .unwrap_or(&[]);
    if last_seg.is_empty() || last_seg == b"." || last_seg == b".." {
        return Err(MotwPathError::MissingFileName);
    }

    let check_from = if bytes.starts_with(br"\\?\") {
        if bytes.len() >= 6 && bytes[4].is_ascii_alphabetic() && bytes[5] == b':' {
            if bytes.len() == 6 || bytes[6] != b'\\' {
                return Err(MotwPathError::DriveRelative);
            }
            6
        } else {
            0
        }
    } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        if bytes.len() == 2 || (bytes[2] != b'\\' && bytes[2] != b'/') {
            return Err(MotwPathError::DriveRelative);
        }
        2
    } else {
        0
    };

    if bytes[check_from..].contains(&b':') {
        return Err(MotwPathError::ContainsStreamColon);
    }
    let mut ads = OsString::from(path.as_os_str());
    ads.push(":Zone.Identifier");
    Ok(PathBuf::from(ads))
}

/// Platform backend for applying Mark-of-the-Web to downloaded files.
pub trait MotwBackend: Send + Sync {
    fn write_zone_identifier(&self, ads_path: &Path, content: &str) -> std::io::Result<()>;
}

/// Default OS MOTW writer (writes `<path>:Zone.Identifier` on Windows NTFS,
/// no-op on non-Windows).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsMotwBackend;

impl MotwBackend for OsMotwBackend {
    fn write_zone_identifier(&self, ads_path: &Path, content: &str) -> std::io::Result<()> {
        #[cfg(target_os = "windows")]
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(ads_path)?;
            file.write_all(content.as_bytes())?;
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (ads_path, content);
            Ok(())
        }
    }
}

/// Tags a saved download with the Mark-of-the-Web after strict path validation
/// (best effort, matching `motw_windows.go` / `motw_other.go`).
pub fn mark_downloaded_with(path: &Path, backend: &dyn MotwBackend) -> Result<(), MotwPathError> {
    let ads_path = validate_motw_target_path(path)?;
    if let Err(err) = backend.write_zone_identifier(&ads_path, ZONE_IDENTIFIER) {
        info!(path = %path.display(), error = %err, "mark-of-the-web write skipped");
    }
    Ok(())
}

/// Best-effort Mark-of-the-Web helper using [`OsMotwBackend`].
pub fn mark_downloaded(path: &Path) {
    let _ = mark_downloaded_with(path, &OsMotwBackend);
}

// ---------------------------------------------------------------------------
// Open local folder (`open_folder_other.go`, `open_folder_windows.go`)
// ---------------------------------------------------------------------------

/// Platform backend for opening an absolute local folder in the OS file manager.
pub trait OpenFolderBackend: Send + Sync {
    fn open_folder(&self, path: &Path) -> Result<(), String>;
}

/// Validates that `path` is a safe absolute directory path (rejecting empty,
/// relative, control/NUL, and CLI switch-like prefixes such as `-`, `,`, or
/// Windows `/` switches) and exists as a directory (matching
/// `open_folder_windows.go`'s `"download folder is no longer a directory"`).
pub fn validate_local_folder(path: &Path) -> Result<(), String> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() {
        return Err("download folder is empty".to_string());
    }
    if bytes.iter().any(|&b| b == 0 || b == b'\r' || b == b'\n') {
        return Err("download folder contains invalid characters".to_string());
    }
    if bytes[0] == b'-' || bytes[0] == b',' {
        return Err("download folder must not start with a CLI switch character".to_string());
    }
    if cfg!(target_os = "windows") && bytes[0] == b'/' {
        return Err("download folder must not start with a Windows switch character".to_string());
    }
    if !path.is_absolute() {
        return Err("download folder must be an absolute path".to_string());
    }
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        return Err("download folder is no longer a directory".to_string());
    }
    Ok(())
}

/// Resolves the Windows Explorer binary under `%SystemRoot%\explorer.exe`
/// (never bare `"explorer"` on `PATH`).
pub fn resolve_windows_explorer_path() -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("explorer.exe")
}

/// Safe OS folder opener using fixed executables with canonicalized absolute
/// paths and no command shell (`xdg-open` on Linux, `open --` on macOS,
/// `%SystemRoot%\explorer.exe` on Windows).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemOpenFolderBackend;

impl OpenFolderBackend for SystemOpenFolderBackend {
    fn open_folder(&self, path: &Path) -> Result<(), String> {
        validate_local_folder(path)?;
        let canonical = fs::canonicalize(path).map_err(|e| e.to_string())?;
        let mut cmd = if cfg!(target_os = "windows") {
            let target = strip_windows_verbatim_drive(&canonical);
            validate_local_folder(&target)?;
            let mut c = Command::new(resolve_windows_explorer_path());
            c.arg(&target);
            c
        } else if cfg!(target_os = "macos") {
            validate_local_folder(&canonical)?;
            let mut c = Command::new("/usr/bin/open");
            c.arg("--").arg(&canonical);
            c
        } else {
            validate_local_folder(&canonical)?;
            let mut c = Command::new("xdg-open");
            c.arg(&canonical);
            c
        };
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        // Reap the spawned viewer asynchronously to avoid zombies.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

fn strip_windows_verbatim_drive(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.len() >= 7
        && bytes.starts_with(br"\\?\")
        && bytes[4].is_ascii_alphabetic()
        && bytes[5] == b':'
        && bytes[6] == b'\\'
        && let Ok(s) = std::str::from_utf8(&bytes[4..])
    {
        return PathBuf::from(s);
    }
    path.to_path_buf()
}

/// Convenience snapshot of per-process Windows registry values for tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DesktopRegistrySnapshot {
    pub values: BTreeMap<(String, String), String>,
}
