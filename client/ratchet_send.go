package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"log"
	"sort"
	"strconv"
	"strings"

	"noxa/internal/e2ee/admission"
	"noxa/internal/e2ee/durable"
	"noxa/internal/e2ee/olmdir"
	"noxa/internal/e2ee/ratchet"
	"noxa/internal/netproto"
)

// --- Sending -------------------------------------------------------------------

// send runs one logical operation. A logical ID that already has a committed
// operation ALWAYS yields its original archive, whatever body is passed now.
func (c *ratchetConsumer) send(intent ratchetIntent) (RatchetOutcome, error) {
	c.serial.Lock()
	defer c.serial.Unlock()
	for tries := 0; ; tries++ {
		if err := c.check(); err != nil {
			return RatchetOutcome{}, err
		}
		if err := c.ensureReady(); err != nil {
			return RatchetOutcome{}, err
		}
		out, err := c.sendOnce(intent)
		c.noteStoreFull(err)
		// A concurrent consumer of this namespace won the snapshot. Nothing
		// was committed or transported for this intent; start over.
		if ratchetCode(err) != "local_conflict" || tries >= ratchetLocalRetry {
			return out, err
		}
		c.sessions = nil
	}
}

func (c *ratchetConsumer) sendOnce(intent ratchetIntent) (RatchetOutcome, error) {
	a, err := c.authority()
	if err != nil {
		return RatchetOutcome{}, err
	}
	lref := durable.Ref{Kind: durable.Logical, ID: intent.LogicalID}
	s, err := c.read(lref)
	if err != nil {
		return RatchetOutcome{}, err
	}
	if r := s.Records[lref]; r.Revision > 0 {
		var logical ratchetLogical
		if json.Unmarshal(r.Data, &logical) != nil {
			return RatchetOutcome{}, rfail("corrupt")
		}
		if logical.State != "rejected" && logical.State != "aborted" {
			return c.resolve(logical.AttemptID, a, true)
		}
		// A terminal non-accepted intent may be resealed with NEW ratchet
		// state, but only with its original committed content.
		_, rec, err := c.outcome(logical.AttemptID)
		if err != nil {
			return RatchetOutcome{}, err
		}
		if rec.Purpose == "control" {
			// A short-lived control is never resealed: its outcome stands.
			return c.resolve(logical.AttemptID, a, true)
		}
		if _, _, expired := ratchetBodyDisappearing(rec.Body); expired {
			// A disappeared message's archive is redacted: never seal the
			// marker as new content; its outcome stands.
			return c.resolve(logical.AttemptID, a, true)
		}
		return c.seal(a, ratchetIntent{LogicalID: rec.LogicalID, Scope: rec.Scope, Peer: rec.Peer, Conversation: rec.Conversation, Purpose: rec.Purpose, Reference: rec.Reference, Body: rec.Body}, true)
	}
	return c.seal(a, intent, false)
}

type ratchetRoster struct {
	Revision int64              `json:"revision"`
	Epoch    int64              `json:"epoch"`
	Rosters  []admission.Roster `json:"rosters"`
	Targets  []admission.Target `json:"targets"`
}

type ratchetPlan struct {
	t            admission.Target
	trusted      ratchetTrusted
	binding      ratchet.Binding
	context      durable.SessionContext
	prior        string
	claim        *ratchetKeptClaim
	claimKey     string
	pendingClaim *durable.SessionClaim
	replaces     string
}

func ratchetBodySentAt(body json.RawMessage, fallback float64) float64 {
	var b struct {
		SentAt json.Number `json:"sentAt"`
	}
	if json.Unmarshal(body, &b) == nil {
		if f, err := b.SentAt.Float64(); err == nil && f > 0 {
			return f
		}
	}
	return fallback
}

// ratchetClaimBucket is the window (seconds) of one deterministic claim ID;
// a claim is reserved for an hour, so one from two windows back may still cover.
// Each window has ratchetClaimSlots deterministic IDs.
const (
	ratchetClaimBucket = 1800
	ratchetClaimSlots  = 4
)

