//! Modal overlays: Settings (all 10 tabs), Admin/Roles/Moderation/Audit/Webhooks/Invites,
//! Unified Search, Quick Switcher, Updater progress/restart, Confirmation, and About.

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Id, Key, Rect, ScrollArea, Sense, Stroke,
    StrokeKind, TextEdit, Ui, Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};

use crate::animations::{
    AnimationClock, LogoPacketPart, UPDATE_BLOOM_SECS, cubic_bezier, update_logo_packets_cached,
    update_packet_state,
};
use crate::audio_catalog::{SOUND_CATALOG, SoundCategory, SpeechLocale, sound_cues_in_category};
use crate::model::{
    AdminTab, CenterViewMode, DialogState, SafetyNumberTarget, SearchScopeTab, SettingsTab,
    UiAction, UiState, UpdaterPhase, safe_clamp_f32, sanitize_display_text,
    sanitize_multiline_text,
};
use crate::theme::{Theme, ThemeId, blend, parse_hex_color, rgb};
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, button_enabled, confirm_dialog, dropdown,
    modal_frame, modal_frame_custom, paint_icon, paint_noxa_logo_image, paint_noxa_logo_mark,
    search_input, text_input_with_width, toggle_switch,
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

#[derive(Clone, Default)]
struct ScreenShareThumbCache {
    scan_gen: u64,
    textures: std::collections::HashMap<String, egui::TextureHandle>,
}

