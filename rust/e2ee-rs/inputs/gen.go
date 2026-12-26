//go:build ignore

// gen prints the hand-picked inputs for the e2ee port, one call per line.
// Keys come from fixed seeds and nonces are fixed, so the output is
// reproducible:
//
//	go run rust/e2ee-rs/inputs/gen.go > rust/e2ee-rs/inputs/own.jsonl
package main

import (
	"bytes"
	"crypto/ecdh"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math"
	"strings"

	"filippo.io/edwards25519"

	"noxa/internal/e2ee"
)

const prefix = "noxa-dm-key-v1:"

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
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(map[string]any{"fn": fn, "args": args}); err != nil {
		panic(err)
	}
	fmt.Print(buf.String())
}

func unhex(s string) []byte {
	b, err := hex.DecodeString(s)
	if err != nil {
		panic(err)
	}
	return b
}

// fixed makes crypto/rand yield b, so the Go functions that draw a nonce or
// a key give the same bytes on every run.
type fixed struct{ rest []byte }

func (r *fixed) Read(p []byte) (int, error) {
	n := copy(p, r.rest)
	r.rest = r.rest[n:]
	return n, nil
}

func seed(b byte) ed25519.PrivateKey { return ed25519.NewKeyFromSeed(bytes.Repeat([]byte{b}, 32)) }

// curve is the X25519 public key of a fixed private key.
func curve(b byte) []byte {
	key, err := ecdh.X25519().NewPrivateKey(bytes.Repeat([]byte{b}, 32))
	if err != nil {
		panic(err)
	}
	return key.PublicKey().Bytes()
}

// pair and bundle are KeyPair and PreKeyBundle as the adapter takes them.
func pair(private, public []byte) map[string]any {
	return map[string]any{"Private": ints(private), "Public": ints(public)}
}

func bundle(b e2ee.PreKeyBundle) map[string]any {
	return map[string]any{
		"IdentityDH": ints(b.IdentityDH), "SigningPublic": ints(b.SigningPublic), "SignedPreKeyID": b.SignedPreKeyID,
		"SignedPreKey": ints(b.SignedPreKey), "Signature": ints(b.Signature), "OneTimePreKeyID": b.OneTimePreKeyID,
		"OneTimePreKey": ints(b.OneTimePreKey),
	}
}

// record is KeyRecord as the adapter takes it.
func record(r e2ee.KeyRecord) map[string]any {
	return map[string]any{
		"uid": r.UniqueID, "signing_key": ints(r.SigningKey), "encryption_key": ints(r.EncryptionKey),
		"signature": ints(r.Signature),
	}
}

// payload is what a key record signs (keyRecordPayload of the package).
func payload(r e2ee.KeyRecord) []byte {
	b, _ := json.Marshal(struct {
		UID                       string
		SigningKey, EncryptionKey []byte
	}{r.UniqueID, r.SigningKey, r.EncryptionKey})
	return append([]byte("noxa/dm-identity/v1\x00"), b...)
}

// signed is a key record with a signature of private over it, whatever the
// record holds.
func signed(uid string, encryption []byte, private ed25519.PrivateKey) e2ee.KeyRecord {
	r := e2ee.KeyRecord{UniqueID: uid, SigningKey: append([]byte{}, private[32:]...), EncryptionKey: encryption}
	r.Signature = ed25519.Sign(private, payload(r))
	return r
}

func encodeJSON(raw []byte) string { return prefix + base64.StdEncoding.EncodeToString(raw) }

func encode(r e2ee.KeyRecord) string {
	raw, _ := json.Marshal(r)
	return encodeJSON(raw)
}

// mixed is private with t added to its public half: a key of mixed order.
// Go signs with the two halves as they are.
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

// leftOver is the base64 of 32 bytes with a bit set that belongs to no
// byte: the last character before the padding holds four bits of them.
func leftOver(text string) string {
	const alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
	at := len(text) - 2
	return text[:at] + string(alphabet[strings.IndexByte(alphabet, text[at])|1]) + text[at+1:]
}

// numbers is b as a JSON list of numbers.
func numbers(b []byte) []byte {
	out, _ := json.Marshal(ints(b))
	return out
}

