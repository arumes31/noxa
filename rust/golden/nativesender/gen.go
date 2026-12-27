//go:build ignore

// Drives internal/nativesender and pion/rtp's H264Payloader and prints their
// answers, one call per line with tabs between fields. With -verify <dir>,
// reads Rust-produced encrypted H.264 RTP packets and Opus frames and verifies
// Go depacketizes and decrypts them back to exact plaintext.
//
// Run from the repository root: go run rust/golden/nativesender/gen.go
package main

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/pion/rtp/codecs"

	"noxa/internal/nativesender"
	"noxa/internal/nativesender/sendertest"
)

type verifyPayload struct {
	MaterialHex   string   `json:"material_hex"`
	VideoPackets  []string `json:"video_packets_hex"`
	VideoWantHex  string   `json:"video_want_hex"`
	OpusSealedHex string   `json:"opus_sealed_hex"`
	OpusWantHex   string   `json:"opus_want_hex"`
}

func verifyDir(dir string) {
	raw, err := os.ReadFile(filepath.Join(dir, "frames.json"))
	if err != nil {
		fmt.Fprintf(os.Stderr, "read frames.json: %v\n", err)
		os.Exit(1)
	}
	var cases []verifyPayload
	if err := json.Unmarshal(raw, &cases); err != nil {
		fmt.Fprintf(os.Stderr, "unmarshal frames.json: %v\n", err)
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
		wantVideo, err := hex.DecodeString(c.VideoWantHex)
		if err != nil {
			fmt.Fprintf(os.Stderr, "case %d video_want hex: %v\n", idx, err)
			os.Exit(1)
		}
		opusSealed, err := hex.DecodeString(c.OpusSealedHex)
		if err != nil {
			fmt.Fprintf(os.Stderr, "case %d opus_sealed hex: %v\n", idx, err)
			os.Exit(1)
		}
		wantOpus, err := hex.DecodeString(c.OpusWantHex)
		if err != nil {
			fmt.Fprintf(os.Stderr, "case %d opus_want hex: %v\n", idx, err)
			os.Exit(1)
		}
		depkt := &codecs.H264Packet{}
		var frame []byte
		for pIdx, pHex := range c.VideoPackets {
			pkt, err := hex.DecodeString(pHex)
			if err != nil {
				fmt.Fprintf(os.Stderr, "case %d pkt %d hex: %v\n", idx, pIdx, err)
				os.Exit(1)
			}
			part, err := depkt.Unmarshal(pkt)
			if err != nil {
				fmt.Fprintf(os.Stderr, "case %d pkt %d depacketize: %v\n", idx, pIdx, err)
				os.Exit(1)
			}
			frame = append(frame, part...)
		}
		t := &testing.T{}
		var gotVideo, gotOpus []byte
		done := make(chan struct{})
		go func() {
			defer close(done)
			gotVideo = sendertest.Decrypt(t, material, frame)
			gotOpus = sendertest.DecryptOpus(t, material, opusSealed)
		}()
		<-done
		if t.Failed() {
			fmt.Fprintf(os.Stderr, "case %d sendertest decrypt failed\n", idx)
			os.Exit(1)
		}
		if !bytes.Equal(gotVideo, wantVideo) {
			fmt.Fprintf(os.Stderr, "case %d video mismatch: got %d bytes, want %d\n", idx, len(gotVideo), len(wantVideo))
			os.Exit(1)
		}
		if !bytes.Equal(gotOpus, wantOpus) {
			fmt.Fprintf(os.Stderr, "case %d opus mismatch: got %x, want %x\n", idx, gotOpus, wantOpus)
			os.Exit(1)
		}
	}
}

