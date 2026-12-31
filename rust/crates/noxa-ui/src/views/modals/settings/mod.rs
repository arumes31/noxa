//! Settings dialog: tab rail, search, save/reset bar and shared row helpers. One file per page.

mod account;
mod appearance;
mod audio;
mod devices;
mod gaming_overlay;
mod hotkeys;
mod network;
mod notifications;
mod updates;
mod video;

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Rect, ScrollArea, Sense, Stroke, StrokeKind, Ui,
    Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};

use crate::audio_catalog::SpeechLocale;
use crate::model::{DialogState, SettingsTab, UiAction, UiState, sanitize_display_text};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, Icon, button, modal_frame, paint_icon, search_input};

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
            let mut choices: Vec<String> = Vec::with_capacity(devices.len() + 1);
            choices.push("System Default".to_owned());
            for d in devices {
                if d != "System Default" && !choices.iter().any(|existing| existing == d) {
                    choices.push(d.clone());
                }
            }
            if !selected.is_empty()
                && selected != "System Default"
                && !choices.iter().any(|d| d == selected)
            {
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

/// Render a slider with an explicit AccessKit accessible label so screen readers
/// announce every numeric setting control (`A11Y-001`) and `SliderClamping::Edits`
/// so opening a page never silently lowers a saved out-of-range value (`INTERFACE-GAPS.md` #53).
pub(super) fn labeled_slider<Num: egui::emath::Numeric>(
    ui: &mut Ui,
    value: &mut Num,
    range: std::ops::RangeInclusive<Num>,
    label: &str,
    suffix: Option<&str>,
) -> egui::Response {
    let mut slider = egui::Slider::new(value, range).clamping(egui::SliderClamping::Edits);
    if let Some(sfx) = suffix {
        slider = slider.suffix(sfx);
    }
    let resp = ui.add(slider).accessible_name(label);
    let current = value.to_f64();
    resp.widget_info(move || WidgetInfo::slider(true, current, label));
    resp
}

/// Validate a draft `Settings` before saving or applying (`SET-020`), accepting
/// everything the original Go client accepted (including DE/EN layout keys like `"ö"` and `"+"`).
pub(super) fn validate_draft_settings(s: &noxa_client::Settings) -> Result<(), String> {
    let mut normalized = s.clone();
    normalized.accent_color = normalized.accent_color.trim().to_owned();
    normalized.gaming_overlay_self_color = normalized.gaming_overlay_self_color.trim().to_owned();
    noxa_client::validate_settings(&normalized)?;
    if let Err(err) =
        noxa_client::security::hotkeyspec::validate_hotkey_spec(&normalized.hotkey_deafen)
    {
        return Err(format!("deafen hotkey: {err}"));
    }
    if let Err(err) =
        noxa_client::security::hotkeyspec::validate_hotkey_spec(&normalized.hotkey_compact)
    {
        return Err(format!("compact hotkey: {err}"));
    }
    if !normalized.accent_color.is_empty()
        && !noxa_client::valid_overlay_color(&normalized.accent_color)
    {
        return Err("custom accent color must be #RRGGBB (e.g. #34d9ef)".to_owned());
    }
    Ok(())
}

/// Build a transactional `Settings` payload carrying any `settings_base` populated
/// by the host/bridge when opening Settings so `merge_settings_edit` preserves
/// concurrent background updates.
fn build_transactional_settings(draft: &crate::model::SettingsDraft) -> noxa_client::Settings {
    let mut payload = draft.settings.clone();
    payload.accent_color = payload.accent_color.trim().to_owned();
    payload.gaming_overlay_self_color = payload.gaming_overlay_self_color.trim().to_owned();
    if payload.settings_base.is_empty()
        && let Some(committed) = &draft.committed_snapshot
        && !committed.settings_base.is_empty()
    {
        payload.settings_base = committed.settings_base.clone();
    }
    payload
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
        SettingsTab::AccountIdentity => {
            "display name identity uid auto away status message lobby presence key protection dpapi export backup konto identität abwesend datenschutz"
        }
        SettingsTab::DevicesE2eeTrust => {
            "devices e2ee encryption plaintext safety fingerprint revoke geräte verschlüsselung vertrauen schlüssel"
        }
        SettingsTab::AudioVoice => {
            "microphone capture playback volume vad ptt continuous activation mode echo noise limiter gain positional mic check mikrofon kopfhörer lautsprecher spracheingabe lautstärke"
        }
        SettingsTab::VideoCapture => {
            "camera fps mirror blur virtual background scene replace low bandwidth kamera hintergrund unschärfe bildrate bandbreite"
        }
        SettingsTab::HotkeysPtt => {
            "push to talk ptt release delay mute deafen compact whisper hotkey keybind tastenkürzel stummschalten"
        }
        SettingsTab::AppearanceThemes => {
            "theme midnight accent color sora outfit jetbrains font size opacity always on top reduce motion compact tray design farbe schrift deckkraft vordergrund bewegung"
        }
        SettingsTab::NotificationsSounds => {
            "sound effects volume spoken speech language windows notifications previews dnd do not disturb quiet hours schedule join leave ton benachrichtigung ruhezeit sprache"
        }
        SettingsTab::GamingOverlay => {
            "gaming overlay hud anchor position corner safe zone game ui preset color blue hue opacity scale chat peek spiel farbe"
        }
        SettingsTab::NetworkDiagnostics => {
            "reconnect quic tcp benchmark rtt jitter packet loss diagnostics json netzwerk verbindung diagnose"
        }
        SettingsTab::Updates => {
            "updates auto check auto install interval delta patch release aktualisierung"
        }
    }
}

