//! Quick switcher dialog.

use std::collections::HashSet;

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Id, Key, Rect, ScrollArea, Sense, Stroke,
    StrokeKind, Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};

use crate::model::{
    BlockedPerson, CenterViewMode, DialogState, ServerTabState, SettingsTab, UiAction, UiState,
    sanitize_display_text,
};
use crate::theme::Theme;
use crate::widgets::{modal_frame, search_input};

/// Everybody the user can write to: online, in a private chat, or a contact
/// (`buildMemberCandidates`), each once, with ID, name and kind.
fn people(srv: &ServerTabState, contacts: &[BlockedPerson]) -> Vec<(String, String, &'static str)> {
    let me = srv.members.iter().filter(|m| m.is_self || m.blocked);
    let mut seen: HashSet<&str> = me.map(|m| m.unique_id.as_str()).collect();
    let online = srv.members.iter();
    let online = online.map(|m| (&m.unique_id, &m.nickname, "Online"));
    let chats = srv.dm_conversations.iter().filter(|dm| !dm.is_group);
    let chats = chats.map(|dm| (&dm.peer_uid, &dm.title, "DM"));
    let contacts = contacts.iter().map(|c| (&c.unique_id, &c.name, "Contact"));
    online
        .chain(chats)
        .chain(contacts)
        .filter(|(uid, ..)| !uid.is_empty() && seen.insert(uid.as_str()))
        .map(|(uid, name, kind)| (uid.clone(), sanitize_display_text(name), kind))
        .collect()
}

/// Spotlight `Ctrl+K` Quick Switcher (`480px`) with keyboard `ArrowUp`/`ArrowDown`/`Enter`
/// navigation, right-aligned kind hints, auto-focus on open, and help footer.
/// With `contacts` it lists only people, for a new private chat.
pub(super) fn render_quick_switcher_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    mut query: String,
    contacts: Option<Vec<BlockedPerson>>,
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
        if contacts.is_some() {
            "New direct message"
        } else {
            "Quick Switcher"
        },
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
                if contacts.is_some() {
                    "Name or account ID…"
                } else {
                    "Jump to a channel, person, DM, or settings page…"
                },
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
                Person(String),
                Settings(SettingsTab),
            }

            let mut items: Vec<(String, &'static str, QuickTarget)> = Vec::new();
            if let (Some(contacts), Some(srv)) = (&contacts, state.active_server()) {
                for (uid, name, kind) in people(srv, contacts) {
                    if name.to_lowercase().contains(&query.trim().to_lowercase()) {
                        items.push((name, kind, QuickTarget::Person(uid)));
                    }
                }
                let id = query.trim();
                if items.is_empty() && id.len() >= 8 && !id.contains(char::is_whitespace) {
                    let label = format!("Use account ID {}", sanitize_display_text(id));
                    items.push((label, "ID", QuickTarget::Person(id.to_owned())));
                }
            } else if let Some(srv) = state.active_server() {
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
                for (uid, name, kind) in people(srv, &[]) {
                    if kind == "Online" && name.to_ascii_lowercase().contains(&needle) {
                        items.push((name, "Person", QuickTarget::Person(uid)));
                    }
                }
            }
            for &tab in SettingsTab::ALL {
                if contacts.is_some() {
                    break;
                }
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
                            egui::RichText::new(if contacts.is_some() {
                                "Nobody found. You can also paste an account ID."
                            } else {
                                "No matching channels, people, DMs, or settings."
                            })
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
                Some(QuickTarget::Person(uid)) => {
                    ui.ctx().data_mut(|d| d.insert_temp(sel_id, 0usize));
                    actions.push(UiAction::OpenMemberDm(uid));
                    state.dialog = DialogState::None;
                }
                Some(QuickTarget::Settings(tab)) => {
                    ui.ctx().data_mut(|d| d.insert_temp(sel_id, 0usize));
                    actions.push(UiAction::OpenSettings(tab));
                    state.dialog = DialogState::None;
                }
                None => {
                    state.dialog = match contacts {
                        Some(contacts) => DialogState::NewDirectMessage { query, contacts },
                        None => DialogState::QuickSwitcher { query },
                    };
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
