//! JSON as Go's `encoding/json` reads and writes it, as far as ported units
//! need it. The behaviour is that of Go 1.27.5, whose `encoding/json` is
//! built on the reader and writer of `encoding/json/jsontext`: measured,
//! and recorded from Go in `rust/admission-rs`.
//!
//! A document is read without recursion: Go takes 10000 levels of nesting.

mod simplefold_table;

use std::fmt;

use noxa_gocompat_strconv::{is_print, quote};

/// The deepest nesting Go reads or writes.
pub const MAX_DEPTH: usize = 10000;

/// Why a text is not JSON, in the words of Go's `json.Marshal` and
/// `json.Compact`. `json.Unmarshal` has other words for two of the cases;
/// no ported unit shows them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError(String);

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SyntaxError {}

/// A value did not fit the Go type it was decoded into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypeError;

impl From<SyntaxError> for TypeError {
    fn from(_: SyntaxError) -> Self {
        TypeError
    }
}

/// One step through a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    Null,
    Bool(bool),
    /// The text is `Reader::raw`.
    Number,
    String(String),
    /// The name of an object member, before its value.
    Key(String),
    BeginObject,
    EndObject,
    BeginArray,
    EndArray,
}

#[derive(Clone, Copy, PartialEq)]
enum Frame {
    /// An array or an object before its first element.
    First(bool),
    /// An object after a name and its colon.
    Value,
    /// An array or an object after an element.
    Next(bool),
}

/// Reads one JSON document token by token, checking it as Go does.
pub struct Reader<'a> {
    src: &'a [u8],
    pos: usize,
    start: usize,
    end: usize,
    /// One entry per open array (`false`) or object (`true`).
    stack: Vec<Frame>,
    /// The nesting Go's writer is at where the value goes: 1 at the top.
    depth: usize,
    started: bool,
}

fn eof() -> SyntaxError {
    SyntaxError("unexpected end of JSON input".into())
}

/// Go's `utf8.DecodeRune`: the character at the start of `b` and its
/// length, or nothing and 1 for a byte that starts no valid encoding.
fn decode_rune(b: &[u8]) -> (Option<char>, usize) {
    let len = match b[0] {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return (None, 1),
    };
    match b.get(..len).and_then(|b| std::str::from_utf8(b).ok()) {
        Some(s) => (s.chars().next(), len),
        None => (None, 1),
    }
}

/// Go's `jsonwire.QuoteRune` of the first character of `b`.
fn quote_rune(b: &[u8]) -> String {
    match decode_rune(b) {
        (None, _) => format!("'\\x{:x}'", b[0]),
        (Some('\''), _) => "'\\''".into(),
        (Some('"'), _) => "'\"'".into(),
        (Some(_), len) => {
            let quoted = quote(&b[..len]);
            format!("'{}'", &quoted[1..quoted.len() - 1])
        }
    }
}

fn invalid_character(rest: &[u8], place: &str) -> SyntaxError {
    SyntaxError(format!("invalid character {} {place}", quote_rune(rest)))
}

fn invalid_escape(what: &[u8]) -> SyntaxError {
    let mut plain = true;
    let mut rest = what;
    while !rest.is_empty() {
        let (c, len) = decode_rune(rest);
        plain &= c.is_some_and(|c| c != '`' && c != '\u{fffd}' && c != ' ' && is_print(c));
        rest = &rest[len..];
    }
    let what = match std::str::from_utf8(what) {
        Ok(text) if plain => format!("`{text}`"),
        _ => quote(what),
    };
    SyntaxError(format!("invalid escape sequence {what} in string"))
}

fn hex4(b: &[u8]) -> Option<u16> {
    let text = std::str::from_utf8(b).ok()?;
    (text.bytes().all(|c| c.is_ascii_hexdigit())).then(|| u16::from_str_radix(text, 16).ok())?
}

impl<'a> Reader<'a> {
    /// Reads `src` as a whole document at the top of an output.
    pub fn new(src: &'a [u8]) -> Self {
        Self::nested(src, 1)
    }

    /// Reads `src` as Go's writer does a raw value it is given at nesting
    /// `depth`: 1 at the top, 2 as the field of a struct at the top.
    pub fn nested(src: &'a [u8], depth: usize) -> Self {
        Self {
            src,
            pos: 0,
            start: 0,
            end: 0,
            stack: Vec::new(),
            depth,
            started: false,
        }
    }

