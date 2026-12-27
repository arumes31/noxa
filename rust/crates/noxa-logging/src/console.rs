//! The line zap's console encoder writes for an entry in development.

use std::io::Write;

use crate::{Level, Value, json};

const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;

/// Formats `time_nanos` with timezone offset `offset_secs` as Go's
/// `zapcore.ISO8601TimeEncoder` (`"2006-01-02T15:04:05.000Z0700"`).
fn iso8601(out: &mut Vec<u8>, time_nanos: i64, offset_secs: i32) {
    let sec = time_nanos.div_euclid(NANOS_PER_SEC);
    let nsec = time_nanos.rem_euclid(NANOS_PER_SEC);
    let millis = nsec / 1_000_000;

    let local_sec = sec + i64::from(offset_secs);
    let days = local_sec.div_euclid(SECS_PER_DAY);
    let tod = local_sec.rem_euclid(SECS_PER_DAY);
    let hour = tod / 3_600;
    let minute = (tod % 3_600) / 60;
    let second = tod % 60;

    // Civil date from days since 1970-01-01 (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    write!(
        out,
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}"
    )
    .expect("write");

    if offset_secs == 0 {
        out.push(b'Z');
    } else {
        let mins = offset_secs / 60;
        let sign = if mins < 0 { '-' } else { '+' };
        let abs_mins = mins.unsigned_abs();
        write!(out, "{sign}{:02}{:02}", abs_mins / 60, abs_mins % 60).expect("write");
    }
}

/// The line zap's development console encoder writes for one entry, with its
/// line feed: ISO-8601 timestamp, upper-case level, caller, message and,
/// when there are fields, a spaced JSON object, separated by tabs.
pub fn encode_console(
    level: Level,
    time_nanos: i64,
    offset_secs: i32,
    caller: &[u8],
    message: &[u8],
    fields: &[(&[u8], Value)],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    iso8601(&mut out, time_nanos, offset_secs);
    out.push(b'\t');
    out.extend(level.upper_name().as_bytes());
    if !caller.is_empty() {
        out.push(b'\t');
        out.extend(caller);
    }
    out.push(b'\t');
    out.extend(message);
    if !fields.is_empty() {
        out.extend(b"\t{");
        for (i, (key, val)) in fields.iter().enumerate() {
            if i > 0 {
                out.extend(b", ");
            }
            json::string(&mut out, key);
            out.extend(b": ");
            json::value(&mut out, val);
        }
        out.push(b'}');
    }
    out.push(b'\n');
    out
}
