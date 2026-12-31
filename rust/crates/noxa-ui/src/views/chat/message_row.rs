//! Channel message rows, DM bubbles, context menu, receipts and reply chips.

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Id, Rect, Sense, Stroke, StrokeKind, Ui, WidgetInfo,
    accesskit::Role, pos2, vec2,
};

use super::attachments::{
    render_arctic_file_chip, render_attachment_card, render_picture, render_voice_note_card,
};
use super::composer::take_submit_key;
use super::link_preview::{LinkContext, render_message_previews};
use super::poll::render_poll_card;
use super::rich_text::{link_menu_items, render_rich_message_body};
use crate::animations::AnimationClock;
use crate::model::{
    ChatMessageItem, DeliveryReceipt, E2eeBadgeState, Pictures, ServerTabState, UiAction,
    sanitize_display_text, sanitize_multiline_text,
};
use crate::theme::{Theme, avatar_color_for_key, parse_hex_color};
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, button_enabled, icon_button_sized_visible,
    inline_icon, paint_avatar,
};

pub(super) fn render_e2ee_pill(ui: &mut Ui, theme: &Theme, state: E2eeBadgeState) {
    match state {
        E2eeBadgeState::None => {}
        E2eeBadgeState::Encrypted => {
            badge_pill(ui, theme, "E2EE", BadgeTone::Success);
        }
        E2eeBadgeState::Verified => {
            badge_pill(ui, theme, "E2EE Verified", BadgeTone::Accent);
        }
        E2eeBadgeState::Warning => {
            badge_pill(ui, theme, "Key Warning", BadgeTone::Warn);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct MessageRowHoverState {
    rect: Option<Rect>,
    any_action_focused: bool,
}

/// The message being edited in its row. The log keeps it in the tab state, so it
/// follows its conversation; the rows only see this copy.
#[derive(Clone, PartialEq)]
struct Editing {
    id: u64,
    text: String,
    focused: bool,
}

fn editing_id() -> Id {
    Id::unique("chat-editing-message")
}

fn editing(ui: &Ui) -> Option<Editing> {
    ui.data(|d| d.get_temp::<Editing>(editing_id()))
}

fn set_editing(ui: &Ui, editing: Option<Editing>) {
    ui.data_mut(|d| match editing {
        Some(editing) => {
            d.insert_temp(editing_id(), editing);
        }
        None => d.remove::<Editing>(editing_id()),
    });
}

/// Hands the edit in progress to the rows; returns its message.
pub(super) fn publish_editing(ui: &Ui, srv: &ServerTabState) -> Option<u64> {
    let before = editing(ui);
    let now = srv.editing_msg_id.map(|id| Editing {
        id,
        text: srv.editing_msg_text.clone(),
        focused: before.is_some_and(|b| b.id == id && b.focused),
    });
    set_editing(ui, now);
    srv.editing_msg_id
}

pub(super) fn take_editing(ui: &Ui, srv: &mut ServerTabState) {
    let editing = editing(ui);
    srv.editing_msg_id = editing.as_ref().map(|e| e.id);
    srv.editing_msg_text = editing.map(|e| e.text).unwrap_or_default();
}

fn start_editing(ui: &Ui, msg: &ChatMessageItem) {
    let editing = Editing {
        id: msg.id,
        text: msg.text.clone(),
        focused: false,
    };
    set_editing(ui, Some(editing));
    ui.ctx().request_repaint();
}

/// The text field of a message being edited: Enter saves, Escape or leaving the
/// field keeps the old text. Returns `false` for all other messages.
fn render_edit_field(
    ui: &mut Ui,
    theme: &Theme,
    msg: &ChatMessageItem,
    actions: &mut Vec<UiAction>,
) -> bool {
    let Some(mut edit) = editing(ui).filter(|e| e.id == msg.id) else {
        return false;
    };
    let id = Id::unique(("edit-message", msg.id));
    let has_focus = ui.memory(|m| m.has_focus(id));
    let save = has_focus && take_submit_key(ui, id);
    let cancel = has_focus && ui.input(|i| i.key_pressed(egui::Key::Escape));
    let resp = ui.add(
        egui::TextEdit::multiline(&mut edit.text)
            .id(id)
            .desired_rows(1)
            .desired_width(ui.available_width().min(560.0))
            .font(theme.typography.body_font(theme.typography.body)),
    );
    resp.widget_info(|| {
        let mut info = WidgetInfo::text_edit(true, &edit.text, &edit.text, "");
        info.label = Some("Edit message".to_owned());
        info
    });
    ui.label(
        egui::RichText::new("Enter to save, Escape to cancel")
            .size(10.5)
            .color(theme.colors.text_faint),
    );
    if save {
        let text = edit.text.trim();
        if !text.is_empty() && text != msg.text {
            actions.push(UiAction::EditMessage {
                message_id: msg.id,
                new_text: text.to_owned(),
            });
        }
    }
    if save || cancel || edit.focused && !resp.has_focus() {
        set_editing(ui, None);
    } else {
        if edit.focused {
            edit.focused = resp.has_focus();
        } else {
            resp.request_focus();
            edit.focused = resp.has_focus();
        }
        set_editing(ui, Some(edit));
    }
    true
}

/// Arctic DM left/right chat bubble (`arctic-dm.css .msg.rich` / `.msg.rich.own`).
pub(super) fn render_dm_bubble_row(
    ui: &mut Ui,
    theme: &Theme,
    msg: &ChatMessageItem,
    row_width: f32,
    is_group_dm: bool,
    pictures: &mut Pictures,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_body = sanitize_multiline_text(&msg.text);
    if msg.is_system {
        ui.vertical_centered(|ui| {
            ui.label(
                egui::RichText::new(sanitize_display_text(&msg.text))
                    .size(theme.typography.xs)
                    .italics()
                    .color(c.text_faint),
            );
        });
        return;
    }

    let safe_author = sanitize_display_text(&msg.author_name);
    let safe_ts = sanitize_display_text(&msg.timestamp);
    let bubble_max_w = (row_width * 0.74).clamp(160.0, 620.0);
    let state_id = Id::unique(("dm-row-hover-state", msg.id));
    let before = ui.data(|d| {
        d.get_temp::<MessageRowHoverState>(state_id)
            .unwrap_or_default()
    });
    let show_controls =
        before.any_action_focused || before.rect.is_some_and(|r| ui.rect_contains_pointer(r));
    let mut control_focused = false;

    let row_builder = egui::UiBuilder::new()
        .id_salt(("dm-msg", msg.id))
        .accessibility_role(Role::ListItem)
        .accessibility_label(format!(
            "{safe_author}, {safe_ts}: {}",
            sanitize_display_text(&msg.text)
        ));

    ui.scope_builder(row_builder, |ui| {
        let align_layout = if msg.is_self {
            egui::Layout::right_to_left(egui::Align::TOP)
        } else {
            egui::Layout::left_to_right(egui::Align::TOP)
        };
        ui.with_layout(align_layout, |ui| {
            let fill = if msg.is_self {
                c.bg_panel.blend(c.accent.gamma_multiply(0.11))
            } else {
                c.bg_panel
            };
            let stroke = if msg.e2ee_state == E2eeBadgeState::Warning {
                Stroke::new(1.0, c.warn.gamma_multiply(0.55))
            } else if msg.is_self {
                Stroke::new(1.0, c.accent.gamma_multiply(0.28))
            } else {
                c.border_stroke()
            };

            let frame_resp = egui::Frame::NONE
                .fill(fill)
                .stroke(stroke)
                .corner_radius(CornerRadius::same(14))
                .inner_margin(egui::Margin::symmetric(14, 9))
                .show(ui, |ui| {
                    ui.set_max_width(bubble_max_w);
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        // Sender identity header inside incoming group DM bubbles
                        if is_group_dm && !msg.is_self && !safe_author.is_empty() {
                            ui.label(
                                egui::RichText::new(&safe_author)
                                    .size(theme.typography.xs)
                                    .strong()
                                    .color(c.accent),
                            );
                            ui.add_space(2.0);
                        }

                        // Reply chip if replying
                        if let Some(reply) = &msg.reply_to {
                            render_reply_chip(ui, theme, reply);
                            ui.add_space(4.0);
                        }

                        // Markdown / code / mentions body
                        if !render_edit_field(ui, theme, msg, actions) {
                            render_rich_message_body(ui, theme, &safe_body, None, actions);
                        }

                        // Attachments (Arctic `.file-chip` or Voice Note waveform)
                        for att in &msg.attachments {
                            ui.add_space(4.0);
                            if att.is_voice_note {
                                render_voice_note_card(ui, theme, att, actions);
                            } else if att.shows_picture() {
                                render_picture(ui, theme, att, pictures, actions);
                            } else {
                                render_arctic_file_chip(ui, theme, att, actions);
                            }
                        }

                        // Inline poll inside DM bubble
                        if let Some(poll) = &msg.poll {
                            ui.add_space(4.0);
                            render_poll_card(ui, theme, poll, actions);
                        }

                        // Reactions row (wrapped cleanly above metadata so narrow bubbles never crowd)
                        if !msg.reactions.is_empty() {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                for rx in &msg.reactions {
                                    let label = format!(
                                        "{} {}",
                                        sanitize_display_text(&rx.emoji),
                                        rx.count
                                    );
                                    if button(
                                        ui,
                                        theme,
                                        &label,
                                        if rx.reacted_by_self {
                                            ButtonVariant::Primary
                                        } else {
                                            ButtonVariant::Secondary
                                        },
                                    )
                                    .clicked()
                                    {
                                        actions.push(UiAction::ToggleReaction {
                                            message_id: msg.id,
                                            emoji: rx.emoji.clone(),
                                        });
                                    }
                                }
                            });
                        }

                        // Bottom-right metadata (edited + timestamp + E2EE lock + receipt)
                        ui.add_space(3.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                            if let Some(receipt) = msg.receipt {
                                render_receipt_icon(ui, theme, receipt);
                            }
                            match msg.e2ee_state {
                                E2eeBadgeState::None => {}
                                E2eeBadgeState::Encrypted => {
                                    inline_icon(ui, Icon::Lock, 11.5, c.online);
                                }
                                E2eeBadgeState::Verified => {
                                    inline_icon(ui, Icon::Shield, 11.5, c.accent);
                                }
                                E2eeBadgeState::Warning => {
                                    inline_icon(ui, Icon::Warning, 11.5, c.warn);
                                }
                            }
                            ui.label(
                                egui::RichText::new(&safe_ts)
                                    .font(theme.typography.mono_font(10.5))
                                    .color(c.text_faint),
                            );
                            for (shown, icon, label) in [
                                (msg.can_delete(), Icon::Trash, "Delete message"),
                                (msg.can_edit(), Icon::Edit, "Edit message"),
                                (!msg.unquotable, Icon::Reply, "Reply to message"),
                            ] {
                                if !shown {
                                    continue;
                                }
                                let resp = icon_button_sized_visible(
                                    ui,
                                    theme,
                                    icon,
                                    label,
                                    vec2(18.0, 16.0),
                                    false,
                                    icon == Icon::Trash,
                                    show_controls,
                                );
                                control_focused |= resp.has_focus();
                                if !resp.clicked() {
                                    continue;
                                }
                                match icon {
                                    Icon::Trash => actions.push(UiAction::DeleteMessage(msg.id)),
                                    Icon::Edit => start_editing(ui, msg),
                                    _ => actions.push(UiAction::ReplyToMessage(msg.id)),
                                }
                            }
                            if msg.edited {
                                ui.label(
                                    egui::RichText::new("(edited)")
                                        .size(10.5)
                                        .color(c.text_faint),
                                );
                            }
                        });
                    });
                })
                .response;

            let state = MessageRowHoverState {
                rect: Some(frame_resp.rect),
                any_action_focused: control_focused,
            };
            ui.data_mut(|d| d.insert_temp(state_id, state));
            // Right-click context menu on DM bubbles (no Open Thread in DM view)
            frame_resp.container_context_menu(|ui| {
                let mut ignored_thread = None;
                render_message_context_menu(
                    ui,
                    msg,
                    false,
                    msg.can_delete(),
                    false,
                    actions,
                    &mut ignored_thread,
                );
            });
        });
    });
}

