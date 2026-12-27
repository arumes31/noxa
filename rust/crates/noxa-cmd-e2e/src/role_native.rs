//! Native role-mode control session traffic, chat/DM/edit/delete, slow mode,
//! and rejected-chat history/observer fencing (port of `cmd/e2e/role_native.go`
//! and `cmd/e2e/role_chat_rejection.go`).

use std::time::Instant;

use noxa_authorization::{
    Capability, ChannelChangeKind, ChannelPolicy, OverrideEffect, RoleChange, RoleChangeKind,
    RoleOverride,
};
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, AuthResponse, Authenticate, ChatBroadcast, ChatDelete, ChatEdit,
    ChatHistory, ChatHistoryResponse, ChatSend, Error as WireError, Frame, JoinChannel,
    MSG_AUTH_RESPONSE, MSG_AUTHENTICATE, MSG_CHANNEL_KEY, MSG_CHAT_DELETE, MSG_CHAT_EDIT,
    MSG_CHAT_HISTORY, MSG_CHAT_HISTORY_RESPONSE, MSG_CHAT_SEND, MSG_ERROR, MSG_EVENT,
    MSG_JOIN_CHANNEL, MSG_PING, MSG_PONG, MSG_ROLE_CHANNEL_CHANGE, MessageType, Pong,
    RoleChannelAccess, RoleChannelChange, RoleChannelQuery, RoleChannelState, WireDecode, decode,
};
use serde::Deserialize;

use crate::READ_TIMEOUT;
use crate::client::{
    Client, EventEnvelope, await_scope_key, check_chat_history, dial_auth, dial_guest, e2e_open_dm,
    e2e_open_scope, e2e_seal_dm, e2e_seal_scope, fetch_pub, rand_hex, read_event, read_of_type,
    read_of_type_raw,
};
use crate::files::check_role_files;
use crate::query::e2e_query_json;
use crate::role_profile::CheckCtx;
use crate::role_protocol::wait_for_role_membership;
use crate::role_scenarios::{RoleScenario, join_errors};
use crate::stream::{ControlStream, clear_e2e_read_deadline, read_frame_sync, write_msg};
use crate::tls::dial_tcp;

/// Correlates a native `MsgError` against its expected origin type, numeric
/// code, and optional detail substring.
pub fn validate_role_native_error(
    result: &WireError,
    origin: MessageType,
    code: u16,
    detail: &str,
) -> Result<(), String> {
    if result.code != code
        || result.origin_type != origin.raw()
        || (!detail.is_empty() && !result.message.contains(detail))
    {
        return Err(format!(
            "unexpected native rejection code={} origin={}",
            result.code, result.origin_type
        ));
    }
    Ok(())
}

/// Reads a `MsgError` frame and validates it against `(origin, code, detail)`.
pub fn expect_role_native_error(
    conn: &mut dyn ControlStream,
    origin: MessageType,
    code: u16,
    detail: &str,
) -> Result<(), String> {
    let f = read_of_type_raw(conn, MSG_ERROR, READ_TIMEOUT)?;
    let result: WireError = decode(Some(&f)).map_err(|e| e.to_string())?;
    validate_role_native_error(&result, origin, code, detail)
}

/// Verifies an unprivileged client cannot delete a channel via native control
/// frames, halting owner cleanup if the write outcome is uncertain.
pub fn check_denied_role_channel_delete(
    s: &mut RoleScenario,
    cl: &mut Client,
    channel_id: i64,
) -> Result<(), String> {
    if s.halted {
        return Err("scenario already stopped after an uncertain write".to_owned());
    }
    s.halted = true;
    write_msg(
        cl.conn.as_mut(),
        MSG_ROLE_CHANNEL_CHANGE,
        &RoleChannelChange {
            kind: ChannelChangeKind::DELETE,
            channel_id,
            expected_revision: s.revision,
            ..RoleChannelChange::default()
        },
    )?;
    expect_role_native_error(cl.conn.as_mut(), MSG_ROLE_CHANNEL_CHANGE, 4, "")?;
    s.halted = false;
    Ok(())
}

