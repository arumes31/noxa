//! Settings page: audio and voice (including microphone check, loopback,
//! 5-second record/playback, and VAD auto-calibration from `mic-check-ui.js`).

use egui::{CornerRadius, Rect, Sense, Stroke, Ui, pos2, vec2};

use super::{SETTINGS_FEATURES, device_dropdown, labeled_slider, setting_row_gated};
use crate::model::{UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::voice_model::{MicCheckPhase, VoiceAction};
use crate::widgets::{ButtonVariant, button, button_enabled, dropdown, toggle_switch};

/// Localized page copy kept in one place for future EN/DE translation tables.
mod copy {
    pub const CAPTURE_DEVICE_TITLE: &str = "Capture device";
    pub const CAPTURE_DEVICE_HELP: &str = "Microphone used for voice transmission.";
    pub const PLAYBACK_DEVICE_TITLE: &str = "Playback device";
    pub const PLAYBACK_DEVICE_HELP: &str = "Speakers or headphones used for voice playback.";
    pub const ACTIVATION_MODE_TITLE: &str = "Activation mode";
    pub const ACTIVATION_MODE_HELP: &str =
        "Choose how your microphone opens for voice transmission.";
    pub const OUTPUT_VOLUME_TITLE: &str = "Output volume";
    pub const OUTPUT_VOLUME_HELP: &str = "Master playback level (%).";
    pub const VAD_THRESHOLD_TITLE: &str = "Voice activation threshold";
    pub const VAD_THRESHOLD_HELP: &str =
        "Sensitivity percentage (1-100%; lower triggers more easily).";
    pub const MIC_CHECK_TITLE: &str = "Test your microphone";
    pub const MIC_CHECK_HELP: &str =
        "Preview only · Settings apply after you save. Your existing call is unchanged.";
    pub const START_TEST: &str = "Test microphone";
    pub const STOP_CHECK: &str = "Stop";
    pub const RECORD_SAMPLE: &str = "Record 5 seconds";
    pub const RECORD_AGAIN: &str = "Record again";
    pub const LISTEN_RECORDING: &str = "Listen to recording";
    pub const AUTO_CALIBRATE: &str = "Auto-calibrate";
    pub const APPLY_SUGGESTED: &str = "Use suggested threshold";
    pub const LOOPBACK_LABEL: &str = "Loopback test (hear yourself — use headphones!)";
    pub const RECORD_READY: &str = "Recording ready. Listen, or record again.";
    pub const PLAYING_SAMPLE: &str = "Playing back your 5-second sample…";
    pub const ECHO_TITLE: &str = "Echo cancellation";
    pub const ECHO_HELP: &str = "Suppress loudspeaker bleed into mic.";
    pub const NOISE_TITLE: &str = "Noise suppression";
    pub const NOISE_HELP: &str = "Filter steady background noise.";
    pub const LIMITER_TITLE: &str = "Voice limiter";
    pub const LIMITER_HELP: &str = "Prevent clipping on loud peaks.";
    pub const GAIN_TITLE: &str = "Gain normalization";
    pub const GAIN_HELP: &str = "Balance quiet and loud speakers.";
    pub const POSITIONAL_TITLE: &str = "Positional audio";
    pub const POSITIONAL_HELP: &str = "Spatialize speakers in supported rooms.";
}

/// Supported voice activation modes (`SET-014`, `OPT-025`).
const ACTIVATION_MODES: &[&str] = &["ptt", "vad", "continuous"];

fn activation_mode_label(mode: &str) -> &'static str {
    match mode {
        "vad" => "Voice Activity (VAD)",
        "continuous" => "Continuous Transmission",
        _ => "Push-to-Talk (PTT)",
    }
}

