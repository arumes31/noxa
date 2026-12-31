//! Threads and forum of a channel (`discussions.js`).

use egui::{Align, CornerRadius, Layout, ScrollArea, Ui, vec2};
use noxa_netproto::{DiscussionRequest, DiscussionThread};

use super::rich_text::render_rich_message_body;
use super::tools::multiline;
use crate::model::{
    ChatToolAction, DiscussionMode, DiscussionsPanel, ServerTabState, UiAction,
    sanitize_display_text, sanitize_multiline_text,
};
use crate::theme::Theme;
use crate::widgets::{
    BadgeTone, ButtonVariant, badge_pill, button, button_enabled, modal_frame, text_input,
};

const ARCHIVE_HOURS: [(i64, &str); 4] = [
    (0, "Never"),
    (24, "After 24 hours"),
    (72, "After 72 hours"),
    (168, "After 168 hours"),
];

/// One request at a time; the panel stays busy until the answer arrives.
struct Requests<'a> {
    actions: &'a mut Vec<UiAction>,
    pending: Option<(DiscussionRequest, bool)>,
}

impl Requests<'_> {
    fn send(&mut self, request: DiscussionRequest, append: bool) {
        self.pending = Some((request, append));
    }

    fn thread(&mut self, state: &DiscussionsPanel, action: &str) {
        self.send(thread_request(state, action), false);
    }

    fn finish(self, state: &mut DiscussionsPanel) {
        if let Some((request, append)) = self.pending
            && !state.busy
        {
            state.busy = true;
            state.status = "Loading…".to_owned();
            self.actions
                .push(UiAction::ChatTool(ChatToolAction::Discussion {
                    request: Box::new(request),
                    append,
                }));
        }
    }
}

fn thread_request(state: &DiscussionsPanel, action: &str) -> DiscussionRequest {
    DiscussionRequest {
        action: action.to_owned(),
        channel_id: state.channel_id,
        thread_id: state.selected,
        ..Default::default()
    }
}

pub(super) fn render_discussions(
    ctx: &egui::Context,
    theme: &Theme,
    srv: &ServerTabState,
    state: &mut DiscussionsPanel,
    actions: &mut Vec<UiAction>,
) -> bool {
    let title = match state.data.threads.first() {
        Some(thread) if state.selected > 0 => sanitize_display_text(&thread.title),
        _ if state.data.forum => "Forum".to_owned(),
        _ => "Channel threads".to_owned(),
    };
    let me = srv
        .members
        .iter()
        .find(|m| m.is_self)
        .map(|m| m.unique_id.clone())
        .unwrap_or_default();
    let mut requests = Requests {
        actions,
        pending: None,
    };
    let closed = modal_frame(
        ctx,
        theme,
        "discussions",
        &title,
        vec2(680.0, 620.0),
        |ui| {
            ui.add_enabled_ui(!state.busy, |ui| match state.mode {
                DiscussionMode::List => list_page(ui, theme, state, &mut requests),
                DiscussionMode::Thread => thread_page(ui, theme, state, &me, &mut requests),
                DiscussionMode::Create | DiscussionMode::Edit => {
                    post_form(ui, theme, state, &mut requests);
                }
                DiscussionMode::Configure => configure_page(ui, theme, state, &mut requests),
            });
            if !state.status.is_empty() {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(sanitize_display_text(&state.status))
                        .size(theme.typography.sm)
                        .color(theme.colors.text_dim),
                );
            }
        },
    );
    requests.finish(state);
    !closed
}

fn hint(ui: &mut Ui, theme: &Theme, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .size(theme.typography.sm)
            .color(theme.colors.text_faint),
    );
}

