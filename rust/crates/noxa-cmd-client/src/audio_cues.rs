//! Local WAV asset resolver and audio playback backend trait mapping
//! `noxa_ui::audio_catalog` sound and localized EN/DE speech cue keys to
//! confined `client/frontend/src/assets/{sounds,speech}` paths.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use flate2::read::DeflateDecoder;
use noxa_ui::{
    FRONTEND_ASSETS_REL_DIR, SOUND_CATALOG, SPEECH_CATALOG_DE, SPEECH_CATALOG_EN, SoundCue,
    SpeechCue, SpeechLocale, find_sound_cue, find_speech_cue,
};

static EMBEDDED_AUDIO_ARCHIVE: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/embedded_audio_cues.bin"));

type EmbeddedIndex = HashMap<&'static str, (u32, &'static [u8])>;

fn embedded_audio_index() -> &'static EmbeddedIndex {
    static INDEX: OnceLock<EmbeddedIndex> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut map = HashMap::new();
        let data = EMBEDDED_AUDIO_ARCHIVE;
        if data.len() < 4 {
            return map;
        }
        let count = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let mut pos = 4usize;
        for _ in 0..count {
            if pos + 2 > data.len() {
                break;
            }
            let rel_len = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            if pos + rel_len + 8 > data.len() {
                break;
            }
            let Ok(rel) = std::str::from_utf8(&data[pos..pos + rel_len]) else {
                break;
            };
            pos += rel_len;
            let raw_len =
                u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
            pos += 4;
            let comp_len =
                u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                    as usize;
            pos += 4;
            if pos + comp_len > data.len() {
                break;
            }
            map.insert(rel, (raw_len, &data[pos..pos + comp_len]));
            pos += comp_len;
        }
        map
    })
}

fn load_embedded_wav_bytes(relative_asset_path: &str) -> Result<Vec<u8>, String> {
    static CACHE: OnceLock<Mutex<HashMap<String, Vec<u8>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(relative_asset_path)
    {
        return Ok(hit.clone());
    }
    let &(raw_len, comp) = embedded_audio_index()
        .get(relative_asset_path)
        .ok_or_else(|| format!("embedded audio asset not found: {relative_asset_path:?}"))?;
    let expected = raw_len as usize;
    if expected > MAX_AUDIO_CUE_BYTES {
        return Err(format!(
            "embedded audio asset {relative_asset_path:?} exceeds {MAX_AUDIO_CUE_BYTES} bytes"
        ));
    }
    let decoder = DeflateDecoder::new(comp);
    let mut bytes = Vec::with_capacity(expected);
    decoder
        .take((MAX_AUDIO_CUE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("decompress embedded audio asset {relative_asset_path:?}: {e}"))?;
    if bytes.len() > MAX_AUDIO_CUE_BYTES || !is_valid_wav_header(&bytes) {
        return Err(format!(
            "embedded audio asset {relative_asset_path:?} is not a valid RIFF/WAVE file"
        ));
    }
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(relative_asset_path.to_owned(), bytes.clone());
    Ok(bytes)
}

/// Maximum WAV cue size loaded into memory (8 MiB).
pub const MAX_AUDIO_CUE_BYTES: usize = 8 * 1024 * 1024;

/// Classification of a resolved local audio cue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCueKind {
    Sound,
    Speech(SpeechLocale),
}

/// One resolved sound or localized speech cue ready for playback.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedAudioCue {
    pub id: &'static str,
    pub kind: AudioCueKind,
    /// Path relative to the assets root (for example `sounds/dm.wav` or
    /// `speech/en/user_joined.wav`).
    pub relative_asset_path: String,
    /// Absolute filesystem path when an assets root is configured.
    pub resolved_path: Option<PathBuf>,
    pub gain: f32,
}

