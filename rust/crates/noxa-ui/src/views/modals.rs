//! Modal overlays: Settings (all 10 tabs), Admin/Roles/Moderation/Audit/Webhooks/Invites,
//! Unified Search, Quick Switcher, Updater progress/restart, Confirmation, and About.

use egui::{CornerRadius, ScrollArea, Ui, vec2};

use crate::animations::AnimationClock;
use crate::audio_catalog::{SOUND_CATALOG, SoundCategory, SpeechLocale, sound_cues_in_category};
use crate::model::{AdminTab, DialogState, SettingsTab, UiAction, UiState, UpdaterPhase};
use crate::theme::{Theme, ThemeId};
use crate::widgets::{
    BadgeTone, ButtonVariant, badge_pill, button, button_enabled, confirm_dialog, dropdown,
    modal_frame, search_input, text_input, toggle_switch,
};

/// Render whichever modal dialog is currently active in `state.dialog`.
pub fn render(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    match state.dialog.clone() {
        DialogState::None => {}
        DialogState::Settings => render_settings_modal(ctx, theme, state, actions),
        DialogState::Admin => render_admin_modal(ctx, theme, state, actions),
        DialogState::UnifiedSearch => render_unified_search_modal(ctx, theme, state, actions),
        DialogState::QuickSwitcher { query } => {
            render_quick_switcher_modal(ctx, theme, state, query, actions);
        }
        DialogState::Updater => render_updater_modal(ctx, theme, state, actions, anim),
        DialogState::Confirm(cfg) => {
            if let Some(confirmed) = confirm_dialog(
                ctx,
                theme,
                &cfg.id,
                &cfg.title,
                &cfg.body,
                &cfg.confirm_label,
                cfg.danger,
            ) {
                state.dialog = DialogState::None;
                actions.push(UiAction::ConfirmDialogResult {
                    id: cfg.id,
                    confirmed,
                });
            }
        }
        DialogState::About => render_about_modal(ctx, theme, state, actions),
    }
}

fn render_settings_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let closed = modal_frame(
        ctx,
        theme,
        "settings-modal",
        "Settings",
        vec2(960.0, 680.0),
        |ui| {
            ui.horizontal_top(|ui| {
                // Left category rail
                ui.vertical(|ui| {
                    ui.set_width(216.0);
                    search_input(
                        ui,
                        theme,
                        "settings-search",
                        &mut state.settings_draft.search_query,
                        "Filter settings...",
                        "Filter settings",
                    );
                    ui.add_space(8.0);
                    let q = state
                        .settings_draft
                        .search_query
                        .trim()
                        .to_ascii_lowercase();
                    ScrollArea::vertical()
                        .id_salt("settings-rail-scroll")
                        .max_height(520.0)
                        .show(ui, |ui| {
                            for &tab in SettingsTab::ALL {
                                if !q.is_empty()
                                    && !tab.label().to_ascii_lowercase().contains(&q)
                                    && !tab.description().to_ascii_lowercase().contains(&q)
                                {
                                    continue;
                                }
                                let active = state.settings_draft.active_tab == tab;
                                if button(
                                    ui,
                                    theme,
                                    tab.label(),
                                    if active {
                                        ButtonVariant::Primary
                                    } else {
                                        ButtonVariant::Ghost
                                    },
                                )
                                .clicked()
                                {
                                    state.settings_draft.active_tab = tab;
                                }
                            }
                        });
                });

                ui.separator();

                // Right settings content pane
                ui.vertical(|ui| {
                    let active_tab = state.settings_draft.active_tab;
                    ui.label(
                        egui::RichText::new(active_tab.label())
                            .size(theme.typography.lg)
                            .strong()
                            .color(c.text),
                    );
                    ui.label(
                        egui::RichText::new(active_tab.description())
                            .size(theme.typography.sm)
                            .color(c.text_faint),
                    );
                    ui.add_space(10.0);

                    ScrollArea::vertical()
                        .id_salt("settings-body-scroll")
                        .max_height(460.0)
                        .show(ui, |ui| {
                            render_settings_tab_body(ui, theme, state, active_tab, actions);
                        });

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(8.0);

                    // Footer: Reset, Status, Cancel, Save
                    ui.horizontal(|ui| {
                        if button(ui, theme, "Reset Defaults", ButtonVariant::Ghost).clicked() {
                            state.settings_draft.settings = noxa_client::Settings::default();
                            state.settings_draft.dirty = true;
                            actions.push(UiAction::ResetSettingsDefaults);
                        }
                        if let Some(status) = &state.settings_draft.save_status {
                            ui.label(
                                egui::RichText::new(status)
                                    .size(theme.typography.xs)
                                    .color(c.text_faint),
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if button(ui, theme, "Save Settings", ButtonVariant::Primary).clicked()
                            {
                                state.settings_draft.dirty = false;
                                actions.push(UiAction::SaveSettings(Box::new(
                                    state.settings_draft.settings.clone(),
                                )));
                                state.dialog = DialogState::None;
                            }
                            if button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked() {
                                state.dialog = DialogState::None;
                                actions.push(UiAction::CloseDialog);
                            }
                        });
                    });
                });
            });
        },
    );

    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}

