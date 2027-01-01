//! In-memory thread-safe manager for connected clients, active channels,
//! channel membership, explicit subscriptions, speaking states and voice queue:
//! port of `internal/state`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::RwLock;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// Errors returned by [`Manager`] operations, with Go's exact messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    ClientNotFound,
    ChannelNotFound,
    ChannelFull,
    NotInChannel,
    TextChannel,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClientNotFound => f.write_str("client not found"),
            Self::ChannelNotFound => f.write_str("channel not found"),
            Self::ChannelFull => f.write_str("channel is full"),
            Self::NotInChannel => f.write_str("client is not in a channel"),
            Self::TextChannel => f.write_str("text channels have no voice"),
        }
    }
}

impl std::error::Error for Error {}

/// Connected client tracked in memory.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Client {
    #[serde(rename = "ClientID")]
    pub client_id: String,
    #[serde(skip)]
    pub user_id: i64,
    #[serde(rename = "UniqueID")]
    pub unique_id: String,
    #[serde(rename = "Nickname")]
    pub nickname: String,
    #[serde(rename = "ChannelID")]
    pub channel_id: i64,
    #[serde(skip)]
    pub channel_epoch: u64,
    #[serde(skip)]
    pub presence_token: String,
    #[serde(rename = "IsSpeaking")]
    pub is_speaking: bool,
    #[serde(skip)]
    pub last_spoke_at: Option<SystemTime>,
    #[serde(rename = "HandCalled")]
    pub hand_called: bool,
    #[serde(rename = "HandRaisedOrder")]
    pub hand_raised_order: u64,
    #[serde(rename = "PrioritySpeaker")]
    pub priority_speaker: bool,
    #[serde(rename = "Sharing")]
    pub sharing: bool,
    #[serde(rename = "SelfMuted")]
    pub self_muted: bool,
    #[serde(rename = "SelfDeafened")]
    pub self_deafened: bool,
    #[serde(rename = "ServerMuted")]
    pub server_muted: bool,
    #[serde(rename = "ServerDeafened")]
    pub server_deafened: bool,
    #[serde(rename = "VoiceRevision")]
    pub voice_revision: i64,
    #[serde(rename = "Status")]
    pub status: String,
    #[serde(rename = "StatusMessage")]
    pub status_message: String,
    #[serde(rename = "HideLobbyPresence")]
    pub hide_lobby_presence: bool,
    #[serde(skip)]
    pub e2e_public_key: String,
    #[serde(rename = "IsBot")]
    pub is_bot: bool,
    #[serde(rename = "OnMobile")]
    pub on_mobile: bool,
    #[serde(rename = "MediaDevice")]
    pub media_device: String,
    #[serde(skip)]
    pub connected_at: Option<SystemTime>,
    #[serde(rename = "Metadata")]
    pub metadata: Option<BTreeMap<String, String>>,
}

/// Active channel tracked in memory.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    #[serde(rename = "ChannelID")]
    pub channel_id: i64,
    #[serde(rename = "ParentID")]
    pub parent_id: i64,
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Topic")]
    pub topic: String,
    #[serde(rename = "OrderIndex")]
    pub order_index: i64,
    #[serde(rename = "ChannelType")]
    pub channel_type: i64,
    #[serde(rename = "MaxClients")]
    pub max_clients: i64,
    #[serde(rename = "ClientCount")]
    pub client_count: i64,
    #[serde(skip)]
    pub created_at: Option<SystemTime>,
    #[serde(skip)]
    pub password_hash: String,
    #[serde(rename = "HasIcon")]
    pub has_icon: bool,
    #[serde(rename = "HasPassword")]
    pub has_password: bool,
    #[serde(rename = "Recording")]
    pub recording: bool,
    #[serde(rename = "OpusBitrate")]
    pub opus_bitrate: i64,
    #[serde(rename = "OpusFEC")]
    pub opus_fec: bool,
    #[serde(rename = "OpusDTX")]
    pub opus_dtx: bool,
    #[serde(rename = "OpusStereo")]
    pub opus_stereo: bool,
    #[serde(rename = "SlowModeSeconds")]
    pub slow_mode_seconds: i64,
    #[serde(rename = "Description")]
    pub description: String,
    #[serde(rename = "TextOnly")]
    pub text_only: bool,
    #[serde(rename = "SystemKind")]
    pub system_kind: String,
}

