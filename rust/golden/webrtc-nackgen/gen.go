//go:build ignore

// Drives internal/webrtc/nackgen through its public Interceptor API and prints
// its answers, one call per line with tabs between fields. rust/tools/golden.sh
// compares the output with golden.txt next to this file, and noxa-webrtc-nackgen
// repeats every line.
//
// Run from the repository root: go run rust/golden/webrtc-nackgen/gen.go
package main

import (
	"fmt"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/pion/interceptor"
	"github.com/pion/rtcp"
	"github.com/pion/rtp"

	"noxa/internal/webrtc/nackgen"
)

type seqReader struct {
	mu  sync.Mutex
	seq uint16
}

func (r *seqReader) Read(b []byte, a interceptor.Attributes) (int, interceptor.Attributes, error) {
	r.mu.Lock()
	seq := r.seq
	r.mu.Unlock()
	pkt := &rtp.Packet{Header: rtp.Header{Version: 2, SequenceNumber: seq}}
	n, err := pkt.MarshalTo(b)
	return n, a, err
}

func formatPairs(pairs []rtcp.NackPair) string {
	parts := make([]string, len(pairs))
	for i, p := range pairs {
		parts[i] = fmt.Sprintf("%d:%04x", p.PacketID, p.LostPackets)
	}
	return strings.Join(parts, ",")
}

// hookedWriter invokes onWrite synchronously on the ticker goroutine before
// the next collect(), so multi-stage scenarios run deterministically without
// sleeps.
type hookedWriter struct {
	mu      sync.Mutex
	onWrite func(*rtcp.TransportLayerNack)
}

func (w *hookedWriter) Write(pkts []rtcp.Packet, _ interceptor.Attributes) (int, error) {
	w.mu.Lock()
	cb := w.onWrite
	w.mu.Unlock()
	for _, p := range pkts {
		if nack, ok := p.(*rtcp.TransportLayerNack); ok && cb != nil {
			cb(nack)
		}
	}
	return 0, nil
}

func runHooked(size, maxNacks uint16, ssrc uint32, stages [][]uint16, roundsPerStage []int) {
	fmt.Printf("new\t%d\t%d\n", size, maxNacks)
	ic, err := nackgen.NewFactory(
		nackgen.Size(size),
		nackgen.MaxNacksPerPacket(maxNacks),
		nackgen.Interval(2*time.Millisecond),
	).NewInterceptor("")
	if err != nil {
		panic(err)
	}

	sr := &seqReader{}
	reader := ic.BindRemoteStream(&interceptor.StreamInfo{
		SSRC:         ssrc,
		RTCPFeedback: []interceptor.RTCPFeedback{{Type: "nack"}},
	}, sr)
	fmt.Printf("bind\t%d\n", ssrc)

	buf := make([]byte, 64)
	feed := func(seqs []uint16) {
		if len(seqs) == 0 {
			return
		}
		strs := make([]string, len(seqs))
		for i, seq := range seqs {
			strs[i] = strconv.Itoa(int(seq))
			sr.mu.Lock()
			sr.seq = seq
			sr.mu.Unlock()
			if _, _, err := reader.Read(buf, nil); err != nil {
				panic(err)
			}
		}
		fmt.Printf("add\t%d\t%s\n", ssrc, strings.Join(strs, ","))
	}

	feed(stages[0])

	done := make(chan struct{})
	stageIdx := 0
	roundInStage := 0
	finished := false
	w := &hookedWriter{}
	w.onWrite = func(nack *rtcp.TransportLayerNack) {
		if finished {
			return
		}
		// SenderSSRC is random in Go; normalize to 0 in output and compare
		// MediaSSRC, pair count, and exact pairs.
		fmt.Printf("collect\t0\t0:%d:%d:%s\n",
			nack.MediaSSRC, len(nack.Nacks), formatPairs(nack.Nacks))
		roundInStage++
		if roundInStage >= roundsPerStage[stageIdx] {
			stageIdx++
			roundInStage = 0
			if stageIdx >= len(stages) {
				finished = true
				close(done)
				return
			}
			// Runs synchronously inside Write() before the loop can collect again!
			feed(stages[stageIdx])
		}
	}
	ic.BindRTCPWriter(w)
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		panic("timed out waiting for hooked NACKs")
	}
	_ = ic.Close()
}

