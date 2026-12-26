//go:build ignore

// gen prints the hand-picked inputs for the cc port, one life of a
// FeedbackAdapter per line:
//
//	go run rust/cc-rs/inputs/gen.go > rust/cc-rs/inputs/own.jsonl
//
// The types repeat the ones of testdata/cc/adapter.go. A field left out of
// the JSON is the zero value on both sides.
package main

import (
	"encoding/json"
	"fmt"
	"math"
)

type extension struct {
	ID      uint8 `json:",omitempty"`
	Payload []int `json:",omitempty"` // a []byte would be printed as base64
}

type header struct {
	SequenceNumber   uint16      `json:",omitempty"`
	SSRC             uint32      `json:",omitempty"`
	CSRC             []uint32    `json:",omitempty"`
	Extension        bool        `json:",omitempty"`
	ExtensionProfile uint16      `json:",omitempty"`
	Extensions       []extension `json:",omitempty"`
	PaddingSize      uint8       `json:",omitempty"`
}

type sent struct {
	AtSec         int64  `json:",omitempty"`
	AtNsec        int64  `json:",omitempty"`
	Header        header `json:",omitzero"`
	Size          int    `json:",omitempty"`
	AttributeKind uint8  `json:",omitempty"`
	AttributeID   uint8  `json:",omitempty"`
}

type chunk struct {
	Kind      uint8    `json:",omitempty"`
	Symbol    uint16   `json:",omitempty"`
	RunLength uint16   `json:",omitempty"`
	Symbols   []uint16 `json:",omitempty"`
}

type delta struct {
	Nil   bool  `json:",omitempty"`
	Delta int64 `json:",omitempty"`
}

type transportCC struct {
	BaseSequenceNumber uint16  `json:",omitempty"`
	PacketStatusCount  uint16  `json:",omitempty"`
	ReferenceTime      uint32  `json:",omitempty"`
	PacketChunks       []chunk `json:",omitempty"`
	RecvDeltas         []delta `json:",omitempty"`
}

type metric struct {
	Received          bool   `json:",omitempty"`
	ECN               uint8  `json:",omitempty"`
	ArrivalTimeOffset uint16 `json:",omitempty"`
}

type block struct {
	MediaSSRC     uint32   `json:",omitempty"`
	BeginSequence uint16   `json:",omitempty"`
	MetricBlocks  []metric `json:",omitempty"`
}

type report struct {
	ReportTimestamp uint32  `json:",omitempty"`
	ReportBlocks    []block `json:",omitempty"`
}

type step struct {
	Sent    []sent        `json:",omitempty"`
	TWCC    []transportCC `json:",omitempty"`
	RFC8888 []report      `json:",omitempty"`
}

const (
	// zeroSec is Go's zero time, which the tests of the unit send at, as
	// Unix seconds.
	zeroSec = -62135596800
	// The packet status symbols of a TWCC feedback.
	notReceived = 0
	small       = 1
	large       = 2
	oneByte     = 0xBEDE
	twoByte     = 0x1000
)

func life(steps ...step) {
	if steps == nil {
		steps = []step{}
	}
	args, err := json.Marshal(steps)
	if err != nil {
		panic(err)
	}
	fmt.Printf("{\"fn\":\"FeedbackAdapter\",\"args\":[%s]}\n", args)
}

// twccHeader is the header of getPacketWithTransportCCExt in the tests of
// the unit: one extension with id 1 that holds the transport sequence number.
func twccHeader(seq uint16) header {
	return header{Extension: true, ExtensionProfile: oneByte, Extensions: []extension{{1, []int{int(seq >> 8), int(seq & 0xff)}}}}
}

// twcc is a packet with a transport sequence number, sent at the zero time.
func twcc(seq uint16, size int) sent {
	return sent{AtSec: zeroSec, Header: twccHeader(seq), Size: size, AttributeKind: 1, AttributeID: 1}
}

func twccs(size int, seqs ...uint16) []sent {
	out := make([]sent, len(seqs))
	for i, seq := range seqs {
		out[i] = twcc(seq, size)
	}
	return out
}

