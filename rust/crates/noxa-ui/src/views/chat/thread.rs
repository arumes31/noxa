//! Slide-over thread drawer.

use egui::{CornerRadius, ScrollArea, Ui, vec2};

use crate::model::{
    ChatMessageItem, OlderMessages, ServerTabState, UiAction, sanitize_display_text,
    sanitize_multiline_text,
};
use crate::theme::Theme;
use crate::widgets::{ButtonVariant, Icon, button, icon_button_sized, inline_icon};

/// The message that the thread of the reply `msg_id` starts with, which may not
/// be loaded; `None` when `msg_id` is not a loaded reply.
pub fn thread_root(messages: &[ChatMessageItem], msg_id: u64) -> Option<u64> {
    let mut cur = msg_id;
    let mut hops = 0usize;
    let mut root = None;
    while hops < 64 {
        let Some(m) = messages.iter().find(|m| m.id == cur) else {
            break;
        };
        let Some(parent) = m.reply_to.as_ref().map(|r| r.message_id) else {
            break;
        };
        if parent == 0 || parent == cur {
            break;
        }
        root = Some(parent);
        cur = parent;
        hops += 1;
    }
    root
}

/// Says why the first message is not there, and offers to load it.
fn render_missing_root(
    ui: &mut Ui,
    theme: &Theme,
    srv: &ServerTabState,
    root_id: u64,
    actions: &mut Vec<UiAction>,
) {
    let (text, load) = match srv.older_messages {
        OlderMessages::None => ("The first message is not available any more.", None),
        _ if !srv.connected => ("Connect to the server to load the first message.", None),
        OlderMessages::Unknown | OlderMessages::Loading => ("Loading the first message…", None),
        OlderMessages::Failed => ("Could not load the first message.", Some("Try again")),
        OlderMessages::More => ("The first message is further back.", Some("Keep looking")),
    };
    ui.label(
        egui::RichText::new(text)
            .size(theme.typography.sm)
            .color(theme.colors.text_faint),
    );
    if let Some(label) = load
        && button(ui, theme, label, ButtonVariant::Secondary).clicked()
    {
        actions.push(UiAction::OpenThread(root_id));
    }
}

/// Slide-over Thread Drawer showing the root message and thread replies (`midnight.css`).
pub(super) fn render_thread_drawer(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let Some(root_id) = srv.active_thread_msg_id else {
        return;
    };
    let root_msg = srv.messages.iter().find(|m| m.id == root_id).cloned();
    let replies: Vec<ChatMessageItem> = srv
        .messages
        .iter()
        .filter(|m| m.id != root_id && thread_root(&srv.messages, m.id) == Some(root_id))
        .cloned()
        .collect();

    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                inline_icon(ui, Icon::Thread, 15.0, c.accent);
                ui.label(
                    egui::RichText::new("Thread")
                        .font(theme.typography.semibold_font(theme.typography.md))
                        .color(c.text),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button_sized(
                        ui,
                        theme,
                        Icon::Close,
                        "Close thread drawer",
                        vec2(24.0, 24.0),
                        false,
                        false,
                    )
                    .clicked()
                    {
                        srv.active_thread_msg_id = None;
                    }
                });
            });
        });
    ui.separator();

    ScrollArea::vertical()
        .id_salt(("thread-drawer-scroll", root_id))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::NONE
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    if let Some(root) = &root_msg {
                        egui::Frame::NONE
                            .fill(c.bg_panel)
                            .stroke(c.border_stroke())
                            .corner_radius(CornerRadius::same(theme.radius.md))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(
                                            &root.author_name,
                                        ))
                                        .strong()
                                        .color(c.accent),
                                    );
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(&root.timestamp))
                                            .font(theme.typography.mono_font(theme.typography.xs))
                                            .color(c.text_faint),
                                    );
                                });
                                ui.add_space(4.0);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(sanitize_multiline_text(&root.text))
                                            .size(theme.typography.sm)
                                            .color(c.text),
                                    )
                                    .wrap()
                                    .selectable(true),
                                );
                            });
                        ui.add_space(8.0);
                        if !root.unquotable
                            && button(ui, theme, "Reply in thread", ButtonVariant::Secondary)
                                .clicked()
                        {
                            actions.push(UiAction::ReplyToMessage(root.id));
                        }
                    } else {
                        render_missing_root(ui, theme, srv, root_id, actions);
                    }
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "{} {}",
                            replies.len(),
                            if replies.len() == 1 {
                                "reply"
                            } else {
                                "replies"
                            }
                        ))
                        .font(theme.typography.semibold_font(theme.typography.xs))
                        .color(c.text_faint),
                    );
                    ui.add_space(6.0);
                    for rep in &replies {
                        egui::Frame::NONE
                            .fill(c.bg_hover.gamma_multiply(0.45))
                            .corner_radius(CornerRadius::same(theme.radius.sm))
                            .inner_margin(egui::Margin::same(8))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(
                                            &rep.author_name,
                                        ))
                                        .size(theme.typography.sm)
                                        .strong()
                                        .color(c.text),
                                    );
                                    ui.label(
                                        egui::RichText::new(sanitize_display_text(&rep.timestamp))
                                            .font(theme.typography.mono_font(10.5))
                                            .color(c.text_faint),
                                    );
                                });
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(sanitize_multiline_text(&rep.text))
                                            .size(theme.typography.sm)
                                            .color(c.text),
                                    )
                                    .wrap()
                                    .selectable(true),
                                );
                            });
                        ui.add_space(6.0);
                    }
                });
        });
}
