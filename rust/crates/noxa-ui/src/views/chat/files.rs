//! 5-column sortable channel file browser.

use egui::{
    Color32, CornerRadius, CursorIcon, Rect, ScrollArea, Sense, Ui, Vec2, WidgetInfo,
    accesskit::Role, pos2, vec2,
};

use super::attachments::format_bytes;
use crate::model::{
    AttachmentItem, FileSortColumn, ServerTabState, UiAction, safe_unit_f32, sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, inline_icon, paint_icon, search_input,
};

/// 5-Column Sortable Channel File Browser (`files.css`):
/// Breadcrumbs, Upload toolbar, Search filter, Storage Quota bar, and sortable 5-column table.
pub(super) fn render_files_pane(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let ch_name = srv
        .active_channel()
        .map(|ch| sanitize_display_text(&ch.name))
        .unwrap_or_else(|| "lobby".to_owned());

    // Toolbar: breadcrumbs + filter + Upload button
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(16, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let crumb_w = (ui.available_width() - 360.0).clamp(90.0, 240.0);
                ui.allocate_ui_with_layout(
                    vec2(crumb_w, 24.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_max_width(crumb_w);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!("# {ch_name}  /  Files"))
                                    .font(theme.typography.semibold_font(theme.typography.sm))
                                    .color(c.text),
                            )
                            .truncate(),
                        );
                    },
                );
                ui.add_space(10.0);
                let search_w = (ui.available_width() - 120.0).clamp(110.0, 260.0);
                ui.allocate_ui(vec2(search_w, 28.0), |ui| {
                    search_input(
                        ui,
                        theme,
                        "files-browser-filter",
                        &mut srv.file_search_query,
                        "Filter files…",
                        "Filter channel files",
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if button(ui, theme, "Upload File", ButtonVariant::Primary).clicked() {
                        actions.push(UiAction::TriggerAttachFiles);
                    }
                });
            });
        });

    let all_files: Vec<AttachmentItem> = srv
        .messages
        .iter()
        .flat_map(|m| m.attachments.iter().cloned())
        .collect();
    let total_bytes: u64 = all_files
        .iter()
        .fold(0_u64, |acc, a| acc.saturating_add(a.size_bytes));

    // Storage Quota summary bar
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(16, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "{} {} · {}",
                        all_files.len(),
                        if all_files.len() == 1 {
                            "file"
                        } else {
                            "files"
                        },
                        format_bytes(total_bytes)
                    ))
                    .font(theme.typography.mono_font(theme.typography.xs))
                    .color(c.text_dim),
                );
                let quota_limit = 250_u64 * 1_048_576; // 250 MiB visual bar scale
                let frac = safe_unit_f32((total_bytes as f64 / quota_limit as f64) as f32);
                let (bar_r, _) = ui.allocate_exact_size(vec2(120.0, 6.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar_r, CornerRadius::same(3), c.bg_panel);
                if frac > 0.0 {
                    let fill = Rect::from_min_size(
                        bar_r.min,
                        vec2((bar_r.width() * frac).max(4.0), bar_r.height()),
                    );
                    ui.painter()
                        .rect_filled(fill, CornerRadius::same(3), c.accent);
                }
            });
        });

    ui.separator();

    let query = srv.file_search_query.trim().to_ascii_lowercase();
    let mut files: Vec<AttachmentItem> = all_files
        .into_iter()
        .filter(|a| {
            query.is_empty()
                || a.file_name.to_ascii_lowercase().contains(&query)
                || a.mime_type.to_ascii_lowercase().contains(&query)
        })
        .collect();

    let sort_col = srv.file_sort_col;
    let sort_desc = srv.file_sort_desc;
    files.sort_by(|a, b| {
        let ord = match sort_col {
            FileSortColumn::Name => a
                .file_name
                .to_ascii_lowercase()
                .cmp(&b.file_name.to_ascii_lowercase()),
            FileSortColumn::Kind => file_kind_label(a).cmp(file_kind_label(b)),
            FileSortColumn::Size => a.size_bytes.cmp(&b.size_bytes),
            FileSortColumn::Encrypted => a.encrypted.cmp(&b.encrypted),
        };
        if sort_desc { ord.reverse() } else { ord }
    });

    if files.is_empty() {
        egui::Frame::NONE
            .inner_margin(egui::Margin::same(18))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(if query.is_empty() {
                        "No shared files in this channel yet."
                    } else {
                        "No files match the current filter."
                    })
                    .color(c.text_faint)
                    .italics(),
                );
            });
        return;
    }

    // 5-column sortable header row: Name | Type | Size | Security | Action
    let total_w = (ui.available_width() - 32.0).max(320.0);
    let col_action = 72.0;
    let col_enc = 88.0;
    let col_size = 84.0;
    let col_kind = 68.0;
    let col_name = (total_w - col_action - col_enc - col_size - col_kind - 40.0).max(100.0);

    egui::Frame::NONE
        .fill(c.bg_raised)
        .inner_margin(egui::Margin::symmetric(16, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                render_file_sort_header(ui, theme, "Name", FileSortColumn::Name, col_name, srv);
                render_file_sort_header(ui, theme, "Type", FileSortColumn::Kind, col_kind, srv);
                render_file_sort_header(ui, theme, "Size", FileSortColumn::Size, col_size, srv);
                render_file_sort_header(
                    ui,
                    theme,
                    "Security",
                    FileSortColumn::Encrypted,
                    col_enc,
                    srv,
                );
                ui.allocate_ui(vec2(col_action, 22.0), |ui| {
                    ui.label(
                        egui::RichText::new("Action")
                            .font(theme.typography.semibold_font(theme.typography.xs))
                            .color(c.text_faint),
                    );
                });
            });
        });
    ui.separator();

    ScrollArea::vertical()
        .id_salt("channel-files-scroll")
        .auto_shrink([false, false])
        .show_rows(ui, 44.0, files.len(), |ui, row_range| {
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(16, 4))
                .show(ui, |ui| {
                    for idx in row_range {
                        let att = &files[idx];
                        let safe_name = sanitize_display_text(&att.file_name);
                        let row_bg = if idx % 2 == 1 {
                            c.bg_raised.gamma_multiply(0.45)
                        } else {
                            Color32::TRANSPARENT
                        };
                        egui::Frame::NONE
                            .fill(row_bg)
                            .corner_radius(CornerRadius::same(theme.radius.sm))
                            .inner_margin(egui::Margin::symmetric(4, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.allocate_ui_with_layout(
                                        vec2(col_name, 26.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.set_max_width(col_name);
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&safe_name)
                                                        .size(theme.typography.sm)
                                                        .strong()
                                                        .color(c.text),
                                                )
                                                .truncate(),
                                            );
                                        },
                                    );
                                    ui.allocate_ui(vec2(col_kind, 26.0), |ui| {
                                        badge_pill(
                                            ui,
                                            theme,
                                            file_kind_label(att),
                                            BadgeTone::Neutral,
                                        );
                                    });
                                    ui.allocate_ui(vec2(col_size, 26.0), |ui| {
                                        ui.label(
                                            egui::RichText::new(format_bytes(att.size_bytes))
                                                .font(
                                                    theme.typography.mono_font(theme.typography.xs),
                                                )
                                                .color(c.text_dim),
                                        );
                                    });
                                    ui.allocate_ui(vec2(col_enc, 26.0), |ui| {
                                        if att.encrypted {
                                            ui.horizontal(|ui| {
                                                inline_icon(ui, Icon::Lock, 12.0, c.online);
                                                ui.label(
                                                    egui::RichText::new("E2EE")
                                                        .size(theme.typography.xs)
                                                        .color(c.online),
                                                );
                                            });
                                        } else {
                                            ui.label(
                                                egui::RichText::new("Standard")
                                                    .size(theme.typography.xs)
                                                    .color(c.text_faint),
                                            );
                                        }
                                    });
                                    ui.allocate_ui(vec2(col_action, 26.0), |ui| {
                                        if button(ui, theme, "Open", ButtonVariant::Secondary)
                                            .clicked()
                                        {
                                            actions.push(UiAction::OpenAttachment(att.id.clone()));
                                        }
                                    });
                                });
                                if let Some(p) = att.upload_progress.or(att.download_progress) {
                                    ui.add_space(4.0);
                                    ui.add(
                                        egui::ProgressBar::new(safe_unit_f32(p)).show_percentage(),
                                    );
                                }
                            });
                    }
                });
        });
}

