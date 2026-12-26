//! Phase 1 spike: a voice/video client of the Go relay without a browser and
//! without devices. It talks to the Go test bridge (`rust/research/
//! media-bridge.md`) as one more peer next to Chromium clients.
//!
//!   client-media call <bridge URL> <id> <send.wav> <out dir> [channel]
//!   client-media gen <tone|bursts> <file.wav> [seconds]
//!   client-media analyze <file.wav> [from s] [to s]
//!
//! `call` reads commands from stdin: `mark <name>` prints the counters,
//! `quit` closes the WAV files and leaves. Everything it reports is one JSON
//! object per line on stdout.

mod analyze;
mod crypto;
mod jitter;
mod keys;
mod video;

use bytes::BytesMut;
use crypto::Codec;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_OPUS, MIME_TYPE_VP8};
use rtc::peer_connection::event::{RTCPeerConnectionEvent, RTCTrackEvent};
use rtc::peer_connection::message::{RTCMessage, TaggedRTCMessage};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::transport::{CandidateConfig, CandidateHostConfig, RTCIceCandidate, RTCIceCandidateInit};
use rtc::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind};
use rtc::rtp_transceiver::{RTCRtpReceiverId, RTCRtpSenderId, RTCRtpTransceiverId};
use rtc::sansio::Protocol;
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;
use std::net::{SocketAddr, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn say(line: Value) {
    println!("{line}");
}

/// The test bridge: POST with a JSON body, no content type (media-bridge.md 1).
struct Bridge {
    url: String,
    agent: ureq::Agent,
}

impl Bridge {
    fn new(url: &str) -> Bridge {
        let config = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(10))).build();
        Bridge { url: url.to_owned(), agent: config.into() }
    }
    fn post(&self, path: &str, body: Value) -> Res<(u16, String)> {
        let mut response = self.agent.post(format!("{}{path}", self.url)).send(body.to_string())?;
        Ok((response.status().as_u16(), response.body_mut().read_to_string()?))
    }
    fn ok(&self, path: &str, body: Value) -> Res<Value> {
        let (status, text) = self.post(path, body)?;
        if status != 200 {
            return Err(format!("{path}: {status} {text}").into());
        }
        Ok(serde_json::from_str(&text)?)
    }
}

/// One m-section of the relay's description: which publication it carries.
/// The clients bind receivers by MID from the SDP text alone
/// (media-bridge.md 5.2); so does this one.
fn bindings(sdp: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for section in sdp.split("\r\nm=").skip(1) {
        let lines: Vec<&str> = section.lines().collect();
        let port_zero = lines[0].split(' ').nth(1) == Some("0");
        let unbound = port_zero || lines.iter().any(|l| *l == "a=inactive" || *l == "a=recvonly");
        let mid = lines.iter().find_map(|l| l.strip_prefix("a=mid:"));
        let track = lines.iter().find_map(|l| l.strip_prefix("a=msid:")).and_then(|v| v.split(' ').nth(1));
        if let (false, Some(mid), Some(track)) = (unbound, mid, track) {
            // A track id without "|" is the microphone of that client.
            out.insert(mid.to_owned(), if track.contains('|') { track.to_owned() } else { format!("{track}|mic") });
        }
    }
    out
}

#[derive(Default)]
struct VideoStats {
    packets: u64,
    frames: u64,
    decrypted: u64,
    keyframes: u64,
    decoded: u64,
    decode_errors: u64,
    waiting_for_keyframe: u64,
    pli_sent: u64,
    width: u32,
    height: u32,
    codec: String,
}

enum Decoder {
    Vp8(vp8_decoder::Decoder),
    H264(openh264::decoder::Decoder),
}

struct VideoIn {
    assembler: video::Assembler,
    decoder: Decoder,
    h264: bool,
    need_key: bool,
    last_pli: Option<Instant>,
    stats: VideoStats,
}

struct AudioIn {
    jitter: jitter::Jitter,
    wav: hound::WavWriter<std::io::BufWriter<std::fs::File>>,
}

/// Everything received for one publication ("A|mic").
#[derive(Default)]
struct Stream {
    audio: Option<AudioIn>,
    video: Option<VideoIn>,
    packets: u64,
    drops: BTreeMap<&'static str, u64>,
}

