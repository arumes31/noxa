//go:build ignore

// Drives internal/e2ee/durable and prints its deterministic answers, one check
// per line with tabs between fields. Writes Go-created signed bundles, resets,
// receipts, key closures, manifests, and Olm envelopes to NOXA_GOLDEN_IN for
// noxa-e2ee-durable to verify and commit, and with -verify reads back what
// noxa-e2ee-durable wrote to NOXA_GOLDEN_OUT and commits/verifies it in Go.
//
// Run from the repository root: go run rust/golden/e2ee-durable/gen.go
package main

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	"noxa/internal/e2ee/admission"
	"noxa/internal/e2ee/durable"
	"noxa/internal/e2ee/olmdir"
	"noxa/internal/e2ee/ratchet"
)

type interopArtifact struct {
	Server           string              `json:"server"`
	Principal        string              `json:"principal"`
	Device           string              `json:"device"`
	Peer             string              `json:"peer"`
	PeerDevice       string              `json:"peer_device"`
	CoreKey          string              `json:"core_key"`
	BobAccount       string              `json:"bob_account"`
	BobIdentity      string              `json:"bob_identity"`
	BobOTKID         string              `json:"bob_otk_id"`
	BobOTKKey        string              `json:"bob_otk_key"`
	AliceIdentity    string              `json:"alice_identity"`
	AliceSigning     string              `json:"alice_signing,omitempty"`
	Manifest         admission.Manifest  `json:"manifest"`
	Parts            [][]byte            `json:"parts"`
	Envelope         []byte              `json:"envelope"`
	SessionID        string              `json:"session_id"`
	ClaimID          string              `json:"claim_id"`
	Receipt          admission.Receipt   `json:"receipt"`
	FreshAccount     string              `json:"fresh_account"`
	TransitionBundle olmdir.Bundle       `json:"transition_bundle"`
	TransitionReset  olmdir.Reset        `json:"transition_reset"`
	ResetReceipt     olmdir.ResetReceipt `json:"reset_receipt"`
	KeyClosure       durable.KeyClosure  `json:"key_closure"`
	ClosureKeyID     string              `json:"closure_key_id"`
	ClosurePubKey    string              `json:"closure_pub_key"`
	RetiredAccount   string              `json:"retired_account"`
}

func errTag(err error) string {
	switch {
	case err == nil:
		return "ok"
	case errors.Is(err, durable.ErrConflict):
		return "conflict"
	case errors.Is(err, durable.ErrFenced):
		return "fenced"
	case errors.Is(err, durable.ErrRevoked):
		return "revoked"
	case errors.Is(err, durable.ErrCorrupt):
		return "corrupt"
	case errors.Is(err, durable.ErrExhausted):
		return "exhausted"
	case errors.Is(err, durable.ErrInvalid):
		return "invalid"
	case errors.Is(err, durable.ErrInUse):
		return "in_use"
	case errors.Is(err, durable.ErrUnavailable):
		return "unavailable"
	default:
		return "other:" + err.Error()
	}
}

func mustJSON(v any) []byte {
	b, err := json.Marshal(v)
	if err != nil {
		panic(err)
	}
	return b
}

