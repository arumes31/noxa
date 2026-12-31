//! Notification choices of single channels.

use noxa_client::settings::ChannelOverride;
use noxa_ui::{ChannelNotifyDialog, DialogState, ToastTone};

use super::ClientUiBridge;

impl ClientUiBridge {
    pub(super) fn action_open_channel_notify(&mut self, channel_id: i64) {
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        let Some(channel) = srv.channels.iter().find(|c| c.id == channel_id) else {
            return;
        };
        let over = self
            .app
            .get_settings()
            .channel_notify
            .remove(&format!("{}#{channel_id}", srv.addr))
            .unwrap_or_default();
        self.ui_state.dialog = DialogState::ChannelNotify(ChannelNotifyDialog {
            tab_id: srv.tab_id.clone(),
            channel_id,
            channel_name: channel.name.clone(),
            messages: over.messages,
            mentions: over.mentions,
            joins: over.joins,
            muted: over.muted,
            watch_threshold: over.watch_threshold,
        });
    }

    pub(super) fn action_save_channel_notify(&mut self, dialog: ChannelNotifyDialog) {
        let key = format!("{}#{}", self.tab_addr(&dialog.tab_id), dialog.channel_id);
        let over = ChannelOverride {
            messages: dialog.messages,
            mentions: dialog.mentions,
            joins: dialog.joins,
            muted: dialog.muted,
            watch_threshold: dialog.watch_threshold.max(0),
        };
        let saved = self.try_change_settings(|s| {
            if over == ChannelOverride::default() {
                s.channel_notify.remove(&key);
            } else {
                s.channel_notify.insert(key.clone(), over.clone());
            }
        });
        match saved {
            Ok(()) => self.push_toast(
                "Notifications",
                "Channel notifications saved",
                ToastTone::Success,
            ),
            Err(error) => self.push_toast("Settings not saved", &error, ToastTone::Error),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use noxa_ui::{ChannelTreeItem, ServerTabState};

    use super::*;

    #[tokio::test]
    async fn the_choices_of_a_channel_are_kept_shown_again_and_removed() {
        let host = Arc::new(crate::host::HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(crate::bridge::BridgeConfig::with_host(host));
        bridge.drain_events();
        bridge.ui_state.servers = vec![ServerTabState {
            tab_id: "t".to_owned(),
            addr: "a.example:1".to_owned(),
            channels: vec![ChannelTreeItem {
                id: 7,
                name: "general".to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        }];
        let open = |bridge: &mut ClientUiBridge| {
            bridge.action_open_channel_notify(7);
            let DialogState::ChannelNotify(dialog) = bridge.ui_state.dialog.clone() else {
                panic!("no dialog");
            };
            dialog
        };
        let first = open(&mut bridge);
        let chosen = ChannelNotifyDialog {
            mentions: "off".to_owned(),
            muted: true,
            watch_threshold: 3,
            ..first.clone()
        };
        bridge.action_save_channel_notify(chosen.clone());
        let saved = bridge.app.get_settings().channel_notify;
        assert_eq!(saved["a.example:1#7"].mentions, "off");
        assert!(bridge.is_channel_muted("t", 7));
        assert_eq!(open(&mut bridge), chosen);
        bridge.action_save_channel_notify(first);
        assert!(bridge.app.get_settings().channel_notify.is_empty());
        bridge.shutdown().await;
    }
}
