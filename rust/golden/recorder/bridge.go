//go:build ignore

package recorder

import (
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/pion/rtcp"
	"github.com/pion/rtp"
)

// GoldenRun drives deterministic scenarios against internal/recorder and
// returns tab-separated golden lines.
func GoldenRun() []string {
	var out []string
	emit := func(format string, args ...any) {
		out = append(out, fmt.Sprintf(format, args...))
	}

	// 1. Config defaults & validation
	cfgCases := []Config{
		{Enabled: true, Dir: "/tmp/rec", WindowsACLReady: true},
		{Enabled: true, Dir: "  /tmp/rec  ", FFmpegPath: " ", Format: " MP4 ", MaxSeconds: 3600, MaxConcurrent: 4, WindowsACLReady: true},
		{Enabled: true, Dir: "", WindowsACLReady: true},
		{Enabled: true, Dir: "/tmp/rec", Format: "mkv", WindowsACLReady: true},
		{Enabled: true, Dir: "/tmp/rec", MaxSeconds: -1, WindowsACLReady: true},
		{Enabled: true, Dir: "/tmp/rec", MaxConcurrent: 65, WindowsACLReady: true},
		{Enabled: true, Dir: "/tmp/rec", FFmpegPath: "ff\x00mpeg", WindowsACLReady: true},
		{Enabled: true, Dir: "/tmp/rec", VideoArgs: []string{"-c:v", "a\x00b"}, WindowsACLReady: true},
		{Enabled: true, Dir: "/tmp/rec", AudioArgs: []string{strings.Repeat("x", 4097)}, WindowsACLReady: true},
	}
	escNul := func(s string) string { return strings.ReplaceAll(s, "\x00", "\\x00") }
	for i, c := range cfgCases {
		d := c.withDefaults()
		err := d.validate()
		emit("cfg_val\t%d\t%s\t%s\t%d\t%t\t%t", i, escNul(d.FFmpegPath), d.Format, d.MaxConcurrent, err == nil, errors.Is(err, ErrInvalidConfig))
	}

	// 2. FFmpeg args construction (both, audio, video, max_seconds, hardware encoder)
	rDef := New(Config{Enabled: true, Dir: "/tmp/rec", WindowsACLReady: true}, nil)
	rCap := New(Config{Enabled: true, Dir: "/tmp/rec", MaxSeconds: 14400, Format: "mp4", VideoArgs: []string{"-c:v", "h264_nvenc", "-preset", "p1"}, AudioArgs: []string{"-c:a", "libopus"}, WindowsACLReady: true}, nil)
	emit("args\tdef_both\t%s", strings.Join(rDef.buildArgs("in.sdp", "out.webm"), "|"))
	emit("args\tdef_audio\t%s", strings.Join(rDef.buildStreamArgs("in.sdp", "out.webm", "audio"), "|"))
	emit("args\tdef_video\t%s", strings.Join(rDef.buildStreamArgs("in.sdp", "out.webm", "video"), "|"))
	emit("args\tcap_both\t%s", strings.Join(rCap.buildArgs("in.sdp", "out.mp4"), "|"))
	emit("args\tcap_video\t%s", strings.Join(rCap.buildStreamArgs("in.sdp", "out.mp4", "video"), "|"))

	// 3. SDP construction
	esc := func(s string) string { return strings.ReplaceAll(s, "\n", "\\n") }
	emit("sdp\tboth\t%s", esc(buildSDP(40000, 40002)))
	emit("sdp\taudio\t%s", esc(buildStreamSDP(40000, 0, "audio")))
	emit("sdp\tvideo\t%s", esc(buildStreamSDP(0, 40002, "video")))

	// 4. Tap IDs
	for _, tc := range [][2]int64{{1, 1}, {42, 7}, {999, 123456}} {
		emit("tap_id\t%d\t%d\t%s", tc[0], tc[1], tapID(tc[0], uint64(tc[1])))
	}

	// 5. Retention filename regexes
	manifestNames := []string{
		"channel-1-0123456789abcdef0123456789abcdef.json",
		"channel-42-ffffffffffffffffffffffffffffffff.json",
		"channel-0-0123456789abcdef0123456789abcdef.json",
		"channel-1-0123456789ABCDEF0123456789abcdef.json",
		"channel-1-0123456789abcdef.json",
		"../channel-1-0123456789abcdef0123456789abcdef.json",
		"unrelated.txt",
	}
	for _, name := range manifestNames {
		m := captureManifestName.FindStringSubmatch(name)
		if m != nil {
			emit("manifest_name\t%s\ttrue\t%s", name, m[1])
		} else {
			emit("manifest_name\t%s\tfalse\t", name)
		}
	}

	mediaNames := []string{
		"channel-1-20260101-120000.000000000-0123456789abcdef01234567.webm",
		"channel-99-20260807-235959.987654321-abcdef0123456789abcdef01.mp4",
		"channel-0-20260101-120000.000000000-0123456789abcdef01234567.webm",
		"channel-1-20260101-120000.000000000-0123456789abcdef01234567.mkv",
		"channel-1-20260101-120000.00000000-0123456789abcdef01234567.webm",
		"../channel-1-20260101-120000.000000000-0123456789abcdef01234567.webm",
		"channel-1-invalid.webm",
	}
	for _, name := range mediaNames {
		emit("media_name\t%s\t%t", name, captureMediaName.MatchString(name))
	}

	// 6. Manifest JSON wire encoding
	tStart := time.Date(2026, time.August, 7, 12, 0, 0, 123456000, time.UTC)
	tEnd := time.Date(2026, time.August, 7, 12, 5, 0, 0, time.UTC)
	m := captureManifest{
		Version:   1,
		ChannelID: 7,
		StartedAt: tStart,
		EndedAt:   &tEnd,
		Alignment: "server arrival offsets; approximate cross-source alignment",
		Tracks: []*captureTrack{
			{
				Publisher: "alice",
				Slot:      "mic",
				SSRC:      42,
				Epoch:     3,
				Codec:     "opus",
				File:      "channel-7-20260807-120000.123456000-0123456789abcdef01234567.webm",
				StartMS:   150,
				EndMS:     300000,
			},
		},
		Notes: []string{"bob cam from 200ms not recorded: unsupported video codec \"video/H264\""},
	}
	raw, _ := json.Marshal(m)
	emit("manifest_json\t%s", string(raw))

	// 7. RTCP Goodbye wire bytes used by Tap.endInput
	bye, _ := (&rtcp.Goodbye{Sources: []uint32{42}, Reason: "recording stopped"}).Marshal()
	emit("rtcp_bye\t%s", hex.EncodeToString(bye))

	return out
}

