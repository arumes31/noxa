//! WebRTC [`Engine`] managing the process-ephemeral ECDSA P-256 DTLS
//! certificate (`aws-lc-rs`, zero `ring`), shared IPv4 UDP demultiplexer or
//! per-peer sockets, codec/bounds policy, and peer registry (`engine.go`,
//! `engine_video_runtime.go`).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use noxa_traffic::Counter;
use rtc::peer_connection::certificate::{CertificateParams, RTCCertificate};
use rtc::peer_connection::transport::RTCIceServer;
use tracing::{info, warn};

use crate::codec::VideoBounds;
use crate::context_rwmutex::{CancelFlag, ContextRwMutex, LockError};
use crate::media_egress::MediaEgressRegistry;
use crate::media_socket::MediaUdpSocket;
use crate::peer::{
    ConnectionState, MediaPolicy, OnStateFn, PeerConnectionWrapper, build_rtc_peer_connection,
    format_host_candidate,
};
use crate::remote_ice_policy::RemoteIcePolicy;
use crate::sdp_helpers::{PeerError, stun_username};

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

struct SharedDemux {
    socket: Arc<MediaUdpSocket>,
    external_ips: Vec<String>,
    remote_policy: RemoteIcePolicy,
    addrs: Mutex<HashMap<SocketAddr, String>>,
    closed: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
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

        let shared_demux = if let Some(bind_addr) = parsed_udp_addr {
            let socket = Arc::new(
                MediaUdpSocket::bind(bind_addr, network.traffic.clone()).map_err(|e| {
                    PeerError::Other(format!("webrtc: listening on shared UDP address: {e}"))
                })?,
            );
            let demux = Arc::new(SharedDemux {
                socket,
                external_ips: network.external_ips.clone(),
                remote_policy: remote_policy.clone(),
                addrs: Mutex::new(HashMap::new()),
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

        let pc = build_rtc_peer_connection(
            self.certificate.clone(),
            self.ice_servers.clone(),
            self.enable_av1,
            bounds,
            self.policy,
        )?;

        let (socket, local_candidates, spawn_driver) = if let Some(ref demux) = self.shared_demux {
            let local_port = demux.socket.local_addr().port();
            let mut lines = Vec::new();
            if !demux.external_ips.is_empty() {
                for ip in &demux.external_ips {
                    lines.push(format_host_candidate(ip, local_port)?);
                }
            } else {
                let ip = concrete_candidate_ip(demux.socket.local_addr().ip());
                lines.push(format_host_candidate(&ip.to_string(), local_port)?);
            }
            (Arc::clone(&demux.socket), lines, false)
        } else {
            let sock = Arc::new(
                MediaUdpSocket::bind(
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                    self.traffic.clone(),
                )
                .map_err(|e| PeerError::Other(format!("webrtc: binding peer UDP socket: {e}")))?,
            );
            let local_addr = sock.local_addr();
            let line = format_host_candidate(&local_addr.ip().to_string(), local_addr.port())?;
            (sock, vec![line], true)
        };

        let wrapper = Arc::new(PeerConnectionWrapper::new(
            client_id.to_owned(),
            pc,
            socket,
            local_candidates,
            self.remote_policy.clone(),
            bounds,
            self.policy,
            Some(Arc::clone(&self.egress)),
            state_hook,
            spawn_driver,
        ));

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
                .retain(|_, id| id != client_id);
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
        }
        let count = peers.len();
        for (id, wrapper) in peers {
            wrapper.close();
            info!(client_id = %id, "webrtc peer connection closed on engine shutdown");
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
    let mut buf = [0u8; 4096];
    while !demux.closed.load(Ordering::Acquire) {
        let datagram = demux.socket.recv_from(&mut buf);
        let now = Instant::now();
        if let Ok((len, from)) = datagram
            && demux.remote_policy.permits(from.ip())
        {
            let data = &buf[..len];
            let target = resolve_demux_peer(&demux, &state, data, from);
            if let Some(peer) = target {
                peer.inner.handle_datagram(data, from);
            }
        }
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

/// Demultiplexes an incoming datagram on the shared UDP socket without letting
/// an unauthenticated STUN username hijack an already-connected peer's address.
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
            let mut addrs = demux.addrs.lock().unwrap_or_else(|e| e.into_inner());
            // Do not hijack a SocketAddr that is already actively bound to a
            // different connected peer.
            let can_bind = match addrs.get(&from) {
                None => true,
                Some(existing) if existing == &id => true,
                Some(existing) => {
                    let st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.peers
                        .get(existing)
                        .is_none_or(|p| p.connection_state() != ConnectionState::Connected)
                }
            };
            if can_bind {
                addrs.insert(from, id);
            } else {
                warn!(%from, "webrtc shared UDP demux ignored conflicting STUN address binding");
            }
            return Some(peer);
        }
    }
    let peer_id = demux
        .addrs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&from)
        .cloned()?;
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

fn concrete_candidate_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        other => other,
    }
}
