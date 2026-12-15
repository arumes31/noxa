package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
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

// --- Receiving -----------------------------------------------------------------

// history replays every authoritative archive (receipts and the latest attempt
// per own logical ID) as non-new, ordered by send time.
func (c *ratchetConsumer) history() ([]RatchetRecord, error) {
	c.serial.Lock()
	defer c.serial.Unlock()
	// Reading the local archive needs no network readiness (P3-4).
	if err := c.check(); err != nil {
		return nil, err
	}
	var out []RatchetRecord
	inboxRefs, err := c.refs(durable.Inbox)
	if err != nil {
		return nil, err
	}
	inbox, err := c.readMany(inboxRefs)
	if err != nil {
		return nil, err
	}
	for _, r := range inbox {
		var saved struct {
			Archive []byte `json:"archive"`
		}
		var rec RatchetRecord
		if json.Unmarshal(r.Data, &saved) == nil && json.Unmarshal(saved.Archive, &rec) == nil && rec.Purpose != "control" {
			out = append(out, rec)
		}
	}
	outboxRefs, err := c.refs(durable.Outbox)
	if err != nil {
		return nil, err
	}
	outbox, err := c.readMany(outboxRefs)
	if err != nil {
		return nil, err
	}
	records := map[string]RatchetRecord{}
	var ids []string
	for ref, r := range outbox {
		var op durable.OutboundRecord
		var rec RatchetRecord
		if json.Unmarshal(r.Data, &op) != nil || op.Attempt == nil || json.Unmarshal(op.Archive, &rec) != nil || rec.Purpose == "control" {
			continue
		}
		rec.Transport = RatchetTransport{Attempt: ref.ID}
		rec.Status = "pending"
		if op.Receipt != nil {
			rec.Transport.Message, rec.Status, rec.Reason = op.Receipt.MessageID, op.Receipt.State, op.Receipt.Reason
		}
		records[ref.ID] = rec
		ids = append(ids, ref.ID)
	}
	for _, id := range ratchetLatestAttempts(ids, func(id string) string { return records[id].LogicalID }) {
		out = append(out, records[id])
	}
	sort.SliceStable(out, func(i, j int) bool { return out[i].SentAt < out[j].SentAt })
	return out, nil
}

type ratchetDelivery struct {
	SourceBundle *olmdir.Bundle      `json:"source_bundle"`
	TargetBundle *olmdir.Bundle      `json:"target_bundle"`
	ID           string              `json:"id"`
	Digest       string              `json:"digest"`
	Manifest     *admission.Manifest `json:"manifest"`
	Copy         *admission.Copy     `json:"copy"`
}

