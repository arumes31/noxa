//go:build ignore

// Drives internal/traffic and prints its answers, one call per line with
// tabs between fields. rust/tools/golden.sh compares the output with
// golden.txt next to this file, and noxa-traffic repeats every line.
//
// Run from the repository root: go run rust/golden/traffic/gen.go
package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"sync"
	"time"
	"unsafe"

	"noxa/internal/traffic"
)

type memStore struct {
	mu                 sync.Mutex
	totals             map[string]traffic.Counts
	buckets            map[string]map[int64]traffic.Counts
	since              int64
	saves, loads       int
	failSave, failLoad bool
}

func newMemStore() *memStore {
	return &memStore{
		totals:  map[string]traffic.Counts{},
		buckets: map[string]map[int64]traffic.Counts{},
	}
}

func (s *memStore) SaveTrafficCheckpoint(_ context.Context, id string, start int64, total traffic.Counts, batch []traffic.Bucket) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.saves++
	s.totals[id] = total
	if s.since == 0 || start < s.since {
		s.since = start
	}
	if s.buckets[id] == nil {
		s.buckets[id] = map[int64]traffic.Counts{}
	}
	for _, b := range batch {
		s.buckets[id][b.Start] = b.Counts
	}
	if s.failSave {
		return errors.New("save down")
	}
	return nil
}

