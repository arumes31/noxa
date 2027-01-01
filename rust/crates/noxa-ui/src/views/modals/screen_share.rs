//! Screen-share source picker dialog.

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Id, Rect, ScrollArea, Sense, Stroke, StrokeKind, Ui,
    WidgetInfo, pos2, vec2,
};

use noxa_client::desktop::{AudioMode, Region};
use noxa_client_video::quality::{SHARE_BITRATES, SharePreset};

use crate::model::{DialogState, ScreenSharePickerState, UiAction, UiState, sanitize_display_text};
use crate::theme::{Theme, blend};
use crate::widgets::{
    ButtonVariant, Icon, button, button_enabled, dropdown, modal_frame, paint_icon,
};

#[derive(Clone, Default)]
pub(super) struct ScreenShareThumbCache {
    scan_gen: u64,
    textures: std::collections::HashMap<String, egui::TextureHandle>,
}

/// The texture of one picture of this search.
fn picture(
    ui: &Ui,
    scan_gen: u64,
    name: &str,
    (width, height): (u32, u32),
    rgba: &[u8],
) -> Option<egui::TextureHandle> {
    let size = [width as usize, height as usize];
    let bytes = size[0].checked_mul(size[1])?.checked_mul(4)?;
    if bytes == 0 || bytes != rgba.len() {
        return None;
    }
    let cache_id = Id::unique("screen_share_picker_thumbs");
    let known = ui.ctx().data_mut(|d| {
        let cache = d.get_temp_mut_or_default::<ScreenShareThumbCache>(cache_id);
        if cache.scan_gen != scan_gen {
            cache.scan_gen = scan_gen;
            cache.textures.clear();
        }
        cache.textures.get(name).cloned()
    });
    if known.is_some() {
        return known;
    }
    let image = egui::ColorImage::from_rgba_unmultiplied(size, rgba);
    let texture = ui.ctx().load_texture(
        format!("screen_thumb_{scan_gen}_{name}"),
        image,
        egui::TextureOptions::LINEAR,
    );
    ui.ctx().data_mut(|d| {
        let cache = d.get_temp_mut_or_default::<ScreenShareThumbCache>(cache_id);
        cache.textures.insert(name.to_owned(), texture.clone());
    });
    Some(texture)
}

/// Where a picture of this shape is painted inside `outer`.
fn fitted(outer: Rect, width: u32, height: u32) -> Rect {
    let size = vec2(width.max(1) as f32, height.max(1) as f32);
    let scale = (outer.width() / size.x).min(outer.height() / size.y);
    Rect::from_center_size(outer.center(), size * scale)
}

const WHOLE: Rect = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
/// Of the source; a smaller part cannot be encoded well.
const MIN_REGION_PX: f64 = 64.0;
const DEFAULT_REGION: Region = Region {
    x: 0.2,
    y: 0.2,
    width: 0.6,
    height: 0.6,
};

/// The rectangle between two points, in fractions of the screen.
fn region_between(a: (f64, f64), b: (f64, f64)) -> Region {
    let unit = |v: f64| v.clamp(0.0, 1.0);
    let (x, y) = (unit(a.0.min(b.0)), unit(a.1.min(b.1)));
    Region {
        x,
        y,
        width: unit(a.0.max(b.0)) - x,
        height: unit(a.1.max(b.1)) - y,
    }
}

/// Shifts and resizes a region; it stays on the screen.
fn move_region(region: &Region, by: (f64, f64), grow: (f64, f64)) -> Region {
    let width = (region.width + grow.0).clamp(0.0, 1.0);
    let height = (region.height + grow.1).clamp(0.0, 1.0);
    Region {
        x: (region.x + by.0).clamp(0.0, 1.0 - width),
        y: (region.y + by.1).clamp(0.0, 1.0 - height),
        width,
        height,
    }
}

fn large_enough(region: &Region, (width, height): (u32, u32)) -> bool {
    region.width * f64::from(width) >= MIN_REGION_PX
        && region.height * f64::from(height) >= MIN_REGION_PX
}

#[derive(Clone, Copy)]
enum Drag {
    Draw,
    Move,
    Resize,
}

