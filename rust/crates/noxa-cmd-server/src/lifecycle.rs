//! Server lifecycle, shutdown grace reminders, diagnostic endpoints, ICE
//! provider, icon discovery, event-bus metrics, and audit partition warner
//! (port of helper functions in `cmd/server/main.go`).

use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::CONTENT_TYPE;
use http::{HeaderValue, Response, StatusCode};
use noxa_config::{Config, RecordingConfig};
use noxa_eventbus::Bus;
use noxa_health::{Server as HealthServer, handler_fn};
use noxa_metrics::{EventBusStats, Metrics};
use noxa_netproto::IceServer;
use noxa_recorder::Config as RecorderConfig;
use noxa_server::{IceServersFn, discover_channel_icon_ids};
use noxa_state::Manager as StateManager;
use noxa_store::Store;
use time::OffsetDateTime;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// Remaining times at which a running shutdown grace period repeats its
/// announcement so clients that connected late still see it.
pub const SHUTDOWN_REMINDERS: [Duration; 4] = [
    Duration::from_secs(5 * 60),
    Duration::from_secs(60),
    Duration::from_secs(30),
    Duration::from_secs(10),
];

/// Exit report sent by every spawned top-level service task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceExit {
    pub name: String,
    pub err: Option<String>,
}

/// Disarms on normal completion of a service task; if the future unwinds due
/// to a panic, reports a fatal [`ServiceExit`] so the supervisor immediately
/// initiates shutdown instead of leaving the process running half-alive.
struct PanicExitGuard {
    exits: Option<mpsc::Sender<ServiceExit>>,
    name: String,
}

impl Drop for PanicExitGuard {
    fn drop(&mut self) {
        if let Some(exits) = self.exits.take() {
            let _ = exits.try_send(ServiceExit {
                name: std::mem::take(&mut self.name),
                err: Some("service task panicked".to_owned()),
            });
        }
    }
}

/// Spawns `start` and guarantees an exit report (including an unexpected
/// `Ok(())` or a task panic) is sent on `exits`.
pub fn start_service<F>(
    exits: mpsc::Sender<ServiceExit>,
    name: impl Into<String>,
    start: F,
) -> tokio::task::JoinHandle<()>
where
    F: Future<Output = Result<(), String>> + Send + 'static,
{
    let name = name.into();
    tokio::spawn(async move {
        let mut panic_guard = PanicExitGuard {
            exits: Some(exits.clone()),
            name: name.clone(),
        };
        let err = start.await.err();
        panic_guard.exits = None;
        let _ = exits.send(ServiceExit { name, err }).await;
    })
}

/// Formats an unexpected service exit while preserving any underlying cause.
#[must_use]
pub fn unexpected_service_exit(exit: ServiceExit) -> String {
    match exit.err {
        None => format!("{} exited unexpectedly", exit.name),
        Some(cause) => format!("{} exited unexpectedly: {cause}", exit.name),
    }
}

/// Combines shutdown errors across services while ignoring clean listener-closed
/// errors (`net.ErrClosed` equivalent).
#[must_use]
pub fn join_shutdown_error(
    current: Option<String>,
    service: &str,
    err: Option<&str>,
    is_closed: bool,
) -> Option<String> {
    if is_closed {
        return current;
    }
    let Some(msg) = err else {
        return current;
    };
    let entry = format!("shutting down {service}: {msg}");
    match current {
        None => Some(entry),
        Some(prev) => Some(format!("{prev}\n{entry}")),
    }
}

/// Copies `RecordingConfig` into `noxa_recorder::Config` with independent
/// argument vectors.
#[must_use]
pub fn recorder_config(cfg: &RecordingConfig) -> RecorderConfig {
    RecorderConfig {
        enabled: cfg.enabled,
        dir: cfg.dir.clone(),
        ffmpeg_path: cfg.ffmpeg_path.clone(),
        format: cfg.format.clone(),
        video_args: (!cfg.video_args.is_empty()).then(|| cfg.video_args.clone()),
        audio_args: (!cfg.audio_args.is_empty()).then(|| cfg.audio_args.clone()),
        max_concurrent: cfg.max_concurrent,
        max_seconds: cfg.max_seconds,
        windows_acl_ready: cfg.windows_acl_ready,
    }
}

