//! Native share audio profile, fallback planning and 20 ms PCM framing.
//! Port of `audio.go`.

use std::fmt;

use noxa_gocompat_time::Time;

/// Opus audio profile: 48 kHz stereo, 20 ms frames (960 samples per channel).
pub const AUDIO_RATE: usize = 48_000;
pub const AUDIO_CHANNELS: usize = 2;
pub const AUDIO_FRAME: usize = 960;
/// Matches the webview's music-quality screen audio (128 kbps).
pub const AUDIO_BITRATE: usize = 128_000;
/// Duration of one Opus frame in nanoseconds (20 ms).
pub const FRAME_DURATION_NANOS: i64 = (AUDIO_FRAME as i64) * 1_000_000_000 / (AUDIO_RATE as i64);

/// What a share's audio carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum AudioMode {
    #[default]
    None,
    /// The shared window's process tree only.
    Application,
    /// Everything except noXa's own process tree.
    System,
}

impl AudioMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Application => "application",
            Self::System => "system",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "none" => Some(Self::None),
            "application" => Some(Self::Application),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

impl fmt::Display for AudioMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Returns the ordered list of audio sources to try for a request: an
/// application share falls back to system audio (minus noXa), never to plain
/// endpoint loopback, which would echo every voice noXa plays.
pub fn audio_plan(requested: &str, window: bool) -> Vec<AudioMode> {
    match AudioMode::parse(requested) {
        Some(AudioMode::Application) => {
            if window {
                vec![AudioMode::Application, AudioMode::System]
            } else {
                vec![AudioMode::System]
            }
        }
        Some(AudioMode::System) => vec![AudioMode::System],
        Some(AudioMode::None) | None => Vec::new(),
    }
}

/// One encoded 20 ms Opus packet and the capture time of its first sample.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioPacket {
    pub data: Vec<u8>,
    pub captured: Time,
}

/// Cuts interleaved stereo PCM packets of any size into 20 ms frames and dates
/// each frame by the capture time of its first sample. A gap (> 20 ms) or
/// discontinuity restarts the frame (partial samples are dropped).
#[derive(Debug, Default)]
pub struct AudioFramer {
    buf: Vec<i16>,
    start: Time,
}

impl AudioFramer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends `pcm` (interleaved stereo) captured at `at`; `emit` receives
    /// each complete 20 ms frame (`AUDIO_FRAME * AUDIO_CHANNELS` samples).
    pub fn push(
        &mut self,
        pcm: &[i16],
        at: Time,
        discontinuity: bool,
        mut emit: impl FnMut(&[i16], Time),
    ) {
        if !self.buf.is_empty() {
            let buffered_samples = (self.buf.len() / AUDIO_CHANNELS) as i64;
            let expected = self
                .start
                .add(buffered_samples * 1_000_000_000 / (AUDIO_RATE as i64));
            let d = at.sub(expected);
            if discontinuity || !(-FRAME_DURATION_NANOS..=FRAME_DURATION_NANOS).contains(&d) {
                self.buf.clear();
            }
        }
        if self.buf.is_empty() {
            self.start = at;
        }
        self.buf.extend_from_slice(pcm);
        let frame_len = AUDIO_FRAME * AUDIO_CHANNELS;
        while self.buf.len() >= frame_len {
            emit(&self.buf[..frame_len], self.start);
            self.buf.drain(..frame_len);
            self.start = self.start.add(FRAME_DURATION_NANOS);
        }
    }
}
