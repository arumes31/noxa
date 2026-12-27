//go:build ignore

// Drives cmd/loadtest CLI, role-protocol wire frames, TLS pin/loopback parsing,
// RTP identifier parsing, result aggregation, and report formatting, printing
// deterministic golden vectors (one per line, tab-separated).
//
// rust/tools/golden.sh compares stdout against rust/golden/cmd-loadtest/golden.txt,
// runs `cargo test --locked -p noxa-cmd-loadtest --test golden`, and invokes
// `-verify` so Go opens Rust-sealed NaCl anonymous boxes and secretbox chat
// ciphertexts produced by noxa-cmd-loadtest.
//
// Run from the repository root:
//
//	go run rust/golden/cmd-loadtest/gen.go
//	go run rust/golden/cmd-loadtest/gen.go -verify <folder>
package main

import (
	"bytes"
	crypto_rand "crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"flag"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"time"

	"golang.org/x/crypto/nacl/box"
	"golang.org/x/crypto/nacl/secretbox"

	"noxa/internal/netproto"
)

var verify = flag.String("verify", "", "verify Rust-generated NaCl ciphertexts in this directory")

func hs(s string) string { return hex.EncodeToString([]byte(s)) }

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func runVerify(dir string) {
	raw, err := os.ReadFile(filepath.Join(dir, "loadtest_nacl.txt"))
	must(err)
	lines := strings.Split(strings.TrimSpace(string(raw)), "\n")
	if len(lines) != 3 {
		panic(fmt.Sprintf("expected 3 lines in loadtest_nacl.txt, got %d", len(lines)))
	}

	// Line 0: pub_hex \t priv_hex \t sealed_anon_hex \t want_plain_hex
	p0 := strings.Split(lines[0], "\t")
	if len(p0) != 4 {
		panic("malformed anonymous box vector")
	}
	pubSlice, err := hex.DecodeString(p0[0])
	must(err)
	privSlice, err := hex.DecodeString(p0[1])
	must(err)
	sealedAnon, err := hex.DecodeString(p0[2])
	must(err)
	wantKey, err := hex.DecodeString(p0[3])
	must(err)
	if len(pubSlice) != 32 || len(privSlice) != 32 {
		panic("malformed anonymous box key length")
	}
	var pub, priv [32]byte
	copy(pub[:], pubSlice)
	copy(priv[:], privSlice)
	openedKey, ok := box.OpenAnonymous(nil, sealedAnon, &pub, &priv)
	if !ok || hex.EncodeToString(openedKey) != hex.EncodeToString(wantKey) {
		panic("Go box.OpenAnonymous failed on Rust sealed key")
	}

	// Line 1: scope_key_hex \t blob_b64 \t want_plain_hex
	p1 := strings.Split(lines[1], "\t")
	if len(p1) != 3 {
		panic("malformed secretbox vector")
	}
	keySlice, err := hex.DecodeString(p1[0])
	must(err)
	if len(keySlice) != 32 {
		panic("malformed secretbox key length")
	}
	blob, err := base64.StdEncoding.DecodeString(p1[1])
	must(err)
	wantMsg, err := hex.DecodeString(p1[2])
	must(err)
	if len(blob) < 24+secretbox.Overhead {
		panic("secretbox blob too short")
	}
	var sk [32]byte
	var nonce [24]byte
	copy(sk[:], keySlice)
	copy(nonce[:], blob[:24])
	plain, ok := secretbox.Open(nil, blob[24:], &nonce, &sk)
	if !ok || string(plain) != string(wantMsg) {
		panic("Go secretbox.Open failed on Rust loadtest chat ciphertext")
	}

	// Line 2: Go-encoded frame sanity check (msg_type_dec \t frame_payload_hex)
	p2 := strings.Split(lines[2], "\t")
	if len(p2) != 2 {
		panic("malformed chat frame vector")
	}
	if p2[0] != strconv.Itoa(int(netproto.MsgChatSend)) {
		panic(fmt.Sprintf("unexpected chat frame type: got %q want %d", p2[0], netproto.MsgChatSend))
	}
	payload, err := hex.DecodeString(p2[1])
	must(err)
	var chatSend netproto.ChatSend
	must(netproto.Decode(&netproto.Frame{Type: uint16(netproto.MsgChatSend), Payload: payload}, &chatSend))
	if !chatSend.Enc || chatSend.KeyID != 7 || !strings.HasPrefix(chatSend.ClientMsgID, "loadtest-") {
		panic(fmt.Sprintf("unexpected decoded ChatSend from Rust: %+v", chatSend))
	}
	chatBlob, err := base64.StdEncoding.DecodeString(chatSend.Text)
	must(err)
	if len(chatBlob) < 24+secretbox.Overhead {
		panic("ChatSend ciphertext too short")
	}
	var chatNonce [24]byte
	copy(chatNonce[:], chatBlob[:24])
	chatPlain, ok := secretbox.Open(nil, chatBlob[24:], &chatNonce, &sk)
	wantChatPlain := "loadtest ping " + chatSend.ClientMsgID
	if !ok || string(chatPlain) != wantChatPlain {
		panic(fmt.Sprintf("Go secretbox.Open failed on Rust ChatSend.Text: ok=%v got=%q want=%q", ok, string(chatPlain), wantChatPlain))
	}
}

