//! Runs on the real codecs, renderer, screen and audio of this computer. A
//! computer without a desktop session (some CI runners) skips the capture tests.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use noxa_client::desktop::{
    AUDIO_CHANNELS, AUDIO_FRAME, LAYER_CAMERA, LAYER_DISPLAY, LAYER_OVERLAY, Layer, PixelRect,
    Region, Source, Transition, slice_count,
};
use noxa_client_video::convert::{bgra_to_nv12, nv12_to_rgba};
use noxa_client_video::*;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::{
    CreateSolidBrush, DeleteObject, GetDC, PATCOPY, PatBlt, ReleaseDC, SelectObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SW_MINIMIZE,
    SW_RESTORE, SWP_NOACTIVATE, SWP_NOMOVE, SetWindowPos, ShowWindow, WS_EX_TOPMOST, WS_POPUP,
    WS_VISIBLE,
};

use super::*;

#[path = "../../../noxa-client-video/tests/damage/mod.rs"]
mod damage;

#[track_caller]
fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn near(rgba: &[u8], width: usize, (x, y): (usize, usize), rgb: [u8; 3]) -> bool {
    let at = (y * width + x) * 4;
    rgba[at..at + 3]
        .iter()
        .zip(rgb)
        .all(|(a, b)| a.abs_diff(b) <= 14)
}

/// A grey picture with a red square that moves with `step`.
fn moving(w: usize, h: usize, step: usize, matrix: YuvMatrix) -> Nv12Frame {
    let mut bgra = [90, 90, 90, 255].repeat(w * h);
    for y in 40..104 {
        for x in 0..64 {
            let at = (y * w + (step * 8 + x) % w) * 4;
            bgra[at..at + 3].copy_from_slice(&[20, 20, 220]);
        }
    }
    bgra_to_nv12(&bgra, w, h, matrix).unwrap()
}

/// Encodes and decodes 40 pictures; returns the encoder's info.
fn round_trip(codec: VideoCodec, (w, h): (usize, usize)) -> EncoderInfo {
    let backend = MfCodecBackend;
    let mut encoder = backend
        .encoder(&EncoderConfig {
            codec,
            width: w as u32,
            height: h as u32,
            fps: 30,
            bitrate: 2_000_000,
        })
        .unwrap();
    let mut decoder = backend.decoder(codec).unwrap();
    let (mut units, mut shown) = (0, 0);
    let mut keyframes = Vec::new();
    for i in 0..40 {
        wait("encoder input", || encoder.ready().unwrap());
        let picture = moving(w, h, i, encoder.matrix());
        let pts = i as i64 * 333_333;
        encoder.submit(&picture, pts, 333_333, i == 20).unwrap();
        let mut unit = None;
        wait("encoder output", || {
            unit = encoder.poll().unwrap();
            unit.is_some()
        });
        let unit = unit.unwrap();
        units += 1;
        assert_eq!(unit.pts, Some(pts), "output {i} is late");
        if unit.keyframe {
            keyframes.push(i);
            if codec == VideoCodec::H264 {
                assert_eq!(slice_count(&unit.data), 1);
                let kinds: Vec<u8> = noxa_client::desktop::split_annex_b(&unit.data)
                    .iter()
                    .map(|nal| nal[0] & 31)
                    .collect();
                assert!(kinds.contains(&7) && kinds.contains(&8), "{kinds:?}");
            }
        }
        if let Some(out) = decoder.decode(&unit.data, i as i64).unwrap() {
            shown += 1;
            assert_eq!(
                (out.picture.width, out.picture.height),
                (w as u32, h as u32)
            );
            assert_eq!(out.pts, i as i64);
            let rgba = nv12_to_rgba(&out.picture);
            let red = ((i * 8 + 32) % w, 72);
            assert!(near(&rgba, w, red, [220, 20, 20]), "picture {i}");
            assert!(near(&rgba, w, (w / 2, h - 8), [90, 90, 90]), "picture {i}");
        }
    }
    assert_eq!((units, shown), (40, 40), "a codec holds pictures back");
    assert_eq!(keyframes, [0, 20], "keyframes come on demand only");
    encoder.info()
}

