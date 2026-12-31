//! Settings persistence, appearance toggles, and hotkeys.

use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use noxa_client::app::ControlBenchmarkReport;
use noxa_client::desktop::HotkeyEvent;
use noxa_client::identity::IdentityEntry;
use noxa_client::security::hotkeyspec::validate_hotkey_spec;
use noxa_client::settings::{
    Settings, merge_settings_edit, normalize_settings, valid_overlay_color, validate_settings,
};
use noxa_ui::{
    DialogState, LocalIdentityItem, SettingsTab, SpeechLocale, ThemeId, ToastTone, UiAction,
};
use zeroize::Zeroizing;

use super::ClientUiBridge;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::shorten_uid;

pub(super) fn identity_entry_to_ui(entry: IdentityEntry) -> LocalIdentityItem {
    LocalIdentityItem {
        id: entry.id,
        name: entry.name,
        unique_id: entry.unique_id,
        active: entry.active,
        created_at: entry.created_at,
        exported_at: entry.exported_at,
        security_level: entry.security_level,
        protection: entry.protection,
        error: entry.error,
    }
}

/// Filters out unhandled global hotkeys (`whisper_reply_hotkey`, `hotkey_zen`,
/// `hotkey_compact`) before registering Win32 system-wide hotkeys so noXa never
/// hijacks keys from other applications until listen-only hotkeys land on
/// `fix/client-update-desktop`.
pub(super) fn supported_hotkey_settings(settings: &Settings) -> Settings {
    let mut filtered = settings.clone();
    filtered.whisper_reply_hotkey.clear();
    filtered.hotkey_zen.clear();
    filtered.hotkey_compact.clear();
    filtered
}

fn validate_settings_before_save(next: &Settings) -> Result<(), String> {
    let mut normalized = next.clone();
    normalized.accent_color = normalized.accent_color.trim().to_owned();
    normalized.gaming_overlay_self_color = normalized.gaming_overlay_self_color.trim().to_owned();
    validate_settings(&normalized)?;
    if let Err(err) = validate_hotkey_spec(&normalized.hotkey_deafen) {
        return Err(format!("deafen hotkey: {err}"));
    }
    if let Err(err) = validate_hotkey_spec(&normalized.hotkey_compact) {
        return Err(format!("compact hotkey: {err}"));
    }
    if !normalized.accent_color.is_empty() && !valid_overlay_color(&normalized.accent_color) {
        return Err("custom accent color must be #RRGGBB (e.g. #34d9ef)".to_owned());
    }
    Ok(())
}

fn populate_settings_base(mut snapshot: Settings) -> Settings {
    snapshot.settings_base.clear();
    if let Ok(raw) = serde_json::to_string(&snapshot) {
        snapshot.settings_base = raw;
    }
    snapshot
}

pub(super) fn sync_quick_toggle_in_draft(
    draft: &mut noxa_ui::SettingsDraft,
    apply_field: impl Fn(&mut Settings),
) {
    apply_field(&mut draft.settings);
    if let Some(ref mut committed) = draft.committed_snapshot {
        apply_field(committed);
        let refreshed = populate_settings_base(committed.clone());
        let new_base = refreshed.settings_base.clone();
        *committed = refreshed;
        if !draft.settings.settings_base.is_empty() {
            draft.settings.settings_base = new_base;
        }
    }
}

/// Formats a live control-plane RTT benchmark report into a single readable summary line.
pub(super) fn format_control_benchmark_report(report: &ControlBenchmarkReport) -> String {
    if report.samples_ms.is_empty() {
        return format!(
            "No benchmark replies received • Transport: {}",
            report.security
        );
    }
    let min = report.samples_ms.iter().copied().min().unwrap_or(0);
    let max = report.samples_ms.iter().copied().max().unwrap_or(0);
    let sum: u64 = report.samples_ms.iter().map(|&v| u64::from(v)).sum();
    let avg = sum as f64 / report.samples_ms.len() as f64;
    let jitter = if report.samples_ms.len() >= 2 {
        let diffs: u64 = report
            .samples_ms
            .windows(2)
            .map(|w| u64::from(w[0].abs_diff(w[1])))
            .sum();
        diffs as f64 / (report.samples_ms.len() - 1) as f64
    } else {
        0.0
    };
    let attempted = report.attempted.max(report.samples_ms.len());
    let lost = attempted.saturating_sub(report.samples_ms.len());
    let loss_pct = (lost as f64 * 100.0) / attempted as f64;
    format!(
        "RTT avg {avg:.1} ms (min {min} ms / max {max} ms) • Jitter {jitter:.1} ms • Replies {}/{attempted} ({loss_pct:.0}% loss) • Transport: {}",
        report.samples_ms.len(),
        report.security
    )
}

