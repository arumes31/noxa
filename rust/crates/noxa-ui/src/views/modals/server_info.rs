//! Server Information modal (`#161`, mirrors `client/frontend/src/server-info.js`
//! and `server-overview.js`).

use egui::{CornerRadius, Pos2, Rect, Stroke, Ui, pos2, vec2};

use crate::model::{
    CONNECTION_HISTORY_WINDOW_SECS, ConnectionHistorySample, DialogState, ServerInfoDialogState,
    ServerOverviewView, UiAction, UiState, format_bitrate, format_bytes, format_duration,
    format_transport, sanitize_display_text,
};
use crate::theme::Theme;
use crate::voice_model::VoiceNetwork;
use crate::widgets::{ButtonVariant, button, modal_frame};

mod copy {
    pub const TITLE: &str = "Server information";
    pub const LOADING: &str = "Loading server information…";
    pub const NAME: &str = "Name";
    pub const ADDRESS: &str = "Address";
    pub const COPY: &str = "Copy";
    pub const VERSION: &str = "Version";
    pub const PLATFORM: &str = "Platform";
    pub const UNAVAILABLE: &str = "Unavailable on this server";
    pub const UPTIME: &str = "Uptime";
    pub const USERS_CAPACITY: &str = "Users / capacity";
    pub const CHANNELS: &str = "Channels";
    pub const OVERVIEW_TITLE: &str = "Server overview";
    pub const OVERVIEW_LATENCY: &str = "Median latency";
    pub const OVERVIEW_LOSS: &str = "Audio loss";
    pub const OVERVIEW_JITTER: &str = "Audio jitter";
    pub const OVERVIEW_TRAFFIC: &str = "Server traffic";
    pub const TRAFFIC_SINCE_START: &str = "Since start";
    pub const TRAFFIC_7D: &str = "Last 7 days";
    pub const TRAFFIC_30D: &str = "Last 30 days";
    pub const TRAFFIC_ALL: &str = "All time";
    pub const STORAGE_DELAYED: &str =
        "Traffic history storage is delayed; recent totals are kept in memory.";
    pub const YOUR_CONNECTION: &str = "Your connection";
    pub const SERVER_LATENCY: &str = "Server latency";
    pub const INCOMING_AUDIO_LOSS: &str = "Incoming audio loss";
    pub const AUDIO_JITTER: &str = "Audio jitter (highest)";
    pub const CONNECTED_FOR: &str = "Connected for:";
    pub const TRANSPORT: &str = "Transport:";
    pub const VOICE_PATH: &str = "Voice path:";
    pub const RELAYED: &str = "relayed";
    pub const TRANSFERRED: &str = "Transferred";
    pub const IN_COL: &str = "In";
    pub const OUT_COL: &str = "Out";
    pub const CONTROL_DATA: &str = "Control data";
    pub const MEDIA_RATE: &str = "Media / second";
    pub const TRAFFIC_NOTE: &str = "In = received, Out = sent. Data excludes protocol headers. Audio loss and jitter are measured while in voice.";
    pub const RECENT_HISTORY: &str = "Recent latency & audio loss";
    pub const CHART_LATENCY: &str = "Server latency (ms, last 60 seconds)";
    pub const CHART_LOSS: &str = "Incoming audio loss (%, last 60 seconds)";
    pub const NO_SAMPLES: &str = "Waiting for samples…";
    pub const FOOTER_HINT: &str = "Updates every 2 seconds while visible";
    pub const CLOSE: &str = "Close";
    pub const DASH: &str = "—";
}

