//! The line zap's JSON encoder writes for an entry in production.

use std::io::Write;

use crate::Level;

/// The value of a field. Text is bytes, as a Go string is.
#[derive(Debug, Clone, PartialEq)]
pub enum Value<'a> {
    Str(&'a [u8]),
    /// An error, by its text.
    Error(&'a [u8]),
    Int(i64),
    Uint(u64),
    Bool(bool),
    Float(f64),
}

/// A JSON string as zap escapes it: only what JSON needs, and U+FFFD for
/// bytes that are not UTF-8.
pub(crate) fn string(out: &mut Vec<u8>, text: &[u8]) {
    out.push(b'"');
    for chunk in text.utf8_chunks() {
        for &byte in chunk.valid().as_bytes() {
            match byte {
                b'\\' | b'"' => out.extend([b'\\', byte]),
                b'\n' => out.extend(b"\\n"),
                b'\r' => out.extend(b"\\r"),
                b'\t' => out.extend(b"\\t"),
                0..0x20 => write!(out, "\\u{byte:04x}").expect("write"),
                _ => out.push(byte),
            }
        }
        for _ in chunk.invalid() {
            out.extend(b"\\ufffd");
        }
    }
    out.push(b'"');
}

/// A number as Go's `strconv.AppendFloat(f, 'f', -1, 64)` writes it.
fn float(out: &mut Vec<u8>, value: f64) {
    if value.is_nan() {
        out.extend(b"\"NaN\"");
    } else if value.is_infinite() {
        out.extend(if value > 0.0 {
            &b"\"+Inf\""[..]
        } else {
            b"\"-Inf\""
        });
    } else {
        write!(out, "{value}").expect("write");
    }
}

pub(crate) fn value(out: &mut Vec<u8>, val: &Value) {
    match val {
        Value::Str(text) | Value::Error(text) => string(out, text),
        Value::Int(number) => write!(out, "{number}").expect("write"),
        Value::Uint(number) => write!(out, "{number}").expect("write"),
        Value::Bool(flag) => write!(out, "{flag}").expect("write"),
        Value::Float(number) => float(out, *number),
    }
}

/// The line for one entry, with its line feed: level, time in seconds
/// since 1970, caller, message and the fields in their order.
pub fn encode(
    level: Level,
    time_nanos: i64,
    caller: &[u8],
    message: &[u8],
    fields: &[(&[u8], Value)],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend(b"{\"level\":\"");
    out.extend(level.name().as_bytes());
    out.extend(b"\",\"ts\":");
    float(&mut out, time_nanos as f64 / 1e9);
    out.extend(b",\"caller\":");
    string(&mut out, caller);
    out.extend(b",\"msg\":");
    string(&mut out, message);
    for (key, val) in fields {
        out.push(b',');
        string(&mut out, key);
        out.push(b':');
        value(&mut out, val);
    }
    out.extend(b"}\n");
    out
}
