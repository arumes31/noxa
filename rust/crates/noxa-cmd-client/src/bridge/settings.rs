//! Settings persistence, appearance toggles, and hotkeys.

use std::sync::Arc;

use noxa_client::desktop::HotkeyEvent;
use noxa_client::settings::Settings;
use noxa_ui::{DialogState, SettingsTab, SpeechLocale, ThemeId, ToastTone, UiAction};

use super::ClientUiBridge;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};

/// Filters out unhandled global hotkeys (`whisper_reply_hotkey`, `hotkey_zen`,
/// `hotkey_compact`) before registering Win32 system-wide hotkeys so noXa never
/// hijacks `Ctrl+R` or `Ctrl+Shift+Z` from other applications.
pub(super) fn supported_hotkey_settings(settings: &Settings) -> Settings {
    let mut filtered = settings.clone();
    filtered.whisper_reply_hotkey.clear();
    filtered.hotkey_zen.clear();
    filtered.hotkey_compact.clear();
    filtered
}

impl ClientUiBridge {
    pub(super) fn apply_hotkey_event(&mut self, event: HotkeyEvent) {
        if let HotkeyEvent::Triggered(action) = event {
            match action.as_str() {
                "ptt_down" => self.dispatch_ui_action(UiAction::SetPttActive(true)),
                "ptt_up" => self.dispatch_ui_action(UiAction::SetPttActive(false)),
                "mute_toggle" => self.dispatch_ui_action(UiAction::ToggleMicMute),
                "deafen_toggle" => self.dispatch_ui_action(UiAction::ToggleDeafen),
                _ => {}
            }
        }
    }

    pub(super) fn action_open_settings(&mut self, tab: SettingsTab) {
        if !self.ui_state.settings_draft.dirty {
            let committed = self.app.get_settings();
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
        let draft_recents = self
            .ui_state
            .settings_draft
            .committed_snapshot
            .as_ref()
            .map(|c| c.recents.clone())
            .unwrap_or_else(|| self.ui_state.settings_draft.settings.recents.clone());
        match self.app.update_settings(|s| {
            if preserve_external_fields
                && (next.recents == draft_recents
                    || (next.recents.is_empty() && !s.recents.is_empty()))
            {
                next.recents = s.recents.clone();
            }
            *s = next.clone();
        }) {
            Ok(saved) => {
                *self
                    .settings_snapshot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = saved.clone();
                self.hotkeys
                    .apply_settings_hotkeys(&supported_hotkey_settings(&saved));
                self.ui_state.compact_mode = saved.compact_mode;
                let _ = self.app.set_window_opacity(saved.window_opacity);
                let _ = self.app.set_always_on_top(saved.always_on_top);
                self.ui_state.login.recents = saved.recents.clone();
                self.ui_state.login.bookmarks = saved.bookmarks.clone();
                self.ui_state.settings_draft.settings = saved.clone();
                self.ui_state.settings_draft.speech_locale =
                    SpeechLocale::from_code(&saved.speech_language);
                self.ui_state.settings_draft.commit_edit();
                self.ui_state.settings_draft.save_status = Some("Saved".to_owned());
                self.sync_voice_controllers();
                self.push_toast("Settings", "Settings saved.", ToastTone::Success);
            }
            Err(err) => {
                let committed = self.app.get_settings();
                self.ui_state.settings_draft.settings = committed.clone();
                self.ui_state.settings_draft.speech_locale =
                    SpeechLocale::from_code(&committed.speech_language);
                self.ui_state.settings_draft.dirty = false;
                self.ui_state.settings_draft.save_status = Some(err.clone());
                self.push_toast("Settings error", &err, ToastTone::Error);
            }
        }
    }
}
