//! Reusable noXa design-system widgets built on `egui`.
//!
//! ## Accessibility & Tooltip Contract (MANDATORY)
//! - Every custom widget attaches an explicit AccessKit `Role` and accessible label.
//! - **Icon-only buttons without visible text MUST attach a hover tooltip** (`on_hover_text`).
//! - **Buttons with visible text MUST NOT attach a hover tooltip.**
//! - All UI icons are painted as crisp vector paths (`Icon` + `paint_icon`) so
//!   zero glyphs depend on missing Unicode symbols in the bundled Latin fonts.

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Id, Pos2, Rect, Response, Sense, Shape, Stroke,
    StrokeKind, TextEdit, Ui, UiBuilder, Vec2, WidgetInfo, accesskit::Role, epaint::Shadow, pos2,
    vec2,
};

use crate::animations::{
    AnimationClock, MODAL_FADE_IN_SECS, ToastSlideAnim, cubic_bezier_ease, cubic_bezier_ease_out,
};
use crate::model::{PresenceStatus, ToastItem, ToastTone, safe_clamp_f32};
use crate::theme::{Theme, rgb};

/// Vector UI icon catalog painted directly via `egui::Painter` geometric paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Icon {
    WindowMinimize,
    WindowMaximize,
    WindowRestore,
    WindowClose,
    Close,
    Plus,
    ChevronLeft,
    ChevronRight,
    ChevronDown,
    ChevronUp,
    Bell,
    Lock,
    Speaker,
    SpeakerOff,
    Chart,
    Mic,
    MicOff,
    Headphones,
    HeadphonesOff,
    Camera,
    CameraOff,
    Screen,
    Disconnect,
    Hangup,
    Users,
    Bookmark,
    Pin,
    Search,
    Shield,
    Warning,
    Check,
    DoubleCheck,
    Copy,
    Reply,
    Thread,
    Attach,
    Poll,
    Emoji,
    ArrowRight,
    Home,
    Echo,
    Key,
    Settings,
    Messages,
    Hash,
    Signal,
    Refresh,
    Info,
    Download,
    Upload,
    More,
    Hand,
    Whisper,
    Keyboard,
    Crown,
    Send,
    File,
    Transfer,
    Edit,
    Trash,
    NoxaLogo,
}

impl Icon {
    /// All supported vector icons (used for exhaustive rendering tests).
    pub const ALL: &'static [Icon] = &[
        Self::WindowMinimize,
        Self::WindowMaximize,
        Self::WindowRestore,
        Self::WindowClose,
        Self::Close,
        Self::Plus,
        Self::ChevronLeft,
        Self::ChevronRight,
        Self::ChevronDown,
        Self::ChevronUp,
        Self::Bell,
        Self::Lock,
        Self::Speaker,
        Self::SpeakerOff,
        Self::Chart,
        Self::Mic,
        Self::MicOff,
        Self::Headphones,
        Self::HeadphonesOff,
        Self::Camera,
        Self::CameraOff,
        Self::Screen,
        Self::Disconnect,
        Self::Hangup,
        Self::Users,
        Self::Bookmark,
        Self::Pin,
        Self::Search,
        Self::Shield,
        Self::Warning,
        Self::Check,
        Self::DoubleCheck,
        Self::Copy,
        Self::Reply,
        Self::Thread,
        Self::Attach,
        Self::Poll,
        Self::Emoji,
        Self::ArrowRight,
        Self::Home,
        Self::Echo,
        Self::Key,
        Self::Settings,
        Self::Messages,
        Self::Hash,
        Self::Signal,
        Self::Refresh,
        Self::Info,
        Self::Download,
        Self::Upload,
        Self::More,
        Self::Hand,
        Self::Whisper,
        Self::Keyboard,
        Self::Crown,
        Self::Send,
        Self::File,
        Self::Transfer,
        Self::Edit,
        Self::Trash,
        Self::NoxaLogo,
    ];
}