// plain is a packet without a transport sequence number.
func plain(ssrc uint32, seq uint16, size int, atSec int64) sent {
	return sent{AtSec: atSec, Header: header{SequenceNumber: seq, SSRC: ssrc}, Size: size}
}

// plains is count packets of SSRC 0 from sequence number 0 on, which is
// what the tests of the unit put into the history directly.
func plains(count, size int, atSec int64) []sent {
	out := make([]sent, count)
	for i := range out {
		out[i] = plain(0, uint16(i), size, atSec)
	}
	return out
}

func seqs(from uint16, count int) []uint16 {
	out := make([]uint16, count)
	for i := range out {
		out[i] = from + uint16(i)
	}
	return out
}

func run(symbol, length uint16) chunk { return chunk{Symbol: symbol, RunLength: length} }

func vector(symbols ...uint16) chunk { return chunk{Kind: 1, Symbols: symbols} }

func repeat(symbol uint16, count int) []uint16 {
	out := make([]uint16, count)
	for i := range out {
		out[i] = symbol
	}
	return out
}

func deltas(values ...int64) []delta {
	out := make([]delta, len(values))
	for i, v := range values {
		out[i] = delta{Delta: v}
	}
	return out
}

func same(value int64, count int) []delta {
	out := make([]delta, count)
	for i := range out {
		out[i] = delta{Delta: value}
	}
	return out
}

func feedback(base, count uint16, d []delta, chunks ...chunk) transportCC {
	return transportCC{BaseSequenceNumber: base, PacketStatusCount: count, PacketChunks: chunks, RecvDeltas: d}
}

// all asks for count packets from base on as not received, which lists what
// the history holds of them.
func all(base, count uint16) transportCC { return feedback(base, count, nil, run(notReceived, count)) }

