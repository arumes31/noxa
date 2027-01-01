//! Control-channel connection manager: TLS 1.3 + TOFU dialing, v2 bound
//! authentication, PoW challenge solving, session resume & update handover,
//! bounded send queue, progress-aware read loop, heartbeat / fast-heartbeat,
//! per-reply-type request correlation & drain abandonment, and event fan-out
//! (port of `client/conn.go` and `client/conn_probe.go`).

use std::collections::HashMap;
use std::fmt;
use std::io::{self, ErrorKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use noxa_netproto::DeviceInfo;
use noxa_netproto::{
    AUTH_CHALLENGE_SCHEME_V2, AUTHORIZATION_MODEL_ROLES_V1, AuthChallenge, AuthResponse,
    AuthSignature, Authenticate, CAPABILITY_AUDIO_STATE, CAPABILITY_CONVERSATION_ACTIVITY,
    CAPABILITY_DEVICES, CAPABILITY_DM_DEVICES, CAPABILITY_FAST_HEARTBEAT, CAPABILITY_HANDOVER,
    CAPABILITY_INGRESS_SHIELD, CAPABILITY_LINK_PREVIEW, CAPABILITY_LOBBY_PRIVACY,
    CAPABILITY_MANAGED_RELAY, CAPABILITY_NATIVE_MEDIA_PEER, CAPABILITY_OLM_ADMISSION,
    CAPABILITY_OLM_DIRECTORY, CAPABILITY_SPOKEN_NAMES, CAPABILITY_STREAM_CODEC,
    CAPABILITY_STREAM_CODEC_REFRESH, CAPABILITY_STREAM_DIAGNOSTICS, CAPABILITY_STREAM_HEVC,
    CAPABILITY_STREAM_RECEIVER_RECOVERY, CAPABILITY_STREAM_SOURCE_QUALITY,
    CAPABILITY_STREAM_VIDEO_QUALITY, CAPABILITY_VOICE_TELEMETRY, CAPABILITY_WEB_LOGIN,
    CLIENT_FEATURE_BOUND_LOGIN, CLIENT_FEATURE_BUSY, CLIENT_FEATURE_FAST_HEARTBEAT,
    CLIENT_FEATURE_GOODBYE, CLIENT_FEATURE_HANDOVER, CLIENT_FEATURE_POW, CLIENT_FEATURE_RESUME,
    CLIENT_FEATURE_RETRY_HINT, CONTROL_CLOSE_EOF, CONTROL_CLOSE_FRAME_TOO_LARGE,
    CONTROL_CLOSE_LOCAL, CONTROL_CLOSE_PROTOCOL_ERROR, CONTROL_CLOSE_READ_ERROR,
    CONTROL_CLOSE_READ_TIMEOUT, CONTROL_CLOSE_REQUEST_DRAIN_TIMEOUT, CONTROL_CLOSE_REQUEST_TIMEOUT,
    CONTROL_CLOSE_UNEXPECTED_EOF, CONTROL_CLOSE_WRITE_ERROR, CONTROL_CLOSE_WRITE_TIMEOUT,
    ControlCloseReason, Error as ProtoError, FAST_HEARTBEAT_INTERVAL, Frame, GOODBYE_REASON_UPDATE,
    Goodbye, IceServer, KeyPublish, MAX_FRAME_SIZE, MAX_PAYLOAD_SIZE, MSG_AUTH_CHALLENGE,
    MSG_AUTH_RESPONSE, MSG_AUTH_SIGNATURE, MSG_AUTHENTICATE, MSG_AVATAR_DATA, MSG_AVATAR_GET,
    MSG_CHANNEL_ICON_GET, MSG_CHANNEL_INVITE_REQUEST, MSG_CHANNEL_INVITE_RESULT, MSG_CHANNEL_KEY,
    MSG_CHANNEL_SUBSCRIBE, MSG_CHAT_BROADCAST, MSG_CHAT_KEY_BUNDLE, MSG_CLIENT_INFO_QUERY,
    MSG_CONVERSATION_REQUEST, MSG_DEVICE_EVENT, MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT,
    MSG_EMOJI_GET, MSG_ERROR, MSG_EVENT, MSG_FILE_LINK_RESPONSE, MSG_FILE_TRANSFER_INIT_RESPONSE,
    MSG_GOODBYE, MSG_HANDOVER_COMMIT, MSG_ICE_CANDIDATE, MSG_JOIN_CHANNEL, MSG_KEY_PUBLISH,
    MSG_KEY_RESPONSE, MSG_LINK_PREVIEW_REQUEST, MSG_MEDIA_LIMITS_CHANGED, MSG_PING,
    MSG_POLL_REQUEST, MSG_PONG, MSG_POW_CHALLENGE, MSG_RELAY_REQUEST, MSG_RELAY_RESPONSE,
    MSG_ROLE_CHANNEL_CHANGE, MSG_SERVER_BANNER_GET, MSG_SERVER_ICON_GET, MSG_SERVER_INFO_QUERY,
    MSG_SERVER_RULES, MSG_SNAPSHOT, MSG_SPOKEN_NAME_GET, MSG_SUBSCRIPTION_STATE,
    MSG_WEBHOOK_REQUEST, MSG_WEBHOOK_RESULT, MSG_WEBRTC_OFFER, MediaLimits, MessageType, Ping,
    Pong, PowChallenge, REASON_HANDOVER_UNAVAILABLE, REASON_NO_SERVER_BINDING, REASON_SERVER_BUSY,
    RelayResponse, ServerRules, WireEncode, decode, encode, normalize_display_name,
    parse_restarting_reason, solve_pow,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};
use zeroize::Zeroizing;

use crate::e2ee::{
    MediaKeyRequest, ScopeKeyStore, is_olm_doorbell, media_e2ee_supported, open_scope,
    signed_e2e_key_record, unseal_channel_key,
};
use crate::identity::Identity;
use crate::ratchet::ratchet_binding_for;
use crate::security::download::DownloadHistory;
use crate::security::srv::{SrvLookupFn, default_srv_lookup, resolve_server_addresses};
use crate::tofu::{KnownServers, TofuError, normalize_server_addr};

use super::media_control::{
    MediaRoster, decode_media_limits_changed, has_complete_auth_media_limits, is_roster_event,
    spawn_relay_renewal_loop,
};
use super::private_calls::is_private_call_read;
use super::session_control::is_shield_read;
use super::stream_diag::is_stream_diagnostics_read;
use super::transport_probe::{
    DEFAULT_DIAL_TIMEOUT, DEFAULT_QUIC_HEAD_START, DialedStream, PinnedDialResult, QuicDialer,
    TransportKind, dial_pinned, read_failure_summary,
};

// --- Constants matching client/conn.go ---

pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(45);
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_REQUEST_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
pub const FAST_READ_TIMEOUT: Duration = Duration::from_secs(10);
pub const MIN_UPLOAD_BYTES_PER_SECOND: usize = 4096;
pub const GOODBYE_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
pub const POW_SOLVE_TIMEOUT: Duration = Duration::from_secs(45);

/// Defensive upper bounds (memory DoS protection).
pub const SEND_QUEUE_CAPACITY: usize = 256;
pub const MAX_PENDING_REQUESTS: usize = 128;
pub const MAX_REQUEST_GATES: usize = 256;

/// Reserved synthetic gate key used to serialize relay lease publication.
pub(crate) const RELAY_GATE_ID: MessageType = MessageType(65_530);

/// Error message when a server does not support v2 bound login challenges.
pub const ERR_SERVER_LOGIN_OUTDATED: &str = "this server needs an update: it does not support secure sign-in; ask the administrator to update the server";

/// Global flag set once the process quits to restart into an update so
/// goodbyes report `update` (`quitForUpdate`).
static QUIT_FOR_UPDATE: AtomicBool = AtomicBool::new(false);

/// Marks whether the process is shutting down to apply an update.
pub fn set_quit_for_update(updating: bool) {
    QUIT_FOR_UPDATE.store(updating, Ordering::SeqCst);
}

/// Reports whether the process is shutting down to apply an update.
#[must_use]
pub fn is_quit_for_update() -> bool {
    QUIT_FOR_UPDATE.load(Ordering::SeqCst)
}

/// Receives backend runtime events (`eventSink`).
pub trait EventSink: Send + Sync {
    fn emit(&self, name: &str, payload: Value);
}

/// Debug-console frame record (`frameSummary`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameSummary {
    pub dir: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub payload: String,
    pub at: i64,
}

/// Current transport security summary (`securitySnapshot`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecuritySnapshot {
    pub tls_used: bool,
    pub fingerprint: String,
    pub new_server: bool,
}

/// Peer certificate validity window retained for clock-skew advisories
/// (`certificateValiditySnapshot`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CertificateValiditySnapshot {
    pub not_before: Option<SystemTime>,
    pub not_after: Option<SystemTime>,
    pub trusted: bool,
}

/// Negotiated server capabilities from `AuthResponse.capabilities`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConnCapabilities {
    pub audio_state: bool,
    pub lobby_privacy: bool,
    pub voice_telemetry: bool,
    pub stream_video_quality: bool,
    pub stream_diagnostics: bool,
    pub stream_source_quality: bool,
    pub stream_codec: bool,
    pub stream_hevc: bool,
    pub stream_codec_refresh: bool,
    pub stream_receiver_recovery: bool,
    pub conversation_activity: bool,
    pub handover: bool,
    pub fast_heartbeat: bool,
    pub devices: bool,
    pub web_login: bool,
    pub link_preview: bool,
    pub spoken_names: bool,
    pub shield: bool,
    pub dm_devices: bool,
    pub olm: bool,
    pub media_e2ee: bool,
    pub native_media_peer: bool,
    pub managed_relay: bool,
}

/// Atomic snapshot of connection identity, transport, and capability state.
#[derive(Debug, Clone, Default)]
pub struct SessionSnapshot {
    pub connected: bool,
    pub epoch: u64,
    pub addr: String,
    pub client_id: String,
    pub unique_id: String,
    pub device_id: String,
    pub nickname: String,
    pub display_name: String,
    pub is_guest: bool,
    pub keyless: bool,
    pub authorization_model: String,
    pub managed_relay: bool,
    pub recommended_version: String,
    pub tls_used: bool,
    pub fingerprint: String,
    pub new_server: bool,
    pub supports_devices: bool,
    pub supports_web_login: bool,
    pub caps: ConnCapabilities,
}

/// Atomic snapshot of the active control connection's data-port target
/// parameters (`ftTarget` in `client/file_transfer_control.go`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferTargetSnapshot {
    pub remote_addr: String,
    pub tls_used: bool,
    pub fingerprint: String,
    pub peer_certificate_der: Vec<u8>,
    pub transfer_epoch: u64,
    pub control_epoch: u64,
}

/// Authenticated `(addr, fingerprint, x25519_public_key)` namespace retained
/// across disconnects so offline outbox staging remains bound to the server
/// (`chatOutboxServer` in `client/chat_outbox.go`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxServerBinding {
    pub addr: String,
    pub fingerprint: String,
    pub public_key: [u8; 32],
}

/// Tracks active data-port transfer cancellation handles for one `ConnManager`
/// (`transferRegistry` in `client/files.go`).
#[derive(Default)]
struct TransferRegistryInner {
    next: u64,
    entries: HashMap<u64, (String, watch::Sender<bool>)>,
}

/// Per-key progress throttling state (`transferProgressReporter` in `client/files.go`).
#[derive(Default)]
struct TransferProgressState {
    at: Option<Instant>,
    transferred: i64,
}

/// Structured error returned by connection and request APIs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnError {
    NotConnected,
    Closed,
    Io(String),
    Tls(String),
    Transport(String),
    Tofu(TofuError),
    Timeout(String),
    PendingRequestExists(MessageType),
    TooManyPendingRequests,
    SendQueueFull,
    Protocol(String),
    Server(ProtoError),
    AuthRejected(String),
}

impl ConnError {
    /// Reports whether this error is a fail-closed TOFU/trust-store error.
    #[must_use]
    pub fn is_trust_terminal(&self) -> bool {
        matches!(
            self,
            Self::Tofu(TofuError::FingerprintMismatch | TofuError::Unavailable(_))
        )
    }

    /// Reports whether this error is specifically a TLS fingerprint mismatch.
    #[must_use]
    pub fn is_fingerprint_mismatch(&self) -> bool {
        matches!(self, Self::Tofu(TofuError::FingerprintMismatch))
    }

    /// Reports whether this error is specifically a trust-store unavailability error.
    #[must_use]
    pub fn is_trust_store_unavailable(&self) -> bool {
        matches!(self, Self::Tofu(TofuError::Unavailable(_)))
    }
}

