// ratchet_consumer.go — session-owned noxa-olm-v1 consumer for the desktop.
//
// Native mirror of mobile/src/core/ratchet-consumer.js over the shared Go
// durable store (bbolt), WASM core, admission manifests and signed directory.
// One instance belongs to exactly one authenticated connection, account fence
// and protected store namespace. No capability, trust or storage failure ever
// selects legacy NaCl sending or decoding. The protected archive is
// authoritative; projectors are views, never receipt proof.
//
// Identities are kept distinct:
//
//	protocol/provenance   RatchetRecord.Protocol / Provenance
//	semantic reference    RatchetRecord.Key = ratchetSemanticKey(sender, logicalID)
//	transport identifiers RatchetRecord.Transport {message_id, attempt_id, delivery_id}
//
// Edit/delete references always name the ORIGINAL sender's logical ID.
package main

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"errors"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
	"unicode"
	"unicode/utf8"

	"noxa/internal/e2ee/admission"
	"noxa/internal/e2ee/durable"
	"noxa/internal/e2ee/olmdir"
	"noxa/internal/e2ee/ratchet"
	"noxa/internal/netproto"
)

const (
	ratchetProtocol = "noxa-olm-v1"
	// ratchetDeadlineMargin: seconds before a deadline at which an unstarted
	// attempt is aborted (and later resealed), not begun.
	ratchetDeadlineMargin = 30
	// ratchetLocalRetry bounds restarts after a local CAS loss.
	ratchetLocalRetry = 3
	ratchetMaxDirect  = 20
	ratchetMaxGroup   = 160
	ratchetPreKeys    = 20
	ratchetRefill     = 10
	ratchetRetireWin  = 64
)

// RatchetTransport carries server transport identifiers. They are opaque
// strings (UUIDs) and never coerced into legacy numeric message IDs.
type RatchetTransport struct {
	Message  string `json:"message_id,omitempty"`
	Attempt  string `json:"attempt_id,omitempty"`
	Delivery string `json:"delivery_id,omitempty"`
}

// RatchetRecord is one authoritative archive entry (own send or receipt).
type RatchetRecord struct {
	Protocol     string           `json:"protocol"`
	Provenance   string           `json:"provenance"`
	Sender       string           `json:"sender"`
	SenderDevice string           `json:"sender_device"`
	LogicalID    string           `json:"logical_id"`
	Key          string           `json:"key"`
	Scope        string           `json:"scope"`
	Peer         string           `json:"peer,omitempty"`
	Conversation string           `json:"conversation,omitempty"`
	Purpose      string           `json:"purpose"`
	Device       string           `json:"device,omitempty"` // a control's single target device
	Reference    string           `json:"reference,omitempty"`
	ReferenceKey string           `json:"reference_key,omitempty"`
	Body         json.RawMessage  `json:"body"`
	SentAt       float64          `json:"sent_at"`
	Self         bool             `json:"self"`
	Copied       bool             `json:"copied"`
	Transport    RatchetTransport `json:"transport"`
	Status       string           `json:"status,omitempty"`
	Reason       string           `json:"reason,omitempty"`
}

// RatchetOutcome is the result of one durable operation. Reused means the
// logical ID already had a committed operation: Record is ITS original
// content, whatever the caller passed now.
type RatchetOutcome struct {
	Record  RatchetRecord      `json:"record"`
	Receipt *admission.Receipt `json:"receipt,omitempty"`
	Reused  bool               `json:"reused"`
}

// RatchetQuarantine is a truthful placeholder for a copy that could not be
// opened. It is never ACKed and never decoded as legacy.
// Sender, Peer and Conversation are the UNAUTHENTICATED manifest claim (the
// copy could not be opened): the UI never names the sender from them and
// never creates a conversation for a placeholder.
type RatchetQuarantine struct {
	ID           string  `json:"id"`
	Sender       string  `json:"sender"`
	Code         string  `json:"code"`
	Scope        string  `json:"scope"`
	Peer         string  `json:"peer,omitempty"`
	Conversation string  `json:"conversation,omitempty"`
	SeenAt       float64 `json:"seen_at"`
}

