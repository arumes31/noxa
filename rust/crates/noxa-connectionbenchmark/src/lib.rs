//! Synthetic RTP round-trip connection benchmark through an existing server
//! media transport: port of `internal/connectionbenchmark`.

pub mod candidate_budget;
pub mod measurement;
pub mod rtc_peer;
pub mod tls;

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_broadcast::{ChannelNode, TreeSnapshot};
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, Frame, IceServer, MAX_FRAME_SIZE, MAX_PAYLOAD_SIZE,
    MSG_AUTH_CHALLENGE, MSG_AUTH_RESPONSE, MSG_AUTHENTICATE, MSG_CHANNEL_JOINED, MSG_ERROR,
    MSG_EVENT, MSG_ICE_CANDIDATE, MSG_JOIN_CHANNEL, MSG_PING, MSG_PONG, MSG_SERVER_INFO_QUERY,
    MSG_SERVER_INFO_RESPONSE, MSG_SNAPSHOT, MSG_WEBRTC_ANSWER, MSG_WEBRTC_OFFER, MessageType,
};
use rustls::pki_types::{IpAddr as PkiIpAddr, ServerName};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio_rustls::TlsConnector;
use x25519_dalek::{PublicKey, StaticSecret};

pub use candidate_budget::{
    CandidateBudget, MAX_ICE_SERVER_URLS, MAX_REMOTE_ICE_CANDIDATE, TooManyCandidatesError,
    bounded_ice_servers,
};
pub use measurement::{BenchmarkResult, Measurement, Timing, timing};
pub use rtc_peer::{
    BENCHMARK_STREAM_ID, BENCHMARK_TRACK_ID, LocalCandidate, RtcMediaPeer, RtcMediaPeerConfig,
    RtcMediaPeerFactory,
};
pub use tls::{PinError, parse_pin, trusted_tls_config, verify_pinned_certs};

/// Boxed `Send` future for [`MediaPeer`] and [`MediaPeerFactory`] methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Supplied natively from an already authenticated server tab.
/// `fingerprint` is the SHA-256 certificate pin of that live connection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    pub address: String,
    pub fingerprint: String,
    pub server_password: String,
}

/// Progress deliberately exposes no addresses, credentials or session identifiers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub phase: String,
    pub elapsed_seconds: i64,
}

/// Wire RTP packet sent or received over the synthetic benchmark track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntheticRtpPacket {
    pub sequence_number: u16,
    pub timestamp: u32,
    pub payload: Vec<u8>,
}

/// Selected ICE transport metadata reported in [`BenchmarkResult`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectedCandidate {
    pub protocol: String,
    pub candidate_type: String,
}

/// Callback interface implemented by a WebRTC peer connection backend.
pub trait MediaPeer: Send + Sync {
    fn track_id(&self) -> String;
    fn create_offer(&self) -> BoxFuture<'_, Result<String, String>>;
    fn set_remote_answer(&self, sdp: String) -> BoxFuture<'_, Result<(), String>>;
    fn add_ice_candidate(
        &self,
        candidate: String,
        sdp_mid: String,
        sdp_mline_index: u16,
    ) -> BoxFuture<'_, Result<(), String>>;
    fn handle_remote_offer(&self, sdp: String) -> BoxFuture<'_, Result<String, String>>;
    fn write_rtp(&self, packet: SyntheticRtpPacket) -> BoxFuture<'_, Result<(), String>>;
    fn selected_candidate(&self) -> BoxFuture<'_, Option<SelectedCandidate>>;
    fn close(&self) -> BoxFuture<'_, ()>;
}

/// Events emitted asynchronously by a [`MediaPeer`] implementation.
pub enum PeerEvent {
    Connected,
    Failed,
    RemoteTrack {
        is_audio: bool,
        track_id: String,
    },
    Rtp {
        sequence_number: u16,
        timestamp: u32,
    },
}

/// Factory creating a [`MediaPeer`] configured with bounded ICE servers.
pub trait MediaPeerFactory: Send + Sync {
    fn create_peer(
        &self,
        ice_servers: Vec<IceServer>,
        events: mpsc::UnboundedSender<PeerEvent>,
    ) -> BoxFuture<'_, Result<Arc<dyn MediaPeer>, String>>;
}