pub(super) fn render_server_info_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let info = state.server_info.clone();
    let voice_net = state.voice.network.clone();
    let mic_quality = state.voice.incoming_mic_quality();
    let in_voice = state
        .active_server()
        .is_some_and(|s| s.voice_channel_id > 0 || s.active_call.is_some());
    let mut should_close = false;
    let closed = modal_frame(
        ctx,
        theme,
        "server-info-modal",
        copy::TITLE,
        vec2(620.0, 560.0),
        |ui| {
            let c = &theme.colors;
            let body_h = (ui.available_height() - 44.0).max(200.0);
            egui::ScrollArea::vertical()
                .id_salt("server-info-scroll")
                .max_height(body_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if info.loading && info.name.is_empty() && info.error.is_none() {
                        ui.label(
                            egui::RichText::new(copy::LOADING)
                                .size(theme.typography.sm)
                                .color(c.text_dim),
                        );
                        ui.add_space(8.0);
                    }

                    render_server_details(ui, theme, &info, actions);
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(10.0);

                    render_server_overview(ui, theme, info.overview.as_ref());
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(10.0);

                    render_your_connection(ui, theme, &info, &voice_net, mic_quality, in_voice);

                    if let Some(err) = info.error.as_deref().filter(|s| !s.is_empty()) {
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new(sanitize_display_text(err))
                                .size(theme.typography.xs)
                                .color(c.warn),
                        );
                    }
                });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(copy::FOOTER_HINT)
                        .size(theme.typography.xs)
                        .color(c.text_faint),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if button(ui, theme, copy::CLOSE, ButtonVariant::Primary).clicked() {
                        should_close = true;
                    }
                });
            });
        },
    );
    if closed || should_close {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}

fn render_server_details(
    ui: &mut Ui,
    theme: &Theme,
    info: &ServerInfoDialogState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let name = if info.name.is_empty() {
        copy::DASH.to_owned()
    } else {
        sanitize_display_text(&info.name)
    };
    let addr = sanitize_display_text(&info.addr);
    let version = if info.version.is_empty() {
        copy::DASH.to_owned()
    } else {
        sanitize_display_text(&info.version)
    };
    let platform = if info.platform.is_empty() {
        copy::UNAVAILABLE.to_owned()
    } else {
        sanitize_display_text(&info.platform)
    };
    let uptime = format_duration(info.current_uptime_secs());
    let users = match (info.clients_online, info.max_clients) {
        (Some(online), Some(max)) => format!("{online} / {max}"),
        (Some(online), None) => format!("{online} / {}", copy::DASH),
        _ => copy::DASH.to_owned(),
    };
    let channels = info
        .channels_online
        .map_or_else(|| copy::DASH.to_owned(), |n| n.to_string());

    egui::Grid::new("server-info-details-grid")
        .num_columns(2)
        .spacing(vec2(16.0, 6.0))
        .min_col_width(130.0)
        .show(ui, |ui| {
            kv_row(ui, theme, copy::NAME, &name, false);

            ui.label(
                egui::RichText::new(copy::ADDRESS)
                    .size(theme.typography.sm)
                    .color(c.text_dim),
            );
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(if addr.is_empty() { copy::DASH } else { &addr })
                        .font(theme.typography.mono_font(theme.typography.sm))
                        .color(c.text),
                );
                if !info.addr.is_empty()
                    && button(ui, theme, copy::COPY, ButtonVariant::Secondary).clicked()
                {
                    ui.ctx().copy_text(info.addr.clone());
                    actions.push(UiAction::CopyText(info.addr.clone()));
                }
            });
            ui.end_row();

            kv_row(ui, theme, copy::VERSION, &version, true);
            kv_row(ui, theme, copy::PLATFORM, &platform, false);
            kv_row(ui, theme, copy::UPTIME, &uptime, true);
            kv_row(ui, theme, copy::USERS_CAPACITY, &users, true);
            kv_row(ui, theme, copy::CHANNELS, &channels, true);
        });
}

