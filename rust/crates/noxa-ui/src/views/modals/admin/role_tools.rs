//! Parts of the Roles tab around the switches: create, order, delete, members.

use egui::{RichText, Ui, accesskit::Role, vec2};

use crate::model::{
    AdminPanelState, AdminRoleEntry, RoleTemplate, RolesAction, RolesQuestion,
    sanitize_display_text,
};
use crate::theme::{Theme, parse_hex_color};
use crate::widgets::{
    ButtonVariant, button, button_enabled, search_input, text_input, toggle_switch,
};

fn note(ui: &mut Ui, theme: &Theme, text: &str) {
    ui.label(
        RichText::new(text)
            .size(theme.typography.sm)
            .color(theme.colors.text_faint),
    );
}

/// Name and rights of a role that does not exist yet.
pub(super) fn new_role(
    ui: &mut Ui,
    theme: &Theme,
    panel: &mut AdminPanelState,
    out: &mut Vec<RolesAction>,
) {
    let ready = panel.can_change_roles();
    let tools = &mut panel.role_tools;
    text_input(
        ui,
        theme,
        "new-role-name",
        &mut tools.new_name,
        "New role",
        false,
        "Name of the new role",
    );
    let chosen = tools.new_template;
    egui::ComboBox::from_id_salt("new-role-template")
        .selected_text(chosen.label())
        .width(200.0)
        .show_ui(ui, |ui| {
            for template in RoleTemplate::ALL {
                if template != RoleTemplate::Administrator || tools.is_owner {
                    ui.selectable_value(&mut tools.new_template, template, template.label());
                }
            }
        })
        .response
        .widget_info(|| egui::WidgetInfo::labeled(Role::ComboBox, true, "Rights of the new role"));
    let named = ready && !tools.new_name.trim().is_empty();
    if button_enabled(ui, theme, "Create role", ButtonVariant::Secondary, named).clicked() {
        out.push(RolesAction::Create);
    }
}

/// Name, colour and the switches that are not rights.
pub(super) fn details(ui: &mut Ui, theme: &Theme, role: &mut AdminRoleEntry) {
    if role.read_only {
        note(ui, theme, "You may look at this role but not change it.");
    }
    ui.add_enabled_ui(!role.read_only, |ui| {
        if !role.everyone {
            note(ui, theme, "Name");
            text_input(
                ui,
                theme,
                "role-name",
                &mut role.name,
                "",
                false,
                "Role name",
            );
        }
        note(ui, theme, "Color");
        text_input(
            ui,
            theme,
            "role-color",
            &mut role.color_hex,
            "#RRGGBB",
            false,
            "Role color",
        );
        let mut switch = |label: &str, on: &mut bool| {
            ui.horizontal(|ui| {
                toggle_switch(ui, theme, on, label);
                ui.label(RichText::new(label).color(theme.colors.text));
            });
        };
        switch("Show members separately", &mut role.hoist);
        if !role.everyone {
            switch("Everyone may mention this role", &mut role.mentionable);
        }
    });
}

/// Whether the server would take the name and the colour.
pub(super) fn details_are_valid(role: &AdminRoleEntry) -> bool {
    let color = role.color_hex.trim();
    let hex = color.len() == 7 && parse_hex_color(color).is_some();
    // Roles are shown without a name before the server sent one.
    (role.read_only || !role.name.trim().is_empty()) && (color.is_empty() || hex)
}

fn ask(ui: &mut Ui, theme: &Theme, text: &str, yes: &str) -> Option<bool> {
    ui.label(RichText::new(text).strong().color(theme.colors.text));
    ui.horizontal(|ui| {
        if button(ui, theme, yes, ButtonVariant::Danger).clicked() {
            Some(true)
        } else if button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked() {
            Some(false)
        } else {
            None
        }
    })
    .inner
}

