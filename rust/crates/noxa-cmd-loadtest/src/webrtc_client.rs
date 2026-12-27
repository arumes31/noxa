//! Live WebRTC Opus RTP publisher and renegotiation responder built on
//! `noxa-webrtc` (`rtc` 0.21.5, `crypto-aws-lc-rs`, zero `ring`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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

/// Active WebRTC Opus publisher owned by one simulated loadtest client.
pub struct OpusPublisher {
    engine: Arc<Engine>,
    pc: Arc<PeerConnectionWrapper>,
    sender_task: Option<JoinHandle<()>>,
    cancel_tx: watch::Sender<bool>,
}

impl OpusPublisher {
    /// Returns the underlying `PeerConnectionWrapper`.
    #[must_use]
    pub fn peer(&self) -> &Arc<PeerConnectionWrapper> {
        &self.pc
    }

    /// Stops the 20ms RTP sender task and closes the peer connection and engine.
    pub fn close(mut self) {
        let _ = self.cancel_tx.send(true);
        if let Some(handle) = self.sender_task.take() {
            handle.abort();
        }
        self.pc.close();
        self.engine.close();
    }
}

impl Drop for OpusPublisher {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
        if let Some(handle) = self.sender_task.take() {
            handle.abort();
        }
        self.pc.close();
        self.engine.close();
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
    _relay_only: bool,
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
    let ice_urls: Vec<String> = supplied
        .iter()
        .flat_map(|s| s.urls.iter().cloned())
        .collect();
    let ice_refs: Vec<&str> = ice_urls.iter().map(String::as_str).collect();
    let network = if loopback {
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
    let st_state = Arc::clone(&stats);
    let cancel_state = cancel_rx.clone();
    engine.set_peer_state_handler(Arc::new(move |_cid: &str, state: ConnectionState| {
        if state == ConnectionState::Connected
            && connected
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            st_state.webrtc_ok.fetch_add(1, Ordering::Relaxed);
        }
        if state == ConnectionState::Failed && !*cancel_state.borrow() {
            st_state.webrtc_fail.fetch_add(1, Ordering::Relaxed);
        }
    }));

    let pc = engine
        .new_peer_connection(&format!("loadtest-{index}"))
        .map_err(|e| ProtocolError::Message(e.to_string()))?;

    let st_track = Arc::clone(&stats);
    pc.set_on_track(Arc::new(move |remote: Arc<RemoteTrack>| {
        if remote.is_video() {
            return;
        }
        let st = Arc::clone(&st_track);
        std::thread::spawn(move || {
            while remote.read_rtp().is_some() {
                st.record_received_rtp(index);
            }
        });
    }));

    let track = pc
        .add_track(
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
        )
        .map_err(|e| {
            pc.close();
            engine.close();
            ProtocolError::Message(e.to_string())
        })?;

    let local_sdp = pc.create_offer().map_err(|e| {
        pc.close();
        engine.close();
        ProtocolError::Message(e.to_string())
    })?;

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
        pc.close();
        engine.close();
        return Err(err);
    }

    let (answer, early_candidates, early_offer) =
        match read_webrtc_answer(reader, writer, Duration::from_secs(10), observe).await {
            Ok(v) => v,
            Err(err) => {
                pc.close();
                engine.close();
                return Err(err);
            }
        };

    if let Err(err) = pc.handle_answer(&answer.sdp) {
        pc.close();
        engine.close();
        return Err(ProtocolError::Message(err.to_string()));
    }

    for candidate in early_candidates {
        if let Err(err) = pc.add_ice_candidate(
            &candidate.candidate,
            Some(&candidate.sdp_mid),
            Some(candidate.sdp_mline_index),
        ) {
            pc.close();
            engine.close();
            return Err(ProtocolError::Message(err.to_string()));
        }
    }

    // The server can publish a renegotiation offer before the initial answer
    // reaches this reader. Apply it only after the first exchange is stable.
    if let Some(offer_frame) = early_offer
        && let Err(err) = answer_renegotiation(writer, &pc, &offer_frame).await
    {
        pc.close();
        engine.close();
        return Err(err);
    }

    let seed = random_bytes::<10>().map_err(|e| {
        pc.close();
        engine.close();
        ProtocolError::Message(format!("generating RTP identifiers: {e}"))
    })?;
    let (mut sequence, mut timestamp, ssrc) = read_rtp_identifiers(&seed[..]).map_err(|e| {
        pc.close();
        engine.close();
        ProtocolError::Message(format!("generating RTP identifiers: {e}"))
    })?;

    let (local_cancel_tx, mut local_cancel_rx) = watch::channel(false);
    let mut parent_cancel_rx = cancel_rx;
    let st_send = Arc::clone(&stats);
    let sender_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(20));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume the immediate first tick so packets are paced at 20ms.
        ticker.tick().await;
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
                    st_send.rtp_sent.fetch_add(1, Ordering::Relaxed);
                    sequence = sequence.wrapping_add(1);
                    timestamp = timestamp.wrapping_add(960);
                }
            }
        }
    });

    Ok(OpusPublisher {
        engine,
        pc,
        sender_task: Some(sender_task),
        cancel_tx: local_cancel_tx,
    })
}

/// Decodes a server `MsgWebRTCOffer`, applies it to `pc`, and writes the
/// resulting `MsgWebRTCAnswer` back on `writer`.
pub async fn answer_renegotiation<W: AsyncWrite + Unpin>(
    writer: &ControlWriter<W>,
    pc: &PeerConnectionWrapper,
    frame: &Frame,
) -> Result<(), ProtocolError> {
    let offer: WebRTCOffer =
        decode(Some(frame)).map_err(|e| ProtocolError::Message(e.to_string()))?;
    let answer_sdp = pc
        .handle_offer(&offer.sdp)
        .map_err(|e| ProtocolError::Message(e.to_string()))?;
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