#[test]
fn h264_round_trip() {
    let info = round_trip(VideoCodec::H264, (640, 360));
    println!("H.264 encoder: {info:?}");
    // 1080 is no multiple of 16: the decoder's extra rows must be cut off.
    round_trip(VideoCodec::H264, (1920, 1080));
}

#[test]
fn vp8_round_trip() {
    round_trip(VideoCodec::Vp8, (640, 360));
}

#[test]
fn h265_round_trip_where_windows_has_an_encoder() {
    let support = MfCodecBackend.support();
    println!("codec support: {support:?}");
    let has = |s: &CodecSupport| s.encode > Support::None && s.decode > Support::None;
    if support
        .iter()
        .any(|s| s.codec == VideoCodec::H265 && has(s))
    {
        round_trip(VideoCodec::H265, (640, 360));
    } else {
        println!("SKIPPED: no H.265 encoder and decoder here");
    }
}

/// The most memory this process has used so far.
#[allow(unsafe_code)]
fn peak_memory() -> usize {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let size = size_of_val(&counters) as u32;
    // SAFETY: a valid place of the given size.
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) }.unwrap();
    counters.PeakPagefileUsage
}

#[test]
fn damaged_streams_never_stop_a_viewer() {
    let support = MfCodecBackend.support();
    for codec in support
        .iter()
        .filter(|s| s.encode.min(s.decode) > Support::None)
    {
        damage::attack(Arc::new(MfCodecBackend), codec.codec, 48);
        println!("peak memory: {} MB", peak_memory() >> 20);
    }
    // Other tests run at the same time; a claimed 16384x16384 alone needs more.
    assert!(peak_memory() < 2 << 30);
}

#[test]
fn an_idle_encoder_is_not_asked_for_output() {
    let config = EncoderConfig {
        codec: VideoCodec::H264,
        width: 640,
        height: 360,
        fps: 15,
        bitrate: 1_000_000,
    };
    let mut encoder = MfCodecBackend.encoder(&config).unwrap();
    wait("encoder input", || encoder.ready().unwrap());
    let picture = moving(640, 360, 0, encoder.matrix());
    encoder.submit(&picture, 0, 333_333, true).unwrap();
    wait("encoder output", || encoder.poll().unwrap().is_some());
    assert!(encoder.poll().unwrap().is_none());
    let before = mf::SAMPLES.get();
    for _ in 0..100 {
        assert!(encoder.poll().unwrap().is_none());
    }
    assert_eq!(mf::SAMPLES.get(), before, "a buffer for every question");
}

#[test]
fn a_dead_capture_is_an_error_not_a_still_picture() {
    let Some(_screen) = can_capture() else {
        return;
    };
    let window = TestWindow::open(200, 200).expect("test window");
    let source = Source {
        window: window.hwnd,
        ..Source::default()
    };
    let gpu = gpu::Gpu::new(Default::default()).unwrap();
    let mut capturer = screen::Capturer::open(&gpu, &source).unwrap();
    let mut picture = None;
    wait("picture", || capturer.latest(&gpu, &mut picture).unwrap());
    capturer.end();
    let result = capturer.latest(&gpu, &mut picture);
    assert!(
        matches!(result, Err(CaptureError::Backend(_))),
        "{result:?}"
    );
}

