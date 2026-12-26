//go:build ignore

// Drives internal/updatepatch and prints what it answers, one call per
// line with tabs between the fields. rust/tools/golden.sh compares the
// output with golden.txt next to this file, and the tests of
// noxa-updatepatch repeat every line.
//
//	create  old  new                 =>  ok | error own library
//	apply   old  limit  patch (hex)  =>  ok new | error own library
//
// A file is parts joined by "+": hex:<bytes>, gen:<seed>:<length> (the
// bytes of a SplitMix64 stream, eight per number, low byte first),
// zero:<length>, old:<from>:<to> (a piece of the line's old file), or "-"
// for no bytes. An error is the text of this package and, where it wraps
// one, the text of the zstd library, which the port does not repeat.
//
// Run from the repository root:
//
//	go run rust/golden/updatepatch/gen.go
//	go run rust/golden/updatepatch/gen.go -verify <folder>
//
// With -verify it prints nothing and reads <n>.patch for the n-th create
// line that is ok: a patch the Rust port made for that line. Go must turn
// it into the new file.
package main

import (
	"bytes"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"

	"github.com/klauspost/compress/zstd"

	"noxa/internal/updatepatch"
)

// file makes the bytes a file spec stands for.
func file(spec string, old []byte) []byte {
	var out []byte
	if spec == "-" {
		return out
	}
	for _, part := range strings.Split(spec, "+") {
		fields := strings.Split(part, ":")
		number := func(i int) int {
			n, err := strconv.Atoi(fields[i])
			if err != nil {
				panic(err)
			}
			return n
		}
		switch fields[0] {
		case "hex":
			raw, err := hex.DecodeString(fields[1])
			if err != nil {
				panic(err)
			}
			out = append(out, raw...)
		case "gen":
			state, length := uint64(number(1)), number(2)
			for len(out) < length {
				state += 0x9E3779B97F4A7C15
				z := state
				z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9
				z = (z ^ (z >> 27)) * 0x94D049BB133111EB
				out = binary.LittleEndian.AppendUint64(out, z^(z>>31))
			}
			out = out[:length]
		case "zero":
			out = append(out, make([]byte, number(1))...)
		case "old":
			out = append(out, old[number(1):number(2)]...)
		default:
			panic("unknown part " + part)
		}
	}
	return out
}

func text(s string) string { return "hex:" + hex.EncodeToString([]byte(s)) }

// failure is the two halves of an error: this package's text and the
// library's.
func failure(err error) string {
	inner := errors.Unwrap(err)
	if inner == nil {
		return "error\t" + err.Error() + "\t"
	}
	return "error\t" + strings.TrimSuffix(err.Error(), inner.Error()) + "\t" + inner.Error()
}

var (
	verify  = flag.String("verify", "", "folder with the patches the Rust port made")
	created int
)

func line(fields ...string) {
	if *verify == "" {
		fmt.Println(strings.Join(fields, "\t"))
	}
}

// apply prints one call of Apply. want is the spec of the new file; an
// answer that is another file is printed as its bytes.
func apply(oldSpec string, limit int64, patch []byte, want string) {
	old := file(oldSpec, nil)
	got, err := updatepatch.Apply(old, bytes.NewReader(patch), limit)
	result := "ok\t" + want
	if err != nil {
		result = failure(err)
	} else if !bytes.Equal(got, file(want, old)) {
		// Go accepts the patch and gives another file than the one meant.
		result = "ok\t-"
		if len(got) > 0 {
			result = "ok\thex:" + hex.EncodeToString(got)
		}
	}
	line("apply", oldSpec, strconv.FormatInt(limit, 10), hex.EncodeToString(patch), "=>", result)
}

// create prints one call of Create and, when it succeeds, calls of Apply
// with the patch at each limit. It returns the patch.
func create(oldSpec, newSpec string) []byte {
	old := file(oldSpec, nil)
	fresh := file(newSpec, old)
	patch, err := updatepatch.Create(old, fresh)
	if err != nil {
		line("create", oldSpec, newSpec, "=>", failure(err))
		return nil
	}
	again, err := updatepatch.Create(old, fresh)
	if err != nil || !bytes.Equal(again, patch) {
		panic("Create is not deterministic")
	}
	line("create", oldSpec, newSpec, "=>", "ok")
	created++
	size := int64(len(fresh))
	limits := []int64{size, size - 1, size + 1, 0, -1, 1 << 40}
	if *verify != "" {
		made, err := os.ReadFile(filepath.Join(*verify, strconv.Itoa(created)+".patch"))
		if err != nil {
			fmt.Fprintln(os.Stderr, "no patch of the port for create line", created, "-", err)
			os.Exit(1)
		}
		// At every limit Go must answer the port's patch as it answers its
		// own: the same file, or an error where its own patch fails too.
		for _, limit := range limits {
			want, wantErr := updatepatch.Apply(old, bytes.NewReader(patch), limit)
			got, err := updatepatch.Apply(old, bytes.NewReader(made), limit)
			if (err == nil) != (wantErr == nil) || !bytes.Equal(got, want) {
				fmt.Fprintln(os.Stderr, "Go answers the port's patch for create line", created, "at limit", limit, "with", err, "and its own with", wantErr)
				os.Exit(1)
			}
		}
		return patch
	}
	for _, limit := range limits {
		apply(oldSpec, limit, patch, newSpec)
	}
	return patch
}