/// Paint a crisp vector `Icon` inside `rect` using `egui::Painter` primitives.
pub fn paint_icon(ui: &Ui, icon: Icon, rect: Rect, color: Color32) {
    let p = ui.painter();
    let s = rect.width().min(rect.height()).max(6.0);
    let c = rect.center();
    let x0 = c.x - s * 0.5;
    let y0 = c.y - s * 0.5;
    let pt = |nx: f32, ny: f32| pos2(x0 + nx * s, y0 + ny * s);
    let sw = (s * 0.11).clamp(1.2, 2.2);
    let stroke = Stroke::new(sw, color);

    match icon {
        Icon::WindowMinimize => {
            p.line_segment([pt(0.18, 0.55), pt(0.82, 0.55)], stroke);
        }
        Icon::WindowMaximize => {
            let r = Rect::from_min_max(pt(0.18, 0.18), pt(0.82, 0.82));
            p.rect_stroke(r, CornerRadius::same(1), stroke, StrokeKind::Inside);
        }
        Icon::WindowRestore => {
            let front = Rect::from_min_max(pt(0.16, 0.30), pt(0.70, 0.84));
            p.rect_stroke(front, CornerRadius::same(1), stroke, StrokeKind::Inside);
            p.line_segment([pt(0.30, 0.30), pt(0.30, 0.16)], stroke);
            p.line_segment([pt(0.30, 0.16), pt(0.84, 0.16)], stroke);
            p.line_segment([pt(0.84, 0.16), pt(0.84, 0.70)], stroke);
            p.line_segment([pt(0.84, 0.70), pt(0.70, 0.70)], stroke);
        }
        Icon::WindowClose | Icon::Close => {
            p.line_segment([pt(0.22, 0.22), pt(0.78, 0.78)], stroke);
            p.line_segment([pt(0.78, 0.22), pt(0.22, 0.78)], stroke);
        }
        Icon::Disconnect | Icon::Hangup => {
            // Downward-curving hangup phone handset matching Go voice dock.
            p.add(Shape::line(
                vec![
                    pt(0.14, 0.62),
                    pt(0.22, 0.44),
                    pt(0.38, 0.36),
                    pt(0.62, 0.36),
                    pt(0.78, 0.44),
                    pt(0.86, 0.62),
                ],
                Stroke::new((sw * 1.15).clamp(1.5, 2.6), color),
            ));
            p.rect_filled(
                Rect::from_min_max(pt(0.12, 0.56), pt(0.30, 0.70)),
                CornerRadius::same(2),
                color,
            );
            p.rect_filled(
                Rect::from_min_max(pt(0.70, 0.56), pt(0.88, 0.70)),
                CornerRadius::same(2),
                color,
            );
        }
        Icon::Plus => {
            p.line_segment([pt(0.50, 0.18), pt(0.50, 0.82)], stroke);
            p.line_segment([pt(0.18, 0.50), pt(0.82, 0.50)], stroke);
        }
        Icon::ChevronLeft => {
            p.add(egui::Shape::line(
                vec![pt(0.66, 0.22), pt(0.34, 0.50), pt(0.66, 0.78)],
                stroke,
            ));
        }
        Icon::ChevronRight => {
            p.add(egui::Shape::line(
                vec![pt(0.34, 0.22), pt(0.66, 0.50), pt(0.34, 0.78)],
                stroke,
            ));
        }
        Icon::ChevronDown => {
            p.add(egui::Shape::line(
                vec![pt(0.22, 0.34), pt(0.50, 0.66), pt(0.78, 0.34)],
                stroke,
            ));
        }
        Icon::ChevronUp => {
            p.add(egui::Shape::line(
                vec![pt(0.22, 0.66), pt(0.50, 0.34), pt(0.78, 0.66)],
                stroke,
            ));
        }
        Icon::Bell => {
            p.add(egui::Shape::line(
                vec![
                    pt(0.20, 0.72),
                    pt(0.28, 0.56),
                    pt(0.28, 0.38),
                    pt(0.38, 0.22),
                    pt(0.62, 0.22),
                    pt(0.72, 0.38),
                    pt(0.72, 0.56),
                    pt(0.80, 0.72),
                    pt(0.20, 0.72),
                ],
                stroke,
            ));
            p.line_segment([pt(0.50, 0.12), pt(0.50, 0.22)], stroke);
            p.circle_filled(pt(0.50, 0.82), (s * 0.08).max(1.2), color);
        }
        Icon::Lock => {
            let body = Rect::from_min_max(pt(0.22, 0.46), pt(0.78, 0.88));
            p.rect_stroke(body, CornerRadius::same(2), stroke, StrokeKind::Inside);
            p.add(egui::Shape::line(
                vec![
                    pt(0.32, 0.46),
                    pt(0.32, 0.28),
                    pt(0.42, 0.16),
                    pt(0.58, 0.16),
                    pt(0.68, 0.28),
                    pt(0.68, 0.46),
                ],
                stroke,
            ));
        }
        Icon::Speaker | Icon::SpeakerOff => {
            p.add(egui::Shape::closed_line(
                vec![
                    pt(0.14, 0.38),
                    pt(0.34, 0.38),
                    pt(0.56, 0.20),
                    pt(0.56, 0.80),
                    pt(0.34, 0.62),
                    pt(0.14, 0.62),
                ],
                stroke,
            ));
            if icon == Icon::Speaker {
                p.add(egui::Shape::line(
                    vec![pt(0.68, 0.34), pt(0.76, 0.50), pt(0.68, 0.66)],
                    stroke,
                ));
                p.add(egui::Shape::line(
                    vec![pt(0.80, 0.24), pt(0.90, 0.50), pt(0.80, 0.76)],
                    stroke,
                ));
            } else {
                p.line_segment([pt(0.66, 0.34), pt(0.88, 0.66)], stroke);
                p.line_segment([pt(0.88, 0.34), pt(0.66, 0.66)], stroke);
            }
        }
        Icon::Chart => {
            let bw = (s * 0.14).max(2.0);
            p.rect_filled(
                Rect::from_min_max(pt(0.18, 0.56), pos2(x0 + 0.18 * s + bw, y0 + 0.84 * s)),
                CornerRadius::same(1),
                color,
            );
            p.rect_filled(
                Rect::from_min_max(pt(0.43, 0.34), pos2(x0 + 0.43 * s + bw, y0 + 0.84 * s)),
                CornerRadius::same(1),
                color,
            );
            p.rect_filled(
                Rect::from_min_max(pt(0.68, 0.18), pos2(x0 + 0.68 * s + bw, y0 + 0.84 * s)),
                CornerRadius::same(1),
                color,
            );
        }
        Icon::Mic | Icon::MicOff => {
            let capsule = Rect::from_min_max(pt(0.36, 0.14), pt(0.64, 0.56));
            p.rect_stroke(
                capsule,
                CornerRadius::same((s * 0.14) as u8),
                stroke,
                StrokeKind::Inside,
            );
            p.add(egui::Shape::line(
                vec![
                    pt(0.24, 0.48),
                    pt(0.28, 0.64),
                    pt(0.42, 0.72),
                    pt(0.58, 0.72),
                    pt(0.72, 0.64),
                    pt(0.76, 0.48),
                ],
                stroke,
            ));
            p.line_segment([pt(0.50, 0.72), pt(0.50, 0.88)], stroke);
            p.line_segment([pt(0.34, 0.88), pt(0.66, 0.88)], stroke);
            if icon == Icon::MicOff {
                p.line_segment([pt(0.16, 0.16), pt(0.84, 0.84)], stroke);
            }
        }
        Icon::Headphones | Icon::HeadphonesOff => {
            p.add(egui::Shape::line(
                vec![
                    pt(0.20, 0.58),
                    pt(0.20, 0.38),
                    pt(0.34, 0.20),
                    pt(0.66, 0.20),
                    pt(0.80, 0.38),
                    pt(0.80, 0.58),
                ],
                stroke,
            ));
            p.rect_stroke(
                Rect::from_min_max(pt(0.14, 0.54), pt(0.32, 0.82)),
                CornerRadius::same(2),
                stroke,
                StrokeKind::Inside,
            );
            p.rect_stroke(
                Rect::from_min_max(pt(0.68, 0.54), pt(0.86, 0.82)),
                CornerRadius::same(2),
                stroke,
                StrokeKind::Inside,
            );
            if icon == Icon::HeadphonesOff {
                p.line_segment([pt(0.14, 0.16), pt(0.86, 0.86)], stroke);
            }
        }
        Icon::Camera | Icon::CameraOff => {
            let body = Rect::from_min_max(pt(0.12, 0.26), pt(0.66, 0.74));
            p.rect_stroke(body, CornerRadius::same(2), stroke, StrokeKind::Inside);
            p.add(egui::Shape::closed_line(
                vec![
                    pt(0.66, 0.42),
                    pt(0.88, 0.28),
                    pt(0.88, 0.72),
                    pt(0.66, 0.58),
                ],
                stroke,
            ));
            if icon == Icon::CameraOff {
                p.line_segment([pt(0.14, 0.16), pt(0.86, 0.84)], stroke);
            }
        }
        Icon::Screen => {
            let frame = Rect::from_min_max(pt(0.12, 0.18), pt(0.88, 0.68));
            p.rect_stroke(frame, CornerRadius::same(2), stroke, StrokeKind::Inside);
            p.line_segment([pt(0.50, 0.68), pt(0.50, 0.84)], stroke);
            p.line_segment([pt(0.30, 0.84), pt(0.70, 0.84)], stroke);
        }
        Icon::Users => {
            p.circle_stroke(pt(0.38, 0.34), s * 0.14, stroke);
            p.add(egui::Shape::line(
                vec![
                    pt(0.14, 0.80),
                    pt(0.22, 0.60),
                    pt(0.54, 0.60),
                    pt(0.62, 0.80),
                ],
                stroke,
            ));
            p.circle_stroke(pt(0.68, 0.38), s * 0.11, stroke);
            p.add(egui::Shape::line(
                vec![pt(0.64, 0.62), pt(0.80, 0.62), pt(0.88, 0.80)],
                stroke,
            ));
        }
        Icon::Bookmark => {
            p.add(egui::Shape::closed_line(
                vec![
                    pt(0.24, 0.16),
                    pt(0.76, 0.16),
                    pt(0.76, 0.86),
                    pt(0.50, 0.66),
                    pt(0.24, 0.86),
                ],
                stroke,
            ));
        }
        Icon::Pin => {
            p.add(egui::Shape::closed_line(
                vec![
                    pt(0.32, 0.16),
                    pt(0.68, 0.16),
                    pt(0.62, 0.44),
                    pt(0.76, 0.56),
                    pt(0.24, 0.56),
                    pt(0.38, 0.44),
                ],
                stroke,
            ));
            p.line_segment([pt(0.50, 0.56), pt(0.50, 0.88)], stroke);
        }
        Icon::Search => {
            p.circle_stroke(pt(0.43, 0.43), s * 0.25, stroke);
            p.line_segment([pt(0.62, 0.62), pt(0.86, 0.86)], stroke);
        }
        Icon::Shield => {
            p.add(egui::Shape::closed_line(
                vec![
                    pt(0.50, 0.14),
                    pt(0.82, 0.26),
                    pt(0.76, 0.62),
                    pt(0.50, 0.88),
                    pt(0.24, 0.62),
                    pt(0.18, 0.26),
                ],
                stroke,
            ));
            p.add(egui::Shape::line(
                vec![pt(0.36, 0.50), pt(0.46, 0.62), pt(0.66, 0.38)],
                stroke,
            ));
        }
        Icon::Warning => {
            p.add(egui::Shape::closed_line(
                vec![pt(0.50, 0.14), pt(0.88, 0.84), pt(0.12, 0.84)],
                stroke,
            ));
            p.line_segment([pt(0.50, 0.38), pt(0.50, 0.62)], stroke);
            p.circle_filled(pt(0.50, 0.74), (s * 0.06).max(1.1), color);
        }
        Icon::Check => {
            p.add(egui::Shape::line(
                vec![pt(0.18, 0.54), pt(0.42, 0.76), pt(0.84, 0.26)],
                stroke,
            ));
        }
        Icon::DoubleCheck => {
            p.add(egui::Shape::line(
                vec![pt(0.10, 0.54), pt(0.30, 0.74), pt(0.64, 0.28)],
                stroke,
            ));
            p.add(egui::Shape::line(
                vec![pt(0.38, 0.54), pt(0.56, 0.74), pt(0.90, 0.28)],
                stroke,
            ));
        }
        Icon::Copy => {
            let back = Rect::from_min_max(pt(0.32, 0.14), pt(0.84, 0.68));
            let front = Rect::from_min_max(pt(0.16, 0.32), pt(0.68, 0.86));
            p.rect_stroke(back, CornerRadius::same(2), stroke, StrokeKind::Inside);
            p.rect_stroke(front, CornerRadius::same(2), stroke, StrokeKind::Inside);
        }
        Icon::Reply => {
            p.add(egui::Shape::line(
                vec![pt(0.40, 0.24), pt(0.16, 0.46), pt(0.40, 0.68)],
                stroke,
            ));
            p.add(egui::Shape::line(
                vec![
                    pt(0.18, 0.46),
                    pt(0.66, 0.46),
                    pt(0.82, 0.60),
                    pt(0.82, 0.78),
                ],
                stroke,
            ));
        }
        Icon::Thread => {
            let bubble = Rect::from_min_max(pt(0.14, 0.18), pt(0.86, 0.68));
            p.rect_stroke(bubble, CornerRadius::same(3), stroke, StrokeKind::Inside);
            p.add(egui::Shape::line(
                vec![pt(0.30, 0.68), pt(0.24, 0.86), pt(0.48, 0.68)],
                stroke,
            ));
        }
        Icon::Attach => {
            p.add(egui::Shape::line(
                vec![
                    pt(0.64, 0.26),
                    pt(0.34, 0.56),
                    pt(0.34, 0.72),
                    pt(0.48, 0.78),
                    pt(0.82, 0.44),
                    pt(0.82, 0.24),
                    pt(0.64, 0.16),
                    pt(0.22, 0.58),
                ],
                stroke,
            ));
        }
        Icon::Poll => {
            let r = Rect::from_min_max(pt(0.16, 0.18), pt(0.84, 0.82));
            p.rect_stroke(r, CornerRadius::same(2), stroke, StrokeKind::Inside);
            p.line_segment([pt(0.28, 0.36), pt(0.72, 0.36)], stroke);
            p.line_segment([pt(0.28, 0.52), pt(0.58, 0.52)], stroke);
            p.line_segment([pt(0.28, 0.68), pt(0.66, 0.68)], stroke);
        }
        Icon::Emoji => {
            p.circle_stroke(c, s * 0.36, stroke);
            let eye_r = (s * 0.05).max(1.0);
            p.circle_filled(pt(0.38, 0.42), eye_r, color);
            p.circle_filled(pt(0.62, 0.42), eye_r, color);
            p.add(egui::Shape::line(
                vec![
                    pt(0.34, 0.60),
                    pt(0.44, 0.68),
                    pt(0.56, 0.68),
                    pt(0.66, 0.60),
                ],
                stroke,
            ));
        }
        Icon::ArrowRight => {
            p.line_segment([pt(0.16, 0.50), pt(0.82, 0.50)], stroke);
            p.add(egui::Shape::line(
                vec![pt(0.58, 0.26), pt(0.82, 0.50), pt(0.58, 0.74)],
                stroke,
            ));
        }
        Icon::Home => {
            p.add(Shape::line(
                vec![pt(0.14, 0.48), pt(0.50, 0.16), pt(0.86, 0.48)],
                stroke,
            ));
            p.add(Shape::line(
                vec![
                    pt(0.24, 0.44),
                    pt(0.24, 0.84),
                    pt(0.76, 0.84),
                    pt(0.76, 0.44),
                ],
                stroke,
            ));
            p.rect_stroke(
                Rect::from_min_max(pt(0.42, 0.58), pt(0.58, 0.84)),
                CornerRadius::same(1),
                stroke,
                StrokeKind::Inside,
            );
        }
        Icon::Echo => {
            p.circle_filled(pt(0.50, 0.50), (s * 0.09).max(1.4), color);
            for r_frac in [0.22_f32, 0.36] {
                let mut left_arc = Vec::with_capacity(9);
                let mut right_arc = Vec::with_capacity(9);
                for k in 0..=8 {
                    let a = -0.85 + (k as f32 / 8.0) * 1.7;
                    right_arc.push(pos2(c.x + a.cos() * s * r_frac, c.y + a.sin() * s * r_frac));
                    left_arc.push(pos2(c.x - a.cos() * s * r_frac, c.y + a.sin() * s * r_frac));
                }
                p.add(Shape::line(right_arc, stroke));
                p.add(Shape::line(left_arc, stroke));
            }
        }
        Icon::Key => {
            p.circle_stroke(pt(0.32, 0.50), s * 0.18, stroke);
            p.line_segment([pt(0.50, 0.50), pt(0.86, 0.50)], stroke);
            p.line_segment([pt(0.72, 0.50), pt(0.72, 0.68)], stroke);
            p.line_segment([pt(0.84, 0.50), pt(0.84, 0.64)], stroke);
        }
        Icon::Settings => {
            p.circle_stroke(c, s * 0.15, stroke);
            p.circle_stroke(c, s * 0.30, stroke);
            for i in 0..8 {
                let a = (i as f32) * std::f32::consts::FRAC_PI_4;
                p.line_segment(
                    [
                        pos2(c.x + a.cos() * s * 0.30, c.y + a.sin() * s * 0.30),
                        pos2(c.x + a.cos() * s * 0.42, c.y + a.sin() * s * 0.42),
                    ],
                    stroke,
                );
            }
        }
        Icon::Messages => {
            p.add(Shape::closed_line(
                vec![
                    pt(0.14, 0.20),
                    pt(0.86, 0.20),
                    pt(0.86, 0.68),
                    pt(0.44, 0.68),
                    pt(0.24, 0.84),
                    pt(0.24, 0.68),
                    pt(0.14, 0.68),
                ],
                stroke,
            ));
            p.line_segment([pt(0.30, 0.38), pt(0.70, 0.38)], stroke);
            p.line_segment([pt(0.30, 0.52), pt(0.58, 0.52)], stroke);
        }
        Icon::Hash => {
            p.line_segment([pt(0.36, 0.18), pt(0.28, 0.82)], stroke);
            p.line_segment([pt(0.72, 0.18), pt(0.64, 0.82)], stroke);
            p.line_segment([pt(0.18, 0.38), pt(0.84, 0.38)], stroke);
            p.line_segment([pt(0.16, 0.62), pt(0.82, 0.62)], stroke);
        }
        Icon::Signal => {
            let bw = (s * 0.12).max(1.8);
            for (nx, top) in [(0.16, 0.66), (0.37, 0.50), (0.58, 0.34), (0.79, 0.18)] {
                p.rect_filled(
                    Rect::from_min_max(pt(nx, top), pos2(x0 + nx * s + bw, y0 + 0.84 * s)),
                    CornerRadius::same(1),
                    color,
                );
            }
        }
        Icon::Refresh => {
            let mut arc = Vec::with_capacity(18);
            for k in 0..=16 {
                let a = -std::f32::consts::FRAC_PI_2 + (k as f32 / 16.0) * 4.8;
                arc.push(pos2(c.x + a.cos() * s * 0.32, c.y + a.sin() * s * 0.32));
            }
            p.add(Shape::line(arc, stroke));
            p.add(Shape::line(
                vec![pt(0.50, 0.10), pt(0.68, 0.20), pt(0.52, 0.32)],
                stroke,
            ));
        }
        Icon::Info => {
            p.circle_stroke(c, s * 0.38, stroke);
            p.circle_filled(pt(0.50, 0.32), (s * 0.06).max(1.1), color);
            p.line_segment([pt(0.50, 0.45), pt(0.50, 0.72)], stroke);
        }
        Icon::Download => {
            p.line_segment([pt(0.50, 0.16), pt(0.50, 0.66)], stroke);
            p.add(Shape::line(
                vec![pt(0.28, 0.46), pt(0.50, 0.68), pt(0.72, 0.46)],
                stroke,
            ));
            p.add(Shape::line(
                vec![
                    pt(0.18, 0.70),
                    pt(0.18, 0.84),
                    pt(0.82, 0.84),
                    pt(0.82, 0.70),
                ],
                stroke,
            ));
        }
        Icon::Upload => {
            p.line_segment([pt(0.50, 0.68), pt(0.50, 0.18)], stroke);
            p.add(Shape::line(
                vec![pt(0.28, 0.38), pt(0.50, 0.16), pt(0.72, 0.38)],
                stroke,
            ));
            p.add(Shape::line(
                vec![
                    pt(0.18, 0.70),
                    pt(0.18, 0.84),
                    pt(0.82, 0.84),
                    pt(0.82, 0.70),
                ],
                stroke,
            ));
        }
        Icon::More => {
            let r = (s * 0.08).max(1.3);
            p.circle_filled(pt(0.24, 0.50), r, color);
            p.circle_filled(pt(0.50, 0.50), r, color);
            p.circle_filled(pt(0.76, 0.50), r, color);
        }
        Icon::Hand => {
            p.add(Shape::line(
                vec![
                    pt(0.26, 0.52),
                    pt(0.26, 0.28),
                    pt(0.38, 0.28),
                    pt(0.38, 0.48),
                    pt(0.38, 0.18),
                    pt(0.50, 0.18),
                    pt(0.50, 0.48),
                    pt(0.50, 0.22),
                    pt(0.62, 0.22),
                    pt(0.62, 0.50),
                    pt(0.74, 0.36),
                    pt(0.80, 0.46),
                    pt(0.70, 0.74),
                    pt(0.56, 0.84),
                    pt(0.34, 0.84),
                    pt(0.26, 0.68),
                    pt(0.26, 0.52),
                ],
                stroke,
            ));
        }
        Icon::Whisper => {
            p.circle_stroke(pt(0.34, 0.40), s * 0.16, stroke);
            p.add(Shape::line(
                vec![pt(0.14, 0.80), pt(0.24, 0.62), pt(0.46, 0.62)],
                stroke,
            ));
            p.add(Shape::line(
                vec![pt(0.62, 0.36), pt(0.70, 0.48), pt(0.62, 0.60)],
                stroke,
            ));
            p.add(Shape::line(
                vec![pt(0.74, 0.28), pt(0.86, 0.48), pt(0.74, 0.68)],
                stroke,
            ));
        }
        Icon::Keyboard => {
            let body = Rect::from_min_max(pt(0.12, 0.28), pt(0.88, 0.74));
            p.rect_stroke(body, CornerRadius::same(2), stroke, StrokeKind::Inside);
            for kx in [0.24, 0.40, 0.56, 0.72] {
                p.circle_filled(pt(kx, 0.44), (s * 0.04).max(1.0), color);
            }
            p.line_segment([pt(0.28, 0.60), pt(0.72, 0.60)], stroke);
        }
        Icon::Crown => {
            p.add(Shape::closed_line(
                vec![
                    pt(0.14, 0.74),
                    pt(0.18, 0.32),
                    pt(0.36, 0.50),
                    pt(0.50, 0.24),
                    pt(0.64, 0.50),
                    pt(0.82, 0.32),
                    pt(0.86, 0.74),
                ],
                stroke,
            ));
        }
        Icon::Send => {
            p.add(Shape::closed_line(
                vec![
                    pt(0.14, 0.20),
                    pt(0.88, 0.50),
                    pt(0.14, 0.80),
                    pt(0.28, 0.50),
                ],
                stroke,
            ));
            p.line_segment([pt(0.28, 0.50), pt(0.56, 0.50)], stroke);
        }
        Icon::File => {
            p.add(Shape::closed_line(
                vec![
                    pt(0.24, 0.14),
                    pt(0.58, 0.14),
                    pt(0.78, 0.34),
                    pt(0.78, 0.86),
                    pt(0.24, 0.86),
                ],
                stroke,
            ));
            p.line_segment([pt(0.58, 0.14), pt(0.58, 0.34)], stroke);
            p.line_segment([pt(0.58, 0.34), pt(0.78, 0.34)], stroke);
        }
        Icon::Transfer => {
            p.line_segment([pt(0.32, 0.20), pt(0.32, 0.80)], stroke);
            p.line_segment([pt(0.18, 0.66), pt(0.32, 0.80)], stroke);
            p.line_segment([pt(0.46, 0.66), pt(0.32, 0.80)], stroke);
            p.line_segment([pt(0.68, 0.80), pt(0.68, 0.20)], stroke);
            p.line_segment([pt(0.54, 0.34), pt(0.68, 0.20)], stroke);
            p.line_segment([pt(0.82, 0.34), pt(0.68, 0.20)], stroke);
        }
        Icon::Edit => {
            p.line_segment([pt(0.20, 0.80), pt(0.34, 0.76)], stroke);
            p.line_segment([pt(0.34, 0.76), pt(0.80, 0.30)], stroke);
            p.line_segment([pt(0.80, 0.30), pt(0.70, 0.20)], stroke);
            p.line_segment([pt(0.70, 0.20), pt(0.24, 0.66)], stroke);
            p.line_segment([pt(0.24, 0.66), pt(0.20, 0.80)], stroke);
        }
        Icon::Trash => {
            p.line_segment([pt(0.18, 0.28), pt(0.82, 0.28)], stroke);
            p.line_segment([pt(0.36, 0.16), pt(0.64, 0.16)], stroke);
            p.add(Shape::closed_line(
                vec![
                    pt(0.26, 0.28),
                    pt(0.74, 0.28),
                    pt(0.68, 0.86),
                    pt(0.32, 0.86),
                ],
                stroke,
            ));
        }
        Icon::NoxaLogo => {
            paint_noxa_logo_mark(p, rect, color);
        }
    }
}

