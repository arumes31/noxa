//! Native gaming overlay: display-only snapshot normalization, monitor
//! placement, presence/fade/auto-hide timing, static + animated RGBA renderer
//! (breathing halo + glyph-hugging comb), and platform window/surface traits.
//!
//! Port of:
//! - `client/gaming_overlay.go`
//! - `client/gaming_overlay_animation.go`
//! - `client/gaming_overlay_colors.go` (re-exporting Wave 7A color helpers)
//! - `client/gaming_overlay_presence.go`
//! - `client/gaming_overlay_render.go`
//! - `client/gaming_overlay_other.go`, `gaming_overlay_windows.go`,
//!   `gaming_overlay_surface_windows.go`

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use image::{ImageFormat, ImageReader, RgbaImage};
use serde::{Deserialize, Serialize};

use crate::desktop::tray::{IntRect, Nrgba};
use crate::settings::{
    Settings, clamp_setting, normalize_overlay_style, normalize_settings, overlay_blue_color,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// `SetWindowDisplayAffinity` `WDA_EXCLUDEFROMCAPTURE` (`0x11`).
pub const WDA_EXCLUDE_FROM_CAPTURE: u32 = 0x11;

pub const OVERLAY_PEEK_LINES: usize = 3;
pub const OVERLAY_PEEK_LEFT: f64 = 18.0;
pub const OVERLAY_PEEK_GAP: f64 = 40.0;
pub const OVERLAY_PEEK_LINE: f64 = 22.0;
pub const OVERLAY_PEEK_FONT: f64 = 14.0;
pub const OVERLAY_PEEK_WIDTH: f64 = 300.0;
pub const OVERLAY_PEEK_NAME_MAX: f64 = 120.0;
pub const OVERLAY_PEEK_RESERVED: f64 = 22.0;

pub const OVERLAY_MOTION_SPEED: f64 = 2.4;
pub const OVERLAY_COMB_AMPLITUDE: f64 = 8.0;
pub const OVERLAY_CONTOUR_GAP: f64 = 1.2;

pub const OVERLAY_QUIET_HOLD: Duration = Duration::from_secs(3);
pub const OVERLAY_PEEK_HOLD: Duration = Duration::from_millis(5400);
pub const OVERLAY_IDLE_AFTER: Duration = Duration::from_millis(2500);
pub const OVERLAY_FADE_DURATION: Duration = Duration::from_millis(600);
pub const OVERLAY_CURSOR_POLL: Duration = Duration::from_millis(250);

pub const OVERLAY_MAX_SURFACE_WIDTH: usize = 2560;
pub const OVERLAY_MAX_SURFACE_HEIGHT: usize = 4096;
pub const OVERLAY_MAX_AVATAR_DATA_URL_BYTES: usize = 32768;
pub const OVERLAY_MAX_AVATAR_SIDE: u32 = 128;

// ---------------------------------------------------------------------------
// Snapshot, monitor & speaker types (`gaming_overlay.go`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamingOverlaySnapshot {
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub animate: bool,
    #[serde(default)]
    pub style: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub speakers: Vec<GamingOverlaySpeaker>,
    #[serde(default)]
    pub notification: String,
    #[serde(default)]
    pub position: String,
    #[serde(default)]
    pub monitor: String,
    #[serde(default)]
    pub scale: i32,
    #[serde(default)]
    pub opacity: i32,
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peek: Vec<GamingOverlayPeek>,
    #[serde(default, rename = "onlySpeaking")]
    pub only_speaking: bool,
    #[serde(default, rename = "chatPeek")]
    pub chat_peek: bool,
    #[serde(default, rename = "autoHide")]
    pub auto_hide: bool,
    #[serde(default)]
    pub fade: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamingOverlayPeek {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamingOverlayMonitor {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub width: i32,
    #[serde(default)]
    pub height: i32,
    #[serde(default)]
    pub primary: bool,
    #[serde(skip)]
    pub work_left: i32,
    #[serde(skip)]
    pub work_top: i32,
    #[serde(skip)]
    pub work_width: i32,
    #[serde(skip)]
    pub work_height: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamingOverlaySpeaker {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub avatar: String,
    #[serde(default)]
    pub color: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub speaking: bool,
    #[serde(default)]
    pub muted: bool,
}

// ---------------------------------------------------------------------------
// Text sanitization, color parsing & snapshot normalization
// ---------------------------------------------------------------------------

/// Strips control characters and Unicode Format (`Cf`, e.g. BiDi overrides,
/// zero-width joiners/marks, soft hyphens) and clips to `limit` scalar values.
pub fn overlay_text(value: &str, limit: usize) -> String {
    let cleaned: String = value
        .chars()
        .filter(|&r| !r.is_control() && !is_unicode_format_char(r))
        .collect();
    cleaned.trim().chars().take(limit).collect()
}

fn is_unicode_format_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// Parses a `#rrggbb` tint string or returns default cyan `(#369dc7)`.
pub fn overlay_tint(value: &str) -> Nrgba {
    if value.len() == 7
        && value.starts_with('#')
        && let Ok(rgb) = u32::from_str_radix(&value[1..], 16)
    {
        return Nrgba::new(
            ((rgb >> 16) & 0xFF) as u8,
            ((rgb >> 8) & 0xFF) as u8,
            (rgb & 0xFF) as u8,
            255,
        );
    }
    Nrgba::new(54, 157, 199, 255)
}

/// Normalizes a color string to lowercase `#rrggbb` (defaulting to `#369dc7`).
pub fn normalize_overlay_color(value: &str) -> String {
    let tint = overlay_tint(value);
    format!("#{:02x}{:02x}{:02x}", tint.r, tint.g, tint.b)
}

/// Keeps at most `limit` members in original order, preferring active speakers.
pub fn overlay_rows_by_priority(
    members: &[GamingOverlaySpeaker],
    limit: usize,
) -> Vec<GamingOverlaySpeaker> {
    if members.len() <= limit {
        return members.to_vec();
    }
    let mut keep = vec![false; members.len()];
    let mut kept = 0usize;
    for pass in 0..2 {
        for (idx, member) in members.iter().enumerate() {
            let talking = member.speaking && !member.muted;
            if kept < limit && !keep[idx] && (pass == 1 || talking) {
                keep[idx] = true;
                kept += 1;
            }
        }
    }
    members
        .iter()
        .enumerate()
        .filter(|&(idx, _)| keep[idx])
        .map(|(_, member)| member.clone())
        .collect()
}

/// Keeps the newest [`OVERLAY_PEEK_LINES`] sanitized chat peek lines when
/// chat peek is enabled.
pub fn normalize_overlay_peek(
    lines: &[GamingOverlayPeek],
    enabled: bool,
) -> Vec<GamingOverlayPeek> {
    if !enabled || lines.is_empty() {
        return Vec::new();
    }
    let start = lines.len().saturating_sub(OVERLAY_PEEK_LINES);
    let mut out = Vec::with_capacity(lines.len() - start);
    for line in &lines[start..] {
        let id = overlay_text(&line.id, 64);
        let name = overlay_text(&line.name, 32);
        let text = overlay_text(&line.text, 120);
        if id.is_empty() || text.is_empty() {
            continue;
        }
        out.push(GamingOverlayPeek { id, name, text });
    }
    out
}

/// Sanitizes and clamps a [`GamingOverlaySnapshot`] (`normalizeGamingOverlay`).
pub fn normalize_gaming_overlay(mut s: GamingOverlaySnapshot) -> GamingOverlaySnapshot {
    if !s.active {
        return GamingOverlaySnapshot::default();
    }
    s.title = overlay_text(&s.title, 64);
    s.status = overlay_text(&s.status, 64);
    s.notification = overlay_text(&s.notification, 140);
    s.style = normalize_overlay_style(&s.style);
    match s.position.as_str() {
        "center-left" | "top-left" | "top-right" | "bottom-left" | "bottom-right" | "custom" => {}
        _ => s.position = "center-left".to_string(),
    }
    if s.scale == 0 {
        s.scale = 80;
    }
    if s.opacity == 0 {
        s.opacity = 88;
    }
    s.scale = clamp_setting(s.scale, 75, 200);
    s.opacity = clamp_setting(s.opacity, 20, 100);
    s.x = clamp_setting(s.x, 0, 100);
    s.y = clamp_setting(s.y, 0, 100);
    s.monitor = overlay_text(&s.monitor, 128);

    let prioritized = overlay_rows_by_priority(&s.speakers, 8);
    let mut visible = Vec::with_capacity(prioritized.len().min(8));
    for mut speaker in prioritized.into_iter().take(8) {
        speaker.speaking = speaker.speaking && !speaker.muted;
        speaker.name = overlay_text(&speaker.name, 48);
        speaker.id = overlay_text(&speaker.id, 160);
        speaker.color = normalize_overlay_color(&speaker.color);
        if speaker.avatar.len() > OVERLAY_MAX_AVATAR_DATA_URL_BYTES {
            speaker.avatar.clear();
        }
        visible.push(speaker);
    }
    s.speakers = visible;
    s.peek = normalize_overlay_peek(&s.peek, s.chat_peek);
    if s.speakers.is_empty() && s.peek.is_empty() {
        s.active = false;
        s.title.clear();
        s.status.clear();
        s.notification.clear();
    }
    s
}

/// Applies saved user preferences onto a snapshot and normalizes it
/// (`overlayPresentation` in `gaming_overlay.go`).
pub fn overlay_presentation(
    mut s: GamingOverlaySnapshot,
    settings: &Settings,
) -> GamingOverlaySnapshot {
    s.animate = settings.gaming_overlay_animate;
    s.style = settings.gaming_overlay_style.clone();
    s.position = settings.gaming_overlay_position.clone();
    s.monitor = settings.gaming_overlay_monitor.clone();
    s.scale = settings.gaming_overlay_scale;
    s.opacity = settings.gaming_overlay_opacity;
    s.x = settings.gaming_overlay_x;
    s.y = settings.gaming_overlay_y;
    s.only_speaking = settings.gaming_overlay_only_speaking;
    s.chat_peek = settings.gaming_overlay_chat_peek;
    s.auto_hide = settings.gaming_overlay_auto_hide;
    s.fade = settings.gaming_overlay_animate && !settings.reduce_motion;
    normalize_gaming_overlay(s)
}

/// Builds the bounded preview snapshot (`PreviewGamingOverlay`) using example
/// names only.
pub fn build_gaming_overlay_preview(settings: Settings) -> GamingOverlaySnapshot {
    let settings = normalize_settings(settings);
    let mut speakers = vec![
        GamingOverlaySpeaker {
            id: "preview-alex".to_string(),
            name: "Alex".to_string(),
            speaking: true,
            color: settings.gaming_overlay_self_color.clone(),
            ..Default::default()
        },
        GamingOverlaySpeaker {
            id: "preview-sam".to_string(),
            name: "Sam".to_string(),
            speaking: true,
            color: overlay_blue_color(settings.gaming_overlay_blue_start),
            ..Default::default()
        },
    ];
    if !settings.gaming_overlay_only_speaking {
        speakers.push(GamingOverlaySpeaker {
            id: "preview-robin".to_string(),
            name: "Robin".to_string(),
            color: overlay_blue_color(settings.gaming_overlay_blue_end),
            ..Default::default()
        });
    }
    let peek = if settings.gaming_overlay_chat_peek {
        vec![GamingOverlayPeek {
            id: "preview-peek".to_string(),
            name: "Sam".to_string(),
            text: "gg, one more round?".to_string(),
        }]
    } else {
        Vec::new()
    };
    overlay_presentation(
        GamingOverlaySnapshot {
            active: true,
            speakers,
            peek,
            ..Default::default()
        },
        &settings,
    )
}

// ---------------------------------------------------------------------------
// Monitor selection & placement geometry (`gaming_overlay.go`)
// ---------------------------------------------------------------------------

pub fn select_overlay_monitor(monitors: &[GamingOverlayMonitor], id: &str) -> GamingOverlayMonitor {
    let mut primary = GamingOverlayMonitor::default();
    for monitor in monitors {
        if monitor.id == id {
            return monitor.clone();
        }
        if monitor.primary || primary.id.is_empty() {
            primary = monitor.clone();
        }
    }
    primary
}

pub fn overlay_content_size(rows: usize, longest_name: f64, peek: bool) -> (f64, f64) {
    let rows = rows.max(1);
    let mut width = 88.0 + longest_name;
    let mut height = (184 + (rows - 1) * 72) as f64;
    if peek {
        width = width.max(OVERLAY_PEEK_LEFT + OVERLAY_PEEK_WIDTH + 8.0);
        height += OVERLAY_PEEK_RESERVED;
    }
    (width, height)
}

pub fn overlay_peek_top(rows: usize) -> f64 {
    (92 + (rows.max(1) - 1) * 72) as f64 + OVERLAY_PEEK_GAP
}

pub fn gaming_overlay_placement(
    mut s: GamingOverlaySnapshot,
    monitor: &GamingOverlayMonitor,
) -> (i32, i32, i32, i32) {
    s.active = true;
    let s = normalize_gaming_overlay(s);
    let rows = s.speakers.len().max(1);
    let longest = s
        .speakers
        .iter()
        .map(|p| p.name.chars().count())
        .max()
        .unwrap_or(1)
        .max(1);
    let name_width = (longest * 24) as f64;
    let (content_w, content_h) = overlay_content_size(rows, name_width, s.chat_peek);
    let width = ((content_w.ceil() as i32) * s.scale / 100).min(monitor.work_width);
    let height = ((content_h.ceil() as i32) * s.scale / 100).min(monitor.work_height);
    gaming_overlay_placement_sized(&s, monitor, width, height)
}

pub fn gaming_overlay_placement_sized(
    s: &GamingOverlaySnapshot,
    monitor: &GamingOverlayMonitor,
    width: i32,
    height: i32,
) -> (i32, i32, i32, i32) {
    let work_w = i64::from(monitor.work_width.max(0));
    let work_h = i64::from(monitor.work_height.max(0));
    let w = i64::from(width.max(0)).min(work_w);
    let h = i64::from(height.max(0)).min(work_h);
    let margin = 16_i64.min(0_i64.max((work_w - w).min(work_h - h) / 2));
    let mut x = work_w - w - margin;
    let mut y = margin;
    if s.position.ends_with("left") {
        x = margin;
    }
    if s.position.starts_with("bottom") {
        y = work_h - h - margin;
    }
    if s.position == "center-left" {
        y = work_h * 45 / 100 - h / 2;
    }
    if s.position == "custom" {
        let sx = i64::from(s.x.clamp(0, 100));
        let sy = i64::from(s.y.clamp(0, 100));
        x = (work_w - w) * sx / 100;
        y = (work_h - h) * sy / 100;
    }
    let clamped_x = x.clamp(0, i64::from(i32::MAX)) as i32;
    let clamped_y = y.clamp(0, i64::from(i32::MAX)) as i32;
    (
        monitor.work_left.saturating_add(clamped_x),
        monitor.work_top.saturating_add(clamped_y),
        w as i32,
        h as i32,
    )
}

// ---------------------------------------------------------------------------
// Presence, fade & auto-hide state machine (`gaming_overlay_presence.go`)
// ---------------------------------------------------------------------------

pub fn overlay_member_key(speaker: &GamingOverlaySpeaker) -> String {
    if !speaker.id.is_empty() {
        speaker.id.clone()
    } else {
        format!("name:{}", speaker.name)
    }
}

/// Returns `(alpha, changing)` after holding for `hold` and fading over
/// [`OVERLAY_FADE_DURATION`] (or vanishing immediately when `fade == false`).
pub fn overlay_fade_out(elapsed: Duration, hold: Duration, fade: bool) -> (f64, bool) {
    if elapsed < hold {
        return (1.0, false);
    }
    if !fade {
        return (0.0, false);
    }
    let progress = elapsed.saturating_sub(hold).as_secs_f64() / OVERLAY_FADE_DURATION.as_secs_f64();
    if progress >= 1.0 {
        return (0.0, false);
    }
    (1.0 - progress, true)
}

/// Visible subset and per-row/per-peek opacities for one render tick.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OverlayScene {
    pub snapshot: GamingOverlaySnapshot,
    pub row_alpha: Vec<f64>,
    pub peek_alpha: Vec<f64>,
    pub changing: bool,
    pub hideable: bool,
}

impl OverlayScene {
    pub fn visible(&self) -> bool {
        self.row_alpha.iter().any(|&a| a > 0.0) || self.peek_alpha.iter().any(|&a| a > 0.0)
    }
}

/// Stateful presence/auto-hide/fade tracker (`overlayPresence`).
#[derive(Debug, Default)]
pub struct OverlayPresence {
    spoke: HashMap<String, Instant>,
    peek_seen: HashMap<String, Instant>,
    last_move: Option<Instant>,
    cursor_x: i32,
    cursor_y: i32,
    cursor_ok: bool,
}

impl OverlayPresence {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a cursor sample; the first sample after init only sets reference.
    pub fn observe_cursor(&mut self, x: i32, y: i32, now: Instant) -> bool {
        let moved = self.cursor_ok && (x != self.cursor_x || y != self.cursor_y);
        self.cursor_x = x;
        self.cursor_y = y;
        self.cursor_ok = true;
        if moved {
            self.last_move = Some(now);
        }
        moved
    }

    /// Forgets members and peek lines while preserving cursor reference.
    pub fn reset(&mut self) {
        self.spoke.clear();
        self.peek_seen.clear();
    }

    /// Computes the visible scene and per-element opacities at `now`.
    pub fn scene(&mut self, s: GamingOverlaySnapshot, now: Instant) -> OverlayScene {
        let mut scene = OverlayScene {
            snapshot: GamingOverlaySnapshot {
                speakers: Vec::new(),
                peek: Vec::new(),
                ..s.clone()
            },
            ..Default::default()
        };
        if !s.active {
            self.reset();
            return scene;
        }
        let (idle, idle_changing) = if s.auto_hide {
            let last_move = *self.last_move.get_or_insert(now);
            overlay_fade_out(
                now.saturating_duration_since(last_move),
                OVERLAY_IDLE_AFTER,
                s.fade,
            )
        } else {
            (1.0, false)
        };

        let mut present = HashSet::with_capacity(s.speakers.len());
        for speaker in &s.speakers {
            let key = overlay_member_key(speaker);
            present.insert(key.clone());
            let alpha = if speaker.speaking {
                self.spoke.insert(key, now);
                1.0
            } else if !s.only_speaking {
                scene.hideable = scene.hideable || s.auto_hide;
                scene.changing = scene.changing || (s.auto_hide && idle_changing);
                idle
            } else {
                let Some(&last) = self.spoke.get(&key) else {
                    continue;
                };
                let (fade, changing) = overlay_fade_out(
                    now.saturating_duration_since(last),
                    OVERLAY_QUIET_HOLD,
                    s.fade,
                );
                if fade <= 0.0 {
                    self.spoke.remove(&key);
                    continue;
                }
                scene.hideable = scene.hideable || s.auto_hide;
                scene.changing = scene.changing || changing || (s.auto_hide && idle_changing);
                fade * idle
            };
            scene.snapshot.speakers.push(speaker.clone());
            scene.row_alpha.push(alpha);
        }
        self.spoke.retain(|k, _| present.contains(k));

        let mut shown = HashSet::with_capacity(s.peek.len());
        for line in &s.peek {
            shown.insert(line.id.clone());
            let seen = *self.peek_seen.entry(line.id.clone()).or_insert(now);
            let (fade, changing) = overlay_fade_out(
                now.saturating_duration_since(seen),
                OVERLAY_PEEK_HOLD,
                s.fade,
            );
            if fade <= 0.0 {
                continue;
            }
            scene.hideable = scene.hideable || s.auto_hide;
            scene.changing = scene.changing || changing || (s.auto_hide && idle_changing);
            scene.snapshot.peek.push(line.clone());
            scene.peek_alpha.push(fade * idle);
        }
        self.peek_seen.retain(|id, _| shown.contains(id));

        scene
    }
}

// ---------------------------------------------------------------------------
// Avatar decoding, alpha mask, FNV-1a phase, contour & RGBA renderer
// (`gaming_overlay_render.go`, `gaming_overlay_animation.go`)
// ---------------------------------------------------------------------------

/// Decodes a bounded `data:image/png;base64,...` avatar (<= 32 KiB, 1..=128 px).
pub fn overlay_avatar(value: &str) -> Option<RgbaImage> {
    const PREFIX: &str = "data:image/png;base64,";
    if value.len() > OVERLAY_MAX_AVATAR_DATA_URL_BYTES {
        return None;
    }
    let data = value.strip_prefix(PREFIX)?;
    let decoded = BASE64_STD.decode(data).ok()?;
    let reader = ImageReader::with_format(Cursor::new(&decoded), ImageFormat::Png);
    let (w, h) = reader.into_dimensions().ok()?;
    if !(1..=OVERLAY_MAX_AVATAR_SIDE).contains(&w) || !(1..=OVERLAY_MAX_AVATAR_SIDE).contains(&h) {
        return None;
    }
    let reader = ImageReader::with_format(Cursor::new(&decoded), ImageFormat::Png);
    reader.decode().ok().map(|img| img.to_rgba8())
}

/// Deterministic FNV-1a 32-bit speaker animation phase in `[0.0, 6.27]`
/// matching `overlaySpeakerPhase` in `gaming_overlay_animation.go`.
pub fn overlay_speaker_phase(id: &str, name: &str) -> f64 {
    let mut hash: u32 = 2_166_136_261;
    for b in id.as_bytes().iter().chain(name.as_bytes().iter()) {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(16_777_619);
    }
    f64::from(hash % 628) / 100.0
}

/// Single-channel alpha glyph mask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlphaMask {
    pub width: usize,
    pub height: usize,
    pub pix: Vec<u8>,
}

impl AlphaMask {
    pub fn new(width: usize, height: usize) -> Self {
        let len = width
            .checked_mul(height)
            .expect("alpha mask dimensions overflow");
        Self {
            width,
            height,
            pix: vec![0; len],
        }
    }

    pub fn alpha_at(&self, x: usize, y: usize) -> u8 {
        if x < self.width && y < self.height {
            self.pix[y * self.width + x]
        } else {
            0
        }
    }

    pub fn set_alpha(&mut self, x: usize, y: usize, a: u8) {
        if x < self.width && y < self.height {
            self.pix[y * self.width + x] = a;
        }
    }
}

/// Premultiplied RGBA surface buffer matching Go's `image.RGBA`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaSurface {
    pub width: usize,
    pub height: usize,
    pub pix: Vec<u8>,
}

