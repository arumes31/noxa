//! Client update checks, downloads, and restart.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use noxa_client_updater::{CancelToken, UpdateInfo, UpdatePhase};
use noxa_ui::{DialogState, ToastTone, UiAction, UpdaterPhase};
use serde_json::Value;

use super::events::{BridgeAsyncOutcome, BridgeEvent};
use super::helpers::parse_json_payload;
use super::{BridgeRestartHooks, ClientUiBridge};

/// Time to cancel an automatic restart (`createUpdateCountdown` in `updater.js`).
const RESTART_COUNTDOWN: Duration = Duration::from_secs(3);

/// Automatic restart into a staged update.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum UpdateRestart {
    #[default]
    Off,
    /// The user is in a voice channel or call, or works in another dialog.
    Waiting,
    Countdown(Instant),
}

impl ClientUiBridge {
    /// Triggers a one-time quiet background update check on desktop startup
    /// when `updates_auto_check` or `updates_auto_install` is enabled.
    ///
    /// Returns `true` when the background check task was spawned.
    pub fn trigger_startup_update_check(&mut self) -> bool {
        if self.startup_update_checked {
            return false;
        }
        let settings = self.app.get_settings();
        if !settings.updates_auto_check && !settings.updates_auto_install {
            self.startup_update_checked = true;
            return false;
        }
        let spawned = self.trigger_quiet_update_check();
        if spawned || self.updater.is_none() {
            self.startup_update_checked = true;
        }
        spawned
    }

    /// Monotonic sequence number of spawned update checks (manual or quiet).
    #[must_use]
    pub fn update_check_seq(&self) -> u64 {
        self.update_check_seq
    }

