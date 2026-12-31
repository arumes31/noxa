//! Link preview cards.

use egui::{Align2, Color32, CornerRadius, Rect, Sense, Stroke, StrokeKind, Ui, pos2, vec2};

use crate::model::{LinkPreviewKind, UiAction, is_safe_http_url, sanitize_display_text};
use crate::theme::{Theme, rgb};
use crate::widgets::{BadgeTone, ButtonVariant, badge_pill, button};

/// 2-column YouTube / Video Portal / X Post / Generic preview card (`midnight.css`).
pub(super) fn render_link_preview(
    ui: &mut Ui,
    theme: &Theme,
    preview: &crate::model::LinkPreviewCard,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let url_safe = is_safe_http_url(&preview.url);
    let safe_provider = sanitize_display_text(&preview.provider_label);
    let safe_site = sanitize_display_text(&preview.site);
    let safe_url = sanitize_display_text(&preview.url);
    let safe_title = sanitize_display_text(&preview.title);
    let safe_author = sanitize_display_text(&preview.author);
    let safe_desc = sanitize_display_text(&preview.description);

    let accent_bar = match preview.kind {
        LinkPreviewKind::YouTube => rgb(0xff385c),
        LinkPreviewKind::VideoPortal => rgb(0x70b7f5),
        LinkPreviewKind::XPost => c.text_dim,
        LinkPreviewKind::Generic => c.accent,
    };

    let card_w = ui.available_width().clamp(220.0, 544.0);
    let frame_resp = egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_max_width(card_w);
            let show_visual = matches!(
                preview.kind,
                LinkPreviewKind::YouTube | LinkPreviewKind::VideoPortal
            ) && ui.available_width() >= 340.0;

            ui.horizontal_top(|ui| {
                if show_visual {
                    // 144x84 video thumbnail placeholder (`midnight.css .portal-placeholder`)
                    let (thumb_r, _) = ui.allocate_exact_size(vec2(144.0, 84.0), Sense::hover());
                    ui.painter().rect(
                        thumb_r,
                        CornerRadius::same(7),
                        c.bg_hover,
                        c.border_stroke(),
                        StrokeKind::Inside,
                    );
                    if preview.image_blocked {
                        ui.painter().text(
                            thumb_r.center(),
                            Align2::CENTER_CENTER,
                            "Preview blocked",
                            theme.typography.semibold_font(11.0),
                            c.warn,
                        );
                    } else {
                        // Play triangle
                        let ctr = thumb_r.center();
                        ui.painter()
                            .circle_filled(ctr, 16.0, Color32::from_black_alpha(150));
                        ui.painter().add(egui::Shape::convex_polygon(
                            vec![
                                pos2(ctr.x - 4.0, ctr.y - 6.0),
                                pos2(ctr.x + 7.0, ctr.y),
                                pos2(ctr.x - 4.0, ctr.y + 6.0),
                            ],
                            accent_bar,
                            Stroke::NONE,
                        ));
                    }
                    ui.add_space(10.0);
                } else if preview.kind == LinkPreviewKind::XPost {
                    ui.label(
                        egui::RichText::new("X")
                            .font(theme.typography.display_bold_font(20.0))
                            .color(c.text),
                    );
                    ui.add_space(8.0);
                }

                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        let tone = match preview.kind {
                            LinkPreviewKind::YouTube => BadgeTone::Danger,
                            LinkPreviewKind::XPost => BadgeTone::Neutral,
                            LinkPreviewKind::VideoPortal => BadgeTone::Accent,
                            LinkPreviewKind::Generic => BadgeTone::Neutral,
                        };
                        badge_pill(ui, theme, &safe_provider, tone);
                        if preview.image_blocked {
                            badge_pill(ui, theme, "Image blocked", BadgeTone::Warn);
                        }
                    });
                    if !safe_title.is_empty() {
                        ui.label(
                            egui::RichText::new(&safe_title)
                                .size(theme.typography.body)
                                .strong()
                                .color(c.text),
                        );
                    }
                    if !safe_author.is_empty() {
                        ui.label(
                            egui::RichText::new(&safe_author)
                                .size(theme.typography.sm)
                                .color(c.text_dim),
                        );
                    }
                    if !safe_desc.is_empty() {
                        ui.label(
                            egui::RichText::new(&safe_desc)
                                .size(theme.typography.sm)
                                .color(c.text_dim),
                        );
                    }
                    ui.horizontal_wrapped(|ui| {
                        let target_display = if !safe_url.is_empty() {
                            safe_url
                        } else {
                            safe_site
                        };
                        ui.label(
                            egui::RichText::new(target_display)
                                .font(theme.typography.mono_font(theme.typography.xs))
                                .color(c.text_faint),
                        );
                        if url_safe {
                            if button(ui, theme, "Open Link", ButtonVariant::Ghost).clicked() {
                                actions.push(UiAction::OpenLinkUrl(preview.url.clone()));
                            }
                        } else {
                            badge_pill(ui, theme, "Unsafe link blocked", BadgeTone::Danger);
                        }
                    });
                });
            });
        })
        .response;

    // 3px left provider accent stripe
    let bar_r = Rect::from_min_max(
        frame_resp.rect.min,
        pos2(frame_resp.rect.left() + 3.0, frame_resp.rect.bottom()),
    );
    ui.painter()
        .rect_filled(bar_r, CornerRadius::same(2), accent_bar);
}
