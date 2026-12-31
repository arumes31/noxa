//! FFmpeg subprocess recording manager, SDP/argument builder, and bounded
//! process lifecycle coordination (`recorder.go`).

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use noxa_gocompat_time::Time;
use noxa_webrtc::{TrackWriter, system_time};

use crate::recording_root::{
    RecordingRoot, abs_clean_path, cleanup_failed_recording_files, create_recording_paths,
    open_recording_root, same_recording_root, secure_recording_output, verify_recording_root,
};
use crate::tap::{BufferedTap, Tap};
use crate::{CancelToken, ErrorKind, RecorderError};

/// Default graceful stop deadline before killing FFmpeg (`recorder.go`).
pub const DEFAULT_STOP_GRACE_PERIOD: Duration = Duration::from_secs(5);
/// Default wait deadline after killing FFmpeg (`recorder.go`).
pub const DEFAULT_KILL_WAIT: Duration = Duration::from_secs(5);
/// Default maximum concurrent FFmpeg processes (`recorder.go`).
pub const DEFAULT_MAX_CONCURRENT: usize = 16;
/// Upper bound on configurable `max_concurrent` (`recorder.go`).
pub const MAX_CONCURRENT_LIMIT: usize = 64;
/// Bounded video UDP ring size (16 MiB) (`recorder.go:videoRingBytes`).
pub const VIDEO_RING_BYTES: i64 = 16 * 1024 * 1024;

/// One-shot synchronization signal equivalent to a closed `chan struct{}`.
#[derive(Clone, Default)]
pub struct Signal {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl Signal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn trigger(&self) {
        let mut done = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        if !*done {
            *done = true;
            self.inner.1.notify_all();
        }
    }

    pub fn is_signaled(&self) -> bool {
        *self.inner.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn wait(&self) {
        let mut done = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = self.inner.1.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn wait_timeout(&self, dur: Duration) -> bool {
        let mut done = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        if *done {
            return true;
        }
        let deadline = Instant::now() + dur;
        while !*done {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (g, _) = self
                .inner
                .1
                .wait_timeout(done, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            done = g;
        }
        true
    }
}

/// Recorder configuration (`recorder.go:Config`).
#[derive(Debug, Clone, Default)]
pub struct Config {
    pub enabled: bool,
    pub dir: String,
    pub ffmpeg_path: String,
    pub format: String,
    pub video_args: Option<Vec<String>>,
    pub audio_args: Option<Vec<String>>,
    pub max_concurrent: i64,
    pub max_seconds: i64,
    pub windows_acl_ready: bool,
}

impl Config {
    /// Returns a cloned copy with Go defaults filled in (`Config.withDefaults`).
    pub fn with_defaults(&self) -> Self {
        let mut c = self.clone();
        c.dir = c.dir.trim().to_owned();
        c.ffmpeg_path = c.ffmpeg_path.trim().to_owned();
        c.format = c.format.trim().to_ascii_lowercase();
        if c.ffmpeg_path.is_empty() {
            c.ffmpeg_path = "ffmpeg".to_owned();
        }
        if c.format.is_empty() {
            c.format = "webm".to_owned();
        }
        if c.video_args.is_none() {
            c.video_args = Some(vec!["-c:v".to_owned(), "copy".to_owned()]);
        }
        if c.audio_args.is_none() {
            c.audio_args = Some(vec!["-c:a".to_owned(), "copy".to_owned()]);
        }
        if c.max_concurrent == 0 {
            c.max_concurrent = DEFAULT_MAX_CONCURRENT as i64;
        }
        c
    }

    /// Validates configuration safety invariants (`Config.validate`).
    pub fn validate(&self) -> Result<(), RecorderError> {
        if self.dir.trim().is_empty() {
            return Err(RecorderError::with_context(
                ErrorKind::InvalidConfig,
                "recording directory is empty",
            ));
        }
        if self.ffmpeg_path.trim().is_empty() {
            return Err(RecorderError::with_context(
                ErrorKind::InvalidConfig,
                "ffmpeg path is empty",
            ));
        }
        match self.format.as_str() {
            "webm" | "mp4" => {}
            other => {
                return Err(RecorderError::with_context(
                    ErrorKind::InvalidConfig,
                    format!("unsupported output format {other:?}"),
                ));
            }
        }
        let audio = self.audio_args.as_deref().unwrap_or(&[]);
        let video = self.video_args.as_deref().unwrap_or(&[]);
        if audio.len() + video.len() > 128 {
            return Err(RecorderError::with_context(
                ErrorKind::InvalidConfig,
                "too many ffmpeg arguments",
            ));
        }
        if self.max_seconds < 0 {
            return Err(RecorderError::with_context(
                ErrorKind::InvalidConfig,
                "max recording seconds must not be negative",
            ));
        }
        if self.max_concurrent < 1 || self.max_concurrent > MAX_CONCURRENT_LIMIT as i64 {
            return Err(RecorderError::with_context(
                ErrorKind::InvalidConfig,
                format!("max concurrent recordings must be between 1 and {MAX_CONCURRENT_LIMIT}"),
            ));
        }
        #[cfg(windows)]
        if !self.windows_acl_ready {
            return Err(RecorderError::with_context(
                ErrorKind::InvalidConfig,
                "recording directory requires a restricted inheritable NTFS DACL and windows ACL acknowledgement",
            ));
        }
        if self.ffmpeg_path.as_bytes().contains(&0) {
            return Err(RecorderError::with_context(
                ErrorKind::InvalidConfig,
                "ffmpeg path contains NUL",
            ));
        }
        for arg in audio.iter().chain(video.iter()) {
            if arg.as_bytes().contains(&0) {
                return Err(RecorderError::with_context(
                    ErrorKind::InvalidConfig,
                    "ffmpeg argument contains NUL",
                ));
            }
            if arg.len() > 4096 {
                return Err(RecorderError::with_context(
                    ErrorKind::InvalidConfig,
                    "ffmpeg argument exceeds 4096 bytes",
                ));
            }
        }
        Ok(())
    }
}

/// Write+Close handle for a subprocess's stdin pipe (`io.WriteCloser`).
pub trait StdinWriter: Send + Sync {
    fn write_all(&self, data: &[u8]) -> Result<(), RecorderError>;
    fn close(&self) -> Result<(), RecorderError>;
}

struct OsStdinWriter {
    inner: Mutex<Option<ChildStdin>>,
}

impl StdinWriter for OsStdinWriter {
    fn write_all(&self, data: &[u8]) -> Result<(), RecorderError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref mut stdin) = *guard else {
            return Err(RecorderError::other("stdin already closed"));
        };
        stdin
            .write_all(data)
            .and_then(|()| stdin.flush())
            .map_err(|e| RecorderError::other(e.to_string()))
    }

    fn close(&self) -> Result<(), RecorderError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
        Ok(())
    }
}

/// Process exit outcome returned by [`Command::wait`].
#[derive(Debug, Clone)]
pub struct WaitOutcome {
    pub error: Option<RecorderError>,
    /// True if terminated by signal / forced kill (`ExitCode == -1` on Unix or `1` on Windows).
    pub killed_exit: bool,
}

impl WaitOutcome {
    pub fn ok() -> Self {
        Self {
            error: None,
            killed_exit: false,
        }
    }

    pub fn err(error: RecorderError, killed_exit: bool) -> Self {
        Self {
            error: Some(error),
            killed_exit,
        }
    }
}

/// Abstracts an OS subprocess so tests can inject fakes (`recorder.go:Command`).
pub trait Command: Send + Sync {
    fn bind_recording_root(
        &self,
        root: &RecordingRoot,
        sdp_path: &Path,
        output_path: &Path,
        sdp_name: &str,
        output_name: &str,
    ) -> Result<(), RecorderError>;

    fn close_before_start(&self) -> Result<(), RecorderError>;
    fn stdin_pipe(&self) -> Result<Arc<dyn StdinWriter>, RecorderError>;
    fn start(&self) -> Result<(), RecorderError>;
    fn wait(&self) -> WaitOutcome;
    fn kill(&self) -> Result<(), RecorderError>;
}

/// Factory creating a [`Command`] for `(cancel, program, args)` (`recorder.go:ExecFunc`).
pub type ExecFunc =
    Arc<dyn Fn(&CancelToken, &str, &[String]) -> Option<Arc<dyn Command>> + Send + Sync>;

/// Callback invoked on bounded recorder lifecycle error operations.
pub type ErrorObserverFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Lifecycle error telemetry observer (`recorder.go:Observers`).
#[derive(Clone, Default)]
pub struct Observers {
    pub on_error: Option<ErrorObserverFn>,
}

