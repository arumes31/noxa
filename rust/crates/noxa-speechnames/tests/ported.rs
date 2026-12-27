//! The tests of the Go package (speechnames_test.go), with their names.
//!
//! Where the Go tests reach into the service (its lock, its list of
//! failures, `spoken`), these go through what the crate shows: the keys
//! `clip` returns, `remembered_failures` and the clock of tokio.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use noxa_speechnames::{
    Engine, EngineError, Error, LANGUAGES, MAX_NAME_RUNES, PRONUNCIATIONS_FILE, RETENTION,
    SAMPLE_RATE, ST13_BLEND, Service, SynthesisError, Synthesizer, blend_style, key, master,
    normalize, open,
};
use tokio::sync::watch;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ported-speechnames-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).expect("scratch folder");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn test_normalize() {
    let long = "a".repeat(40);
    for (input, want) in [
        ("Joshi", "Joshi"),
        ("  Joshi#2 ", "Joshi"),
        ("Joshi#M1", "Joshi"),
        ("Jo\u{200d}shi\u{7}", "Joshi"),
        ("🎮 Gamer 👍🏽", "Gamer"),
        ("Anna\tMaria", "Anna Maria"),
        ("Ölmützer", "Ölmützer"),
        ("🔥🔥", ""),
        ("#2", ""),
        ("--output-filename=/etc", "--output-filename=/etc"),
        (&*long, &long[..MAX_NAME_RUNES]),
        ("R2D2", "R2D2"),
    ] {
        assert_eq!(normalize(input.as_bytes()), want, "normalize({input:?})");
    }
    assert_ne!(key(b"de", b"Joshi"), key(b"en", b"Joshi"));
}

#[test]
fn test_tts_args_keep_name_as_text() {
    let engine = Engine {
        tts: PathBuf::new(),
        model_dir: "/m".into(),
        style: "/s".into(),
        ffmpeg: PathBuf::new(),
        style_bytes: None,
    };
    let args = engine.tts_args("de", "--output-filename=/x", "/out.wav");
    let n = args.len();
    assert_eq!(args[n - 2], "--");
    assert_eq!(args[n - 1], "--output-filename=/x");
    assert!(args.contains(&"--output-filename=/out.wav".to_owned()));
}

/// A valid synthesized clip: 0.1 s silence, 0.5 s tone, silence.
fn speech() -> Vec<f64> {
    let rate = SAMPLE_RATE as usize;
    let mut samples = vec![0.0; rate];
    for (i, v) in samples
        .iter_mut()
        .enumerate()
        .take(rate * 6 / 10)
        .skip(rate / 10)
    {
        *v = 0.5 * (i as f64 / 5.0).sin();
    }
    samples
}

/// `fakeSynth` of the Go tests.
#[derive(Clone, Default)]
struct FakeSynth(Arc<Fake>);

#[derive(Default)]
struct Fake {
    calls: AtomicUsize,
    /// Calls wait until this is `true`.
    release: Option<watch::Sender<bool>>,
    error: Option<SynthesisError>,
    /// Only this text fails with `error`.
    fail_for: &'static str,
    said: Mutex<String>,
}

impl FakeSynth {
    fn failing(error: SynthesisError, fail_for: &'static str) -> Self {
        Self(Arc::new(Fake {
            error: Some(error),
            fail_for,
            ..Fake::default()
        }))
    }

    fn calls(&self) -> usize {
        self.0.calls.load(Ordering::SeqCst)
    }

    fn said(&self) -> String {
        self.0.said.lock().expect("lock").clone()
    }
}

impl Synthesizer for FakeSynth {
    async fn synthesize(&self, _: &str, text: &str) -> Result<Vec<f64>, SynthesisError> {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        *self.0.said.lock().expect("lock") = text.to_owned();
        if !self.0.fail_for.is_empty() && text != self.0.fail_for {
            return Ok(speech());
        }
        if let Some(release) = &self.0.release {
            let mut released = release.subscribe();
            released.wait_for(|open| *open).await.expect("the gate");
        }
        self.0.error.clone().map_or_else(|| Ok(speech()), Err)
    }
}