func testsOfTheUnit() {
	// feedback_adapter_test.go, TestUnpackRunLengthChunk and
	// TestUnpackStatusVectorChunk: one chunk, as a feedback of that chunk.
	first, wrapped := seqs(0, 6), seqs(65534, 6)
	life(step{TWCC: []transportCC{feedback(0, 0, nil, run(0, 0))}})
	life(step{Sent: twccs(0, first...), TWCC: []transportCC{feedback(0, 6, same(0, 6), run(small, 6))}})
	life(step{Sent: twccs(0, wrapped...), TWCC: []transportCC{feedback(65534, 6, same(250, 6), run(small, 6))}})
	life(step{Sent: twccs(0, wrapped...), TWCC: []transportCC{feedback(65534, 6, nil, run(notReceived, 6))}})
	life(step{TWCC: []transportCC{feedback(0, 0, nil, vector())}})
	life(step{Sent: twccs(0, first...), TWCC: []transportCC{feedback(0, 6, same(0, 6), vector(repeat(small, 6)...))}})
	life(step{Sent: twccs(0, wrapped...), TWCC: []transportCC{
		feedback(65534, 6, same(250, 5), vector(small, small, small, small, notReceived, small)),
	}})

	// TestFeedbackAdapterTWCC, in the order of its subtests.
	life(step{TWCC: []transportCC{{}}})
	life(step{Sent: twccs(1200, seqs(0, 22)...), TWCC: []transportCC{feedback(0, 22, deltas(4, 100, 12, 4),
		vector(small, large, 0, 0, 0, 0, 0), vector(append([]uint16{small}, repeat(notReceived, 13)...)...), run(small, 1))}})
	life(step{TWCC: []transportCC{feedback(0, 0, deltas(4), vector(small, 0, 0, 0, 0, 0, 0))}})
	life(step{Sent: twccs(1200, 65535, 0), TWCC: []transportCC{feedback(65535, 2, deltas(4, 4), vector(small, small, 0, 0, 0, 0, 0))}})
	life(step{Sent: twccs(1200, seqs(0, 8)...), TWCC: []transportCC{feedback(0, 3, deltas(4, 4, 4), vector(small, small, small, 0, 0, 0, 0))}})
	life(step{Sent: twccs(1200, seqs(0, 20)...), TWCC: []transportCC{feedback(0, 3, deltas(4, 4, 4), run(small, 3))}})
	life(step{Sent: twccs(1200, seqs(0, 20)...), TWCC: []transportCC{
		feedback(0, 3, deltas(4, 4, 4), vector(append(repeat(small, 3), repeat(notReceived, 11)...)...)),
	}})
	life(step{Sent: twccs(1200, seqs(0, 20)...), TWCC: []transportCC{
		feedback(0, 10, same(4, 6), vector(small, small, small, 0, 0, 0, 0), run(small, 3)),
	}})
	invalid := feedback(1008, 8, deltas(25000, 0, 29500, 16750, 23500, 0), vector(small, small, small, small, small, small, 0), run(small, 5632))
	invalid.ReferenceTime = 278
	life(step{Sent: twccs(1200, seqs(1008, 22)...), TWCC: []transportCC{invalid}})

	// feedback_eviction_test.go. The first test fills the history past its
	// size, so that the packets 0 to 6 are gone.
	for _, firstChunk := range []chunk{run(small, 7), vector(repeat(small, 7)...)} {
		evicted := feedback(0, 9, append(same(1000, 7), delta{Delta: -1000}), firstChunk, vector(notReceived, large))
		evicted.ReferenceTime = 1
		life(step{Sent: plains(4096+7, 1200, 100), TWCC: []transportCC{evicted}})
	}
	highBitrate := feedback(0, 400, same(250, 400), run(small, 400))
	highBitrate.ReferenceTime = 1
	life(step{Sent: plains(1000, 1200, 100), TWCC: []transportCC{highBitrate}})
	life(step{TWCC: []transportCC{feedback(0, 1, nil, run(small, 1))}})
	life(step{TWCC: []transportCC{feedback(0, 1, nil, vector(small))}})
	life(step{Sent: plains(7, 1200, 100), TWCC: []transportCC{feedback(0, 2, nil, run(notReceived, 5))}})
	life(step{Sent: plains(7, 1200, 100), TWCC: []transportCC{feedback(0, 2, nil, vector(repeat(notReceived, 7)...))}})
	life(step{TWCC: []transportCC{feedback(0, 20000, nil, run(notReceived, 20000))}})

	// feedback_padding_test.go.
	padded := sent{AtSec: 1766707200, Header: twccHeader(7), AttributeKind: 1, AttributeID: 1}
	padded.Header.PaddingSize = 200
	life(step{Sent: []sent{padded}, TWCC: []transportCC{feedback(7, 1, deltas(250), run(small, 1))}})
}

