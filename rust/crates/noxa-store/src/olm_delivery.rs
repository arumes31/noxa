//! Olm delivery paging, reception acknowledgement, and unused one-time key
//! closure (port of `internal/store/olm_delivery.go`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;

use noxa_admission::{Copy as AdmissionCopy, Error as AdmissionError, Manifest, digest};
use noxa_gocompat_json::{self as go_json, Decode as _};
use noxa_olmdir::Bundle;
use time::OffsetDateTime;
use tokio_postgres::Transaction;

use crate::conversation::lock_conversation;
use crate::error::Error;
use crate::olm_admission::{OlmSource, encode_copy, source_lock};
use crate::store::{Store, new_uuid_v4};

/// The place in the queue of a message that is being accepted. Pending
/// deliveries are handed out by ID, and a device can only open messages of one
/// sender that arrive nearly in order. The sender's device is locked until the
/// commit, so its next message sees this one and gets a higher place, also
/// after a restart or when the clock went back.
pub(crate) async fn next_delivery_place(tx: &Transaction<'_>) -> Result<u64, Error> {
    let newest: Option<String> = tx
        .query_one("SELECT max(id) FROM olm_deliveries", &[])
        .await
        .map_err(|e| Error::database("loading newest olm delivery", e))?
        .get(0);
    let now = OffsetDateTime::now_utc().unix_timestamp_nanos() / 1000;
    Ok(place_after(
        newest.as_deref(),
        u64::try_from(now).unwrap_or(0),
    ))
}

fn place_after(newest: Option<&str>, now: u64) -> u64 {
    let newest = newest
        .and_then(|id| id.strip_prefix('z')?.get(..16))
        .and_then(|place| u64::from_str_radix(place, 16).ok());
    newest.map_or(now, |place| now.max(place.saturating_add(1)))
}

/// Older deliveries have a random UUID as ID. The "z" sorts after all of them,
/// so what waited before an update comes first.
pub(crate) fn delivery_id(place: u64) -> Result<String, Error> {
    Ok(format!("z{place:016x}-{}", new_uuid_v4()?))
}

/// One pending Olm delivery handed to a recipient device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OlmDelivery {
    pub source_bundle: Bundle,
    pub target_bundle: Bundle,
    pub id: String,
    pub digest: String,
    pub manifest: Manifest,
    pub copy: AdmissionCopy,
}

/// One bounded page of pending Olm deliveries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OlmDeliveryPage {
    pub deliveries: Vec<OlmDelivery>,
    pub after: String,
    pub has_more: bool,
}

/// Signed-digest proof of an Olm one-time key's authoritative lifecycle state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OlmKeyLifecycle {
    pub server: String,
    pub device: String,
    pub account_epoch: i64,
    pub key_id: String,
    pub state: String,
    pub proof: String,
}

