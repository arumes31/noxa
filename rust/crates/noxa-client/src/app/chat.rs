//! Channel/global chat history, mutations & ACKs, typing/receipt activity,
//! custom emojis, moderation filters, client-side search, subscriptions, and
//! plaintext / Argon2id+secretbox encrypted transcript exports
//! (port of `client/chat.go`, `client/chat_ack.go`, `client/chat_activity.go`,
//! `client/chat_emoji.go`, `client/chat_export.go`, `client/chat_filters.go`,
//! `client/chat_search.go`, and `client/chat_subscriptions.go`).

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use argon2::{Algorithm, Argon2, Params, Version};
use noxa_netproto::{
    ChannelKey, ChannelSubscribe, ChatAccepted, ChatDelete, ChatDelivered, ChatEdit, ChatFilterGet,
    ChatFilterResponse, ChatFilterSet, ChatHistory, ChatHistoryEntry, ChatHistoryResponse,
    ChatMutationSaved, ChatPin, ChatPins, ChatPinsResponse, ChatReact, ChatRead, ChatSend,
    EmojiData, EmojiGet, EmojiList, EmojiListResponse, MSG_CHANNEL_SUBSCRIBE, MSG_CHAT_ACCEPTED,
    MSG_CHAT_DELETE, MSG_CHAT_DELIVERED, MSG_CHAT_EDIT, MSG_CHAT_FILTER_GET,
    MSG_CHAT_FILTER_RESPONSE, MSG_CHAT_FILTER_SET, MSG_CHAT_HISTORY, MSG_CHAT_HISTORY_RESPONSE,
    MSG_CHAT_MUTATION_SAVED, MSG_CHAT_PIN, MSG_CHAT_PINS, MSG_CHAT_PINS_RESPONSE, MSG_CHAT_REACT,
    MSG_CHAT_READ, MSG_CHAT_SEND, MSG_EMOJI_DATA, MSG_EMOJI_DELETE, MSG_EMOJI_GET, MSG_EMOJI_LIST,
    MSG_EMOJI_LIST_RESPONSE, MSG_EMOJI_RENAME, MSG_EMOJI_UPLOAD, MSG_TYPING, MessageType,
    SubscriptionState, Typing, WireEncode, decode,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use zeroize::Zeroizing;

use crate::e2ee::nacl::{NACL_NONCE_LEN, random_bytes, secretbox_open, secretbox_seal};
use crate::e2ee::{
    ChatExportResult, DECRYPT_FAILED_TEXT, MISSING_KEY_TEXT, REFUSED_KEY_TEXT, REFUSED_PLAIN_TEXT,
    chat_export_line, dm_export_messages, is_canonical_uuid, open_scope, parse_dm_public_key,
    seal_scope,
};
use crate::fs_util::write_private_file_atomic;
use crate::ratchet::new_client_msg_id;
use crate::runtime::{ConnError, ConnManager};

use super::App;
use super::assets::mutate_asset_on;

// --- Constants ---------------------------------------------------------------

/// Page size used by client-side search & export scanning (`chatSearchPage`).
pub const CHAT_SEARCH_PAGE: i64 = 200;

/// Default scan limit for client-side search (`chatSearchDefaultMax`).
pub const CHAT_SEARCH_DEFAULT_MAX: usize = 2000;

/// Default scan limit for full-history transcript export (`chatExportDefaultMax`).
pub const CHAT_EXPORT_DEFAULT_MAX: usize = 100_000;

/// Magic header for encrypted `.noxachat` exports (`exportMagic`).
pub const EXPORT_MAGIC: &[u8] = b"VOICXCHAT1";

/// Salt length for encrypted `.noxachat` exports (`exportSaltLen`).
pub const EXPORT_SALT_LEN: usize = 16;

/// Error when a legacy DM to a multi-device peer is rejected because this
/// desktop has not been confirmed yet (`errDeviceUnconfirmed` in
/// `client/dm_binding.go`).
pub const ERR_DEVICE_UNCONFIRMED: &str = "this desktop is not confirmed for direct messages yet; confirm it under \"PWA / Mobile login\" on your first noXa device";

/// Argon2id parameters matching Go's `exportArgonTime/Memory/Threads`.
pub const EXPORT_ARGON_TIME: u32 = 1;
pub const EXPORT_ARGON_MEMORY_KIB: u32 = 64 * 1024;
pub const EXPORT_ARGON_THREADS: u32 = 4;

/// Result of a client-side history search (`ChatSearchResult`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChatSearchResult {
    pub messages: Vec<ChatHistoryEntry>,
    pub scanned: usize,
    pub undecryptable: usize,
    pub complete: bool,
}

/// Progress event payload for tab-bound search/export scans (`chatScanProgress`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatScanProgress {
    pub request_id: String,
    pub scanned: usize,
}

// --- History Decryption & Archival Key Installation (`client/chat.go`) -------

/// Installs archival scope keys bundled with a history/pins/discussion page
/// without advancing the send generation, records permanently refused key IDs,
/// and returns the refused set (`installPageKeys`).
pub fn install_page_keys(
    cm: &ConnManager,
    scope: i64,
    keys: &[ChannelKey],
    refused_ids: &[u32],
) -> HashSet<u32> {
    cm.install_archival_keys(scope, keys);
    cm.scope_keys().mark_refused(scope, refused_ids);
    refused_ids.iter().copied().collect()
}

/// Decrypts one stored [`ChatHistoryEntry`] in place, stripping `body_enc`,
/// `key_id`, and server-supplied `enc_verified`/`enc_mode`/`protocol` on every
/// path (`openChatEntry`).
pub fn open_chat_entry(
    cm: &ConnManager,
    scope: i64,
    entry: &mut ChatHistoryEntry,
    refused: &HashSet<u32>,
) {
    let body_enc = std::mem::take(&mut entry.body_enc);
    let key_id = std::mem::take(&mut entry.key_id);
    entry.enc_verified = false;
    entry.enc_mode.clear();
    entry.protocol.clear();

    if entry.deleted {
        entry.body.clear();
        return;
    }
    if body_enc.is_empty() && !entry.body.is_empty() {
        entry.body = REFUSED_PLAIN_TEXT.to_owned();
        return;
    }
    if refused.contains(&key_id) {
        entry.body = REFUSED_KEY_TEXT.to_owned();
        return;
    }
    let Some(key) = cm.scope_keys().get(scope, key_id) else {
        entry.body = MISSING_KEY_TEXT.to_owned();
        return;
    };
    match open_scope(&body_enc, &key) {
        Ok(plain) => {
            entry.body = plain;
            entry.enc_verified = true;
            entry.enc_mode = "server".to_owned();
        }
        Err(_) => {
            entry.body = DECRYPT_FAILED_TEXT.to_owned();
        }
    }
}

