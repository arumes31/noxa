//! Create and edit a channel, and ask for the password of a protected one.

use egui::{Key, vec2};
use zeroize::Zeroize as _;

use crate::model::{ChannelFormKind, DialogState, PasswordChange, UiAction, UiState};
use crate::theme::Theme;
use crate::widgets::{
    ButtonVariant, button, button_enabled, dropdown, modal_frame, text_input, toggle_switch,
};

pub(super) fn render_channel_form_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let kind = state.channel_form.kind;
    let (title, submit, size) = match kind {
        ChannelFormKind::JoinPassword => ("Channel password", "Join channel", vec2(440.0, 260.0)),
        ChannelFormKind::Create => ("Create channel", "Create channel", vec2(480.0, 560.0)),
        ChannelFormKind::Edit => ("Edit channel", "Save", vec2(480.0, 560.0)),
    };
    let mut cancel = false;
    let mut send = false;
    let closed = modal_frame(ctx, theme, "channel-form", title, size, |ui| {
        let form = &mut state.channel_form;
        let caption = |ui: &mut egui::Ui, text: &str| {
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(text)
                    .size(theme.typography.body)
                    .color(theme.colors.text_dim),
            );
        };
        if kind == ChannelFormKind::JoinPassword {
            caption(
                ui,
                &format!("\"{}\" is protected with a password.", form.channel_name),
            );
            let field = text_input(
                ui,
                theme,
                "channel-join-password",
                &mut form.password,
                "Password",
                true,
                "Channel password",
            );
            if form.password.is_empty() && !field.has_focus() && !field.lost_focus() {
                field.request_focus();
            }
            send |= field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        } else if form.loaded {
            caption(ui, "Name");
            text_input(
                ui,
                theme,
                "channel-name",
                &mut form.name,
                "",
                false,
                "Channel name",
            );
            caption(ui, "Topic");
            text_input(
                ui,
                theme,
                "channel-topic",
                &mut form.topic,
                "",
                false,
                "Channel topic",
            );
            caption(ui, "Description");
            text_input(
                ui,
                theme,
                "channel-description",
                &mut form.description,
                "",
                false,
                "Channel description",
            );
            if kind == ChannelFormKind::Create && form.can_be_text {
                caption(ui, "Text channel (no voice)");
                toggle_switch(ui, theme, &mut form.text_only, "Text channel");
            }
            if form.text_only {
                caption(ui, "Text channels cannot have a password.");
            } else {
                caption(ui, "Password");
                if kind == ChannelFormKind::Edit {
                    let choices = [
                        PasswordChange::Keep,
                        PasswordChange::Set,
                        PasswordChange::Remove,
                    ];
                    dropdown(
                        ui,
                        theme,
                        "channel-password-change",
                        &mut form.password_change,
                        &choices,
                        PasswordChange::label,
                    );
                }
                if kind == ChannelFormKind::Create || form.password_change == PasswordChange::Set {
                    let hint = if kind == ChannelFormKind::Create {
                        "Leave empty for no password"
                    } else {
                        "New password"
                    };
                    text_input(
                        ui,
                        theme,
                        "channel-password",
                        &mut form.password,
                        hint,
                        true,
                        "Channel password",
                    );
                }
            }
            if form.temporary && kind == ChannelFormKind::Create {
                caption(
                    ui,
                    "This channel is temporary and disappears when it is empty.",
                );
            }
        } else if form.error.is_none() {
            caption(ui, "Loading…");
        }
        if let Some(error) = &form.error {
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(error)
                    .size(theme.typography.body)
                    .color(theme.colors.danger),
            );
        }
        ui.add_space(16.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            send |= button_enabled(ui, theme, submit, ButtonVariant::Primary, form.can_submit())
                .clicked();
            cancel = button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked();
        });
        send &= form.can_submit();
    });
    if closed || cancel {
        state.channel_form.password.zeroize();
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    } else if send {
        actions.push(UiAction::SubmitChannelForm);
    }
}