/// Errors returned by connection-benchmark operations, preserving Go's exact
/// user-facing error strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Pin(PinError),
    TooManyCandidates,
    Message(String),
    WebRtcUnavailable,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pin(err) => err.fmt(f),
            Self::TooManyCandidates => TooManyCandidatesError.fmt(f),
            Self::Message(msg) => f.write_str(msg),
            Self::WebRtcUnavailable => {
                f.write_str("WebRTC peer connection backend is not yet wired in Rust")
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<PinError> for Error {
    fn from(err: PinError) -> Self {
        Self::Pin(err)
    }
}

impl From<TooManyCandidatesError> for Error {
    fn from(_: TooManyCandidatesError) -> Self {
        Self::TooManyCandidates
    }
}

// --- Wire control payloads used by connectionbenchmark ---

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireAuthenticate {
    anonymous: bool,
    nickname: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    server_password: String,
    authorization_models: Vec<String>,
    x25519_public_key: String,
    client_version: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WireIceServer {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    urls: Vec<String>,
    #[serde(default)]
    username: String,
    #[serde(default)]
    credential: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WireAuthResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    authorization_model: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    ice_servers: Vec<WireIceServer>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WireServerInfoQuery {}

#[derive(Debug, Clone, Default, Deserialize)]
struct WireServerInfoResponse {
    #[serde(default)]
    version: String,
    #[serde(default)]
    echo_channel_id: i64,
    #[serde(default)]
    echo_private: bool,
}

#[derive(Debug, Clone, Serialize)]
struct WireJoinChannel {
    channel_id: i64,
    ack_requested: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WireChannelJoined {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    channel_id: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
struct WirePong {}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireTrackSlot {
    track_id: String,
    slot: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WireWebRtcOffer {
    sdp: String,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_null_default"
    )]
    tracks: Vec<WireTrackSlot>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WireWebRtcAnswer {
    sdp: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WireIceCandidate {
    #[serde(default)]
    candidate: String,
    #[serde(default)]
    sdp_mid: String,
    #[serde(default)]
    sdp_mline_index: u16,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WireEvent {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    data: WireEventData,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WireEventData {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    channel_id: i64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    channel_ids: Vec<i64>,
}

/// Reports whether `client` is present in `channel` inside `nodes`.
#[must_use]
pub fn own_echo(nodes: &[ChannelNode], client: &str, channel: i64) -> bool {
    for node in nodes {
        for member in &node.clients {
            if member.client_id == client {
                return node.channel.channel_id == channel && member.channel_id == channel;
            }
        }
        if own_echo(&node.children, client, channel) {
            return true;
        }
    }
    false
}

/// Validates a control frame for membership changes that invalidate the
/// private Echo Test guarantee.
pub fn validate_echo_frame(frame: &Frame, client: &str, channel: i64) -> Result<(), Error> {
    match MessageType(frame.msg_type) {
        MSG_SNAPSHOT => {
            let snapshot: TreeSnapshot = serde_json::from_slice(&frame.payload)
                .map_err(|_| Error::Message("benchmark no longer in private Echo Test".into()))?;
            if !own_echo(&snapshot.root_channels, client, channel) {
                return Err(Error::Message(
                    "benchmark no longer in private Echo Test".into(),
                ));
            }
        }
        MSG_EVENT => {
            let event: WireEvent = serde_json::from_slice(&frame.payload)
                .map_err(|_| Error::Message("invalid membership event".into()))?;
            if (event.kind == "user_moved"
                && event.data.client_id == client
                && event.data.channel_id != channel)
                || (event.kind == "kicked" && event.data.client_id == client)
            {
                return Err(Error::Message("benchmark left private Echo Test".into()));
            }
            if event.kind == "channel_deleted"
                && (event.data.channel_id == channel || event.data.channel_ids.contains(&channel))
            {
                return Err(Error::Message("private Echo Test was removed".into()));
            }
        }
        _ => {}
    }
    Ok(())
}

/// Async control-frame reader matching `noxa_netproto::read_frame`.
pub async fn read_frame_async<R: AsyncRead + Unpin>(r: &mut R) -> Result<Frame, Error> {
    let mut header = [0u8; 4];
    r.read_exact(&mut header)
        .await
        .map_err(|e| Error::Message(format!("netproto: reading length prefix: {e}")))?;
    let length = u32::from_be_bytes(header);
    if length < 2 {
        return Err(Error::Message(format!(
            "netproto: invalid frame length {length} (must be >= 2)"
        )));
    }
    if length > MAX_FRAME_SIZE {
        return Err(Error::Message("netproto: frame too large".into()));
    }
    let n = length as usize;
    let mut body = vec![0u8; n];
    r.read_exact(&mut body)
        .await
        .map_err(|e| Error::Message(format!("netproto: reading frame body: {e}")))?;
    let msg_type = u16::from_be_bytes([body[0], body[1]]);
    body.copy_within(2.., 0);
    body.truncate(n - 2);
    Ok(Frame::new(msg_type, body))
}

/// Async control-frame writer matching `noxa_netproto::write_frame`.
pub async fn write_frame_async<W: AsyncWrite + Unpin>(
    w: &mut W,
    kind: MessageType,
    payload: &[u8],
) -> Result<(), Error> {
    if payload.len() > MAX_PAYLOAD_SIZE {
        return Err(Error::Message("netproto: frame too large".into()));
    }
    let total = (2 + payload.len()) as u32;
    let mut header = [0u8; 6];
    header[..4].copy_from_slice(&total.to_be_bytes());
    header[4..6].copy_from_slice(&kind.raw().to_be_bytes());
    w.write_all(&header)
        .await
        .map_err(|e| Error::Message(format!("netproto: writing header: {e}")))?;
    if !payload.is_empty() {
        w.write_all(payload)
            .await
            .map_err(|e| Error::Message(format!("netproto: writing payload: {e}")))?;
    }
    w.flush()
        .await
        .map_err(|e| Error::Message(format!("netproto: flushing frame: {e}")))?;
    Ok(())
}

type FrameGuard = Box<dyn Fn(&Frame) -> Result<(), Error> + Send + Sync>;

struct Control<R, W> {
    reader: R,
    writer: Arc<Mutex<W>>,
    queued: VecDeque<Frame>,
    guard: Option<FrameGuard>,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Control<R, W> {
    fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer: Arc::new(Mutex::new(writer)),
            queued: VecDeque::new(),
            guard: None,
        }
    }

    async fn write_json<T: Serialize>(&self, kind: MessageType, value: &T) -> Result<(), Error> {
        let payload =
            serde_json::to_vec(value).map_err(|e| Error::Message(format!("encode failed: {e}")))?;
        let mut w = self.writer.lock().await;
        write_frame_async(&mut *w, kind, &payload).await
    }

    async fn read_until(&mut self, want: MessageType) -> Result<Frame, Error> {
        loop {
            let frame = read_frame_async(&mut self.reader).await?;
            if let Some(guard) = &self.guard {
                guard(&frame)?;
            }
            match MessageType(frame.msg_type) {
                MSG_ERROR | MSG_AUTH_CHALLENGE => {
                    return Err(Error::Message(
                        "benchmark guest operation was rejected".into(),
                    ));
                }
                MSG_PING => {
                    self.write_json(MSG_PONG, &WirePong {}).await?;
                }
                got if got == want => return Ok(frame),
                MSG_ICE_CANDIDATE if want == MSG_WEBRTC_ANSWER => {
                    if self.queued.len() >= 64 {
                        return Err(Error::Message("too many pending media candidates".into()));
                    }
                    self.queued.push_back(frame);
                }
                _ => {}
            }
        }
    }
}

fn server_name_for_address(address: &str) -> ServerName<'static> {
    let host = if let Some(rest) = address.strip_prefix('[') {
        rest.split(']').next().unwrap_or("localhost")
    } else {
        address.rsplit_once(':').map_or(address, |(h, _)| h)
    };
    if let Ok(ip) = host.parse::<IpAddr>() {
        let pki_ip = match ip {
            IpAddr::V4(v4) => PkiIpAddr::V4(v4.into()),
            IpAddr::V6(v6) => PkiIpAddr::V6(v6.into()),
        };
        ServerName::IpAddress(pki_ip)
    } else {
        ServerName::try_from(host.to_owned())
            .unwrap_or_else(|_| ServerName::try_from("localhost".to_owned()).expect("localhost"))
    }
}

fn random_bytes<const N: usize>() -> Result<[u8; N], Error> {
    let mut buf = [0u8; N];
    noxa_tlscert::provider()
        .secure_random
        .fill(&mut buf)
        .map_err(|_| Error::Message("random number generation failed".into()))?;
    Ok(buf)
}

async fn authenticate<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    c: &mut Control<R, W>,
    server_password: &str,
    client_version: &str,
) -> Result<(WireAuthResponse, WireServerInfoResponse), Error> {
    let secret = StaticSecret::from(random_bytes::<32>()?);
    let public = PublicKey::from(&secret);
    let nonce = random_bytes::<4>()?;
    let nonce_hex: String = nonce.iter().map(|b| format!("{b:02x}")).collect();

    let request = WireAuthenticate {
        anonymous: true,
        nickname: format!("ConnectionTest-{nonce_hex}"),
        server_password: server_password.to_owned(),
        authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.to_owned()],
        x25519_public_key: STANDARD.encode(public.as_bytes()),
        client_version: client_version.to_owned(),
    };
    c.write_json(MSG_AUTHENTICATE, &request).await?;
    let frame = c.read_until(MSG_AUTH_RESPONSE).await?;
    let auth: WireAuthResponse = serde_json::from_slice(&frame.payload).map_err(|_| {
        Error::Message("temporary benchmark guests are unavailable on this server".into())
    })?;
    if !auth.ok
        || auth.client_id.is_empty()
        || auth.authorization_model != AUTHORIZATION_MODEL_ROLES_V1
    {
        return Err(Error::Message(
            "temporary benchmark guests are unavailable on this server".into(),
        ));
    }
    c.write_json(MSG_SERVER_INFO_QUERY, &WireServerInfoQuery {})
        .await?;
    let frame = c.read_until(MSG_SERVER_INFO_RESPONSE).await?;
    let info: WireServerInfoResponse = serde_json::from_slice(&frame.payload).map_err(|_| {
        Error::Message("private Echo Test is unavailable; no media was sent".into())
    })?;
    if !info.echo_private || info.echo_channel_id <= 0 {
        return Err(Error::Message(
            "private Echo Test is unavailable; no media was sent".into(),
        ));
    }
    Ok((auth, info))
}

async fn join_echo<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    c: &mut Control<R, W>,
    client: &str,
    channel: i64,
) -> Result<(), Error> {
    c.write_json(
        MSG_JOIN_CHANNEL,
        &WireJoinChannel {
            channel_id: channel,
            ack_requested: true,
        },
    )
    .await?;
    let frame = c.read_until(MSG_CHANNEL_JOINED).await?;
    let joined: WireChannelJoined = serde_json::from_slice(&frame.payload)
        .map_err(|_| Error::Message("private Echo Test membership was not confirmed".into()))?;
    if joined.client_id != client || joined.channel_id != channel {
        return Err(Error::Message(
            "private Echo Test membership was not confirmed".into(),
        ));
    }
    Ok(())
}

/// Runs the complete synthetic RTP benchmark using live `rtc` 0.21.5
/// (`crypto-aws-lc-rs`, zero `ring`) WebRTC peers: 20 seconds of synthetic
/// Opus packets followed by a 2-second drain, bounded to 45 seconds total.
pub async fn run(
    options: Options,
    progress: Option<Arc<dyn Fn(Progress) + Send + Sync>>,
) -> Result<BenchmarkResult, Error> {
    run_with_optional_peer(
        options,
        progress,
        Duration::from_secs(20),
        Duration::from_secs(2),
        None,
    )
    .await
}

/// Runs the complete synthetic RTP benchmark over a pinned TLS 1.3 control
/// channel and caller-supplied [`MediaPeerFactory`]. All work is bounded to 45s.
pub async fn run_with_peer(
    options: Options,
    progress: Option<Arc<dyn Fn(Progress) + Send + Sync>>,
    duration: Duration,
    drain: Duration,
    peer_factory: &dyn MediaPeerFactory,
) -> Result<BenchmarkResult, Error> {
    run_with_optional_peer(options, progress, duration, drain, Some(peer_factory)).await
}

async fn run_with_optional_peer(
    options: Options,
    progress: Option<Arc<dyn Fn(Progress) + Send + Sync>>,
    duration: Duration,
    drain: Duration,
    peer_factory: Option<&dyn MediaPeerFactory>,
) -> Result<BenchmarkResult, Error> {
    let tls_cfg = trusted_tls_config(&options.fingerprint)?;
    tokio::time::timeout(
        Duration::from_secs(45),
        run_inner(options, tls_cfg, progress, duration, drain, peer_factory),
    )
    .await
    .map_err(|_| Error::Message("context deadline exceeded".into()))?
}

async fn run_inner(
    options: Options,
    tls_cfg: rustls::ClientConfig,
    progress: Option<Arc<dyn Fn(Progress) + Send + Sync>>,
    duration: Duration,
    drain: Duration,
    peer_factory: Option<&dyn MediaPeerFactory>,
) -> Result<BenchmarkResult, Error> {
    let report = |phase: &str, seconds: i64| {
        if let Some(cb) = &progress {
            cb(Progress {
                phase: phase.to_owned(),
                elapsed_seconds: seconds,
            });
        }
    };
    report("connecting", 0);

    // Resolve binary version off the async worker thread while still bounded
    // by the overall 45-second benchmark timeout.
    let client_version = tokio::task::spawn_blocking(noxa_version::short)
        .await
        .unwrap_or_else(|_| noxa_version::DEFAULT_VERSION.to_owned());

    let tcp = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(&options.address))
        .await
        .map_err(|_| Error::Message("benchmark connection failed: timeout".into()))?
        .map_err(|e| Error::Message(format!("benchmark connection failed: {e}")))?;
    let resolved_peer_addr = tcp.peer_addr().ok();

    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let server_name = server_name_for_address(&options.address);
    let tls_stream =
        tokio::time::timeout(Duration::from_secs(5), connector.connect(server_name, tcp))
            .await
            .map_err(|_| Error::Message("benchmark connection failed: TLS timeout".into()))?
            .map_err(|e| Error::Message(format!("benchmark connection failed: {e}")))?;

    let (reader, writer) = tokio::io::split(tls_stream);
    let mut ctrl = Control::new(reader, writer);

    let (auth, info) = tokio::time::timeout(Duration::from_secs(15), async {
        let (auth, info) =
            authenticate(&mut ctrl, &options.server_password, &client_version).await?;
        join_echo(&mut ctrl, &auth.client_id, info.echo_channel_id).await?;
        Ok::<_, Error>((auth, info))
    })
    .await
    .map_err(|_| Error::Message("context deadline exceeded".into()))??;

    let client_id = auth.client_id.clone();
    let echo_channel = info.echo_channel_id;
    ctrl.guard = Some(Box::new(move |frame| {
        validate_echo_frame(frame, &client_id, echo_channel)
    }));

    let raw_ice: Vec<IceServer> = auth
        .ice_servers
        .into_iter()
        .map(|s| IceServer {
            urls: s.urls,
            username: s.username,
            credential: s.credential,
        })
        .collect();
    let ice_servers = bounded_ice_servers(&raw_ice);

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let default_factory;
    let factory: &dyn MediaPeerFactory = match peer_factory {
        Some(f) => f,
        None => {
            let target = resolved_peer_addr
                .map(|a| a.to_string())
                .unwrap_or_else(|| options.address.clone());
            default_factory = RtcMediaPeerFactory::for_address(&target);
            &default_factory
        }
    };
    let peer = factory
        .create_peer(ice_servers, event_tx)
        .await
        .map_err(Error::Message)?;
    let mut tasks = BenchmarkTasks::new(Arc::clone(&peer));

    let offer_sdp = peer.create_offer().await.map_err(Error::Message)?;
    ctrl.write_json(
        MSG_WEBRTC_OFFER,
        &WireWebRtcOffer {
            sdp: offer_sdp,
            tracks: vec![WireTrackSlot {
                track_id: peer.track_id(),
                slot: "mic".into(),
            }],
        },
    )
    .await?;

    let answer_frame = ctrl.read_until(MSG_WEBRTC_ANSWER).await?;
    let answer: WireWebRtcAnswer = serde_json::from_slice(&answer_frame.payload)
        .map_err(|e| Error::Message(format!("invalid answer: {e}")))?;
    let mut candidates = CandidateBudget::new();
    candidates.admit_sdp(&answer.sdp)?;
    peer.set_remote_answer(answer.sdp)
        .await
        .map_err(Error::Message)?;

    let epoch = Instant::now();
    let measure = Arc::new(Measurement::new());
    let (connected_tx, connected_rx) = oneshot::channel::<()>();
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let cancel_err: Arc<Mutex<Option<Error>>> = Arc::new(Mutex::new(None));

    // Peer event loop
    let ev_measure = Arc::clone(&measure);
    let ev_cancel = cancel_tx.clone();
    let ev_err = Arc::clone(&cancel_err);
    let expected_client = auth.client_id.clone();
    let ev_task = tokio::spawn(async move {
        let mut connected_tx = Some(connected_tx);
        while let Some(ev) = event_rx.recv().await {
            match ev {
                PeerEvent::Connected => {
                    if let Some(tx) = connected_tx.take() {
                        let _ = tx.send(());
                    }
                }
                PeerEvent::Failed => {
                    let mut guard = ev_err.lock().await;
                    if guard.is_none() {
                        *guard = Some(Error::Message("peer connection failed".into()));
                    }
                    let _ = ev_cancel.send(true);
                    return;
                }
                PeerEvent::RemoteTrack { is_audio, track_id } => {
                    let expected_mic = format!("{expected_client}|mic");
                    if !is_audio || (track_id != expected_client && track_id != expected_mic) {
                        let mut guard = ev_err.lock().await;
                        if guard.is_none() {
                            *guard = Some(Error::Message("unexpected remote track".into()));
                        }
                        let _ = ev_cancel.send(true);
                        return;
                    }
                }
                PeerEvent::Rtp {
                    sequence_number,
                    timestamp,
                } => {
                    let now_nanos = epoch.elapsed().as_nanos() as i64;
                    ev_measure.received_packet(sequence_number, timestamp, now_nanos);
                }
            }
        }
    });
    tasks.set_ev_task(ev_task);

    // Signal reader loop
    let (private_tx, private_rx) = oneshot::channel::<()>();
    let sig_writer = Arc::clone(&ctrl.writer);
    let sig_peer = Arc::clone(&peer);
    let sig_client = auth.client_id.clone();
    let sig_cancel = cancel_tx;
    let sig_err = Arc::clone(&cancel_err);
    let sig_task = tokio::spawn(async move {
        let mut private_tx = Some(private_tx);
        let res = read_signals(
            ctrl,
            sig_peer,
            &sig_client,
            echo_channel,
            &mut private_tx,
            &mut candidates,
        )
        .await;
        if let Err(err) = res {
            let mut guard = sig_err.lock().await;
            if guard.is_none() {
                *guard = Some(err);
            }
        }
        let _ = sig_cancel.send(true);
    });
    tasks.set_sig_task(sig_task);

    let wait_or_cancel = async {
        tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel_rx) => {
                Err(cancel_error(&cancel_err).await)
            }
            res = connected_rx => {
                res.map_err(|_| Error::Message("peer connection failed".into()))
            }
        }
    };
    if let Err(err) = wait_or_cancel.await {
        tasks.shutdown().await;
        return Err(err);
    }

    // Control round trip after ICE establishment
    if *cancel_rx.borrow() {
        tasks.shutdown().await;
        return Err(cancel_error(&cancel_err).await);
    }
    {
        let payload = serde_json::to_vec(&WireServerInfoQuery {}).unwrap_or_default();
        let mut w = sig_writer.lock().await;
        let write_res = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel_rx) => Err(cancel_error(&cancel_err).await),
            res = write_frame_async(&mut *w, MSG_SERVER_INFO_QUERY, &payload) => res,
        };
        if let Err(err) = write_res {
            tasks.shutdown().await;
            return Err(err);
        }
    }

    let ready_res = tokio::select! {
        biased;
        _ = wait_cancelled(&mut cancel_rx) => {
            Err(cancel_error(&cancel_err).await)
        }
        res = private_rx => res.map_err(|_| Error::Message("private Echo Test changed during negotiation".into())),
    };
    if let Err(err) = ready_res {
        tasks.shutdown().await;
        return Err(err);
    }

    report("running", 0);
    let send_res = send_packets(
        epoch,
        &peer,
        &measure,
        duration,
        &report,
        &mut cancel_rx,
        &cancel_err,
    )
    .await;
    if let Err(err) = send_res {
        tasks.shutdown().await;
        return Err(err);
    }

    report("draining", duration.as_secs() as i64);
    let drain_res = tokio::select! {
        biased;
        _ = wait_cancelled(&mut cancel_rx) => {
            Err(cancel_error(&cancel_err).await)
        }
        _ = tokio::time::sleep(drain) => Ok(()),
    };
    let selected = peer.selected_candidate().await;
    tasks.shutdown().await;
    drain_res?;

    let mut result = measure.summary();
    result.server_version = info.version;
    result.duration_seconds = duration.as_secs() as i64;
    result.drain_seconds = drain.as_secs() as i64;
    if let Some(sel) = selected {
        result.protocol = sel.protocol;
        result.candidate_type = sel.candidate_type;
    }
    Ok(result)
}

