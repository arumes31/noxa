//! ServerQuery line-based protocol client with bounded 8 MiB raw-byte
//! response limits, command-aware timeouts, and escaped JSON RPC helpers.

use std::time::{Duration, Instant};

use noxa_authorization::{MemberPage, MemberQuery, RoleChange};
use noxa_netproto::{
    AccessCheck, AccessCheckResult, RoleChangeResult, RoleChannelChange, RoleChannelQuery,
    RoleChannelResult, RoleChannelState, RoleState, WireDecode, WireEncode,
};

use crate::READ_TIMEOUT;
use crate::role_protocol::{e2e_authorization_model, escape_e2e_query, unescape_e2e_query};
use crate::stream::{ControlStream, TcpControlStream, clear_e2e_read_deadline};
use crate::tls::connect_tcp_timeout;

/// 8 MiB response limit (counting raw bytes including `\r`).
pub const MAX_QUERY_RESPONSE_BYTES: u64 = 8 << 20;

/// Returns the bounded response timeout for a ServerQuery command.
#[must_use]
pub fn query_response_timeout(command: &str) -> Duration {
    let name = command.split_once(' ').map_or(command, |(n, _)| n);
    match name {
        "rolechange" | "channelchange" => Duration::from_secs(45),
        "rolelist" | "rolemembers" | "accesscheck" | "channelquery" => Duration::from_secs(15),
        _ => READ_TIMEOUT,
    }
}

const LINE_READER_BUF_SIZE: usize = 8192;

/// Wraps a [`ControlStream`] for buffered line-based reads with an exact
/// raw-byte counter (including `\r` and `\n`, excluding unread tail bytes).
pub struct LineReader {
    pub conn: Box<dyn ControlStream>,
    buf: Vec<u8>,
    read_buf: Vec<u8>,
    pos: usize,
    filled: usize,
    pub read_bytes: u64,
}

impl LineReader {
    pub fn new(conn: Box<dyn ControlStream>) -> Self {
        Self {
            conn,
            buf: Vec::new(),
            read_buf: vec![0u8; LINE_READER_BUF_SIZE],
            pos: 0,
            filled: 0,
            read_bytes: 0,
        }
    }

    /// Reads one `\n`-terminated line (stripping trailing `\r`), clearing the
    /// read deadline on every exit.
    pub fn read_line(&mut self, timeout: Duration) -> Result<String, String> {
        let deadline = Instant::now() + timeout;
        let _ = self.conn.set_read_deadline(Some(deadline));
        let res = (|| {
            loop {
                if self.pos < self.filled {
                    let slice = &self.read_buf[self.pos..self.filled];
                    if let Some(nl_offset) = slice.iter().position(|&b| b == b'\n') {
                        let chunk = &slice[..nl_offset];
                        if self.buf.len() + chunk.len() > MAX_QUERY_RESPONSE_BYTES as usize {
                            return Err("query line exceeds response limit".to_owned());
                        }
                        self.buf.extend_from_slice(chunk);
                        let consumed = nl_offset + 1;
                        self.pos += consumed;
                        self.read_bytes += consumed as u64;
                        let raw = std::mem::take(&mut self.buf);
                        let line = String::from_utf8(raw).map_err(|e| e.to_string())?;
                        return Ok(line.trim_end_matches('\r').to_owned());
                    }
                    if self.buf.len() + slice.len() > MAX_QUERY_RESPONSE_BYTES as usize {
                        return Err("query line exceeds response limit".to_owned());
                    }
                    self.buf.extend_from_slice(slice);
                    let consumed = slice.len();
                    self.pos = self.filled;
                    self.read_bytes += consumed as u64;
                }
                if Instant::now() >= deadline {
                    return Err("i/o timeout".to_owned());
                }
                self.pos = 0;
                self.filled = 0;
                let n = self
                    .conn
                    .read(&mut self.read_buf)
                    .map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("EOF".to_owned());
                }
                self.filled = n;
            }
        })();
        clear_e2e_read_deadline(self.conn.as_mut());
        res
    }
}

/// Authenticated ServerQuery session.
pub struct QuerySession {
    pub r: LineReader,
}

impl QuerySession {
    pub fn from_stream(conn: Box<dyn ControlStream>) -> Self {
        Self {
            r: LineReader::new(conn),
        }
    }

    pub fn close(&mut self) {
        let _ = self.r.conn.close();
    }

    /// Sends one command line and collects reply lines up to `error id=...`.
    pub fn cmd(&mut self, command: &str) -> Result<Vec<String>, String> {
        let wire = format!("{command}\n");
        self.r
            .conn
            .write_all(wire.as_bytes())
            .map_err(|e| e.to_string())?;
        self.r.conn.flush().map_err(|e| e.to_string())?;
        let mut lines = Vec::new();
        let start_bytes = self.r.read_bytes;
        let deadline = Instant::now() + query_response_timeout(command);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("query response timed out".to_owned());
            }
            let line = self.r.read_line(remaining)?;
            if self.r.read_bytes - start_bytes > MAX_QUERY_RESPONSE_BYTES {
                return Err("query response exceeds limit".to_owned());
            }
            let done = line.starts_with("error id=");
            lines.push(line);
            if done {
                return Ok(lines);
            }
        }
    }
}

