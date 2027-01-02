//! Opens the cameras, screens and windows this user chose to show. Nothing
//! here runs before the user pressed the button for it.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use noxa_client::desktop::{
    AudioMode, AudioPacket, Camera, CaptureConfig, CaptureError, MonitorTarget, NativeAudioSession,
    NativeCaptureBackend, NativeCaptureSession, Region, Source, audio_plan,
};
use noxa_client::settings::Settings;
use noxa_client_media::quality::Level;
use noxa_client_video::quality::{
    DEFAULT_SHARE_PRESET, SharePreset, ShareTarget, camera_bitrate, publication_codecs,
    screen_codecs, share_target,
};
use noxa_client_video::{
    CameraBackend, CameraSettings, CodecBackend, CodecSupport, EncodedFrame, RtpClock, VideoCodec,
    start_camera,
};
use noxa_netproto::MediaLimits;

use super::share_picker;
use super::voice_session::lock;

/// Takes the encoded pictures of a source.
pub type VideoSink = Box<dyn Fn(EncodedFrame) + Send + Sync>;
/// Takes the encoded sound of a source.
pub type SoundSink = Arc<dyn Fn(AudioPacket) + Send + Sync>;

/// What the camera may use in the low-bandwidth mode.
const LOW_BANDWIDTH: i64 = 150_000;
const SYSTEM_INSTEAD: &str = "The application's own audio cannot be captured; sharing system audio \
    without noXa instead.";
pub(super) const NO_SOUND: &str = "Share audio is unavailable; sharing without audio.";

/// A camera or screen the user chose. It is opened again when the codec or the
/// connection changes, and once after an error.
pub trait OwnVideo: Send + Sync {
    /// What it shows, for the user.
    fn name(&self) -> String {
        "Camera".to_owned()
    }

    /// The best quality that was asked for, inside the server's limits.
    fn top(&self, limits: MediaLimits, low_bandwidth: bool) -> Level;

    /// What can be sent, best first.
    fn codecs(&self, support: &[CodecSupport]) -> Vec<VideoCodec> {
        publication_codecs(support, false)
    }

    /// May take seconds. Another source than the chosen one is never opened.
    fn open(
        &self,
        codec: VideoCodec,
        level: Level,
        limits: MediaLimits,
        sink: VideoSink,
    ) -> Result<Box<dyn NativeCaptureSession>, CaptureError>;

    /// Its sound, and what to tell when that is not what was asked for.
    fn sound(&self, _: &SoundSink) -> (Option<Box<dyn NativeAudioSession>>, Option<&'static str>) {
        (None, None)
    }
}

pub(super) struct OwnCamera {
    pub cameras: Arc<dyn CameraBackend>,
    pub codecs: Arc<dyn CodecBackend>,
    pub settings: Settings,
}

/// The camera a saved value means: an ID, a name, or "" for the default one.
fn camera_id(saved: &str, cameras: &[Camera]) -> String {
    // The old client saved what its browser called the camera.
    let browser = saved.len() == 64 && saved.bytes().all(|b| b.is_ascii_hexdigit());
    if browser || ["", "default", "System Default"].contains(&saved) {
        return String::new();
    }
    let named = cameras.iter().find(|c| c.id == saved || c.name == saved);
    // An unplugged one is not replaced by another: that is said instead.
    named.map_or_else(|| saved.to_owned(), |c| c.id.clone())
}

impl OwnVideo for OwnCamera {
    fn top(&self, limits: MediaLimits, low_bandwidth: bool) -> Level {
        let format = CameraSettings::from_settings(&self.settings, limits).format;
        let bitrate = camera_bitrate(format.width, format.height, limits, 1);
        Level {
            max_width: format.width.into(),
            max_height: format.height.into(),
            fps: format.fps.into(),
            bitrate: if low_bandwidth {
                bitrate.min(LOW_BANDWIDTH)
            } else {
                bitrate
            },
        }
    }

