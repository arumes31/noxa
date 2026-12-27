use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use noxa_framecrypt::{Encryptor, canonical_h264};
use noxa_gocompat_time::Time;
use noxa_nativesender::{
    AUDIO_TRACK_ID, Config, Error, H264Payloader, IceCandidate, Ladder, Level, PEER_NATIVE,
    PeerConnectionState, PeerTransport, RtpPacket, Sender, Signaling, TRACK_ID, WebRtcAnswer,
    WebRtcOffer,
};

fn decode_hex(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn parse_level(s: &str) -> Level {
    let parts: Vec<i64> = s.split(',').map(|p| p.parse().unwrap()).collect();
    Level {
        max_width: parts[0],
        max_height: parts[1],
        fps: parts[2],
        bitrate: parts[3],
    }
}

fn fmt_level(l: Level) -> String {
    format!("{},{},{},{}", l.max_width, l.max_height, l.fps, l.bitrate)
}

struct CaptureTransport {
    video_packets: Mutex<Vec<RtpPacket>>,
    audio_packets: Mutex<Vec<RtpPacket>>,
}

impl Signaling for CaptureTransport {
    fn offer(&self, _offer: WebRtcOffer) -> Result<WebRtcAnswer, Error> {
        Ok(WebRtcAnswer {
            sdp: "v=0\r\n".to_owned(),
            peer: PEER_NATIVE.to_owned(),
        })
    }

    fn candidate(&self, _candidate: IceCandidate) -> Result<(), Error> {
        Ok(())
    }
}

impl PeerTransport for CaptureTransport {
    fn video_ssrc(&self) -> u32 {
        0x1020_3040
    }

    fn audio_ssrc(&self) -> u32 {
        0x5060_7080
    }

    fn create_offer_sdp(&self, _has_audio: bool) -> Result<String, Error> {
        Ok("v=0\r\n".to_owned())
    }

    fn set_remote_answer_sdp(&self, _sdp: &str) -> Result<(), Error> {
        Ok(())
    }

    fn add_ice_candidate(&self, _candidate: IceCandidate) -> Result<(), Error> {
        Ok(())
    }

    fn connection_state(&self) -> PeerConnectionState {
        PeerConnectionState::Connected
    }

    fn write_video_rtp(&self, packet: &RtpPacket) -> Result<(), Error> {
        self.video_packets.lock().unwrap().push(packet.clone());
        Ok(())
    }

    fn write_audio_rtp(&self, packet: &RtpPacket) -> Result<(), Error> {
        self.audio_packets.lock().unwrap().push(packet.clone());
        Ok(())
    }

    fn close(&self) -> Result<(), Error> {
        Ok(())
    }
}

fn write_verify_frames(dir: PathBuf) {
    let material = [0x33u8; 32];
    let video_keys = Arc::new(Mutex::new(Encryptor::new()));
    let audio_keys = Arc::new(Mutex::new(Encryptor::new()));
    {
        let mut enc = video_keys.lock().unwrap();
        enc.set_key(1, 5, &material).unwrap();
        enc.activate(1).unwrap();
    }
    {
        let mut enc = audio_keys.lock().unwrap();
        enc.set_key(1, 5, &material).unwrap();
        enc.activate(1).unwrap();
    }
    let capture = Arc::new(CaptureTransport {
        video_packets: Mutex::new(Vec::new()),
        audio_packets: Mutex::new(Vec::new()),
    });
    let start = Time::from_unix(1_700_000_000, 0);
    let sender = Sender::new(Config {
        signaling: Some(capture.clone()),
        transport: Some(capture.clone()),
        keys: Some(video_keys),
        audio_keys: Some(audio_keys),
        on_keyframe_request: None,
        on_estimate: None,
        initial_bitrate: 0,
        max_bitrate: 0,
        start_time: Some(start),
    })
    .expect("new sender");

    let sps = [0x67u8, 0x42, 0xc0, 0x1f, 0x0f, 0xd9];
    let pps = [0x68u8, 0x87, 0xcb, 0x83];
    let mut big_slice = vec![0x65u8, 0x88];
    for i in 0..2500usize {
        big_slice.push(((i % 251) + 1) as u8);
    }

    let mut au1 = Vec::new();
    au1.extend_from_slice(&[0, 0, 0, 1]);
    au1.extend_from_slice(&sps);
    au1.extend_from_slice(&[0, 0, 1]);
    au1.extend_from_slice(&pps);
    au1.extend_from_slice(&[0, 0, 0, 1]);
    au1.extend_from_slice(&big_slice);

    let au2 = vec![0u8, 0, 0, 1, 0x41, 0x9a, 11, 22, 33, 44, 55, 66];

    let mut json_entries = Vec::new();
    for (idx, (au, is_key, opus)) in [
        (&au1[..], true, &[0xfc, 1, 2, 3, 4, 5][..]),
        (&au2[..], false, &[0xf8, 9, 8, 7][..]),
    ]
    .into_iter()
    .enumerate()
    {
        let (canonical, _) = canonical_h264(au, &sps, &pps).unwrap();
        let ts = start.add((idx as i64) * 33_000_000);
        capture.video_packets.lock().unwrap().clear();
        capture.audio_packets.lock().unwrap().clear();
        sender.write_frame(au, is_key, &[], ts).unwrap();
        sender.write_audio(opus, ts).unwrap();

        let video_pkts: Vec<RtpPacket> = capture.video_packets.lock().unwrap().clone();
        let audio_pkts: Vec<RtpPacket> = capture.audio_packets.lock().unwrap().clone();
        assert!(!video_pkts.is_empty());
        assert!(video_pkts.last().unwrap().header.marker);
        assert_eq!(audio_pkts.len(), 1);

        let pkts_json = video_pkts
            .iter()
            .map(|p| format!("\"{}\"", encode_hex(&p.payload)))
            .collect::<Vec<_>>()
            .join(",");
        json_entries.push(format!(
            "{{\"material_hex\":\"{}\",\"video_packets_hex\":[{pkts_json}],\"video_want_hex\":\"{}\",\"opus_sealed_hex\":\"{}\",\"opus_want_hex\":\"{}\"}}",
            encode_hex(&material),
            encode_hex(&canonical),
            encode_hex(&audio_pkts[0].payload),
            encode_hex(opus),
        ));
    }

    fs::write(
        dir.join("frames.json"),
        format!("[{}]", json_entries.join(",")),
    )
    .expect("write frames.json");
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/nativesender/golden.txt");
    let mut ladders: HashMap<String, Ladder> = HashMap::new();
    let mut count = 0usize;

    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "const" => {
                let val = match fields[1] {
                    "TrackID" => TRACK_ID.to_owned(),
                    "AudioTrackID" => AUDIO_TRACK_ID.to_owned(),
                    "ErrDropped" => Error::Dropped.to_string(),
                    other => panic!("unknown const {other}"),
                };
                format!("const\t{}\t{val}", fields[1])
            }
            "new_empty" => {
                let err = Sender::new(Config {
                    signaling: None,
                    transport: None,
                    keys: None,
                    audio_keys: None,
                    on_keyframe_request: None,
                    on_estimate: None,
                    initial_bitrate: 0,
                    max_bitrate: 0,
                    start_time: None,
                })
                .err()
                .expect("expected error");
                format!("new_empty\t{err}")
            }
            "ladder_new" => {
                let name = fields[1];
                let top = parse_level(fields[2]);
                let init_bps: i64 = fields[3].parse().unwrap();
                let l = Ladder::new(top, init_bps);
                let cur = l.current();
                ladders.insert(name.to_owned(), l);
                format!(
                    "ladder_new\t{name}\t{}\t{init_bps}\t{}",
                    fields[2],
                    fmt_level(cur)
                )
            }
            "ladder_update" => {
                let name = fields[1];
                let est: i64 = fields[2].parse().unwrap();
                let sec: i64 = fields[3].parse().unwrap();
                let nsec: i64 = fields[4].parse().unwrap();
                let l = ladders.get_mut(name).unwrap();
                let cur = l.update(est, Time::from_unix(sec, nsec));
                format!(
                    "ladder_update\t{name}\t{est}\t{sec}\t{nsec}\t{}",
                    fmt_level(cur)
                )
            }
            "h264_payload" => {
                let name = fields[1];
                let mtu: u16 = fields[2].parse().unwrap();
                let au = decode_hex(fields[3]);
                let mut payloader = H264Payloader::default();
                let pkts = payloader.payload(mtu, &au);
                let hexes = pkts
                    .iter()
                    .map(|p| encode_hex(p))
                    .collect::<Vec<_>>()
                    .join(",");
                format!("h264_payload\t{name}\t{mtu}\t{}\t{hexes}", fields[3])
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }

    if let Ok(out_dir) = env::var("NOXA_GOLDEN_OUT")
        && !out_dir.is_empty()
    {
        write_verify_frames(PathBuf::from(out_dir));
    }

    println!("golden nativesender: {count} lines");
}