fn render_settings_tab_body(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    tab: SettingsTab,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;

    match tab {
        SettingsTab::AccountIdentity => {
            setting_row(
                ui,
                theme,
                "Display name",
                "Shown alongside your nickname.",
                |ui| {
                    if text_input(
                        ui,
                        theme,
                        "set-display-name",
                        &mut s.display_name,
                        "Optional display name",
                        false,
                        "Display name",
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
                "Active identity UID",
                "Ed25519 fingerprint for this profile.",
                |ui| {
                    ui.label(
                        egui::RichText::new(if draft.identity_uid.is_empty() {
                            "Local identity not loaded"
                        } else {
                            &draft.identity_uid
                        })
                        .font(theme.typography.mono_font(theme.typography.xs))
                        .color(c.accent),
                    );
                },
            );
            setting_row(
                ui,
                theme,
                "Auto-away (minutes)",
                "0 disables automatic away status.",
                |ui| {
                    if ui
                        .add(egui::Slider::new(&mut s.auto_away_minutes, 0..=120))
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Export identity backup",
                "Save an encrypted backup of your local identity.",
                |ui| {
                    if button(ui, theme, "Export Identity", ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::ExportIdentity);
                    }
                },
            );
        }
        SettingsTab::DevicesE2eeTrust => {
            setting_row(
                ui,
                theme,
                "Allow plaintext fallback",
                "Disabled by default; keep off for strict TLS/E2EE enforcement.",
                |ui| {
                    if toggle_switch(
                        ui,
                        theme,
                        &mut s.allow_plaintext,
                        "Allow plaintext fallback",
                    )
                    .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(format!("Linked Devices ({})", draft.linked_devices.len()))
                    .strong()
                    .color(c.text),
            );
            let mut revoke_id = None;
            for dev in &draft.linked_devices {
                ui.horizontal(|ui| {
                    ui.label(&dev.label);
                    if dev.is_current {
                        badge_pill(ui, theme, "This device", BadgeTone::Accent);
                    }
                    if dev.verified {
                        badge_pill(ui, theme, "Verified", BadgeTone::Success);
                    }
                    ui.label(
                        egui::RichText::new(&dev.fingerprint)
                            .font(theme.typography.mono_font(theme.typography.xs))
                            .color(c.text_faint),
                    );
                    if !dev.is_current
                        && button(ui, theme, "Revoke", ButtonVariant::Danger).clicked()
                    {
                        revoke_id = Some(dev.device_id.clone());
                    }
                });
            }
            if let Some(id) = revoke_id {
                actions.push(UiAction::RevokeDevice(id));
            }
        }
        SettingsTab::AudioVoice => {
            setting_row(
                ui,
                theme,
                "Output volume",
                "Master playback level (%).",
                |ui| {
                    if ui.add(egui::Slider::new(&mut s.volume, 0..=200)).changed() {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Voice activation threshold",
                "Lower values trigger more easily.",
                |ui| {
                    if ui
                        .add(egui::Slider::new(&mut s.vad_threshold, 0.0..=1.0))
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Echo cancellation",
                "Suppress loudspeaker bleed into mic.",
                |ui| {
                    if toggle_switch(ui, theme, &mut s.echo_cancellation, "Echo cancellation")
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Noise suppression",
                "Filter steady background noise.",
                |ui| {
                    if toggle_switch(ui, theme, &mut s.noise_suppression, "Noise suppression")
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Voice limiter",
                "Prevent clipping on loud peaks.",
                |ui| {
                    if toggle_switch(ui, theme, &mut s.voice_limiter, "Voice limiter").changed() {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Gain normalization",
                "Balance quiet and loud speakers.",
                |ui| {
                    if toggle_switch(ui, theme, &mut s.gain_normalize, "Gain normalization")
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Positional audio",
                "Spatialize speakers in supported rooms.",
                |ui| {
                    if toggle_switch(ui, theme, &mut s.positional_audio, "Positional audio")
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
        }
        SettingsTab::VideoCapture => {
            setting_row(
                ui,
                theme,
                "Camera FPS",
                "Target capture frame rate.",
                |ui| {
                    if ui
                        .add(egui::Slider::new(&mut s.camera_fps, 15..=60))
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Mirror local camera preview",
                "Flip self-preview horizontally.",
                |ui| {
                    if toggle_switch(
                        ui,
                        theme,
                        &mut s.camera_mirror_preview,
                        "Mirror camera preview",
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
                "Background blur strength",
                "Virtual camera blur intensity.",
                |ui| {
                    if ui
                        .add(egui::Slider::new(&mut s.camera_blur_strength, 0..=100))
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Low-bandwidth mode",
                "Reduce video bitrate on constrained links.",
                |ui| {
                    if toggle_switch(ui, theme, &mut s.low_bandwidth, "Low bandwidth mode")
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
        }
        SettingsTab::HotkeysPtt => {
            setting_row(
                ui,
                theme,
                "Push-to-Talk key",
                "Hold to transmit while in PTT mode.",
                |ui| {
                    if text_input(
                        ui,
                        theme,
                        "hk-ptt",
                        &mut s.hotkey_ptt,
                        "e.g. Ctrl+Space",
                        false,
                        "PTT hotkey",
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
                "PTT release delay (ms)",
                "Tail hold after releasing PTT.",
                |ui| {
                    if ui
                        .add(egui::Slider::new(&mut s.ptt_release_delay_ms, 0..=1000))
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Mute toggle hotkey",
                "Toggle microphone mute globally.",
                |ui| {
                    if text_input(
                        ui,
                        theme,
                        "hk-mute",
                        &mut s.hotkey_mute,
                        "Unbound",
                        false,
                        "Mute hotkey",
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
                "Deafen toggle hotkey",
                "Toggle speaker + mic mute.",
                |ui| {
                    if text_input(
                        ui,
                        theme,
                        "hk-deafen",
                        &mut s.hotkey_deafen,
                        "Unbound",
                        false,
                        "Deafen hotkey",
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
                "Compact mode hotkey",
                "Toggle compact window mode.",
                |ui| {
                    if text_input(
                        ui,
                        theme,
                        "hk-compact",
                        &mut s.hotkey_compact,
                        "Unbound",
                        false,
                        "Compact hotkey",
                    )
                    .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
        }
        SettingsTab::AppearanceThemes => {
            setting_row(
                ui,
                theme,
                "Theme",
                "Choose a built-in noXa color palette.",
                |ui| {
                    let mut current = ThemeId::from_setting(&s.theme);
                    if dropdown(
                        ui,
                        theme,
                        "set-theme",
                        &mut current,
                        ThemeId::ALL,
                        ThemeId::display_name,
                    ) {
                        s.theme = current.as_str().to_owned();
                        draft.dirty = true;
                        actions.push(UiAction::ApplyTheme(current));
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Custom accent (#RRGGBB)",
                "Leave empty to use the theme accent.",
                |ui| {
                    if text_input(
                        ui,
                        theme,
                        "set-accent",
                        &mut s.accent_color,
                        "#34d9ef",
                        false,
                        "Custom accent color hex",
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
                "UI font size (px)",
                "Base scale for the entire interface.",
                |ui| {
                    if ui
                        .add(egui::Slider::new(&mut s.ui_font_size, 11..=20))
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Reduce motion",
                "Disable continuous speaking halo and slide animations.",
                |ui| {
                    if toggle_switch(ui, theme, &mut s.reduce_motion, "Reduce motion").changed() {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Compact mode",
                "Streamline chrome for narrow windows.",
                |ui| {
                    if toggle_switch(ui, theme, &mut s.compact_mode, "Compact mode").changed() {
                        draft.dirty = true;
                    }
                },
            );
        }
        SettingsTab::NotificationsSounds => {
            setting_row(
                ui,
                theme,
                "Sound effects",
                "Play tactile audio cues for events.",
                |ui| {
                    if toggle_switch(ui, theme, &mut s.effects_enabled, "Enable sound effects")
                        .changed()
                    {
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
                    if ui
                        .add(egui::Slider::new(&mut s.sound_volume, 0..=100))
                        .changed()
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
                "Speech language",
                "English or German static voice prompts.",
                |ui| {
                    if dropdown(
                        ui,
                        theme,
                        "set-speech-locale",
                        &mut draft.speech_locale,
                        SpeechLocale::ALL,
                        SpeechLocale::display_name,
                    ) {
                        s.speech_language = draft.speech_locale.code().to_owned();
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
                    egui::RichText::new(format!("• {} ({count} cues)", cat.label()))
                        .size(theme.typography.xs)
                        .color(c.text_dim),
                );
            }
        }
        SettingsTab::GamingOverlay => {
            setting_row(
                ui,
                theme,
                "Enable gaming overlay",
                "Show active voice roster over fullscreen games.",
                |ui| {
                    if toggle_switch(ui, theme, &mut s.gaming_overlay, "Enable gaming overlay")
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Animate overlay speakers",
                "Respects reduced motion.",
                |ui| {
                    if toggle_switch(
                        ui,
                        theme,
                        &mut s.gaming_overlay_animate,
                        "Animate overlay speakers",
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
                "Overlay scale (%)",
                "Resize the HUD roster.",
                |ui| {
                    if ui
                        .add(egui::Slider::new(&mut s.gaming_overlay_scale, 50..=200))
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Overlay opacity (%)",
                "Transparency of HUD cards.",
                |ui| {
                    if ui
                        .add(egui::Slider::new(&mut s.gaming_overlay_opacity, 20..=100))
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Only show speaking members",
                "Hide silent peers from the overlay.",
                |ui| {
                    if toggle_switch(
                        ui,
                        theme,
                        &mut s.gaming_overlay_only_speaking,
                        "Only show speaking members",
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
                "Avoid HUD safe zones",
                "Keep away from minimap and ammo corners.",
                |ui| {
                    if toggle_switch(
                        ui,
                        theme,
                        &mut s.gaming_overlay_avoid_zones,
                        "Avoid game UI zones",
                    )
                    .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
        }
        SettingsTab::NetworkDiagnostics => {
            setting_row(
                ui,
                theme,
                "Reconnect automatically",
                "Resume session after transient drops.",
                |ui| {
                    if toggle_switch(ui, theme, &mut s.reconnect_on_loss, "Reconnect on loss")
                        .changed()
                    {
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
                "Measure RTT, jitter, and packet loss against the active server.",
                |ui| {
                    if button(ui, theme, "Run Benchmark", ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::RunConnectionBenchmark);
                    }
                },
            );
            if let Some(srv) = state.servers.get(state.active_server_idx)
                && let Some(call) = &srv.active_call
            {
                let d = &call.diagnostics;
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(format!(
                        "Live Voice: RTT {} ms · Jitter {:.1} ms · Loss {:.2}% · {} ({} kbps) · E2EE epoch {}",
                        d.rtt_ms, d.jitter_ms, d.packet_loss_pct, d.codec, d.bitrate_kbps, d.e2ee_epoch
                    ))
                    .font(theme.typography.mono_font(theme.typography.xs))
                    .color(c.text_dim),
                );
            }
        }
        SettingsTab::Updates => {
            setting_row(
                ui,
                theme,
                "Automatically check for updates",
                "Verify signed Ed25519 manifests.",
                |ui| {
                    if toggle_switch(ui, theme, &mut s.updates_auto_check, "Auto check updates")
                        .changed()
                    {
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
                "Check interval (hours)",
                "Periodic update polling cadence.",
                |ui| {
                    if ui
                        .add(egui::Slider::new(
                            &mut s.updates_check_interval_hours,
                            1..=168,
                        ))
                        .changed()
                    {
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
    }
}

fn setting_row(ui: &mut Ui, theme: &Theme, title: &str, help: &str, control: impl FnOnce(&mut Ui)) {
    let c = &theme.colors;
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_max_width(340.0);
            ui.label(
                egui::RichText::new(title)
                    .size(theme.typography.body)
                    .strong()
                    .color(c.text),
            );
            ui.label(
                egui::RichText::new(help)
                    .size(theme.typography.xs)
                    .color(c.text_faint),
            );
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), control);
    });
    ui.separator();
}

fn render_admin_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let closed = modal_frame(
        ctx,
        theme,
        "admin-modal",
        "Server Administration",
        vec2(860.0, 620.0),
        |ui| {
            ui.horizontal(|ui| {
                for &tab in AdminTab::ALL {
                    let active = state.admin_panel.active_tab == tab;
                    if button(
                        ui,
                        theme,
                        tab.label(),
                        if active {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Ghost
                        },
                    )
                    .clicked()
                    {
                        state.admin_panel.active_tab = tab;
                    }
                }
            });
            ui.separator();

            ScrollArea::vertical()
                .id_salt("admin-body-scroll")
                .max_height(460.0)
                .show(ui, |ui| match state.admin_panel.active_tab {
                    AdminTab::Roles => {
                        let mut save_role = None;
                        for role in &mut state.admin_panel.roles {
                            egui::Frame::NONE
                                .fill(c.bg_panel)
                                .stroke(c.border_stroke())
                                .corner_radius(CornerRadius::same(theme.radius.md))
                                .inner_margin(egui::Margin::same(10))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(&role.name).strong().color(c.text),
                                        );
                                        badge_pill(
                                            ui,
                                            theme,
                                            &format!("{} members", role.member_count),
                                            BadgeTone::Neutral,
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if button(
                                                    ui,
                                                    theme,
                                                    "Save Role",
                                                    ButtonVariant::Primary,
                                                )
                                                .clicked()
                                                {
                                                    save_role = Some((
                                                        role.id.clone(),
                                                        role.capabilities.clone(),
                                                    ));
                                                }
                                            },
                                        );
                                    });
                                    for (cap, granted) in &mut role.capabilities {
                                        ui.horizontal(|ui| {
                                            toggle_switch(ui, theme, granted, cap);
                                            ui.label(cap.as_str());
                                        });
                                    }
                                });
                            ui.add_space(6.0);
                        }
                        if let Some((role_id, capabilities)) = save_role {
                            actions.push(UiAction::SaveRolePermissions {
                                role_id,
                                capabilities,
                            });
                        }
                    }
                    AdminTab::Moderation => {
                        let mut revoke_ban = None;
                        if state.admin_panel.bans.is_empty() {
                            ui.label(egui::RichText::new("No active bans.").color(c.text_faint));
                        }
                        for ban in &state.admin_panel.bans {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(&ban.target_name).strong());
                                ui.label(&ban.reason);
                                ui.label(
                                    egui::RichText::new(&ban.expires_at)
                                        .size(theme.typography.xs)
                                        .color(c.text_faint),
                                );
                                if button(ui, theme, "Unban", ButtonVariant::Danger).clicked() {
                                    revoke_ban = Some(ban.id.clone());
                                }
                            });
                            ui.separator();
                        }
                        if let Some(id) = revoke_ban {
                            actions.push(UiAction::RevokeBan(id));
                        }
                    }
                    AdminTab::AuditLog => {
                        for entry in &state.admin_panel.audit_entries {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(&entry.timestamp)
                                        .font(theme.typography.mono_font(theme.typography.xs))
                                        .color(c.text_faint),
                                );
                                ui.label(egui::RichText::new(&entry.actor).strong());
                                badge_pill(ui, theme, &entry.action, BadgeTone::Accent);
                                ui.label(&entry.detail);
                            });
                            ui.separator();
                        }
                    }
                    AdminTab::Webhooks => {
                        ui.horizontal(|ui| {
                            text_input(
                                ui,
                                theme,
                                "new-webhook-name",
                                &mut state.admin_panel.new_webhook_name,
                                "New webhook name",
                                false,
                                "New webhook name",
                            );
                            if button_enabled(
                                ui,
                                theme,
                                "Create Webhook",
                                ButtonVariant::Primary,
                                !state.admin_panel.new_webhook_name.trim().is_empty(),
                            )
                            .clicked()
                            {
                                let name = std::mem::take(&mut state.admin_panel.new_webhook_name);
                                actions.push(UiAction::CreateWebhook { name });
                            }
                        });
                        ui.add_space(8.0);
                        for hook in &state.admin_panel.webhooks {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(&hook.name).strong());
                                ui.label(format!("#{}", hook.channel_name));
                                badge_pill(
                                    ui,
                                    theme,
                                    if hook.enabled { "Enabled" } else { "Disabled" },
                                    if hook.enabled {
                                        BadgeTone::Success
                                    } else {
                                        BadgeTone::Neutral
                                    },
                                );
                            });
                        }
                    }
                    AdminTab::ChannelInvites => {
                        ui.label(
                            egui::RichText::new("Channel Invite Link")
                                .strong()
                                .color(c.text),
                        );
                        ui.add_space(4.0);
                        let mut readonly_url = state.admin_panel.invite_url.clone();
                        text_input(
                            ui,
                            theme,
                            "invite-url",
                            &mut readonly_url,
                            "No active invite link",
                            false,
                            "Channel invite URL",
                        );
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if button(ui, theme, "Regenerate Invite", ButtonVariant::Primary)
                                .clicked()
                            {
                                actions.push(UiAction::RegenerateChannelInvite {
                                    channel_id: state.admin_panel.invite_channel_id,
                                    access_kind: state.admin_panel.invite_access_kind.clone(),
                                });
                            }
                            if button(ui, theme, "Revoke Invite", ButtonVariant::Danger).clicked() {
                                actions.push(UiAction::RevokeChannelInvite {
                                    channel_id: state.admin_panel.invite_channel_id,
                                });
                            }
                        });
                    }
                });

            if let Some(status) = &state.admin_panel.status_message {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(status)
                        .size(theme.typography.sm)
                        .color(c.accent),
                );
            }
        },
    );

    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}

fn render_unified_search_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let closed = modal_frame(
        ctx,
        theme,
        "unified-search-modal",
        "Unified Search",
        vec2(820.0, 560.0),
        |ui| {
            ui.horizontal(|ui| {
                search_input(
                    ui,
                    theme,
                    "unified-search-query",
                    &mut state.unified_search.query,
                    "Search across channels and direct messages...",
                    "Unified search query",
                );
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Author:");
                ui.set_max_width(220.0);
                text_input(
                    ui,
                    theme,
                    "unified-search-author",
                    &mut state.unified_search.author_filter,
                    "Any author",
                    false,
                    "Author filter",
                );
                toggle_switch(
                    ui,
                    theme,
                    &mut state.unified_search.has_attachment,
                    "Only messages with attachments",
                );
                ui.label("Has attachment");
            });
            ui.separator();

            let q = state.unified_search.query.trim().to_ascii_lowercase();
            let author_q = state
                .unified_search
                .author_filter
                .trim()
                .to_ascii_lowercase();
            let mut jump = None;

            ScrollArea::vertical()
                .id_salt("unified-search-hits")
                .max_height(380.0)
                .show(ui, |ui| {
                    for (idx, hit) in state.unified_search.hits.iter().enumerate() {
                        if state.unified_search.has_attachment && !hit.has_attachment {
                            continue;
                        }
                        if !q.is_empty() && !hit.snippet.to_ascii_lowercase().contains(&q) {
                            continue;
                        }
                        if !author_q.is_empty()
                            && !hit.author_name.to_ascii_lowercase().contains(&author_q)
                        {
                            continue;
                        }
                        egui::Frame::NONE
                            .fill(if state.unified_search.selected_hit == Some(idx) {
                                c.accent_dim
                            } else {
                                c.bg_panel
                            })
                            .stroke(c.border_stroke())
                            .corner_radius(CornerRadius::same(theme.radius.md))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    badge_pill(
                                        ui,
                                        theme,
                                        &format!("#{}", hit.channel_name),
                                        BadgeTone::Neutral,
                                    );
                                    ui.label(egui::RichText::new(&hit.author_name).strong());
                                    ui.label(
                                        egui::RichText::new(&hit.timestamp)
                                            .font(theme.typography.mono_font(theme.typography.xs))
                                            .color(c.text_faint),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if button(ui, theme, "Jump", ButtonVariant::Secondary)
                                                .clicked()
                                            {
                                                jump = Some((hit.channel_id, hit.message_id));
                                            }
                                        },
                                    );
                                });
                                ui.label(&hit.snippet);
                            });
                        ui.add_space(4.0);
                    }
                });

            if let Some((channel_id, message_id)) = jump {
                state.dialog = DialogState::None;
                actions.push(UiAction::JumpToSearchHit {
                    channel_id,
                    message_id,
                });
            }
        },
    );

    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}

fn render_quick_switcher_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    mut query: String,
    actions: &mut Vec<UiAction>,
) {
    let closed = modal_frame(
        ctx,
        theme,
        "quick-switcher-modal",
        "Quick Switcher",
        vec2(520.0, 420.0),
        |ui| {
            search_input(
                ui,
                theme,
                "qs-input",
                &mut query,
                "Jump to a channel, DM, or settings page...",
                "Quick switcher query",
            );
            ui.add_space(8.0);
            let needle = query.trim().to_ascii_lowercase();
            let mut close_now = false;
            ScrollArea::vertical()
                .id_salt("qs-results")
                .max_height(280.0)
                .show(ui, |ui| {
                    if let Some(srv) = state.active_server() {
                        for ch in &srv.channels {
                            if !needle.is_empty() && !ch.name.to_ascii_lowercase().contains(&needle)
                            {
                                continue;
                            }
                            if button(ui, theme, &format!("# {}", ch.name), ButtonVariant::Ghost)
                                .clicked()
                            {
                                actions.push(UiAction::SelectChannel(ch.id));
                                close_now = true;
                            }
                        }
                    }
                    for &tab in SettingsTab::ALL {
                        if !needle.is_empty() && !tab.label().to_ascii_lowercase().contains(&needle)
                        {
                            continue;
                        }
                        if button(
                            ui,
                            theme,
                            &format!("Settings: {}", tab.label()),
                            ButtonVariant::Ghost,
                        )
                        .clicked()
                        {
                            actions.push(UiAction::OpenSettings(tab));
                            close_now = true;
                        }
                    }
                });
            if close_now {
                state.dialog = DialogState::None;
            } else {
                state.dialog = DialogState::QuickSwitcher { query };
            }
        },
    );

    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}

fn render_updater_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    _anim: &AnimationClock,
) {
    let c = &theme.colors;
    let closed = modal_frame(
        ctx,
        theme,
        "updater-modal",
        "noXa Software Update",
        vec2(560.0, 400.0),
        |ui| {
            let upd = &state.updater;
            ui.horizontal(|ui| {
                badge_pill(
                    ui,
                    theme,
                    &format!("Current: {}", upd.current_version),
                    BadgeTone::Neutral,
                );
                ui.label("→");
                badge_pill(
                    ui,
                    theme,
                    &format!("Target: {}", upd.target_version),
                    BadgeTone::Accent,
                );
            });
            ui.add_space(12.0);

            match upd.phase {
                UpdaterPhase::Idle => {
                    ui.label("You are running the latest version of noXa.");
                }
                UpdaterPhase::Checking => {
                    ui.label("Checking signed update manifest...");
                }
                UpdaterPhase::Available => {
                    ui.label(
                        egui::RichText::new(format!(
                            "Version {} is ready to download.",
                            upd.target_version
                        ))
                        .strong()
                        .color(c.text),
                    );
                    if !upd.release_notes.is_empty() {
                        ui.add_space(6.0);
                        ScrollArea::vertical()
                            .id_salt("updater-notes")
                            .max_height(140.0)
                            .show(ui, |ui| {
                                ui.label(&upd.release_notes);
                            });
                    }
                }
                UpdaterPhase::Downloading | UpdaterPhase::Verifying => {
                    ui.label(if upd.phase == UpdaterPhase::Verifying {
                        "Verifying cryptographic signature..."
                    } else {
                        "Downloading signed update package..."
                    });
                    ui.add_space(6.0);
                    ui.add(
                        egui::ProgressBar::new((upd.progress_pct / 100.0).clamp(0.0, 1.0))
                            .show_percentage(),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "{} / {} bytes ({} KB/s)",
                            upd.downloaded_bytes,
                            upd.total_bytes,
                            upd.speed_bps / 1024
                        ))
                        .font(theme.typography.mono_font(theme.typography.xs))
                        .color(c.text_dim),
                    );
                }
                UpdaterPhase::ReadyToRestart => {
                    ui.label(
                        egui::RichText::new("Update verified and staged. Restart to apply.")
                            .strong()
                            .color(c.online),
                    );
                    if let Some(secs) = upd.countdown_secs {
                        ui.label(
                            egui::RichText::new(format!(
                                "Automatic restart in {:.0} seconds...",
                                secs.ceil()
                            ))
                            .color(c.accent),
                        );
                    }
                }
                UpdaterPhase::Error => {
                    if let Some(err) = &upd.error_message {
                        ui.label(egui::RichText::new(err).color(c.danger));
                    }
                }
            }

            ui.add_space(18.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                match upd.phase {
                    UpdaterPhase::Available => {
                        if button(ui, theme, "Download & Install", ButtonVariant::Primary).clicked()
                        {
                            actions.push(UiAction::StartUpdateDownload);
                        }
                    }
                    UpdaterPhase::ReadyToRestart => {
                        if button(ui, theme, "Restart Now", ButtonVariant::Primary).clicked() {
                            actions.push(UiAction::RestartToApplyUpdate);
                        }
                    }
                    UpdaterPhase::Idle | UpdaterPhase::Error => {
                        if button(ui, theme, "Check Again", ButtonVariant::Primary).clicked() {
                            actions.push(UiAction::CheckForUpdates);
                        }
                    }
                    UpdaterPhase::Checking
                    | UpdaterPhase::Downloading
                    | UpdaterPhase::Verifying => {}
                }
                if button(ui, theme, "Later", ButtonVariant::Secondary).clicked() {
                    state.dialog = DialogState::None;
                    actions.push(UiAction::DismissUpdater);
                }
            });
        },
    );

    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}

fn render_about_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let closed = modal_frame(
        ctx,
        theme,
        "about-modal",
        "About noXa",
        vec2(440.0, 260.0),
        |ui| {
            ui.label(
                egui::RichText::new("noXa Native Desktop Client")
                    .size(theme.typography.lg)
                    .strong()
                    .color(theme.colors.accent),
            );
            ui.label(format!("Version: {}", env!("CARGO_PKG_VERSION")));
            ui.label("Native Rust + egui interface (ADR-001, ADR-006).");
            if !state.login.identity_uid_short.is_empty() {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(format!("Identity: {}", state.login.identity_uid_short))
                        .font(theme.typography.mono_font(theme.typography.xs))
                        .color(theme.colors.text_faint),
                );
            }
            ui.add_space(14.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if button(ui, theme, "Close", ButtonVariant::Primary).clicked() {
                    state.dialog = DialogState::None;
                    actions.push(UiAction::CloseDialog);
                }
            });
        },
    );

    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}
