//go:build ignore

// Runs driver.go inside the nested `client/` Go module via `go run -overlay`
// so it can import `noxa/client/internal/wintoast` without modifying `client/`.
//
// Run from the repository root (Linux/Docker): go run rust/golden/client-internal-wintoast/gen.go
package main

import (
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
)

func run() error {
	if runtime.GOOS == "windows" {
		return fmt.Errorf("wintoast golden driver only runs on non-Windows hosts (e.g. Linux/Docker) so it never mutates live HKCU registry or Action Center")
	}
	root, err := os.Getwd()
	if err != nil {
		return err
	}
	clientDir := filepath.Join(root, "client")
	driverPath := filepath.Join(root, "rust", "golden", "client-internal-wintoast", "driver.go")

	overlayFile, err := os.CreateTemp("", "noxa-golden-wintoast-*.json")
	if err != nil {
		return err
	}
	overlayPath := overlayFile.Name()
	defer os.Remove(overlayPath)

	payload, err := json.Marshal(map[string]map[string]string{
		"Replace": {"_golden_wintoast/main.go": driverPath},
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

	args := append([]string{"run", "-overlay", overlayPath, "./_golden_wintoast/main.go"}, os.Args[1:]...)
	cmd := exec.Command("go", args...)
	cmd.Dir = clientDir
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	return cmd.Run()
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintf(os.Stderr, "wintoast golden driver failed: %v\n", err)
		os.Exit(1)
	}
}
