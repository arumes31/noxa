//! System tray controller, state machine, analytic SDF icon rasterizer,
//! multi-size ICO packer/reader, and taskbar icon / overlay queue.
//!
//! Port of:
//! - `client/tray.go`, `tray_icons.go`, `tray_raster.go`, `tray_state.go`
//! - `client/taskbar_other.go`, `taskbar_windows.go`, `taskbar_overlay.go`,
//!   `taskbar_overlay_windows.go`

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use image::{ImageFormat, ImageReader, Rgba, RgbaImage};
use tracing::warn;

// ---------------------------------------------------------------------------
// Embedded brand artwork (shared directly from `client/`)
// ---------------------------------------------------------------------------

pub const EMBEDDED_TRAY_ICON_ICO: &[u8] =
    include_bytes!("../../../../../client/build/windows/icon.ico");
pub const EMBEDDED_TRAY_ICON_32_PNG: &[u8] =
    include_bytes!("../../../../../client/frontend/public/branding/favicon-32.png");
pub const EMBEDDED_TRAY_ICON_192_PNG: &[u8] =
    include_bytes!("../../../../../client/frontend/public/branding/icon-192.png");

/// Returns the cached decoded RGBA bytes (`(width, height, rgba)`) of the
/// original `icon-192.png` brand mark for crisp native UI rendering.
#[must_use]
pub fn embedded_brand_logo_rgba() -> Option<&'static (u32, u32, Vec<u8>)> {
    static CACHE: OnceLock<Option<(u32, u32, Vec<u8>)>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let img = decode_png_rgba(EMBEDDED_TRAY_ICON_192_PNG)?;
            let (w, h) = img.dimensions();
            Some((w, h, img.into_raw()))
        })
        .as_ref()
}

// ---------------------------------------------------------------------------
// Tray states, keys, labels & presentation (`tray_state.go`, `tray_icons.go`)
// ---------------------------------------------------------------------------

/// Unread counter buckets: `0` hides counter, `1..=9` exact, `10` is `"9+"`.
pub const TRAY_UNREAD_MAX: usize = 10;
pub const TRAY_UNREAD_BUCKETS: usize = TRAY_UNREAD_MAX + 1;
pub const TRAY_ICON_SIZE: usize = 32;
pub const TRAY_STATE_COUNT: usize = 8;

/// Sizes included in a multi-size Windows tray ICO.
pub const TRAY_ICO_SIZES: [usize; 6] = [16, 20, 24, TRAY_ICON_SIZE, 48, 64];

/// Tray/taskbar visual state. Numeric order matches Go's `trayIconState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TrayIconState {
    Idle = 0,
    Talking = 1,
    MicMuted = 2,
    Deafened = 3,
    BothMuted = 4,
    TalkingDeafened = 5,
    Disconnected = 6,
    NoChannel = 7,
}

impl TrayIconState {
    pub const ALL: [Self; TRAY_STATE_COUNT] = [
        Self::Idle,
        Self::Talking,
        Self::MicMuted,
        Self::Deafened,
        Self::BothMuted,
        Self::TalkingDeafened,
        Self::Disconnected,
        Self::NoChannel,
    ];

    pub fn from_index(idx: u8) -> Option<Self> {
        Self::ALL.get(usize::from(idx)).copied()
    }

    pub fn as_index(self) -> usize {
        self as usize
    }

    /// Short tray label matching `trayStateLabels` in `tray_state.go`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "In a channel",
            Self::Talking => "Talking",
            Self::MicMuted => "Microphone muted",
            Self::Deafened => "Audio muted",
            Self::BothMuted => "Microphone and audio muted",
            Self::TalkingDeafened => "Talking · Audio muted",
            Self::Disconnected => "Not connected",
            Self::NoChannel => "Connected, not in a channel",
        }
    }

    /// Accessible taskbar overlay description matching `taskbarDescriptionText`
    /// in `taskbar_overlay_windows.go`.
    pub fn taskbar_description(self) -> &'static str {
        match self {
            Self::Idle => "In a channel, microphone on",
            Self::Talking => "Talking",
            Self::MicMuted => "Microphone muted",
            Self::Deafened => "Audio muted",
            Self::BothMuted => "Microphone and audio muted",
            Self::TalkingDeafened => "Talking; audio muted",
            Self::Disconnected => "Not connected",
            Self::NoChannel => "Connected, not in a channel",
        }
    }
}

/// Maps an unread message count to its icon bucket (`0..=10`).
pub fn tray_unread_bucket(count: i32) -> u8 {
    if count <= 0 {
        0
    } else if count as usize >= TRAY_UNREAD_MAX {
        TRAY_UNREAD_MAX as u8
    } else {
        count as u8
    }
}

/// Identifies one cached tray/taskbar icon image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TrayIconKey {
    pub state: TrayIconState,
    pub unread: u8,
}

impl TrayIconKey {
    pub fn valid(self) -> bool {
        (self.unread as usize) < TRAY_UNREAD_BUCKETS
    }
}

/// Everything reflected by the tray icon, tooltip, and taskbar overlay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrayStatus {
    pub connected: bool,
    pub in_channel: bool,
    pub speaking: bool,
    pub muted: bool,
    pub deafened: bool,
    pub unread: i32,
    pub mentions: i32,
}

/// Computed tray visual presentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayPresentation {
    pub icon: TrayIconKey,
    pub title: String,
    pub tooltip: String,
}