impl RgbaSurface {
    pub fn new(width: usize, height: usize) -> Self {
        let len = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .expect("rgba surface dimensions overflow");
        Self {
            width,
            height,
            pix: vec![0; len],
        }
    }

    pub fn clear(&mut self) {
        self.pix.fill(0);
    }

    pub fn bounds(&self) -> IntRect {
        IntRect::new(0, 0, self.width as i32, self.height as i32)
    }

    /// Converts premultiplied RGBA pixels to premultiplied BGRA bytes for
    /// Win32 `UpdateLayeredWindow` (`overlaySurface.present`).
    pub fn to_bgra_bytes(&self) -> Vec<u8> {
        let mut out = vec![0u8; self.pix.len()];
        for (dst, src) in out
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(self.pix.as_chunks::<4>().0)
        {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = src[3];
        }
        out
    }

    fn blend_over_pixel(&mut self, x: usize, y: usize, src: Nrgba, mask_alpha: u8) {
        if x >= self.width || y >= self.height || mask_alpha == 0 || src.a == 0 {
            return;
        }
        let a = (u32::from(src.a) * u32::from(mask_alpha) + 127) / 255;
        if a == 0 {
            return;
        }
        let inv = 255 - a;
        let idx = (y * self.width + x) * 4;
        // Source is straight NRGBA; convert to premultiplied and composite over premultiplied dst.
        let sr = (u32::from(src.r) * a + 127) / 255;
        let sg = (u32::from(src.g) * a + 127) / 255;
        let sb = (u32::from(src.b) * a + 127) / 255;
        self.pix[idx] = (sr + (u32::from(self.pix[idx]) * inv + 127) / 255).min(255) as u8;
        self.pix[idx + 1] = (sg + (u32::from(self.pix[idx + 1]) * inv + 127) / 255).min(255) as u8;
        self.pix[idx + 2] = (sb + (u32::from(self.pix[idx + 2]) * inv + 127) / 255).min(255) as u8;
        self.pix[idx + 3] = (a + (u32::from(self.pix[idx + 3]) * inv + 127) / 255).min(255) as u8;
    }