// ratchetClaimID names a claim reservation slot for a target device in one
// window, so a later consumer finds it again (ratchetSavedClaim).
func ratchetClaimID(scope string, bucket int64, slot int) string {
	sum := sha256.Sum256([]byte(scope))
	return "claim:" + hex.EncodeToString(sum[:16]) + ":" + strconv.FormatInt(bucket, 10) + ":" + strconv.Itoa(slot)
}

// ratchetSavedClaim returns the request of a durable claim reservation made
// by this account for target t under the same trust record.
func ratchetSavedClaim(r durable.Record, a durable.AccountAuthority, trustID string, t admission.Target) (netproto.OlmDirectoryRequest, bool) {
	var saved struct {
		AccountID    string
		AccountEpoch int64
		TrustID      string
		Request      []byte
	}
	var request netproto.OlmDirectoryRequest
	if r.Revision == 0 || json.Unmarshal(r.Data, &saved) != nil || json.Unmarshal(saved.Request, &request) != nil {
		return request, false
	}
	return request, saved.AccountID == a.AccountID && saved.AccountEpoch == a.Epoch && saved.TrustID == trustID &&
		request.Action == "claim" && request.Principal == t.Principal && request.DeviceID == t.Device && request.AccountEpoch == a.Epoch
}

// claimFrom sends a reserved claim request and verifies and adopts the
// returned key's bundle for target t.
func (c *ratchetConsumer) claimFrom(m admission.Manifest, t admission.Target, trusted ratchetTrusted, request netproto.OlmDirectoryRequest) (ratchetTrusted, *ratchetKeptClaim, error) {
	result, err := c.directory(request)
	if err != nil {
		log.Printf("ratchet: key claim for device %s of %s failed: %s", t.Device, ratchetShortID(t.Principal), ratchetDetail(err))
		return trusted, nil, ratchetClaimError(err)
	}
	expected := t.Identity
	if trusted.pin != nil {
		expected = trusted.pin.Identity
	}
	selected, err := verifyReservedClaim(result.Bundle, olmTrustExpectation{SigningKey: trusted.key, Server: m.Server, Principal: t.Principal, Device: t.Device,
		AccountEpoch: t.AccountEpoch, Identity: expected}, result.KeyID, request.ClaimUntil, c.d.Now())
	if err != nil {
		return trusted, nil, &ratchetError{Code: "invalid_claim", Err: err}
	}
	if trusted, err = c.adopt(trusted, *result.Bundle); err != nil {
		return trusted, nil, err
	}
	return trusted, &ratchetKeptClaim{id: request.RequestID, key: selected.Key, until: request.ClaimUntil}, nil
}