/// The area on the preview: drag it, its corner, or a new one; the arrow keys
/// do the same.
fn edit_region(ui: &mut Ui, theme: &Theme, shown: Rect, size: (u32, u32), region: &mut Region) {
    let id = Id::unique("screen_share_region");
    let resp = ui.interact(shown, id, Sense::click_and_drag());
    let (wide, high) = (f64::from(size.0), f64::from(size.1));
    let (pixels_w, pixels_h) = (
        (region.width * wide).round(),
        (region.height * high).round(),
    );
    let on_screen = |r: &Region| {
        let at = |x: f64, y: f64| {
            pos2(
                egui::lerp(shown.x_range(), x as f32),
                egui::lerp(shown.y_range(), y as f32),
            )
        };
        Rect::from_min_max(at(r.x, r.y), at(r.x + r.width, r.y + r.height))
    };
    let fraction = |p: egui::Pos2| {
        (
            f64::from((p.x - shown.left()) / shown.width()),
            f64::from((p.y - shown.top()) / shown.height()),
        )
    };
    let over = |p: egui::Pos2, r: &Region| {
        let rect = on_screen(r);
        if rect.right_bottom().distance(p) <= 12.0 {
            Drag::Resize
        } else if rect.contains(p) {
            Drag::Move
        } else {
            Drag::Draw
        }
    };
    let drag_id = id.with("drag");
    if resp.drag_started()
        && let Some(p) = ui.input(|i| i.pointer.press_origin())
    {
        resp.request_focus();
        let begun = (over(p, region), fraction(p), region.clone());
        ui.data_mut(|d| d.insert_temp(drag_id, begun));
    }
    let begun = ui.data(|d| d.get_temp::<(Drag, (f64, f64), Region)>(drag_id));
    if let Some((drag, start, before)) = begun {
        if let Some(p) = resp.interact_pointer_pos() {
            let now = fraction(p);
            *region = match drag {
                Drag::Draw => region_between(start, now),
                Drag::Move => move_region(&before, (now.0 - start.0, now.1 - start.1), (0.0, 0.0)),
                Drag::Resize => region_between((before.x, before.y), now),
            };
        }
        if !resp.dragged() {
            ui.data_mut(|d| d.remove::<(Drag, (f64, f64), Region)>(drag_id));
            if !large_enough(region, size) {
                *region = before;
            }
        }
    }
    if resp.has_focus() {
        let arrows = egui::EventFilter {
            horizontal_arrows: true,
            vertical_arrows: true,
            ..Default::default()
        };
        ui.memory_mut(|m| m.set_focus_lock_filter(id, arrows));
        let (x, y, shift) = ui.input(|i| {
            let step = |less, more| {
                0.02 * (f64::from(i.num_presses(more) as u32)
                    - f64::from(i.num_presses(less) as u32))
            };
            (
                step(egui::Key::ArrowLeft, egui::Key::ArrowRight),
                step(egui::Key::ArrowUp, egui::Key::ArrowDown),
                i.modifiers.shift,
            )
        });
        if (x, y) != (0.0, 0.0) {
            let (by, grow) = if shift {
                ((0.0, 0.0), (x, y))
            } else {
                ((x, y), (0.0, 0.0))
            };
            let next = move_region(region, by, grow);
            if large_enough(&next, size) {
                *region = next;
            }
        }
    }
    resp.widget_info(|| {
        let text = format!(
            "Shared area, {pixels_w} × {pixels_h}. The arrow keys move it, with Shift they change its size."
        );
        WidgetInfo::labeled(egui::Role::Image, true, text)
    });
    if let Some(p) = resp.hover_pos() {
        ui.ctx().set_cursor_icon(match over(p, region) {
            Drag::Draw => CursorIcon::Crosshair,
            Drag::Move => CursorIcon::Move,
            Drag::Resize => CursorIcon::ResizeNwSe,
        });
    }
    let area = on_screen(region);
    let shade = Color32::from_black_alpha(140);
    let paint = ui.painter().with_clip_rect(shown);
    for dark in [
        Rect::from_min_max(shown.min, pos2(shown.right(), area.top())),
        Rect::from_min_max(pos2(shown.left(), area.bottom()), shown.max),
        Rect::from_min_max(pos2(shown.left(), area.top()), area.left_bottom()),
        Rect::from_min_max(area.right_top(), pos2(shown.right(), area.bottom())),
    ] {
        paint.rect_filled(dark, CornerRadius::ZERO, shade);
    }
    let width = if resp.has_focus() { 3.0 } else { 2.0 };
    let line = Stroke::new(width, theme.colors.accent);
    paint.rect_stroke(area, CornerRadius::ZERO, line, StrokeKind::Inside);
    paint.circle_filled(area.right_bottom(), 6.0, theme.colors.accent);
}