/// Midnight Channel message row (`midnight.css .msg.rich`): transparent resting surface,
/// subtle hover wash, consecutive message grouping, floating hover action bar, and
/// right-click context menu.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_channel_message_row(
    ui: &mut Ui,
    theme: &Theme,
    msg: &ChatMessageItem,
    grouped: bool,
    allow_thread_drawer: bool,
    can_delete: bool,
    mut link: LinkContext<'_>,
    pictures: &mut Pictures,
    actions: &mut Vec<UiAction>,
    _anim: &AnimationClock,
    open_thread_local: &mut Option<u64>,
) {
    let c = &theme.colors;
    let safe_body = sanitize_multiline_text(&msg.text);
    if msg.is_system {
        ui.vertical_centered(|ui| {
            ui.label(
                egui::RichText::new(sanitize_display_text(&msg.text))
                    .size(theme.typography.sm)
                    .italics()
                    .color(c.text_faint),
            );
        });
        return;
    }

    let safe_author = sanitize_display_text(&msg.author_name);
    let safe_ts = sanitize_display_text(&msg.timestamp);
    let row_builder = egui::UiBuilder::new()
        .id_salt(("msg", msg.id))
        .accessibility_role(Role::ListItem)
        .accessibility_label(format!(
            "{safe_author}, {safe_ts}: {}",
            sanitize_display_text(&msg.text)
        ));

    let state_id = Id::unique(("msg-row-hover-state", msg.id));
    let prev_state = ui.ctx().data(|d| {
        d.get_temp::<MessageRowHoverState>(state_id)
            .unwrap_or_default()
    });
    let row_hovered = prev_state.rect.is_some_and(|r| ui.rect_contains_pointer(r));
    let show_toolbar = row_hovered || prev_state.any_action_focused;
    let mut any_action_focused = false;

    ui.scope_builder(row_builder, |ui| {
        // Transparent at rest (`midnight.css`), solid `#070d12` (`bg_raised`) hover wash
        let fill = if row_hovered {
            c.bg_raised
        } else {
            Color32::TRANSPARENT
        };
        let frame_resp = egui::Frame::NONE
            .fill(fill)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(egui::Margin::symmetric(10, if grouped { 3 } else { 8 }))
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    // Sender avatar column (34px wide; hidden on grouped continuations, shows faint hover timestamp)
                    if grouped {
                        let (ts_r, _) = ui.allocate_exact_size(vec2(34.0, 20.0), Sense::hover());
                        if show_toolbar {
                            ui.painter().text(
                                ts_r.center(),
                                Align2::CENTER_CENTER,
                                &safe_ts,
                                theme.typography.body_font(10.5),
                                c.text_faint,
                            );
                        }
                    } else {
                        let (av_rect, _) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::hover());
                        let av_color = parse_hex_color(&msg.author_color_hex)
                            .unwrap_or_else(|| avatar_color_for_key(&msg.author_uid));
                        let single_initial: String = msg.author_initials.chars().take(1).collect();
                        paint_avatar(
                            ui,
                            theme,
                            av_rect.center(),
                            16.0,
                            av_color,
                            &single_initial,
                            None,
                        );
                    }

                    ui.vertical(|ui| {
                        // Skip empty header row on grouped continuations (Audit #4)
                        if !grouped {
                            ui.horizontal(|ui| {
                                ui.set_min_height(20.0);
                                ui.label(
                                    egui::RichText::new(&safe_author)
                                        .font(theme.typography.semibold_font(14.0))
                                        .color(if msg.is_self { c.accent } else { c.text }),
                                );
                                ui.label(
                                    egui::RichText::new(&safe_ts)
                                        .font(theme.typography.body_font(11.2))
                                        .color(c.text_faint),
                                );
                                match msg.e2ee_state {
                                    E2eeBadgeState::None => {}
                                    E2eeBadgeState::Encrypted => {
                                        inline_icon(
                                            ui,
                                            Icon::Lock,
                                            13.0,
                                            c.text_dim.gamma_multiply(0.75),
                                        );
                                    }
                                    E2eeBadgeState::Verified => {
                                        inline_icon(
                                            ui,
                                            Icon::Shield,
                                            13.0,
                                            c.text_dim.gamma_multiply(0.85),
                                        );
                                    }
                                    E2eeBadgeState::Warning => {
                                        inline_icon(ui, Icon::Warning, 13.0, c.warn);
                                    }
                                }
                                if let Some(receipt) = msg.receipt {
                                    render_receipt_icon(ui, theme, receipt);
                                }
                            });
                        }

                        // Reply chip
                        if let Some(reply) = &msg.reply_to {
                            render_reply_chip(ui, theme, reply);
                        }

                        // Selectable body with markdown code blocks & @mention pills
                        if !render_edit_field(ui, theme, msg, actions) {
                            render_rich_message_body(
                                ui,
                                theme,
                                &safe_body,
                                Some(&mut link),
                                actions,
                            );
                        }

                        if msg.edited {
                            ui.label(
                                egui::RichText::new("(edited)")
                                    .size(10.0)
                                    .color(c.text_faint),
                            );
                        }

                        // Attachments & voice notes
                        for att in &msg.attachments {
                            ui.add_space(4.0);
                            if att.is_voice_note {
                                render_voice_note_card(ui, theme, att, actions);
                            } else if att.shows_picture() {
                                render_picture(ui, theme, att, pictures, actions);
                            } else {
                                render_attachment_card(ui, theme, att, actions);
                            }
                        }

                        // Proportional progress-bar Poll
                        if let Some(poll) = &msg.poll {
                            ui.add_space(4.0);
                            render_poll_card(ui, theme, poll, actions);
                        }

                        render_message_previews(ui, theme, msg, &mut link, actions);

                        // Reactions + thread count chip (Go-style pill chips: min 34x28, r14, 11.9px)
                        if !msg.reactions.is_empty() || msg.thread_count > 0 {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                                for rx in &msg.reactions {
                                    let label = format!(
                                        "{} {}",
                                        sanitize_display_text(&rx.emoji),
                                        rx.count
                                    );
                                    let g = ui.painter().layout_no_wrap(
                                        label.clone(),
                                        theme.typography.body_font(11.9),
                                        if rx.reacted_by_self {
                                            c.accent
                                        } else {
                                            c.text_dim
                                        },
                                    );
                                    let pw = (g.size().x + 18.0).max(34.0);
                                    let (pr, presp) =
                                        ui.allocate_exact_size(vec2(pw, 26.0), Sense::click());
                                    presp.widget_info(|| {
                                        WidgetInfo::selected(
                                            Role::Button,
                                            true,
                                            rx.reacted_by_self,
                                            &label,
                                        )
                                    });
                                    if ui.is_rect_visible(pr) {
                                        let bg = if rx.reacted_by_self {
                                            c.accent_dim
                                        } else if presp.hovered() {
                                            c.bg_hover
                                        } else {
                                            c.bg_panel
                                        };
                                        let bd = if rx.reacted_by_self {
                                            c.border_accent
                                        } else {
                                            c.border
                                        };
                                        ui.painter().rect(
                                            pr,
                                            CornerRadius::same(13),
                                            bg,
                                            Stroke::new(1.0, bd),
                                            StrokeKind::Inside,
                                        );
                                        ui.painter().galley(
                                            pos2(
                                                pr.center().x - g.size().x * 0.5,
                                                pr.center().y - g.size().y * 0.5,
                                            ),
                                            g,
                                            if rx.reacted_by_self {
                                                c.accent
                                            } else {
                                                c.text_dim
                                            },
                                        );
                                    }
                                    if presp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                                        actions.push(UiAction::ToggleReaction {
                                            message_id: msg.id,
                                            emoji: rx.emoji.clone(),
                                        });
                                    }
                                }
                                if msg.thread_count > 0 {
                                    let thread_label = format!("{} replies", msg.thread_count);
                                    if button_enabled(
                                        ui,
                                        theme,
                                        &thread_label,
                                        ButtonVariant::Ghost,
                                        allow_thread_drawer,
                                    )
                                    .clicked()
                                    {
                                        *open_thread_local = Some(msg.id);
                                    }
                                }
                            });
                        }
                    });
                });
            })
            .response;

        // Floating overlay hover action bar (`midnight.css .msg-actions`, top-right of row, zero layout shift).
        // Buttons stay mounted for keyboard focus traversal; only visuals are gated on `show_toolbar`.
        let btn_count = 5
            + usize::from(allow_thread_drawer)
            + usize::from(msg.can_edit())
            + usize::from(can_delete);
        let bar_w = (btn_count as f32) * 26.0 + 8.0;
        let bar_rect = Rect::from_min_size(
            pos2(
                (frame_resp.rect.right() - bar_w - 6.0).max(frame_resp.rect.left() + 4.0),
                // Never below the row: that would make a half scrolled-out row taller every frame.
                (frame_resp.rect.top() - 6.0)
                    .max(ui.clip_rect().top())
                    .min(frame_resp.rect.bottom() - 26.0),
            ),
            vec2(bar_w, 26.0),
        );
        if show_toolbar {
            ui.painter().rect(
                bar_rect,
                CornerRadius::same(7),
                c.bg_panel,
                c.border_stroke(),
                StrokeKind::Inside,
            );
        }
        // A child, not a scope: the bar must never add to the height of the row.
        ui.new_child(egui::UiBuilder::new().max_rect(bar_rect.shrink(2.0)))
            .scope(|ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let copy_r = icon_button_sized_visible(
                        ui,
                        theme,
                        Icon::Copy,
                        "Copy message text",
                        vec2(24.0, 22.0),
                        false,
                        false,
                        show_toolbar,
                    );
                    any_action_focused |= copy_r.has_focus();
                    if copy_r.clicked() {
                        ui.ctx().copy_text(safe_body.clone());
                        actions.push(UiAction::CopyMessageText(msg.id));
                    }

                    let react_r = icon_button_sized_visible(
                        ui,
                        theme,
                        Icon::Emoji,
                        "Quick react",
                        vec2(24.0, 22.0),
                        false,
                        false,
                        show_toolbar,
                    );
                    any_action_focused |= react_r.has_focus();
                    if react_r.clicked() {
                        actions.push(UiAction::ToggleReaction {
                            message_id: msg.id,
                            emoji: "👍".to_owned(),
                        });
                    }

                    if !msg.unquotable {
                        let reply_r = icon_button_sized_visible(
                            ui,
                            theme,
                            Icon::Reply,
                            "Reply to message",
                            vec2(24.0, 22.0),
                            false,
                            false,
                            show_toolbar,
                        );
                        any_action_focused |= reply_r.has_focus();
                        if reply_r.clicked() {
                            actions.push(UiAction::ReplyToMessage(msg.id));
                        }
                    }

                    if allow_thread_drawer {
                        let thread_r = icon_button_sized_visible(
                            ui,
                            theme,
                            Icon::Thread,
                            "Open thread",
                            vec2(24.0, 22.0),
                            false,
                            false,
                            show_toolbar,
                        );
                        any_action_focused |= thread_r.has_focus();
                        if thread_r.clicked() {
                            *open_thread_local = Some(msg.id);
                        }
                    }

                    let pin_r = icon_button_sized_visible(
                        ui,
                        theme,
                        Icon::Pin,
                        if msg.pinned {
                            "Unpin message"
                        } else {
                            "Pin message"
                        },
                        vec2(24.0, 22.0),
                        msg.pinned,
                        false,
                        show_toolbar,
                    );
                    any_action_focused |= pin_r.has_focus();
                    if pin_r.clicked() {
                        actions.push(UiAction::TogglePinMessage(msg.id));
                    }

                    let save_r = icon_button_sized_visible(
                        ui,
                        theme,
                        Icon::Bookmark,
                        if msg.saved {
                            "Remove from saved"
                        } else {
                            "Save message"
                        },
                        vec2(24.0, 22.0),
                        msg.saved,
                        false,
                        show_toolbar,
                    );
                    any_action_focused |= save_r.has_focus();
                    if save_r.clicked() {
                        actions.push(UiAction::ToggleSaveMessage(msg.id));
                    }

                    if msg.can_edit() {
                        let edit_r = icon_button_sized_visible(
                            ui,
                            theme,
                            Icon::Edit,
                            "Edit message",
                            vec2(24.0, 22.0),
                            false,
                            false,
                            show_toolbar,
                        );
                        any_action_focused |= edit_r.has_focus();
                        if edit_r.clicked() {
                            start_editing(ui, msg);
                        }
                    }

                    if can_delete {
                        let del_r = icon_button_sized_visible(
                            ui,
                            theme,
                            Icon::Trash,
                            "Delete message",
                            vec2(24.0, 22.0),
                            false,
                            true,
                            show_toolbar,
                        );
                        any_action_focused |= del_r.has_focus();
                        if del_r.clicked() {
                            actions.push(UiAction::DeleteMessage(msg.id));
                        }
                    }
                });
            });

        frame_resp.container_context_menu(|ui| {
            render_message_context_menu(
                ui,
                msg,
                allow_thread_drawer,
                can_delete,
                true,
                actions,
                open_thread_local,
            );
        });

        let now_hovered = ui.rect_contains_pointer(frame_resp.rect);
        let new_state = MessageRowHoverState {
            rect: Some(frame_resp.rect),
            any_action_focused,
        };
        ui.ctx().data_mut(|d| d.insert_temp(state_id, new_state));
        if (now_hovered != row_hovered) || (any_action_focused != prev_state.any_action_focused) {
            ui.ctx().request_repaint();
        }
    });
}

