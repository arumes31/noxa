// Package cc is the rust-anything adapter for internal/mediacc/cc. The
// bridge carries no methods, pointers, interfaces or types of other
// packages, so one call is one life of a FeedbackAdapter: a list of steps
// with plain values. It converts types and does nothing else.
//
// Fields of the pion types that the unit never reads are left out: of
// rtp.Header the version, the padding and marker bits, the payload type and
// the timestamp, of the RTCP packets their headers, sender SSRCs, chunk
// types and delta types. The time parameter of the two feedback methods is
// unused by the unit and is the zero time here.
package cc

import (
	"time"

	"github.com/pion/interceptor"
	"github.com/pion/rtcp"
	"github.com/pion/rtp"
	"noxa/internal/mediacc/cc"
)

// Extension is one RTP header extension.
type Extension struct {
	ID      uint8
	Payload []byte
}

// Header is the part of rtp.Header the unit reads.
type Header struct {
	SequenceNumber   uint16
	SSRC             uint32
	CSRC             []uint32
	Extension        bool
	ExtensionProfile uint16
	Extensions       []Extension
	PaddingSize      uint8
}

// Sent is one call of FeedbackAdapter.OnSent. The time is
// time.Unix(AtSec, AtNsec), so that Go's zero time can be given.
// AttributeKind says what the attributes hold under
// cc.TwccExtensionAttributesKey: 0 nothing (a nil map), 1 the uint8
// AttributeID, anything else the int AttributeID, a type the unit does not
// read.
type Sent struct {
	AtSec         int64
	AtNsec        int64
	Header        Header
	Size          int
	AttributeKind uint8
	AttributeID   uint8
}

// Chunk is one rtcp.PacketStatusChunk. Kind 0 is a *rtcp.RunLengthChunk of
// Symbol and RunLength, kind 1 a *rtcp.StatusVectorChunk of Symbols, and
// anything else no chunk at all (nil), which the unit does not know.
type Chunk struct {
	Kind      uint8
	Symbol    uint16
	RunLength uint16
	Symbols   []uint16
}

// Delta is one *rtcp.RecvDelta, or nil.
type Delta struct {
	Nil   bool
	Delta int64
}

// TransportCC is one call of FeedbackAdapter.OnTransportCCFeedback.
type TransportCC struct {
	BaseSequenceNumber uint16
	PacketStatusCount  uint16
	ReferenceTime      uint32
	PacketChunks       []Chunk
	RecvDeltas         []Delta
}

// Metric is one rtcp.CCFeedbackMetricBlock.
type Metric struct {
	Received          bool
	ECN               uint8
	ArrivalTimeOffset uint16
}

// Block is one rtcp.CCFeedbackReportBlock.
type Block struct {
	MediaSSRC     uint32
	BeginSequence uint16
	MetricBlocks  []Metric
}

// Report is one call of FeedbackAdapter.OnRFC8888Feedback.
type Report struct {
	ReportTimestamp uint32
	ReportBlocks    []Block
}

// Step is a part of a life: the OnSent calls, then the
// OnTransportCCFeedback calls, then the OnRFC8888Feedback calls. OnSent
// returns nothing but an error, so a step has no result for it.
type Step struct {
	Sent    []Sent
	TWCC    []TransportCC
	RFC8888 []Report
}

// Ack is a cc.Acknowledgment with its times as Unix seconds and the
// nanoseconds within the second, and what its String method prints.
type Ack struct {
	SequenceNumber uint16
	SSRC           uint32
	Size           int
	DepartureSec   int64
	DepartureNsec  int
	DepartureZero  bool
	ArrivalSec     int64
	ArrivalNsec    int
	ArrivalZero    bool
	ECN            uint8
	String         string
}

// Result is what the feedback calls of one Step returned, in the same order.
type Result struct {
	TWCC    [][]Ack
	RFC8888 [][]Ack
}

func header(h Header) *rtp.Header {
	out := &rtp.Header{
		SequenceNumber:   h.SequenceNumber,
		SSRC:             h.SSRC,
		CSRC:             h.CSRC,
		Extension:        h.Extension,
		ExtensionProfile: h.ExtensionProfile,
		PaddingSize:      h.PaddingSize,
	}
	for _, e := range h.Extensions {
		// The fields of rtp.Extension are not exported. SetExtension on an
		// empty header stores one as it is, without a check and without an
		// error.
		var one rtp.Header
		_ = one.SetExtension(e.ID, e.Payload)
		out.Extensions = append(out.Extensions, one.Extensions[0])
	}
	return out
}

