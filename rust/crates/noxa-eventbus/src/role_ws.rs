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

        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await; // consume immediate first tick

        loop {
            if sub.dropped() != 0 {
                return Err(RoleBackendError::Cancelled);
            }
            if cancelled.load(Ordering::SeqCst) || *shutdown.borrow() || *peer_rx.borrow() {
                return Err(RoleBackendError::Cancelled);
            }
            tokio::select! {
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
                _ = ticker.tick() => {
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
                maybe_event = sub.recv() => {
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