async fn read_signals<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    mut ctrl: Control<R, W>,
    peer: Arc<dyn MediaPeer>,
    client: &str,
    channel: i64,
    private_ready: &mut Option<oneshot::Sender<()>>,
    candidates: &mut CandidateBudget,
) -> Result<(), Error> {
    loop {
        let frame = match ctrl.queued.pop_front() {
            Some(f) => f,
            None => read_frame_async(&mut ctrl.reader).await?,
        };
        validate_echo_frame(&frame, client, channel)?;
        match MessageType(frame.msg_type) {
            MSG_SERVER_INFO_RESPONSE => {
                let info: WireServerInfoResponse =
                    serde_json::from_slice(&frame.payload).map_err(|_| {
                        Error::Message("private Echo Test changed during negotiation".into())
                    })?;
                if !info.echo_private || info.echo_channel_id != channel {
                    return Err(Error::Message(
                        "private Echo Test changed during negotiation".into(),
                    ));
                }
                if let Some(tx) = private_ready.take() {
                    let _ = tx.send(());
                }
            }
            MSG_PING => {
                ctrl.write_json(MSG_PONG, &WirePong {}).await?;
            }
            MSG_ERROR => return Err(Error::Message("server stopped benchmark".into())),
            MSG_ICE_CANDIDATE => {
                let cand: WireIceCandidate = serde_json::from_slice(&frame.payload)
                    .map_err(|_| Error::Message("invalid media candidate".into()))?;
                candidates.admit(&cand.candidate)?;
                peer.add_ice_candidate(cand.candidate, cand.sdp_mid, cand.sdp_mline_index)
                    .await
                    .map_err(Error::Message)?;
            }
            MSG_WEBRTC_OFFER => {
                let offer: WireWebRtcOffer = serde_json::from_slice(&frame.payload)
                    .map_err(|_| Error::Message("invalid media offer".into()))?;
                candidates.admit_sdp(&offer.sdp)?;
                let answer_sdp = peer
                    .handle_remote_offer(offer.sdp)
                    .await
                    .map_err(Error::Message)?;
                ctrl.write_json(MSG_WEBRTC_ANSWER, &WireWebRtcAnswer { sdp: answer_sdp })
                    .await?;
            }
            _ => {}
        }
    }
}