// ratchetIntent is one logical operation. Purpose is chat, edit, delete or
// control; edits/deletes reference the original sender's logical ID; a
// control (scope direct) names its single target Device of Peer.
type ratchetIntent struct {
	LogicalID    string
	Scope        string
	Peer         string
	Device       string
	Conversation string
	Purpose      string
	Reference    string
	Body         json.RawMessage
}

// ratchetError carries a stable string code. Committed is set once a durable
// operation exists, so callers show its ORIGINAL archive.
type ratchetError struct {
	Code        string
	Committed   *RatchetOutcome
	AfterCommit bool
	RetryAfter  time.Duration
	Err         error
}

func (e *ratchetError) Error() string { return "ratchet: " + e.Code }
func (e *ratchetError) Unwrap() error { return e.Err }

func rfail(code string) *ratchetError { return &ratchetError{Code: code} }

// ratchetDetail is the code plus the wrapped cause for logs; Error() alone
// shows only the code.
func ratchetDetail(err error) string {
	var r *ratchetError
	if errors.As(err, &r) && r.Err != nil {
		return r.Code + ": " + r.Err.Error()
	}
	return err.Error()
}

// ratchetClaimError relabels a claim the server answered "exhausted": the peer
// device has no claimable key (expired or used up). The bare code would read
// as this device's own store being full.
func ratchetClaimError(err error) error {
	if ratchetCode(err) == "exhausted" {
		return &ratchetError{Code: "device_unpublished", Err: err}
	}
	return err
}

// ratchetShortID keeps logs readable without the full principal.
func ratchetShortID(principal string) string {
	if len(principal) > 8 {
		return principal[:8]
	}
	return principal
}

// ratchetCode maps consumer, store and transport errors to their string code;
// "" means uncoded (transport loss, unexpected local error).
func ratchetCode(err error) string {
	var r *ratchetError
	switch {
	case err == nil:
		return ""
	case errors.As(err, &r):
		return r.Code
	case errors.Is(err, durable.ErrConflict):
		return "conflict"
	case errors.Is(err, durable.ErrFenced):
		return "fenced"
	case errors.Is(err, durable.ErrRevoked):
		return "revoked"
	case errors.Is(err, durable.ErrInvalid):
		return "invalid"
	case errors.Is(err, durable.ErrExhausted):
		return "exhausted"
	case errors.Is(err, durable.ErrCorrupt):
		return "corrupt"
	case errors.Is(err, durable.ErrUnavailable):
		return "unavailable"
	case errors.Is(err, durable.ErrInUse):
		return "in_use"
	}
	return ""
}

func withCommitted(err error, out RatchetOutcome) error {
	var r *ratchetError
	if errors.As(err, &r) {
		if r.Committed == nil {
			r.Committed = &out
		}
		return r
	}
	return &ratchetError{Code: ratchetCode(err), Committed: &out, Err: err}
}

// ratchetDeterministicReceive lists receive failures a retry cannot fix; only
// these are quarantined. Everything else is retried on the next drain.
var ratchetDeterministicReceive = map[string]bool{"invalid": true, "unauthenticated": true, "invalid_evidence": true, "lost_key": true, "fenced_copy": true,
	"untrusted_device": true, "revoked": true, "account_changed": true, "identity_changed": true, "legacy_session": true, "session_mismatch": true, "digest_mismatch": true}
var ratchetTransientReceive = map[string]bool{"core_unavailable": true, "fenced": true, "rate-limit": true, "unavailable": true, "conflict": true, "aborted": true, "local_conflict": true}

// ratchetDeterministic runs one verification/crypto stage. Only known string
// codes from the allow-lists pass through; anything else (uncoded core or
// verification rejections, malformed data) becomes the stage's code.
func ratchetDeterministic[T any](code string, work func() (T, error)) (T, error) {
	v, err := work()
	if err == nil {
		return v, nil
	}
	if c := ratchetCode(err); ratchetDeterministicReceive[c] || ratchetTransientReceive[c] {
		return v, err
	}
	return v, &ratchetError{Code: code, Err: err}
}

