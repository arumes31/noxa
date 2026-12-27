//! `voicx.v1.Events/Subscribe` roles-v1 server-streaming implementation
//! (port of `internal/grpcserver/events.go` and `role_events.go`).

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use h2::SendStream;
use noxa_auth::IntegrationPrincipal;
use noxa_broadcast::IntegrationEvent;
use noxa_eventbus::{Bus, DEVICE_CHANGED_TYPE};
use noxa_integrationevents::DeliveryState;
use noxa_query::{BackendError, QueryBackend};
use tokio::sync::{Mutex, watch};
use tokio::time::{Instant, interval, timeout};

use crate::control::MAX_PROTECTED_GRPC_RESPONSE_BYTES;
use crate::framing::encode_grpc_frame;
use crate::proto::{Event, EventType, SubscribeEventsRequest};
use crate::server::wait_flag;
use crate::status::{Status, role_status};

const STREAM_BACKEND_BUDGET: Duration = Duration::from_secs(10);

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
/// [`SendStream`], respecting HTTP/2 flow-control capacity, `deadline`,
/// `force_stop_rx`, and a 10-second per-frame delivery budget.
async fn write_h2_event_frame(
    stream: &Arc<Mutex<SendStream<Bytes>>>,
    event: &Event,
    deadline: Instant,
    force_stop_rx: &mut watch::Receiver<bool>,
    canceled: &AtomicBool,
) -> Result<(), BackendError> {
    if canceled.load(Ordering::SeqCst) || *force_stop_rx.borrow() {
        return Err(BackendError::Canceled);
    }
    let now = Instant::now();
    if now >= deadline {
        return Err(BackendError::DeadlineExceeded);
    }
    let write_budget = (deadline - now).min(STREAM_BACKEND_BUDGET);
    let mut frame = encode_grpc_frame(event, MAX_PROTECTED_GRPC_RESPONSE_BYTES)
        .map_err(|_| BackendError::ResponseTooLarge)?;
    tokio::select! {
        biased;
        _ = wait_flag(force_stop_rx) => {
            canceled.store(true, Ordering::SeqCst);
            Err(BackendError::Canceled)
        }
        write_res = timeout(write_budget, async {
            let mut s = stream.lock().await;
            while !frame.is_empty() {
                if canceled.load(Ordering::SeqCst) {
                    return Err(BackendError::Canceled);
                }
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
        }) => match write_res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(BackendError::DeadlineExceeded),
        }
    }
}

async fn run_bounded_stream_call<F>(
    fut: F,
    deadline: Instant,
    force_stop_rx: &mut watch::Receiver<bool>,
    canceled: &AtomicBool,
) -> Result<(), Status>
where
    F: Future<Output = Result<(), BackendError>>,
{
    if *force_stop_rx.borrow() {
        canceled.store(true, Ordering::SeqCst);
        return Err(Status::unavailable("server shutting down"));
    }
    let now = Instant::now();
    if now >= deadline {
        canceled.store(true, Ordering::SeqCst);
        return Err(Status::deadline_exceeded(
            "stream lifetime expired; reconnect",
        ));
    }
    let backend_deadline = deadline.min(now + STREAM_BACKEND_BUDGET);
    tokio::select! {
        biased;
        _ = wait_flag(force_stop_rx) => {
            canceled.store(true, Ordering::SeqCst);
            Err(Status::unavailable("server shutting down"))
        }
        _ = tokio::time::sleep_until(backend_deadline) => {
            canceled.store(true, Ordering::SeqCst);
            if Instant::now() >= deadline {
                Err(Status::deadline_exceeded("stream lifetime expired; reconnect"))
            } else {
                Err(Status::deadline_exceeded("context deadline exceeded"))
            }
        }
        res = fut => res.map_err(role_status),
    }
}

