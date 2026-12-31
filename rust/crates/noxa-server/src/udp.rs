//! UDP keepalive ping/pong listener (`udp.go`) and per-source-IP token-bucket
//! rate limiter (`udp_ratelimit.go`).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_auth::source_address_key;
use noxa_config::Config;
use noxa_gocompat_time::Time;
use noxa_metrics::{Noop as NoopMetrics, Sink as MetricsSink};
use noxa_netproto::{UDP_MSG_PING, UDP_MSG_PONG, parse_udp_header};
use noxa_traffic::Counter as TrafficCounter;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};

use crate::hub::system_time_to_go;

/// Receive buffer size for UDP datagrams (1500 bytes).
pub const UDP_MTU: usize = 1500;

/// Number of bounded UDP worker tasks draining inbound datagrams.
pub const UDP_WORKER_COUNT: usize = 8;

/// Capacity of the bounded inbound packet channel.
pub const UDP_INBOUND_CAP: usize = 1024;

/// How often idle IP rate-limit buckets are evicted.
pub const UDP_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// How long an IP rate-limit bucket may sit unused before eviction.
pub const UDP_BUCKET_IDLE_TTL: Duration = Duration::from_secs(120);

/// Hard cap on tracked source-IP buckets before falling back to the shared overflow bucket.
pub const MAX_IP_RATE_BUCKETS: usize = 8192;

// --- Per-IP Token-Bucket Rate Limiter (udp_ratelimit.go) ---

#[derive(Debug, Clone, Copy, Default)]
struct IpBucket {
    tokens: f64,
    last: Option<Time>,
    seen: Time,
}

#[derive(Debug, Default)]
struct RateLimiterInner {
    buckets: HashMap<String, IpBucket>,
    overflow: IpBucket,
}

/// Bounded per-source-IP token-bucket rate limiter matching Go's `ipRateLimiter`.
#[derive(Debug)]
pub struct IpRateLimiter {
    pps: f64,
    burst: f64,
    inner: Mutex<RateLimiterInner>,
}

impl IpRateLimiter {
    /// Constructs a limiter for `pps` packets/sec and `burst`, or `None` when
    /// `pps <= 0` (rate limiting disabled).
    #[must_use]
    pub fn new(pps: i64, burst: i64) -> Option<Self> {
        if pps <= 0 {
            return None;
        }
        let burst = if burst <= 0 { pps } else { burst };
        Some(Self {
            pps: pps as f64,
            burst: burst as f64,
            inner: Mutex::new(RateLimiterInner::default()),
        })
    }

    /// Reports whether one packet from `ip` is within budget at `now`.
    pub fn allow(&self, ip: &str, now: Time) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let using_overflow =
            !inner.buckets.contains_key(ip) && inner.buckets.len() >= MAX_IP_RATE_BUCKETS;
        let bucket = if using_overflow {
            let ov = &mut inner.overflow;
            if ov.last.is_none() {
                ov.tokens = self.burst;
                ov.last = Some(now);
            }
            ov
        } else {
            inner.buckets.entry(ip.to_owned()).or_insert(IpBucket {
                tokens: self.burst,
                last: Some(now),
                seen: now,
            })
        };
        bucket.seen = now;
        if let Some(last) = bucket.last {
            let elapsed_secs = (now.sub(last) as f64 / 1e9).max(0.0);
            bucket.tokens += elapsed_secs * self.pps;
            if bucket.tokens > self.burst {
                bucket.tokens = self.burst;
            }
        }
        bucket.last = Some(now);
        if bucket.tokens < 1.0 {
            return false;
        }
        bucket.tokens -= 1.0;
        true
    }

    /// Evicts buckets idle longer than [`UDP_BUCKET_IDLE_TTL`].
    pub fn sweep(&self, now: Time) {
        let ttl_nanos = UDP_BUCKET_IDLE_TTL.as_nanos() as i64;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.buckets.retain(|_, b| now.sub(b.seen) <= ttl_nanos);
    }

    /// Number of tracked IP buckets (excludes the shared overflow bucket).
    #[must_use]
    pub fn bucket_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .buckets
            .len()
    }
}

// --- UDP Keepalive Server (udp.go) ---

/// Point-in-time snapshot of [`UdpServer`] counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UdpStats {
    pub packets_received: u64,
    pub packets_dropped: u64,
    pub packets_processed: u64,
    pub packets_rate_limited: u64,
}

struct UdpPacket {
    remote: SocketAddr,
    payload: Vec<u8>,
}

/// Async UDP ping/pong probe listener with per-IP rate limiting, bounded
/// worker queue, and traffic metering (`UDPServer` in `udp.go`).
pub struct UdpServer {
    cfg: Config,
    traffic: Mutex<Option<Arc<TrafficCounter>>>,
    metrics: Mutex<Option<Arc<dyn MetricsSink>>>,
    rate_limiter: Option<Arc<IpRateLimiter>>,
    local_addr: Mutex<Option<SocketAddr>>,
    stop_tx: watch::Sender<bool>,
    started_tx: watch::Sender<bool>,
    inbound_depth: AtomicU64,
    packets_received: AtomicU64,
    packets_dropped: AtomicU64,
    packets_processed: AtomicU64,
    packets_rate_limited: AtomicU64,
    malformed_log_at: AtomicI64,
}

