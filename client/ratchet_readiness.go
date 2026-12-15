package main

import (
	"encoding/json"
	"fmt"
	"strings"
	"time"

	"noxa/internal/e2ee/durable"
	"noxa/internal/e2ee/olmdir"
	"noxa/internal/e2ee/ratchet"
	"noxa/internal/netproto"
)

// --- Readiness and own publication -------------------------------------------

// setSticky records (or clears, err == nil) the sticky refusal.
func (c *ratchetConsumer) setSticky(err error) {
	c.sticky, c.ready = err, nil
	c.stickyState.Store(ratchetCode(err))
}

// stickyCode is the sticky refusal's code ("" when none), lock-free.
func (c *ratchetConsumer) stickyCode() string {
	s, _ := c.stickyState.Load().(string)
	return s
}

// ensureReady publishes the own account. Only recovery_required is sticky; a
// failed periodic refresh keeps a still-valid readiness and retries later.
func (c *ratchetConsumer) ensureReady() error {
	if c.sticky != nil {
		return c.sticky
	}
	if c.ready != nil && c.d.Now().Sub(c.readyAt) <= c.d.RefreshEvery {
		return nil
	}
	v, err := c.readyOnce()
	if err == nil {
		c.ready, c.readyAt, c.identity = &v, c.d.Now(), v.identity
		return nil
	}
	switch code := ratchetCode(err); {
	case code == "recovery_required":
		c.setSticky(err)
	case code == "fenced":
	case c.ready != nil && c.ready.expiresAt > c.now()+300:
		c.readyAt = c.d.Now().Add(-c.d.RefreshEvery + time.Minute)
		return nil
	default:
		c.ready = nil
	}
	return err
}

func (c *ratchetConsumer) readyOnce() (ratchetReadiness, error) {
	a, err := c.authority()
	if err != nil {
		return ratchetReadiness{}, err
	}
	accountRef := durable.Ref{Kind: durable.Account, ID: a.AccountID}
	s, err := c.read(accountRef)
	if err != nil {
		return ratchetReadiness{}, err
	}
	if s.Records[accountRef].Revision == 0 {
		// Only a fresh epoch-1 namespace may create an account. The server
		// refuses epoch 1 over an existing device account; that blocks below
		// as recovery_required instead of silently replacing old keys.
		if a.Epoch != 1 {
			return ratchetReadiness{}, rfail("recovery_required")
		}
		created, err := c.coreApply(ratchet.Request{Op: ratchet.NewAccount, Count: ratchetPreKeys})
		if err != nil {
			return ratchetReadiness{}, err
		}
		if err = c.commitBundle(s, a, created, 1, nil); err != nil {
			return ratchetReadiness{}, err
		}
	}
	latest, err := c.latestPublication(a)
	if err != nil {
		return ratchetReadiness{}, err
	}
	if latest == nil {
		return ratchetReadiness{}, rfail("recovery_required")
	}
	// Close what the server proves can no longer be admitted before the
	// refill (the account holds at most 100 private one-time keys).
	if err = c.closeKeys(a); err != nil && (ratchetCode(err) == "fenced" || ratchetCode(err) == "recovery_required") {
		return ratchetReadiness{}, err
	}
	if latest.ExpiresAt-c.now() < 86400 {
		// Refresh before expiry with new one-time keys and next generation.
		if s, err = c.read(accountRef); err != nil {
			return ratchetReadiness{}, err
		}
		refreshed, err := c.coreApply(ratchet.Request{Op: ratchet.PreKeys, Account: string(s.Records[accountRef].Data), Count: ratchetRefill})
		if err != nil {
			return ratchetReadiness{}, err
		}
		if err = c.commitBundle(s, a, refreshed, latest.Generation+1, latest); err != nil {
			return ratchetReadiness{}, err
		}
		if latest, err = c.latestPublication(a); err != nil || latest == nil {
			return ratchetReadiness{}, rfail("recovery_required")
		}
	}
	if err = c.d.Store.CheckAccountAuthority(a); err != nil {
		return ratchetReadiness{}, err
	}
	if _, err = c.directory(netproto.OlmDirectoryRequest{Action: "publish", RequestID: newClientMsgID(), Bundle: latest}); err != nil {
		if ratchetCode(err) == "account-change-required" {
			return ratchetReadiness{}, &ratchetError{Code: "recovery_required", Err: err}
		}
		return ratchetReadiness{}, err
	}
	if err = c.check(); err != nil {
		return ratchetReadiness{}, err
	}
	return ratchetReadiness{identity: latest.Identity, epoch: a.Epoch, expiresAt: latest.ExpiresAt}, nil
}

