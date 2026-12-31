//! Client chat E2EE: X25519 key directory cache, per-scope chat key store,
//! NaCl box/secretbox DM and channel sealing, chunked AES-256-GCM attachment
//! framing, event decryption, and safety-number diagnostics
//! (port of `client/e2e.go`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use noxa_auth::{load_private_key, load_public_key};
use noxa_e2ee::{
    FILE_CHUNK_CIPHERTEXT_OVERHEAD, decode_key_record, decrypt_file_chunk, encrypt_file_chunk,
    parse_key_record, sign_key_record,
};
use noxa_netproto::{
    CAPABILITY_DEVICES, CAPABILITY_DM_DEVICES, CallRequest, CallResult, ChannelKey, ChatBroadcast,
    ChatKeyBundle, ChatKeyRequest, ChatSend, DEVICE_ACTION_HISTORY_PUT, DEVICE_ACTION_LIST,
    DEVICE_ACTION_REVOKE, DeviceEvent, DeviceInfo, DeviceRequest, DeviceResult, Error as WireError,
    Frame, HistoryChunk, KeyPublish, KeyRequest, KeyResponse, MSG_CALL_REQUEST, MSG_CALL_RESULT,
    MSG_CHAT_KEY_REQUEST, MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT, MSG_KEY_PUBLISH, MSG_KEY_REQUEST,
    MSG_KEY_RESPONSE, MessageType, ServerRules, WireDecode as _, WireEncode as _, valid_dm_action,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;
use zeroize::Zeroizing;

use crate::identity::Identity;
use crate::ratchet::{RATCHET_PROTOCOL, RatchetConsumer, new_client_msg_id};
use crate::security::safety_qr::{
    SAFETY_QR_SCHEME_ACCOUNT, SAFETY_QR_SCHEME_PAIRWISE, safety_account_digest, safety_qr_image,
    safety_qr_payload,
};

use super::call_media_e2ee::CallMediaStateCache;
use super::device_revocations::{
    OwnDeviceRevocations, OwnRevocationsStore, without_own_revoked_devices,
};
use super::devices::{
    DeviceLinkState, DeviceLinkView, DeviceView, ERR_DEVICES_UNSUPPORTED, ProcessedDeviceEvent,
    build_activity_request, build_cancel_device_link_request, build_confirm_device_request,
    build_create_link_request, build_decide_device_link_request, build_device_link_view,
    build_list_devices_request, build_publish_key_claim_request, build_rename_device_request,
    build_report_read_request, build_signed_revoke_request, compute_passkey_endorsements,
    mark_trusted_devices, mark_unconfirmed_devices, process_device_event,
    resolve_revoke_signing_key,
};
use super::dm_binding::{is_self_device_trusted, send_chat_with_key_retry_ops};
use super::dm_changes::{
    DmChange, DmChangedEvent, ERR_DM_CHANGE_UNSUPPORTED, process_received_dm_change,
};
use super::dm_context::DmHistoryStore;
use super::dm_devices::{
    DmDeviceCache, DmTrustedDevice, ERR_DM_DEVICES_UNVERIFIED, build_dm_copies,
    decrypt_device_copy_with, open_device_copy_with, verify_dm_devices,
};
use super::dm_history_copy::{
    HistoryChunkEnv, HistoryCopyProgress, build_history_chunks, history_messages_since,
};
use super::dm_identity_trust::{DmTrustStore, PeerChangeConfirmer};
use super::media_e2ee::{MediaKeyFailureLimiter, MediaRosterEntry};
use super::nacl::{
    NACL_NONCE_LEN, box_open, box_open_anonymous, box_seal, box_seal_anonymous, random_bytes,
    secretbox_open, secretbox_seal,
};
use super::signed_device_revocations::{
    RevocationNoticeTracker, SignedRevocationsStore, apply_device_revocations,
    without_pinned_revocations, without_revoked_approvers,
};

// --- Placeholders & protocol constants ---------------------------------------

/// Transient placeholder when a scope generation is unknown and a pull is
/// pending or timed out (`missingKeyText`).
pub const MISSING_KEY_TEXT: &str = "[encrypted message — key unavailable]";

/// Permanent placeholder when the server deliberately withheld a generation
/// (`refusedKeyText`).
pub const REFUSED_KEY_TEXT: &str = "[encrypted message — you do not have access]";

/// Placeholder marking a plaintext body refused by the client
/// (`refusedPlainText`).
pub const REFUSED_PLAIN_TEXT: &str = "[refused: server sent plaintext history]";

/// Permanent placeholder when key material is present but decryption failed
/// (`decryptFailedText`).
pub const DECRYPT_FAILED_TEXT: &str = "[encrypted message — decryption failed]";

/// Technical description of the active Olm double-ratchet path
/// (`ratchetCipherDescription`).
pub const RATCHET_CIPHER_DESCRIPTION: &str = "Olm double ratchet (vodozemac): X25519 sessions per device pair, AES-256-CBC with HMAC-SHA-256 truncated to 64 bits, Ed25519-signed device keys";

/// Marks a legacy server-encrypted DM (never verified) (`dmModeDowngraded`).
pub const DM_MODE_DOWNGRADED: &str = "downgraded";

/// Send error when a peer published no end-to-end key (`errPeerNoE2EKey`).
pub const ERR_PEER_NO_E2E_KEY: &str =
    "this contact's client has no end-to-end encryption key — they need to update noxa";

/// Maximum key IDs requested in one `MsgChatKeyRequest` (`maxKeyRequest`).
pub const MAX_KEY_REQUEST: usize = 64;

/// Maximum cached peer X25519 public keys (`pubKeyCacheCapacity`).
pub const PUB_KEY_CACHE_CAPACITY: usize = 1024;

/// TTL for cached peer X25519 public keys (`pubKeyCacheTTL`).
pub const PUB_KEY_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

/// Maximum concurrent background decrypt workers (`maxAsyncDecrypts`).
pub const MAX_ASYNC_DECRYPTS: usize = 8;

/// Maximum wait time for a live scope-key pull (`scopeKeyWait`).
pub const SCOPE_KEY_WAIT: Duration = Duration::from_secs(10);

/// Retry spacing for a live scope-key pull (`scopeKeyRetry`).
pub const SCOPE_KEY_RETRY: Duration = Duration::from_secs(2);

/// Maximum follower events queued per in-flight scope-key pull
/// (`maxScopeDecryptWaiters`).
pub const MAX_SCOPE_DECRYPT_WAITERS: usize = 64;

/// Maximum pending DM change decrypts buffered when all async decrypt workers
/// are busy.
pub const MAX_PENDING_DM_CHANGE_DECRYPTS: usize = 64;

/// Maximum opened legacy NaCl DM box hashes kept in memory
/// (`legacyDMReplayCap`).
pub const LEGACY_DM_REPLAY_CAP: usize = 4096;

/// Header prefix for chunked AES-256-GCM attachments (`attachmentGCMHeader`).
pub const ATTACHMENT_GCM_HEADER: &[u8] = b"VCXGCM1\n";

/// Plaintext chunk size for attachments (`attachmentChunkSize`, 64 KiB).
pub const ATTACHMENT_CHUNK_SIZE: usize = 64 * 1024;

/// Maximum ciphertext bytes per attachment chunk.
pub const ATTACHMENT_CHUNK_MAX_CIPHERTEXT_BYTES: usize =
    ATTACHMENT_CHUNK_SIZE + FILE_CHUNK_CIPHERTEXT_OVERHEAD;

/// 4-byte big-endian chunk length prefix (`attachmentChunkLengthBytes`).
pub const ATTACHMENT_CHUNK_LENGTH_BYTES: usize = 4;

/// Domain separation label for the local DM history key (`dmHistoryKeyLabel`).
pub const DM_HISTORY_KEY_LABEL: &str = "voicx/dm-history/v1";

// --- Diagnostics -------------------------------------------------------------

fn is_false(b: &bool) -> bool {
    !*b
}

/// Active E2EE diagnostic view (`E2EEDiagnostics`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct E2eeDiagnostics {
    pub cipher: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub protocol: String,
    pub active: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unavailable: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub peer_unique_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub safety_number: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub safety_digest: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub safety_qr: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub safety_account_digest: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub own_unique_id: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub peer_key_available: bool,
    pub cached_peers: usize,
    pub scope_keys: usize,
    pub refused_keys: usize,
    pub pending_key_pulls: usize,
}

impl E2eeDiagnostics {
    /// Adds what the user compares with the contact: the safety number of
    /// both encryption keys and the QR code of both signing keys.
    pub fn set_peer(
        &mut self,
        id: &Identity,
        own_uid: &str,
        peer: &[u8; 32],
        record: &str,
    ) -> Result<(), String> {
        let (safety_number, digest) = compute_safety_number(&id.x25519_public()?, peer);
        self.safety_number = safety_number;
        self.peer_key_available = true;
        self.safety_digest = hex::encode(digest);
        self.own_unique_id = own_uid.to_owned();

        let mut scheme = SAFETY_QR_SCHEME_PAIRWISE;
        let mut shown = digest;
        if let Ok(record) = parse_key_record(record, &self.peer_unique_id)
            && record.public_key() == *peer
            && let Ok(private) = load_private_key(&id.private_key)
        {
            shown = safety_account_digest(
                own_uid,
                &private[32..64],
                &self.peer_unique_id,
                &record.signing_key,
            );
            scheme = SAFETY_QR_SCHEME_ACCOUNT;
            self.safety_account_digest = hex::encode(shown);
        }
        // Without the code the numbers can still be read aloud.
        if let Ok(payload) = safety_qr_payload(scheme, own_uid, &self.peer_unique_id, &shown)
            && let Ok(image) = safety_qr_image(&payload)
        {
            self.safety_qr = image;
        }
        Ok(())
    }
}

/// Computes the 12×5-digit pairwise safety number and SHA-256 hex digest from
/// two 32-byte X25519 public keys (`e2eeDiagnostics`).
#[must_use]
pub fn compute_safety_number(own: &[u8; 32], peer: &[u8; 32]) -> (String, [u8; 32]) {
    let (first, second) = if own.as_slice() <= peer.as_slice() {
        (own, peer)
    } else {
        (peer, own)
    };
    let mut hasher = Sha256::new();
    hasher.update(b"voicx:safety:");
    hasher.update(first);
    hasher.update(second);
    let digest: [u8; 32] = hasher.finalize().into();
    let mut groups = Vec::with_capacity(12);
    for chunk in digest[..24].as_chunks::<2>().0 {
        let val = (u32::from(chunk[0]) << 8) | u32::from(chunk[1]);
        groups.push(format!("{val:05}"));
    }
    (groups.join(" "), digest)
}

// --- Pure crypto & framing helpers -------------------------------------------

/// Encrypts a direct message for `recipient_pub` with `sender_priv` (`sealDM`).
pub fn seal_dm(
    text: &str,
    recipient_pub: &[u8; 32],
    sender_priv: &[u8; 32],
) -> Result<String, String> {
    let nonce = random_bytes::<NACL_NONCE_LEN>()?;
    let sealed = box_seal(text.as_bytes(), &nonce, recipient_pub, sender_priv)?;
    let mut blob = Vec::with_capacity(NACL_NONCE_LEN + sealed.len());
    blob.extend_from_slice(&nonce);
    blob.extend_from_slice(&sealed);
    Ok(BASE64_STD.encode(&blob))
}

/// Decrypts a direct message produced by [`seal_dm`] (`openDM`).
pub fn open_dm(
    blob_b64: &str,
    sender_pub: &[u8; 32],
    recipient_priv: &[u8; 32],
) -> Result<String, String> {
    let raw = BASE64_STD
        .decode(blob_b64.as_bytes())
        .map_err(|_| "invalid DM ciphertext".to_owned())?;
    if raw.len() < NACL_NONCE_LEN {
        return Err("invalid DM ciphertext".to_owned());
    }
    let nonce: [u8; NACL_NONCE_LEN] = raw[..NACL_NONCE_LEN]
        .try_into()
        .map_err(|_| "invalid DM ciphertext".to_owned())?;
    let plain = box_open(&raw[NACL_NONCE_LEN..], &nonce, sender_pub, recipient_priv)
        .ok_or_else(|| "DM decryption failed (wrong key or tampered)".to_owned())?;
    std::str::from_utf8(&plain)
        .map(str::to_owned)
        .map_err(|_| "DM decryption failed (invalid UTF-8)".to_owned())
}

/// Encrypts a channel/global message with a 32-byte scope key (`sealScope`).
pub fn seal_scope(text: &str, key: &[u8; 32]) -> Result<String, String> {
    let nonce = random_bytes::<NACL_NONCE_LEN>()?;
    let sealed = secretbox_seal(text.as_bytes(), &nonce, key);
    let mut blob = Vec::with_capacity(NACL_NONCE_LEN + sealed.len());
    blob.extend_from_slice(&nonce);
    blob.extend_from_slice(&sealed);
    Ok(BASE64_STD.encode(&blob))
}

/// Decrypts a channel/global message produced by [`seal_scope`] (`openScope`).
pub fn open_scope(blob_b64: &str, key: &[u8; 32]) -> Result<String, String> {
    let raw = BASE64_STD
        .decode(blob_b64.as_bytes())
        .map_err(|_| "invalid scope ciphertext".to_owned())?;
    if raw.len() < NACL_NONCE_LEN {
        return Err("invalid scope ciphertext".to_owned());
    }
    let nonce: [u8; NACL_NONCE_LEN] = raw[..NACL_NONCE_LEN]
        .try_into()
        .map_err(|_| "invalid scope ciphertext".to_owned())?;
    let plain = secretbox_open(&raw[NACL_NONCE_LEN..], &nonce, key)
        .ok_or_else(|| "scope decryption failed (wrong key or tampered)".to_owned())?;
    std::str::from_utf8(&plain)
        .map(str::to_owned)
        .map_err(|_| "scope decryption failed (invalid UTF-8)".to_owned())
}

