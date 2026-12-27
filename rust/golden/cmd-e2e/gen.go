//go:build ignore

// Drives cmd/e2e CLI, ServerQuery escaping/timeouts/commands, canonical role
// policy normalization, baseline validation, snapshot membership matching,
// chaos outage gating, file-transfer address/TLS checks, and native error
// validation.
//
// rust/tools/golden.sh compares stdout against rust/golden/cmd-e2e/golden.txt,
// runs `cargo test --locked -p noxa-cmd-e2e --test golden`, and invokes
// `-verify` so Go opens Rust-sealed NaCl scope, DM (`box.Seal`), and anonymous
// (`box.SealAnonymous`) ciphertexts produced by noxa-cmd-e2e.
//
// Run from the repository root:
//
//	go run rust/golden/cmd-e2e/gen.go
//	go run rust/golden/cmd-e2e/gen.go -verify <folder>
package main

import (
	"cmp"
	crypto_rand "crypto/rand"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strconv"
	"strings"
	"time"

	"golang.org/x/crypto/nacl/box"
	"golang.org/x/crypto/nacl/secretbox"

	"noxa/internal/authorization"
	"noxa/internal/broadcast"
	"noxa/internal/netproto"
	"noxa/internal/state"
)

var verify = flag.String("verify", "", "verify Rust-generated NaCl scope/DM/anonymous ciphertexts in this directory")

func hs(s string) string { return hex.EncodeToString([]byte(s)) }

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func cleanEnv(extra []string) []string {
	var env []string
	for _, kv := range os.Environ() {
		if strings.HasPrefix(kv, "E2E_") {
			continue
		}
		env = append(env, kv)
	}
	return append(env, extra...)
}

func runVerify(dir string) {
	raw, err := os.ReadFile(filepath.Join(dir, "e2e_nacl.txt"))
	must(err)
	lines := strings.Split(strings.TrimSpace(string(raw)), "\n")
	if len(lines) != 3 {
		panic(fmt.Sprintf("expected 3 lines in e2e_nacl.txt, got %d", len(lines)))
	}

	// Line 0: scope secretbox: key_hex \t blob_b64 \t want_plain_hex
	p0 := strings.Split(lines[0], "\t")
	if len(p0) != 3 {
		panic("malformed scope line")
	}
	k0, err := hex.DecodeString(p0[0])
	must(err)
	if len(k0) != 32 {
		panic("malformed scope key length")
	}
	b0, err := base64.StdEncoding.DecodeString(p0[1])
	must(err)
	if len(b0) < 24+secretbox.Overhead {
		panic("scope secretbox blob too short")
	}
	w0, err := hex.DecodeString(p0[2])
	must(err)
	var sk [32]byte
	var n0 [24]byte
	copy(sk[:], k0)
	copy(n0[:], b0[:24])
	plain0, ok := secretbox.Open(nil, b0[24:], &n0, &sk)
	if !ok || string(plain0) != string(w0) {
		panic("Go secretbox.Open failed on Rust e2e scope ciphertext")
	}

	// Line 1: DM box.Seal: sender_pub_hex \t recip_priv_hex \t blob_b64 \t want_plain_hex
	p1 := strings.Split(lines[1], "\t")
	if len(p1) != 4 {
		panic("malformed DM line")
	}
	spub, err := hex.DecodeString(p1[0])
	must(err)
	rpriv, err := hex.DecodeString(p1[1])
	must(err)
	if len(spub) != 32 || len(rpriv) != 32 {
		panic("malformed DM key length")
	}
	b1, err := base64.StdEncoding.DecodeString(p1[2])
	must(err)
	if len(b1) < 24+box.Overhead {
		panic("DM box blob too short")
	}
	w1, err := hex.DecodeString(p1[3])
	must(err)
	var senderPub, recipPriv [32]byte
	var n1 [24]byte
	copy(senderPub[:], spub)
	copy(recipPriv[:], rpriv)
	copy(n1[:], b1[:24])
	plain1, ok := box.Open(nil, b1[24:], &n1, &senderPub, &recipPriv)
	if !ok || string(plain1) != string(w1) {
		panic("Go box.Open failed on Rust e2e DM ciphertext")
	}

	// Line 2: anonymous box: recip_pub_hex \t recip_priv_hex \t sealed_hex \t want_plain_hex
	p2 := strings.Split(lines[2], "\t")
	if len(p2) != 4 {
		panic("malformed anon line")
	}
	rpub, err := hex.DecodeString(p2[0])
	must(err)
	rpriv2, err := hex.DecodeString(p2[1])
	must(err)
	if len(rpub) != 32 || len(rpriv2) != 32 {
		panic("malformed anon key length")
	}
	sealed, err := hex.DecodeString(p2[2])
	must(err)
	if len(sealed) < box.AnonymousOverhead {
		panic("anonymous box too short")
	}
	w2, err := hex.DecodeString(p2[3])
	must(err)
	var rp, rk [32]byte
	copy(rp[:], rpub)
	copy(rk[:], rpriv2)
	plain2, ok := box.OpenAnonymous(nil, sealed, &rp, &rk)
	if !ok || hex.EncodeToString(plain2) != hex.EncodeToString(w2) {
		panic("Go box.OpenAnonymous failed on Rust e2e anonymous box")
	}
}