/// Paint the original embedded `icon-192.png` brand artwork into `rect` using a
/// cached `egui::TextureHandle` (falling back to [`paint_noxa_logo_mark`] only if
/// decoding fails).
pub fn paint_noxa_logo_image(ui: &Ui, rect: Rect, fallback_accent: Color32) {
    let cache_id = Id::unique("noxa-brand-logo-192-tex");
    let cached: Option<egui::TextureHandle> = ui.ctx().data(|d| d.get_temp(cache_id));
    let tex = if let Some(t) = cached {
        Some(t)
    } else if let Some((w, h, rgba)) = noxa_client::embedded_brand_logo_rgba() {
        let img = egui::ColorImage::from_rgba_unmultiplied([*w as usize, *h as usize], rgba);
        let handle =
            ui.ctx()
                .load_texture("noxa-brand-logo-192", img, egui::TextureOptions::LINEAR);
        ui.ctx()
            .data_mut(|d| d.insert_temp(cache_id, handle.clone()));
        Some(handle)
    } else {
        None
    };

    if let Some(handle) = tex {
        ui.painter().image(
            handle.id(),
            rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        paint_noxa_logo_mark(ui.painter(), rect, fallback_accent);
    }
}

/// Paint the vector circular cyan `(X)` voice-bar logo mark matching
/// `client/frontend/public/branding/logo.png` and `icon-192.png`.
pub fn paint_noxa_logo_mark(painter: &egui::Painter, rect: Rect, accent: Color32) {
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.5;
    let ring_color = accent.lerp_to_gamma(rgb(0x18a7c4), 0.25);

    painter.circle_stroke(
        c,
        r - 1.5,
        Stroke::new((r * 0.095).clamp(2.0, 3.2), ring_color),
    );

    let bar_w = (r * 0.075).clamp(1.8, 2.6);
    let bars: &[(f32, f32)] = &[
        (0.32, 0.06),
        (0.42, 0.17),
        (0.52, 0.25),
        (0.62, 0.34),
        (0.72, 0.19),
        (0.81, 0.11),
        (0.89, 0.045),
    ];
    for &(nx, nh) in bars {
        let h = (nh * r).max(bar_w * 0.5);
        let col = accent.lerp_to_gamma(rgb(0x1398bb), (nx - 0.3).clamp(0.0, 0.7) * 0.55);
        for sign in [-1.0_f32, 1.0_f32] {
            let bx = c.x + sign * nx * r;
            let bar_rect = Rect::from_center_size(pos2(bx, c.y), vec2(bar_w, h * 2.0));
            painter.rect_filled(
                bar_rect,
                CornerRadius::same((bar_w * 0.5).ceil() as u8),
                col,
            );
        }
    }

    let x_half_w = r * 0.42;
    let x_half_h = r * 0.46;
    let arm_w = r * 0.17;
    let arm1 = vec![
        pos2(c.x - x_half_w, c.y - x_half_h),
        pos2(c.x - x_half_w + arm_w, c.y - x_half_h),
        pos2(c.x + x_half_w, c.y + x_half_h),
        pos2(c.x + x_half_w - arm_w, c.y + x_half_h),
    ];
    let arm2 = vec![
        pos2(c.x + x_half_w - arm_w, c.y - x_half_h),
        pos2(c.x + x_half_w, c.y - x_half_h),
        pos2(c.x - x_half_w + arm_w, c.y + x_half_h),
        pos2(c.x - x_half_w, c.y + x_half_h),
    ];
    let x_fill = accent.lerp_to_gamma(rgb(0x28bfd4), 0.18);
    painter.add(Shape::convex_polygon(arm1, x_fill, Stroke::NONE));
    painter.add(Shape::convex_polygon(arm2, x_fill, Stroke::NONE));
}

/// Allocate and paint an inline non-interactive vector icon.
pub fn inline_icon(ui: &mut Ui, icon: Icon, size: f32, color: Color32) -> Response {
    let size = safe_clamp_f32(size, 8.0, 64.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if ui.is_rect_visible(rect) {
        paint_icon(ui, icon, rect, color);
    }
    resp
}

/// Paint a standard 2px keyboard focus ring around a focused custom widget.
fn paint_focus_ring(ui: &Ui, theme: &Theme, rect: Rect, radius: u8) {
    ui.painter().rect_stroke(
        rect.expand(1.0),
        CornerRadius::same(radius.saturating_add(1)),
        Stroke::new(2.0, theme.colors.border_accent),
        StrokeKind::Outside,
    );
}

/// Visual emphasis variant for text buttons.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    #[default]
    Secondary,
    Ghost,
    Danger,
}

/// Visual tone for status badges and pills.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum BadgeTone {
    #[default]
    Neutral,
    Accent,
    Success,
    Warn,
    Danger,
    Live,
}

