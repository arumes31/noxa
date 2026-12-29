//! Local WAV asset resolver and audio playback backend trait mapping
//! `noxa_ui::audio_catalog` sound and localized EN/DE speech cue keys to
//! confined `client/frontend/src/assets/{sounds,speech}` paths.

use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use noxa_ui::{
    FRONTEND_ASSETS_REL_DIR, SOUND_CATALOG, SPEECH_CATALOG_DE, SPEECH_CATALOG_EN, SoundCue,
    SpeechCue, SpeechLocale, find_sound_cue, find_speech_cue,
};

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

    pub fn clear(&self) {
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

    fn stop_all(&self) {}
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

    /// Safely loads and validates a WAV file confined inside `assets_root`.
    /// Rejects path traversal, symlinks, oversized files, and non-RIFF/WAVE payloads.
    pub fn load_wav_bytes(&self, relative_asset_path: &str) -> Result<Vec<u8>, String> {
        if !is_safe_wav_relpath(relative_asset_path) {
            return Err(format!(
                "rejected unsafe audio asset path: {relative_asset_path:?}"
            ));
        }
        let root_path = self
            .assets_root
            .as_ref()
            .ok_or_else(|| "local audio assets directory is not configured".to_owned())?;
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
