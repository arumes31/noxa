//! Windows video and share audio: Windows Graphics Capture, a D3D11 renderer
//! for scaling and Studio scenes, Media Foundation codecs and cameras, and
//! WASAPI process loopback (port of `client/internal/nativecapture`).

mod camera;
mod codec;
mod gpu;
mod loopback;
mod mf;
mod screen;
mod studio;

use std::sync::{Arc, OnceLock};

use noxa_client::desktop::{
    CaptureConfig, CaptureError, CaptureStats, CapturedFrame, EncoderInfo, NativeCaptureSession,
    OverlayImage, Scene, clamp_scene,
};
use noxa_client_video::{EncodeSession, PictureSource, PipelineConfig, VideoCodec};
use windows::Graphics::Capture::GraphicsCaptureSession;
use windows::Win32::System::Com::CoIncrementMTAUsage;

pub(crate) use camera::MfCameraBackend;
pub(crate) use codec::MfCodecBackend;
pub(crate) use loopback::start_audio;
use studio::{Inbox, Studio};

/// Puts every thread of the process that has no apartment into the
/// multithreaded one, for good. UI threads keep the apartment they chose.
#[allow(unsafe_code)]
fn ensure_mta() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        // SAFETY: no preconditions; the cookie is dropped on purpose, so that
        // the apartment lives as long as the process.
        if let Err(e) = unsafe { CoIncrementMTAUsage() } {
            tracing::warn!(error = %e, "COM is not available");
        }
    });
}

fn failed(what: &str) -> impl Fn(windows::core::Error) -> CaptureError + '_ {
    move |e| CaptureError::Backend(format!("{what}: {e}"))
}

/// Windows Graphics Capture (Windows 10 1903) and Media Foundation (absent on
/// N editions without the Media Feature Pack). Probed once.
pub(crate) fn supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        ensure_mta();
        mf::startup().is_ok() && GraphicsCaptureSession::IsSupported().unwrap_or(false)
    })
}

/// A running share. A Studio also takes scenes and reports its cameras.
struct Session {
    encode: EncodeSession,
    studio: Option<Arc<Inbox>>,
}

pub(crate) fn start(
    cfg: CaptureConfig,
    on_frame: Box<dyn Fn(CapturedFrame) + Send + Sync>,
) -> Result<Box<dyn NativeCaptureSession>, CaptureError> {
    if !supported() {
        return Err(CaptureError::Unsupported);
    }
    let config = PipelineConfig {
        codec: Some(if cfg.vp8 {
            VideoCodec::Vp8
        } else {
            VideoCodec::H264
        }),
        max_width: cfg.max_width,
        max_height: cfg.max_height,
        fps: cfg.fps,
        bitrate: cfg.bitrate,
        region: cfg.source.region.clone(),
        ..PipelineConfig::default()
    };
    let studio = cfg.source.studio.then(|| Arc::new(Inbox::default()));
    if let Some(inbox) = &studio {
        inbox.put(clamp_scene(&cfg.scene, cfg.overlays.len()), cfg.overlays);
    }
    let (source, inbox) = (cfg.source, studio.clone());
    let canvas = (cfg.canvas_width, cfg.canvas_height);
    let open = move || -> Result<Box<dyn PictureSource>, CaptureError> {
        ensure_mta();
        Ok(match inbox {
            Some(inbox) => Box::new(Studio::open(canvas, inbox, Arc::new(MfCameraBackend))?),
            None => Box::new(screen::Screen::open(&source)?),
        })
    };
    let on_frame = Box::new(move |f: noxa_client_video::EncodedFrame| {
        on_frame(CapturedFrame {
            data: f.data,
            keyframe: f.keyframe,
            seq_header: Vec::new(), // already in front of every keyframe
            captured: f.captured,
            width: f.width as i32,
            height: f.height as i32,
        });
    });
    let encode = EncodeSession::start(config, Arc::new(MfCodecBackend), open, on_frame)?;
    Ok(Box::new(Session { encode, studio }))
}

impl NativeCaptureSession for Session {
    fn request_keyframe(&self) {
        self.encode.request_keyframe();
    }

    fn set_paused(&self, paused: bool) {
        self.encode.set_paused(paused);
    }

    fn set_fps(&self, fps: i32) {
        self.encode.set_fps(fps);
    }

    fn set_bitrate(&self, bitrate: i64) {
        self.encode.set_bitrate(bitrate);
    }

    fn set_max_size(&self, max_w: i32, max_h: i32) {
        self.encode.set_max_size(max_w, max_h);
    }

    fn set_scene(&self, scene: Scene, overlays: Vec<OverlayImage>) {
        if let Some(inbox) = &self.studio {
            inbox.put(clamp_scene(&scene, overlays.len()), overlays);
        }
    }

    fn info(&self) -> EncoderInfo {
        self.encode.info()
    }

    fn stats(&self) -> CaptureStats {
        self.encode.stats()
    }

    fn take_failure(&self) -> Option<CaptureError> {
        self.encode.take_failure()
    }

    fn preview(&self, max_w: i32, max_h: i32) -> Option<OverlayImage> {
        self.encode.preview(max_w, max_h)
    }

    fn close(&self) {
        self.encode.close();
    }
}

#[cfg(test)]
mod tests;