/// One entry in a contextual menu popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMenuItem {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub danger: bool,
}

/// Wrap a UI section in an explicit AccessKit landmark region (`Role` + label).
pub fn named_region<R>(
    ui: &mut Ui,
    salt: impl egui::AsIdSalt,
    role: Role,
    label: &str,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let builder = UiBuilder::new()
        .id_salt(salt)
        .accessibility_role(role)
        .accessibility_label(label);
    ui.scope_builder(builder, add_contents).inner
}

/// Paint a themed card surface with 1px inside border.
pub fn paint_card(ui: &Ui, rect: Rect, radius: u8, fill: Color32, border: Color32) {
    ui.painter().rect(
        rect,
        CornerRadius::same(radius),
        fill,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
}

/// Paint a soft circular glow shadow (used for online/latency dots and speaking halos).
pub fn paint_glow(ui: &Ui, center: Pos2, radius: f32, blur: u8, color: Color32) {
    let radius = safe_clamp_f32(radius, 0.0, 255.0);
    if radius <= 0.0 {
        return;
    }
    let shadow = Shadow {
        offset: [0, 0],
        blur,
        spread: 0,
        color,
    };
    ui.painter().add(shadow.as_shape(
        Rect::from_center_size(center, Vec2::splat(radius * 2.0)),
        radius as u8,
    ));
}

/// Text button with visible text.
///
/// Per noXa's UI rules, buttons with visible text MUST NOT attach hover tooltips.
pub fn button(ui: &mut Ui, theme: &Theme, label: &str, variant: ButtonVariant) -> Response {
    button_enabled(ui, theme, label, variant, true)
}

/// Text button with explicit enabled state and NO hover tooltip.
pub fn button_enabled(
    ui: &mut Ui,
    theme: &Theme,
    label: &str,
    variant: ButtonVariant,
    enabled: bool,
) -> Response {
    button_internal(
        ui,
        theme,
        label,
        variant,
        enabled,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    )
}

/// Push-and-hold text button using `Sense::click_and_drag()` (for Push-to-Talk).
///
/// Per noXa's UI rules, buttons with visible text MUST NOT attach hover tooltips.
pub fn hold_button_enabled(
    ui: &mut Ui,
    theme: &Theme,
    label: &str,
    variant: ButtonVariant,
    enabled: bool,
) -> Response {
    button_internal(
        ui,
        theme,
        label,
        variant,
        enabled,
        if enabled {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        },
    )
}

fn button_internal(
    ui: &mut Ui,
    theme: &Theme,
    label: &str,
    variant: ButtonVariant,
    enabled: bool,
    sense: Sense,
) -> Response {
    let c = &theme.colors;
    let (fill, text_color, border) = match variant {
        ButtonVariant::Primary => (c.accent, c.on_accent, c.accent),
        ButtonVariant::Secondary => (c.bg_panel, c.text, c.border),
        ButtonVariant::Ghost => (Color32::TRANSPARENT, c.text_dim, Color32::TRANSPARENT),
        ButtonVariant::Danger => (c.danger.gamma_multiply(0.16), c.danger, c.danger),
    };

    let font = if matches!(variant, ButtonVariant::Primary) {
        theme.typography.semibold_font(theme.typography.body)
    } else {
        theme.typography.body_font(theme.typography.body)
    };
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        font,
        if enabled { text_color } else { c.text_faint },
    );
    let desired = vec2(
        (galley.size().x + theme.spacing.lg * 2.0).max(52.0),
        (galley.size().y + theme.spacing.sm * 2.0).max(32.0),
    );
    let (rect, resp) = ui.allocate_exact_size(desired, sense);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));

    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        let bg = if !enabled {
            fill.gamma_multiply(0.55)
        } else if hovered {
            match variant {
                ButtonVariant::Primary => c.accent.lerp_to_gamma(Color32::WHITE, 0.12),
                ButtonVariant::Secondary => c.bg_hover,
                ButtonVariant::Ghost => c.bg_hover,
                ButtonVariant::Danger => c.danger.gamma_multiply(0.28),
            }
        } else {
            fill
        };
        let stroke = if hovered && variant != ButtonVariant::Ghost {
            Stroke::new(1.0, c.border_accent)
        } else {
            Stroke::new(1.0, border)
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(theme.radius.sm),
            bg,
            stroke,
            StrokeKind::Inside,
        );
        if enabled && resp.has_focus() {
            paint_focus_ring(ui, theme, rect, theme.radius.sm);
        }
        let text_pos = Align2::CENTER_CENTER
            .align_size_within_rect(galley.size(), rect)
            .min;
        ui.painter().galley(text_pos, galley, text_color);
    }

    // Intentionally NO `.on_hover_text(...)` on buttons with visible text.
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Icon-only button without visible text.
///
/// ALWAYS attaches an explicit AccessKit `Role::Button` label AND a hover tooltip.
pub fn icon_button(
    ui: &mut Ui,
    theme: &Theme,
    icon: Icon,
    tooltip: &str,
    active: bool,
    danger: bool,
) -> Response {
    icon_button_sized(ui, theme, icon, tooltip, vec2(32.0, 32.0), active, danger)
}

