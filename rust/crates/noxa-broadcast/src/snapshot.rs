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

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

mod go_time_rfc3339 {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use serde::{Deserialize, Deserializer, Serializer};

    const GO_ZERO_TIME: &str = "0001-01-01T00:00:00Z";

    pub fn serialize<S: Serializer>(
        value: &Option<SystemTime>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let Some(ts) = value else {
            return serializer.serialize_str(GO_ZERO_TIME);
        };
        let (secs, nanos) = match ts.duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i128, d.subsec_nanos()),
            Err(e) => {
                let d = e.duration();
                let s = d.as_secs() as i128;
                let ns = d.subsec_nanos();
                if ns == 0 {
                    (-s, 0)
                } else {
                    (-s - 1, 1_000_000_000 - ns)
                }
            }
        };
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400) as u32;
        let hour = sod / 3600;
        let min = (sod % 3600) / 60;
        let sec = sod % 60;
        let (year, month, day) = civil_from_days(days);
        let formatted = if nanos == 0 {
            format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
        } else {
            let frac = format!("{nanos:09}");
            let trimmed = frac.trim_end_matches('0');
            format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{trimmed}Z")
        };
        serializer.serialize_str(&formatted)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<SystemTime>, D::Error> {
        let opt = Option::<String>::deserialize(deserializer)?;
        let Some(s) = opt else {
            return Ok(None);
        };
        if s.is_empty() || s == GO_ZERO_TIME {
            return Ok(None);
        }
        parse_rfc3339_utc(&s)
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid RFC3339 timestamp: {s}")))
    }

    fn civil_from_days(days_since_epoch: i128) -> (i128, u32, u32) {
        let z = days_since_epoch + 719_468;
        let era = z.div_euclid(146_097);
        let doe = (z - era * 146_097) as u64;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = (yoe as i128) + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = y + i128::from(m <= 2);
        (year, m, d)
    }

    fn days_from_civil(year: i128, month: u32, day: u32) -> i128 {
        let y = year - i128::from(month <= 2);
        let era = y.div_euclid(400);
        let yoe = (y - era * 400) as u64;
        let m = u64::from(month);
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + (doe as i128) - 719_468
    }

    fn parse_rfc3339_utc(s: &str) -> Option<SystemTime> {
        let s = s.strip_suffix('Z')?;
        let (date, time) = s.split_once('T')?;
        let mut dp = date.split('-');
        let year: i128 = dp.next()?.parse().ok()?;
        let month: u32 = dp.next()?.parse().ok()?;
        let day: u32 = dp.next()?.parse().ok()?;
        if dp.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return None;
        }
        let days = days_from_civil(year, month, day);
        if civil_from_days(days) != (year, month, day) {
            return None;
        }
        let (hms, frac) = match time.split_once('.') {
            Some((h, f)) => (h, Some(f)),
            None => (time, None),
        };
        let mut tp = hms.split(':');
        let hour: u64 = tp.next()?.parse().ok()?;
        let min: u64 = tp.next()?.parse().ok()?;
        let sec: u64 = tp.next()?.parse().ok()?;
        if tp.next().is_some() || hour > 23 || min > 59 || sec > 59 {
            return None;
        }
        let nanos: u32 = match frac {
            None => 0,
            Some(f) if f.is_empty() || f.len() > 9 || !f.bytes().all(|b| b.is_ascii_digit()) => {
                return None;
            }
            Some(f) => {
                let mut padded = [b'0'; 9];
                padded[..f.len()].copy_from_slice(f.as_bytes());
                std::str::from_utf8(&padded).ok()?.parse().ok()?
            }
        };
        let total_secs =
            days_from_civil(year, month, day) * 86_400 + i128::from(hour * 3600 + min * 60 + sec);
        if total_secs >= 0 {
            UNIX_EPOCH.checked_add(Duration::new(u64::try_from(total_secs).ok()?, nanos))
        } else {
            let neg = -total_secs;
            if nanos == 0 {
                UNIX_EPOCH.checked_sub(Duration::new(u64::try_from(neg).ok()?, 0))
            } else {
                UNIX_EPOCH.checked_sub(Duration::new(
                    u64::try_from(neg - 1).ok()?,
                    1_000_000_000 - nanos,
                ))
            }
        }
    }
}

/// JSON-serializable subset of [`noxa_state::Client`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    pub is_guest: bool,
    #[serde(skip)]
    pub user_id: i64,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_null_default"
    )]
    pub roles: Vec<RoleAppearance>,
    pub client_id: String,
    pub unique_id: String,
    pub nickname: String,
    pub channel_id: i64,
    pub is_speaking: bool,
    #[serde(default, with = "go_time_rfc3339")]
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
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub children: Vec<ChannelNode>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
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
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "deserialize_null_default"
    )]
    pub role_icons: BTreeMap<i64, String>,
    #[serde(default)]
    pub supports_voice_queue: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_channel_move: Option<OwnChannelMove>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub own_authority: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub can_view_audit_log: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub can_set_invisible: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub root_channels: Vec<ChannelNode>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_null_default"
    )]
    pub unassigned_clients: Vec<ClientInfo>,
    #[serde(default)]
    pub total_clients: usize,
    #[serde(default)]
    pub total_channels: usize,
    #[serde(default, with = "go_time_rfc3339")]
    pub generated_at: Option<SystemTime>,
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "deserialize_null_default"
    )]
    pub departures: BTreeMap<String, String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_null_default"
    )]
    pub reconnected: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_null_default"
    )]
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
