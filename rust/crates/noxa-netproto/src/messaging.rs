//! Calls, channel invites, private group conversations, forum discussions,
//! integration bot requests and polls (port of `call.go`, `channel_invite.go`,
//! `conversation.go`, `discussion.go`, `integration_bots.go`, `poll.go`).

use std::collections::{HashMap, HashSet};
use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use noxa_gocompat_base64::decode_std_strict;
use noxa_gocompat_json::{self as json, Decode, Reader, Shape, TypeError};

use crate::DmDevice;
use crate::codec_types::{ChannelKey, ChatHistoryEntry};
use crate::text::go_equal_fold_ascii;
use crate::wire_json::wire_struct;

// --- call.go ---

pub const CALL_STATE_ELSEWHERE: &str = "elsewhere";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallError {
    Denied,
    Invalid,
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Denied => "call unavailable or access denied",
            Self::Invalid => "invalid call action",
        })
    }
}

impl std::error::Error for CallError {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallParticipant {
    pub unique_id: String,
    pub client_id: String,
    pub state: String,
    pub public_key: String,
    pub device_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallSession {
    pub id: String,
    pub conversation_id: String,
    pub caller: String,
    pub created_at: i64,
    pub ring_until: i64,
    pub ended_at: i64,
    pub revision: i64,
    pub key_binding: bool,
    pub participants: Vec<CallParticipant>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallRequest {
    pub before_id: String,
    pub action: String,
    pub id: String,
    pub target: String,
    pub conversation_id: String,
    pub signal: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallResult {
    pub next_before_id: String,
    pub action: String,
    pub call: Option<CallSession>,
    pub history: Vec<CallSession>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallSignal {
    pub call_id: String,
    pub from: String,
    pub to: String,
    pub body: String,
}

impl CallSession {
    pub fn participant(&self, uid: &str) -> Option<&CallParticipant> {
        self.participants.iter().find(|p| p.unique_id == uid)
    }

    pub fn change(&self, actor: &str, action: &str, now: i64) -> Result<CallSession, CallError> {
        let Some(participant) = self.participant(actor) else {
            return Err(CallError::Denied);
        };
        if self.ended_at != 0 {
            return Err(CallError::Invalid);
        }
        let state = match action {
            "accept" => {
                if participant.state != "ringing" || now >= self.ring_until {
                    return Err(CallError::Invalid);
                }
                "accepted"
            }
            "decline" => {
                if participant.state != "ringing" {
                    return Err(CallError::Invalid);
                }
                "declined"
            }
            "leave" => {
                if participant.state != "accepted" {
                    return Err(CallError::Invalid);
                }
                "left"
            }
            "cancel" => {
                if actor != self.caller || participant.state != "accepted" {
                    return Err(CallError::Denied);
                }
                if self
                    .participants
                    .iter()
                    .any(|p| p.unique_id != actor && p.state == "accepted")
                {
                    return Err(CallError::Invalid);
                }
                "left"
            }
            _ => return Err(CallError::Invalid),
        };
        let mut next = self.clone();
        for p in &mut next.participants {
            if p.unique_id == actor {
                p.state = state.to_string();
            }
        }
        next.revision = next.revision.wrapping_add(1);
        next.finish_if_empty(now);
        Ok(next)
    }

    fn finish_if_empty(&mut self, now: i64) {
        let mut accepted = 0usize;
        let mut ringing = 0usize;
        let mut caller_present = false;
        for p in &self.participants {
            if p.state == "accepted" {
                accepted += 1;
                if p.unique_id == self.caller {
                    caller_present = true;
                }
            }
            if p.state == "ringing" {
                ringing += 1;
            }
        }
        if accepted >= 2 || (accepted == 1 && caller_present && ringing > 0) {
            return;
        }
        self.ended_at = now;
        for p in &mut self.participants {
            if p.state == "ringing" {
                p.state = "missed".to_string();
            }
        }
    }

    pub fn expire(&self, now: i64) -> (CallSession, bool) {
        if self.ended_at != 0 || now < self.ring_until {
            return (self.clone(), false);
        }
        let mut next = self.clone();
        let mut changed = false;
        for p in &mut next.participants {
            if p.state == "ringing" {
                p.state = "missed".to_string();
                changed = true;
            }
        }
        if changed {
            next.revision = next.revision.wrapping_add(1);
            next.finish_if_empty(now);
        }
        (next, changed)
    }
}

// --- channel_invite.go ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelInviteRequest {
    pub action: String,
    pub channel_id: i64,
    pub access: String,
    pub token: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelInviteResult {
    pub action: String,
    pub channel_id: i64,
    pub access: String,
    pub active: bool,
    pub token: String,
}

/// Checks a canonical 32-byte unpadded base64url invite token (43 chars).
pub fn valid_invite_token(token: &str) -> bool {
    if token.len() != 43 {
        return false;
    }
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(token.as_bytes()) else {
        return false;
    };
    bytes.len() == 32 && URL_SAFE_NO_PAD.encode(&bytes) == token
}

impl ChannelInviteRequest {
    pub fn valid(&self) -> bool {
        if self.channel_id <= 0 {
            return false;
        }
        match self.action.as_str() {
            "get" | "revoke" => self.access.is_empty() && self.token.is_empty(),
            "regenerate" => {
                (self.access == "guest" || self.access == "member") && self.token.is_empty()
            }
            "resolve" => self.access.is_empty() && valid_invite_token(&self.token),
            _ => false,
        }
    }
}

// --- conversation.go ---

pub const MAX_CONVERSATION_MEMBERS: usize = 16;
pub const CAPABILITY_CONVERSATION_ACTIVITY: &str = "conversation_activity_v1";
pub const MAX_CONVERSATION_DEVICE_ENVELOPES: usize = 48;
pub const MAX_CONVERSATION_SENDER_CHAIN: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationError {
    Invalid,
    Denied,
    Conflict,
}

impl fmt::Display for ConversationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "invalid conversation request",
            Self::Denied => "conversation access denied",
            Self::Conflict => "conversation changed; refresh and try again",
        })
    }
}

impl std::error::Error for ConversationError {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationTypingEvent {
    pub conversation_id: String,
    pub client_id: String,
    pub unique_id: String,
    pub nickname: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationReadEvent {
    pub client_id: String,
    pub conversation_id: String,
    pub unique_id: String,
    pub message_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationMember {
    pub unique_id: String,
    pub pending: bool,
    pub joined_epoch: i64,
    pub seen_message_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Conversation {
    pub id: String,
    pub name: String,
    pub owner: String,
    pub revision: i64,
    pub epoch: i64,
    pub members: Vec<ConversationMember>,
    pub read_message_id: i64,
    pub latest_message_id: i64,
    pub unread_count: i64,
    pub active_call_count: i64,
    pub call_participant_count: i64,
}

impl Conversation {
    pub fn member(&self, uid: &str) -> Option<&ConversationMember> {
        self.members.iter().find(|m| m.unique_id == uid)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationRequest {
    pub action: String,
    pub id: String,
    pub revision: i64,
    pub name: String,
    pub target: String,
    pub before_id: i64,
    pub message_id: i64,
    pub read_message_id: i64,
    pub share_read: bool,
    pub message: Option<ConversationSend>,
    pub device_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationSend {
    pub epoch: i64,
    pub reference: String,
    pub envelopes: HashMap<String, String>,
    pub device_envelopes: HashMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationMessage {
    pub id: i64,
    pub conversation_id: String,
    pub epoch: i64,
    pub from_unique_id: String,
    pub reference: String,
    pub body: String,
    pub created_at: i64,
    pub enc_verified: bool,
    pub sender_device_id: String,
    pub sender_device_key: String,
    pub device_envelope: bool,
    pub sender_device_chain: Vec<DmDevice>,
}

pub fn device_envelope_key(uid: &str, device_id: &str) -> String {
    format!("{uid}/{device_id}")
}

fn valid_envelope(body: &str) -> bool {
    if body.len() > 24_000 {
        return false;
    }
    let Ok(raw) = decode_std_strict(body.as_bytes()) else {
        return false;
    };
    (40..=18_000).contains(&raw.len()) && STANDARD.encode(&raw) == body
}

impl ConversationSend {
    pub fn validate(&self, c: &Conversation, actor: &str) -> Result<(), ConversationError> {
        let Some(member) = c.member(actor) else {
            return Err(ConversationError::Denied);
        };
        if member.pending {
            return Err(ConversationError::Denied);
        }
        if self.epoch != c.epoch {
            return Err(ConversationError::Conflict);
        }
        if self.reference.is_empty()
            || self.reference.len() > 128
            || self.envelopes.is_empty()
            || self.envelopes.len() > MAX_CONVERSATION_MEMBERS
        {
            return Err(ConversationError::Invalid);
        }
        let mut count = 0usize;
        for recipient in &c.members {
            if recipient.pending {
                continue;
            }
            count += 1;
            let Some(body) = self.envelopes.get(&recipient.unique_id) else {
                return Err(ConversationError::Invalid);
            };
            if !valid_envelope(body) {
                return Err(ConversationError::Invalid);
            }
        }
        if count != self.envelopes.len()
            || self.device_envelopes.len() > MAX_CONVERSATION_DEVICE_ENVELOPES
        {
            return Err(ConversationError::Invalid);
        }
        for (key, body) in &self.device_envelopes {
            let Some((uid, device)) = key.split_once('/') else {
                return Err(ConversationError::Invalid);
            };
            let Some(recipient) = c.member(uid) else {
                return Err(ConversationError::Invalid);
            };
            if device.is_empty() || device.len() > 64 || recipient.pending || !valid_envelope(body)
            {
                return Err(ConversationError::Invalid);
            }
        }
        Ok(())
    }
}

pub fn valid_conversation_name(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 80
}

pub fn change_conversation(
    current: &Conversation,
    actor: &str,
    request: &ConversationRequest,
) -> Result<Conversation, ConversationError> {
    let Some(member) = current.member(actor) else {
        return Err(ConversationError::Denied);
    };
    if actor.is_empty() {
        return Err(ConversationError::Denied);
    }
    if request.id != current.id || request.revision != current.revision {
        return Err(ConversationError::Conflict);
    }
    if member.pending && request.action != "accept" && request.action != "decline" {
        return Err(ConversationError::Denied);
    }
    let mut next = current.clone();
    let remove = |members: &mut Vec<ConversationMember>, uid: &str| {
        if let Some(pos) = members.iter().position(|m| m.unique_id == uid) {
            members.remove(pos);
        }
    };
    match request.action.as_str() {
        "delete" => {
            if actor != current.owner {
                return Err(ConversationError::Denied);
            }
            next.members.clear();
        }
        "delete_message" => {
            if actor != current.owner {
                return Err(ConversationError::Denied);
            }
            if request.message_id <= 0 {
                return Err(ConversationError::Invalid);
            }
        }
        "invite" => {
            if actor != current.owner {
                return Err(ConversationError::Denied);
            }
            if request.target.is_empty()
                || request.target.len() > 128
                || current.members.len() >= MAX_CONVERSATION_MEMBERS
                || current.member(&request.target).is_some()
            {
                return Err(ConversationError::Invalid);
            }
            next.members.push(ConversationMember {
                unique_id: request.target.clone(),
                pending: true,
                joined_epoch: 0,
                seen_message_id: 0,
            });
        }
        "accept" => {
            if !member.pending {
                return Err(ConversationError::Invalid);
            }
            next.epoch = next.epoch.wrapping_add(1);
            for m in &mut next.members {
                if m.unique_id == actor {
                    m.pending = false;
                    m.joined_epoch = next.epoch;
                }
            }
        }
        "decline" | "leave" => {
            if (request.action == "decline") != member.pending {
                return Err(ConversationError::Invalid);
            }
            if actor == current.owner && current.members.len() > 1 {
                return Err(ConversationError::Denied);
            }
            remove(&mut next.members, actor);
            if !member.pending {
                next.epoch = next.epoch.wrapping_add(1);
            }
        }
        "remove" => {
            if actor != current.owner || request.target == actor {
                return Err(ConversationError::Denied);
            }
            let Some(target) = current.member(&request.target) else {
                return Err(ConversationError::Invalid);
            };
            remove(&mut next.members, &request.target);
            if !target.pending {
                next.epoch = next.epoch.wrapping_add(1);
            }
        }
        "transfer" => {
            let Some(target) = current.member(&request.target) else {
                return Err(ConversationError::Denied);
            };
            if actor != current.owner || target.pending || request.target == actor {
                return Err(ConversationError::Denied);
            }
            next.owner = request.target.clone();
        }
        "rename" => {
            if actor != current.owner {
                return Err(ConversationError::Denied);
            }
            if !valid_conversation_name(&request.name) {
                return Err(ConversationError::Invalid);
            }
            next.name = request.name.trim().to_string();
        }
        _ => return Err(ConversationError::Invalid),
    }
    next.revision = next.revision.wrapping_add(1);
    Ok(next)
}

// --- discussion.go ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscussionError {
    Invalid,
    Archived,
    Membership,
}

impl fmt::Display for DiscussionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "invalid discussion request",
            Self::Archived => "thread is archived",
            Self::Membership => "join the thread before replying",
        })
    }
}

impl std::error::Error for DiscussionError {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscussionRequest {
    pub action: String,
    pub channel_id: i64,
    pub thread_id: i64,
    pub message_id: i64,
    pub root_message_id: i64,
    pub before_id: i64,
    pub before_pinned: bool,
    pub title: String,
    pub tags: Vec<String>,
    pub text: String,
    pub body_enc: String,
    pub key_id: u32,
    pub request_id: String,
    pub archived: bool,
    pub subscribed: bool,
    pub forum: bool,
    pub pinned: bool,
    pub resolved: bool,
    pub auto_archive_hours: i64,
}

impl DiscussionRequest {
    pub fn validate(&self) -> Result<(), DiscussionError> {
        if self.message_id < 0 || (self.action != "delete_message" && self.message_id != 0) {
            return Err(DiscussionError::Invalid);
        }
        if !matches!(self.auto_archive_hours, 0 | 24 | 72 | 168) {
            return Err(DiscussionError::Invalid);
        }
        if self.channel_id <= 0
            || self.before_id < 0
            || self.root_message_id < 0
            || self.thread_id < 0
            || self.tags.len() > 12
            || self.body_enc.len() > 32768
            || self.request_id.len() > 80
            || self.text.len() > 12000
            || self.title.chars().count() > 120
        {
            return Err(DiscussionError::Invalid);
        }
        let mut seen = HashSet::new();
        for tag in &self.tags {
            if tag.trim() != tag
                || tag.is_empty()
                || tag.chars().count() > 32
                || !seen.insert(tag.as_str())
            {
                return Err(DiscussionError::Invalid);
            }
        }
        match self.action.as_str() {
            "list" | "configure" => {
                if self.thread_id != 0 {
                    return Err(DiscussionError::Invalid);
                }
            }
            "create" => {
                if self.title.trim().is_empty()
                    || self.title.chars().count() > 120
                    || self.thread_id != 0
                    || self.request_id.is_empty()
                {
                    return Err(DiscussionError::Invalid);
                }
            }
            "send" => {
                if self.thread_id <= 0 || self.request_id.is_empty() {
                    return Err(DiscussionError::Invalid);
                }
            }
            "edit" => {
                if self.thread_id <= 0 || self.title.trim().is_empty() {
                    return Err(DiscussionError::Invalid);
                }
            }
            "delete_message" => {
                if self.thread_id <= 0 || self.message_id <= 0 {
                    return Err(DiscussionError::Invalid);
                }
            }
            "get" | "history" | "state" | "join" | "leave" | "subscribe" | "archive" | "reopen"
            | "pin" | "resolve" | "delete" => {
                if self.thread_id <= 0 {
                    return Err(DiscussionError::Invalid);
                }
            }
            _ => return Err(DiscussionError::Invalid),
        }
        Ok(())
    }
}

// --- integration_bots.go ---

pub const MAX_BULK_DELETE_MESSAGES: usize = 100;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageBulkDelete {
    pub channel_id: i64,
    pub message_ids: Vec<i64>,
}

impl MessageBulkDelete {
    pub fn valid(&self) -> bool {
        if self.channel_id < 0
            || self.message_ids.is_empty()
            || self.message_ids.len() > MAX_BULK_DELETE_MESSAGES
        {
            return false;
        }
        let mut seen = HashSet::with_capacity(self.message_ids.len());
        for &id in &self.message_ids {
            if id <= 0 || !seen.insert(id) {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageBulkDeleteResult {
    pub deleted: Vec<i64>,
    pub not_found: Vec<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntegrationScopesQuery {
    pub unique_id: String,
}

impl IntegrationScopesQuery {
    pub fn valid(&self) -> bool {
        !self.unique_id.is_empty() && self.unique_id.len() <= 128
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntegrationScopesSet {
    pub unique_id: String,
    pub full: bool,
    /// `None` represents Go's nil slice; `Some(vec![])` represents an explicit empty ceiling.
    pub scopes: Option<Vec<String>>,
}

impl IntegrationScopesSet {
    pub fn valid(&self) -> bool {
        let scopes_empty = self.scopes.as_ref().is_none_or(Vec::is_empty);
        !self.unique_id.is_empty()
            && self.unique_id.len() <= 128
            && (!self.full || scopes_empty)
            && (self.full || self.scopes.is_some())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntegrationScopes {
    pub unique_id: String,
    pub full: bool,
    pub scopes: Vec<String>,
}

// --- poll.go ---

pub const POLL_PREFIX: &str = "[noxa-poll:v1]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollError {
    Invalid,
    Closed,
}

impl fmt::Display for PollError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "invalid poll",
            Self::Closed => "poll is closed",
        })
    }
}

impl std::error::Error for PollError {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PollDefinition {
    pub question: String,
    pub options: Vec<String>,
    pub multiple: bool,
    pub closes_at: i64,
}

/// Matches Go's 1-to-1 `strings.ToLower` (`unicode.ToLower` per rune, without
/// Unicode SpecialCasing expansions or context-sensitive final sigma).
fn go_to_lower(s: &str) -> String {
    s.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

impl PollDefinition {
    /// Validates the poll against `now_unix` (Unix seconds).
    pub fn validate(&self, now_unix: i64) -> Result<(), PollError> {
        let max_close = now_unix.wrapping_add(7 * 24 * 3600);
        if self.question.trim().is_empty()
            || self.question.chars().count() > 300
            || !(2..=10).contains(&self.options.len())
            || self.closes_at <= now_unix
            || self.closes_at > max_close
        {
            return Err(PollError::Invalid);
        }
        let mut seen = HashSet::new();
        for option in &self.options {
            let normalized = go_to_lower(option.trim());
            if normalized.is_empty() || option.chars().count() > 80 || !seen.insert(normalized) {
                return Err(PollError::Invalid);
            }
        }
        Ok(())
    }
}

/// Encodes `p` as `POLL_PREFIX` followed by Go-compatible JSON.
pub fn encode_poll(p: &PollDefinition) -> String {
    let mut out = Vec::new();
    out.extend_from_slice(POLL_PREFIX.as_bytes());
    out.extend_from_slice(br#"{"question":"#);
    json::write_string(&mut out, &p.question);
    out.extend_from_slice(br#","options":["#);
    for (i, opt) in p.options.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        json::write_string(&mut out, opt);
    }
    out.extend_from_slice(br#"],"multiple":"#);
    out.extend_from_slice(if p.multiple { b"true" } else { b"false" });
    out.extend_from_slice(format!(r#","closes_at":{}}}"#, p.closes_at).as_bytes());
    String::from_utf8(out).expect("valid UTF-8")
}

fn decode_poll_json(src: &[u8]) -> Result<PollDefinition, TypeError> {
    // Ensure exactly one JSON value with no trailing data.
    let mut reader = Reader::new(src);
    let mut saw = false;
    while reader.next()?.is_some() {
        saw = true;
    }
    if !saw {
        return Err(TypeError);
    }
    let mut p = PollDefinition::default();
    match json::shape(src)? {
        Shape::Null => Ok(p),
        Shape::Object(members) => {
            for (name, val) in members {
                if go_equal_fold_ascii(&name, "question") {
                    p.question.decode(val)?;
                } else if go_equal_fold_ascii(&name, "options") {
                    p.options.decode(val)?;
                } else if go_equal_fold_ascii(&name, "multiple") {
                    p.multiple.decode(val)?;
                } else if go_equal_fold_ascii(&name, "closes_at") {
                    p.closes_at.decode(val)?;
                } else {
                    return Err(TypeError);
                }
            }
            Ok(p)
        }
        _ => Err(TypeError),
    }
}

/// Decodes a poll message body. Returns `Ok(None)` if `body` does not start
/// with `POLL_PREFIX`.
pub fn decode_poll(body: &str) -> Result<Option<PollDefinition>, PollError> {
    let Some(rest) = body.strip_prefix(POLL_PREFIX) else {
        return Ok(None);
    };
    decode_poll_json(rest.as_bytes())
        .map(Some)
        .map_err(|_| PollError::Invalid)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PollRequest {
    pub message_id: i64,
    pub action: String,
    pub choices: Vec<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PollState {
    pub action: String,
    pub message_id: i64,
    pub counts: Vec<i64>,
    pub choices: Vec<i64>,
    pub total_voters: i64,
    pub closed: bool,
    pub closes_at: i64,
    pub version: u64,
}

// --- Remaining conversation.go & discussion.go structs ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationResult {
    pub action: String,
    pub conversations: Vec<Conversation>,
    pub messages: Vec<ConversationMessage>,
    pub message_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscussionThread {
    pub id: i64,
    pub channel_id: i64,
    pub root_message_id: i64,
    pub title: String,
    pub tags: Vec<String>,
    pub author: String,
    pub archived: bool,
    pub pinned: bool,
    pub resolved: bool,
    pub joined: bool,
    pub subscribed: bool,
    pub unread: bool,
    pub message_count: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscussionResult {
    pub action: String,
    pub channel_id: i64,
    pub thread_id: i64,
    pub message_id: i64,
    pub forum: bool,
    pub auto_archive_hours: i64,
    pub tags: Vec<String>,
    pub threads: Vec<DiscussionThread>,
    pub messages: Vec<ChatHistoryEntry>,
    pub keys: Vec<ChannelKey>,
    pub refused: Vec<u32>,
    pub has_more: bool,
    pub can_manage: bool,
    pub can_moderate: bool,
}

// --- WireEncode / WireDecode ---

wire_struct!(CallParticipant {
    unique_id: "unique_id",
    client_id: "client_id",
    state: "state",
    public_key: "public_key"(omit),
    device_id: "device_id"(omit),
});

wire_struct!(CallSession {
    id: "id",
    conversation_id: "conversation_id"(omit),
    caller: "caller",
    created_at: "created_at",
    ring_until: "ring_until",
    ended_at: "ended_at"(omit),
    revision: "revision",
    key_binding: "key_binding"(omit),
    participants: "participants",
});

wire_struct!(CallRequest {
    before_id: "before_id"(omit),
    action: "action",
    id: "id",
    target: "target"(omit),
    conversation_id: "conversation_id"(omit),
    signal: "signal"(omit),
});

wire_struct!(CallResult {
    next_before_id: "next_before_id"(omit),
    action: "action",
    call: "call"(omit),
    history: "history"(omit),
});

wire_struct!(CallSignal {
    call_id: "call_id",
    from: "from",
    to: "to",
    body: "body",
});

wire_struct!(ChannelInviteRequest {
    action: "action",
    channel_id: "channel_id",
    access: "access"(omit),
    token: "token"(omit),
});

wire_struct!(ChannelInviteResult {
    action: "action",
    channel_id: "channel_id",
    access: "access"(omit),
    active: "active",
    token: "token"(omit),
});

wire_struct!(ConversationTypingEvent {
    conversation_id: "conversation_id",
    client_id: "client_id",
    unique_id: "unique_id",
    nickname: "nickname",
});

wire_struct!(ConversationReadEvent {
    client_id: "client_id"(omit),
    conversation_id: "conversation_id",
    unique_id: "unique_id",
    message_id: "message_id",
});

wire_struct!(ConversationMember {
    unique_id: "unique_id",
    pending: "pending",
    joined_epoch: "joined_epoch",
    seen_message_id: "seen_message_id"(omit),
});

wire_struct!(Conversation {
    id: "id",
    name: "name",
    owner: "owner",
    revision: "revision",
    epoch: "epoch",
    members: "members"(array),
    read_message_id: "read_message_id",
    latest_message_id: "latest_message_id",
    unread_count: "unread_count",
    active_call_count: "active_call_count",
    call_participant_count: "call_participant_count",
});

// DeviceID has json:"-" in Go, so it is omitted from wire_struct!.
wire_struct!(ConversationRequest {
    action: "action",
    id: "id",
    revision: "revision",
    name: "name",
    target: "target",
    before_id: "before_id",
    message_id: "message_id"(omit),
    read_message_id: "read_message_id",
    share_read: "share_read"(omit),
    message: "message"(omit),
});

wire_struct!(ConversationSend {
    epoch: "epoch",
    reference: "reference",
    envelopes: "envelopes",
    device_envelopes: "device_envelopes"(omit),
});

wire_struct!(ConversationMessage {
    id: "id",
    conversation_id: "conversation_id",
    epoch: "epoch",
    from_unique_id: "from_unique_id",
    reference: "reference",
    body: "body",
    created_at: "created_at",
    enc_verified: "enc_verified"(omit),
    sender_device_id: "sender_device_id"(omit),
    sender_device_key: "sender_device_key"(omit),
    device_envelope: "device_envelope"(omit),
    sender_device_chain: "sender_device_chain"(omit),
});

wire_struct!(ConversationResult {
    action: "action",
    conversations: "conversations"(array),
    messages: "messages"(array),
    message_id: "message_id"(omit),
});

wire_struct!(DiscussionRequest {
    action: "action",
    channel_id: "channel_id",
    thread_id: "thread_id"(omit),
    message_id: "message_id"(omit),
    root_message_id: "root_message_id"(omit),
    before_id: "before_id"(omit),
    before_pinned: "before_pinned"(omit),
    title: "title"(omit),
    tags: "tags"(omit),
    text: "text"(omit),
    body_enc: "body_enc"(omit),
    key_id: "key_id"(omit),
    request_id: "request_id"(omit),
    archived: "archived"(omit),
    subscribed: "subscribed"(omit),
    forum: "forum"(omit),
    pinned: "pinned"(omit),
    resolved: "resolved"(omit),
    auto_archive_hours: "auto_archive_hours"(omit),
});

wire_struct!(DiscussionThread {
    id: "id",
    channel_id: "channel_id",
    root_message_id: "root_message_id"(omit),
    title: "title",
    tags: "tags"(array),
    author: "author",
    archived: "archived",
    pinned: "pinned",
    resolved: "resolved",
    joined: "joined",
    subscribed: "subscribed",
    unread: "unread",
    message_count: "message_count",
    updated_at: "updated_at",
});

wire_struct!(DiscussionResult {
    action: "action",
    channel_id: "channel_id",
    thread_id: "thread_id"(omit),
    message_id: "message_id"(omit),
    forum: "forum",
    auto_archive_hours: "auto_archive_hours",
    tags: "tags"(array),
    threads: "threads"(array),
    messages: "messages"(array),
    keys: "keys"(omit),
    refused: "refused"(omit),
    has_more: "has_more",
    can_manage: "can_manage",
    can_moderate: "can_moderate",
});

wire_struct!(MessageBulkDelete {
    channel_id: "channel_id",
    message_ids: "message_ids",
});

wire_struct!(MessageBulkDeleteResult {
    deleted: "deleted"(array),
    not_found: "not_found"(array),
});

wire_struct!(IntegrationScopesQuery {
    unique_id: "unique_id",
});

wire_struct!(IntegrationScopesSet {
    unique_id: "unique_id",
    full: "full"(omit),
    scopes: "scopes"(opt_slice),
});

wire_struct!(IntegrationScopes {
    unique_id: "unique_id",
    full: "full",
    scopes: "scopes"(array),
});

wire_struct!(PollDefinition {
    question: "question",
    options: "options",
    multiple: "multiple",
    closes_at: "closes_at",
});

wire_struct!(PollRequest {
    message_id: "message_id",
    action: "action",
    choices: "choices",
});

wire_struct!(PollState {
    action: "action",
    message_id: "message_id",
    counts: "counts"(array),
    // Clients refuse a poll without a list here, also an empty one.
    choices: "choices"(array),
    total_voters: "total_voters",
    closed: "closed",
    closes_at: "closes_at",
    version: "version",
});
