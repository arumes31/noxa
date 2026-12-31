//! Managed TURN session registry, credential leases, per-session/account
//! allocation quotas, revocation barrier, NAT-hairpin local relay bypass, and
//! token-bucket bandwidth shaping (port of `internal/turn/managed.go`).

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use noxa_traffic::Counter;
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::sync::watch;

use crate::error::Error;
use crate::turn::generate_auth_key;

/// Credential lease lifetime (1 hour).
pub const CREDENTIAL_LIFETIME: Duration = Duration::from_secs(3600);

/// Authority authorization lease window (15 seconds).
pub const AUTHORIZATION_LEASE: Duration = Duration::from_secs(15);

/// Maximum simultaneous allocations per session.
const MAX_ALLOCS_PER_SESSION: usize = 16;

/// Maximum simultaneous allocations per account.
const MAX_ALLOCS_PER_ACCOUNT: usize = 64;

/// Maximum uncontacted probe peers rate (64 KiB/s).
const PROBE_BYTES_PER_SECOND: usize = 64 * 1024;

/// Maximum tracked contacted peer IPs per relay socket.
const MAX_CONTACTED_IPS: usize = 1024;

/// Opaque TURN credential lease issued for a single session generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub username: String,
    #[serde(rename = "credential")]
    pub password: String,
    pub generation: u64,
    pub issued_at: i64,
    pub refresh_at: i64,
    pub expires_at: i64,
}

/// Windows reports an unreachable receiver of an earlier datagram on the next
/// receive. That concerns one far side, never the whole socket.
pub(crate) fn is_icmp_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
    )
}

/// Destination allowlist predicate (SSRF protection).
pub type DestinationCheck = Arc<dyn Fn(SocketAddr) -> bool + Send + Sync>;

/// Clock callback for deterministic testing.
type ClockFn = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// Token bucket matching `golang.org/x/time/rate.Limiter` semantics for
/// `AllowN(now, n)` with continuous token refill.
#[derive(Debug)]
pub(crate) struct TokenBucket {
    rate_per_sec: f64,
    burst: f64,
    tokens: f64,
    last: Option<SystemTime>,
}

impl TokenBucket {
    fn new(bytes_per_second: usize, burst: usize) -> Self {
        let burst_f = burst as f64;
        Self {
            rate_per_sec: bytes_per_second as f64,
            burst: burst_f,
            tokens: burst_f,
            last: None,
        }
    }

    fn allow_n(&mut self, now: SystemTime, n: usize) -> bool {
        let cost = n as f64;
        if cost > self.burst {
            return false;
        }
        if let Some(prev) = self.last
            && let Ok(elapsed) = now.duration_since(prev)
        {
            self.tokens = (self.tokens + elapsed.as_secs_f64() * self.rate_per_sec).min(self.burst);
        }
        self.last = Some(now);
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }
}

struct Grant {
    lease: Lease,
    key: [u8; 16],
    session: String,
    expires: SystemTime,
    sockets: HashSet<u64>,
}

struct RelaySession {
    account: String,
    blocked: bool,
    valid_until: Option<SystemTime>,
    generation: u64,
    current: String,
    allocs: usize,
    in_limiter: Arc<Mutex<TokenBucket>>,
    out_limiter: Arc<Mutex<TokenBucket>>,
}

struct SocketHandle {
    grant_username: String,
    session_id: String,
    account: String,
    endpoint: SocketAddr,
    local_endpoint: SocketAddr,
    closed: bool,
    close_tx: watch::Sender<bool>,
}

struct ManagerState {
    closed: bool,
    sessions: HashMap<String, RelaySession>,
    account_allocs: HashMap<String, usize>,
    grants: HashMap<String, Grant>,
    sockets: HashMap<u64, SocketHandle>,
    endpoints: HashMap<SocketAddr, u64>,
    local_endpoints: HashMap<SocketAddr, u64>,
    total_allocations: usize,
}

