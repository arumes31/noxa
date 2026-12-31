//! Own status: set by the user, by absence, or cleared at a chosen time.

use std::sync::Arc;

use noxa_client::app::social_polls::set_status_on;
use noxa_client::settings::StatusExpiryRecord;
use noxa_ui::{
    DialogState, MemberEntry, OwnStatus, PresenceStatus, StatusDialog, StatusExpiry, ToastTone,
};

use super::ClientUiBridge;
use super::channels::presence_from_str;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};

/// Wait before a status that could not be cleared is tried again.
const EXPIRY_RETRY_MS: u64 = 15_000;

/// Who changed the status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusChange {
    /// `expires_at` is in Unix milliseconds, 0 for never.
    Manual {
        message: String,
        expires_at: i64,
    },
    Automatic,
    /// The status this record belongs to ended.
    Expired(StatusExpiryRecord),
}

impl ClientUiBridge {
    pub(super) fn action_open_status(&mut self) {
        let tab_id = self.active_tab_id();
        let status = match self.own_presence(&tab_id) {
            None => {
                self.push_toast("Status", "Not connected", ToastTone::Warn);
                return;
            }
            Some(PresenceStatus::Away) => OwnStatus::Away,
            Some(PresenceStatus::Busy) => OwnStatus::Busy,
            // Nobody sees an offline member but themselves: they chose invisible.
            Some(PresenceStatus::Offline) => OwnStatus::Invisible,
            Some(_) => OwnStatus::Online,
        };
        let message = self
            .own_member(&tab_id)
            .map(|me| me.status_message.clone())
            .unwrap_or_default();
        let (server, unique_id) = self.status_owner(&tab_id);
        let records = self.app.get_settings().status_expiry;
        let current_end = records
            .iter()
            .find(|r| r.server == server && r.unique_id == unique_id)
            .map_or(0, |r| r.expires_at);
        self.ui_state.dialog = DialogState::Status(StatusDialog {
            tab_id,
            status,
            message,
            expiry: if current_end > 0 {
                StatusExpiry::Keep(current_end)
            } else {
                StatusExpiry::Never
            },
            current_end,
            ..Default::default()
        });
    }

    fn own_member(&mut self, tab_id: &str) -> Option<&mut MemberEntry> {
        let servers = self.ui_state.servers.iter_mut();
        servers
            .filter(|s| s.tab_id == tab_id)
            .find_map(|s| s.members.iter_mut().find(|m| m.is_self))
    }

    /// Server and account a status on this tab belongs to.
    fn status_owner(&self, tab_id: &str) -> (String, String) {
        let unique_id = self.self_ids_for_tab(tab_id, Some(tab_id)).1;
        (self.tab_addr(tab_id), unique_id)
    }

    pub(super) fn action_set_status(&mut self, status: &str, message: String, expires_at: i64) {
        let tab_id = self.active_tab_id();
        self.activity.auto_away.remove(&tab_id);
        // The end of the old status must not overtake the new one.
        self.activity.status_retry_at = self.cues.now() + EXPIRY_RETRY_MS;
        let change = StatusChange::Manual {
            message: message.clone(),
            expires_at,
        };
        self.send_status(tab_id, status, message, change);
    }

