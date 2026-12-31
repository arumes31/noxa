//! What other people do: pokes, typing, receipts, status, names, avatars,
//! announcements, whispers, and the chat log's system lines.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use noxa_client::{AUTO_AWAY_SENTINEL, Settings};
use noxa_client_win32::local_offset_minutes;
use noxa_netproto::DEVICE_EVENT_LINKED;
use noxa_ui::{
    ChatMessageItem, ComposerScope, DeliveryReceipt, E2eeBadgeState, PokeEntry, PresenceStatus,
    ToastTone, sanitize_display_text,
};
use serde_json::Value;

use super::channels::{initials_of, member_index, presence_from_str};
use super::chat::current_view_scope;
use super::cues::{Notice, NoticeClass, match_keyword};
use super::events::{
    BridgeAsyncOutcome, BridgeEvent, LOCAL_MSG_ID_SEQ_MASK, LOCAL_RATCHET_MSG_ID_BASE, wake_repaint,
};
use super::files::extract_file_attachments;
use super::helpers::{current_unix_ms, format_unix_ms_timestamp, parse_json_payload, shorten_uid};
use super::{ChatScope, ClientUiBridge};

const TYPING_TTL_MS: u64 = 4500;
const TYPING_DEBOUNCE_MS: u64 = 300;
const TYPING_PING_MS: u64 = 2000;
const TYPING_IDLE_MS: u64 = 3000;
const OFFLINE_BATCH_MS: u64 = 700;
/// Loading pictures nobody sees only costs traffic; `true` once a view draws them.
const AVATARS_DRAWN: bool = false;
pub(super) const RECEIPT_RETRY_MS: u64 = 5000;
const JOIN_LEAVE_WINDOW_MS: u64 = 60_000;
const JOIN_LEAVE_NAMES: usize = 20;
const MAX_SYSTEM_LINES: usize = 200;
const PREVIEW_CHARS: usize = 80;
pub(super) const MAX_REMEMBERED: usize = 512;
const NICK_HISTORY: usize = 8;
const SAVE_DELAY_MS: u64 = 2000;

/// `ch:<id>` or `dm:<uid or group>` inside one tab.
type TypingKey = (String, String);

#[derive(Default)]
struct TypingOut {
    scope: Option<(String, ChatScope)>,
    text: String,
    send_at: Option<u64>,
    idle_at: Option<u64>,
    /// Scope and time of the last ping.
    sent: Option<((String, ChatScope), u64)>,
}

impl TypingOut {
    /// Follows the composer; `true` when the server should be told now.
    fn step(&mut self, scope: Option<(String, ChatScope)>, text: &str, now: u64) -> bool {
        if self.scope != scope {
            // Another conversation's draft appears without anyone typing.
            self.scope = scope;
            text.clone_into(&mut self.text);
            self.send_at = None;
            return false;
        }
        if self.text != text {
            text.clone_into(&mut self.text);
            if text.trim().is_empty() {
                (self.send_at, self.idle_at, self.sent) = (None, None, None);
                return false;
            }
            self.send_at.get_or_insert(now + TYPING_DEBOUNCE_MS);
            self.idle_at = Some(now + TYPING_IDLE_MS);
        }
        if self.idle_at.is_some_and(|at| at <= now) {
            (self.idle_at, self.sent) = (None, None);
        }
        if self.send_at.is_none_or(|at| at > now) {
            return false;
        }
        self.send_at = None;
        let Some(scope) = self.scope.clone() else {
            return false;
        };
        let due = self
            .sent
            .as_ref()
            .is_none_or(|(s, at)| *s != scope || now - at >= TYPING_PING_MS);
        if due {
            self.sent = Some((scope, now));
        }
        due
    }
}

struct JoinLeaveLine {
    verb: &'static str,
    names: Vec<String>,
    more: usize,
    at: u64,
    message_id: u64,
}

#[derive(Default)]
struct ReadQueue {
    ids: VecDeque<String>,
    in_flight: bool,
    retry_at: u64,
}

struct OfflineBatch {
    count: u32,
    name: String,
    due: u64,
}

/// Own read position in a private group.
#[derive(Default)]
pub(super) struct GroupRead {
    /// Newest position the server accepted.
    pub(super) accepted: i64,
    pub(super) in_flight: bool,
    pub(super) retry_at: u64,
}

#[derive(Default)]
pub(super) struct Activity {
    typing: HashMap<TypingKey, BTreeMap<String, (String, u64)>>,
    typing_out: TypingOut,
    reads: HashMap<(String, String), ReadQueue>,
    /// Own direct messages by the ID receipts refer to.
    own_dms: HashMap<(String, String), u64>,
    offline: HashMap<(String, String), OfflineBatch>,
    join_leave: HashMap<String, JoinLeaveLine>,
    whispering: HashSet<(String, String)>,
    pub(super) last_whisperer: Option<(String, String)>,
    pub(super) seen_group_news: VecDeque<(String, String, i64)>,
    pub(super) caught_up: HashMap<(String, String), i64>,
    pub(super) group_reads: HashMap<(String, String), GroupRead>,
    avatars_asked: HashSet<(String, String)>,
    pub(super) discussions_in_flight: HashSet<(String, i64)>,
    last_input: u64,
    idle_handled: bool,
    auto_away: HashSet<String>,
    nick_history_due: Option<u64>,
}

impl Activity {
    /// Drops what belongs to a connection of `tab_id`.
    fn end_session(&mut self, tab_id: &str) {
        self.typing.retain(|(t, _), _| t != tab_id);
        self.whispering.retain(|(t, _)| t != tab_id);
        self.avatars_asked.retain(|(t, _)| t != tab_id);
        self.auto_away.remove(tab_id);
        // A request of the ended connection must not hold back the next one.
        for ((t, _), read) in &mut self.group_reads {
            if t == tab_id {
                (read.in_flight, read.retry_at) = (false, 0);
            }
        }
    }