// drain resolves recent committed attempts, then pages deliveries: durable
// receive commit, projection, exact receive_ack. Unreadable copies are
// quarantined (never ACKed); the current placeholder list is returned.
func (c *ratchetConsumer) drain() ([]RatchetQuarantine, error) {
	c.serial.Lock()
	defer c.serial.Unlock()
	if err := c.check(); err != nil {
		return nil, err
	}
	if err := c.ensureReady(); err != nil {
		return nil, err
	}
	a, err := c.authority()
	if err != nil {
		return nil, err
	}
	// Resolve recent committed attempts first: uncertainty never reseals.
	outboxRefs, err := c.refs(durable.Outbox)
	if err != nil {
		return nil, err
	}
	prefix := strconv.FormatInt(a.Epoch, 10) + ":"
	var recent []string
	for _, r := range outboxRefs {
		if strings.HasPrefix(r.ID, prefix) && !a.Retired.Has(ratchetAttemptSeq(r.ID)) {
			recent = append(recent, r.ID)
		}
	}
	// Session-retired attempts never take a window slot.
	unretired := recent[:0:0]
	for _, id := range recent {
		if !c.retired[id] {
			unretired = append(unretired, id)
		}
	}
	for _, id := range ratchetResolveOrder(unretired, ratchetRetireWin) {
		if _, err := c.resolve(id, a, true); err != nil {
			if ratchetCode(err) == "fenced" {
				return nil, err
			}
			// One attempt that cannot be resolved now (even a deterministic
			// local failure) never stops the drain from paging deliveries.
			var r *ratchetError
			if !errors.As(err, &r) || r.Committed == nil {
				log.Printf("ratchet: attempt %s not resolved: %v", id, err)
			}
		}
	}
	after := ""
	for pages := 0; pages < 4096; pages++ {
		var page struct {
			Deliveries *[]json.RawMessage `json:"deliveries"`
			After      string             `json:"after"`
			HasMore    bool               `json:"has_more"`
		}
		if err := c.handoff(a, netproto.OlmAdmissionRequest{Action: "deliveries", After: after}, &page); err != nil {
			return nil, err
		}
		// A successful page always carries a deliveries array (possibly empty
		// after server-side filtering); anything else is malformed.
		if page.Deliveries == nil {
			return nil, rfail("invalid")
		}
		for i, raw := range *page.Deliveries {
			var d ratchetDelivery
			_ = json.Unmarshal(raw, &d)
			qid := d.ID
			if !ratchetValidDeliveryID(qid) {
				// A missing/invalid server ID still gets a stable local key,
				// so it is quarantined once instead of aborting the drain.
				qid = fmt.Sprintf("malformed:%s:%d", after, i)
			}
			// Quarantined copies are retried once per consumer (session) or
			// after resetTrust, not on every drain.
			if _, ok := c.quarantined[qid]; ok {
				continue
			}
			err := c.receive(d, a)
			if err == nil {
				c.unquarantine(qid)
				continue
			}
			c.noteStoreFull(err)
			var r *ratchetError
			// A transport loss after durable commit stops this drain; the next
			// drain replays the stored outcome and exact ACK.
			if code := ratchetCode(err); code == "fenced" || errors.As(err, &r) && r.AfterCommit {
				return nil, err
			}
			code := ratchetCode(err)
			committedElsewhere := false
			if qid == d.ID && (code == "lost_key" || code == "unauthenticated") {
				iref := durable.Ref{Kind: durable.Inbox, ID: qid}
				if s, e := c.d.Store.Read(iref); e == nil {
					committedElsewhere = s.Records[iref].Revision > 0
				}
			}
			disposition := ratchetReceiveDisposition(code, committedElsewhere)
			// Once per distinct outcome and session: a copy that cannot be
			// received stays pending on the server without any other trace.
			if key := disposition + ":" + code; disposition != "skip" && !c.receiveLogged[key] {
				if c.receiveLogged == nil {
					c.receiveLogged = map[string]bool{}
				}
				c.receiveLogged[key] = true
				purpose := "message"
				if d.Manifest != nil && d.Manifest.Purpose == "control" {
					purpose = "key control"
				}
				log.Printf("ratchet: a %s copy was not received (%s, %s)", purpose, logCode(code), disposition)
			}
			if disposition != "quarantine" {
				continue
			}
			// Unreadable ciphertext stays pending on the server and is NEVER
			// passed to legacy decoders or acknowledged.
			q := RatchetQuarantine{ID: qid, Code: code, SeenAt: float64(c.d.Now().UnixMilli()) / 1000}
			if m := d.Manifest; m != nil {
				q.Sender, q.Scope = m.Sender, m.Scope
				switch m.Scope {
				case "direct":
					q.Peer = m.Sender
					if m.Sender == c.d.Namespace.Principal {
						q.Peer = m.Peer
					}
				case "group":
					q.Conversation = m.Conversation
				}
			}
			c.quarantined[qid] = q
			// An unreadable control is never shown as a chat placeholder (it
			// stays unacknowledged like any unreadable copy).
			if d.Manifest == nil || d.Manifest.Purpose != "control" {
				c.qorder = append(c.qorder, qid)
			}
		}
		// Continue across filtered empty pages; a fresh drain restarts at "".
		if !page.HasMore {
			return c.quarantineList(), nil
		}
		if page.After == "" || page.After == after {
			return nil, rfail("invalid")
		}
		after = page.After
	}
	return nil, rfail("exhausted")
}

