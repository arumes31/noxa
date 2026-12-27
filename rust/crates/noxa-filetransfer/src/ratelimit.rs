//! Token-bucket bandwidth limiter and quiet-hours window (port of
//! `internal/filetransfer/ratelimit.go`).

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use time::{OffsetDateTime, UtcOffset};
use tokio::sync::watch;

/// Reports whether `hour` falls inside `[start, end)`.
///
/// Equal bounds disable the window; `start > end` wraps past midnight
/// (e.g. `22 -> 6`). Out-of-range bounds (`< 0` or `> 23`) disable the window.
#[must_use]
pub fn in_quiet_hours(hour: i32, start: i32, end: i32) -> bool {
    if start == end || !(0..=23).contains(&start) || !(0..=23).contains(&end) {
        return false;
    }
    if start < end {
        hour >= start && hour < end
    } else {
        hour >= start || hour < end
    }
}

struct BucketState {
    tokens: f64,
    last: Instant,
}

/// Paces byte flow to at most `bytes_per_sec` (unlimited when `bytes_per_sec <= 0`).
pub struct RateLimiter {
    bytes_per_sec: f64,
    burst: f64,
    state: Mutex<BucketState>,
}

impl RateLimiter {
    /// Creates a limiter for `kbps` KiB/s (`<= 0` = unlimited).
    #[must_use]
    pub fn new(kbps: i32) -> Self {
        if kbps <= 0 {
            return Self {
                bytes_per_sec: 0.0,
                burst: 0.0,
                state: Mutex::new(BucketState {
                    tokens: 0.0,
                    last: Instant::now(),
                }),
            };
        }
        let rate = f64::from(kbps) * 1024.0;
        Self {
            bytes_per_sec: rate,
            burst: rate,
            state: Mutex::new(BucketState {
                tokens: rate,
                last: Instant::now(),
            }),
        }
    }

    /// Returns whether this limiter is unlimited.
    #[must_use]
    pub fn is_unlimited(&self) -> bool {
        self.bytes_per_sec <= 0.0
    }

    /// Waits until `n` bytes are permitted (`true`) or `cancel` signals (`false`).
    pub async fn wait(&self, n: usize, cancel: &mut watch::Receiver<bool>) -> bool {
        if self.bytes_per_sec <= 0.0 || n == 0 {
            return true;
        }
        let mut remaining = n as f64;
        while remaining > 0.0 {
            if *cancel.borrow() {
                return false;
            }
            {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                st.tokens +=
                    now.saturating_duration_since(st.last).as_secs_f64() * self.bytes_per_sec;
                if st.tokens > self.burst {
                    st.tokens = self.burst;
                }
                st.last = now;
                if st.tokens > 0.0 {
                    let take = st.tokens.min(remaining);
                    st.tokens -= take;
                    remaining -= take;
                }
            }
            if remaining <= 0.0 {
                return true;
            }
            let secs = remaining / self.bytes_per_sec;
            let delay = Duration::from_secs_f64(secs)
                .saturating_add(Duration::from_millis(1))
                .min(Duration::from_millis(100));
            tokio::select! {
                biased;
                _ = wait_true(cancel) => return false,
                _ = tokio::time::sleep(delay) => {}
            }
        }
        true
    }
}

async fn wait_true(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&v| v).await;
}

/// Returns the current local wall-clock hour (`0..=23`), falling back to UTC
/// when the host timezone cannot be determined.
///
/// Uses pure-safe TZif (`/etc/localtime` / `$TZ`) and POSIX `TZ` parsing so it
/// works accurately inside multi-threaded Tokio runtimes on Unix (where
/// `time::OffsetDateTime::now_local` returns `IndeterminateOffset`) without
/// `unsafe` code or extra crates.
#[must_use]
pub fn local_hour_now() -> i32 {
    let now = OffsetDateTime::now_utc();
    let offset = local_utc_offset(now.unix_timestamp()).unwrap_or(UtcOffset::UTC);
    i32::from(now.to_offset(offset).hour())
}

