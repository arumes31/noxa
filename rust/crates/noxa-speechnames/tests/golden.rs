//! Repeats every line of rust/golden/speechnames/golden.txt, which
//! rust/golden/speechnames/gen.go printed from the Go package. The header
//! of gen.go says what a line is.
//!
//! The fake synthesizer, its samples and the two shell scripts are the
//! ones of gen.go, written again here.
#![cfg(unix)]

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use noxa_speechnames::{
    Engine, EngineError, Error, PRONUNCIATIONS_FILE, SAMPLE_RATE, Service, SynthesisError,
    Synthesizer, key, normalize,
};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/speechnames/golden.txt"
);

fn unhex(text: &str) -> Vec<u8> {
    if text == "-" {
        return Vec::new();
    }
    assert!(text.len().is_multiple_of(2), "hex {text}");
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "-".to_owned();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A folder of this test that is removed at the end.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let nanos = SystemTime::UNIX_EPOCH.elapsed().expect("clock").as_nanos();
        let dir =
            std::env::temp_dir().join(format!("golden-speechnames-{}-{nanos}", std::process::id()));
        fs::create_dir(&dir).expect("scratch folder");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// What the fake synthesizer says for a text: `samples` of gen.go.
fn samples(text: &str) -> Vec<f64> {
    let rate = SAMPLE_RATE as usize;
    let (mut length, mut from, mut to) = (rate, rate / 10, rate * 6 / 10);
    let mut amplitude = 0.1 + 0.01 * (text.len() % 40) as f64;
    let (period, mut offset, mut every) = (40 + text.len() % 7, 0.0, 1);
    if text.starts_with("Silent") {
        return vec![0.0; length];
    } else if text.starts_with("Short") {
        to = from + 100;
    } else if text.starts_with("Long") {
        (length, to) = (5 * rate, 5 * rate - rate / 10);
    } else if text.starts_with("Loud") {
        amplitude = 1.0;
    } else if text.starts_with("Spiky") {
        (amplitude, every) = (0.5, 16);
    } else if text.starts_with("Quiet") {
        amplitude = 0.004;
    } else if text.starts_with("Dc") {
        offset = 0.25;
    } else if text.starts_with("Edge") {
        (from, to) = (0, length);
    }
    let mut out = vec![offset; length];
    for (i, v) in out.iter_mut().enumerate() {
        if i >= from && i < to && i % every == 0 {
            let half = (period / 2) as f64;
            *v += amplitude * (((i % period) as f64 - half) / half);
        }
    }
    if text.starts_with("Nan") {
        out[5000] = f64::NAN;
    } else if text.starts_with("Inf") {
        out[5000] = f64::INFINITY;
    } else if text.starts_with("NegInf") {
        out[5000] = f64::NEG_INFINITY;
    }
    out
}

/// The synthesizer of a service: `fake` of gen.go.
#[derive(Clone)]
struct Fake(Arc<FakeState>);

struct FakeState {
    down: bool,
    release: watch::Sender<bool>,
    calls: Mutex<Vec<String>>,
}

impl Synthesizer for Fake {
    async fn synthesize(&self, language: &str, text: &str) -> Result<Vec<f64>, SynthesisError> {
        let call = format!("{language}:{}", hex(text.as_bytes()));
        self.0.calls.lock().expect("lock").push(call);
        if self.0.down {
            return Err(SynthesisError::Engine("exec: not found".into()));
        } else if text.starts_with("Crash") {
            return Err(SynthesisError::Engine("exit status 134".into()));
        } else if text.starts_with("Odd") {
            return Err(SynthesisError::Other("odd name".into()));
        } else if text.starts_with("Gate") {
            let mut released = self.0.release.subscribe();
            released.wait_for(|open| *open).await.expect("the gate");
        }
        Ok(samples(text))
    }
}

struct Run {
    base: Scratch,
    dir: PathBuf,
    synth: Fake,
    service: Service<Fake>,
}

fn ago(seconds: &str) -> SystemTime {
    SystemTime::now() - Duration::from_secs(seconds.parse().expect("seconds"))
}

fn set_used(path: &Path, at: SystemTime) {
    let file = fs::OpenOptions::new().write(true).open(path).expect("open");
    file.set_times(fs::FileTimes::new().set_accessed(at).set_modified(at))
        .expect("set the times");
}

/// The contents of a folder as gen.go lists them.
fn listing(dir: &Path) -> String {
    fn walk(dir: &Path, prefix: &str, found: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("folder") {
            let entry = entry.expect("entry");
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            let kind = entry.file_type().expect("type");
            if kind.is_dir() {
                walk(&entry.path(), &format!("{name}/"), found);
                found.push(format!("{name}/"));
            } else if kind.is_symlink() {
                found.push(format!("{name}@"));
            } else {
                found.push(name);
            }
        }
    }
    let mut found = Vec::new();
    walk(dir, "", &mut found);
    found.sort();
    found.join(",")
}

impl Run {
    fn new(mode: &str) -> Self {
        let base = Scratch::new();
        let dir = base.0.join("clips");
        fs::create_dir(&dir).expect("folder");
        fs::create_dir(base.0.join("outside")).expect("folder");
        for name in ["old.wav", "old.tmp"] {
            let path = base.0.join("outside").join(name);
            fs::write(&path, "x").expect("write");
            set_used(
                &path,
                SystemTime::now() - Duration::from_secs(400 * 24 * 3600),
            );
        }
        let synth = Fake(Arc::new(FakeState {
            down: mode == "down",
            release: watch::Sender::new(false),
            calls: Mutex::default(),
        }));
        let service = Service::new(&dir, synth.clone());
        Self {
            base,
            dir,
            synth,
            service,
        }
    }

    /// One request, as gen.go prints its answer.
    fn clip(&self, language: &str, nickname: &[u8], allowance: &str) -> String {
        let asked = Cell::new(false);
        let allow = || {
            asked.set(true);
            allowance == "allow"
        };
        let allow: Option<&dyn Fn() -> bool> = (allowance != "nil").then_some(&allow);
        let (key, answer) = self.service.clip(language, nickname, allow);
        let asked = match (allowance, asked.get()) {
            ("nil", _) => "-",
            (_, true) => "asked",
            (_, false) => "not asked",
        };
        format!("{}\t{asked}", answer_text(&key, answer))
    }

    async fn settle(&self, language: &str, nickname: &[u8]) -> String {
        let start = std::time::Instant::now();
        loop {
            let (key, answer) = self.service.clip(language, nickname, Some(&|| false));
            if answer != Err(Error::Pending) {
                // Once more, as gen.go does: the first answer can still see
                // the service on while the synthesis that turns it off ends.
                let (key, answer) = self.service.clip(language, nickname, Some(&|| false));
                return answer_text(&key, answer);
            }
            assert!(start.elapsed() < Duration::from_secs(60), "not finished");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

fn answer_text(key: &str, answer: Result<Vec<u8>, Error>) -> String {
    let key = if key.is_empty() { "-" } else { key };
    match answer {
        Ok(wav) => format!("{key}\twav {} {}", wav.len(), sha256(&wav)),
        Err(error) => format!("{key}\t{error}"),
    }
}

const TTS_SCRIPT: &str = r#"#!/bin/sh
here=$(dirname "$0")
for a in "$@"; do printf '%s\n' "$a"; done >"$here/args"
out=
for a in "$@"; do
  case "$a" in
    --) break ;;
    --output-filename=*) out=${a#--output-filename=} ;;
  esac
done
for a in "$@"; do text=$a; done
case "$text" in
  crash) printf 'out '; printf 'err ' >&2; exit 134 ;;
  noisy) i=0; while [ $i -lt 30 ]; do printf '0123456789'; i=$((i+1)); done; exit 1 ;;
  badwav) printf 'bad' >"$out"; exit 0 ;;