/// Authenticates Alice (by nickname), Bob (by UID), a guest, and verifies a
/// wrong password is rejected.
pub fn check_role_native_login(c: &mut CheckCtx) -> Result<(), String> {
    let o = &c.opts;
    let tls_mode = o.tls_mode();
    let alice = dial_auth(
        &o.addr,
        &tls_mode,
        &o.alice_nickname,
        &o.alice_pass,
        &o.server_pass,
        &[AUTHORIZATION_MODEL_ROLES_V1],
    )?;
    if alice.uid != o.alice_uid {
        return Err("role nickname authentication did not return the canonical account".to_owned());
    }
    c.alice = Some(alice);

    c.bob = Some(dial_auth(
        &o.addr,
        &tls_mode,
        &o.bob_uid,
        &o.bob_pass,
        &o.server_pass,
        &[AUTHORIZATION_MODEL_ROLES_V1],
    )?);

    let guest = dial_guest(
        &o.addr,
        &tls_mode,
        "e2e-role-guest",
        &o.server_pass,
        &[AUTHORIZATION_MODEL_ROLES_V1],
    )?;
    if !guest.uid.starts_with("guest:") || guest.nickname != "e2e-role-guest" {
        return Err("role guest identity invalid".to_owned());
    }
    c.guest = Some(guest);

    let mut bad = dial_tcp(&o.addr, &tls_mode)?;
    let res = (|| {
        write_msg(
            bad.as_mut(),
            MSG_AUTHENTICATE,
            &Authenticate {
                username: o.alice_uid.clone(),
                password: format!("invalid-{}", rand_hex(8)),
                server_password: o.server_pass.clone(),
                authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.to_owned()],
                ..Authenticate::default()
            },
        )?;
        let f = read_of_type_raw(bad.as_mut(), MSG_AUTH_RESPONSE, READ_TIMEOUT)?;
        let response: AuthResponse = decode(Some(&f)).map_err(|e| e.to_string())?;
        if response.ok {
            return Err("invalid role account password accepted".to_owned());
        }
        Ok(())
    })();
    let _ = bad.close();
    res
}

/// Sends an encrypted role-mode chat message with a fresh `client_msg_id`.
pub fn send_role_chat(cl: &mut Client, channel_id: i64, body: &str) -> Result<ChatSend, String> {
    await_scope_key(cl, channel_id)?;
    let id = *cl
        .scope_latest
        .get(&channel_id)
        .ok_or_else(|| format!("no chat key for scope {channel_id}"))?;
    let key = cl
        .scope_keys
        .get(&channel_id)
        .and_then(|m| m.get(&id))
        .copied()
        .ok_or_else(|| format!("no chat key for scope {channel_id}"))?;
    let blob = e2e_seal_scope(body, &key)?;
    let mut request = ChatSend {
        text: blob,
        enc: true,
        key_id: id,
        client_msg_id: format!("e2e-{}", rand_hex(12)),
        ..ChatSend::default()
    };
    if channel_id != 0 {
        request.channel_id = channel_id.to_string();
    }
    write_msg(cl.conn.as_mut(), MSG_CHAT_SEND, &request)?;
    Ok(request)
}

/// Sends encrypted chat from `sender` and verifies correlated delivery to both
/// `receiver` and `sender`.
pub fn exchange_role_chat(
    sender: &mut Client,
    receiver: &mut Client,
    channel_id: i64,
    body: &str,
) -> Result<ChatBroadcast, String> {
    let request = send_role_chat(sender, channel_id, body)?;
    let sender_uid = sender.uid.clone();
    let sender_cid = sender.client_id.clone();
    let got = read_role_chat(
        receiver,
        &sender_uid,
        &sender_cid,
        channel_id,
        &request.client_msg_id,
        body,
        &[],
    )?;
    read_role_chat(
        sender,
        &sender_uid,
        &sender_cid,
        channel_id,
        &request.client_msg_id,
        body,
        &[],
    )?;
    Ok(got)
}

