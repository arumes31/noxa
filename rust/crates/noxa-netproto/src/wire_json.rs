//! Go-compatible JSON wire codec (`Encode` / `Decode`) built on
//! `noxa-gocompat-json` (`encoding/json` of Go 1.27.5).
//!
//! Matches Go's HTML escaping (`<`, `>`, `&`, U+2028, U+2029), `omitempty`,
//! `,string` `uint64` quoting, `[]byte` base64/array decoding, sorted map keys,
//! RFC 3339 Nano timestamps, embedded struct flattening, case-insensitive
//! `EqualFold` field matching, and `null`-is-no-op scalar semantics.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_admission::{Manifest, Part, Roster, Target};
use noxa_authorization::{
    Capability, ChannelChangeKind, ChannelPolicy, ChannelTreeChange, OverrideEffect, Reason, Role,
    RoleChange, RoleChangeKind, RoleDecision, RoleMember, RoleOverride, RolePolicy,
};
use noxa_gocompat_json::{self as json, Decode as _, RawMessage, Shape, equal_fold, write_string};
use noxa_gocompat_time::Time;
use noxa_olmdir::{Bundle, Key, Reset};
use noxa_traffic::{Counts, Summary};

use crate::devices::decode_go_base64_str;
use crate::{Frame, MessageType};

/// Error returned by [`encode`], [`decode`], and [`decode_into`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    NilFrame,
    Encode {
        msg_type: MessageType,
        detail: String,
    },
    Decode {
        msg_type: MessageType,
        detail: String,
    },
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NilFrame => f.write_str("netproto: nil frame"),
            Self::Encode { msg_type, detail } => {
                write!(f, "netproto: encoding {msg_type}: {detail}")
            }
            Self::Decode { msg_type, detail } => {
                write!(f, "netproto: decoding {msg_type}: {detail}")
            }
        }
    }
}

impl std::error::Error for CodecError {}

/// Marshals a message into a [`Frame`] with the given [`MessageType`]
/// (port of `netproto.Encode`).
pub fn encode<T: WireEncode>(mt: MessageType, msg: &T) -> Result<Frame, CodecError> {
    let mut payload = Vec::new();
    msg.wire_encode_at(&mut payload, 1)
        .map_err(|detail| CodecError::Encode {
            msg_type: mt,
            detail,
        })?;
    Ok(Frame::new(mt.raw(), payload))
}

/// Unmarshals a [`Frame`]'s JSON payload into `dst` (port of `netproto.Decode`).
/// Empty payloads succeed without modifying `dst`.
pub fn decode_into<T: WireDecode>(frame: Option<&Frame>, dst: &mut T) -> Result<(), CodecError> {
    let Some(frame) = frame else {
        return Err(CodecError::NilFrame);
    };
    if frame.payload.is_empty() {
        return Ok(());
    }
    dst.wire_decode(&frame.payload)
        .map_err(|detail| CodecError::Decode {
            msg_type: MessageType(frame.msg_type),
            detail,
        })
}

/// Unmarshals a [`Frame`]'s JSON payload into a new default-initialized value.
pub fn decode<T: WireDecode + Default>(frame: Option<&Frame>) -> Result<T, CodecError> {
    let mut dst = T::default();
    decode_into(frame, &mut dst)?;
    Ok(dst)
}

/// Encodes a value into Go-compatible JSON bytes.
pub trait WireEncode {
    fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String>;

    /// Encodes a value at JSON container nesting `depth` (1 at the top level).
    fn wire_encode_at(&self, out: &mut Vec<u8>, _depth: usize) -> Result<(), String> {
        self.wire_encode(out)
    }

    /// Reports whether Go's `omitempty` omits this value.
    fn wire_is_empty(&self) -> bool {
        false
    }
}

/// Decodes a value from Go-compatible JSON bytes.
pub trait WireDecode {
    fn wire_decode(&mut self, src: &[u8]) -> Result<(), String>;

    /// Decodes a value from Go-compatible JSON bytes, rejecting unknown fields
    /// recursively at every struct depth (matching Go `DisallowUnknownFields`).
    fn wire_decode_strict(&mut self, src: &[u8]) -> Result<(), String> {
        self.wire_decode(src)
    }
}

/// Object-level field encoder/decoder supporting Go embedded struct flattening.
pub trait WireObject {
    fn wire_encode_fields(
        &self,
        out: &mut Vec<u8>,
        first: &mut bool,
        depth: usize,
    ) -> Result<(), String>;

    fn wire_decode_field(
        &mut self,
        exact: bool,
        name: &str,
        value: &[u8],
    ) -> Option<Result<(), String>>;

    fn wire_decode_field_strict(
        &mut self,
        exact: bool,
        name: &str,
        value: &[u8],
    ) -> Option<Result<(), String>> {
        self.wire_decode_field(exact, name, value)
    }
}

pub(crate) fn write_field_key(out: &mut Vec<u8>, first: &mut bool, name: &str) {
    if !*first {
        out.push(b',');
    }
    *first = false;
    out.push(b'"');
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(b"\":");
}

pub(crate) fn encode_object<T: WireObject + ?Sized>(
    obj: &T,
    out: &mut Vec<u8>,
    depth: usize,
) -> Result<(), String> {
    if depth > json::MAX_DEPTH {
        return Err("exceeded max depth".into());
    }
    out.push(b'{');
    let mut first = true;
    obj.wire_encode_fields(out, &mut first, depth + 1)?;
    out.push(b'}');
    Ok(())
}

pub(crate) fn decode_object<T: WireObject + ?Sized>(obj: &mut T, src: &[u8]) -> Result<(), String> {
    match json::shape(src).map_err(|e| e.to_string())? {
        Shape::Null => Ok(()),
        Shape::Object(members) => {
            for (name, val) in members {
                if let Some(res) = obj.wire_decode_field(true, &name, val) {
                    res?;
                } else if let Some(res) = obj.wire_decode_field(false, &name, val) {
                    res?;
                }
            }
            Ok(())
        }
        _ => Err("json: cannot unmarshal non-object into Go struct".into()),
    }
}