impl fmt::Display for ConnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConnected => f.write_str("not connected"),
            Self::Closed => f.write_str("connection closed"),
            Self::Io(msg) | Self::Tls(msg) | Self::Transport(msg) | Self::Protocol(msg) => {
                f.write_str(msg)
            }
            Self::Tofu(err) => err.fmt(f),
            Self::Timeout(msg) => f.write_str(msg),
            Self::PendingRequestExists(reply) => {
                write!(f, "previous request still pending for {reply}")
            }
            Self::TooManyPendingRequests => f.write_str("too many pending control requests"),
            Self::SendQueueFull => f.write_str("control send queue full"),
            Self::Server(err) => {
                if err.message.is_empty() {
                    f.write_str("server error")
                } else {
                    f.write_str(&err.message)
                }
            }
            Self::AuthRejected(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for ConnError {}

/// Callback signing a v2 login challenge bound to `server_binding`
/// (`challengeSigner`).
pub type ChallengeSigner =
    Arc<dyn Fn(&str, &[u8]) -> Result<(Vec<u8>, String), String> + Send + Sync>;

/// Callback invoked when the server holds an update handover login in standby;
/// returning `true` commits the handover (`handoverBegin`).
pub type HandoverBeginFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Callback returning the user's current `hide_lobby_presence` preference.
pub type LobbyPrivacyPrefFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Callback returning whether QUIC is disabled by user settings.
pub type QuicDisabledFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Builds a [`ChallengeSigner`] for `id` using `noxa_auth::sign_login_challenge`
/// (`loginSigner`).
#[must_use]
pub fn login_signer(id: Identity) -> ChallengeSigner {
    Arc::new(move |server_binding: &str, challenge: &[u8]| {
        let sig = noxa_auth::sign_login_challenge(&id.private_key, server_binding, challenge)
            .map_err(|e| e.to_string())?;
        Ok((sig.to_vec(), id.public_key.clone()))
    })
}

/// Answers a login challenge strictly under [`AUTH_CHALLENGE_SCHEME_V2`] bound
/// to `server_binding` (`answerChallenge`).
pub fn answer_challenge(
    ch: &AuthChallenge,
    server_binding: &str,
    signer: &ChallengeSigner,
) -> Result<(Vec<u8>, String), String> {
    if ch.scheme != AUTH_CHALLENGE_SCHEME_V2 {
        return Err(ERR_SERVER_LOGIN_OUTDATED.to_owned());
    }
    signer(server_binding, &ch.challenge)
}

/// Reports login refusals that retrying cannot fix (`loginReasonTerminal`).
#[must_use]
pub fn login_reason_terminal(reason: &str) -> bool {
    reason == ERR_SERVER_LOGIN_OUTDATED
        || reason == noxa_auth::Error::UnsafeChallenge.to_string()
        || reason == noxa_auth::Error::NoServerBinding.to_string()
}

/// Reports login refusals that a later attempt may overcome (`loginReasonRetryable`).
#[must_use]
pub fn login_reason_retryable(reason: &str) -> bool {
    if reason == "internal error"
        || reason == "too many failed logins, try again later"
        || reason == REASON_SERVER_BUSY
    {
        return true;
    }
    parse_restarting_reason(reason).is_some()
}

/// Formats the UI connection security string (`connectionSecurity`).
#[must_use]
pub fn connection_security(tls_used: bool, fingerprint: &str, new_server: bool) -> String {
    if !tls_used {
        return "PLAINTEXT — traffic is NOT encrypted".to_owned();
    }
    if new_server {
        return format!("TLS (new server fingerprint pinned: {fingerprint})");
    }
    format!("TLS (fingerprint {fingerprint})")
}

/// Solves an anti-raid PoW challenge with [`POW_SOLVE_TIMEOUT`] deadline
/// (`solvePowChallenge`).
pub fn solve_pow_challenge(ch: &PowChallenge) -> Option<u64> {
    let deadline = Instant::now() + POW_SOLVE_TIMEOUT;
    solve_pow(ch, || Instant::now() >= deadline)
}

/// Reports whether a request's timeout may abandon/drain without closing the
/// transport (`canDrainRequest` plus typed read helpers).
#[must_use]
pub fn can_drain_request(send: MessageType, payload: &[u8]) -> bool {
    let always_drainable = matches!(
        send,
        MSG_LINK_PREVIEW_REQUEST
            | MSG_RELAY_REQUEST
            | MSG_AVATAR_GET
            | MSG_CLIENT_INFO_QUERY
            | MSG_SERVER_INFO_QUERY
            | MSG_SERVER_ICON_GET
            | MSG_SERVER_BANNER_GET
            | MSG_CHANNEL_ICON_GET
            | MSG_EMOJI_GET
            | MSG_SPOKEN_NAME_GET
    );
    always_drainable
        || is_poll_read(send, payload)
        || is_conversation_read(send, payload)
        || is_private_call_read(send, payload)
        || is_stream_diagnostics_read(send, payload)
        || is_shield_read(send, payload)
}

/// Reports whether a frame payload is a read-only poll query (`isPollRead`).
#[must_use]
pub fn is_poll_read(kind: MessageType, payload: &[u8]) -> bool {
    if kind != MSG_POLL_REQUEST {
        return false;
    }
    serde_json::from_slice::<Value>(payload)
        .ok()
        .and_then(|v| v.get("action").and_then(Value::as_str).map(|a| a == "get"))
        .unwrap_or(false)
}

/// Reports whether a frame payload is a read-only conversation query
/// (`isConversationRead`).
#[must_use]
pub fn is_conversation_read(kind: MessageType, payload: &[u8]) -> bool {
    if kind != MSG_CONVERSATION_REQUEST {
        return false;
    }
    serde_json::from_slice::<Value>(payload)
        .ok()
        .and_then(|v| {
            v.get("action")
                .and_then(Value::as_str)
                .map(|a| matches!(a, "list" | "get" | "history"))
        })
        .unwrap_or(false)
}

/// Sensitive frame types whose payloads are always redacted in debug telemetry
/// (`teeFrameIfEnabled`).
#[must_use]
pub const fn is_sensitive_frame(kind: MessageType) -> bool {
    matches!(
        kind,
        MSG_AUTHENTICATE
            | MSG_AUTH_RESPONSE
            | MSG_AUTH_SIGNATURE
            | MSG_JOIN_CHANNEL
            | MSG_ROLE_CHANNEL_CHANGE
            | MSG_CHANNEL_INVITE_REQUEST
            | MSG_CHANNEL_INVITE_RESULT
            | MSG_RELAY_RESPONSE
            | MSG_DEVICE_REQUEST
            | MSG_DEVICE_RESULT
            | MSG_FILE_TRANSFER_INIT_RESPONSE
            | MSG_FILE_LINK_RESPONSE
            | MSG_WEBHOOK_REQUEST
            | MSG_WEBHOOK_RESULT
            | MSG_CHANNEL_KEY
            | MSG_CHAT_KEY_BUNDLE
            | MSG_KEY_RESPONSE
    )
}

/// Truncates `s` to at most `max_bytes` on a UTF-8 character boundary.
fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.get(..end).unwrap_or("")
}

// --- Async wire framing ---

/// Reads one length-prefixed control frame asynchronously.
pub async fn read_frame_async<R: AsyncRead + Unpin + ?Sized>(
    reader: &mut R,
) -> Result<Frame, FrameReadErr> {
    let mut header = [0u8; 4];
    read_exact_classified(reader, &mut header, true).await?;
    let length = u32::from_be_bytes(header);
    if length < 2 {
        return Err(FrameReadErr::InvalidLength(length));
    }
    if length > MAX_FRAME_SIZE {
        return Err(FrameReadErr::TooLarge);
    }
    let total = usize::try_from(length).map_err(|_| FrameReadErr::TooLarge)?;
    let mut body = vec![0u8; total];
    read_exact_classified(reader, &mut body, false).await?;
    let msg_type = u16::from_be_bytes([body[0], body[1]]);
    body.copy_within(2.., 0);
    body.truncate(total - 2);
    Ok(Frame::new(msg_type, body))
}

async fn read_exact_classified<R: AsyncRead + Unpin + ?Sized>(
    reader: &mut R,
    buf: &mut [u8],
    at_frame_boundary: bool,
) -> Result<(), FrameReadErr> {
    let mut offset = 0usize;
    while offset < buf.len() {
        match reader.read(&mut buf[offset..]).await {
            Ok(0) => {
                return if at_frame_boundary && offset == 0 {
                    Err(FrameReadErr::Eof)
                } else {
                    Err(FrameReadErr::UnexpectedEof)
                };
            }
            Ok(n) => {
                offset = offset.checked_add(n).ok_or(FrameReadErr::TooLarge)?;
            }
            Err(err) => return Err(FrameReadErr::Io(err)),
        }
    }
    Ok(())
}

/// Reads one frame while enforcing a dynamic progress-renewing read timeout
/// and optional shorter `probe_rx` deadline (`progressReader` + `nextReadDeadline`).
async fn read_frame_with_deadlines<R: AsyncRead + Unpin>(
    reader: &mut R,
    probe_rx: &mut watch::Receiver<Option<Instant>>,
    shutdown_rx: &mut watch::Receiver<bool>,
    base_timeout: Option<Duration>,
) -> Result<Frame, FrameReadErr> {
    let mut header = [0u8; 4];
    read_exact_with_deadlines(
        reader,
        &mut header,
        true,
        probe_rx,
        shutdown_rx,
        base_timeout,
    )
    .await?;
    let length = u32::from_be_bytes(header);
    if length < 2 {
        return Err(FrameReadErr::InvalidLength(length));
    }
    if length > MAX_FRAME_SIZE {
        return Err(FrameReadErr::TooLarge);
    }
    let total = usize::try_from(length).map_err(|_| FrameReadErr::TooLarge)?;
    let mut body = vec![0u8; total];
    read_exact_with_deadlines(
        reader,
        &mut body,
        false,
        probe_rx,
        shutdown_rx,
        base_timeout,
    )
    .await?;
    let msg_type = u16::from_be_bytes([body[0], body[1]]);
    body.copy_within(2.., 0);
    body.truncate(total - 2);
    Ok(Frame::new(msg_type, body))
}

async fn read_exact_with_deadlines<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut [u8],
    at_frame_boundary: bool,
    probe_rx: &mut watch::Receiver<Option<Instant>>,
    shutdown_rx: &mut watch::Receiver<bool>,
    base_timeout: Option<Duration>,
) -> Result<(), FrameReadErr> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let regular_deadline = base_timeout.map(|d| Instant::now() + d);
        loop {
            if *shutdown_rx.borrow() {
                return Err(FrameReadErr::Closed);
            }
            let probe_deadline = *probe_rx.borrow();
            let effective = match (regular_deadline, probe_deadline) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            let sleep_fut = async {
                match effective {
                    Some(deadline) => {
                        let now = Instant::now();
                        if deadline > now {
                            tokio::time::sleep(deadline - now).await;
                        }
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                biased;
                _ = wait_shutdown(shutdown_rx) => return Err(FrameReadErr::Closed),
                res = reader.read(&mut buf[offset..]) => {
                    match res {
                        Ok(0) => {
                            return if at_frame_boundary && offset == 0 {
                                Err(FrameReadErr::Eof)
                            } else {
                                Err(FrameReadErr::UnexpectedEof)
                            };
                        }
                        Ok(n) => {
                            offset = offset.checked_add(n).ok_or(FrameReadErr::TooLarge)?;
                            break;
                        }
                        Err(err) => return Err(FrameReadErr::Io(err)),
                    }
                }
                Ok(()) = probe_rx.changed() => {
                    // Recompute effective deadline with the updated probe instant.
                    continue;
                }
                () = sleep_fut => {
                    return Err(FrameReadErr::Timeout);
                }
            }
        }
    }
    Ok(())
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&closed| closed).await;
}

/// Writes one length-prefixed control frame asynchronously.
pub async fn write_frame_async<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    frame: &Frame,
) -> Result<(), ConnError> {
    if frame.payload.len() > MAX_PAYLOAD_SIZE {
        return Err(ConnError::Protocol("netproto: frame too large".to_owned()));
    }
    let total = u32::try_from(
        2usize
            .checked_add(frame.payload.len())
            .ok_or_else(|| ConnError::Protocol("netproto: frame too large".to_owned()))?,
    )
    .map_err(|_| ConnError::Protocol("netproto: frame too large".to_owned()))?;
    let mut header = [0u8; 6];
    header[..4].copy_from_slice(&total.to_be_bytes());
    header[4..6].copy_from_slice(&frame.msg_type.to_be_bytes());
    writer
        .write_all(&header)
        .await
        .map_err(|e| ConnError::Io(format!("netproto: writing header: {e}")))?;
    if !frame.payload.is_empty() {
        writer
            .write_all(&frame.payload)
            .await
            .map_err(|e| ConnError::Io(format!("netproto: writing payload: {e}")))?;
    }
    writer
        .flush()
        .await
        .map_err(|e| ConnError::Io(format!("netproto: flushing frame: {e}")))?;
    Ok(())
}

/// Reads frames during the synchronous handshake until one of `wanted` arrives
/// or `timeout` expires (`readOfType`).
pub async fn read_of_type<R: AsyncRead + Unpin>(
    reader: &mut R,
    timeout: Duration,
    wanted: &[MessageType],
) -> Result<Frame, ConnError> {
    tokio::time::timeout(timeout, async {
        loop {
            let frame = read_frame_async(reader)
                .await
                .map_err(|e| ConnError::Io(e.to_string()))?;
            let mt = MessageType(frame.msg_type);
            if wanted.contains(&mt) {
                return Ok(frame);
            }
        }
    })
    .await
    .map_err(|_| ConnError::Timeout("handshake read timeout".to_owned()))?
}

/// Classified frame-read error mapped cleanly to [`ControlCloseReason`].
#[derive(Debug)]
pub enum FrameReadErr {
    Closed,
    Eof,
    UnexpectedEof,
    Timeout,
    TooLarge,
    InvalidLength(u32),
    Io(io::Error),
}

impl FrameReadErr {
    #[must_use]
    pub fn close_reason(&self) -> ControlCloseReason {
        match self {
            Self::Closed => CONTROL_CLOSE_LOCAL,
            Self::Eof => CONTROL_CLOSE_EOF,
            Self::UnexpectedEof => CONTROL_CLOSE_UNEXPECTED_EOF,
            Self::Timeout => CONTROL_CLOSE_READ_TIMEOUT,
            Self::TooLarge => CONTROL_CLOSE_FRAME_TOO_LARGE,
            Self::InvalidLength(_) => CONTROL_CLOSE_PROTOCOL_ERROR,
            Self::Io(err) if err.kind() == ErrorKind::TimedOut => CONTROL_CLOSE_READ_TIMEOUT,
            Self::Io(_) => CONTROL_CLOSE_READ_ERROR,
        }
    }
}

impl fmt::Display for FrameReadErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("connection closed"),
            Self::Eof => f.write_str("EOF"),
            Self::UnexpectedEof => f.write_str("unexpected EOF"),
            Self::Timeout => f.write_str("read timeout"),
            Self::TooLarge => f.write_str("netproto: frame too large"),
            Self::InvalidLength(n) => write!(f, "netproto: invalid frame length {n}"),
            Self::Io(err) => err.fmt(f),
        }
    }
}

// --- Outbound bounded queue & transport handle ---

struct EnqueuedWrite {
    done_rx: oneshot::Receiver<Result<(), ConnError>>,
    tee_copy: Option<Frame>,
}

struct OutboundWrite {
    frame: Frame,
    timeout: Duration,
    done: oneshot::Sender<Result<(), ConnError>>,
}

#[derive(Default, Clone)]
struct DialTlsMeta {
    tls_used: bool,
    fingerprint: String,
    peer_certificate_der: Vec<u8>,
    new_server: bool,
    cert_not_before: Option<SystemTime>,
    cert_not_after: Option<SystemTime>,
    cert_validity_trusted: bool,
}

struct ActiveTransport {
    epoch: u64,
    transport: TransportKind,
    remote_addr: Option<String>,
    tls: DialTlsMeta,
    tx: mpsc::Sender<OutboundWrite>,
    shutdown_tx: watch::Sender<bool>,
    probe_tx: watch::Sender<Option<Instant>>,
}

struct PendingRequest {
    id: u64,
    request: MessageType,
    result: Option<oneshot::Sender<Result<Frame, ConnError>>>,
    abandoned: bool,
    drain_cancel: Option<oneshot::Sender<()>>,
}

/// Configuration for [`ConnManager`].
pub struct ConnConfig {
    pub tab_id: String,
    pub sink: Option<Arc<dyn EventSink>>,
    pub known_servers: Option<Arc<KnownServers>>,
    pub allow_plaintext: bool,
    pub quic_dialer: Option<Arc<dyn QuicDialer>>,
    pub quic_disabled: Option<QuicDisabledFn>,
    pub srv_lookup: Option<SrvLookupFn>,
    pub quic_head_start: Duration,
    pub dial_timeout: Duration,
    pub heartbeat_interval: Duration,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
    pub request_drain_timeout: Duration,
    pub identity: Option<Identity>,
    pub lobby_privacy_preference: Option<LobbyPrivacyPrefFn>,
    pub handover_begin: Option<HandoverBeginFn>,
    pub debug_frames: bool,
}

impl Default for ConnConfig {
    fn default() -> Self {
        Self {
            tab_id: String::new(),
            sink: None,
            known_servers: None,
            allow_plaintext: false,
            quic_dialer: None,
            quic_disabled: None,
            srv_lookup: None,
            quic_head_start: DEFAULT_QUIC_HEAD_START,
            dial_timeout: DEFAULT_DIAL_TIMEOUT,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            read_timeout: DEFAULT_READ_TIMEOUT,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            request_drain_timeout: DEFAULT_REQUEST_DRAIN_TIMEOUT,
            identity: None,
            lobby_privacy_preference: None,
            handover_begin: None,
            debug_frames: false,
        }
    }
}

