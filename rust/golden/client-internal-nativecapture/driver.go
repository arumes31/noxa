//go:build ignore

// Drives client/internal/nativecapture on non-Windows and prints what it
// answers, one call per line with tabs between fields. rust/tools/golden.sh
// compares the output with golden.txt next to this file, and the tests of
// noxa-client-internal-nativecapture repeat every line.
//
// With -verify <dir>, reads the JSON payloads that the Rust test wrote into
// <dir> and verifies Go unmarshals every one back into the exact Go value.
//
// Run from the repository root: go run rust/golden/client-internal-nativecapture/gen.go
package main

import (
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"time"

	"noxa/client/internal/nativecapture"
)

func h(s string) string { return hex.EncodeToString([]byte(s)) }

func mustJSON(v any) string {
	b, err := json.Marshal(v)
	if err != nil {
		panic(err)
	}
	return string(b)
}

func formatErr(err error, target error) string {
	if err == nil {
		return "ok"
	}
	return fmt.Sprintf("error\t%v\t%s", errors.Is(err, target), h(err.Error()))
}

var (
	sampleSources = []nativecapture.Source{
		{},
		{Monitor: 0},
		{Monitor: 2, Studio: true},
		{Window: 1234567890123456789},
		{Monitor: 1, Region: &nativecapture.Region{X: 0.25, Y: 0.125, Width: 0.5, Height: 0.75}},
	}
	sampleEncoders = []nativecapture.EncoderInfo{
		{},
		{Name: "NVIDIA H.264 Encoder MFT", Vendor: "NVIDIA", Hardware: true},
		{Name: "Microsoft H.264 Encoder", Vendor: "Microsoft", Hardware: false},
	}
	sampleWindows = []nativecapture.Window{
		{},
		{Handle: 9876543210, Title: "noXa — Game", Exe: "game.exe", Fullscreen: true},
	}
	sampleMonitors = []nativecapture.Monitor{
		{},
		{Index: 0, Width: 2560, Height: 1440, Primary: true},
		{Index: 1, Width: 1920, Height: 1080, Primary: false},
	}
	sampleCameras = []nativecapture.Camera{
		{},
		{ID: `\\?\usb#vid_046d`, Name: "Logitech Brio"},
	}
	sampleScenes = []nativecapture.Scene{
		{Layers: []nativecapture.Layer{}},
		{
			Take: 42,
			Layers: []nativecapture.Layer{
				{
					Kind:   nativecapture.LayerDisplay,
					Source: nativecapture.Source{Monitor: 1, Window: 0},
					Audio:  true,
					X:      0, Y: 0, W: 1, H: 1,
					Crop: nativecapture.Crop{L: 0.1, T: 0.2, R: 0.1, B: 0.2},
				},
				{
					Kind:   nativecapture.LayerCamera,
					Camera: `\\?\cam0`,
					X:      0.7, Y: 0.7, W: 0.25, H: 0.25,
				},
				{
					Kind:    nativecapture.LayerOverlay,
					Overlay: 2,
				},
			},
			Transition: nativecapture.Transition{Kind: "fade", MS: 300},
		},
	}
)

func verify(dir string) {
	check := func(name string, target any, want any) {
		raw, err := os.ReadFile(filepath.Join(dir, name))
		if err != nil {
			panic(fmt.Sprintf("read %s: %v", name, err))
		}
		if err := json.Unmarshal(raw, target); err != nil {
			panic(fmt.Sprintf("unmarshal %s (%s): %v", name, string(raw), err))
		}
		got := reflect.ValueOf(target).Elem().Interface()
		if !reflect.DeepEqual(got, want) {
			panic(fmt.Sprintf("mismatch %s:\n got: %#v\nwant: %#v\njson: %s", name, got, want, string(raw)))
		}
	}
	for i, s := range sampleSources {
		var dst nativecapture.Source
		check(fmt.Sprintf("source_%d.json", i), &dst, s)
	}
	for i, e := range sampleEncoders {
		var dst nativecapture.EncoderInfo
		check(fmt.Sprintf("encoder_%d.json", i), &dst, e)
	}
	for i, w := range sampleWindows {
		var dst nativecapture.Window
		check(fmt.Sprintf("window_%d.json", i), &dst, w)
	}
	for i, m := range sampleMonitors {
		var dst nativecapture.Monitor
		check(fmt.Sprintf("monitor_%d.json", i), &dst, m)
	}
	for i, c := range sampleCameras {
		var dst nativecapture.Camera
		check(fmt.Sprintf("camera_%d.json", i), &dst, c)
	}
	for i, sc := range sampleScenes {
		var dst nativecapture.Scene
		check(fmt.Sprintf("scene_%d.json", i), &dst, sc)
	}
}