/// RAII guard ensuring spawned signal/event tasks are aborted and the peer is
/// closed even if the benchmark future is dropped by timeout or caller cancel.
struct BenchmarkTasks {
    ev_task: Option<tokio::task::JoinHandle<()>>,
    sig_task: Option<tokio::task::JoinHandle<()>>,
    peer: Arc<dyn MediaPeer>,
    peer_closed: bool,
}

impl BenchmarkTasks {
    fn new(peer: Arc<dyn MediaPeer>) -> Self {
        Self {
            ev_task: None,
            sig_task: None,
            peer,
            peer_closed: false,
        }
    }

    fn set_ev_task(&mut self, handle: tokio::task::JoinHandle<()>) {
        self.ev_task = Some(handle);
    }

    fn set_sig_task(&mut self, handle: tokio::task::JoinHandle<()>) {
        self.sig_task = Some(handle);
    }

    async fn shutdown(&mut self) {
        if let Some(t) = self.sig_task.take() {
            t.abort();
        }
        if let Some(t) = self.ev_task.take() {
            t.abort();
        }
        if !self.peer_closed {
            self.peer_closed = true;
            self.peer.close().await;
        }
    }
}

impl Drop for BenchmarkTasks {
    fn drop(&mut self) {
        if let Some(t) = self.sig_task.take() {
            t.abort();
        }
        if let Some(t) = self.ev_task.take() {
            t.abort();
        }
        if !self.peer_closed {
            self.peer_closed = true;
            let peer = Arc::clone(&self.peer);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    peer.close().await;
                });
            }
        }
    }
}

async fn wait_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    let _ = cancel_rx.wait_for(|&c| c).await;
}

async fn cancel_error(cancel_err: &Arc<Mutex<Option<Error>>>) -> Error {
    cancel_err
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| Error::Message("benchmark canceled".into()))
}