/// Reads chat events until the correlated encrypted message from
/// `(sender_uid, sender_client_id)` with `client_msg_id == ref_id` arrives and
/// decrypts to `body`, failing immediately if any `forbidden_refs` are observed.
pub fn read_role_chat(
    receiver: &mut Client,
    sender_uid: &str,
    sender_client_id: &str,
    channel_id: i64,
    ref_id: &str,
    body: &str,
    forbidden_refs: &[&str],
) -> Result<ChatBroadcast, String> {
    let deadline = Instant::now() + READ_TIMEOUT;
    let want_channel = if channel_id != 0 {
        channel_id.to_string()
    } else {
        String::new()
    };
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        let env = read_event(receiver, "chat", rem)?;
        let data_bytes = serde_json::to_vec(&env.data).map_err(|e| e.to_string())?;
        let mut got = ChatBroadcast::default();
        got.wire_decode(&data_bytes)?;
        if forbidden_refs.contains(&got.client_msg_id.as_str()) {
            return Err("rejected native chat reached the observer".to_owned());
        }
        if got.channel_id != want_channel
            || got.from_unique_id != sender_uid
            || got.from_client_id != sender_client_id
            || got.client_msg_id != ref_id
            || got.direct
        {
            continue;
        }
        if !got.enc || got.text == body || got.id <= 0 {
            return Err("correlated chat is not stored encrypted traffic".to_owned());
        }
        let Some(key) = receiver
            .scope_keys
            .get(&channel_id)
            .and_then(|m| m.get(&got.key_id))
            .copied()
        else {
            return Err("correlated chat uses an unavailable scope key".to_owned());
        };
        let plain = e2e_open_scope(&got.text, &key)
            .map_err(|_| "correlated chat did not decrypt to the sent body".to_owned())?;
        if plain != body {
            return Err("correlated chat did not decrypt to the sent body".to_owned());
        }
        return Ok(got);
    }
    Err("correlated encrypted chat not received".to_owned())
}

/// Verifies E2EE direct messages between Bob and Alice.
pub fn check_role_direct_chat(c: &mut CheckCtx) -> Result<(), String> {
    let alice_uid = c.alice.as_ref().ok_or("alice not connected")?.uid.clone();
    let bob_uid = c.bob.as_ref().ok_or("bob not connected")?.uid.clone();
    let bob_cid = c.bob.as_ref().ok_or("bob not connected")?.client_id.clone();

    let alice_pub = {
        let bob = c.bob.as_mut().ok_or("bob not connected")?;
        fetch_pub(bob, &alice_uid)?
    };
    let bob_pub = {
        let alice = c.alice.as_mut().ok_or("alice not connected")?;
        fetch_pub(alice, &bob_uid)?
    };

    let body = format!("direct-{}", rand_hex(8));
    let ref_id = format!("dm-{}", rand_hex(12));
    {
        let bob = c.bob.as_mut().ok_or("bob not connected")?;
        let blob = e2e_seal_dm(&body, &alice_pub, &bob.e2e_priv)?;
        write_msg(
            bob.conn.as_mut(),
            MSG_CHAT_SEND,
            &ChatSend {
                to_unique_id: alice_uid.clone(),
                text: blob,
                enc: true,
                client_msg_id: ref_id.clone(),
                ..ChatSend::default()
            },
        )?;
    }

    let alice = c.alice.as_mut().ok_or("alice not connected")?;
    let deadline = Instant::now() + READ_TIMEOUT;
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        let env = read_event(alice, "chat", rem)?;
        let data_bytes = serde_json::to_vec(&env.data).map_err(|e| e.to_string())?;
        let mut got = ChatBroadcast::default();
        got.wire_decode(&data_bytes)?;
        if got.client_msg_id != ref_id
            || got.from_unique_id != bob_uid
            || got.from_client_id != bob_cid
            || got.to_unique_id != alice_uid
        {
            continue;
        }
        if !got.direct || !got.enc || !got.e2e || got.text == body {
            return Err("correlated DM lacks encrypted direct routing".to_owned());
        }
        let plain = e2e_open_dm(&got.text, &bob_pub, &alice.e2e_priv)
            .map_err(|_| "correlated DM did not decrypt".to_owned())?;
        if plain != body {
            return Err("correlated DM did not decrypt".to_owned());
        }
        return Ok(());
    }
    Err("correlated DM not received".to_owned())
}

#[derive(Deserialize)]
struct ChatEditedEvent {
    #[serde(default)]
    message_id: i64,
    #[serde(default)]
    channel_id: i64,
    #[serde(default)]
    body: String,
    #[serde(default)]
    enc: bool,
    #[serde(default)]
    key_id: u32,
}

#[derive(Deserialize)]
struct ChatDeletedEvent {
    #[serde(default)]
    message_id: i64,
    #[serde(default)]
    channel_id: i64,
}