/// Requests one page of chat history on `cm` and decrypts all entries in place
/// (`chatHistoryRequest`).
pub async fn chat_history_request(
    cm: &ConnManager,
    req: ChatHistory,
) -> Result<ChatHistoryResponse, String> {
    let channel_id = req.channel_id;
    let frame = cm
        .request(
            MSG_CHAT_HISTORY,
            MSG_CHAT_HISTORY_RESPONSE,
            &req,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    let mut resp = decode::<ChatHistoryResponse>(Some(&frame)).map_err(|e| e.to_string())?;
    let refused = install_page_keys(cm, channel_id, &resp.keys, &resp.refused);
    for msg in &mut resp.messages {
        open_chat_entry(cm, channel_id, msg, &refused);
    }
    resp.keys.clear();
    Ok(resp)
}

/// Fetches one history page on `cm` (`chatHistoryWith`).
pub async fn chat_history_with(
    cm: &ConnManager,
    channel_id: i64,
    before_id: i64,
    limit: i64,
) -> Result<ChatHistoryResponse, String> {
    chat_history_request(
        cm,
        ChatHistory {
            channel_id,
            before_id,
            limit,
            ..Default::default()
        },
    )
    .await
}

// --- Chat Mutation & Send Acknowledgements (`client/chat_ack.go`) ------------

/// Writes a chat edit/delete/pin/react mutation, awaiting and validating
/// `ChatMutationSaved` when `acknowledge` is true (`writeChatMutation`).
pub async fn write_chat_mutation<T: WireEncode>(
    cm: &ConnManager,
    kind: MessageType,
    message_id: i64,
    msg: &T,
    acknowledge: bool,
) -> Result<(), String> {
    if !acknowledge {
        return cm.write(kind, msg).await.map_err(|e| e.to_string());
    }
    let frame = cm
        .request(kind, MSG_CHAT_MUTATION_SAVED, msg, Duration::from_secs(15))
        .await
        .map_err(|e| e.to_string())?;
    let saved = decode::<ChatMutationSaved>(Some(&frame)).map_err(|e| e.to_string())?;
    if saved.operation != kind || saved.message_id != message_id {
        return Err(
            "chat acknowledgement does not match the request; refresh before retrying".to_owned(),
        );
    }
    Ok(())
}

/// What went wrong with a send, and whether the server refused the message. An
/// unknown (1) or internal (5) failure may come after it was stored.
fn send_failure(err: &ConnError) -> (String, bool) {
    let refused = matches!(err, ConnError::Server(e) if !matches!(e.code, 0 | 1 | 5));
    (err.to_string(), refused)
}

/// Sends a `ChatSend` frame pinned to `epoch`, awaiting and validating
/// `ChatAccepted` in role mode while preserving structured [`ConnError`]
/// rejections (`sendChatAcknowledgedOn`).
pub(crate) async fn send_chat_acknowledged_raw_on(
    cm: &ConnManager,
    epoch: u64,
    mut msg: ChatSend,
) -> Result<(), ConnError> {
    if !cm.is_epoch_active(epoch) {
        return Err(ConnError::NotConnected);
    }
    msg.ack_requested = cm.uses_role_authorization();
    if !msg.ack_requested {
        return cm.write_on(epoch, MSG_CHAT_SEND, &msg).await;
    }
    let frame = cm
        .request_on(
            epoch,
            MSG_CHAT_SEND,
            MSG_CHAT_ACCEPTED,
            &msg,
            Duration::from_secs(15),
        )
        .await?;
    let accepted =
        decode::<ChatAccepted>(Some(&frame)).map_err(|e| ConnError::Protocol(e.to_string()))?;
    if !accepted.matches(&msg) {
        return Err(ConnError::Protocol(
            "send acknowledgement does not match the message; check history before retrying"
                .to_owned(),
        ));
    }
    Ok(())
}

/// Sends a `ChatSend` frame pinned to `epoch`, awaiting and validating
/// `ChatAccepted` in role mode (`sendChatAcknowledgedOn`).
pub async fn send_chat_acknowledged_on(
    cm: &ConnManager,
    epoch: u64,
    msg: ChatSend,
) -> Result<(), String> {
    send_chat_acknowledged_raw_on(cm, epoch, msg)
        .await
        .map_err(|e| e.to_string())
}

/// Validates a caller-supplied composer operation ID (`validOperationID`).
#[must_use]
pub fn valid_operation_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
}

// --- Client-Side Search & Export Paging (`client/chat_search.go`) ------------

/// Pages a scope's history backwards from newest, decrypting every page with
/// bundled archival keys and calling `visit` on each entry (`chatScanWith`).
pub async fn chat_scan_with<F>(
    cm: &ConnManager,
    channel_id: i64,
    max_messages: usize,
    progress_event: &str,
    request_id: &str,
    mut visit: F,
) -> Result<(usize, bool), String>
where
    F: FnMut(ChatHistoryEntry),
{
    let mut scanned = 0usize;
    let mut before: i64 = 0;
    while scanned < max_messages {
        let remaining = i64::try_from(max_messages - scanned).unwrap_or(i64::MAX);
        let page_size = CHAT_SEARCH_PAGE.min(remaining);
        let resp = match chat_history_with(cm, channel_id, before, page_size).await {
            Ok(r) => r,
            Err(err) => {
                if scanned == 0 {
                    return Err(err);
                }
                return Ok((scanned, false));
            }
        };
        if resp.messages.is_empty() {
            return Ok((scanned, true));
        }
        let page_len = resp.messages.len();
        let next_before = resp.messages.last().map_or(0, |m| m.id);
        for entry in resp.messages {
            if scanned >= max_messages {
                return Ok((scanned, false));
            }
            scanned += 1;
            visit(entry);
        }
        if before != 0 && next_before >= before {
            return Ok((scanned, false));
        }
        before = next_before;
        if i64::try_from(page_len).unwrap_or(i64::MAX) < page_size {
            return Ok((scanned, true));
        }
        if !progress_event.is_empty() {
            if request_id.is_empty() {
                cm.emit(progress_event, json!(scanned));
            } else if let Ok(val) = serde_json::to_value(ChatScanProgress {
                request_id: request_id.to_owned(),
                scanned,
            }) {
                cm.emit(progress_event, val);
            }
        }
    }
    Ok((scanned, false))
}