// onSent is every way OnSent reads its header and its attributes.
func onSent() {
	two := func(id uint8, seq int) extension { return extension{id, []int{seq >> 8, seq & 0xff}} }
	with := func(kind, id uint8, enabled bool, profile uint16, extensions ...extension) sent {
		return sent{
			AtSec: 100, Size: 1000, AttributeKind: kind, AttributeID: id,
			Header: header{SequenceNumber: 40000, SSRC: 77, Extension: enabled, ExtensionProfile: profile, Extensions: extensions},
		}
	}
	// What both kinds of feedback find afterwards: the packets 0 to 39 of
	// SSRC 0, where the transport sequence numbers are, and the RTP
	// sequence number of SSRC 77.
	seen := func(s ...sent) {
		life(step{Sent: s, TWCC: []transportCC{all(0, 40), all(40000, 1)}, RFC8888: []report{
			{ReportBlocks: []block{{MediaSSRC: 77, BeginSequence: 40000, MetricBlocks: make([]metric, 1)}, {MetricBlocks: make([]metric, 40)}}},
		}})
	}

	// The attribute: none, the id of the extension, an id without an
	// extension, the id 0 with and without an extension 0, and an int.
	seen(with(0, 0, true, oneByte, two(1, 5)))
	seen(with(0, 1, true, oneByte, two(1, 5)))
	seen(with(1, 1, true, oneByte, two(1, 5)))
	seen(with(1, 2, true, oneByte, two(1, 5)))
	seen(with(1, 0, true, oneByte, two(1, 5)))
	seen(with(1, 0, true, oneByte, two(0, 9)))
	seen(with(1, 255, true, twoByte, two(255, 9)))
	seen(with(2, 1, true, oneByte, two(1, 5)))
	seen(with(2, 0, true, oneByte, two(1, 5)))
	seen(with(255, 1, true, oneByte, two(1, 5)))
	seen(with(0, 0, false, 0))
	seen(with(1, 1, false, 0))
	seen(with(1, 0, false, 0))

	// The extension: switched off, absent, too short, longer than two
	// bytes, twice, behind another one.
	seen(with(1, 1, false, oneByte, two(1, 5)))
	seen(with(1, 1, true, oneByte))
	seen(with(1, 1, true, oneByte, extension{ID: 1}))
	seen(with(1, 1, true, oneByte, extension{1, []int{5}}))
	seen(with(1, 1, true, oneByte, extension{1, []int{0, 5, 9}}))
	seen(with(1, 1, true, oneByte, two(1, 5), two(1, 6)))
	seen(with(1, 1, true, oneByte, extension{1, []int{5}}, two(1, 6)))
	seen(with(1, 1, true, oneByte, two(2, 6), extension{ID: 3}, two(1, 5)))
	seen(with(1, 2, true, oneByte, two(2, 6), extension{ID: 3}, two(1, 5)))
	seen(with(1, 3, true, oneByte, two(2, 6), extension{ID: 3}, two(1, 5)))
	// The transport sequence number is the first two bytes, high byte first.
	life(step{
		Sent: []sent{with(1, 1, true, oneByte, two(1, 0xFFFF)), with(1, 1, true, oneByte, two(1, 0x0100)), with(1, 1, true, oneByte, two(1, 0x00FF))},
		TWCC: []transportCC{all(1, 1), all(255, 2), all(65535, 1), all(65280, 1)},
	})

	// The size of the header: every profile with every set of extensions,
	// with and without CSRCs and padding, and sizes that do not fit.
	long := func(id uint8, length int) extension {
		payload := make([]int, length)
		payload[1] = int(id)
		return extension{id, payload}
	}
	sets := [][]extension{
		{two(1, 0)}, {two(1, 0), {2, []int{1, 2, 3}}}, {{2, []int{9}}, two(1, 0)}, {two(1, 0), {ID: 3}},
		{long(1, 3)}, {long(1, 4)}, {long(1, 5)}, {long(1, 6)}, {long(1, 16)}, {long(1, 17)}, {long(1, 255)},
		{long(1, 2), long(2, 2), long(3, 2), long(4, 2)}, {{2, []int{1, 2, 3, 4, 5}}, two(1, 0)},
	}
	for _, profile := range []uint16{oneByte, twoByte, 0, 0x1234, 0xBEDF, 0x1001, 0xFFFF} {
		var sizes []sent
		for i, set := range sets {
			s := with(1, 1, true, profile, set...)
			s.Header.Extensions = append([]extension{}, set...)
			for j, e := range s.Header.Extensions {
				if e.ID == 1 { // its own transport sequence number for each
					s.Header.Extensions[j].Payload = append([]int{0, i}, e.Payload[2:]...)
				}
			}
			sizes = append(sizes, s)
		}
		seen(sizes...)
	}
	var shapes []sent
	for i, shape := range []struct {
		csrc    int
		padding uint8
		size    int
	}{
		{0, 0, 0}, {1, 0, 0}, {2, 0, 0}, {15, 0, 0}, {0, 1, 0}, {0, 200, 0}, {0, 255, 0}, {15, 255, 1200},
		{0, 0, 1}, {0, 0, -1}, {0, 0, -20}, {0, 0, -21}, {0, 0, 1200}, {0, 0, math.MaxInt64}, {0, 0, math.MaxInt64 - 20},
		{0, 0, math.MaxInt64 - 19}, {15, 255, math.MaxInt64}, {0, 0, math.MinInt64}, {15, 255, math.MinInt64},
	} {
		s := twcc(uint16(i), shape.size)
		s.Header.CSRC = make([]uint32, shape.csrc)
		s.Header.PaddingSize = shape.padding
		shapes = append(shapes, s)
		// The same packet without a transport sequence number: its size
		// is the size given.
		s.AttributeKind, s.Header.SSRC, s.Header.SequenceNumber = 0, 77, 40000
		seen(s)
	}
	seen(shapes...)

	// The time: around the Unix epoch and Go's zero time, nanoseconds
	// outside a second, and seconds that do not fit.
	var times []sent
	for i, at := range [][2]int64{
		{0, 0}, {zeroSec, 0}, {zeroSec, 1}, {zeroSec, -1}, {zeroSec - 1, 999_999_999}, {zeroSec - 1, 1_000_000_000},
		{0, 1}, {0, -1}, {0, 999_999_999}, {0, 1_000_000_000}, {0, 1_000_000_001}, {1, -1_000_000_001}, {-1, 999_999_999},
		{100, 0}, {1766707200, 123456789}, {0, 1766707200123456789}, {0, -1766707200123456789},
		{0, math.MaxInt64}, {0, math.MinInt64}, {math.MaxInt64, 0}, {math.MinInt64, 0}, {math.MaxInt64, math.MaxInt64},
		{math.MinInt64, math.MinInt64}, {math.MaxInt64 + zeroSec, 0}, {math.MaxInt64 + zeroSec + 1, 0}, {math.MinInt64 - zeroSec, 0},
		{9223372036, 854775807}, {9223372036, 854775808}, {-9223372037, 145224192}, {-9223372037, 145224191},
	} {
		s := twcc(uint16(i), 0)
		s.AtSec, s.AtNsec = at[0], at[1]
		times = append(times, s)
	}
	seen(times...)
}

