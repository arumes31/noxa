//! Launches of a second client, forwarded to this one.

use noxa_ui::sanitize_display_text;

use super::ClientUiBridge;
use crate::cli::parse_protocol_url;

impl ClientUiBridge {
    /// Raises the window for each forwarded launch and puts the server of a
    /// `noxa://` link into the sign-in form, where the user decides to connect.
    /// An invite asks first and then connects and joins.
    pub(super) fn poll_forwarded_launches(&mut self) {
        let Some(inbox) = &self.launch_inbox else {
            return;
        };
        for launch in inbox.drain() {
            self.apply_tray_command("tray_show_window", None);
            let link = launch
                .args
                .iter()
                .find_map(|arg| parse_protocol_url(arg).ok());
            if let Some(link) = link
                && !self.open_protocol_link(&link)
                && !self.ui_state.login.connecting
            {
                self.action_open_add_server();
                self.ui_state.login.addr = sanitize_display_text(&link.server_addr);
            }
        }
    }
}
