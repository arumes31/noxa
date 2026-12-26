//! Checked conversions between integer types. Port of `internal/safecast`;
//! error texts are part of the contract and match the Go original, so they
//! name Go's types. Go's `int` is `isize` here.

use std::fmt;

/// Reports that a value cannot be represented by the target type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutOfRange {
    value: String,
    target: &'static str,
}

impl fmt::Display for OutOfRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { value, target } = self;
        write!(
            f,
            "safecast: value out of range: {value} cannot be represented as {target}"
        )
    }
}

impl std::error::Error for OutOfRange {}

fn convert<S, T>(value: S, target: &'static str) -> Result<T, OutOfRange>
where
    S: Copy + fmt::Display,
    T: TryFrom<S>,
{
    T::try_from(value).map_err(|_| OutOfRange {
        value: value.to_string(),
        target,
    })
}

/// Converts `value` to `u32` when it is representable.
pub fn i64_to_u32(value: i64) -> Result<u32, OutOfRange> {
    convert(value, "uint32")
}

/// Converts `value` to `u16` when it is representable.
pub fn i64_to_u16(value: i64) -> Result<u16, OutOfRange> {
    convert(value, "uint16")
}

/// Converts `value` to `i32` when it is representable.
pub fn isize_to_i32(value: isize) -> Result<i32, OutOfRange> {
    convert(value, "int32")
}

/// Converts `value` to `u32` when it is representable.
pub fn isize_to_u32(value: isize) -> Result<u32, OutOfRange> {
    convert(value, "uint32")
}

/// Converts `value` to `u8` when it is representable.
pub fn isize_to_u8(value: isize) -> Result<u8, OutOfRange> {
    convert(value, "uint8")
}

/// Converts `value` to `isize` when it is representable on this platform.
pub fn u32_to_isize(value: u32) -> Result<isize, OutOfRange> {
    convert(value, "int")
}

/// Converts `value` to `u64` when it is representable.
pub fn i64_to_u64(value: i64) -> Result<u64, OutOfRange> {
    convert(value, "uint64")
}

/// Converts `value` to `u32` when it is representable.
pub fn i32_to_u32(value: i32) -> Result<u32, OutOfRange> {
    convert(value, "uint32")
}