// --- Plaintext & Encrypted Transcript Export (`client/chat_export.go`) -------

/// Ensures a plaintext transcript path ends in `.txt` (`textExportPath`).
#[must_use]
pub fn text_export_path(path: &Path) -> PathBuf {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
    {
        return path.to_path_buf();
    }
    let mut os = path.as_os_str().to_os_string();
    os.push(".txt");
    PathBuf::from(os)
}

/// Writes a plaintext transcript to `chosen` (or `chosen + ".txt"`). When the
/// extension is rewritten, uses `O_EXCL` so an existing `.txt` file that the
/// dialog did not confirm overwriting is never clobbered (`writeTextExport`).
pub fn write_text_export(chosen: &Path, contents: &str) -> Result<PathBuf, String> {
    let path = text_export_path(chosen);
    if path == chosen {
        write_private_file_atomic(&path, contents.as_bytes()).map_err(|e| e.to_string())?;
        return Ok(path);
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = match opts.open(&path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let base = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("export.txt");
            return Err(format!("{base} already exists; choose a .txt file name"));
        }
        Err(err) => return Err(err.to_string()),
    };
    let write_res = f.write_all(contents.as_bytes()).and_then(|()| f.sync_all());
    drop(f);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&path);
        return Err(err.to_string());
    }
    Ok(path)
}

