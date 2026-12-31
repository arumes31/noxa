//! Message composer.

use egui::text::{CCursor, CCursorRange};
use egui::text_edit::TextEditState;
use egui::{
    Align, CornerRadius, CursorIcon, Event, Id, ImeEvent, Key, Layout, Modifiers, Rect, ScrollArea,
    Sense, StrokeKind, TextEdit, Ui, UiBuilder, Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};

use crate::model::{
    CenterViewMode, ChatToolAction, ComposerScope, ConversationKey, ReplyPreview, ServerTabState,
    UiAction, sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{Icon, icon_button_sized, paint_icon};

/// Sends what the composer holds: text, reply and staged files.
pub(super) fn submit_draft(srv: &mut ServerTabState, actions: &mut Vec<UiAction>) {
    let text = std::mem::take(&mut srv.composer_text);
    let reply = srv.reply_to.take();
    if srv.visible_conversation() != ConversationKey::Nowhere {
        srv.outgoing_attachments
            .append(&mut srv.pending_attachments);
    }
    submit_message(srv, actions, text, reply);
}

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
    srv.remember_sent(&text);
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

/// Height of one composer line with its controls (`workspace.css #chat-scope min-height`).
const ROW_H: f32 = 36.0;
const GAP: f32 = 4.0;
/// What the messages keep of a low window while a long text is written.
const MIN_LOG_H: f32 = 80.0;
/// Below this width the message field gets its own row, as in the narrow stage panel.
const MIN_TEXT_W: f32 = 140.0;

#[derive(Clone, Copy, PartialEq)]
enum Tool {
    /// Attach files, drawn as "+" in front of the direct-message field.
    Add,
    Attach,
    Voice,
    Discussions,
    Poll,
    Gif,
    Emoji,
    Send,
}

impl Tool {
    /// Buttons that the original draws as a bordered tile.
    fn is_tile(self) -> bool {
        matches!(self, Self::Voice | Self::Discussions | Self::Poll)
    }

    fn width(self) -> f32 {
        if self.is_tile() { 36.0 } else { 32.0 }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Add | Self::Attach => "Attach files",
            Self::Voice => "Record voice message",
            Self::Discussions => "Discussions",
            Self::Poll => "Create poll",
            Self::Gif => "Send a GIF",
            Self::Emoji => "Open emoji picker",
            Self::Send => "Send message",
        }
    }
}

fn tools_width(tools: &[Tool]) -> f32 {
    tools.iter().map(|t| t.width() + GAP).sum()
}

fn render_reply_bar(ui: &mut Ui, theme: &Theme, srv: &mut ServerTabState, side: i8) {
    let Some(reply) = srv.reply_to.clone() else {
        return;
    };
    let c = &theme.colors;
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(7))
        .outer_margin(egui::Margin {
            left: side,
            right: side,
            top: 4,
            bottom: 0,
        })
        .inner_margin(egui::Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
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
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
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
                    });
                });
            });
        });
}

/// Takes an Enter without Shift out of the input (Ctrl and Alt send as well, as
/// in `main.js`), unless an input method still composes text: that Enter only
/// confirms the composition.
pub(super) fn take_submit_key(ui: &Ui, composer_id: Id) -> bool {
    let composing_id = composer_id.with("ime-composing");
    let was_composing = ui
        .data(|d| d.get_temp::<bool>(composing_id))
        .unwrap_or_default();
    let (composing, saw_ime, enter) = ui.input_mut(|i| {
        let mut composing = was_composing;
        let mut saw_ime = false;
        for event in &i.events {
            if let Event::Ime(ime) = event {
                saw_ime = true;
                composing = matches!(ime, ImeEvent::Preedit { text, .. } if !text.is_empty());
            }
        }
        // The modifiers recorded on the key event itself: a Shift change before
        // the frame runs must not turn Shift+Enter into a plain Enter.
        let enter = i.events.iter().position(|ev| {
            matches!(
                ev,
                Event::Key {
                    key: Key::Enter,
                    pressed: true,
                    modifiers,
                    ..
                } if !modifiers.shift
            )
        });
        if let Some(pos) = enter {
            i.events.remove(pos);
        }
        (composing, saw_ime, enter.is_some())
    });
    ui.data_mut(|d| d.insert_temp(composing_id, composing));
    enter && !was_composing && !saw_ime
}

