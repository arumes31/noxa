//go:build ignore

// Drives internal/mediacc/gcc through its exported SendSideBWE API using a
// deterministic virtual clock and pacer, printing one tab-separated line per
// operation. rust/tools/golden.sh compares the output with golden.txt next to
// this file, and rust/crates/noxa-mediacc-gcc/tests/golden.rs repeats every
// line.
//
// Run from the repository root:
//
//	go run rust/golden/mediacc-gcc/gen.go
package main

import (
	"fmt"
	"math"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/pion/interceptor"
	"github.com/pion/logging"
	"github.com/pion/rtcp"
	"github.com/pion/rtp"
	"noxa/internal/mediacc/gcc"
	"noxa/internal/mediacc/ntp"
)

const transportCCURI = "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01"

// virtualTimer implements gcc.Timer on top of virtualClock.
type virtualTimer struct {
	clock    *virtualClock
	deadline time.Time
	fn       func()
	stopped  bool
	fired    bool
}

func (t *virtualTimer) Stop() bool {
	t.clock.mu.Lock()
	defer t.clock.mu.Unlock()
	if t.stopped || t.fired {
		return false
	}
	t.stopped = true
	return true
}

type virtualClock struct {
	mu     sync.Mutex
	cur    time.Time
	timers []*virtualTimer
}

func newVirtualClock(start time.Time) *virtualClock {
	return &virtualClock{cur: start}
}

func (c *virtualClock) now() time.Time {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.cur
}

func (c *virtualClock) afterFunc(d time.Duration, f func()) gcc.Timer {
	c.mu.Lock()
	defer c.mu.Unlock()
	t := &virtualTimer{
		clock:    c,
		deadline: c.cur.Add(d),
		fn:       f,
	}
	c.timers = append(c.timers, t)
	return t
}

func (c *virtualClock) advance(d time.Duration) int {
	c.mu.Lock()
	target := c.cur.Add(d)
	fired := 0
	for {
		var next *virtualTimer
		nextIdx := -1
		for i, t := range c.timers {
			if t.stopped || t.fired {
				continue
			}
			if !t.deadline.After(target) && (next == nil || t.deadline.Before(next.deadline)) {
				next = t
				nextIdx = i
			}
		}
		if next == nil {
			c.cur = target
			c.mu.Unlock()
			return fired
		}
		c.cur = next.deadline
		next.fired = true
		c.timers = append(c.timers[:nextIdx], c.timers[nextIdx+1:]...)
		fn := next.fn
		c.mu.Unlock()
		fn()
		fired++
		c.mu.Lock()
	}
}

type recordingPacer struct {
	mu       sync.Mutex
	writers  map[uint32]interceptor.RTPWriter
	lastRate int
	closed   bool
}

func newRecordingPacer(initial int) *recordingPacer {
	return &recordingPacer{
		writers:  make(map[uint32]interceptor.RTPWriter),
		lastRate: initial,
	}
}

func (p *recordingPacer) AddStream(ssrc uint32, w interceptor.RTPWriter) {
	p.mu.Lock()
	defer p.mu.Unlock()
	p.writers[ssrc] = w
}

func (p *recordingPacer) SetTargetBitrate(rate int) {
	p.mu.Lock()
	defer p.mu.Unlock()
	p.lastRate = rate
}

func (p *recordingPacer) rate() int {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.lastRate
}

func (p *recordingPacer) Write(header *rtp.Header, payload []byte, attributes interceptor.Attributes) (int, error) {
	p.mu.Lock()
	w := p.writers[header.SSRC]
	p.mu.Unlock()
	return w.Write(header, payload, attributes)
}

func (p *recordingPacer) Close() error {
	p.mu.Lock()
	defer p.mu.Unlock()
	p.closed = true
	return nil
}

type silentLoggerFactory struct{}

type silentLogger struct{}

func (silentLogger) Trace(string)                  {}
func (silentLogger) Tracef(string, ...interface{}) {}
func (silentLogger) Debug(string)                  {}
func (silentLogger) Debugf(string, ...interface{}) {}
func (silentLogger) Info(string)                   {}
func (silentLogger) Infof(string, ...interface{})  {}
func (silentLogger) Warn(string)                   {}
func (silentLogger) Warnf(string, ...interface{})  {}
func (silentLogger) Error(string)                  {}
func (silentLogger) Errorf(string, ...interface{}) {}