esac
printf '%s' "$text" >"$out"
"#;

const FFMPEG_SCRIPT: &str = r#"#!/bin/sh
here=$(dirname "$0")
for a in "$@"; do printf '%s\n' "$a"; done >"$here/ffargs"
case "$(cat "$5")" in
  bad*) echo nope >&2; exit 3 ;;
esac
cat "$here/pcm"
"#;

const PCM: [u8; 31] = [
    0, 0, 0, 0, 0, 0, 0, 0x3f, 0, 0, 0x80, 0xbf, 0x6f, 0x12, 0x83, 0x3a, 0xff, 0xff, 0x7f, 0x7f, 0,
    0, 0xc0, 0x7f, 1, 0, 0, 0, 1, 2, 3,
];

/// The folder of the engine lines: `engine` of gen.go.
struct Bench {
    dir: Scratch,
    engine: Engine,
}

fn script(path: &Path, text: &str, mode: u32) {
    fs::write(path, text).expect("write");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("mode");
}

impl Bench {
    fn new() -> Self {
        let dir = Scratch::new();
        let at = |name: &str| dir.0.join(name);
        for folder in ["bin", "work", "notexec", "dir", "dir/ffmpeg", "model"] {
            fs::create_dir(at(folder)).expect("folder");
        }
        script(&at("bin/tts"), TTS_SCRIPT, 0o700);
        script(&at("bin/ffmpeg"), FFMPEG_SCRIPT, 0o700);
        script(&at("notexec/ffmpeg"), FFMPEG_SCRIPT, 0o600);
        fs::write(at("bin/pcm"), PCM).expect("write");
        let engine = Engine {
            tts: at("bin/tts"),
            model_dir: "/m".into(),
            style: at("work/st13-style.bin"),
            ffmpeg: at("bin/ffmpeg"),
            style_bytes: None,
        };
        Self { dir, engine }
    }