fn engine_error(text: &str) -> SynthesisError {
    SynthesisError::Engine(text.to_owned())
}

/// Fetches a clip, waiting for a background synthesis it started.
async fn clip<S: Synthesizer>(
    service: &Service<S>,
    language: &str,
    nickname: &str,
) -> Result<Vec<u8>, Error> {
    let (_, mut answer) = service.clip(language, nickname.as_bytes(), None);
    let start = std::time::Instant::now();
    // A refused allowance reports a clip that was not produced.
    while answer == Err(Error::Pending) {
        assert!(start.elapsed() < Duration::from_secs(30), "not finished");
        tokio::time::sleep(Duration::from_millis(5)).await;
        (_, answer) = service.clip(language, nickname.as_bytes(), Some(&|| false));
    }
    answer
}

#[tokio::test]
async fn test_clip_synthesizes_once_per_name_without_waiting() {
    let dir = Scratch::new();
    let synth = FakeSynth(Arc::new(Fake {
        release: Some(watch::Sender::new(false)),
        ..Fake::default()
    }));
    let service = Service::new(&dir.0, synth.clone());
    // Requests return at once while one synthesis runs for every variant.
    for nick in ["Joshi", "Joshi#2", "Joshi#M1", "Joshi"] {
        let (_, answer) = service.clip("de", nick.as_bytes(), None);
        assert_eq!(answer, Err(Error::Pending), "{nick}");
    }
    synth.0.release.as_ref().expect("gate").send_replace(true);
    let data = clip(&service, "de", "Joshi#2").await.expect("clip");
    assert!(data.starts_with(b"RIFF"));
    assert_eq!(synth.calls(), 1);
    // Another language is another clip.
    clip(&service, "en", "Joshi").await.expect("clip");
    assert_eq!(synth.calls(), 2);
    let (_, answer) = service.clip("de", "🔥".as_bytes(), None);
    assert_eq!(answer, Err(Error::Unspeakable));
    assert_eq!(synth.calls(), 2);
}

#[tokio::test]
async fn test_engine_failure_disables_service() {
    let dir = Scratch::new();
    let synth = FakeSynth::failing(engine_error("exec: not found"), "");
    let service = Service::new(&dir.0, synth);
    let answer = clip(&service, "de", "Joshi").await;
    assert_eq!(answer, Err(Error::Unavailable));
    assert!(!service.enabled());
    // Go's nil service, which is not enabled, is an Option that is None.

    // A single bad clip does not turn the feature off, even when the CLI
    // fails on it: the engine still voices a known word.
    for error in [
        SynthesisError::Other("odd name".into()),
        engine_error("exit status 134"),
    ] {
        let dir = Scratch::new();
        let service = Service::new(&dir.0, FakeSynth::failing(error, "Joshi"));
        assert!(clip(&service, "de", "Joshi").await.is_err());
        assert!(service.enabled());
        clip(&service, "de", "Mia").await.expect("clip");
    }
}

fn clip_path(dir: &Path, language: &str, name: &str) -> PathBuf {
    let key = key(language.as_bytes(), name.as_bytes());
    dir.join(language).join(format!("{key}.wav"))
}

#[tokio::test]
async fn test_prune_deletes_clips_unused_for_30_days() {
    let dir = Scratch::new();
    let service = Service::new(&dir.0, FakeSynth::default());
    for nick in ["Old", "Fresh", "Touched"] {
        clip(&service, "de", nick).await.expect("clip");
    }
    let now = SystemTime::now();
    let stale = now - RETENTION - Duration::from_secs(3600);
    for nick in ["Old", "Touched"] {
        let path = clip_path(&dir.0, "de", nick);
        let file = fs::File::options().write(true).open(path).expect("open");
        file.set_modified(stale).expect("set the time");
    }
    service.touch(b"Touched#2");
    service.prune(now).await.expect("prune");
    for (nick, kept) in [("Old", false), ("Fresh", true), ("Touched", true)] {
        assert_eq!(clip_path(&dir.0, "de", nick).exists(), kept, "{nick}");
    }
    let missing = Service::new(&dir.0.join("missing"), FakeSynth::default());
    missing.prune(now).await.expect("prune of a missing folder");
}

