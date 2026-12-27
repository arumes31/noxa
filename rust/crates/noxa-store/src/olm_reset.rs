//! Signed Olm account-epoch reset transitions and reset-chain paging (port of
//! `internal/store/olm_reset.go`).

use noxa_admission::digest;
use noxa_olmdir::{Bundle, Reset, ResetReceipt, key_number, publication_digest};
use time::OffsetDateTime;

use crate::devices::pem_decode;
use crate::error::Error;
use crate::olm_admission::{OlmSource, source_lock};
use crate::olm_rosters::bump_olm_roster;
use crate::store::Store;

/// Receipt returned when an Olm account-epoch reset transition commits.
pub type OlmResetReceipt = ResetReceipt;

/// Encodes [`Reset`] identically to Go's `json.Marshal` (escaping `<`, `>`,
/// `&`, U+2028, and U+2029) so [`OlmResetReceipt::digest`] matches Go
/// byte-for-byte.
pub fn encode_olm_reset(r: &Reset) -> Result<Vec<u8>, Error> {
    let raw =
        serde_json::to_vec(r).map_err(|e| Error::message(format!("encoding olm reset: {e}")))?;
    noxa_gocompat_json::compact(&raw, 1, true)
        .map_err(|e| Error::message(format!("encoding olm reset: {e}")))
}

/// Computes the exact SHA-256 hex digest Go stores in
/// [`OlmResetReceipt::digest`] for `r`.
pub fn olm_reset_digest(r: &Reset) -> Result<String, Error> {
    Ok(digest(&encode_olm_reset(r)?))
}

impl Store {
    /// Atomically validates and records a signed Olm account-epoch reset and
    /// installs the replacement bundle, returning its receipt (idempotent by
    /// `(device_id, transition_id)`).
    pub async fn reset_olm_account(
        &self,
        a: &OlmSource,
        r: &Reset,
        b: &Bundle,
    ) -> Result<OlmResetReceipt, Error> {
        let mut client = self.get_client("resetting olm account").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("resetting olm account", e))?;

        let body_res: Result<OlmResetReceipt, Error> = async {
            source_lock(&tx, a, false).await?;

            let encoded = encode_olm_reset(r)?;

            let prior_row = tx
                .query_opt(
                    "SELECT record, receipt FROM olm_resets WHERE device_id = $1 AND transition_id = $2",
                    &[&a.device, &r.transition_id],
                )
                .await
                .map_err(|e| Error::database("checking existing olm reset", e))?;

            let pub_digest = publication_digest(b).map_err(|_| Error::OlmConflict)?;
            if pub_digest != r.publication_digest {
                return Err(Error::OlmConflict);
            }

            if let Some(row) = prior_row {
                let prior: Vec<u8> = row.get(0);
                let receipt_bytes: Vec<u8> = row.get(1);
                if prior != encoded || r.server != a.server {
                    return Err(Error::OlmConflict);
                }
                let out: OlmResetReceipt = serde_json::from_slice(&receipt_bytes)
                    .map_err(|e| Error::message(format!("decoding olm reset receipt: {e}")))?;
                return Ok(out);
            }

            let state_row = tx
                .query_opt(
                    "SELECT account_epoch, identity, signing, generation, key_highwater \
                     FROM olm_directory_state WHERE device_id = $1",
                    &[&a.device],
                )
                .await
                .map_err(|e| Error::database("loading olm directory state for reset", e))?;
            let Some(state_row) = state_row else {
                return Err(Error::NotFound);
            };
            let epoch: i64 = state_row.get(0);
            let identity: String = state_row.get(1);
            let signing: String = state_row.get(2);
            let generation: i64 = state_row.get(3);
            let high: i64 = state_row.get(4);

            let Some((_, _, key_bytes)) = pem_decode(a.signing.as_bytes()) else {
                return Err(Error::OlmAuthority);
            };
            if r.verify(
                &key_bytes,
                &a.server,
                &a.principal,
                &a.device,
                epoch,
                &identity,
                &signing,
            )
            .is_err()
                || r.generation != generation + 1
                || a.account_epoch != epoch
            {
                return Err(Error::OlmAuthority);
            }

            let now = OffsetDateTime::now_utc().unix_timestamp();
            if b.account_epoch != r.new_epoch
                || b.generation != r.generation
                || b.identity != r.new_identity
                || b.signing != r.new_signing
                || b.verify(&key_bytes, &a.server, &a.principal, &a.device, now)
                    .is_err()
            {
                return Err(Error::OlmAuthority);
            }

            let count_row = tx
                .query_one(
                    "SELECT count(*) FILTER(WHERE lifecycle IN ('available','reserved','admitted')), count(*) \
                     FROM olm_directory_keys WHERE device_id = $1",
                    &[&a.device],
                )
                .await
                .map_err(|e| Error::database("counting olm keys for reset", e))?;
            let unresolved: i64 = count_row.get(0);
            let records: i64 = count_row.get(1);
            let adding = b.one_time_keys.len() as i64;
            if unresolved + adding > 100 || records + adding > 100_000 {
                return Err(Error::OlmLimit);
            }

            tx.execute(
                "INSERT INTO olm_account_history(device_id, account_epoch, identity, signing, key_highwater) \
                 VALUES($1, $2, $3, $4, $5)",
                &[&a.device, &epoch, &identity, &signing, &high],
            )
            .await
            .map_err(|e| Error::database("archiving olm account history", e))?;

            let bundle_raw = serde_json::to_vec(b)
                .map_err(|e| Error::message(format!("encoding reset bundle: {e}")))?;
            let bundle_bytes = noxa_gocompat_json::compact(&bundle_raw, 1, true)
                .map_err(|e| Error::message(format!("encoding reset bundle: {e}")))?;
            let mut new_high: i64 = -1;
            for k in &b.one_time_keys {
                let n = key_number(&k.id)?;
                if n > new_high {
                    new_high = n;
                }
            }

            let bundle_slice = bundle_bytes.as_slice();
            tx.execute(
                "UPDATE olm_directory_state \
                 SET account_epoch = $2, identity = $3, signing = $4, generation = $5, \
                     key_highwater = $6, last_bundle = $7 \
                 WHERE device_id = $1",
                &[
                    &a.device,
                    &b.account_epoch,
                    &b.identity,
                    &b.signing,
                    &b.generation,
                    &new_high,
                    &bundle_slice,
                ],
            )
            .await
            .map_err(|e| Error::database("updating olm directory state on reset", e))?;

            let expires_at = OffsetDateTime::from_unix_timestamp(b.expires_at)
                .map_err(|_| Error::from(noxa_olmdir::Error::Invalid))?;
            tx.execute(
                "INSERT INTO olm_directory_publications(device_id, generation, server, bundle, expires_at) \
                 VALUES($1, $2, $3, $4, $5)",
                &[&a.device, &b.generation, &a.server, &bundle_slice, &expires_at],
            )
            .await
            .map_err(|e| Error::database("inserting reset olm publication", e))?;

            for k in &b.one_time_keys {
                tx.execute(
                    "INSERT INTO olm_directory_keys(device_id, generation, key_id, account_epoch, principal, server, bundle) \
                     VALUES($1, $2, $3, $4, $5, $6, $7)",
                    &[
                        &a.device,
                        &b.generation,
                        &k.id,
                        &b.account_epoch,
                        &a.principal,
                        &a.server,
                        &bundle_slice,
                    ],
                )
                .await
                .map_err(|e| Error::database("inserting reset olm directory key", e))?;
            }

            let out = OlmResetReceipt {
                server: a.server.clone(),
                device: a.device.clone(),
                transition_id: r.transition_id.clone(),
                account_epoch: r.new_epoch,
                digest: digest(&encoded),
                publication_digest: pub_digest,
            };
            let receipt_raw = serde_json::to_vec(&out)
                .map_err(|e| Error::message(format!("encoding olm reset receipt: {e}")))?;
            let receipt_bytes = noxa_gocompat_json::compact(&receipt_raw, 1, true)
                .map_err(|e| Error::message(format!("encoding olm reset receipt: {e}")))?;
            let enc_slice = encoded.as_slice();
            let rcpt_slice = receipt_bytes.as_slice();
            tx.execute(
                "INSERT INTO olm_resets(device_id, transition_id, record, receipt) \
                 VALUES($1, $2, $3, $4)",
                &[&a.device, &r.transition_id, &enc_slice, &rcpt_slice],
            )
            .await
            .map_err(|e| Error::database("inserting olm reset record", e))?;

            bump_olm_roster(&tx, &a.principal).await?;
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
            .map_err(|e| Error::database("committing olm reset", e))?;
        Ok(out)
    }

