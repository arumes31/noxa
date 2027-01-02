//! Presence status, pokes, reconnect/update grace tracking, and server info
//! (port of `presence.go`, `presence_reconnect.go`, `role_presence.go`, and
//! `role_metadata.go` server info).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use noxa_authorization::{Capability, RoleEvaluator};
use noxa_broadcast::{ChannelNode, ClientInfo, TreeSnapshot};
use noxa_gocompat_time::Time;
use noxa_netproto::{
    CONTROL_CLOSE_AUTH_TIMEOUT, CONTROL_CLOSE_EOF, CONTROL_CLOSE_KICKED,
    CONTROL_CLOSE_PREAUTH_REJECTED, CONTROL_CLOSE_SHUTDOWN, ControlCloseReason,
    DEPARTURE_CONNECTION_LOST, DEPARTURE_DISCONNECTED, DEPARTURE_RECONNECTING, DEPARTURE_REPLACED,
    DEPARTURE_UPDATING, Frame, MSG_POKE_ACCEPTED, MSG_SERVER_INFO_RESPONSE, MSG_STATUS_SAVED,
    MessageType, Poke, PokeAccepted, ServerInfoQuery, ServerInfoResponse, SetStatus, StatusSaved,
    decode,
};
use noxa_state::Client as StateClient;
use serde::Serialize;

use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND, ERR_CODE_UNAVAILABLE,
    EVENT_USER_LEFT, TcpServer, UserEvent, event_envelope, system_time_to_go,
};
use crate::push_extras::{PUSH_KIND_POKE, PushNotice};
use crate::session_resume::RESUME_GRACE_WINDOW;

/// Broadcast event type for presence status updates.
pub const EVENT_STATUS_CHANGED: &str = "status_changed";

/// Broadcast event type for poke notifications.
pub const EVENT_POKE: &str = "poke";

/// Per `(caller, target)` poke cooldown (3 seconds).
pub const POKE_COOLDOWN: Duration = Duration::from_secs(3);

/// Hard cap on retained caller-to-target poke cooldowns (4096).
pub const MAX_POKE_ENTRIES: usize = 4096;

/// Maximum free-form status or poke message length (200 bytes).
pub const MAX_STATUS_MESSAGE: usize = 200;

/// Retention window for departure reasons carried in snapshots (30 seconds).
pub const PRESENCE_DEPARTURE_WINDOW: Duration = Duration::from_secs(30);

/// Retention window for lost-connection reconnect cues (2 minutes).
pub const PRESENCE_RECONNECT_WINDOW: Duration = Duration::from_secs(120);

/// Hard cap on each map in [`PresenceTracker`].
pub const PRESENCE_TRACKER_MAX: usize = 1024;

/// Inactivity threshold after which an older session of the same device is
/// treated as stale/replaced rather than a parallel tab (25 seconds).
pub const PRESENCE_STALE_AFTER: Duration = Duration::from_secs(25);

/// How long an updating or resumable-lost session keeps its place in snapshots.
pub const PRESENCE_UPDATE_WINDOW: Duration = RESUME_GRACE_WINDOW;

/// Reports whether `status` is a valid presence value (after lowercase+trim).
#[must_use]
pub fn is_valid_status(status: &str) -> bool {
    matches!(status, "" | "online" | "away" | "busy" | "invisible")
}

// --- PokeTracker (presence.go) ---

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct PokeExpiry {
    at: Time,
    key: String,
}

#[derive(Debug, Default)]
struct PokeTrackerInner {
    entries: HashMap<String, Time>,
    expiry: BinaryHeap<Reverse<PokeExpiry>>,
}

/// Bounded O(log n) min-heap cooldown tracker for `(caller, target)` pokes.
#[derive(Debug, Default)]
pub struct PokeTracker {
    inner: Mutex<PokeTrackerInner>,
}

