//! Settings persistence, appearance toggles, and hotkeys.

use std::sync::Arc;

use noxa_client::desktop::HotkeyEvent;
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
    validate_settings(next)?;
    let accent = next.accent_color.trim();
    if !accent.is_empty() && !valid_overlay_color(accent) {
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
            self.ui_state.settings_draft.speech_locale =
                SpeechLocale::from_code(&committed.speech_language);
        }
        self.ui_state.settings_draft.begin_edit();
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
            self.ui_state.settings_draft.settings.compact_mode = updated.compact_mode;
            if let Some(ref mut committed) = self.ui_state.settings_draft.committed_snapshot {
                committed.compact_mode = updated.compact_mode;
            }
        }
    }

    pub(super) fn action_toggle_always_on_top(&mut self) {
        let next = !self.ui_state.settings_draft.settings.always_on_top;
        match self.app.update_settings(|s| {
            s.always_on_top = next;
        }) {
            Ok(updated) => {
                self.host.set_always_on_top(updated.always_on_top);
                let _ = self.app.set_always_on_top(updated.always_on_top);
                *self
                    .settings_snapshot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = updated.clone();
                self.ui_state.settings_draft.settings.always_on_top = updated.always_on_top;
                if let Some(ref mut committed) = self.ui_state.settings_draft.committed_snapshot {
                    committed.always_on_top = updated.always_on_top;
                }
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
        if let Err(err) = validate_settings_before_save(&next) {
            // Preserve the user's in-progress draft so validation errors never discard edits.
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

        let mut merge_err: Option<String> = None;
        let save_result = self.app.update_settings(|s| {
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
        });

        let final_result = match (merge_err, save_result) {
            (Some(err), _) => Err(err),
            (None, res) => res,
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
                let _ = self.app.set_window_opacity(saved.window_opacity);
                self.host.set_always_on_top(saved.always_on_top);
                let _ = self.app.set_always_on_top(saved.always_on_top);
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
                }
                self.ui_state.settings_draft.save_status = Some("Saved".to_owned());
                self.sync_voice_controllers();
                self.push_toast("Settings", "Settings saved.", ToastTone::Success);
            }
            Err(err) => {
                // Keep the user's edited draft intact so a failed save never discards edits (`SET-002`).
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