/// Flags only confined, supported, regular channel icons at startup so
/// snapshots never trust arbitrary directory entries.
pub fn mark_channel_icons(
    file_root: impl AsRef<Path>,
    manager: &StateManager,
) -> Result<usize, String> {
    let ids = discover_channel_icon_ids(file_root.as_ref()).map_err(|e| e.to_string())?;
    let mut marked = 0usize;
    for id in ids {
        if manager.set_channel_has_icon(id, true) {
            marked += 1;
        }
    }
    Ok(marked)
}

/// Registers opt-in runtime diagnostic endpoints under `/debug/pprof/` on the
/// health server's private mux (direct loopback GET only).
pub fn register_pprof_endpoints(health_server: &HealthServer, enabled: bool) {
    if !enabled {
        return;
    }
    let index_body = concat!(
        "noxa runtime diagnostics (Rust)\n",
        "endpoints:\n",
        "  /debug/pprof/\n",
        "  /debug/pprof/cmdline\n",
        "  /debug/pprof/profile\n",
        "  /debug/pprof/symbol\n",
        "  /debug/pprof/trace\n",
    );
    health_server.handle_local_get(
        "/debug/pprof/",
        handler_fn(move |_req| async move { plain_text_ok(index_body.to_owned()) }),
    );
    health_server.handle_local_get(
        "/debug/pprof/cmdline",
        handler_fn(|_req| async {
            let cmdline = std::env::args().collect::<Vec<_>>().join("\0");
            plain_text_ok(cmdline)
        }),
    );
    health_server.handle_local_get(
        "/debug/pprof/profile",
        handler_fn(|_req| async {
            plain_text_ok(format!(
                "profile capture unsupported in Rust build (pid={}, version={})\n",
                std::process::id(),
                noxa_version::string()
            ))
        }),
    );
    health_server.handle_local_get(
        "/debug/pprof/symbol",
        handler_fn(|_req| async { plain_text_ok("num_symbols: 0\n".to_owned()) }),
    );
    health_server.handle_local_get(
        "/debug/pprof/trace",
        handler_fn(|_req| async {
            plain_text_ok(format!(
                "execution trace unsupported in Rust build (pid={}, version={})\n",
                std::process::id(),
                noxa_version::string()
            ))
        }),
    );
}

fn plain_text_ok(body: String) -> Response<Bytes> {
    let mut res = Response::new(Bytes::from(body));
    *res.status_mut() = StatusCode::OK;
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res
}

/// Builds the `Deps.ice_servers` callback: clients receive configured STUN
/// servers plus, when `turn.secret` and `turn.uris` are set, a TURN entry
/// with time-limited REST API credentials minted per client unique ID.
/// Returns `None` when nothing is configured to deliver.
#[must_use]
pub fn ice_servers_provider(cfg: &Config) -> Option<IceServersFn> {
    let stun: Vec<String> = cfg
        .webrtc
        .ice_servers
        .iter()
        .filter(|u| u.starts_with("stun:"))
        .cloned()
        .collect();
    let turn_enabled = !cfg.turn.secret.is_empty() && !cfg.turn.uris.is_empty();
    if !turn_enabled && stun.is_empty() {
        return None;
    }
    if !cfg.turn.managed && !cfg.turn.secret.is_empty() && !turn_enabled {
        tracing::warn!("turn.secret set but turn.uris is empty; TURN disabled");
    }
    let secret = cfg.turn.secret.clone();
    let uris = cfg.turn.uris.clone();
    let ttl = cfg
        .turn
        .credentials_ttl
        .to_std_duration()
        .unwrap_or_default();
    Some(Arc::new(move |unique_id: &str| {
        let mut out = Vec::new();
        if !stun.is_empty() {
            out.push(IceServer {
                urls: stun.clone(),
                username: String::new(),
                credential: String::new(),
            });
        }
        if turn_enabled {
            let (username, credential) =
                noxa_turn::credentials(&secret, unique_id, ttl, SystemTime::now());
            out.push(IceServer {
                urls: uris.clone(),
                username,
                credential,
            });
        }
        out
    }))
}