// GoldenVerify reads back artifacts written by the Rust port into dir and
// verifies Go's recorder & Pion parsers decode them identically.
func GoldenVerify(dir string) error {
	manifestRaw, err := os.ReadFile(filepath.Join(dir, "manifest.json"))
	if err != nil {
		return fmt.Errorf("read rust manifest.json: %w", err)
	}
	var m captureManifest
	if err := json.Unmarshal(manifestRaw, &m); err != nil {
		return fmt.Errorf("unmarshal rust manifest: %w", err)
	}
	if m.Version != 1 || m.ChannelID != 7 || m.StartedAt.IsZero() || m.EndedAt == nil || len(m.Tracks) != 1 {
		return fmt.Errorf("unexpected rust manifest: %+v", m)
	}
	if !captureMediaName.MatchString(m.Tracks[0].File) {
		return fmt.Errorf("rust track file %q fails captureMediaName regex", m.Tracks[0].File)
	}

	sdpRaw, err := os.ReadFile(filepath.Join(dir, "input.sdp"))
	if err != nil {
		return fmt.Errorf("read rust input.sdp: %w", err)
	}
	wantSDP := buildSDP(40000, 40002)
	if string(sdpRaw) != wantSDP {
		return fmt.Errorf("rust sdp mismatch:\ngot:\n%s\nwant:\n%s", string(sdpRaw), wantSDP)
	}

	rtpRaw, err := os.ReadFile(filepath.Join(dir, "rtp.bin"))
	if err != nil {
		return fmt.Errorf("read rust rtp.bin: %w", err)
	}
	var pkt rtp.Packet
	if err := pkt.Unmarshal(rtpRaw); err != nil {
		return fmt.Errorf("pion unmarshal rust rtp: %w", err)
	}
	if pkt.SSRC != 9001 || pkt.SequenceNumber != 42 || pkt.PayloadType != 111 || string(pkt.Payload) != "\xde\xad\xbe\xef" {
		return fmt.Errorf("unexpected rust rtp packet: %+v", pkt)
	}

	byeRaw, err := os.ReadFile(filepath.Join(dir, "bye.bin"))
	if err != nil {
		return fmt.Errorf("read rust bye.bin: %w", err)
	}
	var bye rtcp.Goodbye
	if err := bye.Unmarshal(byeRaw); err != nil {
		return fmt.Errorf("pion unmarshal rust bye: %w", err)
	}
	if len(bye.Sources) != 1 || bye.Sources[0] != 9001 || bye.Reason != "recording stopped" {
		return fmt.Errorf("unexpected rust bye: %+v", bye)
	}
	return nil
}