/// Moves and deletes the selected role.
pub(super) fn role_actions(
    ui: &mut Ui,
    theme: &Theme,
    panel: &mut AdminPanelState,
    role_id: i64,
    out: &mut Vec<RolesAction>,
) {
    let ready = panel.can_change_roles();
    let id = role_id.to_string();
    let Some(role) = panel.roles.iter().find(|role| role.id == id) else {
        return;
    };
    if panel.role_tools.question == Some(RolesQuestion::Delete(role_id)) {
        let name = sanitize_display_text(&role.name);
        let text = format!("Delete {name}? Its members lose the rights it gives.");
        if let Some(yes) = ask(ui, theme, &text, "Delete role") {
            panel.role_tools.question = None;
            if yes {
                out.push(RolesAction::Delete(role_id));
            }
        }
        return;
    }
    ui.horizontal_wrapped(|ui| {
        for (label, up, possible) in [
            ("Move up", true, role.can_move_up),
            ("Move down", false, role.can_move_down),
        ] {
            let possible = ready && possible;
            if button_enabled(ui, theme, label, ButtonVariant::Secondary, possible).clicked() {
                out.push(RolesAction::Move { role_id, up });
            }
        }
        let possible = ready && !role.read_only && !role.everyone && !role.protected;
        if button_enabled(ui, theme, "Delete role…", ButtonVariant::Danger, possible).clicked() {
            panel.role_tools.question = Some(RolesQuestion::Delete(role_id));
        }
    });
    if role.protected {
        note(ui, theme, "This role is protected and cannot be deleted.");
    }
    if panel.roles_are_edited() {
        note(ui, theme, "Save or discard your changes first.");
    }
}

/// Finds members and gives them the selected role or takes it away.
pub(super) fn members(
    ui: &mut Ui,
    theme: &Theme,
    panel: &mut AdminPanelState,
    role_id: i64,
    out: &mut Vec<RolesAction>,
) {
    let ready = panel.can_change_roles();
    let id = role_id.to_string();
    let role = panel.roles.iter().find(|role| role.id == id);
    let assignable = role.is_some_and(|role| !role.read_only && !role.everyone);
    let role_name = role.map(|role| sanitize_display_text(&role.name));
    let role_name = role_name.unwrap_or_default();
    let tools = &mut panel.role_tools;
    ui.label(
        RichText::new("Members")
            .font(theme.typography.semibold_font(theme.typography.body))
            .color(theme.colors.text),
    );
    let field = search_input(
        ui,
        theme,
        "role-member-search",
        &mut tools.member_search,
        "Nickname or ID; empty lists everyone",
        "Search members",
    );
    let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    let free = !tools.busy;
    let find = button_enabled(ui, theme, "Find members", ButtonVariant::Secondary, free);
    if free && (entered || find.clicked()) {
        out.push(RolesAction::SearchMembers);
    }
    let Some(found) = &tools.members else {
        return;
    };
    if found.is_empty() {
        note(ui, theme, "Nobody found.");
    }
    for member in found {
        let owner = member.user_id > 0 && member.user_id == tools.owner_id;
        ui.horizontal_wrapped(|ui| {
            let label = format!("{role_name} for {}", member.name);
            let mut has = member.role_ids.contains(&role_id);
            ui.add_enabled_ui(ready && assignable && member.manageable, |ui| {
                if toggle_switch(ui, theme, &mut has, &label).clicked() {
                    out.push(RolesAction::SetMember {
                        unique_id: member.unique_id.clone(),
                        role_id,
                        has,
                    });
                }
            });
            ui.label(RichText::new(&member.name).color(theme.colors.text));
            let others = panel.roles.iter().filter(|role| {
                role.id != id && member.role_ids.iter().any(|id| id.to_string() == role.id)
            });
            let mut names: Vec<String> = others.map(|r| sanitize_display_text(&r.name)).collect();
            if owner {
                names.insert(0, "Owner".to_owned());
            }
            note(ui, theme, &names.join(", "));
            if tools.is_owner && !owner && member.user_id > 0 {
                let give = button_enabled(ui, theme, "Make owner…", ButtonVariant::Ghost, ready);
                if give.clicked() {
                    let who = member.unique_id.clone();
                    tools.question = Some(RolesQuestion::TransferOwner(who));
                }
            }
        });
        if tools.question == Some(RolesQuestion::TransferOwner(member.unique_id.clone())) {
            let text = format!(
                "Give this server to {}? You lose the rights of the owner and cannot take them back.",
                member.name
            );
            if let Some(yes) = ask(ui, theme, &text, "Give the server away") {
                tools.question = None;
                if yes {
                    out.push(RolesAction::TransferOwner(member.unique_id.clone()));
                }
            }
        }
        ui.add_space(4.0);
    }
    if tools.more_members
        && button_enabled(ui, theme, "Show more", ButtonVariant::Secondary, free).clicked()
    {
        out.push(RolesAction::MoreMembers);
    }
    ui.allocate_space(vec2(0.0, 4.0));
}
