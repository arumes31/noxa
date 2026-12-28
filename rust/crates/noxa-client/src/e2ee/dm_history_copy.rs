//! Encrypted direct-message history copy to a newly approved device
//! (port of `client/dm_history_copy.go`).

use noxa_netproto::{
    HISTORY_ENVELOPE_RESERVE, HISTORY_PROVENANCE_AUTHENTICATED, HistoryHeader, HistoryMessage,
    MAX_HISTORY_BYTES, MAX_HISTORY_CHUNK, MAX_HISTORY_CHUNKS, MAX_HISTORY_MESSAGES,
    WireEncode as _, encode_history_chunk,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::ratchet::RATCHET_PROTOCOL;

use super::chat_e2ee::{DM_MODE_DOWNGRADED, opened_chat_text};
use super::dm_context::{DmEntry, DmHistoryStore, dm_enc_state};
use super::nacl::{NACL_NONCE_LEN, SECRETBOX_OVERHEAD, box_open, box_seal, random_bytes};

/// Nonce + box authenticator overhead added to each sealed history chunk
/// (`historySealOverhead`).
pub const HISTORY_SEAL_OVERHEAD: usize = NACL_NONCE_LEN + SECRETBOX_OVERHEAD;

/// Payload of the `"device_history"` progress event (`historyCopyProgress`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryCopyProgress {
    pub device_id: String,
    /// `"progress"`, `"done"`, or `"failed"`.
    pub state: String,
    pub sent: usize,
    pub total: usize,
    pub messages: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// Transfer metadata and signer binding each history chunk (`historyChunkEnv`).
pub struct HistoryChunkEnv<F> {
    pub source: String,
    pub target: String,
    pub transfer: String,
    pub sign: F,
}

/// Seals one history chunk plaintext as raw `nonce[24] || box.Seal(...)`
/// (`sealHistoryChunk`).
pub fn seal_history_chunk(
    plain: &[u8],
    recipient_pub: &[u8; 32],
    sender_priv: &[u8; 32],
) -> Result<Vec<u8>, String> {
    let nonce = random_bytes::<NACL_NONCE_LEN>()?;
    let sealed = box_seal(plain, &nonce, recipient_pub, sender_priv)?;
    let mut out = Vec::with_capacity(NACL_NONCE_LEN + sealed.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Opens a sealed history chunk produced by [`seal_history_chunk`].
pub fn open_history_chunk(
    blob: &[u8],
    sender_pub: &[u8; 32],
    recipient_priv: &[u8; 32],
) -> Result<Zeroizing<Vec<u8>>, String> {
    if blob.len() < HISTORY_SEAL_OVERHEAD {
        return Err("invalid history chunk ciphertext".to_owned());
    }
    let nonce: [u8; NACL_NONCE_LEN] = blob[..NACL_NONCE_LEN]
        .try_into()
        .map_err(|_| "invalid history chunk nonce".to_owned())?;
    box_open(&blob[NACL_NONCE_LEN..], &nonce, sender_pub, recipient_priv)
        .ok_or_else(|| "history chunk decryption failed".to_owned())
}

/// Reports whether a legacy DM entry may be transferred to a linked device
/// (`transferableLegacyEntry`). Downgraded or unverified peer entries never
/// travel.
#[must_use]
pub fn transferable_legacy_entry(e: &DmEntry) -> bool {
    let (verified, mode) = dm_enc_state(e);
    if mode == DM_MODE_DOWNGRADED {
        return false;
    }
    verified || e.is_self
}

/// Reports whether a `noxa-olm-v1` archive entry may be transferred to a
/// linked device (`transferableRatchetEntry`).
#[must_use]
pub fn transferable_ratchet_entry(e: &DmEntry) -> bool {
    if e.protocol != RATCHET_PROTOCOL
        || e.deleted
        || !e.enc_verified
        || e.client_msg_id.is_empty()
        || e.from_unique_id.is_empty()
        || e.body.trim().is_empty()
    {
        return false;
    }
    match e.status.as_str() {
        "received" | "accepted" => true,
        "" => e.is_self,
        _ => false,
    }
}

/// Collects transferable stored DM entries sent at or after `since` (0 = all),
/// newest first, capped at [`MAX_HISTORY_MESSAGES`] (`historyMessagesSince`).
#[must_use]
pub fn history_messages_since(
    store: &DmHistoryStore,
    since: i64,
    own_uid: &str,
) -> Vec<HistoryMessage> {
    let mut out = Vec::new();
    for peer in store.peers() {
        let Ok(entries) = store.messages(&peer.unique_id) else {
            continue;
        };
        for e in entries {
            if e.sent_at < since
                || e.deleted
                || e.body.trim().is_empty()
                || !opened_chat_text(&e.body)
            {
                continue;
            }
            if e.ttl > 0 || e.expires_at > 0 || e.expired {
                continue;
            }
            if e.protocol.is_empty() && !transferable_legacy_entry(&e) {
                continue;
            }
            let mut msg = HistoryMessage {
                peer: peer.unique_id.clone(),
                peer_nickname: peer.nickname.clone(),
                from: e.from_unique_id.clone(),
                from_nickname: e.from_nickname.clone(),
                body: e.body.clone(),
                sent_at: e.sent_at,
                is_self: e.is_self,
                client_msg_id: e.client_msg_id.clone(),
                protocol: String::new(),
                provenance: String::new(),
            };
            if msg.from.is_empty() && e.protocol.is_empty() {
                msg.from = if e.is_self {
                    own_uid.to_owned()
                } else {
                    peer.unique_id.clone()
                };
            }
            if !e.protocol.is_empty() {
                if !transferable_ratchet_entry(&e) {
                    continue;
                }
                msg.protocol = e.protocol.clone();
                msg.provenance = HISTORY_PROVENANCE_AUTHENTICATED.to_owned();
            }
            out.push(msg);
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.sent_at));
    if out.len() > MAX_HISTORY_MESSAGES {
        out.truncate(MAX_HISTORY_MESSAGES);
    }
    out
}

/// Packs newest-first `messages` into signed, sealed chunks (oldest chunk
/// first, oldest message first inside each chunk) respecting chunk, count, and
/// byte caps (`buildHistoryChunks`). Returns `(chunks, kept_message_count)`.
pub fn build_history_chunks<F>(
    messages: &[HistoryMessage],
    recipient_pub: &[u8; 32],
    sender_priv: &[u8; 32],
    mut env: HistoryChunkEnv<F>,
) -> Result<(Vec<Vec<u8>>, usize), String>
where
    F: FnMut(&[u8]) -> Result<Vec<u8>, String>,
{
    const CHUNK_OVERHEAD: usize = HISTORY_SEAL_OVERHEAD + HISTORY_ENVELOPE_RESERVE;
    let max_plain = MAX_HISTORY_CHUNK - CHUNK_OVERHEAD;
    let max_chunks = usize::try_from(MAX_HISTORY_CHUNKS).unwrap_or(256);

    let mut groups: Vec<Vec<Zeroizing<Vec<u8>>>> = Vec::new();
    let mut current: Vec<Zeroizing<Vec<u8>>> = Vec::new();
    let mut size: usize = 2; // "[]"
    let mut total: usize = 0;
    let mut kept: usize = 0;

    let flush = |groups: &mut Vec<Vec<Zeroizing<Vec<u8>>>>,
                 current: &mut Vec<Zeroizing<Vec<u8>>>,
                 size: &mut usize,
                 total: &mut usize| {
        if !current.is_empty() {
            groups.push(std::mem::take(current));
            *total = total.saturating_add(*size + CHUNK_OVERHEAD);
        }
        *size = 2;
    };

    for msg in messages {
        let mut raw = Zeroizing::new(Vec::new());
        msg.wire_encode(&mut raw).map_err(|e| e.to_string())?;
        if raw.len().saturating_add(2) > max_plain {
            continue;
        }
        let mut add = raw.len();
        if !current.is_empty() {
            add = add.saturating_add(1); // comma
        }
        if size.saturating_add(add) > max_plain {
            flush(&mut groups, &mut current, &mut size, &mut total);
            add = raw.len();
        }
        if current.is_empty() && groups.len() >= max_chunks {
            break;
        }
        if total
            .saturating_add(size)
            .saturating_add(add)
            .saturating_add(CHUNK_OVERHEAD)
            > MAX_HISTORY_BYTES
        {
            break;
        }
        current.push(raw);
        size = size.saturating_add(add);
        kept += 1;
    }
    flush(&mut groups, &mut current, &mut size, &mut total);

    let total_chunks = groups.len();
    let mut chunks = Vec::with_capacity(total_chunks);
    for (seq, group) in groups.into_iter().rev().enumerate() {
        let mut records = Zeroizing::new(Vec::new());
        records.push(b'[');
        for (idx, raw) in group.into_iter().rev().enumerate() {
            if idx > 0 {
                records.push(b',');
            }
            records.extend_from_slice(&raw);
        }
        records.push(b']');

        let header = HistoryHeader {
            source: env.source.clone(),
            target: env.target.clone(),
            transfer: env.transfer.clone(),
            seq: i64::try_from(seq).map_err(|_| "chunk sequence overflow".to_owned())?,
            total: i64::try_from(total_chunks).map_err(|_| "chunk total overflow".to_owned())?,
            ..Default::default()
        };
        let plain = Zeroizing::new(
            encode_history_chunk(header, &records, |t| (env.sign)(t)).map_err(|e| e.to_string())?,
        );
        let sealed = seal_history_chunk(&plain, recipient_pub, sender_priv)?;
        chunks.push(sealed);
    }

    Ok((chunks, kept))
}
