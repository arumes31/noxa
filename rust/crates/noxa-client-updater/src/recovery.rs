//! Crash-safe executable replacement, startup readiness verification,
//! stability window monitoring, and automatic rollback recovery
//! (port of `client/updater_recovery.go`).

use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use sha2::{Digest, Sha256};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, MutexGuard, oneshot};

use crate::Error;
use crate::cleanup::{canonical_executable, capture_update_backup, finish_update_backup_cleanup};
use crate::commit::{
    CommitOptions, FileIdentity, apply_staged_binary, capture_reservation_identity,
    remove_client_update_reservation, retry_client_update_commit,
};
use crate::http_client::MAX_CLIENT_ASSET_SIZE;
use crate::operation::CancelToken;
use crate::restore_rename::{
    DefaultExclusiveRename, ExclusiveRename, hash_executable_for_recovery, rename_for_recovery_with,
};
use crate::startup::{UpdateReadiness, update_child_environment};

/// Default timeout waiting for the replacement process to confirm readiness.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
/// Default stability duration the replacement must remain alive after readiness.
pub const DEFAULT_STARTUP_STABILITY: Duration = Duration::from_secs(1);
/// Maximum wait when terminating a failed replacement process before rollback.
pub const STOP_CHILD_TIMEOUT: Duration = Duration::from_secs(5);

/// Metadata for an installed update awaiting launch and startup confirmation.
#[derive(Debug, Clone)]
pub struct AppliedClientUpdate {
    pub target: PathBuf,
    pub previous: PathBuf,
    pub old_hash: [u8; 32],
    pub new_hash: [u8; 32],
    pub handoff: bool,
    pub retain_failed_image: bool,
}

/// Timings controlling replacement startup verification.
#[derive(Debug, Clone, Copy)]
pub struct StartupVerificationConfig {
    pub startup_timeout: Duration,
    pub startup_stability: Duration,
    pub stop_timeout: Duration,
}

impl Default for StartupVerificationConfig {
    fn default() -> Self {
        Self {
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            startup_stability: DEFAULT_STARTUP_STABILITY,
            stop_timeout: STOP_CHILD_TIMEOUT,
        }
    }
}

/// Running replacement child process handle (abstracted for deterministic tests
/// and platform-specific launchers without `unsafe`).
pub trait ChildProcess: Send {
    fn pid(&self) -> u64;
    fn wait<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<i32>> + Send + 'a>>;
    fn kill<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;
}

/// Spawns a replacement executable with the given environment.
pub trait ProcessLauncher: Send + Sync {
    fn spawn(&self, exe: &Path, env: &[(String, String)]) -> Result<Box<dyn ChildProcess>, Error>;
}

/// Standard OS process launcher backed by `tokio::process::Command`.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsProcessLauncher;

struct TokioChildProcess {
    child: Child,
    pid: u64,
}

impl ChildProcess for TokioChildProcess {
    fn pid(&self) -> u64 {
        self.pid
    }

    fn wait<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<i32>> + Send + 'a>> {
        Box::pin(async move {
            let status = self.child.wait().await?;
            Ok(status.code().unwrap_or(-1))
        })
    }

    fn kill<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        // Send the termination signal without blocking so `stop_updated_client`
        // bounds the subsequent `wait()` under its stop timeout.
        Box::pin(async move { self.child.start_kill() })
    }
}

impl ProcessLauncher for OsProcessLauncher {
    fn spawn(&self, exe: &Path, env: &[(String, String)]) -> Result<Box<dyn ChildProcess>, Error> {
        let mut cmd = Command::new(exe);
        cmd.env_clear();
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = cmd
            .spawn()
            .map_err(|e| Error::msg(format!("updated app could not start: {e}")))?;
        let pid = u64::from(
            child
                .id()
                .ok_or_else(|| Error::msg("updated app exited immediately without PID"))?,
        );
        Ok(Box::new(TokioChildProcess { child, pid }))
    }
}

