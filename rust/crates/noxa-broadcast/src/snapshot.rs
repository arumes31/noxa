//! Channel-tree snapshot construction and integration event projection.

use std::collections::BTreeMap;
use std::time::SystemTime;

use noxa_state::{Channel, Client, Manager};
use serde::{Deserialize, Serialize};

/// Serializable role appearance matching `authorization.RoleAppearance`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleAppearance {
    pub id: i64,
    pub name: String,
    pub position: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub color: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hoist: bool,
}

impl From<noxa_authorization::RoleAppearance> for RoleAppearance {
    fn from(r: noxa_authorization::RoleAppearance) -> Self {
        Self {
            id: r.id,
            name: r.name,
            position: r.position,
            color: r.color,
            icon: r.icon,
            hoist: r.hoist,
        }
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

/// JSON-serializable subset of [`noxa_state::Client`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    pub is_guest: bool,
    #[serde(skip)]
    pub user_id: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<RoleAppearance>,
    pub client_id: String,
    pub unique_id: String,
    pub nickname: String,
    pub channel_id: i64,
    pub is_speaking: bool,
    #[serde(skip)]
    pub connected_at: Option<SystemTime>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub presence_token: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hand_called: bool,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub hand_raised_order: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub priority_speaker: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub sharing: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub self_muted: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub self_deafened: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub server_muted: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub server_deafened: bool,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub voice_revision: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status_message: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_bot: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub on_mobile: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub media_device: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub updating: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reconnecting: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub lost_aloud: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub connecting: bool,
}

/// Role restrictions on a channel for a specific viewer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelAccess {
    #[serde(default, skip_serializing_if = "is_false")]
    pub can_manage_voice_queue: bool,
    pub restricted: bool,
    pub can_connect: bool,
    pub can_manage_access: bool,
    pub member_count: i64,
    pub guest_count: i64,
}

/// Single channel in a nested [`TreeSnapshot`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelNode {
    #[serde(flatten)]
    pub channel: Channel,
    pub children: Vec<ChannelNode>,
    pub clients: Vec<ClientInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<ChannelAccess>,
}

/// Recipient's most recent channel transition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnChannelMove {
    pub channel_id: i64,
    pub forced: bool,
}

/// Nested view of the channel tree and visible users.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeSnapshot {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub role_icons: BTreeMap<i64, String>,
    pub supports_voice_queue: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_channel_move: Option<OwnChannelMove>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub own_authority: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub can_view_audit_log: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub can_set_invisible: bool,
    pub root_channels: Vec<ChannelNode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unassigned_clients: Vec<ClientInfo>,
    pub total_clients: usize,
    pub total_channels: usize,
    #[serde(skip)]
    pub generated_at: Option<SystemTime>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub departures: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reconnected: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub returned: Vec<String>,
}

/// Current-policy projection for integration transports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IntegrationEvent {
    pub snapshot: Option<TreeSnapshot>,
    pub speaking: Option<IntegrationSpeaking>,
    pub device: Option<IntegrationDevice>,
}

/// Linked-device change visible to administrators.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IntegrationDevice {
    pub action: String,
    pub unique_id: String,
    pub reason: String,
    pub device_id: String,
    pub kind: String,
    pub name: String,
    pub fingerprint: String,
    pub first_device: bool,
    pub approved_by: String,
    pub created_at: i64,
    pub last_seen_at: i64,
    pub revoked_at: i64,
}

/// Speaking delta for integration transports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IntegrationSpeaking {
    pub client_id: String,
    pub channel_id: i64,
    pub speaking: bool,
}