func verifyRustArtifact(dir string) {
	raw, err := os.ReadFile(filepath.Join(dir, "rust_durable.json"))
	if err != nil {
		panic(err)
	}
	var art interopArtifact
	if err := json.Unmarshal(raw, &art); err != nil {
		panic(err)
	}
	coreKey, err := base64.StdEncoding.DecodeString(art.CoreKey)
	if err != nil {
		panic(err)
	}
	ctx := context.Background()
	eng, err := ratchet.New(ctx)
	if err != nil {
		panic(err)
	}
	defer func() { _ = eng.Close(ctx) }()

	// 1. Go decrypts Rust's Olm envelope inside CommitReceive on Bob's store.
	var env ratchet.Envelope
	if err := json.Unmarshal(art.Envelope, &env); err != nil {
		panic(err)
	}
	inb, err := eng.Apply(ctx, ratchet.Request{
		Op:           ratchet.Inbound,
		Key:          coreKey,
		Account:      art.BobAccount,
		PeerIdentity: art.AliceIdentity,
		Binding:      &env.Binding,
		Envelope:     &env,
	})
	if err != nil {
		panic("Go inbound decrypt of Rust envelope failed: " + err.Error())
	}
	if inb.Plaintext != "hello from rust durable" {
		panic("Go inbound plaintext mismatch: " + inb.Plaintext)
	}

	tmpDir, err := os.MkdirTemp("", "noxa-golden-durable-verify-*")
	if err != nil {
		panic(err)
	}
	defer func() { _ = os.RemoveAll(tmpDir) }()

	// 2. Bob's Go durable store commits publication + receives Rust's envelope.
	bobNS := durable.Namespace{Server: art.Server, Principal: art.Peer, Device: art.PeerDevice}
	bobStore, err := durable.Open(filepath.Join(tmpDir, "bob"), bobNS, durable.IdentityProtection(bytes.Repeat([]byte{3}, 32)), 0)
	if err != nil {
		panic(err)
	}
	defer func() { _ = bobStore.Close() }()
	sn, err := bobStore.Read(durable.Ref{Kind: durable.Account, ID: "local"}, durable.Ref{Kind: durable.Trust, ID: art.Principal})
	if err != nil {
		panic(err)
	}
	if err := bobStore.SetTrust(sn, art.Principal, []byte("verified-alice"), false); err != nil {
		panic(err)
	}
	sn, _ = bobStore.Read(durable.Ref{Kind: durable.Account, ID: "local"})
	if _, err := bobStore.CommitPublication(sn, "pub-bob", []byte(art.BobAccount), []byte("bob-signed"), map[string]durable.OTKObligation{
		art.BobOTKID: {PublicationID: "pub-bob", KeyID: art.BobOTKID, PublicKey: art.BobOTKKey, ExpiresAt: 1900000000},
	}); err != nil {
		panic(err)
	}
	sn, _ = bobStore.Read(
		durable.Ref{Kind: durable.Trust, ID: art.Principal},
		durable.Ref{Kind: durable.Session, ID: durable.SessionRef(art.SessionID)},
		durable.Ref{Kind: durable.Account, ID: "local"},
		durable.Ref{Kind: durable.Obligation, ID: art.BobOTKID},
	)
	gotArchive, err := bobStore.CommitReceive(sn, "rust-msg-1", durable.ReceiveCandidate{
		SessionID:   durable.SessionRef(art.SessionID),
		TrustID:     art.Principal,
		Session:     []byte(inb.Session),
		Account:     []byte(inb.Account),
		Archive:     []byte(inb.Plaintext),
		Envelope:    art.Envelope,
		ConsumedOTK: art.BobOTKID,
		Context: durable.SessionContext{
			LocalAccountID: "local",
			LocalEpoch:     1,
			PeerEpoch:      1,
			PeerPrincipal:  art.Principal,
			PeerDevice:     art.Device,
			PeerIdentity:   art.AliceIdentity,
			Scope:          durable.DevicePairScope,
			Protocol:       "noxa-olm-v1",
		},
	})
	if err != nil || string(gotArchive) != "hello from rust durable" {
		panic(fmt.Sprintf("Go CommitReceive on Rust envelope failed: %q %v", gotArchive, err))
	}

	// 3. Alice's Go durable store verifies and commits Rust's Manifest, Parts,
	//    Receipt, KeyClosure, Reset, and ResetReceipt.
	aliceNS := durable.Namespace{Server: art.Server, Principal: art.Principal, Device: art.Device}
	aliceStore, err := durable.Open(filepath.Join(tmpDir, "alice"), aliceNS, durable.IdentityProtection(bytes.Repeat([]byte{4}, 32)), 0)
	if err != nil {
		panic(err)
	}
	defer func() { _ = aliceStore.Close() }()
	sn, _ = aliceStore.Read(durable.Ref{Kind: durable.Trust, ID: art.Peer})
	if err := aliceStore.SetTrust(sn, art.Peer, []byte("verified-bob"), false); err != nil {
		panic(err)
	}
	sn, _ = aliceStore.Read(durable.Ref{Kind: durable.Account, ID: "local"})
	if _, err := aliceStore.CommitPublication(sn, "pub-alice", []byte(art.BobAccount), []byte("alice-signed"), map[string]durable.OTKObligation{
		art.ClosureKeyID: {PublicationID: "pub-alice", KeyID: art.ClosureKeyID, PublicKey: art.ClosurePubKey, ExpiresAt: 1900000000},
	}); err != nil {
		panic(err)
	}
	// Verify Rust's KeyClosure proof digest matches Go's admission.Digest(encode(p)).
	sn, _ = aliceStore.Read(durable.Ref{Kind: durable.Account, ID: "local"}, durable.Ref{Kind: durable.Obligation, ID: art.ClosureKeyID})
	if err := aliceStore.RetireUnsubmittedKeys(sn, "local", []byte(art.RetiredAccount), map[string]durable.KeyClosure{
		art.ClosureKeyID: art.KeyClosure,
	}); err != nil {
		panic("Go RetireUnsubmittedKeys on Rust KeyClosure failed: " + err.Error())
	}
	// Verify Rust's frozen Manifest + Parts + Receipt.
	sn, _ = aliceStore.Read(
		durable.Ref{Kind: durable.Trust, ID: art.Peer},
		durable.Ref{Kind: durable.Session, ID: durable.SessionRef(art.SessionID)},
		durable.Ref{Kind: durable.Logical, ID: art.Manifest.LogicalID},
	)
	if _, err := aliceStore.CommitAttempt(sn, art.Manifest, art.Parts, []durable.SendCandidate{{
		SessionID: durable.SessionRef(art.SessionID),
		TrustID:   art.Peer,
		State:     []byte("rust-session-state"),
		Envelope:  art.Envelope,
		Context: durable.SessionContext{
			LocalAccountID: "local",
			LocalEpoch:     1,
			PeerEpoch:      1,
			PeerPrincipal:  art.Peer,
			PeerDevice:     art.PeerDevice,
			PeerIdentity:   art.BobIdentity,
			Scope:          durable.DevicePairScope,
			Protocol:       "noxa-olm-v1",
		},
		Claim: &durable.SessionClaim{ClaimID: art.ClaimID, ClaimUntil: 1900000000},
	}}, []byte("rust-archive")); err != nil {
		panic("Go CommitAttempt on Rust Manifest/Parts failed: " + err.Error())
	}
	aid := durable.AttemptID(art.Manifest)
	sn, _ = aliceStore.Read(durable.Ref{Kind: durable.Outbox, ID: aid}, durable.Ref{Kind: durable.Logical, ID: art.Manifest.LogicalID})
	if err := aliceStore.ApplyAttemptResult(sn, aid, art.Receipt); err != nil {
		panic("Go ApplyAttemptResult on Rust Receipt failed: " + err.Error())
	}
	// Verify Rust's signed Bundle + Reset + ResetReceipt signatures before committing.
	fixturePub := ed25519.NewKeyFromSeed(bytes.Repeat([]byte{43}, 32)).Public().(ed25519.PublicKey)
	if err := art.TransitionBundle.VerifyEvidence(fixturePub, art.Server, art.Principal, art.Device); err != nil {
		panic("Go Bundle.VerifyEvidence on Rust TransitionBundle failed: " + err.Error())
	}
	if err := art.TransitionReset.Verify(fixturePub, art.Server, art.Principal, art.Device, 1, art.AliceIdentity, art.AliceSigning); err != nil {
		panic("Go Reset.Verify on Rust TransitionReset failed: " + err.Error())
	}
	sn, _ = aliceStore.Read()
	tk := art.TransitionBundle.OneTimeKeys[0]
	if err := aliceStore.PrepareAccountTransition(sn, "epoch-2", []byte(art.FreshAccount), art.TransitionReset, art.TransitionBundle, map[string]durable.OTKObligation{
		"new-otk": {
			AccountID:     "epoch-2",
			AccountEpoch:  2,
			PublicationID: art.TransitionReset.TransitionID,
			KeyID:         tk.ID,
			PublicKey:     tk.Key,
			ExpiresAt:     art.TransitionBundle.ExpiresAt,
		},
	}); err != nil {
		panic("Go PrepareAccountTransition on Rust Reset/Bundle failed: " + err.Error())
	}
	sn, _ = aliceStore.Read(durable.Ref{Kind: durable.Transition, ID: art.TransitionReset.TransitionID})
	if err := aliceStore.PromoteAccount(sn, art.TransitionReset.TransitionID, art.ResetReceipt); err != nil {
		panic("Go PromoteAccount on Rust ResetReceipt failed: " + err.Error())
	}
}

