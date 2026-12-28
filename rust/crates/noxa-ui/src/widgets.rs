//! Reusable noXa design-system widgets built on `egui`.
//!
//! ## Accessibility & Tooltip Contract (MANDATORY)
//! - Every custom widget attaches an explicit AccessKit `Role` and accessible label.
//! - **Icon-only buttons without visible text MUST attach a hover tooltip** (`on_hover_text`).
//! - **Buttons with visible text MUST NOT attach a hover tooltip.**

use egui::{
    Align2, Color32, CornerRadius, Id, Pos2, Rect, Response, Sense, Stroke, StrokeKind, TextEdit,
    Ui, UiBuilder, Vec2, WidgetInfo, accesskit::Role, epaint::Shadow, pos2, vec2,
};

use crate::animations::{AnimationClock, ToastSlideAnim};
use crate::model::{PresenceStatus, ToastItem, ToastTone};
use crate::theme::Theme;

/// Visual emphasis variant for text buttons.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    #[default]
    Secondary,
    Ghost,
    Danger,
}

/// Visual tone for status badges and pills.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum BadgeTone {
    #[default]
    Neutral,
    Accent,
    Success,
    Warn,
    Danger,
    Live,
}

/// One entry in a contextual menu popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMenuItem {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub danger: bool,
}

/// Wrap a UI section in an explicit AccessKit landmark region (`Role` + label).
pub fn named_region<R>(
    ui: &mut Ui,
    salt: impl egui::AsIdSalt,
    role: Role,
    label: &str,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let builder = UiBuilder::new()
        .id_salt(salt)
        .accessibility_role(role)
        .accessibility_label(label);
    ui.scope_builder(builder, add_contents).inner
}

/// Paint a themed card surface with 1px inside border.
pub fn paint_card(ui: &Ui, rect: Rect, radius: u8, fill: Color32, border: Color32) {
    ui.painter().rect(
        rect,
        CornerRadius::same(radius),
        fill,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
}

/// Paint a soft circular glow shadow (used for online/latency dots and speaking halos).
pub fn paint_glow(ui: &Ui, center: Pos2, radius: f32, blur: u8, color: Color32) {
    let shadow = Shadow {
        offset: [0, 0],
        blur,
        spread: 0,
        color,
    };
    ui.painter().add(shadow.as_shape(
        Rect::from_center_size(center, Vec2::splat(radius * 2.0)),
        radius.clamp(0.0, 255.0) as u8,
    ));
}

/// Text button with visible text.
///
/// Per noXa's UI rules, buttons with visible text MUST NOT attach hover tooltips.
pub fn button(ui: &mut Ui, theme: &Theme, label: &str, variant: ButtonVariant) -> Response {
    button_enabled(ui, theme, label, variant, true)
}

/// Text button with explicit enabled state and NO hover tooltip.
pub fn button_enabled(
    ui: &mut Ui,
    theme: &Theme,
    label: &str,
    variant: ButtonVariant,
    enabled: bool,
) -> Response {
    let c = &theme.colors;
    let (fill, text_color, border) = match variant {
        ButtonVariant::Primary => (c.accent, c.on_accent, c.accent),
        ButtonVariant::Secondary => (c.bg_panel, c.text, c.border),
        ButtonVariant::Ghost => (Color32::TRANSPARENT, c.text_dim, Color32::TRANSPARENT),
        ButtonVariant::Danger => (c.danger.gamma_multiply(0.16), c.danger, c.danger),
    };

    let font = theme.typography.body_font(theme.typography.body);
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        font,
        if enabled { text_color } else { c.text_faint },
    );
    let desired = vec2(
        (galley.size().x + theme.spacing.lg * 2.0).max(52.0),
        (galley.size().y + theme.spacing.sm * 2.0).max(32.0),
    );
    let (rect, resp) = ui.allocate_exact_size(
        desired,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));

    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        let bg = if !enabled {
            fill.gamma_multiply(0.55)
        } else if hovered {
            match variant {
                ButtonVariant::Primary => c.accent.lerp_to_gamma(Color32::WHITE, 0.12),
                ButtonVariant::Secondary => c.bg_hover,
                ButtonVariant::Ghost => c.bg_hover,
                ButtonVariant::Danger => c.danger.gamma_multiply(0.28),
            }
        } else {
            fill
        };
        let stroke = if hovered && variant != ButtonVariant::Ghost {
            Stroke::new(1.0, c.border_accent)
        } else {
            Stroke::new(1.0, border)
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(theme.radius.sm),
            bg,
            stroke,
            StrokeKind::Inside,
        );
        let text_pos = Align2::CENTER_CENTER
            .align_size_within_rect(galley.size(), rect)
            .min;
        ui.painter().galley(text_pos, galley, text_color);
    }

    // Intentionally NO `.on_hover_text(...)` on buttons with visible text.
    resp
}

