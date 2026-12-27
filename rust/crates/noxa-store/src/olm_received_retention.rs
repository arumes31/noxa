//! Retention clearing for acknowledged Olm deliveries and stale pending
//! media-control copies (port of `internal/store/olm_received_retention.go`).

use noxa_admission::CONTROL_PENDING_TTL;

use crate::error::Error;
use crate::store::Store;

impl Store {
    /// Clears ciphertext bytes on up to 200 durably acknowledged Olm deliveries
    /// older than 30 days while retaining digest/ACK/replay tombstones.
    pub async fn expire_received_olm(&self) -> Result<i64, Error> {
        let client = self.get_client("expiring received olm ciphertext").await?;
        let n = client
            .execute(
                "WITH expired AS (\
                    SELECT id FROM olm_deliveries \
                    WHERE state = 'received' AND received_at <= now() - interval '30 days' \
                      AND octet_length(copy) > 0 \
                    ORDER BY received_at, id LIMIT 200 FOR UPDATE SKIP LOCKED\
                 ) UPDATE olm_deliveries d SET copy = ''::bytea FROM expired e WHERE d.id = e.id",
                &[],
            )
            .await
            .map_err(|e| Error::database("expiring received olm ciphertext", e))?
            as i64;
        Ok(n)
    }

    /// Clears up to 200 pending media-control copies older than
    /// `CONTROL_PENDING_TTL` past their manifest deadline and releases any
    /// initial-session one-time key obligation in the same statement.
    pub async fn expire_pending_olm_controls(&self) -> Result<i64, Error> {
        let client = self.get_client("expiring pending olm controls").await?;
        let ttl = CONTROL_PENDING_TTL;
        let n = client
            .execute(
                "WITH expired AS (\
                    SELECT d.id FROM olm_deliveries d JOIN olm_messages o ON o.id = d.message_id \
                    WHERE d.state = 'pending' AND d.control \
                      AND (convert_from(o.manifest,'UTF8')::jsonb->>'deadline')::bigint + $1 \
                          <= EXTRACT(EPOCH FROM now())::bigint \
                    ORDER BY d.id LIMIT 200 FOR UPDATE OF d SKIP LOCKED\
                 ), released AS (\
                    UPDATE olm_directory_keys k SET lifecycle = 'received' \
                    FROM olm_sessions s JOIN expired e ON s.initial_delivery = e.id \
                    WHERE k.device_id = s.target_device AND k.account_epoch = s.target_epoch \
                      AND k.request_id = s.claim_id AND k.claimed_device = s.source_device \
                      AND k.claimed_epoch = s.source_epoch AND k.lifecycle = 'admitted'\
                 ) UPDATE olm_deliveries d SET state = 'received', received_at = now(), copy = ''::bytea \
                 FROM expired e WHERE d.id = e.id",
                &[&ttl],
            )
            .await
            .map_err(|e| Error::database("expiring pending olm controls", e))?
            as i64;
        Ok(n)
    }
}