/// Computes the tray state using Go's exact priority:
/// not connected > mute states > not in a channel > in-channel idle/talking.
pub fn tray_state_for(s: TrayStatus) -> TrayIconState {
    let speaking = s.connected && s.in_channel && s.speaking && !s.muted;
    if !s.connected {
        TrayIconState::Disconnected
    } else if s.muted && s.deafened {
        TrayIconState::BothMuted
    } else if s.muted {
        TrayIconState::MicMuted
    } else if speaking && s.deafened {
        TrayIconState::TalkingDeafened
    } else if s.deafened {
        TrayIconState::Deafened
    } else if !s.in_channel {
        TrayIconState::NoChannel
    } else if speaking {
        TrayIconState::Talking
    } else {
        TrayIconState::Idle
    }
}

/// Formats the icon key, title, and tooltip for `status`.
pub fn tray_present(s: TrayStatus) -> TrayPresentation {
    let state = tray_state_for(s);
    let label = state.label();
    let title = format!("noXa · {label}");
    let mut tooltip = format!("noXa — {label}");
    if s.unread > 0 {
        tooltip.push_str(&format!(" — {} unread message(s)", s.unread));
    }
    if s.mentions > 0 {
        tooltip.push_str(&format!(" — {} unread mention(s)", s.mentions));
    }
    TrayPresentation {
        icon: TrayIconKey {
            state,
            unread: tray_unread_bucket(s.unread),
        },
        title,
        tooltip,
    }
}

// ---------------------------------------------------------------------------
// Palette, glyphs & analytic SDF rasterizer (`tray_raster.go`, `tray_icons.go`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nrgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Nrgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
}

pub const TRAY_INK: Nrgba = Nrgba::new(16, 24, 32, 255);
pub const TRAY_HALO: Nrgba = Nrgba::new(236, 239, 243, 255);
pub const TRAY_HALO_SOFT: Nrgba = Nrgba::new(214, 219, 226, 255);
pub const TRAY_CYAN: Nrgba = Nrgba::new(48, 174, 191, 255);
pub const TRAY_GREEN: Nrgba = Nrgba::new(83, 255, 174, 255);
pub const TRAY_AMBER: Nrgba = Nrgba::new(255, 195, 92, 255);
pub const TRAY_VIOLET: Nrgba = Nrgba::new(193, 169, 255, 255);
pub const TRAY_RED: Nrgba = Nrgba::new(255, 119, 139, 255);
pub const TRAY_GRAY: Nrgba = Nrgba::new(146, 153, 164, 255);
pub const TRAY_BLACK: Nrgba = Nrgba::new(22, 24, 28, 255);
pub const TRAY_COUNT_RED: Nrgba = Nrgba::new(220, 38, 52, 255);
pub const TRAY_WHITE: Nrgba = Nrgba::new(255, 255, 255, 255);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayGlyph {
    None,
    Mic,
    MicMuted,
    SpeakerMuted,
    HeadsetMuted,
    Cross,
}

pub fn tray_logo_tint(state: TrayIconState) -> Nrgba {
    match state {
        TrayIconState::Talking | TrayIconState::TalkingDeafened => TRAY_GREEN,
        TrayIconState::MicMuted => TRAY_AMBER,
        TrayIconState::Deafened => TRAY_VIOLET,
        TrayIconState::BothMuted => TRAY_RED,
        TrayIconState::NoChannel => TRAY_GRAY,
        TrayIconState::Disconnected => TRAY_BLACK,
        TrayIconState::Idle => TRAY_CYAN,
    }
}

pub fn tray_badge(state: TrayIconState) -> (Nrgba, TrayGlyph) {
    match state {
        TrayIconState::MicMuted => (TRAY_AMBER, TrayGlyph::MicMuted),
        TrayIconState::Deafened | TrayIconState::TalkingDeafened => {
            (TRAY_VIOLET, TrayGlyph::SpeakerMuted)
        }
        TrayIconState::BothMuted => (TRAY_RED, TrayGlyph::HeadsetMuted),
        TrayIconState::Talking => (TRAY_GREEN, TrayGlyph::Mic),
        TrayIconState::NoChannel => (TRAY_GRAY, TrayGlyph::None),
        TrayIconState::Disconnected => (TRAY_BLACK, TrayGlyph::Cross),
        TrayIconState::Idle => (TRAY_CYAN, TrayGlyph::Mic),
    }
}

pub fn tray_has_corner_badge(state: TrayIconState) -> bool {
    matches!(
        state,
        TrayIconState::MicMuted
            | TrayIconState::Deafened
            | TrayIconState::BothMuted
            | TrayIconState::TalkingDeafened
    )
}

/// Axis-aligned integer rectangle matching Go's `image.Rectangle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntRect {
    pub min_x: i32,
    pub min_y: i32,
    pub max_x: i32,
    pub max_y: i32,
}