fn client_to_info(c: &Client) -> ClientInfo {
    ClientInfo {
        client_id: c.client_id.clone(),
        user_id: c.user_id,
        is_guest: c.user_id == 0,
        unique_id: c.unique_id.clone(),
        nickname: c.nickname.clone(),
        channel_id: c.channel_id,
        presence_token: c.presence_token.clone(),
        is_speaking: c.is_speaking,
        connected_at: c.connected_at,
        priority_speaker: c.priority_speaker,
        hand_raised_order: c.hand_raised_order,
        hand_called: c.hand_called,
        sharing: c.sharing,
        self_muted: c.self_muted,
        self_deafened: c.self_deafened,
        server_muted: c.server_muted,
        server_deafened: c.server_deafened,
        voice_revision: c.voice_revision,
        status: c.status.clone(),
        status_message: c.status_message.clone(),
        is_bot: c.is_bot,
        on_mobile: c.on_mobile,
        media_device: c.media_device.clone(),
        ..ClientInfo::default()
    }
}

/// Builds a viewer-scoped [`TreeSnapshot`] from `sm` (if present).
#[must_use]
pub fn build_snapshot(
    sm: Option<&Manager>,
    for_admin: bool,
    viewer_unique_id: &str,
) -> TreeSnapshot {
    let mut snap = TreeSnapshot {
        generated_at: Some(SystemTime::now()),
        supports_voice_queue: true,
        ..TreeSnapshot::default()
    };
    let Some(sm) = sm else {
        return snap;
    };

    let channels = sm.channel_tree_ordered();
    let members = sm.list_clients();

    let mut clients_by_channel: BTreeMap<i64, Vec<ClientInfo>> = BTreeMap::new();
    let mut total = 0usize;
    for c in &members {
        if sm.presence_hidden(c) && !for_admin && c.unique_id != viewer_unique_id {
            continue;
        }
        total += 1;
        let info = client_to_info(c);
        if c.channel_id == 0 {
            snap.unassigned_clients.push(info);
        } else {
            clients_by_channel
                .entry(c.channel_id)
                .or_default()
                .push(info);
        }
    }

    // Re-rank raised hands per channel into viewer-relative 1..=N order.
    for list in clients_by_channel.values_mut() {
        let mut raised: Vec<(usize, u64)> = list
            .iter()
            .enumerate()
            .filter(|(_, m)| m.hand_raised_order > 0)
            .map(|(idx, m)| (idx, m.hand_raised_order))
            .collect();
        raised.sort_by_key(|&(_, ord)| ord);
        for (rank, (idx, _)) in raised.into_iter().enumerate() {
            list[idx].hand_raised_order = (rank + 1) as u64;
        }
    }

    // Build parent -> children map preserving ChannelTreeOrdered order.
    let known_ids: BTreeMap<i64, usize> = channels
        .iter()
        .enumerate()
        .map(|(i, ch)| (ch.channel_id, i))
        .collect();
    let mut children_of: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
    let mut roots: Vec<usize> = Vec::new();
    for (idx, ch) in channels.iter().enumerate() {
        if ch.parent_id == 0 || !known_ids.contains_key(&ch.parent_id) {
            roots.push(idx);
        } else {
            children_of.entry(ch.parent_id).or_default().push(idx);
        }
    }

    fn build_node(
        idx: usize,
        channels: &[Channel],
        children_of: &BTreeMap<i64, Vec<usize>>,
        clients_by_channel: &mut BTreeMap<i64, Vec<ClientInfo>>,
    ) -> ChannelNode {
        let mut ch = channels[idx].clone();
        ch.has_password = !ch.password_hash.is_empty();
        let id = ch.channel_id;
        let clients = clients_by_channel.remove(&id).unwrap_or_default();
        let children = children_of
            .get(&id)
            .map(|list| {
                list.iter()
                    .map(|&child_idx| {
                        build_node(child_idx, channels, children_of, clients_by_channel)
                    })
                    .collect()
            })
            .unwrap_or_default();
        ChannelNode {
            channel: ch,
            children,
            clients,
            access: None,
        }
    }

    snap.root_channels = roots
        .into_iter()
        .map(|idx| build_node(idx, &channels, &children_of, &mut clients_by_channel))
        .collect();
    snap.total_channels = channels.len();
    snap.total_clients = total;
    snap
}