/// Verifies non-author delete rejection (code 6), encrypted author edit,
/// author delete, and scrubbed tombstone in history.
pub fn check_role_edit_delete(c: &mut CheckCtx) -> Result<(), String> {
    let channel_id = c.channel_id;
    let chat = {
        let alice = c.alice.as_mut().ok_or("alice not connected")?;
        let bob = c.bob.as_mut().ok_or("bob not connected")?;
        exchange_role_chat(alice, bob, channel_id, &format!("edit-{}", rand_hex(8)))?
    };

    // Non-author without ManageMessages cannot delete.
    {
        let bob = c.bob.as_mut().ok_or("bob not connected")?;
        write_msg(
            bob.conn.as_mut(),
            MSG_CHAT_DELETE,
            &ChatDelete {
                message_id: chat.id,
                ..ChatDelete::default()
            },
        )?;
        expect_role_native_error(bob.conn.as_mut(), MSG_CHAT_DELETE, 6, "")?;
    }

    let body = format!("edited-{}", rand_hex(8));
    {
        let alice = c.alice.as_mut().ok_or("alice not connected")?;
        let id = *alice
            .scope_latest
            .get(&channel_id)
            .ok_or("missing channel scope key")?;
        let key = alice
            .scope_keys
            .get(&channel_id)
            .and_then(|m| m.get(&id))
            .copied()
            .ok_or("missing channel scope key")?;
        let blob = e2e_seal_scope(&body, &key)?;
        write_msg(
            alice.conn.as_mut(),
            MSG_CHAT_EDIT,
            &ChatEdit {
                message_id: chat.id,
                new_text: blob,
                enc: true,
                key_id: id,
                expected_version: chat.version,
                ..ChatEdit::default()
            },
        )?;
    }

    {
        let bob = c.bob.as_mut().ok_or("bob not connected")?;
        let env = read_event(bob, "chat_edited", READ_TIMEOUT)?;
        let edited: ChatEditedEvent =
            serde_json::from_value(env.data).map_err(|e| e.to_string())?;
        let key = bob
            .scope_keys
            .get(&channel_id)
            .and_then(|m| m.get(&edited.key_id))
            .copied()
            .ok_or("edited message did not match the encrypted operation")?;
        let plain = e2e_open_scope(&edited.body, &key)
            .map_err(|_| "edited message did not match the encrypted operation".to_owned())?;
        if edited.message_id != chat.id
            || edited.channel_id != channel_id
            || !edited.enc
            || plain != body
        {
            return Err("edited message did not match the encrypted operation".to_owned());
        }
    }

    {
        let alice = c.alice.as_mut().ok_or("alice not connected")?;
        write_msg(
            alice.conn.as_mut(),
            MSG_CHAT_DELETE,
            &ChatDelete {
                message_id: chat.id,
                ..ChatDelete::default()
            },
        )?;
    }

    let bob = c.bob.as_mut().ok_or("bob not connected")?;
    let env = read_event(bob, "chat_deleted", READ_TIMEOUT)?;
    let deleted: ChatDeletedEvent = serde_json::from_value(env.data).map_err(|e| e.to_string())?;
    if deleted.message_id != chat.id || deleted.channel_id != channel_id {
        return Err("delete event names a different message".to_owned());
    }
    write_msg(
        bob.conn.as_mut(),
        MSG_CHAT_HISTORY,
        &ChatHistory {
            channel_id,
            limit: 100,
            ..ChatHistory::default()
        },
    )?;
    let f = read_of_type(bob, MSG_CHAT_HISTORY_RESPONSE, READ_TIMEOUT)?;
    let history: ChatHistoryResponse = decode(Some(&f)).map_err(|e| e.to_string())?;
    if history.channel_id != channel_id {
        return Err("history names another channel".to_owned());
    }
    for msg in &history.messages {
        if msg.id == chat.id {
            if !msg.deleted || !msg.body.is_empty() || !msg.body_enc.is_empty() || msg.key_id != 0 {
                return Err("deleted history retained message contents".to_owned());
            }
            return Ok(());
        }
    }
    Err("deleted message missing from history".to_owned())
}

// --- role_chat_rejection.go ---