impl IntRect {
    pub const fn new(min_x: i32, min_y: i32, max_x: i32, max_y: i32) -> Self {
        Self {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    pub fn intersect(self, other: Self) -> Self {
        let min_x = self.min_x.max(other.min_x);
        let min_y = self.min_y.max(other.min_y);
        let max_x = self.max_x.min(other.max_x);
        let max_y = self.max_y.min(other.max_y);
        if min_x >= max_x || min_y >= max_y {
            Self::new(0, 0, 0, 0)
        } else {
            Self::new(min_x, min_y, max_x, max_y)
        }
    }
}

/// Analytic signed-distance-function canvas compositor (`tray_raster.go`).
pub struct TrayCanvas {
    size: usize,
    px: Vec<f64>, // premultiplied RGBA 0..1
}

type TraySdf = Box<dyn Fn(f64, f64) -> f64>;

impl TrayCanvas {
    pub fn new(size: usize) -> Self {
        let len = size
            .checked_mul(size)
            .and_then(|n| n.checked_mul(4))
            .expect("tray canvas dimensions overflow");
        Self {
            size,
            px: vec![0.0; len],
        }
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn blend(&mut self, x: usize, y: usize, col: Nrgba, alpha: f64) {
        if alpha <= 0.0 || x >= self.size || y >= self.size {
            return;
        }
        let a = alpha * f64::from(col.a) / 255.0;
        let i = (y * self.size + x) * 4;
        let keep = 1.0 - a;
        self.px[i] = f64::from(col.r) / 255.0 * a + self.px[i] * keep;
        self.px[i + 1] = f64::from(col.g) / 255.0 * a + self.px[i + 1] * keep;
        self.px[i + 2] = f64::from(col.b) / 255.0 * a + self.px[i + 2] * keep;
        self.px[i + 3] = a + self.px[i + 3] * keep;
    }

    pub fn fill<F>(&mut self, shape: F, col: Nrgba, bounds: IntRect)
    where
        F: Fn(f64, f64) -> f64,
    {
        let clamped = bounds.intersect(IntRect::new(0, 0, self.size as i32, self.size as i32));
        for y in clamped.min_y..clamped.max_y {
            for x in clamped.min_x..clamped.max_x {
                let d = shape(f64::from(x) + 0.5, f64::from(y) + 0.5);
                self.blend(x as usize, y as usize, col, clamp01(0.5 - d));
            }
        }
    }

    pub fn into_rgba_image(self) -> RgbaImage {
        let mut img = RgbaImage::new(self.size as u32, self.size as u32);
        for y in 0..self.size {
            for x in 0..self.size {
                let i = (y * self.size + x) * 4;
                let a = self.px[i + 3];
                if a <= 0.0 {
                    continue;
                }
                img.put_pixel(
                    x as u32,
                    y as u32,
                    Rgba([
                        to_byte(self.px[i] / a),
                        to_byte(self.px[i + 1] / a),
                        to_byte(self.px[i + 2] / a),
                        to_byte(a),
                    ]),
                );
            }
        }
        img
    }
}

fn clamp01(v: f64) -> f64 {
    v.clamp(0.0, 1.0)
}

fn to_byte(v: f64) -> u8 {
    (clamp01(v) * 255.0).round() as u8
}

fn sdf_circle(cx: f64, cy: f64, r: f64) -> TraySdf {
    Box::new(move |x, y| (x - cx).hypot(y - cy) - r)
}

fn sdf_segment(ax: f64, ay: f64, bx: f64, by: f64, half_width: f64) -> TraySdf {
    Box::new(move |x, y| {
        let (px, py, dx, dy) = (x - ax, y - ay, bx - ax, by - ay);
        let denom = dx * dx + dy * dy;
        let h = if denom == 0.0 {
            0.0
        } else {
            clamp01((px * dx + py * dy) / denom)
        };
        (px - dx * h).hypot(py - dy * h) - half_width
    })
}

fn sdf_box(x0: f64, y0: f64, x1: f64, y1: f64, r: f64) -> TraySdf {
    let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let (hx, hy) = ((x1 - x0) / 2.0 - r, (y1 - y0) / 2.0 - r);
    Box::new(move |x, y| {
        let (qx, qy) = ((x - cx).abs() - hx, (y - cy).abs() - hy);
        let outside = qx.max(0.0).hypot(qy.max(0.0));
        outside + qx.max(qy).min(0.0) - r
    })
}

fn ieee_remainder(x: f64, y: f64) -> f64 {
    x - (x / y).round_ties_even() * y
}

fn sdf_arc(cx: f64, cy: f64, r: f64, a0: f64, a1: f64, half_width: f64) -> TraySdf {
    let (mid, span) = ((a0 + a1) / 2.0, (a1 - a0) / 2.0);
    let (ex0, ey0) = (cx + r * a0.cos(), cy + r * a0.sin());
    let (ex1, ey1) = (cx + r * a1.cos(), cy + r * a1.sin());
    Box::new(move |x, y| {
        let angle = (y - cy).atan2(x - cx);
        let delta = ieee_remainder(angle - mid, 2.0 * std::f64::consts::PI);
        if delta.abs() <= span {
            ((x - cx).hypot(y - cy) - r).abs() - half_width
        } else {
            (x - ex0).hypot(y - ey0).min((x - ex1).hypot(y - ey1)) - half_width
        }
    })
}

fn sdf_polygon(points: Vec<[f64; 2]>) -> TraySdf {
    Box::new(move |x, y| {
        let mut d = f64::INFINITY;
        let mut inside = false;
        let n = points.len();
        if n == 0 {
            return d;
        }
        let mut j = n - 1;
        for i in 0..n {
            let (ax, ay) = (points[j][0], points[j][1]);
            let (bx, by) = (points[i][0], points[i][1]);
            let (ex, ey) = (bx - ax, by - ay);
            let (wx, wy) = (x - ax, y - ay);
            let denom = ex * ex + ey * ey;
            let h = if denom == 0.0 {
                0.0
            } else {
                clamp01((wx * ex + wy * ey) / denom)
            };
            d = d.min((wx - ex * h).hypot(wy - ey * h));
            if ((ay > y) != (by > y)) && (x < ax + (y - ay) * ex / ey) {
                inside = !inside;
            }
            j = i;
        }
        if inside { -d } else { d }
    })
}

fn sdf_union(shapes: Vec<TraySdf>) -> TraySdf {
    Box::new(move |x, y| {
        let mut d = f64::INFINITY;
        for shape in &shapes {
            d = d.min(shape(x, y));
        }
        d
    })
}

fn sdf_grow(shape: TraySdf, amount: f64) -> TraySdf {
    Box::new(move |x, y| shape(x, y) - amount)
}

fn sdf_subtract(shape: TraySdf, hole: TraySdf) -> TraySdf {
    Box::new(move |x, y| shape(x, y).max(-hole(x, y)))
}

// ---------------------------------------------------------------------------
// Logo masks, badge & counter rendering (`tray_icons.go`)
// ---------------------------------------------------------------------------

/// Box-filters `source` alpha coverage into a `size x size` mask.
pub fn tray_area_mask(source: &RgbaImage, size: usize) -> Vec<f64> {
    let (w, h) = (source.width() as usize, source.height() as usize);
    if size == 0 || w == 0 || h == 0 {
        return Vec::new();
    }
    let mut sum = vec![0.0; size * size];
    let mut count = vec![0.0; size * size];
    for y in 0..h {
        let ty = (2 * y + 1) * size / (2 * h);
        for x in 0..w {
            let tx = (2 * x + 1) * size / (2 * w);
            let a = source.get_pixel(x as u32, y as u32)[3];
            sum[ty * size + tx] += f64::from(a) / 255.0;
            count[ty * size + tx] += 1.0;
        }
    }
    for i in 0..sum.len() {
        if count[i] > 0.0 {
            sum[i] /= count[i];
        }
    }
    sum
}

/// Samples `source` alpha coverage directly into a `size x size` mask.
pub fn tray_alpha_mask(source: &RgbaImage, size: usize) -> Vec<f64> {
    let mut mask = vec![0.0; size * size];
    let (w, h) = (source.width() as usize, source.height() as usize);
    for y in 0..size.min(h) {
        for x in 0..size.min(w) {
            mask[y * size + x] = f64::from(source.get_pixel(x as u32, y as u32)[3]) / 255.0;
        }
    }
    mask
}

fn decode_png_rgba(bytes: &[u8]) -> Option<RgbaImage> {
    let reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    reader.decode().ok().map(|img| img.to_rgba8())
}

fn logo_mask_at(size: usize) -> Option<&'static [f64]> {
    static MASK_32: OnceLock<Option<Vec<f64>>> = OnceLock::new();
    static MASKS_OTHER: OnceLock<Vec<(usize, Vec<f64>)>> = OnceLock::new();

    if size == TRAY_ICON_SIZE {
        return MASK_32
            .get_or_init(|| {
                decode_png_rgba(EMBEDDED_TRAY_ICON_32_PNG)
                    .map(|img| tray_alpha_mask(&img, TRAY_ICON_SIZE))
            })
            .as_deref();
    }
    let others = MASKS_OTHER.get_or_init(|| {
        let Some(src) = decode_png_rgba(EMBEDDED_TRAY_ICON_192_PNG) else {
            return Vec::new();
        };
        TRAY_ICO_SIZES
            .iter()
            .copied()
            .filter(|&sz| sz != TRAY_ICON_SIZE)
            .map(|sz| (sz, tray_area_mask(&src, sz)))
            .collect()
    });
    others
        .iter()
        .find(|(sz, _)| *sz == size)
        .map(|(_, mask)| mask.as_slice())
}

fn draw_logo(c: &mut TrayCanvas, logo: &[f64], state: TrayIconState) {
    if logo.len() != c.size * c.size {
        return;
    }
    let tint = tray_logo_tint(state);
    if state == TrayIconState::Disconnected {
        for y in 0..c.size {
            for x in 0..c.size {
                let mut halo = 0.0_f64;
                for dy in -2_i32..=2 {
                    for dx in -2_i32..=2 {
                        let sx = x as i32 + dx;
                        let sy = y as i32 + dy;
                        if sx < 0 || sy < 0 || sx >= c.size as i32 || sy >= c.size as i32 {
                            continue;
                        }
                        let weight = clamp01(1.8 - f64::from(dx).hypot(f64::from(dy)));
                        halo = halo.max(logo[sy as usize * c.size + sx as usize] * weight);
                    }
                }
                c.blend(x, y, TRAY_HALO_SOFT, halo * 0.95);
            }
        }
    }
    for (i, &a) in logo.iter().enumerate() {
        c.blend(i % c.size, i / c.size, tint, a);
    }
}

fn draw_badge(c: &mut TrayCanvas, state: TrayIconState, cx: f64, cy: f64, r: f64, outline: f64) {
    let (disc, glyph) = tray_badge(state);
    let (ring, ink) = if state == TrayIconState::Disconnected {
        (TRAY_HALO, TRAY_HALO)
    } else {
        (TRAY_INK, TRAY_INK)
    };
    let pad = (r + outline).ceil() as i32 + 2;
    let bounds = IntRect::new(
        cx as i32 - pad,
        cy as i32 - pad,
        cx as i32 + pad,
        cy as i32 + pad,
    );
    c.fill(sdf_circle(cx, cy, r + outline), ring, bounds);
    c.fill(sdf_circle(cx, cy, r), disc, bounds);
    if glyph == TrayGlyph::None {
        return;
    }

    let u = |v: f64| v * r;
    let w = |v: f64| (v * r).max(0.7);
    let pt = |x: f64, y: f64| (cx + x * r, cy + y * r);
    let seg = |x0: f64, y0: f64, x1: f64, y1: f64, hw: f64| {
        let (ax, ay) = pt(x0, y0);
        let (bx, by) = pt(x1, y1);
        sdf_segment(ax, ay, bx, by, w(hw))
    };

    let mut slashed = true;
    let mut shape = match glyph {
        TrayGlyph::None => return,
        TrayGlyph::Mic | TrayGlyph::MicMuted => {
            slashed = glyph == TrayGlyph::MicMuted;
            let (mx, my) = pt(0.0, -0.12);
            sdf_union(vec![
                seg(0.0, -0.42, 0.0, -0.12, 0.24),
                sdf_arc(mx, my, u(0.48), 0.2, std::f64::consts::PI - 0.2, w(0.118)),
                seg(0.0, 0.36, 0.0, 0.66, 0.118),
            ])
        }
        TrayGlyph::SpeakerMuted => {
            slashed = false;
            let p = |x: f64, y: f64| {
                let (a, b) = pt(x, y);
                [a, b]
            };
            sdf_union(vec![
                sdf_polygon(vec![
                    p(-0.68, -0.22),
                    p(-0.4, -0.22),
                    p(0.04, -0.6),
                    p(0.04, 0.6),
                    p(-0.4, 0.22),
                    p(-0.68, 0.22),
                ]),
                seg(0.24, -0.2, 0.62, 0.2, 0.1),
                seg(0.24, 0.2, 0.62, -0.2, 0.1),
            ])
        }
        TrayGlyph::HeadsetMuted => {
            let (hx, hy) = pt(0.0, 0.02);
            let cup = |x0: f64| {
                let (ax, ay) = pt(x0, -0.04);
                let (bx, by) = pt(x0 + 0.3, 0.42);
                sdf_box(ax, ay, bx, by, u(0.1))
            };
            sdf_union(vec![
                sdf_arc(
                    hx,
                    hy,
                    u(0.53),
                    std::f64::consts::PI,
                    2.0 * std::f64::consts::PI,
                    w(0.12),
                ),
                cup(-0.68),
                cup(0.38),
            ])
        }
        TrayGlyph::Cross => {
            slashed = false;
            sdf_union(vec![
                seg(-0.36, -0.36, 0.36, 0.36, 0.14),
                seg(-0.36, 0.36, 0.36, -0.36, 0.14),
            ])
        }
    };

    if slashed {
        let half = w(0.11);
        let cut = if glyph == TrayGlyph::MicMuted {
            #[allow(clippy::approx_constant)]
            const K: f64 = 0.7071;
            let gap = u(0.08).max(0.6);
            let off = half + gap;
            let (ax, ay) = pt(-0.8, -0.8);
            let (bx, by) = pt(0.8, 0.8);
            sdf_segment(ax + off * K, ay - off * K, bx + off * K, by - off * K, gap)
        } else {
            sdf_grow(seg(-0.8, -0.8, 0.8, 0.8, 0.11), u(0.07).max(0.6))
        };
        shape = sdf_subtract(shape, cut);
        shape = sdf_union(vec![shape, seg(-0.62, -0.62, 0.62, 0.62, 0.11)]);
    }
    c.fill(shape, ink, bounds);
}

const TRAY_DIGIT_FONT: [[&str; 5]; 10] = [
    ["###", "#.#", "#.#", "#.#", "###"],
    [".#.", "##.", ".#.", ".#.", "###"],
    ["###", "..#", "###", "#..", "###"],
    ["###", "..#", ".##", "..#", "###"],
    ["#.#", "#.#", "###", "..#", "..#"],
    ["###", "#..", "###", "..#", "###"],
    ["###", "#..", "###", "#.#", "###"],
    ["###", "..#", "..#", ".#.", ".#."],
    ["###", "#.#", "###", "#.#", "###"],
    ["###", "#.#", "###", "..#", "###"],
];

const TRAY_PLUS_GLYPH: [&str; 5] = ["...", ".#.", "###", ".#.", "..."];

fn draw_counter(c: &mut TrayCanvas, bucket: u8, s: f64) {
    let (cell, top, height) = (2.0 * s, 2.0 * s, 14.0 * s);
    let left = if usize::from(bucket) >= TRAY_UNREAD_MAX {
        14.0 * s
    } else {
        18.0 * s
    };
    let right = c.size as f64;
    let all = IntRect::new(left as i32 - 1, 0, c.size as i32, height.ceil() as i32 + 1);
    c.fill(sdf_box(left, 0.0, right, height, 5.0 * s), TRAY_INK, all);
    c.fill(
        sdf_box(
            left + 1.25 * s,
            1.25 * s,
            right - 1.25 * s,
            height - 1.25 * s,
            3.75 * s,
        ),
        TRAY_COUNT_RED,
        all,
    );
    let mut glyphs = vec![TRAY_DIGIT_FONT[usize::from(bucket).min(9)]];
    let mut x = 22.0 * s;
    if usize::from(bucket) >= TRAY_UNREAD_MAX {
        glyphs.push(TRAY_PLUS_GLYPH);
        x = 16.0 * s;
    }
    for glyph in glyphs {
        for (row, bits) in glyph.iter().enumerate() {
            for (col, bit) in bits.bytes().enumerate() {
                if bit != b'#' {
                    continue;
                }
                let x0 = x + col as f64 * cell;
                let y0 = top + row as f64 * cell;
                c.fill(
                    sdf_box(x0, y0, x0 + cell, y0 + cell, 0.0),
                    TRAY_WHITE,
                    IntRect::new(
                        x0 as i32 - 1,
                        y0 as i32 - 1,
                        (x0 + cell).ceil() as i32 + 1,
                        (y0 + cell).ceil() as i32 + 1,
                    ),
                );
            }
        }
        x += 4.0 * cell;
    }
}

/// Renders the tray icon at `size` pixels for `(state, unread)`.
pub fn tray_state_image(size: usize, key: TrayIconKey) -> RgbaImage {
    let mut c = TrayCanvas::new(size);
    let s = size as f64 / TRAY_ICON_SIZE as f64;
    if let Some(mask) = logo_mask_at(size) {
        draw_logo(&mut c, mask, key.state);
    }
    if tray_has_corner_badge(key.state) {
        draw_badge(&mut c, key.state, 22.0 * s, 22.0 * s, 8.5 * s, 1.25 * s);
    }
    if key.unread > 0 {
        draw_counter(&mut c, key.unread, s);
    }
    c.into_rgba_image()
}

/// Renders the glyph-only status disc for a Windows taskbar overlay icon.
pub fn tray_overlay_image(state: TrayIconState, size: usize) -> RgbaImage {
    let mut c = TrayCanvas::new(size);
    let s = size as f64;
    let outline = (s / 16.0).max(1.0);
    draw_badge(
        &mut c,
        state,
        s / 2.0,
        s / 2.0,
        s / 2.0 - outline - 0.25,
        outline,
    );
    c.into_rgba_image()
}

/// Encodes an [`RgbaImage`] to PNG bytes.
pub fn encode_rgba_png(img: &RgbaImage) -> Option<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// One PNG entry in a Windows ICO container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayIcoImage {
    pub size: usize,
    pub png: Vec<u8>,
}

/// Packs PNG payloads into a Windows ICO file (`trayICO` in `tray_icons.go`).
pub fn tray_ico(images: &[TrayIcoImage]) -> Option<Vec<u8>> {
    if images.is_empty() || images.len() > usize::from(u16::MAX) {
        return None;
    }
    let header = 6 + 16 * images.len();
    let mut total = header;
    for img in images {
        if img.size < 1
            || img.size > 256
            || img.png.len() > (i32::MAX as usize).saturating_sub(total)
        {
            return None;
        }
        total += img.png.len();
    }
    let count = u16::try_from(images.len()).ok()?;
    let mut ico = Vec::with_capacity(total);
    ico.resize(header, 0);
    ico[2..4].copy_from_slice(&1u16.to_le_bytes());
    ico[4..6].copy_from_slice(&count.to_le_bytes());

    for (i, img) in images.iter().enumerate() {
        let dimension = (img.size % 256) as u8;
        let payload_size = u32::try_from(img.png.len()).ok()?;
        let offset = u32::try_from(ico.len()).ok()?;
        let entry = &mut ico[6 + 16 * i..6 + 16 * (i + 1)];
        entry[0] = dimension;
        entry[1] = dimension;
        entry[4..6].copy_from_slice(&1u16.to_le_bytes());
        entry[6..8].copy_from_slice(&32u16.to_le_bytes());
        entry[8..12].copy_from_slice(&payload_size.to_le_bytes());
        entry[12..16].copy_from_slice(&offset.to_le_bytes());
        ico.extend_from_slice(&img.png);
    }
    Some(ico)
}

/// Selects the smallest ICO entry at least `size` pixels wide (or largest when
/// none reaches `size`), returning `None` for malformed ICO bytes.
pub fn tray_ico_entry(ico: &[u8], size: usize) -> Option<&[u8]> {
    if ico.len() < 6 || u16::from_le_bytes([ico[2], ico[3]]) != 1 {
        return None;
    }
    let count = usize::from(u16::from_le_bytes([ico[4], ico[5]]));
    if count == 0 || ico.len() < 6 + 16 * count {
        return None;
    }
    let mut best: Option<(usize, usize)> = None;
    for i in 0..count {
        let entry = &ico[6 + 16 * i..6 + 16 * (i + 1)];
        let dim = if entry[0] == 0 {
            256
        } else {
            usize::from(entry[0])
        };
        let better = match best {
            None => true,
            Some((_, best_dim)) => {
                (dim >= size && (best_dim < size || dim < best_dim))
                    || (dim < size && best_dim < size && dim > best_dim)
            }
        };
        if better {
            best = Some((i, dim));
        }
    }
    let (best_idx, _) = best?;
    let entry = &ico[6 + 16 * best_idx..6 + 16 * (best_idx + 1)];
    let length = usize::try_from(u32::from_le_bytes([
        entry[8], entry[9], entry[10], entry[11],
    ]))
    .ok()?;
    let offset = usize::try_from(u32::from_le_bytes([
        entry[12], entry[13], entry[14], entry[15],
    ]))
    .ok()?;
    if length == 0 || offset.checked_add(length)? > ico.len() {
        return None;
    }
    Some(&ico[offset..offset + length])
}

/// Encodes `key` as either a 32 px PNG (`windows_ico = false`) or a 6-size
/// Windows ICO (`windows_ico = true`).
pub fn tray_encode_icon(key: TrayIconKey, windows_ico: bool) -> Option<Vec<u8>> {
    if !key.valid() {
        return None;
    }
    if !windows_ico {
        return encode_rgba_png(&tray_state_image(TRAY_ICON_SIZE, key));
    }
    let mut images = Vec::with_capacity(TRAY_ICO_SIZES.len());
    for size in TRAY_ICO_SIZES {
        let png = encode_rgba_png(&tray_state_image(size, key))?;
        images.push(TrayIcoImage { size, png });
    }
    tray_ico(&images)
}

type TrayIconTable = [[Option<Arc<[u8]>>; TRAY_UNREAD_BUCKETS]; TRAY_STATE_COUNT];

/// Lazy bounded `(8 states × 11 unread buckets)` icon cache matching `trayIconCache`.
pub struct TrayIconCache {
    windows_ico: bool,
    entries: Mutex<TrayIconTable>,
}

impl TrayIconCache {
    pub fn new(windows_ico: bool) -> Self {
        Self {
            windows_ico,
            entries: Mutex::new(std::array::from_fn(|_| std::array::from_fn(|_| None))),
        }
    }

