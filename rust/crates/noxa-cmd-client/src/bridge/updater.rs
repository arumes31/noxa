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
    /// "Client updating" is spoken until then; nothing has been started yet.
    Announcing {
        until: Instant,
        /// Whether the user already talked when asking for the restart.
        in_call: bool,
    },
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
        patch: bool,
    ) {
        self.ui_state.updater.phase = phase;
        // Falls back to the full file when the patch cannot be used.
        self.ui_state.updater.is_patch = patch;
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
        let in_call = self.in_voice_or_call();
        if let UpdateRestart::Announcing {
            until,
            in_call: accepted,
        } = self.update_restart
        {
            if in_call && !accepted {
                self.take_back_restart_announcement();
                self.update_restart = UpdateRestart::Waiting;
            } else {
                if Instant::now() >= until {
                    self.stop_update_restart();
                    self.start_update_restart();
                }
                return;
            }
        }
        if self.ui_state.updater.phase != UpdaterPhase::ReadyToRestart {
            self.stop_update_restart();
            return;
        }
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
            UpdateRestart::Off | UpdateRestart::Announcing { .. } => {}
        }
    }

    fn stop_update_restart(&mut self) {
        self.update_restart = UpdateRestart::Off;
        self.ui_state.updater.countdown_secs = None;
        self.ui_state.updater.restart_waits_for_call = false;
    }

    fn take_back_restart_announcement(&mut self) {
        self.cues.updating = false;
        self.clear_speech();
        self.ui_state.updater.phase = UpdaterPhase::ReadyToRestart;
    }

    /// The user closes the client: it must not start again by itself. The
    /// update stays in place for the next start.
    pub(super) fn cancel_update_restart_for_close(&mut self) {
        if matches!(self.update_restart, UpdateRestart::Announcing { .. }) {
            self.take_back_restart_announcement();
        }
        self.stop_update_restart();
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
        self.reset_update_views();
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
                            patch: progress.patch,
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
        if matches!(self.update_restart, UpdateRestart::Announcing { .. }) {
            return;
        }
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
        let in_call = self.in_voice_or_call();
        let until = Instant::now() + self.say_updating();
        self.update_restart = UpdateRestart::Announcing { until, in_call };
        self.ui_state.updater.phase = UpdaterPhase::Installing;
        self.ui_state.updater.error_message = None;
        self.poll_update_restart();
    }

    fn start_update_restart(&mut self) {
        let Some(updater) = self.updater.clone() else {
            return;
        };
        if let Err(err) = self.capture_session_for_update() {
            self.outcome_update_apply_failed(err);
            return;
        }
        let reconnect = Arc::clone(&self.reconnect_coordinator);
        let hooks = BridgeRestartHooks {
            app: Arc::clone(&self.app),
        };
        let tx = self.event_tx.clone();
        if !self.spawn_task(async move {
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
            self.cues.updating = false;
            let err = "Cannot apply update: async runtime is unavailable.";
            self.ui_state.updater.phase = UpdaterPhase::Error;
            self.ui_state.updater.error_message = Some(err.to_owned());
            self.push_toast("Update restart failed", err, ToastTone::Error);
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

#[cfg(test)]
mod tests {
    use noxa_client_updater::{AppliedClientUpdate, UpdaterConfig, UpdaterEngine};

    use super::*;
    use crate::bridge::BridgeConfig;

    fn staged() -> ClientUiBridge {
        let updater = Arc::new(UpdaterEngine::new(UpdaterConfig::default()));
        updater
            .recovery()
            .set_pending_for_test(Some(AppliedClientUpdate {
                target: "noxa-client.exe".into(),
                previous: ".noxa-previous-1.exe".into(),
                old_hash: [0; 32],
                new_hash: [1; 32],
                handoff: false,
                retain_failed_image: false,
            }));
        updater.operation().force_phase(UpdatePhase::Ready);
        let mut cfg = BridgeConfig::with_host(Arc::new(crate::host::HeadlessWindowHost::default()));
        cfg.app_config.settings.spoken_messages = false;
        cfg.updater = Some(updater);
        ClientUiBridge::new(cfg)
    }

    /// The state while "client updating" is spoken.
    fn announcing(in_call: bool) -> ClientUiBridge {
        let mut bridge = staged();
        bridge.cues.updating = true;
        bridge.ui_state.updater.phase = UpdaterPhase::Installing;
        bridge.update_restart = UpdateRestart::Announcing {
            until: Instant::now() + Duration::from_secs(60),
            in_call,
        };
        bridge
    }

    /// While `updating` stays set, closing the client is never announced.
    #[test]
    fn a_restart_that_does_not_happen_gives_the_goodbye_back() {
        let mut bridge = staged();
        // No runtime in this test, so the restart cannot start.
        bridge.dispatch_ui_action(UiAction::RestartToApplyUpdate);
        assert_eq!(bridge.ui_state().updater.phase, UpdaterPhase::Error);
        assert!(!bridge.cues.updating);

        bridge.cues.updating = true;
        bridge.outcome_update_apply_failed("start refused".to_owned());
        assert!(!bridge.cues.updating);
    }

    #[test]
    fn a_call_that_begins_during_the_announcement_is_not_cut_off() {
        for accepted in [false, true] {
            let mut bridge = announcing(accepted);
            bridge.ui_state.servers = vec![noxa_ui::ServerTabState {
                connected: true,
                voice_channel_id: 7,
                ..Default::default()
            }];
            bridge.poll_update_restart();
            if accepted {
                // "Restart now" pressed in a call: the user has decided.
                assert!(bridge.cues.updating);
                assert_eq!(bridge.ui_state().updater.phase, UpdaterPhase::Installing);
            } else {
                assert!(!bridge.cues.updating);
                assert_eq!(bridge.update_restart, UpdateRestart::Waiting);
                assert!(bridge.ui_state().updater.restart_waits_for_call);
                assert_eq!(
                    bridge.ui_state().updater.phase,
                    UpdaterPhase::ReadyToRestart
                );
            }
        }
    }

    #[test]
    fn closing_the_client_stops_a_restart_that_has_not_begun() {
        let mut bridge = announcing(false);
        bridge.event_app_closing();
        assert_eq!(bridge.update_restart, UpdateRestart::Off);
        assert!(!bridge.cues.updating);

        let mut bridge = staged();
        bridge.ui_state.updater.phase = UpdaterPhase::ReadyToRestart;
        bridge.update_restart = UpdateRestart::Countdown(Instant::now());
        bridge.event_app_closing();
        assert_eq!(bridge.update_restart, UpdateRestart::Off);
    }

    #[test]
    fn a_waiting_close_event_comes_before_the_restart() {
        let mut bridge = announcing(false);
        bridge.update_restart = UpdateRestart::Announcing {
            until: Instant::now(),
            in_call: false,
        };
        bridge
            .event_sender()
            .try_send(BridgeEvent::AppEvent {
                origin_tab_id: None,
                name: "app_closing".to_owned(),
                payload: serde_json::Value::Null,
            })
            .unwrap();
        bridge.drain_events();
        assert_eq!(bridge.update_restart, UpdateRestart::Off);
        // A restart that had begun would have failed here, without a runtime.
        assert_eq!(
            bridge.ui_state().updater.phase,
            UpdaterPhase::ReadyToRestart
        );
    }
}