/// Hashes a regular executable file inside a root-confined directory handle
/// (rejecting symlinks and non-regular files).
///
/// Port of `hashUpdateExecutable` in `client/updater_recovery.go`.
pub fn hash_update_executable(path: &Path) -> Result<[u8; 32], Error> {
    let dir_path = path
        .parent()
        .ok_or_else(|| Error::msg("executable path has no parent directory"))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::msg("executable path has invalid file name"))?;
    let root = Dir::open_ambient_dir(dir_path, ambient_authority())?;
    let meta = root.symlink_metadata(name)?;
    if !meta.file_type().is_file() {
        return Err(Error::msg("executable is not a regular file"));
    }
    let mut file = root.open(name)?.into_std();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// Coordinates staged replacement, launch verification, and automatic rollback.
pub struct RecoveryManager {
    pending: Mutex<Option<AppliedClientUpdate>>,
    unstopped_child: Mutex<Option<Box<dyn ChildProcess>>>,
    renamer: Arc<dyn ExclusiveRename>,
}

impl Default for RecoveryManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RecoveryManager {
    /// Creates an empty recovery manager with no pending update.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(None),
            unstopped_child: Mutex::new(None),
            renamer: Arc::new(DefaultExclusiveRename),
        }
    }

    /// Overrides the platform [`ExclusiveRename`] adapter used for rollback.
    #[must_use]
    pub fn with_exclusive_rename(mut self, renamer: Arc<dyn ExclusiveRename>) -> Self {
        self.renamer = renamer;
        self
    }

    /// Reports whether an earlier failed replacement child could not be stopped
    /// and is still retained by this manager.
    #[must_use]
    pub fn has_unstopped_child(&self) -> bool {
        self.unstopped_child
            .try_lock()
            .map(|g| g.is_some())
            .unwrap_or(true)
    }

    /// Records a still-running replacement child whose shutdown failed so no
    /// subsequent launch or rollback proceeds until it is stopped.
    pub(crate) fn retain_unstopped_child(&self, child: Box<dyn ChildProcess>) {
        if let Ok(mut guard) = self.unstopped_child.try_lock() {
            *guard = Some(child);
        }
    }

    /// Attempts to stop a retained unstopped replacement child; clears the
    /// shutdown-required block only after confirmed exit.
    pub async fn stop_retained_child(&self, timeout: Duration) -> Result<(), Error> {
        let mut child_guard = self.unstopped_child.try_lock().map_err(|_| {
            Error::OperationBusy("another update operation is already running".into())
        })?;
        let Some(child) = child_guard.as_mut() else {
            return Ok(());
        };
        stop_updated_client(&mut **child, timeout).await?;
        *child_guard = None;
        Ok(())
    }

    /// Acquires the pending-update lock without waiting, failing if another
    /// update or handover operation is already active or an earlier replacement
    /// process could not be stopped.
    pub(crate) fn try_lock_pending(
        &self,
    ) -> Result<MutexGuard<'_, Option<AppliedClientUpdate>>, Error> {
        if self.has_unstopped_child() {
            return Err(Error::msg(
                "previous failed replacement process is still running; refusing another launch or rollback",
            ));
        }
        self.pending
            .try_lock()
            .map_err(|_| Error::OperationBusy("another update operation is already running".into()))
    }

    /// Returns a clone of the pending update record if one is waiting to restart.
    pub fn pending(&self) -> Option<AppliedClientUpdate> {
        self.pending.try_lock().ok().and_then(|g| g.clone())
    }

    /// Removes updater-owned leftovers (`.noxa-previous-*.exe` and its `.failed`
    /// twin) beside `target` and returns how many were deleted. The backup of an
    /// update that still waits for its restart stays: a rollback needs it.
    pub fn sweep_stale_backups(&self, target: &Path) -> usize {
        // Held throughout, so no update is staged meanwhile.
        let Ok(pending) = self.pending.try_lock() else {
            return 0;
        };
        crate::cleanup::sweep_stale_backups(target, pending.as_ref().map(|p| p.previous.as_path()))
    }

    /// Installs a pre-seeded pending update (primarily for recovery tests).
    pub fn set_pending_for_test(&self, pending: Option<AppliedClientUpdate>) {
        if let Ok(mut guard) = self.pending.try_lock() {
            *guard = pending;
        }
    }

    /// Applies an already-authenticated asset to `target_exe`, re-checking the
    /// bytes against `signed_hash` before touching disk.
    ///
    /// Reserves a unique `.noxa-previous-<random>.exe` backup filename in the
    /// target directory so no unrelated or earlier backup is ever overwritten.
    pub fn apply_client_update(
        &self,
        target_exe: &Path,
        asset: impl Read,
        signed_hash: [u8; 32],
    ) -> Result<AppliedClientUpdate, Error> {
        if self.has_unstopped_child() {
            return Err(Error::msg(
                "previous failed replacement process is still running; refusing another launch or rollback",
            ));
        }
        let mut pending_guard = self.pending.try_lock().map_err(|_| {
            Error::OperationBusy("another update operation is already running".into())
        })?;
        if pending_guard.is_some() {
            return Err(Error::OperationBusy(
                "an installed update is already waiting to restart".into(),
            ));
        }

        let exe = canonical_executable(target_exe)?;
        let old_hash = hash_update_executable(&exe)
            .map_err(|e| Error::msg(format!("read previous executable: {e}")))?;

        let parent = exe
            .parent()
            .ok_or_else(|| Error::msg("executable path has no parent directory"))?;
        // Serialize stage-and-commit across managers and processes targeting the
        // same directory with an OS-level exclusive advisory lock.
        let _install_lock = lock_target_install(parent)
            .map_err(|e| Error::msg(format!("lock target install directory: {e}")))?;
        let (previous_path, reservation) = create_unique_backup_reservation(parent)
            .map_err(|e| Error::msg(format!("reserve previous executable: {e}")))?;

        let options = CommitOptions {
            target_path: exe.clone(),
            old_save_path: previous_path.clone(),
            checksum: signed_hash,
            old_save_reservation: Some(reservation),
        };
        let apply_res = match apply_staged_binary(asset, &options, MAX_CLIENT_ASSET_SIZE as usize) {
            Ok(new_hash) => Ok(new_hash),
            Err(step_err) => {
                match retry_client_update_commit(step_err, &options, old_hash, signed_hash) {
                    Ok(()) => Ok(signed_hash),
                    Err(final_err) => {
                        if let Ok(staged) = options.staged_path()
                            && hash_update_executable(&staged).ok() == Some(signed_hash)
                        {
                            let _ = fs::remove_file(&staged);
                        }
                        Err(final_err)
                    }
                }
            }
        };

        let new_hash = match apply_res {
            Ok(hash) => hash,
            Err(step_err) => {
                if step_err.rollback_error.is_some() {
                    return Err(step_err.into_error(Some(previous_path.display().to_string())));
                }
                remove_client_update_reservation(&previous_path, &reservation);
                return Err(step_err.into_error(None));
            }
        };

        let applied = AppliedClientUpdate {
            target: exe,
            previous: previous_path,
            old_hash,
            new_hash,
            handoff: false,
            retain_failed_image: false,
        };
        *pending_guard = Some(applied.clone());
        Ok(applied)
    }

    /// Launches the verified replacement executable, waits for its authenticated
    /// loopback readiness confirmation + stability window, and automatically
    /// rolls back to the previous executable on any failure.
    pub async fn launch_updated_client(
        &self,
        exe: &Path,
        base_env: &[(String, String)],
        launcher: &dyn ProcessLauncher,
        timing: StartupVerificationConfig,
    ) -> Result<(), Error> {
        if self.has_unstopped_child() {
            return Err(Error::msg(
                "previous failed replacement process is still running; refusing another launch or rollback",
            ));
        }
        let mut pending_guard = self.pending.try_lock().map_err(|_| {
            Error::OperationBusy("another update operation is already running".into())
        })?;
        let Some(pending) = pending_guard.clone() else {
            return Err(Error::msg("no verified update is waiting to restart"));
        };
        if pending.handoff {
            return Err(Error::msg("no verified update is waiting to restart"));
        }
        let resolved = canonical_executable(exe)?;
        let resolved_target = canonical_executable(&pending.target)?;
        if resolved != resolved_target {
            return Err(Error::msg("no verified update is waiting to restart"));
        }
        let installed_hash = hash_update_executable(&pending.target).ok();
        if installed_hash != Some(pending.new_hash) {
            return Err(Error::msg(
                "the installed update changed; refusing to launch or replace it",
            ));
        }

        let readiness = UpdateReadiness::bind().await?;
        let backup = capture_update_backup(&pending.target, &pending.previous, pending.old_hash);
        let child_env = update_child_environment(base_env, &readiness.address(), readiness.nonce());

        let mut child = match launcher.spawn(&pending.target, &child_env) {
            Ok(child) => child,
            Err(spawn_err) => {
                let err = restore_failed_client_update_with(&pending, spawn_err, &*self.renamer);
                if err.is_restored() {
                    *pending_guard = None;
                }
                return Err(err);
            }
        };

        let child_pid = child.pid();
        let startup_cancel = CancelToken::with_timeout(timing.startup_timeout);
        let outcome =
            await_updated_client(&mut *child, &readiness, &startup_cancel, child_pid, timing).await;

        if let Err(await_err) = outcome {
            startup_cancel.cancel();
            let cause = match await_err {
                AwaitChildError::Exited(cause) => cause,
                AwaitChildError::StillRunning(cause) => {
                    if let Err(stop_err) =
                        stop_updated_client(&mut *child, timing.stop_timeout).await
                    {
                        self.retain_unstopped_child(child);
                        return Err(Error::msg(format!(
                            "{cause}; could not stop the replacement safely: {stop_err}; previous executable retained at {}",
                            pending.previous.display()
                        )));
                    }
                    cause
                }
            };
            let err = restore_failed_client_update_with(&pending, cause, &*self.renamer);
            if err.is_restored() {
                *pending_guard = None;
            }
            return Err(err);
        }

        *pending_guard = None;
        finish_update_backup_cleanup(&pending.target, pending.new_hash, backup);
        Ok(())
    }

    /// Runs recovery rollback directly against the pending update (helper for tests
    /// and explicit supervisor rollback paths).
    pub fn restore_pending(&self, cause: Error) -> Error {
        if self.has_unstopped_child() {
            return Error::msg(
                "previous failed replacement process is still running; refusing rollback",
            );
        }
        let Ok(mut guard) = self.pending.try_lock() else {
            return Error::OperationBusy("another update operation is already running".into());
        };
        let Some(pending) = guard.clone() else {
            return cause;
        };
        let err = restore_failed_client_update_with(&pending, cause, &*self.renamer);
        if err.is_restored() {
            *guard = None;
        }
        err
    }
}

