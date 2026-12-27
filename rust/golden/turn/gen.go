//go:build ignore

// Drives internal/turn and prints deterministic outputs, one check per line
// with tabs between fields. Supports -verify for bidirectional Go<->Rust
// TURN REST credentials, PROXY protocol v1/v2, and STUN MESSAGE-INTEGRITY
// verification.
//
// Run from the repository root:
//
//	go run rust/golden/turn/gen.go
//	go run rust/golden/turn/gen.go -verify <folder>
package main

import (
	"bytes"
	"encoding/hex"
	"flag"
	"fmt"
	"net"
	"net/netip"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"github.com/pion/stun/v4"
	pion "github.com/pion/turn/v5"
	proxyproto "github.com/pires/go-proxyproto"

	"noxa/internal/turn"
)

var verify = flag.String("verify", "", "verify Rust-generated TURN artifacts in this directory")

func hs(s string) string { return hex.EncodeToString([]byte(s)) }
func hb(b []byte) string { return hex.EncodeToString(b) }

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func runVerify(dir string) {
	// 1. Verify Rust-minted TURN REST credentials against Go's turn.Credentials.
	credRaw, err := os.ReadFile(filepath.Join(dir, "turn_creds.txt"))
	must(err)
	for _, line := range strings.Split(strings.TrimSpace(string(credRaw)), "\n") {
		parts := strings.Split(line, "\t")
		if len(parts) != 5 {
			panic("malformed turn_creds line: " + line)
		}
		secret, err := hex.DecodeString(parts[0])
		must(err)
		label, err := hex.DecodeString(parts[1])
		must(err)
		expiry, err := strconv.ParseInt(parts[2], 10, 64)
		must(err)
		rustUser := parts[3]
		rustCred := parts[4]
		goUser, goCred := turn.Credentials(string(secret), string(label), 0, time.Unix(expiry, 0))
		if goUser != rustUser || goCred != rustCred {
			panic(fmt.Sprintf("credential mismatch: Go=(%q,%q) Rust=(%q,%q)", goUser, goCred, rustUser, rustCred))
		}
	}

	// 2. Verify Rust-signed STUN Allocate message using pion/stun MessageIntegrity.Check.
	stunRaw, err := os.ReadFile(filepath.Join(dir, "rust_stun_signed.bin"))
	must(err)
	msg := &stun.Message{Raw: stunRaw}
	must(msg.Decode())
	integrity := stun.NewLongTermIntegrity("rust-user", "noxa", "rust-pass")
	if err := integrity.Check(msg); err != nil {
		panic("pion/stun MessageIntegrity.Check rejected Rust STUN packet: " + err.Error())
	}
	if err := stun.Fingerprint.Check(msg); err != nil {
		panic("pion/stun Fingerprint.Check rejected Rust STUN packet: " + err.Error())
	}
}