fn derive_export_key(passphrase: &str, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, String> {
    let params = Params::new(
        EXPORT_ARGON_MEMORY_KIB,
        EXPORT_ARGON_TIME,
        EXPORT_ARGON_THREADS,
        Some(32),
    )
    .map_err(|e| e.to_string())?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon2
        .hash_password_into(passphrase.as_bytes(), salt, &mut *key)
        .map_err(|e| e.to_string())?;
    Ok(key)
}

/// Seals a chat transcript with Argon2id + NaCl `secretbox` (`VOICXCHAT1`
/// container format, byte-for-byte compatible with Go's `sealExport`).
pub fn seal_export(contents: &str, passphrase: &str) -> Result<Vec<u8>, String> {
    if passphrase.is_empty() {
        return Err("a passphrase is required for an encrypted export".to_owned());
    }
    let salt = random_bytes::<EXPORT_SALT_LEN>()?;
    let nonce = random_bytes::<NACL_NONCE_LEN>()?;
    let key = derive_export_key(passphrase, &salt)?;
    let sealed = secretbox_seal(contents.as_bytes(), &nonce, &key);
    let mut out =
        Vec::with_capacity(EXPORT_MAGIC.len() + EXPORT_SALT_LEN + NACL_NONCE_LEN + sealed.len());
    out.extend_from_slice(EXPORT_MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Opens a `VOICXCHAT1` encrypted chat export (`openExport`).
pub fn open_export(blob: &[u8], passphrase: &str) -> Result<String, String> {
    let head = EXPORT_MAGIC.len() + EXPORT_SALT_LEN + NACL_NONCE_LEN;
    if blob.len() < head || &blob[..EXPORT_MAGIC.len()] != EXPORT_MAGIC {
        return Err("not a noxa encrypted chat export".to_owned());
    }
    let salt = &blob[EXPORT_MAGIC.len()..EXPORT_MAGIC.len() + EXPORT_SALT_LEN];
    let nonce: [u8; NACL_NONCE_LEN] = blob[EXPORT_MAGIC.len() + EXPORT_SALT_LEN..head]
        .try_into()
        .map_err(|_| "not a noxa encrypted chat export".to_owned())?;
    let key = derive_export_key(passphrase, salt)?;
    let plain = secretbox_open(&blob[head..], &nonce, &key)
        .ok_or_else(|| "wrong passphrase or corrupt export".to_owned())?;
    String::from_utf8(plain.to_vec()).map_err(|_| "wrong passphrase or corrupt export".to_owned())
}

// --- Connection-scoped helpers -----------------------------------------------

async fn chat_edit_message_with(
    cm: &ConnManager,
    channel_id: i64,
    message_id: i64,
    new_text: &str,
    expected_version: u64,
) -> Result<(), String> {
    let Some((key_id, key)) = cm.scope_keys().current(channel_id) else {
        return Err("no chat key for this channel yet".to_owned());
    };
    let blob = seal_scope(new_text, &key)?;
    let ack = cm.uses_role_authorization();
    let msg = ChatEdit {
        ack_requested: ack,
        message_id,
        new_text: blob,
        enc: true,
        key_id,
        expected_version,
    };
    write_chat_mutation(cm, MSG_CHAT_EDIT, message_id, &msg, ack).await
}

async fn chat_delete_message_with(cm: &ConnManager, message_id: i64) -> Result<(), String> {
    let ack = cm.uses_role_authorization();
    let msg = ChatDelete {
        ack_requested: ack,
        message_id,
    };
    write_chat_mutation(cm, MSG_CHAT_DELETE, message_id, &msg, ack).await
}

async fn chat_pin_message_with(
    cm: &ConnManager,
    channel_id: i64,
    message_id: i64,
    pinned: bool,
) -> Result<(), String> {
    let ack = cm.uses_role_authorization();
    let msg = ChatPin {
        ack_requested: ack,
        channel_id,
        message_id,
        pinned,
    };
    write_chat_mutation(cm, MSG_CHAT_PIN, message_id, &msg, ack).await
}

async fn chat_pins_with(cm: &ConnManager, channel_id: i64) -> Result<ChatPinsResponse, String> {
    let frame = cm
        .request(
            MSG_CHAT_PINS,
            MSG_CHAT_PINS_RESPONSE,
            &ChatPins { channel_id },
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    let mut resp = decode::<ChatPinsResponse>(Some(&frame)).map_err(|e| e.to_string())?;
    let refused = install_page_keys(cm, channel_id, &resp.keys, &resp.refused);
    for pin in &mut resp.pins {
        if let Some(ref mut msg) = pin.message {
            open_chat_entry(cm, channel_id, msg, &refused);
        }
    }
    resp.keys.clear();
    Ok(resp)
}

async fn chat_react_with(cm: &ConnManager, message_id: i64, emoji: &str) -> Result<(), String> {
    let ack = cm.uses_role_authorization();
    let msg = ChatReact {
        ack_requested: ack,
        message_id,
        emoji: emoji.to_owned(),
    };
    write_chat_mutation(cm, MSG_CHAT_REACT, message_id, &msg, ack).await
}

async fn chat_search_with(
    cm: &ConnManager,
    request_id: &str,
    channel_id: i64,
    query: &str,
    max_messages: usize,
) -> Result<ChatSearchResult, String> {
    let q = query.trim().to_lowercase();
    let cap = if max_messages == 0 {
        CHAT_SEARCH_DEFAULT_MAX
    } else {
        max_messages
    };
    let mut out = Vec::new();
    let mut undecryptable = 0usize;
    let (scanned, complete) = chat_scan_with(
        cm,
        channel_id,
        cap,
        "chatsearch:progress",
        request_id,
        |entry| {
            if entry.deleted {
                return;
            }
            if !entry.enc_verified {
                undecryptable += 1;
                return;
            }
            if !q.is_empty() && entry.body.to_lowercase().contains(&q) {
                out.push(entry);
            }
        },
    )
    .await?;
    Ok(ChatSearchResult {
        messages: out,
        scanned,
        undecryptable,
        complete,
    })
}

async fn chat_export_history_with(
    cm: &ConnManager,
    request_id: &str,
    channel_id: i64,
    max_messages: usize,
) -> Result<ChatExportResult, String> {
    let cap = if max_messages == 0 {
        CHAT_EXPORT_DEFAULT_MAX
    } else {
        max_messages
    };
    let mut lines = Vec::new();
    let mut undecryptable = 0usize;
    let (scanned, complete) = chat_scan_with(
        cm,
        channel_id,
        cap,
        "chatexport:progress",
        request_id,
        |entry| {
            if !entry.deleted && !entry.enc_verified {
                undecryptable += 1;
            }
            let mode = if entry.enc_verified { "server" } else { "" };
            lines.push(chat_export_line(&entry, mode));
        },
    )
    .await?;
    lines.reverse();
    if !complete || undecryptable > 0 {
        let reach = if complete {
            "complete"
        } else {
            "TRUNCATED at the export limit"
        };
        lines.insert(
            0,
            format!(
                "# noXa export — {scanned} messages, {undecryptable} unreadable (no key), {reach}"
            ),
        );
    }
    let text = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    Ok(ChatExportResult {
        text,
        messages: scanned,
        undecryptable,
        complete,
    })
}

async fn emoji_list_on(cm: &ConnManager) -> Result<EmojiListResponse, String> {
    let frame = cm
        .request(
            MSG_EMOJI_LIST,
            MSG_EMOJI_LIST_RESPONSE,
            &EmojiList,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<EmojiListResponse>(Some(&frame)).map_err(|e| e.to_string())
}

async fn emoji_get_on(cm: &ConnManager, name: &str) -> Result<EmojiData, String> {
    let frame = cm
        .request(
            MSG_EMOJI_GET,
            MSG_EMOJI_DATA,
            &EmojiGet {
                name: name.to_owned(),
            },
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    let resp = decode::<EmojiData>(Some(&frame)).map_err(|e| e.to_string())?;
    if resp.data_base64.is_empty() {
        return Err("emoji not found".to_owned());
    }
    Ok(resp)
}

async fn chat_filter_get_on(cm: &ConnManager) -> Result<ChatFilterResponse, String> {
    let frame = cm
        .request(
            MSG_CHAT_FILTER_GET,
            MSG_CHAT_FILTER_RESPONSE,
            &ChatFilterGet,
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<ChatFilterResponse>(Some(&frame)).map_err(|e| e.to_string())
}

async fn chat_filter_set_on(
    cm: &ConnManager,
    word_filter: &str,
    link_blacklist: &str,
    link_whitelist: &str,
) -> Result<ChatFilterResponse, String> {
    let req = ChatFilterSet {
        word_filter: Some(word_filter.to_owned()),
        link_blacklist: Some(link_blacklist.to_owned()),
        link_whitelist: Some(link_whitelist.to_owned()),
    };
    let frame = cm
        .request(
            MSG_CHAT_FILTER_SET,
            MSG_CHAT_FILTER_RESPONSE,
            &req,
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<ChatFilterResponse>(Some(&frame)).map_err(|e| e.to_string())
}

pub(crate) fn subscriptions_from_cm(cm: &ConnManager) -> Vec<i64> {
    let raw = cm.last_subscriptions();
    if raw.is_empty() {
        return Vec::new();
    }
    let frame =
        noxa_netproto::Frame::new(noxa_netproto::MSG_SUBSCRIPTION_STATE.0, raw.into_bytes());
    decode::<SubscriptionState>(Some(&frame))
        .map(|st| st.channel_ids)
        .unwrap_or_default()
}

// --- App Chat API ------------------------------------------------------------

impl App {
    // --- Send Chat (`client/app.go`) ---

    /// Sends a chat message on the active tab (`SendChat`).
    pub async fn send_chat(&self, scope: &str, target: &str, text: &str) -> Result<(), String> {
        self.send_chat_reply(scope, target, text, 0).await
    }

    /// Sends a chat reply on the active tab (`SendChatReply`).
    pub async fn send_chat_reply(
        &self,
        scope: &str,
        target: &str,
        text: &str,
        reply_to_id: i64,
    ) -> Result<(), String> {
        if text.is_empty() {
            return Err("empty message".to_owned());
        }
        let cm = self.require_cm()?;
        self.send_chat_with(&cm, scope, target, text, reply_to_id)
            .await
    }

    /// Sends a chat message bound to `tab_id` (`SendChatForTab`).
    pub async fn send_chat_for_tab(
        &self,
        tab_id: &str,
        scope: &str,
        target: &str,
        text: &str,
    ) -> Result<(), String> {
        self.send_chat_reply_for_tab(tab_id, scope, target, text, 0)
            .await
    }

    /// Sends a chat reply bound to `tab_id` (`SendChatReplyForTab`).
    pub async fn send_chat_reply_for_tab(
        &self,
        tab_id: &str,
        scope: &str,
        target: &str,
        text: &str,
        reply_to_id: i64,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        self.send_chat_with(&cm, scope, target, text, reply_to_id)
            .await
    }

    /// Sends a chat message on `tab_id` under a stable composer `operation_id`,
    /// tracking uncertain new-protocol direct sends in the tab's outbox
    /// (`SendChatOperationForTab`).
    pub async fn send_chat_operation_for_tab(
        &self,
        tab_id: &str,
        scope: &str,
        target: &str,
        text: &str,
        reply_to_id: i64,
        operation_id: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        let ratchet_on = self.is_ratchet_configured(&cm);
        let tracked = scope == "direct" && ratchet_on && valid_operation_id(operation_id);
        let store_res = if tracked {
            Some(self.outbox_store(&cm))
        } else {
            None
        };
        let ttl = if scope == "direct" {
            self.dm_disappearing_ttl(&cm, target)
        } else {
            0
        };
        let mut pre_send_guard = None;
        if let Some(Ok(ref store)) = store_res {
            match self.begin_outbox_operation(&cm, store, scope, target, text, operation_id, ttl) {
                Ok(guard) => pre_send_guard = Some(guard),
                Err(super::chat_tools::OutboxBeginError::AlreadySending) => {
                    return Err("sending has started; check history".to_owned());
                }
                Err(super::chat_tools::OutboxBeginError::Storage) => {}
            }
        }
        let send_res = self
            .send_chat_operation_ttl(&cm, scope, target, text, reply_to_id, operation_id, ttl)
            .await;
        if tracked {
            let previous = pre_send_guard
                .take()
                .map(super::chat_tools::OutboxSendGuard::release);
            match send_res {
                Ok(()) => {
                    if let Some(Ok(store)) = store_res {
                        self.forget_outbox_operation(&store, operation_id);
                    }
                    return Ok(());
                }
                Err((mut msg, uncertain)) => {
                    if uncertain {
                        let keep_err = match store_res {
                            Some(Ok(store)) => self
                                .keep_outbox_operation(
                                    &cm,
                                    &store,
                                    scope,
                                    target,
                                    text,
                                    operation_id,
                                    &msg,
                                    ttl,
                                )
                                .err(),
                            Some(Err(e)) => Some(e),
                            None => None,
                        };
                        if let Some(se) = keep_err {
                            msg.push_str(
                                " (it could not be kept in the outbox for a later retry: ",
                            );
                            msg.push_str(&se);
                            msg.push(')');
                        }
                    } else if let Some(Ok(store)) = store_res {
                        match previous {
                            Some(Some(prev)) => {
                                self.restore_outbox_operation(&store, operation_id, prev);
                            }
                            Some(None) => {
                                self.forget_outbox_operation(&store, operation_id);
                            }
                            None => {}
                        }
                    }
                    return Err(msg);
                }
            }
        }
        send_res.map_err(|(msg, _)| msg)
    }

    pub(crate) async fn send_chat_with(
        &self,
        cm: &Arc<ConnManager>,
        scope: &str,
        target: &str,
        text: &str,
        reply_to_id: i64,
    ) -> Result<(), String> {
        let ttl = if scope == "direct" {
            self.dm_disappearing_ttl(cm, target)
        } else {
            0
        };
        self.send_chat_operation_ttl(cm, scope, target, text, reply_to_id, "", ttl)
            .await
            .map_err(|(msg, _)| msg)
    }

    /// Sends one chat operation, returning `Err((user_message, is_ratchet_uncertain))`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_chat_operation_ttl(
        &self,
        cm: &Arc<ConnManager>,
        scope: &str,
        target: &str,
        text: &str,
        reply_to_id: i64,
        operation_id: &str,
        ttl: i64,
    ) -> Result<(), (String, bool)> {
        if text.is_empty() {
            return Err(("empty message".to_owned(), false));
        }
        if scope == "direct" && self.is_ratchet_configured(cm) {
            let op_id = if operation_id.is_empty() {
                new_client_msg_id()
            } else {
                operation_id.to_owned()
            };
            if !valid_operation_id(&op_id) {
                return Err(("invalid message operation".to_owned(), false));
            }
            return self
                .send_ratchet_direct(cm, None, &op_id, target, text, ttl)
                .await;
        }
        let epoch = cm.current_epoch();
        let mut msg = self
            .encrypt_chat_for_send(cm, scope, target, text)
            .await
            .map_err(|e| (e, false))?;
        if scope != "direct" {
            msg.reply_to_id = reply_to_id;
        }
        // The server stores a message with a number it already has only once.
        if valid_operation_id(operation_id) {
            msg.client_msg_id = operation_id.to_owned();
        }
        self.send_chat_with_key_retry_on(cm, epoch, msg, text)
            .await
            .map_err(|(e, _)| (e, false))
    }

    /// Retries only an explicit pre-delivery `recipient_key_stale` or
    /// `recipient_devices_stale` rejection on `MSG_CHAT_SEND`, resealing once
    /// under the original `client_msg_id`. Transport errors and timeouts are
    /// never retried (`sendChatWithKeyRetryOn` in `client/dm_binding.go`). The
    /// error says whether the server refused the message, so that it is certain
    /// not to arrive.
    pub(crate) async fn send_chat_with_key_retry_on(
        &self,
        cm: &Arc<ConnManager>,
        epoch: u64,
        msg: ChatSend,
        plaintext: &str,
    ) -> Result<(), (String, bool)> {
        let err = match send_chat_acknowledged_raw_on(cm, epoch, msg.clone()).await {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        let ConnError::Server(ref failure) = err else {
            return Err(send_failure(&err));
        };
        if failure.origin_type != MSG_CHAT_SEND.0 {
            return Err(send_failure(&err));
        }
        if !msg.to_unique_id.is_empty()
            && failure.recipient_devices_stale
            && self.dm_devices_active(cm)
        {
            return self
                .retry_stale_devices_on(cm, epoch, msg, plaintext, err)
                .await;
        }
        if msg.to_unique_id.is_empty()
            || msg.recipient_public_key.is_empty()
            || !failure.recipient_key_stale
        {
            return Err(send_failure(&err));
        }
        if !cm.is_epoch_active(epoch) {
            return Err(send_failure(&err));
        }
        let Some(rejected) = parse_dm_public_key(&msg.recipient_public_key) else {
            return Err(send_failure(&err));
        };
        self.forget_peer_pub_key(cm, &msg.to_unique_id, rejected);
        let mut retry = self
            .encrypt_chat_for_send(cm, "direct", &msg.to_unique_id, plaintext)
            .await
            .map_err(|e| (e, true))?;
        retry.client_msg_id = msg.client_msg_id;
        send_chat_acknowledged_raw_on(cm, epoch, retry)
            .await
            .map_err(|e| send_failure(&e))
    }

    async fn retry_stale_devices_on(
        &self,
        cm: &Arc<ConnManager>,
        epoch: u64,
        msg: ChatSend,
        plaintext: &str,
        original_err: ConnError,
    ) -> Result<(), (String, bool)> {
        if !cm.is_epoch_active(epoch) {
            return Err(send_failure(&original_err));
        }
        let own_uid = cm.session_snapshot().unique_id;
        self.forget_dm_devices(cm, &msg.to_unique_id, &own_uid);
        let mut retry = self
            .encrypt_chat_for_send(cm, "direct", &msg.to_unique_id, plaintext)
            .await
            .map_err(|e| (e, true))?;
        retry.client_msg_id = msg.client_msg_id;
        let retry_copies_empty = retry.copies.is_empty();
        match send_chat_acknowledged_raw_on(cm, epoch, retry).await {
            Ok(()) => Ok(()),
            Err(ConnError::Server(ref failure))
                if retry_copies_empty
                    && failure.recipient_devices_stale
                    && !self.self_device_trusted(cm).await =>
            {
                Err((ERR_DEVICE_UNCONFIRMED.to_owned(), true))
            }
            Err(err) => Err(send_failure(&err)),
        }
    }

    async fn self_device_trusted(&self, cm: &Arc<ConnManager>) -> bool {
        let Ok(id) = cm.identity() else {
            return false;
        };
        let Ok(own_pub) = id.x25519_public() else {
            return false;
        };
        let snap = cm.session_snapshot();
        if snap.unique_id.is_empty() || snap.device_id.is_empty() {
            return false;
        }
        let Ok(devices) = self.lookup_dm_device_list(cm, &snap.unique_id, false).await else {
            return false;
        };
        devices
            .iter()
            .any(|d| d.device_id == snap.device_id && d.x25519 == own_pub)
    }

    /// Encrypts a channel/global chat message with the scope's current key (or
    /// delegates DM encryption to the configured E2EE hook).
    pub(crate) async fn encrypt_chat_for_send(
        &self,
        cm: &Arc<ConnManager>,
        scope: &str,
        target: &str,
        text: &str,
    ) -> Result<ChatSend, String> {
        if scope == "direct" {
            return self.encrypt_legacy_dm(cm, target, text).await;
        }
        let scope_id: i64 = if scope == "global" {
            0
        } else if scope == "channel" {
            target
                .parse::<i64>()
                .map_err(|_| "invalid channel id".to_owned())?
        } else {
            return Err(format!("invalid chat scope: {scope}"));
        };
        let Some((key_id, key)) = cm.scope_keys().current(scope_id) else {
            return Err("no chat key for this channel yet".to_owned());
        };
        let blob = seal_scope(text, &key)?;
        Ok(ChatSend {
            channel_id: if scope == "channel" {
                target.to_owned()
            } else {
                String::new()
            },
            text: blob,
            enc: true,
            key_id,
            client_msg_id: new_client_msg_id(),
            ..Default::default()
        })
    }

    // --- History & Mutations (`client/chat.go`) ---

    /// Fetches and decrypts a page of channel/global history on the active tab (`ChatHistory`).
    pub async fn chat_history(
        &self,
        channel_id: i64,
        before_id: i64,
        limit: i64,
    ) -> Result<ChatHistoryResponse, String> {
        let cm = self.require_cm()?;
        chat_history_with(&cm, channel_id, before_id, limit).await
    }

    /// Fetches and decrypts a page of history on `tab_id` (`ChatHistoryForTab`).
    pub async fn chat_history_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        before_id: i64,
        limit: i64,
    ) -> Result<ChatHistoryResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        chat_history_with(&cm, channel_id, before_id, limit).await
    }

    /// Fetches a history window centred on `around_id` (`ChatHistoryAroundForTab`).
    pub async fn chat_history_around_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        around_id: i64,
        limit: i64,
    ) -> Result<ChatHistoryResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        chat_history_request(
            &cm,
            ChatHistory {
                channel_id,
                around_id,
                limit,
                ..Default::default()
            },
        )
        .await
    }

    /// Pages forward from `after_id` (`ChatHistoryAfterForTab`).
    pub async fn chat_history_after_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        after_id: i64,
        limit: i64,
    ) -> Result<ChatHistoryResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        chat_history_request(
            &cm,
            ChatHistory {
                channel_id,
                after_id,
                limit,
                ..Default::default()
            },
        )
        .await
    }

    /// Edits a message on the active tab (`ChatEditMessage`).
    pub async fn chat_edit_message(
        &self,
        channel_id: i64,
        message_id: i64,
        new_text: &str,
        expected_version: u64,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        chat_edit_message_with(&cm, channel_id, message_id, new_text, expected_version).await
    }

    /// Edits a message on `tab_id` (`ChatEditMessageForTab`).
    pub async fn chat_edit_message_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        message_id: i64,
        new_text: &str,
        expected_version: u64,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        chat_edit_message_with(&cm, channel_id, message_id, new_text, expected_version).await
    }

    /// Deletes a message on the active tab (`ChatDeleteMessage`).
    pub async fn chat_delete_message(&self, message_id: i64) -> Result<(), String> {
        let cm = self.require_cm()?;
        chat_delete_message_with(&cm, message_id).await
    }

    /// Deletes a message on `tab_id` (`ChatDeleteMessageForTab`).
    pub async fn chat_delete_message_for_tab(
        &self,
        tab_id: &str,
        message_id: i64,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        chat_delete_message_with(&cm, message_id).await
    }

    /// Pins or unpins a message on the active tab (`ChatPinMessage`).
    pub async fn chat_pin_message(
        &self,
        channel_id: i64,
        message_id: i64,
        pinned: bool,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        chat_pin_message_with(&cm, channel_id, message_id, pinned).await
    }

    /// Pins or unpins a message on `tab_id` (`ChatPinMessageForTab`).
    pub async fn chat_pin_message_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        message_id: i64,
        pinned: bool,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        chat_pin_message_with(&cm, channel_id, message_id, pinned).await
    }

    /// Lists and decrypts pinned messages on the active tab (`ChatPins`).
    pub async fn chat_pins(&self, channel_id: i64) -> Result<ChatPinsResponse, String> {
        let cm = self.require_cm()?;
        chat_pins_with(&cm, channel_id).await
    }

    /// Lists and decrypts pinned messages on `tab_id` (`ChatPinsForTab`).
    pub async fn chat_pins_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
    ) -> Result<ChatPinsResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        chat_pins_with(&cm, channel_id).await
    }

    /// Toggles a reaction on the active tab (`ChatReact`).
    pub async fn chat_react(&self, message_id: i64, emoji: &str) -> Result<(), String> {
        let cm = self.require_cm()?;
        chat_react_with(&cm, message_id, emoji).await
    }

    /// Toggles a reaction on `tab_id` (`ChatReactForTab`).
    pub async fn chat_react_for_tab(
        &self,
        tab_id: &str,
        message_id: i64,
        emoji: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        chat_react_with(&cm, message_id, emoji).await
    }

    // --- Activity (`client/chat_activity.go`) ---

    /// Reports whether the user enabled `HideChatActivity` (`hideChatActivity`).
    #[must_use]
    pub fn hide_chat_activity(&self) -> bool {
        self.get_settings().hide_chat_activity
    }

    /// Sends a typing indicator on the active tab (`SendTyping`).
    pub async fn send_typing(&self, channel_id: i64, to_unique_id: &str) -> Result<(), String> {
        let cm = self.require_cm()?;
        if self.hide_chat_activity() {
            return Ok(());
        }
        cm.write(
            MSG_TYPING,
            &Typing {
                channel_id,
                to_unique_id: to_unique_id.to_owned(),
                conversation_id: String::new(),
            },
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Sends a typing indicator on `tab_id` (`SendTypingForTab`).
    pub async fn send_typing_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        to_unique_id: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        if self.hide_chat_activity() {
            return Ok(());
        }
        cm.write(
            MSG_TYPING,
            &Typing {
                channel_id,
                to_unique_id: to_unique_id.to_owned(),
                conversation_id: String::new(),
            },
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Announces typing in a private group on `tab_id`
    /// (`SendConversationTypingForTab`).
    pub async fn send_conversation_typing_for_tab(
        &self,
        tab_id: &str,
        group_id: &str,
    ) -> Result<(), String> {
        if !is_canonical_uuid(group_id) {
            return Err("invalid private group".to_owned());
        }
        let cm = self.require_tab_cm(tab_id)?;
        if !cm.capabilities().conversation_activity || self.hide_chat_activity() {
            return Ok(());
        }
        cm.write(
            MSG_TYPING,
            &Typing {
                channel_id: 0,
                to_unique_id: String::new(),
                conversation_id: group_id.to_owned(),
            },
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Sends a DM delivery receipt on the active tab (`SendChatDelivered`).
    pub async fn send_chat_delivered(
        &self,
        to_unique_id: &str,
        client_msg_id: &str,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        cm.write(
            MSG_CHAT_DELIVERED,
            &ChatDelivered {
                to_unique_id: to_unique_id.to_owned(),
                client_msg_id: client_msg_id.to_owned(),
            },
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Sends a DM delivery receipt on `tab_id` (`SendChatDeliveredForTab`).
    pub async fn send_chat_delivered_for_tab(
        &self,
        tab_id: &str,
        to_unique_id: &str,
        client_msg_id: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        cm.write(
            MSG_CHAT_DELIVERED,
            &ChatDelivered {
                to_unique_id: to_unique_id.to_owned(),
                client_msg_id: client_msg_id.to_owned(),
            },
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Sends a DM read receipt on the active tab (`SendChatRead`).
    pub async fn send_chat_read(
        &self,
        to_unique_id: &str,
        client_msg_id: &str,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        if self.hide_chat_activity() {
            return Ok(());
        }
        cm.write(
            MSG_CHAT_READ,
            &ChatRead {
                to_unique_id: to_unique_id.to_owned(),
                client_msg_id: client_msg_id.to_owned(),
            },
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Sends a DM read receipt on `tab_id` (`SendChatReadForTab`).
    pub async fn send_chat_read_for_tab(
        &self,
        tab_id: &str,
        to_unique_id: &str,
        client_msg_id: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        if self.hide_chat_activity() {
            return Ok(());
        }
        cm.write(
            MSG_CHAT_READ,
            &ChatRead {
                to_unique_id: to_unique_id.to_owned(),
                client_msg_id: client_msg_id.to_owned(),
            },
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Decides whether private-group `mark_read` shares read receipts
    /// (`shareConversationReads`).
    #[must_use]
    pub fn share_conversation_reads(&self, cm: &ConnManager) -> bool {
        cm.capabilities().conversation_activity && !self.hide_chat_activity()
    }

    // --- Emojis (`client/chat_emoji.go` & `client/files.go`) ---

    /// Uploads a custom emoji on the active tab (`EmojiUpload`).
    pub async fn emoji_upload(&self, name: &str, data_base64: &str) -> Result<(), String> {
        let cm = self.require_cm()?;
        mutate_asset_on(&cm, MSG_EMOJI_UPLOAD, name, "", data_base64).await
    }

    /// Uploads a custom emoji on `tab_id` (`EmojiUploadForTab`).
    pub async fn emoji_upload_for_tab(
        &self,
        tab_id: &str,
        name: &str,
        data_base64: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        mutate_asset_on(&cm, MSG_EMOJI_UPLOAD, name, "", data_base64).await
    }

    /// Lists custom emojis on the active tab (`EmojiList`).
    pub async fn emoji_list(&self) -> Result<EmojiListResponse, String> {
        let cm = self.require_cm()?;
        emoji_list_on(&cm).await
    }

    /// Lists custom emojis on `tab_id` (`EmojiListForTab`).
    pub async fn emoji_list_for_tab(&self, tab_id: &str) -> Result<EmojiListResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        emoji_list_on(&cm).await
    }

    /// Fetches one custom emoji image on the active tab (`EmojiGet`).
    pub async fn emoji_get(&self, name: &str) -> Result<EmojiData, String> {
        let cm = self.require_cm()?;
        emoji_get_on(&cm, name).await
    }

    /// Fetches one custom emoji image on `tab_id` (`EmojiGetForTab`).
    pub async fn emoji_get_for_tab(&self, tab_id: &str, name: &str) -> Result<EmojiData, String> {
        let cm = self.require_tab_cm(tab_id)?;
        emoji_get_on(&cm, name).await
    }

    /// Deletes a custom emoji on the active tab (`EmojiDelete`).
    pub async fn emoji_delete(&self, name: &str) -> Result<(), String> {
        let cm = self.require_cm()?;
        mutate_asset_on(&cm, MSG_EMOJI_DELETE, name, "", "").await
    }

    /// Deletes a custom emoji on `tab_id` (`EmojiDeleteForTab`).
    pub async fn emoji_delete_for_tab(&self, tab_id: &str, name: &str) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        mutate_asset_on(&cm, MSG_EMOJI_DELETE, name, "", "").await
    }

    /// Renames a custom emoji on the active tab (`EmojiRename`).
    pub async fn emoji_rename(&self, name: &str, new_name: &str) -> Result<(), String> {
        let cm = self.require_cm()?;
        mutate_asset_on(&cm, MSG_EMOJI_RENAME, name, new_name, "").await
    }

    /// Renames a custom emoji on `tab_id` (`EmojiRenameForTab`).
    pub async fn emoji_rename_for_tab(
        &self,
        tab_id: &str,
        name: &str,
        new_name: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        mutate_asset_on(&cm, MSG_EMOJI_RENAME, name, new_name, "").await
    }

    // --- Filters (`client/chat_filters.go`) ---

    /// Reads chat moderation filter lists on the active tab (`ChatFilterGet`).
    pub async fn chat_filter_get(&self) -> Result<ChatFilterResponse, String> {
        let cm = self.require_cm()?;
        chat_filter_get_on(&cm).await
    }

    /// Reads chat moderation filter lists on `tab_id` (`ChatFilterGetForTab`).
    pub async fn chat_filter_get_for_tab(
        &self,
        tab_id: &str,
    ) -> Result<ChatFilterResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        chat_filter_get_on(&cm).await
    }

    /// Replaces chat moderation filter lists on the active tab (`ChatFilterSet`).
    pub async fn chat_filter_set(
        &self,
        word_filter: &str,
        link_blacklist: &str,
        link_whitelist: &str,
    ) -> Result<ChatFilterResponse, String> {
        let cm = self.require_cm()?;
        chat_filter_set_on(&cm, word_filter, link_blacklist, link_whitelist).await
    }

    /// Replaces chat moderation filter lists on `tab_id` (`ChatFilterSetForTab`).
    pub async fn chat_filter_set_for_tab(
        &self,
        tab_id: &str,
        word_filter: &str,
        link_blacklist: &str,
        link_whitelist: &str,
    ) -> Result<ChatFilterResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        chat_filter_set_on(&cm, word_filter, link_blacklist, link_whitelist).await
    }

    // --- Search (`client/chat_search.go`) ---

    /// Searches channel/global history client-side on the active tab (`ChatSearch`).
    pub async fn chat_search(
        &self,
        channel_id: i64,
        query: &str,
        max_messages: usize,
    ) -> Result<ChatSearchResult, String> {
        let cm = self.require_cm()?;
        chat_search_with(&cm, "", channel_id, query, max_messages).await
    }

    /// Searches channel/global history client-side on `tab_id` (`ChatSearchForTab`).
    pub async fn chat_search_for_tab(
        &self,
        tab_id: &str,
        request_id: &str,
        channel_id: i64,
        query: &str,
        max_messages: usize,
    ) -> Result<ChatSearchResult, String> {
        if request_id.is_empty() || request_id.len() > 128 {
            return Err("invalid chat scan request ID".to_owned());
        }
        let cm = self.require_tab_cm(tab_id)?;
        chat_search_with(&cm, request_id, channel_id, query, max_messages).await
    }

    // --- Export (`client/chat_export.go`) ---

    /// Renders full channel/global history transcript on the active tab (`ChatExportHistory`).
    pub async fn chat_export_history(
        &self,
        channel_id: i64,
        max_messages: usize,
    ) -> Result<ChatExportResult, String> {
        let cm = self.require_cm()?;
        chat_export_history_with(&cm, "", channel_id, max_messages).await
    }

    /// Renders full channel/global history transcript on `tab_id` (`ChatExportHistoryForTab`).
    pub async fn chat_export_history_for_tab(
        &self,
        tab_id: &str,
        request_id: &str,
        channel_id: i64,
        max_messages: usize,
    ) -> Result<ChatExportResult, String> {
        if request_id.is_empty() || request_id.len() > 128 {
            return Err("invalid chat scan request ID".to_owned());
        }
        let cm = self.require_tab_cm(tab_id)?;
        chat_export_history_with(&cm, request_id, channel_id, max_messages).await
    }

    /// Renders a local DM log into a transcript (`DMExportHistory`).
    pub fn dm_export_history(&self, peer: &str) -> Result<ChatExportResult, String> {
        let msgs = self.dm_history_load(peer)?;
        Ok(dm_export_messages(&msgs))
    }

    /// Writes a plaintext transcript safely as `.txt` to `dest` (`ExportChat`).
    pub fn export_chat_to(&self, dest: &Path, contents: &str) -> Result<PathBuf, String> {
        write_text_export(dest, contents)
    }

    /// Seals and atomically writes an encrypted `.noxachat` transcript to `dest`
    /// (`ExportChatEncrypted`).
    pub fn export_chat_encrypted_to(
        &self,
        dest: &Path,
        contents: &str,
        passphrase: &str,
    ) -> Result<PathBuf, String> {
        let blob = seal_export(contents, passphrase)?;
        write_private_file_atomic(dest, &blob).map_err(|e| e.to_string())?;
        Ok(dest.to_path_buf())
    }

    // --- Subscriptions (`client/chat_subscriptions.go`) ---

    /// Subscribes or unsubscribes channels on the active tab (`SubscribeChannels`).
    pub async fn subscribe_channels(
        &self,
        channel_ids: Vec<i64>,
        subscribe: bool,
    ) -> Result<(), String> {
        if channel_ids.is_empty() {
            return Err("no channels given".to_owned());
        }
        let cm = self.require_cm()?;
        cm.write(
            MSG_CHANNEL_SUBSCRIBE,
            &ChannelSubscribe {
                channel_ids,
                subscribe,
            },
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Subscribes or unsubscribes channels on `tab_id` (`SubscribeChannelsForTab`).
    pub async fn subscribe_channels_for_tab(
        &self,
        tab_id: &str,
        channel_ids: Vec<i64>,
        subscribe: bool,
    ) -> Result<(), String> {
        if channel_ids.is_empty() {
            return Err("no channels given".to_owned());
        }
        let cm = self.require_tab_cm(tab_id)?;
        cm.write(
            MSG_CHANNEL_SUBSCRIBE,
            &ChannelSubscribe {
                channel_ids,
                subscribe,
            },
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Returns the cached subscription set of the active tab (`Subscriptions`).
    #[must_use]
    pub fn subscriptions(&self) -> Vec<i64> {
        let Some(cm) = self.cm_load() else {
            return Vec::new();
        };
        subscriptions_from_cm(&cm)
    }

    /// Returns the cached subscription set of `tab_id` (`SubscriptionsForTab`).
    pub fn subscriptions_for_tab(&self, tab_id: &str) -> Result<Vec<i64>, String> {
        let cm = self.require_tab_cm(tab_id)?;
        Ok(subscriptions_from_cm(&cm))
    }
}
