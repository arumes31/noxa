//! The whole path with the software codec: source, encoder, receiver, picture.

mod damage;

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use noxa_client::Settings;
use noxa_client::desktop::{Camera, CaptureError, NativeCaptureSession, PixelRect, Region};
use noxa_client_video::convert::bgra_to_nv12;
use noxa_client_video::vp8::Vp8Backend;
use noxa_client_video::*;
use noxa_netproto::MediaLimits;

/// What the test source shows; a new picture is delivered when `seq` grows.
#[derive(Default)]
struct Scene {
    seq: AtomicU64,
    grey: AtomicI32,
    width: AtomicI32,
    closed: AtomicBool,
    crop: Mutex<PixelRect>,
}

struct Fake {
    scene: Arc<Scene>,
    seen: u64,
}

impl PictureSource for Fake {
    fn poll(&mut self) -> Result<Option<(i32, i32)>, CaptureError> {
        if self.scene.closed.load(Ordering::Relaxed) {
            return Err(CaptureError::SourceClosed);
        }
        let seq = self.scene.seq.load(Ordering::Relaxed);
        if seq == self.seen {
            return Ok(None);
        }
        self.seen = seq;
        Ok(Some((self.scene.width.load(Ordering::Relaxed), 120)))
    }

    fn render(
        &mut self,
        crop: PixelRect,
        out: (i32, i32),
        matrix: YuvMatrix,
    ) -> Result<Nv12Frame, CaptureError> {
        *self.scene.crop.lock().unwrap() = crop;
        assert!(crop.w > 0 && crop.h > 0);
        let grey = self.scene.grey.load(Ordering::Relaxed) as u8;
        let (w, h) = (out.0 as usize, out.1 as usize);
        Ok(bgra_to_nv12(&[grey, grey, grey, 255].repeat(w * h), w, h, matrix).unwrap())
    }
}

type Frames = Arc<Mutex<Vec<EncodedFrame>>>;

fn share(scene: &Arc<Scene>, fps: i32) -> (EncodeSession, Frames) {
    share_region(scene, fps, None)
}

fn share_region(scene: &Arc<Scene>, fps: i32, region: Option<Region>) -> (EncodeSession, Frames) {
    let frames = Frames::default();
    let sink = Arc::clone(&frames);
    let source = Fake {
        scene: Arc::clone(scene),
        seen: 0,
    };
    let config = PipelineConfig {
        codec: Some(VideoCodec::Vp8),
        fps,
        bitrate: 500_000,
        region,
        ..PipelineConfig::default()
    };
    let session = EncodeSession::start(
        config,
        Arc::new(Vp8Backend),
        move || Ok(Box::new(source) as Box<dyn PictureSource>),
        Box::new(move |frame| sink.lock().unwrap().push(frame)),
    );
    (session.unwrap(), frames)
}

fn scene(width: i32) -> Arc<Scene> {
    let scene = Scene::default();
    scene.seq.store(1, Ordering::Relaxed);
    scene.width.store(width, Ordering::Relaxed);
    scene.grey.store(90, Ordering::Relaxed);
    Arc::new(scene)
}

#[track_caller]
fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn receiver() -> (VideoReceiver, Arc<AtomicU64>) {
    let requests = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&requests);
    let ask = Box::new(move || {
        count.fetch_add(1, Ordering::Relaxed);
    });
    let receiver = VideoReceiver::start(Arc::new(Vp8Backend), ask, Box::new(|| {})).unwrap();
    (receiver, requests)
}

#[test]
fn a_partial_display_renders_only_the_selected_area() {
    let scene = scene(320);
    let area = Region {
        x: 0.25,
        y: 0.25,
        width: 0.5,
        height: 0.6,
    };
    let (_session, frames) = share_region(&scene, 30, Some(area));
    wait("cropped frame", || !frames.lock().unwrap().is_empty());
    assert_eq!(
        *scene.crop.lock().unwrap(),
        PixelRect {
            x: 80,
            y: 30,
            w: 160,
            h: 72
        }
    );
}

