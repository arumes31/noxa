//! Local time zone offset and display language of the operating system.

/// Offset of local time from UTC in minutes at `unix_secs`, with daylight
/// saving time as it applied then.
// shortcut: UTC outside Windows, read the zone file there when a native Linux client ships
#[must_use]
pub fn local_offset_minutes(unix_secs: i64) -> i64 {
    #[cfg(target_os = "windows")]
    {
        windows_offset_minutes(unix_secs).unwrap_or(0)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = unix_secs;
        0
    }
}

/// Seconds between 1601-01-01 (`FILETIME`) and the Unix epoch.
#[cfg(target_os = "windows")]
const FILETIME_UNIX_SECS: i64 = 11_644_473_600;

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn windows_offset_minutes(unix_secs: i64) -> Option<i64> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{
        FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime,
    };

    let ticks = u64::try_from(
        unix_secs
            .checked_add(FILETIME_UNIX_SECS)?
            .checked_mul(10_000_000)?,
    )
    .ok()?;
    let utc_file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let zero = SYSTEMTIME {
        wYear: 0,
        wMonth: 0,
        wDayOfWeek: 0,
        wDay: 0,
        wHour: 0,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    };
    let (mut utc, mut local) = (zero, zero);
    let mut local_file = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    // SAFETY: every pointer refers to a live, initialized local of the exact
    // type; a null time zone means the zone the user has set.
    let ok = unsafe {
        FileTimeToSystemTime(&utc_file, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0
            && SystemTimeToFileTime(&local, &mut local_file) != 0
    };
    if !ok {
        return None;
    }
    let local_ticks =
        (u64::from(local_file.dwHighDateTime) << 32) | u64::from(local_file.dwLowDateTime);
    let local_secs = i64::try_from(local_ticks / 10_000_000).ok()? - FILETIME_UNIX_SECS;
    Some((local_secs - unix_secs).div_euclid(60))
}

/// Display language of the operating system as far as noXa speaks it: `"de"`
/// for German, otherwise `"en"`.
#[must_use]
pub fn system_language_code() -> &'static str {
    #[cfg(target_os = "windows")]
    #[allow(unsafe_code)]
    let german = {
        // SAFETY: takes no arguments and only returns a language identifier.
        let langid = unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() };
        // The low ten bits hold the primary language; 0x07 is LANG_GERMAN.
        langid & 0x3ff == 0x07
    };
    #[cfg(not(target_os = "windows"))]
    let german = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|v| !v.is_empty()))
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("de"));
    if german { "de" } else { "en" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_is_a_real_time_zone_offset() {
        for secs in [0, 1_750_000_000, 1_767_200_000] {
            let offset = local_offset_minutes(secs);
            assert!((-12 * 60..=14 * 60).contains(&offset), "{offset}");
            assert_eq!(offset % 15, 0);
        }
        assert_eq!(local_offset_minutes(i64::MAX), 0);
        assert!(["de", "en"].contains(&system_language_code()));
    }
}