func (c *ratchetConsumer) seal(a durable.AccountAuthority, in ratchetIntent, reused bool) (RatchetOutcome, error) {
	if in.Purpose == "" {
		in.Purpose = "chat"
	}
	control := in.Purpose == "control"
	if (in.Scope != "direct" && in.Scope != "group") || (in.Purpose != "chat" && in.Purpose != "edit" && in.Purpose != "delete" && !control) ||
		(in.Purpose == "chat" || control) == (in.Reference != "") || !json.Valid(in.Body) || !olmdir.ValidText(in.LogicalID) {
		return RatchetOutcome{}, rfail("invalid")
	}
	deadline := c.now() + c.d.AttemptTTL
	if control {
		body, err := admission.ValidateControlSend(in.Body, c.now())
		if err != nil || in.Scope != "direct" || !olmdir.ValidText(in.Device) || in.Device == c.d.Namespace.Device {
			return RatchetOutcome{}, rfail("invalid")
		}
		deadline = min(deadline, body.ExpiresAt, c.now()+admission.MaxControlTTL)
		if deadline-c.now() < ratchetDeadlineMargin+5 {
			return RatchetOutcome{}, rfail("invalid")
		}
	} else if in.Device != "" {
		return RatchetOutcome{}, rfail("invalid")
	}
	req := netproto.OlmAdmissionRequest{Action: "snapshot", Scope: in.Scope}
	if control {
		req.TargetDevice = in.Device
	}
	if in.Scope == "direct" {
		req.Peer = in.Peer
	} else {
		req.Conversation = in.Conversation
	}
	var roster ratchetRoster
	if err := c.handoff(a, req, &roster); err != nil {
		if ratchetCode(err) == "exhausted" {
			// The server's roster holds a device without an Olm publication.
			return RatchetOutcome{}, &ratchetError{Code: "device_unpublished", Err: err}
		}
		return RatchetOutcome{}, err
	}
	ns := c.d.Namespace
	m := admission.Manifest{Version: admission.Version, Server: ns.Server, Sender: ns.Principal, Device: ns.Device, AccountEpoch: a.Epoch,
		AttemptID: strconv.FormatInt(a.NextAttempt+1, 10), LogicalID: in.LogicalID, Purpose: in.Purpose, Reference: in.Reference, Scope: in.Scope,
		Deadline: deadline, Rosters: roster.Rosters, Targets: roster.Targets}
	if in.Scope == "direct" {
		m.Peer = in.Peer
	} else {
		m.Conversation, m.Revision, m.Epoch = in.Conversation, roster.Revision, roster.Epoch
	}
	if control {
		// Exactly the named, currently authorized device (plus the local
		// archive target): never an implicit fanout.
		var targets []admission.Target
		found := false
		for _, t := range m.Targets {
			if t.Local || t.Principal == in.Peer && t.Device == in.Device {
				found = found || !t.Local
				targets = append(targets, t)
			}
		}
		if !found {
			return RatchetOutcome{}, rfail("device_unavailable")
		}
		m.Targets = targets
	}
	if err := ratchetCheckFanout(in.Scope, m.Targets); err != nil {
		return RatchetOutcome{}, err
	}
	locals := 0
	for _, t := range m.Targets {
		if t.Local {
			locals++
			if t.Principal != m.Sender || t.Device != m.Device || t.AccountEpoch != a.Epoch || t.Identity != c.identity {
				return RatchetOutcome{}, rfail("local_identity_mismatch")
			}
		}
	}
	if locals != 1 {
		return RatchetOutcome{}, rfail("local_identity_mismatch")
	}
	sessions, err := c.sessionIndex()
	if err != nil {
		return RatchetOutcome{}, err
	}
	covers := func(until int64) bool { return until > c.now()+c.d.AttemptTTL+60 }
	var plans []ratchetPlan
	// Every non-local target is required: an unverifiable device fails the
	// whole operation rather than being silently omitted.
	for _, t := range m.Targets {
		if t.Local {
			continue
		}
		trusted, err := c.trust(t.Principal, t.Device)
		if err != nil {
			log.Printf("ratchet: device %s of %s is not trusted: %s", t.Device, ratchetShortID(t.Principal), ratchetDetail(err))
			return RatchetOutcome{}, err
		}
		if trusted, err = c.promote(a, trusted, t.Principal, t.Device, t.AccountEpoch, t.Identity, false); err != nil {
			log.Printf("ratchet: device %s of %s changed keys: %s", t.Device, ratchetShortID(t.Principal), ratchetDetail(err))
			return RatchetOutcome{}, err
		}
		p := ratchetPlan{t: t, trusted: trusted, binding: admission.ExpectedBinding(m, t), context: c.sessionContext(a, t)}
		// Without a verified Olm pin (first contact or a confirmed root change)
		// a fresh signed claim is required even if a session exists.
		if trusted.pin != nil {
			p.prior = sessions[p.context]
		}
		if p.prior != "" {
			// A first-contact session whose claim-carrying attempt was never
			// accepted has no server session row: resend with its ORIGINAL
			// reserved claim while that still covers the deadline; otherwise
			// replace it (retired in the same commit) with a fresh claim.
			ps, err := c.read(durable.Ref{Kind: durable.Session, ID: p.prior})
			if err != nil {
				return RatchetOutcome{}, err
			}
			st, ok, err := readSession(ps, p.prior)
			if err != nil {
				return RatchetOutcome{}, err
			}
			if !ok {
				return RatchetOutcome{}, rfail("local_conflict")
			}
			if st.Pending != nil && covers(st.Pending.ClaimUntil) {
				p.pendingClaim = st.Pending
			} else if st.Pending != nil {
				p.replaces, p.prior = p.prior, ""
			}
		}
		p.claimKey = string(ratchetJSON([]any{a.AccountID, a.Epoch, t.Principal, t.Device, t.AccountEpoch, t.Identity}))
		kept, haveKept := c.claims[p.claimKey]
		if p.prior == "" && haveKept && covers(kept.until) && trusted.pin != nil {
			// The reservation from a lost local_conflict race is still ours on
			// the server; reuse it instead of spending more claim budget.
			p.claim = &kept
		} else if p.prior == "" {
			// A retry after a reconnect or restart first replays a durable
			// reservation for this device that still covers the deadline: the
			// server answers a replayed request ID with the same key, so retry
			// waves do not drain the device's one-time keys.
			bucket := c.now() / ratchetClaimBucket
			scope := c.d.Namespace.Device + "\x00" + p.claimKey // claimed_by is the principal, shared by its devices
			var refs []durable.Ref
			for back := int64(0); back < 3; back++ {
				for slot := 0; slot < ratchetClaimSlots; slot++ {
					refs = append(refs, durable.Ref{Kind: durable.Claim, ID: ratchetClaimID(scope, bucket-back, slot)})
				}
			}
			saved, err := c.read(refs...)
			if err != nil {
				return RatchetOutcome{}, err
			}
			for _, ref := range refs {
				request, ok := ratchetSavedClaim(saved.Records[ref], a, trusted.id, t)
				if !ok || !covers(request.ClaimUntil) {
					continue
				}
				replayed, claim, err := c.claimFrom(m, t, trusted, request)
				if err != nil {
					continue // used or lapsed on the server: claim afresh
				}
				trusted, p.claim = replayed, claim
				break
			}
			// A fresh claim takes the next unused slot of this window, so a
			// later consumer finds it too; random only once all are used.
			slot := 0
			nextID := func() string {
				for ; slot < ratchetClaimSlots; slot++ {
					if saved.Records[refs[slot]].Revision == 0 {
						slot++
						return refs[slot-1].ID
					}
				}
				return newClientMsgID()
			}
			for claimID := nextID(); p.claim == nil; {
				until := c.now() + 3600
				request := netproto.OlmDirectoryRequest{RequestID: claimID, Action: "claim", Principal: t.Principal, DeviceID: t.Device, AccountEpoch: a.Epoch, ClaimUntil: until}
				cs, err := c.read(durable.Ref{Kind: durable.Trust, ID: trusted.id}, durable.Ref{Kind: durable.Claim, ID: claimID})
				if err != nil {
					return RatchetOutcome{}, err
				}
				raw, _ := json.Marshal(request)
				if _, err = c.d.Store.ReserveClaim(cs, claimID, trusted.id, raw); err != nil {
					return RatchetOutcome{}, err
				}
				if err = c.d.Store.CheckAccountAuthority(a); err != nil {
					return RatchetOutcome{}, err
				}
				if trusted, p.claim, err = c.claimFrom(m, t, trusted, request); ratchetCode(err) == "conflict" && strings.HasPrefix(claimID, "claim:") {
					claimID = nextID() // the server knows this ID from a wiped store
					continue
				}
				if err != nil {
					return RatchetOutcome{}, err
				}
			}
			p.trusted = trusted
			c.claims[p.claimKey] = *p.claim
		}
		plans = append(plans, p)
	}
	accountRef := durable.Ref{Kind: durable.Account, ID: a.AccountID}
	refs := []durable.Ref{{Kind: durable.Logical, ID: in.LogicalID}, accountRef}
	seen := map[durable.Ref]bool{refs[0]: true, refs[1]: true}
	add := func(r durable.Ref) {
		if !seen[r] {
			seen[r] = true
			refs = append(refs, r)
		}
	}
	for _, p := range plans {
		add(durable.Ref{Kind: durable.Trust, ID: p.trusted.id})
		if p.prior != "" {
			add(durable.Ref{Kind: durable.Session, ID: p.prior})
		}
		if p.replaces != "" {
			add(durable.Ref{Kind: durable.Session, ID: p.replaces})
		}
	}
	before, err := c.read(refs...)
	if err != nil {
		return RatchetOutcome{}, err
	}
	account := string(before.Records[accountRef].Data)
	sentAt := ratchetBodySentAt(in.Body, float64(c.d.Now().UnixMilli())/1000)
	record := RatchetRecord{Protocol: ratchetProtocol, Provenance: "authenticated", Sender: m.Sender, SenderDevice: m.Device, LogicalID: in.LogicalID,
		Key: ratchetSemanticKey(m.Sender, in.LogicalID), Scope: in.Scope, Purpose: in.Purpose, Device: in.Device, Reference: in.Reference, Body: in.Body, SentAt: sentAt, Self: true}
	if in.Scope == "direct" {
		record.Peer = in.Peer
	} else {
		record.Conversation = in.Conversation
	}
	if in.Reference != "" {
		record.ReferenceKey = ratchetSemanticKey(m.Sender, in.Reference)
	}
	if control {
		// The sealed payload carries the data; the archive never keeps it.
		record.Body = admission.ControlArchiveBody(in.Body)
	}
	var packets []durable.SendCandidate
	var copies []admission.Copy
	for _, p := range plans {
		var prior *durable.SessionState
		if p.prior != "" {
			st, ok, err := readSession(before, p.prior)
			if err != nil {
				return RatchetOutcome{}, err
			}
			if !ok || st.Retired || st.Context != p.context {
				return RatchetOutcome{}, rfail("local_conflict")
			}
			// The pending claim decided above must still be the recorded one.
			if (st.Pending == nil) != (p.pendingClaim == nil) || st.Pending != nil && *st.Pending != *p.pendingClaim {
				return RatchetOutcome{}, rfail("local_conflict")
			}
			prior = &st
		}
		if p.replaces != "" {
			// Replace only a session STILL pending with a claim that cannot
			// cover this attempt; if another consumer established it meanwhile,
			// start over and reuse it instead of burning a claim.
			st, ok, err := readSession(before, p.replaces)
			if err != nil || !ok || st.Retired || st.Pending == nil || covers(st.Pending.ClaimUntil) {
				return RatchetOutcome{}, rfail("local_conflict")
			}
		}
		plaintext, err := admission.SealPayload(m, p.t, in.Body)
		if err != nil {
			return RatchetOutcome{}, rfail("invalid")
		}
		binding := p.binding
		r := ratchet.Request{Binding: &binding, Plaintext: plaintext}
		if prior != nil {
			r.Op, r.Session = ratchet.Encrypt, string(prior.Snapshot)
		} else {
			r.Op, r.Account, r.PeerIdentity, r.OneTimeKey = ratchet.Outbound, account, p.t.Identity, p.claim.key
		}
		result, err := c.coreApply(r)
		if err != nil {
			return RatchetOutcome{}, err
		}
		if result.Envelope == nil || result.SessionID == "" || result.Session == "" {
			return RatchetOutcome{}, rfail("core_unavailable")
		}
		sessionID := durable.SessionRef(result.SessionID)
		if p.prior != "" && p.prior != sessionID {
			return RatchetOutcome{}, rfail("local_conflict")
		}
		claim := p.pendingClaim
		if p.claim != nil {
			claim = &durable.SessionClaim{ClaimID: p.claim.id, ClaimUntil: p.claim.until}
		}
		envelope, _ := json.Marshal(result.Envelope)
		packet := durable.SendCandidate{SessionID: sessionID, TrustID: p.trusted.id, Replaces: p.replaces, State: []byte(result.Session), Envelope: envelope, Context: p.context, Claim: claim}
		cp := admission.Copy{Principal: p.t.Principal, Device: p.t.Device, AccountEpoch: p.t.AccountEpoch, SessionID: result.SessionID, Envelope: envelope}
		if claim != nil {
			cp.ClaimID = claim.ClaimID
		}
		packets, copies = append(packets, packet), append(copies, cp)
	}
	parts, err := admission.Freeze(&m, copies)
	if err != nil {
		return RatchetOutcome{}, rfail("invalid")
	}
	// Extend the exact pre-crypto snapshot with the new session refs; any
	// concurrent change to the prior reads aborts the whole immutable batch.
	for _, p := range packets {
		add(durable.Ref{Kind: durable.Session, ID: p.SessionID})
	}
	commit, err := c.read(refs...)
	if err != nil {
		return RatchetOutcome{}, err
	}
	for r, v := range before.Records {
		if commit.Records[r].Revision != v.Revision {
			return RatchetOutcome{}, rfail("local_conflict")
		}
	}
	if hook := ratchetBeforeCommit; hook != nil {
		if err := hook(c.d.Namespace); err != nil {
			return RatchetOutcome{}, err
		}
	}
	committed, err := c.d.Store.CommitAttempt(commit, m, parts, packets, ratchetJSON(record))
	if ratchetCode(err) == "conflict" {
		return RatchetOutcome{}, &ratchetError{Code: "local_conflict", Err: err}
	}
	if err != nil {
		return RatchetOutcome{}, err
	}
	// This consumer never re-commits a frozen attempt: "reused" means the
	// sequence belongs to another writer. Never resolve its archive as ours.
	if committed.Reused {
		return RatchetOutcome{}, rfail("local_conflict")
	}
	for _, p := range plans {
		if p.claim != nil {
			delete(c.claims, p.claimKey)
		}
	}
	if err = c.check(); err != nil {
		pending := record
		pending.Body = append(json.RawMessage(nil), record.Body...)
		pending.Transport, pending.Status = RatchetTransport{Attempt: durable.AttemptID(m)}, "pending"
		return RatchetOutcome{}, withCommitted(err, RatchetOutcome{Record: pending, Reused: reused})
	}
	for _, p := range packets {
		sessions[p.Context] = p.SessionID
	}
	return c.resolve(durable.AttemptID(m), a, reused)
}