    /// Returns up to 32 signed account-epoch reset transitions for `target`
    /// starting at `old_epoch >= after`, ordered by `old_epoch`.
    pub async fn olm_reset_chain(
        &self,
        a: &OlmSource,
        target: &str,
        after: i64,
    ) -> Result<Vec<Reset>, Error> {
        let mut client = self.get_client("loading olm reset chain").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("loading olm reset chain", e))?;

        let body_res: Result<Vec<Reset>, Error> = async {
            source_lock(&tx, a, false).await?;
            let rows = tx
                .query(
                    "SELECT record FROM olm_resets \
                     WHERE device_id = $1 AND (convert_from(record,'UTF8')::jsonb->>'old_epoch')::bigint >= $2 \
                     ORDER BY (convert_from(record,'UTF8')::jsonb->>'old_epoch')::bigint LIMIT 32",
                    &[&target, &after],
                )
                .await
                .map_err(|e| Error::database("querying olm reset chain", e))?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let b: Vec<u8> = row.get(0);
                let r: Reset = serde_json::from_slice(&b)
                    .map_err(|e| Error::message(format!("decoding olm reset record: {e}")))?;
                if r.server == a.server {
                    out.push(r);
                }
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
            .map_err(|e| Error::database("committing olm reset chain read", e))?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_olm_reset_escapes_html_and_line_separators_like_go() {
        let rec = Reset {
            version: noxa_olmdir::RESET_VERSION.to_owned(),
            server: format!("tls-sha256:{}", "a".repeat(64)),
            principal: "alice".to_owned(),
            device: "dev-1".to_owned(),
            transition_id: "reset-<1>&2>\u{2028}\u{2029}".to_owned(),
            old_epoch: 1,
            old_identity: "A".repeat(43),
            old_signing: "B".repeat(43),
            new_epoch: 2,
            new_identity: "C".repeat(43),
            new_signing: "D".repeat(43),
            generation: 2,
            publication_digest: "e".repeat(64),
            reason: "lost".to_owned(),
            signature: (1u8..=64).collect(),
        };
        let encoded = encode_olm_reset(&rec).unwrap();
        let text = std::str::from_utf8(&encoded).unwrap();
        assert!(
            text.contains(r#""transition_id":"reset-\u003c1\u003e\u00262\u003e\u2028\u2029""#),
            "unexpected encoded reset: {text}"
        );
        assert_eq!(olm_reset_digest(&rec).unwrap(), digest(&encoded));
    }
}
