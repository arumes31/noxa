//! Prometheus and OpenMetrics registry with a narrow [`Sink`] trait and
//! bounded label allowlists (port of `internal/metrics`).

mod process;
mod render;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use noxa_netproto::CONTROL_CLOSE_REASONS;
use noxa_version::Metadata;

pub use render::{
    OPENMETRICS_1_0_0_CONTENT_TYPE, OPENMETRICS_CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE,
    ScrapeResponse, accepts_openmetrics, negotiate_openmetrics, render_openmetrics,
    render_prometheus,
};

/// Maximum concurrent scrape requests served by [`Metrics::handle_scrape`].
pub const METRICS_MAX_REQUESTS_IN_FLIGHT: usize = 5;

/// Target handler timeout for scrape responses (mirrors `metricsHandlerTimeout`).
pub const METRICS_HANDLER_TIMEOUT: Duration = Duration::from_secs(10);

/// Duration histogram buckets in seconds (`.001` through `5`).
pub const DURATION_BUCKETS: [f64; 11] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
];

/// Broadcast client outbound backlog depth buckets (`0` through `16`).
pub const BACKLOG_BUCKETS: [f64; 7] = [0.0, 1.0, 2.0, 4.0, 8.0, 12.0, 16.0];

/// Narrow metrics interface consumed across noXa. [`Metrics`] and [`Noop`]
/// implement it.
pub trait Sink: Send + Sync {
    fn inc_udp_packets(&self, kind: &str);
    fn inc_udp_packets_dropped(&self);
    fn inc_udp_packets_rate_limited(&self);
    fn inc_tcp_connections(&self);
    fn inc_chat_message(&self, scope: &str);
    fn inc_rtp_forwarded(&self, media: &str, n: i64);
    fn inc_file_transfer(&self, direction: &str, result: &str);
    fn inc_auth_failure(&self, transport: &str, reason: &str);
    fn inc_control_disconnect(&self, transport: &str, reason: &str);
    fn inc_recording_error(&self, operation: &str);
    fn inc_chat_crypto_failure(&self, operation: &str);
    fn inc_push_delivery(&self, result: &str);
    fn add_file_reconcile(&self, action: &str, n: i64);
    fn inc_ingress_shield(&self, event: &str);
}

/// Database connection pool statistics sampled at scrape time
/// (mirrors Go's `database/sql.DBStats`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DbPoolStats {
    pub max_open_connections: i64,
    pub open_connections: i64,
    pub in_use: i64,
    pub idle: i64,
    pub wait_count: i64,
    pub wait_duration: Duration,
    pub max_idle_closed: i64,
    pub max_idle_time_closed: i64,
    pub max_lifetime_closed: i64,
}

/// Kind of a gathered metric family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricType {
    Counter,
    Gauge,
    Histogram,
}

impl MetricType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
        }
    }
}

/// Cumulative bucket entry in a [`HistogramValue`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HistogramBucket {
    pub upper_bound: f64,
    pub cumulative_count: u64,
}

/// Snapshot of a single histogram series.
#[derive(Debug, Clone, PartialEq)]
pub struct HistogramValue {
    pub sample_count: u64,
    pub sample_sum: f64,
    pub buckets: Vec<HistogramBucket>,
}

/// Value of one gathered metric sample.
#[derive(Debug, Clone, PartialEq)]
pub enum MetricValue {
    Counter(f64),
    Gauge(f64),
    Histogram(HistogramValue),
}

/// Single labeled series inside a [`MetricFamily`].
/// Labels are always sorted alphabetically by label name.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricSample {
    pub labels: Vec<(String, String)>,
    pub value: MetricValue,
}

/// Gathered Prometheus metric family.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricFamily {
    pub name: String,
    pub help: String,
    pub metric_type: MetricType,
    pub metrics: Vec<MetricSample>,
}

#[derive(Debug)]
struct HistogramState {
    bounds: &'static [f64],
    counts: Vec<u64>,
    sample_count: u64,
    sample_sum: f64,
}

impl HistogramState {
    fn new(bounds: &'static [f64]) -> Self {
        Self {
            bounds,
            counts: vec![0; bounds.len()],
            sample_count: 0,
            sample_sum: 0.0,
        }
    }

    fn observe(&mut self, value: f64) {
        self.sample_count += 1;
        self.sample_sum += value;
        for (idx, &bound) in self.bounds.iter().enumerate() {
            if value <= bound {
                self.counts[idx] += 1;
            }
        }
    }

