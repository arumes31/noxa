// Package framecrypt is the rust-anything adapter for internal/framecrypt.
// The bridge cannot carry a pointer or a method, so the Encryptor is driven
// by a list of calls, and the bytes crypto/rand yields are a parameter. It
// converts types and does nothing else.
package framecrypt

import (
	"crypto/rand"
	"errors"
	"io"
	"sync"

	"noxa/internal/framecrypt"
)

// SplitAnnexB is framecrypt.SplitAnnexB.
func SplitAnnexB(b []byte) [][]byte {
	return framecrypt.SplitAnnexB(b)
}

// SplitAnnexBCount returns the number of NAL units SplitAnnexB finds in b.
func SplitAnnexBCount(b []byte) int {
	return len(framecrypt.SplitAnnexB(b))
}

// CanonicalH264 is framecrypt.CanonicalH264.
func CanonicalH264(au, sps, pps []byte) ([]byte, bool, error) {
	return framecrypt.CanonicalH264(au, sps, pps)
}

// Call is one method call on an Encryptor. Op is the method name; Data is
// the key material of SetKey or the frame of EncryptH264 and EncryptOpus.
type Call struct {
	Op        string
	Epoch     uint64
	Kid       uint8
	Data      []byte
	SSRC      uint32
	Timestamp uint32
}

// Result is what one call returned. Err is the error text, NoKey whether the
// error is framecrypt.ErrNoKey, Epoch and OK the answer of Active.
type Result struct {
	Err   string
	NoKey bool
	Data  []byte
	Epoch uint64
	OK    bool
}

// fixedRandom yields the given bytes and then zeros, so a recorded case does
// not depend on the machine's random numbers and never runs dry.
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

// Encryptor is one life of a framecrypt.Encryptor: NewEncryptor, then every
// call in order. random is what crypto/rand yields for the send counts.
func Encryptor(random []byte, calls []Call) []Result {
	results := make([]Result, len(calls))
	withRandom(random, func() {
		enc := framecrypt.NewEncryptor()
		for i, call := range calls {
			var err error
			r := &results[i]
			switch call.Op {
			case "SetKey":
				err = enc.SetKey(call.Epoch, call.Kid, call.Data)
			case "Activate":
				err = enc.Activate(call.Epoch)
			case "Retire":
				enc.Retire(call.Epoch)
			case "RetireOne":
				enc.RetireOne(call.Epoch)
			case "Forget":
				enc.Forget()
			case "Active":
				r.Epoch, r.OK = enc.Active()
			case "EncryptH264":
				r.Data, err = enc.EncryptH264(call.Data, call.SSRC, call.Timestamp)
			case "EncryptOpus":
				r.Data, err = enc.EncryptOpus(call.Data, call.SSRC, call.Timestamp)
			default:
				err = errors.New("adapter: unknown call")
			}
			if err != nil {
				r.Err, r.NoKey = err.Error(), errors.Is(err, framecrypt.ErrNoKey)
			}
		}
	})
	return results
}
