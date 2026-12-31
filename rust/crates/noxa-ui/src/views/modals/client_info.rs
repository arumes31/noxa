//! Member Connection Info & Voice Statistics modal (`#152`, mirrors
//! `client/frontend/src/clientinfo.js:467`).

use egui::{CornerRadius, Ui, vec2};

use crate::model::{
    ClientInfoDialogState, DialogState, UiAction, UiState, format_bitrate, format_bytes,
    format_duration, format_transport, sanitize_display_text,
};
use crate::theme::{Theme, parse_hex_color};
use crate::widgets::{ButtonVariant, Icon, button, icon_button_sized, modal_frame};

mod copy {
    pub const TITLE: &str = "Connection info";
    pub const LOADING: &str = "Loading connection details…";
    pub const CLIENT_NAME: &str = "Client name";
    pub const VERSION: &str = "Version";
    pub const UNIQUE_ID: &str = "Unique ID";
    pub const COPY_UID_TOOLTIP: &str = "Copy user ID";
    pub const CONNECTION_TIME: &str = "Connection time";
    pub const IDLE_TIME: &str = "Idle time";
    pub const PING: &str = "Ping";
    pub const CLIENT_ADDRESS: &str = "Client address";
    pub const ADDRESS_HIDDEN: &str = "Hidden (requires remote address permission)";
    pub const TRANSPORT: &str = "Transport";
    pub const TRANSFER_IN: &str = "Transfer in";
    pub const TRANSFER_OUT: &str = "Transfer out";
    pub const ROLES: &str = "Roles";
    pub const LOCAL_NOTE: &str = "Local note";
    pub const LOCAL_NOTE_HINT: &str = "Only you see this";
    pub const SAVE_NOTE: &str = "Save";
    pub const VOICE_SENT: &str = "Voice (sent from here)";
    pub const VOICE_RECEIVED: &str = "Voice (received here)";
    pub const PACKET_LOSS: &str = "Packet loss";
    pub const JITTER: &str = "Jitter";
    pub const JITTER_BUFFER: &str = "Jitter buffer";
    pub const CONCEALMENT: &str = "Concealment";
    pub const PACKETS: &str = "Packets";
    pub const BITRATE: &str = "Bitrate";
    pub const AUDIO_LEVEL: &str = "Audio level";
    pub const UNKNOWN: &str = "Unknown";
    pub const DASH: &str = "—";
    pub const NOT_AVAILABLE: &str = "Not available";
    pub const FOOTER_HINT: &str = "Updates every 2 seconds while visible";
    pub const CLOSE: &str = "Close";
}