    fn snapshot(&self) -> HistogramValue {
        let buckets = self
            .bounds
            .iter()
            .zip(&self.counts)
            .map(|(&upper_bound, &cumulative_count)| HistogramBucket {
                upper_bound,
                cumulative_count,
            })
            .collect();
        HistogramValue {
            sample_count: self.sample_count,
            sample_sum: self.sample_sum,
            buckets,
        }
    }
}

/// Event-bus statistics sampled at scrape time (`registerEventBusMetrics` in `cmd/server/main.go`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EventBusStats {
    pub subscribers: i64,
    pub published: u64,
    pub dropped: u64,
    pub evicted: u64,
}

type StateStatsFn = Box<dyn Fn() -> (i64, i64) + Send + Sync>;
type IntCallbackFn = Box<dyn Fn() -> i64 + Send + Sync>;
type DbPoolStatsFn = Box<dyn Fn() -> DbPoolStats + Send + Sync>;
type EventBusStatsFn = Box<dyn Fn() -> EventBusStats + Send + Sync>;

/// Prometheus-backed [`Sink`] and scrape registry.
pub struct Metrics {
    build_version: String,
    build_commit: String,
    in_flight: AtomicUsize,

    state_stats: OnceLock<StateStatsFn>,
    webrtc_peer_count: OnceLock<IntCallbackFn>,
    udp_inbound_queue_depth: OnceLock<IntCallbackFn>,
    recorder_session_count: OnceLock<IntCallbackFn>,
    db_pool_stats: OnceLock<DbPoolStatsFn>,
    event_bus_stats: OnceLock<EventBusStatsFn>,

    udp_dropped: AtomicU64,
    udp_rate_limited: AtomicU64,
    tcp_connections: AtomicU64,

    udp_packets: Mutex<BTreeMap<&'static str, u64>>,
    chat_messages: Mutex<BTreeMap<&'static str, u64>>,
    rtp_forwarded: Mutex<BTreeMap<&'static str, u64>>,
    file_transfers: Mutex<BTreeMap<(&'static str, &'static str), u64>>,
    auth_failures: Mutex<BTreeMap<(&'static str, &'static str), u64>>,
    control_disconnect: Mutex<BTreeMap<(&'static str, &'static str), u64>>,
    recording_errors: Mutex<BTreeMap<&'static str, u64>>,
    chat_crypto_failure: Mutex<BTreeMap<&'static str, u64>>,
    push_deliveries: Mutex<BTreeMap<&'static str, u64>>,
    file_reconcile: Mutex<BTreeMap<&'static str, u64>>,
    ingress_shield: Mutex<BTreeMap<&'static str, u64>>,

    readiness_duration: Mutex<BTreeMap<(&'static str, &'static str), HistogramState>>,
    broadcast_duration: Mutex<HistogramState>,
    broadcast_backlog: Mutex<HistogramState>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    /// Constructs a new `Metrics` registry with default unstamped build info.
    pub fn new() -> Self {
        Self::with_build_info(Metadata::default().to_string(), "")
    }

    /// Constructs a new `Metrics` registry with explicit `noxa_build_info` labels.
    pub fn with_build_info(version: impl Into<String>, commit: impl Into<String>) -> Self {
        Self {
            build_version: version.into(),
            build_commit: commit.into(),
            in_flight: AtomicUsize::new(0),
            state_stats: OnceLock::new(),
            webrtc_peer_count: OnceLock::new(),
            udp_inbound_queue_depth: OnceLock::new(),
            recorder_session_count: OnceLock::new(),
            db_pool_stats: OnceLock::new(),
            event_bus_stats: OnceLock::new(),
            udp_dropped: AtomicU64::new(0),
            udp_rate_limited: AtomicU64::new(0),
            tcp_connections: AtomicU64::new(0),
            udp_packets: Mutex::new(BTreeMap::new()),
            chat_messages: Mutex::new(BTreeMap::new()),
            rtp_forwarded: Mutex::new(BTreeMap::new()),
            file_transfers: Mutex::new(BTreeMap::new()),
            auth_failures: Mutex::new(BTreeMap::new()),
            control_disconnect: Mutex::new(BTreeMap::new()),
            recording_errors: Mutex::new(BTreeMap::new()),
            chat_crypto_failure: Mutex::new(BTreeMap::new()),
            push_deliveries: Mutex::new(BTreeMap::new()),
            file_reconcile: Mutex::new(BTreeMap::new()),
            ingress_shield: Mutex::new(BTreeMap::new()),
            readiness_duration: Mutex::new(BTreeMap::new()),
            broadcast_duration: Mutex::new(HistogramState::new(&DURATION_BUCKETS)),
            broadcast_backlog: Mutex::new(HistogramState::new(&BACKLOG_BUCKETS)),
        }
    }

