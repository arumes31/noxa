// Package admission is the rust-anything adapter for
// internal/e2ee/admission. The bridge cannot carry a type of another
// package or a method, so the structs are repeated here with the same JSON
// names, a json.RawMessage and the text OpenPayload takes are bytes, the
// methods of Manifest are functions, and Decode is one function for each
// type of the wire. Freeze answers with the manifest it wrote into and
// with the text of its error, because Go changes the manifest before it
// fails. A slice Go answers empty is answered nil: the port has one empty
// list. It converts types and does nothing else.
package admission

import (
	"encoding/json"

	"noxa/internal/e2ee/admission"
	"noxa/internal/e2ee/ratchet"
)

// Constants holds the constants of the package.
type Constants struct {
	Version                 string
	MaxTargets              int
	MaxPartBytes            int
	MaxWireBytes            int
	MaxEnvelopeBytes        int
	MaxParts                int
	MaxManifestBytes        int
	ErrInvalid              string
	MaxControlTTL           int64
	MaxControlData          int
	MaxControlEnvelopeBytes int
	MaxPendingControls      int
	ControlPendingTTL       int64
	MaxControlEpoch         int64
	ControlClockSkew        int64
}

// PackageConstants is the constants of the package.
func PackageConstants() Constants {
	return Constants{
		Version: admission.Version, MaxTargets: admission.MaxTargets, MaxPartBytes: admission.MaxPartBytes,
		MaxWireBytes: admission.MaxWireBytes, MaxEnvelopeBytes: admission.MaxEnvelopeBytes, MaxParts: admission.MaxParts,
		MaxManifestBytes: admission.MaxManifestBytes, ErrInvalid: admission.ErrInvalid.Error(),
		MaxControlTTL: admission.MaxControlTTL, MaxControlData: admission.MaxControlData,
		MaxControlEnvelopeBytes: admission.MaxControlEnvelopeBytes, MaxPendingControls: admission.MaxPendingControls,
		ControlPendingTTL: admission.ControlPendingTTL, MaxControlEpoch: admission.MaxControlEpoch,
		ControlClockSkew: admission.ControlClockSkew,
	}
}

// Roster is admission.Roster.
type Roster struct {
	Principal string `json:"principal"`
	Version   int64  `json:"version"`
}

// Target is admission.Target.
type Target struct {
	Principal    string `json:"principal"`
	Device       string `json:"device"`
	AccountEpoch int64  `json:"account_epoch"`
	Identity     string `json:"identity"`
	Local        bool   `json:"local"`
}

// Part is admission.Part.
type Part struct {
	Digest string `json:"digest"`
	Length int    `json:"length"`
}

// Manifest is admission.Manifest.
type Manifest struct {
	Version      string   `json:"version"`
	Server       string   `json:"server"`
	Sender       string   `json:"sender"`
	Device       string   `json:"device"`
	AccountEpoch int64    `json:"account_epoch"`
	AttemptID    string   `json:"attempt_id"`
	LogicalID    string   `json:"logical_id"`
	Purpose      string   `json:"purpose"`
	Reference    string   `json:"reference"`
	Scope        string   `json:"scope"`
	Peer         string   `json:"peer"`
	Conversation string   `json:"conversation"`
	Revision     int64    `json:"revision"`
	Epoch        int64    `json:"epoch"`
	Deadline     int64    `json:"deadline"`
	Rosters      []Roster `json:"rosters"`
	Targets      []Target `json:"targets"`
	Parts        []Part   `json:"parts"`
}

// Copy is admission.Copy. Envelope is its json.RawMessage.
type Copy struct {
	Principal    string `json:"principal"`
	Device       string `json:"device"`
	AccountEpoch int64  `json:"account_epoch"`
	SessionID    string `json:"session_id"`
	ClaimID      string `json:"claim_id"`
	Envelope     []byte `json:"envelope"`
}

// Receipt is admission.Receipt.
type Receipt struct {
	State        string `json:"state"`
	AttemptID    string `json:"attempt_id"`
	Digest       string `json:"digest"`
	Server       string `json:"server"`
	AccountEpoch int64  `json:"account_epoch"`
	LogicalID    string `json:"logical_id"`
	MessageID    string `json:"message_id"`
	Reason       string `json:"reason"`
}

// PayloadContext is admission.PayloadContext.
type PayloadContext struct {
	Version         string `json:"version"`
	Server          string `json:"server"`
	Sender          string `json:"sender"`
	Device          string `json:"device"`
	AccountEpoch    int64  `json:"account_epoch"`
	AttemptID       string `json:"attempt_id"`
	LogicalID       string `json:"logical_id"`
	Purpose         string `json:"purpose"`
	Reference       string `json:"reference"`
	Scope           string `json:"scope"`
	Peer            string `json:"peer"`
	Conversation    string `json:"conversation"`
	Revision        int64  `json:"revision"`
	Epoch           int64  `json:"epoch"`
	TargetPrincipal string `json:"target_principal"`
	TargetDevice    string `json:"target_device"`
	TargetEpoch     int64  `json:"target_epoch"`
}

