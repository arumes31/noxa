//go:build integration

package main

import (
	"context"
	"os"
	"strings"
	"testing"
	"time"

	"noxa/internal/store"
)

func TestMigrateRunFreshDBAndLeaseContention(t *testing.T) {
	dsn := os.Getenv("NOXA_TEST_DATABASE_URL")
	if dsn == "" {
		t.Skip("NOXA_TEST_DATABASE_URL not set")
	}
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
