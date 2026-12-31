//! File chips, attachment cards and voice notes.

use egui::{
    Align2, CornerRadius, CursorIcon, Rect, Sense, Stroke, StrokeKind, Ui, Vec2, WidgetInfo,
    accesskit::Role, pos2, vec2,
};

use super::files::file_kind_label;
use super::tools::clock_time;
use crate::model::{
    AttachmentItem, ChatToolAction, PictureState, Pictures, UiAction, VoicePlayback, safe_unit_f32,
    sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, icon_button_sized, paint_icon,
};

/// Arctic DM `.file-chip` card (`40x46` icon tile + name + `size · encrypted` + download chevron).
pub(super) fn render_arctic_file_chip(
    ui: &mut Ui,
    theme: &Theme,
    att: &AttachmentItem,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_name = sanitize_display_text(&att.file_name);
    let mut meta = format_bytes(att.size_bytes);
    if att.encrypted {
        meta.push_str(" · encrypted");
    }
    let chip_w = ui.available_width().clamp(200.0, 360.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(chip_w, 54.0), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("Open {safe_name}")));

    if ui.is_rect_visible(rect) {
        let icon_r = Rect::from_min_size(pos2(rect.left(), rect.top() + 4.0), vec2(40.0, 46.0));
        ui.painter()
            .rect_filled(icon_r, CornerRadius::same(8), c.accent_dim);
        paint_icon(
            ui,
            Icon::Attach,
            Rect::from_center_size(icon_r.center(), Vec2::splat(18.0)),
            c.accent,
        );

        let dl_r = Rect::from_min_size(
            pos2(rect.right() - 32.0, rect.center().y - 16.0),
            vec2(32.0, 32.0),
        );
        ui.painter().rect_filled(
            dl_r,
            CornerRadius::same(8),
            if resp.hovered() {
                c.accent.gamma_multiply(0.28)
            } else {
                c.accent_dim
            },
        );
        paint_icon(
            ui,
            Icon::Download,
            Rect::from_center_size(dl_r.center(), Vec2::splat(16.0)),
            c.accent,
        );

        let text_clip = Rect::from_min_max(
            pos2(icon_r.right() + 10.0, rect.top()),
            pos2(dl_r.left() - 8.0, rect.bottom()),
        );
        ui.painter().with_clip_rect(text_clip).text(
            pos2(text_clip.left(), rect.top() + 18.0),
            Align2::LEFT_CENTER,
            &safe_name,
            theme.typography.bold_font(theme.typography.sm),
            c.text,
        );
        ui.painter().with_clip_rect(text_clip).text(
            pos2(text_clip.left(), rect.top() + 36.0),
            Align2::LEFT_CENTER,
            &meta,
            theme.typography.mono_font(10.5),
            c.text_faint,
        );
    }

    if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
        actions.push(UiAction::OpenAttachment(att.id.clone()));
    }
    if let Some(p) = att.upload_progress.or(att.download_progress) {
        ui.add_space(4.0);
        ui.add(egui::ProgressBar::new(safe_unit_f32(p)).show_percentage());
    }
}

/// Space of a picture in a message (`style.css .msg-img`). It is the same before the picture
/// is there, so the message log never jumps.
pub(super) const PICTURE_SIZE: Vec2 = vec2(320.0, 220.0);