/// Render whichever modal dialog is currently active in `state.dialog`.
pub fn render(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    if state.dialog != DialogState::ScreenSharePicker {
        ctx.data_mut(|d| {
            d.remove::<ScreenShareThumbCache>(Id::unique("screen_share_picker_thumbs"));
        });
    }
    match state.dialog.clone() {
        DialogState::None => {}
        DialogState::Settings => render_settings_modal(ctx, theme, state, actions),
        DialogState::Admin => render_admin_modal(ctx, theme, state, actions),
        DialogState::UnifiedSearch => render_unified_search_modal(ctx, theme, state, actions),
        DialogState::QuickSwitcher { query } => {
            render_quick_switcher_modal(ctx, theme, state, query, actions);
        }
        DialogState::Updater => render_updater_modal(ctx, theme, state, actions, anim),
        DialogState::Notifications => render_notifications_modal(ctx, theme, state, actions),
        DialogState::ScreenSharePicker => {
            render_screen_share_picker_modal(ctx, theme, state, actions);
        }
        DialogState::SafetyNumber {
            peer_name,
            fingerprint,
            verified,
            target,
        } => render_safety_number_modal(
            ctx,
            theme,
            state,
            &peer_name,
            &fingerprint,
            verified,
            &target,
            actions,
        ),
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

fn settings_tab_icon(tab: SettingsTab) -> Icon {
    match tab {
        SettingsTab::AccountIdentity => Icon::Users,
        SettingsTab::DevicesE2eeTrust => Icon::Shield,
        SettingsTab::AudioVoice => Icon::Mic,
        SettingsTab::VideoCapture => Icon::Camera,
        SettingsTab::HotkeysPtt => Icon::Keyboard,
        SettingsTab::AppearanceThemes => Icon::Home,
        SettingsTab::NotificationsSounds => Icon::Bell,
        SettingsTab::GamingOverlay => Icon::Screen,
        SettingsTab::NetworkDiagnostics => Icon::Signal,
        SettingsTab::Updates => Icon::Download,
    }
}

fn settings_tab_keywords(tab: SettingsTab) -> &'static str {
    match tab {
        SettingsTab::AccountIdentity => "display name identity uid auto away export backup",
        SettingsTab::DevicesE2eeTrust => {
            "devices e2ee encryption plaintext safety fingerprint revoke"
        }
        SettingsTab::AudioVoice => {
            "microphone capture playback volume vad echo noise limiter gain positional mic check"
        }
        SettingsTab::VideoCapture => "camera fps mirror blur virtual background low bandwidth",
        SettingsTab::HotkeysPtt => "push to talk ptt mute deafen compact whisper hotkey keybind",
        SettingsTab::AppearanceThemes => {
            "theme midnight accent color font size reduce motion compact"
        }
        SettingsTab::NotificationsSounds => {
            "sound effects volume spoken speech language dnd do not disturb schedule join leave"
        }
        SettingsTab::GamingOverlay => {
            "gaming overlay hud anchor position corner safe zone opacity scale chat peek"
        }
        SettingsTab::NetworkDiagnostics => {
            "reconnect quic tcp benchmark rtt jitter packet loss diagnostics json"
        }
        SettingsTab::Updates => "updates auto check auto install interval delta patch release",
    }
}

fn render_settings_rail_item(
    ui: &mut Ui,
    theme: &Theme,
    tab: SettingsTab,
    active: bool,
) -> egui::Response {
    let c = &theme.colors;
    let w = ui.available_width().max(160.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 36.0), Sense::click());
    resp.widget_info(|| WidgetInfo::selected(Role::Tab, true, active, tab.label()));
    if ui.is_rect_visible(rect) {
        let fill = if active {
            c.bg_hover.blend(c.accent.gamma_multiply(0.14))
        } else if resp.hovered() {
            c.bg_hover
        } else {
            Color32::TRANSPARENT
        };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(theme.radius.sm), fill);
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                CornerRadius::same(theme.radius.sm),
                Stroke::new(2.0, c.border_accent),
                StrokeKind::Inside,
            );
        }
        let icon_col = if active { c.accent } else { c.text_faint };
        let icon_r =
            Rect::from_center_size(pos2(rect.left() + 18.0, rect.center().y), Vec2::splat(16.0));
        paint_icon(ui, settings_tab_icon(tab), icon_r, icon_col);
        let fg = if active || resp.hovered() {
            c.text
        } else {
            c.text_dim
        };
        let text_clip = Rect::from_min_max(
            pos2(rect.left() + 34.0, rect.top()),
            pos2(rect.right() - 8.0, rect.bottom()),
        );
        ui.painter().with_clip_rect(text_clip).text(
            pos2(rect.left() + 34.0, rect.center().y),
            Align2::LEFT_CENTER,
            tab.label(),
            if active {
                theme.typography.semibold_font(theme.typography.sm)
            } else {
                theme.typography.body_font(theme.typography.sm)
            },
            fg,
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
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
        vec2(1060.0, 720.0),
        |ui| {
            let avail_h = ui.available_height();
            let font_scale = (theme.typography.body / 14.0).clamp(0.85, 1.5);
            let rail_reserve = 88.0 * font_scale;
            let body_reserve = 148.0 * font_scale;
            let rail_scroll_h = (avail_h - rail_reserve).clamp(110.0, 540.0);
            let body_scroll_h = (avail_h - body_reserve).clamp(96.0, 500.0);
            ui.horizontal_top(|ui| {
                // Left 236px Arctic Night category rail (`arctic-settings.css .settings-rail`)
                egui::Frame::NONE
                    .fill(c.bg_panel)
                    .corner_radius(CornerRadius::same(theme.radius.md))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.set_width(216.0);
                            ui.label(
                                egui::RichText::new("SETTINGS")
                                    .font(theme.typography.semibold_font(10.5))
                                    .extra_letter_spacing(1.1)
                                    .color(c.text_faint),
                            );
                            ui.add_space(6.0);
                            search_input(
                                ui,
                                theme,
                                "settings-search",
                                &mut state.settings_draft.search_query,
                                "Search settings…",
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
                                .max_height(rail_scroll_h)
                                .show(ui, |ui| {
                                    let mut matched = 0usize;
                                    for &tab in SettingsTab::ALL {
                                        if !q.is_empty()
                                            && !tab.label().to_ascii_lowercase().contains(&q)
                                            && !tab.description().to_ascii_lowercase().contains(&q)
                                            && !settings_tab_keywords(tab).contains(&q)
                                        {
                                            continue;
                                        }
                                        matched += 1;
                                        // `arctic-settings.css .rail-more-start` divider before Network & Diagnostics
                                        if tab == SettingsTab::NetworkDiagnostics && q.is_empty() {
                                            ui.add_space(6.0);
                                            ui.separator();
                                            ui.add_space(6.0);
                                        }
                                        let active = state.settings_draft.active_tab == tab;
                                        if render_settings_rail_item(ui, theme, tab, active)
                                            .clicked()
                                        {
                                            state.settings_draft.active_tab = tab;
                                            actions.push(UiAction::OpenSettings(tab));
                                        }
                                    }
                                    if matched == 0 {
                                        ui.add_space(8.0);
                                        ui.label(
                                            egui::RichText::new("No matching settings.")
                                                .size(theme.typography.xs)
                                                .color(c.text_faint),
                                        );
                                    }
                                });
                        });
                    });

                ui.add_space(10.0);

                // Right settings content pane
                ui.vertical(|ui| {
                    let active_tab = state.settings_draft.active_tab;
                    ui.label(
                        egui::RichText::new(active_tab.label())
                            .font(theme.typography.display_semibold_font(21.0))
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
                        .max_height(body_scroll_h)
                        .show(ui, |ui| {
                            render_settings_tab_body(ui, theme, state, active_tab, actions);
                        });

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(8.0);

                    // Footer: Reset (current page only, draft-only until Save), Status, Cancel, Save
                    ui.horizontal(|ui| {
                        if button(ui, theme, "Reset Defaults", ButtonVariant::Ghost).clicked() {
                            reset_settings_tab_defaults(
                                &mut state.settings_draft.settings,
                                active_tab,
                            );
                            state.settings_draft.speech_locale = SpeechLocale::from_code(
                                &state.settings_draft.settings.speech_language,
                            );
                            state.settings_draft.dirty = true;
                            state.settings_draft.save_status = Some(format!(
                                "{} defaults staged — Save to apply",
                                active_tab.label()
                            ));
                        }
                        if let Some(status) = &state.settings_draft.save_status {
                            ui.label(
                                egui::RichText::new(sanitize_display_text(status))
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

/// Resets only the settings owned by `tab` back to their defaults, preserving
/// all other tabs as well as user data (`blocked_users`, `muted_users`,
/// `user_notes`, `user_volumes`, `notify_keywords`, `hotkey_profiles`,
/// `whisper_lists`, `bookmarks`, `recents`, `contacts`, `e2ee_verified`).
fn reset_settings_tab_defaults(s: &mut noxa_client::Settings, tab: SettingsTab) {
    let def = noxa_client::Settings::default();
    match tab {
        SettingsTab::AccountIdentity => {
            s.display_name = def.display_name;
            s.auto_away_minutes = def.auto_away_minutes;
        }
        SettingsTab::DevicesE2eeTrust => {
            s.allow_plaintext = def.allow_plaintext;
        }
        SettingsTab::AudioVoice => {
            s.capture_device_id = def.capture_device_id;
            s.playback_device_id = def.playback_device_id;
            s.volume = def.volume;
            s.vad_threshold = def.vad_threshold;
            s.echo_cancellation = def.echo_cancellation;
            s.noise_suppression = def.noise_suppression;
            s.voice_limiter = def.voice_limiter;
            s.gain_normalize = def.gain_normalize;
            s.positional_audio = def.positional_audio;
        }
        SettingsTab::VideoCapture => {
            s.camera_device_id = def.camera_device_id;
            s.camera_fps = def.camera_fps;
            s.camera_mirror_preview = def.camera_mirror_preview;
            s.camera_blur_strength = def.camera_blur_strength;
            s.low_bandwidth = def.low_bandwidth;
        }
        SettingsTab::HotkeysPtt => {
            s.hotkey_ptt = def.hotkey_ptt;
            s.ptt_release_delay_ms = def.ptt_release_delay_ms;
            s.hotkey_mute = def.hotkey_mute;
            s.hotkey_deafen = def.hotkey_deafen;
            s.hotkey_compact = def.hotkey_compact;
        }
        SettingsTab::AppearanceThemes => {
            s.theme = def.theme;
            s.accent_color = def.accent_color;
            s.ui_font = def.ui_font;
            s.ui_font_size = def.ui_font_size;
            s.reduce_motion = def.reduce_motion;
            s.compact_mode = def.compact_mode;
            s.close_to_tray = def.close_to_tray;
            s.minimize_to_tray = def.minimize_to_tray;
        }
        SettingsTab::NotificationsSounds => {
            s.effects_enabled = def.effects_enabled;
            s.sound_volume = def.sound_volume;
            s.spoken_messages = def.spoken_messages;
            s.speech_language = def.speech_language;
            s.dnd_enabled = def.dnd_enabled;
            s.dnd_from = def.dnd_from;
            s.dnd_to = def.dnd_to;
            s.notify_join_leave = def.notify_join_leave;
            s.notify_connection = def.notify_connection;
        }
        SettingsTab::GamingOverlay => {
            s.gaming_overlay = def.gaming_overlay;
            s.gaming_overlay_position = def.gaming_overlay_position;
            s.gaming_overlay_x = def.gaming_overlay_x;
            s.gaming_overlay_y = def.gaming_overlay_y;
            s.gaming_overlay_animate = def.gaming_overlay_animate;
            s.gaming_overlay_scale = def.gaming_overlay_scale;
            s.gaming_overlay_opacity = def.gaming_overlay_opacity;
            s.gaming_overlay_only_speaking = def.gaming_overlay_only_speaking;
            s.gaming_overlay_avoid_zones = def.gaming_overlay_avoid_zones;
            s.gaming_overlay_chat_peek = def.gaming_overlay_chat_peek;
            s.gaming_overlay_auto_hide = def.gaming_overlay_auto_hide;
        }
        SettingsTab::NetworkDiagnostics => {
            s.reconnect_on_loss = def.reconnect_on_loss;
            s.disable_quic = def.disable_quic;
        }
        SettingsTab::Updates => {
            s.updates_auto_check = def.updates_auto_check;
            s.updates_auto_install = def.updates_auto_install;
            s.updates_check_on_reconnect = def.updates_check_on_reconnect;
            s.updates_check_periodically = def.updates_check_periodically;
            s.updates_check_interval_hours = def.updates_check_interval_hours;
        }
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
            let mut verify_device: Option<(String, String, String, bool)> = None;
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
                    if !dev.fingerprint.is_empty()
                        && button(ui, theme, "Safety #", ButtonVariant::Ghost).clicked()
                    {
                        verify_device = Some((
                            dev.device_id.clone(),
                            sanitize_display_text(&dev.label),
                            sanitize_display_text(&dev.fingerprint),
                            dev.verified,
                        ));
                    }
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
            if let Some((device_id, peer_name, fingerprint, verified)) = verify_device {
                state.dialog = DialogState::SafetyNumber {
                    peer_name,
                    fingerprint,
                    verified,
                    target: SafetyNumberTarget::Device {
                        device_id,
                        return_to_settings: true,
                    },
                };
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
                    ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                        if ui
                            .add(egui::Slider::new(&mut s.vad_threshold, 1.0..=100.0).suffix("%"))
                            .changed()
                        {
                            draft.dirty = true;
                        }
                        // Gate indicator: left muted zone below threshold, right active speaking zone
                        let (bar_r, _) = ui.allocate_exact_size(vec2(190.0, 8.0), Sense::hover());
                        if ui.is_rect_visible(bar_r) {
                            let thresh_frac =
                                ((s.vad_threshold - 1.0) / 99.0).clamp(0.0, 1.0) as f32;
                            ui.painter()
                                .rect_filled(bar_r, CornerRadius::same(4), c.bg_panel);
                            let gate_x = bar_r.left() + bar_r.width() * thresh_frac;
                            ui.painter().rect_filled(
                                Rect::from_min_max(pos2(gate_x, bar_r.top()), bar_r.max),
                                CornerRadius::same(4),
                                c.accent.gamma_multiply(0.55),
                            );
                            ui.painter().line_segment(
                                [
                                    pos2(gate_x, bar_r.top() - 1.0),
                                    pos2(gate_x, bar_r.bottom() + 1.0),
                                ],
                                Stroke::new(2.0, c.text),
                            );
                        }
                    });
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
            setting_row(
                ui,
                theme,
                "Close to system tray",
                "Keep noXa running in the system tray when closing the window.",
                |ui| {
                    if toggle_switch(ui, theme, &mut s.close_to_tray, "Close to system tray")
                        .changed()
                    {
                        draft.dirty = true;
                    }
                },
            );
            setting_row(
                ui,
                theme,
                "Minimize to system tray",
                "Hide the window into the system tray when minimizing.",
                |ui| {
                    if toggle_switch(
                        ui,
                        theme,
                        &mut s.minimize_to_tray,
                        "Minimize to system tray",
                    )
                    .changed()
                    {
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
                        .add(egui::Slider::new(&mut s.sound_volume, 0..=200))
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
                        let invalid_to =
                            has_to && noxa_client::parse_hhmm_minutes(&s.dnd_to).is_none();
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
        SettingsTab::GamingOverlay => {
            // 16:9 Gaming Overlay visual preview + clickable 3x3 anchor grid (`arctic-settings.css .ovl-layout`)
            render_gaming_overlay_preview_and_anchors(ui, theme, s, &mut draft.dirty);
            ui.add_space(10.0);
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
            setting_row(
                ui,
                theme,
                "Chat peek in overlay",
                "Briefly display incoming messages inside the game overlay.",
                |ui| {
                    if toggle_switch(
                        ui,
                        theme,
                        &mut s.gaming_overlay_chat_peek,
                        "Gaming overlay chat peek",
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
                "Auto-hide when silent",
                "Fade the overlay out while nobody is speaking.",
                |ui| {
                    if toggle_switch(
                        ui,
                        theme,
                        &mut s.gaming_overlay_auto_hide,
                        "Gaming overlay auto hide",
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
                            for (k, v) in [
                                ("RTT", format!("{} ms", d.rtt_ms)),
                                ("Jitter", format!("{jitter:.1} ms")),
                                ("Loss", format!("{loss:.2}%")),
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

fn render_gaming_overlay_preview_and_anchors(
    ui: &mut Ui,
    theme: &Theme,
    s: &mut noxa_client::Settings,
    dirty: &mut bool,
) {
    let c = &theme.colors;
    let current_pos = if s.gaming_overlay_position.is_empty() {
        "center-left".to_owned()
    } else {
        s.gaming_overlay_position.clone()
    };
    // Maps each 3x3 perimeter slot to a validated `Settings::gaming_overlay_position`
    // (`center-left`, `top-left`, `top-right`, `bottom-left`, `bottom-right`, or `custom` + x/y).
    let anchor_slots: [(&str, &str, &str, i32, i32); 8] = [
        ("top-left", "Top Left", "Anchor overlay top left", 6, 8),
        ("custom", "Top Center", "Anchor overlay top center", 50, 8),
        ("top-right", "Top Right", "Anchor overlay top right", 94, 8),
        (
            "center-left",
            "Center Left",
            "Anchor overlay center left",
            6,
            50,
        ),
        (
            "custom",
            "Center Right",
            "Anchor overlay center right",
            94,
            50,
        ),
        (
            "bottom-left",
            "Bottom Left",
            "Anchor overlay bottom left",
            6,
            92,
        ),
        (
            "custom",
            "Bottom Center",
            "Anchor overlay bottom center",
            50,
            92,
        ),
        (
            "bottom-right",
            "Bottom Right",
            "Anchor overlay bottom right",
            94,
            92,
        ),
    ];
    let cur_x = s.gaming_overlay_x;
    let cur_y = s.gaming_overlay_y;
    let slot_matches = |pos_key: &str, gx: i32, gy: i32| -> bool {
        if pos_key == "custom" {
            current_pos == "custom" && cur_x == gx && cur_y == gy
        } else {
            current_pos == pos_key
        }
    };

    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.lg))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.horizontal_top(|ui| {
                // 16:9 visual preview canvas (`arctic-settings.css .ovl-stage`)
                let stage_w = (ui.available_width() - 188.0).clamp(220.0, 440.0);
                let stage_h = (stage_w * 9.0 / 16.0).clamp(124.0, 220.0);
                let (stage_r, _) = ui.allocate_exact_size(vec2(stage_w, stage_h), Sense::hover());
                if ui.is_rect_visible(stage_r) {
                    ui.painter().rect(
                        stage_r,
                        CornerRadius::same(10),
                        rgb(0x0b1a2c),
                        c.border_stroke(),
                        StrokeKind::Inside,
                    );
                    // Subtle game-scene horizon bands
                    let horizon_y = stage_r.top() + stage_r.height() * 0.62;
                    ui.painter().rect_filled(
                        Rect::from_min_max(
                            pos2(stage_r.left() + 1.0, horizon_y),
                            stage_r.max - vec2(1.0, 1.0),
                        ),
                        CornerRadius {
                            nw: 0,
                            ne: 0,
                            sw: 9,
                            se: 9,
                        },
                        rgb(0x081320),
                    );
                    // Safe-zone indicators when Avoid HUD safe zones is enabled
                    if s.gaming_overlay_avoid_zones {
                        let minimap = Rect::from_min_size(
                            pos2(
                                stage_r.right() - stage_w * 0.24,
                                stage_r.bottom() - stage_h * 0.28,
                            ),
                            vec2(stage_w * 0.21, stage_h * 0.22),
                        );
                        ui.painter().rect(
                            minimap,
                            CornerRadius::same(4),
                            c.danger.gamma_multiply(0.18),
                            Stroke::new(1.0, c.danger.gamma_multiply(0.75)),
                            StrokeKind::Inside,
                        );
                        ui.painter().text(
                            minimap.center(),
                            Align2::CENTER_CENTER,
                            "MINIMAP",
                            theme.typography.bold_font(8.5),
                            Color32::WHITE,
                        );
                    }

                    // Active overlay sample badge at selected anchor
                    let (ax, ay) = if current_pos == "custom" {
                        (
                            (s.gaming_overlay_x.clamp(0, 100) as f32) / 100.0,
                            (s.gaming_overlay_y.clamp(0, 100) as f32) / 100.0,
                        )
                    } else {
                        anchor_slots
                            .iter()
                            .find(|(k, _, _, _, _)| *k == current_pos)
                            .map(|(_, _, _, x, y)| (*x as f32 / 100.0, *y as f32 / 100.0))
                            .unwrap_or((0.06, 0.50))
                    };
                    let opacity = (s.gaming_overlay_opacity.clamp(20, 100) as f32) / 100.0;
                    let scale = (s.gaming_overlay_scale.clamp(75, 200) as f32) / 100.0;
                    let pill_w = (92.0 * scale).clamp(72.0, stage_w - 16.0);
                    let pill_h = (24.0 * scale).clamp(20.0, stage_h * 0.42);
                    let px = (stage_r.left() + stage_r.width() * ax - pill_w * ax)
                        .clamp(stage_r.left() + 8.0, stage_r.right() - pill_w - 8.0);
                    let py = (stage_r.top() + stage_r.height() * ay - pill_h * ay)
                        .clamp(stage_r.top() + 8.0, stage_r.bottom() - pill_h - 8.0);
                    let pill_r = Rect::from_min_size(pos2(px, py), vec2(pill_w, pill_h));
                    ui.painter().rect(
                        pill_r,
                        CornerRadius::same(7),
                        rgb(0x0c1724).gamma_multiply(opacity),
                        Stroke::new(1.2, c.accent.gamma_multiply(opacity)),
                        StrokeKind::Inside,
                    );
                    ui.painter().circle_filled(
                        pos2(pill_r.left() + 12.0, pill_r.center().y),
                        4.0,
                        c.accent.gamma_multiply(opacity),
                    );
                    ui.painter().text(
                        pos2(pill_r.left() + 22.0, pill_r.center().y),
                        Align2::LEFT_CENTER,
                        "Speaking",
                        theme.typography.semibold_font(10.5),
                        Color32::WHITE.gamma_multiply(opacity),
                    );
                }

                ui.add_space(12.0);

                // Clickable 3x3 anchor grid (`arctic-settings.css .ovl-anchor-grid`)
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("Overlay Anchor")
                            .font(theme.typography.semibold_font(theme.typography.sm))
                            .color(c.text),
                    );
                    let friendly = anchor_slots
                        .iter()
                        .find(|(k, _, _, x, y)| slot_matches(k, *x, *y))
                        .map(|(_, lbl, _, _, _)| *lbl)
                        .unwrap_or("Custom");
                    ui.label(
                        egui::RichText::new(friendly)
                            .size(theme.typography.xs)
                            .color(c.accent),
                    );
                    ui.add_space(6.0);

                    let grid_indices: [[Option<usize>; 3]; 3] = [
                        [Some(0), Some(1), Some(2)],
                        [Some(3), None, Some(4)],
                        [Some(5), Some(6), Some(7)],
                    ];
                    egui::Frame::NONE
                        .fill(c.bg)
                        .stroke(c.border_stroke())
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            for row in grid_indices {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                                    for cell in row {
                                        if let Some(slot_idx) = cell {
                                            let (key, _, tip, gx, gy) = anchor_slots[slot_idx];
                                            let selected = slot_matches(key, gx, gy);
                                            let (r, resp) = ui.allocate_exact_size(
                                                vec2(34.0, 24.0),
                                                Sense::click(),
                                            );
                                            resp.widget_info(|| {
                                                WidgetInfo::selected(
                                                    Role::RadioButton,
                                                    true,
                                                    selected,
                                                    tip,
                                                )
                                            });
                                            if ui.is_rect_visible(r) {
                                                let fill = if selected {
                                                    c.accent
                                                } else if resp.hovered() {
                                                    c.bg_hover
                                                } else {
                                                    c.bg_panel
                                                };
                                                let stroke = if selected {
                                                    Stroke::NONE
                                                } else {
                                                    c.border_stroke()
                                                };
                                                ui.painter().rect(
                                                    r,
                                                    CornerRadius::same(4),
                                                    fill,
                                                    stroke,
                                                    StrokeKind::Inside,
                                                );
                                                if resp.has_focus() {
                                                    ui.painter().rect_stroke(
                                                        r.shrink(1.0),
                                                        CornerRadius::same(4),
                                                        Stroke::new(2.0, c.border_accent),
                                                        StrokeKind::Inside,
                                                    );
                                                }
                                            }
                                            if resp
                                                .on_hover_cursor(CursorIcon::PointingHand)
                                                .on_hover_text(tip)
                                                .clicked()
                                            {
                                                s.gaming_overlay_position = key.to_owned();
                                                if key == "custom" {
                                                    s.gaming_overlay_x = gx;
                                                    s.gaming_overlay_y = gy;
                                                }
                                                *dirty = true;
                                            }
                                        } else {
                                            let (r, _) = ui.allocate_exact_size(
                                                vec2(34.0, 24.0),
                                                Sense::hover(),
                                            );
                                            ui.painter().rect_stroke(
                                                r.shrink(2.0),
                                                CornerRadius::same(4),
                                                Stroke::new(1.0, c.border.gamma_multiply(0.45)),
                                                StrokeKind::Inside,
                                            );
                                        }
                                    }
                                });
                            }
                        });
                });
            });
        });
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
    let active_ch_id = state
        .active_server()
        .map(|s| s.active_channel_id)
        .filter(|&id| id > 0)
        .unwrap_or(0);
    let active_ch_name = state
        .active_server()
        .and_then(|s| s.active_channel())
        .map(|ch| sanitize_display_text(&ch.name))
        .unwrap_or_else(|| "Current channel".to_owned());

    let closed = modal_frame(
        ctx,
        theme,
        "admin-modal",
        "Server Administration",
        vec2(920.0, 640.0),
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
                        if tab == AdminTab::ChannelInvites
                            && active_ch_id > 0
                            && state.admin_panel.invite_channel_id != active_ch_id
                        {
                            state.admin_panel.invite_channel_id = active_ch_id;
                            state.admin_panel.invite_url.clear();
                            state.admin_panel.invite_active = false;
                        }
                        actions.push(UiAction::LoadAdminTab(tab));
                    }
                }
            });
            ui.separator();

            let status_reserve = if state.admin_panel.status_message.is_some() {
                28.0
            } else {
                8.0
            };
            let body_h = (ui.available_height() - status_reserve).clamp(120.0, 480.0);

            match state.admin_panel.active_tab {
                AdminTab::Roles => {
                    // 2-column Roles Manager (`roles-ui.js`): left role list, right capability matrix
                    let sel_valid = state
                        .admin_panel
                        .selected_role_id
                        .as_deref()
                        .is_some_and(|id| state.admin_panel.roles.iter().any(|r| r.id == id));
                    if !sel_valid {
                        state.admin_panel.selected_role_id =
                            state.admin_panel.roles.first().map(|r| r.id.clone());
                    }
                    let selected_id = state.admin_panel.selected_role_id.clone();
                    let mut next_selected = selected_id.clone();
                    let mut save_role = None;

                    ui.horizontal_top(|ui| {
                        // Left roles rail
                        egui::Frame::NONE
                            .fill(c.bg_panel)
                            .stroke(c.border_stroke())
                            .corner_radius(CornerRadius::same(theme.radius.md))
                            .inner_margin(egui::Margin::same(8))
                            .show(ui, |ui| {
                                ui.vertical(|ui| {
                                    ui.set_width(220.0);
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "ROLES ({})",
                                            state.admin_panel.roles.len()
                                        ))
                                        .font(theme.typography.semibold_font(10.5))
                                        .color(c.text_faint),
                                    );
                                    ui.add_space(6.0);
                                    ScrollArea::vertical()
                                        .id_salt("admin-roles-list")
                                        .max_height((body_h - 46.0).max(80.0))
                                        .show(ui, |ui| {
                                            for role in &state.admin_panel.roles {
                                                let is_sel = selected_id.as_deref()
                                                    == Some(role.id.as_str());
                                                let safe_name = sanitize_display_text(&role.name);
                                                let dot_col = parse_hex_color(&role.color_hex)
                                                    .unwrap_or(c.accent);
                                                let row_w = ui.available_width().max(140.0);
                                                let (r, resp) = ui.allocate_exact_size(
                                                    vec2(row_w, 34.0),
                                                    Sense::click(),
                                                );
                                                resp.widget_info(|| {
                                                    WidgetInfo::selected(
                                                        Role::ListItem,
                                                        true,
                                                        is_sel,
                                                        &safe_name,
                                                    )
                                                });
                                                if ui.is_rect_visible(r) {
                                                    let fill = if is_sel {
                                                        c.accent_dim
                                                    } else if resp.hovered() {
                                                        c.bg_hover
                                                    } else {
                                                        Color32::TRANSPARENT
                                                    };
                                                    ui.painter().rect_filled(
                                                        r,
                                                        CornerRadius::same(6),
                                                        fill,
                                                    );
                                                    if resp.has_focus() {
                                                        ui.painter().rect_stroke(
                                                            r.shrink(1.0),
                                                            CornerRadius::same(6),
                                                            Stroke::new(2.0, c.border_accent),
                                                            StrokeKind::Inside,
                                                        );
                                                    }
                                                    ui.painter().circle_filled(
                                                        pos2(r.left() + 12.0, r.center().y),
                                                        4.5,
                                                        dot_col,
                                                    );
                                                    ui.painter().text(
                                                        pos2(r.right() - 8.0, r.center().y),
                                                        Align2::RIGHT_CENTER,
                                                        role.member_count.to_string(),
                                                        theme.typography.mono_font(10.5),
                                                        c.text_faint,
                                                    );
                                                    let clip = Rect::from_min_max(
                                                        pos2(r.left() + 24.0, r.top()),
                                                        pos2(r.right() - 32.0, r.bottom()),
                                                    );
                                                    ui.painter().with_clip_rect(clip).text(
                                                        pos2(r.left() + 24.0, r.center().y),
                                                        Align2::LEFT_CENTER,
                                                        &safe_name,
                                                        theme
                                                            .typography
                                                            .semibold_font(theme.typography.sm),
                                                        if is_sel { c.text } else { c.text_dim },
                                                    );
                                                }
                                                if resp
                                                    .on_hover_cursor(CursorIcon::PointingHand)
                                                    .clicked()
                                                {
                                                    next_selected = Some(role.id.clone());
                                                }
                                                ui.add_space(2.0);
                                            }
                                        });
                                });
                            });

                        ui.add_space(10.0);

                        // Right capability matrix for the selected role
                        ScrollArea::vertical()
                            .id_salt("admin-role-caps")
                            .max_height(body_h)
                            .show(ui, |ui| {
                                if let Some(role) = state
                                    .admin_panel
                                    .roles
                                    .iter_mut()
                                    .find(|r| selected_id.as_deref() == Some(r.id.as_str()))
                                {
                                    let safe_role = sanitize_display_text(&role.name);
                                    ui.push_id(&role.id, |ui| {
                                        egui::Frame::NONE
                                            .fill(c.bg_panel)
                                            .stroke(c.border_stroke())
                                            .corner_radius(CornerRadius::same(theme.radius.md))
                                            .inner_margin(egui::Margin::same(14))
                                            .show(ui, |ui| {
                                                ui.vertical(|ui| {
                                                    ui.horizontal(|ui| {
                                                        ui.label(
                                                            egui::RichText::new(&safe_role)
                                                                .font(
                                                                    theme
                                                                        .typography
                                                                        .display_semibold_font(
                                                                            17.0,
                                                                        ),
                                                                )
                                                                .color(c.text),
                                                        );
                                                        badge_pill(
                                                            ui,
                                                            theme,
                                                            &format!(
                                                                "{} members",
                                                                role.member_count
                                                            ),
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
                                                    ui.add_space(8.0);
                                                    ui.separator();
                                                    ui.add_space(6.0);
                                                    for (cap, granted) in &mut role.capabilities {
                                                        ui.horizontal(|ui| {
                                                            ui.label(
                                                                egui::RichText::new(
                                                                    sanitize_display_text(cap),
                                                                )
                                                                .size(theme.typography.sm)
                                                                .color(c.text),
                                                            );
                                                            ui.with_layout(
                                                                egui::Layout::right_to_left(
                                                                    egui::Align::Center,
                                                                ),
                                                                |ui| {
                                                                    toggle_switch(
                                                                        ui, theme, granted, cap,
                                                                    );
                                                                },
                                                            );
                                                        });
                                                        ui.add_space(4.0);
                                                    }
                                                });
                                            });
                                    });
                                } else {
                                    ui.label(
                                        egui::RichText::new("No roles configured on this server.")
                                            .color(c.text_faint),
                                    );
                                }
                            });
                    });

                    state.admin_panel.selected_role_id = next_selected;
                    if let Some((role_id, capabilities)) = save_role {
                        actions.push(UiAction::SaveRolePermissions {
                            role_id,
                            capabilities,
                        });
                    }
                }
                AdminTab::Moderation => {
                    search_input(
                        ui,
                        theme,
                        "admin-ban-filter",
                        &mut state.admin_panel.ban_filter,
                        "Filter bans by user or reason…",
                        "Filter active bans",
                    );
                    ui.add_space(6.0);
                    let bq = state.admin_panel.ban_filter.trim().to_ascii_lowercase();
                    let mut revoke_ban = None;
                    ScrollArea::vertical()
                        .id_salt("admin-bans-scroll")
                        .max_height((body_h - 42.0).max(80.0))
                        .show(ui, |ui| {
                            let mut any = false;
                            for ban in &state.admin_panel.bans {
                                if !bq.is_empty()
                                    && !ban.target_name.to_ascii_lowercase().contains(&bq)
                                    && !ban.reason.to_ascii_lowercase().contains(&bq)
                                {
                                    continue;
                                }
                                any = true;
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(
                                            &ban.target_name,
                                        ))
                                        .strong(),
                                    );
                                    ui.label(sanitize_display_text(&ban.reason));
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(&ban.expires_at))
                                            .size(theme.typography.xs)
                                            .color(c.text_faint),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if button(ui, theme, "Unban", ButtonVariant::Danger)
                                                .clicked()
                                            {
                                                revoke_ban = Some(ban.id.clone());
                                            }
                                        },
                                    );
                                });
                                ui.separator();
                            }
                            if !any {
                                let empty_msg = if state.admin_panel.bans.is_empty() {
                                    "No active bans."
                                } else {
                                    "No bans match your filter."
                                };
                                ui.label(egui::RichText::new(empty_msg).color(c.text_faint));
                            }
                        });
                    if let Some(id) = revoke_ban {
                        actions.push(UiAction::RevokeBan(id));
                    }
                }
                AdminTab::AuditLog => {
                    search_input(
                        ui,
                        theme,
                        "admin-audit-filter",
                        &mut state.admin_panel.audit_filter,
                        "Filter audit log by actor, action, or detail…",
                        "Filter audit log",
                    );
                    ui.add_space(6.0);
                    let aq = state.admin_panel.audit_filter.trim().to_ascii_lowercase();
                    let matching: Vec<usize> = state
                        .admin_panel
                        .audit_entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| {
                            aq.is_empty()
                                || e.actor.to_ascii_lowercase().contains(&aq)
                                || e.action.to_ascii_lowercase().contains(&aq)
                                || e.detail.to_ascii_lowercase().contains(&aq)
                        })
                        .map(|(i, _)| i)
                        .collect();
                    ScrollArea::vertical()
                        .id_salt("admin-audit-scroll")
                        .max_height((body_h - 42.0).max(80.0))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if matching.is_empty() {
                                let empty_msg = if state.admin_panel.audit_entries.is_empty() {
                                    "No audit log entries."
                                } else {
                                    "No audit entries match your filter."
                                };
                                ui.label(egui::RichText::new(empty_msg).color(c.text_faint));
                                return;
                            }
                            for idx in matching {
                                let entry = &state.admin_panel.audit_entries[idx];
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(
                                            &entry.timestamp,
                                        ))
                                        .font(theme.typography.mono_font(theme.typography.xs))
                                        .color(c.text_faint),
                                    );
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(&entry.actor))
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
                        });
                }
                AdminTab::Webhooks => {
                    ScrollArea::vertical()
                        .id_salt("admin-webhooks-scroll")
                        .max_height(body_h)
                        .show(ui, |ui| {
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
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if button(ui, theme, "Revoke", ButtonVariant::Danger)
                                                .clicked()
                                            {
                                                actions
                                                    .push(UiAction::RevokeWebhook(hook.id.clone()));
                                            }
                                        },
                                    );
                                });
                            }
                        });
                }
                AdminTab::ChannelInvites => {
                    // 3 Summary Cards (`midnight.css .access-summary`) + Access kind selector + Copy Link
                    let access_kind = if state.admin_panel.invite_access_kind.is_empty() {
                        "invite-only".to_owned()
                    } else {
                        state.admin_panel.invite_access_kind.clone()
                    };
                    let target_ch_id = if state.admin_panel.invite_channel_id > 0 {
                        state.admin_panel.invite_channel_id
                    } else {
                        active_ch_id
                    };
                    let target_ch_name = state
                        .active_server()
                        .and_then(|s| s.channels.iter().find(|ch| ch.id == target_ch_id))
                        .map(|ch| sanitize_display_text(&ch.name))
                        .unwrap_or_else(|| active_ch_name.clone());
                    let has_link = !state.admin_panel.invite_url.trim().is_empty();
                    let is_active = state.admin_panel.invite_active || has_link;
                    let card_w = ((ui.available_width() - 24.0) / 3.0).max(120.0);
                    ui.horizontal(|ui| {
                        for (title, val, tone_col) in [
                            ("Channel", format!("# {target_ch_name}"), c.text),
                            ("Access Mode", sanitize_display_text(&access_kind), c.online),
                            (
                                "Invite Link",
                                if is_active { "Active" } else { "None" }.to_owned(),
                                if is_active { c.accent } else { c.text_faint },
                            ),
                        ] {
                            egui::Frame::NONE
                                .fill(c.bg_panel)
                                .stroke(c.border_stroke())
                                .corner_radius(CornerRadius::same(theme.radius.md))
                                .inner_margin(egui::Margin::same(12))
                                .show(ui, |ui| {
                                    ui.set_width((card_w - 24.0).max(90.0));
                                    ui.vertical(|ui| {
                                        ui.label(
                                            egui::RichText::new(title)
                                                .size(theme.typography.xs)
                                                .color(c.text_faint),
                                        );
                                        ui.add_space(3.0);
                                        ui.label(
                                            egui::RichText::new(val)
                                                .font(
                                                    theme
                                                        .typography
                                                        .semibold_font(theme.typography.md),
                                                )
                                                .color(tone_col),
                                        );
                                    });
                                });
                        }
                    });
                    ui.add_space(12.0);

                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Access policy:")
                                .size(theme.typography.sm)
                                .color(c.text_dim),
                        );
                        egui::ComboBox::from_id_salt("invite-access-kind")
                            .selected_text(sanitize_display_text(&access_kind))
                            .width(160.0)
                            .show_ui(ui, |ui| {
                                for opt in ["open", "invite-only", "password"] {
                                    if ui.selectable_label(access_kind == opt, opt).clicked() {
                                        state.admin_panel.invite_access_kind = opt.to_owned();
                                    }
                                }
                            });
                    });
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("Channel Invite Link")
                            .strong()
                            .color(c.text),
                    );
                    ui.add_space(4.0);
                    let clean_url = sanitize_display_text(&state.admin_panel.invite_url);
                    let url_hint = if is_active && !has_link {
                        "Active invite link (regenerate to reveal a new URL)"
                    } else {
                        "No active invite link"
                    };
                    ui.horizontal(|ui| {
                        let url_w = (ui.available_width() - 108.0).max(160.0);
                        let mut readonly_slice = clean_url.as_str();
                        let url_resp = ui.add(
                            TextEdit::singleline(&mut readonly_slice)
                                .id_salt("invite-url")
                                .hint_text(url_hint)
                                .desired_width(url_w)
                                .font(theme.typography.mono_font(theme.typography.sm))
                                .text_color(c.text),
                        );
                        url_resp.widget_info(|| {
                            WidgetInfo::labeled(Role::TextInput, true, "Channel invite link")
                        });
                        if button_enabled(
                            ui,
                            theme,
                            "Copy Link",
                            ButtonVariant::Secondary,
                            has_link,
                        )
                        .clicked()
                        {
                            actions.push(UiAction::CopyText(clean_url.clone()));
                        }
                    });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if button(ui, theme, "Regenerate Invite", ButtonVariant::Primary).clicked()
                        {
                            state.admin_panel.invite_channel_id = target_ch_id;
                            state.admin_panel.invite_access_kind = access_kind.clone();
                            actions.push(UiAction::RegenerateChannelInvite {
                                channel_id: target_ch_id,
                                access_kind: access_kind.clone(),
                            });
                        }
                        if button_enabled(
                            ui,
                            theme,
                            "Revoke Invite",
                            ButtonVariant::Danger,
                            is_active,
                        )
                        .clicked()
                        {
                            state.admin_panel.invite_channel_id = target_ch_id;
                            actions.push(UiAction::RevokeChannelInvite {
                                channel_id: target_ch_id,
                            });
                        }
                    });
                }
            }

            if let Some(status) = &state.admin_panel.status_message {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(sanitize_display_text(status))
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

/// 2-Column Unified Search (`midnight.css .search-workspace`):
/// 5 scope tabs (`All`, `Messages`, `Files`, `Members`, `Channels`) + right Context Preview Pane.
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
        vec2(960.0, 600.0),
        |ui| {
            // 5 Scope tabs (`All` / `Messages` / `Files` / `Members` / `Channels`)
            ui.horizontal(|ui| {
                for &scope in SearchScopeTab::ALL {
                    let active = state.unified_search.scope_tab == scope;
                    if button(
                        ui,
                        theme,
                        scope.label(),
                        if active {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Ghost
                        },
                    )
                    .clicked()
                    {
                        state.unified_search.scope_tab = scope;
                    }
                }
            });
            ui.add_space(6.0);

            search_input(
                ui,
                theme,
                "unified-search-query",
                &mut state.unified_search.query,
                "Search across channels and direct messages…",
                "Unified search query",
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label("Author:");
                text_input_with_width(
                    ui,
                    theme,
                    "unified-search-author",
                    &mut state.unified_search.author_filter,
                    "Any author",
                    false,
                    "Author filter",
                    160.0,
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
            let scope_tab = state.unified_search.scope_tab;

            #[derive(Clone)]
            enum SearchRowItem {
                Message {
                    hit_idx: usize,
                },
                File {
                    id: String,
                    name: String,
                    size_bytes: u64,
                    encrypted: bool,
                },
                Member {
                    uid: String,
                    name: String,
                    status_label: String,
                    role_name: Option<String>,
                },
                Channel {
                    id: i64,
                    name: String,
                    topic: String,
                    user_count: u32,
                },
            }

            let mut results: Vec<SearchRowItem> = Vec::new();
            let include_messages =
                matches!(scope_tab, SearchScopeTab::All | SearchScopeTab::Messages);
            let include_files = matches!(scope_tab, SearchScopeTab::All | SearchScopeTab::Files);
            let include_members = matches!(scope_tab, SearchScopeTab::Members);
            let include_channels = matches!(scope_tab, SearchScopeTab::Channels);

            if include_messages || scope_tab == SearchScopeTab::Files {
                for (i, hit) in state.unified_search.hits.iter().enumerate() {
                    if state.unified_search.has_attachment && !hit.has_attachment {
                        continue;
                    }
                    if scope_tab == SearchScopeTab::Files && !hit.has_attachment {
                        continue;
                    }
                    if let Some(cid) = ch_filter
                        && hit.channel_id != cid
                    {
                        continue;
                    }
                    if !q.is_empty()
                        && !hit.snippet.to_ascii_lowercase().contains(&q)
                        && !hit.author_name.to_ascii_lowercase().contains(&q)
                        && !hit.channel_name.to_ascii_lowercase().contains(&q)
                    {
                        continue;
                    }
                    if !author_q.is_empty()
                        && !hit.author_name.to_ascii_lowercase().contains(&author_q)
                    {
                        continue;
                    }
                    results.push(SearchRowItem::Message { hit_idx: i });
                }
            }
            if include_files && let Some(srv) = state.active_server() {
                for m in &srv.messages {
                    for f in &m.attachments {
                        if !q.is_empty() && !f.file_name.to_ascii_lowercase().contains(&q) {
                            continue;
                        }
                        results.push(SearchRowItem::File {
                            id: f.id.clone(),
                            name: f.file_name.clone(),
                            size_bytes: f.size_bytes,
                            encrypted: f.encrypted,
                        });
                    }
                }
            }
            if include_members && let Some(srv) = state.active_server() {
                for m in &srv.members {
                    let match_q = q.is_empty()
                        || m.nickname.to_ascii_lowercase().contains(&q)
                        || m.unique_id.to_ascii_lowercase().contains(&q);
                    let match_author =
                        author_q.is_empty() || m.nickname.to_ascii_lowercase().contains(&author_q);
                    if !match_q || !match_author {
                        continue;
                    }
                    results.push(SearchRowItem::Member {
                        uid: m.unique_id.clone(),
                        name: m.nickname.clone(),
                        status_label: format!("{:?}", m.presence),
                        role_name: (!m.role_name.is_empty()).then(|| m.role_name.clone()),
                    });
                }
            }
            if include_channels && let Some(srv) = state.active_server() {
                for ch in &srv.channels {
                    if let Some(cid) = ch_filter
                        && ch.id != cid
                    {
                        continue;
                    }
                    if !q.is_empty()
                        && !ch.name.to_ascii_lowercase().contains(&q)
                        && !ch.topic.to_ascii_lowercase().contains(&q)
                    {
                        continue;
                    }
                    let voice_count = srv
                        .members
                        .iter()
                        .filter(|m| m.voice_channel_id == ch.id)
                        .count() as u32;
                    results.push(SearchRowItem::Channel {
                        id: ch.id,
                        name: ch.name.clone(),
                        topic: ch.topic.clone(),
                        user_count: voice_count,
                    });
                }
            }

            if results.is_empty() {
                state.unified_search.selected_hit = None;
            } else {
                let sel = state.unified_search.selected_hit.unwrap_or(0);
                state.unified_search.selected_hit = Some(sel.min(results.len() - 1));
            }

            let mut jump = None;
            let mut open_file: Option<String> = None;
            let mut open_member_dm: Option<String> = None;
            let mut select_channel: Option<i64> = None;
            let mut next_selected = state.unified_search.selected_hit;
            let avail_w = ui.available_width().max(320.0);
            let col_h = ui.available_height().clamp(120.0, 390.0);
            let show_preview = avail_w >= 620.0;
            let left_w = if show_preview {
                (avail_w * 0.56).max(260.0)
            } else {
                avail_w
            };
            let right_w = (avail_w - left_w - 14.0).max(180.0);

            ui.horizontal_top(|ui| {
                // Left column: results list (non-overlapping click selection + action button)
                ui.allocate_ui(vec2(left_w, col_h), |ui| {
                    ScrollArea::vertical()
                        .id_salt("unified-search-hits")
                        .max_height(col_h)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if results.is_empty() {
                                ui.add_space(16.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "No matching {} results.",
                                        scope_tab.label().to_ascii_lowercase()
                                    ))
                                    .size(theme.typography.sm)
                                    .color(c.text_faint),
                                );
                                return;
                            }
                            for (pos, item) in results.iter().enumerate() {
                                let is_sel = next_selected == Some(pos);
                                egui::Frame::NONE
                                    .fill(if is_sel { c.accent_dim } else { c.bg_panel })
                                    .stroke(if is_sel {
                                        c.accent_stroke()
                                    } else {
                                        c.border_stroke()
                                    })
                                    .corner_radius(CornerRadius::same(theme.radius.md))
                                    .inner_margin(egui::Margin::same(10))
                                    .show(ui, |ui| match item {
                                        SearchRowItem::Message { hit_idx } => {
                                            let hit = &state.unified_search.hits[*hit_idx];
                                            ui.horizontal(|ui| {
                                                badge_pill(
                                                    ui,
                                                    theme,
                                                    &format!(
                                                        "#{}",
                                                        sanitize_display_text(&hit.channel_name)
                                                    ),
                                                    BadgeTone::Neutral,
                                                );
                                                ui.label(
                                                    egui::RichText::new(sanitize_display_text(
                                                        &hit.author_name,
                                                    ))
                                                    .strong(),
                                                );
                                                ui.label(
                                                    egui::RichText::new(sanitize_display_text(
                                                        &hit.timestamp,
                                                    ))
                                                    .font(
                                                        theme
                                                            .typography
                                                            .mono_font(theme.typography.xs),
                                                    )
                                                    .color(c.text_faint),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if button(
                                                            ui,
                                                            theme,
                                                            "Jump",
                                                            ButtonVariant::Secondary,
                                                        )
                                                        .clicked()
                                                        {
                                                            jump = Some((
                                                                hit.channel_id,
                                                                hit.message_id,
                                                            ));
                                                        }
                                                    },
                                                );
                                            });
                                            let snippet = sanitize_display_text(&hit.snippet);
                                            let sel_resp = ui
                                                .add(
                                                    egui::Label::new(snippet.clone())
                                                        .wrap()
                                                        .sense(Sense::click()),
                                                )
                                                .on_hover_cursor(CursorIcon::PointingHand);
                                            sel_resp.widget_info(|| {
                                                WidgetInfo::selected(
                                                    Role::ListItem,
                                                    true,
                                                    is_sel,
                                                    &snippet,
                                                )
                                            });
                                            if sel_resp.clicked() {
                                                next_selected = Some(pos);
                                            }
                                        }
                                        SearchRowItem::File {
                                            id,
                                            name,
                                            size_bytes,
                                            encrypted,
                                        } => {
                                            let safe_name = sanitize_display_text(name);
                                            ui.horizontal(|ui| {
                                                badge_pill(ui, theme, "File", BadgeTone::Accent);
                                                let lbl = ui
                                                    .add(
                                                        egui::Label::new(
                                                            egui::RichText::new(&safe_name)
                                                                .strong(),
                                                        )
                                                        .sense(Sense::click()),
                                                    )
                                                    .on_hover_cursor(CursorIcon::PointingHand);
                                                if lbl.clicked() {
                                                    next_selected = Some(pos);
                                                }
                                                if *encrypted {
                                                    badge_pill(
                                                        ui,
                                                        theme,
                                                        "E2EE",
                                                        BadgeTone::Success,
                                                    );
                                                }
                                                ui.label(
                                                    egui::RichText::new(format_bytes_human(
                                                        *size_bytes as f64,
                                                    ))
                                                    .font(
                                                        theme
                                                            .typography
                                                            .mono_font(theme.typography.xs),
                                                    )
                                                    .color(c.text_faint),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if button(
                                                            ui,
                                                            theme,
                                                            "Open",
                                                            ButtonVariant::Secondary,
                                                        )
                                                        .clicked()
                                                        {
                                                            open_file = Some(id.clone());
                                                        }
                                                    },
                                                );
                                            });
                                        }
                                        SearchRowItem::Member {
                                            uid,
                                            name,
                                            status_label,
                                            role_name,
                                        } => {
                                            let safe_name = sanitize_display_text(name);
                                            ui.horizontal(|ui| {
                                                let lbl = ui
                                                    .add(
                                                        egui::Label::new(
                                                            egui::RichText::new(&safe_name)
                                                                .strong(),
                                                        )
                                                        .sense(Sense::click()),
                                                    )
                                                    .on_hover_cursor(CursorIcon::PointingHand);
                                                if lbl.clicked() {
                                                    next_selected = Some(pos);
                                                }
                                                badge_pill(
                                                    ui,
                                                    theme,
                                                    status_label,
                                                    BadgeTone::Neutral,
                                                );
                                                if let Some(rn) = role_name {
                                                    badge_pill(
                                                        ui,
                                                        theme,
                                                        &sanitize_display_text(rn),
                                                        BadgeTone::Accent,
                                                    );
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if button(
                                                            ui,
                                                            theme,
                                                            "Message",
                                                            ButtonVariant::Secondary,
                                                        )
                                                        .clicked()
                                                        {
                                                            open_member_dm = Some(uid.clone());
                                                        }
                                                    },
                                                );
                                            });
                                        }
                                        SearchRowItem::Channel {
                                            id,
                                            name,
                                            topic,
                                            user_count,
                                        } => {
                                            let safe_name = sanitize_display_text(name);
                                            ui.horizontal(|ui| {
                                                let lbl = ui
                                                    .add(
                                                        egui::Label::new(
                                                            egui::RichText::new(format!(
                                                                "# {safe_name}"
                                                            ))
                                                            .strong(),
                                                        )
                                                        .sense(Sense::click()),
                                                    )
                                                    .on_hover_cursor(CursorIcon::PointingHand);
                                                if lbl.clicked() {
                                                    next_selected = Some(pos);
                                                }
                                                if *user_count > 0 {
                                                    badge_pill(
                                                        ui,
                                                        theme,
                                                        &format!("{user_count} in voice"),
                                                        BadgeTone::Success,
                                                    );
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if button(
                                                            ui,
                                                            theme,
                                                            "Open",
                                                            ButtonVariant::Secondary,
                                                        )
                                                        .clicked()
                                                        {
                                                            select_channel = Some(*id);
                                                        }
                                                    },
                                                );
                                            });
                                            if !topic.is_empty() {
                                                ui.label(
                                                    egui::RichText::new(sanitize_display_text(
                                                        topic,
                                                    ))
                                                    .size(theme.typography.xs)
                                                    .color(c.text_faint),
                                                );
                                            }
                                        }
                                    });
                                ui.add_space(4.0);
                            }
                        });
                });

                // Right column: bounded scrollable Context Preview Pane (`midnight.css .search-workspace`)
                if show_preview {
                    ui.add_space(10.0);
                    egui::Frame::NONE
                        .fill(c.bg_panel)
                        .stroke(c.border_stroke())
                        .corner_radius(CornerRadius::same(theme.radius.md))
                        .inner_margin(egui::Margin::same(14))
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                let inner_w = (right_w - 28.0).max(160.0);
                                let inner_h = (col_h - 28.0).max(96.0);
                                ui.set_min_width(inner_w);
                                ui.set_max_width(inner_w);
                                ui.label(
                                    egui::RichText::new("CONTEXT PREVIEW")
                                        .font(theme.typography.semibold_font(10.5))
                                        .extra_letter_spacing(1.0)
                                        .color(c.text_faint),
                                );
                                ui.add_space(8.0);
                                ScrollArea::vertical()
                                    .id_salt("unified-search-preview")
                                    .max_height((inner_h - 28.0).max(64.0))
                                    .show(ui, |ui| {
                                        match next_selected.and_then(|p| results.get(p)) {
                                            Some(SearchRowItem::Message { hit_idx }) => {
                                                let hit = &state.unified_search.hits[*hit_idx];
                                                ui.horizontal(|ui| {
                                                    badge_pill(
                                                        ui,
                                                        theme,
                                                        &format!(
                                                            "#{}",
                                                            sanitize_display_text(
                                                                &hit.channel_name
                                                            )
                                                        ),
                                                        BadgeTone::Accent,
                                                    );
                                                    if hit.has_attachment {
                                                        badge_pill(
                                                            ui,
                                                            theme,
                                                            "Attachment",
                                                            BadgeTone::Neutral,
                                                        );
                                                    }
                                                });
                                                ui.add_space(6.0);
                                                ui.label(
                                                    egui::RichText::new(sanitize_display_text(
                                                        &hit.author_name,
                                                    ))
                                                    .font(
                                                        theme
                                                            .typography
                                                            .semibold_font(theme.typography.md),
                                                    )
                                                    .color(c.text),
                                                );
                                                ui.label(
                                                    egui::RichText::new(sanitize_display_text(
                                                        &hit.timestamp,
                                                    ))
                                                    .font(
                                                        theme
                                                            .typography
                                                            .mono_font(theme.typography.xs),
                                                    )
                                                    .color(c.text_faint),
                                                );
                                                ui.add_space(10.0);
                                                ui.separator();
                                                ui.add_space(8.0);
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(
                                                            sanitize_multiline_text(&hit.snippet),
                                                        )
                                                        .size(theme.typography.body)
                                                        .color(c.text),
                                                    )
                                                    .wrap()
                                                    .selectable(true),
                                                );
                                                ui.add_space(14.0);
                                                if button(
                                                    ui,
                                                    theme,
                                                    "Jump to message",
                                                    ButtonVariant::Primary,
                                                )
                                                .clicked()
                                                {
                                                    jump = Some((hit.channel_id, hit.message_id));
                                                }
                                            }
                                            Some(SearchRowItem::File {
                                                id,
                                                name,
                                                size_bytes,
                                                encrypted,
                                            }) => {
                                                ui.label(
                                                    egui::RichText::new(sanitize_display_text(
                                                        name,
                                                    ))
                                                    .font(
                                                        theme
                                                            .typography
                                                            .semibold_font(theme.typography.md),
                                                    )
                                                    .color(c.text),
                                                );
                                                ui.add_space(4.0);
                                                ui.label(
                                                    egui::RichText::new(format_bytes_human(
                                                        *size_bytes as f64,
                                                    ))
                                                    .font(
                                                        theme
                                                            .typography
                                                            .mono_font(theme.typography.xs),
                                                    )
                                                    .color(c.text_faint),
                                                );
                                                if *encrypted {
                                                    ui.add_space(6.0);
                                                    badge_pill(
                                                        ui,
                                                        theme,
                                                        "End-to-end encrypted",
                                                        BadgeTone::Success,
                                                    );
                                                }
                                                ui.add_space(12.0);
                                                if button(
                                                    ui,
                                                    theme,
                                                    "Open attachment",
                                                    ButtonVariant::Primary,
                                                )
                                                .clicked()
                                                {
                                                    open_file = Some(id.clone());
                                                }
                                            }
                                            Some(SearchRowItem::Member {
                                                uid,
                                                name,
                                                status_label,
                                                role_name,
                                            }) => {
                                                ui.label(
                                                    egui::RichText::new(sanitize_display_text(
                                                        name,
                                                    ))
                                                    .font(
                                                        theme
                                                            .typography
                                                            .semibold_font(theme.typography.md),
                                                    )
                                                    .color(c.text),
                                                );
                                                ui.add_space(4.0);
                                                ui.horizontal(|ui| {
                                                    badge_pill(
                                                        ui,
                                                        theme,
                                                        status_label,
                                                        BadgeTone::Neutral,
                                                    );
                                                    if let Some(rn) = role_name {
                                                        badge_pill(
                                                            ui,
                                                            theme,
                                                            &sanitize_display_text(rn),
                                                            BadgeTone::Accent,
                                                        );
                                                    }
                                                });
                                                ui.add_space(12.0);
                                                if button(
                                                    ui,
                                                    theme,
                                                    "Open Direct Message",
                                                    ButtonVariant::Primary,
                                                )
                                                .clicked()
                                                {
                                                    open_member_dm = Some(uid.clone());
                                                }
                                            }
                                            Some(SearchRowItem::Channel {
                                                id,
                                                name,
                                                topic,
                                                user_count,
                                            }) => {
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "# {}",
                                                        sanitize_display_text(name)
                                                    ))
                                                    .font(
                                                        theme
                                                            .typography
                                                            .semibold_font(theme.typography.md),
                                                    )
                                                    .color(c.text),
                                                );
                                                if !topic.is_empty() {
                                                    ui.add_space(6.0);
                                                    ui.label(
                                                        egui::RichText::new(sanitize_display_text(
                                                            topic,
                                                        ))
                                                        .size(theme.typography.sm)
                                                        .color(c.text_dim),
                                                    );
                                                }
                                                ui.add_space(4.0);
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "{user_count} active in voice"
                                                    ))
                                                    .size(theme.typography.xs)
                                                    .color(c.text_faint),
                                                );
                                                ui.add_space(12.0);
                                                if button(
                                                    ui,
                                                    theme,
                                                    "Switch to channel",
                                                    ButtonVariant::Primary,
                                                )
                                                .clicked()
                                                {
                                                    select_channel = Some(*id);
                                                }
                                            }
                                            None => {
                                                ui.label(
                                                egui::RichText::new(
                                                    "Select a search result to inspect context.",
                                                )
                                                .size(theme.typography.sm)
                                                .color(c.text_faint),
                                            );
                                            }
                                        }
                                    });
                            });
                        });
                }
            });

            state.unified_search.selected_hit = next_selected;
            if let Some((channel_id, message_id)) = jump {
                state.dialog = DialogState::None;
                actions.push(UiAction::JumpToSearchHit {
                    channel_id,
                    message_id,
                });
            } else if let Some(att_id) = open_file {
                state.dialog = DialogState::None;
                actions.push(UiAction::OpenAttachment(att_id));
            } else if let Some(uid) = open_member_dm {
                state.dialog = DialogState::None;
                actions.push(UiAction::OpenMemberDm(uid));
            } else if let Some(ch_id) = select_channel {
                if let Some(srv) = state.active_server_mut() {
                    srv.active_channel_id = ch_id;
                    srv.center_mode = CenterViewMode::ChannelChat;
                }
                state.dialog = DialogState::None;
                actions.push(UiAction::SelectChannel(ch_id));
            }
        },
    );

    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}