fn local_utc_offset(unix_secs: i64) -> Option<UtcOffset> {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim();
        if tz.is_empty() || tz.eq_ignore_ascii_case("UTC") || tz.eq_ignore_ascii_case("GMT") {
            return Some(UtcOffset::UTC);
        }
        if let Some(rest) = tz.strip_prefix(':') {
            let bytes = if rest.is_empty() {
                std::fs::read("/etc/localtime").ok()?
            } else if Path::new(rest).is_absolute() {
                std::fs::read(rest).ok()?
            } else if !rest.contains("..") {
                std::fs::read(Path::new("/usr/share/zoneinfo").join(rest)).ok()?
            } else {
                return None;
            };
            let secs = parse_tzif_offset(&bytes, unix_secs)?;
            return UtcOffset::from_whole_seconds(secs).ok();
        }
        if tz.starts_with('/') {
            let bytes = std::fs::read(tz).ok()?;
            let secs = parse_tzif_offset(&bytes, unix_secs)?;
            return UtcOffset::from_whole_seconds(secs).ok();
        }
        if !tz.contains("..")
            && let Ok(bytes) = std::fs::read(Path::new("/usr/share/zoneinfo").join(tz))
            && let Some(secs) = parse_tzif_offset(&bytes, unix_secs)
        {
            return UtcOffset::from_whole_seconds(secs).ok();
        }
        let secs = parse_posix_tz_offset(tz)?;
        return UtcOffset::from_whole_seconds(secs).ok();
    }

    let bytes = std::fs::read("/etc/localtime").ok()?;
    let secs = parse_tzif_offset(&bytes, unix_secs)?;
    UtcOffset::from_whole_seconds(secs).ok()
}

/// Parses an RFC 8536 TZif v1/v2/v3 file and returns the local UTC offset in
/// seconds at `unix_secs`.
fn parse_tzif_offset(data: &[u8], unix_secs: i64) -> Option<i32> {
    if data.len() < 44 || &data[0..4] != b"TZif" {
        return None;
    }
    let version = data[4];
    let read_u32 = |buf: &[u8], off: usize| -> Option<usize> {
        let arr: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
        usize::try_from(u32::from_be_bytes(arr)).ok()
    };
    let isutcnt = read_u32(data, 20)?;
    let isstdcnt = read_u32(data, 24)?;
    let leapcnt = read_u32(data, 28)?;
    let timecnt = read_u32(data, 32)?;
    let typecnt = read_u32(data, 36)?;
    let charcnt = read_u32(data, 40)?;

    // For TZif v2/v3, skip the v1 payload and read the 64-bit v2 block.
    if matches!(version, b'2' | b'3' | b'4') {
        let v1_body = timecnt
            .checked_mul(4)?
            .checked_add(timecnt)?
            .checked_add(typecnt.checked_mul(6)?)?
            .checked_add(charcnt)?
            .checked_add(leapcnt.checked_mul(8)?)?
            .checked_add(isstdcnt)?
            .checked_add(isutcnt)?;
        let v2_start = 44usize.checked_add(v1_body)?;
        let v2 = data.get(v2_start..)?;
        if v2.len() >= 44 && &v2[0..4] == b"TZif" {
            let tcnt = read_u32(v2, 32)?;
            let tycnt = read_u32(v2, 36)?;
            return eval_tzif_block(&v2[44..], tcnt, tycnt, 8, unix_secs);
        }
    }

    eval_tzif_block(&data[44..], timecnt, typecnt, 4, unix_secs)
}

