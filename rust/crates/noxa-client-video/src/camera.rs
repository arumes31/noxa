//! Camera settings and publishing (`client/frontend/src/camera-capture.js`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use noxa_client::Settings;
use noxa_client::desktop::{Camera, CaptureError, PixelRect};
use noxa_netproto::MediaLimits;

use crate::convert::{bgra_to_nv12, scale_pixels};
use crate::effects::{BackgroundEffect, PlainScene, cover};
use crate::pipeline::{EncodeSession, FrameSink, PictureSource, PipelineConfig};
use crate::types::{CodecBackend, Nv12Frame, VideoCodec, YuvMatrix};

/// Backgrounds are computed at most this often.
const EFFECT_FPS: i32 = 15;
/// A camera without a new picture for this long has stopped.
const STALLED: Duration = Duration::from_secs(10);

/// The wanted camera mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraFormat {
    pub width: i32,
    pub height: i32,
    pub fps: i32,
}

/// One camera picture: tightly packed, opaque BGRA.
#[derive(Debug, Clone)]
pub struct CameraPicture {
    /// Counts the pictures of the feed.
    pub seq: u64,
    pub width: i32,
    pub height: i32,
    pub bgra: Arc<Vec<u8>>,
}

/// A running camera; dropping it releases the device.
pub trait CameraFeed: Send {
    /// The newest picture if it is newer than `seq`, or why the camera ended:
    /// [`CaptureError::CameraBusy`] or [`CaptureError::Backend`] (unplugged).
    fn latest(&self, seq: u64) -> Result<Option<CameraPicture>, CaptureError>;
}

/// Finds and opens cameras.
pub trait CameraBackend: Send + Sync {
    fn cameras(&self) -> Vec<Camera>;
    /// Opens camera `id` ("" is the default one) in its mode nearest to `format`.
    fn open(&self, id: &str, format: CameraFormat) -> Result<Box<dyn CameraFeed>, CaptureError>;
}

/// For platforms without camera support.
pub struct NoCameraBackend;

impl CameraBackend for NoCameraBackend {
    fn cameras(&self) -> Vec<Camera> {
        Vec::new()
    }