func writeGoNaclVectors(inDir string) {
	var scopeKey [32]byte
	_, err := crypto_rand.Read(scopeKey[:])
	must(err)
	var scopeNonce [24]byte
	_, err = crypto_rand.Read(scopeNonce[:])
	must(err)
	scopePlain := []byte("go-to-rust e2e scope chat")
	scopeBlob := secretbox.Seal(scopeNonce[:], scopePlain, &scopeNonce, &scopeKey)

	senderPub, senderPriv, err := box.GenerateKey(crypto_rand.Reader)
	must(err)
	recipPub, recipPriv, err := box.GenerateKey(crypto_rand.Reader)
	must(err)
	var dmNonce [24]byte
	_, err = crypto_rand.Read(dmNonce[:])
	must(err)
	dmPlain := []byte("go-to-rust e2e direct message")
	dmBlob := box.Seal(dmNonce[:], dmPlain, &dmNonce, recipPub, senderPriv)

	var anonPlain [32]byte
	_, err = crypto_rand.Read(anonPlain[:])
	must(err)
	anonSealed, err := box.SealAnonymous(nil, anonPlain[:], recipPub, crypto_rand.Reader)
	must(err)

	content := fmt.Sprintf("%s\t%s\t%s\n%s\t%s\t%s\t%s\n%s\t%s\t%s\t%s\n",
		hex.EncodeToString(scopeKey[:]),
		base64.StdEncoding.EncodeToString(scopeBlob),
		hex.EncodeToString(scopePlain),
		hex.EncodeToString(senderPub[:]),
		hex.EncodeToString(recipPriv[:]),
		base64.StdEncoding.EncodeToString(dmBlob),
		hex.EncodeToString(dmPlain),
		hex.EncodeToString(recipPub[:]),
		hex.EncodeToString(recipPriv[:]),
		hex.EncodeToString(anonSealed),
		hex.EncodeToString(anonPlain[:]),
	)
	must(os.WriteFile(filepath.Join(inDir, "go_nacl.txt"), []byte(content), 0o600))
}