/// Coordinates TURN session registration, authorization leases, credential
/// issuance/rotation, revocation, and relay allocation lifetimes.
pub struct Manager {
    realm: String,
    max_allocations: usize,
    bytes_per_second: usize,
    now: ClockFn,
    high_water: Mutex<Option<SystemTime>>,
    next_socket_id: AtomicU64,
    state: RwLock<ManagerState>,
}

fn default_monotonic_clock() -> ClockFn {
    let base_wall = SystemTime::now();
    let base_instant = Instant::now();
    Arc::new(move || base_wall + base_instant.elapsed())
}

impl Manager {
    /// Creates a new TURN manager using a monotonically anchored system clock.
    #[must_use]
    pub fn new(
        realm: impl Into<String>,
        max_allocations: usize,
        bytes_per_second: usize,
    ) -> Arc<Self> {
        Self::with_clock(
            realm,
            max_allocations,
            bytes_per_second,
            default_monotonic_clock(),
        )
    }

    /// Creates a new TURN manager with an injected clock (for tests).
    #[must_use]
    pub fn with_clock(
        realm: impl Into<String>,
        max_allocations: usize,
        bytes_per_second: usize,
        now: ClockFn,
    ) -> Arc<Self> {
        Arc::new(Self {
            realm: realm.into(),
            max_allocations,
            bytes_per_second,
            now,
            high_water: Mutex::new(None),
            next_socket_id: AtomicU64::new(1),
            state: RwLock::new(ManagerState {
                closed: false,
                sessions: HashMap::new(),
                account_allocs: HashMap::new(),
                grants: HashMap::new(),
                sockets: HashMap::new(),
                endpoints: HashMap::new(),
                local_endpoints: HashMap::new(),
                total_allocations: 0,
            }),
        })
    }

    fn current_time(&self) -> SystemTime {
        let sample = (self.now)();
        let mut hw = self.high_water.lock().unwrap_or_else(|e| e.into_inner());
        let clamped = match *hw {
            Some(prev) if sample < prev => prev,
            _ => sample,
        };
        *hw = Some(clamped);
        clamped
    }

    #[must_use]
    pub fn realm(&self) -> &str {
        &self.realm
    }