/// Spotlight `Ctrl+K` Quick Switcher (`480px`) with keyboard `ArrowUp`/`ArrowDown`/`Enter`
/// navigation, right-aligned kind hints, auto-focus on open, and help footer.
fn render_quick_switcher_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    mut query: String,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let sel_id = Id::unique("qs-selected-index");
    let open_pass_id = Id::unique("qs-last-open-pass");
    let pass = ctx.cumulative_pass_nr();
    let just_opened = ctx.data_mut(|d| {
        let prev = d.get_temp::<u64>(open_pass_id).unwrap_or(0);
        let opened = prev == 0 || pass.saturating_sub(prev) > 2;
        d.insert_temp(open_pass_id, pass);
        if opened {
            d.insert_temp(sel_id, 0usize);
        }
        opened
    });

    let closed = modal_frame(
        ctx,
        theme,
        "quick-switcher-modal",
        "Quick Switcher",
        vec2(480.0, 440.0),
        |ui| {
            // Consume ArrowUp / ArrowDown / Enter BEFORE search_input so focused TextEdit
            // does not steal vertical arrow keys or surrender focus on Enter.
            let (up, down, enter) = ui.input_mut(|i| {
                (
                    i.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
                    i.consume_key(egui::Modifiers::NONE, Key::ArrowDown),
                    i.consume_key(egui::Modifiers::NONE, Key::Enter),
                )
            });

            let search_resp = search_input(
                ui,
                theme,
                "qs-input",
                &mut query,
                "Jump to a channel, DM, or settings page…",
                "Quick switcher query",
            );
            if just_opened {
                search_resp.request_focus();
            }
            ui.add_space(8.0);
            let needle = query.trim().to_ascii_lowercase();

            #[derive(Clone)]
            enum QuickTarget {
                Channel(i64),
                Dm(String),
                Settings(SettingsTab),
            }

            let mut items: Vec<(String, &'static str, QuickTarget)> = Vec::new();
            if let Some(srv) = state.active_server() {
                for ch in &srv.channels {
                    if !needle.is_empty() && !ch.name.to_ascii_lowercase().contains(&needle) {
                        continue;
                    }
                    let label = format!("# {}", sanitize_display_text(&ch.name));
                    items.push((label, "Channel", QuickTarget::Channel(ch.id)));
                }
                for dm in &srv.dm_conversations {
                    if !needle.is_empty() && !dm.title.to_ascii_lowercase().contains(&needle) {
                        continue;
                    }
                    let label = format!("DM: {}", sanitize_display_text(&dm.title));
                    items.push((label, "DM", QuickTarget::Dm(dm.id.clone())));
                }
            }
            for &tab in SettingsTab::ALL {
                if !needle.is_empty() && !tab.label().to_ascii_lowercase().contains(&needle) {
                    continue;
                }
                let label = format!("Settings: {}", tab.label());
                items.push((label, "Settings", QuickTarget::Settings(tab)));
            }

            let mut selected_idx = if search_resp.changed() {
                0
            } else {
                ui.ctx().data(|d| d.get_temp::<usize>(sel_id).unwrap_or(0))
            };
            if items.is_empty() {
                selected_idx = 0;
            } else {
                selected_idx = selected_idx.min(items.len() - 1);
                if up {
                    selected_idx = selected_idx.saturating_sub(1);
                } else if down {
                    selected_idx = (selected_idx + 1).min(items.len() - 1);
                }
            }
            ui.ctx().data_mut(|d| d.insert_temp(sel_id, selected_idx));

            let mut chosen: Option<QuickTarget> = if enter && !items.is_empty() {
                Some(items[selected_idx].2.clone())
            } else {
                None
            };

            let pointer_moved = ui.input(|i| i.pointer.delta() != Vec2::ZERO);
            let list_h = (ui.available_height() - 34.0).clamp(96.0, 276.0);
            ScrollArea::vertical()
                .id_salt("qs-results")
                .max_height(list_h)
                .show(ui, |ui| {
                    for (idx, (label, kind, target)) in items.iter().enumerate() {
                        let is_sel = idx == selected_idx;
                        let w = ui.available_width().max(180.0);
                        let (r, resp) = ui.allocate_exact_size(vec2(w, 32.0), Sense::click());
                        resp.widget_info(|| {
                            WidgetInfo::selected(Role::Button, true, is_sel, label)
                        });
                        if is_sel && (up || down) {
                            ui.scroll_to_rect(r, None);
                        }
                        if ui.is_rect_visible(r) {
                            let fill = if is_sel {
                                c.accent_dim
                            } else if resp.hovered() {
                                c.bg_hover
                            } else {
                                Color32::TRANSPARENT
                            };
                            ui.painter().rect_filled(r, CornerRadius::same(6), fill);
                            if resp.has_focus() {
                                ui.painter().rect_stroke(
                                    r.shrink(1.0),
                                    CornerRadius::same(6),
                                    Stroke::new(2.0, c.border_accent),
                                    StrokeKind::Inside,
                                );
                            }
                            ui.painter().text(
                                pos2(r.right() - 10.0, r.center().y),
                                Align2::RIGHT_CENTER,
                                *kind,
                                theme.typography.mono_font(10.5),
                                c.text_faint,
                            );
                            let clip = Rect::from_min_max(
                                pos2(r.left() + 10.0, r.top()),
                                pos2(r.right() - 68.0, r.bottom()),
                            );
                            ui.painter().with_clip_rect(clip).text(
                                pos2(r.left() + 10.0, r.center().y),
                                Align2::LEFT_CENTER,
                                label,
                                if is_sel {
                                    theme.typography.semibold_font(theme.typography.sm)
                                } else {
                                    theme.typography.body_font(theme.typography.sm)
                                },
                                if is_sel { c.text } else { c.text_dim },
                            );
                        }
                        if resp.hovered() && pointer_moved {
                            ui.ctx().data_mut(|d| d.insert_temp(sel_id, idx));
                        }
                        if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                            chosen = Some(target.clone());
                        }
                    }
                    if items.is_empty() {
                        ui.label(
                            egui::RichText::new("No matching channels, DMs, or settings.")
                                .size(theme.typography.sm)
                                .color(c.text_faint),
                        );
                    }
                });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("Up/Down Navigate · Enter Open · Esc Close")
                    .font(theme.typography.mono_font(10.5))
                    .color(c.text_faint),
            );

            match chosen {
                Some(QuickTarget::Channel(ch_id)) => {
                    ui.ctx().data_mut(|d| d.insert_temp(sel_id, 0usize));
                    if let Some(srv) = state.active_server_mut() {
                        srv.active_channel_id = ch_id;
                        srv.selected_member_uid = None;
                        srv.active_thread_msg_id = None;
                        if matches!(
                            srv.center_mode,
                            CenterViewMode::DirectMessages | CenterViewMode::Stage
                        ) {
                            srv.center_mode = CenterViewMode::ChannelChat;
                        }
                    }
                    actions.push(UiAction::SelectChannel(ch_id));
                    state.dialog = DialogState::None;
                }
                Some(QuickTarget::Dm(dm_id)) => {
                    ui.ctx().data_mut(|d| d.insert_temp(sel_id, 0usize));
                    if let Some(srv) = state.active_server_mut() {
                        srv.active_dm_id = Some(dm_id.clone());
                        srv.active_thread_msg_id = None;
                        srv.center_mode = CenterViewMode::DirectMessages;
                    }
                    actions.push(UiAction::SelectDmConversation(dm_id));
                    state.dialog = DialogState::None;
                }
                Some(QuickTarget::Settings(tab)) => {
                    ui.ctx().data_mut(|d| d.insert_temp(sel_id, 0usize));
                    actions.push(UiAction::OpenSettings(tab));
                    state.dialog = DialogState::None;
                }
                None => {
                    state.dialog = DialogState::QuickSwitcher { query };
                }
            }
        },
    );

    if closed {
        ctx.data_mut(|d| d.insert_temp(sel_id, 0usize));
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}