impl PokeTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Admits `key` at `now` when outside cooldown and within capacity.
    pub fn allow(&self, key: &str, now: Time) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(Reverse(head)) = inner.expiry.peek() {
            if head.at <= now {
                let expired = inner.expiry.pop().expect("checked peek").0;
                if inner.entries.get(&expired.key) == Some(&expired.at) {
                    inner.entries.remove(&expired.key);
                }
            } else {
                break;
            }
        }
        if inner.entries.contains_key(key) || inner.entries.len() >= MAX_POKE_ENTRIES {
            return false;
        }
        let expires_at = now.add(POKE_COOLDOWN.as_nanos() as i64);
        inner.entries.insert(key.to_owned(), expires_at);
        inner.expiry.push(Reverse(PokeExpiry {
            at: expires_at,
            key: key.to_owned(),
        }));
        true
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// --- PresenceTracker (presence_reconnect.go) ---

#[derive(Debug, Clone)]
struct PresenceUpdating {
    ghost: ClientInfo,
    hidden: bool,
    at: Time,
}

#[derive(Debug, Clone)]
struct PresenceDeparture {
    reason: String,
    channel_id: i64,
    hidden: bool,
    at: Time,
}

#[derive(Debug, Default)]
struct PresenceInner {
    departures: BTreeMap<String, PresenceDeparture>,
    lost: BTreeMap<String, Time>,
    reconnected: BTreeMap<String, Time>,
    updating: BTreeMap<String, PresenceUpdating>,
    returned: BTreeMap<String, Time>,
}

/// Tracks recent departures, reconnects, and update/reconnect grace ghosts.
#[derive(Debug, Default)]
pub struct PresenceTracker {
    inner: Mutex<PresenceInner>,
}

