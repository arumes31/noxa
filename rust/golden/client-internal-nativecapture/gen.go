//go:build ignore

// Runs driver.go inside the nested `client/` Go module via `go run -overlay`
// so it can import `noxa/client/internal/nativecapture` without modifying `client/`.
//
// Run from the repository root (Linux/Docker): go run rust/golden/client-internal-nativecapture/gen.go
package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
)

func run() error {
	verifyDir := flag.String("verify", "", "verify Rust-generated JSON files in this directory")
	flag.Parse()

	if runtime.GOOS == "windows" && *verifyDir == "" {
		return fmt.Errorf("nativecapture golden driver only runs on non-Windows hosts (e.g. Linux/Docker) unless -verify is set, so it never opens live Windows capture devices")
	}

	root, err := os.Getwd()
	if err != nil {
		return err
	}
	clientDir := filepath.Join(root, "client")
	driverPath := filepath.Join(root, "rust", "golden", "client-internal-nativecapture", "driver.go")

	overlayFile, err := os.CreateTemp("", "noxa-golden-nativecapture-*.json")
	if err != nil {
		return err
	}
	overlayPath := overlayFile.Name()
	defer os.Remove(overlayPath)

	payload, err := json.Marshal(map[string]map[string]string{
		"Replace": {"_golden_nativecapture/main.go": driverPath},
	})
	if err != nil {
		return err
	}
	if _, err := overlayFile.Write(payload); err != nil {
		_ = overlayFile.Close()
		return err
	}
	if err := overlayFile.Close(); err != nil {
		return err
	}

	args := []string{"run", "-overlay", overlayPath, "./_golden_nativecapture/main.go"}
	if *verifyDir != "" {
		absVerify, err := filepath.Abs(*verifyDir)
		if err != nil {
			return err
		}
		args = append(args, "-verify", absVerify)
	}
	cmd := exec.Command("go", args...)
	cmd.Dir = clientDir
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	return cmd.Run()
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintf(os.Stderr, "nativecapture golden driver failed: %v\n", err)
		os.Exit(1)
	}
}