    /// Registers a session belonging to `account`.
    pub fn register(&self, session: &str, account: &str) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        if st.closed || st.sessions.contains_key(session) {
            return;
        }
        let burst = self.bytes_per_second.max(65536);
        st.sessions.insert(
            session.to_owned(),
            RelaySession {
                account: account.to_owned(),
                blocked: false,
                valid_until: None,
                generation: 0,
                current: String::new(),
                allocs: 0,
                in_limiter: Arc::new(Mutex::new(TokenBucket::new(self.bytes_per_second, burst))),
                out_limiter: Arc::new(Mutex::new(TokenBucket::new(self.bytes_per_second, burst))),
            },
        );
    }

    /// Authorizes or revokes `session` under the policy lease. Blocked
    /// sessions can never regain access through renewal.
    pub fn authorize(&self, session: &str, allowed: bool) {
        let to_close = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            let now = self.current_time();
            if let Some(s) = st.sessions.get_mut(session) {
                if allowed && !s.blocked {
                    s.valid_until = Some(now + AUTHORIZATION_LEASE);
                    Vec::new()
                } else {
                    s.valid_until = None;
                    close_session_locked(&mut st, session)
                }
            } else {
                Vec::new()
            }
        };
        signal_close_all(to_close);
    }

    /// Issues (or returns the still-fresh) credential lease for `session`.
    pub fn issue(&self, session: &str) -> Result<Lease, Error> {
        let mut to_close = Vec::new();
        let res = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            let now = self.current_time();
            let Some(s) = st.sessions.get(session) else {
                return Err(Error::Denied);
            };
            if st.closed || s.blocked || !s.valid_until.is_some_and(|until| now < until) {
                return Err(Error::Denied);
            }
            let now_ms = system_time_millis(now);
            if let Some(old) = st.grants.get(&s.current)
                && now_ms < old.lease.refresh_at
            {
                return Ok(old.lease.clone());
            }

            // Prune expired generations for this session; cap at 2 live generations.
            let expired_ids: Vec<String> = st
                .grants
                .iter()
                .filter(|(_, g)| g.session == session && now >= g.expires)
                .map(|(id, _)| id.clone())
                .collect();
            for id in expired_ids {
                to_close.extend(close_grant_locked(&mut st, &id));
            }
            let live_count = st.grants.values().filter(|g| g.session == session).count();
            if live_count >= 2 {
                Err(Error::Denied)
            } else {
                let username = random_credential()?;
                let password = random_credential()?;
                let mut jitter = [0u8; 1];
                getrandom::fill(&mut jitter)
                    .map_err(|e| Error::invalid(format!("entropy failed: {e}")))?;

                let s_mut = st.sessions.get_mut(session).expect("session checked above");
                s_mut.generation += 1;
                let expires = now + CREDENTIAL_LIFETIME;
                let refresh_at = now + Duration::from_secs(50 * 60 + u64::from(jitter[0]));
                let lease = Lease {
                    username: username.clone(),
                    password: password.clone(),
                    generation: s_mut.generation,
                    issued_at: now_ms,
                    refresh_at: system_time_millis(refresh_at),
                    expires_at: system_time_millis(expires),
                };
                let key = generate_auth_key(&username, &self.realm, &password);
                s_mut.current = username.clone();
                st.grants.insert(
                    username,
                    Grant {
                        lease: lease.clone(),
                        key,
                        session: session.to_owned(),
                        expires,
                        sockets: HashSet::new(),
                    },
                );
                Ok(lease)
            }
        };
        signal_close_all(to_close);
        res
    }

    /// Looks up the long-term RFC 5389 auth key for `(username, realm)`.
    #[must_use]
    pub fn authenticate(&self, username: &str, realm: &str) -> Option<(String, [u8; 16])> {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let g = st.grants.get(username)?;
        if realm != self.realm || !self.valid_locked(&st, g) {
            return None;
        }
        Some((username.to_owned(), g.key))
    }

    /// Permanently blocks `session` and immediately tears down all its grants
    /// and relay sockets.
    pub fn revoke(&self, session: &str) -> bool {
        let (changed, to_close) = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            let changed = if let Some(s) = st.sessions.get_mut(session) {
                let was_unblocked = !s.blocked;
                s.blocked = true;
                s.valid_until = None;
                was_unblocked
            } else {
                false
            };
            let to_close = close_session_locked(&mut st, session);
            (changed, to_close)
        };
        signal_close_all(to_close);
        changed
    }

    /// Removes a disconnected session and tears down its allocations.
    pub fn remove(&self, session: &str) {
        let to_close = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            let to_close = close_session_locked(&mut st, session);
            st.sessions.remove(session);
            to_close
        };
        signal_close_all(to_close);
    }

    /// Closes any expired or unauthorized grants and their relay sockets.
    pub fn sweep(&self) {
        let to_close = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            let stale: Vec<String> = st
                .grants
                .iter()
                .filter(|(_, g)| !self.valid_locked(&st, g))
                .map(|(id, _)| id.clone())
                .collect();
            let mut to_close = Vec::new();
            for id in stale {
                to_close.extend(close_grant_locked(&mut st, &id));
            }
            to_close
        };
        signal_close_all(to_close);
    }

    /// Closes the manager and every live relay socket.
    pub fn close(&self) {
        let to_close = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
            let all_grants: Vec<String> = st.grants.keys().cloned().collect();
            let mut to_close = Vec::new();
            for id in all_grants {
                to_close.extend(close_grant_locked(&mut st, &id));
            }
            st.sessions.clear();
            st.account_allocs.clear();
            to_close
        };
        signal_close_all(to_close);
    }

    /// Test helper: overrides `refresh_at` of an active grant.
    #[doc(hidden)]
    pub fn set_grant_refresh_at_for_test(&self, username: &str, refresh_at_ms: i64) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(g) = st.grants.get_mut(username) {
            g.lease.refresh_at = refresh_at_ms;
        }
    }

    /// Test helper: overrides `expires` of an active grant.
    #[doc(hidden)]
    pub fn set_grant_expires_for_test(&self, username: &str, expires: SystemTime) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(g) = st.grants.get_mut(username) {
            g.expires = expires;
        }
    }

    fn valid_locked(&self, st: &ManagerState, g: &Grant) -> bool {
        if st.closed {
            return false;
        }
        let Some(s) = st.sessions.get(&g.session) else {
            return false;
        };
        let now = self.current_time();
        !s.blocked && s.valid_until.is_some_and(|until| now < until) && now < g.expires
    }

    fn detach_socket_by_id(&self, socket_id: u64) {
        let close_tx = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            detach_socket_locked(&mut st, socket_id)
        };
        if let Some(tx) = close_tx {
            let _ = tx.send(true);
        }
    }
}