fn render_server_overview(ui: &mut Ui, theme: &Theme, overview: Option<&ServerOverviewView>) {
    let c = &theme.colors;
    ui.label(
        egui::RichText::new(copy::OVERVIEW_TITLE)
            .font(theme.typography.semibold_font(theme.typography.sm))
            .color(c.text),
    );
    ui.add_space(6.0);
    let Some(ov) = overview else {
        ui.label(
            egui::RichText::new(copy::UNAVAILABLE)
                .size(theme.typography.xs)
                .color(c.text_faint),
        );
        return;
    };

    let lat = ov
        .latency_ms
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map_or_else(|| copy::DASH.to_owned(), |v| format!("{v:.0} ms"));
    let loss = ov
        .loss_percent
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map_or_else(|| copy::DASH.to_owned(), |v| format!("{v:.2} %"));
    let jitter = ov
        .jitter_ms
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map_or_else(|| copy::DASH.to_owned(), |v| format!("{v:.1} ms"));

    render_metric_strip(
        ui,
        theme,
        &[
            (copy::OVERVIEW_LATENCY, &lat),
            (copy::OVERVIEW_LOSS, &loss),
            (copy::OVERVIEW_JITTER, &jitter),
        ],
    );
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(format!(
            "{} clients · {} latency · {} loss · {} jitter samples",
            ov.clients, ov.latency_samples, ov.loss_samples, ov.jitter_samples
        ))
        .size(theme.typography.xs)
        .color(c.text_faint),
    );

    if let Some(traffic) = &ov.traffic {
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(copy::OVERVIEW_TRAFFIC)
                .font(theme.typography.medium_font(theme.typography.xs))
                .color(c.text_dim),
        );
        ui.add_space(4.0);
        egui::Grid::new("server-overview-traffic-grid")
            .num_columns(3)
            .spacing(vec2(18.0, 4.0))
            .min_col_width(110.0)
            .show(ui, |ui| {
                table_header(ui, theme, copy::TRANSFERRED, copy::IN_COL, copy::OUT_COL);
                traffic_row(
                    ui,
                    theme,
                    copy::TRAFFIC_SINCE_START,
                    format_bytes(Some(traffic.since_start.in_bytes)),
                    format_bytes(Some(traffic.since_start.out_bytes)),
                );
                traffic_row(
                    ui,
                    theme,
                    copy::TRAFFIC_7D,
                    format_bytes(traffic.days_7.map(|t| t.in_bytes)),
                    format_bytes(traffic.days_7.map(|t| t.out_bytes)),
                );
                traffic_row(
                    ui,
                    theme,
                    copy::TRAFFIC_30D,
                    format_bytes(traffic.days_30.map(|t| t.in_bytes)),
                    format_bytes(traffic.days_30.map(|t| t.out_bytes)),
                );
                traffic_row(
                    ui,
                    theme,
                    copy::TRAFFIC_ALL,
                    format_bytes(traffic.all_time.map(|t| t.in_bytes)),
                    format_bytes(traffic.all_time.map(|t| t.out_bytes)),
                );
            });
        if !traffic.storage_ok {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(copy::STORAGE_DELAYED)
                    .size(theme.typography.xs)
                    .color(c.warn),
            );
        }
    }
}

