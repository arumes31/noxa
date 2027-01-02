//! Unified search dialog.

use egui::{CornerRadius, CursorIcon, ScrollArea, Sense, WidgetInfo, accesskit::Role, vec2};

use super::updater::format_bytes_human;
use crate::model::{
    CenterViewMode, DialogState, SearchScopeTab, UiAction, UiState, sanitize_display_text,
    sanitize_multiline_text,
};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, badge_pill, button, modal_frame, search_input, text_input_with_width,
    toggle_switch,
};

/// 2-Column Unified Search (`midnight.css .search-workspace`):
/// 5 scope tabs (`All`, `Messages`, `Files`, `Members`, `Channels`) + right Context Preview Pane.
pub(super) fn render_unified_search_modal(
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

            let mut search = false;
            ui.horizontal(|ui| {
                let field = vec2((ui.available_width() - 100.0).max(120.0), 32.0);
                ui.allocate_ui(field, |ui| {
                    let typed = search_input(
                        ui,
                        theme,
                        "unified-search-query",
                        &mut state.unified_search.query,
                        "Search messages, files, members and channels…",
                        "Unified search query",
                    );
                    search = typed.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                });
                search |= button(ui, theme, "Search", ButtonVariant::Primary).clicked();
            });
            let private = state.active_server().is_some_and(|srv| {
                srv.center_mode == CenterViewMode::DirectMessages && srv.active_dm_id.is_some()
            });
            let everywhere = if private {
                "This conversation"
            } else {
                "All channels"
            };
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
                    .unwrap_or_else(|| everywhere.to_owned());
                egui::ComboBox::from_id_salt("unified-search-channel")
                    .selected_text(selected_ch_label)
                    .width(150.0)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(
                                state.unified_search.channel_filter.is_none(),
                                everywhere,
                            )
                            .clicked()
                        {
                            state.unified_search.channel_filter = None;
                            search = true;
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
                                search = true;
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

                ui.add_space(8.0);
                let days = &mut state.unified_search.days;
                let ranges = [
                    (0, "Any date"),
                    (1, "Last day"),
                    (7, "Last 7 days"),
                    (30, "Last 30 days"),
                ];
                let shown = ranges.iter().find(|(d, _)| d == days);
                egui::ComboBox::from_id_salt("unified-search-days")
                    .selected_text(shown.map_or("Any date", |(_, label)| label))
                    .show_ui(ui, |ui| {
                        for (range, label) in ranges {
                            ui.selectable_value(days, range, label);
                        }
                    });
                let oldest = &mut state.unified_search.oldest_first;
                egui::ComboBox::from_id_salt("unified-search-order")
                    .selected_text(if *oldest {
                        "Oldest first"
                    } else {
                        "Newest first"
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(oldest, false, "Newest first");
                        ui.selectable_value(oldest, true, "Oldest first");
                    });
            });
            if search && !state.unified_search.query.trim().is_empty() {
                actions.push(UiAction::SearchMessages);
            }
            let found = state.unified_search.query.trim() == state.unified_search.searched;
            let status = if found {
                &state.unified_search.status
            } else {
                "Press Enter to search in messages."
            };
            if !status.is_empty() && !state.unified_search.query.trim().is_empty() {
                ui.label(
                    egui::RichText::new(status)
                        .size(theme.typography.sm)
                        .color(c.text_dim),
                );
            }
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

            if found && (include_messages || scope_tab == SearchScopeTab::Files) {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |now| now.as_millis() as i64);
                let days = i64::from(state.unified_search.days);
                for (i, hit) in state.unified_search.hits.iter().enumerate() {
                    if days > 0 && hit.sent_at_ms < now - days * 86_400_000 {
                        continue;
                    }
                    if state.unified_search.has_attachment && !hit.has_attachment {
                        continue;
                    }
                    if scope_tab == SearchScopeTab::Files && !hit.has_attachment {
                        continue;
                    }
                    if let Some(cid) = ch_filter
                        && hit.target.channel_id != cid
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
                // The hits are in the order they were found, channel by channel.
                results.sort_by_key(|row| match row {
                    SearchRowItem::Message { hit_idx } => {
                        let at = state.unified_search.hits[*hit_idx].sent_at_ms;
                        if state.unified_search.oldest_first {
                            at
                        } else {
                            -at
                        }
                    }
                    _ => 0,
                });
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
                let down = egui::Layout::top_down(egui::Align::Min);
                ui.allocate_ui_with_layout(vec2(left_w, col_h), down, |ui| {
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
                                                            jump = Some(hit.target.clone());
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
                                                    jump = Some(hit.target.clone());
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
            if let Some(target) = jump {
                state.dialog = DialogState::None;
                actions.push(UiAction::OpenSavedMessage(target));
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
