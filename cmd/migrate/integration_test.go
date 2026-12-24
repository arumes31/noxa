//go:build integration

package main

import (
	"context"
	"database/sql"
	"fmt"
	"net/url"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/lib/pq"

	"noxa/internal/store"
)

func TestMigrateRunFreshDBAndLeaseContention(t *testing.T) {
	rawDSN := os.Getenv("NOXA_TEST_DATABASE_URL")
	if rawDSN == "" {
		t.Skip("NOXA_TEST_DATABASE_URL not set")
	}
	parsed, err := url.Parse(rawDSN)
	if err != nil {
		t.Fatalf("parse NOXA_TEST_DATABASE_URL: %v", err)
	}
	admin, err := sql.Open("postgres", rawDSN)
	if err != nil {
		t.Fatalf("open admin db: %v", err)
	}
	t.Cleanup(func() { _ = admin.Close() })
	name := fmt.Sprintf("noxa_migrate_test_%d", time.Now().UnixNano())
	if _, err := admin.ExecContext(t.Context(), `CREATE DATABASE `+pq.QuoteIdentifier(name)); err != nil {
		t.Fatalf("create scratch db: %v", err)
	}
	t.Cleanup(func() {
		dropCtx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
		defer cancel()
		if _, err := admin.ExecContext(dropCtx, `DROP DATABASE IF EXISTS `+pq.QuoteIdentifier(name)+` WITH (FORCE)`); err != nil {
			t.Errorf("drop scratch db: %v", err)
		}
	})
	parsed.Path = "/" + name
	dsn := parsed.String()
	t.Setenv("NOXA_DATABASE_URL", dsn)
	t.Setenv("NOXA_DEV_MODE", "true")
	ctx, cancel := context.WithTimeout(t.Context(), 30*time.Second)
	defer cancel()
	if err := run(ctx, 20*time.Second); err != nil {
		t.Fatalf("migrate run failed: %v", err)
	}
	lease, err := store.AcquireRoleProcessLease(ctx, dsn)
	if err != nil {
		t.Fatalf("acquiring lease: %v", err)
	}
	defer func() { _ = lease.Close() }()
	if err := run(ctx, 10*time.Second); err == nil || !strings.Contains(err.Error(), "lease") {
		t.Fatalf("expected lease contention error, got %v", err)
	}
}
