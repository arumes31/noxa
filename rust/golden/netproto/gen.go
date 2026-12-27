//go:build ignore

// Drives the ported pure/validation/framing/codec parts of internal/netproto
// and prints what Go answers, one call per line with tabs between fields.
// rust/tools/golden.sh compares the output with golden.txt next to this file,
// and rust/crates/noxa-netproto/tests/golden.rs repeats every line.
//
// Run from the repository root: go run rust/golden/netproto/gen.go
package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"math"
	"net"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"

	"noxa/internal/authorization"
	"noxa/internal/e2ee/admission"
	"noxa/internal/e2ee/olmdir"
	"noxa/internal/netproto"
	"noxa/internal/traffic"
)

func hx(b []byte) string           { return hex.EncodeToString(b) }
func hs(s string) string           { return hex.EncodeToString([]byte(s)) }
func pInt(v int) *int              { return &v }
func pInt32(v int32) *int32        { return &v }
func pInt64(v int64) *int64        { return &v }
func pBool(v bool) *bool           { return &v }
func pStr(v string) *string        { return &v }
func pF64(v float64) *float64      { return &v }
func pU32(v uint32) *uint32        { return &v }
func pArr7(v [7]uint64) *[7]uint64 { return &v }

func fmtOptF64(v *float64) string {
	if v == nil {
		return "none"
	}
	if math.IsNaN(*v) {
		return "nan"
	}
	if math.IsInf(*v, 1) {
		return "inf"
	}
	if math.IsInf(*v, -1) {
		return "-inf"
	}
	return strconv.FormatFloat(*v, 'g', -1, 64)
}

func fmtCallStates(c netproto.CallSession) string {
	parts := make([]string, len(c.Participants))
	for i, p := range c.Participants {
		parts[i] = p.UniqueID + ":" + p.State
	}
	return strings.Join(parts, ",")
}

func fmtConvMembers(c netproto.Conversation) string {
	parts := make([]string, len(c.Members))
	for i, m := range c.Members {
		parts[i] = fmt.Sprintf("%s:%t:%d", m.UniqueID, m.Pending, m.JoinedEpoch)
	}
	return strings.Join(parts, ",")
}

