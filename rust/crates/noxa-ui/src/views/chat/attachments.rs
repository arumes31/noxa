//! File chips, attachment cards and voice notes.

use std::hash::{Hash, Hasher};

use egui::{
    Align2, CornerRadius, CursorIcon, Rect, Sense, Stroke, Ui, Vec2, WidgetInfo, accesskit::Role,
    pos2, vec2,
};

use super::files::file_kind_label;
use crate::model::{AttachmentItem, UiAction, safe_unit_f32, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{BadgeTone, ButtonVariant, Icon, badge_pill, button, paint_icon};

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

/// Voice Note player card with round play button, deterministic 22-bar waveform, and duration.
pub(super) fn render_voice_note_card(
    ui: &mut Ui,
    theme: &Theme,
    att: &AttachmentItem,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_name = sanitize_display_text(&att.file_name);
    let dur_text = att
        .duration_secs
        .filter(|d| d.is_finite() && *d >= 0.0)
        .map(|d| {
            let secs = d.round() as u32;
            format!("{}:{:02}", secs / 60, secs % 60)
        })
        .unwrap_or_else(|| "0:00".to_owned());

    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.md))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                // Round play button (icon-only -> tooltip)
                let (play_r, play_resp) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
                play_resp.widget_info(|| {
                    WidgetInfo::labeled(Role::Button, true, format!("Play voice note {safe_name}"))
                });
                if ui.is_rect_visible(play_r) {
                    ui.painter().circle(
                        play_r.center(),
                        16.5,
                        if play_resp.hovered() {
                            c.accent_dim
                        } else {
                            c.bg_hover
                        },
                        c.border_stroke(),
                    );
                    let ctr = play_r.center();
                    let tri = vec![
                        pos2(ctr.x - 4.0, ctr.y - 6.0),
                        pos2(ctr.x + 7.0, ctr.y),
                        pos2(ctr.x - 4.0, ctr.y + 6.0),
                    ];
                    ui.painter()
                        .add(egui::Shape::convex_polygon(tri, c.accent, Stroke::NONE));
                }
                if play_resp
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text("Play voice note")
                    .clicked()
                {
                    actions.push(UiAction::OpenAttachment(att.id.clone()));
                }

                // 22-bar deterministic waveform
                let wave_w = (ui.available_width() - 62.0).clamp(110.0, 220.0);
                let (wave_r, _) = ui.allocate_exact_size(vec2(wave_w, 26.0), Sense::hover());
                if ui.is_rect_visible(wave_r) {
                    let bars = 22usize;
                    let step = wave_r.width() / bars as f32;
                    let bar_w = (step * 0.54).clamp(2.0, 4.0);
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    att.id.hash(&mut h);
                    let seed = h.finish();
                    for i in 0..bars {
                        let mix = seed
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add((i as u64 + 1).wrapping_mul(1442695040888963407));
                        let amp = 0.24 + ((mix >> 48) as f32 / 65535.0) * 0.72;
                        let bh = (wave_r.height() * amp).max(4.0);
                        let bx = wave_r.left() + (i as f32 + 0.5) * step;
                        let r =
                            Rect::from_center_size(pos2(bx, wave_r.center().y), vec2(bar_w, bh));
                        ui.painter().rect_filled(
                            r,
                            CornerRadius::same(2),
                            c.accent.gamma_multiply(0.68),
                        );
                    }
                }

                ui.label(
                    egui::RichText::new(&dur_text)
                        .font(theme.typography.mono_font(theme.typography.xs))
                        .color(c.text_faint),
                );
            });
            if let Some(p) = att.upload_progress.or(att.download_progress) {
                ui.add_space(4.0);
                ui.add(egui::ProgressBar::new(safe_unit_f32(p)).show_percentage());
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
