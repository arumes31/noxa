//! WebRTC [`Engine`] managing the process-ephemeral ECDSA P-256 DTLS
//! certificate (`aws-lc-rs`, zero `ring`), shared IPv4 UDP demultiplexer or
//! per-peer sockets, codec/bounds policy, and peer registry (`engine.go`,
//! `engine_video_runtime.go`).

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use noxa_traffic::Counter;
use rtc::peer_connection::certificate::{CertificateParams, RTCCertificate};
use rtc::peer_connection::transport::RTCIceServer;
use tracing::{info, warn};

use crate::codec::VideoBounds;
use crate::context_rwmutex::{CancelFlag, ContextRwMutex, LockError};
use crate::media_egress::MediaEgressRegistry;
use crate::media_socket::{MEDIA_RECEIVE_BUFFER_BYTES, MediaUdpSocket};
use crate::peer::{
    ConnectionState, MediaPolicy, OnStateFn, PeerConnectionWrapper, QueuedFeedback,
    format_host_candidate, spawn_feedback_writer,
};
use crate::remote_ice_policy::RemoteIcePolicy;
#[cfg(unix)]
use crate::sdp_helpers::usable_ice_interface;
use crate::sdp_helpers::{
    PeerError, stun_is_response, stun_username, verify_stun_message_integrity,
};

/// Maximum source UDP addresses retained per peer in the shared demux table.
pub const MAX_DEMUX_ADDRS_PER_PEER: usize = 8;
/// Global cap on tracked source UDP addresses in the shared demux table.
pub const MAX_DEMUX_ADDRS_GLOBAL: usize = 8192;
/// Periodic timeout-polling cadence for peers on the shared UDP loop.
const SHARED_DEMUX_POLL_INTERVAL: Duration = Duration::from_millis(5);
/// Receive buffer size for UDP datagrams (large enough for multi-cert DTLS flights).
const UDP_RECV_BUF_SIZE: usize = 16384;

/// Shared UDP listener and NAT advertisement configuration (`engine.go:NetworkConfig`).
#[derive(Clone, Default)]
pub struct NetworkConfig {
    pub traffic: Option<Arc<Counter>>,
    pub udp_addr: String,
    pub external_ips: Vec<String>,
    pub allowed_remote_cidrs: Vec<String>,
}

struct EngineMutable {
    video_bounds: VideoBounds,
    peer_state: Option<OnStateFn>,
    peers: HashMap<String, Arc<PeerConnectionWrapper>>,
    closed: bool,
}

#[derive(Default)]
struct DemuxAddrTable {
    by_addr: HashMap<SocketAddr, (String, u64)>,
    per_peer: HashMap<String, VecDeque<SocketAddr>>,
    order: VecDeque<(SocketAddr, u64)>,
    seq: u64,
}

impl DemuxAddrTable {
    fn get(&self, addr: &SocketAddr) -> Option<&str> {
        self.by_addr.get(addr).map(|(id, _)| id.as_str())
    }

    fn insert(&mut self, addr: SocketAddr, peer_id: String) {
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;

        if let Some((prev_id, _)) = self.by_addr.get(&addr) {
            if prev_id == &peer_id {
                self.by_addr.insert(addr, (peer_id.clone(), seq));
                if let Some(q) = self.per_peer.get_mut(&peer_id) {
                    if let Some(pos) = q.iter().position(|a| *a == addr) {
                        q.remove(pos);
                    }
                    q.push_back(addr);
                }
                self.order.push_back((addr, seq));
                self.compact_order();
                return;
            }
            let prev = prev_id.clone();
            if let Some(q) = self.per_peer.get_mut(&prev) {
                if let Some(pos) = q.iter().position(|a| *a == addr) {
                    q.remove(pos);
                }
                if q.is_empty() {
                    self.per_peer.remove(&prev);
                }
            }
        }

        self.by_addr.insert(addr, (peer_id.clone(), seq));
        self.order.push_back((addr, seq));

        let q = self.per_peer.entry(peer_id.clone()).or_default();
        q.push_back(addr);
        while q.len() > MAX_DEMUX_ADDRS_PER_PEER {
            if let Some(evicted) = q.pop_front()
                && self
                    .by_addr
                    .get(&evicted)
                    .is_some_and(|(owner, _)| owner == &peer_id)
            {
                self.by_addr.remove(&evicted);
            }
        }

        while self.by_addr.len() > MAX_DEMUX_ADDRS_GLOBAL {
            let Some((evicted_addr, evicted_seq)) = self.order.pop_front() else {
                break;
            };
            if let Some((owner, cur_seq)) = self.by_addr.get(&evicted_addr)
                && *cur_seq == evicted_seq
            {
                let owner = owner.clone();
                self.by_addr.remove(&evicted_addr);
                if let Some(pq) = self.per_peer.get_mut(&owner) {
                    if let Some(pos) = pq.iter().position(|a| *a == evicted_addr) {
                        pq.remove(pos);
                    }
                    if pq.is_empty() {
                        self.per_peer.remove(&owner);
                    }
                }
            }
        }
        self.compact_order();
    }