    /// Registers a scrape-time database pool statistics callback. First
    /// registration wins.
    pub fn register_db_pool<F>(&self, stats: F)
    where
        F: Fn() -> DbPoolStats + Send + Sync + 'static,
    {
        let _ = self.db_pool_stats.set(Box::new(stats));
    }

    /// Registers a scrape-time event-bus statistics callback (`noxa_eventbus_*`).
    /// First registration wins.
    pub fn register_event_bus_stats<F>(&self, stats: F)
    where
        F: Fn() -> EventBusStats + Send + Sync + 'static,
    {
        let _ = self.event_bus_stats.set(Box::new(stats));
    }

    /// Registers the state snapshot callback `(clients, channels)`. First
    /// registration wins.
    pub fn register_state_stats<F>(&self, stats: F)
    where
        F: Fn() -> (i64, i64) + Send + Sync + 'static,
    {
        let _ = self.state_stats.set(Box::new(stats));
    }

    /// Registers the scrape-time WebRTC peer counter. First registration wins.
    pub fn register_webrtc_peer_count<F>(&self, peer_count: F)
    where
        F: Fn() -> i64 + Send + Sync + 'static,
    {
        let _ = self.webrtc_peer_count.set(Box::new(peer_count));
    }

    /// Registers the scrape-time UDP inbound queue depth callback. First
    /// registration wins.
    pub fn register_udp_inbound_queue_depth<F>(&self, queue_depth: F)
    where
        F: Fn() -> i64 + Send + Sync + 'static,
    {
        let _ = self.udp_inbound_queue_depth.set(Box::new(queue_depth));
    }

    /// Registers the scrape-time recording session counter. First registration
    /// wins.
    pub fn register_recorder_session_count<F>(&self, session_count: F)
    where
        F: Fn() -> i64 + Send + Sync + 'static,
    {
        let _ = self.recorder_session_count.set(Box::new(session_count));
    }

    /// Records the duration of a dependency readiness probe.
    pub fn observe_readiness(&self, component: &str, result: &str, duration: Duration) {
        self.observe_readiness_seconds(component, result, duration.as_secs_f64());
    }

    /// Records a readiness probe duration in seconds (negative values clamp to `0`).
    pub fn observe_readiness_seconds(&self, component: &str, result: &str, seconds: f64) {
        let comp = readiness_component_label(component);
        let res = readiness_result_label(result);
        let val = non_negative_seconds(seconds);
        let mut map = self.readiness_duration.lock().expect("metrics mutex");
        map.entry((comp, res))
            .or_insert_with(|| HistogramState::new(&DURATION_BUCKETS))
            .observe(val);
    }

    /// Records the duration to build a channel tree snapshot for one viewer.
    pub fn observe_broadcast_snapshot(&self, duration: Duration) {
        self.observe_broadcast_snapshot_seconds(duration.as_secs_f64());
    }

    /// Records a broadcast snapshot duration in seconds (negative values clamp to `0`).
    pub fn observe_broadcast_snapshot_seconds(&self, seconds: f64) {
        self.broadcast_duration
            .lock()
            .expect("metrics mutex")
            .observe(non_negative_seconds(seconds));
    }

    /// Records a client outbound queue depth after a broadcast send attempt
    /// (negative values clamp to `0`).
    pub fn observe_broadcast_client_backlog(&self, depth: i64) {
        self.broadcast_backlog
            .lock()
            .expect("metrics mutex")
            .observe(non_negative(depth));
    }

