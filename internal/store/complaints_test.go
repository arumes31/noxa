package store

import (
	"context"
	"errors"
	"fmt"
	"os"
	"sync"
	"testing"
	"time"
)

// testDedicatedDBStore returns an isolated migrated database only when the
// operator explicitly supplied a test URL. It never falls back to the shared
// developer database, so tests that count or list every row stay isolated
// even when the supplied database has existing data.
func testDedicatedDBStore(t *testing.T) *Store {
	t.Helper()
	if os.Getenv("NOXA_TEST_DATABASE_URL") == "" {
		t.Skip("NOXA_TEST_DATABASE_URL is required for dedicated DB tests")
	}
	s := testMigratedStore(t)
	// Concurrency tests need more than the scratch default of two connections.
	s.db.SetMaxOpenConns(8)
	s.db.SetMaxIdleConns(2)
	return s
}

func TestComplaintsDedicatedDB(t *testing.T) {
	s := testDedicatedDBStore(t)
	ctx := context.Background()
	stamp := fmt.Sprintf("complaint-test-%d", time.Now().UnixNano())
	reporter := stamp + "-reporter"
	targets := []string{stamp + "-target-a", stamp + "-target-b"}
	t.Cleanup(func() {
		for _, target := range targets {
			if _, err := s.DeleteComplaintsAgainst(context.Background(), target, reporter); err != nil {
				t.Errorf("cleanup complaints for %q: %v", target, err)
			}
		}
	})

	if err := s.AddComplaint(ctx, reporter, targets[0], "first reason"); err != nil {
		t.Fatalf("add first complaint: %v", err)
	}
	if err := s.AddComplaint(ctx, reporter, targets[1], "second reason"); err != nil {
		t.Fatalf("add second complaint: %v", err)
	}
	complaints, err := s.ListComplaints(ctx)
	if err != nil {
		t.Fatalf("list complaints: %v", err)
	}
	var ours []Complaint
	for _, complaint := range complaints {
		if complaint.Reporter == reporter {
			ours = append(ours, complaint)
		}
	}
	if len(ours) != 2 {
		t.Fatalf("listed %d test complaints, want 2", len(ours))
	}
	if ours[0].ID >= ours[1].ID {
		t.Fatalf("complaints are not oldest first: ids %d, %d", ours[0].ID, ours[1].ID)
	}
	for index, want := range []struct{ target, reason string }{
		{targets[0], "first reason"},
		{targets[1], "second reason"},
	} {
		got := ours[index]
		if got.Reporter != reporter || got.Target != want.target || got.Reason != want.reason || got.CreatedAt.IsZero() {
			t.Fatalf("complaint %d = %+v, want reporter=%q target=%q reason=%q and created_at", index, got, reporter, want.target, want.reason)
		}
	}
	if n, err := s.DeleteComplaintsAgainst(ctx, targets[0], reporter); err != nil || n != 1 {
		t.Fatalf("delete complaint: %d, %v", n, err)
	}
	complaints, err = s.ListComplaints(ctx)
	if err != nil {
		t.Fatalf("list after delete: %v", err)
	}
	for _, complaint := range complaints {
		if complaint.ID == ours[0].ID {
			t.Fatal("deleted complaint remains listed")
		}
	}

	limitedReporter := stamp + "-limited"
	limitTargets := make([]string, 0, MaxOpenComplaints)
	for i := 0; i < MaxOpenComplaints; i++ {
		target := fmt.Sprintf("%s-limit-%d", stamp, i)
		limitTargets = append(limitTargets, target)
		if err := s.AddComplaint(ctx, limitedReporter, target, "limit"); err != nil {
			t.Fatalf("add complaint %d before limit: %v", i, err)
		}
	}
	t.Cleanup(func() {
		for _, target := range limitTargets {
			if _, err := s.DeleteComplaintsAgainst(context.Background(), target, limitedReporter); err != nil {
				t.Errorf("cleanup limited complaints for %q: %v", target, err)
			}
		}
	})
	if err := s.AddComplaint(ctx, limitedReporter, stamp+"-one-too-many", "limit"); !errors.Is(err, ErrComplaintLimit) {
		t.Fatalf("open complaint limit error = %v, want ErrComplaintLimit", err)
	}
}

// The list is capped to the newest rows and stays oldest first.
func TestListComplaintsReturnsNewestDedicatedDB(t *testing.T) {
	s := testDedicatedDBStore(t)
	ctx := context.Background()
	for i := 0; i <= MaxListedComplaints; i++ {
		if err := s.AddComplaint(ctx, fmt.Sprintf("list-cap-reporter-%d", i), "list-cap-target", "cap"); err != nil {
			t.Fatalf("AddComplaint %d: %v", i, err)
		}
	}
	complaints, err := s.ListComplaints(ctx)
	if err != nil || len(complaints) != MaxListedComplaints {
		t.Fatalf("listed %d complaints, want %d: %v", len(complaints), MaxListedComplaints, err)
	}
	if first, last := complaints[0], complaints[len(complaints)-1]; first.Reporter != "list-cap-reporter-1" || last.Reporter != fmt.Sprintf("list-cap-reporter-%d", MaxListedComplaints) {
		t.Fatalf("list is not the newest rows, oldest first: %q .. %q", first.Reporter, last.Reporter)
	}
}

func TestComplaintLimitIsAtomicAcrossConcurrentCallsDedicatedDB(t *testing.T) {
	s := testDedicatedDBStore(t)
	ctx := context.Background()
	reporter := fmt.Sprintf("complaint-concurrent-%d", time.Now().UnixNano())
	t.Cleanup(func() {
		if _, err := s.DB().ExecContext(context.Background(), `DELETE FROM complaints WHERE reporter = $1`, reporter); err != nil {
			t.Errorf("cleaning concurrent complaints: %v", err)
		}
	})

	const attempts = MaxOpenComplaints * 3
	start := make(chan struct{})
	errs := make(chan error, attempts)
	var wg sync.WaitGroup
	for i := 0; i < attempts; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			<-start
			errs <- s.AddComplaint(ctx, reporter, fmt.Sprintf("%s-target-%d", reporter, i), "concurrent limit")
		}(i)
	}
	close(start)
	wg.Wait()
	close(errs)

	accepted, limited := 0, 0
	for err := range errs {
		switch {
		case err == nil:
			accepted++
		case errors.Is(err, ErrComplaintLimit):
			limited++
		default:
			t.Fatalf("concurrent AddComplaint: %v", err)
		}
	}
	if accepted != MaxOpenComplaints || limited != attempts-MaxOpenComplaints {
		t.Fatalf("concurrent complaint results accepted=%d limited=%d, want %d/%d", accepted, limited, MaxOpenComplaints, attempts-MaxOpenComplaints)
	}
	var persisted int
	if err := s.DB().QueryRowContext(ctx, `SELECT COUNT(*) FROM complaints WHERE reporter = $1`, reporter).Scan(&persisted); err != nil {
		t.Fatalf("count persisted concurrent complaints: %v", err)
	}
	if persisted != MaxOpenComplaints {
		t.Fatalf("persisted concurrent complaints = %d, want %d", persisted, MaxOpenComplaints)
	}
}