/// Activity / Notifications Center modal (`DialogState::Notifications`).
fn render_notifications_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let closed = modal_frame(
        ctx,
        theme,
        "notifications-modal",
        "Activity & Notifications",
        vec2(480.0, 440.0),
        |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("{} notifications", state.notifications.len()))
                        .size(theme.typography.sm)
                        .color(c.text_dim),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !state.notifications.is_empty()
                        && button(ui, theme, "Clear All", ButtonVariant::Ghost).clicked()
                    {
                        state.notifications.clear();
                        state.unread_notifications = 0;
                        actions.push(UiAction::ClearNotifications);
                    }
                });
            });
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);

            let list_h = ui.available_height().clamp(96.0, 320.0);
            ScrollArea::vertical()
                .id_salt("notifications-center-scroll")
                .max_height(list_h)
                .show(ui, |ui| {
                    if state.notifications.is_empty() {
                        ui.vertical_centered(|ui| {
                            ui.add_space(36.0);
                            ui.label(
                                egui::RichText::new("All caught up — no recent notifications.")
                                    .size(theme.typography.sm)
                                    .color(c.text_faint),
                            );
                        });
                        return;
                    }
                    for item in &state.notifications {
                        egui::Frame::NONE
                            .fill(if item.unread {
                                c.bg_panel.blend(c.accent.gamma_multiply(0.08))
                            } else {
                                c.bg_panel
                            })
                            .stroke(if item.unread {
                                c.accent_stroke()
                            } else {
                                c.border_stroke()
                            })
                            .corner_radius(CornerRadius::same(theme.radius.md))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    if item.unread {
                                        badge_pill(ui, theme, "New", BadgeTone::Accent);
                                    }
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(&item.title))
                                            .strong()
                                            .color(c.text),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                egui::RichText::new(sanitize_display_text(
                                                    &item.timestamp,
                                                ))
                                                .font(theme.typography.mono_font(10.5))
                                                .color(c.text_faint),
                                            );
                                        },
                                    );
                                });
                                ui.label(
                                    egui::RichText::new(sanitize_display_text(&item.body))
                                        .size(theme.typography.sm)
                                        .color(c.text_dim),
                                );
                            });
                        ui.add_space(6.0);
                    }
                });
        },
    );

    if closed {
        for n in &mut state.notifications {
            n.unread = false;
        }
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}