#[test]
fn test_master_meets_contract() {
    let data = master(&speech()).expect("master");
    let pcm: Vec<i16> = data[44..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|bytes| i16::from_le_bytes(*bytes))
        .collect();
    let (mut peak, mut sum) = (0.0f64, 0.0);
    for v in &pcm {
        let f = f64::from(*v) / 32768.0;
        (peak, sum) = (peak.max(f.abs()), sum + f * f);
    }
    let rms = 20.0 * (sum / pcm.len() as f64).sqrt().log10();
    assert_eq!((pcm[0], pcm[pcm.len() - 1]), (0, 0), "endpoints");
    assert!(
        peak <= 0.1151 && rms <= -30.9,
        "peak {peak:.4}, rms {rms:.1}"
    );
    let duration = pcm.len() as f64 / f64::from(SAMPLE_RATE);
    assert!((duration - 0.6).abs() <= 0.01, "duration {duration:.3}");
    assert!(master(&vec![0.0; SAMPLE_RATE as usize]).is_err(), "silence");
}

#[test]
fn test_blend_style_weights_presets() {
    let mut voice = Vec::new();
    // 2 presets: ttl 1x2, dp 1x1
    for v in [2u64, 1, 2, 2, 1, 1] {
        voice.extend(v.to_le_bytes());
    }
    for v in [1f32, 2.0, 10.0, 20.0, 3.0, 30.0] {
        voice.extend(v.to_le_bytes());
    }
    let style = blend_style(&voice, &[(0, 2.0), (1, -1.0)]).expect("blend");
    let got: Vec<f32> = style[48..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_le_bytes(*bytes))
        .collect();
    assert_eq!(got, [-8.0, -16.0, -24.0]);
    assert!(blend_style(&voice[..60], &ST13_BLEND).is_err(), "truncated");
    // Two presets only: ST13 needs preset 9 (M5); this must fail, not panic.
    assert!(blend_style(&voice, &ST13_BLEND).is_err(), "no ST13 presets");
}

/// With the real model (`NOXA_SPEECH_MODEL_DIR`) the blend must make the
/// style every shipped ST13 clip was rendered with.
#[test]
fn test_st13_style_matches_shipped_clips() {
    let Some(dir) = std::env::var_os("NOXA_SPEECH_MODEL_DIR") else {
        return; // Go: t.Skip
    };
    let work = Scratch::new();
    let tts = work.0.join("tts");
    fs::write(&tts, "").expect("write");
    match Engine::new(&tts, Path::new(&dir), &work.0.join("made")) {
        Ok(_) | Err(EngineError::NoFfmpeg) => {}
        Err(error) => panic!("{error}"),
    }
    let voice = fs::read(Path::new(&dir).join("voice.bin")).expect("voice.bin");
    let style = blend_style(&voice, &ST13_BLEND).expect("blend");
    let hash: String = <sha2::Sha256 as sha2::Digest>::digest(&style)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        hash,
        "e0dc430684ef97e15ad22e781c0d9c26a131f5f1a42c0c89ccf6a6501cab985e"
    );
}

/// Inside the server image (`NOXA_SPEECH_E2E_DIR=/data/...`), the real
/// engine voices a name with the shipped CLI, model and ffmpeg.
#[tokio::test(flavor = "multi_thread")]
async fn test_image_engine_synthesizes() {
    let Some(dir) = std::env::var_os("NOXA_SPEECH_E2E_DIR") else {
        return; // Go: t.Skip
    };
    let service = open(Path::new(&dir)).expect("engine unavailable in the image");
    for language in LANGUAGES {
        let data = clip(&service, language, "Joshi#2").await.expect("clip");
        assert!(data.starts_with(b"RIFF"), "{language}");
    }
}

