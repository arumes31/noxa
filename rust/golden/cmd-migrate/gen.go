//go:build ignore

// Drives cmd/migrate and prints its CLI answers, one call per line with tabs
// between fields. rust/tools/golden.sh compares stdout against
// rust/golden/cmd-migrate/golden.txt, and noxa-cmd-migrate/tests/golden.rs
// repeats every line using the compiled Rust `noxa-migrate` binary.
//
// Run from the repository root: go run rust/golden/cmd-migrate/gen.go
package main

import (
	"encoding/hex"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
)

func hs(s string) string { return hex.EncodeToString([]byte(s)) }

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func cleanEnv(extra []string) []string {
	var env []string
	for _, kv := range os.Environ() {
		if strings.HasPrefix(kv, "NOXA_") {
			continue
		}
		env = append(env, kv)
	}
	return append(env, extra...)
}

func main() {
	tmp, err := os.MkdirTemp("", "golden-cmd-migrate-*")
	must(err)
	defer func() { _ = os.RemoveAll(tmp) }()

	bin := filepath.Join(tmp, "noxa-migrate")
	if runtime.GOOS == "windows" {
		bin += ".exe"
	}
	if out, err := exec.Command("go", "build", "-o", bin, "./cmd/migrate").CombinedOutput(); err != nil {
		panic(string(out))
	}

	workDir := filepath.Join(tmp, "work")
	must(os.MkdirAll(workDir, 0o700))

	type cliCase struct {
		name string
		args []string
		env  []string
	}
	cases := []cliCase{
		{"help_short", []string{"-h"}, nil},
		{"help_long", []string{"-help"}, nil},
		{"unknown_flag", []string{"-unknown"}, nil},
		{"missing_timeout_arg", []string{"-timeout"}, nil},
		{"bad_flag_syntax", []string{"---timeout"}, nil},
		{"invalid_timeout_val", []string{"-timeout", "bogus"}, nil},
		{"zero_timeout", []string{"-timeout", "0"}, nil},
		{"zero_timeout_s", []string{"-timeout=0s"}, nil},
		{"neg_timeout_1s", []string{"-timeout", "-1s"}, nil},
		{"neg_timeout_5m", []string{"--timeout=-5m"}, nil},
		{"invalid_config_prod_default_creds", []string{"-timeout", "5s"}, []string{"NOXA_DEV_MODE=false", "NOXA_SERVER_PASSWORD=strong-secret"}},
		{"invalid_config_bad_db_url", []string{"-timeout", "5s"}, []string{"NOXA_DEV_MODE=true", "NOXA_DATABASE_URL=http://not-postgres:5432/noxa"}},
		{"invalid_log_level", []string{"-timeout", "5s"}, []string{"NOXA_DEV_MODE=true", "NOXA_LOG_LEVEL=verbose"}},
	}

	for _, tc := range cases {
		cmd := exec.Command(bin, tc.args...)
		cmd.Dir = workDir
		cmd.Env = cleanEnv(tc.env)
		out, err := cmd.CombinedOutput()
		code := 0
		if err != nil {
			var exitErr *exec.ExitError
			if errors.As(err, &exitErr) {
				code = exitErr.ExitCode()
			} else {
				panic(err)
			}
		}
		// Normalize binary path in Usage header so Go and Rust match identically.
		normalized := strings.ReplaceAll(string(out), bin, "<bin>")
		fmt.Printf("cli\t%s\t%s\t%s\t%s\t%s\n",
			tc.name,
			hs(strings.Join(tc.args, "\x00")),
			hs(strings.Join(tc.env, "\x00")),
			strconv.Itoa(code),
			hs(normalized),
		)
	}
}
