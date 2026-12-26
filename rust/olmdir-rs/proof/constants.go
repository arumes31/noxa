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
	"encoding/json"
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

	// The JSON form of the types: what encoding/json reads into each and
	// writes for what it read, or "refused". One input per line, in
	// jsonInputs.
	for _, in := range jsonInputs {
		kind, text, _ := strings.Cut(in, " ")
		switch kind {
		case "Key":
			jsonVector[olmdir.Key](kind, text)
		case "Bundle":
			jsonVector[olmdir.Bundle](kind, text)
		case "Reset":
			jsonVector[olmdir.Reset](kind, text)
		case "ResetReceipt":
			jsonVector[olmdir.ResetReceipt](kind, text)
		case "ResetPin":
			jsonVector[olmdir.ResetPin](kind, text)
		default:
			panic(kind)
		}
	}
}

func jsonVector[T any](kind, in string) {
	var v T
	answer := "refused"
	if err := json.Unmarshal([]byte(in), &v); err == nil {
		out, err := json.Marshal(v)
		if err != nil {
			panic(err)
		}
		answer = string(out)
	}
	fmt.Printf("JSON=%s\t%s\t%s\n", kind, in, answer)
}

var jsonInputs = []string{
	// Nothing given, and null for every field: the zero value.
	`Key {}`,
	`Bundle {}`,
	`Reset {}`,
	`ResetReceipt {}`,
	`ResetPin {}`,
	`Key {"id":null,"key":null}`,
	`Bundle {"version":null,"protocol":null,"server":null,"principal":null,"device_id":null,"account_epoch":null,"generation":null,"issued_at":null,"expires_at":null,"identity":null,"signing":null,"one_time_keys":null,"signature":null}`,
	`Reset {"version":null,"server":null,"principal":null,"device":null,"transition_id":null,"old_epoch":null,"old_identity":null,"old_signing":null,"new_epoch":null,"new_identity":null,"new_signing":null,"generation":null,"publication_digest":null,"reason":null,"signature":null}`,
	`ResetReceipt {"server":null,"device":null,"transition_id":null,"account_epoch":null,"digest":null,"publication_digest":null}`,
	`ResetPin {"epoch":null,"identity":null,"signing":null}`,
	`Bundle null`,
	`ResetPin null`,
	`Bundle {"one_time_keys":[null,{"id":null},{"id":"a","key":"b"}]}`,
	// Every field given.
	`Key {"id":"a","key":"b"}`,
	`Bundle {"version":"v","protocol":"p","server":"s","principal":"n","device_id":"d","account_epoch":1,"generation":2,"issued_at":3,"expires_at":4,"identity":"i","signing":"g","one_time_keys":[{"id":"a","key":"b"}],"signature":"+/8="}`,
	`Reset {"version":"v","server":"s","principal":"n","device":"d","transition_id":"t","old_epoch":1,"old_identity":"a","old_signing":"b","new_epoch":2,"new_identity":"c","new_signing":"e","generation":3,"publication_digest":"f","reason":"lost","signature":"+/8="}`,
	`ResetReceipt {"server":"s","device":"d","transition_id":"t","account_epoch":1,"digest":"a","publication_digest":"b"}`,
	`ResetPin {"epoch":1,"identity":"i","signing":"g"}`,
	// A list and a signature that are empty and not null.
	`Bundle {"one_time_keys":[],"signature":""}`,
	`Reset {"signature":""}`,
	// The base64 of a signature.
	`Reset {"signature":"+/\r\n8="}`,
	`Reset {"signature":"\n+/8=\r"}`,
	`Reset {"signature":"+/8=\n\n"}`,
	`Reset {"signature":"+/ 8="}`,
	`Reset {"signature":"+/\t8="}`,
	`Reset {"signature":"+/8"}`,
	`Reset {"signature":"+/8=="}`,
	`Reset {"signature":"+/9="}`,
	`Reset {"signature":"QR=="}`,
	`Reset {"signature":"Q==="}`,
	`Reset {"signature":"-_8="}`,
	`Reset {"signature":"+/8=+/8="}`,
	`Reset {"signature":"+/8=A"}`,
	`Reset {"signature":"="}`,
	// A signature as a list of numbers, and as something else.
	`Reset {"signature":[251,255]}`,
	`Reset {"signature":[]}`,
	`Reset {"signature":[0,255]}`,
	`Reset {"signature":[256]}`,
	`Reset {"signature":[-1]}`,
	`Reset {"signature":[1.0]}`,
	`Reset {"signature":[1e0]}`,
	`Reset {"signature":[null,7]}`,
	`Reset {"signature":["a"]}`,
	`Reset {"signature":[[1]]}`,
	`Reset {"signature":5}`,
	`Reset {"signature":true}`,
	`Reset {"signature":{}}`,
	`Bundle {"signature":[251,255]}`,
	// Numbers.
	`ResetPin {"epoch":-0}`,
	`ResetPin {"epoch":1.0}`,
	`ResetPin {"epoch":1e2}`,
	`ResetPin {"epoch":"1"}`,
	`ResetPin {"epoch":9223372036854775807}`,
	`ResetPin {"epoch":-9223372036854775808}`,
	`ResetPin {"epoch":9223372036854775808}`,
	`ResetPin {"epoch":true}`,
	// Texts, names and the rest of the document.
	`ResetPin {"identity":5}`,
	`ResetPin {"identity":["a"]}`,
	`ResetPin {"identity":"<&>\u2028\u2029\u007f\u0000\b\f\n\r\t\"\\/\u00e9\ud83d\ude00"}`,
	`ResetPin {"identity":"\ud800"}`,
	`ResetPin {"identity":"\ude00x"}`,
	`ResetPin {"Identity":"a","EPOCH":3}`,
	`ResetPin {"identity":"a","identity":"b","epoch":1,"epoch":2}`,
	`ResetPin {"identity":"a","IDENTITY":"b"}`,
	`ResetPin {"identity":"a","identity":null}`,
	`ResetPin {"other":{"identity":"x"},"identity":"a"}`,
	`ResetPin {"identity":"a"} x`,
	`ResetPin  {"identity" : "a" } `,
	`ResetPin []`,
	`ResetPin "a"`,
	`ResetPin {"identity":"a",}`,
	`ResetPin`,
	`Bundle {"one_time_keys":{"id":"a"}}`,
	`Bundle {"one_time_keys":[5]}`,
	`Bundle {"one_time_keys":[{"ID":"a","id":"b","key":null}]}`,
}