enum AwaitChildError {
    Exited(Error),
    StillRunning(Error),
}

/// Awaits readiness confirmation from `child`, then verifies that `child`
/// remains alive for `timing.startup_stability` without exiting early.
async fn await_updated_client(
    child: &mut dyn ChildProcess,
    readiness: &UpdateReadiness,
    cancel: &CancelToken,
    child_pid: u64,
    timing: StartupVerificationConfig,
) -> Result<(), AwaitChildError> {
    {
        let wait_ready = readiness.wait(cancel, child_pid);
        let wait_exit = child.wait();
        tokio::pin!(wait_ready);
        tokio::pin!(wait_exit);

        tokio::select! {
            exit_res = &mut wait_exit => {
                match exit_res {
                    Ok(code) => {
                        return Err(AwaitChildError::Exited(Error::msg(format!(
                            "updated app exited before startup completed: exit status {code}"
                        ))));
                    }
                    Err(e) => {
                        // A wait error does not confirm process termination;
                        // caller must still run stop_updated_client before rollback.
                        return Err(AwaitChildError::StillRunning(Error::msg(format!(
                            "updated app wait failed before startup completed: {e}"
                        ))));
                    }
                }
            }
            ready_res = &mut wait_ready => {
                if let Err(err) = ready_res {
                    return Err(AwaitChildError::StillRunning(Error::msg(format!(
                        "updated app did not confirm startup: {err}"
                    ))));
                }
            }
        }
    }

    if !timing.startup_stability.is_zero() {
        let stability = tokio::time::sleep(timing.startup_stability);
        let wait_exit = child.wait();
        tokio::pin!(stability);
        tokio::pin!(wait_exit);

        tokio::select! {
            () = cancel.cancelled() => {
                return Err(AwaitChildError::StillRunning(Error::msg(
                    "updated app startup timed out",
                )));
            }
            exit_res = &mut wait_exit => {
                match exit_res {
                    Ok(code) => {
                        return Err(AwaitChildError::Exited(Error::msg(format!(
                            "updated app exited during startup: exit status {code}"
                        ))));
                    }
                    Err(e) => {
                        return Err(AwaitChildError::StillRunning(Error::msg(format!(
                            "updated app wait failed during startup: {e}"
                        ))));
                    }
                }
            }
            () = &mut stability => {}
        }
    }
    Ok(())
}

