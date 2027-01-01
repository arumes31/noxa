//! Virtualized message log (row-height cache) with typing, send-error and composer panel.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use egui::{Id, ScrollArea, Ui, accesskit::Role};

use super::attachments::PICTURE_SIZE;
use super::attachments::publish_playback;
use super::composer::{render_composer, submit_draft, submit_message};
use super::dm::render_arctic_typing_bubble;
use super::lightbox::render_lightbox;
use super::link_preview::{LinkContext, estimated_height};
use super::message_row::{
    publish_editing, render_channel_message_row, render_dm_bubble_row, take_editing,
};
use super::rich_text::reset_link_menu;
use super::tools::{render_file_strip, take_dropped_files};
use crate::animations::AnimationClock;
use crate::model::{
    CenterViewMode, ChatMessageItem, ChatToolAction, ComposerScope, ConversationKey, LinkPreviews,
    OlderMessages, OutboxState, ServerTabState, UiAction, sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, button};

/// Per-conversation measured row-height cache for variable-height virtualization.
#[derive(Clone, Default)]
struct ChatHeightCache {
    last_width: f32,
    heights: HashMap<u64, (u64, f32)>,
    /// Scroll offset, and the first visible message with its place, while the
    /// log is not at its end.
    offset: f32,
    /// The message just jumped to, marked until this time.
    marked: Option<(u64, f64)>,
    anchor: Option<(u64, f32)>,
}

/// Space above and below the messages.
const LOG_MARGIN: f32 = 14.0;
/// Height of the line above the first message.
const HISTORY_LINE: f32 = 34.0;
/// Older messages load when the log is this close to its beginning.
const LOAD_OLDER_AT: f32 = 200.0;

/// Says whether there are older messages; clicking the error tries again.
fn render_history_line(ui: &mut Ui, theme: &Theme, older: OlderMessages) -> bool {
    let rect = egui::Rect::from_min_size(
        ui.cursor().min,
        egui::vec2(ui.available_width(), HISTORY_LINE),
    );
    // Exactly the height the rows count on, without item spacing.
    ui.add_space(HISTORY_LINE);
    let builder =
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::centered_and_justified(
                egui::Direction::LeftToRight,
            ));
    let mut line = ui.new_child(builder);
    let ui = &mut line;
    let text = match older {
        OlderMessages::Failed => {
            let label = "Could not load older messages. Try again";
            return button(ui, theme, label, ButtonVariant::Ghost).clicked();
        }
        OlderMessages::None => "Beginning of the conversation",
        _ => "Loading older messages…",
    };
    ui.label(
        egui::RichText::new(text)
            .size(theme.typography.xs)
            .italics()
            .color(theme.colors.text_faint),
    );
    false
}

fn message_layout_fingerprint(
    msg: &ChatMessageItem,
    grouped: bool,
    bubble_mode: bool,
    editing: bool,
    // Whether the message has cards, and whether its video is playing.
    previews: (bool, bool),
) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    msg.is_system.hash(&mut h);
    grouped.hash(&mut h);
    bubble_mode.hash(&mut h);
    editing.hash(&mut h);
    msg.text.len().hash(&mut h);
    msg.edited.hash(&mut h);
    msg.pinned.hash(&mut h);
    msg.saved.hash(&mut h);
    msg.reply_to.is_some().hash(&mut h);
    msg.attachments.len().hash(&mut h);
    for a in &msg.attachments {
        (a.upload_progress.is_some() || a.download_progress.is_some()).hash(&mut h);
        a.is_voice_note.hash(&mut h);
        a.shows_picture().hash(&mut h);
    }
    msg.poll.as_ref().map(|p| p.options.len()).hash(&mut h);
    previews.hash(&mut h);
    msg.reactions.len().hash(&mut h);
    (msg.thread_count > 0).hash(&mut h);
    h.finish()
}

