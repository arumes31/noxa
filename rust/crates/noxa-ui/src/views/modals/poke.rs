//! Poke somebody, with a message if the user wants one.

use egui::{Id, Key, vec2};

use crate::model::{DialogState, PokeDialog, UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, modal_frame, text_input};

const MAX_MESSAGE_CHARS: usize = 200;

pub(super) fn render_poke_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    mut dialog: PokeDialog,
    actions: &mut Vec<UiAction>,
) {
    let mut submit = false;
    let mut cancel = false;
    let size = vec2(420.0, 250.0);
    let closed = modal_frame(ctx, theme, "poke-modal", "Poke", size, |ui| {
        ui.label(sanitize_display_text(&dialog.nickname));
        ui.add_space(8.0);
        let field = text_input(
            ui,
            theme,
            "poke-message",
            &mut dialog.message,
            "Message (optional)",
            false,
            "Message",
        );
        if let Some((end, _)) = dialog.message.char_indices().nth(MAX_MESSAGE_CHARS) {
            dialog.message.truncate(end);
        }
        // The field is ready to type as soon as the dialog opens.
        let opened = Id::unique("poke-dialog-for");
        if ui.data(|d| d.get_temp::<String>(opened)).as_ref() != Some(&dialog.client_id) {
            field.request_focus();
            ui.data_mut(|d| d.insert_temp(opened, dialog.client_id.clone()));
        }
        submit = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        ui.add_space(14.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            submit |= button(ui, theme, "Poke", ButtonVariant::Primary).clicked();
            cancel = button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked();
        });
    });
    if !(submit || closed || cancel) {
        state.dialog = DialogState::Poke(dialog);
        return;
    }
    ctx.data_mut(|d| d.remove::<String>(Id::unique("poke-dialog-for")));
    state.dialog = DialogState::None;
    if submit {
        dialog.message = dialog.message.trim().to_owned();
        actions.push(UiAction::PokeMember(dialog));
    } else {
        actions.push(UiAction::CloseDialog);
    }
}
