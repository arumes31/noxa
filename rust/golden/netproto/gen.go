//go:build ignore

// Drives the ported pure/validation/framing/codec parts of internal/netproto
// and prints what Go answers, one call per line with tabs between fields.
// rust/tools/golden.sh compares the output with golden.txt next to this file,
// and rust/crates/noxa-netproto/tests/golden.rs repeats every line.
//
// Run from the repository root: go run rust/golden/netproto/gen.go
package main

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"math"
	"net"
	"os"
	"strconv"
	"strings"
	"time"

	"noxa/internal/e2ee/olmdir"
	"noxa/internal/netproto"
)

func hx(b []byte) string      { return hex.EncodeToString(b) }
func hs(s string) string      { return hex.EncodeToString([]byte(s)) }
func pInt(v int) *int         { return &v }
func pStr(v string) *string   { return &v }
func pF64(v float64) *float64 { return &v }
func pU32(v uint32) *uint32   { return &v }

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
}
