// Package chatcrypto is the rust-anything adapter for internal/chatcrypto.
// The bridge cannot carry a pointer or a method, so each method of KEKRing
// is a function that loads the ring from the environment value first, and
// the bytes crypto/rand yields for the nonce of Wrap are a parameter. The
// key file is not reached from here: the bridge cannot hold files. It
// converts types and does nothing else.
package chatcrypto

import (
	"crypto/rand"
	"io"
	"slices"
	"sync"

	"noxa/internal/chatcrypto"
)

// WrappedLen is chatcrypto.WrappedLen.
func WrappedLen() int {
	return chatcrypto.WrappedLen
}

// fixedRandom yields the given bytes and then zeros, so a recorded case does
// not depend on the machine's random numbers and never runs dry: crypto/rand
// ends the program when its reader fails.
type fixedRandom struct{ rest []byte }

func (r *fixedRandom) Read(p []byte) (int, error) {
	clear(p)
	r.rest = r.rest[copy(p, r.rest):]
	return len(p), nil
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

// load is chatcrypto.LoadKEKRing without a key file.
func load(envB64 string) (*chatcrypto.KEKRing, error) {
	return chatcrypto.LoadKEKRing("", envB64, false)
}

// Wrap is KEKRing.Wrap on the ring of envB64. random is what crypto/rand
// yields for the nonce.
func Wrap(envB64 string, random []byte, key [32]byte) (kekID uint16, wrapped []byte, err error) {
	ring, err := load(envB64)
	if err != nil {
		return 0, nil, err
	}
	withRandom(random, func() { kekID, wrapped, err = ring.Wrap(key) })
	return kekID, wrapped, err
}

// Unwrap is KEKRing.Unwrap on the ring of envB64.
func Unwrap(envB64 string, kekID uint16, wrapped []byte) ([]byte, error) {
	ring, err := load(envB64)
	if err != nil {
		return nil, err
	}
	key, err := ring.Unwrap(kekID, wrapped)
	if err != nil {
		return nil, err
	}
	return key[:], nil
}

// NewestID is KEKRing.NewestID on the ring of envB64.
func NewestID(envB64 string) (uint16, error) {
	ring, err := load(envB64)
	if err != nil {
		return 0, err
	}
	return ring.NewestID(), nil
}

// IDs is KEKRing.IDs on the ring of envB64, sorted, because Go returns them
// in map order.
func IDs(envB64 string) ([]uint16, error) {
	ring, err := load(envB64)
	if err != nil {
		return nil, err
	}
	ids := ring.IDs()
	slices.Sort(ids)
	return ids, nil
}

// Fingerprint is KEKRing.Fingerprint on the ring of envB64.
func Fingerprint(envB64 string) (string, error) {
	ring, err := load(envB64)
	if err != nil {
		return "", err
	}
	return ring.Fingerprint(), nil
}