fn render_your_connection(
    ui: &mut Ui,
    theme: &Theme,
    info: &ServerInfoDialogState,
    voice_net: &VoiceNetwork,
    (mic_loss, mic_jitter): (Option<f64>, Option<f64>),
    in_voice: bool,
) {
    let c = &theme.colors;
    ui.label(
        egui::RichText::new(copy::YOUR_CONNECTION)
            .font(theme.typography.semibold_font(theme.typography.sm))
            .color(c.text),
    );
    ui.add_space(6.0);

    let ping = info
        .self_ping_ms
        .filter(|&v| v >= 0)
        .map_or_else(|| copy::DASH.to_owned(), |v| format!("{v} ms"));
    let loss = mic_loss
        .filter(|_| in_voice)
        .map_or_else(|| copy::DASH.to_owned(), |v| format!("{v:.2} %"));
    let jitter = mic_jitter
        .filter(|_| in_voice)
        .map_or_else(|| copy::DASH.to_owned(), |v| format!("{v:.1} ms"));

    render_metric_strip(
        ui,
        theme,
        &[
            (copy::SERVER_LATENCY, &ping),
            (copy::INCOMING_AUDIO_LOSS, &loss),
            (copy::AUDIO_JITTER, &jitter),
        ],
    );
    ui.add_space(6.0);

    ui.horizontal_wrapped(|ui| {
        ui.label(
            egui::RichText::new(format!(
                "{} {}",
                copy::CONNECTED_FOR,
                format_duration(info.connected_duration_secs())
            ))
            .size(theme.typography.xs)
            .color(c.text_dim),
        );
        if !info.self_transport.is_empty() {
            ui.add_space(12.0);
            ui.label(
                egui::RichText::new(format!(
                    "{} {}",
                    copy::TRANSPORT,
                    format_transport(&info.self_transport)
                ))
                .size(theme.typography.xs)
                .color(c.text_dim),
            );
        }
        if in_voice && !voice_net.path.is_empty() {
            ui.add_space(12.0);
            let path_text = if voice_net.relayed {
                format!("{} ({})", voice_net.path, copy::RELAYED)
            } else {
                voice_net.path.clone()
            };
            ui.label(
                egui::RichText::new(format!("{} {path_text}", copy::VOICE_PATH))
                    .size(theme.typography.xs)
                    .color(c.text_dim),
            );
        }
    });

    ui.add_space(8.0);
    egui::Grid::new("server-info-connection-traffic-grid")
        .num_columns(3)
        .spacing(vec2(18.0, 4.0))
        .min_col_width(110.0)
        .show(ui, |ui| {
            table_header(ui, theme, copy::TRANSFERRED, copy::IN_COL, copy::OUT_COL);
            traffic_row(
                ui,
                theme,
                copy::CONTROL_DATA,
                format_bytes(info.self_control_in_bytes),
                format_bytes(info.self_control_out_bytes),
            );
            let (rate_in, rate_out) = if in_voice {
                (
                    format_bitrate(voice_net.kbps_in.map(|k| u64::from(k) * 1000)),
                    format_bitrate(voice_net.kbps_out.map(|k| u64::from(k) * 1000)),
                )
            } else {
                (copy::DASH.to_owned(), copy::DASH.to_owned())
            };
            traffic_row(ui, theme, copy::MEDIA_RATE, rate_in, rate_out);
        });

    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(copy::TRAFFIC_NOTE)
            .size(theme.typography.xs)
            .color(c.text_faint),
    );

    ui.add_space(8.0);
    egui::CollapsingHeader::new(
        egui::RichText::new(copy::RECENT_HISTORY)
            .size(theme.typography.sm)
            .color(c.text),
    )
    .id_salt("server-info-history-collapse")
    .default_open(false)
    .show(ui, |ui| {
        ui.label(
            egui::RichText::new(copy::CHART_LATENCY)
                .size(theme.typography.xs)
                .color(c.text_dim),
        );
        paint_sparkline(
            ui,
            theme,
            &info.history,
            |s| s.ping_ms,
            "ms",
            c.accent,
            64.0,
        );
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(copy::CHART_LOSS)
                .size(theme.typography.xs)
                .color(c.text_dim),
        );
        paint_sparkline(ui, theme, &info.history, |s| s.loss_pct, "%", c.warn, 52.0);
    });
}

fn kv_row(ui: &mut Ui, theme: &Theme, label: &str, value: &str, mono: bool) {
    let c = &theme.colors;
    ui.label(
        egui::RichText::new(label)
            .size(theme.typography.sm)
            .color(c.text_dim),
    );
    let rt = if mono {
        egui::RichText::new(value)
            .font(theme.typography.mono_font(theme.typography.sm))
            .color(c.text)
    } else {
        egui::RichText::new(value)
            .size(theme.typography.sm)
            .color(c.text)
    };
    ui.label(rt);
    ui.end_row();
}

fn table_header(ui: &mut Ui, theme: &Theme, col0: &str, col1: &str, col2: &str) {
    let c = &theme.colors;
    for label in [col0, col1, col2] {
        ui.label(
            egui::RichText::new(label)
                .font(theme.typography.semibold_font(theme.typography.xs))
                .color(c.text_dim),
        );
    }
    ui.end_row();
}

fn traffic_row(ui: &mut Ui, theme: &Theme, label: &str, incoming: String, outgoing: String) {
    let c = &theme.colors;
    ui.label(
        egui::RichText::new(label)
            .size(theme.typography.xs)
            .color(c.text_dim),
    );
    ui.label(
        egui::RichText::new(incoming)
            .font(theme.typography.mono_font(theme.typography.xs))
            .color(c.text),
    );
    ui.label(
        egui::RichText::new(outgoing)
            .font(theme.typography.mono_font(theme.typography.xs))
            .color(c.text),
    );
    ui.end_row();
}