func (c *ratchetConsumer) outcome(id string) (durable.OutboundRecord, RatchetRecord, error) {
	ref := durable.Ref{Kind: durable.Outbox, ID: id}
	s, err := c.read(ref)
	if err != nil {
		return durable.OutboundRecord{}, RatchetRecord{}, err
	}
	r := s.Records[ref]
	if r.Revision == 0 {
		return durable.OutboundRecord{}, RatchetRecord{}, rfail("invalid")
	}
	var op durable.OutboundRecord
	var rec RatchetRecord
	if json.Unmarshal(r.Data, &op) != nil || json.Unmarshal(op.Archive, &rec) != nil {
		return op, rec, rfail("corrupt")
	}
	return op, rec, nil
}

func ratchetTerminal(state string) bool {
	return state == "accepted" || state == "rejected" || state == "aborted"
}

// ratchetResolveOrder picks the unretired committed attempts one drain
// resolves: the OLDEST window first (an unresolved old attempt is a gap that
// keeps the retired-through watermark and so admission backpressure stuck;
// never strand it behind newer ones) plus the newest window, each at most
// window long, in sequence order without duplicates. Callers pass only
// attempts not yet retired (durably or in this session). Reach is
// conditional: attempts in the middle are reached as the oldest window
// retires; an old attempt whose retirement fails permanently keeps its slot.
func ratchetResolveOrder(ids []string, window int) []string {
	sorted := append([]string(nil), ids...)
	sort.Slice(sorted, func(i, j int) bool { return ratchetAttemptSeq(sorted[i]) < ratchetAttemptSeq(sorted[j]) })
	if len(sorted) <= 2*window {
		return sorted
	}
	return append(sorted[:window:window], sorted[len(sorted)-window:]...)
}