pub(super) fn render_client_info_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let mut should_close = false;
    let header_title = {
        let nick = sanitize_display_text(&state.client_info.nickname);
        if nick.is_empty() {
            copy::TITLE.to_owned()
        } else {
            format!("{} — {nick}", copy::TITLE)
        }
    };

    let closed = modal_frame(
        ctx,
        theme,
        "client-info-modal",
        &header_title,
        vec2(520.0, 640.0),
        |ui| {
            let c = &theme.colors;
            let body_h = (ui.available_height() - 44.0).max(200.0);
            egui::ScrollArea::vertical()
                .id_salt("client-info-scroll")
                .max_height(body_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let info = &mut state.client_info;
                    if info.loading && info.client_version.is_empty() && info.error.is_none() {
                        ui.label(
                            egui::RichText::new(copy::LOADING)
                                .size(theme.typography.sm)
                                .color(c.text_dim),
                        );
                        ui.add_space(6.0);
                    }

                    render_connection_grid(ui, theme, info, actions);
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(10.0);
                    render_voice_stats_grid(ui, theme, info);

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

fn render_connection_grid(
    ui: &mut Ui,
    theme: &Theme,
    info: &mut ClientInfoDialogState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let nick = sanitize_display_text(&info.nickname);
    let uid = sanitize_display_text(&info.unique_id);
    let version = if info.client_version.is_empty() {
        copy::UNKNOWN.to_owned()
    } else {
        sanitize_display_text(&info.client_version)
    };
    let conn_time = info
        .connected_duration_secs()
        .map_or_else(|| copy::UNKNOWN.to_owned(), |s| format_duration(Some(s)));
    let idle_time = info.idle_seconds.filter(|&v| v >= 0).map_or_else(
        || copy::UNKNOWN.to_owned(),
        |s| format_duration(Some(s as u64)),
    );
    let ping = info
        .ping_ms
        .filter(|&v| v >= 0)
        .map_or_else(|| copy::UNKNOWN.to_owned(), |ms| format!("{ms} ms"));
    let (addr_text, addr_muted) = match info.formatted_address() {
        Some(addr) => (sanitize_display_text(&addr), false),
        None if info.loading || info.error.is_some() => (copy::UNKNOWN.to_owned(), true),
        None => (copy::ADDRESS_HIDDEN.to_owned(), true),
    };
    let transport = format_transport(&info.transport);
    let transfer_in = format_bytes(info.bytes_in);
    let transfer_out = format_bytes(info.bytes_out);

    egui::Grid::new("client-info-connection-grid")
        .num_columns(2)
        .spacing(vec2(16.0, 6.0))
        .min_col_width(130.0)
        .show(ui, |ui| {
            kv_row(
                ui,
                theme,
                copy::CLIENT_NAME,
                if nick.is_empty() { copy::DASH } else { &nick },
                false,
                false,
            );
            kv_row(ui, theme, copy::VERSION, &version, true, false);

            ui.label(
                egui::RichText::new(copy::UNIQUE_ID)
                    .size(theme.typography.sm)
                    .color(c.text_dim),
            );
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(if uid.is_empty() { copy::DASH } else { &uid })
                        .font(theme.typography.mono_font(theme.typography.xs))
                        .color(c.text),
                );
                if !info.unique_id.is_empty()
                    && icon_button_sized(
                        ui,
                        theme,
                        Icon::Copy,
                        copy::COPY_UID_TOOLTIP,
                        vec2(22.0, 22.0),
                        false,
                        false,
                    )
                    .clicked()
                {
                    ui.ctx().copy_text(info.unique_id.clone());
                    actions.push(UiAction::CopyText(info.unique_id.clone()));
                }
            });
            ui.end_row();

            kv_row(ui, theme, copy::CONNECTION_TIME, &conn_time, true, false);
            kv_row(ui, theme, copy::IDLE_TIME, &idle_time, true, false);
            kv_row(ui, theme, copy::PING, &ping, true, false);
            kv_row(
                ui,
                theme,
                copy::CLIENT_ADDRESS,
                &addr_text,
                !addr_muted,
                addr_muted,
            );
            kv_row(ui, theme, copy::TRANSPORT, transport, false, false);
            kv_row(ui, theme, copy::TRANSFER_IN, &transfer_in, true, false);
            kv_row(ui, theme, copy::TRANSFER_OUT, &transfer_out, true, false);

            if !info.role_name.is_empty() {
                ui.label(
                    egui::RichText::new(copy::ROLES)
                        .size(theme.typography.sm)
                        .color(c.text_dim),
                );
                let role_col = parse_hex_color(&info.role_color_hex).unwrap_or(c.accent);
                egui::Frame::NONE
                    .fill(role_col.gamma_multiply(0.18))
                    .stroke(egui::Stroke::new(1.0, role_col.gamma_multiply(0.45)))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(sanitize_display_text(&info.role_name))
                                .size(theme.typography.xs)
                                .color(role_col),
                        );
                    });
                ui.end_row();
            }

            if !info.unique_id.is_empty() {
                ui.label(
                    egui::RichText::new(copy::LOCAL_NOTE)
                        .size(theme.typography.sm)
                        .color(c.text_dim),
                );
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut info.local_note)
                            .id(egui::Id::unique((
                                "client-info-local-note",
                                info.unique_id.as_str(),
                            )))
                            .hint_text(copy::LOCAL_NOTE_HINT)
                            .desired_width(220.0),
                    );
                    resp.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::TextInput, true, copy::LOCAL_NOTE)
                    });
                    let dirty = info.local_note.trim() != info.saved_note.trim();
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (enter && dirty)
                        || (dirty
                            && button(ui, theme, copy::SAVE_NOTE, ButtonVariant::Secondary)
                                .clicked())
                    {
                        let trimmed = info.local_note.trim().to_owned();
                        actions.push(UiAction::SaveUserNote {
                            unique_id: info.unique_id.clone(),
                            note: trimmed,
                        });
                    }
                });
                ui.end_row();
            }
        });
}

