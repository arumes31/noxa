//! Settings persistence, appearance toggles, and hotkeys.

use std::sync::Arc;

use noxa_client::desktop::HotkeyEvent;
use noxa_client::security::hotkeyspec::validate_hotkey_spec;
use noxa_client::settings::{
    Settings, merge_settings_edit, normalize_settings, valid_overlay_color, validate_settings,
};
use noxa_ui::{DialogState, SettingsTab, SpeechLocale, ThemeId, ToastTone, UiAction};

use super::ClientUiBridge;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};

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

fn sync_quick_toggle_in_draft(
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

impl ClientUiBridge {
    pub(super) fn apply_hotkey_event(&mut self, event: HotkeyEvent) {
        if let HotkeyEvent::Triggered(action) = event {
            match action.as_str() {
                "ptt_down" => self.dispatch_ui_action(UiAction::SetPttActive(true)),
                "ptt_up" => self.dispatch_ui_action(UiAction::SetPttActive(false)),
                "mute_toggle" => self.dispatch_ui_action(UiAction::ToggleMicMute),
                "deafen_toggle" => self.dispatch_ui_action(UiAction::ToggleDeafen),
                "compact_toggle" => self.action_toggle_compact_mode(false),
                _ => {}
            }
        }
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

    pub(super) fn action_run_connection_benchmark(&mut self) {
        let sec = self.app.connection_security();
        let _ = self.event_tx.try_send(BridgeEvent::AsyncOutcome(
            BridgeAsyncOutcome::BenchmarkCompleted {
                summary: format!("Transport security: {sec}"),
            },
        ));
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
                self.push_toast("Settings", "Settings saved.", ToastTone::Success);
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
}