    fn open(&self, _id: &str, _format: CameraFormat) -> Result<Box<dyn CameraFeed>, CaptureError> {
        Err(CaptureError::Unsupported)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CameraEffect {
    None,
    /// Standard deviation in pixels, 2 to 30.
    Blur(f32),
    Slate,
    Warm,
    Studio,
    /// The `camera_background_image` data URL.
    Picture(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CameraSettings {
    /// "" is the default camera.
    pub device_id: String,
    pub format: CameraFormat,
    /// The server's limits. A border may make the picture larger than `format`,
    /// but not larger than these.
    pub limits: MediaLimits,
    pub effect: CameraEffect,
    /// Mirrors the local preview only, never what is sent.
    pub mirror_preview: bool,
}

impl CameraSettings {
    /// 640x360 at the chosen frame rate, inside the server's limits.
    pub fn from_settings(s: &Settings, limits: MediaLimits) -> Self {
        let effect = match (
            s.camera_background.as_str(),
            s.camera_background_scene.as_str(),
        ) {
            ("blur", _) => CameraEffect::Blur((s.camera_blur_strength as f32).clamp(2.0, 30.0)),
            ("replace", "warm") => CameraEffect::Warm,
            ("replace", "studio") => CameraEffect::Studio,
            ("replace", "custom") => CameraEffect::Picture(s.camera_background_image.clone()),
            ("replace", _) => CameraEffect::Slate,
            _ => CameraEffect::None,
        };
        let (mut width, mut height) = (640, 360);
        let (max_w, max_h) = (limits.video_max_width, limits.video_max_height);
        if max_w > 0 && max_h > 0 {
            let scale = 1f64.min(max_w as f64 / 640.0).min(max_h as f64 / 360.0);
            width = ((640.0 * scale) as i32 & !1).max(2);
            height = ((360.0 * scale) as i32 & !1).max(2);
        }
        Self {
            device_id: s.camera_device_id.clone(),
            format: CameraFormat {
                width,
                height,
                fps: if s.camera_fps > 0 { s.camera_fps } else { 30 },
            },
            limits,
            effect,
            mirror_preview: s.camera_mirror_preview,
        }
    }
}

/// Opens the camera, waits for its first finished picture and encodes with
/// `codec` (`None`: preview only). The session's `take_failure` reports a camera
/// that was unplugged or taken; the caller then turns the camera off.
pub fn start_camera(
    cameras: Arc<dyn CameraBackend>,
    codecs: Arc<dyn CodecBackend>,
    settings: CameraSettings,
    codec: Option<VideoCodec>,
    bitrate: i64,
    on_frame: FrameSink,
) -> Result<EncodeSession, CaptureError> {
    let fps = match settings.effect {
        CameraEffect::None => settings.format.fps,
        _ => settings.format.fps.min(EFFECT_FPS),
    };
    let limit = |max: i64| i32::try_from(max).unwrap_or(i32::MAX);
    let config = PipelineConfig {
        codec,
        max_width: limit(settings.limits.video_max_width),
        max_height: limit(settings.limits.video_max_height),
        fps,
        bitrate,
        mirror_preview: settings.mirror_preview,
        first_picture: Duration::from_secs(10),
        ..PipelineConfig::default()
    };
    let open = move || {
        let source = CameraSource::open(&*cameras, &settings)?;
        Ok(Box::new(source) as Box<dyn PictureSource>)
    };
    EncodeSession::start(config, codecs, open, on_frame)
}

struct CameraSource {
    feed: Box<dyn CameraFeed>,
    format: CameraFormat,
    effect: Option<BackgroundEffect>,
    seq: u64,
    last: Instant,
    /// The finished picture and its size.
    bgra: Vec<u8>,
    size: (i32, i32),
}

impl CameraSource {
    fn open(cameras: &dyn CameraBackend, settings: &CameraSettings) -> Result<Self, CaptureError> {
        let effect = match &settings.effect {
            CameraEffect::None => None,
            CameraEffect::Blur(strength) => Some(BackgroundEffect::blur(*strength)),
            CameraEffect::Slate => Some(BackgroundEffect::plain(PlainScene::Slate)),
            CameraEffect::Warm => Some(BackgroundEffect::plain(PlainScene::Warm)),
            CameraEffect::Studio => Some(BackgroundEffect::plain(PlainScene::Studio)),
            CameraEffect::Picture(url) => Some(BackgroundEffect::picture(url)),
        };
        Ok(Self {
            effect: effect.transpose().map_err(CaptureError::Backend)?,
            feed: cameras.open(&settings.device_id, settings.format)?,
            format: settings.format,
            seq: 0,
            last: Instant::now(),
            bgra: Vec::new(),
            size: (0, 0),
        })
    }
}

impl PictureSource for CameraSource {
    fn poll(&mut self) -> Result<Option<(i32, i32)>, CaptureError> {
        let Some(picture) = self.feed.latest(self.seq)? else {
            if self.last.elapsed() > STALLED {
                return Err(CaptureError::Backend("camera stopped".to_owned()));
            }
            return Ok(None);
        };
        self.seq = picture.seq;
        self.last = Instant::now();
        // Cropped to the wanted shape and scaled down, never up, as browsers do.
        let crop = cover(
            picture.width,
            picture.height,
            self.format.width,
            self.format.height,
        );
        let w = self.format.width.min(crop.w) & !1;
        let h = self.format.height.min(crop.h) & !1;
        let (src_w, src_h) = (picture.width as usize, picture.height as usize);
        let bgra = scale_pixels(&picture.bgra, src_w, src_h, crop, w as usize, h as usize)
            .ok_or_else(|| CaptureError::Backend("invalid camera picture".to_owned()))?;
        // An effect that fails ends the camera: the plain picture never leaves here.
        self.bgra = match &self.effect {
            Some(effect) => effect
                .apply(&bgra, w as usize, h as usize)
                .map_err(CaptureError::Backend)?,
            None => bgra,
        };
        self.size = (w, h);
        Ok(Some(self.size))
    }

    fn render(
        &mut self,
        crop: PixelRect,
        out: (i32, i32),
        matrix: YuvMatrix,
    ) -> Result<Nv12Frame, CaptureError> {
        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
        let (ow, oh) = (out.0 as usize, out.1 as usize);
        scale_pixels(&self.bgra, w, h, crop, ow, oh)
            .and_then(|bgra| bgra_to_nv12(&bgra, ow, oh, matrix))
            .ok_or_else(|| CaptureError::Backend("invalid camera picture".to_owned()))
    }
}