/// Decodes a JSON object into `obj`, rejecting unknown fields recursively at
/// all struct depths (matching Go `Decoder.DisallowUnknownFields`).
pub fn decode_object_strict<T: WireObject + ?Sized>(obj: &mut T, src: &[u8]) -> Result<(), String> {
    match json::shape(src).map_err(|e| e.to_string())? {
        Shape::Null => Ok(()),
        Shape::Object(members) => {
            for (name, val) in members {
                if let Some(res) = obj.wire_decode_field_strict(true, &name, val) {
                    res?;
                } else if let Some(res) = obj.wire_decode_field_strict(false, &name, val) {
                    res?;
                } else {
                    return Err(format!("json: unknown field {name:?}"));
                }
            }
            Ok(())
        }
        _ => Err("json: cannot unmarshal non-object into Go struct".into()),
    }
}

pub(crate) fn field_matches(exact: bool, name: &str, tag: &str) -> bool {
    if exact {
        name == tag
    } else {
        equal_fold(name, tag)
    }
}

// --- Primitive WireEncode / WireDecode ---

impl WireEncode for String {
    fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
        write_string(out, self);
        Ok(())
    }

    fn wire_is_empty(&self) -> bool {
        self.is_empty()
    }
}

impl WireDecode for String {
    fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
        self.decode(src)
            .map_err(|_| "json: cannot unmarshal into string".into())
    }
}

impl WireEncode for bool {
    fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
        out.extend_from_slice(if *self { b"true" } else { b"false" });
        Ok(())
    }

    fn wire_is_empty(&self) -> bool {
        !*self
    }
}

impl WireDecode for bool {
    fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
        self.decode(src)
            .map_err(|_| "json: cannot unmarshal into bool".into())
    }
}

macro_rules! impl_int_wire {
    ($($ty:ty),* $(,)?) => {
        $(
            impl WireEncode for $ty {
                fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
                    out.extend_from_slice(self.to_string().as_bytes());
                    Ok(())
                }

                fn wire_is_empty(&self) -> bool {
                    *self == 0
                }
            }

            impl WireDecode for $ty {
                fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
                    match json::shape(src).map_err(|e| e.to_string())? {
                        Shape::Null => Ok(()),
                        Shape::Number(raw) => {
                            let s = std::str::from_utf8(raw).map_err(|_| "invalid number")?;
                            *self = s
                                .parse::<$ty>()
                                .map_err(|_| concat!("json: cannot unmarshal number into ", stringify!($ty)).to_string())?;
                            Ok(())
                        }
                        _ => Err(concat!("json: cannot unmarshal into ", stringify!($ty)).to_string()),
                    }
                }
            }
        )*
    };
}

impl_int_wire!(i32, i64, u8, u16, u32, u64);

impl WireEncode for MessageType {
    fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
        self.0.wire_encode(out)
    }

    fn wire_is_empty(&self) -> bool {
        self.0 == 0
    }
}

impl WireDecode for MessageType {
    fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
        self.0.wire_decode(src)
    }
}

/// Formats `v` identically to Go's `encoding/json` (`floatEncoder.encode`).
pub(crate) fn format_go_f64(v: f64) -> Result<String, String> {
    if !v.is_finite() {
        return Err(format!("json: unsupported value: {v}"));
    }
    let abs = v.abs();
    if abs != 0.0 && !(1e-6..1e21).contains(&abs) {
        let raw = format!("{v:e}");
        let (mantissa, exp) = raw.split_once('e').expect("scientific notation");
        let (sign, digits) = match exp.strip_prefix('-') {
            Some(d) => ('-', d),
            None => ('+', exp.strip_prefix('+').unwrap_or(exp)),
        };
        Ok(format!("{mantissa}e{sign}{digits}"))
    } else {
        Ok(v.to_string())
    }
}

impl WireEncode for f64 {
    fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
        out.extend_from_slice(format_go_f64(*self)?.as_bytes());
        Ok(())
    }

    fn wire_is_empty(&self) -> bool {
        *self == 0.0
    }
}

impl WireDecode for f64 {
    fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
        match json::shape(src).map_err(|e| e.to_string())? {
            Shape::Null => Ok(()),
            Shape::Number(raw) => {
                let s = std::str::from_utf8(raw).map_err(|_| "invalid number")?;
                let v: f64 = s
                    .parse()
                    .map_err(|_| "json: cannot unmarshal number into float64")?;
                if !v.is_finite() {
                    return Err("json: cannot unmarshal number into float64".into());
                }
                *self = v;
                Ok(())
            }
            _ => Err("json: cannot unmarshal into float64".into()),
        }
    }
}

// --- ,string u64 helpers ---

pub(crate) fn encode_str_u64(v: u64, out: &mut Vec<u8>) {
    out.push(b'"');
    out.extend_from_slice(v.to_string().as_bytes());
    out.push(b'"');
}

pub(crate) fn decode_str_u64(slot: &mut u64, src: &[u8]) -> Result<(), String> {
    match json::shape(src).map_err(|e| e.to_string())? {
        Shape::Null => Ok(()),
        Shape::String(s) if s == "null" => Ok(()),
        Shape::String(s) => {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err("json: invalid use of ,string struct tag".into());
            }
            *slot = s
                .parse::<u64>()
                .map_err(|_| "json: invalid use of ,string struct tag".to_string())?;
            Ok(())
        }
        _ => Err("json: invalid use of ,string struct tag".into()),
    }
}

// --- []byte helpers ---