    /// Drops the summary of waiting messages of a person who is now blocked.
    pub(super) fn forget_offline_of(&mut self, uid: &str) {
        self.offline.retain(|(_, dm), _| dm != uid);
    }

    pub(super) fn forget_tab(&mut self, tab_id: &str) {
        self.end_session(tab_id);
        self.reads.retain(|(t, _), _| t != tab_id);
        self.own_dms.retain(|(t, _), _| t != tab_id);
        self.offline.retain(|(t, _), _| t != tab_id);
        self.join_leave.remove(tab_id);
        self.seen_group_news.retain(|(t, ..)| t != tab_id);
        self.caught_up.retain(|(t, _), _| t != tab_id);
        self.group_reads.retain(|(t, _), _| t != tab_id);
        if self
            .last_whisperer
            .as_ref()
            .is_some_and(|(t, _)| t == tab_id)
        {
            self.last_whisperer = None;
        }
    }
}

/// Whether idling for `idle_ms` should set the user away.
fn auto_away_due(settings: &Settings, idle_ms: u64) -> bool {
    u64::try_from(settings.auto_away_minutes)
        .is_ok_and(|minutes| minutes > 0 && idle_ms >= minutes * 60_000)
}

/// Short plain text of a message for notifications: files show their name.
pub(super) fn preview_line(text: &str) -> String {
    let (clean, files) = extract_file_attachments(text);
    let line = files
        .iter()
        .map(|f| format!("📎 {}", f.file_name))
        .chain((!clean.is_empty()).then_some(clean.clone()))
        .collect::<Vec<_>>()
        .join(" ");
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    line.chars().take(PREVIEW_CHARS).collect()
}

pub(super) fn lists_user(data: &Value, key: &str, uid: &str) -> bool {
    !uid.is_empty()
        && data
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|list| list.iter().any(|v| v.as_str() == Some(uid)))
}

/// The hash the settings file stores for a dismissed announcement.
fn announcement_hash(text: &str) -> String {
    let hash = text.encode_utf16().fold(5381u32, |h, unit| {
        h.wrapping_mul(33).wrapping_add(u32::from(unit))
    });
    format!("{hash:x}")
}

pub(super) fn str_of<'a>(data: &'a Value, key: &str) -> &'a str {
    data.get(key).and_then(Value::as_str).unwrap_or("")
}

pub(super) fn int_of(data: &Value, key: &str) -> i64 {
    data.get(key).and_then(Value::as_i64).unwrap_or(0)
}

impl ClientUiBridge {
    pub(super) fn member_name(&self, tab_id: &str, client_id: &str, uid: &str) -> Option<String> {
        let srv = self.ui_state.servers.iter().find(|s| s.tab_id == tab_id)?;
        let pos = member_index(
            &srv.members,
            uid,
            (!client_id.is_empty()).then_some(client_id),
        )?;
        Some(srv.members[pos].nickname.clone()).filter(|n| !n.is_empty())
    }

    fn is_self_event(&self, tab_id: &str, data: &Value) -> bool {
        let (cid, uid) = self.self_ids_for_tab(tab_id, Some(tab_id));
        (!cid.is_empty() && str_of(data, "client_id") == cid)
            || (!uid.is_empty() && str_of(data, "unique_id") == uid)
    }

    pub(super) fn is_conversation_muted(&self, id: &str) -> bool {
        self.app
            .get_settings()
            .muted_conversations
            .iter()
            .any(|m| m == id)
    }

    /// Whether the user is looking at the direct conversation `dm_id` right now.
    pub(super) fn is_reading_dm(&self, tab_id: &str, dm_id: &str) -> bool {
        self.is_window_focused()
            && self.ui_state.active_server().is_some_and(|s| {
                s.tab_id == tab_id
                    && matches!(current_view_scope(s), Some(ChatScope::Dm(id)) if id == dm_id)
            })
    }

    // --- System lines ------------------------------------------------------

    /// Adds a line the server or client reports to the open channel's log.
    pub(super) fn push_system_line(&mut self, tab_id: &str, text: &str) -> u64 {
        let channel_id = self
            .ui_state
            .servers
            .iter()
            .find(|s| s.tab_id == tab_id)
            .map_or(0, |s| s.active_channel_id);
        self.push_system_line_in(tab_id, ChatScope::Channel(channel_id), text)
    }

    fn push_system_line_in(&mut self, tab_id: &str, scope: ChatScope, text: &str) -> u64 {
        let Some(idx) = self.resolve_target_tab_idx(Some(tab_id)) else {
            return 0;
        };
        if self.replaying_tabs.contains(tab_id) {
            return 0;
        }
        let seq = self
            .next_local_ratchet_msg_id
            .fetch_add(1, Ordering::Relaxed);
        let id = LOCAL_RATCHET_MSG_ID_BASE | (seq & LOCAL_MSG_ID_SEQ_MASK);
        let now = current_unix_ms();
        let item = ChatMessageItem {
            id,
            timestamp: format_unix_ms_timestamp(now),
            sent_at_ms: now,
            text: sanitize_display_text(text),
            is_system: true,
            ..Default::default()
        };
        let srv = &mut self.ui_state.servers[idx];
        if current_view_scope(srv).as_ref() == Some(&scope) {
            srv.messages.push(item.clone());
        }
        let log = self
            .scoped_messages
            .entry((tab_id.to_owned(), scope))
            .or_default();
        log.push(item);
        if log.iter().filter(|m| m.is_system).count() > MAX_SYSTEM_LINES
            && let Some(oldest) = log.iter().position(|m| m.is_system)
        {
            log.remove(oldest);
        }
        id
    }