async fn send_packets(
    epoch: Instant,
    peer: &Arc<dyn MediaPeer>,
    measure: &Arc<Measurement>,
    duration: Duration,
    progress: &impl Fn(&str, i64),
    cancel_rx: &mut watch::Receiver<bool>,
    cancel_err: &Arc<Mutex<Option<Error>>>,
) -> Result<(), Error> {
    let base = Instant::now();
    let mut due = base;
    let end = base + duration;
    let mut sequence: u16 = 1;
    let mut timestamp: u32 = 960;
    let mut last_progress: i64 = -1;

    while due < end {
        if *cancel_rx.borrow() {
            return Err(cancel_error(cancel_err).await);
        }
        let wait = due.saturating_duration_since(Instant::now());
        if !wait.is_zero() {
            tokio::select! {
                biased;
                _ = wait_cancelled(cancel_rx) => {
                    return Err(cancel_error(cancel_err).await);
                }
                _ = tokio::time::sleep(wait) => {}
            }
        }
        if *cancel_rx.borrow() {
            return Err(cancel_error(cancel_err).await);
        }
        let now = Instant::now();
        if now >= end {
            break;
        }
        let late = now.saturating_duration_since(due).as_nanos() as i64;
        let at_nanos = now.saturating_duration_since(epoch).as_nanos() as i64;
        measure.sent_packet(sequence, timestamp, at_nanos, late);
        let write_res = tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx) => {
                return Err(cancel_error(cancel_err).await);
            }
            res = peer.write_rtp(SyntheticRtpPacket {
                sequence_number: sequence,
                timestamp,
                payload: vec![0xf8, 0xff, 0xfe],
            }) => res,
        };
        write_res.map_err(Error::Message)?;

        let seconds = now.saturating_duration_since(base).as_secs() as i64;
        if seconds != last_progress {
            progress("running", seconds);
            last_progress = seconds;
        }
        sequence = sequence.wrapping_add(1);
        timestamp = timestamp.wrapping_add(960);
        due += Duration::from_millis(20);
        if due < now {
            due = now + Duration::from_millis(20);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI32, Ordering};

    use rustls::ServerConfig;
    use sha2::{Digest as _, Sha256};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;

    #[test]
    fn measurement_reconciles_echoes() {
        let m = Measurement::new();
        let base = 100_000_000_000i64;
        let ms = 1_000_000i64;
        m.sent_packet(7, 1000, base, 3 * ms);
        m.sent_packet(8, 1960, base + 20 * ms, 0);
        m.sent_packet(9, 2920, base + 40 * ms, 0);
        m.received_packet(8, 1960, base + 70 * ms);
        m.received_packet(7, 1000, base + 80 * ms);
        m.received_packet(7, 1000, base + 90 * ms);
        m.received_packet(999, 1000, base + 100 * ms);
        let r = m.summary();
        assert_eq!(r.sent, 3);
        assert_eq!(r.returned, 2);
        assert_eq!(r.unreturned, 1);
        assert_eq!(r.duplicates, 1);
        assert_eq!(r.reordered, 1);
        assert_eq!(r.round_trip.unwrap().max, 80.0);
        assert_eq!(r.arrival_gap.unwrap().max, 10.0);
    }

    #[test]
    fn measurement_without_returns_is_unknown() {
        let m = Measurement::new();
        m.sent_packet(1, 1, 10_000_000, 0);
        let r = m.summary();
        assert!(r.round_trip.is_none());
        assert!(r.arrival_gap.is_none());
        assert_eq!(r.returned, 0);
        assert_eq!(r.unreturned, 1);
    }

    #[test]
    fn tail_arrival_is_matched_during_drain() {
        let m = Measurement::new();
        m.sent_packet(1, 960, 0, 0);
        assert_eq!(m.summary().unreturned, 1);
        m.received_packet(1, 960, 1_500_000_000);
        let got = m.summary();
        assert_eq!(got.unreturned, 0);
        assert_eq!(got.returned, 1);
        assert_eq!(got.round_trip.unwrap().max, 1500.0);
    }

    #[tokio::test]
    async fn run_rejects_missing_trusted_pin() {
        let err = run(
            Options {
                address: "127.0.0.1:1".into(),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err, Error::Pin(PinError::InvalidPin));
    }

    #[test]
    fn pinned_tls_cannot_accept_missing_or_mismatched_certificate() {
        let raw = b"trusted existing certificate";
        let digest = Sha256::digest(raw);
        let pin: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let want = parse_pin(&pin).unwrap();
        assert_eq!(
            verify_pinned_certs(&want, &[]),
            Err(PinError::CertificateAbsent)
        );
        assert_eq!(
            verify_pinned_certs(&want, &[b"different"]),
            Err(PinError::CertificateMismatch)
        );
        assert_eq!(verify_pinned_certs(&want, &[raw]), Ok(()));
    }

    #[test]
    fn candidate_budget_counts_distinct_candidates_across_forms() {
        let mut b = CandidateBudget::new();
        let mut sdp = String::new();
        for i in 0..MAX_REMOTE_ICE_CANDIDATE / 2 {
            sdp.push_str(&format!(
                "a=candidate:{i} 1 udp 1 192.0.2.1 {} typ host\r\n",
                1000 + i
            ));
        }
        b.admit_sdp(&sdp).unwrap();
        b.admit_sdp(&sdp).unwrap();
        for i in MAX_REMOTE_ICE_CANDIDATE / 2..MAX_REMOTE_ICE_CANDIDATE {
            b.admit(&format!(
                "candidate:{i} 1 udp 1 192.0.2.1 {} typ host",
                1000 + i
            ))
            .unwrap();
        }
        b.admit("candidate:0 1 udp 1 192.0.2.1 1000 typ host")
            .unwrap();
        assert_eq!(
            b.admit("candidate:999 1 udp 1 192.0.2.9 9 typ host"),
            Err(TooManyCandidatesError)
        );
    }

    #[test]
    fn bounded_ice_servers_deduplicates_and_caps() {
        let servers: Vec<IceServer> = (0..2 * MAX_ICE_SERVER_URLS)
            .map(|i| IceServer {
                urls: vec![
                    "stun:dup.example:3478".into(),
                    format!("turn:{i}.example:3478"),
                ],
                ..Default::default()
            })
            .collect();
        let mut seen = std::collections::HashSet::new();
        let mut total = 0;
        for s in bounded_ice_servers(&servers) {
            for u in s.urls {
                assert!(seen.insert(u));
                total += 1;
            }
        }
        assert_eq!(total, MAX_ICE_SERVER_URLS);
    }

    struct EchoMockPeer {
        events: mpsc::UnboundedSender<PeerEvent>,
    }

    impl MediaPeer for EchoMockPeer {
        fn track_id(&self) -> String {
            "connection-benchmark".into()
        }
        fn create_offer(&self) -> BoxFuture<'_, Result<String, String>> {
            Box::pin(async { Ok("v=0\r\n".into()) })
        }
        fn set_remote_answer(&self, _sdp: String) -> BoxFuture<'_, Result<(), String>> {
            let events = self.events.clone();
            Box::pin(async move {
                let _ = events.send(PeerEvent::Connected);
                let _ = events.send(PeerEvent::RemoteTrack {
                    is_audio: true,
                    track_id: "c-test".into(),
                });
                Ok(())
            })
        }
        fn add_ice_candidate(
            &self,
            _candidate: String,
            _sdp_mid: String,
            _sdp_mline_index: u16,
        ) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn handle_remote_offer(&self, _sdp: String) -> BoxFuture<'_, Result<String, String>> {
            Box::pin(async { Ok("v=0\r\n".into()) })
        }
        fn write_rtp(&self, packet: SyntheticRtpPacket) -> BoxFuture<'_, Result<(), String>> {
            let events = self.events.clone();
            Box::pin(async move {
                let _ = events.send(PeerEvent::Rtp {
                    sequence_number: packet.sequence_number,
                    timestamp: packet.timestamp,
                });
                Ok(())
            })
        }
        fn selected_candidate(&self) -> BoxFuture<'_, Option<SelectedCandidate>> {
            Box::pin(async {
                Some(SelectedCandidate {
                    protocol: "udp".into(),
                    candidate_type: "host".into(),
                })
            })
        }
        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    struct EchoMockFactory;
    impl MediaPeerFactory for EchoMockFactory {
        fn create_peer(
            &self,
            _ice_servers: Vec<IceServer>,
            events: mpsc::UnboundedSender<PeerEvent>,
        ) -> BoxFuture<'_, Result<Arc<dyn MediaPeer>, String>> {
            Box::pin(async move { Ok(Arc::new(EchoMockPeer { events }) as Arc<dyn MediaPeer>) })
        }
    }

    async fn spawn_fixture_server(
        private: bool,
        admit: bool,
        move_before_answer: bool,
    ) -> (Options, Arc<AtomicI32>) {
        let tmp = std::env::temp_dir().join(format!(
            "noxa-cb-test-{}",
            u64::from_le_bytes(random_bytes::<8>().unwrap())
        ));
        let (cert, fp) = noxa_tlscert::ensure(&tmp, None, None, &[]).unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        let server_cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(cert.chain, cert.key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let offers = Arc::new(AtomicI32::new(0));
        let offers_bg = Arc::clone(&offers);

        tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut tls) = acceptor.accept(tcp).await else {
                return;
            };
            loop {
                let Ok(frame) = read_frame_async(&mut tls).await else {
                    return;
                };
                match MessageType(frame.msg_type) {
                    MSG_AUTHENTICATE => {
                        let body = serde_json::json!({
                            "ok": admit,
                            "client_id": "c-test",
                            "authorization_model": AUTHORIZATION_MODEL_ROLES_V1,
                        });
                        let _ = write_frame_async(
                            &mut tls,
                            MSG_AUTH_RESPONSE,
                            &serde_json::to_vec(&body).unwrap(),
                        )
                        .await;
                    }
                    MSG_SERVER_INFO_QUERY => {
                        let body = serde_json::json!({
                            "echo_private": private,
                            "echo_channel_id": 7,
                            "version": "fixture",
                        });
                        let _ = write_frame_async(
                            &mut tls,
                            MSG_SERVER_INFO_RESPONSE,
                            &serde_json::to_vec(&body).unwrap(),
                        )
                        .await;
                    }
                    MSG_JOIN_CHANNEL => {
                        let body = serde_json::json!({
                            "client_id": "c-test",
                            "channel_id": 7,
                        });
                        let _ = write_frame_async(
                            &mut tls,
                            MSG_CHANNEL_JOINED,
                            &serde_json::to_vec(&body).unwrap(),
                        )
                        .await;
                    }
                    MSG_WEBRTC_OFFER => {
                        offers_bg.fetch_add(1, Ordering::SeqCst);
                        if move_before_answer {
                            let ev = serde_json::json!({
                                "type": "user_moved",
                                "data": {"client_id": "c-test", "channel_id": 9},
                            });
                            let _ = write_frame_async(
                                &mut tls,
                                MSG_EVENT,
                                &serde_json::to_vec(&ev).unwrap(),
                            )
                            .await;
                            let ans = serde_json::json!({"sdp": "must not be accepted"});
                            let _ = write_frame_async(
                                &mut tls,
                                MSG_WEBRTC_ANSWER,
                                &serde_json::to_vec(&ans).unwrap(),
                            )
                            .await;
                            continue;
                        }
                        let ans = serde_json::json!({
                            "sdp": "v=0\r\na=candidate:1 1 udp 1 127.0.0.1 9999 typ host\r\n"
                        });
                        let _ = write_frame_async(
                            &mut tls,
                            MSG_WEBRTC_ANSWER,
                            &serde_json::to_vec(&ans).unwrap(),
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        });

        (
            Options {
                address: addr,
                fingerprint: fp,
                server_password: String::new(),
            },
            offers,
        )
    }

    #[tokio::test]
    async fn benchmark_local_round_trip_with_mock_peer() {
        let (options, offers) = spawn_fixture_server(true, true, false).await;
        let result = run_with_peer(
            options,
            None,
            Duration::from_millis(200),
            Duration::from_millis(50),
            &EchoMockFactory,
        )
        .await
        .unwrap();
        assert_eq!(offers.load(Ordering::SeqCst), 1);
        assert!(result.sent >= 5);
        assert_eq!(result.returned, result.sent);
        assert!(result.round_trip.is_some());
        assert_eq!(result.protocol, "udp");
        assert_eq!(result.server_version, "fixture");
    }

    #[tokio::test]
    async fn benchmark_rejects_unsafe_server_before_media() {
        for (private, admit, mismatch) in [
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            let (mut options, offers) = spawn_fixture_server(private, admit, false).await;
            if mismatch {
                options.fingerprint = "00".repeat(32);
            }
            assert!(run(options, None).await.is_err());
            assert_eq!(offers.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn validate_echo_frame_detects_membership_changes() {
        let kicked = Frame::new(
            MSG_EVENT.raw(),
            br#"{"type":"kicked","data":{"client_id":"c-1"}}"#.to_vec(),
        );
        assert_eq!(
            validate_echo_frame(&kicked, "c-1", 7)
                .unwrap_err()
                .to_string(),
            "benchmark left private Echo Test"
        );
        assert!(validate_echo_frame(&kicked, "c-other", 7).is_ok());

        let deleted_list = Frame::new(
            MSG_EVENT.raw(),
            br#"{"type":"channel_deleted","data":{"channel_ids":[5,7,9]}}"#.to_vec(),
        );
        assert_eq!(
            validate_echo_frame(&deleted_list, "c-1", 7)
                .unwrap_err()
                .to_string(),
            "private Echo Test was removed"
        );

        let bad_json = Frame::new(MSG_EVENT.raw(), b"{bad".to_vec());
        assert_eq!(
            validate_echo_frame(&bad_json, "c-1", 7)
                .unwrap_err()
                .to_string(),
            "invalid membership event"
        );

        let empty_snap = Frame::new(
            MSG_SNAPSHOT.raw(),
            serde_json::to_vec(&TreeSnapshot::default()).unwrap(),
        );
        assert_eq!(
            validate_echo_frame(&empty_snap, "c-1", 7)
                .unwrap_err()
                .to_string(),
            "benchmark no longer in private Echo Test"
        );
    }

    #[tokio::test]
    async fn benchmark_rejects_move_while_waiting_for_answer() {
        let (options, _) = spawn_fixture_server(true, true, true).await;
        let err = run_with_peer(
            options,
            None,
            Duration::from_millis(200),
            Duration::from_millis(50),
            &EchoMockFactory,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("left private Echo Test"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn wire_types_accept_go_json_null_slices() {
        let auth: WireAuthResponse = serde_json::from_slice(
            br#"{"ok":true,"client_id":"c-1","authorization_model":"roles-v1","ice_servers":null}"#,
        )
        .unwrap();
        assert!(auth.ice_servers.is_empty());

        let auth_urls: WireAuthResponse = serde_json::from_slice(
            br#"{"ok":true,"client_id":"c-1","authorization_model":"roles-v1","ice_servers":[{"urls":null}]}"#,
        )
        .unwrap();
        assert_eq!(auth_urls.ice_servers.len(), 1);
        assert!(auth_urls.ice_servers[0].urls.is_empty());

        let deleted_null = Frame::new(
            MSG_EVENT.raw(),
            br#"{"type":"channel_deleted","data":{"channel_id":9,"channel_ids":null}}"#.to_vec(),
        );
        assert!(validate_echo_frame(&deleted_null, "c-1", 7).is_ok());

        let null_snap = Frame::new(
            MSG_SNAPSHOT.raw(),
            br#"{"root_channels":null,"unassigned_clients":null}"#.to_vec(),
        );
        assert_eq!(
            validate_echo_frame(&null_snap, "c-1", 7)
                .unwrap_err()
                .to_string(),
            "benchmark no longer in private Echo Test"
        );

        let present_snap = Frame::new(
            MSG_SNAPSHOT.raw(),
            br#"{"root_channels":[{"ChannelID":7,"ParentID":0,"Name":"Echo","Topic":"","OrderIndex":0,"ChannelType":0,"MaxClients":0,"ClientCount":1,"HasIcon":false,"HasPassword":false,"Recording":false,"OpusBitrate":0,"OpusFEC":false,"OpusDTX":false,"OpusStereo":false,"SlowModeSeconds":0,"Description":"","TextOnly":false,"SystemKind":"","children":null,"clients":[{"is_guest":true,"roles":null,"client_id":"c-1","unique_id":"u-1","nickname":"Bench","channel_id":7,"is_speaking":false}]}],"unassigned_clients":null}"#.to_vec(),
        );
        assert!(validate_echo_frame(&present_snap, "c-1", 7).is_ok());
    }

    #[tokio::test]
    async fn early_connected_before_wait_never_deadlocks() {
        struct EarlyConnectedPeer {
            events: mpsc::UnboundedSender<PeerEvent>,
        }
        impl MediaPeer for EarlyConnectedPeer {
            fn track_id(&self) -> String {
                "connection-benchmark".into()
            }
            fn create_offer(&self) -> BoxFuture<'_, Result<String, String>> {
                // Emit Connected even before set_remote_answer or ev_task spawn.
                let _ = self.events.send(PeerEvent::Connected);
                Box::pin(async { Ok("v=0\r\n".into()) })
            }
            fn set_remote_answer(&self, _sdp: String) -> BoxFuture<'_, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
            fn add_ice_candidate(
                &self,
                _: String,
                _: String,
                _: u16,
            ) -> BoxFuture<'_, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
            fn handle_remote_offer(&self, _: String) -> BoxFuture<'_, Result<String, String>> {
                Box::pin(async { Ok("v=0\r\n".into()) })
            }
            fn write_rtp(&self, packet: SyntheticRtpPacket) -> BoxFuture<'_, Result<(), String>> {
                let events = self.events.clone();
                Box::pin(async move {
                    let _ = events.send(PeerEvent::Rtp {
                        sequence_number: packet.sequence_number,
                        timestamp: packet.timestamp,
                    });
                    Ok(())
                })
            }
            fn selected_candidate(&self) -> BoxFuture<'_, Option<SelectedCandidate>> {
                Box::pin(async { None })
            }
            fn close(&self) -> BoxFuture<'_, ()> {
                Box::pin(async {})
            }
        }
        struct EarlyFactory;
        impl MediaPeerFactory for EarlyFactory {
            fn create_peer(
                &self,
                _ice_servers: Vec<IceServer>,
                events: mpsc::UnboundedSender<PeerEvent>,
            ) -> BoxFuture<'_, Result<Arc<dyn MediaPeer>, String>> {
                Box::pin(async move {
                    Ok(Arc::new(EarlyConnectedPeer { events }) as Arc<dyn MediaPeer>)
                })
            }
        }

        let (options, _) = spawn_fixture_server(true, true, false).await;
        // Warm up one-time binary fingerprint before starting the 15s assertion timeout.
        let _ = tokio::task::spawn_blocking(noxa_version::short).await;
        let res = tokio::time::timeout(
            Duration::from_secs(15),
            run_with_peer(
                options,
                None,
                Duration::from_millis(80),
                Duration::from_millis(20),
                &EarlyFactory,
            ),
        )
        .await
        .expect("early Connected must not deadlock")
        .unwrap();
        assert!(res.sent >= 1);
    }

    #[tokio::test]
    async fn mid_send_privacy_guard_cancels_even_during_write_rtp() {
        use std::sync::atomic::AtomicBool;

        let tmp = std::env::temp_dir().join(format!(
            "noxa-cb-cancel-{}",
            u64::from_le_bytes(random_bytes::<8>().unwrap())
        ));
        let (cert, fp) = noxa_tlscert::ensure(&tmp, None, None, &[]).unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        let server_cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(cert.chain, cert.key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let first_write_started = Arc::new(tokio::sync::Notify::new());
        let first_write_started_bg = Arc::clone(&first_write_started);

        tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut tls) = acceptor.accept(tcp).await else {
                return;
            };
            let mut info_queries = 0usize;
            loop {
                let Ok(frame) = read_frame_async(&mut tls).await else {
                    return;
                };
                match MessageType(frame.msg_type) {
                    MSG_AUTHENTICATE => {
                        let body = serde_json::json!({
                            "ok": true,
                            "client_id": "c-test",
                            "authorization_model": AUTHORIZATION_MODEL_ROLES_V1,
                        });
                        let _ = write_frame_async(
                            &mut tls,
                            MSG_AUTH_RESPONSE,
                            &serde_json::to_vec(&body).unwrap(),
                        )
                        .await;
                    }
                    MSG_SERVER_INFO_QUERY => {
                        info_queries += 1;
                        let body = serde_json::json!({
                            "echo_private": true,
                            "echo_channel_id": 7,
                            "version": "fixture",
                        });
                        let _ = write_frame_async(
                            &mut tls,
                            MSG_SERVER_INFO_RESPONSE,
                            &serde_json::to_vec(&body).unwrap(),
                        )
                        .await;
                        if info_queries == 2 {
                            // Wait until the benchmark is actively inside write_rtp,
                            // then emit user_moved so cancellation arrives while not
                            // parked on sleep.
                            first_write_started_bg.notified().await;
                            let ev = serde_json::json!({
                                "type": "user_moved",
                                "data": {"client_id": "c-test", "channel_id": 99},
                            });
                            let _ = write_frame_async(
                                &mut tls,
                                MSG_EVENT,
                                &serde_json::to_vec(&ev).unwrap(),
                            )
                            .await;
                        }
                    }
                    MSG_JOIN_CHANNEL => {
                        let body = serde_json::json!({
                            "client_id": "c-test",
                            "channel_id": 7,
                        });
                        let _ = write_frame_async(
                            &mut tls,
                            MSG_CHANNEL_JOINED,
                            &serde_json::to_vec(&body).unwrap(),
                        )
                        .await;
                    }
                    MSG_WEBRTC_OFFER => {
                        let ans = serde_json::json!({"sdp": "v=0\r\n"});
                        let _ = write_frame_async(
                            &mut tls,
                            MSG_WEBRTC_ANSWER,
                            &serde_json::to_vec(&ans).unwrap(),
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        });

        struct SlowWritePeer {
            events: mpsc::UnboundedSender<PeerEvent>,
            started: Arc<tokio::sync::Notify>,
            writes: Arc<AtomicI32>,
            closed: Arc<AtomicBool>,
        }
        impl MediaPeer for SlowWritePeer {
            fn track_id(&self) -> String {
                "connection-benchmark".into()
            }
            fn create_offer(&self) -> BoxFuture<'_, Result<String, String>> {
                Box::pin(async { Ok("v=0\r\n".into()) })
            }
            fn set_remote_answer(&self, _: String) -> BoxFuture<'_, Result<(), String>> {
                let events = self.events.clone();
                Box::pin(async move {
                    let _ = events.send(PeerEvent::Connected);
                    Ok(())
                })
            }
            fn add_ice_candidate(
                &self,
                _: String,
                _: String,
                _: u16,
            ) -> BoxFuture<'_, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
            fn handle_remote_offer(&self, _: String) -> BoxFuture<'_, Result<String, String>> {
                Box::pin(async { Ok("v=0\r\n".into()) })
            }
            fn write_rtp(&self, _: SyntheticRtpPacket) -> BoxFuture<'_, Result<(), String>> {
                let started = Arc::clone(&self.started);
                let writes = Arc::clone(&self.writes);
                Box::pin(async move {
                    writes.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    // Slow write: privacy guard cancellation arrives while inside write_rtp.
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    Ok(())
                })
            }
            fn selected_candidate(&self) -> BoxFuture<'_, Option<SelectedCandidate>> {
                Box::pin(async { None })
            }
            fn close(&self) -> BoxFuture<'_, ()> {
                let closed = Arc::clone(&self.closed);
                Box::pin(async move {
                    closed.store(true, Ordering::SeqCst);
                })
            }
        }
        struct SlowWriteFactory {
            started: Arc<tokio::sync::Notify>,
            writes: Arc<AtomicI32>,
            closed: Arc<AtomicBool>,
        }
        impl MediaPeerFactory for SlowWriteFactory {
            fn create_peer(
                &self,
                _: Vec<IceServer>,
                events: mpsc::UnboundedSender<PeerEvent>,
            ) -> BoxFuture<'_, Result<Arc<dyn MediaPeer>, String>> {
                let started = Arc::clone(&self.started);
                let writes = Arc::clone(&self.writes);
                let closed = Arc::clone(&self.closed);
                Box::pin(async move {
                    Ok(Arc::new(SlowWritePeer {
                        events,
                        started,
                        writes,
                        closed,
                    }) as Arc<dyn MediaPeer>)
                })
            }
        }

        let writes = Arc::new(AtomicI32::new(0));
        let closed = Arc::new(AtomicBool::new(false));
        let factory = SlowWriteFactory {
            started: first_write_started,
            writes: Arc::clone(&writes),
            closed: Arc::clone(&closed),
        };
        // Warm up one-time binary fingerprint before starting the 15s assertion timeout.
        let _ = tokio::task::spawn_blocking(noxa_version::short).await;
        let err = tokio::time::timeout(
            Duration::from_secs(15),
            run_with_peer(
                Options {
                    address: addr,
                    fingerprint: fp,
                    server_password: String::new(),
                },
                None,
                Duration::from_secs(10),
                Duration::from_secs(1),
                &factory,
            ),
        )
        .await
        .expect("must abort immediately on mid-send move")
        .unwrap_err();
        assert!(
            err.to_string().contains("left private Echo Test"),
            "unexpected err: {err}"
        );
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        assert!(closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn dropping_benchmark_future_aborts_tasks_and_closes_peer() {
        use std::sync::atomic::AtomicBool;

        let tmp = std::env::temp_dir().join(format!(
            "noxa-cb-drop-{}",
            u64::from_le_bytes(random_bytes::<8>().unwrap())
        ));
        let (cert, fp) = noxa_tlscert::ensure(&tmp, None, None, &[]).unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        let server_cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(cert.chain, cert.key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let (eof_tx, eof_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut tls) = acceptor.accept(tcp).await else {
                return;
            };
            loop {
                let Ok(frame) = read_frame_async(&mut tls).await else {
                    let _ = eof_tx.send(());
                    return;
                };
                match MessageType(frame.msg_type) {
                    MSG_AUTHENTICATE => {
                        let body = serde_json::json!({
                            "ok": true,
                            "client_id": "c-test",
                            "authorization_model": AUTHORIZATION_MODEL_ROLES_V1,
                        });
                        let _ = write_frame_async(
                            &mut tls,
                            MSG_AUTH_RESPONSE,
                            &serde_json::to_vec(&body).unwrap(),
                        )
                        .await;
                    }
                    MSG_SERVER_INFO_QUERY => {
                        let body = serde_json::json!({
                            "echo_private": true,
                            "echo_channel_id": 7,
                            "version": "fixture",
                        });
                        let _ = write_frame_async(
                            &mut tls,
                            MSG_SERVER_INFO_RESPONSE,
                            &serde_json::to_vec(&body).unwrap(),
                        )
                        .await;
                    }
                    MSG_JOIN_CHANNEL => {
                        let body = serde_json::json!({
                            "client_id": "c-test",
                            "channel_id": 7,
                        });
                        let _ = write_frame_async(
                            &mut tls,
                            MSG_CHANNEL_JOINED,
                            &serde_json::to_vec(&body).unwrap(),
                        )
                        .await;
                    }
                    MSG_WEBRTC_OFFER => {
                        let ans = serde_json::json!({"sdp": "v=0\r\n"});
                        let _ = write_frame_async(
                            &mut tls,
                            MSG_WEBRTC_ANSWER,
                            &serde_json::to_vec(&ans).unwrap(),
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        });

        struct StallingPeer {
            _events: mpsc::UnboundedSender<PeerEvent>,
            answered: Mutex<Option<oneshot::Sender<()>>>,
            closed: Arc<AtomicBool>,
        }
        impl MediaPeer for StallingPeer {
            fn track_id(&self) -> String {
                "connection-benchmark".into()
            }
            fn create_offer(&self) -> BoxFuture<'_, Result<String, String>> {
                Box::pin(async { Ok("v=0\r\n".into()) })
            }
            fn set_remote_answer(&self, _: String) -> BoxFuture<'_, Result<(), String>> {
                // Never sends Connected, so run_inner parks after spawning ev_task and sig_task.
                Box::pin(async {
                    if let Some(tx) = self.answered.lock().await.take() {
                        let _ = tx.send(());
                    }
                    Ok(())
                })
            }
            fn add_ice_candidate(
                &self,
                _: String,
                _: String,
                _: u16,
            ) -> BoxFuture<'_, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
            fn handle_remote_offer(&self, _: String) -> BoxFuture<'_, Result<String, String>> {
                Box::pin(async { Ok("v=0\r\n".into()) })
            }
            fn write_rtp(&self, _: SyntheticRtpPacket) -> BoxFuture<'_, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
            fn selected_candidate(&self) -> BoxFuture<'_, Option<SelectedCandidate>> {
                Box::pin(async { None })
            }
            fn close(&self) -> BoxFuture<'_, ()> {
                let closed = Arc::clone(&self.closed);
                Box::pin(async move {
                    closed.store(true, Ordering::SeqCst);
                })
            }
        }
        struct StallingFactory {
            answered: Arc<Mutex<Option<oneshot::Sender<()>>>>,
            closed: Arc<AtomicBool>,
        }
        impl MediaPeerFactory for StallingFactory {
            fn create_peer(
                &self,
                _: Vec<IceServer>,
                events: mpsc::UnboundedSender<PeerEvent>,
            ) -> BoxFuture<'_, Result<Arc<dyn MediaPeer>, String>> {
                let answered = Arc::clone(&self.answered);
                let closed = Arc::clone(&self.closed);
                Box::pin(async move {
                    let tx = answered.lock().await.take();
                    Ok(Arc::new(StallingPeer {
                        _events: events,
                        answered: Mutex::new(tx),
                        closed,
                    }) as Arc<dyn MediaPeer>)
                })
            }
        }

        let (answered_tx, answered_rx) = oneshot::channel::<()>();
        let closed = Arc::new(AtomicBool::new(false));
        let factory = StallingFactory {
            answered: Arc::new(Mutex::new(Some(answered_tx))),
            closed: Arc::clone(&closed),
        };
        {
            let run_fut = run_with_peer(
                Options {
                    address: addr,
                    fingerprint: fp,
                    server_password: String::new(),
                },
                None,
                Duration::from_secs(5),
                Duration::from_secs(1),
                &factory,
            );
            tokio::pin!(run_fut);
            tokio::select! {
                res = &mut run_fut => panic!("unexpected early completion: {res:?}"),
                () = async {
                    answered_rx.await.unwrap();
                    // Allow ev_task and sig_task to spawn and park on wait_or_cancel.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                } => {}
            }
            // Dropping `run_fut` here simulates outer timeout / caller cancellation.
        }

        // Server must observe EOF because sig_task was aborted on drop, and
        // peer.close() must have been triggered.
        tokio::time::timeout(Duration::from_secs(2), eof_rx)
            .await
            .expect("sig_task leaked TLS socket on drop")
            .unwrap();
        for _ in 0..50 {
            if closed.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(closed.load(Ordering::SeqCst), "peer was not closed on drop");
    }
}
