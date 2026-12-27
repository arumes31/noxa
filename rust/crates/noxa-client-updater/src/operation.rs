//! Single-flight update operation state machine, cancellation, progress
//! snapshots, and startup transition guard (port of `client/updater_operation.go`
//! and `client/update_transition_guard.go`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::Error;

/// Message returned when media or durable mutations are blocked while an
/// authenticated compatibility update handoff is completing.
pub const UPDATE_STARTUP_PENDING_MESSAGE: &str =
    "update is completing; please wait for noXa to restart";

/// Phase of an updater lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdatePhase {
    #[default]
    Idle,
    Downloading,
    Verifying,
    Installing,
    Ready,
    Restored,
}

impl UpdatePhase {
    /// Returns the Go wire/frontend event name for this phase.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Installing => "installing",
            Self::Ready => "ready",
            Self::Restored => "restored",
        }
    }
}

/// Snapshot of the current updater operation state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationSnapshot {
    pub phase: UpdatePhase,
    pub running: bool,
    pub cancellable: bool,
}

/// Cooperative cancellation token shared across an update download/metadata check.
#[derive(Debug, Clone)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}

#[derive(Debug)]
struct CancelInner {
    cancelled: AtomicBool,
    timed_out: AtomicBool,
    deadline: Option<Instant>,
    notify: Notify,
}

impl CancelToken {
    /// Creates an uncancelled token with no deadline.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancelInner {
                cancelled: AtomicBool::new(false),
                timed_out: AtomicBool::new(false),
                deadline: None,
                notify: Notify::new(),
            }),
        }
    }

    /// Creates a token that expires after `timeout`.
    #[must_use]
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            inner: Arc::new(CancelInner {
                cancelled: AtomicBool::new(false),
                timed_out: AtomicBool::new(false),
                deadline: Instant::now().checked_add(timeout),
                notify: Notify::new(),
            }),
        }
    }

    /// Signals explicit cancellation.
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
        self.inner.notify.notify_waiters();
    }

    /// Returns `true` if explicitly cancelled (ignoring deadline expiry).
    #[must_use]
    pub fn is_explicitly_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// Returns `true` if cancelled or past its deadline.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        if self.inner.cancelled.load(Ordering::Acquire) {
            return true;
        }
        if let Some(deadline) = self.inner.deadline
            && Instant::now() >= deadline
        {
            self.inner.timed_out.store(true, Ordering::Release);
            return true;
        }
        false
    }

    /// Returns remaining duration until deadline, if any.
    #[must_use]
    pub fn remaining(&self) -> Option<Duration> {
        self.inner
            .deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
    }

    /// Checks cancellation and returns `Err(Error::Cancelled)` or deadline timeout.
    pub fn check(&self) -> Result<(), Error> {
        if self.inner.cancelled.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        if let Some(deadline) = self.inner.deadline
            && Instant::now() >= deadline
        {
            self.inner.timed_out.store(true, Ordering::Release);
            return Err(Error::Http("update deadline exceeded".into()));
        }
        Ok(())
    }

    /// Waits asynchronously until cancelled or deadline expires.
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.inner.notify.notified();
        tokio::pin!(notified);
        // Register waiter BEFORE re-checking `is_cancelled()` so a concurrent
        // `cancel()` cannot slip between the check and registration.
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        match self.remaining() {
            Some(rem) => {
                tokio::select! {
                    () = &mut notified => {}
                    () = tokio::time::sleep(rem) => {
                        self.inner.timed_out.store(true, Ordering::Release);
                    }
                }
            }
            None => {
                notified.await;
            }
        }
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

type PhaseCallback = Arc<dyn Fn(UpdatePhase) + Send + Sync>;

struct OperationState {
    cancel: Option<CancelToken>,
    phase: UpdatePhase,
    running: bool,
}

/// Serializes replacement of the application executable.
///
/// Cancellation and the transition to verification share the same mutex,
/// matching `updateOperation` in `client/updater_operation.go`.
pub struct UpdateOperation {
    state: Arc<Mutex<OperationState>>,
    on_phase: Option<PhaseCallback>,
}

impl Default for UpdateOperation {
    fn default() -> Self {
        Self::new()
    }
}