fn render_voice_stats_grid(ui: &mut Ui, theme: &Theme, info: &ClientInfoDialogState) {
    let c = &theme.colors;
    let vs = &info.voice_stats;
    ui.label(
        egui::RichText::new(if vs.is_self {
            copy::VOICE_SENT
        } else {
            copy::VOICE_RECEIVED
        })
        .font(theme.typography.semibold_font(theme.typography.sm))
        .color(c.text),
    );
    ui.add_space(6.0);

    let loss = if let Some(pct) = vs.loss_percent.filter(|v| v.is_finite() && *v >= 0.0) {
        format!("{pct:.1} %")
    } else if let Some(note) = vs.status_note.as_deref().filter(|s| !s.is_empty()) {
        sanitize_display_text(note)
    } else {
        copy::NOT_AVAILABLE.to_owned()
    };
    let jitter = vs
        .jitter_ms
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map_or_else(|| copy::NOT_AVAILABLE.to_owned(), |v| format!("{v:.1} ms"));
    let jbd = match (
        vs.jitter_buffer_ms.filter(|v| v.is_finite() && *v >= 0.0),
        vs.jitter_buffer_target_ms
            .filter(|v| v.is_finite() && *v >= 0.0),
    ) {
        (Some(avg), Some(target)) => format!("{avg:.0} ms avg (target {target:.0} ms)"),
        (Some(avg), None) => format!("{avg:.0} ms avg"),
        _ => copy::NOT_AVAILABLE.to_owned(),
    };
    let concealment = match (
        vs.concealment_percent
            .filter(|v| v.is_finite() && *v >= 0.0),
        vs.concealment_events,
    ) {
        (Some(pct), Some(events)) => format!("{pct:.2} % ({events} events)"),
        (Some(pct), None) => format!("{pct:.2} %"),
        _ => copy::NOT_AVAILABLE.to_owned(),
    };
    let packets = if vs.is_self {
        match (vs.packets_sent, vs.packets_lost) {
            (Some(sent), Some(lost)) => format!("{sent} sent, {lost} lost"),
            (Some(sent), None) => format!("{sent} sent"),
            _ => copy::NOT_AVAILABLE.to_owned(),
        }
    } else {
        match (vs.packets_received, vs.packets_lost) {
            (Some(recv), Some(lost)) => format!("{recv} recv, {lost} lost"),
            (Some(recv), None) => format!("{recv} recv"),
            _ => copy::NOT_AVAILABLE.to_owned(),
        }
    };
    let bitrate = vs.bitrate_bps.map_or_else(
        || copy::NOT_AVAILABLE.to_owned(),
        |b| format_bitrate(Some(b)),
    );
    let level = vs
        .audio_level_pct
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map_or_else(|| copy::NOT_AVAILABLE.to_owned(), |v| format!("{v:.0} %"));

    egui::Grid::new("client-info-voice-grid")
        .num_columns(2)
        .spacing(vec2(16.0, 6.0))
        .min_col_width(130.0)
        .show(ui, |ui| {
            kv_row(
                ui,
                theme,
                copy::PACKET_LOSS,
                &loss,
                vs.loss_percent.is_some(),
                vs.loss_percent.is_none() && vs.status_note.is_some(),
            );
            kv_row(ui, theme, copy::JITTER, &jitter, true, false);
            kv_row(ui, theme, copy::JITTER_BUFFER, &jbd, true, false);
            kv_row(ui, theme, copy::CONCEALMENT, &concealment, true, false);
            kv_row(ui, theme, copy::PACKETS, &packets, true, false);
            kv_row(ui, theme, copy::BITRATE, &bitrate, true, false);
            kv_row(ui, theme, copy::AUDIO_LEVEL, &level, true, false);
        });
}

fn kv_row(ui: &mut Ui, theme: &Theme, label: &str, value: &str, mono: bool, muted: bool) {
    let c = &theme.colors;
    ui.label(
        egui::RichText::new(label)
            .size(theme.typography.sm)
            .color(c.text_dim),
    );
    let color = if muted { c.text_faint } else { c.text };
    let rt = if mono {
        egui::RichText::new(value)
            .font(theme.typography.mono_font(theme.typography.sm))
            .color(color)
    } else {
        egui::RichText::new(value)
            .size(theme.typography.sm)
            .color(color)
    };
    ui.label(rt);
    ui.end_row();
}
