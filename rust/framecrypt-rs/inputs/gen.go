//go:build ignore

// gen prints the hand-picked inputs for the framecrypt port, one call per
// line. Run it from the repository root; it reads the LiveKit vectors of the
// Go package:
//
//	go run rust/framecrypt-rs/inputs/gen.go > rust/framecrypt-rs/inputs/own.jsonl
package main

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math"
	"os"
)

// call is one method call on the Encryptor, as the adapter takes it.
type call struct {
	Op        string
	Epoch     uint64
	Kid       uint8
	Data      []int
	SSRC      uint32
	Timestamp uint32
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
	line, err := json.Marshal(map[string]any{"fn": fn, "args": args})
	if err != nil {
		panic(err)
	}
	fmt.Println(string(line))
}

func join(parts ...[]byte) []byte { return bytes.Join(parts, nil) }

func key(b byte) []byte { return bytes.Repeat([]byte{b}, 32) }

func setKey(epoch uint64, kid uint8, material []byte) call {
	return call{Op: "SetKey", Epoch: epoch, Kid: kid, Data: ints(material)}
}
func activate(epoch uint64) call  { return call{Op: "Activate", Epoch: epoch, Data: []int{}} }
func retire(epoch uint64) call    { return call{Op: "Retire", Epoch: epoch, Data: []int{}} }
func retireOne(epoch uint64) call { return call{Op: "RetireOne", Epoch: epoch, Data: []int{}} }
func h264(frame []byte, ssrc, ts uint32) call {
	return call{Op: "EncryptH264", Data: ints(frame), SSRC: ssrc, Timestamp: ts}
}
func opus(packet []byte, ssrc, ts uint32) call {
	return call{Op: "EncryptOpus", Data: ints(packet), SSRC: ssrc, Timestamp: ts}
}

var (
	active = call{Op: "Active", Data: []int{}}
	forget = call{Op: "Forget", Data: []int{}}
)

// encryptor emits one life of an Encryptor. random is what crypto/rand
// yields: two bytes, big-endian, for the first send count of every SSRC.
func encryptor(random []byte, calls ...call) {
	emit("Encryptor", ints(random), calls)
}

// vectors emits the LiveKit vectors of one file, one Encryptor per cryptor.
func vectors(path, op string) {
	raw, err := os.ReadFile(path)
	if err != nil {
		panic(err)
	}
	var file struct {
		Vectors []struct {
			Key, Plaintext string
			Kid            uint8
			SSRC, TS       uint32
			Seed           uint16
			Index          int
		}
	}
	if err := json.Unmarshal(raw, &file); err != nil {
		panic(err)
	}
	unhex := func(s string) []byte {
		b, err := hex.DecodeString(s)
		if err != nil {
			panic(err)
		}
		return b
	}
	var random []byte
	var calls []call
	flush := func() {
		if calls != nil {
			encryptor(random, calls...)
		}
	}
	for _, v := range file.Vectors {
		if v.Index == 0 {
			flush()
			random = []byte{byte(v.Seed >> 8), byte(v.Seed)}
			calls = []call{setKey(1, v.Kid, unhex(v.Key)), activate(1)}
		}
		calls = append(calls, call{Op: op, Data: ints(unhex(v.Plaintext)), SSRC: v.SSRC, Timestamp: v.TS})
	}
	flush()
}

