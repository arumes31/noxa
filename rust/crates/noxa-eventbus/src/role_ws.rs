//! Roles-v1 integration event stream backend trait and delivery loop (port of
//! `internal/eventbus/role_ws.go`).

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use noxa_auth::IntegrationPrincipal;
use noxa_broadcast::{IntegrationEvent, TreeSnapshot};
use noxa_integrationevents::{DeliveryState, MAX_MESSAGE_BYTES};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, watch};

use crate::bus::{Bus, Event};
use crate::protojson::event_to_protojson;
use crate::ws::{
    AuthFailureRecorder, DEFAULT_STREAM_LIFETIME, ERR_INVALID_EVENT_FILTER, EventStreamHandler,
    MAX_WS_AUTH_ATTEMPTS, MAX_WS_AUTH_BUCKETS, MAX_WS_CONNECTIONS, WS_AUTH_WINDOW,
    WS_MAX_INCOMING_BYTES, WS_WRITE_TIMEOUT, WsHandlerConfig, read_ws_frame, write_ws_frame,
};

/// Bus type of linked-device changes. Subscribers must request it explicitly;
/// projections admit administrators only.
pub const DEVICE_CHANGED_TYPE: &str = "device_changed";

/// Boxed `Send` future returned by [`RoleBackend`] methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Error returned by [`RoleBackend`] callbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleBackendError {
    /// Mirrors Go's `auth.ErrIntegrationDenied`.
    IntegrationDenied,
    /// Mirrors `noxa_integrationevents::Error::ResponseTooLarge`.
    ResponseTooLarge,
    /// Stream cancelled or write failed.
    Cancelled,
    /// Any other backend or I/O error.
    Other(String),
}

impl fmt::Display for RoleBackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IntegrationDenied => f.write_str("invalid credentials"),
            Self::ResponseTooLarge => f.write_str("integration event exceeds limit"),
            Self::Cancelled => f.write_str("context canceled"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for RoleBackendError {}

/// Callback passed to [`RoleBackend::with_integration_snapshot`].
pub type SnapshotDeliver<'a> =
    Box<dyn FnOnce(&TreeSnapshot) -> BoxFuture<'a, Result<(), RoleBackendError>> + Send + 'a>;

/// Callback passed to [`RoleBackend::with_integration_event`].
pub type EventDeliver<'a> =
    Box<dyn FnOnce(&IntegrationEvent) -> BoxFuture<'a, Result<(), RoleBackendError>> + Send + 'a>;

/// Retains fresh admission, policy and metadata through each delivery callback.
/// Implementations must not enable legacy administrator paths.
pub trait RoleBackend: Send + Sync + 'static {
    fn role_integrations_enabled(&self) -> bool;

    fn authenticate_integration<'a>(
        &'a self,
        unique_id: &'a str,
        password: &'a str,
        remote_ip: &'a str,
    ) -> BoxFuture<'a, Result<IntegrationPrincipal, RoleBackendError>>;

    fn with_integration_snapshot<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        deliver: SnapshotDeliver<'a>,
    ) -> BoxFuture<'a, Result<(), RoleBackendError>>;

    fn with_integration_event<'a>(
        &'a self,
        principal: &'a IntegrationPrincipal,
        event: &'a Event,
        deliver: EventDeliver<'a>,
    ) -> BoxFuture<'a, Result<(), RoleBackendError>>;
}

/// Constructs an [`EventStreamHandler`] serving only roles-v1 integration event
/// streams. When `backend` is `None` or `!backend.role_integrations_enabled()`,
/// every request receives `503 Service Unavailable`.
#[must_use]
pub fn handler_with_role_backend(
    bus: Option<Bus>,
    backend: Option<Arc<dyn RoleBackend>>,
    login_limiter: Option<Arc<noxa_auth::LoginFailureLimiter>>,
    failures: Option<Arc<dyn AuthFailureRecorder>>,
) -> EventStreamHandler {
    let enabled_backend = backend.filter(|b| b.role_integrations_enabled());
    if enabled_backend.is_none() {
        return EventStreamHandler::unavailable();
    }
    EventStreamHandler::new(
        bus,
        WsHandlerConfig {
            max_connections: MAX_WS_CONNECTIONS,
            max_auth_attempts: MAX_WS_AUTH_ATTEMPTS,
            auth_window: WS_AUTH_WINDOW,
            max_auth_buckets: MAX_WS_AUTH_BUCKETS,
            now: None,
            login_limiter,
            failures,
            role_backend: enabled_backend,
            stream_lifetime: DEFAULT_STREAM_LIFETIME,
        },
    )
}