func main() {
	flag.Parse()

	// A change in the middle and a tail, as in the package's test, small.
	small := "old:0:1000+" + text("a small change in the middle") + "+old:1028:4096+" + text("appended tail")
	patch := create("gen:1:4096", small)
	create("gen:1:4096", "old:0:4096")
	create("gen:1:4096", "-")
	create("gen:1:4096", "gen:2:600")
	create("gen:1:4096", "old:2048:4096+old:0:2048")
	create("gen:5:1", "old:0:1+old:0:1")
	create("gen:4:1000", "zero:100000")
	create("zero:2000", "gen:6:2000")
	// The files of the package's test: 3 MiB that only the old file makes small.
	create("gen:3:3145728", "old:0:1048576+"+text("a small change in the middle")+"+old:1048604:3145728+"+text("appended tail"))
	// Past 8 MiB the window is larger than a decoder allows without being told.
	create("gen:7:9000000", "old:4500000:9000000+old:0:4500000")

	// What Create refuses.
	create("-", "gen:2:10")
	create("zero:536870913", "gen:2:10")
	create("gen:1:10", "zero:536870913")

	if *verify != "" {
		return
	}

	// What Apply refuses, with the first patch.
	apply("-", 4096, patch, small)
	apply("zero:536870913", 4096, patch, small)
	apply("gen:9:4096", 4109, patch, small)
	apply("hex:00+gen:1:4095", 4109, patch, small)
	apply("gen:1:4095", 4109, patch, small)
	apply("gen:1:4096+hex:00", 4109, patch, small)
	corrupt := bytes.Clone(patch)
	corrupt[len(corrupt)/2] ^= 0xff
	apply("gen:1:4096", 4109, corrupt, small)
	last := bytes.Clone(patch)
	last[len(last)-1] ^= 0x01
	apply("gen:1:4096", 4109, last, small)
	for _, cut := range []int{0, 3, 4, 5, 6, 7, len(patch) / 2, len(patch) - 4, len(patch) - 1} {
		apply("gen:1:4096", 4109, patch[:cut], small)
	}
	apply("gen:1:4096", 4109, append(bytes.Clone(patch), 0), small)
	apply("gen:1:4096", 4109, []byte("this is not a patch"), small)

	// More than one frame: the patch twice, and a frame to skip before it.
	twice := append(bytes.Clone(patch), patch...)
	apply("gen:1:4096", 8218, twice, small+"+"+small)
	apply("gen:1:4096", 8217, twice, small)
	skip := append([]byte{0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3}, patch...)
	apply("gen:1:4096", 4109, skip, small)

	// Other frames than Create makes: the dictionary id 2, no dictionary id
	// (a frame made without the old file) and no checksum.
	// The first patch is one segment: the id is the byte after the descriptor.
	if patch[4]&3 != 1 || patch[4]&0x20 == 0 || patch[5] != 1 {
		panic("the frame header of a patch is not as expected")
	}
	other := bytes.Clone(patch)
	other[5] = 2
	apply("gen:1:4096", 4109, other, small)
	plain, err := zstd.NewWriter(nil, zstd.WithEncoderCRC(true))
	if err != nil {
		panic(err)
	}
	apply("gen:1:4096", 600, plain.EncodeAll(file("gen:2:600", nil), nil), "gen:2:600")
	apply("gen:1:4096", 599, plain.EncodeAll(file("gen:2:600", nil), nil), "gen:2:600")
	unchecked, err := zstd.NewWriter(nil, zstd.WithEncoderDictRaw(1, file("gen:1:4096", nil)), zstd.WithEncoderCRC(false))
	if err != nil {
		panic(err)
	}
	apply("gen:1:4096", 4109, unchecked.EncodeAll(file(small, file("gen:1:4096", nil)), nil), small)
}