    /// Gathers all registered `noxa_*` metric families in alphabetical order,
    /// matching Prometheus `Registry.Gather()`.
    pub fn gather(&self) -> Vec<MetricFamily> {
        let mut families = Vec::with_capacity(32);

        // auth_failures
        {
            let map = self.auth_failures.lock().expect("metrics mutex");
            if !map.is_empty() {
                let mut metrics: Vec<MetricSample> = map
                    .iter()
                    .map(|(&(reason, transport), &v)| MetricSample {
                        labels: vec![
                            ("reason".to_owned(), reason.to_owned()),
                            ("transport".to_owned(), transport.to_owned()),
                        ],
                        value: MetricValue::Counter(v as f64),
                    })
                    .collect();
                sort_samples(&mut metrics);
                families.push(MetricFamily {
                    name: "noxa_auth_failures_total".to_owned(),
                    help: "Rejected authentication attempts by transport and stable reason."
                        .to_owned(),
                    metric_type: MetricType::Counter,
                    metrics,
                });
            }
        }

        // broadcast_client_backlog_depth
        {
            let hist = self.broadcast_backlog.lock().expect("metrics mutex");
            families.push(MetricFamily {
                name: "noxa_broadcast_client_backlog_depth".to_owned(),
                help: "Client outbound queue depth after a broadcast send attempt.".to_owned(),
                metric_type: MetricType::Histogram,
                metrics: vec![MetricSample {
                    labels: Vec::new(),
                    value: MetricValue::Histogram(hist.snapshot()),
                }],
            });
        }

        // broadcast_snapshot_duration_seconds
        {
            let hist = self.broadcast_duration.lock().expect("metrics mutex");
            families.push(MetricFamily {
                name: "noxa_broadcast_snapshot_duration_seconds".to_owned(),
                help: "Time to build the channel tree snapshot for one viewer.".to_owned(),
                metric_type: MetricType::Histogram,
                metrics: vec![MetricSample {
                    labels: Vec::new(),
                    value: MetricValue::Histogram(hist.snapshot()),
                }],
            });
        }

        // build_info
        families.push(MetricFamily {
            name: "noxa_build_info".to_owned(),
            help: "Embedded build metadata (always 1).".to_owned(),
            metric_type: MetricType::Gauge,
            metrics: vec![MetricSample {
                labels: vec![
                    ("commit".to_owned(), self.build_commit.clone()),
                    ("version".to_owned(), self.build_version.clone()),
                ],
                value: MetricValue::Gauge(1.0),
            }],
        });

        let (clients, channels) = self.state_stats.get().map_or((0, 0), |callback| callback());

        // channels_active
        families.push(scalar_gauge(
            "noxa_channels_active",
            "Currently active channels.",
            non_negative(channels),
        ));

        // chat_crypto_failures
        push_single_label_counter(
            &mut families,
            "noxa_chat_crypto_failures_total",
            "Chat cryptography failures by stable public operation.",
            "operation",
            &self.chat_crypto_failure,
        );

        // chat_messages
        push_single_label_counter(
            &mut families,
            "noxa_chat_messages_total",
            "Chat messages routed by scope (channel/direct/global).",
            "scope",
            &self.chat_messages,
        );

        // clients_connected
        families.push(scalar_gauge(
            "noxa_clients_connected",
            "Currently connected control-channel clients.",
            non_negative(clients),
        ));

        // control_disconnects
        {
            let map = self.control_disconnect.lock().expect("metrics mutex");
            if !map.is_empty() {
                let mut metrics: Vec<MetricSample> = map
                    .iter()
                    .map(|(&(reason, transport), &v)| MetricSample {
                        labels: vec![
                            ("reason".to_owned(), reason.to_owned()),
                            ("transport".to_owned(), transport.to_owned()),
                        ],
                        value: MetricValue::Counter(v as f64),
                    })
                    .collect();
                sort_samples(&mut metrics);
                families.push(MetricFamily {
                    name: "noxa_control_disconnects_total".to_owned(),
                    help: "Closed control connections by transport and fixed close reason."
                        .to_owned(),
                    metric_type: MetricType::Counter,
                    metrics,
                });
            }
        }

        // db_pool_* (only when registered)
        if let Some(cb) = self.db_pool_stats.get() {
            let s = cb();
            families.push(scalar_counter(
                "noxa_db_pool_closed_max_idle_time_total",
                "PostgreSQL connections closed after exceeding the idle time limit.",
                s.max_idle_time_closed as f64,
            ));
            families.push(scalar_counter(
                "noxa_db_pool_closed_max_idle_total",
                "PostgreSQL connections closed after exceeding the idle pool limit.",
                s.max_idle_closed as f64,
            ));
            families.push(scalar_counter(
                "noxa_db_pool_closed_max_lifetime_total",
                "PostgreSQL connections closed after exceeding the lifetime limit.",
                s.max_lifetime_closed as f64,
            ));
            families.push(scalar_gauge(
                "noxa_db_pool_idle_connections",
                "Idle PostgreSQL pool connections.",
                s.idle as f64,
            ));
            families.push(scalar_gauge(
                "noxa_db_pool_in_use_connections",
                "PostgreSQL pool connections currently in use.",
                s.in_use as f64,
            ));
            families.push(scalar_gauge(
                "noxa_db_pool_max_open_connections",
                "Configured maximum PostgreSQL pool connections.",
                s.max_open_connections as f64,
            ));
            families.push(scalar_gauge(
                "noxa_db_pool_open_connections",
                "Open PostgreSQL pool connections.",
                s.open_connections as f64,
            ));
            families.push(scalar_counter(
                "noxa_db_pool_wait_count_total",
                "Requests that waited for a PostgreSQL pool connection.",
                s.wait_count as f64,
            ));
            families.push(scalar_counter(
                "noxa_db_pool_wait_duration_seconds_total",
                "Total time spent waiting for PostgreSQL pool connections.",
                s.wait_duration.as_secs_f64(),
            ));
        }

        // eventbus_* (only when registered)
        if let Some(cb) = self.event_bus_stats.get() {
            let s = cb();
            families.push(scalar_counter(
                "noxa_eventbus_dropped_total",
                "Events dropped because a subscriber was not draining its buffer.",
                s.dropped as f64,
            ));
            families.push(scalar_counter(
                "noxa_eventbus_evicted_total",
                "Subscribers evicted for persistently failing to drain.",
                s.evicted as f64,
            ));
            families.push(scalar_counter(
                "noxa_eventbus_published_total",
                "Events published to the event bus.",
                s.published as f64,
            ));
            families.push(scalar_gauge(
                "noxa_eventbus_subscribers",
                "Current number of event-bus subscribers (bots).",
                non_negative(s.subscribers),
            ));
        }

        // file_reconcile
        push_single_label_counter(
            &mut families,
            "noxa_file_reconcile_total",
            "File storage sweep results: stale_partial, orphan_blob, missing_blob, row_removed, removal_failed.",
            "action",
            &self.file_reconcile,
        );

        // file_transfers
        {
            let map = self.file_transfers.lock().expect("metrics mutex");
            if !map.is_empty() {
                let mut metrics: Vec<MetricSample> = map
                    .iter()
                    .map(|(&(direction, result), &v)| MetricSample {
                        labels: vec![
                            ("direction".to_owned(), direction.to_owned()),
                            ("result".to_owned(), result.to_owned()),
                        ],
                        value: MetricValue::Counter(v as f64),
                    })
                    .collect();
                sort_samples(&mut metrics);
                families.push(MetricFamily {
                    name: "noxa_file_transfers_total".to_owned(),
                    help: "File transfers by direction and result.".to_owned(),
                    metric_type: MetricType::Counter,
                    metrics,
                });
            }
        }

        // ingress_shield
        push_single_label_counter(
            &mut families,
            "noxa_ingress_shield_events_total",
            "Anti-raid shield events: raised, lowered, challenged, solved, failed or rejected.",
            "event",
            &self.ingress_shield,
        );

        // push_deliveries
        push_single_label_counter(
            &mut families,
            "noxa_push_deliveries_total",
            "Web Push delivery attempts by result: ok, retry, gone or failed.",
            "result",
            &self.push_deliveries,
        );

        // readiness_probe_duration_seconds
        {
            let map = self.readiness_duration.lock().expect("metrics mutex");
            if !map.is_empty() {
                let mut metrics: Vec<MetricSample> = map
                    .iter()
                    .map(|(&(component, result), hist)| MetricSample {
                        labels: vec![
                            ("component".to_owned(), component.to_owned()),
                            ("result".to_owned(), result.to_owned()),
                        ],
                        value: MetricValue::Histogram(hist.snapshot()),
                    })
                    .collect();
                sort_samples(&mut metrics);
                families.push(MetricFamily {
                    name: "noxa_readiness_probe_duration_seconds".to_owned(),
                    help: "Duration of dependency readiness probes.".to_owned(),
                    metric_type: MetricType::Histogram,
                    metrics,
                });
            }
        }

        // recording_errors
        push_single_label_counter(
            &mut families,
            "noxa_recording_errors_total",
            "Recording lifecycle failures by stable operation.",
            "operation",
            &self.recording_errors,
        );

        // recordings_active
        let recordings = self
            .recorder_session_count
            .get()
            .map_or(0, |callback| callback());
        families.push(scalar_gauge(
            "noxa_recordings_active",
            "Currently active recording sessions.",
            non_negative(recordings),
        ));

        // rtp_packets_forwarded
        push_single_label_counter(
            &mut families,
            "noxa_rtp_packets_forwarded_total",
            "RTP packets forwarded by the SFU by media type.",
            "media",
            &self.rtp_forwarded,
        );

        // tcp_connections
        families.push(scalar_counter(
            "noxa_tcp_connections_total",
            "TCP control connections accepted.",
            self.tcp_connections.load(Ordering::Relaxed) as f64,
        ));

        // udp_inbound_queue_depth
        let udp_depth = self
            .udp_inbound_queue_depth
            .get()
            .map_or(0, |callback| callback());
        families.push(scalar_gauge(
            "noxa_udp_inbound_queue_depth",
            "UDP packets waiting for worker processing.",
            non_negative(udp_depth),
        ));

        // udp_packets_dropped
        families.push(scalar_counter(
            "noxa_udp_packets_dropped_total",
            "UDP packets rejected or dropped by rate limiting, queue pressure, or protocol validation.",
            self.udp_dropped.load(Ordering::Relaxed) as f64,
        ));

        // udp_packets_rate_limited
        families.push(scalar_counter(
            "noxa_udp_packets_rate_limited_total",
            "UDP packets dropped by the per-source rate limiter.",
            self.udp_rate_limited.load(Ordering::Relaxed) as f64,
        ));

        // udp_packets
        push_single_label_counter(
            &mut families,
            "noxa_udp_packets_total",
            "UDP packets processed by message kind.",
            "kind",
            &self.udp_packets,
        );

        // webrtc_peers
        let peers = self
            .webrtc_peer_count
            .get()
            .map_or(0, |callback| callback());
        families.push(scalar_gauge(
            "noxa_webrtc_peers",
            "Active WebRTC peer connections.",
            non_negative(peers),
        ));

        families.sort_by(|a, b| a.name.cmp(&b.name));
        families
    }

