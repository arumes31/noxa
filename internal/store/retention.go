package store

import (
	"context"
	"errors"
	"fmt"
	"time"
)

const pruneBatch = 500

// PruneExpiredData removes expired rows from each retained data set in
// batches of pruneBatch, each in its own short transaction, taking turns
// between the sets until all are drained or ctx ends. Pending deliveries are
// deliberately excluded. One data set failing does not stop the others, and
// a backlog in one cannot starve the rest; what is left when the time budget
// ends drains over the following runs. Running out of time after progress
// is not an error.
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
	done := make([]bool, len(sets))
	progress := false
	for remaining := len(sets); remaining > 0; {
		for i, set := range sets {
			if done[i] {
				continue
			}
			removed, err := s.pruneBatch(ctx, set.sql, set.cutoff)
			if err != nil {
				if ctx.Err() != nil {
					if progress {
						return failed
					}
					return errors.Join(failed, ctx.Err())
				}
				failed = errors.Join(failed, fmt.Errorf("pruning %s: %w", set.name, err))
			}
			progress = progress || removed > 0
			if err != nil || removed < pruneBatch {
				done[i] = true
				remaining--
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
