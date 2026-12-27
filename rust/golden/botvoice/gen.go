//go:build ignore

// Drives internal/botvoice and prints its answers, one call per line with tabs
// between fields. rust/tools/golden.sh compares the output with golden.txt next
// to this file, and noxa-botvoice repeats every line.
//
// Run from the repository root: go run rust/golden/botvoice/gen.go
package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"strings"

	"github.com/pion/rtp"

	"noxa/internal/botvoice"
	"noxa/internal/netproto"
)

func oggPage(serial uint32, continued bool, granule uint64, segments []byte, payload []byte) []byte {
	var b bytes.Buffer
	b.WriteString("OggS")
	b.WriteByte(0)
	flags := byte(0)
	if continued {
		flags |= 1
	}
	b.WriteByte(flags)
	_ = binary.Write(&b, binary.LittleEndian, granule)
	_ = binary.Write(&b, binary.LittleEndian, serial)
	_ = binary.Write(&b, binary.LittleEndian, uint32(0))
	_ = binary.Write(&b, binary.LittleEndian, uint32(0))
	b.WriteByte(byte(len(segments)))
	b.Write(segments)
	b.Write(payload)
	return b.Bytes()
}

func lacing(size int) []byte {
	var out []byte
	for size >= 255 {
		out = append(out, 255)
		size -= 255
	}
	return append(out, byte(size))
}

func opusHead(version, channels byte, preSkip uint16) []byte {
	head := []byte("OpusHead")
	head = append(head, version, channels, byte(preSkip), byte(preSkip>>8))
	head = append(head, 0x80, 0xbb, 0, 0)
	return append(head, 0, 0, 0)
}

func validStream(channels byte, preSkip uint16) []byte {
	var s bytes.Buffer
	head := opusHead(1, channels, preSkip)
	s.Write(oggPage(7, false, 0, lacing(len(head)), head))
	tags := []byte("OpusTags\x00\x00\x00\x00\x00\x00\x00\x00")
	s.Write(oggPage(7, false, 0, lacing(len(tags)), tags))
	// Page 3: empty DTX packet (0 bytes) + 20ms CELT packet + start of spanning 300-byte 2-frame packet.
	small := []byte{0xf8, 1, 2, 3}
	big := append([]byte{0xf9}, bytes.Repeat([]byte{9}, 299)...)
	segs := append([]byte{0}, lacing(len(small))...)
	segs = append(segs, 255)
	s.Write(oggPage(7, false, 960, segs, append(small, big[:255]...)))
	s.Write(oggPage(7, true, 2880, lacing(len(big)-255), big[255:]))
	return s.Bytes()
}

type sliceSrc []botvoice.Packet

func (s *sliceSrc) Next() (botvoice.Packet, error) {
	if len(*s) == 0 {
		return botvoice.Packet{}, io.EOF
	}
	p := (*s)[0]
	*s = (*s)[1:]
	return p, nil
}

type captureWriter struct {
	pkts []*rtp.Packet
}

func (w *captureWriter) WriteRTP(p *rtp.Packet) error {
	w.pkts = append(w.pkts, p)
	return nil
}

func errText(err error) string {
	if err == nil {
		return "ok"
	}
	return "err:" + err.Error()
}