fn eval_tzif_block(
    body: &[u8],
    timecnt: usize,
    typecnt: usize,
    time_width: usize,
    unix_secs: i64,
) -> Option<i32> {
    if typecnt == 0 {
        return None;
    }
    let times_len = timecnt.checked_mul(time_width)?;
    let types_off = times_len;
    let ttinfo_off = types_off.checked_add(timecnt)?;
    let ttinfo_end = ttinfo_off.checked_add(typecnt.checked_mul(6)?)?;
    if body.len() < ttinfo_end {
        return None;
    }

    let chosen_type: usize = if timecnt == 0 {
        0
    } else {
        // Binary search for the last transition <= unix_secs.
        let mut lo = 0usize;
        let mut hi = timecnt;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let off = mid * time_width;
            let t = if time_width == 8 {
                let arr: [u8; 8] = body[off..off + 8].try_into().ok()?;
                i64::from_be_bytes(arr)
            } else {
                let arr: [u8; 4] = body[off..off + 4].try_into().ok()?;
                i64::from(i32::from_be_bytes(arr))
            };
            if t <= unix_secs {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == 0 {
            0
        } else {
            usize::from(body[types_off + lo - 1])
        }
    };

    if chosen_type >= typecnt {
        return None;
    }
    let off = ttinfo_off + chosen_type * 6;
    let arr: [u8; 4] = body[off..off + 4].try_into().ok()?;
    Some(i32::from_be_bytes(arr))
}

/// Parses the base standard UTC offset from a POSIX `TZ` string (e.g. `EST5`,
/// `CET-1`, `IST-5:30`, `<+0530>-5:30`). POSIX sign is inverted from ISO-8601.
fn parse_posix_tz_offset(tz: &str) -> Option<i32> {
    let rest = if let Some(after_open) = tz.strip_prefix('<') {
        after_open.split_once('>')?.1
    } else {
        let idx = tz.find(|c: char| c.is_ascii_digit() || c == '+' || c == '-')?;
        if idx == 0 {
            return None;
        }
        &tz[idx..]
    };
    let (sign, rest) = if let Some(r) = rest.strip_prefix('-') {
        (1i32, r) // POSIX `-1` means UTC+1
    } else if let Some(r) = rest.strip_prefix('+') {
        (-1i32, r)
    } else {
        (-1i32, rest)
    };
    let offset_part = rest
        .split(|c: char| !c.is_ascii_digit() && c != ':')
        .next()?;
    if offset_part.is_empty() {
        return None;
    }
    let mut nums = offset_part.split(':');
    let hours: i32 = nums.next()?.parse().ok()?;
    let mins: i32 = match nums.next() {
        Some(m) => m.parse().ok()?,
        None => 0,
    };
    let secs: i32 = match nums.next() {
        Some(s) => s.parse().ok()?,
        None => 0,
    };
    if nums.next().is_some() || !(0..=24).contains(&hours) || mins >= 60 || secs >= 60 {
        return None;
    }
    let total = hours
        .checked_mul(3600)?
        .checked_add(mins.checked_mul(60)?)?
        .checked_add(secs)?;
    total.checked_mul(sign)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_tz_offset_parsing() {
        assert_eq!(parse_posix_tz_offset("UTC0"), Some(0));
        assert_eq!(parse_posix_tz_offset("EST5"), Some(-5 * 3600));
        assert_eq!(
            parse_posix_tz_offset("EST5EDT,M3.2.0,M11.1.0"),
            Some(-5 * 3600)
        );
        assert_eq!(parse_posix_tz_offset("CET-1CEST"), Some(3600));
        assert_eq!(parse_posix_tz_offset("IST-5:30"), Some(5 * 3600 + 30 * 60));
        assert_eq!(
            parse_posix_tz_offset("<+0530>-5:30"),
            Some(5 * 3600 + 30 * 60)
        );
        assert_eq!(parse_posix_tz_offset("bad"), None);
    }

    #[test]
    fn tzif_v2_transition_lookup() {
        let mut buf = Vec::new();
        // Minimal v1 header (0 transitions, 1 ttinfo: +0s)
        buf.extend_from_slice(b"TZif2");
        buf.extend_from_slice(&[0u8; 15]);
        buf.extend_from_slice(&0u32.to_be_bytes()); // isutcnt
        buf.extend_from_slice(&0u32.to_be_bytes()); // isstdcnt
        buf.extend_from_slice(&0u32.to_be_bytes()); // leapcnt
        buf.extend_from_slice(&0u32.to_be_bytes()); // timecnt
        buf.extend_from_slice(&1u32.to_be_bytes()); // typecnt
        buf.extend_from_slice(&4u32.to_be_bytes()); // charcnt
        buf.extend_from_slice(&0i32.to_be_bytes());
        buf.extend_from_slice(&[0, 0]);
        buf.extend_from_slice(b"UTC\0");

        // v2 header: 2 transitions (t=1000 -> +3600, t=2000 -> +7200)
        buf.extend_from_slice(b"TZif2");
        buf.extend_from_slice(&[0u8; 15]);
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&2u32.to_be_bytes()); // timecnt = 2
        buf.extend_from_slice(&2u32.to_be_bytes()); // typecnt = 2
        buf.extend_from_slice(&4u32.to_be_bytes()); // charcnt = 4
        buf.extend_from_slice(&1000i64.to_be_bytes());
        buf.extend_from_slice(&2000i64.to_be_bytes());
        buf.extend_from_slice(&[0u8, 1u8]); // transition indices
        buf.extend_from_slice(&3600i32.to_be_bytes());
        buf.extend_from_slice(&[0, 0]);
        buf.extend_from_slice(&7200i32.to_be_bytes());
        buf.extend_from_slice(&[1, 0]);
        buf.extend_from_slice(b"CET\0");

        assert_eq!(parse_tzif_offset(&buf, 500), Some(3600));
        assert_eq!(parse_tzif_offset(&buf, 1000), Some(3600));
        assert_eq!(parse_tzif_offset(&buf, 1999), Some(3600));
        assert_eq!(parse_tzif_offset(&buf, 2000), Some(7200));
        assert_eq!(parse_tzif_offset(&buf, 9_999_999), Some(7200));
    }

    #[test]
    fn local_hour_now_is_valid() {
        let h = local_hour_now();
        assert!((0..=23).contains(&h));
    }
}