fn close_session_locked(st: &mut ManagerState, session: &str) -> Vec<watch::Sender<bool>> {
    let grant_ids: Vec<String> = st
        .grants
        .iter()
        .filter(|(_, g)| g.session == session)
        .map(|(id, _)| id.clone())
        .collect();
    let mut to_close = Vec::new();
    for id in grant_ids {
        to_close.extend(close_grant_locked(st, &id));
    }
    to_close
}

fn close_grant_locked(st: &mut ManagerState, username: &str) -> Vec<watch::Sender<bool>> {
    let Some(g) = st.grants.remove(username) else {
        return Vec::new();
    };
    let mut to_close = Vec::new();
    for socket_id in g.sockets {
        if let Some(tx) = detach_socket_locked(st, socket_id) {
            to_close.push(tx);
        }
    }
    to_close
}

fn detach_socket_locked(st: &mut ManagerState, socket_id: u64) -> Option<watch::Sender<bool>> {
    let handle = st.sockets.remove(&socket_id)?;
    if handle.closed {
        return None;
    }
    if let Some(g) = st.grants.get_mut(&handle.grant_username) {
        g.sockets.remove(&socket_id);
    }
    if st.endpoints.get(&handle.endpoint) == Some(&socket_id) {
        st.endpoints.remove(&handle.endpoint);
    }
    if st.local_endpoints.get(&handle.local_endpoint) == Some(&socket_id) {
        st.local_endpoints.remove(&handle.local_endpoint);
    }
    if let Some(sess) = st.sessions.get_mut(&handle.session_id) {
        sess.allocs = sess.allocs.saturating_sub(1);
    }
    if let Some(count) = st.account_allocs.get_mut(&handle.account) {
        if *count <= 1 {
            st.account_allocs.remove(&handle.account);
        } else {
            *count -= 1;
        }
    }
    st.total_allocations = st.total_allocations.saturating_sub(1);
    Some(handle.close_tx)
}

fn signal_close_all(txs: Vec<watch::Sender<bool>>) {
    for tx in txs {
        let _ = tx.send(true);
    }
}

fn random_credential() -> Result<String, Error> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| Error::invalid(format!("entropy failed: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn system_time_millis(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(e) => -(i64::try_from(e.duration().as_millis()).unwrap_or(i64::MAX)),
    }
}

/// Port-range allocation settings for [`Generator`].
#[derive(Debug, Clone)]
pub struct PortRangeConfig {
    pub relay_address: IpAddr,
    pub bind_address: IpAddr,
    pub min_port: u16,
    pub max_port: u16,
}

struct ReservationGuard {
    manager: Arc<Manager>,
    session_id: String,
    account: String,
    armed: bool,
}

impl ReservationGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut st = self
            .manager
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = st.sessions.get_mut(&self.session_id) {
            sess.allocs = sess.allocs.saturating_sub(1);
        }
        if let Some(count) = st.account_allocs.get_mut(&self.account) {
            if *count <= 1 {
                st.account_allocs.remove(&self.account);
            } else {
                *count -= 1;
            }
        }
        st.total_allocations = st.total_allocations.saturating_sub(1);
    }
}

/// Allocates UDP relay sockets constrained to an explicit port range and
/// destination SSRF policy.
pub struct Generator {
    pub traffic: Option<Arc<Counter>>,
    pub manager: Arc<Manager>,
    pub port_range: PortRangeConfig,
    pub allowed_peer: DestinationCheck,
}