/// Subset of the SFU voice router needed by the recorder (`recorder.go:TapRouter`).
pub trait TapRouter: Send + Sync {
    fn add_tap(
        &self,
        channel_id: i64,
        tap_id: &str,
        audio: Option<Arc<dyn TrackWriter>>,
        video: Option<Arc<dyn TrackWriter>>,
    );
    fn remove_tap(&self, tap_id: &str);
    fn request_source_keyframe(&self, _publisher: &str, _slot: &str, _ssrc: u32) {}
}

struct OsCommandInner {
    program: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    bound_root: Option<std::fs::File>,
    child: Option<Child>,
    stdin_slot: Option<Arc<OsStdinWriter>>,
    stderr_handle: Option<thread::JoinHandle<Vec<u8>>>,
    cancel_disarm: Option<Box<dyn FnOnce() -> bool + Send>>,
    killed_by_us: bool,
}

/// Default OS subprocess implementation using `std::process::Command`
/// (`recorder.go:cmdWrapper`).
pub struct OsCommand {
    cancel: CancelToken,
    inner: Mutex<OsCommandInner>,
}

impl OsCommand {
    pub fn new(cancel: &CancelToken, program: &str, args: &[String]) -> Self {
        Self {
            cancel: cancel.clone(),
            inner: Mutex::new(OsCommandInner {
                program: program.to_owned(),
                args: args.to_vec(),
                env: Vec::new(),
                bound_root: None,
                child: None,
                stdin_slot: None,
                stderr_handle: None,
                cancel_disarm: None,
                killed_by_us: false,
            }),
        }
    }

    /// Appends an environment variable for the child process (useful for helper tests).
    pub fn with_env(&self, key: impl Into<String>, value: impl Into<String>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .env
            .push((key.into(), value.into()));
    }

    /// Returns a snapshot of the current command arguments (for testing).
    pub fn args(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .args
            .clone()
    }

    fn close_bound_root_locked(inner: &mut OsCommandInner) {
        inner.bound_root = None;
    }
}

#[cfg(any(target_os = "linux", test))]
fn replace_command_arg(args: &mut [String], old_value: &str, new_value: &str) -> bool {
    let mut found = false;
    for arg in args.iter_mut() {
        if arg == old_value {
            *arg = new_value.to_owned();
            found = true;
        }
    }
    found
}

/// Child file descriptor mapped to the retained recording root on Linux
/// (matching Go's `ExtraFiles[0]` -> fd 3).
#[cfg(target_os = "linux")]
const RECORDING_ROOT_CHILD_FD: i32 = 3;

impl Command for OsCommand {
    fn bind_recording_root(
        &self,
        root: &RecordingRoot,
        sdp_path: &Path,
        output_path: &Path,
        sdp_name: &str,
        output_name: &str,
    ) -> Result<(), RecorderError> {
        if !sdp_path.is_absolute() || !output_path.is_absolute() {
            return Err(RecorderError::other(
                "recording process paths must be absolute",
            ));
        }
        #[cfg(windows)]
        {
            let _ = (root, sdp_name, output_name);
            Ok(())
        }
        #[cfg(target_os = "linux")]
        {
            // Keep FD_CLOEXEC set in the parent; `command-fds` dups this handle
            // onto child fd 3 post-fork so unrelated children never inherit it
            // and fd 0/1/2 collisions cannot occur.
            let dir_file = root.open_dot_std()?;
            let stable_sdp = format!("/proc/self/fd/{RECORDING_ROOT_CHILD_FD}/{sdp_name}");
            let stable_out = format!("/proc/self/fd/{RECORDING_ROOT_CHILD_FD}/{output_name}");
            let sdp_str = sdp_path.to_string_lossy();
            let out_str = output_path.to_string_lossy();

            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let found_sdp = replace_command_arg(&mut inner.args, &sdp_str, &stable_sdp);
            let found_out = replace_command_arg(&mut inner.args, &out_str, &stable_out);
            if !found_sdp || !found_out {
                drop(dir_file);
                return Err(RecorderError::other(
                    "recording paths are absent from ffmpeg arguments",
                ));
            }
            inner.bound_root = Some(dir_file);
            Ok(())
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = (root, sdp_name, output_name);
            Err(RecorderError::with_context(
                ErrorKind::InvalidConfig,
                format!(
                    "stable child recording paths are unsupported on {}",
                    std::env::consts::OS
                ),
            ))
        }
    }

    fn close_before_start(&self) -> Result<(), RecorderError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::close_bound_root_locked(&mut inner);
        Ok(())
    }

    fn stdin_pipe(&self) -> Result<Arc<dyn StdinWriter>, RecorderError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = Arc::new(OsStdinWriter {
            inner: Mutex::new(None),
        });
        inner.stdin_slot = Some(Arc::clone(&slot));
        Ok(slot)
    }

    fn start(&self) -> Result<(), RecorderError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if self.cancel.is_cancelled() {
            Self::close_bound_root_locked(&mut inner);
            return Err(RecorderError::sentinel(ErrorKind::Canceled));
        }
        let mut cmd = StdCommand::new(&inner.program);
        cmd.args(&inner.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        for (k, v) in &inner.env {
            cmd.env(k, v);
        }
        #[cfg(target_os = "linux")]
        if let Some(bound_root) = inner.bound_root.take() {
            use command_fds::{CommandFdExt, FdMapping};
            cmd.fd_mappings(vec![FdMapping {
                parent_fd: bound_root.into(),
                child_fd: RECORDING_ROOT_CHILD_FD,
            }])
            .map_err(|e| RecorderError::other(format!("mapping recording root fd: {e}")))?;
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                Self::close_bound_root_locked(&mut inner);
                return Err(RecorderError::other(e.to_string()));
            }
        };
        if let (Some(stdin), Some(slot)) = (child.stdin.take(), inner.stdin_slot.as_ref()) {
            *slot.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(stdin);
        }
        if let Some(mut stderr) = child.stderr.take() {
            inner.stderr_handle = Some(thread::spawn(move || {
                let mut captured = Vec::new();
                let mut buf = [0u8; 1024];
                loop {
                    match stderr.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let avail = 4096usize.saturating_sub(captured.len());
                            if avail > 0 {
                                captured.extend_from_slice(&buf[..n.min(avail)]);
                            }
                        }
                    }
                }
                captured
            }));
        }
        // Close parent's inherited directory fd now that child holds its own copy.
        Self::close_bound_root_locked(&mut inner);
        inner.child = Some(child);
        Ok(())
    }

    fn wait(&self) -> WaitOutcome {
        loop {
            let poll = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if self.cancel.is_cancelled() && !inner.killed_by_us {
                    inner.killed_by_us = true;
                    if let Some(ref mut child) = inner.child {
                        let _ = child.kill();
                    }
                }
                match inner.child.as_mut() {
                    Some(child) => match child.try_wait() {
                        Ok(Some(status)) => {
                            let stderr_handle = inner.stderr_handle.take();
                            let disarm = inner.cancel_disarm.take();
                            Self::close_bound_root_locked(&mut inner);
                            Some(Ok((status, stderr_handle, disarm)))
                        }
                        Ok(None) => None,
                        Err(e) => {
                            Self::close_bound_root_locked(&mut inner);
                            Some(Err(e))
                        }
                    },
                    None => {
                        return WaitOutcome::err(
                            RecorderError::other("process not started"),
                            false,
                        );
                    }
                }
            };
            match poll {
                None => thread::sleep(Duration::from_millis(5)),
                Some(Err(e)) => {
                    return WaitOutcome::err(RecorderError::other(e.to_string()), false);
                }
                Some(Ok((status, stderr_handle, disarm))) => {
                    if let Some(f) = disarm {
                        let _ = f();
                    }
                    let diag = stderr_handle
                        .and_then(|h| h.join().ok())
                        .unwrap_or_default();
                    if status.success() {
                        return WaitOutcome::ok();
                    }
                    let killed_exit =
                        status.code().is_none() || (cfg!(windows) && status.code() == Some(1));
                    let diag_text = String::from_utf8_lossy(&diag).trim().to_owned();
                    let msg = if diag_text.is_empty() {
                        format!("exit status {status}")
                    } else {
                        format!("exit status {status}: {diag_text}")
                    };
                    return WaitOutcome::err(RecorderError::other(msg), killed_exit);
                }
            }
        }
    }

    fn kill(&self) -> Result<(), RecorderError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.killed_by_us = true;
        if let Some(ref mut child) = inner.child {
            match child.kill() {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::InvalidInput => Ok(()),
                Err(e) => Err(RecorderError::other(e.to_string())),
            }
        } else {
            Ok(())
        }
    }
}

/// Default process launcher backed by [`OsCommand`] (`recorder.go:defaultExec`).
pub fn default_exec() -> ExecFunc {
    Arc::new(|cancel, name, args| Some(Arc::new(OsCommand::new(cancel, name, args))))
}