// ratchetReceiveDisposition: "retry" next drain, "skip" (another consumer of
// this namespace committed the SAME delivery) or "quarantine".
func ratchetReceiveDisposition(code string, committedElsewhere bool) string {
	if !ratchetDeterministicReceive[code] {
		return "retry"
	}
	if committedElsewhere && (code == "lost_key" || code == "unauthenticated") {
		return "skip"
	}
	return "quarantine"
}

func ratchetValidDeliveryID(id string) bool {
	if id == "" || len(id) > 512 || !utf8.ValidString(id) {
		return false
	}
	return strings.IndexFunc(id, func(r rune) bool { return unicode.IsControl(r) || unicode.Is(unicode.Cf, r) }) < 0
}

func ratchetJSON(v any) []byte {
	var b bytes.Buffer
	enc := json.NewEncoder(&b)
	enc.SetEscapeHTML(false)
	_ = enc.Encode(v)
	return bytes.TrimRight(b.Bytes(), "\n")
}

// ratchetSemanticKey is the collision-free UI/semantic key for one sender's
// logical message ID (same shape as the browser semanticKey).
func ratchetSemanticKey(sender, logicalID string) string {
	return string(ratchetJSON([]string{ratchetProtocol, sender, logicalID}))
}

// ratchetCheckFanout enforces direct <= 20 and group <= 160 complete targets.
func ratchetCheckFanout(scope string, targets []admission.Target) error {
	limit := ratchetMaxDirect
	if scope == "group" {
		limit = ratchetMaxGroup
	}
	if len(targets) == 0 || len(targets) > limit {
		return rfail("fanout_limit")
	}
	return nil
}

// ratchetLatestAttempts keeps the newest attempt per logical ID ordered by
// (epoch, sequence): a reseal after abort/reject supersedes it.
func ratchetLatestAttempts(ids []string, logical func(string) string) []string {
	order := func(id string) (int64, int64) {
		e, s, _ := strings.Cut(id, ":")
		ei, _ := strconv.ParseInt(e, 10, 64)
		si, _ := strconv.ParseInt(s, 10, 64)
		return ei, si
	}
	sorted := append([]string(nil), ids...)
	sort.SliceStable(sorted, func(i, j int) bool {
		ei, si := order(sorted[i])
		ej, sj := order(sorted[j])
		return ei < ej || ei == ej && si < sj
	})
	latest := map[string]string{}
	var keys []string
	for _, id := range sorted {
		l := logical(id)
		if _, ok := latest[l]; !ok {
			keys = append(keys, l)
		}
		latest[l] = id
	}
	out := make([]string, 0, len(keys))
	for _, k := range keys {
		out = append(out, latest[k])
	}
	return out
}

// ratchetInitialOneTimeKey reads recipient one-time key from an Olm v1 prekey
// message (version 3, protobuf field 1). It only selects a local obligation;
// the core authenticates the message.
func ratchetInitialOneTimeKey(body string) (string, error) {
	if body == "" || len(body) > 8192 {
		return "", rfail("invalid")
	}
	raw, err := base64.RawStdEncoding.DecodeString(strings.TrimRight(body, "="))
	if err != nil || len(raw) < 35 || raw[0] != 3 || raw[1] != 0x0a || raw[2] != 32 {
		return "", rfail("invalid")
	}
	return base64.RawStdEncoding.EncodeToString(raw[3:35]), nil
}

// Test seams (nil in production): ratchetBeforeCommit fails a local attempt
// commit; ratchetCoreFor wraps the core of one namespace (operation counts).
var (
	ratchetBeforeCommit func(durable.Namespace) error
	ratchetCoreFor      func(durable.Namespace, ratchetCore) ratchetCore
)

// ratchetFreshKey marks a DeviceKey lookup that must bypass device-list caches.
type ratchetFreshKey struct{}

