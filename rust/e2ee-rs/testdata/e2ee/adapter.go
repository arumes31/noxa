// Package e2ee is the rust-anything adapter for internal/e2ee. The bridge
// cannot carry a type of another package or a method, so keys cross as
// bytes, the methods of KeyRecord are functions, and the bytes crypto/rand
// yields are a parameter. It converts types and does nothing else.
//
// GenerateX25519 is not here. crypto/ecdh ignores the reader it is given
// (Go 1.26 and later, unless GODEBUG=cryptocustomrand=1), so its key cannot
// be made a parameter and its error cannot be reached; rust/BRIDGE.md says
// how it is checked.
package e2ee

import (
	"crypto/ed25519"
	"crypto/rand"
	"io"
	"sync"

	"noxa/internal/e2ee"
)

// fixedRandom yields the given bytes and then fails as an empty reader
// does, so a recorded case does not depend on the machine's random numbers.
type fixedRandom struct{ rest []byte }

func (r *fixedRandom) Read(p []byte) (int, error) {
	if len(r.rest) == 0 {
		return 0, io.EOF
	}
	n := copy(p, r.rest)
	r.rest = r.rest[n:]
	return n, nil
}

var randomMu sync.Mutex

// withRandom runs f while crypto/rand reads from random.
func withRandom(random []byte, f func()) {
	randomMu.Lock()
	defer randomMu.Unlock()
	defer func(old io.Reader) { rand.Reader = old }(rand.Reader)
	rand.Reader = &fixedRandom{rest: random}
	f()
}

// FileChunkCiphertextOverhead is e2ee.FileChunkCiphertextOverhead.
func FileChunkCiphertextOverhead() int {
	return e2ee.FileChunkCiphertextOverhead()
}

// KeyPair is e2ee.KeyPair.
type KeyPair struct {
	Private []byte
	Public  []byte
}

// PreKeyBundle is e2ee.PreKeyBundle.
type PreKeyBundle struct {
	IdentityDH      []byte
	SigningPublic   []byte
	SignedPreKeyID  uint32
	SignedPreKey    []byte
	Signature       []byte
	OneTimePreKeyID uint32
	OneTimePreKey   []byte
}

// NewPreKeyBundle is e2ee.NewPreKeyBundle. signingPrivate is the 64 bytes of
// an ed25519.PrivateKey.
func NewPreKeyBundle(identityDH KeyPair, signingPrivate []byte, signedID uint32, signedPreKey KeyPair, oneTimeID uint32, oneTimePreKey KeyPair) PreKeyBundle {
	return PreKeyBundle(e2ee.NewPreKeyBundle(e2ee.KeyPair(identityDH), ed25519.PrivateKey(signingPrivate), signedID, e2ee.KeyPair(signedPreKey), oneTimeID, e2ee.KeyPair(oneTimePreKey)))
}

// VerifyPreKeyBundle is e2ee.VerifyPreKeyBundle.
func VerifyPreKeyBundle(bundle PreKeyBundle) bool {
	return e2ee.VerifyPreKeyBundle(e2ee.PreKeyBundle(bundle))
}

// DeriveMessageKey is e2ee.DeriveMessageKey.
func DeriveMessageKey(root []byte, conversationID string, number uint64) []byte {
	return e2ee.DeriveMessageKey(root, conversationID, number)
}

// EncryptFileChunk is e2ee.EncryptFileChunk. random is what crypto/rand
// yields for the nonce.
func EncryptFileChunk(random, master []byte, fileID string, index uint64, plain []byte) (blob []byte, err error) {
	withRandom(random, func() {
		blob, err = e2ee.EncryptFileChunk(master, fileID, index, plain)
	})
	return blob, err
}

// DecryptFileChunk is e2ee.DecryptFileChunk.
func DecryptFileChunk(master []byte, fileID string, index uint64, blob []byte) ([]byte, error) {
	return e2ee.DecryptFileChunk(master, fileID, index, blob)
}

// EqualFingerprint is e2ee.EqualFingerprint.
func EqualFingerprint(a, b []byte) bool {
	return e2ee.EqualFingerprint(a, b)
}

// KeyRecord is e2ee.KeyRecord.
type KeyRecord struct {
	UniqueID      string `json:"uid"`
	SigningKey    []byte `json:"signing_key"`
	EncryptionKey []byte `json:"encryption_key"`
	Signature     []byte `json:"signature"`
}

// SignKeyRecord is e2ee.SignKeyRecord. private is the bytes of an
// ed25519.PrivateKey.
func SignKeyRecord(uid string, encryption [32]byte, private []byte) (string, error) {
	return e2ee.SignKeyRecord(uid, encryption, ed25519.PrivateKey(private))
}

// ParseKeyRecord is e2ee.ParseKeyRecord.
func ParseKeyRecord(encoded, uid string) (KeyRecord, error) {
	r, err := e2ee.ParseKeyRecord(encoded, uid)
	return KeyRecord(r), err
}

// DecodeKeyRecord is e2ee.DecodeKeyRecord.
func DecodeKeyRecord(encoded string) (KeyRecord, error) {
	r, err := e2ee.DecodeKeyRecord(encoded)
	return KeyRecord(r), err
}

// KeyRecordPublicKey is the method PublicKey of e2ee.KeyRecord.
func KeyRecordPublicKey(r KeyRecord) [32]byte {
	return e2ee.KeyRecord(r).PublicKey()
}

// KeyRecordFingerprint is the method Fingerprint of e2ee.KeyRecord.
func KeyRecordFingerprint(r KeyRecord) string {
	return e2ee.KeyRecord(r).Fingerprint()
}

// FingerprintCertifiesUID is e2ee.FingerprintCertifiesUID.
func FingerprintCertifiesUID(fingerprint, uid string) bool {
	return e2ee.FingerprintCertifiesUID(fingerprint, uid)
}