/// Dials ServerQuery, reads the two-line banner, and authenticates with the
/// escaped credentials and required `authorization_model`.
pub fn dial_query(
    addr: &str,
    uid: &str,
    password: &str,
    models: &[&str],
) -> Result<QuerySession, String> {
    let model = e2e_authorization_model(models)?;
    let tcp = connect_tcp_timeout(addr, READ_TIMEOUT)?;
    let mut q = QuerySession::from_stream(Box::new(TcpControlStream::new(tcp)));
    // Banner: two lines.
    q.r.read_line(READ_TIMEOUT)?;
    q.r.read_line(READ_TIMEOUT)?;
    let command = format!(
        "login {} {} authorization_model={model}",
        escape_e2e_query(uid),
        escape_e2e_query(password)
    );
    let lines = q.cmd(&command)?;
    let last = lines.last().map(String::as_str).unwrap_or("");
    if last != "error id=0 msg=ok" {
        q.close();
        return Err(format!("query login failed: {last}"));
    }
    if lines.len() != 2 || lines[0] != format!("authorization_model={model}") {
        q.close();
        return Err("query server did not confirm the selected authorization model".to_owned());
    }
    Ok(q)
}

/// Trait for JSON payloads sent as `data=<escaped>` on ServerQuery.
pub trait QueryEncode {
    fn encode_query_json(&self) -> Result<String, String>;
}

/// Trait for JSON payloads decoded from `data=<escaped>` on ServerQuery.
pub trait QueryDecode: Sized {
    fn decode_query_json(raw: &str) -> Result<Self, String>;
}

macro_rules! impl_wire_query_codec {
    ($($ty:ty),* $(,)?) => {
        $(
            impl QueryEncode for $ty {
                fn encode_query_json(&self) -> Result<String, String> {
                    let mut buf = Vec::new();
                    self.wire_encode(&mut buf)?;
                    String::from_utf8(buf).map_err(|e| e.to_string())
                }
            }

            impl QueryDecode for $ty {
                fn decode_query_json(raw: &str) -> Result<Self, String> {
                    let mut out = Self::default();
                    out.wire_decode(raw.as_bytes())?;
                    Ok(out)
                }
            }
        )*
    };
}

impl_wire_query_codec!(
    RoleState,
    RoleChange,
    RoleChangeResult,
    RoleChannelQuery,
    RoleChannelState,
    RoleChannelChange,
    RoleChannelResult,
    AccessCheck,
    AccessCheckResult,
);

impl QueryEncode for MemberQuery {
    fn encode_query_json(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|e| e.to_string())
    }
}

impl QueryDecode for MemberPage {
    fn decode_query_json(raw: &str) -> Result<Self, String> {
        serde_json::from_str(raw).map_err(|e| e.to_string())
    }
}

impl QueryEncode for serde_json::Value {
    fn encode_query_json(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|e| e.to_string())
    }
}

impl QueryDecode for serde_json::Value {
    fn decode_query_json(raw: &str) -> Result<Self, String> {
        serde_json::from_str(raw).map_err(|e| e.to_string())
    }
}

/// Builds a ServerQuery command line (`<name>` or `<name> data=<escaped>`).
pub fn e2e_query_command<Req: QueryEncode>(
    name: &str,
    request: Option<&Req>,
) -> Result<String, String> {
    let mut command = name.to_owned();
    if let Some(req) = request {
        let payload = req.encode_query_json()?;
        command.push_str(" data=");
        command.push_str(&escape_e2e_query(&payload));
    }
    Ok(command)
}

/// Executes a ServerQuery command and decodes the single `data=...` JSON line.
pub fn e2e_query_json<Req: QueryEncode, Resp: QueryDecode>(
    q: &mut QuerySession,
    name: &str,
    request: Option<&Req>,
) -> Result<Resp, String> {
    let command = e2e_query_command(name, request)?;
    let lines = q.cmd(&command).map_err(|e| format!("{name}: {e}"))?;
    if lines.len() != 2 || lines[1] != "error id=0 msg=ok" || !lines[0].starts_with("data=") {
        return Err(format!("{name} did not return one successful JSON result"));
    }
    let escaped = lines[0].strip_prefix("data=").unwrap_or("");
    let value = unescape_e2e_query(escaped)?;
    Resp::decode_query_json(&value)
}

/// Convenience helper for no-request JSON queries (e.g., `rolelist`).
pub fn e2e_query_json_empty<Resp: QueryDecode>(
    q: &mut QuerySession,
    name: &str,
) -> Result<Resp, String> {
    e2e_query_json::<serde_json::Value, Resp>(q, name, None)
}