/// Platform audio playback backend for UI sound and spoken cues.
pub trait AudioPlaybackBackend: Send + Sync {
    fn play_cue(&self, cue: &ResolvedAudioCue, gain: f32) -> Result<(), String>;
    /// Plays a WAV that is not in the catalog, such as a spoken name.
    fn play_wav(&self, _tag: &'static str, _wav: &[u8], _gain: f32) -> Result<(), String> {
        Ok(())
    }
    /// Stops only what was started with this cue id or tag.
    fn stop_cue(&self, _tag: &'static str) {}
    fn stop_all(&self);
}

/// Default no-op audio playback backend for headless and CI runs.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullAudioPlayback;

impl AudioPlaybackBackend for NullAudioPlayback {
    fn play_cue(&self, _cue: &ResolvedAudioCue, _gain: f32) -> Result<(), String> {
        Ok(())
    }

    fn stop_all(&self) {}
}

/// Recording audio playback backend useful for diagnostics and automated tests.
#[derive(Debug, Default)]
pub struct RecordingAudioPlayback {
    played: Mutex<Vec<(ResolvedAudioCue, f32)>>,
    stopped: Mutex<Vec<&'static str>>,
}

impl RecordingAudioPlayback {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn played(&self) -> Vec<(ResolvedAudioCue, f32)> {
        self.played
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Tags stopped one by one, in order.
    #[must_use]
    pub fn stopped(&self) -> Vec<&'static str> {
        self.stopped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn clear(&self) {
        self.stopped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.played
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl AudioPlaybackBackend for RecordingAudioPlayback {
    fn play_cue(&self, cue: &ResolvedAudioCue, gain: f32) -> Result<(), String> {
        self.played
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((cue.clone(), gain));
        Ok(())
    }

    fn play_wav(&self, tag: &'static str, _wav: &[u8], gain: f32) -> Result<(), String> {
        let cue = ResolvedAudioCue {
            id: tag,
            kind: AudioCueKind::Sound,
            relative_asset_path: String::new(),
            resolved_path: None,
            gain: 1.0,
        };
        self.play_cue(&cue, gain)
    }

    fn stop_cue(&self, tag: &'static str) {
        self.stopped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tag);
    }

    fn stop_all(&self) {}
}

/// Native Windows WAV audio cue playback backend backed by
/// [`noxa_client_win32::Win32WaveOutPlayer`] and a confined
/// [`AudioCueResolver`]. Remains 100% safe (`#![forbid(unsafe_code)]`) by
/// delegating Win32 `waveOut` FFI to `noxa-client-win32`.
pub struct Win32AudioPlayback {
    resolver: AudioCueResolver,
    player: noxa_client_win32::Win32WaveOutPlayer,
}

impl Win32AudioPlayback {
    /// Creates a new [`Win32AudioPlayback`] anchored at `resolver`.
    pub fn new(resolver: AudioCueResolver) -> Result<Self, String> {
        let player = noxa_client_win32::Win32WaveOutPlayer::new()?;
        Ok(Self { resolver, player })
    }
}

impl AudioPlaybackBackend for Win32AudioPlayback {
    fn play_cue(&self, cue: &ResolvedAudioCue, gain: f32) -> Result<(), String> {
        let wav_bytes = self.resolver.load_wav_bytes(&cue.relative_asset_path)?;
        self.play_wav(cue.id, &wav_bytes, gain)
    }

    fn play_wav(&self, tag: &'static str, wav: &[u8], gain: f32) -> Result<(), String> {
        self.player.play_wav_bytes_tagged(tag, wav, gain)
    }

    fn stop_cue(&self, tag: &'static str) {
        self.player.stop_tag(tag);
    }

    fn stop_all(&self) {
        self.player.stop_all();
    }
}

/// Returns the default native non-headless [`AudioPlaybackBackend`]:
/// [`Win32AudioPlayback`] on Windows (falling back to [`NullAudioPlayback`]
/// with a warning if worker init fails) and [`NullAudioPlayback`] on
/// non-Windows targets.
#[must_use]
pub fn default_native_audio_playback(resolver: AudioCueResolver) -> Arc<dyn AudioPlaybackBackend> {
    #[cfg(target_os = "windows")]
    {
        match Win32AudioPlayback::new(resolver) {
            Ok(backend) => Arc::new(backend),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed to initialize Win32 audio playback backend; falling back to silent audio"
                );
                Arc::new(NullAudioPlayback)
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = resolver;
        Arc::new(NullAudioPlayback)
    }
}

/// Confined local WAV cue resolver backed by `cap_std::fs::Dir` so catalog
/// lookups can never traverse outside the configured assets directory.
#[derive(Debug, Clone)]
pub struct AudioCueResolver {
    assets_root: Option<PathBuf>,
}

impl AudioCueResolver {
    /// Creates a resolver anchored at an explicit assets directory
    /// (`.../client/frontend/src/assets`).
    #[must_use]
    pub fn from_assets_dir(dir: PathBuf) -> Self {
        Self {
            assets_root: Some(dir),
        }
    }