func main() {
	sc3, sc4 := []byte{0, 0, 1}, []byte{0, 0, 0, 1}
	sps := []byte{0x67, 0x42, 0xc0, 0x1f, 0x0f}
	pps := []byte{0x68, 0x87, 0xcb}
	idr := []byte{0x65, 0x88, 0x84, 1}
	p := []byte{0x41, 0x9a, 2}

	// SplitAnnexB: no start code, data or zeros before it, empty units,
	// trailing zeros, both start code lengths, a start code at the end.
	for _, b := range [][]byte{
		nil, {}, {0}, {0, 0}, {1}, {0, 0, 1}, {0, 0, 0, 1}, {0, 0, 2, 5}, {0, 1, 0, 1},
		join(sc3, p), join(sc4, p), join([]byte{0, 0, 0}, sc4, p), join([]byte{1}, sc4, p),
		join([]byte{0, 1}, sc3, p), join(sc3, p, []byte{0, 0, 0}), join(sc3, []byte{0, 0}),
		join(sc3, sc3, p), join(sc3, p, sc3), join(sc3, p, sc4), join(sc4, sps, sc3, pps, sc4, idr),
		join(sc3, p, []byte{0}, sc3, []byte{0}, sc3, idr, []byte{0, 0}),
		join(sc3, []byte{0x41, 0, 0, 3, 1, 0, 0, 2}), join(sc3, []byte{1}), join(sc3, []byte{1, 0, 0, 1, 1}),
		join(sc3, []byte{0xff}, sc3, []byte{0}, sc4, []byte{0x80}),
	} {
		emit("SplitAnnexB", ints(b))
		emit("SplitAnnexBCount", ints(b))
	}

	// CanonicalH264: the cases of TestCanonicalH264.
	canonical := func(au, sps, pps []byte) { emit("CanonicalH264", ints(au), ints(sps), ints(pps)) }
	canonical(join(sc3, []byte{0x09, 0xf0}, sc3, []byte{0x06, 5, 1, 0x80}, sc4, sps, []byte{0, 0}, sc3, pps,
		sc3, []byte{0x6e, 0xc0, 0x80, 0x0f, 0x07}, sc3, idr, sc3, []byte{0x0c, 0xff, 0xff}), nil, nil)
	canonical(join(sc4, idr), sps, pps)
	canonical(join(sc4, sps, sc4, pps, sc3, p), sps, pps)
	for _, bad := range [][]byte{
		join(sc4, sps, sc4, pps), join(sc4, p, sc4, p), join(sc4, []byte{0x42, 1}), join([]byte{1}, sc4, p), p,
		join(sc4, []byte{0xc1, 1}), join(sc4, sps, sc4, sps, sc4, pps, sc4, idr),
	} {
		canonical(bad, sps, pps)
	}
	canonical(join(sc4, idr), nil, nil)
	// Every NAL type alone and before a slice, with and without the
	// forbidden bit and the reference bits.
	for t := 0; t < 32; t++ {
		for _, high := range []byte{0, 0x60, 0x80} {
			canonical(join(sc3, []byte{byte(t) | high, 1}), sps, pps)
			canonical(join(sc3, []byte{byte(t) | high, 1}, sc3, p), sps, pps)
		}
	}
	// Duplicates, two slices of each kind, and which error comes first.
	canonical(join(sc4, sps, sc4, pps, sc4, pps, sc4, idr), nil, nil)
	canonical(join(sc4, idr, sc4, idr), sps, pps)
	canonical(join(sc4, p, sc4, idr), sps, pps)
	canonical(join(sc4, idr, sc4, p), sps, pps)
	canonical(join(sc4, sps, sc4, sps, sc4, []byte{0x42}), sps, pps)
	canonical(join(sc4, []byte{0x42}, sc4, []byte{0xc1}), sps, pps)
	canonical(join(sc4, p, sc4, []byte{0x02}), sps, pps)
	canonical(nil, sps, pps)
	canonical([]byte{}, []byte{}, []byte{})
	canonical(join(sc4, idr), []byte{}, []byte{})
	canonical(sc4, sps, pps)
	// Keyframes: parameter sets from the stream win over the given ones;
	// given ones lose trailing zeros and must have the right type.
	other := []byte{0x67, 1, 2}
	canonical(join(sc4, sps, sc4, pps, sc4, idr), other, []byte{0x68, 9})
	canonical(join(sc4, sps, sc4, idr), nil, pps)
	canonical(join(sc4, pps, sc4, idr), sps, nil)
	canonical(join(sc4, pps, sc4, idr), nil, pps)
	canonical(join(sc4, idr), join(sps, []byte{0, 0, 0}), join(pps, []byte{0}))
	canonical(join(sc4, idr), []byte{0, 0}, pps)
	canonical(join(sc4, idr), sps, []byte{0})
	canonical(join(sc4, idr), pps, sps)
	canonical(join(sc4, idr), sps, sps)
	canonical(join(sc4, idr), pps, pps)
	canonical(join(sc4, idr), []byte{0xe7, 1}, []byte{0xe8, 1})
	canonical(join(sc4, idr), join(sc4, sps), pps)
	canonical(join(sc4, []byte{0x25, 1, 0, 0}), []byte{0x27}, []byte{0x28})
	canonical(join(sc3, []byte{0x01}), nil, nil)
	canonical(join([]byte{0, 0}, sc3, []byte{0x61, 0, 0, 3, 0, 0, 3}, sc3, []byte{0x09}), nil, nil)

	// The Encryptor against the pinned LiveKit worker: TestLiveKitVectors
	// and TestLiveKitOpusVectors.
	vectors("internal/framecrypt/testdata/livekit-h264-vectors.json", "EncryptH264")
	vectors("internal/framecrypt/testdata/livekit-opus-vectors.json", "EncryptOpus")
	encryptor(nil, opus([]byte{0xfc, 1}, 1, 1))
	encryptor(nil, setKey(1, 0, key(1)), activate(1), opus(nil, 1, 1), opus([]byte{0xfc}, 1, 1), opus([]byte{0xfc, 1}, 1, 1))

	// TestEncryptorFailsClosed.
	frame := []byte{0, 0, 0, 1, 0x41, 0x9a, 1, 2, 3}
	noSlice := []byte{0, 0, 0, 1, 0x67, 1, 2, 3}
	encryptor([]byte{0x12, 0x34}, h264(frame, 1, 1), setKey(5, 1, key(7)), h264(frame, 1, 1), activate(5),
		h264(frame, 1, 1), h264(noSlice, 1, 2), retireOne(5), h264(frame, 1, 3), active)

	// TestEncryptorEpochRules, with the active epoch asked after every step.
	rules := []call{
		setKey(0, 0, key(1)), setKey(1, 16, key(1)), setKey(1, 0, key(1)[:31]), activate(9),
		setKey(10, 2, key(1)), setKey(10, 2, key(1)), setKey(10, 2, key(2)), setKey(10, 3, key(1)),
		setKey(9, 2, key(3)), activate(10), active, setKey(11, 2, key(4)), active, setKey(10, 5, key(1)),
		setKey(12, 12, key(12)), setKey(13, 13, key(13)), setKey(14, 14, key(14)), setKey(15, 15, key(15)),
		activate(11), activate(12), activate(14), active, activate(13), retire(14), active, activate(15), active,
		forget, active, setKey(15, 0, key(9)), activate(15), setKey(16, 0, key(9)), activate(16), active,
	}
	encryptor(nil, rules...)

	// Key checks: material length, key slot, the limits of the epoch.
	encryptor(nil,
		setKey(1, 0, nil), setKey(1, 0, key(1)[:1]), setKey(1, 0, append(key(1), 1)), setKey(1, 15, key(1)),
		setKey(1, 255, key(1)), setKey(math.MaxInt64, 1, key(2)), setKey(math.MaxInt64+1, 2, key(3)),
		setKey(math.MaxUint64, 3, key(4)), activate(math.MaxInt64), active, activate(0), activate(math.MaxUint64),
		opus([]byte{0xfc, 1, 2}, 7, 9), retire(math.MaxUint64), active, setKey(math.MaxInt64, 4, key(5)),
		setKey(2, 4, key(5)), opus([]byte{0xfc, 1, 2}, 7, 9),
	)
	// Retiring: one epoch, a range, an unknown epoch, the active one, and
	// that a retired epoch never returns.
	encryptor(nil,
		retireOne(3), setKey(3, 0, key(1)), setKey(4, 1, key(2)), setKey(6, 2, key(3)), activate(4), retireOne(9),
		setKey(9, 3, key(4)), retireOne(3), active, setKey(3, 5, key(1)), setKey(2, 5, key(1)), setKey(5, 5, key(5)),
		activate(5), active, retire(4), active, retire(5), active, opus([]byte{1, 2}, 1, 1), activate(6), active,
		retire(100), active, setKey(100, 0, key(1)), setKey(101, 0, key(1)), activate(101), opus([]byte{1, 2}, 1, 1),
		forget, forget, activate(101), setKey(101, 0, key(1)), setKey(102, 0, key(1)), activate(102),
		opus([]byte{1, 2}, 1, 1),
	)
	// A fifth epoch drops the oldest, also when that one is active; the
	// same key under another epoch and slot is a new key.
	encryptor(nil,
		setKey(20, 0, key(1)), setKey(21, 1, key(1)), setKey(22, 2, key(1)), setKey(23, 3, key(1)), activate(20),
		opus([]byte{9, 8, 7}, 3, 100), setKey(24, 4, key(1)), active, opus([]byte{9, 8, 7}, 3, 100), setKey(20, 5, key(1)),
		activate(21), opus([]byte{9, 8, 7}, 3, 100), activate(24), opus([]byte{9, 8, 7}, 3, 101), activate(23),
		setKey(19, 6, key(6)), setKey(25, 1, key(6)), activate(21), setKey(26, 4, key(6)), active,
		opus([]byte{9, 8, 7}, 3, 102), activate(26), opus([]byte{9, 8, 7}, 3, 103),
	)

	// Send counts: the first count of every SSRC comes from crypto/rand
	// (0xffff is drawn again), counts wrap at 0xffff, the subtraction wraps
	// below zero, and a refused frame does not use a count.
	encryptor([]byte{0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 0, 0, 0xab, 0xcd, 7},
		opus([]byte{0xfc, 1}, 1, 0), setKey(1, 9, key(8)), opus([]byte{0xfc, 1}, 1, 0), activate(1),
		opus(nil, 1, 0), h264(noSlice, 1, 0),
		opus([]byte{0xfc, 1}, 1, 0), opus([]byte{0xfc, 1}, 1, 0), opus([]byte{0xfc, 1}, 1, 0),
		opus([]byte{0xfc, 1}, 2, 5), opus([]byte{0xfc, 1}, 2, 5), h264(frame, 2, math.MaxUint32),
		opus([]byte{0xfc, 1}, math.MaxUint32, math.MaxUint32), opus([]byte{0xfc, 1}, math.MaxUint32, 0xabcd),
		opus([]byte{0xfc, 1}, 0, 1), opus([]byte{0xfc, 1}, 4, 1), opus([]byte{0xfc, 1}, 5, 1),
		h264(frame, 1, 90000), opus([]byte{0xfc, 1}, 1, 90000),
	)
	// The same frames under a rotated key: the key slot is in the trailer.
	encryptor([]byte{0, 1},
		setKey(1, 0, key(1)), activate(1), h264(frame, 9, 3000), setKey(2, 1, key(2)), h264(frame, 9, 6000),
		activate(2), h264(frame, 9, 9000), retire(1), h264(frame, 9, 12000), setKey(3, 1, key(3)), h264(frame, 9, 15000),
		activate(3), h264(frame, 9, 18000),
	)

	// H.264 frames: where the clear header ends, start code lengths, and
	// what LiveKit's scan does not see (a unit that starts in the last three
	// bytes, a 4-byte start code at the very end).
	aud := []byte{0x09, 0xf0}
	var frames []call
	for _, f := range [][]byte{
		nil, {0}, {0, 0, 1}, {0, 0, 1, 0x41}, {0, 0, 1, 0x41, 0x9a}, {0, 0, 1, 0x41, 0x9a, 1}, {0, 0, 1, 0x41, 0x9a, 1, 2},
		{0, 0, 0, 1, 0x41, 0x9a, 1}, {0, 0, 0, 1, 0x41, 0x9a, 1, 2}, join(sc3, idr, []byte{9, 9}), join(sc4, idr, []byte{9, 9}),
		join([]byte{0, 0, 0}, sc4, p, []byte{7, 7, 7}), join([]byte{1}, sc4, p, []byte{7, 7, 7}),
		join([]byte{0, 0, 2}, sc4, p, []byte{7, 7, 7}), p, {1, 2, 3, 4, 5, 6, 7, 8},
		join(sc3, aud, sc3, sps, sc3, pps, sc3, idr, []byte{1, 2, 3, 4}),
		join(sc4, aud, sc3, sps, sc4, pps, sc3, idr, []byte{1, 2, 3, 4}),
		join(sc3, sps, []byte{0, 0}, sc3, pps, []byte{0}, sc4, p, []byte{1, 2, 3, 4}),
		join(sc4, sps, sc4, pps), join(sc4, sps, sc4, pps, sc3, []byte{0x41}), join(sc4, sps, sc3, []byte{0x41, 0x9a, 1}),
		join(sc4, sps, sc4, []byte{0x41, 0x9a, 1}), join(sc4, sps, sc4, []byte{0x41, 0x9a, 1, 2}),
		join(sc4, p, []byte{5, 5}, sc4), join(sc4, p, []byte{5, 5}, sc3, []byte{0x65}),
		join(sc4, p, []byte{5, 5}, sc4, idr, []byte{5, 5}), join(sc3, []byte{0x41, 0, 0, 1, 0x65, 0x88, 1, 2}),
		join(sc3, []byte{0x41, 0, 0, 0, 0, 0, 0, 0}), join(sc4, []byte{0x41, 0, 0, 0, 1, 2, 3}),
		join(sc3, []byte{0xc1, 0x9a, 1, 2, 3}), join(sc3, []byte{0x61, 0x9a}, bytes.Repeat([]byte{0}, 40)),
		join(sc3, []byte{0x61, 0x9a}, bytes.Repeat([]byte{0xff}, 70)),
		join(sc3, []byte{0x06, 0, 0, 0}, sc3, []byte{0x06, 1, 1, 0, 0}, sc4, p, []byte{1, 2}),
		join(sc3, []byte{0x06, 0, 1}, sc3, p, []byte{1, 2}), join(sc3, []byte{0x06, 1, 0, 0, 1}, p, []byte{1, 2}),
	} {
		frames = append(frames, h264(f, 0x11223344, 90000))
	}
	encryptor([]byte{0x04, 0xd2}, append([]call{setKey(1, 3, key(0x5a)), activate(1)}, frames...)...)
	encryptor(nil, frames...)

	// Opus packets of every small length, and one of 255 bytes.
	var packets []call
	for n := 0; n <= 17; n++ {
		packets = append(packets, opus(bytes.Repeat([]byte{0xfc}, n), 0xcafe, uint32(960*n)))
	}
	long := make([]byte, 255)
	for i := range long {
		long[i] = byte(i)
	}
	packets = append(packets, opus(long, 0xcafe, 48000))
	encryptor([]byte{0x10, 0x00}, append([]call{setKey(7, 7, long[:32]), activate(7)}, packets...)...)

	// What the adapter answers for a call it does not know.
	encryptor(nil, call{Op: "", Data: []int{}}, call{Op: "setkey", Epoch: 1, Data: ints(key(1))}, active)
	encryptor(nil)

	// A nil slice and an empty one, for every slice the adapter takes.
	encryptor([]byte{}, setKey(1, 0, []byte{}), setKey(1, 0, key(1)), activate(1), opus([]byte{}, 1, 1), opus(nil, 1, 1),
		h264([]byte{}, 1, 1), h264(nil, 1, 1), call{Op: "Active"})
	emit("Encryptor", nil, []call{})
}