    /// Serves one `/metrics` scrape request, negotiating Prometheus 0.0.4 or
    /// OpenMetrics 1.0.0 from `accept_header` and enforcing
    /// [`METRICS_MAX_REQUESTS_IN_FLIGHT`].
    pub fn handle_scrape(&self, accept_header: Option<&str>) -> ScrapeResponse {
        let mut current = self.in_flight.load(Ordering::Acquire);
        loop {
            if current >= METRICS_MAX_REQUESTS_IN_FLIGHT {
                return ScrapeResponse {
                    status: 503,
                    content_type: "text/plain; charset=utf-8",
                    body: format!(
                        "Limit of concurrent requests reached ({METRICS_MAX_REQUESTS_IN_FLIGHT}), try again later.\n"
                    ),
                };
            }
            match self.in_flight.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }

        struct Guard<'a>(&'a AtomicUsize);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let _guard = Guard(&self.in_flight);

        let mut families = self.gather();
        families.extend(process::families());
        if let Some(content_type) = accept_header.and_then(negotiate_openmetrics) {
            ScrapeResponse {
                status: 200,
                content_type,
                body: render_openmetrics(&families),
            }
        } else {
            ScrapeResponse {
                status: 200,
                content_type: PROMETHEUS_CONTENT_TYPE,
                body: render_prometheus(&families),
            }
        }
    }
}

