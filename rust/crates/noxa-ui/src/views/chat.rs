//! Virtualized chat & direct-message view with variable-height measurement,
//! cross-message text selection, E2EE badges, replies, reactions, threads,
//! inline polls, attachments, validated link/YouTube/X preview cards,
//! pinned/search views, and rich message composer.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use egui::{
    CornerRadius, Id, Key, Rect, ScrollArea, Sense, Stroke, TextEdit, Ui, WidgetInfo,
    accesskit::Role, vec2,
};

use crate::animations::AnimationClock;
use crate::model::{
    AttachmentItem, CenterViewMode, ChatMessageItem, ComposerScope, DeliveryReceipt,
    E2eeBadgeState, LinkPreviewKind, UiAction, UiState, is_safe_http_url, safe_unit_f32,
    sanitize_display_text,
};
use crate::theme::{Theme, parse_hex_color};
use crate::widgets::{
    BadgeTone, ButtonVariant, Icon, badge_pill, button, button_enabled, icon_button_sized,
    icon_button_sized_visible, inline_icon, named_region, paint_avatar, search_input,
};

/// Per-conversation measured row-height cache for variable-height virtualization.
#[derive(Clone, Default)]
struct ChatHeightCache {
    last_width: f32,
    heights: HashMap<u64, (u64, f32)>,
}

fn message_layout_fingerprint(msg: &ChatMessageItem) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    msg.is_system.hash(&mut h);
    msg.text.len().hash(&mut h);
    msg.edited.hash(&mut h);
    msg.pinned.hash(&mut h);
    msg.saved.hash(&mut h);
    msg.reply_to.is_some().hash(&mut h);
    msg.attachments.len().hash(&mut h);
    for a in &msg.attachments {
        (a.upload_progress.is_some() || a.download_progress.is_some()).hash(&mut h);
    }
    msg.poll.as_ref().map(|p| p.options.len()).hash(&mut h);
    msg.link_preview.is_some().hash(&mut h);
    msg.reactions.len().hash(&mut h);
    (msg.thread_count > 0).hash(&mut h);
    h.finish()
}

fn estimate_message_height(msg: &ChatMessageItem, row_width: f32, theme: &Theme) -> f32 {
    let gap = theme.spacing.row_gap;
    if msg.is_system {
        return 24.0 + gap;
    }
    let text_w = (row_width - 76.0).max(160.0);
    let avg_char_w = (theme.typography.body * 0.52).max(5.5);
    let chars_per_line = (text_w / avg_char_w).max(16.0);
    let line_h = theme.typography.body * 1.45;
    let explicit_lines = msg
        .text
        .split('\n')
        .map(|seg| ((seg.chars().count().max(1) as f32) / chars_per_line).ceil())
        .sum::<f32>()
        .max(1.0);

    let mut h = 44.0 + explicit_lines * line_h;
    if msg.reply_to.is_some() {
        h += 24.0;
    }
    for att in &msg.attachments {
        h += 58.0;
        if att.upload_progress.is_some() || att.download_progress.is_some() {
            h += 22.0;
        }
    }
    if let Some(poll) = &msg.poll {
        h += 44.0 + (poll.options.len() as f32) * 36.0;
    }
    if msg.link_preview.is_some() {
        h += 116.0;
    }
    if !msg.reactions.is_empty() || msg.thread_count > 0 {
        h += 38.0;
    }
    h + gap
}

