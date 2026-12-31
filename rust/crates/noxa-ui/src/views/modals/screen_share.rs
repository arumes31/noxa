//! Screen-share source picker dialog.

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Id, Rect, ScrollArea, Sense, Stroke, StrokeKind, Ui,
    WidgetInfo, pos2, vec2,
};

use crate::model::{DialogState, UiAction, UiState, sanitize_display_text};
use crate::theme::{Theme, blend};
use crate::widgets::{ButtonVariant, Icon, button, button_enabled, modal_frame, paint_icon};

#[derive(Clone, Default)]
pub(super) struct ScreenShareThumbCache {
    scan_gen: u64,
    textures: std::collections::HashMap<String, egui::TextureHandle>,
}

pub(super) fn render_screen_share_picker_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let mut start_req: Option<(String, bool, String)> = None;
    let mut refresh_clicked = false;
    let mut cancel_clicked = false;

    let closed = modal_frame(
        ctx,
        theme,
        "screen-share-picker-modal",
        "Share your screen",
        vec2(660.0, 520.0),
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

            let scroll_h = (ui.available_height() - 96.0).max(160.0);
            ScrollArea::vertical()
                .id_salt("screen_share_sources_scroll")
                .max_height(scroll_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if state.screen_share_picker.loading
                        && state.screen_share_picker.sources.is_empty()
                    {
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
                    if state.screen_share_picker.sources.is_empty() {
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

                    let render_group = |ui: &mut Ui,
                                        heading: &str,
                                        want_display: bool,
                                        picker: &mut crate::model::ScreenSharePickerState| {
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
                        let cols =
                            ((ui.available_width() / (card_w + 8.0)).floor() as usize).max(1);
                        for chunk in matching.chunks(cols) {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                for &idx in chunk {
                                    let src = &picker.sources[idx];
                                    let is_selected =
                                        picker.selected_source_id.as_deref() == Some(&src.id);
                                    let title = sanitize_display_text(&src.title);
                                    let (rect, resp) = ui
                                        .allocate_exact_size(vec2(card_w, card_h), Sense::click());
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
                                    if let Some((tw, th, ref rgba)) = src.thumbnail_rgba
                                        && tw > 0
                                        && th > 0
                                        && (tw as usize)
                                            .checked_mul(th as usize)
                                            .and_then(|n| n.checked_mul(4))
                                            == Some(rgba.len())
                                    {
                                        let cache_id = Id::unique("screen_share_picker_thumbs");
                                        let scan_gen = picker.scan_gen;
                                        let cached = ui.ctx().data_mut(|d| {
                                            let cache = d.get_temp_mut_or_default::<ScreenShareThumbCache>(cache_id);
                                            if cache.scan_gen != scan_gen {
                                                cache.scan_gen = scan_gen;
                                                cache.textures.clear();
                                            }
                                            cache.textures.get(&src.id).cloned()
                                        });
                                        let tex = match cached {
                                            Some(t) => t,
                                            None => {
                                                let tex_id = format!(
                                                    "screen_thumb_{scan_gen}_{}",
                                                    src.id
                                                );
                                                let img = egui::ColorImage::from_rgba_unmultiplied(
                                                    [tw as usize, th as usize],
                                                    rgba,
                                                );
                                                let t = ui.ctx().load_texture(
                                                    tex_id,
                                                    img,
                                                    egui::TextureOptions::LINEAR,
                                                );
                                                ui.ctx().data_mut(|d| {
                                                    let cache = d.get_temp_mut_or_default::<ScreenShareThumbCache>(cache_id);
                                                    if cache.scan_gen == scan_gen {
                                                        cache
                                                            .textures
                                                            .insert(src.id.clone(), t.clone());
                                                    }
                                                });
                                                t
                                            }
                                        };
                                        let aspect = (tw as f32) / (th as f32);
                                        let box_aspect = thumb_rect.width() / thumb_rect.height();
                                        let draw_rect = if aspect > box_aspect {
                                            let h = thumb_rect.width() / aspect;
                                            Rect::from_center_size(
                                                thumb_rect.center(),
                                                vec2(thumb_rect.width(), h),
                                            )
                                        } else {
                                            let w = thumb_rect.height() * aspect;
                                            Rect::from_center_size(
                                                thumb_rect.center(),
                                                vec2(w, thumb_rect.height()),
                                            )
                                        };
                                        ui.painter().image(
                                            tex.id(),
                                            draw_rect,
                                            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                                            Color32::WHITE,
                                        );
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
                                    if clicked {
                                        picker.selected_source_id = Some(src.id.clone());
                                    }
                                }
                            });
                            ui.add_space(8.0);
                        }
                        ui.add_space(6.0);
                    };

                    render_group(ui, "SCREENS", true, &mut state.screen_share_picker);
                    render_group(ui, "WINDOWS", false, &mut state.screen_share_picker);
                });

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Quality")
                        .size(theme.typography.xs)
                        .color(theme.colors.text_dim),
                );
                let quality_choices = ["auto", "1080p60", "1080p30", "720p30"];
                let quality_label = |q: &str| match q {
                    "1080p60" => "1080p · 60 FPS",
                    "1080p30" => "1080p · 30 FPS",
                    "720p30" => "720p · 30 FPS",
                    _ => "Auto",
                };
                egui::ComboBox::from_id_salt("screen_share_quality_combo")
                    .selected_text(quality_label(&state.screen_share_picker.quality))
                    .width(136.0)
                    .show_ui(ui, |ui| {
                        for q in quality_choices {
                            if ui
                                .selectable_label(
                                    state.screen_share_picker.quality == q,
                                    quality_label(q),
                                )
                                .clicked()
                            {
                                state.screen_share_picker.quality = q.to_owned();
                            }
                        }
                    });
                ui.add_space(10.0);
                ui.checkbox(
                    &mut state.screen_share_picker.include_audio,
                    "Share system audio",
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let can_start = state.screen_share_picker.selected_source_id.is_some();
                    if button_enabled(ui, theme, "Share", ButtonVariant::Primary, can_start)
                        .clicked()
                        && let Some(src_id) = state.screen_share_picker.selected_source_id.clone()
                    {
                        start_req = Some((
                            src_id,
                            state.screen_share_picker.include_audio,
                            state.screen_share_picker.quality.clone(),
                        ));
                    }
                    if button(ui, theme, "Cancel", ButtonVariant::Ghost).clicked() {
                        cancel_clicked = true;
                    }
                });
            });
        },
    );

    if refresh_clicked {
        actions.push(UiAction::RefreshScreenShareSources);
    }
    if let Some((source_id, include_audio, quality)) = start_req {
        state.dialog = DialogState::None;
        actions.push(UiAction::StartScreenShare {
            source_id,
            include_audio,
            quality,
        });
    } else if closed || cancel_clicked {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}