/// Mutable, non-derived channel fields patched atomically by [`Manager::update_channel`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChannelUpdate {
    pub parent_id: Option<i64>,
    pub name: Option<String>,
    pub topic: Option<String>,
    pub order_index: Option<i64>,
    pub channel_type: Option<i64>,
    pub max_clients: Option<i64>,
    pub password_hash: Option<String>,
    pub has_icon: Option<bool>,
    pub has_password: Option<bool>,
    pub opus_bitrate: Option<i64>,
    pub opus_fec: Option<bool>,
    pub opus_dtx: Option<bool>,
    pub opus_stereo: Option<bool>,
    pub slow_mode_seconds: Option<i64>,
    pub description: Option<String>,
    pub text_only: Option<bool>,
    pub system_kind: Option<String>,
}

/// Client displaced by atomic channel-subtree removal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovedChannelMember {
    pub client_id: String,
    pub channel_id: i64,
}

/// Result of [`Manager::remove_channels`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoveChannelsResult {
    pub members: Vec<RemovedChannelMember>,
    pub subscriber_ids: Vec<String>,
}

/// Per-packet voice guard view of one session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaState {
    pub channel_id: i64,
    pub server_muted: bool,
    pub server_deafened: bool,
    pub hidden: bool,
}

/// Monitoring snapshot of current counts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub client_count: usize,
    pub channel_count: usize,
    pub speaking_count: usize,
    pub channel_client_counts: BTreeMap<i64, i64>,
}

/// Currently speaking client record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeakingState {
    pub client_id: String,
    pub channel_id: i64,
    pub started_at: SystemTime,
}

/// Produces a 26-character RFC 4648 base32 token with 130 uniform random bits,
/// matching Go's `crypto/rand.Text()` (panics if OS entropy fails).
fn rand_text() -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut src = [0u8; 26];
    getrandom::fill(&mut src).expect("os entropy unavailable");
    src.iter()
        .map(|&b| ALPHABET[usize::from(b & 0x1f)] as char)
        .collect()
}

#[derive(Default)]
struct Inner {
    hand_sequence: u64,
    clients: BTreeMap<String, Client>,
    channels: BTreeMap<i64, Channel>,
    membership: BTreeMap<i64, BTreeSet<String>>,
    speaking: BTreeMap<String, SpeakingState>,
    subs: BTreeMap<String, BTreeSet<i64>>,
    subs_by_channel: BTreeMap<i64, BTreeSet<String>>,
}

impl Inner {
    fn drop_subs(&mut self, client_id: &str) {
        if let Some(channels) = self.subs.remove(client_id) {
            for channel_id in channels {
                if let Some(rev) = self.subs_by_channel.get_mut(&channel_id) {
                    rev.remove(client_id);
                    if rev.is_empty() {
                        self.subs_by_channel.remove(&channel_id);
                    }
                }
            }
        }
    }

    fn stop_speaking(&mut self, client_id: &str) {
        if let Some(c) = self.clients.get_mut(client_id) {
            if c.is_speaking {
                c.last_spoke_at = Some(SystemTime::now());
            }
            c.is_speaking = false;
        }
        self.speaking.remove(client_id);
    }

    fn remove_channel(&mut self, channel_id: i64) {
        if let Some(members) = self.membership.remove(&channel_id) {
            for client_id in members {
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.channel_id = 0;
                    c.channel_epoch = c.channel_epoch.wrapping_add(1);
                    c.presence_token = rand_text();
                    c.hand_raised_order = 0;
                    c.hand_called = false;
                }
            }
        }

        let speakers: Vec<String> = self
            .speaking
            .iter()
            .filter(|(_, ss)| ss.channel_id == channel_id)
            .map(|(cid, _)| cid.clone())
            .collect();
        for cid in speakers {
            self.stop_speaking(&cid);
        }

        if let Some(subscribers) = self.subs_by_channel.remove(&channel_id) {
            for client_id in subscribers {
                if let Some(set) = self.subs.get_mut(&client_id) {
                    set.remove(&channel_id);
                    if set.is_empty() {
                        self.subs.remove(&client_id);
                    }
                }
            }
        }

        self.channels.remove(&channel_id);
        tracing::debug!(channel_id, "state: channel removed");
    }

    fn presence_hidden(&self, c: &Client) -> bool {
        if c.status == "invisible" {
            return true;
        }
        if !c.hide_lobby_presence {
            return false;
        }
        if c.channel_id == 0 {
            return true;
        }
        self.channels
            .get(&c.channel_id)
            .is_some_and(|ch| ch.system_kind == "home")
    }
}