/// Render the center chat / DM / files pane.
pub fn render(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut UiState,
    actions: &mut Vec<UiAction>,
    anim: &AnimationClock,
) {
    let c = &theme.colors;
    let Some(srv) = state.active_server_mut() else {
        return;
    };

    named_region(ui, "chat-main", Role::Main, "Messages", |ui| {
        // Channel or DM header
        render_header(ui, theme, srv, actions);
        ui.separator();

        // Channel Chat / Files / Stage tab strip (hidden in DM view)
        if srv.center_mode != CenterViewMode::DirectMessages {
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(16, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let chat_sel = srv.center_mode == CenterViewMode::ChannelChat;
                        let files_sel = srv.center_mode == CenterViewMode::ChannelFiles;
                        if button(
                            ui,
                            theme,
                            "Chat",
                            if chat_sel {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Ghost
                            },
                        )
                        .clicked()
                        {
                            srv.center_mode = CenterViewMode::ChannelChat;
                        }
                        if button(
                            ui,
                            theme,
                            "Files",
                            if files_sel {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Ghost
                            },
                        )
                        .clicked()
                        {
                            srv.center_mode = CenterViewMode::ChannelFiles;
                        }
                        if !srv.video_tiles.is_empty() || srv.active_call.is_some() {
                            let stage_sel = srv.center_mode == CenterViewMode::Stage;
                            if button(
                                ui,
                                theme,
                                "Stage",
                                if stage_sel {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Ghost
                                },
                            )
                            .clicked()
                            {
                                srv.center_mode = CenterViewMode::Stage;
                            }
                        }
                    });
                });
            ui.separator();
        }

        // Optional inline search bar (reserves trailing space for "All Servers" button)
        if srv.chat_search_open {
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(16, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let search_w = (ui.available_width() - 122.0).max(120.0);
                        ui.allocate_ui(vec2(search_w, 30.0), |ui| {
                            search_input(
                                ui,
                                theme,
                                "chat-inline-search",
                                &mut srv.chat_search_query,
                                "Search messages in this conversation...",
                                "Search messages",
                            );
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if button(ui, theme, "All Servers", ButtonVariant::Secondary).clicked()
                            {
                                actions.push(UiAction::OpenUnifiedSearch);
                            }
                        });
                    });
                });
        }

        // Recording banner if active channel is recording
        let is_recording = srv.active_channel().is_some_and(|ch| ch.recording)
            || srv.active_call.as_ref().is_some_and(|c| c.recording_active);
        if is_recording {
            egui::Frame::NONE
                .fill(c.danger.gamma_multiply(0.14))
                .inner_margin(egui::Margin::symmetric(16, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        badge_pill(ui, theme, "RECORDING", BadgeTone::Danger);
                        ui.label(
                            egui::RichText::new(
                                "This channel session is currently being recorded.",
                            )
                            .size(theme.typography.sm)
                            .color(c.danger),
                        );
                    });
                });
        }

        // Files pane vs Virtualized chat log
        if srv.center_mode == CenterViewMode::ChannelFiles {
            render_files_pane(ui, theme, srv, actions);
            return;
        }

        let composer_reserve = if srv.reply_to.is_some() { 114.0 } else { 88.0 };
        let log_height = (ui.available_height() - composer_reserve).max(120.0);

        // Apply inline search query ONLY while the search bar is open.
        let active_query = if srv.chat_search_open {
            srv.chat_search_query.trim().to_ascii_lowercase()
        } else {
            String::new()
        };
        let needs_filter = srv.pinned_only || srv.saved_only || !active_query.is_empty();

        // Zero-allocation fast path when no filters are active.
        let filtered_indices: Option<Vec<usize>> = if needs_filter {
            Some(
                srv.messages
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| {
                        if srv.pinned_only && !m.pinned {
                            return false;
                        }
                        if srv.saved_only && !m.saved {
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

        // Variable-height virtualized chat log using measured & cached per-row heights.
        let cache_id = Id::unique((
            "chat-row-heights",
            srv.tab_id.as_str(),
            srv.active_channel_id,
            srv.active_dm_id.as_deref().unwrap_or(""),
        ));
        let row_width = (ui.available_width() - 32.0).max(200.0);
        let mut cache = ui
            .ctx()
            .data(|d| d.get_temp::<ChatHeightCache>(cache_id).unwrap_or_default());
        if (cache.last_width - row_width).abs() > 1.0 {
            cache.heights.clear();
            cache.last_width = row_width;
        }

        // Prefix-sum vertical offsets (O(N) arithmetic, O(visible) widget layout).
        let mut offsets = Vec::with_capacity(visible_count + 1);
        offsets.push(0.0_f32);
        for pos in 0..visible_count {
            let msg_idx = filtered_indices.as_ref().map_or(pos, |v| v[pos]);
            let msg = &srv.messages[msg_idx];
            let fp = message_layout_fingerprint(msg);
            let h = cache
                .heights
                .get(&msg.id)
                .and_then(|&(cached_fp, cached_h)| (cached_fp == fp).then_some(cached_h))
                .unwrap_or_else(|| estimate_message_height(msg, row_width, theme));
            let next = offsets.last().copied().unwrap_or(0.0) + h;
            offsets.push(next);
        }
        let total_height = offsets.last().copied().unwrap_or(0.0);

        let list_builder = egui::UiBuilder::new()
            .id_salt("virtual-chat-log")
            .accessibility_role(Role::List)
            .accessibility_label("Message history");

        let mut height_changed = false;
        ui.scope_builder(list_builder, |ui| {
            ScrollArea::vertical()
                .id_salt("chat-log-scroll")
                .max_height(log_height)
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show_viewport(ui, |ui, viewport| {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::symmetric(16, 8))
                        .show(ui, |ui| {
                            ui.set_min_width(row_width);
                            if visible_count == 0 {
                                let empty_msg = if srv.center_mode == CenterViewMode::DirectMessages
                                    && srv.active_dm().is_none()
                                {
                                    "Select a direct message conversation from the sidebar."
                                } else {
                                    "No messages to display."
                                };
                                ui.label(
                                    egui::RichText::new(empty_msg)
                                        .size(theme.typography.sm)
                                        .italics()
                                        .color(c.text_faint),
                                );
                                return;
                            }

                            // Binary search visible row slice from actual/estimated prefix sums
                            let first = offsets
                                .partition_point(|&y| y < viewport.min.y)
                                .saturating_sub(2)
                                .min(visible_count);
                            let last = (offsets.partition_point(|&y| y <= viewport.max.y) + 1)
                                .min(visible_count);

                            let top_space = offsets[first];
                            if top_space > 0.0 {
                                ui.add_space(top_space);
                            }

                            let mut rendered_delta = 0.0_f32;
                            for pos in first..last {
                                let msg_idx = filtered_indices.as_ref().map_or(pos, |v| v[pos]);
                                let msg = &srv.messages[msg_idx];
                                let est = offsets[pos + 1] - offsets[pos];
                                let y0 = ui.cursor().min.y;
                                render_message_row(ui, theme, msg, actions, anim);
                                ui.add_space(theme.spacing.row_gap);
                                let measured = (ui.cursor().min.y - y0).max(20.0);
                                let fp = message_layout_fingerprint(msg);
                                let prev = cache.heights.insert(msg.id, (fp, measured));
                                if prev.map(|(_, h)| (h - measured).abs()).unwrap_or(10.0) > 0.5 {
                                    height_changed = true;
                                }
                                rendered_delta += measured - est;
                            }

                            let bottom_space =
                                (total_height - offsets[last] - rendered_delta).max(0.0);
                            if bottom_space > 0.0 {
                                ui.add_space(bottom_space);
                            }
                        });
                });
        });

        ui.ctx().data_mut(|d| d.insert_temp(cache_id, cache));
        if height_changed {
            ui.ctx().request_repaint();
        }

        // Typing indicator for DMs
        if srv.center_mode == CenterViewMode::DirectMessages
            && let Some(dm) = srv.active_dm()
            && !dm.typing_peers.is_empty()
        {
            let clean_peers: Vec<String> = dm
                .typing_peers
                .iter()
                .map(|p| sanitize_display_text(p))
                .collect();
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(18, 2))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(format!("{} is typing...", clean_peers.join(", ")))
                            .size(theme.typography.xs)
                            .italics()
                            .color(c.text_faint),
                    );
                });
        }

        // Error banner if last send failed (with non-destructive Restore Draft button)
        if let Some(err) = srv.send_error.clone() {
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(16, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(&err)
                                .size(theme.typography.sm)
                                .color(c.danger),
                        );
                        if srv.last_submitted_draft.is_some()
                            && button(ui, theme, "Restore Draft", ButtonVariant::Secondary)
                                .clicked()
                            && let Some((draft_text, draft_reply)) = srv.last_submitted_draft.take()
                        {
                            srv.restore_failed_send(draft_text, draft_reply);
                            srv.send_error = None;
                        }
                    });
                });
        }

        // Rich message composer
        render_composer(ui, theme, srv, actions);
    });
}