/// Shared process wait outcome published to both startup and monitor.
struct ProcessWait {
    done: Signal,
    outcome: Mutex<WaitOutcome>,
}

impl ProcessWait {
    fn new() -> Self {
        Self {
            done: Signal::new(),
            outcome: Mutex::new(WaitOutcome::ok()),
        }
    }

    fn complete(&self, outcome: WaitOutcome) {
        *self.outcome.lock().unwrap_or_else(|e| e.into_inner()) = outcome;
        self.done.trigger();
    }

    fn outcome(&self) -> WaitOutcome {
        self.outcome
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

type CancelDisarmFn = Box<dyn FnOnce() -> bool + Send>;

pub(crate) struct StartReservation {
    pub(crate) cancel: CancelToken,
    pub(crate) done: Signal,
    pub(crate) process_done: Mutex<Option<Signal>>,
    pub(crate) published: Mutex<Option<Arc<SessionHandle>>>,
    parent_disarm: Mutex<Option<CancelDisarmFn>>,
    cleanup_err: Mutex<Option<RecorderError>>,
    finish_once: Once,
}

impl StartReservation {
    pub(crate) fn new(parent: &CancelToken) -> Arc<Self> {
        let cancel = CancelToken::new();
        let child = cancel.clone();
        let parent_disarm = parent.after_cancel(move || child.cancel());
        Arc::new(Self {
            cancel,
            done: Signal::new(),
            process_done: Mutex::new(None),
            published: Mutex::new(None),
            parent_disarm: Mutex::new(Some(parent_disarm)),
            cleanup_err: Mutex::new(None),
            finish_once: Once::new(),
        })
    }

    pub(crate) fn finish(&self) {
        self.finish_once.call_once(|| {
            if let Some(disarm) = self
                .parent_disarm
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let _ = disarm();
            }
            self.cancel.cancel();
            self.done.trigger();
        });
    }

    fn set_cleanup_error(&self, err: Option<RecorderError>) {
        if let Some(err) = err {
            let mut guard = self.cleanup_err.lock().unwrap_or_else(|e| e.into_inner());
            *guard = RecorderError::join([guard.take(), Some(err)]);
        }
    }

    pub(crate) fn result(&self) -> Result<(), RecorderError> {
        match self
            .cleanup_err
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

impl Drop for StartReservation {
    fn drop(&mut self) {
        if let Some(disarm) = self
            .parent_disarm
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = disarm();
        }
    }
}

/// RAII guard that disarms a `CancelToken::after_cancel` callback on drop unless
/// explicitly disarmed earlier.
struct CancelDisarmGuard {
    disarm: Option<CancelDisarmFn>,
}

impl CancelDisarmGuard {
    fn new(disarm: CancelDisarmFn) -> Self {
        Self {
            disarm: Some(disarm),
        }
    }

    fn disarm(&mut self) -> bool {
        self.disarm.take().is_some_and(|f| f())
    }
}

impl Drop for CancelDisarmGuard {
    fn drop(&mut self) {
        if let Some(f) = self.disarm.take() {
            let _ = f();
        }
    }
}

/// RAII guard releasing an in-flight channel start slot on early return or panic
/// unless disarmed on ownership handoff.
struct StartSlotGuard<'a> {
    state: &'a Arc<(Mutex<RecorderState>, Condvar)>,
    channel_id: i64,
    reservation: Arc<StartReservation>,
    armed: bool,
}

impl<'a> StartSlotGuard<'a> {
    fn new(
        state: &'a Arc<(Mutex<RecorderState>, Condvar)>,
        channel_id: i64,
        reservation: Arc<StartReservation>,
    ) -> Self {
        Self {
            state,
            channel_id,
            reservation,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartSlotGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            release_start(self.state, self.channel_id, &self.reservation);
        }
    }
}

/// RAII guard cleaning up pre-launch recording root, created SDP/output files,
/// cancellation token, and unstarted command on early return or panic.
struct PreLaunchRootGuard {
    root: Arc<RecordingRoot>,
    created_files: Option<(String, String)>,
    process_cancel: Option<CancelToken>,
    cmd: Option<Arc<dyn Command>>,
    armed: bool,
}

impl PreLaunchRootGuard {
    fn new(root: Arc<RecordingRoot>) -> Self {
        Self {
            root,
            created_files: None,
            process_cancel: None,
            cmd: None,
            armed: true,
        }
    }

    fn set_created_files(&mut self, sdp_name: String, output_name: String) {
        self.created_files = Some((sdp_name, output_name));
    }

    fn set_process_cancel(&mut self, cancel: CancelToken) {
        self.process_cancel = Some(cancel);
    }

    fn set_cmd(&mut self, cmd: Arc<dyn Command>) {
        self.cmd = Some(cmd);
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.cmd = None;
        self.process_cancel = None;
    }

    fn cleanup_with_cause(&mut self, cause: RecorderError) -> RecorderError {
        self.armed = false;
        if let Some(cancel) = self.process_cancel.take() {
            cancel.cancel();
        }
        let cmd_err = self.cmd.take().and_then(|c| c.close_before_start().err());
        let file_err = self
            .created_files
            .take()
            .and_then(|(sdp, out)| cleanup_failed_recording_files(&self.root, &sdp, &out).err());
        let close_err = self.root.close().err();
        RecorderError::join([Some(cause), cmd_err, file_err, close_err]).unwrap()
    }
}

impl Drop for PreLaunchRootGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(cancel) = self.process_cancel.take() {
            cancel.cancel();
        }
        if let Some(cmd) = self.cmd.take() {
            let _ = cmd.close_before_start();
        }
        if let Some((sdp, out)) = self.created_files.take() {
            let _ = cleanup_failed_recording_files(&self.root, &sdp, &out);
        }
        let _ = self.root.close();
    }
}

/// RAII guard for the post-launch startup window before atomic handoff: if a
/// panic unwinds before handoff, kills the launched subprocess, closes stdin,
/// removes partial artifacts, and closes the root.
struct PostLaunchGuard {
    cmd: Arc<dyn Command>,
    stdin: Arc<dyn StdinWriter>,
    process_cancel: CancelToken,
    root: Arc<RecordingRoot>,
    sdp_name: String,
    output_name: String,
    armed: bool,
}

impl PostLaunchGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PostLaunchGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.process_cancel.cancel();
        let _ = self.stdin.close();
        let _ = self.cmd.kill();
        let _ = cleanup_failed_recording_files(&self.root, &self.sdp_name, &self.output_name);
        let _ = self.root.close();
    }
}

/// Immutable snapshot returned to callers by [`Recorder::start`] /
/// [`crate::ChannelRecorder::start`]. Mutating fields on `Session` cannot
/// redirect internal cleanup (`TestReturnedSessionMutationCannotRedirectCleanup`).
#[derive(Clone)]
pub struct Session {
    pub channel_id: i64,
    pub file_path: PathBuf,
    pub started_at: Time,
    pub(crate) done: Signal,
    pub(crate) handle: Option<Arc<SessionHandle>>,
}

impl Session {
    /// Returns a signal triggered after capture and subprocess cleanup finish.
    pub fn done(&self) -> &Signal {
        &self.done
    }

    /// Returns the internal SDP path (for tests/diagnostics).
    pub fn sdp_path(&self) -> Option<PathBuf> {
        self.handle.as_ref().map(|h| h.sdp_path.clone())
    }

    /// Returns the unique tap ID registered with the router.
    pub fn tap_id(&self) -> Option<String> {
        self.handle.as_ref().map(|h| h.tap_id.clone())
    }
}

pub(crate) struct SessionHandle {
    pub(crate) channel_id: i64,
    pub(crate) file_path: PathBuf,
    pub(crate) audio_tap: Option<Arc<Tap>>,
    pub(crate) video_tap: Option<Arc<BufferedTap>>,
    root: Arc<RecordingRoot>,
    router: Arc<dyn TapRouter>,
    pub(crate) tap_id: String,
    pub(crate) sdp_path: PathBuf,
    sdp_name: String,
    output_name: String,
    cmd: Arc<dyn Command>,
    stdin: Arc<dyn StdinWriter>,
    cancel: CancelToken,
    pub(crate) done: Signal,
    process_done: Signal,

    stopping: AtomicBool,
    pub(crate) discard_empty: AtomicBool,
    forced_stop: AtomicBool,
    hard_timed_out: AtomicBool,

    stop_once: Once,
    unregister_once: Once,
    control_once: Once,
    close_taps_once: Once,
    abort_taps_once: Once,
    finalize_once: Once,

    unregister_done: Signal,
    control_done: Signal,
    taps_done: Signal,
    abort_done: Signal,
    kill_done: Signal,
    kill_state: Mutex<(bool, bool)>, // (launched, finalized)

    results: Mutex<SessionResults>,
}

