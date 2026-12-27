//go:build ignore

// Runs driver.go alongside the Wave 7A Go files inside the nested `client/`
// Go module via `go run -overlay` without modifying any file in `client/` and
// without pulling in X11/systray GUI cgo headers unavailable in headless CI.
//
// Run from the repository root (Linux/Docker):
//
//	go run rust/golden/client/gen.go
//	go run rust/golden/client/gen.go -verify <dir>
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
	verifyDir := flag.String("verify", "", "verify Rust-generated files in this directory")
	flag.Parse()

	if runtime.GOOS == "windows" && *verifyDir == "" {
		return fmt.Errorf("client golden driver runs on non-Windows hosts (e.g. Linux/Docker) unless -verify is set")
	}

	root, err := os.Getwd()
	if err != nil {
		return err
	}
	clientDir := filepath.Join(root, "client")
	driverPath := filepath.Join(root, "rust", "golden", "client", "driver.go")

	overlayFile, err := os.CreateTemp("", "noxa-golden-client-*.json")
	if err != nil {
		return err
	}
	overlayPath := overlayFile.Name()
	defer os.Remove(overlayPath)

	payload, err := json.Marshal(map[string]map[string]string{
		"Replace": {"golden_client_driver.go": driverPath},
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

	// Compile the real Wave 7A Go source files from client/ directly without
	// GUI-only cgo files (tray.go / x/hotkey).
	args := []string{
		"run", "-tags", "golden_client", "-overlay", overlayPath,
		"tofu.go",
		"config_migration.go",
		"login_passwords.go",
		"log_redaction.go",
		"logrotate.go",
		"safety_qr.go",
		"gaming_overlay_colors.go",
		"camera_background.go",
		"keyprotect_other.go",
		"settings.go",
		"identity.go",
		"srv.go",
		"external_url.go",
		"bookmark_export.go",
		"golden_client_driver.go",
	}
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
		fmt.Fprintf(os.Stderr, "client golden driver failed: %v\n", err)
		os.Exit(1)
	}
}