fn render_message_context_menu(
    ui: &mut Ui,
    msg: &ChatMessageItem,
    allow_thread_drawer: bool,
    can_delete: bool,
    can_pin: bool,
    actions: &mut Vec<UiAction>,
    open_thread_local: &mut Option<u64>,
) {
    ui.set_min_width(164.0);
    link_menu_items(ui, actions);
    if !msg.unquotable && ui.button("Reply").clicked() {
        actions.push(UiAction::ReplyToMessage(msg.id));
        ui.close();
    }
    if allow_thread_drawer && ui.button("Open Thread").clicked() {
        *open_thread_local = Some(msg.id);
        ui.close();
    }
    if ui.button("Copy Text").clicked() {
        ui.ctx().copy_text(sanitize_multiline_text(&msg.text));
        actions.push(UiAction::CopyMessageText(msg.id));
        ui.close();
    }
    ui.separator();
    // Private messages cannot be pinned.
    if can_pin
        && ui
            .button(if msg.pinned {
                "Unpin Message"
            } else {
                "Pin Message"
            })
            .clicked()
    {
        actions.push(UiAction::TogglePinMessage(msg.id));
        ui.close();
    }
    if ui
        .button(if msg.saved {
            "Remove from Saved"
        } else {
            "Save Message"
        })
        .clicked()
    {
        actions.push(UiAction::ToggleSaveMessage(msg.id));
        ui.close();
    }
    if msg.can_edit() && ui.button("Edit Message").clicked() {
        start_editing(ui, msg);
        ui.close();
    }
    if can_delete {
        ui.separator();
        if ui.button("Delete Message").clicked() {
            actions.push(UiAction::DeleteMessage(msg.id));
            ui.close();
        }
    }
}