fn estimate_message_height(
    msg: &ChatMessageItem,
    row_width: f32,
    theme: &Theme,
    grouped: bool,
    bubble_mode: bool,
) -> f32 {
    let gap = if grouped { 2.0 } else { theme.spacing.row_gap };
    if msg.is_system {
        return 24.0 + gap;
    }
    let effective_w = if bubble_mode {
        (row_width * 0.72).clamp(160.0, 580.0)
    } else {
        (row_width - 76.0).max(160.0)
    };
    let avg_char_w = (theme.typography.body * 0.52).max(5.5);
    let chars_per_line = (effective_w / avg_char_w).max(16.0);
    let line_h = theme.typography.body * 1.45;
    let explicit_lines = msg
        .text
        .split('\n')
        .map(|seg| ((seg.chars().count().max(1) as f32) / chars_per_line).ceil())
        .sum::<f32>()
        .max(1.0);

    let base_h = if bubble_mode {
        40.0
    } else if grouped {
        14.0
    } else {
        42.0
    };
    let mut h = base_h + explicit_lines * line_h;
    if msg.reply_to.is_some() {
        h += 24.0;
    }
    for att in &msg.attachments {
        h += if att.is_voice_note {
            54.0
        } else if att.shows_picture() {
            PICTURE_SIZE.y + 4.0
        } else {
            62.0
        };
        if att.upload_progress.is_some() || att.download_progress.is_some() {
            h += 20.0;
        }
    }
    if let Some(poll) = &msg.poll {
        h += 44.0 + (poll.options.len() as f32) * 38.0;
    }
    if !msg.reactions.is_empty() || msg.thread_count > 0 {
        h += 36.0;
    }
    h + gap
}

/// The countdown of the message just sent here, and the way into the outbox.
fn render_outbox_strip(
    ui: &mut Ui,
    theme: &Theme,
    srv: &ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    if srv.outbox.is_empty() && srv.outbox_error.is_none() {
        return;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let here = srv.visible_conversation();
    let held = srv.outbox.iter().rev().find(|item| {
        item.state == OutboxState::Held && item.due_at > now && item.conversation == here
    });
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(16, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let mut tool = |action| actions.push(UiAction::ChatTool(action));
                if let Some(item) = held {
                    ui.ctx().request_repaint_after(Duration::from_millis(250));
                    let seconds = (item.due_at - now + 999) / 1000;
                    ui.label(
                        egui::RichText::new(format!("Sending in {seconds}s"))
                            .size(theme.typography.sm)
                            .color(theme.colors.text_dim),
                    );
                    ui.push_id(&item.id, |ui| {
                        if button(ui, theme, "Undo", ButtonVariant::Secondary).clicked() {
                            tool(ChatToolAction::CancelOutbox {
                                id: item.id.clone(),
                                edit: true,
                            });
                        }
                        if button(ui, theme, "Send now", ButtonVariant::Ghost).clicked() {
                            tool(ChatToolAction::SendOutbox(item.id.clone()));
                        }
                    });
                }
                let label = format!("Outbox ({})", srv.outbox.len());
                if button(ui, theme, &label, ButtonVariant::Ghost).clicked() {
                    tool(ChatToolAction::OpenOutbox);
                }
            });
        });
}

/// Why the current draft was not sent, and older failed messages with their own Retry.
fn render_send_errors(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let error_label = |ui: &mut Ui, text: String| {
        ui.label(
            egui::RichText::new(text)
                .size(theme.typography.sm)
                .color(theme.colors.danger),
        );
    };
    let row = egui::Frame::NONE.inner_margin(egui::Margin::symmetric(16, 4));
    let mut resend = None;
    let mut remove = None;
    for (i, failed) in srv.failed_sends.iter().enumerate() {
        ui.push_id(("failed-send", i), |ui| {
            row.show(ui, |ui| {
                ui.horizontal(|ui| {
                    if button(ui, theme, "Retry", ButtonVariant::Secondary).clicked() {
                        resend = Some(i);
                    }
                    if button(ui, theme, "Discard", ButtonVariant::Ghost).clicked() {
                        remove = Some(i);
                    }
                    let excerpt: String = failed.text.chars().take(60).collect();
                    error_label(
                        ui,
                        sanitize_display_text(&format!("Not sent: “{excerpt}” ({})", failed.error)),
                    );
                });
            });
        });
    }
    if let Some(i) = resend {
        let failed = srv.failed_sends.remove(i);
        submit_message(srv, actions, failed.text, failed.reply_to);
    } else if let Some(i) = remove {
        srv.failed_sends.remove(i);
    }
    if let Some(err) = srv.send_error.clone() {
        row.show(ui, |ui| {
            ui.horizontal(|ui| {
                let has_draft =
                    !srv.composer_text.trim().is_empty() || !srv.pending_attachments.is_empty();
                if has_draft && button(ui, theme, "Retry", ButtonVariant::Secondary).clicked() {
                    submit_draft(srv, actions);
                }
                let in_group = matches!(srv.visible_conversation(), ConversationKey::Direct(id)
                    if srv.dm_conversations.iter().any(|d| d.id == id && d.is_group));
                if !srv.connected && has_draft && !in_group {
                    if !srv.pending_attachments.is_empty() {
                        error_label(
                            ui,
                            "You are offline. Only text can be queued; remove the attachments first."
                                .to_owned(),
                        );
                    } else if button(ui, theme, "Queue when online", ButtonVariant::Secondary)
                        .clicked()
                    {
                        actions.push(UiAction::ChatTool(ChatToolAction::QueueWhenOnline));
                    }
                }
                error_label(ui, sanitize_display_text(&err));
            });
        });
    }
}

