//! Tray backend, desktop hooks, window actions, and clipboard.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use noxa_client::app::DesktopHooks;
use noxa_client::desktop::{
    HotkeyManager, TrayBackend, TrayController, TrayIconKey, TrayMenuState, hotkey_profile_specs,
};
use noxa_client::settings::Settings;
use noxa_ui::{ToastTone, UiAction};
use tokio::sync::mpsc;

use crate::host::DesktopWindowHost;

use super::ClientUiBridge;
use super::events::BridgeEvent;
use super::settings::supported_hotkey_settings;

/// Snapshot of the last tray presentation pushed to [`BridgeTrayBackend`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TraySnapshot {
    pub icon_key: Option<TrayIconKey>,
    pub title: String,
    pub tooltip: String,
    pub menu: Option<TrayMenuState>,
}

/// Safe `TrayBackend` implementation bridging [`TrayController`] to
/// [`DesktopWindowHost`], [`ClientUiBridge`], and an optional native OS tray
/// delegate (such as `Win32TrayBackend` on Windows).
pub struct BridgeTrayBackend {
    host: Arc<dyn DesktopWindowHost>,
    tx: mpsc::Sender<BridgeEvent>,
    delegate: Option<Arc<dyn TrayBackend>>,
    state: Mutex<TraySnapshot>,
}

impl BridgeTrayBackend {
    #[must_use]
    pub fn new(host: Arc<dyn DesktopWindowHost>, tx: mpsc::Sender<BridgeEvent>) -> Arc<Self> {
        Self::with_delegate(host, tx, None)
    }

    #[must_use]
    pub fn with_delegate(
        host: Arc<dyn DesktopWindowHost>,
        tx: mpsc::Sender<BridgeEvent>,
        delegate: Option<Arc<dyn TrayBackend>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            host,
            tx,
            delegate,
            state: Mutex::new(TraySnapshot::default()),
        })
    }

    #[must_use]
    pub fn snapshot(&self) -> TraySnapshot {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Reports whether a live native OS tray backend delegate is attached.
    #[must_use]
    pub fn has_os_tray_delegate(&self) -> bool {
        self.delegate.is_some()
    }
}

impl TrayBackend for BridgeTrayBackend {
    fn set_icon(&self, key: TrayIconKey, icon_bytes: &[u8]) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .icon_key = Some(key);
        if let Some(ref delegate) = self.delegate {
            delegate.set_icon(key, icon_bytes);
        }
    }

    fn set_title(&self, title: &str) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).title = title.to_owned();
        if let Some(ref delegate) = self.delegate {
            delegate.set_title(title);
        }
    }

    fn set_tooltip(&self, tooltip: &str) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).tooltip = tooltip.to_owned();
        if let Some(ref delegate) = self.delegate {
            delegate.set_tooltip(tooltip);
        }
    }

    fn update_menu(&self, menu: &TrayMenuState) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).menu = Some(menu.clone());
        if let Some(ref delegate) = self.delegate {
            delegate.update_menu(menu);
        }
    }

    fn show_window(&self) {
        self.host.show_from_tray();
    }

    fn hide_window(&self) {
        self.host.hide_to_tray();
    }

    fn emit_event(&self, event: &str, payload: Option<&str>) {
        let _ = self.tx.try_send(BridgeEvent::TrayCommand {
            event: event.to_owned(),
            payload: payload.map(str::to_owned),
        });
    }
}

/// `noxa_client::app::DesktopHooks` implementation wiring `App` callbacks into
/// [`TrayController`], [`HotkeyManager`], and [`DesktopWindowHost`].
pub struct BridgeDesktopHooks {
    host: Arc<dyn DesktopWindowHost>,
    tray: Arc<TrayController>,
    hotkeys: Arc<HotkeyManager>,
    settings_snapshot: Arc<Mutex<Settings>>,
    hotkeys_suspended: Arc<AtomicBool>,
    ptt_awaiting_release: Arc<AtomicBool>,
    hotkeys_reapplying: Arc<AtomicBool>,
    hotkey_apply_lock: Arc<Mutex<()>>,
    suppressed_ptt_spec: Arc<Mutex<Option<String>>>,
}