fn render_receipt_icon(ui: &mut Ui, theme: &Theme, receipt: DeliveryReceipt) {
    let c = &theme.colors;
    match receipt {
        DeliveryReceipt::Sending => {
            ui.label(
                egui::RichText::new("…")
                    .size(theme.typography.xs)
                    .color(c.text_faint),
            );
        }
        DeliveryReceipt::Sent => {
            inline_icon(ui, Icon::Check, 12.0, c.text_faint);
        }
        DeliveryReceipt::Delivered => {
            inline_icon(ui, Icon::DoubleCheck, 13.0, c.text_dim);
        }
        DeliveryReceipt::Read => {
            inline_icon(ui, Icon::DoubleCheck, 13.0, c.accent);
        }
        DeliveryReceipt::Failed => {
            inline_icon(ui, Icon::Warning, 12.0, c.danger);
        }
    }
}

fn render_reply_chip(ui: &mut Ui, theme: &Theme, reply: &crate::model::ReplyPreview) {
    let c = &theme.colors;
    let safe_reply_author = sanitize_display_text(&reply.author_name);
    let safe_excerpt = sanitize_display_text(&reply.excerpt);
    let frame = egui::Frame::NONE
        .fill(c.bg_panel)
        .corner_radius(CornerRadius::same(3))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                inline_icon(ui, Icon::Reply, 11.0, c.text_dim);
                ui.label(
                    egui::RichText::new(format!("{safe_reply_author}: {safe_excerpt}"))
                        .size(12.0)
                        .color(c.text_dim),
                );
            });
        });
    let r = frame.response.rect;
    ui.painter().vline(
        r.left() + 1.0,
        r.top()..=r.bottom(),
        Stroke::new(2.0, c.accent),
    );
}
