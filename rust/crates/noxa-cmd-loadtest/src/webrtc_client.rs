//! Live WebRTC Opus RTP publisher and renegotiation responder built on
//! `noxa-webrtc` (`rtc` 0.21.5, `crypto-aws-lc-rs`, zero `ring`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use noxa_netproto::{
    Frame, IceServer, MSG_WEBRTC_ANSWER, MSG_WEBRTC_OFFER, TrackSlot, WebRTCAnswer, WebRTCOffer,
    decode,
};
use noxa_webrtc::{
    ConnectionState, Engine, MEDIA_OPUS_PAYLOAD_TYPE, MIME_TYPE_OPUS, NetworkConfig,
    PeerConnectionWrapper, RemoteTrack, RtpCodecCapability, RtpHeader, RtpPacket,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::Stats;
use crate::nacl::random_bytes;
use crate::protocol::{ControlWriter, ProtocolError, read_rtp_identifiers, read_webrtc_answer};
use crate::relay::TurnRelay;

/// Extracts ICE server URLs from the server-supplied `IceServer` list.
///
/// `noxa_webrtc::Engine` does not allocate TURN relays; [`TurnRelay`] does that
/// for `-ice-relay-only`.
fn collect_ice_server_urls(supplied: &[IceServer]) -> Vec<String> {
    supplied
        .iter()
        .flat_map(|s| s.urls.iter().cloned())
        .collect()
}

/// Active WebRTC Opus publisher owned by one simulated loadtest client.
pub struct OpusPublisher {
    engine: Arc<Engine>,
    pc: Arc<PeerConnectionWrapper>,
    relay: Option<Arc<TurnRelay>>,
    sender_task: Option<JoinHandle<()>>,
    cancel_tx: watch::Sender<bool>,
    drain_stop: Arc<AtomicBool>,
    drain_thread: Option<std::thread::JoinHandle<()>>,
    closed: bool,
}

impl OpusPublisher {
    /// Returns the underlying `PeerConnectionWrapper`.
    #[must_use]
    pub fn peer(&self) -> &Arc<PeerConnectionWrapper> {
        &self.pc
    }

    /// The TURN allocation in use with `-ice-relay-only`.
    #[must_use]
    pub fn relay(&self) -> Option<&Arc<TurnRelay>> {
        self.relay.as_ref()
    }

    /// Stops the 20ms RTP sender task, stops the per-client remote-track drain
    /// thread, and closes the peer connection and engine on a blocking thread.
    pub async fn close(mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let _ = self.cancel_tx.send(true);
        self.drain_stop.store(true, Ordering::Release);
        if let Some(handle) = self.sender_task.take() {
            handle.abort();
            let _ = handle.await;
        }
        let pc = Arc::clone(&self.pc);
        let engine = Arc::clone(&self.engine);
        let drain = self.drain_thread.take();
        let _ = tokio::task::spawn_blocking(move || {
            pc.close();
            engine.close();
            if let Some(t) = drain {
                let _ = t.join();
            }
        })
        .await;
    }
}

impl Drop for OpusPublisher {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let _ = self.cancel_tx.send(true);
        self.drain_stop.store(true, Ordering::Release);
        if let Some(handle) = self.sender_task.take() {
            handle.abort();
        }
        self.pc.close();
        self.engine.close();
        if let Some(t) = self.drain_thread.take() {
            let _ = t.join();
        }
    }
}