fn list_page(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut DiscussionsPanel,
    requests: &mut Requests<'_>,
) {
    ui.horizontal_wrapped(|ui| {
        if button(ui, theme, "New post", ButtonVariant::Primary).clicked() {
            state.mode = DiscussionMode::Create;
            state.title.clear();
            state.body.clear();
            state.tags.clear();
        }
        if button(ui, theme, "Refresh", ButtonVariant::Secondary).clicked() {
            requests.send(state.refresh(), false);
        }
        if state.data.can_manage
            && button(ui, theme, "Forum settings", ButtonVariant::Secondary).clicked()
        {
            state.mode = DiscussionMode::Configure;
            state.forum = state.data.forum;
            state.body = state.data.tags.join("\n");
            state.auto_archive_hours = state.data.auto_archive_hours;
        }
    });
    ui.horizontal_wrapped(|ui| {
        let before = (state.archived, state.tag.clone());
        ui.selectable_value(&mut state.archived, false, "Active");
        ui.selectable_value(&mut state.archived, true, "Archived");
        egui::ComboBox::from_id_salt("discussion-tag")
            .selected_text(if state.tag.is_empty() {
                "All tags".to_owned()
            } else {
                sanitize_display_text(&state.tag)
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut state.tag, String::new(), "All tags");
                for tag in &state.data.tags {
                    ui.selectable_value(&mut state.tag, tag.clone(), sanitize_display_text(tag));
                }
            });
        ui.checkbox(&mut state.following, "Following only");
        if before != (state.archived, state.tag.clone()) {
            requests.send(state.refresh(), false);
        }
    });
    hint(
        ui,
        theme,
        "Threads inherit this channel’s access. Joining follows this conversation independently.",
    );
    ui.add_space(4.0);
    let mut open = None;
    ScrollArea::vertical()
        .id_salt("discussion-list")
        .max_height((ui.ctx().content_rect().height() - 320.0).clamp(120.0, 420.0))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let mut shown: Vec<&DiscussionThread> = state
                .posts
                .iter()
                .filter(|p| !state.following || p.subscribed)
                .collect();
            shown.sort_by_key(|p| !p.pinned);
            if shown.is_empty() && !state.busy {
                hint(
                    ui,
                    theme,
                    "No posts yet. Start a conversation with a new post.",
                );
            }
            for post in shown {
                if post_card(ui, theme, post) {
                    open = Some(post.id);
                }
                ui.add_space(4.0);
            }
            if state.data.has_more
                && let Some(last) = state.posts.last()
                && button(ui, theme, "Load more", ButtonVariant::Secondary).clicked()
            {
                let request = DiscussionRequest {
                    before_id: last.id,
                    before_pinned: last.pinned,
                    ..state.refresh()
                };
                requests.send(request, true);
            }
        });
    if let Some(id) = open {
        state.selected = id;
        state.reply.clear();
        state.request_id.clear();
        requests.thread(state, "get");
    }
}

fn post_card(ui: &mut Ui, theme: &Theme, post: &DiscussionThread) -> bool {
    let c = &theme.colors;
    let title = sanitize_display_text(&post.title);
    let resp = egui::Frame::NONE
        .fill(c.bg_panel)
        .stroke(c.border_stroke())
        .corner_radius(CornerRadius::same(theme.radius.md))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(egui::RichText::new(&title).strong().color(c.text));
            ui.horizontal_wrapped(|ui| {
                for (shown, text) in [
                    (post.pinned, "Pinned"),
                    (post.resolved, "Resolved"),
                    (post.unread, "Unread"),
                ] {
                    if shown {
                        badge_pill(ui, theme, text, BadgeTone::Accent);
                    }
                }
                for tag in &post.tags {
                    badge_pill(ui, theme, &sanitize_display_text(tag), BadgeTone::Neutral);
                }
                hint(ui, theme, &format!("{} messages", post.message_count));
            });
        })
        .response
        .interact(egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::accesskit::Role::Button,
            true,
            format!("Open thread {title}"),
        )
    });
    resp.clicked()
}

