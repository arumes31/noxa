//! Server snapshot, channel tree, member presence, and member moderation.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use noxa_client::settings::valid_overlay_color;
use noxa_netproto::MemberVoiceSet;
use noxa_ui::{
    ActiveCallState, CenterViewMode, ChannelKind, ChannelTreeItem, ComposerScope,
    ConfirmDialogState, DialogState, MemberEntry, PokeDialog, PresenceStatus, ServerTabState,
    ToastTone, sanitize_display_text,
};
use serde::Deserialize;
use serde_json::Value;

use super::cues::{Notice, display_name};
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::helpers::parse_json_payload;
use super::presence::{JoinEvent, PresenceClient, PresenceSnapshot};
use super::voice_session::Command as VoiceCommand;
use super::{ChatScope, ClientUiBridge, PendingConfirmAction};

pub(super) fn presence_from_str(status: &str) -> PresenceStatus {
    match status.to_ascii_lowercase().as_str() {
        "away" => PresenceStatus::Away,
        "busy" | "dnd" => PresenceStatus::Busy,
        "offline" | "invisible" => PresenceStatus::Offline,
        _ => PresenceStatus::Online,
    }
}

pub(super) fn initials_of(name: &str) -> String {
    let clean = noxa_ui::sanitize_display_text(name);
    let mut out = String::new();
    for word in clean.split_whitespace().take(2) {
        if let Some(ch) = word.chars().next() {
            for upper in ch.to_uppercase() {
                out.push(upper);
            }
        }
    }
    if out.is_empty() { "?".to_owned() } else { out }
}

/// Whether an event about `cid`/`uid` concerns this very client. Another device
/// of the same account shares the unique ID, so the client ID decides if known.
pub(super) fn is_own_client(self_cid: &str, self_uid: &str, cid: &str, uid: &str) -> bool {
    if !self_cid.is_empty() && !cid.is_empty() {
        cid == self_cid
    } else {
        !self_uid.is_empty() && uid == self_uid
    }
}

/// The roster entry of one client; members without a client ID match by account.
pub(super) fn member_index(members: &[MemberEntry], uid: &str, cid: Option<&str>) -> Option<usize> {
    if let Some(cid) = cid
        && let Some(pos) = members.iter().position(|m| m.client_id == cid)
    {
        return Some(pos);
    }
    members
        .iter()
        .position(|m| m.unique_id == uid && (cid.is_none() || m.client_id.is_empty()))
}

/// The part of a role that the member list shows.
#[derive(Deserialize, Default)]
struct SnapRole {
    #[serde(default)]
    name: String,
    #[serde(default)]
    position: i64,
    #[serde(default)]
    color: String,
}

/// Name of the highest role a member has.
fn highest_role_name(roles: &[SnapRole]) -> String {
    roles
        .iter()
        .max_by_key(|r| r.position)
        .map(|r| sanitize_display_text(&r.name))
        .unwrap_or_default()
}

/// Colour of the highest role that has a valid one; the highest role may have none.
fn role_color(roles: &[SnapRole]) -> String {
    roles
        .iter()
        .filter(|r| valid_overlay_color(&r.color))
        .max_by_key(|r| r.position)
        .map(|r| r.color.clone())
        .unwrap_or_default()
}