/// Verifies a denied chat send returns the expected native error, leaves
/// channel history completely unchanged, and never reaches an authorized
/// observer before a subsequent marker message.
pub fn check_role_rejected_chat(
    cl: &mut Client,
    observer: &mut Client,
    channel_id: i64,
    code: u16,
    detail: &str,
) -> Result<(), String> {
    let before = role_scenario_history(cl, channel_id, &[])?;
    let request = send_role_chat(
        cl,
        channel_id,
        &format!("must-not-deliver-{}", rand_hex(12)),
    )?;
    read_role_chat_rejection(cl, &request, code, detail)?;
    let after = role_scenario_history(cl, channel_id, &[&request.client_msg_id])?;
    let same = before.messages.len() == after.messages.len()
        && before
            .messages
            .iter()
            .zip(after.messages.iter())
            .all(|(a, b)| {
                a.id == b.id
                    && a.version == b.version
                    && a.deleted == b.deleted
                    && a.body_enc == b.body_enc
                    && a.key_id == b.key_id
            });
    if !same {
        return Err("rejected native chat changed stored history".to_owned());
    }
    let body = format!("rejection-fence-{}", rand_hex(12));
    let marker = send_role_chat(observer, channel_id, &body)?;
    let obs_uid = observer.uid.clone();
    let obs_cid = observer.client_id.clone();
    read_role_chat(
        observer,
        &obs_uid,
        &obs_cid,
        channel_id,
        &marker.client_msg_id,
        &body,
        &[&request.client_msg_id],
    )?;
    Ok(())
}

/// Fetches full isolated channel history while failing if any `forbidden_refs`
/// chat echo arrives on the same stream.
pub fn role_scenario_history(
    cl: &mut Client,
    channel_id: i64,
    forbidden_refs: &[&str],
) -> Result<ChatHistoryResponse, String> {
    write_msg(
        cl.conn.as_mut(),
        MSG_CHAT_HISTORY,
        &ChatHistory {
            channel_id,
            limit: 100,
            ..ChatHistory::default()
        },
    )?;
    let f = read_role_rejection_frame(cl, MSG_CHAT_HISTORY_RESPONSE, forbidden_refs)?;
    let result: ChatHistoryResponse = decode(Some(&f)).map_err(|e| e.to_string())?;
    if result.channel_id != channel_id || result.messages.len() >= 100 {
        return Err(
            "rejection check requires the complete isolated test-channel history".to_owned(),
        );
    }
    for entry in &result.messages {
        if !entry.body.is_empty() {
            return Err("server returned plaintext history".to_owned());
        }
    }
    cl.install_scope_keys(channel_id, &result.keys, false);
    Ok(result)
}

/// Reads the `MsgError` for a rejected chat send, failing if a chat broadcast
/// carrying `request.client_msg_id` arrives beforehand.
pub fn read_role_chat_rejection(
    cl: &mut Client,
    request: &ChatSend,
    code: u16,
    detail: &str,
) -> Result<(), String> {
    let f = read_role_rejection_frame(cl, MSG_ERROR, &[&request.client_msg_id])?;
    let result: WireError = decode(Some(&f)).map_err(|e| e.to_string())?;
    validate_role_native_error(&result, MSG_CHAT_SEND, code, detail)
}

/// Reads frames until `want`, failing immediately on any chat broadcast
/// carrying a ref in `forbidden_refs` or on an unexpected `MsgError`.
/// Always clears the read deadline on exit.
pub fn read_role_rejection_frame(
    cl: &mut Client,
    want: MessageType,
    forbidden_refs: &[&str],
) -> Result<Frame, String> {
    cl.conn
        .set_read_deadline(Some(Instant::now() + READ_TIMEOUT))
        .map_err(|e| e.to_string())?;
    let res = (|| {
        loop {
            let f = read_frame_sync(cl.conn.as_mut())?;
            let got = MessageType(f.msg_type);
            if got == want {
                return Ok(f);
            }
            match got {
                MSG_PING => {
                    write_msg(cl.conn.as_mut(), MSG_PONG, &Pong)?;
                }
                MSG_CHANNEL_KEY => {
                    cl.capture_channel_key(&f);
                }
                MSG_EVENT => {
                    let event: EventEnvelope =
                        serde_json::from_slice(&f.payload).map_err(|e| e.to_string())?;
                    if event.kind != "chat" {
                        continue;
                    }
                    let data_bytes = serde_json::to_vec(&event.data).map_err(|e| e.to_string())?;
                    let mut chat = ChatBroadcast::default();
                    chat.wire_decode(&data_bytes)?;
                    if forbidden_refs.contains(&chat.client_msg_id.as_str()) {
                        return Err("rejected native chat was broadcast".to_owned());
                    }
                }
                MSG_ERROR => {
                    return Err("unexpected native error while fencing rejected chat".to_owned());
                }
                _ => {}
            }
        }
    })();
    clear_e2e_read_deadline(cl.conn.as_mut());
    res
}

