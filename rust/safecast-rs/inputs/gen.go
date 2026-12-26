//go:build ignore

// gen prints the hand-picked inputs for the safecast port, one call per line:
//
//	go run rust/safecast-rs/inputs/gen.go > rust/safecast-rs/inputs/own.jsonl
package main

import (
	"fmt"
	"math"
)

func emit(fn string, values ...int64) {
	for _, v := range values {
		fmt.Printf("{\"fn\":%q,\"args\":[%d]}\n", fn, v)
	}
}

func main() {
	// Around zero, around every limit the package compares with, and the
	// values of safecast_test.go (42, 1234, 123456 and the limits).
	int64s := []int64{
		math.MinInt64, math.MinInt64 + 1, math.MinInt32 - 1, math.MinInt32, math.MinInt32 + 1,
		-65536, -256, -2, -1, 0, 1, 2, 42, 254, 255, 256, 257, 1234,
		math.MaxUint16 - 1, math.MaxUint16, math.MaxUint16 + 1, 123456,
		math.MaxInt32 - 1, math.MaxInt32, math.MaxInt32 + 1,
		math.MaxUint32 - 1, math.MaxUint32, math.MaxUint32 + 1,
		math.MaxInt64 - 1, math.MaxInt64,
	}
	for _, fn := range []string{"Int64ToUint32", "Int64ToUint16", "IntToInt32", "IntToUint32", "IntToUint8", "Int64ToUint64"} {
		emit(fn, int64s...)
	}
	// The parameter types of the last two bound what can be passed at all.
	for _, v := range int64s {
		if v >= 0 && v <= math.MaxUint32 {
			emit("Uint32ToInt", v)
		}
		if v >= math.MinInt32 && v <= math.MaxInt32 {
			emit("Int32ToUint32", v)
		}
	}
}