pub(crate) fn encode_bytes(v: &[u8], out: &mut Vec<u8>) {
    if v.is_empty() {
        out.extend_from_slice(b"null");
    } else {
        out.push(b'"');
        out.extend_from_slice(STANDARD.encode(v).as_bytes());
        out.push(b'"');
    }
}

pub(crate) fn decode_bytes(slot: &mut Vec<u8>, src: &[u8]) -> Result<(), String> {
    match json::shape(src).map_err(|e| e.to_string())? {
        Shape::Null => {
            slot.clear();
            Ok(())
        }
        Shape::String(s) => {
            *slot = decode_go_base64_str(&s)
                .map_err(|_| "json: cannot unmarshal into []byte".to_string())?;
            Ok(())
        }
        Shape::Array(items) => {
            if items.is_empty() {
                slot.clear();
                return Ok(());
            }
            if items.len() > slot.len() {
                slot.resize_with(items.len(), u8::default);
            } else {
                slot.truncate(items.len());
            }
            for (dst, raw) in slot.iter_mut().zip(items) {
                dst.wire_decode(raw)?;
            }
            Ok(())
        }
        _ => Err("json: cannot unmarshal into []byte".into()),
    }
}

// --- RawMessage helpers ---

pub(crate) fn encode_raw(v: &RawMessage, out: &mut Vec<u8>, depth: usize) -> Result<(), String> {
    json::marshal_raw(out, v.as_deref(), depth).map_err(|e| e.to_string())
}

pub(crate) fn raw_is_empty(v: &RawMessage) -> bool {
    v.as_deref().is_none_or(<[u8]>::is_empty)
}

pub(crate) fn decode_raw(slot: &mut RawMessage, src: &[u8]) -> Result<(), String> {
    slot.decode(src)
        .map_err(|_| "json: cannot unmarshal into json.RawMessage".into())
}

pub(crate) fn decode_any_raw(slot: &mut RawMessage, src: &[u8]) -> Result<(), String> {
    match json::shape(src).map_err(|e| e.to_string())? {
        Shape::Null => {
            *slot = None;
            Ok(())
        }
        _ => decode_raw(slot, src),
    }
}

pub(crate) fn encode_opt_slice<T: WireEncode>(
    slice: Option<&[T]>,
    out: &mut Vec<u8>,
    depth: usize,
) -> Result<(), String> {
    match slice {
        None => {
            out.extend_from_slice(b"null");
            Ok(())
        }
        Some(items) => {
            if depth > json::MAX_DEPTH {
                return Err("exceeded max depth".into());
            }
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                item.wire_encode_at(out, depth + 1)?;
            }
            out.push(b']');
            Ok(())
        }
    }
}

// --- Option<T>, Vec<T>, fixed arrays, maps ---

impl<T: WireEncode> WireEncode for Option<T> {
    fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
        self.wire_encode_at(out, 1)
    }

    fn wire_encode_at(&self, out: &mut Vec<u8>, depth: usize) -> Result<(), String> {
        match self {
            None => {
                out.extend_from_slice(b"null");
                Ok(())
            }
            Some(v) => v.wire_encode_at(out, depth),
        }
    }

    fn wire_is_empty(&self) -> bool {
        self.is_none()
    }
}

impl<T: WireDecode + Default> WireDecode for Option<T> {
    fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
        match json::shape(src).map_err(|e| e.to_string())? {
            Shape::Null => {
                *self = None;
                Ok(())
            }
            _ => match self {
                Some(existing) => existing.wire_decode(src),
                None => {
                    let mut val = T::default();
                    val.wire_decode(src)?;
                    *self = Some(val);
                    Ok(())
                }
            },
        }
    }

    fn wire_decode_strict(&mut self, src: &[u8]) -> Result<(), String> {
        match json::shape(src).map_err(|e| e.to_string())? {
            Shape::Null => {
                *self = None;
                Ok(())
            }
            _ => match self {
                Some(existing) => existing.wire_decode_strict(src),
                None => {
                    let mut val = T::default();
                    val.wire_decode_strict(src)?;
                    *self = Some(val);
                    Ok(())
                }
            },
        }
    }
}

impl<T: WireEncode> WireEncode for Vec<T> {
    fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
        self.wire_encode_at(out, 1)
    }

    fn wire_encode_at(&self, out: &mut Vec<u8>, depth: usize) -> Result<(), String> {
        if self.is_empty() {
            out.extend_from_slice(b"null");
            return Ok(());
        }
        if depth > json::MAX_DEPTH {
            return Err("exceeded max depth".into());
        }
        out.push(b'[');
        for (i, item) in self.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            item.wire_encode_at(out, depth + 1)?;
        }
        out.push(b']');
        Ok(())
    }

    fn wire_is_empty(&self) -> bool {
        self.is_empty()
    }
}

impl<T: WireDecode + Default> WireDecode for Vec<T> {
    fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
        match json::shape(src).map_err(|e| e.to_string())? {
            Shape::Null => {
                self.clear();
                Ok(())
            }
            Shape::Array(elems) => {
                let len = elems.len();
                for (i, elem) in elems.into_iter().enumerate() {
                    if i == self.len() {
                        self.push(T::default());
                    }
                    self[i].wire_decode(elem)?;
                }
                self.truncate(len);
                Ok(())
            }
            _ => Err("json: cannot unmarshal into slice".into()),
        }
    }

    fn wire_decode_strict(&mut self, src: &[u8]) -> Result<(), String> {
        match json::shape(src).map_err(|e| e.to_string())? {
            Shape::Null => {
                self.clear();
                Ok(())
            }
            Shape::Array(elems) => {
                let len = elems.len();
                if len == 0 {
                    self.clear();
                    return Ok(());
                }
                if len > self.len() {
                    self.resize_with(len, T::default);
                }
                for (i, elem) in elems.into_iter().enumerate() {
                    self[i].wire_decode_strict(elem)?;
                }
                self.truncate(len);
                Ok(())
            }
            _ => Err("json: cannot unmarshal into slice".into()),
        }
    }
}