// transportFeedback is every branch of OnTransportCCFeedback.
func transportFeedback() {
	packets := step{Sent: twccs(1200, seqs(0, 40)...)}
	// each is one life for every feedback, because an error ends a life.
	each := func(feedbacks ...transportCC) {
		for _, f := range feedbacks {
			life(packets, step{TWCC: []transportCC{f}})
		}
	}

	// One received packet: the reference time, the delta, and what the
	// arrival is then. A reference time of 0 with a delta of 0 is the zero
	// time, which also stands for "not received".
	arrival := func(reference uint32, delta int64) transportCC {
		f := feedback(3, 1, deltas(delta), run(small, 1))
		f.ReferenceTime = reference
		return f
	}
	var arrivals []transportCC
	for _, reference := range []uint32{0, 1, 2, 15, 16, 278, 1<<24 - 1, 1 << 24, math.MaxUint32 - 1, math.MaxUint32} {
		for _, d := range []int64{0, 1, -1, 4, 250, 999, 1000, 999_999, 1_000_000, 1_000_001, -999_999, -1_000_000, -1_000_001, 64_000, -64_000} {
			arrivals = append(arrivals, arrival(reference, d))
		}
	}
	// A delta in microseconds that does not fit in nanoseconds wraps.
	for _, d := range []int64{
		math.MaxInt64, math.MinInt64, math.MaxInt64 - 1, math.MinInt64 + 1, math.MaxInt64 / 1000, math.MaxInt64/1000 + 1,
		math.MinInt64 / 1000, math.MinInt64/1000 - 1, 1 << 53, 1 << 62, -1 << 62, 9_223_372_036_854_775, -9_223_372_036_854_775,
	} {
		arrivals = append(arrivals, arrival(0, d), arrival(1, d), arrival(math.MaxUint32, d))
	}
	// Eight deltas of 292 years each: the arrivals pass the years 1678 and
	// 2262, between which String prints Unix nanoseconds that did not wrap.
	arrivals = append(arrivals, feedback(0, 8, same(9_223_372_036_854_775, 8), run(small, 8)))
	life(packets, step{TWCC: arrivals})

	// Deltas add up along a feedback, also across chunks, and a packet
	// that was not received takes none.
	each(
		feedback(0, 5, deltas(1, 2, 3, 4, 5), run(small, 5)),
		feedback(0, 5, deltas(1, -2, 3, -4, 5), vector(small, large, small, large, small)),
		feedback(0, 6, deltas(10, 20, 30), vector(small, notReceived), run(notReceived, 2), run(large, 1), vector(3)),
		feedback(38, 4, deltas(10, 20), run(small, 4)),
		feedback(38, 4, deltas(10, 20), run(small, 2), run(notReceived, 2)),
		feedback(65530, 12, same(7, 12), run(small, 12)),
		feedback(65530, 12, same(7, 12), vector(repeat(small, 12)...)),
		// Every symbol but 0 is a received packet.
		feedback(0, 6, same(1, 5), vector(0, 1, 2, 3, 7, 65535)),
		feedback(0, 2, same(1, 2), run(3, 1), run(65535, 1)),
		// More deltas than received packets.
		feedback(0, 2, same(1, 9), run(small, 2)),
		feedback(0, 2, same(1, 9), run(notReceived, 2)),
	)

	// The packet status count: statuses beyond it are not looked at, fewer
	// statuses than it are an error, and it has a limit.
	each(
		feedback(0, 0, nil),
		feedback(0, 1, nil),
		feedback(0, 0, deltas(1), run(small, 5)),
		feedback(0, 3, same(1, 3), run(small, 10)),
		feedback(0, 3, same(1, 3), run(small, 3), run(small, 10), vector(small)),
		feedback(0, 3, same(1, 2), run(small, 10)),
		feedback(0, 2, same(1, 2), vector(repeat(small, 7)...)),
		feedback(0, 5, same(1, 5), vector(small, small, small), run(small, 10)),
		feedback(0, 5, same(1, 5), run(small, 3), vector(small, small, small, small)),
		feedback(0, 5, same(1, 5), run(small, 2), run(small, 2)),
		feedback(0, 5, same(1, 5), vector(small, small), vector(small, small)),
		feedback(0, 5, same(1, 5), run(small, 0), vector(), run(small, 5)),
		feedback(0, 16384, nil, run(notReceived, 16384)),
		feedback(0, 16384, nil, run(notReceived, 16383)),
		feedback(0, 16384, nil, run(notReceived, 65535)),
		feedback(30, 16384, nil, vector(repeat(notReceived, 16384)...)),
		feedback(65000, 16384, nil, run(notReceived, 10000), run(notReceived, 6384)),
		feedback(0, 16385, nil, run(notReceived, 16385)),
		feedback(0, 16385, nil),
		feedback(0, 65535, nil, run(notReceived, 65535)),
	)

	// A missing delta, a nil delta, and a chunk of a kind the unit does not
	// know.
	gap := []delta{{Delta: 1}, {Nil: true}, {Delta: 3}}
	each(
		feedback(0, 3, deltas(1, 2), run(small, 3)),
		feedback(0, 3, deltas(1, 2), vector(small, small, small)),
		feedback(0, 3, nil, vector(notReceived, notReceived, small)),
		feedback(0, 3, gap, run(small, 3)),
		feedback(0, 3, gap, vector(small, small, small)),
		feedback(0, 3, gap, vector(small, notReceived, notReceived)),
		feedback(0, 3, gap, run(small, 1), run(notReceived, 2)),
		feedback(0, 3, []delta{{Nil: true, Delta: 5}}, run(small, 3)),
		feedback(0, 3, []delta{{Nil: true}}, run(notReceived, 3)),
		feedback(0, 1, deltas(1), chunk{Kind: 2}),
		feedback(0, 1, deltas(1), chunk{Kind: 255, Symbol: small, RunLength: 1, Symbols: []uint16{small}}),
		feedback(0, 0, nil, chunk{Kind: 2}),
		feedback(0, 2, same(1, 2), run(small, 2), chunk{Kind: 2}),
		feedback(0, 3, same(1, 3), run(small, 2), chunk{Kind: 2}, run(small, 1)),
		feedback(0, 3, same(1, 3), vector(small, small), chunk{Kind: 3}),
		all(0, 40),
	)
	// An error after calls that worked: of OnSent in a later step, and of a
	// feedback behind others.
	life(packets, step{TWCC: []transportCC{all(0, 3)}, RFC8888: []report{{}}}, step{Sent: []sent{{AttributeKind: 1}}})
	life(packets, step{TWCC: []transportCC{all(0, 3), feedback(0, 1, nil, run(small, 1)), all(0, 3)}})
	life(step{Sent: []sent{twcc(0, 0), {AttributeKind: 1, AttributeID: 1}, twcc(1, 0)}, TWCC: []transportCC{all(0, 3)}})

	// Feedback before anything was sent, for packets that were never sent,
	// and again after more packets were sent.
	life(
		step{TWCC: []transportCC{all(0, 10), feedback(0, 3, same(1, 3), run(small, 3))}},
		step{Sent: twccs(100, 1, 3, 5), TWCC: []transportCC{all(0, 10), feedback(0, 6, same(1, 6), run(small, 6))}},
		step{Sent: twccs(200, 0, 2, 4), TWCC: []transportCC{all(0, 10), feedback(0, 6, same(1, 6), vector(repeat(large, 6)...))}},
	)
}

