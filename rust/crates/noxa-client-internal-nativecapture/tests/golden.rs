//! Repeats every line of rust/golden/client-internal-nativecapture/golden.txt,
//! which the Go original printed (see gen.go there for the format). When
//! NOXA_GOLDEN_OUT is set, also writes Rust-serialized JSON payloads so
//! `gen.go -verify` reads them back with Go's encoding/json.

use std::path::PathBuf;
use std::time::Duration;

use noxa_client_internal_nativecapture::{
    AUDIO_BITRATE, AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, AudioMode, Camera, Config,
    ERR_AUDIO_UNSUPPORTED, ERR_CAMERA_BUSY, ERR_OPUS_UNAVAILABLE, ERR_SOURCE_CLOSED,
    ERR_UNSUPPORTED, EncoderInfo, Error, LAYER_CAMERA, LAYER_DISPLAY, LAYER_OVERLAY,
    MAX_STUDIO_LAYERS, Monitor, Scene, Source, Window, audio_plan, cameras, foreground_window,
    monitors, start, start_audio, supported, thumbnails, window_state, windows,
};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/client-internal-nativecapture/golden.txt"
);

fn unhex(text: &str) -> String {
    let bytes: Vec<u8> = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect();
    String::from_utf8(bytes).expect("utf-8")
}

fn hex_str(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x}")).collect()
}

fn write_verify(out_dir: &Option<PathBuf>, name: &str, json: &str) {
    if let Some(dir) = out_dir {
        std::fs::write(dir.join(name), json).expect("write verify json");
    }
}

fn format_err<T>(res: Result<T, Error>, target: &Error) -> String {
    match res {
        Ok(_) => "ok".to_string(),
        Err(err) => format!("error\t{}\t{}", &err == target, hex_str(&err.to_string())),
    }
}

/// Compares two JSON documents structurally, treating integer-valued floats
/// (e.g. `1.0` vs `1`) as equal, while checking every key, string, bool and
/// array element strictly.
fn json_structurally_equal(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(fx), Some(fy)) => (fx - fy).abs() <= 1e-12,
            _ => x == y,
        },
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys.iter())
                    .all(|(x, y)| json_structurally_equal(x, y))
        }
        (Value::Object(xm), Value::Object(ym)) => {
            xm.len() == ym.len()
                && xm
                    .iter()
                    .all(|(k, v)| ym.get(k).is_some_and(|yv| json_structurally_equal(v, yv)))
        }
        _ => false,
    }
}