impl<const N: usize> WireEncode for [u64; N] {
    fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
        self.wire_encode_at(out, 1)
    }

    fn wire_encode_at(&self, out: &mut Vec<u8>, depth: usize) -> Result<(), String> {
        if depth > json::MAX_DEPTH {
            return Err("exceeded max depth".into());
        }
        out.push(b'[');
        for (i, v) in self.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            v.wire_encode_at(out, depth + 1)?;
        }
        out.push(b']');
        Ok(())
    }
}

impl<const N: usize> WireDecode for [u64; N] {
    fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
        match json::shape(src).map_err(|e| e.to_string())? {
            Shape::Null => Ok(()),
            Shape::Array(elems) => {
                for (i, slot) in self.iter_mut().enumerate() {
                    if let Some(elem) = elems.get(i) {
                        slot.wire_decode(elem)?;
                    } else {
                        *slot = 0;
                    }
                }
                Ok(())
            }
            _ => Err("json: cannot unmarshal into array".into()),
        }
    }
}

impl<V: WireEncode> WireEncode for BTreeMap<String, V> {
    fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
        self.wire_encode_at(out, 1)
    }

    fn wire_encode_at(&self, out: &mut Vec<u8>, depth: usize) -> Result<(), String> {
        if self.is_empty() {
            out.extend_from_slice(b"null");
            return Ok(());
        }
        if depth > json::MAX_DEPTH {
            return Err("exceeded max depth".into());
        }
        out.push(b'{');
        for (i, (k, v)) in self.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            write_string(out, k);
            out.push(b':');
            v.wire_encode_at(out, depth + 1)?;
        }
        out.push(b'}');
        Ok(())
    }

    fn wire_is_empty(&self) -> bool {
        self.is_empty()
    }
}

impl<V: WireDecode + Default> WireDecode for BTreeMap<String, V> {
    fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
        match json::shape(src).map_err(|e| e.to_string())? {
            Shape::Null => {
                self.clear();
                Ok(())
            }
            Shape::Object(members) => {
                for (k, val) in members {
                    let mut v = V::default();
                    v.wire_decode(val)?;
                    self.insert(k, v);
                }
                Ok(())
            }
            _ => Err("json: cannot unmarshal into map".into()),
        }
    }

    fn wire_decode_strict(&mut self, src: &[u8]) -> Result<(), String> {
        match json::shape(src).map_err(|e| e.to_string())? {
            Shape::Null => {
                self.clear();
                Ok(())
            }
            Shape::Object(members) => {
                for (k, val) in members {
                    let mut v = V::default();
                    v.wire_decode_strict(val)?;
                    self.insert(k, v);
                }
                Ok(())
            }
            _ => Err("json: cannot unmarshal into map".into()),
        }
    }
}

impl<V: WireEncode> WireEncode for HashMap<String, V> {
    fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
        self.wire_encode_at(out, 1)
    }

    fn wire_encode_at(&self, out: &mut Vec<u8>, depth: usize) -> Result<(), String> {
        if self.is_empty() {
            out.extend_from_slice(b"null");
            return Ok(());
        }
        if depth > json::MAX_DEPTH {
            return Err("exceeded max depth".into());
        }
        let mut keys: Vec<&String> = self.keys().collect();
        keys.sort();
        out.push(b'{');
        for (i, k) in keys.into_iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            write_string(out, k);
            out.push(b':');
            self[k].wire_encode_at(out, depth + 1)?;
        }
        out.push(b'}');
        Ok(())
    }

    fn wire_is_empty(&self) -> bool {
        self.is_empty()
    }
}

impl<V: WireDecode + Default> WireDecode for HashMap<String, V> {
    fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
        match json::shape(src).map_err(|e| e.to_string())? {
            Shape::Null => {
                self.clear();
                Ok(())
            }
            Shape::Object(members) => {
                for (k, val) in members {
                    let mut v = V::default();
                    v.wire_decode(val)?;
                    self.insert(k, v);
                }
                Ok(())
            }
            _ => Err("json: cannot unmarshal into map".into()),
        }
    }

    fn wire_decode_strict(&mut self, src: &[u8]) -> Result<(), String> {
        match json::shape(src).map_err(|e| e.to_string())? {
            Shape::Null => {
                self.clear();
                Ok(())
            }
            Shape::Object(members) => {
                for (k, val) in members {
                    let mut v = V::default();
                    v.wire_decode_strict(val)?;
                    self.insert(k, v);
                }
                Ok(())
            }
            _ => Err("json: cannot unmarshal into map".into()),
        }
    }
}

// --- noxa-gocompat-time::Time (RFC 3339 Nano UTC) ---

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(m);
    let d = u64::from(d);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Formats a [`Time`] as Go's `time.Time.MarshalJSON` (RFC 3339 Nano UTC).
pub(crate) fn format_rfc3339_nano(t: Time) -> Result<String, String> {
    let unix = t.unix();
    let days = unix.div_euclid(86_400);
    let sod = unix.rem_euclid(86_400) as u32;
    let (year, month, day) = civil_from_days(days);
    if !(0..=9999).contains(&year) {
        return Err("Time.MarshalJSON: year outside of range [0,9999]".into());
    }
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;
    let nsec = t.nanosecond();
    if nsec == 0 {
        Ok(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z"
        ))
    } else {
        let frac = format!("{nsec:09}");
        let trimmed = frac.trim_end_matches('0');
        Ok(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{trimmed}Z"
        ))
    }
}