func main() {
	verify := flag.String("verify", "", "verify Rust-encoded wire frames in directory")
	flag.Parse()
	if *verify != "" {
		if err := verifyDir(*verify); err != nil {
			fmt.Fprintf(os.Stderr, "verify failed: %v\n", err)
			os.Exit(1)
		}
		return
	}

	// 1. MessageType.String() across 0..=215 plus 65535.
	for mt := uint16(0); mt <= 215; mt++ {
		fmt.Printf("msg_type\t%d\t=>\t%s\n", mt, netproto.MessageType(mt).String())
	}
	fmt.Printf("msg_type\t%d\t=>\t%s\n", 65535, netproto.MessageType(65535).String())
	fmt.Printf("login_binding_origin\t%s\t=>\t%s\n", hs("https://noxa.example"), hs(netproto.LoginBindingOrigin("https://noxa.example")))

	// 2. Frame read / pooled read / write.
	frameCases := []struct {
		limit uint32
		wire  []byte
	}{
		{netproto.MaxFrameSize, []byte{0, 0, 0, 5, 0x12, 0x34, 'a', 'b', 'c'}},
		{netproto.MaxFrameSize, []byte{0, 0, 0, 2, 0xab, 0xcd}},
		{netproto.MaxFrameSize, []byte{}},
		{netproto.MaxFrameSize, []byte{0, 0}},
		{netproto.MaxFrameSize, []byte{0, 0, 0, 0}},
		{netproto.MaxFrameSize, []byte{0, 0, 0, 1}},
		{netproto.MaxFrameSize, []byte{0, 0x10, 0, 1}},
		{10, []byte{0, 0, 0, 11, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10}},
		{10, []byte{0, 0, 0, 10, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9}},
		{netproto.MaxFrameSize, []byte{0, 0, 0, 5}},
		{netproto.MaxFrameSize, []byte{0, 0, 0, 5, 0x12, 0x34, 'a'}},
		{netproto.MaxFrameSize + 100, []byte{0, 0x10, 0, 1}},
	}
	for _, tc := range frameCases {
		f, err := netproto.ReadFrameLimit(bytes.NewReader(tc.wire), tc.limit)
		if err != nil {
			fmt.Printf("frame_read\t%d\t%s\t=>\terr\t%s\n", tc.limit, hx(tc.wire), hs(err.Error()))
		} else {
			fmt.Printf("frame_read\t%d\t%s\t=>\tok\t%d\t%s\n", tc.limit, hx(tc.wire), f.Type, hx(f.Payload))
		}
		fp, errp := netproto.ReadFrameLimitPooled(bytes.NewReader(tc.wire), tc.limit)
		if errp != nil {
			fmt.Printf("frame_read_pooled\t%d\t%s\t=>\terr\t%s\n", tc.limit, hx(tc.wire), hs(errp.Error()))
		} else {
			fmt.Printf("frame_read_pooled\t%d\t%s\t=>\tok\t%d\t%s\n", tc.limit, hx(tc.wire), fp.Type, hx(fp.Payload))
			fp.Release()
		}
	}
	for _, tc := range []struct {
		typ     uint16
		payload []byte
	}{
		{0x1234, []byte("abc")},
		{0xabcd, []byte{}},
		{1, []byte{0, 255, 10, 13}},
	} {
		var buf bytes.Buffer
		err := netproto.WriteFrame(&buf, &netproto.Frame{Type: tc.typ, Payload: tc.payload})
		if err != nil {
			fmt.Printf("frame_write\t%d\t%s\t=>\terr\t%s\n", tc.typ, hx(tc.payload), hs(err.Error()))
		} else {
			fmt.Printf("frame_write\t%d\t%s\t=>\tok\t%s\n", tc.typ, hx(tc.payload), hx(buf.Bytes()))
		}
	}

	// 3. Close reasons.
	for _, tc := range []struct {
		kind string
		err  error
	}{
		{"eof", io.EOF},
		{"unexpected_eof", io.ErrUnexpectedEOF},
		{"local_closed", net.ErrClosed},
		{"timeout", os.ErrDeadlineExceeded},
		{"other", errors.New("boom")},
		{"frame_too_large", netproto.ErrFrameTooLarge},
		{"invalid_length", fmt.Errorf("%w 1", netproto.ErrInvalidFrameLength)},
	} {
		fmt.Printf("close_reason\t%s\t=>\t%s\t%s\n", tc.kind, netproto.ControlReadCloseReason(tc.err), netproto.ControlWriteCloseReason(tc.err))
	}

	// 4. UDP.
	for _, t := range []byte{0, 1, 2, 3, 255} {
		fmt.Printf("udp_name\t%d\t=>\t%s\n", t, netproto.UDPMsgName(t))
	}
	for _, pkt := range [][]byte{{}, {0x01}, {0x01, 1, 2, 3}, {0x02, 0xff}} {
		mt, payload, err := netproto.ParseUDPHeader(pkt)
		if err != nil {
			fmt.Printf("udp_parse\t%s\t=>\terr\t%s\n", hx(pkt), hs(err.Error()))
		} else {
			fmt.Printf("udp_parse\t%s\t=>\tok\t%d\t%s\n", hx(pkt), mt, hx(payload))
		}
	}

	// 5. PoW & restarting reason & ingress shield.
	prefix16 := []byte("0123456789abcdef")
	for _, tc := range []struct {
		prefix []byte
		nonce  uint64
	}{
		{prefix16, 0x0000010203040506},
		{prefix16, 0},
		{[]byte("short"), 42},
		{[]byte("0123456789abcdefEXTRA"), 99},
	} {
		d := netproto.PowDigest(tc.prefix, tc.nonce)
		fmt.Printf("pow_digest\t%s\t%d\t=>\t%s\t%d\n", hx(tc.prefix), tc.nonce, hx(d[:]), netproto.PowLeadingZeroBits(d))
	}
	nonce8, ok8 := netproto.SolvePow(context.Background(), netproto.PowChallenge{Algorithm: netproto.PowAlgorithm, Prefix: prefix16, Difficulty: 8})
	if !ok8 {
		panic("failed to solve difficulty 8")
	}
	for _, tc := range []struct {
		prefix []byte
		nonce  uint64
		diff   int
	}{
		{prefix16, nonce8, 8},
		{prefix16, nonce8, 0},
		{prefix16, nonce8, 257},
		{[]byte("short"), nonce8, 1},
		{prefix16, nonce8, 30},
	} {
		fmt.Printf("pow_valid\t%s\t%d\t%d\t=>\t%t\n", hx(tc.prefix), tc.nonce, tc.diff, netproto.PowSolutionValid(tc.prefix, tc.nonce, tc.diff))
	}
	for _, ch := range []netproto.PowChallenge{
		{Algorithm: netproto.PowAlgorithm, Prefix: prefix16, Difficulty: 1},
		{Algorithm: netproto.PowAlgorithm, Prefix: prefix16, Difficulty: 8},
		{Algorithm: "md5", Prefix: prefix16, Difficulty: 8},
		{Algorithm: netproto.PowAlgorithm, Prefix: []byte("x"), Difficulty: 8},
		{Algorithm: netproto.PowAlgorithm, Prefix: prefix16, Difficulty: 0},
		{Algorithm: netproto.PowAlgorithm, Prefix: prefix16, Difficulty: netproto.MaxPowDifficulty + 1},
	} {
		n, ok := netproto.SolvePow(context.Background(), ch)
		if ok {
			fmt.Printf("pow_solve\t%s\t%s\t%d\t=>\tok\t%d\n", hs(ch.Algorithm), hx(ch.Prefix), ch.Difficulty, n)
		} else {
			fmt.Printf("pow_solve\t%s\t%s\t%d\t=>\tnone\n", hs(ch.Algorithm), hx(ch.Prefix), ch.Difficulty)
		}
	}
	for _, sec := range []int{-5, 0, 1, 42, 600, 999999} {
		fmt.Printf("restarting_reason\t%d\t=>\t%s\n", sec, hs(netproto.RestartingReason(sec)))
	}
	for _, s := range []string{
		"",
		"server is restarting; try again in 1 seconds",
		"server is restarting; try again in 0 seconds",
		"server is restarting; try again in 42 seconds",
		"server is restarting; try again in 999999 seconds",
		"server is restarting; try again in 1000000 seconds",
		"server is restarting; try again in seconds",
		"server is restarting; try again in 5 minutes",
		"internal error",
	} {
		if n, ok := netproto.ParseRestartingReason(s); ok {
			fmt.Printf("parse_restarting_reason\t%s\t=>\tok\t%d\n", hs(s), n)
		} else {
			fmt.Printf("parse_restarting_reason\t%s\t=>\tnone\n", hs(s))
		}
	}
	for _, ov := range []string{"on", "off", "auto", "", "ON", "manual"} {
		fmt.Printf("ingress_shield_set\t%s\t=>\t%t\n", hs(ov), (netproto.IngressShieldSet{Override: ov}).Valid())
	}

	// 6. DeceptiveNameRune, ValidIdentifierText, ValidFileLeaf, NormalizeDisplayName.
	for _, r := range []rune{
		0x0000, 0x001f, 0x0020, 0x0041, 0x007f, 0x0080, 0x009f, 0x00a0,
		0x00ac, 0x00ad, 0x00ae,
		0x034e, 0x034f, 0x0350,
		0x05ff, 0x0600, 0x0605, 0x0606, 0x061c, 0x06dd, 0x070f,
		0x088f, 0x0890, 0x0891, 0x0892, 0x08e2, 0x180e,
		0x200a, 0x200b, 0x200c, 0x200d, 0x200e, 0x200f, 0x2010,
		0x2028, 0x2029, 0x202a, 0x202e, 0x202f,
		0x2060, 0x2064, 0x2065, 0x2066, 0x206f, 0x2070,
		0xfeff, 0xfff9, 0xfffb, 0xfffc,
		0x0110bd, 0x0110cd, 0x013430, 0x01343f, 0x01bca0, 0x01bca3,
		0x01d173, 0x01d17a, 0x0e0001, 0x0e0020, 0x0e007f, 0x0e0080,
		0x1f600,
	} {
		fmt.Printf("deceptive_rune\t%x\t=>\t%t\n", uint32(r), netproto.DeceptiveNameRune(r))
	}
	for _, s := range []string{"", "Daniel", "👩‍💻", "a\nb", "a\u202eb", "a\u200cb", "a\u200db", "a\u034fb", "a\u2028b", "a\x7fb"} {
		fmt.Printf("valid_identifier\t%s\t=>\t%t\n", hs(s), netproto.ValidIdentifierText(s))
	}
	for _, name := range []string{
		"", ".", "..", "../file", `a\b`, "file:stream", "NUL.txt", "nul", "CON", "con .txt",
		"PRN", "AUX", "CONIN$", "CONOUT$", "conın$", "COM1", "COM9", "COM0", "COM¹", "LPT².log", "LPT³",
		"trailing.", "trailing ", "bad\x00name", "bad\u202ename",
		"report.pdf", "résumé.txt", "日本語.txt", "👩‍💻.png",
		strings.Repeat("a", 255), strings.Repeat("a", 256),
	} {
		fmt.Printf("valid_file_leaf\t%s\t=>\t%t\n", hs(name), netproto.ValidFileLeaf(name))
	}
	for _, name := range []string{
		" Daniel ", "Daniel", strings.Repeat("ä", 64), strings.Repeat("ä", 65),
		"", "  ", "\u00a0", "Daniel\n", "Da\x00niel", "Dan\u202eiel", "👩‍💻",
	} {
		got, err := netproto.NormalizeDisplayName(name)
		if err != nil {
			fmt.Printf("normalize_display_name\t%s\t=>\terr\t%s\n", hs(name), hs(err.Error()))
		} else {
			fmt.Printf("normalize_display_name\t%s\t=>\tok\t%s\n", hs(name), hs(got))
		}
	}

	// 7. ServerTextSet, ServerBroadcast, CustomMetadata.
	for _, tc := range []struct {
		key string
		val *string
	}{
		{"server_name", pStr("")},
		{"server_name", pStr(strings.Repeat("é", 128))},
		{"server_name", pStr(strings.Repeat("é", 129))},
		{"server_name", pStr("a\nb")},
		{"server_name", pStr("a\rb")},
		{"motd", pStr(strings.Repeat("é", 32768))},
		{"announcement", pStr(strings.Repeat("é", 32769))},
		{"server_rules", pStr("Rules\nwith lines")},
		{"motd", pStr("a\x00b")},
		{"owner_id", pStr("1")},
		{"motd", nil},
	} {
		present := tc.val != nil
		v := ""
		if present {
			v = *tc.val
		}
		fmt.Printf("server_text\t%s\t%t\t%s\t=>\t%t\n", hs(tc.key), present, hs(v), (netproto.ServerTextSet{Key: tc.key, Value: tc.val}).Valid())
	}
	for _, text := range []string{"", "   ", "hello", "hi\x00", strings.Repeat("a", 2048), strings.Repeat("a", 2049)} {
		fmt.Printf("server_broadcast\t%s\t=>\t%t\n", hs(text), (netproto.ServerBroadcast{Text: text}).Valid())
	}
	for _, q := range []netproto.CustomMetadataQuery{
		{UniqueID: "uid"},
		{UniqueID: "uid", AfterKey: "k", Limit: 100},
		{UniqueID: "uid", Limit: 101},
		{UniqueID: "uid", Limit: -1},
		{UniqueID: "uid", AfterKey: "\x00"},
		{UniqueID: ""},
		{UniqueID: strings.Repeat("a", 129)},
	} {
		fmt.Printf("custom_meta_query\t%s\t%s\t%d\t=>\t%t\n", hs(q.UniqueID), hs(q.AfterKey), q.Limit, q.Valid())
	}
	empty, textVal, oversized := "", "value\nwith lines", strings.Repeat("x", netproto.MaxCustomMetadataValueBytes+1)
	nulVal := "a\x00b"
	for _, c := range []netproto.CustomMetadataChange{
		{UniqueID: "uid", Key: "role", Value: &textVal},
		{UniqueID: "uid", Key: "role", Value: &empty},
		{UniqueID: "uid", Key: "role", Delete: true},
		{UniqueID: "uid", Key: "role", Value: &empty, Delete: true},
		{UniqueID: "uid", Key: "role"},
		{Key: "role", Value: &textVal},
		{UniqueID: "uid", Key: "role\n", Value: &textVal},
		{UniqueID: "uid", Key: "role", Value: &oversized},
		{UniqueID: "uid", Key: "role", Value: &nulVal},
	} {
		present := c.Value != nil
		v := ""
		if present {
			v = *c.Value
		}
		fmt.Printf("custom_meta_change\t%s\t%s\t%t\t%s\t%t\t=>\t%t\n", hs(c.UniqueID), hs(c.Key), present, hs(v), c.Delete, c.Valid())
	}

	// 8. Webhook, MediaLimits, ChatAccepted, ChatFilters, ClientRemoved, Position.
	for _, r := range []netproto.WebhookRequest{
		{Action: "list", ChannelID: 1},
		{Action: "list", ChannelID: 1, ID: 1},
		{Action: "create", ChannelID: 1, Name: "Builds"},
		{Action: "create", ChannelID: 1, Name: "Builds", ID: 1},
		{Action: "create", ChannelID: 1, Name: " Builds"},
		{Action: "create", ChannelID: 0, Name: "Global"},
		{Action: "create", ChannelID: 1, Name: "Spoof\nname"},
		{Action: "create", ChannelID: 1, Name: "Hidden\u202Ename"},
		{Action: "create", ChannelID: 1, Name: "ok\u200dname"},
		{Action: "create", ChannelID: 1, Name: strings.Repeat("a", 60)},
		{Action: "create", ChannelID: 1, Name: strings.Repeat("a", 61)},
		{Action: "create", ChannelID: 1, Name: "   "},
		{Action: "revoke", ChannelID: 1, ID: 1},
		{Action: "revoke", ChannelID: 1, ID: 0},
		{Action: "revoke", ChannelID: 1, ID: -1},
		{Action: "other", ChannelID: 1},
	} {
		fmt.Printf("webhook_req\t%s\t%d\t%d\t%s\t=>\t%t\n", hs(r.Action), r.ChannelID, r.ID, hs(r.Name), r.Valid())
	}
	for _, m := range []netproto.MediaLimitsSet{
		{pInt(0), pInt(0), pInt(0)},
		{pInt(800000), pInt(640), pInt(360)},
		{pInt(100000000), pInt(16383), pInt(16383)},
		{nil, pInt(0), pInt(0)},
		{pInt(0), nil, pInt(0)},
		{pInt(0), pInt(0), nil},
		{pInt(0), pInt(640), pInt(0)},
		{pInt(0), pInt(0), pInt(360)},
		{pInt(-1), pInt(0), pInt(0)},
		{pInt(100000001), pInt(0), pInt(0)},
		{pInt(0), pInt(16384), pInt(1)},
	} {
		got, ok := m.Limits()
		bp, wp, hp := m.VideoMaxBitrate != nil, m.VideoMaxWidth != nil, m.VideoMaxHeight != nil
		bv, wv, hv := 0, 0, 0
		if bp {
			bv = *m.VideoMaxBitrate
		}
		if wp {
			wv = *m.VideoMaxWidth
		}
		if hp {
			hv = *m.VideoMaxHeight
		}
		fmt.Printf("media_limits\t%t\t%d\t%t\t%d\t%t\t%d\t=>\t%d\t%d\t%d\t%t\n",
			bp, bv, wp, wv, hp, hv, got.VideoMaxBitrate, got.VideoMaxWidth, got.VideoMaxHeight, ok)
	}
	for _, tc := range []struct {
		s netproto.ChatSend
		a netproto.ChatAccepted
	}{
		{netproto.ChatSend{ClientMsgID: "r1"}, netproto.ChatAccepted{ClientMsgID: "r1", Disposition: netproto.ChatStored, MessageID: 5}},
		{netproto.ChatSend{ClientMsgID: "r1"}, netproto.ChatAccepted{ClientMsgID: "r1", Disposition: netproto.ChatStored, MessageID: 0}},
		{netproto.ChatSend{ClientMsgID: "r1", ChannelID: "7"}, netproto.ChatAccepted{ClientMsgID: "r1", ChannelID: "7", Disposition: netproto.ChatStored, MessageID: 1}},
		{netproto.ChatSend{ClientMsgID: "r1", ToUniqueID: "bob"}, netproto.ChatAccepted{ClientMsgID: "r1", ToUniqueID: "bob", Disposition: netproto.ChatRelayed}},
		{netproto.ChatSend{ClientMsgID: "r1", ToUniqueID: "bob"}, netproto.ChatAccepted{ClientMsgID: "r1", ToUniqueID: "bob", Disposition: netproto.ChatQueued}},
		{netproto.ChatSend{ClientMsgID: "r1", ToUniqueID: "bob"}, netproto.ChatAccepted{ClientMsgID: "r1", ToUniqueID: "bob", Disposition: netproto.ChatQueued, MessageID: 1}},
		{netproto.ChatSend{ClientMsgID: "r1", ToClientID: "c1"}, netproto.ChatAccepted{ClientMsgID: "r1", ToClientID: "c1", Disposition: netproto.ChatRelayed}},
		{netproto.ChatSend{ClientMsgID: "r1", ToClientID: "c1"}, netproto.ChatAccepted{ClientMsgID: "r1", ToClientID: "c1", Disposition: netproto.ChatQueued}},
		{netproto.ChatSend{}, netproto.ChatAccepted{Disposition: netproto.ChatStored, MessageID: 1}},
	} {
		fmt.Printf("chat_accepted\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%d\t=>\t%t\n",
			hs(tc.s.ClientMsgID), hs(tc.s.ChannelID), hs(tc.s.ToUniqueID), hs(tc.s.ToClientID),
			hs(tc.a.ClientMsgID), hs(tc.a.ChannelID), hs(tc.a.ToUniqueID), hs(tc.a.ToClientID),
			hs(tc.a.Disposition), tc.a.MessageID, tc.a.Matches(tc.s))
	}
	for _, lens := range [][3]int{{-1, -1, -1}, {0, 0, 0}, {4096, 4096, 4096}, {4097, -1, -1}, {-1, 4097, -1}, {-1, -1, 4097}} {
		var p netproto.ChatFilterSet
		if lens[0] >= 0 {
			s := strings.Repeat("a", lens[0])
			p.WordFilter = &s
		}
		if lens[1] >= 0 {
			s := strings.Repeat("b", lens[1])
			p.LinkBlacklist = &s
		}
		if lens[2] >= 0 {
			s := strings.Repeat("c", lens[2])
			p.LinkWhitelist = &s
		}
		fmt.Printf("chat_filters\t%d\t%d\t%d\t=>\t%t\n", lens[0], lens[1], lens[2], p.ValidLists())
	}
	for _, tc := range []struct {
		k netproto.KickClient
		r netproto.ClientRemoved
	}{
		{netproto.KickClient{ClientID: "t", ExpectedChannelID: 4}, netproto.ClientRemoved{ClientID: "t", ChannelID: 4}},
		{netproto.KickClient{ClientID: "t", ExpectedChannelID: 4}, netproto.ClientRemoved{ClientID: "t", ChannelID: 4, CleanupPending: true}},
		{netproto.KickClient{ClientID: "t", FromServer: true}, netproto.ClientRemoved{ClientID: "t", FromServer: true}},
		{netproto.KickClient{ClientID: "t", FromServer: true}, netproto.ClientRemoved{ClientID: "t", FromServer: true, Persistence: netproto.BanSaved}},
		{netproto.KickClient{ClientID: "t", FromServer: true, Ban: true}, netproto.ClientRemoved{ClientID: "t", FromServer: true, Ban: true, Persistence: netproto.BanSaved}},
		{netproto.KickClient{ClientID: "t", FromServer: true, Ban: true}, netproto.ClientRemoved{ClientID: "t", FromServer: true, Ban: true, Persistence: netproto.BanUnconfirmed}},
		{netproto.KickClient{ClientID: "t", FromServer: true, Ban: true}, netproto.ClientRemoved{ClientID: "t", FromServer: true, Ban: true, Persistence: ""}},
		{netproto.KickClient{}, netproto.ClientRemoved{ChannelID: 4}},
	} {
		fmt.Printf("client_removed\t%s\t%t\t%t\t%d\t%s\t%t\t%t\t%d\t%s\t%t\t=>\t%t\n",
			hs(tc.k.ClientID), tc.k.FromServer, tc.k.Ban, tc.k.ExpectedChannelID,
			hs(tc.r.ClientID), tc.r.FromServer, tc.r.Ban, tc.r.ChannelID, hs(string(tc.r.Persistence)), tc.r.CleanupPending,
			tc.r.Matches(tc.k))
	}
	for _, p := range []netproto.PositionUpdate{
		{ChannelID: 1, Context: "map", X: 1000000, Y: -1000000, Z: 0},
		{ChannelID: 1, Context: "map", X: 1000001, Y: 0, Z: 0},
		{ChannelID: 1, Context: "map", X: math.NaN(), Y: 0, Z: 0},
		{ChannelID: 1, Context: "map", X: math.Inf(1), Y: 0, Z: 0},
		{ChannelID: 1, Context: "map", X: math.Inf(-1), Y: 0, Z: 0},
		{ChannelID: 1, Context: "", X: 0, Y: 0, Z: 0},
		{ChannelID: 1, Context: strings.Repeat("x", 128), X: 0, Y: 0, Z: 0},
		{ChannelID: 1, Context: strings.Repeat("x", 129), X: 0, Y: 0, Z: 0},
	} {
		fmt.Printf("position\t%s\t%s\t%s\t%s\t=>\t%t\n",
			hs(p.Context), fmtOptF64(&p.X), fmtOptF64(&p.Y), fmtOptF64(&p.Z), p.ValidPosition())
	}
	for _, sc := range []netproto.ServerConfig{
		{MaxClients: 0, ClientTimeoutSeconds: 30, OpusBitrate: 6000},
		{MaxClients: 100, ClientTimeoutSeconds: 120, OpusBitrate: 64000, OpusFEC: true, OpusStereo: true},
		{MaxClients: 100000, ClientTimeoutSeconds: 86400, OpusBitrate: 510000},
		{MaxClients: -1, ClientTimeoutSeconds: 30, OpusBitrate: 6000},
		{MaxClients: 100001, ClientTimeoutSeconds: 30, OpusBitrate: 6000},
		{MaxClients: 0, ClientTimeoutSeconds: 29, OpusBitrate: 6000},
		{MaxClients: 0, ClientTimeoutSeconds: 86401, OpusBitrate: 6000},
		{MaxClients: 0, ClientTimeoutSeconds: 30, OpusBitrate: 5999},
		{MaxClients: 0, ClientTimeoutSeconds: 30, OpusBitrate: 510001},
	} {
		fmt.Printf("server_config_limits\t%d\t%d\t%d\t=>\t%t\n",
			sc.MaxClients, sc.ClientTimeoutSeconds, sc.OpusBitrate, sc.ValidLimits())
	}

	// 9. Devices, transcripts, revocation, passkeys, history envelope.
	for _, k := range []string{"", "  abc  ", "-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----\n"} {
		fmt.Printf("key_fingerprint\t%s\t=>\t%s\n", hs(k), netproto.KeyFingerprint(k))
	}
	goodBinding := "tls-sha256:" + strings.Repeat("ab", 32)
	for _, b := range []string{
		goodBinding,
		"tls-sha256:" + strings.Repeat("09", 32),
		"tls-sha256:" + strings.Repeat("AB", 32),
		"tls-sha256:ab",
		"sha256:" + strings.Repeat("ab", 32),
		"tls-sha256:" + strings.Repeat("ag", 32),
	} {
		fmt.Printf("valid_server_binding\t%s\t=>\t%t\n", hs(b), netproto.ValidServerBinding(b))
	}
	for _, v := range []string{"00:00", "23:59", "09:30", "24:00", "12:60", "9:30", "ab:cd", "12-30", ""} {
		if m, ok := netproto.ClockMinutes(v); ok {
			fmt.Printf("clock_minutes\t%s\t=>\tok\t%d\n", hs(v), m)
		} else {
			fmt.Printf("clock_minutes\t%s\t=>\tnone\n", hs(v))
		}
	}
	for _, rm := range []netproto.ReadMarker{
		{Scope: netproto.ReadScopeDM, ID: "peer"},
		{Scope: netproto.ReadScopeConversation, ID: "g1", MessageID: "m1"},
		{Scope: netproto.ReadScopeChannel, ID: "7", MessageID: strings.Repeat("a", 128)},
		{Scope: netproto.ReadScopeChannel, ID: "7", MessageID: strings.Repeat("a", 129)},
		{Scope: "other", ID: "1"},
		{Scope: netproto.ReadScopeDM, ID: ""},
	} {
		fmt.Printf("read_marker\t%s\t%s\t%s\t=>\t%t\n", hs(rm.Scope), hs(rm.ID), hs(rm.MessageID), rm.Valid())
	}
	fmt.Printf("device_transcript\tlink_claim\t%s\t%s\t%s\t=>\t%s\n", hs("l1"), hs("ed"), hs("x"), hx(netproto.LinkClaimTranscript("l1", "ed", "x")))
	fmt.Printf("device_transcript\tdevice_key_claim\t%s\t%s\t%s\t=>\t%s\n", hs(netproto.DeviceKeyClaimRef("alice")), hs("ed"), hs("x"), hx(netproto.DeviceKeyClaimTranscript(netproto.DeviceKeyClaimRef("alice"), "ed", "x")))
	fmt.Printf("device_transcript\tdevice_approval\t%s\t%s\t%s\t%s\t=>\t%s\n", hs("alice"), hs("d1"), hs("ed"), hs("x"), hx(netproto.DeviceApprovalTranscript("alice", "d1", "ed", "x")))
	fmt.Printf("device_transcript\tdevice_link_binding\t%s\t%s\t%s\t%s\t%s\t=>\t%s\n", hs("alice"), hs("d1"), hs("ed"), hs("x"), hs(goodBinding), hx(netproto.DeviceLinkBindingTranscript("alice", "d1", "ed", "x", goodBinding)))
	fmt.Printf("device_transcript\tdevice_revocation\t%s\t%s\t%s\t%s\t%s\t%d\t%s\t=>\t%s\n",
		hs("alice"), hs("desk"), hs("phone"), hs("ed\npem"), hs("xpub"), 1800000000, hs("user"),
		hx(netproto.DeviceRevocationTranscript("alice", "desk", "phone", "ed\npem", "xpub", 1800000000, "user")))
	cert := netproto.PasskeyCertificate{Principal: "alice", Issuer: "desk", CredentialID: "cred-1", Algorithm: -7, PublicKey: []byte{1, 2, 3, 4}, RPID: "noxa.example", Origin: "https://noxa.example"}
	fmt.Printf("device_transcript\tpasskey_cert\t%s\t%s\t%s\t%d\t%s\t%s\t%s\t=>\t%s\n",
		hs(cert.Principal), hs(cert.Issuer), hs(cert.CredentialID), cert.Algorithm, hx(cert.PublicKey), hs(cert.RPID), hs(cert.Origin), hx(cert.Transcript()))
	fmt.Printf("device_transcript\tpasskey_challenge\t%s\t%s\t%s\t=>\t%s\n",
		hx([]byte{9, 8, 7}), hs("edpub"), hs("xpub"), hx(netproto.PasskeyDeviceChallenge([]byte{9, 8, 7}, "edpub", "xpub")))
	for _, key := range [][]byte{{}, []byte("short-key"), bytes.Repeat([]byte("k"), 64), bytes.Repeat([]byte("K"), 80)} {
		tr := netproto.LinkClaimTranscript("link-42", "edpub", "xpub")
		fmt.Printf("device_transcript\tlink_sas\t%s\t%s\t=>\t%s\n", hx(key), hx(tr), hs(netproto.LinkSAS(key, tr)))
		fmt.Printf("device_transcript\tlink_proof\t%s\t%s\t=>\t%s\n", hx(key), hx(tr), hx(netproto.LinkProof(key, tr)))
	}
	for _, tc := range []struct{ action, ref string }{
		{"", ""}, {"", "r1"}, {"edit", "r1"}, {"delete", "r1"}, {"edit", ""}, {"delete", strings.Repeat("a", 128)}, {"delete", strings.Repeat("a", 129)}, {"other", "r1"},
	} {
		fmt.Printf("valid_dm_action\t%s\t%s\t=>\t%t\n", hs(tc.action), hs(tc.ref), netproto.ValidDMAction(tc.action, tc.ref))
	}
	sig64 := bytes.Repeat([]byte{0x42}, 64)
	for _, r := range []netproto.DeviceRevocation{
		{DeviceID: "d1", Ed25519Public: "line1\nline2", X25519Public: "x1", RevokedAt: 100, Reason: "idle"},
		{DeviceID: "d1", Ed25519Public: "line1\nline2", X25519Public: "x1", RevokedAt: 100, Reason: "user", SignerDeviceID: "desk", SignedAt: 99, Signature: sig64},
		{DeviceID: "d1", Ed25519Public: "line1\nline2", X25519Public: "x1", RevokedAt: 100, Reason: "idle", SignerDeviceID: "desk", SignedAt: 99, Signature: sig64},
		{DeviceID: "d1", Ed25519Public: "line1\r\nline2", X25519Public: "x1", RevokedAt: 100},
		{DeviceID: "d1", Ed25519Public: "ok", X25519Public: "x1", RevokedAt: 100, SignedAt: 1},
		{DeviceID: "", Ed25519Public: "ok", X25519Public: "x1", RevokedAt: 100},
		{DeviceID: "d1", Ed25519Public: "ok", X25519Public: "x1", RevokedAt: -1},
		{DeviceID: "d1", Ed25519Public: "ok", X25519Public: "x1", RevokedAt: 100, Reason: "user", SignerDeviceID: "desk", SignedAt: 99, Signature: []byte{1, 2}},
	} {
		fmt.Printf("valid_revocation\t%s\t%s\t%s\t%d\t%s\t%s\t%d\t%d\t=>\t%t\t%t\n",
			hs(r.DeviceID), hs(r.Ed25519Public), hs(r.X25519Public), r.RevokedAt, hs(r.Reason), hs(r.SignerDeviceID), r.SignedAt, len(r.Signature),
			netproto.ValidRevocationFields(r), r.Signed())
	}
	for _, r := range []netproto.IntegrationDeviceRequest{
		{Action: "list", UniqueID: "u1"},
		{Action: "list", UniqueID: "u1", DeviceID: "d1"},
		{Action: "revoke", UniqueID: "u1", DeviceID: "d1"},
		{Action: "revoke", UniqueID: "u1"},
		{Action: "reset", UniqueID: "u1"},
		{Action: "reset", UniqueID: "u1", Keep: "d1"},
		{Action: "reset", UniqueID: "u1", DeviceID: "d1"},
		{Action: "other", UniqueID: "u1"},
		{Action: "list", UniqueID: ""},
	} {
		fmt.Printf("integration_device_req\t%s\t%s\t%s\t%s\t=>\t%t\n",
			hs(r.Action), hs(r.UniqueID), hs(r.DeviceID), hs(r.Keep), r.Valid())
	}
	for _, pf := range []netproto.PushFilters{
		{},
		{ChatLevel: "mentions", QuietFrom: "22:00", QuietTo: "07:00", UTCOffsetMinutes: 120, DNDUntil: 100, MutedTags: []string{"dm:bob"}, MutedKinds: []string{"poke"}},
		{ChatLevel: "invalid"},
		{QuietFrom: "24:00"},
		{QuietTo: "12:60"},
		{UTCOffsetMinutes: 14*60 + 1},
		{UTCOffsetMinutes: -14*60 - 1},
		{DNDUntil: -1},
		{MutedTags: []string{strings.Repeat("x", 161)}},
		{MutedKinds: []string{strings.Repeat("x", 33)}},
	} {
		fmt.Printf("push_filters\t%s\t%s\t%s\t%d\t%d\t%s\t%s\t=>\t%t\n",
			hs(pf.ChatLevel), hs(pf.QuietFrom), hs(pf.QuietTo), pf.UTCOffsetMinutes, pf.DNDUntil,
			hs(strings.Join(pf.MutedTags, ",")), hs(strings.Join(pf.MutedKinds, ",")), pf.Valid())
	}
	for _, dr := range []netproto.DeviceRequest{
		{Action: netproto.DeviceActionList},
		{Action: netproto.DeviceActionList, DeviceID: "d1"},
		{Action: netproto.DeviceActionSignOut},
		{Action: netproto.DeviceActionSignOut, DeviceID: "d1"},
		{Action: netproto.DeviceActionRename, DeviceID: "d1", Name: "Phone"},
		{Action: netproto.DeviceActionRename, DeviceID: "d1", Name: "   "},
		{Action: netproto.DeviceActionRevoke, DeviceID: "d1"},
		{Action: netproto.DeviceActionRevoke, DeviceID: "d1", Signature: sig64, RevokedAt: 100},
		{Action: netproto.DeviceActionRevoke, DeviceID: "d1", Signature: sig64, RevokedAt: 0},
		{Action: netproto.DeviceActionEndorse, DeviceID: "d1", Signature: sig64},
		{Action: netproto.DeviceActionKeyClaim, Signature: sig64},
		{Action: netproto.DeviceActionHistoryPut, DeviceID: "d1", History: &netproto.HistoryChunk{Seq: 0, Total: 1, Data: []byte{1, 2, 3}}},
		{Action: netproto.DeviceActionHistoryGet},
		{Action: netproto.DeviceActionHistoryAck},
		{Action: netproto.DeviceActionLinkCancel, LinkID: "l1"},
		{Action: netproto.DeviceActionLinkDecide, LinkID: "l1", Approve: false},
		{Action: netproto.DeviceActionLinkDecide, LinkID: "l1", Approve: true},
		{Action: netproto.DeviceActionLinkDecide, LinkID: "l1", Approve: true, Signature: sig64, ServerBinding: goodBinding},
		{Action: netproto.DeviceActionLinkDecide, LinkID: "l1", Approve: true, Signature: sig64, ServerBinding: "bad"},
		{Action: netproto.DeviceActionLinkClaim, LinkID: "l1", Proof: []byte{1, 2}, Ed25519PublicKey: "ed", X25519PublicKey: "x", Signature: sig64},
		{Action: netproto.DeviceActionLinkClaim, Code: "1234", Ed25519PublicKey: "ed", X25519PublicKey: "x", Signature: sig64},
		{Action: netproto.DeviceActionLinkClaim, LinkID: "l1", Code: "1234", Proof: []byte{1}, Ed25519PublicKey: "ed", X25519PublicKey: "x", Signature: sig64},
		{Action: netproto.DeviceActionLinkStatus, LinkID: "l1", Ed25519PublicKey: "ed"},
		{Action: netproto.DeviceActionPasskeyRegisterBegin},
		{Action: netproto.DeviceActionPasskeyRegisterFinish, WebAuthn: []byte("{}")},
		{Action: netproto.DeviceActionPasskeyLoginFinish, WebAuthn: []byte("{}"), Ed25519PublicKey: "ed", X25519PublicKey: "x", Signature: sig64},
		{Action: netproto.DeviceActionPasskeyDelete, PasskeyID: "pk1"},
		{Action: netproto.DeviceActionPushConfig},
		{Action: netproto.DeviceActionPushSubscribe, Subscription: &netproto.PushSubscriptionKeys{Endpoint: "https://push.example"}},
		{Action: netproto.DeviceActionPushPreferences, Preferences: &netproto.PushPreferences{}},
		{Action: netproto.DeviceActionRead, Read: &netproto.ReadMarker{Scope: netproto.ReadScopeDM, ID: "bob"}},
		{Action: "unknown"},
	} {
		subEp := ""
		if dr.Subscription != nil {
			subEp = dr.Subscription.Endpoint
		}
		fmt.Printf("device_req\t%s\t%s\t%s\t%s\t%s\t%d\t%t\t%d\t%d\t%s\t%s\t%s\t%d\t%s\t%s\t%t\t%t\t%t\t=>\t%t\n",
			hs(dr.Action), hs(dr.DeviceID), hs(dr.Name), hs(dr.LinkID), hs(dr.Code),
			len(dr.Proof), dr.Approve, len(dr.Signature), dr.RevokedAt, hs(dr.ServerBinding),
			hs(dr.Ed25519PublicKey), hs(dr.X25519PublicKey), len(dr.WebAuthn), hs(dr.PasskeyID),
			hs(subEp), dr.Preferences != nil, dr.Read != nil, dr.History != nil, dr.Valid())
	}
	// History envelope encode & decode.
	records := []byte(`[{"peer":"bob","from":"bob","body":"hi","sent_at":5}]`)
	plain, err := netproto.EncodeHistoryChunk(
		netproto.HistoryHeader{Source: "desk", Target: "phone", Transfer: "t1", Seq: 0, Total: 1},
		records,
		func([]byte) ([]byte, error) { return sig64, nil },
	)
	if err != nil {
		panic(err)
	}
	fmt.Printf("history_encode\t%s\t%s\t%s\t%d\t%d\t%s\t%s\t=>\tok\t%s\n",
		hs("desk"), hs("phone"), hs("t1"), 0, 1, hx(records), hx(sig64), hx(plain))
	if _, err := netproto.EncodeHistoryChunk(
		netproto.HistoryHeader{Source: "desk\n", Target: "phone", Transfer: "t1", Seq: 0, Total: 1},
		records,
		func([]byte) ([]byte, error) { return sig64, nil },
	); err != nil {
		fmt.Printf("history_encode\t%s\t%s\t%s\t%d\t%d\t%s\t%s\t=>\terr\t%s\n",
			hs("desk\n"), hs("phone"), hs("t1"), 0, 1, hx(records), hx(sig64), hs(err.Error()))
	}
	foldedHistory := []byte(strings.Replace(string(plain), `"source":`, "\"\u017fource\":", 1))
	for _, cand := range [][]byte{
		plain,
		foldedHistory,
		records,
		append([]byte(nil), plain[:len(plain)-2]...),
		[]byte(strings.Replace(string(plain), `"seq":0`, `"seq":1`, 1)),
	} {
		h, recs, err := netproto.DecodeHistoryChunk(cand)
		if err != nil {
			fmt.Printf("history_decode\t%s\t=>\terr\t%s\n", hx(cand), hs(err.Error()))
		} else {
			fmt.Printf("history_decode\t%s\t=>\tok\t%s\t%s\t%s\t%d\t%d\t%s\t%s\t%s\n",
				hx(cand), hs(h.Source), hs(h.Target), hs(h.Transfer), h.Seq, h.Total, h.Digest, hx(h.Signature), hx(recs))
		}
		fmt.Printf("is_history_envelope\t%s\t=>\t%t\n", hx(cand), netproto.IsHistoryEnvelope(string(cand)))
	}

	// 10. OlmDirectoryRequest & OlmAdmissionRequest decoding.
	dirCases := []string{
		`{"request_id":"retry-1","claim_until":1900000000,"action":"claim","account_epoch":1,"principal":"bob","device_id":"phone"}`,
		`{"request_id":"own-1","action":"own_state"}`,
		`{"request_id":"pub-1","action":"publish","bundle":{"version":"noxa-olm-directory-v1","one_time_keys":[{"id":"a","key":"b"}],"signature":"AQID"}}`,
		`{"request_id":"a","request_id":"b","claim_until":1900000000,"action":"claim","account_epoch":1,"principal":"bob","device_id":"phone"}`,
		`{"request_id":"a","Request_ID":"b","claim_until":1900000000,"action":"claim","account_epoch":1,"principal":"bob","device_id":"phone"}`,
		`{"Request_ID":"a","claim_until":1900000000,"action":"claim","account_epoch":1,"principal":"bob","device_id":"phone"}`,
		`{"reque\u017ft_id":"a","claim_until":1900000000,"action":"claim","account_epoch":1,"principal":"bob","device_id":"phone"}`,
		`{"request_id":"a","claim_until":1900000000,"action":"claim","account_epoch":1,"principal":"bob","device_id":"phone"} {}`,
		`{"request_id":"a","claim_until":1900000000,"action":"claim","account_epoch":1,"principal":"bob","device_id":"phone","unknown":true}`,
		`{"request_id":"a","action":"publish","principal":"other","bundle":{}}`,
		`{"request_id":"a","action":"own_state","principal":"bob"}`,
		`{"request_id":"a","action":"publish","bundle":{"one_time_keys":[{"id":"a","ID":"b","key":"c"}]}}`,
		`{"request_id":"a","action":"publish","bundle":null}`,
		string(bytes.Repeat([]byte(" "), olmdir.MaxBytes+1)),
	}
	for _, raw := range dirCases {
		r, err := netproto.DecodeOlmDirectoryRequest(&netproto.Frame{Payload: []byte(raw)})
		if err != nil {
			fmt.Printf("olm_dir_decode\t%s\t=>\terr\n", hs(raw))
		} else {
			fmt.Printf("olm_dir_decode\t%s\t=>\tok\t%s\t%s\t%d\t%d\t%s\t%s\t%t\n",
				hs(raw), r.Action, r.RequestID, r.AccountEpoch, r.ClaimUntil, r.Principal, r.DeviceID, r.Bundle != nil)
		}
	}

	admCases := []string{
		`{"request_id":"s1","account_epoch":1,"action":"snapshot","scope":"direct","peer":"bob","target_device":"phone"}`,
		`{"request_id":"s2","account_epoch":1,"action":"snapshot","scope":"direct","peer":"bob"}`,
		`{"request_id":"s3","account_epoch":1,"action":"snapshot","scope":"group","conversation":"g1"}`,
		`{"request_id":"s4","account_epoch":1,"action":"snapshot","scope":"group","conversation":"g1","target_device":"phone"}`,
		`{"request_id":"s5","account_epoch":1,"action":"snapshot","scope":"direct","target_device":"phone"}`,
		`{"request_id":"s6","account_epoch":1,"action":"snapshot","scope":"direct","peer":"bob","target_device":"phone\n"}`,
		`{"request_id":"p1","account_epoch":1,"action":"put_part","attempt_id":"42","part":0,"data":"AQID"}`,
		`{"request_id":"p2","account_epoch":1,"action":"put_part","attempt_id":"42","part":8,"data":"AQID"}`,
		`{"request_id":"p3","account_epoch":1,"action":"put_part","attempt_id":"042","part":0,"data":"AQID"}`,
		`{"request_id":"f1","account_epoch":1,"action":"finalize","attempt_id":"1"}`,
		`{"request_id":"a1","account_epoch":1,"action":"receive_ack","delivery_id":"d1","digest":"` + strings.Repeat("a", 64) + `"}`,
		`{"request_id":"a2","account_epoch":1,"action":"receive_ack","delivery_id":"d1","digest":"short"}`,
		`{"request_id":"d1","account_epoch":1,"action":"deliveries"}`,
		`{"request_id":"c1","account_epoch":1,"action":"close_keys","keys":["k1","k2"]}`,
		`{"request_id":"c2","account_epoch":1,"action":"close_keys","keys":[]}`,
		`{"request_id":"r1","account_epoch":1,"action":"reset_chain","target_device":"phone","after_epoch":1}`,
		`{"request_id":"r2","account_epoch":1,"action":"reset_chain","target_device":"phone","after_epoch":0}`,
		`{"request_id":"r3","account_epoch":1,"action":"reset","reset":{},"bundle":{}}`,
		`{"request_id":"r4","account_epoch":1,"action":"reset","reset":{}}`,
		`{"request_id":"u1","account_epoch":0,"action":"deliveries"}`,
		`{"request_id":"u2","account_epoch":1,"action":"deliveries","unknown":1}`,
		`{"request_id":"u3","account_epoch":1,"action":"begin","manifest":null}`,
	}
	for _, raw := range admCases {
		r, err := netproto.DecodeOlmAdmissionRequest(&netproto.Frame{Payload: []byte(raw)})
		if err != nil {
			fmt.Printf("olm_adm_decode\t%s\t=>\terr\t%s\n", hs(raw), hs(err.Error()))
		} else {
			fmt.Printf("olm_adm_decode\t%s\t=>\tok\t%s\t%s\t%d\t%s\t%d\t%d\t%s\t%s\t%s\t%s\t%d\t%d\n",
				hs(raw), r.Action, r.RequestID, r.AccountEpoch, r.AttemptID, r.Part, len(r.Data),
				r.Scope, r.Peer, r.Conversation, r.TargetDevice, r.AfterEpoch, len(r.Keys))
		}
	}

	// 11. Channel invites, Calls, Conversations, Discussions, IntegrationBots, Polls.
	tok := strings.Repeat("A", 43)
	for _, t := range []string{tok, strings.Repeat("A", 42) + "B", "short", tok + "=", strings.Repeat("-", 43)} {
		fmt.Printf("valid_invite_token\t%s\t=>\t%t\n", hs(t), netproto.ValidInviteToken(t))
	}
	for _, r := range []netproto.ChannelInviteRequest{
		{Action: "get", ChannelID: 1},
		{Action: "revoke", ChannelID: 1},
		{Action: "regenerate", ChannelID: 1, Access: "guest"},
		{Action: "regenerate", ChannelID: 1, Access: "member"},
		{Action: "resolve", ChannelID: 1, Token: tok},
		{Action: "get", ChannelID: 0},
		{Action: "get", ChannelID: 1, Token: tok},
		{Action: "regenerate", ChannelID: 1, Access: "owner"},
		{Action: "resolve", ChannelID: 1, Token: "short"},
	} {
		fmt.Printf("channel_invite\t%s\t%d\t%s\t%s\t=>\t%t\n", hs(r.Action), r.ChannelID, hs(r.Access), hs(r.Token), r.Valid())
	}

	baseCall := netproto.CallSession{
		ID: "call", Caller: "alice", CreatedAt: 100, RingUntil: 130, Revision: 1,
		Participants: []netproto.CallParticipant{
			{UniqueID: "alice", ClientID: "a", State: "accepted"},
			{UniqueID: "bob", ClientID: "b", State: "ringing"},
			{UniqueID: "carol", ClientID: "c", State: "ringing"},
		},
	}
	for _, step := range []struct {
		actor, action string
		now           int64
	}{
		{"bob", "accept", 110},
		{"bob", "accept", 130},
		{"bob", "decline", 110},
		{"alice", "cancel", 110},
		{"bob", "cancel", 110},
		{"outsider", "accept", 110},
		{"alice", "leave", 110},
		{"bob", "leave", 110},
		{"bob", "unknown", 110},
	} {
		next, err := baseCall.Change(step.actor, step.action, step.now)
		if err != nil {
			fmt.Printf("call_change\t%s\t%s\t%d\t=>\terr\t%s\n", step.actor, step.action, step.now, hs(err.Error()))
		} else {
			fmt.Printf("call_change\t%s\t%s\t%d\t=>\tok\t%d\t%d\t%s\n", step.actor, step.action, step.now, next.Revision, next.EndedAt, fmtCallStates(next))
		}
	}
	for _, now := range []int64{129, 130, 150} {
		next, changed := baseCall.Expire(now)
		fmt.Printf("call_expire\t%d\t=>\t%t\t%d\t%d\t%s\n", now, changed, next.Revision, next.EndedAt, fmtCallStates(next))
	}

	for _, name := range []string{"", "   ", "Friends", strings.Repeat("ä", 80), strings.Repeat("ä", 81)} {
		fmt.Printf("conv_name\t%s\t=>\t%t\n", hs(name), netproto.ValidConversationName(name))
	}
	baseConv := netproto.Conversation{
		ID: "g", Name: "Friends", Owner: "alice", Revision: 3, Epoch: 2,
		Members: []netproto.ConversationMember{
			{UniqueID: "alice", JoinedEpoch: 1},
			{UniqueID: "bob", JoinedEpoch: 2},
			{UniqueID: "carol", Pending: true},
		},
	}
	for _, tc := range []struct {
		actor, action, target, name string
		rev, mid                    int64
	}{
		{"alice", "invite", "dave", "", 3, 0},
		{"alice", "invite", "bob", "", 3, 0},
		{"carol", "accept", "", "", 3, 0},
		{"carol", "decline", "", "", 3, 0},
		{"bob", "leave", "", "", 3, 0},
		{"alice", "leave", "", "", 3, 0},
		{"alice", "remove", "bob", "", 3, 0},
		{"alice", "remove", "carol", "", 3, 0},
		{"alice", "transfer", "bob", "", 3, 0},
		{"alice", "transfer", "carol", "", 3, 0},
		{"alice", "rename", "", " New Name ", 3, 0},
		{"alice", "delete_message", "", "", 3, 7},
		{"alice", "delete_message", "", "", 3, 0},
		{"alice", "delete", "", "", 3, 0},
		{"bob", "delete", "", "", 3, 0},
		{"alice", "remove", "bob", "", 2, 0},
		{"mallory", "accept", "", "", 3, 0},
		{"alice", "bogus", "", "", 3, 0},
	} {
		next, err := netproto.ChangeConversation(baseConv, tc.actor, netproto.ConversationRequest{
			ID: "g", Revision: tc.rev, Action: tc.action, Target: tc.target, Name: tc.name, MessageID: tc.mid,
		})
		if err != nil {
			fmt.Printf("conv_change\t%s\t%s\t%d\t%s\t%s\t%d\t=>\terr\t%s\n",
				tc.actor, tc.action, tc.rev, tc.target, hs(tc.name), tc.mid, hs(err.Error()))
		} else {
			fmt.Printf("conv_change\t%s\t%s\t%d\t%s\t%s\t%d\t=>\tok\t%s\t%s\t%d\t%d\t%s\n",
				tc.actor, tc.action, tc.rev, tc.target, hs(tc.name), tc.mid,
				next.Owner, hs(next.Name), next.Revision, next.Epoch, fmtConvMembers(next))
		}
	}
	goodEnv := base64.StdEncoding.EncodeToString(make([]byte, 40))
	for _, tc := range []struct {
		actor  string
		epoch  int64
		ref    string
		envB   string
		devKey string
		devEnv string
	}{
		{"alice", 2, "ref", goodEnv, "", ""},
		{"alice", 2, "ref", goodEnv, "bob/phone", goodEnv},
		{"alice", 2, "ref", goodEnv + "\n", "", ""},
		{"alice", 2, "ref", "plaintext", "", ""},
		{"alice", 1, "ref", goodEnv, "", ""},
		{"carol", 2, "ref", goodEnv, "", ""},
		{"mallory", 2, "ref", goodEnv, "", ""},
		{"alice", 2, "ref", goodEnv, "carol/phone", goodEnv},
		{"alice", 2, "ref", goodEnv, "bob/", goodEnv},
	} {
		m := netproto.ConversationSend{
			Epoch:     tc.epoch,
			Reference: tc.ref,
			Envelopes: map[string]string{"alice": goodEnv, "bob": tc.envB},
		}
		if tc.devKey != "" {
			m.DeviceEnvelopes = map[string]string{tc.devKey: tc.devEnv}
		}
		err := m.Validate(baseConv, tc.actor)
		if err != nil {
			fmt.Printf("conv_send\t%s\t%d\t%s\t%s\t%s\t%s\t=>\terr\t%s\n",
				tc.actor, tc.epoch, hs(tc.ref), hs(tc.envB), hs(tc.devKey), hs(tc.devEnv), hs(err.Error()))
		} else {
			fmt.Printf("conv_send\t%s\t%d\t%s\t%s\t%s\t%s\t=>\tok\n",
				tc.actor, tc.epoch, hs(tc.ref), hs(tc.envB), hs(tc.devKey), hs(tc.devEnv))
		}
	}

	for _, r := range []netproto.DiscussionRequest{
		{Action: "list", ChannelID: 1},
		{Action: "history", ChannelID: 1, ThreadID: 1},
		{Action: "edit", ChannelID: 1, ThreadID: 1, Title: "Fixed"},
		{Action: "edit", ChannelID: 1, ThreadID: 1},
		{Action: "delete_message", ChannelID: 1, ThreadID: 1, MessageID: 2},
		{Action: "delete_message", ChannelID: 1, ThreadID: 1},
		{Action: "delete", ChannelID: 1, ThreadID: 1, MessageID: 2},
		{Action: "create", ChannelID: 1, Title: "Maps", RequestID: "r1", Tags: []string{"Question"}, AutoArchiveHours: 72},
		{Action: "create", ChannelID: 1, Title: "Maps", RequestID: "r1", AutoArchiveHours: 12},
		{Action: "list", ChannelID: 1, Tags: []string{"a", "a"}},
		{Action: "send", ChannelID: 1, ThreadID: 1, RequestID: "r1"},
		{Action: "send", ChannelID: 1, RequestID: "r1"},
		{Action: "destroy", ChannelID: 1},
	} {
		tags := strings.Join(r.Tags, ",")
		err := r.Validate()
		if err != nil {
			fmt.Printf("discussion_req\t%s\t%d\t%d\t%d\t%s\t%s\t%s\t%d\t=>\terr\t%s\n",
				r.Action, r.ChannelID, r.ThreadID, r.MessageID, hs(r.Title), hs(tags), hs(r.RequestID), r.AutoArchiveHours, hs(err.Error()))
		} else {
			fmt.Printf("discussion_req\t%s\t%d\t%d\t%d\t%s\t%s\t%s\t%d\t=>\tok\n",
				r.Action, r.ChannelID, r.ThreadID, r.MessageID, hs(r.Title), hs(tags), hs(r.RequestID), r.AutoArchiveHours)
		}
	}

	for _, tc := range []netproto.MessageBulkDelete{
		{ChannelID: 3, MessageIDs: []int64{9}},
		{ChannelID: 0, MessageIDs: []int64{1, 2, 3}},
		{ChannelID: 3},
		{ChannelID: 3, MessageIDs: []int64{4, 4}},
		{ChannelID: 3, MessageIDs: []int64{0}},
		{ChannelID: -1, MessageIDs: []int64{1}},
	} {
		parts := make([]string, len(tc.MessageIDs))
		for i, id := range tc.MessageIDs {
			parts[i] = strconv.FormatInt(id, 10)
		}
		fmt.Printf("bulk_delete\t%d\t%s\t=>\t%t\n", tc.ChannelID, strings.Join(parts, ","), tc.Valid())
	}
	for _, s := range []netproto.IntegrationScopesSet{
		{UniqueID: "u", Scopes: []string{}},
		{UniqueID: "u", Full: true},
		{UniqueID: "u"},
		{UniqueID: "u", Full: true, Scopes: []string{"server:read"}},
		{UniqueID: "", Scopes: []string{}},
	} {
		spec := "nil"
		if s.Scopes != nil {
			spec = "some:" + strings.Join(s.Scopes, ",")
		}
		fmt.Printf("int_scopes_set\t%s\t%t\t%s\t=>\t%t\n", hs(s.UniqueID), s.Full, spec, s.Valid())
	}

	now := time.Unix(1_800_000_000, 0)
	validPoll := netproto.PollDefinition{Question: "When?", Options: []string{"Today", "Tomorrow"}, ClosesAt: now.Add(time.Hour).Unix()}
	for _, p := range []netproto.PollDefinition{
		validPoll,
		{Question: "  ", Options: []string{"A", "B"}, ClosesAt: now.Add(time.Hour).Unix()},
		{Question: "Q?", Options: []string{"A"}, ClosesAt: now.Add(time.Hour).Unix()},
		{Question: "Q?", Options: []string{"Today", " today "}, ClosesAt: now.Add(time.Hour).Unix()},
		{Question: "Q?", Options: []string{"\u0130", "i"}, ClosesAt: now.Add(time.Hour).Unix()},
		{Question: "Q?", Options: []string{"\u0130", "i\u0307"}, ClosesAt: now.Add(time.Hour).Unix()},
		{Question: "Q?", Options: []string{"A\u03A3", "a\u03C3"}, ClosesAt: now.Add(time.Hour).Unix()},
		{Question: "Q?", Options: []string{"A\u03A3", "a\u03C2"}, ClosesAt: now.Add(time.Hour).Unix()},
		{Question: "Q?", Options: []string{"A", "B"}, ClosesAt: now.Unix()},
		{Question: "Q?", Options: []string{"A", "B"}, ClosesAt: now.Add(8 * 24 * time.Hour).Unix()},
	} {
		opts := strings.Join(p.Options, "|")
		err := p.Validate(now)
		if err != nil {
			fmt.Printf("poll_validate\t%s\t%s\t%t\t%d\t%d\t=>\terr\t%s\n", hs(p.Question), hs(opts), p.Multiple, p.ClosesAt, now.Unix(), hs(err.Error()))
		} else {
			fmt.Printf("poll_validate\t%s\t%s\t%t\t%d\t%d\t=>\tok\n", hs(p.Question), hs(opts), p.Multiple, p.ClosesAt, now.Unix())
		}
	}
	encPoll, err := netproto.EncodePoll(validPoll)
	if err != nil {
		panic(err)
	}
	fmt.Printf("poll_encode\t%s\t%s\t%t\t%d\t=>\t%s\n", hs(validPoll.Question), hs(strings.Join(validPoll.Options, "|")), validPoll.Multiple, validPoll.ClosesAt, hs(encPoll))
	for _, body := range []string{
		encPoll,
		netproto.PollPrefix + "{\"que\u017ftion\":\"When?\",\"option\u017f\":[\"A\",\"B\"],\"multiple\":true,\"clo\u017fe\u017f_at\":42}",
		"ordinary message",
		netproto.PollPrefix + `{"question":"bad","unknown":true}`,
		netproto.PollPrefix + `{"question":"ok","options":["a","b"],"multiple":false,"closes_at":5} {}`,
		netproto.PollPrefix + `{invalid`,
	} {
		p, isPoll, err := netproto.DecodePoll(body)
		switch {
		case !isPoll:
			fmt.Printf("poll_decode\t%s\t=>\tnone\n", hs(body))
		case err != nil:
			fmt.Printf("poll_decode\t%s\t=>\terr\t%s\n", hs(body), hs(err.Error()))
		default:
			fmt.Printf("poll_decode\t%s\t=>\tok\t%s\t%s\t%t\t%d\n", hs(body), hs(p.Question), hs(strings.Join(p.Options, "|")), p.Multiple, p.ClosesAt)
		}
	}

	// 12. Diagnostics: ValidClientVersion, VoiceICETransport, VideoSenderDiagnostics, VoiceTelemetry.
	for _, v := range []string{"", "0.7.1", "v1.0-rc1 (linux)", "bad\nver", "bad\x7fver", "ü", strings.Repeat("a", 100), strings.Repeat("a", 101)} {
		fmt.Printf("valid_client_version\t%s\t=>\t%t\n", hs(v), netproto.ValidClientVersion(v))
	}
	for _, t := range []netproto.VoiceICETransport{
		{Protocol: "udp", LocalCandidate: "host", RemoteCandidate: "srflx", RelayProtocol: "tls"},
		{Protocol: "tls", LocalCandidate: "host", RemoteCandidate: "host", RelayProtocol: "udp"},
		{Protocol: "udp", LocalCandidate: "bad", RemoteCandidate: "host", RelayProtocol: "udp"},
	} {
		fmt.Printf("voice_ice\t%s\t%s\t%s\t%s\t=>\t%t\n", t.Protocol, t.LocalCandidate, t.RemoteCandidate, t.RelayProtocol, t.Valid())
	}
	for _, v := range []netproto.VideoSenderDiagnostics{
		{SSRC: 1, RID: "f", Slot: "screen", Generation: 1, SampleMS: pF64(1000), RequestedFPS: pF64(60), CaptureWidth: pF64(1920), CaptureHeight: pF64(1080), BandwidthLimitedMS: pF64(400), CPULimitedMS: pF64(600), KeyFrames: pF64(2), FramesEncoded: pF64(60), Codec: "video/h264", EncoderVendor: "nvidia", CaptureBackend: "native", EncoderImplementation: "MediaFoundationVideoEncoder"},
		{SSRC: 0, Slot: "screen", Generation: 1},
		{SSRC: 1, Slot: "audio", Generation: 1},
		{SSRC: 1, Slot: "cam", Generation: 1, CaptureWidth: pF64(1920.5)},
		{SSRC: 1, Slot: "cam", Generation: 1, SampleMS: pF64(1000), BandwidthLimitedMS: pF64(600), CPULimitedMS: pF64(500)},
		{SSRC: 1, Slot: "cam", Generation: 1, KeyFrames: pF64(10), FramesEncoded: pF64(5)},
		{SSRC: 1, Slot: "cam", Generation: 1, Codec: "video/unknown"},
	} {
		fmt.Printf("video_sender_diag\t%d\t%s\t%s\t%d\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t=>\t%t\n",
			v.SSRC, v.RID, v.Slot, v.Generation,
			fmtOptF64(v.SampleMS), fmtOptF64(v.RequestedFPS), fmtOptF64(v.CaptureWidth), fmtOptF64(v.CaptureHeight),
			fmtOptF64(v.BandwidthLimitedMS), fmtOptF64(v.CPULimitedMS), fmtOptF64(v.KeyFrames), fmtOptF64(v.FramesEncoded),
			v.Codec, v.EncoderVendor, v.CaptureBackend, v.EncoderImplementation, v.Valid())
	}
	for _, vt := range []netproto.VoiceTelemetry{
		{SessionID: "abc-123", ChannelID: 1, ClientVersion: "0.7.1", ConnectionState: "connected", OutputState: "running", Volume: 100, RTTMS: pF64(25), Tracks: []netproto.VoiceReceiverDiagnostics{{SSRC: pU32(7), TrackID: "t1", PublisherID: "p1", Codec: "audio/opus", PacketsDiscarded: pF64(2), PacketsReceived: pF64(100), SilentConcealedSamples: pF64(10), ConcealedSamples: pF64(20)}}},
		{SessionID: "bad_id", ChannelID: 1, ConnectionState: "connected", OutputState: "running", Volume: 100},
		{SessionID: "ok", ChannelID: 0, ConnectionState: "connected", OutputState: "running", Volume: 100},
		{SessionID: "ok", ChannelID: 1, ConnectionState: "connected", OutputState: "running", Volume: 201},
		{SessionID: "ok", ChannelID: 1, ConnectionState: "connected", OutputState: "running", Volume: 100, Tracks: []netproto.VoiceReceiverDiagnostics{{SSRC: pU32(0), TrackID: "t1"}}},
		{SessionID: "ok", ChannelID: 1, ConnectionState: "connected", OutputState: "running", Volume: 100, Tracks: []netproto.VoiceReceiverDiagnostics{{TrackID: "t1", PacketsDiscarded: pF64(101), PacketsReceived: pF64(100)}}},
		{SessionID: "ok", ChannelID: 1, ConnectionState: "connected", OutputState: "running", Volume: 100, Tracks: []netproto.VoiceReceiverDiagnostics{{TrackID: "t1", SilentConcealedSamples: pF64(21), ConcealedSamples: pF64(20)}}},
	} {
		tid, ssrc := "", "none"
		var disc, recv, silent, conc *float64
		if len(vt.Tracks) > 0 {
			tr := vt.Tracks[0]
			tid = tr.TrackID
			if tr.SSRC != nil {
				ssrc = strconv.FormatUint(uint64(*tr.SSRC), 10)
			}
			disc, recv, silent, conc = tr.PacketsDiscarded, tr.PacketsReceived, tr.SilentConcealedSamples, tr.ConcealedSamples
		}
		fmt.Printf("voice_telemetry\t%s\t%d\t%s\t%s\t%s\t%d\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t=>\t%t\n",
			vt.SessionID, vt.ChannelID, hs(vt.ClientVersion), vt.ConnectionState, vt.OutputState, vt.Volume,
			fmtOptF64(vt.RTTMS), tid, ssrc, fmtOptF64(disc), fmtOptF64(recv), fmtOptF64(silent), fmtOptF64(conc), vt.Valid())
	}

	// 13. Wire JSON Encode/Decode parity across every message category.
	for _, tc := range wireCodecCases() {
		f, err := netproto.Encode(tc.mt, tc.msg)
		if err != nil {
			panic(fmt.Sprintf("encode %s: %v", tc.name, err))
		}
		fmt.Printf("wire_codec\t%s\t%d\t=>\t%s\n", tc.name, uint16(f.Type), hs(string(f.Payload)))
	}

	// 14. Wire JSON Decode edge cases (nil frame, empty payload, EqualFold, duplicate keys,
	// unknown fields, ,string tag enforcement, array-as-struct rejection, base64 variants, NaN).
	if err := netproto.Decode(nil, &netproto.Ping{}); err != nil {
		fmt.Printf("wire_decode_nil\t=>\terr\t%s\n", hs(err.Error()))
	}
	var emptyTarget netproto.Authenticate
	if err := netproto.Decode(&netproto.Frame{Type: uint16(netproto.MsgAuthenticate), Payload: nil}, &emptyTarget); err != nil {
		panic(err)
	}
	fmt.Printf("wire_decode_empty\t=>\tok\t%s\n", hs(emptyTarget.Username))

	for _, tc := range []struct {
		name string
		mt   netproto.MessageType
		raw  string
		run  func(*netproto.Frame) (string, error)
	}{
		{
			name: "equal_fold_and_dup_keys",
			mt:   netproto.MsgAuthenticate,
			raw:  `{"USERNAME":"alice","username":"bob","username":null,"unknown_extra":[1,2],"pow_nonce":"42","pow_prefix":"AQID"}`,
			run: func(f *netproto.Frame) (string, error) {
				var m netproto.Authenticate
				if err := netproto.Decode(f, &m); err != nil {
					return "", err
				}
				re, err := netproto.Encode(netproto.MsgAuthenticate, m)
				if err != nil {
					return "", err
				}
				return string(re.Payload), nil
			},
		},
		{
			name: "unicode_long_s_fold",
			mt:   netproto.MsgPoke,
			raw:  "{\"client_id\":\"c1\",\"me\u017f\u017fage\":\"hi <you> & me\"}",
			run: func(f *netproto.Frame) (string, error) {
				var m netproto.Poke
				if err := netproto.Decode(f, &m); err != nil {
					return "", err
				}
				re, err := netproto.Encode(netproto.MsgPoke, m)
				if err != nil {
					return "", err
				}
				return string(re.Payload), nil
			},
		},
		{
			name: "bytes_b64_crlf_trailing_and_array",
			mt:   netproto.MsgAuthSignature,
			raw:  `{"unique_id":"u1","signature":"+/\r\n9="}`,
			run: func(f *netproto.Frame) (string, error) {
				var m netproto.AuthSignature
				if err := netproto.Decode(f, &m); err != nil {
					return "", err
				}
				re, err := netproto.Encode(netproto.MsgAuthSignature, m)
				if err != nil {
					return "", err
				}
				return string(re.Payload), nil
			},
		},
		{
			name: "bytes_array_of_ints",
			mt:   netproto.MsgAuthChallenge,
			raw:  `{"challenge":[1,2,255],"scheme":"noxa-auth-challenge-v2"}`,
			run: func(f *netproto.Frame) (string, error) {
				var m netproto.AuthChallenge
				if err := netproto.Decode(f, &m); err != nil {
					return "", err
				}
				re, err := netproto.Encode(netproto.MsgAuthChallenge, m)
				if err != nil {
					return "", err
				}
				return string(re.Payload), nil
			},
		},
		{
			name: "string_u64_bare_number_rejected",
			mt:   netproto.MsgVideoQuality,
			raw:  `{"quality":"high","generation":42}`,
			run: func(f *netproto.Frame) (string, error) {
				var m netproto.VideoQuality
				if err := netproto.Decode(f, &m); err != nil {
					return "", err
				}
				return m.Quality, nil
			},
		},
		{
			name: "array_as_struct_rejected",
			mt:   netproto.MsgJoinChannel,
			raw:  `[]`,
			run: func(f *netproto.Frame) (string, error) {
				var m netproto.JoinChannel
				if err := netproto.Decode(f, &m); err != nil {
					return "", err
				}
				return "ok", nil
			},
		},
		{
			name: "null_document_is_zero",
			mt:   netproto.MsgJoinChannel,
			raw:  `null`,
			run: func(f *netproto.Frame) (string, error) {
				var m netproto.JoinChannel
				if err := netproto.Decode(f, &m); err != nil {
					return "", err
				}
				re, err := netproto.Encode(netproto.MsgJoinChannel, m)
				if err != nil {
					return "", err
				}
				return string(re.Payload), nil
			},
		},
		{
			name: "lone_surrogate_becomes_fffd",
			mt:   netproto.MsgDisplayNameSet,
			raw:  `{"nickname":"a\ud800b"}`,
			run: func(f *netproto.Frame) (string, error) {
				var m netproto.DisplayNameSet
				if err := netproto.Decode(f, &m); err != nil {
					return "", err
				}
				re, err := netproto.Encode(netproto.MsgDisplayNameSet, m)
				if err != nil {
					return "", err
				}
				return string(re.Payload), nil
			},
		},
		{
			name: "embedded_server_icon_data",
			mt:   netproto.MsgServerIconData,
			raw:  `{"data_base64":"AAAA","content_type":"image/png","offset":16384,"total":32768,"sha256":"deadbeef"}`,
			run: func(f *netproto.Frame) (string, error) {
				var m netproto.ServerIconData
				if err := netproto.Decode(f, &m); err != nil {
					return "", err
				}
				re, err := netproto.Encode(netproto.MsgServerIconData, m)
				if err != nil {
					return "", err
				}
				return string(re.Payload), nil
			},
		},
	} {
		out, err := tc.run(&netproto.Frame{Type: uint16(tc.mt), Payload: []byte(tc.raw)})
		if err != nil {
			fmt.Printf("wire_decode_edge\t%s\t%d\t%s\t=>\terr\n", tc.name, uint16(tc.mt), hs(tc.raw))
		} else {
			fmt.Printf("wire_decode_edge\t%s\t%d\t%s\t=>\tok\t%s\n", tc.name, uint16(tc.mt), hs(tc.raw), hs(out))
		}
	}

	if _, err := netproto.Encode(netproto.MsgPositionUpdate, netproto.PositionUpdate{ChannelID: 1, Context: "c", X: math.NaN()}); err != nil {
		fmt.Printf("wire_encode_nan\t=>\terr\n")
	}
}