/// The chosen source, large, and the area of it that is shared.
fn render_preview(ui: &mut Ui, theme: &Theme, picker: &mut ScreenSharePickerState, height: f32) {
    let (outer, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let corner = CornerRadius::same(theme.radius.md);
    ui.painter().rect_filled(outer, corner, theme.colors.bg);
    let Some(chosen) = picker.chosen() else {
        return;
    };
    let (is_display, mut size) = (chosen.is_display, (chosen.width, chosen.height));
    let large = picker.preview.as_ref().filter(|p| p.source_id == chosen.id);
    let scan_gen = picker.scan_gen;
    // Until the large picture is there, the small one is shown.
    let found = match (large, &chosen.thumbnail_rgba) {
        (Some(p), _) => Some(("large picture", p.width, p.height, &p.rgba)),
        (None, Some((w, h, rgba))) => Some((chosen.id.as_str(), *w, *h, rgba)),
        (None, None) => None,
    };
    let painted = found
        .and_then(|(name, w, h, rgba)| Some((picture(ui, scan_gen, name, (w, h), rgba)?, (w, h))));
    let Some((texture, pixels)) = painted else {
        ui.painter().text(
            outer.center(),
            Align2::CENTER_CENTER,
            "No picture of this source",
            theme.typography.body_font(theme.typography.sm),
            theme.colors.text_faint,
        );
        return;
    };
    if size.0 == 0 || size.1 == 0 {
        size = pixels;
    }
    let shown = fitted(outer, pixels.0, pixels.1);
    let paint = ui.painter();
    paint.image(texture.id(), shown, WHOLE, Color32::WHITE);
    if is_display && let Some(region) = &mut picker.region {
        edit_region(ui, theme, shown, size, region);
    }
}

fn preset_label(preset: SharePreset) -> &'static str {
    match preset {
        SharePreset::Balanced => "720p · 30 FPS",
        SharePreset::Text => "1080p · 15 FPS (text)",
        SharePreset::Motion => "720p · 60 FPS",
        SharePreset::Hd => "1080p · 30 FPS",
        SharePreset::HdMotion => "1080p · 60 FPS",
        SharePreset::Qhd => "1440p · 30 FPS",
        SharePreset::Uhd => "4K · 30 FPS",
        SharePreset::Original => "Original size",
        SharePreset::Custom { .. } => "Custom",
    }
}

fn bitrate_label(ceiling: i64) -> &'static str {
    match ceiling {
        2_000_000 => "At most 2 Mbit/s",
        4_000_000 => "At most 4 Mbit/s",
        6_000_000 => "At most 6 Mbit/s",
        8_000_000 => "At most 8 Mbit/s",
        _ => "Auto bitrate",
    }
}

fn audio_label(audio: AudioMode) -> &'static str {
    match audio {
        AudioMode::None => "No sound",
        AudioMode::Application => "Sound of this window",
        AudioMode::System => "System sound without noXa",
    }
}

/// The quality and the sound of the share.
fn render_share_options(ui: &mut Ui, theme: &Theme, picker: &mut ScreenSharePickerState) {
    let heading = |ui: &mut Ui, text: &str| {
        ui.label(
            egui::RichText::new(text)
                .size(theme.typography.xs)
                .color(theme.colors.text_dim),
        );
    };
    ui.horizontal(|ui| {
        heading(ui, "Quality");
        let custom = match picker.quality {
            custom @ SharePreset::Custom { .. } => custom,
            _ => SharePreset::Custom {
                width: 1920,
                height: 1080,
                fps: 30,
            },
        };
        let presets = [
            SharePreset::Balanced,
            SharePreset::Text,
            SharePreset::Motion,
            SharePreset::Hd,
            SharePreset::HdMotion,
            SharePreset::Qhd,
            SharePreset::Uhd,
            SharePreset::Original,
            custom,
        ];
        let quality = &mut picker.quality;
        let id = "screen_share_quality_combo";
        dropdown(ui, theme, id, quality, &presets, preset_label);
        let id = "screen_share_bitrate_combo";
        let ceiling = &mut picker.ceiling;
        dropdown(ui, theme, id, ceiling, &SHARE_BITRATES, bitrate_label);
    });
    ui.horizontal(|ui| match &mut picker.quality {
        SharePreset::Custom { width, height, fps } => {
            for (value, unit) in [(width, " px wide"), (height, " px high")] {
                ui.add(egui::DragValue::new(value).range(160..=8192).suffix(unit));
            }
            for rate in [15, 30, 60] {
                ui.selectable_value(fps, rate, format!("{rate} FPS"));
            }
        }
        SharePreset::Qhd | SharePreset::Uhd | SharePreset::Original => {
            heading(ui, "Sent with at most 1080p.");
        }
        _ => {}
    });
    ui.horizontal(|ui| {
        heading(ui, "Sound");
        let window = picker.chosen().is_some_and(|s| !s.is_display);
        let mut sound = picker.sound();
        let modes = [AudioMode::None, AudioMode::System, AudioMode::Application];
        let modes = &modes[..if window { 3 } else { 2 }];
        let id = "screen_share_audio_combo";
        if dropdown(ui, theme, id, &mut sound, modes, audio_label) {
            if window {
                picker.window_audio = Some(sound);
            } else {
                picker.audio = sound;
            }
        }
    });
}

