//go:build ignore

// Drives cmd/mkpatch and prints its answers, one call per line with tabs
// between fields. With -verify, reads back the patches noxa-cmd-mkpatch wrote
// to NOXA_GOLDEN_OUT and applies them with internal/updatepatch.
//
// Run from the repository root: go run rust/golden/cmd-mkpatch/gen.go
package main

import (
	"bytes"
	"flag"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"

	"noxa/internal/updatepatch"
)

func main() {
	verify := flag.String("verify", "", "verify Rust-written patches in this directory")
	flag.Parse()

	if *verify != "" {
		entries, err := os.ReadDir(*verify)
		if err != nil {
			panic(err)
		}
		checked := 0
		for _, e := range entries {
			if !strings.HasSuffix(e.Name(), ".patch") {
				continue
			}
			base := strings.TrimSuffix(e.Name(), ".patch")
			oldBytes, err := os.ReadFile(filepath.Join(*verify, base+".old"))
			if err != nil {
				panic(err)
			}
			newBytes, err := os.ReadFile(filepath.Join(*verify, base+".new"))
			if err != nil {
				panic(err)
			}
			patchBytes, err := os.ReadFile(filepath.Join(*verify, e.Name()))
			if err != nil {
				panic(err)
			}
			got, err := updatepatch.Apply(oldBytes, bytes.NewReader(patchBytes), int64(len(newBytes)))
			if err != nil {
				panic("updatepatch.Apply failed on " + base + ": " + err.Error())
			}
			if !bytes.Equal(got, newBytes) {
				panic("updatepatch.Apply output mismatch on " + base)
			}
			checked++
		}
		if checked == 0 {
			panic("no patches verified")
		}
		return
	}

	tmp, err := os.MkdirTemp("", "golden-mkpatch-*")
	if err != nil {
		panic(err)
	}
	defer func() { _ = os.RemoveAll(tmp) }()

	bin := filepath.Join(tmp, "mkpatch")
	if runtime.GOOS == "windows" {
		bin += ".exe"
	}
	if out, err := exec.Command("go", "build", "-o", bin, "./cmd/mkpatch").CombinedOutput(); err != nil {
		panic(string(out))
	}

	errCases := [][]string{
		{},
		{"-old", "a"},
		{"-old", "a", "-new", "b", "-out", "c", "extra"},
		{"-unknown"},
		{"-old"},
	}
	for _, args := range errCases {
		cmd := exec.Command(bin, args...)
		out, err := cmd.CombinedOutput()
		res := "ok"
		if err != nil {
			res = strings.TrimPrefix(strings.TrimSpace(string(out)), "mkpatch: ")
		}
		fmt.Printf("err\t%s\t%s\n", strings.Join(args, ","), res)
	}

	patchCases := []struct {
		name           string
		oldRep, newRep int
		oldPat, newPat string
	}{
		{"small", 120, 120, "hello world v1!!", "hello world v2!!"},
		{"identical", 100, 100, "unchanged payload 0123456789", "unchanged payload 0123456789"},
		{"grow", 1, 100, "a", "brand new executable bytes 0123456789"},
		{"shrink", 200, 64, "previous executable bytes 0123456789", "smaller new bytes 0123456789"},
	}
	for _, tc := range patchCases {
		oldBytes := bytes.Repeat([]byte(tc.oldPat), tc.oldRep)
		newBytes := bytes.Repeat([]byte(tc.newPat), tc.newRep)
		oldP := filepath.Join(tmp, tc.name+".old")
		newP := filepath.Join(tmp, tc.name+".new")
		outP := filepath.Join(tmp, tc.name+".patch")
		if err := os.WriteFile(oldP, oldBytes, 0o600); err != nil {
			panic(err)
		}
		if err := os.WriteFile(newP, newBytes, 0o600); err != nil {
			panic(err)
		}
		if out, err := exec.Command(bin, "-old", oldP, "-new", newP, "-out", outP).CombinedOutput(); err != nil {
			panic(string(out))
		}
		patch, err := os.ReadFile(outP)
		if err != nil {
			panic(err)
		}
		got, err := updatepatch.Apply(oldBytes, bytes.NewReader(patch), int64(len(newBytes)))
		if err != nil || !bytes.Equal(got, newBytes) {
			panic("self verify failed")
		}
		fmt.Printf("patch\t%s\t%d\t%s\t%d\t%s\tok\n", tc.name, tc.oldRep, tc.oldPat, tc.newRep, tc.newPat)
	}

	// File smaller than zstd MinWindowSize fails self-verify on both Go and Rust.
	tinyOld := filepath.Join(tmp, "tiny.old")
	tinyNew := filepath.Join(tmp, "tiny.new")
	tinyOut := filepath.Join(tmp, "tiny.patch")
	if err := os.WriteFile(tinyOld, []byte("hello world v1"), 0o600); err != nil {
		panic(err)
	}
	if err := os.WriteFile(tinyNew, []byte("hello world v2!"), 0o600); err != nil {
		panic(err)
	}
	out, err := exec.Command(bin, "-old", tinyOld, "-new", tinyNew, "-out", tinyOut).CombinedOutput()
	if err == nil {
		panic("expected tiny patch verify error")
	}
	msg := strings.TrimPrefix(strings.TrimSpace(string(out)), "mkpatch: ")
	if !strings.HasPrefix(msg, "verify patch: apply patch: ") {
		panic("unexpected tiny error: " + msg)
	}
	fmt.Printf("tiny_err\tverify patch: apply patch:\n")
}
