//! Administration tab: channel access and invites.

use egui::{CornerRadius, TextEdit, Ui, WidgetInfo, accesskit::Role};

use crate::model::{UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, button_enabled};

/// The server knows exactly these two kinds of invite (`ChannelInviteRequest::valid`).
fn access_label(kind: &str) -> &'static str {
    if kind == "guest" {
        "Members and guests"
    } else {
        "Registered members"
    }
}

pub(super) fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    active_ch_id: i64,
    active_ch_name: String,
) {
    let c = &theme.colors;

    // 3 Summary Cards (`midnight.css .access-summary`) + Access kind selector + Copy Link
    let access_kind = if state.admin_panel.invite_access_kind == "guest" {
        "guest"
    } else {
        "member"
    };
    let target_ch_id = if state.admin_panel.invite_channel_id > 0 {
        state.admin_panel.invite_channel_id
    } else {
        active_ch_id
    };
    let target_ch_name = state
        .active_server()
        .and_then(|s| s.channels.iter().find(|ch| ch.id == target_ch_id))
        .map(|ch| sanitize_display_text(&ch.name))
        .unwrap_or_else(|| active_ch_name.clone());
    let has_link = !state.admin_panel.invite_url.trim().is_empty();
    let is_active = state.admin_panel.invite_active || has_link;
    let link_access = match state.admin_panel.invite_link_access.as_str() {
        "" => "—",
        kind => access_label(kind),
    };
    let card_w = ((ui.available_width() - 24.0) / 3.0).max(120.0);
    ui.horizontal(|ui| {
        for (title, val, tone_col) in [
            ("Channel", format!("# {target_ch_name}"), c.text),
            ("Link Works For", link_access.to_owned(), c.online),
            (
                "Invite Link",
                if is_active { "Active" } else { "None" }.to_owned(),
                if is_active { c.accent } else { c.text_faint },
            ),
        ] {
            egui::Frame::NONE
                .fill(c.bg_panel)
                .stroke(c.border_stroke())
                .corner_radius(CornerRadius::same(theme.radius.md))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width((card_w - 24.0).max(90.0));
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new(title)
                                .size(theme.typography.xs)
                                .color(c.text_faint),
                        );
                        ui.add_space(3.0);
                        ui.label(
                            egui::RichText::new(val)
                                .font(theme.typography.semibold_font(theme.typography.md))
                                .color(tone_col),
                        );
                    });
                });
        }
    });
    ui.add_space(12.0);

    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Who may use the invite:")
                .size(theme.typography.sm)
                .color(c.text_dim),
        );
        egui::ComboBox::from_id_salt("invite-access-kind")
            .selected_text(access_label(access_kind))
            .width(160.0)
            .show_ui(ui, |ui| {
                for opt in ["member", "guest"] {
                    if ui
                        .selectable_label(access_kind == opt, access_label(opt))
                        .clicked()
                    {
                        state.admin_panel.invite_access_kind = opt.to_owned();
                    }
                }
            });
    });
    ui.add_space(8.0);
    ui.label(
        egui::RichText::new("Channel Invite Link")
            .strong()
            .color(c.text),
    );
    ui.add_space(4.0);
    let clean_url = sanitize_display_text(&state.admin_panel.invite_url);
    let url_hint = if is_active && !has_link {
        "Active invite link (regenerate to reveal a new URL)"
    } else {
        "No active invite link"
    };
    ui.horizontal(|ui| {
        let url_w = (ui.available_width() - 108.0).max(160.0);
        let mut readonly_slice = clean_url.as_str();
        let url_resp = ui.add(
            TextEdit::singleline(&mut readonly_slice)
                .id_salt("invite-url")
                .hint_text(url_hint)
                .desired_width(url_w)
                .font(theme.typography.mono_font(theme.typography.sm))
                .text_color(c.text),
        );
        url_resp.widget_info(|| WidgetInfo::labeled(Role::TextInput, true, "Channel invite link"));
        if button_enabled(ui, theme, "Copy Link", ButtonVariant::Secondary, has_link).clicked() {
            actions.push(UiAction::CopyText(clean_url.clone()));
        }
    });
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        if button(ui, theme, "Regenerate Invite", ButtonVariant::Primary).clicked() {
            state.admin_panel.invite_channel_id = target_ch_id;
            state.admin_panel.invite_access_kind = access_kind.to_owned();
            actions.push(UiAction::RegenerateChannelInvite {
                channel_id: target_ch_id,
                access_kind: access_kind.to_owned(),
            });
        }
        if button_enabled(ui, theme, "Revoke Invite", ButtonVariant::Danger, is_active).clicked() {
            state.admin_panel.invite_channel_id = target_ch_id;
            actions.push(UiAction::RevokeChannelInvite {
                channel_id: target_ch_id,
            });
        }
    });
}