func ratchetAttemptSeq(id string) int64 {
	_, s, _ := strings.Cut(id, ":")
	n, _ := strconv.ParseInt(s, 10, 64)
	return n
}

// resolve settles exactly one committed attempt; it never seals a new one.
func (c *ratchetConsumer) resolve(id string, a durable.AccountAuthority, reused bool) (RatchetOutcome, error) {
	op, record, err := c.outcome(id)
	if err != nil {
		return RatchetOutcome{}, err
	}
	if op.Receipt == nil {
		if err = c.settle(id, a); err != nil {
			// Still uncertain (or clock skew): views show the ORIGINAL committed
			// text as pending; a later drain resolves it exactly.
			pending := record
			pending.Transport, pending.Status = RatchetTransport{Attempt: id}, "pending"
			if ratchetCode(err) != "fenced" {
				_ = c.emit(pending, false)
			}
			return RatchetOutcome{}, withCommitted(err, RatchetOutcome{Record: pending, Reused: reused})
		}
		if op, record, err = c.outcome(id); err != nil {
			return RatchetOutcome{}, withCommitted(err, RatchetOutcome{Record: record, Reused: reused})
		}
	}
	receipt := *op.Receipt
	// The terminal receipt is committed: retirement is best-effort
	// housekeeping that a later drain repeats; it never changes the outcome.
	if err = c.retire(id); ratchetCode(err) == "fenced" {
		return RatchetOutcome{}, withCommitted(err, RatchetOutcome{Record: record, Receipt: &receipt, Reused: reused})
	}
	projected := record
	projected.Transport = RatchetTransport{Message: receipt.MessageID, Attempt: id}
	projected.Status, projected.Reason = receipt.State, receipt.Reason
	if err = c.emit(projected, false); ratchetCode(err) == "fenced" {
		return RatchetOutcome{}, withCommitted(err, RatchetOutcome{Record: projected, Receipt: &receipt, Reused: reused})
	}
	out := RatchetOutcome{Record: projected, Receipt: &receipt, Reused: reused}
	if receipt.State != "accepted" {
		code := receipt.Reason
		if code == "" {
			code = receipt.State
		}
		return RatchetOutcome{}, &ratchetError{Code: code, Committed: &out}
	}
	return out, nil
}

