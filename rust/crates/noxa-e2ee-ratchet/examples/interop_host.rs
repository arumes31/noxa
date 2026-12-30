//! Test-only JSON pipe host for native Rust / browser WASM ratchet interoperability.

use std::io::{self, BufRead as _, Write as _};
use std::process::ExitCode;

use base64::{Engine as _, prelude::BASE64_STANDARD};
use noxa_e2ee_ratchet::{Binding, Engine, Envelope, MAX_INPUT, Request};
use serde::Deserialize;
use zeroize::Zeroize as _;

#[derive(Deserialize)]
struct WireRequest {
    #[serde(default)]
    op: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    account: String,
    #[serde(default)]
    session: String,
    #[serde(default)]
    peer_identity: String,
    #[serde(default)]
    one_time_key: String,
    #[serde(default)]
    count: usize,
    #[serde(default)]
    binding: Option<Binding>,
    #[serde(default)]
    plaintext: String,
    #[serde(default)]
    envelope: Option<Envelope>,
}

impl Drop for WireRequest {
    fn drop(&mut self) {
        self.key.zeroize();
        self.plaintext.zeroize();
    }
}

fn write_error(stdout: &mut impl io::Write, message: &str) -> io::Result<()> {
    serde_json::to_writer(&mut *stdout, &serde_json::json!({ "error": message }))?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}

fn main() -> ExitCode {
    let engine = Engine::new();
    let stdin = io::stdin();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut stdout = io::stdout().lock();
    let mut buf = Vec::with_capacity(4096);

    loop {
        buf.clear();
        let n = match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return ExitCode::FAILURE,
        };
        if n > MAX_INPUT + 2 {
            let _ = write_error(&mut stdout, "ratchet request too large");
            continue;
        }
        let line = buf
            .strip_suffix(b"\n")
            .unwrap_or(&buf)
            .strip_suffix(b"\r")
            .unwrap_or_else(|| buf.strip_suffix(b"\n").unwrap_or(&buf));
        let wire: WireRequest = match serde_json::from_slice(line) {
            Ok(r) => r,
            Err(_) => {
                let _ = write_error(&mut stdout, "invalid request");
                continue;
            }
        };
        let Ok(key) = BASE64_STANDARD.decode(wire.key.as_bytes()) else {
            let _ = write_error(&mut stdout, "invalid request");
            continue;
        };
        let req = Request {
            op: wire.op.clone(),
            key,
            account: wire.account.clone(),
            session: wire.session.clone(),
            peer_identity: wire.peer_identity.clone(),
            one_time_key: wire.one_time_key.clone(),
            count: wire.count,
            binding: wire.binding.clone(),
            plaintext: wire.plaintext.clone(),
            envelope: wire.envelope.clone(),
        };
        match engine.apply(&req) {
            Ok(out) => {
                if serde_json::to_writer(&mut stdout, &out).is_err()
                    || stdout.write_all(b"\n").is_err()
                    || stdout.flush().is_err()
                {
                    return ExitCode::FAILURE;
                }
            }
            Err(err) => {
                if write_error(&mut stdout, &err.to_string()).is_err() {
                    return ExitCode::FAILURE;
                }
            }
        }
    }
    ExitCode::SUCCESS
}