    pub fn icon_for(&self, key: TrayIconKey) -> Arc<[u8]> {
        let fallback = || -> Arc<[u8]> {
            if self.windows_ico {
                Arc::from(EMBEDDED_TRAY_ICON_ICO)
            } else {
                Arc::from(EMBEDDED_TRAY_ICON_32_PNG)
            }
        };
        if !key.valid() {
            return fallback();
        }
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut guard[key.state.as_index()][usize::from(key.unread)];
        if let Some(existing) = slot {
            return Arc::clone(existing);
        }
        let encoded = tray_encode_icon(key, self.windows_ico)
            .map(Arc::<[u8]>::from)
            .unwrap_or_else(fallback);
        *slot = Some(Arc::clone(&encoded));
        encoded
    }
}

// ---------------------------------------------------------------------------
// Tray controller & backend trait (`tray.go`)
// ---------------------------------------------------------------------------

/// Menu item labels synchronized on every tray presentation update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuState {
    pub show_hide_title: String,
    pub mute_title: String,
    pub deafen_title: String,
    pub reconnect_enabled: bool,
    pub disconnect_enabled: bool,
}

/// Platform backend for OS tray icon & menu updates.
pub trait TrayBackend: Send + Sync {
    fn set_icon(&self, key: TrayIconKey, icon_bytes: &[u8]);
    fn set_title(&self, title: &str);
    fn set_tooltip(&self, tooltip: &str);
    fn update_menu(&self, menu: &TrayMenuState);
    fn show_window(&self);
    fn hide_window(&self);
    fn emit_event(&self, event: &str, payload: Option<&str>);
}