/// Terminates `child` and waits up to `timeout` (covering both `kill` and `wait`)
/// for it to exit.
pub async fn stop_updated_client(
    child: &mut dyn ChildProcess,
    timeout: Duration,
) -> Result<(), Error> {
    let deadline = tokio::time::Instant::now() + timeout;
    let kill_err = match tokio::time::timeout_at(deadline, child.kill()).await {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e),
        Err(_) => {
            return Err(Error::msg(
                "replacement process did not exit within five seconds",
            ));
        }
    };
    match tokio::time::timeout_at(deadline, child.wait()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(Error::Io(e)),
        Err(_) => {
            if let Some(err) = kill_err {
                return Err(Error::Io(err));
            }
            Err(Error::msg(
                "replacement process did not exit within five seconds",
            ))
        }
    }
}

/// Rolls back a failed replacement by verifying both `previous` and `target`
/// hashes, moving `target -> previous.failed` (no-replace), moving
/// `previous -> target` (no-replace, reinstating on failure), and re-verifying
/// the restored `target` before removing `previous.failed`.
///
/// Port of `restoreFailedClientUpdate` + `completeClientUpdateRecovery` in
/// `client/updater_recovery.go`.
pub fn restore_failed_client_update(pending: &AppliedClientUpdate, cause: Error) -> Error {
    restore_failed_client_update_with(pending, cause, &DefaultExclusiveRename)
}