/// Shared virtualized message list + typing indicator + send-error banner + composer.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_chat_body_and_composer(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
    bubble_mode: bool,
    embedded: bool,
    allow_thread_drawer: bool,
) {
    let c = &theme.colors;
    srv.sync_composer();
    publish_playback(ui, srv.voice_playback.as_ref());
    if srv.composer_key != Some(ConversationKey::Nowhere) {
        take_dropped_files(ui, theme, actions);
    }
    reset_link_menu(ui);

    // Reserve composer at the bottom via stable Panel::bottom ID so toggling Reply
    // or send errors never drops TextEdit focus, cursor, or undo state.
    let typing_active = bubble_mode
        && srv
            .active_dm()
            .is_some_and(|dm| !dm.typing_peers.is_empty());
    let composer_default_h = 84.0
        + if srv.reply_to.is_some() { 34.0 } else { 0.0 }
        + 32.0 * (usize::from(srv.send_error.is_some()) + srv.failed_sends.len()) as f32
        + if srv.outbox.is_empty() && srv.outbox_error.is_none() {
            0.0
        } else {
            36.0
        }
        + if typing_active { 30.0 } else { 0.0 };
    let room = ui.available_height();
    let composer_panel_id = Id::unique(("noxa-chat-composer-panel", embedded));
    egui::Panel::bottom(composer_panel_id)
        .default_size(composer_default_h)
        .show_separator_line(false)
        .resizable(false)
        .frame(egui::Frame::NONE)
        .show(ui, |ui| {
            // 3-dot Arctic DM typing indicator (`arctic-dm.css #chat-typing`)
            if bubble_mode
                && let Some(dm) = srv.active_dm()
                && !dm.typing_peers.is_empty()
            {
                render_arctic_typing_bubble(ui, theme, &dm.typing_peers);
            }

            render_outbox_strip(ui, theme, srv, actions);
            render_send_errors(ui, theme, srv, actions);
            let side = if embedded { 10 } else { 18 };
            render_file_strip(ui, theme, srv, actions, side, room);
            render_composer(ui, theme, srv, actions, embedded, room);
        });

    let log_height = ui.available_height().max(1.0);

    // Apply inline search query ONLY while the search bar is open, and scope channel
    // pinned/saved filters strictly to channel chat (never silently hiding DM messages).
    let active_query = if srv.chat_search_open && !embedded {
        srv.chat_search_query.trim().to_ascii_lowercase()
    } else {
        String::new()
    };
    let apply_pin_save_filters = !embedded && !bubble_mode;
    let needs_filter = (apply_pin_save_filters && srv.pinned_only) || !active_query.is_empty();

    let filtered_indices: Option<Vec<usize>> = if needs_filter {
        Some(
            srv.messages
                .iter()
                .enumerate()
                .filter(|(_, m)| {
                    if apply_pin_save_filters && srv.pinned_only && !m.pinned {
                        return false;
                    }
                    if !active_query.is_empty()
                        && !m.text.to_ascii_lowercase().contains(&active_query)
                        && !m.author_name.to_ascii_lowercase().contains(&active_query)
                    {
                        return false;
                    }
                    true
                })
                .map(|(i, _)| i)
                .collect(),
        )
    } else {
        None
    };

    let visible_count = filtered_indices
        .as_ref()
        .map_or(srv.messages.len(), Vec::len);

    // Variable-height virtualized chat log with measured & cached per-row heights.
    let cache_id = Id::unique((
        "chat-row-heights",
        embedded,
        bubble_mode,
        srv.tab_id.as_str(),
        srv.visible_conversation(),
    ));
    let h_margin: i8 = if embedded { 10 } else { 24 };
    let row_width = (ui.available_width() - f32::from(h_margin) * 2.0).max(160.0);
    let mut cache = ui
        .ctx()
        .data(|d| d.get_temp::<ChatHeightCache>(cache_id).unwrap_or_default());
    if (cache.last_width - row_width).abs() > 1.0 {
        cache.heights.clear();
        cache.last_width = row_width;
    }

    let is_grouped_at = |pos: usize| -> bool {
        if bubble_mode || pos == 0 {
            return false;
        }
        let cur_idx = filtered_indices.as_ref().map_or(pos, |v| v[pos]);
        let prev_idx = filtered_indices.as_ref().map_or(pos - 1, |v| v[pos - 1]);
        let cur = &srv.messages[cur_idx];
        let prev = &srv.messages[prev_idx];
        let same_window = if cur.sent_at_ms > 0 && prev.sent_at_ms > 0 {
            let delta = (cur.sent_at_ms - prev.sent_at_ms).abs();
            let same_day =
                cur.sent_at_ms.div_euclid(86_400_000) == prev.sent_at_ms.div_euclid(86_400_000);
            same_day && delta <= 300_000
        } else {
            !cur.timestamp.is_empty() && cur.timestamp == prev.timestamp
        };
        !cur.is_system
            && !prev.is_system
            && cur.reply_to.is_none()
            && !cur.author_uid.is_empty()
            && cur.author_uid == prev.author_uid
            && cur.e2ee_state == prev.e2ee_state
            && same_window
    };

    let moderates = !bubble_mode
        && matches!(srv.visible_conversation(), ConversationKey::Channel(id) if srv.moderated_channels.contains(&id));
    let editing = publish_editing(ui, srv);
    // Private messages never get previews, also not in the chat next to a call.
    let private = bubble_mode || srv.center_mode == CenterViewMode::DirectMessages;
    let mut previews = std::mem::take(&mut srv.link_previews);
    let mut pictures = std::mem::take(&mut srv.pictures);
    pictures.place = srv.visible_conversation();
    let show_previews = previews.enabled && !private;
    let playing = previews.player.as_ref().map(|p| p.message_id);
    let mut no_previews = LinkPreviews::default();

    let older = srv.older_messages;
    let history_line = !needs_filter
        && match older {
            OlderMessages::Unknown => false,
            OlderMessages::None => true,
            _ => srv.connected,
        };
    let mut offsets = Vec::with_capacity(visible_count + 1);
    offsets.push(if history_line { HISTORY_LINE } else { 0.0 });
    for pos in 0..visible_count {
        let msg_idx = filtered_indices.as_ref().map_or(pos, |v| v[pos]);
        let msg = &srv.messages[msg_idx];
        let grouped = is_grouped_at(pos);
        let fp = message_layout_fingerprint(
            msg,
            grouped,
            bubble_mode,
            editing == Some(msg.id),
            (show_previews, playing == Some(msg.id)),
        );
        let h = cache
            .heights
            .get(&msg.id)
            .and_then(|&(cached_fp, cached_h)| (cached_fp == fp).then_some(cached_h))
            .unwrap_or_else(|| {
                let cards = if show_previews {
                    estimated_height(msg, row_width - 64.0)
                } else {
                    0.0
                };
                estimate_message_height(msg, row_width, theme, grouped, bubble_mode) + cards
            });
        let next = offsets.last().copied().unwrap_or(0.0) + h;
        offsets.push(next);
    }
    let total_height = offsets.last().copied().unwrap_or(0.0);

    // Rows above the first visible one appeared or were measured: stay with it.
    let id_at = |pos: usize| srv.messages[filtered_indices.as_ref().map_or(pos, |v| v[pos])].id;
    let anchor = cache.anchor.and_then(|(id, y)| {
        let pos = (0..visible_count).find(|&pos| id_at(pos) == id)?;
        Some((pos, offsets[pos] - y))
    });
    let moved = anchor.map(|(_, by)| by).filter(|by| by.abs() > 0.5);

    let jump = srv
        .highlighted_msg_id
        .and_then(|id| (0..visible_count).find(|&pos| id_at(pos) == id));
    let reveal = std::mem::take(&mut previews.reveal_player)
        .then(|| (0..visible_count).find(|&pos| playing == Some(id_at(pos))))
        .flatten();
    let scroll_to = match (reveal, jump) {
        (Some(pos), _) => Some(offsets[pos]),
        (None, Some(pos)) => Some(offsets[pos] - log_height / 3.0),
        (None, None) => moved.map(|by| cache.offset + by),
    };
    let now = ui.input(|i| i.time);
    let marked = cache.marked.filter(|&(_, until)| now < until);

    let list_builder = egui::UiBuilder::new()
        .id_salt(if embedded {
            "embedded-chat-log"
        } else {
            "virtual-chat-log"
        })
        .accessibility_role(Role::List)
        .accessibility_label("Message history");

    let mut height_changed = false;
    let mut open_thread_local: Option<u64> = None;

    let mut retry_older = false;
    let scrolled = ui.scope_builder(list_builder, |ui| {
        let mut area = ScrollArea::vertical();
        if let Some(y) = scroll_to {
            // The new place can lie past the end of the old content; without this
            // the area takes it for a pull over the edge and springs back.
            ui.spacing_mut().scroll.kinetic.rubber_band = false;
            area = area.vertical_scroll_offset(y.max(0.0));
        }
        // Every conversation has its own place; a new one starts at the end.
        area.id_salt(cache_id)
            .max_height(log_height)
            // The area would else draw over the composer of a low window.
            .min_scrolled_height(log_height)
            .auto_shrink([false, false])
            // At the end the area would ignore the place to jump to.
            .stick_to_bottom(jump.is_none() && reveal.is_none())
            .show_viewport(ui, |ui, viewport| {
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(h_margin, LOG_MARGIN as i8))
                    .show(ui, |ui| {
                        ui.set_min_width(row_width);
                        if visible_count == 0 {
                            let has_filter = !srv.chat_search_query.trim().is_empty();
                            let empty_msg = if has_filter {
                                "No messages match your search."
                            } else if srv.center_mode == CenterViewMode::DirectMessages {
                                if srv.active_dm().is_none() {
                                    "Select a direct message conversation from the sidebar."
                                } else {
                                    "No messages in this conversation yet."
                                }
                            } else if srv.composer_scope == ComposerScope::Server {
                                "No server-wide messages yet."
                            } else if srv.active_channel_id <= 0 && srv.voice_channel_id <= 0 {
                                "Join a channel to see its chat — or pick Server below."
                            } else if srv
                                .active_channel()
                                .is_some_and(|ch| ch.system_kind == "home")
                            {
                                "Chat is disabled in the Lobby. Join a voice channel, use a text channel, or send a direct message."
                            } else {
                                "No messages in this channel yet."
                            };
                            ui.label(
                                egui::RichText::new(empty_msg)
                                    .size(13.0)
                                    .italics()
                                    .color(c.text_faint),
                            );
                            return;
                        }

                        let first = offsets
                            .partition_point(|&y| y < viewport.min.y)
                            .saturating_sub(2)
                            .min(visible_count);
                        let last = (offsets.partition_point(|&y| y <= viewport.max.y) + 1)
                            .min(visible_count);

                        let mut top_space = offsets[first];
                        if first == 0 && history_line {
                            retry_older = render_history_line(ui, theme, older);
                            top_space = 0.0;
                        }
                        if top_space > 0.0 {
                            ui.add_space(top_space);
                        }

                        let mut rendered_delta = 0.0_f32;
                        for pos in first..last {
                            let msg_idx = filtered_indices.as_ref().map_or(pos, |v| v[pos]);
                            let msg = &srv.messages[msg_idx];
                            let grouped = is_grouped_at(pos);
                            let est = offsets[pos + 1] - offsets[pos];
                            let y0 = ui.cursor().min.y;
                            if bubble_mode {
                                let is_group_dm = srv.active_dm().is_some_and(|dm| dm.is_group);
                                render_dm_bubble_row(
                                    ui,
                                    theme,
                                    msg,
                                    row_width,
                                    is_group_dm,
                                    &mut pictures,
                                    actions,
                                );
                                ui.add_space(8.0);
                            } else {
                                render_channel_message_row(
                                    ui,
                                    theme,
                                    msg,
                                    grouped,
                                    allow_thread_drawer,
                                    msg.can_delete() || moderates && msg.can_moderate(),
                                    LinkContext {
                                        tab_id: &srv.tab_id,
                                        message_id: msg.id,
                                        previews: if private {
                                            &mut no_previews
                                        } else {
                                            &mut previews
                                        },
                                    },
                                    &mut pictures,
                                    actions,
                                    anim,
                                    &mut open_thread_local,
                                );
                                ui.add_space(if grouped { 2.0 } else { theme.spacing.row_gap });
                            }
                            let measured = (ui.cursor().min.y - y0).max(18.0);
                            if marked.is_some_and(|(id, _)| id == msg.id) {
                                let left = ui.max_rect().left();
                                let row = egui::Rect::from_min_size(
                                    egui::pos2(left, y0),
                                    egui::vec2(row_width, measured),
                                );
                                let tint = c.accent.gamma_multiply(0.18);
                                ui.painter().rect_filled(row, 6, tint);
                            }
                            let fp = message_layout_fingerprint(
                                msg,
                                grouped,
                                bubble_mode,
                                editing == Some(msg.id),
                                (show_previews, playing == Some(msg.id)),
                            );
                            let prev = cache.heights.insert(msg.id, (fp, measured));
                            if prev.map(|(_, h)| (h - measured).abs()).unwrap_or(10.0) > 0.5 {
                                height_changed = true;
                            }
                            rendered_delta += measured - est;
                        }

                        let bottom_space = (total_height - offsets[last] - rendered_delta).max(0.0);
                        if bottom_space > 0.0 {
                            ui.add_space(bottom_space);
                        }
                    });
            })
    });
    let scrolled = scrolled.inner;
    cache.offset = scrolled.state.clamped_offset().y;
    let end = scrolled.content_size.y - scrolled.inner_rect.height();
    cache.anchor = (cache.offset < end - 1.0 && visible_count > 0).then(|| {
        let first = offsets
            .partition_point(|&y| y + LOG_MARGIN <= cache.offset)
            .saturating_sub(1)
            .min(visible_count - 1);
        // A row that was just measured cannot hold the place: it grows itself.
        let pos = anchor
            .filter(|_| height_changed)
            .map_or(first, |(pos, _)| pos);
        (id_at(pos), offsets[pos])
    });
    if let Some((_, until)) = marked {
        let left = std::time::Duration::from_secs_f64(until - now);
        ui.ctx().request_repaint_after(left);
    }
    if jump.is_none() {
        srv.highlighted_msg_id = None;
    } else if !height_changed {
        cache.marked = srv.highlighted_msg_id.take().map(|id| (id, now + 2.5));
        ui.ctx().request_repaint();
    }
    if history_line
        && visible_count > 0
        && (retry_older || older == OlderMessages::More && cache.offset < LOAD_OLDER_AT)
    {
        actions.push(UiAction::LoadOlderMessages);
    }

    take_editing(ui, srv);
    if let Some(key) = previews.lightbox.clone() {
        let picture = previews
            .entries
            .get_mut(&key)
            .and_then(|e| e.texture(ui.ctx()));
        if picture.is_none_or(|picture| render_lightbox(ui.ctx(), &picture, "Picture")) {
            previews.lightbox = None;
        }
    }
    srv.link_previews = previews;
    srv.pictures = pictures;

    if let Some(tid) = open_thread_local {
        srv.active_thread_msg_id = Some(tid);
        actions.push(UiAction::OpenThread(tid));
    }

    ui.ctx().data_mut(|d| d.insert_temp(cache_id, cache));
    if height_changed {
        if scroll_to.is_some() {
            // Do not show other messages before their rows are measured.
            ui.ctx()
                .request_discard("new rows of the chat were measured");
        }
        ui.ctx().request_repaint();
    }
}
