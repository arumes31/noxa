//! Olm pending-ciphertext budgets, abandoned-delivery expiry, and near-capacity
//! warning telemetry (port of `internal/store/olm_pending.go`).

use std::sync::atomic::Ordering;
use std::time::Duration;

use time::OffsetDateTime;

use crate::error::Error;
use crate::store::Store;

/// Default global cap on all pending Olm copies (1 GiB).
pub const DEFAULT_OLM_PENDING_GLOBAL_BYTES: i64 = 1 << 30;

/// Default recipient-account cap on pending chat copies (128 MiB).
pub const DEFAULT_OLM_PENDING_ACCOUNT_BYTES: i64 = 128 << 20;

/// Default sender-account cap on pending chat copies (128 MiB).
pub const DEFAULT_OLM_PENDING_SENDER_BYTES: i64 = 128 << 20;

/// Default sender-account cap on pending control copies (4 MiB).
pub const DEFAULT_OLM_PENDING_SENDER_CONTROL_BYTES: i64 = 4 << 20;

/// Default recipient-account cap on pending control copies (4 MiB).
pub const DEFAULT_OLM_PENDING_ACCOUNT_CONTROL_BYTES: i64 = 4 << 20;

/// Default per-device pending byte cap (64 MiB).
pub const DEFAULT_OLM_PENDING_DEVICE_BYTES: i64 = 64 << 20;

/// Default per-device pending copy count cap.
pub const DEFAULT_OLM_PENDING_DEVICE_COPIES: i64 = 4096;

/// Fraction of each budget reserved exclusively for media-control copies.
pub const OLM_PENDING_CONTROL_RESERVE: f64 = 1.0 / 16.0;

/// Per-device copy count reserved exclusively for media-control copies.
pub const OLM_PENDING_DEVICE_CONTROL_COPIES: i64 = 256;

/// Grace period after a reset before undrained copies to the replaced epoch
/// are closed (7 days).
pub const OLM_ABANDONED_EPOCH_GRACE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

const OLM_PENDING_WARN_FRACTION: f64 = 0.8;

/// CTE fragment closing pending Olm deliveries for devices in the `revoked` CTE.
pub(crate) const CLOSE_ENDED_DEVICE_DELIVERIES: &str = "UPDATE olm_deliveries d SET state = 'received', received_at = now(), copy = ''::bytea \
     FROM revoked WHERE d.device_id = revoked.device_id AND d.state = 'pending'";

/// Configurable Olm pending-ciphertext budgets for a [`Store`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OlmPendingBudgets {
    pub global_bytes: i64,
    pub account_bytes: i64,
    pub sender_bytes: i64,
    pub sender_control_bytes: i64,
    pub account_control_bytes: i64,
    pub device_bytes: i64,
    pub device_copies: i64,
}

impl Default for OlmPendingBudgets {
    fn default() -> Self {
        Self {
            global_bytes: DEFAULT_OLM_PENDING_GLOBAL_BYTES,
            account_bytes: DEFAULT_OLM_PENDING_ACCOUNT_BYTES,
            sender_bytes: DEFAULT_OLM_PENDING_SENDER_BYTES,
            sender_control_bytes: DEFAULT_OLM_PENDING_SENDER_CONTROL_BYTES,
            account_control_bytes: DEFAULT_OLM_PENDING_ACCOUNT_CONTROL_BYTES,
            device_bytes: DEFAULT_OLM_PENDING_DEVICE_BYTES,
            device_copies: DEFAULT_OLM_PENDING_DEVICE_COPIES,
        }
    }
}

/// Returns the byte limit for a chat copy (`limit` minus the 1/16 control
/// reserve) or a control copy (`limit`).
#[must_use]
pub fn pending_limit(limit: i64, control: bool) -> i64 {
    if control {
        return limit;
    }
    limit - ((limit as f64) * OLM_PENDING_CONTROL_RESERVE) as i64
}

