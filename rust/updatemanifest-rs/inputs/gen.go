//go:build ignore

// gen prints the hand-picked inputs for the updatemanifest port, one call per
// line. Keys are derived from fixed seeds so the output is reproducible:
//
//	go run rust/updatemanifest-rs/inputs/gen.go > rust/updatemanifest-rs/inputs/own.jsonl
package main

import (
	"bytes"
	"crypto/ed25519"
	"crypto/sha512"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"math/big"
	"os"
	"strings"
)

const prefix = "# noxa-version: "

func ints(b []byte) []int {
	out := make([]int, len(b))
	for i, v := range b {
		out[i] = int(v)
	}
	return out
}

func emit(fn string, args ...any) {
	line, err := json.Marshal(map[string]any{"fn": fn, "args": args})
	if err != nil {
		panic(err)
	}
	fmt.Fprintln(os.Stdout, string(line))
}

func main() {
	seed := func(b byte) ed25519.PrivateKey { return ed25519.NewKeyFromSeed(bytes.Repeat([]byte{b}, 32)) }
	priv, other := seed('a'), seed('b')
	pub := base64.StdEncoding.EncodeToString(priv.Public().(ed25519.PublicKey))
	otherPub := base64.StdEncoding.EncodeToString(other.Public().(ed25519.PublicKey))
	sign := func(m []byte) []byte { return []byte(base64.StdEncoding.EncodeToString(ed25519.Sign(priv, m))) }
	verify := func(m, sig []byte, keys, version string) { emit("Verify", ints(m), ints(sig), keys, version) }

	m := []byte(prefix + "v1.2.3\nabc  client.exe\n")
	sig := sign(m)

	// The cases of TestVerify.
	patches := []byte(prefix + "v1.2.3\nabc  client.exe\ndef  server\n123  noxa-client-windows-amd64-from-1.2.2.patch\n")
	verify(m, sig, pub, "v1.2.3")
	verify(patches, sign(patches), pub, "v1.2.3")
	verify(m, sig, pub, "v1.2.4")
	verify([]byte(prefix+"v1.2.3\nabc  client.exf\n"), sig, pub, "v1.2.3")
	verify(m, sig, "", "v1.2.3")
	verify(m, sig, otherPub, "v1.2.3")
	verify(m, sig, otherPub+","+pub, "v1.2.3")
	verify(m, sig, pub, "")
	verify(nil, sig, pub, "v1.2.3")

	// Keys: spacing, line breaks inside base64, bad encodings and lengths.
	verify(m, sig, " "+otherPub+" ,\t"+pub+"\n", "v1.2.3")
	verify(m, sig, pub[:20]+"\r\n"+pub[20:], "v1.2.3")
	verify(m, sig, pub+",", "v1.2.3")
	verify(m, sig, strings.TrimRight(pub, "="), "v1.2.3")
	verify(m, sig, pub[:42]+"9=", "v1.2.3")
	verify(m, sig, "!!!!", "v1.2.3")
	verify(m, sig, base64.StdEncoding.EncodeToString(make([]byte, 31)), "v1.2.3")
	verify(m, sig, base64.StdEncoding.EncodeToString(make([]byte, 33)), "v1.2.3")
	verify(m, sig, base64.URLEncoding.EncodeToString(priv.Public().(ed25519.PublicKey)), "v1.2.3")
	// Not a curve point, the identity and a non-canonical encoding of it.
	notPoint := append([]byte{2}, make([]byte, 31)...)
	identity := append([]byte{1}, make([]byte, 31)...)
	nonCanonical := append([]byte{0xee}, append(make([]byte, 30), 0x7f)...)
	for i := range nonCanonical[1:31] {
		nonCanonical[i+1] = 0xff
	}
	for _, key := range [][]byte{notPoint, identity, nonCanonical} {
		verify(m, sig, base64.StdEncoding.EncodeToString(key), "v1.2.3")
		verify(m, sig, base64.StdEncoding.EncodeToString(key)+","+pub, "v1.2.3")
		// R = identity, S = 0 satisfies the equation for the identity key, so
		// a verifier that refuses small-order keys answers differently there.
		// A non-canonical R is refused by Go: that guards a lax R decoder.
		for _, r := range [][]byte{identity, nonCanonical} {
			zero := base64.StdEncoding.EncodeToString(append(append([]byte{}, r...), make([]byte, 32)...))
			verify(m, []byte(zero), base64.StdEncoding.EncodeToString(key), "v1.2.3")
		}
	}

	// Small-order R with an ordinary key: S = k*a makes [S]B - [k]A the
	// identity. Go accepts it; a verifier that refuses small-order R does not.
	le := func(b []byte) *big.Int {
		r := make([]byte, len(b))
		for i, v := range b {
			r[len(b)-1-i] = v
		}
		return new(big.Int).SetBytes(r)
	}
	groupOrder, _ := new(big.Int).SetString("7237005577332262213973186563042994240857116359379907606001950938285454250989", 10)
	seedHash := sha512.Sum512(priv.Seed())
	seedHash[0] &= 248
	seedHash[31] &= 127
	seedHash[31] |= 64
	a := le(seedHash[:32])
	challenge := func(r, key, msg []byte) *big.Int {
		h := sha512.Sum512(append(append(append([]byte{}, r...), key...), msg...))
		return new(big.Int).Mod(le(h[:]), groupOrder)
	}
	s := new(big.Int).Mod(new(big.Int).Mul(challenge(identity, priv.Public().(ed25519.PublicKey), m), a), groupOrder).FillBytes(make([]byte, 32))
	for i, j := 0, 31; i < j; i, j = i+1, j-1 {
		s[i], s[j] = s[j], s[i]
	}
	verify(m, []byte(base64.StdEncoding.EncodeToString(append(append([]byte{}, identity...), s...))), pub, "v1.2.3")
	// Keys of order 2 and 4 (and the order-4 key written non-canonically, and
	// the identity with the sign bit set), with R = identity and S = 0. Go
	// accepts only when the challenge is a multiple of the key's order, so
	// several messages are tried; a cofactored verifier accepts all of them.
	order2 := append([]byte{0xec}, append(bytes.Repeat([]byte{0xff}, 30), 0x7f)...)
	order4 := make([]byte, 32)
	order4High := append([]byte{0xed}, append(bytes.Repeat([]byte{0xff}, 30), 0x7f)...)
	identitySign := append([]byte{1}, append(make([]byte, 30), 0x80)...)
	zeroSig := []byte(base64.StdEncoding.EncodeToString(append(append([]byte{}, identity...), make([]byte, 32)...)))
	for _, key := range [][]byte{order2, order4, order4High, identitySign} {
		for i := 0; i < 6; i++ {
			verify([]byte(prefix+"v1.2.3\nabc  client.exe\n"+strings.Repeat("x", i)), zeroSig, base64.StdEncoding.EncodeToString(key), "v1.2.3")
		}
	}

	// S equal to the group order, and R as the identity with the sign bit
	// set: Go refuses both. Not covered here: points of mixed order (a
	// prime-order point plus a torsion point), keys of order 8 and small-order
	// R other than the identity; they need point addition.
	orderLE := groupOrder.FillBytes(make([]byte, 32))
	for i, j := 0, 31; i < j; i, j = i+1, j-1 {
		orderLE[i], orderLE[j] = orderLE[j], orderLE[i]
	}
	verify(m, []byte(base64.StdEncoding.EncodeToString(append(append([]byte{}, identity...), orderLE...))), base64.StdEncoding.EncodeToString(identity), "v1.2.3")
	verify(m, []byte(base64.StdEncoding.EncodeToString(append(append([]byte{}, identitySign...), make([]byte, 32)...))), base64.StdEncoding.EncodeToString(identity), "v1.2.3")

	// Signatures: spacing, line breaks, bad encodings, lengths, malleability.
	raw := ed25519.Sign(priv, m)
	enc := func(b []byte) []byte { return []byte(base64.StdEncoding.EncodeToString(b)) }
	verify(m, []byte(" \t"+string(sig)+"\r\n"), pub, "v1.2.3")
	verify(m, []byte(string(sig[:30])+"\n"+string(sig[30:])), pub, "v1.2.3")
	verify(m, []byte("\u00a0"+string(sig)+"\u3000"), pub, "v1.2.3")
	verify(m, []byte("\xff"+string(sig)), pub, "v1.2.3")
	verify(m, sig[:len(sig)-1], pub, "v1.2.3")
	verify(m, append(append([]byte{}, sig[:len(sig)-3]...), 'h', '=', '='), pub, "v1.2.3")
	verify(m, enc(raw[:63]), pub, "v1.2.3")
	verify(m, enc(append(append([]byte{}, raw...), 0)), pub, "v1.2.3")
	verify(m, nil, pub, "v1.2.3")
	verify(m, enc(make([]byte, 64)), pub, "v1.2.3")
	// S + L: the same signature with a non-canonical scalar.
	order := []byte{0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10}
	high := append([]byte{}, raw...)
	carry := 0
	for i := 0; i < 32; i++ {
		sum := int(high[32+i]) + int(order[i]) + carry
		high[32+i], carry = byte(sum), sum>>8
	}
	verify(m, enc(high), pub, "v1.2.3")
	flipped := append([]byte{}, raw...)
	flipped[0] ^= 1
	verify(m, enc(flipped), pub, "v1.2.3")
	flipped = append([]byte{}, raw...)
	flipped[63] |= 0x80
	verify(m, enc(flipped), pub, "v1.2.3")

	// Manifests: line endings, invalid UTF-8, version placement and quoting.
	for _, c := range []struct{ manifest, version string }{
		{prefix + "v1.2.3\r\nabc  client.exe\r\n", "v1.2.3"},
		{prefix + "v1.2.3", "v1.2.3"},
		{prefix + "  v1.2.3\t \n", "v1.2.3"},
		{prefix + "v1.2.3\n", " v1.2.3"},
		{prefix + "v1.2.3\n", "\u2003"},
		{prefix + "v1.2.3\n", "\u200b"},
		{prefix + "\u00a0\n", "v1.2.3"},
		{prefix + "\n", "v1.2.3"},
		{prefix + "v1\"2\\3\n", "v1.2.3"},
		{prefix + "v1.2.3\n", "v\"1\\\n\t"},
		{prefix + "v\xff\xfe\n", "v1.2.3"},
		{prefix + "vé☺\u00ad\u200b😀\x00\x7f\n", "v1.2.3"},
		{prefix + "v1.2.3\n", "é☺\U000e0001"},
		{"abc\n", "v1.2.3"},
		{"abc\n" + prefix + "v1.2.3\n", "v1.2.3"},
		{"abc\n" + prefix + "v1.2.3\r\n", "v1.2.3"},
		{"abc\r" + prefix + "v1.2.3\n", "v1.2.3"},
		{" " + prefix + "v1.2.3\n", "v1.2.3"},
		{prefix + "v1.2.3\n" + prefix + "v1.2.3\n", "v1.2.3"},
		{prefix + "v1.2.4\n" + prefix + "v1.2.3\n", "v1.2.3"},
		{prefix + "\n" + prefix + "v1.2.3\n", "v1.2.3"},
		{"# noxa-version:v1.2.3\n", "v1.2.3"},
		{"\n", "v1.2.3"},
		{"\xff", "v1.2.3"},
	} {
		emit("VerifyVersion", ints([]byte(c.manifest)), c.version)
		verify([]byte(c.manifest), sign([]byte(c.manifest)), pub, c.version)
	}
	emit("VerifyVersion", ints(nil), "v1.2.3")

	for _, s := range [][]byte{sig, []byte(" " + string(sig) + "\n"), sig[:10], enc(raw[:10]), nil, []byte("===="), []byte("Zg=x"), []byte("Zm9vYh==")} {
		emit("DecodeSignature", ints(s))
	}
}