#[test]
fn every_line_of_the_golden_file() {
    let golden = std::fs::read_to_string(GOLDEN).expect("golden file");
    let out_dir = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from);
    let mut read = 0usize;

    for (at, line) in golden.lines().enumerate() {
        let line_number = at + 1;
        let (call, want) = line.split_once("\t=>\t").expect("separator");
        let fields: Vec<&str> = call.split('\t').collect();
        match fields[..] {
            ["const", name] => {
                let got = match name {
                    "AudioRate" => AUDIO_RATE.to_string(),
                    "AudioChannels" => AUDIO_CHANNELS.to_string(),
                    "AudioFrame" => AUDIO_FRAME.to_string(),
                    "AudioBitrate" => AUDIO_BITRATE.to_string(),
                    "AudioNone" => hex_str(AudioMode::None.as_str()),
                    "AudioApplication" => hex_str(AudioMode::Application.as_str()),
                    "AudioSystem" => hex_str(AudioMode::System.as_str()),
                    "MaxStudioLayers" => MAX_STUDIO_LAYERS.to_string(),
                    "LayerDisplay" => hex_str(LAYER_DISPLAY),
                    "LayerCamera" => hex_str(LAYER_CAMERA),
                    "LayerOverlay" => hex_str(LAYER_OVERLAY),
                    _ => panic!("line {line_number}: unknown const {name}"),
                };
                assert_eq!(got, want, "line {line_number}: {call}");
            }
            ["error", name] => {
                let got = match name {
                    "ErrUnsupported" => hex_str(ERR_UNSUPPORTED),
                    "ErrSourceClosed" => hex_str(ERR_SOURCE_CLOSED),
                    "ErrAudioUnsupported" => hex_str(ERR_AUDIO_UNSUPPORTED),
                    "ErrOpusUnavailable" => hex_str(ERR_OPUS_UNAVAILABLE),
                    "ErrCameraBusy" => hex_str(ERR_CAMERA_BUSY),
                    _ => panic!("line {line_number}: unknown error {name}"),
                };
                assert_eq!(got, want, "line {line_number}: {call}");
            }
            ["audio_plan", req_hex, window_str] => {
                let req = unhex(req_hex);
                let is_window: bool = window_str.parse().expect("bool");
                let got = audio_plan(&req, is_window)
                    .into_iter()
                    .map(AudioMode::as_str)
                    .collect::<Vec<_>>()
                    .join(",");
                assert_eq!(got, want, "line {line_number}: {call}");
            }
            ["supported"] => assert_eq!(supported().to_string(), want),
            ["cameras"] => assert_eq!(cameras().len().to_string(), want),
            ["monitors"] => assert_eq!(monitors().len().to_string(), want),
            ["windows"] => assert_eq!(windows().len().to_string(), want),
            ["foreground_window"] => assert_eq!(foreground_window().to_string(), want),
            ["window_state", hwnd_str] => {
                let hwnd: u64 = hwnd_str.parse().expect("u64");
                let (alive, minimized) = window_state(hwnd);
                assert_eq!(format!("{alive}\t{minimized}"), want);
            }
            ["thumbnails"] => {
                let got = thumbnails(&[], 320, 180, Duration::from_secs(1)).len();
                assert_eq!(got.to_string(), want);
            }
            ["start"] => {
                let got = format_err(start(Config::default(), |_| {}), &Error::Unsupported);
                assert_eq!(got, want);
            }
            ["start_audio", mode_str] => {
                let mode = AudioMode::parse(mode_str).expect("mode");
                let got = format_err(start_audio(mode, 123, |_| {}), &Error::AudioUnsupported);
                assert_eq!(got, want);
            }
            ["json", kind, idx_str] => {
                let go_json = unhex(want);
                let go_val: serde_json::Value =
                    serde_json::from_str(&go_json).expect("parse go json");
                let rust_json = match kind {
                    "source" => {
                        let v: Source = serde_json::from_str(&go_json).expect("decode Source");
                        serde_json::to_string(&v).expect("encode Source")
                    }
                    "encoder" => {
                        let v: EncoderInfo =
                            serde_json::from_str(&go_json).expect("decode EncoderInfo");
                        serde_json::to_string(&v).expect("encode EncoderInfo")
                    }
                    "window" => {
                        let v: Window = serde_json::from_str(&go_json).expect("decode Window");
                        serde_json::to_string(&v).expect("encode Window")
                    }
                    "monitor" => {
                        let v: Monitor = serde_json::from_str(&go_json).expect("decode Monitor");
                        serde_json::to_string(&v).expect("encode Monitor")
                    }
                    "camera" => {
                        let v: Camera = serde_json::from_str(&go_json).expect("decode Camera");
                        serde_json::to_string(&v).expect("encode Camera")
                    }
                    "scene" => {
                        let v: Scene = serde_json::from_str(&go_json).expect("decode Scene");
                        serde_json::to_string(&v).expect("encode Scene")
                    }
                    _ => panic!("line {line_number}: unknown json kind {kind}"),
                };
                let rust_val: serde_json::Value =
                    serde_json::from_str(&rust_json).expect("parse rust json");
                assert!(
                    json_structurally_equal(&rust_val, &go_val),
                    "line {line_number}: json mismatch\n  rust: {rust_json}\n    go: {go_json}"
                );
                write_verify(&out_dir, &format!("{kind}_{idx_str}.json"), &rust_json);
            }
            _ => panic!("line {line_number}: not a line this test knows: {line}"),
        }
        read += 1;
    }

    assert_eq!(read, golden.bytes().filter(|&b| b == b'\n').count());
    assert!(read > 0);
    println!("golden client-internal-nativecapture: {read} lines");
}
