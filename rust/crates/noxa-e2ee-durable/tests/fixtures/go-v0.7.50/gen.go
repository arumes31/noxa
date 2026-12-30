//go:build ignore

// Generates the fixtures in this directory with the original Go store and
// ratchet engine. All data is synthetic. The Go sources were removed from the
// repository, so copy it into an extracted tree of 3e275935~1 and run it there:
//
//	go run gen.go <output directory>
//	go run gen.go -refuse <redb file> # the Go client must reject it
package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	bolt "go.etcd.io/bbolt"

	"noxa/internal/e2ee/durable"
	"noxa/internal/e2ee/ratchet"
)

func must[T any](v T, err error) T {
	check(err)
	return v
}

func check(err error) {
	if err != nil {
		panic(err)
	}
}

type party struct {
	name     string
	store    *durable.Store
	account  string
	identity string
	session  string
}

var (
	ctx  = context.Background()
	core = must(ratchet.New(ctx))
)

func ref(kind, id string) durable.Ref { return durable.Ref{Kind: kind, ID: id} }

func binding(from, to, id string) *ratchet.Binding {
	return &ratchet.Binding{Server: "server", Conversation: "alice:bob", Sender: from, SenderDevice: from + "-dev",
		Recipient: to, RecipientDevice: to + "-dev", MessageID: id, Purpose: "message"}
}

func peerContext(p *party) durable.SessionContext {
	return durable.SessionContext{LocalAccountID: "local", LocalEpoch: 1, PeerEpoch: 1, PeerPrincipal: p.name,
		PeerDevice: p.name + "-dev", PeerIdentity: p.identity, Scope: durable.DevicePairScope, Protocol: "noxa-olm-v1"}
}

func newParty(dir, name string, seed byte) *party {
	key := []byte(strings.Repeat(string(rune(seed)), 32))
	p := &party{name: name, store: must(durable.Open(dir, durable.Namespace{Server: "server", Principal: name, Device: name + "-dev"}, durable.IdentityProtection(key), 0))}
	acc := must(core.Apply(ctx, ratchet.Request{Op: ratchet.NewAccount, Key: p.store.CoreKey(), Count: 1}))
	p.account, p.identity = acc.Account, acc.Bundle.Identity
	otk := acc.Bundle.OneTimeKeys[0]
	must(p.store.CommitPublication(must(p.store.Read(ref(durable.Account, "local"))), "pub", []byte(acc.Account), []byte("signed"),
		map[string]durable.OTKObligation{otk.ID: {PublicationID: "pub", KeyID: otk.ID, PublicKey: otk.Key, ExpiresAt: 1900000000}}))
	return p
}

// send encrypts and durably commits one message.
func send(p, to *party, id, text string, req ratchet.Request) *ratchet.Envelope {
	req.Key, req.Binding, req.Plaintext = p.store.CoreKey(), binding(p.name, to.name, id), text
	out := must(core.Apply(ctx, req))
	must(p.store.CommitSend(must(p.store.Read(ref(durable.Trust, to.name), ref(durable.Session, "dm"))), id, []durable.SendCandidate{{
		SessionID: "dm", TrustID: to.name, State: []byte(out.Session), Envelope: must(json.Marshal(out.Envelope)), Context: peerContext(to),
	}}, []byte(text)))
	p.session = out.Session
	return out.Envelope
}