func main() {
	// 1. CheckServer.
	capCases := [][]string{
		{},
		{"other"},
		{netproto.CapabilityMediaE2EE},
		{"a", netproto.CapabilityMediaE2EE, "b"},
	}
	for _, caps := range capCases {
		fmt.Printf("check_server\t%s\t%s\n", strings.Join(caps, ","), errText(botvoice.CheckServer(caps)))
	}

	// 2. OpusSamples across all 32 configs and frame codes + errors.
	sampleInputs := [][]byte{
		{},
		{0xfb},       // truncated code 3
		{0xfb, 0x00}, // code 3, 0 frames
		{0x1b, 0x03}, // SILK 60ms * 3 = 180ms > 120ms
		{0x1b, 0x02}, // SILK 60ms * 2 = 120ms (exact limit 5760)
		{0x1b, 0x42}, // code 3 with VBR/padding bits set, 2 frames
		{0xfb, 0x06}, // CELT 20ms * 6 = 120ms (exact limit 5760)
		{0xfb, 0x07}, // CELT 20ms * 7 = 140ms > 120ms
	}
	for cfg := byte(0); cfg < 32; cfg++ {
		for code := byte(0); code < 3; code++ {
			sampleInputs = append(sampleInputs, []byte{(cfg << 3) | code})
		}
		sampleInputs = append(sampleInputs, []byte{(cfg << 3) | 3, 1})
	}
	for _, pkt := range sampleInputs {
		n, err := botvoice.OpusSamples(pkt)
		fmt.Printf("opus_samples\t%s\t%d\t%s\n", hex.EncodeToString(pkt), n, errText(err))
	}

	// 3. OggOpusReader valid + invalid streams.
	streamCases := []struct {
		name string
		data []byte
	}{
		{"valid_stereo", validStream(2, 312)},
		{"valid_mono", validStream(1, 0)},
		{"empty", []byte{}},
		{"garbage", []byte("not ogg at all, definitely not")},
		{"bad_ogg_version", func() []byte {
			p := oggPage(1, false, 0, []byte{0}, nil)
			p[4] = 1
			return p
		}()},
		{"short_head", oggPage(1, false, 0, lacing(8), []byte("OpusHead"))},
		{"bad_head_version", func() []byte {
			h := opusHead(2, 2, 312)
			return oggPage(1, false, 0, lacing(len(h)), h)
		}()},
		{"zero_channels", func() []byte {
			h := opusHead(1, 0, 312)
			return oggPage(1, false, 0, lacing(len(h)), h)
		}()},
		{"surround_6ch", func() []byte {
			h := opusHead(1, 6, 312)
			return oggPage(1, false, 0, lacing(len(h)), h)
		}()},
		{"missing_tags_eof", func() []byte {
			h := opusHead(1, 2, 312)
			return oggPage(1, false, 0, lacing(len(h)), h)
		}()},
		{"bad_tags", func() []byte {
			h := opusHead(1, 2, 312)
			var s bytes.Buffer
			s.Write(oggPage(1, false, 0, lacing(len(h)), h))
			s.Write(oggPage(1, false, 0, lacing(8), []byte("NotTags!")))
			return s.Bytes()
		}()},
		{"multiplexed", func() []byte {
			h := opusHead(1, 2, 312)
			var s bytes.Buffer
			s.Write(oggPage(1, false, 0, lacing(len(h)), h))
			s.Write(oggPage(2, false, 0, lacing(8), []byte("OpusTags")))
			return s.Bytes()
		}()},
		{"broken_continuation_unexpected", func() []byte {
			h := opusHead(1, 2, 312)
			return oggPage(1, true, 0, lacing(len(h)), h)
		}()},
		{"broken_continuation_missing", func() []byte {
			var s bytes.Buffer
			h := opusHead(1, 2, 312)
			s.Write(oggPage(7, false, 0, lacing(len(h)), h))
			s.Write(oggPage(7, false, 0, lacing(8), []byte("OpusTags")))
			s.Write(oggPage(7, false, 0, []byte{255}, bytes.Repeat([]byte{0xf8}, 255)))
			s.Write(oggPage(7, false, 0, []byte{1}, []byte{1}))
			return s.Bytes()
		}()},
		{"truncated_mid_packet", func() []byte {
			raw := validStream(2, 312)
			return raw[:len(raw)-10]
		}()},
		{"eof_with_partial", func() []byte {
			var s bytes.Buffer
			h := opusHead(1, 2, 312)
			s.Write(oggPage(7, false, 0, lacing(len(h)), h))
			s.Write(oggPage(7, false, 0, lacing(8), []byte("OpusTags")))
			s.Write(oggPage(7, false, 0, []byte{255}, bytes.Repeat([]byte{0xf8}, 255)))
			return s.Bytes()
		}()},
		{"packet_too_large", func() []byte {
			var s bytes.Buffer
			h := opusHead(1, 2, 312)
			s.Write(oggPage(7, false, 0, lacing(len(h)), h))
			s.Write(oggPage(7, false, 0, lacing(8), []byte("OpusTags")))
			// 258 segments of 255 bytes = 65790 > 65536
			s.Write(oggPage(7, false, 0, bytes.Repeat([]byte{255}, 255), bytes.Repeat([]byte{0xf8}, 255*255)))
			s.Write(oggPage(7, true, 0, []byte{255, 255, 255, 1}, bytes.Repeat([]byte{0xf8}, 255*3+1)))
			return s.Bytes()
		}()},
	}
	for _, tc := range streamCases {
		r, err := botvoice.NewOggOpusReader(bytes.NewReader(tc.data))
		if err != nil {
			fmt.Printf("ogg\t%s\t%s\topen_err\t%s\n", tc.name, hex.EncodeToString(tc.data), err.Error())
			continue
		}
		var pkts []string
		endStatus := "eof"
		for {
			p, err := r.Next()
			if errors.Is(err, io.EOF) {
				break
			}
			if err != nil {
				endStatus = "err:" + err.Error()
				break
			}
			pkts = append(pkts, fmt.Sprintf("%d:%d:%x", p.Samples, len(p.Data), p.Data[:min(4, len(p.Data))]))
		}
		fmt.Printf("ogg\t%s\t%s\tok\t%d\t%s\t%s\n",
			tc.name, hex.EncodeToString(tc.data), r.PreSkip(), strings.Join(pkts, ","), endStatus)
	}

	// 4. Stream headers + cancellation.
	src := sliceSrc{
		{Data: []byte{0xf8, 1}, Samples: 120},
		{Data: []byte{0xf8, 2}, Samples: 120},
		{Data: []byte{0xf8, 3}, Samples: 120},
	}
	var w captureWriter
	if err := botvoice.Stream(context.Background(), &src, &w, 65535, 0xffff_ff88, 42); err != nil {
		panic(err)
	}
	var hdrs []string
	for _, p := range w.pkts {
		hdrs = append(hdrs, fmt.Sprintf("v=%d,m=%t,pt=%d,seq=%d,ts=%d,ssrc=%d,pay=%x",
			p.Version, p.Marker, p.PayloadType, p.SequenceNumber, p.Timestamp, p.SSRC, p.Payload))
	}
	fmt.Printf("stream\tok\t%s\n", strings.Join(hdrs, ";"))

	canceledCtx, cancel := context.WithCancel(context.Background())
	cancel()
	src2 := sliceSrc{{Data: []byte{0xf8}, Samples: 960}}
	var w2 captureWriter
	err := botvoice.Stream(canceledCtx, &src2, &w2, 0, 0, 1)
	fmt.Printf("stream_canceled\t%d\t%s\n", len(w2.pkts), errText(err))
}