impl BridgeDesktopHooks {
    #[must_use]
    pub fn new(
        host: Arc<dyn DesktopWindowHost>,
        tray: Arc<TrayController>,
        hotkeys: Arc<HotkeyManager>,
        settings_snapshot: Arc<Mutex<Settings>>,
    ) -> Arc<Self> {
        Self::with_hotkey_guards(
            host,
            tray,
            hotkeys,
            settings_snapshot,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(())),
            Arc::new(Mutex::new(None)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn with_hotkey_guards(
        host: Arc<dyn DesktopWindowHost>,
        tray: Arc<TrayController>,
        hotkeys: Arc<HotkeyManager>,
        settings_snapshot: Arc<Mutex<Settings>>,
        hotkeys_suspended: Arc<AtomicBool>,
        ptt_awaiting_release: Arc<AtomicBool>,
        hotkeys_reapplying: Arc<AtomicBool>,
        hotkey_apply_lock: Arc<Mutex<()>>,
        suppressed_ptt_spec: Arc<Mutex<Option<String>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            host,
            tray,
            hotkeys,
            settings_snapshot,
            hotkeys_suspended,
            ptt_awaiting_release,
            hotkeys_reapplying,
            hotkey_apply_lock,
            suppressed_ptt_spec,
        })
    }
}

impl DesktopHooks for BridgeDesktopHooks {
    fn set_tray_connected(&self, connected: bool) {
        self.tray.set_connected(connected);
    }

    fn add_tray_mention(&self) {
        self.tray.add_mention();
    }

    fn clear_tray_mentions(&self) {
        self.tray.clear_mentions();
    }

    fn flash_window(&self) {
        self.host.flash();
    }

    fn apply_hotkey_profile(&self, profile: &str) {
        let _apply_guard = self
            .hotkey_apply_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.hotkeys_suspended.load(Ordering::Acquire) {
            // While recording a shortcut, record the profile change without
            // re-registering global hotkeys until recording finishes.
            let _ = self.hotkeys.set_active_profile(profile);
            return;
        }
        let settings = supported_hotkey_settings(
            &self
                .settings_snapshot
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let mut suppressed = self
            .suppressed_ptt_spec
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref spec) = *suppressed
            && self.hotkeys.spec_chord_pressed(spec) == Some(false)
        {
            *suppressed = None;
        }
        let waiting = self.ptt_awaiting_release.load(Ordering::Acquire);
        let still_suppressed = suppressed.is_some();
        let normalized_profile = if profile == "default" { "" } else { profile };
        let new_ptt_spec = hotkey_profile_specs(&settings, normalized_profile)
            .get("ptt")
            .cloned()
            .unwrap_or_default();
        // Suppress the new profile's PTT chord whenever a recorded chord is
        // still physically held (even across temporary switches to a profile
        // with a different PTT key and back before release).
        let guard_new_ptt = (waiting || still_suppressed)
            && !new_ptt_spec.trim().is_empty()
            && match self.hotkeys.spec_chord_pressed(&new_ptt_spec) {
                Some(pressed) => pressed,
                None => waiting || suppressed.as_deref() == Some(new_ptt_spec.as_str()),
            };
        if waiting || guard_new_ptt {
            self.hotkeys_reapplying.store(true, Ordering::Release);
            self.ptt_awaiting_release
                .store(guard_new_ptt, Ordering::Release);
        }
        let _ = self.hotkeys.apply_hotkey_profile(profile, &settings);
        if waiting || guard_new_ptt {
            self.hotkeys_reapplying.store(false, Ordering::Release);
            if guard_new_ptt && self.hotkeys.action_chord_pressed(&settings, "ptt") == Some(false) {
                self.ptt_awaiting_release.store(false, Ordering::Release);
            }
            if let Some(ref spec) = *suppressed
                && self.hotkeys.spec_chord_pressed(spec) == Some(false)
            {
                *suppressed = None;
            }
        }
    }

    fn hide_window_to_tray(&self) {
        self.host.hide_to_tray();
        self.tray.mark_hidden();
    }

    fn quit_application(&self) {
        self.host.close();
    }

    fn set_window_opacity(&self, pct: i32) -> Result<(), String> {
        self.host.set_opacity(pct)
    }

    fn set_always_on_top(&self, on: bool) {
        self.host.set_always_on_top(on);
    }

    fn open_local_folder(&self, dir: &Path) -> Result<(), String> {
        self.host.open_local_folder(dir)
    }
}

/// Factory constructing a native OS [`TrayBackend`] wired to the bridge's
/// tray callbacks (show/hide window + command emission).
pub type OsTrayBackendFactory =
    Box<dyn FnOnce(noxa_client_win32::Win32TrayCallbacks) -> Option<Arc<dyn TrayBackend>>>;

impl ClientUiBridge {
    /// The window closes after the goodbye; `App` bounds how long that may take.
    pub(super) fn event_app_closing(&mut self) {
        self.cancel_update_restart_for_close();
        if !self.say_goodbye() {
            self.app.complete_close();
        }
    }

