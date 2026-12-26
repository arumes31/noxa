//go:build ignore

// vectors prints what Go's crypto/ed25519 answers on the edges that ported
// units filter out before they reach it: keys of small order, encodings
// that are not canonical, a scalar that is not reduced, and a private key
// whose halves do not belong together. The test of noxa-gocompat-ed25519
// reads the output, and rust/tools/parity.sh keeps it current. Run it from
// the repository root:
//
//	go run rust/crates/noxa-gocompat-ed25519/gen/vectors.go > rust/crates/noxa-gocompat-ed25519/tests/vectors.txt
package main

import (
	"bytes"
	"crypto/ed25519"
	"encoding/hex"
	"fmt"

	"filippo.io/edwards25519"
)

func unhex(s string) []byte {
	b, err := hex.DecodeString(s)
	if err != nil {
		panic(err)
	}
	return b
}

func seed(b byte) ed25519.PrivateKey { return ed25519.NewKeyFromSeed(bytes.Repeat([]byte{b}, 32)) }

func join(parts ...[]byte) []byte { return bytes.Join(parts, nil) }

// plusOrder is sig with the group order added to S.
func plusOrder(sig []byte) []byte {
	order := unhex("edd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010")
	out := append([]byte{}, sig...)
	carry := 0
	for i := 0; i < 32; i++ {
		sum := int(out[32+i]) + int(order[i]) + carry
		out[32+i], carry = byte(sum), sum>>8
	}
	return out
}

func main() {
	ff := bytes.Repeat([]byte{0xff}, 31)
	// Points of small order.
	smallOrder := [][]byte{
		append([]byte{1}, make([]byte, 31)...), append(append([]byte{0xec}, ff[:30]...), 0x7f), make([]byte, 32),
		append(make([]byte, 31), 0x80), unhex("26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc05"),
		unhex("26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc85"),
		unhex("c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a"),
		unhex("c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac03fa"),
	}
	// Encodings that are not canonical (y = p + 1, y = p, the identity
	// with the sign bit), then two that are no point.
	odd := [][]byte{
		append(append([]byte{0xee}, ff[:30]...), 0x7f), append(append([]byte{0xed}, ff[:30]...), 0x7f),
		append(append([]byte{1}, make([]byte, 30)...), 0x80), append([]byte{2}, make([]byte, 31)...),
		bytes.Repeat([]byte{0xff}, 32),
	}
	signing, other := seed('s'), seed('t')
	messages := [][]byte{nil, []byte("message")}
	order := unhex("edd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010")

	// Verify: every key against signatures of every kind.
	keys := append(append([][]byte{signing[32:], other[32:]}, smallOrder...), odd...)
	for _, message := range messages {
		good := ed25519.Sign(signing, message)
		signatures := [][]byte{
			good, plusOrder(good), join(good[:32], order), join(good[:32], make([]byte, 32)),
			make([]byte, 64), join(smallOrder[0], make([]byte, 32)), join(smallOrder[0], order),
		}
		for _, r := range append(append([][]byte{}, smallOrder[1:]...), odd...) {
			signatures = append(signatures, join(r, make([]byte, 32)), join(r, good[32:]))
		}
		for _, key := range keys {
			for _, signature := range signatures {
				fmt.Printf("verify %x %x %x %t\n", key, message, signature, ed25519.Verify(key, message, signature))
			}
		}
	}

	// Sign: the seed of one key with the public half of another, of small
	// order, not canonical, and no point at all. Go signs with all of them;
	// the port refuses the last kind, which the line says.
	halves := append(append([][]byte{signing[32:], other[32:]}, smallOrder...), odd...)
	for _, message := range messages {
		for _, public := range halves {
			private := ed25519.PrivateKey(join(signing[:32], public))
			_, err := new(edwards25519.Point).SetBytes(public)
			kind := "sign"
			if err != nil {
				kind = "sign-no-point"
			}
			signature := ed25519.Sign(private, message)
			fmt.Printf("%s %x %x %x %t\n", kind, private, message, signature, ed25519.Verify(public, message, signature))
		}
	}
}
