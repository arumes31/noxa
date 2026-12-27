//go:build ignore

// Drives internal/e2ee/ratchet and prints its answers, one call per line with
// tabs between fields. Leaves Go-created accounts/sessions/envelopes in
// NOXA_GOLDEN_IN for noxa-e2ee-ratchet to decrypt, and with -verify reads back
// what noxa-e2ee-ratchet wrote to NOXA_GOLDEN_OUT and decrypts it in Go's
// core.wasm.
//
// Run from the repository root: go run rust/golden/e2ee-ratchet/gen.go
package main

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"noxa/internal/e2ee/ratchet"
)

type goArtifact struct {
	Key               string            `json:"key"`
	AliceAccount      string            `json:"alice_account"`
	AliceIdentity     string            `json:"alice_identity"`
	BobAccount        string            `json:"bob_account"`
	BobIdentity       string            `json:"bob_identity"`
	OutboundEnvelope  *ratchet.Envelope `json:"outbound_envelope"`
	OutboundSession   string            `json:"outbound_session"`
	OutboundSessionID string            `json:"outbound_session_id"`
	ReplySession      string            `json:"reply_session"`
	ReplyEnvelope     *ratchet.Envelope `json:"reply_envelope"`
}

type rustArtifact struct {
	Key               string            `json:"key"`
	AliceAccount      string            `json:"alice_account"`
	AliceIdentity     string            `json:"alice_identity"`
	BobAccount        string            `json:"bob_account"`
	BobIdentity       string            `json:"bob_identity"`
	BobOTK            string            `json:"bob_otk"`
	OutboundEnvelope  *ratchet.Envelope `json:"outbound_envelope"`
	OutboundSession   string            `json:"outbound_session"`
	OutboundSessionID string            `json:"outbound_session_id"`
	ReplyEnvelope     *ratchet.Envelope `json:"reply_envelope"`
	InboundAccount    string            `json:"inbound_account"`
}

