// Package olmdir is the rust-anything adapter for internal/e2ee/olmdir. The
// bridge cannot carry a type of another package, a method or a function
// value, so keys cross as bytes, the time as Unix seconds, the methods of
// Bundle and Reset are functions, and the pages VerifyResetChain fetches
// are a list. It converts types and does nothing else.
package olmdir

import (
	"crypto/ed25519"
	"fmt"
	"time"

	"noxa/internal/e2ee/olmdir"
)

// Constants holds the constants of the package.
type Constants struct {
	Version            string
	Protocol           string
	MaxKeys            int
	MaxBytes           int
	MaxLifetime        int64 // seconds
	DeliveryGrace      int64 // seconds
	ResetVersion       string
	MaxResetChainPages int
	ErrInvalid         string
}

// PackageConstants is the constants of the package.
func PackageConstants() Constants {
	return Constants{
		Version: olmdir.Version, Protocol: olmdir.Protocol, MaxKeys: olmdir.MaxKeys, MaxBytes: olmdir.MaxBytes,
		MaxLifetime: int64(olmdir.MaxLifetime / time.Second), DeliveryGrace: int64(olmdir.DeliveryGrace / time.Second),
		ResetVersion: olmdir.ResetVersion, MaxResetChainPages: olmdir.MaxResetChainPages, ErrInvalid: olmdir.ErrInvalid.Error(),
	}
}

// ServerBinding is olmdir.ServerBinding.
func ServerBinding(verifiedFingerprint string) (string, error) {
	return olmdir.ServerBinding(verifiedFingerprint)
}

// ValidText is olmdir.ValidText.
func ValidText(s string) bool { return olmdir.ValidText(s) }

// KeyNumber is olmdir.KeyNumber.
func KeyNumber(id string) (int64, error) { return olmdir.KeyNumber(id) }

// ValidCurve is olmdir.ValidCurve.
func ValidCurve(s string) bool { return olmdir.ValidCurve(s) }

// ValidSigning is olmdir.ValidSigning.
func ValidSigning(s string) bool { return olmdir.ValidSigning(s) }

// Key is olmdir.Key.
type Key struct {
	ID  string `json:"id"`
	Key string `json:"key"`
}

// Bundle is olmdir.Bundle.
type Bundle struct {
	Version      string `json:"version"`
	Protocol     string `json:"protocol"`
	Server       string `json:"server"`
	Principal    string `json:"principal"`
	DeviceID     string `json:"device_id"`
	AccountEpoch int64  `json:"account_epoch"`
	Generation   int64  `json:"generation"`
	IssuedAt     int64  `json:"issued_at"`
	ExpiresAt    int64  `json:"expires_at"`
	Identity     string `json:"identity"`
	Signing      string `json:"signing"`
	OneTimeKeys  []Key  `json:"one_time_keys"`
	Signature    []byte `json:"signature"`
}

func toBundle(b Bundle) olmdir.Bundle {
	out := olmdir.Bundle{
		Version: b.Version, Protocol: b.Protocol, Server: b.Server, Principal: b.Principal, DeviceID: b.DeviceID,
		AccountEpoch: b.AccountEpoch, Generation: b.Generation, IssuedAt: b.IssuedAt, ExpiresAt: b.ExpiresAt,
		Identity: b.Identity, Signing: b.Signing, Signature: b.Signature,
	}
	if b.OneTimeKeys != nil {
		out.OneTimeKeys = make([]olmdir.Key, len(b.OneTimeKeys))
	}
	for i, k := range b.OneTimeKeys {
		out.OneTimeKeys[i] = olmdir.Key(k)
	}
	return out
}

func fromBundle(b olmdir.Bundle) Bundle {
	out := Bundle{
		Version: b.Version, Protocol: b.Protocol, Server: b.Server, Principal: b.Principal, DeviceID: b.DeviceID,
		AccountEpoch: b.AccountEpoch, Generation: b.Generation, IssuedAt: b.IssuedAt, ExpiresAt: b.ExpiresAt,
		Identity: b.Identity, Signing: b.Signing, Signature: b.Signature,
	}
	if b.OneTimeKeys != nil {
		out.OneTimeKeys = make([]Key, len(b.OneTimeKeys))
	}
	for i, k := range b.OneTimeKeys {
		out.OneTimeKeys[i] = Key(k)
	}
	return out
}

// BundleTranscript is olmdir.Bundle.Transcript.
func BundleTranscript(b Bundle) ([]byte, error) { return toBundle(b).Transcript() }

// BundleVerify is olmdir.Bundle.Verify. now is in Unix seconds.
func BundleVerify(b Bundle, key []byte, server, principal, device string, now int64) error {
	return toBundle(b).Verify(ed25519.PublicKey(key), server, principal, device, time.Unix(now, 0))
}

// BundleVerifyClaim is olmdir.Bundle.VerifyClaim. now is in Unix seconds.
func BundleVerifyClaim(b Bundle, key []byte, server, principal, device, pinnedIdentity, claimedID string, now int64) (Key, error) {
	k, err := toBundle(b).VerifyClaim(ed25519.PublicKey(key), server, principal, device, pinnedIdentity, claimedID, time.Unix(now, 0))
	return Key(k), err
}

