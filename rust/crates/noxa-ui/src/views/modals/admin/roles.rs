//! Administration tab: roles and capability matrix.

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Rect, ScrollArea, Sense, Stroke, StrokeKind, Ui,
    WidgetInfo, accesskit::Role, pos2, vec2,
};

use super::role_tools;
use crate::model::{AdminTab, RolesAction, UiAction, UiState, sanitize_display_text};
use crate::theme::{Theme, parse_hex_color};
use crate::widgets::{BadgeTone, ButtonVariant, badge_pill, button, button_enabled, toggle_switch};

pub(super) fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    body_h: f32,
) {
    let c = &theme.colors;

    // 2-column Roles Manager (`roles-ui.js`): left role list, right capability matrix
    let sel_valid = state
        .admin_panel
        .selected_role_id
        .as_deref()
        .is_some_and(|id| state.admin_panel.roles.iter().any(|r| r.id == id));
    if !sel_valid {
        state.admin_panel.selected_role_id = state.admin_panel.roles.first().map(|r| r.id.clone());
    }
    let selected_id = state.admin_panel.selected_role_id.clone();
    let mut next_selected = selected_id.clone();
    let mut save_role = None;
    let mut out = Vec::new();

    ui.horizontal_top(|ui| {
        // Left roles rail
        egui::Frame::NONE
            .fill(c.bg_panel)
            .stroke(c.border_stroke())
            .corner_radius(CornerRadius::same(theme.radius.md))
            .inner_margin(egui::Margin::same(8))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width(220.0);
                    ui.label(
                        egui::RichText::new(format!("ROLES ({})", state.admin_panel.roles.len()))
                            .font(theme.typography.semibold_font(10.5))
                            .color(c.text_faint),
                    );
                    ui.add_space(6.0);
                    ScrollArea::vertical()
                        .id_salt("admin-roles-list")
                        .max_height((body_h - 200.0).max(80.0))
                        .show(ui, |ui| {
                            for role in &state.admin_panel.roles {
                                let is_sel = selected_id.as_deref() == Some(role.id.as_str());
                                let safe_name = sanitize_display_text(&role.name);
                                let dot_col = parse_hex_color(&role.color_hex).unwrap_or(c.accent);
                                let row_w = ui.available_width().max(140.0);
                                let (r, resp) =
                                    ui.allocate_exact_size(vec2(row_w, 34.0), Sense::click());
                                resp.widget_info(|| {
                                    WidgetInfo::selected(Role::ListItem, true, is_sel, &safe_name)
                                });
                                if ui.is_rect_visible(r) {
                                    let fill = if is_sel {
                                        c.accent_dim
                                    } else if resp.hovered() {
                                        c.bg_hover
                                    } else {
                                        Color32::TRANSPARENT
                                    };
                                    ui.painter().rect_filled(r, CornerRadius::same(6), fill);
                                    if resp.has_focus() {
                                        ui.painter().rect_stroke(
                                            r.shrink(1.0),
                                            CornerRadius::same(6),
                                            Stroke::new(2.0, c.border_accent),
                                            StrokeKind::Inside,
                                        );
                                    }
                                    ui.painter().circle_filled(
                                        pos2(r.left() + 12.0, r.center().y),
                                        4.5,
                                        dot_col,
                                    );
                                    ui.painter().text(
                                        pos2(r.right() - 8.0, r.center().y),
                                        Align2::RIGHT_CENTER,
                                        role.member_count.to_string(),
                                        theme.typography.mono_font(10.5),
                                        c.text_faint,
                                    );
                                    let clip = Rect::from_min_max(
                                        pos2(r.left() + 24.0, r.top()),
                                        pos2(r.right() - 32.0, r.bottom()),
                                    );
                                    ui.painter().with_clip_rect(clip).text(
                                        pos2(r.left() + 24.0, r.center().y),
                                        Align2::LEFT_CENTER,
                                        &safe_name,
                                        theme.typography.semibold_font(theme.typography.sm),
                                        if is_sel { c.text } else { c.text_dim },
                                    );
                                }
                                if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                                    next_selected = Some(role.id.clone());
                                }
                                ui.add_space(2.0);
                            }
                        });
                    ui.add_space(6.0);
                    role_tools::new_role(ui, theme, &mut state.admin_panel, &mut out);
                });
            });

        ui.add_space(10.0);

        // Right capability matrix for the selected role
        ScrollArea::vertical()
            .id_salt("admin-role-caps")
            .max_height(body_h)
            .show(ui, |ui| {
                let edited = state.admin_panel.roles_are_edited();
                let busy = state.admin_panel.role_tools.busy;
                if let Some(role) = state
                    .admin_panel
                    .roles
                    .iter_mut()
                    .find(|r| selected_id.as_deref() == Some(r.id.as_str()))
                {
                    let safe_role = sanitize_display_text(&role.name);
                    ui.push_id(role.id.clone(), |ui| {
                        egui::Frame::NONE
                            .fill(c.bg_panel)
                            .stroke(c.border_stroke())
                            .corner_radius(CornerRadius::same(theme.radius.md))
                            .inner_margin(egui::Margin::same(14))
                            .show(ui, |ui| {
                                ui.vertical(|ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(&safe_role)
                                                .font(theme.typography.display_semibold_font(17.0))
                                                .color(c.text),
                                        );
                                        badge_pill(
                                            ui,
                                            theme,
                                            &format!("{} members", role.member_count),
                                            BadgeTone::Neutral,
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let valid = !busy
                                                    && !role.read_only
                                                    && role_tools::details_are_valid(role);
                                                if button_enabled(
                                                    ui,
                                                    theme,
                                                    "Save Role",
                                                    ButtonVariant::Primary,
                                                    valid,
                                                )
                                                .clicked()
                                                {
                                                    save_role = Some((
                                                        role.id.clone(),
                                                        role.capabilities.clone(),
                                                    ));
                                                }
                                                if edited
                                                    && button(
                                                        ui,
                                                        theme,
                                                        "Discard",
                                                        ButtonVariant::Secondary,
                                                    )
                                                    .clicked()
                                                {
                                                    out.push(RolesAction::Discard);
                                                }
                                                if !edited
                                                    && button_enabled(
                                                        ui,
                                                        theme,
                                                        "Reload",
                                                        ButtonVariant::Ghost,
                                                        !busy,
                                                    )
                                                    .clicked()
                                                {
                                                    actions.push(UiAction::LoadAdminTab(
                                                        AdminTab::Roles,
                                                    ));
                                                }
                                            },
                                        );
                                    });
                                    ui.add_space(8.0);
                                    ui.separator();
                                    ui.add_space(6.0);
                                    role_tools::details(ui, theme, role);
                                    ui.add_space(6.0);
                                    for (cap, granted) in &mut role.capabilities {
                                        let free = !role.read_only && !role.locked.contains(cap);
                                        ui.add_enabled_ui(free, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    egui::RichText::new(sanitize_display_text(cap))
                                                        .size(theme.typography.sm)
                                                        .color(c.text),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        toggle_switch(ui, theme, granted, cap);
                                                    },
                                                );
                                            });
                                        });
                                        ui.add_space(4.0);
                                    }
                                });
                            });
                    });
                    if let Some(id) = selected_id.as_deref().and_then(|id| id.parse().ok()) {
                        let panel = &mut state.admin_panel;
                        ui.add_space(10.0);
                        role_tools::role_actions(ui, theme, panel, id, &mut out);
                        ui.add_space(10.0);
                        role_tools::members(ui, theme, panel, id, &mut out);
                    }
                } else {
                    ui.label(
                        egui::RichText::new("No roles configured on this server.")
                            .color(c.text_faint),
                    );
                }
            });
    });

    state.admin_panel.selected_role_id = next_selected;
    actions.extend(out.into_iter().map(UiAction::Roles));
    if let Some((role_id, capabilities)) = save_role {
        actions.push(UiAction::SaveRolePermissions {
            role_id,
            capabilities,
        });
    }
}
