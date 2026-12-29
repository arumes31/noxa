//! Native publish-only screen video/audio sender with canonical Annex-B
//! normalization, framecrypt E2EE encryption, RFC 6184 H.264 packetization,
//! adaptive quality ladder, signaling candidate staging, and live `rtc` 0.21.5
//! (`crypto-aws-lc-rs`, zero `ring`) + `noxa-mediacc-gcc` transport wiring
//! (port of `internal/nativesender`).

pub mod h264;
pub mod ladder;
pub mod rtc_transport;

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use noxa_framecrypt::{Encryptor, Error as FrameCryptError, canonical_h264, split_annex_b};
use noxa_gocompat_time::Time;
use noxa_netproto::MEDIA_E2EE_VERSION;

pub use h264::H264Payloader;
pub use ladder::{
    ESTIMATE_SHARE, FPS60_MIN_BITRATE, FULL1080_MIN_BITRATE, Ladder, Level, UPGRADE_HEADROOM,
    UPGRADE_HOLD_NANOS,
};
pub use rtc_transport::{IceTransportPolicy, RtcPeerTransport, RtcTransportConfig};

/// Declared as slot `"screen"` in every native offer.
pub const TRACK_ID: &str = "noxa-native-screen";
pub const STREAM_ID: &str = "noxa-native";
pub const MTU: u16 = 1200;
pub const CLOCK_RATE: u32 = 90_000;
pub const H264_FMTP: &str =
    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f";
pub const MIN_BITRATE: i64 = 300_000;

/// Declared as slot `"screenaudio"` when the share includes audio.
pub const AUDIO_TRACK_ID: &str = "noxa-native-screenaudio";
pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_FRAME: u32 = 960; // 20 ms
pub const OPUS_FMTP: &str = "minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1";

/// Peer tag for the publish-only native media peer (`netproto.PeerNative`).
pub const PEER_NATIVE: &str = "native";

/// Capability string for servers accepting a native media peer.
pub const CAPABILITY_NATIVE_MEDIA_PEER: &str = "native-media-peer-v1";

const KEYFRAME_REQUEST_MIN_INTERVAL: Duration = Duration::from_millis(500);

/// Keeps 20 ms audio packets contiguous (`last + 960`) while following the
/// capture clock: after a gap greater than `2 * 960` samples it jumps forward
/// to `anchor`, and never moves backwards.
pub fn next_audio_timestamp(sent_any: bool, last: u32, anchor: u32) -> u32 {
    if !sent_any {
        return anchor;
    }
    let expected = last.wrapping_add(AUDIO_FRAME);
    let ahead = anchor.wrapping_sub(expected) as i32;
    if ahead > 2 * (AUDIO_FRAME as i32) {
        return anchor;
    }
    expected
}

/// Names the media slot one outbound track of a WebRTC offer occupies
/// (mirrors `netproto.TrackSlot`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackSlot {
    pub track_id: String,
    pub slot: String,
}

/// SDP offer sent by the native peer (mirrors `netproto.WebRTCOffer`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebRtcOffer {
    pub sdp: String,
    pub tracks: Vec<TrackSlot>,
    pub media_e2ee: String,
    pub peer: String,
}

/// SDP answer returned by the server (mirrors `netproto.WebRTCAnswer`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebRtcAnswer {
    pub sdp: String,
    pub peer: String,
}

/// Trickle ICE candidate (mirrors `netproto.ICECandidate`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceCandidate {
    pub candidate: String,
    pub sdp_mid: String,
    pub sdp_mline_index: u16,
    pub peer: String,
}

/// Connection state mirroring `webrtc.PeerConnectionState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerConnectionState {
    New,
    Connecting,
    Connected,
    Disconnected,
    Failed,
    Closed,
}

/// RTP header emitted by [`Sender::write_frame`] and [`Sender::write_audio`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    pub version: u8,
    pub marker: bool,
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

/// RTP packet emitted by [`Sender`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpPacket {
    pub header: RtpHeader,
    pub payload: Vec<u8>,
}

/// Incoming RTCP feedback packet relevant to [`Sender`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtcpFeedbackPacket {
    PictureLossIndication { media_ssrc: u32 },
    FullIntraRequest { media_ssrc: u32 },
    Other,
}

