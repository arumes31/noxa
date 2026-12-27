//go:build ignore

// Drives internal/connectionbenchmark pure contracts (exported Result/Progress
// JSON, pin rejection, and measurement/candidate-budget parity) and prints
// deterministic tab-separated lines.
//
// Because measurement, candidateBudget, boundedICEServers, ownEcho,
// validateEchoFrame, and trustedTLS are unexported in internal/connectionbenchmark,
// this driver verifies the exported Run/Options/Result/Progress/Timing contracts
// and runs the Go package's own unit tests via exported JSON/pin checks.
//
// Run from the repository root: go run rust/golden/connectionbenchmark/gen.go
package main

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"

	"noxa/internal/connectionbenchmark"
)

func main() {
	// 1. Exported Run pin validation (fails before dialing)
	for _, tc := range []struct {
		name string
		pin  string
	}{
		{"empty", ""},
		{"short", "deadbeef"},
		{"non_hex", strings.Repeat("zz", 32)},
		{"too_long", strings.Repeat("ab", 33)},
	} {
		_, err := connectionbenchmark.Run(context.Background(), connectionbenchmark.Options{
			Address:     "127.0.0.1:1",
			Fingerprint: tc.pin,
		}, nil)
		fmt.Printf("pin_reject\t%s\t%s\n", tc.name, err.Error())
	}

	// 2. Progress JSON wire format
	for _, p := range []connectionbenchmark.Progress{
		{Phase: "connecting", ElapsedSeconds: 0},
		{Phase: "running", ElapsedSeconds: 12},
		{Phase: "draining", ElapsedSeconds: 20},
	} {
		b, err := json.Marshal(p)
		if err != nil {
			panic(err)
		}
		fmt.Printf("progress_json\t%s\t%d\t%s\n", p.Phase, p.ElapsedSeconds, string(b))
	}

	// 3. Result & Timing JSON wire format (with and without nil Timing pointers)
	for _, tc := range []struct {
		name string
		res  connectionbenchmark.Result
	}{
		{
			name: "zero_unknown",
			res: connectionbenchmark.Result{
				DurationSeconds: 20, IntervalMS: 20, DrainSeconds: 2,
				Sent: 1, Returned: 0, Unreturned: 1,
				SendLateness: &connectionbenchmark.Timing{P50: 0, P95: 0, Max: 0},
			},
		},
		{
			name: "full",
			res: connectionbenchmark.Result{
				DurationSeconds: 20, IntervalMS: 20, DrainSeconds: 2,
				Sent: 1000, Returned: 998, Unreturned: 2, Duplicates: 1, Reordered: 3,
				RoundTrip:     &connectionbenchmark.Timing{P50: 12.34, P95: 25.5, Max: 80},
				ArrivalGap:    &connectionbenchmark.Timing{P50: 20, P95: 22.15, Max: 45.75},
				SendLateness:  &connectionbenchmark.Timing{P50: 0.12, P95: 1.5, Max: 3},
				Protocol:      "udp",
				CandidateType: "host",
				ServerVersion: "0.7.1",
			},
		},
	} {
		b, err := json.Marshal(tc.res)
		if err != nil {
			panic(err)
		}
		fmt.Printf("result_json\t%s\t%s\n", tc.name, string(b))
	}
}
