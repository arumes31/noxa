//! Channel access editor: a table of switches per role, single rules, the
//! effect of the draft and the check of one member.

use egui::{RichText, vec2};

use crate::model::{
    AccessAction, AccessChoice, AccessEffect, AccessQuestion, AccessSubject, ChannelAccessState,
    UiAction, UiState,
};
use crate::theme::Theme;
use crate::widgets::{
    ButtonVariant, button, button_enabled, modal_frame, search_input, toggle_switch,
};

/// A list to choose one of `options`; the closed list shows the chosen one.
fn choose<T: Clone + PartialEq>(
    ui: &mut egui::Ui,
    id: &str,
    label: &str,
    selected: &T,
    options: &[AccessChoice<T>],
) -> Option<T> {
    let mut chosen = None;
    let text = options.iter().find(|o| o.value == *selected);
    egui::ComboBox::from_id_salt(id)
        .selected_text(text.map_or("", |o| o.label.as_str()))
        .width(240.0)
        .show_ui(ui, |ui| {
            for option in options {
                let row = egui::Button::selectable(option.value == *selected, &option.label);
                if ui.add_enabled(option.enabled, row).clicked() {
                    chosen = Some(option.value.clone());
                }
            }
        })
        .response
        .widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::ComboBox, true, label));
    chosen
}

fn title(ui: &mut egui::Ui, theme: &Theme, text: &str) {
    ui.add_space(14.0);
    ui.label(
        RichText::new(text)
            .size(theme.typography.lg)
            .strong()
            .color(theme.colors.text),
    );
}

fn note(ui: &mut egui::Ui, theme: &Theme, text: &str) {
    ui.label(
        RichText::new(text)
            .size(theme.typography.body)
            .color(theme.colors.text_dim),
    );
}

fn table(ui: &mut egui::Ui, theme: &Theme, view: &ChannelAccessState, out: &mut Vec<AccessAction>) {
    egui::ScrollArea::horizontal()
        .id_salt("access-table")
        .show(ui, |ui| {
            egui::Grid::new("access-grid")
                .num_columns(view.roles.len() + 1)
                .spacing(vec2(18.0, 10.0))
                .show(ui, |ui| {
                    note(ui, theme, "Right");
                    for role in &view.roles {
                        ui.vertical(|ui| {
                            ui.label(RichText::new(&role.name).color(theme.colors.text));
                            note(ui, theme, &role.hint);
                        });
                    }
                    ui.end_row();
                    for (index, row) in view.rows.iter().enumerate() {
                        ui.label(RichText::new(&row.label).color(theme.colors.text));
                        for (role, cell) in view.roles.iter().zip(&row.cells) {
                            let enabled = cell.enabled && view.can_edit();
                            ui.add_enabled_ui(enabled, |ui| {
                                ui.horizontal(|ui| {
                                    let mut allowed = cell.allowed;
                                    let label = format!("{} for {}", row.label, role.name);
                                    if toggle_switch(ui, theme, &mut allowed, &label).clicked() {
                                        out.push(AccessAction::Toggle {
                                            row: index,
                                            role_id: role.id,
                                        });
                                    }
                                    if cell.custom
                                        && button(ui, theme, "Reset", ButtonVariant::Ghost)
                                            .clicked()
                                    {
                                        out.push(AccessAction::ResetCell {
                                            row: index,
                                            role_id: role.id,
                                        });
                                    }
                                });
                            });
                        }
                        ui.end_row();
                    }
                });
        });
}