func (silentLoggerFactory) NewLogger(string) logging.LeveledLogger { return silentLogger{} }

type harness struct {
	clock   *virtualClock
	pacer   *recordingPacer
	bwe     *gcc.SendSideBWE
	writer  interceptor.RTPWriter
	useTWCC bool
}

func formatStats(bwe *gcc.SendSideBWE) string {
	st := bwe.GetStats()
	lossTarget := st["lossTargetBitrate"].(int)
	avgLoss := st["averageLoss"].(float64)
	if math.Abs(avgLoss) < 1e-12 {
		avgLoss = 0
	}
	delayTarget := st["delayTargetBitrate"].(int)
	delayMeas := st["delayMeasurement"].(float64)
	delayEst := st["delayEstimate"].(float64)
	delayThresh := st["delayThreshold"].(float64)
	usage := st["usage"].(string)
	state := st["state"].(string)
	return fmt.Sprintf("%d|%.9f|%d|%.3f|%.3f|%.3f|%s|%s",
		lossTarget, avgLoss, delayTarget, delayMeas, delayEst, delayThresh, usage, state)
}

func newHarness(initial, minRate, maxRate int, startSec int64, useTWCC bool) *harness {
	clock := newVirtualClock(time.Unix(startSec, 0))
	pacer := newRecordingPacer(initial)
	bwe, err := gcc.NewSendSideBWE(
		gcc.SendSideBWEInitialBitrate(initial),
		gcc.SendSideBWEMinBitrate(minRate),
		gcc.SendSideBWEMaxBitrate(maxRate),
		gcc.SendSideBWEPacer(pacer),
		gcc.SendSideBWEClock(clock.now, clock.afterFunc),
		gcc.WithLoggerFactory(silentLoggerFactory{}),
	)
	if err != nil {
		panic(err)
	}
	info := &interceptor.StreamInfo{SSRC: 1}
	if useTWCC {
		info.RTPHeaderExtensions = []interceptor.RTPHeaderExtension{{URI: transportCCURI, ID: 1}}
	}
	writer := bwe.AddStream(info, interceptor.RTPWriterFunc(func(header *rtp.Header, payload []byte, _ interceptor.Attributes) (int, error) {
		return header.MarshalSize() + len(payload), nil
	}))
	twccFlag := 0
	if useTWCC {
		twccFlag = 1
	}
	fmt.Printf("new\t%d\t%d\t%d\t%d\t%d\t=>\t%d\t%s\n",
		initial, minRate, maxRate, startSec, twccFlag, bwe.GetTargetBitrate(), formatStats(bwe))
	return &harness{clock: clock, pacer: pacer, bwe: bwe, writer: writer, useTWCC: useTWCC}
}

func (h *harness) advance(ms int64) {
	fired := h.clock.advance(time.Duration(ms) * time.Millisecond)
	fmt.Printf("advance\t%d\t=>\t%d\t%d\t%d\n", ms, h.bwe.GetTargetBitrate(), h.pacer.rate(), fired)
}

func (h *harness) sendPacket(seq uint16, size int) {
	hdr := &rtp.Header{
		Version:        2,
		SSRC:           1,
		SequenceNumber: seq,
	}
	if h.useTWCC {
		ext := rtp.TransportCCExtension{TransportSequence: seq}
		raw, err := ext.Marshal()
		if err != nil {
			panic(err)
		}
		if err := hdr.SetExtension(1, raw); err != nil {
			panic(err)
		}
	}
	payload := make([]byte, size)
	if _, err := h.writer.Write(hdr, payload, nil); err != nil {
		panic(err)
	}
}

func (h *harness) sendTrain(startSeq uint16, count int, size int, stepMS int64) {
	for i := 0; i < count; i++ {
		if i > 0 && stepMS != 0 {
			h.clock.advance(time.Duration(stepMS) * time.Millisecond)
		}
		h.sendPacket(startSeq+uint16(i), size)
	}
	fmt.Printf("send_train\t%d\t%d\t%d\t%d\t=>\tok\n", startSeq, count, size, stepMS)
}