impl Sink for Metrics {
    fn inc_udp_packets(&self, kind: &str) {
        let label = udp_kind_label(kind);
        *self
            .udp_packets
            .lock()
            .expect("metrics mutex")
            .entry(label)
            .or_insert(0) += 1;
    }

    fn inc_udp_packets_dropped(&self) {
        self.udp_dropped.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_udp_packets_rate_limited(&self) {
        self.udp_rate_limited.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_tcp_connections(&self) {
        self.tcp_connections.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_chat_message(&self, scope: &str) {
        let label = chat_scope_label(scope);
        *self
            .chat_messages
            .lock()
            .expect("metrics mutex")
            .entry(label)
            .or_insert(0) += 1;
    }

    fn inc_rtp_forwarded(&self, media: &str, n: i64) {
        if n <= 0 {
            return;
        }
        let label = media_label(media);
        let mut map = self.rtp_forwarded.lock().expect("metrics mutex");
        let entry = map.entry(label).or_insert(0);
        *entry = entry.saturating_add(n as u64);
    }

    fn inc_file_transfer(&self, direction: &str, result: &str) {
        let key = (
            transfer_direction_label(direction),
            transfer_result_label(result),
        );
        *self
            .file_transfers
            .lock()
            .expect("metrics mutex")
            .entry(key)
            .or_insert(0) += 1;
    }

    fn inc_auth_failure(&self, transport: &str, reason: &str) {
        let key = (
            auth_failure_reason_label(reason),
            auth_transport_label(transport),
        );
        *self
            .auth_failures
            .lock()
            .expect("metrics mutex")
            .entry(key)
            .or_insert(0) += 1;
    }

    fn inc_control_disconnect(&self, transport: &str, reason: &str) {
        let key = (
            control_close_reason_label(reason),
            control_transport_label(transport),
        );
        *self
            .control_disconnect
            .lock()
            .expect("metrics mutex")
            .entry(key)
            .or_insert(0) += 1;
    }

    fn inc_recording_error(&self, operation: &str) {
        let label = recording_operation_label(operation);
        *self
            .recording_errors
            .lock()
            .expect("metrics mutex")
            .entry(label)
            .or_insert(0) += 1;
    }

    fn inc_chat_crypto_failure(&self, operation: &str) {
        let label = chat_crypto_operation_label(operation);
        *self
            .chat_crypto_failure
            .lock()
            .expect("metrics mutex")
            .entry(label)
            .or_insert(0) += 1;
    }

    fn inc_push_delivery(&self, result: &str) {
        let label = push_delivery_result_label(result);
        *self
            .push_deliveries
            .lock()
            .expect("metrics mutex")
            .entry(label)
            .or_insert(0) += 1;
    }

    fn add_file_reconcile(&self, action: &str, n: i64) {
        let label = file_reconcile_action_label(action);
        if n > 0 {
            let mut map = self.file_reconcile.lock().expect("metrics mutex");
            let entry = map.entry(label).or_insert(0);
            *entry = entry.saturating_add(n as u64);
        }
    }

    fn inc_ingress_shield(&self, event: &str) {
        let label = ingress_shield_event_label(event);
        *self
            .ingress_shield
            .lock()
            .expect("metrics mutex")
            .entry(label)
            .or_insert(0) += 1;
    }
}

/// Sink that discards every event, for tests and partial startups.
#[derive(Debug, Clone, Copy, Default)]
pub struct Noop;

impl Sink for Noop {
    fn inc_udp_packets(&self, _kind: &str) {}
    fn inc_udp_packets_dropped(&self) {}
    fn inc_udp_packets_rate_limited(&self) {}
    fn inc_tcp_connections(&self) {}
    fn inc_chat_message(&self, _scope: &str) {}
    fn inc_rtp_forwarded(&self, _media: &str, _n: i64) {}
    fn inc_file_transfer(&self, _direction: &str, _result: &str) {}
    fn inc_auth_failure(&self, _transport: &str, _reason: &str) {}
    fn inc_control_disconnect(&self, _transport: &str, _reason: &str) {}
    fn inc_recording_error(&self, _operation: &str) {}
    fn inc_chat_crypto_failure(&self, _operation: &str) {}
    fn inc_push_delivery(&self, _result: &str) {}
    fn add_file_reconcile(&self, _action: &str, _n: i64) {}
    fn inc_ingress_shield(&self, _event: &str) {}
}

fn scalar_gauge(name: &str, help: &str, value: f64) -> MetricFamily {
    MetricFamily {
        name: name.to_owned(),
        help: help.to_owned(),
        metric_type: MetricType::Gauge,
        metrics: vec![MetricSample {
            labels: Vec::new(),
            value: MetricValue::Gauge(value),
        }],
    }
}

fn scalar_counter(name: &str, help: &str, value: f64) -> MetricFamily {
    MetricFamily {
        name: name.to_owned(),
        help: help.to_owned(),
        metric_type: MetricType::Counter,
        metrics: vec![MetricSample {
            labels: Vec::new(),
            value: MetricValue::Counter(value),
        }],
    }
}

fn push_single_label_counter(
    families: &mut Vec<MetricFamily>,
    name: &str,
    help: &str,
    label_name: &str,
    store: &Mutex<BTreeMap<&'static str, u64>>,
) {
    let map = store.lock().expect("metrics mutex");
    if map.is_empty() {
        return;
    }
    let metrics = map
        .iter()
        .map(|(&label, &v)| MetricSample {
            labels: vec![(label_name.to_owned(), label.to_owned())],
            value: MetricValue::Counter(v as f64),
        })
        .collect();
    families.push(MetricFamily {
        name: name.to_owned(),
        help: help.to_owned(),
        metric_type: MetricType::Counter,
        metrics,
    });
}

fn sort_samples(samples: &mut [MetricSample]) {
    samples.sort_by(|a, b| a.labels.cmp(&b.labels));
}

pub fn udp_kind_label(value: &str) -> &'static str {
    match value {
        "ping" => "ping",
        "pong" => "pong",
        _ => "unknown",
    }
}

pub fn chat_scope_label(value: &str) -> &'static str {
    match value {
        "global" => "global",
        "channel" => "channel",
        "direct" => "direct",
        "rejected" => "rejected",
        _ => "unknown",
    }
}

pub fn media_label(value: &str) -> &'static str {
    match value {
        "audio" => "audio",
        "video" => "video",
        _ => "unknown",
    }
}