impl PresenceTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records why a session left.
    pub fn note_departure(
        &self,
        client_id: &str,
        key: &str,
        reason: &str,
        channel_id: i64,
        hidden: bool,
        now: Time,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_locked(&mut inner, now);
        inner.reconnected.remove(client_id);
        if !key.is_empty() {
            match reason {
                DEPARTURE_CONNECTION_LOST => {
                    set_bounded(&mut inner.lost, key, now);
                }
                "" | DEPARTURE_UPDATING | DEPARTURE_RECONNECTING => {
                    inner.lost.remove(key);
                }
                _ => {}
            }
        }
        let final_reason = if reason.is_empty() {
            DEPARTURE_DISCONNECTED
        } else {
            reason
        };
        if final_reason != DEPARTURE_UPDATING && final_reason != DEPARTURE_RECONNECTING {
            Self::add_departure_locked(
                &mut inner,
                client_id,
                PresenceDeparture {
                    reason: final_reason.to_string(),
                    channel_id,
                    hidden,
                    at: now,
                },
            );
        }
    }

    fn add_departure_locked(
        inner: &mut PresenceInner,
        client_id: &str,
        departure: PresenceDeparture,
    ) {
        if !inner.departures.contains_key(client_id)
            && inner.departures.len() >= PRESENCE_TRACKER_MAX
            && let Some(first) = inner.departures.keys().next().cloned()
        {
            inner.departures.remove(&first);
        }
        inner.departures.insert(client_id.to_owned(), departure);
    }

    /// Keeps the place of a member restarting for an update or awaiting resume.
    pub fn note_updating(
        &self,
        key: &str,
        mut ghost: ClientInfo,
        reason: &str,
        hidden: bool,
        now: Time,
    ) {
        if key.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_locked(&mut inner, now);
        if !inner.updating.contains_key(key)
            && inner.updating.len() >= PRESENCE_TRACKER_MAX
            && let Some(first) = inner.updating.keys().next().cloned()
        {
            inner.updating.remove(&first);
        }
        ghost.updating = reason == DEPARTURE_UPDATING;
        ghost.reconnecting = reason == DEPARTURE_RECONNECTING;
        ghost.connecting = true;
        inner.updating.insert(
            key.to_owned(),
            PresenceUpdating {
                ghost,
                hidden,
                at: now,
            },
        );
    }

    /// Reports whether a new session is the quiet return of a member that was updating.
    pub fn note_return(&self, client_id: &str, key: &str, now: Time) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_locked(&mut inner, now);
        if key.is_empty() {
            return false;
        }
        let Some(kept) = inner.updating.get(key) else {
            return false;
        };
        if now.sub(kept.at) > PRESENCE_UPDATE_WINDOW.as_nanos() as i64 {
            return false;
        }
        let kept = inner.updating.remove(key).expect("checked");
        Self::add_departure_locked(
            &mut inner,
            &kept.ghost.client_id,
            PresenceDeparture {
                reason: DEPARTURE_REPLACED.to_string(),
                channel_id: kept.ghost.channel_id,
                hidden: kept.hidden,
                at: now,
            },
        );
        set_bounded(&mut inner.returned, client_id, now);
        true
    }

    /// Expires a kept place whose window elapsed. Returns `(expired, hidden)`.
    pub fn expire_updating(&self, key: &str, client_id: &str, at: Time) -> (bool, bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matches = inner
            .updating
            .get(key)
            .is_some_and(|kept| kept.ghost.client_id == client_id && kept.at == at);
        if !matches {
            return (false, false);
        }
        let kept = inner.updating.remove(key).expect("checked");
        Self::add_departure_locked(
            &mut inner,
            client_id,
            PresenceDeparture {
                reason: DEPARTURE_DISCONNECTED.to_string(),
                channel_id: kept.ghost.channel_id,
                hidden: kept.hidden,
                at: at.add(PRESENCE_UPDATE_WINDOW.as_nanos() as i64),
            },
        );
        (true, kept.hidden)
    }

    /// Removes any kept place for a session that resumed under the same client ID.
    pub fn drop_kept(&self, key: &str, client_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner
            .updating
            .get(key)
            .is_some_and(|kept| kept.ghost.client_id == client_id)
        {
            inner.updating.remove(key);
        }
        inner
            .updating
            .retain(|_, kept| kept.ghost.client_id != client_id);
        inner.departures.remove(client_id);
    }

    /// Reports whether a new session is a reconnect (lost recently or overlapping stale session).
    pub fn note_join(&self, client_id: &str, key: &str, overlapping: bool, now: Time) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_locked(&mut inner, now);
        let lost = if key.is_empty() {
            false
        } else {
            inner.lost.remove(key).is_some()
        };
        if !lost && !overlapping {
            return false;
        }
        set_bounded(&mut inner.reconnected, client_id, now);
        true
    }

    /// Decorates `snapshot` with visible departures, reconnected/returned cues,
    /// and kept places of members still updating/reconnecting.
    pub fn decorate(
        &self,
        snapshot: &mut TreeSnapshot,
        visible: impl Fn(i64) -> bool,
        recipient_key: &str,
        show_connection_info: bool,
        recipient_unique_id: &str,
        now: Time,
    ) {
        let mut present = HashSet::new();
        collect_present(&snapshot.root_channels, &mut present);
        for member in &snapshot.unassigned_clients {
            present.insert(member.client_id.clone());
        }

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_locked(&mut inner, now);

        let update_nanos = PRESENCE_UPDATE_WINDOW.as_nanos() as i64;
        for (key, kept) in &inner.updating {
            if key == recipient_key
                || kept.hidden
                || present.contains(&kept.ghost.client_id)
                || !visible(kept.ghost.channel_id)
            {
                continue;
            }
            if now.sub(kept.at) > update_nanos {
                snapshot.departures.insert(
                    kept.ghost.client_id.clone(),
                    DEPARTURE_DISCONNECTED.to_string(),
                );
                continue;
            }
            let mut ghost = kept.ghost.clone();
            if !show_connection_info && ghost.unique_id != recipient_unique_id {
                ghost.connected_at = None;
            }
            let ghost_id = ghost.client_id.clone();
            if ghost.channel_id <= 0 {
                snapshot.unassigned_clients.push(ghost);
                present.insert(ghost_id);
            } else if let Some(node) =
                find_channel_node_mut(&mut snapshot.root_channels, ghost.channel_id)
            {
                node.clients.push(ghost);
                present.insert(ghost_id);
            }
        }

        for (id, dep) in &inner.departures {
            if dep.hidden || present.contains(id) || !visible(dep.channel_id) {
                continue;
            }
            snapshot.departures.insert(id.clone(), dep.reason.clone());
        }
        for id in inner.reconnected.keys() {
            if present.contains(id) {
                snapshot.reconnected.push(id.clone());
            }
        }
        for id in inner.returned.keys() {
            if present.contains(id) {
                snapshot.returned.push(id.clone());
            }
        }
        snapshot.reconnected.sort();
        snapshot.returned.sort();
    }

    fn prune_locked(inner: &mut PresenceInner, now: Time) {
        let dep_nanos = PRESENCE_DEPARTURE_WINDOW.as_nanos() as i64;
        let recon_nanos = PRESENCE_RECONNECT_WINDOW.as_nanos() as i64;
        let max_update_nanos = (2 * PRESENCE_UPDATE_WINDOW).as_nanos() as i64;
        inner.departures.retain(|_, d| now.sub(d.at) <= dep_nanos);
        inner.lost.retain(|_, &mut at| now.sub(at) <= recon_nanos);
        inner
            .reconnected
            .retain(|_, &mut at| now.sub(at) <= recon_nanos);
        inner
            .returned
            .retain(|_, &mut at| now.sub(at) <= recon_nanos);
        inner
            .updating
            .retain(|_, kept| now.sub(kept.at) <= max_update_nanos);
    }
}

