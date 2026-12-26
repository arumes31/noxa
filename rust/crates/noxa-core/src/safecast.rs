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

#[cfg(test)]
mod tests {
    use super::*;

    fn text<T: fmt::Debug>(result: Result<T, OutOfRange>) -> String {
        result.unwrap_err().to_string()
    }

    // The tables of safecast_test.go; the error texts come from Go 1.27.5.
    #[test]
    fn i64_to_u32_bounds() {
        assert_eq!(i64_to_u32(0), Ok(0));
        assert_eq!(i64_to_u32(i64::from(u32::MAX)), Ok(u32::MAX));
        assert_eq!(
            text(i64_to_u32(-1)),
            "safecast: value out of range: -1 cannot be represented as uint32"
        );
        assert_eq!(
            text(i64_to_u32(i64::from(u32::MAX) + 1)),
            "safecast: value out of range: 4294967296 cannot be represented as uint32"
        );
    }

    #[test]
    fn i64_to_u16_bounds() {
        assert_eq!(i64_to_u16(0), Ok(0));
        assert_eq!(i64_to_u16(i64::from(u16::MAX)), Ok(u16::MAX));
        assert_eq!(
            text(i64_to_u16(-1)),
            "safecast: value out of range: -1 cannot be represented as uint16"
        );
        assert_eq!(
            text(i64_to_u16(i64::from(u16::MAX) + 1)),
            "safecast: value out of range: 65536 cannot be represented as uint16"
        );
    }

    #[test]
    fn isize_to_i32_bounds() {
        assert_eq!(isize_to_i32(i32::MIN as isize), Ok(i32::MIN));
        assert_eq!(isize_to_i32(i32::MAX as isize), Ok(i32::MAX));
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(
                text(isize_to_i32(i32::MIN as isize - 1)),
                "safecast: value out of range: -2147483649 cannot be represented as int32"
            );
            assert_eq!(
                text(isize_to_i32(i32::MAX as isize + 1)),
                "safecast: value out of range: 2147483648 cannot be represented as int32"
            );
        }
    }

    #[test]
    fn isize_to_u32_bounds() {
        assert_eq!(isize_to_u32(42), Ok(42));
        assert_eq!(
            text(isize_to_u32(-1)),
            "safecast: value out of range: -1 cannot be represented as uint32"
        );
    }

    #[test]
    fn isize_to_u8_bounds() {
        assert_eq!(isize_to_u8(0), Ok(0));
        assert_eq!(isize_to_u8(255), Ok(u8::MAX));
        assert_eq!(
            text(isize_to_u8(-1)),
            "safecast: value out of range: -1 cannot be represented as uint8"
        );
        assert_eq!(
            text(isize_to_u8(256)),
            "safecast: value out of range: 256 cannot be represented as uint8"
        );
    }

    #[test]
    fn u32_to_isize_bounds() {
        assert_eq!(u32_to_isize(42), Ok(42));
        #[cfg(target_pointer_width = "32")]
        assert_eq!(
            text(u32_to_isize(u32::MAX)),
            "safecast: value out of range: 4294967295 cannot be represented as int"
        );
    }

    #[test]
    fn i64_to_u64_bounds() {
        assert_eq!(i64_to_u64(123_456), Ok(123_456));
        assert_eq!(
            text(i64_to_u64(-1)),
            "safecast: value out of range: -1 cannot be represented as uint64"
        );
    }

    #[test]
    fn i32_to_u32_bounds() {
        assert_eq!(i32_to_u32(1234), Ok(1234));
        assert_eq!(
            text(i32_to_u32(-1)),
            "safecast: value out of range: -1 cannot be represented as uint32"
        );
    }
}