impl Generator {
    /// Validates port range bounds (rejecting `min > max`, `min == 0`, or `max == 65535`).
    pub fn validate(&self) -> Result<(), Error> {
        if self.port_range.min_port == 0
            || self.port_range.min_port > self.port_range.max_port
            || self.port_range.max_port == 65535
        {
            return Err(Error::Denied);
        }
        Ok(())
    }

    /// Whether relayed addresses are IPv6; one server hands out one family.
    pub(crate) fn relays_ipv6(&self) -> bool {
        unmap_ip(self.port_range.relay_address).is_ipv6()
    }

    /// Allocates a UDP relay socket for `user_id` in `realm` (optionally
    /// requesting a specific port within `[min_port, max_port]`).
    pub async fn allocate_udp(
        &self,
        user_id: &str,
        realm: &str,
        requested_port: u16,
    ) -> Result<(Arc<RelaySocket>, SocketAddr), Error> {
        self.validate()?;
        let (session_id, account, in_limiter, out_limiter) = {
            let mut st = self
                .manager
                .state
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let Some(gr) = st.grants.get(user_id) else {
                return Err(Error::Denied);
            };
            if !self.manager.valid_locked(&st, gr)
                || realm != self.manager.realm
                || (requested_port != 0
                    && (requested_port < self.port_range.min_port
                        || requested_port > self.port_range.max_port))
            {
                return Err(Error::Denied);
            }
            let session_id = gr.session.clone();
            let Some(sess) = st.sessions.get(&session_id) else {
                return Err(Error::Denied);
            };
            let account = sess.account.clone();
            let acct_allocs = st.account_allocs.get(&account).copied().unwrap_or(0);
            if sess.allocs >= MAX_ALLOCS_PER_SESSION
                || acct_allocs >= MAX_ALLOCS_PER_ACCOUNT
                || st.total_allocations >= self.manager.max_allocations
            {
                return Err(Error::Denied);
            }
            let in_lim = Arc::clone(&sess.in_limiter);
            let out_lim = Arc::clone(&sess.out_limiter);
            let sess_mut = st.sessions.get_mut(&session_id).expect("checked");
            sess_mut.allocs += 1;
            *st.account_allocs.entry(account.clone()).or_insert(0) += 1;
            st.total_allocations += 1;
            (session_id, account, in_lim, out_lim)
        };

        let mut reservation = ReservationGuard {
            manager: Arc::clone(&self.manager),
            session_id: session_id.clone(),
            account: account.clone(),
            armed: true,
        };

        let udp = self.bind_in_range(requested_port).await?;
        let bound_local = udp.local_addr()?;
        let advertised =
            SocketAddr::new(unmap_ip(self.port_range.relay_address), bound_local.port());
        let local_ip = match unmap_ip(self.port_range.bind_address) {
            IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
            ip => ip,
        };
        let local_endpoint = SocketAddr::new(local_ip, bound_local.port());

        let socket_id = self.manager.next_socket_id.fetch_add(1, Ordering::Relaxed);
        let (close_tx, close_rx) = watch::channel(false);

        {
            let mut st = self
                .manager
                .state
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let still_valid =
                st.grants.get(user_id).is_some_and(|gr| {
                    gr.session == session_id && self.manager.valid_locked(&st, gr)
                }) && st.sessions.contains_key(&session_id);
            if !still_valid {
                return Err(Error::Denied);
            }
            st.endpoints.insert(advertised, socket_id);
            st.local_endpoints.insert(local_endpoint, socket_id);
            st.grants
                .get_mut(user_id)
                .expect("checked")
                .sockets
                .insert(socket_id);
            st.sockets.insert(
                socket_id,
                SocketHandle {
                    grant_username: user_id.to_owned(),
                    session_id,
                    account,
                    endpoint: advertised,
                    local_endpoint,
                    closed: false,
                    close_tx,
                },
            );
            reservation.disarm();
        }

        let relay_socket = Arc::new(RelaySocket {
            id: socket_id,
            udp,
            traffic: self.traffic.clone(),
            manager: Arc::clone(&self.manager),
            grant_username: user_id.to_owned(),
            allowed: Arc::clone(&self.allowed_peer),
            endpoint: advertised,
            local_endpoint,
            in_limiter,
            out_limiter,
            probe_in: Mutex::new(TokenBucket::new(
                PROBE_BYTES_PER_SECOND,
                PROBE_BYTES_PER_SECOND,
            )),
            contacted: RwLock::new(HashSet::new()),
            close_rx,
            closed: AtomicBool::new(false),
        });

        Ok((relay_socket, advertised))
    }