impl fmt::Debug for ConnConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnConfig")
            .field("tab_id", &self.tab_id)
            .field("allow_plaintext", &self.allow_plaintext)
            .field("quic_head_start", &self.quic_head_start)
            .field("dial_timeout", &self.dial_timeout)
            .field("heartbeat_interval", &self.heartbeat_interval)
            .field("read_timeout", &self.read_timeout)
            .field("write_timeout", &self.write_timeout)
            .field("request_drain_timeout", &self.request_drain_timeout)
            .field("debug_frames", &self.debug_frames)
            .finish()
    }
}

/// Credentials passed to [`ConnManager::connect_named`]; secrets are zeroized on drop.
#[derive(Clone, Default)]
pub struct ConnectCredentials {
    pub addr: String,
    pub trust_addr: Option<String>,
    pub nickname: String,
    pub display_name: String,
    pub password: Zeroizing<String>,
    pub server_password: Zeroizing<String>,
}

impl fmt::Debug for ConnectCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectCredentials")
            .field("addr", &self.addr)
            .field("trust_addr", &self.trust_addr)
            .field("nickname", &self.nickname)
            .field("display_name", &self.display_name)
            .field("password", &"[REDACTED]")
            .field("server_password", &"[REDACTED]")
            .finish()
    }
}

#[derive(Default)]
struct ScopedResumeToken {
    server: String,
    account: String,
    token: Zeroizing<String>,
}

fn normalize_resume_server(server: &str) -> String {
    normalize_server_addr(server).unwrap_or_else(|_| server.trim().to_ascii_lowercase())
}

struct ConnState {
    transport: Option<ActiveTransport>,
    epoch: u64,
    closed: bool,
    reconnect_terminal: bool,
    addr: String,
    client_id: String,
    unique_id: String,
    device_id: String,
    nickname: String,
    display_name: String,
    is_guest: bool,
    keyless: bool,
    authorization_model: String,
    resume_token: ScopedResumeToken,
    handover_begin: Option<HandoverBeginFn>,
    handover_committed: bool,
    caps: ConnCapabilities,
    lobby_privacy_applied: bool,
    ice_servers: Vec<IceServer>,
    recommended_version: String,
    relay_lease: RelayResponse,
    relay_refresh_at: Option<Instant>,
    media_limits: MediaLimits,
    media_limits_revision: u64,
    motd: String,
    last_snapshot: String,
    last_subscriptions: String,
    rules_pending: bool,
    tls_used: bool,
    fingerprint: String,
    peer_certificate_der: Vec<u8>,
    new_server: bool,
    cert_not_before: Option<SystemTime>,
    cert_not_after: Option<SystemTime>,
    cert_validity_trusted: bool,
    identity: Option<Identity>,
    debug_frames: bool,
    pending: HashMap<MessageType, PendingRequest>,
    next_pending_id: u64,
    media_roster: MediaRoster,
    probe_until: Option<Instant>,
    pending_pings: std::collections::VecDeque<(u64, Instant)>,
    transfer_epoch: u64,
    accepting_transfers: bool,
    outbox_server: Option<OutboxServerBinding>,
}

impl Default for ConnState {
    fn default() -> Self {
        Self {
            transport: None,
            epoch: 0,
            closed: true,
            reconnect_terminal: false,
            addr: String::new(),
            client_id: String::new(),
            unique_id: String::new(),
            device_id: String::new(),
            nickname: String::new(),
            display_name: String::new(),
            is_guest: false,
            keyless: false,
            authorization_model: String::new(),
            resume_token: ScopedResumeToken::default(),
            handover_begin: None,
            handover_committed: false,
            caps: ConnCapabilities::default(),
            lobby_privacy_applied: false,
            ice_servers: Vec::new(),
            recommended_version: String::new(),
            relay_lease: RelayResponse::default(),
            relay_refresh_at: None,
            media_limits: MediaLimits::default(),
            media_limits_revision: 0,
            motd: String::new(),
            last_snapshot: String::new(),
            last_subscriptions: String::new(),
            rules_pending: false,
            tls_used: false,
            fingerprint: String::new(),
            peer_certificate_der: Vec::new(),
            new_server: false,
            cert_not_before: None,
            cert_not_after: None,
            cert_validity_trusted: false,
            identity: None,
            debug_frames: false,
            pending: HashMap::new(),
            next_pending_id: 0,
            media_roster: MediaRoster::new(),
            probe_until: None,
            pending_pings: std::collections::VecDeque::new(),
            transfer_epoch: 0,
            accepting_transfers: false,
            outbox_server: None,
        }
    }
}

/// Control-channel connection manager (`connManager`).
///
/// All background tasks hold `Weak<ConnManager>` so dropping the owning
/// `Arc<ConnManager>` cancels transports and exits tasks cleanly with zero
/// `Arc` reference cycles.
pub struct ConnManager {
    self_weak: Weak<Self>,
    tab_id: String,
    sink: Option<Arc<dyn EventSink>>,
    known_servers: Option<Arc<KnownServers>>,
    allow_plaintext: bool,
    quic_dialer: Option<Arc<dyn QuicDialer>>,
    quic_disabled: Option<QuicDisabledFn>,
    srv_lookup: Option<SrvLookupFn>,
    quic_head_start: Duration,
    dial_timeout: Duration,
    heartbeat_interval: Duration,
    read_timeout: Duration,
    write_timeout: Duration,
    request_drain_timeout: Duration,
    lobby_privacy_preference: Option<LobbyPrivacyPrefFn>,
    state: Mutex<ConnState>,
    request_gates: Mutex<HashMap<MessageType, Arc<tokio::sync::Mutex<()>>>>,
    audio_state_mu: Arc<tokio::sync::Mutex<()>>,
    lobby_privacy_mu: tokio::sync::Mutex<()>,
    call_signal_pace_mu: tokio::sync::Mutex<Option<Instant>>,
    scope_keys: ScopeKeyStore,
    transfers: Mutex<TransferRegistryInner>,
    transfer_progress: Mutex<HashMap<String, TransferProgressState>>,
    attachment_slots: Arc<tokio::sync::Semaphore>,
    downloads: DownloadHistory,
}

impl fmt::Debug for ConnManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("ConnManager")
            .field("tab_id", &self.tab_id)
            .field("connected", &st.transport.is_some())
            .field("epoch", &st.epoch)
            .field("client_id", &st.client_id)
            .field("tls_used", &st.tls_used)
            .field("resume_token", &"[REDACTED]")
            .finish()
    }
}

impl Drop for ConnManager {
    fn drop(&mut self) {
        let cancel_handles = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(t) = st.transport.take() {
                let _ = t.shutdown_tx.send(true);
            }
            for (_, mut pending) in st.pending.drain() {
                if let Some(cancel) = pending.drain_cancel.take() {
                    let _ = cancel.send(());
                }
                if let Some(tx) = pending.result.take() {
                    let _ = tx.send(Err(ConnError::Closed));
                }
            }
            self.detach_transfers_locked()
        };
        signal_transfer_cancels(cancel_handles);
    }
}

impl ConnManager {
    /// Creates a new [`ConnManager`] wrapped in `Arc` so background tasks can
    /// hold `Weak<Self>` references safely.
    #[must_use]
    pub fn new(config: ConnConfig) -> Arc<Self> {
        let state = ConnState {
            identity: config.identity,
            handover_begin: config.handover_begin,
            debug_frames: config.debug_frames,
            ..ConnState::default()
        };
        Arc::new_cyclic(|weak| Self {
            self_weak: weak.clone(),
            tab_id: config.tab_id,
            sink: config.sink,
            known_servers: config.known_servers,
            allow_plaintext: config.allow_plaintext,
            quic_dialer: config.quic_dialer,
            quic_disabled: config.quic_disabled,
            srv_lookup: config.srv_lookup,
            quic_head_start: config.quic_head_start,
            dial_timeout: config.dial_timeout,
            heartbeat_interval: config.heartbeat_interval,
            read_timeout: config.read_timeout,
            write_timeout: config.write_timeout,
            request_drain_timeout: config.request_drain_timeout,
            lobby_privacy_preference: config.lobby_privacy_preference,
            state: Mutex::new(state),
            request_gates: Mutex::new(HashMap::new()),
            audio_state_mu: Arc::new(tokio::sync::Mutex::new(())),
            lobby_privacy_mu: tokio::sync::Mutex::new(()),
            call_signal_pace_mu: tokio::sync::Mutex::new(None),
            scope_keys: ScopeKeyStore::new(),
            transfers: Mutex::new(TransferRegistryInner::default()),
            transfer_progress: Mutex::new(HashMap::new()),
            attachment_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            downloads: DownloadHistory::new(),
        })
    }

    #[must_use]
    pub fn tab_id(&self) -> &str {
        &self.tab_id
    }