fn parse_digits(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Parses a Go RFC 3339 / RFC 3339 Nano timestamp into a UTC [`Time`].
pub(crate) fn parse_rfc3339_nano(s: &str) -> Result<Time, String> {
    let err = || format!("parsing time {s:?} as RFC3339 failed");
    let b = s.as_bytes();
    if !s.is_ascii()
        || b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
    {
        return Err(err());
    }
    let year = i64::from(parse_digits(&s[0..4]).ok_or_else(err)?);
    let month = parse_digits(&s[5..7]).ok_or_else(err)?;
    let day = parse_digits(&s[8..10]).ok_or_else(err)?;
    let hour = parse_digits(&s[11..13]).ok_or_else(err)?;
    let min = parse_digits(&s[14..16]).ok_or_else(err)?;
    let sec = parse_digits(&s[17..19]).ok_or_else(err)?;
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || min > 59
        || sec > 59
    {
        return Err(err());
    }
    let mut rest = &s[19..];
    let mut nsec = 0i64;
    if let Some(after_sep) = rest.strip_prefix('.').or_else(|| rest.strip_prefix(',')) {
        let digits_len = after_sep.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 {
            return Err(err());
        }
        let used = digits_len.min(9);
        let frac_str = &after_sep[..used];
        let mut val: i64 = frac_str.parse().map_err(|_| err())?;
        for _ in used..9 {
            val *= 10;
        }
        nsec = val;
        rest = &after_sep[digits_len..];
    }
    let offset_secs: i64 = if rest == "Z" {
        0
    } else if rest.len() == 6
        && (rest.starts_with('+') || rest.starts_with('-'))
        && rest.as_bytes()[3] == b':'
    {
        let sign: i64 = if rest.starts_with('-') { -1 } else { 1 };
        let oh = i64::from(parse_digits(&rest[1..3]).ok_or_else(err)?);
        let om = i64::from(parse_digits(&rest[4..6]).ok_or_else(err)?);
        if oh > 23 || om > 59 {
            return Err(err());
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return Err(err());
    };
    let days = days_from_civil(year, month, day);
    let unix =
        days * 86_400 + i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec) - offset_secs;
    Ok(Time::from_unix(unix, nsec))
}

impl WireEncode for Time {
    fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
        let formatted = format_rfc3339_nano(*self)?;
        write_string(out, &formatted);
        Ok(())
    }
}

impl WireDecode for Time {
    fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
        match json::shape(src).map_err(|e| e.to_string())? {
            Shape::Null => Ok(()),
            Shape::String(s) => {
                *self = parse_rfc3339_nano(&s)?;
                Ok(())
            }
            _ => Err("json: cannot unmarshal into time.Time".into()),
        }
    }
}

// --- Declarative macro for Go wire structs ---

#[macro_export]
#[doc(hidden)]
macro_rules! __wire_encode_field {
    ($self:ident, $out:ident, $first:ident, $depth:ident, $field:ident : embed) => {
        $crate::wire_json::WireObject::wire_encode_fields(&$self.$field, $out, $first, $depth)?;
    };
    ($self:ident, $out:ident, $first:ident, $depth:ident, $field:ident : $tag:literal) => {
        $crate::wire_json::write_field_key($out, $first, $tag);
        $crate::wire_json::WireEncode::wire_encode_at(&$self.$field, $out, $depth)?;
    };
    ($self:ident, $out:ident, $first:ident, $depth:ident, $field:ident : $tag:literal (omit)) => {
        if !$crate::wire_json::WireEncode::wire_is_empty(&$self.$field) {
            $crate::wire_json::write_field_key($out, $first, $tag);
            $crate::wire_json::WireEncode::wire_encode_at(&$self.$field, $out, $depth)?;
        }
    };
    ($self:ident, $out:ident, $first:ident, $depth:ident, $field:ident : $tag:literal (str_u64)) => {
        $crate::wire_json::write_field_key($out, $first, $tag);
        $crate::wire_json::encode_str_u64($self.$field, $out);
    };
    ($self:ident, $out:ident, $first:ident, $depth:ident, $field:ident : $tag:literal (str_u64_omit)) => {
        if $self.$field != 0 {
            $crate::wire_json::write_field_key($out, $first, $tag);
            $crate::wire_json::encode_str_u64($self.$field, $out);
        }
    };
    ($self:ident, $out:ident, $first:ident, $depth:ident, $field:ident : $tag:literal (bytes)) => {
        $crate::wire_json::write_field_key($out, $first, $tag);
        $crate::wire_json::encode_bytes(&$self.$field, $out);
    };
    ($self:ident, $out:ident, $first:ident, $depth:ident, $field:ident : $tag:literal (bytes_omit)) => {
        if !$self.$field.is_empty() {
            $crate::wire_json::write_field_key($out, $first, $tag);
            $crate::wire_json::encode_bytes(&$self.$field, $out);
        }
    };
    ($self:ident, $out:ident, $first:ident, $depth:ident, $field:ident : $tag:literal (raw)) => {
        $crate::wire_json::write_field_key($out, $first, $tag);
        $crate::wire_json::encode_raw(&$self.$field, $out, $depth)?;
    };
    ($self:ident, $out:ident, $first:ident, $depth:ident, $field:ident : $tag:literal (raw_omit)) => {
        if !$crate::wire_json::raw_is_empty(&$self.$field) {
            $crate::wire_json::write_field_key($out, $first, $tag);
            $crate::wire_json::encode_raw(&$self.$field, $out, $depth)?;
        }
    };
    ($self:ident, $out:ident, $first:ident, $depth:ident, $field:ident : $tag:literal (any_raw_omit)) => {
        if !$crate::wire_json::raw_is_empty(&$self.$field) {
            $crate::wire_json::write_field_key($out, $first, $tag);
            $crate::wire_json::encode_raw(&$self.$field, $out, $depth)?;
        }
    };
    ($self:ident, $out:ident, $first:ident, $depth:ident, $field:ident : $tag:literal (array)) => {
        $crate::wire_json::write_field_key($out, $first, $tag);
        $crate::wire_json::encode_opt_slice(Some(&$self.$field[..]), $out, $depth)?;
    };
    ($self:ident, $out:ident, $first:ident, $depth:ident, $field:ident : $tag:literal (opt_slice)) => {
        $crate::wire_json::write_field_key($out, $first, $tag);
        $crate::wire_json::encode_opt_slice($self.$field.as_deref(), $out, $depth)?;
    };
    ($self:ident, $out:ident, $first:ident, $depth:ident, $field:ident : $tag:literal (opt_cap_omit)) => {
        if let Some(ref c) = $self.$field
            && !c.as_str().is_empty()
        {
            $crate::wire_json::write_field_key($out, $first, $tag);
            $crate::wire_json::WireEncode::wire_encode_at(c, $out, $depth)?;
        }
    };
}

