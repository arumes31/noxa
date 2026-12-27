//! Attaches historical sender device approval chains to private conversation
//! history (port of `internal/store/conversation_history_devices.go`).

use std::collections::{HashMap, HashSet};

use noxa_netproto::{DmDevice, MAX_CONVERSATION_SENDER_CHAIN, device_envelope_key};
use tokio_postgres::Transaction;

use crate::conversation::ConversationResult;
use crate::devices::{DEVICE_COLUMNS, scan_device};
use crate::error::Error;

/// Preserves proof of who sent persisted group messages even after sign-out or
/// idle expiry revokes their device.
pub(crate) async fn attach_conversation_sender_chains(
    tx: &Transaction<'_>,
    result: &mut ConversationResult,
) -> Result<(), Error> {
    let mut chains: HashMap<String, Vec<DmDevice>> = HashMap::new();
    let query = format!(
        "SELECT {DEVICE_COLUMNS} FROM user_devices WHERE principal = $1 AND device_id = $2"
    );

    for message in &mut result.messages {
        if message.body.is_empty() || message.sender_device_id.is_empty() {
            continue;
        }
        let cache_key = device_envelope_key(&message.from_unique_id, &message.sender_device_id);
        let chain = if let Some(cached) = chains.get(&cache_key) {
            cached.clone()
        } else {
            let mut chain = Vec::new();
            let mut seen = HashSet::new();
            let mut id = message.sender_device_id.clone();
            while !id.is_empty()
                && seen.insert(id.clone())
                && chain.len() < MAX_CONVERSATION_SENDER_CHAIN
            {
                let row = tx
                    .query_opt(&query, &[&message.from_unique_id, &id])
                    .await
                    .map_err(|e| Error::database("loading sender device chain", e))?;
                let Some(row) = row else {
                    break;
                };
                let d = scan_device(&row);
                let first = d.first_device;
                let approved_by = d.approved_by.clone();
                chain.push(DmDevice {
                    revoked_at: 0,
                    device_id: d.device_id,
                    kind: d.kind,
                    ed25519_public: d.ed25519_public,
                    x25519_public: d.x25519_public,
                    first_device: first,
                    approved_by: d.approved_by,
                    approval_signature: d.approval_signature,
                });
                if first {
                    break;
                }
                id = approved_by;
            }
            chains.insert(cache_key, chain.clone());
            chain
        };
        message.sender_device_chain = chain;
    }
    Ok(())
}