    fn compact_order(&mut self) {
        if self.order.len() > MAX_DEMUX_ADDRS_GLOBAL * 2 {
            self.order.retain(|(addr, seq)| {
                self.by_addr
                    .get(addr)
                    .is_some_and(|(_, cur_seq)| *cur_seq == *seq)
            });
        }
    }

    fn remove_peer(&mut self, client_id: &str) {
        if let Some(addrs) = self.per_peer.remove(client_id) {
            for addr in addrs {
                if self
                    .by_addr
                    .get(&addr)
                    .is_some_and(|(owner, _)| owner == client_id)
                {
                    self.by_addr.remove(&addr);
                }
            }
        }
    }

    fn clear(&mut self) {
        self.by_addr.clear();
        self.per_peer.clear();
        self.order.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.by_addr.len()
    }
}

struct SharedDemux {
    socket: Arc<MediaUdpSocket>,
    external_ips: Vec<String>,
    remote_policy: RemoteIcePolicy,
    addrs: Mutex<DemuxAddrTable>,
    closed: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
    feedback: SyncSender<QueuedFeedback>,
}

/// Core WebRTC engine for the noXa server (`engine.go:Engine`).
///
/// Owns a process-ephemeral ECDSA P-256 DTLS certificate (generated via
/// `aws-lc-rs`, ADR-012), optional shared UDP socket + authenticated STUN
/// demultiplexer, [`MediaEgressRegistry`], codec/bounds policy, and active peer
/// connections keyed by `client_id`.
pub struct Engine {
    egress: Arc<MediaEgressRegistry>,
    ice_servers: Vec<RTCIceServer>,
    enable_av1: bool,
    policy: MediaPolicy,
    remote_policy: RemoteIcePolicy,
    gather_loopback: bool,
    traffic: Option<Arc<Counter>>,
    certificate: RTCCertificate,
    fingerprint: String,
    shared_demux: Option<Arc<SharedDemux>>,
    pub(crate) gate: ContextRwMutex,
    state: Arc<Mutex<EngineMutable>>,
}

impl Engine {
    /// Constructs a WebRTC engine with default network settings and no bounds
    /// (`engine.go:New`).
    pub fn new(ice_servers: &[&str], enable_av1: bool) -> Result<Arc<Self>, PeerError> {
        Self::new_with_network(ice_servers, enable_av1, NetworkConfig::default())
    }

    /// Constructs a WebRTC engine with explicit network/shared-UDP settings
    /// (`engine.go:NewWithNetwork`).
    pub fn new_with_network(
        ice_servers: &[&str],
        enable_av1: bool,
        network: NetworkConfig,
    ) -> Result<Arc<Self>, PeerError> {
        Self::new_with_video_bounds(ice_servers, enable_av1, network, VideoBounds::default())
    }

    /// Constructs a WebRTC engine with explicit video dimension bounds
    /// (`engine.go:NewWithVideoBounds`).
    pub fn new_with_video_bounds(
        ice_servers: &[&str],
        enable_av1: bool,
        network: NetworkConfig,
        bounds: VideoBounds,
    ) -> Result<Arc<Self>, PeerError> {
        Self::new_with_media_policy(
            ice_servers,
            enable_av1,
            network,
            bounds,
            MediaPolicy::default(),
        )
    }