// BundleSign is olmdir.Bundle.Sign. noxaDeviceKey is the bytes of an
// ed25519.PrivateKey.
func BundleSign(b Bundle, noxaDeviceKey []byte) (Bundle, error) {
	signed, err := toBundle(b).Sign(ed25519.PrivateKey(noxaDeviceKey))
	return fromBundle(signed), err
}

// BundleVerifyEvidence is olmdir.Bundle.VerifyEvidence.
func BundleVerifyEvidence(b Bundle, key []byte, server, principal, device string) error {
	return toBundle(b).VerifyEvidence(ed25519.PublicKey(key), server, principal, device)
}

// BundleVerifyReservedClaim is olmdir.Bundle.VerifyReservedClaim. now is in
// Unix seconds.
func BundleVerifyReservedClaim(b Bundle, key []byte, server, principal, device, pinnedIdentity, claimedID string, claimUntil, now int64) (Key, error) {
	k, err := toBundle(b).VerifyReservedClaim(ed25519.PublicKey(key), server, principal, device, pinnedIdentity, claimedID, claimUntil, time.Unix(now, 0))
	return Key(k), err
}

// PublicationDigest is olmdir.PublicationDigest.
func PublicationDigest(b Bundle) (string, error) { return olmdir.PublicationDigest(toBundle(b)) }

// Reset is olmdir.Reset.
type Reset struct {
	Version           string `json:"version"`
	Server            string `json:"server"`
	Principal         string `json:"principal"`
	Device            string `json:"device"`
	TransitionID      string `json:"transition_id"`
	OldEpoch          int64  `json:"old_epoch"`
	OldIdentity       string `json:"old_identity"`
	OldSigning        string `json:"old_signing"`
	NewEpoch          int64  `json:"new_epoch"`
	NewIdentity       string `json:"new_identity"`
	NewSigning        string `json:"new_signing"`
	Generation        int64  `json:"generation"`
	PublicationDigest string `json:"publication_digest"`
	Reason            string `json:"reason"`
	Signature         []byte `json:"signature"`
}

// ResetTranscript is olmdir.Reset.Transcript.
func ResetTranscript(r Reset) ([]byte, error) { return olmdir.Reset(r).Transcript() }

// ResetSign is olmdir.Reset.Sign. key is the bytes of an ed25519.PrivateKey.
func ResetSign(r Reset, key []byte) (Reset, error) {
	signed, err := olmdir.Reset(r).Sign(ed25519.PrivateKey(key))
	return Reset(signed), err
}

// ResetVerify is olmdir.Reset.Verify.
func ResetVerify(r Reset, key []byte, server, principal, device string, epoch int64, identity, signing string) error {
	return olmdir.Reset(r).Verify(ed25519.PublicKey(key), server, principal, device, epoch, identity, signing)
}

// ResetReceipt is olmdir.ResetReceipt.
type ResetReceipt struct {
	Server            string `json:"server"`
	Device            string `json:"device"`
	TransitionID      string `json:"transition_id"`
	AccountEpoch      int64  `json:"account_epoch"`
	Digest            string `json:"digest"`
	PublicationDigest string `json:"publication_digest"`
}

// Receipt is an olmdir.ResetReceipt as it is: the type has no behaviour
// but its layout.
func Receipt(r ResetReceipt) ResetReceipt { return ResetReceipt(olmdir.ResetReceipt(r)) }

// ResetPin is olmdir.ResetPin.
type ResetPin struct {
	Epoch    int64  `json:"epoch"`
	Identity string `json:"identity"`
	Signing  string `json:"signing"`
}

// Chain is what olmdir.VerifyResetChain returns, and the argument of each
// call of fetch.
type Chain struct {
	Pin     ResetPin
	Passed  []ResetPin
	Fetched []int64
}

// VerifyResetChain is olmdir.VerifyResetChain. The n-th call of fetch
// returns pages[n]. After the last page it fails with fetchError and the
// number and argument of the call, or returns no transition where
// fetchError is empty.
func VerifyResetChain(from, to ResetPin, key []byte, server, principal, device string, pages [][]Reset, fetchError string) (Chain, error) {
	var chain Chain
	fetch := func(after int64) ([]olmdir.Reset, error) {
		n := len(chain.Fetched)
		chain.Fetched = append(chain.Fetched, after)
		if n >= len(pages) {
			if fetchError != "" {
				return nil, fmt.Errorf("%s (call %d, after %d)", fetchError, n, after)
			}
			return nil, nil
		}
		page := make([]olmdir.Reset, len(pages[n]))
		for i, r := range pages[n] {
			page[i] = olmdir.Reset(r)
		}
		return page, nil
	}
	pin, passed, err := olmdir.VerifyResetChain(olmdir.ResetPin(from), olmdir.ResetPin(to), ed25519.PublicKey(key), server, principal, device, fetch)
	chain.Pin = ResetPin(pin)
	for _, p := range passed {
		chain.Passed = append(chain.Passed, ResetPin(p))
	}
	return chain, err
}