/// Icon-only button without visible text.
///
/// ALWAYS attaches an explicit AccessKit `Role::Button` label AND a hover tooltip.
pub fn icon_button(
    ui: &mut Ui,
    theme: &Theme,
    glyph: &str,
    tooltip: &str,
    active: bool,
    danger: bool,
) -> Response {
    icon_button_sized(ui, theme, glyph, tooltip, vec2(32.0, 32.0), active, danger)
}

/// Sized icon-only button without visible text (ALWAYS attaches a hover tooltip).
pub fn icon_button_sized(
    ui: &mut Ui,
    theme: &Theme,
    glyph: &str,
    tooltip: &str,
    size: Vec2,
    active: bool,
    danger: bool,
) -> Response {
    let c = &theme.colors;
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, tooltip));

    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if danger && hovered {
            c.danger.gamma_multiply(0.24)
        } else if active {
            c.accent_dim
        } else if hovered {
            c.bg_hover
        } else {
            Color32::TRANSPARENT
        };
        let border = if active {
            c.border_accent
        } else if hovered {
            c.border
        } else {
            Color32::TRANSPARENT
        };
        let fg = if danger {
            c.danger
        } else if active {
            c.accent
        } else if hovered {
            c.text
        } else {
            c.text_dim
        };

        ui.painter().rect(
            rect,
            CornerRadius::same(theme.radius.sm),
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        let font = theme
            .typography
            .body_font((size.y * 0.48).clamp(11.0, 18.0));
        let galley = ui.painter().layout_no_wrap(glyph.to_owned(), font, fg);
        let pos = Align2::CENTER_CENTER
            .align_size_within_rect(galley.size(), rect)
            .min;
        ui.painter().galley(pos, galley, fg);
    }

    resp.on_hover_text(tooltip)
}

/// Frameless top-bar window control button (Minimize / Maximize / Restore / Close).
///
/// Icon-only -> ALWAYS attaches a hover tooltip and AccessKit `Role::Button` label.
pub fn window_control_button(
    ui: &mut Ui,
    theme: &Theme,
    glyph: &str,
    tooltip: &str,
    is_close: bool,
) -> Response {
    let c = &theme.colors;
    let (rect, resp) = ui.allocate_exact_size(vec2(42.0, 34.0), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, tooltip));

    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let pressed = resp.is_pointer_button_down_on();
        let fill = if hovered {
            if is_close {
                c.close_hover
            } else if pressed {
                c.border
            } else {
                c.bg_hover
            }
        } else {
            Color32::TRANSPARENT
        };
        let fg = if !hovered {
            c.text_dim
        } else if is_close {
            Color32::WHITE
        } else {
            c.text
        };
        ui.painter().rect_filled(rect, CornerRadius::ZERO, fill);
        let font = theme.typography.body_font(13.0);
        let galley = ui.painter().layout_no_wrap(glyph.to_owned(), font, fg);
        let pos = Align2::CENTER_CENTER
            .align_size_within_rect(galley.size(), rect)
            .min;
        ui.painter().galley(pos, galley, fg);
    }

    resp.on_hover_text(tooltip)
}

