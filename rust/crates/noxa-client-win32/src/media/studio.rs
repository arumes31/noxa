//! The Studio program: each scene's layers bottom-up on a fixed canvas, a fade
//! as two scenes blended (`compositor_windows.go`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use noxa_client::desktop::{
    CaptureError, LAYER_CAMERA, LAYER_DISPLAY, LAYER_OVERLAY, OverlayImage, PixelRect, RectF,
    Scene, Source, fade_progress, placement, scene_sources,
};
use noxa_client_video::{
    CameraBackend, CameraFeed, CameraFormat, Nv12Frame, PictureSource, YuvMatrix,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
};
use windows::Win32::Graphics::Gdi::HMONITOR;

use super::gpu::{Gpu, Picture, Target};
use super::screen::Capturer;

/// #11161c: a source without a picture.
const NEUTRAL: [f32; 4] = [
    0x11 as f32 / 255.0,
    0x16 as f32 / 255.0,
    0x1c as f32 / 255.0,
    1.0,
];
/// A failed camera (busy, unplugged) is opened again this often.
const CAMERA_RETRY: Duration = Duration::from_secs(3);
const CAMERA_FORMAT: CameraFormat = CameraFormat {
    width: 1280,
    height: 720,
    fps: 30,
};
const FULL: RectF = RectF {
    x: 0.0,
    y: 0.0,
    w: 1.0,
    h: 1.0,
};

/// Hands scenes to the pipeline thread; only the newest one counts.
#[derive(Default)]
pub(super) struct Inbox(Mutex<Option<(Scene, Vec<OverlayImage>)>>);

impl Inbox {
    pub fn put(&self, scene: Scene, overlays: Vec<OverlayImage>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some((scene, overlays));
    }

    fn take(&self) -> Option<(Scene, Vec<OverlayImage>)> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

struct OnAir {
    scene: Scene,
    overlays: Vec<Option<Picture>>,
}

/// Without a capturer the window is closed or the monitor gone: neutral.
struct Display {
    capturer: Option<Capturer>,
    picture: Option<Picture>,
}

struct CameraInput {
    feed: Result<Box<dyn CameraFeed>, CaptureError>,
    picture: Option<Picture>,
    seq: u64,
    failed_at: Option<Instant>,
}

pub(super) struct Studio {
    displays: HashMap<Source, Display>,
    cameras: HashMap<String, CameraInput>,
    camera_backend: Arc<dyn CameraBackend>,
    camera_error: String,
    inbox: Arc<Inbox>,
    live: Option<OnAir>,
    outgoing: Option<OnAir>,
    fade: (Instant, i32),
    canvas: Target,
    scenes: [Target; 2],
    size: (i32, i32),
    gpu: Gpu,
}

impl Studio {
    pub fn open(
        (w, h): (i32, i32),
        inbox: Arc<Inbox>,
        camera_backend: Arc<dyn CameraBackend>,
    ) -> Result<Self, CaptureError> {
        let size = ((w & !1).max(2), (h & !1).max(2));
        let gpu = Gpu::new(HMONITOR::default())?;
        Ok(Self {
            displays: HashMap::new(),
            cameras: HashMap::new(),
            camera_backend,
            camera_error: String::new(),
            inbox,
            live: None,
            outgoing: None,
            fade: (Instant::now(), 0),
            canvas: gpu.target(size)?,
            scenes: [gpu.target(size)?, gpu.target(size)?],
            size,
            gpu,
        })
    }

    /// Puts a new scene on air. A new take fades over the current program when
    /// asked to; the same take only changes its layers and overlays.
    fn apply(&mut self, now: Instant) {
        let Some((scene, images)) = self.inbox.take() else {
            return;
        };
        let upload = |image: &OverlayImage| {
            let size = (image.width as i32, image.height as i32);
            self.gpu
                .upload(&image.rgba, size, DXGI_FORMAT_R8G8B8A8_UNORM)
                .ok()
        };
        let overlays = images.iter().map(upload).collect();
        let next = OnAir { scene, overlays };
        let same_take = self
            .live
            .as_ref()
            .is_some_and(|live| live.scene.take == next.scene.take);
        if !same_take {
            let transition = &next.scene.transition;
            let fade = transition.kind == "fade" && transition.ms > 0;
            self.fade = (now, transition.ms);
            self.outgoing = self.live.take().filter(|_| fade);
        }
        self.live = Some(next);
    }