func (h *harness) twcc(baseSeq uint16, refTime uint32, specs []string) {
	var symbols []uint16
	var deltas []*rtcp.RecvDelta
	for _, s := range specs {
		if s == "L" {
			symbols = append(symbols, rtcp.TypeTCCPacketNotReceived)
		} else {
			us, err := strconv.ParseInt(s, 10, 64)
			if err != nil {
				panic(err)
			}
			symbols = append(symbols, rtcp.TypeTCCPacketReceivedSmallDelta)
			deltas = append(deltas, &rtcp.RecvDelta{Delta: us})
		}
	}
	fb := &rtcp.TransportLayerCC{
		BaseSequenceNumber: baseSeq,
		PacketStatusCount:  uint16(len(specs)),
		ReferenceTime:      refTime,
		PacketChunks:       []rtcp.PacketStatusChunk{&rtcp.StatusVectorChunk{SymbolList: symbols}},
		RecvDeltas:         deltas,
	}
	err := h.bwe.WriteRTCP([]rtcp.Packet{fb}, nil)
	specStr := strings.Join(specs, ",")
	if err != nil {
		fmt.Printf("twcc\t%d\t%d\t%s\t=>\terror\t%s\n", baseSeq, refTime, specStr, err.Error())
		return
	}
	fmt.Printf("twcc\t%d\t%d\t%s\t=>\tok\t%d\t%d\t%s\n",
		baseSeq, refTime, specStr, h.bwe.GetTargetBitrate(), h.pacer.rate(), formatStats(h.bwe))
}

func (h *harness) twccInvalid(baseSeq uint16, count uint16) {
	fb := &rtcp.TransportLayerCC{
		BaseSequenceNumber: baseSeq,
		PacketStatusCount:  count,
		ReferenceTime:      1,
		PacketChunks:       []rtcp.PacketStatusChunk{},
	}
	err := h.bwe.WriteRTCP([]rtcp.Packet{fb}, nil)
	if err == nil {
		panic("expected invalid twcc error")
	}
	fmt.Printf("twcc_invalid\t%d\t%d\t=>\terror\t%s\n", baseSeq, count, err.Error())
}

func (h *harness) rfc8888(reportTS uint32, beginSeq uint16, specs []string) {
	metrics := make([]rtcp.CCFeedbackMetricBlock, len(specs))
	for i, s := range specs {
		if s == "L" {
			metrics[i] = rtcp.CCFeedbackMetricBlock{Received: false}
		} else {
			parts := strings.Split(s, ":")
			off, err := strconv.ParseUint(parts[0], 10, 16)
			if err != nil {
				panic(err)
			}
			ecn, err := strconv.ParseUint(parts[1], 10, 8)
			if err != nil {
				panic(err)
			}
			metrics[i] = rtcp.CCFeedbackMetricBlock{
				Received:          true,
				ArrivalTimeOffset: uint16(off),
				ECN:               rtcp.ECN(ecn),
			}
		}
	}
	fb := &rtcp.CCFeedbackReport{
		ReportTimestamp: reportTS,
		ReportBlocks: []rtcp.CCFeedbackReportBlock{{
			MediaSSRC:     1,
			BeginSequence: beginSeq,
			MetricBlocks:  metrics,
		}},
	}
	err := h.bwe.WriteRTCP([]rtcp.Packet{fb}, nil)
	specStr := strings.Join(specs, ",")
	if err != nil {
		fmt.Printf("rfc8888\t%d\t%d\t%s\t=>\terror\t%s\n", reportTS, beginSeq, specStr, err.Error())
		return
	}
	fmt.Printf("rfc8888\t%d\t%d\t%s\t=>\tok\t%d\t%d\t%s\n",
		reportTS, beginSeq, specStr, h.bwe.GetTargetBitrate(), h.pacer.rate(), formatStats(h.bwe))
}

func (h *harness) otherRTCP() {
	if err := h.bwe.WriteRTCP([]rtcp.Packet{&rtcp.ReceiverReport{}}, nil); err != nil {
		panic(err)
	}
	fmt.Printf("other_rtcp\t=>\tok\t%d\t%s\n", h.bwe.GetTargetBitrate(), formatStats(h.bwe))
}

func (h *harness) probe(demand int) {
	ok := h.bwe.StartVideoProbe(demand)
	fmt.Printf("probe\t%d\t=>\t%v\t%d\t%d\n", demand, ok, h.bwe.GetTargetBitrate(), h.pacer.rate())
}