/// Single-line themed text input with explicit AccessKit label.
pub fn text_input(
    ui: &mut Ui,
    theme: &Theme,
    id_salt: impl egui::AsIdSalt,
    value: &mut String,
    placeholder: &str,
    password: bool,
    accessible_label: &str,
) -> Response {
    let edit = TextEdit::singleline(value)
        .id_salt(id_salt)
        .password(password)
        .hint_text(placeholder)
        .desired_width(f32::INFINITY)
        .font(theme.typography.body_font(theme.typography.body))
        .text_color(theme.colors.text);
    let resp = ui.add(edit);
    resp.widget_info(|| {
        let display = if password { "" } else { value.as_str() };
        let mut info = WidgetInfo::text_edit(true, display, display, placeholder);
        info.label = Some(accessible_label.to_owned());
        info
    });
    resp
}

/// Search input with inline clear icon button (icon button carries tooltip).
pub fn search_input(
    ui: &mut Ui,
    theme: &Theme,
    id_salt: impl egui::AsIdSalt,
    value: &mut String,
    placeholder: &str,
    accessible_label: &str,
) -> Response {
    ui.horizontal(|ui| {
        let resp = text_input(
            ui,
            theme,
            id_salt,
            value,
            placeholder,
            false,
            accessible_label,
        );
        if !value.is_empty()
            && icon_button_sized(
                ui,
                theme,
                "×",
                "Clear search",
                vec2(24.0, 24.0),
                false,
                false,
            )
            .clicked()
        {
            value.clear();
        }
        resp
    })
    .inner
}

/// Arctic-style 42x24 pill toggle switch (`arctic-settings.css`).
pub fn toggle_switch(ui: &mut Ui, theme: &Theme, checked: &mut bool, label: &str) -> Response {
    let c = &theme.colors;
    let (rect, mut resp) = ui.allocate_exact_size(vec2(42.0, 24.0), Sense::click());
    if resp.clicked() {
        *checked = !*checked;
        resp.mark_changed();
    }
    resp.widget_info(|| WidgetInfo::selected(Role::Switch, true, *checked, label));

    if ui.is_rect_visible(rect) {
        let bg = if *checked { c.accent } else { c.bg_hover };
        let stroke = if *checked {
            Stroke::NONE
        } else {
            c.border_stroke()
        };
        ui.painter()
            .rect(rect, CornerRadius::same(12), bg, stroke, StrokeKind::Inside);
        let knob_x = if *checked {
            rect.right() - 12.0
        } else {
            rect.left() + 12.0
        };
        let knob_color = if *checked { c.on_accent } else { c.text_dim };
        ui.painter()
            .circle_filled(pos2(knob_x, rect.center().y), 8.5, knob_color);
    }

    resp
}

/// Themed select dropdown backed by `egui::ComboBox`.
pub fn dropdown<T: Copy + PartialEq>(
    ui: &mut Ui,
    theme: &Theme,
    id_salt: impl egui::AsIdSalt,
    selected: &mut T,
    options: &[T],
    label_of: impl Fn(T) -> &'static str,
) -> bool {
    let mut changed = false;
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(label_of(*selected))
        .width(190.0)
        .show_ui(ui, |ui| {
            let _ = theme;
            for &opt in options {
                if ui
                    .selectable_label(*selected == opt, label_of(opt))
                    .clicked()
                {
                    *selected = opt;
                    changed = true;
                }
            }
        });
    changed
}

/// Compact pill badge (E2EE status, LIVE badge, unread count, ALPHA tag).
pub fn badge_pill(ui: &mut Ui, theme: &Theme, text: &str, tone: BadgeTone) -> Response {
    let c = &theme.colors;
    let (fill, fg, border) = match tone {
        BadgeTone::Neutral => (c.bg_panel, c.text_dim, c.border),
        BadgeTone::Accent => (c.accent_dim, c.accent, c.border_accent),
        BadgeTone::Success => (c.online.gamma_multiply(0.16), c.online, c.online),
        BadgeTone::Warn => (c.warn.gamma_multiply(0.16), c.warn, c.warn),
        BadgeTone::Danger => (c.danger.gamma_multiply(0.16), c.danger, c.danger),
        BadgeTone::Live => (c.live_badge, Color32::WHITE, c.live_badge),
    };

    let font = theme.typography.body_font(theme.typography.xs);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let desired = vec2(galley.size().x + 14.0, (galley.size().y + 6.0).max(20.0));
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::hover());
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, text));

    if ui.is_rect_visible(rect) {
        ui.painter().rect(
            rect,
            CornerRadius::same(theme.radius.pill),
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        let pos = Align2::CENTER_CENTER
            .align_size_within_rect(galley.size(), rect)
            .min;
        ui.painter().galley(pos, galley, fg);
    }

    resp
}

