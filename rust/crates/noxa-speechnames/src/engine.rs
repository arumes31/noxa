//! The speech engine of the server image: the sherpa-onnx CLI and ffmpeg
//! as child processes.

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};
use tokio::process::Command;

use crate::master::SAMPLE_RATE;
use crate::service::{SynthesisError, Synthesizer};

/// Where the image has the sherpa-onnx CLI (behind a wrapper that runs it
/// with its private glibc) and the pinned Supertonic 3 int8 model files.
pub const DEFAULT_TTS: &str = "/opt/noxa-speech/tts";
pub const DEFAULT_MODEL_DIR: &str = "/opt/noxa-speech/model";

/// The style hash every shipped ST13 clip records in metrics.json.
const ST13_STYLE_SHA256: &str = "e0dc430684ef97e15ad22e781c0d9c26a131f5f1a42c0c89ccf6a6501cab985e";

/// ST13 "Eisbrecher" (tools/voices/ST13.json): the presets it blends, as
/// index in preset_order and weight: M5 and M1.
pub const ST13_BLEND: [(usize, f32); 2] = [(9, 1.25), (5, -0.25)];

/// Why there is no engine.
#[derive(Debug)]
pub enum EngineError {
    /// A file of the engine is missing or cannot be read or written.
    Io(io::Error),
    /// No ffmpeg in `PATH`.
    NoFfmpeg,
    /// voice.bin is shorter than its header.
    ShortVoice,
    /// The header of voice.bin does not fit its length.
    MalformedVoice,
    /// voice.bin does not have the presets of ST13.
    NoPresets,
    /// The blended style is not the one the shipped clips were made with.
    WrongStyle,
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            #[cfg(windows)]
            Self::NoFfmpeg => f.write_str("exec: \"ffmpeg\": executable file not found in %PATH%"),
            #[cfg(not(windows))]
            Self::NoFfmpeg => f.write_str("exec: \"ffmpeg\": executable file not found in $PATH"),
            Self::ShortVoice => f.write_str("speechnames: short voice.bin"),
            Self::MalformedVoice => f.write_str("speechnames: malformed voice.bin"),
            Self::NoPresets => f.write_str("speechnames: voice.bin lacks the ST13 presets"),
            Self::WrongStyle => {
                f.write_str("speechnames: ST13 style does not match the pinned voice")
            }
        }
    }
}

impl std::error::Error for EngineError {}

impl From<io::Error> for EngineError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Runs sherpa-onnx-offline-tts and ffmpeg as child processes.
#[derive(Debug, Clone)]
pub struct Engine {
    pub tts: PathBuf,
    pub model_dir: PathBuf,
    /// The blended ST13 style file, written by [`Engine::new`].
    pub style: PathBuf,
    pub ffmpeg: PathBuf,
    /// The bytes of the style file, to write it again when it is gone.
    pub style_bytes: Option<Vec<u8>>,
}

/// The first `ffmpeg` in the search path that is a file and may be run,
/// as Go's `exec.LookPath`: on Unix one with an execute bit, on Windows
/// `ffmpeg` with each extension of `PATHEXT`. One found in a folder that
/// is not absolute is refused, as in Go.
fn find_ffmpeg(search: Option<&OsStr>) -> Option<PathBuf> {
    #[cfg(unix)]
    let names = ["ffmpeg"];
    #[cfg(windows)]
    let names: Vec<String> = {
        // Go's pathExt: unset/empty defaults to .com;.exe;.bat;.cmd; a non-empty
        // value with only semicolons yields an empty list (matches extensionless).
        let raw = std::env::var("PATHEXT").unwrap_or_default();
        if raw.is_empty() {
            [".com", ".exe", ".bat", ".cmd"]
                .into_iter()
                .map(|ext| format!("ffmpeg{ext}"))
                .collect()
        } else {
            let exts: Vec<String> = raw
                .to_lowercase()
                .split(';')
                .filter(|ext| !ext.is_empty())
                .map(|ext| {
                    if ext.starts_with('.') {
                        format!("ffmpeg{ext}")
                    } else {
                        format!("ffmpeg.{ext}")
                    }
                })
                .collect();
            if exts.is_empty() {
                vec!["ffmpeg".to_owned()]
            } else {
                exts
            }
        }
    };
    let found = std::env::split_paths(search?)
        // Go skips an empty entry on Windows; on Unix it is the current
        // folder, which is refused below.
        .filter(|dir| cfg!(unix) || !dir.as_os_str().is_empty())
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|path| {
            fs::metadata(path).is_ok_and(|found| {
                #[cfg(unix)]
                let runs = rustix::fs::accessat(
                    rustix::fs::CWD,
                    path,
                    rustix::fs::Access::EXEC_OK,
                    rustix::fs::AtFlags::EACCESS,
                )
                .is_ok();
                #[cfg(windows)]
                let runs = true;
                !found.is_dir() && runs
            })
        })?;
    found.is_absolute().then_some(found)
}

