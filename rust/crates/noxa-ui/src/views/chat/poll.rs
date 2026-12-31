//! Poll card.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use egui::{
    Align2, CornerRadius, CursorIcon, Rect, Sense, Stroke, StrokeKind, Ui, WidgetInfo,
    accesskit::Role, pos2, vec2,
};

use crate::model::{UiAction, safe_unit_f32, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{BadgeTone, ButtonVariant, Icon, badge_pill, button_enabled, inline_icon};

fn time_left(seconds: i64) -> String {
    let minutes = seconds.max(1).div_euclid(60) + i64::from(seconds.rem_euclid(60) > 0);
    match (minutes / 1440, minutes / 60 % 24, minutes % 60) {
        (0, 0, m) => format!("{m} min"),
        (0, h, m) => format!("{h} h {m} min"),
        (d, h, _) => format!("{d} d {h} h"),
    }
}

/// Proportional progress-bar Poll card (`midnight.css .poll-card`).
pub(super) fn render_poll_card(
    ui: &mut Ui,
    theme: &Theme,
    poll: &crate::model::PollItem,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let left = poll.closes_at - now;
    let closed = poll.closed || (poll.closes_at > 0 && left <= 0);
    let can_vote = !closed && !poll.busy;
    if !closed && poll.closes_at > 0 {
        // Keeps the remaining time current and closes the card on time.
        let next = u64::try_from(left.clamp(1, 30)).unwrap_or(30);
        ui.ctx().request_repaint_after(Duration::from_secs(next));
    }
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
                if closed {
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
                    if can_vote {
                        Sense::click()
                    } else {
                        Sense::hover()
                    },
                );
                resp.widget_info(|| {
                    WidgetInfo::selected(Role::Button, can_vote, opt.voted_by_self, &safe_opt)
                });
                if ui.is_rect_visible(rect) {
                    let base_bg = if resp.hovered() && can_vote {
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
                if can_vote && resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                    actions.push(UiAction::VotePoll {
                        poll_id: poll.id.clone(),
                        option_id: opt.id.clone(),
                    });
                }
                ui.add_space(4.0);
            }

            let mut status = format!(
                "{} {}",
                poll.total_votes,
                if poll.total_votes == 1 {
                    "voter"
                } else {
                    "voters"
                }
            );
            if !closed && poll.closes_at > 0 {
                status.push_str(&format!(" · closes in {}", time_left(left)));
            }
            if poll.busy {
                status.push_str(" · updating…");
            }
            ui.label(
                egui::RichText::new(status)
                    .font(theme.typography.mono_font(theme.typography.xs))
                    .color(c.text_faint),
            );
            if let Some(error) = &poll.error {
                ui.label(
                    egui::RichText::new(sanitize_display_text(error))
                        .size(theme.typography.sm)
                        .color(c.danger),
                );
            }
            // The server decides who may close it, so moderators see it too.
            if !closed
                && let Ok(message_id) = poll.id.parse()
                && button_enabled(ui, theme, "Close poll", ButtonVariant::Ghost, can_vote).clicked()
            {
                actions.push(UiAction::ClosePoll(message_id));
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PollItem, PollOptionItem};
    use crate::theme::ThemeId;

    /// Labels and disabled state of everything the card shows.
    fn shown(poll: &PollItem) -> Vec<(String, bool)> {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let theme = Theme::from_id(ThemeId::default());
        theme.apply(&ctx);
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            render_poll_card(ui, &theme, poll, &mut Vec::new());
        });
        out.textures_delta.clear();
        out.platform_output
            .accesskit_update
            .expect("accesskit")
            .nodes
            .iter()
            .filter_map(|(_, n)| {
                let text = n.label().or_else(|| n.value())?;
                Some((text.to_owned(), n.is_disabled()))
            })
            .collect()
    }

    #[test]
    fn card_shows_failures_and_locks_while_a_request_runs() {
        let mut poll = PollItem {
            id: "5".to_owned(),
            options: vec![PollOptionItem {
                label: "Tea".to_owned(),
                ..Default::default()
            }],
            closes_at: i64::MAX / 2000,
            error: Some("Poll failed: no permission".to_owned()),
            ..Default::default()
        };
        let labels = shown(&poll);
        assert!(labels.contains(&("Poll failed: no permission".to_owned(), false)));
        assert!(labels.contains(&("Tea".to_owned(), false)));
        assert!(labels.iter().any(|(l, _)| l.contains("closes in")));
        poll.busy = true;
        let labels = shown(&poll);
        assert!(labels.contains(&("Tea".to_owned(), true)));
        assert!(labels.contains(&("Close poll".to_owned(), true)));
        poll.closes_at = 1;
        assert!(shown(&poll).contains(&("Closed".to_owned(), false)));
    }

    #[test]
    fn time_left_rounds_up() {
        assert_eq!(time_left(1), "1 min");
        assert_eq!(time_left(3_660), "1 h 1 min");
        assert_eq!(time_left(90_000), "1 d 1 h");
    }
}