// Binding is ratchet.Binding.
type Binding struct {
	Server          string `json:"server"`
	Conversation    string `json:"conversation"`
	Sender          string `json:"sender"`
	SenderDevice    string `json:"sender_device"`
	Recipient       string `json:"recipient"`
	RecipientDevice string `json:"recipient_device"`
	MessageID       string `json:"message_id"`
	Purpose         string `json:"purpose"`
}

// Envelope is ratchet.Envelope. Message is its json.RawMessage.
type Envelope struct {
	Version   string  `json:"version"`
	SessionID string  `json:"session_id"`
	Binding   Binding `json:"binding"`
	Message   []byte  `json:"message"`
}

// ControlScope is admission.ControlScope.
type ControlScope struct {
	Type string `json:"type"`
	ID   string `json:"id"`
}

// ControlBody is admission.ControlBody. Data is its json.RawMessage.
type ControlBody struct {
	Kind      string       `json:"kind"`
	Scope     ControlScope `json:"scope"`
	Epoch     int64        `json:"epoch"`
	ExpiresAt int64        `json:"expires_at"`
	Data      []byte       `json:"data"`
}

// each converts a slice and keeps nil apart from empty.
func each[T, U any](in []T, convert func(T) U) []U {
	if in == nil {
		return nil
	}
	out := make([]U, len(in))
	for i, v := range in {
		out[i] = convert(v)
	}
	return out
}

// answer is each for a result: an empty slice is answered nil.
func answer[T, U any](in []T, convert func(T) U) []U {
	if len(in) == 0 {
		return nil
	}
	return each(in, convert)
}

func toManifest(m Manifest) admission.Manifest {
	return admission.Manifest{
		Version: m.Version, Server: m.Server, Sender: m.Sender, Device: m.Device, AccountEpoch: m.AccountEpoch,
		AttemptID: m.AttemptID, LogicalID: m.LogicalID, Purpose: m.Purpose, Reference: m.Reference, Scope: m.Scope,
		Peer: m.Peer, Conversation: m.Conversation, Revision: m.Revision, Epoch: m.Epoch, Deadline: m.Deadline,
		Rosters: each(m.Rosters, func(r Roster) admission.Roster { return admission.Roster(r) }),
		Targets: each(m.Targets, func(t Target) admission.Target { return admission.Target(t) }),
		Parts:   each(m.Parts, func(p Part) admission.Part { return admission.Part(p) }),
	}
}

func fromManifest(m admission.Manifest) Manifest {
	return Manifest{
		Version: m.Version, Server: m.Server, Sender: m.Sender, Device: m.Device, AccountEpoch: m.AccountEpoch,
		AttemptID: m.AttemptID, LogicalID: m.LogicalID, Purpose: m.Purpose, Reference: m.Reference, Scope: m.Scope,
		Peer: m.Peer, Conversation: m.Conversation, Revision: m.Revision, Epoch: m.Epoch, Deadline: m.Deadline,
		Rosters: answer(m.Rosters, func(r admission.Roster) Roster { return Roster(r) }),
		Targets: answer(m.Targets, func(t admission.Target) Target { return Target(t) }),
		Parts:   answer(m.Parts, func(p admission.Part) Part { return Part(p) }),
	}
}

func toCopy(c Copy) admission.Copy {
	return admission.Copy{
		Principal: c.Principal, Device: c.Device, AccountEpoch: c.AccountEpoch, SessionID: c.SessionID,
		ClaimID: c.ClaimID, Envelope: json.RawMessage(c.Envelope),
	}
}

func fromCopy(c admission.Copy) Copy {
	return Copy{
		Principal: c.Principal, Device: c.Device, AccountEpoch: c.AccountEpoch, SessionID: c.SessionID,
		ClaimID: c.ClaimID, Envelope: []byte(c.Envelope),
	}
}

func fromBody(b admission.ControlBody) ControlBody {
	return ControlBody{Kind: b.Kind, Scope: ControlScope(b.Scope), Epoch: b.Epoch, ExpiresAt: b.ExpiresAt, Data: []byte(b.Data)}
}

// Digest is admission.Digest.
func Digest(b []byte) string { return admission.Digest(b) }

// AttemptSequence is admission.AttemptSequence.
func AttemptSequence(id string) (int64, error) { return admission.AttemptSequence(id) }