struct Call {
    bridge: Bridge,
    id: String,
    out: String,
    generation: u64,
    pc: RTCPeerConnection,
    sock: UdpSocket,
    local: SocketAddr,
    keys: keys::Keys,
    receivers: HashMap<String, RTCRtpReceiverId>, // rtc track id -> receiver
    bound: HashMap<String, String>,               // mid -> publication
    mids: HashMap<String, Option<String>>,        // rtc track id -> mid (cache)
    streams: BTreeMap<String, Stream>,
    payload_types: HashMap<u8, String>,
    // sending
    sender: RTCRtpSenderId,
    ssrc: u32,
    send_pt: u8,
    encoder: opus::Encoder,
    source: Vec<i16>,
    source_at: usize,
    seq: u16,
    timestamp: u32,
    sent: u64,
    sent_bytes: u64,
    send_nokey: u64,
    send_start: Instant,
    server_offers: u64,
}

fn media_engine() -> Res<MediaEngine> {
    let codec = |mime: &str, clock_rate, channels, fmtp: &str, payload_type| RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec { mime_type: mime.to_owned(), clock_rate, channels, sdp_fmtp_line: fmtp.to_owned(), rtcp_feedback: vec![] },
        payload_type,
        ..Default::default()
    };
    // The codecs the relay admits with encrypted media (media-bridge.md 5.4).
    let mut media = MediaEngine::default();
    media.register_codec(codec(MIME_TYPE_OPUS, 48000, 2, "minptime=10;useinbandfec=1", 111), RtpCodecKind::Audio)?;
    media.register_codec(codec(MIME_TYPE_VP8, 90000, 0, "", 96), RtpCodecKind::Video)?;
    media.register_codec(codec(MIME_TYPE_H264, 90000, 0, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f", 102), RtpCodecKind::Video)?;
    Ok(media)
}

impl Call {
    fn start(bridge_url: &str, id: &str, wav: &str, out: &str, channel: i64) -> Res<Call> {
        let bridge = Bridge::new(bridge_url);
        std::fs::create_dir_all(out)?;
        let source: Vec<i16> = hound::WavReader::open(wav)?.samples::<i16>().collect::<Result<_, _>>()?;
        bridge.ok("/register", json!({"ID": id, "Principal": format!("u-{id}"), "Device": format!("dev-{id}")}))?;
        let generation = bridge.ok("/begin", json!({"ID": id}))?["generation"].as_u64().unwrap_or(0);

        let sock = UdpSocket::bind("127.0.0.1:0")?;
        sock.set_read_timeout(Some(Duration::from_millis(1)))?;
        let local = sock.local_addr()?;
        let mut media = media_engine()?;
        let registry = register_default_interceptors(rtc::interceptor::Registry::new(), &mut media)?;
        let mut pc = RTCPeerConnectionBuilder::new().with_media_engine(media).with_interceptor_registry(registry).build(Instant::now())?;

        // My microphone: one sendrecv audio section, like the browser clients.
        let ssrc = u32::from_be_bytes(keys_random4());
        let track_id = format!("mic-{id}");
        let track = MediaStreamTrack::new(
            format!("stream-{id}"),
            track_id.clone(),
            track_id.clone(),
            RtpCodecKind::Audio,
            vec![RTCRtpEncodingParameters { rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(ssrc), ..Default::default() }, ..Default::default() }],
        );
        let sender = pc.add_track(track)?;

        let host = CandidateHostConfig {
            base_config: CandidateConfig { network: "udp".to_owned(), address: local.ip().to_string(), port: local.port(), component: 1, ..Default::default() },
            ..Default::default()
        }
        .new_candidate_host()?;
        let candidate = RTCIceCandidate::from(&host).to_json()?;
        pc.add_local_candidate(candidate.clone())?;

        // Same order as the desktop page: join, then the first offer.
        bridge.ok("/join", json!({"ID": id, "Channel": channel}))?;
        let offer = pc.create_offer(None)?;
        pc.set_local_description(Instant::now(), offer)?;
        let offer = pc.local_description().ok_or("no local description")?.sdp;
        let answer = bridge.ok("/offer", json!({"ID": id, "SDP": offer, "Slots": [{"track_id": track_id, "slot": "mic"}], "PeerGeneration": generation}))?;
        let answer = answer["sdp"].as_str().ok_or("no answer")?.to_owned();
        pc.set_remote_description(Instant::now(), RTCSessionDescription::answer(answer.clone())?)?;
        bridge.ok("/candidate", json!({"ID": id, "PeerGeneration": generation, "Candidate": candidate.candidate, "Mid": "0", "Index": 0}))?;

        let mut encoder = opus::Encoder::new(48000, opus::Channels::Mono, opus::Application::Voip)?;
        encoder.set_bitrate(opus::Bitrate::Bits(32000))?;
        encoder.set_inband_fec(true)?;
        encoder.set_packet_loss_perc(10)?;
        let me = keys::Member { client: id.to_owned(), principal: format!("u-{id}"), device: format!("dev-{id}") };
        let mut call = Call {
            bridge,
            id: id.to_owned(),
            out: out.to_owned(),
            generation,
            pc,
            sock,
            local,
            keys: keys::Keys::new(me, channel),
            receivers: HashMap::new(),
            bound: bindings(&answer),
            mids: HashMap::new(),
            streams: BTreeMap::new(),
            payload_types: HashMap::new(),
            sender,
            ssrc,
            send_pt: 111,
            encoder,
            source,
            source_at: 0,
            seq: u16::from_be_bytes([keys_random4()[0], keys_random4()[1]]),
            timestamp: u32::from_be_bytes(keys_random4()),
            sent: 0,
            sent_bytes: 0,
            send_nokey: 0,
            send_start: Instant::now(),
            server_offers: 0,
        };
        call.negotiated();
        say(json!({"ev": "joined", "id": id, "generation": generation, "local": local.to_string(), "bound": call.bound}));
        Ok(call)
    }

    /// After every new description: payload types and bindings may differ.
    fn negotiated(&mut self) {
        self.mids.clear();
        self.payload_types.clear();
        if let Some(mut sender) = self.pc.rtp_sender(self.sender) {
            if let Some(c) = sender.get_parameters().rtp_parameters.codecs.iter().find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_OPUS)) {
                self.send_pt = c.payload_type;
            }
        }
    }

    fn event(&mut self, event: &Value) -> Res<()> {
        let now = Instant::now();
        match event["type"].as_str() {
            Some("offer") => {
                // A server offer: answer it at once. The relay repeats an
                // unanswered offer after 2 s and gives up after 5 repeats.
                let sdp = event["sdp"].as_str().unwrap_or("").to_owned();
                self.server_offers += 1;
                match self.pc.set_remote_description(now, RTCSessionDescription::offer(sdp.clone())?) {
                    Ok(()) => {
                        let answer = self.pc.create_answer(None)?;
                        self.pc.set_local_description(now, answer)?;
                        let answer = self.pc.local_description().ok_or("no local description")?.sdp;
                        let (status, text) = self.bridge.post("/answer", json!({"ID": self.id, "SDP": answer}))?;
                        self.bound = bindings(&sdp);
                        self.negotiated();
                        say(json!({"ev": "server-offer", "n": self.server_offers, "answer_status": status, "error": if status == 200 { "" } else { text.trim() }, "bound": self.bound}));
                    }
                    // A repeated offer that was answered meanwhile.
                    Err(e) => say(json!({"ev": "server-offer-ignored", "error": e.to_string()})),
                }
            }
            Some("candidate") => {
                let init = RTCIceCandidateInit {
                    candidate: event["candidate"].as_str().unwrap_or("").to_owned(),
                    sdp_mid: Some(event["mid"].as_str().unwrap_or("0").to_owned()),
                    sdp_mline_index: Some(event["index"].as_u64().unwrap_or(0) as u16),
                    ..Default::default()
                };
                if let Err(e) = self.pc.add_remote_candidate(init) {
                    say(json!({"ev": "candidate-ignored", "error": e.to_string()}));
                }
            }
            Some("roster") => {
                self.keys.set_roster(&event["clients"], now);
                say(json!({"ev": "roster", "clients": event["clients"].as_array().map(|l| l.iter().map(|c| c["client_id"].clone()).collect::<Vec<_>>())}));
            }
            Some("control") => self.keys.control(event, now),
            _ => {}
        }
        Ok(())
    }

    /// The publication a received rtc track carries right now.
    fn publication(&mut self, track_id: &str) -> Option<String> {
        if !self.mids.contains_key(track_id) {
            let receiver = *self.receivers.get(track_id)?;
            let mid = self.pc.rtp_transceiver(RTCRtpTransceiverId::from(receiver)).and_then(|t| t.mid().clone());
            self.mids.insert(track_id.to_owned(), mid);
        }
        self.bound.get(self.mids.get(track_id)?.as_ref()?).cloned()
    }

    fn mime(&mut self, track_id: &str, payload_type: u8) -> Option<String> {
        if !self.payload_types.contains_key(&payload_type) {
            let receiver = *self.receivers.get(track_id)?;
            let mime = self.pc.rtp_receiver(receiver)?.get_parameters().rtp_parameters.codecs.iter().find(|c| c.payload_type == payload_type)?.rtp_codec.mime_type.to_lowercase();
            self.payload_types.insert(payload_type, mime);
        }
        self.payload_types.get(&payload_type).cloned()
    }

    fn rtp(&mut self, track_id: &str, packet: rtc::rtp::Packet, now: Instant) {
        let (Some(pid), Some(mime)) = (self.publication(track_id), self.mime(track_id, packet.header.payload_type)) else { return };
        if packet.payload.is_empty() {
            return;
        }
        let file = format!("{}/{}", self.out, pid.replace('|', "_"));
        let stream = self.streams.entry(pid.clone()).or_default();
        stream.packets += 1;
        if mime == "audio/opus" {
            // Audio: one RTP packet is one encrypted frame.
            match self.keys.decrypt(&pid, Codec::Opus, &packet.payload) {
                Ok(frame) => {
                    let audio = stream.audio.get_or_insert_with(|| AudioIn {
                        jitter: jitter::Jitter::new(Duration::from_millis(60)),
                        wav: hound::WavWriter::create(format!("{file}.wav"), hound::WavSpec { channels: 1, sample_rate: 48000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int }).expect("wav"),
                    });
                    audio.jitter.push(packet.header.sequence_number, frame, now);
                }
                Err(reason) => *stream.drops.entry(reason).or_default() += 1,
            }
            return;
        }
        let h264 = mime == "video/h264";
        if stream.video.as_ref().is_some_and(|v| v.h264 != h264) {
            stream.video = None; // the publication changed its codec
        }
        let video = stream.video.get_or_insert_with(|| VideoIn {
            assembler: video::Assembler::new(h264),
            decoder: if h264 { Decoder::H264(openh264::decoder::Decoder::new().expect("openh264")) } else { Decoder::Vp8(vp8_decoder::Decoder::new()) },
            h264,
            need_key: true,
            last_pli: None,
            stats: VideoStats { codec: mime.clone(), ..Default::default() },
        });
        video.stats.packets += 1;
        let header = &packet.header;
        let frames = video.assembler.push(header.sequence_number, header.timestamp, header.marker, packet.payload.clone(), now);
        for (frame, lost_before) in frames {
            video.stats.frames += 1;
            // Video: the whole frame is one encrypted unit.
            let frame = match self.keys.decrypt(&pid, if h264 { Codec::H264 } else { Codec::Vp8 }, &frame) {
                Ok(frame) => frame,
                Err(reason) => {
                    *stream.drops.entry(reason).or_default() += 1;
                    video.need_key = true; // the decoder missed a frame
                    continue;
                }
            };
            video.stats.decrypted += 1;
            let key = if h264 { frame.windows(4).any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == 5) } else { frame[0] & 1 == 0 };
            video.stats.keyframes += key as u64;
            if lost_before {
                video.need_key = true;
            }
            if video.need_key && !key {
                video.stats.waiting_for_keyframe += 1;
                continue;
            }
            let picture: Option<(Vec<u8>, u32, u32)> = match &mut video.decoder {
                Decoder::Vp8(d) => match d.decode(&frame) {
                    Ok(Some(p)) => Some((video::i420_to_rgb(&p.to_i420(), p.width as usize, p.height as usize), p.width, p.height)),
                    Ok(None) => continue,
                    Err(_) => None,
                },
                Decoder::H264(d) => match d.decode(&frame) {
                    Ok(Some(yuv)) => {
                        use openh264::formats::YUVSource;
                        let (w, h) = yuv.dimensions();
                        let mut rgb = vec![0u8; w * h * 3];
                        yuv.write_rgb8(&mut rgb);
                        Some((rgb, w as u32, h as u32))
                    }
                    Ok(None) => continue,
                    Err(_) => None,
                },
            };
            let Some((rgb, width, height)) = picture else {
                video.stats.decode_errors += 1;
                video.need_key = true;
                continue;
            };
            video.need_key = false;
            video.stats.decoded += 1;
            (video.stats.width, video.stats.height) = (width, height);
            // The first picture (a keyframe), then one much later (delta frames).
            if video.stats.decoded == 1 || video.stats.decoded % 60 == 0 {
                let name = format!("{file}-{}-{:04}.png", if h264 { "h264" } else { "vp8" }, video.stats.decoded);
                if let Err(e) = video::write_png(&name, &rgb, width, height) {
                    say(json!({"ev": "png-error", "error": e.to_string()}));
                } else {
                    say(json!({"ev": "png", "file": name, "width": width, "height": height, "frame": video.stats.decoded, "keyframe": key}));
                }
            }
        }
        // Ask for a keyframe while the decoder cannot go on, once a second.
        if video.need_key && video.last_pli.is_none_or(|at| now - at > Duration::from_secs(1)) {
            video.last_pli = Some(now);
            video.stats.pli_sent += 1;
            let media_ssrc = packet.header.ssrc;
            if let Some(receiver) = self.receivers.get(track_id).copied() {
                if let Some(mut receiver) = self.pc.rtp_receiver(receiver) {
                    let _ = receiver.write_rtcp(now, vec![Box::new(PictureLossIndication { sender_ssrc: 0, media_ssrc })]);
                }
            }
        }
    }

    /// Sends the microphone frames that are due: WAV -> Opus -> encrypt -> RTP.
    fn send_audio(&mut self, now: Instant) {
        while self.send_start + Duration::from_millis(20 * (self.sent + self.send_nokey)) <= now {
            let pcm: Vec<i16> = (0..960).map(|i| self.source[(self.source_at + i) % self.source.len()]).collect();
            self.source_at = (self.source_at + 960) % self.source.len();
            let mut packet = [0u8; 400];
            let Ok(n) = self.encoder.encode(&pcm, &mut packet) else { continue };
            self.timestamp = self.timestamp.wrapping_add(960);
            // No active key: the frame is dropped, never sent in clear.
            let Some(payload) = self.keys.encrypt_mic(&packet[..n], self.ssrc, self.timestamp) else {
                self.send_nokey += 1;
                continue;
            };
            self.seq = self.seq.wrapping_add(1);
            self.sent_bytes += payload.len() as u64;
            let rtp = rtc::rtp::Packet {
                header: rtc::rtp::header::Header { version: 2, marker: self.sent == 0, payload_type: self.send_pt, sequence_number: self.seq, timestamp: self.timestamp, ssrc: self.ssrc, ..Default::default() },
                payload: payload.into(),
            };
            if let Some(mut sender) = self.pc.rtp_sender(self.sender) {
                if let Err(e) = sender.write_rtp(now, rtp) {
                    if self.sent % 250 == 0 {
                        say(json!({"ev": "send-error", "error": e.to_string()}));
                    }
                }
            }
            self.sent += 1;
        }
    }

    fn stats(&self) -> Value {
        let streams: serde_json::Map<String, Value> = self
            .streams
            .iter()
            .map(|(pid, s)| {
                let mut v = json!({"packets": s.packets, "drops": s.drops});
                if let Some(a) = &s.audio {
                    let j = &a.jitter.stats;
                    v["audio"] = json!({"received": j.received, "out_of_order": j.out_of_order, "duplicate": j.duplicate, "late": j.late, "decoded": j.decoded,
                        "fec": j.fec, "concealed": j.concealed, "underruns": j.underruns, "resyncs": j.resyncs, "skipped": j.skipped, "max_depth": j.max_depth, "samples": j.samples});
                }
                if let Some(vid) = &s.video {
                    let t = &vid.stats;
                    v["video"] = json!({"codec": t.codec, "packets": t.packets, "frames": t.frames, "decrypted": t.decrypted, "keyframes": t.keyframes, "decoded": t.decoded,
                        "decode_errors": t.decode_errors, "waiting_for_keyframe": t.waiting_for_keyframe, "pli_sent": t.pli_sent, "width": t.width, "height": t.height,
                        "dropped_incomplete": vid.assembler.dropped_incomplete, "duplicate_packets": vid.assembler.duplicate_packets});
                }
                (pid.clone(), v)
            })
            .collect();
        json!({"sent": self.sent, "sent_bytes": self.sent_bytes, "send_nokey": self.send_nokey, "send_epoch": self.keys.send_epoch(), "server_offers": self.server_offers, "streams": streams})
    }

    fn run(&mut self) -> Res<()> {
        // Long poll of the bridge's event queue and stdin, each on a thread.
        let (tx, events) = mpsc::channel::<Value>();
        let (url, agent) = (format!("{}/events?id={}", self.bridge.url, self.id), self.bridge.agent.clone());
        std::thread::spawn(move || loop {
            let list = agent.get(&url).call().ok().and_then(|mut r| r.body_mut().read_to_string().ok()).and_then(|t| serde_json::from_str::<Value>(&t).ok());
            match list {
                Some(Value::Array(list)) => list.into_iter().for_each(|e| drop(tx.send(e))),
                _ => std::thread::sleep(Duration::from_millis(200)),
            }
        });
        let (tx, commands) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
            let _ = tx.send("quit".to_owned());
        });

        let mut buf = vec![0u8; 2000];
        let mut pcm = vec![];
        loop {
            // Network in.
            // The socket read waits at most 1 ms: that is the loop's clock.
            for _ in 0..64 {
                let Ok((n, from)) = self.sock.recv_from(&mut buf) else { break };
                let _ = self.pc.handle_read(TaggedBytesMut {
                    now: Instant::now(),
                    transport: TransportContext { local_addr: self.local, peer_addr: from, ecn: None, transport_protocol: TransportProtocol::UDP },
                    message: BytesMut::from(&buf[..n]),
                });
            }
            let now = Instant::now();
            if self.pc.poll_timeout().is_some_and(|at| at <= now) {
                let _ = self.pc.handle_timeout(now);
            }
            while let Some(event) = self.pc.poll_event() {
                match event {
                    RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnOpen(init)) => {
                        self.mids.remove(&init.track_id);
                        self.receivers.insert(init.track_id, init.receiver_id);
                    }
                    RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => say(json!({"ev": "connection", "state": state.to_string()})),
                    _ => {}
                }
            }
            while let Some(TaggedRTCMessage { message, .. }) = self.pc.poll_read() {
                if let RTCMessage::RtpPacket(track_id, packet) = message {
                    self.rtp(&track_id, packet, now);
                }
            }
            // Signalling and keys.
            while let Ok(event) = events.try_recv() {
                if let Err(e) = self.event(&event) {
                    say(json!({"ev": "event-error", "type": event["type"], "error": e.to_string()}));
                }
            }
            for (device, body) in self.keys.tick(now) {
                let reply = self.bridge.ok("/control", json!({"ID": self.id, "To": device, "Body": body}));
                say(json!({"ev": "control-sent", "to": device, "epoch": body["epoch"], "reply": reply.unwrap_or_else(|e| json!(e.to_string()))}));
            }
            for line in std::mem::take(&mut self.keys.log) {
                say(line);
            }
            // Media out and playout.
            self.send_audio(now);
            for stream in self.streams.values_mut() {
                if let Some(audio) = &mut stream.audio {
                    pcm.clear();
                    audio.jitter.pull(now, &mut pcm);
                    for s in &pcm {
                        audio.wav.write_sample(*s)?;
                    }
                }
            }
            while let Some(msg) = self.pc.poll_write() {
                let _ = self.sock.send_to(&msg.message, msg.transport.peer_addr);
            }
            match commands.try_recv().as_deref() {
                Ok("quit") => break,
                Ok(line) if line.starts_with("mark ") => say(json!({"ev": "mark", "name": line[5..].trim(), "stats": self.stats()})),
                _ => {}
            }
        }
        say(json!({"ev": "mark", "name": "end", "stats": self.stats()}));
        for (_, stream) in std::mem::take(&mut self.streams) {
            if let Some(audio) = stream.audio {
                audio.wav.finalize()?;
            }
        }
        let _ = self.bridge.post("/close", json!({"ID": self.id, "PeerGeneration": self.generation}));
        let _ = self.bridge.post("/leave", json!({"ID": self.id}));
        Ok(())
    }
}

fn keys_random4() -> [u8; 4] {
    let mut b = [0u8; 4];
    getrandom::fill(&mut b).expect("random");
    b
}

fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).map(String::as_str);
    match (arg(0), arg(1), arg(2), arg(3), arg(4)) {
        (Some("call"), Some(bridge), Some(id), Some(wav), Some(out)) => {
            Call::start(bridge, id, wav, out, arg(5).and_then(|c| c.parse().ok()).unwrap_or(1))?.run()
        }
        (Some("gen"), Some(kind), Some(file), seconds, _) => analyze::generate(kind, file, seconds.and_then(|s| s.parse().ok()).unwrap_or(10.0)),
        (Some("analyze"), Some(file), from, to, _) => {
            say(analyze::analyze(file, from.and_then(|s| s.parse().ok()), to.and_then(|s| s.parse().ok()))?);
            Ok(())
        }
        _ => Err("usage: client-media call <bridge> <id> <send.wav> <out dir> [channel] | gen <tone|bursts> <file> [s] | analyze <file> [from s] [to s]".into()),
    }
}