/// Paint a presence status indicator dot (online green, away crescent, busy red, offline faint).
pub fn paint_status_dot(
    ui: &Ui,
    theme: &Theme,
    center: Pos2,
    radius: f32,
    status: PresenceStatus,
    cutout_bg: Color32,
) {
    let c = &theme.colors;
    let fill = match status {
        PresenceStatus::Online => c.online,
        PresenceStatus::Away => c.warn,
        PresenceStatus::Busy => c.danger,
        PresenceStatus::Offline => c.text_faint,
    };
    ui.painter().circle_filled(center, radius + 1.8, cutout_bg);
    ui.painter().circle_filled(center, radius, fill);
    if status == PresenceStatus::Away {
        ui.painter().circle_filled(
            center + vec2(radius * 0.45, -radius * 0.45),
            radius * 0.65,
            cutout_bg,
        );
    }
}

/// Paint a circular initials avatar with optional animated speaking ring (`speaking-avatar.css/.js`).
pub fn paint_avatar(
    ui: &Ui,
    theme: &Theme,
    center: Pos2,
    radius: f32,
    base_fill: Color32,
    initials: &str,
    speaking_anim: Option<&AnimationClock>,
) {
    let p = ui.painter();
    let fill = if let Some(anim) = speaking_anim {
        let ring = anim.speaking_ring();
        paint_glow(
            ui,
            center,
            radius + 1.0,
            7,
            theme.colors.accent.gamma_multiply(ring.glow_alpha),
        );
        let pts = ring.sample_ring_points(center, radius, 48);
        p.add(egui::Shape::line(
            pts,
            Stroke::new(1.3, theme.colors.accent.gamma_multiply(0.85)),
        ));
        ring.modulate_avatar(base_fill)
    } else {
        base_fill
    };

    p.circle_filled(center, radius, fill);
    if speaking_anim.is_some() {
        p.circle_stroke(
            center,
            radius,
            Stroke::new(1.2, theme.colors.accent.lerp_to_gamma(Color32::WHITE, 0.15)),
        );
    }

    let font = theme.typography.body_font((radius * 0.78).clamp(9.0, 18.0));
    let galley = p.layout_no_wrap(
        initials.to_owned(),
        font,
        Color32::from_rgb(0x09, 0x10, 0x16),
    );
    let pos = Align2::CENTER_CENTER
        .align_size_within_rect(galley.size(), Rect::from_center_size(center, Vec2::ZERO))
        .min;
    p.galley(pos, galley, Color32::from_rgb(0x09, 0x10, 0x16));
}

/// Render a vertical list of context menu items and return the clicked item's ID.
pub fn context_menu_items(ui: &mut Ui, theme: &Theme, items: &[ContextMenuItem]) -> Option<String> {
    let mut clicked = None;
    for item in items {
        let variant = if item.danger {
            ButtonVariant::Danger
        } else {
            ButtonVariant::Ghost
        };
        if button_enabled(ui, theme, &item.label, variant, item.enabled).clicked() {
            clicked = Some(item.id.clone());
        }
    }
    clicked
}

/// Render a centered dimmed modal frame (`arctic-settings.css`).
///
/// Returns `true` if the header close icon button was clicked.
pub fn modal_frame(
    ctx: &egui::Context,
    theme: &Theme,
    id: &str,
    title: &str,
    max_size: Vec2,
    add_contents: impl FnOnce(&mut Ui),
) -> bool {
    let mut close_clicked = false;
    let screen = ctx.content_rect();

    // Scrim backdrop
    egui::Area::new(Id::unique((id, "scrim")))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, theme.colors.overlay_scrim);
        });

    let dialog_w = max_size.x.min((screen.width() - 32.0).max(300.0));
    let dialog_h = max_size.y.min((screen.height() - 32.0).max(240.0));

    egui::Window::new(title)
        .id(Id::unique(id))
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .fixed_size(vec2(dialog_w, dialog_h))
        .frame(
            egui::Frame::window(&ctx.global_style())
                .fill(theme.colors.bg_raised)
                .stroke(theme.colors.border_stroke())
                .corner_radius(CornerRadius::same(theme.radius.xl))
                .inner_margin(egui::Margin::same(0)),
        )
        .show(ctx, |ui| {
            named_region(ui, (id, "dialog"), Role::Dialog, title, |ui| {
                // Header strip
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(18, 12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(title)
                                    .size(theme.typography.lg)
                                    .strong()
                                    .color(theme.colors.text),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if icon_button(ui, theme, "×", "Close dialog", false, false)
                                        .clicked()
                                    {
                                        close_clicked = true;
                                    }
                                },
                            );
                        });
                    });
                ui.separator();
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(18, 14))
                    .show(ui, add_contents);
            });
        });

    close_clicked
}