    /// Returns or lazily generates the client's Ed25519 + X25519 identity.
    pub fn identity(&self) -> Result<Identity, String> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(id) = &st.identity {
            return Ok(id.clone());
        }
        let generated = Identity::generate("default")?;
        st.identity = Some(generated.clone());
        Ok(generated)
    }

    /// Sets the client identity explicitly.
    pub fn set_identity(&self, id: Identity) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.identity = Some(id);
    }

    /// Stores an in-memory session resume token scoped strictly to
    /// `(server, account)` so it is only replayed when reconnecting to the
    /// same server identity and login identity.
    pub fn set_resume_token(&self, server: &str, account: &str, token: Zeroizing<String>) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if token.is_empty() {
            st.resume_token = ScopedResumeToken::default();
        } else {
            st.resume_token = ScopedResumeToken {
                server: normalize_resume_server(server),
                account: account.to_owned(),
                token,
            };
        }
    }

    /// Returns a zeroizing copy of the stored session resume token, if any.
    #[must_use]
    pub fn resume_token_snapshot(&self) -> Zeroizing<String> {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.resume_token.token.clone()
    }

    /// Returns `(server, account, token)` for transferring the scoped resume
    /// token to a replacement `ConnManager` during `ReconnectTab`.
    #[must_use]
    pub fn scoped_resume_token_snapshot(&self) -> (String, String, Zeroizing<String>) {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        (
            st.resume_token.server.clone(),
            st.resume_token.account.clone(),
            st.resume_token.token.clone(),
        )
    }

    /// Returns the shared TOFU store configured for this connection, if any.
    #[must_use]
    pub fn known_servers(&self) -> Option<&Arc<KnownServers>> {
        self.known_servers.as_ref()
    }

    /// Returns the per-scope chat key store for this connection.
    #[must_use]
    pub fn scope_keys(&self) -> &ScopeKeyStore {
        &self.scope_keys
    }

    /// Installs archival `ChannelKey` entries (from history/pins/discussions)
    /// without advancing the send generation (`installKeys`).
    pub fn install_archival_keys(&self, scope_id: i64, keys: &[noxa_netproto::ChannelKey]) {
        let Ok(id) = self.identity() else {
            return;
        };
        let Ok((own_pub, own_priv)) = id.x25519() else {
            return;
        };
        let own_priv = Zeroizing::new(own_priv);
        for ck in keys {
            if let Some(raw) = unseal_channel_key(ck, &own_pub, &own_priv) {
                self.scope_keys.put_gen(scope_id, ck.key_id, *raw);
            }
        }
    }

    /// Returns the bounded 4-slot attachment concurrency semaphore for this
    /// server connection (`attachmentSlots`).
    #[must_use]
    pub fn attachment_slots(&self) -> &Arc<tokio::sync::Semaphore> {
        &self.attachment_slots
    }

    /// Returns the per-tab completed download history.
    #[must_use]
    pub fn downloads(&self) -> &DownloadHistory {
        &self.downloads
    }

    /// Copies completed download history from `other` (used during in-place
    /// tab reconnect).
    pub fn inherit_downloads_from(&self, other: &ConnManager) {
        self.downloads.clone_state_from(&other.downloads);
    }

    /// Returns the current transfer epoch.
    #[must_use]
    pub fn transfer_epoch(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .transfer_epoch
    }

    /// Atomically snapshots the data-port target parameters when connected and
    /// accepting transfers (`ftTarget` in `client/file_transfer_control.go`).
    #[must_use]
    pub fn transfer_target_snapshot(&self) -> Option<TransferTargetSnapshot> {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let transport = st.transport.as_ref()?;
        if st.closed || !st.accepting_transfers {
            return None;
        }
        let remote_addr = transport
            .remote_addr
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| st.addr.clone());
        Some(TransferTargetSnapshot {
            remote_addr,
            tls_used: transport.tls.tls_used,
            fingerprint: transport.tls.fingerprint.clone(),
            peer_certificate_der: transport.tls.peer_certificate_der.clone(),
            transfer_epoch: st.transfer_epoch,
            control_epoch: st.epoch,
        })
    }

    /// Tracks an active transfer under `frontend_id` only while `epoch`
    /// matches `transfer_epoch` and the manager is accepting transfers
    /// (`trackTransferAt` in `client/files.go`). Returns `(cancel_rx, untrack_token)`
    /// or `None` if disconnected/epoch-mismatched.
    pub fn track_transfer_at(
        &self,
        frontend_id: &str,
        epoch: u64,
    ) -> Option<(watch::Receiver<bool>, u64)> {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut reg = self
            .transfers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !st.accepting_transfers || st.transport.is_none() || st.transfer_epoch != epoch {
            return None;
        }
        reg.next = reg.next.wrapping_add(1);
        let token = reg.next;
        let (tx, rx) = watch::channel(false);
        reg.entries.insert(token, (frontend_id.to_owned(), tx));
        Some((rx, token))
    }

    /// Removes a tracked transfer by its registration token.
    pub fn untrack_transfer(&self, token: u64) {
        let mut reg = self
            .transfers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        reg.entries.remove(&token);
    }

    /// Returns the number of currently tracked active transfers.
    #[must_use]
    pub fn active_transfer_count(&self) -> usize {
        self.transfers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .len()
    }

    /// Cancels every tracked transfer sharing `frontend_id` on this manager
    /// (`cancelTransfers` in `client/files.go`).
    pub fn cancel_transfers(&self, frontend_id: &str) {
        let cancels: Vec<watch::Sender<bool>> = {
            let mut reg = self
                .transfers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let matching: Vec<u64> = reg
                .entries
                .iter()
                .filter_map(|(&tok, (fid, _))| (fid == frontend_id).then_some(tok))
                .collect();
            matching
                .into_iter()
                .filter_map(|tok| reg.entries.remove(&tok).map(|(_, tx)| tx))
                .collect()
        };
        signal_transfer_cancels(cancels);
    }

    /// Detaches all tracked transfers while the caller holds `self.state`.
    fn detach_transfers_locked(&self) -> Vec<watch::Sender<bool>> {
        self.transfer_progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        let mut reg = self
            .transfers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        reg.entries.drain().map(|(_, (_, tx))| tx).collect()
    }

    /// Applies synchronous 100 ms / 1 % throttling for transfer progress
    /// updates (`ftEmit` in `client/files.go`). Returns `true` if the update
    /// should be emitted.
    #[allow(clippy::too_many_arguments)]
    pub fn should_emit_transfer_progress(
        &self,
        id: &str,
        direction: &str,
        name: &str,
        transferred: i64,
        total: i64,
        terminal: bool,
        now: Instant,
    ) -> bool {
        let key = format!("{id}\0{direction}\0{name}");
        let mut map = self
            .transfer_progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let step = if total > 0 {
            1_i64.max((total.saturating_add(99)) / 100)
        } else {
            0
        };
        let emit = match map.get(&key) {
            None => true,
            Some(prev) => {
                terminal
                    || prev.at.is_none_or(|t| {
                        now.saturating_duration_since(t) >= Duration::from_millis(100)
                    })
                    || (step > 0 && transferred.saturating_sub(prev.transferred) >= step)
            }
        };
        if emit {
            if terminal {
                map.remove(&key);
            } else {
                map.insert(
                    key,
                    TransferProgressState {
                        at: Some(now),
                        transferred,
                    },
                );
            }
        }
        emit
    }

    /// Whether the server waits until its rules are accepted.
    #[must_use]
    pub fn rules_pending(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.rules_pending
    }

    /// Captures the authenticated `(addr, fingerprint, x25519_pub)` binding
    /// for offline outbox isolation (`rememberOutboxServer`).
    pub fn remember_outbox_server(&self) {
        let Ok(id) = self.identity() else {
            return;
        };
        let Ok(pub_key) = id.x25519_public() else {
            return;
        };
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.transport.is_some() && !st.client_id.is_empty() && !st.closed {
            st.outbox_server = Some(OutboxServerBinding {
                addr: st.addr.clone(),
                fingerprint: st.fingerprint.clone(),
                public_key: pub_key,
            });
        }
    }

    /// Returns or refreshes the authenticated outbox server binding, rejecting
    /// an identity key change (`outboxStore` in `client/chat_outbox.go`).
    pub fn resolve_outbox_server_binding(
        &self,
        pub_key: [u8; 32],
    ) -> Result<OutboxServerBinding, String> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ref existing) = st.outbox_server
            && existing.public_key != pub_key
        {
            return Err("outbox identity changed; reconnect with this identity".to_owned());
        }
        if st.transport.is_some() && !st.client_id.is_empty() && !st.closed {
            let binding = OutboxServerBinding {
                addr: st.addr.clone(),
                fingerprint: st.fingerprint.clone(),
                public_key: pub_key,
            };
            st.outbox_server = Some(binding.clone());
            return Ok(binding);
        }
        st.outbox_server
            .clone()
            .ok_or_else(|| "connect to this server before using its outbox".to_owned())
    }

    /// Enables or disables debug-console frame telemetry (`debugFrames`).
    pub fn set_debug_frames(&self, enabled: bool) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.debug_frames = enabled;
    }

    /// Installs a one-shot update handover confirmation callback.
    pub fn set_handover_begin(&self, cb: HandoverBeginFn) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.handover_begin = Some(cb);
    }

    /// Reports whether the latest login committed an update handover.
    #[must_use]
    pub fn handover_committed(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.handover_committed
    }

    /// Reports whether the last failure marked automatic reconnect terminal.
    #[must_use]
    pub fn reconnect_terminal(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.reconnect_terminal
    }

    pub fn mark_reconnect_terminal(&self) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.reconnect_terminal = true;
    }

    /// Returns whether a live control transport is currently attached.
    #[must_use]
    pub fn connected(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.transport.is_some() && !st.closed
    }

    /// Returns the transport kind of the currently attached connection, if any.
    #[must_use]
    pub fn transport_kind(&self) -> Option<TransportKind> {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.transport.as_ref().map(|t| t.transport)
    }

    /// Returns the current connection epoch.
    #[must_use]
    pub fn current_epoch(&self) -> u64 {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.epoch
    }

    /// Reports whether `epoch` is still the live attached transport.
    #[must_use]
    pub fn is_epoch_active(&self, epoch: u64) -> bool {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.transport.is_some() && !st.closed && st.epoch == epoch
    }

    #[must_use]
    pub fn security_snapshot(&self) -> SecuritySnapshot {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        SecuritySnapshot {
            tls_used: st.tls_used,
            fingerprint: st.fingerprint.clone(),
            new_server: st.new_server,
        }
    }

    #[must_use]
    pub fn certificate_validity_snapshot(&self) -> CertificateValiditySnapshot {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        CertificateValiditySnapshot {
            not_before: st.cert_not_before,
            not_after: st.cert_not_after,
            trusted: st.cert_validity_trusted,
        }
    }

    #[must_use]
    pub fn capabilities(&self) -> ConnCapabilities {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.caps
    }

    #[must_use]
    pub fn uses_role_authorization(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.authorization_model == AUTHORIZATION_MODEL_ROLES_V1
    }

    /// Records this session's device from a device list: a device the server
    /// did not know at login learns its id only there (`rememberCurrentDevice`).
    pub(crate) fn remember_current_device(&self, epoch: u64, devices: &[DeviceInfo]) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.epoch == epoch
            && st.device_id.is_empty()
            && let Some(device) = devices.iter().find(|d| d.current)
        {
            st.device_id = device.device_id.clone();
        }
    }

    #[must_use]
    pub fn client_id_snapshot(&self) -> String {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.client_id.clone()
    }

    #[must_use]
    pub fn is_guest_snapshot(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.is_guest
    }

    #[must_use]
    pub fn motd_snapshot(&self) -> String {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.motd.clone()
    }

    #[must_use]
    pub fn media_limits_snapshot(&self) -> MediaLimits {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.media_limits
    }

    #[must_use]
    pub fn ice_servers_snapshot(&self) -> Vec<IceServer> {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.ice_servers.clone()
    }

    #[must_use]
    pub fn last_snapshot(&self) -> String {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.last_snapshot.clone()
    }

    #[must_use]
    pub fn last_subscriptions(&self) -> String {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.last_subscriptions.clone()
    }

    #[must_use]
    pub fn session_snapshot(&self) -> SessionSnapshot {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        SessionSnapshot {
            connected: st.transport.is_some() && !st.closed,
            epoch: st.epoch,
            addr: st.addr.clone(),
            client_id: st.client_id.clone(),
            unique_id: st.unique_id.clone(),
            device_id: st.device_id.clone(),
            nickname: st.nickname.clone(),
            display_name: st.display_name.clone(),
            is_guest: st.is_guest,
            keyless: st.keyless,
            authorization_model: st.authorization_model.clone(),
            managed_relay: st.caps.managed_relay,
            recommended_version: st.recommended_version.clone(),
            tls_used: st.tls_used,
            fingerprint: st.fingerprint.clone(),
            new_server: st.new_server,
            supports_devices: st.caps.devices,
            supports_web_login: st.caps.web_login,
            caps: st.caps,
        }
    }

    pub(crate) fn benchmark_snapshot(&self) -> (bool, bool, String, bool, Option<String>, u64) {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let remote = st
            .transport
            .as_ref()
            .and_then(|t| t.remote_addr.clone())
            .or_else(|| (!st.addr.is_empty()).then(|| st.addr.clone()));
        (
            st.transport.is_some() && !st.closed,
            st.tls_used,
            st.fingerprint.clone(),
            st.caps.media_e2ee,
            remote,
            st.epoch,
        )
    }

    pub(crate) fn lobby_privacy_snapshot(&self) -> (bool, bool, bool, String, u64) {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        (
            st.transport.is_some() && !st.closed,
            st.caps.lobby_privacy,
            st.lobby_privacy_applied,
            st.client_id.clone(),
            st.epoch,
        )
    }

    pub(crate) fn mark_lobby_privacy_applied(&self, epoch: u64, client_id: &str, hidden: bool) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.epoch == epoch && st.client_id == client_id {
            st.lobby_privacy_applied = hidden;
        }
    }

    pub(crate) async fn audio_state_lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.audio_state_mu.lock().await
    }

    pub(crate) async fn lobby_privacy_lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.lobby_privacy_mu.lock().await
    }

    pub(crate) async fn call_signal_pace_lock(
        &self,
    ) -> tokio::sync::MutexGuard<'_, Option<Instant>> {
        self.call_signal_pace_mu.lock().await
    }

    pub(crate) fn next_relay_renewal_sleep(&self, epoch: u64) -> Option<Duration> {
        const MIN_SLEEP: Duration = Duration::from_secs(1);
        const MAX_SLEEP: Duration = Duration::from_secs(30);
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.transport.is_none() || st.closed || st.epoch != epoch || !st.caps.managed_relay {
            return None;
        }
        let sleep = match st.relay_refresh_at {
            Some(at) => at
                .saturating_duration_since(Instant::now())
                .clamp(MIN_SLEEP, MAX_SLEEP),
            None => MIN_SLEEP,
        };
        Some(sleep)
    }

    pub(crate) fn relay_refresh_due(&self, epoch: u64) -> Option<bool> {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.transport.is_none() || st.closed || st.epoch != epoch || !st.caps.managed_relay {
            return None;
        }
        let due = st.relay_refresh_at.is_none_or(|at| Instant::now() >= at);
        Some(due)
    }

    pub(crate) fn defer_relay_refresh(&self, epoch: u64, delay: Duration) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.epoch == epoch && st.transport.is_some() {
            st.relay_refresh_at = Some(Instant::now() + delay);
        }
    }

    pub(crate) fn install_relay_lease(
        &self,
        epoch: u64,
        lease: RelayResponse,
        next_refresh: Instant,
    ) -> Result<bool, String> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.transport.is_none()
            || st.epoch != epoch
            || lease.session_id != st.client_id
            || lease.generation < st.relay_lease.generation
        {
            return Err("relay session changed".to_owned());
        }
        let changed = lease.generation != st.relay_lease.generation;
        st.ice_servers = lease.ice_servers.clone();
        st.relay_lease = lease;
        st.relay_refresh_at = Some(next_refresh);
        Ok(changed)
    }

    pub(crate) fn is_managed_relay_active(&self, epoch: u64) -> bool {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.transport.is_some() && !st.closed && st.epoch == epoch && st.caps.managed_relay
    }

    pub(crate) fn relay_lease_snapshot(&self) -> RelayResponse {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.relay_lease.clone()
    }

    /// Replaces the media roster from a tree snapshot (`noteRosterSnapshot`).
    pub fn note_roster_snapshot(&self, payload: &[u8]) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.media_roster.note_snapshot(payload);
    }

    /// Applies an incremental membership event to the media roster
    /// (`noteRosterEvent`).
    pub fn note_roster_event(&self, payload: &str) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.media_roster.note_event(payload);
    }

    /// Validates a `channel-media` key target against the connection's roster.
    pub fn check_channel_media_key_target(&self, req: &MediaKeyRequest) -> Result<(), String> {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.media_roster
            .check_channel_media_key_target(&st.client_id, &st.device_id, req)
    }

    /// Configures session fields on an attached test transport (useful for
    /// unit/integration tests without running a full handshake).
    pub fn configure_session_for_test(
        &self,
        addr: &str,
        client_id: &str,
        unique_id: &str,
        device_id: &str,
        authorization_model: &str,
        caps: ConnCapabilities,
    ) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.addr = addr.to_owned();
        st.client_id = client_id.to_owned();
        st.unique_id = unique_id.to_owned();
        st.device_id = device_id.to_owned();
        st.authorization_model = authorization_model.to_owned();
        st.caps = caps;
    }

    /// Marks TLS metadata on an attached test connection.
    pub fn set_tls_metadata_for_test(&self, tls_used: bool, fingerprint: &str, new_server: bool) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.tls_used = tls_used;
        st.fingerprint = fingerprint.to_owned();
        st.new_server = new_server;
        if let Some(ref mut transport) = st.transport {
            transport.tls.tls_used = tls_used;
            transport.tls.fingerprint = fingerprint.to_owned();
            transport.tls.new_server = new_server;
        }
    }

    /// Sets peer certificate DER bytes on an attached test connection.
    pub fn set_peer_certificate_der_for_test(&self, der: Vec<u8>) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.peer_certificate_der = der.clone();
        if let Some(ref mut transport) = st.transport {
            transport.tls.peer_certificate_der = der;
        }
    }

    /// Sets certificate validity metadata on an attached test connection.
    pub fn set_certificate_validity_for_test(
        &self,
        not_before: Option<SystemTime>,
        not_after: Option<SystemTime>,
        trusted: bool,
    ) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.cert_not_before = not_before;
        st.cert_not_after = not_after;
        st.cert_validity_trusted = trusted;
        if let Some(ref mut transport) = st.transport {
            transport.tls.cert_not_before = not_before;
            transport.tls.cert_not_after = not_after;
            transport.tls.cert_validity_trusted = trusted;
        }
    }

    /// Sets cached subscription JSON payload on an attached test connection.
    pub fn set_last_subscriptions_for_test(&self, raw: String) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.last_subscriptions = raw;
    }

    /// Sets MOTD on an attached test connection.
    pub fn set_motd_for_test(&self, motd: String) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.motd = motd;
    }

    /// Sets guest flag and nickname/display_name on an attached test connection.
    pub fn set_user_profile_for_test(&self, nickname: &str, display_name: &str, is_guest: bool) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.nickname = nickname.to_owned();
        st.display_name = display_name.to_owned();
        st.is_guest = is_guest;
    }

    /// Attaches an already-opened duplex stream (e.g. `tokio::io::duplex` in
    /// tests) and starts its writer, read, and heartbeat tasks. Returns the
    /// newly assigned connection epoch.
    pub fn attach_stream(self: &Arc<Self>, dialed: DialedStream) -> u64 {
        let existing_tls = {
            let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            DialTlsMeta {
                tls_used: st.tls_used,
                fingerprint: st.fingerprint.clone(),
                peer_certificate_der: st.peer_certificate_der.clone(),
                new_server: st.new_server,
                cert_not_before: st.cert_not_before,
                cert_not_after: st.cert_not_after,
                cert_validity_trusted: st.cert_validity_trusted,
            }
        };
        let epoch = self.install_transport_with(dialed, existing_tls, |st| {
            st.transfer_epoch = st.transfer_epoch.wrapping_add(1);
            st.accepting_transfers = true;
        });
        self.spawn_connection_loops(epoch);
        epoch
    }

    // --- Dialing with fail-closed TOFU verification ---

    /// Dials `addr` with TLS 1.3 + TOFU pinning (using `trust_addr` for the
    /// TOFU key) and optional plaintext fallback ONLY for unpinned dev servers
    /// (`dialEndpoint` in `client/conn.go`).
    pub async fn dial_endpoint(
        &self,
        addr: &str,
        trust_addr: &str,
    ) -> Result<DialedStream, ConnError> {
        let (stream, meta) = self.dial_endpoint_with_meta(addr, trust_addr).await?;
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.transport.is_none() {
            apply_tls_meta_to_state(&mut st, &meta);
        }
        Ok(stream)
    }

    async fn dial_endpoint_with_meta(
        &self,
        addr: &str,
        trust_addr: &str,
    ) -> Result<(DialedStream, DialTlsMeta), ConnError> {
        let canonical_addr = if self.known_servers.is_some() {
            normalize_server_addr(trust_addr).map_err(|e| {
                ConnError::Tofu(TofuError::Unavailable(format!(
                    "normalize server address {addr:?}: {e}"
                )))
            })?
        } else {
            String::new()
        };

        let use_quic = self
            .quic_disabled
            .as_ref()
            .is_none_or(|disabled| !disabled());
        let dialed: PinnedDialResult = dial_pinned(
            addr,
            self.known_servers.clone(),
            &canonical_addr,
            use_quic,
            self.quic_head_start,
            self.dial_timeout,
            self.quic_dialer.clone(),
        )
        .await;

        if let Some(stream) = dialed.stream {
            if let Some(ks) = &self.known_servers
                && dialed.first_seen
            {
                ks.trust(&canonical_addr, &dialed.fingerprint)
                    .map_err(|e| {
                        ConnError::Tofu(TofuError::Write(format!(
                            "pinning server fingerprint: {e}"
                        )))
                    })?;
            }
            let meta = DialTlsMeta {
                tls_used: true,
                fingerprint: dialed.fingerprint,
                peer_certificate_der: dialed.cert_der,
                new_server: dialed.first_seen,
                cert_not_before: dialed.not_before,
                cert_not_after: dialed.not_after,
                cert_validity_trusted: self.known_servers.is_some(),
            };
            return Ok((stream, meta));
        }

        let tls_err = dialed
            .err
            .unwrap_or_else(|| ConnError::Tls("TLS connection failed".to_owned()));
        if tls_err.is_fingerprint_mismatch() {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.transport.is_none() {
                st.tls_used = true;
                st.fingerprint = dialed.fingerprint;
                st.peer_certificate_der.clear();
                st.new_server = false;
                st.cert_not_before = dialed.not_before;
                st.cert_not_after = dialed.not_after;
                st.cert_validity_trusted = false;
            }
            return Err(tls_err);
        }
        if tls_err.is_trust_store_unavailable() {
            return Err(tls_err);
        }

        if !self.allow_plaintext {
            return Err(ConnError::Tls(format!("TLS connection failed: {tls_err}")));
        }
        if let Some(ks) = &self.known_servers {
            let pinned = ks.pinned(&canonical_addr).map_err(|e| {
                ConnError::Tofu(TofuError::Unavailable(format!(
                    "TLS connection failed and the TLS trust store cannot confirm the server is unpinned; refusing plaintext fallback: {e}"
                )))
            })?;
            if pinned {
                return Err(ConnError::Tls(format!(
                    "TLS connection failed for a server pinned over TLS; refusing plaintext fallback: {tls_err}"
                )));
            }
        }

        let tcp = tokio::time::timeout(self.dial_timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| ConnError::Timeout("dial plaintext timeout".to_owned()))?
            .map_err(|e| ConnError::Io(e.to_string()))?;
        let remote_addr = tcp.peer_addr().ok().map(|a| a.to_string());
        Ok((
            DialedStream {
                stream: Box::new(tcp),
                transport: TransportKind::Plaintext,
                remote_addr,
            },
            DialTlsMeta::default(),
        ))
    }

    // --- Full connect + authentication handshake ---

    /// Dials and authenticates using either account password login (with
    /// password-less key-proof probe) or guest Ed25519 key login
    /// (`connectNamed` in `client/conn.go`).
    pub async fn connect_named(
        self: &Arc<Self>,
        creds: ConnectCredentials,
    ) -> Result<(), ConnError> {
        let display_name = if creds.display_name.is_empty() {
            String::new()
        } else {
            normalize_display_name(&creds.display_name)
                .map_err(|e| ConnError::AuthRejected(e.to_string()))?
        };
        let id = self.identity().map_err(ConnError::AuthRejected)?;
        let enc_pub = id.x25519_public.clone();
        let signer = login_signer(id.clone());

        let auth_msg = if !creds.password.is_empty() {
            Authenticate {
                username: creds.nickname.clone(),
                nickname: display_name,
                password: (*creds.password).clone(),
                server_password: (*creds.server_password).clone(),
                public_key: id.public_key.clone(),
                x25519_public_key: enc_pub,
                ..Default::default()
            }
        } else {
            let uid = id.unique_id().map_err(ConnError::AuthRejected)?;
            let nick = if !display_name.is_empty() {
                display_name
            } else {
                creds.nickname.clone()
            };
            Authenticate {
                username: uid,
                anonymous: true,
                nickname: nick,
                server_password: (*creds.server_password).clone(),
                x25519_public_key: enc_pub,
                ..Default::default()
            }
        };

        if let Some(explicit_trust) = creds.trust_addr.as_deref() {
            return self
                .connect_with(&creds.addr, explicit_trust, auth_msg, Some(signer))
                .await;
        }

        const DEFAULT_SRV_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
        const DEFAULT_SRV_CONNECT_BUDGET: Duration = Duration::from_secs(15);
        const MAX_SRV_DIAL_TARGETS: usize = 16;

        let raw_addr = creds.addr.clone();
        let raw_addr_err = creds.addr.trim().to_owned();
        let lookup = self.srv_lookup.clone().unwrap_or_else(default_srv_lookup);
        let (dial_addrs, trust_addr) = tokio::time::timeout(
            DEFAULT_SRV_LOOKUP_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                resolve_server_addresses(&raw_addr, |service, proto, host| {
                    lookup(service, proto, host)
                })
            }),
        )
        .await
        .map_err(|_| {
            ConnError::Timeout(format!(
                "resolve _noxa._tcp.{raw_addr_err}: DNS SRV lookup timed out"
            ))
        })?
        .map_err(|e| ConnError::Transport(format!("resolve server address task failed: {e}")))?
        .map_err(ConnError::Transport)?;

        let deadline = tokio::time::Instant::now() + DEFAULT_SRV_CONNECT_BUDGET;
        let mut last_err = None;
        for dial_addr in dial_addrs.into_iter().take(MAX_SRV_DIAL_TARGETS) {
            if tokio::time::Instant::now() >= deadline {
                return Err(last_err.unwrap_or_else(|| {
                    ConnError::Timeout("server connection budget expired".to_owned())
                }));
            }
            let attempt = tokio::time::timeout_at(
                deadline,
                self.connect_with(
                    &dial_addr,
                    &trust_addr,
                    auth_msg.clone(),
                    Some(signer.clone()),
                ),
            )
            .await;
            match attempt {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(err)) => {
                    if self.handover_committed()
                        || matches!(
                            err,
                            ConnError::Tofu(_) | ConnError::AuthRejected(_) | ConnError::Server(_)
                        )
                    {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
                Err(_) => {
                    return Err(last_err.unwrap_or_else(|| {
                        ConnError::Timeout("server connection budget expired".to_owned())
                    }));
                }
            }
        }
        Err(last_err
            .unwrap_or_else(|| ConnError::Transport("no server addresses resolved".to_owned())))
    }

    /// Dials and runs the complete control authentication handshake:
    /// v2 bound challenge, PoW anti-raid challenge, password key-proof probe,
    /// resume token, update handover standby/commit, capability negotiation,
    /// global scope key + MOTD unsealing, and initial E2EE `KeyPublish`
    /// (`connectWith` in `client/conn.go`).
    pub async fn connect_with(
        self: &Arc<Self>,
        addr: &str,
        trust_addr: &str,
        mut auth_msg: Authenticate,
        signer: Option<ChallengeSigner>,
    ) -> Result<(), ConnError> {
        let resume_server = normalize_resume_server(if trust_addr.is_empty() {
            addr
        } else {
            trust_addr
        });
        let login_account = auth_msg.username.clone();

        let (handover_begin, has_heartbeat) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.reconnect_terminal = false;
            if !st.resume_token.token.is_empty()
                && st.resume_token.server == resume_server
                && st.resume_token.account == login_account
            {
                auth_msg.resume_token = (*st.resume_token.token).clone();
            }
            let hb = st.handover_begin.take();
            st.handover_committed = false;
            (hb, !self.heartbeat_interval.is_zero())
        };

        struct HandoverRestoreGuard<'a> {
            state: &'a Mutex<ConnState>,
            cb: Option<HandoverBeginFn>,
        }
        impl Drop for HandoverRestoreGuard<'_> {
            fn drop(&mut self) {
                if let Some(cb) = self.cb.take() {
                    let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if st.handover_begin.is_none() && !st.handover_committed {
                        st.handover_begin = Some(cb);
                    }
                }
            }
        }

        let mut handover_guard = HandoverRestoreGuard {
            state: &self.state,
            cb: handover_begin,
        };

        auth_msg.authorization_models = vec![AUTHORIZATION_MODEL_ROLES_V1.to_owned()];
        auth_msg.client_version = noxa_version::short();
        auth_msg.client_features = vec![
            CLIENT_FEATURE_POW.to_owned(),
            CLIENT_FEATURE_RETRY_HINT.to_owned(),
            CLIENT_FEATURE_GOODBYE.to_owned(),
            CLIENT_FEATURE_RESUME.to_owned(),
            CLIENT_FEATURE_BUSY.to_owned(),
            CLIENT_FEATURE_BOUND_LOGIN.to_owned(),
        ];
        if has_heartbeat {
            auth_msg
                .client_features
                .push(CLIENT_FEATURE_FAST_HEARTBEAT.to_owned());
        }
        if handover_guard.cb.is_some() {
            auth_msg.handover = true;
            auth_msg
                .client_features
                .push(CLIENT_FEATURE_HANDOVER.to_owned());
        }
        if let Some(pref) = &self.lobby_privacy_preference {
            auth_msg.hide_lobby_presence = pref();
        }

        let (mut dialed, dial_tls) = match self.dial_endpoint_with_meta(addr, trust_addr).await {
            Ok(pair) => pair,
            Err(err) => {
                if err.is_trust_terminal() {
                    self.mark_reconnect_terminal();
                }
                return Err(err);
            }
        };

        let server_binding = ratchet_binding_for(&dial_tls.fingerprint, "").unwrap_or_default();

        let mut proving = !auth_msg.password.is_empty()
            && !auth_msg.public_key.is_empty()
            && signer.is_some()
            && !server_binding.is_empty();
        let mut pending = auth_msg.clone();
        if proving {
            pending.password.clear();
            pending.public_key.clear();
            pending.resume_token.clear();
            pending.handover = false;
        }

        let first_frame =
            encode(MSG_AUTHENTICATE, &pending).map_err(|e| ConnError::Protocol(e.to_string()))?;
        self.write_handshake_frame(&mut dialed.stream, &first_frame)
            .await?;

        let mut pow_answered = false;
        let mut committed = false;
        let resp: AuthResponse;
        loop {
            let timeout = if committed {
                Duration::from_secs(15)
            } else {
                Duration::from_secs(5)
            };
            let frame = read_of_type(
                &mut dialed.stream,
                timeout,
                &[
                    MSG_AUTH_RESPONSE,
                    MSG_AUTH_CHALLENGE,
                    MSG_POW_CHALLENGE,
                    MSG_ERROR,
                ],
            )
            .await?;
            let mt = MessageType(frame.msg_type);

            if mt == MSG_ERROR {
                let err =
                    decode::<ProtoError>(Some(&frame)).unwrap_or_else(|_| ProtoError::default());
                return Err(ConnError::Server(err));
            }

            if mt == MSG_POW_CHALLENGE {
                if pow_answered {
                    return Err(ConnError::AuthRejected("proof of work rejected".to_owned()));
                }
                let ch = decode::<PowChallenge>(Some(&frame))
                    .map_err(|e| ConnError::Protocol(e.to_string()))?;
                let prefix = ch.prefix.clone();
                let nonce = tokio::task::spawn_blocking(move || solve_pow_challenge(&ch))
                    .await
                    .ok()
                    .flatten()
                    .ok_or_else(|| {
                        ConnError::AuthRejected(
                            "the server asked for an unsupported proof of work".to_owned(),
                        )
                    })?;
                pow_answered = true;
                let mut retry = pending.clone();
                retry.pow_prefix = prefix;
                retry.pow_nonce = nonce;
                let retry_frame = encode(MSG_AUTHENTICATE, &retry)
                    .map_err(|e| ConnError::Protocol(e.to_string()))?;
                self.write_handshake_frame(&mut dialed.stream, &retry_frame)
                    .await?;
                continue;
            }

            if mt == MSG_AUTH_CHALLENGE && proving {
                proving = false;
                let ch = decode::<AuthChallenge>(Some(&frame))
                    .map_err(|e| ConnError::Protocol(e.to_string()))?;
                if let Some(s) = &signer
                    && let Ok((sig, _)) = answer_challenge(&ch, &server_binding, s)
                {
                    auth_msg.public_key_proof = sig;
                }
                pending = auth_msg.clone();
                let next_frame = encode(MSG_AUTHENTICATE, &pending)
                    .map_err(|e| ConnError::Protocol(e.to_string()))?;
                self.write_handshake_frame(&mut dialed.stream, &next_frame)
                    .await?;
                continue;
            }

            if mt == MSG_AUTH_CHALLENGE {
                let Some(s) = &signer else {
                    return Err(ConnError::AuthRejected(
                        "server requested a challenge but no identity is available".to_owned(),
                    ));
                };
                if !auth_msg.password.is_empty() {
                    return Err(ConnError::AuthRejected(
                        "server requested a challenge but no identity is available".to_owned(),
                    ));
                }
                let ch = decode::<AuthChallenge>(Some(&frame))
                    .map_err(|e| ConnError::Protocol(e.to_string()))?;
                let (sig, pub_key) = match answer_challenge(&ch, &server_binding, s) {
                    Ok(pair) => pair,
                    Err(reason) => {
                        if login_reason_terminal(&reason) {
                            self.mark_reconnect_terminal();
                        }
                        return Err(ConnError::AuthRejected(reason));
                    }
                };
                let sig_frame = encode(
                    MSG_AUTH_SIGNATURE,
                    &AuthSignature {
                        unique_id: auth_msg.username.clone(),
                        public_key: pub_key,
                        signature: sig,
                        x25519_public_key: auth_msg.x25519_public_key.clone(),
                    },
                )
                .map_err(|e| ConnError::Protocol(e.to_string()))?;
                self.write_handshake_frame(&mut dialed.stream, &sig_frame)
                    .await?;
                continue;
            }

            let parsed = decode::<AuthResponse>(Some(&frame))
                .map_err(|e| ConnError::Protocol(e.to_string()))?;
            if proving && !parsed.ok && parsed.reason == REASON_NO_SERVER_BINDING {
                proving = false;
                pending = auth_msg.clone();
                let next_frame = encode(MSG_AUTHENTICATE, &pending)
                    .map_err(|e| ConnError::Protocol(e.to_string()))?;
                self.write_handshake_frame(&mut dialed.stream, &next_frame)
                    .await?;
                continue;
            }
            if parsed.ok
                && parsed.standby
                && !committed
                && let Some(begin) = handover_guard.cb.take()
            {
                if !begin() {
                    return Err(ConnError::AuthRejected(
                        "update handover cancelled".to_owned(),
                    ));
                }
                committed = true;
                {
                    let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    st.handover_committed = true;
                }
                let commit_frame = Frame::new(MSG_HANDOVER_COMMIT.raw(), b"{}".to_vec());
                self.write_handshake_frame(&mut dialed.stream, &commit_frame)
                    .await?;
                continue;
            }
            if parsed.standby {
                return Err(ConnError::AuthRejected(
                    REASON_HANDOVER_UNAVAILABLE.to_owned(),
                ));
            }
            if parsed.ok && handover_guard.cb.take().is_some() && !committed {
                let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                st.handover_committed = true;
            }
            if parsed.ok {
                let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                st.resume_token = if parsed.resume_token.is_empty() {
                    ScopedResumeToken::default()
                } else {
                    ScopedResumeToken {
                        server: resume_server.clone(),
                        account: login_account.clone(),
                        token: Zeroizing::new(parsed.resume_token.clone()),
                    }
                };
            }
            if parsed.ok
                && parsed.media_limits_revision != 0
                && !has_complete_auth_media_limits(&frame)
            {
                self.mark_reconnect_terminal();
                return Err(ConnError::AuthRejected(
                    "invalid server media limits".to_owned(),
                ));
            }
            resp = parsed;
            break;
        }

        if !resp.ok {
            if !login_reason_retryable(&resp.reason) {
                self.mark_reconnect_terminal();
            }
            let reason = if resp.reason.is_empty() {
                "authentication failed".to_owned()
            } else {
                resp.reason
            };
            return Err(ConnError::AuthRejected(reason));
        }

        if resp.authorization_model != AUTHORIZATION_MODEL_ROLES_V1 {
            self.mark_reconnect_terminal();
            return Err(ConnError::AuthRejected(
                "unsupported server authorization model; upgrade noXa".to_owned(),
            ));
        }
        if auth_msg.hide_lobby_presence
            && !resp
                .capabilities
                .iter()
                .any(|c| c == CAPABILITY_LOBBY_PRIVACY)
        {
            self.mark_reconnect_terminal();
            return Err(ConnError::AuthRejected(
                "this server does not support hiding lobby presence; upgrade the server or disable this privacy setting".to_owned(),
            ));
        }
        if resp.media_limits.is_some_and(|l| !l.valid())
            || (resp.media_limits_revision != 0 && resp.media_limits.is_none())
        {
            self.mark_reconnect_terminal();
            return Err(ConnError::AuthRejected(
                "invalid server media limits".to_owned(),
            ));
        }

        // Unseal global scope keys and MOTD before installing the connection.
        self.install_current_keys(0, &resp.chat_keys);
        let motd = self.open_motd(&resp);

        // Publish our signed E2EE key before installing the transport so an
        // early peer close or signing error fails Connect cleanly without
        // emitting disconnected (matching Go publishE2EKeyConn).
        let id = self
            .identity()
            .map_err(|e| ConnError::Io(format!("e2e key publish failed: {e}")))?;
        let record = signed_e2e_key_record(&id, &resp.unique_id)
            .map_err(|e| ConnError::Io(format!("e2e key publish failed: {e}")))?;
        let key_frame = encode(MSG_KEY_PUBLISH, &KeyPublish { public_key: record })
            .map_err(|e| ConnError::Protocol(e.to_string()))?;
        self.write_handshake_frame(&mut dialed.stream, &key_frame)
            .await
            .map_err(|e| ConnError::Io(format!("e2e key publish failed: {e}")))?;

        let caps = parse_capabilities(&resp.capabilities);
        let is_guest = if resp
            .capabilities
            .iter()
            .any(|c| c == CAPABILITY_OLM_ADMISSION)
        {
            resp.guest
        } else {
            auth_msg.anonymous
        };
        let keyless = resp.unique_id.starts_with("guest:");
        let addr_owned = if trust_addr.is_empty() {
            addr.to_owned()
        } else {
            trust_addr.to_owned()
        };
        let display_name = auth_msg.nickname;
        let hide_lobby_presence = auth_msg.hide_lobby_presence;

        let epoch = self.install_transport_with(dialed, dial_tls, move |st| {
            st.addr = addr_owned;
            st.client_id = resp.client_id;
            st.resume_token = if resp.resume_token.is_empty() {
                ScopedResumeToken::default()
            } else {
                ScopedResumeToken {
                    server: resume_server,
                    account: login_account,
                    token: Zeroizing::new(resp.resume_token),
                }
            };
            st.unique_id = resp.unique_id;
            st.device_id = resp.device_id;
            st.nickname = resp.nickname;
            st.display_name = display_name;
            st.is_guest = is_guest;
            st.keyless = keyless;
            st.authorization_model = resp.authorization_model;
            st.caps = caps;
            st.lobby_privacy_applied = hide_lobby_presence;
            st.ice_servers = resp.ice_servers;
            st.recommended_version = resp.client_recommended_version;
            st.relay_lease = RelayResponse::default();
            st.relay_refresh_at = None;
            st.media_limits = resp.media_limits.unwrap_or_default();
            st.media_limits_revision = resp.media_limits_revision;
            st.motd = motd;
            st.rules_pending = false;
            st.probe_until = None;
            st.transfer_epoch = st.transfer_epoch.wrapping_add(1);
            st.accepting_transfers = true;
        });

        self.remember_outbox_server();
        self.spawn_connection_loops(epoch);
        if caps.managed_relay {
            spawn_relay_renewal_loop(Arc::downgrade(self), epoch);
        }
        Ok(())
    }

    fn install_current_keys(&self, scope_id: i64, keys: &[noxa_netproto::ChannelKey]) {
        let Ok(id) = self.identity() else {
            return;
        };
        let Ok((own_pub, own_priv)) = id.x25519() else {
            return;
        };
        let own_priv = Zeroizing::new(own_priv);
        for ck in keys {
            if let Some(raw) = unseal_channel_key(ck, &own_pub, &own_priv) {
                self.scope_keys.put(scope_id, ck.key_id, *raw);
            }
        }
    }

    fn open_motd(&self, resp: &AuthResponse) -> String {
        if !resp.motd_enc {
            return resp.motd.clone();
        }
        let Some(key) = self.scope_keys.get(0, resp.motd_key_id) else {
            return String::new();
        };
        open_scope(&resp.motd, &key).unwrap_or_default()
    }

    async fn write_handshake_frame(
        &self,
        stream: &mut Box<dyn super::transport_probe::AsyncStream>,
        frame: &Frame,
    ) -> Result<(), ConnError> {
        let timeout = self.effective_write_timeout(frame.payload.len());
        let res = if !timeout.is_zero() {
            tokio::time::timeout(timeout, write_frame_async(stream, frame))
                .await
                .map_err(|_| ConnError::Timeout("write timeout".to_owned()))?
        } else {
            write_frame_async(stream, frame).await
        };
        if res.is_ok() {
            let debug_on = self
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .debug_frames;
            self.tee_frame_if_enabled("out", frame, debug_on);
        }
        res
    }

    fn install_transport_with(
        self: &Arc<Self>,
        dialed: DialedStream,
        tls: DialTlsMeta,
        init: impl FnOnce(&mut ConnState),
    ) -> u64 {
        let (read_half, mut write_half) = tokio::io::split(dialed.stream);
        let (tx, mut rx) = mpsc::channel::<OutboundWrite>(SEND_QUEUE_CAPACITY);
        let (shutdown_tx, mut shutdown_rx_read) = watch::channel(false);
        let mut shutdown_rx_write = shutdown_rx_read.clone();
        let (probe_tx, mut probe_rx) = watch::channel::<Option<Instant>>(None);

        let (epoch, old_shutdown, waiters) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let old = st.transport.take().map(|t| t.shutdown_tx);
            let waiters = drain_pending_locked(&mut st);
            st.epoch = st.epoch.wrapping_add(1);
            let epoch = st.epoch;
            st.closed = false;
            st.probe_until = None;
            apply_tls_meta_to_state(&mut st, &tls);
            st.transport = Some(ActiveTransport {
                epoch,
                transport: dialed.transport,
                remote_addr: dialed.remote_addr,
                tls,
                tx,
                shutdown_tx,
                probe_tx,
            });
            init(&mut st);
            (epoch, old, waiters)
        };
        if let Some(old) = old_shutdown {
            let _ = old.send(true);
        }
        notify_waiters_closed(waiters);

        // Writer task: owns write_half exclusively; zero mutexes held across I/O.
        // Each in-flight write races against shutdown so stalled sockets close promptly.
        let weak_writer = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = wait_shutdown(&mut shutdown_rx_write) => return,
                    maybe_msg = rx.recv() => {
                        let Some(msg) = maybe_msg else { return };
                        let write_fut = async {
                            if !msg.timeout.is_zero() {
                                match tokio::time::timeout(
                                    msg.timeout,
                                    write_frame_async(&mut write_half, &msg.frame),
                                )
                                .await
                                {
                                    Ok(r) => r,
                                    Err(_) => Err(ConnError::Timeout("write timeout".to_owned())),
                                }
                            } else {
                                write_frame_async(&mut write_half, &msg.frame).await
                            }
                        };
                        let (write_res, was_shutdown) = tokio::select! {
                            biased;
                            _ = wait_shutdown(&mut shutdown_rx_write) => (Err(ConnError::Closed), true),
                            res = write_fut => (res, false),
                        };
                        if was_shutdown {
                            drop(write_half);
                            let _ = msg.done.send(Err(ConnError::Closed));
                            return;
                        }
                        let failed = write_res.is_err();
                        let close_reason = match &write_res {
                            Err(ConnError::Timeout(_)) => CONTROL_CLOSE_WRITE_TIMEOUT,
                            Err(ConnError::Closed) => CONTROL_CLOSE_LOCAL,
                            Err(_) => CONTROL_CLOSE_WRITE_ERROR,
                            Ok(()) => CONTROL_CLOSE_LOCAL,
                        };
                        let _ = msg.done.send(write_res);
                        if failed {
                            drop(write_half);
                            if let Some(cm) = weak_writer.upgrade() {
                                cm.terminate_epoch(epoch, true, close_reason);
                            }
                            return;
                        }
                    }
                }
            }
        });

        // Read loop task: holds Weak<ConnManager> to avoid Arc cycles.
        let weak_reader = Arc::downgrade(self);
        let transport_kind = dialed.transport;
        tokio::spawn(async move {
            let mut reader = read_half;
            loop {
                let base_timeout = {
                    let Some(cm) = weak_reader.upgrade() else {
                        return;
                    };
                    cm.current_read_timeout()
                };
                match read_frame_with_deadlines(
                    &mut reader,
                    &mut probe_rx,
                    &mut shutdown_rx_read,
                    base_timeout,
                )
                .await
                {
                    Ok(frame) => {
                        let Some(cm) = weak_reader.upgrade() else {
                            return;
                        };
                        cm.clear_probe(epoch);
                        cm.dispatch_from(epoch, frame).await;
                    }
                    Err(err) => {
                        let reason = err.close_reason();
                        if let Some(cm) = weak_reader.upgrade()
                            && cm.terminate_epoch(epoch, true, reason)
                            && reason == CONTROL_CLOSE_READ_ERROR
                            && let FrameReadErr::Io(io_err) = err
                        {
                            warn!(
                                "control read failed {}",
                                read_failure_summary(transport_kind, &io_err)
                            );
                        }
                        return;
                    }
                }
            }
        });

        epoch
    }

    fn spawn_connection_loops(self: &Arc<Self>, epoch: u64) {
        let period = self.heartbeat_period();
        if period.is_zero() {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(period);
            let mut first = true;
            loop {
                if first {
                    first = false;
                    // Send an initial ping shortly after connect so the latency
                    // display populates immediately instead of waiting a full interval,
                    // without delaying shorter configured heartbeat periods.
                    tokio::time::sleep(period.min(Duration::from_millis(250))).await;
                    tick.reset();
                } else {
                    tick.tick().await;
                }
                let Some(cm) = weak.upgrade() else {
                    return;
                };
                if !cm.is_epoch_active(epoch) {
                    return;
                }
                let sent_at = Instant::now();
                match cm.write_on(epoch, MSG_PING, &Ping).await {
                    Ok(()) => {
                        let mut st = cm.state.lock().unwrap_or_else(PoisonError::into_inner);
                        if st.epoch == epoch && !st.closed {
                            st.pending_pings.retain(|(e, _)| *e == epoch);
                            if st.pending_pings.len() >= 8 {
                                st.pending_pings.pop_front();
                            }
                            st.pending_pings.push_back((epoch, sent_at));
                        }
                    }
                    Err(ConnError::SendQueueFull) => {
                        warn!("heartbeat skipped: control send queue full epoch={epoch}");
                    }
                    Err(_) => return,
                }
            }
        });
    }

    fn heartbeat_period(&self) -> Duration {
        let fast = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .caps
            .fast_heartbeat;
        if fast && self.heartbeat_interval > FAST_HEARTBEAT_INTERVAL {
            FAST_HEARTBEAT_INTERVAL
        } else {
            self.heartbeat_interval
        }
    }

    fn current_read_timeout(&self) -> Option<Duration> {
        let fast = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .caps
            .fast_heartbeat;
        let timeout = if fast && self.read_timeout > FAST_READ_TIMEOUT {
            FAST_READ_TIMEOUT
        } else {
            self.read_timeout
        };
        if timeout.is_zero() {
            None
        } else {
            Some(timeout)
        }
    }

    /// Computes the next read deadline given regular timeout and any pending
    /// liveness probe (`nextReadDeadline`).
    #[must_use]
    pub fn next_read_deadline(&self) -> Option<Instant> {
        let probe_until = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .probe_until;
        let regular = self.current_read_timeout().map(|d| Instant::now() + d);
        match (regular, probe_until) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Clears a pending liveness probe once any frame arrives on `epoch` (`clearProbe`).
    pub fn clear_probe(&self, epoch: u64) {
        let probe_tx = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(probe_tx) = st
                .transport
                .as_ref()
                .filter(|t| t.epoch == epoch && st.epoch == epoch)
                .map(|t| t.probe_tx.clone())
            else {
                return;
            };
            st.probe_until = None;
            probe_tx
        };
        let _ = probe_tx.send(None);
    }

    /// Sends a ping and shortens the read deadline to `timeout` so a dead
    /// connection after sleep fails promptly (`probeLiveness` in `conn_probe.go`).
    pub async fn probe_liveness(&self, timeout: Duration) -> bool {
        if timeout.is_zero() {
            return false;
        }
        let (epoch, until, probe_tx) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some((epoch, probe_tx)) =
                st.transport.as_ref().map(|t| (t.epoch, t.probe_tx.clone()))
            else {
                return false;
            };
            let until = Instant::now() + timeout;
            st.probe_until = Some(until);
            (epoch, until, probe_tx)
        };
        let _ = probe_tx.send(Some(until));
        let _ = self.write_on(epoch, MSG_PING, &Ping).await;
        true
    }

    // --- Writing & Request/Response Correlation ---

    fn effective_write_timeout(&self, payload_len: usize) -> Duration {
        if self.write_timeout.is_zero() {
            return Duration::ZERO;
        }
        let extra_secs = payload_len / MIN_UPLOAD_BYTES_PER_SECOND;
        self.write_timeout
            .checked_add(Duration::from_secs(u64::try_from(extra_secs).unwrap_or(0)))
            .unwrap_or(self.write_timeout)
    }

    /// Encodes and writes a control message on the currently attached transport.
    pub async fn write<T: WireEncode>(&self, mt: MessageType, msg: &T) -> Result<(), ConnError> {
        let epoch = {
            let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(t) = &st.transport else {
                return Err(ConnError::NotConnected);
            };
            t.epoch
        };
        self.write_on(epoch, mt, msg).await
    }

    /// Encodes and writes a control message pinned to `expected_epoch`.
    pub async fn write_on<T: WireEncode>(
        &self,
        expected_epoch: u64,
        mt: MessageType,
        msg: &T,
    ) -> Result<(), ConnError> {
        let frame = encode(mt, msg).map_err(|e| ConnError::Protocol(e.to_string()))?;
        self.write_frame_on(expected_epoch, frame).await
    }

    fn enqueue_frame_on(
        &self,
        expected_epoch: u64,
        frame: Frame,
    ) -> Result<EnqueuedWrite, ConnError> {
        let (tx, debug_frames) = {
            let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(t) = &st.transport else {
                return Err(ConnError::NotConnected);
            };
            if t.epoch != expected_epoch {
                return Err(ConnError::NotConnected);
            }
            (t.tx.clone(), st.debug_frames)
        };
        let timeout = self.effective_write_timeout(frame.payload.len());
        let (done_tx, done_rx) = oneshot::channel();
        let tee_copy = if debug_frames {
            Some(frame.clone())
        } else {
            None
        };
        tx.try_send(OutboundWrite {
            frame,
            timeout,
            done: done_tx,
        })
        .map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => ConnError::SendQueueFull,
            mpsc::error::TrySendError::Closed(_) => ConnError::Closed,
        })?;
        Ok(EnqueuedWrite { done_rx, tee_copy })
    }

    /// Writes a pre-encoded control frame pinned to `expected_epoch`.
    pub async fn write_frame_on(&self, expected_epoch: u64, frame: Frame) -> Result<(), ConnError> {
        let EnqueuedWrite { done_rx, tee_copy } = self.enqueue_frame_on(expected_epoch, frame)?;
        let res = done_rx.await.map_err(|_| ConnError::Closed)?;
        if res.is_ok()
            && let Some(f) = tee_copy
        {
            // Emitted after wire completion with zero locks held so re-entrant
            // sinks cannot deadlock.
            self.tee_frame_if_enabled("out", &f, true);
        }
        res
    }

    pub(crate) fn request_gate(&self, reply: MessageType) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self
            .request_gates
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(gate) = gates.get(&reply) {
            return Arc::clone(gate);
        }
        if gates.len() >= MAX_REQUEST_GATES {
            // Reclaim any unreferenced gates before inserting.
            gates.retain(|_, g| Arc::strong_count(g) > 1);
        }
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        gates.insert(reply, Arc::clone(&gate));
        gate
    }

    /// Sends a typed request and waits for `reply`, serializing same-reply
    /// requests via per-reply gates (`request`).
    pub async fn request<T: WireEncode>(
        &self,
        send: MessageType,
        reply: MessageType,
        msg: &T,
        timeout: Duration,
    ) -> Result<Frame, ConnError> {
        self.request_inner(None, send, reply, msg, timeout).await
    }

    /// Sends a typed request pinned strictly to `expected_epoch` (`requestOn`).
    pub async fn request_on<T: WireEncode>(
        &self,
        expected_epoch: u64,
        send: MessageType,
        reply: MessageType,
        msg: &T,
        timeout: Duration,
    ) -> Result<Frame, ConnError> {
        self.request_inner(Some(expected_epoch), send, reply, msg, timeout)
            .await
    }

    /// Like [`Self::request_on`], but sends nothing when `wanted` ended while
    /// the request waited for its turn.
    pub(crate) async fn request_on_while<T: WireEncode>(
        &self,
        wanted: &Weak<()>,
        expected_epoch: u64,
        send: MessageType,
        reply: MessageType,
        msg: &T,
        timeout: Duration,
    ) -> Result<Frame, ConnError> {
        let frame = encode(send, msg).map_err(|e| ConnError::Protocol(e.to_string()))?;
        let epoch = Some(expected_epoch);
        self.request_frame_inner(epoch, Some(wanted), send, reply, frame.payload, timeout)
            .await
    }

    /// Sends a pre-encoded request frame and waits for `reply`.
    pub async fn request_raw(
        &self,
        send: MessageType,
        reply: MessageType,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> Result<Frame, ConnError> {
        self.request_frame_inner(None, None, send, reply, payload, timeout)
            .await
    }

    async fn request_inner<T: WireEncode>(
        &self,
        expected_epoch: Option<u64>,
        send: MessageType,
        reply: MessageType,
        msg: &T,
        timeout: Duration,
    ) -> Result<Frame, ConnError> {
        let frame = encode(send, msg).map_err(|e| ConnError::Protocol(e.to_string()))?;
        self.request_frame_inner(expected_epoch, None, send, reply, frame.payload, timeout)
            .await
    }

    async fn request_frame_inner(
        &self,
        expected_epoch: Option<u64>,
        wanted: Option<&Weak<()>>,
        send: MessageType,
        reply: MessageType,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> Result<Frame, ConnError> {
        // Capture entry epoch BEFORE awaiting the per-reply gate so an
        // unpinned request cannot slip onto a reconnected session.
        let target_epoch = match expected_epoch {
            Some(want) => want,
            None => {
                let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(t) = &st.transport else {
                    return Err(ConnError::NotConnected);
                };
                t.epoch
            }
        };

        let gate = self.request_gate(reply);
        let _guard = gate.lock().await;
        if wanted.is_some_and(|wanted| wanted.strong_count() == 0) {
            return Err(ConnError::Closed);
        }

        let frame = Frame::new(send.0, payload);
        let drainable = can_drain_request(send, &frame.payload);
        let (res_tx, res_rx) = oneshot::channel();

        let (epoch, req_id) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(t) = &st.transport else {
                return Err(ConnError::NotConnected);
            };
            if t.epoch != target_epoch {
                return Err(ConnError::NotConnected);
            }
            if st.pending.contains_key(&reply) {
                return Err(ConnError::PendingRequestExists(reply));
            }
            if st.pending.len() >= MAX_PENDING_REQUESTS {
                return Err(ConnError::TooManyPendingRequests);
            }
            let epoch = t.epoch;
            st.next_pending_id = st.next_pending_id.wrapping_add(1);
            let req_id = st.next_pending_id;
            st.pending.insert(
                reply,
                PendingRequest {
                    id: req_id,
                    request: send,
                    result: Some(res_tx),
                    abandoned: false,
                    drain_cancel: None,
                },
            );
            (epoch, req_id)
        };

        // Cancellation-safe RAII guard ensuring a dropped future always cleans
        // up, drains, or terminates the pending slot.
        let mut pending_guard = PendingRequestGuard {
            cm: self,
            epoch,
            reply,
            req_id,
            drainable,
            sent: false,
            finished: false,
        };

        let EnqueuedWrite { done_rx, tee_copy } = self.enqueue_frame_on(epoch, frame)?;
        pending_guard.sent = true;
        let write_res = match done_rx.await {
            Ok(res) => res,
            Err(_) => {
                pending_guard.finished = true;
                return Err(ConnError::Closed);
            }
        };
        if let Err(err) = write_res {
            // The writer task already terminated `epoch` on write failure; mark
            // finished so Drop does not double-abandon or double-terminate.
            pending_guard.finished = true;
            return Err(err);
        }
        if let Some(f) = tee_copy {
            self.tee_frame_if_enabled("out", &f, true);
        }

        match tokio::time::timeout(timeout, res_rx).await {
            Ok(Ok(Ok(reply_frame))) => {
                pending_guard.finished = true;
                if MessageType(reply_frame.msg_type) == MSG_ERROR {
                    if let Ok(err_body) = decode::<ProtoError>(Some(&reply_frame)) {
                        return Err(ConnError::Server(err_body));
                    }
                    return Err(ConnError::Protocol("server error".to_owned()));
                }
                Ok(reply_frame)
            }
            Ok(Ok(Err(err))) => {
                pending_guard.finished = true;
                Err(err)
            }
            Ok(Err(_)) => {
                pending_guard.finished = true;
                Err(ConnError::Closed)
            }
            Err(_) => {
                pending_guard.finished = true;
                if drainable {
                    self.abandon_request(epoch, reply, req_id);
                } else {
                    self.terminate_epoch(epoch, true, CONTROL_CLOSE_REQUEST_TIMEOUT);
                }
                Err(ConnError::Timeout(format!("timeout waiting for {reply}")))
            }
        }
    }

    fn abandon_request(&self, epoch: u64, reply: MessageType, req_id: u64) {
        let (drain_delay, cancel_rx) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.epoch != epoch || st.transport.is_none() {
                return;
            }
            let Some(pending) = st.pending.get_mut(&reply) else {
                return;
            };
            if pending.id != req_id {
                return;
            }
            pending.abandoned = true;
            pending.result = None;
            let (cancel_tx, cancel_rx) = oneshot::channel();
            pending.drain_cancel = Some(cancel_tx);
            let delay = if self.request_drain_timeout.is_zero() {
                DEFAULT_REQUEST_DRAIN_TIMEOUT
            } else {
                self.request_drain_timeout
            };
            (delay, cancel_rx)
        };

        let weak = self.self_weak.clone();
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.terminate_epoch_if_abandoned(epoch, reply, req_id);
            return;
        };
        handle.spawn(async move {
            tokio::select! {
                biased;
                _ = cancel_rx => {}
                () = tokio::time::sleep(drain_delay) => {
                    if let Some(cm) = weak.upgrade() {
                        cm.terminate_epoch_if_abandoned(epoch, reply, req_id);
                    }
                }
            }
        });
    }

    fn terminate_epoch_if_abandoned(
        &self,
        expected_epoch: u64,
        reply: MessageType,
        req_id: u64,
    ) -> bool {
        let (shutdown_tx, waiters, cancels) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let matches = st
                .transport
                .as_ref()
                .is_some_and(|t| t.epoch == expected_epoch)
                && st
                    .pending
                    .get(&reply)
                    .is_some_and(|p| p.id == req_id && p.abandoned);
            if !matches {
                return false;
            }
            let shutdown_tx = st.transport.take().map(|t| t.shutdown_tx);
            let waiters = detach_state_locked(&mut st);
            let cancels = self.detach_transfers_locked();
            (shutdown_tx, waiters, cancels)
        };
        info!(
            "control connection closed reason={CONTROL_CLOSE_REQUEST_DRAIN_TIMEOUT} epoch={expected_epoch}"
        );
        signal_transfer_cancels(cancels);
        if let Some(tx) = shutdown_tx {
            let _ = tx.send(true);
        }
        notify_waiters_closed(waiters);
        self.emit("disconnected", Value::String(String::new()));
        true
    }

    // --- Frame Dispatch ---

    /// Dispatches a synthetic frame directly (used in tests and state replay).
    pub async fn dispatch(&self, frame: Frame) {
        self.dispatch_accepted(0, false, frame).await;
    }

    /// Dispatches a live frame from `epoch`, dropping it if `epoch` is no
    /// longer the installed connection (`dispatchFrom`).
    pub async fn dispatch_from(&self, epoch: u64, frame: Frame) {
        self.dispatch_accepted(epoch, true, frame).await;
    }

    async fn dispatch_accepted(&self, epoch: u64, check_source: bool, frame: Frame) {
        let mt = MessageType(frame.msg_type);
        let media_update = if mt == MSG_MEDIA_LIMITS_CHANGED {
            Some(decode_media_limits_changed(&frame))
        } else {
            None
        };
        let proto_err = if mt == MSG_ERROR {
            match decode::<ProtoError>(Some(&frame)) {
                Ok(e) => Some(e),
                Err(_) => return,
            }
        } else {
            None
        };

        enum Action {
            Drop,
            TerminateProtocolError,
            MediaLimitsUpdated {
                changed: bool,
            },
            DeliverWaiter {
                tx: oneshot::Sender<Result<Frame, ConnError>>,
            },
            SwallowAbandoned,
            DispatchUnsolicited,
        }

        let action = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if check_source && (st.transport.is_none() || st.epoch != epoch) {
                Action::Drop
            } else if let Some(update_res) = media_update {
                match update_res {
                    Err(_) => Action::TerminateProtocolError,
                    Ok(update) => {
                        if update.revision <= st.media_limits_revision {
                            Action::Drop
                        } else {
                            let changed = st.media_limits != update.limits;
                            st.media_limits = update.limits;
                            st.media_limits_revision = update.revision;
                            Action::MediaLimitsUpdated { changed }
                        }
                    }
                }
            } else if mt != MSG_ERROR {
                if let Some(mut pending) = st.pending.remove(&mt) {
                    if let Some(cancel) = pending.drain_cancel.take() {
                        let _ = cancel.send(());
                    }
                    if pending.abandoned {
                        Action::SwallowAbandoned
                    } else if let Some(tx) = pending.result.take() {
                        Action::DeliverWaiter { tx }
                    } else {
                        Action::SwallowAbandoned
                    }
                } else {
                    Action::DispatchUnsolicited
                }
            } else if let Some(err_body) = &proto_err
                && err_body.origin_type != 0
            {
                let origin = MessageType(err_body.origin_type);
                let matched_key = st
                    .pending
                    .iter()
                    .find(|(_, p)| p.request == origin)
                    .map(|(k, _)| *k);
                if let Some(reply_key) = matched_key
                    && let Some(mut pending) = st.pending.remove(&reply_key)
                {
                    if let Some(cancel) = pending.drain_cancel.take() {
                        let _ = cancel.send(());
                    }
                    if pending.abandoned {
                        Action::SwallowAbandoned
                    } else if let Some(tx) = pending.result.take() {
                        Action::DeliverWaiter { tx }
                    } else {
                        Action::SwallowAbandoned
                    }
                } else {
                    Action::DispatchUnsolicited
                }
            } else {
                Action::DispatchUnsolicited
            }
        };

        match action {
            Action::Drop => return,
            Action::TerminateProtocolError => {
                if check_source {
                    self.terminate_epoch(epoch, true, CONTROL_CLOSE_PROTOCOL_ERROR);
                }
                return;
            }
            Action::MediaLimitsUpdated { changed } => {
                self.tee_frame("in", &frame);
                if changed {
                    self.emit("media_limits_changed", Value::String(String::new()));
                }
                return;
            }
            Action::SwallowAbandoned => {
                self.tee_frame("in", &frame);
                return;
            }
            Action::DeliverWaiter { tx } => {
                self.tee_frame("in", &frame);
                let _ = tx.send(Ok(frame));
                return;
            }
            Action::DispatchUnsolicited => {
                self.tee_frame("in", &frame);
            }
        }

        match mt {
            MSG_SNAPSHOT => {
                let text = String::from_utf8_lossy(&frame.payload).into_owned();
                let accepted = {
                    let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if check_source && (st.transport.is_none() || st.epoch != epoch) {
                        false
                    } else {
                        st.last_snapshot = text.clone();
                        st.media_roster.note_snapshot(&frame.payload);
                        true
                    }
                };
                if accepted {
                    self.emit("snapshot", Value::String(text));
                }
            }
            MSG_EVENT => {
                if is_olm_doorbell(&frame.payload) {
                    if !check_source || self.is_epoch_active(epoch) {
                        self.emit("olm_pending", Value::String(String::new()));
                    }
                    return;
                }
                let text = String::from_utf8_lossy(&frame.payload).into_owned();
                let accepted = if is_roster_event(&frame.payload) {
                    let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if check_source && (st.transport.is_none() || st.epoch != epoch) {
                        false
                    } else {
                        st.media_roster.note_event(&text);
                        true
                    }
                } else {
                    !check_source || self.is_epoch_active(epoch)
                };
                if accepted {
                    self.emit("event", Value::String(text));
                }
            }
            MSG_CHANNEL_KEY => {
                let text = String::from_utf8_lossy(&frame.payload).into_owned();
                self.emit("channel_key", Value::String(text));
            }
            MSG_CHAT_KEY_BUNDLE => {
                let text = String::from_utf8_lossy(&frame.payload).into_owned();
                self.emit("chat_key_bundle", Value::String(text));
            }
            MSG_DEVICE_EVENT => {
                let text = String::from_utf8_lossy(&frame.payload).into_owned();
                self.emit("device_event", Value::String(text));
            }
            MSG_SUBSCRIPTION_STATE => {
                let text = String::from_utf8_lossy(&frame.payload).into_owned();
                let accepted = {
                    let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if check_source && (st.transport.is_none() || st.epoch != epoch) {
                        false
                    } else {
                        st.last_subscriptions = text.clone();
                        true
                    }
                };
                if accepted {
                    self.emit("subscriptions", Value::String(text));
                }
            }
            MSG_SERVER_RULES => {
                if check_source && !self.is_epoch_active(epoch) {
                    return;
                }
                let text = String::from_utf8_lossy(&frame.payload).into_owned();
                self.emit("server_rules", Value::String(text));
                if check_source
                    && self
                        .republish_e2e_key_after_rules(epoch, &frame)
                        .await
                        .is_err()
                {
                    self.emit(
                        "servererror",
                        Value::String(
                            "encryption identity publish failed after accepting server rules"
                                .to_owned(),
                        ),
                    );
                }
            }
            MSG_ICE_CANDIDATE => {
                let text = String::from_utf8_lossy(&frame.payload).into_owned();
                self.emit("ice", Value::String(text));
            }
            MSG_WEBRTC_OFFER => {
                let text = String::from_utf8_lossy(&frame.payload).into_owned();
                self.emit("offer", Value::String(text));
            }
            MSG_AVATAR_DATA => {
                let text = String::from_utf8_lossy(&frame.payload).into_owned();
                self.emit("avatar", Value::String(text));
            }
            MSG_ERROR => {
                if let Some(err_body) = proto_err {
                    if err_body.origin_type == 0 && check_source {
                        self.terminate_epoch(epoch, true, CONTROL_CLOSE_PROTOCOL_ERROR);
                    }
                    if err_body.message.contains("unknown message type") {
                        return;
                    }
                    // The user did not ask for it, so it is no message for them.
                    if MessageType(err_body.origin_type) == MSG_CHANNEL_SUBSCRIBE {
                        self.emit("subscription_refused", Value::String(err_body.message));
                        return;
                    }
                    self.emit(
                        "servererror",
                        Value::String(format!("{}: {}", err_body.code, err_body.message)),
                    );
                }
            }
            MSG_PING => {
                if check_source {
                    let _ = self.write_on(epoch, MSG_PONG, &Pong).await;
                } else {
                    let _ = self.write(MSG_PONG, &Pong).await;
                }
            }
            MSG_PONG => {
                let rtt_ms = {
                    let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if st.epoch == epoch {
                        let mut matched = None;
                        while let Some((e, sent)) = st.pending_pings.front().copied() {
                            if e < epoch {
                                st.pending_pings.pop_front();
                            } else if e == epoch {
                                st.pending_pings.pop_front();
                                matched =
                                    Some(sent.elapsed().as_millis().clamp(1, u32::MAX as u128)
                                        as u32);
                                break;
                            } else {
                                break;
                            }
                        }
                        matched
                    } else {
                        None
                    }
                };
                if let Some(ms) = rtt_ms {
                    self.emit("latency", serde_json::json!({ "rtt_ms": ms }));
                }
            }
            MSG_CHAT_BROADCAST | MSG_AUTH_RESPONSE => {}
            _ => {}
        }
    }

    /// Tracks pending server rules prompts and republishes the signed E2EE key
    /// record once rules are accepted on the same connection epoch
    /// (`republishE2EKeyAfterRules` in `client/e2e.go`).
    async fn republish_e2e_key_after_rules(&self, epoch: u64, frame: &Frame) -> Result<(), String> {
        if !matches!(
            serde_json::from_slice::<Value>(&frame.payload),
            Ok(Value::Object(_))
        ) {
            return Ok(());
        }
        let Ok(rules) = decode::<ServerRules>(Some(frame)) else {
            return Ok(());
        };
        let (id, uid) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.transport.as_ref().is_none_or(|t| t.epoch != epoch)
                || st.epoch != epoch
                || st.closed
            {
                return Ok(());
            }
            if !rules.hash.is_empty() {
                st.rules_pending = true;
                return Ok(());
            }
            if !rules.text.is_empty() || !st.rules_pending {
                return Ok(());
            }
            st.rules_pending = false;
            let Some(id) = st.identity.clone() else {
                return Ok(());
            };
            if st.unique_id.is_empty() {
                return Ok(());
            }
            (id, st.unique_id.clone())
        };
        let record = signed_e2e_key_record(&id, &uid)?;
        let current = {
            let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.transport.as_ref().is_some_and(|t| t.epoch == epoch)
                && st.epoch == epoch
                && !st.closed
                && st.unique_id == uid
                && st.identity.as_ref().is_some_and(|cur| {
                    cur.public_key == id.public_key && cur.x25519_public == id.x25519_public
                })
        };
        if !current {
            return Ok(());
        }
        self.write_on(epoch, MSG_KEY_PUBLISH, &KeyPublish { public_key: record })
            .await
            .map_err(|e| e.to_string())
    }

    // --- Disconnect & Termination ---

    /// Deliberately closes the connection after detaching state and sending a
    /// bounded best-effort `Goodbye` frame (`disconnect` in `client/conn.go`).
    pub async fn disconnect(&self) {
        let (detached, cancels) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let cancels = self.detach_transfers_locked();
            if let Some(transport) = st.transport.take() {
                let waiters = detach_state_locked(&mut st);
                (
                    Some((
                        transport.epoch,
                        transport.tx,
                        transport.shutdown_tx,
                        waiters,
                    )),
                    cancels,
                )
            } else {
                let waiters = drain_pending_locked(&mut st);
                drop(st);
                signal_transfer_cancels(cancels);
                notify_waiters_closed(waiters);
                return;
            }
        };
        signal_transfer_cancels(cancels);
        let Some((epoch, tx, shutdown_tx, waiters)) = detached else {
            return;
        };
        let goodbye = Goodbye {
            reason: if is_quit_for_update() {
                GOODBYE_REASON_UPDATE.to_owned()
            } else {
                String::new()
            },
        };
        if let Ok(frame) = encode(MSG_GOODBYE, &goodbye) {
            let (done_tx, done_rx) = oneshot::channel();
            if tx
                .try_send(OutboundWrite {
                    frame,
                    timeout: GOODBYE_WRITE_TIMEOUT,
                    done: done_tx,
                })
                .is_ok()
            {
                let _ = tokio::time::timeout(GOODBYE_WRITE_TIMEOUT, done_rx).await;
            }
        }
        let _ = shutdown_tx.send(true);
        info!("control connection closed reason={CONTROL_CLOSE_LOCAL} epoch={epoch}");
        notify_waiters_closed(waiters);
    }

    /// Synchronously detaches any active transport, cancels tracked transfers,
    /// and wakes pending waiters without sending a `Goodbye` frame. Used from
    /// cancellation `Drop` guards where `.await` cannot run.
    pub fn close_now(&self) {
        let (shutdown_tx, waiters, cancels) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let cancels = self.detach_transfers_locked();
            if let Some(transport) = st.transport.take() {
                let waiters = detach_state_locked(&mut st);
                (Some(transport.shutdown_tx), waiters, cancels)
            } else {
                let waiters = drain_pending_locked(&mut st);
                (None, waiters, cancels)
            }
        };
        signal_transfer_cancels(cancels);
        if let Some(tx) = shutdown_tx {
            let _ = tx.send(true);
        }
        notify_waiters_closed(waiters);
    }

    /// Single unexpected-termination owner: detaches only `expected_epoch`,
    /// wakes all pending waiters, clears per-connection state, and emits
    /// `"disconnected"` at most once (`terminateConn` in `client/conn.go`).
    pub fn terminate_epoch(
        &self,
        expected_epoch: u64,
        emit_disconnected: bool,
        reason: ControlCloseReason,
    ) -> bool {
        let (shutdown_tx, waiters, cancels) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let matches = st
                .transport
                .as_ref()
                .is_some_and(|t| t.epoch == expected_epoch);
            if !matches {
                return false;
            }
            let shutdown_tx = st.transport.take().map(|t| t.shutdown_tx);
            let waiters = detach_state_locked(&mut st);
            let cancels = self.detach_transfers_locked();
            (shutdown_tx, waiters, cancels)
        };
        info!("control connection closed reason={reason} epoch={expected_epoch}");
        signal_transfer_cancels(cancels);
        if let Some(tx) = shutdown_tx {
            let _ = tx.send(true);
        }
        notify_waiters_closed(waiters);
        if emit_disconnected {
            self.emit("disconnected", Value::String(String::new()));
        }
        true
    }

    // --- Event & Debug Telemetry ---

    pub fn emit(&self, name: &str, payload: Value) {
        if let Some(sink) = &self.sink {
            sink.emit(name, payload);
        }
    }

    pub fn tee_frame(&self, dir: &str, frame: &Frame) {
        let on = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .debug_frames;
        self.tee_frame_if_enabled(dir, frame, on);
    }

    /// Emits a redacted, UTF-8-safely-truncated `"debug_frame"` event when `on`
    /// is true (`teeFrameIfEnabled`).
    pub fn tee_frame_if_enabled(&self, dir: &str, frame: &Frame, on: bool) {
        if !on {
            return;
        }
        let mt = MessageType(frame.msg_type);
        let payload = if is_sensitive_frame(mt) {
            "[authentication material redacted]".to_owned()
        } else {
            let raw = String::from_utf8_lossy(&frame.payload);
            if raw.len() > 4000 {
                format!("{}…", truncate_utf8(&raw, 4000))
            } else {
                raw.into_owned()
            }
        };
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .unwrap_or(0);
        let summary = FrameSummary {
            dir: dir.to_owned(),
            kind: mt.to_string(),
            payload,
            at,
        };
        if let Ok(val) = serde_json::to_value(summary) {
            self.emit("debug_frame", val);
        }
    }
}