/// Publishes the event-bus counters on `/metrics` (`noxa_eventbus_*`).
pub fn register_event_bus_metrics(metrics: &Metrics, bus: Bus) {
    metrics.register_event_bus_stats(move || {
        let s = bus.stats();
        EventBusStats {
            subscribers: i64::try_from(s.subscribers).unwrap_or(i64::MAX),
            published: s.published,
            dropped: s.dropped,
            evicted: s.evicted,
        }
    });
}

async fn wait_skip_signal(skip: &mut mpsc::Receiver<()>, open: &mut bool) {
    if !*open {
        std::future::pending::<()>().await;
    }
    match skip.recv().await {
        Some(()) => {}
        None => {
            *open = false;
            std::future::pending::<()>().await;
        }
    }
}

/// Announces shutdown, repeats at each reminder that falls inside `grace`,
/// and returns `false` when `grace` elapses or `true` when `skip` receives a
/// second signal.
///
/// Announcements run on the blocking thread pool so a stalled fan-out never
/// delays the deadline, a second signal, or async worker threads.
pub async fn run_shutdown_grace<F>(
    grace: Duration,
    announce: F,
    mut skip: mpsc::Receiver<()>,
) -> bool
where
    F: Fn(Duration) + Send + Sync + 'static,
{
    let announce = Arc::new(announce);
    let deadline = Instant::now() + grace;
    let mut skip_open = true;
    {
        let announce = Arc::clone(&announce);
        tokio::task::spawn_blocking(move || {
            announce(grace);
        });
    }
    for remaining in SHUTDOWN_REMINDERS {
        if remaining >= grace {
            continue;
        }
        let target = deadline.checked_sub(remaining).unwrap_or_else(Instant::now);
        tokio::select! {
            biased;
            () = wait_skip_signal(&mut skip, &mut skip_open) => return true,
            () = tokio::time::sleep_until(target) => {
                let left = deadline.saturating_duration_since(Instant::now());
                let announce = Arc::clone(&announce);
                tokio::task::spawn_blocking(move || {
                    announce(left);
                });
            }
        }
    }
    tokio::select! {
        biased;
        () = wait_skip_signal(&mut skip, &mut skip_open) => true,
        () = tokio::time::sleep_until(deadline) => false,
    }
}

/// Builds the retention task callback that warns at most once every 24 hours
/// when next month's `audit_log` partition is missing or rows reached the
/// `DEFAULT` partition.
pub fn audit_partition_warner(
    store: Arc<Store>,
) -> impl FnMut(noxa_retention::Batch, SystemTime) -> noxa_retention::BoxFuture + Send + 'static {
    let last_warn: Arc<Mutex<Option<SystemTime>>> = Arc::new(Mutex::new(None));
    move |_batch, now| {
        let store = Arc::clone(&store);
        let last_warn = Arc::clone(&last_warn);
        Box::pin(async move {
            if let Some(prev) = *last_warn.lock().unwrap_or_else(|e| e.into_inner())
                && now.duration_since(prev).unwrap_or(Duration::ZERO)
                    < Duration::from_secs(24 * 3600)
            {
                return Ok(());
            }
            let unix_secs = now
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let now_dt = OffsetDateTime::from_unix_timestamp(unix_secs)
                .unwrap_or(OffsetDateTime::UNIX_EPOCH);
            let coverage = store
                .audit_partition_coverage(now_dt)
                .await
                .map_err(|e| -> noxa_retention::TaskError { Box::new(e) })?;
            if !coverage.partitioned {
                return Ok(());
            }
            if !coverage.next_month_ready || coverage.default_has_rows {
                *last_warn.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
                tracing::warn!(
                    next_month_partition = coverage.next_month_ready,
                    default_partition_has_rows = coverage.default_has_rows,
                    "audit_log needs partition maintenance; run noxa-migrate offline"
                );
            }
            Ok(())
        })
    }
}