impl ClientUiBridge {
    pub(super) fn server_event_channel_created(
        &mut self,
        origin_tab_id: Option<&str>,
        data: &Value,
    ) {
        let id = data
            .get("id")
            .or_else(|| data.get("channel_id"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let name = data.get("name").and_then(Value::as_str).unwrap_or("");
        if id > 0
            && !name.is_empty()
            && let Some(idx) = self.resolve_target_tab_idx(origin_tab_id)
        {
            let srv = &mut self.ui_state.servers[idx];
            if let Some(ch) = srv.channels.iter_mut().find(|c| c.id == id) {
                ch.name = sanitize_display_text(name);
                if let Some(topic) = data.get("topic").and_then(Value::as_str) {
                    ch.topic = topic.to_owned();
                }
            } else {
                srv.channels.push(ChannelTreeItem {
                    id,
                    parent_id: data.get("parent_id").and_then(Value::as_i64).unwrap_or(0),
                    name: sanitize_display_text(name),
                    topic: data
                        .get("topic")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    kind: if data.get("text_only").and_then(Value::as_bool) == Some(true) {
                        ChannelKind::Text
                    } else {
                        ChannelKind::Voice
                    },
                    ..Default::default()
                });
            }
        }
    }

    /// The server leaves out fields that are empty, zero or false.
    pub(super) fn server_event_channel_updated(
        &mut self,
        origin_tab_id: Option<&str>,
        data: &Value,
    ) {
        let int = |key: &str| data.get(key).and_then(Value::as_i64).unwrap_or(0);
        let id = int("channel_id");
        let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
            return;
        };
        let channels = &mut self.ui_state.servers[idx].channels;
        let Some(ch) = channels.iter_mut().find(|c| c.id == id) else {
            return;
        };
        if let Some(name) = data
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
        {
            ch.name = sanitize_display_text(name);
        }
        ch.topic = sanitize_display_text(data.get("topic").and_then(Value::as_str).unwrap_or(""));
        ch.recording = data.get("recording").and_then(Value::as_bool) == Some(true);
        ch.user_limit = u32::try_from(int("max_clients")).unwrap_or(0);
        ch.slow_mode_secs = u32::try_from(int("slow_mode_seconds")).unwrap_or(0);
        // shortcut: siblings keep their order until the next snapshot, upgrade
        // when `ChannelTreeItem` carries an order index.
        ch.parent_id = int("parent_id");
    }

    pub(super) fn server_event_channel_deleted(
        &mut self,
        origin_tab_id: Option<&str>,
        data: &Value,
    ) {
        let id = data
            .get("channel_id")
            .or_else(|| data.get("id"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if id > 0
            && let Some(idx) = self.resolve_target_tab_idx(origin_tab_id)
        {
            self.remove_channels(idx, id, data);
        }
    }

    /// Drops a deleted channel with everything below it: its messages, the open
    /// view, and the voice channel of whoever was inside.
    fn remove_channels(&mut self, idx: usize, id: i64, data: &Value) {
        let mut removed: HashSet<i64> = data
            .get("channel_ids")
            .and_then(Value::as_array)
            .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        removed.insert(id);
        let srv = &mut self.ui_state.servers[idx];
        loop {
            let before = removed.len();
            for c in &srv.channels {
                if removed.contains(&c.parent_id) {
                    removed.insert(c.id);
                }
            }
            if removed.len() == before {
                break;
            }
        }
        let tab_id = srv.tab_id.clone();
        srv.channels.retain(|c| {
            let keep = !removed.contains(&c.id);
            if !keep {
                srv.unread_count = srv.unread_count.saturating_sub(c.unread_count);
            }
            keep
        });
        for m in &mut srv.members {
            if removed.contains(&m.voice_channel_id) {
                m.voice_channel_id = 0;
                m.priority_speaker = false;
            }
        }
        let left_voice = removed.contains(&srv.voice_channel_id);
        if left_voice {
            srv.voice_channel_id = 0;
            if srv.active_call.as_ref().is_some_and(|c| !c.is_private_call) {
                srv.active_call = None;
            }
        }
        let committed_call = srv.active_call.clone();
        let lost_view = removed.contains(&srv.active_channel_id);
        if lost_view {
            srv.active_channel_id = if srv.voice_channel_id > 0 {
                srv.voice_channel_id
            } else {
                srv.channels.first().map_or(0, |c| c.id)
            };
            if srv.center_mode != CenterViewMode::DirectMessages {
                srv.reply_to = None;
                srv.editing_msg_id = None;
                srv.active_thread_msg_id = None;
                if !srv.composer_text.trim().is_empty() {
                    srv.send_error = Some(
                        "This channel was deleted. Check where your draft goes before you send it."
                            .to_owned(),
                    );
                }
            }
        }
        let next_channel = srv.active_channel_id;
        let gone = |ch: &i64| removed.contains(ch);
        self.scoped_messages.retain(|(t, scope), _| {
            t != &tab_id || !matches!(scope, ChatScope::Channel(c) if gone(c))
        });
        self.channel_history_loaded
            .retain(|(t, c)| t != &tab_id || !gone(c));
        let news = self.presence_mut(&tab_id).channels_removed(&removed);
        self.announce_presence(&tab_id, news);
        if left_voice {
            self.release_capture_lease_for_tab(&tab_id);
            self.record_committed_voice(&tab_id, 0, committed_call);
            self.sync_voice_controllers();
        }
        if lost_view {
            if idx == self.ui_state.active_server_idx {
                self.refresh_active_server_messages();
            }
            if next_channel > 0 && self.app.connected() {
                self.ensure_channel_history_loaded(&tab_id, next_channel);
            }
        }
        self.sync_unread_tray();
    }

    pub(super) fn server_event_kicked(&mut self, origin_tab_id: Option<&str>, data: &Value) {
        let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or("");
        let flag = |key: &str| data.get(key).and_then(Value::as_bool) == Some(true);
        let (ban, from_server) = (flag("ban"), flag("from_server"));
        let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
            return;
        };
        let tab_id = self.ui_state.servers[idx].tab_id.clone();
        let (self_cid, _) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let target_cid = text("client_id");
        let is_self = !self_cid.is_empty() && target_cid == self_cid;
        let speaker = self
            .cues
            .presence
            .get(&tab_id)
            .and_then(|p| p.clients.get(target_cid).cloned());
        let mut body = match (is_self, ban, from_server) {
            (true, true, _) => "You were banned from the server.",
            (true, _, true) => "You were kicked from the server.",
            (true, ..) => "You were removed from the channel.",
            (_, true, _) => "Client banned",
            _ => "Client kicked",
        }
        .to_owned();
        let reason = sanitize_display_text(text("reason"));
        if !reason.is_empty() {
            body.push_str(&format!(" Reason: {reason}"));
        }
        self.notify(Notice {
            tab_id: &tab_id,
            event: "kick",
            title: if ban { "Banned" } else { "Kicked" },
            body: &body,
            tone: ToastTone::Warn,
            effect: Some(if ban { "ban" } else { "kick" }),
            speech: (!is_self && !ban).then_some(if from_server {
                "user_kicked"
            } else {
                "user_kicked_channel"
            }),
            speech_key: serde_json::json!([
                data.get("client_id"),
                data.get("channel_id"),
                data.get("by_client_id"),
                data.get("reason")
            ])
            .to_string(),
            speaker: speaker.as_ref(),
            silent: is_self,
            ..Default::default()
        });
        if is_self && !self.replaying_tabs.contains(&tab_id) {
            if from_server || ban {
                self.reconnect_disabled_tabs.insert(tab_id.clone());
                self.cancel_tab_reconnect(&tab_id);
            }
            if idx == self.ui_state.active_server_idx {
                self.say(if ban {
                    "banned"
                } else if from_server {
                    "kicked"
                } else {
                    "kicked_channel"
                });
            }
        }
        if self.app.get_settings().sys_kick {
            let reason = if reason.is_empty() {
                String::new()
            } else {
                format!(" ({reason})")
            };
            let who = speaker.as_ref().map_or_else(
                || format!("client {}", sanitize_display_text(target_cid)),
                display_name,
            );
            self.push_system_line(&tab_id, &format!("{who} was kicked{reason}"));
        }
        if is_self {
            let srv = &mut self.ui_state.servers[idx];
            srv.voice_channel_id = 0;
            srv.active_call = None;
            self.release_capture_lease_for_tab(&tab_id);
            self.record_committed_voice(&tab_id, 0, None);
            self.sync_voice_controllers();
        }
    }

    pub(super) fn project_snapshot(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
        where
            D: serde::Deserializer<'de>,
            T: Default + Deserialize<'de>,
        {
            Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
        }

        let obj = parse_json_payload(payload);
        #[derive(Deserialize, Default)]
        struct SnapChannelAccess {
            #[serde(default)]
            restricted: bool,
            #[serde(default = "default_can_connect")]
            can_connect: bool,
            #[serde(default)]
            can_manage_access: bool,
        }
        fn default_can_connect() -> bool {
            true
        }
        #[derive(Deserialize, Default)]
        struct SnapChannel {
            #[serde(default, alias = "ChannelID", alias = "channel_id")]
            id: i64,
            #[serde(default, alias = "ParentID")]
            parent_id: i64,
            #[serde(default, alias = "Name")]
            name: String,
            #[serde(default, alias = "Topic")]
            topic: String,
            #[serde(default, alias = "HasPassword")]
            has_password: bool,
            #[serde(default, alias = "TextOnly")]
            text_only: bool,
            #[serde(default, alias = "Recording")]
            recording: bool,
            #[serde(default, alias = "SystemKind")]
            system_kind: String,
            #[serde(default, alias = "SlowModeSeconds", alias = "slow_mode_secs")]
            slow_mode_seconds: i64,
            #[serde(default)]
            access: Option<SnapChannelAccess>,
            #[serde(default, alias = "MaxClients")]
            max_clients: i64,
            #[serde(default, deserialize_with = "null_default")]
            clients: Vec<SnapClient>,
            #[serde(default, deserialize_with = "null_default")]
            children: Vec<SnapChannel>,
        }
        #[derive(Deserialize, Default)]
        struct SnapClient {
            #[serde(default, deserialize_with = "null_default")]
            roles: Vec<SnapRole>,
            #[serde(default)]
            client_id: String,
            #[serde(default)]
            unique_id: String,
            #[serde(default)]
            nickname: String,
            #[serde(default)]
            channel_id: i64,
            #[serde(default)]
            muted: bool,
            #[serde(default, alias = "SelfMuted")]
            self_muted: bool,
            #[serde(default, alias = "ServerMuted")]
            server_muted: bool,
            #[serde(default)]
            deafened: bool,
            #[serde(default, alias = "SelfDeafened")]
            self_deafened: bool,
            #[serde(default, alias = "ServerDeafened")]
            server_deafened: bool,
            #[serde(default, alias = "VoiceRevision")]
            voice_revision: i64,
            #[serde(default, alias = "is_speaking")]
            speaking: bool,
            #[serde(default)]
            sharing: bool,
            #[serde(default)]
            connecting: bool,
            #[serde(default)]
            status: String,
            #[serde(default)]
            status_message: String,
            #[serde(default)]
            presence_token: String,
            #[serde(default)]
            updating: bool,
            #[serde(default)]
            reconnecting: bool,
            #[serde(default)]
            lost_aloud: bool,
            #[serde(default)]
            on_mobile: bool,
            #[serde(default)]
            priority_speaker: bool,
        }
        impl SnapClient {
            fn presence(&self, channel_id: i64) -> PresenceClient {
                PresenceClient {
                    client_id: self.client_id.clone(),
                    unique_id: self.unique_id.clone(),
                    nickname: self.nickname.clone(),
                    channel_id: if self.channel_id > 0 {
                        self.channel_id
                    } else {
                        channel_id
                    },
                    token: self.presence_token.clone(),
                    updating: self.updating,
                    reconnecting: self.reconnecting,
                    lost_aloud: self.lost_aloud,
                }
            }
        }
        #[derive(Deserialize)]
        struct SnapOwnMove {
            #[serde(default)]
            channel_id: i64,
            #[serde(default)]
            forced: bool,
        }
        fn collect(nodes: &[SnapChannel], out: &mut PresenceSnapshot) {
            for ch in nodes {
                out.has_home_channel |= ch.system_kind == "home";
                out.clients
                    .extend(ch.clients.iter().map(|c| c.presence(ch.id)));
                collect(&ch.children, out);
            }
        }
        #[derive(Deserialize, Default)]
        struct Snap {
            #[serde(default)]
            server_name: String,
            #[serde(default)]
            server_version: String,
            #[serde(default)]
            can_set_invisible: bool,
            #[serde(default, deserialize_with = "null_default")]
            root_channels: Vec<SnapChannel>,
            #[serde(default, deserialize_with = "null_default")]
            unassigned_clients: Vec<SnapClient>,
            #[serde(default)]
            own_channel_move: Option<SnapOwnMove>,
            #[serde(default)]
            own_authority: String,
            #[serde(default, deserialize_with = "null_default")]
            departures: HashMap<String, String>,
            #[serde(default, deserialize_with = "null_default")]
            reconnected: HashSet<String>,
            #[serde(default, deserialize_with = "null_default")]
            returned: HashSet<String>,
        }

        let Ok(snap) = serde_json::from_value::<Snap>(obj) else {
            return;
        };

        let target_idx = if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            if self.closed_tab_ids.contains(tid) {
                return;
            }
            if let Some(pos) = self.ui_state.servers.iter().position(|s| s.tab_id == tid) {
                pos
            } else {
                let label = if !snap.server_name.is_empty() {
                    sanitize_display_text(&snap.server_name)
                } else if !self.ui_state.login.addr.is_empty() {
                    sanitize_display_text(&self.ui_state.login.addr)
                } else {
                    "noXa".to_owned()
                };
                self.ui_state.servers.push(ServerTabState {
                    tab_id: tid.to_owned(),
                    label,
                    addr: self.ui_state.login.addr.clone(),
                    nickname: self.ui_state.login.nickname.clone(),
                    connected: true,
                    ..Default::default()
                });
                self.ui_state.servers.len() - 1
            }
        } else {
            let _ = self.ensure_active_server_mut();
            self.ui_state
                .active_server_idx
                .min(self.ui_state.servers.len() - 1)
        };

        self.ui_state.servers[target_idx].can_set_invisible = snap.can_set_invisible;
        let tab_id = self.ui_state.servers[target_idx].tab_id.clone();
        let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let is_active_tab = target_idx == self.ui_state.active_server_idx;

        let mut flat_channels = Vec::new();
        let mut flat_members = Vec::new();
        let mut client_map: HashMap<String, String> = HashMap::new();
        let mut self_voice_channel = 0i64;
        let mut self_muted = false;
        let mut self_deafened = false;

        #[allow(clippy::too_many_arguments)]
        fn walk(
            nodes: &[SnapChannel],
            depth: u8,
            self_cid: &str,
            self_uid: &str,
            channels: &mut Vec<ChannelTreeItem>,
            members: &mut Vec<MemberEntry>,
            client_map: &mut HashMap<String, String>,
            self_voice_channel: &mut i64,
            self_muted: &mut bool,
            self_deafened: &mut bool,
        ) {
            for ch in nodes {
                let mut is_current_voice = false;
                for m in &ch.clients {
                    let is_self = is_own_client(self_cid, self_uid, &m.client_id, &m.unique_id);
                    let cid_or_uid = if !m.unique_id.is_empty() {
                        m.unique_id.clone()
                    } else {
                        m.client_id.clone()
                    };
                    if !m.client_id.is_empty() && !cid_or_uid.is_empty() {
                        client_map.insert(m.client_id.clone(), cid_or_uid.clone());
                    }
                    if !m.unique_id.is_empty() {
                        client_map.insert(m.unique_id.clone(), cid_or_uid.clone());
                    }
                    let own_muted = m.muted || m.self_muted;
                    let own_deafened = m.deafened || m.self_deafened;
                    let eff_muted = own_muted || m.server_muted;
                    let eff_deafened = own_deafened || m.server_deafened;
                    if is_self {
                        is_current_voice = true;
                        *self_voice_channel = if m.channel_id > 0 {
                            m.channel_id
                        } else {
                            ch.id
                        };
                        // Keep self audio state strictly scoped to the user's own mute/deafen
                        // so server-deafen never pushes `engine.set_deafened(true)` (which would
                        // close the user's microphone; the server already withholds audio).
                        *self_muted = own_muted;
                        *self_deafened = own_deafened;
                    }
                    members.push(MemberEntry {
                        unique_id: cid_or_uid,
                        client_id: m.client_id.clone(),
                        nickname: sanitize_display_text(&m.nickname),
                        avatar_initials: initials_of(&m.nickname),
                        presence: presence_from_str(&m.status),
                        voice_channel_id: if m.channel_id > 0 {
                            m.channel_id
                        } else {
                            ch.id
                        },
                        muted: eff_muted,
                        self_muted: own_muted,
                        server_muted: m.server_muted,
                        deafened: eff_deafened,
                        self_deafened: own_deafened,
                        server_deafened: m.server_deafened,
                        voice_revision: m.voice_revision,
                        speaking: m.speaking,
                        streaming: m.sharing,
                        connecting: m.connecting,
                        is_self,
                        status_message: sanitize_display_text(&m.status_message),
                        updating: m.updating,
                        reconnecting: m.reconnecting,
                        on_mobile: m.on_mobile,
                        priority_speaker: m.priority_speaker,
                        role_name: highest_role_name(&m.roles),
                        role_color_hex: role_color(&m.roles),
                        ..Default::default()
                    });
                }
                let locked = ch.access.as_ref().is_some_and(|a| a.restricted);
                let access_denied = ch.access.as_ref().is_some_and(|a| !a.can_connect);
                channels.push(ChannelTreeItem {
                    id: ch.id,
                    parent_id: ch.parent_id,
                    name: sanitize_display_text(&ch.name),
                    topic: ch.topic.clone(),
                    kind: if ch.text_only {
                        ChannelKind::Text
                    } else {
                        ChannelKind::Voice
                    },
                    depth,
                    locked,
                    password_protected: ch.has_password,
                    recording: ch.recording,
                    user_limit: u32::try_from(ch.max_clients.max(0)).unwrap_or(0),
                    is_current_voice,
                    access_denied,
                    can_manage_access: ch.access.as_ref().is_some_and(|a| a.can_manage_access),
                    slow_mode_secs: u32::try_from(ch.slow_mode_seconds.max(0)).unwrap_or(0),
                    system_kind: ch.system_kind.clone(),
                    ..Default::default()
                });
                walk(
                    &ch.children,
                    depth.saturating_add(1),
                    self_cid,
                    self_uid,
                    channels,
                    members,
                    client_map,
                    self_voice_channel,
                    self_muted,
                    self_deafened,
                );
            }
        }

        walk(
            &snap.root_channels,
            0,
            &self_cid,
            &self_uid,
            &mut flat_channels,
            &mut flat_members,
            &mut client_map,
            &mut self_voice_channel,
            &mut self_muted,
            &mut self_deafened,
        );

        for m in &snap.unassigned_clients {
            let is_self = is_own_client(&self_cid, &self_uid, &m.client_id, &m.unique_id);
            let uid = if !m.unique_id.is_empty() {
                m.unique_id.clone()
            } else {
                m.client_id.clone()
            };
            if !m.client_id.is_empty() && !uid.is_empty() {
                client_map.insert(m.client_id.clone(), uid.clone());
            }
            if !m.unique_id.is_empty() {
                client_map.insert(m.unique_id.clone(), uid.clone());
            }
            let own_muted = m.muted || m.self_muted;
            let own_deafened = m.deafened || m.self_deafened;
            flat_members.push(MemberEntry {
                unique_id: uid,
                client_id: m.client_id.clone(),
                nickname: sanitize_display_text(&m.nickname),
                avatar_initials: initials_of(&m.nickname),
                presence: presence_from_str(&m.status),
                voice_channel_id: 0,
                muted: own_muted || m.server_muted,
                self_muted: own_muted,
                server_muted: m.server_muted,
                deafened: own_deafened || m.server_deafened,
                self_deafened: own_deafened,
                server_deafened: m.server_deafened,
                voice_revision: m.voice_revision,
                speaking: m.speaking,
                streaming: m.sharing,
                connecting: m.connecting,
                is_self,
                status_message: sanitize_display_text(&m.status_message),
                updating: m.updating,
                reconnecting: m.reconnecting,
                on_mobile: m.on_mobile,
                priority_speaker: m.priority_speaker,
                role_name: highest_role_name(&m.roles),
                role_color_hex: role_color(&m.roles),
                ..Default::default()
            });
        }

        fn own_client<'a>(
            nodes: &'a [SnapChannel],
            is_own: &dyn Fn(&SnapClient) -> bool,
        ) -> Option<&'a SnapClient> {
            nodes.iter().find_map(|ch| {
                let mut clients = ch.clients.iter();
                clients
                    .find(|c| is_own(c))
                    .or_else(|| own_client(&ch.children, is_own))
            })
        }
        let is_own =
            |c: &SnapClient| is_own_client(&self_cid, &self_uid, &c.client_id, &c.unique_id);
        let own = own_client(&snap.root_channels, &is_own)
            .or_else(|| snap.unassigned_clients.iter().find(|c| is_own(c)));
        let mut own_roles = snap.own_authority.clone();
        for role in own.map_or(&[][..], |c| &c.roles) {
            own_roles.push_str(&format!("\n{} {}", role.position, role.name));
        }
        let before = self.own_roles.insert(tab_id.clone(), own_roles.clone());
        let roles_changed = before.is_some_and(|before| before != own_roles);