// history is what the adapter keeps of the packets sent.
func history() {
	const size = 4096
	some := func(base, count uint16) transportCC {
		return feedback(base, count, same(1, int(count)), run(small, count))
	}
	// Exactly as many packets as it holds, and one more.
	life(step{Sent: plains(size, 0, 0), TWCC: []transportCC{some(0, 3), some(size-2, 4)}})
	life(step{Sent: plains(size+1, 0, 0), TWCC: []transportCC{some(0, 3), some(size-2, 4)}})

	// A packet sent again takes the place of the first one and counts as
	// the newest: here 0 stays and 1 and 2 go.
	again := plain(0, 0, 999, 5)
	life(
		step{Sent: plains(size, 0, 0)},
		step{Sent: []sent{again, plain(0, size, 0, 0), plain(0, size+1, 0, 0)}, TWCC: []transportCC{some(0, 5), some(size-1, 4)}},
	)
	life(step{
		Sent: []sent{twcc(9, 10), twcc(9, 20), plain(0, 9, 30, 7), plain(5, 9, 40, 8), plain(5, 9, 50, 9), plain(6, 9, 60, 10)},
		TWCC: []transportCC{some(9, 1)},
		RFC8888: []report{{ReportBlocks: []block{
			{MediaSSRC: 0, BeginSequence: 9, MetricBlocks: make([]metric, 1)},
			{MediaSSRC: 5, BeginSequence: 9, MetricBlocks: make([]metric, 1)},
			{MediaSSRC: 6, BeginSequence: 9, MetricBlocks: make([]metric, 1)},
			{MediaSSRC: 7, BeginSequence: 9, MetricBlocks: make([]metric, 1)},
		}}},
	})
}