// ratchetSameContent reports whether a committed record carries the intent's
// content (scope, destination, purpose, reference, body without sentAt).
func ratchetSameContent(r RatchetRecord, in ratchetIntent) bool {
	purpose := in.Purpose
	if purpose == "" {
		purpose = "chat"
	}
	dest := in.Peer
	got := r.Peer
	if in.Scope == "group" {
		dest, got = in.Conversation, r.Conversation
	}
	norm := func(b json.RawMessage) string {
		var v map[string]any
		if json.Unmarshal(b, &v) != nil {
			return string(b)
		}
		delete(v, "sentAt")
		return string(ratchetJSON(v))
	}
	return r.Scope == in.Scope && got == dest && r.Purpose == purpose && r.Reference == in.Reference && norm(r.Body) == norm(in.Body)
}

// ratchetCore is the WASM core boundary (ratchet.Engine).
type ratchetCore interface {
	Apply(ctx context.Context, r ratchet.Request) (ratchet.Response, error)
}

type ratchetDeps struct {
	Store      *durable.Store
	Core       ratchetCore
	Namespace  durable.Namespace
	Admission  func(context.Context, netproto.OlmAdmissionRequest) (json.RawMessage, error)
	Directory  func(context.Context, netproto.OlmDirectoryRequest) (netproto.OlmDirectoryResult, error)
	DeviceKey  func(ctx context.Context, principal, device string) (ed25519.PublicKey, error)
	SignBundle func(olmdir.Bundle) (olmdir.Bundle, error)
	// SignReset signs an explicit recovery transition with the noXa key, and
	// OwnKey is that key's public half (recovery verifies the server's
	// own_state against it). Both optional: without them recovery is unavailable.
	SignReset     func(olmdir.Reset) (olmdir.Reset, error)
	OwnKey        ed25519.PublicKey
	AssertCurrent func() error
	// TrustReset reports a durable, explicitly confirmed identity change of
	// principal whose ratchet reset is not applied yet; TrustResetDone clears
	// it after the reset committed. Both optional.
	// TrustReset returns the token (confirmed fingerprint) of a pending reset
	// or ""; TrustResetDone clears exactly that token (compare-and-clear),
	// only after the NEW key was fetched fresh and pinned.
	TrustReset     func(principal string) (string, error)
	TrustResetDone func(principal, token string) error
	// StoreFull (optional) reports that a send or receive hit the store quota.
	StoreFull    func()
	AttemptTTL   int64
	RefreshEvery time.Duration
	Now          func() time.Time
}

type ratchetReadiness struct {
	identity  string
	epoch     int64
	expiresAt int64
}

type ratchetPin struct {
	Epoch    int64  `json:"epoch"`
	Identity string `json:"identity"`
	Signing  string `json:"signing"`
}

// ratchetTrustValue is the protected trust record value. Noxa is the pinned
// noXa device key (base64) or nil after an explicitly confirmed root change.
type ratchetTrustValue struct {
	Principal string      `json:"principal"`
	Device    string      `json:"device"`
	Noxa      *string     `json:"noxa"`
	Pin       *ratchetPin `json:"pin,omitempty"`
	// History keeps the pins a verified reset chain left behind (by epoch),
	// for receiving delayed old-epoch deliveries only.
	History []ratchetHistoryPin `json:"history,omitempty"`
}

// ratchetHistoryPin is a pin a verified reset chain left behind, with when it
// was retired. It is accepted for receiving only within
// ratchetHistoricalReceiveWindow of that (delayed delivery), never after:
// the peer may have reset because the old key was lost or compromised.
type ratchetHistoryPin struct {
	ratchetPin
	RetiredAt int64 `json:"retired_at"`
}

const ratchetHistoricalReceiveWindow = 7 * 24 * 3600

type ratchetTrusted struct {
	id      string
	key     ed25519.PublicKey
	pin     *ratchetPin
	history []ratchetHistoryPin
}

type ratchetKeptClaim struct {
	id, key string
	until   int64
}

type ratchetLogical struct {
	AttemptID string
	State     string
}

