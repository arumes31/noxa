//go:build ignore

// Drives internal/nativesender/sendertest (Decrypt, DecryptOpus) and
// pion/rtp/codecs.H264Packet, printing deterministic vectors with tabs between
// fields. With -verify <dir>, reads Rust-sealed frames and decrypts them with
// Go's sendertest.Decrypt / DecryptOpus.
//
// Run from the repository root: go run rust/golden/nativesender-sendertest/gen.go
package main

import (
	"bytes"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/pion/rtp/codecs"

	"noxa/internal/framecrypt"
	"noxa/internal/nativesender/sendertest"
)

type fixedReader struct {
	data []byte
	pos  int
}

func (r *fixedReader) Read(p []byte) (int, error) {
	for i := range p {
		if r.pos < len(r.data) {
			p[i] = r.data[r.pos]
			r.pos++
		} else {
			p[i] = 0
		}
	}
	return len(p), nil
}

type verifyCase struct {
	Kind        string `json:"kind"`
	MaterialHex string `json:"material_hex"`
	SealedHex   string `json:"sealed_hex"`
	WantHex     string `json:"want_hex"`
}

func verifyDir(dir string) {
	raw, err := os.ReadFile(filepath.Join(dir, "sealed.json"))
	if err != nil {
		fmt.Fprintf(os.Stderr, "read sealed.json: %v\n", err)
		os.Exit(1)
	}
	var cases []verifyCase
	if err := json.Unmarshal(raw, &cases); err != nil {
		fmt.Fprintf(os.Stderr, "unmarshal sealed.json: %v\n", err)
		os.Exit(1)
	}
	if len(cases) == 0 {
		fmt.Fprintln(os.Stderr, "no verify cases written by Rust")
		os.Exit(1)
	}
	for idx, c := range cases {
		material, err := hex.DecodeString(c.MaterialHex)
		if err != nil {
			fmt.Fprintf(os.Stderr, "case %d material hex: %v\n", idx, err)
			os.Exit(1)
		}
		sealed, err := hex.DecodeString(c.SealedHex)
		if err != nil {
			fmt.Fprintf(os.Stderr, "case %d sealed hex: %v\n", idx, err)
			os.Exit(1)
		}
		want, err := hex.DecodeString(c.WantHex)
		if err != nil {
			fmt.Fprintf(os.Stderr, "case %d want hex: %v\n", idx, err)
			os.Exit(1)
		}
		t := &testing.T{}
		var got []byte
		done := make(chan struct{})
		switch c.Kind {
		case "h264":
			go func() {
				defer close(done)
				got = sendertest.Decrypt(t, material, sealed)
			}()
		case "opus":
			go func() {
				defer close(done)
				got = sendertest.DecryptOpus(t, material, sealed)
			}()
		default:
			fmt.Fprintf(os.Stderr, "case %d unknown kind %q\n", idx, c.Kind)
			os.Exit(1)
		}
		<-done
		if t.Failed() || !bytes.Equal(got, want) {
			fmt.Fprintf(os.Stderr, "case %d (%s) mismatch\n", idx, c.Kind)
			os.Exit(1)
		}
	}
}