/// Encodes [`OlmKeyLifecycle`] identically to Go's `json.Marshal` (including
/// `"proof"` without `omitempty`) so [`olm_key_lifecycle_proof`] matches Go
/// byte-for-byte.
#[must_use]
pub fn encode_olm_key_lifecycle(record: &OlmKeyLifecycle) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(br#"{"server":"#);
    go_json::write_string(&mut out, &record.server);
    out.extend_from_slice(br#","device":"#);
    go_json::write_string(&mut out, &record.device);
    out.extend_from_slice(format!(r#","account_epoch":{}"#, record.account_epoch).as_bytes());
    out.extend_from_slice(br#","key_id":"#);
    go_json::write_string(&mut out, &record.key_id);
    out.extend_from_slice(br#","state":"#);
    go_json::write_string(&mut out, &record.state);
    out.extend_from_slice(br#","proof":"#);
    go_json::write_string(&mut out, &record.proof);
    out.push(b'}');
    out
}

/// Computes the exact SHA-256 hex proof Go computes for an [`OlmKeyLifecycle`]
/// record (with `proof == ""` before hashing).
#[must_use]
pub fn olm_key_lifecycle_proof(
    server: &str,
    device: &str,
    account_epoch: i64,
    key_id: &str,
    state: &str,
) -> String {
    let blank = OlmKeyLifecycle {
        server: server.to_owned(),
        device: device.to_owned(),
        account_epoch,
        key_id: key_id.to_owned(),
        state: state.to_owned(),
        proof: String::new(),
    };
    digest(&encode_olm_key_lifecycle(&blank))
}

fn encode_delivery_page(page: &OlmDeliveryPage) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(1024);
    out.extend_from_slice(br#"{"deliveries":["#);
    for (i, d) in page.deliveries.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        let sb_raw = serde_json::to_vec(&d.source_bundle)
            .map_err(|e| Error::message(format!("encoding source bundle: {e}")))?;
        let sb = go_json::compact(&sb_raw, 1, true)
            .map_err(|e| Error::message(format!("encoding source bundle: {e}")))?;
        let tb_raw = serde_json::to_vec(&d.target_bundle)
            .map_err(|e| Error::message(format!("encoding target bundle: {e}")))?;
        let tb = go_json::compact(&tb_raw, 1, true)
            .map_err(|e| Error::message(format!("encoding target bundle: {e}")))?;
        let mb = d
            .manifest
            .bytes()
            .map_err(|e| Error::message(format!("encoding delivery manifest: {e}")))?;
        let cb = encode_copy(&d.copy)?;

        out.extend_from_slice(br#"{"source_bundle":"#);
        out.extend_from_slice(&sb);
        out.extend_from_slice(br#","target_bundle":"#);
        out.extend_from_slice(&tb);
        out.extend_from_slice(br#","id":"#);
        go_json::write_string(&mut out, &d.id);
        out.extend_from_slice(br#","digest":"#);
        go_json::write_string(&mut out, &d.digest);
        out.extend_from_slice(br#","manifest":"#);
        out.extend_from_slice(&mb);
        out.extend_from_slice(br#","copy":"#);
        out.extend_from_slice(&cb);
        out.push(b'}');
    }
    out.extend_from_slice(br#"],"after":"#);
    go_json::write_string(&mut out, &page.after);
    out.extend_from_slice(br#","has_more":"#);
    out.extend_from_slice(if page.has_more { b"true" } else { b"false" });
    out.push(b'}');
    Ok(out)
}

impl Store {
    /// Loads one bounded page (up to 2 deliveries, <= 768 KiB encoded) under
    /// membership and device locks, commits that transaction, and only then
    /// invokes `deliver(page)`. Returning from `deliver` never acknowledges
    /// reception.
    pub async fn with_olm_deliveries<F, Fut>(
        &self,
        a: &OlmSource,
        after: &str,
        deliver: F,
    ) -> Result<(), Error>
    where
        F: FnOnce(OlmDeliveryPage) -> Fut,
        Fut: Future<Output = Result<(), Error>>,
    {
        let client = self.get_client("selecting pending olm deliveries").await?;
        let pre_rows = client
            .query(
                "SELECT d.id, m.manifest FROM olm_deliveries d JOIN olm_messages m ON m.id = d.message_id \
                 WHERE d.principal = $1 AND d.device_id = $2 AND d.account_epoch = $3 \
                   AND m.server = $4 AND d.state = 'pending' AND d.id > $5 \
                 ORDER BY d.id LIMIT 2",
                &[&a.principal, &a.device, &a.account_epoch, &a.server, &after],
            )
            .await
            .map_err(|e| Error::database("selecting pending olm deliveries", e))?;
        drop(client);

        let mut ids = Vec::with_capacity(pre_rows.len());
        let mut groups = BTreeSet::new();
        for row in pre_rows {
            let id: String = row.get(0);
            let mb: Vec<u8> = row.get(1);
            let mut m = Manifest::default();
            m.decode(&mb)
                .map_err(|e| Error::message(format!("decoding olm delivery manifest: {e:?}")))?;
            ids.push(id);
            if m.scope == "group" {
                groups.insert(m.conversation);
            }
        }

        let mut client = self.get_client("loading olm delivery page").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("loading olm delivery page", e))?;

        let page_res: Result<OlmDeliveryPage, Error> = async {
            let mut allowed: HashMap<String, i64> = HashMap::new();
            for g in &groups {
                match lock_conversation(&tx, g, false).await {
                    Ok(c) => {
                        if let Some(member) = c.member(&a.principal)
                            && !member.pending
                        {
                            allowed.insert(g.clone(), member.joined_epoch);
                        }
                    }
                    Err(Error::NotFound) => continue,
                    Err(err) => return Err(err),
                }
            }
            source_lock(&tx, a, false).await?;

            let rows = tx
                .query(
                    "SELECT d.id, d.digest, m.manifest, d.copy \
                     FROM olm_deliveries d JOIN olm_messages m ON m.id = d.message_id \
                     WHERE d.id = ANY($1) AND d.state = 'pending' ORDER BY d.id",
                    &[&ids],
                )
                .await
                .map_err(|e| Error::database("loading olm deliveries", e))?;

            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let id: String = row.get(0);
                let digest_val: String = row.get(1);
                let mb: Vec<u8> = row.get(2);
                let cb: Vec<u8> = row.get(3);
                let mut manifest = Manifest::default();
                manifest
                    .decode(&mb)
                    .map_err(|e| Error::message(format!("decoding olm manifest: {e:?}")))?;
                let mut copy = AdmissionCopy::default();
                copy.decode(&cb)
                    .map_err(|e| Error::message(format!("decoding olm copy: {e:?}")))?;
                if manifest.scope == "group" {
                    let Some(&joined) = allowed.get(&manifest.conversation) else {
                        continue;
                    };
                    if manifest.epoch < joined {
                        continue;
                    }
                }
                out.push(OlmDelivery {
                    source_bundle: Bundle::default(),
                    target_bundle: Bundle::default(),
                    id,
                    digest: digest_val,
                    manifest,
                    copy,
                });
            }

            for d in &mut out {
                let sess_row = tx
                    .query_one(
                        "SELECT CASE WHEN source_device = $2 THEN source_bundle ELSE target_bundle END, \
                                CASE WHEN source_device = $2 THEN target_bundle ELSE source_bundle END \
                         FROM olm_sessions \
                         WHERE server = $1 \
                           AND ((source_device = $2 AND source_epoch = $3 AND target_device = $4 AND target_epoch = $5) \
                             OR (target_device = $2 AND target_epoch = $3 AND source_device = $4 AND source_epoch = $5)) \
                           AND session_id = $6",
                        &[
                            &d.manifest.server,
                            &d.manifest.device,
                            &d.manifest.account_epoch,
                            &d.copy.device,
                            &d.copy.account_epoch,
                            &d.copy.session_id,
                        ],
                    )
                    .await
                    .map_err(|e| Error::database("loading olm session bundles", e))?;
                let source_raw: Vec<u8> = sess_row.get(0);
                let target_raw: Vec<u8> = sess_row.get(1);
                d.source_bundle = serde_json::from_slice(&source_raw)
                    .map_err(|e| Error::message(format!("decoding source bundle: {e}")))?;
                d.target_bundle = serde_json::from_slice(&target_raw)
                    .map_err(|e| Error::message(format!("decoding target bundle: {e}")))?;
            }

            let next_after = ids
                .last()
                .cloned()
                .unwrap_or_else(|| after.to_owned());
            let page = OlmDeliveryPage {
                deliveries: out,
                after: next_after,
                has_more: ids.len() == 2,
            };
            let encoded = encode_delivery_page(&page)?;
            if encoded.len() > 768 << 10 {
                return Err(Error::OlmLimit);
            }
            Ok(page)
        }
        .await;

        let page = match page_res {
            Ok(p) => p,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing olm delivery read", e))?;
        drop(client);
        deliver(page).await
    }

    /// Durably acknowledges reception of delivery `id` matching `expected_digest`,
    /// releasing any initial-delivery one-time key obligation.
    pub async fn ack_olm_delivery(
        &self,
        a: &OlmSource,
        id: &str,
        expected_digest: &str,
    ) -> Result<(), Error> {
        let mut client = self.get_client("acknowledging olm delivery").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("acknowledging olm delivery", e))?;

        let body_res: Result<(), Error> = async {
            source_lock(&tx, a, false).await?;
            let row = tx
                .query_opt(
                    "SELECT d.principal, d.device_id, d.account_epoch, d.digest, m.server \
                     FROM olm_deliveries d JOIN olm_messages m ON m.id = d.message_id \
                     WHERE d.id = $1 FOR UPDATE OF d",
                    &[&id],
                )
                .await
                .map_err(|e| Error::database("locking olm delivery", e))?;
            let Some(row) = row else {
                return Err(Error::OlmAuthority);
            };
            let principal: String = row.get(0);
            let device: String = row.get(1);
            let epoch: i64 = row.get(2);
            let hash: String = row.get(3);
            let server: String = row.get(4);
            if principal != a.principal
                || device != a.device
                || epoch != a.account_epoch
                || server != a.server
            {
                return Err(Error::OlmAuthority);
            }
            if expected_digest != hash {
                return Err(Error::OlmConflict);
            }

            tx.execute(
                "UPDATE olm_deliveries SET state = 'received', received_at = COALESCE(received_at, now()) \
                 WHERE id = $1",
                &[&id],
            )
            .await
            .map_err(|e| Error::database("marking olm delivery received", e))?;

            tx.execute(
                "UPDATE olm_directory_keys k SET lifecycle = 'received' \
                 FROM olm_sessions s \
                 WHERE s.initial_delivery = $1 \
                   AND k.device_id = s.target_device AND k.account_epoch = s.target_epoch \
                   AND k.request_id = s.claim_id \
                   AND k.claimed_device = s.source_device AND k.claimed_epoch = s.source_epoch \
                   AND k.lifecycle = 'admitted'",
                &[&id],
            )
            .await
            .map_err(|e| Error::database("releasing initial olm key", e))?;
            Ok(())
        }
        .await;

        if let Err(err) = body_res {
            let _ = tx.rollback().await;
            return Err(err);
        }
        tx.commit()
            .await
            .map_err(|e| Error::database("committing olm delivery ack", e))?;
        Ok(())
    }

    /// Serializes authoritative closure of expired or timed-out unused one-time
    /// keys with claims and admission, returning each key's lifecycle proof.
    pub async fn close_olm_keys(
        &self,
        a: &OlmSource,
        keys: &[String],
    ) -> Result<Vec<OlmKeyLifecycle>, Error> {
        if keys.is_empty() || keys.len() > 100 {
            return Err(AdmissionError::Invalid.into());
        }
        let mut client = self.get_client("closing olm keys").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("closing olm keys", e))?;

        let body_res: Result<Vec<OlmKeyLifecycle>, Error> = async {
            source_lock(&tx, a, false).await?;
            let mut ids: Vec<&str> = keys.iter().map(String::as_str).collect();
            ids.sort_unstable();
            let mut seen = HashSet::with_capacity(ids.len());
            let mut out = Vec::with_capacity(ids.len());

            for id in ids {
                if !seen.insert(id) {
                    return Err(AdmissionError::Invalid.into());
                }
                let row = tx
                    .query_opt(
                        "SELECT lifecycle, server, claim_until, \
                                NOT EXISTS(\
                                    SELECT 1 FROM olm_directory_publications p \
                                    WHERE p.device_id = k.device_id AND p.generation = k.generation AND p.expires_at > now()\
                                ) OR k.account_epoch <> (SELECT account_epoch FROM olm_directory_state WHERE device_id = k.device_id) \
                         FROM olm_directory_keys k \
                         WHERE device_id = $1 AND account_epoch = $2 AND key_id = $3 FOR UPDATE",
                        &[&a.device, &a.account_epoch, &id],
                    )
                    .await
                    .map_err(|e| Error::database("locking olm directory key", e))?;
                let Some(row) = row else {
                    return Err(Error::NotFound);
                };
                let mut state: String = row.get(0);
                let server: String = row.get(1);
                let until: Option<i64> = row.get(2);
                let expired: bool = row.get(3);
                if server != a.server {
                    return Err(Error::OlmAuthority);
                }

                let mut can_close = state == "available" && expired;
                if state == "reserved" {
                    let claim_until = until.unwrap_or(0);
                    can_close = tx
                        .query_one(
                            "SELECT $1 <= EXTRACT(EPOCH FROM now())::bigint",
                            &[&claim_until],
                        )
                        .await
                        .map_err(|e| Error::database("checking olm claim expiry", e))?
                        .get(0);
                }
                if can_close {
                    state = "closed".to_owned();
                    tx.execute(
                        "UPDATE olm_directory_keys SET lifecycle = 'closed' \
                         WHERE device_id = $1 AND account_epoch = $2 AND key_id = $3",
                        &[&a.device, &a.account_epoch, &id],
                    )
                    .await
                    .map_err(|e| Error::database("closing olm directory key", e))?;
                }

                let proof = olm_key_lifecycle_proof(
                    &a.server,
                    &a.device,
                    a.account_epoch,
                    id,
                    &state,
                );
                out.push(OlmKeyLifecycle {
                    server: a.server.clone(),
                    device: a.device.clone(),
                    account_epoch: a.account_epoch,
                    key_id: id.to_owned(),
                    state,
                    proof,
                });
            }
            Ok(out)
        }
        .await;

        let out = match body_res {
            Ok(v) => v,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing olm key closure", e))?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_only_grow() {
        assert_eq!(place_after(None, 5), 5);
        assert_eq!(
            place_after(Some("ffffffff-ffff-4fff-bfff-ffffffffffff"), 5),
            5
        );
        let id = delivery_id(7).unwrap();
        assert_eq!(place_after(Some(&id), 9), 9);
        assert_eq!(place_after(Some(&id), 7), 8);
        assert_eq!(place_after(Some(&id), 3), 8, "the clock went back");
        assert!(id < delivery_id(8).unwrap());
        assert!(delivery_id(15).unwrap() < delivery_id(16).unwrap());
    }
}