func main() {
	verify := flag.String("verify", "", "directory with Rust-produced frames to verify")
	flag.Parse()
	if *verify != "" {
		verifyDir(*verify)
		return
	}

	// 1. Constants and config validation.
	fmt.Printf("const\tTrackID\t%s\n", nativesender.TrackID)
	fmt.Printf("const\tAudioTrackID\t%s\n", nativesender.AudioTrackID)
	fmt.Printf("const\tErrDropped\t%s\n", nativesender.ErrDropped.Error())
	_, err := nativesender.New(nativesender.Config{})
	fmt.Printf("new_empty\t%s\n", err.Error())

	// 2. Ladder scenarios.
	type step struct {
		est  int
		sec  int64
		nsec int64
	}
	runLadder := func(name string, top nativesender.Level, initBps int, steps []step) {
		l := nativesender.NewLadder(top, initBps)
		c := l.Current()
		fmt.Printf("ladder_new\t%s\t%d,%d,%d,%d\t%d\t%d,%d,%d,%d\n",
			name, top.MaxWidth, top.MaxHeight, top.FPS, top.Bitrate, initBps,
			c.MaxWidth, c.MaxHeight, c.FPS, c.Bitrate)
		for _, st := range steps {
			got := l.Update(st.est, time.Unix(st.sec, st.nsec))
			fmt.Printf("ladder_update\t%s\t%d\t%d\t%d\t%d,%d,%d,%d\n",
				name, st.est, st.sec, st.nsec, got.MaxWidth, got.MaxHeight, got.FPS, got.Bitrate)
		}
	}

	top1080 := nativesender.Level{MaxWidth: 1920, MaxHeight: 1080, FPS: 60, Bitrate: 8_000_000}
	runLadder("downgrade_steps", top1080, 8_000_000, []step{
		{20_000_000, 0, 0},
		{7_000_000, 0, 0},
		{4_705_882, 0, 0}, // 3_999_999 -> 30fps
		{4_705_883, 0, 0}, // 4_000_000 -> still 30fps (no headroom)
		{3_000_000, 0, 0},
		{2_117_647, 0, 0}, // 1_799_999 -> 720p
		{1_500_000, 0, 0},
		{100_000, 0, 0},
		{0, 0, 0},
		{-500, 0, 0},
	})
	runLadder("upgrade_hold", top1080, 1_000_000, []step{
		{2_200_000, 10, 0}, // no headroom
		{3_500_000, 10, 0}, // starts hold
		{3_500_000, 14, 0}, // 4s elapsed: bitrate rises, stays 720p
		{3_500_000, 17, 999_999_999},
		{3_500_000, 18, 0}, // 8s elapsed: upgrades to 1080p30
		{20_000_000, 18, 0},
		{3_000_000, 19, 0}, // dip resets hold
		{20_000_000, 20, 0},
		{20_000_000, 27, 999_999_999},
		{20_000_000, 28, 0}, // 8s from 20 -> upgrades to 1080p60
	})
	runLadder("profile_720p30", nativesender.Level{MaxWidth: 1280, MaxHeight: 720, FPS: 30, Bitrate: 2_500_000}, 5_000_000, []step{
		{50_000_000, 0, 0},
		{1_000_000, 1, 0},
	})

	// 3. H264Payloader (pion/rtp/codecs) vectors.
	sps := []byte{0x67, 0x42, 0xc0, 0x1f, 0x0f, 0xd9}
	pps := []byte{0x68, 0x87, 0xcb, 0x83}
	var bigSlice []byte
	bigSlice = append(bigSlice, 0x65, 0x88)
	for i := range 2500 {
		bigSlice = append(bigSlice, byte((i%251)+1))
	}
	auKey := bytes.Join([][]byte{
		{0, 0, 0, 1, 0x09, 0x10}, // AUD (dropped)
		append([]byte{0, 0, 0, 1}, sps...),
		append([]byte{0, 0, 1}, pps...),
		append([]byte{0, 0, 0, 1}, bigSlice...),
	}, nil)
	auDelta := []byte{0, 0, 0, 1, 0x41, 0x9a, 1, 2, 3, 4, 5, 6}
	auSmallKey := bytes.Join([][]byte{
		append([]byte{0, 0, 0, 1}, sps...),
		append([]byte{0, 0, 0, 1}, pps...),
		{0, 0, 0, 1, 0x65, 0x88, 0xaa, 0xbb},
	}, nil)

	for _, tc := range []struct {
		name string
		mtu  uint16
		au   []byte
	}{
		{"empty", 1200, nil},
		{"delta_single", 1200, auDelta},
		{"small_key_stapa", 1200, auSmallKey},
		{"large_key_fua", 1200, auKey},
		{"tight_mtu_fua", 10, auDelta},
	} {
		var p codecs.H264Payloader
		pkts := p.Payload(tc.mtu, tc.au)
		hexes := make([]string, len(pkts))
		for i, pkt := range pkts {
			hexes[i] = hex.EncodeToString(pkt)
		}
		fmt.Printf("h264_payload\t%s\t%d\t%s\t%s\n",
			tc.name, tc.mtu, hex.EncodeToString(tc.au), strings.Join(hexes, ","))
	}
}
