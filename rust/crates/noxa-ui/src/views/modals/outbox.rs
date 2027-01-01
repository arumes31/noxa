//! Messages of a server that wait to be sent or were not confirmed.

use egui::{ScrollArea, vec2};

use crate::model::{
    ChatToolAction, DialogState, OutboxState, UiAction, UiState, sanitize_display_text,
    sanitize_multiline_text,
};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, modal_frame};

const HELP: &str = "Text messages are encrypted on this device and bound to this identity and \
    server. Queued messages are sent while noXa runs and the server is connected. Attachments, \
    voice messages, discussions and private groups are not queued.";

pub(super) fn render_outbox_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let size = vec2(560.0, 520.0);
    let closed = modal_frame(ctx, theme, "outbox-modal", "Outbox", size, |ui| {
        let line = |ui: &mut egui::Ui, text: &str, color: egui::Color32| {
            ui.label(
                egui::RichText::new(sanitize_multiline_text(text))
                    .size(theme.typography.sm)
                    .color(color),
            );
        };
        line(ui, HELP, theme.colors.text_dim);
        ui.add_space(8.0);
        let Some(srv) = state.active_server() else {
            return;
        };
        if let Some(error) = &srv.outbox_error {
            line(ui, error, theme.colors.danger);
            if button(
                ui,
                theme,
                "Back up and reset outbox",
                ButtonVariant::Secondary,
            )
            .clicked()
            {
                actions.push(UiAction::ChatTool(ChatToolAction::ResetOutbox));
            }
            if srv.outbox.is_empty() {
                return;
            }
        } else if srv.outbox.is_empty() {
            line(ui, "Your outbox is empty.", theme.colors.text);
            return;
        }
        let here = srv.visible_conversation();
        ScrollArea::vertical()
            .id_salt("outbox-scroll")
            .show(ui, |ui| {
                for item in &srv.outbox {
                    ui.push_id(&item.id, |ui| {
                        ui.label(
                            egui::RichText::new(sanitize_display_text(&item.destination))
                                .font(theme.typography.semibold_font(theme.typography.sm))
                                .color(theme.colors.text),
                        );
                        line(ui, &item.text, theme.colors.text);
                        let status = match item.state {
                            OutboxState::Queued => "Queued for reconnection",
                            OutboxState::Held => "Waiting to send",
                            OutboxState::Sending => "Sending",
                            OutboxState::Uncertain => {
                                "Not confirmed \u{2014} check the chat before you retry"
                            }
                            OutboxState::Refused => "Not sent",
                            OutboxState::Kept => {
                                "Kept from earlier \u{2014} not sent until you send it"
                            }
                            OutboxState::OldCertificate => {
                                "The server has a new certificate \u{2014} not sent"
                            }
                        };
                        line(ui, status, theme.colors.text_dim);
                        if !item.error.is_empty() {
                            line(ui, &item.error, theme.colors.danger);
                        }
                        if item.state == OutboxState::Sending {
                            return;
                        }
                        ui.horizontal(|ui| {
                            if item.state == OutboxState::OldCertificate
                                && button(ui, theme, "Copy", ButtonVariant::Secondary).clicked()
                            {
                                ui.ctx().copy_text(item.text.clone());
                                actions.push(UiAction::CopyText(item.text.clone()));
                            }
                            let send = if item.state == OutboxState::Uncertain {
                                "Retry"
                            } else {
                                "Send now"
                            };
                            let id = || item.id.clone();
                            let mut tool = |action| actions.push(UiAction::ChatTool(action));
                            let sendable = item.state != OutboxState::OldCertificate;
                            if sendable
                                && button(ui, theme, send, ButtonVariant::Secondary).clicked()
                            {
                                tool(ChatToolAction::SendOutbox(id()));
                            }
                            if sendable
                                && item.conversation == here
                                && button(ui, theme, "Edit", ButtonVariant::Ghost).clicked()
                            {
                                tool(ChatToolAction::CancelOutbox {
                                    id: id(),
                                    edit: true,
                                });
                            }
                            if button(ui, theme, "Remove message", ButtonVariant::Ghost).clicked() {
                                tool(ChatToolAction::CancelOutbox {
                                    id: id(),
                                    edit: false,
                                });
                            }
                        });
                    });
                    ui.add_space(10.0);
                }
            });
    });
    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}