/// Carries the native peer's SDP and ICE over the control connection.
pub trait Signaling: Send + Sync {
    fn offer(&self, offer: WebRtcOffer) -> Result<WebRtcAnswer, Error>;
    fn candidate(&self, candidate: IceCandidate) -> Result<(), Error>;
}

/// Transport-layer statistics snapshot read by [`Sender::stats`].
///
/// `packets_sent` and `bytes_sent` report original (non-retransmitted) media
/// packets/bytes; [`Sender::stats`] adds `retransmitted_packets` and
/// `retransmitted_bytes` to compute totals matching Go's `Sender.Stats`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TransportStats {
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub retransmitted_packets: u64,
    pub retransmitted_bytes: u64,
    pub rtt: Duration,
    pub fraction_lost: f64,
    pub has_remote: bool,
    pub estimate_bps: i64,
}

/// Underlying WebRTC peer transport abstraction.
pub trait PeerTransport: Send + Sync {
    fn video_ssrc(&self) -> u32;
    fn rtx_ssrc(&self) -> u32 {
        0
    }
    fn audio_ssrc(&self) -> u32 {
        0
    }
    /// Registers the callback invoked whenever the transport gathers a local
    /// ICE candidate (including during [`Self::create_offer_sdp`]).
    fn set_local_candidate_handler(&self, _handler: Arc<dyn Fn(IceCandidate) + Send + Sync>) {}
    /// Registers the callback invoked on incoming RTCP feedback packets (PLI/FIR).
    fn set_rtcp_handler(&self, _handler: Arc<dyn Fn(Vec<RtcpFeedbackPacket>) + Send + Sync>) {}
    /// Registers the callback invoked on send-side bandwidth estimate updates (bits/s).
    fn set_estimate_handler(&self, _handler: Arc<dyn Fn(i64) + Send + Sync>) {}
    /// Registers the callback invoked on peer connection state transitions.
    fn set_connection_state_handler(
        &self,
        _handler: Arc<dyn Fn(PeerConnectionState) + Send + Sync>,
    ) {
    }
    /// Applies initial/min/max bitrate limits (bits/s) to the transport's
    /// bandwidth estimator prior to SDP negotiation.
    fn configure_bitrate(&self, _initial_bitrate: i64, _min_bitrate: i64, _max_bitrate: i64) {}
    fn create_offer_sdp(&self, has_audio: bool) -> Result<String, Error>;
    fn set_remote_answer_sdp(&self, sdp: &str) -> Result<(), Error>;
    fn add_ice_candidate(&self, candidate: IceCandidate) -> Result<(), Error>;
    fn connection_state(&self) -> PeerConnectionState;
    fn write_video_rtp(&self, packet: &RtpPacket) -> Result<(), Error>;
    fn write_audio_rtp(&self, packet: &RtpPacket) -> Result<(), Error>;
    fn transport_stats(&self) -> TransportStats {
        TransportStats::default()
    }
    fn close(&self) -> Result<(), Error>;
}

/// Errors returned by `noxa-nativesender`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Frame withheld to keep the stream decodable (key gap) or fail-closed
    /// without an active media key (`ErrDropped`).
    Dropped,
    /// Frame dropped because `framecrypt` reported an error (e.g. `NoKey`).
    DroppedWith(FrameCryptError),
    Closed,
    NoAudioTrack,
    MissingSignalingOrKeys,
    FrameCrypt(FrameCryptError),
    Signaling(String),
    Transport(String),
}

impl Error {
    /// Reports whether this error matches Go's `errors.Is(err, ErrDropped)`.
    pub fn is_dropped(&self) -> bool {
        matches!(self, Self::Dropped | Self::DroppedWith(_))
    }

    /// Reports whether this error wraps `framecrypt::Error::NoKey`.
    pub fn is_no_key(&self) -> bool {
        matches!(
            self,
            Self::DroppedWith(FrameCryptError::NoKey) | Self::FrameCrypt(FrameCryptError::NoKey)
        )
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dropped => f.write_str("native frame dropped"),
            Self::DroppedWith(err) => write!(f, "native frame dropped\n{err}"),
            Self::Closed => f.write_str("native sender closed"),
            Self::NoAudioTrack => f.write_str("native sender has no audio track"),
            Self::MissingSignalingOrKeys => f.write_str("native sender needs signaling and keys"),
            Self::FrameCrypt(err) => write!(f, "{err}"),
            Self::Signaling(msg) | Self::Transport(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DroppedWith(err) | Self::FrameCrypt(err) => Some(err),
            _ => None,
        }
    }
}