impl UdpServer {
    /// Constructs a new `UdpServer`. Binding happens lazily in [`Self::start`].
    #[must_use]
    pub fn new(cfg: Config) -> Arc<Self> {
        let rate_limiter =
            IpRateLimiter::new(cfg.udp_rate_limit_pps, cfg.udp_rate_burst).map(Arc::new);
        let (stop_tx, _) = watch::channel(false);
        let (started_tx, _) = watch::channel(false);
        Arc::new(Self {
            cfg,
            traffic: Mutex::new(None),
            metrics: Mutex::new(None),
            rate_limiter,
            local_addr: Mutex::new(None),
            stop_tx,
            started_tx,
            inbound_depth: AtomicU64::new(0),
            packets_received: AtomicU64::new(0),
            packets_dropped: AtomicU64::new(0),
            packets_processed: AtomicU64::new(0),
            packets_rate_limited: AtomicU64::new(0),
            malformed_log_at: AtomicI64::new(0),
        })
    }

    /// Installs a traffic counter before [`Self::start`].
    pub fn set_traffic_counter(&self, counter: Option<Arc<TrafficCounter>>) {
        *self.traffic.lock().unwrap_or_else(|e| e.into_inner()) = counter;
    }

    /// Installs a metrics sink before [`Self::start`].
    pub fn set_metrics(&self, sink: Option<Arc<dyn MetricsSink>>) {
        *self.metrics.lock().unwrap_or_else(|e| e.into_inner()) = sink;
    }

    /// Returns the bound local socket address once started.
    #[must_use]
    pub fn local_addr(&self) -> Option<SocketAddr> {
        *self.local_addr.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits until the UDP socket is bound (or shutdown is triggered).
    pub async fn wait_started(&self) {
        let mut started_rx = self.started_tx.subscribe();
        let mut stop_rx = self.stop_tx.subscribe();
        tokio::select! {
            _ = started_rx.wait_for(|&s| s) => {}
            _ = stop_rx.wait_for(|&s| s) => {}
        }
    }

    /// Signals the UDP server to shut down. Idempotent.
    pub fn shutdown(&self) {
        let _ = self.stop_tx.send_replace(true);
    }

    fn is_stopped(&self) -> bool {
        *self.stop_tx.borrow()
    }

    /// Returns a snapshot of UDP server counters.
    #[must_use]
    pub fn stats(&self) -> UdpStats {
        UdpStats {
            packets_received: self.packets_received.load(Ordering::Relaxed),
            packets_dropped: self.packets_dropped.load(Ordering::Relaxed),
            packets_processed: self.packets_processed.load(Ordering::Relaxed),
            packets_rate_limited: self.packets_rate_limited.load(Ordering::Relaxed),
        }
    }

    /// Returns the current bounded inbound queue depth.
    #[must_use]
    pub fn inbound_queue_depth(&self) -> usize {
        self.inbound_depth.load(Ordering::Relaxed) as usize
    }

    fn metric(&self) -> Arc<dyn MetricsSink> {
        self.metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| Arc::new(NoopMetrics))
    }