/// Render a standard confirmation modal returning `Some(true)` on confirm, `Some(false)` on cancel.
pub fn confirm_dialog(
    ctx: &egui::Context,
    theme: &Theme,
    id: &str,
    title: &str,
    body: &str,
    confirm_label: &str,
    danger: bool,
) -> Option<bool> {
    let mut result = None;
    let closed = modal_frame(ctx, theme, id, title, vec2(440.0, 220.0), |ui| {
        ui.label(
            egui::RichText::new(body)
                .size(theme.typography.body)
                .color(theme.colors.text_dim),
        );
        ui.add_space(16.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let variant = if danger {
                ButtonVariant::Danger
            } else {
                ButtonVariant::Primary
            };
            if button(ui, theme, confirm_label, variant).clicked() {
                result = Some(true);
            }
            if button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked() {
                result = Some(false);
            }
        });
    });
    if closed && result.is_none() {
        result = Some(false);
    }
    result
}

/// Render floating toast notifications in the top-right corner (`style.css` `#toasts`).
///
/// Returns IDs of toasts dismissed by clicking their close icon button.
pub fn toast_overlay(
    ctx: &egui::Context,
    theme: &Theme,
    toasts: &[ToastItem],
    anim: &AnimationClock,
) -> Vec<u64> {
    let mut dismissed = Vec::new();
    if toasts.is_empty() {
        return dismissed;
    }

    let screen = ctx.content_rect();
    egui::Area::new(Id::unique("noxa-toasts"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos2((screen.right() - 356.0).max(12.0), 54.0))
        .show(ctx, |ui| {
            ui.set_width(340.0);
            for toast in toasts {
                let state = ToastSlideAnim::evaluate(
                    toast.age_secs,
                    toast.duration_secs,
                    toast.dismissing,
                    anim.reduce_motion(),
                );
                if state.finished {
                    continue;
                }
                let border = match toast.tone {
                    ToastTone::Info => theme.colors.border,
                    ToastTone::Success => theme.colors.online,
                    ToastTone::Warn => theme.colors.warn,
                    ToastTone::Error => theme.colors.danger,
                };
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add_space(state.offset_x);
                    egui::Frame::NONE
                        .fill(theme.colors.bg_panel.gamma_multiply(state.opacity))
                        .stroke(Stroke::new(1.0, border.gamma_multiply(state.opacity)))
                        .corner_radius(CornerRadius::same(theme.radius.lg))
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_width(316.0);
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    if !toast.title.is_empty() {
                                        ui.label(egui::RichText::new(&toast.title).strong().color(
                                            theme.colors.text.gamma_multiply(state.opacity),
                                        ));
                                    }
                                    if !toast.body.is_empty() {
                                        ui.label(
                                            egui::RichText::new(&toast.body)
                                                .size(theme.typography.sm)
                                                .color(
                                                    theme
                                                        .colors
                                                        .text_dim
                                                        .gamma_multiply(state.opacity),
                                                ),
                                        );
                                    }
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Min),
                                    |ui| {
                                        if icon_button_sized(
                                            ui,
                                            theme,
                                            "×",
                                            "Dismiss notification",
                                            vec2(24.0, 24.0),
                                            false,
                                            false,
                                        )
                                        .clicked()
                                        {
                                            dismissed.push(toast.id);
                                        }
                                    },
                                );
                            });
                        });
                });
            }
        });

    dismissed
}