fn render_header(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut crate::model::ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(16, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if srv.center_mode == CenterViewMode::DirectMessages {
                    let (title, e2ee, ttl) = match srv.active_dm() {
                        Some(dm) => (
                            sanitize_display_text(&dm.title),
                            dm.e2ee_state,
                            dm.disappearing_ttl_secs,
                        ),
                        None => ("Direct Messages".to_owned(), E2eeBadgeState::None, None),
                    };
                    ui.label(
                        egui::RichText::new(title)
                            .size(theme.typography.lg)
                            .strong()
                            .color(c.text),
                    );
                    render_e2ee_pill(ui, theme, e2ee);
                    if let Some(secs) = ttl {
                        badge_pill(
                            ui,
                            theme,
                            &format!("Disappearing {secs}s"),
                            BadgeTone::Neutral,
                        );
                    }
                } else {
                    let (title, topic) = match srv.active_channel() {
                        Some(ch) => (
                            format!("# {}", sanitize_display_text(&ch.name)),
                            ch.topic.clone(),
                        ),
                        None => ("# lobby".to_owned(), String::new()),
                    };
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new(title)
                                .size(theme.typography.lg)
                                .strong()
                                .color(c.text),
                        );
                        if !topic.is_empty() {
                            ui.label(
                                egui::RichText::new(topic)
                                    .size(theme.typography.sm)
                                    .color(c.text_dim),
                            );
                        }
                    });
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Users,
                        "Toggle room details panel",
                        vec2(30.0, 30.0),
                        srv.details_open,
                        false,
                    )
                    .clicked()
                    {
                        srv.details_open = !srv.details_open;
                        actions.push(UiAction::ToggleDetailsPanel);
                    }

                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Bookmark,
                        "Filter saved messages",
                        vec2(30.0, 30.0),
                        srv.saved_only,
                        false,
                    )
                    .clicked()
                    {
                        srv.saved_only = !srv.saved_only;
                    }

                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Pin,
                        "Filter pinned messages",
                        vec2(30.0, 30.0),
                        srv.pinned_only,
                        false,
                    )
                    .clicked()
                    {
                        srv.pinned_only = !srv.pinned_only;
                    }

                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Search,
                        "Search chat messages",
                        vec2(30.0, 30.0),
                        srv.chat_search_open,
                        false,
                    )
                    .clicked()
                    {
                        srv.chat_search_open = !srv.chat_search_open;
                        if !srv.chat_search_open {
                            srv.chat_search_query.clear();
                        }
                    }
                });
            });
        });
}

