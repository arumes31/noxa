//go:build ignore

// Prints tests/corpus.txt: PNG files, most of them damaged, and what Go's
// image/png says about each. A line is the file in hex, the size that
// png.DecodeConfig answers ("-" for an error), and whether png.Decode
// answers a picture ("?" where Go would have to allocate a huge one).
//
//	go run corpus.go > corpus.txt
package main

import (
	"bytes"
	"compress/flate"
	"compress/zlib"
	"encoding/binary"
	"fmt"
	"hash/crc32"
	"image/png"
	"math/rand"
)

var rng = rand.New(rand.NewSource(20261226))

func emit(file []byte) {
	config, decoded := "-", "?"
	cfg, err := png.DecodeConfig(bytes.NewReader(file))
	if err == nil {
		config = fmt.Sprintf("%dx%d", cfg.Width, cfg.Height)
	}
	if err != nil || int64(cfg.Width)*int64(cfg.Height) <= 1<<16 {
		decoded = "0"
		if _, err := png.Decode(bytes.NewReader(file)); err == nil {
			decoded = "1"
		}
	}
	fmt.Printf("%x %s %s\n", file, config, decoded)
}

func chunk(kind string, data []byte) []byte {
	out := binary.BigEndian.AppendUint32(nil, uint32(len(data)))
	out = append(append(out, kind...), data...)
	return binary.BigEndian.AppendUint32(out, crc32.ChecksumIEEE(out[4:]))
}

func ihdr(w, h uint32, depth, colorType, interlace byte) []byte {
	data := binary.BigEndian.AppendUint32(binary.BigEndian.AppendUint32(nil, w), h)
	return chunk("IHDR", append(data, depth, colorType, 0, 0, interlace))
}

var samples = map[byte]int{0: 1, 2: 3, 3: 1, 4: 2, 6: 4}

// scanlines is the uncompressed picture: every row a filter type and its bytes.
func scanlines(w, h int, depth, colorType, interlace byte) []byte {
	var out []byte
	pass := func(w, h int) {
		for y := 0; y < h && w > 0; y++ {
			out = append(out, byte(rng.Intn(5)))
			for i := 0; i < (samples[colorType]*int(depth)*w+7)/8; i++ {
				out = append(out, byte(rng.Intn(4)*85))
			}
		}
	}
	if interlace == 0 {
		pass(w, h)
		return out
	}
	for _, p := range [][4]int{{0, 8, 0, 8}, {4, 8, 0, 8}, {0, 4, 4, 8}, {2, 4, 0, 4}, {0, 2, 2, 4}, {1, 2, 0, 2}, {0, 1, 1, 2}} {
		pass((w-p[0]+p[1]-1)/p[1], (h-p[2]+p[3]-1)/p[3])
	}
	return out
}

// deflate is a zlib stream of the parts, with a flush between them.
func deflate(level int, parts ...[]byte) []byte {
	var buf bytes.Buffer
	w, err := zlib.NewWriterLevel(&buf, level)
	if err != nil {
		panic(err)
	}
	for i, part := range parts {
		if i > 0 {
			w.Flush()
		}
		w.Write(part)
	}
	w.Close()
	return buf.Bytes()
}

const signature = "\x89PNG\r\n\x1a\n"

func file(chunks ...[]byte) []byte {
	return append([]byte(signature), bytes.Join(chunks, nil)...)
}

var (
	plte = chunk("PLTE", bytes.Repeat([]byte{1, 2, 3}, 2))
	iend = chunk("IEND", nil)
)

// picture is a whole file around the given zlib stream.
func picture(w, h int, depth, colorType, interlace byte, stream []byte) []byte {
	chunks := [][]byte{ihdr(uint32(w), uint32(h), depth, colorType, interlace)}
	if colorType == 3 {
		chunks = append(chunks, plte)
	}
	return file(append(chunks, chunk("IDAT", stream), iend)...)
}

var levels = []int{flate.NoCompression, flate.BestSpeed, flate.BestCompression, flate.HuffmanOnly}