    /// Constructs a WebRTC engine with explicit codec policy (`engine.go:NewWithMediaPolicy`).
    pub fn new_with_media_policy(
        ice_servers: &[&str],
        enable_av1: bool,
        network: NetworkConfig,
        bounds: VideoBounds,
        policy: MediaPolicy,
    ) -> Result<Arc<Self>, PeerError> {
        bounds
            .validate()
            .map_err(|e| PeerError::Other(e.to_owned()))?;

        let mut include_loopback = false;
        let mut parsed_udp_addr: Option<SocketAddr> = None;
        if !network.udp_addr.is_empty() {
            let (host, port_str) = split_host_port(&network.udp_addr).ok_or_else(|| {
                PeerError::Other(format!(
                    "webrtc: invalid shared UDP address: {}",
                    network.udp_addr
                ))
            })?;
            let port: u16 = port_str.parse().map_err(|_| {
                PeerError::Other(format!(
                    "webrtc: invalid shared UDP address: {}",
                    network.udp_addr
                ))
            })?;
            let bind_ip = if host.is_empty() {
                Ipv4Addr::UNSPECIFIED
            } else {
                if host.contains(':') {
                    return Err(PeerError::Other(format!(
                        "webrtc: shared UDP address must bind IPv4, got {host:?}"
                    )));
                }
                let v4: Ipv4Addr = host.parse().map_err(|_| {
                    PeerError::Other(format!(
                        "webrtc: shared UDP address must bind IPv4, got {host:?}"
                    ))
                })?;
                include_loopback = v4.is_loopback();
                v4
            };
            parsed_udp_addr = Some(SocketAddr::new(IpAddr::V4(bind_ip), port));
        }

        for addr in &network.external_ips {
            if addr.parse::<Ipv4Addr>().is_err() {
                return Err(PeerError::Other(format!(
                    "webrtc: invalid external IPv4 address {addr:?}"
                )));
            }
        }
        if !network.external_ips.is_empty() && network.udp_addr.is_empty() {
            return Err(PeerError::Other(
                "webrtc: external IPs require a shared UDP address".to_owned(),
            ));
        }

        let cidr_refs: Vec<&str> = network
            .allowed_remote_cidrs
            .iter()
            .map(String::as_str)
            .collect();
        let remote_policy =
            RemoteIcePolicy::new(&cidr_refs, include_loopback).map_err(PeerError::Other)?;

        let mut parsed_ice: Vec<RTCIceServer> = ice_servers
            .iter()
            .filter(|raw| !raw.is_empty())
            .map(|raw| RTCIceServer {
                urls: vec![(*raw).to_owned()],
                ..Default::default()
            })
            .collect();
        if parsed_ice.is_empty() {
            parsed_ice.push(RTCIceServer {
                urls: vec!["stun:stun.l.google.com:19302".to_owned()],
                ..Default::default()
            });
        }
        if !network.external_ips.is_empty() {
            parsed_ice.clear();
        }

        let provider = rtc::crypto::default_provider().map_err(|e| {
            PeerError::Other(format!("webrtc: initializing aws-lc-rs provider: {e}"))
        })?;
        let certificate = RTCCertificate::generate(
            provider.crypto(),
            rtc::crypto::SignatureScheme::EcdsaP256Sha256,
            CertificateParams::new(vec!["noxa ephemeral DTLS".to_owned()])
                .map_err(|e| PeerError::Other(format!("webrtc: certificate params: {e}")))?,
        )
        .map_err(|e| PeerError::Other(format!("webrtc: generating DTLS certificate: {e}")))?;

        let fingerprints = certificate
            .get_fingerprints(provider.crypto())
            .map_err(|e| {
                PeerError::Other(format!("webrtc: fingerprinting DTLS certificate: {e}"))
            })?;
        let fingerprint = fingerprints
            .first()
            .ok_or_else(|| {
                PeerError::Other("webrtc: DTLS certificate has no fingerprint".to_owned())
            })?
            .value
            .clone();

        let state = Arc::new(Mutex::new(EngineMutable {
            video_bounds: bounds,
            peer_state: None,
            peers: HashMap::new(),
            closed: false,
        }));

        let gather_loopback =
            include_loopback || remote_policy.permits(IpAddr::V4(Ipv4Addr::LOCALHOST));

        let shared_demux = if let Some(bind_addr) = parsed_udp_addr {
            let socket = Arc::new(
                MediaUdpSocket::bind(bind_addr, network.traffic.clone()).map_err(|e| {
                    PeerError::Other(format!("webrtc: listening on shared UDP address: {e}"))
                })?,
            );
            match socket.request_receive_buffer() {
                Ok(effective_bytes) => info!(
                    requested_bytes = MEDIA_RECEIVE_BUFFER_BYTES,
                    effective_bytes, "webrtc: shared UDP receive buffer configured"
                ),
                Err(err) => warn!(
                    requested_bytes = MEDIA_RECEIVE_BUFFER_BYTES,
                    error = %err,
                    "webrtc: shared UDP receive buffer request failed"
                ),
            }
            let demux = Arc::new(SharedDemux {
                feedback: spawn_feedback_writer(Arc::clone(&socket)),
                socket,
                external_ips: network.external_ips.clone(),
                remote_policy: remote_policy.clone(),
                addrs: Mutex::new(DemuxAddrTable::default()),
                closed: AtomicBool::new(false),
                thread: Mutex::new(None),
            });
            let worker_demux = Arc::clone(&demux);
            let worker_state = Arc::clone(&state);
            let handle = thread::spawn(move || {
                run_shared_demux_loop(worker_demux, worker_state);
            });
            *demux.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
            Some(demux)
        } else {
            None
        };

        let engine = Arc::new(Self {
            egress: Arc::new(MediaEgressRegistry::new()),
            ice_servers: parsed_ice,
            enable_av1,
            policy,
            remote_policy,
            gather_loopback,
            traffic: network.traffic,
            certificate,
            fingerprint: fingerprint.clone(),
            shared_demux,
            gate: ContextRwMutex::new(),
            state,
        });

        info!(
            ice_servers = engine.ice_servers.len(),
            av1_enabled = enable_av1 && bounds == VideoBounds::default(),
            dtls_fingerprint = %fingerprint,
            "webrtc engine ready"
        );
        if network.external_ips.is_empty() {
            let offered = match parsed_udp_addr.map(|addr| addr.ip()) {
                Some(IpAddr::V4(ip)) if !ip.is_unspecified() => vec![ip],
                _ => enumerate_usable_ipv4_addrs(gather_loopback),
            };
            if offered.iter().all(|ip| !reachable_from_internet(*ip)) {
                warn!(
                    addresses = ?offered,
                    "webrtc offers private addresses only: clients outside this network get no \
                     voice without a relay, set webrtc.external_ips to the public address"
                );
            }
        }
        Ok(engine)
    }

