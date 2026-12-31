//! Token-bucket bandwidth limiter and quiet-hours window (port of
//! `internal/filetransfer/ratelimit.go`).

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use time::{Date, Month, OffsetDateTime, UtcOffset};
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
        let secs = parse_posix_tz_offset(tz, unix_secs)?;
        return UtcOffset::from_whole_seconds(secs).ok();
    }

    #[cfg(windows)]
    return OffsetDateTime::from_unix_timestamp(unix_secs)
        .ok()
        .and_then(|at| UtcOffset::local_offset_at(at).ok());
    #[cfg(not(windows))]
    {
        let bytes = std::fs::read("/etc/localtime").ok()?;
        let secs = parse_tzif_offset(&bytes, unix_secs)?;
        UtcOffset::from_whole_seconds(secs).ok()
    }
}

/// Parses an RFC 8536 TZif v1/v2/v3 file and returns the local UTC offset in
/// seconds at `unix_secs`, evaluating the v2/v3 POSIX TZ footer whenever there
/// are no transitions or `unix_secs` is at or after the final transition.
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

    // For TZif v2/v3, skip the v1 payload and read the 64-bit v2 block + footer.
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
            let v2_isutcnt = read_u32(v2, 20)?;
            let v2_isstdcnt = read_u32(v2, 24)?;
            let v2_leapcnt = read_u32(v2, 28)?;
            let tcnt = read_u32(v2, 32)?;
            let tycnt = read_u32(v2, 36)?;
            let v2_charcnt = read_u32(v2, 40)?;
            let v2_body_len = tcnt
                .checked_mul(8)?
                .checked_add(tcnt)?
                .checked_add(tycnt.checked_mul(6)?)?
                .checked_add(v2_charcnt)?
                .checked_add(v2_leapcnt.checked_mul(12)?)?
                .checked_add(v2_isstdcnt)?
                .checked_add(v2_isutcnt)?;
            let footer_tz = v2
                .get(44usize.checked_add(v2_body_len)?..)
                .and_then(|rest| {
                    let after_nl = rest.strip_prefix(b"\n")?;
                    let end = after_nl.iter().position(|&b| b == b'\n')?;
                    let s = std::str::from_utf8(&after_nl[..end]).ok()?.trim();
                    (!s.is_empty()).then_some(s)
                });
            let use_footer = if tcnt == 0 {
                true
            } else {
                let last_off = 44 + (tcnt - 1) * 8;
                let last_t = v2
                    .get(last_off..last_off + 8)
                    .and_then(|s| s.try_into().ok())
                    .map(i64::from_be_bytes)?;
                unix_secs >= last_t
            };
            if use_footer
                && let Some(tz) = footer_tz
                && let Some(offset) = parse_posix_tz_offset(tz, unix_secs)
            {
                return Some(offset);
            }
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

#[derive(Clone, Copy)]
enum PosixDateRule {
    MonthWeekDay { month: u8, week: u8, weekday: u8 },
    JulianNoLeap(u16),
    JulianZeroBased(u16),
}

#[derive(Clone, Copy)]
struct PosixTransition {
    date: PosixDateRule,
    time_secs: i64,
}

fn parse_tz_name(s: &str) -> Option<&str> {
    if let Some(after_open) = s.strip_prefix('<') {
        let (name, rest) = after_open.split_once('>')?;
        if name.is_empty() {
            return None;
        }
        Some(rest)
    } else {
        let len = s.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
        if len == 0 {
            return None;
        }
        Some(&s[len..])
    }
}

