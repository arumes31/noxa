//! Modal overlays: Settings (all 10 tabs), Admin/Roles/Moderation/Audit/Webhooks/Invites,
//! Unified Search, Quick Switcher, Updater progress/restart, Confirmation, and About.

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Rect, ScrollArea, Sense, Stroke, StrokeKind,
    TextEdit, Ui, Vec2, pos2, vec2,
};

use crate::animations::{
    AnimationClock, LogoPacketPart, UPDATE_BLOOM_SECS, cubic_bezier, update_logo_packets_cached,
    update_packet_state,
};
use crate::audio_catalog::{SOUND_CATALOG, SoundCategory, SpeechLocale, sound_cues_in_category};
use crate::model::{
    AdminTab, CenterViewMode, DialogState, SettingsTab, UiAction, UiState, UpdaterPhase,
    safe_clamp_f32, sanitize_display_text, sanitize_multiline_text,
};
use crate::theme::{Theme, ThemeId, blend, rgb};
use crate::widgets::{
    BadgeTone, ButtonVariant, badge_pill, button, button_enabled, confirm_dialog, dropdown,
    modal_frame, modal_frame_custom, paint_noxa_logo_mark, search_input, text_input_with_width,
    toggle_switch,
};

/// Supported discrete camera FPS values matching `noxa-client/src/settings.rs::validate_settings`.
const SUPPORTED_CAMERA_FPS: &[i32] = &[0, 15, 30, 60];

/// Supported discrete update polling intervals matching `noxa-client/src/settings.rs::normalize_settings`.
const SUPPORTED_UPDATE_INTERVALS_HOURS: &[i32] = &[1, 2, 4, 8, 24];

/// Supported UI font choices.
const SUPPORTED_UI_FONTS: &[&str] = &["outfit", "jetbrains"];

fn camera_fps_label(fps: i32) -> &'static str {
    match fps {
        0 => "Auto",
        15 => "15 FPS",
        30 => "30 FPS",
        60 => "60 FPS",
        _ => "30 FPS",
    }
}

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

fn ui_font_label(code: &str) -> &'static str {
    if code.eq_ignore_ascii_case("jetbrains") {
        "JetBrains Mono"
    } else {
        "Outfit"
    }
}