/// Validates and interprets the `?types=` query filter for a roles-v1 stream.
/// Returns `(want_speaking, want_devices)`.
pub fn role_ws_types(types: &[String]) -> Result<(bool, bool), &'static str> {
    if types.is_empty() {
        return Ok((true, false));
    }
    let mut snapshot = false;
    let mut speaking = false;
    let mut devices = false;
    for kind in types {
        match kind.as_str() {
            "role_snapshot" => snapshot = true,
            "speaking_changed" => speaking = true,
            DEVICE_CHANGED_TYPE => devices = true,
            _ => return Err(ERR_INVALID_EVENT_FILTER),
        }
    }
    if !snapshot {
        return Err(ERR_INVALID_EVENT_FILTER);
    }
    Ok((speaking, devices))
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs one upgraded roles-v1 WebSocket event stream until disconnect,
/// lifetime expiry, dropped-event resync, cancellation, or write failure.
///
/// The backend lease callback (`with_integration_snapshot` /
/// `with_integration_event`) is retained until the underlying socket write
/// completes or is aborted by cancellation/timeout.
#[allow(clippy::too_many_arguments)]
pub async fn serve_role_stream<S>(
    stream: S,
    bus: Bus,
    backend: Arc<dyn RoleBackend>,
    principal: IntegrationPrincipal,
    speaking: bool,
    devices: bool,
    lifetime: Duration,
    shutdown: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_role_stream_with_interval(
        stream,
        bus,
        backend,
        principal,
        speaking,
        devices,
        lifetime,
        Duration::from_secs(1),
        shutdown,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn serve_role_stream_with_interval<S>(
    stream: S,
    bus: Bus,
    backend: Arc<dyn RoleBackend>,
    principal: IntegrationPrincipal,
    speaking: bool,
    devices: bool,
    lifetime: Duration,
    snapshot_interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let lifetime = if lifetime.is_zero() {
        DEFAULT_STREAM_LIFETIME
    } else {
        lifetime
    };

    let (mut reader, writer) = tokio::io::split(stream);
    let writer = Arc::new(Mutex::new(writer));
    let cancelled = Arc::new(AtomicBool::new(false));
    let (peer_tx, mut peer_rx) = watch::channel(false);

    // Drain incoming frames, reply to Ping with Pong, enforce cumulative
    // WS_MAX_INCOMING_BYTES (4 KiB) across fragmented frames, and detect peer
    // disconnects or protocol violations.
    let cancelled_reader = Arc::clone(&cancelled);
    let writer_reader = Arc::clone(&writer);
    let mut shutdown_reader = shutdown.clone();
    let reader_task = tokio::spawn(async move {
        let mut in_fragment = false;
        let mut frag_bytes: usize = 0;
        while let Ok(Some((fin, opcode, payload))) =
            read_ws_frame(&mut reader, true, WS_MAX_INCOMING_BYTES).await
        {
            match opcode {
                0x8 => break,
                0x9 => {
                    let pong_ok = tokio::select! {
                        biased;
                        _ = wait_true(&mut shutdown_reader) => false,
                        res = tokio::time::timeout(WS_WRITE_TIMEOUT, async {
                            let mut w = writer_reader.lock().await;
                            write_ws_frame(&mut *w, 0x8A, &payload, None).await
                        }) => matches!(res, Ok(Ok(()))),
                    };
                    if !pong_ok {
                        break;
                    }
                }
                0xA => {}
                0x1 | 0x2 => {
                    if in_fragment {
                        break;
                    }
                    if !fin {
                        in_fragment = true;
                        frag_bytes = payload.len();
                    }
                }
                0x0 => {
                    if !in_fragment {
                        break;
                    }
                    frag_bytes = frag_bytes.saturating_add(payload.len());
                    if frag_bytes > WS_MAX_INCOMING_BYTES {
                        break;
                    }
                    if fin {
                        in_fragment = false;
                        frag_bytes = 0;
                    }
                }
                _ => break,
            }
        }
        cancelled_reader.store(true, Ordering::SeqCst);
        let _ = peer_tx.send(true);
    });
    let _reader_abort = AbortOnDrop(reader_task.abort_handle());

    let mut types = vec![
        "user_joined",
        "user_left",
        "user_moved",
        "channel_created",
        "channel_deleted",
        "channel_updated",
        "status_changed",
        "member_voice_changed",
        "kicked",
    ];
    if speaking {
        types.push("speaking_changed");
    }
    if devices {
        types.push(DEVICE_CHANGED_TYPE);
    }
    let sub_name = format!("role-ws:{}", principal.unique_id());
    let Some(mut sub) = bus.subscribe(&sub_name, &types, 0) else {
        reader_task.abort();
        let _ = reader_task.await;
        return;
    };

    let delivery_state = Arc::new(Mutex::new(DeliveryState::new()));
    let deadline = tokio::time::Instant::now() + lifetime;

    let run_result: Result<(), RoleBackendError> = async {
        // Initial snapshot delivery.
        deliver_snapshot(
            &backend,
            &principal,
            &delivery_state,
            &writer,
            &cancelled,
            speaking,
            deadline,
            &mut shutdown,
            &mut peer_rx,
        )
        .await?;

        let mut ticker = tokio::time::interval(snapshot_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await; // consume immediate first tick

        enum NextItem {
            Tick,
            Event(Option<Event>),
        }

        loop {
            if sub.dropped() != 0 {
                return Err(RoleBackendError::Cancelled);
            }
            if cancelled.load(Ordering::SeqCst) || *shutdown.borrow() || *peer_rx.borrow() {
                return Err(RoleBackendError::Cancelled);
            }
            // Keep cancellation/lifetime branches strictly highest priority while
            // selecting fairly between periodic snapshot ticks and queued bus
            // events so an overdue Skip tick can never starve bus delivery.
            let next = tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => {
                    cancelled.store(true, Ordering::SeqCst);
                    return Err(RoleBackendError::Cancelled);
                }
                _ = wait_true(&mut shutdown) => {
                    cancelled.store(true, Ordering::SeqCst);
                    return Err(RoleBackendError::Cancelled);
                }
                _ = wait_true(&mut peer_rx) => {
                    cancelled.store(true, Ordering::SeqCst);
                    return Err(RoleBackendError::Cancelled);
                }
                work = async {
                    tokio::select! {
                        _ = ticker.tick() => NextItem::Tick,
                        maybe_event = sub.recv() => NextItem::Event(maybe_event),
                    }
                } => work,
            };
            match next {
                NextItem::Tick => {
                    deliver_snapshot(
                        &backend,
                        &principal,
                        &delivery_state,
                        &writer,
                        &cancelled,
                        speaking,
                        deadline,
                        &mut shutdown,
                        &mut peer_rx,
                    )
                    .await?;
                }
                NextItem::Event(maybe_event) => {
                    let Some(event) = maybe_event else {
                        return Err(RoleBackendError::Cancelled);
                    };
                    if sub.dropped() != 0 {
                        return Err(RoleBackendError::Cancelled);
                    }
                    deliver_event(
                        &backend,
                        &principal,
                        &event,
                        &delivery_state,
                        &writer,
                        &cancelled,
                        speaking,
                        deadline,
                        &mut shutdown,
                        &mut peer_rx,
                    )
                    .await?;
                }
            }
        }
    }
    .await;

    let _ = run_result;
    sub.unsubscribe();
    cancelled.store(true, Ordering::SeqCst);
    reader_task.abort();
    let _ = reader_task.await;
    if let Ok(mut w) = tokio::time::timeout(Duration::from_millis(250), writer.lock()).await {
        let _ = tokio::time::timeout(
            Duration::from_millis(250),
            write_ws_frame(&mut *w, 0x88, &[], None),
        )
        .await;
        let _ = tokio::time::timeout(Duration::from_millis(250), w.shutdown()).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn deliver_snapshot<W: AsyncWrite + Unpin + Send + 'static>(
    backend: &Arc<dyn RoleBackend>,
    principal: &IntegrationPrincipal,
    delivery_state: &Arc<Mutex<DeliveryState>>,
    writer: &Arc<Mutex<W>>,
    cancelled: &Arc<AtomicBool>,
    speaking: bool,
    deadline: tokio::time::Instant,
    shutdown: &mut watch::Receiver<bool>,
    peer_rx: &mut watch::Receiver<bool>,
) -> Result<(), RoleBackendError> {
    let delivery_state = Arc::clone(delivery_state);
    let writer = Arc::clone(writer);
    let cancelled_cb = Arc::clone(cancelled);
    let mut shutdown_cb = shutdown.clone();
    let mut peer_cb = peer_rx.clone();

    let fut = backend.with_integration_snapshot(
        principal,
        Box::new(move |snapshot| {
            let projection = IntegrationEvent {
                snapshot: Some(snapshot.clone()),
                ..IntegrationEvent::default()
            };
            Box::pin(async move {
                send_projection(
                    &delivery_state,
                    &projection,
                    speaking,
                    &writer,
                    &cancelled_cb,
                    deadline,
                    &mut shutdown_cb,
                    &mut peer_cb,
                )
                .await
            })
        }),
    );

    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => {
            cancelled.store(true, Ordering::SeqCst);
            Err(RoleBackendError::Cancelled)
        }
        _ = wait_true(shutdown) => {
            cancelled.store(true, Ordering::SeqCst);
            Err(RoleBackendError::Cancelled)
        }
        _ = wait_true(peer_rx) => {
            cancelled.store(true, Ordering::SeqCst);
            Err(RoleBackendError::Cancelled)
        }
        res = fut => res,
    }
}

#[allow(clippy::too_many_arguments)]
async fn deliver_event<W: AsyncWrite + Unpin + Send + 'static>(
    backend: &Arc<dyn RoleBackend>,
    principal: &IntegrationPrincipal,
    event: &Event,
    delivery_state: &Arc<Mutex<DeliveryState>>,
    writer: &Arc<Mutex<W>>,
    cancelled: &Arc<AtomicBool>,
    speaking: bool,
    deadline: tokio::time::Instant,
    shutdown: &mut watch::Receiver<bool>,
    peer_rx: &mut watch::Receiver<bool>,
) -> Result<(), RoleBackendError> {
    let delivery_state = Arc::clone(delivery_state);
    let writer = Arc::clone(writer);
    let cancelled_cb = Arc::clone(cancelled);
    let mut shutdown_cb = shutdown.clone();
    let mut peer_cb = peer_rx.clone();

    let fut = backend.with_integration_event(
        principal,
        event,
        Box::new(move |projection| {
            let projection = projection.clone();
            Box::pin(async move {
                send_projection(
                    &delivery_state,
                    &projection,
                    speaking,
                    &writer,
                    &cancelled_cb,
                    deadline,
                    &mut shutdown_cb,
                    &mut peer_cb,
                )
                .await
            })
        }),
    );

    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => {
            cancelled.store(true, Ordering::SeqCst);
            Err(RoleBackendError::Cancelled)
        }
        _ = wait_true(shutdown) => {
            cancelled.store(true, Ordering::SeqCst);
            Err(RoleBackendError::Cancelled)
        }
        _ = wait_true(peer_rx) => {
            cancelled.store(true, Ordering::SeqCst);
            Err(RoleBackendError::Cancelled)
        }
        res = fut => res,
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_projection<W: AsyncWrite + Unpin + Send + 'static>(
    delivery_state: &Arc<Mutex<DeliveryState>>,
    projection: &IntegrationEvent,
    want_speaking: bool,
    writer: &Arc<Mutex<W>>,
    cancelled: &Arc<AtomicBool>,
    deadline: tokio::time::Instant,
    shutdown: &mut watch::Receiver<bool>,
    peer_rx: &mut watch::Receiver<bool>,
) -> Result<(), RoleBackendError> {
    let mut state = delivery_state.lock().await;
    let is_cancelled = || cancelled.load(Ordering::SeqCst);

    let prepared = match state.prepare(projection, want_speaking, is_cancelled) {
        Ok(Some(p)) => p,
        Ok(None) => return Ok(()), // suppressed unchanged snapshot or empty projection
        Err(noxa_integrationevents::Error::Cancelled) => return Err(RoleBackendError::Cancelled),
        Err(noxa_integrationevents::Error::ResponseTooLarge) => {
            return Err(RoleBackendError::ResponseTooLarge);
        }
        Err(noxa_integrationevents::Error::Deliver(())) => unreachable!(),
    };
    let encoded = event_to_protojson(prepared.event());
    if encoded.len() > MAX_MESSAGE_BYTES {
        return Err(RoleBackendError::ResponseTooLarge);
    }

    let write_deadline = (tokio::time::Instant::now() + WS_WRITE_TIMEOUT).min(deadline);
    let mut w = writer.lock().await;
    let write_res = tokio::select! {
        biased;
        _ = tokio::time::sleep_until(write_deadline) => {
            Err(RoleBackendError::Cancelled)
        }
        _ = wait_true(shutdown) => {
            Err(RoleBackendError::Cancelled)
        }
        _ = wait_true(peer_rx) => {
            Err(RoleBackendError::Cancelled)
        }
        res = write_ws_frame(&mut *w, 0x81, encoded.as_bytes(), None) => {
            res.map_err(|e| RoleBackendError::Other(e.to_string()))
        }
    };
    if let Err(err) = write_res {
        let _ = tokio::time::timeout(Duration::from_millis(250), w.shutdown()).await;
        return Err(err);
    }

    // Write succeeded — advance DeliveryState's sequence & baseline in O(1).
    state.commit(prepared);
    Ok(())
}

async fn wait_true(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&v| v).await;
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::AtomicUsize;
    use std::task::{Context, Poll};

    use noxa_broadcast::{ChannelNode, TreeSnapshot};
    use noxa_state::Channel;
    use tokio::io::ReadBuf;
    use tokio::sync::{Notify, oneshot};

    use super::*;

    struct SlowSnapshotBackend {
        snapshot_sleep: Duration,
        snapshot_calls: AtomicUsize,
        event_calls: AtomicUsize,
        event_delivered: Arc<Notify>,
    }

    impl RoleBackend for SlowSnapshotBackend {
        fn role_integrations_enabled(&self) -> bool {
            true
        }

        fn authenticate_integration<'a>(
            &'a self,
            _unique_id: &'a str,
            _password: &'a str,
            _remote_ip: &'a str,
        ) -> BoxFuture<'a, Result<IntegrationPrincipal, RoleBackendError>> {
            Box::pin(async { Ok(IntegrationPrincipal::default()) })
        }

        fn with_integration_snapshot<'a>(
            &'a self,
            _principal: &'a IntegrationPrincipal,
            deliver: SnapshotDeliver<'a>,
        ) -> BoxFuture<'a, Result<(), RoleBackendError>> {
            let sleep_for = self.snapshot_sleep;
            let count = self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if count > 0 {
                    tokio::time::sleep(sleep_for).await;
                }
                let snap = TreeSnapshot {
                    root_channels: vec![ChannelNode {
                        channel: Channel {
                            channel_id: 1,
                            name: "Lobby".into(),
                            ..Channel::default()
                        },
                        ..ChannelNode::default()
                    }],
                    ..TreeSnapshot::default()
                };
                deliver(&snap).await
            })
        }

        fn with_integration_event<'a>(
            &'a self,
            _principal: &'a IntegrationPrincipal,
            _event: &'a Event,
            deliver: EventDeliver<'a>,
        ) -> BoxFuture<'a, Result<(), RoleBackendError>> {
            let n = self.event_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let notify = Arc::clone(&self.event_delivered);
            Box::pin(async move {
                let ev = IntegrationEvent {
                    snapshot: Some(TreeSnapshot {
                        root_channels: vec![ChannelNode {
                            channel: Channel {
                                channel_id: 1,
                                name: format!("Event-{n}"),
                                ..Channel::default()
                            },
                            ..ChannelNode::default()
                        }],
                        ..TreeSnapshot::default()
                    }),
                    ..IntegrationEvent::default()
                };
                let res = deliver(&ev).await;
                notify.notify_waiters();
                res
            })
        }
    }

    #[tokio::test]
    async fn overdue_snapshot_ticks_do_not_starve_queued_bus_events() {
        let bus = Bus::new();
        let delivered = Arc::new(Notify::new());
        let backend = Arc::new(SlowSnapshotBackend {
            snapshot_sleep: Duration::from_millis(60),
            snapshot_calls: AtomicUsize::new(0),
            event_calls: AtomicUsize::new(0),
            event_delivered: Arc::clone(&delivered),
        });
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        // Snapshot interval (15ms) < snapshot callback duration (60ms), so
        // every tick is immediately overdue when returning to the select loop.
        let srv_backend: Arc<dyn RoleBackend> = Arc::clone(&backend) as Arc<dyn RoleBackend>;
        let srv_bus = bus.clone();
        let stream_task = tokio::spawn(async move {
            serve_role_stream_with_interval(
                server,
                srv_bus,
                srv_backend,
                IntegrationPrincipal::default(),
                false,
                false,
                Duration::from_secs(10),
                Duration::from_millis(15),
                shutdown_rx,
            )
            .await;
        });

        // Drain the initial snapshot frame.
        let initial = tokio::time::timeout(
            Duration::from_secs(2),
            read_ws_frame(&mut client, false, MAX_MESSAGE_BYTES),
        )
        .await
        .expect("timed out waiting for initial snapshot")
        .unwrap()
        .unwrap();
        assert_eq!(initial.1, 0x1);

        // Wait until at least one slow snapshot tick has started (making the
        // interval permanently overdue), then publish a bus event.
        tokio::time::sleep(Duration::from_millis(25)).await;
        bus.publish("user_joined", br#"{"id":1}"#);

        // Fair selection guarantees the queued event is delivered promptly even
        // though ticker.tick() is always immediately ready.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let frame = read_ws_frame(&mut client, false, MAX_MESSAGE_BYTES)
                    .await
                    .unwrap()
                    .unwrap();
                let text = String::from_utf8(frame.2).unwrap();
                if text.contains("Event-1") {
                    break;
                }
            }
        })
        .await
        .expect("queued bus event was starved by overdue snapshot ticks");

        assert!(backend.event_calls.load(Ordering::SeqCst) >= 1);
        let _ = shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), stream_task).await;
    }

    struct TrackedStream {
        inner: tokio::io::DuplexStream,
        dropped_tx: Option<oneshot::Sender<()>>,
    }

    impl Drop for TrackedStream {
        fn drop(&mut self) {
            if let Some(tx) = self.dropped_tx.take() {
                let _ = tx.send(());
            }
        }
    }

    impl AsyncRead for TrackedStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for TrackedStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    struct BlockingSnapshotBackend {
        entered: Arc<Notify>,
        gate: Arc<Notify>,
    }

    impl RoleBackend for BlockingSnapshotBackend {
        fn role_integrations_enabled(&self) -> bool {
            true
        }

        fn authenticate_integration<'a>(
            &'a self,
            _unique_id: &'a str,
            _password: &'a str,
            _remote_ip: &'a str,
        ) -> BoxFuture<'a, Result<IntegrationPrincipal, RoleBackendError>> {
            Box::pin(async { Ok(IntegrationPrincipal::default()) })
        }

        fn with_integration_snapshot<'a>(
            &'a self,
            _principal: &'a IntegrationPrincipal,
            _deliver: SnapshotDeliver<'a>,
        ) -> BoxFuture<'a, Result<(), RoleBackendError>> {
            let entered = Arc::clone(&self.entered);
            let gate = Arc::clone(&self.gate);
            Box::pin(async move {
                entered.notify_waiters();
                gate.notified().await;
                Ok(())
            })
        }

        fn with_integration_event<'a>(
            &'a self,
            _principal: &'a IntegrationPrincipal,
            _event: &'a Event,
            _deliver: EventDeliver<'a>,
        ) -> BoxFuture<'a, Result<(), RoleBackendError>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn dropping_serve_role_stream_aborts_reader_task_and_releases_socket() {
        let bus = Bus::new();
        let entered = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let backend: Arc<dyn RoleBackend> = Arc::new(BlockingSnapshotBackend {
            entered: Arc::clone(&entered),
            gate,
        });
        let (_client, server_inner) = tokio::io::duplex(4096);
        let (dropped_tx, dropped_rx) = oneshot::channel();
        let tracked = TrackedStream {
            inner: server_inner,
            dropped_tx: Some(dropped_tx),
        };
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let fut = serve_role_stream(
            tracked,
            bus,
            backend,
            IntegrationPrincipal::default(),
            false,
            false,
            Duration::from_secs(30),
            shutdown_rx,
        );
        let mut pinned = Box::pin(fut);

        // Drive future until `reader_task` is spawned and initial snapshot blocks.
        tokio::select! {
            _ = &mut pinned => panic!("stream exited unexpectedly"),
            _ = entered.notified() => {}
        }

        // Drop the `serve_role_stream` future early without closing `_client`.
        // `AbortOnDrop` must abort `reader_task` so `TrackedStream` drops promptly.
        drop(pinned);

        tokio::time::timeout(Duration::from_secs(2), dropped_rx)
            .await
            .expect("reader_task leaked socket after serve_role_stream was dropped")
            .unwrap();
    }
}
