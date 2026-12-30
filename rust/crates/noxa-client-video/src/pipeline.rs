//! Capture, convert, encode: the loop behind every share and camera
//! (`Session` in `client/internal/nativecapture/pipeline_windows.go`).
//!
//! One thread owns the picture source and the encoder. It paces capture to the
//! frame rate, encodes only the newest picture, repeats the last one while the
//! source is static (once a second, and at once for a keyframe request) and
//! reopens the encoder when the size or the bitrate changes.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use noxa_client::desktop::{
    CaptureError, CaptureStats, EncoderInfo, Flight, NativeCaptureSession, OverlayImage, PixelRect,
    Region, Scene, SizeHold, crop_rect, output_size, slice_count, take_flight,
};
use tracing::{info, warn};

use crate::convert::{mirror, nv12_to_rgba_fit};
use crate::types::{
    CodecBackend, CodecError, EncodedFrame, EncoderConfig, Nv12Frame, RtpClock, VideoCodec,
    VideoEncoder, YuvMatrix,
};

/// A static source is sent again this often.
const REPEAT: Duration = Duration::from_secs(1);
/// A repeat for a keyframe request waits this long after the last picture.
const KEYFRAME_REPEAT: Duration = Duration::from_millis(100);
/// Encoders without dynamic rates are reopened at most this often.
const REOPEN: Duration = Duration::from_secs(3);

pub type FrameSink = Box<dyn Fn(EncodedFrame) + Send + Sync>;

/// Delivers pictures on the pipeline thread.
pub trait PictureSource {
    /// Takes the newest picture, if there is one since the last call, and
    /// returns its size.
    fn poll(&mut self) -> Result<Option<(i32, i32)>, CaptureError>;
    /// Renders the part `crop` of the picture taken last, scaled to `out`.
    fn render(
        &mut self,
        crop: PixelRect,
        out: (i32, i32),
        matrix: YuvMatrix,
    ) -> Result<Nv12Frame, CaptureError>;
    /// The captured window is minimized: it delivers no pictures.
    fn minimized(&self) -> bool {
        false
    }
    /// Why a Studio camera shows no picture, or "".
    fn camera_error(&self) -> String {
        String::new()
    }
}

#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// `None` captures for [`EncodeSession::preview`] only.
    pub codec: Option<VideoCodec>,
    /// Largest output size; 0 is no limit.
    pub max_width: i32,
    pub max_height: i32,
    pub fps: i32,
    pub bitrate: i64,
    pub region: Option<Region>,
    pub mirror_preview: bool,
    /// How long the first picture may take.
    pub first_picture: Duration,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            codec: Some(VideoCodec::H264),
            max_width: 0,
            max_height: 0,
            fps: 30,
            bitrate: 2_500_000,
            region: None,
            mirror_preview: false,
            first_picture: Duration::from_secs(3),
        }
    }
}

struct Shared {
    stop: AtomicBool,
    keyframe: AtomicBool,
    paused: AtomicBool,
    fps: AtomicI32,
    bitrate: AtomicI64,
    resize: Mutex<Option<(i32, i32)>>,
    stats: Mutex<CaptureStats>,
    info: Mutex<EncoderInfo>,
    failure: Mutex<Option<CaptureError>>,
    picture: Mutex<Option<Arc<Nv12Frame>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A running pipeline; dropping it stops it.
pub struct EncodeSession {
    shared: Arc<Shared>,
    mirror_preview: bool,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl EncodeSession {
    /// Opens the source with `open` on a new thread and an encoder of
    /// `codecs`, and waits until the first picture is there. `on_frame` runs on
    /// the pipeline thread and must not block for long.
    pub fn start<F>(
        config: PipelineConfig,
        codecs: Arc<dyn CodecBackend>,
        open: F,
        on_frame: FrameSink,
    ) -> Result<Self, CaptureError>
    where
        F: FnOnce() -> Result<Box<dyn PictureSource>, CaptureError> + Send + 'static,
    {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            keyframe: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            fps: AtomicI32::new(config.fps.clamp(1, 60)),
            bitrate: AtomicI64::new(config.bitrate),
            resize: Mutex::new(None),
            stats: Mutex::default(),
            info: Mutex::default(),
            failure: Mutex::default(),
            picture: Mutex::default(),
        });
        let (ready, started) = mpsc::channel();
        let mirror_preview = config.mirror_preview;
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("noxa-video-encode".to_owned())
            .spawn(move || {
                let shared = thread_shared;
                let mut pipeline = match open()
                    .and_then(|source| Pipeline::open(&shared, config, codecs, source, on_frame))
                {
                    Ok(pipeline) => pipeline,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                let _ = ready.send(Ok(()));
                if let Err(e) = pipeline.run() {
                    warn!(error = %e, "video capture ended");
                    *lock(&shared.failure) = Some(e);
                }
            })
            .map_err(|e| CaptureError::Backend(format!("start video thread: {e}")))?;
        let session = Self {
            shared,
            mirror_preview,
            thread: Mutex::new(Some(thread)),
        };
        match started.recv() {
            Ok(Ok(())) => Ok(session),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(CaptureError::Backend("video thread died".to_owned())),
        }
    }
}

impl NativeCaptureSession for EncodeSession {
    fn request_keyframe(&self) {
        self.shared.keyframe.store(true, Ordering::Relaxed);
    }

    fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Relaxed);
        self.request_keyframe();
    }

    fn set_fps(&self, fps: i32) {
        self.shared.fps.store(fps.clamp(1, 60), Ordering::Relaxed);
    }

    fn set_bitrate(&self, bitrate: i64) {
        self.shared.bitrate.store(bitrate, Ordering::Relaxed);
    }

    fn set_max_size(&self, max_w: i32, max_h: i32) {
        *lock(&self.shared.resize) = Some((max_w, max_h));
    }

    /// Only Studio sources have scenes; their owner feeds them directly.
    fn set_scene(&self, _scene: Scene, _overlays: Vec<OverlayImage>) {}

    fn info(&self) -> EncoderInfo {
        lock(&self.shared.info).clone()
    }

    fn stats(&self) -> CaptureStats {
        lock(&self.shared.stats).clone()
    }

    fn take_failure(&self) -> Option<CaptureError> {
        lock(&self.shared.failure).take()
    }

    fn preview(&self, max_w: i32, max_h: i32) -> Option<OverlayImage> {
        let picture = lock(&self.shared.picture).clone()?;
        let (width, height, mut rgba) =
            nv12_to_rgba_fit(&picture, max_w.max(0) as u32, max_h.max(0) as u32);
        if self.mirror_preview {
            mirror(&mut rgba, width as usize);
        }
        Some(OverlayImage {
            width,
            height,
            rgba,
        })
    }

    fn close(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        let thread = lock(&self.thread).take();
        // A sink may close its own session: that thread cannot join itself.
        if let Some(thread) = thread
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

impl Drop for EncodeSession {
    fn drop(&mut self) {
        self.close();
    }
}

struct Pipeline<'a> {
    // The encoder goes first when this is dropped: it may use the source's thread state.
    encoder: Option<Box<dyn VideoEncoder>>,
    source: Box<dyn PictureSource>,
    shared: &'a Shared,
    config: PipelineConfig,
    codecs: Arc<dyn CodecBackend>,
    on_frame: FrameSink,
    clock: RtpClock,
    start: Instant,
    /// Size of the cropped source the encoder was opened for; (0, 0) forces a rebuild.
    src: (i32, i32),
    /// Size of the source picture taken last.
    taken: (i32, i32),
    out: (i32, i32),
    hold: SizeHold,
    opened_at: Instant,
    rates: (i64, i32),
    /// The newest picture waits for the encoder.
    pending: bool,
    captured: Instant,
    last_submit: Option<Instant>,
    last_pts: i64,
    in_flight: Vec<Flight>,
    slices_checked: bool,
}