/// Runs the roles-v1 server-streaming event loop for one authenticated
/// `Events/Subscribe` RPC until `deadline`, client reset, or forced shutdown.
pub async fn subscribe_role_events(
    req: &SubscribeEventsRequest,
    principal: &IntegrationPrincipal,
    backend: &Arc<dyn QueryBackend>,
    bus: &Arc<Bus>,
    send_stream: Arc<Mutex<SendStream<Bytes>>>,
    deadline: Instant,
    mut force_stop_rx: watch::Receiver<bool>,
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
    let canceled = Arc::new(AtomicBool::new(false));

    // Helper: transmit a projected IntegrationEvent inside the backend's
    // bounded-delivery callback while holding the backend's policy lease.
    let deliver_projection = |projection: IntegrationEvent,
                              state: Arc<Mutex<DeliveryState>>,
                              stream: Arc<Mutex<SendStream<Bytes>>>,
                              mut force_rx: watch::Receiver<bool>,
                              canceled_flag: Arc<AtomicBool>| async move {
        let prepared = {
            let st = state.lock().await;
            let cancel_ref = &canceled_flag;
            match st.prepare(&projection, want_speaking, || {
                cancel_ref.load(Ordering::SeqCst)
            }) {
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
        write_h2_event_frame(
            &stream,
            prepared.event(),
            deadline,
            &mut force_rx,
            &canceled_flag,
        )
        .await?;
        state.lock().await.commit(prepared);
        Ok(())
    };

    // Initial snapshot push (bounded by force_stop, deadline, and 10s backend budget).
    let init_state = Arc::clone(&delivery_state);
    let init_stream = Arc::clone(&send_stream);
    let init_force = force_stop_rx.clone();
    let init_canceled = Arc::clone(&canceled);
    if let Err(st) = run_bounded_stream_call(
        backend.with_integration_snapshot(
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
                        init_force,
                        init_canceled,
                    )
                    .await
                })
            }),
        ),
        deadline,
        &mut force_stop_rx,
        &canceled,
    )
    .await
    {
        return st;
    }

    // 1-second reconciliation ticker so policy revocations take effect even
    // during event-bus silence. Use Delay so slow snapshots never burst
    // back-to-back overdue ticks, and arbitrate fairly against bus events.
    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await; // consume immediate first tick

    enum LoopWork {
        Tick,
        Event(Option<noxa_eventbus::Event>),
    }

    loop {
        if sub.dropped() != 0 {
            canceled.store(true, Ordering::SeqCst);
            return Status::resource_exhausted("event stream fell behind; resync required");
        }
        let now = Instant::now();
        if now >= deadline {
            canceled.store(true, Ordering::SeqCst);
            return Status::deadline_exceeded("stream lifetime expired; reconnect");
        }
        let sleep_until_deadline = tokio::time::sleep_until(deadline);
        let reset_fut = async {
            let mut s = send_stream.lock().await;
            std::future::poll_fn(|cx| s.poll_reset(cx)).await
        };
        let work_fut = async {
            tokio::select! {
                _ = tick.tick() => LoopWork::Tick,
                maybe_ev = sub.recv() => LoopWork::Event(maybe_ev),
            }
        };

        let work = tokio::select! {
            biased;
            _ = wait_flag(&mut force_stop_rx) => {
                canceled.store(true, Ordering::SeqCst);
                return Status::unavailable("server shutting down");
            }
            _ = reset_fut => {
                canceled.store(true, Ordering::SeqCst);
                return Status::canceled("client disconnected");
            }
            _ = sleep_until_deadline => {
                canceled.store(true, Ordering::SeqCst);
                return Status::deadline_exceeded("stream lifetime expired; reconnect");
            }
            w = work_fut => w,
        };

        match work {
            LoopWork::Tick => {
                let st = Arc::clone(&delivery_state);
                let ss = Arc::clone(&send_stream);
                let frx = force_stop_rx.clone();
                let cflag = Arc::clone(&canceled);
                if let Err(status) = run_bounded_stream_call(
                    backend.with_integration_snapshot(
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
                                    frx,
                                    cflag,
                                )
                                .await
                            })
                        }),
                    ),
                    deadline,
                    &mut force_stop_rx,
                    &canceled,
                )
                .await
                {
                    return status;
                }
                tick.reset();
            }
            LoopWork::Event(maybe_ev) => {
                let Some(event) = maybe_ev else {
                    canceled.store(true, Ordering::SeqCst);
                    return Status::unavailable("event stream unavailable; reconnect and resync");
                };
                let st = Arc::clone(&delivery_state);
                let ss = Arc::clone(&send_stream);
                let frx = force_stop_rx.clone();
                let cflag = Arc::clone(&canceled);
                if let Err(status) = run_bounded_stream_call(
                    event_backend.with_integration_event(
                        principal,
                        event,
                        Box::new(move |projection| {
                            Box::pin(async move {
                                deliver_projection(projection, st, ss, frx, cflag).await
                            })
                        }),
                    ),
                    deadline,
                    &mut force_stop_rx,
                    &canceled,
                )
                .await
                {
                    return status;
                }
            }
        }
    }
}