// Validate is admission.Manifest.Validate.
func Validate(m Manifest) error { return toManifest(m).Validate() }

// Bytes is admission.Manifest.Bytes. The answer is its bytes as a string:
// the JSON of a manifest is text.
func Bytes(m Manifest) (string, error) {
	b, err := toManifest(m).Bytes()
	return string(b), err
}

// Frozen is what admission.Freeze leaves: its parts, the manifest it
// wrote into, and the text of its error, empty where it has none.
type Frozen struct {
	Parts    [][]byte
	Manifest Manifest
	Err      string
}

// Freeze is admission.Freeze.
func Freeze(m Manifest, copies []Copy) Frozen {
	manifest := toManifest(m)
	parts, err := admission.Freeze(&manifest, each(copies, toCopy))
	out := Frozen{Parts: parts, Manifest: fromManifest(manifest)}
	if err != nil {
		out.Err = err.Error()
	}
	return out
}

// Open is admission.Open.
func Open(m Manifest, parts [][]byte) ([]Copy, error) {
	copies, err := admission.Open(toManifest(m), parts)
	return answer(copies, fromCopy), err
}

// DecodeManifest is admission.Decode into a Manifest.
func DecodeManifest(b []byte, max int) (Manifest, error) {
	var m admission.Manifest
	err := admission.Decode(b, &m, max)
	return fromManifest(m), err
}

// DecodeCopies is admission.Decode into a slice of Copy.
func DecodeCopies(b []byte, max int) ([]Copy, error) {
	var copies []admission.Copy
	err := admission.Decode(b, &copies, max)
	return answer(copies, fromCopy), err
}

// DecodeReceipt is admission.Decode into a Receipt.
func DecodeReceipt(b []byte, max int) (Receipt, error) {
	var r admission.Receipt
	err := admission.Decode(b, &r, max)
	return Receipt(r), err
}

// DecodeContext is admission.Decode into a PayloadContext.
func DecodeContext(b []byte, max int) (PayloadContext, error) {
	var c admission.PayloadContext
	err := admission.Decode(b, &c, max)
	return PayloadContext(c), err
}

// DecodeEnvelope is admission.Decode into a ratchet.Envelope.
func DecodeEnvelope(b []byte, max int) (Envelope, error) {
	var e ratchet.Envelope
	err := admission.Decode(b, &e, max)
	return Envelope{Version: e.Version, SessionID: e.SessionID, Binding: Binding(e.Binding), Message: []byte(e.Message)}, err
}

// Context is admission.Context.
func Context(m Manifest, t Target) PayloadContext {
	return PayloadContext(admission.Context(toManifest(m), admission.Target(t)))
}

// SealPayload is admission.SealPayload. The answer is the bytes of its
// string.
func SealPayload(m Manifest, t Target, body []byte) ([]byte, error) {
	plaintext, err := admission.SealPayload(toManifest(m), admission.Target(t), json.RawMessage(body))
	return []byte(plaintext), err
}

// OpenPayload is admission.OpenPayload. plaintext is the bytes of its
// string.
func OpenPayload(m Manifest, t Target, plaintext []byte) ([]byte, error) {
	return admission.OpenPayload(toManifest(m), admission.Target(t), string(plaintext))
}

// ExpectedBinding is admission.ExpectedBinding.
func ExpectedBinding(m Manifest, t Target) Binding {
	return Binding(admission.ExpectedBinding(toManifest(m), admission.Target(t)))
}

// CheckEnvelope is admission.CheckEnvelope.
func CheckEnvelope(m Manifest, c Copy) error {
	return admission.CheckEnvelope(toManifest(m), toCopy(c))
}

// ParseControlBody is admission.ParseControlBody.
func ParseControlBody(body []byte) (ControlBody, error) {
	b, err := admission.ParseControlBody(json.RawMessage(body))
	return fromBody(b), err
}

// ControlDisposition is admission.ControlDisposition.
func ControlDisposition(body []byte, now int64) string {
	return admission.ControlDisposition(json.RawMessage(body), now)
}

// ControlArchiveBody is admission.ControlArchiveBody.
func ControlArchiveBody(body []byte) []byte {
	return admission.ControlArchiveBody(json.RawMessage(body))
}

// ValidateControlSend is admission.ValidateControlSend.
func ValidateControlSend(body []byte, now int64) (ControlBody, error) {
	b, err := admission.ValidateControlSend(json.RawMessage(body), now)
	return fromBody(b), err
}

// Single is the answer of admission.ControlTarget.
type Single struct {
	Target Target
	OK     bool
}

// ControlTarget is admission.ControlTarget.
func ControlTarget(m Manifest) Single {
	t, ok := admission.ControlTarget(toManifest(m))
	return Single{Target: Target(t), OK: ok}
}