    fn draw_mask(&mut self, origin_x: i32, origin_y: i32, fill: Nrgba, mask: &AlphaMask) {
        for my in 0..mask.height {
            let dy = origin_y + my as i32;
            if dy < 0 || dy >= self.height as i32 {
                continue;
            }
            for mx in 0..mask.width {
                let dx = origin_x + mx as i32;
                if dx < 0 || dx >= self.width as i32 {
                    continue;
                }
                let ma = mask.pix[my * mask.width + mx];
                if ma != 0 {
                    self.blend_over_pixel(dx as usize, dy as usize, fill, ma);
                }
            }
        }
    }

    fn draw_over_surface_region(&mut self, src: &RgbaSurface, area: IntRect, opacity: u8) {
        if opacity == 0 {
            return;
        }
        let area = area.intersect(self.bounds()).intersect(src.bounds());
        let op = u32::from(opacity);
        for y in area.min_y..area.max_y {
            for x in area.min_x..area.max_x {
                let dst_idx = (y as usize * self.width + x as usize) * 4;
                let src_idx = (y as usize * src.width + x as usize) * 4;
                let sr = (u32::from(src.pix[src_idx]) * op + 127) / 255;
                let sg = (u32::from(src.pix[src_idx + 1]) * op + 127) / 255;
                let sb = (u32::from(src.pix[src_idx + 2]) * op + 127) / 255;
                let sa = (u32::from(src.pix[src_idx + 3]) * op + 127) / 255;
                if sa == 0 {
                    continue;
                }
                let inv = 255 - sa;
                self.pix[dst_idx] =
                    (sr + (u32::from(self.pix[dst_idx]) * inv + 127) / 255).min(255) as u8;
                self.pix[dst_idx + 1] =
                    (sg + (u32::from(self.pix[dst_idx + 1]) * inv + 127) / 255).min(255) as u8;
                self.pix[dst_idx + 2] =
                    (sb + (u32::from(self.pix[dst_idx + 2]) * inv + 127) / 255).min(255) as u8;
                self.pix[dst_idx + 3] =
                    (sa + (u32::from(self.pix[dst_idx + 3]) * inv + 127) / 255).min(255) as u8;
            }
        }
    }
}