    async fn bind_in_range(&self, requested_port: u16) -> io::Result<UdpSocket> {
        let bind_ip = self.port_range.bind_address;
        if requested_port != 0 {
            return UdpSocket::bind(SocketAddr::new(bind_ip, requested_port)).await;
        }
        let span = usize::from(self.port_range.max_port - self.port_range.min_port) + 1;
        let mut seed = [0u8; 2];
        getrandom::fill(&mut seed).map_err(|e| io::Error::other(format!("entropy failed: {e}")))?;
        let start = usize::from(u16::from_be_bytes(seed)) % span;
        for offset in 0..span {
            let port = self.port_range.min_port + ((start + offset) % span) as u16;
            if let Ok(sock) = UdpSocket::bind(SocketAddr::new(bind_ip, port)).await {
                return Ok(sock);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "no free relay ports in configured range",
        ))
    }
}

/// Metered, rate-limited, revocation-enforced UDP relay socket.
pub struct RelaySocket {
    id: u64,
    udp: UdpSocket,
    traffic: Option<Arc<Counter>>,
    manager: Arc<Manager>,
    grant_username: String,
    allowed: DestinationCheck,
    endpoint: SocketAddr,
    local_endpoint: SocketAddr,
    in_limiter: Arc<Mutex<TokenBucket>>,
    out_limiter: Arc<Mutex<TokenBucket>>,
    probe_in: Mutex<TokenBucket>,
    contacted: RwLock<HashSet<IpAddr>>,
    close_rx: watch::Receiver<bool>,
    closed: AtomicBool,
}