    /// Creates a resolver anchored at a repository checkout root containing
    /// `client/frontend/src/assets`.
    #[must_use]
    pub fn from_repo_root(repo_root: &Path) -> Self {
        Self {
            assets_root: Some(repo_root.join(FRONTEND_ASSETS_REL_DIR)),
        }
    }

    /// Discovers `client/frontend/src/assets` relative to `explicit`, the
    /// current working directory, or ancestors of the running executable.
    #[must_use]
    pub fn discover(explicit: Option<&Path>) -> Self {
        if let Some(dir) = explicit {
            return Self::from_assets_dir(dir.to_path_buf());
        }
        let mut candidates = Vec::new();
        if let Ok(cwd) = std::env::current_dir() {
            for ancestor in cwd.ancestors().take(6) {
                candidates.push(ancestor.join(FRONTEND_ASSETS_REL_DIR));
            }
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(parent) = exe.parent()
        {
            candidates.push(parent.join("assets"));
            for ancestor in parent.ancestors().take(6) {
                candidates.push(ancestor.join(FRONTEND_ASSETS_REL_DIR));
            }
        }
        for cand in candidates {
            if cand.join("sounds").is_dir() {
                return Self::from_assets_dir(cand);
            }
        }
        Self { assets_root: None }
    }

    /// Returns the discovered or configured assets root directory.
    #[must_use]
    pub fn assets_root(&self) -> Option<&Path> {
        self.assets_root.as_deref()
    }

    /// Returns the number of WAV sound and speech cues embedded into this binary.
    #[must_use]
    pub fn embedded_asset_count() -> usize {
        embedded_audio_index().len()
    }

    /// Returns `true` when `relative_asset_path` is available in the embedded
    /// audio archive.
    #[must_use]
    pub fn has_embedded_asset(relative_asset_path: &str) -> bool {
        embedded_audio_index().contains_key(relative_asset_path)
    }

    /// Returns `(sound_cues, speech_en_cues, speech_de_cues)` catalog totals.
    #[must_use]
    pub const fn catalog_counts() -> (usize, usize, usize) {
        (
            SOUND_CATALOG.len(),
            SPEECH_CATALOG_EN.len(),
            SPEECH_CATALOG_DE.len(),
        )
    }

    /// Resolves a sound cue key from `noxa_ui::SOUND_CATALOG`.
    #[must_use]
    pub fn resolve_sound(&self, key: &str) -> Option<ResolvedAudioCue> {
        let cue = find_sound_cue(key)?;
        self.resolve_sound_cue(cue)
    }

    /// Resolves a localized speech cue key from `noxa_ui::SPEECH_CATALOG_{EN,DE}`.
    #[must_use]
    pub fn resolve_speech(&self, locale: SpeechLocale, key: &str) -> Option<ResolvedAudioCue> {
        let cue = find_speech_cue(locale, key)?;
        self.resolve_speech_cue(cue)
    }

    /// Resolves a [`SoundCue`] metadata entry to a confined local asset path.
    #[must_use]
    pub fn resolve_sound_cue(&self, cue: &SoundCue) -> Option<ResolvedAudioCue> {
        let rel = strip_assets_prefix(cue.relative_path)?;
        if !is_safe_wav_relpath(rel) {
            return None;
        }
        let resolved_path = self.confined_existing_path(rel);
        Some(ResolvedAudioCue {
            id: cue.id,
            kind: AudioCueKind::Sound,
            relative_asset_path: rel.to_owned(),
            resolved_path,
            gain: cue.gain,
        })
    }

    /// Resolves a [`SpeechCue`] metadata entry to a confined local asset path.
    #[must_use]
    pub fn resolve_speech_cue(&self, cue: &SpeechCue) -> Option<ResolvedAudioCue> {
        let rel = strip_assets_prefix(cue.relative_path)?;
        if !is_safe_wav_relpath(rel) {
            return None;
        }
        let resolved_path = self.confined_existing_path(rel);
        Some(ResolvedAudioCue {
            id: cue.id,
            kind: AudioCueKind::Speech(cue.locale),
            relative_asset_path: rel.to_owned(),
            resolved_path,
            gain: 1.0,
        })
    }

    /// Safely loads and validates a WAV file confined inside `assets_root`, or
    /// falls back to the compile-time embedded WAV archive when no external
    /// `assets_root` is configured (standalone desktop release binaries).
    /// Rejects path traversal, symlinks, oversized files, and non-RIFF/WAVE payloads.
    pub fn load_wav_bytes(&self, relative_asset_path: &str) -> Result<Vec<u8>, String> {
        if !is_safe_wav_relpath(relative_asset_path) {
            return Err(format!(
                "rejected unsafe audio asset path: {relative_asset_path:?}"
            ));
        }
        let Some(root_path) = self.assets_root.as_ref() else {
            return load_embedded_wav_bytes(relative_asset_path);
        };
        let dir = Dir::open_ambient_dir(root_path, ambient_authority())
            .map_err(|e| format!("open audio assets dir: {e}"))?;
        let pre_meta = dir
            .symlink_metadata(relative_asset_path)
            .map_err(|e| format!("stat audio asset {relative_asset_path:?}: {e}"))?;
        if pre_meta.is_symlink() || !pre_meta.is_file() {
            return Err(format!(
                "audio asset {relative_asset_path:?} is not a regular file"
            ));
        }
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(target_os = "linux")]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.custom_flags(0o4000); // O_NONBLOCK on Linux
        }
        #[cfg(any(target_os = "macos", target_os = "freebsd"))]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.custom_flags(0x0004); // O_NONBLOCK on macOS/FreeBSD
        }
        let file = dir
            .open_with(relative_asset_path, &opts)
            .map_err(|e| format!("open audio asset {relative_asset_path:?}: {e}"))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("stat audio asset {relative_asset_path:?}: {e}"))?;
        if !meta.is_file() {
            return Err(format!(
                "audio asset {relative_asset_path:?} is not a regular file"
            ));
        }
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            if pre_meta.dev() != meta.dev() || pre_meta.ino() != meta.ino() {
                return Err(format!(
                    "audio asset {relative_asset_path:?} changed concurrently during open"
                ));
            }
        }
        let limit = MAX_AUDIO_CUE_BYTES as u64;
        if meta.len() > limit {
            return Err(format!(
                "audio asset {relative_asset_path:?} exceeds {MAX_AUDIO_CUE_BYTES} bytes"
            ));
        }
        let mut bytes = Vec::with_capacity(
            usize::try_from(meta.len().min(limit)).unwrap_or(MAX_AUDIO_CUE_BYTES),
        );
        file.take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| format!("read audio asset {relative_asset_path:?}: {e}"))?;
        if bytes.len() > MAX_AUDIO_CUE_BYTES {
            return Err(format!(
                "audio asset {relative_asset_path:?} exceeds {MAX_AUDIO_CUE_BYTES} bytes"
            ));
        }
        if !is_valid_wav_header(&bytes) {
            return Err(format!(
                "audio asset {relative_asset_path:?} is not a valid RIFF/WAVE file"
            ));
        }
        Ok(bytes)
    }

    fn confined_existing_path(&self, rel: &str) -> Option<PathBuf> {
        let root_path = self.assets_root.as_ref()?;
        let dir = Dir::open_ambient_dir(root_path, ambient_authority()).ok()?;
        let meta = dir.symlink_metadata(rel).ok()?;
        if meta.is_symlink() || !meta.is_file() {
            return None;
        }
        Some(root_path.join(rel))
    }
}