type wireCodecCase struct {
	name string
	mt   netproto.MessageType
	msg  any
	newT func() any
}

func wireCodecCases() []wireCodecCase {
	ts := time.Date(2026, 12, 27, 6, 53, 42, 123450000, time.UTC)
	return []wireCodecCase{
		{
			name: "authenticate",
			mt:   netproto.MsgAuthenticate,
			msg: netproto.Authenticate{
				HideLobbyPresence:   true,
				ClientFeatures:      []string{netproto.ClientFeaturePow, netproto.ClientFeatureBoundLogin},
				PowPrefix:           []byte{1, 2, 3, 4},
				PowNonce:            9876543210,
				ClientVersion:       "0.7.1",
				AuthorizationModels: []string{netproto.AuthorizationModelRolesV1},
				Username:            "alice<tag>&\u2028",
				Nickname:            "Alice > Bob",
				PublicKeyProof:      []byte{0xde, 0xad, 0xbe, 0xef},
				Handover:            true,
			},
			newT: func() any { return new(netproto.Authenticate) },
		},
		{
			name: "auth_response",
			mt:   netproto.MsgAuthResponse,
			msg: netproto.AuthResponse{
				AuthorizationModel:  netproto.AuthorizationModelRolesV1,
				Capabilities:        []string{netproto.CapabilityMediaE2EE, netproto.CapabilityDevices},
				MediaLimits:         &netproto.MediaLimits{VideoMaxBitrate: 4_000_000, VideoMaxWidth: 1920, VideoMaxHeight: 1080},
				MediaLimitsRevision: 7,
				OK:                  true,
				ClientID:            "c-1",
				DeviceID:            "dev-1",
				UniqueID:            "u-1",
				Nickname:            "Alice",
				ICEServers:          []netproto.ICEServer{{URLs: []string{"stun:stun.example:3478"}, Username: "u", Credential: "c"}},
				MOTD:                "<b>Hi & welcome</b>",
				MOTDEnc:             true,
				MOTDKeyID:           3,
				ChatKeys:            []netproto.ChannelKey{{ChannelID: 0, KeyID: 3, SealedKey: "sealed"}},
				Resumed:             true,
			},
			newT: func() any { return new(netproto.AuthResponse) },
		},
		{
			name: "auth_challenge",
			mt:   netproto.MsgAuthChallenge,
			msg:  netproto.AuthChallenge{Challenge: []byte{10, 20, 30, 40}, Scheme: netproto.AuthChallengeSchemeV2},
			newT: func() any { return new(netproto.AuthChallenge) },
		},
		{
			name: "auth_signature",
			mt:   netproto.MsgAuthSignature,
			msg:  netproto.AuthSignature{UniqueID: "u1", PublicKey: "pem", Signature: []byte{5, 6, 7}, X25519PublicKey: "xpub"},
			newT: func() any { return new(netproto.AuthSignature) },
		},
		{
			name: "error",
			mt:   netproto.MsgError,
			msg:  netproto.Error{Code: 403, Message: "forbidden <x>", OriginType: uint16(netproto.MsgChatSend), RetryAfterMS: 2500, RecipientKeyStale: true},
			newT: func() any { return new(netproto.Error) },
		},
		{
			name: "ping",
			mt:   netproto.MsgPing,
			msg:  netproto.Ping{},
			newT: func() any { return new(netproto.Ping) },
		},
		{
			name: "pong",
			mt:   netproto.MsgPong,
			msg:  netproto.Pong{},
			newT: func() any { return new(netproto.Pong) },
		},
		{
			name: "join_and_channel_joined",
			mt:   netproto.MsgJoinChannel,
			msg:  netproto.JoinChannel{AckRequested: true, ChannelID: 42, Password: "pw&1"},
			newT: func() any { return new(netproto.JoinChannel) },
		},
		{
			name: "channel_joined",
			mt:   netproto.MsgChannelJoined,
			msg:  netproto.ChannelJoined{ClientID: "c1", ChannelID: 42},
			newT: func() any { return new(netproto.ChannelJoined) },
		},
		{
			name: "move_and_kick",
			mt:   netproto.MsgKickClient,
			msg:  netproto.KickClient{AckRequested: true, ExpectedChannelID: 5, ClientID: "c2", FromServer: true, Ban: true, Reason: "spam", DurationSeconds: 3600},
			newT: func() any { return new(netproto.KickClient) },
		},
		{
			name: "client_removed",
			mt:   netproto.MsgClientRemoved,
			msg:  netproto.ClientRemoved{ClientID: "c2", FromServer: true, Ban: true, Persistence: netproto.BanSaved, CleanupPending: true},
			newT: func() any { return new(netproto.ClientRemoved) },
		},
		{
			name: "webrtc_offer",
			mt:   netproto.MsgWebRTCOffer,
			msg: netproto.WebRTCOffer{
				SDP:       "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\n",
				Tracks:    []netproto.TrackSlot{{TrackID: "t1", Slot: "screen"}, {TrackID: "t2", Slot: "screenaudio"}},
				MediaE2EE: netproto.MediaE2EEVersion,
				Peer:      netproto.PeerNative,
			},
			newT: func() any { return new(netproto.WebRTCOffer) },
		},
		{
			name: "webrtc_answer",
			mt:   netproto.MsgWebRTCAnswer,
			msg:  netproto.WebRTCAnswer{SDP: "v=0\r\n", Peer: netproto.PeerNative},
			newT: func() any { return new(netproto.WebRTCAnswer) },
		},
		{
			name: "ice_candidate",
			mt:   netproto.MsgICECandidate,
			msg:  netproto.ICECandidate{Candidate: "candidate:1", SDPMid: "0", SDPMLineIndex: 1, Peer: netproto.PeerNative},
			newT: func() any { return new(netproto.ICECandidate) },
		},
		{
			name: "whisper_set",
			mt:   netproto.MsgWhisperSet,
			msg:  netproto.WhisperSet{AckRequested: true, UniqueIDs: []string{"u1", "u2"}, ChannelIDs: []int64{3, 4}, Active: true},
			newT: func() any { return new(netproto.WhisperSet) },
		},
		{
			name: "position_update",
			mt:   netproto.MsgPositionUpdate,
			msg:  netproto.PositionUpdate{ChannelID: 7, Context: "game", X: 1e-7, Y: 1e21, Z: -42.5},
			newT: func() any { return new(netproto.PositionUpdate) },
		},
		{
			name: "video_quality",
			mt:   netproto.MsgVideoQuality,
			msg:  netproto.VideoQuality{Quality: "high", AckRequested: true, PublisherID: "p1", Slot: "screen", Generation: 9007199254740993, Session: 12},
			newT: func() any { return new(netproto.VideoQuality) },
		},
		{
			name: "chat_send",
			mt:   netproto.MsgChatSend,
			msg: netproto.ChatSend{
				AckRequested: true, ToUniqueID: "bob", Text: "", Enc: true, KeyID: 2, ClientMsgID: "m1",
				Copies:   []netproto.DMCopy{{DeviceID: "d1", Text: "ct1"}},
				DMAction: netproto.DMActionEdit, RefClientMsgID: "m0",
			},
			newT: func() any { return new(netproto.ChatSend) },
		},
		{
			name: "chat_broadcast",
			mt:   netproto.MsgChatBroadcast,
			msg: netproto.ChatBroadcast{
				ChannelID: "7", FromClientID: "c1", FromUniqueID: "u1", From: "Alice", Text: "hello <all>",
				ID: 99, Version: 2, Mentions: []string{"u2"}, RoleMentions: []string{"admins"}, ClientMsgID: "cm1",
			},
			newT: func() any { return new(netproto.ChatBroadcast) },
		},
		{
			name: "chat_history_response",
			mt:   netproto.MsgChatHistoryResponse,
			msg: netproto.ChatHistoryResponse{
				ChannelID: 7,
				Messages: []netproto.ChatHistoryEntry{{
					ID: 10, FromUniqueID: "u1", FromNickname: "Alice", Version: 1, BodyEnc: "b64", KeyID: 3, SentAt: 1700000000,
					Reactions: map[string]int{"thumbsup": 2, "heart": 5},
				}},
				AroundID:  10,
				Keys:      []netproto.ChannelKey{{ChannelID: 7, KeyID: 3, SealedKey: "sk"}},
				Refused:   []uint32{1, 2},
				Truncated: true,
			},
			newT: func() any { return new(netproto.ChatHistoryResponse) },
		},
		{
			name: "chat_pins_response",
			mt:   netproto.MsgChatPinsResponse,
			msg: netproto.ChatPinsResponse{
				ChannelID: 7,
				Pins: []netproto.ChatPinEntry{{
					MessageID: 10, PinnedBy: "u1", PinnedAt: 1700000001,
					Message: &netproto.ChatHistoryEntry{ID: 10, FromUniqueID: "u1", FromNickname: "Alice", Version: 1, SentAt: 1700000000},
				}},
			},
			newT: func() any { return new(netproto.ChatPinsResponse) },
		},
		{
			name: "file_list_response",
			mt:   netproto.MsgFileListResponse,
			msg: netproto.FileListResponse{
				Entries: []netproto.FileEntry{
					{Name: "doc.pdf", Folder: "docs", Size: 1024, SHA256: "abc", Uploader: "u1", UploadedAt: ts, Encrypted: true},
					{Name: "zero.bin", Size: 0, SHA256: "000", UploadedAt: time.Time{}},
				},
				Folders:    []string{"docs"},
				UsedBytes:  1024,
				QuotaBytes: 1048576,
			},
			newT: func() any { return new(netproto.FileListResponse) },
		},
		{
			name: "file_transfer_and_link",
			mt:   netproto.MsgFileLinkResponse,
			msg:  netproto.FileLinkResponse{PublicOrigin: "https://noxa.example", SessionBound: true, Path: "/dl/1", Scheme: "https", HealthPort: 8443, ExpiresAt: 1800000000},
			newT: func() any { return new(netproto.FileLinkResponse) },
		},
		{
			name: "avatar_and_server_icon_embedded",
			mt:   netproto.MsgAvatarData,
			msg: netproto.AvatarData{
				UniqueID: "u1", DataBase64: "AAAA", ContentType: "image/png",
				AssetChunk: netproto.AssetChunk{Offset: 16384, Total: 32768, SHA256: "abcd"},
			},
			newT: func() any { return new(netproto.AvatarData) },
		},
		{
			name: "complaint_page_embedded",
			mt:   netproto.MsgComplaints,
			msg: netproto.ComplaintPage{
				Entries: []netproto.ComplaintPageEntry{{
					ID: 5,
					ComplaintEntry: netproto.ComplaintEntry{
						TargetUniqueID: "u2", TargetNickname: "Bob", FromUniqueID: "u1", Reason: "rude", CreatedAt: 1700000000,
					},
				}},
				NextAfterID: 5,
			},
			newT: func() any { return new(netproto.ComplaintPage) },
		},
		{
			name: "server_info_with_overview",
			mt:   netproto.MsgServerInfoResponse,
			msg: netproto.ServerInfoResponse{
				Overview: &netproto.ServerOverview{
					ObservedAt: 1700000000, Clients: 12, LatencyMS: pF64(14.5), LatencySamples: 10,
					LossPercent: pF64(0.25), LossSamples: 10, JitterMS: nil, JitterSamples: 0,
					Traffic: &traffic.Summary{
						SinceStart:        traffic.Counts{In: 100, Out: 200},
						Days7:             &traffic.Counts{In: 1000, Out: 2000},
						RecordingSince:    1699000000,
						PersistedAt:       1699999000,
						CheckpointSeconds: 300,
						BucketSeconds:     300,
						StorageOK:         true,
					},
				},
				EchoChannelID: 99, EchoPrivate: true, ChatMaxBytes: 4000,
				Name: "noXa <prod>", Version: "0.7.1", Platform: "linux/amd64",
				UptimeSeconds: 5000, ClientsOnline: 12, ChannelsOnline: 4, MaxClients: 100,
			},
			newT: func() any { return new(netproto.ServerInfoResponse) },
		},
		{
			name: "audit_log_response",
			mt:   netproto.MsgAuditLogResponse,
			msg: netproto.AuditLogResponse{
				Entries:      []netproto.AuditEntry{{ID: 1, Actor: "u1", Action: "ban", Target: "u2", Detail: "spam", CreatedAt: 1700000000, Structured: true}},
				Capabilities: []authorization.CapabilityInfo{authorization.Capabilities()[0]},
			},
			newT: func() any { return new(netproto.AuditLogResponse) },
		},
		{
			name: "role_state",
			mt:   netproto.MsgRoleState,
			msg: netproto.RoleState{
				ImpactChannelIDs:      []int64{1, 2},
				ParentAccessAvailable: true,
				EffectiveOverrides:    []authorization.RoleOverride{{RoleID: 1, Capability: authorization.Connect, Effect: authorization.Allow}},
				ActorID:               1,
				Policy: authorization.RolePolicy{
					Revision: 4, OwnerID: 1, EveryoneID: 1, DefaultMemberRoleID: 2,
					Roles:    []authorization.Role{{ID: 1, Name: "@everyone", Position: 0, Permissions: []authorization.Capability{authorization.ViewChannel}}},
					Members:  []authorization.RoleMember{{UserID: 1, RoleIDs: []int64{1, 2}}},
					Channels: []authorization.ChannelPolicy{{SystemKind: "home", ChannelID: 1, ParentID: 0, Synced: true}},
				},
				Capabilities:          []authorization.CapabilityInfo{authorization.Capabilities()[0]},
				ManageableRoleIDs:     []int64{2},
				GrantableCapabilities: []authorization.Capability{authorization.Speak},
			},
			newT: func() any { return new(netproto.RoleState) },
		},
		{
			name: "role_channel_change",
			mt:   netproto.MsgRoleChannelChange,
			msg: netproto.RoleChannelChange{
				Kind: authorization.ChannelMove, ExpectedRevision: 3, ChannelID: 10, ParentID: 2, SyncToParent: true,
				OrderIndex:  pInt32(0),
				Access:      &netproto.RoleChannelAccess{Synced: false, Overrides: []authorization.RoleOverride{{UserID: 7, Capability: authorization.Speak, Effect: authorization.Deny}}},
				Settings:    &netproto.RoleChannelSettings{Name: "Lobby", OpusBitrate: 64000, OpusFEC: true},
				ChannelType: 1, TextOnly: true,
			},
			newT: func() any { return new(netproto.RoleChannelChange) },
		},
		{
			name: "access_check_result",
			mt:   netproto.MsgAccessCheckResult,
			msg: netproto.AccessCheckResult{
				Decision: authorization.RoleDecision{
					Allowed: false, Reason: "requires", RoleIDs: []int64{2}, ChannelID: 5,
					Requirement: authorization.ViewChannel, Revision: 9,
				},
				CanManageMember: true,
			},
			newT: func() any { return new(netproto.AccessCheckResult) },
		},
		{
			name: "channel_access_preview",
			mt:   netproto.MsgChannelAccessPreview,
			msg: netproto.ChannelAccessPreview{
				ScopeChannelID: 5,
				Change: authorization.RoleChange{
					Kind: authorization.RoleCreate, ExpectedRevision: 2,
					Role: authorization.Role{ID: 10, Name: "Mod", Color: "#ff0000", Hoist: true},
				},
				Tree: &authorization.ChannelTreeChange{
					Kind: authorization.ChannelCreate, ExpectedRevision: 2, ChannelID: 20, ParentID: 5,
					Access: authorization.ChannelPolicy{ChannelID: 20, ParentID: 5, Synced: true},
				},
				UserIDs: []int64{0, 1, 2},
			},
			newT: func() any { return new(netproto.ChannelAccessPreview) },
		},
		{
			name: "device_result",
			mt:   netproto.MsgDeviceResult,
			msg: netproto.DeviceResult{
				DMCertificate: &netproto.PasskeyCertificate{
					Principal: "alice", Issuer: "d1", CredentialID: "c1", Algorithm: -7,
					PublicKey: []byte{1, 2, 3}, RPID: "noxa.example", Origin: "https://noxa.example", Signature: []byte{4, 5},
				},
				Action: netproto.DeviceActionList,
				Devices: []netproto.DeviceInfo{{
					PasskeyProof: json.RawMessage(`{"ok": true, "tag": "<x>"}`),
					DeviceID:     "d1", Kind: "desktop", Name: "Workstation", Fingerprint: "1111 2222 3333 4444",
					Confirmed: true, FirstDevice: true, Current: true, CreatedAt: 100, LastSeenAt: 200,
				}},
				Passkeys:    []netproto.PasskeyInfo{{PasskeyID: "pk1", Name: "YubiKey", DeviceID: "d1", CreatedAt: 100}},
				WebAuthn:    json.RawMessage(`{ "challenge" : "abc" }`),
				Preferences: &netproto.PushPreferences{Subscribed: true, Filters: &netproto.PushFilters{ChatLevel: "mentions", MutedChannels: []int64{4}}},
			},
			newT: func() any { return new(netproto.DeviceResult) },
		},
		{
			name: "conversation_request_skips_device_id",
			mt:   netproto.MsgConversationRequest,
			msg: netproto.ConversationRequest{
				Action: "send", ID: "g1", Revision: 2, ShareRead: true, DeviceID: "MUST_NOT_APPEAR",
				Message: &netproto.ConversationSend{
					Epoch: 2, Reference: "r1",
					Envelopes:       map[string]string{"bob": "envB", "alice": "envA"},
					DeviceEnvelopes: map[string]string{"bob/d2": "de2", "alice/d1": "de1"},
				},
			},
			newT: func() any { return new(netproto.ConversationRequest) },
		},
		{
			name: "call_and_discussion_and_poll",
			mt:   netproto.MsgPollState,
			msg:  netproto.PollState{Action: "vote", MessageID: 55, Counts: []int{3, 1}, Choices: []int{0}, TotalVoters: 4, ClosesAt: 1800000000, Version: 2},
			newT: func() any { return new(netproto.PollState) },
		},
		{
			name: "video_stream_result",
			mt:   netproto.MsgVideoStreamResult,
			msg: netproto.VideoStreamResult{
				Action: "watch", PublisherID: "p1", Slot: "screen", Generation: 9007199254740993, Revision: 2, Session: 3, Active: true,
				Streams: []netproto.VideoStream{{
					WatchRevision: 2, ViewerCount: pInt(1), Viewers: []string{"v1"}, PublisherID: "p1", Slot: "screen",
					Generation: 9007199254740993, PreviewAt: 1700000000, Codec: "video/h264", HEVCLevelID: 120, UploadActive: pBool(true),
				}},
				JPEG: []byte{0xff, 0xd8, 0xff},
				Diagnostics: &netproto.VideoStreamDiagnostics{
					PublisherID: "p1", Slot: "screen", Generation: 9007199254740993, Session: 3, SampledAt: 1700000000,
					Layers: []netproto.VideoStreamLayerDiagnostics{{
						RID: "f", SSRC: 1001, StartedAt: 1699999000,
						Ingress:     netproto.VideoStreamStageDiagnostics{Packets: 100, Bytes: 120000, Frames: 30, Markers: 30, SampleMS: 1000, FPS: pF64(30), BitrateBPS: pF64(960000)},
						H264Rejects: &netproto.VideoH264RejectDiagnostics{Malformed: 1, Discontinuity: 2, DiscontinuityMasks: pArr7([7]uint64{1, 0, 1, 0, 0, 0, 0})},
						KeyframeRequests: &netproto.VideoKeyframeRequestDiagnostics{
							WatchStart: netproto.VideoKeyframeRequestCounters{Requests: 2, WriteSucceeded: 2, Deferred: 1},
						},
					}},
				},
			},
			newT: func() any { return new(netproto.VideoStreamResult) },
		},
		{
			name: "video_operator_diagnostics",
			mt:   netproto.MsgVideoStreamResult,
			msg: netproto.VideoOperatorDiagnostics{
				SampledAt: 1700000000,
				Publications: []netproto.VideoOperatorPublication{{
					UpstreamFeedback: &netproto.VideoUpstreamFeedbackDiagnostics{
						StartedAt: 1699999000, SampleMS: 1000, Attempts: 5, CompletedWrites: 5,
						DurationHistogram: [8]uint64{1, 2, 1, 1, 0, 0, 0, 0},
						LastAttemptAgeUS:  pInt64(500),
						Dispatch:          &netproto.VideoUpstreamTWCCDispatchDiagnostics{Accepted: 5, Written: 5, OldestAgeMS: pInt64(10)},
					},
					UpstreamReadTiming: &netproto.VideoUpstreamReadTimingDiagnostics{
						StartedAt: 1699999000, SampleMS: 1000, SampleEvery: 64, ReadCalls: 640, SampledCalls: 10, CompletedSamples: 10,
						DurationHistogram: [8]uint64{8, 2, 0, 0, 0, 0, 0, 0},
					},
					PublisherID: "p1", PublisherNickname: "Alice", PublisherVersion: "0.7.1", Slot: "screen", Generation: 5, ChannelID: 2,
					Viewers: []netproto.VideoOperatorViewer{{
						ClientID: "v1", Nickname: "Bob", ClientVersion: "0.7.1", ConnectionState: "connected",
						Session: 1, WatchRevision: 2, WatchEpoch: 3, Watching: true, OutputExists: true, OutputActive: true, OutputSSRC: 99,
						Pacer: &netproto.VideoPacerDiagnostics{
							TargetBitrateBPS: 2_000_000, SentPackets: 50, FeedbackAgeMS: pInt64(40),
							TerminalDrops: &netproto.VideoTerminalDropDiagnostics{
								Primary: netproto.VideoTerminalDropReasons{ExpiredTicket: 1},
							},
						},
						RTXRepairs: &netproto.VideoRTXRepairDiagnostics{
							FirstRepairs: 3, RepeatRepairs: 1, RepeatGapHistogram: [7]uint64{0, 1, 0, 0, 0, 0, 0}, MaxRepeatGapUS: 12000,
						},
					}},
				}},
			},
			newT: func() any { return new(netproto.VideoOperatorDiagnostics) },
		},
		{
			name: "client_info_with_voice_diagnostics",
			mt:   netproto.MsgClientInfoResponse,
			msg: netproto.ClientInfoResponse{
				ClientVersion: "0.7.1", ClientID: "c1", UniqueID: "u1", Nickname: "Alice", ChannelID: 2,
				ConnectedAt: 1700000000, IdleSeconds: 5, PingMs: 12, Transport: "quic", BytesIn: 1000, BytesOut: 2000,
				VoiceDiagnostics: &netproto.VoiceDiagnostics{
					ClientVersion: "0.7.1", ServerVersion: "0.7.1", ObservedAt: 1700000005, ClientID: "c1", Nickname: "Alice", ChannelID: 2, PingMS: 12,
					History: []netproto.VoiceHistoryPoint{{ObservedAt: 1700000000, TrackCount: 1, LossPercent: pF64(0.5), OutputState: "running"}},
					Paths: []netproto.VoiceCorrelatedPath{{
						PublisherID: "p1", Slot: "mic", OutputSSRC: 42, SenderAgeMS: pInt64(100),
						Ingress:  &netproto.VoiceIngressDiagnostics{Publication: "pub1", SSRC: 41, SampleMS: 1000, PacketsPerSecond: pF64(50), JitterMS: 1.5},
						Feedback: &netproto.VoiceServerTrack{SSRC: 42, PublisherID: "p1", Slot: "mic", FractionLost: 0.01, JitterMS: 2.25},
					}},
				},
			},
			newT: func() any { return new(netproto.ClientInfoResponse) },
		},
		{
			name: "olm_admission_request_and_result",
			mt:   netproto.MsgOlmAdmissionRequest,
			msg: netproto.OlmAdmissionRequest{
				RequestID: "req-1", Action: "begin", AccountEpoch: 1, AttemptID: "42",
				Manifest: &admission.Manifest{
					Version: admission.Version, Server: "tls-sha256:" + strings.Repeat("ab", 32),
					Sender: "alice", Device: "d1", AccountEpoch: 1, AttemptID: "42", LogicalID: "l1",
					Purpose: "chat", Scope: "direct", Peer: "bob", Deadline: 1800000000,
					Rosters: []admission.Roster{{Principal: "bob", Version: 1}},
					Targets: []admission.Target{{Principal: "bob", Device: "d2", AccountEpoch: 1, Identity: "id", Local: true}},
					Parts:   []admission.Part{{Digest: strings.Repeat("cd", 32), Length: 100}},
				},
				Data: []byte{1, 2, 3},
				Keys: []string{"k1"},
			},
			newT: func() any { return new(netproto.OlmAdmissionRequest) },
		},
		{
			name: "olm_admission_result",
			mt:   netproto.MsgOlmAdmissionResult,
			msg:  netproto.OlmAdmissionResult{RequestID: "req-1", Action: "begin", Data: json.RawMessage(`{"accepted": true, "msg": "<ok>"}`)},
			newT: func() any { return new(netproto.OlmAdmissionResult) },
		},
		{
			name: "olm_directory_result",
			mt:   netproto.MsgOlmDirectoryResult,
			msg: netproto.OlmDirectoryResult{
				RequestID: "d1", ClaimUntil: 1800000000, Action: "claim", KeyID: "k1",
				Bundle: &olmdir.Bundle{
					Version: olmdir.Version, Protocol: olmdir.Protocol, AccountEpoch: 1, Generation: 1,
					OneTimeKeys: []olmdir.Key{{ID: "k1", Key: "pub1"}}, Signature: []byte{9, 8, 7},
				},
			},
			newT: func() any { return new(netproto.OlmDirectoryResult) },
		},
		{
			name: "webhook_and_relay_and_pow_and_spoken",
			mt:   netproto.MsgRelayResponse,
			msg: netproto.RelayResponse{
				Action: "refresh", SessionID: "s1", Generation: 3, ServerTime: 1700000000, IssuedAt: 1700000000, RefreshAt: 1700000600, ExpiresAt: 1700003600,
				ICEServers: []netproto.ICEServer{{URLs: []string{"turn:turn.example:3478?transport=udp"}, Username: "u", Credential: "c"}},
			},
			newT: func() any { return new(netproto.RelayResponse) },
		},
		{
			name: "spoken_name_and_pow",
			mt:   netproto.MsgSpokenNameData,
			msg:  netproto.SpokenNameData{ClientID: "c1", Language: "en", Nickname: "Alice", Key: "en:alice", DataBase64: "UklGRg==", Pending: false},
			newT: func() any { return new(netproto.SpokenNameData) },
		},
		{
			name: "pow_challenge",
			mt:   netproto.MsgPowChallenge,
			msg:  netproto.PowChallenge{Algorithm: netproto.PowAlgorithm, Prefix: []byte("0123456789abcdef"), Difficulty: 12, ExpiresIn: 60},
			newT: func() any { return new(netproto.PowChallenge) },
		},
		{
			name: "webhook_result",
			mt:   netproto.MsgWebhookResult,
			msg: netproto.WebhookResult{
				Action: "list", ChannelID: 3, HealthPort: 8443,
				Hooks: []netproto.WebhookEntry{{ID: 1, ChannelID: 3, Name: "CI", CreatedAt: 1700000000}},
			},
			newT: func() any { return new(netproto.WebhookResult) },
		},
		{
			name: "discussion_result",
			mt:   netproto.MsgDiscussionResult,
			msg: netproto.DiscussionResult{
				Action: "list", ChannelID: 3, Forum: true, AutoArchiveHours: 72, Tags: []string{"help"},
				Threads: []netproto.DiscussionThread{{ID: 1, ChannelID: 3, Title: "Help <me>", Tags: []string{"help"}, Author: "u1", MessageCount: 2, UpdatedAt: 1700000000}},
				HasMore: true, CanManage: true,
			},
			newT: func() any { return new(netproto.DiscussionResult) },
		},
	}
}