#[macro_export]
#[doc(hidden)]
macro_rules! __wire_decode_field {
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : embed) => {
        if let Some(res) =
            $crate::wire_json::WireObject::wire_decode_field(&mut $self.$field, $exact, $name, $val)
        {
            return Some(res);
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::WireDecode::wire_decode(
                &mut $self.$field,
                $val,
            ));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (array)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::WireDecode::wire_decode(
                &mut $self.$field,
                $val,
            ));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (omit)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::WireDecode::wire_decode(
                &mut $self.$field,
                $val,
            ));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (str_u64)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::decode_str_u64(&mut $self.$field, $val));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (str_u64_omit)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::decode_str_u64(&mut $self.$field, $val));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (bytes)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::decode_bytes(&mut $self.$field, $val));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (bytes_omit)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::decode_bytes(&mut $self.$field, $val));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (raw)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::decode_raw(&mut $self.$field, $val));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (raw_omit)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::decode_raw(&mut $self.$field, $val));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (any_raw_omit)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::decode_any_raw(&mut $self.$field, $val));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (opt_slice)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::WireDecode::wire_decode(
                &mut $self.$field,
                $val,
            ));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (opt_cap_omit)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::decode_opt_capability(
                &mut $self.$field,
                $val,
            ));
        }
    };
}

#[macro_export]
#[doc(hidden)]
macro_rules! __wire_decode_field_strict {
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : embed) => {
        if let Some(res) = $crate::wire_json::WireObject::wire_decode_field_strict(
            &mut $self.$field,
            $exact,
            $name,
            $val,
        ) {
            return Some(res);
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::WireDecode::wire_decode_strict(
                &mut $self.$field,
                $val,
            ));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (array)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::WireDecode::wire_decode_strict(
                &mut $self.$field,
                $val,
            ));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (omit)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::WireDecode::wire_decode_strict(
                &mut $self.$field,
                $val,
            ));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal (opt_slice)) => {
        if $crate::wire_json::field_matches($exact, $name, $tag) {
            return Some($crate::wire_json::WireDecode::wire_decode_strict(
                &mut $self.$field,
                $val,
            ));
        }
    };
    ($self:ident, $exact:ident, $name:ident, $val:ident, $field:ident : $tag:literal ($mode:ident)) => {
        $crate::__wire_decode_field!($self, $exact, $name, $val, $field : $tag ($mode));
    };
}

macro_rules! wire_struct {
    ($ty:ty {}) => {
        impl $crate::wire_json::WireObject for $ty {
            fn wire_encode_fields(
                &self,
                _out: &mut Vec<u8>,
                _first: &mut bool,
                _depth: usize,
            ) -> Result<(), String> {
                Ok(())
            }
            fn wire_decode_field(&mut self, _exact: bool, _name: &str, _value: &[u8]) -> Option<Result<(), String>> {
                None
            }
            fn wire_decode_field_strict(&mut self, _exact: bool, _name: &str, _value: &[u8]) -> Option<Result<(), String>> {
                None
            }
        }
        impl $crate::wire_json::WireEncode for $ty {
            fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
                self.wire_encode_at(out, 1)
            }
            fn wire_encode_at(&self, out: &mut Vec<u8>, depth: usize) -> Result<(), String> {
                $crate::wire_json::encode_object(self, out, depth)
            }
        }
        impl $crate::wire_json::WireDecode for $ty {
            fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
                $crate::wire_json::decode_object(self, src)
            }
            fn wire_decode_strict(&mut self, src: &[u8]) -> Result<(), String> {
                $crate::wire_json::decode_object_strict(self, src)
            }
        }
    };
    ($ty:ty { $($field:ident : $spec:tt $(($mode:ident))?),+ $(,)? }) => {
        impl $crate::wire_json::WireObject for $ty {
            fn wire_encode_fields(
                &self,
                out: &mut Vec<u8>,
                first: &mut bool,
                depth: usize,
            ) -> Result<(), String> {
                $(
                    $crate::__wire_encode_field!(self, out, first, depth, $field : $spec $(($mode))?);
                )+
                Ok(())
            }
            fn wire_decode_field(&mut self, exact: bool, name: &str, value: &[u8]) -> Option<Result<(), String>> {
                $(
                    $crate::__wire_decode_field!(self, exact, name, value, $field : $spec $(($mode))?);
                )+
                None
            }
            fn wire_decode_field_strict(&mut self, exact: bool, name: &str, value: &[u8]) -> Option<Result<(), String>> {
                $(
                    $crate::__wire_decode_field_strict!(self, exact, name, value, $field : $spec $(($mode))?);
                )+
                None
            }
        }
        impl $crate::wire_json::WireEncode for $ty {
            fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
                self.wire_encode_at(out, 1)
            }
            fn wire_encode_at(&self, out: &mut Vec<u8>, depth: usize) -> Result<(), String> {
                $crate::wire_json::encode_object(self, out, depth)
            }
        }
        impl $crate::wire_json::WireDecode for $ty {
            fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
                $crate::wire_json::decode_object(self, src)
            }
            fn wire_decode_strict(&mut self, src: &[u8]) -> Result<(), String> {
                $crate::wire_json::decode_object_strict(self, src)
            }
        }
    };
}
pub(crate) use wire_struct;