fn render_e2ee_pill(ui: &mut Ui, theme: &Theme, state: E2eeBadgeState) {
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

fn render_message_row(
    ui: &mut Ui,
    theme: &Theme,
    msg: &ChatMessageItem,
    actions: &mut Vec<UiAction>,
    _anim: &AnimationClock,
) {
    let c = &theme.colors;
    if msg.is_system {
        ui.vertical_centered(|ui| {
            ui.label(
                egui::RichText::new(&msg.text)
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
        .accessibility_label(format!("{safe_author}, {safe_ts}: {}", msg.text));

    let state_id = Id::unique(("msg-row-hover-state", msg.id));
    let prev_state = ui.ctx().data(|d| {
        d.get_temp::<MessageRowHoverState>(state_id)
            .unwrap_or_default()
    });
    let row_hovered = prev_state.rect.is_some_and(|r| ui.rect_contains_pointer(r));
    let show_toolbar = row_hovered || prev_state.any_action_focused;
    let mut any_action_focused = false;

    ui.scope_builder(row_builder, |ui| {
        let fill = if msg.is_self {
            c.accent_dim.gamma_multiply(0.35)
        } else {
            c.bg_raised
        };
        let frame_resp = egui::Frame::NONE
            .fill(fill)
            .corner_radius(CornerRadius::same(theme.radius.md))
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    // Sender avatar
                    let (av_rect, _) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                    let av_color = parse_hex_color(&msg.author_color_hex).unwrap_or(c.text_faint);
                    paint_avatar(
                        ui,
                        theme,
                        av_rect.center(),
                        15.0,
                        av_color,
                        &msg.author_initials,
                        None,
                    );

                    ui.vertical(|ui| {
                        // Author + timestamp + E2EE badge + inline hover/focus action toolbar
                        // Enclosed within the message Frame so hovering toolbar buttons NEVER
                        // leaves the row rect, with fixed 24px min-height for zero vertical jitter.
                        ui.horizontal(|ui| {
                            ui.set_min_height(24.0);
                            ui.label(
                                egui::RichText::new(&safe_author)
                                    .size(theme.typography.body)
                                    .strong()
                                    .color(if msg.is_self { c.accent } else { c.text }),
                            );
                            ui.label(
                                egui::RichText::new(&safe_ts)
                                    .font(theme.typography.mono_font(theme.typography.xs))
                                    .color(c.text_faint),
                            );
                            match msg.e2ee_state {
                                E2eeBadgeState::None => {}
                                E2eeBadgeState::Encrypted => {
                                    inline_icon(ui, Icon::Lock, 12.0, c.online);
                                }
                                E2eeBadgeState::Verified => {
                                    inline_icon(ui, Icon::Shield, 12.0, c.accent);
                                }
                                E2eeBadgeState::Warning => {
                                    inline_icon(ui, Icon::Warning, 12.0, c.warn);
                                }
                            }
                            if msg.edited {
                                ui.label(
                                    egui::RichText::new("(edited)")
                                        .size(theme.typography.xs)
                                        .color(c.text_faint),
                                );
                            }
                            if msg.pinned {
                                badge_pill(ui, theme, "Pinned", BadgeTone::Warn);
                            }
                            if let Some(receipt) = msg.receipt {
                                match receipt {
                                    DeliveryReceipt::Sending => {
                                        ui.label(
                                            egui::RichText::new("...")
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

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let save_r = icon_button_sized_visible(
                                        ui,
                                        theme,
                                        Icon::Bookmark,
                                        if msg.saved {
                                            "Remove from saved"
                                        } else {
                                            "Save message"
                                        },
                                        vec2(24.0, 24.0),
                                        msg.saved,
                                        false,
                                        show_toolbar,
                                    );
                                    any_action_focused |= save_r.has_focus();
                                    if save_r.clicked() {
                                        actions.push(UiAction::ToggleSaveMessage(msg.id));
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
                                        vec2(24.0, 24.0),
                                        msg.pinned,
                                        false,
                                        show_toolbar,
                                    );
                                    any_action_focused |= pin_r.has_focus();
                                    if pin_r.clicked() {
                                        actions.push(UiAction::TogglePinMessage(msg.id));
                                    }

                                    let thread_r = icon_button_sized_visible(
                                        ui,
                                        theme,
                                        Icon::Thread,
                                        "Open thread",
                                        vec2(24.0, 24.0),
                                        false,
                                        false,
                                        show_toolbar,
                                    );
                                    any_action_focused |= thread_r.has_focus();
                                    if thread_r.clicked() {
                                        actions.push(UiAction::OpenThread(msg.id));
                                    }

                                    let reply_r = icon_button_sized_visible(
                                        ui,
                                        theme,
                                        Icon::Reply,
                                        "Reply to message",
                                        vec2(24.0, 24.0),
                                        false,
                                        false,
                                        show_toolbar,
                                    );
                                    any_action_focused |= reply_r.has_focus();
                                    if reply_r.clicked() {
                                        actions.push(UiAction::ReplyToMessage(msg.id));
                                    }

                                    let copy_r = icon_button_sized_visible(
                                        ui,
                                        theme,
                                        Icon::Copy,
                                        "Copy message text",
                                        vec2(24.0, 24.0),
                                        false,
                                        false,
                                        show_toolbar,
                                    );
                                    any_action_focused |= copy_r.has_focus();
                                    if copy_r.clicked() {
                                        actions.push(UiAction::CopyMessageText(msg.id));
                                    }
                                },
                            );
                        });

                        // Reply chip
                        if let Some(reply) = &msg.reply_to {
                            let safe_reply_author = sanitize_display_text(&reply.author_name);
                            let safe_excerpt = sanitize_display_text(&reply.excerpt);
                            egui::Frame::NONE
                                .fill(c.bg_panel)
                                .stroke(Stroke::new(1.0, c.border))
                                .corner_radius(CornerRadius::same(theme.radius.xs))
                                .inner_margin(egui::Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        inline_icon(ui, Icon::Reply, 11.0, c.text_dim);
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "{safe_reply_author}: {safe_excerpt}"
                                            ))
                                            .size(theme.typography.xs)
                                            .color(c.text_dim),
                                        );
                                    });
                                });
                        }

                        // Selectable body text (supports cross-message selection & copy in egui)
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&msg.text)
                                    .size(theme.typography.body)
                                    .color(c.text),
                            )
                            .wrap()
                            .selectable(true),
                        );

                        // Attachments & upload/download progress bars
                        for att in &msg.attachments {
                            render_attachment_card(ui, theme, att, actions);
                        }

                        // Inline poll
                        if let Some(poll) = &msg.poll {
                            render_poll_card(ui, theme, poll, actions);
                        }

                        // Link / YouTube / X preview card
                        if let Some(preview) = &msg.link_preview {
                            render_link_preview(ui, theme, preview, actions);
                        }

                        // Reactions + thread count chip
                        if !msg.reactions.is_empty() || msg.thread_count > 0 {
                            ui.horizontal_wrapped(|ui| {
                                for rx in &msg.reactions {
                                    let label = format!(
                                        "{} {}",
                                        sanitize_display_text(&rx.emoji),
                                        rx.count
                                    );
                                    let variant = if rx.reacted_by_self {
                                        ButtonVariant::Primary
                                    } else {
                                        ButtonVariant::Secondary
                                    };
                                    if button(ui, theme, &label, variant).clicked() {
                                        actions.push(UiAction::ToggleReaction {
                                            message_id: msg.id,
                                            emoji: rx.emoji.clone(),
                                        });
                                    }
                                }
                                if msg.thread_count > 0 {
                                    let thread_label = format!("{} replies", msg.thread_count);
                                    if button(ui, theme, &thread_label, ButtonVariant::Ghost)
                                        .clicked()
                                    {
                                        actions.push(UiAction::OpenThread(msg.id));
                                    }
                                }
                            });
                        }
                    });
                });
            })
            .response;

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