/// Drains inbound audio RTP packets across all remote tracks of a single client
/// on one shared OS thread (O(N) total threads for N clients, never O(N²)).
fn run_track_drain_loop(
    track_rx: mpsc::Receiver<Arc<RemoteTrack>>,
    stop: Arc<AtomicBool>,
    stats: Arc<Stats>,
    index: usize,
) {
    let mut tracks: Vec<Arc<RemoteTrack>> = Vec::new();
    while !stop.load(Ordering::Acquire) {
        if tracks.is_empty() {
            match track_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(t) => tracks.push(t),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        while let Ok(t) = track_rx.try_recv() {
            tracks.push(t);
        }

        let mut any_packet = false;
        let mut i = 0;
        while i < tracks.len() {
            let mut closed = false;
            for _ in 0..64 {
                match tracks[i].read_rtp_timeout(Duration::ZERO) {
                    Ok(Some(_)) => {
                        stats.record_received_rtp(index);
                        any_packet = true;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }
            if closed {
                tracks.swap_remove(i);
            } else {
                i += 1;
            }
        }

        if !any_packet {
            match track_rx.recv_timeout(Duration::from_millis(5)) {
                Ok(t) => tracks.push(t),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    if tracks.is_empty() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
}

/// Creates a live `noxa-webrtc` peer, publishes an Opus track, negotiates the
/// initial SDP offer/answer (applying any early ICE candidates and at most one
/// early renegotiation offer), and starts sending valid 20ms Opus silence RTP
/// packets until `cancel_rx` fires.
#[allow(clippy::too_many_arguments)]
pub async fn start_opus_publisher<R, W, F>(
    reader: &mut R,
    writer: &ControlWriter<W>,
    supplied: &[IceServer],
    relay_only: bool,
    loopback: bool,
    cancel_rx: watch::Receiver<bool>,
    stats: Arc<Stats>,
    index: usize,
    observe: F,
) -> Result<OpusPublisher, ProtocolError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(&Frame) -> Result<(), ProtocolError>,
{
    let ice_urls = collect_ice_server_urls(supplied);
    // The engine takes no credentials and refuses TURN URIs without them. It
    // has no TURN client either: relaying is `TurnRelay`'s work.
    let ice_refs: Vec<&str> = ice_urls
        .iter()
        .map(String::as_str)
        .filter(|url| !url.starts_with("turn"))
        .collect();
    // With a relay the peer connection only talks to local sockets.
    let network = if loopback || relay_only {
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        }
    } else {
        NetworkConfig {
            udp_addr: "0.0.0.0:0".to_owned(),
            allowed_remote_cidrs: vec!["0.0.0.0/0".to_owned()],
            ..NetworkConfig::default()
        }
    };
    let engine = Engine::new_with_network(&ice_refs, false, network)
        .map_err(|e| ProtocolError::Message(e.to_string()))?;

    let connected = Arc::new(AtomicBool::new(false));
    let (connected_tx, mut connected_rx) = watch::channel(false);
    let st_state = Arc::clone(&stats);
    let cancel_state = cancel_rx.clone();
    engine.set_peer_state_handler(Arc::new(move |_cid: &str, state: ConnectionState| {
        if state == ConnectionState::Connected
            && connected
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            st_state.webrtc_ok.fetch_add(1, Ordering::Relaxed);
            let _ = connected_tx.send(true);
        }
        if state == ConnectionState::Failed && !*cancel_state.borrow() {
            st_state.webrtc_fail.fetch_add(1, Ordering::Relaxed);
        }
    }));

    let pc = engine
        .new_peer_connection(&format!("loadtest-{index}"))
        .map_err(|e| {
            engine.close();
            ProtocolError::Message(e.to_string())
        })?;

    let (track_tx, track_rx) = mpsc::channel::<Arc<RemoteTrack>>();
    let drain_stop = Arc::new(AtomicBool::new(false));
    let drain_stop_bg = Arc::clone(&drain_stop);
    let st_track = Arc::clone(&stats);
    let drain_thread = std::thread::Builder::new()
        .name(format!("loadtest-rtp-{index}"))
        .spawn(move || run_track_drain_loop(track_rx, drain_stop_bg, st_track, index))
        .map_err(|e| {
            pc.close();
            engine.close();
            ProtocolError::Message(format!("spawning RTP drain thread: {e}"))
        })?;

    pc.set_on_track(Arc::new(move |remote: Arc<RemoteTrack>| {
        if remote.is_video() {
            return;
        }
        let _ = track_tx.send(remote);
    }));

    let cleanup = |drain_stop: &AtomicBool,
                   drain_thread: Option<std::thread::JoinHandle<()>>,
                   pc: &PeerConnectionWrapper,
                   engine: &Engine| {
        drain_stop.store(true, Ordering::Release);
        pc.close();
        engine.close();
        if let Some(t) = drain_thread {
            let _ = t.join();
        }
    };
    let mut drain_opt = Some(drain_thread);

    let track = match pc.add_track(
        "noxa-load",
        "load-opus",
        false,
        RtpCodecCapability {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            channels: 2,
            ..RtpCodecCapability::default()
        },
        false,
    ) {
        Ok(t) => t,
        Err(e) => {
            cleanup(&drain_stop, drain_opt.take(), &pc, &engine);
            return Err(ProtocolError::Message(e.to_string()));
        }
    };

    let relay = if relay_only {
        let mut cancelled = cancel_rx.clone();
        let allocated = tokio::select! {
            allocated = TurnRelay::allocate(supplied, pc.local_udp_addr()) => allocated,
            Ok(_) = cancelled.wait_for(|&stop| stop) => {
                Err(ProtocolError::Message("allocating a TURN relay: cancelled".to_owned()))
            }
        };
        match allocated {
            Ok(relay) => Some(relay),
            Err(err) => {
                cleanup(&drain_stop, drain_opt.take(), &pc, &engine);
                return Err(err);
            }
        }
    } else {
        None
    };

    let mut local_sdp = match pc.create_offer() {
        Ok(s) => s,
        Err(e) => {
            cleanup(&drain_stop, drain_opt.take(), &pc, &engine);
            return Err(ProtocolError::Message(e.to_string()));
        }
    };

    if let Some(relay) = &relay {
        local_sdp = relay.local_sdp(&local_sdp);
    }

    if let Err(err) = writer
        .write_msg(
            MSG_WEBRTC_OFFER,
            &WebRTCOffer {
                sdp: local_sdp,
                tracks: vec![TrackSlot {
                    track_id: track.track_id().to_owned(),
                    slot: "mic".to_owned(),
                }],
                ..WebRTCOffer::default()
            },
        )
        .await
    {
        cleanup(&drain_stop, drain_opt.take(), &pc, &engine);
        return Err(err);
    }

    let (mut answer, early_candidates, early_offer) =
        match read_webrtc_answer(reader, writer, Duration::from_secs(10), observe).await {
            Ok(v) => v,
            Err(err) => {
                cleanup(&drain_stop, drain_opt.take(), &pc, &engine);
                return Err(err);
            }
        };

    if let Some(relay) = &relay {
        answer.sdp = relay.remote_sdp(&answer.sdp).await;
    }
    if let Err(err) = pc.handle_answer(&answer.sdp) {
        cleanup(&drain_stop, drain_opt.take(), &pc, &engine);
        return Err(ProtocolError::Message(err.to_string()));
    }

    for mut candidate in early_candidates {
        if let Some(relay) = &relay {
            let Some(stand_in) = relay.remote_candidate(&candidate.candidate).await else {
                continue;
            };
            candidate.candidate = stand_in;
        }
        if let Err(err) = pc.add_ice_candidate(
            &candidate.candidate,
            Some(&candidate.sdp_mid),
            Some(candidate.sdp_mline_index),
        ) {
            cleanup(&drain_stop, drain_opt.take(), &pc, &engine);
            return Err(ProtocolError::Message(err.to_string()));
        }
    }

    // The server can publish a renegotiation offer before the initial answer
    // reaches this reader. Apply it only after the first exchange is stable.
    if let Some(offer_frame) = early_offer
        && let Err(err) = answer_renegotiation(writer, &pc, relay.as_deref(), &offer_frame).await
    {
        cleanup(&drain_stop, drain_opt.take(), &pc, &engine);
        return Err(err);
    }

    let seed = match random_bytes::<10>() {
        Ok(s) => s,
        Err(e) => {
            cleanup(&drain_stop, drain_opt.take(), &pc, &engine);
            return Err(ProtocolError::Message(format!(
                "generating RTP identifiers: {e}"
            )));
        }
    };
    let (mut sequence, mut timestamp, ssrc) = match read_rtp_identifiers(&seed[..]) {
        Ok(ids) => ids,
        Err(e) => {
            cleanup(&drain_stop, drain_opt.take(), &pc, &engine);
            return Err(ProtocolError::Message(format!(
                "generating RTP identifiers: {e}"
            )));
        }
    };

    let (local_cancel_tx, mut local_cancel_rx) = watch::channel(false);
    let mut parent_cancel_rx = cancel_rx;
    let st_send = Arc::clone(&stats);
    let sender_task = tokio::spawn(async move {
        // Wait until ICE/DTLS reaches Connected before transmitting RTP so
        // pre-connection writes are never dropped by SRTP or counted prematurely.
        while !*connected_rx.borrow() {
            tokio::select! {
                _ = parent_cancel_rx.changed() => {
                    if *parent_cancel_rx.borrow() {
                        return;
                    }
                }
                _ = local_cancel_rx.changed() => {
                    if *local_cancel_rx.borrow() {
                        return;
                    }
                }
                res = connected_rx.changed() => {
                    if res.is_err() {
                        return;
                    }
                }
            }
        }
        if *parent_cancel_rx.borrow() || *local_cancel_rx.borrow() {
            return;
        }
        let mut ticker = tokio::time::interval(Duration::from_millis(20));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = parent_cancel_rx.changed() => {
                    if *parent_cancel_rx.borrow() {
                        return;
                    }
                }
                _ = local_cancel_rx.changed() => {
                    if *local_cancel_rx.borrow() {
                        return;
                    }
                }
                _ = ticker.tick() => {
                    let pkt = RtpPacket {
                        header: RtpHeader {
                            version: 2,
                            payload_type: MEDIA_OPUS_PAYLOAD_TYPE,
                            sequence_number: sequence,
                            timestamp,
                            ssrc,
                            ..RtpHeader::default()
                        },
                        payload: vec![0xF8, 0xFF, 0xFE],
                        padding_size: 0,
                    };
                    if track.write_rtp_packet(&pkt).is_err() {
                        if !*parent_cancel_rx.borrow() && !*local_cancel_rx.borrow() {
                            st_send.webrtc_fail.fetch_add(1, Ordering::Relaxed);
                        }
                        return;
                    }
                    st_send.record_sent_rtp(index);
                    sequence = sequence.wrapping_add(1);
                    timestamp = timestamp.wrapping_add(960);
                }
            }
        }
    });

    Ok(OpusPublisher {
        engine,
        pc,
        relay,
        sender_task: Some(sender_task),
        cancel_tx: local_cancel_tx,
        drain_stop,
        drain_thread: drain_opt,
        closed: false,
    })
}

/// Decodes a server `MsgWebRTCOffer`, applies it to `pc`, and writes the
/// resulting `MsgWebRTCAnswer` back on `writer`.
pub async fn answer_renegotiation<W: AsyncWrite + Unpin>(
    writer: &ControlWriter<W>,
    pc: &PeerConnectionWrapper,
    relay: Option<&TurnRelay>,
    frame: &Frame,
) -> Result<(), ProtocolError> {
    let mut offer: WebRTCOffer =
        decode(Some(frame)).map_err(|e| ProtocolError::Message(e.to_string()))?;
    if let Some(relay) = relay {
        offer.sdp = relay.remote_sdp(&offer.sdp).await;
    }
    let mut answer_sdp = pc
        .handle_offer(&offer.sdp)
        .map_err(|e| ProtocolError::Message(e.to_string()))?;
    if let Some(relay) = relay {
        answer_sdp = relay.local_sdp(&answer_sdp);
    }
    writer
        .write_msg(
            MSG_WEBRTC_ANSWER,
            &WebRTCAnswer {
                sdp: answer_sdp,
                ..WebRTCAnswer::default()
            },
        )
        .await
}