// --- External crate wire types (noxa-authorization, noxa-traffic, noxa-olmdir, noxa-admission) ---

macro_rules! impl_auth_name_wire {
    ($($ty:ty),* $(,)?) => {
        $(
            impl WireEncode for $ty {
                fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
                    write_string(out, self.as_str());
                    Ok(())
                }

                fn wire_is_empty(&self) -> bool {
                    self.as_str().is_empty()
                }
            }

            impl WireDecode for $ty {
                fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
                    match json::shape(src).map_err(|e| e.to_string())? {
                        Shape::Null => Ok(()),
                        Shape::String(s) => {
                            *self = Self::from(s);
                            Ok(())
                        }
                        _ => Err("json: cannot unmarshal into string".into()),
                    }
                }
            }
        )*
    };
}

impl_auth_name_wire!(
    Capability,
    OverrideEffect,
    RoleChangeKind,
    ChannelChangeKind
);

pub(crate) fn decode_opt_capability(
    slot: &mut Option<Capability>,
    src: &[u8],
) -> Result<(), String> {
    match json::shape(src).map_err(|e| e.to_string())? {
        Shape::Null => Ok(()),
        Shape::String(s) if s.is_empty() => {
            *slot = None;
            Ok(())
        }
        Shape::String(s) => {
            *slot = Some(Capability::from(s));
            Ok(())
        }
        _ => Err("json: cannot unmarshal into capability".into()),
    }
}

impl WireEncode for Reason {
    fn wire_encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
        write_string(out, self.as_str());
        Ok(())
    }
}

impl WireDecode for Reason {
    fn wire_decode(&mut self, src: &[u8]) -> Result<(), String> {
        match json::shape(src).map_err(|e| e.to_string())? {
            Shape::Null => Ok(()),
            Shape::String(s) => {
                *self = Reason::ALL
                    .iter()
                    .copied()
                    .find(|r| r.as_str() == s)
                    .ok_or_else(|| format!("unknown reason: {s}"))?;
                Ok(())
            }
            _ => Err("json: cannot unmarshal into reason".into()),
        }
    }
}

wire_struct!(Role {
    id: "id",
    name: "name",
    position: "position",
    color: "color",
    icon: "icon",
    icon_image: "icon_image"(omit),
    hoist: "hoist",
    mentionable: "mentionable",
    deletion_protected: "deletion_protected",
    permissions: "permissions",
});

wire_struct!(RoleMember {
    user_id: "user_id",
    role_ids: "role_ids",
});

wire_struct!(RoleOverride {
    role_id: "role_id"(omit),
    user_id: "user_id"(omit),
    capability: "capability",
    effect: "effect",
});

wire_struct!(ChannelPolicy {
    system_kind: "system_kind"(omit),
    channel_id: "channel_id",
    parent_id: "parent_id",
    synced: "synced",
    overrides: "overrides",
});

wire_struct!(RolePolicy {
    revision: "revision",
    owner_id: "owner_id",
    everyone_id: "everyone_id",
    default_member_role_id: "default_member_role_id",
    roles: "roles",
    members: "members",
    channels: "channels"(array),
});

wire_struct!(RoleChange {
    kind: "kind",
    expected_revision: "expected_revision",
    role: "role",
    role_id: "role_id",
    role_ids: "role_ids",
    user_id: "user_id",
    member_unique_id: "member_unique_id"(omit),
    channel: "channel",
});

wire_struct!(ChannelTreeChange {
    kind: "kind",
    expected_revision: "expected_revision",
    channel_id: "channel_id",
    parent_id: "parent_id",
    temporary: "temporary",
    access: "access",
    sync_to_parent: "sync_to_parent",
    order_index: "order_index"(omit),
});

wire_struct!(RoleDecision {
    allowed: "allowed",
    reason: "reason",
    role_ids: "role_ids"(omit),
    channel_id: "channel_id"(omit),
    requirement: "requirement"(opt_cap_omit),
    revision: "revision",
});

wire_struct!(Counts {
    in_bytes: "in_bytes",
    out_bytes: "out_bytes",
});

wire_struct!(Summary {
    since_start: "since_start",
    days_7: "days_7",
    days_30: "days_30",
    all_time: "all_time",
    recording_since: "recording_since",
    persisted_at: "persisted_at",
    checkpoint_seconds: "checkpoint_seconds",
    bucket_seconds: "bucket_seconds",
    storage_ok: "storage_ok",
});

wire_struct!(Key {
    id: "id",
    key: "key",
});

wire_struct!(Bundle {
    version: "version",
    protocol: "protocol",
    server: "server",
    principal: "principal",
    device_id: "device_id",
    account_epoch: "account_epoch",
    generation: "generation",
    issued_at: "issued_at",
    expires_at: "expires_at",
    identity: "identity",
    signing: "signing",
    one_time_keys: "one_time_keys",
    signature: "signature"(bytes),
});

wire_struct!(Reset {
    version: "version",
    server: "server",
    principal: "principal",
    device: "device",
    transition_id: "transition_id",
    old_epoch: "old_epoch",
    old_identity: "old_identity",
    old_signing: "old_signing",
    new_epoch: "new_epoch",
    new_identity: "new_identity",
    new_signing: "new_signing",
    generation: "generation",
    publication_digest: "publication_digest",
    reason: "reason",
    signature: "signature"(bytes),
});

wire_struct!(Roster {
    principal: "principal",
    version: "version",
});

