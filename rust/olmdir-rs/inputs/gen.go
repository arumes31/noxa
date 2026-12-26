//go:build ignore

// gen prints the hand-picked inputs for the olmdir port, one call per line.
// Keys come from fixed seeds, so the output is reproducible. Run it from the
// repository root, where it reads the shared directory vectors:
//
//	go run rust/olmdir-rs/inputs/gen.go > rust/olmdir-rs/inputs/own.jsonl
package main

import (
	"bytes"
	"crypto/ecdh"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"strings"

	"filippo.io/edwards25519"

	"noxa/internal/devicetrust"
	"noxa/internal/e2ee/olmdir"
	"noxa/internal/netproto"
)

const (
	server    = "tls-sha256:abababababababababababababababababababababababababababababababab"
	maxSafe   = 9007199254740991
	now       = 1800000000
	principal = "dave"
	device    = "dave-phone"
	alphabet  = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
)

var b64 = base64.RawStdEncoding.EncodeToString

func ints(b []byte) any {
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
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(map[string]any{"fn": fn, "args": args}); err != nil {
		panic(err)
	}
	fmt.Print(buf.String())
}

// object is a Bundle or a Reset as the adapter takes it: the JSON layout,
// with the signature as a list of numbers.
func object(v any, signature []byte) map[string]any {
	raw, err := json.Marshal(v)
	if err != nil {
		panic(err)
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	var out map[string]any
	if err := dec.Decode(&out); err != nil {
		panic(err)
	}
	out["signature"] = ints(signature)
	return out
}

func bundle(b olmdir.Bundle) map[string]any { return object(b, b.Signature) }
func reset(r olmdir.Reset) map[string]any   { return object(r, r.Signature) }

func page(resets ...olmdir.Reset) []any {
	out := []any{}
	for _, r := range resets {
		out = append(out, reset(r))
	}
	return out
}

func unhex(s string) []byte {
	b, err := hex.DecodeString(s)
	if err != nil {
		panic(err)
	}
	return b
}

func seed(b byte) ed25519.PrivateKey { return ed25519.NewKeyFromSeed(bytes.Repeat([]byte{b}, 32)) }

// signing and curve are the public keys of fixed private keys, as the
// directory writes them.
func signing(b byte) string { return b64(seed(b)[32:]) }

func curve(b byte) string {
	key, err := ecdh.X25519().NewPrivateKey(bytes.Repeat([]byte{b}, 32))
	if err != nil {
		panic(err)
	}
	return b64(key.PublicKey().Bytes())
}

func keyID(n uint64) string { return b64(binary.BigEndian.AppendUint64(nil, n)) }

func flip(b []byte, at int) []byte {
	out := append([]byte{}, b...)
	out[at] ^= 1
	return out
}

// plusOrder is sig with the group order added to S: the same signature with
// a scalar that is not reduced.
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

// mixed is private with t added to its public half: a key of mixed order.
func mixed(private ed25519.PrivateKey, t []byte) ed25519.PrivateKey {
	p, err := new(edwards25519.Point).SetBytes(private[32:])
	if err != nil {
		panic(err)
	}
	q, err := new(edwards25519.Point).SetBytes(t)
	if err != nil {
		panic(err)
	}
	return append(append(ed25519.PrivateKey{}, private[:32]...), new(edwards25519.Point).Add(p, q).Bytes()...)
}

func main() {
	ff := bytes.Repeat([]byte{0xff}, 31)
	// Ed25519 points of small order, then encodings that are not canonical
	// (y = p + 1, y = p, the identity with the sign bit), then no point.
	smallOrder := [][]byte{
		append([]byte{1}, make([]byte, 31)...), append(append([]byte{0xec}, ff[:30]...), 0x7f), make([]byte, 32),
		append(make([]byte, 31), 0x80), unhex("26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc05"),
		unhex("26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc85"),
		unhex("c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a"),
		unhex("c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac03fa"),
	}
	odd := [][]byte{
		append(append([]byte{0xee}, ff[:30]...), 0x7f), append(append([]byte{0xed}, ff[:30]...), 0x7f),
		append(append([]byte{1}, make([]byte, 30)...), 0x80), append([]byte{2}, make([]byte, 31)...),
		bytes.Repeat([]byte{0xff}, 32),
	}
	// X25519 points of low order, the values around the field prime, and
	// each with the unused top bit set.
	lowOrder := [][]byte{
		make([]byte, 32), append([]byte{1}, make([]byte, 31)...),
		unhex("e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800"),
		unhex("5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157"),
		append(append([]byte{0xec}, ff[:30]...), 0x7f), append(append([]byte{0xed}, ff[:30]...), 0x7f),
		append(append([]byte{0xee}, ff[:30]...), 0x7f), append(append([]byte{0xeb}, ff[:30]...), 0x7f),
		append(append([]byte{0xed}, ff[:30]...), 0x7e), append(append([]byte{0xec}, ff[:29]...), 0xfe, 0x7f),
		append([]byte{2}, make([]byte, 31)...), append([]byte{9}, make([]byte, 31)...),
	}
	for _, p := range lowOrder[:12] {
		lowOrder = append(lowOrder, append(append([]byte{}, p[:31]...), p[31]|0x80))
	}

	emit("PackageConstants")
	emit("Receipt", map[string]any{})
	emit("Receipt", map[string]any{
		"server": server, "device": device, "transition_id": "t", "account_epoch": int64(math.MaxInt64),
		"digest": strings.Repeat("0", 64), "publication_digest": strings.Repeat("f", 64),
	})
	emit("Receipt", map[string]any{"account_epoch": int64(math.MinInt64), "digest": "ünï\u2028<&>"})

	// ServerBinding: TestAuthenticatedServerBindingCanonicalization, then
	// every way the two forms can be nearly right.
	hex64 := strings.Repeat("0123456789abcdef", 4)
	pairs := strings.TrimSuffix(strings.Repeat("a1:", 32), ":")
	for _, s := range []string{
		strings.Repeat("A", 64), strings.TrimSuffix(strings.Repeat("AA:", 32), ":"), "", "display.example", strings.Repeat("a", 63),
		strings.Repeat("aa:", 32), hex64, strings.ToUpper(hex64), strings.Repeat("aB", 32), pairs, strings.ToUpper(pairs),
		hex64[:63] + "g", hex64 + "0", hex64 + "\n", " " + hex64, "tls-sha256:" + hex64, hex64[:62] + "é", strings.Repeat("a", 65),
		":" + pairs[:94], pairs[:94], pairs + ":", pairs + ":a1", pairs[3:], strings.Replace(pairs, ":", "-", 1),
		strings.Replace(pairs, ":", "", 1) + "a", "a:1" + pairs[3:], strings.Replace(pairs, "a1", "g1", 1), strings.ReplaceAll(pairs, ":", "::"),
		strings.Repeat("a", 95), strings.Repeat(":", 95), strings.Repeat("a1:", 31) + "a\u212a", strings.Repeat("\u212a", 64),
		strings.Repeat("a", 63) + "\u0130", pairs[:92] + "\n" + pairs[93:], strings.Repeat("a", 32) + ":" + strings.Repeat("a", 32), "\x00",
	} {
		emit("ServerBinding", s)
	}

	texts := []string{
		"", "a", strings.Repeat("a", 128), strings.Repeat("a", 129), strings.Repeat("é", 64), strings.Repeat("é", 64) + "a",
		strings.Repeat("a", 127) + "é", strings.Repeat("😀", 32), strings.Repeat("😀", 32) + "a", "a\x00b", "\x1f", "\x7f", "tab\there", "line\nfeed",
		"\u0080", "\u009f", "\u00a0", "\u00ad", "\u2028", "\u200b", "\ufeff", "\ufffd", " ", "fixture-üser", "<&>\"'\\",
	}
	for _, s := range texts {
		emit("ValidText", s)
	}

	// KeyNumber: the limits of the number, and every text that is not the
	// canonical unpadded base64 of 8 bytes.
	for _, id := range []string{
		keyID(0), keyID(1), keyID(255), keyID(1 << 32), keyID(maxSafe), keyID(maxSafe + 1), keyID(math.MaxInt64), keyID(math.MaxInt64 + 1),
		keyID(math.MaxUint64), keyID(0xfbf0000000000000), "", "A", keyID(1)[:10], keyID(1) + "A", keyID(1) + "=", keyID(1)[:10] + "=",
		"AAAAAAAAAAB", "AAAAAAAAAAC", "AAAAAAAAAAE", "AAAAAAAAAAI", "AAAAAAAAAAQ", "AAAAAAAAAAg", "AAAAAAAAAA-", "AAAAAAAAAA_", "AAAAAAAAAA+",
		"AAAAAAAAAA/", "++++++++++8", "//////////8", "AAAAAAAAAA\n", "AAAAA\nAAAAAA", "AAAAA\nAAAAA", "AAAAA AAAAA", "AAAAAAAAAAé", "AAAAAAAAAé",
		base64.StdEncoding.EncodeToString(make([]byte, 8)), b64(make([]byte, 7)), b64(make([]byte, 9)),
	} {
		emit("KeyNumber", id)
	}

	curves := []string{
		curve(1), curve(2), "", "A", curve(1)[:42], curve(1) + "A", curve(1) + "=", curve(1)[:42] + "=", curve(1)[:42] + "\n",
		base64.RawURLEncoding.EncodeToString(bytes.Repeat([]byte{0xfb}, 32)), b64(bytes.Repeat([]byte{0xfb}, 32))[:42] + "/",
		base64.StdEncoding.EncodeToString(make([]byte, 32)), b64(make([]byte, 31)), b64(make([]byte, 33)), curve(1)[:20] + "\n" + curve(1)[20:],
		curve(1)[:20] + "\n" + curve(1)[21:], strings.Repeat("é", 21) + "A",
	}
	// The two unused bits of the last character must be zero.
	last := strings.IndexByte(alphabet, curve(1)[42])
	for bits := 1; bits < 4; bits++ {
		curves = append(curves, curve(1)[:42]+string(alphabet[last&^3|bits]))
	}
	for _, p := range lowOrder {
		curves = append(curves, b64(p))
	}
	for _, s := range curves {
		emit("ValidCurve", s)
	}

	signings := []string{signing(1), signing(2), "", curve(1), signing(1)[:42], signing(1) + "A", signing(1) + "="}
	for _, t := range smallOrder[1:] {
		signings = append(signings, b64(mixed(seed(1), t)[32:]))
	}
	for _, p := range append(append([][]byte{}, smallOrder...), odd...) {
		signings = append(signings, b64(p))
	}
	for _, s := range signings {
		emit("ValidSigning", s)
	}

	// The shared directory vectors (TestSharedDirectoryVectors and
	// TestAccountEpochSignedAndRequired): the device key comes from the
	// trust chain as in the test.
	var f struct {
		Server         string
		Principal      string
		DeviceID       string `json:"device_id"`
		RootSigning    []byte `json:"root_signing"`
		RootEncryption []byte `json:"root_encryption"`
		Devices        []netproto.DMDevice
		Bundle         olmdir.Bundle
		KeyID          string `json:"key_id"`
		Now            int64
		BundleCases    []struct{ Bundle olmdir.Bundle } `json:"bundle_cases"`
	}
	data, err := os.ReadFile("internal/e2ee/olmdir/testdata/directory-v1.json")
	if err != nil {
		panic(err)
	}
	if err := json.Unmarshal(data, &f); err != nil {
		panic(err)
	}
	devices, err := devicetrust.Verify(f.Principal, f.RootSigning, [32]byte(f.RootEncryption), f.Devices)
	if err != nil {
		panic(err)
	}
	phone := []byte(devices[1].Signing)
	emit("BundleTranscript", bundle(f.Bundle))
	emit("PublicationDigest", bundle(f.Bundle))
	emit("BundleVerify", bundle(f.Bundle), ints(phone), f.Server, f.Principal, f.DeviceID, f.Now)
	emit("BundleVerifyEvidence", bundle(f.Bundle), ints(phone), f.Server, f.Principal, f.DeviceID)
	for _, c := range append(f.BundleCases, struct{ Bundle olmdir.Bundle }{f.Bundle}) {
		emit("BundleVerifyClaim", bundle(c.Bundle), ints(phone), f.Server, f.Principal, f.DeviceID, f.Bundle.Identity, f.KeyID, f.Now)
		emit("BundleTranscript", bundle(c.Bundle))
	}
	emit("BundleVerifyClaim", bundle(f.Bundle), ints(phone), f.Server, f.Principal, f.DeviceID, "changed", f.KeyID, f.Now)
	emit("BundleVerifyClaim", bundle(f.Bundle), ints(f.RootSigning), f.Server, f.Principal, f.DeviceID, f.Bundle.Identity, f.KeyID, f.Now)
	for _, epoch := range []int64{1, 2, 0} {
		b := f.Bundle
		b.AccountEpoch = epoch
		emit("BundleTranscript", bundle(b))
	}

	// A bundle of fixed keys, and every field of it changed. Each is
	// signed again, so only the changed field decides.
	noxa := seed('n')
	public := []byte(noxa[32:])
	base := olmdir.Bundle{
		Version: olmdir.Version, Protocol: olmdir.Protocol, Server: server, Principal: principal, DeviceID: device, AccountEpoch: 3,
		Generation: 7, IssuedAt: now - 10, ExpiresAt: now + 3600, Identity: curve(1), Signing: signing(1),
		OneTimeKeys: []olmdir.Key{{ID: keyID(1), Key: curve(2)}, {ID: keyID(2), Key: curve(3)}, {ID: keyID(math.MaxInt64), Key: curve(4)}},
	}
	good, err := base.Sign(noxa)
	if err != nil {
		panic(err)
	}
	keys := func(n int) []olmdir.Key {
		out := []olmdir.Key{}
		for i := 0; i < n; i++ {
			out = append(out, olmdir.Key{ID: keyID(uint64(i)), Key: curve(byte(i + 10))})
		}
		return out
	}
	changes := []func(*olmdir.Bundle){
		func(b *olmdir.Bundle) {},
		func(b *olmdir.Bundle) { b.Version = "" },
		func(b *olmdir.Bundle) { b.Version = olmdir.ResetVersion },
		func(b *olmdir.Bundle) { b.Protocol = "noxa-olm-v2" },
		func(b *olmdir.Bundle) { b.Server = server[11:] },
		func(b *olmdir.Bundle) { b.Server = "tls-sha256:" },
		func(b *olmdir.Bundle) { b.Server = strings.ToUpper(server) },
		func(b *olmdir.Bundle) { b.Server = "tls-sha256:" + strings.ToUpper(server[11:]) },
		func(b *olmdir.Bundle) { b.Server = server[:74] },
		func(b *olmdir.Bundle) { b.Server = server + "a" },
		func(b *olmdir.Bundle) { b.Server = server + "\n" },
		func(b *olmdir.Bundle) { b.Server = "tls-sha256:tls-sha256:" + server[22:] },
		func(b *olmdir.Bundle) { b.Server = "tls-sha256:" + hex64 },
		func(b *olmdir.Bundle) { b.AccountEpoch = 0 },
		func(b *olmdir.Bundle) { b.AccountEpoch = -1 },
		func(b *olmdir.Bundle) { b.AccountEpoch = 1 },
		func(b *olmdir.Bundle) { b.AccountEpoch = maxSafe },
		func(b *olmdir.Bundle) { b.AccountEpoch = maxSafe + 1 },
		func(b *olmdir.Bundle) { b.AccountEpoch = math.MaxInt64 },
		func(b *olmdir.Bundle) { b.AccountEpoch = math.MinInt64 },
		func(b *olmdir.Bundle) { b.Generation = 0 },
		func(b *olmdir.Bundle) { b.Generation = 1 },
		func(b *olmdir.Bundle) { b.Generation = maxSafe },
		func(b *olmdir.Bundle) { b.Generation = maxSafe + 1 },
		func(b *olmdir.Bundle) { b.Generation = math.MinInt64 },
		func(b *olmdir.Bundle) { b.IssuedAt = 0 },
		func(b *olmdir.Bundle) { b.IssuedAt, b.ExpiresAt = 1, 2 },
		func(b *olmdir.Bundle) { b.IssuedAt, b.ExpiresAt = 1, 1 },
		func(b *olmdir.Bundle) { b.IssuedAt, b.ExpiresAt = 2, 1 },
		func(b *olmdir.Bundle) { b.IssuedAt = -5 },
		func(b *olmdir.Bundle) { b.IssuedAt, b.ExpiresAt = math.MinInt64, 1 },
		func(b *olmdir.Bundle) { b.IssuedAt, b.ExpiresAt = math.MinInt64, math.MaxInt64 },
		func(b *olmdir.Bundle) { b.IssuedAt, b.ExpiresAt = math.MaxInt64, math.MinInt64 },
		func(b *olmdir.Bundle) { b.ExpiresAt = b.IssuedAt + 604800 },
		func(b *olmdir.Bundle) { b.ExpiresAt = b.IssuedAt + 604801 },
		func(b *olmdir.Bundle) { b.IssuedAt, b.ExpiresAt = maxSafe-604800, maxSafe },
		func(b *olmdir.Bundle) { b.IssuedAt, b.ExpiresAt = maxSafe-604800, maxSafe+1 },
		func(b *olmdir.Bundle) { b.IssuedAt, b.ExpiresAt = maxSafe, maxSafe+1 },
		func(b *olmdir.Bundle) { b.IssuedAt, b.ExpiresAt = maxSafe-1, maxSafe },
		func(b *olmdir.Bundle) { b.Identity = "" },
		func(b *olmdir.Bundle) { b.Identity = b64(lowOrder[0]) },
		func(b *olmdir.Bundle) { b.Identity = signing(1) },
		func(b *olmdir.Bundle) { b.Identity = curve(2) },
		func(b *olmdir.Bundle) { b.Identity = curve(9) },
		func(b *olmdir.Bundle) { b.Signing = "" },
		func(b *olmdir.Bundle) { b.Signing = b64(smallOrder[0]) },
		func(b *olmdir.Bundle) { b.Signing = b64(odd[3]) },
		func(b *olmdir.Bundle) { b.Signing = signing(2) },
		func(b *olmdir.Bundle) { b.Signing = curve(1) },
		func(b *olmdir.Bundle) { b.OneTimeKeys = nil },
		func(b *olmdir.Bundle) { b.OneTimeKeys = []olmdir.Key{} },
		func(b *olmdir.Bundle) { b.OneTimeKeys = keys(1) },
		func(b *olmdir.Bundle) { b.OneTimeKeys = keys(olmdir.MaxKeys) },
		func(b *olmdir.Bundle) { b.OneTimeKeys = keys(olmdir.MaxKeys + 1) },
		func(b *olmdir.Bundle) { b.OneTimeKeys[0], b.OneTimeKeys[1] = b.OneTimeKeys[1], b.OneTimeKeys[0] },
		func(b *olmdir.Bundle) { b.OneTimeKeys[1].ID = b.OneTimeKeys[0].ID },
		func(b *olmdir.Bundle) { b.OneTimeKeys[2].Key = b.OneTimeKeys[0].Key },
		func(b *olmdir.Bundle) { b.OneTimeKeys[2] = b.OneTimeKeys[0] },
		func(b *olmdir.Bundle) { b.OneTimeKeys[1].Key = b.Identity },
		func(b *olmdir.Bundle) { b.OneTimeKeys[1].Key = b64(lowOrder[1]) },
		func(b *olmdir.Bundle) { b.OneTimeKeys[1].Key = "" },
		func(b *olmdir.Bundle) { b.OneTimeKeys[1].ID = "" },
		func(b *olmdir.Bundle) { b.OneTimeKeys[1].ID = keyID(math.MaxInt64 + 1) },
		func(b *olmdir.Bundle) { b.OneTimeKeys[1].ID = keyID(0) + "=" },
		func(b *olmdir.Bundle) { b.OneTimeKeys[1] = olmdir.Key{} },
	}
	for _, s := range texts {
		changes = append(changes, func(b *olmdir.Bundle) { b.Principal = s }, func(b *olmdir.Bundle) { b.DeviceID = s })
	}
	for _, change := range changes {
		b := base
		b.OneTimeKeys = append([]olmdir.Key{}, base.OneTimeKeys...)
		change(&b)
		emit("BundleTranscript", bundle(b))
		emit("BundleSign", bundle(b), ints(noxa))
		// Signed whatever it holds, so the checks after the signature show.
		b.Signature = make([]byte, 64)
		if signed, err := b.Sign(noxa); err == nil {
			b = signed
		}
		emit("PublicationDigest", bundle(b))
		emit("BundleVerify", bundle(b), ints(public), b.Server, b.Principal, b.DeviceID, now)
		emit("BundleVerifyEvidence", bundle(b), ints(public), b.Server, b.Principal, b.DeviceID)
		emit("BundleVerifyClaim", bundle(b), ints(public), b.Server, b.Principal, b.DeviceID, "", keyID(1), now)
		emit("BundleVerifyReservedClaim", bundle(b), ints(public), b.Server, b.Principal, b.DeviceID, b.Identity, keyID(1), now+1, now)
	}

	// Sign: private keys of every wrong length, and keys whose halves do
	// not belong together. A public half that is no curve point is the
	// known difference from Go and is a test of the product crate.
	halves := []ed25519.PrivateKey{append(append(ed25519.PrivateKey{}, noxa[:32]...), seed('t')[32:]...)}
	for _, t := range smallOrder[1:] {
		halves = append(halves, mixed(noxa, t))
	}
	for _, p := range append(append([][]byte{}, smallOrder...), odd[:3]...) {
		halves = append(halves, append(append(ed25519.PrivateKey{}, noxa[:32]...), p...))
	}
	baseReset := olmdir.Reset{
		Version: olmdir.ResetVersion, Server: server, Principal: principal, Device: device, TransitionID: "ta", OldEpoch: 3,
		OldIdentity: curve(1), OldSigning: signing(1), NewEpoch: 4, NewIdentity: curve(5), NewSigning: signing(5), Generation: 2,
		PublicationDigest: strings.Repeat("cd", 32), Reason: "lost",
	}
	for _, key := range [][]byte{nil, {}, noxa[:32], noxa[:63], append(append([]byte{}, noxa...), 0), make([]byte, 64), seed('t')} {
		emit("BundleSign", bundle(base), ints(key))
		emit("ResetSign", reset(baseReset), ints(key))
		emit("BundleSign", bundle(olmdir.Bundle{}), ints(key))
		emit("ResetSign", reset(olmdir.Reset{}), ints(key))
	}
	// What Go signed with such keys verifies under the public half for some
	// messages only, when the key is of mixed order.
	for _, key := range halves {
		emit("ResetSign", reset(baseReset), ints(key))
		for generation := int64(1); generation <= 4; generation++ {
			b := base
			b.Generation = generation
			emit("BundleSign", bundle(b), ints(key))
			signed, err := b.Sign(key)
			if err != nil {
				panic(err)
			}
			emit("BundleVerifyEvidence", bundle(signed), ints(key[32:]), server, principal, device)
			emit("BundleVerifyEvidence", bundle(signed), ints(public), server, principal, device)
		}
	}

	// Verify: whose bundle it is, the key, the signature and the time.
	verify := func(b olmdir.Bundle, key []byte, server, principal, device string, at int64) {
		emit("BundleVerify", bundle(b), ints(key), server, principal, device, at)
		emit("BundleVerifyEvidence", bundle(b), ints(key), server, principal, device)
		emit("BundleVerifyClaim", bundle(b), ints(key), server, principal, device, b.Identity, keyID(2), at)
		emit("BundleVerifyReservedClaim", bundle(b), ints(key), server, principal, device, "", keyID(2), at+1, at)
	}
	verify(good, public, server, principal, device, now)
	verify(good, public, "tls-sha256:"+hex64, principal, device, now)
	verify(good, public, server[11:], principal, device, now)
	verify(good, public, server, "eve", device, now)
	verify(good, public, server, "", device, now)
	verify(good, public, server, principal, "dave-laptop", now)
	verify(good, public, server, device, principal, now)
	for _, key := range [][]byte{nil, {}, public[:31], append(append([]byte{}, public...), 0), seed('t')[32:], flip(public, 0), noxa, make([]byte, 32)} {
		verify(good, key, server, principal, device, now)
	}
	for _, sig := range [][]byte{
		nil, {}, good.Signature[:63], append(append([]byte{}, good.Signature...), 0), flip(good.Signature, 0), flip(good.Signature, 31),
		flip(good.Signature, 32), flip(good.Signature, 63), plusOrder(good.Signature), make([]byte, 64),
	} {
		b := good
		b.Signature = sig
		verify(b, public, server, principal, device, now)
		emit("PublicationDigest", bundle(b))
	}
	// Keys of small order with the signature that the identity satisfies
	// (R = identity, S = 0), and keys that are not canonical or no point.
	zero := append(append([]byte{}, smallOrder[0]...), make([]byte, 32)...)
	for _, key := range append(append([][]byte{}, smallOrder...), odd...) {
		b := good
		b.Signature = zero
		verify(b, key, server, principal, device, now)
		verify(good, key, server, principal, device, now)
	}
	// The time: issued at most 300 seconds ahead, not yet expired.
	// -62135596800 is the zero time.Time.
	for _, at := range []int64{
		good.IssuedAt - 301, good.IssuedAt - 300, good.IssuedAt - 299, good.IssuedAt, good.ExpiresAt - 1, good.ExpiresAt, good.ExpiresAt + 1,
		0, -1, 1, -62135596800, math.MaxInt64, math.MaxInt64 - 299, math.MaxInt64 - 300, math.MinInt64, math.MinInt64 + 1, maxSafe, maxSafe + 1,
	} {
		emit("BundleVerify", bundle(good), ints(public), server, principal, device, at)
		emit("BundleVerifyClaim", bundle(good), ints(public), server, principal, device, "", keyID(1), at)
	}

	// VerifyClaim: the pinned identity and the claimed key.
	claim := func(pinned, id string) {
		emit("BundleVerifyClaim", bundle(good), ints(public), server, principal, device, pinned, id, now)
		emit("BundleVerifyReservedClaim", bundle(good), ints(public), server, principal, device, pinned, id, now+1, now)
	}
	for _, pinned := range []string{"", good.Identity, "changed", curve(2), good.Identity + "=", strings.ToLower(good.Identity), good.Signing} {
		claim(pinned, keyID(1))
	}
	for _, id := range []string{keyID(1), keyID(2), keyID(math.MaxInt64), keyID(3), "", keyID(1) + "=", curve(2), strings.ToLower(keyID(2))} {
		claim("", id)
		claim("changed", id)
	}
	// A bundle that does not verify and a changed identity: the bundle
	// decides.
	emit("BundleVerifyClaim", bundle(good), ints(public), server, "eve", device, "changed", keyID(1), now)
	emit("BundleVerifyClaim", bundle(good), ints(public), server, principal, device, "changed", keyID(1), good.ExpiresAt)

	// VerifyReservedClaim: a key reserved before expiry may be claimed up
	// to an hour after it.
	for _, c := range [][2]int64{
		{now, now}, {now + 1, now}, {now - 1, now}, {good.ExpiresAt + 3600, now}, {good.ExpiresAt + 3601, now},
		{good.ExpiresAt + 3600, good.ExpiresAt + 3599}, {good.ExpiresAt + 3600, good.ExpiresAt + 3600}, {good.ExpiresAt + 10, good.ExpiresAt + 5},
		{good.IssuedAt, good.IssuedAt - 300}, {good.IssuedAt, good.IssuedAt - 301}, {good.IssuedAt - 299, good.IssuedAt - 300},
		{math.MaxInt64, now}, {math.MaxInt64, math.MaxInt64 - 1}, {math.MaxInt64, math.MaxInt64}, {math.MinInt64, math.MinInt64},
		{math.MinInt64 + 1, math.MinInt64}, {now, math.MinInt64}, {0, -1}, {1, 0}, {math.MaxInt64 - 200, math.MaxInt64 - 299},
	} {
		emit("BundleVerifyReservedClaim", bundle(good), ints(public), server, principal, device, "", keyID(1), c[0], c[1])
	}
	emit("BundleVerifyReservedClaim", bundle(good), ints(public), server, "eve", device, "", keyID(1), now+1, now)
	emit("BundleVerifyReservedClaim", bundle(good), ints(seed('t')[32:]), server, principal, device, "", keyID(1), now+1, now)

	// Reset: every field changed, each signed again.
	resetChanges := []func(*olmdir.Reset){
		func(r *olmdir.Reset) {},
		func(r *olmdir.Reset) { r.Version = olmdir.Version },
		func(r *olmdir.Reset) { r.Version = "" },
		func(r *olmdir.Reset) { r.Server = server[:74] },
		func(r *olmdir.Reset) { r.Server = server + "a" },
		func(r *olmdir.Reset) { r.Server = "tls-sha512:" + server[11:] },
		func(r *olmdir.Reset) { r.Server = "tls-sha256:" + strings.ToUpper(server[11:]) },
		func(r *olmdir.Reset) { r.Server = "" },
		func(r *olmdir.Reset) { r.Server = server[:73] + "é" },
		func(r *olmdir.Reset) { r.Server = strings.Repeat("é", 5) + ":" + server[11:] },
		func(r *olmdir.Reset) { r.Server = server[:74] + "\n" },
		func(r *olmdir.Reset) { r.Server = "tls-sha256:" + hex64 },
		func(r *olmdir.Reset) { r.OldEpoch, r.NewEpoch = 0, 1 },
		func(r *olmdir.Reset) { r.OldEpoch, r.NewEpoch = 1, 2 },
		func(r *olmdir.Reset) { r.OldEpoch, r.NewEpoch = -1, 0 },
		func(r *olmdir.Reset) { r.NewEpoch = r.OldEpoch },
		func(r *olmdir.Reset) { r.NewEpoch = r.OldEpoch + 2 },
		func(r *olmdir.Reset) { r.NewEpoch = r.OldEpoch - 1 },
		func(r *olmdir.Reset) { r.OldEpoch, r.NewEpoch = maxSafe-1, maxSafe },
		func(r *olmdir.Reset) { r.OldEpoch, r.NewEpoch = maxSafe, maxSafe+1 },
		// Go's int64 wraps: the epoch after the largest is the smallest.
		func(r *olmdir.Reset) { r.OldEpoch, r.NewEpoch = math.MaxInt64, math.MinInt64 },
		func(r *olmdir.Reset) { r.OldEpoch, r.NewEpoch = math.MaxInt64, math.MaxInt64 },
		func(r *olmdir.Reset) { r.OldEpoch, r.NewEpoch = math.MaxInt64-1, math.MaxInt64 },
		func(r *olmdir.Reset) { r.OldEpoch, r.NewEpoch = math.MinInt64, math.MinInt64+1 },
		func(r *olmdir.Reset) { r.Generation = 1 },
		func(r *olmdir.Reset) { r.Generation = 0 },
		func(r *olmdir.Reset) { r.Generation = 3 },
		func(r *olmdir.Reset) { r.Generation = maxSafe },
		func(r *olmdir.Reset) { r.Generation = maxSafe + 1 },
		func(r *olmdir.Reset) { r.Generation = math.MinInt64 },
		func(r *olmdir.Reset) { r.OldIdentity = "" },
		func(r *olmdir.Reset) { r.OldIdentity = b64(lowOrder[0]) },
		func(r *olmdir.Reset) { r.OldSigning = b64(smallOrder[0]) },
		func(r *olmdir.Reset) { r.OldSigning = curve(1) },
		func(r *olmdir.Reset) { r.NewIdentity = b64(lowOrder[2]) },
		func(r *olmdir.Reset) { r.NewIdentity = r.OldIdentity },
		func(r *olmdir.Reset) { r.NewIdentity, r.OldIdentity = "", "" },
		func(r *olmdir.Reset) { r.NewSigning = b64(odd[3]) },
		func(r *olmdir.Reset) { r.NewSigning = r.OldSigning },
		func(r *olmdir.Reset) { r.NewSigning = "" },
		func(r *olmdir.Reset) { r.PublicationDigest = "" },
		func(r *olmdir.Reset) { r.PublicationDigest = strings.Repeat("CD", 32) },
		func(r *olmdir.Reset) { r.PublicationDigest = strings.Repeat("c", 63) },
		func(r *olmdir.Reset) { r.PublicationDigest = strings.Repeat("c", 65) },
		func(r *olmdir.Reset) { r.PublicationDigest = strings.Repeat("c", 64) + "\n" },
		func(r *olmdir.Reset) { r.PublicationDigest = server },
		func(r *olmdir.Reset) { r.Reason = "restored" },
		func(r *olmdir.Reset) { r.Reason = "" },
		func(r *olmdir.Reset) { r.Reason = "Lost" },
		func(r *olmdir.Reset) { r.Reason = "lost " },
		func(r *olmdir.Reset) { r.Reason = "stolen" },
	}
	for _, s := range texts {
		resetChanges = append(resetChanges, func(r *olmdir.Reset) { r.Principal = s }, func(r *olmdir.Reset) { r.Device = s },
			func(r *olmdir.Reset) { r.TransitionID = s })
	}
	for _, change := range resetChanges {
		r := baseReset
		change(&r)
		emit("ResetTranscript", reset(r))
		emit("ResetSign", reset(r), ints(noxa))
		r.Signature = make([]byte, 64)
		if signed, err := r.Sign(noxa); err == nil {
			r = signed
		}
		emit("ResetVerify", reset(r), ints(public), r.Server, r.Principal, r.Device, r.OldEpoch, r.OldIdentity, r.OldSigning)
	}
	r, err := baseReset.Sign(noxa)
	if err != nil {
		panic(err)
	}
	verifyReset := func(r olmdir.Reset, key []byte, server, principal, device string, epoch int64, identity, signing string) {
		emit("ResetVerify", reset(r), ints(key), server, principal, device, epoch, identity, signing)
	}
	verifyReset(r, public, "tls-sha256:"+hex64, principal, device, 3, r.OldIdentity, r.OldSigning)
	verifyReset(r, public, server, "eve", device, 3, r.OldIdentity, r.OldSigning)
	verifyReset(r, public, server, principal, "eve-phone", 3, r.OldIdentity, r.OldSigning)
	verifyReset(r, public, server, principal, device, 2, r.OldIdentity, r.OldSigning)
	verifyReset(r, public, server, principal, device, 4, r.OldIdentity, r.OldSigning)
	verifyReset(r, public, server, principal, device, 3, r.NewIdentity, r.OldSigning)
	verifyReset(r, public, server, principal, device, 3, r.OldIdentity, r.NewSigning)
	verifyReset(r, public, server, principal, device, 3, "", "")
	for _, key := range [][]byte{nil, {}, public[:31], append(append([]byte{}, public...), 0), seed('t')[32:], noxa} {
		verifyReset(r, key, server, principal, device, 3, r.OldIdentity, r.OldSigning)
	}
	for _, sig := range [][]byte{
		nil, {}, r.Signature[:63], append(append([]byte{}, r.Signature...), 0), flip(r.Signature, 0), flip(r.Signature, 63), plusOrder(r.Signature),
	} {
		changed := r
		changed.Signature = sig
		verifyReset(changed, public, server, principal, device, 3, r.OldIdentity, r.OldSigning)
	}
	for _, key := range append(append([][]byte{}, smallOrder...), odd...) {
		changed := r
		changed.Signature = zero
		verifyReset(changed, key, server, principal, device, 3, r.OldIdentity, r.OldSigning)
	}

	// VerifyResetChain: TestVerifyResetChain with fixed keys. pins are the
	// pins of epochs 1..n+1 and resets the n signed transitions.
	other := seed('o')
	build := func(n int) ([]olmdir.ResetPin, []olmdir.Reset) {
		pins := []olmdir.ResetPin{{Epoch: 1, Identity: curve(100), Signing: signing(100)}}
		var resets []olmdir.Reset
		for i := 0; i < n; i++ {
			cur := pins[i]
			next := olmdir.ResetPin{Epoch: cur.Epoch + 1, Identity: curve(byte(101 + i)), Signing: signing(byte(101 + i))}
			r, err := olmdir.Reset{
				Version: olmdir.ResetVersion, Server: server, Principal: principal, Device: device, TransitionID: "t" + string(rune('a'+i%26)),
				OldEpoch: cur.Epoch, OldIdentity: cur.Identity, OldSigning: cur.Signing, NewEpoch: next.Epoch, NewIdentity: next.Identity,
				NewSigning: next.Signing, Generation: 2, PublicationDigest: strings.Repeat("cd", 32), Reason: "lost",
			}.Sign(noxa)
			if err != nil {
				panic(err)
			}
			resets, pins = append(resets, r), append(pins, next)
		}
		return pins, resets
	}
	// paged is what reset_chain would serve from each pin on the way: the
	// transitions from that epoch on, at most size of them.
	paged := func(resets []olmdir.Reset, from olmdir.ResetPin, size int) []any {
		pages := []any{}
		for after := from.Epoch; ; {
			var out []olmdir.Reset
			for _, r := range resets {
				if r.OldEpoch >= after && len(out) < size {
					out = append(out, r)
				}
			}
			if len(out) == 0 {
				return pages
			}
			pages = append(pages, page(out...))
			after = out[len(out)-1].NewEpoch
		}
	}
	chain := func(from, to olmdir.ResetPin, key []byte, pages []any, fetchError string) {
		emit("VerifyResetChain", from, to, ints(key), server, principal, device, pages, fetchError)
	}
	pins, resets := build(40)
	chain(pins[0], pins[40], public, paged(resets, pins[0], 32), "")
	chain(pins[3], pins[4], public, paged(resets, pins[3], 32), "")
	chain(pins[0], pins[5], other[32:], paged(resets, pins[0], 32), "")
	chain(pins[0], pins[5], public, paged(append(append([]olmdir.Reset{}, resets[:2]...), resets[3:]...), pins[0], 32), "")
	chain(pins[0], olmdir.ResetPin{Epoch: 6, Identity: pins[1].Identity}, public, paged(resets[:8], pins[0], 32), "")
	chain(pins[0], olmdir.ResetPin{Epoch: 6, Identity: pins[5].Identity, Signing: pins[1].Signing}, public, paged(resets[:8], pins[0], 32), "")
	chain(pins[5], pins[5], public, paged(resets[:8], pins[5], 32), "")
	chain(pins[5], pins[2], public, paged(resets[:8], pins[5], 32), "")
	independent := pins[0]
	independent.Identity = curve(99)
	chain(independent, pins[3], public, paged(resets[:8], pins[0], 32), "")
	forged := append([]olmdir.Reset{}, resets[:8]...)
	forged[0], _ = forged[0].Sign(other)
	chain(pins[0], pins[3], public, paged(forged, pins[0], 32), "")
	moved := append([]olmdir.Reset{}, resets[:8]...)
	moved[1].Device = "eve-phone"
	moved[1], _ = moved[1].Sign(noxa)
	chain(pins[0], pins[3], public, paged(moved, pins[0], 32), "")
	fork := resets[1]
	fork.TransitionID, fork.NewIdentity = "fork", curve(98)
	fork, _ = fork.Sign(noxa)
	forked := append(append(append([]olmdir.Reset{}, resets[:2]...), fork), resets[2:8]...)
	chain(pins[0], pins[3], public, paged(forked, pins[0], 32), "")
	chain(pins[0], olmdir.ResetPin{Epoch: 3, Identity: curve(98), Signing: pins[2].Signing}, public, paged(forked, pins[0], 32), "")
	chain(pins[0], pins[3], public, paged(append(append(append([]olmdir.Reset{}, resets[:2]...), resets[1]), resets[2:8]...), pins[0], 32), "")

	// The same on a short chain: the target, the pages and the errors of
	// fetch.
	short := resets[:6]
	all := []any{page(short...)}
	chain(pins[0], pins[6], public, all, "")
	chain(pins[0], pins[1], public, all, "")
	chain(pins[2], pins[6], public, all, "")
	chain(pins[0], olmdir.ResetPin{Epoch: 6, Identity: pins[5].Identity}, public, all, "")
	chain(pins[0], olmdir.ResetPin{Epoch: 6, Identity: pins[5].Identity, Signing: pins[5].Signing}, public, all, "")
	chain(pins[0], olmdir.ResetPin{Epoch: 6, Identity: pins[5].Identity, Signing: pins[4].Signing}, public, all, "")
	chain(pins[0], olmdir.ResetPin{Epoch: 6}, public, all, "")
	chain(pins[0], olmdir.ResetPin{Epoch: 8, Identity: pins[6].Identity}, public, all, "")
	chain(pins[0], olmdir.ResetPin{Epoch: 8, Identity: pins[6].Identity}, public, all, "the directory is away")
	chain(pins[0], olmdir.ResetPin{Epoch: math.MaxInt64, Identity: pins[6].Identity}, public, all, "the directory is away")
	chain(olmdir.ResetPin{}, pins[6], public, all, "")
	chain(olmdir.ResetPin{Epoch: math.MinInt64}, pins[6], public, all, "")
	chain(olmdir.ResetPin{Epoch: 1, Identity: pins[0].Identity}, pins[6], public, all, "")
	chain(pins[0], olmdir.ResetPin{Epoch: 1, Identity: pins[0].Identity, Signing: pins[0].Signing}, public, all, "the directory is away")
	chain(pins[0], pins[6], nil, all, "")
	chain(pins[0], pins[6], public[:31], all, "")
	emit("VerifyResetChain", pins[0], pins[6], ints(public), "tls-sha256:"+hex64, principal, device, all, "")
	emit("VerifyResetChain", pins[0], pins[6], ints(public), server, "eve", device, all, "")
	emit("VerifyResetChain", pins[0], pins[6], ints(public), server, principal, "eve-phone", all, "")
	// No page, an empty page, and fetch failing at once or later.
	chain(pins[0], pins[6], public, nil, "")
	chain(pins[0], pins[6], public, []any{}, "")
	chain(pins[0], pins[6], public, []any{nil}, "")
	chain(pins[0], pins[6], public, []any{page()}, "the directory is away")
	chain(pins[0], pins[6], public, nil, "the directory is away")
	chain(pins[0], pins[6], public, []any{page(short[:2]...)}, "the directory is away")
	chain(pins[0], pins[6], public, []any{page(short[:2]...)}, "")
	chain(pins[0], pins[6], public, []any{page(short[:2]...), page(short[2:4]...), page(short[4:]...)}, "")
	chain(pins[0], pins[6], public, []any{page(short[:2]...), page(short[2:4]...), page(short[4:]...), page(short...)}, "never called")
	// Pages in any order, with transitions before and after the ones
	// needed, and a page that does not move on.
	chain(pins[0], pins[6], public, []any{page(short[5], short[3], short[4], short[0], short[2], short[1])}, "")
	chain(pins[2], pins[4], public, []any{page(short[5], short[3], short[4], short[0], short[2], short[1])}, "")
	chain(pins[0], pins[6], public, []any{page(short[1:]...), page(short...)}, "")
	chain(pins[0], pins[6], public, []any{page(short[:3]...), page(short[:3]...), page(short[3:]...)}, "")
	chain(pins[0], pins[6], public, []any{page(short[:3]...), page(short[4:]...), page(short[3:]...)}, "")
	chain(pins[0], pins[4], public, []any{page(short[0], short[2]), page(short[1], short[3])}, "")
	chain(pins[0], pins[4], public, []any{page(short[0], short[2]), page(short[1]), page(short[3])}, "")
	// A transition that is not reached is not looked at; one that is
	// reached must verify.
	bad := short[4]
	bad.Signature = flip(bad.Signature, 5)
	chain(pins[0], pins[4], public, []any{page(short[0], short[1], short[2], short[3], bad)}, "")
	chain(pins[0], pins[6], public, []any{page(short[0], short[1], short[2], short[3], bad, short[5])}, "")
	unsigned := short[2]
	unsigned.Signature = nil
	chain(pins[0], pins[6], public, []any{page(short[0], short[1], unsigned, short[3], short[4], short[5])}, "")
	// The same signature on two transitions of one epoch is not seen as a
	// fork: the later one is taken.
	copied := short[1]
	copied.TransitionID = "copied"
	chain(pins[0], pins[6], public, []any{page(short[0], short[1], copied, short[2], short[3], short[4], short[5])}, "")
	chain(pins[0], pins[6], public, []any{page(short[0], copied, short[1], short[2], short[3], short[4], short[5])}, "")
	// A nil and an empty signature are the same signature.
	empty := short[1]
	empty.Signature = []byte{}
	unsigned = short[1]
	unsigned.Signature = nil
	chain(pins[0], pins[6], public, []any{page(short[0], unsigned, empty, short[2], short[3], short[4], short[5])}, "")
	chain(pins[0], pins[6], public, []any{page(short[0], unsigned, empty, short[1], short[2], short[3], short[4], short[5])}, "")
	// A fork on a later page, and one beyond the target.
	chain(pins[0], pins[6], public, []any{page(short[0]), page(short[1], fork, short[2])}, "")
	chain(pins[0], pins[1], public, []any{page(short[0], short[1], fork)}, "")

	// One promotion takes at most 64 pages.
	pins, resets = build(65)
	single := func(resets []olmdir.Reset) []any {
		pages := []any{}
		for _, r := range resets {
			pages = append(pages, page(r))
		}
		return pages
	}
	chain(pins[0], pins[64], public, single(resets[:64]), "never called")
	chain(pins[0], pins[65], public, single(resets), "never called")
	chain(pins[0], pins[65], public, single(resets[:64]), "never called")
	chain(pins[1], pins[65], public, single(resets[1:]), "never called")
}
