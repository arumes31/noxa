//go:build ignore

// Drives cmd/adduser and prints its CLI answers (plus Argon2id / Ed25519
// identity cross-verification vectors), one call per line with tabs between
// fields. rust/tools/golden.sh compares stdout against
// rust/golden/cmd-adduser/golden.txt, runs
// `cargo test --locked -p noxa-cmd-adduser --test golden`, and invokes
// `-verify` to confirm Go's internal/auth verifies Rust's Argon2id password
// hash and Ed25519 identity PEM + unique ID derivation.
//
// Run from the repository root:
//
//	go run rust/golden/cmd-adduser/gen.go
//	go run rust/golden/cmd-adduser/gen.go -verify <folder>
package main

import (
	"bytes"
	"encoding/hex"
	"errors"
	"flag"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"

	"noxa/internal/auth"
)

var verify = flag.String("verify", "", "verify Rust-generated password hash and identity PEM in this directory")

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

func runVerify(dir string) {
	raw, err := os.ReadFile(filepath.Join(dir, "adduser_crypto.txt"))
	must(err)
	lines := strings.Split(strings.TrimSpace(string(raw)), "\n")
	if len(lines) != 3 {
		panic(fmt.Sprintf("expected 3 lines in adduser_crypto.txt, got %d", len(lines)))
	}
	passwordBytes, err := hex.DecodeString(lines[0])
	must(err)
	hash := lines[1]
	parts := strings.Split(lines[2], "\t")
	if len(parts) != 2 {
		panic("malformed identity line in adduser_crypto.txt")
	}
	pubPEMBytes, err := hex.DecodeString(parts[0])
	must(err)
	rustUID := parts[1]

	if err := auth.VerifyPassword(string(passwordBytes), hash); err != nil {
		panic("Go auth.VerifyPassword rejected Rust Argon2id hash: " + err.Error())
	}
	if err := auth.VerifyPassword(string(passwordBytes)+"wrong", hash); err == nil {
		panic("Go auth.VerifyPassword accepted wrong password against Rust hash")
	}
	goUID, err := auth.UniqueIDFromPublicKey(string(pubPEMBytes))
	if err != nil {
		panic("Go auth.UniqueIDFromPublicKey rejected Rust public key PEM: " + err.Error())
	}
	if goUID != rustUID {
		panic(fmt.Sprintf("UniqueID mismatch: Go=%q Rust=%q", goUID, rustUID))
	}
}

func main() {
	flag.Parse()
	if *verify != "" {
		runVerify(*verify)
		return
	}

	tmp, err := os.MkdirTemp("", "golden-cmd-adduser-*")
	must(err)
	defer func() { _ = os.RemoveAll(tmp) }()

	bin := filepath.Join(tmp, "noxa-adduser")
	if runtime.GOOS == "windows" {
		bin += ".exe"
	}
	if out, err := exec.Command("go", "build", "-buildvcs=false", "-o", bin, "./cmd/adduser").CombinedOutput(); err != nil {
		panic(string(out))
	}

	workDir := filepath.Join(tmp, "work")
	must(os.MkdirAll(workDir, 0o700))

	type cliCase struct {
		name  string
		args  []string
		env   []string
		stdin string
	}
	cases := []cliCase{
		{"help_short", []string{"-h"}, nil, ""},
		{"help_long", []string{"-help"}, nil, ""},
		{"unknown_flag", []string{"-unknown"}, nil, ""},
		{"missing_nickname_arg", []string{"-nickname"}, nil, ""},
		{"bad_flag_syntax", []string{"---nickname", "alice"}, nil, ""},
		{"invalid_timeout_val", []string{"-migration-timeout", "bogus"}, nil, ""},
		{"missing_required_flags", nil, nil, ""},
		{"missing_password_stdin", []string{"-nickname", "alice"}, nil, ""},
		{"missing_nickname", []string{"-password-stdin"}, nil, "strong-password-123\n"},
		{"scopes_without_integration", []string{"-nickname", "alice", "-password-stdin", "-integration-scopes", "events:read"}, nil, "strong-password-123\n"},
		{"invalid_scope", []string{"-nickname", "alice", "-password-stdin", "-integration", "-integration-scopes", "events:read,bogus"}, nil, "strong-password-123\n"},
		{"duplicate_scope", []string{"-nickname", "alice", "-password-stdin", "-integration", "-integration-scopes", "events:read,events:read"}, nil, "strong-password-123\n"},
		{"empty_stdin_password", []string{"-nickname", "alice", "-password-stdin"}, nil, "\n"},
		{"multiline_stdin_password", []string{"-nickname", "alice", "-password-stdin"}, nil, "line1\nline2\n"},
		{"too_long_stdin_password", []string{"-nickname", "alice", "-password-stdin"}, nil, strings.Repeat("x", auth.MaxPasswordBytes+1) + "\n"},
		{"zero_migration_timeout", []string{"-nickname", "alice", "-password-stdin", "-migration-timeout", "0s"}, nil, "strong-password-123\n"},
		{"neg_migration_timeout", []string{"-nickname", "alice", "-password-stdin", "-migration-timeout", "-1s"}, nil, "strong-password-123\n"},
		{"missing_dsn", []string{"-nickname", "alice", "-password-stdin"}, nil, "strong-password-123\n"},
	}

	for _, tc := range cases {
		cmd := exec.Command(bin, tc.args...)
		cmd.Dir = workDir
		cmd.Env = cleanEnv(tc.env)
		cmd.Stdin = bytes.NewBufferString(tc.stdin)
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
		normalized := strings.ReplaceAll(string(out), bin, "<bin>")
		fmt.Printf("cli\t%s\t%s\t%s\t%s\t%s\t%s\n",
			tc.name,
			hs(strings.Join(tc.args, "\x00")),
			hs(strings.Join(tc.env, "\x00")),
			hs(tc.stdin),
			strconv.Itoa(code),
			hs(normalized),
		)
	}
}