/// Configures one [`Sender`].
pub struct Config {
    pub signaling: Option<Arc<dyn Signaling>>,
    pub transport: Option<Arc<dyn PeerTransport>>,
    pub keys: Option<Arc<Mutex<Encryptor>>>,
    /// Optional `"self|screenaudio"` encryptor; `None` = video only.
    pub audio_keys: Option<Arc<Mutex<Encryptor>>>,
    /// Called on PLI/FIR from the SFU and after a key gap (throttled to 500 ms).
    ///
    /// Runs synchronously after [`Sender`] releases its internal lock; callers
    /// must not hold an encoder lock across [`Sender::write_frame`] that this
    /// callback also acquires.
    pub on_keyframe_request: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Called on bandwidth estimate updates (bits/s).
    pub on_estimate: Option<Arc<dyn Fn(i64) + Send + Sync>>,
    pub initial_bitrate: i64,
    pub max_bitrate: i64,
    /// Starting capture clock anchor. Defaults to the current wall clock
    /// (`SystemTime::now()`) if unset, matching Go's `time.Now()`.
    pub start_time: Option<Time>,
}

/// Cumulative sender counters plus transport snapshots.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stats {
    pub ssrc: u32,
    pub frames_sent: u64,
    pub keyframes_sent: u64,
    pub frames_dropped: u64,
    pub audio_ssrc: u32,
    pub audio_frames_sent: u64,
    pub audio_frames_dropped: u64,
    pub video_packets: u64,
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub retransmitted_packets: u64,
    pub retransmitted_bytes: u64,
    pub rtt: Duration,
    pub fraction_lost: f64,
    pub has_remote: bool,
    pub estimate_bps: i64,
}

struct SenderState {
    payloader: H264Payloader,
    seq: u16,
    start: Time,
    last_ts: u32,
    sent_any: bool,
    sps: Vec<u8>,
    pps: Vec<u8>,
    seq_header: Vec<u8>,
    key_gap: bool,
    last_keyframe_req: Option<Instant>,
    stats: Stats,
    closed: bool,
    answered: bool,
    held: Vec<IceCandidate>,
    audio_seq: u16,
    audio_last_ts: u32,
    audio_sent_any: bool,
}

/// Native publish-only media peer.
pub struct Sender {
    signaling: Arc<dyn Signaling>,
    transport: Arc<dyn PeerTransport>,
    keys: Arc<Mutex<Encryptor>>,
    audio_keys: Option<Arc<Mutex<Encryptor>>>,
    on_keyframe_request: Option<Arc<dyn Fn() + Send + Sync>>,
    on_estimate: Option<Arc<dyn Fn(i64) + Send + Sync>>,
    initial_bitrate: i64,
    max_bitrate: i64,
    ssrc: u32,
    audio_ssrc: u32,
    state: Arc<Mutex<SenderState>>,
}

fn current_wall_time() -> Time {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => Time::from_unix(d.as_secs() as i64, d.subsec_nanos() as i64),
        Err(e) => {
            let d = e.duration();
            let secs = -(d.as_secs() as i64);
            let nanos = -(d.subsec_nanos() as i64);
            Time::from_unix(secs, nanos)
        }
    }
}

fn stage_or_send_candidate(
    state_lock: &Mutex<SenderState>,
    signaling: &Arc<dyn Signaling>,
    mut candidate: IceCandidate,
) {
    candidate.peer = PEER_NATIVE.to_owned();
    let answered = {
        let mut state = state_lock.lock().expect("sender mutex");
        if !state.answered {
            state.held.push(candidate.clone());
            false
        } else {
            true
        }
    };
    if answered {
        let _ = signaling.candidate(candidate);
    }
}