func (c *ratchetConsumer) unquarantine(id string) {
	if _, ok := c.quarantined[id]; !ok {
		return
	}
	delete(c.quarantined, id)
	for i, q := range c.qorder {
		if q == id {
			c.qorder = append(c.qorder[:i], c.qorder[i+1:]...)
			break
		}
	}
}

func (c *ratchetConsumer) quarantineList() []RatchetQuarantine {
	out := make([]RatchetQuarantine, 0, len(c.qorder))
	for _, id := range c.qorder {
		out = append(out, c.quarantined[id])
	}
	return out
}

// resetTrust runs after the user explicitly confirmed a contact's changed
// identity: it drops that principal's noXa/Olm pins so the next use pins the
// newly trusted chain and re-adopts Olm keys only from bundles it signs.
func (c *ratchetConsumer) resetTrust(principal string) error {
	c.serial.Lock()
	defer c.serial.Unlock()
	if err := c.check(); err != nil {
		return err
	}
	return c.resetTrustRecords(principal)
}

// revokeDevice durably records that principal's device is revoked. The
// durable store keeps a revoked trust record revoked (it can never be
// re-pinned), so server directory data that still lists the device, or
// replays its earlier approval, can no longer make this desktop encrypt to it:
// trust() fails such a target with "revoked" and the whole send fails closed.
func (c *ratchetConsumer) revokeDevice(principal, device string) error {
	if principal == "" || device == "" {
		return rfail("invalid")
	}
	id := ratchetTrustID(principal, device)
	ref := durable.Ref{Kind: durable.Trust, ID: id}
	return c.casRetry(func() error {
		s, err := c.read(ref)
		if err != nil {
			return err
		}
		rev, revoked, saved, err := readTrust(s, id)
		if revoked {
			return nil
		}
		if rev == 0 || err != nil {
			saved = ratchetTrustValue{Principal: principal, Device: device}
		}
		return c.d.Store.SetTrust(s, id, ratchetJSON(saved), true)
	})
}

func (c *ratchetConsumer) resetTrustRecords(principal string) error {
	refs, err := c.refs(durable.Trust)
	if err != nil {
		return err
	}
	for _, ref := range refs {
		var parsed []string
		if json.Unmarshal([]byte(ref.ID), &parsed) != nil || len(parsed) != 2 || parsed[0] != principal {
			continue
		}
		s, err := c.read(ref)
		if err != nil {
			return err
		}
		_, revoked, saved, err := readTrust(s, ref.ID)
		if err != nil || revoked {
			continue
		}
		saved.Noxa, saved.Pin = nil, nil
		if err = c.d.Store.SetTrust(s, ref.ID, ratchetJSON(saved), false); err != nil {
			return err
		}
	}
	// Every quarantined copy of this principal is retried, including
	// controls (which are kept out of the placeholder order).
	for id, q := range c.quarantined {
		if q.Sender == principal {
			c.unquarantine(id)
		}
	}
	return nil
}

func ratchetEnvelopeDigest(envelope []byte) string {
	h := sha256.Sum256(envelope)
	return hex.EncodeToString(h[:])
}

func compactJSON(raw json.RawMessage) []byte {
	var b bytes.Buffer
	if json.Compact(&b, raw) != nil {
		return raw
	}
	return b.Bytes()
}