var queryEscaper = strings.NewReplacer(`\`, `\\`, ` `, `\s`, `|`, `\p`, `/`, `\/`, "\n", `\n`, "\r", `\r`, "\t", `\t`)

func unescapeQuery(value string) (string, error) {
	var out strings.Builder
	for i := 0; i < len(value); i++ {
		if value[i] != '\\' {
			out.WriteByte(value[i])
			continue
		}
		i++
		if i == len(value) {
			return "", errors.New("truncated Query escape")
		}
		switch value[i] {
		case 's':
			out.WriteByte(' ')
		case 'p':
			out.WriteByte('|')
		case 'n':
			out.WriteByte('\n')
		case 'r':
			out.WriteByte('\r')
		case 't':
			out.WriteByte('\t')
		case '\\', '/':
			out.WriteByte(value[i])
		default:
			return "", errors.New("invalid Query escape")
		}
	}
	return out.String(), nil
}

func queryTimeout(command string) time.Duration {
	name, _, _ := strings.Cut(command, " ")
	switch name {
	case "rolechange", "channelchange":
		return 45 * time.Second
	case "rolelist", "rolemembers", "accesscheck", "channelquery":
		return 15 * time.Second
	default:
		return 5 * time.Second
	}
}

func canonicalPolicy(policy authorization.RolePolicy) string {
	ev, err := authorization.NewRoleEvaluator(policy)
	must(err)
	p := ev.Policy()
	p.Revision = 1
	slices.SortFunc(p.Roles, func(a, b authorization.Role) int { return cmp.Compare(a.Position, b.Position) })
	for i := range p.Roles {
		p.Roles[i].Position = i
	}
	slices.SortFunc(p.Roles, func(a, b authorization.Role) int { return cmp.Compare(a.ID, b.ID) })
	for i := range p.Roles {
		slices.Sort(p.Roles[i].Permissions)
	}
	slices.SortFunc(p.Members, func(a, b authorization.RoleMember) int { return cmp.Compare(a.UserID, b.UserID) })
	for i := range p.Members {
		slices.Sort(p.Members[i].RoleIDs)
	}
	slices.SortFunc(p.Channels, func(a, b authorization.ChannelPolicy) int { return cmp.Compare(a.ChannelID, b.ChannelID) })
	for i := range p.Channels {
		slices.SortFunc(p.Channels[i].Overrides, func(a, b authorization.RoleOverride) int {
			return cmp.Or(cmp.Compare(a.RoleID, b.RoleID), cmp.Compare(a.UserID, b.UserID), cmp.Compare(a.Capability, b.Capability))
		})
	}
	data, err := json.Marshal(p)
	must(err)
	return string(data)
}

func snapshotContains(snapshot broadcast.TreeSnapshot, clientID string, channelID int64) bool {
	if channelID == 0 {
		for _, m := range snapshot.UnassignedClients {
			if m != nil && m.ClientID == clientID && m.ChannelID == 0 {
				return true
			}
		}
		return false
	}
	var visit func([]*broadcast.ChannelNode) bool
	visit = func(nodes []*broadcast.ChannelNode) bool {
		for _, node := range nodes {
			if node == nil {
				continue
			}
			if node.ChannelID == channelID {
				for _, m := range node.Clients {
					if m != nil && m.ClientID == clientID && m.ChannelID == channelID {
						return true
					}
				}
			}
			if visit(node.Children) {
				return true
			}
		}
		return false
	}
	return visit(snapshot.RootChannels)
}

func main() {
	flag.Parse()
	if *verify != "" {
		runVerify(*verify)
		return
	}
	if inDir := os.Getenv("NOXA_GOLDEN_IN"); inDir != "" {
		writeGoNaclVectors(inDir)
	}

	tmp, err := os.MkdirTemp("", "golden-cmd-e2e-*")
	must(err)
	defer func() { _ = os.RemoveAll(tmp) }()

	bin := filepath.Join(tmp, "noxa-e2e")
	if runtime.GOOS == "windows" {
		bin += ".exe"
	}
	if out, err := exec.Command("go", "build", "-buildvcs=false", "-o", bin, "./cmd/e2e").CombinedOutput(); err != nil {
		panic(string(out))
	}

	baseCreds := []string{
		"-alice-uid", "a-uid", "-alice-pass", "a-pass",
		"-bob-uid", "b-uid", "-bob-pass", "b-pass",
		"-admin-uid", "adm-uid", "-admin-pass", "adm-pass",
	}

	type cliCase struct {
		name string
		args []string
		env  []string
	}
	cliCases := []cliCase{
		{"help_short", []string{"-h"}, nil},
		{"help_long", []string{"-help"}, nil},
		{"unknown_flag", []string{"-unknown"}, nil},
		{"bad_flag_syntax", []string{"---addr", "127.0.0.1:12333"}, nil},
		{"missing_arg", []string{"-alice-uid"}, nil},
		{"invalid_payload_val", []string{"-file-payload", "notanint"}, nil},
		{"missing_alice_uid", nil, nil},
		{"missing_alice_pass", []string{"-alice-uid", "a"}, nil},
		{"explicit_empty_pass_beats_env", []string{"-alice-uid", "a", "-alice-pass="}, []string{"E2E_ALICE_PASS=fromenv"}},
		{"env_fills_alice_pass", []string{"-alice-uid", "a"}, []string{"E2E_ALICE_PASS=fromenv"}},
		{"missing_bob_pass", []string{"-alice-uid", "a", "-alice-pass", "p", "-bob-uid", "b"}, nil},
		{"missing_admin_uid", []string{"-alice-uid", "a", "-alice-pass", "p", "-bob-uid", "b", "-bob-pass", "p"}, nil},
		{"missing_admin_pass", []string{"-alice-uid", "a", "-alice-pass", "p", "-bob-uid", "b", "-bob-pass", "p", "-admin-uid", "adm"}, nil},
		{"multiple_tls_modes", []string{"-tls", "-tls-insecure"}, nil},
		{"tls_insecure_remote", []string{"-addr", "192.0.2.1:12333", "-tls-insecure"}, nil},
		{"tls_bad_fp", []string{"-tls-fingerprint", "bad"}, nil},
		{"tls_verify_missing_host", []string{"-addr", ":12333", "-tls"}, nil},
		{"profile_invalid_model", append(slices.Clone(baseCreds), "-authorization-model", "typo"), nil},
		{"profile_chaos_rejected", append(slices.Clone(baseCreds), "-chaos"), nil},
		{"profile_payload_zero", append(slices.Clone(baseCreds), "-file-payload", "0"), nil},
		{"profile_payload_too_large", append(slices.Clone(baseCreds), "-file-payload", strconv.Itoa(16<<20+1)), nil},
	}

	for _, tc := range cliCases {
		cmd := exec.Command(bin, tc.args...)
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

	// ServerQuery escape / unescape.
	for _, s := range []string{
		"plain",
		"p a\\ss\nword",
		"space slash / backslash \\ newline\n cr\r tab\t | pipe",
	} {
		esc := queryEscaper.Replace(s)
		unesc, err := unescapeQuery(esc)
		must(err)
		if unesc != s {
			panic("roundtrip mismatch")
		}
		fmt.Printf("qesc\t%s\t%s\n", hs(s), hs(esc))
	}
	for _, bad := range []string{`abc\`, `abc\x`} {
		_, err := unescapeQuery(bad)
		fmt.Printf("qunesc_err\t%s\t%s\n", hs(bad), hs(err.Error()))
	}

	// ServerQuery timeouts.
	for _, cmd := range []string{
		"rolechange data={}",
		"channelchange data={}",
		"rolelist",
		"rolemembers data={}",
		"accesscheck data={}",
		"channelquery data={}",
		"login client_login_name=rolechange",
	} {
		fmt.Printf("qtimeout\t%s\t%d\n", hs(cmd), int(queryTimeout(cmd)/time.Second))
	}

	// ServerQuery command formatting for role/channel/access requests.
	qCmds := []struct {
		name string
		req  any
	}{
		{"rolelist", nil},
		{"channelquery", netproto.RoleChannelQuery{Kind: authorization.ChannelCreate}},
		{"accesscheck", netproto.AccessCheck{UserID: 3, ChannelID: 7, Capability: authorization.SendMessages, ExpectedRevision: 5}},
		{"rolechange", authorization.RoleChange{Kind: authorization.RoleDelete, ExpectedRevision: 5, RoleID: 42}},
	}
	for _, qc := range qCmds {
		line := qc.name
		if qc.req != nil {
			b, err := json.Marshal(qc.req)
			must(err)
			line += " data=" + queryEscaper.Replace(string(b))
		}
		fmt.Printf("qcmd\t%s\t%s\n", qc.name, hs(line))
	}

	// Canonical role policy normalization (shuffled vs normalized).
	p1 := authorization.RolePolicy{
		Revision:   1,
		OwnerID:    1,
		EveryoneID: 10,
		Roles: []authorization.Role{
			{ID: 10, Name: "@everyone", Position: 0, Permissions: []authorization.Capability{authorization.SendMessages, authorization.ViewChannel, authorization.ReadHistory, authorization.Connect}},
			{ID: 30, Name: "higher", Position: 20},
			{ID: 20, Name: "lower", Position: 10},
		},
		Members: []authorization.RoleMember{
			{UserID: 5, RoleIDs: []int64{30, 20}},
			{UserID: 2, RoleIDs: []int64{20}},
		},
		Channels: []authorization.ChannelPolicy{
			{
				ChannelID: 9,
				Overrides: []authorization.RoleOverride{
					{UserID: 3, Capability: authorization.SendMessages, Effect: authorization.Allow},
					{RoleID: 10, Capability: authorization.SendMessages, Effect: authorization.Deny},
				},
			},
			{ChannelID: 4},
		},
	}
	fmt.Printf("canonical_policy\t%s\n", hs(canonicalPolicy(p1)))

	// Snapshot membership matching.
	snap := broadcast.TreeSnapshot{
		UnassignedClients: []*broadcast.ClientInfo{{ClientID: "lobby", ChannelID: 0}},
		RootChannels: []*broadcast.ChannelNode{
			{
				Channel: state.Channel{ChannelID: 1},
				Clients: []*broadcast.ClientInfo{{ClientID: "c1", ChannelID: 1}},
				Children: []*broadcast.ChannelNode{
					{
						Channel: state.Channel{ChannelID: 2},
						Clients: []*broadcast.ClientInfo{{ClientID: "c2", ChannelID: 2}},
					},
				},
			},
		},
	}
	for _, sc := range []struct {
		cid string
		ch  int64
	}{
		{"lobby", 0},
		{"c1", 0},
		{"c1", 1},
		{"c2", 2},
		{"c1", 2},
		{"missing", 1},
	} {
		fmt.Printf("snap_member\t%s\t%d\t%t\n", sc.cid, sc.ch, snapshotContains(snap, sc.cid, sc.ch))
	}

	// File-transfer address resolution.
	for _, fa := range []struct {
		ctrl, fb string
		port     int
	}{
		{"127.0.0.1:12333", "127.0.0.1:12336", 19000},
		{"[::1]:12333", "127.0.0.1:12336", 19000},
		{"127.0.0.1:12333", "127.0.0.1:12336", 0},
	} {
		got := fa.fb
		if fa.port != 0 {
			if host, _, err := net.SplitHostPort(fa.ctrl); err == nil {
				got = net.JoinHostPort(host, strconv.Itoa(fa.port))
			}
		}
		fmt.Printf("ft_addr\t%s\t%s\t%d\t%s\n", fa.ctrl, fa.fb, fa.port, got)
	}
}
