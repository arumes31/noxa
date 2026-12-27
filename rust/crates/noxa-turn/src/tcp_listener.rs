//! Bounded pre-auth TCP listener with per-source IPv6 `/64` quotas, fixed
//! pre-auth deadlines (immune to byte trickling), and allocation admission
//! lifecycle (port of `internal/turn/tcp_listener.go`).

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use noxa_auth::source_address_key;
use noxa_traffic::Counter;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::AbortHandle;

use crate::proxy_listener::{ProxyListener, ProxyStream};

/// Maximum unauthenticated concurrent TCP streams per IPv4 address or IPv6 `/64`.
pub const MAX_PENDING_PER_SOURCE: usize = 4;

/// Hard ceiling on total concurrent TCP connections per listener.
pub const MAX_TCP_CONNECTIONS: usize = 512;

/// Default fixed lifetime for unauthenticated TCP streams (10 seconds).
pub const DEFAULT_PRE_AUTH_LIFETIME: Duration = Duration::from_secs(10);

const TCP_READ_TIMEOUT: Duration = Duration::from_secs(60);
const TCP_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) const ACCEPT_BACKOFF_INITIAL: Duration = Duration::from_millis(5);
pub(crate) const ACCEPT_BACKOFF_MAX: Duration = Duration::from_millis(100);

/// Classifies transient `TcpListener::accept()` errors (peer resets/aborts,
/// fd exhaustion `EMFILE`/`ENFILE`, buffer exhaustion, interrupts) that should
/// be retried with bounded backoff rather than permanently terminating the
/// accept loop.
pub(crate) fn is_recoverable_accept_error(err: &io::Error) -> bool {
    if let Some(code) = err.raw_os_error() {
        #[cfg(target_os = "linux")]
        if matches!(code, 23 | 24 | 12 | 105) {
            // ENFILE=23, EMFILE=24, ENOMEM=12, ENOBUFS=105
            return true;
        }
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd"
        ))]
        if matches!(code, 23 | 24 | 12 | 55) {
            // ENFILE=23, EMFILE=24, ENOMEM=12, ENOBUFS=55
            return true;
        }
        #[cfg(windows)]
        if matches!(code, 10024 | 10055) {
            // WSAEMFILE=10024, WSAENOBUFS=10055
            return true;
        }
    }
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::TimedOut
            | io::ErrorKind::NotConnected
            | io::ErrorKind::OutOfMemory
            | io::ErrorKind::Other
    )
}

/// Computes the next bounded exponential backoff delay for recoverable accept errors.
pub(crate) fn next_accept_backoff(current: Duration) -> Duration {
    current
        .saturating_mul(2)
        .clamp(ACCEPT_BACKOFF_INITIAL, ACCEPT_BACKOFF_MAX)
}

/// Underlying TCP stream source (direct TCP or PROXY-unwrapped TCP).
pub enum RawTcpStream {
    Direct(TcpStream),
    Proxied(ProxyStream),
}