struct PendingRequestGuard<'a> {
    cm: &'a ConnManager,
    epoch: u64,
    reply: MessageType,
    req_id: u64,
    drainable: bool,
    sent: bool,
    finished: bool,
}

impl Drop for PendingRequestGuard<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if !self.sent {
            let mut st = self.cm.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.epoch == self.epoch
                && st
                    .pending
                    .get(&self.reply)
                    .is_some_and(|p| p.id == self.req_id && !p.abandoned)
            {
                st.pending.remove(&self.reply);
            }
        } else if self.drainable {
            self.cm.abandon_request(self.epoch, self.reply, self.req_id);
        } else {
            self.cm
                .terminate_epoch(self.epoch, true, CONTROL_CLOSE_REQUEST_TIMEOUT);
        }
    }
}

fn drain_pending_locked(st: &mut ConnState) -> Vec<oneshot::Sender<Result<Frame, ConnError>>> {
    let mut waiters = Vec::with_capacity(st.pending.len());
    for (_, mut pending) in st.pending.drain() {
        if let Some(cancel) = pending.drain_cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(tx) = pending.result.take() {
            waiters.push(tx);
        }
    }
    waiters
}

fn apply_tls_meta_to_state(st: &mut ConnState, meta: &DialTlsMeta) {
    st.tls_used = meta.tls_used;
    st.fingerprint = meta.fingerprint.clone();
    st.peer_certificate_der = meta.peer_certificate_der.clone();
    st.new_server = meta.new_server;
    st.cert_not_before = meta.cert_not_before;
    st.cert_not_after = meta.cert_not_after;
    st.cert_validity_trusted = meta.cert_validity_trusted;
}