/// Cross-platform deterministic 64-bit FNV-1a hash for Safety Number visual fingerprints.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// SplitMix64 mixing function for uniform per-cell QR grid bits without banding.
fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// E2EE Safety Number & deterministic 21x21 QR verification modal (`DialogState::SafetyNumber`).
#[allow(clippy::too_many_arguments)]
fn render_safety_number_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    peer_name: &str,
    fingerprint: &str,
    verified: bool,
    target: &SafetyNumberTarget,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_peer = sanitize_display_text(peer_name);
    let safe_fp = sanitize_display_text(fingerprint);
    let return_to_settings = matches!(
        target,
        SafetyNumberTarget::Device {
            return_to_settings: true,
            ..
        }
    );
    let closed = modal_frame(
        ctx,
        theme,
        "safety-number-modal",
        "E2EE Safety Number",
        vec2(460.0, 480.0),
        |ui| {
            ui.vertical_centered(|ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(&safe_peer)
                            .font(theme.typography.display_semibold_font(17.0))
                            .color(c.text),
                    );
                    badge_pill(
                        ui,
                        theme,
                        if verified { "Verified" } else { "Unverified" },
                        if verified {
                            BadgeTone::Success
                        } else {
                            BadgeTone::Warn
                        },
                    );
                });
                ui.add_space(10.0);

                // Deterministic 21x21 QR-style visual verification grid (FNV-1a + SplitMix64)
                let qr_sz = 168.0;
                let (qr_r, _) = ui.allocate_exact_size(vec2(qr_sz, qr_sz), Sense::hover());
                if ui.is_rect_visible(qr_r) {
                    ui.painter()
                        .rect_filled(qr_r, CornerRadius::same(10), Color32::WHITE);
                    let inner = qr_r.shrink(12.0);
                    let cells = 21usize;
                    let cell = inner.width() / cells as f32;
                    let seed = fnv1a_64(safe_fp.as_bytes());
                    let is_finder = |x: usize, y: usize| -> Option<bool> {
                        let check_box = |ox: usize, oy: usize| -> Option<bool> {
                            if x >= ox && x < ox + 7 && y >= oy && y < oy + 7 {
                                let lx = x - ox;
                                let ly = y - oy;
                                let border = lx == 0 || lx == 6 || ly == 0 || ly == 6;
                                let core = (2..=4).contains(&lx) && (2..=4).contains(&ly);
                                Some(border || core)
                            } else {
                                None
                            }
                        };
                        check_box(0, 0)
                            .or_else(|| check_box(cells - 7, 0))
                            .or_else(|| check_box(0, cells - 7))
                    };
                    for y in 0..cells {
                        for x in 0..cells {
                            let on = match is_finder(x, y) {
                                Some(v) => v,
                                None => {
                                    let idx = (y * cells + x) as u64;
                                    splitmix64(seed ^ idx.wrapping_mul(0x9e37_79b9_7f4a_7c15)) & 1
                                        == 1
                                }
                            };
                            if on {
                                let cr = Rect::from_min_size(
                                    pos2(
                                        inner.left() + x as f32 * cell,
                                        inner.top() + y as f32 * cell,
                                    ),
                                    Vec2::splat(cell),
                                );
                                ui.painter()
                                    .rect_filled(cr, CornerRadius::ZERO, rgb(0x09131d));
                            }
                        }
                    }
                }

                ui.add_space(12.0);
                egui::Frame::NONE
                    .fill(c.bg_panel)
                    .stroke(c.border_stroke())
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&safe_fp)
                                    .font(theme.typography.mono_font(theme.typography.sm))
                                    .color(c.accent),
                            )
                            .wrap()
                            .selectable(true),
                        );
                    });

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if button(ui, theme, "Copy Fingerprint", ButtonVariant::Secondary).clicked() {
                        actions.push(UiAction::CopyText(safe_fp.clone()));
                    }
                    if !verified
                        && button(ui, theme, "Mark Verified", ButtonVariant::Primary).clicked()
                    {
                        match target {
                            SafetyNumberTarget::Call => {
                                actions.push(UiAction::VerifyCallSafetyNumber);
                                state.dialog = DialogState::None;
                            }
                            SafetyNumberTarget::Device {
                                device_id,
                                return_to_settings,
                            } => {
                                for dev in &mut state.settings_draft.linked_devices {
                                    if dev.device_id == *device_id {
                                        dev.verified = true;
                                    }
                                }
                                actions.push(UiAction::VerifyDeviceSafetyNumber {
                                    device_id: device_id.clone(),
                                    fingerprint: safe_fp.clone(),
                                });
                                state.dialog = if *return_to_settings {
                                    DialogState::Settings
                                } else {
                                    DialogState::None
                                };
                            }
                        }
                    }
                });
            });
        },
    );

    if closed {
        state.dialog = if return_to_settings {
            DialogState::Settings
        } else {
            DialogState::None
        };
        if !return_to_settings {
            actions.push(UiAction::CloseDialog);
        }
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
    for step in (0..24).rev() {
        let frac = (step as f32 + 1.0) / 24.0;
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
        state.updater.auto_install_secs = None;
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
    let server_ver = state
        .active_server()
        .map(|s| sanitize_display_text(&s.server_version))
        .filter(|v| !v.is_empty());
    let closed = modal_frame(
        ctx,
        theme,
        "about-modal",
        "About noXa",
        vec2(460.0, 290.0),
        |ui| {
            ui.horizontal(|ui| {
                let (logo_r, _) = ui.allocate_exact_size(vec2(42.0, 42.0), Sense::hover());
                paint_noxa_logo_image(ui, logo_r, theme.colors.accent);
                ui.add_space(10.0);
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("noXa Desktop")
                            .font(theme.typography.semibold_font(theme.typography.lg))
                            .color(theme.colors.text),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "Client version {}",
                            env!("CARGO_PKG_VERSION")
                        ))
                        .size(theme.typography.sm)
                        .color(theme.colors.text_dim),
                    );
                });
            });
            ui.add_space(8.0);
            if let Some(ref sv) = server_ver {
                ui.label(
                    egui::RichText::new(format!("Server version: {sv}"))
                        .size(theme.typography.sm)
                        .color(theme.colors.text_dim),
                );
            }
            if !state.login.identity_uid_short.is_empty() {
                ui.add_space(4.0);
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
                if button(ui, theme, "Copy version", ButtonVariant::Secondary).clicked() {
                    let info = if let Some(ref sv) = server_ver {
                        format!("noXa {} (server {sv})", env!("CARGO_PKG_VERSION"))
                    } else {
                        format!("noXa {}", env!("CARGO_PKG_VERSION"))
                    };
                    ui.ctx().copy_text(info.clone());
                    actions.push(UiAction::CopyText(info));
                }
            });
        },
    );

    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}