impl AsyncRead for RawTcpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Direct(s) => Pin::new(s).poll_read(cx, buf),
            Self::Proxied(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RawTcpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Direct(s) => Pin::new(s).poll_write(cx, buf),
            Self::Proxied(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Direct(s) => Pin::new(s).poll_flush(cx),
            Self::Proxied(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Direct(s) => Pin::new(s).poll_shutdown(cx),
            Self::Proxied(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Underlying listener source.
pub enum RawTcpListener {
    Direct {
        listener: Mutex<Option<Arc<TcpListener>>>,
        local_addr: SocketAddr,
    },
    Proxied(Arc<ProxyListener>),
}

impl RawTcpListener {
    /// Wraps a direct [`TcpListener`], caching its local address so
    /// [`LimitedTcpListener::close`] immediately releases the bound socket.
    pub fn direct(listener: TcpListener) -> io::Result<Self> {
        let local_addr = listener.local_addr()?;
        Ok(Self::Direct {
            listener: Mutex::new(Some(Arc::new(listener))),
            local_addr,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        match self {
            Self::Direct { local_addr, .. } => Ok(*local_addr),
            Self::Proxied(l) => Ok(l.local_addr()),
        }
    }

    async fn accept(&self) -> io::Result<(RawTcpStream, SocketAddr)> {
        match self {
            Self::Direct { listener, .. } => {
                let sock = listener
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "listener closed"))?;
                let (stream, addr) = sock.accept().await?;
                Ok((RawTcpStream::Direct(stream), addr))
            }
            Self::Proxied(l) => {
                let stream = l.accept().await?;
                let addr = stream.remote_addr();
                Ok((RawTcpStream::Proxied(stream), addr))
            }
        }
    }

    fn close(&self) {
        match self {
            Self::Direct { listener, .. } => {
                listener.lock().unwrap_or_else(|e| e.into_inner()).take();
            }
            Self::Proxied(l) => l.close(),
        }
    }
}

struct ConnRecord {
    conn_id: u64,
    source_key: String,
    grant: Option<String>,
    close_tx: watch::Sender<bool>,
    timer_abort: Option<AbortHandle>,
}

struct ListenerState {
    closed: bool,
    conns: HashMap<SocketAddr, ConnRecord>,
    pending: usize,
    pending_by_source: HashMap<String, usize>,
    pre_auth_lifetime: Duration,
}

impl ListenerState {
    fn release_pending(&mut self, source_key: &str) {
        self.pending = self.pending.saturating_sub(1);
        if let Some(count) = self.pending_by_source.get_mut(source_key) {
            if *count <= 1 {
                self.pending_by_source.remove(source_key);
            } else {
                *count -= 1;
            }
        }
    }
}

/// Bounded TCP listener enforcing global socket limits, half-pending cap,
/// per-source `/64` quota (`MAX_PENDING_PER_SOURCE = 4`), duplicate tuple
/// rejection, fixed pre-auth timeout, and traffic metering.
pub struct LimitedTcpListener {
    inner: RawTcpListener,
    counter: Option<Arc<Counter>>,
    conn_slots: Arc<Semaphore>,
    max_pending: usize,
    next_conn_id: AtomicU64,
    state: Mutex<ListenerState>,
    close_tx: watch::Sender<bool>,
}

impl LimitedTcpListener {
    /// Creates a bounded listener wrapping `inner` with at most `min(512, maximum)`
    /// concurrent connections and `max(1, cap / 2)` unauthenticated pending slots.
    #[must_use]
    pub fn new(inner: RawTcpListener, maximum: usize, counter: Option<Arc<Counter>>) -> Arc<Self> {
        let cap = maximum.clamp(1, MAX_TCP_CONNECTIONS);
        let max_pending = (cap / 2).max(1);
        let (close_tx, _) = watch::channel(false);
        Arc::new(Self {
            inner,
            counter,
            conn_slots: Arc::new(Semaphore::new(cap)),
            max_pending,
            next_conn_id: AtomicU64::new(1),
            state: Mutex::new(ListenerState {
                closed: false,
                conns: HashMap::new(),
                pending: 0,
                pending_by_source: HashMap::new(),
                pre_auth_lifetime: DEFAULT_PRE_AUTH_LIFETIME,
            }),
            close_tx,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    /// Overrides the fixed pre-authentication deadline (for tests).
    pub fn set_pre_auth_lifetime(&self, d: Duration) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pre_auth_lifetime = d;
    }

    /// Current `(pending, active)` connection counts (for diagnostics/tests).
    #[must_use]
    pub fn counts(&self) -> (usize, usize) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (st.pending, st.conns.len())
    }

    /// Reports whether [`Self::close`] has been invoked.
    #[must_use]
    pub(crate) fn is_closed(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    /// Accepts the next admitted TCP connection, dropping any over-quota or
    /// duplicate-tuple peers immediately and retrying recoverable accept errors
    /// with bounded backoff.
    pub async fn accept(self: &Arc<Self>) -> io::Result<LimitedTcpStream> {
        let mut close_rx = self.close_tx.subscribe();
        #[cfg(unix)]
        for raw_errno in [23, 24] {
            let err = io::Error::from_raw_os_error(raw_errno);
            assert!(
                is_recoverable_accept_error(&err),
                "expected native errno {raw_errno} (ENFILE/EMFILE) to be recoverable"
            );
        }

        let mut backoff = ACCEPT_BACKOFF_INITIAL;
        loop {
            let permit = tokio::select! {
                biased;
                _ = wait_closed(&mut close_rx) => {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "listener closed"));
                }
                res = Arc::clone(&self.conn_slots).acquire_owned() => {
                    res.map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "listener closed"))?
                }
            };

            let accepted = tokio::select! {
                biased;
                _ = wait_closed(&mut close_rx) => {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "listener closed"));
                }
                res = self.inner.accept() => res,
            };
            let (stream, remote_addr) = match accepted {
                Ok(pair) => {
                    backoff = ACCEPT_BACKOFF_INITIAL;
                    pair
                }
                Err(err) => {
                    drop(permit);
                    if self.is_closed() || *close_rx.borrow() {
                        return Err(io::Error::new(io::ErrorKind::BrokenPipe, "listener closed"));
                    }
                    if is_recoverable_accept_error(&err) {
                        tracing::warn!(
                            error = %err,
                            backoff_ms = backoff.as_millis(),
                            "turn tcp accept error; retrying"
                        );
                        tokio::select! {
                            biased;
                            _ = wait_closed(&mut close_rx) => {
                                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "listener closed"));
                            }
                            () = tokio::time::sleep(backoff) => {}
                        }
                        backoff = next_accept_backoff(backoff);
                        continue;
                    }
                    return Err(err);
                }
            };
            let source_key = source_address_key(&remote_addr.ip().to_string());

            let (conn_id, conn_close_rx, pre_auth_lifetime) = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.closed {
                    drop(stream);
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "listener closed"));
                }
                let src_pending = st.pending_by_source.get(&source_key).copied().unwrap_or(0);
                if st.pending >= self.max_pending
                    || src_pending >= MAX_PENDING_PER_SOURCE
                    || st.conns.contains_key(&remote_addr)
                {
                    drop(stream);
                    drop(permit);
                    continue;
                }
                let conn_id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
                let (conn_close_tx, conn_close_rx) = watch::channel(false);
                let lifetime = st.pre_auth_lifetime;
                let owner_weak = Arc::downgrade(self);
                let timer_task = tokio::spawn(async move {
                    tokio::time::sleep(lifetime).await;
                    if let Some(owner) = owner_weak.upgrade() {
                        owner.expire_if_pending(remote_addr, conn_id);
                    }
                });
                st.pending += 1;
                *st.pending_by_source.entry(source_key.clone()).or_insert(0) += 1;
                st.conns.insert(
                    remote_addr,
                    ConnRecord {
                        conn_id,
                        source_key,
                        grant: None,
                        close_tx: conn_close_tx,
                        timer_abort: Some(timer_task.abort_handle()),
                    },
                );
                (conn_id, conn_close_rx, lifetime)
            };
            let _ = pre_auth_lifetime;

            return Ok(LimitedTcpStream {
                inner: stream,
                counter: self.counter.clone(),
                owner: Arc::clone(self),
                remote: remote_addr,
                conn_id,
                close_rx: conn_close_rx,
                _permit: Some(permit),
                closed: false,
            });
        }
    }

    fn expire_if_pending(&self, remote: SocketAddr, conn_id: u64) {
        let close_tx = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.conns
                .get(&remote)
                .filter(|rec| rec.conn_id == conn_id && rec.grant.is_none())
                .map(|rec| rec.close_tx.clone())
        };
        if let Some(tx) = close_tx {
            let _ = tx.send(true);
        }
    }

    /// Marks the TCP stream at `src` as authenticated under `user_id`, stopping
    /// its pre-auth timer and releasing its pending quota slot.
    pub fn on_allocation_created(&self, src: SocketAddr, user_id: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let source_to_release = if let Some(rec) = st.conns.get_mut(&src) {
            if rec.grant.is_none() {
                rec.grant = Some(user_id.to_owned());
                if let Some(abort) = rec.timer_abort.take() {
                    abort.abort();
                }
                Some(rec.source_key.clone())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(src_key) = source_to_release {
            st.release_pending(&src_key);
        }
    }

    /// Closes the TCP stream at `src` if it is bound to `user_id`.
    pub fn on_allocation_deleted(&self, src: SocketAddr, user_id: &str) {
        let close_tx = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.conns
                .get(&src)
                .filter(|rec| rec.grant.as_deref() == Some(user_id))
                .map(|rec| rec.close_tx.clone())
        };
        if let Some(tx) = close_tx {
            let _ = tx.send(true);
        }
    }

    fn unregister(&self, remote: SocketAddr, conn_id: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st
            .conns
            .get(&remote)
            .is_some_and(|rec| rec.conn_id == conn_id)
            && let Some(mut rec) = st.conns.remove(&remote)
        {
            if let Some(abort) = rec.timer_abort.take() {
                abort.abort();
            }
            if rec.grant.is_none() {
                st.release_pending(&rec.source_key);
            }
            let _ = rec.close_tx.send(true);
        }
    }

    /// Closes the listener and signals every accepted stream to terminate.
    pub fn close(&self) {
        let close_txs: Vec<watch::Sender<bool>> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
            st.conns
                .values_mut()
                .map(|rec| {
                    if let Some(abort) = rec.timer_abort.take() {
                        abort.abort();
                    }
                    rec.close_tx.clone()
                })
                .collect()
        };
        self.close_tx.send_replace(true);
        self.inner.close();
        for tx in close_txs {
            let _ = tx.send(true);
        }
    }
}

