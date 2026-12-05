package main

import (
	"context"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"

	"noxa/internal/e2ee/admission"
	"noxa/internal/e2ee/durable"
	"noxa/internal/e2ee/olmdir"
	"noxa/internal/netproto"
)

// --- Trust ---------------------------------------------------------------------

func ratchetTrustID(principal, device string) string {
	return string(ratchetJSON([]string{principal, device}))
}

func (c *ratchetConsumer) casRetry(fn func() error) error {
	for i := 0; ; i++ {
		err := fn()
		if ratchetCode(err) != "conflict" || i >= ratchetLocalRetry {
			return err
		}
		if e := c.check(); e != nil {
			return e
		}
	}
}

func readTrust(s durable.Snapshot, id string) (rev uint64, revoked bool, v ratchetTrustValue, err error) {
	r := s.Records[durable.Ref{Kind: durable.Trust, ID: id}]
	if r.Revision == 0 {
		return 0, false, v, nil
	}
	var tr struct {
		Revoked bool   `json:"revoked"`
		Value   []byte `json:"value"`
	}
	if json.Unmarshal(r.Data, &tr) != nil || json.Unmarshal(tr.Value, &v) != nil {
		return r.Revision, false, v, rfail("corrupt")
	}
	return r.Revision, tr.Revoked, v, nil
}

// trust returns the noXa key from the pinned root chain and any adopted Olm
// pin. A changed noXa key blocks with account_changed.
func (c *ratchetConsumer) trust(principal, device string) (ratchetTrusted, error) {
	var out ratchetTrusted
	err := c.casRetry(func() error {
		var e error
		out, e = c.trustOnce(principal, device)
		return e
	})
	return out, err
}

func (c *ratchetConsumer) trustOnce(principal, device string) (ratchetTrusted, error) {
	token := ""
	ctx := c.ctx
	if c.d.TrustReset != nil {
		var err error
		if token, err = c.d.TrustReset(principal); err != nil {
			return ratchetTrusted{}, err
		}
		if token != "" {
			// Apply the durable confirmation: drop this principal's pins so the
			// newly confirmed chain is pinned below (fetched FRESH, never from a
			// cached pre-change device list) and Olm keys are re-adopted only
			// from bundles it signs.
			if err = c.resetTrustRecords(principal); err != nil {
				return ratchetTrusted{}, err
			}
			ctx = context.WithValue(ctx, ratchetFreshKey{}, true)
		}
	}
	key, err := c.d.DeviceKey(ctx, principal, device)
	if err != nil {
		return ratchetTrusted{}, err
	}
	if err = c.check(); err != nil {
		return ratchetTrusted{}, err
	}
	if len(key) != ed25519.PublicKeySize {
		return ratchetTrusted{}, rfail("untrusted_device")
	}
	id := ratchetTrustID(principal, device)
	ref := durable.Ref{Kind: durable.Trust, ID: id}
	s, err := c.read(ref)
	if err != nil {
		return ratchetTrusted{}, err
	}
	rev, revoked, saved, err := readTrust(s, id)
	if err != nil {
		return ratchetTrusted{}, err
	}
	encoded := base64.StdEncoding.EncodeToString(key)
	if rev == 0 || (!revoked && saved.Noxa == nil) {
		// First use, or an explicitly confirmed changed root (resetTrust):
		// pin the newly trusted key; an Olm pin must be re-adopted from a
		// bundle it signs.
		if err = c.d.Store.SetTrust(s, id, ratchetJSON(ratchetTrustValue{Principal: principal, Device: device, Noxa: &encoded}), false); err != nil {
			return ratchetTrusted{}, err
		}
		// The new key is pinned: only now the intent is cleared.
		if token != "" && c.d.TrustResetDone != nil {
			if err = c.d.TrustResetDone(principal, token); err != nil {
				return ratchetTrusted{}, err
			}
		}
		return ratchetTrusted{id: id, key: key}, c.check()
	}
	if revoked {
		return ratchetTrusted{}, rfail("revoked")
	}
	if *saved.Noxa != encoded {
		return ratchetTrusted{}, rfail("account_changed")
	}
	return ratchetTrusted{id: id, key: key, pin: saved.Pin, history: saved.History}, nil
}

