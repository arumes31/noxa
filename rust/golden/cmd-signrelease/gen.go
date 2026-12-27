//go:build ignore

// Drives cmd/signrelease and prints its answers, one call per line with tabs
// between fields. With -verify, verifies the signature and generated key
// noxa-cmd-signrelease wrote to NOXA_GOLDEN_OUT using Go's cmd/signrelease.
//
// Run from the repository root: go run rust/golden/cmd-signrelease/gen.go
package main

import (
	"crypto/ed25519"
	"encoding/base64"
	"flag"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
)

func main() {
	verify := flag.String("verify", "", "verify Rust-written signature and key in this directory")
	flag.Parse()

	tmp, err := os.MkdirTemp("", "golden-signrelease-*")
	if err != nil {
		panic(err)
	}
	defer func() { _ = os.RemoveAll(tmp) }()

	bin := filepath.Join(tmp, "signrelease")
	if runtime.GOOS == "windows" {
		bin += ".exe"
	}
	if out, err := exec.Command("go", "build", "-o", bin, "./cmd/signrelease").CombinedOutput(); err != nil {
		panic(string(out))
	}

	if *verify != "" {
		pub, err := os.ReadFile(filepath.Join(*verify, "pub.txt"))
		if err != nil {
			panic(err)
		}
		cmd := exec.Command(bin,
			"-verify",
			"-in", filepath.Join(*verify, "checksums.txt"),
			"-out", filepath.Join(*verify, "checksums.txt.sig"),
			"-public-keys", strings.TrimSpace(string(pub)),
			"-version", "0.7.7",
		)
		if out, err := cmd.CombinedOutput(); err != nil {
			panic("Go signrelease -verify failed on Rust signature: " + string(out))
		}
		// Also sign with Rust's generated key and verify against Rust's printed pubkey!
		genKey, err := os.ReadFile(filepath.Join(*verify, "generated.key"))
		if err != nil {
			panic(err)
		}
		genPubLine, err := os.ReadFile(filepath.Join(*verify, "generated.pub"))
		if err != nil {
			panic(err)
		}
		genPub := strings.TrimPrefix(strings.TrimSpace(string(genPubLine)), "NOXA_UPDATE_PUBLIC_KEYS=")
		roundSig := filepath.Join(tmp, "round.sig")
		scmd := exec.Command(bin, "-in", filepath.Join(*verify, "checksums.txt"), "-out", roundSig, "-version", "0.7.7")
		scmd.Env = append(os.Environ(), "NOXA_UPDATE_SIGNING_KEY="+strings.TrimSpace(string(genKey)))
		if out, err := scmd.CombinedOutput(); err != nil {
			panic("Go sign using Rust-generated key failed: " + string(out))
		}
		vcmd := exec.Command(bin, "-verify", "-in", filepath.Join(*verify, "checksums.txt"), "-out", roundSig, "-public-keys", genPub, "-version", "0.7.7")
		if out, err := vcmd.CombinedOutput(); err != nil {
			panic("Go verify of Rust-generated key failed: " + string(out))
		}
		return
	}

	seed := make([]byte, ed25519.SeedSize)
	for i := range seed {
		seed[i] = 42
	}
	priv := ed25519.NewKeyFromSeed(seed)
	pub := priv.Public().(ed25519.PublicKey)
	seedB64 := base64.StdEncoding.EncodeToString(seed)
	pubB64 := base64.StdEncoding.EncodeToString(pub)
	manifestText := "# noxa-version: 0.7.7\naaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  noxa-0.7.7-windows-amd64.exe\n"
	manifestPath := filepath.Join(tmp, "checksums.txt")
	if err := os.WriteFile(manifestPath, []byte(manifestText), 0o600); err != nil {
		panic(err)
	}

	errCases := []struct {
		envKey string
		args   []string
	}{
		{"", []string{"extra"}},
		{"", []string{"-unknown"}},
		{"", []string{"-in"}},
		{"", []string{"-in", "@MANIFEST", "-out", "@SIG"}},
		{"not-base64!", []string{"-in", "@MANIFEST", "-out", "@SIG"}},
		{"AAAA", []string{"-in", "@MANIFEST", "-out", "@SIG"}},
		{seedB64, []string{"-in", "@MANIFEST", "-out", "@SIG", "-version", "0.7.8"}},
	}
	for _, tc := range errCases {
		realArgs := make([]string, len(tc.args))
		for i, a := range tc.args {
			switch a {
			case "@MANIFEST":
				realArgs[i] = manifestPath
			case "@SIG":
				realArgs[i] = filepath.Join(tmp, "unused.sig")
			default:
				realArgs[i] = a
			}
		}
		cmd := exec.Command(bin, realArgs...)
		env := []string{}
		for _, kv := range os.Environ() {
			if !strings.HasPrefix(kv, "NOXA_UPDATE_SIGNING_KEY=") && !strings.HasPrefix(kv, "NOXA_UPDATE_PUBLIC_KEYS=") {
				env = append(env, kv)
			}
		}
		if tc.envKey != "" {
			env = append(env, "NOXA_UPDATE_SIGNING_KEY="+tc.envKey)
		}
		cmd.Env = env
		out, err := cmd.CombinedOutput()
		res := "ok"
		if err != nil {
			res = strings.TrimPrefix(strings.TrimSpace(string(out)), "sign release: ")
		}
		fmt.Printf("err\t%s\t%s\t%s\n", tc.envKey, strings.Join(tc.args, ","), res)
	}

	sigPath := filepath.Join(tmp, "signed.sig")
	scmd := exec.Command(bin, "-in", manifestPath, "-out", sigPath, "-version", "0.7.7")
	scmd.Env = append(os.Environ(), "NOXA_UPDATE_SIGNING_KEY="+seedB64)
	if out, err := scmd.CombinedOutput(); err != nil {
		panic(string(out))
	}
	sig, err := os.ReadFile(sigPath)
	if err != nil {
		panic(err)
	}
	vcmd := exec.Command(bin, "-verify", "-in", manifestPath, "-out", sigPath, "-public-keys", pubB64, "-version", "0.7.7")
	if out, err := vcmd.CombinedOutput(); err != nil {
		panic(string(out))
	}
	fmt.Printf("sign_verify\t0.7.7\t%s\tok\n", strings.TrimSpace(string(sig)))
}