/// Seals a 32-byte scope key anonymously to `recipient_pub` (`box.SealAnonymous`),
/// returning the base64 `ChannelKey.sealed_key` string.
pub fn seal_channel_key_anonymous(
    key: &[u8; 32],
    recipient_pub: &[u8; 32],
) -> Result<String, String> {
    let raw = box_seal_anonymous(key, recipient_pub)?;
    Ok(BASE64_STD.encode(&raw))
}

/// Opens a sealed `ChannelKey` with the client's X25519 keypair
/// (`unsealChannelKey`).
#[must_use]
pub fn unseal_channel_key(
    ck: &ChannelKey,
    own_pub: &[u8; 32],
    own_priv: &[u8; 32],
) -> Option<Zeroizing<[u8; 32]>> {
    let raw = BASE64_STD.decode(ck.sealed_key.as_bytes()).ok()?;
    let opened = box_open_anonymous(&raw, own_pub, own_priv)?;
    if opened.len() != 32 {
        return None;
    }
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&opened);
    Some(out)
}

/// Computes the exact maximum sealed attachment blob size for `plain_bytes`
/// (`sealedAttachmentSizeForPlaintext`).
#[must_use]
pub fn sealed_attachment_size_for_plaintext(plain_bytes: usize) -> usize {
    if plain_bytes == 0 {
        return ATTACHMENT_GCM_HEADER.len();
    }
    let chunk_count = plain_bytes.div_ceil(ATTACHMENT_CHUNK_SIZE);
    let per_chunk = ATTACHMENT_CHUNK_LENGTH_BYTES + FILE_CHUNK_CIPHERTEXT_OVERHEAD;
    ATTACHMENT_GCM_HEADER
        .len()
        .saturating_add(plain_bytes)
        .saturating_add(chunk_count.saturating_mul(per_chunk))
}

/// Encrypts an attachment in 64 KiB HKDF-SHA256 AES-256-GCM chunks (`sealFile`).
pub fn seal_file(data: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(sealed_attachment_size_for_plaintext(data.len()));
    out.extend_from_slice(ATTACHMENT_GCM_HEADER);
    for (idx, chunk) in data.chunks(ATTACHMENT_CHUNK_SIZE).enumerate() {
        let blob = encrypt_file_chunk(key, "attachment", idx as u64, chunk)
            .map_err(|e| format!("encrypting attachment chunk: {e}"))?;
        let blob_len = u32::try_from(blob.len())
            .map_err(|_| "encrypted attachment chunk is too large".to_owned())?;
        out.extend_from_slice(&blob_len.to_be_bytes());
        out.extend_from_slice(&blob);
    }
    Ok(out)
}

/// Decrypts an attachment blob produced by [`seal_file`] or legacy secretbox
/// (`openFile`).
pub fn open_file(blob: &[u8], key: &[u8; 32]) -> Result<Zeroizing<Vec<u8>>, String> {
    open_file_limited(blob, key, 0)
}

/// Decrypts an attachment blob while refusing plaintext exceeding `max_bytes`
/// (`0` = unbounded) (`openFileLimited`).
pub fn open_file_limited(
    blob: &[u8],
    key: &[u8; 32],
    max_bytes: usize,
) -> Result<Zeroizing<Vec<u8>>, String> {
    if let Some(mut rest) = blob.strip_prefix(ATTACHMENT_GCM_HEADER) {
        let mut out = Zeroizing::new(Vec::new());
        let mut index = 0u64;
        while !rest.is_empty() {
            if rest.len() < ATTACHMENT_CHUNK_LENGTH_BYTES {
                return Err("invalid attachment chunk framing".to_owned());
            }
            let size = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
            rest = &rest[ATTACHMENT_CHUNK_LENGTH_BYTES..];
            let chunk_len =
                usize::try_from(size).map_err(|_| "invalid attachment chunk framing".to_owned())?;
            if !(FILE_CHUNK_CIPHERTEXT_OVERHEAD..=ATTACHMENT_CHUNK_MAX_CIPHERTEXT_BYTES)
                .contains(&chunk_len)
                || chunk_len > rest.len()
            {
                return Err("invalid attachment chunk framing".to_owned());
            }
            let (chunk, next) = rest.split_at(chunk_len);
            rest = next;
            let plain =
                Zeroizing::new(decrypt_file_chunk(key, "attachment", index, chunk).map_err(
                    |_| "attachment decryption failed (wrong key or tampered)".to_owned(),
                )?);
            if max_bytes > 0 && (plain.len() > max_bytes || out.len() > max_bytes - plain.len()) {
                return Err("attachment plaintext exceeds configured limit".to_owned());
            }
            out.extend_from_slice(&plain);
            index = index
                .checked_add(1)
                .ok_or_else(|| "attachment chunk index overflow".to_owned())?;
        }
        return Ok(out);
    }

    if blob.len() < NACL_NONCE_LEN {
        return Err("invalid attachment ciphertext".to_owned());
    }
    let nonce: [u8; NACL_NONCE_LEN] = blob[..NACL_NONCE_LEN]
        .try_into()
        .map_err(|_| "invalid attachment ciphertext".to_owned())?;
    let plain = secretbox_open(&blob[NACL_NONCE_LEN..], &nonce, key)
        .ok_or_else(|| "attachment decryption failed (wrong key or tampered)".to_owned())?;
    if max_bytes > 0 && plain.len() > max_bytes {
        return Err("attachment plaintext exceeds configured limit".to_owned());
    }
    Ok(plain)
}

/// Derives the local DM history encryption key from `identity`'s X25519
/// private key (`dmHistoryKey`).
pub fn dm_history_key(identity: &Identity) -> Result<Zeroizing<[u8; 32]>, String> {
    let (_, priv_raw) = identity.x25519()?;
    let priv_key = Zeroizing::new(priv_raw);
    let mut hasher = Sha256::new();
    hasher.update(format!("{DM_HISTORY_KEY_LABEL}|key|").as_bytes());
    hasher.update(*priv_key);
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&hasher.finalize());
    Ok(out)
}

/// Signs this identity's `KeyRecord` for `uid` (`signedE2EKeyRecord`).
pub fn signed_e2e_key_record(identity: &Identity, uid: &str) -> Result<String, String> {
    let pub_key = identity.x25519_public()?;
    let private = load_private_key(&identity.private_key).map_err(|e| e.to_string())?;
    sign_key_record(uid, &pub_key, &private[..]).map_err(|e| e.to_string())
}

/// Decodes a signed DM `KeyRecord` and returns its 32-byte X25519 public key
/// (`parseDMPublicKey`).
#[must_use]
pub fn parse_dm_public_key(encoded: &str) -> Option<[u8; 32]> {
    decode_key_record(encoded).ok().map(|r| r.public_key())
}

/// Reports whether `text` is an opened chat body rather than one of the four
/// refusal/error placeholders (`openedChatText`).
#[must_use]
pub fn opened_chat_text(text: &str) -> bool {
    !matches!(
        text,
        MISSING_KEY_TEXT | REFUSED_KEY_TEXT | REFUSED_PLAIN_TEXT | DECRYPT_FAILED_TEXT
    )
}

/// Returns `mode` if `verified`, else `""` (`verifiedMode`).
#[must_use]
pub fn verified_mode(verified: bool, mode: &str) -> String {
    if verified {
        mode.to_owned()
    } else {
        String::new()
    }
}

/// Strips encryption metadata from a `ChatBroadcast` before emitting to the UI
/// (`presentChat`).
pub fn present_chat(chat: &mut ChatBroadcast) {
    chat.enc = false;
    chat.e2e = false;
    chat.key_id = 0;
    chat.sender_public_key.clear();
    chat.recipient_public_key.clear();
    chat.sender_device_key.clear();
}

/// Maps a `ChatBroadcast` to its numeric key scope (`0` = global) (`scopeOf`).
#[must_use]
pub fn scope_of(chat: &ChatBroadcast) -> i64 {
    if chat.channel_id.is_empty() {
        return 0;
    }
    chat.channel_id.trim().parse::<i64>().unwrap_or(0)
}

/// Re-encodes a `ChatBroadcast` inside `{"type": env_type, "data": ...}`
/// (`rewrapChat`).
#[must_use]
pub fn rewrap_chat(env_type: &str, chat: &ChatBroadcast, fallback: &str) -> String {
    let mut data = Vec::new();
    if chat.wire_encode(&mut data).is_err() {
        return fallback.to_owned();
    }
    let Ok(data_str) = std::str::from_utf8(&data) else {
        return fallback.to_owned();
    };
    let Ok(raw) = serde_json::value::RawValue::from_string(data_str.to_owned()) else {
        return fallback.to_owned();
    };
    let Ok(env) = serde_json::to_string(&serde_json::json!({
        "type": env_type,
        "data": raw,
    })) else {
        return fallback.to_owned();
    };
    env
}

/// Writes decrypted `text` into a raw event object, strips all crypto/key
/// fields, and re-wraps the envelope (`finishEventField`).
#[must_use]
pub fn finish_event_field(
    env_type: &str,
    field: &str,
    mut obj: serde_json::Map<String, serde_json::Value>,
    text: &str,
    fallback: &str,
) -> String {
    obj.insert(field.to_owned(), serde_json::Value::String(text.to_owned()));
    if opened_chat_text(text) {
        obj.insert("enc_verified".to_owned(), serde_json::Value::Bool(true));
    } else {
        obj.remove("enc_verified");
    }
    obj.remove("enc");
    obj.remove("key_id");
    obj.remove("body_enc");
    obj.remove("keys");
    let Ok(env) = serde_json::to_string(&serde_json::json!({
        "type": env_type,
        "data": serde_json::Value::Object(obj),
    })) else {
        return fallback.to_owned();
    };
    env
}

/// Reads a JSON integer out of a `serde_json::Value` (`jsonInt64`).
#[must_use]
pub fn json_int64(v: Option<&serde_json::Value>) -> i64 {
    match v {
        Some(serde_json::Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(serde_json::Value::String(s)) => s.parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// Reads a positive 32-bit unsigned identifier without allowing signed,
/// fractional, or oversized wire values to wrap (`jsonUint32`).
#[must_use]
pub fn json_uint32(v: Option<&serde_json::Value>) -> Option<u32> {
    let val = match v? {
        serde_json::Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                u
            } else {
                let f = n.as_f64()?;
                if f.fract() != 0.0 || f < 1.0 || f > f64::from(u32::MAX) {
                    return None;
                }
                f as u64
            }
        }
        serde_json::Value::String(s) => s.trim().parse::<u64>().ok()?,
        _ => return None,
    };
    if val == 0 {
        return None;
    }
    u32::try_from(val).ok()
}

// --- PubKeyCache -------------------------------------------------------------

/// Clock source for [`PubKeyCache`] (injectable in tests).
pub type CacheClock = Arc<dyn Fn() -> Instant + Send + Sync>;

#[derive(Clone)]
struct PubKeyEntry {
    key: [u8; 32],
    record: String,
    expires_at: Instant,
    used: u64,
}

#[derive(Clone)]
struct PubKeyFlight {
    done: Arc<(Mutex<bool>, Condvar)>,
    epoch: u64,
}

struct PubKeyCacheInner {
    keys: HashMap<String, PubKeyEntry>,
    in_flight: HashMap<String, PubKeyFlight>,
    sequence: u64,
    epoch: u64,
}

/// Result of [`PubKeyCache::get_or_claim_fetch`].
pub enum FetchClaim {
    Cached {
        key: [u8; 32],
        epoch: u64,
    },
    Leader {
        done: Arc<(Mutex<bool>, Condvar)>,
        epoch: u64,
    },
    Follower {
        done: Arc<(Mutex<bool>, Condvar)>,
        epoch: u64,
    },
}

/// Bounded TTL + LRU X25519 peer public-key cache with epoch-guarded in-flight
/// request coalescing (`pubKeyCache`).
pub struct PubKeyCache {
    inner: Mutex<PubKeyCacheInner>,
    now: CacheClock,
}

impl Default for PubKeyCache {
    fn default() -> Self {
        Self::new()
    }
}

impl PubKeyCache {
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(Arc::new(Instant::now))
    }

    #[must_use]
    pub fn with_clock(now: CacheClock) -> Self {
        Self {
            inner: Mutex::new(PubKeyCacheInner {
                keys: HashMap::new(),
                in_flight: HashMap::new(),
                sequence: 0,
                epoch: 0,
            }),
            now,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys
            .len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .epoch
    }

    #[must_use]
    pub fn get(&self, uid: &str) -> Option<[u8; 32]> {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        self.get_locked(&mut st, uid)
    }

    fn get_locked(&self, st: &mut PubKeyCacheInner, uid: &str) -> Option<[u8; 32]> {
        let now = (self.now)();
        let expired = st.keys.get(uid).is_some_and(|e| e.expires_at <= now);
        if expired {
            st.keys.remove(uid);
            return None;
        }
        let entry = st.keys.get_mut(uid)?;
        st.sequence = st.sequence.wrapping_add(1);
        entry.used = st.sequence;
        Some(entry.key)
    }

    pub fn put(&self, uid: &str, key: [u8; 32]) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        self.put_locked(&mut st, uid, key, String::new());
    }

    /// Admits a fetch result only if `epoch` is still current (`putAt`).
    pub fn put_at(&self, uid: &str, key: [u8; 32], epoch: u64, record: Option<&str>) -> bool {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if st.epoch != epoch {
            return false;
        }
        self.put_locked(&mut st, uid, key, record.unwrap_or("").to_owned());
        true
    }

    fn put_locked(&self, st: &mut PubKeyCacheInner, uid: &str, key: [u8; 32], record: String) {
        let now = (self.now)();
        st.keys.retain(|_, e| e.expires_at > now);
        if !st.keys.contains_key(uid)
            && st.keys.len() >= PUB_KEY_CACHE_CAPACITY
            && let Some(oldest_uid) = st
                .keys
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
        {
            st.keys.remove(&oldest_uid);
        }
        st.sequence = st.sequence.wrapping_add(1);
        st.keys.insert(
            uid.to_owned(),
            PubKeyEntry {
                key,
                record,
                expires_at: now + PUB_KEY_CACHE_TTL,
                used: st.sequence,
            },
        );
    }

    /// Removes `uid` if its cached key equals `rejected` (`forgetKey`).
    pub fn forget_key(&self, uid: &str, rejected: [u8; 32]) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if st.keys.get(uid).is_some_and(|e| e.key == rejected) {
            st.keys.remove(uid);
        }
    }

    /// Returns the signed key record cached for `(uid, key)`, or `""`
    /// (`recordFor`).
    #[must_use]
    pub fn record_for(&self, uid: &str, key: [u8; 32]) -> String {
        let now = (self.now)();
        let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        match st.keys.get(uid) {
            Some(e) if e.key == key && e.expires_at > now => e.record.clone(),
            _ => String::new(),
        }
    }

    /// Claims or joins an in-flight lookup for `uid` (`getOrClaimFetch`).
    pub fn get_or_claim_fetch(&self, uid: &str) -> FetchClaim {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(key) = self.get_locked(&mut st, uid) {
            return FetchClaim::Cached {
                key,
                epoch: st.epoch,
            };
        }
        if let Some(existing) = st.in_flight.get(uid) {
            return FetchClaim::Follower {
                done: Arc::clone(&existing.done),
                epoch: existing.epoch,
            };
        }
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let epoch = st.epoch;
        st.in_flight.insert(
            uid.to_owned(),
            PubKeyFlight {
                done: Arc::clone(&done),
                epoch,
            },
        );
        FetchClaim::Leader { done, epoch }
    }

    /// Completes an in-flight lookup for `(uid, epoch)` and wakes followers
    /// (`finishFetch`).
    pub fn finish_fetch(&self, uid: &str, epoch: u64) {
        let flight = {
            let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if st.in_flight.get(uid).is_some_and(|f| f.epoch == epoch) {
                st.in_flight.remove(uid)
            } else {
                None
            }
        };
        if let Some(f) = flight {
            signal_done(&f.done);
        }
    }

    /// Clears all entries, increments the epoch, and wakes all waiters (`clear`).
    pub fn clear(&self) {
        let flights: Vec<PubKeyFlight> = {
            let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            st.keys.clear();
            st.epoch = st.epoch.wrapping_add(1);
            st.in_flight.drain().map(|(_, f)| f).collect()
        };
        for f in flights {
            signal_done(&f.done);
        }
    }
}

