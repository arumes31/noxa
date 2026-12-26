//go:build ignore

// constants prints what internal/e2ee/admission defines: every exported
// constant, the two constants it takes from internal/e2ee/ratchet, and the
// texts the package does not export as they show in what it does. The
// gate's literals check reads only the adapter and takes these texts in the
// port for copied answers; this file is the proof that they are the
// package's own. rust/tools/parity.sh compares the output with
// constants.txt, and a test of noxa-admission compares the Rust port with
// that file. Run it from the repository root:
//
//	go run rust/admission-rs/proof/constants.go > rust/admission-rs/proof/constants.txt
package main

import (
	"encoding/json"
	"fmt"
	"strings"

	"noxa/internal/e2ee/admission"
	"noxa/internal/e2ee/ratchet"
)

// answer is what a check says.
func answer(err error) string {
	if err != nil {
		return "refused"
	}
	return "accepted"
}

func main() {
	fmt.Printf("Version=%s\n", admission.Version)
	fmt.Printf("MaxTargets=%d\n", admission.MaxTargets)
	fmt.Printf("MaxPartBytes=%d\n", admission.MaxPartBytes)
	fmt.Printf("MaxWireBytes=%d\n", admission.MaxWireBytes)
	fmt.Printf("MaxEnvelopeBytes=%d\n", admission.MaxEnvelopeBytes)
	fmt.Printf("MaxParts=%d\n", admission.MaxParts)
	fmt.Printf("MaxManifestBytes=%d\n", admission.MaxManifestBytes)
	fmt.Printf("ErrInvalid=%s\n", admission.ErrInvalid)
	fmt.Printf("MaxControlTTL=%d\n", admission.MaxControlTTL)
	fmt.Printf("MaxControlData=%d\n", admission.MaxControlData)
	fmt.Printf("MaxControlEnvelopeBytes=%d\n", admission.MaxControlEnvelopeBytes)
	fmt.Printf("MaxPendingControls=%d\n", admission.MaxPendingControls)
	fmt.Printf("ControlPendingTTL=%d\n", admission.ControlPendingTTL)
	fmt.Printf("MaxControlEpoch=%d\n", admission.MaxControlEpoch)
	fmt.Printf("ControlClockSkew=%d\n", admission.ControlClockSkew)
	fmt.Printf("RatchetVersion=%s\n", ratchet.Version)
	fmt.Printf("RatchetMaxPlaintext=%d\n", ratchet.MaxPlaintext)

	// The manifest of a media control from a/d0 to b/b1. Its JSON shows
	// the names of the wire.
	hex := strings.Repeat("a", 64)
	target := admission.Target{Principal: "b", Device: "b1", AccountEpoch: 2, Identity: "identity"}
	m := admission.Manifest{
		Version: admission.Version, Server: "tls-sha256:" + hex, Sender: "a", Device: "d0", AccountEpoch: 1, AttemptID: "1",
		LogicalID: "msg1", Purpose: "control", Scope: "direct", Peer: "b", Deadline: 1900000000,
		Rosters: []admission.Roster{{Principal: "a", Version: 1}, {Principal: "b", Version: 1}},
		Targets: []admission.Target{{Principal: "a", Device: "d0", AccountEpoch: 1, Identity: "identity", Local: true}, target},
		Parts:   []admission.Part{{Digest: admission.Digest([]byte("[]")), Length: 2}},
	}
	raw, err := m.Bytes()
	if err != nil {
		panic(err)
	}
	fmt.Printf("Manifest=%s\n", raw)

	// The words Validate takes are not exported: they are the ones with
	// which this manifest is valid.
	for _, server := range []string{"tls-sha256:" + hex, "TLS-SHA256:" + hex, "tls-sha256;" + hex, "sha256:" + hex + "abcd"} {
		changed := m
		changed.Server = server
		fmt.Printf("Server=%s %s\n", server, answer(changed.Validate()))
	}
	for _, purpose := range []string{"chat", "edit", "delete", "control", "", "Chat", "message", "media-key"} {
		changed := m
		changed.Purpose = purpose
		fmt.Printf("Purpose=%q %s\n", purpose, answer(changed.Validate()))
		changed.Reference = "r"
		fmt.Printf("PurposeWithReference=%q %s\n", purpose, answer(changed.Validate()))
	}
	for _, scope := range []string{"direct", "group", "", "Direct", "Group"} {
		changed := m
		changed.Purpose, changed.Scope = "chat", scope
		fmt.Printf("DirectScope=%q %s\n", scope, answer(changed.Validate()))
		changed.Peer, changed.Conversation, changed.Revision, changed.Epoch = "", "g", 1, 1
		fmt.Printf("GroupScope=%q %s\n", scope, answer(changed.Validate()))
	}

	// What a binding is made of.
	for _, purpose := range []string{"chat", "control", "edit", "delete"} {
		changed := m
		changed.Purpose = purpose
		fmt.Printf("BindingPurpose=%s %s\n", purpose, admission.ExpectedBinding(changed, target).Purpose)
	}
	group := m
	group.Scope, group.Conversation = "group", "g"
	fmt.Printf("BindingConversation=direct %s\n", admission.ExpectedBinding(m, target).Conversation)
	fmt.Printf("BindingConversation=group %s\n", admission.ExpectedBinding(group, target).Conversation)

	// The JSON of a payload, of a part, of an envelope and of a receipt
	// show their names.
	payload, err := admission.SealPayload(m, target, json.RawMessage(`{}`))
	if err != nil {
		panic(err)
	}
	fmt.Printf("Payload=%s\n", payload)
	copied := admission.Copy{Principal: "b", Device: "b1", AccountEpoch: 2, SessionID: "session", ClaimID: "claim", Envelope: json.RawMessage(`{}`)}
	frozen := m
	parts, err := admission.Freeze(&frozen, []admission.Copy{copied})
	if err != nil {
		panic(err)
	}
	fmt.Printf("Part=%s\n", parts[0])
	envelope, err := json.Marshal(ratchet.Envelope{Version: ratchet.Version, SessionID: "session", Binding: admission.ExpectedBinding(m, target), Message: json.RawMessage(`{}`)})
	if err != nil {
		panic(err)
	}
	copied.Envelope = envelope
	fmt.Printf("Envelope=%s %s\n", envelope, answer(admission.CheckEnvelope(m, copied)))
	receipt, err := json.Marshal(admission.Receipt{State: "s", AttemptID: "1", Digest: "d", Server: "v", AccountEpoch: 1, LogicalID: "l", MessageID: "m", Reason: "r"})
	if err != nil {
		panic(err)
	}
	fmt.Printf("Receipt=%s %s\n", receipt, answer(admission.Decode(receipt, &admission.Receipt{}, len(receipt))))

	// A control body, what is kept of it, and what becomes of it in time.
	body := json.RawMessage(`{"kind":"media-key","scope":{"type":"call","id":"c"},"epoch":1,"expires_at":1100,"data":{"key":"k"}}`)
	fmt.Printf("ControlBody=%s\n", body)
	fmt.Printf("ControlArchive=%s\n", admission.ControlArchiveBody(body))
	for _, now := range []int64{1000, 1100, 499} {
		fmt.Printf("ControlDisposition=%d %s\n", now, admission.ControlDisposition(body, now))
	}
}