impl UpdateOperation {
    /// Creates an idle operation guard with no phase callback.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(OperationState {
                cancel: None,
                phase: UpdatePhase::Idle,
                running: false,
            })),
            on_phase: None,
        }
    }

    /// Attaches a callback invoked whenever the phase changes.
    #[must_use]
    pub fn with_phase_callback(
        mut self,
        callback: impl Fn(UpdatePhase) + Send + Sync + 'static,
    ) -> Self {
        self.on_phase = Some(Arc::new(callback));
        self
    }

    /// Begins a new download/apply operation with the given timeout.
    ///
    /// Fails if another update is already running or already `Ready` to restart.
    pub fn begin(&self, timeout: Duration) -> Result<(CancelToken, OperationGuard), Error> {
        let token = CancelToken::with_timeout(timeout);
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.running || state.phase == UpdatePhase::Ready {
                return Err(Error::OperationBusy(
                    "an update is already processing or ready to restart".into(),
                ));
            }
            state.cancel = Some(token.clone());
            state.running = true;
            state.phase = UpdatePhase::Downloading;
        }
        self.emit_phase(UpdatePhase::Downloading);
        Ok((
            token.clone(),
            OperationGuard {
                state: Arc::clone(&self.state),
                token: Some(token),
            },
        ))
    }

    /// Begins an exclusive restart/apply section (for `ApplyAndRestart`).
    ///
    /// Unlike `begin`, this is permitted when `phase == Ready`, and only rejects
    /// concurrent `running == true` operations.
    pub fn begin_restart(&self) -> Result<OperationGuard, Error> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.running {
            return Err(Error::OperationBusy(
                "an update is already processing".into(),
            ));
        }
        state.running = true;
        Ok(OperationGuard {
            state: Arc::clone(&self.state),
            token: None,
        })
    }

    /// Transitions to `phase` only if `token` is the currently active operation
    /// token and has not been cancelled.
    ///
    /// Holds the same lock as [`Self::cancel`], guaranteeing a cancelled
    /// download can never enter `Verifying` or `Installing`.
    pub fn set_phase(&self, token: &CancelToken, phase: UpdatePhase) -> Result<(), Error> {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            token.check()?;
            if !state.running
                || !state
                    .cancel
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(&active.inner, &token.inner))
            {
                return Err(Error::OperationBusy(
                    "update operation is no longer active for this token".into(),
                ));
            }
            state.phase = phase;
        }
        self.emit_phase(phase);
        Ok(())
    }

    /// Sets `phase` unconditionally (e.g. `Ready` after synchronous install or
    /// `Restored` after automatic rollback).
    pub fn force_phase(&self, phase: UpdatePhase) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.phase = phase;
        }
        self.emit_phase(phase);
    }

    /// Cancels only the `Downloading` stage. Verification and installation are
    /// deliberately not interruptible from the UI.
    #[must_use]
    pub fn cancel(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.running || state.phase != UpdatePhase::Downloading {
            return false;
        }
        if let Some(cancel) = &state.cancel {
            cancel.cancel();
            true
        } else {
            false
        }
    }

    /// Returns the current phase.
    #[must_use]
    pub fn phase(&self) -> UpdatePhase {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).phase
    }

    /// Returns whether an update or restart operation is currently running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).running
    }

    /// Returns a consistent snapshot of the operation state.
    #[must_use]
    pub fn snapshot(&self) -> OperationSnapshot {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        OperationSnapshot {
            phase: state.phase,
            running: state.running,
            cancellable: state.running
                && state.phase == UpdatePhase::Downloading
                && state.cancel.is_some(),
        }
    }

    fn emit_phase(&self, phase: UpdatePhase) {
        if let Some(cb) = &self.on_phase {
            cb(phase);
        }
    }
}

/// RAII guard that cancels the operation token and clears `running` on drop.
pub struct OperationGuard {
    state: Arc<Mutex<OperationState>>,
    token: Option<CancelToken>,
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            token.cancel();
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.cancel = None;
        state.running = false;
    }
}

/// Guards media, reconnection, and durable state edits while an authenticated
/// compatibility update handoff is still pending.
#[derive(Debug, Default)]
pub struct TransitionGuard {
    startup_pending: AtomicBool,
    quit_for_update: AtomicBool,
}

impl TransitionGuard {
    /// Creates an unblocked transition guard.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            startup_pending: AtomicBool::new(false),
            quit_for_update: AtomicBool::new(false),
        }
    }

    /// Sets whether an authenticated update startup handoff is pending.
    pub fn set_startup_pending(&self, pending: bool) {
        self.startup_pending.store(pending, Ordering::Release);
    }

    /// Reports whether startup handoff is still pending.
    #[must_use]
    pub fn is_startup_pending(&self) -> bool {
        self.startup_pending.load(Ordering::Acquire)
    }

    /// Marks that the process is quitting specifically for an update handoff/restart.
    pub fn set_quit_for_update(&self, quitting: bool) {
        self.quit_for_update.store(quitting, Ordering::Release);
    }

    /// Reports whether the process is quitting for an update.
    #[must_use]
    pub fn is_quit_for_update(&self) -> bool {
        self.quit_for_update.load(Ordering::Acquire)
    }

    /// Rejects unsafe state mutations while startup handoff is pending.
    pub fn check_allowed(&self) -> Result<(), Error> {
        if self.is_startup_pending() {
            return Err(Error::OperationBusy(
                UPDATE_STARTUP_PENDING_MESSAGE.to_owned(),
            ));
        }
        Ok(())
    }
}