func (h *harness) closeAll() {
	if err := h.bwe.Close(); err != nil {
		panic(err)
	}
	// Second close must also succeed.
	if err := h.bwe.Close(); err != nil {
		panic(err)
	}
	fmt.Printf("close\t=>\tok\t%d\t%d\n", h.bwe.GetTargetBitrate(), h.pacer.rate())
	err := h.bwe.WriteRTCP([]rtcp.Packet{&rtcp.TransportLayerCC{}}, nil)
	if err == nil {
		panic("expected closed error")
	}
	fmt.Printf("close_twcc\t=>\terror\t%s\n", err.Error())
	fmt.Printf("close_probe\t5000000\t=>\t%v\n", h.bwe.StartVideoProbe(5_000_000))
}

// twccFromArrivals builds TWCC reference time and deltas from arrival offsets in microseconds.
func twccFromArrivals(arrivalsUS []int64) (uint32, []string) {
	// Find first non-negative arrival to anchor refTime (in 64ms = 64000us units).
	var first int64 = -1
	for _, a := range arrivalsUS {
		if a >= 0 {
			first = a
			break
		}
	}
	if first < 0 {
		specs := make([]string, len(arrivalsUS))
		for i := range specs {
			specs[i] = "L"
		}
		return 1, specs
	}
	refUnits := uint32(first / 64_000)
	cur := int64(refUnits) * 64_000
	specs := make([]string, len(arrivalsUS))
	for i, a := range arrivalsUS {
		if a < 0 {
			specs[i] = "L"
			continue
		}
		delta := a - cur
		cur = a
		specs[i] = strconv.FormatInt(delta, 10)
	}
	return refUnits, specs
}