/// Exercises the full native role session scenario: channel creation, joins,
/// channel/global/DM chat, history, edit/delete, denied delete, live
/// SendMessages revocation & regrant, slow mode & recovery, and role files.
pub fn check_role_native_session_traffic(
    s: &mut RoleScenario,
    c: &mut CheckCtx,
) -> Result<(), String> {
    let policy = s.policy()?;
    let preflight: RoleChannelState = e2e_query_json(
        &mut s.query,
        "channelquery",
        Some(&RoleChannelQuery {
            kind: ChannelChangeKind::CREATE,
            channel_id: 0,
        }),
    )?;
    if preflight.revision != s.revision
        || !preflight.can_create_permanent
        || !preflight.can_manage_access
        || preflight.everyone_id != policy.everyone_id
    {
        return Err("native channel preflight differs from owner policy".to_owned());
    }
    let mut settings = preflight.settings;
    settings.name = format!("e2e-native-{}", rand_hex(8));
    let mut access = ChannelPolicy {
        overrides: [
            Capability::VIEW_CHANNEL,
            Capability::CONNECT,
            Capability::READ_HISTORY,
            Capability::SEND_MESSAGES,
        ]
        .into_iter()
        .map(|cap| RoleOverride {
            role_id: policy.everyone_id,
            user_id: 0,
            capability: cap,
            effect: OverrideEffect::ALLOW,
        })
        .collect(),
        ..ChannelPolicy::default()
    };
    let created = s.change_channel(RoleChannelChange {
        kind: ChannelChangeKind::CREATE,
        channel_type: 2,
        settings: Some(settings.clone()),
        access: Some(RoleChannelAccess {
            synced: false,
            overrides: access.overrides.clone(),
        }),
        ..RoleChannelChange::default()
    })?;
    s.halted = true;
    c.channel_id = created.channel_id;
    access.channel_id = created.channel_id;
    let saved: RoleChannelState = e2e_query_json(
        &mut s.query,
        "channelquery",
        Some(&RoleChannelQuery {
            kind: ChannelChangeKind::EDIT,
            channel_id: c.channel_id,
        }),
    )
    .map_err(|e| format!("inspect native test channel {}: {e}", c.channel_id))?;
    if saved.revision != s.revision
        || saved.channel_id != c.channel_id
        || saved.settings.name != settings.name
    {
        return Err(format!(
            "native test channel {} identity not verified; cleanup not attempted",
            c.channel_id
        ));
    }
    s.halted = false;

    let body_res: Result<(), String> = (|| {
        let channel_id = c.channel_id;
        for slot in [c.alice.as_mut(), c.bob.as_mut(), c.guest.as_mut()] {
            let cl = slot.ok_or("client not connected")?;
            write_msg(
                cl.conn.as_mut(),
                MSG_JOIN_CHANNEL,
                &JoinChannel {
                    channel_id,
                    ..JoinChannel::default()
                },
            )?;
            let cid = cl.client_id.clone();
            wait_for_role_membership(cl, &cid, channel_id)
                .map_err(|e| format!("native join: {e}"))?;
        }

        // Channel and guest traffic.
        {
            let alice = c.alice.as_mut().unwrap();
            let bob = c.bob.as_mut().unwrap();
            exchange_role_chat(alice, bob, channel_id, &format!("channel-{}", rand_hex(8)))?;
        }
        {
            let guest = c.guest.as_mut().unwrap();
            let bob = c.bob.as_mut().unwrap();
            exchange_role_chat(guest, bob, channel_id, &format!("channel-{}", rand_hex(8)))?;
        }
        {
            let bob = c.bob.as_mut().unwrap();
            let guest = c.guest.as_mut().unwrap();
            exchange_role_chat(bob, guest, channel_id, &format!("channel-{}", rand_hex(8)))?;
        }

        check_role_direct_chat(c)?;
        {
            let alice = c.alice.as_mut().unwrap();
            let bob = c.bob.as_mut().unwrap();
            exchange_role_chat(alice, bob, 0, &format!("global-{}", rand_hex(8)))?;
        }
        {
            let alice = c.alice.as_mut().unwrap();
            let bob = c.bob.as_mut().unwrap();
            check_chat_history(alice, bob, channel_id)?;
        }
        check_role_edit_delete(c)?;

        check_denied_role_channel_delete(s, c.alice.as_mut().unwrap(), channel_id)?;
        check_denied_role_channel_delete(s, c.guest.as_mut().unwrap(), channel_id)?;

        // Live SendMessages deny -> reject bob & guest.
        for ov in &mut access.overrides {
            if ov.capability == Capability::SEND_MESSAGES {
                ov.effect = OverrideEffect::DENY;
            }
        }
        access.overrides.push(RoleOverride {
            role_id: 0,
            user_id: s.alice.user_id,
            capability: Capability::SEND_MESSAGES,
            effect: OverrideEffect::ALLOW,
        });
        s.change_role(RoleChange {
            kind: RoleChangeKind::CHANNEL_ACCESS_SET,
            channel: access.clone(),
            ..RoleChange::default()
        })?;
        {
            let bob = c.bob.as_mut().unwrap();
            let alice = c.alice.as_mut().unwrap();
            check_role_rejected_chat(bob, alice, channel_id, 4, "")?;
        }
        {
            let guest = c.guest.as_mut().unwrap();
            let alice = c.alice.as_mut().unwrap();
            check_role_rejected_chat(guest, alice, channel_id, 4, "")?;
        }

        // Regrant Bob -> succeeds; guest still rejected.
        access.overrides.push(RoleOverride {
            role_id: 0,
            user_id: s.bob.user_id,
            capability: Capability::SEND_MESSAGES,
            effect: OverrideEffect::ALLOW,
        });
        s.change_role(RoleChange {
            kind: RoleChangeKind::CHANNEL_ACCESS_SET,
            channel: access.clone(),
            ..RoleChange::default()
        })?;
        {
            let bob = c.bob.as_mut().unwrap();
            let alice = c.alice.as_mut().unwrap();
            exchange_role_chat(
                bob,
                alice,
                channel_id,
                &format!("member-allow-{}", rand_hex(8)),
            )?;
        }
        {
            let guest = c.guest.as_mut().unwrap();
            let alice = c.alice.as_mut().unwrap();
            check_role_rejected_chat(guest, alice, channel_id, 4, "")?;
        }

        // Slow mode & recovery.
        for ov in &mut access.overrides {
            if ov.capability == Capability::SEND_MESSAGES {
                ov.effect = OverrideEffect::ALLOW;
            }
        }
        s.change_role(RoleChange {
            kind: RoleChangeKind::CHANNEL_ACCESS_SET,
            channel: access.clone(),
            ..RoleChange::default()
        })?;
        let mut settings = saved.settings;
        settings.slow_mode_seconds = 30;
        s.change_channel(RoleChannelChange {
            kind: ChannelChangeKind::EDIT,
            channel_id,
            settings: Some(settings.clone()),
            ..RoleChannelChange::default()
        })?;
        {
            let guest = c.guest.as_mut().unwrap();
            let bob = c.bob.as_mut().unwrap();
            exchange_role_chat(
                guest,
                bob,
                channel_id,
                &format!("slow-first-{}", rand_hex(8)),
            )?;
        }
        {
            let guest = c.guest.as_mut().unwrap();
            let alice = c.alice.as_mut().unwrap();
            check_role_rejected_chat(guest, alice, channel_id, 2, "slow mode")?;
        }
        settings.slow_mode_seconds = 0;
        s.change_channel(RoleChannelChange {
            kind: ChannelChangeKind::EDIT,
            channel_id,
            settings: Some(settings),
            ..RoleChannelChange::default()
        })?;
        {
            let guest = c.guest.as_mut().unwrap();
            let bob = c.bob.as_mut().unwrap();
            exchange_role_chat(
                guest,
                bob,
                channel_id,
                &format!("slow-recovered-{}", rand_hex(8)),
            )?;
        }
        check_role_files(s, c, access)
    })();

    c.close();
    let cleanup_res = if s.halted {
        Err(format!(
            "inspect native test channel {}; cleanup not attempted after an uncertain write",
            c.channel_id
        ))
    } else {
        s.change_channel(RoleChannelChange {
            kind: ChannelChangeKind::DELETE,
            channel_id: c.channel_id,
            ..RoleChannelChange::default()
        })
        .map(|_| ())
    };
    join_errors(body_res, cleanup_res)
}