/// Parses a signed `[+|-]hh[:mm[:ss]]` duration. When `invert_sign` is true
/// (POSIX zone offsets), `+5`/`5` produces `-5*3600` and `-1` produces `+3600`.
fn parse_hms_duration(s: &str, max_hours: i64, invert_sign: bool) -> Option<(i64, &str)> {
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let end = rest
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b':')
        .count();
    if end == 0 {
        return None;
    }
    let part = &rest[..end];
    let tail = &rest[end..];
    let mut nums = part.split(':');
    let hours: i64 = nums.next()?.parse().ok()?;
    let mins: i64 = match nums.next() {
        Some(m) => m.parse().ok()?,
        None => 0,
    };
    let secs: i64 = match nums.next() {
        Some(sec) => sec.parse().ok()?,
        None => 0,
    };
    if nums.next().is_some()
        || !(0..=max_hours).contains(&hours)
        || !(0..60).contains(&mins)
        || !(0..60).contains(&secs)
    {
        return None;
    }
    let mag = hours
        .checked_mul(3600)?
        .checked_add(mins.checked_mul(60)?)?
        .checked_add(secs)?;
    let signed = if invert_sign {
        if neg { mag } else { -mag }
    } else if neg {
        -mag
    } else {
        mag
    };
    Some((signed, tail))
}

fn parse_posix_transition(s: &str) -> Option<(PosixTransition, &str)> {
    let (date, rest) = if let Some(r) = s.strip_prefix('M') {
        let end = r
            .bytes()
            .take_while(|b| b.is_ascii_digit() || *b == b'.')
            .count();
        let mut parts = r[..end].split('.');
        let month: u8 = parts.next()?.parse().ok()?;
        let week: u8 = parts.next()?.parse().ok()?;
        let weekday: u8 = parts.next()?.parse().ok()?;
        if parts.next().is_some()
            || !(1..=12).contains(&month)
            || !(1..=5).contains(&week)
            || weekday > 6
        {
            return None;
        }
        (
            PosixDateRule::MonthWeekDay {
                month,
                week,
                weekday,
            },
            &r[end..],
        )
    } else if let Some(r) = s.strip_prefix('J') {
        let end = r.bytes().take_while(u8::is_ascii_digit).count();
        let day: u16 = r[..end].parse().ok()?;
        if !(1..=365).contains(&day) {
            return None;
        }
        (PosixDateRule::JulianNoLeap(day), &r[end..])
    } else {
        let end = s.bytes().take_while(u8::is_ascii_digit).count();
        if end == 0 {
            return None;
        }
        let day: u16 = s[..end].parse().ok()?;
        if day > 365 {
            return None;
        }
        (PosixDateRule::JulianZeroBased(day), &s[end..])
    };

    let (time_secs, rest) = if let Some(after_slash) = rest.strip_prefix('/') {
        parse_hms_duration(after_slash, 167, false)?
    } else {
        (2 * 3600, rest)
    };
    Some((PosixTransition { date, time_secs }, rest))
}

fn transition_utc_secs(year: i32, rule: PosixTransition, active_offset_secs: i32) -> Option<i64> {
    let date = match rule.date {
        PosixDateRule::MonthWeekDay {
            month,
            week,
            weekday,
        } => {
            let m = Month::try_from(month).ok()?;
            let first = Date::from_calendar_date(year, m, 1).ok()?;
            let first_wd = first.weekday().number_days_from_sunday();
            let delta = (weekday + 7 - first_wd) % 7;
            let day = 1 + delta + (week - 1) * 7;
            Date::from_calendar_date(year, m, day)
                .or_else(|_| Date::from_calendar_date(year, m, day.saturating_sub(7)))
                .ok()?
        }
        PosixDateRule::JulianNoLeap(day) => {
            let ord = if day <= 59 {
                day
            } else {
                day + u16::from(time::util::is_leap_year(year))
            };
            Date::from_ordinal_date(year, ord).ok()?
        }
        PosixDateRule::JulianZeroBased(day) => {
            let ord = day.checked_add(1)?;
            Date::from_ordinal_date(year, ord).ok()?
        }
    };
    let midnight_utc = date.midnight().assume_utc().unix_timestamp();
    midnight_utc
        .checked_add(rule.time_secs)?
        .checked_sub(i64::from(active_offset_secs))
}