fn render_screen_share_picker_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
) {
    let mut start_req: Option<(String, bool, String)> = None;
    let mut refresh_clicked = false;
    let mut cancel_clicked = false;

    let closed = modal_frame(
        ctx,
        theme,
        "screen-share-picker-modal",
        "Share your screen",
        vec2(660.0, 520.0),
        |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Choose a display or window to share with the room.")
                        .size(theme.typography.sm)
                        .color(theme.colors.text_dim),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if button_enabled(
                        ui,
                        theme,
                        if state.screen_share_picker.loading {
                            "Refreshing..."
                        } else {
                            "Refresh"
                        },
                        ButtonVariant::Secondary,
                        !state.screen_share_picker.loading,
                    )
                    .clicked()
                    {
                        refresh_clicked = true;
                    }
                });
            });
            ui.add_space(10.0);

            if let Some(ref err) = state.screen_share_picker.error {
                ui.label(
                    egui::RichText::new(sanitize_display_text(err))
                        .size(theme.typography.sm)
                        .color(theme.colors.danger),
                );
                ui.add_space(6.0);
            }

            let scroll_h = (ui.available_height() - 96.0).max(160.0);
            ScrollArea::vertical()
                .id_salt("screen_share_sources_scroll")
                .max_height(scroll_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if state.screen_share_picker.loading
                        && state.screen_share_picker.sources.is_empty()
                    {
                        ui.add_space(28.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                egui::RichText::new("Scanning available screens and windows...")
                                    .size(theme.typography.sm)
                                    .color(theme.colors.text_dim),
                            );
                        });
                        return;
                    }
                    if state.screen_share_picker.sources.is_empty() {
                        ui.add_space(28.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                egui::RichText::new("No screens or windows detected.")
                                    .size(theme.typography.sm)
                                    .color(theme.colors.text_dim),
                            );
                        });
                        return;
                    }

                    let render_group = |ui: &mut Ui,
                                        heading: &str,
                                        want_display: bool,
                                        picker: &mut crate::model::ScreenSharePickerState| {
                        let matching: Vec<usize> = picker
                            .sources
                            .iter()
                            .enumerate()
                            .filter(|(_, s)| s.is_display == want_display)
                            .map(|(i, _)| i)
                            .collect();
                        if matching.is_empty() {
                            return;
                        }
                        ui.label(
                            egui::RichText::new(heading)
                                .size(theme.typography.xs)
                                .strong()
                                .color(theme.colors.text_faint),
                        );
                        ui.add_space(6.0);
                        let card_w = ((ui.available_width() - 24.0) / 3.0).clamp(150.0, 200.0);
                        let card_h = 136.0;
                        let cols =
                            ((ui.available_width() / (card_w + 8.0)).floor() as usize).max(1);
                        for chunk in matching.chunks(cols) {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                for &idx in chunk {
                                    let src = &picker.sources[idx];
                                    let is_selected =
                                        picker.selected_source_id.as_deref() == Some(&src.id);
                                    let title = sanitize_display_text(&src.title);
                                    let (rect, resp) = ui
                                        .allocate_exact_size(vec2(card_w, card_h), Sense::click());
                                    resp.widget_info(|| {
                                        WidgetInfo::selected(
                                            egui::Role::RadioButton,
                                            ui.is_enabled(),
                                            is_selected,
                                            title.clone(),
                                        )
                                    });
                                    if resp.hovered() {
                                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                    }
                                    let bg = if is_selected {
                                        blend(theme.colors.bg_hover, theme.colors.accent, 0.16)
                                    } else if resp.hovered() {
                                        theme.colors.bg_hover
                                    } else {
                                        theme.colors.bg_panel
                                    };
                                    let border = if is_selected {
                                        theme.colors.accent
                                    } else if resp.hovered() {
                                        theme.colors.border_accent
                                    } else {
                                        theme.colors.border
                                    };
                                    ui.painter().rect(
                                        rect,
                                        CornerRadius::same(theme.radius.md),
                                        bg,
                                        Stroke::new(if is_selected { 1.5 } else { 1.0 }, border),
                                        StrokeKind::Inside,
                                    );
                                    if resp.has_focus() {
                                        ui.painter().rect_stroke(
                                            rect.expand(1.5),
                                            CornerRadius::same(theme.radius.md.saturating_add(2)),
                                            Stroke::new(1.5, theme.colors.text),
                                            StrokeKind::Outside,
                                        );
                                    }
                                    let thumb_rect = Rect::from_min_max(
                                        pos2(rect.left() + 8.0, rect.top() + 8.0),
                                        pos2(rect.right() - 8.0, rect.top() + 88.0),
                                    );
                                    ui.painter().rect_filled(
                                        thumb_rect,
                                        CornerRadius::same(6),
                                        theme.colors.bg,
                                    );
                                    if let Some((tw, th, ref rgba)) = src.thumbnail_rgba
                                        && tw > 0
                                        && th > 0
                                        && (tw as usize)
                                            .checked_mul(th as usize)
                                            .and_then(|n| n.checked_mul(4))
                                            == Some(rgba.len())
                                    {
                                        let cache_id = Id::unique("screen_share_picker_thumbs");
                                        let scan_gen = picker.scan_gen;
                                        let cached = ui.ctx().data_mut(|d| {
                                            let cache = d.get_temp_mut_or_default::<ScreenShareThumbCache>(cache_id);
                                            if cache.scan_gen != scan_gen {
                                                cache.scan_gen = scan_gen;
                                                cache.textures.clear();
                                            }
                                            cache.textures.get(&src.id).cloned()
                                        });
                                        let tex = match cached {
                                            Some(t) => t,
                                            None => {
                                                let tex_id = format!(
                                                    "screen_thumb_{scan_gen}_{}",
                                                    src.id
                                                );
                                                let img = egui::ColorImage::from_rgba_unmultiplied(
                                                    [tw as usize, th as usize],
                                                    rgba,
                                                );
                                                let t = ui.ctx().load_texture(
                                                    tex_id,
                                                    img,
                                                    egui::TextureOptions::LINEAR,
                                                );
                                                ui.ctx().data_mut(|d| {
                                                    let cache = d.get_temp_mut_or_default::<ScreenShareThumbCache>(cache_id);
                                                    if cache.scan_gen == scan_gen {
                                                        cache
                                                            .textures
                                                            .insert(src.id.clone(), t.clone());
                                                    }
                                                });
                                                t
                                            }
                                        };
                                        let aspect = (tw as f32) / (th as f32);
                                        let box_aspect = thumb_rect.width() / thumb_rect.height();
                                        let draw_rect = if aspect > box_aspect {
                                            let h = thumb_rect.width() / aspect;
                                            Rect::from_center_size(
                                                thumb_rect.center(),
                                                vec2(thumb_rect.width(), h),
                                            )
                                        } else {
                                            let w = thumb_rect.height() * aspect;
                                            Rect::from_center_size(
                                                thumb_rect.center(),
                                                vec2(w, thumb_rect.height()),
                                            )
                                        };
                                        ui.painter().image(
                                            tex.id(),
                                            draw_rect,
                                            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                                            Color32::WHITE,
                                        );
                                    } else {
                                        let icon_rect = Rect::from_center_size(
                                            thumb_rect.center(),
                                            vec2(26.0, 26.0),
                                        );
                                        paint_icon(
                                            ui,
                                            if src.is_display {
                                                Icon::Screen
                                            } else {
                                                Icon::Home
                                            },
                                            icon_rect,
                                            if is_selected {
                                                theme.colors.accent
                                            } else {
                                                theme.colors.text_faint
                                            },
                                        );
                                    }
                                    let mut title_job = egui::text::LayoutJob::single_section(
                                        title.clone(),
                                        egui::TextFormat::simple(
                                            theme.typography.body_font(theme.typography.xs),
                                            theme.colors.text,
                                        ),
                                    );
                                    title_job.wrap = egui::text::TextWrapping {
                                        max_width: (card_w - 16.0).max(24.0),
                                        max_rows: 1,
                                        break_anywhere: true,
                                        overflow_character: Some('…'),
                                    };
                                    let galley = ui.painter().layout_job(title_job);
                                    let title_elided = galley.elided;
                                    let label_clip = Rect::from_min_max(
                                        pos2(rect.left() + 8.0, rect.top() + 92.0),
                                        pos2(rect.right() - 8.0, rect.bottom() - 22.0),
                                    );
                                    ui.painter().with_clip_rect(label_clip).galley(
                                        pos2(rect.left() + 8.0, rect.top() + 94.0),
                                        galley,
                                        theme.colors.text,
                                    );
                                    let meta = if src.width > 0 && src.height > 0 {
                                        if src.primary {
                                            format!("{}×{} · Primary", src.width, src.height)
                                        } else {
                                            format!("{}×{}", src.width, src.height)
                                        }
                                    } else if !src.app_name.is_empty() {
                                        sanitize_display_text(&src.app_name)
                                    } else {
                                        String::new()
                                    };
                                    if !meta.is_empty() {
                                        ui.painter().text(
                                            pos2(rect.left() + 8.0, rect.bottom() - 12.0),
                                            Align2::LEFT_CENTER,
                                            meta,
                                            theme.typography.mono_font(10.0),
                                            theme.colors.text_faint,
                                        );
                                    }
                                    let clicked = resp.clicked();
                                    if title_elided {
                                        resp.on_hover_text(&title);
                                    }
                                    if clicked {
                                        picker.selected_source_id = Some(src.id.clone());
                                    }
                                }
                            });
                            ui.add_space(8.0);
                        }
                        ui.add_space(6.0);
                    };

                    render_group(ui, "SCREENS", true, &mut state.screen_share_picker);
                    render_group(ui, "WINDOWS", false, &mut state.screen_share_picker);
                });

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Quality")
                        .size(theme.typography.xs)
                        .color(theme.colors.text_dim),
                );
                let quality_choices = ["auto", "1080p60", "1080p30", "720p30"];
                let quality_label = |q: &str| match q {
                    "1080p60" => "1080p · 60 FPS",
                    "1080p30" => "1080p · 30 FPS",
                    "720p30" => "720p · 30 FPS",
                    _ => "Auto",
                };
                egui::ComboBox::from_id_salt("screen_share_quality_combo")
                    .selected_text(quality_label(&state.screen_share_picker.quality))
                    .width(136.0)
                    .show_ui(ui, |ui| {
                        for q in quality_choices {
                            if ui
                                .selectable_label(
                                    state.screen_share_picker.quality == q,
                                    quality_label(q),
                                )
                                .clicked()
                            {
                                state.screen_share_picker.quality = q.to_owned();
                            }
                        }
                    });
                ui.add_space(10.0);
                ui.checkbox(
                    &mut state.screen_share_picker.include_audio,
                    "Share system audio",
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let can_start = state.screen_share_picker.selected_source_id.is_some();
                    if button_enabled(ui, theme, "Share", ButtonVariant::Primary, can_start)
                        .clicked()
                        && let Some(src_id) = state.screen_share_picker.selected_source_id.clone()
                    {
                        start_req = Some((
                            src_id,
                            state.screen_share_picker.include_audio,
                            state.screen_share_picker.quality.clone(),
                        ));
                    }
                    if button(ui, theme, "Cancel", ButtonVariant::Ghost).clicked() {
                        cancel_clicked = true;
                    }
                });
            });
        },
    );

    if refresh_clicked {
        actions.push(UiAction::RefreshScreenShareSources);
    }
    if let Some((source_id, include_audio, quality)) = start_req {
        state.dialog = DialogState::None;
        actions.push(UiAction::StartScreenShare {
            source_id,
            include_audio,
            quality,
        });
    } else if closed || cancel_clicked {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    }
}
