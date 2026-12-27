//! Repeats every line of `rust/golden/recorder/golden.txt`, which the Go
//! original printed via `rust/golden/recorder/gen.go`, and writes Rust-created
//! artifacts into `NOXA_GOLDEN_OUT` for Go `-verify` readback.

use std::env;
use std::fs;
use std::path::Path;

use noxa_gocompat_time::Time;
use noxa_recorder::{
    CaptureManifest, CaptureTrack, Config, ErrorKind, Recorder, build_sdp, build_stream_sdp,
    format_rfc3339_nano_utc, is_capture_media_name, parse_capture_manifest_channel, tap_id,
};
use noxa_webrtc::{RtcpGoodbye, RtpHeader, RtpPacket};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/recorder/golden.txt"
);

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn run_rust_golden() -> Vec<String> {
    let mut out = Vec::new();

    // 1. Config defaults & validation
    let cfg_cases = [
        Config {
            enabled: true,
            dir: "/tmp/rec".to_owned(),
            windows_acl_ready: true,
            ..Config::default()
        },
        Config {
            enabled: true,
            dir: "  /tmp/rec  ".to_owned(),
            ffmpeg_path: " ".to_owned(),
            format: " MP4 ".to_owned(),
            max_seconds: 3600,
            max_concurrent: 4,
            windows_acl_ready: true,
            ..Config::default()
        },
        Config {
            enabled: true,
            dir: String::new(),
            windows_acl_ready: true,
            ..Config::default()
        },
        Config {
            enabled: true,
            dir: "/tmp/rec".to_owned(),
            format: "mkv".to_owned(),
            windows_acl_ready: true,
            ..Config::default()
        },
        Config {
            enabled: true,
            dir: "/tmp/rec".to_owned(),
            max_seconds: -1,
            windows_acl_ready: true,
            ..Config::default()
        },
        Config {
            enabled: true,
            dir: "/tmp/rec".to_owned(),
            max_concurrent: 65,
            windows_acl_ready: true,
            ..Config::default()
        },
        Config {
            enabled: true,
            dir: "/tmp/rec".to_owned(),
            ffmpeg_path: "ff\0mpeg".to_owned(),
            windows_acl_ready: true,
            ..Config::default()
        },
        Config {
            enabled: true,
            dir: "/tmp/rec".to_owned(),
            video_args: Some(vec!["-c:v".to_owned(), "a\0b".to_owned()]),
            windows_acl_ready: true,
            ..Config::default()
        },
        Config {
            enabled: true,
            dir: "/tmp/rec".to_owned(),
            audio_args: Some(vec!["x".repeat(4097)]),
            windows_acl_ready: true,
            ..Config::default()
        },
    ];
    for (i, c) in cfg_cases.iter().enumerate() {
        let d = c.with_defaults();
        let err = d.validate();
        let ok = err.is_ok();
        let is_inv = err.as_ref().is_err_and(|e| e.is(ErrorKind::InvalidConfig));
        out.push(format!(
            "cfg_val\t{i}\t{}\t{}\t{}\t{ok}\t{is_inv}",
            d.ffmpeg_path.replace('\0', "\\x00"),
            d.format,
            d.max_concurrent
        ));
    }

    // 2. FFmpeg args construction
    let r_def = Recorder::new(
        Config {
            enabled: true,
            dir: "/tmp/rec".to_owned(),
            windows_acl_ready: true,
            ..Config::default()
        },
        None,
    );
    let r_cap = Recorder::new(
        Config {
            enabled: true,
            dir: "/tmp/rec".to_owned(),
            max_seconds: 14400,
            format: "mp4".to_owned(),
            video_args: Some(vec![
                "-c:v".to_owned(),
                "h264_nvenc".to_owned(),
                "-preset".to_owned(),
                "p1".to_owned(),
            ]),
            audio_args: Some(vec!["-c:a".to_owned(), "libopus".to_owned()]),
            windows_acl_ready: true,
            ..Config::default()
        },
        None,
    );
    out.push(format!(
        "args\tdef_both\t{}",
        r_def.build_args("in.sdp", "out.webm").join("|")
    ));
    out.push(format!(
        "args\tdef_audio\t{}",
        r_def
            .build_stream_args("in.sdp", "out.webm", "audio")
            .join("|")
    ));
    out.push(format!(
        "args\tdef_video\t{}",
        r_def
            .build_stream_args("in.sdp", "out.webm", "video")
            .join("|")
    ));
    out.push(format!(
        "args\tcap_both\t{}",
        r_cap.build_args("in.sdp", "out.mp4").join("|")
    ));
    out.push(format!(
        "args\tcap_video\t{}",
        r_cap
            .build_stream_args("in.sdp", "out.mp4", "video")
            .join("|")
    ));

    // 3. SDP construction
    let esc = |s: String| s.replace('\n', "\\n");
    out.push(format!("sdp\tboth\t{}", esc(build_sdp(40000, 40002))));
    out.push(format!(
        "sdp\taudio\t{}",
        esc(build_stream_sdp(40000, 0, "audio"))
    ));
    out.push(format!(
        "sdp\tvideo\t{}",
        esc(build_stream_sdp(0, 40002, "video"))
    ));

    // 4. Tap IDs
    for (ch, gen_id) in [(1i64, 1u64), (42, 7), (999, 123456)] {
        out.push(format!("tap_id\t{ch}\t{gen_id}\t{}", tap_id(ch, gen_id)));
    }

    // 5. Retention filename regexes
    let manifest_names = [
        "channel-1-0123456789abcdef0123456789abcdef.json",
        "channel-42-ffffffffffffffffffffffffffffffff.json",
        "channel-0-0123456789abcdef0123456789abcdef.json",
        "channel-1-0123456789ABCDEF0123456789abcdef.json",
        "channel-1-0123456789abcdef.json",
        "../channel-1-0123456789abcdef0123456789abcdef.json",
        "unrelated.txt",
    ];
    for name in manifest_names {
        match parse_capture_manifest_channel(name) {
            Some(ch) => out.push(format!("manifest_name\t{name}\ttrue\t{ch}")),
            None => out.push(format!("manifest_name\t{name}\tfalse\t")),
        }
    }

    let media_names = [
        "channel-1-20260101-120000.000000000-0123456789abcdef01234567.webm",
        "channel-99-20260807-235959.987654321-abcdef0123456789abcdef01.mp4",
        "channel-0-20260101-120000.000000000-0123456789abcdef01234567.webm",
        "channel-1-20260101-120000.000000000-0123456789abcdef01234567.mkv",
        "channel-1-20260101-120000.00000000-0123456789abcdef01234567.webm",
        "../channel-1-20260101-120000.000000000-0123456789abcdef01234567.webm",
        "channel-1-invalid.webm",
    ];
    for name in media_names {
        out.push(format!(
            "media_name\t{name}\t{}",
            is_capture_media_name(name)
        ));
    }

    // 6. Manifest JSON wire encoding
    // 2026-08-07T12:00:00.123456Z -> Unix secs = 1786104000
    let t_start = Time::from_unix(1_786_104_000, 123_456_000);
    let t_end = Time::from_unix(1_786_104_300, 0);
    let m = CaptureManifest {
        version: 1,
        channel_id: 7,
        started_at: format_rfc3339_nano_utc(t_start),
        ended_at: Some(format_rfc3339_nano_utc(t_end)),
        alignment: "server arrival offsets; approximate cross-source alignment".to_owned(),
        tracks: vec![CaptureTrack {
            publisher: "alice".to_owned(),
            slot: "mic".to_owned(),
            ssrc: 42,
            source_epoch: 3,
            codec: "opus".to_owned(),
            file: "channel-7-20260807-120000.123456000-0123456789abcdef01234567.webm".to_owned(),
            start_ms: 150,
            end_ms: 300000,
        }],
        notes: vec![
            "bob cam from 200ms not recorded: unsupported video codec \"video/H264\"".to_owned(),
        ],
        error: String::new(),
    };
    let manifest_json = serde_json::to_string(&m).unwrap();
    out.push(format!("manifest_json\t{manifest_json}"));

    // 7. RTCP Goodbye wire bytes
    let bye = RtcpGoodbye {
        sources: vec![42],
        reason: "recording stopped".to_owned(),
    }
    .marshal()
    .unwrap();
    out.push(format!("rtcp_bye\t{}", hex_lower(&bye)));

    // Write Rust artifacts for `gen.go -verify` when NOXA_GOLDEN_OUT is set.
    if let Ok(out_dir) = env::var("NOXA_GOLDEN_OUT")
        && !out_dir.is_empty()
    {
        let dir = Path::new(&out_dir);
        fs::write(dir.join("manifest.json"), &manifest_json).unwrap();
        fs::write(dir.join("input.sdp"), build_sdp(40000, 40002)).unwrap();
        let pkt = RtpPacket {
            header: RtpHeader {
                version: 2,
                payload_type: 111,
                sequence_number: 42,
                ssrc: 9001,
                ..RtpHeader::default()
            },
            payload: vec![0xde, 0xad, 0xbe, 0xef],
            padding_size: 0,
        };
        fs::write(dir.join("rtp.bin"), pkt.marshal().unwrap()).unwrap();
        let bye_verify = RtcpGoodbye {
            sources: vec![9001],
            reason: "recording stopped".to_owned(),
        }
        .marshal()
        .unwrap();
        fs::write(dir.join("bye.bin"), bye_verify).unwrap();
    }

    out
}

#[test]
fn golden() {
    let want_text = fs::read_to_string(GOLDEN).expect("read golden/recorder/golden.txt");
    let want: Vec<&str> = want_text.lines().collect();
    let got = run_rust_golden();
    assert_eq!(
        got.len(),
        want.len(),
        "golden line count mismatch: got {}, want {}",
        got.len(),
        want.len()
    );
    for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(g, w, "golden line {} mismatch", i + 1);
    }
    println!("golden recorder: {} lines", got.len());
}