func main() {
	verify := flag.String("verify", "", "verify Rust-generated durable artifacts in this directory")
	flag.Parse()
	if *verify != "" {
		verifyRustArtifact(*verify)
		return
	}

	// 1. Constants & error texts.
	fmt.Printf("const\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%d\t%d\t%d\t%d\t%d\t%d\n",
		durable.Account, durable.Session, durable.Trust, durable.Outbox, durable.Inbox,
		durable.Publication, durable.Claim, durable.Obligation, durable.Logical, durable.Transition,
		durable.DevicePairScope,
		durable.MaxFanout, durable.MaxReads, durable.MaxRecordBytes, durable.MaxBatchBytes,
		durable.MaxNamespaceBytes, durable.MaxRecords)

	fmt.Printf("errors\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n",
		durable.ErrConflict.Error(), durable.ErrFenced.Error(), durable.ErrRevoked.Error(),
		durable.ErrCorrupt.Error(), durable.ErrExhausted.Error(), durable.ErrInvalid.Error(),
		durable.ErrInUse.Error(), durable.ErrUnavailable.Error())

	fmt.Printf("helpers\t%s\t%s\n",
		durable.SessionRef("abc"),
		durable.AttemptID(admission.Manifest{AccountEpoch: 3, AttemptID: "42"}))

	tmpDir, err := os.MkdirTemp("", "noxa-golden-durable-*")
	if err != nil {
		panic(err)
	}
	defer func() { _ = os.RemoveAll(tmpDir) }()

	server := "tls-sha256:" + strings.Repeat("a", 64)
	nsAlice := durable.Namespace{Server: server, Principal: "alice", Device: "alice-dev"}
	nsBob := durable.Namespace{Server: server, Principal: "bob", Device: "bob-dev"}
	prot := durable.IdentityProtection(bytes.Repeat([]byte{7}, 32))

	// 2. Open validation & protection errors.
	_, eShort := durable.Open(filepath.Join(tmpDir, "bad"), nsAlice, durable.IdentityProtection(make([]byte, 31)), 0)
	_, eBadNS := durable.Open(filepath.Join(tmpDir, "bad"), durable.Namespace{Server: "", Principal: "alice", Device: "d"}, prot, 0)
	fmt.Printf("open_errors\t%s\t%s\n", errTag(eShort), errTag(eBadNS))

	// 3. Interrupted first initialization retries cleanly.
	retryDir := filepath.Join(tmpDir, "retry-init")
	failProt := prot
	failProt.Seal = func([]byte) ([]byte, error) { return nil, errors.New("vault unavailable") }
	_, eFail := durable.Open(retryDir, nsAlice, failProt, 0)
	retryStore, eRecover := durable.Open(retryDir, nsAlice, prot, 0)
	fmt.Printf("init_retry\t%t\t%s\t%s\n", eFail != nil, errTag(eRecover), retryStore.String())
	_ = retryStore.Close()

	// 4. Open Alice and Bob stores + real ratchet engine.
	aliceDir := filepath.Join(tmpDir, "alice")
	bobDir := filepath.Join(tmpDir, "bob")
	aliceStore, err := durable.Open(aliceDir, nsAlice, prot, 0)
	if err != nil {
		panic(err)
	}
	bobStore, err := durable.Open(bobDir, nsBob, durable.IdentityProtection(bytes.Repeat([]byte{8}, 32)), 0)
	if err != nil {
		panic(err)
	}
	ctx := context.Background()
	core, err := ratchet.New(ctx)
	if err != nil {
		panic(err)
	}
	defer func() { _ = core.Close(ctx) }()

	aliceAcc, err := core.Apply(ctx, ratchet.Request{Op: ratchet.NewAccount, Key: aliceStore.CoreKey(), Count: 2})
	if err != nil {
		panic(err)
	}
	bobAcc, err := core.Apply(ctx, ratchet.Request{Op: ratchet.NewAccount, Key: bobStore.CoreKey(), Count: 2})
	if err != nil {
		panic(err)
	}

	// 5. CommitPublication + idempotent retry + fenced wrong account.
	sn, _ := aliceStore.Read(durable.Ref{Kind: durable.Account, ID: "local"})
	ak0, ak1 := aliceAcc.Bundle.OneTimeKeys[0], aliceAcc.Bundle.OneTimeKeys[1]
	pubBytes, err := aliceStore.CommitPublication(sn, "pub-1", []byte(aliceAcc.Account), []byte("alice-signed-pub"), map[string]durable.OTKObligation{
		ak0.ID: {PublicationID: "pub-1", KeyID: ak0.ID, PublicKey: ak0.Key, ExpiresAt: 1900000000},
		ak1.ID: {PublicationID: "pub-1", KeyID: ak1.ID, PublicKey: ak1.Key, ExpiresAt: 1900000000},
	})
	pubRetry, ePubRetry := aliceStore.CommitPublication(sn, "pub-1", []byte("ignored"), []byte("changed"), map[string]durable.OTKObligation{
		ak0.ID: {PublicationID: "pub-1", KeyID: ak0.ID, PublicKey: ak0.Key, ExpiresAt: 1900000000},
	})
	snWrong, _ := aliceStore.Read(durable.Ref{Kind: durable.Account, ID: "other"})
	_, ePubFenced := aliceStore.CommitPublicationForAccount(snWrong, "other", "pub-other", []byte("acc"), []byte("sig"), map[string]durable.OTKObligation{
		"k": {PublicationID: "pub-other"},
	})
	fmt.Printf("publication\t%s\t%s\t%s\t%s\n", errTag(err), string(pubBytes), errTag(ePubRetry), errTag(ePubFenced))
	if !bytes.Equal(pubBytes, pubRetry) {
		panic("publication retry mismatch")
	}

	snB, _ := bobStore.Read(durable.Ref{Kind: durable.Account, ID: "local"})
	bk0 := bobAcc.Bundle.OneTimeKeys[0]
	if _, err := bobStore.CommitPublication(snB, "pub-bob", []byte(bobAcc.Account), []byte("bob-signed-pub"), map[string]durable.OTKObligation{
		bk0.ID: {PublicationID: "pub-bob", KeyID: bk0.ID, PublicKey: bk0.Key, ExpiresAt: 1900000000},
	}); err != nil {
		panic(err)
	}

	// 6. SetTrust + CommitSend + immutable retry + stale CAS + RetrySend + PendingRefs + Ack.
	sn, _ = aliceStore.Read(durable.Ref{Kind: durable.Trust, ID: "bob"})
	if err := aliceStore.SetTrust(sn, "bob", []byte("verified-bob"), false); err != nil {
		panic(err)
	}
	snB, _ = bobStore.Read(durable.Ref{Kind: durable.Trust, ID: "alice"})
	if err := bobStore.SetTrust(snB, "alice", []byte("verified-alice"), false); err != nil {
		panic(err)
	}
	binding := &ratchet.Binding{
		Server: server, Conversation: "alice:bob", Sender: "alice", SenderDevice: "alice-dev",
		Recipient: "bob", RecipientDevice: "bob-dev", MessageID: "dm-1", Purpose: "message",
	}
	sent, err := core.Apply(ctx, ratchet.Request{
		Op: ratchet.Outbound, Key: aliceStore.CoreKey(), Account: aliceAcc.Account,
		PeerIdentity: bobAcc.Bundle.Identity, OneTimeKey: bk0.Key,
		Binding: binding, Plaintext: "hello bob",
	})
	if err != nil {
		panic(err)
	}
	bobCtx := durable.SessionContext{
		LocalAccountID: "local", LocalEpoch: 1, PeerEpoch: 1,
		PeerPrincipal: "bob", PeerDevice: "bob-dev", PeerIdentity: bobAcc.Bundle.Identity,
		Scope: durable.DevicePairScope, Protocol: "noxa-olm-v1",
	}
	sn, _ = aliceStore.Read(durable.Ref{Kind: durable.Trust, ID: "bob"}, durable.Ref{Kind: durable.Session, ID: "dm-bob"})
	envBytes := mustJSON(sent.Envelope)
	sendRes, err := aliceStore.CommitSend(sn, "dm-1", []durable.SendCandidate{{
		SessionID: "dm-bob", TrustID: "bob", State: []byte(sent.Session), Envelope: envBytes, Context: bobCtx,
	}}, []byte("hello bob"))
	retryRes, eRetry := aliceStore.CommitSend(sn, "dm-1", []durable.SendCandidate{{
		SessionID: "dm-bob", TrustID: "bob", State: []byte("other"), Envelope: []byte("other"), Context: bobCtx,
	}}, []byte("changed"))
	_, eStale := aliceStore.CommitSend(sn, "dm-2", []durable.SendCandidate{{
		SessionID: "dm-bob", TrustID: "bob", State: []byte(sent.Session), Envelope: envBytes, Context: bobCtx,
	}}, []byte("hello bob"))
	retrySendRes, eRetrySend := aliceStore.RetrySend(sn.Fence, "dm-1")
	pRefs, _ := aliceStore.PendingRefs(durable.Outbox, "", 10)
	eRedactUnsent := aliceStore.RedactArchive(func() durable.Snapshot {
		s, _ := aliceStore.Read(durable.Ref{Kind: durable.Outbox, ID: "dm-1"})
		return s
	}(), durable.Ref{Kind: durable.Outbox, ID: "dm-1"}, []byte("redacted"))
	snAck, _ := aliceStore.Read(durable.Ref{Kind: durable.Outbox, ID: "dm-1"})
	eAck := aliceStore.Ack(snAck, "dm-1")
	snRedact, _ := aliceStore.Read(durable.Ref{Kind: durable.Outbox, ID: "dm-1"})
	eRedactSent := aliceStore.RedactArchive(snRedact, durable.Ref{Kind: durable.Outbox, ID: "dm-1"}, []byte("redacted"))
	fmt.Printf("send_flow\t%s\t%t\t%s\t%t\t%t\t%s\t%s\t%d\t%s\t%s\t%s\t%s\n",
		errTag(err), sendRes.Reused, errTag(eRetry), retryRes.Reused, bytes.Equal(sendRes.Data, retryRes.Data),
		errTag(eStale), errTag(eRetrySend), len(pRefs), pRefs[0].ID,
		errTag(eRedactUnsent), errTag(eAck), errTag(eRedactSent))
	if !bytes.Equal(retrySendRes.Data, sendRes.Data) {
		panic("retrySend mismatch")
	}

	// 7. CommitReceive + duplicate dedup + tampered conflict + RedactArchive inbox.
	inb, err := core.Apply(ctx, ratchet.Request{
		Op: ratchet.Inbound, Key: bobStore.CoreKey(), Account: bobAcc.Account,
		PeerIdentity: aliceAcc.Bundle.Identity, Binding: binding, Envelope: sent.Envelope,
	})
	if err != nil {
		panic(err)
	}
	aliceCtx := durable.SessionContext{
		LocalAccountID: "local", LocalEpoch: 1, PeerEpoch: 1,
		PeerPrincipal: "alice", PeerDevice: "alice-dev", PeerIdentity: aliceAcc.Bundle.Identity,
		Scope: durable.DevicePairScope, Protocol: "noxa-olm-v1",
	}
	snB, _ = bobStore.Read(
		durable.Ref{Kind: durable.Trust, ID: "alice"},
		durable.Ref{Kind: durable.Session, ID: "dm-alice"},
		durable.Ref{Kind: durable.Account, ID: "local"},
		durable.Ref{Kind: durable.Obligation, ID: bk0.ID},
	)
	recvCand := durable.ReceiveCandidate{
		SessionID: "dm-alice", TrustID: "alice",
		Session: []byte(inb.Session), Account: []byte(inb.Account),
		Archive: []byte(inb.Plaintext), Envelope: envBytes,
		ConsumedOTK: bk0.ID, Context: aliceCtx,
	}
	arch1, eRecv1 := bobStore.CommitReceive(snB, "dm-1", recvCand)
	recvCand.Archive = []byte("spoofed")
	archDup, eRecvDup := bobStore.CommitReceive(snB, "dm-1", recvCand)
	recvBad := recvCand
	recvBad.Envelope = []byte("tampered-ciphertext")
	_, eRecvConflict := bobStore.CommitReceive(snB, "dm-1", recvBad)
	snIn, _ := bobStore.Read(durable.Ref{Kind: durable.Inbox, ID: "dm-1"})
	eInRedact := bobStore.RedactArchive(snIn, durable.Ref{Kind: durable.Inbox, ID: "dm-1"}, []byte("expired"))
	archAfterRedact, eRecvAfterRedact := bobStore.CommitReceive(snB, "dm-1", recvCand)
	fmt.Printf("recv_flow\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n",
		errTag(eRecv1), string(arch1), errTag(eRecvDup), string(archDup),
		errTag(eRecvConflict), errTag(eInRedact), errTag(eRecvAfterRedact), string(archAfterRedact))

	// 8. Session replacement & sticky revocation.
	sn, _ = aliceStore.Read(durable.Ref{Kind: durable.Trust, ID: "bob"}, durable.Ref{Kind: durable.Session, ID: "dm-bob"}, durable.Ref{Kind: durable.Session, ID: "dm-bob-2"})
	_, eReplace := aliceStore.CommitSend(sn, "dm-rep", []durable.SendCandidate{{
		SessionID: "dm-bob-2", Replaces: "dm-bob", TrustID: "bob",
		State: []byte("state-2"), Envelope: []byte("env-2"), Context: bobCtx,
	}}, []byte("replaced"))
	snOld, _ := aliceStore.Read(durable.Ref{Kind: durable.Trust, ID: "bob"}, durable.Ref{Kind: durable.Session, ID: "dm-bob"})
	_, eRetiredSend := aliceStore.CommitSend(snOld, "dm-old", []durable.SendCandidate{{
		SessionID: "dm-bob", TrustID: "bob", State: []byte("s"), Envelope: []byte("e"), Context: bobCtx,
	}}, []byte("fail"))
	_, eLateRecv := aliceStore.CommitReceive(snOld, "late-1", durable.ReceiveCandidate{
		SessionID: "dm-bob", TrustID: "bob", Session: []byte("s-late"), Envelope: []byte("e-late"), Archive: []byte("late"), Context: bobCtx,
	})
	fmt.Printf("replace_retire\t%s\t%s\t%s\n", errTag(eReplace), errTag(eRetiredSend), errTag(eLateRecv))

	// 9. ReserveClaim + Admission CommitAttempt + Abort + Accept + NoteRetired + ForgetReceived.
	sn, _ = aliceStore.Read(durable.Ref{Kind: durable.Trust, ID: "bob"})
	cl1, eCl1 := aliceStore.ReserveClaim(sn, "claim-1", "bob", []byte("claim-req-1"))
	cl2, eCl2 := aliceStore.ReserveClaim(sn, "claim-1", "bob", []byte("claim-req-different"))
	fmt.Printf("claim\t%s\t%s\t%s\t%t\n", errTag(eCl1), string(cl1), errTag(eCl2), bytes.Equal(cl1, cl2))

	m1 := admission.Manifest{
		Version: admission.Version, Server: server, Sender: "alice", Device: "alice-dev",
		AccountEpoch: 1, AttemptID: "1", LogicalID: "log-1", Purpose: "chat", Scope: "direct",
		Peer: "bob", Deadline: 1900000000,
		Rosters: []admission.Roster{{Principal: "alice", Version: 1}, {Principal: "bob", Version: 1}},
		Targets: []admission.Target{
			{Principal: "alice", Device: "alice-dev", AccountEpoch: 1, Identity: aliceAcc.Bundle.Identity, Local: true},
			{Principal: "bob", Device: "bob-dev", AccountEpoch: 1, Identity: bobAcc.Bundle.Identity},
		},
	}
	admEnv := mustJSON(ratchet.Envelope{
		Version: ratchet.Version, SessionID: "pair1",
		Binding: admission.ExpectedBinding(m1, m1.Targets[1]),
		Message: json.RawMessage(`{"type":0,"body":"cipher"}`),
	})
	parts1, err := admission.Freeze(&m1, []admission.Copy{{
		Principal: "bob", Device: "bob-dev", AccountEpoch: 1, SessionID: "pair1", ClaimID: "claim-1", Envelope: admEnv,
	}})
	if err != nil {
		panic(err)
	}
	sn, _ = aliceStore.Read(
		durable.Ref{Kind: durable.Trust, ID: "bob"},
		durable.Ref{Kind: durable.Session, ID: "olm:pair1"},
		durable.Ref{Kind: durable.Logical, ID: "log-1"},
	)
	_, eAtt1 := aliceStore.CommitAttempt(sn, m1, parts1, []durable.SendCandidate{{
		SessionID: "olm:pair1", TrustID: "bob", State: []byte("st-1"), Envelope: admEnv,
		Context: bobCtx, Claim: &durable.SessionClaim{ClaimID: "claim-1", ClaimUntil: 1900000000},
	}}, []byte("adm-archive"))
	meta1, eMeta1 := aliceStore.AttemptStatusRequest(sn.Fence, durable.AttemptID(m1))
	mb1, _ := m1.Bytes()
	rcpt1 := admission.Receipt{
		State: "accepted", AttemptID: m1.AttemptID, Digest: admission.Digest(mb1),
		Server: server, AccountEpoch: 1, LogicalID: m1.LogicalID, MessageID: "srv-msg-1",
	}
	snApply, _ := aliceStore.Read(durable.Ref{Kind: durable.Outbox, ID: durable.AttemptID(m1)}, durable.Ref{Kind: durable.Logical, ID: m1.LogicalID})
	eApply1 := aliceStore.ApplyAttemptResult(snApply, durable.AttemptID(m1), rcpt1)
	ack1, eRetReq := aliceStore.AttemptRetirementRequest(snApply.Fence, durable.AttemptID(m1))
	snNote, _ := aliceStore.Read(durable.Ref{Kind: durable.Outbox, ID: durable.AttemptID(m1)})
	eNote := aliceStore.NoteRetired(snNote, durable.AttemptID(m1))
	authAfterNote, _ := aliceStore.AccountAuthority(snNote.Fence)
	fmt.Printf("admission\t%s\t%s\t%t\t%s\t%s\t%t\t%s\t%d\t%t\n",
		errTag(eAtt1), errTag(eMeta1), meta1.Digest == rcpt1.Digest,
		errTag(eApply1), errTag(eRetReq), ack1.Digest == rcpt1.Digest,
		errTag(eNote), authAfterNote.Retired.Through, authAfterNote.Retired.Has(1))

	// Check ForgetReceived & ForgetRetiredControls bounds.
	snF, _ := aliceStore.Read()
	_, _, eForgetBound := aliceStore.ForgetRetiredControls(snF.Fence, "", 0)
	eForgetRecv := aliceStore.ForgetReceived(snF, "late-1")
	fmt.Printf("forget\t%s\t%s\n", errTag(eForgetBound), errTag(eForgetRecv))

	// 10. RetireUnsubmittedKeys with exact KeyClosure proof.
	retiredAcc, err := core.Apply(ctx, ratchet.Request{
		Op: ratchet.RetirePreKey, Key: aliceStore.CoreKey(), Account: aliceAcc.Account, OneTimeKey: ak0.Key,
	})
	if err != nil {
		panic(err)
	}
	closure := durable.KeyClosure{
		Server: server, Device: "alice-dev", AccountEpoch: 1, KeyID: ak0.ID, State: "closed",
	}
	closure.Proof = admission.Digest(mustJSON(closure))
	snRet, _ := aliceStore.Read(durable.Ref{Kind: durable.Account, ID: "local"}, durable.Ref{Kind: durable.Obligation, ID: ak0.ID})
	eRetireKey := aliceStore.RetireUnsubmittedKeys(snRet, "local", []byte(retiredAcc.Account), map[string]durable.KeyClosure{ak0.ID: closure})
	snRet2, _ := aliceStore.Read(durable.Ref{Kind: durable.Account, ID: "local"}, durable.Ref{Kind: durable.Obligation, ID: ak0.ID})
	eRetireDup := aliceStore.RetireUnsubmittedKeys(snRet2, "local", []byte(retiredAcc.Account), map[string]durable.KeyClosure{ak0.ID: closure})
	fmt.Printf("retire_key\t%s\t%s\n", errTag(eRetireKey), errTag(eRetireDup))

	// 11. PrepareRecoveryTransition + AbandonRecoveryTransition + PrepareAccountTransition + PromoteAccount.
	seed := bytes.Repeat([]byte{42}, 32)
	devPriv := ed25519.NewKeyFromSeed(seed)
	freshAcc, err := core.Apply(ctx, ratchet.Request{Op: ratchet.NewAccount, Key: aliceStore.CoreKey(), Count: 1})
	if err != nil {
		panic(err)
	}
	fk0 := freshAcc.Bundle.OneTimeKeys[0]
	now := int64(1800000000)
	recBundle, err := (olmdir.Bundle{
		Version: olmdir.Version, Protocol: olmdir.Protocol, Server: server,
		Principal: "alice", DeviceID: "alice-dev", AccountEpoch: 4, Generation: 4,
		IssuedAt: now, ExpiresAt: now + 3600,
		Identity: freshAcc.Bundle.Identity, Signing: freshAcc.Bundle.Signing,
		OneTimeKeys: []olmdir.Key{{ID: fk0.ID, Key: fk0.Key}},
	}).Sign(devPriv)
	if err != nil {
		panic(err)
	}
	recDigest, _ := olmdir.PublicationDigest(recBundle)
	recReset, err := (olmdir.Reset{
		Version: olmdir.ResetVersion, Server: server, Principal: "alice", Device: "alice-dev",
		TransitionID: "rec-1", OldEpoch: 3, OldIdentity: aliceAcc.Bundle.Identity, OldSigning: aliceAcc.Bundle.Signing,
		NewEpoch: 4, NewIdentity: recBundle.Identity, NewSigning: recBundle.Signing,
		Generation: 4, PublicationDigest: recDigest, Reason: "restored",
	}).Sign(devPriv)
	if err != nil {
		panic(err)
	}
	snRec, _ := aliceStore.Read()
	ePrepRec := aliceStore.PrepareRecoveryTransition(snRec, "cand-rec", []byte(freshAcc.Account), recReset, recBundle, map[string]durable.OTKObligation{
		"rec-otk": {AccountID: "cand-rec", AccountEpoch: 4, PublicationID: "rec-1", KeyID: fk0.ID, PublicKey: fk0.Key, ExpiresAt: recBundle.ExpiresAt},
	})
	snAb, _ := aliceStore.Read(durable.Ref{Kind: durable.Transition, ID: "rec-1"})
	eAbandon := aliceStore.AbandonRecoveryTransition(snAb, "rec-1")
	snAb2, _ := aliceStore.Read(durable.Ref{Kind: durable.Transition, ID: "rec-1"})
	eAbandon2 := aliceStore.AbandonRecoveryTransition(snAb2, "rec-1")

	// Ordinary transition epoch 1 -> 2.
	freshAcc2, err := core.Apply(ctx, ratchet.Request{Op: ratchet.NewAccount, Key: aliceStore.CoreKey(), Count: 1})
	if err != nil {
		panic(err)
	}
	fk2 := freshAcc2.Bundle.OneTimeKeys[0]
	trBundle, err := (olmdir.Bundle{
		Version: olmdir.Version, Protocol: olmdir.Protocol, Server: server,
		Principal: "alice", DeviceID: "alice-dev", AccountEpoch: 2, Generation: 2,
		IssuedAt: now, ExpiresAt: now + 3600,
		Identity: freshAcc2.Bundle.Identity, Signing: freshAcc2.Bundle.Signing,
		OneTimeKeys: []olmdir.Key{{ID: fk2.ID, Key: fk2.Key}},
	}).Sign(devPriv)
	if err != nil {
		panic(err)
	}
	trDigest, _ := olmdir.PublicationDigest(trBundle)
	trReset, err := (olmdir.Reset{
		Version: olmdir.ResetVersion, Server: server, Principal: "alice", Device: "alice-dev",
		TransitionID: "tr-2", OldEpoch: 1, OldIdentity: aliceAcc.Bundle.Identity, OldSigning: aliceAcc.Bundle.Signing,
		NewEpoch: 2, NewIdentity: trBundle.Identity, NewSigning: trBundle.Signing,
		Generation: 2, PublicationDigest: trDigest, Reason: "restored",
	}).Sign(devPriv)
	if err != nil {
		panic(err)
	}
	snTr, _ := aliceStore.Read()
	oldToken, _ := aliceStore.AccountAuthority(snTr.Fence)
	ePrepTr := aliceStore.PrepareAccountTransition(snTr, "epoch-2", []byte(freshAcc2.Account), trReset, trBundle, map[string]durable.OTKObligation{
		"tr-otk": {AccountID: "epoch-2", AccountEpoch: 2, PublicationID: "tr-2", KeyID: fk2.ID, PublicKey: fk2.Key, ExpiresAt: trBundle.ExpiresAt},
	})
	eCheckFenced := aliceStore.CheckAccountAuthority(oldToken)
	trReceipt := olmdir.ResetReceipt{
		Server: server, Device: "alice-dev", TransitionID: "tr-2", AccountEpoch: 2,
		Digest: admission.Digest(mustJSON(trReset)), PublicationDigest: trDigest,
	}
	snProm, _ := aliceStore.Read(durable.Ref{Kind: durable.Transition, ID: "tr-2"})
	badReceipt := trReceipt
	badReceipt.Digest = "bad"
	ePromBad := aliceStore.PromoteAccount(snProm, "tr-2", badReceipt)
	ePromOK := aliceStore.PromoteAccount(snProm, "tr-2", trReceipt)
	newAuth, _ := aliceStore.AccountAuthority(snProm.Fence)
	fmt.Printf("transitions\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%d\t%t\t%d\n",
		errTag(ePrepRec), errTag(eAbandon), errTag(eAbandon2),
		errTag(ePrepTr), errTag(eCheckFenced), errTag(ePromBad), errTag(ePromOK),
		newAuth.AccountID, newAuth.Epoch, newAuth.Blocked, newAuth.NextAttempt)

	// 12. RetirePeerSessions + sticky revocation.
	snRev, _ := aliceStore.Read(durable.Ref{Kind: durable.Trust, ID: "bob"}, durable.Ref{Kind: durable.Session, ID: "olm:pair1"})
	eRetPeer := aliceStore.RetirePeerSessions(snRev, "bob", olmdir.Reset{
		Server: server, Principal: "bob", Device: "bob-dev", OldEpoch: 1, OldIdentity: bobAcc.Bundle.Identity,
	}, []string{"olm:pair1"})
	snRev2, _ := aliceStore.Read(durable.Ref{Kind: durable.Trust, ID: "bob"})
	eDoRev := aliceStore.SetTrust(snRev2, "bob", []byte("revoked"), true)
	snRev3, _ := aliceStore.Read(durable.Ref{Kind: durable.Trust, ID: "bob"})
	eUnRev := aliceStore.SetTrust(snRev3, "bob", []byte("unrevoke"), false)
	fmt.Printf("peer_retire_revoke\t%s\t%s\t%s\n", errTag(eRetPeer), errTag(eDoRev), errTag(eUnRev))

	// 13. ProbeUnlocked, LockForDestroy, Logout, OpenShared.
	eProbeHeld := durable.ProbeUnlocked(aliceDir)
	_, eDestroyHeld := durable.LockForDestroy(aliceDir)
	eLogout := aliceStore.Logout(snRev3.Fence)
	_, eReadAfterLogout := aliceStore.Read()
	_ = aliceStore.Close()
	_ = bobStore.Close()
	eProbeFree := durable.ProbeUnlocked(aliceDir)
	rel, eDestroyFree := durable.LockForDestroy(aliceDir)
	if rel != nil {
		rel()
	}
	sharedDir := filepath.Join(tmpDir, "shared")
	h1, eSh1 := durable.OpenShared(sharedDir, nsAlice, prot)
	h2, eSh2 := durable.OpenShared(sharedDir, nsAlice, prot)
	_, eShWrong := durable.OpenShared(sharedDir, nsAlice, durable.IdentityProtection(bytes.Repeat([]byte{99}, 32)))
	samePtr := h1 != nil && h2 != nil && h1.Store == h2.Store
	if h1 != nil {
		_ = h1.Close()
	}
	if h2 != nil {
		_ = h2.Close()
	}
	fmt.Printf("locks_logout_shared\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%t\n",
		errTag(eProbeHeld), errTag(eDestroyHeld), errTag(eLogout), errTag(eReadAfterLogout),
		errTag(eProbeFree), errTag(eDestroyFree), errTag(eSh1), errTag(eSh2), errTag(eShWrong), samePtr)

	// 14. Write Go -> Rust interop artifact to NOXA_GOLDEN_IN.
	if inDir := os.Getenv("NOXA_GOLDEN_IN"); inDir != "" {
		hKey := bytes.Repeat([]byte{55}, 32)
		gAlice, err := core.Apply(ctx, ratchet.Request{Op: ratchet.NewAccount, Key: hKey, Count: 2})
		if err != nil {
			panic(err)
		}
		gBob, err := core.Apply(ctx, ratchet.Request{Op: ratchet.NewAccount, Key: hKey, Count: 1})
		if err != nil {
			panic(err)
		}
		gFresh, err := core.Apply(ctx, ratchet.Request{Op: ratchet.NewAccount, Key: hKey, Count: 1})
		if err != nil {
			panic(err)
		}
		gRet, err := core.Apply(ctx, ratchet.Request{Op: ratchet.RetirePreKey, Key: hKey, Account: gAlice.Account, OneTimeKey: gAlice.Bundle.OneTimeKeys[0].Key})
		if err != nil {
			panic(err)
		}
		m := admission.Manifest{
			Version: admission.Version, Server: server, Sender: "alice", Device: "alice-dev",
			AccountEpoch: 1, AttemptID: "1", LogicalID: "go-to-rust-1", Purpose: "chat",
			Scope: "direct", Peer: "bob", Deadline: 1900000000,
			Rosters: []admission.Roster{{Principal: "alice", Version: 1}, {Principal: "bob", Version: 1}},
			Targets: []admission.Target{
				{Principal: "alice", Device: "alice-dev", AccountEpoch: 1, Identity: gAlice.Bundle.Identity, Local: true},
				{Principal: "bob", Device: "bob-dev", AccountEpoch: 1, Identity: gBob.Bundle.Identity},
			},
		}
		bind := admission.ExpectedBinding(m, m.Targets[1])
		gOut, err := core.Apply(ctx, ratchet.Request{
			Op: ratchet.Outbound, Key: hKey, Account: gAlice.Account,
			PeerIdentity: gBob.Bundle.Identity, OneTimeKey: gBob.Bundle.OneTimeKeys[0].Key,
			Binding: &bind, Plaintext: "hello from go durable",
		})
		if err != nil {
			panic(err)
		}
		gEnv := mustJSON(gOut.Envelope)
		gParts, err := admission.Freeze(&m, []admission.Copy{{
			Principal: "bob", Device: "bob-dev", AccountEpoch: 1,
			SessionID: gOut.SessionID, ClaimID: "go-claim-1", Envelope: gEnv,
		}})
		if err != nil {
			panic(err)
		}
		gMB, _ := m.Bytes()
		gRcpt := admission.Receipt{
			State: "accepted", AttemptID: m.AttemptID, Digest: admission.Digest(gMB),
			Server: server, AccountEpoch: 1, LogicalID: m.LogicalID, MessageID: "go-msg-1",
		}
		gBundle, err := (olmdir.Bundle{
			Version: olmdir.Version, Protocol: olmdir.Protocol, Server: server,
			Principal: "alice", DeviceID: "alice-dev", AccountEpoch: 2, Generation: 2,
			IssuedAt: now, ExpiresAt: now + 3600,
			Identity: gFresh.Bundle.Identity, Signing: gFresh.Bundle.Signing,
			OneTimeKeys: []olmdir.Key{{ID: gFresh.Bundle.OneTimeKeys[0].ID, Key: gFresh.Bundle.OneTimeKeys[0].Key}},
		}).Sign(devPriv)
		if err != nil {
			panic(err)
		}
		gPubDigest, _ := olmdir.PublicationDigest(gBundle)
		gReset, err := (olmdir.Reset{
			Version: olmdir.ResetVersion, Server: server, Principal: "alice", Device: "alice-dev",
			TransitionID: "go-tr-2", OldEpoch: 1, OldIdentity: gAlice.Bundle.Identity, OldSigning: gAlice.Bundle.Signing,
			NewEpoch: 2, NewIdentity: gBundle.Identity, NewSigning: gBundle.Signing,
			Generation: 2, PublicationDigest: gPubDigest, Reason: "restored",
		}).Sign(devPriv)
		if err != nil {
			panic(err)
		}
		gResetRcpt := olmdir.ResetReceipt{
			Server: server, Device: "alice-dev", TransitionID: gReset.TransitionID,
			AccountEpoch: 2, Digest: admission.Digest(mustJSON(gReset)), PublicationDigest: gPubDigest,
		}
		gClosure := durable.KeyClosure{
			Server: server, Device: "alice-dev", AccountEpoch: 1,
			KeyID: gAlice.Bundle.OneTimeKeys[0].ID, State: "closed",
		}
		gClosure.Proof = admission.Digest(mustJSON(gClosure))

		art := interopArtifact{
			Server:           server,
			Principal:        "alice",
			Device:           "alice-dev",
			Peer:             "bob",
			PeerDevice:       "bob-dev",
			CoreKey:          base64.StdEncoding.EncodeToString(hKey),
			BobAccount:       gBob.Account,
			BobIdentity:      gBob.Bundle.Identity,
			BobOTKID:         gBob.Bundle.OneTimeKeys[0].ID,
			BobOTKKey:        gBob.Bundle.OneTimeKeys[0].Key,
			AliceIdentity:    gAlice.Bundle.Identity,
			AliceSigning:     gAlice.Bundle.Signing,
			Manifest:         m,
			Parts:            gParts,
			Envelope:         gEnv,
			SessionID:        gOut.SessionID,
			ClaimID:          "go-claim-1",
			Receipt:          gRcpt,
			FreshAccount:     gFresh.Account,
			TransitionBundle: gBundle,
			TransitionReset:  gReset,
			ResetReceipt:     gResetRcpt,
			KeyClosure:       gClosure,
			ClosureKeyID:     gAlice.Bundle.OneTimeKeys[0].ID,
			ClosurePubKey:    gAlice.Bundle.OneTimeKeys[0].Key,
			RetiredAccount:   gRet.Account,
		}
		data, err := json.MarshalIndent(art, "", "  ")
		if err != nil {
			panic(err)
		}
		if err := os.WriteFile(filepath.Join(inDir, "go_durable.json"), data, 0600); err != nil {
			panic(err)
		}
	}
	fmt.Printf("interop\tok\n")
	_ = time.Second
}
