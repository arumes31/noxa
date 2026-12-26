//! Adapter between the rust-anything bridge and `noxa_safecast`.
//! The port itself lives in `rust/crates/noxa-safecast`.
//!
//! The bridge carries every Go integer but `uint64` as `i64`; the recorder
//! only passes values that fit the Go parameter type.

#![forbid(unsafe_code)]

use noxa_safecast as safecast;

/// A bridge argument in the width of the Go parameter.
fn arg<T: TryFrom<i64>>(value: i64) -> Result<T, String> {
    T::try_from(value).map_err(|_| format!("bridge: {value} does not fit the parameter type"))
}

/// A result in the bridge's width, and the error as Go's text.
fn out<T: Into<i64>>(result: Result<T, safecast::OutOfRange>) -> Result<i64, String> {
    result.map(Into::into).map_err(|e| e.to_string())
}

/// Port of `Int64ToUint32` (`internal/safecast/safecast.go:14`).
pub fn int64_to_uint32(value: i64) -> Result<i64, String> {
    out(safecast::i64_to_u32(value))
}

/// Port of `Int64ToUint16` (`internal/safecast/safecast.go:22`).
pub fn int64_to_uint16(value: i64) -> Result<i64, String> {
    out(safecast::i64_to_u16(value))
}

/// Port of `IntToInt32` (`internal/safecast/safecast.go:30`).
pub fn int_to_int32(value: i64) -> Result<i64, String> {
    out(safecast::isize_to_i32(arg(value)?))
}

/// Port of `IntToUint32` (`internal/safecast/safecast.go:39`).
pub fn int_to_uint32(value: i64) -> Result<i64, String> {
    out(safecast::isize_to_u32(arg(value)?))
}

/// Port of `IntToUint8` (`internal/safecast/safecast.go:44`).
pub fn int_to_uint8(value: i64) -> Result<i64, String> {
    out(safecast::isize_to_u8(arg(value)?))
}

/// Port of `Uint32ToInt` (`internal/safecast/safecast.go:52`).
pub fn uint32_to_int(value: i64) -> Result<i64, String> {
    // `isize` is at most 64 bits wide on every target Rust has.
    out(safecast::u32_to_isize(arg(value)?).map(|v| v as i64))
}

/// Port of `Int64ToUint64` (`internal/safecast/safecast.go:60`).
pub fn int64_to_uint64(value: i64) -> Result<u64, String> {
    safecast::i64_to_u64(value).map_err(|e| e.to_string())
}

/// Port of `Int32ToUint32` (`internal/safecast/safecast.go:68`).
pub fn int32_to_uint32(value: i64) -> Result<i64, String> {
    out(safecast::i32_to_u32(arg(value)?))
}