    /// Triggers a quiet background update check (used on startup, reconnect
    /// after server restart, server-recommended update notice, and periodic
    /// polling). Skips silently when no updater is configured, the Updater
    /// modal is already open, or a check/download/install is already active.
    pub fn trigger_quiet_update_check(&mut self) -> bool {
        if self.quiet_update_check_in_flight
            || self.ui_state.dialog == DialogState::Updater
            || matches!(
                self.ui_state.updater.phase,
                UpdaterPhase::Checking
                    | UpdaterPhase::Downloading
                    | UpdaterPhase::Verifying
                    | UpdaterPhase::Installing
                    | UpdaterPhase::ReadyToRestart
            )
        {
            return false;
        }
        let Some(updater) = self.updater.clone() else {
            return false;
        };
        let next_seq = self.update_check_seq.wrapping_add(1);
        let tx = self.event_tx.clone();
        let spawned = self.spawn_task(async move {
            let cancel = CancelToken::new();
            let result = updater
                .check_for_update(&cancel)
                .await
                .map_err(|e| e.to_string());
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::UpdateCheckCompleted {
                        seq: next_seq,
                        result,
                        quiet: true,
                    },
                ))
                .await;
        });
        if spawned {
            self.update_check_seq = next_seq;
            self.quiet_update_check_in_flight = true;
        }
        spawned
    }

    pub(super) fn poll_periodic_update_check(&mut self) {
        if self.updater.is_none() {
            return;
        }
        let settings = self.app.get_settings();
        let configured = if settings.updates_check_periodically {
            let hours = settings.updates_check_interval_hours;
            Some(if matches!(hours, 1 | 2 | 4 | 8 | 24) {
                hours
            } else {
                2
            })
        } else {
            None
        };
        let now = std::time::Instant::now();
        if self.periodic_update_hours != configured {
            self.periodic_update_hours = configured;
            self.next_periodic_update_check = configured.map(|h| {
                now + std::time::Duration::from_secs(u64::try_from(h).unwrap_or(2) * 3600)
            });
            return;
        }
        let (Some(hours), Some(deadline)) = (configured, self.next_periodic_update_check) else {
            return;
        };
        if now >= deadline {
            // Single check per missed interval (never a burst after sleep).
            self.next_periodic_update_check = Some(
                now + std::time::Duration::from_secs(u64::try_from(hours).unwrap_or(2) * 3600),
            );
            let _ = self.trigger_quiet_update_check();
        }
    }

    pub(super) fn project_update_available(&mut self, payload: &Value) {
        let obj = parse_json_payload(payload);
        let version = obj
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let notes = obj
            .get("release_notes")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let size = obj.get("size").and_then(Value::as_u64).unwrap_or(0);
        self.ui_state.updater.visible = true;
        self.ui_state.updater.phase = UpdaterPhase::Available;
        self.ui_state.updater.target_version = version;
        self.ui_state.updater.total_bytes = size;
        self.ui_state.updater.release_notes = notes;
        self.ui_state.updater.error_message = None;
    }

    pub(super) fn outcome_update_check_completed(
        &mut self,
        seq: u64,
        result: Result<UpdateInfo, String>,
        quiet: bool,
    ) {
        if seq == self.update_check_seq {
            self.quiet_update_check_in_flight = false;
        }
        if seq != self.update_check_seq
            || (quiet && self.ui_state.dialog == DialogState::Updater)
            || matches!(
                self.ui_state.updater.phase,
                UpdaterPhase::Downloading
                    | UpdaterPhase::Verifying
                    | UpdaterPhase::Installing
                    | UpdaterPhase::ReadyToRestart
            )
        {
            return;
        }
        match result {
            Ok(info) if info.available => {
                self.ui_state.updater.visible = true;
                self.ui_state.updater.phase = UpdaterPhase::Available;
                self.ui_state.updater.cancelling = false;
                self.ui_state.updater.shown_progress_ratio = None;
                self.ui_state.updater.tween_target_ratio = None;
                self.ui_state.updater.current_version = noxa_version::string();
                self.ui_state.updater.target_version = info.version.clone();
                self.ui_state.updater.is_patch = !info.patch_url.is_empty();
                self.ui_state.updater.total_bytes = u64::try_from(info.size.max(0)).unwrap_or(0);
                self.ui_state.updater.error_message = None;
                let clear_for_auto_popup = self.ui_state.dialog == DialogState::None
                    && self.ui_state.login.tofu_prompt.is_none()
                    && self.ui_state.login.rules_prompt.is_none()
                    && self
                        .ui_state
                        .connect_splash
                        .as_ref()
                        .is_none_or(|s| s.settled)
                    && self.ui_state.update_intro.is_none()
                    && !self.ui_state.update_transition_blocking;
                if quiet && clear_for_auto_popup {
                    self.ui_state.dialog = DialogState::Updater;
                    if self.app.get_settings().updates_auto_install && !self.update_restored {
                        self.ui_state.updater.auto_install_secs = Some(5.0);
                    }
                } else if !quiet {
                    self.ui_state.updater.auto_install_secs = None;
                }
                self.last_update_info = Some(info);
            }
            Ok(_) => {
                self.last_update_info = None;
                self.ui_state.updater.phase = UpdaterPhase::Idle;
                self.ui_state.updater.cancelling = false;
                self.ui_state.updater.auto_install_secs = None;
                self.ui_state.updater.error_message = None;
                if !quiet {
                    self.push_toast("Updates", "noXa is up to date.", ToastTone::Info);
                }
            }
            Err(err) => {
                self.last_update_info = None;
                self.ui_state.updater.cancelling = false;
                self.ui_state.updater.auto_install_secs = None;
                if quiet {
                    self.ui_state.updater.phase = UpdaterPhase::Idle;
                    self.ui_state.updater.error_message = None;
                    tracing::debug!(error = %err, "startup quiet update check failed");
                } else {
                    self.ui_state.updater.phase = UpdaterPhase::Error;
                    self.ui_state.updater.error_message = Some(err.clone());
                    self.push_toast("Update check failed", &err, ToastTone::Error);
                }
            }
        }
    }

    pub(super) fn outcome_update_download_progress(
        &mut self,
        downloaded: u64,
        total: u64,
        speed_bps: u64,
        phase: UpdaterPhase,
    ) {
        self.ui_state.updater.phase = phase;
        self.ui_state.updater.downloaded_bytes = downloaded;
        if total > 0 {
            self.ui_state.updater.total_bytes = total;
            self.ui_state.updater.progress_pct =
                (((downloaded as f64) / (total as f64)).clamp(0.0, 1.0) * 100.0) as f32;
        }
        self.ui_state.updater.speed_bps = speed_bps;
    }

    pub(super) fn outcome_update_phase_changed(&mut self, phase: UpdaterPhase) {
        self.ui_state.updater.phase = phase;
        if matches!(
            phase,
            UpdaterPhase::Verifying | UpdaterPhase::Installing | UpdaterPhase::ReadyToRestart
        ) {
            self.ui_state.updater.progress_pct = 100.0;
            if self.ui_state.updater.total_bytes > 0 {
                self.ui_state.updater.downloaded_bytes = self.ui_state.updater.total_bytes;
            }
        }
    }

    pub(super) fn outcome_update_download_completed(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => {
                self.ui_state.updater.phase = UpdaterPhase::ReadyToRestart;
                self.ui_state.updater.cancelling = false;
                self.ui_state.updater.progress_pct = 100.0;
                if self.ui_state.updater.total_bytes > 0 {
                    self.ui_state.updater.downloaded_bytes = self.ui_state.updater.total_bytes;
                }
                self.ui_state.updater.error_message = None;
                let auto_install = std::mem::take(&mut self.auto_install_download_active)
                    && self.app.get_settings().updates_auto_install
                    && !self.update_restored;
                if auto_install || self.ui_state.dialog == DialogState::Updater {
                    self.update_restart = UpdateRestart::Waiting;
                    self.poll_update_restart();
                    if self.ui_state.updater.restart_waits_for_call {
                        self.push_toast(
                            "Update ready",
                            "noXa restarts after you leave the call. Open the update to restart now.",
                            ToastTone::Info,
                        );
                    }
                } else {
                    self.push_toast(
                        "Update ready",
                        "Verified update staged; restart to apply.",
                        ToastTone::Success,
                    );
                }
            }
            Err(err) => {
                self.auto_install_download_active = false;
                self.ui_state.updater.phase = UpdaterPhase::Error;
                self.ui_state.updater.cancelling = false;
                self.ui_state.updater.error_message = Some(err.clone());
                self.push_toast("Update download failed", &err, ToastTone::Error);
            }
        }
    }

    fn in_voice_or_call(&self) -> bool {
        self.ui_state.servers.iter().any(|srv| {
            let private = srv.active_call.as_ref().is_some_and(|c| c.is_private_call);
            (srv.connected || srv.reconnecting) && (srv.voice_channel_id > 0 || private)
        })
    }

    /// Drives the automatic restart: never while the user talks, and always with
    /// a visible countdown that closing the dialog cancels.
    pub(super) fn poll_update_restart(&mut self) {
        if self.update_restart == UpdateRestart::Off {
            return;
        }
        if self.ui_state.updater.phase != UpdaterPhase::ReadyToRestart {
            self.stop_update_restart();
            return;
        }
        let in_call = self.in_voice_or_call();
        // The old client ran the countdown in a hidden window too, but it signed
        // the user in again afterwards. Without that, let them see it first.
        let unseen =
            self.update_session.is_none() && (self.host.is_hidden() || self.host.is_minimized());
        self.ui_state.updater.restart_waits_for_call = in_call;
        let now = Instant::now();
        match self.update_restart {
            _ if in_call || unseen => {
                self.update_restart = UpdateRestart::Waiting;
                self.ui_state.updater.countdown_secs = None;
            }
            UpdateRestart::Waiting => {
                if matches!(
                    self.ui_state.dialog,
                    DialogState::None | DialogState::Updater
                ) {
                    self.ui_state.dialog = DialogState::Updater;
                    self.update_restart = UpdateRestart::Countdown(now + RESTART_COUNTDOWN);
                    self.ui_state.updater.countdown_secs = Some(RESTART_COUNTDOWN.as_secs_f32());
                }
            }
            UpdateRestart::Countdown(_) if self.ui_state.dialog != DialogState::Updater => {
                self.stop_update_restart();
            }
            UpdateRestart::Countdown(deadline) if now >= deadline => {
                self.dispatch_ui_action(UiAction::RestartToApplyUpdate);
            }
            UpdateRestart::Countdown(deadline) => {
                self.ui_state.updater.countdown_secs = Some((deadline - now).as_secs_f32());
            }
            UpdateRestart::Off => {}
        }
    }

    fn stop_update_restart(&mut self) {
        self.update_restart = UpdateRestart::Off;
        self.ui_state.updater.countdown_secs = None;
        self.ui_state.updater.restart_waits_for_call = false;
    }

    /// Closing the dialog cancels a running countdown. While a call holds the
    /// restart back, it only hides the notice.
    pub(super) fn cancel_update_countdown(&mut self) {
        if matches!(self.update_restart, UpdateRestart::Countdown(_)) {
            self.stop_update_restart();
        }
    }

    pub(super) fn outcome_update_apply_failed(&mut self, error: String) {
        self.cues.updating = false;
        let still_staged = self.updater.as_ref().is_some_and(|updater| {
            if updater.phase() == UpdatePhase::Restored {
                // The same release would fail again: offer it, but never install
                // it automatically in this run.
                self.update_restored = true;
            }
            updater.recovery().pending().is_some()
        });
        self.ui_state.updater.phase = if still_staged {
            UpdaterPhase::ReadyToRestart
        } else {
            UpdaterPhase::Error
        };
        self.ui_state.updater.cancelling = false;
        self.ui_state.updater.error_message = Some(error.clone());
        self.push_toast("Update restart failed", &error, ToastTone::Error);
    }

    pub(super) fn action_check_for_updates(&mut self) {
        if matches!(
            self.ui_state.updater.phase,
            UpdaterPhase::Checking
                | UpdaterPhase::Downloading
                | UpdaterPhase::Verifying
                | UpdaterPhase::Installing
                | UpdaterPhase::ReadyToRestart
        ) {
            return;
        }
        if let Some(updater) = self.updater.clone() {
            let next_seq = self.update_check_seq.wrapping_add(1);
            self.ui_state.updater.phase = UpdaterPhase::Checking;
            self.ui_state.updater.auto_install_secs = None;
            self.auto_install_download_active = false;
            self.ui_state.updater.error_message = None;
            let tx = self.event_tx.clone();
            if self.spawn_task(async move {
                let cancel = CancelToken::new();
                let result = updater
                    .check_for_update(&cancel)
                    .await
                    .map_err(|e| e.to_string());
                let _ = tx
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::UpdateCheckCompleted {
                            seq: next_seq,
                            result,
                            quiet: false,
                        },
                    ))
                    .await;
            }) {
                self.update_check_seq = next_seq;
                self.quiet_update_check_in_flight = false;
            } else {
                self.ui_state.updater.phase = UpdaterPhase::Error;
                let err = "Cannot check for updates: async runtime is unavailable.";
                self.ui_state.updater.error_message = Some(err.to_owned());
                self.push_toast("Update check failed", err, ToastTone::Error);
            }
        } else {
            self.ui_state.updater.phase = UpdaterPhase::Idle;
            self.push_toast(
                "Updates",
                "Auto-updater is not configured for this build.",
                ToastTone::Info,
            );
        }
    }

    pub(super) fn action_start_update_download(&mut self) {
        let Some(updater) = self.updater.clone() else {
            self.auto_install_download_active = false;
            let err = "Auto-updater is not configured for this build.";
            self.ui_state.updater.phase = UpdaterPhase::Error;
            self.ui_state.updater.error_message = Some(err.to_owned());
            self.push_toast("Update download failed", err, ToastTone::Error);
            return;
        };
        let Some(info) = self
            .last_update_info
            .clone()
            .filter(|i| i.available && !i.url.is_empty())
        else {
            self.auto_install_download_active = false;
            let err = "No verified update metadata is loaded; run Check for Updates first.";
            self.ui_state.updater.phase = UpdaterPhase::Error;
            self.ui_state.updater.error_message = Some(err.to_owned());
            self.push_toast("Update download failed", err, ToastTone::Error);
            return;
        };
        self.ui_state.updater.phase = UpdaterPhase::Downloading;
        self.ui_state.updater.cancelling = false;
        self.ui_state.updater.auto_install_secs = None;
        self.ui_state.updater.error_message = None;
        self.ui_state.updater.downloaded_bytes = 0;
        self.ui_state.updater.progress_pct = 0.0;
        let tx = self.event_tx.clone();
        if !self.spawn_task(async move {
            let progress_tx = tx.clone();
            let updater_for_phase = Arc::clone(&updater);
            // Lightweight phase watcher projects Verifying/Installing transitions
            // that occur after `download_client_asset` finishes calling `on_progress`.
            let watch_done = Arc::new(AtomicBool::new(false));
            let watch_done_bg = Arc::clone(&watch_done);
            let watch_updater = Arc::clone(&updater);
            let watch_tx = tx.clone();
            let watcher = tokio::spawn(async move {
                let mut last = UpdatePhase::Downloading;
                while !watch_done_bg.load(Ordering::Acquire) {
                    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                    let cur = watch_updater.phase();
                    if cur != last {
                        last = cur;
                        let mapped = match cur {
                            UpdatePhase::Verifying => Some(UpdaterPhase::Verifying),
                            UpdatePhase::Installing => Some(UpdaterPhase::Installing),
                            UpdatePhase::Ready => Some(UpdaterPhase::ReadyToRestart),
                            _ => None,
                        };
                        if let Some(phase) = mapped {
                            let _ = watch_tx.try_send(BridgeEvent::AsyncOutcome(
                                BridgeAsyncOutcome::UpdatePhaseChanged { phase },
                            ));
                        }
                    }
                }
            });
            let res = updater
                .download_and_apply(&info, move |progress| {
                    let phase = match updater_for_phase.phase() {
                        UpdatePhase::Verifying => UpdaterPhase::Verifying,
                        UpdatePhase::Installing => UpdaterPhase::Installing,
                        UpdatePhase::Ready => UpdaterPhase::ReadyToRestart,
                        _ => UpdaterPhase::Downloading,
                    };
                    let speed_bps = if progress.bytes_per_second.is_finite()
                        && progress.bytes_per_second > 0.0
                    {
                        progress.bytes_per_second.round() as u64
                    } else {
                        0
                    };
                    let _ = progress_tx.try_send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::UpdateDownloadProgress {
                            downloaded: u64::try_from(progress.downloaded_bytes.max(0))
                                .unwrap_or(0),
                            total: u64::try_from(progress.total_bytes.max(0)).unwrap_or(0),
                            speed_bps,
                            phase,
                        },
                    ));
                })
                .await
                .map_err(|e| e.to_string());
            watch_done.store(true, Ordering::Release);
            watcher.abort();
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::UpdateDownloadCompleted { result: res },
                ))
                .await;
        }) {
            self.auto_install_download_active = false;
            let err = "Cannot download update: async runtime is unavailable.";
            self.ui_state.updater.phase = UpdaterPhase::Error;
            self.ui_state.updater.error_message = Some(err.to_owned());
            self.push_toast("Update download failed", err, ToastTone::Error);
        }
    }

    pub(super) fn action_restart_to_apply_update(&mut self) {
        self.stop_update_restart();
        let Some(updater) = self.updater.clone() else {
            let err = "Auto-updater is not configured for this build.";
            self.ui_state.updater.phase = UpdaterPhase::Error;
            self.ui_state.updater.error_message = Some(err.to_owned());
            self.push_toast("Update restart failed", err, ToastTone::Error);
            return;
        };
        if updater.recovery().pending().is_none() || updater.phase() != UpdatePhase::Ready {
            let err = "No staged update is ready to apply; download an update first.";
            self.ui_state.updater.phase = UpdaterPhase::Error;
            self.ui_state.updater.error_message = Some(err.to_owned());
            self.push_toast("Update restart failed", err, ToastTone::Error);
            return;
        }
        if let Err(err) = self.capture_session_for_update() {
            self.outcome_update_apply_failed(err);
            return;
        }
        let reconnect = Arc::clone(&self.reconnect_coordinator);
        let hooks = BridgeRestartHooks {
            app: Arc::clone(&self.app),
        };
        let tx = self.event_tx.clone();
        let announcement = self.say_updating();
        if !self.spawn_task(async move {
            tokio::time::sleep(announcement).await;
            if let Err(err) = updater.apply_and_restart(&reconnect, &hooks).await {
                let _ = tx
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::UpdateApplyFailed {
                            error: err.to_string(),
                        },
                    ))
                    .await;
            }
        }) {
            let err = "Cannot apply update: async runtime is unavailable.";
            self.ui_state.updater.phase = UpdaterPhase::Error;
            self.ui_state.updater.error_message = Some(err.to_owned());
            self.push_toast("Update restart failed", err, ToastTone::Error);
        } else {
            self.ui_state.updater.phase = UpdaterPhase::Installing;
            self.ui_state.updater.error_message = None;
        }
    }

    pub(super) fn action_cancel_update_download(&mut self) {
        let accepted = self.updater.as_ref().is_some_and(|u| u.cancel_update());
        self.ui_state.updater.cancelling = accepted;
        self.ui_state.updater.auto_install_secs = None;
        self.auto_install_download_active = false;
    }

    pub(super) fn action_dismiss_updater(&mut self) {
        self.cancel_update_countdown();
        self.ui_state.updater.visible = self.update_restart == UpdateRestart::Waiting;
        self.ui_state.updater.auto_install_secs = None;
        self.auto_install_download_active = false;
        if self.ui_state.dialog == DialogState::Updater {
            self.ui_state.dialog = DialogState::None;
        }
    }
}