    /// The text of the token read last.
    pub fn raw(&self) -> &'a [u8] {
        &self.src[self.start..self.end]
    }

    /// Where the token read last starts.
    pub fn start(&self) -> usize {
        self.start
    }

    /// Where the token read last ends.
    pub fn end(&self) -> usize {
        self.end
    }

    /// How many arrays and objects are open.
    pub fn open(&self) -> usize {
        self.stack.len()
    }

    /// Skips white space; the end of the text here is an error.
    fn space(&mut self) -> Result<u8, SyntaxError> {
        while let Some(&c) = self.src.get(self.pos) {
            if !matches!(c, b' ' | b'\t' | b'\n' | b'\r') {
                return Ok(c);
            }
            self.pos += 1;
        }
        Err(eof())
    }

    fn here(&self, place: &str) -> SyntaxError {
        invalid_character(&self.src[self.pos..], place)
    }

    /// The next token, or nothing after the end of the document.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Token>, SyntaxError> {
        let token = self.step()?;
        if !matches!(token, Some(Token::Key(_))) {
            self.end = self.pos;
        }
        Ok(token)
    }

    fn step(&mut self) -> Result<Option<Token>, SyntaxError> {
        let Some(&frame) = self.stack.last() else {
            if !self.started {
                self.started = true;
                self.space()?;
                return self.value().map(Some);
            }
            return match self.space() {
                Ok(_) => Err(self.here("after top-level value")),
                Err(_) => Ok(None),
            };
        };
        let c = self.space()?;
        let (object, first) = match frame {
            Frame::Value => return self.value().map(Some),
            Frame::First(object) => (object, true),
            Frame::Next(object) => (object, false),
        };
        if c == if object { b'}' } else { b']' } {
            self.start = self.pos;
            self.pos += 1;
            self.stack.pop();
            self.close();
            return Ok(Some(if object {
                Token::EndObject
            } else {
                Token::EndArray
            }));
        }
        if !first {
            if c != b',' {
                return Err(self.here(if object {
                    "after object key:value pair"
                } else {
                    "after array value"
                }));
            }
            self.pos += 1;
            self.space()?;
        }
        if !object {
            return self.value().map(Some);
        }
        if self.src[self.pos] != b'"' {
            return Err(self.here("looking for beginning of object key string"));
        }
        let key = self.string()?;
        self.end = self.pos;
        if self.space()? != b':' {
            return Err(self.here("after object key"));
        }
        self.pos += 1;
        self.space()?;
        *self.stack.last_mut().expect("an open object") = Frame::Value;
        Ok(Some(Token::Key(key)))
    }

    /// A value has ended: the array or object around it has an element.
    fn close(&mut self) {
        if let Some(frame) = self.stack.last_mut() {
            *frame = Frame::Next(matches!(frame, Frame::Value));
        }
    }

    fn value(&mut self) -> Result<Token, SyntaxError> {
        // After a name and its colon the reader stands before white space.
        let c = self.space()?;
        self.start = self.pos;
        let token = match c {
            b'n' => self.literal("null", Token::Null)?,
            b'f' => self.literal("false", Token::Bool(false))?,
            b't' => self.literal("true", Token::Bool(true))?,
            b'"' => Token::String(self.string()?),
            b'-' | b'0'..=b'9' => self.number()?,
            b'{' | b'[' => {
                if self.depth + self.stack.len() > MAX_DEPTH {
                    return Err(SyntaxError("exceeded max depth".into()));
                }
                self.pos += 1;
                self.stack.push(Frame::First(c == b'{'));
                return Ok(if c == b'{' {
                    Token::BeginObject
                } else {
                    Token::BeginArray
                });
            }
            _ => return Err(self.here("looking for beginning of value")),
        };
        self.close();
        Ok(token)
    }

    fn literal(&mut self, text: &str, token: Token) -> Result<Token, SyntaxError> {
        for want in text.bytes() {
            match self.src.get(self.pos) {
                None => return Err(eof()),
                Some(&c) if c != want => {
                    let place = format!("in literal {text} (expecting '{}')", want as char);
                    return Err(self.here(&place));
                }
                Some(_) => self.pos += 1,
            }
        }
        Ok(token)
    }

    /// One or more digits; the end of the text or another character where
    /// the first one must be is an error.
    fn digits(&mut self) -> Result<(), SyntaxError> {
        match self.src.get(self.pos) {
            None => return Err(eof()),
            Some(c) if !c.is_ascii_digit() => return Err(self.here("in numeric literal")),
            Some(_) => {}
        }
        while self.src.get(self.pos).is_some_and(u8::is_ascii_digit) {
            self.pos += 1;
        }
        Ok(())
    }

    fn number(&mut self) -> Result<Token, SyntaxError> {
        if self.src[self.pos] == b'-' {
            self.pos += 1;
        }
        if self.src.get(self.pos) == Some(&b'0') {
            self.pos += 1;
        } else {
            self.digits()?;
        }
        if self.src.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            self.digits()?;
        }
        if matches!(self.src.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.src.get(self.pos), Some(b'-' | b'+')) {
                self.pos += 1;
            }
            self.digits()?;
        }
        Ok(Token::Number)
    }

    /// A string as Go decodes it: a byte that is not UTF-8 and half of a
    /// surrogate pair each become U+FFFD.
    fn string(&mut self) -> Result<String, SyntaxError> {
        self.start = self.pos;
        self.pos += 1;
        let mut out = String::new();
        loop {
            let rest = &self.src[self.pos..];
            let Some(&c) = rest.first() else {
                return Err(eof());
            };
            match c {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    let Some(&escape) = rest.get(1) else {
                        return Err(eof());
                    };
                    let plain = match escape {
                        b'"' | b'\\' | b'/' => escape as char,
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            out.push(self.unicode()?);
                            continue;
                        }
                        _ => return Err(invalid_escape(&rest[..2])),
                    };
                    out.push(plain);
                    self.pos += 2;
                }
                0x00..=0x1f => return Err(self.here("in string")),
                _ => {
                    let (c, len) = decode_rune(rest);
                    out.push(c.unwrap_or('\u{fffd}'));
                    self.pos += len;
                }
            }
        }
    }

    /// The four hex digits after `\u` at `at`, if they are all there.
    fn escaped(&self, at: usize) -> Option<u16> {
        let rest = self.src.get(at..at + 6)?;
        (rest[0] == b'\\' && rest[1] == b'u').then(|| hex4(&rest[2..]))?
    }

    /// A `\uXXXX` escape, or two of them that are a surrogate pair.
    fn unicode(&mut self) -> Result<char, SyntaxError> {
        let rest = &self.src[self.pos..];
        if rest.len() < 6 {
            // Go waits for more text if this could still become an escape.
            let prefix = rest[2..].iter().all(u8::is_ascii_hexdigit);
            return Err(if prefix { eof() } else { invalid_escape(rest) });
        }
        let Some(first) = hex4(&rest[2..6]) else {
            return Err(invalid_escape(&rest[..6]));
        };
        self.pos += 6;
        if let Some(c) = char::from_u32(first.into()) {
            return Ok(c);
        }
        let pair = self
            .escaped(self.pos)
            .and_then(|second| char::decode_utf16([first, second]).next()?.ok());
        if pair.is_some() {
            self.pos += 6;
        }
        Ok(pair.unwrap_or('\u{fffd}'))
    }
}