impl Sender {
    /// Validates `cfg`, configures tracks and negotiates the native offer.
    pub fn new(cfg: Config) -> Result<Self, Error> {
        let (Some(signaling), Some(keys)) = (cfg.signaling, cfg.keys) else {
            return Err(Error::MissingSignalingOrKeys);
        };
        let has_audio = cfg.audio_keys.is_some();
        let max_bitrate = if cfg.max_bitrate <= 0 {
            8_000_000
        } else {
            cfg.max_bitrate
        };
        let min_bitrate = MIN_BITRATE.min(max_bitrate);
        let initial_bitrate = if cfg.initial_bitrate <= 0 {
            2_500_000_i64.min(max_bitrate)
        } else {
            cfg.initial_bitrate
        }
        .clamp(min_bitrate, max_bitrate);
        let transport: Arc<dyn PeerTransport> = match cfg.transport {
            Some(t) => {
                if cfg.initial_bitrate > 0 || cfg.max_bitrate > 0 {
                    t.configure_bitrate(initial_bitrate, min_bitrate, max_bitrate);
                }
                t
            }
            None => Arc::new(RtcPeerTransport::new(RtcTransportConfig {
                initial_bitrate,
                max_bitrate,
                min_bitrate,
                include_audio: has_audio,
                ..RtcTransportConfig::default()
            })?),
        };
        let ssrc = transport.video_ssrc();
        let audio_ssrc = if has_audio { transport.audio_ssrc() } else { 0 };
        let stats = Stats {
            ssrc,
            audio_ssrc,
            ..Stats::default()
        };

        let sender = Self {
            signaling,
            transport,
            keys,
            audio_keys: cfg.audio_keys,
            on_keyframe_request: cfg.on_keyframe_request,
            on_estimate: cfg.on_estimate,
            initial_bitrate,
            max_bitrate,
            ssrc,
            audio_ssrc,
            state: Arc::new(Mutex::new(SenderState {
                payloader: H264Payloader::default(),
                seq: 0,
                start: cfg.start_time.unwrap_or_else(current_wall_time),
                last_ts: 0,
                sent_any: false,
                sps: Vec::new(),
                pps: Vec::new(),
                seq_header: Vec::new(),
                key_gap: true,
                last_keyframe_req: None,
                stats,
                closed: false,
                answered: false,
                held: Vec::new(),
                audio_seq: 0,
                audio_last_ts: 0,
                audio_sent_any: false,
            })),
        };

        let state_ref = Arc::clone(&sender.state);
        let sig_ref = Arc::clone(&sender.signaling);
        sender
            .transport
            .set_local_candidate_handler(Arc::new(move |candidate| {
                stage_or_send_candidate(&state_ref, &sig_ref, candidate);
            }));

        if let Some(cb) = sender.on_keyframe_request.clone() {
            sender.transport.set_rtcp_handler(Arc::new(move |packets| {
                for pkt in packets {
                    if matches!(
                        pkt,
                        RtcpFeedbackPacket::PictureLossIndication { .. }
                            | RtcpFeedbackPacket::FullIntraRequest { .. }
                    ) {
                        cb();
                    }
                }
            }));
        }

        if let Some(cb) = sender.on_estimate.clone() {
            sender.transport.set_estimate_handler(cb);
        }

        if let Err(err) = sender.negotiate() {
            let _ = sender.transport.close();
            return Err(err);
        }
        Ok(sender)
    }

    /// Configured initial bitrate (after defaulting).
    pub fn initial_bitrate(&self) -> i64 {
        self.initial_bitrate
    }

    /// Configured maximum bitrate (after defaulting).
    pub fn max_bitrate(&self) -> i64 {
        self.max_bitrate
    }

    fn negotiate(&self) -> Result<(), Error> {
        let has_audio = self.audio_keys.is_some();
        let offer_sdp = self.transport.create_offer_sdp(has_audio)?;
        let mut tracks = vec![TrackSlot {
            track_id: TRACK_ID.to_owned(),
            slot: "screen".to_owned(),
        }];
        if has_audio {
            tracks.push(TrackSlot {
                track_id: AUDIO_TRACK_ID.to_owned(),
                slot: "screenaudio".to_owned(),
            });
        }
        let answer = self.signaling.offer(WebRtcOffer {
            sdp: offer_sdp,
            tracks,
            media_e2ee: MEDIA_E2EE_VERSION.to_owned(),
            peer: PEER_NATIVE.to_owned(),
        })?;
        self.transport.set_remote_answer_sdp(&answer.sdp)?;
        let held = {
            let mut state = self.state.lock().expect("sender mutex");
            state.answered = true;
            std::mem::take(&mut state.held)
        };
        for c in held {
            let _ = self.signaling.candidate(c);
        }
        Ok(())
    }

