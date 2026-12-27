//go:build ignore

// Drives internal/auth and prints deterministic outputs, one check per line
// with tabs between fields. Supports -verify for bidirectional Go<->Rust
// Argon2id password hash and Ed25519 identity/login-challenge verification.
//
// Run from the repository root:
//
//	go run rust/golden/auth/gen.go
//	go run rust/golden/auth/gen.go -verify <folder>
package main

import (
	"crypto/ed25519"
	"encoding/base64"
	"encoding/hex"
	"encoding/pem"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	"noxa/internal/auth"
)

var verify = flag.String("verify", "", "verify Rust-generated auth artifacts in this directory")

func hs(s string) string { return hex.EncodeToString([]byte(s)) }
func hb(b []byte) string { return hex.EncodeToString(b) }

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func runVerify(dir string) {
	raw, err := os.ReadFile(filepath.Join(dir, "auth_interop.txt"))
	must(err)
	lines := strings.Split(strings.TrimSpace(string(raw)), "\n")
	if len(lines) != 6 {
		panic(fmt.Sprintf("expected 6 lines in auth_interop.txt, got %d", len(lines)))
	}
	pwBytes, err := hex.DecodeString(lines[0])
	must(err)
	hash := lines[1]
	if err := auth.VerifyPassword(string(pwBytes), hash); err != nil {
		panic("Go VerifyPassword rejected Rust hash: " + err.Error())
	}
	if err := auth.VerifyPassword(string(pwBytes)+"x", hash); err == nil {
		panic("Go VerifyPassword accepted wrong password")
	}

	pubPEMBytes, err := hex.DecodeString(lines[2])
	must(err)
	privPEMBytes, err := hex.DecodeString(lines[3])
	must(err)
	rustUID := lines[4]
	parts := strings.Split(lines[5], "\t")
	if len(parts) != 3 {
		panic("malformed challenge line")
	}
	bindingBytes, err := hex.DecodeString(parts[0])
	must(err)
	challengeBytes, err := hex.DecodeString(parts[1])
	must(err)
	sigBytes, err := hex.DecodeString(parts[2])
	must(err)

	goUID, err := auth.UniqueIDFromPublicKey(string(pubPEMBytes))
	must(err)
	if goUID != rustUID {
		panic(fmt.Sprintf("UniqueID mismatch: Go=%q Rust=%q", goUID, rustUID))
	}
	canon, err := auth.CanonicalPublicKey(string(pubPEMBytes))
	must(err)
	if canon != string(pubPEMBytes) {
		panic("Rust public key PEM is not canonical")
	}
	if _, err := auth.LoadPrivateKey(string(privPEMBytes)); err != nil {
		panic("Go LoadPrivateKey rejected Rust private key PEM: " + err.Error())
	}
	if err := auth.VerifyLoginChallenge(string(pubPEMBytes), string(bindingBytes), challengeBytes, sigBytes); err != nil {
		panic("Go VerifyLoginChallenge rejected Rust signature: " + err.Error())
	}
}

