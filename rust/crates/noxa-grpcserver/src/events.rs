//! `voicx.v1.Events/Subscribe` roles-v1 server-streaming implementation
//! (port of `internal/grpcserver/events.go` and `role_events.go`).

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use h2::SendStream;
use noxa_auth::IntegrationPrincipal;
use noxa_broadcast::IntegrationEvent;
use noxa_eventbus::{Bus, DEVICE_CHANGED_TYPE};
use noxa_integrationevents::DeliveryState;
use noxa_query::{BackendError, QueryBackend};
use tokio::sync::{Mutex, broadcast};
use tokio::time::{Instant, interval, timeout};

use crate::control::MAX_PROTECTED_GRPC_RESPONSE_BYTES;
use crate::framing::encode_grpc_frame;
use crate::proto::{Event, EventType, SubscribeEventsRequest};
use crate::status::{Status, role_status};

/// Structural eventbus types that trigger roles-v1 snapshot reconciliation.
pub const ROLE_STRUCTURAL_BUS_TYPES: &[&str] = &[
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

/// Validates `SubscribeEventsRequest.event_types` for roles-v1 streams.
/// Returns `(want_snapshot, want_speaking, want_devices)`.
pub fn role_event_types(req: &SubscribeEventsRequest) -> Result<(bool, bool, bool), Status> {
    if req.event_types.is_empty() {
        return Ok((true, true, false));
    }
    let mut snapshot = false;
    let mut speaking = false;
    let mut devices = false;
    for &raw in &req.event_types {
        match EventType::try_from(raw) {
            Ok(EventType::RoleSnapshot) => snapshot = true,
            Ok(EventType::UserSpeaking) => speaking = true,
            Ok(EventType::DeviceChanged) => devices = true,
            _ => {
                return Err(Status::invalid_argument(
                    "roles-v1 accepts ROLE_SNAPSHOT, USER_SPEAKING and DEVICE_CHANGED; raw structural events are replaced by snapshots",
                ));
            }
        }
    }
    if !snapshot {
        return Err(Status::invalid_argument(
            "roles-v1 requires ROLE_SNAPSHOT for current visibility and speaking state",
        ));
    }
    Ok((snapshot, speaking, devices))
}

/// Writes one length-prefixed protobuf [`Event`] frame onto an HTTP/2
/// [`SendStream`], respecting HTTP/2 flow-control capacity with a 10-second
/// delivery deadline.
async fn write_h2_event_frame(
    stream: &Arc<Mutex<SendStream<Bytes>>>,
    event: &Event,
) -> Result<(), BackendError> {
    let mut frame = encode_grpc_frame(event, MAX_PROTECTED_GRPC_RESPONSE_BYTES)
        .map_err(|_| BackendError::ResponseTooLarge)?;
    let write_res = timeout(Duration::from_secs(10), async {
        let mut s = stream.lock().await;
        while !frame.is_empty() {
            s.reserve_capacity(frame.len());
            let cap = std::future::poll_fn(|cx| s.poll_capacity(cx)).await;
            match cap {
                Some(Ok(n)) if n > 0 => {
                    let chunk = frame.split_to(n.min(frame.len()));
                    s.send_data(chunk, false)
                        .map_err(|_| BackendError::Canceled)?;
                }
                _ => return Err(BackendError::Canceled),
            }
        }
        Ok(())
    })
    .await;
    match write_res {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(BackendError::DeadlineExceeded),
    }
}

/// Runs the roles-v1 server-streaming event loop for one authenticated
/// `Events/Subscribe` RPC.
pub async fn subscribe_role_events(
    req: &SubscribeEventsRequest,
    principal: &IntegrationPrincipal,
    backend: &Arc<dyn QueryBackend>,
    bus: &Arc<Bus>,
    send_stream: Arc<Mutex<SendStream<Bytes>>>,
    stream_lifetime: Duration,
    mut force_stop_rx: broadcast::Receiver<()>,
) -> Status {
    let Some(event_backend) = backend.role_events() else {
        return Status::unavailable("role event stream unavailable");
    };
    let (want_snapshot, want_speaking, want_devices) = match role_event_types(req) {
        Ok(v) => v,
        Err(st) => return st,
    };

    let mut bus_types: Vec<&str> = Vec::new();
    if want_snapshot {
        bus_types.extend_from_slice(ROLE_STRUCTURAL_BUS_TYPES);
    }
    if want_speaking {
        bus_types.push("speaking_changed");
    }
    if want_devices {
        bus_types.push(DEVICE_CHANGED_TYPE);
    }

    let Some(mut sub) = bus.subscribe(
        &format!("role-grpc:{}", principal.unique_id()),
        &bus_types,
        0,
    ) else {
        return Status::unavailable("event stream unavailable");
    };

    let delivery_state = Arc::new(Mutex::new(DeliveryState::new()));
    let deadline = Instant::now() + stream_lifetime;

    // Helper: transmit a projected IntegrationEvent inside the backend's
    // bounded-delivery callback while holding the backend's policy lease.
    let deliver_projection = |projection: IntegrationEvent,
                              state: Arc<Mutex<DeliveryState>>,
                              stream: Arc<Mutex<SendStream<Bytes>>>| async move {
        let prepared = {
            let st = state.lock().await;
            match st.prepare(&projection, want_speaking, || false) {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(()),
                Err(noxa_integrationevents::Error::ResponseTooLarge) => {
                    return Err(BackendError::ResponseTooLarge);
                }
                Err(noxa_integrationevents::Error::Cancelled) => {
                    return Err(BackendError::Canceled);
                }
                Err(noxa_integrationevents::Error::Deliver(())) => {
                    return Err(BackendError::Other("delivery preparation failed".into()));
                }
            }
        };
        write_h2_event_frame(&stream, prepared.event()).await?;
        state.lock().await.commit(prepared);
        Ok(())
    };

    // Initial snapshot push.
    let init_state = Arc::clone(&delivery_state);
    let init_stream = Arc::clone(&send_stream);
    let init_res = backend
        .with_integration_snapshot(
            principal,
            Box::new(move |snapshot| {
                Box::pin(async move {
                    deliver_projection(
                        IntegrationEvent {
                            snapshot: Some(snapshot),
                            ..Default::default()
                        },
                        init_state,
                        init_stream,
                    )
                    .await
                })
            }),
        )
        .await;
    if let Err(err) = init_res {
        return role_status(err);
    }

    // 1-second reconciliation ticker so policy revocations take effect even
    // during event-bus silence.
    let mut tick = interval(Duration::from_secs(1));
    tick.tick().await; // consume immediate first tick

    loop {
        if sub.dropped() != 0 {
            return Status::resource_exhausted("event stream fell behind; resync required");
        }
        let now = Instant::now();
        if now >= deadline {
            return Status::deadline_exceeded("stream lifetime expired; reconnect");
        }
        let sleep_until_deadline = tokio::time::sleep_until(deadline);

        tokio::select! {
            _ = force_stop_rx.recv() => {
                return Status::unavailable("server shutting down");
            }
            _ = sleep_until_deadline => {
                return Status::deadline_exceeded("stream lifetime expired; reconnect");
            }
            _ = tick.tick() => {
                let st = Arc::clone(&delivery_state);
                let ss = Arc::clone(&send_stream);
                let res = backend
                    .with_integration_snapshot(
                        principal,
                        Box::new(move |snapshot| {
                            Box::pin(async move {
                                deliver_projection(
                                    IntegrationEvent {
                                        snapshot: Some(snapshot),
                                        ..Default::default()
                                    },
                                    st,
                                    ss,
                                )
                                .await
                            })
                        }),
                    )
                    .await;
                if let Err(err) = res {
                    return role_status(err);
                }
            }
            maybe_ev = sub.recv() => {
                let Some(event) = maybe_ev else {
                    return Status::unavailable("event stream unavailable; reconnect and resync");
                };
                let st = Arc::clone(&delivery_state);
                let ss = Arc::clone(&send_stream);
                let res = event_backend
                    .with_integration_event(
                        principal,
                        event,
                        Box::new(move |projection| {
                            Box::pin(async move {
                                deliver_projection(projection, st, ss).await
                            })
                        }),
                    )
                    .await;
                if let Err(err) = res {
                    return role_status(err);
                }
            }
        }
    }
}
