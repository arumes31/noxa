//! Settings page: updates.

use egui::Ui;

use super::setting_row;
use crate::model::{UiAction, UiState};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, dropdown, toggle_switch};

/// Supported discrete update polling intervals matching `noxa-client/src/settings.rs::normalize_settings`.
const SUPPORTED_UPDATE_INTERVALS_HOURS: &[i32] = &[1, 2, 4, 8, 24];

fn update_interval_label(hours: i32) -> &'static str {
    match hours {
        1 => "Every 1 hour",
        2 => "Every 2 hours",
        4 => "Every 4 hours",
        8 => "Every 8 hours",
        24 => "Every 24 hours",
        _ => "Every 2 hours",
    }
}

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.updates_auto_check = def.updates_auto_check;
    s.updates_auto_install = def.updates_auto_install;
    s.updates_check_on_reconnect = def.updates_check_on_reconnect;
    s.updates_check_periodically = def.updates_check_periodically;
    s.updates_check_interval_hours = def.updates_check_interval_hours;
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState, actions: &mut Vec<UiAction>) {
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;

    setting_row(
        ui,
        theme,
        "Automatically check for updates",
        "Verify signed Ed25519 manifests.",
        |ui| {
            if toggle_switch(ui, theme, &mut s.updates_auto_check, "Auto check updates").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Automatically install updates",
        "Apply delta patches cleanly on restart.",
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.updates_auto_install,
                "Auto install updates",
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Check on reconnect",
        "Quietly check for client updates after reconnecting to a restarted server.",
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.updates_check_on_reconnect,
                "Check updates on reconnect",
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Check periodically",
        "Poll for verified updates while noXa stays open.",
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.updates_check_periodically,
                "Check updates periodically",
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Check interval",
        "Supported periodic update polling intervals (1, 2, 4, 8, or 24 hours).",
        |ui| {
            let mut hours =
                if SUPPORTED_UPDATE_INTERVALS_HOURS.contains(&s.updates_check_interval_hours) {
                    s.updates_check_interval_hours
                } else {
                    2
                };
            if dropdown(
                ui,
                theme,
                "set-update-interval",
                &mut hours,
                SUPPORTED_UPDATE_INTERVALS_HOURS,
                update_interval_label,
            ) {
                s.updates_check_interval_hours = hours;
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Manual check",
        "Query the release server immediately.",
        |ui| {
            if button(ui, theme, "Check for Updates", ButtonVariant::Primary).clicked() {
                actions.push(UiAction::CheckForUpdates);
            }
        },
    );
}
