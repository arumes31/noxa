//go:build ignore

// gen prints the hand-picked inputs for the chatcrypto port, one call per
// line. Keys and nonces are fixed, so the output is reproducible:
//
//	go run rust/chatcrypto-rs/inputs/gen.go > rust/chatcrypto-rs/inputs/own.jsonl
package main

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"strings"

	"golang.org/x/crypto/nacl/secretbox"
)

// call is one method call on the ring of a line of calls.
type call struct {
	Op   string
	ID   uint16
	Data []int
}

// ints is a []byte as the bridge takes it: a list of numbers, and null
// for a nil slice.
func ints(b []byte) []int {
	if b == nil {
		return nil
	}
	out := make([]int, len(b))
	for i, v := range b {
		out[i] = int(v)
	}
	return out
}

func emit(fn string, args ...any) {
	if args == nil {
		args = []any{}
	}
	line, err := json.Marshal(map[string]any{"fn": fn, "args": args})
	if err != nil {
		panic(err)
	}
	fmt.Println(string(line))
}

// raw is the KEK of b64Key in chatcrypto_test.go: 32 bytes counting up.
func raw(fill byte) [32]byte {
	var k [32]byte
	for i := range k {
		k[i] = fill + byte(i)
	}
	return k
}

func b64Key(fill byte) string {
	k := raw(fill)
	return base64.StdEncoding.EncodeToString(k[:])
}

func wrap(key []byte) call            { return call{Op: "Wrap", Data: ints(key)} }
func unwrap(id uint16, b []byte) call { return call{Op: "Unwrap", ID: id, Data: ints(b)} }

var (
	newestID    = call{Op: "NewestID"}
	ids         = call{Op: "IDs"}
	fingerprint = call{Op: "Fingerprint"}
	about       = []call{newestID, ids, fingerprint}
)

// sealed is what Go's secretbox makes of a scope key: nonce, then the box.
func sealed(kek [32]byte, nonce [24]byte, scope []byte) []byte {
	return secretbox.Seal(nonce[:], scope, &nonce, &kek)
}

// ring prints one line per call on the ring of env. random is what
// crypto/rand yields for the nonces of Wrap in turn, 24 bytes each, and
// zeros after its end. Without a call it asks for the newest id, which
// shows whether the ring loads.
func ring(env string, random []byte, calls ...call) {
	if calls == nil {
		calls = []call{newestID}
	}
	for _, c := range calls {
		switch c.Op {
		case "Wrap":
			nonce := random[:min(24, len(random))]
			random = random[len(nonce):]
			emit("Wrap", env, ints(nonce), c.Data)
		case "Unwrap":
			emit("Unwrap", env, c.ID, c.Data)
		default:
			emit(c.Op, env)
		}
	}
}