pub fn transfer_direction_label(value: &str) -> &'static str {
    match value {
        "upload" => "upload",
        "download" => "download",
        _ => "unknown",
    }
}

pub fn transfer_result_label(value: &str) -> &'static str {
    match value {
        "ok" => "ok",
        "error" => "error",
        _ => "unknown",
    }
}

pub fn auth_transport_label(value: &str) -> &'static str {
    match value {
        "tcp" => "tcp",
        "grpc" => "grpc",
        "query" => "query",
        "ssh" => "ssh",
        "ws" => "ws",
        _ => "unknown",
    }
}

pub fn auth_failure_reason_label(value: &str) -> &'static str {
    match value {
        "invalid_credentials" => "invalid_credentials",
        "server_password" => "server_password",
        "not_admin" => "not_admin",
        "locked_out" => "locked_out",
        "busy" => "busy",
        "banned" => "banned",
        "malformed_metadata" => "malformed_metadata",
        "full" => "full",
        "guest_limit" => "guest_limit",
        "guest_disabled" => "guest_disabled",
        "device_revoked" => "device_revoked",
        "integration_only" => "integration_only",
        _ => "unknown",
    }
}

pub fn control_transport_label(value: &str) -> &'static str {
    match value {
        "tcp" => "tcp",
        "ws" => "ws",
        "quic" => "quic",
        _ => "unknown",
    }
}