/// Thread-safe in-memory server state manager.
#[derive(Default)]
pub struct Manager {
    inner: RwLock<Inner>,
}

impl Manager {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces a client. Replacing clears previous membership,
    /// speaking state and explicit subscriptions.
    pub fn add_client(&self, client: Client) {
        let client_id = client.client_id.clone();
        let mut inner = self.inner.write().expect("lock");
        if let Some(prev) = inner.clients.get(&client_id) {
            let prev_channel = prev.channel_id;
            if prev_channel != 0 {
                let mut had_map = false;
                if let Some(members) = inner.membership.get_mut(&prev_channel) {
                    had_map = true;
                    members.remove(&client_id);
                    if members.is_empty() {
                        inner.membership.remove(&prev_channel);
                    }
                }
                if had_map
                    && let Some(ch) = inner.channels.get_mut(&prev_channel)
                    && ch.client_count > 0
                {
                    ch.client_count -= 1;
                }
            }
            inner.speaking.remove(&client_id);
            inner.drop_subs(&client_id);
        }
        inner.clients.insert(client_id.clone(), client);
        tracing::debug!(client_id, "state: client added");
    }

    /// Removes a client, clearing membership, speaking state and subscriptions.
    /// Returns the removed client snapshot if present.
    pub fn remove_client(&self, client_id: &str) -> Option<Client> {
        let mut inner = self.inner.write().expect("lock");
        let removed = inner.clients.remove(client_id)?;
        if removed.channel_id != 0 {
            let mut had_map = false;
            if let Some(members) = inner.membership.get_mut(&removed.channel_id) {
                had_map = true;
                members.remove(client_id);
                if members.is_empty() {
                    inner.membership.remove(&removed.channel_id);
                }
            }
            if had_map
                && let Some(ch) = inner.channels.get_mut(&removed.channel_id)
                && ch.client_count > 0
            {
                ch.client_count -= 1;
            }
        }
        inner.speaking.remove(client_id);
        inner.drop_subs(client_id);
        tracing::debug!(client_id, "state: client removed");
        Some(removed)
    }

    #[must_use]
    pub fn get_client(&self, client_id: &str) -> Option<Client> {
        self.inner
            .read()
            .expect("lock")
            .clients
            .get(client_id)
            .cloned()
    }

    /// Attaches an account ID without replacing concurrent channel/audio state.
    pub fn enroll_client(&self, client_id: &str, unique_id: &str, user_id: i64) {
        let mut inner = self.inner.write().expect("lock");
        if let Some(c) = inner.clients.get_mut(client_id)
            && c.unique_id == unique_id
            && c.user_id == 0
            && user_id > 0
        {
            c.user_id = user_id;
        }
    }

    #[must_use]
    pub fn get_client_by_unique_id(&self, unique_id: &str) -> Option<Client> {
        self.inner
            .read()
            .expect("lock")
            .clients
            .values()
            .find(|c| c.unique_id == unique_id)
            .cloned()
    }

    #[must_use]
    pub fn client_count(&self) -> usize {
        self.inner.read().expect("lock").clients.len()
    }

    #[must_use]
    pub fn list_clients(&self) -> Vec<Client> {
        self.inner
            .read()
            .expect("lock")
            .clients
            .values()
            .cloned()
            .collect()
    }

    pub fn add_channel(&self, channel: Channel) {
        let id = channel.channel_id;
        let name = channel.name.clone();
        self.inner
            .write()
            .expect("lock")
            .channels
            .insert(id, channel);
        tracing::debug!(channel_id = id, name, "state: channel added");
    }

    /// Atomically removes channels and all of their membership, speaking and
    /// subscription state.
    pub fn remove_channels(&self, channel_ids: &[i64]) -> RemoveChannelsResult {
        let mut inner = self.inner.write().expect("lock");
        let mut affected_subscribers = BTreeSet::new();
        let mut removed_members = Vec::new();
        for &channel_id in channel_ids {
            if let Some(subs) = inner.subs_by_channel.get(&channel_id) {
                for client_id in subs {
                    affected_subscribers.insert(client_id.clone());
                }
            }
            if let Some(members) = inner.membership.get(&channel_id) {
                for client_id in members {
                    removed_members.push(RemovedChannelMember {
                        client_id: client_id.clone(),
                        channel_id,
                    });
                }
            }
            inner.remove_channel(channel_id);
        }
        removed_members.sort_by(|a, b| {
            a.channel_id
                .cmp(&b.channel_id)
                .then_with(|| a.client_id.cmp(&b.client_id))
        });
        RemoveChannelsResult {
            members: removed_members,
            subscriber_ids: affected_subscribers.into_iter().collect(),
        }
    }

