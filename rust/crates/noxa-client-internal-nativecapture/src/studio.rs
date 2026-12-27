//! Studio scene model, clamping, aspect-preserving placement, fade progress,
//! source deduplication and BGRA row normalization. Port of `studio.go`.

use noxa_gocompat_time::Time;
use serde::{Deserialize, Deserializer, Serialize};

use crate::pipeline::{Source, is_false, u64_string};

/// Maximum number of layers in a Studio scene (8 sources plus overlay groups).
pub const MAX_STUDIO_LAYERS: usize = 17;

/// Layer kind constants.
pub const LAYER_DISPLAY: &str = "display";
pub const LAYER_CAMERA: &str = "camera";
pub const LAYER_OVERLAY: &str = "overlay";

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// One Studio program scene. `take` increases with every Take; a scene with
/// the live `take` only replaces its overlay images.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    #[serde(default, with = "u64_string")]
    pub take: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub layers: Vec<Layer>,
    #[serde(default)]
    pub transition: Transition,
}

/// One z-ordered element of a Studio scene, bottom first.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Layer {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub source: Source,
    #[serde(default, skip_serializing_if = "is_false")]
    pub audio: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub camera: String,
    #[serde(default)]
    pub overlay: i64,
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
    #[serde(default)]
    pub w: f64,
    #[serde(default)]
    pub h: f64,
    #[serde(default)]
    pub crop: Crop,
}

/// Edge trim fractions of a Studio layer (`studio-state.js normalizeGeometry`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Crop {
    #[serde(default)]
    pub l: f64,
    #[serde(default)]
    pub t: f64,
    #[serde(default)]
    pub r: f64,
    #[serde(default)]
    pub b: f64,
}

/// How a Take goes on air: `"cut"`, or `"fade"` over `ms` milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub ms: i64,
}

/// Rectangle in fractions of the canvas or a texture.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RectF {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Clamps untrusted scene values inside the ranges `studio-state.js` enforces,
/// so a bad message can never address outside a texture.
pub fn clamp_scene(scene: &Scene, images: usize) -> Scene {
    let unit = |v: f64, lo: f64, hi: f64| -> f64 {
        if v.is_nan() {
            return lo;
        }
        v.clamp(lo, hi)
    };
    let mut transition = scene.transition.clone();
    if transition.kind != "cut" {
        transition.kind = "fade".to_string();
    }
    transition.ms = transition.ms.clamp(0, 1500);

    let mut out = Scene {
        take: scene.take,
        layers: Vec::new(),
        transition,
    };
    for layer in &scene.layers {
        if out.layers.len() == MAX_STUDIO_LAYERS {
            break;
        }
        let mut l = layer.clone();
        match l.kind.as_str() {
            LAYER_OVERLAY => {
                if usize::try_from(l.overlay)
                    .ok()
                    .is_none_or(|idx| idx >= images)
                {
                    continue;
                }
                out.layers.push(Layer {
                    kind: LAYER_OVERLAY.to_string(),
                    overlay: l.overlay,
                    ..Layer::default()
                });
                continue;
            }
            LAYER_DISPLAY => {
                l.camera.clear();
                l.source.studio = false;
                l.source.region = None;
            }
            LAYER_CAMERA => {
                l.source = Source::default();
                l.audio = false;
            }
            _ => continue,
        }
        l.w = unit(l.w, 0.02, 1.0);
        l.h = unit(l.h, 0.02, 1.0);
        l.x = unit(l.x, 0.0, 1.0 - l.w);
        l.y = unit(l.y, 0.0, 1.0 - l.h);
        l.crop = Crop {
            l: unit(l.crop.l, 0.0, 0.45),
            t: unit(l.crop.t, 0.0, 0.45),
            r: unit(l.crop.r, 0.0, 0.45),
            b: unit(l.crop.b, 0.0, 0.45),
        };
        l.overlay = 0;
        out.layers.push(l);
    }
    out
}