    pub(super) fn send_status(
        &mut self,
        tab_id: String,
        status: &str,
        message: String,
        change: StatusChange,
    ) {
        // The protocol calls "online" the empty status.
        let status = if status == "online" { "" } else { status }.to_owned();
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        self.spawn_task(async move {
            let result = app.set_status_for_tab(&tab_id, &status, &message).await;
            let outcome = BridgeAsyncOutcome::StatusSet {
                tab_id,
                status,
                change,
                result,
            };
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint);
        });
    }

    pub(super) fn outcome_status_set(
        &mut self,
        tab_id: &str,
        status: &str,
        change: StatusChange,
        result: Result<(), String>,
    ) {
        if matches!(change, StatusChange::Manual { .. }) {
            self.activity.status_retry_at = 0;
        }
        if let Err(err) = result {
            self.activity.auto_away.remove(tab_id);
            // An expired status is tried again by itself.
            if !matches!(change, StatusChange::Expired(_)) {
                self.push_toast("Status", &format!("Status failed: {err}"), ToastTone::Warn);
            }
            return;
        }
        // A new status was set meanwhile; the late answer is not about that one.
        if let StatusChange::Expired(record) = &change
            && !self.app.get_settings().status_expiry.contains(record)
        {
            return;
        }
        if let Some(me) = self.own_member(tab_id) {
            me.presence = presence_from_str(status);
            match &change {
                StatusChange::Manual { message, .. } => me.status_message.clone_from(message),
                StatusChange::Expired(_) => me.status_message.clear(),
                // The server tells the text that was set for the absence.
                StatusChange::Automatic => {}
            }
        }
        let (server, unique_id) = self.status_owner(tab_id);
        match change {
            StatusChange::Automatic if status == "away" => {
                let minutes = self.app.get_settings().auto_away_minutes;
                self.push_system_line(tab_id, &format!("auto-away after {minutes} min idle"));
            }
            StatusChange::Automatic => {}
            StatusChange::Expired(record) => {
                self.change_settings(|s| s.status_expiry.retain(|r| *r != record));
                self.push_system_line(tab_id, "Your status message expired and was cleared.");
            }
            StatusChange::Manual {
                message,
                expires_at,
            } => {
                let expires_at = if status.is_empty() { 0 } else { expires_at };
                let before = self.app.get_settings().status_expiry;
                let mut records = before.clone();
                records.retain(|r| r.server != server || r.unique_id != unique_id);
                if expires_at > 0 {
                    records.push(StatusExpiryRecord {
                        unique_id,
                        server,
                        expires_at,
                    });
                }
                if records != before {
                    self.change_settings(|s| s.status_expiry.clone_from(&records));
                }
                let mut line = format!(
                    "status: {}",
                    if status.is_empty() { "online" } else { status }
                );
                if !message.is_empty() {
                    line.push_str(&format!(" — {message}"));
                }
                if expires_at > 0 {
                    let minute = (expires_at / 60_000 + self.ui_state.utc_offset_minutes)
                        .rem_euclid(24 * 60);
                    line.push_str(&format!(" · until {:02}:{:02}", minute / 60, minute % 60));
                }
                self.push_system_line(tab_id, &line);
            }
        }
    }

    /// Clears every status whose time is over, on the server and for the
    /// account that set it, whether or not that tab is the one in view. A
    /// record waits while no such connection is up.
    pub(super) fn pump_status_expiry(&mut self, now: u64, unix_ms: i64) {
        if self.activity.status_retry_at > now {
            return;
        }
        let mut due = self.app.get_settings().status_expiry;
        due.retain(|r| r.expires_at <= unix_ms);
        for record in due {
            let tabs = self.ui_state.servers.iter().filter(|s| s.connected);
            let tabs: Vec<String> = tabs.map(|s| s.tab_id.clone()).collect();
            let owner = (record.server.clone(), record.unique_id.clone());
            let Some((tab_id, presence)) = tabs.into_iter().find_map(|tab_id| {
                let presence = self.own_presence(&tab_id)?;
                (self.status_owner(&tab_id) == owner).then_some((tab_id, presence))
            }) else {
                continue;
            };
            if presence == PresenceStatus::Online {
                self.change_settings(|s| s.status_expiry.retain(|r| *r != record));
                continue;
            }
            self.activity.status_retry_at = now + EXPIRY_RETRY_MS;
            self.clear_status(tab_id, record);
        }
    }

    fn clear_status(&mut self, tab_id: String, record: StatusExpiryRecord) {
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        self.spawn_task(async move {
            // The tab may have reconnected as somebody else meanwhile.
            let result = match app.tab_cm_by_id(&tab_id) {
                Some(cm) if cm.session_snapshot().unique_id == record.unique_id => {
                    set_status_on(&cm, "", "").await
                }
                _ => Err("not connected".to_owned()),
            };
            let outcome = BridgeAsyncOutcome::StatusSet {
                tab_id,
                status: String::new(),
                change: StatusChange::Expired(record),
                result,
            };
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint);
        });
    }
}

#[cfg(test)]
mod tests {
    use noxa_ui::ServerTabState;

    use super::*;

    const TAB: &str = "t";