fn single_rules(
    ui: &mut egui::Ui,
    theme: &Theme,
    view: &mut ChannelAccessState,
    out: &mut Vec<AccessAction>,
) {
    note(ui, theme, "Rules for");
    if let Some(subject) = view.subject
        && let Some(chosen) = choose(ui, "access-subject", "Rules for", &subject, &view.subjects)
    {
        out.push(AccessAction::SelectSubject(chosen));
    }
    if let Some(text) = &view.subject_note {
        note(ui, theme, text);
    }
    ui.add_space(6.0);
    let field = search_input(
        ui,
        theme,
        "access-search",
        &mut view.search,
        "Nickname or ID, then Enter",
        "Search members",
    );
    if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        out.push(AccessAction::SearchMembers);
    }
    if button(ui, theme, "Search members", ButtonVariant::Secondary).clicked() {
        out.push(AccessAction::SearchMembers);
    }
    if let Some(text) = &view.search_note {
        note(ui, theme, text);
    }
    ui.horizontal_wrapped(|ui| {
        for member in &view.found {
            let choice = button_enabled(
                ui,
                theme,
                &member.label,
                ButtonVariant::Ghost,
                member.enabled,
            );
            if choice.clicked() {
                out.push(AccessAction::SelectSubject(AccessSubject::Member(
                    member.value,
                )));
            }
        }
    });
    ui.add_space(6.0);
    let choices = AccessEffect::ALL.map(|effect| AccessChoice {
        value: effect,
        label: effect.label().to_owned(),
        enabled: true,
    });
    let editable = view.can_edit();
    egui::Grid::new("access-rules")
        .num_columns(2)
        .spacing(vec2(18.0, 6.0))
        .show(ui, |ui| {
            for rule in &view.rules {
                ui.label(RichText::new(&rule.label).color(theme.colors.text));
                ui.add_enabled_ui(editable && rule.enabled, |ui| {
                    let id = format!("access-rule-{}", rule.capability);
                    if let Some(effect) = choose(ui, &id, &rule.label, &rule.effect, &choices) {
                        out.push(AccessAction::SetRule {
                            capability: rule.capability.clone(),
                            effect,
                        });
                    }
                });
                ui.end_row();
            }
        });
}

fn effect(
    ui: &mut egui::Ui,
    theme: &Theme,
    view: &ChannelAccessState,
    out: &mut Vec<AccessAction>,
) {
    title(ui, theme, "What this changes");
    note(
        ui,
        theme,
        "Look at the effect before you save. Members you searched for are included.",
    );
    if view.scopes.len() > 1 {
        let chosen = choose(ui, "access-scope", "Channel", &view.scope, &view.scopes);
        out.extend(chosen.map(AccessAction::SelectScope));
    }
    if button_enabled(
        ui,
        theme,
        "Show effect",
        ButtonVariant::Secondary,
        view.can_edit() && view.dirty,
    )
    .clicked()
    {
        out.push(AccessAction::Review);
    }
    if let Some(text) = &view.impact_note {
        note(ui, theme, text);
    }
    for entry in &view.impact {
        ui.add_space(4.0);
        ui.label(RichText::new(&entry.name).strong().color(theme.colors.text));
        if entry.changes.is_empty() {
            note(ui, theme, "No change");
        }
        for line in &entry.changes {
            note(ui, theme, line);
        }
    }
}

fn check(
    ui: &mut egui::Ui,
    theme: &Theme,
    view: &mut ChannelAccessState,
    out: &mut Vec<AccessAction>,
) {
    title(ui, theme, "Check access");
    let who = match view.subject {
        Some(AccessSubject::Member(_)) => {
            let subject = view.subjects.iter().find(|s| Some(s.value) == view.subject);
            subject.map_or("this member", |s| s.label.as_str())
        }
        _ => "a guest",
    };
    note(
        ui,
        theme,
        &format!("Asks the server with the saved rules for {who}."),
    );
    if let Some(chosen) = choose(
        ui,
        "access-check",
        "Right to check",
        &view.check_capability,
        &view.check_capabilities,
    ) {
        view.check_capability = chosen;
        view.check_result = None;
    }
    let ready = view.can_edit();
    if button_enabled(ui, theme, "Check", ButtonVariant::Secondary, ready).clicked() {
        out.push(AccessAction::Check);
    }
    if let Some(text) = &view.check_result {
        note(ui, theme, text);
    }
}

fn question(
    ui: &mut egui::Ui,
    theme: &Theme,
    question: &AccessQuestion,
    out: &mut Vec<AccessAction>,
) {
    let unchecked;
    let (text, yes) = match question {
        AccessQuestion::Save(count) => {
            unchecked = format!(
                "Save without checking everybody? The effect on {count} members with changed rules was not shown."
            );
            (unchecked.as_str(), "Save anyway")
        }
        AccessQuestion::Sync(_) => (
            "Follow the parent channel? The own rules of this channel are removed.",
            "Follow parent",
        ),
        AccessQuestion::Reload => ("Reload and lose the unsaved rules?", "Reload"),
        AccessQuestion::Close => ("Close and lose the unsaved rules?", "Discard and close"),
    };
    ui.label(RichText::new(text).strong().color(theme.colors.text));
    if let AccessQuestion::Sync(lines) = question {
        if lines.is_empty() {
            note(ui, theme, "The rules are the same.");
        }
        egui::ScrollArea::vertical()
            .id_salt("access-question")
            .max_height(320.0)
            .show(ui, |ui| {
                for line in lines {
                    note(ui, theme, line);
                }
            });
    }
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        if button(ui, theme, yes, ButtonVariant::Primary).clicked() {
            out.push(AccessAction::Answer(true));
        }
        if button(ui, theme, "Keep editing", ButtonVariant::Secondary).clicked() {
            out.push(AccessAction::Answer(false));
        }
    });
}