fn signal_done(pair: &(Mutex<bool>, Condvar)) {
    let (mu, cv) = pair;
    let mut done = mu.lock().unwrap_or_else(PoisonError::into_inner);
    *done = true;
    cv.notify_all();
}

fn wait_done(pair: &(Mutex<bool>, Condvar)) {
    let (mu, cv) = pair;
    let mut done = mu.lock().unwrap_or_else(PoisonError::into_inner);
    while !*done {
        done = cv.wait(done).unwrap_or_else(PoisonError::into_inner);
    }
}

fn wait_done_timeout(pair: &(Mutex<bool>, Condvar), timeout: Duration) -> bool {
    let (mu, cv) = pair;
    let mut done = mu.lock().unwrap_or_else(PoisonError::into_inner);
    let deadline = Instant::now() + timeout;
    while !*done {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return *done;
        };
        if rem.is_zero() {
            return *done;
        }
        let (guard, _) = cv
            .wait_timeout(done, rem)
            .unwrap_or_else(PoisonError::into_inner);
        done = guard;
    }
    true
}

fn is_done(pair: &(Mutex<bool>, Condvar)) -> bool {
    *pair.0.lock().unwrap_or_else(PoisonError::into_inner)
}

// --- ScopeKeyStore -----------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ScopeKeyPullKey {
    scope: i64,
    key_id: u32,
}

/// Follower decrypt callback queued behind an in-flight scope-key pull
/// (`scopeDecryptWork`).
pub struct ScopeDecryptWork {
    pub resolve: Box<dyn FnOnce() -> String + Send>,
    pub emit: Box<dyn FnOnce(String) + Send>,
}

struct ScopeKeyStoreInner {
    keys: HashMap<i64, HashMap<u32, Zeroizing<[u8; 32]>>>,
    latest: HashMap<i64, u32>,
    refused: HashMap<i64, HashSet<u32>>,
    in_flight: HashSet<ScopeKeyPullKey>,
    waiters: HashMap<ScopeKeyPullKey, Vec<ScopeDecryptWork>>,
    generation: u64,
    epoch: u64,
}

/// Per-scope (channel ID, `0` = global) chat key store with refusal tracking,
/// monotonic send generation, and bounded follower replay (`scopeKeyStore`).
pub struct ScopeKeyStore {
    inner: Mutex<ScopeKeyStoreInner>,
    updated: Condvar,
}

impl Default for ScopeKeyStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ScopeKeyStore {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(ScopeKeyStoreInner {
                keys: HashMap::new(),
                latest: HashMap::new(),
                refused: HashMap::new(),
                in_flight: HashSet::new(),
                waiters: HashMap::new(),
                generation: 0,
                epoch: 0,
            }),
            updated: Condvar::new(),
        }
    }

    /// Returns the monotonic epoch (incremented on every [`Self::clear`]).
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .epoch
    }

    /// Installs the scope's current generation (advancing `latest` monotonically).
    pub fn put(&self, scope: i64, id: u32, key: [u8; 32]) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        Self::store_locked(&mut st, scope, id, key);
        let entry = st.latest.entry(scope).or_insert(id);
        if id > *entry {
            *entry = id;
        }
        st.generation = st.generation.wrapping_add(1);
        self.updated.notify_all();
    }

    /// Installs an archival generation without changing the send generation
    /// (`putGen`).
    pub fn put_gen(&self, scope: i64, id: u32, key: [u8; 32]) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        Self::store_locked(&mut st, scope, id, key);
        st.generation = st.generation.wrapping_add(1);
        self.updated.notify_all();
    }

    fn store_locked(st: &mut ScopeKeyStoreInner, scope: i64, id: u32, key: [u8; 32]) {
        st.keys
            .entry(scope)
            .or_default()
            .insert(id, Zeroizing::new(key));
        if let Some(refused) = st.refused.get_mut(&scope) {
            refused.remove(&id);
        }
    }

    #[must_use]
    pub fn get(&self, scope: i64, id: u32) -> Option<Zeroizing<[u8; 32]>> {
        let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.keys.get(&scope)?.get(&id).cloned()
    }

    #[must_use]
    pub fn has(&self, scope: i64, id: u32) -> bool {
        let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.keys.get(&scope).is_some_and(|m| m.contains_key(&id))
    }

    #[must_use]
    pub fn current(&self, scope: i64) -> Option<(u32, Zeroizing<[u8; 32]>)> {
        let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let &id = st.latest.get(&scope)?;
        let key = st.keys.get(&scope)?.get(&id)?.clone();
        Some((id, key))
    }

    /// Marks generations permanently refused by the server (`markRefused`).
    /// Already-installed keys are never revoked by a refusal.
    pub fn mark_refused(&self, scope: i64, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        for &id in ids {
            if st.keys.get(&scope).is_some_and(|m| m.contains_key(&id)) {
                continue;
            }
            st.refused.entry(scope).or_default().insert(id);
        }
        st.generation = st.generation.wrapping_add(1);
        self.updated.notify_all();
    }

    #[must_use]
    pub fn is_refused(&self, scope: i64, id: u32) -> bool {
        let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.refused.get(&scope).is_some_and(|m| m.contains(&id))
    }

    /// Snapshot of update generation (take BEFORE sending a key request).
    #[must_use]
    pub fn update_generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .generation
    }

    /// Waits up to `timeout` for the update generation to advance beyond `generation`.
    pub fn wait_for_update(&self, generation: u64, timeout: Duration) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let deadline = Instant::now() + timeout;
        while st.generation == generation {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if rem.is_zero() {
                break;
            }
            let (guard, _) = self
                .updated
                .wait_timeout(st, rem)
                .unwrap_or_else(PoisonError::into_inner);
            st = guard;
        }
    }

    pub fn claim_pull(&self, scope: i64, key_id: u32) -> bool {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.in_flight.insert(ScopeKeyPullKey { scope, key_id })
    }

    pub fn release_pull(&self, scope: i64, key_id: u32) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.in_flight.remove(&ScopeKeyPullKey { scope, key_id });
        st.generation = st.generation.wrapping_add(1);
        self.updated.notify_all();
    }

    /// Claims leader ownership or queues `work` as a follower (capped at
    /// [`MAX_SCOPE_DECRYPT_WAITERS`]) (`queuePull`).
    /// Returns `(is_leader, accepted_or_queued, epoch, returned_work_if_leader)`.
    pub fn queue_pull(
        &self,
        scope: i64,
        key_id: u32,
        work: ScopeDecryptWork,
    ) -> (bool, bool, u64, Option<ScopeDecryptWork>) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let epoch = st.epoch;
        let pk = ScopeKeyPullKey { scope, key_id };
        if st.in_flight.contains(&pk) {
            let waiters = st.waiters.entry(pk).or_default();
            if waiters.len() >= MAX_SCOPE_DECRYPT_WAITERS {
                return (false, false, epoch, None);
            }
            waiters.push(work);
            return (false, true, epoch, None);
        }
        st.in_flight.insert(pk);
        (true, true, epoch, Some(work))
    }

    /// Finishes an in-flight pull bound to `epoch` and returns
    /// `(queued_followers, still_current)` (`finishQueuedPull`).
    /// If [`Self::clear`] advanced the epoch in the meantime, leaves the newer
    /// session's state untouched and returns `(Vec::new(), false)`.
    pub fn finish_queued_pull(
        &self,
        scope: i64,
        key_id: u32,
        epoch: u64,
    ) -> (Vec<ScopeDecryptWork>, bool) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if st.epoch != epoch {
            return (Vec::new(), false);
        }
        let pk = ScopeKeyPullKey { scope, key_id };
        let waiters = st.waiters.remove(&pk).unwrap_or_default();
        st.in_flight.remove(&pk);
        st.generation = st.generation.wrapping_add(1);
        self.updated.notify_all();
        (waiters, true)
    }

    /// Returns `(total_scope_keys, total_refused_keys, pending_key_pulls)`.
    #[must_use]
    pub fn stats(&self) -> (usize, usize, usize) {
        let st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let keys: usize = st.keys.values().map(HashMap::len).sum();
        let refused: usize = st.refused.values().map(HashSet::len).sum();
        (keys, refused, st.in_flight.len())
    }

    /// Clears all keys, refusals, advances the epoch, and wakes any waiters.
    pub fn clear(&self) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.keys.clear();
        st.latest.clear();
        st.refused.clear();
        st.in_flight.clear();
        st.waiters.clear();
        st.epoch = st.epoch.wrapping_add(1);
        st.generation = st.generation.wrapping_add(1);
        self.updated.notify_all();
    }
}

// --- LegacyDmReplay ----------------------------------------------------------

struct LegacyReplayInner {
    seen: HashSet<[u8; 32]>,
    order: VecDeque<[u8; 32]>,
}

/// Bounded FIFO replay guard for opened legacy NaCl box DM ciphertexts
/// (`legacyDMReplay`).
pub struct LegacyDmReplay {
    inner: Mutex<LegacyReplayInner>,
}

impl Default for LegacyDmReplay {
    fn default() -> Self {
        Self::new()
    }
}

impl LegacyDmReplay {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(LegacyReplayInner {
                seen: HashSet::new(),
                order: VecDeque::new(),
            }),
        }
    }

    /// Reports whether the opened ciphertext box is new, and remembers its
    /// decoded SHA-256 digest (`legacyDMReplay.first`).
    #[must_use]
    pub fn first(&self, box_b64: &str) -> bool {
        let raw = BASE64_STD.decode(box_b64.as_bytes()).unwrap_or_default();
        let sum: [u8; 32] = Sha256::digest(&raw).into();
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if st.seen.contains(&sum) {
            return false;
        }
        if st.order.len() >= LEGACY_DM_REPLAY_CAP
            && let Some(oldest) = st.order.pop_front()
        {
            st.seen.remove(&oldest);
        }
        st.seen.insert(sum);
        st.order.push_back(sum);
        true
    }

    pub fn clear(&self) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.seen.clear();
        st.order.clear();
    }
}

// --- Transport & PeerKeyLookup -----------------------------------------------

/// Structured error returned by a control-channel request (`requestFailure`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestFailure {
    pub response: WireError,
}

impl fmt::Display for RequestFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.response.message)
    }
}

impl std::error::Error for RequestFailure {}

/// Transport error returned by [`E2eeTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum E2eeTransportError {
    NotConnected,
    Failed(RequestFailure),
    Other(String),
}

impl fmt::Display for E2eeTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConnected => f.write_str("not connected"),
            Self::Failed(rf) => rf.fmt(f),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for E2eeTransportError {}

/// Outcome of a peer E2E public-key directory lookup (`peerKeyLookup`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerKeyLookup {
    Failed,
    Found,
    Absent,
}