    /// Ephemeral ECDSA P-256 DTLS certificate SHA-256 fingerprint (`engine.go:DTLSFingerprint`).
    pub fn dtls_fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Local bound UDP address when shared UDP mode is configured.
    pub fn local_udp_addr(&self) -> Option<SocketAddr> {
        self.shared_demux.as_ref().map(|d| d.socket.local_addr())
    }

    /// Returns the shared [`MediaEgressRegistry`] used by peers of this engine.
    pub fn egress(&self) -> &Arc<MediaEgressRegistry> {
        &self.egress
    }

    /// Returns the codec policy of this engine.
    pub fn media_policy(&self) -> MediaPolicy {
        self.policy
    }

    /// Returns the current video dimension bounds for new peers.
    pub fn video_bounds(&self) -> VideoBounds {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .video_bounds
    }

    /// Installs the connection-state observer invoked on every peer's state transitions.
    pub fn set_peer_state_handler(&self, cb: OnStateFn) {
        let _g = self.gate.lock();
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peer_state = Some(cb);
    }

    /// Updates codec dimension bounds for subsequently created peers
    /// (`engine_video_runtime.go:SetVideoBoundsForNewPeers`).
    pub fn set_video_bounds_for_new_peers(&self, bounds: VideoBounds) -> Result<(), PeerError> {
        bounds
            .validate()
            .map_err(|e| PeerError::Other(e.to_owned()))?;
        let _g = self.gate.lock();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return Err(PeerError::EngineClosed);
        }
        st.video_bounds = bounds;
        Ok(())
    }

    pub(crate) fn commit_video_bounds_with_cancel<F>(
        &self,
        bounds: VideoBounds,
        cancel: Option<&CancelFlag>,
        deadline: Option<Instant>,
        commit: F,
    ) -> Result<(), PeerError>
    where
        F: FnOnce() -> Result<(), PeerError>,
    {
        bounds
            .validate()
            .map_err(|e| PeerError::Other(e.to_owned()))?;
        let _g = self
            .gate
            .lock_with_cancel(cancel, deadline)
            .map_err(|e| match e {
                LockError::Canceled => PeerError::Other("context canceled".to_owned()),
                LockError::DeadlineExceeded => {
                    PeerError::Other("context deadline exceeded".to_owned())
                }
            })?;
        {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                return Err(PeerError::EngineClosed);
            }
        }
        if cancel.is_some_and(CancelFlag::is_canceled) {
            return Err(PeerError::Other("context canceled".to_owned()));
        }
        commit()?;
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .video_bounds = bounds;
        Ok(())
    }

    /// Creates, registers, and returns a new live [`PeerConnectionWrapper`]
    /// (`engine.go:NewPeerConnection`).
    pub fn new_peer_connection(
        &self,
        client_id: &str,
    ) -> Result<Arc<PeerConnectionWrapper>, PeerError> {
        let _g = self.gate.lock();
        let (bounds, state_hook) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                return Err(PeerError::EngineClosed);
            }
            if client_id.is_empty() {
                return Err(PeerError::Other(
                    "webrtc: clientID must not be empty".to_owned(),
                ));
            }
            if st.peers.contains_key(client_id) {
                return Err(PeerError::Other(format!(
                    "webrtc: peer connection already exists for client {client_id:?}"
                )));
            }
            (st.video_bounds, st.peer_state.clone())
        };

        let (socket, local_candidates, spawn_driver) = if let Some(ref demux) = self.shared_demux {
            let local_addr = demux.socket.local_addr();
            let local_port = local_addr.port();
            let mut lines = Vec::new();
            if !demux.external_ips.is_empty() {
                for ip in &demux.external_ips {
                    lines.push(format_host_candidate(ip, local_port)?);
                }
            } else if local_addr.ip().is_unspecified() {
                for ip in enumerate_usable_ipv4_addrs(self.gather_loopback) {
                    lines.push(format_host_candidate(&ip.to_string(), local_port)?);
                }
            } else {
                lines.push(format_host_candidate(
                    &local_addr.ip().to_string(),
                    local_port,
                )?);
            }
            (Arc::clone(&demux.socket), lines, false)
        } else {
            let sock = Arc::new(
                MediaUdpSocket::bind(
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                    self.traffic.clone(),
                )
                .map_err(|e| PeerError::Other(format!("webrtc: binding peer UDP socket: {e}")))?,
            );
            let local_port = sock.local_addr().port();
            let mut lines = Vec::new();
            for ip in enumerate_usable_ipv4_addrs(self.gather_loopback) {
                lines.push(format_host_candidate(&ip.to_string(), local_port)?);
            }
            (sock, lines, true)
        };

        let wrapper = Arc::new(PeerConnectionWrapper::new(
            client_id.to_owned(),
            self.certificate.clone(),
            self.ice_servers.clone(),
            self.enable_av1,
            socket,
            local_candidates,
            self.remote_policy.clone(),
            bounds,
            self.policy,
            Some(Arc::clone(&self.egress)),
            state_hook,
            spawn_driver,
        )?);
        if let Some(ref demux) = self.shared_demux {
            let _ = wrapper.inner.feedback.set(demux.feedback.clone());
        }

        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peers
            .insert(client_id.to_owned(), Arc::clone(&wrapper));
        info!(client_id, "webrtc peer connection created");
        Ok(wrapper)
    }

    /// Returns the registered peer for `client_id`, if any.
    pub fn peer_connection(&self, client_id: &str) -> Option<Arc<PeerConnectionWrapper>> {
        let _g = self.gate.rlock();
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peers
            .get(client_id)
            .cloned()
    }

    /// Closes the peer registered under `client_id` only if it matches `expected`
    /// (`engine.go:closePeerIf`).
    pub fn close_peer_if(&self, client_id: &str, expected: &Arc<PeerConnectionWrapper>) -> bool {
        let removed = {
            let _g = self.gate.lock();
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st
                .peers
                .get(client_id)
                .is_some_and(|cur| Arc::ptr_eq(cur, expected))
            {
                st.peers.remove(client_id)
            } else {
                None
            }
        };
        let Some(wrapper) = removed else {
            return false;
        };
        self.forget_demux_peer(client_id);
        wrapper.close();
        info!(client_id, "webrtc peer connection closed");
        true
    }

    /// Closes and removes the peer registered under `client_id` (`engine.go:ClosePeerConnection`).
    pub fn close_peer_connection(&self, client_id: &str) {
        let removed = {
            let _g = self.gate.lock();
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .peers
                .remove(client_id)
        };
        if let Some(wrapper) = removed {
            self.forget_demux_peer(client_id);
            wrapper.close();
            info!(client_id, "webrtc peer connection closed");
        }
    }

    fn forget_demux_peer(&self, client_id: &str) {
        if let Some(ref demux) = self.shared_demux {
            demux
                .addrs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove_peer(client_id);
        }
    }

    /// Number of active registered peer connections (`engine.go:PeerCount`).
    pub fn peer_count(&self) -> usize {
        let _g = self.gate.rlock();
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peers
            .len()
    }

    /// Shuts down all registered peers and the shared UDP demultiplexer
    /// (`engine.go:Close`). Idempotent.
    pub fn close(&self) {
        let peers = {
            let _g = self.gate.lock();
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                return;
            }
            st.closed = true;
            std::mem::take(&mut st.peers)
        };
        let count = peers.len();
        for (id, wrapper) in peers {
            wrapper.close();
            info!(client_id = %id, "webrtc peer connection closed on engine shutdown");
        }
        if let Some(ref demux) = self.shared_demux {
            demux.closed.store(true, Ordering::SeqCst);
            if let Some(handle) = demux
                .thread
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                && handle.thread().id() != thread::current().id()
            {
                let _ = handle.join();
            }
            demux
                .addrs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            demux.socket.close();
        }
        info!(peers_closed = count, "webrtc engine closed");
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.close();
    }
}