fn collect_present(nodes: &[ChannelNode], present: &mut HashSet<String>) {
    for node in nodes {
        for member in &node.clients {
            present.insert(member.client_id.clone());
        }
        collect_present(&node.children, present);
    }
}

fn find_channel_node_mut(nodes: &mut [ChannelNode], channel_id: i64) -> Option<&mut ChannelNode> {
    for node in nodes {
        if node.channel.channel_id == channel_id {
            return Some(node);
        }
        if let Some(found) = find_channel_node_mut(&mut node.children, channel_id) {
            return Some(found);
        }
    }
    None
}

fn set_bounded(map: &mut BTreeMap<String, Time>, key: &str, now: Time) {
    if !map.contains_key(key)
        && map.len() >= PRESENCE_TRACKER_MAX
        && let Some(first) = map.keys().next().cloned()
    {
        map.remove(&first);
    }
    map.insert(key.to_owned(), now);
}

/// Classifies why an authenticated session ended (`departureReason` in
/// `presence_reconnect.go`).
#[must_use]
pub fn classify_departure_reason(
    replaced: bool,
    said_goodbye: bool,
    updating: bool,
    announces_goodbye: bool,
    read_close: Option<ControlCloseReason>,
    close_cause: Option<ControlCloseReason>,
) -> &'static str {
    if replaced {
        return DEPARTURE_REPLACED;
    }
    if said_goodbye {
        return if updating { DEPARTURE_UPDATING } else { "" };
    }
    let reason = close_cause.or(read_close);
    match reason {
        None => "",
        Some(r)
            if r == CONTROL_CLOSE_KICKED
                || r == CONTROL_CLOSE_SHUTDOWN
                || r == CONTROL_CLOSE_PREAUTH_REJECTED
                || r == CONTROL_CLOSE_AUTH_TIMEOUT =>
        {
            ""
        }
        Some(r) if r == CONTROL_CLOSE_EOF => {
            if announces_goodbye {
                DEPARTURE_CONNECTION_LOST
            } else {
                ""
            }
        }
        Some(_) => DEPARTURE_CONNECTION_LOST,
    }
}

/// Builds the display-only ghost copy of a departed member that keeps its
/// place while updating/reconnecting (`updatingGhost` in `presence_reconnect.go`).
#[must_use]
pub fn updating_ghost(member: &StateClient) -> ClientInfo {
    ClientInfo {
        client_id: member.client_id.clone(),
        user_id: member.user_id,
        is_guest: member.user_id == 0,
        unique_id: member.unique_id.clone(),
        nickname: member.nickname.clone(),
        channel_id: member.channel_id,
        connected_at: member.connected_at,
        status: member.status.clone(),
        status_message: member.status_message.clone(),
        is_bot: member.is_bot,
        on_mobile: member.on_mobile,
        ..Default::default()
    }
}