// promote brings a cached Olm pin to a peer's (epoch, identity). A newer epoch
// is adopted ONLY through the signed reset chain verified from the cached pin
// under the independently trusted noXa key (olmdir.VerifyResetChain); the
// pins left behind are kept by epoch. An older epoch matches only a retained
// historical pin, and only for receiving. Anything else blocks with
// account_changed: server data never replaces an independent pin, and the
// explicit identity-change confirmation stays the authoritative way out.
func (c *ratchetConsumer) promote(a durable.AccountAuthority, t ratchetTrusted, principal, device string, epoch int64, identity string, receiveOnly bool) (ratchetTrusted, error) {
	pin := t.pin
	if pin == nil || (pin.Epoch == epoch && pin.Identity == identity) {
		return t, nil
	}
	if epoch < pin.Epoch {
		for _, h := range t.history {
			fresh := h.RetiredAt > 0 && c.now()-h.RetiredAt <= ratchetHistoricalReceiveWindow
			if receiveOnly && fresh && h.Epoch == epoch && h.Identity == identity {
				old := h.ratchetPin
				t.pin = &old
				return t, nil
			}
		}
		return t, rfail("account_changed")
	}
	if epoch == pin.Epoch {
		return t, rfail("account_changed")
	}
	out := t
	err := c.casRetry(func() error {
		var e error
		out, e = c.promoteOnce(a, t, principal, device, epoch, identity)
		return e
	})
	return out, err
}

func (c *ratchetConsumer) promoteOnce(a durable.AccountAuthority, t ratchetTrusted, principal, device string, epoch int64, identity string) (ratchetTrusted, error) {
	ref := durable.Ref{Kind: durable.Trust, ID: t.id}
	encoded := base64.StdEncoding.EncodeToString(t.key)
	s0, err := c.read(ref)
	if err != nil {
		return t, err
	}
	_, revoked, saved0, err := readTrust(s0, t.id)
	if err != nil {
		return t, err
	}
	if revoked {
		return t, rfail("revoked")
	}
	if saved0.Noxa == nil || *saved0.Noxa != encoded || saved0.Pin == nil {
		return t, rfail("account_changed")
	}
	from := *saved0.Pin
	if from.Epoch == epoch && from.Identity == identity {
		t.pin, t.history = &from, saved0.History
		return t, nil
	}
	var fetchErr error
	pin, passed, err := olmdir.VerifyResetChain(olmdir.ResetPin(from), olmdir.ResetPin{Epoch: epoch, Identity: identity}, t.key, c.d.Namespace.Server, principal, device,
		func(after int64) ([]olmdir.Reset, error) {
			var page []olmdir.Reset
			if e := c.handoff(a, netproto.OlmAdmissionRequest{Action: "reset_chain", TargetDevice: device, AfterEpoch: after}, &page); e != nil {
				fetchErr = e
				return nil, e
			}
			return page, c.check()
		})
	if fetchErr != nil {
		return t, fetchErr // transport/fence failures stay transient
	}
	if err != nil {
		if ratchetCode(err) != "" {
			return t, err
		}
		return t, rfail("account_changed")
	}
	// Commit against the exact pin the chain started from.
	s, err := c.read(ref)
	if err != nil {
		return t, err
	}
	_, revoked, saved, err := readTrust(s, t.id)
	if err != nil {
		return t, err
	}
	if revoked {
		return t, rfail("revoked")
	}
	if saved.Noxa == nil || *saved.Noxa != encoded || saved.Pin == nil || *saved.Pin != from {
		return t, rfail("conflict")
	}
	for _, p := range passed {
		saved.History = append(saved.History, ratchetHistoryPin{ratchetPin: ratchetPin(p), RetiredAt: c.now()})
	}
	if len(saved.History) > 32 {
		saved.History = saved.History[len(saved.History)-32:]
	}
	next := ratchetPin(pin)
	saved.Pin = &next
	if err = c.d.Store.SetTrust(s, t.id, ratchetJSON(saved), false); err != nil {
		return t, err
	}
	t.pin, t.history = &next, saved.History
	return t, c.check()
}