/// The screens and windows to choose from.
fn render_sources(ui: &mut Ui, theme: &Theme, picker: &mut ScreenSharePickerState, height: f32) {
    ScrollArea::vertical()
        .id_salt("screen_share_sources_scroll")
        .max_height(height)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if picker.loading && picker.sources.is_empty() {
                ui.add_space(28.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new("Scanning available screens and windows...")
                            .size(theme.typography.sm)
                            .color(theme.colors.text_dim),
                    );
                });
                return;
            }
            if picker.sources.is_empty() {
                ui.add_space(28.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new("No screens or windows detected.")
                            .size(theme.typography.sm)
                            .color(theme.colors.text_dim),
                    );
                });
                return;
            }

            let render_group =
                |ui: &mut Ui,
                 heading: &str,
                 want_display: bool,
                 picker: &mut ScreenSharePickerState| {
                    let matching: Vec<usize> = picker
                        .sources
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| s.is_display == want_display)
                        .map(|(i, _)| i)
                        .collect();
                    if matching.is_empty() {
                        return;
                    }
                    ui.label(
                        egui::RichText::new(heading)
                            .size(theme.typography.xs)
                            .strong()
                            .color(theme.colors.text_faint),
                    );
                    ui.add_space(6.0);
                    let card_w = ((ui.available_width() - 24.0) / 3.0).clamp(150.0, 200.0);
                    let card_h = 136.0;
                    let cols = ((ui.available_width() / (card_w + 8.0)).floor() as usize).max(1);
                    for chunk in matching.chunks(cols) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            for &idx in chunk {
                                let src = &picker.sources[idx];
                                let is_selected =
                                    picker.selected_source_id.as_deref() == Some(&src.id);
                                let title = sanitize_display_text(&src.title);
                                let (rect, resp) =
                                    ui.allocate_exact_size(vec2(card_w, card_h), Sense::click());
                                resp.widget_info(|| {
                                    WidgetInfo::selected(
                                        egui::Role::RadioButton,
                                        ui.is_enabled(),
                                        is_selected,
                                        title.clone(),
                                    )
                                });
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                }
                                let bg = if is_selected {
                                    blend(theme.colors.bg_hover, theme.colors.accent, 0.16)
                                } else if resp.hovered() {
                                    theme.colors.bg_hover
                                } else {
                                    theme.colors.bg_panel
                                };
                                let border = if is_selected {
                                    theme.colors.accent
                                } else if resp.hovered() {
                                    theme.colors.border_accent
                                } else {
                                    theme.colors.border
                                };
                                ui.painter().rect(
                                    rect,
                                    CornerRadius::same(theme.radius.md),
                                    bg,
                                    Stroke::new(if is_selected { 1.5 } else { 1.0 }, border),
                                    StrokeKind::Inside,
                                );
                                if resp.has_focus() {
                                    ui.painter().rect_stroke(
                                        rect.expand(1.5),
                                        CornerRadius::same(theme.radius.md.saturating_add(2)),
                                        Stroke::new(1.5, theme.colors.text),
                                        StrokeKind::Outside,
                                    );
                                }
                                let thumb_rect = Rect::from_min_max(
                                    pos2(rect.left() + 8.0, rect.top() + 8.0),
                                    pos2(rect.right() - 8.0, rect.top() + 88.0),
                                );
                                ui.painter().rect_filled(
                                    thumb_rect,
                                    CornerRadius::same(6),
                                    theme.colors.bg,
                                );
                                let drawn = src.thumbnail_rgba.as_ref();
                                let drawn = drawn.and_then(|(w, h, rgba)| {
                                    let size = (*w, *h);
                                    picture(ui, picker.scan_gen, &src.id, size, rgba)
                                        .map(|t| (t, fitted(thumb_rect, *w, *h)))
                                });
                                if let Some((texture, at)) = drawn {
                                    let paint = ui.painter();
                                    paint.image(texture.id(), at, WHOLE, Color32::WHITE);
                                } else {
                                    let icon_rect = Rect::from_center_size(
                                        thumb_rect.center(),
                                        vec2(26.0, 26.0),
                                    );
                                    paint_icon(
                                        ui,
                                        if src.is_display {
                                            Icon::Screen
                                        } else {
                                            Icon::Home
                                        },
                                        icon_rect,
                                        if is_selected {
                                            theme.colors.accent
                                        } else {
                                            theme.colors.text_faint
                                        },
                                    );
                                }
                                let mut title_job = egui::text::LayoutJob::single_section(
                                    title.clone(),
                                    egui::TextFormat::simple(
                                        theme.typography.body_font(theme.typography.xs),
                                        theme.colors.text,
                                    ),
                                );
                                title_job.wrap = egui::text::TextWrapping {
                                    max_width: (card_w - 16.0).max(24.0),
                                    max_rows: 1,
                                    break_anywhere: true,
                                    overflow_character: Some('…'),
                                };
                                let galley = ui.painter().layout_job(title_job);
                                let title_elided = galley.elided;
                                let label_clip = Rect::from_min_max(
                                    pos2(rect.left() + 8.0, rect.top() + 92.0),
                                    pos2(rect.right() - 8.0, rect.bottom() - 22.0),
                                );
                                ui.painter().with_clip_rect(label_clip).galley(
                                    pos2(rect.left() + 8.0, rect.top() + 94.0),
                                    galley,
                                    theme.colors.text,
                                );
                                let meta = if src.width > 0 && src.height > 0 {
                                    if src.primary {
                                        format!("{}×{} · Primary", src.width, src.height)
                                    } else {
                                        format!("{}×{}", src.width, src.height)
                                    }
                                } else if src.game {
                                    "Game · running".to_owned()
                                } else if !src.app_name.is_empty() {
                                    sanitize_display_text(&src.app_name)
                                } else {
                                    String::new()
                                };
                                if !meta.is_empty() {
                                    ui.painter().text(
                                        pos2(rect.left() + 8.0, rect.bottom() - 12.0),
                                        Align2::LEFT_CENTER,
                                        meta,
                                        theme.typography.mono_font(10.0),
                                        theme.colors.text_faint,
                                    );
                                }
                                let clicked = resp.clicked();
                                if title_elided {
                                    resp.on_hover_text(&title);
                                }
                                if clicked && !is_selected {
                                    picker.selected_source_id = Some(src.id.clone());
                                    // An area is cut from one screen.
                                    let again = picker.region.is_some() && want_display;
                                    picker.region = again.then_some(DEFAULT_REGION);
                                }
                            }
                        });
                        ui.add_space(8.0);
                    }
                    ui.add_space(6.0);
                };

            render_group(ui, "SCREENS", true, picker);
            render_group(ui, "WINDOWS", false, picker);
        });
}