impl Drop for LimitedTcpListener {
    fn drop(&mut self) {
        self.close();
    }
}

/// Admitted TCP stream enforcing per-read/write timeouts, traffic counting,
/// and immediate closure on pre-auth expiry, revocation, or listener shutdown.
pub struct LimitedTcpStream {
    inner: RawTcpStream,
    counter: Option<Arc<Counter>>,
    owner: Arc<LimitedTcpListener>,
    remote: SocketAddr,
    conn_id: u64,
    close_rx: watch::Receiver<bool>,
    _permit: Option<OwnedSemaphorePermit>,
    closed: bool,
}

impl LimitedTcpStream {
    #[must_use]
    pub const fn remote_addr(&self) -> SocketAddr {
        self.remote
    }

    /// Reads with a 1-minute timeout, aborting immediately if the pre-auth
    /// deadline or revocation fires.
    pub async fn read_bounded(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use tokio::io::AsyncReadExt as _;
        if self.closed || *self.close_rx.borrow() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection closed",
            ));
        }
        let res = tokio::select! {
            biased;
            _ = wait_closed(&mut self.close_rx) => {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "connection closed"))
            }
            r = tokio::time::timeout(TCP_READ_TIMEOUT, self.inner.read(buf)) => {
                match r {
                    Ok(inner) => inner,
                    Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "read deadline exceeded")),
                }
            }
        };
        if let (Ok(n), Some(counter)) = (&res, &self.counter)
            && *n > 0
            && let Ok(bytes) = i64::try_from(*n)
        {
            counter.record_in(bytes);
        }
        res
    }

    /// Writes all of `buf` with a 1-second timeout, aborting if closed.
    pub async fn write_all_bounded(&mut self, buf: &[u8]) -> io::Result<()> {
        use tokio::io::AsyncWriteExt as _;
        if self.closed || *self.close_rx.borrow() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection closed",
            ));
        }
        let res = tokio::select! {
            biased;
            _ = wait_closed(&mut self.close_rx) => {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "connection closed"))
            }
            r = tokio::time::timeout(TCP_WRITE_TIMEOUT, self.inner.write_all(buf)) => {
                match r {
                    Ok(inner) => inner,
                    Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "write deadline exceeded")),
                }
            }
        };
        if res.is_ok()
            && let Some(counter) = &self.counter
            && let Ok(bytes) = i64::try_from(buf.len())
        {
            counter.record_out(bytes);
        }
        res
    }

    /// Explicitly closes the stream and releases its listener slot immediately.
    pub fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            self.owner.unregister(self.remote, self.conn_id);
            self._permit = None;
        }
    }
}

