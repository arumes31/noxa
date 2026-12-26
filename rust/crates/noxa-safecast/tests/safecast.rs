//! The tables of safecast_test.go; the error texts come from Go 1.27.5.

use std::fmt;

use noxa_safecast::*;

fn text<T: fmt::Debug>(result: Result<T, OutOfRange>) -> String {
    result.unwrap_err().to_string()
}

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