fn strip_assets_prefix(catalog_path: &str) -> Option<&str> {
    let prefix = format!("{FRONTEND_ASSETS_REL_DIR}/");
    catalog_path.strip_prefix(&prefix)
}

/// Validates that a relative audio asset path contains only normal ASCII
/// path segments, no `..`/root/prefix/backslashes/colons/NULs, and ends with `.wav`.
#[must_use]
pub fn is_safe_wav_relpath(rel: &str) -> bool {
    if rel.is_empty()
        || !rel.is_ascii()
        || rel.contains('\\')
        || rel.contains(':')
        || rel.contains('\0')
        || !rel.to_ascii_lowercase().ends_with(".wav")
    {
        return false;
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return false;
    }
    let mut has_component = false;
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let Some(s) = seg.to_str() else {
                    return false;
                };
                if s.is_empty() || !s.is_ascii() || s.contains(':') || s.starts_with('.') {
                    return false;
                }
                has_component = true;
            }
            _ => return false,
        }
    }
    has_component
}

/// Checks standard 12-byte RIFF/WAVE header magic.
#[must_use]
pub fn is_valid_wav_header(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_audio_playback_validates_and_plays_confined_wav_cue() {
        let dir = std::env::temp_dir().join(format!(
            "noxa-audio-cue-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let sounds_dir = dir.join("sounds");
        std::fs::create_dir_all(&sounds_dir).expect("create temp sounds dir");

        // 16-bit mono 48 kHz 10 ms silence WAV
        let data = vec![0u8; 480 * 2];
        let riff_size = (4 + 24 + 8 + data.len()) as u32;
        let mut wav = Vec::with_capacity(8 + riff_size as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&riff_size.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        std::fs::write(sounds_dir.join("dm.wav"), &wav).expect("write dm.wav");

        let resolver = AudioCueResolver::from_assets_dir(dir.clone());
        let cue = resolver.resolve_sound("dm").expect("resolve dm sound cue");
        let playback = Win32AudioPlayback::new(resolver.clone()).expect("init Win32AudioPlayback");
        playback.play_cue(&cue, 0.5).expect("play valid cue");
        playback.stop_all();

        let bad_cue = ResolvedAudioCue {
            id: "bad",
            kind: AudioCueKind::Sound,
            relative_asset_path: "../escape.wav".to_owned(),
            resolved_path: None,
            gain: 1.0,
        };
        assert!(playback.play_cue(&bad_cue, 1.0).is_err());

        let default_backend = default_native_audio_playback(resolver);
        default_backend
            .play_cue(&cue, 0.25)
            .expect("default native audio playback plays cue");
        default_backend.stop_all();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_embedded_recording_decodes_without_an_assets_dir() {
        let resolver = AudioCueResolver { assets_root: None };
        assert!(
            AudioCueResolver::embedded_asset_count() >= SOUND_CATALOG.len(),
            "embedded archive must contain all catalog sound cues"
        );
        let sounds = SOUND_CATALOG.iter().map(|c| {
            (
                resolver.resolve_sound(c.id),
                c.id,
                f64::from(c.duration_secs),
            )
        });
        let speech = SPEECH_CATALOG_EN.iter().chain(SPEECH_CATALOG_DE).map(|c| {
            (
                resolver.resolve_speech(c.locale, c.id),
                c.id,
                c.duration_secs,
            )
        });
        let mut checked = 0;
        let mut broken = Vec::new();
        for (cue, id, secs) in sounds.chain(speech) {
            checked += 1;
            let pcm = cue
                .ok_or_else(|| "not in the catalog".to_owned())
                .and_then(|cue| {
                    let wav = resolver.load_wav_bytes(&cue.relative_asset_path)?;
                    noxa_client_win32::parse_and_scale_wav_pcm(&wav, 1.0)
                });
            match pcm {
                Ok(pcm) if pcm.pcm_i16_le.iter().all(|b| *b == 0) => {
                    broken.push(format!("{id}: silent"));
                }
                // The queue waits as long as the catalog says.
                Ok(pcm) if (pcm.duration_ms() as f64 - secs * 1000.0).abs() > 20.0 => {
                    broken.push(format!("{id}: lasts {} ms", pcm.duration_ms()));
                }
                Ok(_) => {}
                Err(err) => broken.push(format!("{id}: {err}")),
            }
        }
        assert!(broken.is_empty(), "{checked} checked, broken: {broken:#?}");
        assert_eq!(checked, AudioCueResolver::embedded_asset_count());
        assert!(resolver.load_wav_bytes("../escape.wav").is_err());
    }
}