/// Narrow transport/UI trait connecting [`E2eeController`] to Wave 7D's
/// connection manager or test harnesses.
pub trait E2eeTransport: Send + Sync {
    /// Writes a control frame on `conn_id` (or the current connection if `None`).
    fn write_frame(
        &self,
        conn_id: Option<u64>,
        msg_type: MessageType,
        payload: Vec<u8>,
    ) -> Result<(), E2eeTransportError>;

    /// Sends a request frame on `conn_id` and waits for `expect_type`.
    fn request_frame(
        &self,
        conn_id: Option<u64>,
        req_type: MessageType,
        expect_type: MessageType,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> Result<Frame, E2eeTransportError>;

    /// Sends an acknowledged `ChatSend` on `conn_id` (`sendChatAcknowledgedOn`).
    fn send_chat_acknowledged(
        &self,
        conn_id: Option<u64>,
        msg: &ChatSend,
    ) -> Result<(), E2eeTransportError>;

    /// Emits a named event (`"event"`, `"servererror"`, `"device_event"`,
    /// `"device_revoked"`, `"device_history"`, `"media_key"`, etc.).
    fn emit_event(&self, name: &str, payload_json: &str);

    /// Returns the currently active connection ID (`None` if disconnected).
    fn current_conn_id(&self) -> Option<u64>;
}

/// Callback invoked when a received legacy DM change is opened (`m.dmChanges`).
pub type DmChangeRecorder = Arc<dyn Fn(&str, &DmChange) -> String + Send + Sync>;

/// Callback invoked when a contact's identity change is confirmed to trigger
/// `apply_ratchet_trust_reset(uid)`.
pub type TrustResetHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Snapshot of connection-level E2EE metadata held by [`E2eeController`].
#[derive(Clone, Default)]
pub struct E2eeConnectionState {
    pub conn_id: Option<u64>,
    pub conn_epoch: u64,
    pub closed: bool,
    pub rules_pending: bool,
    pub tab_id: String,
    pub addr: String,
    pub unique_id: String,
    pub client_id: String,
    pub device_id: String,
    pub fingerprint: String,
    pub is_guest: bool,
    pub keyless: bool,
    pub supports_devices: bool,
    pub supports_dm_devices: bool,
    pub supports_media_e2ee: bool,
    pub identity: Option<Identity>,
}

/// RAII permit bounding concurrent background decrypt tasks to [`MAX_ASYNC_DECRYPTS`].
struct DecryptPermit {
    active: Arc<AtomicUsize>,
}

impl Drop for DecryptPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Complete client E2EE, Devices, Revocations, Media E2EE, and DM coordinator
/// backing `connManager`'s E2EE surface across all 14 ported Go files.
pub struct E2eeController {
    transport: Arc<dyn E2eeTransport>,
    state: Mutex<E2eeConnectionState>,
    disconnect_cv: Condvar,
    pub pub_keys: PubKeyCache,
    pub scope_keys: ScopeKeyStore,
    pub dm_devices: DmDeviceCache,
    pub legacy_dms: LegacyDmReplay,
    pub trust: Arc<DmTrustStore>,
    pub own_revocations: Arc<OwnRevocationsStore>,
    pub signed_revocations: Arc<SignedRevocationsStore>,
    pub revocation_notices: RevocationNoticeTracker,
    pub device_links: DeviceLinkState,
    pub call_media_cache: CallMediaStateCache,
    pub media_failures: MediaKeyFailureLimiter,
    media_roster: Mutex<HashMap<String, MediaRosterEntry>>,
    confirm_peer_change: Mutex<Option<PeerChangeConfirmer>>,
    dm_change_recorder: Mutex<Option<DmChangeRecorder>>,
    trust_reset_hook: Mutex<Option<TrustResetHook>>,
    ratchet_consumer: Mutex<Option<Arc<RatchetConsumer>>>,
    ratchet_blocked_reason: Mutex<String>,
    active_decrypts: Arc<AtomicUsize>,
    pending_dm_changes: Mutex<VecDeque<(u64, ChatBroadcast, String)>>,
}

impl E2eeController {
    /// Creates a new controller backed by `transport` and `trust`.
    #[must_use]
    pub fn new(transport: Arc<dyn E2eeTransport>, trust: Arc<DmTrustStore>) -> Self {
        Self {
            transport,
            state: Mutex::new(E2eeConnectionState::default()),
            disconnect_cv: Condvar::new(),
            pub_keys: PubKeyCache::new(),
            scope_keys: ScopeKeyStore::new(),
            dm_devices: DmDeviceCache::new(),
            legacy_dms: LegacyDmReplay::new(),
            trust,
            own_revocations: Arc::new(OwnRevocationsStore::new()),
            signed_revocations: Arc::new(SignedRevocationsStore::new()),
            revocation_notices: RevocationNoticeTracker::new(),
            device_links: DeviceLinkState::new(),
            call_media_cache: CallMediaStateCache::new(),
            media_failures: MediaKeyFailureLimiter::new(),
            media_roster: Mutex::new(HashMap::new()),
            confirm_peer_change: Mutex::new(None),
            dm_change_recorder: Mutex::new(None),
            trust_reset_hook: Mutex::new(None),
            ratchet_consumer: Mutex::new(None),
            ratchet_blocked_reason: Mutex::new(String::new()),
            active_decrypts: Arc::new(AtomicUsize::new(0)),
            pending_dm_changes: Mutex::new(VecDeque::new()),
        }
    }