func main() {
	verifyDir := flag.String("verify", "", "verify Rust-generated JSON files in this directory")
	flag.Parse()
	if *verifyDir != "" {
		verify(*verifyDir)
		return
	}

	// Constants & sentinel errors.
	fmt.Printf("const\tAudioRate\t=>\t%d\n", nativecapture.AudioRate)
	fmt.Printf("const\tAudioChannels\t=>\t%d\n", nativecapture.AudioChannels)
	fmt.Printf("const\tAudioFrame\t=>\t%d\n", nativecapture.AudioFrame)
	fmt.Printf("const\tAudioBitrate\t=>\t%d\n", nativecapture.AudioBitrate)
	fmt.Printf("const\tAudioNone\t=>\t%s\n", h(string(nativecapture.AudioNone)))
	fmt.Printf("const\tAudioApplication\t=>\t%s\n", h(string(nativecapture.AudioApplication)))
	fmt.Printf("const\tAudioSystem\t=>\t%s\n", h(string(nativecapture.AudioSystem)))
	fmt.Printf("const\tMaxStudioLayers\t=>\t%d\n", nativecapture.MaxStudioLayers)
	fmt.Printf("const\tLayerDisplay\t=>\t%s\n", h(nativecapture.LayerDisplay))
	fmt.Printf("const\tLayerCamera\t=>\t%s\n", h(nativecapture.LayerCamera))
	fmt.Printf("const\tLayerOverlay\t=>\t%s\n", h(nativecapture.LayerOverlay))

	fmt.Printf("error\tErrUnsupported\t=>\t%s\n", h(nativecapture.ErrUnsupported.Error()))
	fmt.Printf("error\tErrSourceClosed\t=>\t%s\n", h(nativecapture.ErrSourceClosed.Error()))
	fmt.Printf("error\tErrAudioUnsupported\t=>\t%s\n", h(nativecapture.ErrAudioUnsupported.Error()))
	fmt.Printf("error\tErrOpusUnavailable\t=>\t%s\n", h(nativecapture.ErrOpusUnavailable.Error()))
	fmt.Printf("error\tErrCameraBusy\t=>\t%s\n", h(nativecapture.ErrCameraBusy.Error()))

	// AudioPlan across all modes & edge inputs.
	for _, req := range []string{"application", "system", "none", "", "bogus", "APPLICATION", "system "} {
		for _, isWindow := range []bool{false, true} {
			plan := nativecapture.AudioPlan(req, isWindow)
			parts := make([]string, len(plan))
			for i, m := range plan {
				parts[i] = string(m)
			}
			fmt.Printf("audio_plan\t%s\t%v\t=>\t%s\n", h(req), isWindow, strings.Join(parts, ","))
		}
	}

	// Non-Windows stubs.
	fmt.Printf("supported\t=>\t%v\n", nativecapture.Supported())
	fmt.Printf("cameras\t=>\t%d\n", len(nativecapture.Cameras()))
	fmt.Printf("monitors\t=>\t%d\n", len(nativecapture.Monitors()))
	fmt.Printf("windows\t=>\t%d\n", len(nativecapture.Windows()))
	fmt.Printf("foreground_window\t=>\t%d\n", nativecapture.ForegroundWindow())
	for _, hwnd := range []uint64{0, 42, 0xdeadbeef} {
		alive, minimized := nativecapture.WindowState(hwnd)
		fmt.Printf("window_state\t%d\t=>\t%v\t%v\n", hwnd, alive, minimized)
	}
	fmt.Printf("thumbnails\t=>\t%d\n", len(nativecapture.Thumbnails(sampleSources, 320, 180, time.Second)))

	_, startErr := nativecapture.Start(nativecapture.Config{
		Source:    sampleSources[1],
		MaxWidth:  1920,
		MaxHeight: 1080,
		FPS:       60,
		Bitrate:   4_000_000,
	}, nil)
	fmt.Printf("start\t=>\t%s\n", formatErr(startErr, nativecapture.ErrUnsupported))

	for _, mode := range []nativecapture.AudioMode{
		nativecapture.AudioNone,
		nativecapture.AudioApplication,
		nativecapture.AudioSystem,
	} {
		_, err := nativecapture.StartAudio(mode, 123, nil)
		fmt.Printf("start_audio\t%s\t=>\t%s\n", mode, formatErr(err, nativecapture.ErrAudioUnsupported))
	}

	// JSON wire vectors (Go -> JSON).
	for i, s := range sampleSources {
		fmt.Printf("json\tsource\t%d\t=>\t%s\n", i, h(mustJSON(s)))
	}
	for i, e := range sampleEncoders {
		fmt.Printf("json\tencoder\t%d\t=>\t%s\n", i, h(mustJSON(e)))
	}
	for i, w := range sampleWindows {
		fmt.Printf("json\twindow\t%d\t=>\t%s\n", i, h(mustJSON(w)))
	}
	for i, m := range sampleMonitors {
		fmt.Printf("json\tmonitor\t%d\t=>\t%s\n", i, h(mustJSON(m)))
	}
	for i, c := range sampleCameras {
		fmt.Printf("json\tcamera\t%d\t=>\t%s\n", i, h(mustJSON(c)))
	}
	for i, sc := range sampleScenes {
		fmt.Printf("json\tscene\t%d\t=>\t%s\n", i, h(mustJSON(sc)))
	}
}
