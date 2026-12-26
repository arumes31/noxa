//! The tests of `internal/mediacc/ntp/ntp_test.go`.

use noxa_ntp::{EPOCH_OFFSET, to_ntp, to_ntp32, to_time, to_time32};

const NANOS_PER_SECOND: i64 = 1_000_000_000;
const MILLISECOND: i64 = 1_000_000;
/// 1 January 1900 as Unix nanoseconds.
const ZERO: i64 = -EPOCH_OFFSET * NANOS_PER_SECOND;

// ntp_test.go, with a fixed time in place of `time.Now()`.
#[test]
fn time_survives_the_round_trip() {
    for ts in [1_766_707_200_123_456_789, 0] {
        assert!((ts - to_time(to_ntp(ts))).abs() <= MILLISECOND);
        assert!((ts - to_time32(to_ntp32(ts), ts)).abs() <= MILLISECOND);
    }
}

#[test]
fn ntp_survives_the_round_trip() {
    for ts in [
        0,
        65535,
        16_606_669_245_815_957_503,
        9_487_534_653_230_284_800,
    ] {
        assert_eq!(to_ntp(to_time(ts)), ts);
    }
}

#[test]
fn ntp32_values() {
    // 2022-05-05 14:48:20 UTC.
    let not_so_long_ago = 1_651_762_100 * NANOS_PER_SECOND;
    let seconds = (not_so_long_ago - ZERO) / NANOS_PER_SECOND;
    for (input, expected) in [
        (ZERO, 0),
        (ZERO + NANOS_PER_SECOND, 1 << 16),
        (not_so_long_ago, (seconds as u32 & 0xffff) << 16),
        (ZERO + 400 * MILLISECOND, 26214),
        (ZERO + 1400 * MILLISECOND, (1 << 16) + 26214),
    ] {
        assert_eq!(to_ntp32(input), expected);
    }
}

// Expected values from Go 1.27.5 on amd64, where the conversion wraps.
#[test]
fn out_of_range_times_wrap_like_go() {
    assert_eq!(to_ntp32(i64::MAX), 4_219_731_968);
}
