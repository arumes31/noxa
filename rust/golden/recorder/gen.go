//go:build ignore

// Drives internal/recorder via `go run -overlay` without modifying
// internal/recorder/, printing one tab-separated line per scenario.
// With `-verify <dir>`, Go reads back Rust-generated manifest JSON, SDP,
// marshaled RTP packet, and RTCP BYE packet to verify byte-for-byte
// bidirectional compatibility.
//
// Run from the repository root:
//
//	go run rust/golden/recorder/gen.go
//	go run rust/golden/recorder/gen.go -verify <dir>
package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
)

func stripBuildIgnore(src []byte) []byte {
	text := string(src)
	if strings.HasPrefix(text, "//go:build ignore\n") {
		text = strings.TrimPrefix(text, "//go:build ignore\n")
	} else if strings.HasPrefix(text, "//go:build ignore\r\n") {
		text = strings.TrimPrefix(text, "//go:build ignore\r\n")
	}
	return []byte(text)
}

func run() error {
	verifyDir := flag.String("verify", "", "directory containing Rust-generated recorder artifacts")
	flag.Parse()

	root, err := os.Getwd()
	if err != nil {
		return err
	}
	tmpDir, err := os.MkdirTemp("", "noxa-golden-recorder-*")
	if err != nil {
		return err
	}
	defer os.RemoveAll(tmpDir)

	bridgeSrc, err := os.ReadFile(filepath.Join(root, "rust", "golden", "recorder", "bridge.go"))
	if err != nil {
		return err
	}
	driverSrc, err := os.ReadFile(filepath.Join(root, "rust", "golden", "recorder", "driver.go"))
	if err != nil {
		return err
	}

	bridgeTmp := filepath.Join(tmpDir, "golden_bridge.go")
	driverTmp := filepath.Join(tmpDir, "main.go")
	if err := os.WriteFile(bridgeTmp, stripBuildIgnore(bridgeSrc), 0o600); err != nil {
		return err
	}
	if err := os.WriteFile(driverTmp, stripBuildIgnore(driverSrc), 0o600); err != nil {
		return err
	}

	overlayPath := filepath.Join(tmpDir, "overlay.json")
	payload, err := json.Marshal(map[string]map[string]string{
		"Replace": {
			"internal/recorder/golden_bridge.go": bridgeTmp,
			"_golden_recorder/main.go":           driverTmp,
		},
	})
	if err != nil {
		return err
	}
	if err := os.WriteFile(overlayPath, payload, 0o600); err != nil {
		return err
	}

	args := []string{"run", "-overlay", overlayPath, "./_golden_recorder/main.go"}
	if *verifyDir != "" {
		args = append(args, "-verify", *verifyDir)
	}
	cmd := exec.Command("go", args...)
	cmd.Dir = root
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	return cmd.Run()
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintf(os.Stderr, "recorder golden driver failed: %v\n", err)
		os.Exit(1)
	}
}
