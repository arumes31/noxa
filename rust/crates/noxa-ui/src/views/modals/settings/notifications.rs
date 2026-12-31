//! Settings page: notifications and sounds.

use std::time::{SystemTime, UNIX_EPOCH};

use egui::{CornerRadius, Ui};

use super::{SETTINGS_FEATURES, labeled_slider, setting_row, setting_row_gated};
use crate::audio_catalog::{SOUND_CATALOG, SoundCategory, SpeechLocale, sound_cues_in_category};
use crate::model::{UiAction, UiState};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, badge_pill, button, dropdown, text_input_with_width, toggle_switch,
};

/// Supported announcement language values matching `noxa-client/src/settings.rs::validate_settings`.
const SUPPORTED_SPEECH_LANGUAGES: &[&str] = &["interface", "en", "de"];

/// Representative sound cue ID auditioned for each category's Listen button.
fn preview_cue_for_category(cat: SoundCategory) -> &'static str {
    sound_cues_in_category(cat)
        .next()
        .map_or("connection_connected", |cue| cue.id)
}

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn minute_of_day(unix_ms: i64, utc_offset_minutes: i64) -> u16 {
    (unix_ms.div_euclid(60_000) + utc_offset_minutes).rem_euclid(1440) as u16
}

/// Computes human-readable reasons why notification audio is currently silenced
/// (`INTERFACE-GAPS.md` #167).
pub(crate) fn compute_audio_silence_reasons(
    s: &noxa_client::Settings,
    now_ms: i64,
    now_minute: u16,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if SETTINGS_FEATURES.notification_snooze && s.notification_snooze_until > now_ms {
        let mins = s
            .notification_snooze_until
            .saturating_sub(now_ms)
            .saturating_add(59_999)
            / 60_000;
        reasons.push(format!("Notifications are snoozed ({mins} min remaining)."));
    }
    if s.dnd_enabled {
        reasons.push("Do Not Disturb is on — toasts and audio cues are silenced.".to_owned());
    } else if noxa_client::is_in_dnd_quiet_hours(&s.dnd_from, &s.dnd_to, now_minute) {
        reasons.push(format!(
            "Quiet hours active ({}–{}) — toasts and audio cues are silenced.",
            s.dnd_from.trim(),
            s.dnd_to.trim()
        ));
    }
    if !s.play_sounds {
        reasons.push("Sound playback master switch is off.".to_owned());
    } else if !s.effects_enabled {
        reasons.push("Sound effects are disabled.".to_owned());
    } else if s.sound_volume <= 0 {
        reasons.push("Sound volume is set to 0%.".to_owned());
    }
    if !s.spoken_messages {
        reasons.push("Spoken notifications are disabled.".to_owned());
    } else if s.speech_volume <= 0 {
        reasons.push("Speech volume is set to 0%.".to_owned());
    }
    reasons
}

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

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState, actions: &mut Vec<UiAction>) {
    let c = &theme.colors;
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;

    // Live audio / silence-reason banner (`INTERFACE-GAPS.md` #167)
    let now_ms = current_unix_ms();
    let now_minute = minute_of_day(now_ms, state.utc_offset_minutes);
    let silence_reasons = compute_audio_silence_reasons(s, now_ms, now_minute);
    let snooze_active = s.notification_snooze_until > now_ms;
    egui::Frame::NONE
        .fill(if silence_reasons.is_empty() {
            c.bg_panel.blend(c.accent.gamma_multiply(0.06))
        } else {
            c.bg_panel
        })
        .stroke(if silence_reasons.is_empty() {
            c.accent_stroke()
        } else {
            c.border_stroke()
        })
        .corner_radius(CornerRadius::same(theme.radius.md))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if silence_reasons.is_empty() {
                    badge_pill(ui, theme, "Audio cues active", BadgeTone::Success);
                    ui.label(
                        egui::RichText::new("Sound effects and spoken announcements are ready.")
                            .size(theme.typography.xs)
                            .color(c.text_dim),
                    );
                } else {
                    badge_pill(
                        ui,
                        theme,
                        "Audio partially or fully silenced",
                        BadgeTone::Warn,
                    );
                    if snooze_active {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if button(ui, theme, "End Snooze", ButtonVariant::Ghost).clicked() {
                                actions.push(UiAction::SnoozeNotifications(0));
                            }
                        });
                    }
                }
            });
            for reason in &silence_reasons {
                ui.label(
                    egui::RichText::new(format!("• {reason}"))
                        .size(theme.typography.xs)
                        .color(c.text_dim),
                );
            }
        });
    ui.add_space(8.0);

    setting_row(
        ui,
        theme,
        "Sound playback (effects)",
        "Master switch for sound effects and spoken announcements.",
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
            ui.horizontal(|ui| {
                if button(ui, theme, "Test Speech", ButtonVariant::Secondary).clicked() {
                    actions.push(UiAction::PreviewSpeechCue {
                        locale: draft.speech_locale,
                        volume_pct: s.speech_volume,
                    });
                }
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
            });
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
    setting_row_gated(
        ui,
        theme,
        "Channel join & leave alerts",
        "Notify when members enter or leave your voice room.",
        SETTINGS_FEATURES.join_leave_alerts,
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
    setting_row_gated(
        ui,
        theme,
        "Connection state alerts",
        "Notify on server connect, disconnect, and reconnect.",
        SETTINGS_FEATURES.connection_alerts,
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
        .size(theme.typography.sm)
        .strong()
        .color(c.text),
    );
    ui.add_space(4.0);
    for &cat in SoundCategory::ALL {
        let count = sound_cues_in_category(cat).count();
        let cue_id = preview_cue_for_category(cat);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!("{} ({count} cues)", cat.label()))
                    .size(theme.typography.xs)
                    .color(c.text_dim),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .push_id(("preview-sound-cat", cat as usize), |ui| {
                        button(ui, theme, "Listen", ButtonVariant::Ghost).clicked()
                    })
                    .inner
                {
                    actions.push(UiAction::PreviewSoundCue {
                        cue_id: cue_id.to_owned(),
                        volume_pct: s.sound_volume,
                    });
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_hours_banner_uses_local_time() {
        let mut s = noxa_client::default_settings();
        (s.dnd_from, s.dnd_to) = ("22:00".to_owned(), "08:00".to_owned());
        // 21:30 UTC is 22:30 in Central Europe in winter.
        let now = (21 * 60 + 30) * 60_000;
        let quiet = |offset| {
            let reasons = compute_audio_silence_reasons(&s, now, minute_of_day(now, offset));
            reasons.iter().any(|r| r.contains("Quiet hours"))
        };
        assert!(quiet(60));
        assert!(!quiet(0));
    }
}
