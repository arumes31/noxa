package store

import (
	"context"
	"time"

	"go.uber.org/zap"
)

// Pending-ciphertext budgets (noxa-olm-admission-v1). Copies stay pending until
// the exact recipient device acknowledges them; nothing readable is evicted for
// capacity. Copies that can never be read again are closed instead (state
// received, payload emptied, digest kept): see closeEndedDeviceDeliveries and
// ExpireAbandonedOlmDeliveries. (Variables only so tests can scale them down.)
var (
	// OlmPendingGlobalBytes bounds all pending copies on the server.
	OlmPendingGlobalBytes int64 = 1 << 30
	// OlmPendingAccountBytes bounds pending copies held for one recipient
	// account (all of its devices); OlmPendingSenderBytes bounds one sender
	// account's outstanding chat copies. Neither applies to controls.
	OlmPendingAccountBytes int64 = 128 << 20
	OlmPendingSenderBytes  int64 = 128 << 20
	// OlmPendingSenderControlBytes and OlmPendingAccountControlBytes are the
	// separate control budgets per sender account and per recipient account.
	// A rekey of a 64-member channel is 63 copies of about 3.5 KiB.
	OlmPendingSenderControlBytes  int64 = 4 << 20
	OlmPendingAccountControlBytes int64 = 4 << 20
	// OlmPendingDeviceBytes and OlmPendingDeviceCopies bound one device queue.
	OlmPendingDeviceBytes  int64 = 64 << 20
	OlmPendingDeviceCopies       = 4096
)

const (
	// Chat stops this far below each limit; only controls (media rekeys,
	// themselves bounded per sender/target pair and expired by maintenance)
	// may use the reserve, so a chat backlog never blocks key distribution.
	olmPendingControlReserve      = 1.0 / 16
	olmPendingDeviceControlCopies = 256
	// OlmAbandonedEpochGrace is how long copies to a replaced (reset) account
	// epoch stay drainable before maintenance closes them.
	OlmAbandonedEpochGrace = 7 * 24 * time.Hour
	// olmPendingWarnFraction triggers the near-capacity warning.
	olmPendingWarnFraction = 0.8
)

// pendingLimit returns the byte limit for a chat copy (limit minus the control
// reserve) or a control (the full limit).
func pendingLimit(limit int64, control bool) int64 {
	if control {
		return limit
	}
	return limit - int64(float64(limit)*olmPendingControlReserve)
}

// closeEndedDeviceDeliveries closes the pending copies of devices in the
// `revoked` CTE (endingDevices): an ended device can never acknowledge, and
// its history chunks are deleted in the same statement, so nothing readable is
// lost. The digest stays as the tombstone.
const closeEndedDeviceDeliveries = `UPDATE olm_deliveries d SET state='received', received_at=now(), copy=''::bytea
		FROM revoked WHERE d.device_id = revoked.device_id AND d.state='pending'`

// ExpireAbandonedOlmDeliveries closes, in bounded batches, pending copies that
// can no longer be read: their device is revoked or gone, their account
// epoch was replaced by a reset more than OlmAbandonedEpochGrace ago, or they
// are group copies WithOlmDeliveries never hands out again (the account is no
// accepted member of the conversation, or joined after the copy's epoch). It
// also releases any admitted olm_directory_keys whose session's initial
// delivery is in the closed batch, and returns the number of copies closed.
func (s *Store) ExpireAbandonedOlmDeliveries(ctx context.Context) (int64, error) {
	// A conversation ID not in the form uuid::text prints is left alone: it
	// could still match a member row once cast, as delivery does.
	r, e := s.db.ExecContext(ctx, `WITH abandoned AS (
		SELECT d.id FROM olm_deliveries d LEFT JOIN user_devices u ON u.device_id=d.device_id
		WHERE d.state='pending' AND (u.device_id IS NULL OR u.revoked_at IS NOT NULL OR EXISTS (
			SELECT 1 FROM olm_account_history h WHERE h.device_id=d.device_id AND h.account_epoch=d.account_epoch
			AND h.retired_at <= now()-make_interval(secs => $1)) OR EXISTS (
			SELECT 1 FROM olm_messages m, LATERAL (SELECT convert_from(m.manifest,'UTF8')::jsonb AS j) x
			WHERE m.id=d.message_id AND x.j->>'scope'='group'
			AND x.j->>'conversation' ~ '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$'
			AND NOT EXISTS (SELECT 1 FROM private_conversation_members p
				WHERE p.conversation_id::text=x.j->>'conversation' AND p.unique_id=d.principal
				AND NOT p.pending AND p.joined_epoch <= (x.j->>'epoch')::bigint)))
		ORDER BY d.id LIMIT 1000 FOR UPDATE OF d SKIP LOCKED
	), released AS (
		UPDATE olm_directory_keys k SET lifecycle='received'
		FROM olm_sessions s JOIN abandoned a ON s.initial_delivery=a.id
		WHERE k.device_id=s.target_device AND k.account_epoch=s.target_epoch
			AND k.request_id=s.claim_id AND k.claimed_device=s.source_device
			AND k.claimed_epoch=s.source_epoch AND k.lifecycle='admitted'
	) UPDATE olm_deliveries d SET state='received', received_at=now(), copy=''::bytea FROM abandoned a WHERE d.id=a.id`, OlmAbandonedEpochGrace.Seconds())
	if e != nil {
		return 0, e
	}
	return r.RowsAffected()
}

// OlmPendingUsage returns the bytes of all pending copies and the global limit.
func (s *Store) OlmPendingUsage(ctx context.Context) (int64, int64, error) {
	var used int64
	e := s.db.QueryRowContext(ctx, `SELECT COALESCE(sum(copy_bytes),0) FROM olm_deliveries WHERE state='pending'`).Scan(&used)
	return used, OlmPendingGlobalBytes, e
}

// notePendingUsage warns (at most once a minute) when the global pending
// budget is nearly used.
func (s *Store) notePendingUsage(global int64) {
	if float64(global) >= float64(OlmPendingGlobalBytes)*olmPendingWarnFraction {
		s.warnPending("Olm pending ciphertext budget nearly exhausted", global, "")
	}
}

// notePendingRefusal warns (rate-limited) when a limit refused a copy.
func (s *Store) notePendingRefusal(limit string, global int64) {
	s.warnPending("Olm pending ciphertext limit refused an admission", global, limit)
}

func (s *Store) warnPending(msg string, global int64, limit string) {
	if s.logger == nil {
		return
	}
	now := time.Now().Unix()
	last := s.pendingWarnedAt.Load()
	if now-last < 60 || !s.pendingWarnedAt.CompareAndSwap(last, now) {
		return
	}
	fields := []zap.Field{zap.Int64("pending_bytes", global), zap.Int64("limit_bytes", OlmPendingGlobalBytes)}
	if limit != "" {
		fields = append(fields, zap.String("limit", limit))
	}
	s.logger.Warn(msg, fields...)
}