func attributes(kind, id uint8) interceptor.Attributes {
	switch kind {
	case 0:
		return nil
	case 1:
		return interceptor.Attributes{cc.TwccExtensionAttributesKey: id}
	default:
		return interceptor.Attributes{cc.TwccExtensionAttributesKey: int(id)}
	}
}

func transportCC(f TransportCC) *rtcp.TransportLayerCC {
	out := &rtcp.TransportLayerCC{
		BaseSequenceNumber: f.BaseSequenceNumber,
		PacketStatusCount:  f.PacketStatusCount,
		ReferenceTime:      f.ReferenceTime,
	}
	for _, c := range f.PacketChunks {
		switch c.Kind {
		case 0:
			out.PacketChunks = append(out.PacketChunks, &rtcp.RunLengthChunk{PacketStatusSymbol: c.Symbol, RunLength: c.RunLength})
		case 1:
			out.PacketChunks = append(out.PacketChunks, &rtcp.StatusVectorChunk{SymbolList: c.Symbols})
		default:
			out.PacketChunks = append(out.PacketChunks, nil)
		}
	}
	for _, d := range f.RecvDeltas {
		if d.Nil {
			out.RecvDeltas = append(out.RecvDeltas, nil)
		} else {
			out.RecvDeltas = append(out.RecvDeltas, &rtcp.RecvDelta{Delta: d.Delta})
		}
	}
	return out
}

func report(r Report) *rtcp.CCFeedbackReport {
	out := &rtcp.CCFeedbackReport{ReportTimestamp: r.ReportTimestamp}
	for _, b := range r.ReportBlocks {
		block := rtcp.CCFeedbackReportBlock{MediaSSRC: b.MediaSSRC, BeginSequence: b.BeginSequence}
		for _, m := range b.MetricBlocks {
			block.MetricBlocks = append(block.MetricBlocks, rtcp.CCFeedbackMetricBlock{
				Received: m.Received, ECN: rtcp.ECN(m.ECN), ArrivalTimeOffset: m.ArrivalTimeOffset,
			})
		}
		out.ReportBlocks = append(out.ReportBlocks, block)
	}
	return out
}

func acks(in []cc.Acknowledgment) []Ack {
	out := make([]Ack, 0, len(in))
	for _, a := range in {
		out = append(out, Ack{
			SequenceNumber: a.SequenceNumber,
			SSRC:           a.SSRC,
			Size:           a.Size,
			DepartureSec:   a.Departure.Unix(),
			DepartureNsec:  a.Departure.Nanosecond(),
			DepartureZero:  a.Departure.IsZero(),
			ArrivalSec:     a.Arrival.Unix(),
			ArrivalNsec:    a.Arrival.Nanosecond(),
			ArrivalZero:    a.Arrival.IsZero(),
			ECN:            uint8(a.ECN),
			String:         a.String(),
		})
	}
	return out
}

// FeedbackAdapter runs steps on a cc.NewFeedbackAdapter. The first error a
// call returns ends the life and is the error of FeedbackAdapter.
func FeedbackAdapter(steps []Step) ([]Result, error) {
	adapter := cc.NewFeedbackAdapter()
	results := make([]Result, 0, len(steps))
	for _, step := range steps {
		result := Result{TWCC: [][]Ack{}, RFC8888: [][]Ack{}}
		for _, s := range step.Sent {
			err := adapter.OnSent(time.Unix(s.AtSec, s.AtNsec), header(s.Header), s.Size, attributes(s.AttributeKind, s.AttributeID))
			if err != nil {
				return nil, err
			}
		}
		for _, f := range step.TWCC {
			got, err := adapter.OnTransportCCFeedback(time.Time{}, transportCC(f))
			if err != nil {
				return nil, err
			}
			result.TWCC = append(result.TWCC, acks(got))
		}
		for _, r := range step.RFC8888 {
			result.RFC8888 = append(result.RFC8888, acks(adapter.OnRFC8888Feedback(time.Time{}, report(r))))
		}
		results = append(results, result)
	}
	return results, nil
}

// TwccExtensionAttributesKey is cc.TwccExtensionAttributesKey.
func TwccExtensionAttributesKey() int { return cc.TwccExtensionAttributesKey }

// FeedbackHistorySize is cc.FeedbackHistorySize.
func FeedbackHistorySize() int { return cc.FeedbackHistorySize }
