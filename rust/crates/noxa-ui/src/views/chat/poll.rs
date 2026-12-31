//! Poll card.

use egui::{
    Align2, CornerRadius, CursorIcon, Rect, Sense, Stroke, StrokeKind, Ui, WidgetInfo,
    accesskit::Role, pos2, vec2,
};

use crate::model::{UiAction, safe_unit_f32, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{BadgeTone, Icon, badge_pill, inline_icon};

/// Proportional progress-bar Poll card (`midnight.css .poll-card`).
pub(super) fn render_poll_card(
    ui: &mut Ui,
    theme: &Theme,
    poll: &crate::model::PollItem,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_q = sanitize_display_text(&poll.question);
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.lg))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                inline_icon(ui, Icon::Poll, 15.0, c.accent);
                ui.label(
                    egui::RichText::new(&safe_q)
                        .size(theme.typography.body)
                        .strong()
                        .color(c.text),
                );
                if poll.closed {
                    badge_pill(ui, theme, "Closed", BadgeTone::Neutral);
                }
            });
            ui.add_space(6.0);

            let bar_w = ui.available_width().clamp(160.0, 460.0);
            for opt in &poll.options {
                let pct = if poll.total_votes > 0 {
                    safe_unit_f32(opt.votes as f32 / poll.total_votes as f32)
                } else {
                    0.0
                };
                let safe_opt = sanitize_display_text(&opt.label);
                let (rect, resp) = ui.allocate_exact_size(
                    vec2(bar_w, 32.0),
                    if poll.closed {
                        Sense::hover()
                    } else {
                        Sense::click()
                    },
                );
                resp.widget_info(|| {
                    WidgetInfo::selected(Role::Button, !poll.closed, opt.voted_by_self, &safe_opt)
                });
                if ui.is_rect_visible(rect) {
                    let base_bg = if resp.hovered() && !poll.closed {
                        c.bg_hover
                    } else {
                        c.bg_raised
                    };
                    let border = if opt.voted_by_self {
                        c.border_accent
                    } else {
                        c.border
                    };
                    ui.painter().rect(
                        rect,
                        CornerRadius::same(theme.radius.sm),
                        base_bg,
                        Stroke::new(1.0, border),
                        StrokeKind::Inside,
                    );
                    if pct > 0.0 {
                        let fill_w = (rect.width() * pct).max(4.0);
                        let fill_r =
                            Rect::from_min_size(rect.min, vec2(fill_w, rect.height())).shrink(1.0);
                        let bar_col = if opt.voted_by_self {
                            c.accent.gamma_multiply(0.32)
                        } else {
                            c.accent.gamma_multiply(0.16)
                        };
                        ui.painter().rect_filled(
                            fill_r,
                            CornerRadius::same(theme.radius.sm),
                            bar_col,
                        );
                    }
                    let stats = format!("{} ({:.0}%)", opt.votes, pct * 100.0);
                    ui.painter().text(
                        pos2(rect.right() - 10.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        &stats,
                        theme.typography.mono_font(theme.typography.xs),
                        c.text_dim,
                    );
                    let lbl_clip = Rect::from_min_max(
                        pos2(rect.left() + 10.0, rect.top()),
                        pos2((rect.right() - 84.0).max(rect.left() + 40.0), rect.bottom()),
                    );
                    ui.painter().with_clip_rect(lbl_clip).text(
                        pos2(rect.left() + 10.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        &safe_opt,
                        if opt.voted_by_self {
                            theme.typography.semibold_font(theme.typography.sm)
                        } else {
                            theme.typography.body_font(theme.typography.sm)
                        },
                        c.text,
                    );
                }
                if !poll.closed && resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                    actions.push(UiAction::VotePoll {
                        poll_id: poll.id.clone(),
                        option_id: opt.id.clone(),
                    });
                }
                ui.add_space(4.0);
            }

            ui.label(
                egui::RichText::new(format!(
                    "{} total {}",
                    poll.total_votes,
                    if poll.total_votes == 1 {
                        "vote"
                    } else {
                        "votes"
                    }
                ))
                .font(theme.typography.mono_font(theme.typography.xs))
                .color(c.text_faint),
            );
        });
}