impl<'a> Pipeline<'a> {
    fn open(
        shared: &'a Shared,
        config: PipelineConfig,
        codecs: Arc<dyn CodecBackend>,
        source: Box<dyn PictureSource>,
        on_frame: FrameSink,
    ) -> Result<Self, CaptureError> {
        let now = Instant::now();
        let deadline = now + config.first_picture;
        let mut p = Self {
            encoder: None,
            source,
            shared,
            config,
            codecs,
            on_frame,
            clock: RtpClock::new(now),
            start: now,
            src: (0, 0),
            taken: (0, 0),
            out: (0, 0),
            hold: SizeHold::new(),
            opened_at: now,
            rates: (0, 0),
            pending: false,
            captured: now,
            last_submit: None,
            last_pts: 0,
            in_flight: Vec::new(),
            slices_checked: false,
        };
        loop {
            if let Some(size) = p.source.poll()? {
                p.taken = size;
                p.take_picture()?;
                return Ok(p);
            }
            if Instant::now() > deadline {
                // A minimized window delivers no pictures at all.
                return Err(CaptureError::Backend(
                    "capture produced no frames".to_owned(),
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Sizes the pipeline for the picture taken last and renders it.
    fn take_picture(&mut self) -> Result<(), CaptureError> {
        let (w, h) = self.taken;
        let crop = crop_rect(w, h, self.config.region.as_ref());
        if let Some((max_w, max_h)) = lock(&self.shared.resize).take() {
            (self.config.max_width, self.config.max_height) = (max_w, max_h);
            self.src = (0, 0);
        }
        // A forced rebuild is immediate; a resize waits until the size settles,
        // and meanwhile the picture is scaled to the current output size.
        let now = Instant::now();
        let forced = self.src == (0, 0);
        if forced
            || self
                .hold
                .should_rebuild(self.src.0, self.src.1, crop.w, crop.h, now)
        {
            let out = output_size(
                crop.w,
                crop.h,
                self.config.max_width,
                self.config.max_height,
            );
            if out == (0, 0) {
                return Err(CaptureError::Backend(
                    "captured picture is empty".to_owned(),
                ));
            }
            self.hold = SizeHold::new();
            self.out = encodable(out);
            self.src = (crop.w, crop.h);
            self.open_encoder()?;
            let mut stats = lock(&self.shared.stats);
            (stats.width, stats.height) = self.out;
        }
        let matrix = self
            .encoder
            .as_ref()
            .map_or(YuvMatrix::Bt709, |e| e.matrix());
        let picture = self.source.render(crop, self.out, matrix)?;
        *lock(&self.shared.picture) = Some(Arc::new(picture));
        self.captured = now;
        self.pending = true;
        lock(&self.shared.stats).converted += 1;
        Ok(())
    }

    fn open_encoder(&mut self) -> Result<(), CaptureError> {
        self.encoder = None; // the old one first: hardware sessions are few
        let Some(codec) = self.config.codec else {
            return Ok(());
        };
        let fps = self.shared.fps.load(Ordering::Relaxed);
        let bitrate = self.shared.bitrate.load(Ordering::Relaxed);
        let encoder = self
            .codecs
            .encoder(&EncoderConfig {
                codec,
                width: self.out.0 as u32,
                height: self.out.1 as u32,
                fps: fps.max(30) as u32,
                bitrate: bitrate.clamp(1, i64::from(u32::MAX)) as u32,
            })
            .map_err(codec_failure)?;
        let info = encoder.info();
        if *lock(&self.shared.info) != info {
            info!(encoder = %info.name, vendor = %info.vendor, hardware = info.hardware,
                width = self.out.0, height = self.out.1, bitrate, "video encoder");
        }
        *lock(&self.shared.info) = info;
        self.encoder = Some(encoder);
        self.opened_at = Instant::now();
        self.rates = (bitrate, fps);
        self.in_flight.clear();
        self.slices_checked = false;
        self.shared.keyframe.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn run(&mut self) -> Result<(), CaptureError> {
        let mut next_capture = Instant::now();
        while !self.shared.stop.load(Ordering::Relaxed) {
            self.collect()?;
            let now = Instant::now();
            if now >= next_capture {
                let fps = self.shared.fps.load(Ordering::Relaxed);
                let interval = Duration::from_secs(1) / fps as u32;
                next_capture += interval;
                if now > next_capture + interval {
                    next_capture = now + interval;
                }
                self.capture(now)?;
                self.apply_rates(now);
            }
            self.submit()?;
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    fn capture(&mut self, now: Instant) -> Result<(), CaptureError> {
        let got = self.source.poll()?;
        let resized = lock(&self.shared.resize).is_some();
        if let Some(size) = got {
            self.taken = size;
        }
        // Without a new picture the last one is rendered again when the size
        // changed: a window can stop painting right after a resize.
        let crop = crop_rect(self.taken.0, self.taken.1, self.config.region.as_ref());
        if got.is_some() || resized || (crop.w, crop.h) != self.src {
            self.take_picture()?;
        }
        {
            let mut stats = lock(&self.shared.stats);
            stats.captured += u64::from(got.is_some());
            stats.minimized = self.source.minimized();
            stats.camera_error = self.source.camera_error();
        }
        if self.shared.paused.load(Ordering::Relaxed) {
            self.pending = false;
            return Ok(());
        }
        let since = self
            .last_submit
            .map_or(Duration::MAX, |at| now.saturating_duration_since(at));
        let wanted = self.shared.keyframe.load(Ordering::Relaxed);
        if !self.pending && (since >= REPEAT || wanted && since >= KEYFRAME_REPEAT) {
            self.pending = true;
            self.captured = now;
        }
        Ok(())
    }

    fn apply_rates(&mut self, now: Instant) {
        let rates = (
            self.shared.bitrate.load(Ordering::Relaxed),
            self.shared.fps.load(Ordering::Relaxed),
        );
        let Some(encoder) = self.encoder.as_mut() else {
            return;
        };
        if rates == self.rates || rates.0 <= 0 {
            return;
        }
        let bitrate = rates.0.min(i64::from(u32::MAX)) as u32;
        if encoder.set_rates(bitrate, rates.1 as u32) {
            self.rates = rates;
            return;
        }
        // Not every hardware encoder honours new rates (Quick Sync doubled its
        // output), so only a change of more than a quarter reopens it.
        if now.saturating_duration_since(self.opened_at) >= REOPEN
            && (rates.0 - self.rates.0).abs() * 4 > self.rates.0
        {
            self.src = (0, 0);
        }
    }

    fn submit(&mut self) -> Result<(), CaptureError> {
        let Some(encoder) = self.encoder.as_mut() else {
            return Ok(());
        };
        if !self.pending
            || self.shared.paused.load(Ordering::Relaxed)
            || !encoder.ready().map_err(codec_failure)?
        {
            return Ok(());
        }
        let Some(picture) = lock(&self.shared.picture).clone() else {
            return Ok(());
        };
        let now = Instant::now();
        let ticks = (now.saturating_duration_since(self.start).as_nanos() / 100) as i64;
        // Strictly increasing: outputs are matched to pictures by this time.
        let pts = ticks.max(self.last_pts + 1);
        let fps = self.shared.fps.load(Ordering::Relaxed);
        let keyframe = self.shared.keyframe.swap(false, Ordering::Relaxed);
        encoder
            .submit(&picture, pts, 10_000_000 / i64::from(fps), keyframe)
            .map_err(codec_failure)?;
        self.last_pts = pts;
        self.pending = false;
        self.last_submit = Some(now);
        self.in_flight.push(Flight {
            at: self.captured,
            slot: 0,
            ts: pts,
        });
        lock(&self.shared.stats).submitted += 1;
        self.collect()
    }

    fn collect(&mut self) -> Result<(), CaptureError> {
        while let Some(encoder) = self.encoder.as_mut() {
            let Some(unit) = encoder.poll().map_err(codec_failure)? else {
                break;
            };
            let codec = self.config.codec.unwrap_or(VideoCodec::H264);
            let (rest, at) = take_flight(
                &self.in_flight,
                unit.pts.unwrap_or_default(),
                unit.pts.is_some(),
            );
            self.in_flight = rest;
            let captured = at.unwrap_or_else(Instant::now);
            if unit.keyframe && codec == VideoCodec::H264 && !self.slices_checked {
                self.slices_checked = true;
                let slices = slice_count(&unit.data);
                if slices > 1 && encoder.reject_multi_slice() {
                    warn!(
                        slices,
                        "video encoder writes multi-slice keyframes; opening the next"
                    );
                    self.open_encoder()?;
                    self.pending = true;
                    return Ok(());
                }
            }
            {
                let mut stats = lock(&self.shared.stats);
                stats.encoded += 1;
                stats.keyframes += u64::from(unit.keyframe);
                stats.encode_time += captured.elapsed();
            }
            (self.on_frame)(EncodedFrame {
                codec,
                rtp_timestamp: self.clock.timestamp(captured),
                data: unit.data,
                keyframe: unit.keyframe,
                captured,
                width: self.out.0 as u32,
                height: self.out.1 as u32,
            });
        }
        Ok(())
    }
}

/// Enlarges tiny pictures, such as a window that is dragged small or fades out
/// while it closes: encoders refuse them (Windows' own one and hardware ones).
fn encodable((w, h): (i32, i32)) -> (i32, i32) {
    const MIN: (i32, i32) = (146, 50); // NVENC's limit is the highest known: 145x49
    if w >= MIN.0 && h >= MIN.1 {
        return (w, h);
    }
    let scale = (f64::from(MIN.0) / f64::from(w)).max(f64::from(MIN.1) / f64::from(h));
    // shortcut: beyond 1280 a very thin picture is stretched, letterbox if anyone shares one.
    let side = |v: i32, min: i32| {
        let scaled = (f64::from(v) * scale).round() as i32;
        (scaled & !1).clamp(min, v.max(1280))
    };
    (side(w, MIN.0), side(h, MIN.1))
}

fn codec_failure(e: CodecError) -> CaptureError {
    CaptureError::Backend(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::encodable;

    #[test]
    fn tiny_pictures_are_enlarged_for_the_encoder() {
        assert_eq!(encodable((1920, 1080)), (1920, 1080));
        assert_eq!(encodable((160, 60)), (160, 60));
        assert_eq!(encodable((73, 60)), (146, 120));
        assert_eq!(encodable((14, 2)), (350, 50));
        assert_eq!(encodable((1920, 2)), (1920, 50));
        assert_eq!(encodable((2, 1080)), (146, 1280));
    }
}