fn detach_state_locked(st: &mut ConnState) -> Vec<oneshot::Sender<Result<Frame, ConnError>>> {
    let waiters = drain_pending_locked(st);
    st.ice_servers.clear();
    st.caps = ConnCapabilities::default();
    st.relay_lease = RelayResponse::default();
    st.relay_refresh_at = None;
    st.authorization_model.clear();
    st.motd.clear();
    st.tls_used = false;
    st.fingerprint.clear();
    st.peer_certificate_der.clear();
    st.new_server = false;
    st.cert_not_before = None;
    st.cert_not_after = None;
    st.cert_validity_trusted = false;
    st.last_subscriptions.clear();
    st.rules_pending = false;
    st.media_limits = MediaLimits::default();
    st.media_limits_revision = 0;
    st.closed = true;
    st.epoch = st.epoch.wrapping_add(1);
    st.probe_until = None;
    st.media_roster.clear();
    st.accepting_transfers = false;
    st.transfer_epoch = st.transfer_epoch.wrapping_add(1);
    waiters
}

fn notify_waiters_closed(waiters: Vec<oneshot::Sender<Result<Frame, ConnError>>>) {
    for tx in waiters {
        let _ = tx.send(Err(ConnError::Closed));
    }
}

fn signal_transfer_cancels(cancels: Vec<watch::Sender<bool>>) {
    for tx in cancels {
        let _ = tx.send(true);
    }
}