#[test]
fn a_static_picture_is_repeated_and_keyframes_come_on_demand() {
    let scene = scene(160);
    let (session, frames) = share(&scene, 30);
    let count = || frames.lock().unwrap().len();
    wait("first frame", || count() == 1);
    assert!(frames.lock().unwrap()[0].keyframe);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        count(),
        1,
        "a static picture is not encoded again and again"
    );
    session.request_keyframe();
    wait("requested keyframe", || count() == 2);
    assert!(frames.lock().unwrap()[1].keyframe);
    wait("repeated picture", || count() == 3);
    {
        let frames = frames.lock().unwrap();
        assert!(!frames[2].keyframe);
        let gap = frames[2].captured - frames[1].captured;
        assert!(gap > Duration::from_millis(900), "{gap:?}");
        // The media clock follows the capture times.
        let ticks = frames[2]
            .rtp_timestamp
            .wrapping_sub(frames[1].rtp_timestamp);
        let expected = gap.as_micros() as i64 * 90 / 1000;
        assert!(
            (i64::from(ticks) - expected).abs() < 200,
            "{ticks} {expected}"
        );
    }
    session.set_paused(true);
    std::thread::sleep(Duration::from_millis(50));
    let paused = count();
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(count(), paused);
    session.set_paused(false);
    wait("frame after the pause", || count() > paused);
    assert!(frames.lock().unwrap()[paused].keyframe);
}

#[test]
fn a_resize_settles_before_the_encoder_changes() {
    let scene = scene(160);
    let (session, frames) = share(&scene, 60);
    let last = || frames.lock().unwrap().last().map(|f| (f.width, f.keyframe));
    wait("first frame", || last().is_some());
    // The window grows; then it paints nothing more.
    scene.width.store(320, Ordering::Relaxed);
    scene.seq.store(2, Ordering::Relaxed);
    let resized = Instant::now();
    wait("new size", || last() == Some((320, true)));
    assert!(resized.elapsed() >= Duration::from_millis(280));
    let preview = session.preview(64, 64).unwrap();
    assert_eq!((preview.width, preview.height), (64, 24));
    session.set_max_size(160, 160);
    wait("limited size", || last() == Some((160, true)));
    scene.closed.store(true, Ordering::Relaxed);
    let mut failure = None;
    wait("closed window", || {
        failure = session.take_failure();
        failure.is_some()
    });
    assert_eq!(failure, Some(CaptureError::SourceClosed));
}

#[test]
fn a_source_without_pictures_fails_the_start() {
    let scene = Arc::new(Scene::default());
    let source = Fake { scene, seen: 0 };
    let config = PipelineConfig {
        first_picture: Duration::from_millis(50),
        ..PipelineConfig::default()
    };
    let result = EncodeSession::start(
        config,
        Arc::new(Vp8Backend),
        move || Ok(Box::new(source) as Box<dyn PictureSource>),
        Box::new(|_| {}),
    );
    assert!(result.is_err());
}