#[derive(Default)]
struct SessionResults {
    wait_outcome: Option<WaitOutcome>,
    kill_err: Option<RecorderError>,
    tap_close_err: Option<RecorderError>,
    cleanup_err: Option<RecorderError>,
}

impl SessionHandle {
    pub(crate) fn request_stop(self: &Arc<Self>) {
        self.stopping.store(true, Ordering::SeqCst);
        self.stop_once.call_once(|| {
            self.unregister();
            if self.discard_empty.load(Ordering::SeqCst) {
                self.abort_taps();
                self.close_control(false);
                self.start_kill();
                return;
            }
            self.close_taps_gracefully();
            self.close_control(true);
        });
    }

    fn unregister(self: &Arc<Self>) {
        self.unregister_once.call_once(|| {
            let this = Arc::clone(self);
            thread::spawn(move || {
                this.router.remove_tap(&this.tap_id);
                this.unregister_done.trigger();
            });
        });
    }

    fn unregister_after(self: &Arc<Self>, registered: Signal) {
        self.unregister_once.call_once(|| {
            let this = Arc::clone(self);
            thread::spawn(move || {
                registered.wait();
                this.router.remove_tap(&this.tap_id);
                this.unregister_done.trigger();
            });
        });
    }

    fn close_control(self: &Arc<Self>, graceful: bool) {
        self.control_once.call_once(|| {
            let this = Arc::clone(self);
            thread::spawn(move || {
                if graceful {
                    this.taps_done.wait();
                    if let Err(e) = this.stdin.write_all(b"q") {
                        this.add_cleanup_error(RecorderError::wrap("requesting ffmpeg quit", e));
                    }
                    if let Some(ref tap) = this.audio_tap
                        && let Err(e) = tap.end_input()
                    {
                        this.add_cleanup_error(e);
                    }
                    if let Some(ref vtap) = this.video_tap
                        && let Err(e) = vtap.tap().end_input()
                    {
                        this.add_cleanup_error(e);
                    }
                }
                if let Err(e) = this.stdin.close() {
                    this.add_cleanup_error(RecorderError::wrap("closing ffmpeg stdin", e));
                }
                this.control_done.trigger();
            });
        });
    }

    fn close_taps_gracefully(self: &Arc<Self>) {
        self.close_taps_once.call_once(|| {
            let this = Arc::clone(self);
            thread::spawn(move || {
                let mut errs: Vec<Option<RecorderError>> = Vec::new();
                if let Some(ref tap) = this.audio_tap
                    && let Err(e) = tap.close()
                {
                    errs.push(Some(RecorderError::wrap("closing audio tap", e)));
                }
                if let Some(ref vtap) = this.video_tap
                    && let Err(e) = vtap.close()
                {
                    errs.push(Some(RecorderError::wrap("draining video tap", e)));
                }
                if let Some(joined) = RecorderError::join(errs) {
                    this.add_tap_close_error(joined);
                }
                this.taps_done.trigger();
            });
        });
    }

    fn abort_taps(self: &Arc<Self>) {
        self.close_taps_gracefully();
        self.abort_taps_once.call_once(|| {
            let this = Arc::clone(self);
            thread::spawn(move || {
                let mut errs: Vec<Option<RecorderError>> = Vec::new();
                if let Some(ref tap) = this.audio_tap
                    && let Err(e) = tap.close()
                {
                    errs.push(Some(RecorderError::wrap("aborting audio tap", e)));
                }
                if let Some(ref vtap) = this.video_tap
                    && let Err(e) = vtap.abort()
                {
                    errs.push(Some(RecorderError::wrap("aborting video tap", e)));
                }
                if let Some(joined) = RecorderError::join(errs) {
                    this.add_tap_close_error(joined);
                }
                this.abort_done.trigger();
            });
        });
    }

    fn start_kill(self: &Arc<Self>) {
        {
            let mut ks = self.kill_state.lock().unwrap_or_else(|e| e.into_inner());
            if ks.0 || ks.1 {
                return;
            }
            ks.0 = true;
        }
        let this = Arc::clone(self);
        thread::spawn(move || {
            let err = this.cmd.kill().err();
            if let Some(e) = err {
                let mut res = this.results.lock().unwrap_or_else(|e| e.into_inner());
                res.kill_err = RecorderError::join([res.kill_err.take(), Some(e)]);
            }
            this.kill_done.trigger();
        });
    }

    fn await_kill(&self) {
        {
            let mut ks = self.kill_state.lock().unwrap_or_else(|e| e.into_inner());
            if !ks.0 {
                ks.1 = true;
                self.kill_done.trigger();
            }
        }
        self.kill_done.wait();
    }

    fn add_tap_close_error(&self, err: RecorderError) {
        let mut res = self.results.lock().unwrap_or_else(|e| e.into_inner());
        res.tap_close_err = RecorderError::join([res.tap_close_err.take(), Some(err)]);
    }

    fn add_cleanup_error(&self, err: RecorderError) {
        let mut res = self.results.lock().unwrap_or_else(|e| e.into_inner());
        res.cleanup_err = RecorderError::join([res.cleanup_err.take(), Some(err)]);
    }

