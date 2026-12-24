package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"strings"
	"testing"
)

func TestSafetyQRPayloadMatchesTheFrontendFormat(t *testing.T) {
	digest := sha256.Sum256([]byte("pair"))
	got, err := safetyQRPayload(safetyQRSchemePairwise, "me+/=", "peer_-", digest[:])
	if err != nil {
		t.Fatal(err)
	}
	// shared/safety-qr.js parses exactly this layout.
	if want := "noxa-sn:v1:o:me+/=:peer_-:" + hex.EncodeToString(digest[:]); got != want {
		t.Fatalf("payload = %q, want %q", got, want)
	}
}

func TestSafetyQRPayloadRejectsMalformedInput(t *testing.T) {
	digest := sha256.Sum256(nil)
	for _, tc := range []struct {
		me, peer string
		digest   []byte
	}{
		{"", "peer", digest[:]},
		{"me", "", digest[:]},
		{"me:x", "peer", digest[:]},
		{"me", strings.Repeat("a", 129), digest[:]},
		{"me", "peer", digest[:16]},
	} {
		if _, err := safetyQRPayload(safetyQRSchemePairwise, tc.me, tc.peer, tc.digest); err == nil {
			t.Fatalf("accepted %q/%q/%d", tc.me, tc.peer, len(tc.digest))
		}
	}
}

func TestSafetyQRImageIsAPNG(t *testing.T) {
	url, err := safetyQRImage("noxa-sn:v1:o:me:peer:" + strings.Repeat("ab", 32))
	if err != nil {
		t.Fatal(err)
	}
	data, err := base64.StdEncoding.DecodeString(strings.TrimPrefix(url, "data:image/png;base64,"))
	if err != nil || !bytes.HasPrefix(data, []byte("\x89PNG\r\n\x1a\n")) {
		t.Fatalf("not a PNG data URL: %v", err)
	}
}

// The vector comes from accountPairDigest in shared/safety-qr.js, which the
// mobile app uses, for keys 1..32 and 255..224. unit/safety-qr.test.mjs pins
// the same value.
func TestSafetyAccountDigestMatchesTheSharedModule(t *testing.T) {
	a, b := make([]byte, 32), make([]byte, 32)
	for i := range a {
		a[i], b[i] = byte(i+1), byte(255-i)
	}
	const want = "e200abab4ea245b1e2afa3bdc19ebcddc989198272cf2106175570f259e85684"
	if got := hex.EncodeToString(safetyAccountDigest("alice+/=", a, "Bob_-", b)); got != want {
		t.Fatalf("digest = %s, want %s", got, want)
	}
	// Both sides compute the same value whoever is "me".
	if got := hex.EncodeToString(safetyAccountDigest("Bob_-", b, "alice+/=", a)); got != want {
		t.Fatalf("digest is not symmetric: %s", got)
	}
	if got, err := safetyQRPayload(safetyQRSchemeAccount, "me", "peer", make([]byte, 32)); err != nil || !strings.HasPrefix(got, "noxa-sn:v1:k:me:peer:") {
		t.Fatalf("account payload = %q, %v", got, err)
	}
	if _, err := safetyQRPayload("f", "me", "peer", make([]byte, 32)); err == nil {
		t.Fatal("the desktop must not build a fingerprint-scheme code")
	}
}