fn run_shared_demux_loop(demux: Arc<SharedDemux>, state: Arc<Mutex<EngineMutable>>) {
    let mut buf = [0u8; UDP_RECV_BUF_SIZE];
    let mut last_poll = Instant::now();
    while !demux.closed.load(Ordering::Acquire) {
        let datagram = demux.socket.recv_from(&mut buf);
        let now = Instant::now();
        let timed_out = datagram.is_err();
        if let Ok((len, from)) = datagram
            && demux.remote_policy.permits(from.ip())
        {
            let data = &buf[..len];
            let target = resolve_demux_peer(&demux, &state, data, from);
            if let Some(peer) = target {
                peer.inner.handle_datagram(data, from);
            }
        }
        if timed_out || now.duration_since(last_poll) >= SHARED_DEMUX_POLL_INTERVAL {
            last_poll = now;
            let peers: Vec<Arc<PeerConnectionWrapper>> = state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .peers
                .values()
                .cloned()
                .collect();
            for peer in peers {
                peer.inner.poll_timeout_and_pump(now);
            }
        }
    }
}

/// Demultiplexes an incoming datagram on the shared UDP socket, requiring
/// RFC 5389 `MESSAGE-INTEGRITY` authentication before any STUN packet can
/// insert or evict entries in the address table, and refusing to hijack a
/// connecting or connected peer's active route.
fn resolve_demux_peer(
    demux: &SharedDemux,
    state: &Mutex<EngineMutable>,
    data: &[u8],
    from: SocketAddr,
) -> Option<Arc<PeerConnectionWrapper>> {
    if let Some((local_ufrag, remote_ufrag)) = stun_username(data) {
        let matched = {
            let st = state.lock().unwrap_or_else(|e| e.into_inner());
            st.peers.iter().find_map(|(id, peer)| {
                let p_local = peer.inner.local_ufrag();
                if p_local != local_ufrag || p_local.is_empty() {
                    return None;
                }
                let p_remote = peer.inner.remote_ufrag();
                if !p_remote.is_empty() && p_remote != remote_ufrag {
                    return None;
                }
                Some((id.clone(), Arc::clone(peer)))
            })
        };
        if let Some((id, peer)) = matched {
            let pwd = if stun_is_response(data) {
                peer.inner.remote_pwd()
            } else {
                peer.inner.local_pwd()
            };
            if !verify_stun_message_integrity(data, pwd.as_bytes()) {
                warn!(
                    %from,
                    client_id = %id,
                    "webrtc shared UDP demux rejected STUN packet with invalid or missing MESSAGE-INTEGRITY"
                );
                return None;
            }
            let mut addrs = demux.addrs.lock().unwrap_or_else(|e| e.into_inner());
            // Do not hijack a SocketAddr that is already actively bound to a
            // different connecting or connected peer.
            let can_bind = match addrs.get(&from) {
                None => true,
                Some(existing) if existing == id => true,
                Some(existing) => {
                    let st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.peers.get(existing).is_none_or(|p| {
                        !matches!(
                            p.connection_state(),
                            ConnectionState::Connected | ConnectionState::Connecting
                        )
                    })
                }
            };
            if !can_bind {
                warn!(%from, "webrtc shared UDP demux rejected conflicting STUN address binding");
                return None;
            }
            addrs.insert(from, id);
            return Some(peer);
        }
    }
    let peer_id = demux
        .addrs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&from)?
        .to_owned();
    state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .peers
        .get(&peer_id)
        .cloned()
}