    #[must_use]
    pub fn get_channel(&self, channel_id: i64) -> Option<Channel> {
        self.inner
            .read()
            .expect("lock")
            .channels
            .get(&channel_id)
            .cloned()
    }

    pub fn update_channel(&self, channel_id: i64, update: ChannelUpdate) -> bool {
        let mut inner = self.inner.write().expect("lock");
        let Some(ch) = inner.channels.get_mut(&channel_id) else {
            return false;
        };
        if let Some(v) = update.parent_id {
            ch.parent_id = v;
        }
        if let Some(v) = update.name {
            ch.name = v;
        }
        if let Some(v) = update.topic {
            ch.topic = v;
        }
        if let Some(v) = update.order_index {
            ch.order_index = v;
        }
        if let Some(v) = update.channel_type {
            ch.channel_type = v;
        }
        if let Some(v) = update.max_clients {
            ch.max_clients = v;
        }
        if let Some(v) = update.password_hash {
            ch.password_hash = v;
        }
        if let Some(v) = update.has_icon {
            ch.has_icon = v;
        }
        if let Some(v) = update.has_password {
            ch.has_password = v;
        }
        if let Some(v) = update.opus_bitrate {
            ch.opus_bitrate = v;
        }
        if let Some(v) = update.opus_fec {
            ch.opus_fec = v;
        }
        if let Some(v) = update.opus_dtx {
            ch.opus_dtx = v;
        }
        if let Some(v) = update.opus_stereo {
            ch.opus_stereo = v;
        }
        if let Some(v) = update.slow_mode_seconds {
            ch.slow_mode_seconds = v;
        }
        if let Some(v) = update.description {
            ch.description = v;
        }
        if let Some(v) = update.system_kind {
            ch.system_kind = v;
        }
        if let Some(v) = update.text_only {
            ch.text_only = v;
        }
        true
    }

    pub fn set_channel_has_icon(&self, channel_id: i64, has_icon: bool) -> bool {
        self.update_channel(
            channel_id,
            ChannelUpdate {
                has_icon: Some(has_icon),
                ..ChannelUpdate::default()
            },
        )
    }

    #[must_use]
    pub fn channel_count(&self) -> usize {
        self.inner.read().expect("lock").channels.len()
    }

    #[must_use]
    pub fn list_channels(&self) -> Vec<Channel> {
        self.inner
            .read()
            .expect("lock")
            .channels
            .values()
            .cloned()
            .collect()
    }

    /// Returns all channels in total order: `(parent_id, order_index, channel_id)`.
    #[must_use]
    pub fn channel_tree_ordered(&self) -> Vec<Channel> {
        let mut out = self.list_channels();
        out.sort_by_key(|ch| (ch.parent_id, ch.order_index, ch.channel_id));
        out
    }

    pub fn leave_channel(&self, client_id: &str) -> Result<(), Error> {
        let mut inner = self.inner.write().expect("lock");
        let channel_id = {
            let c = inner.clients.get(client_id).ok_or(Error::ClientNotFound)?;
            if c.channel_id == 0 {
                return Err(Error::NotInChannel);
            }
            c.channel_id
        };
        if let Some(members) = inner.membership.get_mut(&channel_id) {
            members.remove(client_id);
            if members.is_empty() {
                inner.membership.remove(&channel_id);
            }
            if let Some(ch) = inner.channels.get_mut(&channel_id)
                && ch.client_count > 0
            {
                ch.client_count -= 1;
            }
        }
        if inner.speaking.contains_key(client_id) {
            inner.stop_speaking(client_id);
        }
        if let Some(c) = inner.clients.get_mut(client_id) {
            c.channel_id = 0;
            c.channel_epoch = c.channel_epoch.wrapping_add(1);
            c.presence_token = rand_text();
            c.hand_raised_order = 0;
            c.hand_called = false;
        }
        tracing::debug!(client_id, channel_id, "state: client left channel");
        Ok(())
    }

