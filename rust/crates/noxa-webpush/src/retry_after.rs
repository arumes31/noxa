//! `Retry-After` header parsing matching Go's `parseRetryAfter` (`strconv.Atoi`
//! and `http.ParseTime` across RFC 1123, RFC 850, and ANSIC formats).

use std::time::Duration;

use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};

/// Bounds a push service's `Retry-After` hint (10 minutes).
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(10 * 60);

/// Reads delay-seconds or an HTTP-date from `value`, clamped to
/// `[0, MAX_RETRY_AFTER]`; anything unparseable returns `Duration::ZERO`.
#[must_use]
pub fn parse_retry_after(value: &str, now: OffsetDateTime) -> Duration {
    let value = value.trim();
    if value.is_empty() {
        return Duration::ZERO;
    }
    if let Ok(seconds) = value.parse::<i64>() {
        let clamped = seconds.clamp(0, MAX_RETRY_AFTER.as_secs() as i64) as u64;
        return Duration::from_secs(clamped);
    }
    if let Some(at) = parse_http_time(value) {
        let diff = at - now;
        if diff.is_negative() || diff.is_zero() {
            return Duration::ZERO;
        }
        let max_ns = MAX_RETRY_AFTER.as_nanos() as i128;
        let clamped_ns = diff.whole_nanoseconds().min(max_ns) as u64;
        return Duration::from_nanos(clamped_ns);
    }
    Duration::ZERO
}

fn parse_month(s: &str) -> Option<Month> {
    if s.eq_ignore_ascii_case("Jan") {
        Some(Month::January)
    } else if s.eq_ignore_ascii_case("Feb") {
        Some(Month::February)
    } else if s.eq_ignore_ascii_case("Mar") {
        Some(Month::March)
    } else if s.eq_ignore_ascii_case("Apr") {
        Some(Month::April)
    } else if s.eq_ignore_ascii_case("May") {
        Some(Month::May)
    } else if s.eq_ignore_ascii_case("Jun") {
        Some(Month::June)
    } else if s.eq_ignore_ascii_case("Jul") {
        Some(Month::July)
    } else if s.eq_ignore_ascii_case("Aug") {
        Some(Month::August)
    } else if s.eq_ignore_ascii_case("Sep") {
        Some(Month::September)
    } else if s.eq_ignore_ascii_case("Oct") {
        Some(Month::October)
    } else if s.eq_ignore_ascii_case("Nov") {
        Some(Month::November)
    } else if s.eq_ignore_ascii_case("Dec") {
        Some(Month::December)
    } else {
        None
    }
}

fn is_short_weekday(s: &str) -> bool {
    ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"]
        .iter()
        .any(|d| s.eq_ignore_ascii_case(d))
}

fn is_long_weekday(s: &str) -> bool {
    [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ]
    .iter()
    .any(|d| s.eq_ignore_ascii_case(d))
}

fn parse_two_digits(s: &str) -> Option<u8> {
    if s.len() != 2 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn parse_four_digits(s: &str) -> Option<i32> {
    if s.len() != 4 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn parse_hms(s: &str) -> Option<Time> {
    let mut parts = s.split(':');
    let h = parse_two_digits(parts.next()?)?;
    let m = parse_two_digits(parts.next()?)?;
    let sec = parse_two_digits(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Time::from_hms(h, m, sec).ok()
}

/// Parses the three formats accepted by Go's `net/http.ParseTime`:
/// 1. `http.TimeFormat` (`"Mon, 02 Jan 2006 15:04:05 GMT"`)
/// 2. `time.RFC850` (`"Monday, 02-Jan-06 15:04:05 GMT"`)
/// 3. `time.ANSIC` (`"Mon Jan _2 15:04:05 2006"`)
fn parse_http_time(s: &str) -> Option<OffsetDateTime> {
    parse_rfc1123(s)
        .or_else(|| parse_rfc850(s))
        .or_else(|| parse_ansic(s))
}

fn parse_rfc1123(s: &str) -> Option<OffsetDateTime> {
    // "Mon, 02 Jan 2006 15:04:05 GMT" (exact length 29)
    let (dow, rest) = s.split_once(", ")?;
    if !is_short_weekday(dow) {
        return None;
    }
    let parts: Vec<&str> = rest.split(' ').collect();
    if parts.len() != 5 || parts[4] != "GMT" {
        return None;
    }
    let day = parse_two_digits(parts[0])?;
    let month = parse_month(parts[1])?;
    let year = parse_four_digits(parts[2])?;
    let hms = parse_hms(parts[3])?;
    let date = Date::from_calendar_date(year, month, day).ok()?;
    Some(PrimitiveDateTime::new(date, hms).assume_utc())
}

fn parse_rfc850(s: &str) -> Option<OffsetDateTime> {
    // "Monday, 02-Jan-06 15:04:05 GMT"
    let (dow, rest) = s.split_once(", ")?;
    if !is_long_weekday(dow) {
        return None;
    }
    let parts: Vec<&str> = rest.split(' ').collect();
    if parts.len() != 3 || !matches!(parts[2], "GMT" | "UTC") {
        return None;
    }
    let dmy: Vec<&str> = parts[0].split('-').collect();
    if dmy.len() != 3 {
        return None;
    }
    let day = parse_two_digits(dmy[0])?;
    let month = parse_month(dmy[1])?;
    let yy = parse_two_digits(dmy[2])? as i32;
    let year = if yy >= 69 { 1900 + yy } else { 2000 + yy };
    let hms = parse_hms(parts[1])?;
    let date = Date::from_calendar_date(year, month, day).ok()?;
    Some(PrimitiveDateTime::new(date, hms).assume_utc())
}

fn parse_ansic(s: &str) -> Option<OffsetDateTime> {
    // "Mon Jan _2 15:04:05 2006"
    if s.len() != 24 || !s.is_ascii() {
        return None;
    }
    if &s[3..4] != " " || &s[7..8] != " " || &s[10..11] != " " || &s[19..20] != " " {
        return None;
    }
    if !is_short_weekday(&s[0..3]) {
        return None;
    }
    let month = parse_month(&s[4..7])?;
    let day_str = &s[8..10];
    let day: u8 = if let Some(d) = day_str.strip_prefix(' ') {
        if d.len() == 1 && d.as_bytes()[0].is_ascii_digit() {
            d.parse().ok()?
        } else {
            return None;
        }
    } else {
        parse_two_digits(day_str)?
    };
    let hms = parse_hms(&s[11..19])?;
    let year = parse_four_digits(&s[20..24])?;
    let date = Date::from_calendar_date(year, month, day).ok()?;
    Some(PrimitiveDateTime::new(date, hms).assume_utc())
}