fn split_host_port(addr: &str) -> Option<(&str, &str)> {
    if let Some(rest) = addr.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = after.strip_prefix(':')?;
        return Some((host, port));
    }
    let idx = addr.rfind(':')?;
    Some((&addr[..idx], &addr[idx + 1..]))
}

/// Reports whether clients on the internet can reach `ip`.
fn reachable_from_internet(ip: Ipv4Addr) -> bool {
    let shared = ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64;
    !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || shared)
}

/// Enumerates usable local IPv4 addresses filtered through
/// [`usable_ice_interface`], optionally including loopback (`127.0.0.1`), and
/// falling back cleanly when no non-loopback address exists.
pub(crate) fn enumerate_usable_ipv4_addrs(include_loopback: bool) -> Vec<Ipv4Addr> {
    let mut addrs: Vec<Ipv4Addr> = Vec::new();
    let push_unique = |list: &mut Vec<Ipv4Addr>, ip: Ipv4Addr| {
        if !ip.is_unspecified() && !ip.is_multicast() && !list.contains(&ip) {
            list.push(ip);
        }
    };

    #[cfg(target_os = "linux")]
    {
        for ip in enumerate_linux_usable_ipv4(include_loopback) {
            push_unique(&mut addrs, ip);
        }
    }

    if addrs.is_empty()
        && let Ok(probe) = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
        && probe.connect("192.0.2.1:80").is_ok()
        && let Ok(SocketAddr::V4(v4)) = probe.local_addr()
        && (!v4.ip().is_loopback() || include_loopback)
    {
        push_unique(&mut addrs, *v4.ip());
    }

    if include_loopback {
        push_unique(&mut addrs, Ipv4Addr::LOCALHOST);
    }
    if addrs.is_empty() {
        addrs.push(Ipv4Addr::LOCALHOST);
    }
    addrs
}

