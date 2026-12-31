//! Settings page: audio and voice.

use egui::{CornerRadius, Rect, Sense, Stroke, Ui, pos2, vec2};

use super::{SETTINGS_FEATURES, device_dropdown, labeled_slider, setting_row_gated};
use crate::model::{UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::voice_model::{MicCheckPhase, VoiceAction};
use crate::widgets::{ButtonVariant, button, dropdown, toggle_switch};

/// Supported voice activation modes (`SET-014`, `OPT-025`).
const ACTIVATION_MODES: &[&str] = &["ptt", "vad", "continuous"];

fn activation_mode_label(mode: &str) -> &'static str {
    match mode {
        "vad" => "Voice Activity (VAD)",
        "continuous" => "Continuous Transmission",
        _ => "Push-to-Talk (PTT)",
    }
}

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.capture_device_id = def.capture_device_id;
    s.playback_device_id = def.playback_device_id;
    s.activation_mode = def.activation_mode;
    s.volume = def.volume;
    s.vad_threshold = def.vad_threshold;
    s.echo_cancellation = def.echo_cancellation;
    s.noise_suppression = def.noise_suppression;
    s.voice_limiter = def.voice_limiter;
    s.gain_normalize = def.gain_normalize;
    s.positional_audio = def.positional_audio;
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState, actions: &mut Vec<UiAction>) {
    let c = &theme.colors;
    let call_level = state
        .active_server()
        .and_then(|srv| srv.active_call.as_ref())
        .map_or(0.0, |call| call.mic_level);
    let check = &state.voice.mic_check;
    let testing = check.phase != MicCheckPhase::Idle;
    let level = if testing { check.level } else { call_level };
    let check_error = check.error.clone();
    let microphone_problem = state.voice.microphone.problem();
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;
    let avail = SETTINGS_FEATURES.audio_engine;

    setting_row_gated(
        ui,
        theme,
        "Capture device",
        "Microphone used for voice transmission.",
        avail,
        |ui| {
            if device_dropdown(
                ui,
                "set-capture-device",
                &mut s.capture_device_id,
                &state.voice.input_devices,
            ) {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Playback device",
        "Speakers or headphones used for voice playback.",
        avail,
        |ui| {
            if device_dropdown(
                ui,
                "set-playback-device",
                &mut s.playback_device_id,
                &state.voice.output_devices,
            ) {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Activation mode",
        "Choose how your microphone opens for voice transmission.",
        avail,
        |ui| {
            let mut mode = match s.activation_mode.as_str() {
                "vad" => "vad",
                "continuous" => "continuous",
                _ => "ptt",
            };
            if dropdown(
                ui,
                theme,
                "set-activation-mode",
                &mut mode,
                ACTIVATION_MODES,
                activation_mode_label,
            ) {
                s.activation_mode = mode.to_owned();
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Output volume",
        "Master playback level (%).",
        avail,
        |ui| {
            if labeled_slider(ui, &mut s.volume, 0..=200, "Output volume", Some("%")).changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Voice activation threshold",
        "Sensitivity percentage (1-100%; lower triggers more easily).",
        avail,
        |ui| {
            if !s.vad_threshold.is_finite() {
                s.vad_threshold = 50.0;
            }
            ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                if labeled_slider(
                    ui,
                    &mut s.vad_threshold,
                    1.0..=100.0,
                    "Voice activation threshold",
                    Some("%"),
                )
                .changed()
                {
                    draft.dirty = true;
                }
                // Gate indicator: left muted zone below threshold, right active speaking zone
                let (bar_r, _) = ui.allocate_exact_size(vec2(190.0, 8.0), Sense::hover());
                if ui.is_rect_visible(bar_r) {
                    let thresh_frac = (s.vad_threshold / 100.0).clamp(0.0, 1.0) as f32;
                    ui.painter()
                        .rect_filled(bar_r, CornerRadius::same(4), c.bg_panel);
                    let gate_x = bar_r.left() + bar_r.width() * thresh_frac;
                    ui.painter().rect_filled(
                        Rect::from_min_max(pos2(gate_x, bar_r.top()), bar_r.max),
                        CornerRadius::same(4),
                        c.accent.gamma_multiply(0.55),
                    );
                    // The live level: right of the line others hear you.
                    ui.painter().rect_filled(
                        Rect::from_min_size(
                            bar_r.min,
                            vec2(bar_r.width() * level.clamp(0.0, 1.0), bar_r.height()),
                        ),
                        CornerRadius::same(4),
                        c.online,
                    );
                    ui.painter().line_segment(
                        [
                            pos2(gate_x, bar_r.top() - 1.0),
                            pos2(gate_x, bar_r.bottom() + 1.0),
                        ],
                        Stroke::new(2.0, c.text),
                    );
                }
                let text = if testing {
                    "Stop test"
                } else {
                    "Test microphone"
                };
                if button(ui, theme, text, ButtonVariant::Secondary).clicked() {
                    actions.push(UiAction::Voice(if testing {
                        VoiceAction::StopMicCheck
                    } else {
                        VoiceAction::StartMicTest { loopback: false }
                    }));
                }
                if let Some(problem) = check_error.or(microphone_problem) {
                    ui.label(
                        egui::RichText::new(sanitize_display_text(&problem))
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
        "Echo cancellation",
        "Suppress loudspeaker bleed into mic.",
        avail,
        |ui| {
            if toggle_switch(ui, theme, &mut s.echo_cancellation, "Echo cancellation").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Noise suppression",
        "Filter steady background noise.",
        avail,
        |ui| {
            if toggle_switch(ui, theme, &mut s.noise_suppression, "Noise suppression").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Voice limiter",
        "Prevent clipping on loud peaks.",
        avail,
        |ui| {
            if toggle_switch(ui, theme, &mut s.voice_limiter, "Voice limiter").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Gain normalization",
        "Balance quiet and loud speakers.",
        avail,
        |ui| {
            if toggle_switch(ui, theme, &mut s.gain_normalize, "Gain normalization").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Positional audio",
        "Spatialize speakers in supported rooms.",
        avail,
        |ui| {
            if toggle_switch(ui, theme, &mut s.positional_audio, "Positional audio").changed() {
                draft.dirty = true;
            }
        },
    );
}