fn thread_page(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut DiscussionsPanel,
    me: &str,
    requests: &mut Requests<'_>,
) {
    let thread = state.data.threads.first().cloned();
    ui.horizontal_wrapped(|ui| {
        if button(ui, theme, "All posts", ButtonVariant::Secondary).clicked() {
            state.selected = 0;
            state.reply.clear();
            state.confirm_delete = None;
            requests.send(state.refresh(), false);
            return;
        }
        if button(ui, theme, "Refresh", ButtonVariant::Secondary).clicked() {
            requests.send(state.refresh(), false);
        }
        let Some(thread) = &thread else {
            return;
        };
        let mut act = |ui: &mut Ui, label: &str, action: &str| {
            if button(ui, theme, label, ButtonVariant::Secondary).clicked() {
                requests.thread(state, action);
            }
        };
        if thread.joined {
            act(ui, "Leave thread", "leave");
        } else {
            act(ui, "Join thread", "join");
        }
        let may_change = state.data.can_moderate || (!me.is_empty() && thread.author == me);
        if may_change {
            if thread.archived {
                act(ui, "Reopen thread", "reopen");
            } else {
                act(ui, "Archive thread", "archive");
            }
        }
        let mut toggle = |ui: &mut Ui, label: &str, change: DiscussionRequest| {
            if button(ui, theme, label, ButtonVariant::Secondary).clicked() {
                requests.send(change, false);
            }
        };
        if thread.joined {
            let label = if thread.subscribed {
                "Unfollow updates"
            } else {
                "Follow updates"
            };
            let mut change = thread_request(state, "subscribe");
            change.subscribed = !thread.subscribed;
            toggle(ui, label, change);
        }
        if may_change {
            let label = if thread.resolved {
                "Mark unresolved"
            } else {
                "Mark resolved"
            };
            let mut change = thread_request(state, "resolve");
            change.resolved = !thread.resolved;
            toggle(ui, label, change);
        }
        if state.data.can_moderate {
            let label = if thread.pinned {
                "Unpin post"
            } else {
                "Pin post"
            };
            let mut change = thread_request(state, "pin");
            change.pinned = !thread.pinned;
            toggle(ui, label, change);
        }
        if may_change
            && button(ui, theme, "Edit title and tags", ButtonVariant::Secondary).clicked()
        {
            state.mode = DiscussionMode::Edit;
            state.title.clone_from(&thread.title);
            state.tags.clone_from(&thread.tags);
        }
        if state.data.can_moderate
            && button(ui, theme, "Delete thread", ButtonVariant::Danger).clicked()
        {
            state.confirm_delete = Some(0);
        }
    });
    confirm_delete(ui, theme, state, requests);
    let Some(thread) = thread else {
        return;
    };
    if thread.root_message_id > 0 {
        hint(ui, theme, "Started from a channel message");
    }
    ScrollArea::vertical()
        .id_salt("discussion-thread")
        .max_height((ui.ctx().content_rect().height() - 420.0).clamp(100.0, 320.0))
        .auto_shrink([false, true])
        .stick_to_bottom(true)
        .show(ui, |ui| {
            if state.data.has_more
                && let Some(first) = state.messages.first()
                && button(ui, theme, "Load more", ButtonVariant::Secondary).clicked()
            {
                let mut request = thread_request(state, "get");
                request.before_id = first.id;
                requests.send(request, true);
            }
            for message in &state.messages {
                ui.push_id(message.id, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(sanitize_display_text(&message.from_nickname))
                                .strong()
                                .color(theme.colors.text),
                        );
                        hint(ui, theme, &message_time(message.sent_at));
                        if !message.deleted
                            && state.data.can_moderate
                            && button(ui, theme, "Delete", ButtonVariant::Ghost).clicked()
                        {
                            state.confirm_delete = Some(message.id);
                        }
                    });
                    if message.deleted {
                        hint(ui, theme, "Message deleted");
                    } else {
                        // Encrypted text: its links open, but no preview is asked for.
                        let body = sanitize_multiline_text(&message.body);
                        render_rich_message_body(ui, theme, &body, None, requests.actions);
                    }
                    ui.add_space(6.0);
                });
            }
        });
    if thread.archived {
        hint(
            ui,
            theme,
            "This thread is archived. Reopen it to continue the conversation.",
        );
    } else if !thread.joined {
        hint(ui, theme, "Join this thread to reply and follow updates.");
    } else {
        ui.add_space(6.0);
        multiline(ui, theme, "discussion-reply", &mut state.reply, 3, "Reply");
        ui.add_space(6.0);
        let ready = !state.reply.trim().is_empty();
        if button_enabled(ui, theme, "Send reply", ButtonVariant::Primary, ready).clicked() {
            let mut request = thread_request(state, "send");
            request.text.clone_from(&state.reply);
            requests.send(request, false);
        }
    }
}

/// `YYYY-MM-DD HH:MM` in UTC, as the shell has no time zone of its own.
fn message_time(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    // Civil date from days since 1970 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year}-{month:02}-{day:02} {:02}:{:02} UTC",
        secs / 3600,
        secs / 60 % 60
    )
}

fn confirm_delete(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut DiscussionsPanel,
    requests: &mut Requests<'_>,
) {
    let Some(message_id) = state.confirm_delete else {
        return;
    };
    egui::Frame::NONE
        .stroke(egui::Stroke::new(1.0, theme.colors.danger))
        .corner_radius(CornerRadius::same(theme.radius.md))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.label(if message_id > 0 {
                "This removes the message for everyone. This cannot be undone."
            } else {
                "This removes the thread and all its replies for everyone. This cannot be undone."
            });
            ui.horizontal(|ui| {
                if button(ui, theme, "Delete for everyone", ButtonVariant::Danger).clicked() {
                    let mut request = thread_request(
                        state,
                        if message_id > 0 {
                            "delete_message"
                        } else {
                            "delete"
                        },
                    );
                    request.message_id = message_id;
                    requests.send(request, false);
                    state.confirm_delete = None;
                }
                if button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked() {
                    state.confirm_delete = None;
                }
            });
        });
}