    fn traffic_in(&self, n: usize) {
        if let Some(counter) = self
            .traffic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            counter.record_in(n as i64);
        }
    }

    fn traffic_out(&self, n: usize) {
        if let Some(counter) = self
            .traffic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            counter.record_out(n as i64);
        }
    }

    fn allow_malformed_log(&self, now_nanos: i64) -> bool {
        let prev = self.malformed_log_at.load(Ordering::Relaxed);
        let five_secs = 5_000_000_000i64;
        (prev == 0 || now_nanos.saturating_sub(prev) >= five_secs)
            && self
                .malformed_log_at
                .compare_exchange(prev, now_nanos, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
    }

    /// Binds the UDP socket, spawns the bounded worker pool and idle bucket
    /// sweeper, and runs until [`Self::shutdown`] is called.
    pub async fn start(self: &Arc<Self>) -> Result<(), std::io::Error> {
        let socket = match noxa_traffic::listen::bind_udp(&self.cfg.udp_addr)
            .await
            .and_then(UdpSocket::from_std)
        {
            Ok(s) => Arc::new(s),
            Err(err) => {
                let _ = self.stop_tx.send_replace(true);
                return Err(err);
            }
        };
        if self.is_stopped() {
            return Ok(());
        }
        let bound = match socket.local_addr() {
            Ok(addr) => addr,
            Err(err) => {
                let _ = self.stop_tx.send_replace(true);
                return Err(err);
            }
        };
        *self.local_addr.lock().unwrap_or_else(|e| e.into_inner()) = Some(bound);
        let _ = self.started_tx.send_replace(true);
        tracing::info!(addr = %bound, "UDP probe listener started");

        // Optional idle-bucket sweeper task.
        let sweeper = self.rate_limiter.as_ref().map(|limiter| {
            let limiter = Arc::clone(limiter);
            let mut stop_rx = self.stop_tx.subscribe();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(UDP_SWEEP_INTERVAL);
                ticker.tick().await;
                loop {
                    tokio::select! {
                        _ = stop_rx.wait_for(|&s| s) => break,
                        _ = ticker.tick() => {}
                    }
                    if *stop_rx.borrow() {
                        break;
                    }
                    limiter.sweep(system_time_to_go(SystemTime::now()));
                }
            })
        });

        let (tx, rx) = mpsc::channel::<UdpPacket>(UDP_INBOUND_CAP);
        let rx = Arc::new(tokio::sync::Mutex::new(rx));

        let mut workers = Vec::with_capacity(UDP_WORKER_COUNT);
        for _ in 0..UDP_WORKER_COUNT {
            let rx = Arc::clone(&rx);
            let socket = Arc::clone(&socket);
            let server = Arc::clone(self);
            workers.push(tokio::spawn(async move {
                loop {
                    let pkt = {
                        let mut guard = rx.lock().await;
                        guard.recv().await
                    };
                    let Some(pkt) = pkt else {
                        break;
                    };
                    server.inbound_depth.fetch_sub(1, Ordering::Relaxed);
                    server.dispatch(&socket, pkt).await;
                    server.packets_processed.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }

        let mut buf = vec![0u8; UDP_MTU];
        let mut stop_rx = self.stop_tx.subscribe();
        loop {
            if *stop_rx.borrow() {
                break;
            }
            let recv = tokio::select! {
                _ = stop_rx.wait_for(|&s| s) => break,
                res = socket.recv_from(&mut buf) => res,
            };
            let (n, remote) = match recv {
                Ok(pair) => pair,
                Err(err) => {
                    if self.is_stopped() {
                        break;
                    }
                    tracing::warn!(error = %err, "udp read error");
                    continue;
                }
            };
            self.traffic_in(n);
            if let Some(limiter) = self.rate_limiter.as_ref() {
                let ip_key = source_address_key(&remote.ip().to_string());
                if !limiter.allow(&ip_key, system_time_to_go(SystemTime::now())) {
                    self.packets_rate_limited.fetch_add(1, Ordering::Relaxed);
                    let m = self.metric();
                    m.inc_udp_packets_dropped();
                    m.inc_udp_packets_rate_limited();
                    continue;
                }
            }
            self.packets_received.fetch_add(1, Ordering::Relaxed);
            let pkt = UdpPacket {
                remote,
                payload: buf[..n].to_vec(),
            };
            self.inbound_depth.fetch_add(1, Ordering::Relaxed);
            match tx.try_send(pkt) {
                Ok(()) => {}
                Err(_) => {
                    self.inbound_depth.fetch_sub(1, Ordering::Relaxed);
                    self.packets_dropped.fetch_add(1, Ordering::Relaxed);
                    self.metric().inc_udp_packets_dropped();
                    tracing::debug!(remote = %remote, "udp inbound queue full, dropping packet");
                }
            }
        }

        drop(tx);
        for worker in workers {
            let _ = worker.await;
        }
        if let Some(handle) = sweeper {
            handle.abort();
        }
        let st = self.stats();
        tracing::info!(
            received = st.packets_received,
            dropped = st.packets_dropped,
            processed = st.packets_processed,
            rate_limited = st.packets_rate_limited,
            "UDP probe listener stopped"
        );
        Ok(())
    }

    async fn dispatch(&self, socket: &UdpSocket, pkt: UdpPacket) {
        let now_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_nanos() as i64;
        let (msg_type, _payload) = match parse_udp_header(&pkt.payload) {
            Ok(parsed) => parsed,
            Err(err) => {
                self.packets_dropped.fetch_add(1, Ordering::Relaxed);
                self.metric().inc_udp_packets_dropped();
                if self.allow_malformed_log(now_nanos) {
                    tracing::warn!(remote = %pkt.remote, error = %err, "udp malformed packet");
                }
                return;
            }
        };
        match msg_type {
            UDP_MSG_PING => {
                self.metric().inc_udp_packets("ping");
                match socket.send_to(&[UDP_MSG_PONG], pkt.remote).await {
                    Ok(n) => self.traffic_out(n),
                    Err(err) => {
                        if !self.is_stopped() {
                            tracing::warn!(remote = %pkt.remote, error = %err, "udp pong write error");
                        }
                    }
                }
            }
            UDP_MSG_PONG => {
                self.metric().inc_udp_packets("pong");
                tracing::debug!(remote = %pkt.remote, "udp pong received");
            }
            other => {
                self.packets_dropped.fetch_add(1, Ordering::Relaxed);
                self.metric().inc_udp_packets_dropped();
                if self.allow_malformed_log(now_nanos) {
                    tracing::warn!(remote = %pkt.remote, msg_type = other, "udp unknown message type");
                }
            }
        }
    }
}