/// Sized icon-only button without visible text (ALWAYS attaches a hover tooltip).
pub fn icon_button_sized(
    ui: &mut Ui,
    theme: &Theme,
    icon: Icon,
    tooltip: &str,
    size: Vec2,
    active: bool,
    danger: bool,
) -> Response {
    icon_button_sized_visible(ui, theme, icon, tooltip, size, active, danger, true)
}

/// Internal variant allowing subtle/hidden idle painting while remaining keyboard-focusable.
#[allow(clippy::too_many_arguments)]
pub(crate) fn icon_button_sized_visible(
    ui: &mut Ui,
    theme: &Theme,
    icon: Icon,
    tooltip: &str,
    size: Vec2,
    active: bool,
    danger: bool,
    visible: bool,
) -> Response {
    let c = &theme.colors;
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, tooltip));

    if ui.is_rect_visible(rect) && (visible || resp.hovered() || resp.has_focus()) {
        let hovered = resp.hovered();
        let fill = if danger && hovered {
            c.danger.gamma_multiply(0.24)
        } else if active {
            c.accent_dim
        } else if hovered {
            c.bg_hover
        } else {
            Color32::TRANSPARENT
        };
        let border = if active {
            c.border_accent
        } else if hovered {
            c.border
        } else {
            Color32::TRANSPARENT
        };
        let fg = if danger {
            c.danger
        } else if active {
            c.accent
        } else if hovered {
            c.text
        } else {
            c.text_dim
        };

        ui.painter().rect(
            rect,
            CornerRadius::same(theme.radius.sm),
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            paint_focus_ring(ui, theme, rect, theme.radius.sm);
        }
        let icon_side = (size.x.min(size.y) * 0.56).clamp(11.0, 20.0);
        let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(icon_side));
        paint_icon(ui, icon, icon_rect, fg);
    }

    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip)
}

