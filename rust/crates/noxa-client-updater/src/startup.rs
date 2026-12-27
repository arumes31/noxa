//! Startup readiness handshake, child/restored environment construction, and
//! concurrent-safe one-shot startup confirmation (port of
//! `client/updater_startup.go`).

use std::net::SocketAddr;
use std::time::Duration;

use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::Error;
use crate::operation::CancelToken;

/// Environment variable carrying the loopback TCP address for readiness ACK.
pub const UPDATE_READY_ADDRESS_ENV: &str = "NOXA_UPDATE_READY_ADDRESS";
/// Environment variable carrying the 32-byte hex readiness challenge nonce.
pub const UPDATE_READY_NONCE_ENV: &str = "NOXA_UPDATE_READY_NONCE";
/// Environment variable marking a relaunched previous version after rollback.
pub const UPDATE_RESTORED_ENV: &str = "NOXA_UPDATE_RESTORED";
/// Per-connection I/O timeout for readiness and handover signals.
pub const UPDATE_READY_IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Loopback TCP readiness listener authenticated with a 32-byte random nonce
/// and exact child PID.
pub struct UpdateReadiness {
    listener: TcpListener,
    address: SocketAddr,
    nonce: [u8; 32],
    nonce_hex: String,
}

impl UpdateReadiness {
    /// Binds a fresh `127.0.0.1:0` listener with a random 32-byte nonce.
    pub async fn bind() -> Result<Self, Error> {
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce)
            .map_err(|e| Error::msg(format!("create update startup challenge: {e}")))?;
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| Error::msg(format!("listen for update startup: {e}")))?;
        let address = listener
            .local_addr()
            .map_err(|e| Error::msg(format!("listen for update startup: {e}")))?;
        Ok(Self {
            listener,
            address,
            nonce,
            nonce_hex: hex::encode(nonce),
        })
    }

    /// Returns the `127.0.0.1:<port>` address string.
    #[must_use]
    pub fn address(&self) -> String {
        self.address.to_string()
    }

    /// Returns the hex-encoded 32-byte challenge nonce.
    #[must_use]
    pub fn nonce(&self) -> &str {
        &self.nonce_hex
    }

    /// Returns the raw 32-byte challenge nonce.
    #[must_use]
    pub(crate) fn nonce_bytes(&self) -> [u8; 32] {
        self.nonce
    }

    /// Exposes the underlying listener for handover signal serving.
    pub(crate) fn listener(&self) -> &TcpListener {
        &self.listener
    }

    /// Waits until the child with `child_pid` connects and presents the exact
    /// 40-byte frame (`32-byte nonce || BE u64 child_pid`), or until `cancel`
    /// fires.
    pub async fn wait(&self, cancel: &CancelToken, child_pid: u64) -> Result<(), Error> {
        loop {
            cancel.check()?;
            let accept_res = tokio::select! {
                res = self.listener.accept() => res,
                () = cancel.cancelled() => {
                    cancel.check()?;
                    return Err(Error::Cancelled);
                }
            };
            let (mut stream, _) = accept_res?;
            let accepted = accept_readiness_conn(&mut stream, &self.nonce, child_pid, cancel).await;
            let _ = stream.shutdown().await;
            if accepted {
                return Ok(());
            }
            cancel.check()?;
        }
    }
}

async fn accept_readiness_conn(
    stream: &mut TcpStream,
    nonce: &[u8; 32],
    child_pid: u64,
    cancel: &CancelToken,
) -> bool {
    let mut message = [0u8; 40];
    let read_res = tokio::select! {
        res = tokio::time::timeout(UPDATE_READY_IO_TIMEOUT, stream.read_exact(&mut message)) => res,
        () = cancel.cancelled() => return false,
    };
    if !matches!(read_res, Ok(Ok(_))) {
        return false;
    }
    let nonce_ok = bool::from(message[..32].ct_eq(nonce));
    let pid_ok = u64::from_be_bytes(message[32..40].try_into().expect("8 bytes")) == child_pid;
    if !nonce_ok || !pid_ok {
        return false;
    }
    let write_res = tokio::select! {
        res = tokio::time::timeout(UPDATE_READY_IO_TIMEOUT, stream.write_all(&[1u8])) => res,
        () = cancel.cancelled() => return false,
    };
    matches!(write_res, Ok(Ok(())))
}

/// Builds a child process environment with any stale readiness/restored
/// variables stripped (case-insensitively) and fresh readiness values added.
#[must_use]
pub fn update_child_environment(
    env: &[(String, String)],
    address: &str,
    nonce: &str,
) -> Vec<(String, String)> {
    let mut clean: Vec<(String, String)> = env
        .iter()
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case(UPDATE_READY_ADDRESS_ENV)
                && !k.eq_ignore_ascii_case(UPDATE_READY_NONCE_ENV)
                && !k.eq_ignore_ascii_case(UPDATE_RESTORED_ENV)
                && !k.eq_ignore_ascii_case(crate::handover::UPDATE_HANDOVER_ENV)
        })
        .cloned()
        .collect();
    clean.push((UPDATE_READY_ADDRESS_ENV.to_owned(), address.to_owned()));
    clean.push((UPDATE_READY_NONCE_ENV.to_owned(), nonce.to_owned()));
    clean
}

