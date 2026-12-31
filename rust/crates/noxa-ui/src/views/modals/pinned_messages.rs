//! Pinned messages of a channel (`chat-ui-pins.js`).

use egui::{ScrollArea, vec2};
use noxa_client::app::SavedMessageReference;

use crate::model::{DialogState, PinnedMessages, UiAction, UiState};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, modal_frame};

pub(super) fn render_pinned_messages_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    dialog: &PinnedMessages,
    actions: &mut Vec<UiAction>,
) {
    let closed = modal_frame(
        ctx,
        theme,
        "pinned-messages-modal",
        "Pinned messages",
        vec2(560.0, 480.0),
        |ui| {
            let pins = match &dialog.pins {
                None => {
                    ui.label("Loading…");
                    return;
                }
                Some(Err(error)) => {
                    ui.colored_label(theme.colors.danger, error);
                    return;
                }
                Some(Ok(pins)) => pins,
            };
            if pins.is_empty() {
                ui.label("No pinned messages here.");
            }
            ScrollArea::vertical()
                .id_salt("pinned-messages-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (id, text) in pins {
                        ui.push_id(id, |ui| {
                            ui.label(text);
                            ui.horizontal(|ui| {
                                if button(ui, theme, "Go to message", ButtonVariant::Secondary)
                                    .clicked()
                                {
                                    actions.push(UiAction::OpenSavedMessage(
                                        SavedMessageReference {
                                            kind: "channel".to_owned(),
                                            channel_id: dialog.channel_id,
                                            message_id: i64::try_from(*id).unwrap_or(0),
                                            ..Default::default()
                                        },
                                    ));
                                }
                                if button(ui, theme, "Unpin", ButtonVariant::Secondary).clicked() {
                                    actions.push(UiAction::UnpinMessage(*id));
                                }
                            });
                            ui.add_space(8.0);
                        });
                    }
                });
        },
    );
    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}