    fn open(
        &self,
        codec: VideoCodec,
        level: Level,
        limits: MediaLimits,
        sink: VideoSink,
    ) -> Result<Box<dyn NativeCaptureSession>, CaptureError> {
        let mut settings = CameraSettings::from_settings(&self.settings, limits);
        if !settings.device_id.is_empty() {
            settings.device_id = camera_id(&settings.device_id, &self.cameras.cameras());
        }
        let (cameras, codecs) = (Arc::clone(&self.cameras), Arc::clone(&self.codecs));
        let session = start_camera(cameras, codecs, settings, Some(codec), level.bitrate, sink)?;
        Ok(Box::new(session))
    }
}

pub(super) struct OwnScreen {
    capture: Arc<dyn NativeCaptureBackend>,
    source: Source,
    name: String,
    /// Tells a window or screen from another one that got its number.
    exe: Option<String>,
    monitor: Option<MonitorTarget>,
    preset: SharePreset,
    ceiling: i64,
    audio: AudioMode,
}

impl OwnScreen {
    /// `id` is one of the picker. `None`: there is no such window or screen
    /// (any more), or the quality is out of range. `region` is the part of a
    /// screen to show.
    pub(super) fn new(
        capture: Arc<dyn NativeCaptureBackend>,
        id: &str,
        preset: SharePreset,
        ceiling: i64,
        audio: AudioMode,
        region: Option<Region>,
    ) -> Option<Self> {
        share_target(preset, ceiling, MediaLimits::default())?;
        let (mut source, mut exe, mut monitor) = (share_picker::source(id)?, None, None);
        let name;
        if source.window != 0 {
            let mut windows = capture.windows().into_iter();
            let window = windows.find(|w| w.handle == source.window)?;
            name = if window.title.is_empty() {
                window.exe.clone()
            } else {
                window.title
            };
            exe = Some(window.exe);
        } else {
            let mut monitors = capture.monitors().into_iter();
            monitor = Some(monitors.find(|m| m.index == source.monitor)?);
            let part = if region.is_some() { "Part of " } else { "" };
            name = format!("{part}Display {}", source.monitor + 1);
            source.region = region;
        }
        Some(Self {
            capture,
            audio: match audio {
                AudioMode::Application if source.window == 0 => AudioMode::System,
                other => other,
            },
            source,
            name,
            exe,
            monitor,
            preset,
            ceiling,
        })
    }

    fn still_there(&self) -> bool {
        if let Some(monitor) = &self.monitor {
            return self.capture.monitors().contains(monitor);
        }
        // A live but unlisted handle may have been reassigned to another program.
        let windows = self.capture.windows();
        let listed = windows.iter().find(|w| w.handle == self.source.window);
        self.capture.window_state(self.source.window).0
            && listed.is_some_and(|w| Some(&w.exe) == self.exe.as_ref())
    }
}

impl OwnVideo for OwnScreen {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn top(&self, limits: MediaLimits, _: bool) -> Level {
        let target = share_target(self.preset, self.ceiling, limits)
            .or_else(|| share_target(DEFAULT_SHARE_PRESET, 0, limits));
        let target = target.unwrap_or(ShareTarget {
            max_width: 1280,
            max_height: 720,
            fps: 30,
            bitrate: 2_500_000,
        });
        Level {
            max_width: target.max_width.into(),
            max_height: target.max_height.into(),
            fps: target.fps.into(),
            bitrate: target.bitrate,
        }
    }

    fn codecs(&self, support: &[CodecSupport]) -> Vec<VideoCodec> {
        screen_codecs(support)
    }

    fn open(
        &self,
        codec: VideoCodec,
        level: Level,
        _: MediaLimits,
        sink: VideoSink,
    ) -> Result<Box<dyn NativeCaptureSession>, CaptureError> {
        if !self.still_there() {
            return Err(CaptureError::SourceClosed);
        }
        let config = CaptureConfig {
            source: self.source.clone(),
            max_width: level.max_width as i32,
            max_height: level.max_height as i32,
            fps: level.fps as i32,
            bitrate: level.bitrate,
            vp8: codec == VideoCodec::Vp8,
            ..CaptureConfig::default()
        };
        let clock = Mutex::new(RtpClock::new(Instant::now()));
        let on_frame = move |frame| {
            let frame = EncodedFrame::from_captured(frame, &mut lock(&clock));
            sink(frame);
        };
        self.capture.start(config, Box::new(on_frame))
    }