    #[must_use]
    pub fn channel_members(&self, channel_id: i64) -> Vec<Client> {
        let inner = self.inner.read().expect("lock");
        let Some(members) = inner.membership.get(&channel_id) else {
            return Vec::new();
        };
        members
            .iter()
            .filter_map(|id| inner.clients.get(id).cloned())
            .collect()
    }

    pub fn move_client(&self, client_id: &str, target_channel_id: i64) -> Result<(), Error> {
        self.move_client_inner(client_id, target_channel_id, false)
    }

    pub fn move_client_within_capacity(
        &self,
        client_id: &str,
        target_channel_id: i64,
    ) -> Result<(), Error> {
        self.move_client_inner(client_id, target_channel_id, true)
    }

    fn move_client_inner(
        &self,
        client_id: &str,
        target_channel_id: i64,
        enforce_capacity: bool,
    ) -> Result<(), Error> {
        let mut inner = self.inner.write().expect("lock");
        let prev_channel = inner
            .clients
            .get(client_id)
            .ok_or(Error::ClientNotFound)?
            .channel_id;
        let (text_only, is_home, max_clients) = {
            let ch = inner
                .channels
                .get(&target_channel_id)
                .ok_or(Error::ChannelNotFound)?;
            (ch.text_only, ch.system_kind == "home", ch.max_clients)
        };
        if text_only || is_home {
            return Err(Error::TextChannel);
        }
        if prev_channel == target_channel_id {
            return Ok(());
        }
        if enforce_capacity
            && max_clients > 0
            && inner
                .membership
                .get(&target_channel_id)
                .is_some_and(|m| m.len() as i64 >= max_clients)
        {
            return Err(Error::ChannelFull);
        }

        if prev_channel != 0 {
            if let Some(members) = inner.membership.get_mut(&prev_channel) {
                members.remove(client_id);
                if members.is_empty() {
                    inner.membership.remove(&prev_channel);
                }
                if let Some(prev) = inner.channels.get_mut(&prev_channel)
                    && prev.client_count > 0
                {
                    prev.client_count -= 1;
                }
            }
            if inner.speaking.contains_key(client_id) {
                inner.stop_speaking(client_id);
            }
        }

        if let Some(c) = inner.clients.get_mut(client_id) {
            c.channel_id = target_channel_id;
            c.channel_epoch = c.channel_epoch.wrapping_add(1);
            c.presence_token = rand_text();
            c.hand_raised_order = 0;
            c.hand_called = false;
        }
        inner
            .membership
            .entry(target_channel_id)
            .or_default()
            .insert(client_id.to_owned());
        if let Some(ch) = inner.channels.get_mut(&target_channel_id) {
            ch.client_count += 1;
        }
        tracing::debug!(client_id, target_channel_id, "state: client moved");
        Ok(())
    }

    pub fn subscribe(&self, client_id: &str, channel_ids: &[i64]) {
        let mut inner = self.inner.write().expect("lock");
        if !inner.clients.contains_key(client_id) {
            return;
        }
        for &channel_id in channel_ids {
            if !inner.channels.contains_key(&channel_id) {
                continue;
            }
            inner
                .subs
                .entry(client_id.to_owned())
                .or_default()
                .insert(channel_id);
            inner
                .subs_by_channel
                .entry(channel_id)
                .or_default()
                .insert(client_id.to_owned());
        }
    }

    pub fn unsubscribe(&self, client_id: &str, channel_ids: &[i64]) {
        let mut inner = self.inner.write().expect("lock");
        if !inner.subs.contains_key(client_id) {
            return;
        }
        for &channel_id in channel_ids {
            if let Some(set) = inner.subs.get_mut(client_id) {
                set.remove(&channel_id);
            }
            if let Some(rev) = inner.subs_by_channel.get_mut(&channel_id) {
                rev.remove(client_id);
                if rev.is_empty() {
                    inner.subs_by_channel.remove(&channel_id);
                }
            }
        }
        if inner.subs.get(client_id).is_some_and(BTreeSet::is_empty) {
            inner.subs.remove(client_id);
        }
    }