wire_struct!(Target {
    principal: "principal",
    device: "device",
    account_epoch: "account_epoch",
    identity: "identity",
    local: "local"(omit),
});

wire_struct!(Part {
    digest: "digest",
    length: "length",
});

wire_struct!(Manifest {
    version: "version",
    server: "server",
    sender: "sender",
    device: "device",
    account_epoch: "account_epoch",
    attempt_id: "attempt_id",
    logical_id: "logical_id",
    purpose: "purpose",
    reference: "reference"(omit),
    scope: "scope",
    peer: "peer"(omit),
    conversation: "conversation"(omit),
    revision: "revision"(omit),
    epoch: "epoch"(omit),
    deadline: "deadline",
    rosters: "rosters",
    targets: "targets",
    parts: "parts",
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AuthChallenge, DeviceInfo, DeviceRequest, DeviceResult, MSG_AUTH_CHALLENGE,
        MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT, MSG_WEBHOOK_RESULT, WebhookEntry, WebhookResult,
    };

    fn nested_arrays(depth: usize) -> Vec<u8> {
        let mut raw = Vec::with_capacity(depth * 2);
        raw.resize(depth, b'[');
        raw.resize(depth * 2, b']');
        raw
    }

    #[test]
    fn enforces_exact_raw_message_nesting_depth_for_passkey_proof() {
        // DeviceResult.devices[0].passkey_proof sits at depth 4 (max 9997 nested arrays).
        let ok_list = DeviceResult {
            devices: vec![DeviceInfo {
                passkey_proof: Some(nested_arrays(9997)),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(encode(MSG_DEVICE_RESULT, &ok_list).is_ok());

        let too_deep_list = DeviceResult {
            devices: vec![DeviceInfo {
                passkey_proof: Some(nested_arrays(9998)),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(encode(MSG_DEVICE_RESULT, &too_deep_list).is_err());

        // DeviceResult.device.passkey_proof sits at depth 3 (max 9998 nested arrays).
        let ok_single = DeviceResult {
            device: Some(DeviceInfo {
                passkey_proof: Some(nested_arrays(9998)),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(encode(MSG_DEVICE_RESULT, &ok_single).is_ok());

        let too_deep_single = DeviceResult {
            device: Some(DeviceInfo {
                passkey_proof: Some(nested_arrays(9999)),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(encode(MSG_DEVICE_RESULT, &too_deep_single).is_err());

        // DeviceRequest.dm_certificate sits at depth 2 (max 9999 nested arrays).
        let ok_top = DeviceRequest {
            dm_certificate: Some(nested_arrays(9999)),
            ..Default::default()
        };
        assert!(encode(MSG_DEVICE_REQUEST, &ok_top).is_ok());

        let too_deep_top = DeviceRequest {
            dm_certificate: Some(nested_arrays(10000)),
            ..Default::default()
        };
        assert!(encode(MSG_DEVICE_REQUEST, &too_deep_top).is_err());
    }

    #[test]
    fn parses_rfc3339_comma_fractional_seconds() {
        let dot = parse_rfc3339_nano("2026-12-27T06:53:42.12345Z").unwrap();
        let comma = parse_rfc3339_nano("2026-12-27T06:53:42,12345Z").unwrap();
        assert_eq!(comma, dot);
        assert_eq!(
            format_rfc3339_nano(comma).unwrap(),
            "2026-12-27T06:53:42.12345Z"
        );

        let with_tz = parse_rfc3339_nano("2026-12-27T06:53:42,5+02:00").unwrap();
        assert_eq!(
            format_rfc3339_nano(with_tz).unwrap(),
            "2026-12-27T04:53:42.5Z"
        );

        let truncated = parse_rfc3339_nano("2026-12-27T06:53:42,1234567899Z").unwrap();
        assert_eq!(
            format_rfc3339_nano(truncated).unwrap(),
            "2026-12-27T06:53:42.123456789Z"
        );

        assert!(parse_rfc3339_nano("2026-12-27T06:53:42,Z").is_err());
    }

    #[test]
    fn reuses_existing_slice_elements_on_json_null_like_go() {
        let mut dst = WebhookResult {
            hooks: vec![
                WebhookEntry {
                    id: 1,
                    channel_id: 7,
                    name: "first".into(),
                    created_at: 100,
                },
                WebhookEntry {
                    id: 2,
                    channel_id: 8,
                    name: "second".into(),
                    created_at: 200,
                },
            ],
            ..Default::default()
        };
        let frame = Frame::new(
            MSG_WEBHOOK_RESULT.raw(),
            br#"{"hooks":[null,{"id":9}]}"#.to_vec(),
        );
        decode_into(Some(&frame), &mut dst).unwrap();
        assert_eq!(dst.hooks.len(), 2);
        assert_eq!(dst.hooks[0].id, 1);
        assert_eq!(dst.hooks[0].name, "first");
        assert_eq!(dst.hooks[1].id, 9);
        assert_eq!(dst.hooks[1].name, "second");

        // null followed by [null] starts from zeroed elements (matches Go).
        let reset_frame = Frame::new(
            MSG_WEBHOOK_RESULT.raw(),
            br#"{"hooks":null,"hooks":[null]}"#.to_vec(),
        );
        decode_into(Some(&reset_frame), &mut dst).unwrap();
        assert_eq!(dst.hooks, vec![WebhookEntry::default()]);

        // []byte JSON array also preserves existing element on null.
        let mut ch = AuthChallenge {
            challenge: vec![10, 20],
            scheme: String::new(),
        };
        let byte_frame = Frame::new(
            MSG_AUTH_CHALLENGE.raw(),
            br#"{"challenge":[null,30]}"#.to_vec(),
        );
        decode_into(Some(&byte_frame), &mut ch).unwrap();
        assert_eq!(ch.challenge, vec![10, 30]);
    }
}