impl RelaySocket {
    /// Advertised relay address returned to the TURN client.
    #[must_use]
    pub const fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }

    /// Bound local socket address used for same-process hairpin bypass.
    #[must_use]
    pub const fn local_endpoint(&self) -> SocketAddr {
        self.local_endpoint
    }

    /// Reports whether this relay socket has been closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Reports whether `peer` is allowed by either the destination policy or
    /// as another active, unrevoked allocation on this manager.
    #[must_use]
    pub fn peer_allowed(&self, peer: SocketAddr) -> bool {
        let st = self.manager.state.read().unwrap_or_else(|e| e.into_inner());
        let valid = !self.closed.load(Ordering::Acquire)
            && st
                .grants
                .get(&self.grant_username)
                .is_some_and(|g| self.manager.valid_locked(&st, g));
        valid && self.allowed_locked(&st, peer)
    }

    /// Reads the next authorized inbound datagram from a permitted peer,
    /// translating same-process local hairpin addresses back to their
    /// advertised endpoint and enforcing revocation and rate limits.
    pub async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let mut close_rx = self.close_rx.clone();
        loop {
            if self.closed.load(Ordering::Acquire) || *close_rx.borrow() {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "relay closed"));
            }
            let (n, raw_addr) = tokio::select! {
                biased;
                _ = wait_closed(&mut close_rx) => {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "relay closed"));
                }
                res = self.udp.recv_from(buf) => match res {
                    Err(e) if is_icmp_error(&e) => continue,
                    other => other?,
                },
            };
            if let Some(counter) = &self.traffic
                && let Ok(bytes) = i64::try_from(n)
            {
                counter.record_in(bytes);
            }

            let (valid, addr, peer_allowed, now) = {
                let st = self.manager.state.read().unwrap_or_else(|e| e.into_inner());
                let valid = !self.closed.load(Ordering::Acquire)
                    && st.sockets.contains_key(&self.id)
                    && st
                        .grants
                        .get(&self.grant_username)
                        .is_some_and(|g| self.manager.valid_locked(&st, g));
                let mut addr = normalize_addr(raw_addr);
                if let Some(&src_id) = st.local_endpoints.get(&addr)
                    && let Some(src_handle) = st.sockets.get(&src_id)
                    && !src_handle.closed
                    && st
                        .grants
                        .get(&src_handle.grant_username)
                        .is_some_and(|g| self.manager.valid_locked(&st, g))
                {
                    addr = src_handle.endpoint;
                }
                let allowed = valid && self.allowed_locked(&st, addr);
                let now = self.manager.current_time();
                (valid, addr, allowed, now)
            };

            if !valid {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "relay closed"));
            }
            if !peer_allowed {
                continue;
            }
            let is_contacted = self
                .contacted
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&unmap_ip(addr.ip()));
            let admitted = if is_contacted {
                self.in_limiter
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .allow_n(now, n)
            } else {
                self.probe_in
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .allow_n(now, n)
            };
            if admitted {
                return Ok((n, addr));
            }
        }
    }

    /// Sends an authorized outbound datagram to `addr`, translating
    /// same-process peer relay endpoints to their local endpoint to bypass
    /// NAT hairpinning.
    pub async fn send_to(&self, payload: &[u8], addr: SocketAddr) -> Result<usize, Error> {
        let addr = normalize_addr(addr);
        let routed = self.route_write(payload.len(), addr)?;
        {
            let mut contacted = self.contacted.write().unwrap_or_else(|e| e.into_inner());
            if contacted.len() < MAX_CONTACTED_IPS {
                contacted.insert(unmap_ip(addr.ip()));
            }
        }
        let sent = tokio::time::timeout(
            Duration::from_millis(100),
            self.udp.send_to(payload, routed),
        )
        .await
        .map_err(|_| {
            Error::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "relay write timeout",
            ))
        })?
        .map_err(Error::Io)?;
        if let Some(counter) = &self.traffic
            && let Ok(bytes) = i64::try_from(sent)
        {
            counter.record_out(bytes);
        }
        Ok(sent)
    }

    fn route_write(&self, len: usize, addr: SocketAddr) -> Result<SocketAddr, Error> {
        let st = self.manager.state.read().unwrap_or_else(|e| e.into_inner());
        let valid = !self.closed.load(Ordering::Acquire)
            && st.sockets.contains_key(&self.id)
            && st
                .grants
                .get(&self.grant_username)
                .is_some_and(|g| self.manager.valid_locked(&st, g));
        if !valid {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "relay closed",
            )));
        }
        let now = self.manager.current_time();
        let rate_ok = self
            .out_limiter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allow_n(now, len);
        if !self.allowed_locked(&st, addr) || !rate_ok {
            return Err(Error::Denied);
        }
        if let Some(&peer_id) = st.endpoints.get(&addr)
            && let Some(peer) = st.sockets.get(&peer_id)
            && !peer.closed
            && st
                .grants
                .get(&peer.grant_username)
                .is_some_and(|g| self.manager.valid_locked(&st, g))
        {
            return Ok(peer.local_endpoint);
        }
        Ok(addr)
    }

    fn allowed_locked(&self, st: &ManagerState, addr: SocketAddr) -> bool {
        if (self.allowed)(addr) {
            return true;
        }
        let addr = normalize_addr(addr);
        st.endpoints.get(&addr).is_some_and(|&peer_id| {
            peer_id != self.id
                && st.sockets.get(&peer_id).is_some_and(|peer| {
                    !peer.closed
                        && st
                            .grants
                            .get(&peer.grant_username)
                            .is_some_and(|g| self.manager.valid_locked(st, g))
                })
        })
    }

    /// Closes this relay socket and detaches it from the manager.
    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.manager.detach_socket_by_id(self.id);
        }
    }
}

impl Drop for RelaySocket {
    fn drop(&mut self) {
        self.close();
    }
}

pub(crate) fn unmap_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
    }
}

pub(crate) fn normalize_addr(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(unmap_ip(addr.ip()), addr.port())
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