    /// Queues a locally gathered ICE candidate until the remote answer arrives,
    /// or forwards it immediately once answered.
    pub fn on_local_ice_candidate(&self, candidate: IceCandidate) {
        stage_or_send_candidate(&self.state, &self.signaling, candidate);
    }

    /// Adds a remote (server) ICE candidate.
    pub fn add_candidate(&self, candidate: IceCandidate) -> Result<(), Error> {
        self.transport.add_ice_candidate(candidate)
    }

    /// Exposes the peer connection state for fallback decisions.
    pub fn connection_state(&self) -> PeerConnectionState {
        self.transport.connection_state()
    }

    /// Registers a peer connection state observer (mirrors Go's
    /// `Sender.OnConnectionStateChange`).
    pub fn on_connection_state_change(
        &self,
        handler: Arc<dyn Fn(PeerConnectionState) + Send + Sync>,
    ) {
        self.transport.set_connection_state_handler(handler);
    }

    /// Dispatches received RTCP packets (invoking `on_keyframe_request` on PLI/FIR).
    pub fn handle_rtcp(&self, packets: &[RtcpFeedbackPacket]) {
        for pkt in packets {
            match pkt {
                RtcpFeedbackPacket::PictureLossIndication { .. }
                | RtcpFeedbackPacket::FullIntraRequest { .. } => {
                    if let Some(cb) = &self.on_keyframe_request {
                        cb();
                    }
                }
                RtcpFeedbackPacket::Other => {}
            }
        }
    }

    /// Delivers a send-side bandwidth estimate update to `on_estimate`.
    pub fn notify_estimate(&self, bps: i64) {
        if let Some(cb) = &self.on_estimate {
            cb(bps);
        }
    }

    /// Canonicalizes, encrypts, packetizes and sends one encoder access unit.
    pub fn write_frame(
        &self,
        au: &[u8],
        _keyframe: bool,
        seq_header: &[u8],
        captured: Time,
    ) -> Result<(), Error> {
        let mut trigger_keyframe = false;
        let packets: Vec<RtpPacket>;
        let key: bool;

        {
            let mut state = self.state.lock().expect("sender mutex");
            if state.closed {
                return Err(Error::Closed);
            }
            if !seq_header.is_empty() && seq_header != state.seq_header.as_slice() {
                state.seq_header = seq_header.to_vec();
                for nal in split_annex_b(seq_header) {
                    if let Some(&first) = nal.first() {
                        match first & 31 {
                            7 => state.sps = nal.to_vec(),
                            8 => state.pps = nal.to_vec(),
                            _ => {}
                        }
                    }
                }
            }
            let (canonical, is_key) = match canonical_h264(au, &state.sps, &state.pps) {
                Ok(res) => res,
                Err(err) => {
                    state.stats.frames_dropped += 1;
                    return Err(Error::FrameCrypt(err));
                }
            };
            key = is_key;
            if key {
                let nals = split_annex_b(&canonical);
                if nals.len() == 3 {
                    state.sps = nals[0].to_vec();
                    state.pps = nals[1].to_vec();
                }
            }
            if state.key_gap && !key {
                state.stats.frames_dropped += 1;
                if self.on_keyframe_request.is_some() {
                    let now = Instant::now();
                    let ready = state.last_keyframe_req.is_none_or(|prev| {
                        now.duration_since(prev) >= KEYFRAME_REQUEST_MIN_INTERVAL
                    });
                    if ready {
                        state.last_keyframe_req = Some(now);
                        trigger_keyframe = true;
                    }
                }
                drop(state);
                if trigger_keyframe && let Some(cb) = &self.on_keyframe_request {
                    cb();
                }
                return Err(Error::Dropped);
            }

            let elapsed_secs = (captured.sub(state.start) as f64) / 1e9;
            let mut ts = ((elapsed_secs * f64::from(CLOCK_RATE)) as i64) as u32;
            if state.sent_any
                && (ts == state.last_ts || ts.wrapping_sub(state.last_ts) >= (1u32 << 31))
            {
                ts = state.last_ts.wrapping_add(1);
            }

            let encrypted = {
                let mut enc = self.keys.lock().expect("keys mutex");
                enc.encrypt_h264(&canonical, self.ssrc, ts)
            };
            let encrypted = match encrypted {
                Ok(buf) => buf,
                Err(err) => {
                    state.stats.frames_dropped += 1;
                    state.key_gap = true;
                    return Err(Error::DroppedWith(err));
                }
            };
            state.key_gap = false;
            let payloads = state.payloader.payload(MTU, &encrypted);
            let total = payloads.len();
            packets = payloads
                .into_iter()
                .enumerate()
                .map(|(i, payload)| {
                    state.seq = state.seq.wrapping_add(1);
                    RtpPacket {
                        header: RtpHeader {
                            version: 2,
                            marker: i + 1 == total,
                            payload_type: 102,
                            sequence_number: state.seq,
                            timestamp: ts,
                            ssrc: self.ssrc,
                        },
                        payload,
                    }
                })
                .collect();
            state.last_ts = ts;
            state.sent_any = true;
        }

        let mut sent = 0u64;
        for packet in &packets {
            if let Err(err) = self.transport.write_video_rtp(packet) {
                if sent > 0 {
                    let mut state = self.state.lock().expect("sender mutex");
                    state.stats.video_packets += sent;
                }
                return Err(err);
            }
            sent += 1;
        }

        let mut state = self.state.lock().expect("sender mutex");
        state.stats.video_packets += sent;
        state.stats.frames_sent += 1;
        if key {
            state.stats.keyframes_sent += 1;
        }
        Ok(())
    }