#[test]
fn the_renderer_converts_like_the_processor() {
    let (w, h) = (64usize, 32usize);
    // 2x2 blocks, so that both sides see the same chroma samples.
    let pixel = |x: usize, y: usize| {
        let (x, y) = (x / 2 * 2, y / 2 * 2);
        [(x * 4) as u8, (y * 8) as u8, 255 - (x * 4) as u8, 255]
    };
    let bgra: Vec<u8> = (0..h)
        .flat_map(|y| (0..w).flat_map(move |x| pixel(x, y)))
        .collect();
    let mut gpu = gpu::Gpu::new(Default::default()).unwrap();
    let format = windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    let picture = gpu.upload(&bgra, (64, 32), format).unwrap();
    let whole = PixelRect {
        x: 0,
        y: 0,
        w: 64,
        h: 32,
    };
    for matrix in [YuvMatrix::Bt709, YuvMatrix::Bt601] {
        let got = gpu.nv12(&picture, whole, (64, 32), matrix).unwrap();
        let want = bgra_to_nv12(&bgra, w, h, matrix).unwrap();
        let worst = got.data.iter().zip(&want.data).map(|(a, b)| a.abs_diff(*b));
        assert!(worst.max().unwrap() <= 2, "{matrix:?}");
    }
    let part = PixelRect {
        x: 32,
        y: 16,
        w: 32,
        h: 16,
    };
    let got = gpu.nv12(&picture, part, (16, 8), YuvMatrix::Bt709).unwrap();
    let rgba = nv12_to_rgba(&got);
    let [b, g, r, _] = pixel(32, 16);
    assert!(rgba[0].abs_diff(r) < 20 && rgba[1].abs_diff(g) < 20 && rgba[2].abs_diff(b) < 20);
    assert!(gpu.upload(&bgra[4..], (64, 32), format).is_err());
}

/// "blue" is a 4:3 camera in one colour; every other one is busy.
struct Cameras;
struct BlueFeed;

impl CameraBackend for Cameras {
    fn cameras(&self) -> Vec<noxa_client::desktop::Camera> {
        Vec::new()
    }

    fn open(&self, id: &str, _: CameraFormat) -> Result<Box<dyn CameraFeed>, CaptureError> {
        match id {
            "blue" => Ok(Box::new(BlueFeed)),
            _ => Err(CaptureError::CameraBusy),
        }
    }
}

impl CameraFeed for BlueFeed {
    fn latest(&self, seq: u64) -> Result<Option<CameraPicture>, CaptureError> {
        Ok((seq == 0).then(|| CameraPicture {
            seq: 1,
            width: 64,
            height: 48,
            bgra: Arc::new([200, 0, 0, 255].repeat(64 * 48)),
        }))
    }
}

fn camera_layer(id: &str, x: f64) -> Layer {
    Layer {
        kind: LAYER_CAMERA.to_owned(),
        camera: id.to_owned(),
        x,
        w: 0.5,
        h: 1.0,
        ..Layer::default()
    }
}

#[test]
fn a_studio_shows_cameras_overlays_and_fades() {
    let inbox = Arc::new(Inbox::default());
    let mut studio = Studio::open((320, 180), Arc::clone(&inbox), Arc::new(Cameras)).unwrap();
    let mut render = || {
        assert_eq!(studio.poll().unwrap(), Some((320, 180)));
        let whole = PixelRect {
            x: 0,
            y: 0,
            w: 320,
            h: 180,
        };
        let frame = studio.render(whole, (320, 180), YuvMatrix::Bt709).unwrap();
        (nv12_to_rgba(&frame), studio.camera_error())
    };
    let overlay = Layer {
        kind: LAYER_OVERLAY.to_owned(),
        w: 1.0,
        h: 1.0,
        ..Layer::default()
    };
    // The overlay's top half is half transparent white, the rest is clear.
    let mut rgba = [255, 255, 255, 128].repeat(320 * 90);
    rgba.extend([0; 4].repeat(320 * 90));
    let image = OverlayImage {
        width: 320,
        height: 180,
        rgba,
    };
    let scene = Scene {
        take: 1,
        layers: vec![
            camera_layer("blue", 0.0),
            camera_layer("other", 0.5),
            overlay,
        ],
        ..Scene::default()
    };
    inbox.put(clamp_scene(&scene, 1), vec![image]);
    let (picture, error) = render();
    assert_eq!(error, CaptureError::CameraBusy.to_string());
    assert!(near(&picture, 320, (80, 140), [0, 0, 200]));
    assert!(near(&picture, 320, (80, 40), [128, 128, 228]));
    assert!(near(&picture, 320, (240, 140), [0x11, 0x16, 0x1c]));
    // A fade to a scene without sources: first the old picture, at last black.
    let next = Scene {
        take: 2,
        transition: Transition {
            kind: "fade".to_owned(),
            ms: 400,
        },
        ..Scene::default()
    };
    inbox.put(next, Vec::new());
    let begin = Instant::now();
    let blue = |p: &[u8]| p[(140 * 320 + 80) * 4 + 2];
    let first = blue(&render().0);
    std::thread::sleep(Duration::from_millis(200));
    let middle = blue(&render().0);
    let elapsed = begin.elapsed();
    if elapsed < Duration::from_millis(350) {
        assert!(
            first > middle && middle > 10,
            "{first} {middle} {elapsed:?}"
        );
    }
    std::thread::sleep(Duration::from_millis(400));
    assert!(near(&render().0, 320, (80, 140), [0, 0, 0]));
}