fn render_metric_strip(ui: &mut Ui, theme: &Theme, items: &[(&str, &str)]) {
    let c = &theme.colors;
    let total_w = ui.available_width().max(240.0);
    let gap = 8.0;
    let tile_w =
        ((total_w - gap * (items.len().saturating_sub(1) as f32)) / items.len() as f32).max(80.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for (label, value) in items {
            egui::Frame::NONE
                .fill(c.bg_raised)
                .stroke(c.border_stroke())
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_min_width((tile_w - 22.0).max(60.0));
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new(*label)
                                .size(theme.typography.xs)
                                .color(c.text_dim),
                        );
                        ui.label(
                            egui::RichText::new(*value)
                                .font(theme.typography.mono_font(theme.typography.sm))
                                .color(c.text),
                        );
                    });
                });
        }
    });
}

fn paint_sparkline(
    ui: &mut Ui,
    theme: &Theme,
    samples: &[ConnectionHistorySample],
    extract: impl Fn(&ConnectionHistorySample) -> Option<f64>,
    unit: &str,
    color: egui::Color32,
    height: f32,
) {
    let c = &theme.colors;
    let width = ui.available_width().clamp(200.0, 560.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, height), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), c.bg);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        c.border_stroke(),
        egui::StrokeKind::Inside,
    );

    let values: Vec<(i64, Option<f64>)> = samples
        .iter()
        .map(|s| (s.at_unix, extract(s).filter(|v| v.is_finite() && *v >= 0.0)))
        .collect();
    // The highest real value for the label; the scale never goes below 1 so
    // a flat 0 % line stays at the bottom instead of claiming a 1 % peak.
    let max_val = values
        .iter()
        .filter_map(|(_, v)| *v)
        .fold(0.0_f64, f64::max);
    let scale = max_val.max(1.0);
    let has_samples = values.iter().any(|(_, v)| v.is_some());
    let latest_summary = values.iter().rev().find_map(|(_, v)| *v).map_or_else(
        || copy::NO_SAMPLES.to_owned(),
        |v| format!("Latest {v:.1} {unit}, max {max_val:.1} {unit}"),
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, latest_summary.clone()));
    if !has_samples {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            copy::NO_SAMPLES,
            theme.typography.body_font(theme.typography.xs),
            c.text_faint,
        );
        return;
    }

    let inner = rect.shrink2(vec2(6.0, 8.0));
    // The x axis is the last 60 seconds of wall time, ending at the newest sample.
    let end = values.iter().map(|(at, _)| *at).max().unwrap_or(0);
    let window = CONNECTION_HISTORY_WINDOW_SECS as f32;
    let mut segment: Vec<Pos2> = Vec::with_capacity(values.len());
    for (at, val) in &values {
        if let Some(v) = val {
            let age = (end.saturating_sub(*at) as f32).clamp(0.0, window);
            let x = inner.right() - (age / window) * inner.width();
            let norm = (*v / scale).clamp(0.0, 1.0) as f32;
            let y = inner.bottom() - norm * inner.height();
            segment.push(pos2(x, y));
        } else if segment.len() >= 2 {
            painter.add(egui::Shape::line(
                std::mem::take(&mut segment),
                Stroke::new(1.5, color),
            ));
        } else if let Some(pt) = segment.pop() {
            painter.circle_filled(pt, 2.5, color);
        }
    }
    if segment.len() >= 2 {
        painter.add(egui::Shape::line(segment, Stroke::new(1.5, color)));
    } else if let Some(&pt) = segment.first() {
        painter.circle_filled(pt, 2.5, color);
    }

    let label = format!("max {max_val:.1} {unit}");
    painter.text(
        Rect::from_min_max(rect.min, rect.max).right_top() + vec2(-6.0, 4.0),
        egui::Align2::RIGHT_TOP,
        label,
        theme.typography.mono_font(10.0),
        c.text_faint,
    );
}