type ratchetConsumer struct {
	d      ratchetDeps
	ctx    context.Context
	cancel context.CancelFunc
	closed atomic.Bool

	// serial runs one operation at a time; every field below is guarded by it.
	serial  sync.Mutex
	ready   *ratchetReadiness
	readyAt time.Time
	sticky  error
	// stickyState mirrors sticky's code for lock-free status reads
	// (diagnostics must not wait behind a long drain on serial).
	stickyState atomic.Value // string
	identity    string
	claims      map[string]ratchetKeptClaim
	skewed      map[string]bool
	projectors  []func(RatchetRecord, bool)
	controls    []func(RatchetControl)
	quarantined map[string]RatchetQuarantine
	qorder      []string
	sessions    map[durable.SessionContext]string
	retired     map[string]bool
	unretirable map[string]bool // obligations the core could not retire (not re-asked this session)

	// receiveLogged: receive failures already written to the client log.
	receiveLogged map[string]bool

	// storeFullNoted: the full store was already reported this session.
	storeFullNoted bool
}

// noteStoreFull reports a store at its quota once per session. A full store
// is retried on every drain; nothing is deleted to make room.
func (c *ratchetConsumer) noteStoreFull(err error) {
	if c.d.StoreFull == nil || c.storeFullNoted || !errors.Is(err, durable.ErrExhausted) {
		return
	}
	c.storeFullNoted = true
	c.d.StoreFull()
}

func newRatchetConsumer(d ratchetDeps) (*ratchetConsumer, error) {
	if d.AttemptTTL == 0 {
		d.AttemptTTL = 300
	}
	// attemptTTL must exceed the abort margin and leave a fresh 1 h claim able
	// to cover a resend (browser mirror: invalid_config).
	if d.AttemptTTL < ratchetDeadlineMargin+5 || d.AttemptTTL > 3000 {
		return nil, rfail("invalid_config")
	}
	if d.RefreshEvery <= 0 {
		d.RefreshEvery = time.Hour
	}
	if d.Now == nil {
		d.Now = time.Now
	}
	if d.Store == nil || d.Core == nil || d.Admission == nil || d.Directory == nil || d.DeviceKey == nil || d.SignBundle == nil || d.AssertCurrent == nil {
		return nil, rfail("invalid_config")
	}
	ctx, cancel := context.WithCancel(context.Background())
	return &ratchetConsumer{d: d, ctx: ctx, cancel: cancel, claims: map[string]ratchetKeptClaim{}, skewed: map[string]bool{},
		quarantined: map[string]RatchetQuarantine{}, retired: map[string]bool{}, unretirable: map[string]bool{}}, nil
}

func (c *ratchetConsumer) now() int64 { return c.d.Now().Unix() }

// project registers fn, called after each durable commit (isNew from the
// durable receive outcome). Views are never receipt proof.
func (c *ratchetConsumer) project(fn func(RatchetRecord, bool)) {
	c.serial.Lock()
	defer c.serial.Unlock()
	c.projectors = append(c.projectors, fn)
}

// close fences the consumer, cancels its network waits and awaits the
// operation in flight before returning (store release happens afterwards).
func (c *ratchetConsumer) close() {
	c.closed.Store(true)
	c.cancel()
	c.serial.Lock()
	c.serial.Unlock() //nolint:staticcheck // awaiting the in-flight operation
}

func (c *ratchetConsumer) check() error {
	if c.closed.Load() {
		return rfail("fenced")
	}
	if err := c.d.AssertCurrent(); err != nil {
		return &ratchetError{Code: "fenced", Err: err}
	}
	return nil
}

func (c *ratchetConsumer) emit(rec RatchetRecord, isNew bool) error {
	if err := c.check(); err != nil {
		return err
	}
	if rec.Purpose == "control" {
		// Controls never reach chat/activity/search/export projections.
		return c.emitControl(rec, isNew)
	}
	for _, fn := range c.projectors {
		func() {
			defer func() { _ = recover() }() // views are not receipt proof
			fn(rec, isNew)
		}()
		if err := c.check(); err != nil {
			return err
		}
	}
	return nil
}

func (c *ratchetConsumer) sleep(d time.Duration) error {
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-t.C:
		return nil
	case <-c.ctx.Done():
		return rfail("fenced")
	}
}