/// Windows can hang when it starts to capture a window that closes.
#[test]
fn a_thread_that_hangs_does_not_freeze_the_app() {
    let source = Fake {
        scene: scene(160),
        seen: 0,
    };
    let (hung, hangs) = std::sync::mpsc::channel();
    let session = EncodeSession::start(
        PipelineConfig {
            codec: Some(VideoCodec::Vp8),
            fps: 30,
            bitrate: 500_000,
            ..PipelineConfig::default()
        },
        Arc::new(Vp8Backend),
        move || Ok(Box::new(source) as Box<dyn PictureSource>),
        Box::new(move |_| {
            let _ = hung.send(());
            std::thread::sleep(Duration::from_secs(3600));
        }),
    )
    .unwrap();
    hangs.recv_timeout(Duration::from_secs(10)).unwrap();
    let begin = Instant::now();
    session.close();
    assert!(begin.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_viewer_sees_the_picture() {
    let scene = scene(160);
    let (session, frames) = share(&scene, 60);
    let (viewer, requests) = receiver();
    let mut sent = 0;
    let mut forward = |viewer: &VideoReceiver| {
        for frame in frames.lock().unwrap().iter().skip(sent) {
            viewer.push(frame.clone());
            sent += 1;
        }
    };
    wait("first picture", || {
        forward(&viewer);
        viewer.latest().is_some()
    });
    let first = viewer.latest().unwrap();
    assert_eq!((first.width, first.height), (160, 120));
    assert!(first.rgba[0].abs_diff(90) < 6, "{}", first.rgba[0]);
    scene.grey.store(200, Ordering::Relaxed);
    scene.seq.store(2, Ordering::Relaxed);
    wait("changed picture", || {
        forward(&viewer);
        viewer.latest().unwrap().rgba[0].abs_diff(200) < 6
    });
    assert!(viewer.latest().unwrap().seq > first.seq);
    assert_eq!(requests.load(Ordering::Relaxed), 0);
    // A tile gets a smaller picture without a new frame.
    viewer.set_max_size(80, 80);
    wait("scaled picture", || {
        let p = viewer.latest().unwrap();
        (p.width, p.height, p.video_width) == (80, 60, 160)
    });
    assert_eq!(viewer.thumbnail(40, 40).unwrap().width, 40);
    drop(session);
}

#[test]
fn a_viewer_asks_for_a_keyframe_when_it_cannot_decode() {
    let scene = scene(160);
    let (session, frames) = share(&scene, 60);
    wait("frames", || {
        scene.seq.fetch_add(1, Ordering::Relaxed);
        frames.lock().unwrap().len() >= 6
    });
    drop(session);
    let frames = frames.lock().unwrap().clone();
    let (viewer, requests) = receiver();
    // Joined in the middle: nothing can be shown, and only one request is sent.
    for frame in &frames[1..4] {
        viewer.push(frame.clone());
    }
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    assert!(viewer.latest().is_none());
    viewer.push(frames[0].clone());
    wait("picture", || viewer.latest().is_some());
    viewer.frame_lost();
    viewer.push(frames[1].clone());
    let stats = viewer.stats();
    assert_eq!((stats.decoded, stats.dropped), (1, 4));
    // Damaged data is an error, not a picture.
    let shown = viewer.latest().unwrap().seq;
    let mut damaged = frames[0].clone();
    damaged.data.truncate(12);
    viewer.push(damaged);
    wait("decode error", || viewer.stats().errors == 1);
    assert_eq!(viewer.latest().unwrap().seq, shown);
}

#[test]
fn a_slow_viewer_drops_pictures_instead_of_queueing() {
    let scene = scene(160);
    let (session, frames) = share(&scene, 60);
    wait("frames", || {
        scene.seq.fetch_add(1, Ordering::Relaxed);
        frames.lock().unwrap().len() >= 100
    });
    drop(session);
    let frames = frames.lock().unwrap().clone();
    let (viewer, _) = receiver();
    let begin = Instant::now();
    for frame in &frames {
        viewer.push(frame.clone());
    }
    assert!(begin.elapsed() < Duration::from_millis(500), "push blocks");
    wait("end of the queue", || {
        let s = viewer.stats();
        s.decoded + s.dropped == frames.len() as u64
    });
    let stats = viewer.stats();
    let shown = viewer.latest().map_or(0, |p| p.seq);
    assert!(stats.dropped + stats.skipped > 0, "{stats:?}");
    assert!(shown <= stats.decoded - stats.skipped, "{shown} {stats:?}");
}

struct TestCamera {
    size: (i32, i32),
    start: Instant,
    unplugged: Arc<AtomicBool>,
}

impl CameraBackend for TestCamera {
    fn cameras(&self) -> Vec<Camera> {
        Vec::new()
    }

    fn open(&self, id: &str, _format: CameraFormat) -> Result<Box<dyn CameraFeed>, CaptureError> {
        if id == "busy" {
            return Err(CaptureError::CameraBusy);
        }
        Ok(Box::new(TestCamera {
            unplugged: Arc::clone(&self.unplugged),
            ..*self
        }))
    }
}

impl CameraFeed for TestCamera {
    /// Left half black, right half white.
    fn latest(&self, seq: u64) -> Result<Option<CameraPicture>, CaptureError> {
        if self.unplugged.load(Ordering::Relaxed) {
            return Err(CaptureError::Backend("camera stopped".to_owned()));
        }
        let now = 1 + self.start.elapsed().as_millis() as u64 / 33;
        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
        let row = [[0, 0, 0, 255].repeat(w / 2), [255; 4].repeat(w / 2)].concat();
        Ok((now > seq).then(|| CameraPicture {
            seq: now,
            width: self.size.0,
            height: self.size.1,
            bgra: Arc::new(row.repeat(h)),
        }))
    }
}

#[test]
fn the_camera_is_cropped_mirrored_only_locally_and_ends_when_unplugged() {
    let unplugged = Arc::new(AtomicBool::new(false));
    let cameras = Arc::new(TestCamera {
        size: (640, 480),
        start: Instant::now(),
        unplugged: Arc::clone(&unplugged),
    });
    let mut settings = CameraSettings::from_settings(&Settings::default(), MediaLimits::default());
    settings.mirror_preview = true;
    settings.effect = CameraEffect::None;
    let start = |settings: &CameraSettings, viewer: Option<Arc<VideoReceiver>>| {
        start_camera(
            cameras.clone(),
            Arc::new(Vp8Backend),
            settings.clone(),
            Some(VideoCodec::Vp8),
            1_000_000,
            Box::new(move |frame| {
                if let Some(viewer) = &viewer {
                    viewer.push(frame);
                }
            }),
        )
    };
    let busy = CameraSettings {
        device_id: "busy".to_owned(),
        ..settings.clone()
    };
    assert_eq!(start(&busy, None).err(), Some(CaptureError::CameraBusy));
    let viewer = Arc::new(receiver().0);
    let session = start(&settings, Some(Arc::clone(&viewer))).unwrap();
    wait("camera picture", || viewer.latest().is_some());
    let sent = viewer.latest().unwrap();
    assert_eq!((sent.width, sent.height), (640, 360));
    assert!(sent.rgba[4 * 100] < 20 && sent.rgba[4 * 500] > 235);
    let preview = session.preview(640, 360).unwrap();
    assert!(preview.rgba[4 * 100] > 235 && preview.rgba[4 * 500] < 20);
    unplugged.store(true, Ordering::Relaxed);
    wait("unplugged", || session.take_failure().is_some());
}

#[test]
fn camera_settings_follow_the_user_and_the_server() {
    let mut settings = Settings {
        camera_background: "replace".to_owned(),
        camera_background_scene: "warm".to_owned(),
        camera_fps: 60,
        ..Settings::default()
    };
    let limits = MediaLimits {
        video_max_width: 320,
        video_max_height: 240,
        ..MediaLimits::default()
    };
    let camera = CameraSettings::from_settings(&settings, limits);
    assert_eq!((camera.format.width, camera.format.height), (320, 180));
    assert_eq!((camera.format.fps, camera.effect), (60, CameraEffect::Warm));
    settings.camera_background = "blur".to_owned();
    settings.camera_blur_strength = 99;
    let camera = CameraSettings::from_settings(&settings, MediaLimits::default());
    assert_eq!((camera.format.width, camera.format.height), (640, 360));
    assert_eq!(camera.effect, CameraEffect::Blur(30.0));
}

#[test]
fn damaged_vp8_never_stops_a_viewer() {
    damage::attack(Arc::new(Vp8Backend), VideoCodec::Vp8, 100);
}

/// Notes how encoders are opened, and decodes a few words, each with its own fault.
#[derive(Default)]
struct Probe {
    opened: Mutex<Vec<EncoderConfig>>,
    stuck: bool,
    before: Option<i64>,
}

impl CodecBackend for Probe {
    fn encoder(&self, config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError> {
        self.opened.lock().unwrap().push(*config);
        Ok(Box::new(vp8::Vp8Encoder::open(config)?))
    }

    fn decoder(&self, _: VideoCodec) -> Result<Box<dyn VideoDecoder>, CodecError> {
        Ok(Box::new(Probe::default()))
    }

    fn support(&self) -> Vec<CodecSupport> {
        Vec::new()
    }
}

impl VideoDecoder for Probe {
    fn info(&self) -> noxa_client::desktop::EncoderInfo {
        Default::default()
    }

    fn decode(&mut self, data: &[u8], mut pts: i64) -> Result<Option<DecodedPicture>, CodecError> {
        let (w, h) = match data {
            b"panic" => panic!("a decoder bug"),
            b"large" => (4096, 2306),
            // Holds everything back from now on.
            b"stuck" => {
                self.stuck = true;
                return Ok(None);
            }
            _ if self.stuck => return Ok(None),
            b"slow" => {
                std::thread::sleep(Duration::from_millis(20));
                (2, 2)
            }
            // Gives the picture before this one.
            b"late" => match self.before.replace(pts) {
                Some(before) => {
                    pts = before;
                    (2, 2)
                }
                None => return Ok(None),
            },
            _ => (2, 2),
        };
        let data = vec![128; w * h * 3 / 2];
        let picture = Nv12Frame::new(w as u32, h as u32, YuvMatrix::Bt601, data);
        Ok(picture.map(|picture| DecodedPicture { picture, pts }))
    }
}

#[test]
fn a_decoder_failure_stays_in_its_stream() {
    let requests = Arc::new(AtomicU64::new(0));
    let ask = Arc::clone(&requests);
    let viewer = VideoReceiver::start(
        Arc::new(Probe::default()),
        Box::new(move || {
            ask.fetch_add(1, Ordering::Relaxed);
        }),
        Box::new(|| {}),
    )
    .unwrap();
    let send = |data: &[u8], rtp_timestamp, keyframe| {
        viewer.push(EncodedFrame {
            codec: VideoCodec::Vp8,
            rtp_timestamp,
            data: data.to_vec(),
            keyframe,
            captured: Instant::now(),
            width: 2,
            height: 2,
        });
    };
    let push = |data: &[u8], rtp_timestamp| send(data, rtp_timestamp, true);
    for (i, (bad, error)) in [("panic", "panicked"), ("large", "too large")]
        .into_iter()
        .enumerate()
    {
        let i = i as u32;
        push(bad.as_bytes(), 0);
        wait("error", || viewer.stats().errors == u64::from(i) + 1);
        assert!(viewer.stats().error.contains(error), "{:?}", viewer.stats());
        push(b"fine", i + 1);
        wait("next picture", || {
            viewer.latest().is_some_and(|p| p.rtp_timestamp == i + 1)
        });
    }
    // The second one came sooner than keyframes may be asked for again.
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    // One frame may not fill the memory, keyframe or not.
    push(&vec![0; (8 << 20) + 1], 9);
    let stats = viewer.stats();
    assert_eq!((stats.dropped, stats.decoded), (1, 2));
    // A decoder that keeps pictures back without an error is replaced: at the
    // next keyframe, or by an error when none comes.
    push(b"fine", 10);
    send(b"stuck", 11, false);
    for i in 0..4 {
        send(b"fine", 12 + i, false);
    }
    std::thread::sleep(Duration::from_millis(1200));
    push(b"fine", 20);
    wait("picture of a new decoder", || {
        viewer.latest().is_some_and(|p| p.rtp_timestamp == 20)
    });
    assert_eq!(viewer.stats().errors, 2);
    send(b"stuck", 21, false);
    let mut next = 22;
    wait("silence is an error", || {
        send(b"fine", next, false);
        next += 1;
        std::thread::sleep(Duration::from_millis(20));
        viewer.stats().errors == 3
    });
    // One that is a frame late is left alone, also when all are keyframes.
    let mut next = 1000;
    wait("pictures of a late decoder", || {
        push(b"late", next);
        next += 1;
        std::thread::sleep(Duration::from_millis(20));
        viewer.latest().is_some_and(|p| p.rtp_timestamp > 1010)
    });
}

/// Hangs in the first frame until the test lets go.
struct Hangs(Arc<AtomicBool>, Arc<Mutex<()>>);

impl VideoDecoder for Hangs {
    fn decode(&mut self, _: &[u8], _: i64) -> Result<Option<DecodedPicture>, CodecError> {
        self.0.store(true, Ordering::Relaxed);
        drop(self.1.lock());
        Ok(None)
    }
    fn info(&self) -> noxa_client::desktop::EncoderInfo {
        Default::default()
    }
}

impl CodecBackend for Hangs {
    fn support(&self) -> Vec<CodecSupport> {
        Vec::new()
    }
    fn encoder(&self, _: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError> {
        unreachable!()
    }
    fn decoder(&self, _: VideoCodec) -> Result<Box<dyn VideoDecoder>, CodecError> {
        Ok(Box::new(Hangs(Arc::clone(&self.0), Arc::clone(&self.1))))
    }
}

#[test]
fn nobody_waits_for_a_decoder_that_hangs() {
    let (busy, gate) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(())));
    let held = gate.lock().unwrap();
    let codecs = Arc::new(Hangs(Arc::clone(&busy), Arc::clone(&gate)));
    let viewer = VideoReceiver::start(codecs.clone(), Box::new(|| {}), Box::new(|| {})).unwrap();
    viewer.push(EncodedFrame {
        codec: VideoCodec::Vp8,
        rtp_timestamp: 0,
        data: vec![0],
        keyframe: true,
        captured: Instant::now(),
        width: 2,
        height: 2,
    });
    wait("the decoder hangs", || busy.load(Ordering::Relaxed));
    let start = Instant::now();
    drop(viewer);
    assert!(start.elapsed() < Duration::from_secs(1));
    drop(held);
    wait("its thread ends", || Arc::strong_count(&codecs) == 1);
}

#[test]
fn a_slow_decoder_still_shows_pictures() {
    let viewer =
        VideoReceiver::start(Arc::new(Probe::default()), Box::new(|| {}), Box::new(|| {})).unwrap();
    for i in 0..25 {
        viewer.push(EncodedFrame {
            codec: VideoCodec::Vp8,
            rtp_timestamp: i,
            data: b"slow".to_vec(),
            keyframe: i == 0,
            captured: Instant::now(),
            width: 2,
            height: 2,
        });
    }
    wait("last picture", || {
        viewer.latest().is_some_and(|p| p.rtp_timestamp == 24)
    });
    // 500 ms of decoding with a newer frame waiting all the time.
    assert!(viewer.latest().unwrap().seq >= 4, "{:?}", viewer.stats());
}

#[test]
fn a_camera_gets_a_border_only_within_the_server_limits() {
    // Both limits make a 128x72 picture; the encoder wants 146 pixels.
    for (max_width, width) in [(128, 128), (160, 146)] {
        let limits = MediaLimits {
            video_max_width: max_width,
            video_max_height: 72,
            ..MediaLimits::default()
        };
        let mut settings = CameraSettings::from_settings(&Settings::default(), limits);
        settings.effect = CameraEffect::None;
        assert_eq!((settings.format.width, settings.format.height), (128, 72));
        let probe = Arc::new(Probe::default());
        let cameras = TestCamera {
            size: (640, 480),
            start: Instant::now(),
            unplugged: Arc::default(),
        };
        let _session = start_camera(
            Arc::new(cameras),
            probe.clone(),
            settings,
            Some(VideoCodec::H264),
            500_000,
            Box::new(|_| {}),
        )
        .unwrap();
        let config = probe.opened.lock().unwrap()[0];
        assert_eq!((config.width, config.height), (width, 72));
    }
}

#[test]
fn the_encoder_gets_the_real_rate_and_a_size_within_the_limits() {
    // 100x120 source: H.264 needs a border, VP8 does not, and a limit wins.
    for (codec, max_width, width) in [
        (VideoCodec::H264, 0, 146),
        (VideoCodec::H264, 100, 100),
        (VideoCodec::Vp8, 0, 100),
    ] {
        let probe = Arc::new(Probe::default());
        let scene = scene(100);
        let source = Fake {
            scene: Arc::clone(&scene),
            seen: 0,
        };
        let session = EncodeSession::start(
            PipelineConfig {
                codec: Some(codec),
                fps: 15,
                max_width,
                ..PipelineConfig::default()
            },
            probe.clone(),
            move || Ok(Box::new(source) as Box<dyn PictureSource>),
            Box::new(|_| {}),
        )
        .unwrap();
        let config = probe.opened.lock().unwrap()[0];
        assert_eq!((config.width, config.height, config.fps), (width, 120, 15));
        let picture = session.preview(0, 0).unwrap();
        assert_eq!((picture.width, picture.height), (width, 120));
        let (edge, middle) = (
            picture.rgba[0],
            picture.rgba[(60 * width as usize + 50) * 4],
        );
        assert_eq!(
            (edge < 5, middle > 80),
            (width == 146, true),
            "{edge} {middle}"
        );
    }
}