/// Same as [`restore_failed_client_update`], using an explicit [`ExclusiveRename`] adapter.
pub fn restore_failed_client_update_with(
    pending: &AppliedClientUpdate,
    cause: Error,
    renamer: &dyn ExclusiveRename,
) -> Error {
    let old_hash = hash_executable_for_recovery(&pending.previous);
    let new_hash = hash_executable_for_recovery(&pending.target);
    if old_hash.ok() != Some(pending.old_hash) || new_hash.ok() != Some(pending.new_hash) {
        return Error::msg(format!(
            "{cause}; executable verification failed, so automatic restoration was stopped; previous executable retained at {}",
            pending.previous.display()
        ));
    }

    let mut failed_os = pending.previous.as_os_str().to_os_string();
    failed_os.push(".failed");
    let failed_path = PathBuf::from(failed_os);

    if !matches!(fs::symlink_metadata(&failed_path), Err(e) if e.kind() == io::ErrorKind::NotFound)
    {
        return Error::msg(format!(
            "{cause}; recovery destination is unavailable; previous executable retained at {}",
            pending.previous.display()
        ));
    }

    if let Err(err) =
        rename_for_recovery_with(&pending.target, &failed_path, pending.new_hash, renamer)
    {
        return Error::msg(format!(
            "{cause}; could not move failed update: {err}; previous executable retained at {}",
            pending.previous.display()
        ));
    }

    if let Err(err) = rename_for_recovery_with(
        &pending.previous,
        &pending.target,
        pending.old_hash,
        renamer,
    ) {
        let reinstate =
            rename_for_recovery_with(&failed_path, &pending.target, pending.new_hash, renamer);
        return Error::msg(format!(
            "{cause}; could not restore previous executable: {err}; reinstating update: {reinstate:?}; previous executable retained at {}",
            pending.previous.display()
        ));
    }

    complete_client_update_recovery(pending, &failed_path, cause)
}