fn device_dropdown(
    ui: &mut Ui,
    id_salt: impl egui::AsIdSalt,
    selected: &mut String,
    devices: &[String],
) -> bool {
    let mut changed = false;
    let display = if selected.is_empty() {
        "System Default".to_owned()
    } else {
        sanitize_display_text(selected)
    };
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(display)
        .width(210.0)
        .show_ui(ui, |ui| {
            let mut choices: Vec<String> = if devices.is_empty() {
                vec!["System Default".to_owned()]
            } else {
                devices.to_vec()
            };
            if !selected.is_empty() && !choices.iter().any(|d| d == selected) {
                choices.push(selected.clone());
            }
            for dev in &choices {
                let is_default = dev == "System Default";
                let is_selected = if is_default {
                    selected.is_empty() || selected == "System Default"
                } else {
                    selected == dev
                };
                if ui
                    .selectable_label(is_selected, sanitize_display_text(dev))
                    .clicked()
                {
                    *selected = if is_default {
                        String::new()
                    } else {
                        dev.clone()
                    };
                    changed = true;
                }
            }
        });
    changed
}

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
    // Capture a pre-edit snapshot if the modal was opened directly via state mutation.
    state.settings_draft.begin_edit();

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
                                    actions.push(UiAction::OpenSettings(tab));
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
                            state.settings_draft.speech_locale = SpeechLocale::from_code(
                                &state.settings_draft.settings.speech_language,
                            );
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
                                state.settings_draft.commit_edit();
                                actions.push(UiAction::SaveSettings(Box::new(
                                    state.settings_draft.settings.clone(),
                                )));
                                state.dialog = DialogState::None;
                            }
                            if button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked() {
                                state.settings_draft.cancel_edit();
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
        state.settings_draft.cancel_edit();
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
                    if text_input_with_width(
                        ui,
                        theme,
                        "set-display-name",
                        &mut s.display_name,
                        "Optional display name",
                        false,
                        "Display name",
                        220.0,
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
                    let uid = if draft.identity_uid.is_empty() {
                        "Local identity not loaded".to_owned()
                    } else {
                        sanitize_display_text(&draft.identity_uid)
                    };
                    ui.label(
                        egui::RichText::new(uid)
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
                "Enter a backup passphrase to save an encrypted identity file.",
                |ui| {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.export_passphrase)
                                .password(true)
                                .desired_width(180.0)
                                .hint_text("Backup passphrase"),
                        );
                        if button(ui, theme, "Export Identity", ButtonVariant::Secondary).clicked()
                        {
                            actions.push(UiAction::ExportIdentity);
                        }
                    });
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
                    ui.label(sanitize_display_text(&dev.label));
                    if dev.is_current {
                        badge_pill(ui, theme, "This device", BadgeTone::Accent);
                    }
                    if dev.verified {
                        badge_pill(ui, theme, "Verified", BadgeTone::Success);
                    }
                    ui.label(
                        egui::RichText::new(sanitize_display_text(&dev.fingerprint))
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
                "Capture device",
                "Microphone used for voice transmission.",
                |ui| {
                    if device_dropdown(
                        ui,
                        "set-capture-device",
                        &mut s.capture_device_id,
                        &draft.capture_devices,
                    ) {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Playback device",
                "Speakers or headphones used for voice playback.",
                |ui| {
                    if device_dropdown(
                        ui,
                        "set-playback-device",
                        &mut s.playback_device_id,
                        &draft.playback_devices,
                    ) {
                        draft.dirty = true;
                    }
                },
            );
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
                "Sensitivity percentage (1-100%; lower triggers more easily).",
                |ui| {
                    if !s.vad_threshold.is_finite() {
                        s.vad_threshold = 50.0;
                    }
                    if ui
                        .add(egui::Slider::new(&mut s.vad_threshold, 1.0..=100.0).suffix("%"))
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
                "Camera device",
                "Video capture device for camera streams.",
                |ui| {
                    if device_dropdown(
                        ui,
                        "set-camera-device",
                        &mut s.camera_device_id,
                        &draft.camera_devices,
                    ) {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Camera FPS",
                "Supported capture frame rates (Auto, 15, 30, or 60 FPS).",
                |ui| {
                    let mut fps = if SUPPORTED_CAMERA_FPS.contains(&s.camera_fps) {
                        s.camera_fps
                    } else {
                        30
                    };
                    if dropdown(
                        ui,
                        theme,
                        "set-camera-fps",
                        &mut fps,
                        SUPPORTED_CAMERA_FPS,
                        camera_fps_label,
                    ) {
                        s.camera_fps = fps;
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
                "Virtual camera blur radius (2-30).",
                |ui| {
                    if ui
                        .add(egui::Slider::new(&mut s.camera_blur_strength, 2..=30))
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
                    if text_input_with_width(
                        ui,
                        theme,
                        "hk-ptt",
                        &mut s.hotkey_ptt,
                        "e.g. Ctrl+Space",
                        false,
                        "PTT hotkey",
                        200.0,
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
                    if text_input_with_width(
                        ui,
                        theme,
                        "hk-mute",
                        &mut s.hotkey_mute,
                        "Unbound",
                        false,
                        "Mute hotkey",
                        200.0,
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
                    if text_input_with_width(
                        ui,
                        theme,
                        "hk-deafen",
                        &mut s.hotkey_deafen,
                        "Unbound",
                        false,
                        "Deafen hotkey",
                        200.0,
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
                    if text_input_with_width(
                        ui,
                        theme,
                        "hk-compact",
                        &mut s.hotkey_compact,
                        "Unbound",
                        false,
                        "Compact hotkey",
                        200.0,
                    )
                    .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
        }
        SettingsTab::AppearanceThemes => {
            // Mirrors `client/frontend/src/settings-ui.js::pageAppearance` and
            // `noxa-client/src/settings.rs::normalize_settings`, where persisted
            // desktop theme is locked to OLED Midnight while accent color & font
            // are user-customizable.
            setting_row(
                ui,
                theme,
                "Theme",
                "Persisted desktop palette (customize highlights with Accent color below).",
                |ui| {
                    badge_pill(ui, theme, "OLED Midnight", BadgeTone::Accent);
                },
            );
            setting_row(
                ui,
                theme,
                "Custom accent (#RRGGBB)",
                "Leave empty to use the default OLED Midnight accent.",
                |ui| {
                    if text_input_with_width(
                        ui,
                        theme,
                        "set-accent",
                        &mut s.accent_color,
                        "#34d9ef",
                        false,
                        "Custom accent color hex",
                        160.0,
                    )
                    .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(ui, theme, "UI font", "Bundled local font family.", |ui| {
                let mut current_font = if s.ui_font.eq_ignore_ascii_case("jetbrains") {
                    "jetbrains"
                } else {
                    "outfit"
                };
                if dropdown(
                    ui,
                    theme,
                    "set-ui-font",
                    &mut current_font,
                    SUPPORTED_UI_FONTS,
                    ui_font_label,
                ) {
                    s.ui_font = current_font.to_owned();
                    draft.dirty = true;
                }
            });
            setting_row(
                ui,
                theme,
                "UI font size (px)",
                "Base scale for the entire interface (10-20 px).",
                |ui| {
                    if ui
                        .add(egui::Slider::new(&mut s.ui_font_size, 10..=20))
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
                    egui::RichText::new(format!("- {} ({count} cues)", cat.label()))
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
                "Resize the HUD roster (75-200%).",
                |ui| {
                    if ui
                        .add(egui::Slider::new(&mut s.gaming_overlay_scale, 75..=200))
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
                "Transparency of HUD cards (20-100%).",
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
                let jitter = safe_clamp_f32(d.jitter_ms, 0.0, 9999.0);
                let loss = safe_clamp_f32(d.packet_loss_pct, 0.0, 100.0);
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(format!(
                        "Live Voice: RTT {} ms · Jitter {jitter:.1} ms · Loss {loss:.2}% · {} ({} kbps) · E2EE epoch {}",
                        d.rtt_ms,
                        sanitize_display_text(&d.codec),
                        d.bitrate_kbps,
                        d.e2ee_epoch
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
                "Check interval",
                "Supported periodic update polling intervals (1, 2, 4, 8, or 24 hours).",
                |ui| {
                    let mut hours = if SUPPORTED_UPDATE_INTERVALS_HOURS
                        .contains(&s.updates_check_interval_hours)
                    {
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

            match state.admin_panel.active_tab {
                AdminTab::AuditLog => {
                    // Virtualized audit log for large server histories.
                    ScrollArea::vertical()
                        .id_salt("admin-audit-scroll")
                        .max_height(460.0)
                        .auto_shrink([false, false])
                        .show_rows(
                            ui,
                            28.0,
                            state.admin_panel.audit_entries.len(),
                            |ui, row_range| {
                                for idx in row_range {
                                    let entry = &state.admin_panel.audit_entries[idx];
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(sanitize_display_text(
                                                &entry.timestamp,
                                            ))
                                            .font(theme.typography.mono_font(theme.typography.xs))
                                            .color(c.text_faint),
                                        );
                                        ui.label(
                                            egui::RichText::new(sanitize_display_text(
                                                &entry.actor,
                                            ))
                                            .strong(),
                                        );
                                        badge_pill(
                                            ui,
                                            theme,
                                            &sanitize_display_text(&entry.action),
                                            BadgeTone::Accent,
                                        );
                                        ui.label(sanitize_display_text(&entry.detail));
                                    });
                                    ui.separator();
                                }
                            },
                        );
                }
                _ => {
                    ScrollArea::vertical()
                        .id_salt("admin-body-scroll")
                        .max_height(460.0)
                        .show(ui, |ui| match state.admin_panel.active_tab {
                            AdminTab::Roles => {
                                let mut save_role = None;
                                for role in &mut state.admin_panel.roles {
                                    let safe_role = sanitize_display_text(&role.name);
                                    egui::Frame::NONE
                                        .fill(c.bg_panel)
                                        .stroke(c.border_stroke())
                                        .corner_radius(CornerRadius::same(theme.radius.md))
                                        .inner_margin(egui::Margin::same(10))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    egui::RichText::new(&safe_role)
                                                        .strong()
                                                        .color(c.text),
                                                );
                                                badge_pill(
                                                    ui,
                                                    theme,
                                                    &format!("{} members", role.member_count),
                                                    BadgeTone::Neutral,
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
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
                                                    ui.label(sanitize_display_text(cap));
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
                                    ui.label(
                                        egui::RichText::new("No active bans.").color(c.text_faint),
                                    );
                                }
                                for ban in &state.admin_panel.bans {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(sanitize_display_text(
                                                &ban.target_name,
                                            ))
                                            .strong(),
                                        );
                                        ui.label(sanitize_display_text(&ban.reason));
                                        ui.label(
                                            egui::RichText::new(sanitize_display_text(
                                                &ban.expires_at,
                                            ))
                                            .size(theme.typography.xs)
                                            .color(c.text_faint),
                                        );
                                        if button(ui, theme, "Unban", ButtonVariant::Danger)
                                            .clicked()
                                        {
                                            revoke_ban = Some(ban.id.clone());
                                        }
                                    });
                                    ui.separator();
                                }
                                if let Some(id) = revoke_ban {
                                    actions.push(UiAction::RevokeBan(id));
                                }
                            }
                            AdminTab::AuditLog => {}
                            AdminTab::Webhooks => {
                                ui.horizontal(|ui| {
                                    let input_w = (ui.available_width() - 154.0).max(160.0);
                                    text_input_with_width(
                                        ui,
                                        theme,
                                        "new-webhook-name",
                                        &mut state.admin_panel.new_webhook_name,
                                        "New webhook name",
                                        false,
                                        "New webhook name",
                                        input_w,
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
                                        let name =
                                            std::mem::take(&mut state.admin_panel.new_webhook_name);
                                        actions.push(UiAction::CreateWebhook { name });
                                    }
                                });
                                ui.add_space(8.0);
                                for hook in &state.admin_panel.webhooks {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(sanitize_display_text(&hook.name))
                                                .strong(),
                                        );
                                        ui.label(format!(
                                            "#{}",
                                            sanitize_display_text(&hook.channel_name)
                                        ));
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
                                // Read-only selectable TextEdit (passing `&mut &str` prevents editing).
                                let clean_url =
                                    sanitize_display_text(&state.admin_panel.invite_url);
                                let mut readonly_slice = clean_url.as_str();
                                ui.add(
                                    TextEdit::singleline(&mut readonly_slice)
                                        .id_salt("invite-url")
                                        .hint_text("No active invite link")
                                        .desired_width(f32::INFINITY)
                                        .font(theme.typography.mono_font(theme.typography.sm))
                                        .text_color(c.text),
                                );
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    if button(
                                        ui,
                                        theme,
                                        "Regenerate Invite",
                                        ButtonVariant::Primary,
                                    )
                                    .clicked()
                                    {
                                        actions.push(UiAction::RegenerateChannelInvite {
                                            channel_id: state.admin_panel.invite_channel_id,
                                            access_kind: state
                                                .admin_panel
                                                .invite_access_kind
                                                .clone(),
                                        });
                                    }
                                    if button(ui, theme, "Revoke Invite", ButtonVariant::Danger)
                                        .clicked()
                                    {
                                        actions.push(UiAction::RevokeChannelInvite {
                                            channel_id: state.admin_panel.invite_channel_id,
                                        });
                                    }
                                });
                            }
                        });
                }
            }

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
    let channel_options: Vec<(i64, String)> = state
        .active_server()
        .map(|srv| {
            srv.channels
                .iter()
                .map(|ch| (ch.id, sanitize_display_text(&ch.name)))
                .collect()
        })
        .unwrap_or_default();

    let closed = modal_frame(
        ctx,
        theme,
        "unified-search-modal",
        "Unified Search",
        vec2(820.0, 560.0),
        |ui| {
            search_input(
                ui,
                theme,
                "unified-search-query",
                &mut state.unified_search.query,
                "Search across channels and direct messages...",
                "Unified search query",
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Author:");
                text_input_with_width(
                    ui,
                    theme,
                    "unified-search-author",
                    &mut state.unified_search.author_filter,
                    "Any author",
                    false,
                    "Author filter",
                    170.0,
                );

                ui.add_space(8.0);
                ui.label("Channel:");
                let selected_ch_label = state
                    .unified_search
                    .channel_filter
                    .and_then(|id| {
                        channel_options
                            .iter()
                            .find(|(cid, _)| *cid == id)
                            .map(|(_, name)| format!("#{name}"))
                    })
                    .unwrap_or_else(|| "All channels".to_owned());
                egui::ComboBox::from_id_salt("unified-search-channel")
                    .selected_text(selected_ch_label)
                    .width(150.0)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(
                                state.unified_search.channel_filter.is_none(),
                                "All channels",
                            )
                            .clicked()
                        {
                            state.unified_search.channel_filter = None;
                        }
                        for (cid, name) in &channel_options {
                            if ui
                                .selectable_label(
                                    state.unified_search.channel_filter == Some(*cid),
                                    format!("#{name}"),
                                )
                                .clicked()
                            {
                                state.unified_search.channel_filter = Some(*cid);
                            }
                        }
                    });

                ui.add_space(8.0);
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
            let ch_filter = state.unified_search.channel_filter;
            let filtered_indices: Vec<usize> = state
                .unified_search
                .hits
                .iter()
                .enumerate()
                .filter(|(_, hit)| {
                    if state.unified_search.has_attachment && !hit.has_attachment {
                        return false;
                    }
                    if let Some(cid) = ch_filter
                        && hit.channel_id != cid
                    {
                        return false;
                    }
                    if !q.is_empty() && !hit.snippet.to_ascii_lowercase().contains(&q) {
                        return false;
                    }
                    if !author_q.is_empty()
                        && !hit.author_name.to_ascii_lowercase().contains(&author_q)
                    {
                        return false;
                    }
                    true
                })
                .map(|(i, _)| i)
                .collect();

            let mut jump = None;

            // Virtualized search hits list
            ScrollArea::vertical()
                .id_salt("unified-search-hits")
                .max_height(380.0)
                .auto_shrink([false, false])
                .show_rows(ui, 72.0, filtered_indices.len(), |ui, row_range| {
                    for pos in row_range {
                        let idx = filtered_indices[pos];
                        let hit = &state.unified_search.hits[idx];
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
                                        &format!("#{}", sanitize_display_text(&hit.channel_name)),
                                        BadgeTone::Neutral,
                                    );
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(
                                            &hit.author_name,
                                        ))
                                        .strong(),
                                    );
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(&hit.timestamp))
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
            let mut chosen_channel: Option<i64> = None;
            let mut chosen_dm: Option<String> = None;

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
                            let label = format!("# {}", sanitize_display_text(&ch.name));
                            if button(ui, theme, &label, ButtonVariant::Ghost).clicked() {
                                chosen_channel = Some(ch.id);
                                close_now = true;
                            }
                        }
                        for dm in &srv.dm_conversations {
                            if !needle.is_empty()
                                && !dm.title.to_ascii_lowercase().contains(&needle)
                            {
                                continue;
                            }
                            let label = format!("DM: {}", sanitize_display_text(&dm.title));
                            if button(ui, theme, &label, ButtonVariant::Ghost).clicked() {
                                chosen_dm = Some(dm.id.clone());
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

            if let Some(ch_id) = chosen_channel {
                if let Some(srv) = state.active_server_mut() {
                    srv.active_channel_id = ch_id;
                    if matches!(
                        srv.center_mode,
                        CenterViewMode::DirectMessages | CenterViewMode::Stage
                    ) {
                        srv.center_mode = CenterViewMode::ChannelChat;
                    }
                }
                actions.push(UiAction::SelectChannel(ch_id));
            }
            if let Some(dm_id) = chosen_dm {
                if let Some(srv) = state.active_server_mut() {
                    srv.active_dm_id = Some(dm_id.clone());
                    srv.center_mode = CenterViewMode::DirectMessages;
                }
                actions.push(UiAction::SelectDmConversation(dm_id));
            }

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

struct UpdaterPalette {
    bg: Color32,
    low: Color32,
    up: Color32,
    text: Color32,
    muted: Color32,
    line: Color32,
    accent: Color32,
    on: Color32,
    track: Color32,
    ghost: Color32,
    logo_ring: Color32,
    logo_hi: Color32,
    logo_lo: Color32,
    logo_bar: Color32,
}

fn updater_palette(id: ThemeId) -> UpdaterPalette {
    match id {
        ThemeId::ConsoleDark => UpdaterPalette {
            bg: rgb(0x141524),
            low: rgb(0x0c0e1b),
            up: rgb(0x27223d),
            text: rgb(0xf2ecff),
            muted: rgb(0xb2a8c9),
            line: rgb(0x443a5c),
            accent: rgb(0xc3a4ff),
            on: rgb(0x201332),
            track: rgb(0x332c48),
            ghost: Color32::from_rgba_unmultiplied(195, 164, 255, 31),
            logo_ring: rgb(0x1fb0c4),
            logo_hi: rgb(0x5fd7e6),
            logo_lo: rgb(0x16a3b6),
            logo_bar: rgb(0x4fd0e0),
        },
        ThemeId::Light => UpdaterPalette {
            bg: rgb(0xf6fafd),
            low: rgb(0xeaf2f8),
            up: rgb(0xe3f2f9),
            text: rgb(0x10202e),
            muted: rgb(0x4f6476),
            line: rgb(0xcfdde8),
            accent: rgb(0x0b7f95),
            on: Color32::WHITE,
            track: rgb(0xd6e4ee),
            ghost: Color32::from_rgba_unmultiplied(11, 127, 149, 31),
            logo_ring: rgb(0x0f8fa3),
            logo_hi: rgb(0x19a9bd),
            logo_lo: rgb(0x0b7f95),
            logo_bar: rgb(0x138ea3),
        },
        ThemeId::HighContrast => UpdaterPalette {
            bg: Color32::BLACK,
            low: Color32::BLACK,
            up: rgb(0x151515),
            text: Color32::WHITE,
            muted: Color32::WHITE,
            line: Color32::WHITE,
            accent: rgb(0x9fe3ff),
            on: Color32::BLACK,
            track: rgb(0x555555),
            ghost: Color32::from_rgba_unmultiplied(255, 255, 255, 56),
            logo_ring: Color32::WHITE,
            logo_hi: Color32::WHITE,
            logo_lo: Color32::WHITE,
            logo_bar: Color32::WHITE,
        },
        // Arctic Night (`updater.css` default look for Midnight & ArcticDark)
        ThemeId::Midnight | ThemeId::ArcticDark => UpdaterPalette {
            bg: rgb(0x101c2b),
            low: rgb(0x0b1520),
            up: rgb(0x162434),
            text: rgb(0xeef6fc),
            muted: rgb(0x9db2c5),
            line: rgb(0x233243),
            accent: rgb(0x9fe3ff),
            on: rgb(0x04121c),
            track: rgb(0x1d2d3e),
            ghost: Color32::from_rgba_unmultiplied(159, 227, 255, 26),
            logo_ring: rgb(0x1fb0c4),
            logo_hi: rgb(0x5fd7e6),
            logo_lo: rgb(0x16a3b6),
            logo_bar: rgb(0x4fd0e0),
        },
    }
}

fn format_bytes_human(bytes: f64) -> String {
    if !bytes.is_finite() || bytes < 0.0 {
        return "—".to_owned();
    }
    if bytes >= 1024.0 * 1024.0 {
        format!("{:.1} MB", bytes / (1024.0 * 1024.0))
    } else if bytes >= 1024.0 {
        format!("{:.1} KB", bytes / 1024.0)
    } else {
        format!("{:.0} B", bytes)
    }
}

fn paint_l04_update_logo_stage(
    ui: &mut Ui,
    rect: Rect,
    pal: &UpdaterPalette,
    ratio: Option<f32>,
    is_error: bool,
    bloom_alpha: f32,
) {
    let p = ui.painter().with_clip_rect(rect);
    let stage_alpha = if is_error {
        0.6 * bloom_alpha
    } else {
        bloom_alpha
    };
    // Radial backdrop matching `updater.css .upd-stage` (clipped to stage rect!)
    p.rect_filled(rect, CornerRadius::ZERO, pal.low);
    let inner_col = blend(pal.low, pal.accent, 0.09);
    let center = rect.center();
    let max_r = rect.width().max(rect.height()) * 0.45;
    for step in (0..10).rev() {
        let frac = (step as f32 + 1.0) / 10.0;
        p.circle_filled(center, max_r * frac, blend(inner_col, pal.low, frac));
    }
    p.hline(
        rect.left()..=rect.right(),
        rect.bottom() - 0.5,
        Stroke::new(1.0, pal.line),
    );

    let packets = update_logo_packets_cached();
    let scale = rect.width().min(rect.height()) / 200.0 * 0.94;
    let ox = center.x - 100.0 * scale;
    let oy = center.y - 100.0 * scale;

    // 1. Ghost mark
    let ghost = pal.ghost.gamma_multiply(stage_alpha);
    for pkt in packets {
        let pos = pos2(ox + pkt.x * scale, oy + pkt.y * scale);
        if pkt.part == LogoPacketPart::Bar {
            p.rect_filled(
                Rect::from_center_size(pos, Vec2::splat(pkt.size * scale)),
                CornerRadius::ZERO,
                ghost,
            );
        } else {
            p.circle_filled(pos, pkt.size * 0.5 * scale, ghost);
        }
    }

    // 2. Voice-first assembled packets
    for pkt in packets {
        let st = update_packet_state(pkt, ratio);
        if st.alpha <= 0.005 {
            continue;
        }
        let base_col = match pkt.part {
            LogoPacketPart::Ring => pal.logo_ring,
            LogoPacketPart::Bar => pal.logo_bar,
            LogoPacketPart::X => {
                let gt = ((pkt.y - 40.0) / 120.0).clamp(0.0, 1.0);
                blend(pal.logo_hi, pal.logo_lo, gt)
            }
        };
        let col = if is_error {
            let [r, g, b, _] = base_col.to_srgba_unmultiplied();
            let luma = (0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b))
                .round() as u8;
            let gray = Color32::from_rgb(luma, luma, luma);
            blend(base_col, gray, 0.7)
        } else {
            base_col
        };
        let final_col = col.gamma_multiply(st.alpha * stage_alpha);
        let pos = pos2(ox + st.x * scale, oy + st.y * scale);
        if pkt.part == LogoPacketPart::Bar {
            p.rect_filled(
                Rect::from_center_size(pos, Vec2::splat(pkt.size * scale)),
                CornerRadius::ZERO,
                final_col,
            );
        } else {
            p.circle_filled(pos, pkt.size * 0.5 * scale, final_col);
        }
    }
}

fn updater_action_button(
    ui: &mut Ui,
    theme: &Theme,
    pal: &UpdaterPalette,
    label: &str,
    primary: bool,
    enabled: bool,
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let font = if primary {
        theme.typography.semibold_font(13.0)
    } else {
        theme.typography.body_font(13.0)
    };
    let fg = if primary { pal.on } else { pal.text };
    let fg_eff = if enabled { fg } else { fg.gamma_multiply(0.55) };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, fg_eff);
    let desired = vec2((galley.size().x + 28.0).max(84.0), 40.0);
    let (rect, resp) = ui.allocate_exact_size(desired, sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Button, enabled, label));
    if ui.is_rect_visible(rect) {
        let fill = if primary {
            if !enabled {
                pal.accent.gamma_multiply(0.55)
            } else if resp.hovered() {
                pal.accent.lerp_to_gamma(Color32::WHITE, 0.16)
            } else {
                pal.accent
            }
        } else if resp.hovered() && enabled {
            pal.up
        } else {
            Color32::TRANSPARENT
        };
        let border = if primary || (resp.hovered() && enabled) {
            pal.accent
        } else {
            pal.line
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(9),
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(3.0),
                CornerRadius::same(11),
                Stroke::new(2.0, pal.accent),
                StrokeKind::Outside,
            );
        }
        let pos = Align2::CENTER_CENTER
            .align_size_within_rect(galley.size(), rect)
            .min;
        ui.painter().galley(pos, galley, fg_eff);
    }
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// 1:1 port of `updater.css` + `updater.js` + `update-logo.js` (L04 packet-assembly updater modal).
fn render_updater_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let pal = updater_palette(theme.id);
    let locked = state.updater.phase.locks_modal_close();
    let is_error = state.updater.phase == UpdaterPhase::Error;
    let is_download_view = state.updater.phase.is_download_view()
        || (is_error && state.updater.shown_progress_ratio.is_some());
    let is_downloading = state.updater.phase == UpdaterPhase::Downloading;

    let bloom_t = if anim.reduce_motion() || !is_download_view {
        1.0
    } else {
        let raw = (state.updater.download_bloom_elapsed / UPDATE_BLOOM_SECS).clamp(0.0, 1.0);
        cubic_bezier(0.2, 0.7, 0.2, 1.0, f64::from(raw)).clamp(0.15, 1.0)
    };

    let screen = ctx.content_rect();
    let modal_max_h = 680.0_f32.min((screen.height() - 32.0).max(320.0));
    let mut close_requested = false;
    let backdrop_dismissed = modal_frame_custom(
        ctx,
        theme,
        "updater-modal",
        "Check for Updates",
        vec2(590.0, modal_max_h),
        pal.bg,
        Stroke::new(1.0, pal.line),
        CornerRadius::same(22),
        !locked,
        anim.reduce_motion(),
        |ui| {
            let cur_ver = {
                let v = sanitize_display_text(&state.updater.current_version);
                if v.is_empty() { "dev".to_owned() } else { v }
            };
            let target_ver = {
                let v = sanitize_display_text(&state.updater.target_version);
                if v.is_empty() { "—".to_owned() } else { v }
            };

            // 1. Header (`padding: 22px 25px 18px`, centered 43x43 logo + "noXa" + "CHECK FOR UPDATES")
            egui::Frame::NONE
                .inner_margin(egui::Margin {
                    left: 25,
                    right: 25,
                    top: 22,
                    bottom: 18,
                })
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        let logo_sz = 43.0_f32;
                        let brand_font = theme.typography.display_semibold_font(24.0);
                        let brand_g =
                            ui.painter()
                                .layout_no_wrap("noXa".to_owned(), brand_font, pal.text);
                        let gap = 10.0;
                        let total_w = logo_sz + gap + brand_g.size().x;
                        let total_h = logo_sz.max(brand_g.size().y);
                        let (row_r, _) =
                            ui.allocate_exact_size(vec2(total_w, total_h), Sense::hover());
                        if ui.is_rect_visible(row_r) {
                            let lr = Rect::from_min_size(
                                pos2(row_r.left(), row_r.center().y - logo_sz * 0.5),
                                Vec2::splat(logo_sz),
                            );
                            paint_noxa_logo_mark(ui.painter(), lr, pal.logo_hi);
                            ui.painter().galley(
                                pos2(lr.right() + gap, row_r.center().y - brand_g.size().y * 0.52),
                                brand_g,
                                pal.text,
                            );
                        }

                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new("CHECK FOR UPDATES")
                                .font(theme.typography.semibold_font(10.0))
                                .extra_letter_spacing(1.6)
                                .color(pal.muted),
                        );

                        if is_download_view {
                            ui.add_space(12.0);
                            ui.horizontal(|ui| {
                                let route_text = format!("{cur_ver}  →  ");
                                let r1 = ui.painter().layout_no_wrap(
                                    route_text,
                                    theme.typography.mono_font(14.0),
                                    pal.muted,
                                );
                                let r2 = ui.painter().layout_no_wrap(
                                    target_ver.clone(),
                                    theme.typography.mono_font(14.0),
                                    pal.accent,
                                );
                                let w = r1.size().x + r2.size().x;
                                let h = r1.size().y.max(r2.size().y);
                                let pad_l = ((ui.available_width() - w) * 0.5).max(0.0);
                                ui.add_space(pad_l);
                                let (rr, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
                                if ui.is_rect_visible(rr) {
                                    let x1 = rr.left();
                                    let w1 = r1.size().x;
                                    ui.painter().galley(pos2(x1, rr.top()), r1, pal.muted);
                                    ui.painter().galley(pos2(x1 + w1, rr.top()), r2, pal.accent);
                                }
                            });
                        }
                    });
                });

            // Header divider
            let (hd_r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
            ui.painter().hline(
                hd_r.left()..=hd_r.right(),
                hd_r.center().y,
                Stroke::new(1.0, pal.line),
            );

            // Scrollable middle region (stage + body) so footer stays pinned and never clips.
            let scroll_max_h = (modal_max_h - 196.0).max(160.0);
            ScrollArea::vertical()
                .id_salt("updater-l04-scroll")
                .max_height(scroll_max_h)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    // 2. L04 packet-assembly stage (full-bleed 230px height when in download view)
                    if is_download_view {
                        let stage_h = if ui.available_width() <= 480.0 {
                            190.0
                        } else {
                            230.0
                        };
                        let (stage_rect, _) = ui.allocate_exact_size(
                            vec2(ui.available_width(), stage_h),
                            Sense::hover(),
                        );
                        if ui.is_rect_visible(stage_rect) {
                            paint_l04_update_logo_stage(
                                ui,
                                stage_rect,
                                &pal,
                                state.updater.shown_progress_ratio,
                                is_error,
                                bloom_t,
                            );
                        }
                    }

                    // 3. Body (`padding: 24px 25px 22px`)
                    egui::Frame::NONE
                        .inner_margin(egui::Margin {
                            left: 25,
                            right: 25,
                            top: if is_download_view { 18 } else { 28 },
                            bottom: 22,
                        })
                        .show(ui, |ui| {
                            let body_w = ui.available_width();
                            let upd = &state.updater;

                            // Offer version cards (only shown in offer view when update is available)
                            if !is_download_view && upd.phase == UpdaterPhase::Available {
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        egui::RichText::new("A new version is available")
                                            .font(theme.typography.semibold_font(27.0))
                                            .color(pal.text),
                                    );
                                });
                                ui.add_space(22.0);

                                let arrow_w = 28.0;
                                let card_w = ((body_w - arrow_w - 24.0) * 0.5).max(110.0);
                                ui.horizontal(|ui| {
                                    egui::Frame::NONE
                                        .fill(pal.low)
                                        .stroke(Stroke::new(1.0, pal.line))
                                        .corner_radius(CornerRadius::same(12))
                                        .inner_margin(egui::Margin::symmetric(14, 17))
                                        .show(ui, |ui| {
                                            ui.set_width((card_w - 28.0).max(80.0));
                                            ui.vertical_centered(|ui| {
                                                ui.label(
                                                    egui::RichText::new("Current")
                                                        .size(11.0)
                                                        .color(pal.muted),
                                                );
                                                ui.add_space(6.0);
                                                ui.label(
                                                    egui::RichText::new(&cur_ver)
                                                        .font(theme.typography.mono_font(21.0))
                                                        .color(pal.text),
                                                );
                                            });
                                        });

                                    ui.allocate_ui(vec2(arrow_w, 64.0), |ui| {
                                        ui.centered_and_justified(|ui| {
                                            ui.label(
                                                egui::RichText::new("→")
                                                    .size(18.0)
                                                    .color(pal.muted),
                                            );
                                        });
                                    });

                                    egui::Frame::NONE
                                        .fill(pal.up)
                                        .stroke(Stroke::new(1.0, pal.line))
                                        .corner_radius(CornerRadius::same(12))
                                        .inner_margin(egui::Margin::symmetric(14, 17))
                                        .show(ui, |ui| {
                                            ui.set_width((card_w - 28.0).max(80.0));
                                            ui.vertical_centered(|ui| {
                                                ui.label(
                                                    egui::RichText::new("New")
                                                        .size(11.0)
                                                        .color(pal.muted),
                                                );
                                                ui.add_space(6.0);
                                                ui.label(
                                                    egui::RichText::new(&target_ver)
                                                        .font(theme.typography.mono_font(21.0))
                                                        .color(pal.accent),
                                                );
                                            });
                                        });
                                });
                                ui.add_space(20.0);
                            }

                            // Centered status line (`.upd-status`)
                            let status_text = match upd.phase {
                                UpdaterPhase::Idle => format!("You are up to date ({cur_ver})."),
                                UpdaterPhase::Checking => "Checking for updates…".to_owned(),
                                UpdaterPhase::Available => {
                                    let size_label = if upd.total_bytes > 0 {
                                        format!(
                                            "{:.1} MiB",
                                            (upd.total_bytes as f64) / (1024.0 * 1024.0)
                                        )
                                    } else {
                                        "unknown size".to_owned()
                                    };
                                    format!("Update available: {target_ver} ({size_label})")
                                }
                                UpdaterPhase::Downloading => {
                                    if upd.is_patch && upd.patch_size_bytes > 0 {
                                        format!(
                                            "Downloading delta patch ({})…",
                                            format_bytes_human(upd.patch_size_bytes as f64)
                                        )
                                    } else {
                                        "Downloading update…".to_owned()
                                    }
                                }
                                UpdaterPhase::Verifying => {
                                    "Verifying cryptographic signature…".to_owned()
                                }
                                UpdaterPhase::Installing => "Installing update package…".to_owned(),
                                UpdaterPhase::ReadyToRestart => {
                                    "Update installed. Restart noXa to finish.".to_owned()
                                }
                                UpdaterPhase::Error => upd
                                    .error_message
                                    .as_deref()
                                    .map(sanitize_display_text)
                                    .unwrap_or_else(|| "Update failed.".to_owned()),
                            };
                            let status_col = if is_error {
                                theme.colors.warn
                            } else {
                                pal.muted
                            };
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new(status_text)
                                        .size(12.0)
                                        .color(status_col.gamma_multiply(bloom_t)),
                                );
                            });

                            // Live L04 download telemetry (`updater.css .upd-progress`)
                            if is_downloading {
                                ui.add_space(18.0);
                                let ratio = upd.measured_ratio();
                                let pct_str = match ratio {
                                    Some(r) => format!("{}%", (r * 100.0).floor() as u32),
                                    None => "—".to_owned(),
                                };
                                let speed_str = if upd.speed_bps > 0 {
                                    format!("{}/s", format_bytes_human(upd.speed_bps as f64))
                                } else {
                                    "—".to_owned()
                                };
                                let mbit_str = if upd.speed_bps > 0 {
                                    format!(
                                        "{:.2} Mbit/s",
                                        (upd.speed_bps as f64 * 8.0) / 1_000_000.0
                                    )
                                } else {
                                    "— Mbit/s".to_owned()
                                };

                                let metric_font_sz = if body_w < 360.0 { 22.0 } else { 30.0 };

                                // Top metrics row: Speed (left) + Percentage (right)
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.label(
                                            egui::RichText::new("DOWNLOAD SPEED")
                                                .size(10.0)
                                                .color(pal.muted),
                                        );
                                        ui.label(
                                            egui::RichText::new(speed_str)
                                                .font(theme.typography.mono_font(metric_font_sz))
                                                .color(pal.accent),
                                        );
                                        ui.label(
                                            egui::RichText::new(mbit_str)
                                                .font(theme.typography.mono_font(11.0))
                                                .color(pal.muted),
                                        );
                                    });
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                egui::RichText::new(pct_str)
                                                    .font(
                                                        theme.typography.mono_font(metric_font_sz),
                                                    )
                                                    .color(pal.text),
                                            );
                                        },
                                    );
                                });

                                ui.add_space(14.0);

                                // Details row: Downloaded bytes (left) + N / 80 blocks (right)
                                let bytes_str = if upd.downloaded_bytes > 0 || upd.total_bytes > 0 {
                                    let dl = format_bytes_human(upd.downloaded_bytes as f64);
                                    let tot = if upd.total_bytes > 0 {
                                        format_bytes_human(upd.total_bytes as f64)
                                    } else {
                                        "—".to_owned()
                                    };
                                    format!("{dl} / {tot}")
                                } else {
                                    "—".to_owned()
                                };
                                let blocks_str = match ratio {
                                    Some(r) => format!("{} / 80 blocks", (r * 80.0).floor() as u32),
                                    None => "— / 80 blocks".to_owned(),
                                };

                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.label(
                                            egui::RichText::new("DOWNLOADED")
                                                .size(10.0)
                                                .color(pal.muted),
                                        );
                                        ui.label(
                                            egui::RichText::new(bytes_str)
                                                .font(theme.typography.mono_font(15.0))
                                                .color(pal.text),
                                        );
                                    });
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                egui::RichText::new(blocks_str)
                                                    .font(theme.typography.mono_font(11.0))
                                                    .color(pal.muted),
                                            );
                                        },
                                    );
                                });

                                ui.add_space(16.0);

                                // 3px progress bar (`updater.css .upd-bar`)
                                let (bar_r, _) =
                                    ui.allocate_exact_size(vec2(body_w, 3.0), Sense::hover());
                                if ui.is_rect_visible(bar_r) {
                                    ui.painter().rect_filled(
                                        bar_r,
                                        CornerRadius::same(2),
                                        pal.track,
                                    );
                                    let fill_frac = ratio.unwrap_or(0.0).clamp(0.0, 1.0);
                                    if fill_frac > 0.0 {
                                        let fill_r = Rect::from_min_size(
                                            bar_r.min,
                                            vec2(bar_r.width() * fill_frac, bar_r.height()),
                                        );
                                        ui.painter().rect_filled(
                                            fill_r,
                                            CornerRadius::same(2),
                                            pal.accent,
                                        );
                                    }
                                }
                            }

                            // Release notes (only in Available offer view if present)
                            if !is_download_view
                                && upd.phase == UpdaterPhase::Available
                                && !upd.release_notes.trim().is_empty()
                            {
                                ui.add_space(12.0);
                                ScrollArea::vertical()
                                    .id_salt("updater-notes")
                                    .max_height(110.0)
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new(sanitize_multiline_text(
                                                &upd.release_notes,
                                            ))
                                            .size(12.0)
                                            .color(pal.muted),
                                        );
                                    });
                            }

                            // Auto-install or restart countdown (`updater.css .upd-countdown`)
                            if let Some(secs) =
                                upd.auto_install_secs.filter(|s| s.is_finite() && *s > 0.0)
                                && upd.phase == UpdaterPhase::Available
                            {
                                ui.add_space(16.0);
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "Starting automatic update in {:.0}s…",
                                            secs.ceil()
                                        ))
                                        .size(14.0)
                                        .color(pal.accent),
                                    );
                                });
                            } else if let Some(secs) =
                                upd.countdown_secs.filter(|s| s.is_finite() && *s > 0.0)
                                && upd.phase == UpdaterPhase::ReadyToRestart
                            {
                                ui.add_space(16.0);
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "Restarting automatically in {:.0}s…",
                                            secs.ceil()
                                        ))
                                        .size(14.0)
                                        .color(pal.accent),
                                    );
                                });
                            }
                        });
                });

            // Footer divider
            let (fd_r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
            ui.painter().hline(
                fd_r.left()..=fd_r.right(),
                fd_r.center().y,
                Stroke::new(1.0, pal.line),
            );

            // 4. Footer (`padding: 17px 25px`: left "One block ≈ X KB" during download + action buttons)
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(25, 17))
                .show(ui, |ui| {
                    let phase = state.updater.phase;
                    let total_bytes = state.updater.total_bytes;
                    let cancelling = state.updater.cancelling;

                    ui.horizontal(|ui| {
                        if is_downloading {
                            let block_txt = if total_bytes > 0 {
                                format!(
                                    "One block ≈ {}",
                                    format_bytes_human((total_bytes as f64) / 80.0)
                                )
                            } else {
                                "Unknown size".to_owned()
                            };
                            ui.label(egui::RichText::new(block_txt).size(10.0).color(pal.muted));
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 9.0;
                            match phase {
                                UpdaterPhase::Available => {
                                    if updater_action_button(
                                        ui,
                                        theme,
                                        &pal,
                                        "Update now",
                                        true,
                                        true,
                                    )
                                    .clicked()
                                    {
                                        actions.push(UiAction::StartUpdateDownload);
                                    }
                                    if updater_action_button(ui, theme, &pal, "Close", false, true)
                                        .clicked()
                                    {
                                        close_requested = true;
                                        actions.push(UiAction::DismissUpdater);
                                    }
                                }
                                UpdaterPhase::Downloading => {
                                    let cancel_lbl = if cancelling {
                                        "Cancelling…"
                                    } else {
                                        "Cancel download"
                                    };
                                    if updater_action_button(
                                        ui,
                                        theme,
                                        &pal,
                                        cancel_lbl,
                                        false,
                                        !cancelling,
                                    )
                                    .clicked()
                                    {
                                        actions.push(UiAction::CancelUpdateDownload);
                                    }
                                }
                                UpdaterPhase::Verifying | UpdaterPhase::Installing => {
                                    let _ = updater_action_button(
                                        ui,
                                        theme,
                                        &pal,
                                        "Processing…",
                                        false,
                                        false,
                                    );
                                }
                                UpdaterPhase::ReadyToRestart => {
                                    if updater_action_button(
                                        ui,
                                        theme,
                                        &pal,
                                        "Restart now",
                                        true,
                                        true,
                                    )
                                    .clicked()
                                    {
                                        actions.push(UiAction::RestartToApplyUpdate);
                                    }
                                    if updater_action_button(ui, theme, &pal, "Close", false, true)
                                        .clicked()
                                    {
                                        close_requested = true;
                                        actions.push(UiAction::DismissUpdater);
                                    }
                                }
                                UpdaterPhase::Idle | UpdaterPhase::Error => {
                                    let retry_lbl = if phase == UpdaterPhase::Error {
                                        "Retry"
                                    } else {
                                        "Check again"
                                    };
                                    if updater_action_button(ui, theme, &pal, retry_lbl, true, true)
                                        .clicked()
                                    {
                                        actions.push(UiAction::CheckForUpdates);
                                    }
                                    if updater_action_button(ui, theme, &pal, "Close", false, true)
                                        .clicked()
                                    {
                                        close_requested = true;
                                        actions.push(UiAction::DismissUpdater);
                                    }
                                }
                                UpdaterPhase::Checking => {
                                    if updater_action_button(ui, theme, &pal, "Close", false, true)
                                        .clicked()
                                    {
                                        close_requested = true;
                                        actions.push(UiAction::DismissUpdater);
                                    }
                                }
                            }
                        });
                    });
                });
        },
    );

    if !locked && (close_requested || backdrop_dismissed) {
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
                    egui::RichText::new(format!(
                        "Identity: {}",
                        sanitize_display_text(&state.login.identity_uid_short)
                    ))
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