#[derive(Debug, Serialize)]
struct StatusEvent {
    client_id: String,
    status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    message: String,
}

#[derive(Debug, Serialize)]
struct PokeEvent {
    from_client_id: String,
    from_nickname: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    message: String,
}

impl TcpServer {
    /// Marks older, silent sessions of the same device as replaced by `client`.
    pub fn mark_replaced_sessions(&self, client: &Client, now: SystemTime) -> bool {
        let (key, device_bound) = client.presence_session_key();
        if !device_bound {
            return false;
        }
        let others = self.all_clients();
        let mut found = false;
        for other in others {
            if other.id() == client.id() {
                continue;
            }
            let (other_key, bound) = other.presence_session_key();
            if bound
                && other_key == key
                && now
                    .duration_since(other.last_activity())
                    .unwrap_or(Duration::ZERO)
                    > PRESENCE_STALE_AFTER
            {
                other.mark_replaced();
                found = true;
            }
        }
        found
    }

    /// Expires a kept place whose resume/update window elapsed.
    pub async fn expire_updating_departure(
        &self,
        key: &str,
        client_id: &str,
        unique_id: &str,
        nickname: &str,
        at: Time,
    ) {
        self.resume.expire(client_id, at);
        let (expired, hidden) = self.presence.expire_updating(key, client_id, at);
        if !expired {
            return;
        }
        if hidden {
            self.broadcast_to_admins(
                EVENT_USER_LEFT,
                &UserEvent {
                    client_id: client_id.to_string(),
                    ..Default::default()
                },
                unique_id,
                None,
            );
        } else {
            self.broadcast_user_event(
                EVENT_USER_LEFT,
                &UserEvent {
                    client_id: client_id.to_string(),
                    unique_id: unique_id.to_string(),
                    nickname: nickname.to_string(),
                    ..Default::default()
                },
            );
        }
    }