/// Reads every token of `src` at nesting `depth` and hands each to `each`.
fn scan(
    src: &[u8],
    depth: usize,
    mut each: impl FnMut(&Reader<'_>, &Token),
) -> Result<(), SyntaxError> {
    let mut reader = Reader::nested(src, depth);
    while let Some(token) = reader.next()? {
        each(&reader, &token);
    }
    Ok(())
}

/// Go's `json.Valid`.
pub fn valid(src: &[u8]) -> bool {
    scan(src, 1, |_, _| {}).is_ok()
}

/// `src` without the white space between its tokens. With `escape`, also
/// what `json.Marshal` does to a `json.RawMessage` at nesting `depth`: the
/// characters `<`, `>`, `&`, U+2028 and U+2029 inside strings are written
/// as `\u` escapes; everything else stays as it is written. Without
/// `escape`, Go's `json.Compact` (`depth` 1).
pub fn compact(src: &[u8], depth: usize, escape: bool) -> Result<Vec<u8>, SyntaxError> {
    let mut out = Vec::with_capacity(src.len());
    let mut comma = false;
    scan(src, depth, |reader, token| {
        let end = matches!(token, Token::EndObject | Token::EndArray);
        if comma && !end {
            out.push(b',');
        }
        let raw = reader.raw();
        if escape && matches!(token, Token::String(_) | Token::Key(_)) {
            let mut rest = raw;
            while let Some(&c) = rest.first() {
                let line = rest.starts_with(b"\xe2\x80\xa8") || rest.starts_with(b"\xe2\x80\xa9");
                match c {
                    b'<' | b'>' | b'&' => out.extend_from_slice(format!("\\u00{c:02x}").as_bytes()),
                    _ if line => {
                        out.extend_from_slice(format!("\\u202{:x}", rest[2] & 0xf).as_bytes())
                    }
                    _ => out.push(c),
                }
                rest = &rest[if line { 3 } else { 1 }..];
            }
        } else {
            out.extend_from_slice(raw);
        }
        comma = !matches!(
            token,
            Token::Key(_) | Token::BeginObject | Token::BeginArray
        );
        if matches!(token, Token::Key(_)) {
            out.push(b':');
        }
    })?;
    Ok(out)
}

/// What `json.Marshal` writes for a `json.RawMessage` at nesting `depth`:
/// `null` for nil, else the value compacted and escaped.
pub fn marshal_raw(
    out: &mut Vec<u8>,
    raw: Option<&[u8]>,
    depth: usize,
) -> Result<(), MarshalError> {
    match raw {
        None => out.extend_from_slice(b"null"),
        Some(raw) => out.extend_from_slice(&compact(raw, depth, true).map_err(MarshalError)?),
    }
    Ok(())
}

/// `json.Marshal` refused a `json.RawMessage`. The text is Go's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarshalError(pub SyntaxError);

impl fmt::Display for MarshalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "json: error calling MarshalJSON for type *jsontext.Value: {}",
            self.0
        )
    }
}

