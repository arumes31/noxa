package store

import (
	"context"
	"errors"
	"fmt"
	"time"
)

const pruneBatch = 500

// PruneExpiredData removes expired rows from each retained data set in
// batches of pruneBatch, each in its own short transaction, until the set is
// drained or ctx ends. Pending deliveries are deliberately excluded. One data
// set failing does not stop the others; a historical backlog drains over the
// following runs without a large transaction or work on the message path.
func (s *Store) PruneExpiredData(ctx context.Context, now time.Time) error {
	audit := now.UTC().Add(-180 * 24 * time.Hour)
	sets := []struct {
		name   string
		sql    string
		cutoff time.Time
	}{
		{"delivered offline messages", `WITH gone AS (DELETE FROM offline_messages WHERE id IN (
			SELECT id FROM offline_messages WHERE delivered_at < $1
			ORDER BY delivered_at, id LIMIT $2 FOR UPDATE SKIP LOCKED) RETURNING 1)
			SELECT count(*) FROM gone`, now.UTC().Add(-30 * 24 * time.Hour)},
		// Audit events expire through an owner-rights function with a fixed
		// 180-day floor; the serving role cannot delete or rewrite them directly.
		{"audit log", `SELECT public.noxa_prune_audit_log($1, $2)`, audit},
		{"daily audit summary", `WITH gone AS (DELETE FROM audit_log_daily WHERE (day, action, target) IN (
			SELECT day, action, target FROM audit_log_daily WHERE day < $1
			ORDER BY day, action, target LIMIT $2 FOR UPDATE SKIP LOCKED) RETURNING 1)
			SELECT count(*) FROM gone`, audit.Truncate(24 * time.Hour)},
	}
	var failed error
	for _, set := range sets {
		for {
			removed, err := s.pruneBatch(ctx, set.sql, set.cutoff)
			if err != nil {
				failed = errors.Join(failed, fmt.Errorf("pruning %s: %w", set.name, err))
				break
			}
			if removed < pruneBatch {
				break
			}
		}
	}
	return failed
}

func (s *Store) pruneBatch(ctx context.Context, query string, cutoff time.Time) (int, error) {
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return 0, err
	}
	defer func() { _ = tx.Rollback() }()
	if _, err = tx.ExecContext(ctx, `SET LOCAL lock_timeout = '1s'; SET LOCAL statement_timeout = '3s'`); err != nil {
		return 0, err
	}
	var removed int
	if err = tx.QueryRowContext(ctx, query, cutoff, pruneBatch).Scan(&removed); err != nil {
		return 0, err
	}
	return removed, tx.Commit()
}