impl Store {
    /// Closes up to 1,000 pending copies that can no longer be read (revoked/
    /// deleted device, reset account epoch past [`OLM_ABANDONED_EPOCH_GRACE`],
    /// or group copies the recipient is no longer an accepted member for).
    pub async fn expire_abandoned_olm_deliveries(&self) -> Result<i64, Error> {
        let client = self.get_client("expiring abandoned olm deliveries").await?;
        let grace_secs = OLM_ABANDONED_EPOCH_GRACE.as_secs_f64();
        let n = client
            .execute(
                "WITH abandoned AS (\
                    SELECT d.id FROM olm_deliveries d LEFT JOIN user_devices u ON u.device_id = d.device_id \
                    WHERE d.state = 'pending' AND (\
                        u.device_id IS NULL OR u.revoked_at IS NOT NULL OR EXISTS (\
                            SELECT 1 FROM olm_account_history h \
                            WHERE h.device_id = d.device_id AND h.account_epoch = d.account_epoch \
                              AND h.retired_at <= now() - make_interval(secs => $1)\
                        ) OR EXISTS (\
                            SELECT 1 FROM olm_messages m, LATERAL (SELECT convert_from(m.manifest,'UTF8')::jsonb AS j) x \
                            WHERE m.id = d.message_id AND x.j->>'scope' = 'group' \
                              AND x.j->>'conversation' ~ '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$' \
                              AND NOT EXISTS (\
                                  SELECT 1 FROM private_conversation_members p \
                                  WHERE p.conversation_id::text = x.j->>'conversation' \
                                    AND p.unique_id = d.principal \
                                    AND NOT p.pending AND p.joined_epoch <= (x.j->>'epoch')::bigint\
                              )\
                        )\
                    ) \
                    ORDER BY d.id LIMIT 1000 FOR UPDATE OF d SKIP LOCKED\
                 ), released AS (\
                    UPDATE olm_directory_keys k SET lifecycle = 'received' \
                    FROM olm_sessions s JOIN abandoned a ON s.initial_delivery = a.id \
                    WHERE k.device_id = s.target_device AND k.account_epoch = s.target_epoch \
                      AND k.request_id = s.claim_id AND k.claimed_device = s.source_device \
                      AND k.claimed_epoch = s.source_epoch AND k.lifecycle = 'admitted'\
                 ) UPDATE olm_deliveries d SET state = 'received', received_at = now(), copy = ''::bytea \
                 FROM abandoned a WHERE d.id = a.id",
                &[&grace_secs],
            )
            .await
            .map_err(|e| Error::database("expiring abandoned olm deliveries", e))?
            as i64;
        Ok(n)
    }

    /// Returns `(pending_bytes, global_limit_bytes)`.
    pub async fn olm_pending_usage(&self) -> Result<(i64, i64), Error> {
        let client = self.get_client("querying olm pending usage").await?;
        let used: i64 = client
            .query_one(
                "SELECT COALESCE(sum(copy_bytes), 0) FROM olm_deliveries WHERE state = 'pending'",
                &[],
            )
            .await
            .map_err(|e| Error::database("querying olm pending usage", e))?
            .get(0);
        Ok((used, self.olm_pending_budgets().global_bytes))
    }

    pub(crate) fn note_pending_usage(&self, global: i64) {
        let limit = self.olm_pending_budgets().global_bytes;
        if (global as f64) >= (limit as f64) * OLM_PENDING_WARN_FRACTION {
            self.warn_pending(
                "Olm pending ciphertext budget nearly exhausted",
                global,
                limit,
                "",
            );
        }
    }

    pub(crate) fn note_pending_refusal(&self, limit_kind: &str, global: i64) {
        let limit = self.olm_pending_budgets().global_bytes;
        self.warn_pending(
            "Olm pending ciphertext limit refused an admission",
            global,
            limit,
            limit_kind,
        );
    }

    fn warn_pending(&self, msg: &str, global: i64, limit_bytes: i64, limit_kind: &str) {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let last = self.pending_warned_at().load(Ordering::Relaxed);
        if now - last < 60
            || self
                .pending_warned_at()
                .compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        if limit_kind.is_empty() {
            tracing::warn!(pending_bytes = global, limit_bytes = limit_bytes, "{msg}");
        } else {
            tracing::warn!(
                pending_bytes = global,
                limit_bytes = limit_bytes,
                limit = limit_kind,
                "{msg}"
            );
        }
    }
}