    /// Encrypts and sends one 20 ms Opus packet captured at `captured`.
    pub fn write_audio(&self, packet: &[u8], captured: Time) -> Result<(), Error> {
        let rtp_pkt = {
            let mut state = self.state.lock().expect("sender mutex");
            if state.closed {
                return Err(Error::Closed);
            }
            let Some(audio_keys) = &self.audio_keys else {
                return Err(Error::NoAudioTrack);
            };
            let elapsed_secs = (captured.sub(state.start) as f64) / 1e9;
            let anchor = ((elapsed_secs * f64::from(AUDIO_RATE)) as i64) as u32;
            let ts = next_audio_timestamp(state.audio_sent_any, state.audio_last_ts, anchor);
            let encrypted = {
                let mut enc = audio_keys.lock().expect("audio keys mutex");
                enc.encrypt_opus(packet, self.audio_ssrc, ts)
            };
            let encrypted = match encrypted {
                Ok(buf) => buf,
                Err(err) => {
                    state.stats.audio_frames_dropped += 1;
                    return Err(Error::DroppedWith(err));
                }
            };
            state.audio_seq = state.audio_seq.wrapping_add(1);
            let pkt = RtpPacket {
                header: RtpHeader {
                    version: 2,
                    marker: !state.audio_sent_any,
                    payload_type: 111,
                    sequence_number: state.audio_seq,
                    timestamp: ts,
                    ssrc: self.audio_ssrc,
                },
                payload: encrypted,
            };
            state.audio_last_ts = ts;
            state.audio_sent_any = true;
            pkt
        };

        self.transport.write_audio_rtp(&rtp_pkt)?;
        let mut state = self.state.lock().expect("sender mutex");
        state.stats.audio_frames_sent += 1;
        Ok(())
    }

    /// Returns cumulative counters merged with the transport's latest snapshot.
    pub fn stats(&self) -> Stats {
        let mut out = self.state.lock().expect("sender mutex").stats;
        let ts = self.transport.transport_stats();
        out.estimate_bps = ts.estimate_bps;
        out.packets_sent = ts.packets_sent.saturating_add(ts.retransmitted_packets);
        out.bytes_sent = ts.bytes_sent.saturating_add(ts.retransmitted_bytes);
        out.retransmitted_packets = ts.retransmitted_packets;
        out.retransmitted_bytes = ts.retransmitted_bytes;
        if ts.has_remote {
            out.has_remote = true;
            out.rtt = ts.rtt;
            out.fraction_lost = ts.fraction_lost;
        }
        out
    }

    /// Tears the peer down.
    pub fn close(&self) -> Result<(), Error> {
        {
            let mut state = self.state.lock().expect("sender mutex");
            state.closed = true;
        }
        self.transport.close()
    }
}