/// A borderless window that fills itself with `color` (0x00BBGGRR) all the time.
struct TestWindow {
    hwnd: u64,
    color: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestWindow {
    #[allow(unsafe_code)]
    fn open(w: i32, h: i32) -> Option<Self> {
        let color = Arc::new(AtomicU32::new(0x0000_00FF));
        let stop = Arc::new(AtomicBool::new(false));
        let (ready, opened) = mpsc::channel();
        let state = (Arc::clone(&color), Arc::clone(&stop));
        // SAFETY: the window lives on this thread, which also pumps its
        // messages and destroys it; all GDI objects are released.
        let thread = std::thread::spawn(move || unsafe {
            let name = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
            let null = std::ptr::null_mut();
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST,
                name("STATIC").as_ptr(),
                name("noXa capture test").as_ptr(),
                WS_POPUP | WS_VISIBLE,
                60,
                60,
                w,
                h,
                null,
                null,
                null,
                std::ptr::null(),
            );
            ready.send(hwnd as usize as u64).unwrap();
            while !hwnd.is_null() && !state.1.load(Ordering::Relaxed) {
                let mut message: MSG = std::mem::zeroed();
                while PeekMessageW(&mut message, null, 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&message);
                }
                let dc = GetDC(hwnd);
                let brush = CreateSolidBrush(state.0.load(Ordering::Relaxed));
                let old = SelectObject(dc, brush);
                PatBlt(dc, 0, 0, 4096, 4096, PATCOPY);
                SelectObject(dc, old);
                DeleteObject(brush);
                ReleaseDC(hwnd, dc);
                std::thread::sleep(Duration::from_millis(8));
            }
            DestroyWindow(hwnd);
        });
        let hwnd = opened.recv().unwrap();
        let window = Self {
            hwnd,
            color,
            stop,
            thread: Some(thread),
        };
        (hwnd != 0).then_some(window)
    }

    fn handle(&self) -> HWND {
        self.hwnd as usize as HWND
    }

    fn close(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        self.close();
    }
}