func flip(b []byte, at int) []byte {
	out := append([]byte{}, b...)
	out[at] ^= 1
	return out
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
	// X25519 points of low order, and each with the unused top bit set.
	lowOrder := [][]byte{
		make([]byte, 32), append([]byte{1}, make([]byte, 31)...),
		unhex("e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800"),
		unhex("5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157"),
		append(append([]byte{0xec}, ff[:30]...), 0x7f), append(append([]byte{0xed}, ff[:30]...), 0x7f),
		append(append([]byte{0xee}, ff[:30]...), 0x7f),
	}
	for _, p := range lowOrder[:7] {
		lowOrder = append(lowOrder, append(append([]byte{}, p[:31]...), p[31]|0x80))
	}

	emit("FileChunkCiphertextOverhead")

	// NewPreKeyBundle and VerifyPreKeyBundle: TestSignedPreKeyTamperRejected
	// with fixed keys, then every field changed.
	identity, prekey, oneTime := curve(1), curve(2), curve(3)
	signing := seed('s')
	newBundle := func(signing []byte, signedID uint32, signedPreKey []byte, oneTimeID uint32) {
		emit("NewPreKeyBundle", pair(bytes.Repeat([]byte{1}, 32), identity), ints(signing), signedID,
			pair(bytes.Repeat([]byte{2}, 32), signedPreKey), oneTimeID, pair(bytes.Repeat([]byte{3}, 32), oneTime))
	}
	newBundle(signing, 1, prekey, 2)
	newBundle(signing, 0, prekey, 0)
	newBundle(signing, math.MaxUint32, prekey, math.MaxUint32)
	newBundle(seed('t'), 7, prekey, 8)
	for _, public := range [][]byte{nil, {}, prekey[:31], append(append([]byte{}, prekey...), 9), lowOrder[0], bytes.Repeat([]byte{0xff}, 100)} {
		newBundle(signing, 1, public, 2)
	}
	emit("NewPreKeyBundle", pair(nil, nil), ints(signing), 1, pair(nil, prekey), 2, pair(nil, nil))
	emit("NewPreKeyBundle", pair([]byte{}, []byte{}), ints(signing), 1, pair([]byte{}, []byte{}), 2, pair([]byte{}, []byte{}))
	emit("NewPreKeyBundle", pair(identity, []byte{1, 2, 3}), ints(signing), 1, pair(prekey, prekey), 2, pair(nil, bytes.Repeat([]byte{4}, 70)))
	// A private key whose halves do not belong together: Go signs with the
	// seed and hashes the public half as it is. Halves of two keys, a key of
	// mixed order, and public halves of small order or not canonical. A
	// public half that is no curve point is the known difference from Go
	// and is a test of the product crate.
	swapped := append(append(ed25519.PrivateKey{}, signing[:32]...), seed('t')[32:]...)
	halves := []ed25519.PrivateKey{swapped}
	for _, t := range smallOrder[1:] {
		halves = append(halves, mixed(signing, t))
	}
	for _, public := range append(append([][]byte{}, smallOrder...), odd[:3]...) {
		halves = append(halves, append(append(ed25519.PrivateKey{}, signing[:32]...), public...))
	}
	for _, private := range halves {
		newBundle(private, 1, prekey, 2)
	}

	good := e2ee.NewPreKeyBundle(e2ee.KeyPair{Public: identity}, signing, 1, e2ee.KeyPair{Public: prekey}, 2, e2ee.KeyPair{Public: oneTime})
	verify := func(change func(*e2ee.PreKeyBundle)) {
		b := good
		if change != nil {
			change(&b)
		}
		emit("VerifyPreKeyBundle", bundle(b))
	}
	verify(nil)
	emit("VerifyPreKeyBundle", bundle(e2ee.PreKeyBundle{}))
	verify(func(b *e2ee.PreKeyBundle) { b.OneTimePreKey = []byte{} })
	for _, empty := range [][]byte{nil, {}} {
		verify(func(b *e2ee.PreKeyBundle) { b.IdentityDH = empty })
		verify(func(b *e2ee.PreKeyBundle) { b.SignedPreKey = empty })
		verify(func(b *e2ee.PreKeyBundle) { b.SigningPublic = empty })
		verify(func(b *e2ee.PreKeyBundle) { b.Signature = empty })
	}
	verify(func(b *e2ee.PreKeyBundle) { b.SignedPreKey = flip(b.SignedPreKey, 0) })
	verify(func(b *e2ee.PreKeyBundle) { b.SignedPreKeyID = 2 })
	verify(func(b *e2ee.PreKeyBundle) { b.OneTimePreKeyID, b.OneTimePreKey = 99, nil })
	verify(func(b *e2ee.PreKeyBundle) { b.OneTimePreKey = lowOrder[0] })
	verify(func(b *e2ee.PreKeyBundle) { b.IdentityDH = curve(9) })
	verify(func(b *e2ee.PreKeyBundle) { b.SigningPublic = seed('t')[32:] })
	for at := range []int{0, 31, 32, 63} {
		verify(func(b *e2ee.PreKeyBundle) { b.Signature = flip(b.Signature, []int{0, 31, 32, 63}[at]) })
	}
	verify(func(b *e2ee.PreKeyBundle) { b.Signature = plusOrder(b.Signature) })
	verify(func(b *e2ee.PreKeyBundle) { b.Signature = make([]byte, 64) })
	for _, short := range [][]byte{nil, good.Signature[:63], append(append([]byte{}, good.Signature...), 0)} {
		verify(func(b *e2ee.PreKeyBundle) { b.Signature = short })
	}
	for _, key := range [][]byte{nil, good.IdentityDH[:31], append(append([]byte{}, good.IdentityDH...), 0)} {
		verify(func(b *e2ee.PreKeyBundle) { b.IdentityDH = key })
		verify(func(b *e2ee.PreKeyBundle) { b.SigningPublic = key })
	}
	for _, key := range [][]byte{nil, prekey[:31], append(append([]byte{}, prekey...), 0)} {
		b := e2ee.NewPreKeyBundle(e2ee.KeyPair{Public: identity}, signing, 1, e2ee.KeyPair{Public: key}, 2, e2ee.KeyPair{})
		emit("VerifyPreKeyBundle", bundle(b))
	}
	for _, low := range lowOrder {
		verify(func(b *e2ee.PreKeyBundle) { b.IdentityDH = low })
		b := e2ee.NewPreKeyBundle(e2ee.KeyPair{Public: identity}, signing, 1, e2ee.KeyPair{Public: low}, 2, e2ee.KeyPair{})
		emit("VerifyPreKeyBundle", bundle(b))
	}
	// Signing keys of small order with the signature that the identity
	// satisfies (R = identity, S = 0), keys that are not canonical or no
	// point, and what Go signed with halves that do not belong together: a
	// key of mixed order verifies for some messages only.
	zero := append(append([]byte{}, smallOrder[0]...), make([]byte, 32)...)
	for _, key := range append(append([][]byte{}, smallOrder...), odd...) {
		verify(func(b *e2ee.PreKeyBundle) { b.SigningPublic, b.Signature = key, zero })
		verify(func(b *e2ee.PreKeyBundle) { b.SigningPublic = key })
	}
	for _, private := range halves {
		for id := uint32(0); id < 4; id++ {
			b := e2ee.NewPreKeyBundle(e2ee.KeyPair{Public: identity}, private, id, e2ee.KeyPair{Public: prekey}, 2, e2ee.KeyPair{})
			emit("VerifyPreKeyBundle", bundle(b))
		}
	}

	// DeriveMessageKey: roots and names of every kind, the limits of the
	// number, and labels that would collide without the fixed-width number.
	for _, c := range []struct {
		root   []byte
		id     string
		number uint64
	}{
		{nil, "", 0}, {[]byte{}, "", 1}, {[]byte("shared secret"), "chat", 0xff}, {[]byte("shared secret"), "chat", 0xfe},
		{make([]byte, 32), "file:file-a", 3}, {bytes.Repeat([]byte{0xab}, 64), "dm", 1 << 32}, {bytes.Repeat([]byte{0xab}, 65), "dm", 1<<53 + 1},
		{bytes.Repeat([]byte{1}, 200), "dm", math.MaxUint64}, {[]byte{0}, "a", math.MaxUint64 - 1}, {[]byte{1}, "a\x00b", 7},
		{[]byte{1}, "ünï\u2028 😀", 7}, {[]byte{1}, "a", 0x6200000000000000}, {[]byte{1}, "ab", 0}, {[]byte{1}, strings.Repeat("x", 300), 9},
	} {
		emit("DeriveMessageKey", ints(c.root), c.id, c.number)
	}

	// EncryptFileChunk: the nonce is the 12 bytes crypto/rand yields; fewer
	// is the error of the reader. Plain texts around the AES block size.
	nonce := unhex("a0a1a2a3a4a5a6a7a8a9aaab")
	master := make([]byte, 32)
	text := make([]byte, 255)
	for i := range text {
		text[i] = byte(i)
	}
	emit("EncryptFileChunk", ints(nonce), ints(master), "file-a", 3, ints([]byte("payload")))
	for _, n := range []int{0, 1, 15, 16, 17, 31, 32, 33, 255} {
		emit("EncryptFileChunk", ints(nonce), ints(bytes.Repeat([]byte{9}, 32)), "f", uint64(n), ints(text[:n]))
	}
	for _, c := range []struct {
		random, master []byte
		id             string
		index          uint64
	}{
		{make([]byte, 12), master, "", 0}, {bytes.Repeat([]byte{0xff}, 12), nil, "", math.MaxUint64}, {nonce, []byte{1}, "ünï\x00 😀", 1 << 40},
		{nonce, bytes.Repeat([]byte{2}, 100), strings.Repeat("id", 100), 1}, {append(append([]byte{}, nonce...), 1, 2), master, "file-a", 3},
		{nil, master, "file-a", 3}, {nonce[:1], master, "file-a", 3}, {nonce[:11], master, "file-a", 3},
	} {
		emit("EncryptFileChunk", ints(c.random), ints(c.master), c.id, c.index, ints([]byte("payload")))
	}

	// A nil slice and an empty one, for every slice.
	for _, empty := range [][]byte{nil, {}} {
		emit("EncryptFileChunk", ints(nonce), ints(master), "file-a", 3, ints(empty))
		emit("EncryptFileChunk", ints(nonce), ints(empty), "file-a", 3, ints([]byte("payload")))
		emit("EncryptFileChunk", ints(empty), ints(master), "file-a", 3, ints([]byte("payload")))
		emit("DecryptFileChunk", ints(empty), "file-a", 3, ints(empty))
		emit("DecryptFileChunk", ints(master), "file-a", 3, ints(empty))
		emit("SignKeyRecord", "account-alias", ints(make([]byte, 32)), ints(empty))
	}

	// DecryptFileChunk: chunks Go made, opened as they are, under another
	// key, file or index, changed in every part, cut and extended.
	seal := func(master []byte, id string, index uint64, plain []byte) []byte {
		rand.Reader = &fixed{rest: nonce}
		blob, err := e2ee.EncryptFileChunk(master, id, index, plain)
		if err != nil {
			panic(err)
		}
		return blob
	}
	open := func(master []byte, id string, index uint64, blob []byte) {
		emit("DecryptFileChunk", ints(master), id, index, ints(blob))
	}
	blob := seal(master, "file-a", 3, []byte("payload"))
	open(master, "file-a", 3, blob)
	open(master, "file-a", 4, blob)
	open(master, "file-b", 3, blob)
	open(master, "file-", 3, blob)
	open(master, "", 3, blob)
	open(bytes.Repeat([]byte{1}, 32), "file-a", 3, blob)
	open(nil, "file-a", 3, blob)
	for _, at := range []int{0, 11, 12, 18, 19, len(blob) - 1} {
		open(master, "file-a", 3, flip(blob, at))
	}
	for _, n := range []int{0, 1, 12, 27, 28, len(blob) - 1} {
		open(master, "file-a", 3, blob[:n])
	}
	open(master, "file-a", 3, append(append([]byte{}, blob...), 0))
	open(master, "file-a", 3, make([]byte, 28))
	open(master, "file-a", 3, make([]byte, 60))
	empty := seal(master, "file-a", 3, nil)
	open(master, "file-a", 3, empty)
	open(master, "file-a", 3, empty[:27])
	for _, n := range []int{1, 16, 17, 255} {
		open([]byte("k"), "ünï 😀", math.MaxUint64, seal([]byte("k"), "ünï 😀", math.MaxUint64, text[:n]))
	}
	// A chunk under a name whose bytes run into the index of another.
	open(master, "a", 0x6200000000000000, seal(master, "ab", 0, []byte("x")))

	for _, c := range [][2][]byte{
		{nil, nil}, {{}, nil}, {{1}, nil}, {nil, {1}}, {{1}, {1}}, {{1}, {2}}, {{1, 2}, {1}}, {{1}, {1, 2}},
		{identity, identity}, {identity, flip(identity, 0)}, {identity, flip(identity, 31)}, {identity, identity[:31]},
		{identity, prekey}, {make([]byte, 32), make([]byte, 33)},
	} {
		emit("EqualFingerprint", ints(c[0]), ints(c[1]))
	}

	// SignKeyRecord: TestSignedDMIdentityBinding with fixed keys, private
	// keys of every wrong length, and unique ids of every kind. Go's JSON
	// writes <, >, & and the line separators as escapes, which is what gets
	// signed.
	enc := [32]byte(curve(5))
	sign := func(uid string, encryption [32]byte, private []byte) {
		emit("SignKeyRecord", uid, ints(encryption[:]), ints(private))
	}
	sign("account-alias", enc, signing)
	sign("account-alias", [32]byte{}, signing)
	sign("account-alias", [32]byte{9}, signing)
	for _, low := range lowOrder {
		sign("account-alias", [32]byte(low), signing)
	}
	for _, private := range [][]byte{nil, signing[:32], signing[:63], append(append([]byte{}, signing...), 0), make([]byte, 64)} {
		sign("account-alias", enc, private)
	}
	uids := []string{
		"", "a", strings.Repeat("a", 256), strings.Repeat("a", 257), strings.Repeat("é", 128), strings.Repeat("é", 129),
		"a\x00b", "<script>&amp;</script>", "line\u2028sep\u2029", "quote\"back\\slash/", "\b\f\n\r\t\x01\x1f\x7f", "ünï 😀 \u00a0\ufeff",
		"\ufffd", " padded ", "UID", "null", strings.Repeat("<", 256), strings.Repeat("\x01", 256),
		// Every character Go's JSON writes in a way of its own, in one id.
		"\b\f\x7f\u2028\u2029<>&\"\\\ufffd",
	}
	// The longest and the first too long record: 2048 bytes of text.
	for n := 1; n <= 256; n++ {
		long := strings.Repeat("<", n)
		if len(encode(signed(long, enc[:], signing))) > 2048 {
			uids = append(uids, strings.Repeat("<", n-1), long)
			break
		}
	}
	for _, uid := range uids {
		sign(uid, enc, signing)
	}
	for _, private := range halves {
		for _, uid := range []string{"mixed-0", "mixed-1", "mixed-2", "mixed-3"} {
			sign(uid, enc, private)
		}
	}
	for _, public := range odd[3:] {
		sign("account-alias", enc, append(append([]byte{}, signing[:32]...), public...))
	}

	// ParseKeyRecord and DecodeKeyRecord: the record Go signs, for another
	// account, without a signature, changed, and written in other ways.
	valid, err := e2ee.SignKeyRecord("account-alias", enc, signing)
	if err != nil {
		panic(err)
	}
	parse := func(encoded, uid string) {
		emit("ParseKeyRecord", encoded, uid)
		emit("DecodeKeyRecord", encoded)
	}
	parse(valid, "account-alias")
	// A record for each of the unique ids above, signed over what Go's JSON
	// writes for it, and the same record written with the escapes of
	// another JSON writer (\u0008 for \b, \u000c for \f, \u007f, < as it
	// is).
	for _, uid := range uids {
		raw, _ := json.Marshal(signed(uid, enc[:], signing))
		parse(encodeJSON(raw), uid)
		other := strings.NewReplacer(`\b`, `\u0008`, `\f`, `\u000c`, "\x7f", `\u007f`, `\u003c`, "<")
		if rewritten := other.Replace(string(raw)); rewritten != string(raw) {
			parse(encodeJSON([]byte(rewritten)), uid)
		}
	}
	parse(valid, "other-account")
	parse(valid, "")
	parse(valid, "account-alias ")
	parse(base64.StdEncoding.EncodeToString(enc[:]), "account-alias")
	base, _ := e2ee.DecodeKeyRecord(valid)
	for _, mutate := range []func(*e2ee.KeyRecord){
		func(r *e2ee.KeyRecord) { r.UniqueID = "other-account" },
		func(r *e2ee.KeyRecord) { r.SigningKey = flip(r.SigningKey, 0) },
		func(r *e2ee.KeyRecord) { r.EncryptionKey = flip(r.EncryptionKey, 0) },
		func(r *e2ee.KeyRecord) { r.Signature = flip(r.Signature, 0) },
		func(r *e2ee.KeyRecord) { r.Signature = flip(r.Signature, 63) },
		func(r *e2ee.KeyRecord) { r.Signature = plusOrder(r.Signature) },
		func(r *e2ee.KeyRecord) { r.Signature = r.Signature[:63] },
		func(r *e2ee.KeyRecord) { r.Signature = append(append([]byte{}, r.Signature...), 0) },
		func(r *e2ee.KeyRecord) { r.Signature = nil },
		func(r *e2ee.KeyRecord) { r.Signature = []byte{} },
		func(r *e2ee.KeyRecord) { r.SigningKey = r.SigningKey[:31] },
		func(r *e2ee.KeyRecord) { r.SigningKey = nil },
		func(r *e2ee.KeyRecord) { r.EncryptionKey = r.EncryptionKey[:31] },
		func(r *e2ee.KeyRecord) { r.EncryptionKey = nil },
		func(r *e2ee.KeyRecord) { r.SigningKey = seed('t')[32:] },
	} {
		r := base
		mutate(&r)
		parse(encode(r), r.UniqueID)
	}
	parse(strings.Replace(valid, ":", ":\n", 1), "account-alias")
	// Forged signature with the Ed25519 identity point (order 1), and the
	// other signing keys Go must refuse although the signature holds.
	for _, key := range append(append([][]byte{}, smallOrder...), odd...) {
		parse(encode(e2ee.KeyRecord{UniqueID: "account-alias", SigningKey: key, EncryptionKey: enc[:], Signature: zero}), "account-alias")
	}
	// Records with a true signature that the other checks refuse or take.
	for _, uid := range uids {
		parse(encode(signed(uid, enc[:], signing)), uid)
	}
	for _, low := range lowOrder {
		parse(encode(signed("account-alias", low, signing)), "account-alias")
	}
	parse(encode(signed("account-alias", enc[:31], signing)), "account-alias")
	for _, private := range halves {
		for _, uid := range []string{"mixed-0", "mixed-1", "mixed-2", "mixed-3"} {
			parse(encode(signed(uid, enc[:], private)), uid)
		}
	}
	// The same record in text Go does not write: another prefix, base64 or
	// JSON that is not the canonical one.
	body := strings.TrimPrefix(valid, prefix)
	raw, _ := base64.StdEncoding.DecodeString(body)
	text64 := func(b []byte) string { return base64.StdEncoding.EncodeToString(b) }
	for _, encoded := range []string{
		"", prefix, body, "NOXA-DM-KEY-V1:" + body, " " + valid, valid + " ", valid + "\n", valid + "=", prefix + strings.TrimRight(body, "="),
		prefix + body[:20] + "\r\n" + body[20:], prefix + base64.URLEncoding.EncodeToString(raw), prefix + "!!!!", prefix + "bnVsbA==",
		prefix + prefix + body, prefix + text64([]byte("{}")), prefix + text64([]byte("[]")), prefix + text64([]byte(`"x"`)),
		prefix + text64(nil), prefix + text64(append([]byte(" "), raw...)), prefix + text64(append(append([]byte{}, raw...), '\n')),
		prefix + text64(append(append([]byte{}, raw...), raw...)), prefix + text64(raw[:len(raw)-1]),
		prefix + text64(bytes.Replace(raw, []byte(`"uid"`), []byte(`"UID"`), 1)),
		prefix + text64(bytes.Replace(raw, []byte(`"uid":`), []byte(`"uid" :`), 1)),
		prefix + text64(bytes.Replace(raw, []byte(`account-alias`), []byte(`\u0061ccount-alias`), 1)),
		prefix + text64(bytes.Replace(raw, []byte(`account-alias`), []byte(`account\/alias`), 1)),
		prefix + text64(bytes.Replace(raw, []byte(`{`), []byte(`{"extra":1,`), 1)),
		prefix + text64(bytes.Replace(raw, []byte(`}`), []byte(`,"extra":1}`), 1)),
		prefix + text64(bytes.Replace(raw, []byte(`{`), []byte(`{"uid":"x",`), 1)),
		prefix + text64(bytes.Replace(raw, []byte(`}`), []byte(`,"uid":"account-alias"}`), 1)),
		prefix + text64(bytes.Replace(raw, []byte(`"account-alias"`), []byte(`7`), 1)),
		prefix + text64(bytes.Replace(raw, []byte(`"account-alias"`), []byte(`null`), 1)),
		prefix + text64(bytes.Replace(raw, []byte(`"account-alias"`), []byte(`"\ud800"`), 1)),
		prefix + text64(bytes.Replace(raw, []byte(`account-alias`), []byte("account\xffalias"), 1)),
		prefix + text64(bytes.Replace(raw, []byte(`=="}`), []byte(`==\n"}`), 1)),
		// What encoding/json also reads into a byte slice: \r in the
		// base64, bits left over in its last character, a list of numbers.
		prefix + text64(bytes.Replace(raw, []byte(`=="}`), []byte(`==\r"}`), 1)),
		prefix + text64(bytes.Replace(raw, []byte(text64(base.SigningKey)), []byte(leftOver(text64(base.SigningKey))), 1)),
		prefix + text64(bytes.Replace(raw, []byte(`"`+text64(base.Signature)+`"`), numbers(base.Signature), 1)),
	} {
		parse(encoded, "account-alias")
	}
	// A unique id that needs an escape, written raw: the signature holds
	// for Go's form only.
	angle := signed("<a>", enc[:], signing)
	rawAngle, _ := json.Marshal(angle)
	parse(encodeJSON(rawAngle), "<a>")
	parse(encodeJSON(bytes.Replace(rawAngle, []byte(`\u003ca\u003e`), []byte(`<a>`), 1)), "<a>")
	parse(encodeJSON(bytes.Replace(rawAngle, []byte(`\u003ca\u003e`), []byte(`\u003Ca\u003E`), 1)), "<a>")

	// The methods of KeyRecord on records of every shape.
	for _, r := range []e2ee.KeyRecord{
		base, {}, {UniqueID: "x", SigningKey: []byte{}, EncryptionKey: []byte{}}, {SigningKey: []byte{1, 2, 3}, EncryptionKey: []byte{1, 2, 3, 4, 5}},
		{SigningKey: bytes.Repeat([]byte{7}, 40), EncryptionKey: text[:40]}, {EncryptionKey: text[:32]}, {EncryptionKey: text[:31]},
	} {
		emit("KeyRecordPublicKey", record(r))
		emit("KeyRecordFingerprint", record(r))
	}

	// FingerprintCertifiesUID: TestFingerprintCertifiesUIDMatchesKeyLogin
	// with the unique id computed as the server does.
	sum := sha256.Sum256(signing[32:])
	fingerprint := hex.EncodeToString(sum[:])
	inner := base64.StdEncoding.EncodeToString(sum[:])
	uid := base64.StdEncoding.EncodeToString([]byte(inner))
	otherSum := sha256.Sum256(seed('t')[32:])
	for _, c := range [][2]string{
		{fingerprint, uid}, {strings.ToUpper(fingerprint), uid}, {hex.EncodeToString(otherSum[:]), uid}, {"zz", uid},
		{fingerprint, "password-account"}, {fingerprint, inner}, {fingerprint, ""}, {"", ""}, {"", uid}, {fingerprint[:63], uid},
		{fingerprint[:62], uid}, {fingerprint + "00", uid}, {fingerprint + "0", uid}, {" " + fingerprint, uid}, {fingerprint + "\n", uid},
		{"0x" + fingerprint[2:], uid}, {fingerprint[:62] + "zz", uid}, {fingerprint[:62] + "é", uid}, {fingerprint, uid + "="},
		{fingerprint, strings.TrimRight(uid, "=")}, {fingerprint, base64.URLEncoding.EncodeToString([]byte(inner))},
		{strings.Repeat("0", 64), base64.StdEncoding.EncodeToString([]byte(base64.StdEncoding.EncodeToString(make([]byte, 32))))},
	} {
		emit("FingerprintCertifiesUID", c[0], c[1])
	}
}
