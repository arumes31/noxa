//! Virtualized chat & direct-message view with cross-message text selection,
//! E2EE badges, replies, reactions, threads, inline polls, attachments,
//! link/YouTube/X preview cards, pinned/search views, and rich message composer.

use egui::{
    CornerRadius, Key, ScrollArea, Sense, Stroke, TextEdit, Ui, WidgetInfo, accesskit::Role, vec2,
};

use crate::animations::AnimationClock;
use crate::model::{
    CenterViewMode, ChatMessageItem, ComposerScope, DeliveryReceipt, E2eeBadgeState,
    LinkPreviewKind, UiAction, UiState,
};
use crate::theme::{Theme, parse_hex_color};
use crate::widgets::{
    BadgeTone, ButtonVariant, badge_pill, button, icon_button_sized, named_region, paint_avatar,
    search_input,
};

/// Estimated base row height for virtualized chat scrolling.
const VIRTUAL_ROW_ESTIMATE: f32 = 76.0;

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

        // Channel Chat / Files tab strip (hidden in DM view)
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

        // Optional inline search bar
        if srv.chat_search_open {
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(16, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        search_input(
                            ui,
                            theme,
                            "chat-inline-search",
                            &mut srv.chat_search_query,
                            "Search messages in this conversation...",
                            "Search messages",
                        );
                        if button(ui, theme, "All Servers", ButtonVariant::Secondary).clicked() {
                            actions.push(UiAction::OpenUnifiedSearch);
                        }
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

        // Filter message indices without cloning messages
        let query = srv.chat_search_query.trim().to_ascii_lowercase();
        let filtered_indices: Vec<usize> = srv
            .messages
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                if srv.pinned_only && !m.pinned {
                    return false;
                }
                if srv.saved_only && !m.saved {
                    return false;
                }
                if !query.is_empty()
                    && !m.text.to_ascii_lowercase().contains(&query)
                    && !m.author_name.to_ascii_lowercase().contains(&query)
                {
                    return false;
                }
                true
            })
            .map(|(i, _)| i)
            .collect();

        // Virtualized multi-message chat log using `show_rows` for O(visible) rendering
        // even with 10,000+ messages; selectable Labels allow cross-message selection & copy.
        let list_builder = egui::UiBuilder::new()
            .id_salt("virtual-chat-log")
            .accessibility_role(Role::List)
            .accessibility_label("Message history");
        ui.scope_builder(list_builder, |ui| {
            ScrollArea::vertical()
                .id_salt("chat-log-scroll")
                .max_height(log_height)
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show_rows(
                    ui,
                    VIRTUAL_ROW_ESTIMATE,
                    filtered_indices.len(),
                    |ui, row_range| {
                        egui::Frame::NONE
                            .inner_margin(egui::Margin::symmetric(16, 8))
                            .show(ui, |ui| {
                                for visible_pos in row_range {
                                    let msg_idx = filtered_indices[visible_pos];
                                    let msg = &srv.messages[msg_idx];
                                    render_message_row(ui, theme, msg, actions, anim);
                                    ui.add_space(theme.spacing.row_gap);
                                }
                            });
                    },
                );
        });

        // Typing indicator for DMs
        if srv.center_mode == CenterViewMode::DirectMessages
            && let Some(dm) = srv.active_dm()
            && !dm.typing_peers.is_empty()
        {
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(18, 2))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(format!("{} is typing...", dm.typing_peers.join(", ")))
                            .size(theme.typography.xs)
                            .italics()
                            .color(c.text_faint),
                    );
                });
        }

        // Error banner if last send failed
        if let Some(err) = &srv.send_error {
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(16, 4))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(err)
                            .size(theme.typography.sm)
                            .color(c.danger),
                    );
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
                        Some(dm) => (dm.title.clone(), dm.e2ee_state, dm.disappearing_ttl_secs),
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
                        Some(ch) => (format!("# {}", ch.name), ch.topic.clone()),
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
                        "👥",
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
                        "🔖",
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
                        "📌",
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
                        "🔍",
                        "Search chat messages",
                        vec2(30.0, 30.0),
                        srv.chat_search_open,
                        false,
                    )
                    .clicked()
                    {
                        srv.chat_search_open = !srv.chat_search_open;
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

    let row_builder = egui::UiBuilder::new()
        .id_salt(("msg", msg.id))
        .accessibility_role(Role::ListItem)
        .accessibility_label(format!(
            "{}, {}: {}",
            msg.author_name, msg.timestamp, msg.text
        ));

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
                        // Author + timestamp + E2EE badge + edited + receipt
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(&msg.author_name)
                                    .size(theme.typography.body)
                                    .strong()
                                    .color(if msg.is_self { c.accent } else { c.text }),
                            );
                            ui.label(
                                egui::RichText::new(&msg.timestamp)
                                    .font(theme.typography.mono_font(theme.typography.xs))
                                    .color(c.text_faint),
                            );
                            match msg.e2ee_state {
                                E2eeBadgeState::None => {}
                                E2eeBadgeState::Encrypted => {
                                    ui.label(
                                        egui::RichText::new("🔒")
                                            .size(theme.typography.xs)
                                            .color(c.online),
                                    );
                                }
                                E2eeBadgeState::Verified => {
                                    ui.label(
                                        egui::RichText::new("🛡")
                                            .size(theme.typography.xs)
                                            .color(c.accent),
                                    );
                                }
                                E2eeBadgeState::Warning => {
                                    ui.label(
                                        egui::RichText::new("⚠")
                                            .size(theme.typography.xs)
                                            .color(c.warn),
                                    );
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
                                let (glyph, col) = match receipt {
                                    DeliveryReceipt::Sending => ("…", c.text_faint),
                                    DeliveryReceipt::Sent => ("✓", c.text_faint),
                                    DeliveryReceipt::Delivered => ("✓✓", c.text_dim),
                                    DeliveryReceipt::Read => ("✓✓", c.accent),
                                    DeliveryReceipt::Failed => ("!", c.danger),
                                };
                                ui.label(
                                    egui::RichText::new(glyph)
                                        .size(theme.typography.xs)
                                        .color(col),
                                );
                            }
                        });

                        // Reply chip
                        if let Some(reply) = &msg.reply_to {
                            egui::Frame::NONE
                                .fill(c.bg_panel)
                                .stroke(Stroke::new(1.0, c.border))
                                .corner_radius(CornerRadius::same(theme.radius.xs))
                                .inner_margin(egui::Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "↪ {}: {}",
                                            reply.author_name, reply.excerpt
                                        ))
                                        .size(theme.typography.xs)
                                        .color(c.text_dim),
                                    );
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
                                    let label = format!("{} {}", rx.emoji, rx.count);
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

        // Compact inline message action toolbar on hover
        if ui.rect_contains_pointer(frame_resp.rect) {
            ui.horizontal(|ui| {
                ui.add_space(42.0);
                if icon_button_sized(
                    ui,
                    theme,
                    "📋",
                    "Copy message text",
                    vec2(24.0, 24.0),
                    false,
                    false,
                )
                .clicked()
                {
                    actions.push(UiAction::CopyMessageText(msg.id));
                }
                if icon_button_sized(
                    ui,
                    theme,
                    "↩",
                    "Reply to message",
                    vec2(24.0, 24.0),
                    false,
                    false,
                )
                .clicked()
                {
                    actions.push(UiAction::ReplyToMessage(msg.id));
                }
                if icon_button_sized(
                    ui,
                    theme,
                    "💬",
                    "Open thread",
                    vec2(24.0, 24.0),
                    false,
                    false,
                )
                .clicked()
                {
                    actions.push(UiAction::OpenThread(msg.id));
                }
                if icon_button_sized(
                    ui,
                    theme,
                    "📌",
                    if msg.pinned {
                        "Unpin message"
                    } else {
                        "Pin message"
                    },
                    vec2(24.0, 24.0),
                    msg.pinned,
                    false,
                )
                .clicked()
                {
                    actions.push(UiAction::TogglePinMessage(msg.id));
                }
                if icon_button_sized(
                    ui,
                    theme,
                    "🔖",
                    if msg.saved {
                        "Remove from saved"
                    } else {
                        "Save message"
                    },
                    vec2(24.0, 24.0),
                    msg.saved,
                    false,
                )
                .clicked()
                {
                    actions.push(UiAction::ToggleSaveMessage(msg.id));
                }
            });
        }
    });
}