fn post_form(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut DiscussionsPanel,
    requests: &mut Requests<'_>,
) {
    let create = state.mode == DiscussionMode::Create;
    let back = if create { "All posts" } else { "Back" };
    if button(ui, theme, back, ButtonVariant::Secondary).clicked() {
        state.mode = if create {
            DiscussionMode::List
        } else {
            DiscussionMode::Thread
        };
        return;
    }
    ui.add_space(8.0);
    ui.label("Title");
    text_input(
        ui,
        theme,
        "discussion-title",
        &mut state.title,
        "",
        false,
        "Title",
    );
    if create {
        ui.add_space(6.0);
        ui.label("Message");
        multiline(ui, theme, "discussion-body", &mut state.body, 6, "Message");
    }
    if !state.data.tags.is_empty() {
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            for tag in &state.data.tags {
                let mut on = state.tags.contains(tag);
                if ui.checkbox(&mut on, sanitize_display_text(tag)).changed() {
                    if on {
                        state.tags.push(tag.clone());
                    } else {
                        state.tags.retain(|t| t != tag);
                    }
                }
            }
        });
    }
    if create {
        hint(
            ui,
            theme,
            "Titles and tags are visible to members who can read this channel. Messages use channel encryption.",
        );
    }
    ui.add_space(8.0);
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        let title = state.title.trim();
        let ready = !title.is_empty()
            && title.chars().count() <= 120
            && (!create || !state.body.trim().is_empty() && state.body.len() <= 12_000);
        let label = if create { "Create post" } else { "Save" };
        if button_enabled(ui, theme, label, ButtonVariant::Primary, ready).clicked() {
            let mut request = thread_request(state, if create { "create" } else { "edit" });
            request.title = title.to_owned();
            request.tags = state
                .tags
                .iter()
                .filter(|t| state.data.tags.contains(t))
                .cloned()
                .collect();
            if create {
                request.thread_id = 0;
                request.text = state.body.trim().to_owned();
            }
            requests.send(request, false);
        }
    });
}

fn configure_page(
    ui: &mut Ui,
    theme: &Theme,
    state: &mut DiscussionsPanel,
    requests: &mut Requests<'_>,
) {
    if button(ui, theme, "All posts", ButtonVariant::Secondary).clicked() {
        state.mode = DiscussionMode::List;
        return;
    }
    ui.add_space(8.0);
    ui.checkbox(&mut state.forum, "Use this channel as a forum");
    ui.add_space(6.0);
    ui.label("Available tags (one per line, up to 12)");
    multiline(
        ui,
        theme,
        "discussion-tags",
        &mut state.body,
        5,
        "Available tags",
    );
    ui.add_space(6.0);
    ui.label("Archive inactive threads");
    ui.horizontal_wrapped(|ui| {
        for (hours, label) in ARCHIVE_HOURS {
            ui.selectable_value(&mut state.auto_archive_hours, hours, label);
        }
    });
    ui.add_space(8.0);
    if button(ui, theme, "Save", ButtonVariant::Primary).clicked() {
        let tags: Vec<String> = state
            .body
            .lines()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect();
        let mut seen = std::collections::HashSet::new();
        if tags.len() > 12
            || tags.iter().any(|t| t.chars().count() > 32)
            || !tags.iter().all(|t| seen.insert(t))
        {
            state.status = "Use up to 12 unique tags, each at most 32 characters.".to_owned();
            return;
        }
        let mut request = thread_request(state, "configure");
        request.thread_id = 0;
        request.forum = state.forum;
        request.auto_archive_hours = state.auto_archive_hours;
        request.tags = tags;
        requests.send(request, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noxa_netproto::{ChatHistoryEntry, DiscussionResult};

    #[test]
    fn answers_move_between_list_and_thread() {
        let entry = |id| ChatHistoryEntry {
            id,
            ..Default::default()
        };
        let mut state = DiscussionsPanel {
            channel_id: 3,
            reply: "text".into(),
            ..Default::default()
        };
        let created = DiscussionResult {
            thread_id: 9,
            messages: vec![entry(5), entry(6)],
            ..Default::default()
        };
        state.apply("create", created, false);
        assert_eq!((state.selected, state.mode), (9, DiscussionMode::Thread));
        let older = DiscussionResult {
            messages: vec![entry(4), entry(5)],
            ..Default::default()
        };
        state.apply("get", older, true);
        assert_eq!(
            state.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
            [4, 5, 6]
        );
        assert_eq!(state.reply, "text");
        state.apply("send", DiscussionResult::default(), false);
        assert_eq!(state.reply, "");
        state.apply("delete", DiscussionResult::default(), false);
        assert_eq!((state.selected, state.mode), (0, DiscussionMode::List));
        assert_eq!(state.refresh().action, "list");
    }

    #[test]
    fn message_times_are_calendar_dates() {
        assert_eq!(message_time(0), "1970-01-01 00:00 UTC");
        assert_eq!(message_time(1_709_210_096), "2024-02-29 12:34 UTC");
    }
}