#[tokio::test]
async fn test_synthesis_allowance_only_guards_new_clips() {
    let dir = Scratch::new();
    let synth = FakeSynth::default();
    let service = Service::new(&dir.0, synth.clone());
    let deny: &dyn Fn() -> bool = &|| false;
    let (_, answer) = service.clip("de", b"Joshi", Some(deny));
    assert_eq!(answer, Err(Error::RateLimited));
    assert_eq!(synth.calls(), 0);
    clip(&service, "de", "Joshi").await.expect("clip");
    // A stored clip needs no allowance.
    let (_, answer) = service.clip("de", b"Joshi", Some(deny));
    assert!(answer.is_ok());
    assert_eq!(synth.calls(), 1);
}

/// The clock of tokio stands still here and is moved by the test: the
/// Go test sets the time of the failure back instead.
#[tokio::test(start_paused = true)]
async fn test_failed_name_is_not_retried_for_an_hour() {
    let dir = Scratch::new();
    let synth = FakeSynth::failing(SynthesisError::Other("unusable audio".into()), "Joshi");
    let service = Service::new(&dir.0, synth.clone());
    assert!(clip(&service, "de", "Joshi").await.is_err());
    // Later requests get a terminal answer without a new synthesis.
    for _ in 0..3 {
        let (_, answer) = service.clip("de", b"Joshi#2", None);
        assert_eq!(answer, Err(Error::Unavailable));
    }
    assert_eq!(synth.calls(), 1);
    assert!(service.enabled());
    // Shortly before the hour is over the answer is the same.
    tokio::time::advance(Duration::from_secs(3590)).await;
    let (_, answer) = service.clip("de", b"Joshi", None);
    assert_eq!(answer, Err(Error::Unavailable));
    // After an hour the name is tried again.
    tokio::time::advance(Duration::from_secs(10)).await;
    let (_, answer) = service.clip("de", b"Joshi", None);
    assert_eq!(answer, Err(Error::Pending));

    // The cache stays bounded.
    let dir = Scratch::new();
    let synth = FakeSynth::failing(SynthesisError::Other("unusable audio".into()), "");
    let service = Service::new(&dir.0, synth);
    for i in 0..1024 + 10 {
        assert!(clip(&service, "de", &format!("n{i}")).await.is_err());
        assert!(service.remembered_failures() <= 1024);
    }
    assert_eq!(service.remembered_failures(), 1024);
}

#[tokio::test]
async fn test_pronunciation_list_respells_a_name() {
    let dir = Scratch::new();
    let synth = FakeSynth::default();
    let service = Service::new(&dir.0, synth.clone());
    let list = |body: &str| fs::write(dir.0.join(PRONUNCIATIONS_FILE), body).expect("write");
    let key_of = |language: &str| service.clip(language, b"Dave", None).0;

    clip(&service, "en", "Dave").await.expect("clip");
    let plain = key_of("en");
    list(r#"{"de": {"dave": "Däiv", "DAVE": "Däiv"}}"#);
    // Case and the duplicate suffix do not matter; other languages are untouched.
    clip(&service, "de", "Dave#2").await.expect("clip");
    assert_eq!(synth.said(), "Däiv");
    let first = key_of("de");
    assert!(!plain.is_empty());
    assert_eq!(key_of("en"), plain, "an unlisted language changed its key");
    // A changed spelling is a new clip; a broken list falls back to the name.
    list(r#"{"de": {"Dave": "Dejv"}}"#);
    clip(&service, "de", "Dave").await.expect("clip");
    assert_eq!((synth.said().as_str(), synth.calls()), ("Dejv", 3));
    assert_ne!(key_of("de"), first, "the key did not follow the spelling");
    // Entries that differ only in case: always the same one.
    list(r#"{"de": {"dave": "Zwei", "Dave": "Eins"}}"#);
    let eins = key(b"de", "Dave\nEins".as_bytes());
    for _ in 0..20 {
        assert_eq!(key_of("de"), eins);
    }
    clip(&service, "de", "Dave").await.expect("clip");
    assert_eq!(synth.said(), "Eins");
    list(r#"{"de": "#);
    clip(&service, "de", "Dave").await.expect("clip");
    assert_eq!(synth.said(), "Dave");
}