impl ClientUiBridge {
    pub(super) fn apply_hotkey_event(&mut self, event: HotkeyEvent) {
        match event {
            HotkeyEvent::Triggered(action) => match action.as_str() {
                "ptt_down" => self.dispatch_ui_action(UiAction::SetPttActive(true)),
                "ptt_up" => self.dispatch_ui_action(UiAction::SetPttActive(false)),
                "mute_toggle" => self.dispatch_ui_action(UiAction::ToggleMicMute),
                "deafen_toggle" => self.dispatch_ui_action(UiAction::ToggleDeafen),
                "compact_toggle" => self.action_toggle_compact_mode(false),
                _ => {}
            },
            HotkeyEvent::Status(status) => {
                if status.registered || status.error.trim().is_empty() {
                    self.ui_state
                        .settings_draft
                        .hotkey_errors
                        .remove(&status.action);
                } else {
                    let msg = status.error.trim().to_owned();
                    self.ui_state
                        .settings_draft
                        .hotkey_errors
                        .insert(status.action.clone(), msg.clone());
                    let label = match status.action.as_str() {
                        "ptt" => "Push-to-Talk",
                        "mute_toggle" => "Mute toggle",
                        "deafen_toggle" => "Deafen toggle",
                        "compact_toggle" => "Compact mode",
                        other => other,
                    };
                    let toast_body = format!("{label} hotkey could not be registered: {msg}");
                    self.push_toast("Hotkey registration failed", &toast_body, ToastTone::Warn);
                }
            }
            HotkeyEvent::Binding(_) => {}
        }
    }

    /// Refreshes the 3-way merge baseline (`committed_snapshot` + `settings_base`)
    /// from the live persisted settings while keeping the user's unsaved edits so
    /// a subsequent Save/Apply succeeds cleanly after a concurrent change (`REVIEW-584-585.md` #10).
    pub(super) fn action_reload_settings_baseline(&mut self) {
        let fresh = populate_settings_base(self.app.get_settings());
        self.ui_state.settings_draft.settings.settings_base = fresh.settings_base.clone();
        self.ui_state.settings_draft.committed_snapshot = Some(fresh);
        self.ui_state.settings_draft.save_conflict = false;
        self.ui_state.settings_draft.save_status_is_error = false;
        self.ui_state.settings_draft.save_status = Some(
            "Baseline reloaded with your edits preserved — click Save Settings to apply."
                .to_owned(),
        );
    }