    fn sound(
        &self,
        sink: &SoundSink,
    ) -> (Option<Box<dyn NativeAudioSession>>, Option<&'static str>) {
        let window = self.source.window;
        let plan = audio_plan(self.audio.as_str(), window != 0);
        for mode in &plan {
            let sink = Arc::clone(sink);
            let started =
                self.capture
                    .start_audio(*mode, window, Box::new(move |packet| sink(packet)));
            match started {
                Ok(session) => {
                    return (
                        Some(session),
                        (*mode != self.audio).then_some(SYSTEM_INSTEAD),
                    );
                }
                Err(error) => {
                    tracing::warn!(%error, mode = mode.as_str(), "no sound for a screen share");
                    if error == CaptureError::OpusUnavailable {
                        break; // no other source helps
                    }
                }
            }
        }
        (None, (!plan.is_empty()).then_some(NO_SOUND))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use noxa_client::desktop::WindowTarget;

    use super::*;

    struct Silent(AudioMode);

    impl NativeAudioSession for Silent {
        fn mode(&self) -> AudioMode {
            self.0
        }
        fn close(&self) {}
    }

    #[derive(Default)]
    struct Computer {
        windows: Mutex<Vec<WindowTarget>>,
        no_sound_of: Vec<AudioMode>,
    }

    impl NativeCaptureBackend for Computer {
        fn supported(&self) -> bool {
            true
        }
        fn monitors(&self) -> Vec<MonitorTarget> {
            vec![MonitorTarget {
                width: 1920,
                height: 1080,
                ..MonitorTarget::default()
            }]
        }
        fn windows(&self) -> Vec<WindowTarget> {
            lock(&self.windows).clone()
        }
        fn cameras(&self) -> Vec<Camera> {
            Vec::new()
        }
        fn foreground_window(&self) -> u64 {
            0
        }
        fn window_state(&self, _: u64) -> (bool, bool) {
            (true, false)
        }
        fn thumbnails(
            &self,
            _: &[Source],
            _: i32,
            _: i32,
            _: Duration,
        ) -> HashMap<Source, Vec<u8>> {
            HashMap::new()
        }
        /// Says what it was asked for.
        fn start(
            &self,
            config: CaptureConfig,
            _: Box<dyn Fn(noxa_client::desktop::CapturedFrame) + Send + Sync>,
        ) -> Result<Box<dyn NativeCaptureSession>, CaptureError> {
            Err(CaptureError::Backend(format!(
                "{} {} {} {}x{} {}",
                config.source.window,
                config.source.region.map_or(0.0, |r| r.width),
                config.source.monitor,
                config.max_width,
                config.max_height,
                config.vp8
            )))
        }
        fn start_audio(
            &self,
            mode: AudioMode,
            _: u64,
            _: Box<dyn Fn(AudioPacket) + Send + Sync>,
        ) -> Result<Box<dyn NativeAudioSession>, CaptureError> {
            if self.no_sound_of.contains(&mode) {
                return Err(CaptureError::AudioUnsupported);
            }
            Ok(Box::new(Silent(mode)))
        }
    }

    fn window(exe: &str) -> Mutex<Vec<WindowTarget>> {
        Mutex::new(vec![WindowTarget {
            handle: 7,
            exe: exe.to_owned(),
            ..WindowTarget::default()
        }])
    }

    fn screen(computer: &Arc<Computer>, id: &str, audio: AudioMode) -> Option<OwnScreen> {
        let capture = Arc::clone(computer) as Arc<dyn NativeCaptureBackend>;
        OwnScreen::new(capture, id, SharePreset::Hd, 0, audio, None)
    }

    fn opened(screen: &OwnScreen) -> CaptureError {
        let limits = MediaLimits::default();
        let level = screen.top(limits, false);
        let result = screen.open(VideoCodec::Vp8, level, limits, Box::new(|_| {}));
        result.err().unwrap()
    }

    #[test]
    fn only_the_chosen_window_is_opened() {
        let computer = Arc::new(Computer {
            windows: window("game.exe"),
            ..Computer::default()
        });
        assert!(screen(&computer, "window:8", AudioMode::None).is_none());
        assert!(screen(&computer, "monitor:1", AudioMode::None).is_none());
        assert!(screen(&computer, "camera:0", AudioMode::None).is_none());
        let share = screen(&computer, "window:7", AudioMode::None).unwrap();
        let asked = CaptureError::Backend("7 0 0 1920x1080 true".to_owned());
        assert_eq!(opened(&share), asked);
        let part = Region {
            width: 0.5,
            ..Region::default()
        };
        let capture = Arc::clone(&computer) as Arc<dyn NativeCaptureBackend>;
        let (preset, audio) = (SharePreset::Hd, AudioMode::None);
        let share_part = OwnScreen::new(capture, "monitor:0", preset, 0, audio, Some(part));
        let asked = CaptureError::Backend("0 0.5 0 1920x1080 true".to_owned());
        let share_part = share_part.unwrap();
        assert_eq!(opened(&share_part), asked);
        assert_eq!(share_part.name(), "Part of Display 1");
        assert_eq!(share.name(), "game.exe");
        let removed = lock(&computer.windows).pop().unwrap();
        assert_eq!(opened(&share), CaptureError::SourceClosed);
        lock(&computer.windows).push(removed);
        // Windows gives the number of a closed window to another one.
        lock(&computer.windows)[0].exe = "mail.exe".to_owned();
        assert_eq!(opened(&share), CaptureError::SourceClosed);
    }

    #[test]
    fn sound_falls_back_and_says_so() {
        let sink: SoundSink = Arc::new(|_| {});
        let sound = |no_sound_of: &[AudioMode], id, audio| {
            let computer = Arc::new(Computer {
                windows: window("game.exe"),
                no_sound_of: no_sound_of.to_vec(),
            });
            let (session, told) = screen(&computer, id, audio).unwrap().sound(&sink);
            (session.map(|s| s.mode()), told)
        };
        use AudioMode::{Application, System};
        assert_eq!(sound(&[], "window:7", AudioMode::None), (None, None));
        assert_eq!(
            sound(&[], "window:7", Application),
            (Some(Application), None)
        );
        assert_eq!(
            sound(&[Application], "window:7", Application),
            (Some(System), Some(SYSTEM_INSTEAD))
        );
        assert_eq!(
            sound(&[Application, System], "window:7", Application),
            (None, Some(NO_SOUND))
        );
        // A whole screen has no application of its own.
        assert_eq!(sound(&[], "monitor:0", Application), (Some(System), None));
    }

    #[test]
    fn a_saved_camera_is_found_by_id_and_name_and_never_replaced() {
        let cameras = [Camera {
            id: "id-1".to_owned(),
            name: "Webcam".to_owned(),
        }];
        assert_eq!(camera_id("System Default", &cameras), "");
        assert_eq!(camera_id(&"ab".repeat(32), &cameras), "");
        assert_eq!(camera_id("Webcam", &cameras), "id-1");
        assert_eq!(camera_id("id-1", &cameras), "id-1");
        assert_eq!(camera_id("unplugged", &cameras), "unplugged");
    }

    #[test]
    fn the_camera_keeps_to_the_limits_and_the_low_bandwidth_mode() {
        let camera = OwnCamera {
            cameras: Arc::new(noxa_client_video::NoCameraBackend),
            codecs: Arc::new(noxa_client_video::vp8::Vp8Backend),
            settings: Settings::default(),
        };
        let none = MediaLimits::default();
        let top = camera.top(none, false);
        assert_eq!((top.max_width, top.max_height), (640, 360));
        assert_eq!(top.bitrate, 1_700_000);
        assert_eq!(camera.top(none, true).bitrate, LOW_BANDWIDTH);
        let small = MediaLimits {
            video_max_width: 320,
            video_max_height: 180,
            video_max_bitrate: 0,
        };
        assert_eq!(camera.top(small, false).max_width, 320);
    }
}