/// Arrow keys at the edge of the text walk through the messages sent here.
fn recall_sent(ui: &Ui, composer_id: Id, srv: &mut ServerTabState) {
    let cursor = TextEditState::load(ui.ctx(), composer_id)
        .and_then(|s| s.cursor.char_range())
        .map_or(0, |r| r.primary.index.0);
    let first_line = !srv.composer_text.chars().take(cursor).any(|c| c == '\n');
    let at_end = cursor >= srv.composer_text.chars().count();
    let recalled = if first_line
        && (cursor == 0 || srv.sent_recall.is_some())
        && ui.input(|i| i.key_pressed(Key::ArrowUp) && i.modifiers.is_none())
    {
        srv.recall_sent(true).then_some(Key::ArrowUp)
    } else if at_end
        && srv.sent_recall.is_some()
        && ui.input(|i| i.key_pressed(Key::ArrowDown) && i.modifiers.is_none())
    {
        srv.recall_sent(false).then_some(Key::ArrowDown)
    } else {
        None
    };
    if let Some(key) = recalled {
        ui.input_mut(|i| i.consume_key(Modifiers::NONE, key));
        set_cursor(ui, composer_id, srv.composer_text.chars().count());
    }
}

fn set_cursor(ui: &Ui, composer_id: Id, index: usize) {
    let mut state = TextEditState::load(ui.ctx(), composer_id).unwrap_or_default();
    state
        .cursor
        .set_char_range(Some(CCursorRange::one(CCursor::new(index))));
    state.store(ui.ctx(), composer_id);
}

/// Puts text chosen elsewhere, such as an emoji, where the caret is.
fn insert_pending(ui: &Ui, composer_id: Id, srv: &mut ServerTabState) {
    let Some(insert) = srv.composer_insert.take() else {
        return;
    };
    let count = srv.composer_text.chars().count();
    let (from, to) = TextEditState::load(ui.ctx(), composer_id)
        .and_then(|s| s.cursor.char_range())
        .map_or((count, count), |r| {
            let range = r.as_sorted_char_range();
            (range.start.0.min(count), range.end.0.min(count))
        });
    let mut text: String = srv.composer_text.chars().take(from).collect();
    text.push_str(&insert);
    text.extend(srv.composer_text.chars().skip(to));
    srv.composer_text = text;
    set_cursor(ui, composer_id, from + insert.chars().count());
    srv.composer_focus = true;
}

/// Length of the message as the server counts it, and whether it is near the limit.
fn counter_text(srv: &ServerTabState) -> Option<(String, String, bool)> {
    let text = srv.composer_text.trim();
    if text.is_empty() {
        return None;
    }
    let bytes = text.len();
    let chars = text.chars().count();
    let direct = matches!(srv.visible_conversation(), ConversationKey::Direct(_));
    let limit = if direct { 0 } else { srv.chat_max_bytes };
    Some(if limit > 0 {
        (
            format!("{chars} characters · {bytes} / {limit} bytes"),
            format!("{bytes}/{limit}"),
            bytes * 10 >= limit * 9,
        )
    } else {
        (
            format!("{chars} characters · {bytes} bytes"),
            chars.to_string(),
            false,
        )
    })
}

/// Composer row (`#chat-input-row`): scope, message field and tools on one line,
/// centred; the box grows upwards with the text and long text scrolls inside it.
/// `room` is the height of the whole chat.
pub(super) fn render_composer(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    embedded: bool,
    room: f32,
) {
    let c = &theme.colors;
    srv.sync_composer();
    let in_dm_mode = !embedded && srv.center_mode == CenterViewMode::DirectMessages;
    let direct_in_channel = !in_dm_mode && srv.composer_scope == ComposerScope::Direct;
    let recipient = (in_dm_mode || direct_in_channel)
        .then(|| srv.active_dm().map(|dm| sanitize_display_text(&dm.title)))
        .flatten();
    let can_compose = (!in_dm_mode && !direct_in_channel) || recipient.is_some();
    let side: i8 = if embedded { 10 } else { 18 };

    render_reply_bar(ui, theme, srv, side);
    // Never let a direct message leave from a channel view without its recipient in sight.
    if direct_in_channel {
        ui.horizontal(|ui| {
            ui.add_space(f32::from(side));
            let (text, color) = match &recipient {
                Some(title) => (format!("To: {title}"), c.accent),
                None => ("To: Select recipient…".to_owned(), c.warn),
            };
            ui.label(egui::RichText::new(text).size(12.0).color(color));
        });
    }

    let room = room - MIN_LOG_H - ui.min_rect().height();
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(12))
        .outer_margin(egui::Margin {
            left: side,
            right: side,
            top: if in_dm_mode { 8 } else { 12 },
            bottom: if embedded {
                8
            } else if in_dm_mode {
                16
            } else {
                18
            },
        })
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            // The margins of this frame.
            let room = room - 46.0;
            render_composer_row(
                ui,
                theme,
                srv,
                actions,
                in_dm_mode,
                can_compose,
                recipient,
                room,
            );
        });
}