pub fn control_close_reason_label(value: &str) -> &'static str {
    for reason in CONTROL_CLOSE_REASONS {
        if reason.as_str() == value {
            return reason.as_str();
        }
    }
    "unknown"
}

pub fn recording_operation_label(value: &str) -> &'static str {
    match value {
        "start" => "start",
        "stop" => "stop",
        "unexpected_exit" => "unexpected_exit",
        _ => "unknown",
    }
}

pub fn chat_crypto_operation_label(value: &str) -> &'static str {
    match value {
        "ensure" => "ensure",
        "rotate" => "rotate",
        "seal_key" => "seal_key",
        "encrypt" => "encrypt",
        "decrypt" => "decrypt",
        _ => "unknown",
    }
}

pub fn readiness_component_label(value: &str) -> &'static str {
    match value {
        "postgres" => "postgres",
        "storage" => "storage",
        _ => "unknown",
    }
}

pub fn readiness_result_label(value: &str) -> &'static str {
    match value {
        "ok" => "ok",
        "error" => "error",
        _ => "unknown",
    }
}

pub fn file_reconcile_action_label(value: &str) -> &'static str {
    match value {
        "stale_partial" => "stale_partial",
        "orphan_blob" => "orphan_blob",
        "missing_blob" => "missing_blob",
        "row_removed" => "row_removed",
        "removal_failed" => "removal_failed",
        _ => "unknown",
    }
}

pub fn ingress_shield_event_label(value: &str) -> &'static str {
    match value {
        "raised" => "raised",
        "lowered" => "lowered",
        "challenged" => "challenged",
        "solved" => "solved",
        "failed" => "failed",
        "rejected" => "rejected",
        _ => "unknown",
    }
}

pub fn push_delivery_result_label(value: &str) -> &'static str {
    match value {
        "ok" => "ok",
        "retry" => "retry",
        "gone" => "gone",
        "failed" => "failed",
        _ => "unknown",
    }
}

fn non_negative(value: i64) -> f64 {
    if value < 0 { 0.0 } else { value as f64 }
}

fn non_negative_seconds(value: f64) -> f64 {
    if !value.is_finite() || value < 0.0 {
        0.0
    } else {
        value
    }
}