func main() {
	flag.Parse()
	if *verify != "" {
		runVerify(*verify)
		return
	}

	// Constants
	fmt.Printf("const\tMaxPasswordBytes\t%d\n", auth.MaxPasswordBytes)
	fmt.Printf("const\tLoginChallengeSize\t%d\n", auth.LoginChallengeSize)
	fmt.Printf("const\tLoginChallengeDomain\t%s\n", hs(auth.LoginChallengeDomain))
	fmt.Printf("const\tDefaultLoginFailureMaxFailures\t%d\n", auth.DefaultLoginFailureMaxFailures)
	fmt.Printf("const\tDefaultLoginFailureLockoutSecs\t%d\n", int64(auth.DefaultLoginFailureLockout/time.Second))
	fmt.Printf("const\tDefaultLoginFailureTTLSecs\t%d\n", int64(auth.DefaultLoginFailureTTL/time.Second))
	fmt.Printf("const\tDefaultLoginFailureMaxEntries\t%d\n", auth.DefaultLoginFailureMaxEntries)
	fmt.Printf("const\tDefaultLoginFailureMaxConcurrentKDF\t%d\n", auth.DefaultLoginFailureMaxConcurrentKDF)

	// Sentinel errors
	for _, s := range []struct {
		name string
		err  error
	}{
		{"ErrMalformedHash", auth.ErrMalformedHash},
		{"ErrPasswordTooLong", auth.ErrPasswordTooLong},
		{"ErrPasswordTooShort", auth.ErrPasswordTooShort},
		{"ErrUserExists", auth.ErrUserExists},
		{"ErrUserNotFound", auth.ErrUserNotFound},
		{"ErrPublicKeyInUse", auth.ErrPublicKeyInUse},
		{"ErrIntegrationDenied", auth.ErrIntegrationDenied},
		{"ErrIntegrationScopeInvalid", auth.ErrIntegrationScopeInvalid},
		{"ErrIntegrationNotFound", auth.ErrIntegrationNotFound},
		{"ErrUnsafeChallenge", auth.ErrUnsafeChallenge},
		{"ErrNoServerBinding", auth.ErrNoServerBinding},
	} {
		fmt.Printf("sentinel\t%s\t%s\n", s.name, s.err.Error())
	}

	// Integration scopes exact order and normalization
	fmt.Printf("scopes_all\t%s\n", strings.Join(auth.IntegrationScopes, ","))
	for _, tc := range []struct {
		name   string
		scopes []string
	}{
		{"empty", nil},
		{"single", []string{auth.ScopeServerRead}},
		{"reordered", []string{auth.ScopeMessagesManage, auth.ScopeServerRead, auth.ScopeAuditRead}},
		{"all_reversed", []string{
			auth.ScopeMessagesManage, auth.ScopeEventsRead, auth.ScopeComplaints,
			auth.ScopeAuditRead, auth.ScopeDevicesManage, auth.ScopeMembersBan,
			auth.ScopeMembersKick, auth.ScopeMembersMove, auth.ScopeMembersVoice,
			auth.ScopeChannelsManage, auth.ScopeRolesManage, auth.ScopeRolesRead,
			auth.ScopeServerManage, auth.ScopeServerRead,
		}},
		{"unknown", []string{"server:*"}},
		{"duplicate", []string{auth.ScopeServerRead, auth.ScopeServerRead}},
		{"empty_elem", []string{""}},
	} {
		got, err := auth.NormalizeIntegrationScopes(tc.scopes)
		if err != nil {
			fmt.Printf("norm_scopes\t%s\terr\t%s\n", tc.name, err.Error())
		} else {
			fmt.Printf("norm_scopes\t%s\tok\t%s\n", tc.name, strings.Join(got, ","))
		}
	}

	// HostOnly & SourceAddressKey
	for _, addr := range []string{
		"192.0.2.1:1234",
		"[2001:db8::1]:443",
		"[::ffff:203.0.113.7]:8080",
		"example.com:80",
		"192.0.2.1",
		"2001:db8::1",
		"pipe",
		"",
		"[bad",
	} {
		fmt.Printf("host_only\t%s\t%s\n", hs(addr), hs(auth.HostOnly(addr)))
	}
	for _, host := range []string{
		"203.0.113.7",
		"::ffff:203.0.113.7",
		"2001:db8:1:2:aaaa::1",
		"2001:db8:1:2:ffff:ffff:ffff:1",
		"2001:db8:1:3::1",
		"fe80::1%eth0",
		"pipe",
		"",
	} {
		fmt.Printf("source_key\t%s\t%s\n", hs(host), hs(auth.SourceAddressKey(host)))
	}

	// LoginFailureScope & AccountPasswordScope
	for _, tc := range []struct{ src, principal string }{
		{" TCP ", "Admin"},
		{"tcp", "Admin"},
		{"tcp", "admin"},
		{"tcp", " Admin "},
		{"tcp:192.0.2.1", ""},
		{"passkey:2001:db8:1::/64", ""},
		{"grpc", "admin"},
	} {
		fmt.Printf("login_scope\t%s\t%s\t%s\n", hs(tc.src), hs(tc.principal), auth.LoginFailureScope(tc.src, tc.principal))
	}
	fmt.Printf("account_scope\talice\t%s\n", auth.AccountPasswordScope("alice"))

	// Deterministic Ed25519 identity + unique ID + LoginChallengeMessage + bound login signature
	seed, err := hex.DecodeString("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
	must(err)
	priv := ed25519.NewKeyFromSeed(seed)
	pub := priv.Public().(ed25519.PublicKey)
	pubPEM := string(pem.EncodeToMemory(&pem.Block{Type: "PUBLIC KEY", Bytes: pub}))
	privPEM := string(pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: priv}))
	uid, err := auth.UniqueIDFromPublicKey(pubPEM)
	must(err)
	fmt.Printf("identity_uid\t%s\t%s\n", hb(seed), uid)

	binding := "tls-sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
	challenge := make([]byte, 32)
	for i := range challenge {
		challenge[i] = byte(i + 1)
	}
	msg := auth.LoginChallengeMessage(binding, challenge)
	sig, err := auth.SignLoginChallenge(privPEM, binding, challenge)
	must(err)
	fmt.Printf("login_msg\t%s\t%s\t%s\n", hs(binding), hb(challenge), hb(msg))
	fmt.Printf("login_sig\t%s\t%s\t%s\n", hb(seed), hb(challenge), hb(sig))
	fmt.Printf("login_verify_ok\t%v\n", auth.VerifyLoginChallenge(pubPEM, binding, challenge, sig) == nil)
	fmt.Printf("login_verify_wrong_binding\t%v\n", auth.VerifyLoginChallenge(pubPEM, "origin:https://other", challenge, sig) == nil)
	fmt.Printf("login_verify_empty_binding\t%v\n", errors.Is(auth.VerifyLoginChallenge(pubPEM, "", challenge, sig), auth.ErrNoServerBinding))

	// Unsafe challenges refused by SignLoginChallenge
	for _, tc := range []struct {
		name string
		ch   []byte
	}{
		{"short_31", make([]byte, 31)},
		{"long_33", make([]byte, 33)},
		{"noxa_prefix", []byte("noxa-device-approval-v1\nalice\n12")},
	} {
		_, err := auth.SignLoginChallenge(privPEM, binding, tc.ch)
		fmt.Printf("unsafe_challenge\t%s\t%v\n", tc.name, errors.Is(err, auth.ErrUnsafeChallenge))
	}

	// Small-order public key rejected
	smallOrder := make([]byte, 32)
	smallOrder[0] = 1
	smallPEM := string(pem.EncodeToMemory(&pem.Block{Type: "PUBLIC KEY", Bytes: smallOrder}))
	_, smallErr := auth.LoadPublicKey(smallPEM)
	fmt.Printf("small_order_err\t%s\n", smallErr.Error())

	// Password verification error matrix
	validSalt := base64.StdEncoding.EncodeToString([]byte("0123456789abcdef"))
	validHash := base64.StdEncoding.EncodeToString(make([]byte, 32))
	for _, tc := range []struct {
		name string
		pw   string
		hash string
	}{
		{"overlong_pw", strings.Repeat("x", auth.MaxPasswordBytes+1), "not-a-hash"},
		{"bad_parts", "pass", "argon2id$v=19$m=8,t=1,p=1$onlyfour"},
		{"wrong_algo", "pass", "argon2i$v=19$m=8,t=1,p=1$" + validSalt + "$" + validHash},
		{"missing_v", "pass", "argon2id$19$m=8,t=1,p=1$" + validSalt + "$" + validHash},
		{"wrong_v", "pass", "argon2id$v=18$m=8,t=1,p=1$" + validSalt + "$" + validHash},
		{"dup_param", "pass", "argon2id$v=19$m=8,m=8,t=1,p=1$" + validSalt + "$" + validHash},
		{"unknown_param", "pass", "argon2id$v=19$m=8,t=1,x=1$" + validSalt + "$" + validHash},
		{"over_memory", "pass", "argon2id$v=19$m=300000,t=1,p=1$" + validSalt + "$" + validHash},
		{"over_time", "pass", "argon2id$v=19$m=8,t=11,p=1$" + validSalt + "$" + validHash},
		{"over_threads", "pass", "argon2id$v=19$m=8,t=1,p=17$" + validSalt + "$" + validHash},
		{"empty_salt", "pass", "argon2id$v=19$m=8,t=1,p=1$$" + validHash},
		{"empty_hash", "pass", "argon2id$v=19$m=8,t=1,p=1$" + validSalt + "$"},
		{"bad_salt_b64", "pass", "argon2id$v=19$m=8,t=1,p=1$!$" + validHash},
		{"bad_hash_b64", "pass", "argon2id$v=19$m=8,t=1,p=1$" + validSalt + "$!"},
		{"over_encoded", "pass", strings.Repeat("a", 1025)},
	} {
		err := auth.VerifyPassword(tc.pw, tc.hash)
		kind := "other"
		switch {
		case errors.Is(err, auth.ErrPasswordTooLong):
			kind = "too_long"
		case errors.Is(err, auth.ErrMalformedHash):
			kind = "malformed"
		}
		fmt.Printf("pw_verify_err\t%s\t%s\n", tc.name, kind)
	}

	// Deterministic limiter sequence
	now := time.Date(2026, time.August, 21, 12, 0, 0, 0, time.UTC)
	lim := auth.NewLoginFailureLimiter(auth.LoginFailureLimiterConfig{
		MaxFailures:      2,
		LockoutDuration:  time.Minute,
		FailureTTL:       30 * time.Second,
		MaxEntries:       2,
		MaxConcurrentKDF: 1,
		Now:              func() time.Time { return now },
	})
	scA := auth.LoginFailureScope("tcp", "alice")
	scB := auth.LoginFailureScope("tcp:192.0.2.1", "")
	scC := auth.LoginFailureScope("tcp", "bob")
	lim.RecordFailure(scA)
	fmt.Printf("lim_step\ta_after_1\t%v\n", lim.Allowed(scA))
	lim.RecordFailure(scA)
	fmt.Printf("lim_step\ta_after_2_locked\t%v\n", lim.Allowed(scA))
	lim.RecordFailure(scB)
	lim.RecordFailure(scB)
	fmt.Printf("lim_step\tb_source_locked\t%v\n", lim.Allowed(scB))
	// Capacity pressure: principal lockout scA survives, source lockout scB is evicted.
	lim.RecordFailure(scC)
	fmt.Printf("lim_step\tpressure_a_still_locked\t%v\n", lim.Allowed(scA))
	fmt.Printf("lim_step\tpressure_b_evicted\t%v\n", lim.Allowed(scB))
	// Advance past lockout expiry.
	now = now.Add(time.Minute + time.Second)
	fmt.Printf("lim_step\ta_after_expiry\t%v\n", lim.Allowed(scA))
	// Busy KDF slot vs signature reservation.
	held, ok, busy := lim.ReservePassword(scA)
	fmt.Printf("lim_step\treserve_a\t%v\t%v\n", ok, busy)
	_, ok2, busy2 := lim.ReservePassword(scC)
	fmt.Printf("lim_step\treserve_c_busy\t%v\t%v\n", ok2, busy2)
	sigAttempt, sigOK := lim.ReserveSignature(scB)
	fmt.Printf("lim_step\treserve_sig_while_kdf_busy\t%v\n", sigOK)
	sigAttempt.Cancel()
	held.Succeed(scA)
	fmt.Printf("lim_step\ta_after_succeed\t%v\n", lim.Allowed(scA))

	// Write dynamic Go->Rust interop artifacts if NOXA_GOLDEN_IN is set.
	if inDir := os.Getenv("NOXA_GOLDEN_IN"); inDir != "" {
		pw := "go-generated-secret-password!"
		hash, err := auth.HashPassword(pw)
		must(err)
		gPub, gPriv, err := auth.GenerateIdentityKeyPair()
		must(err)
		gUID, err := auth.UniqueIDFromPublicKey(gPub)
		must(err)
		gCh, err := auth.GenerateChallenge()
		must(err)
		gSig, err := auth.SignLoginChallenge(gPriv, binding, gCh)
		must(err)
		content := strings.Join([]string{
			hs(pw),
			hash,
			hs(gPub),
			hs(gPriv),
			gUID,
			fmt.Sprintf("%s\t%s\t%s", hs(binding), hb(gCh), hb(gSig)),
		}, "\n") + "\n"
		must(os.WriteFile(filepath.Join(inDir, "go_auth_interop.txt"), []byte(content), 0o600))
	}
}