/// Taskbar icon & overlay backend (`taskbar_other.go`, `taskbar_windows.go`).
pub trait TaskbarBackend: Send + Sync {
    fn set_taskbar_icon(&self, key: TrayIconKey) -> Result<(), String>;
    fn shutdown_taskbar_overlay(&self) -> Result<(), String>;
}

/// Portable non-Windows taskbar stub (`taskbar_other.go`).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopTaskbarBackend;

impl TaskbarBackend for NoopTaskbarBackend {
    fn set_taskbar_icon(&self, _key: TrayIconKey) -> Result<(), String> {
        Ok(())
    }

    fn shutdown_taskbar_overlay(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Clamps a Win32 `GetSystemMetrics` icon dimension (`16..=256`, fallback when 0).
pub fn taskbar_clamp_metric(raw: usize, fallback: usize) -> usize {
    if raw == 0 {
        fallback
    } else {
        raw.clamp(16, 256)
    }
}

struct TrayControllerInner {
    status: TrayStatus,
    visible: bool,
    window_ready: bool,
    last: Option<TrayPresentation>,
}

/// Thread-safe system tray controller matching `client/tray.go`.
pub struct TrayController {
    backend: Arc<dyn TrayBackend>,
    taskbar: Arc<dyn TaskbarBackend>,
    cache: TrayIconCache,
    inner: Mutex<TrayControllerInner>,
}

impl TrayController {
    pub fn new(
        backend: Arc<dyn TrayBackend>,
        taskbar: Arc<dyn TaskbarBackend>,
        launch_hidden: bool,
        windows_ico: bool,
    ) -> Self {
        Self {
            backend,
            taskbar,
            cache: TrayIconCache::new(windows_ico),
            inner: Mutex::new(TrayControllerInner {
                status: TrayStatus::default(),
                visible: !launch_hidden,
                window_ready: false,
                last: None,
            }),
        }
    }

    pub fn set_window_ready(&self, ready: bool) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .window_ready = ready;
    }

    pub fn set_connected(&self, is_connected: bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.status.connected = is_connected;
        self.publish_locked(&mut guard, true);
    }

    pub fn set_voice_state(&self, speaking: bool, muted: bool, deafened: bool, in_channel: bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let already_presented = guard.last.is_some();
        let s = &mut guard.status;
        if already_presented
            && s.speaking == speaking
            && s.muted == muted
            && s.deafened == deafened
            && s.in_channel == in_channel
        {
            return;
        }
        s.speaking = speaking;
        s.muted = muted;
        s.deafened = deafened;
        s.in_channel = in_channel;
        self.publish_locked(&mut guard, false);
    }

    pub fn set_unread(&self, count: i32) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let clamped = count.max(0);
        if guard.last.is_some() && guard.status.unread == clamped {
            return;
        }
        guard.status.unread = clamped;
        self.publish_locked(&mut guard, false);
    }

