//! Launches of a second client, forwarded to this one.

use std::time::{Duration, Instant};

use noxa_ui::{DialogState, sanitize_display_text};

use super::ClientUiBridge;
use crate::cli::{ProtocolUrl, parse_protocol_url};

/// How long a link waits until the open dialog is closed.
const LINK_WAIT: Duration = Duration::from_secs(5 * 60);

/// The newest link that has not been opened yet.
pub(super) struct WaitingLink {
    link: ProtocolUrl,
    until: Instant,
}

impl ClientUiBridge {
    /// Raises the window for each forwarded launch and opens its `noxa://` link:
    /// an invite asks first, the server of any other goes into the sign-in form.
    pub(super) fn poll_forwarded_launches(&mut self) {
        let Some(inbox) = &self.launch_inbox else {
            return;
        };
        for launch in inbox.drain() {
            self.apply_tray_command("tray_show_window", None);
            let mut args = launch.args.iter();
            if let Some(link) = args.find_map(|arg| parse_protocol_url(arg).ok()) {
                self.waiting_link = Some(WaitingLink {
                    link,
                    until: Instant::now() + LINK_WAIT,
                });
            }
        }
        self.waiting_link
            .take_if(|waiting| waiting.until < Instant::now());
        // The question would throw away what is typed in an open dialog.
        if self.ui_state.dialog == DialogState::None
            && let Some(WaitingLink { link, .. }) = self.waiting_link.take()
            && !self.open_protocol_link(&link)
            && !self.ui_state.login.connecting
        {
            self.action_open_add_server();
            self.ui_state.login.addr = sanitize_display_text(&link.server_addr);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    use noxa_client::desktop::{
        HotkeyBackend, HotkeyPressCallback, HotkeyRegistrationHandle, HotkeySpec,
        SecondInstanceData,
    };
    use noxa_ui::{SettingsTab, UiAction};

    use super::*;
    use crate::bridge::BridgeConfig;
    use crate::host::HeadlessWindowHost;
    use crate::instance::LaunchInbox;

    type Shortcuts = Arc<Mutex<BTreeSet<String>>>;

    /// Keeps the actions whose shortcut works at the moment.
    struct Keyboard(Shortcuts);
    struct Shortcut(Shortcuts, String);

    impl HotkeyBackend for Keyboard {
        fn passive_available(&self) -> bool {
            false
        }
        fn register(
            &self,
            action: &str,
            _: &HotkeySpec,
            _: HotkeyPressCallback,
        ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
            self.0.lock().unwrap().insert(action.to_owned());
            Ok(Arc::new(Shortcut(Arc::clone(&self.0), action.to_owned())))
        }
    }

    impl HotkeyRegistrationHandle for Shortcut {
        fn stop(&self) {
            self.0.lock().unwrap().remove(&self.1);
        }
    }

    #[test]
    fn an_invite_waits_until_the_open_dialog_is_closed() {
        let shortcuts = Shortcuts::default();
        let inbox = Arc::new(LaunchInbox::default());
        let mut cfg = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
        cfg.hotkeys_backend = Some(Arc::new(Keyboard(Arc::clone(&shortcuts))));
        cfg.launch_inbox = Some(Arc::clone(&inbox));
        let mut bridge = ClientUiBridge::new(cfg);
        let mut saved = bridge.app().get_settings();
        saved.hotkey_mute = "Ctrl+M".to_owned();
        bridge.dispatch_ui_action(UiAction::SaveSettings(Box::new(saved)));
        bridge.drain_events();
        let mute_works = || shortcuts.lock().unwrap().contains("mute_toggle");
        assert!(mute_works());

        let arrive = |channel: u32| {
            let token = "A".repeat(43);
            inbox.push(SecondInstanceData {
                args: vec![format!("noxa://other.example.org/invite/{channel}#{token}")],
                ..Default::default()
            });
        };
        let question = |bridge: &ClientUiBridge| match &bridge.ui_state().dialog {
            DialogState::Confirm(question) => Some(question.body.clone()),
            _ => None,
        };
        let record = |bridge: &mut ClientUiBridge| {
            bridge.dispatch_ui_action(UiAction::OpenSettings(SettingsTab::HotkeysPtt));
            bridge.ui_state_mut().settings_draft.recording_hotkey_id = Some("hk-mute".to_owned());
            bridge.dispatch_ui_action(UiAction::SetHotkeyRecording(true));
            bridge.ui_state_mut().settings_draft.settings.display_name = "typed".to_owned();
        };

        record(&mut bridge);
        assert!(!mute_works());
        arrive(10);
        bridge.drain_events();
        arrive(11);
        bridge.drain_events();
        assert_eq!(bridge.ui_state().dialog, DialogState::Settings);
        let draft = &bridge.ui_state().settings_draft;
        assert_eq!(draft.settings.display_name, "typed");
        assert!(draft.recording_hotkey_id.is_some());

        bridge.dispatch_ui_action(UiAction::CloseDialog);
        bridge.drain_events();
        assert!(mute_works());
        assert!(question(&bridge).unwrap().contains("#11"), "the newest");
        bridge.dispatch_ui_action(UiAction::CloseDialog);
        bridge.drain_events();
        assert_eq!(question(&bridge), None, "asked once");

        // Nobody expects the question any more after some minutes.
        record(&mut bridge);
        arrive(12);
        bridge.drain_events();
        bridge.waiting_link.as_mut().unwrap().until = Instant::now() - Duration::from_secs(1);
        bridge.dispatch_ui_action(UiAction::CloseDialog);
        bridge.drain_events();
        assert_eq!(question(&bridge), None);
    }
}