    /// Handles `MsgSetStatus`.
    pub async fn handle_set_status(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<SetStatus>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed set_status: {err}"),
                    )
                    .await;
            }
        };
        if msg.privacy_only && msg.hide_lobby_presence.is_none() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "missing lobby privacy preference",
                )
                .await;
        }
        let mut status = msg.status.trim().to_ascii_lowercase();
        if !is_valid_status(&status) {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid status (want online|away|busy|invisible)",
                )
                .await;
        }
        if status == "online" {
            status.clear();
        }
        if msg.message.len() > MAX_STATUS_MESSAGE {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "status message too long",
                )
                .await;
        }
        let Some(sm) = self.deps.state.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "state backend unavailable",
                )
                .await;
        };
        let evaluator = match self.require_role_session(client) {
            Ok(e) => e,
            Err(err) => return self.send_role_error(client, origin, err).await,
        };
        let _meta = self.role_metadata_mu.lock().await;
        let _action = client.lock_role_action().await;
        if status == "invisible"
            && !evaluator
                .evaluate(client.user_id(), 0, &Capability::ADMINISTRATOR)
                .allowed
        {
            return self
                .send_role_error(client, origin, noxa_authorization::Error::RoleForbidden)
                .await;
        }
        let cid = client.id();
        let previous = sm.get_client(&cid);
        let final_message;
        if msg.privacy_only {
            let Some(prev) = previous.as_ref() else {
                return self
                    .send_metadata_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "session presence unavailable",
                    )
                    .await;
            };
            status = prev.status.clone();
            final_message = prev.status_message.clone();
        } else {
            final_message = msg.message.clone();
            sm.set_status(&cid, &status, &final_message);
        }
        if let Some(hide) = msg.hide_lobby_presence {
            sm.set_lobby_privacy(&cid, hide);
        }
        let Some(current) = sm.get_client(&cid) else {
            return self
                .send_metadata_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "session presence unavailable",
                )
                .await;
        };
        if current.status != status || current.status_message != final_message {
            return self
                .send_metadata_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "session presence unavailable",
                )
                .await;
        }
        let unchanged = previous.as_ref().is_some_and(|prev| {
            prev.status == current.status
                && prev.status_message == current.status_message
                && prev.hide_lobby_presence == current.hide_lobby_presence
        });
        if !unchanged {
            if let Some(ext) = self.deps.extension_dispatcher.as_ref() {
                ext.on_presence_changed(self, &cid);
            }
            self.broadcast_event(
                EVENT_STATUS_CHANGED,
                &StatusEvent {
                    client_id: cid.clone(),
                    status: status.clone(),
                    message: final_message.clone(),
                },
            );
        }
        if msg.ack_requested {
            let lobby_privacy = msg.hide_lobby_presence.map(|_| current.hide_lobby_presence);
            return self
                .write_metadata_reply(
                    client,
                    MSG_STATUS_SAVED,
                    &StatusSaved {
                        client_id: cid,
                        status,
                        message: final_message,
                        hide_lobby_presence: lobby_privacy,
                    },
                )
                .await;
        }
        Ok(())
    }

    /// Checks whether `sender` may see `target_id` for a social/presence action.
    #[must_use]
    pub fn role_poke_target_visible(
        &self,
        evaluator: &RoleEvaluator,
        sender: &Client,
        target_id: &str,
    ) -> bool {
        let Some(sm) = self.deps.state.as_ref() else {
            return false;
        };
        let Some(target) = sm.get_client(target_id) else {
            return false;
        };
        target_id == sender.id()
            || (evaluator
                .evaluate(
                    sender.user_id(),
                    target.channel_id,
                    &Capability::VIEW_CHANNEL,
                )
                .allowed
                && (!sm.presence_hidden(&target)
                    || evaluator
                        .evaluate(sender.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                        .allowed))
    }

    /// Handles `MsgPoke`.
    pub async fn handle_poke(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<Poke>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed poke: {err}"),
                    )
                    .await;
            }
        };
        if self.deps.broadcast.is_none() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "broadcast backend unavailable",
                )
                .await;
        }
        if msg.message.len() > MAX_STATUS_MESSAGE {
            return self
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "poke message too long")
                .await;
        }
        let evaluator = match self.require_role_access(client, 0, &Capability::POKE_MEMBERS) {
            Ok(e) => e,
            Err(err) => return self.send_role_error(client, origin, err).await,
        };
        let _meta = self.role_metadata_mu.lock().await;
        let Some(target) = self.client_by_id(&msg.client_id) else {
            return self
                .send_metadata_error_for(
                    client,
                    origin,
                    ERR_CODE_NOT_FOUND,
                    "target client not found",
                )
                .await;
        };
        if !target.is_authed() || !self.role_poke_target_visible(&evaluator, client, &target.id()) {
            return self
                .send_metadata_error_for(
                    client,
                    origin,
                    ERR_CODE_NOT_FOUND,
                    "target client not found",
                )
                .await;
        }
        let key = format!("{}\u{2192}{}", client.id(), target.id());
        if !self.pokes.allow(&key, system_time_to_go(SystemTime::now())) {
            return self
                .send_metadata_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "poke cooldown: wait before poking this client again",
                )
                .await;
        }
        let Ok(payload) = event_envelope(
            EVENT_POKE,
            &PokeEvent {
                from_client_id: client.id(),
                from_nickname: client.nickname(),
                message: msg.message.clone(),
            },
        ) else {
            return self
                .send_metadata_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "encoding poke failed",
                )
                .await;
        };
        if let Some(bc) = self.deps.broadcast.as_ref()
            && bc.broadcast_to_client(&target.id(), &payload).is_err()
        {
            return self
                .send_metadata_error_for(client, origin, ERR_CODE_NOT_FOUND, "target unreachable")
                .await;
        }
        // An installed web client sleeps: its page never shows the event.
        if target.is_web_transport() {
            self.push_notify(
                target.unique_id(),
                PushNotice {
                    kind: PUSH_KIND_POKE.to_string(),
                    tag: format!("poke:{}", client.unique_id()),
                    from: client.nickname(),
                    ..Default::default()
                },
            );
        }
        tracing::debug!(from = %client.id(), to = %target.id(), "poke relayed");
        if msg.ack_requested {
            return self
                .write_metadata_reply(
                    client,
                    MSG_POKE_ACCEPTED,
                    &PokeAccepted {
                        client_id: target.id(),
                    },
                )
                .await;
        }
        Ok(())
    }

    /// Handles `MsgServerInfoQuery`.
    pub async fn handle_server_info_query(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        if let Err(err) = decode::<ServerInfoQuery>(Some(frame)) {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed server_info_query: {err}"),
                )
                .await;
        }
        let evaluator = match self.require_role_session(client) {
            Ok(e) => e,
            Err(err) => return self.send_role_error(client, origin, err).await,
        };
        let settings = self
            .fetch_server_info_settings(&evaluator, client.user_id())
            .await;
        let _meta = self.role_metadata_mu.lock().await;
        let evaluator = match self.require_role_session(client) {
            Ok(e) => e,
            Err(err) => return self.send_role_error(client, origin, err).await,
        };
        let resp = self.build_role_server_info_locked(
            &evaluator,
            client.user_id(),
            &client.unique_id(),
            settings,
        );
        self.write_metadata_reply(client, MSG_SERVER_INFO_RESPONSE, &resp)
            .await
    }

    pub(crate) async fn fetch_server_info_settings(
        &self,
        evaluator: &RoleEvaluator,
        actor_id: i64,
    ) -> (Option<String>, Option<String>) {
        let public_motd = self
            .cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .server_info_motd;
        let server_name = self
            .server_setting_plain("server_name")
            .await
            .filter(|n| !n.is_empty());
        let motd = if public_motd
            && evaluator
                .evaluate(actor_id, 0, &Capability::VIEW_CHANNEL)
                .allowed
        {
            self.server_setting_plain("motd").await
        } else {
            None
        };
        (server_name, motd)
    }

    pub(crate) fn build_role_server_info_locked(
        &self,
        evaluator: &RoleEvaluator,
        actor_id: i64,
        actor_uid: &str,
        settings: (Option<String>, Option<String>),
    ) -> ServerInfoResponse {
        let (server_name, max_clients, chat_max_bytes) = {
            let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
            (
                cfg.server_name.clone(),
                cfg.max_clients,
                cfg.chat_max_length,
            )
        };
        let mut resp = ServerInfoResponse {
            name: settings.0.unwrap_or(server_name),
            version: self.server_short_version(),
            platform: format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH),
            max_clients,
            chat_max_bytes,
            motd: settings.1.unwrap_or_default(),
            ..Default::default()
        };
        if let Some(sm) = self.deps.state.as_ref() {
            if let Some(voice) = self.deps.voice.as_ref() {
                let echo_id = voice.echo_channel();
                if echo_id > 0
                    && sm.get_channel(echo_id).is_some()
                    && evaluator
                        .evaluate(actor_id, echo_id, &Capability::VIEW_CHANNEL)
                        .allowed
                {
                    resp.echo_channel_id = echo_id;
                    resp.echo_private = true;
                }
            }
            let snapshot = self.build_role_snapshot(evaluator, actor_id, actor_uid);
            resp.clients_online = snapshot.total_clients as i64;
            resp.channels_online = snapshot.total_channels as i64;
        }
        resp.uptime_seconds = self.started_at.elapsed().as_secs() as i64;
        if evaluator
            .evaluate(actor_id, 0, &Capability::VIEW_CONNECTION_INFO)
            .allowed
        {
            resp.overview = self.server_overview(SystemTime::now());
        }
        resp
    }

    /// Builds a role-filtered `ServerInfoResponse`.
    pub async fn build_role_server_info(
        &self,
        evaluator: &RoleEvaluator,
        actor_id: i64,
        actor_uid: &str,
    ) -> ServerInfoResponse {
        let settings = self.fetch_server_info_settings(evaluator, actor_id).await;
        let _meta = self.role_metadata_mu.lock().await;
        self.build_role_server_info_locked(evaluator, actor_id, actor_uid, settings)
    }
}