/// Bordered voice-dock icon button matching Go `workspace.css`:
/// - Idle: transparent fill, 1px `border`, crisp `text` icon
/// - Active (on): `accent_dim` fill, `border_accent`, `accent` icon
/// - Danger (muted / deafened): 12% danger fill (20% hover), `danger` border & icon
///
/// Icon-only -> ALWAYS attaches a hover tooltip and AccessKit `Role::Button` label.
#[allow(clippy::too_many_arguments)]
pub fn icon_button_dock(
    ui: &mut Ui,
    theme: &Theme,
    icon: Icon,
    tooltip: &str,
    size: Vec2,
    active: bool,
    danger: bool,
) -> Response {
    let c = &theme.colors;
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, tooltip));

    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if danger {
            c.danger.gamma_multiply(if hovered { 0.20 } else { 0.12 })
        } else if active {
            c.accent_dim
        } else if hovered {
            c.bg_hover
        } else {
            Color32::TRANSPARENT
        };
        let border = if danger {
            c.danger
        } else if active {
            c.border_accent
        } else if hovered {
            c.text_faint
        } else {
            c.border
        };
        let fg = if danger {
            c.danger
        } else if active {
            c.accent
        } else {
            c.text
        };

        ui.painter().rect(
            rect,
            CornerRadius::same(theme.radius.sm),
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            paint_focus_ring(ui, theme, rect, theme.radius.sm);
        }
        let icon_side = (size.x.min(size.y) * 0.58).clamp(14.0, 20.0);
        let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(icon_side));
        paint_icon(ui, icon, icon_rect, fg);
    }

    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip)
}

/// Frameless top-bar window control button (Minimize / Maximize / Restore / Close)
/// sized to match the full bar height (`36px` on login caption, `44px` on workspace).
///
/// Icon-only -> ALWAYS attaches a hover tooltip and AccessKit `Role::Button` label.
pub fn window_control_button(
    ui: &mut Ui,
    theme: &Theme,
    icon: Icon,
    tooltip: &str,
    is_close: bool,
) -> Response {
    window_control_button_sized(
        ui,
        theme,
        icon,
        tooltip,
        is_close,
        theme.spacing.top_bar_height,
    )
}

/// Frameless top-bar window control button with explicit bar height.
pub fn window_control_button_sized(
    ui: &mut Ui,
    theme: &Theme,
    icon: Icon,
    tooltip: &str,
    is_close: bool,
    height: f32,
) -> Response {
    let c = &theme.colors;
    let h = safe_clamp_f32(height, 28.0, 64.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(42.0, h), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, tooltip));

    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let pressed = resp.is_pointer_button_down_on();
        let fill = if hovered {
            if is_close {
                c.close_hover
            } else if pressed {
                c.border
            } else {
                c.bg_hover
            }
        } else {
            Color32::TRANSPARENT
        };
        let fg = if !hovered {
            c.text_dim
        } else if is_close {
            Color32::WHITE
        } else {
            c.text
        };
        ui.painter().rect_filled(rect, CornerRadius::ZERO, fill);
        if resp.has_focus() {
            paint_focus_ring(ui, theme, rect.shrink(1.0), 1);
        }
        let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(13.0));
        paint_icon(ui, icon, icon_rect, fg);
    }

    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip)
}

/// Single-line themed text input with explicit AccessKit label.
pub fn text_input(
    ui: &mut Ui,
    theme: &Theme,
    id_salt: impl egui::AsIdSalt,
    value: &mut String,
    placeholder: &str,
    password: bool,
    accessible_label: &str,
) -> Response {
    text_input_with_width(
        ui,
        theme,
        id_salt,
        value,
        placeholder,
        password,
        accessible_label,
        f32::INFINITY,
    )
}

/// Single-line themed text input with an explicit `desired_width`.
#[allow(clippy::too_many_arguments)]
pub fn text_input_with_width(
    ui: &mut Ui,
    theme: &Theme,
    id_salt: impl egui::AsIdSalt,
    value: &mut String,
    placeholder: &str,
    password: bool,
    accessible_label: &str,
    desired_width: f32,
) -> Response {
    let edit = TextEdit::singleline(value)
        .id_salt(id_salt)
        .password(password)
        .hint_text(placeholder)
        .desired_width(desired_width)
        .font(theme.typography.body_font(theme.typography.body))
        .text_color(theme.colors.text);
    let resp = ui.add(edit);
    resp.widget_info(|| {
        let display = if password { "" } else { value.as_str() };
        let mut info = WidgetInfo::text_edit(true, display, display, placeholder);
        info.label = Some(accessible_label.to_owned());
        info
    });
    resp
}

/// Search input with inline clear icon button (icon button carries tooltip).
///
/// Reserves trailing width for the clear button so it is never pushed off-screen,
/// and marks the returned response as changed when clearing the query.
pub fn search_input(
    ui: &mut Ui,
    theme: &Theme,
    id_salt: impl egui::AsIdSalt,
    value: &mut String,
    placeholder: &str,
    accessible_label: &str,
) -> Response {
    ui.horizontal(|ui| {
        let clear_reserve = if value.is_empty() { 0.0 } else { 30.0 };
        let input_w = (ui.available_width() - clear_reserve).max(80.0);
        let mut resp = text_input_with_width(
            ui,
            theme,
            id_salt,
            value,
            placeholder,
            false,
            accessible_label,
            input_w,
        );
        if !value.is_empty()
            && icon_button_sized(
                ui,
                theme,
                Icon::Close,
                "Clear search",
                vec2(24.0, 24.0),
                false,
                false,
            )
            .clicked()
        {
            value.clear();
            resp.mark_changed();
        }
        resp
    })
    .inner
}

const REDUCE_MOTION_CTX_KEY: &str = "noxa-reduce-motion-flag";

/// Sync the active `reduce_motion` preference into `egui::Context` temp memory.
///
/// Always keeps `egui::Style::animation_time` at `0.0` so menus and popups open
/// immediately without fade-in (matching the original client, `REVIEW-584-585.md` #12),
/// while explicit noXa animations (`toggle_switch`, `modal_frame`, `toast_overlay`)
/// read `context_reduce_motion(ctx)`.
pub fn set_context_reduce_motion(ctx: &egui::Context, reduce_motion: bool) {
    let prev = ctx.data(|d| d.get_temp::<bool>(Id::unique(REDUCE_MOTION_CTX_KEY)));
    if prev != Some(reduce_motion) {
        ctx.data_mut(|d| d.insert_temp(Id::unique(REDUCE_MOTION_CTX_KEY), reduce_motion));
        ctx.all_styles_mut(|style| {
            style.animation_time = 0.0;
        });
    }
}

pub(crate) fn context_reduce_motion(ctx: &egui::Context) -> bool {
    ctx.data(|d| {
        d.get_temp::<bool>(Id::unique(REDUCE_MOTION_CTX_KEY))
            .unwrap_or(false)
    })
}