func main() {
	// Every colour type and bit depth, the ones PNG has and the others.
	for _, depth := range []byte{0, 1, 2, 3, 4, 8, 16, 32} {
		for colorType := byte(0); colorType < 8; colorType++ {
			for interlace := byte(0); interlace < 3; interlace++ {
				for _, size := range [][2]int{{1, 1}, {3, 2}, {9, 5}} {
					raw := scanlines(size[0], size[1], depth, colorType, interlace&1)
					emit(picture(size[0], size[1], depth, colorType, interlace, deflate(levels[rng.Intn(4)], raw)))
				}
			}
		}
	}
	// Sizes, with the picture of one pixel or of the size itself.
	for _, w := range []uint32{0, 1, 2, 31, 32, 33, 1 << 31, 1<<32 - 1} {
		for _, h := range []uint32{0, 1, 32, 33, 1 << 31} {
			raw := scanlines(1, 1, 8, 0, 0)
			if w <= 33 && h <= 33 {
				raw = scanlines(int(w), int(h), 8, 0, 0)
			}
			emit(file(ihdr(w, h, 8, 0, 0), chunk("IDAT", deflate(9, raw)), iend))
		}
	}
	// Chunks in every order: 2 by 2 pixels of each colour type.
	for _, format := range [][2]byte{{8, 0}, {8, 2}, {2, 3}, {8, 4}, {16, 6}} {
		depth, colorType := format[0], format[1]
		stream := deflate(9, scanlines(2, 2, depth, colorType, 0))
		half := len(stream) / 2
		pieces := [][]byte{
			ihdr(2, 2, depth, colorType, 0), plte, iend, chunk("IDAT", stream),
			chunk("IDAT", stream[:half]), chunk("IDAT", stream[half:]), chunk("IDAT", nil),
			chunk("tRNS", []byte{0, 1}), chunk("tRNS", make([]byte, 6)), chunk("tRNS", nil), chunk("tRNS", make([]byte, 257)),
			chunk("teXt", []byte("a")), chunk("PLTE", make([]byte, 4)), chunk("PLTE", nil), chunk("PLTE", make([]byte, 15)),
			chunk("IEND", []byte{0}), chunk("IDAT", []byte{0}), chunk("PLTE", make([]byte, 771)),
		}
		in := func(indexes ...int) {
			var chunks [][]byte
			for _, i := range indexes {
				chunks = append(chunks, pieces[i])
			}
			emit(file(chunks...))
		}
		// One chunk put in, or left out, at every place of a file that is right.
		right := []int{0, 3, 2}
		if colorType == 3 {
			right = []int{0, 1, 3, 2}
		}
		split := append(append([]int{}, right[:len(right)-2]...), 4, 5, 2)
		for _, order := range [][]int{right, split} {
			in(order...)
			for at := 0; at <= len(order); at++ {
				for extra := range pieces {
					in(append(append(append([]int{}, order[:at]...), extra), order[at:]...)...)
				}
				if at < len(order) {
					in(append(append([]int{}, order[:at]...), order[at+1:]...)...)
				}
			}
		}
		for i := 0; i < 150; i++ {
			order := make([]int, 2+rng.Intn(5))
			for j := range order {
				order[j] = rng.Intn(len(pieces))
			}
			order[0] = 0
			in(order...)
		}
	}
	// Each compression level, with one bit after another of the stream turned
	// over, the stream cut short, and bytes after it in the chunk.
	text := []byte("\x00abcabcabcabcabcab\x01cabcabcabcabcabcabc\x02abababababababababa")
	for i, stream := range [][]byte{
		deflate(flate.NoCompression, text), deflate(flate.BestSpeed, text), deflate(flate.BestCompression, text),
		deflate(flate.HuffmanOnly, text), deflate(flate.BestCompression, text[:20], text[20:40], text[40:]),
		deflate(flate.BestCompression, text[:20], nil, text[20:]), deflate(flate.NoCompression, nil, text),
	} {
		emit(picture(19, 3, 8, 0, 0, stream))
		for at := range stream {
			for bit := 0; bit < 8; bit++ {
				if i > 3 && (at+bit)%3 != 0 {
					continue
				}
				changed := bytes.Clone(stream)
				changed[at] ^= 1 << bit
				emit(picture(19, 3, 8, 0, 0, changed))
			}
			emit(picture(19, 3, 8, 0, 0, stream[:at]))
		}
		for _, more := range []int{1, 4, 100, 4000} {
			emit(picture(19, 3, 8, 0, 0, append(bytes.Clone(stream), make([]byte, more)...)))
		}
	}
	// A header that names a preset dictionary: Go has none, whose checksum is 1.
	body := deflate(9, text)[2:]
	for _, id := range []uint32{0, 1, 2} {
		emit(picture(19, 3, 8, 0, 0, append(binary.BigEndian.AppendUint32([]byte{0x78, 0xbb}, id), body...)))
	}
	for _, header := range [][2]byte{{0x78, 0x01}, {0x78, 0x9c}, {0x08, 0x1d}, {0x88, 0x1c}, {0x79, 0x9a}, {0x78, 0x9d}, {0x68, 0x81}} {
		emit(picture(19, 3, 8, 0, 0, append([]byte{header[0], header[1]}, body...)))
	}
	// Streams of chance.
	for i := 0; i < 1000; i++ {
		stream := []byte{0x78, 0x9c}
		for j := rng.Intn(14); j >= 0; j-- {
			stream = append(stream, byte(rng.Intn(256)))
		}
		emit(picture(19, 3, 8, 0, 0, stream))
	}
	// A whole file with each byte changed, and cut at each length.
	whole := picture(2, 3, 2, 3, 1, deflate(9, scanlines(2, 3, 2, 3, 1)))
	for at := range whole {
		changed := bytes.Clone(whole)
		changed[at] ^= byte(1 + rng.Intn(255))
		emit(changed)
		emit(whole[:at])
	}
	emit(append(bytes.Clone(whole), 1, 2, 3))
	// Streams longer than the buffer of 4096 bytes Go reads them through:
	// stored and compressed, in one chunk and in two, with bytes after the
	// stream that the buffer has or has not taken in.
	big := scanlines(32, 32, 16, 4, 0)
	for i := range big {
		if i%129 != 0 {
			big[i] = byte(rng.Intn(256))
		}
	}
	for _, level := range []int{flate.NoCompression, flate.HuffmanOnly} {
		stream := deflate(level, big)
		for _, more := range []int{0, 1, 4096, 5000} {
			padded := append(bytes.Clone(stream), make([]byte, more)...)
			emit(picture(32, 32, 16, 4, 0, padded))
			for _, cut := range []int{1, 4096, len(stream)} {
				emit(file(ihdr(32, 32, 16, 4, 0), chunk("IDAT", padded[:cut]), chunk("IDAT", padded[cut:]), iend))
			}
		}
	}
	// Sizes around Go's "dimension overflow" (the pixels times 8 must fit an
	// int of 64 bits: fewer than 1<<60), no size and sizes below zero.
	for _, size := range [][2]uint32{
		{1 << 30, 1 << 30}, {1<<30 - 1, 1 << 30}, {1 << 30, 1<<30 - 1}, {1<<30 + 1, 1 << 30}, {1<<30 + 1, 1<<30 - 1},
		{1<<31 - 1, 1 << 29}, {1<<31 - 1, 1<<29 + 1}, {1 << 29, 1<<31 - 1}, {1<<31 - 1, 1<<31 - 1}, {1<<31 - 1, 1}, {1, 1<<31 - 1},
		{0, 0}, {0, 1}, {1, 0}, {1 << 31, 1}, {1, 1 << 31}, {1 << 31, 1 << 31}, {1<<32 - 1, 1<<32 - 1}, {1<<32 - 1, 1}, {1, 1<<32 - 1},
	} {
		emit(file(ihdr(size[0], size[1], 8, 0, 0), iend))
		emit(file(ihdr(size[0], size[1], 16, 6, 1), iend))
	}
}