/// Verifies the restored target executable matches `pending.old_hash` before
/// deleting `failed_path` and returning [`Error::Restored`].
pub fn complete_client_update_recovery(
    pending: &AppliedClientUpdate,
    failed_path: &Path,
    cause: Error,
) -> Error {
    let restored = hash_executable_for_recovery(&pending.target);
    if restored.ok() != Some(pending.old_hash) {
        return Error::msg(format!(
            "{cause}; restored executable could not be verified at {}; failed update retained at {}; automatic recovery stopped",
            pending.target.display(),
            failed_path.display()
        ));
    }
    if !pending.retain_failed_image {
        let _ = fs::remove_file(failed_path);
    }
    Error::Restored {
        cause: cause.to_string(),
    }
}

/// Creates a uniquely named empty `.noxa-previous-<hex>.exe` file in `dir`
/// using exclusive creation (`O_EXCL`) and returns its path and zero-handle file identity.
fn create_unique_backup_reservation(dir: &Path) -> io::Result<(PathBuf, FileIdentity)> {
    for _ in 0..32 {
        let mut rand_bytes = [0u8; 8];
        getrandom::fill(&mut rand_bytes)
            .map_err(|e| io::Error::other(format!("random reservation suffix: {e}")))?;
        let name = format!(".noxa-previous-{}.exe", hex::encode(rand_bytes));
        let path = dir.join(name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(file) => {
                let handle = capture_reservation_identity(&file)?;
                drop(file);
                return Ok((path, handle));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique backup reservation filename",
    ))
}

/// Acquires an OS-level exclusive advisory lock on
/// `<parent>/.noxa-update-install.lock` for the full stage-and-commit
/// transaction.
fn lock_target_install(parent: &Path) -> io::Result<fs::File> {
    let file = open_install_lock(parent)?;
    file.lock()?;
    Ok(file)
}

/// Non-blocking variant of the install lock; `None` while another process
/// installs or supervises an update in `parent`.
pub fn try_lock_target_install(parent: &Path) -> io::Result<Option<fs::File>> {
    let file = open_install_lock(parent)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(err)) => Err(err),
    }
}

fn open_install_lock(parent: &Path) -> io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(parent.join(".noxa-update-install.lock"))
}

/// Result of attempting to stop a supervised replacement child; returns the
/// still-running child handle on failure so callers retain ownership.
pub(crate) type StopChildReply = Result<(), (Error, Box<dyn ChildProcess>)>;
pub(crate) type StopChildTx = oneshot::Sender<oneshot::Sender<StopChildReply>>;

/// Handle returned by [`spawn_child_exit_watcher`] for handover supervision.
pub(crate) struct ChildExitWatcher {
    pub pid: u64,
    pub exit_rx: oneshot::Receiver<io::Result<i32>>,
    pub stop_tx: StopChildTx,
}

/// Helper used by handover to spawn a child and forward its exit notification
/// via a oneshot channel.
pub(crate) fn spawn_child_exit_watcher(mut child: Box<dyn ChildProcess>) -> ChildExitWatcher {
    let pid = child.pid();
    let (exit_tx, exit_rx) = oneshot::channel();
    let (stop_tx, stop_rx) = oneshot::channel::<oneshot::Sender<StopChildReply>>();
    tokio::spawn(async move {
        let mut stop_rx = stop_rx;
        tokio::select! {
            res = child.wait() => {
                let confirmed_exit = res.is_ok();
                let _ = exit_tx.send(res);
                if let Ok(reply) = stop_rx.await {
                    if confirmed_exit {
                        let _ = reply.send(Ok(()));
                    } else {
                        match stop_updated_client(&mut *child, STOP_CHILD_TIMEOUT).await {
                            Ok(()) => {
                                let _ = reply.send(Ok(()));
                            }
                            Err(stop_err) => {
                                let _ = reply.send(Err((stop_err, child)));
                            }
                        }
                    }
                }
            }
            Ok(reply) = &mut stop_rx => {
                let stop_res = stop_updated_client(&mut *child, STOP_CHILD_TIMEOUT).await;
                let _ = exit_tx.send(Err(io::Error::other("terminated")));
                match stop_res {
                    Ok(()) => {
                        let _ = reply.send(Ok(()));
                    }
                    Err(stop_err) => {
                        let _ = reply.send(Err((stop_err, child)));
                    }
                }
            }
        }
    });
    ChildExitWatcher {
        pid,
        exit_rx,
        stop_tx,
    }
}
