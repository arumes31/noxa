//go:build ignore

// Drives cmd/role-setup and prints its CLI answers, one call per line with
// tabs between fields. rust/tools/golden.sh compares stdout against
// rust/golden/cmd-role-setup/golden.txt, and
// noxa-cmd-role-setup/tests/golden.rs repeats every line using the compiled
// Rust `noxa-role-setup` binary.
//
// Run from the repository root: go run rust/golden/cmd-role-setup/gen.go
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
	tmp, err := os.MkdirTemp("", "golden-cmd-role-setup-*")
	must(err)
	defer func() { _ = os.RemoveAll(tmp) }()

	bin := filepath.Join(tmp, "noxa-role-setup")
	if runtime.GOOS == "windows" {
		bin += ".exe"
	}
	if out, err := exec.Command("go", "build", "-buildvcs=false", "-o", bin, "./cmd/role-setup").CombinedOutput(); err != nil {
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
		{"no_args", nil, nil},
		{"blank_owner_uid", []string{"-owner-uid", "   "}, []string{"NOXA_DATABASE_URL=postgres://unused"}},
		{"unknown_flag", []string{"-owner-uid", "owner", "-prepare"}, nil},
		{"bad_flag_syntax", []string{"---owner-uid", "owner"}, nil},
		{"missing_owner_arg", []string{"-owner-uid"}, nil},
		{"invalid_timeout", []string{"-owner-uid", "owner", "-query-timeout", "bogus"}, nil},
		{"zero_timeout", []string{"-owner-uid", "owner", "-query-timeout", "0s"}, []string{"NOXA_DATABASE_URL=postgres://unused"}},
		{"neg_timeout", []string{"-owner-uid", "owner", "-query-timeout", "-1s"}, []string{"NOXA_DATABASE_URL=postgres://unused"}},
		{"positional_arg", []string{"-owner-uid", "owner", "extra"}, []string{"NOXA_DATABASE_URL=postgres://unused"}},
		{"activate_missing_confirm", []string{"-owner-uid", "owner", "-activate"}, []string{"NOXA_DATABASE_URL=postgres://unused"}},
		{"activate_wrong_confirm", []string{"-owner-uid", "owner", "-activate", "-confirm", "yes"}, []string{"NOXA_DATABASE_URL=postgres://unused"}},
		{"confirm_without_activate", []string{"-owner-uid", "owner", "-confirm", "ACTIVATE-ROLES-V1"}, []string{"NOXA_DATABASE_URL=postgres://unused"}},
		{"activate_blank_key_file", []string{"-owner-uid", "owner", "-activate", "-confirm", "ACTIVATE-ROLES-V1", "-chat-master-key-file", "   "}, []string{"NOXA_DATABASE_URL=postgres://unused"}},
		{"missing_dsn", []string{"-owner-uid", "owner"}, nil},
		{"blank_dsn", []string{"-owner-uid", "owner"}, []string{"NOXA_DATABASE_URL=   "}},
		{"bad_dsn_no_secret_leak", []string{"-owner-uid", "owner"}, []string{"NOXA_DATABASE_URL=http://secret-user:secret-pass@127.0.0.1:1/noxa"}},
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