    pub(crate) fn result(&self) -> Result<(), RecorderError> {
        let res = self.results.lock().unwrap_or_else(|e| e.into_inner());
        let wait_err = res.wait_outcome.as_ref().and_then(|o| {
            let err = o.error.as_ref()?;
            if self.discard_empty.load(Ordering::SeqCst) && o.killed_exit {
                return None;
            }
            Some(RecorderError::wrap("ffmpeg exited", err.clone()))
        });
        match RecorderError::join([
            wait_err,
            res.kill_err.clone(),
            res.tap_close_err.clone(),
            res.cleanup_err.clone(),
        ]) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn stop_result(&self) -> Result<(), RecorderError> {
        let base = self.result().err();
        if self.forced_stop.load(Ordering::SeqCst) {
            return Err(RecorderError::join([
                Some(RecorderError::sentinel(ErrorKind::StopTimeout)),
                base,
            ])
            .unwrap());
        }
        match base {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

pub(crate) struct RecorderState {
    pub(crate) sessions: HashMap<i64, Arc<SessionHandle>>,
    pub(crate) starting: HashMap<i64, Arc<StartReservation>>,
    pub(crate) closed: bool,
    pub(crate) active_starts: usize,
}

/// Manages FFmpeg recording subprocesses, one per channel (`recorder.go:Recorder`).
pub struct Recorder {
    pub(crate) cfg: Config,
    on_error: Option<ErrorObserverFn>,
    exec: Mutex<Option<ExecFunc>>,
    pub(crate) state: Arc<(Mutex<RecorderState>, Condvar)>,
    next_tap: AtomicU64,
    close_once: Once,
    close_err: Mutex<Option<RecorderError>>,
    stop_grace_period: Mutex<Duration>,
    kill_wait: Mutex<Duration>,
    now: Mutex<Arc<dyn Fn() -> Time + Send + Sync>>,
}

impl Recorder {
    /// Constructs a [`Recorder`] with defaults applied (`recorder.go:New`).
    pub fn new(cfg: Config, observers: Option<Observers>) -> Self {
        Self {
            cfg: cfg.with_defaults(),
            on_error: observers.and_then(|o| o.on_error),
            exec: Mutex::new(Some(default_exec())),
            state: Arc::new((
                Mutex::new(RecorderState {
                    sessions: HashMap::new(),
                    starting: HashMap::new(),
                    closed: false,
                    active_starts: 0,
                }),
                Condvar::new(),
            )),
            next_tap: AtomicU64::new(0),
            close_once: Once::new(),
            close_err: Mutex::new(None),
            stop_grace_period: Mutex::new(DEFAULT_STOP_GRACE_PERIOD),
            kill_wait: Mutex::new(DEFAULT_KILL_WAIT),
            now: Mutex::new(Arc::new(system_time)),
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Overrides the process launcher (for testing).
    pub fn set_exec(&self, exec: Option<ExecFunc>) {
        *self.exec.lock().unwrap_or_else(|e| e.into_inner()) = exec;
    }

    /// Overrides the stop grace period (for testing).
    pub fn set_stop_grace_period(&self, dur: Duration) {
        *self
            .stop_grace_period
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = dur;
    }

    /// Overrides the kill wait duration (for testing).
    pub fn set_kill_wait(&self, dur: Duration) {
        *self.kill_wait.lock().unwrap_or_else(|e| e.into_inner()) = dur;
    }

    /// Overrides the clock used for filename timestamps (for testing).
    pub fn set_clock(&self, clock: Arc<dyn Fn() -> Time + Send + Sync>) {
        *self.now.lock().unwrap_or_else(|e| e.into_inner()) = clock;
    }

    pub(crate) fn report_error(&self, operation: &str) {
        if let Some(ref cb) = self.on_error {
            cb(operation);
        }
    }

    pub(crate) fn stop_grace(&self) -> Duration {
        let d = *self
            .stop_grace_period
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if d.is_zero() {
            DEFAULT_STOP_GRACE_PERIOD
        } else {
            d
        }
    }

    pub(crate) fn kill_wait_dur(&self) -> Duration {
        let d = *self.kill_wait.lock().unwrap_or_else(|e| e.into_inner());
        if d.is_zero() { DEFAULT_KILL_WAIT } else { d }
    }

    /// Builds the default dual-stream FFmpeg arguments (`Recorder.buildArgs`).
    pub fn build_args(&self, sdp_path: &str, out_path: &str) -> Vec<String> {
        build_args(&self.cfg, sdp_path, out_path)
    }

    /// Builds FFmpeg arguments for `"audio"`, `"video"`, or `""` (both).
    pub fn build_stream_args(&self, sdp_path: &str, out_path: &str, kind: &str) -> Vec<String> {
        build_stream_args(&self.cfg, sdp_path, out_path, kind)
    }

    /// Starts recording `channel_id` (`Recorder.Start`).
    pub fn start(
        &self,
        cancel: &CancelToken,
        channel_id: i64,
        router: Arc<dyn TapRouter>,
    ) -> Result<Session, RecorderError> {
        self.start_internal(cancel, channel_id, router, "", None, None)
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn start_internal(
        &self,
        cancel: &CancelToken,
        channel_id: i64,
        router: Arc<dyn TapRouter>,
        kind: &str,
        expected_root: Option<&RecordingRoot>,
        reserve: Option<&mut dyn FnMut(&str) -> Result<(), RecorderError>>,
    ) -> Result<Session, RecorderError> {
        let res = self.start_inner(cancel, channel_id, router, kind, expected_root, reserve);
        if res.is_err() {
            self.report_error("start");
        }
        res
    }

    #[allow(clippy::type_complexity)]
    fn start_inner(
        &self,
        cancel: &CancelToken,
        channel_id: i64,
        router: Arc<dyn TapRouter>,
        kind: &str,
        expected_root: Option<&RecordingRoot>,
        reserve: Option<&mut dyn FnMut(&str) -> Result<(), RecorderError>>,
    ) -> Result<Session, RecorderError> {
        if !self.cfg.enabled {
            return Err(RecorderError::sentinel(ErrorKind::Disabled));
        }
        if cancel.is_cancelled() {
            return Err(RecorderError::wrap(
                "recording request canceled",
                RecorderError::sentinel(ErrorKind::Canceled),
            ));
        }
        if channel_id <= 0 {
            return Err(RecorderError::with_context(
                ErrorKind::InvalidConfig,
                "channel ID must be positive",
            ));
        }
        self.cfg.validate()?;
        let exec = self
            .exec
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| {
                RecorderError::with_context(ErrorKind::InvalidConfig, "process launcher is nil")
            })?;
        let recording_dir = abs_clean_path(Path::new(&self.cfg.dir))?;

        let start_state = {
            let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                return Err(RecorderError::sentinel(ErrorKind::Closed));
            }
            if st.sessions.contains_key(&channel_id) || st.starting.contains_key(&channel_id) {
                return Err(RecorderError::sentinel(ErrorKind::AlreadyRecording));
            }
            if (st.sessions.len() + st.starting.len()) as i64 >= self.cfg.max_concurrent {
                return Err(RecorderError::sentinel(ErrorKind::Capacity));
            }
            let reservation = StartReservation::new(cancel);
            st.starting.insert(channel_id, Arc::clone(&reservation));
            st.active_starts += 1;
            reservation
        };

        let mut slot_guard = StartSlotGuard::new(&self.state, channel_id, Arc::clone(&start_state));

        let root = Arc::new(open_recording_root(&recording_dir)?);
        let mut root_guard = PreLaunchRootGuard::new(Arc::clone(&root));

        if let Some(exp) = expected_root
            && !same_recording_root(exp, &root)?
        {
            return Err(RecorderError::other(
                "recording directory changed during channel session",
            ));
        }

        let audio_port = if kind != "video" {
            free_udp_port_avoiding(0)
                .map_err(|e| RecorderError::wrap("allocating audio port", e))?
        } else {
            0
        };
        let video_port = if kind != "audio" {
            free_udp_port_avoiding(audio_port)
                .map_err(|e| RecorderError::wrap("allocating video port", e))?
        } else {
            0
        };

        let started_at = (self.now.lock().unwrap_or_else(|e| e.into_inner()))();
        let sdp = build_stream_sdp(audio_port, video_port, kind);
        let created = create_recording_paths(
            &root,
            &recording_dir,
            channel_id,
            started_at,
            &self.cfg.format,
            &sdp,
        )?;
        root_guard.set_created_files(created.sdp_name.clone(), created.output_name.clone());

        if start_state.cancel.is_cancelled() {
            return Err(root_guard.cleanup_with_cause(self.start_cancellation_error(
                RecorderError::wrap(
                    "recording startup canceled",
                    RecorderError::sentinel(ErrorKind::Canceled),
                ),
            )));
        }
        if let Err(e) = verify_recording_root(&recording_dir, &root) {
            return Err(root_guard.cleanup_with_cause(e));
        }
        if let Some(reserve_fn) = reserve
            && let Err(e) = reserve_fn(&created.output_name)
        {
            return Err(root_guard.cleanup_with_cause(e));
        }

        let process_cancel = CancelToken::new();
        root_guard.set_process_cancel(process_cancel.clone());
        let pc_clone = process_cancel.clone();
        let mut stop_startup_cancellation =
            CancelDisarmGuard::new(start_state.cancel.after_cancel(move || {
                pc_clone.cancel();
            }));
        let args = self.build_stream_args(
            &created.sdp_path.to_string_lossy(),
            &created.out_path.to_string_lossy(),
            kind,
        );
        let Some(cmd) = exec(&process_cancel, &self.cfg.ffmpeg_path, &args) else {
            let _ = stop_startup_cancellation.disarm();
            return Err(root_guard.cleanup_with_cause(RecorderError::with_context(
                ErrorKind::InvalidConfig,
                "process launcher returned nil",
            )));
        };
        root_guard.set_cmd(Arc::clone(&cmd));

        if let Err(bind_err) = cmd.bind_recording_root(
            &root,
            &created.sdp_path,
            &created.out_path,
            &created.sdp_name,
            &created.output_name,
        ) {
            return Err(root_guard.cleanup_with_cause(RecorderError::wrap(
                "binding ffmpeg to recording root",
                bind_err,
            )));
        }

        let stdin = match cmd.stdin_pipe() {
            Ok(s) => s,
            Err(e) => {
                return Err(root_guard.cleanup_with_cause(RecorderError::wrap("ffmpeg stdin", e)));
            }
        };

        if let Err(start_err) = cmd.start() {
            let pipe_err = stdin.close().err();
            return Err(root_guard.cleanup_with_cause(
                RecorderError::join([
                    Some(RecorderError::wrap("starting ffmpeg", start_err)),
                    pipe_err,
                ])
                .unwrap(),
            ));
        }

        root_guard.disarm();
        let mut post_launch_guard = PostLaunchGuard {
            cmd: Arc::clone(&cmd),
            stdin: Arc::clone(&stdin),
            process_cancel: process_cancel.clone(),
            root: Arc::clone(&root),
            sdp_name: created.sdp_name.clone(),
            output_name: created.output_name.clone(),
            armed: true,
        };

        let process_result = Arc::new(ProcessWait::new());
        *start_state
            .process_done
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(process_result.done.clone());
        {
            let cmd_wait = Arc::clone(&cmd);
            let pr_wait = Arc::clone(&process_result);
            thread::spawn(move || {
                let outcome = cmd_wait.wait();
                pr_wait.complete(outcome);
            });
        }

        let kill_wait = self.kill_wait_dur();
        let state_arc = Arc::clone(&self.state);
        let mut abort_post_launch = |cause: Option<RecorderError>,
                                     kill: bool,
                                     extra_session: Option<Arc<SessionHandle>>,
                                     extra_waits: Vec<Signal>|
         -> RecorderError {
            post_launch_guard.disarm();
            slot_guard.disarm();
            let cleanup_done = Signal::new();
            let cleanup_err_slot: Arc<Mutex<Option<RecorderError>>> = Arc::new(Mutex::new(None));
            {
                let cmd_c = Arc::clone(&cmd);
                let stdin_c = Arc::clone(&stdin);
                let pc_c = process_cancel.clone();
                let pd_c = process_result.done.clone();
                let root_c = Arc::clone(&root);
                let sdp_n = created.sdp_name.clone();
                let out_n = created.output_name.clone();
                let cleanup_done_c = cleanup_done.clone();
                let cleanup_err_c = Arc::clone(&cleanup_err_slot);
                thread::spawn(move || {
                    pc_c.cancel();
                    let stdin_err = Arc::new(Mutex::new(None));
                    let stdin_err_t = Arc::clone(&stdin_err);
                    let stdin_t = thread::spawn(move || {
                        if let Err(e) = stdin_c.close() {
                            *stdin_err_t.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(RecorderError::wrap("closing ffmpeg stdin", e));
                        }
                    });
                    let kill_err = Arc::new(Mutex::new(None));
                    let kill_t = if kill {
                        let kill_err_t = Arc::clone(&kill_err);
                        Some(thread::spawn(move || {
                            if let Err(e) = cmd_c.kill() {
                                *kill_err_t.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(RecorderError::wrap("killing ffmpeg", e));
                            }
                        }))
                    } else {
                        None
                    };
                    pd_c.wait();
                    let mut art_err = cleanup_failed_recording_files(&root_c, &sdp_n, &out_n).err();
                    if let Err(e) = root_c.close() {
                        art_err = RecorderError::join([
                            art_err,
                            Some(RecorderError::wrap("closing recording root", e)),
                        ]);
                    }
                    let _ = stdin_t.join();
                    if let Some(kt) = kill_t {
                        let _ = kt.join();
                    }
                    for w in extra_waits {
                        w.wait();
                    }
                    let extra_err = extra_session.and_then(|s| s.result().err());
                    let joined = RecorderError::join([
                        stdin_err.lock().unwrap_or_else(|e| e.into_inner()).take(),
                        kill_err.lock().unwrap_or_else(|e| e.into_inner()).take(),
                        art_err,
                        extra_err,
                    ]);
                    *cleanup_err_c.lock().unwrap_or_else(|e| e.into_inner()) = joined;
                    cleanup_done_c.trigger();
                });
            }

            if cleanup_done.wait_timeout(kill_wait) {
                let cerr = cleanup_err_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                start_state.set_cleanup_error(cerr.clone());
                release_start(&state_arc, channel_id, &start_state);
                RecorderError::join([cause, cerr])
                    .unwrap_or_else(|| RecorderError::other("recording startup aborted"))
            } else {
                // Cleanup continues asynchronously while keeping channel_id reserved.
                let st_bg = Arc::clone(&state_arc);
                let ss_bg = Arc::clone(&start_state);
                let cd_bg = cleanup_done.clone();
                let ce_bg = Arc::clone(&cleanup_err_slot);
                thread::spawn(move || {
                    cd_bg.wait();
                    let cerr = ce_bg.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    ss_bg.set_cleanup_error(cerr.clone());
                    if let Some(err) = cerr {
                        tracing::warn!(channel_id, error = %err, "late recording startup cleanup failed");
                    }
                    release_start(&st_bg, channel_id, &ss_bg);
                });
                RecorderError::join([
                    cause,
                    Some(RecorderError::sentinel(ErrorKind::StartupCleanupTimeout)),
                ])
                .unwrap()
            }
        };

        if let Err(e) = verify_recording_root(&recording_dir, &root) {
            return Err(abort_post_launch(
                Some(RecorderError::wrap(
                    "recording root changed while starting ffmpeg",
                    e,
                )),
                true,
                None,
                Vec::new(),
            ));
        }

        let audio_tap = if kind != "video" {
            match Tap::new(audio_port) {
                Ok(t) => Some(Arc::new(t)),
                Err(e) => {
                    return Err(abort_post_launch(
                        Some(RecorderError::wrap("audio tap", e)),
                        true,
                        None,
                        Vec::new(),
                    ));
                }
            }
        } else {
            None
        };
        let video_tap = if kind != "audio" {
            match BufferedTap::new(video_port, VIDEO_RING_BYTES) {
                Ok(t) => Some(Arc::new(t)),
                Err(e) => {
                    if let Some(ref at) = audio_tap {
                        let _ = at.close();
                    }
                    return Err(abort_post_launch(
                        Some(RecorderError::wrap("video tap", e)),
                        true,
                        None,
                        Vec::new(),
                    ));
                }
            }
        } else {
            None
        };

        if start_state.cancel.is_cancelled() {
            if let Some(ref at) = audio_tap {
                let _ = at.close();
            }
            if let Some(ref vt) = video_tap {
                let _ = vt.abort();
            }
            return Err(abort_post_launch(
                Some(self.start_cancellation_error(RecorderError::wrap(
                    "recording request canceled during startup",
                    RecorderError::sentinel(ErrorKind::Canceled),
                ))),
                true,
                None,
                Vec::new(),
            ));
        }

        if process_result.done.is_signaled() {
            if let Some(ref at) = audio_tap {
                let _ = at.close();
            }
            if let Some(ref vt) = video_tap {
                let _ = vt.abort();
            }
            let wait_err = process_result.outcome().error;
            let cause = match wait_err {
                Some(e) => RecorderError::wrap("ffmpeg exited during startup", e),
                None => RecorderError::other("ffmpeg exited during startup"),
            };
            return Err(abort_post_launch(Some(cause), false, None, Vec::new()));
        }

        let tap_gen = self.next_tap.fetch_add(1, Ordering::SeqCst) + 1;
        let handle = Arc::new(SessionHandle {
            channel_id,
            file_path: created.out_path.clone(),
            audio_tap: audio_tap.clone(),
            video_tap: video_tap.clone(),
            root: Arc::clone(&root),
            router: Arc::clone(&router),
            tap_id: tap_id(channel_id, tap_gen),
            sdp_path: created.sdp_path,
            sdp_name: created.sdp_name.clone(),
            output_name: created.output_name.clone(),
            cmd: Arc::clone(&cmd),
            stdin: Arc::clone(&stdin),
            cancel: process_cancel.clone(),
            done: Signal::new(),
            process_done: process_result.done.clone(),
            stopping: AtomicBool::new(false),
            discard_empty: AtomicBool::new(false),
            forced_stop: AtomicBool::new(false),
            hard_timed_out: AtomicBool::new(false),
            stop_once: Once::new(),
            unregister_once: Once::new(),
            control_once: Once::new(),
            close_taps_once: Once::new(),
            abort_taps_once: Once::new(),
            finalize_once: Once::new(),
            unregister_done: Signal::new(),
            control_done: Signal::new(),
            taps_done: Signal::new(),
            abort_done: Signal::new(),
            kill_done: Signal::new(),
            kill_state: Mutex::new((false, false)),
            results: Mutex::new(SessionResults::default()),
        });

        let add_done = Signal::new();
        {
            let router_c = Arc::clone(&router);
            let tid = handle.tap_id.clone();
            let at_w: Option<Arc<dyn TrackWriter>> = audio_tap
                .as_ref()
                .map(|t| Arc::clone(t) as Arc<dyn TrackWriter>);
            let vt_w: Option<Arc<dyn TrackWriter>> = video_tap
                .as_ref()
                .map(|t| Arc::clone(t) as Arc<dyn TrackWriter>);
            let add_done_c = add_done.clone();
            thread::spawn(move || {
                router_c.add_tap(channel_id, &tid, at_w, vt_w);
                add_done_c.trigger();
            });
        }

        // Wait until add_done, process_result.done, or start_state.cancel fires.
        loop {
            if add_done.is_signaled() {
                break;
            }
            if process_result.done.is_signaled() {
                handle.unregister_after(add_done);
                handle.abort_taps();
                let wait_err = process_result.outcome().error;
                let cause = match wait_err {
                    Some(e) => RecorderError::wrap("ffmpeg exited while registering taps", e),
                    None => RecorderError::other("ffmpeg exited while registering taps"),
                };
                return Err(abort_post_launch(
                    Some(cause),
                    false,
                    Some(Arc::clone(&handle)),
                    vec![
                        handle.unregister_done.clone(),
                        handle.taps_done.clone(),
                        handle.abort_done.clone(),
                    ],
                ));
            }
            if start_state.cancel.is_cancelled() {
                handle.unregister_after(add_done);
                handle.abort_taps();
                return Err(abort_post_launch(
                    Some(self.start_cancellation_error(RecorderError::wrap(
                        "recording request canceled while registering taps",
                        RecorderError::sentinel(ErrorKind::Canceled),
                    ))),
                    true,
                    Some(Arc::clone(&handle)),
                    vec![
                        handle.unregister_done.clone(),
                        handle.taps_done.clone(),
                        handle.abort_done.clone(),
                    ],
                ));
            }
            let _ = add_done.wait_timeout(Duration::from_millis(2));
        }

        if process_result.done.is_signaled() {
            handle.unregister();
            handle.abort_taps();
            let wait_err = process_result.outcome().error;
            let cause = match wait_err {
                Some(e) => RecorderError::wrap("ffmpeg exited while registering taps", e),
                None => RecorderError::other("ffmpeg exited while registering taps"),
            };
            return Err(abort_post_launch(
                Some(cause),
                false,
                Some(Arc::clone(&handle)),
                vec![
                    handle.unregister_done.clone(),
                    handle.taps_done.clone(),
                    handle.abort_done.clone(),
                ],
            ));
        }

        if start_state.cancel.is_cancelled() {
            handle.unregister();
            handle.abort_taps();
            return Err(abort_post_launch(
                Some(self.start_cancellation_error(RecorderError::wrap(
                    "recording request canceled after registering taps",
                    RecorderError::sentinel(ErrorKind::Canceled),
                ))),
                true,
                Some(Arc::clone(&handle)),
                vec![
                    handle.unregister_done.clone(),
                    handle.taps_done.clone(),
                    handle.abort_done.clone(),
                ],
            ));
        }

        // Atomic handoff from startup reservation to active session under lock.
        {
            let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
            let disarmed = stop_startup_cancellation.disarm();
            if !disarmed {
                drop(st);
                handle.unregister();
                handle.abort_taps();
                return Err(abort_post_launch(
                    Some(self.start_cancellation_error(RecorderError::wrap(
                        "recording request canceled at publication",
                        RecorderError::sentinel(ErrorKind::Canceled),
                    ))),
                    true,
                    Some(Arc::clone(&handle)),
                    vec![
                        handle.unregister_done.clone(),
                        handle.taps_done.clone(),
                        handle.abort_done.clone(),
                    ],
                ));
            }
            if st.closed {
                drop(st);
                handle.unregister();
                handle.abort_taps();
                return Err(abort_post_launch(
                    Some(RecorderError::sentinel(ErrorKind::Closed)),
                    true,
                    Some(Arc::clone(&handle)),
                    vec![
                        handle.unregister_done.clone(),
                        handle.taps_done.clone(),
                        handle.abort_done.clone(),
                    ],
                ));
            }
            st.sessions.insert(channel_id, Arc::clone(&handle));
            *start_state
                .published
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&handle));
            st.starting.remove(&channel_id);
            st.active_starts = st.active_starts.saturating_sub(1);
            if st.active_starts == 0 {
                self.state.1.notify_all();
            }
        }
        drop(abort_post_launch);
        post_launch_guard.disarm();
        slot_guard.disarm();
        start_state.finish();

        // Spawn monitor thread to finalize the session once the process exits.
        {
            let state_m = Arc::clone(&self.state);
            let handle_m = Arc::clone(&handle);
            let pr_m = Arc::clone(&process_result);
            let max_seconds = self.cfg.max_seconds;
            let on_error_m = self.on_error.clone();
            thread::spawn(move || {
                monitor_session(state_m, handle_m, pr_m, max_seconds, on_error_m);
            });
        }

        tracing::info!(channel_id, output = %created.out_path.display(), "recording started");
        Ok(Session {
            channel_id,
            file_path: created.out_path,
            started_at,
            done: handle.done.clone(),
            handle: Some(handle),
        })
    }

    fn start_cancellation_error(&self, cause: RecorderError) -> RecorderError {
        let closed = self
            .state
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed;
        if closed {
            RecorderError::join([
                Some(RecorderError::sentinel(ErrorKind::Closed)),
                Some(cause),
            ])
            .unwrap()
        } else {
            cause
        }
    }

    /// Stops recording `channel_id` (`Recorder.Stop`).
    pub fn stop(&self, channel_id: i64) -> Result<(), RecorderError> {
        self.stop_context(&CancelToken::new(), channel_id)
    }

    /// Stops the recording captured at entry with cancellation support
    /// (`Recorder.StopContext`).
    pub fn stop_context(&self, cancel: &CancelToken, channel_id: i64) -> Result<(), RecorderError> {
        let res = self.stop_context_inner(cancel, channel_id);
        if res.is_err() {
            self.report_error("stop");
        }
        res
    }

    fn stop_context_inner(
        &self,
        cancel: &CancelToken,
        channel_id: i64,
    ) -> Result<(), RecorderError> {
        let (session, starting) = {
            let st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
            let s = st.sessions.get(&channel_id).cloned();
            let start = st.starting.get(&channel_id).cloned();
            if s.is_none()
                && let Some(ref res) = start
            {
                res.cancel.cancel();
            }
            (s, start)
        };
        if let Some(s) = session {
            return self.stop_session_context(cancel, &s);
        }
        let Some(starting) = starting else {
            return Err(RecorderError::sentinel(ErrorKind::NotRecording));
        };
        let deadline = Instant::now() + self.kill_wait_dur();
        loop {
            if starting.done.is_signaled() {
                let published = starting
                    .published
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(s) = published {
                    return self.stop_session_context(cancel, &s);
                }
                return starting.result();
            }
            if cancel.is_cancelled() {
                return Err(RecorderError::sentinel(ErrorKind::Canceled));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RecorderError::join([
                    Some(RecorderError::sentinel(ErrorKind::StopTimeout)),
                    Some(RecorderError::other(
                        "recording startup cleanup remains in progress; channel stays reserved",
                    )),
                ])
                .unwrap());
            }
            let _ = starting
                .done
                .wait_timeout((deadline - now).min(Duration::from_millis(2)));
        }
    }

    pub(crate) fn stop_session(&self, s: &Arc<SessionHandle>) -> Result<(), RecorderError> {
        self.stop_session_context(&CancelToken::new(), s)
    }

    fn stop_session_context(
        &self,
        cancel: &CancelToken,
        s: &Arc<SessionHandle>,
    ) -> Result<(), RecorderError> {
        let grace_deadline = Instant::now() + self.stop_grace();
        s.request_stop();
        loop {
            if cancel.is_cancelled() {
                s.forced_stop.store(true, Ordering::SeqCst);
                s.abort_taps();
                s.cancel.cancel();
                s.start_kill();
                return Err(RecorderError::sentinel(ErrorKind::Canceled));
            }
            if s.done.is_signaled() {
                tracing::info!(channel_id = s.channel_id, output = %s.file_path.display(), "recording stopped");
                return s.stop_result();
            }
            let now = Instant::now();
            if now >= grace_deadline {
                break;
            }
            let _ = s
                .done
                .wait_timeout((grace_deadline - now).min(Duration::from_millis(2)));
        }

        s.forced_stop.store(true, Ordering::SeqCst);
        s.abort_taps();
        let kill_deadline = Instant::now() + self.kill_wait_dur();
        s.cancel.cancel();
        if s.process_done.is_signaled() {
            tracing::warn!(
                channel_id = s.channel_id,
                "recording cleanup exceeded grace period"
            );
        } else {
            tracing::warn!(
                channel_id = s.channel_id,
                "ffmpeg did not exit in time, killing"
            );
            s.start_kill();
        }
        loop {
            if s.done.is_signaled() {
                return s.stop_result();
            }
            if cancel.is_cancelled() {
                return Err(RecorderError::sentinel(ErrorKind::Canceled));
            }
            let now = Instant::now();
            if now >= kill_deadline {
                s.hard_timed_out.store(true, Ordering::SeqCst);
                return Err(RecorderError::join([
                    Some(RecorderError::sentinel(ErrorKind::StopTimeout)),
                    Some(RecorderError::other(
                        "recording cleanup remains in progress; channel stays reserved until process and collaborators are reaped",
                    )),
                ])
                .unwrap());
            }
            let _ = s
                .done
                .wait_timeout((kill_deadline - now).min(Duration::from_millis(2)));
        }
    }

    /// Returns the number of active sessions (`Recorder.SessionCount`).
    pub fn session_count(&self) -> usize {
        self.state
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sessions
            .len()
    }

    /// Returns whether `channel_id` currently has an in-flight start reservation.
    pub fn has_start_reservation(&self, channel_id: i64) -> bool {
        self.state
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .starting
            .contains_key(&channel_id)
    }

    /// Returns the process-exit signal of an in-flight start reservation (for tests).
    pub fn start_process_done(&self, channel_id: i64) -> Option<Signal> {
        let st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        let res = st.starting.get(&channel_id)?;
        res.process_done
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Waits for all in-flight start reservations to drain (for tests).
    pub fn wait_starts_drained(&self, timeout: Duration) -> bool {
        let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + timeout;
        while st.active_starts > 0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (g, _) = self
                .state
                .1
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            st = g;
        }
        true
    }

    /// Idempotently closes the recorder and stops all active sessions, caching
    /// the outcome (`Recorder.Close`).
    pub fn close(&self) -> Result<(), RecorderError> {
        self.close_once.call_once(|| {
            let err = self.close_all().err();
            *self.close_err.lock().unwrap_or_else(|e| e.into_inner()) = err;
        });
        match self
            .close_err
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn close_all(&self) -> Result<(), RecorderError> {
        let mut starts: Vec<(i64, Arc<StartReservation>)> = {
            let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
            st.starting
                .iter()
                .map(|(&id, s)| (id, Arc::clone(s)))
                .collect()
        };
        starts.sort_by_key(|(id, _)| *id);
        for (_, s) in &starts {
            s.cancel.cancel();
        }

        let start_err = if self.wait_starts_drained(self.kill_wait_dur()) {
            let mut errs = Vec::new();
            for (id, s) in &starts {
                if let Err(e) = s.result() {
                    errs.push(Some(RecorderError::wrap(
                        format!("cleaning up channel {id} startup"),
                        e,
                    )));
                }
            }
            RecorderError::join(errs)
        } else {
            Some(RecorderError::sentinel(ErrorKind::StartDrainTimeout))
        };

        let mut sessions: Vec<Arc<SessionHandle>> = {
            let st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
            st.sessions.values().cloned().collect()
        };
        sessions.sort_by_key(|s| s.channel_id);
        for s in &sessions {
            s.request_stop();
        }

        let mut errs: Vec<Option<RecorderError>> = vec![start_err];
        thread::scope(|scope| {
            let mut handles = Vec::with_capacity(sessions.len());
            for s in &sessions {
                handles.push(scope.spawn(move || {
                    if let Err(e) = self.stop_session(s) {
                        self.report_error("stop");
                        Some(RecorderError::wrap(
                            format!("stopping channel {}", s.channel_id),
                            e,
                        ))
                    } else {
                        None
                    }
                }));
            }
            for h in handles {
                if let Ok(e) = h.join() {
                    errs.push(e);
                }
            }
        });
        match RecorderError::join(errs) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

fn release_start(
    state: &Arc<(Mutex<RecorderState>, Condvar)>,
    channel_id: i64,
    reservation: &Arc<StartReservation>,
) {
    {
        let mut st = state.0.lock().unwrap_or_else(|e| e.into_inner());
        if st
            .starting
            .get(&channel_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, reservation))
        {
            st.starting.remove(&channel_id);
        }
        st.active_starts = st.active_starts.saturating_sub(1);
        if st.active_starts == 0 {
            state.1.notify_all();
        }
    }
    reservation.finish();
}

fn monitor_session(
    state: Arc<(Mutex<RecorderState>, Condvar)>,
    s: Arc<SessionHandle>,
    process_result: Arc<ProcessWait>,
    max_seconds: i64,
    on_error: Option<ErrorObserverFn>,
) {
    process_result.done.wait();
    let outcome = process_result.outcome();
    let had_wait_err = outcome.error.is_some();
    {
        let mut res = s.results.lock().unwrap_or_else(|e| e.into_inner());
        res.wait_outcome = Some(outcome);
    }
    finalize_session(&state, &s);
    s.done.trigger();

    if s.hard_timed_out.load(Ordering::SeqCst) {
        let err_str = s.result().err().map(|e| e.to_string());
        tracing::warn!(
            channel_id = s.channel_id,
            output = %s.file_path.display(),
            error = ?err_str,
            "recording cleanup completed after stop deadline"
        );
    }

    if !s.stopping.load(Ordering::SeqCst) && !had_wait_err && max_seconds > 0 {
        tracing::info!(
            channel_id = s.channel_id,
            max_seconds,
            "recording reached its maximum duration"
        );
        if let Err(err) = s.result() {
            tracing::warn!(
                channel_id = s.channel_id,
                output = %s.file_path.display(),
                error = %err,
                "recording cleanup failed after reaching its maximum duration"
            );
        }
    } else if !s.stopping.load(Ordering::SeqCst) {
        if let Some(ref cb) = on_error {
            cb("unexpected_exit");
        }
        let err_str = s.result().err().map(|e| e.to_string());
        tracing::warn!(
            channel_id = s.channel_id,
            output = %s.file_path.display(),
            error = ?err_str,
            "ffmpeg exited unexpectedly; recording cleaned up"
        );
    }
}

fn finalize_session(state: &Arc<(Mutex<RecorderState>, Condvar)>, s: &Arc<SessionHandle>) {
    s.finalize_once.call_once(|| {
        s.unregister();
        s.abort_taps();
        s.close_control(false);
        s.cancel.cancel();

        s.unregister_done.wait();
        s.control_done.wait();
        s.taps_done.wait();
        s.abort_done.wait();
        s.await_kill();

        let mut errs: Vec<Option<RecorderError>> = Vec::new();
        if let Err(e) = s.root.remove_file(&s.sdp_name)
            && e.kind() != io::ErrorKind::NotFound
        {
            errs.push(Some(RecorderError::other(format!(
                "removing sdp file: {e}"
            ))));
        }
        if s.discard_empty.load(Ordering::SeqCst) {
            if let Err(e) = s.root.remove_file(&s.output_name)
                && e.kind() != io::ErrorKind::NotFound
            {
                errs.push(Some(RecorderError::other(e.to_string())));
            }
        } else if let Err(e) = secure_recording_output(&s.root, &s.output_name) {
            errs.push(Some(e));
        }
        if let Err(e) = s.root.close() {
            errs.push(Some(RecorderError::wrap("closing recording root", e)));
        }
        if let Some(joined) = RecorderError::join(errs) {
            s.add_cleanup_error(joined);
        }

        let mut st = state.0.lock().unwrap_or_else(|e| e.into_inner());
        if st
            .sessions
            .get(&s.channel_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, s))
        {
            st.sessions.remove(&s.channel_id);
        }
    });
}

/// Builds dual-stream FFmpeg arguments (`recorder.go:buildArgs`).
pub fn build_args(cfg: &Config, sdp_path: &str, out_path: &str) -> Vec<String> {
    build_stream_args(cfg, sdp_path, out_path, "")
}

/// Builds FFmpeg arguments for `"audio"`, `"video"`, or `""` (both)
/// (`recorder.go:buildStreamArgs`).
pub fn build_stream_args(cfg: &Config, sdp_path: &str, out_path: &str, kind: &str) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "warning".to_owned(),
        "-protocol_whitelist".to_owned(),
        "file,udp,rtp".to_owned(),
        "-i".to_owned(),
        sdp_path.to_owned(),
    ];
    if kind != "video"
        && let Some(ref audio) = cfg.audio_args
    {
        args.extend(audio.iter().cloned());
    }
    if kind != "audio"
        && let Some(ref video) = cfg.video_args
    {
        args.extend(video.iter().cloned());
    }
    if cfg.max_seconds > 0 {
        args.push("-t".to_owned());
        args.push(cfg.max_seconds.to_string());
    }
    args.push("-n".to_owned());
    args.push(out_path.to_owned());
    args
}

/// Generates the dual-stream SDP file describing Opus + VP8 loopback inputs
/// (`recorder.go:buildSDP`).
pub fn build_sdp(audio_port: i32, video_port: i32) -> String {
    build_stream_sdp(audio_port, video_port, "")
}

/// Generates the SDP file for `"audio"`, `"video"`, or `""` (both)
/// (`recorder.go:buildStreamSDP`).
pub fn build_stream_sdp(audio_port: i32, video_port: i32, kind: &str) -> String {
    let mut sdp = String::from(
        "v=0\no=- 0 0 IN IP4 127.0.0.1\ns=noxa recording\nc=IN IP4 127.0.0.1\nt=0 0\n",
    );
    if kind != "video" {
        sdp.push_str(&format!(
            "m=audio {audio_port} RTP/AVP 111\na=rtpmap:111 opus/48000/2\n"
        ));
    }
    if kind != "audio" {
        sdp.push_str(&format!(
            "m=video {video_port} RTP/AVP 96\na=rtpmap:96 VP8/90000\n"
        ));
    }
    sdp
}

/// Formats the router tap client ID for `(channel_id, generation)` (`recorder.go:tapID`).
pub fn tap_id(channel_id: i64, generation: u64) -> String {
    format!("recorder:{channel_id}:{generation}")
}

/// Allocates a free loopback UDP port below 65535 whose `(port, port+1)` pair
/// does not overlap `(avoid, avoid+1)` (`recorder.go:freeUDPPortAvoiding`).
pub fn free_udp_port_avoiding(avoid: i32) -> Result<i32, RecorderError> {
    let mut held: Vec<UdpSocket> = Vec::new();
    for _ in 0..32 {
        let sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .map_err(|e| RecorderError::other(e.to_string()))?;
        let port = i32::from(
            sock.local_addr()
                .map_err(|e| RecorderError::other(e.to_string()))?
                .port(),
        );
        if port < 65535 && (avoid == 0 || (port != avoid && port != avoid + 1 && port + 1 != avoid))
        {
            drop(sock);
            return Ok(port);
        }
        held.push(sock);
    }
    Err(RecorderError::other(
        "no non-overlapping loopback UDP port available",
    ))
}