/// Arctic-style 42x24 pill toggle switch with 18px knob and 150ms CSS `ease` slide (`arctic-settings.css`).
pub fn toggle_switch(ui: &mut Ui, theme: &Theme, checked: &mut bool, label: &str) -> Response {
    let c = &theme.colors;
    let (rect, mut resp) = ui.allocate_exact_size(vec2(42.0, 24.0), Sense::click());
    if resp.clicked() {
        *checked = !*checked;
        resp.mark_changed();
    }
    let enabled = ui.is_enabled();
    resp.widget_info(|| WidgetInfo::selected(Role::Switch, enabled, *checked, label));

    if ui.is_rect_visible(rect) {
        let dur = if context_reduce_motion(ui.ctx()) {
            0.0
        } else {
            0.15
        };
        let raw_t = ui.ctx().animate_bool_with_time(resp.id, *checked, dur);
        let anim_t = if dur == 0.0 {
            raw_t
        } else {
            cubic_bezier_ease(f64::from(raw_t))
        };
        let bg = crate::theme::blend(c.bg_hover, c.accent, anim_t);
        let stroke = if *checked {
            Stroke::NONE
        } else {
            c.border_stroke()
        };
        ui.painter()
            .rect(rect, CornerRadius::same(12), bg, stroke, StrokeKind::Inside);
        if resp.has_focus() {
            paint_focus_ring(ui, theme, rect, 12);
        }
        let knob_x = egui::lerp((rect.left() + 12.0)..=(rect.right() - 12.0), anim_t);
        let knob_color = crate::theme::blend(c.text_dim, c.on_accent, anim_t);
        ui.painter()
            .circle_filled(pos2(knob_x, rect.center().y), 9.0, knob_color);
    }

    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Themed select dropdown backed by `egui::ComboBox`.
pub fn dropdown<T: Copy + PartialEq>(
    ui: &mut Ui,
    theme: &Theme,
    id_salt: impl egui::AsIdSalt,
    selected: &mut T,
    options: &[T],
    label_of: impl Fn(T) -> &'static str,
) -> bool {
    let mut changed = false;
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(label_of(*selected))
        .width(190.0)
        .show_ui(ui, |ui| {
            let _ = theme;
            for &opt in options {
                if ui
                    .selectable_label(*selected == opt, label_of(opt))
                    .clicked()
                {
                    *selected = opt;
                    changed = true;
                }
            }
        });
    changed
}

/// Compact pill badge (E2EE status, LIVE badge, unread count, ALPHA tag).
pub fn badge_pill(ui: &mut Ui, theme: &Theme, text: &str, tone: BadgeTone) -> Response {
    let c = &theme.colors;
    let (fill, fg, border) = match tone {
        BadgeTone::Neutral => (c.bg_panel, c.text_dim, c.border),
        BadgeTone::Accent => (c.accent_dim, c.accent, c.border_accent),
        BadgeTone::Success => (c.online.gamma_multiply(0.16), c.online, c.online),
        BadgeTone::Warn => (c.warn.gamma_multiply(0.16), c.warn, c.warn),
        BadgeTone::Danger => (c.danger.gamma_multiply(0.16), c.danger, c.danger),
        BadgeTone::Live => (c.live_badge, Color32::WHITE, c.live_badge),
    };

    let font = theme.typography.body_font(theme.typography.xs);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let desired = vec2(galley.size().x + 14.0, (galley.size().y + 6.0).max(20.0));
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::hover());
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, text));

    if ui.is_rect_visible(rect) {
        ui.painter().rect(
            rect,
            CornerRadius::same(theme.radius.pill),
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        let pos = Align2::CENTER_CENTER
            .align_size_within_rect(galley.size(), rect)
            .min;
        ui.painter().galley(pos, galley, fg);
    }

    resp
}

/// Paint a 4-shape color-blind-safe presence status dot:
/// Online (solid green circle), Away (amber crescent), Busy (red circle + minus bar),
/// Offline (hollow faint ring).
pub fn paint_status_dot(
    ui: &Ui,
    theme: &Theme,
    center: Pos2,
    radius: f32,
    status: PresenceStatus,
    cutout_bg: Color32,
) {
    let radius = safe_clamp_f32(radius, 1.0, 64.0);
    let c = &theme.colors;
    ui.painter().circle_filled(center, radius + 1.8, cutout_bg);
    match status {
        PresenceStatus::Online => {
            ui.painter().circle_filled(center, radius, c.online);
        }
        PresenceStatus::Away => {
            ui.painter().circle_filled(center, radius, c.warn);
            ui.painter().circle_filled(
                center + vec2(radius * 0.45, -radius * 0.45),
                radius * 0.65,
                cutout_bg,
            );
        }
        PresenceStatus::Busy => {
            ui.painter().circle_filled(center, radius, c.danger);
            let bar_hw = (radius * 0.56).max(1.2);
            let bar_sw = (radius * 0.34).clamp(1.2, 2.6);
            ui.painter().line_segment(
                [
                    pos2(center.x - bar_hw, center.y),
                    pos2(center.x + bar_hw, center.y),
                ],
                Stroke::new(bar_sw, cutout_bg),
            );
        }
        PresenceStatus::Offline => {
            let sw = (radius * 0.38).clamp(1.2, 2.4);
            ui.painter().circle_stroke(
                center,
                (radius - sw * 0.5).max(0.8),
                Stroke::new(sw, c.text_faint),
            );
        }
    }
}

/// Paint a circular initials avatar with optional animated speaking ring (`speaking-avatar.css/.js`).
///
/// Renders the dual-pass primary plasma wave plus 4 swaying side echo arcs and
/// subtle `.speaking-avatar::after` specular sheen when speaking, and picks
/// luminance-adaptive dark or light initials for contrast.
pub fn paint_avatar(
    ui: &Ui,
    theme: &Theme,
    center: Pos2,
    radius: f32,
    base_fill: Color32,
    initials: &str,
    speaking_anim: Option<&AnimationClock>,
) {
    let radius = safe_clamp_f32(radius, 6.0, 128.0);
    let p = ui.painter();
    let fill = if let Some(anim) = speaking_anim {
        let ring = anim.speaking_ring();
        paint_glow(
            ui,
            center,
            radius + 1.0,
            7,
            theme.colors.accent.gamma_multiply(ring.glow_alpha),
        );
        // Dual-pass primary plasma wave (`speaking-avatar.js`: 80 samples, 2.3px @ 0.28 + 0.95px @ 0.95)
        let pts = ring.sample_ring_points(center, radius, 80);
        p.add(egui::Shape::line(
            pts.clone(),
            Stroke::new(2.3, theme.colors.accent.gamma_multiply(0.28)),
        ));
        p.add(egui::Shape::line(
            pts,
            Stroke::new(0.95, theme.colors.accent.gamma_multiply(0.95)),
        ));
        // 4 swaying side echo arcs (2 sides x 2 echoes, 32 samples)
        for side in 0..2 {
            for echo in 0..2 {
                let arc = ring.sample_echo_arc_points(center, radius, side, echo, 32);
                let (width, alpha) = if echo == 0 { (1.3, 0.92) } else { (0.8, 0.32) };
                p.add(egui::Shape::line(
                    arc,
                    Stroke::new(width, theme.colors.accent.gamma_multiply(alpha)),
                ));
            }
        }
        ring.modulate_avatar(base_fill)
    } else {
        base_fill
    };

    p.circle_filled(center, radius, fill);
    if let Some(anim) = speaking_anim {
        let ring = anim.speaking_ring();
        // Specular radial sheen matching `.speaking-avatar::after`
        let sheen_alpha = 0.08 + 0.14 * ring.light_phase;
        let sheen_center = center + vec2(-radius * 0.26, -radius * 0.28);
        p.circle_filled(
            sheen_center,
            radius * 0.56,
            Color32::WHITE.gamma_multiply(sheen_alpha),
        );
        p.circle_stroke(
            center,
            radius,
            Stroke::new(1.2, theme.colors.accent.lerp_to_gamma(Color32::WHITE, 0.15)),
        );
    }

    // Luminance-adaptive initials color so dark avatar fills stay legible.
    let [r, g, b, _] = fill.to_srgba_unmultiplied();
    let luma = 0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b);
    let initials_color = if luma > 135.0 {
        Color32::from_rgb(0x09, 0x10, 0x16)
    } else {
        Color32::from_rgb(0xf2, 0xf7, 0xfa)
    };

    let clean_initials = crate::model::sanitize_display_text(initials);
    let font = theme.typography.body_font((radius * 0.78).clamp(9.0, 18.0));
    let galley = p.layout_no_wrap(clean_initials, font, initials_color);
    let pos = Align2::CENTER_CENTER
        .align_size_within_rect(galley.size(), Rect::from_center_size(center, Vec2::ZERO))
        .min;
    p.galley(pos, galley, initials_color);
}

/// Render a vertical list of context menu items and return the clicked item's ID.
pub fn context_menu_items(ui: &mut Ui, theme: &Theme, items: &[ContextMenuItem]) -> Option<String> {
    let mut clicked = None;
    for item in items {
        let variant = if item.danger {
            ButtonVariant::Danger
        } else {
            ButtonVariant::Ghost
        };
        if button_enabled(ui, theme, &item.label, variant, item.enabled).clicked() {
            clicked = Some(item.id.clone());
        }
    }
    clicked
}