    /// Joins and leaves of the whole server; a burst shares one line.
    pub(super) fn log_join_leave(&mut self, tab_id: &str, name: &str, verb: &'static str) {
        if !self.app.get_settings().sys_join_leave {
            return;
        }
        let now = self.cues.now();
        if let Some(line) = self.activity.join_leave.get_mut(tab_id)
            && line.verb == verb
            && now - line.at < JOIN_LEAVE_WINDOW_MS
        {
            if line.names.len() < JOIN_LEAVE_NAMES {
                line.names.push(name.to_owned());
            } else {
                line.more += 1;
            }
            line.at = now;
            let more = if line.more > 0 {
                format!(" +{}", line.more)
            } else {
                String::new()
            };
            let text = sanitize_display_text(&format!("{}{more} {verb}", line.names.join(", ")));
            let id = line.message_id;
            let mut found = false;
            self.mutate_tab_message(tab_id, ChatScope::is_channel, id, |m| {
                m.text.clone_from(&text);
                found = true;
            });
            if found {
                return;
            }
        }
        let message_id = self.push_system_line(tab_id, &format!("{name} {verb}"));
        self.activity.join_leave.insert(
            tab_id.to_owned(),
            JoinLeaveLine {
                verb,
                names: vec![name.to_owned()],
                more: 0,
                at: now,
                message_id,
            },
        );
    }

    // --- Session -------------------------------------------------------------

    pub(super) fn session_started(&mut self, tab_id: &str) {
        if let Ok(motd) = self.app.motd_for_tab(tab_id)
            && !motd.trim().is_empty()
        {
            self.push_system_line(tab_id, &format!("server notice — {motd}"));
        }
    }

    pub(super) fn session_ended(&mut self, tab_id: &str) {
        self.activity.end_session(tab_id);
    }

    pub(super) fn member_gone(&mut self, tab_id: &str, client_id: &str) {
        self.activity
            .whispering
            .remove(&(tab_id.to_owned(), client_id.to_owned()));
        self.roster_changed(tab_id);
    }

    /// Loads avatars of new members and notes new names of contacts.
    pub(super) fn roster_changed(&mut self, tab_id: &str) {
        let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
        else {
            return;
        };
        let present: HashSet<String> = srv
            .members
            .iter()
            .map(|m| m.unique_id.clone())
            .filter(|uid| !uid.is_empty())
            .collect();
        srv.avatars.retain(|uid, _| present.contains(uid));
        self.activity
            .avatars_asked
            .retain(|(t, uid)| t != tab_id || present.contains(uid));
        let missing = present
            .into_iter()
            .filter(|uid| {
                !self
                    .activity
                    .avatars_asked
                    .contains(&(tab_id.to_owned(), uid.clone()))
            })
            .collect();
        self.load_avatars(tab_id, missing);
        if self
            .contact_names(&self.app.get_settings())
            .next()
            .is_some()
        {
            let due = self.cues.now() + SAVE_DELAY_MS;
            self.activity.nick_history_due.get_or_insert(due);
        }
    }

