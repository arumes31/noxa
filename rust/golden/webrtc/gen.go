//go:build ignore

// Drives internal/webrtc core media-pipeline modules via `go run -overlay`
// without modifying internal/webrtc/, printing one tab-separated line per
// scenario. rust/tools/golden.sh compares the output with golden.txt next to
// this file, and rust/crates/noxa-webrtc/tests/golden.rs repeats every line.
//
// Run from the repository root:
//
//	go run rust/golden/webrtc/gen.go
package main

import (
	"encoding/json"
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
	root, err := os.Getwd()
	if err != nil {
		return err
	}
	tmpDir, err := os.MkdirTemp("", "noxa-golden-webrtc-*")
	if err != nil {
		return err
	}
	defer os.RemoveAll(tmpDir)

	bridgeSrc, err := os.ReadFile(filepath.Join(root, "rust", "golden", "webrtc", "bridge.go"))
	if err != nil {
		return err
	}
	driverSrc, err := os.ReadFile(filepath.Join(root, "rust", "golden", "webrtc", "driver.go"))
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
			"internal/webrtc/golden_bridge.go": bridgeTmp,
			"_golden_webrtc/main.go":           driverTmp,
		},
	})
	if err != nil {
		return err
	}
	if err := os.WriteFile(overlayPath, payload, 0o600); err != nil {
		return err
	}

	cmd := exec.Command("go", "run", "-overlay", overlayPath, "./_golden_webrtc/main.go")
	cmd.Dir = root
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	return cmd.Run()
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintf(os.Stderr, "webrtc golden driver failed: %v\n", err)
		os.Exit(1)
	}
}