    pub fn add_mention(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.status.mentions = guard.status.mentions.saturating_add(1);
        self.publish_locked(&mut guard, false);
    }

    pub fn remove_mentions(&self, count: i32) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.status.mentions = guard.status.mentions.saturating_sub(count).max(0);
        self.publish_locked(&mut guard, false);
    }

    pub fn clear_mentions(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.status.mentions = 0;
        self.publish_locked(&mut guard, false);
    }

    pub fn mark_hidden(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.visible = false;
        let menu = Self::menu_state(&guard);
        self.backend.update_menu(&menu);
    }

    pub fn mark_shown(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.visible = true;
        let menu = Self::menu_state(&guard);
        self.backend.update_menu(&menu);
    }

    pub fn toggle_window(&self) {
        let visible = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.window_ready {
                return;
            }
            guard.visible = !guard.visible;
            let menu = Self::menu_state(&guard);
            self.backend.update_menu(&menu);
            guard.visible
        };
        if visible {
            self.backend.show_window();
        } else {
            self.backend.hide_window();
        }
    }

    pub fn reconnect_last(&self) {
        let connected = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .connected;
        if !connected {
            self.backend.emit_event("tray_reconnect", None);
        }
    }

    pub fn disconnect_active(&self) {
        let connected = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .connected;
        if connected {
            self.backend.emit_event("tray_disconnect", None);
        }
    }

    pub fn refresh_window_icon(&self) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = guard
            .last
            .as_ref()
            .map(|p| p.icon)
            .unwrap_or_else(|| tray_present(guard.status).icon);
        if let Err(err) = self.taskbar.set_taskbar_icon(key) {
            warn!(error = %err, "taskbar icon refresh failed");
        }
    }

    pub fn status(&self) -> TrayStatus {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).status
    }

    pub fn visible(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).visible
    }

    fn menu_state(guard: &TrayControllerInner) -> TrayMenuState {
        let show_hide_title = if guard.visible {
            "Hide noXa".to_string()
        } else {
            "Show noXa".to_string()
        };
        let (mute_title, deafen_title) = if !guard.status.connected {
            ("Mute microphone".to_string(), "Mute audio".to_string())
        } else {
            let mute = if guard.status.muted {
                "Unmute microphone"
            } else {
                "Mute microphone"
            };
            let deafen = if guard.status.deafened {
                "Unmute audio"
            } else {
                "Mute audio"
            };
            (mute.to_string(), deafen.to_string())
        };
        TrayMenuState {
            show_hide_title,
            mute_title,
            deafen_title,
            reconnect_enabled: !guard.status.connected,
            disconnect_enabled: guard.status.connected,
        }
    }

    fn publish_locked(&self, guard: &mut TrayControllerInner, force_menu: bool) {
        let next = tray_present(guard.status);
        let unchanged = guard.last.as_ref() == Some(&next);
        if unchanged {
            if force_menu {
                self.backend.update_menu(&Self::menu_state(guard));
            }
            return;
        }
        let icon_changed = guard
            .last
            .as_ref()
            .is_none_or(|prev| prev.icon != next.icon);
        if icon_changed {
            let bytes = self.cache.icon_for(next.icon);
            self.backend.set_icon(next.icon, &bytes);
            if let Err(err) = self.taskbar.set_taskbar_icon(next.icon) {
                warn!(error = %err, "taskbar icon update failed");
            }
        }
        self.backend.set_title(&next.title);
        self.backend.set_tooltip(&next.tooltip);
        self.backend.update_menu(&Self::menu_state(guard));
        guard.last = Some(next);
    }
}