// net retries a server rate limit with bounded backoff (the server checks
// limits before any handler action); afterwards it is retryable with a hint.
func (c *ratchetConsumer) net(fn func() error) error {
	for i := 0; ; i++ {
		if err := c.check(); err != nil {
			return err
		}
		err := fn()
		if err == nil {
			return c.check()
		}
		if ratchetCode(err) != "rate-limit" {
			return err
		}
		if i >= 7 {
			var r *ratchetError
			if errors.As(err, &r) {
				r.RetryAfter = 3 * time.Second
			}
			return err
		}
		if e := c.sleep(time.Duration(400*(i+1)) * time.Millisecond); e != nil {
			return e
		}
	}
}

func (c *ratchetConsumer) call(r netproto.OlmAdmissionRequest, out any) error {
	return c.net(func() error {
		data, err := c.d.Admission(c.ctx, r)
		if err != nil {
			return err
		}
		if out == nil || len(data) == 0 || string(data) == "null" {
			if out != nil {
				return rfail("invalid")
			}
			return nil
		}
		if json.Unmarshal(data, out) != nil {
			return rfail("invalid")
		}
		return nil
	})
}

func (c *ratchetConsumer) directory(r netproto.OlmDirectoryRequest) (netproto.OlmDirectoryResult, error) {
	var out netproto.OlmDirectoryResult
	err := c.net(func() error {
		var e error
		out, e = c.d.Directory(c.ctx, r)
		return e
	})
	return out, err
}

func (c *ratchetConsumer) read(refs ...durable.Ref) (durable.Snapshot, error) {
	if err := c.check(); err != nil {
		return durable.Snapshot{}, err
	}
	s, err := c.d.Store.Read(refs...)
	if err != nil {
		return s, err
	}
	return s, c.check()
}

func (c *ratchetConsumer) authority() (durable.AccountAuthority, error) {
	s, err := c.read()
	if err != nil {
		return durable.AccountAuthority{}, err
	}
	a, err := c.d.Store.AccountAuthority(s.Fence)
	if err != nil {
		return a, err
	}
	if a.Blocked || a.AccountID == "" || a.Epoch < 1 {
		return a, rfail("recovery_required")
	}
	return a, c.check()
}

// handoff rechecks account authority immediately before a network handoff.
func (c *ratchetConsumer) handoff(a durable.AccountAuthority, r netproto.OlmAdmissionRequest, out any) error {
	if err := c.d.Store.CheckAccountAuthority(a); err != nil {
		return err
	}
	r.AccountEpoch = a.Epoch
	return c.call(r, out)
}

// coreApply waits for a core slot; environment failures are retryable
// core_unavailable, while errors the core itself reports stay uncoded so the
// receive stage relabels them deterministically.
func (c *ratchetConsumer) coreApply(r ratchet.Request) (ratchet.Response, error) {
	if err := c.check(); err != nil {
		return ratchet.Response{}, err
	}
	r.Key = c.d.Store.CoreKey()
	defer clear(r.Key)
	var out ratchet.Response
	var err error
	for i := 0; i < 50; i++ {
		out, err = c.d.Core.Apply(c.ctx, r)
		if err == nil || err.Error() != "ratchet core busy" {
			break
		}
		if e := c.sleep(20 * time.Millisecond); e != nil {
			return out, e
		}
	}
	if err != nil {
		if strings.HasPrefix(err.Error(), "ratchet: ") {
			return out, err
		}
		return out, &ratchetError{Code: "core_unavailable", Err: err}
	}
	return out, c.check()
}

func (c *ratchetConsumer) refs(kind string) ([]durable.Ref, error) {
	var out []durable.Ref
	after := ""
	for {
		if err := c.check(); err != nil {
			return nil, err
		}
		page, err := c.d.Store.PendingRefs(kind, after, 200)
		if err != nil {
			return nil, err
		}
		out = append(out, page...)
		if len(page) < 200 {
			return out, nil
		}
		after = page[len(page)-1].ID
	}
}

func (c *ratchetConsumer) readMany(refs []durable.Ref) (map[durable.Ref]durable.Record, error) {
	out := map[durable.Ref]durable.Record{}
	for i := 0; i < len(refs); i += 200 {
		end := min(i+200, len(refs))
		s, err := c.read(refs[i:end]...)
		if err != nil {
			return nil, err
		}
		for k, v := range s.Records {
			out[k] = v
		}
	}
	return out, nil
}
