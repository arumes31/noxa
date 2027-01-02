//! Settings persistence, appearance toggles, and hotkeys.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use noxa_client::app::ControlBenchmarkReport;
use noxa_client::desktop::HotkeyEvent;
use noxa_client::identity::IdentityEntry;
use noxa_client::security::hotkeyspec::validate_hotkey_spec;
use noxa_client::settings::{
    Settings, merge_settings_edit, normalize_settings, valid_overlay_color, validate_settings,
};
use noxa_client::{BenchmarkResult, ERR_CONNECTION_BENCHMARK_E2EE_RUNTIME};
use noxa_ui::{
    DialogState, IdentityBackupFile, LocalIdentityItem, SettingsTab, SpeechLocale, ThemeId,
    ToastTone, UiAction,
};
use zeroize::Zeroizing;

use super::ClientUiBridge;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::shorten_uid;

/// Converts Unix epoch seconds into `(year, month, day, hour, minute, second)` in UTC.
fn utc_ymdhms(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = (rem / 3600) as u32;
    let minute = ((rem % 3600) / 60) as u32;
    let second = (rem % 60) as u32;
    // Howard Hinnant civil-from-days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d, hour, minute, second)
}

/// Sanitizes an identity UID into a short filename-safe prefix (`10` ASCII alphanumeric chars).
pub(super) fn short_backup_uid(uid: &str) -> String {
    let clean: String = uid
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(10)
        .collect();
    if clean.is_empty() {
        "id".to_owned()
    } else {
        clean
    }
}

/// Builds a non-colliding per-identity, timestamped backup path inside `dir`:
/// `identity-backup-<short_uid>-<YYYYMMDD-HHMMSSZ>.noxaid` (or `-2`, `-3`, ...).
pub(super) fn unique_identity_backup_path(dir: &Path, uid: &str) -> PathBuf {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (y, mo, d, h, mi, s) = utc_ymdhms(now_secs);
    let short = short_backup_uid(uid);
    let base = format!("identity-backup-{short}-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}Z");
    let first = dir.join(format!("{base}.noxaid"));
    if std::fs::symlink_metadata(&first).is_err() {
        return first;
    }
    for n in 2u32..10_000 {
        let candidate = dir.join(format!("{base}-{n}.noxaid"));
        if std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    first
}

/// Scans `dir` for `.noxaid` backup files (including legacy `identity-backup.noxaid`),
/// sorted newest-first by modification time.
pub(super) fn list_identity_backup_files(dir: &Path) -> Vec<IdentityBackupFile> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(u64, IdentityBackupFile)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !ext.eq_ignore_ascii_case("noxaid") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let (y, mo, d, h, mi, _) = utc_ymdhms(mtime_secs);
        let modified = if mtime_secs > 0 {
            format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02} UTC")
        } else {
            String::new()
        };
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        found.push((
            mtime_secs,
            IdentityBackupFile {
                path: path.to_string_lossy().into_owned(),
                filename,
                modified,
            },
        ));
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.filename.cmp(&b.1.filename)));
    found.into_iter().map(|(_, item)| item).collect()
}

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
use super::voice_session::Command as VoiceCommand;

/// Leaves out the shortcut whose function does not exist here.
pub(super) fn supported_hotkey_settings(settings: &Settings) -> Settings {
    let mut filtered = settings.clone();
    filtered.whisper_reply_hotkey.clear();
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
    if let Err(err) = validate_hotkey_spec(&normalized.hotkey_zen) {
        return Err(format!("zen hotkey: {err}"));
    }
    if !normalized.accent_color.is_empty() && !valid_overlay_color(&normalized.accent_color) {
        return Err("custom accent color must be #RRGGBB (e.g. #34d9ef)".to_owned());
    }
    Ok(())
}

pub(super) fn populate_settings_base(mut snapshot: Settings) -> Settings {
    snapshot.settings_base.clear();
    if let Ok(raw) = serde_json::to_string(&snapshot) {
        snapshot.settings_base = raw;
    }
    snapshot
}