func main() {
	verify := flag.String("verify", "", "directory with Rust-sealed frames to verify")
	flag.Parse()
	if *verify != "" {
		verifyDir(*verify)
		return
	}

	// Deterministic crypto/rand.Reader for repeatable send-count seeds.
	oldRand := rand.Reader
	rand.Reader = &fixedReader{data: []byte{0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc}}
	defer func() { rand.Reader = oldRand }()

	t := &testing.T{}
	material := bytes.Repeat([]byte{0x42}, 32)
	enc := framecrypt.NewEncryptor()
	if err := enc.SetKey(1, 3, material); err != nil {
		panic(err)
	}
	if err := enc.Activate(1); err != nil {
		panic(err)
	}

	// 1. H.264 Decrypt vectors (IDR with SPS+PPS, P-frame, large frame).
	sps := []byte{0x67, 0x42, 0xc0, 0x1f, 0x0f, 0xd9}
	pps := []byte{0x68, 0x87, 0xcb, 0x83}
	var big []byte
	for i := range 600 {
		big = append(big, byte((i%251)+1))
	}
	h264Cases := []struct {
		name string
		au   []byte
		ssrc uint32
		ts   uint32
	}{
		{"idr", bytes.Join([][]byte{
			append([]byte{0, 0, 0, 1}, sps...),
			append([]byte{0, 0, 0, 1}, pps...),
			{0, 0, 0, 1, 0x65, 0x88, 1, 2, 3, 4, 5},
		}, nil), 0x11223344, 90000},
		{"delta", []byte{0, 0, 0, 1, 0x41, 0x9a, 9, 8, 7, 6, 5, 4}, 0x11223344, 93000},
		{"large_delta", append([]byte{0, 0, 0, 1, 0x41, 0x9a}, big...), 0x11223344, 96000},
	}
	for _, tc := range h264Cases {
		sealed, err := enc.EncryptH264(tc.au, tc.ssrc, tc.ts)
		if err != nil {
			panic(err)
		}
		plain := sendertest.Decrypt(t, material, sealed)
		if !bytes.Equal(plain, tc.au) {
			panic("go roundtrip mismatch")
		}
		fmt.Printf("decrypt_h264\t%s\t%s\t%s\t%s\n",
			tc.name, hex.EncodeToString(material), hex.EncodeToString(sealed), hex.EncodeToString(plain))
	}

	// 2. Opus DecryptOpus vectors.
	opusCases := []struct {
		name string
		pkt  []byte
		ssrc uint32
		ts   uint32
	}{
		{"toc_only", []byte{0xfc}, 0x55667788, 48000},
		{"short", []byte{0xf8, 1, 2, 3, 4, 5}, 0x55667788, 48960},
		{"frame_100b", append([]byte{0xfc, 0xaa}, bytes.Repeat([]byte{0x55}, 100)...), 0x55667788, 49920},
	}
	for _, tc := range opusCases {
		sealed, err := enc.EncryptOpus(tc.pkt, tc.ssrc, tc.ts)
		if err != nil {
			panic(err)
		}
		plain := sendertest.DecryptOpus(t, material, sealed)
		if !bytes.Equal(plain, tc.pkt) {
			panic("go opus roundtrip mismatch")
		}
		fmt.Printf("decrypt_opus\t%s\t%s\t%s\t%s\n",
			tc.name, hex.EncodeToString(material), hex.EncodeToString(sealed), hex.EncodeToString(plain))
	}

	// 3. H264Packet depacketizer vectors (Single NAL, STAP-A, FU-A, errors).
	var pay codecs.H264Payloader
	au := bytes.Join([][]byte{
		append([]byte{0, 0, 0, 1}, sps...),
		append([]byte{0, 0, 0, 1}, pps...),
		append([]byte{0, 0, 0, 1, 0x65, 0x88}, big...),
	}, nil)
	rtpPayloads := pay.Payload(200, au)
	var depkt codecs.H264Packet
	var inHex, outHex []string
	for _, p := range rtpPayloads {
		inHex = append(inHex, hex.EncodeToString(p))
		out, err := depkt.Unmarshal(p)
		if err != nil {
			panic(err)
		}
		outHex = append(outHex, hex.EncodeToString(out))
	}
	fmt.Printf("depacketize\tannexb\t%s\t%s\n", strings.Join(inHex, ","), strings.Join(outHex, ","))

	for _, bad := range []struct {
		name string
		pkt  []byte
	}{
		{"empty", nil},
		{"short_stapa", []byte{24, 0, 10, 1, 2}},
		{"short_fua", []byte{28}},
		{"unhandled_type", []byte{29, 1, 2}},
	} {
		var d codecs.H264Packet
		_, err := d.Unmarshal(bad.pkt)
		fmt.Printf("depacketize_err\t%s\t%s\t%t\n", bad.name, hex.EncodeToString(bad.pkt), err != nil)
	}
}