/// Picture attachment: loads when it comes into view, opens large with a click.
pub(super) fn render_picture(
    ui: &mut Ui,
    theme: &Theme,
    att: &AttachmentItem,
    pictures: &mut Pictures,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let name = sanitize_display_text(&att.file_name);
    let size = vec2(ui.available_width().min(PICTURE_SIZE.x), PICTURE_SIZE.y);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("Open picture {name}")));
    if ui.is_rect_visible(rect) {
        if pictures.begin_load(&att.id) {
            actions.push(UiAction::LoadPicture(att.id.clone()));
        }
        let radius = CornerRadius::same(8);
        ui.painter().rect_filled(rect, radius, c.bg_panel);
        let note = match pictures.show(&att.id) {
            Some(PictureState::Ready(picture)) => {
                let texture = picture.texture(ui.ctx());
                let full = texture.resolution_vec2();
                let scale = (rect.width() / full.x).min(rect.height() / full.y).min(1.0);
                let place = Rect::from_center_size(rect.center(), full * scale);
                egui::Image::new((texture.id(), place.size()))
                    .corner_radius(radius)
                    .paint_at(ui, place);
                None
            }
            Some(PictureState::Failed) => Some("Picture not shown. Click to open."),
            Some(PictureState::Loading) | None => Some("Loading picture…"),
        };
        if let Some(note) = note {
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                note,
                theme.typography.body_font(theme.typography.sm),
                c.text_faint,
            );
        }
        let stroke = if resp.has_focus() {
            Stroke::new(2.0, c.accent)
        } else {
            c.border_stroke()
        };
        ui.painter()
            .rect_stroke(rect, radius, stroke, StrokeKind::Inside);
    }
    let resp = resp.on_hover_cursor(CursorIcon::ZoomIn).on_hover_text(name);
    if resp.clicked() {
        actions.push(UiAction::OpenAttachment(att.id.clone()));
    }
}

/// Where the voice cards find the playback state of the visible server tab.
fn playback_id() -> egui::Id {
    egui::Id::unique("voice-playback")
}

pub(super) fn publish_playback(ui: &Ui, playback: Option<&VoicePlayback>) {
    ui.data_mut(|d| match playback {
        Some(p) => {
            d.insert_temp(playback_id(), p.clone());
        }
        None => d.remove::<VoicePlayback>(playback_id()),
    });
}