fn parse_capabilities(caps: &[String]) -> ConnCapabilities {
    let has = |cap: &str| caps.iter().any(|c| c == cap);
    let devices = has(CAPABILITY_DEVICES);
    let olm = has(CAPABILITY_OLM_ADMISSION) && has(CAPABILITY_OLM_DIRECTORY);
    ConnCapabilities {
        audio_state: has(CAPABILITY_AUDIO_STATE),
        lobby_privacy: has(CAPABILITY_LOBBY_PRIVACY),
        voice_telemetry: has(CAPABILITY_VOICE_TELEMETRY),
        stream_video_quality: has(CAPABILITY_STREAM_VIDEO_QUALITY),
        stream_diagnostics: has(CAPABILITY_STREAM_DIAGNOSTICS),
        stream_source_quality: has(CAPABILITY_STREAM_SOURCE_QUALITY),
        stream_codec: has(CAPABILITY_STREAM_CODEC),
        stream_hevc: has(CAPABILITY_STREAM_HEVC),
        stream_codec_refresh: has(CAPABILITY_STREAM_CODEC_REFRESH),
        stream_receiver_recovery: has(CAPABILITY_STREAM_RECEIVER_RECOVERY),
        conversation_activity: has(CAPABILITY_CONVERSATION_ACTIVITY),
        handover: has(CAPABILITY_HANDOVER),
        fast_heartbeat: has(CAPABILITY_FAST_HEARTBEAT),
        devices,
        web_login: has(CAPABILITY_WEB_LOGIN),
        link_preview: has(CAPABILITY_LINK_PREVIEW),
        spoken_names: has(CAPABILITY_SPOKEN_NAMES),
        shield: has(CAPABILITY_INGRESS_SHIELD),
        dm_devices: devices && has(CAPABILITY_DM_DEVICES),
        olm,
        media_e2ee: olm && media_e2ee_supported(caps),
        native_media_peer: has(CAPABILITY_NATIVE_MEDIA_PEER),
        managed_relay: has(CAPABILITY_MANAGED_RELAY),
    }
}