impl Drop for LimitedTcpStream {
    fn drop(&mut self) {
        self.close();
    }
}

async fn wait_closed(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stale_conn_id_cannot_expire_or_unregister_newer_connection() {
        let raw = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = raw.local_addr().unwrap();
        let limited = LimitedTcpListener::new(RawTcpListener::direct(raw).unwrap(), 16, None);
        let _client = TcpStream::connect(addr).await.unwrap();
        let mut accepted = limited.accept().await.unwrap();
        let current_id = accepted.conn_id;
        let stale_id = current_id.wrapping_add(100);

        // Stale conn_id timer firing or unregistering must not touch current connection.
        limited.expire_if_pending(accepted.remote_addr(), stale_id);
        assert!(!*accepted.close_rx.borrow());
        limited.unregister(accepted.remote_addr(), stale_id);
        assert_eq!(limited.counts(), (1, 1));
        assert!(!*accepted.close_rx.borrow());

        // Matching conn_id expires/unregisters cleanly.
        limited.expire_if_pending(accepted.remote_addr(), current_id);
        assert!(*accepted.close_rx.borrow());
        accepted.close();
        assert_eq!(limited.counts(), (0, 0));
        limited.close();
    }

    #[test]
    fn accept_error_classification_and_bounded_backoff() {
        for kind in [
            io::ErrorKind::WouldBlock,
            io::ErrorKind::Interrupted,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::TimedOut,
            io::ErrorKind::NotConnected,
            io::ErrorKind::OutOfMemory,
            io::ErrorKind::Other,
        ] {
            let err = io::Error::new(kind, "transient");
            assert!(
                is_recoverable_accept_error(&err),
                "expected {kind:?} to be recoverable"
            );
        }

        for kind in [
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::InvalidInput,
            io::ErrorKind::PermissionDenied,
        ] {
            let err = io::Error::new(kind, "fatal");
            assert!(
                !is_recoverable_accept_error(&err),
                "expected {kind:?} to be non-recoverable"
            );
        }

        #[cfg(unix)]
        for raw_errno in [23, 24] {
            let err = io::Error::from_raw_os_error(raw_errno);
            assert!(
                is_recoverable_accept_error(&err),
                "expected native errno {raw_errno} (ENFILE/EMFILE) to be recoverable"
            );
        }

        let mut backoff = ACCEPT_BACKOFF_INITIAL;
        assert_eq!(backoff, Duration::from_millis(5));
        backoff = next_accept_backoff(backoff);
        assert_eq!(backoff, Duration::from_millis(10));
        backoff = next_accept_backoff(backoff);
        assert_eq!(backoff, Duration::from_millis(20));
        backoff = next_accept_backoff(backoff);
        assert_eq!(backoff, Duration::from_millis(40));
        backoff = next_accept_backoff(backoff);
        assert_eq!(backoff, Duration::from_millis(80));
        backoff = next_accept_backoff(backoff);
        assert_eq!(backoff, Duration::from_millis(100));
        backoff = next_accept_backoff(backoff);
        assert_eq!(backoff, Duration::from_millis(100));
    }
}