/// Trait abstracting platform glyph rasterization (e.g. GDI `Segoe UI` on
/// Windows, or deterministic pure-Rust bitmap glyphs in tests/headless).
pub trait OverlayLabelRasterizer: Send + Sync {
    fn rasterize(
        &self,
        text: &str,
        width: usize,
        height: usize,
        font_size: usize,
        centered: bool,
    ) -> Result<AlphaMask, String>;
}

/// Deterministic pure-Rust fallback glyph rasterizer producing legible ink
/// bounding masks for headless rendering & unit tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct FallbackLabelRasterizer;

impl OverlayLabelRasterizer for FallbackLabelRasterizer {
    fn rasterize(
        &self,
        text: &str,
        width: usize,
        height: usize,
        font_size: usize,
        centered: bool,
    ) -> Result<AlphaMask, String> {
        let w = width.max(1);
        let h = height.max(1);
        let mut mask = AlphaMask::new(w, h);
        let chars: Vec<char> = text.chars().collect();
        if chars.is_empty() {
            return Ok(mask);
        }
        let glyph_w = (font_size / 2).max(4);
        let glyph_h = font_size.clamp(h.min(5), h);
        let step = glyph_w + 1;
        let total_w = (chars.len() * step).saturating_sub(1).min(w);
        let start_x = if centered {
            (w.saturating_sub(total_w)) / 2
        } else {
            0
        };
        let top_y = (h.saturating_sub(glyph_h)) / 2;
        for (idx, ch) in chars.iter().enumerate() {
            if ch.is_whitespace() {
                continue;
            }
            let x0 = start_x + idx * step;
            if x0 >= w {
                break;
            }
            let x1 = (x0 + glyph_w).min(w);
            let y1 = (top_y + glyph_h).min(h);
            for y in top_y..y1 {
                for x in x0..x1 {
                    mask.set_alpha(x, y, 255);
                }
            }
        }
        Ok(mask)
    }
}

