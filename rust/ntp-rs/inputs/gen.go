//go:build ignore

// gen prints the hand-picked inputs for the ntp port, one call per line:
//
//	go run rust/ntp-rs/inputs/gen.go > rust/ntp-rs/inputs/own.jsonl
package main

import (
	"fmt"
	"math"
)

const second = 1_000_000_000

// zero is 1 January 1900 and rollover 7 February 2036 06:28:16 UTC, where
// the 32 bits of NTP seconds start again, both as Unix nanoseconds.
const (
	zero     = -2208988800 * second
	rollover = zero + (1<<32)*second
)

// half and most are times whose 32-bit NTP form (the low 16 bits of the
// seconds and the high 16 of the fraction) is 0x80000000 and 0xFFFFFFFF;
// that of zero is 0.
const (
	half = zero + 32768*second
	most = zero + 65535*second + 999_990_000
)

func main() {
	// The times of ntp_test.go (a fixed time stands for time.Now()), then
	// the edges: the Unix epoch, 1900, the rollover and the limits of int64.
	times := []int64{
		1766707200123456789, 0,
		zero, zero + second, 1651762100 * second, zero + 400_000_000, zero + 1400_000_000,
		-1, 1, 999_999_999, second, -second, 1_500_000_000, -1_500_000_000,
		zero - 1, zero + 1, zero - second, zero - 1_500_000_000, zero + 999_999_999,
		rollover - second, rollover - 1, rollover, rollover + 1, rollover + second, rollover + 1_500_000_000,
		zero + 65535*second, zero + 65536*second, zero + 65537*second,
		math.MinInt64, math.MinInt64 + 1, math.MaxInt64 - 1, math.MaxInt64,
		half, most, zero - 500_000_000,
	}
	for _, t := range times {
		fmt.Printf("{\"fn\":\"ToNTP\",\"args\":[%d]}\n", t)
		fmt.Printf("{\"fn\":\"ToNTP32\",\"args\":[%d]}\n", t)
	}
	// The timestamps of ntp_test.go, then the edges of both halves.
	for _, t := range []uint64{
		0, 65535, 16606669245815957503, 9487534653230284800,
		1, 1 << 31, 1<<32 - 2, 1<<32 - 1, 1 << 32, 1<<32 + 1, 2208988800 << 32, 2208988800<<32 | 1<<31,
		1 << 63, 1<<63 - 1, math.MaxUint64 - 1, math.MaxUint64, math.MaxUint32 << 32,
	} {
		fmt.Printf("{\"fn\":\"ToTime\",\"args\":[%d]}\n", t)
	}
	for _, t := range []uint32{0, 1, 26214, 65535, 65536, 65536 + 26214, 1 << 31, math.MaxUint32 - 1, math.MaxUint32} {
		for _, reference := range []int64{
			0, 1766707200123456789, zero, zero - 1, 1651762100 * second,
			zero + 65535*second, zero + 65536*second, rollover - 1, rollover, math.MinInt64, math.MaxInt64,
		} {
			fmt.Printf("{\"fn\":\"ToTime32\",\"args\":[%d,%d]}\n", t, reference)
		}
	}
	// Half a period of the 32-bit form away from the reference, one less and
	// one more, in both directions. ToTime32 takes the high 16 bits of the
	// reference as they are; it does not pick the nearer period.
	for _, t := range []uint32{1<<31 - 1, 1 << 31, 1<<31 + 1} {
		for _, reference := range []int64{zero, half, most} {
			fmt.Printf("{\"fn\":\"ToTime32\",\"args\":[%d,%d]}\n", t, reference)
		}
	}
	for _, t := range []uint32{0, math.MaxUint32} {
		for _, reference := range []int64{half, most} {
			fmt.Printf("{\"fn\":\"ToTime32\",\"args\":[%d,%d]}\n", t, reference)
		}
	}
}
