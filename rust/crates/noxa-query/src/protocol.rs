//! TS3-style ServerQuery text protocol encoding, escaping, command parsing,
//! and bounded line reading (port of `internal/query/protocol.go`,
//! `commands.go`, and `readQueryLine` in `server.go`).

use std::collections::HashMap;
use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

// Error IDs (TS3-flavored).
pub const ERR_OK: i32 = 0;
pub const ERR_UNKNOWN_COMMAND: i32 = 256;
pub const ERR_INVALID_PARAMETER: i32 = 512;
pub const ERR_LOGIN_FAILED: i32 = 520;
pub const ERR_ROLE_CONFLICT: i32 = 521;
pub const ERR_CHANNEL_FULL: i32 = 777;
pub const ERR_SERVER_ERROR: i32 = 1024;
pub const ERR_TOO_MANY_CONNECTIONS: i32 = 1539;
pub const ERR_INSUFFICIENT_PERMISSIONS: i32 = 2568;

/// Default maximum accepted ServerQuery command line length in bytes (512 KiB).
pub const DEFAULT_MAX_LINE_LENGTH: usize = 512 * 1024;

/// Encodes a value for the TS3-style ServerQuery protocol.
///
/// Escapes `\`, ` `, `|`, `/`, `\n`, `\r`, `\t`, and strips all remaining
/// Unicode control characters (ESC, BEL, DEL, C1 controls, ...) so
/// user-controlled values cannot inject terminal escape sequences.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            ' ' => out.push_str(r"\s"),
            '|' => out.push_str(r"\p"),
            '/' => out.push_str(r"\/"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Decodes a TS3-style escaped value. Unknown escape sequences keep the
/// character after the backslash; a trailing backslash is preserved literally.
pub fn unescape(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' || i + 1 >= bytes.len() {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        match bytes[i] {
            b's' => out.push(b' '),
            b'p' => out.push(b'|'),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'/' => out.push(b'/'),
            b'\\' => out.push(b'\\'),
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Formats the terminating `error id=<n> msg=<escaped>\n` status line.
pub fn error_line(id: i32, msg: &str) -> String {
    format!("error id={id} msg={}\n", escape(msg))
}

/// A parsed ServerQuery command line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Command {
    pub name: String,
    pub args: HashMap<String, String>,
    pub positional: Vec<String>,
}

/// Splits a command line into lowercased command name, `key=value` arguments
/// (unescaped), and positional tokens (unescaped).
///
/// Splits on ASCII whitespace (`' '`, `'\t'`, `'\r'`, `'\n'`) only, preserving
/// non-ASCII Unicode spaces inside values. For `login`, all tokens after the
/// command name are kept positional so base64 unique IDs ending in `=` are
/// never split as `key=value`.
pub fn parse_command(line: &str) -> Command {
    let mut fields = line
        .split([' ', '\t', '\r', '\n'])
        .filter(|s| !s.is_empty());
    let mut cmd = Command::default();
    let Some(first) = fields.next() else {
        return cmd;
    };
    cmd.name = first.to_lowercase();

    if cmd.name == "login" {
        for f in fields {
            cmd.positional.push(unescape(f));
        }
        return cmd;
    }

    for f in fields {
        if let Some((k, v)) = f.split_once('=') {
            cmd.args.insert(unescape(k), unescape(v));
        } else {
            cmd.positional.push(unescape(f));
        }
    }
    cmd
}

/// Error returned by [`read_query_line`].
#[derive(Debug)]
pub enum LineReadError {
    TooLong,
    Eof,
    Io(io::Error),
}

/// Reads one LF-terminated command line with a strict upper bound of `limit`
/// bytes (not counting one optional CR directly before LF). Fails immediately
/// with [`LineReadError::TooLong`] as soon as the limit is exceeded without
/// draining to a newline.
pub async fn read_query_line<R: AsyncBufRead + Unpin>(
    r: &mut R,
    limit: usize,
) -> Result<String, LineReadError> {
    let limit = if limit == 0 {
        DEFAULT_MAX_LINE_LENGTH
    } else {
        limit
    };
    let mut line = Vec::new();
    loop {
        let buf = r.fill_buf().await.map_err(LineReadError::Io)?;
        if buf.is_empty() {
            return Err(LineReadError::Eof);
        }
        let mut consumed = 0usize;
        for &b in buf {
            consumed += 1;
            if b == b'\n' {
                r.consume(consumed);
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(String::from_utf8_lossy(&line).into_owned());
            }
            if line.len() > limit || (line.len() == limit && b != b'\r') {
                r.consume(consumed);
                return Err(LineReadError::TooLong);
            }
            line.push(b);
        }
        r.consume(consumed);
    }
}
