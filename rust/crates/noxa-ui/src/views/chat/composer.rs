//! Message composer.

use egui::{
    CornerRadius, CursorIcon, Key, Rect, ScrollArea, Sense, TextEdit, Ui, Vec2, WidgetInfo,
    accesskit::Role, vec2,
};

use crate::model::{
    CenterViewMode, ComposerScope, ConversationKey, ReplyPreview, ServerTabState, UiAction,
    sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{Icon, icon_button_sized, paint_icon};

/// Emits the send action for `text`, addressed to the visible conversation.
pub(super) fn submit_message(
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    text: String,
    reply_to: Option<ReplyPreview>,
) {
    let (channel_id, dm_id, scope) = match srv.visible_conversation() {
        ConversationKey::Channel(id) => (id, None, ComposerScope::Channel),
        ConversationKey::Server => (0, None, ComposerScope::Server),
        ConversationKey::Direct(id) => (0, Some(id), ComposerScope::Direct),
        ConversationKey::Nowhere => {
            srv.composer_text = text;
            srv.reply_to = reply_to;
            return;
        }
    };
    let reply_to_id = reply_to.as_ref().map(|r| r.message_id);
    srv.send_error = None;
    srv.last_submitted_draft = Some((text.clone(), reply_to));
    actions.push(UiAction::SendMessage {
        channel_id,
        dm_id,
        scope,
        text,
        reply_to_id,
    });
}

/// Multi-line Shift+Enter composer matching Go `workspace.css:171-202` (`go-workspace.png`):
/// Separate reply bar above; `[Scope ▾] [Message <name>…] [Attach] [Mic] [Poll] [Emoji] [Send icon]`.
pub(super) fn render_composer(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    embedded: bool,
) {
    let c = &theme.colors;
    srv.sync_composer();
    let in_dm_mode = !embedded && srv.center_mode == CenterViewMode::DirectMessages;
    let direct_in_channel = !in_dm_mode && !embedded && srv.composer_scope == ComposerScope::Direct;
    let explicit_dm = if in_dm_mode || direct_in_channel {
        srv.active_dm()
            .map(|dm| (dm.id.clone(), sanitize_display_text(&dm.title)))
    } else {
        None
    };
    let active_dm_id = explicit_dm.as_ref().map(|(id, _)| id.clone());
    let can_compose = (!in_dm_mode && !direct_in_channel) || active_dm_id.is_some();

    // Separate reply preview bar above the composer (`style.css:327-382`)
    if let Some(reply) = srv.reply_to.clone() {
        egui::Frame::NONE
            .fill(c.bg_panel)
            .stroke(c.border_stroke())
            .corner_radius(CornerRadius::same(7))
            .outer_margin(egui::Margin {
                left: if embedded { 10 } else { 18 },
                right: if embedded { 10 } else { 18 },
                top: 4,
                bottom: 0,
            })
            .inner_margin(egui::Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "Replying to {}: {}",
                                sanitize_display_text(&reply.author_name),
                                sanitize_display_text(&reply.excerpt)
                            ))
                            .size(12.0)
                            .color(c.text_dim),
                        )
                        .truncate(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icon_button_sized(
                            ui,
                            theme,
                            Icon::Close,
                            "Cancel reply",
                            vec2(20.0, 20.0),
                            false,
                            false,
                        )
                        .clicked()
                        {
                            srv.reply_to = None;
                        }
                    });
                });
            });
    }

    let outer_h = if embedded { 10 } else { 18 };
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(12))
        .outer_margin(egui::Margin {
            left: outer_h,
            right: outer_h,
            top: 10,
            bottom: if embedded { 8 } else { 16 },
        })
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;

                // 1. Scope selector on the left (`This channel`, `Entire server`)
                // Privacy guard: Direct messages are composed inside the Direct Messages
                // view with an explicit visible recipient, never silently from a channel.
                if !in_dm_mode && !embedded {
                    let prev_scope = srv.composer_scope;
                    egui::ComboBox::from_id_salt("composer-scope")
                        .selected_text(
                            egui::RichText::new(srv.composer_scope.label())
                                .size(12.0)
                                .color(c.text),
                        )
                        .width(126.0)
                        .show_ui(ui, |ui| {
                            for scope in [ComposerScope::Channel, ComposerScope::Server] {
                                ui.selectable_value(&mut srv.composer_scope, scope, scope.label());
                            }
                        });
                    if srv.composer_scope != prev_scope {
                        actions.push(UiAction::SetComposerScope(srv.composer_scope));
                        srv.sync_composer();
                    }
                    // If `ComposerScope::Direct` was set externally while in channel view,
                    // show an explicit visible recipient indicator so no DM can be sent blindly.
                    if direct_in_channel {
                        let recip_label = explicit_dm
                            .as_ref()
                            .map(|(_, title)| format!("To: {title}"))
                            .unwrap_or_else(|| "To: Select recipient…".to_owned());
                        ui.label(egui::RichText::new(recip_label).size(12.0).color(
                            if active_dm_id.is_some() {
                                c.accent
                            } else {
                                c.warn
                            },
                        ));
                    }
                }

                // 2. Frameless text input in the center (`Message <name>…`)
                let channel_name = srv
                    .active_channel()
                    .map(|ch| sanitize_display_text(&ch.name))
                    .unwrap_or_else(|| "channel".to_owned());
                let placeholder = if !can_compose {
                    "Select a conversation to send a direct message…".to_owned()
                } else if in_dm_mode {
                    "Message (end-to-end encrypted)…".to_owned()
                } else if embedded {
                    format!("Message {channel_name}…")
                } else {
                    match srv.composer_scope {
                        ComposerScope::Server => "Message everyone…".to_owned(),
                        ComposerScope::Direct => explicit_dm
                            .as_ref()
                            .map(|(_, title)| format!("Direct message {title}…"))
                            .unwrap_or_else(|| {
                                "Select a conversation to send a direct message…".to_owned()
                            }),
                        ComposerScope::Channel => format!("Message {channel_name}…"),
                    }
                };

                // Per conversation: the undo history must not bring back text of another one.
                let composer_id = ui.make_persistent_id((
                    if embedded {
                        "stage-chat-composer-input"
                    } else {
                        "chat-composer-input"
                    },
                    srv.tab_id.as_str(),
                    &srv.composer_key,
                ));
                let is_focused = ui.memory(|m| m.has_focus(composer_id));
                // Consume plain Enter (never Shift+Enter!) using the modifiers
                // recorded on the Enter key event itself so a Shift change before
                // the frame runs never misclassifies plain Enter vs Shift+Enter.
                let plain_enter_pressed = can_compose
                    && is_focused
                    && ui.input_mut(|i| {
                        if let Some(pos) = i.events.iter().position(|ev| {
                            matches!(
                                ev,
                                egui::Event::Key {
                                    key: Key::Enter,
                                    pressed: true,
                                    modifiers,
                                    ..
                                } if !modifiers.shift
                                    && !modifiers.ctrl
                                    && !modifiers.alt
                                    && !modifiers.command
                                    && !modifiers.mac_cmd
                            )
                        }) {
                            i.events.remove(pos);
                            true
                        } else {
                            false
                        }
                    });

                let char_count = srv.composer_text.chars().count();
                let show_counter = char_count > 1200;
                let right_icons_w = if embedded {
                    72.0
                } else if in_dm_mode {
                    152.0
                } else {
                    188.0
                };
                let right_reserve = right_icons_w + if show_counter { 46.0 } else { 0.0 };
                let input_w = (ui.available_width() - right_reserve).max(96.0);
                let max_composer_h = (ui.ctx().content_rect().height() * 0.33).clamp(96.0, 260.0);
                let resp = ScrollArea::vertical()
                    .id_salt(if embedded {
                        "stage-chat-composer-scroll"
                    } else {
                        "chat-composer-scroll"
                    })
                    .max_height(max_composer_h)
                    .show(ui, |ui| {
                        ui.add_enabled(
                            can_compose,
                            TextEdit::multiline(&mut srv.composer_text)
                                .id(composer_id)
                                .frame(egui::Frame::NONE)
                                .desired_rows(1)
                                .hint_text(&placeholder)
                                .desired_width(input_w)
                                .font(theme.typography.body_font(theme.typography.body)),
                        )
                    })
                    .inner;
                resp.widget_info(|| {
                    let mut info = WidgetInfo::text_edit(
                        can_compose,
                        &srv.composer_text,
                        &srv.composer_text,
                        &placeholder,
                    );
                    info.label = Some("Message composer".to_owned());
                    info
                });

                if show_counter {
                    ui.label(
                        egui::RichText::new(format!("{char_count}"))
                            .font(theme.typography.mono_font(10.5))
                            .color(if char_count > 3800 {
                                c.danger
                            } else {
                                c.text_faint
                            }),
                    );
                }

                // 3. Right-side action icons (Attach, Voice, Poll, Emoji) + Cyan Send Icon
                if icon_button_sized(
                    ui,
                    theme,
                    if in_dm_mode { Icon::Plus } else { Icon::Attach },
                    "Attach files",
                    vec2(32.0, 34.0),
                    false,
                    false,
                )
                .clicked()
                    && can_compose
                {
                    actions.push(UiAction::TriggerAttachFiles);
                }

                if !embedded {
                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Mic,
                        "Record voice message",
                        vec2(32.0, 34.0),
                        false,
                        false,
                    )
                    .clicked()
                        && can_compose
                    {
                        actions.push(UiAction::TriggerVoiceNote);
                    }
                    if !in_dm_mode
                        && icon_button_sized(
                            ui,
                            theme,
                            Icon::Poll,
                            "Create poll",
                            vec2(32.0, 34.0),
                            false,
                            false,
                        )
                        .clicked()
                    {
                        actions.push(UiAction::OpenCreatePoll);
                    }
                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Emoji,
                        "Open emoji picker",
                        vec2(32.0, 34.0),
                        false,
                        false,
                    )
                    .clicked()
                        && can_compose
                    {
                        actions.push(UiAction::OpenEmojiPicker);
                    }
                }

                let can_send = can_compose && !srv.composer_text.trim().is_empty();
                let enter_submit = plain_enter_pressed && can_send;
                let (send_rect, send_resp) = ui.allocate_exact_size(
                    vec2(32.0, 34.0),
                    if can_send {
                        Sense::click()
                    } else {
                        Sense::hover()
                    },
                );
                send_resp.widget_info(|| WidgetInfo::labeled(Role::Button, can_send, "Send"));
                if ui.is_rect_visible(send_rect) {
                    if can_send && send_resp.hovered() {
                        ui.painter()
                            .rect_filled(send_rect, CornerRadius::same(6), c.bg_hover);
                    }
                    let icon_col = if can_send {
                        c.accent
                    } else {
                        c.accent.gamma_multiply(0.4)
                    };
                    paint_icon(
                        ui,
                        Icon::Send,
                        Rect::from_center_size(send_rect.center(), Vec2::splat(19.0)),
                        icon_col,
                    );
                }
                let send_clicked = send_resp
                    .on_hover_cursor(if can_send {
                        CursorIcon::PointingHand
                    } else {
                        CursorIcon::Default
                    })
                    .on_hover_text("Send message")
                    .clicked()
                    && can_send;

                if enter_submit || send_clicked {
                    let text = std::mem::take(&mut srv.composer_text);
                    let reply_preview = srv.reply_to.take();
                    submit_message(srv, actions, text, reply_preview);
                    if enter_submit {
                        resp.request_focus();
                    }
                }
            });
        });
}