/// Rebases only the fields changed between `old_base` and `draft` onto `fresh`
/// so concurrent edits to unrelated fields are preserved after a conflict reload.
pub(super) fn rebase_changed_settings_fields(
    old_base: &Settings,
    draft: &Settings,
    fresh: &Settings,
) -> Settings {
    let mut base_clean = old_base.clone();
    base_clean.settings_base.clear();
    let mut draft_clean = draft.clone();
    draft_clean.settings_base.clear();
    let mut fresh_clean = fresh.clone();
    fresh_clean.settings_base.clear();

    let (
        Ok(serde_json::Value::Object(base_map)),
        Ok(serde_json::Value::Object(draft_map)),
        Ok(serde_json::Value::Object(mut fresh_map)),
    ) = (
        serde_json::to_value(&base_clean),
        serde_json::to_value(&draft_clean),
        serde_json::to_value(&fresh_clean),
    )
    else {
        return draft.clone();
    };

    for (k, draft_val) in &draft_map {
        if k == "settings_base" {
            continue;
        }
        if base_map.get(k) != Some(draft_val) {
            fresh_map.insert(k.clone(), draft_val.clone());
        }
    }
    // Fields with `skip_serializing_if` vanish from `draft_map` when reset back to
    // their default value (e.g. `identity_key_protection` "off" -> "", `disable_quic`
    // true -> false, `hide_lobby_presence` true -> false, cleared `display_name`).
    // Remove keys present in `base_map` and absent from `draft_map` so deserializing
    // `fresh_map` restores those edited defaults without touching concurrent edits.
    for k in base_map.keys() {
        if k == "settings_base" {
            continue;
        }
        if !draft_map.contains_key(k) {
            fresh_map.remove(k);
        }
    }

    serde_json::from_value::<Settings>(serde_json::Value::Object(fresh_map))
        .unwrap_or_else(|_| draft.clone())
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

fn format_voice_benchmark(outcome: &Result<BenchmarkResult, String>) -> String {
    match outcome {
        Ok(r) if r.returned > 0 => {
            let lost = r.unreturned as f64 * 100.0 / r.sent.max(1) as f64;
            let time = r.round_trip.map_or_else(String::new, |t| {
                format!(" • RTT {:.0} ms, 95% below {:.0} ms", t.p50, t.p95)
            });
            format!(
                "Voice path: {}/{} test packets came back ({lost:.1}% loss){time}",
                r.returned, r.sent
            )
        }
        Ok(r) => format!("Voice path: none of {} test packets came back", r.sent),
        Err(err) if err == ERR_CONNECTION_BENCHMARK_E2EE_RUNTIME => {
            "Voice path: not tested, because this server only takes encrypted voice".to_owned()
        }
        Err(err) => format!("Voice path: {}", noxa_ui::redact_error_secrets(err)),
    }
}

impl ClientUiBridge {
    pub(super) fn apply_hotkey_event(&mut self, event: HotkeyEvent) {
        let suspended = self.ui_state.settings_draft.hotkeys_suspended;
        match event {
            HotkeyEvent::Triggered(action) => {
                // While recording a new shortcut, drop global hotkey triggers
                // except `ptt_up` (so any previously held PTT still releases).
                if suspended && action != "ptt_up" {
                    return;
                }
                match action.as_str() {
                    "ptt_down" => {
                        if self.ptt_awaiting_release.load(Ordering::Acquire) {
                            return;
                        }
                        self.show_push_to_talk(true);
                    }
                    "ptt_up" => {
                        // `ptt_awaiting_release` is cleared strictly in the synchronous
                        // `HotkeyManager` callback (inline with `hotkeys_reapplying`)
                        // and in `sync_hotkey_recording_suspension` so a queued synthetic
                        // `ptt_up` emitted during teardown can never clear the guard.
                        self.show_push_to_talk(false);
                    }
                    "mute_toggle" => self.dispatch_ui_action(UiAction::ToggleMicMute),
                    "deafen_toggle" => self.dispatch_ui_action(UiAction::ToggleDeafen),
                    "compact_toggle" => self.action_toggle_compact_mode(false),
                    // The usual keys are also "redo" in a text field.
                    "zen_toggle"
                        if (self.is_window_focused() || self.cues.zen_background)
                            && !self.is_typing_in_window() =>
                    {
                        self.ui_state.zen_mode = !self.ui_state.zen_mode;
                    }
                    _ => {}
                }
            }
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
                        "zen_toggle" => "Zen mode",
                        other => other,
                    };
                    let toast_body = format!("{label} hotkey could not be registered: {msg}");
                    self.push_toast("Hotkey registration failed", &toast_body, ToastTone::Warn);
                }
            }
            HotkeyEvent::Binding(binding) => {
                if binding.action == "zen_toggle" {
                    self.cues.zen_background = !binding.spec.is_empty()
                        && !binding.spec.eq_ignore_ascii_case("Ctrl+Shift+Z");
                }
                if !suspended && binding.spec.trim().is_empty() {
                    self.ui_state
                        .settings_draft
                        .hotkey_errors
                        .remove(&binding.action);
                }
            }
        }
    }

    /// Refreshes the 3-way merge baseline (`committed_snapshot` + `settings_base`)
    /// from the live persisted settings while rebasing ONLY the fields changed by
    /// the user relative to the original baseline, so unrelated concurrent edits
    /// (e.g. volume or blocked users) are never silently reverted (`REVIEW-584-585.md` #10).
    pub(super) fn action_reload_settings_baseline(&mut self) {
        let fresh = populate_settings_base(self.app.get_settings());
        let old_base = self
            .ui_state
            .settings_draft
            .committed_snapshot
            .clone()
            .unwrap_or_else(|| fresh.clone());
        let rebased = rebase_changed_settings_fields(
            &old_base,
            &self.ui_state.settings_draft.settings,
            &fresh,
        );
        self.ui_state.settings_draft.settings = rebased;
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
            self.ui_state.settings_draft.overlay_placement_notice = None;
        } else {
            self.ui_state.settings_draft.begin_edit();
        }
        if self.ui_state.settings_draft.hotkeys_suspended
            && (tab != SettingsTab::HotkeysPtt
                || (self.ui_state.settings_draft.recording_hotkey_id.is_none()
                    && !self.ui_state.settings_draft.awaiting_hotkey_release))
        {
            self.action_set_hotkey_recording(false);
        }
        self.refresh_settings_platform_state();
        self.ui_state.settings_draft.active_tab = tab;
        self.ui_state.dialog = DialogState::Settings;
        if tab == SettingsTab::AccountIdentity {
            self.refresh_local_identities();
        }
        self.voice.send(VoiceCommand::RefreshDevices);
        self.refresh_cameras();
        if tab == SettingsTab::DevicesE2eeTrust
            && self.app.connected()
            && let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
        {
            self.load_linked_devices(tab_id);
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

    /// Refreshes host-derived Settings fields (Start with Windows state and
    /// discovered overlay monitors) whenever the Settings dialog is opened via
    /// any entry point (`OpenSettings`, `OpenVoiceDiagnostics`, etc.).
    pub(super) fn refresh_settings_platform_state(&mut self) {
        self.ui_state.settings_draft.start_with_windows =
            self.desktop_integration.start_with_windows_enabled();
        self.ui_state.settings_draft.start_with_windows_supported = cfg!(target_os = "windows");
        self.ui_state.settings_draft.start_with_windows_error = None;
        self.ui_state.settings_draft.overlay_available = self.gaming_overlay.available();
        self.ui_state.settings_draft.overlay_monitors = self
            .gaming_overlay
            .monitors()
            .into_iter()
            .map(|m| {
                let label = if m.primary {
                    format!("{} ({}×{}, Primary)", m.name, m.width, m.height)
                } else {
                    format!("{} ({}×{})", m.name, m.width, m.height)
                };
                (m.id, label)
            })
            .collect();
    }

    pub(super) fn action_set_start_with_windows(&mut self, enabled: bool) {
        match self.desktop_integration.set_start_with_windows(enabled) {
            Ok(()) => {
                self.ui_state.settings_draft.start_with_windows =
                    self.desktop_integration.start_with_windows_enabled();
                self.ui_state.settings_draft.start_with_windows_error = None;
                self.push_toast(
                    "Startup",
                    if enabled {
                        "noXa will start automatically with Windows."
                    } else {
                        "Removed noXa from Windows startup."
                    },
                    ToastTone::Success,
                );
            }
            Err(err) => {
                let safe = noxa_ui::redact_error_secrets(&err);
                self.ui_state.settings_draft.start_with_windows =
                    self.desktop_integration.start_with_windows_enabled();
                self.ui_state.settings_draft.start_with_windows_error = Some(safe.clone());
                self.push_toast("Startup", &safe, ToastTone::Warn);
            }
        }
    }

    fn should_guard_ptt_release(&self, effective: &Settings, ui_awaiting_release: bool) -> bool {
        match self.hotkeys.action_chord_pressed(effective, "ptt") {
            Some(pressed) => pressed,
            // Non-passive backend or unmapped physical scan key: fall back to
            // whether the UI just captured a key that has not been released yet
            // or a pending recorded draft chord was still held.
            None => {
                ui_awaiting_release
                    || self.recorded_ptt_guard_spec.is_some()
                    || self.ptt_awaiting_release.load(Ordering::Acquire)
            }
        }
    }

    /// Re-registers global hotkeys after recording ends while keeping
    /// `ptt_awaiting_release` armed whenever the bound PTT chord is still held,
    /// so `PassiveChordState::start("ptt", ...)` cannot open the microphone
    /// until the user actually releases the chord.
    pub(super) fn restore_hotkeys_after_recording(&mut self, settings: &Settings) {
        let effective = supported_hotkey_settings(settings);
        let ui_awaiting = self.ui_state.settings_draft.awaiting_hotkey_release;
        // Acquire `hotkey_apply_lock` BEFORE evaluating the active profile's
        // PTT chord so a concurrent `BridgeDesktopHooks::apply_hotkey_profile`
        // cannot switch profiles between computing `guard_ptt` and registering.
        let apply_lock = Arc::clone(&self.hotkey_apply_lock);
        let _apply_guard = apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        let active_profile = self.hotkeys.active_profile();
        let active_ptt_spec =
            noxa_client::desktop::hotkey_profile_specs(&effective, &active_profile)
                .get("ptt")
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
        // If the user recorded a new draft PTT binding (e.g. `Space` over committed
        // `F8`), keeps it held, and leaves the Hotkeys tab before saving, remember
        // that draft spec so a subsequent Save/Apply still guards the held chord.
        let draft_ptt = self
            .ui_state
            .settings_draft
            .settings
            .hotkey_ptt
            .trim()
            .to_owned();
        let mut held_draft_ptt: Option<String> = None;
        if !draft_ptt.is_empty() && draft_ptt != active_ptt_spec.trim() {
            let draft_held = match self.hotkeys.spec_chord_pressed(&draft_ptt) {
                Some(pressed) => pressed,
                None => ui_awaiting,
            };
            if draft_held {
                self.recorded_ptt_guard_spec = Some(draft_ptt.clone());
                held_draft_ptt = Some(draft_ptt);
            }
        }
        let guard_ptt = self.should_guard_ptt_release(&effective, ui_awaiting);
        {
            let mut suppressed = self
                .suppressed_ptt_specs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            suppressed.retain(|spec| self.hotkeys.spec_chord_pressed(spec) != Some(false));
            if guard_ptt
                && !active_ptt_spec.trim().is_empty()
                && !suppressed.iter().any(|s| s == &active_ptt_spec)
            {
                suppressed.push(active_ptt_spec.clone());
            }
            if let Some(held_draft) = held_draft_ptt
                && !suppressed.iter().any(|s| s == &held_draft)
            {
                // Keep the newly recorded default PTT chord tracked independently
                // even when the active profile overrides PTT with another held key
                // (e.g. both F8 and Space held simultaneously).
                suppressed.push(held_draft);
            }
        }
        self.hotkeys_reapplying.store(true, Ordering::Release);
        self.ptt_awaiting_release
            .store(guard_ptt, Ordering::Release);
        self.hotkeys.apply_settings_hotkeys(&effective);
        self.hotkeys_reapplying.store(false, Ordering::Release);
        self.ui_state.settings_draft.hotkeys_suspended = false;
        self.hotkey_capture = None;
        self.ui_state.settings_draft.native_hotkey_capture = None;
        self.ui_state.settings_draft.awaiting_hotkey_release = false;
        self.hotkeys_suspended.store(false, Ordering::Release);
        if guard_ptt && self.hotkeys.action_chord_pressed(&effective, "ptt") == Some(false) {
            self.ptt_awaiting_release.store(false, Ordering::Release);
            let mut suppressed = self
                .suppressed_ptt_specs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            suppressed.retain(|s| s != &active_ptt_spec);
        }
    }

    pub(super) fn action_set_hotkey_recording(&mut self, active: bool) {
        if active {
            if !self.ui_state.settings_draft.hotkeys_suspended {
                let apply_lock = Arc::clone(&self.hotkey_apply_lock);
                let _apply_guard = apply_lock.lock().unwrap_or_else(|e| e.into_inner());
                // Arm the shared atomic guard BEFORE clearing registrations so
                // an in-flight background `ptt_down` callback cannot open the
                // microphone, and release any currently held PTT immediately.
                self.hotkeys_suspended.store(true, Ordering::Release);
                self.ui_state.settings_draft.hotkeys_suspended = true;
                self.voice.send(VoiceCommand::PushToTalk(false));
                self.show_push_to_talk(false);
                self.hotkeys_reapplying.store(true, Ordering::Release);
                for &action in noxa_client::desktop::HOTKEY_ACTIONS {
                    self.hotkeys.apply_hotkey(action, "");
                }
                self.hotkeys_reapplying.store(false, Ordering::Release);
                self.hotkey_capture = self.hotkeys.start_capture();
                self.ui_state.settings_draft.native_hotkey_capture =
                    self.hotkey_capture.as_ref().map(|_| Default::default());
            }
        } else if self.ui_state.settings_draft.hotkeys_suspended {
            let current = self.app.get_settings();
            self.restore_hotkeys_after_recording(&current);
        }
    }

    /// Hands a shortcut that was just pressed to the settings page. Runs only
    /// while the shortcuts in use are suspended.
    fn poll_hotkey_capture(&mut self) {
        let draft = &mut self.ui_state.settings_draft;
        let (Some(capture), Some(native)) =
            (&self.hotkey_capture, &mut draft.native_hotkey_capture)
        else {
            return;
        };
        let (pressed, held) = self.hotkeys.poll_capture(capture);
        native.held = held;
        native.pressed = if draft.recording_hotkey_id.is_some() {
            native.pressed.take().or(pressed)
        } else {
            None
        };
    }

    pub(super) fn action_pick_download_folder(&mut self) {
        let Some(dialogs) = self.file_dialogs() else {
            return;
        };
        let request = self.next_tool_id();
        self.ui_state.settings_draft.folder_request = Some(request);
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        self.spawn_task(async move {
            let picked = tokio::task::spawn_blocking(move || {
                let folder = dialogs.pick_folder("Choose download folder")?;
                folder
                    .map(|path| app.file_grants().grant_native_path("folder", &path))
                    .transpose()
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let outcome = BridgeAsyncOutcome::DownloadFolderPicked { request, picked };
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint);
        });
    }

    pub(super) fn outcome_download_folder_picked(
        &mut self,
        request: u64,
        picked: Result<Option<PathBuf>, String>,
    ) {
        let draft = &mut self.ui_state.settings_draft;
        // The settings were closed or saved in the meantime.
        if draft.folder_request != Some(request) {
            return;
        }
        draft.folder_request = None;
        match picked {
            Ok(Some(folder)) => {
                draft.settings.download_folder = folder.to_string_lossy().into_owned();
                draft.dirty = true;
            }
            Ok(None) => {}
            Err(error) => self.push_toast("Download folder", &error, ToastTone::Error),
        }
    }

    /// Restores suspended global hotkeys whenever Settings/Hotkeys is no longer
    /// actively visible (e.g. replaced by Updater/Confirm/None or minimized/hidden
    /// to tray) so global PTT/mute/deafen can never stay permanently dead, while
    /// keeping `ptt_awaiting_release` armed until any still-held PTT chord releases.
    pub(super) fn sync_hotkey_recording_suspension(&mut self) {
        let still_recording_visible = self.ui_state.dialog == DialogState::Settings
            && self.ui_state.settings_draft.active_tab == SettingsTab::HotkeysPtt
            && !self.host.is_hidden()
            && !self.host.is_minimized();
        let wants_suspension = still_recording_visible
            && (self.ui_state.settings_draft.recording_hotkey_id.is_some()
                || self.ui_state.settings_draft.awaiting_hotkey_release);
        if self.ui_state.settings_draft.hotkeys_suspended && !wants_suspension {
            // Restore BEFORE clearing `awaiting_hotkey_release` so the scan-key
            // / non-passive fallback still observes that a chord was held.
            let current = self.app.get_settings();
            self.restore_hotkeys_after_recording(&current);
        }
        if !still_recording_visible {
            self.ui_state.settings_draft.recording_hotkey_id = None;
            self.ui_state.settings_draft.awaiting_hotkey_release = false;
        }
        self.poll_hotkey_capture();
        // Clear pending draft PTT chord tracking only once the draft is no
        // longer dirty (cancelled/saved) or the chord is physically released —
        // NOT when another dialog (Updater/Confirm) temporarily replaces Settings.
        if let Some(ref spec) = self.recorded_ptt_guard_spec
            && (!self.ui_state.settings_draft.dirty
                || self.hotkeys.spec_chord_pressed(spec) == Some(false))
        {
            self.recorded_ptt_guard_spec = None;
        }
        // Clear tracked suppressed PTT chords once the OS confirms release.
        // Skip all work on the common idle path when no chords are suppressed,
        // and only resolve `active_ptt_spec` when non-passive fallback pruning
        // actually needs it.
        let has_suppressed = !self
            .suppressed_ptt_specs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty();
        if has_suppressed {
            let awaiting = self.ptt_awaiting_release.load(Ordering::Acquire);
            let suspended = self.ui_state.settings_draft.hotkeys_suspended;
            let active_ptt_spec = if !awaiting && !suspended {
                let effective = supported_hotkey_settings(&self.app.get_settings());
                let active_profile = self.hotkeys.active_profile();
                noxa_client::desktop::hotkey_profile_specs(&effective, &active_profile)
                    .get("ptt")
                    .map(|s| s.trim().to_owned())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let mut suppressed = self
                .suppressed_ptt_specs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            suppressed.retain(|spec| match self.hotkeys.spec_chord_pressed(spec) {
                Some(false) => false,
                Some(true) => true,
                None => awaiting || suspended || spec != &active_ptt_spec,
            });
        }
        // Disarm the post-recording PTT release guard once the OS backend
        // confirms the bound PTT chord is no longer pressed (covers the case
        // where the key was released before the passive monitor's first poll).
        if self.ptt_awaiting_release.load(Ordering::Acquire)
            && !self.ui_state.settings_draft.hotkeys_suspended
        {
            let effective = supported_hotkey_settings(&self.app.get_settings());
            if self.hotkeys.action_chord_pressed(&effective, "ptt") == Some(false) {
                self.ptt_awaiting_release.store(false, Ordering::Release);
            }
        }
    }

    pub(super) fn action_preview_gaming_overlay(&mut self, mut settings: Settings) {
        if !self.gaming_overlay.available() {
            self.push_toast(
                "Gaming overlay",
                "Native gaming overlay preview is only available on Windows.",
                ToastTone::Info,
            );
            return;
        }
        settings.gaming_overlay_self_color = settings.gaming_overlay_self_color.trim().to_owned();
        if let Err(err) = self.gaming_overlay.preview(settings) {
            let safe = noxa_ui::redact_error_secrets(&err);
            self.push_toast("Gaming overlay", &safe, ToastTone::Warn);
        } else {
            self.push_toast(
                "Gaming overlay",
                "Showing sample gaming overlay preview.",
                ToastTone::Info,
            );
        }
    }

    pub(super) fn refresh_local_identities(&mut self) {
        let entries = self.app.list_identities();
        self.ui_state.settings_draft.identities =
            entries.into_iter().map(identity_entry_to_ui).collect();
        self.ui_state.settings_draft.backup_files = self
            .app
            .config_dir()
            .map(|dir| list_identity_backup_files(&dir))
            .unwrap_or_default();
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

    pub(super) fn action_open_identity_backup_folder(&mut self) {
        let target_dir = self
            .ui_state
            .settings_draft
            .last_exported_backup_path
            .as_deref()
            .and_then(|p| Path::new(p).parent().map(Path::to_path_buf))
            .filter(|p| p.is_dir())
            .or_else(|| self.app.config_dir().ok());
        let Some(dir) = target_dir else {
            self.push_toast(
                "Backup folder unavailable",
                "Could not locate the local backup folder.",
                ToastTone::Warn,
            );
            return;
        };
        if let Err(err) = self.host.open_local_folder(&dir) {
            self.push_toast(
                "Open folder failed",
                &format!("Could not open {}: {err}", dir.display()),
                ToastTone::Warn,
            );
        }
    }

    pub(super) fn action_create_identity(&mut self, name: String) {
        self.ui_state.settings_draft.save_conflict = false;
        match self.app.create_identity(&name) {
            Ok(id) => {
                self.refresh_local_identities();
                let msg = format!("Created local identity '{name}' ({id}).");
                self.ui_state.settings_draft.save_status_is_error = false;
                self.ui_state.settings_draft.save_status = Some(msg.clone());
                self.push_toast("Identity created", &msg, ToastTone::Success);
            }
            Err(err) => {
                let safe = noxa_ui::redact_error_secrets(&err);
                self.ui_state.settings_draft.save_status_is_error = true;
                self.ui_state.settings_draft.save_status = Some(safe.clone());
                self.push_toast("Create identity failed", &safe, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_switch_identity(&mut self, id: String) {
        self.ui_state.settings_draft.save_conflict = false;
        match self.app.switch_identity(&id) {
            Ok(()) => {
                self.refresh_local_identities();
                let msg = "Switched active identity (applies on your next connection).".to_owned();
                self.ui_state.settings_draft.save_status_is_error = false;
                self.ui_state.settings_draft.save_status = Some(msg.clone());
                self.push_toast("Identity switched", &msg, ToastTone::Success);
            }
            Err(err) => {
                let safe = noxa_ui::redact_error_secrets(&err);
                self.ui_state.settings_draft.save_status_is_error = true;
                self.ui_state.settings_draft.save_status = Some(safe.clone());
                self.push_toast("Switch identity failed", &safe, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_rename_identity(&mut self, id: String, name: String) {
        self.ui_state.settings_draft.save_conflict = false;
        match self.app.rename_identity(&id, &name) {
            Ok(()) => {
                self.refresh_local_identities();
                let msg = format!("Renamed identity to '{name}'.");
                self.ui_state.settings_draft.save_status_is_error = false;
                self.ui_state.settings_draft.save_status = Some(msg.clone());
                self.push_toast("Identity renamed", &msg, ToastTone::Success);
            }
            Err(err) => {
                let safe = noxa_ui::redact_error_secrets(&err);
                self.ui_state.settings_draft.save_status_is_error = true;
                self.ui_state.settings_draft.save_status = Some(safe.clone());
                self.push_toast("Rename identity failed", &safe, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_delete_identity(&mut self, id: String, confirm_unexported: bool) {
        self.ui_state.settings_draft.save_conflict = false;
        match self.app.delete_identity(&id, confirm_unexported) {
            Ok(()) => {
                self.refresh_local_identities();
                let msg = "Local identity deleted.".to_owned();
                self.ui_state.settings_draft.save_status_is_error = false;
                self.ui_state.settings_draft.save_status = Some(msg.clone());
                self.push_toast("Identity deleted", &msg, ToastTone::Success);
            }
            Err(err) => {
                let safe = noxa_ui::redact_error_secrets(&err);
                self.refresh_local_identities();
                self.ui_state.settings_draft.save_status_is_error = true;
                self.ui_state.settings_draft.save_status = Some(safe.clone());
                self.push_toast("Delete identity failed", &safe, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_restore_identity_encrypted(&mut self) {
        self.ui_state.settings_draft.save_conflict = false;
        let passphrase = Zeroizing::new(std::mem::take(
            &mut self.ui_state.settings_draft.restore_passphrase,
        ));
        let path_str = self.ui_state.settings_draft.restore_path.trim().to_owned();
        if path_str.is_empty() {
            self.ui_state.settings_draft.save_status_is_error = true;
            self.ui_state.settings_draft.save_status =
                Some("Select or enter the path to a .noxaid encrypted identity backup.".to_owned());
            self.push_toast(
                "Restore path required",
                "Enter the path to a .noxaid encrypted identity backup.",
                ToastTone::Error,
            );
            return;
        }
        if passphrase.trim().is_empty() {
            self.ui_state.settings_draft.save_status_is_error = true;
            self.ui_state.settings_draft.save_status = Some(
                "Enter the backup passphrase before restoring an encrypted identity.".to_owned(),
            );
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
                self.ui_state.settings_draft.save_status_is_error = false;
                self.ui_state.settings_draft.save_status = Some(msg.clone());
                self.push_toast("Identity restored", &msg, ToastTone::Success);
            }
            Err(err) => {
                let safe = noxa_ui::redact_error_secrets(&err);
                self.ui_state.settings_draft.save_status_is_error = true;
                self.ui_state.settings_draft.save_status = Some(safe.clone());
                self.push_toast("Identity restore failed", &safe, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_snooze_notifications(&mut self, minutes: i32) {
        if !matches!(minutes, 0 | 30 | 60) {
            self.push_answer_toast(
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
                self.push_answer_toast("Notifications", &msg, ToastTone::Info);
            }
            Err(err) => {
                self.push_answer_toast(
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
        let active_tab_id = self
            .ui_state
            .active_server()
            .filter(|s| s.connected)
            .map(|s| s.tab_id.clone());
        let Some(tab_id) = active_tab_id else {
            let summary =
                "Not connected — connect to a server first to run a benchmark.".to_owned();
            self.ui_state.settings_draft.benchmark_running = false;
            self.ui_state.settings_draft.benchmark_summary = Some(summary.clone());
            self.push_toast("Connection benchmark", &summary, ToastTone::Info);
            return;
        };
        self.ui_state.settings_draft.benchmark_running = true;
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint_ctx = Arc::clone(&self.repaint_ctx);
        let tid = tab_id.clone();
        if !self.spawn_task(async move {
            let summary = match app.run_connection_benchmark(&tid, 5).await {
                Ok((report, voice)) => format!(
                    "{}\n{}",
                    format_control_benchmark_report(&report),
                    format_voice_benchmark(&voice)
                ),
                Err(err) => format!("Benchmark failed: {}", noxa_ui::redact_error_secrets(&err)),
            };
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::BenchmarkCompleted { summary },
                ))
                .await;
            wake_repaint(&repaint_ctx);
        }) {
            let sec = self.app.connection_security_for_tab(&tab_id);
            let summary = format!("Transport security: {sec}");
            self.ui_state.settings_draft.benchmark_running = false;
            self.ui_state.settings_draft.benchmark_summary = Some(summary.clone());
            self.push_toast("Connection benchmark", &summary, ToastTone::Info);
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

        let current_settings = self.app.get_settings();
        let prev_protection_off = current_settings
            .identity_key_protection
            .eq_ignore_ascii_case("off");

        let resolve_candidate = |live: &Settings| -> Result<Settings, String> {
            let mut candidate = if preserve_external_fields && !next.settings_base.is_empty() {
                merge_settings_edit(live, next.clone())?
            } else {
                let mut direct = next.clone();
                if preserve_external_fields
                    && (direct.recents == draft_recents
                        || (direct.recents.is_empty() && !live.recents.is_empty()))
                {
                    direct.recents = live.recents.clone();
                }
                direct
            };
            candidate.download_folder = candidate.download_folder.trim().to_owned();
            // Validate `download_folder` AFTER 3-way merge against current live
            // settings so unrelated edits from a stale draft never fail when
            // `download_folder` changed on disk since the dialog opened.
            self.app
                .file_grants()
                .validate_download_folder(&live.download_folder, &candidate.download_folder)
                .map_err(|err| format!("download folder: {err}"))?;
            Ok(candidate)
        };

        // Preflight the 3-way merge + post-merge folder validation before entering
        // `update_settings` so conflicts or ungranted paths avoid a disk write.
        let mut merge_err: Option<String> = resolve_candidate(&current_settings).err();
        let save_result = if merge_err.is_none() {
            Some(self.app.update_settings(|s| {
                let candidate = match resolve_candidate(s) {
                    Ok(merged) => merged,
                    Err(err) => {
                        merge_err = Some(err);
                        return;
                    }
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
                let pending_recorded_held = self
                    .recorded_ptt_guard_spec
                    .as_deref()
                    .is_some_and(|spec| self.hotkeys.spec_chord_pressed(spec) != Some(false));
                let was_recording = self.ui_state.settings_draft.hotkeys_suspended
                    || self.ui_state.settings_draft.recording_hotkey_id.is_some()
                    || self.ui_state.settings_draft.awaiting_hotkey_release
                    || self.ptt_awaiting_release.load(Ordering::Acquire)
                    || pending_recorded_held;
                if was_recording {
                    self.restore_hotkeys_after_recording(&saved);
                    self.recorded_ptt_guard_spec = None;
                } else {
                    let _apply_guard = self
                        .hotkey_apply_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    self.hotkeys
                        .apply_settings_hotkeys(&supported_hotkey_settings(&saved));
                }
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
                self.voice
                    .send(VoiceCommand::Settings(Box::new(saved.clone())));
                self.video_settings_saved(&saved);
                self.sync_voice_controllers();
                let new_protection_off = saved.identity_key_protection.eq_ignore_ascii_case("off");
                let protection_res = if new_protection_off != prev_protection_off
                    || self.identity_protection_apply_pending
                    || self
                        .app
                        .identity_protection_needs_apply(&saved.identity_key_protection)
                {
                    let res = self
                        .app
                        .apply_identity_protection_mode(&saved.identity_key_protection);
                    self.identity_protection_apply_pending = res.is_err();
                    self.refresh_local_identities();
                    res
                } else {
                    Ok(())
                };
                self.ui_state.settings_draft.save_conflict = false;
                if let Err(err) = protection_res {
                    let msg = format!("Settings saved, but key protection update failed: {err}");
                    self.ui_state.settings_draft.save_status_is_error = true;
                    self.ui_state.settings_draft.save_status = Some(msg.clone());
                    self.push_toast("Key protection", &msg, ToastTone::Warn);
                } else {
                    self.ui_state.settings_draft.save_status_is_error = false;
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
    fn supported_hotkey_settings_leaves_out_what_does_nothing() {
        let s = Settings {
            hotkey_ptt: "Space".to_owned(),
            hotkey_compact: "Ctrl+Shift+C".to_owned(),
            hotkey_zen: "Ctrl+Shift+Z".to_owned(),
            whisper_reply_hotkey: "Ctrl+R".to_owned(),
            ..Default::default()
        };

        let filtered = supported_hotkey_settings(&s);
        assert_eq!(filtered.hotkey_ptt, "Space");
        assert_eq!(filtered.hotkey_compact, "Ctrl+Shift+C");
        assert_eq!(filtered.hotkey_zen, "Ctrl+Shift+Z");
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
    fn the_voice_test_says_what_it_measured_or_why_it_could_not() {
        let timing = |p50, p95| noxa_client::BenchmarkTiming { p50, p95, max: p95 };
        let mut result = BenchmarkResult {
            sent: 1000,
            returned: 990,
            unreturned: 10,
            round_trip: Some(timing(21.4, 38.0)),
            ..BenchmarkResult::default()
        };
        assert_eq!(
            format_voice_benchmark(&Ok(result.clone())),
            "Voice path: 990/1000 test packets came back (1.0% loss) • RTT 21 ms, 95% below 38 ms"
        );
        result.returned = 0;
        assert!(format_voice_benchmark(&Ok(result)).contains("none of 1000"));
        let refused = Err(ERR_CONNECTION_BENCHMARK_E2EE_RUNTIME.to_owned());
        assert!(format_voice_benchmark(&refused).contains("only takes encrypted voice"));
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
        // Clearing (unbinding) a failing hotkey via HotkeyEvent::Binding clears stale error.
        bridge.apply_hotkey_event(HotkeyEvent::Binding(noxa_client::desktop::HotkeyBinding {
            action: "ptt".to_owned(),
            spec: String::new(),
        }));
        assert!(
            !bridge
                .ui_state()
                .settings_draft
                .hotkey_errors
                .contains_key("ptt"),
            "unbinding a failing hotkey must clear its stale registration error"
        );

        // 7. Merge conflict sets save_status_is_error + save_conflict and ReloadSettingsBaseline
        //    rebases ONLY user-changed fields so unrelated concurrent edits (sound_volume) survive.
        bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::AppearanceThemes));
        bridge.ui_state_mut().settings_draft.settings.window_opacity = 77;
        bridge.ui_state_mut().settings_draft.dirty = true;
        // Concurrent write to both the same field (window_opacity) and several unrelated fields
        // (sound_volume, ui_font, blocked_users).
        let _ = bridge.app().update_settings(|s| {
            s.window_opacity = 88;
            s.sound_volume = 142;
            s.ui_font = "sora".to_owned();
            s.blocked_users.push("u-concurrent-block".to_owned());
        });
        let conflicting = bridge.ui_state().settings_draft.settings.clone();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(conflicting)));
        assert!(bridge.ui_state().settings_draft.save_status_is_error);
        assert!(bridge.ui_state().settings_draft.save_conflict);
        assert_eq!(bridge.ui_state().settings_draft.settings.window_opacity, 77);
        bridge.dispatch_ui_action(UiAction::ReloadSettingsBaseline);
        assert!(!bridge.ui_state().settings_draft.save_conflict);
        assert_eq!(bridge.ui_state().settings_draft.settings.window_opacity, 77);
        assert_eq!(
            bridge.ui_state().settings_draft.settings.sound_volume,
            142,
            "ReloadSettingsBaseline must preserve unrelated concurrent sound_volume edit"
        );
        assert_eq!(
            bridge.ui_state().settings_draft.settings.ui_font,
            "sora",
            "ReloadSettingsBaseline must preserve unrelated concurrent ui_font edit"
        );
        assert_eq!(
            bridge.ui_state().settings_draft.settings.blocked_users,
            vec!["u-concurrent-block".to_owned()],
            "ReloadSettingsBaseline must preserve unrelated concurrent blocked_users edit"
        );
        let retry_payload = bridge.ui_state().settings_draft.settings.clone();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(retry_payload)));
        assert!(!bridge.ui_state().settings_draft.save_status_is_error);
        assert_eq!(bridge.app().get_settings().window_opacity, 77);
        assert_eq!(bridge.app().get_settings().sound_volume, 142);
        assert_eq!(bridge.app().get_settings().ui_font, "sora");
        assert_eq!(
            bridge.app().get_settings().blocked_users,
            vec!["u-concurrent-block".to_owned()]
        );

        // 8. Export A, switch to B, export B: unique per-identity backup files never overwrite each
        //    other, custom existing path is refused, and each file restores its own exact key UID.
        let ids_now = bridge.ui_state().settings_draft.identities.clone();
        assert_eq!(ids_now.len(), 2);
        let id_a = ids_now[0].id.clone();
        let uid_a = ids_now[0].unique_id.clone();
        let id_b = ids_now[1].id.clone();
        let uid_b = ids_now[1].unique_id.clone();
        assert_ne!(uid_a, uid_b);

        bridge.dispatch_ui_action(UiAction::SwitchIdentity(id_a.clone()));
        bridge.ui_state_mut().settings_draft.export_path.clear();
        bridge.ui_state_mut().settings_draft.export_passphrase = "pass-for-A".to_owned();
        bridge.dispatch_ui_action(UiAction::ExportIdentity);
        let file_a = bridge
            .ui_state()
            .settings_draft
            .last_exported_backup_path
            .clone()
            .expect("export A must record full backup path");
        assert!(Path::new(&file_a).is_file(), "backup A must exist on disk");

        bridge.dispatch_ui_action(UiAction::SwitchIdentity(id_b.clone()));
        bridge.ui_state_mut().settings_draft.export_path.clear();
        bridge.ui_state_mut().settings_draft.export_passphrase = "pass-for-B".to_owned();
        bridge.dispatch_ui_action(UiAction::ExportIdentity);
        let file_b = bridge
            .ui_state()
            .settings_draft
            .last_exported_backup_path
            .clone()
            .expect("export B must record full backup path");
        assert!(Path::new(&file_b).is_file(), "backup B must exist on disk");
        assert_ne!(
            file_a, file_b,
            "exporting identity B must never overwrite identity A's backup file"
        );
        assert!(
            Path::new(&file_a).is_file() && Path::new(&file_b).is_file(),
            "both backup files A and B must coexist on disk"
        );
        assert!(
            bridge
                .ui_state()
                .settings_draft
                .backup_files
                .iter()
                .any(|b| b.path == file_a)
                && bridge
                    .ui_state()
                    .settings_draft
                    .backup_files
                    .iter()
                    .any(|b| b.path == file_b),
            "discovered backup_files must list both A and B backups"
        );

        // Refusing custom export path that already exists.
        bridge.ui_state_mut().settings_draft.export_path = file_a.clone();
        bridge.ui_state_mut().settings_draft.export_passphrase = "pass-overwrite".to_owned();
        bridge.dispatch_ui_action(UiAction::ExportIdentity);
        assert!(
            bridge.ui_state().settings_draft.save_status_is_error,
            "exporting onto an existing path must fail rather than overwrite"
        );
        bridge.ui_state_mut().settings_draft.export_path.clear();

        // Delete A (keep B), restore A from file_a -> recovers uid_a; delete B, restore B from file_b -> recovers uid_b.
        bridge.dispatch_ui_action(UiAction::DeleteIdentity {
            id: id_a,
            confirm_unexported: false,
        });
        bridge.ui_state_mut().settings_draft.restore_path = file_a;
        bridge.ui_state_mut().settings_draft.restore_passphrase = "pass-for-A".to_owned();
        bridge.dispatch_ui_action(UiAction::RestoreIdentityEncrypted);
        assert_eq!(
            bridge.app().identity_uid(),
            uid_a,
            "restoring backup A must recover identity A's exact UID"
        );

        bridge.dispatch_ui_action(UiAction::DeleteIdentity {
            id: id_b,
            confirm_unexported: false,
        });
        bridge.ui_state_mut().settings_draft.restore_path = file_b;
        bridge.ui_state_mut().settings_draft.restore_passphrase = "pass-for-B".to_owned();
        bridge.dispatch_ui_action(UiAction::RestoreIdentityEncrypted);
        assert_eq!(
            bridge.app().identity_uid(),
            uid_b,
            "restoring backup B must recover identity B's exact UID"
        );
    }

    #[test]
    fn rebase_changed_settings_fields_preserves_edits_reset_to_default() {
        let base = Settings {
            identity_key_protection: "off".to_owned(),
            disable_quic: true,
            hide_lobby_presence: true,
            display_name: "Alice".to_owned(),
            sound_volume: 100,
            ..Default::default()
        };

        let mut draft = base.clone();
        draft.identity_key_protection.clear(); // Off -> Auto (omitted by skip_serializing_if)
        draft.disable_quic = false;
        draft.hide_lobby_presence = false;
        draft.display_name.clear();

        let mut fresh = base.clone();
        fresh.sound_volume = 135;
        fresh.blocked_users.push("u-concurrent".to_owned());
        fresh.active_identity = "work".to_owned();

        let rebased = rebase_changed_settings_fields(&base, &draft, &fresh);
        assert!(
            rebased.identity_key_protection.is_empty(),
            "identity_key_protection reset to default (Auto) must survive reload"
        );
        assert!(
            !rebased.disable_quic,
            "disable_quic reset to false must survive reload"
        );
        assert!(
            !rebased.hide_lobby_presence,
            "hide_lobby_presence reset to false must survive reload"
        );
        assert!(
            rebased.display_name.is_empty(),
            "cleared display_name must survive reload"
        );
        assert_eq!(
            rebased.sound_volume, 135,
            "unrelated concurrent sound_volume edit must survive reload"
        );
        assert_eq!(
            rebased.blocked_users,
            vec!["u-concurrent".to_owned()],
            "unrelated concurrent blocked_users edit must survive reload"
        );
        assert_eq!(
            rebased.active_identity, "work",
            "concurrently set skip_serializing_if field untouched by draft must survive reload"
        );
    }

    #[test]
    fn failed_identity_protection_apply_retries_on_next_save() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use noxa_client::app::AppConfig;
        use noxa_client::identity::IdentityManager;
        use noxa_client::keyprotect::{KeyProtectError, KeyProtector};
        use zeroize::Zeroizing;

        use crate::bridge::{BridgeConfig, ClientUiBridge};
        use crate::host::HeadlessWindowHost;

        struct FlakyProtector {
            fail_protect: Arc<AtomicBool>,
        }
        impl KeyProtector for FlakyProtector {
            fn available(&self) -> bool {
                true
            }
            fn protection_name(&self) -> &str {
                "MockDPAPI"
            }
            fn protect(&self, plain: &[u8]) -> Result<Vec<u8>, KeyProtectError> {
                if self.fail_protect.load(Ordering::SeqCst) {
                    return Err(KeyProtectError("transient DPAPI error".to_owned()));
                }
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
            "noxa-p16-retry-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("create temp test dir");
        let _tmp_guard = TempDirGuard(root.clone());

        let fail_protect = Arc::new(AtomicBool::new(true));
        let protector = Arc::new(FlakyProtector {
            fail_protect: Arc::clone(&fail_protect),
        });
        let mgr = IdentityManager::new(&root, "", "off", Some(Arc::clone(&protector) as _));

        let mut cfg = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
        cfg.app_config = AppConfig {
            settings: Settings {
                identity_key_protection: "off".to_owned(),
                ..Default::default()
            },
            settings_path: Some(root.join("settings.json")),
            config_dir: Some(root.clone()),
            identity_manager: Some(mgr),
            ..Default::default()
        };
        let mut bridge = ClientUiBridge::new(cfg);
        // Create a second (inactive) identity so restart auto-upgrade of only the active
        // identity cannot mask an out-of-sync inactive identity on disk.
        bridge.dispatch_ui_action(UiAction::CreateIdentity("Work".to_owned()));
        assert_eq!(bridge.ui_state().settings_draft.identities.len(), 2);

        // 1. First save switches Off -> Auto while protector fails.
        bridge.ui_state_mut().settings_draft.save_conflict = true;
        let mut next = bridge.app().get_settings();
        next.identity_key_protection.clear();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(next)));
        assert!(
            bridge.ui_state().settings_draft.save_status_is_error,
            "failed key protection apply must surface error status"
        );
        assert!(
            !bridge.ui_state().settings_draft.save_conflict,
            "successful settings save must clear stale save_conflict even when key protection fails"
        );
        assert!(
            bridge.identity_protection_apply_pending,
            "failed key protection apply must mark retry pending"
        );
        assert!(
            !bridge.ui_state().settings_draft.identities.is_empty(),
            "expected at least one local identity"
        );
        assert!(
            bridge
                .ui_state()
                .settings_draft
                .identities
                .iter()
                .all(|i| i.protection != "dpapi"),
            "identities should remain plaintext after failed protect"
        );

        // 2. Simulate app restart with persisted Auto mode while inactive identity is still
        //    plaintext on disk; next Save must detect the on-disk mismatch and protect all keys.
        drop(bridge);
        fail_protect.store(false, Ordering::SeqCst);
        let restarted_mgr = IdentityManager::new(&root, "", "auto", Some(protector));
        let mut restarted_cfg = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
        restarted_cfg.app_config = AppConfig {
            settings: Settings {
                identity_key_protection: String::new(),
                ..Default::default()
            },
            settings_path: Some(root.join("settings.json")),
            config_dir: Some(root.clone()),
            identity_manager: Some(restarted_mgr),
            ..Default::default()
        };
        let mut restarted = ClientUiBridge::new(restarted_cfg);
        assert!(
            !restarted.identity_protection_apply_pending,
            "fresh bridge starts with pending = false"
        );
        assert!(
            restarted
                .ui_state()
                .settings_draft
                .identities
                .iter()
                .any(|i| i.protection != "dpapi"),
            "inactive identity must still be plaintext before the retried Save"
        );
        let retry = restarted.app().get_settings();
        assert!(retry.identity_key_protection.is_empty());
        restarted.dispatch_ui_action(UiAction::SaveSettings(Box::new(retry)));
        assert!(
            !restarted.ui_state().settings_draft.save_status_is_error,
            "retried key protection apply should succeed and clear error status"
        );
        assert!(
            !restarted.identity_protection_apply_pending,
            "successful retry must clear pending flag"
        );
        assert_eq!(restarted.ui_state().settings_draft.identities.len(), 2);
        assert!(
            restarted
                .ui_state()
                .settings_draft
                .identities
                .iter()
                .all(|i| i.protection == "dpapi"),
            "retried save after restart must protect all local identities on disk: {:?}",
            restarted.ui_state().settings_draft.identities
        );
        assert!(
            !restarted.app().identity_protection_needs_apply(""),
            "fully protected identities must no longer report protection mismatch"
        );

        // 3. Partially protected inactive identity (signing key DPAPI-protected, X25519 key
        //    still plaintext) must still be detected and re-protected on Save.
        let work_id = restarted
            .ui_state()
            .settings_draft
            .identities
            .iter()
            .find(|i| !i.active)
            .expect("inactive Work identity")
            .id
            .clone();
        let work_path = root.join("identities").join(format!("{work_id}.json"));
        let mut raw_val: serde_json::Value = serde_json::from_slice(
            &std::fs::read(&work_path).expect("read protected Work identity"),
        )
        .expect("parse Work identity JSON");
        assert!(
            raw_val["private_key"]
                .as_str()
                .is_some_and(|s| s.starts_with("dpapi:v1:")),
            "signing key must be DPAPI-protected"
        );
        assert!(
            raw_val["x25519_private"]
                .as_str()
                .is_some_and(|s| s.starts_with("dpapi:v1:")),
            "x25519_private must be DPAPI-protected before tampering"
        );
        // Replace x25519_private with a plaintext 32-byte key (base64) while keeping private_key protected.
        raw_val["x25519_private"] =
            serde_json::Value::String("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_owned());
        std::fs::write(
            &work_path,
            serde_json::to_vec_pretty(&raw_val).expect("serialize partial identity"),
        )
        .expect("write partially protected identity");
        assert!(
            restarted.app().identity_protection_needs_apply(""),
            "partially protected identity (plaintext x25519_private) must report mismatch"
        );
        let save_partial = restarted.app().get_settings();
        restarted.dispatch_ui_action(UiAction::SaveSettings(Box::new(save_partial)));
        assert!(
            !restarted.ui_state().settings_draft.save_status_is_error,
            "saving settings must heal partially protected identity"
        );
        let healed_val: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&work_path).expect("read healed Work identity"))
                .expect("parse healed Work identity JSON");
        assert!(
            healed_val["x25519_private"]
                .as_str()
                .is_some_and(|s| s.starts_with("dpapi:v1:")),
            "x25519_private must be DPAPI-protected after Save: {healed_val}"
        );
        assert!(
            !restarted.app().identity_protection_needs_apply(""),
            "healed identity must no longer report protection mismatch"
        );
    }

    #[test]
    fn bridge_start_with_windows_and_overlay_preview_wire_backends() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        use noxa_client::desktop::{
            DesktopIntegrationBackend, GamingOverlayBackend, GamingOverlayController,
            GamingOverlayMonitor, GamingOverlaySnapshot, GamingOverlayWindow,
        };

        use crate::bridge::{BridgeConfig, ClientUiBridge};
        use crate::host::HeadlessWindowHost;

        struct MockDesktop {
            enabled: AtomicBool,
            fail_next: AtomicBool,
        }
        impl DesktopIntegrationBackend for MockDesktop {
            fn start_with_windows_enabled(&self) -> bool {
                self.enabled.load(Ordering::SeqCst)
            }
            fn set_start_with_windows(&self, enabled: bool) -> Result<(), String> {
                if self.fail_next.load(Ordering::SeqCst) {
                    return Err("registry access denied token=supersecret123".to_owned());
                }
                self.enabled.store(enabled, Ordering::SeqCst);
                Ok(())
            }
            fn register_desktop_integration(&self, _exe: &str) -> Result<(), String> {
                Ok(())
            }
        }

        struct MockOverlayWin {
            previews: Arc<Mutex<Vec<GamingOverlaySnapshot>>>,
        }
        impl GamingOverlayWindow for MockOverlayWin {
            fn update(&self, _snapshot: GamingOverlaySnapshot) {}
            fn preview(&self, snapshot: GamingOverlaySnapshot) {
                self.previews
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(snapshot);
            }
            fn close(&self) {}
        }

        struct MockOverlayBackend {
            previews: Arc<Mutex<Vec<GamingOverlaySnapshot>>>,
        }
        impl GamingOverlayBackend for MockOverlayBackend {
            fn available(&self) -> bool {
                true
            }
            fn monitors(&self) -> Vec<GamingOverlayMonitor> {
                vec![
                    GamingOverlayMonitor {
                        id: "mon-primary".to_owned(),
                        name: "Display 1".to_owned(),
                        width: 2560,
                        height: 1440,
                        primary: true,
                        ..Default::default()
                    },
                    GamingOverlayMonitor {
                        id: "mon-side".to_owned(),
                        name: "Display 2".to_owned(),
                        width: 1920,
                        height: 1080,
                        primary: false,
                        ..Default::default()
                    },
                ]
            }
            fn create_window(&self) -> Result<Arc<dyn GamingOverlayWindow>, String> {
                Ok(Arc::new(MockOverlayWin {
                    previews: Arc::clone(&self.previews),
                }))
            }
        }

        let desktop = Arc::new(MockDesktop {
            enabled: AtomicBool::new(false),
            fail_next: AtomicBool::new(false),
        });
        let previews = Arc::new(Mutex::new(Vec::new()));
        let overlay = Arc::new(GamingOverlayController::new(Arc::new(MockOverlayBackend {
            previews: Arc::clone(&previews),
        })));

        let mut cfg = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
        cfg.desktop_integration = Some(Arc::clone(&desktop) as _);
        cfg.gaming_overlay = Some(overlay);
        let mut bridge = ClientUiBridge::new(cfg);

        // 1. OpenVoiceDiagnostics AND OpenSettings both populate startup state & overlay monitors.
        desktop.enabled.store(true, Ordering::SeqCst);
        bridge.dispatch_ui_action(UiAction::OpenVoiceDiagnostics);
        assert!(
            bridge.ui_state().settings_draft.start_with_windows,
            "OpenVoiceDiagnostics must populate start_with_windows from DesktopIntegrationBackend"
        );
        assert!(bridge.ui_state().settings_draft.overlay_available);
        assert_eq!(bridge.ui_state().settings_draft.overlay_monitors.len(), 2);

        desktop.enabled.store(false, Ordering::SeqCst);
        bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::GamingOverlay));
        assert!(bridge.ui_state().settings_draft.overlay_available);
        assert_eq!(bridge.ui_state().settings_draft.overlay_monitors.len(), 2);
        assert_eq!(
            bridge.ui_state().settings_draft.overlay_monitors[0].0,
            "mon-primary"
        );
        assert!(!bridge.ui_state().settings_draft.start_with_windows);

        // 2. PreviewGamingOverlay forwards to GamingOverlayController::preview and trims self_color.
        let preview_settings = Settings {
            gaming_overlay_monitor: "mon-side".to_owned(),
            gaming_overlay_self_color: " #34d9ef ".to_owned(),
            ..Default::default()
        };
        bridge.dispatch_ui_action(UiAction::PreviewGamingOverlay(Box::new(preview_settings)));
        {
            let recorded = previews.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(recorded.len(), 1, "expected one overlay preview call");
            assert_eq!(recorded[0].monitor, "mon-side");
            assert_eq!(recorded[0].speakers[0].color, "#34d9ef");
        }

        // 3. SetStartWithWindows persists via DesktopIntegrationBackend and redacts errors cleanly.
        bridge.dispatch_ui_action(UiAction::SetStartWithWindows(true));
        assert!(bridge.ui_state().settings_draft.start_with_windows);
        assert!(
            bridge
                .ui_state()
                .settings_draft
                .start_with_windows_error
                .is_none()
        );

        desktop.fail_next.store(true, Ordering::SeqCst);
        bridge.dispatch_ui_action(UiAction::SetStartWithWindows(false));
        assert!(
            bridge.ui_state().settings_draft.start_with_windows,
            "failed startup toggle must resync to actual backend state"
        );
        let err = bridge
            .ui_state()
            .settings_draft
            .start_with_windows_error
            .as_deref()
            .unwrap_or("");
        assert!(
            err.contains("registry access denied") && !err.contains("supersecret123"),
            "failed startup toggle must record redacted inline error: {err:?}"
        );

        // 4. SetHotkeyRecording suspends global hotkey triggers (except ptt_up) and restores on exit.
        bridge
            .ui_state_mut()
            .settings_draft
            .hotkey_errors
            .insert("mute_toggle".to_owned(), "already in use".to_owned());
        bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(true));
        assert!(bridge.ui_state().settings_draft.hotkeys_suspended);
        // Temporary unbinding during recording must not clear displayed registration errors,
        // and global triggers (e.g. compact_toggle) must be suppressed while armed.
        bridge.apply_hotkey_event(HotkeyEvent::Binding(noxa_client::desktop::HotkeyBinding {
            action: "mute_toggle".to_owned(),
            spec: String::new(),
        }));
        assert!(
            bridge
                .ui_state()
                .settings_draft
                .hotkey_errors
                .contains_key("mute_toggle"),
            "suspending hotkeys for recording must preserve existing registration error display"
        );
        let compact_before = bridge.ui_state().compact_mode;
        bridge.apply_hotkey_event(HotkeyEvent::Triggered("compact_toggle".to_owned()));
        assert_eq!(
            bridge.ui_state().compact_mode,
            compact_before,
            "global hotkey triggers must be ignored while recording"
        );
        bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(false));
        assert!(!bridge.ui_state().settings_draft.hotkeys_suspended);
        let repaint_ctx = Arc::clone(&bridge.repaint_ctx);
        let mut press_zen = || {
            bridge.apply_hotkey_event(HotkeyEvent::Triggered("zen_toggle".to_owned()));
            bridge.ui_state().zen_mode
        };
        assert!(!press_zen());
        // The key belongs to a text field that has the focus, but only while
        // the window has it too.
        let ctx = egui::Context::default();
        let frame = |focused| {
            let raw = egui::RawInput {
                focused,
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                ui.text_edit_singleline(&mut String::new()).request_focus()
            })
            .textures_delta
            .clear();
        };
        *repaint_ctx.lock().unwrap() = Some(ctx.clone());
        frame(true);
        frame(true);
        assert!(!press_zen());
        frame(false);
        assert!(!press_zen());
        bridge.cues.zen_background = true;
        bridge.apply_hotkey_event(HotkeyEvent::Triggered("zen_toggle".to_owned()));
        assert!(bridge.ui_state().zen_mode);
        *repaint_ctx.lock().unwrap() = None;

        // 5. SaveSettings rejects an ungranted changed download_folder via FileGrantStore.
        let mut ungranted = bridge.app().get_settings();
        ungranted.download_folder = std::env::temp_dir().to_string_lossy().into_owned();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(ungranted)));
        assert!(
            bridge.ui_state().settings_draft.save_status_is_error,
            "saving an ungranted download_folder must fail validation"
        );
        assert!(
            bridge.app().get_settings().download_folder.is_empty(),
            "ungranted download_folder must not be persisted"
        );
    }

    #[test]
    fn bridge_hotkey_recording_restores_on_dialog_replace_and_hide() {
        use std::collections::BTreeSet;
        use std::sync::Mutex;

        use noxa_client::desktop::{
            HotkeyBackend, HotkeyPressCallback, HotkeyRegistrationHandle, HotkeySpec,
        };

        use crate::bridge::{BridgeConfig, ClientUiBridge};
        use crate::host::{DesktopWindowHost, HeadlessWindowHost};

        struct MockHandle {
            action: String,
            active: Arc<Mutex<BTreeSet<String>>>,
        }
        impl HotkeyRegistrationHandle for MockHandle {
            fn stop(&self) {
                self.active
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.action);
            }
        }

        struct MockHotkeyBackend {
            active: Arc<Mutex<BTreeSet<String>>>,
        }
        impl HotkeyBackend for MockHotkeyBackend {
            fn passive_available(&self) -> bool {
                false
            }
            fn register(
                &self,
                action: &str,
                _spec: &HotkeySpec,
                _on_press: HotkeyPressCallback,
            ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
                self.active
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(action.to_owned());
                Ok(Arc::new(MockHandle {
                    action: action.to_owned(),
                    active: Arc::clone(&self.active),
                }))
            }
        }

        let active = Arc::new(Mutex::new(BTreeSet::new()));
        let host = Arc::new(HeadlessWindowHost::default());
        let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as _);
        cfg.hotkeys_backend = Some(Arc::new(MockHotkeyBackend {
            active: Arc::clone(&active),
        }));
        let mut bridge = ClientUiBridge::new(cfg);

        // Save bindings for all five supported actions.
        let mut saved = bridge.app().get_settings();
        saved.hotkey_ptt = "Space".to_owned();
        saved.hotkey_mute = "Ctrl+M".to_owned();
        saved.hotkey_deafen = "Ctrl+D".to_owned();
        saved.hotkey_compact = "Ctrl+Shift+C".to_owned();
        saved.hotkey_zen = "Ctrl+Shift+Z".to_owned();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(saved)));
        let expected: BTreeSet<String> = [
            "ptt",
            "mute_toggle",
            "deafen_toggle",
            "compact_toggle",
            "zen_toggle",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(
            *active.lock().unwrap_or_else(|e| e.into_inner()),
            expected,
            "all five supported hotkeys must be registered before recording"
        );

        // 1. Arm recording on Hotkeys tab -> backend unregisters all hotkeys.
        bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::HotkeysPtt));
        bridge.ui_state_mut().settings_draft.recording_hotkey_id = Some("hk-ptt".to_owned());
        bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(true));
        assert!(
            active.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "global hotkeys must be unregistered while recording"
        );

        // Replace Settings with Updater without rendering the settings view -> drain_events restores all hotkeys.
        bridge.ui_state_mut().dialog = DialogState::Updater;
        bridge.drain_events();
        assert!(
            bridge
                .ui_state()
                .settings_draft
                .recording_hotkey_id
                .is_none()
        );
        assert!(!bridge.ui_state().settings_draft.hotkeys_suspended);
        assert_eq!(
            *active.lock().unwrap_or_else(|e| e.into_inner()),
            expected,
            "replacing Settings with Updater + drain_events must restore all hotkeys"
        );

        // 2. Arm recording again and hide window to tray -> drain_events cancels recording & restores hotkeys.
        bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::HotkeysPtt));
        bridge.ui_state_mut().settings_draft.recording_hotkey_id = Some("hk-mute".to_owned());
        bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(true));
        assert!(active.lock().unwrap_or_else(|e| e.into_inner()).is_empty());

        host.hide_to_tray();
        bridge.drain_events();
        assert!(
            bridge
                .ui_state()
                .settings_draft
                .recording_hotkey_id
                .is_none()
        );
        assert!(!bridge.ui_state().settings_draft.hotkeys_suspended);
        assert_eq!(
            *active.lock().unwrap_or_else(|e| e.into_inner()),
            expected,
            "hiding window while recording + drain_events must restore all hotkeys"
        );
    }

    #[test]
    fn bridge_ptt_hotkey_while_recording_never_opens_microphone() {
        use std::sync::Mutex;

        use noxa_client::desktop::{
            HotkeyBackend, HotkeyPressCallback, HotkeyRegistrationHandle, HotkeySpec,
        };
        use noxa_ui::{ActiveCallState, ServerTabState};

        use crate::bridge::{BridgeConfig, ClientUiBridge};
        use crate::host::HeadlessWindowHost;

        struct NoopHandle;
        impl HotkeyRegistrationHandle for NoopHandle {
            fn stop(&self) {}
        }

        struct CapturingHotkeyBackend {
            ptt_cb: Arc<Mutex<Option<HotkeyPressCallback>>>,
        }
        impl HotkeyBackend for CapturingHotkeyBackend {
            fn passive_available(&self) -> bool {
                false
            }
            fn register(
                &self,
                action: &str,
                _spec: &HotkeySpec,
                on_press: HotkeyPressCallback,
            ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
                if action == "ptt" {
                    *self.ptt_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some(on_press);
                }
                Ok(Arc::new(NoopHandle))
            }
        }

        let ptt_cb = Arc::new(Mutex::new(None::<HotkeyPressCallback>));
        let mut cfg = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
        cfg.hotkeys_backend = Some(Arc::new(CapturingHotkeyBackend {
            ptt_cb: Arc::clone(&ptt_cb),
        }));
        let mut bridge = ClientUiBridge::new(cfg);
        bridge.ui_state_mut().servers = vec![ServerTabState {
            tab_id: "tab-1".to_owned(),
            connected: true,
            voice_channel_id: 1,
            active_call: Some(ActiveCallState::default()),
            ..Default::default()
        }];
        bridge.ui_state_mut().active_server_idx = 0;

        let mut saved = bridge.app().get_settings();
        saved.activation_mode = "ptt".to_owned();
        saved.hotkey_ptt = "Space".to_owned();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(saved)));
        bridge.drain_events();

        let fire_ptt = |pressed: bool| {
            let cb = ptt_cb
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .expect("ptt callback must be registered");
            cb(pressed);
        };

        // 1. Before recording, pressing the bound PTT hotkey opens PTT normally.
        fire_ptt(true);
        assert!(bridge.drain_events() > 0);
        assert!(
            bridge.ui_state().servers[0]
                .active_call
                .as_ref()
                .is_some_and(|c| c.ptt_active),
            "bound PTT key must activate PTT before recording starts"
        );
        fire_ptt(false);
        bridge.drain_events();
        assert!(
            !bridge.ui_state().servers[0]
                .active_call
                .as_ref()
                .is_some_and(|c| c.ptt_active)
        );

        // 2. Race window: once `hotkeys_suspended` is set BEFORE clearing registrations,
        //    the direct HotkeyManager callback in `bridge/mod.rs` must drop `ptt_down`
        //    before sending to VoiceManager or the bridge event channel.
        bridge.hotkeys_suspended.store(true, Ordering::Release);
        fire_ptt(true);
        assert_eq!(
            bridge.drain_events(),
            0,
            "direct PTT callback must short-circuit ptt_down while hotkeys_suspended is true"
        );
        assert!(
            !bridge.ui_state().servers[0]
                .active_call
                .as_ref()
                .is_some_and(|c| c.ptt_active),
            "PTT must not activate when hotkeys_suspended is set"
        );
        bridge.hotkeys_suspended.store(false, Ordering::Release);
        fire_ptt(false);
        bridge.drain_events();

        // 3. Full recording lifecycle: hold PTT, arm recording -> releases PTT immediately,
        //    pressing the bound PTT key during recording never opens it, and ending recording
        //    restores normal PTT operation.
        fire_ptt(true);
        bridge.drain_events();
        assert!(
            bridge.ui_state().servers[0]
                .active_call
                .as_ref()
                .is_some_and(|c| c.ptt_active)
        );

        bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::HotkeysPtt));
        bridge.ui_state_mut().settings_draft.recording_hotkey_id = Some("hk-ptt".to_owned());
        bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(true));
        bridge.drain_events();
        assert!(bridge.hotkeys_suspended.load(Ordering::Acquire));
        assert!(
            !bridge.ui_state().servers[0]
                .active_call
                .as_ref()
                .is_some_and(|c| c.ptt_active),
            "arming hotkey recording must release any held PTT immediately"
        );

        fire_ptt(true);
        bridge.drain_events();
        assert!(
            !bridge.ui_state().servers[0]
                .active_call
                .as_ref()
                .is_some_and(|c| c.ptt_active),
            "pressing bound PTT key while recording must never open the microphone"
        );

        bridge.ui_state_mut().settings_draft.recording_hotkey_id = None;
        bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(false));
        bridge.drain_events();
        assert!(!bridge.hotkeys_suspended.load(Ordering::Acquire));

        fire_ptt(true);
        bridge.drain_events();
        assert!(
            bridge.ui_state().servers[0]
                .active_call
                .as_ref()
                .is_some_and(|c| c.ptt_active),
            "ending hotkey recording must restore the bound PTT hotkey"
        );
    }

    #[test]
    fn bridge_held_ptt_chord_never_opens_mic_across_all_recording_exits() {
        use std::collections::{BTreeMap, BTreeSet};
        use std::sync::Mutex;

        use noxa_client::app::DesktopHooks;
        use noxa_client::desktop::{
            HotkeyBackend, HotkeyPressCallback, HotkeyRegistrationHandle, HotkeySpec,
            PassiveChordState,
        };
        use noxa_client::settings::HotkeyProfile;
        use noxa_ui::{ActiveCallState, ServerTabState};

        use crate::bridge::{BridgeConfig, ClientUiBridge};
        use crate::host::{DesktopWindowHost, HeadlessWindowHost};

        const VK_SPACE: u16 = 0x20;
        const VK_F8: u16 = 0x77;

        struct PassiveEntry {
            chord: PassiveChordState,
            on_press: HotkeyPressCallback,
        }

        struct PassiveHandle {
            id: u64,
            entries: Arc<Mutex<BTreeMap<u64, PassiveEntry>>>,
        }
        impl HotkeyRegistrationHandle for PassiveHandle {
            fn stop(&self) {
                self.entries
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.id);
            }
        }

        /// Faithful passive backend using the real `PassiveChordState::start`
        /// (which intentionally treats an already-held `"ptt"` chord as down on
        /// the first poll) so every exit path is verified end-to-end.
        struct MockPassiveHotkeyBackend {
            held: Arc<Mutex<BTreeSet<u16>>>,
            entries: Arc<Mutex<BTreeMap<u64, PassiveEntry>>>,
            next_id: std::sync::atomic::AtomicU64,
        }
        impl MockPassiveHotkeyBackend {
            fn new() -> Arc<Self> {
                Arc::new(Self {
                    held: Arc::new(Mutex::new(BTreeSet::new())),
                    entries: Arc::new(Mutex::new(BTreeMap::new())),
                    next_id: std::sync::atomic::AtomicU64::new(1),
                })
            }
            fn set_key(&self, vk: u16, down: bool) {
                let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
                if down {
                    held.insert(vk);
                } else {
                    held.remove(&vk);
                }
            }
            fn poll_all(&self) {
                let held = self.held.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let mut to_fire: Vec<(HotkeyPressCallback, bool)> = Vec::new();
                {
                    let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
                    for entry in entries.values_mut() {
                        if let Some(down) = entry.chord.poll(|_| 0, |vk| held.contains(&vk)) {
                            to_fire.push((Arc::clone(&entry.on_press), down));
                        }
                    }
                }
                for (cb, down) in to_fire {
                    cb(down);
                }
            }
        }
        impl HotkeyBackend for MockPassiveHotkeyBackend {
            fn passive_available(&self) -> bool {
                true
            }
            fn key_down(&self, vk: u16) -> bool {
                self.held
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&vk)
            }
            fn register(
                &self,
                action: &str,
                spec: &HotkeySpec,
                on_press: HotkeyPressCallback,
            ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
                let held = self.held.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let mut chord =
                    PassiveChordState::start(action, spec.clone(), |_| 0, |vk| held.contains(&vk));
                // Simulate the passive poll thread's immediate first tick.
                let immediate = chord.poll(|_| 0, |vk| held.contains(&vk));
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                self.entries
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        id,
                        PassiveEntry {
                            chord,
                            on_press: Arc::clone(&on_press),
                        },
                    );
                if let Some(down) = immediate {
                    on_press(down);
                }
                Ok(Arc::new(PassiveHandle {
                    id,
                    entries: Arc::clone(&self.entries),
                }))
            }
        }

        let backend = MockPassiveHotkeyBackend::new();
        let host = Arc::new(HeadlessWindowHost::default());
        let mut cfg = BridgeConfig::with_host(Arc::clone(&host) as _);
        cfg.hotkeys_backend = Some(Arc::clone(&backend) as Arc<dyn HotkeyBackend>);
        let mut bridge = ClientUiBridge::new(cfg);
        bridge.ui_state_mut().servers = vec![ServerTabState {
            tab_id: "tab-1".to_owned(),
            connected: true,
            voice_channel_id: 1,
            active_call: Some(ActiveCallState::default()),
            ..Default::default()
        }];
        bridge.ui_state_mut().active_server_idx = 0;

        let mut base = bridge.app().get_settings();
        base.activation_mode = "ptt".to_owned();
        base.hotkey_ptt = "Space".to_owned();
        base.hotkey_profiles.insert(
            "same-key".to_owned(),
            HotkeyProfile {
                ptt: "Space".to_owned(),
                ..Default::default()
            },
        );
        base.hotkey_profiles.insert(
            "alt-key".to_owned(),
            HotkeyProfile {
                ptt: "F8".to_owned(),
                ..Default::default()
            },
        );
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(base)));
        bridge.drain_events();

        let ptt_active = |b: &ClientUiBridge| {
            b.ui_state().servers[0]
                .active_call
                .as_ref()
                .is_some_and(|c| c.ptt_active)
        };
        let arm_and_hold_space = |b: &mut ClientUiBridge, backend: &MockPassiveHotkeyBackend| {
            b.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::HotkeysPtt));
            b.ui_state_mut().settings_draft.recording_hotkey_id = Some("hk-ptt".to_owned());
            b.dispatch_ui_action(UiAction::SetHotkeyRecording(true));
            // Simulate recording Space and keeping it physically held.
            backend.set_key(VK_SPACE, true);
            b.ui_state_mut().settings_draft.settings.hotkey_ptt = "Space".to_owned();
            b.ui_state_mut().settings_draft.dirty = true;
            b.ui_state_mut().settings_draft.recording_hotkey_id = None;
            b.ui_state_mut().settings_draft.awaiting_hotkey_release = true;
            b.drain_events();
        };
        let verify_blocked_until_release =
            |b: &mut ClientUiBridge, backend: &MockPassiveHotkeyBackend, label: &str| {
                backend.poll_all();
                b.drain_events();
                assert!(
                    !ptt_active(b),
                    "{label}: still-held recorded Space must NOT open microphone"
                );
                // Releasing Space clears the guard cleanly.
                backend.set_key(VK_SPACE, false);
                backend.poll_all();
                b.drain_events();
                assert!(
                    !ptt_active(b),
                    "{label}: releasing Space must keep microphone closed"
                );
                // Next fresh press of Space must open PTT normally.
                backend.set_key(VK_SPACE, true);
                backend.poll_all();
                b.drain_events();
                assert!(
                    ptt_active(b),
                    "{label}: fresh Space press after release must open microphone"
                );
                backend.set_key(VK_SPACE, false);
                backend.poll_all();
                b.drain_events();
                assert!(!ptt_active(b));
            };

        // Exit 1: Save while Space is still held.
        arm_and_hold_space(&mut bridge, &backend);
        let save_payload = bridge.ui_state().settings_draft.settings.clone();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(save_payload)));
        bridge.ui_state_mut().dialog = DialogState::None;
        verify_blocked_until_release(&mut bridge, &backend, "save");

        // Exit 1b: Save while a key that only the native recorder knows is held.
        const VK_NUMPAD1: u16 = 0x61;
        let draft_native = |b: &ClientUiBridge| {
            let draft = &b.ui_state().settings_draft;
            draft.native_hotkey_capture.clone().unwrap_or_default()
        };
        bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::HotkeysPtt));
        bridge.ui_state_mut().settings_draft.recording_hotkey_id = Some("hk-ptt".to_owned());
        bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(true));
        backend.set_key(VK_SPACE, true);
        bridge.drain_events();
        assert_eq!(draft_native(&bridge).pressed.as_deref(), Some("Space"));
        backend.poll_all();
        bridge.drain_events();
        assert!(!ptt_active(&bridge), "the key in use stays suspended");
        backend.set_key(VK_SPACE, false);
        bridge.ui_state_mut().settings_draft.native_hotkey_capture = Some(Default::default());
        bridge.drain_events();
        assert!(!draft_native(&bridge).held);
        backend.set_key(VK_NUMPAD1, true);
        bridge.drain_events();
        let native = draft_native(&bridge);
        assert!(native.held);
        let draft = &mut bridge.ui_state_mut().settings_draft;
        draft.settings.hotkey_ptt = native.pressed.expect("numpad key");
        assert_eq!(draft.settings.hotkey_ptt, "Numpad1");
        draft.dirty = true;
        draft.recording_hotkey_id = None;
        draft.awaiting_hotkey_release = true;
        bridge.drain_events();
        let numpad = bridge.ui_state().settings_draft.settings.clone();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(numpad)));
        assert!(
            bridge
                .ui_state()
                .settings_draft
                .native_hotkey_capture
                .is_none()
        );
        bridge.ui_state_mut().dialog = DialogState::None;
        for (down, open) in [(true, false), (false, false), (true, true), (false, false)] {
            backend.set_key(VK_NUMPAD1, down);
            backend.poll_all();
            bridge.drain_events();
            assert_eq!(ptt_active(&bridge), open, "Numpad1 down: {down}");
        }
        let mut space = bridge.app().get_settings();
        space.hotkey_ptt = "Space".to_owned();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(space)));
        bridge.drain_events();

        // Exit 2: Cancel while Space is still held.
        arm_and_hold_space(&mut bridge, &backend);
        bridge.ui_state_mut().settings_draft.cancel_edit();
        bridge.ui_state_mut().dialog = DialogState::None;
        bridge.dispatch_ui_action(UiAction::CloseDialog);
        bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(false));
        verify_blocked_until_release(&mut bridge, &backend, "cancel");

        // Exit 3: Close / dialog replaced (Updater) while Space is still held.
        arm_and_hold_space(&mut bridge, &backend);
        bridge.ui_state_mut().dialog = DialogState::Updater;
        bridge.drain_events();
        verify_blocked_until_release(&mut bridge, &backend, "close");

        // Exit 4: Tab switch (HotkeysPtt -> AudioVoice) while Space is still held.
        arm_and_hold_space(&mut bridge, &backend);
        bridge.ui_state_mut().settings_draft.active_tab = SettingsTab::AudioVoice;
        bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::AudioVoice));
        bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(false));
        verify_blocked_until_release(&mut bridge, &backend, "tab switch");

        // Exit 4b: Committed PTT is F8, user records Space, keeps Space held,
        // switches tab (restoring committed F8 while Space stays held), and then
        // clicks Apply to persist Space -> Space must remain blocked until released!
        let mut f8_base = bridge.app().get_settings();
        f8_base.hotkey_ptt = "F8".to_owned();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(f8_base)));
        bridge.drain_events();
        arm_and_hold_space(&mut bridge, &backend);
        bridge.ui_state_mut().settings_draft.active_tab = SettingsTab::AudioVoice;
        bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::AudioVoice));
        bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(false));
        bridge.drain_events();
        let apply_payload = bridge.ui_state().settings_draft.settings.clone();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(apply_payload)));
        assert_eq!(
            bridge.app().get_settings().hotkey_ptt,
            "Space",
            "tab switch + apply must persist the newly recorded Space binding"
        );
        verify_blocked_until_release(&mut bridge, &backend, "tab switch + apply new chord");

        // Exit 4c: Committed PTT is F8, user records Space, Updater temporarily
        // replaces Settings while Space stays held, user reopens Settings (dirty
        // draft survives) and clicks Apply -> Space must still be guarded!
        let mut f8_base2 = bridge.app().get_settings();
        f8_base2.hotkey_ptt = "F8".to_owned();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(f8_base2)));
        bridge.drain_events();
        arm_and_hold_space(&mut bridge, &backend);
        bridge.ui_state_mut().dialog = DialogState::Updater;
        bridge.drain_events();
        assert!(
            bridge.recorded_ptt_guard_spec.is_some(),
            "temporary Updater dialog replacing Settings must retain held draft PTT guard"
        );
        bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::AccountIdentity));
        let apply_after_reopen = bridge.ui_state().settings_draft.settings.clone();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(apply_after_reopen)));
        assert_eq!(bridge.app().get_settings().hotkey_ptt, "Space");
        verify_blocked_until_release(
            &mut bridge,
            &backend,
            "updater replace + reopen + apply new chord",
        );

        // Exit 5a: Focus lost (UI emits SetHotkeyRecording(false)) while Space is still held.
        arm_and_hold_space(&mut bridge, &backend);
        bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(false));
        verify_blocked_until_release(&mut bridge, &backend, "focus lost");

        // Exit 5b: Window hidden to tray while Space is still held.
        arm_and_hold_space(&mut bridge, &backend);
        host.hide_to_tray();
        bridge.drain_events();
        verify_blocked_until_release(&mut bridge, &backend, "window hidden");
        host.show_from_tray();

        // Exit 6a: Profile switch WHILE recording is suspended must not re-register
        // or open PTT; once recording ends, the new profile applies while keeping
        // the held Space blocked until released.
        arm_and_hold_space(&mut bridge, &backend);
        bridge.desktop_hooks.apply_hotkey_profile("same-key");
        backend.poll_all();
        bridge.drain_events();
        assert!(
            !ptt_active(&bridge),
            "profile switch while suspended must not open microphone"
        );
        assert_eq!(bridge.hotkeys().active_profile(), "same-key");
        bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(false));

        // Exit 6b: Profile switch right AFTER recording ends while Space is STILL held
        // must not let the teardown's synthetic `ptt_up` disarm the release guard —
        // even after `drain_events()` drains the queued synthetic `ptt_up` and a
        // second profile switch re-registers Space!
        bridge.desktop_hooks.apply_hotkey_profile("default");
        backend.poll_all();
        bridge.drain_events();
        assert!(
            bridge.ptt_awaiting_release.load(Ordering::Acquire),
            "queued synthetic ptt_up from profile switch teardown must NOT clear ptt_awaiting_release"
        );
        bridge.desktop_hooks.apply_hotkey_profile("same-key");
        backend.poll_all();
        bridge.drain_events();
        assert!(
            !ptt_active(&bridge),
            "second profile switch while Space stays held must keep microphone closed"
        );
        bridge.desktop_hooks.apply_hotkey_profile("default");
        backend.poll_all();
        bridge.drain_events();
        assert!(
            !ptt_active(&bridge),
            "profile switch while awaiting PTT release must keep held Space blocked"
        );
        verify_blocked_until_release(&mut bridge, &backend, "profile switch");

        // Switching to a profile whose PTT key (F8) is NOT held allows F8
        // immediately while STILL remembering Space is held if we switch back
        // to the Space profile before releasing Space!
        arm_and_hold_space(&mut bridge, &backend);
        bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(false));
        assert!(!ptt_active(&bridge));
        bridge.desktop_hooks.apply_hotkey_profile("alt-key");
        // F8 works immediately even while Space is still physically down.
        backend.set_key(VK_F8, true);
        backend.poll_all();
        bridge.drain_events();
        assert!(
            ptt_active(&bridge),
            "switching to a profile with an unheld PTT key (F8) must allow F8 immediately"
        );
        backend.set_key(VK_F8, false);
        backend.poll_all();
        bridge.drain_events();
        assert!(!ptt_active(&bridge));
        // Switching BACK to the Space profile while Space is STILL held must
        // re-arm suppression so Space does not open the mic without a fresh press!
        bridge.desktop_hooks.apply_hotkey_profile("default");
        verify_blocked_until_release(
            &mut bridge,
            &backend,
            "temporary profile switch F8 and back while Space held",
        );

        // Exit 6c: Active profile overrides PTT to F8 (`alt-key`), user records
        // Space as default PTT and clicks Apply while still holding Space ->
        // F8 works immediately, and switching to `default` before releasing Space
        // keeps Space suppressed until released!
        bridge.desktop_hooks.apply_hotkey_profile("alt-key");
        arm_and_hold_space(&mut bridge, &backend);
        let apply_inactive_profile = bridge.ui_state().settings_draft.settings.clone();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(apply_inactive_profile)));
        bridge.drain_events();
        bridge.desktop_hooks.apply_hotkey_profile("default");
        verify_blocked_until_release(
            &mut bridge,
            &backend,
            "apply Space under F8 profile then switch to default while Space held",
        );

        // Exit 6d: Both F8 (active profile PTT) AND Space (recorded default PTT)
        // are held simultaneously when clicking Apply; releasing F8 and switching
        // to `default` while Space remains held must still keep Space suppressed!
        bridge.desktop_hooks.apply_hotkey_profile("alt-key");
        backend.set_key(VK_F8, true);
        arm_and_hold_space(&mut bridge, &backend);
        let apply_both_held = bridge.ui_state().settings_draft.settings.clone();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(apply_both_held)));
        bridge.drain_events();
        backend.set_key(VK_F8, false);
        backend.poll_all();
        bridge.drain_events();
        bridge.desktop_hooks.apply_hotkey_profile("default");
        verify_blocked_until_release(
            &mut bridge,
            &backend,
            "both F8 and Space held on Apply, release F8 then switch to default",
        );
    }

    #[test]
    fn bridge_save_settings_validates_download_folder_after_three_way_merge() {
        use noxa_client::app::AppConfig;

        use crate::bridge::{BridgeConfig, ClientUiBridge};
        use crate::host::HeadlessWindowHost;

        let mut cfg = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
        cfg.app_config = AppConfig {
            settings: Settings {
                download_folder: String::new(),
                window_opacity: 100,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bridge = ClientUiBridge::new(cfg);

        // Open Settings so the draft snapshots `download_folder = ""` into `settings_base`.
        bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::AccountIdentity));
        let mut draft = bridge.ui_state().settings_draft.settings.clone();

        // Simulate a concurrent background update changing `download_folder` on disk
        // (e.g. from a native folder picker) while Settings was open.
        let disk_folder = std::env::temp_dir()
            .join("noxa-persisted-downloads")
            .to_string_lossy()
            .into_owned();
        bridge
            .app()
            .update_settings(|s| s.download_folder = disk_folder.clone())
            .expect("update live download_folder");

        // Save an UNRELATED edit (`window_opacity = 82`) from the stale draft:
        // 3-way merge preserves `disk_folder`, so post-merge validation must PASS.
        draft.window_opacity = 82;
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(draft)));
        assert!(
            !bridge.ui_state().settings_draft.save_status_is_error,
            "unrelated edit from stale draft must succeed after 3-way merge: {:?}",
            bridge.ui_state().settings_draft.save_status
        );
        assert_eq!(bridge.app().get_settings().window_opacity, 82);
        assert_eq!(bridge.app().get_settings().download_folder, disk_folder);

        // Genuinely changing `download_folder` to an ungranted path must still fail.
        bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::AccountIdentity));
        let mut bad_draft = bridge.ui_state().settings_draft.settings.clone();
        bad_draft.download_folder = std::env::temp_dir().to_string_lossy().into_owned();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(bad_draft)));
        assert!(
            bridge.ui_state().settings_draft.save_status_is_error,
            "genuinely changed ungranted download_folder must still be rejected"
        );
        assert_eq!(
            bridge.app().get_settings().download_folder,
            disk_folder,
            "rejected download_folder edit must not overwrite persisted value"
        );
    }
}