fn render_attachment_card(
    ui: &mut Ui,
    theme: &Theme,
    att: &AttachmentItem,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let safe_name = sanitize_display_text(&att.file_name);
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.md))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let kind_badge = if att.is_voice_note { "VOICE" } else { "FILE" };
                badge_pill(ui, theme, kind_badge, BadgeTone::Accent);
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(safe_name)
                            .size(theme.typography.sm)
                            .strong()
                            .color(c.text),
                    );
                    let mut meta = format_bytes(att.size_bytes);
                    if att.encrypted {
                        meta.push_str(" · encrypted");
                    }
                    if let Some(dur) = att.duration_secs
                        && dur.is_finite()
                        && dur >= 0.0
                    {
                        meta.push_str(&format!(" · {dur:.1}s"));
                    }
                    ui.label(
                        egui::RichText::new(meta)
                            .font(theme.typography.mono_font(theme.typography.xs))
                            .color(c.text_faint),
                    );
                });
                if button(ui, theme, "Open", ButtonVariant::Secondary).clicked() {
                    actions.push(UiAction::OpenAttachment(att.id.clone()));
                }
            });
            if let Some(p) = att.upload_progress.or(att.download_progress) {
                ui.add_space(4.0);
                ui.add(egui::ProgressBar::new(safe_unit_f32(p)).show_percentage());
            }
        });
}

