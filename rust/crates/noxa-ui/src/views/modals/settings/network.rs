//! Settings page: network and diagnostics.

use egui::{CornerRadius, Ui};

use super::setting_row;
use crate::model::{UiAction, UiState, safe_clamp_f32, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button, button_enabled, toggle_switch};

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.reconnect_on_loss = def.reconnect_on_loss;
    s.disable_quic = def.disable_quic;
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState, actions: &mut Vec<UiAction>) {
    let c = &theme.colors;
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;

    setting_row(
        ui,
        theme,
        "Reconnect automatically",
        "Resume session after transient drops.",
        |ui| {
            if toggle_switch(ui, theme, &mut s.reconnect_on_loss, "Reconnect on loss").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Disable QUIC transport",
        "Force TLS 1.3 over TCP.",
        |ui| {
            if toggle_switch(ui, theme, &mut s.disable_quic, "Disable QUIC").changed() {
                draft.dirty = true;
            }
        },
    );
    setting_row(
        ui,
        theme,
        "Connection benchmark",
        "Measure delay, jitter and loss to the active server. If the server allows it, a temporary guest also signs in and sends test sound for 20 seconds; others can see that guest.",
        |ui| {
            let label = if draft.benchmark_running {
                "Running…"
            } else {
                "Run Benchmark"
            };
            if button_enabled(
                ui,
                theme,
                label,
                ButtonVariant::Secondary,
                !draft.benchmark_running,
            )
            .clicked()
            {
                draft.benchmark_running = true;
                actions.push(UiAction::RunConnectionBenchmark);
            }
        },
    );
    if let Some(summary) = draft.benchmark_summary.clone() {
        ui.add_space(6.0);
        egui::Frame::NONE
            .fill(c.bg_panel)
            .stroke(c.accent_stroke())
            .corner_radius(CornerRadius::same(theme.radius.md))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Latest Benchmark")
                            .font(theme.typography.semibold_font(theme.typography.sm))
                            .color(c.text),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if button(ui, theme, "Copy", ButtonVariant::Ghost).clicked() {
                            actions.push(UiAction::CopyText(summary.clone()));
                        }
                    });
                });
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(sanitize_display_text(&summary))
                            .font(theme.typography.mono_font(theme.typography.xs))
                            .color(c.text_dim),
                    )
                    .wrap(),
                );
            });
    }
    if let Some(srv) = state.servers.get(state.active_server_idx)
        && let Some(call) = &srv.active_call
    {
        let d = &call.diagnostics;
        let jitter = safe_clamp_f32(d.jitter_ms, 0.0, 9999.0);
        let loss = safe_clamp_f32(d.packet_loss_pct, 0.0, 100.0);
        let safe_codec = sanitize_display_text(&d.codec);
        ui.add_space(8.0);
        egui::Frame::NONE
                    .fill(c.bg_panel)
                    .stroke(c.border_stroke())
                    .corner_radius(CornerRadius::same(theme.radius.md))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("Live Voice Telemetry")
                                    .font(theme.typography.semibold_font(theme.typography.sm))
                                    .color(c.text),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if button(ui, theme, "Copy JSON", ButtonVariant::Ghost)
                                        .clicked()
                                    {
                                        let escaped_codec =
                                            safe_codec.replace('\\', "\\\\").replace('"', "\\\"");
                                        let json = format!(
                                            r#"{{"rtt_ms":{},"jitter_ms":{jitter:.1},"packet_loss_pct":{loss:.2},"codec":"{escaped_codec}","bitrate_kbps":{},"e2ee_epoch":{}}}"#,
                                            d.rtt_ms, d.bitrate_kbps, d.e2ee_epoch
                                        );
                                        actions.push(UiAction::CopyText(json));
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            // Only display jitter/loss when real voice telemetry has been measured
                            // (avoid showing fake `0.0 ms` / `0.00%` defaults — `REVIEW-584-585.md` #9).
                            let jitter_label = if jitter > 0.0 {
                                format!("{jitter:.1} ms")
                            } else {
                                "—".to_owned()
                            };
                            let loss_label = if jitter > 0.0 || loss > 0.0 {
                                format!("{loss:.2}%")
                            } else {
                                "—".to_owned()
                            };
                            for (k, v) in [
                                ("RTT", format!("{} ms", d.rtt_ms)),
                                ("Jitter", jitter_label),
                                ("Loss", loss_label),
                                ("Codec", format!("{safe_codec} ({} kbps)", d.bitrate_kbps)),
                                ("E2EE Epoch", d.e2ee_epoch.to_string()),
                            ] {
                                egui::Frame::NONE
                                    .fill(c.bg_raised)
                                    .stroke(c.border_stroke())
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(egui::Margin::symmetric(10, 6))
                                    .show(ui, |ui| {
                                        ui.vertical(|ui| {
                                            ui.label(
                                                egui::RichText::new(k)
                                                    .size(10.5)
                                                    .color(c.text_faint),
                                            );
                                            ui.label(
                                                egui::RichText::new(v)
                                                    .font(
                                                        theme
                                                            .typography
                                                            .mono_font(theme.typography.sm),
                                                    )
                                                    .color(c.text),
                                            );
                                        });
                                    });
                            }
                        });
                    });
    }
}
