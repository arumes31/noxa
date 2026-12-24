package e2ee

import (
	"bytes"
	"crypto/ed25519"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"strings"
	"unicode/utf8"

	"filippo.io/edwards25519"
	"golang.org/x/crypto/curve25519"
)

const keyRecordPrefix = "noxa-dm-key-v1:"

var ErrKeyRecord = errors.New("a valid signed encryption identity is required; update the peer client")

// KeyRecord binds an account UID and its encryption key to an Ed25519 identity.
// Account aliases are authenticated by the server on publication; peers retain
// the signing identity on first contact and require confirmation for changes.
type KeyRecord struct {
	UniqueID      string `json:"uid"`
	SigningKey    []byte `json:"signing_key"`
	EncryptionKey []byte `json:"encryption_key"`
	Signature     []byte `json:"signature"`
}

func keyRecordPayload(r KeyRecord) []byte {
	// JSON has unambiguous string and byte-string boundaries. The domain is
	// distinct from authentication challenges and signed prekey bundles.
	b, _ := json.Marshal(struct {
		UID                       string
		SigningKey, EncryptionKey []byte
	}{r.UniqueID, r.SigningKey, r.EncryptionKey})
	return append([]byte("noxa/dm-identity/v1\x00"), b...)
}
func SignKeyRecord(uid string, encryption [32]byte, private ed25519.PrivateKey) (string, error) {
	if len(private) != ed25519.PrivateKeySize {
		return "", ErrKeyRecord
	}
	r := KeyRecord{UniqueID: uid, SigningKey: append([]byte(nil), private.Public().(ed25519.PublicKey)...), EncryptionKey: encryption[:]}
	r.Signature = ed25519.Sign(private, keyRecordPayload(r))
	b, _ := json.Marshal(r)
	encoded := keyRecordPrefix + base64.StdEncoding.EncodeToString(b)
	if _, err := ParseKeyRecord(encoded, uid); err != nil {
		return "", err
	}
	return encoded, nil
}
func ParseKeyRecord(encoded, uid string) (KeyRecord, error) {
	r, err := DecodeKeyRecord(encoded)
	if err != nil || r.UniqueID != uid {
		return KeyRecord{}, ErrKeyRecord
	}
	return r, nil
}
func DecodeKeyRecord(encoded string) (KeyRecord, error) {
	var r KeyRecord
	if len(encoded) > 2048 || !strings.HasPrefix(encoded, keyRecordPrefix) {
		return r, ErrKeyRecord
	}
	b, err := base64.StdEncoding.Strict().DecodeString(strings.TrimPrefix(encoded, keyRecordPrefix))
	if err != nil || json.Unmarshal(b, &r) != nil {
		return KeyRecord{}, ErrKeyRecord
	}
	canonical, _ := json.Marshal(r)
	if !bytes.Equal(canonical, b) || keyRecordPrefix+base64.StdEncoding.EncodeToString(b) != encoded || r.UniqueID == "" || len(r.UniqueID) > 256 || !utf8.ValidString(r.UniqueID) || strings.ContainsRune(r.UniqueID, 0) || len(r.SigningKey) != 32 || len(r.EncryptionKey) != 32 || len(r.Signature) != 64 || !validEd25519Key(r.SigningKey) || !ed25519.Verify(r.SigningKey, keyRecordPayload(r), r.Signature) {
		return KeyRecord{}, ErrKeyRecord
	}
	// Reject low-order X25519 keys at the common signature boundary.
	if !validX25519Key(r.EncryptionKey) {
		return KeyRecord{}, ErrKeyRecord
	}
	return r, nil
}

func validEd25519Key(raw []byte) bool {
	if len(raw) != ed25519.PublicKeySize {
		return false
	}
	p, err := new(edwards25519.Point).SetBytes(raw)
	return err == nil && bytes.Equal(p.Bytes(), raw) && new(edwards25519.Point).MultByCofactor(p).Equal(edwards25519.NewIdentityPoint()) != 1
}

func validX25519Key(raw []byte) bool {
	if len(raw) != 32 {
		return false
	}
	_, err := curve25519.X25519(make([]byte, 32), raw)
	return err == nil
}
func (r KeyRecord) PublicKey() (key [32]byte) { copy(key[:], r.EncryptionKey); return }
func (r KeyRecord) Fingerprint() string {
	h := sha256.Sum256(r.SigningKey)
	return hex.EncodeToString(h[:])
}

// FingerprintCertifiesUID reports whether uid is the key-derived unique ID
// (auth.UniqueIDFromPublicKey: base64(base64(sha256(key)))) of the signing key
// with this Fingerprint. Such a uid is bound to that key: no other key can
// ever speak for it, so a different key for it is a substitution, not a
// legitimate change. Password accounts also carry uids of this shape (from a
// discarded server key), so the shape alone proves nothing.
func FingerprintCertifiesUID(fingerprint, uid string) bool {
	sum, err := hex.DecodeString(fingerprint)
	if err != nil || len(sum) != sha256.Size {
		return false
	}
	return base64.StdEncoding.EncodeToString([]byte(base64.StdEncoding.EncodeToString(sum))) == uid
}