fn settings_rail_item_id(tab: SettingsTab) -> egui::Id {
    egui::Id::unique(("settings-rail-tab", tab as usize))
}

fn render_settings_rail_item(
    ui: &mut Ui,
    theme: &Theme,
    tab: SettingsTab,
    active: bool,
) -> egui::Response {
    let c = &theme.colors;
    let w = ui.available_width().max(160.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, 36.0), Sense::hover());
    let resp = ui.interact(rect, settings_rail_item_id(tab), Sense::click());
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

pub(super) fn render_settings_modal(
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
                            let q = state.settings_draft.search_query.trim().to_lowercase();
                            let visible_tabs: Vec<SettingsTab> = SettingsTab::ALL
                                .iter()
                                .copied()
                                .filter(|&tab| {
                                    q.is_empty()
                                        || tab.label().to_lowercase().contains(&q)
                                        || tab.description().to_lowercase().contains(&q)
                                        || settings_tab_keywords(tab).contains(&q)
                                })
                                .collect();
                            // Rail keyboard navigation (`A11Y-008`: Up/Down/Home/End when focus is
                            // on a rail tab item, or when idle with no text input / popup active).
                            let focused = ui.ctx().memory(|m| m.focused());
                            let rail_focused = focused.is_some_and(|fid| {
                                visible_tabs
                                    .iter()
                                    .any(|&t| settings_rail_item_id(t) == fid)
                            });
                            let allow_rail_keys = (rail_focused
                                || (focused.is_none() && !ui.ctx().egui_wants_keyboard_input()))
                                && !egui::Popup::is_any_open(ui.ctx());
                            if !visible_tabs.is_empty() && allow_rail_keys {
                                let (up, down, home, end) = ui.input_mut(|i| {
                                    (
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::Home),
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::End),
                                    )
                                });
                                let next_tab = if home {
                                    visible_tabs.first().copied()
                                } else if end {
                                    visible_tabs.last().copied()
                                } else if up || down {
                                    let cur = visible_tabs
                                        .iter()
                                        .position(|&t| t == state.settings_draft.active_tab)
                                        .unwrap_or(0);
                                    let idx = if down {
                                        (cur + 1) % visible_tabs.len()
                                    } else {
                                        (cur + visible_tabs.len() - 1) % visible_tabs.len()
                                    };
                                    visible_tabs.get(idx).copied()
                                } else {
                                    None
                                };
                                if let Some(tab) = next_tab
                                    && tab != state.settings_draft.active_tab
                                {
                                    state.settings_draft.active_tab = tab;
                                    if rail_focused {
                                        ui.ctx().memory_mut(|m| {
                                            m.request_focus(settings_rail_item_id(tab));
                                        });
                                    }
                                    actions.push(UiAction::OpenSettings(tab));
                                }
                            }
                            if !q.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{} matching {}",
                                        visible_tabs.len(),
                                        if visible_tabs.len() == 1 {
                                            "category"
                                        } else {
                                            "categories"
                                        }
                                    ))
                                    .size(theme.typography.xs)
                                    .color(c.text_faint),
                                );
                                ui.add_space(4.0);
                            }
                            ScrollArea::vertical()
                                .id_salt("settings-rail-scroll")
                                .max_height(rail_scroll_h)
                                .show(ui, |ui| {
                                    for &tab in &visible_tabs {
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
                                    if visible_tabs.is_empty() {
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

                    // Status banner on its own line above the footer row so long validation
                    // or conflict errors never clip Cancel / Apply / Save Settings.
                    if let Some(status) = &state.settings_draft.save_status {
                        let is_err = status.starts_with("Invalid:")
                            || status.contains("must be")
                            || status.contains("invalid")
                            || status.contains("hotkey:");
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(sanitize_display_text(status))
                                    .size(theme.typography.xs)
                                    .color(if is_err { c.danger } else { c.text_faint }),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0);
                    }

                    // Footer: Reset (current page only, draft-only until Save), Cancel, Apply, Save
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
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if button(ui, theme, "Save Settings", ButtonVariant::Primary).clicked()
                            {
                                match validate_draft_settings(&state.settings_draft.settings) {
                                    Ok(()) => {
                                        let payload =
                                            build_transactional_settings(&state.settings_draft);
                                        // Keep `committed_snapshot` intact until persistence succeeds
                                        // so a failed save can reopen Settings and still Cancel cleanly.
                                        actions.push(UiAction::SaveSettings(Box::new(payload)));
                                        state.dialog = DialogState::None;
                                    }
                                    Err(err) => {
                                        state.settings_draft.save_status =
                                            Some(format!("Invalid: {err}"));
                                    }
                                }
                            }
                            if button(ui, theme, "Apply", ButtonVariant::Secondary).clicked() {
                                match validate_draft_settings(&state.settings_draft.settings) {
                                    Ok(()) => {
                                        let payload =
                                            build_transactional_settings(&state.settings_draft);
                                        // Do not overwrite `committed_snapshot` or clear `dirty`
                                        // before the bridge confirms persistence.
                                        state.settings_draft.save_status =
                                            Some("Applying…".to_owned());
                                        actions.push(UiAction::SaveSettings(Box::new(payload)));
                                    }
                                    Err(err) => {
                                        state.settings_draft.save_status =
                                            Some(format!("Invalid: {err}"));
                                    }
                                }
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
        SettingsTab::AccountIdentity => account::reset_defaults(s, def),
        SettingsTab::DevicesE2eeTrust => devices::reset_defaults(s, def),
        SettingsTab::AudioVoice => audio::reset_defaults(s, def),
        SettingsTab::VideoCapture => video::reset_defaults(s, def),
        SettingsTab::HotkeysPtt => hotkeys::reset_defaults(s, def),
        SettingsTab::AppearanceThemes => appearance::reset_defaults(s, def),
        SettingsTab::NotificationsSounds => notifications::reset_defaults(s, def),
        SettingsTab::GamingOverlay => gaming_overlay::reset_defaults(s, def),
        SettingsTab::NetworkDiagnostics => network::reset_defaults(s, def),
        SettingsTab::Updates => updates::reset_defaults(s, def),
    }
}

fn render_settings_tab_body(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    tab: SettingsTab,
    actions: &mut Vec<UiAction>,
) {
    match tab {
        SettingsTab::AccountIdentity => account::render(ui, theme, state, actions),
        SettingsTab::DevicesE2eeTrust => devices::render(ui, theme, state, actions),
        SettingsTab::AudioVoice => audio::render(ui, theme, state),
        SettingsTab::VideoCapture => video::render(ui, theme, state),
        SettingsTab::HotkeysPtt => hotkeys::render(ui, theme, state),
        SettingsTab::AppearanceThemes => appearance::render(ui, theme, state),
        SettingsTab::NotificationsSounds => notifications::render(ui, theme, state),
        SettingsTab::GamingOverlay => gaming_overlay::render(ui, theme, state),
        SettingsTab::NetworkDiagnostics => network::render(ui, theme, state, actions),
        SettingsTab::Updates => updates::render(ui, theme, state, actions),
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