    #[must_use]
    pub fn subscriptions(&self, client_id: &str) -> Vec<i64> {
        let inner = self.inner.read().expect("lock");
        inner
            .subs
            .get(client_id)
            .map(|set| set.iter().copied().collect())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn is_subscribed(&self, client_id: &str, channel_id: i64) -> bool {
        self.inner
            .read()
            .expect("lock")
            .subs
            .get(client_id)
            .is_some_and(|set| set.contains(&channel_id))
    }

    #[must_use]
    pub fn client_channel_state(&self, client_id: &str) -> Option<(i64, String)> {
        let inner = self.inner.read().expect("lock");
        let c = inner.clients.get(client_id)?;
        Some((c.channel_id, c.e2e_public_key.clone()))
    }

    #[must_use]
    pub fn media_state(&self, client_id: &str) -> Option<MediaState> {
        let inner = self.inner.read().expect("lock");
        let c = inner.clients.get(client_id)?;
        Some(MediaState {
            channel_id: c.channel_id,
            server_muted: c.server_muted,
            server_deafened: c.server_deafened,
            hidden: inner.presence_hidden(c),
        })
    }

    #[must_use]
    pub fn channel_subscribers(&self, channel_id: i64) -> Vec<Client> {
        let inner = self.inner.read().expect("lock");
        let Some(rev) = inner.subs_by_channel.get(&channel_id) else {
            return Vec::new();
        };
        rev.iter()
            .filter_map(|id| inner.clients.get(id).cloned())
            .collect()
    }

    pub fn set_speaking(&self, client_id: &str, speaking: bool) {
        let mut inner = self.inner.write().expect("lock");
        let Some(c) = inner.clients.get_mut(client_id) else {
            return;
        };
        if speaking && !c.server_muted && !c.self_muted && !c.self_deafened {
            c.is_speaking = true;
            let channel_id = c.channel_id;
            inner.speaking.insert(
                client_id.to_owned(),
                SpeakingState {
                    client_id: client_id.to_owned(),
                    channel_id,
                    started_at: SystemTime::now(),
                },
            );
            return;
        }
        inner.stop_speaking(client_id);
    }

    pub fn set_priority_speaker(&self, client_id: &str, active: bool) {
        if let Some(c) = self.inner.write().expect("lock").clients.get_mut(client_id) {
            c.priority_speaker = active;
        }
    }

    pub fn set_sharing(&self, client_id: &str, active: bool) {
        if let Some(c) = self.inner.write().expect("lock").clients.get_mut(client_id) {
            c.sharing = active;
        }
    }

    /// Carries the revision of a parked session over to the one that resumes it:
    /// others ignore a mute or deafen with a lower one than they saw.
    pub fn raise_voice_revision(&self, client_id: &str, by: i64) {
        if let Some(c) = self.inner.write().expect("lock").clients.get_mut(client_id) {
            c.voice_revision += by;
        }
    }

    pub fn set_server_voice_state(
        &self,
        client_id: &str,
        muted: Option<bool>,
        deafened: Option<bool>,
    ) -> Result<Client, Error> {
        let mut inner = self.inner.write().expect("lock");
        let server_muted = {
            let c = inner
                .clients
                .get_mut(client_id)
                .ok_or(Error::ClientNotFound)?;
            if let Some(m) = muted {
                c.server_muted = m;
            }
            if let Some(d) = deafened {
                c.server_deafened = d;
            }
            c.voice_revision += 1;
            c.server_muted
        };
        if server_muted {
            inner.stop_speaking(client_id);
        }
        Ok(inner.clients.get(client_id).expect("present").clone())
    }

    pub fn set_media_device(&self, client_id: &str, device: &str) -> bool {
        let mut inner = self.inner.write().expect("lock");
        let Some(c) = inner.clients.get_mut(client_id) else {
            return false;
        };
        if c.media_device == device {
            return false;
        }
        c.media_device = device.to_owned();
        true
    }

    pub fn set_e2e_public_key(&self, client_id: &str, public_key: &str) {
        if let Some(c) = self.inner.write().expect("lock").clients.get_mut(client_id) {
            c.e2e_public_key = public_key.to_owned();
        }
    }

    /// Returns `(changed, ok)`.
    pub fn set_audio_state(&self, client_id: &str, muted: bool, deafened: bool) -> (bool, bool) {
        let mut inner = self.inner.write().expect("lock");
        let (changed, self_muted) = {
            let Some(c) = inner.clients.get_mut(client_id) else {
                return (false, false);
            };
            let muted = muted || deafened;
            let changed = c.self_muted != muted || c.self_deafened != deafened;
            c.self_muted = muted;
            c.self_deafened = deafened;
            (changed, c.self_muted)
        };
        if self_muted {
            inner.stop_speaking(client_id);
        }
        (changed, true)
    }

    pub fn set_nickname(&self, client_id: &str, nickname: &str) -> bool {
        let mut inner = self.inner.write().expect("lock");
        let Some(c) = inner.clients.get_mut(client_id) else {
            return false;
        };
        c.nickname = nickname.to_owned();
        true
    }

    pub fn set_status(&self, client_id: &str, status: &str, message: &str) {
        if let Some(c) = self.inner.write().expect("lock").clients.get_mut(client_id) {
            c.status = status.to_owned();
            c.status_message = message.to_owned();
        }
    }

    #[must_use]
    pub fn presence_hidden(&self, client: &Client) -> bool {
        self.inner.read().expect("lock").presence_hidden(client)
    }

    pub fn set_lobby_privacy(&self, client_id: &str, hidden: bool) {
        if let Some(c) = self.inner.write().expect("lock").clients.get_mut(client_id) {
            c.hide_lobby_presence = hidden;
        }
    }

    #[must_use]
    pub fn stats(&self) -> Stats {
        let inner = self.inner.read().expect("lock");
        Stats {
            client_count: inner.clients.len(),
            channel_count: inner.channels.len(),
            speaking_count: inner.speaking.len(),
            channel_client_counts: inner
                .channels
                .iter()
                .map(|(&id, ch)| (id, ch.client_count))
                .collect(),
        }
    }

    pub fn set_channel_recording(&self, channel_id: i64, active: bool) {
        if let Some(ch) = self
            .inner
            .write()
            .expect("lock")
            .channels
            .get_mut(&channel_id)
        {
            ch.recording = active;
        }
    }

    /// Assigns FIFO hand-raise positions atomically.
    pub fn update_voice_queue(
        &self,
        channel_id: i64,
        client_id: &str,
        action: &str,
    ) -> Result<String, Error> {
        let mut inner = self.inner.write().expect("lock");
        let text_only = {
            let ch = inner
                .channels
                .get(&channel_id)
                .filter(|_| channel_id > 0)
                .ok_or(Error::ChannelNotFound)?;
            ch.text_only
        };
        if text_only {
            return Err(Error::TextChannel);
        }
        if action == "next" || action == "clear" {
            let member_ids: Vec<String> = inner
                .membership
                .get(&channel_id)
                .map(|m| m.iter().cloned().collect())
                .unwrap_or_default();
            if action == "clear" {
                for id in member_ids {
                    if let Some(m) = inner.clients.get_mut(&id)
                        && m.channel_id == channel_id
                    {
                        m.hand_raised_order = 0;
                        m.hand_called = false;
                    }
                }
                return Ok(String::new());
            }
            let mut first: Option<(String, u64)> = None;
            for id in &member_ids {
                if let Some(m) = inner.clients.get(id)
                    && m.channel_id == channel_id
                    && m.hand_raised_order > 0
                    && first
                        .as_ref()
                        .is_none_or(|(_, ord)| m.hand_raised_order < *ord)
                {
                    first = Some((m.client_id.clone(), m.hand_raised_order));
                }
            }
            if let Some((first_id, _)) = first {
                for id in &member_ids {
                    if let Some(m) = inner.clients.get_mut(id)
                        && m.channel_id == channel_id
                    {
                        m.hand_called = false;
                    }
                }
                if let Some(m) = inner.clients.get_mut(&first_id) {
                    m.hand_raised_order = 0;
                    m.hand_called = true;
                }
                return Ok(first_id);
            }
            return Ok(String::new());
        }
        let in_channel = {
            let m = inner.clients.get(client_id).ok_or(Error::ClientNotFound)?;
            m.channel_id == channel_id
        };
        if !in_channel {
            return Err(Error::NotInChannel);
        }
        let next_seq = if action == "raise" {
            let needs_seq = inner
                .clients
                .get(client_id)
                .is_some_and(|m| m.hand_raised_order == 0);
            if needs_seq {
                inner.hand_sequence += 1;
                Some(inner.hand_sequence)
            } else {
                None
            }
        } else {
            None
        };
        let m = inner.clients.get_mut(client_id).expect("present");
        if action == "raise" || action == "lower" {
            m.hand_called = false;
        }
        if let Some(seq) = next_seq {
            m.hand_raised_order = seq;
        } else if action == "lower" {
            m.hand_raised_order = 0;
        }
        Ok(m.client_id.clone())
    }
}