    /// Contacts online under a name their history does not end with.
    fn contact_names<'a>(
        &'a self,
        settings: &'a Settings,
    ) -> impl Iterator<Item = (String, String)> + 'a {
        settings.contacts.iter().filter_map(|c| {
            let srv = self.ui_state.active_server()?;
            let member = srv.members.iter().find(|m| m.unique_id == c.unique_id)?;
            (!member.nickname.is_empty() && c.nick_history.last() != Some(&member.nickname))
                .then(|| (c.unique_id.clone(), member.nickname.clone()))
        })
    }

    fn save_contact_names(&mut self) {
        let names: Vec<_> = self.contact_names(&self.app.get_settings()).collect();
        if names.is_empty() {
            return;
        }
        self.change_settings(|s| {
            for (uid, name) in &names {
                if let Some(c) = s.contacts.iter_mut().find(|c| c.unique_id == *uid) {
                    c.nick_history.push(name.clone());
                    let extra = c.nick_history.len().saturating_sub(NICK_HISTORY);
                    c.nick_history.drain(..extra);
                }
            }
        });
    }

    fn load_avatars(&mut self, tab_id: &str, uids: Vec<String>) {
        let connected = self
            .app
            .tab_cm_by_id(tab_id)
            .is_some_and(|cm| cm.connected());
        if !AVATARS_DRAWN || uids.is_empty() || !connected {
            return;
        }
        let asked = uids.clone();
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let tab = tab_id.to_owned();
        // One after the other, so a large server is not flooded.
        let spawned = self.spawn_task(async move {
            for uid in uids {
                let result = app.get_avatar_for_tab(&tab, &uid).await;
                let image = result
                    .ok()
                    .and_then(|a| BASE64_STD.decode(a.data_base64).ok())
                    .filter(|bytes| !bytes.is_empty());
                let Some(image) = image else { continue };
                let outcome = BridgeAsyncOutcome::AvatarLoaded {
                    tab_id: tab.clone(),
                    unique_id: uid,
                    image,
                };
                let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
                wake_repaint(&repaint);
            }
        });
        if spawned {
            self.activity
                .avatars_asked
                .extend(asked.into_iter().map(|uid| (tab_id.to_owned(), uid)));
        }
    }

    pub(super) fn outcome_avatar_loaded(&mut self, tab_id: &str, uid: String, image: Vec<u8>) {
        if let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
            && srv.members.iter().any(|m| m.unique_id == uid)
        {
            srv.avatars.insert(uid, image.into());
        }
    }

    pub(super) fn server_event_avatar_changed(&mut self, tab_id: Option<&str>, data: &Value) {
        let uid = str_of(data, "unique_id");
        if let Some(idx) = self.resolve_target_tab_idx(tab_id)
            && !uid.is_empty()
        {
            let srv = &mut self.ui_state.servers[idx];
            srv.avatars.remove(uid);
            let tab_id = srv.tab_id.clone();
            self.load_avatars(&tab_id, vec![uid.to_owned()]);
        }
    }

    pub(super) fn server_event_emojis_changed(&mut self, tab_id: Option<&str>) {
        if let Some(tab_id) = self.target_tab_id(tab_id) {
            self.reload_server_emoji(&tab_id);
        }
    }

    // --- Pokes and whispers -----------------------------------------------------

    pub(super) fn server_event_poke(&mut self, tab_id: Option<&str>, data: &Value) {
        let Some(tab_id) = self.target_tab_id(tab_id) else {
            return;
        };
        let from = sanitize_display_text(str_of(data, "from_nickname"));
        let name = if from.is_empty() { "someone" } else { &from };
        let message = sanitize_display_text(str_of(data, "message"));
        let mut body = format!("poke from {name}");
        if !message.is_empty() {
            body.push_str(&format!(": {message}"));
        }
        let client_id = str_of(data, "from_client_id").to_owned();
        let sender = self.resolve_member_uid(&tab_id, None, Some(&client_id));
        self.notify(Notice {
            tab_id: &tab_id,
            sender_uid: &sender,
            event: "poke",
            title: "Poke",
            body: &body,
            tone: ToastTone::Warn,
            poke: Some(PokeEntry {
                tab_id: tab_id.clone(),
                client_id,
                nickname: name.to_owned(),
                message,
                timestamp: format_unix_ms_timestamp(current_unix_ms()),
            }),
            ..Default::default()
        });
    }

    pub(super) fn server_event_whisper(&mut self, tab_id: Option<&str>, data: &Value) {
        let Some(tab_id) = self.target_tab_id(tab_id) else {
            return;
        };
        let (cid, uid) = (
            str_of(data, "from_client_id"),
            str_of(data, "from_unique_id"),
        );
        let key = if cid.is_empty() { uid } else { cid };
        let (self_cid, self_uid) = self.self_ids_for_tab(&tab_id, Some(&tab_id));
        if key.is_empty()
            || (!cid.is_empty() && cid == self_cid)
            || (!uid.is_empty() && uid == self_uid)
        {
            return;
        }
        let active = data.get("speaking").and_then(Value::as_bool) == Some(true);
        if let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
            && let Some(pos) = member_index(&srv.members, uid, (!cid.is_empty()).then_some(cid))
        {
            srv.members[pos].whispering = active;
        }
        let entry = (tab_id.clone(), key.to_owned());
        if !active {
            self.activity.whispering.remove(&entry);
            return;
        }
        if !self.activity.whispering.insert(entry) || self.is_blocked(uid) {
            return;
        }
        if !uid.is_empty() {
            self.activity.last_whisperer = Some((tab_id.clone(), uid.to_owned()));
        }
        let given = sanitize_display_text(str_of(data, "from_nickname"));
        let name = if given.is_empty() {
            self.member_name(&tab_id, cid, uid)
                .unwrap_or_else(|| shorten_uid(key))
        } else {
            given
        };
        if !self.is_window_focused() && !self.replaying_tabs.contains(&tab_id) {
            self.tray.add_mention();
        }
        let silent = !self.app.get_settings().whisper_sound;
        self.notify(Notice {
            tab_id: &tab_id,
            sender_uid: uid,
            event: "whisper",
            title: "Whisper",
            body: &format!("{name} is whispering to you"),
            tone: ToastTone::Warn,
            silent,
            ..Default::default()
        });
    }

    pub(super) fn action_dismiss_pokes(&mut self) {
        self.ui_state.incoming_pokes.clear();
    }

    // --- Typing ----------------------------------------------------------------

    pub(super) fn server_event_typing(&mut self, tab_id: Option<&str>, data: &Value) {
        let uid = str_of(data, "unique_id");
        let key = if data.get("direct").and_then(Value::as_bool) == Some(true) {
            format!("dm:{uid}")
        } else {
            format!("ch:{}", int_of(data, "channel_id"))
        };
        self.note_typing(tab_id, key, data);
    }

    pub(super) fn server_event_conversation_typing(&mut self, tab_id: Option<&str>, data: &Value) {
        let id = str_of(data, "conversation_id");
        if !id.is_empty() && !self.is_blocked(str_of(data, "unique_id")) {
            self.note_typing(tab_id, format!("dm:{id}"), data);
        }
    }

    fn note_typing(&mut self, tab_id: Option<&str>, key: String, data: &Value) {
        let uid = str_of(data, "unique_id");
        let Some(tab_id) = self.target_tab_id(tab_id) else {
            return;
        };
        if uid.is_empty() || self.is_self_event(&tab_id, data) {
            return;
        }
        let nickname = sanitize_display_text(str_of(data, "nickname"));
        let name = if nickname.is_empty() {
            shorten_uid(uid)
        } else {
            nickname
        };
        let expires = self.cues.now() + TYPING_TTL_MS;
        self.activity
            .typing
            .entry((tab_id, key))
            .or_default()
            .insert(uid.to_owned(), (name, expires));
        self.show_typing();
    }

    /// Their message arrived, so they are no longer typing it.
    pub(super) fn clear_typing(&mut self, tab_id: &str, uid: &str) {
        let mut hit = false;
        for ((tab, _), peers) in &mut self.activity.typing {
            hit |= tab == tab_id && peers.remove(uid).is_some();
        }
        if hit {
            self.show_typing();
        }
    }

    fn show_typing(&mut self) {
        let typing = &self.activity.typing;
        let names = |tab: &str, key: String| -> Vec<String> {
            typing
                .get(&(tab.to_owned(), key))
                .map(|peers| peers.values().map(|(name, _)| name.clone()).collect())
                .unwrap_or_default()
        };
        for srv in &mut self.ui_state.servers {
            srv.channel_typing_peers = match current_view_scope(srv) {
                Some(ChatScope::Channel(id)) => names(&srv.tab_id, format!("ch:{id}")),
                _ => Vec::new(),
            };
            for dm in &mut srv.dm_conversations {
                let key = if dm.is_group || dm.peer_uid.is_empty() {
                    &dm.id
                } else {
                    &dm.peer_uid
                };
                dm.typing_peers = names(&srv.tab_id, format!("dm:{key}"));
            }
        }
    }

    /// Tells the others about composing in the open conversation.
    fn pump_typing_out(&mut self, now: u64) {
        let Some(srv) = self.ui_state.active_server_mut() else {
            return;
        };
        // The draft of a conversation just opened is not typing.
        srv.sync_composer();
        let scope = match srv.composer_scope {
            ComposerScope::Server => Some(ChatScope::Channel(0)),
            ComposerScope::Channel if srv.active_channel_id > 0 => {
                Some(ChatScope::Channel(srv.active_channel_id))
            }
            ComposerScope::Channel => None,
            ComposerScope::Direct => srv.active_dm_id.clone().map(ChatScope::Dm),
        };
        let scope = scope.map(|s| (srv.tab_id.clone(), s));
        if !self
            .activity
            .typing_out
            .step(scope, &srv.composer_text, now)
        {
            return;
        }
        let Some((tab_id, scope)) = self.activity.typing_out.scope.clone() else {
            return;
        };
        let group_or_peer = match &scope {
            ChatScope::Dm(id) => {
                let dm = srv.dm_conversations.iter().find(|d| d.id == *id);
                match dm {
                    Some(dm) if dm.is_group => Some((true, id.clone())),
                    Some(dm) if !dm.peer_uid.is_empty() => Some((false, dm.peer_uid.clone())),
                    _ => Some((false, id.clone())),
                }
            }
            ChatScope::Channel(_) => None,
        };
        let app = Arc::clone(&self.app);
        // Best effort; `App` honours the setting that hides chat activity.
        self.spawn_task(async move {
            let _ = match (group_or_peer, scope) {
                (Some((true, id)), _) => app.send_conversation_typing_for_tab(&tab_id, &id).await,
                (Some((false, uid)), _) => app.send_typing_for_tab(&tab_id, 0, &uid).await,
                (None, ChatScope::Channel(id)) => app.send_typing_for_tab(&tab_id, id, "").await,
                (None, ChatScope::Dm(_)) => Ok(()),
            };
        });
    }

    // --- Direct messages -----------------------------------------------------------

    /// A direct message of `peer` arrived: confirm it, and queue the read
    /// receipt until the user really looks at it.
    pub(super) fn dm_received(&mut self, tab_id: &str, peer: &str, client_msg_id: &str) {
        self.clear_typing(tab_id, peer);
        if client_msg_id.is_empty() || peer.is_empty() {
            return;
        }
        let app = Arc::clone(&self.app);
        let (tab, uid, id) = (tab_id.to_owned(), peer.to_owned(), client_msg_id.to_owned());
        self.spawn_task(async move {
            let _ = app.send_chat_delivered_for_tab(&tab, &uid, &id).await;
        });
        let queue = self
            .activity
            .reads
            .entry((tab_id.to_owned(), peer.to_owned()))
            .or_default();
        if !queue.ids.iter().any(|id| id == client_msg_id) {
            queue.ids.push_back(client_msg_id.to_owned());
            if queue.ids.len() > MAX_REMEMBERED {
                queue.ids.pop_front();
            }
        }
    }

    fn pump_reads(&mut self, now: u64) {
        if !self.is_window_focused() {
            return;
        }
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        let Some(ChatScope::Dm(dm_id)) = current_view_scope(srv) else {
            return;
        };
        let tab_id = srv.tab_id.clone();
        let dm = srv.dm_conversations.iter().find(|d| d.id == dm_id);
        if dm.is_some_and(|d| d.is_group) {
            self.mark_group_read(&tab_id, &dm_id);
            return;
        }
        let peer = dm
            .map(|d| d.peer_uid.clone())
            .filter(|uid| !uid.is_empty())
            .unwrap_or(dm_id);
        let key = (tab_id, peer);
        let Some(queue) = self.activity.reads.get_mut(&key) else {
            return;
        };
        if queue.in_flight || queue.retry_at > now {
            return;
        }
        let Some(id) = queue.ids.front().cloned() else {
            self.activity.reads.remove(&key);
            return;
        };
        queue.in_flight = true;
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let (tab_id, peer) = key.clone();
        let spawned = self.spawn_task(async move {
            let sent = app
                .send_chat_read_for_tab(&tab_id, &peer, &id)
                .await
                .is_ok();
            let outcome = BridgeAsyncOutcome::ReadReceiptSent { tab_id, peer, sent };
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint);
        });
        if !spawned && let Some(queue) = self.activity.reads.get_mut(&key) {
            queue.in_flight = false;
        }
    }

    pub(super) fn outcome_read_receipt_sent(&mut self, tab_id: String, peer: String, sent: bool) {
        let retry_at = self.cues.now() + RECEIPT_RETRY_MS;
        if let Some(queue) = self.activity.reads.get_mut(&(tab_id, peer)) {
            queue.in_flight = false;
            if sent {
                queue.ids.pop_front();
            } else {
                queue.retry_at = retry_at;
            }
        }
    }

    /// Remembers an own message so its receipts can be shown.
    pub(super) fn track_own_dm(&mut self, tab_id: &str, client_msg_id: &str, message_id: u64) {
        if !client_msg_id.is_empty() {
            self.activity
                .own_dms
                .insert((tab_id.to_owned(), client_msg_id.to_owned()), message_id);
        }
    }

    pub(super) fn server_event_receipt(
        &mut self,
        tab_id: Option<&str>,
        data: &Value,
        receipt: DeliveryReceipt,
    ) {
        let Some(tab_id) = self.target_tab_id(tab_id) else {
            return;
        };
        let key = (tab_id, str_of(data, "client_msg_id").to_owned());
        if let Some(id) = self.activity.own_dms.get(&key).copied() {
            self.mutate_tab_message(
                &key.0,
                |scope| !scope.is_channel(),
                id,
                |m| {
                    if m.receipt != Some(DeliveryReceipt::Read) {
                        m.receipt = Some(receipt);
                    }
                },
            );
        }
    }

    /// Messages that waited on the server are summed up per sender.
    pub(super) fn batch_offline_dm(&mut self, tab_id: &str, dm_id: &str, name: &str) {
        let due = self.cues.now() + OFFLINE_BATCH_MS;
        let batch = self
            .activity
            .offline
            .entry((tab_id.to_owned(), dm_id.to_owned()))
            .or_insert_with(|| OfflineBatch {
                count: 0,
                name: name.to_owned(),
                due,
            });
        batch.count += 1;
        batch.due = due;
    }

    fn pump_offline_batches(&mut self, now: u64) {
        let due: Vec<_> = self
            .activity
            .offline
            .iter()
            .filter(|(_, b)| b.due <= now)
            .map(|(key, _)| key.clone())
            .collect();
        for key in due {
            if let Some(batch) = self.activity.offline.remove(&key) {
                let body = format!("{} offline message(s) from {}", batch.count, batch.name);
                self.notify_message(&key.0, &key.1, &batch.name, &body, "", &key.1);
            }
        }
    }

    /// One notification per channel message: a mention outranks a keyword,
    /// and a keyword an ordinary message.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn notify_channel_message(
        &mut self,
        tab_id: &str,
        channel_id: i64,
        message_id: u64,
        data: &Value,
        self_uid: &str,
        sender_uid: &str,
        text: &str,
        e2ee: E2eeBadgeState,
    ) {
        if !self.is_channel_muted(tab_id, channel_id) {
            self.note_unseen(tab_id, ChatScope::Channel(channel_id), sender_uid);
        }
        let settings = self.app.get_settings();
        let level = settings.chat_notification_level.as_str();
        let all = level.is_empty() || level == "all";
        let mentioned = lists_user(data, "mentions", self_uid);
        let role = lists_user(data, "role_mentions", self_uid);
        let from = sanitize_display_text(str_of(data, "from"));
        let name = if from.is_empty() { "someone" } else { &from };
        let mut body = preview_line(text);
        let event = if mentioned || role {
            if !(all || level == "channel_mentions" || (role && level == "role_mentions")) {
                return;
            }
            "mention"
        } else {
            let addr = self.tab_addr(tab_id);
            // Only text this client could verify counts as the sender's words.
            let keyword = settings
                .keywords
                .get(&addr)
                .filter(|_| e2ee != E2eeBadgeState::Warning)
                .and_then(|words| match_keyword(&extract_file_attachments(text).0, words));
            match keyword {
                Some(word) if all || level == "channel_mentions" => {
                    body = format!("[{word}] {body}");
                    "keyword"
                }
                _ if all => "channel_message",
                _ => return,
            }
        };
        let urgent = event != "channel_message";
        self.notify(Notice {
            tab_id,
            sender_uid,
            event,
            title: name,
            body: &body,
            class: if urgent {
                NoticeClass::Mentions
            } else {
                NoticeClass::Messages
            },
            channel_id,
            message_id,
            tone: if urgent {
                ToastTone::Warn
            } else {
                ToastTone::Info
            },
            ..Default::default()
        });
    }

    // --- Members -------------------------------------------------------------------------

    pub(super) fn server_event_status_changed(&mut self, tab_id: Option<&str>, data: &Value) {
        let cid = str_of(data, "client_id");
        if let Some(idx) = self.resolve_target_tab_idx(tab_id)
            && let Some(m) = self.ui_state.servers[idx]
                .members
                .iter_mut()
                .find(|m| !cid.is_empty() && m.client_id == cid)
        {
            m.presence = presence_from_str(str_of(data, "status"));
            m.status_message = sanitize_display_text(str_of(data, "message"));
        }
    }

    pub(super) fn server_event_nickname_changed(&mut self, tab_id: Option<&str>, data: &Value) {
        let (cid, uid) = (str_of(data, "client_id"), str_of(data, "unique_id"));
        let raw = str_of(data, "nickname");
        let nickname = sanitize_display_text(raw);
        let Some(idx) = self.resolve_target_tab_idx(tab_id) else {
            return;
        };
        if nickname.is_empty() {
            return;
        }
        let srv = &mut self.ui_state.servers[idx];
        let tab_id = srv.tab_id.clone();
        for m in &mut srv.members {
            let hit = if cid.is_empty() {
                !uid.is_empty() && m.unique_id == uid
            } else {
                m.client_id == cid
            };
            if hit {
                m.avatar_initials = initials_of(&nickname);
                m.nickname.clone_from(&nickname);
                if m.is_self {
                    srv.nickname.clone_from(&nickname);
                }
            }
        }
        if !uid.is_empty()
            && let Some(dm) = srv.dm_conversations.iter_mut().find(|d| d.peer_uid == uid)
        {
            dm.title.clone_from(&nickname);
        }
        for c in self.presence_mut(&tab_id).clients.values_mut() {
            if c.client_id == cid || (cid.is_empty() && !uid.is_empty() && c.unique_id == uid) {
                raw.clone_into(&mut c.nickname);
            }
        }
        self.announce_presence(&tab_id, None);
        self.roster_changed(&tab_id);
    }

    pub(super) fn server_event_priority_speaker(&mut self, tab_id: Option<&str>, data: &Value) {
        let cid = str_of(data, "client_id");
        let active = data.get("active").and_then(Value::as_bool) == Some(true);
        let Some(tab_id) = self.target_tab_id(tab_id) else {
            return;
        };
        if let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
            && let Some(m) = srv.members.iter_mut().find(|m| m.client_id == cid)
        {
            m.priority_speaker = active;
        }
        let name = self
            .member_name(&tab_id, cid, "")
            .unwrap_or_else(|| sanitize_display_text(cid));
        let what = if active {
            "is now a priority speaker"
        } else {
            "is no longer a priority speaker"
        };
        self.push_system_line(&tab_id, &format!("{name} {what}"));
    }

    /// `was_sharing` is the state before this event.
    pub(super) fn screen_share_news(
        &mut self,
        tab_id: &str,
        client_id: &str,
        active: bool,
        was_sharing: bool,
    ) {
        let name = self
            .member_name(tab_id, client_id, "")
            .unwrap_or_else(|| "someone".to_owned());
        let body = if active {
            format!("{name} started screen sharing")
        } else {
            format!("{name} stopped screen sharing")
        };
        if active && !was_sharing && !self.replaying_tabs.contains(tab_id) {
            self.record_only(tab_id, "stream_started", "Screen share", &body);
        }
        self.push_system_line(tab_id, &body);
    }

    pub(super) fn server_event_stream_watch_started(&mut self, tab_id: Option<&str>, data: &Value) {
        let Some(tab_id) = self.target_tab_id(tab_id) else {
            return;
        };
        let (self_cid, _) = self.self_ids_for_tab(&tab_id, Some(&tab_id));
        if self_cid.is_empty()
            || str_of(data, "publisher_id") != self_cid
            || tab_id != self.active_tab_id()
            || self.replaying_tabs.contains(&tab_id)
        {
            return;
        }
        let key = serde_json::json!([
            data.get("publisher_id"),
            data.get("slot"),
            data.get("generation")
        ])
        .to_string();
        self.say_with(
            "stream_watch_started",
            None,
            &key,
            None,
            super::speech::DEFAULT_DELAY_MS,
        );
    }

    // --- Announcements and devices ------------------------------------------------------------

    pub(super) fn server_event_announcement(&mut self, tab_id: Option<&str>, data: &Value) {
        let Some(tab_id) = self.target_tab_id(tab_id) else {
            return;
        };
        let text = str_of(data, "text");
        let transient = data.get("transient").and_then(Value::as_bool) == Some(true);
        if !transient {
            let dismissed = self.app.get_settings().dismissed_announcement;
            let shown = !text.is_empty() && dismissed != announcement_hash(text);
            if let Some(srv) = self
                .ui_state
                .servers
                .iter_mut()
                .find(|s| s.tab_id == tab_id)
            {
                srv.announcement = shown.then(|| text.to_owned());
            }
        }
        if text.is_empty() {
            return;
        }
        // The banner keeps the full text; a transient one is stored nowhere else.
        let body = if transient {
            sanitize_display_text(text)
        } else {
            sanitize_display_text(text).chars().take(100).collect()
        };
        self.notify(Notice {
            tab_id: &tab_id,
            event: "announcement",
            title: "Announcement",
            body: &body,
            tone: ToastTone::Warn,
            ..Default::default()
        });
    }

    pub(super) fn action_dismiss_announcement(&mut self) {
        let Some(text) = self
            .ui_state
            .active_server_mut()
            .and_then(|s| s.announcement.take())
        else {
            return;
        };
        let hash = announcement_hash(&text);
        self.change_settings(|s| s.dismissed_announcement.clone_from(&hash));
    }

    /// Nothing is confirmed here, whatever proof the server sends along: only
    /// the user can, by comparing the device's number.
    pub(super) fn event_device_event(&mut self, payload: &Value) {
        if str_of(&parse_json_payload(payload), "event") == DEVICE_EVENT_LINKED {
            self.push_toast(
                "New device",
                "A new device signed in to your account. It can read your private messages only \
                 after you confirm it. Check it in Settings → Devices & E2EE Trust, and revoke it \
                 there if it is not yours.",
                ToastTone::Warn,
            );
        }
    }

    pub(super) fn event_device_revoked(&mut self, tab_id: Option<&str>, payload: &Value) {
        let data = parse_json_payload(payload);
        let uid = str_of(&data, "unique_id");
        let Some(tab_id) = self.target_tab_id(tab_id) else {
            return;
        };
        if uid.is_empty() {
            return;
        }
        let signed = data.get("signed").and_then(Value::as_bool) == Some(true);
        let (_, self_uid) = self.self_ids_for_tab(&tab_id, Some(&tab_id));
        let name = self
            .member_name(&tab_id, "", uid)
            .unwrap_or_else(|| shorten_uid(uid));
        let text = match (uid == self_uid, signed) {
            (true, true) => {
                "One of your devices was signed out from another of your devices.".to_owned()
            }
            (true, false) => "The server removed one of your devices.".to_owned(),
            (false, true) => format!(
                "{name} signed out one of their devices. It was verified and no longer receives your messages."
            ),
            (false, false) => format!(
                "The server removed one of {name}'s devices. {name} did not sign this removal."
            ),
        };
        self.push_toast(
            "Devices",
            &text,
            if signed {
                ToastTone::Info
            } else {
                ToastTone::Warn
            },
        );
        let open = self
            .ui_state
            .servers
            .iter()
            .find(|s| s.tab_id == tab_id)
            .and_then(current_view_scope);
        if let Some(ChatScope::Dm(id)) = open
            && id == uid
        {
            self.push_system_line_in(&tab_id, ChatScope::Dm(id), &text);
        }
    }

    // --- Own status -----------------------------------------------------------------------------

    pub(super) fn action_set_status(&mut self, status: &str, message: String) {
        let tab_id = self.active_tab_id();
        self.activity.auto_away.remove(&tab_id);
        self.send_status(tab_id, status, message, false);
    }

    fn send_status(&mut self, tab_id: String, status: &str, message: String, automatic: bool) {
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
                automatic,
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
        automatic: bool,
        result: Result<(), String>,
    ) {
        if let Err(err) = result {
            self.activity.auto_away.remove(tab_id);
            self.push_toast("Status", &format!("Status failed: {err}"), ToastTone::Warn);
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
        if automatic && status == "away" {
            let minutes = self.app.get_settings().auto_away_minutes;
            self.push_system_line(tab_id, &format!("auto-away after {minutes} min idle"));
        }
    }

    fn own_presence(&self) -> Option<PresenceStatus> {
        let srv = self.ui_state.active_server().filter(|s| s.connected)?;
        let me = srv.members.iter().find(|m| m.is_self)?;
        Some(me.presence)
    }

    /// The user did something: comes back from an automatic absence, once.
    pub(super) fn note_activity(&mut self) {
        self.activity.last_input = self.cues.now();
        self.activity.idle_handled = false;
        let tab_id = self.active_tab_id();
        if self.own_presence() == Some(PresenceStatus::Away)
            && self.activity.auto_away.remove(&tab_id)
        {
            self.send_status(tab_id, "online", String::new(), true);
        }
    }

    fn pump_auto_away(&mut self, now: u64) {
        let input = {
            let ctx = self.repaint_ctx.lock().unwrap_or_else(|e| e.into_inner());
            ctx.as_ref()
                .is_some_and(|c| c.input(|i| !i.events.is_empty()))
        };
        if input {
            self.note_activity();
            return;
        }
        if self.activity.idle_handled
            || !auto_away_due(&self.app.get_settings(), now - self.activity.last_input)
        {
            return;
        }
        self.activity.idle_handled = true;
        if self.own_presence() == Some(PresenceStatus::Online) {
            let tab_id = self.active_tab_id();
            self.activity.auto_away.insert(tab_id.clone());
            self.send_status(tab_id, "away", AUTO_AWAY_SENTINEL.to_owned(), true);
        }
    }

    /// Timed work of this module; runs with every drain of the event queue.
    pub(super) fn pump_activity(&mut self) {
        self.ui_state.utc_offset_minutes = local_offset_minutes(current_unix_ms() / 1000);
        let now = self.cues.now();
        self.activity.typing.retain(|_, peers| {
            peers.retain(|_, (_, expires)| *expires > now);
            !peers.is_empty()
        });
        self.show_typing();
        self.pump_typing_out(now);
        self.pump_reads(now);
        self.pump_offline_batches(now);
        self.pump_auto_away(now);
        if self.activity.nick_history_due.is_some_and(|due| due <= now) {
            self.activity.nick_history_due = None;
            self.save_contact_names();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_pings_are_debounced_and_throttled_per_conversation() {
        let mut out = TypingOut::default();
        let at = |ch| Some(("tab".to_owned(), ChatScope::Channel(ch)));
        assert!(!out.step(at(1), "", 0));
        assert!(!out.step(at(1), "h", 1000));
        assert!(!out.step(at(1), "he", 1200));
        assert!(out.step(at(1), "he", 1300));
        assert!(!out.step(at(1), "hel", 1400));
        assert!(!out.step(at(1), "hel", 1700), "at most one ping per 2 s");
        assert!(!out.step(at(1), "hell", 3000));
        assert!(out.step(at(1), "hell", 3300));
        // A draft that only sits in the composer of another channel is silent.
        assert!(!out.step(at(2), "hell", 3400));
        assert!(!out.step(at(2), "hell", 9000));
        assert!(!out.step(at(2), "hello", 9100));
        assert!(
            out.step(at(2), "hello", 9400),
            "a new conversation pings at once"
        );
        assert!(!out.step(at(2), "", 9500));
        assert!(!out.step(at(2), "", 20_000));
    }

    #[test]
    fn announcement_hash_matches_the_settings_of_older_clients() {
        assert_eq!(announcement_hash(""), "1505");
        assert_eq!(announcement_hash("a"), "2b606");
        assert_eq!(announcement_hash("Wartung heute 🔧"), HASH_VECTOR);
    }

    const HASH_VECTOR: &str = "6b5fc76c";

    #[test]
    fn auto_away_respects_the_setting() {
        let mut s = noxa_client::default_settings();
        s.auto_away_minutes = 15;
        assert!(!auto_away_due(&s, 15 * 60_000 - 1));
        assert!(auto_away_due(&s, 15 * 60_000));
        s.auto_away_minutes = 0;
        assert!(!auto_away_due(&s, u64::MAX));
        s.auto_away_minutes = -1;
        assert!(!auto_away_due(&s, u64::MAX));
    }

    #[test]
    fn previews_show_file_names_and_stay_short() {
        assert_eq!(preview_line(" a\n b "), "a b");
        assert_eq!(preview_line(&"x".repeat(200)).len(), PREVIEW_CHARS);
    }

    #[tokio::test]
    async fn idling_sets_away_once_and_input_returns() {
        let host = Arc::new(crate::host::HeadlessWindowHost::default());
        let mut bridge = ClientUiBridge::new(crate::bridge::BridgeConfig::with_host(host));
        bridge
            .app
            .update_settings(|s| s.auto_away_minutes = 5)
            .unwrap();
        bridge.ui_state.servers = vec![noxa_ui::ServerTabState {
            tab_id: "t".to_owned(),
            connected: true,
            members: vec![noxa_ui::MemberEntry {
                is_self: true,
                ..Default::default()
            }],
            ..Default::default()
        }];
        bridge.ui_state.active_server_idx = 0;
        let start = bridge.activity.last_input;
        bridge.pump_auto_away(start + 5 * 60_000 - 1);
        assert!(bridge.activity.auto_away.is_empty());
        bridge.pump_auto_away(start + 5 * 60_000);
        assert!(bridge.activity.auto_away.contains("t"));
        bridge.outcome_status_set("t", "away", true, Ok(()));
        assert_eq!(bridge.own_presence(), Some(PresenceStatus::Away));
        bridge.note_activity();
        assert!(bridge.activity.auto_away.is_empty());

        // An absence the user chose is not undone by input.
        bridge.action_set_status("away", String::new());
        bridge.outcome_status_set("t", "away", false, Ok(()));
        bridge.note_activity();
        assert_eq!(bridge.own_presence(), Some(PresenceStatus::Away));
        bridge.shutdown().await;
    }
}