#[allow(clippy::too_many_arguments)]
fn render_composer_row(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    in_dm_mode: bool,
    can_compose: bool,
    recipient: Option<String>,
    room: f32,
) {
    let c = &theme.colors;
    let font = theme.typography.body_font(theme.typography.body);
    // Per conversation: the undo history must not bring back text of another one.
    let composer_id =
        ui.make_persistent_id(("composer-input", srv.tab_id.as_str(), &srv.composer_key));
    let focused = ui.memory(|m| m.has_focus(composer_id));
    let submit_key = can_compose && focused && take_submit_key(ui, composer_id);
    if can_compose && focused {
        recall_sent(ui, composer_id, srv);
    }
    insert_pending(ui, composer_id, srv);

    let (lead, tools): (&[Tool], &[Tool]) = if in_dm_mode {
        (
            &[Tool::Add],
            &[Tool::Voice, Tool::Gif, Tool::Emoji, Tool::Send],
        )
    } else {
        (
            &[],
            &[
                Tool::Attach,
                Tool::Voice,
                Tool::Discussions,
                Tool::Poll,
                Tool::Emoji,
                Tool::Send,
            ],
        )
    };
    let width = ui.available_width();
    let scope_w = if in_dm_mode { 0.0 } else { 121.0 };
    let lead_w = tools_width(lead) + if scope_w > 0.0 { scope_w + GAP } else { 0.0 };
    let tools_w = tools_width(tools);
    let stacked = width - lead_w - tools_w < MIN_TEXT_W;
    // Too narrow even for selector and tools side by side: the selector gets a row too.
    let scope_row = scope_w > 0.0 && width < lead_w + tools_w;

    let counter = counter_text(srv);
    let counter_font = theme.typography.mono_font(10.5);
    let free = if stacked {
        width
    } else {
        width - lead_w - tools_w
    };
    let counter = counter.map(|(long, short, warn)| {
        let color = if warn { c.danger } else { c.text_faint };
        let measure = |text: &str| {
            ui.painter()
                .layout_no_wrap(text.to_owned(), counter_font.clone(), color)
        };
        let galley = measure(&long);
        let galley = if galley.size().x > free * 0.4 {
            measure(&short)
        } else {
            galley
        };
        (long, galley, color)
    });
    let counter_w = counter.as_ref().map_or(0.0, |(_, g, _)| g.size().x + 12.0);
    let text_w = (free - counter_w).max(60.0);

    // The field is as high as its text, up to a third of the window (`max-height: 33vh`).
    let text_h = ui
        .painter()
        .layout(
            srv.composer_text.clone(),
            font.clone(),
            c.text,
            text_w - 16.0,
        )
        .size()
        .y;
    let rows_h = match (stacked, scope_row) {
        (false, _) => 0.0,
        (true, false) => GAP + ROW_H,
        (true, true) => (GAP + ROW_H) * 2.0,
    };
    let max_h = (ui.content_rect().height() * 0.33)
        .min(room - rows_h)
        // Two lines always fit.
        .max(ROW_H * 1.6);
    let pad_y = ((ROW_H - ui.fonts_mut(|f| f.row_height(&font))) / 2.0).max(0.0);
    let field_h = (text_h + pad_y * 2.0).clamp(ROW_H, max_h);
    let total_h = field_h + rows_h;
    let (row, _) = ui.allocate_exact_size(vec2(width, total_h), Sense::hover());
    let line_y = if stacked {
        row.bottom() - ROW_H / 2.0
    } else {
        row.center().y
    };
    let slot = |x: f32, w: f32| Rect::from_center_size(pos2(x + w / 2.0, line_y), vec2(w, ROW_H));

    let mut x = row.left();
    if scope_w > 0.0 {
        let up = if scope_row { GAP + ROW_H } else { 0.0 };
        let rect = slot(x, scope_w).translate(vec2(0.0, -up));
        scope_selector(ui, theme, srv, actions, rect);
        x += scope_w + GAP;
    }
    let can_send = can_compose
        && (!srv.composer_text.trim().is_empty() || !srv.pending_attachments.is_empty());
    let mut send = submit_key && can_send;
    for &tool in lead {
        tool_button(ui, theme, actions, slot(x, tool.width()), tool, can_compose);
        x += tool.width() + GAP;
    }

    let field_x = if stacked { row.left() } else { x };
    let field = Rect::from_min_size(pos2(field_x, row.top()), vec2(text_w, field_h));
    let placeholder = placeholder(srv, in_dm_mode, recipient);
    let resp = ui
        .scope_builder(UiBuilder::new().max_rect(field), |ui| {
            ScrollArea::vertical()
                .id_salt("composer-scroll")
                .max_height(field_h)
                .min_scrolled_height(field_h)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.add_enabled(
                        can_compose,
                        TextEdit::multiline(&mut srv.composer_text)
                            .id(composer_id)
                            .frame(egui::Frame::NONE.inner_margin(vec2(8.0, pad_y)))
                            .desired_rows(1)
                            .hint_text(&placeholder)
                            .desired_width(text_w)
                            .font(font),
                    )
                })
                .inner
        })
        .inner;
    resp.widget_info(|| {
        let text = &srv.composer_text;
        let mut info = WidgetInfo::text_edit(can_compose, text, text, &placeholder);
        info.label = Some("Message composer".to_owned());
        info
    });
    if resp.changed() {
        srv.sent_recall = None;
        actions.push(UiAction::ChatTool(ChatToolAction::Typing));
    }
    if can_compose && resp.has_focus() && ui.input(|i| i.events.iter().any(is_image_paste)) {
        actions.extend(ui.input(|i| {
            let images = i.events.iter().filter_map(|e| match e {
                Event::PasteImage(image) => Some(UiAction::ChatTool(ChatToolAction::StageImage(
                    image.clone(),
                ))),
                _ => None,
            });
            images.collect::<Vec<_>>()
        }));
    }

    if let Some((long, galley, color)) = counter {
        let rect = Rect::from_center_size(
            pos2(
                field.right() + counter_w / 2.0,
                if stacked { field.center().y } else { line_y },
            ),
            galley.size(),
        );
        ui.painter().galley(rect.min, galley, color);
        let resp = ui.interact(rect, composer_id.with("counter"), Sense::hover());
        resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, &long));
        resp.on_hover_text(format!(
            "{long}\nThe server limits channel and server messages by UTF-8 bytes. Emoji and accented letters can use multiple bytes."
        ));
    }

    let mut x = row.right() - tools_w + GAP;
    for &tool in tools {
        let rect = slot(x, tool.width());
        if tool == Tool::Send {
            send |= send_button(ui, theme, rect, can_send);
        } else {
            // Threads belong to a channel; server chat has none.
            let usable = tool != Tool::Discussions
                || matches!(srv.visible_conversation(), ConversationKey::Channel(1..));
            tool_button(ui, theme, actions, rect, tool, can_compose && usable);
        }
        x += tool.width() + GAP;
    }

    if send {
        submit_draft(srv, actions);
        srv.composer_focus = true;
    }
    if srv.composer_focus && can_compose && ui.memory(|m| m.allows_interaction(ui.layer_id())) {
        srv.composer_focus = false;
        resp.request_focus();
    }
}

