package main

import (
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"errors"
	"regexp"
	"sort"
	"strings"

	"rsc.io/qr"
)

// safetyQRPrefix and the scheme tags match shared/safety-qr.js (205). The
// payload names who shows the code, whom it is for and a digest; it holds no
// secret. "o" carries the pairwise safety number, "k" both accounts' full
// signing keys. Every app shows "k"; the desktop still reads "o" from
// desktops that show it.
const (
	safetyQRPrefix         = "noxa-sn:v1"
	safetyQRSchemePairwise = "o"
	safetyQRSchemeAccount  = "k"
)

var safetyQRUniqueID = regexp.MustCompile(`^[A-Za-z0-9+/=_-]{1,128}$`)

// safetyQRPayload builds the QR text for one scheme's digest.
func safetyQRPayload(scheme, me, peer string, digest []byte) (string, error) {
	if (scheme != safetyQRSchemePairwise && scheme != safetyQRSchemeAccount) ||
		!safetyQRUniqueID.MatchString(me) || !safetyQRUniqueID.MatchString(peer) || len(digest) != 32 {
		return "", errors.New("invalid safety QR payload")
	}
	return safetyQRPrefix + ":" + scheme + ":" + me + ":" + peer + ":" + hex.EncodeToString(digest), nil
}

// safetyAccountDigest is accountPairDigest of shared/safety-qr.js: both
// accounts with the SHA-256 of their full signing key, in a fixed order.
func safetyAccountDigest(me string, mine []byte, peer string, theirs []byte) []byte {
	entry := func(uid string, key []byte) string {
		sum := sha256.Sum256(key)
		return uid + "=" + hex.EncodeToString(sum[:])
	}
	entries := []string{entry(me, mine), entry(peer, theirs)}
	sort.Strings(entries)
	sum := sha256.Sum256([]byte("noxa-safety-key:v1|" + strings.Join(entries, "|")))
	return sum[:]
}

// safetyQRImage renders a payload as a PNG data URL. Medium error correction
// keeps the code readable from a phone held at arm's length.
func safetyQRImage(payload string) (string, error) {
	code, err := qr.Encode(payload, qr.M)
	if err != nil {
		return "", err
	}
	code.Scale = 6
	return "data:image/png;base64," + base64.StdEncoding.EncodeToString(code.PNG()), nil
}