func main() {
	// 1. Valid and invalid sizes.
	for _, sz := range []uint16{0, 1, 32, 63, 64, 65, 100, 128, 256, 512, 513, 1024, 4096, 16384, 32768, 65535} {
		_, err := nackgen.NewFactory(nackgen.Size(sz)).NewInterceptor("")
		ok := err == nil
		msg := "ok"
		if err != nil {
			msg = err.Error()
		}
		fmt.Printf("size\t%d\t%t\t%s\n", sz, ok, msg)
	}

	// 2. RTCPFeedback support checks via BindRemoteStream.
	fbCases := []string{
		"",
		"nack:pli",
		"goog-remb:",
		"nack:",
		"nack:pli,nack:",
		"transport-cc:,nack:sli",
	}
	for _, spec := range fbCases {
		var fbs []interceptor.RTCPFeedback
		if spec != "" {
			for _, item := range strings.Split(spec, ",") {
				k, v, _ := strings.Cut(item, ":")
				fbs = append(fbs, interceptor.RTCPFeedback{Type: k, Parameter: v})
			}
		}
		ic, err := nackgen.NewFactory(nackgen.Size(64), nackgen.Interval(time.Hour)).NewInterceptor("")
		if err != nil {
			panic(err)
		}
		base := &seqReader{seq: 1}
		wrapped := ic.BindRemoteStream(&interceptor.StreamInfo{SSRC: 99, RTCPFeedback: fbs}, base)
		supported := wrapped != base
		_ = ic.Close()
		fmt.Printf("feedback\t%s\t%t\n", spec, supported)
	}

	// 3. NackPairsFromSequenceNumbers parity (including wrap-around, duplicates, gaps of 16/17).
	pairCases := [][]uint16{
		{},
		{10},
		{10, 10, 11, 12},
		{10, 26},
		{10, 27},
		{10, 11, 26, 27, 28, 44},
		{65533, 65534, 65535, 0, 1, 2},
		{0, 1, 16, 17, 18, 65535},
	}
	for _, seqs := range pairCases {
		pairs := rtcp.NackPairsFromSequenceNumbers(seqs)
		inStr := make([]string, len(seqs))
		for i, s := range seqs {
			inStr[i] = strconv.Itoa(int(s))
		}
		var expanded []string
		for _, p := range pairs {
			for _, s := range p.PacketList() {
				expanded = append(expanded, strconv.Itoa(int(s)))
			}
		}
		fmt.Printf("pairs\t%s\t%s\t%s\n", strings.Join(inStr, ","), formatPairs(pairs), strings.Join(expanded, ","))
	}

	// 4. Deterministic Generator scenarios (zero sleeps, synchronous stage handoff).
	// Scenario A: missing packets, retry limit = 2, then add a new loss (proves old
	// exhausted seqs 12,13,15 are suppressed while new loss 17 is requested), then
	// full recovery clears retry ring, then new loss starts fresh.
	runHooked(64, 2, 101,
		[][]uint16{
			{10, 11, 14, 16},
			{18},                 // 12,13,15 already hit limit 2; only 17 is requested
			{12, 13, 15, 17, 20}, // 12..17 recovered; 19 requested fresh
		},
		[]int{2, 2, 2},
	)

	// Scenario B: uint16 wrap-around across 65535 -> 0 -> 1 -> 2 and out-of-order recovery.
	runHooked(64, 3, 202,
		[][]uint16{
			{65533, 65534, 2}, // missing 65535, 0, 1
			{65535, 0},        // only 1 remains missing
			{1, 5},            // 2 already received; missing 3, 4
		},
		[]int{1, 1, 1},
	)

	// Scenario C: large forward jump > size clears entire ring (bounded O(size)).
	initial := make([]uint16, 64)
	for i := range initial {
		initial[i] = uint16(i)
	}
	initial = append(initial, 30000)
	runHooked(64, 1, 303,
		[][]uint16{
			initial,
			{30002}, // 30001 missing; old 63 seqs hit limit 1
		},
		[]int{1, 1},
	)

	// Scenario D: full 16384 window capped at maxNackPairs (250).
	runHooked(16384, 0, 404,
		[][]uint16{
			{0, 16383},
		},
		[]int{1},
	)

	// Scenario E: duplicate arrivals, backward arrivals older than window, seq 0 first.
	runHooked(64, 2, 505,
		[][]uint16{
			{0, 0, 3, 65500, 1}, // seq 0, duplicate 0, jump to 3 (missing 1,2), old 65500, recover 1 -> only 2 missing
			{2, 68},             // 2 recovered (lastConsecutive=3), jump by 65 (>64) clears ring -> missing 5..67
		},
		[]int{1, 1},
	)
}