/// The capture tests take turns: their windows are in the same place.
fn can_capture() -> Option<MutexGuard<'static, ()>> {
    static SCREEN: Mutex<()> = Mutex::new(());
    let monitors = crate::Win32NativeCaptureBackend.detailed_monitors();
    let ok = supported() && !monitors.is_empty();
    if !ok {
        println!("SKIPPED: no screen capture here");
    }
    ok.then(|| SCREEN.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Starts a share and watches it through the normal receiver.
fn watch(cfg: CaptureConfig) -> (Arc<dyn NativeCaptureSession>, Arc<VideoReceiver>) {
    let sender = Arc::new(OnceLock::<Weak<dyn NativeCaptureSession>>::new());
    let asked = Arc::clone(&sender);
    let viewer = VideoReceiver::start(
        Arc::new(MfCodecBackend),
        Box::new(move || {
            if let Some(session) = asked.get().and_then(Weak::upgrade) {
                session.request_keyframe();
            }
        }),
        Box::new(|| {}),
    );
    let viewer = Arc::new(viewer.unwrap());
    let (sink, clock) = (
        Arc::clone(&viewer),
        Mutex::new(RtpClock::new(Instant::now())),
    );
    let on_frame = move |frame: CapturedFrame| {
        sink.push(EncodedFrame::from_captured(
            frame,
            &mut clock.lock().unwrap(),
        ));
    };
    let session: Arc<dyn NativeCaptureSession> = start(cfg, Box::new(on_frame)).unwrap().into();
    let _ = sender.set(Arc::downgrade(&session));
    (session, viewer)
}

fn config(source: Source) -> CaptureConfig {
    CaptureConfig {
        source,
        fps: 30,
        bitrate: 3_000_000,
        ..CaptureConfig::default()
    }
}

#[test]
#[allow(unsafe_code)]
fn a_window_share_follows_the_window() {
    let Some(_screen) = can_capture() else {
        return;
    };
    let mut window = TestWindow::open(400, 300).expect("test window");
    let (session, viewer) = watch(config(Source {
        window: window.hwnd,
        ..Source::default()
    }));
    let shows = |w: u32, h: u32, rgb| {
        viewer.latest().is_some_and(|p| {
            (p.width, p.height) == (w, h) && near(&p.rgba, w as usize, (50, 50), rgb)
        })
    };
    wait("red window", || shows(400, 300, [255, 0, 0]));
    window.color.store(0x0000_FF00, Ordering::Relaxed);
    let changed = Instant::now();
    wait("green window", || {
        let green = shows(400, 300, [0, 255, 0]);
        if !green && changed.elapsed() > Duration::from_secs(14) {
            println!(
                "{:?} {:?} {:?}",
                session.take_failure(),
                session.stats(),
                viewer.stats()
            );
        }
        green
    });
    println!(
        "change seen after {:?}, {:?}",
        changed.elapsed(),
        session.info()
    );
    // SAFETY: a live window of this process.
    unsafe {
        let flags = SWP_NOMOVE | SWP_NOACTIVATE;
        SetWindowPos(window.handle(), std::ptr::null_mut(), 0, 0, 600, 200, flags);
    }
    wait("resized window", || shows(600, 200, [0, 255, 0]));
    // SAFETY: as above.
    unsafe {
        let flags = SWP_NOMOVE | SWP_NOACTIVATE;
        SetWindowPos(window.handle(), std::ptr::null_mut(), 0, 0, 20, 10, flags);
    }
    // In the middle of a black border, as encoders have a smallest size.
    wait("tiny window", || {
        viewer.latest().is_some_and(|p| {
            (p.width, p.height) == (146, 50)
                && near(&p.rgba, 146, (72, 24), [0, 255, 0])
                && near(&p.rgba, 146, (20, 24), [0, 0, 0])
        })
    });
    // SAFETY: as above.
    unsafe {
        let flags = SWP_NOMOVE | SWP_NOACTIVATE;
        SetWindowPos(window.handle(), std::ptr::null_mut(), 0, 0, 600, 200, flags);
    }
    wait("large window", || shows(600, 200, [0, 255, 0]));
    session.set_max_size(300, 300);
    wait("smaller share", || {
        viewer
            .latest()
            .is_some_and(|p| (p.width, p.height) == (300, 100))
    });
    let preview = session.preview(150, 150).unwrap();
    assert_eq!((preview.width, preview.height), (150, 50));
    // SAFETY: a live window of this process.
    unsafe { ShowWindow(window.handle(), SW_MINIMIZE) };
    wait("minimized", || session.stats().minimized);
    let sent = session.stats().encoded;
    wait("repeats while minimized", || {
        session.stats().encoded > sent + 1
    });
    // SAFETY: as above.
    unsafe { ShowWindow(window.handle(), SW_RESTORE) };
    wait("restored", || !session.stats().minimized);
    println!("{:?}", session.stats());
    window.close();
    let mut failure = None;
    wait("closed window", || {
        failure = session.take_failure();
        failure.is_some()
    });
    assert_eq!(failure, Some(CaptureError::SourceClosed));
    let again = start(
        config(Source {
            window: window.hwnd,
            ..Source::default()
        }),
        Box::new(|_| {}),
    );
    assert_eq!(again.err(), Some(CaptureError::SourceClosed));
}

#[test]
fn an_unplugged_monitor_ends_the_capture() {
    let Some(_screen) = can_capture() else {
        return;
    };
    let gpu = gpu::Gpu::new(Default::default()).unwrap();
    let mut capturer = screen::Capturer::open(&gpu, &Source::default()).unwrap();
    let mut picture = None;
    wait("picture", || capturer.latest(&gpu, &mut picture).unwrap());
    // Windows forgets the handle of a monitor that is gone.
    capturer.monitor = windows::Win32::Graphics::Gdi::HMONITOR(0x7ff1 as *mut _);
    let result = capturer.latest(&gpu, &mut picture);
    assert_eq!(result, Err(CaptureError::SourceClosed));
}

#[test]
fn the_last_of_many_quick_changes_is_shared() {
    let Some(_screen) = can_capture() else {
        return;
    };
    let window = TestWindow::open(400, 300).expect("test window");
    let (_session, viewer) = watch(CaptureConfig {
        fps: 5,
        ..config(Source {
            window: window.hwnd,
            ..Source::default()
        })
    });
    for round in 0..5 {
        for i in 0..20 {
            let color = if i % 2 == 0 { 0x0000_FF00 } else { 0x0000_00FF };
            window.color.store(color, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(17));
        }
        // Then the window stays blue (COLORREF is 0x00BBGGRR) or turns red.
        let (color, rgb) = [(0x00FF_0000, [0, 0, 255]), (0x0000_00FF, [255, 0, 0])][round % 2];
        window.color.store(color, Ordering::Relaxed);
        wait("last change", || {
            viewer
                .latest()
                .is_some_and(|p| near(&p.rgba, p.width as usize, (50, 50), rgb))
        });
    }
}

#[test]
fn a_screen_share_captures_a_region_and_a_studio_a_window() {
    let Some(_screen) = can_capture() else {
        return;
    };
    let window = TestWindow::open(400, 300).expect("test window");
    let monitors = crate::Win32NativeCaptureBackend.detailed_monitors();
    let monitor = monitors
        .iter()
        .find(|m| (m.left..m.right).contains(&60) && (m.top..m.bottom).contains(&60))
        .expect("a monitor at (60, 60)");
    let (w, h) = (f64::from(monitor.width()), f64::from(monitor.height()));
    let (session, viewer) = watch(config(Source {
        monitor: monitor.index,
        region: Some(Region {
            x: f64::from(100 - monitor.left) / w,
            y: f64::from(100 - monitor.top) / h,
            width: 200.0 / w,
            height: 100.0 / h,
        }),
        ..Source::default()
    }));
    let mut last = None;
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        last = viewer.latest();
        if last
            .as_ref()
            .is_some_and(|p| near(&p.rgba, p.width as usize, (100, 50), [255, 0, 0]))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let picture = last.expect("a picture of the screen");
    println!(
        "region {}x{}, {:?}",
        picture.width,
        picture.height,
        session.stats()
    );
    assert!(picture.width.abs_diff(200) <= 2 && picture.height.abs_diff(100) <= 2);
    assert!(near(
        &picture.rgba,
        picture.width as usize,
        (100, 50),
        [255, 0, 0]
    ));
    drop(session);

    let layer = Layer {
        kind: LAYER_DISPLAY.to_owned(),
        source: Source {
            window: window.hwnd,
            ..Source::default()
        },
        w: 0.5,
        h: 0.5,
        ..Layer::default()
    };
    let mut cfg = config(Source {
        studio: true,
        ..Source::default()
    });
    (cfg.canvas_width, cfg.canvas_height) = (640, 360);
    cfg.scene = Scene {
        take: 1,
        layers: vec![layer],
        ..Scene::default()
    };
    let (session, viewer) = watch(cfg);
    wait("window in the studio", || {
        viewer.latest().is_some_and(|p| {
            near(&p.rgba, 640, (160, 90), [255, 0, 0]) && near(&p.rgba, 640, (480, 270), [0; 3])
        })
    });
    session.set_scene(
        Scene {
            take: 2,
            ..Scene::default()
        },
        Vec::new(),
    );
    wait("empty scene", || {
        let picture = viewer.latest().unwrap();
        near(&picture.rgba, 640, (160, 90), [0; 3])
    });
}

/// How strong a 1870 Hz tone is in 48 kHz stereo samples, whatever else sounds.
fn tone_level(pcm: &[i16]) -> f64 {
    let (frames, _) = pcm.as_chunks::<AUDIO_CHANNELS>();
    frames
        .chunks(4800)
        .map(|part| {
            let (mut re, mut im) = (0.0, 0.0);
            for (i, frame) in part.iter().enumerate() {
                let phase = i as f64 * 1870.0 * std::f64::consts::TAU / 48_000.0;
                re += f64::from(frame[0]) * phase.cos();
                im += f64::from(frame[0]) * phase.sin();
            }
            f64::hypot(re, im) / 2400.0
        })
        .fold(0.0, f64::max)
}

#[test]
fn share_audio_records_this_process_or_all_others() {
    // A second of the tone at a quarter of full scale.
    let tone: Vec<u8> = (0..48_000)
        .map(|i| f64::from(i) * 1870.0 * std::f64::consts::TAU / 48_000.0)
        .flat_map(|phase| ((phase.sin() * 8000.0) as i16).to_le_bytes())
        .collect();
    ensure_mta();
    let stop = Arc::new(AtomicBool::new(false));
    let (ready, started) = mpsc::channel();
    // Both record at the same time, so both had the same chance to hear the tone.
    let record = |include: bool| {
        let (stop, ready) = (Arc::clone(&stop), ready.clone());
        let heard = Arc::new(Mutex::new((Vec::new(), Vec::new())));
        let store = Arc::clone(&heard);
        let thread = std::thread::spawn(move || {
            let mut emit = |pcm: &[i16], at: Instant| {
                assert_eq!(pcm.len(), AUDIO_FRAME * AUDIO_CHANNELS);
                let mut store = store.lock().unwrap();
                store.0.extend_from_slice(pcm);
                store.1.push(at);
            };
            let running = || ready.send(()).unwrap();
            loopback::capture(std::process::id(), include, &stop, &mut emit, running)
        });
        (heard, thread)
    };
    let (own, own_thread) = record(true);
    let (others, others_thread) = record(false);
    drop(ready);
    let mut played = Ok(());
    if started.iter().take(2).count() == 2 {
        // A busy computer may start the sound or the recording late.
        for _ in 0..10 {
            played = play(&tone);
            std::thread::sleep(Duration::from_millis(300));
            if played.is_err() || tone_level(&own.lock().unwrap().0) > 1000.0 {
                break;
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    let results = (own_thread.join().unwrap(), others_thread.join().unwrap());
    let (own, others) = (own.lock().unwrap(), others.lock().unwrap());
    let levels = (tone_level(&own.0), tone_level(&others.0));
    println!("{results:?}, tone played: {played:?}, own and others: {levels:?}");
    if results.0.is_err() || results.1.is_err() || played.is_err() {
        println!("SKIPPED: no sound device or no process loopback here");
        return;
    }
    assert!(levels.0 > 1000.0, "the tone is missing: {levels:?}");
    assert!(own.1.is_sorted(), "capture times go back");
    assert!(
        levels.1 < levels.0 / 10.0,
        "own sound is in the system share: {levels:?}"
    );
}

/// Plays 48 kHz mono samples and waits for the end.
#[allow(unsafe_code)]
fn play(pcm: &[u8]) -> Result<(), u32> {
    use windows_sys::Win32::Media::Audio::*;
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 1,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 96_000,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let mut device = std::ptr::null_mut();
    // SAFETY: `pcm` and `header` outlive the playback, which is reset before
    // the device is closed.
    unsafe {
        let opened = waveOutOpen(&mut device, WAVE_MAPPER, &format, 0, 0, CALLBACK_NULL);
        if opened != 0 {
            return Err(opened);
        }
        let mut header: WAVEHDR = std::mem::zeroed();
        header.lpData = pcm.as_ptr().cast_mut();
        header.dwBufferLength = pcm.len() as u32;
        let size = size_of::<WAVEHDR>() as u32;
        waveOutPrepareHeader(device, &mut header, size);
        let written = waveOutWrite(device, &mut header, size);
        std::thread::sleep(Duration::from_millis(1100));
        waveOutReset(device);
        waveOutUnprepareHeader(device, &mut header, size);
        waveOutClose(device);
        if written != 0 {
            return Err(written);
        }
    }
    Ok(())
}