fn render_poll_card(
    ui: &mut Ui,
    theme: &Theme,
    poll: &crate::model::PollItem,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.md))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(&poll.question)
                        .size(theme.typography.body)
                        .strong()
                        .color(c.text),
                );
                if poll.closed {
                    badge_pill(ui, theme, "Closed", BadgeTone::Neutral);
                }
            });
            ui.add_space(4.0);
            for opt in &poll.options {
                let pct = if poll.total_votes > 0 {
                    safe_unit_f32(opt.votes as f32 / poll.total_votes as f32)
                } else {
                    0.0
                };
                ui.horizontal(|ui| {
                    let variant = if opt.voted_by_self {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    };
                    if button_enabled(ui, theme, &opt.label, variant, !poll.closed).clicked() {
                        actions.push(UiAction::VotePoll {
                            poll_id: poll.id.clone(),
                            option_id: opt.id.clone(),
                        });
                    }
                    ui.label(
                        egui::RichText::new(format!("{} ({:.0}%)", opt.votes, pct * 100.0))
                            .font(theme.typography.mono_font(theme.typography.xs))
                            .color(c.text_dim),
                    );
                });
            }
        });
}

fn render_link_preview(
    ui: &mut Ui,
    theme: &Theme,
    preview: &crate::model::LinkPreviewCard,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let url_safe = is_safe_http_url(&preview.url);
    let safe_provider = sanitize_display_text(&preview.provider_label);
    let safe_site = sanitize_display_text(&preview.site);
    let safe_url = sanitize_display_text(&preview.url);

    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.lg))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let tone = match preview.kind {
                    LinkPreviewKind::YouTube => BadgeTone::Danger,
                    LinkPreviewKind::XPost => BadgeTone::Neutral,
                    LinkPreviewKind::VideoPortal => BadgeTone::Accent,
                    LinkPreviewKind::Generic => BadgeTone::Neutral,
                };
                badge_pill(ui, theme, &safe_provider, tone);
                if preview.image_blocked {
                    badge_pill(ui, theme, "Image blocked", BadgeTone::Warn);
                }
            });
            if !preview.title.is_empty() {
                ui.label(
                    egui::RichText::new(&preview.title)
                        .size(theme.typography.body)
                        .strong()
                        .color(c.text),
                );
            }
            if !preview.author.is_empty() {
                ui.label(
                    egui::RichText::new(sanitize_display_text(&preview.author))
                        .size(theme.typography.sm)
                        .color(c.text_dim),
                );
            }
            if !preview.description.is_empty() {
                ui.label(
                    egui::RichText::new(&preview.description)
                        .size(theme.typography.sm)
                        .color(c.text_dim),
                );
            }
            ui.horizontal_wrapped(|ui| {
                let target_display = if !safe_url.is_empty() {
                    safe_url
                } else {
                    safe_site
                };
                ui.label(
                    egui::RichText::new(target_display)
                        .font(theme.typography.mono_font(theme.typography.xs))
                        .color(c.text_faint),
                );
                if url_safe {
                    if button(ui, theme, "Open Link", ButtonVariant::Ghost).clicked() {
                        actions.push(UiAction::OpenLinkUrl(preview.url.clone()));
                    }
                } else {
                    badge_pill(ui, theme, "Unsafe link blocked", BadgeTone::Danger);
                }
            });
        });
}