/// Render a centered dimmed modal frame backed by `egui::Modal` (`arctic-settings.css`).
///
/// Includes a 150ms `w8c-fade-in` transition (disabled under reduced motion) and
/// deep elevation shadow. Backdrop clicks keep the dialog above the scrim without
/// dismissing it; returns `true` if the header close icon button was clicked.
pub fn modal_frame(
    ctx: &egui::Context,
    theme: &Theme,
    id: &str,
    title: &str,
    max_size: Vec2,
    add_contents: impl FnOnce(&mut Ui),
) -> bool {
    let mut close_clicked = false;
    let reduce = context_reduce_motion(ctx);
    let _ = modal_frame_custom(
        ctx,
        theme,
        id,
        title,
        max_size,
        theme.colors.bg_raised,
        theme.colors.border_stroke(),
        CornerRadius::same(theme.radius.xl),
        false,
        reduce,
        |ui| {
            // Header strip
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(18, 12))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(title)
                                .size(theme.typography.lg)
                                .strong()
                                .color(theme.colors.text),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if icon_button(ui, theme, Icon::Close, "Close dialog", false, false)
                                .clicked()
                            {
                                close_clicked = true;
                            }
                        });
                    });
                });
            ui.separator();
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(18, 14))
                .show(ui, add_contents);
        },
    );
    close_clicked
}

/// Custom-chrome modal frame (used by the L04 Updater modal, Spotlight switcher,
/// and standard [`modal_frame`]).
///
/// Returns `true` if dismissed by clicking the dimmed backdrop while `dismissible == true`.
#[allow(clippy::too_many_arguments)]
pub fn modal_frame_custom(
    ctx: &egui::Context,
    theme: &Theme,
    id: &str,
    accessible_title: &str,
    max_size: Vec2,
    fill: Color32,
    stroke: Stroke,
    corner_radius: CornerRadius,
    dismissible: bool,
    reduce_motion: bool,
    add_contents: impl FnOnce(&mut Ui),
) -> bool {
    let screen = ctx.content_rect();
    let dialog_w = max_size.x.min((screen.width() - 32.0).max(300.0));
    let dialog_h = max_size.y.min((screen.height() - 32.0).max(240.0));

    let (opacity, rise_y) = if reduce_motion || context_reduce_motion(ctx) {
        (1.0, 0.0)
    } else {
        let now = ctx.input(|i| i.time);
        let pass = ctx.cumulative_pass_nr();
        let state_id = Id::unique((id, "fade-in-state"));
        let (opened_at, _) = ctx.data_mut(|d| {
            let entry = d.get_temp_mut_or(state_id, (now, 0_u64));
            if pass.saturating_sub(entry.1) > 2 {
                entry.0 = now;
            }
            entry.1 = pass;
            *entry
        });
        let elapsed = (now - opened_at).max(0.0) as f32;
        if elapsed < MODAL_FADE_IN_SECS {
            ctx.request_repaint();
            let eased =
                cubic_bezier_ease_out(f64::from((elapsed / MODAL_FADE_IN_SECS).clamp(0.0, 1.0)));
            (eased.clamp(0.0, 1.0), 4.0 * (1.0 - eased))
        } else {
            (1.0, 0.0)
        }
    };

    let frame = egui::Frame::window(&ctx.global_style())
        .fill(fill.gamma_multiply(opacity))
        .stroke(Stroke::new(
            stroke.width,
            stroke.color.gamma_multiply(opacity),
        ))
        .corner_radius(corner_radius)
        .shadow(Shadow {
            offset: [0, 24],
            blur: 70,
            spread: 0,
            color: Color32::from_black_alpha(if theme.id.is_dark() { 110 } else { 44 })
                .gamma_multiply(opacity),
        })
        .inner_margin(egui::Margin::same(0));

    let modal_id = Id::unique(id);
    let modal_area =
        egui::Modal::default_area(modal_id).anchor(egui::Align2::CENTER_CENTER, vec2(0.0, rise_y));
    let modal_resp = egui::Modal::new(modal_id)
        .area(modal_area)
        .backdrop_color(theme.colors.overlay_scrim.gamma_multiply(opacity))
        .frame(frame)
        .show(ctx, |ui| {
            ui.set_min_width(dialog_w);
            ui.set_max_width(dialog_w);
            ui.set_max_height(dialog_h);
            if opacity < 0.999 {
                ui.multiply_opacity(opacity.max(0.01));
            }
            named_region(ui, (id, "dialog"), Role::Dialog, accessible_title, |ui| {
                add_contents(ui);
            });
        });

    dismissible && modal_resp.should_close()
}

/// Render a standard confirmation modal returning `Some(true)` on confirm, `Some(false)` on cancel.
pub fn confirm_dialog(
    ctx: &egui::Context,
    theme: &Theme,
    id: &str,
    title: &str,
    body: &str,
    confirm_label: &str,
    danger: bool,
) -> Option<bool> {
    let mut result = None;
    let closed = modal_frame(ctx, theme, id, title, vec2(440.0, 220.0), |ui| {
        ui.label(
            egui::RichText::new(body)
                .size(theme.typography.body)
                .color(theme.colors.text_dim),
        );
        ui.add_space(16.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let variant = if danger {
                ButtonVariant::Danger
            } else {
                ButtonVariant::Primary
            };
            if button(ui, theme, confirm_label, variant).clicked() {
                result = Some(true);
            }
            if button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked() {
                result = Some(false);
            }
        });
    });
    if closed && result.is_none() {
        result = Some(false);
    }
    result
}

/// Render floating toast notifications in the top-right corner (`style.css` `#toasts`).
///
/// Returns IDs of toasts dismissed by clicking their close icon button.
pub fn toast_overlay(
    ctx: &egui::Context,
    theme: &Theme,
    toasts: &[ToastItem],
    anim: &AnimationClock,
) -> Vec<u64> {
    let mut dismissed = Vec::new();
    if toasts.is_empty() {
        return dismissed;
    }

    let screen = ctx.content_rect();
    egui::Area::new(Id::unique("noxa-toasts"))
        .order(egui::Order::Tooltip)
        .fixed_pos(pos2((screen.right() - 356.0).max(12.0), 54.0))
        .show(ctx, |ui| {
            ui.set_width(340.0);
            for toast in toasts {
                let state = ToastSlideAnim::evaluate(
                    toast.age_secs,
                    toast.duration_secs,
                    toast.dismissing,
                    anim.reduce_motion(),
                );
                if state.finished {
                    continue;
                }
                let border = match toast.tone {
                    ToastTone::Info => theme.colors.border,
                    ToastTone::Success => theme.colors.online,
                    ToastTone::Warn => theme.colors.warn,
                    ToastTone::Error => theme.colors.danger,
                };
                ui.add_space(4.0 + state.offset_y);
                ui.horizontal(|ui| {
                    ui.add_space(state.offset_x);
                    egui::Frame::NONE
                        .fill(theme.colors.bg_panel.gamma_multiply(state.opacity))
                        .stroke(Stroke::new(1.0, border.gamma_multiply(state.opacity)))
                        .corner_radius(CornerRadius::same(theme.radius.lg))
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_width(316.0);
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.set_max_width(276.0);
                                    if !toast.title.is_empty() {
                                        ui.label(egui::RichText::new(&toast.title).strong().color(
                                            theme.colors.text.gamma_multiply(state.opacity),
                                        ));
                                    }
                                    if !toast.body.is_empty() {
                                        ui.label(
                                            egui::RichText::new(&toast.body)
                                                .size(theme.typography.sm)
                                                .color(
                                                    theme
                                                        .colors
                                                        .text_dim
                                                        .gamma_multiply(state.opacity),
                                                ),
                                        );
                                    }
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Min),
                                    |ui| {
                                        if icon_button_sized(
                                            ui,
                                            theme,
                                            Icon::Close,
                                            "Dismiss notification",
                                            vec2(24.0, 24.0),
                                            false,
                                            false,
                                        )
                                        .clicked()
                                        {
                                            dismissed.push(toast.id);
                                        }
                                    },
                                );
                            });
                        });
                });
            }
        });

    dismissed
}