impl std::error::Error for MarshalError {}

/// A string as `json.Marshal` writes it: `<`, `>`, `&`, U+2028 and U+2029
/// are escaped as well, U+0008 and U+000C are `\b` and `\f`, U+007F is
/// written as it is.
pub fn write_string(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    for c in s.chars() {
        match c {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\u{8}' => out.extend_from_slice(b"\\b"),
            '\u{c}' => out.extend_from_slice(b"\\f"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            '\0'..='\u{1f}' | '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes());
            }
            c => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    out.push(b'"');
}

/// The top level of a document: a scalar, or the texts of the elements of
/// an array or of the members of an object, in the order written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shape<'a> {
    Null,
    Bool(bool),
    Number(&'a [u8]),
    String(String),
    Array(Vec<&'a [u8]>),
    Object(Vec<(String, &'a [u8])>),
}

/// Reads the top level of `src`.
pub fn shape(src: &[u8]) -> Result<Shape<'_>, SyntaxError> {
    let mut reader = Reader::new(src);
    let mut keys = Vec::new();
    let mut values = Vec::new();
    let mut top = None;
    let mut from = 0;
    while let Some(token) = reader.next()? {
        let ends = matches!(token, Token::EndObject | Token::EndArray);
        let begins = matches!(token, Token::BeginObject | Token::BeginArray);
        // An element starts with one open (two after its own bracket) and
        // ends with one open.
        if reader.open() == 1 + usize::from(begins) && !ends {
            from = reader.start();
        }
        match token {
            Token::Key(key) if reader.open() == 1 => keys.push(key),
            Token::Key(_) => {}
            _ if top.is_none() => {
                top = Some(match token {
                    Token::Null => Shape::Null,
                    Token::Bool(b) => Shape::Bool(b),
                    Token::Number => Shape::Number(reader.raw()),
                    Token::String(s) => Shape::String(s),
                    Token::BeginObject => Shape::Object(Vec::new()),
                    _ => Shape::Array(Vec::new()),
                });
            }
            _ if reader.open() == 1 && !begins => values.push(&src[from..reader.end()]),
            _ => {}
        }
    }
    Ok(match top.expect("a document has a value") {
        Shape::Object(_) => Shape::Object(keys.into_iter().zip(values).collect()),
        Shape::Array(_) => Shape::Array(values),
        scalar => scalar,
    })
}

/// A Go value that `encoding/json` decodes into. As in Go, `null` leaves a
/// string, a number, a bool and a struct as they are.
pub trait Decode {
    fn decode(&mut self, src: &[u8]) -> Result<(), TypeError>;
}

impl Decode for String {
    fn decode(&mut self, src: &[u8]) -> Result<(), TypeError> {
        match shape(src)? {
            Shape::Null => Ok(()),
            Shape::String(s) => {
                *self = s;
                Ok(())
            }
            _ => Err(TypeError),
        }
    }
}

/// Go's `int64`, and `int` where it has 64 bits: a number written without
/// fraction and exponent that fits.
impl Decode for i64 {
    fn decode(&mut self, src: &[u8]) -> Result<(), TypeError> {
        match shape(src)? {
            Shape::Null => Ok(()),
            Shape::Number(text) => {
                let text = std::str::from_utf8(text).map_err(|_| TypeError)?;
                *self = text.parse().map_err(|_| TypeError)?;
                Ok(())
            }
            _ => Err(TypeError),
        }
    }
}

impl Decode for bool {
    fn decode(&mut self, src: &[u8]) -> Result<(), TypeError> {
        match shape(src)? {
            Shape::Null => Ok(()),
            Shape::Bool(b) => {
                *self = b;
                Ok(())
            }
            _ => Err(TypeError),
        }
    }
}

/// A Go slice: `null` makes it nil, which is the empty `Vec` here. As in
/// Go, an array decodes into the elements already there and the slice is
/// cut to its length.
///
/// For callers that decode multiple times into one slice and need Go's
/// capacity reuse of elements past the length, use [`Slice`].
impl<T: Decode + Default> Decode for Vec<T> {
    fn decode(&mut self, src: &[u8]) -> Result<(), TypeError> {
        match shape(src)? {
            Shape::Null => {
                self.clear();
                Ok(())
            }
            Shape::Array(elements) => {
                let len = elements.len();
                for (i, element) in elements.into_iter().enumerate() {
                    if i == self.len() {
                        self.push(T::default());
                    }
                    self[i].decode(element)?;
                }
                self.truncate(len);
                Ok(())
            }
            _ => Err(TypeError),
        }
    }
}

/// A Go slice that preserves elements past its length up to its capacity,
/// matching Go's `encoding/json` when decoding multiple times into one slice.
///
/// [`Default`] is Go's `nil` slice. Decoding `null` resets it to `nil`
/// (capacity 0), decoding `[]` resets it to an empty non-nil slice
/// (capacity 0), and decoding a non-empty array reuses backing elements in
/// `0..cap`.
#[derive(Debug, Clone)]
pub struct Slice<T> {
    backing: Option<Vec<T>>,
    len: usize,
}

impl<T> Default for Slice<T> {
    fn default() -> Self {
        Self::nil()
    }
}

impl<T> Slice<T> {
    pub const fn nil() -> Self {
        Self {
            backing: None,
            len: 0,
        }
    }

    pub fn from_vec(values: Vec<T>) -> Self {
        let len = values.len();
        Self {
            backing: Some(values),
            len,
        }
    }

    pub fn is_nil(&self) -> bool {
        self.backing.is_none()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn cap(&self) -> usize {
        self.backing.as_ref().map_or(0, Vec::len)
    }

    pub fn as_slice(&self) -> &[T] {
        self.backing.as_deref().map_or(&[], |buf| &buf[..self.len])
    }

    pub fn as_mut_slice(&mut self) -> &mut [T] {
        self.backing
            .as_deref_mut()
            .map_or(&mut [], |buf| &mut buf[..self.len])
    }

    /// Shortens the slice to `len` without dropping elements in `len..cap`,
    /// matching Go's `s = s[:len]`.
    pub fn truncate(&mut self, len: usize) {
        self.len = self.len.min(len);
    }

    pub fn into_vec(self) -> Vec<T> {
        let mut values = self.backing.unwrap_or_default();
        values.truncate(self.len);
        values
    }
}

impl<T> std::ops::Deref for Slice<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T> std::ops::DerefMut for Slice<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        self.as_mut_slice()
    }
}

impl<T> AsRef<[T]> for Slice<T> {
    fn as_ref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T> From<Vec<T>> for Slice<T> {
    fn from(values: Vec<T>) -> Self {
        Self::from_vec(values)
    }
}

impl<T: PartialEq> PartialEq for Slice<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<T: Eq> Eq for Slice<T> {}

impl<T: Decode + Default> Decode for Slice<T> {
    fn decode(&mut self, src: &[u8]) -> Result<(), TypeError> {
        match shape(src)? {
            Shape::Null => {
                self.backing = None;
                self.len = 0;
                Ok(())
            }
            Shape::Array(elements) if elements.is_empty() => {
                self.backing = Some(Vec::new());
                self.len = 0;
                Ok(())
            }
            Shape::Array(elements) => {
                let new_len = elements.len();
                let buf = self.backing.get_or_insert_with(Vec::new);
                let mut first_err: Option<TypeError> = None;
                for (i, element) in elements.into_iter().enumerate() {
                    if i == buf.len() {
                        buf.push(T::default());
                    }
                    if i >= self.len {
                        self.len = i + 1;
                    }
                    if let Err(err) = buf[i].decode(element)
                        && first_err.is_none()
                    {
                        first_err = Some(err);
                    }
                }
                self.len = new_len;
                match first_err {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            }
            _ => Err(TypeError),
        }
    }
}

/// Go's `json.RawMessage`: the text of the value, `null` included. Nothing
/// is Go's nil.
pub type RawMessage = Option<Vec<u8>>;

impl Decode for RawMessage {
    fn decode(&mut self, src: &[u8]) -> Result<(), TypeError> {
        let mut reader = Reader::new(src);
        reader.next()?;
        let from = reader.start();
        while reader.open() > 0 {
            reader.next()?;
        }
        let to = reader.end();
        // Only white space may follow the value, as for Go's Unmarshal.
        if reader.next()?.is_some() {
            return Err(TypeError);
        }
        *self = Some(src[from..to].to_vec());
        Ok(())
    }
}

/// Canonical single-character representative under Go's `unicode.SimpleFold`:
/// the minimum Unicode scalar value in `c`'s fold orbit (ASCII folds to
/// uppercase `'A'..='Z'` so Kelvin `U+212A` -> `'K'` and long-s `U+017F` ->
/// `'S'` match ASCII identically to Go's `strings.EqualFold`, while Turkish
/// dotless `ı` (`U+0131`) stays distinct from `'i'`/`'I'`).
fn fold_char(c: char) -> u32 {
    const MASK21: u64 = 0x1f_ffff;
    const DELTA_BIAS: i32 = 0x10_0000;
    let cp = c as u32;
    if cp < 0x80 {
        return if (cp as u8).is_ascii_lowercase() {
            cp - 32
        } else {
            cp
        };
    }
    let runs = simplefold_table::SIMPLE_FOLD_RUNS;
    let idx = runs.partition_point(|&w| ((w & MASK21) as u32) <= cp);
    if let Some(&w) = idx.checked_sub(1).and_then(|i| runs.get(i)) {
        let lo = (w & MASK21) as u32;
        let hi = ((w >> 21) & MASK21) as u32;
        let stride = if ((w >> 42) & 1) == 1 { 2u32 } else { 1u32 };
        let delta = (((w >> 43) & MASK21) as i32) - DELTA_BIAS;
        if cp <= hi && (cp - lo).is_multiple_of(stride) {
            return (cp as i32 + delta) as u32;
        }
    }
    cp
}

/// Go's `strings.EqualFold`: case-insensitive equality under Unicode simple
/// case folding, used by `encoding/json` when no struct field matches a key
/// name exactly.
pub fn equal_fold(a: &str, b: &str) -> bool {
    let mut ac = a.chars();
    let mut bc = b.chars();
    loop {
        match (ac.next(), bc.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) if x == y || fold_char(x) == fold_char(y) => {}
            _ => return false,
        }
    }
}

/// Decodes the members of an object into the fields of a Go struct:
/// `field` is given each name and the text of its value, and answers
/// nothing for a name the struct does not have, which is refused as with
/// `DisallowUnknownFields`.
pub fn decode_fields<'a>(
    src: &'a [u8],
    mut field: impl FnMut(&str, &'a [u8]) -> Option<Result<(), TypeError>>,
) -> Result<(), TypeError> {
    match shape(src)? {
        Shape::Null => Ok(()),
        Shape::Object(members) => members
            .into_iter()
            .try_for_each(|(name, value)| field(&name, value).unwrap_or(Err(TypeError))),
        _ => Err(TypeError),
    }
}

/// Implements [`Decode`] for a struct, as Go decodes one with these `json`
/// tags and `DisallowUnknownFields`: exact field names match first, then
/// Unicode simple case-folded names in declaration order.
#[macro_export]
macro_rules! decode_struct {
    ($type:ty { $($field:ident: $name:literal),+ $(,)? }) => {
        impl $crate::Decode for $type {
            fn decode(&mut self, src: &[u8]) -> Result<(), $crate::TypeError> {
                $crate::decode_fields(src, |name, value| {
                    match name {
                        $($name => return Some($crate::Decode::decode(&mut self.$field, value)),)+
                        _ => {}
                    }
                    $(
                        if $crate::equal_fold(name, $name) {
                            return Some($crate::Decode::decode(&mut self.$field, value));
                        }
                    )+
                    None
                })
            }
        }
    };
}