fn render_files_pane(
    ui: &mut Ui,
    theme: &Theme,
    srv: &crate::model::ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let files: Vec<&AttachmentItem> = srv
        .messages
        .iter()
        .flat_map(|m| m.attachments.iter())
        .collect();

    if files.is_empty() {
        egui::Frame::NONE
            .inner_margin(egui::Margin::same(16))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new("No shared files in this channel yet.")
                        .color(c.text_faint)
                        .italics(),
                );
            });
        return;
    }

    // Virtualized files list for large channel histories.
    ScrollArea::vertical()
        .id_salt("channel-files-scroll")
        .auto_shrink([false, false])
        .show_rows(ui, 68.0, files.len(), |ui, row_range| {
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(16, 8))
                .show(ui, |ui| {
                    for idx in row_range {
                        render_attachment_card(ui, theme, files[idx], actions);
                        ui.add_space(6.0);
                    }
                });
        });
}

fn render_composer(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut crate::model::ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let in_dm_mode = srv.center_mode == CenterViewMode::DirectMessages;
    let active_dm_id = if in_dm_mode {
        srv.active_dm().map(|dm| dm.id.clone())
    } else {
        None
    };
    let can_compose = !in_dm_mode || active_dm_id.is_some();

    egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.lg))
        .outer_margin(egui::Margin::symmetric(14, 10))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            // Active reply bar
            if let Some(reply) = srv.reply_to.clone() {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "Replying to {}: {}",
                            sanitize_display_text(&reply.author_name),
                            sanitize_display_text(&reply.excerpt)
                        ))
                        .size(theme.typography.xs)
                        .color(c.accent),
                    );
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
                ui.add_space(4.0);
            }

            ui.horizontal(|ui| {
                // Scope selector (Channel / Server / Direct) — hidden in DM mode where
                // submissions are unconditionally Direct to the selected DM conversation.
                if !in_dm_mode {
                    egui::ComboBox::from_id_salt("composer-scope")
                        .selected_text(srv.composer_scope.label())
                        .width(86.0)
                        .show_ui(ui, |ui| {
                            for scope in [
                                ComposerScope::Channel,
                                ComposerScope::Server,
                                ComposerScope::Direct,
                            ] {
                                ui.selectable_value(&mut srv.composer_scope, scope, scope.label());
                            }
                        });
                }

                // Icon-only composer tools (every icon-only button carries a tooltip!)
                if icon_button_sized(
                    ui,
                    theme,
                    Icon::Attach,
                    "Attach files",
                    vec2(30.0, 30.0),
                    false,
                    false,
                )
                .clicked()
                    && can_compose
                {
                    actions.push(UiAction::TriggerAttachFiles);
                }
                if icon_button_sized(
                    ui,
                    theme,
                    Icon::Mic,
                    "Record voice message",
                    vec2(30.0, 30.0),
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
                        vec2(30.0, 30.0),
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
                    vec2(30.0, 30.0),
                    false,
                    false,
                )
                .clicked()
                    && can_compose
                {
                    actions.push(UiAction::OpenEmojiPicker);
                }

                let placeholder = if !can_compose {
                    "Select a conversation to send a direct message..."
                } else if in_dm_mode {
                    "Message (end-to-end encrypted)..."
                } else {
                    "Write a message..."
                };

                let input_w = (ui.available_width() - 84.0).max(120.0);
                let resp = ui.add_enabled(
                    can_compose,
                    TextEdit::singleline(&mut srv.composer_text)
                        .id_salt("chat-composer-input")
                        .hint_text(placeholder)
                        .desired_width(input_w)
                        .font(theme.typography.body_font(theme.typography.body)),
                );
                resp.widget_info(|| {
                    let mut info = WidgetInfo::text_edit(
                        can_compose,
                        &srv.composer_text,
                        &srv.composer_text,
                        placeholder,
                    );
                    info.label = Some("Message composer".to_owned());
                    info
                });

                let can_send = can_compose && !srv.composer_text.trim().is_empty();
                let enter_pressed =
                    can_send && resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                let send_clicked =
                    button_enabled(ui, theme, "Send", ButtonVariant::Primary, can_send).clicked();

                if enter_pressed || send_clicked {
                    let text = std::mem::take(&mut srv.composer_text);
                    let reply_preview = srv.reply_to.take();
                    let reply_to_id = reply_preview.as_ref().map(|r| r.message_id);
                    srv.last_submitted_draft = Some((text.clone(), reply_preview));

                    if in_dm_mode {
                        if let Some(dm_id) = active_dm_id {
                            actions.push(UiAction::SendMessage {
                                channel_id: 0,
                                dm_id: Some(dm_id),
                                scope: ComposerScope::Direct,
                                text,
                                reply_to_id,
                            });
                        }
                    } else {
                        actions.push(UiAction::SendMessage {
                            channel_id: srv.active_channel_id,
                            dm_id: None,
                            scope: srv.composer_scope,
                            text,
                            reply_to_id,
                        });
                    }
                    if enter_pressed {
                        resp.request_focus();
                    }
                }
            });
        });
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MiB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}
