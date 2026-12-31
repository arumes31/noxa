//! Own status: set by the user, by absence, or cleared at a chosen time.

use std::sync::Arc;

use noxa_client::settings::StatusExpiryRecord;
use noxa_ui::{DialogState, OwnStatus, PresenceStatus, StatusDialog, ToastTone};

use super::ClientUiBridge;
use super::channels::presence_from_str;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::current_unix_ms;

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
    Expired,
}

impl ClientUiBridge {
    pub(super) fn action_open_status(&mut self) {
        let status = match self.own_presence() {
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
        self.ui_state.dialog = DialogState::Status(StatusDialog {
            tab_id: self.active_tab_id(),
            status,
            ..Default::default()
        });
    }

    pub(super) fn action_set_status(&mut self, status: &str, message: String, expires_at: i64) {
        let tab_id = self.active_tab_id();
        self.activity.auto_away.remove(&tab_id);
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
        if let Err(err) = result {
            self.activity.auto_away.remove(tab_id);
            // An expired status is tried again by itself.
            if change != StatusChange::Expired {
                self.push_toast("Status", &format!("Status failed: {err}"), ToastTone::Warn);
            }
            return;
        }
        if let Some(me) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
            .and_then(|s| s.members.iter_mut().find(|m| m.is_self))
        {
            me.presence = presence_from_str(status);
        }
        match change {
            StatusChange::Automatic if status == "away" => {
                let minutes = self.app.get_settings().auto_away_minutes;
                self.push_system_line(tab_id, &format!("auto-away after {minutes} min idle"));
            }
            StatusChange::Automatic => {}
            StatusChange::Expired => {
                // A new status with its own end may have been set meanwhile.
                self.change_settings(|s| {
                    let now = current_unix_ms();
                    s.status_expiry.take_if(|r| r.expires_at <= now);
                });
                self.push_system_line(tab_id, "Your status message expired and was cleared.");
            }
            StatusChange::Manual {
                message,
                expires_at,
            } => {
                let expires_at = if status.is_empty() { 0 } else { expires_at };
                let record = (expires_at > 0).then(|| StatusExpiryRecord {
                    unique_id: self.self_ids_for_tab(tab_id, Some(tab_id)).1,
                    server: self.tab_addr(tab_id),
                    expires_at,
                });
                if self.app.get_settings().status_expiry != record {
                    self.change_settings(|s| s.status_expiry.clone_from(&record));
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

    /// Clears a status whose time is over, on the server and for the account
    /// that set it. Other connections leave the record alone until that one is
    /// back in view.
    pub(super) fn pump_status_expiry(&mut self, now: u64, unix_ms: i64) {
        if self.activity.status_retry_at > now {
            return;
        }
        let Some(record) = self.app.get_settings().status_expiry else {
            return;
        };
        let tab_id = self.active_tab_id();
        let Some(presence) = self.own_presence() else {
            return;
        };
        if record.expires_at > unix_ms || record.server != self.tab_addr(&tab_id) {
            return;
        }
        let uid = self.self_ids_for_tab(&tab_id, Some(&tab_id)).1;
        if record.unique_id != uid || presence == PresenceStatus::Online {
            self.change_settings(|s| s.status_expiry = None);
            return;
        }
        self.activity.status_retry_at = now + EXPIRY_RETRY_MS;
        self.send_status(tab_id, "online", String::new(), StatusChange::Expired);
    }
}

#[cfg(test)]
mod tests {
    use noxa_ui::{MemberEntry, ServerTabState};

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

    #[tokio::test]
    async fn a_status_ends_at_its_time_for_the_account_and_server_that_set_it() {
        let mut bridge = bridge();
        manual(&mut bridge, "busy", 5_000);
        assert_eq!(bridge.own_presence(), Some(PresenceStatus::Busy));
        let record = |b: &ClientUiBridge| b.app.get_settings().status_expiry;
        assert_eq!(record(&bridge).unwrap().expires_at, 5_000);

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
        bridge.outcome_status_set(TAB, "", StatusChange::Expired, failed);
        assert!(record(&bridge).is_some());
        assert!(bridge.ui_state.toasts.is_empty());

        bridge.outcome_status_set(TAB, "", StatusChange::Expired, Ok(()));
        assert_eq!(record(&bridge), None);
        assert_eq!(bridge.own_presence(), Some(PresenceStatus::Online));
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn a_new_status_replaces_the_end_of_the_old_one() {
        let mut bridge = bridge();
        manual(&mut bridge, "away", i64::MAX);
        // The answer to an older expiry leaves the new end alone.
        bridge.outcome_status_set(TAB, "", StatusChange::Expired, Ok(()));
        assert!(bridge.app.get_settings().status_expiry.is_some());
        manual(&mut bridge, "", 9_000);
        assert_eq!(bridge.app.get_settings().status_expiry, None);
        bridge.shutdown().await;
    }
}
