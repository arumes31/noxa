//go:build ignore

package webrtc

import (
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"strings"
	"sync"
	"time"

	"github.com/pion/interceptor"
	"github.com/pion/rtcp"
	"github.com/pion/rtp"
	pion "github.com/pion/webrtc/v4"
)

// GoldenRun executes deterministic scenarios directly against internal/webrtc's
// unexported and exported media-pipeline implementations and returns lines.
func GoldenRun() []string {
	var out []string
	emit := func(format string, args ...any) {
		out = append(out, fmt.Sprintf(format, args...))
	}

	// 1. rtpSequenceDelta
	for _, pair := range [][2]uint16{
		{0, 0}, {1, 0}, {0, 1}, {0, 65535}, {65535, 0},
		{32767, 0}, {32768, 0}, {100, 65500}, {65500, 100},
	} {
		emit("seq_delta\t%d\t%d\t%d", pair[0], pair[1], rtpSequenceDelta(pair[0], pair[1]))
	}

	// 2. Codec admission & capability masks
	h264Cases := []pion.RTPCodecCapability{
		{MimeType: pion.MimeTypeH264, ClockRate: 90000, SDPFmtpLine: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"},
		{MimeType: "video/h264", ClockRate: 90000, SDPFmtpLine: "PACKETIZATION-MODE=1;PROFILE-LEVEL-ID=42002A"},
		{MimeType: pion.MimeTypeH264, ClockRate: 90000, SDPFmtpLine: "packetization-mode=0;profile-level-id=42001f"},
		{MimeType: pion.MimeTypeH264, ClockRate: 90000, SDPFmtpLine: "packetization-mode=1;profile-level-id=42e01f"},
		{MimeType: pion.MimeTypeH264, ClockRate: 90000, SDPFmtpLine: "packetization-mode=1;packetization-mode=1;profile-level-id=42001f"},
		{MimeType: pion.MimeTypeH264, ClockRate: 48000, SDPFmtpLine: "packetization-mode=1;profile-level-id=42001f"},
		{MimeType: pion.MimeTypeVP8, ClockRate: 90000, SDPFmtpLine: "packetization-mode=1;profile-level-id=42001f"},
	}
	for i, c := range h264Cases {
		emit("admit_h264\t%d\t%t", i, admittedH264Codec(c))
	}

	h265Cases := []pion.RTPCodecCapability{
		{MimeType: pion.MimeTypeH265, ClockRate: 90000, SDPFmtpLine: "profile-id=1;tier-flag=0;level-id=120;tx-mode=SRST;sprop-max-don-diff=0;interop-constraints=B00000000000"},
		{MimeType: "video/h265", ClockRate: 90000, SDPFmtpLine: "level-id=93"},
		{MimeType: pion.MimeTypeH265, ClockRate: 90000, SDPFmtpLine: "profile-id=2;level-id=120"},
		{MimeType: pion.MimeTypeH265, ClockRate: 90000, SDPFmtpLine: "tier-flag=1;level-id=120"},
		{MimeType: pion.MimeTypeH265, ClockRate: 90000, SDPFmtpLine: "tx-mode=MRST;level-id=120"},
		{MimeType: pion.MimeTypeH265, ClockRate: 90000, SDPFmtpLine: "sprop-max-don-diff=1;level-id=120"},
		{MimeType: pion.MimeTypeH265, ClockRate: 90000, SDPFmtpLine: "level-id=99"},
		{MimeType: pion.MimeTypeH265, ClockRate: 90000, SDPFmtpLine: "profile-id=1;tier-flag=0"},
		{MimeType: pion.MimeTypeH265, ClockRate: 90000, SDPFmtpLine: "level-id=120;level-id=120"},
	}
	for i, c := range h265Cases {
		lvl, ok := admittedH265Level(c)
		emit("admit_h265\t%d\t%d\t%t", i, lvl, ok)
	}

	rtxCases := []pion.RTPCodecCapability{
		{MimeType: pion.MimeTypeRTX, ClockRate: 90000, SDPFmtpLine: "apt=96"},
		{MimeType: pion.MimeTypeRTX, ClockRate: 90000, SDPFmtpLine: "apt=127"},
		{MimeType: pion.MimeTypeRTX, ClockRate: 90000, SDPFmtpLine: "apt=128"},
		{MimeType: pion.MimeTypeRTX, ClockRate: 90000, SDPFmtpLine: "apt=96;apt=96"},
		{MimeType: pion.MimeTypeRTX, ClockRate: 48000, SDPFmtpLine: "apt=96"},
	}
	for i, c := range rtxCases {
		apt, ok := repairFormatPayload(c)
		if !ok {
			apt = 0
		}
		emit("rtx_apt\t%d\t%d\t%t", i, apt, ok)
	}

	formatCapCases := []struct {
		codecs []string
		level  uint8
	}{
		{nil, 0},
		{[]string{"vp8"}, 0},
		{[]string{"vp8", "h264"}, 0},
		{[]string{"vp8", "h264", "h265"}, 120},
		{[]string{"vp8", "h265"}, 93},
		{[]string{"vp8", "h265"}, 0},
		{[]string{"vp8", "h264"}, 120},
		{[]string{"h264"}, 0},
		{[]string{"vp8", "vp8"}, 0},
		{[]string{"vp8", "av1"}, 0},
	}
	for i, tc := range formatCapCases {
		mask, ok := videoFormatCapabilities(tc.codecs, tc.level)
		emit("fmt_caps\t%d\t%d\t%t", i, mask, ok)
	}

	// 3. H.264 forwarding
	base := time.Unix(1_700_000_000, 0).UTC()
	mkH264 := func(ssrc uint32, seq uint16, ts uint32, marker bool, payload ...byte) *rtp.Packet {
		return &rtp.Packet{Header: rtp.Header{Version: 2, SSRC: ssrc, SequenceNumber: seq, Timestamp: ts, Marker: marker}, Payload: payload}
	}
	mkPad := func(ssrc uint32, seq uint16, ts uint32) *rtp.Packet {
		return &rtp.Packet{Header: rtp.Header{Version: 2, SSRC: ssrc, SequenceNumber: seq, Timestamp: ts, Padding: true, PaddingSize: 1}}
	}
	{
		var reasons []string
		f := h264ForwardFrame{onReject: func(r h264RejectReason, m h264DiscontinuityMask) {
			reasons = append(reasons, fmt.Sprintf("%d:%d", r, m))
		}}
		steps := []struct {
			pkt *rtp.Packet
			dt  time.Duration
		}{
			{mkH264(7, 1, 90, false, 24, 0, 2, 0x67, 1, 0, 2, 0x68, 2), 0},
			{mkH264(7, 2, 90, false, 0x7c, 0x85, 3), 10 * time.Millisecond},
			{mkPad(7, 3, 0), 20 * time.Millisecond},
			{mkH264(7, 4, 90, true, 0x7c, 0x45, 4), 30 * time.Millisecond},
			// Complete delta with gap (5 skipped -> 6)
			{mkH264(7, 6, 180, true, 0x41, 9), 40 * time.Millisecond},
			// Start FU, then discontinuity on SSRC+TS+Seq (mask=7)
			{mkH264(7, 7, 270, false, 0x7c, 0x81, 5), 50 * time.Millisecond},
			{mkH264(8, 9, 360, true, 0x41, 6), 60 * time.Millisecond},
			// Malformed forbidden bit -> rejected ts=450, then later slice of ts=450 suppressed
			{mkH264(8, 10, 450, false, 0x81, 1), 70 * time.Millisecond},
			{mkH264(8, 11, 450, true, 0x65, 1), 80 * time.Millisecond},
			// Idle timeout on unfinished unit
			{mkH264(8, 12, 540, false, 0x7c, 0x81, 1), 90 * time.Millisecond},
			{mkH264(8, 13, 540, true, 0x7c, 0x41, 2), 90*time.Millisecond + h264ForwardIdleWait + time.Millisecond},
			// Empty FU + reserved bit
			{mkH264(8, 14, 630, false, 0x7c, 0xa1), 4 * time.Second},
			{mkH264(8, 15, 630, true, 0x7c, 0x61), 4*time.Second + time.Millisecond},
		}
		for i, st := range steps {
			pkts, key, lost := f.push(st.pkt, base.Add(st.dt))
			emit("h264_fwd\t%d\t%d\t%t\t%t", i, len(pkts), key, lost)
		}
		emit("h264_fwd_rejects\t%s", strings.Join(reasons, ","))
	}

	// 4. H.265 forwarding + RASL/RADL continuity
	hevcNAL := func(kind byte, first bool) []byte {
		b := byte(1)
		if first {
			b = 0x80
		}
		return []byte{kind << 1, 1, b}
	}
	hevcAP := func(nals ...[]byte) []byte {
		b := []byte{48 << 1, 1}
		for _, n := range nals {
			b = append(b, byte(len(n)>>8), byte(len(n)))
			b = append(b, n...)
		}
		return b
	}
	{
		var f h265ForwardFrame
		steps := []struct {
			pkt *rtp.Packet
			dt  time.Duration
		}{
			// Separate configuration units before IRAP (kind 19)
			{mkH264(7, 1, 90, true, hevcNAL(32, false)...), 0},
			{mkH264(7, 2, 180, true, hevcNAL(33, false)...), 1 * time.Millisecond},
			{mkH264(7, 3, 270, true, hevcNAL(34, false)...), 2 * time.Millisecond},
			{mkH264(7, 4, 360, true, hevcNAL(19, true)...), 3 * time.Millisecond},
			// Interleaved padding inside FU
			{mkH264(7, 5, 450, false, 98, 1, 0x81, 0x80), 4 * time.Millisecond},
			{mkPad(7, 6, 0), 5 * time.Millisecond},
			{mkH264(7, 7, 450, true, 98, 1, 0x41, 1), 6 * time.Millisecond},
			// Malformed: empty FU
			{mkH264(7, 8, 540, true, 98, 1, 0x93), 7 * time.Millisecond},
			// Suppressed later slice of rejected ts=540
			{mkH264(7, 9, 540, true, hevcNAL(19, true)...), 8 * time.Millisecond},
			// Recovery with AP containing VPS+SPS+PPS+CRA(21)
			{mkH264(7, 10, 630, true, hevcAP(hevcNAL(32, false), hevcNAL(33, false), hevcNAL(34, false), hevcNAL(21, true))...), 9 * time.Millisecond},
		}
		var craUnit []*rtp.Packet
		for i, st := range steps {
			pkts, key, lost := f.push(st.pkt, base.Add(st.dt))
			vcl, hasVCL := h265UnitVCLType(pkts)
			emit("h265_fwd\t%d\t%d\t%t\t%t\t%d\t%t", i, len(pkts), key, lost, vcl, hasVCL)
			if i == len(steps)-1 {
				craUnit = pkts
			}
		}
		// RASL/RADL handling on fresh vs existing continuity
		var fresh videoContinuity
		rasl := []*rtp.Packet{mkH264(7, 11, 720, true, hevcNAL(9, true)...)}
		radl := []*rtp.Packet{mkH264(7, 12, 810, true, hevcNAL(7, true)...)}
		trail := []*rtp.Packet{mkH264(7, 13, 900, true, hevcNAL(1, true)...)}
		okCRA := fresh.beginH265Frame(craUnit, true)
		outCRA, okT1 := fresh.translateH265(craUnit[0], base, true)
		okRASL := fresh.beginH265Frame(rasl, false)
		okRADL := fresh.beginH265Frame(radl, false)
		outRADL, okT2 := fresh.translateH265(radl[0], base.Add(10*time.Millisecond), false)
		okTrail := fresh.beginH265Frame(trail, false)
		outTrail, okT3 := fresh.translateH265(trail[0], base.Add(20*time.Millisecond), false)
		emit("h265_cont\t%t\t%t:%d\t%t\t%t:%t:%d\t%t:%t:%d",
			okCRA, okT1, outCRA.SequenceNumber, okRASL, okRADL, okT2, outRADL.SequenceNumber, okTrail, okT3, outTrail.SequenceNumber)
	}

	// 5. VP8 bounds & continuity + Audio continuity
	vp8Key := func(ssrc uint32, seq uint16, ts uint32, w, h uint16, pic uint16, tl0, key byte) *rtp.Packet {
		p := []byte{0x90, 0xe0, 0x80 | byte(pic>>8), byte(pic), tl0, key & 0x1f, 0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, byte(w), byte(w >> 8), byte(h), byte(h >> 8)}
		return &rtp.Packet{Header: rtp.Header{Version: 2, SSRC: ssrc, SequenceNumber: seq, Timestamp: ts, Marker: true}, Payload: p}
	}
	vp8Delta := func(ssrc uint32, seq uint16, ts uint32, pic uint16, tl0, key byte) *rtp.Packet {
		p := []byte{0x90, 0xe0, 0x80 | byte(pic>>8), byte(pic), tl0, key & 0x1f, 0x11, 0x00, 0x00, 0x01}
		return &rtp.Packet{Header: rtp.Header{Version: 2, SSRC: ssrc, SequenceNumber: seq, Timestamp: ts, Marker: true}, Payload: p}
	}
	{
		insp := vp8BoundsInspector{bounds: VideoBounds{1280, 720}}
		pkts := []*rtp.Packet{
			vp8Key(1, 1, 90, 640, 360, 10, 1, 1),
			vp8Delta(1, 2, 180, 11, 1, 1),
			vp8Key(1, 3, 270, 1920, 1080, 12, 2, 2),
			vp8Delta(1, 4, 360, 13, 2, 2),
			vp8Key(1, 5, 450, 1280, 720, 14, 3, 3),
		}
		for i, p := range pkts {
			emit("vp8_bounds\t%d\t%t", i, insp.accept(p))
		}
	}
	{
		var vc videoContinuity
		p1, ok1 := vc.translate(vp8Key(1, 100, 1000, 640, 360, 50, 5, 3), base)
		p2, ok2 := vc.translate(vp8Delta(1, 101, 4000, 51, 5, 3), base.Add(33*time.Millisecond))
		// Switch to SSRC 2: delta rejected, keyframe accepted with continuity offsets
		_, ok3 := vc.translate(vp8Delta(2, 500, 9000, 10, 1, 1), base.Add(66*time.Millisecond))
		p4, ok4 := vc.translate(vp8Key(2, 501, 12000, 640, 360, 11, 1, 1), base.Add(100*time.Millisecond))
		emit("vp8_cont\t%t:%d:%d\t%t:%d:%d\t%t\t%t:%d:%d:%x",
			ok1, p1.SequenceNumber, p1.Timestamp,
			ok2, p2.SequenceNumber, p2.Timestamp,
			ok3,
			ok4, p4.SequenceNumber, p4.Timestamp, p4.Payload[:6])
	}
	{
		var ac audioContinuity
		a1, ok1 := ac.translate(mkH264(10, 50, 4800, false, 1, 2, 3), 1, 48000, base, 0, false)
		_, ok2 := ac.translate(mkH264(11, 51, 5760, false, 1, 2, 3), 1, 48000, base.Add(20*time.Millisecond), 0, false)
		a3, ok3 := ac.translate(mkH264(11, 900, 1000, false, 1, 2, 3), 2, 48000, base.Add(40*time.Millisecond), 5760, true)
		emit("audio_cont\t%t:%d:%d\t%t\t%t:%d:%d",
			ok1, a1.SequenceNumber, a1.Timestamp, ok2, ok3, a3.SequenceNumber, a3.Timestamp)
	}

	// 5b. H.264 bounds inspector (Baseline 640x360 SPS/PPS + encrypted prefix)
	{
		ue := func(value uint32) string {
			n := value + 1
			var b strings.Builder
			for x := n; x > 1; x >>= 1 {
				b.WriteByte('0')
			}
			for bit := 31; bit >= 0; bit-- {
				if n>>bit == 0 {
					continue
				}
				for ; bit >= 0; bit-- {
					if n&(1<<bit) != 0 {
						b.WriteByte('1')
					} else {
						b.WriteByte('0')
					}
				}
			}
			return b.String()
		}
		packBits := func(bits string) []byte {
			bits += "1"
			out := make([]byte, (len(bits)+7)/8)
			for i, b := range bits {
				if b == '1' {
					out[i/8] |= 1 << (7 - i%8)
				}
			}
			return out
		}
		// 640x360: 40x23 MBs, crop bottom = (368-360)/2 = 4
		spsBits := ue(0) + ue(0) + ue(2) + ue(1) + "0" + ue(39) + ue(22) + "11" + "1" + ue(0) + ue(0) + ue(0) + ue(4) + "0"
		sps640 := append([]byte{0x67, 66, 0xe0, 31}, packBits(spsBits)...)
		pps0 := []byte{0x68, 0xce, 0x3c, 0x80}
		emit("h264_sps_preflight\t%t", preflightH264SPS(sps640))
		spsID, spsVal, spsErr := parseH264SPS(sps640, VideoBounds{1280, 720})
		ppsID, ppsVal, ppsErr := parseH264PPS(pps0)
		_, _, spsOverErr := parseH264SPS(sps640, VideoBounds{320, 240})
		emit("h264_params\t%t:%d:%d:%d\t%t:%d:%d:%d\t%t",
			spsErr == nil, spsID, spsVal.width, spsVal.height,
			ppsErr == nil, ppsID, ppsVal.sps, ppsVal.initialQP,
			spsOverErr != nil)
		emit("h264_prefix\t%t\t%t",
			validH264TemporalPrefix([]byte{0x0e, 0xc0, 0x80, 0x03, 0x00}),
			validH264TemporalPrefix([]byte{0x0e, 0x40, 0x80, 0x03, 0x00}))

		// H.264 bounds inspector: STAP-A + FU-A IDR + P-slice + out-of-bounds + encrypted push
		idrBits := ue(0) + ue(2) + ue(0) + "0000" + ue(0) + "00" + ue(0) + ue(1) + "10101010"
		idrNAL := append([]byte{0x65}, packBits(idrBits)...)
		pBits := ue(0) + ue(0) + ue(0) + "0001" + "00" + "0" + ue(0) + ue(1) + "10101010"
		pNAL := append([]byte{0x41}, packBits(pBits)...)
		stap := []byte{24, byte(len(sps640) >> 8), byte(len(sps640))}
		stap = append(stap, sps640...)
		stap = append(stap, byte(len(pps0)>>8), byte(len(pps0)))
		stap = append(stap, pps0...)
		mid := len(idrNAL) / 2
		fua1 := append([]byte{0x7c, 0x85}, idrNAL[1:mid]...)
		fua2 := append([]byte{0x7c, 0x45}, idrNAL[mid:]...)
		// 1920x1080 SPS (120x68 MBs, crop bottom=4)
		sps1080Bits := ue(0) + ue(0) + ue(2) + ue(1) + "0" + ue(119) + ue(67) + "11" + "1" + ue(0) + ue(0) + ue(0) + ue(4) + "0"
		sps1080 := append([]byte{0x67, 66, 0xe0, 40}, packBits(sps1080Bits)...)

		clearInsp := h264BoundsInspector{bounds: VideoBounds{1280, 720}}
		clearSteps := []*rtp.Packet{
			mkH264(1, 1, 90, false, stap...),
			mkH264(1, 2, 90, false, fua1...),
			mkH264(1, 3, 90, true, fua2...),
			mkH264(1, 4, 180, true, pNAL...),
			mkH264(1, 5, 270, true, sps1080...),
		}
		for i, pkt := range clearSteps {
			au, err := clearInsp.push(pkt, base.Add(time.Duration(i)*time.Millisecond))
			if err != nil {
				emit("h264_bounds_clear\t%d\terr", i)
			} else if au == nil {
				emit("h264_bounds_clear\t%d\tnone", i)
			} else {
				emit("h264_bounds_clear\t%d\tunit:%d:%t:%d:%d", i, len(au.packets), au.keyframe, au.width, au.height)
			}
		}

		encInsp := h264BoundsInspector{bounds: VideoBounds{1280, 720}, encrypted: true}
		cipherIDR := make([]byte, 40)
		for i := range cipherIDR {
			cipherIDR[i] = 0x65
		}
		cipherIDR[38] = 12
		cipherIDR[39] = 0
		encSteps := []*rtp.Packet{
			mkH264(1, 1, 90, false, sps640...),
			mkH264(1, 2, 90, false, pps0...),
			mkH264(1, 3, 90, false, 0x0e, 0xc0, 0x80, 0x03, 0x00),
			mkH264(1, 4, 90, true, cipherIDR...),
		}
		for i, pkt := range encSteps {
			au, err := encInsp.push(pkt, base.Add(time.Duration(i)*time.Millisecond))
			if err != nil {
				emit("h264_bounds_enc\t%d\terr", i)
			} else if au == nil {
				emit("h264_bounds_enc\t%d\tnone", i)
			} else {
				emit("h264_bounds_enc\t%d\tunit:%d:%t:%d:%d", i, len(au.packets), au.keyframe, au.width, au.height)
			}
		}
	}

	// 6. Video reorder buffer & adaptive wait
	for _, rtt := range []time.Duration{-1, 0, time.Millisecond, 25 * time.Millisecond, 26 * time.Millisecond, 100 * time.Millisecond, 500 * time.Millisecond, 1150 * time.Millisecond, 2 * time.Second} {
		emit("adaptive_wait\t%d\t%d", rtt.Nanoseconds(), adaptiveVideoRepairWait(rtt).Nanoseconds())
	}
	{
		var q videoReorder
		var seqs []string
		collect := func(p *rtp.Packet, _ string) {
			seqs = append(seqs, fmt.Sprintf("%d", p.SequenceNumber))
		}
		q.push(mkH264(1, 65534, 1, false, 1, 2), pion.MimeTypeVP8, base, collect)
		q.push(mkH264(1, 0, 3, false, 1, 2), pion.MimeTypeVP8, base, collect)
		q.push(mkH264(1, 2, 5, false, 1, 2), pion.MimeTypeVP8, base.Add(50*time.Millisecond), collect)
		d1 := q.deadline().Sub(base).Nanoseconds()
		q.applyRepairWait(q.epoch, adaptiveVideoRepairWait(50*time.Millisecond), base.Add(60*time.Millisecond), base.Add(70*time.Millisecond))
		d2 := q.deadline().Sub(base).Nanoseconds()
		q.push(mkH264(1, 65535, 2, false, 1, 2), pion.MimeTypeVP8, base.Add(80*time.Millisecond), collect)
		d3 := q.deadline().Sub(base).Nanoseconds()
		q.flush(base.Add(349*time.Millisecond), false, collect)
		nBefore := len(seqs)
		q.flush(base.Add(350*time.Millisecond), false, collect)
		emit("reorder\t%d\t%d\t%d\t%d\t%s\t%d", d1, d2, d3, nBefore, strings.Join(seqs, ","), len(q.pending))
	}

	// 7. GOP cache
	{
		var c gopCache
		k := []*rtp.Packet{mkH264(5, 65535, 90, false, 0x67, 1), mkH264(5, 0, 90, true, 0x65, 2)}
		d := []*rtp.Packet{mkH264(5, 1, 180, true, 0x41, 3)}
		next := mkH264(5, 2, 270, true, 0x41, 4)
		c.observe(pion.MimeTypeH264, k, true, false, base)
		c.observe(pion.MimeTypeH264, d, false, false, base.Add(16*time.Millisecond))
		u, pk, by := c.size()
		snapOK := len(c.snapshotBefore(base.Add(32*time.Millisecond), next, pion.MimeTypeH264))
		snapBadSeq := len(c.snapshotBefore(base.Add(32*time.Millisecond), mkH264(5, 3, 270, true, 0x41, 4), pion.MimeTypeH264))
		snapBadMime := len(c.snapshotBefore(base.Add(32*time.Millisecond), next, pion.MimeTypeH265))
		stale := c.servable(base.Add(16*time.Millisecond+gopCacheLiveness+time.Millisecond), pion.MimeTypeH264)
		c.observe(pion.MimeTypeH264, []*rtp.Packet{next}, false, true, base.Add(32*time.Millisecond))
		afterLost := c.servable(base.Add(32*time.Millisecond), pion.MimeTypeH264)
		emit("gop_cache\t%d:%d:%d\t%d\t%d\t%d\t%t\t%t", u, pk, by, snapOK, snapBadSeq, snapBadMime, stale, afterLost)

		// injectGOP scenarios (slow drain, H.264 fresh, H.265 refill dropping RASL, partial keyframe failure)
		mkInjectSlot := func(bitrate int) (*Router, *pubSlot) {
			r := NewRouter(nil)
			tr, _ := pion.NewTrackLocalStaticRTP(pion.RTPCodecCapability{MimeType: pion.MimeTypeH264, ClockRate: 90000}, "v", "s")
			pacer := &mediaPacer{streams: make(map[uint32]*pacedStream), bitrate: bitrate}
			reg := &mediaEgressRegistry{}
			es := &mediaEgressStream{active: true, registry: reg, pacer: pacer}
			slot := &pubSlot{track: tr, egress: es, backfilling: true}
			return r, slot
		}
		h264Units := []gopUnit{
			{packets: []*rtp.Packet{mkH264(5, 10, 90, false, 24, 0, 2, 0x67, 1, 0, 2, 0x68, 1), mkH264(5, 11, 90, true, 0x65, 2)}, bytes: 40, keyframe: true},
			{packets: []*rtp.Packet{mkH264(5, 12, 180, true, 0x41, 3)}, bytes: 14, keyframe: false},
		}
		// 0: drain exceeds gopCacheMaxDrain
		r0, slot0 := mkInjectSlot(100)
		s0, a0 := r0.injectGOP(slot0, MediaTicketForGolden(SlotCam), pion.MimeTypeH264, h264Units, base)
		emit("inject_gop\t0\t%t:%t\t%d\t%d", s0, a0, len(slot0.backfill), slot0.videoContinuity.sequence)
		// 1: H.264 fresh viewer
		r1, slot1 := mkInjectSlot(8_000_000)
		s1, a1 := r1.injectGOP(slot1, MediaTicketForGolden(SlotCam), pion.MimeTypeH264, h264Units, base)
		emit("inject_gop\t1\t%t:%t\t%d:%d\t%d", s1, a1, len(slot1.backfill), slot1.backfill[0].packet.SequenceNumber, slot1.videoContinuity.sequence)
		// 2: H.265 refill dropping RASL and keeping RADL
		r2, slot2 := mkInjectSlot(8_000_000)
		slot2.videoContinuity = videoContinuity{seen: true, ssrc: 7, sequence: 9, timestamp: 900}
		hevcUnits := []gopUnit{
			{packets: []*rtp.Packet{mkH264(7, 10, 900, true, hevcAP(hevcNAL(32, false), hevcNAL(33, false), hevcNAL(34, false), hevcNAL(21, true))...)}, bytes: 40, keyframe: true},
			{packets: []*rtp.Packet{mkH264(7, 11, 990, true, hevcNAL(9, true)...)}, bytes: 15, keyframe: false},
			{packets: []*rtp.Packet{mkH264(7, 12, 1080, true, hevcNAL(7, true)...)}, bytes: 15, keyframe: false},
		}
		s2, a2 := r2.injectGOP(slot2, MediaTicketForGolden(SlotCam), pion.MimeTypeH265, hevcUnits, base)
		emit("inject_gop\t2\t%t:%t\t%d:%d\t%d", s2, a2, len(slot2.backfill), slot2.backfill[0].packet.SequenceNumber, slot2.videoContinuity.sequence)
		// 3: Partial keyframe admission failure (packet 0 admitted, packet 1 denied)
		r3, slot3 := mkInjectSlot(8_000_000)
		admitCount := 0
		t3 := MediaTicketForGolden(SlotCam)
		t3.guard = func(_ MediaDelivery, commit func() error) error {
			admitCount++
			if admitCount == 1 {
				return commit()
			}
			return nil
		}
		s3, a3 := r3.injectGOP(slot3, t3, pion.MimeTypeH264, h264Units, base)
		emit("inject_gop\t3\t%t:%t\t%t\t%d", s3, a3, slot3.videoContinuity.pendingEpoch, slot3.videoContinuity.sequence)
	}

	// 8. Media timing: NTP/RTP math, SourceTimingTable, EgressTiming
	ntpBase := uint64(0xee7d5acecf557fff)
	for _, d := range []time.Duration{0, time.Millisecond, -time.Millisecond, 1500 * time.Millisecond, -90 * time.Second, time.Duration(-1 << 63)} {
		added := ntpAdd(ntpBase, d)
		diff := ntpDuration(added, ntpBase)
		emit("ntp_math\t%d\t%016x\t%d", d.Nanoseconds(), added, diff.Nanoseconds())
	}
	for _, d := range []time.Duration{0, time.Millisecond, -time.Millisecond, 33333 * time.Microsecond, 30 * time.Hour} {
		emit("rtp_ticks\t%d\t%d\t%d", d.Nanoseconds(), rtpTicks(d, 90000), rtpTicks(d, 48000))
	}
	emit("server_ntp\t%016x", serverNTP(base))
	{
		var table sourceTimingTable
		o1, o2 := new(int), new(int)
		table.bind("pub", 1, o1)
		table.bind("pub", 2, o2)
		ntp0 := uint64(0xee000000) << 32
		ok1 := table.observe("pub", o1, &rtcp.SenderReport{SSRC: 1, NTPTime: ntp0, RTPTime: 1000}, 90000, base)
		ok2 := table.observe("pub", o2, &rtcp.SenderReport{SSRC: 2, NTPTime: ntp0, RTPTime: 777777}, 90000, base)
		// Reordered report rejected
		okReord := table.observe("pub", o1, &rtcp.SenderReport{SSRC: 1, NTPTime: ntp0 - (1 << 32), RTPTime: 500}, 90000, base.Add(time.Second))
		// Clock step back with advancing RTP accepted
		okStep := table.observe("pub", o1, &rtcp.SenderReport{SSRC: 1, NTPTime: ntp0 - (1 << 32), RTPTime: 91000}, 90000, base.Add(time.Second))
		// Reset o1 to ntp0 for preservingOffset check
		o3 := new(int)
		table.bind("pub", 1, o3)
		_ = table.observe("pub", o3, &rtcp.SenderReport{SSRC: 1, NTPTime: ntp0, RTPTime: 1000}, 90000, base)
		off, okOff := table.preservingOffset("pub", 1, 5000, 2, 777777+2*90000, base)
		eq := table.outputMappingsEqual("pub", 1, 5000, 2, off, base)
		emit("src_timing\t%t\t%t\t%t\t%t\t%d:%t\t%t", ok1, ok2, okReord, okStep, off, okOff, eq)

		// EgressTiming generations, holdoff, fallback, reception RTT
		r := NewRouter(nil)
		r.JoinChannel(1, "pub")
		r.JoinChannel(1, "viewer")
		_, _ = r.claimSlot("pub", SlotMic)
		r.mu.RLock()
		delivery := r.mediaOutputLocked("pub", "viewer", SlotMic, false, nil).delivery
		r.mu.RUnlock()
		ro1, ro2 := new(int), new(int)
		r.sourceTiming.bind("pub", 1, ro1)
		r.sourceTiming.bind("pub", 2, ro2)
		r.sourceTiming.observe("pub", ro1, &rtcp.SenderReport{SSRC: 1, NTPTime: ntp0 | 0x12345678, RTPTime: 0}, 48000, base)
		r.sourceTiming.observe("pub", ro2, &rtcp.SenderReport{SSRC: 2, NTPTime: ntp0 | 0x12345678, RTPTime: 1_000_000}, 48000, base)
		es := &mediaEgressStream{active: true}
		es.timing.observeSent(&rtp.Header{SSRC: 99, Timestamp: 480}, 10, &mediaTicket{router: r, delivery: delivery, timingSSRC: 1, timingTimestamp: 480}, base)
		sr1, gen1, okSR1 := es.senderReport(48000, base)
		c1 := es.timing.commitReport(sr1, gen1, base)
		es.timing.observeReception(rtcp.ReceptionReport{SSRC: 99, LastSenderReport: uint32((sr1.NTPTime >> 16) & 0xffffffff), Delay: 6554}, base.Add(150*time.Millisecond))
		rtt, _ := es.timing.roundTrip()
		// Discontinuous switch to source 2
		es.timing.observeSent(&rtp.Header{SSRC: 99, Timestamp: 960}, 10, &mediaTicket{router: r, delivery: delivery, timingSSRC: 2, timingTimestamp: 1_000_480}, base.Add(20*time.Millisecond))
		_, _, okHold := es.senderReport(48000, base.Add(30*time.Millisecond))
		at2 := base.Add(20*time.Millisecond + timingGenerationHoldoff)
		sr2, gen2, okSR2 := es.senderReport(48000, at2)
		emit("egress_timing\t%t:%d:%016x:%d:%t\t%d\t%t\t%t:%d:%d",
			okSR1, gen1, sr1.NTPTime, sr1.RTPTime, c1, rtt.Nanoseconds(), okHold, okSR2, gen2, sr2.RTPTime)
	}

	// 9. Upstream timing diagnostics
	{
		extID := timingExtensionID(&interceptor.StreamInfo{RTPHeaderExtensions: []interceptor.RTPHeaderExtension{{ID: 3, URI: timingTransportURI}}})
		dupID := timingExtensionID(&interceptor.StreamInfo{RTPHeaderExtensions: []interceptor.RTPHeaderExtension{{ID: 3, URI: timingTransportURI}, {ID: 4, URI: timingTransportURI}}})
		fb := &rtcp.TransportLayerCC{
			Header:     rtcp.Header{Count: rtcp.FormatTCC, Type: rtcp.TypeTransportSpecificFeedback},
			SenderSSRC: 10, MediaSSRC: 999, BaseSequenceNumber: 65535, PacketStatusCount: 3, ReferenceTime: 0xffffff, FbPktCount: 255,
			PacketChunks: []rtcp.PacketStatusChunk{&rtcp.StatusVectorChunk{Type: rtcp.TypeTCCStatusVectorChunk, SymbolSize: 1, SymbolList: []uint16{1, 0, 2}}},
			RecvDeltas:   []*rtcp.RecvDelta{{Type: 1, Delta: 250}, {Type: 2, Delta: -500}},
		}
		row, budget, err := copyTimingFeedback(fb)
		emit("twcc_copy\t%d\t%d\t%v\t%d\t%04x\t%v", extID, dupID, err == nil, budget, row.Chunks[0], row.DeltasUS)

		badTWCC := []*rtcp.TransportLayerCC{
			// nonquantized delta
			{PacketStatusCount: 1, PacketChunks: []rtcp.PacketStatusChunk{&rtcp.RunLengthChunk{Type: rtcp.TypeTCCRunLengthChunk, PacketStatusSymbol: 1, RunLength: 1}}, RecvDeltas: []*rtcp.RecvDelta{{Type: 1, Delta: 251}}},
			// zero run
			{PacketStatusCount: 1, PacketChunks: []rtcp.PacketStatusChunk{&rtcp.RunLengthChunk{Type: rtcp.TypeTCCRunLengthChunk, PacketStatusSymbol: 1, RunLength: 0}}, RecvDeltas: []*rtcp.RecvDelta{{Type: 1, Delta: 250}}},
			// missing delta
			{PacketStatusCount: 2, PacketChunks: []rtcp.PacketStatusChunk{&rtcp.RunLengthChunk{Type: rtcp.TypeTCCRunLengthChunk, PacketStatusSymbol: 1, RunLength: 2}}, RecvDeltas: []*rtcp.RecvDelta{{Type: 1, Delta: 250}}},
			// bad one-bit symbol
			{PacketStatusCount: 1, PacketChunks: []rtcp.PacketStatusChunk{&rtcp.StatusVectorChunk{Type: rtcp.TypeTCCStatusVectorChunk, SymbolSize: 0, SymbolList: []uint16{2}}}, RecvDeltas: []*rtcp.RecvDelta{{Type: 2, Delta: -250}}},
		}
		for i, bad := range badTWCC {
			_, _, berr := copyTimingFeedback(bad)
			emit("twcc_err\t%d\t%s", i, berr.Error())
		}

		s := &upstreamTimingSession{
			scope:      StreamTimingRequest{StreamRouteRequest: StreamRouteRequest{SSRC: 42, Generation: 7, RouteToken: "tok"}, PeerID: "p1", IngressStartedAt: 1000},
			started:    base,
			done:       make(chan struct{}),
			reason:     "recording",
			readStages: newUpstreamReadStageState(),
			bytes:      upstreamReadStageBudget,
		}
		h := rtp.Header{Version: 2, SSRC: 42, SequenceNumber: 65535}
		_ = h.SetExtension(3, []byte{0xff, 0xff})
		s.recordRTP(h, 3, base.Add(10*time.Millisecond))
		idx := s.beginFeedback([]rtcp.Packet{fb}, base.Add(20*time.Millisecond))
		unsettledJSON, _ := json.Marshal(s.snapshot(base.Add(22 * time.Millisecond)))
		emit("upstream_diag_json\tunsettled\t%s", string(unsettledJSON))
		s.endFeedback(idx, 28, nil, base.Add(25*time.Millisecond))
		s.beginReadStage(1, "ordinary", time.Time{}, base.Add(5*time.Millisecond))
		s.endReadStage(1, "ordinary", base.Add(5*time.Millisecond), base.Add(30*time.Millisecond), "packet")
		s.stop("complete", base.Add(50*time.Millisecond))
		snap := s.snapshot(base.Add(60 * time.Millisecond))
		emit("upstream_diag\t%s\t%t\t%t\t%d\t%d\t%d\t%d\t%d:%d",
			snap.Reason, snap.Settled, snap.Complete, snap.RTPCount, snap.FeedbackCount, snap.BudgetBytes,
			len(snap.ReadStages.Rows), snap.ReadStages.Read.Count, snap.ReadStages.Read.MaxUS)
		settledDataJSON, _ := json.Marshal(snap)
		emit("upstream_diag_json\tsettled_data\t%s", string(settledDataJSON))
		s.expire()
		expiredJSON, _ := json.Marshal(s.snapshot(base.Add(70 * time.Millisecond)))
		emit("upstream_diag_json\texpired\t%s", string(expiredJSON))

		sEmpty := &upstreamTimingSession{
			scope:      StreamTimingRequest{StreamRouteRequest: StreamRouteRequest{SSRC: 42, Generation: 8, RouteToken: "empty"}, PeerID: "p2", IngressStartedAt: 2000},
			started:    base,
			done:       make(chan struct{}),
			reason:     "recording",
			readStages: newUpstreamReadStageState(),
			bytes:      upstreamReadStageBudget,
		}
		sEmpty.stop("complete", base.Add(15*time.Millisecond))
		settledEmptyJSON, _ := json.Marshal(sEmpty.snapshot(base.Add(20 * time.Millisecond)))
		emit("upstream_diag_json\tsettled_empty\t%s", string(settledEmptyJSON))
	}

	// 10. Media pacer & egress
	{
		reg := &mediaEgressRegistry{}
		s := &mediaEgressStream{active: true, registry: reg}
		s.outputSSRC.Store(500)
		pkt := mkH264(500, 10, 900, true, 0x65, 1, 2, 3)
		pkt.CSRC = []uint32{77}
		prepared, okPrep := s.prepare(pkt, MediaTicketForGolden(SlotCam))
		var restoredCSRC []uint32
		n, reason, err := s.writeResultKind(&prepared.Header, prepared.Payload, nil, interceptor.RTPWriterFunc(func(h *rtp.Header, p []byte, _ interceptor.Attributes) (int, error) {
			restoredCSRC = append([]uint32(nil), h.CSRC...)
			return h.MarshalSize() + len(p), nil
		}), mediaPacketPrimary)
		// Repair key extraction
		ps := &pacedStream{rtxSSRC: 600}
		rtxHdr := prepared.Header
		rtxHdr.SSRC = 600
		rk := queuedRepairKey(ps, &rtxHdr, []byte{0x00, 0x0a, 0x99})
		// Invalid ticket & inactive stream
		_, rInvalid, _ := s.writeResultKind(&rtp.Header{SSRC: 500}, []byte{1}, nil, nil, mediaPacketPrimary)
		// Backoff failure progression
		f1, okB1 := s.backOff(false)
		f2, okB2 := s.backOff(false)
		s.stop()
		_, rInactive, _ := s.writeResultKind(&prepared.Header, prepared.Payload, nil, nil, mediaPacketPrimary)
		emit("media_egress\t%t:%d:%d\t%d:%d:%v:%v\t%d:%d\t%d\t%d:%t:%d:%t\t%d",
			okPrep, prepared.CSRC[0], prepared.CSRC[1], n, reason, err == nil, restoredCSRC,
			rk.ticket, rk.sequence, rInvalid, f1, okB1, f2, okB2, rInactive)
	}
	{
		p := &mediaPacer{streams: make(map[uint32]*pacedStream), bitrate: 800_000}
		d0 := p.videoDrain(0)
		d1 := p.videoDrain(15000)
		p.SetTargetBitrate(0)
		dZero := p.videoDrain(1)
		p.SetTargetBitrate(800_000)
		// Populate 6 of 10 bins with 15000 bytes each => 150 KB/s > 1.2 * 100 KB/s => overloaded
		p.advanceInputLocked(base)
		for i := 0; i < 6; i++ {
			p.advanceInputLocked(base.Add(time.Duration(i) * mediaInputBin))
			p.inputBins[p.inputBin] = 15000
		}
		overloaded := p.sourceOverloadedLocked(base.Add(5*mediaInputBin), float64(p.bitrate)/8)
		emit("media_pacer\t%d\t%d\t%d\t%t", d0.Nanoseconds(), d1.Nanoseconds(), dZero.Nanoseconds(), overloaded)

		// Live MediaPacer tick/drain: video primary + RTX coalescing + audio lane
		dp := newMediaPacer()
		dp.SetTargetBitrate(10_000_000)
		var vidMu sync.Mutex
		var vidSent []rtp.Header
		vidDone := make(chan struct{}, 2)
		audDone := make(chan rtp.Header, 1)
		dp.AddStream(11, interceptor.RTPWriterFunc(func(h *rtp.Header, payload []byte, _ interceptor.Attributes) (int, error) {
			cp := h.Clone()
			vidMu.Lock()
			vidSent = append(vidSent, cp)
			vidMu.Unlock()
			vidDone <- struct{}{}
			return h.MarshalSize() + len(payload), nil
		}))
		dp.AddStream(33, interceptor.RTPWriterFunc(func(h *rtp.Header, payload []byte, _ interceptor.Attributes) (int, error) {
			audDone <- h.Clone()
			return h.MarshalSize() + len(payload), nil
		}))
		dp.mu.Lock()
		dp.streams[11].twccID = 3
		dp.streams[33].audio = true
		dp.rtxSequences = map[uint32]*mediaRTXSequence{22: {next: 500}}
		dp.mu.Unlock()
		dp.addRTX(11, 22)
		// Enqueue primary video, RTX repair, and duplicate RTX repair (coalesced)
		primHdr := &rtp.Header{Version: 2, SSRC: 11, SequenceNumber: 1, Timestamp: 90, CSRC: []uint32{0, 99}}
		rtxHdr := &rtp.Header{Version: 2, SSRC: 22, SequenceNumber: 0, Timestamp: 90, CSRC: []uint32{0, 99}}
		rtxPayload := []byte{0x00, 0x01, 0xaa, 0xbb}
		_, _ = dp.Write(primHdr, make([]byte, 20), nil)
		_, _ = dp.Write(rtxHdr, rtxPayload, nil)
		_, _ = dp.Write(rtxHdr, rtxPayload, nil)
		_, _ = dp.Write(&rtp.Header{Version: 2, SSRC: 33, SequenceNumber: 7, Timestamp: 960}, []byte{1, 2, 3, 4}, nil)
		<-vidDone
		<-vidDone
		audHdr := <-audDone
		_ = dp.Close()
		diag := dp.diagnosticSnapshot(base)
		v0Ext := vidSent[0].GetExtension(3)
		v1Ext := vidSent[1].GetExtension(3)
		v0TWCC := uint16(v0Ext[0])<<8 | uint16(v0Ext[1])
		v1TWCC := uint16(v1Ext[0])<<8 | uint16(v1Ext[1])
		emit("media_pacer_drain\t%d:%d:%d\t%d:%d:%d\t%d:%d\t%d:%d:%d",
			vidSent[0].SSRC, vidSent[0].SequenceNumber, v0TWCC,
			vidSent[1].SSRC, vidSent[1].SequenceNumber, v1TWCC,
			audHdr.SSRC, audHdr.SequenceNumber,
			diag.SentPackets, diag.SentBytes, diag.CoalescedRepairs)
	}

	// 11. Video watch state machine & startup sequencing
	{
		r := NewRouter(nil)
		r.JoinChannel(1, "pub")
		r.JoinChannel(1, "subA")
		r.JoinChannel(1, "subB")
		gen1, err1 := r.PublishVideoWithFormats("pub", SlotScreen, 0, true, "source", []string{"vp8", "h264", "h265"}, 120, 1)
		sessA := r.VideoWatchSession("subA")
		sessB := r.VideoWatchSession("subB")
		stA1, eA1 := r.WatchVideoWithFormats("subA", "pub", SlotScreen, gen1, 1, sessA, true, []string{"vp8", "h264", "h265"}, 120)
		stA1Dup, eA1Dup := r.WatchVideoWithFormats("subA", "pub", SlotScreen, gen1, 1, sessA, true, []string{"vp8", "h264", "h265"}, 120)
		stA2, eA2 := r.WatchVideoWithFormats("subA", "pub", SlotScreen, gen1, 2, sessA, true, []string{"vp8", "h264", "h265"}, 120)
		stB1, eB1 := r.WatchVideoWithFormats("subB", "pub", SlotScreen, gen1, 1, sessB, true, []string{"vp8", "h264"}, 0)
		pubsForPub := r.VideoPublications("pub")
		pubsForSub := r.VideoPublications("subA")
		watching, watchers := r.videoWatchPairs("pub")
		qLowErr := r.SetStreamVideoQuality("subA", "pub", SlotScreen, gen1, sessA, "low")
		qHighErr := r.SetStreamVideoQuality("subA", "pub", SlotScreen, gen1, sessA, "high")
		// Stop subB -> codec upgrades back to h265
		_, _ = r.WatchVideoWithFormats("subB", "pub", SlotScreen, gen1, 2, sessB, false, []string{"vp8", "h264"}, 0)
		pubsAfterStop := r.VideoPublications("pub")
		// Stale revision rejected
		_, eStale := r.WatchVideoWithFormats("subB", "pub", SlotScreen, gen1, 1, sessB, true, []string{"vp8"}, 0)
		emit("watch_pub\t%d:%t\t%d:%d\t%t:%t\t%t:%t\t%t:%t\t%t:%t",
			gen1, err1 == nil, sessA, sessB, stA1, eA1 == nil, stA1Dup, eA1Dup == nil, stA2, eA2 == nil, stB1, eB1 == nil)
		emit("watch_view\t%d:%t:%s:%d\t%t:%v\t%d:%d\t%t:%t\t%s:%d\t%t",
			*pubsForPub[0].ViewerCount, *pubsForPub[0].UploadActive, pubsForPub[0].Codec, pubsForPub[0].HEVCLevelID,
			pubsForSub[0].ViewerCount == nil, pubsForSub[0].Viewers,
			len(watching), len(watchers),
			qLowErr != nil, qHighErr == nil,
			pubsAfterStop[0].Codec, pubsAfterStop[0].HEVCLevelID,
			errors.Is(eStale, ErrVideoWatch))
		emit("watch_helpers\t%s\t%s\t%s\t%s\t%v\t%v\t%v",
			watchSlot(SlotCam), watchSlot(SlotScreen), watchSlot(SlotScreenAudio), watchSlot(SlotMic),
			layerFallback("f"), layerFallback("h"), layerFallback("q"))
	}

	// 12. Opus per-channel SDP fmtp rewriting
	{
		cfgs := []ChannelAudio{
			{},
			{Bitrate: 0, FEC: true, DTX: false, Stereo: false},
			{Bitrate: 64000, FEC: true, DTX: true, Stereo: false},
			{Bitrate: 96000, FEC: false, DTX: false, Stereo: true},
			{Bitrate: 128000, FEC: true, DTX: false, Stereo: true},
		}
		for i, c := range cfgs {
			emit("opus_cfg\t%d\t%t\t%t\t%s", i, c.IsZero(), c.IsMusic(), c.fmtp())
		}
		sdpCRLF := "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111 9\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10;useinbandfec=1\r\na=rtpmap:9 G722/8000\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 VP8/90000\r\n"
		sdpInsert := "v=0\nm=audio 9 UDP/TLS/RTP/SAVPF 111\na=rtpmap:111 opus/48000/2\nm=audio 9 UDP/TLS/RTP/SAVPF 109\na=rtpmap:109 opus/48000/2\na=fmtp:109 old=1\n"
		r1 := RewriteOpusFMTP(sdpCRLF, ChannelAudio{Bitrate: 128000, FEC: true, Stereo: true})
		r2 := RewriteOpusFMTP(sdpInsert, ChannelAudio{Bitrate: 48000, DTX: true})
		emit("opus_sdp\t0\t%s", strings.ReplaceAll(strings.ReplaceAll(r1, "\r", "\\r"), "\n", "\\n"))
		emit("opus_sdp\t1\t%s", strings.ReplaceAll(strings.ReplaceAll(r2, "\r", "\\r"), "\n", "\\n"))
	}

	// 13. Remote ICE SSRF policy
	{
		for i, bad := range []string{"not-a-cidr", "10.0.0.0/33", "::ffff:10.0.0.0/104"} {
			_, err := remoteICEPolicy([]string{bad}, false)
			emit("ice_bad_cidr\t%d\t%t", i, err != nil)
		}
		polDefault, _ := remoteICEPolicy(nil, false)
		polLoop, _ := remoteICEPolicy(nil, true)
		polAllow, _ := remoteICEPolicy([]string{"10.0.0.0/8", "fc00::/7", "100.64.0.0/10"}, false)
		ips := []string{
			"8.8.8.8",
			"127.0.0.1",
			"10.1.2.3",
			"100.64.0.1",
			"169.254.169.254",
			"224.0.0.1",
			"240.0.0.1",
			"0.0.0.1",
			"2606:4700:4700::1111",
			"::1",
			"fd00::1",
			"fe80::1",
			"ff02::1",
			"64:ff9b::7f00:1",
			"64:ff9b::808:808",
			"64:ff9b:1::808:808",
			"2002:a00:1::1",
			"2002:808:808::1",
			"2001:0::ffff:ffff:80ff:fffe",
			"2001:0::ffff:ffff:f7f7:f7f7",
		}
		for _, ipStr := range ips {
			ip := net.ParseIP(ipStr)
			emit("ice_ip\t%s\t%t\t%t\t%t", ipStr, polDefault(ip), polLoop(ip), polAllow(ip))
		}
	}

	// 14. Echo scope & Whisper scope
	{
		r := NewRouter(nil)
		r.SetEchoChannel(99)
		r.JoinChannel(99, "echoA")
		r.JoinChannel(99, "echoB")
		r.JoinChannel(1, "alice")
		r.JoinChannel(1, "bob")
		r.JoinChannel(2, "carol")
		r.mu.Lock()
		epA := r.echoMembers["echoA"]
		epB := r.echoMembers["echoB"]
		pubSame := r.echoPublisherAllowedLocked("echoA", "echoA")
		pubCross := r.echoPublisherAllowedLocked("echoA", "echoB")
		pubNorm := r.echoPublisherAllowedLocked("alice", "bob")
		dSelf := MediaDelivery{SenderID: "echoA", RecipientID: "echoA", EchoEpoch: epA}
		dCross := MediaDelivery{SenderID: "echoA", RecipientID: "echoB", EchoEpoch: epA}
		dTap := MediaDelivery{SenderID: "echoA", RecipientID: "echoA", EchoEpoch: epA, Tap: true}
		dStale := MediaDelivery{SenderID: "echoA", RecipientID: "echoA", EchoEpoch: epA + 1}
		dNorm := MediaDelivery{SenderID: "alice", RecipientID: "bob", EchoEpoch: 0}
		dNormToEcho := MediaDelivery{SenderID: "alice", RecipientID: "echoA", EchoEpoch: 0}
		r.echoScopeMu.RLock()
		allowRes := []bool{
			r.echoAllowedLocked(dSelf),
			r.echoAllowedLocked(dCross),
			r.echoAllowedLocked(dTap),
			r.echoAllowedLocked(dStale),
			r.echoAllowedLocked(dNorm),
			r.echoAllowedLocked(dNormToEcho),
		}
		r.echoScopeMu.RUnlock()
		r.mu.Unlock()
		emit("echo_scope\t%t:%t\t%t:%t:%t\t%v", epA > 0, epB > 0 && epB != epA, pubSame, pubCross, pubNorm, allowRes)

		r.SetWhisper("alice", []string{"carol"}, nil, true)
		r.SetWhisper("echoA", []string{"carol"}, nil, true)
		r.mu.RLock()
		r.whisperScopeMu.RLock()
		wAlice := r.whisperScopes["alice"]
		wEcho := r.whisperScopes["echoA"]
		wChecks := []bool{
			r.whisperAllowedLocked(MediaDelivery{SenderID: "alice", RecipientID: "carol", Slot: SlotMic, Whisper: true, WhisperRevision: wAlice.revision}),
			r.whisperAllowedLocked(MediaDelivery{SenderID: "alice", RecipientID: "bob", Slot: SlotMic, Whisper: true, WhisperRevision: wAlice.revision}),
			r.whisperAllowedLocked(MediaDelivery{SenderID: "alice", RecipientID: "carol", Slot: SlotMic, Whisper: true, WhisperRevision: wAlice.revision, Tap: true}),
			r.whisperAllowedLocked(MediaDelivery{SenderID: "alice", RecipientID: "carol", Slot: SlotMic, Whisper: true, WhisperRevision: wAlice.revision + 1}),
			r.whisperAllowedLocked(MediaDelivery{SenderID: "echoA", RecipientID: "carol", Slot: SlotMic, Whisper: false, WhisperRevision: wEcho.revision}),
		}
		r.whisperScopeMu.RUnlock()
		r.mu.RUnlock()
		emit("whisper_scope\t%t:%d\t%t:%d\t%v", wAlice.active, wAlice.revision, wEcho.active, wEcho.revision, wChecks)
	}

	// 15. Publisher access SDP sanitizeOffer
	{
		r := NewRouter(nil)
		tr, _ := pion.NewTrackLocalStaticRTP(pion.RTPCodecCapability{MimeType: pion.MimeTypeOpus, ClockRate: 48000}, "noxa-track-keep", "noxa-stream-keep")
		r.pubTracks["sub"] = map[string]*pubTrack{"pub": {audio: map[string]*pubSlot{SlotMic: {track: tr}}, video: map[string]*pubSlot{}}}
		offer := "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=msid:noxa-stream-keep noxa-track-keep\r\na=ssrc:1 msid:noxa-stream-keep noxa-track-keep\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=msid:noxa-stream-stale noxa-track-stale\r\na=ssrc:2 msid:noxa-stream-stale noxa-track-stale\r\na=ssrc-group:FID 2 3\r\na=sendonly\r\n"
		unann := r.unannouncedOutputs("sub", offer)
		san, removed := r.sanitizeOffer("sub", offer)
		emit("sanitize_offer\t%d\t%t\t%s", unann, removed, strings.ReplaceAll(strings.ReplaceAll(san, "\r", "\\r"), "\n", "\\n"))
	}

	// 16. Video limits validation & token bucket
	{
		for i, tc := range []struct {
			bps int
			b   VideoBounds
		}{
			{0, VideoBounds{}},
			{-1, VideoBounds{}},
			{100_000_001, VideoBounds{}},
			{8_000_000, VideoBounds{1280, 720}},
			{8_000_000, VideoBounds{1280, 0}},
		} {
			err := validateVideoLimits(tc.bps, tc.b)
			emit("video_limits_val\t%d\t%t", i, err == nil)
		}
		r := NewRouter(nil)
		r.JoinChannel(1, "pub")
		_ = r.SetVideoLimits(8000, VideoBounds{1280, 720})
		pol1 := r.videoPolicySnapshot()
		// 8000 bps = 1000 B/s burst capacity
		okA := r.allowVideoPacket("pub", 600, base)
		okB := r.allowVideoPacket("pub", 500, base)
		okC := r.allowVideoPacket("pub", 500, base.Add(200*time.Millisecond))
		okD := r.allowVideoPacket("ghost", 10, base)
		emit("video_limits_bkt\t%d:%d\t%t\t%t\t%t\t%t", pol1.revision, pol1.boundsRevision, okA, okB, okC, okD)
	}

	// 17. Bounded TWCC feedback & NACK receipt filter
	{
		fb := &rtcp.TransportLayerCC{
			BaseSequenceNumber: 65534,
			PacketStatusCount:  4,
			PacketChunks: []rtcp.PacketStatusChunk{
				&rtcp.RunLengthChunk{PacketStatusSymbol: 1, RunLength: 2},
				&rtcp.StatusVectorChunk{SymbolSize: 1, SymbolList: []uint16{1, 0, 2, 1}},
			},
		}
		bZero := boundedTransportFeedback(fb, 0)
		bShort := boundedTransportFeedback(fb, 3)
		bWrap := boundedTransportFeedback(fb, 65538) // lastSent = 1, distance = 1 - 65534 = 3, count = 4 <= 4
		vecLen := 0
		if bWrap != nil {
			vecLen = len(bWrap.PacketChunks[1].(*rtcp.StatusVectorChunk).SymbolList)
		}
		emit("bounded_twcc\t%t\t%t\t%t:%d", bZero == nil, bShort == nil, bWrap != nil, vecLen)

		f := newRepairNACKFilter()
		var gotAttr interceptor.Attributes
		reader := f.BindRemoteStream(&interceptor.StreamInfo{SSRC: 77, MimeType: pion.MimeTypeVP8}, interceptor.RTPReaderFunc(func(b []byte, a interceptor.Attributes) (int, interceptor.Attributes, error) {
			return 0, a, nil
		}))
		_, gotAttr, _ = reader.Read(nil, nil)
		var cur *repairReceiptToken
		observeRepairReceipt(&cur, mkH264(77, 100, 90, false, 1), gotAttr)
		observeRepairReceipt(&cur, mkH264(77, 102, 180, false, 1), interceptor.Attributes{pion.AttributeRtxSsrc: uint32(88)})
		var filtered []rtcp.Packet
		writer := f.BindRTCPWriter(interceptor.RTCPWriterFunc(func(pkts []rtcp.Packet, _ interceptor.Attributes) (int, error) {
			filtered = pkts
			return len(pkts), nil
		}))
		// Request 100, 101, 102 -> 100 and 102 received, only 101 remains!
		nack := &rtcp.TransportLayerNack{MediaSSRC: 77, Nacks: []rtcp.NackPair{{PacketID: 100, LostPackets: 0b11}}}
		_, _ = writer.Write([]rtcp.Packet{nack}, nil)
		rem := filtered[0].(*rtcp.TransportLayerNack).Nacks[0]
		// Request 100 & 102 only -> completely suppressed (writer not called)
		filtered = nil
		_, _ = writer.Write([]rtcp.Packet{&rtcp.TransportLayerNack{MediaSSRC: 77, Nacks: []rtcp.NackPair{{PacketID: 100, LostPackets: 0b10}}}}, nil)
		emit("nack_receipt\t%d:%d\t%d", rem.PacketID, rem.LostPackets, len(filtered))
	}

	// 18. Keyframe, audio ingress, voice receiver report & stream route diagnostics
	{
		vd := &videoIngressDiagnostic{ssrc: 55, started: base}
		vd.recordKeyframeRequest(keyframeWatchStart, keyframeRequested, nil)
		vd.recordKeyframeRequest(keyframeWatchStart, keyframeWriteSucceeded, &base)
		staleEpoch := base.Add(time.Second)
		vd.recordKeyframeRequest(keyframeWatchStart, keyframeWriteFailed, &staleEpoch)
		vd.recordKeyframeRequest(keyframeViewerFeedback, keyframeDeferred, &base)
		ks := vd.keyframeRequestSnapshot()
		emit("kf_diag\t%d:%d:%d\t%d", ks.WatchStart.Requests, ks.WatchStart.WriteSucceeded, ks.WatchStart.WriteFailed, ks.ViewerFeedback.Deferred)

		ad := &audioIngressDiagnostic{token: 9, started: base}
		ad.observe(mkH264(500, 1, 0, false, 1, 2, 3, 4), base)
		ad.observe(mkH264(500, 2, 960, false, 1, 2, 3, 4), base.Add(20*time.Millisecond))
		ad.observe(mkH264(500, 3, 1920, false, 1, 2, 3, 4), base.Add(21*time.Millisecond))
		as := ad.snapshot(base.Add(50 * time.Millisecond))
		emit("audio_diag\t%s\t%d\t%d\t%d\t%.4f\t%.1f\t%d", as.Publication, as.Packets, as.Bytes, as.AgeMS, as.JitterMS, as.MaxGapMS, as.BurstPackets)

		// Signed 24-bit TotalLost decoding
		for _, rawLost := range []uint32{0, 12, 0xffffff, 0x800000} {
			lost := int64(rawLost & 0xffffff)
			if lost&0x800000 != 0 {
				lost -= 0x1000000
			}
			emit("voice_lost24\t%06x\t%d", rawLost, lost)
		}

		// Stream route token & candidate validation
		candL, okL := streamRouteCandidate(&pion.ICECandidate{Component: 1, Address: "198.51.100.1", Port: 5000, Protocol: pion.ICEProtocolUDP, Typ: pion.ICECandidateTypeHost})
		candR, okR := streamRouteCandidate(&pion.ICECandidate{Component: 1, Address: "203.0.113.2", Port: 6000, Protocol: pion.ICEProtocolUDP, Typ: pion.ICECandidateTypeSrflx})
		_, okBad := streamRouteCandidate(&pion.ICECandidate{Component: 1, Address: "0.0.0.0", Port: 5000, Protocol: pion.ICEProtocolUDP, Typ: pion.ICECandidateTypeHost})
		r := NewRouter(nil)
		r.JoinChannel(7, "pub")
		r.publications = map[publicationKey]uint64{{"pub", SlotScreen}: 3}
		r.videoSources["pub"] = map[string]map[string]uint32{SlotScreen: {"f": 777}}
		r.videoIngress = map[videoIngressKey]*videoIngressDiagnostic{{"pub", SlotScreen, "f"}: {ssrc: 777, started: base}}
		peer := &PeerConnectionWrapper{}
		r.pubPeers["pub"] = peer
		route, rerr := r.streamRoute(StreamRouteRequest{PublisherID: "pub", Slot: SlotScreen, Generation: 3, SSRC: 777}, func(*PeerConnectionWrapper) (selectedStreamRoute, error) {
			return selectedStreamRoute{peerID: "pc-1", localUfrag: "lu", remoteUfrag: "ru", local: candL, remote: candR}, nil
		})
		emit("stream_route\t%t:%t:%t\t%t\t%s", okL, okR, okBad, rerr == nil, route.RouteToken)
	}

	// 19. RTP packet & RTCP Goodbye wire marshaling parity
	{
		p := &rtp.Packet{
			Header: rtp.Header{
				Version:        2,
				Marker:         true,
				PayloadType:    111,
				SequenceNumber: 42,
				Timestamp:      48000,
				SSRC:           9001,
				CSRC:           []uint32{10, 20},
			},
			Payload: []byte{0xde, 0xad, 0xbe, 0xef},
		}
		_ = p.Header.SetExtension(3, []byte{0x12, 0x34})
		rawP, _ := p.Marshal()
		bye, _ := (&rtcp.Goodbye{Sources: []uint32{9001}, Reason: "recording stopped"}).Marshal()
		emit("rtp_wire\t%s\t%s", hex.EncodeToString(rawP), hex.EncodeToString(bye))
	}

	// 20. SDP extension stabilization, budget checks, ICE restart & DTLS fingerprint
	{
		remoteSDP := "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=ice-ufrag:ufrag1\r\na=fingerprint:sha-256 AA:BB:CC\r\na=extmap:1 urn:ietf:params:rtp-hdrext:ssrc-audio-level\r\na=extmap:2 http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time\r\n"
		offerSDP := "v=0\r\no=- 2 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=extmap:1 urn:ietf:params:rtp-hdrext:ssrc-audio-level\r\na=extmap:2 urn:ietf:params:rtp-hdrext:sdes:mid\r\na=extmap:3 http://www.ietf.org/experiments/rtp-hdrext/abs-send-time\r\n"
		stab, err := stabilizeOfferExtensions(offerSDP, remoteSDP)
		emit("stab_ext\t%t\t%s", err == nil, strings.ReplaceAll(stab, "\r\n", "|"))

		var bSSRC, bSec, bCand, bRID strings.Builder
		for i := 0; i <= maxRemoteSSRCAttributes; i++ {
			bSSRC.WriteString("a=ssrc:1 cname:x\r\n")
		}
		for i := 0; i <= maxRemoteMediaSections; i++ {
			bSec.WriteString("m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n")
		}
		for i := 0; i <= maxRemoteICECandidates; i++ {
			bCand.WriteString("a=candidate:1 1 udp 1 127.0.0.1 9 typ host\r\n")
		}
		for i := 0; i <= maxRemoteRIDs; i++ {
			bRID.WriteString("a=rid:f send\r\n")
		}
		emit("sdp_budget\t%v\t%v\t%v\t%v\t%v",
			checkRemoteSDPBudget(remoteSDP) == nil,
			errors.Is(checkRemoteSDPBudget(bSSRC.String()), ErrSDPTooManySSRCs),
			errors.Is(checkRemoteSDPBudget(bSec.String()), ErrSDPTooManyMediaSections),
			errors.Is(checkRemoteSDPBudget(bCand.String()), ErrTooManyICECandidates),
			errors.Is(checkRemoteSDPBudget(bRID.String()), ErrSDPTooManyRIDs),
		)

		cands := descriptionCandidates("a=candidate:1 1 udp 10 127.0.0.1 5000 typ host\r\na=candidate:2 1 udp 20 127.0.0.1 5001 typ host\n")
		emit("desc_cands\t%d\t%s", len(cands), strings.Join(cands, "|"))

		restartSame := offerRestartsICE(pion.SessionDescription{Type: pion.SDPTypeOffer, SDP: remoteSDP}, "ufrag1")
		restartDiff := offerRestartsICE(pion.SessionDescription{Type: pion.SDPTypeOffer, SDP: remoteSDP}, "old-ufrag")
		restartEmpty := offerRestartsICE(pion.SessionDescription{Type: pion.SDPTypeOffer, SDP: remoteSDP}, "")
		emit("ice_restart\t%t\t%t\t%t", restartSame, restartDiff, restartEmpty)

		fpOK, errOK := remoteFingerprint(remoteSDP)
		_, errMissing := remoteFingerprint("v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n")
		_, errConflict := remoteFingerprint("v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=fingerprint:sha-256 AA:BB\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=fingerprint:sha-256 CC:DD\r\n")
		emit("remote_fp\t%t:%s\t%t\t%t", errOK == nil, fpOK, errMissing != nil, errConflict != nil)
	}

	// 21. Published video SDP inspection
	{
		pubOffer := strings.Join([]string{
			"v=0",
			"o=- 1 1 IN IP4 127.0.0.1",
			"s=-",
			"t=0 0",
			"m=video 9 UDP/TLS/RTP/SAVPF 96 102",
			"a=mid:1",
			"a=sendonly",
			"a=msid:noxa-pub track-cam",
			"a=rtpmap:96 VP8/90000",
			"a=rtpmap:102 H264/90000",
			"a=fmtp:102 profile-level-id=42001f",
			"m=video 9 UDP/TLS/RTP/SAVPF 96",
			"a=mid:2",
			"a=sendrecv",
			"a=ssrc:99 msid:noxa-pub track-scr",
			"a=rtpmap:96 VP8/90000",
			"",
		}, "\r\n")
		pubAnswer := strings.Join([]string{
			"v=0",
			"o=- 2 2 IN IP4 127.0.0.1",
			"s=-",
			"t=0 0",
			"m=video 9 UDP/TLS/RTP/SAVPF 96",
			"a=mid:1",
			"a=recvonly",
			"a=rtpmap:96 VP8/90000",
			"m=video 0 UDP/TLS/RTP/SAVPF 96",
			"a=mid:2",
			"a=inactive",
			"a=rtpmap:96 VP8/90000",
			"",
		}, "\r\n")
		secs, err := publishedVideoSections(pubOffer, pubAnswer)
		emit("pub_vid_cnt\t%t\t%d", err == nil, len(secs))
		for i, s := range secs {
			emit("pub_vid_sec\t%d\t%s\t%s\t%s\t%s\t%d\t%s\t%s\t%t",
				i, s.mid, s.trackID, s.offerDirection, strings.Join(s.offerFormats, ","),
				s.answerPort, s.answerDirection, strings.Join(s.answerFormats, ","), s.rejected())
		}
	}

	// 22. Native offer validation, usable ICE interface & isVoiceRTP
	{
		natOffer := strings.Join([]string{
			"v=0",
			"o=- 1 1 IN IP4 127.0.0.1",
			"s=-",
			"t=0 0",
			"m=video 9 UDP/TLS/RTP/SAVPF 96",
			"a=sendonly",
			"a=msid:s1 scr-vid",
			"m=audio 9 UDP/TLS/RTP/SAVPF 111",
			"a=sendonly",
			"a=msid:s2 scr-aud",
			"",
		}, "\r\n")
		okNative := checkNativeOffer(natOffer, map[string]string{"scr-vid": SlotScreen, "scr-aud": SlotScreenAudio}) == nil
		badSlot := errors.Is(checkNativeOffer(natOffer, map[string]string{"scr-vid": SlotCam, "scr-aud": SlotScreenAudio}), ErrNativeSlot)
		wrongKind := errors.Is(checkNativeOffer(natOffer, map[string]string{"scr-vid": SlotScreenAudio, "scr-aud": SlotScreen}), ErrNativeSlot)
		emit("native_offer\t%t\t%t\t%t", okNative, badSlot, wrongKind)

		for _, iface := range []string{"eth0", "lo", "wg0", "docker0", "veth123", "virbr0", "br-abc", "VMNET1"} {
			emit("ice_iface\t%s\t%t", iface, usableICEInterface(iface))
		}

		opusPkt := make([]byte, 12)
		opusPkt[0] = 0x80
		opusPkt[1] = 0x80 | mediaOpusPayloadType
		vp8Pkt := make([]byte, 12)
		vp8Pkt[0] = 0x80
		vp8Pkt[1] = 96
		emit("is_voice_rtp\t%t\t%t\t%t", isVoiceRTP(opusPkt), isVoiceRTP(vp8Pkt), isVoiceRTP(opusPkt[:11]))
	}

	// 23. Slot naming, diffing & nativePeerID
	{
		for _, slot := range []string{SlotMic, SlotCam, SlotScreen, SlotScreenAudio} {
			emit("slot_id\t%s\t%s\t%s\t%t", slot, slotTrackID("u1", slot), slotStreamID("u1", slot), isDefaultSlot(slot))
		}
		added, removed := slotDiff([]string{SlotMic, SlotCam, SlotScreen}, []string{SlotMic, SlotCam, SlotScreenAudio})
		emit("slot_diff\t%s\t%s\t%s", strings.Join(added, ","), strings.Join(removed, ","), NativePeerID("u1"))
	}

	// 24. VAD + audioLevel + videoRepairRTTFromStats
	{
		var v vad
		s1, c1 := v.Update(60, base)
		s2, c2 := v.Update(40, base.Add(20*time.Millisecond))
		s3, c3 := v.Update(80, base.Add(200*time.Millisecond))
		s4, c4 := v.Update(80, base.Add(320*time.Millisecond))
		emit("vad\t%t:%t\t%t:%t\t%t:%t\t%t:%t", s1, c1, s2, c2, s3, c3, s4, c4)

		p := mkH264(1, 1, 0, false, 1)
		_ = p.Header.SetExtension(5, []byte{0x80 | 33})
		lvl, hasLvl := audioLevel(p, 5)
		_, noLvl := audioLevel(p, 6)
		emit("audio_level\t%t:%d\t%t", hasLvl, lvl, noLvl)

		nowMS := pion.StatsTimestamp(float64(base.UnixNano()) / float64(time.Millisecond))
		pair := pion.ICECandidatePairStats{
			LocalCandidateID:      "lc1",
			RemoteCandidateID:     "rc1",
			State:                 pion.StatsICECandidatePairStateSucceeded,
			ResponsesReceived:     3,
			CurrentRoundTripTime:  0.045,
			LastResponseTimestamp: nowMS - 500,
		}
		rtt, _ := videoRepairRTTFromStats(pair, pair, pion.StatsReport{"p": pair}, base)
		stalePair := pair
		stalePair.LastResponseTimestamp = nowMS - 15000
		rttStale, _ := videoRepairRTTFromStats(stalePair, stalePair, pion.StatsReport{"p": stalePair}, base)
		emit("repair_rtt\t%d\t%d", rtt, rttStale)
	}

	return out
}

func MediaTicketForGolden(slot string) mediaTicket {
	return mediaTicket{delivery: MediaDelivery{SenderID: "pub", RecipientID: "sub", Slot: slot}, videoSource: 500}
}
