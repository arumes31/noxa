//! Go standard library behaviour that ported code must keep byte for byte.
//!
//! Each function names the Go function it follows. Strings are byte slices
//! here because a Go string may hold invalid UTF-8.

pub mod base64;
mod isprint_table;
pub mod strconv;
pub mod strings;
