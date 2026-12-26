//! Go's `time` behaviour that ported code must keep exactly.
//!
//! Each function names the Go function it follows. [`Time`] is a
//! `time.Time` without a monotonic clock reading and without a location:
//! a count of seconds from 1 January of the year 1 and the nanoseconds
//! within the second. Unix nanoseconds in an `i64` hold the years 1678 to
//! 2262 only, and Go's zero time is outside them.

const NANOS_PER_SECOND: i64 = 1_000_000_000;
/// Seconds from 1 January of the year 1 to 1 January 1970.
const UNIX_TO_INTERNAL: i64 = 62_135_596_800;

/// A point in time with nanosecond precision. The default is Go's zero time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Time {
    /// Seconds since 1 January of the year 1.
    sec: i64,
    nsec: i32,
}

impl Time {
    /// `time.Unix`: `nsec` nanoseconds after `sec` seconds since 1 January
    /// 1970. `nsec` may be outside a second, and as in Go seconds beyond the
    /// range of `i64` wrap.
    pub const fn from_unix(sec: i64, nsec: i64) -> Self {
        Self {
            sec: sec
                .wrapping_add(nsec.div_euclid(NANOS_PER_SECOND))
                .wrapping_add(UNIX_TO_INTERNAL),
            nsec: nsec.rem_euclid(NANOS_PER_SECOND) as i32,
        }
    }

    /// `Time.Add` of a duration in nanoseconds. At the ends of the range the
    /// seconds stop, at the largest `i64` and at its negative, and the
    /// nanoseconds go on.
    #[must_use]
    pub const fn add(self, nanos: i64) -> Self {
        let mut seconds = nanos / NANOS_PER_SECOND;
        let mut nsec = self.nsec + (nanos % NANOS_PER_SECOND) as i32;
        if nsec >= NANOS_PER_SECOND as i32 {
            seconds += 1;
            nsec -= NANOS_PER_SECOND as i32;
        } else if nsec < 0 {
            seconds -= 1;
            nsec += NANOS_PER_SECOND as i32;
        }
        let sec = match self.sec.checked_add(seconds) {
            Some(sec) => sec,
            None if seconds > 0 => i64::MAX,
            None => -i64::MAX,
        };
        Self { sec, nsec }
    }

    /// `Time.Sub`: the nanoseconds from `earlier` to `self`. A difference
    /// that does not fit stops at the largest or the smallest `i64`.
    pub const fn sub(self, earlier: Self) -> i64 {
        let nanos = (self.sec as i128 - earlier.sec as i128) * NANOS_PER_SECOND as i128
            + (self.nsec as i128 - earlier.nsec as i128);
        if nanos > i64::MAX as i128 {
            i64::MAX
        } else if nanos < i64::MIN as i128 {
            i64::MIN
        } else {
            nanos as i64
        }
    }

    /// `Time.IsZero`.
    pub const fn is_zero(self) -> bool {
        self.sec == 0 && self.nsec == 0
    }

    /// `Time.Unix`: seconds since 1 January 1970.
    pub const fn unix(self) -> i64 {
        self.sec.wrapping_sub(UNIX_TO_INTERNAL)
    }

    /// `Time.Nanosecond`: the nanoseconds within the second.
    pub const fn nanosecond(self) -> i32 {
        self.nsec
    }

    /// `Time.UnixNano`. As in Go it wraps for a time outside the years 1678
    /// to 2262, such as the zero time.
    pub const fn unix_nano(self) -> i64 {
        self.unix()
            .wrapping_mul(NANOS_PER_SECOND)
            .wrapping_add(self.nsec as i64)
    }
}