fn is_image_paste(event: &Event) -> bool {
    matches!(event, Event::PasteImage(_))
}

fn placeholder(srv: &ServerTabState, in_dm_mode: bool, recipient: Option<String>) -> String {
    match (recipient, srv.composer_scope) {
        (Some(_), _) if in_dm_mode => "Message (end-to-end encrypted)…".to_owned(),
        (Some(title), _) => format!("Direct message {title}…"),
        (None, ComposerScope::Direct) => {
            "Select a conversation to send a direct message…".to_owned()
        }
        (None, _) if in_dm_mode => "Select a conversation to send a direct message…".to_owned(),
        (None, ComposerScope::Server) => "Message everyone…".to_owned(),
        (None, ComposerScope::Channel) => {
            let name = srv.active_channel().map_or_else(
                || "channel".to_owned(),
                |ch| sanitize_display_text(&ch.name),
            );
            format!("Message {name}…")
        }
    }
}

fn scope_selector(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    rect: Rect,
) {
    let before = srv.composer_scope;
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::left_to_right(Align::Center)),
        |ui| {
            ui.spacing_mut().interact_size.y = ROW_H;
            // One height for selector and buttons, also where the theme pads its buttons more.
            ui.spacing_mut().button_padding.y = 0.0;
            egui::ComboBox::from_id_salt("composer-scope")
                .selected_text(
                    egui::RichText::new(srv.composer_scope.label())
                        .size(theme.typography.sm)
                        .color(theme.colors.text),
                )
                .width(rect.width())
                .show_ui(ui, |ui| {
                    for scope in [ComposerScope::Channel, ComposerScope::Server] {
                        ui.selectable_value(&mut srv.composer_scope, scope, scope.label());
                    }
                });
        },
    );
    if srv.composer_scope != before {
        actions.push(UiAction::SetComposerScope(srv.composer_scope));
        srv.sync_composer();
    }
}