impl Engine {
    /// Checks the engine's files and writes the ST13 style into `work_dir`.
    pub fn new(tts: &Path, model_dir: &Path, work_dir: &Path) -> Result<Self, EngineError> {
        Self::new_in(
            tts,
            model_dir,
            work_dir,
            std::env::var_os("PATH").as_deref(),
        )
    }

    /// [`Engine::new`] with the search path for ffmpeg given, where `new`
    /// takes `PATH`. A test cannot set `PATH` without unsafe code.
    pub fn new_in(
        tts: &Path,
        model_dir: &Path,
        work_dir: &Path,
        search: Option<&OsStr>,
    ) -> Result<Self, EngineError> {
        fs::metadata(tts)?;
        let ffmpeg = find_ffmpeg(search).ok_or(EngineError::NoFfmpeg)?;
        let voice = fs::read(model_dir.join("voice.bin"))?;
        let style = blend_style(&voice, &ST13_BLEND)?;
        let hash: String = Sha256::digest(&style)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if hash != ST13_STYLE_SHA256 {
            return Err(EngineError::WrongStyle);
        }
        create_private_dir(work_dir)?;
        let path = work_dir.join("st13-style.bin");
        write_private(&path, &style)?;
        Ok(Self {
            tts: tts.to_path_buf(),
            model_dir: model_dir.to_path_buf(),
            style: path,
            ffmpeg,
            style_bytes: Some(style),
        })
    }

    /// The arguments of the CLI. The options end with "--": a nickname
    /// such as "--output-filename=x" must stay spoken text.
    #[must_use]
    pub fn tts_args(&self, language: &str, text: &str, output: &str) -> Vec<String> {
        let m = self.model_dir.to_string_lossy();
        vec![
            format!("--supertonic-duration-predictor={m}/duration_predictor.int8.onnx"),
            format!("--supertonic-text-encoder={m}/text_encoder.int8.onnx"),
            format!("--supertonic-vector-estimator={m}/vector_estimator.int8.onnx"),
            format!("--supertonic-vocoder={m}/vocoder.int8.onnx"),
            format!("--supertonic-tts-json={m}/tts.json"),
            format!("--supertonic-unicode-indexer={m}/unicode_indexer.bin"),
            format!("--supertonic-voice-style={}", self.style.to_string_lossy()),
            "--sid=0".into(),
            format!("--lang={language}"),
            "--speed=0.97".into(),
            "--num-steps=8".into(),
            "--num-threads=2".into(),
            format!("--output-filename={output}"),
            "--".into(),
            text.into(),
        ]
    }
}

/// A folder only the server may use (Go's `MkdirAll` with 0700).
pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// A new file only the server may read, with a name of its own.
pub(crate) fn create_private(
    dir: &Path,
    prefix: &str,
    suffix: &str,
) -> io::Result<(fs::File, PathBuf)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        // Unique in this process by the counter, across processes by the
        // id; a name that is taken is skipped.
        let name = format!(
            "{prefix}{}-{}{suffix}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = dir.join(name);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

/// Go's `os.WriteFile` with 0600.
fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    io::Write::write_all(&mut options.open(path)?, data)
}