func verifyDir(dir string) error {
	path := filepath.Join(dir, "netproto_rust_frames.tsv")
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()

	byName := make(map[string]wireCodecCase)
	for _, tc := range wireCodecCases() {
		if _, dup := byName[tc.name]; dup {
			return fmt.Errorf("duplicate wireCodecCase %q", tc.name)
		}
		byName[tc.name] = tc
	}

	scanner := bufio.NewScanner(f)
	scanner.Buffer(make([]byte, 0, 64*1024), 4*1024*1024)
	seen := make(map[string]bool, len(byName))
	for scanner.Scan() {
		line := scanner.Text()
		if line == "" {
			continue
		}
		parts := strings.Split(line, "\t")
		if len(parts) != 3 {
			return fmt.Errorf("bad verify line: %q", line)
		}
		name := parts[0]
		mtNum, err := strconv.ParseUint(parts[1], 10, 16)
		if err != nil {
			return fmt.Errorf("%s: bad msg type: %w", name, err)
		}
		raw, err := hex.DecodeString(parts[2])
		if err != nil {
			return fmt.Errorf("%s: bad hex: %w", name, err)
		}
		tc, ok := byName[name]
		if !ok {
			return fmt.Errorf("unknown verify case %q", name)
		}
		if seen[name] {
			return fmt.Errorf("duplicate verify case %q", name)
		}
		if uint16(tc.mt) != uint16(mtNum) {
			return fmt.Errorf("%s: msg type mismatch: got %d want %d", name, mtNum, tc.mt)
		}
		dst := tc.newT()
		if err := netproto.Decode(&netproto.Frame{Type: uint16(mtNum), Payload: raw}, dst); err != nil {
			return fmt.Errorf("%s: Go Decode rejected Rust payload: %w\npayload=%s", name, err, string(raw))
		}
		re, err := netproto.Encode(tc.mt, dst)
		if err != nil {
			return fmt.Errorf("%s: Go re-Encode failed: %w", name, err)
		}
		if !bytes.Equal(re.Payload, raw) {
			return fmt.Errorf("%s: Go re-Encode differed from Rust:\n  rust: %s\n  go:   %s", name, string(raw), string(re.Payload))
		}
		seen[name] = true
	}
	if err := scanner.Err(); err != nil {
		return err
	}
	if len(seen) != len(byName) {
		var missing []string
		for name := range byName {
			if !seen[name] {
				missing = append(missing, name)
			}
		}
		sort.Strings(missing)
		return fmt.Errorf("verified %d distinct cases, expected %d (missing: %s)", len(seen), len(byName), strings.Join(missing, ", "))
	}
	return nil
}