func main() {
	emit("WrappedLen")

	scope := make([]byte, 32)
	for i := range scope {
		scope[i] = byte(200 - i)
	}
	var nonce [24]byte
	for i := range nonce {
		nonce[i] = byte(0xa0 + i)
	}
	stream := append(append([]byte{}, nonce[:]...), bytes.Repeat([]byte{0x5c}, 24)...)
	one := "1:" + b64Key(7)

	// TestKEKWrapUnwrapRoundTrip: two wraps with different nonces, then a
	// wrapped key Go made, tampered in every part, cut and extended.
	good := sealed(raw(7), nonce, scope)
	flip := func(at int) []byte {
		b := append([]byte{}, good...)
		b[at] ^= 0xff
		return b
	}
	ring(one, stream,
		wrap(scope), wrap(scope), wrap(scope), newestID, unwrap(1, good), unwrap(1, flip(71)), unwrap(1, good[:71]),
		unwrap(2, good), unwrap(1, flip(0)), unwrap(1, flip(23)), unwrap(1, flip(24)), unwrap(1, flip(39)),
		unwrap(1, flip(40)), unwrap(1, append(append([]byte{}, good...), 0)), unwrap(1, nil), unwrap(1, good[:24]),
		unwrap(1, good[:40]), unwrap(0, good), unwrap(65535, good), unwrap(2, nil),
		unwrap(1, sealed(raw(8), nonce, scope)), unwrap(1, sealed(raw(7), nonce, scope[:31])),
		unwrap(1, append(sealed(raw(7), nonce, scope[:31]), 0)), unwrap(1, make([]byte, 72)),
	)
	// All-zero and all-one keys and nonces, and a nonce that ends early.
	ring(one, bytes.Repeat([]byte{0xff}, 30), wrap(make([]byte, 32)), wrap(bytes.Repeat([]byte{0xff}, 32)), wrap(scope))
	ring(one, nil, wrap(scope))
	ring(one, []byte{}, wrap(scope), unwrap(1, []byte{}))
	ring(one, make([]byte, 24), wrap(make([]byte, 32)))

	// TestKEKRotationUnwrapsOlderGenerations.
	var first [32]byte
	first[0] = 0xab
	old := sealed(raw(1), nonce, first[:])
	ring("1:"+b64Key(1), nonce[:], append([]call{wrap(first[:]), unwrap(1, old), unwrap(2, old)}, about...)...)
	rotated := "# rotated\n\n1:" + b64Key(1) + "\n2:" + b64Key(9) + "\n"
	ring(rotated, nonce[:], append([]call{
		unwrap(1, old), wrap(first[:]), unwrap(2, old), unwrap(2, sealed(raw(9), nonce, first[:])),
		unwrap(1, sealed(raw(9), nonce, first[:])),
	}, about...)...)
	ring("1:"+b64Key(1)+"\n1:"+b64Key(2)+"\n", nil)

	// TestMissingKEKFailsClosed: the environment value without an id, and
	// nothing at all, which fails every call.
	ring(b64Key(3), nil, about...)
	for _, blank := range []string{"", " ", "\n", " \t\r\n", "\u00a0\u2003", "\u200b", "\ufeff"} {
		ring(blank, nil)
	}
	ring("", nonce[:], append([]call{wrap(scope), unwrap(1, good)}, about...)...)
	ring("1:hunter2", nonce[:], append([]call{wrap(scope), unwrap(1, good)}, about...)...)

	// TestKEKRejectsNon32ByteMaterial and TestFingerprintIsDomainSeparated.
	b64 := base64.StdEncoding.EncodeToString
	for _, bad := range []string{"hunter2", "correct horse battery staple", b64(make([]byte, 16)), b64(make([]byte, 64)), ""} {
		ring("1:"+bad+"\n", nil)
	}
	ring("# nothing here\n", nil)
	ring("x:"+b64Key(1)+"\n", nil)
	ring("0:"+b64Key(1)+"\n", nil)
	ring("1:"+b64Key(5)+"\n", nil, about...)
	ring("1:"+b64Key(5)+"\n2:"+b64Key(11)+"\n", nil, about...)

	// The seeds and the corpus of FuzzParseRing. The line of 65537 bytes is
	// a test of the product crate: it is too long to record.
	key1, key2 := b64(bytes.Repeat([]byte{0x11}, 32)), b64(bytes.Repeat([]byte{0x22}, 32))
	for _, input := range []string{
		"# comments only\n\n", key1, "1:" + key1 + "\n2:" + key2 + "\n",
		"65535:" + key1 + "\r\n# rotated\r\n7:" + key2, "1:" + key1 + "\n1:" + key2, "0:" + key1,
		"not-an-id:" + key1, "1:not-base64",
	} {
		ring(input, nil, about...)
	}

	// Key ids: what strconv.ParseUint takes and what it does not.
	for _, id := range []string{
		"1", "01", "0000000000000000000000000000000000065535", "65535", "65536", "99999999999999999999", "0", "00",
		"+1", "-1", "-0", " 7 ", "\t7", "7\u00a0", "1_0", "0x1", "1e1", "1.0", "\uff11", "\u0661", "", " ", "#1", "1 2",
		"a", "１", "7\r",
	} {
		ring(id+":"+key1, nil, about...)
	}
	// Lines: what counts as a line, a comment and a separator, and the line
	// number an error names.
	for _, input := range []string{
		"\n\n# one\n  \n5:" + key1 + "\n\n6:bad\n", "\r\n\r\n3:" + key1 + "\r\n4:" + key2 + "\r\n4:" + key1,
		" \t9:" + key1 + " \t", "9 : " + key1, "9:\u00a0" + key1 + "\u3000", " # 9:" + key1, "#", "#\n" + key1,
		key1 + "#comment", key1 + " # comment", "1:2:" + key1, "1::" + key1, ":" + key1, key1 + ":", key1 + ":" + key2,
		"2:" + key1 + "\n" + key2, key1 + "\n" + key2, key1 + "\n1:" + key2, "3:" + key1 + "\n2:" + key2 + "\n1:" + key1,
		"1:" + key1 + "\n2:" + key2 + "\n3:" + key1 + "\n", key1 + "\r", key1 + "\r\r\n", "\r" + key1, key1 + "\n\r",
		"1:" + key1 + "\n\n\nx", "1:" + key1 + "\x00", "\x001:" + key1, "1:" + key1 + "\v\f", "1:" + key1 + "\u0085",
		"1:" + key1 + "\u2028", "1:" + key1 + "\u200b", "\ufeff1:" + key1, "1:" + key1 + "\n# " + strings.Repeat("x", 300),
		strings.Repeat("\n", 40) + "1:x",
	} {
		ring(input, nil, about...)
	}
	// Key material: what base64.StdEncoding takes and what it does not.
	k := raw(0x40)
	std := b64(k[:])
	for _, body := range []string{
		std, std[:43], std[:43] + "==", std + "=", std[:42] + "==", strings.TrimRight(std, "=") + "\n=", std[:20] + "\r" + std[20:],
		std[:20] + "\r\r" + std[20:], std[:20] + " " + std[20:], std[:20] + "\t" + std[20:], std[:42] + "B=", std[:42] + "/=",
		std[:42] + "9=", base64.URLEncoding.EncodeToString(bytes.Repeat([]byte{0xfb, 0xff}, 16)),
		b64(bytes.Repeat([]byte{0xfb, 0xff}, 16)), base64.RawStdEncoding.EncodeToString(k[:]), b64(k[:31]), b64(k[:30]),
		b64(append(k[:], 1)), b64(append(k[:], 1, 2)), "=" + std, std[:43] + "\r=", std[:43] + "=\r", std[:44] + std[:44],
		std[:40] + "====", "!" + std[1:], std[:43] + "\x00", strings.Repeat("=", 44), strings.Repeat("A", 44),
		strings.Repeat("A", 43) + "=", strings.Repeat("/", 43) + "=", "é" + std[2:],
	} {
		ring("12:"+body, nil, about...)
	}

	// Wrapped keys Go made under rings of one and of three keys, opened
	// with the right key, and wrapped again with the same nonce.
	for i := 0; i < 16; i++ {
		id := []uint16{1, 2, 255, 256, 65535}[i%5]
		for j := range scope {
			scope[j] = byte(i*31 + j*7)
		}
		for j := range nonce {
			nonce[j] = byte(i*17 + j*3)
		}
		env := fmt.Sprintf("%d:%s", id, b64Key(byte(i*13)))
		if i%2 == 1 {
			env = fmt.Sprintf("%d:%s\n%s\n%d:%s", id-1, b64Key(byte(i)), env, id/2, b64Key(byte(i+1)))
		}
		ring(env, nonce[:], unwrap(id, sealed(raw(byte(i*13)), nonce, scope)), wrap(scope), newestID, ids)
	}
}