fn render_attachment_card(
    ui: &mut Ui,
    theme: &Theme,
    att: &crate::model::AttachmentItem,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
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
                        egui::RichText::new(&att.file_name)
                            .size(theme.typography.sm)
                            .strong()
                            .color(c.text),
                    );
                    let mut meta = format_bytes(att.size_bytes);
                    if att.encrypted {
                        meta.push_str(" · encrypted");
                    }
                    if let Some(dur) = att.duration_secs {
                        meta.push_str(&format!(" · {:.1}s", dur));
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
                ui.add(egui::ProgressBar::new(p.clamp(0.0, 1.0)).show_percentage());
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
                    opt.votes as f32 / poll.total_votes as f32
                } else {
                    0.0
                };
                ui.horizontal(|ui| {
                    let variant = if opt.voted_by_self {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    };
                    if crate::widgets::button_enabled(ui, theme, &opt.label, variant, !poll.closed)
                        .clicked()
                    {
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
                badge_pill(ui, theme, &preview.provider_label, tone);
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
                    egui::RichText::new(&preview.author)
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
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(&preview.site)
                        .size(theme.typography.xs)
                        .color(c.text_faint),
                );
                if button(ui, theme, "Open Link", ButtonVariant::Ghost).clicked() {
                    actions.push(UiAction::OpenLinkUrl(preview.url.clone()));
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
    ScrollArea::vertical()
        .id_salt("channel-files-scroll")
        .show(ui, |ui| {
            egui::Frame::NONE
                .inner_margin(egui::Margin::same(16))
                .show(ui, |ui| {
                    let mut count = 0usize;
                    for msg in &srv.messages {
                        for att in &msg.attachments {
                            count += 1;
                            render_attachment_card(ui, theme, att, actions);
                            ui.add_space(6.0);
                        }
                    }
                    if count == 0 {
                        ui.label(
                            egui::RichText::new("No shared files in this channel yet.")
                                .color(c.text_faint)
                                .italics(),
                        );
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
                            reply.author_name, reply.excerpt
                        ))
                        .size(theme.typography.xs)
                        .color(c.accent),
                    );
                    if icon_button_sized(
                        ui,
                        theme,
                        "×",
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
                // Scope selector (Channel / Server / Direct)
                if srv.center_mode != CenterViewMode::DirectMessages {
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
                    "📎",
                    "Attach files",
                    vec2(30.0, 30.0),
                    false,
                    false,
                )
                .clicked()
                {
                    actions.push(UiAction::TriggerAttachFiles);
                }
                if icon_button_sized(
                    ui,
                    theme,
                    "🎙",
                    "Record voice message",
                    vec2(30.0, 30.0),
                    false,
                    false,
                )
                .clicked()
                {
                    actions.push(UiAction::TriggerVoiceNote);
                }
                if srv.center_mode != CenterViewMode::DirectMessages
                    && icon_button_sized(
                        ui,
                        theme,
                        "▤",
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
                    "☺",
                    "Open emoji picker",
                    vec2(30.0, 30.0),
                    false,
                    false,
                )
                .clicked()
                {
                    actions.push(UiAction::OpenEmojiPicker);
                }

                let placeholder = if srv.center_mode == CenterViewMode::DirectMessages {
                    "Message (end-to-end encrypted)..."
                } else {
                    "Write a message..."
                };

                let input_w = (ui.available_width() - 84.0).max(120.0);
                let resp = ui.add(
                    TextEdit::singleline(&mut srv.composer_text)
                        .id_salt("chat-composer-input")
                        .hint_text(placeholder)
                        .desired_width(input_w)
                        .font(theme.typography.body_font(theme.typography.body)),
                );
                resp.widget_info(|| {
                    let mut info = WidgetInfo::text_edit(
                        true,
                        &srv.composer_text,
                        &srv.composer_text,
                        placeholder,
                    );
                    info.label = Some("Message composer".to_owned());
                    info
                });

                let enter_pressed = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                let send_clicked = button(ui, theme, "Send", ButtonVariant::Primary).clicked();

                if (enter_pressed || send_clicked) && !srv.composer_text.trim().is_empty() {
                    let text = std::mem::take(&mut srv.composer_text);
                    let reply_to_id = srv.reply_to.take().map(|r| r.message_id);
                    let dm_id = if srv.center_mode == CenterViewMode::DirectMessages {
                        srv.active_dm_id.clone()
                    } else {
                        None
                    };
                    actions.push(UiAction::SendMessage {
                        channel_id: srv.active_channel_id,
                        dm_id,
                        scope: srv.composer_scope,
                        text,
                        reply_to_id,
                    });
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