/// Shares only a part of the chosen screen.
fn render_area_choice(ui: &mut Ui, theme: &Theme, picker: &mut ScreenSharePickerState) {
    let screen = picker.chosen().filter(|s| s.is_display);
    let size = screen.map(|s| (f64::from(s.width), f64::from(s.height)));
    ui.horizontal(|ui| {
        let on = picker.region.is_some();
        let label = if on { "Whole screen" } else { "Select an area" };
        let variant = ButtonVariant::Secondary;
        if button_enabled(ui, theme, label, variant, size.is_some()).clicked() {
            picker.region = (!on).then_some(DEFAULT_REGION);
        }
        let text = match (&picker.region, size) {
            (Some(r), Some((w, h))) => format!(
                "{:.0} × {:.0}: drag the area, its corner, or a new one.",
                r.width * w,
                r.height * h
            ),
            (None, Some(_)) => "The whole screen is shared.".to_owned(),
            _ => "An area can be cut from a screen.".to_owned(),
        };
        ui.label(
            egui::RichText::new(text)
                .size(theme.typography.xs)
                .color(theme.colors.text_dim),
        );
    });
}

pub(super) fn render_screen_share_picker_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    // The pictures follow what they show, so the window is painted for them.
    ctx.request_repaint_after(std::time::Duration::from_millis(500));
    let call = state.active_server().and_then(|s| s.active_call.as_ref());
    let sharing = call.is_some_and(|c| c.screen_sharing);
    let mut start = None;
    let mut refresh_clicked = false;
    let mut cancel_clicked = false;

    let closed = modal_frame(
        ctx,
        theme,
        "screen-share-picker-modal",
        if sharing {
            "Change what you share"
        } else {
            "Share your screen"
        },
        vec2(900.0, 640.0),
        |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Choose a display or window to share with the room.")
                        .size(theme.typography.sm)
                        .color(theme.colors.text_dim),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if button_enabled(
                        ui,
                        theme,
                        if state.screen_share_picker.loading {
                            "Refreshing..."
                        } else {
                            "Refresh"
                        },
                        ButtonVariant::Secondary,
                        !state.screen_share_picker.loading,
                    )
                    .clicked()
                    {
                        refresh_clicked = true;
                    }
                });
            });
            ui.add_space(10.0);

            if let Some(ref err) = state.screen_share_picker.error {
                ui.label(
                    egui::RichText::new(sanitize_display_text(err))
                        .size(theme.typography.sm)
                        .color(theme.colors.danger),
                );
                ui.add_space(6.0);
            }

            let height = ui.available_height().max(300.0);
            let side = (ui.available_width() * 0.34).clamp(170.0, 230.0);
            ui.horizontal_top(|ui| {
                ui.allocate_ui(vec2(side, height), |ui| {
                    render_sources(ui, theme, &mut state.screen_share_picker, height);
                });
                ui.add_space(8.0);
                ui.vertical(|ui| {
                    let picker = &mut state.screen_share_picker;
                    render_preview(ui, theme, picker, (height - 180.0).max(120.0));
                    ui.add_space(8.0);
                    render_area_choice(ui, theme, picker);
                    render_share_options(ui, theme, picker);
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let chosen = picker.chosen();
                            let fits = picker.region.as_ref().is_none_or(|region| {
                                chosen.is_some_and(|s| large_enough(region, (s.width, s.height)))
                            });
                            let can_start = chosen.is_some() && fits;
                            let label = if sharing { "Change" } else { "Share" };
                            if button_enabled(ui, theme, label, ButtonVariant::Primary, can_start)
                                .clicked()
                            {
                                start = chosen.map(|s| s.id.clone());
                            }
                            if button(ui, theme, "Cancel", ButtonVariant::Ghost).clicked() {
                                cancel_clicked = true;
                            }
                        });
                    });
                });
            });
        },
    );

    if refresh_clicked {
        actions.push(UiAction::RefreshScreenShareSources);
    }
    if let Some(source_id) = start {
        state.dialog = DialogState::None;
        let picker = &state.screen_share_picker;
        actions.push(UiAction::StartScreenShare {
            source_id,
            audio: picker.sound(),
            quality: picker.quality,
            ceiling: picker.ceiling,
            region: picker.region.clone(),
        });
    } else if closed || cancel_clicked {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_area_stays_on_the_screen_and_is_not_too_small() {
        let whole = Region {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        };
        assert_eq!(region_between((1.5, 2.0), (-1.0, 0.0)), whole);
        let drawn = region_between((0.75, 0.25), (0.25, 0.5));
        assert_eq!((drawn.x, drawn.y), (0.25, 0.25));
        assert_eq!((drawn.width, drawn.height), (0.5, 0.25));
        let moved = move_region(&drawn, (1.0, -1.0), (0.0, 0.0));
        assert_eq!((moved.x, moved.y), (0.5, 0.0));
        assert_eq!((moved.width, moved.height), (0.5, 0.25));
        let grown = move_region(&drawn, (0.0, 0.0), (2.0, -2.0));
        assert_eq!((grown.x, grown.width, grown.height), (0.0, 1.0, 0.0));
        let narrow = region_between((0.0, 0.0), (0.04, 0.1));
        assert!(large_enough(&narrow, (1920, 1080)));
        assert_eq!(
            move_region(&narrow, (0.3, 0.1), (0.0, 0.0)).width,
            narrow.width
        );
        assert!(large_enough(&DEFAULT_REGION, (1920, 1080)));
        assert!(!large_enough(&DEFAULT_REGION, (100, 1080)));
        assert!(!large_enough(&DEFAULT_REGION, (0, 0)));
    }
}