        self.client_id_to_uid.insert(tab_id.clone(), client_map);
        let mut roster = PresenceSnapshot {
            self_id: flat_members
                .iter()
                .find(|m| m.is_self)
                .map_or_else(|| self_cid.clone(), |m| m.client_id.clone()),
            own_move: snap.own_channel_move.map(|m| (m.channel_id, m.forced)),
            departures: snap.departures,
            reconnected: snap.reconnected,
            returned: snap.returned,
            ..Default::default()
        };
        collect(&snap.root_channels, &mut roster);
        roster
            .clients
            .extend(snap.unassigned_clients.iter().map(|c| c.presence(0)));

        let srv = &mut self.ui_state.servers[target_idx];
        srv.connected = true;
        srv.reconnecting = false;
        srv.connection_overlay = None;
        if !snap.server_name.is_empty() {
            srv.label = sanitize_display_text(&snap.server_name);
        }
        if !snap.server_version.is_empty() {
            srv.server_version = sanitize_display_text(&snap.server_version);
        }
        let prev_active_channel = srv.active_channel_id;
        if srv.active_channel_id == 0 {
            srv.active_channel_id = if self_voice_channel > 0 {
                self_voice_channel
            } else {
                flat_channels.first().map_or(0, |c| c.id)
            };
        }
        let active_channel_changed = srv.active_channel_id != prev_active_channel;
        let active_channel_id = srv.active_channel_id;
        for ch in &mut flat_channels {
            if let Some(old) = srv.channels.iter().find(|o| o.id == ch.id) {
                ch.collapsed = old.collapsed;
                ch.unread_count = old.unread_count;
                ch.mention_count = old.mention_count;
            }
        }
        srv.channels = flat_channels;
        // A snapshot taken before a newer moderation change must not undo it.
        for m in &mut flat_members {
            if let Some(old) = srv
                .members
                .iter()
                .find(|o| !m.client_id.is_empty() && o.client_id == m.client_id)
                && old.voice_revision > m.voice_revision
            {
                m.voice_revision = old.voice_revision;
                m.server_muted = old.server_muted;
                m.server_deafened = old.server_deafened;
                m.muted = m.self_muted || m.server_muted;
                m.deafened = m.self_deafened || m.server_deafened;
            }
        }
        srv.members = flat_members;
        srv.voice_channel_id = self_voice_channel;
        // Muting is decided here. A new login starts unmuted on the server
        // until it is told, and must not show that as our state.
        let chosen = self.tab_muted_fallback.get(&tab_id).copied();
        if let Some(chosen) = chosen {
            (self_muted, self_deafened) = chosen;
            if let Some(me) = srv.members.iter_mut().find(|m| m.is_self) {
                (me.self_muted, me.self_deafened) = chosen;
                me.muted = me.self_muted || me.server_muted;
                me.deafened = me.self_deafened || me.server_deafened;
            }
        }
        let mut cleared_channel_call = false;
        if self_voice_channel > 0 {
            let ch_label = srv
                .channels
                .iter()
                .find(|c| c.id == self_voice_channel)
                .map(|c| c.name.clone())
                .unwrap_or_else(|| format!("Channel #{self_voice_channel}"));
            let call = srv.active_call.get_or_insert_with(ActiveCallState::default);
            call.label = ch_label;
            call.mic_muted = self_muted;
            call.deafened = self_deafened;
        } else if srv.active_call.as_ref().is_some_and(|c| !c.is_private_call) {
            srv.active_call = None;
            cleared_channel_call = true;
        }
        let committed_call = srv.active_call.clone();
        self.tab_muted_fallback
            .insert(tab_id.clone(), (self_muted, self_deafened));
        if chosen.is_none() && (self_muted || self_deafened) {
            self.voice.send(VoiceCommand::Audio {
                tab: tab_id.clone(),
                muted: self_muted,
                deafened: self_deafened,
            });
        }
        if cleared_channel_call {
            self.release_capture_lease_for_tab(&tab_id);
        }
        self.record_committed_voice(&tab_id, self_voice_channel, committed_call);
        if active_channel_changed && is_active_tab {
            self.refresh_active_server_messages();
        }
        if is_active_tab
            && self.ui_state.login.rules_prompt.is_none()
            && self.ui_state.login.tofu_prompt.is_none()
        {
            self.ui_state.show_login = false;
        }
        self.sync_voice_controllers();
        let now = self.cues.now();
        let news = self.presence_mut(&tab_id).snapshot(roster, now);
        self.announce_presence(&tab_id, news);
        self.roster_changed(&tab_id);
        if !tab_id.is_empty() && self.app.connected() {
            if roles_changed {
                self.message_rights_changed(&tab_id);
            }
            if active_channel_id > 0 {
                self.ensure_channel_history_loaded(&tab_id, active_channel_id);
            }
            self.ensure_dm_and_conversations_loaded(&tab_id);
        }
        self.invite_channels_known(&tab_id);
    }

    pub(super) fn project_channel_joined(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let channel_id = obj.get("channel_id").and_then(Value::as_i64).unwrap_or(0);
        let target_idx = if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            let Some(pos) = self.ui_state.servers.iter().position(|s| s.tab_id == tid) else {
                return;
            };
            pos
        } else {
            let _ = self.ensure_active_server_mut();
            self.ui_state
                .active_server_idx
                .min(self.ui_state.servers.len() - 1)
        };
        let is_active_tab = target_idx == self.ui_state.active_server_idx;
        let (tab_id, committed_call, active_changed) = {
            let srv = &mut self.ui_state.servers[target_idx];
            let prev_active = srv.active_channel_id;
            if channel_id > 0 {
                srv.active_channel_id = channel_id;
                srv.voice_channel_id = channel_id;
                let mut label = format!("Channel #{channel_id}");
                for ch in &mut srv.channels {
                    ch.is_current_voice = ch.id == channel_id;
                    if ch.id == channel_id {
                        label = ch.name.clone();
                    }
                }
                let call = srv.active_call.get_or_insert_with(ActiveCallState::default);
                call.label = label;
            } else {
                srv.voice_channel_id = 0;
                srv.active_call = None;
                for ch in &mut srv.channels {
                    ch.is_current_voice = false;
                }
            }
            (
                srv.tab_id.clone(),
                srv.active_call.clone(),
                srv.active_channel_id != prev_active,
            )
        };
        if channel_id == 0 {
            self.release_capture_lease_for_tab(&tab_id);
        }
        self.record_committed_voice(&tab_id, channel_id, committed_call);
        if active_changed && is_active_tab {
            self.refresh_active_server_messages();
        }
        if channel_id > 0 && !tab_id.is_empty() && self.app.connected() {
            self.ensure_channel_history_loaded(&tab_id, channel_id);
        }
        self.sync_voice_controllers();
        let (self_cid, _) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let now = self.cues.now();
        let news = self
            .presence_mut(&tab_id)
            .moved(&self_cid, channel_id, "", "", true, now);
        self.announce_presence(&tab_id, news);
    }

    pub(super) fn project_user_joined(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let raw_uid = obj
            .get("unique_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let raw_cid = obj
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let Some(uid) = raw_uid.or(raw_cid).map(str::to_owned) else {
            return;
        };
        let target_idx = if let Some(tid) = origin_tab_id.filter(|s| !s.is_empty()) {
            let Some(pos) = self.ui_state.servers.iter().position(|s| s.tab_id == tid) else {
                return;
            };
            pos
        } else {
            let _ = self.ensure_active_server_mut();
            self.ui_state
                .active_server_idx
                .min(self.ui_state.servers.len() - 1)
        };
        let tab_id = self.ui_state.servers[target_idx].tab_id.clone();
        {
            let map = self.client_id_to_uid.entry(tab_id.clone()).or_default();
            if let Some(cid) = raw_cid {
                map.insert(cid.to_owned(), uid.clone());
            }
            if let Some(u) = raw_uid {
                map.insert(u.to_owned(), uid.clone());
            }
        }
        let nickname =
            sanitize_display_text(obj.get("nickname").and_then(Value::as_str).unwrap_or(&uid));
        let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let is_self = is_own_client(&self_cid, &self_uid, raw_cid.unwrap_or_default(), &uid);
        let flag = |key: &str| obj.get(key).and_then(Value::as_bool) == Some(true);
        let given_channel = obj.get("channel_id").and_then(Value::as_i64);
        let client_id = raw_cid.unwrap_or(&uid).to_owned();
        let arrival = JoinEvent {
            client: PresenceClient {
                client_id: client_id.clone(),
                unique_id: uid.clone(),
                nickname: nickname.clone(),
                channel_id: given_channel.unwrap_or(0),
                token: obj
                    .get("presence_token")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                ..Default::default()
            },
            has_channel: given_channel.is_some(),
            reconnected: flag("reconnected"),
            returned: flag("returned"),
            resumed: flag("resumed"),
            is_self,
            name: &nickname,
        };
        let now = self.cues.now();
        let presence = self.presence_mut(&tab_id);
        let news = presence.joined(arrival, now);
        // The server omits the channel of a member that keeps its place.
        let channel_id = presence.clients.get(&client_id).map_or(0, |c| c.channel_id);

        let srv = &mut self.ui_state.servers[target_idx];
        if let Some(pos) = member_index(&srv.members, &uid, raw_cid) {
            let m = &mut srv.members[pos];
            if let Some(cid) = raw_cid {
                m.client_id = cid.to_owned();
            }
            m.nickname = nickname;
            m.voice_channel_id = channel_id;
            m.presence = PresenceStatus::Online;
            // Older servers count from zero again when a session resumes.
            m.voice_revision = 0;
        } else {
            let initials = initials_of(&nickname);
            srv.members.push(MemberEntry {
                unique_id: uid,
                client_id: raw_cid.unwrap_or_default().to_owned(),
                nickname,
                avatar_initials: initials,
                presence: PresenceStatus::Online,
                voice_channel_id: channel_id,
                is_self,
                ..Default::default()
            });
        }
        self.sync_voice_controllers();
        self.announce_presence(&tab_id, news);
        self.roster_changed(&tab_id);
    }

    pub(super) fn project_user_left(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
            return;
        };
        let tab_id = self.ui_state.servers[idx].tab_id.clone();
        let raw_uid = obj
            .get("unique_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let raw_cid = obj
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let uid = self.resolve_member_uid(&tab_id, raw_uid, raw_cid);
        if uid.is_empty() {
            return;
        }
        // Other clients of the same account stay listed until they leave too.
        let members = &mut self.ui_state.servers[idx].members;
        members.retain(|m| match raw_cid {
            Some(cid) if !m.client_id.is_empty() => m.client_id != cid,
            _ => m.unique_id != uid,
        });
        let account_left = !members.iter().any(|m| m.unique_id == uid);
        if let Some(map) = self.client_id_to_uid.get_mut(&tab_id) {
            if let Some(cid) = raw_cid {
                map.remove(cid);
            }
            if account_left {
                map.retain(|_, v| v != &uid);
            }
        }
        self.sync_voice_controllers();
        let now = self.cues.now();
        let reason = obj.get("reason").and_then(Value::as_str).unwrap_or("");
        let news = self
            .presence_mut(&tab_id)
            .left(raw_cid.unwrap_or(&uid), reason, now);
        self.announce_presence(&tab_id, news);
        self.member_gone(&tab_id, raw_cid.unwrap_or_default());
    }

    pub(super) fn project_user_moved(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let obj = parse_json_payload(payload);
        let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) else {
            return;
        };
        let tab_id = self.ui_state.servers[idx].tab_id.clone();
        let raw_uid = obj
            .get("unique_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let raw_cid = obj
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let uid = self.resolve_member_uid(&tab_id, raw_uid, raw_cid);
        let channel_id = obj.get("channel_id").and_then(Value::as_i64).unwrap_or(0);
        let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, origin_tab_id);
        let is_self = is_own_client(&self_cid, &self_uid, raw_cid.unwrap_or_default(), &uid);

        let seeded_audio = self
            .tab_muted_fallback
            .get(&tab_id)
            .copied()
            .unwrap_or((false, false));
        let self_moved = {
            let srv = &mut self.ui_state.servers[idx];
            if let Some(pos) = member_index(&srv.members, &uid, raw_cid) {
                let m = &mut srv.members[pos];
                m.voice_channel_id = channel_id;
                // The server forgets it without saying so.
                m.priority_speaker &= channel_id > 0;
            }
            if is_self {
                srv.voice_channel_id = channel_id;
                for ch in &mut srv.channels {
                    ch.is_current_voice = ch.id == channel_id && channel_id > 0;
                }
                if channel_id > 0 {
                    let label = srv
                        .channels
                        .iter()
                        .find(|c| c.id == channel_id)
                        .map(|c| c.name.clone())
                        .unwrap_or_else(|| format!("Channel #{channel_id}"));
                    let call = srv.active_call.get_or_insert_with(|| ActiveCallState {
                        mic_muted: seeded_audio.0,
                        deafened: seeded_audio.1,
                        ..Default::default()
                    });
                    call.label = label;
                } else {
                    srv.active_call = None;
                }
                Some((srv.tab_id.clone(), srv.active_call.clone()))
            } else {
                None
            }
        };
        if let Some((tid, committed_call)) = self_moved {
            self.settle_join(&tid, channel_id);
            if channel_id == 0 {
                self.release_capture_lease_for_tab(&tid);
            }
            self.record_committed_voice(&tid, channel_id, committed_call);
        }
        self.sync_voice_controllers();
        let text = |key: &str| obj.get(key).and_then(Value::as_str).unwrap_or("");
        let now = self.cues.now();
        let news = self.presence_mut(&tab_id).moved(
            raw_cid.unwrap_or(&uid),
            channel_id,
            text("by_client_id"),
            text("presence_token"),
            is_self,
            now,
        );
        self.announce_presence(&tab_id, news);
    }

    pub(super) fn outcome_channel_deleted(
        &mut self,
        tab_id: String,
        new_revision: Option<i64>,
        result: Result<String, String>,
    ) {
        if let Some(rev) = new_revision
            && rev > 0
        {
            self.role_policy_revision.insert(tab_id, rev);
        }
        match result {
            Ok(msg) => self.push_toast("Channels", &msg, ToastTone::Success),
            Err(err) => self.push_toast("Channels", &err, ToastTone::Error),
        }
    }

    pub(super) fn action_select_channel(&mut self, channel_id: i64) {
        let mut selected_tab = String::new();
        if let Some(srv) = self.ui_state.active_server_mut() {
            selected_tab = srv.tab_id.clone();
            srv.active_channel_id = channel_id;
            srv.selected_member_uid = None;
            srv.active_thread_msg_id = None;
            srv.center_mode = CenterViewMode::ChannelChat;
            srv.composer_scope = ComposerScope::Channel;
            if let Some(ch) = srv.channels.iter_mut().find(|c| c.id == channel_id) {
                srv.unread_count = srv.unread_count.saturating_sub(ch.unread_count);
                ch.unread_count = 0;
                ch.mention_count = 0;
            }
        }
        self.refresh_active_server_messages();
        self.clear_channel_toast(&selected_tab, channel_id);
        self.sync_unread_tray();
        if !selected_tab.is_empty() && channel_id > 0 && self.app.connected() {
            // The user asks again, also for a channel that was refused before.
            self.subscriptions_asked
                .remove(&(selected_tab.clone(), channel_id));
            self.ensure_channel_history_loaded(&selected_tab, channel_id);
        }
    }

    pub(super) fn action_toggle_channel_collapse(
        &mut self,
        channel_id: i64,
        already_toggled: bool,
    ) {
        if !already_toggled
            && let Some(srv) = self.ui_state.active_server_mut()
            && let Some(ch) = srv.channels.iter_mut().find(|c| c.id == channel_id)
        {
            ch.collapsed = !ch.collapsed;
        }
    }

    pub(super) fn action_create_channel_prompt(&mut self) {
        self.action_open_channel_editor(noxa_ui::ChannelFormKind::Create, 0);
    }

    pub(super) fn action_toggle_details_panel(&mut self, already_toggled: bool) {
        if !already_toggled && let Some(srv) = self.ui_state.active_server_mut() {
            srv.details_open = !srv.details_open;
        }
    }

    pub(super) fn action_collapse_all_channels(&mut self, collapsed: bool) {
        if let Some(srv) = self.ui_state.active_server_mut() {
            for ch in &mut srv.channels {
                ch.collapsed = collapsed;
            }
        }
    }

    pub(super) fn action_select_member(&mut self, uid: Option<String>) {
        if let Some(srv) = self.ui_state.active_server_mut() {
            srv.selected_member_uid = uid;
            if srv.selected_member_uid.is_some() {
                srv.details_open = true;
            }
        }
    }

    pub(super) fn action_open_poke(&mut self, client_id: String, nickname: String) {
        if let Some(srv) = self.ui_state.active_server()
            && !client_id.is_empty()
        {
            self.ui_state.dialog = DialogState::Poke(PokeDialog {
                tab_id: srv.tab_id.clone(),
                client_id,
                nickname,
                message: String::new(),
            });
        }
    }

    pub(super) fn action_poke_member(&mut self, dialog: PokeDialog) {
        let PokeDialog {
            tab_id,
            client_id,
            nickname,
            message,
        } = dialog;
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let result = app
                .poke_for_tab(&tab_id, &client_id, &message)
                .await
                .map(|_| format!("Poked {nickname}"));
            let outcome = BridgeAsyncOutcome::MutationNotice {
                title: "Poke".to_owned(),
                result,
            };
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint);
        });
    }

    pub(super) fn action_move_member_to_my_channel(&mut self, client_id: String) {
        if let Some((tab_id, ch_id)) = self
            .ui_state
            .active_server()
            .map(|s| (s.tab_id.clone(), s.voice_channel_id))
            && ch_id > 0
            && !client_id.is_empty()
            && self.app.connected()
        {
            let app = Arc::clone(&self.app);
            let tx = self.event_tx.clone();
            let repaint = Arc::clone(&self.repaint_ctx);
            let _ = self.spawn_task(async move {
                let result = app
                    .move_client_for_tab(&tab_id, &client_id, ch_id)
                    .await
                    .map(|_| "Moved user to your channel".to_owned());
                let _ = tx
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::MutationNotice {
                            title: "Move user".to_owned(),
                            result,
                        },
                    ))
                    .await;
                wake_repaint(&repaint);
            });
        }
    }

    pub(super) fn action_toggle_server_mute_member(&mut self, client_id: String, muted: bool) {
        self.request_member_voice_moderation(
            client_id,
            Some(muted),
            None,
            if muted {
                "Server muted user"
            } else {
                "Server unmuted user"
            },
        );
    }

    pub(super) fn action_toggle_server_deafen_member(&mut self, client_id: String, deafened: bool) {
        self.request_member_voice_moderation(
            client_id,
            None,
            Some(deafened),
            if deafened {
                "Server deafened user"
            } else {
                "Server undeafened user"
            },
        );
    }

    fn request_member_voice_moderation(
        &mut self,
        client_id: String,
        muted: Option<bool>,
        deafened: Option<bool>,
        success_msg: &'static str,
    ) {
        if let Some((tab_id, target_ch)) = self.ui_state.active_server().map(|s| {
            let ch = s
                .members
                .iter()
                .find(|m| m.client_id == client_id)
                .map_or(0, |m| m.voice_channel_id);
            (s.tab_id.clone(), ch)
        }) && !client_id.is_empty()
            && self.app.connected()
        {
            let app = Arc::clone(&self.app);
            let tx = self.event_tx.clone();
            let repaint = Arc::clone(&self.repaint_ctx);
            let _ = self.spawn_task(async move {
                let change = MemberVoiceSet {
                    client_id,
                    channel_id: target_ch,
                    muted,
                    deafened,
                };
                let result = app.set_member_voice_for_tab(&tab_id, &change).await;
                let _ = tx
                    .send(BridgeEvent::AsyncOutcome(
                        BridgeAsyncOutcome::MemberVoiceUpdated {
                            tab_id,
                            title: "Voice moderation".to_owned(),
                            success_msg: success_msg.to_owned(),
                            result,
                        },
                    ))
                    .await;
                wake_repaint(&repaint);
            });
        }
    }

    pub(super) fn outcome_member_voice_updated(
        &mut self,
        tab_id: &str,
        title: &str,
        success_msg: &str,
        result: Result<noxa_netproto::MemberVoiceState, String>,
    ) {
        match result {
            Ok(state) => {
                if let Some(srv) = self
                    .ui_state
                    .servers
                    .iter_mut()
                    .find(|s| s.tab_id == tab_id)
                    && let Some(member) = srv
                        .members
                        .iter_mut()
                        .find(|m| m.client_id == state.client_id)
                    && state.revision >= member.voice_revision
                {
                    member.voice_revision = state.revision;
                    member.server_muted = state.muted;
                    member.server_deafened = state.deafened;
                    member.muted = member.self_muted || member.server_muted;
                    member.deafened = member.self_deafened || member.server_deafened;
                }
                self.sync_voice_controllers();
                self.push_toast(title, success_msg, ToastTone::Info);
            }
            Err(err) => {
                self.push_toast(title, &err, ToastTone::Error);
            }
        }
    }

    pub(super) fn action_delete_channel_prompt(&mut self, channel_id: i64, channel_name: String) {
        if let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone())
            && channel_id > 0
        {
            let cid = format!("delete-ch-{channel_id}");
            self.pending_confirm = Some((
                cid.clone(),
                PendingConfirmAction::DeleteChannel {
                    tab_id,
                    channel_id,
                    channel_name: channel_name.clone(),
                },
            ));
            self.ui_state.dialog = DialogState::Confirm(ConfirmDialogState {
                id: cid,
                title: "Delete channel".to_owned(),
                body: format!("Delete channel \"{channel_name}\"? This cannot be undone."),
                confirm_label: "Delete".to_owned(),
                danger: true,
                ..Default::default()
            });
        }
    }

    pub(super) fn resolve_member_uid(
        &self,
        tab_id: &str,
        raw_uid: Option<&str>,
        raw_cid: Option<&str>,
    ) -> String {
        if let Some(u) = raw_uid.filter(|s| !s.is_empty()) {
            return u.to_owned();
        }
        if let Some(c) = raw_cid.filter(|s| !s.is_empty()) {
            if let Some(mapped) = self.client_id_to_uid.get(tab_id).and_then(|map| map.get(c)) {
                return mapped.clone();
            }
            return c.to_owned();
        }
        String::new()
    }
}