    pub(super) fn action_open_settings(&mut self, tab: SettingsTab) {
        if !self.ui_state.settings_draft.dirty {
            let committed = populate_settings_base(self.app.get_settings());
            self.ui_state.settings_draft.settings = committed.clone();
            // Explicitly refresh `committed_snapshot` so a prior `begin_edit()` from
            // `NoxaUiShell` cannot leave a stale pre-refresh snapshot behind.
            self.ui_state.settings_draft.committed_snapshot = Some(committed.clone());
            self.ui_state.settings_draft.speech_locale =
                SpeechLocale::from_code(&committed.speech_language);
        } else {
            self.ui_state.settings_draft.begin_edit();
        }
        self.ui_state.settings_draft.active_tab = tab;
        self.ui_state.dialog = DialogState::Settings;
        if tab == SettingsTab::AccountIdentity {
            self.refresh_local_identities();
        }
        if tab == SettingsTab::DevicesE2eeTrust
            && self.app.connected()
            && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
        {
            let app = Arc::clone(&self.app);
            let tx = self.event_tx.clone();
            let repaint_ctx = Arc::clone(&self.repaint_ctx);
            let tid = tab_id.clone();
            let _ = self.spawn_task(async move {
                let result = app.list_devices_for_tab(&tid).await;
                let _ = tx
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::DevicesLoaded {
                            tab_id: tid,
                            result,
                        },
                    ))
                    .await;
                wake_repaint(&repaint_ctx);
            });
        }
    }

    pub(super) fn action_toggle_compact_mode(&mut self, already_toggled: bool) {
        if !already_toggled {
            self.ui_state.compact_mode = !self.ui_state.compact_mode;
        }
        let next = self.ui_state.compact_mode;
        if let Ok(updated) = self.app.update_settings(|s| {
            s.compact_mode = next;
        }) {
            *self
                .settings_snapshot
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = updated.clone();
            let compact = updated.compact_mode;
            sync_quick_toggle_in_draft(&mut self.ui_state.settings_draft, |s| {
                s.compact_mode = compact;
            });
        }
    }

    pub(super) fn action_toggle_always_on_top(&mut self) {
        let next = !self.ui_state.settings_draft.settings.always_on_top;
        match self.app.update_settings(|s| {
            s.always_on_top = next;
        }) {
            Ok(updated) => {
                self.host.set_always_on_top(updated.always_on_top);
                *self
                    .settings_snapshot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = updated.clone();
                let aot = updated.always_on_top;
                sync_quick_toggle_in_draft(&mut self.ui_state.settings_draft, |s| {
                    s.always_on_top = aot;
                });
                self.push_toast(
                    "Window",
                    if updated.always_on_top {
                        "Always on top enabled."
                    } else {
                        "Always on top disabled."
                    },
                    ToastTone::Info,
                );
            }
            Err(err) => {
                self.push_toast(
                    "Window",
                    &format!("Failed to save Always on Top: {err}"),
                    ToastTone::Warn,
                );
            }
        }
    }

    pub(super) fn action_apply_theme(&mut self, theme_id: ThemeId) {
        self.ui_state.settings_draft.settings.theme = theme_id.as_str().to_owned();
        self.ui_state.settings_draft.dirty = true;
    }

    pub(super) fn refresh_local_identities(&mut self) {
        let entries = self.app.list_identities();
        self.ui_state.settings_draft.identities =
            entries.into_iter().map(identity_entry_to_ui).collect();
        let uid = self.app.identity_uid();
        self.ui_state.settings_draft.identity_uid = uid.clone();
        self.ui_state.login.identity_uid_short = shorten_uid(&uid);
        let active_id = self.app.get_settings().active_identity;
        *self
            .settings_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = self.app.get_settings();
        sync_quick_toggle_in_draft(&mut self.ui_state.settings_draft, |s| {
            s.active_identity = active_id.clone();
        });
    }

    pub(super) fn action_create_identity(&mut self, name: String) {
        match self.app.create_identity(&name) {
            Ok(id) => {
                self.refresh_local_identities();
                let msg = format!("Created local identity '{name}' ({id}).");
                self.ui_state.settings_draft.save_status = Some(msg.clone());
                self.push_toast("Identity created", &msg, ToastTone::Success);
            }
            Err(err) => {
                self.ui_state.settings_draft.save_status = Some(err.clone());
                self.push_toast("Create identity failed", &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_switch_identity(&mut self, id: String) {
        match self.app.switch_identity(&id) {
            Ok(()) => {
                self.refresh_local_identities();
                let msg = "Switched active identity (applies on your next connection).".to_owned();
                self.ui_state.settings_draft.save_status = Some(msg.clone());
                self.push_toast("Identity switched", &msg, ToastTone::Success);
            }
            Err(err) => {
                self.ui_state.settings_draft.save_status = Some(err.clone());
                self.push_toast("Switch identity failed", &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_rename_identity(&mut self, id: String, name: String) {
        match self.app.rename_identity(&id, &name) {
            Ok(()) => {
                self.refresh_local_identities();
                let msg = format!("Renamed identity to '{name}'.");
                self.ui_state.settings_draft.save_status = Some(msg.clone());
                self.push_toast("Identity renamed", &msg, ToastTone::Success);
            }
            Err(err) => {
                self.ui_state.settings_draft.save_status = Some(err.clone());
                self.push_toast("Rename identity failed", &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_delete_identity(&mut self, id: String, confirm_unexported: bool) {
        match self.app.delete_identity(&id, confirm_unexported) {
            Ok(()) => {
                self.refresh_local_identities();
                let msg = "Local identity deleted.".to_owned();
                self.ui_state.settings_draft.save_status = Some(msg.clone());
                self.push_toast("Identity deleted", &msg, ToastTone::Success);
            }
            Err(err) => {
                self.ui_state.settings_draft.save_status = Some(err.clone());
                self.push_toast("Delete identity failed", &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_restore_identity_encrypted(&mut self) {
        let passphrase = Zeroizing::new(std::mem::take(
            &mut self.ui_state.settings_draft.restore_passphrase,
        ));
        let path_str = self.ui_state.settings_draft.restore_path.trim().to_owned();
        if path_str.is_empty() {
            self.push_toast(
                "Restore path required",
                "Enter the path to a .noxaid encrypted identity backup.",
                ToastTone::Error,
            );
            return;
        }
        if passphrase.trim().is_empty() {
            self.push_toast(
                "Backup passphrase required",
                "Enter the backup passphrase before restoring an encrypted identity.",
                ToastTone::Error,
            );
            return;
        }
        // shortcut: runs Argon2id decrypt inline (~150 ms) in bridge/settings.rs to avoid
        // editing bridge/account.rs and bridge/events.rs while fix/client-encryption-parity
        // is active; move to bridge/account.rs async outcome once merged.
        match self
            .app
            .restore_identity_encrypted_from(Path::new(&path_str), &passphrase)
        {
            Ok(adopted_id) => {
                self.ui_state.settings_draft.restore_path.clear();
                self.refresh_local_identities();
                let msg = format!(
                    "Restored and activated identity '{adopted_id}' (applies on next connection)."
                );
                self.ui_state.settings_draft.save_status = Some(msg.clone());
                self.push_toast("Identity restored", &msg, ToastTone::Success);
            }
            Err(err) => {
                self.ui_state.settings_draft.save_status = Some(err.clone());
                self.push_toast("Identity restore failed", &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_snooze_notifications(&mut self, minutes: i32) {
        if !matches!(minutes, 0 | 30 | 60) {
            self.push_toast(
                "Notifications",
                "Snooze duration must be Off, 30 min, or 60 min.",
                ToastTone::Warn,
            );
            return;
        }
        let until_ms = if minutes > 0 {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            now_ms + i64::from(minutes) * 60_000
        } else {
            0
        };
        match self.app.update_settings(|s| {
            s.notification_snooze_until = until_ms;
        }) {
            Ok(updated) => {
                *self
                    .settings_snapshot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = updated.clone();
                let persisted = updated.notification_snooze_until;
                sync_quick_toggle_in_draft(&mut self.ui_state.settings_draft, |s| {
                    s.notification_snooze_until = persisted;
                });
                let msg = if minutes > 0 {
                    format!("Notifications snoozed for {minutes} minutes.")
                } else {
                    "Notification snooze cleared.".to_owned()
                };
                self.push_toast("Notifications", &msg, ToastTone::Info);
            }
            Err(err) => {
                self.push_toast(
                    "Notifications",
                    &format!("Failed to update snooze: {err}"),
                    ToastTone::Warn,
                );
            }
        }
    }

    pub(super) fn action_preview_sound_cue(&mut self, cue_id: String, volume_pct: i32) {
        if volume_pct <= 0 {
            self.push_toast(
                "Sound preview",
                "Sound volume is 0% — raise Sound volume to audition sound effects.",
                ToastTone::Info,
            );
            return;
        }
        let Some(cue) = self.audio_cues.resolve_sound(&cue_id) else {
            self.push_toast(
                "Sound preview",
                &format!("Sound cue '{cue_id}' is not available."),
                ToastTone::Warn,
            );
            return;
        };
        let vol = (volume_pct.clamp(0, 200) as f32) / 100.0;
        if let Err(err) = self.audio_playback.play_cue(&cue, cue.gain * vol) {
            self.push_toast(
                "Sound preview",
                &format!("Could not play sound preview: {err}"),
                ToastTone::Warn,
            );
        }
    }

    pub(super) fn action_preview_speech_cue(&mut self, locale: SpeechLocale, volume_pct: i32) {
        if volume_pct <= 0 {
            self.push_toast(
                "Speech preview",
                "Speech volume is 0% — raise Speech volume to audition announcements.",
                ToastTone::Info,
            );
            return;
        }
        let Some(cue) = self.audio_cues.resolve_speech(locale, "microphone_unmuted") else {
            self.push_toast(
                "Speech preview",
                &format!(
                    "Spoken preview clip for {} is not available.",
                    locale.display_name()
                ),
                ToastTone::Warn,
            );
            return;
        };
        let vol = (volume_pct.clamp(0, 200) as f32) / 100.0;
        if let Err(err) = self.audio_playback.play_cue(&cue, cue.gain * vol) {
            self.push_toast(
                "Speech preview",
                &format!("Could not play speech preview: {err}"),
                ToastTone::Warn,
            );
        }
    }

    pub(super) fn action_run_connection_benchmark(&mut self) {
        self.ui_state.settings_draft.benchmark_running = true;
        let active_tab_id = self
            .ui_state
            .active_server()
            .filter(|s| s.connected)
            .map(|s| s.tab_id.clone());
        let Some(tab_id) = active_tab_id else {
            let summary =
                "Not connected — connect to a server first to run a benchmark.".to_owned();
            let _ = self.event_tx.try_send(BridgeEvent::AsyncOutcome(
                BridgeAsyncOutcome::BenchmarkCompleted { summary },
            ));
            return;
        };
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint_ctx = Arc::clone(&self.repaint_ctx);
        let tid = tab_id.clone();
        if !self.spawn_task(async move {
            let summary = match app.probe_tab_rtt_samples(&tid, 5).await {
                Ok(report) => format_control_benchmark_report(&report),
                Err(err) => format!("Benchmark failed: {err}"),
            };
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::BenchmarkCompleted { summary },
                ))
                .await;
            wake_repaint(&repaint_ctx);
        }) {
            let sec = self.app.connection_security_for_tab(&tab_id);
            let _ = self.event_tx.try_send(BridgeEvent::AsyncOutcome(
                BridgeAsyncOutcome::BenchmarkCompleted {
                    summary: format!("Transport security: {sec}"),
                },
            ));
        }
    }

    pub(super) fn save_settings_inner(
        &mut self,
        mut next: Settings,
        preserve_external_fields: bool,
    ) {
        next.accent_color = next.accent_color.trim().to_owned();
        next.gaming_overlay_self_color = next.gaming_overlay_self_color.trim().to_owned();

        if let Err(err) = validate_settings_before_save(&next) {
            // Preserve the user's in-progress draft and keep Settings open so
            // validation errors never discard edits or leave unsaved theme changes active.
            self.ui_state.dialog = DialogState::Settings;
            if self.ui_state.settings_draft.committed_snapshot.is_none() {
                self.ui_state.settings_draft.committed_snapshot =
                    Some(populate_settings_base(self.app.get_settings()));
            }
            self.ui_state.settings_draft.dirty = true;
            self.ui_state.settings_draft.save_status_is_error = true;
            self.ui_state.settings_draft.save_conflict = false;
            self.ui_state.settings_draft.save_status = Some(format!("Invalid: {err}"));
            self.push_toast("Settings error", &err, ToastTone::Error);
            return;
        }
        // Populate `settings_base` from the pre-edit snapshot when the caller did not set one
        // so 3-way `merge_settings_edit` preserves concurrent background updates (`OPT-001`).
        if preserve_external_fields
            && next.settings_base.is_empty()
            && let Some(committed) = &self.ui_state.settings_draft.committed_snapshot
        {
            let mut base = committed.clone();
            base.settings_base.clear();
            if let Ok(raw) = serde_json::to_string(&base) {
                next.settings_base = raw;
            }
        }
        let draft_recents = self
            .ui_state
            .settings_draft
            .committed_snapshot
            .as_ref()
            .map(|c| c.recents.clone())
            .unwrap_or_else(|| self.ui_state.settings_draft.settings.recents.clone());

        // Preflight the 3-way merge before entering `update_settings` so an obvious
        // merge conflict fails without an unnecessary disk write.
        let preflight_err = if preserve_external_fields && !next.settings_base.is_empty() {
            merge_settings_edit(&self.app.get_settings(), next.clone()).err()
        } else {
            None
        };

        let mut merge_err: Option<String> = preflight_err;
        let save_result = if merge_err.is_none() {
            Some(self.app.update_settings(|s| {
                let candidate = if preserve_external_fields && !next.settings_base.is_empty() {
                    match merge_settings_edit(s, next.clone()) {
                        Ok(merged) => merged,
                        Err(err) => {
                            merge_err = Some(err);
                            return;
                        }
                    }
                } else {
                    let mut direct = next.clone();
                    if preserve_external_fields
                        && (direct.recents == draft_recents
                            || (direct.recents.is_empty() && !s.recents.is_empty()))
                    {
                        direct.recents = s.recents.clone();
                    }
                    direct
                };
                let mut normalized = normalize_settings(candidate);
                normalized.settings_base.clear();
                *s = normalized;
            }))
        } else {
            None
        };

        let final_result = match (merge_err, save_result) {
            (Some(err), _) => Err(err),
            (None, Some(res)) => res,
            (None, None) => Err("settings save aborted".to_owned()),
        };

        match final_result {
            Ok(saved) => {
                *self
                    .settings_snapshot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = saved.clone();
                self.hotkeys
                    .apply_settings_hotkeys(&supported_hotkey_settings(&saved));
                self.ui_state.compact_mode = saved.compact_mode;
                let _ = self.host.set_opacity(saved.window_opacity);
                self.host.set_always_on_top(saved.always_on_top);
                self.ui_state.login.recents = saved.recents.clone();
                self.ui_state.login.bookmarks = saved.bookmarks.clone();
                let with_base = populate_settings_base(saved.clone());
                self.ui_state.settings_draft.settings = with_base.clone();
                self.ui_state.settings_draft.speech_locale =
                    SpeechLocale::from_code(&saved.speech_language);
                self.ui_state.settings_draft.commit_edit();
                if self.ui_state.dialog == DialogState::Settings {
                    // When saving via Apply (modal still open), refresh the pre-edit snapshot
                    // to the newly committed settings so a subsequent Cancel only reverts later edits.
                    self.ui_state.settings_draft.committed_snapshot = Some(with_base);
                    self.ui_state.settings_draft.save_status = Some("Applied".to_owned());
                } else {
                    self.ui_state.settings_draft.save_status = Some("Saved".to_owned());
                }
                self.sync_voice_controllers();
                let protection_res = self
                    .app
                    .apply_identity_protection_mode(&saved.identity_key_protection);
                self.refresh_local_identities();
                if let Err(err) = protection_res {
                    let msg = format!("Settings saved, but key protection update failed: {err}");
                    self.ui_state.settings_draft.save_status_is_error = true;
                    self.ui_state.settings_draft.save_status = Some(msg.clone());
                    self.push_toast("Key protection", &msg, ToastTone::Warn);
                } else {
                    self.ui_state.settings_draft.save_status_is_error = false;
                    self.ui_state.settings_draft.save_conflict = false;
                    self.push_toast("Settings", "Settings saved.", ToastTone::Success);
                }
            }
            Err(err) => {
                // Keep Settings open with the last committed rollback baseline intact so
                // the user can either fix & retry or Cancel back to persisted settings (`SET-002`).
                self.ui_state.dialog = DialogState::Settings;
                if self.ui_state.settings_draft.committed_snapshot.is_none() {
                    self.ui_state.settings_draft.committed_snapshot =
                        Some(populate_settings_base(self.app.get_settings()));
                }
                self.ui_state.settings_draft.dirty = true;
                self.ui_state.settings_draft.save_status_is_error = true;
                self.ui_state.settings_draft.save_conflict = err.contains("changed elsewhere");
                self.ui_state.settings_draft.save_status = Some(err.clone());
                self.push_toast("Settings error", &err, ToastTone::Error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_hotkey_settings_filters_unhandled_including_compact() {
        let s = Settings {
            hotkey_ptt: "Space".to_owned(),
            hotkey_compact: "Ctrl+Shift+C".to_owned(),
            hotkey_zen: "Ctrl+Shift+Z".to_owned(),
            whisper_reply_hotkey: "Ctrl+R".to_owned(),
            ..Default::default()
        };

        let filtered = supported_hotkey_settings(&s);
        assert_eq!(filtered.hotkey_ptt, "Space");
        assert!(filtered.hotkey_compact.is_empty());
        assert!(filtered.hotkey_zen.is_empty());
        assert!(filtered.whisper_reply_hotkey.is_empty());
    }

    #[test]
    fn validate_settings_before_save_accepts_layout_chars_and_rejects_bad_accent() {
        let mut s = Settings::default();
        assert!(validate_settings_before_save(&s).is_ok());

        // Single-character DE/EN layout keys from legacy profiles must always save.
        s.hotkey_ptt = "ö".to_owned();
        s.hotkey_mute = "Ctrl+ö".to_owned();
        s.hotkey_deafen = "+".to_owned();
        s.hotkey_compact = "Ctrl++".to_owned();
        assert!(validate_settings_before_save(&s).is_ok());

        // Invalid deafen or compact bindings must be rejected at save time just like inline hints.
        s.hotkey_deafen = "NotARealKey".to_owned();
        assert!(validate_settings_before_save(&s).is_err());
        s.hotkey_deafen = String::new();
        s.hotkey_compact = "NotARealKey".to_owned();
        assert!(validate_settings_before_save(&s).is_err());
        s.hotkey_compact = String::new();

        // Whitespace-padded valid hex colors must pass consistently with inline UI hints.
        s.gaming_overlay_self_color = " #43c798 ".to_owned();
        s.accent_color = " #34d9ef ".to_owned();
        assert!(validate_settings_before_save(&s).is_ok());

        s.accent_color = "cyan".to_owned();
        assert!(validate_settings_before_save(&s).is_err());

        s.accent_color = "#43c798".to_owned();
        assert!(validate_settings_before_save(&s).is_ok());
    }

    #[test]
    fn transactional_merge_preserves_concurrent_background_writes() {
        let committed = populate_settings_base(Settings::default());
        let mut edited = committed.clone();
        edited.window_opacity = 80;
        edited.ui_font = "sora".to_owned();

        // Simulate a concurrent background mutation (e.g. blocking a user while Settings was open).
        let mut live = Settings::default();
        live.blocked_users.push("u-spammer".to_owned());

        let merged = merge_settings_edit(&live, edited).expect("3-way merge should succeed");
        assert_eq!(merged.window_opacity, 80);
        assert_eq!(merged.ui_font, "sora");
        assert_eq!(
            merged.blocked_users,
            vec!["u-spammer".to_owned()],
            "concurrent background writes must survive Settings save"
        );
    }

    #[test]
    fn format_control_benchmark_report_computes_rtt_jitter_and_loss() {
        let report = ControlBenchmarkReport {
            samples_ms: vec![10, 14, 12, 16],
            attempted: 5,
            security: "TLS 1.3 (verified)".to_owned(),
        };
        let summary = format_control_benchmark_report(&report);
        assert!(summary.contains("RTT avg 13.0 ms"), "summary: {summary}");
        assert!(
            summary.contains("min 10 ms / max 16 ms"),
            "summary: {summary}"
        );
        assert!(summary.contains("Jitter 3.3 ms"), "summary: {summary}");
        assert!(
            summary.contains("Replies 4/5 (20% loss)"),
            "summary: {summary}"
        );
        assert!(summary.contains("TLS 1.3 (verified)"), "summary: {summary}");
    }

    #[test]
    fn bridge_snooze_audio_previews_identities_and_live_protection_rewrite() {
        use std::sync::Mutex;

        use noxa_client::app::AppConfig;
        use noxa_client::identity::IdentityManager;
        use noxa_client::keyprotect::{KeyProtectError, KeyProtector};
        use zeroize::Zeroizing;

        use crate::audio_cues::{AudioCueResolver, AudioPlaybackBackend, ResolvedAudioCue};
        use crate::bridge::{BridgeConfig, ClientUiBridge};
        use crate::host::HeadlessWindowHost;

        struct RecordingAudio {
            played: Mutex<Vec<(String, f32)>>,
        }
        impl AudioPlaybackBackend for RecordingAudio {
            fn play_cue(&self, cue: &ResolvedAudioCue, gain: f32) -> Result<(), String> {
                self.played
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((cue.id.to_owned(), gain));
                Ok(())
            }
            fn stop_all(&self) {}
        }

        struct MockProtector;
        impl KeyProtector for MockProtector {
            fn available(&self) -> bool {
                true
            }
            fn protection_name(&self) -> &str {
                "MockDPAPI"
            }
            fn protect(&self, plain: &[u8]) -> Result<Vec<u8>, KeyProtectError> {
                Ok(plain.iter().map(|b| b ^ 0x5A).collect())
            }
            fn unprotect(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyProtectError> {
                Ok(Zeroizing::new(blob.iter().map(|b| b ^ 0x5A).collect()))
            }
        }

        struct TempDirGuard(std::path::PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "noxa-p16-settings-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("create temp test dir");
        let _tmp_guard = TempDirGuard(root.clone());

        let settings_path = root.join("settings.json");
        let mgr = IdentityManager::new(&root, "", "off", Some(Arc::new(MockProtector)));
        let audio = Arc::new(RecordingAudio {
            played: Mutex::new(Vec::new()),
        });
        let repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .canonicalize()
            .expect("repo root");

        let mut cfg = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
        cfg.app_config = AppConfig {
            settings: Settings {
                identity_key_protection: "off".to_owned(),
                ..Default::default()
            },
            settings_path: Some(settings_path),
            config_dir: Some(root.clone()),
            identity_manager: Some(mgr),
            ..Default::default()
        };
        cfg.audio_cues = AudioCueResolver::from_repo_root(&repo_root);
        cfg.audio_playback = Arc::clone(&audio) as Arc<dyn AudioPlaybackBackend>;
        let mut bridge = ClientUiBridge::new(cfg);

        // 1. Snooze persists and clears cleanly.
        bridge.dispatch_ui_action(UiAction::SnoozeNotifications(30));
        assert!(
            bridge.app().get_settings().notification_snooze_until > 0,
            "SnoozeNotifications(30) must persist notification_snooze_until"
        );
        bridge.dispatch_ui_action(UiAction::SnoozeNotifications(0));
        assert_eq!(
            bridge.app().get_settings().notification_snooze_until,
            0,
            "SnoozeNotifications(0) must clear notification_snooze_until"
        );

        // 2. Sound and speech previews invoke AudioPlaybackBackend with draft volume.
        bridge.dispatch_ui_action(UiAction::PreviewSoundCue {
            cue_id: "connection_connected".to_owned(),
            volume_pct: 50,
        });
        bridge.dispatch_ui_action(UiAction::PreviewSpeechCue {
            locale: SpeechLocale::De,
            volume_pct: 80,
        });
        {
            let played = audio.played.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(played.len(), 2, "expected 2 preview playbacks: {played:?}");
            assert_eq!(played[0].0, "connection_connected");
            assert_eq!(played[1].0, "microphone_unmuted");
        }

        // 3. Local identities: cannot delete last identity, create, refuse unexported delete without confirm,
        //    rename, switch, live protection apply, export + restore encrypted backup.
        assert_eq!(bridge.ui_state().settings_draft.identities.len(), 1);
        let default_id = bridge.ui_state().settings_draft.identities[0].id.clone();
        bridge.dispatch_ui_action(UiAction::DeleteIdentity {
            id: default_id,
            confirm_unexported: true,
        });
        assert_eq!(
            bridge.ui_state().settings_draft.identities.len(),
            1,
            "must refuse deleting the last remaining identity"
        );

        bridge.dispatch_ui_action(UiAction::CreateIdentity("Work".to_owned()));
        assert_eq!(bridge.ui_state().settings_draft.identities.len(), 2);
        let work_id = bridge
            .ui_state()
            .settings_draft
            .identities
            .iter()
            .find(|i| i.name == "Work")
            .expect("created Work identity")
            .id
            .clone();

        // Refusing unexported delete when confirm_unexported == false.
        bridge.dispatch_ui_action(UiAction::DeleteIdentity {
            id: work_id.clone(),
            confirm_unexported: false,
        });
        assert_eq!(
            bridge.ui_state().settings_draft.identities.len(),
            2,
            "must refuse deleting an unexported identity without explicit confirmation"
        );

        bridge.dispatch_ui_action(UiAction::RenameIdentity {
            id: work_id.clone(),
            name: "Studio".to_owned(),
        });
        assert!(
            bridge
                .ui_state()
                .settings_draft
                .identities
                .iter()
                .any(|i| i.id == work_id && i.name == "Studio")
        );
        bridge.dispatch_ui_action(UiAction::SwitchIdentity(work_id.clone()));
        assert_eq!(bridge.app().get_settings().active_identity, work_id);

        // 4. Saving identity_key_protection = "auto" immediately protects keys on disk.
        let mut protect_settings = bridge.app().get_settings();
        protect_settings.identity_key_protection = String::new(); // "auto"
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(protect_settings)));
        assert!(
            bridge
                .ui_state()
                .settings_draft
                .identities
                .iter()
                .all(|i| i.protection == "dpapi"),
            "saving auto key protection must immediately protect existing local keys: {:?}",
            bridge.ui_state().settings_draft.identities
        );

        // 5. Export encrypted backup and restore it via RestoreIdentityEncrypted.
        let backup_path = root.join("studio-backup.noxaid");
        bridge
            .export_identity_encrypted(&backup_path, "test-passphrase-123")
            .expect("export encrypted backup");
        bridge.dispatch_ui_action(UiAction::DeleteIdentity {
            id: work_id.clone(),
            confirm_unexported: false,
        });
        assert_eq!(bridge.ui_state().settings_draft.identities.len(), 1);
        bridge.ui_state_mut().settings_draft.restore_path =
            backup_path.to_string_lossy().into_owned();
        bridge.ui_state_mut().settings_draft.restore_passphrase = "test-passphrase-123".to_owned();
        bridge.dispatch_ui_action(UiAction::RestoreIdentityEncrypted);
        assert_eq!(
            bridge.ui_state().settings_draft.identities.len(),
            2,
            "RestoreIdentityEncrypted must re-import the deleted identity from .noxaid backup"
        );
        assert!(
            bridge
                .ui_state()
                .settings_draft
                .restore_passphrase
                .is_empty(),
            "restore_passphrase must be cleared/zeroized after RestoreIdentityEncrypted"
        );
        assert!(
            bridge
                .ui_state()
                .toasts
                .iter()
                .all(|t| !t.body.contains("PRIVATE KEY") && !t.body.contains("test-passphrase-123")),
            "private keys and passphrases must never appear in UI toasts"
        );

        // 6. Hotkey registration errors surface in draft and clear when registered (`REVIEW-584-585.md` #6).
        bridge.apply_hotkey_event(HotkeyEvent::Status(noxa_client::desktop::HotkeyStatus {
            action: "ptt".to_owned(),
            registered: false,
            error: "hotkey already in use by another app".to_owned(),
        }));
        assert_eq!(
            bridge
                .ui_state()
                .settings_draft
                .hotkey_errors
                .get("ptt")
                .map(String::as_str),
            Some("hotkey already in use by another app")
        );
        bridge.apply_hotkey_event(HotkeyEvent::Status(noxa_client::desktop::HotkeyStatus {
            action: "ptt".to_owned(),
            registered: true,
            error: String::new(),
        }));
        assert!(
            !bridge
                .ui_state()
                .settings_draft
                .hotkey_errors
                .contains_key("ptt")
        );

        // 7. Merge conflict sets save_status_is_error + save_conflict and ReloadSettingsBaseline lets Save succeed without losing edits.
        bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::AppearanceThemes));
        bridge.ui_state_mut().settings_draft.settings.window_opacity = 77;
        bridge.ui_state_mut().settings_draft.dirty = true;
        // Concurrent write to the same field outside Settings modal.
        let _ = bridge.app().update_settings(|s| {
            s.window_opacity = 88;
        });
        let conflicting = bridge.ui_state().settings_draft.settings.clone();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(conflicting)));
        assert!(bridge.ui_state().settings_draft.save_status_is_error);
        assert!(bridge.ui_state().settings_draft.save_conflict);
        assert_eq!(bridge.ui_state().settings_draft.settings.window_opacity, 77);
        bridge.dispatch_ui_action(UiAction::ReloadSettingsBaseline);
        assert!(!bridge.ui_state().settings_draft.save_conflict);
        assert_eq!(bridge.ui_state().settings_draft.settings.window_opacity, 77);
        let retry_payload = bridge.ui_state().settings_draft.settings.clone();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(retry_payload)));
        assert!(!bridge.ui_state().settings_draft.save_status_is_error);
        assert_eq!(bridge.app().get_settings().window_opacity, 77);
    }
}