fn format_db(db: f32) -> String {
    if !db.is_finite() || db <= -60.0 {
        "≤−60.0 dBFS".to_owned()
    } else {
        format!("{db:.1} dBFS")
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
    let check = state.voice.mic_check.clone();
    let busy = check.phase != MicCheckPhase::Idle;
    let testing_live = check.phase == MicCheckPhase::Testing;
    let capturing = matches!(
        check.phase,
        MicCheckPhase::Testing
            | MicCheckPhase::Recording
            | MicCheckPhase::CalibratingSilence
            | MicCheckPhase::CalibratingSpeech
    );
    let level = if capturing { check.level } else { call_level };
    let microphone_problem = state.voice.microphone.problem();
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;
    let avail = SETTINGS_FEATURES.audio_engine;

    setting_row_gated(
        ui,
        theme,
        copy::CAPTURE_DEVICE_TITLE,
        copy::CAPTURE_DEVICE_HELP,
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
        copy::PLAYBACK_DEVICE_TITLE,
        copy::PLAYBACK_DEVICE_HELP,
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
        copy::ACTIVATION_MODE_TITLE,
        copy::ACTIVATION_MODE_HELP,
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
        copy::OUTPUT_VOLUME_TITLE,
        copy::OUTPUT_VOLUME_HELP,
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
        copy::VAD_THRESHOLD_TITLE,
        copy::VAD_THRESHOLD_HELP,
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
                let (bar_r, _) = ui.allocate_exact_size(vec2(220.0, 10.0), Sense::hover());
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
                    let fill_color = if capturing && check.quality == "Clipping" {
                        c.danger
                    } else {
                        c.online
                    };
                    // The live level: right of the line others hear you.
                    ui.painter().rect_filled(
                        Rect::from_min_size(
                            bar_r.min,
                            vec2(bar_r.width() * level.clamp(0.0, 1.0), bar_r.height()),
                        ),
                        CornerRadius::same(4),
                        fill_color,
                    );
                    ui.painter().line_segment(
                        [
                            pos2(gate_x, bar_r.top() - 1.0),
                            pos2(gate_x, bar_r.bottom() + 1.0),
                        ],
                        Stroke::new(2.0, c.text),
                    );
                }
                if capturing && !check.quality.is_empty() {
                    let reading = format!(
                        "{} · {}",
                        format_db(check.level_db),
                        sanitize_display_text(&check.quality)
                    );
                    ui.label(
                        egui::RichText::new(reading)
                            .size(theme.typography.xs)
                            .color(if check.quality == "Clipping" {
                                c.danger
                            } else {
                                c.text_faint
                            }),
                    );
                }
            });
        },
    );
    setting_row_gated(
        ui,
        theme,
        copy::MIC_CHECK_TITLE,
        copy::MIC_CHECK_HELP,
        avail,
        |ui| {
            ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                // Primary actions: Test / Stop, 5s Record, Play sample, Auto-calibrate.
                ui.horizontal_wrapped(|ui| {
                    if busy {
                        if button(ui, theme, copy::STOP_CHECK, ButtonVariant::Primary).clicked() {
                            actions.push(UiAction::Voice(VoiceAction::StopMicCheck));
                        }
                    } else if button(ui, theme, copy::START_TEST, ButtonVariant::Secondary)
                        .clicked()
                    {
                        actions.push(UiAction::Voice(VoiceAction::StartMicTest {
                            loopback: false,
                        }));
                    }

                    let rec_label = if check.has_recording {
                        copy::RECORD_AGAIN
                    } else {
                        copy::RECORD_SAMPLE
                    };
                    if button_enabled(ui, theme, rec_label, ButtonVariant::Secondary, !busy)
                        .clicked()
                    {
                        actions.push(UiAction::Voice(VoiceAction::RecordMicSample));
                    }

                    if button_enabled(
                        ui,
                        theme,
                        copy::LISTEN_RECORDING,
                        ButtonVariant::Secondary,
                        !busy && check.has_recording,
                    )
                    .clicked()
                    {
                        actions.push(UiAction::Voice(VoiceAction::PlayMicSample));
                    }

                    if button_enabled(
                        ui,
                        theme,
                        copy::AUTO_CALIBRATE,
                        ButtonVariant::Secondary,
                        !busy,
                    )
                    .clicked()
                    {
                        actions.push(UiAction::Voice(VoiceAction::CalibrateMic));
                    }
                });

                // Loopback toggle: only active while live mic test is running (`mic-check-ui.js`).
                ui.add_space(4.0);
                ui.add_enabled_ui(testing_live, |ui| {
                    ui.horizontal(|ui| {
                        let mut loop_on = testing_live && check.loopback;
                        if toggle_switch(ui, theme, &mut loop_on, copy::LOOPBACK_LABEL).changed() {
                            actions.push(UiAction::Voice(VoiceAction::SetMicLoopback(loop_on)));
                        }
                        ui.label(
                            egui::RichText::new(copy::LOOPBACK_LABEL)
                                .size(theme.typography.xs)
                                .color(if testing_live { c.text } else { c.text_faint }),
                        );
                    });
                });

                // Live status / countdown / device line.
                let status_line: Option<String> = match check.phase {
                    MicCheckPhase::Testing => (!check.device.is_empty())
                        .then(|| format!("Testing: {}", sanitize_display_text(&check.device))),
                    MicCheckPhase::Recording => Some(format!(
                        "Recording — {}s remaining",
                        check.seconds_left.max(1)
                    )),
                    MicCheckPhase::CalibratingSilence => Some(format!(
                        "Stay quiet — measuring background noise ({}s)",
                        check.seconds_left.max(1)
                    )),
                    MicCheckPhase::CalibratingSpeech => Some(format!(
                        "Speak normally — measuring your voice ({}s)",
                        check.seconds_left.max(1)
                    )),
                    MicCheckPhase::Playing => Some(copy::PLAYING_SAMPLE.to_owned()),
                    MicCheckPhase::Idle => {
                        check.has_recording.then(|| copy::RECORD_READY.to_owned())
                    }
                };
                if let Some(line) = status_line {
                    ui.label(
                        egui::RichText::new(line)
                            .size(theme.typography.xs)
                            .color(c.text_faint),
                    );
                }

                // Auto-calibration suggestion + one-click apply to draft `vad_threshold`.
                if !busy
                    && let Some(suggested) = check.suggested_threshold
                    && suggested.is_finite()
                {
                    let clamped = suggested.clamp(1.0, 100.0);
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("Suggested threshold: {clamped:.1}%"))
                                .size(theme.typography.xs)
                                .color(c.accent),
                        );
                        if button(ui, theme, copy::APPLY_SUGGESTED, ButtonVariant::Primary)
                            .clicked()
                        {
                            s.vad_threshold = clamped;
                            draft.dirty = true;
                        }
                    });
                }

                if let Some(problem) = check.error.or(microphone_problem) {
                    ui.label(
                        egui::RichText::new(sanitize_display_text(&problem))
                            .size(theme.typography.xs)
                            .color(c.danger),
                    );
                }
            });
        },
    );
    setting_row_gated(ui, theme, copy::ECHO_TITLE, copy::ECHO_HELP, avail, |ui| {
        if toggle_switch(ui, theme, &mut s.echo_cancellation, copy::ECHO_TITLE).changed() {
            draft.dirty = true;
        }
    });
    setting_row_gated(
        ui,
        theme,
        copy::NOISE_TITLE,
        copy::NOISE_HELP,
        avail,
        |ui| {
            if toggle_switch(ui, theme, &mut s.noise_suppression, copy::NOISE_TITLE).changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        copy::LIMITER_TITLE,
        copy::LIMITER_HELP,
        avail,
        |ui| {
            if toggle_switch(ui, theme, &mut s.voice_limiter, copy::LIMITER_TITLE).changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(ui, theme, copy::GAIN_TITLE, copy::GAIN_HELP, avail, |ui| {
        if toggle_switch(ui, theme, &mut s.gain_normalize, copy::GAIN_TITLE).changed() {
            draft.dirty = true;
        }
    });
    setting_row_gated(
        ui,
        theme,
        copy::POSITIONAL_TITLE,
        copy::POSITIONAL_HELP,
        avail,
        |ui| {
            if toggle_switch(ui, theme, &mut s.positional_audio, copy::POSITIONAL_TITLE).changed() {
                draft.dirty = true;
            }
        },
    );
}
