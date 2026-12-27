//! Signed nanosecond duration with exact Go `time.Duration` parsing and formatting.

use std::fmt;
use std::time::Duration as StdDuration;

/// A signed duration in nanoseconds, matching Go's `time.Duration`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GoDuration(pub i64);

impl GoDuration {
    pub const ZERO: Self = Self(0);
    pub const NANOSECOND: Self = Self(1);
    pub const MICROSECOND: Self = Self(1_000);
    pub const MILLISECOND: Self = Self(1_000_000);
    pub const SECOND: Self = Self(1_000_000_000);
    pub const MINUTE: Self = Self(60 * 1_000_000_000);
    pub const HOUR: Self = Self(3600 * 1_000_000_000);

    pub const fn from_nanos(nanos: i64) -> Self {
        Self(nanos)
    }

    pub const fn from_secs(secs: i64) -> Self {
        Self(secs * Self::SECOND.0)
    }

    pub const fn from_mins(mins: i64) -> Self {
        Self(mins * Self::MINUTE.0)
    }

    pub const fn from_hours(hours: i64) -> Self {
        Self(hours * Self::HOUR.0)
    }

    pub const fn as_nanos(self) -> i64 {
        self.0
    }

    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    pub fn to_std_duration(self) -> Option<StdDuration> {
        u64::try_from(self.0).ok().map(StdDuration::from_nanos)
    }
}

/// Parses a Go `time.ParseDuration` string (e.g. `"30s"`, `"24h"`, `"-1s"`, `"0"`).
pub fn parse_go_duration(orig: &str) -> Result<GoDuration, String> {
    let mut s = orig;
    let mut neg = false;
    if let Some(rest) = s.strip_prefix('-') {
        neg = true;
        s = rest;
    } else if let Some(rest) = s.strip_prefix('+') {
        s = rest;
    }
    if s == "0" {
        return Ok(GoDuration::ZERO);
    }
    if s.is_empty() {
        return Err(format!("time: invalid duration {orig:?}"));
    }

    let mut d: u64 = 0;
    while !s.is_empty() {
        let mut f: u64 = 0;
        let mut scale: f64 = 1.0;

        if !(s.starts_with('.') || s.as_bytes()[0].is_ascii_digit()) {
            return Err(format!("time: invalid duration {orig:?}"));
        }

        let pl = s.len();
        let (mut v, rest) =
            leading_int(s).ok_or_else(|| format!("time: invalid duration {orig:?}"))?;
        s = rest;
        let pre = pl != s.len();

        let mut post = false;
        if let Some(after_dot) = s.strip_prefix('.') {
            let pl2 = after_dot.len();
            let (frac_val, frac_scale, rest2) = leading_fraction(after_dot);
            f = frac_val;
            scale = frac_scale;
            s = rest2;
            post = pl2 != s.len();
        }
        if !pre && !post {
            return Err(format!("time: invalid duration {orig:?}"));
        }

        let unit_end = s
            .find(|c: char| c == '.' || c.is_ascii_digit())
            .unwrap_or(s.len());
        let u = &s[..unit_end];
        if u.is_empty() {
            return Err(format!("time: missing unit in duration {orig:?}"));
        }
        let unit: u64 = match u {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60 * 1_000_000_000,
            "h" => 3600 * 1_000_000_000,
            _ => return Err(format!("time: unknown unit {u:?} in duration {orig:?}")),
        };
        s = &s[unit_end..];

        if v > (1u64 << 63) / unit {
            return Err(format!("time: invalid duration {orig:?}"));
        }
        v *= unit;
        if f > 0 {
            v = v.saturating_add(((f as f64) * ((unit as f64) / scale)) as u64);
            if v > (1u64 << 63) {
                return Err(format!("time: invalid duration {orig:?}"));
            }
        }
        d = d.saturating_add(v);
        if d > (1u64 << 63) {
            return Err(format!("time: invalid duration {orig:?}"));
        }
    }

    if neg {
        if d == (1u64 << 63) {
            return Ok(GoDuration(i64::MIN));
        }
        return Ok(GoDuration(-(d as i64)));
    }
    if d > i64::MAX as u64 {
        return Err(format!("time: invalid duration {orig:?}"));
    }
    Ok(GoDuration(d as i64))
}

fn leading_int(s: &str) -> Option<(u64, &str)> {
    let mut x: u64 = 0;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if !c.is_ascii_digit() {
            break;
        }
        if x > (1u64 << 63) / 10 {
            return None;
        }
        x = x * 10 + u64::from(c - b'0');
        if x > (1u64 << 63) {
            return None;
        }
        i += 1;
    }
    Some((x, &s[i..]))
}

fn leading_fraction(s: &str) -> (u64, f64, &str) {
    let mut x: u64 = 0;
    let mut scale: f64 = 1.0;
    let mut overflow = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if !c.is_ascii_digit() {
            break;
        }
        if overflow {
            i += 1;
            continue;
        }
        if x > (1u64 << 63) / 10 {
            overflow = true;
            i += 1;
            continue;
        }
        let y = x * 10 + u64::from(c - b'0');
        if y > (1u64 << 63) {
            overflow = true;
            i += 1;
            continue;
        }
        x = y;
        scale *= 10.0;
        i += 1;
    }
    (x, scale, &s[i..])
}

/// Exact Go `time.Duration.String()` formatting.
impl fmt::Display for GoDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0u8; 32];
        let mut w = buf.len();
        let neg = self.0 < 0;
        let mut u: u64 = self.0.unsigned_abs();

        if u < 1_000_000_000 {
            w -= 1;
            buf[w] = b's';
            let prec = if u == 0 {
                return f.write_str("0s");
            } else if u < 1_000 {
                w -= 1;
                buf[w] = b'n';
                0
            } else if u < 1_000_000 {
                // U+00B5 micro sign in UTF-8: 0xC2 0xB5
                w -= 1;
                buf[w] = 0xB5;
                w -= 1;
                buf[w] = 0xC2;
                3
            } else {
                w -= 1;
                buf[w] = b'm';
                6
            };
            (w, u) = fmt_frac(&mut buf, w, u, prec);
            w = fmt_int(&mut buf, w, u);
        } else {
            w -= 1;
            buf[w] = b's';
            (w, u) = fmt_frac(&mut buf, w, u, 9);
            w = fmt_int(&mut buf, w, u % 60);
            u /= 60;
            if u > 0 {
                w -= 1;
                buf[w] = b'm';
                w = fmt_int(&mut buf, w, u % 60);
                u /= 60;
                if u > 0 {
                    w -= 1;
                    buf[w] = b'h';
                    w = fmt_int(&mut buf, w, u);
                }
            }
        }
        if neg {
            w -= 1;
            buf[w] = b'-';
        }
        let s = std::str::from_utf8(&buf[w..]).expect("valid utf8 duration");
        f.write_str(s)
    }
}

fn fmt_frac(buf: &mut [u8], mut w: usize, mut v: u64, prec: usize) -> (usize, u64) {
    let mut print = false;
    for _ in 0..prec {
        let digit = v % 10;
        print = print || digit != 0;
        if print {
            w -= 1;
            buf[w] = (digit as u8) + b'0';
        }
        v /= 10;
    }
    if print {
        w -= 1;
        buf[w] = b'.';
    }
    (w, v)
}

fn fmt_int(buf: &mut [u8], mut w: usize, mut v: u64) -> usize {
    if v == 0 {
        w -= 1;
        buf[w] = b'0';
    } else {
        while v > 0 {
            w -= 1;
            buf[w] = ((v % 10) as u8) + b'0';
            v /= 10;
        }
    }
    w
}