func (c *ratchetConsumer) receive(d ratchetDelivery, a durable.AccountAuthority) error {
	// Malformed server data is a deterministic, coded failure (placeholder),
	// not an uncoded error retried silently forever.
	if d.Manifest == nil || d.Manifest.Validate() != nil || !ratchetValidDeliveryID(d.ID) || d.Copy == nil || d.SourceBundle == nil || d.TargetBundle == nil {
		return rfail("invalid")
	}
	m, cp, ns := *d.Manifest, *d.Copy, c.d.Namespace
	if m.Server != ns.Server || cp.Principal != ns.Principal || cp.Device != ns.Device || cp.AccountEpoch != a.Epoch {
		return rfail("fenced_copy")
	}
	if admission.CheckEnvelope(m, cp) != nil {
		return rfail("invalid")
	}
	envelope := compactJSON(cp.Envelope)
	iref := durable.Ref{Kind: durable.Inbox, ID: d.ID}
	s, err := c.read(iref)
	if err != nil {
		return err
	}
	var record RatchetRecord
	isNew := false
	if saved := s.Records[iref]; saved.Revision > 0 {
		// Committed before a lost ACK: exact stored outcome, no re-decrypt.
		var prior struct {
			Digest  string `json:"digest"`
			Archive []byte `json:"archive"`
		}
		if json.Unmarshal(saved.Data, &prior) != nil || json.Unmarshal(prior.Archive, &record) != nil {
			return rfail("corrupt")
		}
		if prior.Digest != ratchetEnvelopeDigest(envelope) {
			return rfail("digest_mismatch")
		}
	} else {
		var own, source *admission.Target
		for i := range m.Targets {
			t := &m.Targets[i]
			if t.Device == cp.Device && t.Principal == cp.Principal {
				own = t
			}
			if t.Device == m.Device && t.Principal == m.Sender && t.Local {
				source = t
			}
		}
		if own == nil || own.Local || own.Identity != c.identity || own.AccountEpoch != a.Epoch || d.TargetBundle.Identity != c.identity || d.TargetBundle.AccountEpoch != a.Epoch {
			return rfail("fenced_copy")
		}
		if source == nil || source.AccountEpoch != m.AccountEpoch {
			return rfail("invalid")
		}
		trusted, err := c.trust(m.Sender, m.Device)
		if err != nil {
			return err
		}
		if trusted, err = c.promote(a, trusted, m.Sender, m.Device, m.AccountEpoch, d.SourceBundle.Identity, true); err != nil {
			return err
		}
		expected := d.SourceBundle.Identity
		if trusted.pin != nil {
			expected = trusted.pin.Identity
		}
		// Retained admission evidence is authenticated under the current
		// independently trusted noXa device key, without publication TTL.
		if err = verifyOlmBundleEvidence(*d.SourceBundle, olmTrustExpectation{SigningKey: trusted.key, Server: m.Server, Principal: m.Sender, Device: m.Device,
			AccountEpoch: m.AccountEpoch, Identity: expected}); err != nil {
			return &ratchetError{Code: "invalid_evidence", Err: err}
		}
		if d.SourceBundle.Identity != source.Identity {
			return rfail("invalid")
		}
		if trusted, err = c.adopt(trusted, *d.SourceBundle); err != nil {
			return err
		}
		peer := admission.Target{Principal: m.Sender, Device: m.Device, AccountEpoch: m.AccountEpoch, Identity: trusted.pin.Identity}
		mine := admission.Target{Principal: cp.Principal, Device: cp.Device, AccountEpoch: cp.AccountEpoch}
		binding := admission.ExpectedBinding(m, mine)
		context := c.sessionContext(a, peer)
		sessionID := durable.SessionRef(cp.SessionID)
		sref := durable.Ref{Kind: durable.Session, ID: sessionID}
		accountRef := durable.Ref{Kind: durable.Account, ID: a.AccountID}
		refs := []durable.Ref{{Kind: durable.Trust, ID: trusted.id}, sref, iref, accountRef}
		consumed := ""
		probe, err := c.read(sref)
		if err != nil {
			return err
		}
		var env ratchet.Envelope
		if json.Unmarshal(envelope, &env) != nil {
			return rfail("invalid")
		}
		if probe.Records[sref].Revision == 0 {
			// Only an Olm prekey message may open a receive chain, and only
			// with a retained local obligation; never by TTL or server data.
			var msg struct {
				Type int    `json:"type"`
				Body string `json:"body"`
			}
			if json.Unmarshal(env.Message, &msg) != nil || msg.Type != 0 {
				return rfail("lost_key")
			}
			otk, err := ratchetInitialOneTimeKey(msg.Body)
			if err != nil {
				return err
			}
			obRefs, err := c.refs(durable.Obligation)
			if err != nil {
				return err
			}
			obligations, err := c.readMany(obRefs)
			if err != nil {
				return err
			}
			for _, ref := range obRefs {
				var o durable.OTKObligation
				if json.Unmarshal(obligations[ref].Data, &o) == nil && o.AccountID == a.AccountID && o.PublicKey == otk && !o.Closed && !o.Consumed {
					consumed = ref.ID
					break
				}
			}
			if consumed == "" {
				return rfail("lost_key")
			}
			refs = append(refs, durable.Ref{Kind: durable.Obligation, ID: consumed})
		}
		if s, err = c.read(refs...); err != nil {
			return err
		}
		state, exists, err := readSession(s, sessionID)
		if err != nil {
			return err
		}
		var result ratchet.Response
		if exists {
			if consumed != "" {
				return rfail("conflict")
			}
			// A pre-device-pair record or a session bound to another peer
			// identity/epoch is a deterministic failure.
			if state.Context.Scope != durable.DevicePairScope {
				return rfail("legacy_session")
			}
			if state.Context != context {
				return rfail("session_mismatch")
			}
			result, err = ratchetDeterministic("unauthenticated", func() (ratchet.Response, error) {
				return c.coreApply(ratchet.Request{Op: ratchet.Decrypt, Session: string(state.Snapshot), Binding: &binding, Envelope: &env})
			})
		} else {
			if consumed == "" {
				return rfail("conflict")
			}
			result, err = ratchetDeterministic("unauthenticated", func() (ratchet.Response, error) {
				return c.coreApply(ratchet.Request{Op: ratchet.Inbound, Account: string(s.Records[accountRef].Data), PeerIdentity: peer.Identity, Binding: &binding, Envelope: &env})
			})
			if err == nil && durable.SessionRef(result.SessionID) != sessionID {
				return rfail("invalid")
			}
		}
		if err != nil {
			return err
		}
		body, err := ratchetDeterministic("invalid", func() (json.RawMessage, error) { return admission.OpenPayload(m, mine, result.Plaintext) })
		if err != nil {
			return err
		}
		self := m.Sender == ns.Principal
		record = RatchetRecord{Protocol: ratchetProtocol, Provenance: "authenticated", Sender: m.Sender, SenderDevice: m.Device, LogicalID: m.LogicalID,
			Key: ratchetSemanticKey(m.Sender, m.LogicalID), Scope: m.Scope, Purpose: m.Purpose, Reference: m.Reference, Body: body,
			SentAt: ratchetBodySentAt(body, float64(c.d.Now().UnixMilli())/1000), Self: self, Copied: self, Transport: RatchetTransport{Delivery: d.ID}}
		if m.Purpose == "control" {
			// Authenticated and consumed like any copy (session advance, OTK
			// obligation), then only its disposition is kept: an expired or
			// malformed control is acknowledged without delivering its data.
			record.Device, record.Status, record.SentAt = cp.Device, ratchetControlDisposition(body, c.now()), float64(c.d.Now().UnixMilli())/1000
			if record.Status != "delivered" {
				record.Body = nil
			}
		}
		if m.Scope == "direct" {
			record.Peer = m.Sender
			if self {
				record.Peer = m.Peer
			}
		} else {
			record.Conversation = m.Conversation
		}
		if m.Reference != "" {
			record.ReferenceKey = ratchetSemanticKey(m.Sender, m.Reference)
		}
		archived := record
		if m.Purpose == "control" {
			// Only the disposition is kept at rest; delivered data reaches the
			// handlers from memory once, at this commit.
			archived.Body = admission.ControlArchiveBody(record.Body)
		}
		candidate := durable.ReceiveCandidate{AccountID: a.AccountID, SessionID: sessionID, TrustID: trusted.id, Session: []byte(result.Session), Envelope: envelope, Archive: ratchetJSON(archived), Context: context}
		if consumed != "" {
			candidate.Account, candidate.ConsumedOTK = []byte(result.Account), consumed
		}
		if _, err = c.d.Store.CommitReceive(s, d.ID, candidate); err != nil {
			return err
		}
		if err = c.check(); err != nil {
			return err
		}
		if c.sessions != nil {
			c.sessions[context] = sessionID
		}
		isNew = true
	}
	// Archive/session/OTK/dedup are durable before projection and the exact
	// ACK. A replay after a lost ACK projects isNew=false (no unread/notify).
	if err = c.emit(record, isNew); err != nil {
		return err
	}
	if err = c.handoff(a, netproto.OlmAdmissionRequest{Action: "receive_ack", DeliveryID: d.ID, Digest: d.Digest}, nil); err != nil {
		return &ratchetError{Code: ratchetCode(err), AfterCommit: true, Err: err}
	}
	// An acknowledged control is never listed again and keeps nothing worth
	// replaying: its record would only fill the store.
	if record.Purpose == "control" {
		s, e := c.read()
		if e == nil {
			e = c.d.Store.ForgetReceived(s, d.ID)
		}
		if key := "forget:" + ratchetCode(e); e != nil && !c.receiveLogged[key] {
			if c.receiveLogged == nil {
				c.receiveLogged = map[string]bool{}
			}
			c.receiveLogged[key] = true
			log.Printf("ratchet: a received key record was not freed: %s", logCode(ratchetCode(e)))
		}
	}
	return nil
}