    /// With $D for the folder and raw-*.wav for the file of the call.
    fn plain(&self, text: &str) -> String {
        let mut text = text.replace(&*self.dir.0.to_string_lossy(), "$D");
        if let Some(at) = text.find("/raw-")
            && let Some(end) = text[at..].find(".wav")
        {
            text.replace_range(at..at + end, "/raw-*");
        }
        text
    }

    fn result(&self, answer: Result<Vec<f64>, SynthesisError>) -> String {
        match answer {
            Ok(samples) => {
                let bits: Vec<u8> = samples
                    .iter()
                    .flat_map(|v| v.to_bits().to_le_bytes())
                    .collect();
                format!("samples {} {}", samples.len(), sha256(&bits))
            }
            Err(error) => format!("error {}", self.plain(&error.to_string())),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_line_of_the_golden_file() {
    let golden = fs::read_to_string(GOLDEN).expect("golden.txt");
    let mut run: Option<Run> = None;
    let bench = Bench::new();
    let mut read = 0;
    for (index, line) in golden.lines().enumerate() {
        let line_number = index + 1;
        let fields: Vec<&str> = line.split('\t').collect();
        let (step, want) = match fields.iter().position(|field| *field == "=>") {
            Some(at) => (&fields[..at], fields[at + 1..].join("\t")),
            None => (&fields[..], String::new()),
        };
        let service = || run.as_ref().expect("a service");
        let got = match step {
            ["normalize", nickname] => hex(normalize(&unhex(nickname)).as_bytes()),
            ["id", language, name] => key(&unhex(language), &unhex(name)),
            ["service", "new", mode] => {
                run = Some(Run::new(mode));
                String::new()
            }
            ["service", "list", body] => {
                let path = service().dir.join(PRONUNCIATIONS_FILE);
                if *body == "-" {
                    fs::remove_file(path).expect("remove");
                } else {
                    fs::write(path, unhex(body)).expect("write");
                }
                String::new()
            }
            ["service", "clip", language, nickname, allowance] => {
                service().clip(language, &unhex(nickname), allowance)
            }
            ["service", "settle", language, nickname] => {
                service().settle(language, &unhex(nickname)).await
            }
            ["service", "release"] => {
                service().synth.0.release.send_replace(true);
                String::new()
            }
            ["service", "calls"] => {
                let mut calls = service().synth.0.calls.lock().expect("lock").clone();
                calls.sort();
                calls.join(",")
            }
            ["service", "enabled"] => service().service.enabled().to_string(),
            ["service", "touch", nickname] => {
                service().service.touch(&unhex(nickname));
                String::new()
            }
            ["service", "put", path, seconds] => {
                let full = service().dir.join(path);
                fs::create_dir_all(full.parent().expect("parent")).expect("folders");
                fs::write(&full, "x").expect("write");
                set_used(&full, ago(seconds));
                String::new()
            }
            ["service", "age", path, seconds] => {
                set_used(&service().dir.join(path), ago(seconds));
                String::new()
            }
            ["service", "link", path, target] => {
                std::os::unix::fs::symlink(target, service().dir.join(path)).expect("link");
                String::new()
            }
            ["service", "prune", seconds] => {
                let seconds: i64 = seconds.parse().expect("seconds");
                let shift = Duration::from_secs(seconds.unsigned_abs());
                let now = SystemTime::now();
                let now = if seconds < 0 {
                    now - shift
                } else {
                    now + shift
                };
                match service().service.prune(now).await {
                    Ok(()) => "ok".to_owned(),
                    Err(error) => error.to_string(),
                }
            }
            ["service", "files"] => listing(&service().dir),
            ["service", "outside"] => listing(&service().base.0.join("outside")),
            ["service", "fresh", path] => {
                let used = fs::metadata(service().dir.join(path)).expect("file");
                let unused = used.modified().expect("time").elapsed().expect("clock");
                (unused < Duration::from_secs(600)).to_string()
            }
            ["engine", "synth", language, text] => {
                let text = String::from_utf8(unhex(text)).expect("text");
                bench.result(bench.engine.synthesize(language, &text).await)
            }
            ["engine", name @ ("args" | "ffargs")] => {
                let recorded = fs::read(bench.dir.0.join("bin").join(name)).expect("arguments");
                hex(bench.plain(&String::from_utf8_lossy(&recorded)).as_bytes())
            }
            ["engine", "left"] => listing(&bench.dir.0.join("work")),
            ["engine", "broken", part] => {
                let mut broken = bench.engine.clone();
                let missing = bench.dir.0.join("bin/missing");
                match *part {
                    "tts" => broken.tts = missing,
                    "ffmpeg" => broken.ffmpeg = missing,
                    _ => broken.style = bench.dir.0.join("missing/st13-style.bin"),
                }
                // The system's words for "not there" are not Go's: the
                // kind of error and what failed must be the same.
                let error = broken.synthesize("de", "Joshi").await.expect_err("broken");
                assert!(
                    want.ends_with("no such file or directory: ")
                        || want.ends_with("no such file or directory")
                );
                let text = format!("error {error}");
                let is = |start: &str| want.starts_with(start) && text.starts_with(start);
                let same = match (*part, &error) {
                    ("tts", SynthesisError::Engine(_)) => {
                        is("error speechnames: speech engine failed: ") && !text.contains("ffmpeg")
                    }
                    ("ffmpeg", SynthesisError::Engine(_)) => {
                        is("error speechnames: speech engine failed: ffmpeg: ")
                    }
                    ("work", SynthesisError::Other(_)) => want.starts_with("error open "),
                    _ => false,
                };
                assert!(same, "line {line_number}: {text}");
                assert!(text.contains("No such file"), "line {line_number}: {text}");
                want.clone()
            }
            ["newengine", tts, search, voice] => {
                let at = |name: &str| bench.dir.0.join(name);
                let tts = at(if *tts == "yes" {
                    "bin/tts"
                } else {
                    "bin/missing"
                });
                let search = match *search {
                    "has" => at("bin"),
                    "none" => at("work"),
                    "empty" => PathBuf::new(),
                    other => at(other),
                };
                let _ = fs::remove_file(at("model/voice.bin"));
                if *voice != "-" {
                    fs::write(at("model/voice.bin"), unhex(voice)).expect("write");
                }
                let search: &OsStr = search.as_ref();
                let error = Engine::new_in(&tts, &at("model"), &at("made"), Some(search))
                    .expect_err("an engine for a voice that is not the pinned one");
                assert!(!at("made").exists(), "line {line_number}: the work folder");
                match &error {
                    // The system's words are not Go's; the kind is.
                    EngineError::Io(cause) => {
                        assert_eq!(cause.kind(), std::io::ErrorKind::NotFound);
                        assert!(want.ends_with(": no such file or directory"));
                        want.clone()
                    }
                    other => other.to_string(),
                }
            }
            _ => panic!("line {line_number}: not a line this test knows"),
        };
        assert_eq!(got, want, "line {line_number}: {line}");
        read += 1;
    }
    assert!(read > 0);
    println!("golden speechnames: {read} lines");
}
