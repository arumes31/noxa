//! Settings page: notifications and sounds.

use egui::Ui;

use super::{labeled_slider, setting_row};
use crate::audio_catalog::{SOUND_CATALOG, SoundCategory, SpeechLocale, sound_cues_in_category};
use crate::model::UiState;
use crate::theme::Theme;
use crate::widgets::{dropdown, text_input_with_width, toggle_switch};

/// Supported announcement language values matching `noxa-client/src/settings.rs::validate_settings`.
const SUPPORTED_SPEECH_LANGUAGES: &[&str] = &["interface", "en", "de"];

fn speech_language_label(code: &str) -> &'static str {
    match code {
        "en" => "English",
        "de" => "Deutsch",
        _ => "Same as interface",
    }
}

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.play_sounds = def.play_sounds;
    s.effects_enabled = def.effects_enabled;
    s.sound_volume = def.sound_volume;
    s.spoken_messages = def.spoken_messages;
    s.speech_volume = def.speech_volume;
    s.speech_language = def.speech_language;
    s.windows_notifications = def.windows_notifications;
    s.native_notification_previews = def.native_notification_previews;
    s.dnd_enabled = def.dnd_enabled;
    s.dnd_from = def.dnd_from;
    s.dnd_to = def.dnd_to;
    s.notify_join_leave = def.notify_join_leave;
    s.notify_connection = def.notify_connection;
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState) {
    let c = &theme.colors;
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;

    setting_row(
        ui,
        theme,
        "Sound playback (effects)",
        "Master mute switch for desktop sound effects (spoken announcements are controlled separately below).",
        |ui| {
            if toggle_switch(ui, theme, &mut s.play_sounds, "Enable sound playback").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Sound effects",
        "Play tactile audio cues for events.",
        |ui| {
            if toggle_switch(ui, theme, &mut s.effects_enabled, "Enable sound effects").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Sound volume (%)",
        "Volume for sound cue playback.",
        |ui| {
            if labeled_slider(ui, &mut s.sound_volume, 0..=200, "Sound volume", Some("%")).changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Spoken notifications",
        "Announce key connection and channel events.",
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.spoken_messages,
                "Enable spoken notifications",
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
        "Speech volume (%)",
        "Volume for spoken system announcements.",
        |ui| {
            if labeled_slider(
                ui,
                &mut s.speech_volume,
                0..=200,
                "Speech volume",
                Some("%"),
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
        "Announcement language",
        "Follow interface language or pick English / Deutsch prompts.",
        |ui| {
            let mut lang = match s.speech_language.as_str() {
                "en" => "en",
                "de" => "de",
                _ => "interface",
            };
            if dropdown(
                ui,
                theme,
                "set-speech-locale",
                &mut lang,
                SUPPORTED_SPEECH_LANGUAGES,
                speech_language_label,
            ) {
                s.speech_language = lang.to_owned();
                draft.speech_locale = SpeechLocale::from_code(lang);
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Use Windows notifications",
        "Show native OS Action Center toasts when noXa is in the background.",
        |ui| {
            let mut enabled = s.windows_notifications.unwrap_or(true);
            if toggle_switch(ui, theme, &mut enabled, "Use Windows notifications").changed() {
                s.windows_notifications = Some(enabled);
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Show message previews in Windows notifications",
        "Include sender and message text in native OS notifications.",
        |ui| {
            let mut previews = s.native_notification_previews.unwrap_or(true);
            if toggle_switch(
                ui,
                theme,
                &mut previews,
                "Show message previews in Windows notifications",
            )
            .changed()
            {
                s.native_notification_previews = Some(previews);
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Do Not Disturb",
        "Silence toasts and audio alerts.",
        |ui| {
            if toggle_switch(ui, theme, &mut s.dnd_enabled, "Do Not Disturb").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Quiet hours schedule",
        "Optional 24h window (HH:MM) for automatic Do Not Disturb.",
        |ui| {
            ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                ui.horizontal(|ui| {
                    if text_input_with_width(
                        ui,
                        theme,
                        "set-dnd-from",
                        &mut s.dnd_from,
                        "22:00",
                        false,
                        "DND start time",
                        72.0,
                    )
                    .changed()
                    {
                        draft.dirty = true;
                    }
                    ui.label(egui::RichText::new("to").color(c.text_faint));
                    if text_input_with_width(
                        ui,
                        theme,
                        "set-dnd-to",
                        &mut s.dnd_to,
                        "08:00",
                        false,
                        "DND end time",
                        72.0,
                    )
                    .changed()
                    {
                        draft.dirty = true;
                    }
                });
                let has_from = !s.dnd_from.trim().is_empty();
                let has_to = !s.dnd_to.trim().is_empty();
                let invalid_from =
                    has_from && noxa_client::parse_hhmm_minutes(&s.dnd_from).is_none();
                let invalid_to = has_to && noxa_client::parse_hhmm_minutes(&s.dnd_to).is_none();
                if has_from != has_to || invalid_from || invalid_to {
                    ui.label(
                        egui::RichText::new("Use 24h HH:MM for both start and end")
                            .size(theme.typography.xs)
                            .color(c.danger),
                    );
                }
            });
        },
    );
    setting_row(
        ui,
        theme,
        "Channel join & leave alerts",
        "Notify when members enter or leave your voice room.",
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.notify_join_leave,
                "Notify on channel join and leave",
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
        "Connection state alerts",
        "Notify on server connect, disconnect, and reconnect.",
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.notify_connection,
                "Notify on connection events",
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    ui.add_space(6.0);
    ui.label(
        egui::RichText::new(format!(
            "Sound Cue Catalog ({} events across {} groups)",
            SOUND_CATALOG.len(),
            SoundCategory::ALL.len()
        ))
        .size(theme.typography.xs)
        .color(c.text_faint),
    );
    for &cat in SoundCategory::ALL {
        let count = sound_cues_in_category(cat).count();
        ui.label(
            egui::RichText::new(format!("- {} ({count} cues)", cat.label()))
                .size(theme.typography.xs)
                .color(c.text_dim),
        );
    }
}