// rfc8888 is every branch of OnRFC8888Feedback.
func rfc8888() {
	const ssrc = 0x12345678
	var packets []sent
	for i := range 8 {
		packets = append(packets, plain(ssrc, uint16(65532+i), 100*i, 1766707200+int64(i)))
	}
	packets = append(packets, plain(ssrc+1, 0, 5000, 1766707300), twcc(2, 6000))
	received := func(offset uint16, ecn uint8) metric {
		return metric{Received: true, ECN: ecn, ArrivalTimeOffset: offset}
	}
	one := func(timestamp uint32, begin uint16, metrics ...metric) report {
		return report{ReportTimestamp: timestamp, ReportBlocks: []block{{MediaSSRC: ssrc, BeginSequence: begin, MetricBlocks: metrics}}}
	}

	// The report timestamp, in units of 1/65536 s, and the arrival offset
	// before it, in units of 1/1024 s.
	var reports []report
	for _, timestamp := range []uint32{0, 1, 2, 0x7FFF, 0x8000, 0xFFFF, 0x10000, 0x10001, 0x12345678, 0x7FFFFFFF, 0x80000000, math.MaxUint32 - 1, math.MaxUint32} {
		reports = append(reports, one(timestamp, 65532,
			received(0, 0), received(1, 1), received(2, 2), received(512, 3), received(1023, 255), received(1024, 0), received(1025, 0), received(65535, 0)))
	}
	life(step{Sent: packets}, step{RFC8888: reports})

	life(step{Sent: packets}, step{RFC8888: []report{
		{},
		{ReportTimestamp: 0x10000},
		{ReportBlocks: []block{{}}},
		{ReportBlocks: []block{{MediaSSRC: ssrc}}},
		one(0x10000, 65532),
		// Not received: no arrival, and the ECN and the offset are not read.
		one(0x10000, 65532, metric{}, metric{ECN: 3, ArrivalTimeOffset: 100}, received(100, 3)),
		// Packets that were not sent, before and after the ones that were.
		one(0x10000, 65530, received(1, 1), received(2, 1), received(3, 1), received(4, 1)),
		one(0x10000, 2, received(1, 1), received(2, 1), received(3, 1), received(4, 1)),
		one(0x10000, 100, received(1, 1)),
		// Other SSRCs, the same packet twice, and a packet with a
		// transport sequence number, which is kept under SSRC 0.
		{ReportTimestamp: 0x20000, ReportBlocks: []block{
			{MediaSSRC: ssrc, BeginSequence: 0, MetricBlocks: []metric{received(10, 1)}},
			{MediaSSRC: ssrc + 1, BeginSequence: 0, MetricBlocks: []metric{received(20, 2)}},
			{MediaSSRC: ssrc + 2, BeginSequence: 0, MetricBlocks: []metric{received(30, 3)}},
			{MediaSSRC: ssrc, BeginSequence: 0, MetricBlocks: []metric{received(40, 0), metric{}}},
			{MediaSSRC: 0, BeginSequence: 0, MetricBlocks: []metric{received(50, 1), received(60, 1), received(70, 1)}},
			{},
		}},
	}})

	// A report changes nothing: the next one and a TWCC feedback see the
	// packets as they were sent. A packet without a transport sequence
	// number of SSRC 0 is found by a TWCC feedback.
	life(
		step{Sent: append(packets, plain(0, 3, 7000, 50)), RFC8888: []report{one(0x10000, 65532, received(1, 1), received(2, 2))}},
		step{RFC8888: []report{one(0x10000, 65532, metric{}, metric{})}, TWCC: []transportCC{feedback(2, 2, deltas(5, 5), run(small, 2))}},
		step{RFC8888: []report{{ReportBlocks: []block{{MediaSSRC: 0, BeginSequence: 2, MetricBlocks: make([]metric, 2)}}}}},
	)
}