/// Voice message: play or pause, waveform to seek in, and the time.
pub(super) fn render_voice_note_card(
    ui: &mut Ui,
    theme: &Theme,
    att: &AttachmentItem,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_name = sanitize_display_text(&att.file_name);
    let playback = ui
        .data(|d| d.get_temp::<VoicePlayback>(playback_id()))
        .filter(|p| p.attachment_id == att.id);
    let known_ms = att
        .duration_secs
        .filter(|d| d.is_finite() && *d >= 0.0)
        .map_or(0, |d| (d * 1000.0) as u64);
    let (loading, playing, position, duration) =
        playback.as_ref().map_or((false, false, 0, known_ms), |p| {
            (
                p.loading,
                p.playing,
                p.position_ms,
                p.duration_ms.max(known_ms),
            )
        });
    let share = if duration > 0 {
        safe_unit_f32(position as f32 / duration as f32)
    } else {
        0.0
    };

    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.md))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (play_r, play_resp) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
                let label = if playing {
                    "Pause voice note"
                } else {
                    "Play voice note"
                };
                play_resp.widget_info(|| {
                    WidgetInfo::labeled(Role::Button, true, format!("{label} {safe_name}"))
                });
                if ui.is_rect_visible(play_r) {
                    let fill = if play_resp.hovered() {
                        c.accent_dim
                    } else {
                        c.bg_hover
                    };
                    ui.painter()
                        .circle(play_r.center(), 16.5, fill, c.border_stroke());
                    let ctr = play_r.center();
                    if loading {
                        egui::Spinner::new()
                            .size(16.0)
                            .color(c.accent)
                            .paint_at(ui, Rect::from_center_size(ctr, Vec2::splat(16.0)));
                    } else if playing {
                        for x in [-3.5, 3.5] {
                            let bar =
                                Rect::from_center_size(pos2(ctr.x + x, ctr.y), vec2(3.5, 12.0));
                            ui.painter().rect_filled(bar, CornerRadius::ZERO, c.accent);
                        }
                    } else {
                        let tri = vec![
                            pos2(ctr.x - 4.0, ctr.y - 6.0),
                            pos2(ctr.x + 7.0, ctr.y),
                            pos2(ctr.x - 4.0, ctr.y + 6.0),
                        ];
                        ui.painter()
                            .add(egui::Shape::convex_polygon(tri, c.accent, Stroke::NONE));
                    }
                }
                if play_resp
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(label)
                    .clicked()
                {
                    actions.push(UiAction::ChatTool(ChatToolAction::ToggleVoice(
                        att.id.clone(),
                    )));
                }

                let wave_w = (ui.available_width() - 100.0).clamp(80.0, 220.0);
                let sense = if playback.is_some() {
                    Sense::click()
                } else {
                    Sense::hover()
                };
                let (wave_r, wave_resp) = ui.allocate_exact_size(vec2(wave_w, 26.0), sense);
                if ui.is_rect_visible(wave_r) {
                    // A flat line without a recorded waveform; no made-up shape.
                    let bars = if att.peaks.is_empty() {
                        22
                    } else {
                        att.peaks.len()
                    };
                    let step = wave_r.width() / bars as f32;
                    let bar_w = (step * 0.54).clamp(1.0, 4.0);
                    for i in 0..bars {
                        let amp = att.peaks.get(i).map_or(0.15, |p| f32::from(*p) / 100.0);
                        let bh = (wave_r.height() * amp).max(3.0);
                        let bx = wave_r.left() + (i as f32 + 0.5) * step;
                        let r =
                            Rect::from_center_size(pos2(bx, wave_r.center().y), vec2(bar_w, bh));
                        let played = (i as f32 + 0.5) / bars as f32 <= share;
                        ui.painter().rect_filled(
                            r,
                            CornerRadius::same(2),
                            c.accent.gamma_multiply(if played { 1.0 } else { 0.45 }),
                        );
                    }
                }
                if wave_resp.clicked()
                    && let Some(at) = wave_resp.interact_pointer_pos()
                {
                    let to = safe_unit_f32((at.x - wave_r.left()) / wave_r.width());
                    actions.push(UiAction::ChatTool(ChatToolAction::SeekVoice(to)));
                }

                let time = if playback.is_some() {
                    format!("{} / {}", clock_time(position), clock_time(duration))
                } else {
                    clock_time(duration)
                };
                ui.label(
                    egui::RichText::new(time)
                        .font(theme.typography.mono_font(theme.typography.xs))
                        .color(c.text_faint),
                );
                if icon_button_sized(
                    ui,
                    theme,
                    Icon::Download,
                    "Save voice note",
                    vec2(24.0, 24.0),
                    false,
                    false,
                )
                .clicked()
                {
                    actions.push(UiAction::OpenAttachment(att.id.clone()));
                }
            });
            if let Some(error) = playback.and_then(|p| p.error) {
                ui.label(
                    egui::RichText::new(sanitize_display_text(&error))
                        .size(theme.typography.xs)
                        .color(c.danger),
                );
            }
        });
}

pub(super) fn render_attachment_card(
    ui: &mut Ui,
    theme: &Theme,
    att: &AttachmentItem,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_name = sanitize_display_text(&att.file_name);
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.md))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                badge_pill(ui, theme, file_kind_label(att), BadgeTone::Accent);
                let text_w = (ui.available_width() - 72.0).max(80.0);
                ui.allocate_ui(vec2(text_w, 34.0), |ui| {
                    ui.vertical(|ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&safe_name)
                                    .size(theme.typography.sm)
                                    .strong()
                                    .color(c.text),
                            )
                            .truncate(),
                        );
                        let mut meta = format_bytes(att.size_bytes);
                        if att.encrypted {
                            meta.push_str(" · encrypted");
                        }
                        if let Some(dur) = att.duration_secs
                            && dur.is_finite()
                            && dur >= 0.0
                        {
                            meta.push_str(&format!(" · {dur:.1}s"));
                        }
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(meta)
                                    .font(theme.typography.mono_font(theme.typography.xs))
                                    .color(c.text_faint),
                            )
                            .truncate(),
                        );
                    });
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if button(ui, theme, "Open", ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::OpenAttachment(att.id.clone()));
                    }
                });
            });
            if let Some(p) = att.upload_progress.or(att.download_progress) {
                ui.add_space(4.0);
                ui.add(egui::ProgressBar::new(safe_unit_f32(p)).show_percentage());
            }
        });
}

pub(super) fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MiB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}
