//go:build ignore

// gen prints the hand-picked inputs for the keyframe port, one life of a
// FeedbackGate per line:
//
//	go run rust/keyframe-rs/inputs/gen.go > rust/keyframe-rs/inputs/own.jsonl
package main

import (
	"fmt"
	"math"
	"strings"
)

const (
	ms     = int64(1_000_000)
	second = 1000 * ms
	limit  = 250 * ms
	// start is time.Unix(100, 0), the start of every test in gate_test.go.
	start = 100 * second
)

// step is one Allow call: the time and the backlog, both in nanoseconds.
type step struct{ now, backlog int64 }

func life(steps ...step) {
	parts := make([]string, len(steps))
	for i, s := range steps {
		parts[i] = fmt.Sprintf("{\"Now\":%d,\"Backlog\":%d}", s.now, s.backlog)
	}
	fmt.Printf("{\"fn\":\"FeedbackGate\",\"args\":[[%s]]}\n", strings.Join(parts, ","))
}

// every is a request every 200 ms from start for the given time.
func every(span, backlog int64) []step {
	var steps []step
	for at := int64(0); at <= span; at += 200 * ms {
		steps = append(steps, step{start + at, backlog})
	}
	return steps
}

func main() {
	for _, name := range []string{"BacklogLimit", "MinBackloggedInterval", "MaxBackloggedInterval"} {
		fmt.Printf("{\"fn\":\"%s\",\"args\":[]}\n", name)
	}
	life()

	// gate_test.go: receivable requests, a minute of backlog, and a backlog
	// that clears.
	life(every(19*200*ms, limit)...)
	life(every(60*second, second)...)
	life(
		step{start, second}, step{start + 500*ms, second}, step{start + 700*ms, 100 * ms},
		step{start + 3*second, second}, step{start + 4*second, second}, step{start + 5*second, second},
	)

	// One request with each backlog around the limit and at the edges of int64.
	backlogs := []int64{
		limit - 1, limit, limit + 1, 0, 1, -1, -second, second,
		math.MinInt64, math.MinInt64 + 1, math.MaxInt64 - 1, math.MaxInt64,
	}
	for _, b := range backlogs {
		life(step{start, b})
		// The same as a second request, inside and outside the first allowance.
		life(step{start, second}, step{start + second, b})
		life(step{start, second}, step{start + 2*second, b})
		life(step{start, limit}, step{start + second, b})
	}

	// The first allowance: one nanosecond before it ends, at its end, after it.
	for _, wait := range []int64{0, 1, 2*second - 1, 2 * second, 2*second + 1, 4 * second, 16 * second, -1, -2 * second} {
		life(step{start, second}, step{start + wait, second})
		// After a receivable request the allowance starts at the minimum again.
		life(step{start, limit}, step{start + wait, second})
		life(step{start, second}, step{start + 2*second, second}, step{start + 2*second + wait, limit}, step{start + 2*second + wait, second})
	}

	// Requests exactly when each allowance ends: 2, 4, 8, 16 seconds, then 16
	// again; and each of them one nanosecond early, followed by one on time.
	at := start
	exact := []step{{at, second}}
	for _, wait := range []int64{2, 4, 8, 16, 16, 16} {
		early := append(append([]step{}, exact...), step{at + wait*second - 1, second}, step{at + wait*second, second})
		life(early...)
		at += wait * second
		exact = append(exact, step{at, second})
	}
	life(exact...)
	// The doubled allowance is forgotten when the backlog clears.
	life(append(append([]step{}, exact...), step{at + 1, limit}, step{at + 2*second, second}, step{at + 2*second + 1, second}, step{at + 4*second + 1, second})...)

	// Time running backwards, the same time twice, and many deferrals.
	life(step{start, second}, step{start - second, second}, step{start - 60*second, second}, step{start, second}, step{start + 2*second, second})
	life(step{start, second}, step{start, second}, step{start, second}, step{start, limit}, step{start, second}, step{start, second})
	life(step{0, second}, step{0, second}, step{2 * second, second})
	life(step{-5 * second, second}, step{-4 * second, second}, step{-3 * second, second}, step{-1, second})

	// Times at the edges of int64: Go's Time.Sub stops at the largest and the
	// smallest duration instead of wrapping.
	edges := []int64{math.MinInt64, math.MinInt64 + 1, -1, 0, 1, math.MaxInt64 - 1, math.MaxInt64}
	for _, first := range edges {
		for _, next := range edges {
			life(step{first, second}, step{next, second}, step{next, second})
			life(step{first, limit}, step{next, second}, step{first, second})
		}
	}
}