    fn bridge() -> ClientUiBridge {
        let host = Arc::new(crate::host::HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(crate::bridge::BridgeConfig::with_host(host));
        bridge.drain_events();
        bridge.ui_state.settings_draft.identity_uid = "me".to_owned();
        bridge.ui_state.servers = vec![ServerTabState {
            tab_id: TAB.to_owned(),
            addr: "a.example:1".to_owned(),
            connected: true,
            members: vec![MemberEntry {
                unique_id: "me".to_owned(),
                is_self: true,
                ..Default::default()
            }],
            ..Default::default()
        }];
        bridge
    }

    fn manual(bridge: &mut ClientUiBridge, status: &str, expires_at: i64) {
        let change = StatusChange::Manual {
            message: "lunch".to_owned(),
            expires_at,
        };
        bridge.outcome_status_set(TAB, status, change, Ok(()));
    }

    fn expired(expires_at: i64) -> StatusChange {
        StatusChange::Expired(StatusExpiryRecord {
            unique_id: "me".to_owned(),
            server: "a.example:1".to_owned(),
            expires_at,
        })
    }

    #[tokio::test]
    async fn a_status_ends_at_its_time_for_the_account_and_server_that_set_it() {
        let mut bridge = bridge();
        manual(&mut bridge, "busy", 5_000);
        assert_eq!(bridge.own_presence(TAB), Some(PresenceStatus::Busy));
        let record = |b: &ClientUiBridge| b.app.get_settings().status_expiry;
        assert_eq!(record(&bridge)[0].expires_at, 5_000);

        bridge.pump_status_expiry(1, 4_999);
        assert_eq!(bridge.activity.status_retry_at, 0, "too early");
        bridge.ui_state.servers[0].addr = "b.example:1".to_owned();
        bridge.pump_status_expiry(1, 5_000);
        assert_eq!(bridge.activity.status_retry_at, 0, "another server");
        bridge.ui_state.servers[0].addr = "a.example:1".to_owned();

        bridge.pump_status_expiry(1, 5_000);
        assert_eq!(bridge.activity.status_retry_at, 1 + EXPIRY_RETRY_MS);
        // It failed: the status and its end stay for the next try.
        let failed = Err("offline".to_owned());
        bridge.outcome_status_set(TAB, "", expired(5_000), failed);
        assert_eq!(record(&bridge).len(), 1);
        assert!(bridge.ui_state.toasts.is_empty());

        bridge.outcome_status_set(TAB, "", expired(5_000), Ok(()));
        assert!(record(&bridge).is_empty());
        assert_eq!(bridge.own_presence(TAB), Some(PresenceStatus::Online));
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn a_new_status_replaces_the_end_of_the_old_one() {
        let mut bridge = bridge();
        manual(&mut bridge, "busy", 5_000);
        // Even one that ends at a time already past is a different status.
        for end in [i64::MAX, 6_000, 0] {
            manual(&mut bridge, "away", end);
            // The answer to the end of the old one comes late.
            bridge.outcome_status_set(TAB, "", expired(5_000), Ok(()));
            assert_eq!(bridge.own_presence(TAB), Some(PresenceStatus::Away));
            let me = bridge.own_member(TAB).unwrap();
            assert_eq!(me.status_message, "lunch");
            let kept = bridge.app.get_settings().status_expiry;
            assert_eq!(kept.len(), usize::from(end > 0));
        }
        manual(&mut bridge, "", 9_000);
        assert!(bridge.app.get_settings().status_expiry.is_empty());
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn the_end_of_the_old_status_waits_for_the_new_one() {
        let mut bridge = bridge();
        manual(&mut bridge, "busy", 5_000);
        bridge.action_set_status("away", String::new(), 0);
        let until = bridge.activity.status_retry_at;
        assert!(until > bridge.cues.now());
        bridge.pump_status_expiry(until - 1, 5_000);
        assert_eq!(bridge.activity.status_retry_at, until, "nothing was sent");
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn the_dialog_shows_the_present_text_and_end() {
        let mut bridge = bridge();
        let open = |bridge: &mut ClientUiBridge| {
            bridge.action_open_status();
            let DialogState::Status(dialog) = bridge.ui_state.dialog.clone() else {
                panic!("no dialog");
            };
            (dialog.message, dialog.expiry)
        };
        manual(&mut bridge, "busy", 5_000);
        let lunch = "lunch".to_owned();
        assert_eq!(
            open(&mut bridge),
            (lunch.clone(), StatusExpiry::Keep(5_000))
        );
        manual(&mut bridge, "busy", 0);
        assert_eq!(open(&mut bridge), (lunch, StatusExpiry::Never));
        manual(&mut bridge, "busy", 5_000);
        bridge.outcome_status_set(TAB, "", expired(5_000), Ok(()));
        assert_eq!(open(&mut bridge), (String::new(), StatusExpiry::Never));
        bridge.shutdown().await;
    }
}