func writeGoNaclVectors(inDir string) {
	pub, priv, err := box.GenerateKey(crypto_rand.Reader)
	must(err)
	var scopeKey [32]byte
	_, err = crypto_rand.Read(scopeKey[:])
	must(err)
	sealedAnon, err := box.SealAnonymous(nil, scopeKey[:], pub, crypto_rand.Reader)
	must(err)

	var nonce [24]byte
	_, err = crypto_rand.Read(nonce[:])
	must(err)
	plain := []byte("go-to-rust loadtest secretbox interop")
	sealedSB := secretbox.Seal(nonce[:], plain, &nonce, &scopeKey)

	content := fmt.Sprintf("%s\t%s\t%s\t%s\n%s\t%s\t%s\n",
		hex.EncodeToString(pub[:]),
		hex.EncodeToString(priv[:]),
		hex.EncodeToString(sealedAnon),
		hex.EncodeToString(scopeKey[:]),
		hex.EncodeToString(scopeKey[:]),
		base64.StdEncoding.EncodeToString(sealedSB),
		hex.EncodeToString(plain),
	)
	must(os.WriteFile(filepath.Join(inDir, "go_nacl.txt"), []byte(content), 0o600))
}

func isLoopback(addr string) bool {
	host, _, err := net.SplitHostPort(addr)
	if err != nil {
		return false
	}
	if strings.EqualFold(host, "localhost") {
		return true
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}

func parseFP(value string) (string, string) {
	compact := strings.ReplaceAll(strings.TrimSpace(value), ":", "")
	if len(compact) != hex.EncodedLen(sha256.Size) {
		return "", fmt.Sprintf("TLS fingerprint must contain %d SHA-256 bytes", sha256.Size)
	}
	raw, err := hex.DecodeString(compact)
	if err != nil {
		return "", fmt.Sprintf("decoding TLS fingerprint: %v", err)
	}
	return hex.EncodeToString(raw), ""
}

func main() {
	flag.Parse()
	if *verify != "" {
		runVerify(*verify)
		return
	}
	if inDir := os.Getenv("NOXA_GOLDEN_IN"); inDir != "" {
		writeGoNaclVectors(inDir)
	}

	tmp, err := os.MkdirTemp("", "golden-cmd-loadtest-*")
	must(err)
	defer func() { _ = os.RemoveAll(tmp) }()

	bin := filepath.Join(tmp, "noxa-loadtest")
	if runtime.GOOS == "windows" {
		bin += ".exe"
	}
	if out, err := exec.Command("go", "build", "-buildvcs=false", "-o", bin, "./cmd/loadtest").CombinedOutput(); err != nil {
		panic(string(out))
	}

	type cliCase struct {
		name string
		args []string
	}
	cliCases := []cliCase{
		{"help_short", []string{"-h"}},
		{"help_long", []string{"-help"}},
		{"unknown_flag", []string{"-unknown"}},
		{"bad_flag_syntax", []string{"---clients", "5"}},
		{"missing_arg", []string{"-addr"}},
		{"invalid_clients_val", []string{"-clients", "abc"}},
		{"invalid_duration_val", []string{"-duration", "bogus"}},
		{"missing_credentials", nil},
		{"missing_password", []string{"-unique-id", "uid1"}},
		{"clients_zero", []string{"-anonymous", "-clients", "0"}},
		{"clients_negative", []string{"-anonymous", "-clients", "-3"}},
		{"multiple_tls_modes", []string{"-anonymous", "-tls", "-tls-insecure"}},
		{"tls_insecure_remote", []string{"-anonymous", "-addr", "192.0.2.1:12333", "-tls-insecure"}},
		{"tls_bad_fp_len", []string{"-anonymous", "-tls-fingerprint", "abcd"}},
		{"tls_verify_missing_host", []string{"-anonymous", "-addr", ":12333", "-tls"}},
		{"invalid_auth_model", []string{"-anonymous", "-authorization-model", "legacy", "-clients", "1", "-duration", "10ms", "-ramp", "0s"}},
		{"invalid_auth_model_webrtc", []string{"-anonymous", "-authorization-model", "legacy", "-clients", "2", "-webrtc", "-duration", "10ms", "-ramp", "0s"}},
	}

	for _, tc := range cliCases {
		var stdout, stderr bytes.Buffer
		cmd := exec.Command(bin, tc.args...)
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		err := cmd.Run()
		code := 0
		if err != nil {
			var exitErr *exec.ExitError
			if errors.As(err, &exitErr) {
				code = exitErr.ExitCode()
			} else {
				panic(err)
			}
		}
		normOut := strings.ReplaceAll(stdout.String(), bin, "<bin>")
		normErr := strings.ReplaceAll(stderr.String(), bin, "<bin>")
		fmt.Printf("cli\t%s\t%s\t%s\t%s\t%s\n",
			tc.name,
			hs(strings.Join(tc.args, "\x00")),
			strconv.Itoa(code),
			hs(normOut),
			hs(normErr),
		)
	}

	// Deterministic role-protocol frame encodings.
	frames := []struct {
		name string
		mt   netproto.MessageType
		msg  any
	}{
		{"auth_anon", netproto.MsgAuthenticate, netproto.Authenticate{
			Anonymous:           true,
			Nickname:            "loadtest-0",
			AuthorizationModels: []string{netproto.AuthorizationModelRolesV1},
			X25519PublicKey:     "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
		}},
		{"join_role", netproto.MsgJoinChannel, netproto.JoinChannel{ChannelID: 1, AckRequested: true}},
		{"webrtc_offer", netproto.MsgWebRTCOffer, netproto.WebRTCOffer{
			SDP:    "v=0\r\n",
			Tracks: []netproto.TrackSlot{{TrackID: "load-opus", Slot: "mic"}},
		}},
		{"webrtc_answer", netproto.MsgWebRTCAnswer, netproto.WebRTCAnswer{SDP: "v=0\r\n"}},
		{"chat_send", netproto.MsgChatSend, netproto.ChatSend{
			Text:        "Y2lwaGVydGV4dA==",
			Enc:         true,
			KeyID:       7,
			ClientMsgID: "loadtest-abc-1",
		}},
	}
	for _, fr := range frames {
		encoded, err := netproto.Encode(fr.mt, fr.msg)
		must(err)
		fmt.Printf("frame\t%s\t%d\t%s\n", fr.name, encoded.Type, hs(string(encoded.Payload)))
	}

	// RTP identifier parsing.
	for _, seedHex := range []string{
		"0102030405060708090a",
		"ffffdeadbeefcafebabe",
		"00000000000000000000",
	} {
		seed, err := hex.DecodeString(seedHex)
		must(err)
		seq := binary.BigEndian.Uint16(seed[0:2])
		ts := binary.BigEndian.Uint32(seed[2:6])
		ssrc := binary.BigEndian.Uint32(seed[6:10])
		fmt.Printf("rtp_id\t%s\t%d\t%d\t%d\n", seedHex, seq, ts, ssrc)
	}

	// Loopback endpoint classification.
	for _, addr := range []string{
		"127.0.0.1:12333",
		"127.0.0.2:12333",
		"localhost:12333",
		"LOCALHOST:12333",
		"[::1]:12333",
		"192.0.2.1:12333",
		"example.com:12333",
		"not-an-addr",
	} {
		fmt.Printf("loopback\t%s\t%t\n", addr, isLoopback(addr))
	}

	// Fingerprint parsing.
	for _, fp := range []string{
		strings.Repeat("ab", 32),
		strings.Repeat("01:", 31) + "ff",
		"short",
		strings.Repeat("zz", 32),
	} {
		okHex, errMsg := parseFP(fp)
		fmt.Printf("tls_fp\t%s\t%s\t%t\n", hs(fp), okHex, errMsg != "")
	}

	// Latency bucket boundaries.
	for _, d := range []time.Duration{
		0,
		9 * time.Millisecond,
		10 * time.Millisecond,
		49 * time.Millisecond,
		50 * time.Millisecond,
		99 * time.Millisecond,
		100 * time.Millisecond,
		499 * time.Millisecond,
		500 * time.Millisecond,
		999 * time.Millisecond,
		time.Second,
		5 * time.Second,
	} {
		var b int
		switch {
		case d < 10*time.Millisecond:
			b = 0
		case d < 50*time.Millisecond:
			b = 1
		case d < 100*time.Millisecond:
			b = 2
		case d < 500*time.Millisecond:
			b = 3
		case d < time.Second:
			b = 4
		default:
			b = 5
		}
		fmt.Printf("latency_bucket\t%d\t%d\n", d.Milliseconds(), b)
	}
}
