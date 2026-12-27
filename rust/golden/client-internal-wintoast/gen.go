//go:build ignore

// Runs driver.go inside the nested `client/` Go module via `go run -overlay`
// so it can import `noxa/client/internal/wintoast` without modifying `client/`.
//
// Run from the repository root: go run rust/golden/client-internal-wintoast/gen.go
package main

import (
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
)

func main() {
	root, err := os.Getwd()
	if err != nil {
		panic(err)
	}
	clientDir := filepath.Join(root, "client")
	driverPath := filepath.Join(root, "rust", "golden", "client-internal-wintoast", "driver.go")
	virtualPath := filepath.Join(clientDir, "_golden_wintoast", "main.go")

	overlayFile, err := os.CreateTemp("", "noxa-golden-wintoast-*.json")
	if err != nil {
		panic(err)
	}
	overlayPath := overlayFile.Name()
	defer os.Remove(overlayPath)

	payload, err := json.Marshal(map[string]map[string]string{
		"Replace": {virtualPath: driverPath},
	})
	if err != nil {
		panic(err)
	}
	if _, err := overlayFile.Write(payload); err != nil {
		panic(err)
	}
	if err := overlayFile.Close(); err != nil {
		panic(err)
	}

	args := append([]string{"run", "-overlay", overlayPath, "./_golden_wintoast/main.go"}, os.Args[1:]...)
	cmd := exec.Command("go", args...)
	cmd.Dir = clientDir
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	if err := cmd.Run(); err != nil {
		fmt.Fprintf(os.Stderr, "wintoast golden driver failed: %v\n", err)
		os.Exit(1)
	}
}