    /// Opens the captures and cameras of the scenes on air and closes the rest.
    fn sync_sources(&mut self) {
        let scenes: Vec<&Scene> = self
            .live
            .iter()
            .chain(&self.outgoing)
            .map(|on_air| &on_air.scene)
            .collect();
        let (displays, cameras) = scene_sources(&scenes);
        self.displays.retain(|source, _| displays.contains(source));
        self.cameras.retain(|id, _| cameras.contains(id));
        for source in displays {
            let gpu = &self.gpu;
            self.displays
                .entry(source)
                .or_insert_with_key(|source| Display {
                    capturer: Capturer::open(gpu, source).ok(),
                    picture: None,
                });
        }
        for id in cameras {
            let backend = &self.camera_backend;
            self.cameras.entry(id).or_insert_with_key(|id| CameraInput {
                feed: backend.open(id, CAMERA_FORMAT),
                picture: None,
                seq: 0,
                failed_at: None,
            });
        }
    }

    fn poll_sources(&mut self, now: Instant) {
        for display in self.displays.values_mut() {
            if let Some(capturer) = &mut display.capturer
                && capturer.latest(&self.gpu, &mut display.picture).is_err()
            {
                display.capturer = None;
                display.picture = None;
            }
        }
        self.camera_error.clear();
        for (id, camera) in &mut self.cameras {
            let latest = match &camera.feed {
                Ok(feed) => feed.latest(camera.seq),
                Err(e) => Err(e.clone()),
            };
            match latest {
                Ok(None) => {}
                Ok(Some(new)) => {
                    camera.seq = new.seq;
                    let size = (new.width, new.height);
                    camera.picture = self
                        .gpu
                        .upload(&new.bgra, size, DXGI_FORMAT_B8G8R8A8_UNORM)
                        .ok();
                }
                Err(e) => {
                    self.camera_error = e.to_string();
                    camera.picture = None;
                    // Whoever uses the camera may let go of it.
                    let failed_at = *camera.failed_at.get_or_insert(now);
                    if now.saturating_duration_since(failed_at) >= CAMERA_RETRY {
                        camera.failed_at = None;
                        camera.seq = 0;
                        camera.feed = self.camera_backend.open(id, CAMERA_FORMAT);
                    }
                }
            }
        }
    }

    fn draw_scene(&self, target: &Target, on_air: Option<&OnAir>) {
        self.gpu.begin(target);
        let Some(on_air) = on_air else { return };
        for layer in &on_air.scene.layers {
            let picture = match layer.kind.as_str() {
                LAYER_OVERLAY => {
                    let overlay = usize::try_from(layer.overlay).ok();
                    if let Some(Some(picture)) = overlay.and_then(|i| on_air.overlays.get(i)) {
                        self.gpu.draw(picture, FULL, FULL, 1.0, false);
                    }
                    continue;
                }
                LAYER_DISPLAY => self
                    .displays
                    .get(&layer.source)
                    .and_then(|d| d.picture.as_ref()),
                LAYER_CAMERA => self
                    .cameras
                    .get(&layer.camera)
                    .and_then(|c| c.picture.as_ref()),
                _ => None,
            };
            let Some(picture) = picture else {
                let area = RectF {
                    x: layer.x,
                    y: layer.y,
                    w: layer.w,
                    h: layer.h,
                };
                self.gpu.fill(area, NEUTRAL);
                continue;
            };
            let (dst, uv) = placement(layer, self.size.0, self.size.1, picture.w, picture.h);
            self.gpu.draw(picture, dst, uv, 1.0, true);
        }
    }
}

impl PictureSource for Studio {
    /// Renders the program; every call makes a new picture.
    fn poll(&mut self) -> Result<Option<(i32, i32)>, CaptureError> {
        let now = Instant::now();
        self.apply(now);
        self.sync_sources();
        self.poll_sources(now);
        let (level, done) = fade_progress(self.fade.0, now, self.fade.1);
        if done {
            self.outgoing = None; // its sources close with the next poll
        }
        if self.outgoing.is_some() {
            self.draw_scene(&self.scenes[0], self.outgoing.as_ref());
            self.draw_scene(&self.scenes[1], self.live.as_ref());
            self.gpu.begin(&self.canvas);
            let [from, to] = &self.scenes;
            self.gpu.draw(&from.picture, FULL, FULL, 1.0, true);
            self.gpu.draw(&to.picture, FULL, FULL, level as f32, true);
        } else {
            self.draw_scene(&self.canvas, self.live.as_ref());
        }
        Ok(Some(self.size))
    }

    fn render(
        &mut self,
        crop: PixelRect,
        out: (i32, i32),
        matrix: YuvMatrix,
    ) -> Result<Nv12Frame, CaptureError> {
        self.gpu.nv12(&self.canvas.picture, crop, out, matrix)
    }

    fn camera_error(&self) -> String {
        self.camera_error.clone()
    }
}