fn render_file_sort_header(
    ui: &mut Ui,
    theme: &Theme,
    label: &str,
    col: FileSortColumn,
    width: f32,
    srv: &mut ServerTabState,
) {
    let c = &theme.colors;
    let active = srv.file_sort_col == col;
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 22.0), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("Sort by {label}")));
    if ui.is_rect_visible(rect) {
        let fg = if active || resp.hovered() {
            c.text
        } else {
            c.text_faint
        };
        let g = ui.painter().layout_no_wrap(
            label.to_owned(),
            theme.typography.semibold_font(theme.typography.xs),
            fg,
        );
        let text_w = g.size().x;
        ui.painter()
            .galley(pos2(rect.left(), rect.center().y - g.size().y * 0.5), g, fg);
        if active {
            let icon = if srv.file_sort_desc {
                Icon::ChevronDown
            } else {
                Icon::ChevronUp
            };
            paint_icon(
                ui,
                icon,
                Rect::from_center_size(
                    pos2(rect.left() + text_w + 10.0, rect.center().y),
                    Vec2::splat(11.0),
                ),
                c.accent,
            );
        }
    }
    if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
        if srv.file_sort_col == col {
            srv.file_sort_desc = !srv.file_sort_desc;
        } else {
            srv.file_sort_col = col;
            srv.file_sort_desc = false;
        }
    }
}

pub(super) fn file_kind_label(att: &AttachmentItem) -> &'static str {
    if att.is_voice_note {
        "VOICE"
    } else if att.mime_type.starts_with("image/") {
        "IMAGE"
    } else if att.mime_type.starts_with("video/") {
        "VIDEO"
    } else if att.mime_type == "application/pdf" || att.file_name.ends_with(".pdf") {
        "PDF"
    } else {
        "FILE"
    }
}
