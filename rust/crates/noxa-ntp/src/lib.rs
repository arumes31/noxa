// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

//! Conversion between points in time and NTP timestamps stored in a `u64`.
//! Port of `internal/mediacc/ntp`. A point in time is its Unix time in
//! nanoseconds, which is all the Go original reads from a `time.Time`.

/// Seconds from 1 January 1900 to 1 January 1970.
pub const EPOCH_OFFSET: i64 = 2_208_988_800;
const NANOS_PER_SECOND: i64 = 1_000_000_000;

/// Go's `uint32(f)` as the amd64 compiler does it: through a 64-bit integer,
/// which is the minimum when `f` is out of its range, and then cut to 32 bits.
/// Times before 1900 and after 7 February 2036 get here out of range.
fn go_u32(f: f64) -> u32 {
    let wide = if f >= -(i64::MIN as f64) {
        i64::MIN
    } else {
        f as i64
    };
    wide as u32
}

/// Converts a time to an NTP timestamp.
pub fn to_ntp(unix_nanos: i64) -> u64 {
    // Seconds since 1 January 1900.
    let s = unix_nanos as f64 / 1_000_000_000.0 + EPOCH_OFFSET as f64;
    // The higher 32 bits are the integer part, the lower 32 the fraction.
    let integer_part = go_u32(s);
    let fractional_part = go_u32((s - f64::from(integer_part)) * f64::from(u32::MAX));
    u64::from(integer_part) << 32 | u64::from(fractional_part)
}

/// Converts a time to a 32-bit NTP timestamp: the middle bits of [`to_ntp`].
pub fn to_ntp32(unix_nanos: i64) -> u32 {
    (to_ntp(unix_nanos) >> 16) as u32
}

/// Converts an NTP timestamp to a time.
pub fn to_time(t: u64) -> i64 {
    let seconds = (t >> 32) as i64;
    let fractional = f64::from(t as u32) / f64::from(u32::MAX);
    seconds * NANOS_PER_SECOND + (fractional * 1e9) as i64 - EPOCH_OFFSET * NANOS_PER_SECOND
}

/// Converts a 32-bit NTP timestamp to a time, taking the highest 16 bits
/// from `reference`. The lowest 16 bits are not recovered.
pub fn to_time32(t: u32, reference_unix_nanos: i64) -> i64 {
    let reference = to_ntp(reference_unix_nanos) & 0xFFFF_0000_0000_0000;
    to_time(u64::from(t) << 16 | reference)
}