func main() {
	verify := flag.String("verify", "", "verify Rust-generated ratchet artifacts in this directory")
	flag.Parse()

	ctx := context.Background()
	eng, err := ratchet.New(ctx)
	if err != nil {
		panic(err)
	}
	defer func() { _ = eng.Close(ctx) }()

	if *verify != "" {
		raw, err := os.ReadFile(filepath.Join(*verify, "rust_ratchet.json"))
		if err != nil {
			panic(err)
		}
		var art rustArtifact
		if err := json.Unmarshal(raw, &art); err != nil {
			panic(err)
		}
		key, err := base64.StdEncoding.DecodeString(art.Key)
		if err != nil {
			panic(err)
		}
		// 1. Go decrypts Rust's outbound prekey envelope using Rust's Bob account.
		inb, err := eng.Apply(ctx, ratchet.Request{
			Op:           ratchet.Inbound,
			Key:          key,
			Account:      art.BobAccount,
			PeerIdentity: art.AliceIdentity,
			Binding:      &art.OutboundEnvelope.Binding,
			Envelope:     art.OutboundEnvelope,
		})
		if err != nil {
			panic("Go inbound on Rust artifact failed: " + err.Error())
		}
		if inb.Plaintext != "hello from rust" || inb.SessionID != art.OutboundSessionID {
			panic(fmt.Sprintf("Go inbound mismatch: %q %q", inb.Plaintext, inb.SessionID))
		}
		// 2. Go decrypts Rust's reply envelope using Rust's Alice outbound session.
		dec, err := eng.Apply(ctx, ratchet.Request{
			Op:       ratchet.Decrypt,
			Key:      key,
			Session:  art.OutboundSession,
			Binding:  &art.ReplyEnvelope.Binding,
			Envelope: art.ReplyEnvelope,
		})
		if err != nil {
			panic("Go decrypt on Rust reply failed: " + err.Error())
		}
		if dec.Plaintext != "reply from rust" {
			panic("Go decrypt plaintext mismatch: " + dec.Plaintext)
		}
		// 3. Go retires the unused second prekey on Rust's Bob inbound account.
		if _, err := eng.Apply(ctx, ratchet.Request{
			Op:         ratchet.RetirePreKey,
			Key:        key,
			Account:    art.InboundAccount,
			OneTimeKey: art.BobOTK,
		}); err != nil {
			panic("Go retire_prekey on Rust account failed: " + err.Error())
		}
		return
	}

	// 1. Constants.
	fmt.Printf("const\t%s\t%d\t%d\t%d\t%d\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n",
		ratchet.Version, ratchet.MaxInput, ratchet.MaxOutput, ratchet.MaxPlaintext, ratchet.MaxPreKeys,
		ratchet.NewAccount, ratchet.PreKeys, ratchet.RetirePreKey,
		ratchet.Outbound, ratchet.Inbound, ratchet.Encrypt, ratchet.Decrypt)

	// 2. Error cases.
	key := make([]byte, 32)
	for i := range key {
		key[i] = 7
	}
	validBinding := ratchet.Binding{
		Server: "s", Conversation: "c", Sender: "a", SenderDevice: "d1",
		Recipient: "b", RecipientDevice: "d2", MessageID: "m1", Purpose: "message",
	}
	errCases := []struct {
		name string
		req  ratchet.Request
	}{
		{"short_key", ratchet.Request{Op: ratchet.NewAccount, Key: make([]byte, 16), Count: 1}},
		{"plaintext_too_large", ratchet.Request{Op: ratchet.Encrypt, Key: key, Plaintext: strings.Repeat("a", ratchet.MaxPlaintext+1)}},
		{"request_too_large", ratchet.Request{Op: ratchet.PreKeys, Key: key, Account: strings.Repeat("x", ratchet.MaxInput), Count: 1}},
		{"unsupported_op", ratchet.Request{Op: "bogus", Key: key}},
		{"count_zero", ratchet.Request{Op: ratchet.NewAccount, Key: key, Count: 0}},
		{"count_101", ratchet.Request{Op: ratchet.NewAccount, Key: key, Count: 101}},
		{"bad_account", ratchet.Request{Op: ratchet.PreKeys, Key: key, Account: "not-a-pickle", Count: 1}},
		{"bad_session", ratchet.Request{Op: ratchet.Encrypt, Key: key, Session: "not-a-pickle", Binding: &validBinding}},
		{"missing_envelope_inbound", ratchet.Request{Op: ratchet.Inbound, Key: key, Binding: &validBinding}},
		{"bad_binding_purpose", func() ratchet.Request {
			b := validBinding
			b.Purpose = "other"
			return ratchet.Request{Op: ratchet.Inbound, Key: key, Binding: &b}
		}()},
		{"bad_binding_ctrl", func() ratchet.Request {
			b := validBinding
			b.Server = "bad\nserver"
			return ratchet.Request{Op: ratchet.Inbound, Key: key, Binding: &b}
		}()},
		{"bad_binding_len", func() ratchet.Request {
			b := validBinding
			b.MessageID = strings.Repeat("x", 257)
			return ratchet.Request{Op: ratchet.Inbound, Key: key, Binding: &b}
		}()},
		{"bad_envelope_msg_json", ratchet.Request{
			Op: ratchet.Inbound, Key: key, Binding: &validBinding,
			Envelope: &ratchet.Envelope{Version: ratchet.Version, SessionID: "s", Binding: validBinding, Message: json.RawMessage(`{"NotOlm":1}`)},
		}},
		{"bad_envelope_version", ratchet.Request{
			Op: ratchet.Inbound, Key: key, Binding: &validBinding,
			Envelope: &ratchet.Envelope{Version: "wrong-v", SessionID: "s", Binding: validBinding, Message: json.RawMessage(`{"type":1,"body":"AwoguUoOgkrHYdOyVmic4HxkufyRVOYnUicuuzWC9kJDeCYQACLgAkYsbf2Sd6WirWgtUQu9Tqc7dnahjGCXH7hojv8asFT69QnFjOJXyajaydayNTHIpQRgUvc4lPvMv9yyONYzuHozLeF1C0rTqzoJT3D36BQuObqMJglkYpTNDrKXdkh+Q0P3e4y3ATVvi8omneITthbz+060Dxs+sh6NitTpBvlrCkyRNNu05JRnJusnSRTMrAkmC6xHbY3yPDfYxerfy0hjjzvmPonRmCwu25dI25UCijtOtn94U4NwHkLc3kaZyUWV7h9DcpZEUQ0b7YjYPGWouMV+AXU62FKGoqSX9CaXql5mkLCzP1rNRk8TUXf4+bmxU3JUQB/ExGnNdcrnqJPc45nQxuxD/Owlpeo37nShbWH25Ce0vtYvZqjJwVVfP6mSwpzCLgPwfIYZ06sEoJgDOmMprzEnElN7+5N3UrDR9mlrt8ZRngkgovmBVKnt2sltLCQHwul4JsI8UOjvDI6oh6gPiFoREw"}`)},
		}},
		{"expected_prekey_message", ratchet.Request{
			Op: ratchet.Inbound, Key: key, Binding: &validBinding,
			Envelope: &ratchet.Envelope{Version: ratchet.Version, SessionID: "s", Binding: validBinding, Message: json.RawMessage(`{"type":1,"body":"AwoguUoOgkrHYdOyVmic4HxkufyRVOYnUicuuzWC9kJDeCYQACLgAkYsbf2Sd6WirWgtUQu9Tqc7dnahjGCXH7hojv8asFT69QnFjOJXyajaydayNTHIpQRgUvc4lPvMv9yyONYzuHozLeF1C0rTqzoJT3D36BQuObqMJglkYpTNDrKXdkh+Q0P3e4y3ATVvi8omneITthbz+060Dxs+sh6NitTpBvlrCkyRNNu05JRnJusnSRTMrAkmC6xHbY3yPDfYxerfy0hjjzvmPonRmCwu25dI25UCijtOtn94U4NwHkLc3kaZyUWV7h9DcpZEUQ0b7YjYPGWouMV+AXU62FKGoqSX9CaXql5mkLCzP1rNRk8TUXf4+bmxU3JUQB/ExGnNdcrnqJPc45nQxuxD/Owlpeo37nShbWH25Ce0vtYvZqjJwVVfP6mSwpzCLgPwfIYZ06sEoJgDOmMprzEnElN7+5N3UrDR9mlrt8ZRngkgovmBVKnt2sltLCQHwul4JsI8UOjvDI6oh6gPiFoREw"}`)},
		}},
	}
	for _, tc := range errCases {
		_, err := eng.Apply(ctx, tc.req)
		msg := "ok"
		if err != nil {
			msg = err.Error()
		}
		fmt.Printf("err\t%s\t%s\n", tc.name, msg)
	}

	// 3. Committed interop vector.
	vecRaw, err := os.ReadFile("internal/e2ee/ratchet/testdata/interop-vector.json")
	if err != nil {
		panic(err)
	}
	var vec struct {
		Inbound ratchet.Request `json:"inbound"`
		Decrypt ratchet.Request `json:"decrypt"`
	}
	if err := json.Unmarshal(vecRaw, &vec); err != nil {
		panic(err)
	}
	r1, err := eng.Apply(ctx, vec.Inbound)
	if err != nil {
		panic(err)
	}
	r2, err := eng.Apply(ctx, vec.Decrypt)
	if err != nil {
		panic(err)
	}
	fmt.Printf("interop_vector\t%s\t%s\t%s\t%s\n", r1.SessionID, r1.Plaintext, r2.SessionID, r2.Plaintext)

	// 4. Fresh Go-created handoff written to NOXA_GOLDEN_IN for Rust to decrypt.
	hkey := make([]byte, 32)
	hkey[0] = 55
	alice, err := eng.Apply(ctx, ratchet.Request{Op: ratchet.NewAccount, Key: hkey, Count: 1})
	if err != nil {
		panic(err)
	}
	bob, err := eng.Apply(ctx, ratchet.Request{Op: ratchet.NewAccount, Key: hkey, Count: 1})
	if err != nil {
		panic(err)
	}
	b1 := ratchet.Binding{
		Server: "golden-server", Conversation: "alice:bob",
		Sender: "alice", SenderDevice: "a1", Recipient: "bob", RecipientDevice: "b1",
		MessageID: "m1", Purpose: "message",
	}
	out, err := eng.Apply(ctx, ratchet.Request{
		Op: ratchet.Outbound, Key: hkey, Account: alice.Account,
		PeerIdentity: bob.Bundle.Identity, OneTimeKey: bob.Bundle.OneTimeKeys[0].Key,
		Binding: &b1, Plaintext: "hello from go",
	})
	if err != nil {
		panic(err)
	}
	inb, err := eng.Apply(ctx, ratchet.Request{
		Op: ratchet.Inbound, Key: hkey, Account: bob.Account,
		PeerIdentity: alice.Bundle.Identity, Binding: &b1, Envelope: out.Envelope,
	})
	if err != nil {
		panic(err)
	}
	b2 := ratchet.Binding{
		Server: "golden-server", Conversation: "alice:bob",
		Sender: "bob", SenderDevice: "b1", Recipient: "alice", RecipientDevice: "a1",
		MessageID: "m2", Purpose: "delete",
	}
	rep, err := eng.Apply(ctx, ratchet.Request{
		Op: ratchet.Encrypt, Key: hkey, Session: inb.Session,
		Binding: &b2, Plaintext: "reply from go",
	})
	if err != nil {
		panic(err)
	}
	if inDir := os.Getenv("NOXA_GOLDEN_IN"); inDir != "" {
		art := goArtifact{
			Key:               base64.StdEncoding.EncodeToString(hkey),
			AliceAccount:      alice.Account,
			AliceIdentity:     alice.Bundle.Identity,
			BobAccount:        bob.Account,
			BobIdentity:       bob.Bundle.Identity,
			OutboundEnvelope:  out.Envelope,
			OutboundSession:   out.Session,
			OutboundSessionID: out.SessionID,
			ReplySession:      rep.Session,
			ReplyEnvelope:     rep.Envelope,
		}
		data, err := json.MarshalIndent(art, "", "  ")
		if err != nil {
			panic(err)
		}
		if err := os.WriteFile(filepath.Join(inDir, "go_ratchet.json"), data, 0600); err != nil {
			panic(err)
		}
	}
	fmt.Printf("go_handoff\t%s\t%s\tok\n", inb.Plaintext, "reply from go")
}