fn tool_button(
    ui: &mut Ui,
    theme: &Theme,
    actions: &mut Vec<UiAction>,
    rect: Rect,
    tool: Tool,
    enabled: bool,
) {
    let c = &theme.colors;
    if tool.is_tile() {
        ui.painter().rect(
            rect,
            CornerRadius::same(theme.radius.sm),
            c.bg_hover,
            c.border_stroke(),
            StrokeKind::Inside,
        );
    }
    let resp = ui
        .scope_builder(UiBuilder::new().max_rect(rect), |ui| {
            if !enabled {
                ui.disable();
            }
            match tool {
                Tool::Gif => {
                    let resp = ui.add_sized(
                        rect.size(),
                        egui::Button::new(
                            egui::RichText::new("GIF")
                                .font(theme.typography.bold_font(11.0))
                                .color(c.text_dim),
                        )
                        .frame(false),
                    );
                    resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, tool.label()));
                    resp
                }
                _ => {
                    let icon = match tool {
                        Tool::Add => Icon::Plus,
                        Tool::Attach => Icon::Attach,
                        Tool::Voice => Icon::Mic,
                        Tool::Discussions => Icon::Thread,
                        Tool::Poll => Icon::Poll,
                        _ => Icon::Emoji,
                    };
                    icon_button_sized(ui, theme, icon, tool.label(), rect.size(), false, false)
                }
            }
        })
        .inner;
    if resp.clicked() && enabled {
        actions.push(match tool {
            Tool::Add | Tool::Attach => UiAction::TriggerAttachFiles,
            Tool::Gif => UiAction::ChatTool(ChatToolAction::AttachGif),
            Tool::Voice => UiAction::TriggerVoiceNote,
            Tool::Discussions => UiAction::ChatTool(ChatToolAction::OpenDiscussions),
            Tool::Poll => UiAction::OpenCreatePoll,
            _ => UiAction::OpenEmojiPicker,
        });
    }
}

fn send_button(ui: &mut Ui, theme: &Theme, rect: Rect, can_send: bool) -> bool {
    let c = &theme.colors;
    let sense = if can_send {
        Sense::click()
    } else {
        Sense::hover()
    };
    let resp = ui
        .scope_builder(UiBuilder::new().max_rect(rect), |ui| {
            ui.allocate_exact_size(rect.size(), sense).1
        })
        .inner;
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, can_send, "Send"));
    if can_send && resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), c.bg_hover);
    }
    paint_icon(
        ui,
        Icon::Send,
        Rect::from_center_size(rect.center(), Vec2::splat(19.0)),
        if can_send {
            c.accent
        } else {
            c.accent.gamma_multiply(0.4)
        },
    );
    resp.on_hover_cursor(if can_send {
        CursorIcon::PointingHand
    } else {
        CursorIcon::Default
    })
    .on_hover_text(Tool::Send.label())
    .clicked()
}