// settle obtains and commits the terminal receipt of an uncertain attempt.
func (c *ratchetConsumer) settle(id string, a durable.AccountAuthority) error {
	s, err := c.read()
	if err != nil {
		return err
	}
	meta, err := c.d.Store.AttemptStatusRequest(s.Fence, id)
	if err != nil {
		return err
	}
	m := meta.Manifest
	var result admission.Receipt
	if err = c.call(netproto.OlmAdmissionRequest{Action: "status", AccountEpoch: m.AccountEpoch, AttemptID: m.AttemptID}, &result); err != nil {
		return err
	}
	// An attempt the server never saw cannot be begun after its deadline:
	// fence it with a metadata-only abort. Margin: a begin that may land
	// at/after the deadline is aborted (and resealed), not misreported.
	expired := m.Deadline <= c.now()+ratchetDeadlineMargin
	if !expired && c.skewed[id] && !ratchetTerminal(result.State) {
		return rfail("clock_skew")
	}
	if !ratchetTerminal(result.State) {
		var wire *durable.AttemptDescriptor
		if s, err = c.read(); err != nil {
			return err
		}
		if w, err := c.d.Store.AttemptWire(s.Fence, id); err == nil {
			wire = &w
		} else if code := ratchetCode(err); code != "fenced" && code != "revoked" && code != "conflict" {
			return err
		}
		if err = c.check(); err != nil {
			return err
		}
		abort := func() error {
			return c.call(netproto.OlmAdmissionRequest{Action: "abort", AccountEpoch: m.AccountEpoch, Manifest: &m}, &result)
		}
		if wire != nil && m.AccountEpoch == a.Epoch && (!expired || result.State != "absent") {
			err = c.handoff(a, netproto.OlmAdmissionRequest{Action: "begin", Manifest: &wire.Manifest}, &result)
			if ratchetCode(err) == "invalid" {
				// The server refuses an unexpired deadline (client clock skew):
				// fail without aborting or resealing, so no attempt IDs are
				// burned. Once it is genuinely past, abort.
				if m.Deadline > c.now()+ratchetDeadlineMargin {
					c.skewed[id] = true
					return rfail("clock_skew")
				}
				err = abort()
			}
			if err != nil {
				return err
			}
			if !ratchetTerminal(result.State) {
				for part, data := range wire.Parts {
					if err = c.handoff(a, netproto.OlmAdmissionRequest{Action: "put_part", AttemptID: m.AttemptID, Part: part, Data: data}, nil); err != nil {
						return err
					}
				}
				if err = c.handoff(a, netproto.OlmAdmissionRequest{Action: "finalize", AttemptID: m.AttemptID}, &result); err != nil {
					return err
				}
			}
		} else if err = abort(); err != nil {
			// Trust/epoch changed: a metadata-only abort fences the old attempt
			// without handing its packets to anyone.
			return err
		}
	}
	if !ratchetTerminal(result.State) {
		return rfail("uncertain")
	}
	// Applying an accepted receipt also establishes its sessions, so a
	// concurrent session write elsewhere can lose the CAS: retry.
	return c.casRetry(func() error {
		s, err := c.read(durable.Ref{Kind: durable.Outbox, ID: id}, durable.Ref{Kind: durable.Logical, ID: m.LogicalID})
		if err != nil {
			return err
		}
		if err = c.d.Store.ApplyAttemptResult(s, id, result); err != nil {
			return err
		}
		return c.check()
	})
}