// forgetRetiredControls frees the space of finished control attempts that
// earlier versions kept, and logs the store's usage: a full store refuses
// every send and receive, and voice keys stop without any other trace.
func (c *ratchetConsumer) forgetRetiredControls() {
	c.serial.Lock()
	defer c.serial.Unlock()
	freed := 0
	for after := ""; ; {
		s, err := c.read()
		if err != nil {
			log.Printf("ratchet: secure store not readable: %s", logCode(ratchetCode(err)))
			return
		}
		n, next, err := c.d.Store.ForgetRetiredControls(s.Fence, after, 256)
		if err != nil {
			log.Printf("ratchet: finished key records not freed: %s", logCode(ratchetCode(err)))
		}
		if freed, after = freed+n, next; err != nil || next == "" {
			break
		}
	}
	count, size, err := c.d.Store.Usage()
	if err != nil {
		return
	}
	log.Printf("ratchet: secure store holds %d of %d records, %d of %d MiB; freed %d finished key records",
		count, durable.MaxRecords, size>>20, durable.MaxNamespaceBytes>>20, freed)
}

// logicalState returns the committed state of a logical ID ("" when no
// operation was ever committed for it): pending, accepted, rejected, aborted.
func (c *ratchetConsumer) logicalState(logicalID string) (string, error) {
	c.serial.Lock()
	defer c.serial.Unlock()
	if !olmdir.ValidText(logicalID) {
		return "", rfail("invalid")
	}
	ref := durable.Ref{Kind: durable.Logical, ID: logicalID}
	s, err := c.read(ref)
	if err != nil {
		return "", err
	}
	r := s.Records[ref]
	if r.Revision == 0 {
		return "", nil
	}
	var l ratchetLogical
	if json.Unmarshal(r.Data, &l) != nil {
		return "", rfail("corrupt")
	}
	return l.State, nil
}