pub fn overlay_ink_width(mask: &AlphaMask) -> usize {
    let mut width = 0usize;
    for y in 0..mask.height {
        for x in 0..mask.width {
            if mask.alpha_at(x, y) != 0 {
                width = width.max(x + 1);
            }
        }
    }
    width.max(1)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayContourColumn {
    pub x: f64,
    pub top: f64,
    pub bottom: f64,
}

#[derive(Debug, Clone, Copy)]
struct OverlayHaloPixel {
    x: usize,
    y: usize,
    distance: f64,
}

#[derive(Debug, Clone)]
struct OverlayAnimationRow {
    phase: f64,
    text_min_x: i32,
    tint: Nrgba,
    contour: Vec<OverlayContourColumn>,
    halo: Vec<OverlayHaloPixel>,
    speaking: bool,
}

#[derive(Debug, Clone, Copy)]
struct OverlayBand {
    area: IntRect,
    alpha: f64,
}

/// Extracts glyph-hugging contour columns for the speaking comb animation.
pub fn overlay_name_contour(
    mask: &AlphaMask,
    origin_x: i32,
    origin_y: i32,
    scale: f64,
) -> Vec<OverlayContourColumn> {
    if !scale.is_finite() || scale <= 0.0 {
        return Vec::new();
    }
    let width = overlay_ink_width(mask);
    let mut tops = vec![-1i32; width];
    let mut bottoms = vec![-1i32; width];
    let mut nearest = vec![-1i32; width];
    let mut last = -1i32;
    for x in 0..width {
        for y in 0..mask.height {
            if mask.alpha_at(x, y) > 48 {
                if tops[x] < 0 {
                    tops[x] = y as i32;
                }
                bottoms[x] = y as i32 + 1;
            }
        }
        if tops[x] >= 0 {
            last = x as i32;
        }
        nearest[x] = last;
    }
    last = -1;
    for x in (0..width).rev() {
        if tops[x] >= 0 {
            last = x as i32;
        }
        if last >= 0 && (nearest[x] < 0 || last - (x as i32) < (x as i32) - nearest[x]) {
            nearest[x] = last;
        }
    }
    let mut columns = Vec::new();
    let mut x = 0.0;
    let max_x = width as f64 / scale;
    while x < max_x {
        let pixel = ((x * scale).round() as usize).min(width - 1);
        let ink = nearest[pixel];
        if ink >= 0 {
            let ink_idx = ink as usize;
            columns.push(OverlayContourColumn {
                x: f64::from(origin_x) / scale + x,
                top: f64::from(origin_y + tops[ink_idx]) / scale,
                bottom: f64::from(origin_y + bottoms[ink_idx]) / scale,
            });
        }
        x += 2.5;
    }
    columns
}

/// Reusable static + animated gaming overlay renderer (`overlayRenderer`).
pub struct OverlayRenderer {
    base: RgbaSurface,
    frame: RgbaSurface,
    scale: f64,
    rows: Vec<OverlayAnimationRow>,
    bands: Vec<OverlayBand>,
    layer: f64,
}

impl OverlayRenderer {
    pub fn new(
        s: &GamingOverlaySnapshot,
        width: usize,
        height: usize,
        label: &dyn OverlayLabelRasterizer,
    ) -> Result<Self, String> {
        validate_overlay_surface_size(width, height)?;
        if !(1..=200).contains(&s.scale) {
            return Err(format!(
                "invalid overlay dimensions {width}x{height} at scale {}",
                s.scale
            ));
        }
        let mut scale = f64::from(s.scale) / 100.0;
        let mut longest = 1.0_f64;
        for person in &s.speakers {
            let mask = label.rasterize(
                &person.name,
                2400,
                ((26.0 * scale) as usize).max(1),
                ((16.0 * scale) as usize).max(1),
                false,
            )?;
            longest = longest.max(overlay_ink_width(&mask) as f64 / scale);
        }
        let (content_w, stack_h) = overlay_content_size(s.speakers.len(), longest, s.chat_peek);
        scale = scale.min((width as f64 / content_w).min(height as f64 / stack_h));

        let surf_w = ((content_w * scale).ceil() as usize).min(width).max(1);
        let surf_h = ((stack_h * scale).ceil() as usize).min(height).max(1);
        let mut renderer = Self {
            base: RgbaSurface::new(surf_w, surf_h),
            frame: RgbaSurface::new(surf_w, surf_h),
            scale,
            rows: Vec::with_capacity(s.speakers.len()),
            bands: Vec::new(),
            layer: 1.0,
        };

        for (index, person) in s.speakers.iter().enumerate() {
            let y = (index * 72) as f64;
            let mask = label.rasterize(
                &person.name,
                (((longest * scale) as usize) + 4).max(1),
                ((26.0 * scale) as usize).max(1),
                ((16.0 * scale) as usize).max(1),
                false,
            )?;
            let origin_x = (70.0 * scale) as i32;
            let origin_y = ((y + 79.0) * scale) as i32;
            renderer.draw_label(&mask, origin_x, origin_y, 255);

            let tint = overlay_tint(&person.color);
            renderer.draw_circle(38.0, y + 92.0, 20.0, tint);
            renderer.draw_circle(38.0, y + 92.0, 18.0, Nrgba::new(17, 20, 23, 255));
            if let Some(avatar) = overlay_avatar(&person.avatar) {
                renderer.draw_avatar(&avatar, 38.0, y + 92.0, 17.0);
            } else {
                let initial = person
                    .name
                    .chars()
                    .next()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".to_string());
                let init_mask = label.rasterize(
                    &initial,
                    ((34.0 * scale) as usize).max(1),
                    ((34.0 * scale) as usize).max(1),
                    ((18.0 * scale) as usize).max(1),
                    true,
                )?;
                renderer.draw_label(
                    &init_mask,
                    (21.0 * scale) as i32,
                    ((y + 75.0) * scale) as i32,
                    255,
                );
            }

            let center = y + 92.0;
            let area = IntRect::new(
                0,
                ((center - 38.0) * scale) as i32,
                (76.0 * scale).ceil() as i32,
                ((center + 38.0) * scale).ceil() as i32,
            )
            .intersect(renderer.base.bounds());
            let mut halo = Vec::new();
            for py in area.min_y..area.max_y {
                for px in area.min_x..area.max_x {
                    let distance = ((f64::from(px) + 0.5) / scale - 38.0)
                        .hypot((f64::from(py) + 0.5) / scale - center);
                    if distance <= 37.0 {
                        halo.push(OverlayHaloPixel {
                            x: px as usize,
                            y: py as usize,
                            distance,
                        });
                    }
                }
            }
            renderer.rows.push(OverlayAnimationRow {
                phase: overlay_speaker_phase(&person.id, &person.name),
                text_min_x: origin_x,
                tint,
                contour: overlay_name_contour(&mask, origin_x, origin_y, scale),
                halo,
                speaking: person.speaking,
            });
        }

        renderer.draw_peek(s, label)?;
        renderer.layout_bands(s.speakers.len(), s.peek.len());
        Ok(renderer)
    }

    pub fn dimensions(&self) -> (usize, usize) {
        (self.base.width, self.base.height)
    }

    pub fn band_count(&self) -> usize {
        self.bands.len()
    }

    /// Updates per-row speaking state and row/peek opacities without re-rasterizing.
    pub fn apply(&mut self, scene: &OverlayScene) {
        for (idx, row) in self.rows.iter_mut().enumerate() {
            if let Some(speaker) = scene.snapshot.speakers.get(idx) {
                row.speaking = speaker.speaking;
            }
        }
        let total_alphas = scene.row_alpha.len() + scene.peek_alpha.len();
        if total_alphas == 0 && self.bands.len() == 1 {
            return;
        }
        for (idx, band) in self.bands.iter_mut().enumerate() {
            let alpha = if idx < scene.row_alpha.len() {
                scene.row_alpha[idx]
            } else if idx - scene.row_alpha.len() < scene.peek_alpha.len() {
                scene.peek_alpha[idx - scene.row_alpha.len()]
            } else {
                band.alpha
            };
            band.alpha = alpha.clamp(0.0, 1.0);
        }
    }

    /// Renders one frame at animation timestamp `seconds`.
    pub fn render(&mut self, seconds: f64) -> &RgbaSurface {
        self.frame.clear();
        for index in 0..self.rows.len() {
            if !self.rows[index].speaking {
                continue;
            }
            self.layer = self.bands.get(index).map_or(1.0, |b| b.alpha);
            if self.layer <= 0.0 {
                continue;
            }
            let row_phase = self.rows[index].phase;
            let row_tint = self.rows[index].tint;
            let row_text_min_x = self.rows[index].text_min_x;
            let t = seconds * OVERLAY_MOTION_SPEED + row_phase;
            let pulse = 0.5 + 0.5 * (t * 4.0).sin();
            let radius = (23.0 + 3.0 * pulse) * 1.25;
            let outer = radius + 3.75;

            let halo_len = self.rows[index].halo.len();
            for h_idx in 0..halo_len {
                let pixel = self.rows[index].halo[h_idx];
                let d = pixel.distance;
                self.animation_pixel(
                    pixel.x,
                    pixel.y,
                    ((23.75 - d) * self.scale + 0.5).clamp(0.0, 1.0) * (0.12 + 0.08 * pulse),
                    row_tint,
                );
                if d > 20.0 && d < outer {
                    let q = (d - 20.0) / (outer - 20.0);
                    let glow = (q / 0.45).min((1.0 - q) / 0.55) * (160.0 / 255.0);
                    self.animation_pixel(pixel.x, pixel.y, glow, row_tint);
                }
                let distance = (d - radius).abs();
                self.animation_pixel(
                    pixel.x,
                    pixel.y,
                    ((2.4375 - distance) * self.scale + 0.5).clamp(0.0, 1.0),
                    Nrgba::new(6, 17, 27, 255),
                );
                self.animation_pixel(
                    pixel.x,
                    pixel.y,
                    ((1.625 - distance) * self.scale + 0.5).clamp(0.0, 1.0),
                    row_tint,
                );
            }

            let contour_len = self.rows[index].contour.len();
            for c_idx in 0..contour_len {
                let col = self.rows[index].contour[c_idx];
                let x = col.x - f64::from(row_text_min_x) / self.scale + 68.0;
                let a = 0.15
                    + 0.55 * (0.5 + 0.5 * (t * 4.2 - x * 0.15).sin())
                    + 0.30 * (0.5 + 0.5 * (t * 2.1 + x * 0.072).sin());
                let length = 1.0 + OVERLAY_COMB_AMPLITUDE * a;
                self.animation_rect(
                    col.x - 0.7,
                    col.top,
                    1.4,
                    col.bottom - col.top,
                    0.13 + 0.14 * a,
                    row_tint,
                );
                for (edge_y, edge_h) in [
                    (col.top - OVERLAY_CONTOUR_GAP - length, length),
                    (col.bottom + OVERLAY_CONTOUR_GAP, length),
                ] {
                    self.animation_rect(
                        col.x - 1.45,
                        edge_y,
                        2.9,
                        edge_h,
                        0.88,
                        Nrgba::new(6, 17, 27, 255),
                    );
                    self.animation_rect(col.x - 0.7, edge_y, 1.4, edge_h, 0.88, row_tint);
                }
            }
        }
        self.layer = 1.0;
        for band in &self.bands {
            if band.alpha >= 1.0 {
                self.frame
                    .draw_over_surface_region(&self.base, band.area, 255);
            } else if band.alpha > 0.0 {
                let op = (band.alpha * 255.0) as u8;
                self.frame
                    .draw_over_surface_region(&self.base, band.area, op);
            }
        }
        &self.frame
    }

    fn draw_peek(
        &mut self,
        s: &GamingOverlaySnapshot,
        label: &dyn OverlayLabelRasterizer,
    ) -> Result<(), String> {
        let top = overlay_peek_top(s.speakers.len());
        let height = ((OVERLAY_PEEK_LINE * self.scale) as usize).max(1);
        let font = ((OVERLAY_PEEK_FONT * self.scale) as usize).max(1);
        for (index, line) in s.peek.iter().enumerate() {
            let y = ((top + index as f64 * OVERLAY_PEEK_LINE) * self.scale) as i32;
            let name_mask = label.rasterize(
                &line.name,
                ((OVERLAY_PEEK_NAME_MAX * self.scale) as usize).max(1),
                height,
                font,
                false,
            )?;
            let left = (OVERLAY_PEEK_LEFT * self.scale) as i32;
            self.draw_label(&name_mask, left, y, 255);
            let text_x = left + overlay_ink_width(&name_mask) as i32 + (8.0 * self.scale) as i32;
            let text_w = ((OVERLAY_PEEK_LEFT + OVERLAY_PEEK_WIDTH) * self.scale) as i32 - text_x;
            if text_w < (16.0 * self.scale) as i32 {
                continue;
            }
            let text_mask = label.rasterize(&line.text, text_w as usize, height, font, false)?;
            self.draw_label(&text_mask, text_x, y, 205);
        }
        Ok(())
    }

    fn draw_label(&mut self, mask: &AlphaMask, origin_x: i32, origin_y: i32, opacity: u8) {
        let shadow_a = ((160 * u32::from(opacity)) / 255) as u8;
        let shadow = Nrgba::new(17, 20, 23, shadow_a);
        for (ox, oy) in [(-1, 0), (1, 0), (0, -1), (0, 1), (0, 2)] {
            self.base
                .draw_mask(origin_x + ox, origin_y + oy, shadow, mask);
        }
        self.base
            .draw_mask(origin_x, origin_y, Nrgba::new(225, 226, 231, opacity), mask);
    }

    fn draw_circle(&mut self, x: f64, y: f64, radius: f64, fill: Nrgba) {
        let (cx, cy, size) = (x * self.scale, y * self.scale, radius * self.scale);
        let area = IntRect::new(
            (cx - size - 1.0) as i32,
            (cy - size - 1.0) as i32,
            (cx + size + 1.0) as i32,
            (cy + size + 1.0) as i32,
        )
        .intersect(self.base.bounds());
        for py in area.min_y..area.max_y {
            for px in area.min_x..area.max_x {
                let coverage = (size + 0.5
                    - (f64::from(px) + 0.5 - cx).hypot(f64::from(py) + 0.5 - cy))
                .clamp(0.0, 1.0);
                let ma = (coverage * 255.0) as u8;
                if ma != 0 {
                    self.base
                        .blend_over_pixel(px as usize, py as usize, fill, ma);
                }
            }
        }
    }

    fn draw_avatar(&mut self, avatar: &RgbaImage, x: f64, y: f64, radius: f64) {
        let (cx, cy, size) = (x * self.scale, y * self.scale, radius * self.scale);
        let area = IntRect::new(
            (cx - size) as i32,
            (cy - size) as i32,
            (cx + size + 1.0) as i32,
            (cy + size + 1.0) as i32,
        )
        .intersect(self.base.bounds());
        let (bw, bh) = (avatar.width() as i32, avatar.height() as i32);
        let crop = bw.min(bh);
        if crop <= 0 {
            return;
        }
        for py in area.min_y..area.max_y {
            for px in area.min_x..area.max_x {
                if (f64::from(px) + 0.5 - cx).hypot(f64::from(py) + 0.5 - cy) > size {
                    continue;
                }
                let sx = (bw - crop) / 2
                    + (((f64::from(px) + 0.5 - cx + size) / (size * 2.0) * f64::from(crop)) as i32)
                        .clamp(0, crop - 1);
                let sy = (bh - crop) / 2
                    + (((f64::from(py) + 0.5 - cy + size) / (size * 2.0) * f64::from(crop)) as i32)
                        .clamp(0, crop - 1);
                let p = avatar.get_pixel(sx as u32, sy as u32);
                self.base.blend_over_pixel(
                    px as usize,
                    py as usize,
                    Nrgba::new(p[0], p[1], p[2], p[3]),
                    255,
                );
            }
        }
    }

    fn layout_bands(&mut self, rows: usize, lines: usize) {
        let bounds = self.base.bounds();
        let mut edges = Vec::with_capacity(rows + lines + 1);
        edges.push(bounds.min_y);
        for index in 1..rows {
            edges.push(((56 + index * 72) as f64 * self.scale) as i32);
        }
        let top = overlay_peek_top(rows);
        for index in 0..lines {
            if rows > 0 || index > 0 {
                edges.push(((top + index as f64 * OVERLAY_PEEK_LINE) * self.scale) as i32);
            }
        }
        edges.push(bounds.max_y);
        self.bands.clear();
        for pair in edges.windows(2) {
            let low = pair[0].clamp(bounds.min_y, bounds.max_y);
            let high = pair[1].clamp(bounds.min_y, bounds.max_y).max(low);
            self.bands.push(OverlayBand {
                area: IntRect::new(bounds.min_x, low, bounds.max_x, high),
                alpha: 1.0,
            });
        }
    }

    fn animation_rect(
        &mut self,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        opacity: f64,
        tint: Nrgba,
    ) {
        let (left, top, right, bottom) = (
            x * self.scale,
            y * self.scale,
            (x + width) * self.scale,
            (y + height) * self.scale,
        );
        let area = IntRect::new(
            left.floor() as i32,
            top.floor() as i32,
            right.ceil() as i32,
            bottom.ceil() as i32,
        )
        .intersect(self.frame.bounds());
        for py in area.min_y..area.max_y {
            let fy = (f64::from(py + 1).min(bottom) - f64::from(py).max(top)).max(0.0);
            for px in area.min_x..area.max_x {
                let fx = (f64::from(px + 1).min(right) - f64::from(px).max(left)).max(0.0);
                self.animation_pixel(px as usize, py as usize, fx * fy * opacity, tint);
            }
        }
    }

    fn animation_pixel(&mut self, x: usize, y: usize, opacity: f64, tint: Nrgba) {
        let alpha = ((opacity * self.layer).clamp(0.0, 1.0) * 255.0) as u16;
        if alpha == 0 || x >= self.frame.width || y >= self.frame.height {
            return;
        }
        let idx = (y * self.frame.width + x) * 4;
        let channels = [
            u16::from(tint.r),
            u16::from(tint.g),
            u16::from(tint.b),
            255u16,
        ];
        for (c, &val) in channels.iter().enumerate() {
            let dst = u16::from(self.frame.pix[idx + c]);
            self.frame.pix[idx + c] = (((val * alpha + dst * (255 - alpha)) / 255) & 0xFF) as u8;
        }
    }
}

// ---------------------------------------------------------------------------
// Surface & Window Backend Traits + Controller (`gaming_overlay_*.go`)
// ---------------------------------------------------------------------------

/// Validates surface allocation bounds (`1..=2560` x `1..=4096`).
pub fn validate_overlay_surface_size(width: usize, height: usize) -> Result<(), String> {
    if width < 1
        || height < 1
        || width > OVERLAY_MAX_SURFACE_WIDTH
        || height > OVERLAY_MAX_SURFACE_HEIGHT
    {
        return Err(format!("invalid overlay surface size {width}x{height}"));
    }
    Ok(())
}

/// Platform DIB / layered-window surface backend (`gaming_overlay_surface_windows.go`).
pub trait OverlaySurfaceBackend: Send + Sync {
    fn present(&self, surface: &RgbaSurface, x: i32, y: i32, opacity: i32) -> Result<(), String>;
    fn hide(&self);
}

/// Platform window backend for the native gaming overlay.
pub trait GamingOverlayWindow: Send + Sync {
    fn update(&self, snapshot: GamingOverlaySnapshot);
    fn preview(&self, snapshot: GamingOverlaySnapshot);
    fn close(&self);
}

/// Platform factory & monitor enumerator (`gaming_overlay_other.go`,
/// `gaming_overlay_windows.go`).
pub trait GamingOverlayBackend: Send + Sync {
    fn available(&self) -> bool;
    fn monitors(&self) -> Vec<GamingOverlayMonitor>;
    fn create_window(&self) -> Result<Arc<dyn GamingOverlayWindow>, String>;
}

/// Non-Windows stub matching `gaming_overlay_other.go`.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedGamingOverlayBackend;

impl GamingOverlayBackend for UnsupportedGamingOverlayBackend {
    fn available(&self) -> bool {
        false
    }

    fn monitors(&self) -> Vec<GamingOverlayMonitor> {
        Vec::new()
    }

    fn create_window(&self) -> Result<Arc<dyn GamingOverlayWindow>, String> {
        Err("gaming overlay is available on Windows only".to_string())
    }
}

struct GamingOverlayControllerInner {
    window: Option<Arc<dyn GamingOverlayWindow>>,
    stopped: bool,
    ready: bool,
}

/// Thread-safe gaming overlay lifecycle controller (`UpdateGamingOverlay`,
/// `PreviewGamingOverlay`, `closeGamingOverlay`).
pub struct GamingOverlayController {
    backend: Arc<dyn GamingOverlayBackend>,
    inner: Mutex<GamingOverlayControllerInner>,
}

impl GamingOverlayController {
    pub fn new(backend: Arc<dyn GamingOverlayBackend>) -> Self {
        Self {
            backend,
            inner: Mutex::new(GamingOverlayControllerInner {
                window: None,
                stopped: false,
                ready: true,
            }),
        }
    }

    pub fn unsupported() -> Self {
        Self::new(Arc::new(UnsupportedGamingOverlayBackend))
    }

    pub fn set_ready(&self, ready: bool) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).ready = ready;
    }

    pub fn available(&self) -> bool {
        self.backend.available()
    }

    pub fn monitors(&self) -> Vec<GamingOverlayMonitor> {
        self.backend.monitors()
    }

    pub fn update(
        &self,
        mut snapshot: GamingOverlaySnapshot,
        settings: &Settings,
    ) -> Result<(), String> {
        snapshot.active = snapshot.active && settings.gaming_overlay;
        let normalized = overlay_presentation(snapshot, settings);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stopped || !guard.ready {
            return Ok(());
        }
        if guard.window.is_none() && normalized.active {
            guard.window = Some(self.backend.create_window()?);
        }
        if let Some(window) = &guard.window {
            window.update(normalized);
        }
        Ok(())
    }

    pub fn preview(&self, settings: Settings) -> Result<(), String> {
        let snapshot = build_gaming_overlay_preview(settings);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stopped || !guard.ready {
            return Ok(());
        }
        if guard.window.is_none() {
            guard.window = Some(self.backend.create_window()?);
        }
        if let Some(window) = &guard.window {
            window.preview(snapshot);
        }
        Ok(())
    }

    pub fn close(&self) {
        let window = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.stopped = true;
            guard.window.take()
        };
        if let Some(window) = window {
            window.close();
        }
    }
}
