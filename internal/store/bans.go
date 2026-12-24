// bans.go implements the store layer for ban administration (wave 6b):
// listing and lifting bans. Ban enforcement at authenticate time lives in
// internal/auth.
package store

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"time"
)

// BanRecord describes one row of the bans table.
type BanRecord struct {
	ID        int64
	Type      int // 0=IP, 1=unique_id, 2=nickname
	Value     string
	Reason    string
	BannedBy  string // unique ID of the issuer ("" when unknown)
	CreatedAt time.Time
	ExpiresAt *time.Time // nil = permanent
}

// ListBans returns the most recent 500 bans, newest first.
func (s *Store) ListBans(ctx context.Context) ([]BanRecord, error) {
	const q = `SELECT b.id, b.ban_type, b.value, COALESCE(b.reason, ''),
		          COALESCE(u.unique_id, ''), b.banned_at, b.expires_at
		FROM bans b LEFT JOIN users u ON u.id = b.banned_by
		ORDER BY b.id DESC
		LIMIT 500`
	rows, err := s.db.QueryContext(ctx, q)
	if err != nil {
		return nil, fmt.Errorf("listing bans: %w", err)
	}
	defer closeRows(rows)
	var out []BanRecord
	for rows.Next() {
		var r BanRecord
		if err := rows.Scan(&r.ID, &r.Type, &r.Value, &r.Reason, &r.BannedBy, &r.CreatedAt, &r.ExpiresAt); err != nil {
			return nil, err
		}
		out = append(out, r)
	}
	return out, rows.Err()
}

// DeleteBan lifts one ban by ID. Lifting a unique-ID ban also lifts the IP
// bans inserted with it (a banned guest's address). The server inserts that
// pair in one autocommit statement, so both rows get the same transaction
// timestamp (NOW(), microseconds) and fields; any other ban is a separate
// transaction. Lifting only the IP ban keeps the ID ban.
// shortcut: rows are linked by banned_at, not a column; add a link column
// with the next bans migration.
func (s *Store) DeleteBan(ctx context.Context, id int64) error {
	const q = `WITH lifted AS (DELETE FROM bans WHERE id = $1
			RETURNING ban_type, banned_at, banned_by, channel_id, reason, expires_at)
		DELETE FROM bans b USING lifted l
		WHERE l.ban_type = 1 AND b.ban_type = 0 AND b.banned_at = l.banned_at
		AND b.banned_by IS NOT DISTINCT FROM l.banned_by AND b.channel_id IS NOT DISTINCT FROM l.channel_id
		AND b.reason IS NOT DISTINCT FROM l.reason AND b.expires_at IS NOT DISTINCT FROM l.expires_at`
	if _, err := s.db.ExecContext(ctx, q, id); err != nil {
		return fmt.Errorf("deleting ban: %w", err)
	}
	return nil
}

// BanIssuer uses the durable issuer account, even when its session is offline.
// A nil result is an already-absent ban; zero denotes a legacy unknown issuer.
func (s *Store) BanIssuer(ctx context.Context, id int64) (*int64, error) {
	var issuer int64
	err := s.db.QueryRowContext(ctx, `SELECT COALESCE(banned_by,0) FROM bans WHERE id=$1`, id).Scan(&issuer)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	return &issuer, nil
}
