//! Adapter between the rust-anything bridge and `noxa_ntp`.
//! The port itself lives in `rust/crates/noxa-ntp`.
//!
//! The Go side of the bridge is `testdata/ntp`, which repeats every export
//! of `internal/mediacc/ntp` with a time as Unix nanoseconds, because the
//! bridge cannot carry `time.Time`. The bridge carries a Go `uint32` as
//! `i64`; the recorder only passes values that fit.

#![forbid(unsafe_code)]

/// Port of `ToNTP` (`ntp/adapter.go:13`).
pub fn to_ntp(unix_nano: i64) -> Result<u64, String> {
    Ok(noxa_ntp::to_ntp(unix_nano))
}

/// Port of `ToNTP32` (`ntp/adapter.go:18`).
pub fn to_ntp32(unix_nano: i64) -> Result<i64, String> {
    Ok(noxa_ntp::to_ntp32(unix_nano).into())
}

/// Port of `ToTime` (`ntp/adapter.go:23`).
pub fn to_time(t: u64) -> Result<i64, String> {
    Ok(noxa_ntp::to_time(t))
}

/// Port of `ToTime32` (`ntp/adapter.go:28`).
pub fn to_time32(t: i64, reference_unix_nano: i64) -> Result<i64, String> {
    let t = u32::try_from(t).map_err(|_| format!("bridge: {t} does not fit uint32"))?;
    Ok(noxa_ntp::to_time32(t, reference_unix_nano))
}