func main() {
	// -------------------------------------------------------------------------
	// Scenario 1: Clean steady stream -> AIMD multiplicative growth + usage floor
	// -------------------------------------------------------------------------
	{
		h := newHarness(200_000, 5_000, 10_000_000, 1000, true)
		h.otherRTCP()
		h.twccInvalid(0, 5)
		seq := uint16(0)
		var arrivalUS int64 = 1_000_000 // 1s receiver clock base
		for round := 0; round < 12; round++ {
			const n = 10
			h.sendTrain(seq, n, 1200, 10)
			h.advance(40) // 40ms RTT
			arrivals := make([]int64, n)
			for i := 0; i < n; i++ {
				arrivals[i] = arrivalUS + int64(i)*10_000
			}
			ref, specs := twccFromArrivals(arrivals)
			h.twcc(seq, ref, specs)
			seq += n
			arrivalUS += n*10_000 + 40_000
			h.advance(10)
		}
		h.closeAll()
	}

	// -------------------------------------------------------------------------
	// Scenario 2: Congestion -> overuse -> decrease -> underuse/hold ->
	//             additive increase near last decrease rate -> recovery
	// -------------------------------------------------------------------------
	{
		h := newHarness(2_000_000, 50_000, 20_000_000, 2000, true)
		seq := uint16(0)
		tStart := h.clock.now()
		var queueUS int64 = 0
		const baseDelayUS int64 = 1_000_000

		sendAndReport := func(n int, size int, stepMS int64, queueDeltaUS int64, rttMS int64) {
			arrivals := make([]int64, n)
			for i := 0; i < n; i++ {
				if i > 0 && stepMS != 0 {
					h.clock.advance(time.Duration(stepMS) * time.Millisecond)
				}
				depUS := h.clock.now().Sub(tStart).Microseconds()
				h.sendPacket(seq+uint16(i), size)
				queueUS += queueDeltaUS
				if queueUS < 0 {
					queueUS = 0
				}
				arrivals[i] = baseDelayUS + depUS + queueUS
			}
			fmt.Printf("send_train\t%d\t%d\t%d\t%d\t=>\tok\n", seq, n, size, stepMS)
			h.advance(rttMS)
			ref, specs := twccFromArrivals(arrivals)
			h.twcc(seq, ref, specs)
			seq += uint16(n)
			h.advance(stepMS)
		}

		// Phase A: 2 clean batches (30 packets = 30 groups, fills 20-group trendline)
		sendAndReport(15, 1200, 10, 0, 40)
		sendAndReport(15, 1200, 10, 0, 40)

		// Phase B: Growing queue (+5ms per 10ms packet) -> overuse & AIMD decrease
		for range 4 {
			sendAndReport(15, 1200, 10, 5_000, 100)
		}

		// Phase C: Draining queue (-5ms per 10ms packet) -> underuse -> hold
		for range 3 {
			sendAndReport(15, 1200, 10, -5_000, 40)
		}

		// Phase D: Steady clean stream near decrease rate -> additive increase then recovery
		for range 8 {
			sendAndReport(15, 1200, 10, 0, 40)
		}
		h.closeAll()
	}

	// -------------------------------------------------------------------------
	// Scenario 3: Burst grouping, out-of-order arrival, and trendline slope cap
	//             after a drained delay spike
	// -------------------------------------------------------------------------
	{
		h := newHarness(1_500_000, 5_000, 20_000_000, 3000, true)
		seq := uint16(0)
		var arrivalUS int64 = 5_000_000

		// Warm up with 4ms bursts (2 packets per group: 0ms and 4ms)
		for round := 0; round < 5; round++ {
			const n = 12
			h.sendTrain(seq, n, 1200, 4)
			h.advance(30)
			arrivals := make([]int64, n)
			for i := 0; i < n; i++ {
				arrivals[i] = arrivalUS + int64(i)*4_000
			}
			// Inject an out-of-order arrival at index 5 in round 1
			if round == 1 {
				arrivals[5] = arrivals[4] - 2_000
			}
			ref, specs := twccFromArrivals(arrivals)
			h.twcc(seq, ref, specs)
			seq += n
			arrivalUS += n*4_000 + 30_000
			h.advance(10)
		}

		// Sudden +100ms delay spike followed by -20ms x 5 drain (slope cap test)
		h.sendTrain(seq, 10, 1200, 20)
		h.advance(40)
		arrivals := make([]int64, 10)
		spikeOffsets := []int64{0, 100_000, 80_000, 60_000, 40_000, 20_000, 0, 0, 0, 0}
		for i := 0; i < 10; i++ {
			arrivals[i] = arrivalUS + int64(i)*20_000 + spikeOffsets[i]
		}
		ref, specs := twccFromArrivals(arrivals)
		h.twcc(seq, ref, specs)
		h.closeAll()
	}

	// -------------------------------------------------------------------------
	// Scenario 4: 2-second feedback timeout reset + loss-only feedback ignored
	// -------------------------------------------------------------------------
	{
		h := newHarness(1_500_000, 5_000, 50_000_000, 4000, true)
		h.sendTrain(0, 30, 1200, 20)
		h.advance(50)
		arrivals := make([]int64, 30)
		for i := 0; i < 30; i++ {
			arrivals[i] = 1_000_000 + int64(i)*20_000
		}
		ref, specs := twccFromArrivals(arrivals)
		h.twcc(0, ref, specs)

		// Advance 5 seconds, send loss-only feedback (must NOT reset timeout)
		h.advance(5000)
		h.sendTrain(30, 2, 1200, 20)
		h.twcc(30, 1, []string{"L", "L"})

		// Advance 1 more second, resume with 5s higher receiver offset -> reset timing!
		h.advance(1000)
		h.sendTrain(32, 6, 1200, 20)
		h.advance(50)
		resumed := make([]int64, 6)
		for i := 0; i < 6; i++ {
			resumed[i] = 10_000_000 + int64(i)*20_000
		}
		ref, specs = twccFromArrivals(resumed)
		h.twcc(32, ref, specs)

		// Now inject genuine congestion after reset -> must detect overuse
		h.advance(100)
		h.sendTrain(38, 30, 1200, 20)
		h.advance(100)
		cong := make([]int64, 30)
		for i := 0; i < 30; i++ {
			cong[i] = 10_500_000 + int64(i)*25_000
		}
		ref, specs = twccFromArrivals(cong)
		h.twcc(38, ref, specs)
		h.closeAll()
	}

	// -------------------------------------------------------------------------
	// Scenario 5: Loss-based BWE regimes (<2%, 5% hold, 20% decrease, 50%
	//             decrease, recovery) + loss-limited delay overuse guard
	// -------------------------------------------------------------------------
	{
		h := newHarness(1_000_000, 50_000, 20_000_000, 5000, true)
		seq := uint16(0)
		var arrivalUS int64 = 1_000_000

		sendLossRound := func(n int, lostEvery int, queueStepUS int64) {
			h.sendTrain(seq, n, 1200, 10)
			h.advance(250)
			arrivals := make([]int64, n)
			for i := 0; i < n; i++ {
				if lostEvery > 0 && i%lostEvery == 0 {
					arrivals[i] = -1
				} else {
					arrivals[i] = arrivalUS + int64(i)*(10_000+queueStepUS)
				}
			}
			ref, specs := twccFromArrivals(arrivals)
			h.twcc(seq, ref, specs)
			seq += uint16(n)
			arrivalUS += int64(n)*(10_000+queueStepUS) + 250_000
		}

		// Zero loss -> increases
		sendLossRound(20, 0, 0)
		sendLossRound(20, 0, 0)
		// 5% loss (1 in 20) -> hold
		sendLossRound(20, 20, 0)
		sendLossRound(20, 20, 0)
		// 25% loss (1 in 4) -> decreases
		sendLossRound(20, 4, 0)
		sendLossRound(20, 4, 0)
		// 50% loss (1 in 2) + queue growth -> loss-limited delay overuse
		sendLossRound(20, 2, 5_000)
		sendLossRound(20, 2, 5_000)
		// Recovery to 0% loss
		for range 4 {
			sendLossRound(20, 0, 0)
		}
		h.closeAll()
	}

	// -------------------------------------------------------------------------
	// Scenario 6: Usage floor overshoot backoff & 30s reset
	// -------------------------------------------------------------------------
	{
		h := newHarness(1_000_000, 50_000, 20_000_000, 6000, true)
		seq := uint16(0)
		tStart := h.clock.now()
		var queueUS int64 = 0
		const baseDelayUS int64 = 1_000_000

		sendCycle := func(n int, size int, stepMS int64, queueDeltaUS int64) {
			arrivals := make([]int64, n)
			for i := 0; i < n; i++ {
				if i > 0 && stepMS != 0 {
					h.clock.advance(time.Duration(stepMS) * time.Millisecond)
				}
				depUS := h.clock.now().Sub(tStart).Microseconds()
				h.sendPacket(seq+uint16(i), size)
				queueUS += queueDeltaUS
				arrivals[i] = baseDelayUS + depUS + queueUS
			}
			fmt.Printf("send_train\t%d\t%d\t%d\t%d\t=>\tok\n", seq, n, size, stepMS)
			h.advance(30)
			ref, specs := twccFromArrivals(arrivals)
			h.twcc(seq, ref, specs)
			seq += uint16(n)
			h.advance(stepMS)
		}

		// Warm up + trigger usage floor raise (>1.8 Mbps delivered on clean path)
		sendCycle(30, 1400, 6, 0)
		sendCycle(30, 1400, 6, 0)
		// Immediately follow with growing delay -> overuse within 3s overshoot window
		for range 3 {
			sendCycle(20, 1400, 8, 5_000)
		}
		// Recover briefly (< 2s holdoff after first overshoot)
		h.advance(1100)
		sendCycle(30, 1400, 6, 0)
		sendCycle(30, 1400, 6, 0)
		// Wait >30s clean period to reset usage floor holdoff
		h.advance(32_000)
		sendCycle(30, 1400, 6, 0)
		sendCycle(30, 1400, 6, 0)
		h.closeAll()
	}

	// -------------------------------------------------------------------------
	// Scenario 7: RFC 8888 (CCFeedbackReport) end-to-end feedback path
	// -------------------------------------------------------------------------
	{
		h := newHarness(500_000, 50_000, 10_000_000, 1_700_000_000, false)
		seq := uint16(100)
		for round := 0; round < 5; round++ {
			const n = 10
			h.sendTrain(seq, n, 1200, 15)
			h.advance(40)
			reportTime := h.clock.now().Add(-15 * time.Millisecond)
			reportTS := ntp.ToNTP32(reportTime)
			specs := make([]string, n)
			for i := 0; i < n; i++ {
				if round == 3 && i%3 == 0 {
					specs[i] = "L"
					continue
				}
				// Packets arrived (n-1-i)*15ms before reportTime (offset in 1/1024 s)
				offMS := (n - 1 - i) * 15
				offTicks := uint16(offMS * 1024 / 1000)
				ecn := uint8(i % 4)
				specs[i] = fmt.Sprintf("%d:%d", offTicks, ecn)
			}
			h.rfc8888(reportTS, seq, specs)
			seq += n
			h.advance(50)
		}
		h.closeAll()
	}

	// -------------------------------------------------------------------------
	// Scenario 8: Video startup probe lifecycles
	// -------------------------------------------------------------------------
	// 8a: Low demand consumes one-shot attempt
	{
		h := newHarness(2_000_000, 5_000, 12_000_000, 8000, true)
		h.probe(1_000_000)
		h.probe(8_000_000)
		h.closeAll()
	}
	// 8b: Probe starts (clamped to maxBitrate) and expires back to base without feedback
	{
		h := newHarness(2_000_000, 5_000, 12_000_000, 8100, true)
		h.probe(50_000_000)
		h.probe(9_000_000)
		h.advance(500)
		h.advance(600)
		h.probe(10_000_000)
		h.closeAll()
	}
	// 8c: Probe promotes to confirmed measured throughput (> base)
	{
		h := newHarness(2_000_000, 5_000, 12_000_000, 8200, true)
		h.probe(10_000_000)
		h.advance(200)
		// Send 201 packets over 400ms (2ms apart, 1200 payload + 16 header = 1216B => ~4.86 Mbps)
		h.sendTrain(0, 201, 1200, 2)
		h.advance(20)
		arrivals := make([]int64, 201)
		for i := 0; i < 201; i++ {
			arrivals[i] = 1_000_000 + int64(i)*2_000
		}
		ref, specs := twccFromArrivals(arrivals)
		h.twcc(0, ref, specs)
		// Duplicate feedback must not inflate confirmed rate
		h.advance(50)
		h.twcc(0, ref, specs)
		// Advance past 1s lifetime -> timer promotes to confirmed rate (~4.86 Mbps)
		h.advance(400)
		h.closeAll()
	}
	// 8d: Probe with compressed arrival burst fails to promote -> returns to base
	{
		h := newHarness(2_000_000, 5_000, 12_000_000, 8300, true)
		h.probe(10_000_000)
		h.advance(10)
		h.sendTrain(0, 41, 1200, 10)
		h.advance(20)
		arrivals := make([]int64, 41)
		for i := 0; i < 41; i++ {
			arrivals[i] = 1_000_000 + int64(i)*500 // 20ms total receive span < 200ms
		}
		ref, specs := twccFromArrivals(arrivals)
		h.twcc(0, ref, specs)
		h.advance(600)
		h.closeAll()
	}
	// 8e: Probe aborts immediately on >10% loss RTCP feedback
	{
		h := newHarness(2_000_000, 5_000, 12_000_000, 8400, true)
		h.probe(8_000_000)
		h.advance(10)
		h.sendTrain(0, 5, 1000, 10)
		h.advance(20)
		h.twcc(0, 1, []string{"L", "L", "L", "0", "10000"})
		// Advancing past lifetime does nothing because probe already ended
		h.advance(1000)
		h.closeAll()
	}
	// 8f: Probe aborts on delay decrease
	{
		h := newHarness(2_000_000, 5_000, 12_000_000, 8500, true)
		h.probe(8_000_000)
		h.advance(10)
		h.sendTrain(0, 35, 1200, 10)
		h.advance(30)
		arrivals := make([]int64, 35)
		for i := 0; i < 35; i++ {
			arrivals[i] = 1_000_000 + int64(i)*15_000
		}
		ref, specs := twccFromArrivals(arrivals)
		h.twcc(0, ref, specs)
		// Second congested batch triggers stateDecrease -> aborts probe
		h.advance(30)
		h.sendTrain(35, 25, 1200, 10)
		h.advance(30)
		arrivals2 := make([]int64, 25)
		for i := 0; i < 25; i++ {
			arrivals2[i] = 1_600_000 + int64(i)*15_000
		}
		ref2, specs2 := twccFromArrivals(arrivals2)
		h.twcc(35, ref2, specs2)
		h.advance(1000)
		h.closeAll()
	}
}