/// Computes where a `w x h` source picture of layer `l` is drawn on the canvas
/// (`dst`, canvas fractions) and which part of the picture (`uv`, texture
/// fractions): crop is removed and the rest is fitted into the layer's box
/// preserving aspect ratio, centred (`studio-compositor.js fitRect`).
pub fn placement(l: &Layer, canvas_w: i64, canvas_h: i64, w: i64, h: i64) -> (RectF, RectF) {
    let uv = RectF {
        x: l.crop.l,
        y: l.crop.t,
        w: 1.0 - l.crop.l - l.crop.r,
        h: 1.0 - l.crop.t - l.crop.b,
    };
    let box_rect = RectF {
        x: l.x,
        y: l.y,
        w: l.w,
        h: l.h,
    };
    if w <= 0 || h <= 0 || canvas_w <= 0 || canvas_h <= 0 {
        return (box_rect, uv);
    }
    let cw = (w as f64) * uv.w;
    let ch = (h as f64) * uv.h;
    let bw = box_rect.w * (canvas_w as f64);
    let bh = box_rect.h * (canvas_h as f64);
    let scale = (bw / cw).min(bh / ch);
    let fw = cw * scale / (canvas_w as f64);
    let fh = ch * scale / (canvas_h as f64);
    let dst = RectF {
        x: box_rect.x + (box_rect.w - fw) / 2.0,
        y: box_rect.y + (box_rect.h - fh) / 2.0,
        w: fw,
        h: fh,
    };
    (dst, uv)
}

/// Returns a fade's progress at `now` (`0.0..=1.0`) and whether it is complete.
pub fn fade_progress(start: Time, now: Time, ms: i64) -> (f64, bool) {
    if ms <= 0 {
        return (1.0, true);
    }
    let duration_nanos = (ms as f64) * 1_000_000.0;
    let p = (now.sub(start) as f64) / duration_nanos;
    if p >= 1.0 {
        return (1.0, true);
    }
    (p.max(0.0), false)
}

/// Lists the distinct display sources and camera IDs referenced by `scenes`,
/// preserving first-seen order.
pub fn scene_sources(scenes: &[Option<&Scene>]) -> (Vec<Source>, Vec<String>) {
    let mut displays: Vec<Source> = Vec::new();
    let mut cameras: Vec<String> = Vec::new();
    for scene in scenes.iter().flatten() {
        for layer in &scene.layers {
            if layer.kind == LAYER_DISPLAY {
                if !displays.contains(&layer.source) {
                    displays.push(layer.source.clone());
                }
            } else if layer.kind == LAYER_CAMERA
                && !layer.camera.is_empty()
                && !cameras.contains(&layer.camera)
            {
                cameras.push(layer.camera.clone());
            }
        }
    }
    (displays, cameras)
}

/// One video capture device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Camera {
    /// Device symbolic link.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
}

/// Copies `h` rows of `w` BGRA pixels (rows `stride` bytes apart, bottom-up
/// when negative) into a tightly packed top-down buffer with alpha forced
/// opaque (`255`). Returns `None` if `src` is too short or `stride` is too
/// narrow.
pub fn bgra_rows(src: &[u8], w: i64, h: i64, stride: i64) -> Option<Vec<u8>> {
    if w <= 0 || h <= 0 {
        return None;
    }
    let w_usize = usize::try_from(w).ok()?;
    let h_usize = usize::try_from(h).ok()?;
    let row = w_usize.checked_mul(4)?;
    let abs = usize::try_from(stride.checked_abs()?).ok()?;
    let needed = abs.checked_mul(h_usize - 1)?.checked_add(row)?;
    if abs < row || src.len() < needed {
        return None;
    }
    let total = row.checked_mul(h_usize)?;
    let mut out = vec![0u8; total];
    for y in 0..h_usize {
        let sy = if stride < 0 { h_usize - 1 - y } else { y };
        let src_start = sy * abs;
        let dst_start = y * row;
        out[dst_start..dst_start + row].copy_from_slice(&src[src_start..src_start + row]);
    }
    for px in out.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    Some(out)
}