    pub(super) fn apply_tray_command(&mut self, event: &str, _payload: Option<&str>) {
        match event {
            "tray_disconnect" => {
                if !self.ui_state.servers.is_empty() {
                    let idx = self.ui_state.active_server_idx;
                    self.dispatch_ui_action(UiAction::CloseServerTab(idx));
                }
            }
            // The previous version still owns the data of this one.
            "tray_reconnect" if self.update_startup_pending() => {}
            "tray_reconnect" => {
                if self.ui_state.active_server().is_some() {
                    self.dispatch_ui_action(UiAction::RetryTabConnection);
                } else if !self.ui_state.login.connecting {
                    let recent = self.app.get_settings().recents.first().cloned();
                    if let Some(rec) = recent {
                        self.dispatch_ui_action(UiAction::ConnectSubmit {
                            addr: rec.addr,
                            nickname: rec.nickname,
                            display_name: rec.display_name,
                            password: String::new(),
                            server_password: String::new(),
                            remember_password: true,
                            guest_mode: false,
                        });
                    } else {
                        self.ui_state.show_login = true;
                        self.host.show_from_tray();
                        self.host.focus();
                    }
                }
            }
            "tray_mute" => self.dispatch_ui_action(UiAction::ToggleMicMute),
            "tray_deafen" => self.dispatch_ui_action(UiAction::ToggleDeafen),
            "tray_show_window" => {
                self.tray.mark_shown();
                self.host.show_from_tray();
                self.host.focus();
            }
            "tray_toggle_window" => self.tray.toggle_window(),
            "tray_registration_lost" => {
                self.host.set_os_tray(false);
                if self.host.is_hidden() {
                    self.tray.mark_shown();
                    self.host.show_from_tray();
                    self.host.focus();
                }
            }
            "tray_registration_restored" => {
                self.host.set_os_tray(true);
            }
            "tray_quit" => self.action_quit(),
            _ => {}
        }
    }

    /// Tells the user once that the previous run hit an internal error, and
    /// moves its record into the log.
    pub fn report_last_crash(&mut self) {
        let crash = self.app.last_crash();
        if crash.is_empty() {
            return;
        }
        tracing::warn!(crash, "the previous run recorded an internal error");
        self.push_toast(
            "Internal error last time",
            "noXa had an internal error the last time it ran. The details are in client.log.",
            ToastTone::Warn,
        );
    }

    pub(super) fn action_window_toggle_maximize(&mut self) {
        let maximized = self.host.toggle_maximize();
        self.ui_state.window_maximized = maximized;
    }

    pub(super) fn action_window_close(&mut self) {
        let kept_open = self.app.request_close(false);
        if !kept_open {
            self.host.close();
        }
    }

    pub(super) fn action_quit(&mut self) {
        self.app.quit();
    }

    pub(super) fn action_copy_text(&mut self, text: String) {
        if let Ok(guard) = self.repaint_ctx.lock()
            && let Some(ctx) = guard.as_ref()
        {
            ctx.copy_text(text.clone());
        }
        self.clipboard_last_copied = Some(text);
        self.push_toast("Copied", "Copied to clipboard.", ToastTone::Info);
    }
}

#[cfg(test)]
mod tests {
    use noxa_client::desktop::{HotkeyEvent, NoopTaskbarBackend, UnsupportedHotkeyBackend};

    use super::*;

    #[test]
    fn a_server_profile_does_not_bring_back_shortcuts_without_a_function() {
        let bound = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&bound);
        let hotkeys = HotkeyManager::new(
            Arc::new(UnsupportedHotkeyBackend),
            Arc::new(move |event| {
                if let HotkeyEvent::Binding(binding) = event
                    && !binding.spec.is_empty()
                {
                    sink.lock().unwrap().push(binding.action);
                }
            }),
        );
        hotkeys.set_allow_registration(false);
        let settings = Settings {
            hotkey_mute: "Ctrl+M".to_owned(),
            whisper_reply_hotkey: "Ctrl+R".to_owned(),
            ..Settings::default()
        };
        let host = Arc::new(crate::host::HeadlessWindowHost::default());
        let tray = BridgeTrayBackend::new(Arc::clone(&host) as _, mpsc::channel(1).0);
        let hooks = BridgeDesktopHooks::new(
            host,
            Arc::new(TrayController::new(
                tray,
                Arc::new(NoopTaskbarBackend),
                false,
                false,
            )),
            hotkeys,
            Arc::new(Mutex::new(settings)),
        );
        hooks.apply_hotkey_profile("game");
        let bound = bound.lock().unwrap();
        assert!(bound.contains(&"mute_toggle".to_owned()));
        assert!(!bound.contains(&"whisper_reply".to_owned()), "{bound:?}");
    }
}
