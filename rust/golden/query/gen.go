//go:build ignore

// Drives internal/query and prints deterministic wire outputs, one check per
// line with tabs between fields. Supports -verify for Go readback of
// Rust-formatted ServerQuery lines and Rust-generated SSH host keys.
//
// Run from the repository root:
//
//	go run rust/golden/query/gen.go
//	go run rust/golden/query/gen.go -verify <folder>
package main

import (
	"bufio"
	"context"
	"crypto/ed25519"
	"crypto/x509"
	"encoding/hex"
	"encoding/json"
	"encoding/pem"
	"flag"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"golang.org/x/crypto/ssh"

	"noxa/internal/auth"
	"noxa/internal/broadcast"
	"noxa/internal/query"
	"noxa/internal/state"
)

var verifyDir = flag.String("verify", "", "verify Rust-generated query artifacts in this directory")

func hs(s string) string { return hex.EncodeToString([]byte(s)) }

func must(err error) {
	if err != nil {
		panic(err)
	}
}

type goldenBackend struct{}

func (*goldenBackend) RoleIntegrationsEnabled() bool { return true }
func (*goldenBackend) AuthenticateIntegration(_ context.Context, name, pw, _ string) (auth.IntegrationPrincipal, error) {
	if name == "integration" && pw == "pw" {
		return auth.IntegrationPrincipal{}, nil
	}
	return auth.IntegrationPrincipal{}, auth.ErrIntegrationDenied
}
func (*goldenBackend) WithIntegrationSnapshot(ctx context.Context, _ auth.IntegrationPrincipal, deliver func(context.Context, *broadcast.TreeSnapshot) error) error {
	snap := &broadcast.TreeSnapshot{
		RootChannels: []*broadcast.ChannelNode{
			{
				Channel: state.Channel{
					ChannelID:   2,
					ParentID:    0,
					Name:        "visible child",
					Topic:       "safe | topic\nline2",
					ClientCount: 1,
					OpusBitrate: 32000,
					OpusFEC:     true,
				},
				Clients: []*broadcast.ClientInfo{
					{ClientID: "c-visible", UniqueID: "uid=1", Nickname: "member / 1", ChannelID: 2},
				},
			},
		},
	}
	return deliver(ctx, snap)
}

type verifyPayload struct {
	HostKeyPEM      string   `json:"host_key_pem"`
	HostFingerprint string   `json:"host_fingerprint"`
	WireResponses   []string `json:"wire_responses"`
}

func runVerify(dir string) {
	raw, err := os.ReadFile(filepath.Join(dir, "query_interop.json"))
	must(err)
	var p verifyPayload
	must(json.Unmarshal(raw, &p))

	signer, err := ssh.ParsePrivateKey([]byte(p.HostKeyPEM))
	must(err)
	gotFP := ssh.FingerprintSHA256(signer.PublicKey())
	if gotFP != p.HostFingerprint {
		panic(fmt.Sprintf("SSH host key fingerprint mismatch: Go=%q Rust=%q", gotFP, p.HostFingerprint))
	}
	if len(p.WireResponses) < 3 {
		panic("expected >=3 wire responses")
	}
	for i, resp := range p.WireResponses {
		if !strings.HasSuffix(resp, "error id=0 msg=ok\n") {
			panic(fmt.Sprintf("wire response %d missing ok terminator: %q", i, resp))
		}
	}
}

func main() {
	flag.Parse()
	if *verifyDir != "" {
		runVerify(*verifyDir)
		return
	}

	// Deterministic Ed25519 SSH host key fingerprint parity check.
	var seed [32]byte
	for i := range seed {
		seed[i] = byte(0x40 + i)
	}
	priv := ed25519.NewKeyFromSeed(seed[:])
	der, err := x509.MarshalPKCS8PrivateKey(priv)
	must(err)
	pemBytes := pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: der})
	signer, err := ssh.ParsePrivateKey(pemBytes)
	must(err)
	fmt.Printf("ssh_fp\t%s\n", ssh.FingerprintSHA256(signer.PublicKey()))

	// Command scope table checks (sorted for determinism).
	cmds := []string{
		"accesscheck", "auditquery", "banquery", "broadcast", "channelchange", "channelinfo",
		"channellist", "channelquery", "chatfilterquery", "chatfilterset", "clientinfo",
		"clientlist", "complaintclear", "complaintquery", "customchange", "customquery",
		"devicelist", "devicereset", "devicerevoke", "ingressshield", "ingressshieldset",
		"integrationscopes", "integrationscopesset", "medialimits", "medialimitsset",
		"memberban", "memberdisconnect", "memberkick", "membermove", "membervoice",
		"messagebulkdelete", "rolechange", "rolelist", "rolemembers", "rulesquery",
		"serverconfig", "serverconfigset", "serverinfo", "servertextset",
	}
	sort.Strings(cmds)
	for _, c := range cmds {
		scope, ok := query.CommandScope(c)
		fmt.Printf("scope\t%s\t%v\t%s\n", c, ok, scope)
	}
	_, unknownOK := query.CommandScope("nonexistent")
	fmt.Printf("scope\tnonexistent\t%v\t\n", unknownOK)

	// Drive real Go ServerQuery TCP server on loopback to lock exact wire output.
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	must(err)
	addr := ln.Addr().String()
	_ = ln.Close()

	srv := query.New(addr, nil, &goldenBackend{})
	ctx, cancel := context.WithCancel(context.Background())
	errCh := make(chan error, 1)
	go func() { errCh <- srv.Start(ctx) }()
	defer func() {
		cancel()
		_ = srv.Close()
		<-errCh
	}()

	var conn net.Conn
	for range 100 {
		conn, err = net.DialTimeout("tcp", addr, time.Second)
		if err == nil {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	must(err)
	defer func() { _ = conn.Close() }()
	must(conn.SetDeadline(time.Now().Add(5 * time.Second)))

	r := bufio.NewReader(conn)
	_, err = r.ReadString('\n') // banner (version-dependent)
	must(err)
	hint, err := r.ReadString('\n')
	must(err)
	fmt.Printf("hint\t%s\n", hs(hint))

	send := func(name, cmd string) {
		_, err := io.WriteString(conn, cmd+"\n")
		must(err)
		var out strings.Builder
		for {
			line, err := r.ReadString('\n')
			must(err)
			out.WriteString(line)
			if strings.HasPrefix(line, "error id=") {
				break
			}
		}
		fmt.Printf("wire\t%s\t%s\n", name, hs(out.String()))
	}

	send("unauthed_clientlist", "clientlist")
	send("help", "help")
	send("bad_login_model", "login integration pw")
	send("bad_login_pw", "login integration wrong authorization_model=roles-v1")
	send("login_ok", "login integration pw authorization_model=roles-v1")
	send("clientlist", "clientlist")
	send("channellist", "channellist")
	send("channelinfo_ok", "channelinfo cid=2")
	send("channelinfo_missing", "channelinfo cid=99")
	send("legacy_blocked", "servergroupadd name=admin")
	send("logout", "logout")
	send("after_logout", "channellist")
	send("quit", "quit")
}