// adopt pins an Olm account only from a bundle the caller verified under the
// trusted noXa key. A changed epoch/identity blocks (no reset promotion here).
func (c *ratchetConsumer) adopt(t ratchetTrusted, b olmdir.Bundle) (ratchetTrusted, error) {
	out := t
	err := c.casRetry(func() error {
		var e error
		out, e = c.adoptOnce(t, b)
		return e
	})
	return out, err
}

func (c *ratchetConsumer) adoptOnce(t ratchetTrusted, b olmdir.Bundle) (ratchetTrusted, error) {
	if t.pin != nil {
		if t.pin.Epoch != b.AccountEpoch || t.pin.Identity != b.Identity || (t.pin.Signing != "" && t.pin.Signing != b.Signing) {
			return t, rfail("account_changed")
		}
		return t, nil
	}
	s, err := c.read(durable.Ref{Kind: durable.Trust, ID: t.id})
	if err != nil {
		return t, err
	}
	_, revoked, saved, err := readTrust(s, t.id)
	if err != nil {
		return t, err
	}
	if revoked {
		return t, rfail("revoked")
	}
	if saved.Noxa == nil || *saved.Noxa != base64.StdEncoding.EncodeToString(t.key) {
		return t, rfail("account_changed")
	}
	if p := saved.Pin; p != nil {
		// Another consumer adopted concurrently: an identical pin is fine.
		if p.Epoch != b.AccountEpoch || p.Identity != b.Identity {
			return t, rfail("account_changed")
		}
		t.pin = p
		return t, nil
	}
	pin := &ratchetPin{Epoch: b.AccountEpoch, Identity: b.Identity, Signing: b.Signing}
	saved.Pin = pin
	if err = c.d.Store.SetTrust(s, t.id, ratchetJSON(saved), false); err != nil {
		return t, err
	}
	t.pin = pin
	return t, c.check()
}

// --- Sessions ------------------------------------------------------------------

// sessionContext is the device-pair context (no conversation: bound per message).
func (c *ratchetConsumer) sessionContext(a durable.AccountAuthority, t admission.Target) durable.SessionContext {
	return durable.SessionContext{LocalAccountID: a.AccountID, LocalEpoch: a.Epoch, PeerEpoch: t.AccountEpoch, PeerPrincipal: t.Principal,
		PeerDevice: t.Device, PeerIdentity: t.Identity, Scope: durable.DevicePairScope, Protocol: ratchetProtocol}
}

func (c *ratchetConsumer) sessionIndex() (map[durable.SessionContext]string, error) {
	if c.sessions != nil {
		return c.sessions, nil
	}
	refs, err := c.refs(durable.Session)
	if err != nil {
		return nil, err
	}
	records, err := c.readMany(refs)
	if err != nil {
		return nil, err
	}
	index := map[durable.SessionContext]string{}
	for ref, r := range records {
		var st durable.SessionState
		// Legacy per-conversation records are never selected for sending.
		if json.Unmarshal(r.Data, &st) == nil && !st.Retired && st.Context.Scope == durable.DevicePairScope {
			index[st.Context] = ref.ID
		}
	}
	c.sessions = index
	return index, nil
}

func readSession(s durable.Snapshot, id string) (durable.SessionState, bool, error) {
	r := s.Records[durable.Ref{Kind: durable.Session, ID: id}]
	if r.Revision == 0 {
		return durable.SessionState{}, false, nil
	}
	var st durable.SessionState
	if json.Unmarshal(r.Data, &st) != nil {
		return st, true, rfail("corrupt")
	}
	return st, true, nil
}