func main() {
	for _, name := range []string{"TwccExtensionAttributesKey", "FeedbackHistorySize"} {
		fmt.Printf("{\"fn\":\"%s\",\"args\":[]}\n", name)
	}
	// A life without a call, with steps without a call, and with empty calls.
	life()
	life(step{})
	life(step{}, step{Sent: []sent{{}}}, step{TWCC: []transportCC{{}}}, step{RFC8888: []report{{}}}, step{})
	life(step{Sent: []sent{{}, {}}, TWCC: []transportCC{{}, {}}, RFC8888: []report{{}, {}}})
	// What the bridge does with a list element that is null: Go leaves a
	// struct at zero and a number at 0.
	fmt.Println(`{"fn":"FeedbackAdapter","args":[[null]]}`)
	fmt.Println(`{"fn":"FeedbackAdapter","args":[[null,{"Sent":[null,{"Header":{"CSRC":[null,7],"Extensions":[null]},"Size":5}],"TWCC":[null],"RFC8888":[null,{"ReportBlocks":[null,{"MetricBlocks":[null,{"Received":true}]}]}]}]]}`)
	fmt.Println(`{"fn":"FeedbackAdapter","args":[[{"Sent":[{"Header":{"Extension":true,"ExtensionProfile":48862,"Extensions":[{"ID":1,"Payload":[0,null]}]},"AttributeKind":1,"AttributeID":1}],"TWCC":[{"PacketStatusCount":1,"PacketChunks":[{"Kind":1,"Symbols":[null]},null],"RecvDeltas":[null]}]}]]}`)
	testsOfTheUnit()
	onSent()
	transportFeedback()
	history()
	rfc8888()
}
