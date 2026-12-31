//! Own status: online, away, busy or invisible, a text, and when it clears.

use std::time::{SystemTime, UNIX_EPOCH};

use egui::vec2;

use crate::model::{DialogState, OwnStatus, StatusDialog, StatusExpiry, UiAction, UiState};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, button_enabled, dropdown, modal_frame, text_input};

const MAX_MESSAGE_CHARS: usize = 200;

pub(super) fn render_status_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    mut dialog: StatusDialog,
    actions: &mut Vec<UiAction>,
) {
    let mut statuses = vec![OwnStatus::Online, OwnStatus::Away, OwnStatus::Busy];
    if state.active_server().is_some_and(|s| s.can_set_invisible) {
        statuses.push(OwnStatus::Invisible);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let mut submit = None;
    let mut cancel = false;
    let size = vec2(460.0, 400.0);
    let closed = modal_frame(ctx, theme, "status-modal", "My status", size, |ui| {
        let note = |ui: &mut egui::Ui, text: &str| {
            ui.label(
                egui::RichText::new(text)
                    .size(theme.typography.sm)
                    .color(theme.colors.text_dim),
            );
        };
        dropdown(
            ui,
            theme,
            "status-choice",
            &mut dialog.status,
            &statuses,
            |status| match status {
                OwnStatus::Online => "Online",
                OwnStatus::Away => "Away",
                OwnStatus::Busy => "Busy",
                OwnStatus::Invisible => "Invisible (admin only)",
            },
        );
        ui.add_space(8.0);
        note(ui, "Status message (optional)");
        text_input(
            ui,
            theme,
            "status-message",
            &mut dialog.message,
            "e.g. in a meeting",
            false,
            "Status message",
        );
        if let Some((end, _)) = dialog.message.char_indices().nth(MAX_MESSAGE_CHARS) {
            dialog.message.truncate(end);
        }
        let mut expires_at = Some(0);
        if dialog.status != OwnStatus::Online {
            ui.add_space(8.0);
            note(ui, "Clear automatically");
            let mut choices = vec![
                StatusExpiry::Never,
                StatusExpiry::HalfHour,
                StatusExpiry::Hour,
                StatusExpiry::FourHours,
                StatusExpiry::Today,
                StatusExpiry::Custom,
            ];
            if dialog.current_end > 0 {
                choices.insert(0, StatusExpiry::Keep(dialog.current_end));
            }
            dropdown(
                ui,
                theme,
                "status-expiry",
                &mut dialog.expiry,
                &choices,
                |expiry| match expiry {
                    StatusExpiry::Never => "Never",
                    StatusExpiry::HalfHour => "In 30 minutes",
                    StatusExpiry::Hour => "In 1 hour",
                    StatusExpiry::FourHours => "In 4 hours",
                    StatusExpiry::Today => "At the end of today",
                    StatusExpiry::Custom => "Custom…",
                    StatusExpiry::Keep(_) => "As set before",
                },
            );
            if dialog.expiry == StatusExpiry::Custom {
                ui.add_space(6.0);
                text_input(
                    ui,
                    theme,
                    "status-minutes",
                    &mut dialog.custom_minutes,
                    "Minutes until the status clears",
                    false,
                    "Minutes until the status clears",
                );
            }
            expires_at =
                dialog
                    .expiry
                    .expires_at(now, state.utc_offset_minutes, &dialog.custom_minutes);
        }
        ui.add_space(14.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let usable = expires_at.is_some();
            if button_enabled(ui, theme, "Set", ButtonVariant::Primary, usable).clicked() {
                submit = expires_at;
            }
            cancel = button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked();
        });
    });
    if let Some(expires_at) = submit {
        state.dialog = DialogState::None;
        actions.push(UiAction::SetStatus {
            status: dialog.status.as_str().to_owned(),
            message: dialog.message.trim().to_owned(),
            expires_at,
        });
    } else if closed || cancel {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    } else {
        state.dialog = DialogState::Status(dialog);
    }
}