// closeKeys runs the one-time-key closure lifecycle (server rule:
// close_keys closes an available key whose publication expired or whose
// account epoch moved on, and a reserved key whose claim lapsed). It asks only
// about unconsumed, unclosed obligations of the current account whose
// publication expired, runs the core retire_prekey for each exact public key
// the TLS-pinned server reports as "closed" (its proof is a digest, not a
// signature: the server is trusted not to close a key it still admits), and
// commits the candidate account with those closure receipts atomically
// (Store.RetireUnsubmittedKeys). Keys still available/reserved/admitted stay;
// a timer is never evidence. A key the core cannot find is not asked about
// again in this session.
func (c *ratchetConsumer) closeKeys(a durable.AccountAuthority) error {
	obRefs, err := c.refs(durable.Obligation)
	if err != nil {
		return err
	}
	records, err := c.readMany(obRefs)
	if err != nil {
		return err
	}
	type due struct {
		id string
		o  durable.OTKObligation
	}
	var pending []due
	for _, ref := range obRefs {
		var o durable.OTKObligation
		if json.Unmarshal(records[ref].Data, &o) == nil && o.AccountID == a.AccountID && !o.Consumed && !o.Closed && o.ExpiresAt <= c.now() && !c.unretirable[ref.ID] {
			pending = append(pending, due{ref.ID, o})
		}
	}
	for i := 0; i < len(pending); i += 100 {
		batch := pending[i:min(i+100, len(pending))]
		keys := make([]string, len(batch))
		for j, d := range batch {
			keys[j] = d.o.KeyID
		}
		var lifecycle []durable.KeyClosure
		if err = c.handoff(a, netproto.OlmAdmissionRequest{Action: "close_keys", Keys: keys}, &lifecycle); err != nil {
			return err
		}
		closed := map[string]durable.KeyClosure{}
		for _, l := range lifecycle {
			if l.State == "closed" {
				closed[l.KeyID] = l
			}
		}
		var closing []due
		for _, d := range batch {
			if _, ok := closed[d.o.KeyID]; ok {
				closing = append(closing, d)
			}
		}
		if len(closing) == 0 {
			continue
		}
		accountRef := durable.Ref{Kind: durable.Account, ID: a.AccountID}
		err = c.casRetry(func() error {
			refs := []durable.Ref{accountRef}
			for _, d := range closing {
				refs = append(refs, durable.Ref{Kind: durable.Obligation, ID: d.id})
			}
			s, err := c.read(refs...)
			if err != nil {
				return err
			}
			account := string(s.Records[accountRef].Data)
			proofs := map[string]durable.KeyClosure{}
			for _, d := range closing {
				var cur durable.OTKObligation
				if json.Unmarshal(s.Records[durable.Ref{Kind: durable.Obligation, ID: d.id}].Data, &cur) != nil || cur.Closed || cur.Consumed {
					continue
				}
				next, err := c.coreApply(ratchet.Request{Op: ratchet.RetirePreKey, Account: account, OneTimeKey: d.o.PublicKey})
				if err != nil {
					if ratchetCode(err) != "" {
						return err // environment, not the key
					}
					c.unretirable[d.id] = true // not in the account: stays open, not re-asked
					continue
				}
				account = next.Account
				proofs[d.id] = closed[d.o.KeyID]
			}
			if len(proofs) == 0 {
				return nil
			}
			if err := c.d.Store.RetireUnsubmittedKeys(s, a.AccountID, []byte(account), proofs); err != nil {
				return err
			}
			return c.check()
		})
		if err != nil {
			return err
		}
	}
	return nil
}

func (c *ratchetConsumer) commitBundle(s durable.Snapshot, a durable.AccountAuthority, created ratchet.Response, generation int64, previous *olmdir.Bundle) error {
	if created.Bundle == nil || created.Account == "" {
		return rfail("core_unavailable")
	}
	issued := c.now()
	b := olmdir.Bundle{Version: olmdir.Version, Protocol: olmdir.Protocol, Server: c.d.Namespace.Server, Principal: c.d.Namespace.Principal, DeviceID: c.d.Namespace.Device,
		AccountEpoch: a.Epoch, Generation: generation, IssuedAt: issued, ExpiresAt: issued + 6*86400, Identity: created.Bundle.Identity, Signing: created.Bundle.Signing}
	if previous != nil {
		b.Identity, b.Signing = previous.Identity, previous.Signing
	}
	for _, k := range created.Bundle.OneTimeKeys {
		b.OneTimeKeys = append(b.OneTimeKeys, olmdir.Key{ID: k.ID, Key: k.Key})
	}
	signed, err := c.d.SignBundle(b)
	if err != nil {
		return err
	}
	if err = c.check(); err != nil {
		return err
	}
	id := fmt.Sprintf("pub:%s:%010d", a.AccountID, generation)
	otks := map[string]durable.OTKObligation{}
	for _, k := range signed.OneTimeKeys {
		otks[a.AccountID+":"+k.ID] = durable.OTKObligation{AccountID: a.AccountID, PublicationID: id, ExpiresAt: signed.ExpiresAt, KeyID: k.ID, PublicKey: k.Key}
	}
	payload, _ := json.Marshal(signed)
	if _, err = c.d.Store.CommitPublicationForAccount(s, a.AccountID, id, []byte(created.Account), payload, otks); err != nil {
		return err
	}
	return c.check()
}

func (c *ratchetConsumer) latestPublication(a durable.AccountAuthority) (*olmdir.Bundle, error) {
	refs, err := c.refs(durable.Publication)
	if err != nil {
		return nil, err
	}
	prefix := "pub:" + a.AccountID + ":"
	var last *durable.Ref
	for i := range refs {
		if strings.HasPrefix(refs[i].ID, prefix) && (last == nil || refs[i].ID > last.ID) {
			last = &refs[i]
		}
	}
	if last == nil {
		return nil, nil
	}
	s, err := c.read(*last)
	if err != nil {
		return nil, err
	}
	var rec durable.PublicationRecord
	var b olmdir.Bundle
	if json.Unmarshal(s.Records[*last].Data, &rec) != nil || json.Unmarshal(rec.Payload, &b) != nil {
		return nil, rfail("corrupt")
	}
	return &b, nil
}