// ---------------------------------------------------------------------------
// Taskbar overlay coalescing queue (`taskbar_overlay.go`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskbarOverlayState {
    pub hwnd: usize,
    pub mode: TrayIconState,
    pub generation: u64,
}

/// Bounded single-slot coalescing queue matching `taskbarOverlayQueue` in
/// `taskbar_overlay.go`.
#[derive(Debug, Default)]
pub struct TaskbarOverlayQueue {
    stopped: AtomicBool,
    state: Mutex<TaskbarOverlayQueueInner>,
}

#[derive(Debug, Default)]
struct TaskbarOverlayQueueInner {
    desired: Option<TaskbarOverlayState>,
    publish_seq: u64,
    attempted_seq: u64,
    pending_wake: bool,
}

impl TaskbarOverlayQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Publishes a desired `(hwnd, mode)` pair. Duplicate pairs are coalesced;
    /// changing `hwnd` increments `generation`.
    pub fn publish(&self, hwnd: usize, mode: TrayIconState) -> bool {
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = guard.desired
            && old.hwnd == hwnd
            && old.mode == mode
        {
            return false;
        }
        let mut generation = guard.desired.map_or(0, |old| old.generation);
        if let Some(old) = guard.desired
            && old.hwnd != hwnd
        {
            generation += 1;
        }
        guard.desired = Some(TaskbarOverlayState {
            hwnd,
            mode,
            generation,
        });
        guard.publish_seq = guard.publish_seq.wrapping_add(1);
        guard.pending_wake = true;
        true
    }

    /// Handles a window lifecycle event (`TaskbarButtonCreated` or
    /// `WM_NCDESTROY`) for `hwnd`, bumping generation and clearing `hwnd` on
    /// destruction.
    pub fn window_event(&self, hwnd: usize, destroyed: bool) -> bool {
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut next) = guard.desired else {
            return false;
        };
        if next.hwnd != hwnd {
            return false;
        }
        next.generation += 1;
        if destroyed {
            next.hwnd = 0;
        }
        guard.desired = Some(next);
        guard.publish_seq = guard.publish_seq.wrapping_add(1);
        guard.pending_wake = true;
        true
    }

    /// Takes the next unapplied state for the overlay worker, returning `None`
    /// when stopped or already up-to-date.
    pub fn take_next(&self) -> Option<TaskbarOverlayState> {
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending_wake = false;
        let next = guard.desired?;
        if guard.attempted_seq == guard.publish_seq {
            return None;
        }
        guard.attempted_seq = guard.publish_seq;
        Some(next)
    }

    pub fn desired(&self) -> Option<TaskbarOverlayState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).desired
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}
