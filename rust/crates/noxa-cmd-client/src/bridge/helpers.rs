//! Small pure helpers shared by several area modules.

use noxa_client_win32::local_offset_minutes;
use serde_json::Value;

use crate::cli::parse_protocol_url;

pub(super) fn parse_json_payload(payload: &Value) -> Value {
    match payload {
        Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| payload.clone()),
        other => other.clone(),
    }
}

pub(super) fn redact_deep_link_target(raw: &str) -> String {
    if let Ok(parsed) = parse_protocol_url(raw) {
        return parsed.server_addr;
    }
    raw.split(['#', '?']).next().unwrap_or("").to_owned()
}

pub(super) fn json_u64(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

pub(super) fn shorten_uid(uid: &str) -> String {
    let mut chars = uid.chars();
    let prefix: String = chars.by_ref().take(12).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

pub(super) fn current_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0)
}

/// Normalizes Unix timestamps given in either seconds or milliseconds to
/// milliseconds, returning `None` for non-positive timestamps.
pub(super) fn normalize_unix_ms(raw: i64) -> Option<i64> {
    if raw <= 0 {
        None
    } else if raw >= 1_000_000_000_000 {
        Some(raw)
    } else {
        raw.checked_mul(1000)
    }
}

/// Formats a Unix millisecond timestamp in local time as `HH:MM` (today) or
/// `YYYY-MM-DD HH:MM` (older days) using Hinnant's civil-from-days algorithm.
pub(super) fn format_unix_ms_timestamp(ms: i64) -> String {
    let local = |ms: i64| {
        let secs = ms.div_euclid(1000);
        secs + local_offset_minutes(secs) * 60
    };
    let secs = local(ms);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let today_days = local(current_unix_ms()).div_euclid(86_400);
    if days == today_days {
        format!("{hour:02}:{minute:02}")
    } else {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if m <= 2 { y + 1 } else { y };
        format!("{y:04}-{m:02}-{d:02} {hour:02}:{minute:02}")
    }
}