pub(super) fn render_channel_access_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let view = &mut state.channel_access;
    let mut out = Vec::new();
    let heading = format!("Access to {}", view.channel_name);
    let size = vec2(760.0, 720.0);
    let closed = modal_frame(ctx, theme, "channel-access", &heading, size, |ui| {
        if let Some(error) = &view.error {
            ui.label(RichText::new(error).color(theme.colors.danger));
        }
        if let Some(asked) = &view.question {
            question(ui, theme, asked, &mut out);
            return;
        }
        if view.loaded {
            let height = (ui.available_height() - 60.0).max(120.0);
            egui::ScrollArea::vertical()
                .id_salt("access-content")
                .max_height(height)
                .auto_shrink([false, false])
                .show(ui, |ui| content(ui, theme, view, &mut out));
        } else if view.error.is_none() {
            note(ui, theme, "Loading…");
        }
        ui.separator();
        ui.horizontal(|ui| {
            if button_enabled(ui, theme, "Reload", ButtonVariant::Ghost, !view.busy).clicked() {
                out.push(AccessAction::Reload);
            }
            let status = if view.busy {
                "Please wait…"
            } else if view.dirty && !view.reviewed {
                "Not saved. Show the effect first."
            } else if view.dirty {
                "Not saved"
            } else {
                view.notice.as_deref().unwrap_or("")
            };
            note(ui, theme, status);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let can_save = view.can_save();
                if button_enabled(ui, theme, "Save", ButtonVariant::Primary, can_save).clicked() {
                    out.push(AccessAction::Save);
                }
                let can_discard = view.can_edit() && view.dirty;
                if button_enabled(ui, theme, "Discard", ButtonVariant::Secondary, can_discard)
                    .clicked()
                {
                    out.push(AccessAction::Discard);
                }
            });
        });
    });
    if closed {
        out.push(AccessAction::Close);
    }
    actions.extend(out.into_iter().map(UiAction::ChannelAccess));
}

fn content(
    ui: &mut egui::Ui,
    theme: &Theme,
    view: &mut ChannelAccessState,
    out: &mut Vec<AccessAction>,
) {
    let editable = view.can_edit();
    note(
        ui,
        theme,
        if view.synced {
            "This channel follows the rules of its parent."
        } else {
            "This channel has its own rules."
        },
    );
    ui.horizontal(|ui| {
        let label = if view.synced {
            "Use own rules"
        } else {
            "Follow parent"
        };
        let possible = editable && view.can_sync;
        if button_enabled(ui, theme, label, ButtonVariant::Secondary, possible).clicked() {
            out.push(AccessAction::ToggleSync);
        }
        let possible = editable && view.can_reset;
        if button_enabled(ui, theme, "Reset rules", ButtonVariant::Ghost, possible).clicked() {
            out.push(AccessAction::ResetAll);
        }
    });
    if let Some(kept) = &view.kept {
        note(ui, theme, kept);
    }
    title(ui, theme, "Presets for everyone");
    ui.horizontal_wrapped(|ui| {
        for preset in &view.presets {
            let possible = editable && preset.enabled;
            if button_enabled(ui, theme, &preset.label, ButtonVariant::Secondary, possible)
                .clicked()
            {
                out.push(AccessAction::Preset(preset.value));
            }
        }
    });
    title(ui, theme, "Rights by role");
    table(ui, theme, view, out);
    ui.add_space(10.0);
    egui::CollapsingHeader::new("Single rules and members")
        .id_salt("access-advanced")
        .show(ui, |ui| single_rules(ui, theme, view, out));
    effect(ui, theme, view, out);
    check(ui, theme, view, out);
}