func main() {
	flag.Parse()
	if *verify != "" {
		runVerify(*verify)
		return
	}

	// Constants & sentinel
	fmt.Printf("const\tCredentialLifetimeSecs\t%d\n", int64(turn.CredentialLifetime/time.Second))
	fmt.Printf("const\tAuthorizationLeaseSecs\t%d\n", int64(turn.AuthorizationLease/time.Second))
	fmt.Printf("sentinel\tErrDenied\t%s\n", turn.ErrDenied.Error())

	// TURN REST Credentials golden vectors
	for _, tc := range []struct {
		secret string
		label  string
		ttlSec int64
		nowSec int64
	}{
		{"s3cr3t", "user1", 3600, 1704067200},
		{"another-secret", "abc=", 7200, 1700000000},
		{"", "anon", 60, 1750000000},
		{"k", "uid:with:colons", 0, 1800000000},
	} {
		u, c := turn.Credentials(tc.secret, tc.label, time.Duration(tc.ttlSec)*time.Second, time.Unix(tc.nowSec, 0))
		fmt.Printf("cred\t%s\t%s\t%d\t%d\t%s\t%s\n", hs(tc.secret), hs(tc.label), tc.ttlSec, tc.nowSec, u, c)
	}

	// RFC 5389 long-term MD5 auth key (pion.GenerateAuthKey)
	for _, tc := range []struct{ user, realm, pass string }{
		{"user", "noxa", "pass"},
		{"alice", "example.org", "secret123"},
		{"", "realm", ""},
	} {
		key := pion.GenerateAuthKey(tc.user, tc.realm, tc.pass)
		fmt.Printf("auth_key\t%s\t%s\t%s\t%s\n", hs(tc.user), hs(tc.realm), hs(tc.pass), hb(key))
	}

	// DestinationPolicy SSRF filter matrix
	checkPublic := turn.DestinationPolicy([]string{"10.1.2.3:9999", "9.9.9.9:1234"}, true, netip.MustParseAddr("9.9.9.9"))
	checkPrivateOnly := turn.DestinationPolicy([]string{"10.1.2.3:9999"}, false, netip.MustParseAddr("9.9.9.9"))
	addrs := []string{
		"10.1.2.3:9999",
		"10.1.2.3:5432",
		"127.0.0.1:80",
		"169.254.169.254:80",
		"100.64.0.1:53",
		"172.16.0.1:443",
		"192.0.0.1:80",
		"192.0.2.1:80",
		"192.168.1.1:80",
		"198.18.0.1:80",
		"198.51.100.1:80",
		"203.0.113.1:80",
		"224.0.0.1:1234",
		"240.0.0.1:1234",
		"0.0.0.1:80",
		"9.9.9.9:1234",
		"9.9.9.9:12340",
		"8.8.8.8:1234",
		"1.1.1.1:443",
		"[::ffff:127.0.0.1]:80",
		"[::ffff:8.8.8.8]:53",
		"[2001:4860:4860::8888]:53",
		"8.8.8.8:0",
	}
	for _, a := range addrs {
		udp, err := net.ResolveUDPAddr("udp", a)
		must(err)
		fmt.Printf("dest_policy\t%s\t%v\t%v\n", a, checkPublic(udp), checkPrivateOnly(udp))
	}

	// Generator.Validate port range checks
	m := turn.NewManager("test", 16, 1<<20)
	defer m.Close()
	for _, tc := range []struct {
		name     string
		min, max uint16
	}{
		{"valid", 12342, 12597},
		{"single", 20000, 20000},
		{"inverted", 20001, 20000},
		{"max_65535", 20000, 65535},
		{"zero_min", 0, 20000},
	} {
		g := &turn.Generator{
			Manager:     m,
			Base:        &pion.RelayAddressGeneratorPortRange{RelayAddress: net.ParseIP("127.0.0.1"), Address: "127.0.0.1", MinPort: tc.min, MaxPort: tc.max},
			AllowedPeer: checkPrivateOnly,
		}
		err := g.Validate()
		fmt.Printf("gen_validate\t%s\t%d\t%d\t%v\n", tc.name, tc.min, tc.max, err == nil)
	}

	// Manager authorization/revocation/realm checks
	m.Register("s1", "acct1")
	_, unauthErr := m.Issue("s1")
	fmt.Printf("mgr\tissue_unauth\t%v\n", unauthErr == turn.ErrDenied)
	m.Authorize("s1", true)
	lease, err := m.Issue("s1")
	must(err)
	lease2, err := m.Issue("s1")
	must(err)
	fmt.Printf("mgr\tidempotent\t%v\t%d\n", lease == lease2, lease.Generation)
	fmt.Printf("mgr\tlifetime_ms\t%d\n", lease.ExpiresAt-lease.IssuedAt)
	_, _, okValid := m.Authenticate(&pion.RequestAttributes{Username: lease.Username, Realm: "test"})
	_, _, okBadRealm := m.Authenticate(&pion.RequestAttributes{Username: lease.Username, Realm: "other"})
	fmt.Printf("mgr\tauth\t%v\t%v\n", okValid, okBadRealm)
	revokedFirst := m.Revoke("s1")
	revokedSecond := m.Revoke("s1")
	m.Authorize("s1", true) // blocked session stays blocked
	_, _, okAfterRevoke := m.Authenticate(&pion.RequestAttributes{Username: lease.Username, Realm: "test"})
	_, errAfterRevoke := m.Issue("s1")
	fmt.Printf("mgr\trevoke\t%v\t%v\t%v\t%v\n", revokedFirst, revokedSecond, okAfterRevoke, errAfterRevoke == turn.ErrDenied)

	// Export Go-generated PROXY v1/v2 headers and pion/stun signed Allocate packet for Rust to parse & verify.
	if inDir := os.Getenv("NOXA_GOLDEN_IN"); inDir != "" {
		src4 := &net.TCPAddr{IP: net.ParseIP("192.0.2.7"), Port: 54321}
		dst4 := &net.TCPAddr{IP: net.ParseIP("127.0.0.1"), Port: 12341}
		var b1, b2 bytes.Buffer
		_, err := proxyproto.HeaderProxyFromAddrs(1, src4, dst4).WriteTo(&b1)
		must(err)
		_, err = proxyproto.HeaderProxyFromAddrs(2, src4, dst4).WriteTo(&b2)
		must(err)
		must(os.WriteFile(filepath.Join(inDir, "proxy_v1.bin"), b1.Bytes(), 0o600))
		must(os.WriteFile(filepath.Join(inDir, "proxy_v2.bin"), b2.Bytes(), 0o600))

		src6 := &net.TCPAddr{IP: net.ParseIP("2001:db8::42"), Port: 60000}
		dst6 := &net.TCPAddr{IP: net.ParseIP("::1"), Port: 12341}
		var b2v6 bytes.Buffer
		_, err = proxyproto.HeaderProxyFromAddrs(2, src6, dst6).WriteTo(&b2v6)
		must(err)
		must(os.WriteFile(filepath.Join(inDir, "proxy_v2_v6.bin"), b2v6.Bytes(), 0o600))

		integrity := stun.NewLongTermIntegrity("go-user", "noxa", "go-pass")
		stunMsg, err := stun.Build(
			stun.TransactionID,
			stun.NewType(stun.MethodAllocate, stun.ClassRequest),
			stun.NewUsername("go-user"),
			stun.NewRealm("noxa"),
			stun.NewNonce("fixed-nonce-123"),
			integrity,
			stun.Fingerprint,
		)
		must(err)
		must(os.WriteFile(filepath.Join(inDir, "go_stun_signed.bin"), stunMsg.Raw, 0o600))
	}
}