/// Evaluates a POSIX `TZ` string (e.g. `EST5`, `EST5EDT,M3.2.0,M11.1.0`,
/// `CET-1CEST,M3.5.0,M10.5.0/3`, `IST-5:30`, `<+0530>-5:30`) at `unix_secs`
/// and returns the UTC offset in seconds east of Greenwich.
fn parse_posix_tz_offset(tz: &str, unix_secs: i64) -> Option<i32> {
    let rest = parse_tz_name(tz)?;
    let (std_offset_i64, rest) = parse_hms_duration(rest, 24, true)?;
    let std_offset = i32::try_from(std_offset_i64).ok()?;
    if rest.is_empty() {
        return Some(std_offset);
    }

    let rest = parse_tz_name(rest)?;
    let (dst_offset, rest) = if rest
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || c == '+' || c == '-')
    {
        let (off_i64, tail) = parse_hms_duration(rest, 24, true)?;
        (i32::try_from(off_i64).ok()?, tail)
    } else {
        (std_offset.checked_add(3600)?, rest)
    };

    if rest.is_empty() {
        return Some(std_offset);
    }

    let rest = rest.strip_prefix(',')?;
    let (start_rule, rest) = parse_posix_transition(rest)?;
    let rest = rest.strip_prefix(',')?;
    let (end_rule, rest) = parse_posix_transition(rest)?;
    if !rest.is_empty() {
        return None;
    }

    let std_local = unix_secs.checked_add(i64::from(std_offset))?;
    let year = OffsetDateTime::from_unix_timestamp(std_local).ok()?.year();
    let start_utc = transition_utc_secs(year, start_rule, std_offset)?;
    let end_utc = transition_utc_secs(year, end_rule, dst_offset)?;
    let in_dst = if start_utc <= end_utc {
        unix_secs >= start_utc && unix_secs < end_utc
    } else {
        unix_secs >= start_utc || unix_secs < end_utc
    };
    Some(if in_dst { dst_offset } else { std_offset })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc_ts(year: i32, month: Month, day: u8, hour: u8, min: u8, sec: u8) -> i64 {
        Date::from_calendar_date(year, month, day)
            .unwrap()
            .with_hms(hour, min, sec)
            .unwrap()
            .assume_utc()
            .unix_timestamp()
    }

    #[cfg(windows)]
    #[test]
    fn quiet_hours_follow_the_windows_time_zone() {
        if std::env::var_os("TZ").is_some() {
            return;
        }
        for at in [
            utc_ts(2026, Month::January, 15, 12, 0, 0),
            utc_ts(2026, Month::July, 15, 12, 0, 0),
        ] {
            let ask = format!(
                "[int][TimeZoneInfo]::Local.GetUtcOffset([DateTimeOffset]::FromUnixTimeSeconds({at})).TotalSeconds"
            );
            let out = std::process::Command::new("powershell")
                .args(["-NoProfile", "-Command", &ask])
                .output()
                .unwrap();
            let want: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
            assert_eq!(
                local_utc_offset(at).map(UtcOffset::whole_seconds),
                Some(want)
            );
        }
    }

    #[test]
    fn posix_tz_offset_parsing_and_dst_transitions() {
        let winter = utc_ts(2026, Month::January, 15, 12, 0, 0);
        let summer = utc_ts(2026, Month::July, 15, 12, 0, 0);

        assert_eq!(parse_posix_tz_offset("UTC0", winter), Some(0));
        assert_eq!(parse_posix_tz_offset("EST5", winter), Some(-5 * 3600));
        assert_eq!(parse_posix_tz_offset("CET-1CEST", winter), Some(3600));
        assert_eq!(
            parse_posix_tz_offset("IST-5:30", winter),
            Some(5 * 3600 + 30 * 60)
        );
        assert_eq!(
            parse_posix_tz_offset("<+0530>-5:30", winter),
            Some(5 * 3600 + 30 * 60)
        );
        assert_eq!(parse_posix_tz_offset("bad", winter), None);

        // Northern hemisphere DST: EST5EDT,M3.2.0,M11.1.0
        // 2026-03-08 02:00 EST = 07:00 UTC; 2026-11-01 02:00 EDT = 06:00 UTC.
        let tz = "EST5EDT,M3.2.0,M11.1.0";
        assert_eq!(parse_posix_tz_offset(tz, winter), Some(-5 * 3600));
        assert_eq!(parse_posix_tz_offset(tz, summer), Some(-4 * 3600));
        assert_eq!(
            parse_posix_tz_offset(tz, utc_ts(2026, Month::March, 8, 6, 59, 59)),
            Some(-5 * 3600)
        );
        assert_eq!(
            parse_posix_tz_offset(tz, utc_ts(2026, Month::March, 8, 7, 0, 0)),
            Some(-4 * 3600)
        );
        assert_eq!(
            parse_posix_tz_offset(tz, utc_ts(2026, Month::November, 1, 5, 59, 59)),
            Some(-4 * 3600)
        );
        assert_eq!(
            parse_posix_tz_offset(tz, utc_ts(2026, Month::November, 1, 6, 0, 0)),
            Some(-5 * 3600)
        );

        // Southern hemisphere DST: AEST-10AEDT,M10.1.0,M4.1.0/3
        let south = "AEST-10AEDT,M10.1.0,M4.1.0/3";
        assert_eq!(parse_posix_tz_offset(south, winter), Some(11 * 3600));
        assert_eq!(parse_posix_tz_offset(south, summer), Some(10 * 3600));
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
    fn tzif_v2_zero_transitions_evaluates_posix_footer() {
        let mut buf = Vec::new();
        // Minimal v1 block (0 transitions, 1 ttinfo: -5h)
        buf.extend_from_slice(b"TZif2");
        buf.extend_from_slice(&[0u8; 15]);
        buf.extend_from_slice(&0u32.to_be_bytes()); // isutcnt
        buf.extend_from_slice(&0u32.to_be_bytes()); // isstdcnt
        buf.extend_from_slice(&0u32.to_be_bytes()); // leapcnt
        buf.extend_from_slice(&0u32.to_be_bytes()); // timecnt
        buf.extend_from_slice(&1u32.to_be_bytes()); // typecnt
        buf.extend_from_slice(&4u32.to_be_bytes()); // charcnt
        buf.extend_from_slice(&(-5 * 3600i32).to_be_bytes());
        buf.extend_from_slice(&[0, 0]);
        buf.extend_from_slice(b"EST\0");

        // v2 block: 0 transitions, 1 ttinfo (-5h), followed by POSIX TZ footer
        buf.extend_from_slice(b"TZif2");
        buf.extend_from_slice(&[0u8; 15]);
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes()); // timecnt = 0
        buf.extend_from_slice(&1u32.to_be_bytes()); // typecnt = 1
        buf.extend_from_slice(&4u32.to_be_bytes()); // charcnt = 4
        buf.extend_from_slice(&(-5 * 3600i32).to_be_bytes());
        buf.extend_from_slice(&[0, 0]);
        buf.extend_from_slice(b"EST\0");
        buf.extend_from_slice(b"\nEST5EDT,M3.2.0,M11.1.0\n");

        let winter = utc_ts(2026, Month::January, 15, 12, 0, 0);
        let summer = utc_ts(2026, Month::July, 15, 12, 0, 0);
        assert_eq!(parse_tzif_offset(&buf, winter), Some(-5 * 3600));
        assert_eq!(parse_tzif_offset(&buf, summer), Some(-4 * 3600));
    }

    #[test]
    fn local_hour_now_is_valid() {
        let h = local_hour_now();
        assert!((0..=23).contains(&h));
    }
}
