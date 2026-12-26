//go:build ignore

// constants prints what internal/e2ee/olmdir defines: every exported
// constant, and the texts the package does not export as they show in what
// it does. The gate's literals check reads only the adapter and takes these
// texts in the port for copied answers (ADR-011); this file is the proof
// that they are the package's own. rust/tools/parity.sh compares the output
// with constants.txt, and a test of noxa-olmdir compares the Rust constants
// with that file. Run it from the repository root:
//
//	go run rust/olmdir-rs/proof/constants.go > rust/olmdir-rs/proof/constants.txt
package main

import (
	"bytes"
	"crypto/ecdh"
	"crypto/ed25519"
	"encoding/base64"
	"fmt"
	"strings"
	"time"

	"noxa/internal/e2ee/olmdir"
)

var b64 = base64.RawStdEncoding.EncodeToString

func signing(b byte) string {
	return b64(ed25519.NewKeyFromSeed(bytes.Repeat([]byte{b}, 32))[32:])
}

func curve(b byte) string {
	key, err := ecdh.X25519().NewPrivateKey(bytes.Repeat([]byte{b}, 32))
	if err != nil {
		panic(err)
	}
	return b64(key.PublicKey().Bytes())
}

func main() {
	fmt.Printf("Version=%s\n", olmdir.Version)
	fmt.Printf("Protocol=%s\n", olmdir.Protocol)
	fmt.Printf("MaxKeys=%d\n", olmdir.MaxKeys)
	fmt.Printf("MaxBytes=%d\n", olmdir.MaxBytes)
	fmt.Printf("MaxLifetimeSeconds=%d\n", int64(olmdir.MaxLifetime/time.Second))
	fmt.Printf("DeliveryGraceSeconds=%d\n", int64(olmdir.DeliveryGrace/time.Second))
	fmt.Printf("ResetVersion=%s\n", olmdir.ResetVersion)
	fmt.Printf("MaxResetChainPages=%d\n", olmdir.MaxResetChainPages)
	fmt.Printf("ErrInvalid=%s\n", olmdir.ErrInvalid)

	// The prefix of a server binding is not exported: it is what
	// ServerBinding puts before the fingerprint.
	fingerprint := strings.Repeat("ab", 32)
	binding, err := olmdir.ServerBinding(fingerprint)
	if err != nil {
		panic(err)
	}
	fmt.Printf("ServerBindingPrefix=%s\n", strings.TrimSuffix(binding, fingerprint))

	// The reasons of a reset are not exported: they are the ones with
	// which a reset that is valid otherwise has a transcript.
	for _, reason := range []string{"lost", "restored", "", "Lost", "RESTORED", "lost ", "reset", "other"} {
		reset := olmdir.Reset{
			Version: olmdir.ResetVersion, Server: binding, Principal: "dave", Device: "dave-phone", TransitionID: "t",
			OldEpoch: 1, OldIdentity: curve(1), OldSigning: signing(1), NewEpoch: 2, NewIdentity: curve(2), NewSigning: signing(2),
			Generation: 2, PublicationDigest: fingerprint, Reason: reason,
		}
		answer := "accepted"
		if _, err := reset.Transcript(); err != nil {
			answer = "refused"
		}
		fmt.Printf("ResetReason=%q %s\n", reason, answer)
	}
}