/// `blended_style` of tools/generate-supertonic-speech.py: the weighted
/// sum of preset style vectors in voice.bin, in `f32`. Each product is
/// rounded to `f32` before it is added, as numpy does.
pub fn blend_style(voice: &[u8], weights: &[(usize, f32)]) -> Result<Vec<u8>, EngineError> {
    if voice.len() < 48 {
        return Err(EngineError::ShortVoice);
    }
    // Three sizes from `at`, each at most 4096, and their product; a
    // product of 0 for a size that is 0 or too large.
    let dims = |at: usize| {
        let mut n = [0u64; 3];
        let mut size = 1u64;
        for (i, n) in n.iter_mut().enumerate() {
            let from = at + 8 * i;
            let d = u64::from_le_bytes(voice[from..from + 8].try_into().expect("8 bytes"));
            if d == 0 || d > 1 << 12 {
                return ([0; 3], 0);
            }
            *n = d;
            size *= d;
        }
        (n, size)
    };
    let (ttl_dims, ttl_size) = dims(0);
    let (dp_dims, dp_size) = dims(24);
    let presets = ttl_dims[0];
    if presets < 1
        || dp_dims[0] != presets
        || ttl_size == 0
        || dp_size == 0
        || (voice.len() as u64) < 48 + 4 * (ttl_size + dp_size)
    {
        return Err(EngineError::MalformedVoice);
    }
    for &(preset, _) in weights {
        // A smaller or corrupt voice.bin must switch the feature off.
        if preset as u64 >= presets || ttl_size % presets != 0 || dp_size % presets != 0 {
            return Err(EngineError::NoPresets);
        }
    }
    let sum = |offset: u64, size: u64| {
        let per = (size / presets) as usize;
        let mut out = vec![0f32; per];
        for &(preset, weight) in weights {
            for (i, out) in out.iter_mut().enumerate() {
                let at = offset as usize + 4 * (preset * per + i);
                let value = f32::from_le_bytes(voice[at..at + 4].try_into().expect("4 bytes"));
                *out += value * weight;
            }
        }
        out
    };
    let mut style = Vec::new();
    for v in [1, ttl_dims[1], ttl_dims[2], 1, dp_dims[1], dp_dims[2]] {
        style.extend(v.to_le_bytes());
    }
    for v in sum(48, ttl_size)
        .into_iter()
        .chain(sum(48 + 4 * ttl_size, dp_size))
    {
        style.extend(v.to_le_bytes());
    }
    Ok(style)
}

/// How a child ended, in the words of Go's `exec.ExitError`.
fn status_text(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit status {code}"),
        // shortcut: Go names the signal ("signal: killed"); this has its
        // number. Nothing reads the text.
        None => format!("{status}"),
    }
}

/// Removes a file when it goes out of scope.
struct Remove(PathBuf);

impl Drop for Remove {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl Synthesizer for Engine {
    /// Renders the text and returns 24 kHz mono samples. When the future
    /// is dropped, the child that runs is killed.
    async fn synthesize(&self, language: &str, text: &str) -> Result<Vec<f64>, SynthesisError> {
        let other = |error: io::Error| SynthesisError::Other(error.to_string());
        if let Some(style) = &self.style_bytes
            && fs::metadata(&self.style).is_err()
        {
            // The data volume was cleaned under us.
            let _ = write_private(&self.style, style);
        }
        let dir = self.style.parent().unwrap_or(Path::new("."));
        let (file, raw) = create_private(dir, "raw-", ".wav").map_err(other)?;
        drop(file);
        let raw = Remove(raw);
        let output = raw.0.to_string_lossy();

        // The CLI writes to both of its outputs; read them as one, as Go's
        // CombinedOutput does.
        let (mut reader, writer) = io::pipe().map_err(other)?;
        let mut command = Command::new(&self.tts);
        command
            .args(self.tts_args(language, text, &output))
            .stdin(Stdio::null())
            .stdout(writer.try_clone().map_err(other)?)
            .stderr(writer)
            .kill_on_drop(true);
        let spawned = command.spawn();
        drop(command); // closes this side of the pipe
        let engine = |error: String, out: &[u8]| {
            let tail = &out[out.len().saturating_sub(200)..];
            SynthesisError::Engine(format!("{error}: {}", String::from_utf8_lossy(tail)))
        };
        let mut child = spawned.map_err(|error| engine(error.to_string(), b""))?;
        let read = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            let _ = reader.read_to_end(&mut out);
            out
        });
        let status = child.wait().await.map_err(other)?;
        let out = read.await.unwrap_or_default();
        if !status.success() {
            return Err(engine(status_text(status), &out));
        }

        let converted = Command::new(&self.ffmpeg)
            .args(["-nostdin", "-v", "error", "-i", &output, "-ac", "1", "-ar"])
            .arg(SAMPLE_RATE.to_string())
            .args(["-f", "f32le", "-"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await;
        let pcm = match converted {
            Ok(output) if output.status.success() => output.stdout,
            Ok(output) => {
                let status = status_text(output.status);
                return Err(SynthesisError::Engine(format!("ffmpeg: {status}")));
            }
            Err(error) => return Err(SynthesisError::Engine(format!("ffmpeg: {error}"))),
        };
        let samples = pcm.as_chunks::<4>().0.iter();
        Ok(samples
            .map(|bytes| f64::from(f32::from_le_bytes(*bytes)))
            .collect())
    }
}