func generate(outDir string) {
	tmp := must(os.MkdirTemp("", "go-store-*"))
	alice, bob := newParty(filepath.Join(tmp, "alice"), "alice", 'A'), newParty(filepath.Join(tmp, "bob"), "bob", 'B')
	check(alice.store.SetTrust(must(alice.store.Read(ref(durable.Trust, "bob"))), "bob", []byte("verified"), false))
	check(bob.store.SetTrust(must(bob.store.Read(ref(durable.Trust, "alice"))), "alice", []byte("verified"), false))

	obligation := must(bob.store.PendingRefs(durable.Obligation, "", 1))[0]
	var otk durable.OTKObligation
	check(json.Unmarshal(must(bob.store.Read(obligation)).Records[obligation].Data, &otk))

	first := send(alice, bob, "m1", "hello bob", ratchet.Request{Op: ratchet.Outbound, Account: alice.account, PeerIdentity: bob.identity, OneTimeKey: otk.PublicKey})
	check(alice.store.Ack(must(alice.store.Read(ref(durable.Outbox, "m1"))), "m1"))
	in := must(core.Apply(ctx, ratchet.Request{Op: ratchet.Inbound, Key: bob.store.CoreKey(), Account: bob.account, PeerIdentity: alice.identity, Binding: binding("alice", "bob", "m1"), Envelope: first}))
	must(bob.store.CommitReceive(must(bob.store.Read(ref(durable.Trust, "alice"), ref(durable.Session, "dm"), ref(durable.Account, "local"), obligation)), "m1", durable.ReceiveCandidate{
		SessionID: "dm", TrustID: "alice", Session: []byte(in.Session), Account: []byte(in.Account), Archive: []byte(in.Plaintext),
		Envelope: must(json.Marshal(first)), ConsumedOTK: obligation.ID, Context: peerContext(alice)}))
	bob.session = in.Session

	// Larger than one page, so bbolt writes overflow pages.
	reply := send(bob, alice, "m2", "long reply "+strings.Repeat("x", 9000), ratchet.Request{Op: ratchet.Encrypt, Session: bob.session})
	in = must(core.Apply(ctx, ratchet.Request{Op: ratchet.Decrypt, Key: alice.store.CoreKey(), Session: alice.session, Binding: binding("bob", "alice", "m2"), Envelope: reply}))
	must(alice.store.CommitReceive(must(alice.store.Read(ref(durable.Trust, "bob"), ref(durable.Session, "dm"))), "m2", durable.ReceiveCandidate{
		SessionID: "dm", TrustID: "bob", Session: []byte(in.Session), Archive: []byte(in.Plaintext), Envelope: must(json.Marshal(reply)), Context: peerContext(bob)}))
	alice.session = in.Session

	// Enough records for branch pages, and deletions for a used freelist.
	for i := range 60 {
		id := fmt.Sprintf("friend-%02d <&>", i)
		check(alice.store.SetTrust(must(alice.store.Read(ref(durable.Trust, id))), id, []byte(strings.Repeat("verified ", 20)), i%7 == 0))
	}
	// Never acknowledged by the server: must still be pending after the import.
	pending := send(alice, bob, "m3", "are you there?", ratchet.Request{Op: ratchet.Encrypt, Session: alice.session})
	// Sent by Bob, not yet received by Alice.
	next := send(bob, alice, "m4", "after the upgrade", ratchet.Request{Op: ratchet.Encrypt, Session: bob.session})

	records := map[string]string{}
	aliceCount, _ := must2(alice.store.Usage())
	bobCount, _ := must2(bob.store.Usage())
	check(alice.store.Close())
	check(bob.store.Close())
	for _, name := range []string{"alice", "bob"} {
		files := must(filepath.Glob(filepath.Join(tmp, name, "*.db")))
		records[name] = filepath.Base(files[0])
		check(os.WriteFile(filepath.Join(outDir, name+".bbolt"), must(os.ReadFile(files[0])), 0o644))
	}
	// A Go client that stopped before its first commit leaves such a file.
	empty := filepath.Join(outDir, "empty.bbolt")
	_ = os.Remove(empty)
	check(must(bolt.Open(empty, 0o644, nil)).Close())
	check(os.WriteFile(filepath.Join(outDir, "expected.json"), append(must(json.Marshal(map[string]any{
		"files": records, "alice_records": aliceCount, "bob_records": bobCount, "pending": pending, "next": next,
	})), '\n'), 0o644))
}

func must2[A, B any](a A, b B, err error) (A, B) {
	check(err)
	return a, b
}

func main() {
	if os.Args[1] == "-refuse" {
		before := must(os.ReadFile(os.Args[2]))
		db, err := bolt.Open(os.Args[2], 0o600, &bolt.Options{Timeout: time.Second})
		if err == nil {
			_ = db.Close()
			panic(errors.New("the Go client opened an imported store"))
		}
		if string(before) != string(must(os.ReadFile(os.Args[2]))) {
			panic(errors.New("the Go client changed an imported store"))
		}
		fmt.Println("refused:", err)
		return
	}
	generate(os.Args[1])
}