/// Builds the environment for a relaunched previous version after rollback,
/// marking `NOXA_UPDATE_RESTORED=1`.
#[must_use]
pub fn restored_child_environment(
    env: &[(String, String)],
    address: &str,
    nonce: &str,
) -> Vec<(String, String)> {
    let mut out = update_child_environment(env, address, nonce);
    out.push((UPDATE_RESTORED_ENV.to_owned(), "1".to_owned()));
    out
}

/// Reports whether both readiness environment variables are present, indicating
/// this process was launched by the updater.
#[must_use]
pub fn update_launched_process<F>(mut getenv: F) -> bool
where
    F: FnMut(&str) -> Option<String>,
{
    let addr = getenv(UPDATE_READY_ADDRESS_ENV).unwrap_or_default();
    let nonce = getenv(UPDATE_READY_NONCE_ENV).unwrap_or_default();
    !addr.is_empty() && !nonce.is_empty()
}

/// Validates and parses an exact `127.0.0.1:<nonzero_port>` endpoint plus
/// 32-byte hex nonce and positive process ID.
pub(crate) fn parse_readiness_endpoint(
    address: &str,
    nonce: &str,
    process_id: u64,
    invalid_message: &str,
) -> Result<(SocketAddr, [u8; 32]), Error> {
    let Some((host, port_str)) = address.rsplit_once(':') else {
        return Err(Error::msg(invalid_message));
    };
    if host != "127.0.0.1" {
        return Err(Error::msg(invalid_message));
    }
    let port: u16 = port_str.parse().map_err(|_| Error::msg(invalid_message))?;
    if port == 0 || process_id == 0 {
        return Err(Error::msg(invalid_message));
    }
    let raw_nonce = hex::decode(nonce).map_err(|_| Error::msg(invalid_message))?;
    let challenge: [u8; 32] = raw_nonce
        .try_into()
        .map_err(|_| Error::msg(invalid_message))?;
    let addr: SocketAddr = format!("127.0.0.1:{port}")
        .parse()
        .map_err(|_| Error::msg(invalid_message))?;
    Ok((addr, challenge))
}

/// Child side of the startup readiness handshake: validates the loopback
/// endpoint and nonce, sends `nonce || BE u64(pid)`, and awaits `1u8` ack.
pub async fn confirm_update_readiness(
    address: &str,
    nonce: &str,
    process_id: u64,
) -> Result<(), Error> {
    let (addr, challenge) = parse_readiness_endpoint(
        address,
        nonce,
        process_id,
        "invalid update startup challenge",
    )?;
    let mut stream = tokio::time::timeout(UPDATE_READY_IO_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| Error::msg("confirm update startup: timed out"))?
        .map_err(|e| Error::msg(format!("confirm update startup: {e}")))?;

    let mut message = [0u8; 40];
    message[..32].copy_from_slice(&challenge);
    message[32..40].copy_from_slice(&process_id.to_be_bytes());

    tokio::time::timeout(UPDATE_READY_IO_TIMEOUT, stream.write_all(&message))
        .await
        .map_err(|_| Error::msg("confirm update startup: write timed out"))??;
    let mut ack = [0u8; 1];
    tokio::time::timeout(UPDATE_READY_IO_TIMEOUT, stream.read_exact(&mut ack))
        .await
        .map_err(|_| Error::msg("confirm update startup: ack timed out"))??;
    if ack[0] != 1 {
        return Err(Error::msg("update startup confirmation was rejected"));
    }
    Ok(())
}

/// Serializes startup readiness confirmation so concurrent or repeated frontend
/// calls acknowledge at most once and stay idempotent afterwards.
pub struct StartupConfirmation {
    state: Mutex<Option<(String, String)>>,
    started_after_update: bool,
    started_after_restore: bool,
}

impl StartupConfirmation {
    /// Captures startup flags and readiness credentials at process launch.
    #[must_use]
    pub fn from_env<F>(mut getenv: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let addr = getenv(UPDATE_READY_ADDRESS_ENV).unwrap_or_default();
        let nonce = getenv(UPDATE_READY_NONCE_ENV).unwrap_or_default();
        let restored = getenv(UPDATE_RESTORED_ENV).as_deref() == Some("1");
        let started_after_update = !addr.is_empty() && !nonce.is_empty();
        let pending = if addr.is_empty() && nonce.is_empty() {
            None
        } else {
            Some((addr, nonce))
        };
        Self {
            state: Mutex::new(pending),
            started_after_update,
            started_after_restore: restored,
        }
    }

    /// Reports whether this process was launched by the updater.
    #[must_use]
    pub fn started_after_update(&self, has_incoming_handover: bool) -> bool {
        self.started_after_update && !has_incoming_handover
    }

    /// Reports whether this process was relaunched as the restored previous version.
    #[must_use]
    pub fn update_restored(&self) -> bool {
        self.started_after_restore
    }

    /// Consumes the captured readiness challenge once a handshake succeeds and
    /// sends the loopback confirmation for `process_id`. Concurrent callers wait
    /// for the in-flight handshake to finish before returning, and failed or
    /// cancelled handshakes preserve the challenge so a subsequent call can retry
    /// rather than returning `Ok(())` without a readiness ACK.
    pub async fn confirm(&self, process_id: u64) -> Result<(), Error> {
        let mut guard = self.state.lock().await;
        let Some((addr, nonce)) = guard.as_ref().cloned() else {
            return Ok(());
        };
        confirm_update_readiness(&addr, &nonce, process_id).await?;
        *guard = None;
        Ok(())
    }
}