#[cfg(target_os = "linux")]
fn enumerate_linux_usable_ipv4(include_loopback: bool) -> Vec<Ipv4Addr> {
    let mut routes: Vec<(String, u32, u32)> = Vec::new();
    if let Ok(content) = std::fs::read_to_string("/proc/net/route") {
        for line in content.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 8 {
                continue;
            }
            let iface = fields[0];
            let Ok(dest) = u32::from_str_radix(fields[1], 16) else {
                continue;
            };
            let Ok(flags) = u32::from_str_radix(fields[3], 16) else {
                continue;
            };
            let Ok(mask) = u32::from_str_radix(fields[7], 16) else {
                continue;
            };
            if flags & 0x1 == 0 || mask == 0 {
                continue;
            }
            let dest_be = u32::from(Ipv4Addr::from(dest.to_ne_bytes()));
            let mask_be = u32::from(Ipv4Addr::from(mask.to_ne_bytes()));
            routes.push((iface.to_owned(), dest_be, mask_be));
        }
    }

    let mut local_ips: Vec<Ipv4Addr> = Vec::new();
    if let Ok(trie) = std::fs::read_to_string("/proc/net/fib_trie") {
        let mut in_local = false;
        let mut prev_ip: Option<Ipv4Addr> = None;
        for line in trie.lines() {
            let trimmed = line.trim();
            if trimmed == "Local:" {
                in_local = true;
                prev_ip = None;
                continue;
            }
            if !in_local {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("|-- ") {
                prev_ip = rest.trim().parse::<Ipv4Addr>().ok();
            } else if trimmed.starts_with("/32 host LOCAL")
                && let Some(ip) = prev_ip.take()
                && !local_ips.contains(&ip)
            {
                local_ips.push(ip);
            }
        }
    }

    let mut out = Vec::new();
    for ip in local_ips {
        if ip.is_loopback() {
            if include_loopback {
                out.push(ip);
            }
            continue;
        }
        let ip_u32 = u32::from(ip);
        let best_iface = routes
            .iter()
            .filter(|(_, dest, mask)| (ip_u32 & *mask) == (*dest & *mask))
            .max_by_key(|(_, _, mask)| mask.count_ones())
            .map(|(iface, _, _)| iface.as_str());
        if let Some(iface) = best_iface
            && !usable_ice_interface(iface)
        {
            continue;
        }
        out.push(ip);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtp::{SECOND, now_time};
    use std::net::SocketAddrV4;

    #[test]
    fn demux_addr_table_bounds_per_peer_and_evicts_oldest() {
        let mut table = DemuxAddrTable::default();
        for port in 1000u16..1020 {
            let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
            table.insert(addr, "peer-a".to_owned());
        }
        assert_eq!(table.len(), MAX_DEMUX_ADDRS_PER_PEER);
        // Oldest ports evicted; newest MAX_DEMUX_ADDRS_PER_PEER retained.
        let oldest = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1000));
        let newest = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1019));
        assert_eq!(table.get(&oldest), None);
        assert_eq!(table.get(&newest), Some("peer-a"));

        table.remove_peer("peer-a");
        assert_eq!(table.len(), 0);
    }

    fn build_stun_binding_request(username: &str, password: Option<&str>) -> Vec<u8> {
        let ubytes = username.as_bytes();
        let padded = (ubytes.len() + 3) & !3;
        let base_len = 4 + padded;
        let total_len = if password.is_some() {
            base_len + 24
        } else {
            base_len
        };
        let mut pkt = Vec::with_capacity(20 + total_len);
        pkt.extend_from_slice(&[0x00, 0x01]);
        pkt.extend_from_slice(&(total_len as u16).to_be_bytes());
        pkt.extend_from_slice(&[0x21, 0x12, 0xA4, 0x42]);
        pkt.extend_from_slice(&[1u8; 12]);
        pkt.extend_from_slice(&[0x00, 0x06]);
        pkt.extend_from_slice(&(ubytes.len() as u16).to_be_bytes());
        pkt.extend_from_slice(ubytes);
        pkt.resize(20 + base_len, 0);
        if let Some(pwd) = password {
            let mac = crate::sdp_helpers::hmac_sha1(pwd.as_bytes(), &pkt);
            pkt.extend_from_slice(&[0x00, 0x08, 0x00, 0x14]);
            pkt.extend_from_slice(&mac);
        }
        pkt
    }

    #[test]
    fn shared_demux_refuses_hijacking_and_unauthenticated_eviction() {
        let engine = Engine::new_with_network(
            &[],
            false,
            NetworkConfig {
                udp_addr: "127.0.0.1:0".to_owned(),
                ..NetworkConfig::default()
            },
        )
        .expect("engine");
        let victim = engine.new_peer_connection("victim").expect("victim");
        let attacker = engine.new_peer_connection("attacker").expect("attacker");
        let opus = crate::rtp::RtpCodecCapability {
            mime_type: crate::rtp::MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            channels: 2,
            ..crate::rtp::RtpCodecCapability::default()
        };
        let _ = victim
            .add_track("s-v", "t-v", false, opus.clone(), false)
            .expect("victim track");
        let _ = attacker
            .add_track("s-a", "t-a", false, opus, false)
            .expect("attacker track");
        // Populate local ufrags & passwords via create_offer.
        let _ = victim.create_offer().expect("victim offer");
        let _ = attacker.create_offer().expect("attacker offer");

        let victim_ufrag = victim.inner.local_ufrag();
        let victim_pwd = victim.inner.local_pwd();
        let attacker_ufrag = attacker.inner.local_ufrag();
        let attacker_pwd = attacker.inner.local_pwd();
        assert!(!victim_ufrag.is_empty() && !victim_pwd.is_empty());
        assert!(!attacker_ufrag.is_empty() && !attacker_pwd.is_empty());
        assert_ne!(victim_ufrag, attacker_ufrag);

        let demux = engine.shared_demux.as_ref().expect("shared demux");
        let victim_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 44444));
        let victim_stun =
            build_stun_binding_request(&format!("{victim_ufrag}:rem1"), Some(&victim_pwd));
        let resolved = resolve_demux_peer(demux, &engine.state, &victim_stun, victim_addr);
        assert!(resolved.is_some_and(|p| Arc::ptr_eq(&p, &victim)));

        // Unauthenticated spoofed STUN requests carrying victim's ufrag from
        // >MAX_DEMUX_ADDRS_PER_PEER ports MUST NOT evict victim's live binding.
        let spoof_unsigned = build_stun_binding_request(&format!("{victim_ufrag}:rem1"), None);
        let spoof_bad_mac =
            build_stun_binding_request(&format!("{victim_ufrag}:rem1"), Some("wrong-password"));
        for i in 0..(MAX_DEMUX_ADDRS_PER_PEER + 4) {
            let spoof_addr =
                SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 50000 + i as u16));
            assert!(
                resolve_demux_peer(demux, &engine.state, &spoof_unsigned, spoof_addr).is_none()
            );
            assert!(resolve_demux_peer(demux, &engine.state, &spoof_bad_mac, spoof_addr).is_none());
        }
        assert_eq!(
            demux.addrs.lock().unwrap().get(&victim_addr),
            Some("victim"),
            "unauthenticated STUN flood must not evict legitimate media route"
        );

        // Even an authenticated STUN packet for attacker from victim_addr MUST
        // NOT hijack victim while victim is Connecting or Connected.
        for protected_state in [ConnectionState::Connecting, ConnectionState::Connected] {
            victim.inner.set_connection_state_for_test(protected_state);
            let hijack_stun =
                build_stun_binding_request(&format!("{attacker_ufrag}:rem2"), Some(&attacker_pwd));
            let hijacked = resolve_demux_peer(demux, &engine.state, &hijack_stun, victim_addr);
            assert!(
                hijacked.is_none(),
                "demux must refuse hijack of {protected_state:?} peer and drop packet"
            );
            assert_eq!(
                demux.addrs.lock().unwrap().get(&victim_addr),
                Some("victim")
            );
        }

        engine.close();
    }

    #[test]
    fn engine_close_releases_udp_port_while_arc_retained() {
        let engine = Engine::new_with_network(
            &[],
            false,
            NetworkConfig {
                udp_addr: "127.0.0.1:0".to_owned(),
                ..NetworkConfig::default()
            },
        )
        .expect("engine");
        let bound = engine
            .shared_demux
            .as_ref()
            .expect("shared demux")
            .socket
            .local_addr();
        let retained_peer = engine.new_peer_connection("p1").expect("peer");

        engine.close();

        // While both `engine` and `retained_peer` Arcs remain alive, a new
        // Engine must be able to immediately rebind the exact same UDP port.
        let replacement = Engine::new_with_network(
            &[],
            false,
            NetworkConfig {
                udp_addr: bound.to_string(),
                ..NetworkConfig::default()
            },
        )
        .expect("replacement engine must rebind released UDP port");
        assert_eq!(
            replacement
                .shared_demux
                .as_ref()
                .expect("replacement demux")
                .socket
                .local_addr(),
            bound
        );
        replacement.close();
        drop(retained_peer);
        drop(engine);
    }

    #[test]
    fn tells_private_addresses_from_public_ones() {
        for ip in [
            "10.0.0.4",
            "172.17.0.2",
            "192.168.1.9",
            "169.254.3.3",
            "100.64.0.1",
            "127.0.0.1",
        ] {
            assert!(!reachable_from_internet(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "100.128.0.1", "172.32.0.1"] {
            assert!(reachable_from_internet(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn drained_feedback_keeps_its_identity_when_another_thread_sends_first() {
        let engine = Engine::new(&[], false).expect("engine");
        let peer = engine.new_peer_connection("p1").expect("peer");
        let upstream = &peer.inner.upstream;
        let now = now_time();
        let feedback = [&[0x8f, 205, 0, 4][..], &[1; 16]].concat();
        let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = sink.local_addr().unwrap();
        let mut drained = Vec::new();
        for age in [10 * SECOND, 0] {
            upstream.begin(&[], now.add(-age));
            drained.push((feedback.as_slice().into(), to, upstream.sending()));
        }
        let newer = drained.pop().unwrap();
        peer.inner.send_datagrams(vec![newer]).unwrap();
        let left = upstream.snapshot(now).in_flight_oldest_age_us;
        assert_eq!(left, Some(10_000_000));
        peer.inner.send_datagrams(drained).unwrap();
        assert_eq!(upstream.snapshot(now).in_flight, 0);
        engine.close();
    }

    #[test]
    fn slow_feedback_does_not_hold_up_the_shared_reader() {
        let network = NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        };
        let engine = Engine::new_with_network(&[], false, network).expect("engine");
        let peer = engine.new_peer_connection("p1").expect("peer");
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let to = receiver.local_addr().unwrap();
        let slow = Duration::from_millis(400);
        engine
            .shared_demux
            .as_ref()
            .unwrap()
            .socket
            .set_fault(Some(Arc::new(move |data: &[u8]| {
                if data[1] == 205 {
                    thread::sleep(slow);
                }
                Ok(())
            })));
        let feedback = [&[0x8f, 205, 0, 4][..], &[1; 16]].concat();
        let start = Instant::now();
        peer.inner
            .send_datagrams(vec![(feedback.as_slice().into(), to, None)])
            .unwrap();
        assert!(start.elapsed() < slow, "blocked for {:?}", start.elapsed());
        let mut buf = [0u8; 64];
        let (len, _) = receiver.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..len], feedback.as_slice());
        engine.close();
    }
}