func (c *ratchetConsumer) retire(id string) error {
	if c.retired[id] {
		return nil
	}
	s, err := c.read()
	if err != nil {
		return err
	}
	a, err := c.d.Store.AccountAuthority(s.Fence)
	if err != nil {
		return err
	}
	current := strings.HasPrefix(id, strconv.FormatInt(a.Epoch, 10)+":")
	if !current || !a.Retired.Has(ratchetAttemptSeq(id)) {
		r, err := c.d.Store.AttemptRetirementRequest(s.Fence, id)
		if err != nil {
			return err
		}
		if err = c.call(netproto.OlmAdmissionRequest{Action: "retire_receipt", AttemptID: r.AttemptID, AccountEpoch: r.AccountEpoch, Digest: r.Digest}, nil); err != nil && ratchetCode(err) != "retired" {
			return err
		}
		// Durable progress for the current epoch: later sessions skip it. An
		// older epoch has no watermark, and a full sparse set (exhausted) is
		// remembered for this session only, so neither repeats the network
		// call on every resolve (P3-7).
		if current {
			ns, err := c.read(durable.Ref{Kind: durable.Outbox, ID: id})
			if err != nil {
				return err
			}
			if err = c.d.Store.NoteRetired(ns, id); err != nil && ratchetCode(err) != "exhausted" {
				return err
			}
		}
	}
	c.retired[id] = true
	return nil
}
