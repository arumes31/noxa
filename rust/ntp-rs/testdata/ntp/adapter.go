// Package ntp is the rust-anything adapter for internal/mediacc/ntp. The
// bridge cannot carry time.Time, so every export is repeated here with the
// time as Unix nanoseconds. It converts types and does nothing else.
package ntp

import (
	"time"

	"noxa/internal/mediacc/ntp"
)

// ToNTP is ntp.ToNTP.
func ToNTP(unixNano int64) uint64 {
	return ntp.ToNTP(time.Unix(0, unixNano))
}

// ToNTP32 is ntp.ToNTP32.
func ToNTP32(unixNano int64) uint32 {
	return ntp.ToNTP32(time.Unix(0, unixNano))
}

// ToTime is ntp.ToTime.
func ToTime(t uint64) int64 {
	return ntp.ToTime(t).UnixNano()
}

// ToTime32 is ntp.ToTime32.
func ToTime32(t uint32, referenceUnixNano int64) int64 {
	return ntp.ToTime32(t, time.Unix(0, referenceUnixNano)).UnixNano()
}