func (s *memStore) LoadTrafficHistory(_ context.Context, _ int64) (traffic.History, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.loads++
	if s.failLoad {
		return traffic.History{}, errors.New("load down")
	}
	h := traffic.History{Since: s.since}
	ids := make([]string, 0, len(s.totals))
	for id := range s.totals {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	for _, id := range ids {
		h.Total = h.Total.Add(s.totals[id])
		for start, c := range s.buckets[id] {
			h.Buckets = append(h.Buckets, traffic.Bucket{Start: start, Counts: c})
		}
	}
	return h, nil
}

// Mirror of unexported Recorder fields (only for setting the deterministic clock
// in this golden driver; layout verified by reading internal/traffic/recorder.go).
type recorderHeader struct {
	counter  *traffic.Counter
	store    traffic.Store
	instance string
	started  time.Time
	now      func() time.Time
}

func setClock(r *traffic.Recorder, now *time.Time) {
	h := (*recorderHeader)(unsafe.Pointer(r))
	if h.counter != r.Counter || len(h.instance) != 32 || h.now == nil {
		panic("traffic.Recorder struct layout changed; update recorderHeader")
	}
	h.started = *now
	h.now = func() time.Time { return *now }
}

func main() {
	// 1. Counts arithmetic + JSON encoding.
	pairs := [][2]traffic.Counts{
		{{0, 0}, {0, 0}},
		{{10, 20}, {3, 5}},
		{{3, 5}, {10, 20}},
		{{-5, 0}, {2, -3}},
		{{1 << 60, 1 << 59}, {1 << 58, 1 << 57}},
		{{1<<63 - 1, 0}, {0, 1<<63 - 1}},
	}
	for _, p := range pairs {
		add := p[0].Add(p[1])
		sub := p[0].Sub(p[1])
		raw, err := json.Marshal(p[0])
		if err != nil {
			panic(err)
		}
		fmt.Printf("counts\t%d\t%d\t%d\t%d\t%d\t%d\t%d\t%d\t%s\n",
			p[0].In, p[0].Out, p[1].In, p[1].Out, add.In, add.Out, sub.In, sub.Out, raw)
	}

	// 2. Counter operations.
	counterCases := []string{
		"",
		"in:0,out:0,in:-5,out:-1",
		"in:10,out:20,in:5,in:-3,out:1",
		"in:1000000,out:2000000,in:3",
	}
	for _, ops := range counterCases {
		c := &traffic.Counter{}
		if ops != "" {
			for _, op := range splitComma(ops) {
				var dir string
				var n int
				_, _ = fmt.Sscanf(op, "%2s:%d", &dir, &n)
				if op[:3] == "in:" {
					_, _ = fmt.Sscanf(op[3:], "%d", &n)
					c.In(n)
				} else {
					_, _ = fmt.Sscanf(op[4:], "%d", &n)
					c.Out(n)
				}
			}
		}
		s := c.Snapshot()
		fmt.Printf("counter\t%s\t%d\t%d\n", ops, s.In, s.Out)
	}

	// 3. Recorder scenarios: storage errors, recovery, idle flushes, rolling
	// windows, 31-day pruning, multi-instance lifetime totals.
	ctx := context.Background()
	var store *memStore
	var now time.Time
	var rec *traffic.Recorder

	reset := func(unix int64, failLoad bool) {
		store = newMemStore()
		store.failLoad = failLoad
		now = time.Unix(unix, 0).UTC()
		var err error
		rec, err = traffic.NewRecorder(ctx, &traffic.Counter{}, store)
		if err != nil {
			panic(err)
		}
		setClock(rec, &now)
		fmt.Printf("reset\t%d\t%t\n", unix, failLoad)
	}
	newInstance := func(unix int64) {
		now = time.Unix(unix, 0).UTC()
		var err error
		rec, err = traffic.NewRecorder(ctx, &traffic.Counter{}, store)
		if err != nil {
			panic(err)
		}
		setClock(rec, &now)
		fmt.Printf("new_instance\t%d\n", unix)
	}
	setFail := func(which string, flag bool) {
		if which == "save" {
			store.failSave = flag
		} else {
			store.failLoad = flag
		}
		fmt.Printf("fail\t%s\t%t\n", which, flag)
	}
	setTime := func(unix int64) {
		now = time.Unix(unix, 0).UTC()
		fmt.Printf("clock\t%d\n", unix)
	}
	addTraffic := func(inB, outB int) {
		rec.Counter.In(inB)
		rec.Counter.Out(outB)
		fmt.Printf("traffic\t%d\t%d\n", inB, outB)
	}
	flush := func() {
		err := rec.Flush(ctx)
		outcome := "ok"
		if err != nil {
			outcome = "err:" + err.Error()
		}
		fmt.Printf("flush\t%s\t%d\t%d\n", outcome, store.saves, store.loads)
	}
	snap := func() {
		raw, err := json.Marshal(rec.Snapshot())
		if err != nil {
			panic(err)
		}
		fmt.Printf("snapshot\t%s\n", raw)
	}

	// Scenario A: normal traffic, save failure, recovery, idle flush skip, second instance.
	base := int64(1700000100) // aligned on 300s boundary (1700000100 = 5666667 * 300)
	reset(base, false)
	snap()
	addTraffic(100, 200)
	snap()
	setFail("save", true)
	flush()
	snap()
	setFail("save", false)
	flush()
	snap()
	// Idle flushes do not call SaveTrafficCheckpoint again.
	flush()
	flush()
	addTraffic(5, 0)
	snap()
	flush()
	snap()
	newInstance(base + 600)
	addTraffic(7, 13)
	snap()
	flush()
	snap()

	// Scenario B: rolling 7d / 30d windows and 31d pruning.
	reset(base, false)
	addTraffic(10, 5)
	flush()
	snap()
	setTime(base + 6*86400 + 86399)
	snap()
	setTime(base + 7*86400 + 1)
	snap()
	setTime(base + 8*86400)
	addTraffic(20, 30)
	snap()
	setTime(base + 32*86400)
	addTraffic(40, 50)
	snap()
	flush()
	snap()

	// Scenario C: startup with failing store, then recovery.
	reset(base, true)
	addTraffic(9, 11)
	snap()
	setFail("load", false)
	flush()
	snap()

	// Scenario D: save succeeds, subsequent load fails.
	setFail("load", true)
	addTraffic(3, 4)
	flush()
	snap()
	setFail("load", false)
	flush()
	snap()
}

func splitComma(s string) []string {
	var out []string
	start := 0
	for i := 0; i <= len(s); i++ {
		if i == len(s) || s[i] == ',' {
			out = append(out, s[start:i])
			start = i + 1
		}
	}
	return out
}