    /// Updates connection metadata under lock.
    pub fn update_state(&self, f: impl FnOnce(&mut E2eeConnectionState)) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut st);
    }

    /// Returns a cloned snapshot of connection metadata.
    #[must_use]
    pub fn state(&self) -> E2eeConnectionState {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Configures capabilities received in `AuthResponse`.
    pub fn apply_capabilities(&self, caps: &[String]) {
        self.update_state(|st| {
            st.supports_devices = caps.iter().any(|c| c == CAPABILITY_DEVICES);
            st.supports_dm_devices = caps.iter().any(|c| c == CAPABILITY_DM_DEVICES);
            st.supports_media_e2ee = super::media_e2ee::media_e2ee_supported(caps);
        });
    }

    pub fn set_peer_change_confirmer(&self, confirmer: Option<PeerChangeConfirmer>) {
        *self
            .confirm_peer_change
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = confirmer;
    }

    pub fn set_dm_change_recorder(&self, recorder: Option<DmChangeRecorder>) {
        *self
            .dm_change_recorder
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = recorder;
    }

    pub fn set_trust_reset_hook(&self, hook: Option<TrustResetHook>) {
        *self
            .trust_reset_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    pub fn set_ratchet_consumer(&self, consumer: Option<Arc<RatchetConsumer>>) {
        *self
            .ratchet_consumer
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = consumer;
    }

    pub fn set_ratchet_blocked_reason(&self, reason: impl Into<String>) {
        *self
            .ratchet_blocked_reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = reason.into();
    }

    pub fn set_media_roster(&self, roster: HashMap<String, MediaRosterEntry>) {
        *self
            .media_roster
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = roster;
    }

    #[must_use]
    pub fn media_roster(&self) -> HashMap<String, MediaRosterEntry> {
        self.media_roster
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Resets per-connection caches on disconnect (waking any blocked key pulls
    /// and directory retry waits).
    pub fn on_disconnect(&self) {
        self.update_state(|st| {
            st.conn_id = None;
            st.conn_epoch = st.conn_epoch.wrapping_add(1);
            st.closed = true;
            st.rules_pending = false;
        });
        self.disconnect_cv.notify_all();
        self.pub_keys.clear();
        self.scope_keys.clear();
        self.dm_devices.clear();
        self.legacy_dms.clear();
        self.device_links.clear();
        self.call_media_cache.clear();
        self.media_failures.clear();
        self.revocation_notices.clear();
        self.media_roster
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.pending_dm_changes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Waits up to `delay`, returning `false` early if the connection disconnects
    /// or its epoch/conn_id changes.
    fn wait_retry_or_disconnect(
        &self,
        conn_epoch: u64,
        conn_id: Option<u64>,
        delay: Duration,
    ) -> bool {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let deadline = Instant::now() + delay;
        loop {
            if st.closed
                || st.conn_epoch != conn_epoch
                || (conn_id.is_some() && st.conn_id != conn_id)
            {
                return false;
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            if rem.is_zero() {
                return true;
            }
            let (guard, _) = self
                .disconnect_cv
                .wait_timeout(st, rem)
                .unwrap_or_else(PoisonError::into_inner);
            st = guard;
        }
    }

    fn require_identity(&self) -> Result<Identity, String> {
        self.state()
            .identity
            .ok_or_else(|| "no active identity".to_owned())
    }

    fn write_wire<T: noxa_netproto::WireEncode>(
        &self,
        conn_id: Option<u64>,
        msg_type: MessageType,
        msg: &T,
    ) -> Result<(), E2eeTransportError> {
        let mut payload = Vec::new();
        msg.wire_encode(&mut payload)
            .map_err(|e| E2eeTransportError::Other(e.to_string()))?;
        self.transport.write_frame(conn_id, msg_type, payload)
    }

    fn request_wire<Req: noxa_netproto::WireEncode, Resp: noxa_netproto::WireDecode + Default>(
        &self,
        conn_id: Option<u64>,
        req_type: MessageType,
        expect_type: MessageType,
        req: &Req,
        timeout: Duration,
    ) -> Result<Resp, E2eeTransportError> {
        let mut payload = Vec::new();
        req.wire_encode(&mut payload)
            .map_err(|e| E2eeTransportError::Other(e.to_string()))?;
        let frame =
            self.transport
                .request_frame(conn_id, req_type, expect_type, payload, timeout)?;
        let mut resp = Resp::default();
        resp.wire_decode(&frame.payload)
            .map_err(|e| E2eeTransportError::Other(e.to_string()))?;
        Ok(resp)
    }

    // --- e2e.go key publication & scope keys ---------------------------------

    /// Publishes the client's signed X25519 key record during connection setup
    /// (`publishE2EKeyConn`).
    pub fn publish_e2e_key(&self, conn_id: u64, uid: &str) -> Result<(), String> {
        let id = self.require_identity()?;
        let record = signed_e2e_key_record(&id, uid)?;
        self.write_wire(
            Some(conn_id),
            MSG_KEY_PUBLISH,
            &KeyPublish { public_key: record },
        )
        .map_err(|e| e.to_string())
    }

    /// Re-publishes the signed E2EE key record after server rules acceptance
    /// (`republishE2EKeyAfterRules`).
    pub fn republish_e2e_key_after_rules(
        &self,
        conn_id: u64,
        epoch: u64,
        frame: &Frame,
    ) -> Result<(), String> {
        let mut rules = ServerRules::default();
        if rules.wire_decode(&frame.payload).is_err() {
            return Ok(());
        }
        let (id, uid) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.conn_id != Some(conn_id) || st.conn_epoch != epoch || st.closed {
                return Ok(());
            }
            if !rules.hash.is_empty() {
                st.rules_pending = true;
                return Ok(());
            }
            if !rules.text.is_empty() || !st.rules_pending {
                return Ok(());
            }
            st.rules_pending = false;
            match (&st.identity, st.unique_id.is_empty()) {
                (Some(id), false) => (id.clone(), st.unique_id.clone()),
                _ => return Ok(()),
            }
        };
        let record = signed_e2e_key_record(&id, &uid)?;
        let current = {
            let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.conn_id == Some(conn_id)
                && st.conn_epoch == epoch
                && !st.closed
                && st.unique_id == uid
                && st
                    .identity
                    .as_ref()
                    .is_some_and(|cur| cur.public_key == id.public_key)
        };
        if !current {
            return Ok(());
        }
        self.write_wire(
            Some(conn_id),
            MSG_KEY_PUBLISH,
            &KeyPublish { public_key: record },
        )
        .map_err(|e| e.to_string())
    }

    /// Returns this identity's X25519 public key as standard base64
    /// (`x25519PublicB64`).
    #[must_use]
    pub fn x25519_public_b64(&self) -> String {
        let Ok(id) = self.require_identity() else {
            return String::new();
        };
        let Ok(pub_key) = id.x25519_public() else {
            return String::new();
        };
        BASE64_STD.encode(pub_key)
    }

    /// Unseals and installs a pushed `ChannelKey` frame (`handleChannelKey`).
    pub fn handle_channel_key(&self, frame: &Frame) {
        let mut ck = ChannelKey::default();
        if ck.wire_decode(&frame.payload).is_err() {
            return;
        }
        let Ok(id) = self.require_identity() else {
            return;
        };
        let Ok((pub_key, priv_raw)) = id.x25519() else {
            return;
        };
        let priv_key = Zeroizing::new(priv_raw);
        let Some(key) = unseal_channel_key(&ck, &pub_key, &priv_key) else {
            let msg = format!("failed to unseal chat key (channel {})", ck.channel_id);
            self.transport.emit_event(
                "servererror",
                &serde_json::to_string(&msg).unwrap_or_default(),
            );
            return;
        };
        self.scope_keys.put(ck.channel_id, ck.key_id, *key);
    }

    /// Installs archival keys and marks refused generations from a
    /// `ChatKeyBundle` frame (`handleChatKeyBundle`).
    pub fn handle_chat_key_bundle(&self, frame: &Frame) {
        let mut bundle = ChatKeyBundle::default();
        if bundle.wire_decode(&frame.payload).is_err() {
            return;
        }
        self.install_keys(bundle.channel_id, &bundle.keys);
        self.scope_keys
            .mark_refused(bundle.channel_id, &bundle.refused);
    }

    /// Unseals archival generations without advancing `latest` (`installKeys`).
    pub fn install_keys(&self, scope: i64, keys: &[ChannelKey]) {
        let Ok(id) = self.require_identity() else {
            return;
        };
        let Ok((pub_key, priv_raw)) = id.x25519() else {
            return;
        };
        let priv_key = Zeroizing::new(priv_raw);
        for ck in keys {
            if let Some(key) = unseal_channel_key(ck, &pub_key, &priv_key) {
                self.scope_keys.put_gen(scope, ck.key_id, *key);
            }
        }
    }

    /// Unseals current scope generations, advancing `latest`
    /// (`installCurrentKeys`).
    pub fn install_current_keys(&self, scope: i64, keys: &[ChannelKey]) {
        let Ok(id) = self.require_identity() else {
            return;
        };
        let Ok((pub_key, priv_raw)) = id.x25519() else {
            return;
        };
        let priv_key = Zeroizing::new(priv_raw);
        for ck in keys {
            if let Some(key) = unseal_channel_key(ck, &pub_key, &priv_key) {
                self.scope_keys.put(scope, ck.key_id, *key);
            }
        }
    }

    /// Requests missing key generations for `scope` (capped at [`MAX_KEY_REQUEST`])
    /// (`requestKeys`).
    pub fn request_keys(&self, scope: i64, ids: &[u32]) -> Result<(), String> {
        let mut want: Vec<u32> = ids
            .iter()
            .copied()
            .filter(|&id| !self.scope_keys.has(scope, id))
            .collect();
        if want.is_empty() {
            return Ok(());
        }
        if want.len() > MAX_KEY_REQUEST {
            want.truncate(MAX_KEY_REQUEST);
        }
        self.write_wire(
            None,
            MSG_CHAT_KEY_REQUEST,
            &ChatKeyRequest {
                channel_id: scope,
                key_ids: want,
            },
        )
        .map_err(|e| e.to_string())
    }

    // --- Diagnostics ---------------------------------------------------------

    /// Builds [`E2eeDiagnostics`] for `peer_unique_id` (`e2eeDiagnostics`).
    pub fn e2ee_diagnostics(&self, peer_unique_id: &str) -> Result<E2eeDiagnostics, String> {
        let mut d = E2eeDiagnostics {
            peer_unique_id: peer_unique_id.to_owned(),
            ..Default::default()
        };
        let consumer = self
            .ratchet_consumer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(c) = consumer {
            let sticky = c.sticky_code();
            if sticky.is_empty() {
                d.cipher = RATCHET_CIPHER_DESCRIPTION.to_owned();
                d.protocol = RATCHET_PROTOCOL.to_owned();
                d.active = true;
            } else {
                d.unavailable = format!(
                    "secure messaging needs recovery: Settings → Devices → Recover secure messaging ({sticky})"
                );
            }
        } else {
            let reason = self
                .ratchet_blocked_reason
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if !reason.is_empty() {
                d.unavailable = reason;
            } else {
                d.unavailable = "secure messaging is not active on this connection".to_owned();
            }
        }
        d.cached_peers = self.pub_keys.len();
        let (scope_keys, refused_keys, pending_pulls) = self.scope_keys.stats();
        d.scope_keys = scope_keys;
        d.refused_keys = refused_keys;
        d.pending_key_pulls = pending_pulls;

        if peer_unique_id.is_empty() {
            return Ok(d);
        }
        let Some(peer) = self.peer_pub_key(peer_unique_id) else {
            return Ok(d);
        };
        let id = self.require_identity()?;
        let record = self.pub_keys.record_for(peer_unique_id, peer);
        d.set_peer(&id, &self.state().unique_id, &peer, &record)?;
        Ok(d)
    }

    // --- Peer key lookup & trust verification --------------------------------

    /// Checks whether a cached peer key still matches the settled persistent pin
    /// (`verifiedCachedPeer`).
    #[must_use]
    pub fn verified_cached_peer(&self, uid: &str, key: [u8; 32]) -> bool {
        let encoded = self.pub_keys.record_for(uid, key);
        let st = self.state();
        let trusted = st.identity.as_ref().is_some_and(|id| {
            self.trust
                .is_cached_record_trusted(id, &st.addr, uid, key, &encoded)
        });
        if !trusted {
            self.pub_keys.forget_key(uid, key);
        }
        trusted
    }

    /// Resolves a peer's verified X25519 public key (`peerPubKey`).
    #[must_use]
    pub fn peer_pub_key(&self, unique_id: &str) -> Option<[u8; 32]> {
        let (key, status) = self.lookup_peer_pub_key(unique_id);
        (status == PeerKeyLookup::Found).then_some(key)
    }

    /// Resolves a peer's X25519 public key, distinguishing `Found`, `Absent`,
    /// and `Failed`, with epoch-guarded in-flight coalescing and bounded
    /// retry-after backoff (`lookupPeerPubKey`).
    pub fn lookup_peer_pub_key(&self, unique_id: &str) -> ([u8; 32], PeerKeyLookup) {
        let mut leader_claim = None;
        for _ in 0..3u8 {
            match self.pub_keys.get_or_claim_fetch(unique_id) {
                FetchClaim::Cached { key, .. } => {
                    if self.verified_cached_peer(unique_id, key) {
                        return (key, PeerKeyLookup::Found);
                    }
                    // Cache entry was invalidated against the persistent pin; retry boundedly.
                }
                FetchClaim::Follower { done, .. } => {
                    wait_done(&done);
                    if let Some(key) = self.pub_keys.get(unique_id) {
                        if self.verified_cached_peer(unique_id, key) {
                            return (key, PeerKeyLookup::Found);
                        }
                        return ([0u8; 32], PeerKeyLookup::Failed);
                    }
                    // Leader finished without caching; retry boundedly to claim or observe.
                }
                FetchClaim::Leader { done, epoch } => {
                    leader_claim = Some((done, epoch));
                    break;
                }
            }
        }
        let Some((done, epoch)) = leader_claim else {
            return ([0u8; 32], PeerKeyLookup::Failed);
        };

        struct FinishGuard<'a> {
            cache: &'a PubKeyCache,
            uid: &'a str,
            epoch: u64,
        }
        impl Drop for FinishGuard<'_> {
            fn drop(&mut self) {
                self.cache.finish_fetch(self.uid, self.epoch);
            }
        }
        let _finish = FinishGuard {
            cache: &self.pub_keys,
            uid: unique_id,
            epoch,
        };

        let st = self.state();
        let conn_id = st.conn_id.or_else(|| self.transport.current_conn_id());
        let Some(identity) = st.identity else {
            return ([0u8; 32], PeerKeyLookup::Failed);
        };
        let Ok(pin_target) = self.trust.peer_pin_path(&identity, &st.addr, unique_id) else {
            return ([0u8; 32], PeerKeyLookup::Failed);
        };
        if self.state().conn_id != st.conn_id {
            return ([0u8; 32], PeerKeyLookup::Failed);
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut resp = KeyResponse::default();
        let mut got_resp = false;
        for attempt in 0..3u8 {
            if is_done(&done) {
                return ([0u8; 32], PeerKeyLookup::Failed);
            }
            match self.request_wire::<KeyRequest, KeyResponse>(
                conn_id,
                MSG_KEY_REQUEST,
                MSG_KEY_RESPONSE,
                &KeyRequest {
                    unique_id: unique_id.to_owned(),
                    devices: false,
                },
                Duration::from_secs(5),
            ) {
                Ok(r) => {
                    resp = r;
                    got_resp = true;
                    break;
                }
                Err(E2eeTransportError::Failed(rf))
                    if attempt < 2
                        && rf.response.retry_after_ms > 0
                        && rf.response.retry_after_ms <= 10_000 =>
                {
                    let delay = Duration::from_millis(rf.response.retry_after_ms as u64);
                    if Instant::now() + delay > deadline {
                        return ([0u8; 32], PeerKeyLookup::Failed);
                    }
                    if wait_done_timeout(&done, delay) {
                        return ([0u8; 32], PeerKeyLookup::Failed);
                    }
                }
                Err(_) => return ([0u8; 32], PeerKeyLookup::Failed),
            }
        }
        if !got_resp || resp.unique_id != unique_id {
            return ([0u8; 32], PeerKeyLookup::Failed);
        }
        if resp.public_key.is_empty() {
            return ([0u8; 32], PeerKeyLookup::Absent);
        }

        let confirmer = self
            .confirm_peer_change
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let trust_reset = self
            .trust_reset_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut confirmed = false;
        let Ok(key) = self.trust.verify_peer_record_at(
            unique_id,
            &resp.public_key,
            true,
            &pin_target,
            confirmer.as_ref(),
            || {
                self.dm_devices.forget(&[unique_id]);
                confirmed = true;
            },
        ) else {
            return ([0u8; 32], PeerKeyLookup::Failed);
        };
        if confirmed && let Some(hook) = trust_reset {
            hook(unique_id);
        }
        if !self
            .pub_keys
            .put_at(unique_id, key, epoch, Some(&resp.public_key))
        {
            return ([0u8; 32], PeerKeyLookup::Failed);
        }
        (key, PeerKeyLookup::Found)
    }

    // --- dm_devices.go integration -------------------------------------------

    #[must_use]
    pub fn dm_devices_active(&self) -> bool {
        let st = self.state();
        st.supports_dm_devices && !st.device_id.is_empty()
    }

    pub fn forget_dm_devices(&self, uids: &[&str]) {
        self.dm_devices.forget(uids);
    }

    /// Requests `uid`'s key record + device directory, honouring one short
    /// disconnect-aware rate-limit pause (`requestDeviceDirectory`).
    pub fn request_device_directory(
        &self,
        conn_id: Option<u64>,
        uid: &str,
    ) -> Result<KeyResponse, String> {
        let conn_epoch = self.state().conn_epoch;
        for attempt in 0..2u8 {
            match self.request_wire::<KeyRequest, KeyResponse>(
                conn_id,
                MSG_KEY_REQUEST,
                MSG_KEY_RESPONSE,
                &KeyRequest {
                    unique_id: uid.to_owned(),
                    devices: true,
                },
                Duration::from_secs(5),
            ) {
                Ok(resp) => {
                    if resp.unique_id != uid {
                        return Err("invalid device directory response".to_owned());
                    }
                    return Ok(resp);
                }
                Err(E2eeTransportError::Failed(rf))
                    if attempt == 0
                        && rf.response.retry_after_ms > 0
                        && rf.response.retry_after_ms <= 5_000 =>
                {
                    let delay = Duration::from_millis(rf.response.retry_after_ms as u64);
                    if !self.wait_retry_or_disconnect(conn_epoch, conn_id, delay) {
                        return Err("not connected".to_owned());
                    }
                }
                Err(err) => return Err(err.to_string()),
            }
        }
        Err("device directory lookup failed".to_owned())
    }

    /// Returns verified devices of `uid`, using the bounded cache unless
    /// `force` is true (`dmDeviceList`).
    pub fn dm_device_list(&self, uid: &str, force: bool) -> Result<Vec<DmTrustedDevice>, String> {
        let now = Instant::now();
        let st = self.state();
        let conn_id = st.conn_id.or_else(|| self.transport.current_conn_id());
        let own_uid = st.unique_id.clone();
        let identity = st
            .identity
            .clone()
            .ok_or_else(|| "no active identity".to_owned())?;

        let pin_target = if uid != own_uid {
            Some(self.trust.peer_pin_path(&identity, &st.addr, uid)?)
        } else {
            None
        };

        let (cached_devices, epoch, cached_pin) = self.dm_devices.get_pinned(uid, now);
        if let Some(devices) = cached_devices
            && !force
        {
            if uid == own_uid {
                let own_revoked =
                    self.own_revocations
                        .load(&self.trust, &identity, &st.addr, &own_uid)?;
                return Ok(without_own_revoked_devices(devices, &own_revoked));
            }
            if let Some(ref target) = pin_target
                && let Err(err) = self
                    .trust
                    .cached_devices_still_pinned(&target.path, &cached_pin)
            {
                self.dm_devices.forget(&[uid]);
                return Err(err);
            }
            return Ok(devices);
        }

        let resp = self.request_device_directory(conn_id, uid)?;
        let (signing, encryption, verified_pin) = if uid == own_uid {
            let sig = load_public_key(&identity.public_key).map_err(|e| e.to_string())?;
            let enc = identity.x25519_public()?;
            (sig.to_vec(), enc, String::new())
        } else if !resp.devices.is_empty() {
            if resp.public_key.is_empty() {
                return Err(ERR_DM_DEVICES_UNVERIFIED.to_owned());
            }
            let target = pin_target
                .as_ref()
                .ok_or_else(|| "server identity unavailable".to_owned())?;
            let enc = self.trust.verify_peer_record_at(
                uid,
                &resp.public_key,
                false,
                target,
                None,
                || {},
            )?;
            let record = parse_key_record(&resp.public_key, uid).map_err(|e| e.to_string())?;
            (record.signing_key.clone(), enc, record.fingerprint())
        } else {
            (Vec::new(), [0u8; 32], String::new())
        };

        let stored_pins =
            self.signed_revocations
                .load_pins(&self.trust, &identity, &st.addr, uid)?;
        let own_revoked = if uid == own_uid {
            self.own_revocations
                .load(&self.trust, &identity, &st.addr, &own_uid)?
        } else {
            OwnDeviceRevocations::default()
        };

        // Drop already-revoked approvers before walking the initial chain so a
        // previously revoked device cannot vouch for descendants or sign new
        // revocations.
        let initial_list = without_revoked_approvers(&resp.devices, &stored_pins, &own_revoked);
        let mut devices = verify_dm_devices(uid, &signing, encryption, &initial_list)?;
        let consumer = self
            .ratchet_consumer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (filtered, pins, events) = apply_device_revocations(
            &self.signed_revocations,
            &self.revocation_notices,
            &self.trust,
            Some(&identity),
            &st.addr,
            &st.tab_id,
            uid,
            &devices,
            &resp.revocations,
            consumer.as_deref(),
        )?;
        for ev in events {
            if let Ok(json) = serde_json::to_string(&ev) {
                self.transport.emit_event("device_revoked", &json);
            }
        }
        devices = filtered;

        // Re-walk the approval chain without any approvers revoked in this
        // listing (or locally) so transitive descendants are never trusted.
        let reduced = without_revoked_approvers(&resp.devices, &pins, &own_revoked);
        if reduced.len() != initial_list.len() {
            let reverified = verify_dm_devices(uid, &signing, encryption, &reduced)?;
            devices = without_pinned_revocations(&reverified, &pins);
        }

        self.dm_devices
            .put_pinned(uid, devices.clone(), epoch, now, &verified_pin);
        if uid == own_uid {
            Ok(without_own_revoked_devices(devices, &own_revoked))
        } else {
            Ok(devices)
        }
    }

    /// Seals per-device DM copies for `uid` (`encryptDirectCopies`).
    /// Returns `Ok(None)` when single-copy legacy mode should be used.
    pub fn encrypt_direct_copies(
        &self,
        uid: &str,
        text: &str,
        pub_key: &[u8; 32],
        priv_key: &[u8; 32],
    ) -> Result<Option<ChatSend>, String> {
        let st = self.state();
        let recipients = match self.dm_device_list(uid, false) {
            Ok(list) if list.is_empty() => return Ok(None),
            Ok(list) => list,
            Err(err) if err == ERR_DM_DEVICES_UNVERIFIED => return Ok(None),
            Err(err) => return Err(err),
        };
        let own = if uid == st.unique_id {
            recipients.clone()
        } else {
            match self.dm_device_list(&st.unique_id, false) {
                Ok(list) => list,
                Err(err) if err == ERR_DM_DEVICES_UNVERIFIED => return Ok(None),
                Err(err) => return Err(err),
            }
        };
        if !is_self_device_trusted(&own, &st.device_id, pub_key) {
            return Ok(None);
        }
        let copies = build_dm_copies(text, priv_key, &recipients, &own, &st.device_id)?;
        Ok(Some(ChatSend {
            to_unique_id: uid.to_owned(),
            enc: true,
            client_msg_id: new_client_msg_id(),
            copies,
            ..Default::default()
        }))
    }

    /// Reports whether this desktop is currently trusted in its own account's
    /// verified device list (`selfDeviceTrusted`).
    #[must_use]
    pub fn self_device_trusted(&self) -> bool {
        let Ok(id) = self.require_identity() else {
            return false;
        };
        let Ok(pub_key) = id.x25519_public() else {
            return false;
        };
        let st = self.state();
        let Ok(devices) = self.dm_device_list(&st.unique_id, false) else {
            return false;
        };
        is_self_device_trusted(&devices, &st.device_id, &pub_key)
    }

    /// Encrypts an outgoing chat message for `"direct"`, `"channel"`, or global
    /// scope (`encryptChat`). Plaintext is never sent.
    pub fn encrypt_chat(&self, scope: &str, target: &str, text: &str) -> Result<ChatSend, String> {
        let id = self.require_identity()?;
        let (pub_key, priv_raw) = id.x25519()?;
        let priv_key = Zeroizing::new(priv_raw);

        match scope {
            "direct" => {
                let (peer, lookup) = self.lookup_peer_pub_key(target);
                match lookup {
                    PeerKeyLookup::Absent => return Err(ERR_PEER_NO_E2E_KEY.to_owned()),
                    PeerKeyLookup::Failed => {
                        return Err(format!(
                            "could not fetch the end-to-end key for {target}; try again"
                        ));
                    }
                    PeerKeyLookup::Found => {}
                }
                if self.dm_devices_active()
                    && let Some(send) = self
                        .encrypt_direct_copies(target, text, &pub_key, &priv_key)
                        .map_err(|e| {
                            format!("could not verify the devices of {target}; try again: {e}")
                        })?
                {
                    return Ok(send);
                }
                let blob = seal_dm(text, &peer, &priv_key)?;
                let record = self.pub_keys.record_for(target, peer);
                if record.is_empty() {
                    return Err("encryption identity changed during send; retry".to_owned());
                }
                Ok(ChatSend {
                    to_unique_id: target.to_owned(),
                    text: blob,
                    enc: true,
                    client_msg_id: new_client_msg_id(),
                    recipient_public_key: record,
                    ..Default::default()
                })
            }
            "channel" => {
                let channel_id: i64 = target
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid channel id {target:?}"))?;
                let (key_id, key) = self.scope_keys.current(channel_id).ok_or_else(|| {
                    "no chat key for this channel yet (rejoin or wait for re-key); plaintext messages are not allowed".to_owned()
                })?;
                let blob = seal_scope(text, &key)?;
                Ok(ChatSend {
                    channel_id: target.to_owned(),
                    text: blob,
                    enc: true,
                    key_id,
                    client_msg_id: new_client_msg_id(),
                    ..Default::default()
                })
            }
            _ => {
                let (key_id, key) = self.scope_keys.current(0).ok_or_else(|| {
                    "no global chat key yet (wait for key delivery); plaintext messages are not allowed".to_owned()
                })?;
                let blob = seal_scope(text, &key)?;
                Ok(ChatSend {
                    text: blob,
                    enc: true,
                    key_id,
                    client_msg_id: new_client_msg_id(),
                    ..Default::default()
                })
            }
        }
    }

    /// Seals a legacy per-device DM edit or delete (`encryptDirectChange`).
    pub fn encrypt_direct_change(
        &self,
        uid: &str,
        reference: &str,
        action: &str,
        text: &str,
    ) -> Result<ChatSend, String> {
        if !self.dm_devices_active() {
            return Err(ERR_DM_CHANGE_UNSUPPORTED.to_owned());
        }
        let id = self.require_identity()?;
        let (pub_key, priv_raw) = id.x25519()?;
        let priv_key = Zeroizing::new(priv_raw);
        match self.lookup_peer_pub_key(uid).1 {
            PeerKeyLookup::Found => {}
            PeerKeyLookup::Absent => return Err(ERR_PEER_NO_E2E_KEY.to_owned()),
            PeerKeyLookup::Failed => {
                return Err(format!(
                    "could not fetch the end-to-end key for {uid}; try again"
                ));
            }
        }
        let Some(mut send) = self
            .encrypt_direct_copies(uid, text, &pub_key, &priv_key)
            .map_err(|e| format!("could not verify the devices of {uid}; try again: {e}"))?
        else {
            return Err(ERR_DM_CHANGE_UNSUPPORTED.to_owned());
        };
        send.dm_action = action.to_owned();
        send.ref_client_msg_id = reference.to_owned();
        Ok(send)
    }

    /// Sends `msg` with pre-delivery stale-key / stale-devices retry
    /// (`sendChatWithKeyRetry` / `sendChatWithKeyRetryOn`).
    pub fn send_chat_with_key_retry(
        &self,
        conn_id: Option<u64>,
        msg: &ChatSend,
        plaintext: &str,
    ) -> Result<(), String> {
        let st = self.state();
        let captured = conn_id.or(st.conn_id);
        let dm_active = self.dm_devices_active();
        send_chat_with_key_retry_ops(
            msg,
            plaintext,
            &st.unique_id,
            dm_active,
            |m| self.transport.send_chat_acknowledged(captured, m),
            || captured.is_some() && self.state().conn_id == captured,
            |uid, rejected| self.pub_keys.forget_key(uid, rejected),
            |uids| self.forget_dm_devices(uids),
            |uid, text| self.encrypt_chat("direct", uid, text),
            |uid, reference, action, text| self.encrypt_direct_change(uid, reference, action, text),
            || self.self_device_trusted(),
        )
    }

    // --- Event decryption (sync + bounded async) -----------------------------

    fn try_acquire_decrypt(&self) -> Option<DecryptPermit> {
        let mut cur = self.active_decrypts.load(Ordering::Acquire);
        loop {
            if cur >= MAX_ASYNC_DECRYPTS {
                return None;
            }
            match self.active_decrypts.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(DecryptPermit {
                        active: Arc::clone(&self.active_decrypts),
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Runs a bounded background decrypt task (`startDecrypt`). Returns `false`
    /// immediately on saturation without queuing unbounded closures. Any worker
    /// drains buffered DM change events before releasing its permit.
    pub fn start_decrypt(
        self: &Arc<Self>,
        name: &'static str,
        work: impl FnOnce(Arc<Self>) + Send + 'static,
    ) -> bool {
        let Some(permit) = self.try_acquire_decrypt() else {
            return false;
        };
        let this = Arc::clone(self);
        let spawned = thread::Builder::new().name(name.to_owned()).spawn(move || {
            let _permit = permit;
            work(Arc::clone(&this));
            this.drain_pending_dm_changes();
        });
        spawned.is_ok()
    }

    fn drain_pending_dm_changes(&self) {
        loop {
            let next = self
                .pending_dm_changes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front();
            let Some((epoch, chat, payload)) = next else {
                return;
            };
            let st = self.state();
            if st.closed || st.conn_epoch != epoch {
                continue;
            }
            self.decrypt_dm_sync(chat, &payload);
        }
    }

    /// Decrypts a live event envelope (`"chat"`, `"chat_edited"`,
    /// `"announcement"`). Returns `None` when decryption was handed to a
    /// bounded async worker that will emit the resolved event (`maybeDecryptEvent`).
    pub fn maybe_decrypt_event(self: &Arc<Self>, payload: &str) -> Option<String> {
        let Ok(env) = serde_json::from_str::<serde_json::Value>(payload) else {
            return Some(payload.to_owned());
        };
        let Some(env_type) = env.get("type").and_then(|v| v.as_str()) else {
            return Some(payload.to_owned());
        };
        let Some(data) = env.get("data") else {
            return Some(payload.to_owned());
        };
        match env_type {
            "chat" => self.decrypt_chat_event(data, payload),
            "chat_edited" => self.decrypt_event_field(env_type, "body", data, payload),
            "announcement" => self.decrypt_event_field(env_type, "text", data, payload),
            _ => Some(payload.to_owned()),
        }
    }

    fn decrypt_chat_event(
        self: &Arc<Self>,
        data: &serde_json::Value,
        payload: &str,
    ) -> Option<String> {
        let Ok(raw_data) = serde_json::to_vec(data) else {
            return Some(payload.to_owned());
        };
        let mut chat = ChatBroadcast::default();
        if chat.wire_decode(&raw_data).is_err() {
            return Some(payload.to_owned());
        }
        chat.enc_verified = false;
        chat.enc_mode.clear();

        if !chat.dm_action.is_empty() || !chat.ref_client_msg_id.is_empty() {
            if !chat.enc
                || chat.recipient_device_id.is_empty()
                || chat.key_id != 0
                || chat.dm_action.is_empty()
                || !valid_dm_action(&chat.dm_action, &chat.ref_client_msg_id)
            {
                return None;
            }
            chat.direct = true;
            let payload_owned = payload.to_owned();
            let chat_fallback = chat.clone();
            let payload_fallback = payload_owned.clone();
            if !self.start_decrypt("decryptDM", move |ctrl| {
                ctrl.decrypt_dm_sync(chat, &payload_owned);
            }) {
                // Worker pool is saturated: buffer in a bounded queue drained
                // by finishing workers so DM edits/deletes are never silently
                // dropped, and kick a drain worker in case a slot just opened.
                let epoch = self.state().conn_epoch;
                let dropped = {
                    let mut q = self
                        .pending_dm_changes
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if q.len() < MAX_PENDING_DM_CHANGE_DECRYPTS {
                        q.push_back((epoch, chat_fallback, payload_fallback));
                        None
                    } else {
                        Some(chat_fallback)
                    }
                };
                if let Some(dropped_chat) = dropped {
                    warn!(
                        action = %dropped_chat.dm_action,
                        reference = %dropped_chat.ref_client_msg_id,
                        "dm change: decrypt worker pool and pending queue saturated; dropping change"
                    );
                } else {
                    let _ = self.start_decrypt("decryptDM", |_ctrl| {
                        // `start_decrypt` automatically drains `pending_dm_changes`.
                    });
                }
            }
            return None;
        }

        if !chat.enc {
            chat.direct = chat.direct || chat.e2e;
            chat.text = REFUSED_PLAIN_TEXT.to_owned();
            present_chat(&mut chat);
            return Some(rewrap_chat("chat", &chat, payload));
        }

        if chat.direct && !chat.e2e && chat.key_id != 0 {
            return None;
        }

        if chat.direct || chat.e2e || chat.key_id == 0 {
            chat.direct = true;
            let payload_owned = payload.to_owned();
            let chat_clone = chat.clone();
            if !self.start_decrypt("decryptDM", move |ctrl| {
                ctrl.decrypt_dm_sync(chat_clone, &payload_owned);
            }) {
                chat.text = MISSING_KEY_TEXT.to_owned();
                present_chat(&mut chat);
                return Some(rewrap_chat("chat", &chat, payload));
            }
            return None;
        }

        let scope = scope_of(&chat);
        let blob = chat.text.clone();
        if let Some(text) = self.resolve_scope_text(scope, chat.key_id, &blob) {
            chat.enc_verified = opened_chat_text(&text);
            chat.enc_mode = verified_mode(chat.enc_verified, "server");
            chat.text = text;
            present_chat(&mut chat);
            return Some(rewrap_chat("chat", &chat, payload));
        }

        let key_id = chat.key_id;
        let payload_owned = payload.to_owned();
        let ctrl_resolve = Arc::clone(self);
        let ctrl_emit = Arc::clone(self);
        let mut chat_emit = chat.clone();
        let work = ScopeDecryptWork {
            resolve: Box::new(move || ctrl_resolve.scope_text_after_fetch(scope, key_id, &blob)),
            emit: Box::new(move |text| {
                chat_emit.enc_verified = opened_chat_text(&text);
                chat_emit.enc_mode = verified_mode(chat_emit.enc_verified, "server");
                chat_emit.text = text;
                present_chat(&mut chat_emit);
                ctrl_emit
                    .transport
                    .emit_event("event", &rewrap_chat("chat", &chat_emit, &payload_owned));
            }),
        };
        if !self.start_scope_decrypt(scope, key_id, work) {
            chat.text = MISSING_KEY_TEXT.to_owned();
            present_chat(&mut chat);
            return Some(rewrap_chat("chat", &chat, payload));
        }
        None
    }

    fn decrypt_event_field(
        self: &Arc<Self>,
        env_type: &str,
        field: &str,
        data: &serde_json::Value,
        payload: &str,
    ) -> Option<String> {
        let Some(mut obj) = data.as_object().cloned() else {
            return Some(payload.to_owned());
        };
        obj.remove("enc_verified");
        let enc = obj.get("enc").and_then(|v| v.as_bool()).unwrap_or(false);
        if !enc {
            return Some(finish_event_field(
                env_type,
                field,
                obj,
                REFUSED_PLAIN_TEXT,
                payload,
            ));
        }
        let blob = obj
            .get(field)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let scope = json_int64(obj.get("channel_id"));
        let Some(key_id) = json_uint32(obj.get("key_id")) else {
            return Some(finish_event_field(
                env_type,
                field,
                obj,
                DECRYPT_FAILED_TEXT,
                payload,
            ));
        };
        if let Some(text) = self.resolve_scope_text(scope, key_id, &blob) {
            return Some(finish_event_field(env_type, field, obj, &text, payload));
        }

        let env_owned = env_type.to_owned();
        let field_owned = field.to_owned();
        let payload_owned = payload.to_owned();
        let obj_emit = obj.clone();
        let ctrl_resolve = Arc::clone(self);
        let ctrl_emit = Arc::clone(self);
        let work = ScopeDecryptWork {
            resolve: Box::new(move || ctrl_resolve.scope_text_after_fetch(scope, key_id, &blob)),
            emit: Box::new(move |text| {
                let out =
                    finish_event_field(&env_owned, &field_owned, obj_emit, &text, &payload_owned);
                ctrl_emit.transport.emit_event("event", &out);
            }),
        };
        if !self.start_scope_decrypt(scope, key_id, work) {
            return Some(finish_event_field(
                env_type,
                field,
                obj,
                MISSING_KEY_TEXT,
                payload,
            ));
        }
        None
    }

    /// Resolves `blob` against already-known or refused scope keys (`resolveScopeText`).
    #[must_use]
    pub fn resolve_scope_text(&self, scope: i64, key_id: u32, blob: &str) -> Option<String> {
        if self.scope_keys.is_refused(scope, key_id) {
            return Some(REFUSED_KEY_TEXT.to_owned());
        }
        let key = self.scope_keys.get(scope, key_id)?;
        match open_scope(blob, &key) {
            Ok(plain) => Some(plain),
            Err(_) => Some(DECRYPT_FAILED_TEXT.to_owned()),
        }
    }

    #[must_use]
    pub fn scope_text_after_fetch(&self, scope: i64, key_id: u32, blob: &str) -> String {
        self.resolve_scope_text(scope, key_id, blob)
            .unwrap_or_else(|| MISSING_KEY_TEXT.to_owned())
    }

    fn start_scope_decrypt(
        self: &Arc<Self>,
        scope: i64,
        key_id: u32,
        work: ScopeDecryptWork,
    ) -> bool {
        let (leader, queued, epoch, leader_work) = self.scope_keys.queue_pull(scope, key_id, work);
        if !queued {
            return false;
        }
        if !leader {
            return true;
        }
        let leader_work = leader_work.expect("leader returned work");
        if !self.start_decrypt("chatKeyFetch", move |ctrl| {
            struct ScopePullGuard {
                ctrl: Arc<E2eeController>,
                scope: i64,
                key_id: u32,
                epoch: u64,
                finished: bool,
            }
            impl Drop for ScopePullGuard {
                fn drop(&mut self) {
                    if !self.finished {
                        // Release `in_flight` and drop any queued follower
                        // closures so a panic never leaks `in_flight` or forms
                        // an `Arc<E2eeController>` cycle.
                        let _ = self.ctrl.scope_keys.finish_queued_pull(
                            self.scope,
                            self.key_id,
                            self.epoch,
                        );
                    }
                }
            }
            let mut guard = ScopePullGuard {
                ctrl: Arc::clone(&ctrl),
                scope,
                key_id,
                epoch,
                finished: false,
            };
            ctrl.await_scope_key(scope, key_id, epoch);
            let text = (leader_work.resolve)();
            let (followers, still_current) =
                ctrl.scope_keys.finish_queued_pull(scope, key_id, epoch);
            guard.finished = true;
            if !still_current {
                return;
            }
            (leader_work.emit)(text);
            for cb in followers {
                let t = (cb.resolve)();
                (cb.emit)(t);
            }
        }) {
            let (followers, _) = self.scope_keys.finish_queued_pull(scope, key_id, epoch);
            for cb in followers {
                (cb.emit)(MISSING_KEY_TEXT.to_owned());
            }
            return false;
        }
        true
    }

    fn await_scope_key(&self, scope: i64, key_id: u32, epoch: u64) {
        let deadline = Instant::now() + SCOPE_KEY_WAIT;
        loop {
            if self.scope_keys.epoch() != epoch
                || self.scope_keys.has(scope, key_id)
                || self.scope_keys.is_refused(scope, key_id)
            {
                return;
            }
            if Instant::now() >= deadline {
                return;
            }
            let generation = self.scope_keys.update_generation();
            if self.request_keys(scope, &[key_id]).is_err() {
                return;
            }
            let wait = SCOPE_KEY_RETRY.min(deadline.saturating_duration_since(Instant::now()));
            self.scope_keys.wait_for_update(generation, wait);
        }
    }

    /// Verifies whether `(uid, device_id, key)` is a trusted device of `uid`
    /// (`trustedSenderDevice`).
    #[must_use]
    pub fn trusted_sender_device(
        &self,
        uid: &str,
        device_id: &str,
        key: [u8; 32],
        own_pub: [u8; 32],
    ) -> bool {
        let st = self.state();
        if uid == st.unique_id && device_id == st.device_id && !st.device_id.is_empty() {
            return key == own_pub;
        }
        for force in [false, true] {
            let Ok(devices) = self.dm_device_list(uid, force) else {
                return false;
            };
            if let Some(d) = devices.iter().find(|d| d.device_id == device_id) {
                return d.x25519 == key;
            }
        }
        false
    }

    /// Synchronously decrypts a DM broadcast (used by the bounded `"decryptDM"`
    /// background worker and directly testable) (`decryptDMAsync`).
    pub fn decrypt_dm_sync(&self, mut chat: ChatBroadcast, payload: &str) {
        let Ok(id) = self.require_identity() else {
            return;
        };
        let Ok((pub_key, priv_raw)) = id.x25519() else {
            return;
        };
        let priv_key = Zeroizing::new(priv_raw);
        let st = self.state();

        if !chat.recipient_device_id.is_empty() && !chat.dm_action.is_empty() {
            if let Some(plain) =
                open_device_copy_with(&chat, &st.device_id, &priv_key, |u, d, k| {
                    self.trusted_sender_device(u, d, k, pub_key)
                })
            {
                let recorder = self
                    .dm_change_recorder
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                let now_unix = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                if let Some((_ev, env_json)) =
                    process_received_dm_change(&st.unique_id, &chat, &plain, now_unix, |p, c| {
                        match &recorder {
                            Some(rec) => rec(p, c),
                            None => p.to_owned(),
                        }
                    })
                {
                    self.transport.emit_event("event", &env_json);
                }
            }
            return;
        }

        if !chat.recipient_device_id.is_empty() {
            chat.text = decrypt_device_copy_with(&chat, &st.device_id, &priv_key, |u, d, k| {
                self.trusted_sender_device(u, d, k, pub_key)
            });
            if opened_chat_text(&chat.text) {
                chat.enc_verified = true;
                chat.enc_mode = "e2e".to_owned();
            }
            present_chat(&mut chat);
            self.transport
                .emit_event("event", &rewrap_chat("chat", &chat, payload));
            return;
        }

        let own_uid = st.unique_id.as_str();
        let peer_uid = if chat.from_unique_id == own_uid {
            chat.to_unique_id.as_str()
        } else {
            chat.from_unique_id.as_str()
        };
        let peer: Option<[u8; 32]> =
            if !chat.sender_public_key.is_empty() || !chat.recipient_public_key.is_empty() {
                let sender = self.trust.verify_message_key(
                    &id,
                    &st.addr,
                    &chat.from_unique_id,
                    &chat.sender_public_key,
                    own_uid,
                    pub_key,
                );
                let recipient = self.trust.verify_message_key(
                    &id,
                    &st.addr,
                    &chat.to_unique_id,
                    &chat.recipient_public_key,
                    own_uid,
                    pub_key,
                );
                match (sender, recipient) {
                    (Ok(s), Ok(r)) if chat.from_unique_id == own_uid && s == pub_key => {
                        (!chat.to_unique_id.is_empty()).then_some(r)
                    }
                    (Ok(s), Ok(r)) if chat.to_unique_id == own_uid && r == pub_key => {
                        (!chat.from_unique_id.is_empty()).then_some(s)
                    }
                    _ => None,
                }
            } else if !peer_uid.is_empty() {
                self.peer_pub_key(peer_uid)
            } else {
                None
            };

        match peer {
            None => chat.text = MISSING_KEY_TEXT.to_owned(),
            Some(peer_key) => match open_dm(&chat.text, &peer_key, &priv_key) {
                Err(_) => chat.text = MISSING_KEY_TEXT.to_owned(),
                Ok(plain) => {
                    if !self.legacy_dms.first(&chat.text) {
                        return;
                    }
                    chat.text = plain;
                    chat.enc_verified = true;
                    chat.enc_mode = "e2e".to_owned();
                }
            },
        }
        present_chat(&mut chat);
        self.transport
            .emit_event("event", &rewrap_chat("chat", &chat, payload));
    }

    // --- devices.go operations -----------------------------------------------

    /// Executes a `MsgDeviceRequest` / `MsgDeviceResult` round-trip
    /// (`deviceRequest`).
    pub fn device_request(&self, req: &DeviceRequest) -> Result<DeviceResult, String> {
        if !self.state().supports_devices {
            return Err(ERR_DEVICES_UNSUPPORTED.to_owned());
        }
        if !req.valid() {
            return Err("invalid device request".to_owned());
        }
        let res: DeviceResult = self
            .request_wire(
                None,
                MSG_DEVICE_REQUEST,
                MSG_DEVICE_RESULT,
                req,
                Duration::from_secs(10),
            )
            .map_err(|e| e.to_string())?;
        if res.action != req.action {
            return Err("invalid device response".to_owned());
        }
        Ok(res)
    }

    /// Processes an incoming `MsgDeviceEvent` frame (`handleDeviceEvent`).
    pub fn handle_device_event(&self, frame: &Frame) -> Option<ProcessedDeviceEvent> {
        let mut event = DeviceEvent::default();
        if event.wire_decode(&frame.payload).is_err() {
            return None;
        }
        let processed = process_device_event(event, &self.device_links)?;
        if processed.forget_own_devices {
            let own = self.state().unique_id;
            self.forget_dm_devices(&[own.as_str()]);
        }
        Some(processed)
    }

    /// Records the current device ID from a device listing (`rememberCurrentDevice`).
    pub fn remember_current_device(&self, conn_id: Option<u64>, devices: &[DeviceInfo]) {
        self.update_state(|st| {
            if !st.device_id.is_empty() || (conn_id.is_some() && st.conn_id != conn_id) {
                return;
            }
            for d in devices {
                if d.current {
                    st.device_id = d.device_id.clone();
                }
            }
        });
    }

    /// Registers this desktop by listing devices once after connecting
    /// (`ensureDeviceRegistered`).
    pub fn ensure_device_registered(&self, conn_id: u64) {
        let due = {
            let st = self.state();
            st.supports_devices
                && !st.keyless
                && st.device_id.is_empty()
                && st.conn_id == Some(conn_id)
        };
        if !due {
            return;
        }
        match self.device_request(&build_list_devices_request()) {
            Ok(res) => self.remember_current_device(Some(conn_id), &res.devices),
            Err(err) => warn!(error = %err, "device registration failed"),
        }
    }

    /// Lists devices and marks unconfirmed ones (`DevicesForTab`).
    pub fn list_devices(&self) -> Result<Vec<DeviceView>, String> {
        let result = self.device_request(&build_list_devices_request())?;
        self.remember_current_device(None, &result.devices);
        let mut views: Vec<DeviceView> = result
            .devices
            .into_iter()
            .map(|info| DeviceView {
                info,
                ..Default::default()
            })
            .collect();
        if self.dm_devices_active() {
            let st = self.state();
            if let Ok(trusted) = self.dm_device_list(&st.unique_id, true) {
                mark_trusted_devices(&mut views, &trusted);
                mark_unconfirmed_devices(&mut views, &st.device_id, &trusted);
            }
        }
        Ok(views)
    }

    /// Confirms/endorses an unconfirmed device of this account (`ConfirmDeviceForTab`).
    pub fn confirm_device(
        &self,
        device_id: &str,
        ed25519_public: &str,
        x25519_public: &str,
    ) -> Result<DeviceInfo, String> {
        let st = self.state();
        let identity = self.require_identity()?;
        let fresh = self.device_request(&build_list_devices_request())?;
        let req = build_confirm_device_request(
            &st.unique_id,
            &st.device_id,
            device_id,
            ed25519_public,
            x25519_public,
            &fresh.devices,
            &identity,
        )?;
        let endorsed = self.device_request(&req);
        self.forget_dm_devices(&[st.unique_id.as_str()]);
        let endorsed = endorsed?;
        endorsed
            .device
            .ok_or_else(|| "invalid device response".to_owned())
    }

    /// Renames one of the account's devices (`RenameDeviceForTab`).
    pub fn rename_device(&self, device_id: &str, name: &str) -> Result<DeviceInfo, String> {
        let req = build_rename_device_request(device_id, name)?;
        let res = self.device_request(&req)?;
        res.device
            .ok_or_else(|| "invalid device response".to_owned())
    }

    /// Returns the verified 32-byte signing key of `device_id` (excluding the
    /// account identity root key) (`verifiedOwnDeviceKey`).
    #[must_use]
    pub fn verified_own_device_key(&self, device_id: &str) -> Option<[u8; 32]> {
        let st = self.state();
        let identity = st.identity?;
        let root = load_public_key(&identity.public_key).ok()?;
        let devices = self.dm_device_list(&st.unique_id, false).ok()?;
        devices
            .into_iter()
            .find(|d| d.device_id == device_id && !d.first && d.signing != root)
            .map(|d| d.signing)
    }

    /// Revokes one of this account's devices with a signed revocation when
    /// possible and records it locally (`revokeOwnDevice`).
    pub fn revoke_own_device(&self, device_id: &str) -> Result<(), String> {
        let signing = self.verified_own_device_key(device_id);
        let st = self.state();
        let identity = self.require_identity()?;
        let fresh_list = if !st.unique_id.is_empty() && !st.device_id.is_empty() {
            Some(self.device_request(&build_list_devices_request())?.devices)
        } else {
            None
        };
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let (req, listed) = build_signed_revoke_request(
            &st.unique_id,
            &st.device_id,
            device_id,
            fresh_list.as_deref(),
            &identity,
            now_unix,
        )?;
        let resolved_signing = resolve_revoke_signing_key(signing, &listed)?;
        let _ = self.device_request(&req)?;
        self.persist_own_device_revocation(device_id, resolved_signing.as_ref())
    }

    /// Durably records a locally initiated own-device revocation and forwards
    /// it to the active ratchet consumer (`persistOwnDeviceRevocation`).
    pub fn persist_own_device_revocation(
        &self,
        device_id: &str,
        signing: Option<&[u8; 32]>,
    ) -> Result<(), String> {
        let st = self.state();
        self.forget_dm_devices(&[st.unique_id.as_str()]);
        if device_id.is_empty() || device_id == st.device_id || st.unique_id.is_empty() {
            return Ok(());
        }
        let identity = self.require_identity()?;
        self.own_revocations
            .record(
                &self.trust,
                &identity,
                &st.addr,
                &st.unique_id,
                device_id,
                signing,
            )
            .map_err(|e| {
                format!(
                    "the server signed the device out, but this desktop could not record the revocation: {e}"
                )
            })?;
        if let Some(c) = self
            .ratchet_consumer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            && let Err(err) = c.revoke_device(&st.unique_id, device_id)
        {
            warn!(device_id = %device_id, error = %err, "devices: recording revocation in secure messaging failed");
        }
        Ok(())
    }

    /// Creates a new device link QR/code view (`CreateDeviceLinkForTab`).
    pub fn create_device_link(&self) -> Result<DeviceLinkView, String> {
        let result = self.device_request(&build_create_link_request())?;
        let identity = self.require_identity()?;
        let addr = self.state().addr;
        build_device_link_view(&result, &identity, &addr, &self.device_links)
    }

    /// Withdraws a pending device link (`CancelDeviceLinkForTab`).
    pub fn cancel_device_link(&self, link_id: &str) -> Result<(), String> {
        self.device_links.remove(link_id);
        let _ = self.device_request(&build_cancel_device_link_request(link_id))?;
        Ok(())
    }

    /// Approves or denies a claimed device link (`DecideDeviceLinkForTab`).
    pub fn decide_device_link(
        &self,
        link_id: &str,
        approve: bool,
        ed25519_public: &str,
        x25519_public: &str,
        server_binding: Option<&str>,
    ) -> Result<DeviceResult, String> {
        let st = self.state();
        let identity = self.require_identity()?;
        let req = build_decide_device_link_request(
            &self.device_links,
            &st.unique_id,
            &st.device_id,
            link_id,
            approve,
            ed25519_public,
            x25519_public,
            &identity,
            server_binding,
        )?;
        let res = self.device_request(&req);
        self.device_links.remove(link_id);
        if approve {
            self.forget_dm_devices(&[st.unique_id.as_str()]);
        }
        res
    }

    /// Reports desktop input activity if due (`reportActivity`).
    pub fn report_activity(&self, now: Instant) {
        let st = self.state();
        if self
            .device_links
            .claim_activity_report(st.supports_devices, st.conn_id.is_some(), now)
        {
            let _ = self.write_wire(None, MSG_DEVICE_REQUEST, &build_activity_request());
        }
    }

    /// Reports a read marker for `(scope, id, message_id)` (`ReportReadForTab`).
    pub fn report_read(&self, scope: &str, id: &str, message_id: &str) -> Result<(), String> {
        let req = build_report_read_request(scope, id, message_id)?;
        if !self.state().supports_devices {
            return Ok(());
        }
        self.write_wire(None, MSG_DEVICE_REQUEST, &req)
            .map_err(|e| e.to_string())
    }

    /// Publishes this device's key claim over its canonical Ed25519 + X25519
    /// keys (`publishKeyClaim`).
    pub fn publish_key_claim(&self, conn_id: u64) {
        let st = self.state();
        if st.conn_id != Some(conn_id)
            || !st.supports_devices
            || st.keyless
            || st.is_guest
            || st.device_id.is_empty()
        {
            return;
        }
        let Ok(identity) = self.require_identity() else {
            return;
        };
        let Ok(req) = build_publish_key_claim_request(&st.unique_id, &identity) else {
            return;
        };
        if let Err(err) = self.request_wire::<DeviceRequest, DeviceResult>(
            Some(conn_id),
            MSG_DEVICE_REQUEST,
            MSG_DEVICE_RESULT,
            &req,
            Duration::from_secs(10),
        ) {
            warn!(error = %err, "devices: publishing key claim failed");
        }
    }

    /// Auto-endorses newly linked `"web"` devices with valid key-bound passkey
    /// delegation proofs (`approvePasskeyDevices`).
    pub fn approve_passkey_devices(&self, conn_id: u64) {
        let st = self.state();
        if st.conn_id != Some(conn_id) || !st.supports_dm_devices || st.is_guest {
            return;
        }
        let Some(identity) = st.identity.clone() else {
            return;
        };
        let Ok(pins) =
            self.signed_revocations
                .load_pins(&self.trust, &identity, &st.addr, &st.unique_id)
        else {
            return;
        };
        let Ok(own_revoked) =
            self.own_revocations
                .load(&self.trust, &identity, &st.addr, &st.unique_id)
        else {
            return;
        };
        let Ok(directory) = self.request_device_directory(Some(conn_id), &st.unique_id) else {
            return;
        };
        let Ok(list_res) = self.request_wire::<DeviceRequest, DeviceResult>(
            Some(conn_id),
            MSG_DEVICE_REQUEST,
            MSG_DEVICE_RESULT,
            &build_list_devices_request(),
            Duration::from_secs(10),
        ) else {
            return;
        };
        if list_res.action != DEVICE_ACTION_LIST {
            return;
        }
        let consumer = self
            .ratchet_consumer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Ok(endorsements) = compute_passkey_endorsements(
            &st.unique_id,
            &st.device_id,
            &st.addr,
            &identity,
            &directory,
            &list_res.devices,
            pins,
            &own_revoked,
            |trusted| {
                let (_, applied_pins, events) = apply_device_revocations(
                    &self.signed_revocations,
                    &self.revocation_notices,
                    &self.trust,
                    Some(&identity),
                    &st.addr,
                    &st.tab_id,
                    &st.unique_id,
                    trusted,
                    &directory.revocations,
                    consumer.as_deref(),
                )?;
                for ev in events {
                    if let Ok(json) = serde_json::to_string(&ev) {
                        self.transport.emit_event("device_revoked", &json);
                    }
                }
                Ok(applied_pins)
            },
        ) else {
            return;
        };
        for req in endorsements {
            if self
                .request_wire::<DeviceRequest, DeviceResult>(
                    Some(conn_id),
                    MSG_DEVICE_REQUEST,
                    MSG_DEVICE_RESULT,
                    &req,
                    Duration::from_secs(10),
                )
                .is_err()
            {
                return;
            }
            self.forget_dm_devices(&[st.unique_id.as_str()]);
        }
    }

    /// Sends a private call request (`privateCallRequest`) for `call_media_e2ee`.
    pub fn private_call_request(&self, req: &CallRequest) -> Result<CallResult, String> {
        self.request_wire(
            None,
            MSG_CALL_REQUEST,
            MSG_CALL_RESULT,
            req,
            Duration::from_secs(10),
        )
        .map_err(|e| e.to_string())
    }

    /// Copies local DM history to a verified device of this account, emitting
    /// `"device_history"` progress events (`CopyHistoryToDeviceForTab`).
    pub fn copy_history_to_device(
        &self,
        store: &DmHistoryStore,
        device_id: &str,
        days: i64,
        now_unix: i64,
    ) -> Result<HistoryCopyProgress, String> {
        if days < -1 {
            return Err("invalid history range".to_owned());
        }
        if days == 0 {
            return Ok(HistoryCopyProgress {
                device_id: device_id.to_owned(),
                state: "done".to_owned(),
                ..Default::default()
            });
        }
        if !self.dm_devices_active() {
            return Err("this server cannot copy history to other devices yet".to_owned());
        }
        let st = self.state();
        if device_id.is_empty() || device_id == st.device_id {
            return Err("choose another device".to_owned());
        }
        let identity = self.require_identity()?;
        let (_, priv_raw) = identity.x25519()?;
        let priv_key = Zeroizing::new(priv_raw);

        let devices = self.dm_device_list(&st.unique_id, true)?;
        let target = devices
            .iter()
            .find(|d| d.device_id == device_id)
            .ok_or_else(|| "this device is not confirmed for direct messages".to_owned())?;
        let since = if days > 0 {
            now_unix.saturating_sub(days.saturating_mul(24 * 3600))
        } else {
            0
        };
        let messages = history_messages_since(store, since, &st.unique_id);
        let env = HistoryChunkEnv {
            source: st.device_id.clone(),
            target: device_id.to_owned(),
            transfer: new_client_msg_id(),
            sign: |t: &[u8]| {
                noxa_auth::sign_challenge(&identity.private_key, t)
                    .map(|s| s.to_vec())
                    .map_err(|e| e.to_string())
            },
        };
        let mut progress = HistoryCopyProgress {
            device_id: device_id.to_owned(),
            ..Default::default()
        };
        let (chunks, kept) = match build_history_chunks(&messages, &target.x25519, &priv_key, env) {
            Ok(v) => v,
            Err(err) => {
                progress.state = "failed".to_owned();
                progress.error = err.clone();
                if let Ok(json) = serde_json::to_string(&progress) {
                    self.transport.emit_event("device_history", &json);
                }
                return Err(err);
            }
        };
        progress.total = chunks.len();
        progress.messages = kept;
        let total_i64 = i64::try_from(chunks.len()).unwrap_or(0);
        for (seq, data) in chunks.into_iter().enumerate() {
            let req = DeviceRequest {
                action: DEVICE_ACTION_HISTORY_PUT.to_owned(),
                device_id: device_id.to_owned(),
                history: Some(HistoryChunk {
                    seq: i64::try_from(seq).unwrap_or(0),
                    total: total_i64,
                    from_device_id: String::new(),
                    data,
                }),
                ..Default::default()
            };
            if let Err(err) = self.device_request(&req) {
                let msg = format!("chunk {} of {}: {err}", seq + 1, progress.total);
                progress.state = "failed".to_owned();
                progress.error = msg.clone();
                if let Ok(json) = serde_json::to_string(&progress) {
                    self.transport.emit_event("device_history", &json);
                }
                return Err(msg);
            }
            progress.sent = seq + 1;
            progress.state = "progress".to_owned();
            if let Ok(json) = serde_json::to_string(&progress) {
                self.transport.emit_event("device_history", &json);
            }
        }
        progress.state = "done".to_owned();
        if let Ok(json) = serde_json::to_string(&progress) {
            self.transport.emit_event("device_history", &json);
        }
        Ok(progress)
    }

    /// Test helper: exposes current active async decrypt count.
    #[doc(hidden)]
    #[must_use]
    pub fn active_decrypt_count(&self) -> usize {
        self.active_decrypts.load(Ordering::Acquire)
    }

    /// Unused helper anchor keeping `DmChangedEvent` and `DEVICE_ACTION_REVOKE`
    /// linked cleanly.
    #[allow(dead_code)]
    fn _type_anchors(_ev: Option<DmChangedEvent>) -> &'static str {
        DEVICE_ACTION_REVOKE
    }
}
