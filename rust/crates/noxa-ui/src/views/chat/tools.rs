//! Dialogs behind the composer buttons (emoji, poll, voice message), staged
//! files with their upload state, and the opened attachment.

use egui::{Align, CornerRadius, Id, Key, Layout, ScrollArea, Sense, TextEdit, Ui, pos2, vec2};

use super::attachments::format_bytes;
use super::discussions::render_discussions;
use crate::model::{
    AttachmentContent, AttachmentView, ChatToolAction, ComposerPanel, EMOJI_SECTIONS, EmojiPanel,
    PollDuration, PollForm, RecorderPhase, SaveState, ServerEmoji, ServerTabState, UiAction,
    VoiceRecorder, safe_unit_f32, sanitize_display_text, sanitize_multiline_text, search_emoji,
    unique_emoji,
};
use crate::theme::Theme;
use crate::widgets::{
    ButtonVariant, Icon, button, button_enabled, icon_button_sized, modal_frame, search_input,
    text_input,
};

/// Longest voice message (`voice-recording.js VOICE_MAX_MS`).
pub const VOICE_MAX_MS: u64 = 5 * 60 * 1000;

fn tool(actions: &mut Vec<UiAction>, action: ChatToolAction) {
    actions.push(UiAction::ChatTool(action));
}

/// `m:ss`, or `h:mm:ss` from an hour.
pub(super) fn clock_time(ms: u64) -> String {
    let secs = ms / 1000;
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

/// Texture of an image that only changes when `key` does.
pub(crate) fn texture(
    ctx: &egui::Context,
    key: Id,
    image: &std::sync::Arc<egui::ColorImage>,
) -> egui::TextureHandle {
    // The weak reference keeps the address from being used for another image.
    type Cached = (std::sync::Weak<egui::ColorImage>, egui::TextureHandle);
    let source = std::sync::Arc::downgrade(image);
    if let Some((from, handle)) = ctx.data(|d| d.get_temp::<Cached>(key))
        && from.ptr_eq(&source)
    {
        return handle;
    }
    let handle = ctx.load_texture("chat-image", image.clone(), egui::TextureOptions::LINEAR);
    ctx.data_mut(|d| d.insert_temp::<Cached>(key, (source, handle.clone())));
    handle
}

/// Files dropped anywhere on the window belong to the visible conversation.
pub(super) fn take_dropped_files(ui: &mut Ui, theme: &Theme, actions: &mut Vec<UiAction>) {
    let paths: Vec<_> = ui.input(|i| {
        i.raw
            .dropped_files
            .iter()
            .map(|f| f.path().to_path_buf())
            .collect()
    });
    if !paths.is_empty() {
        tool(actions, ChatToolAction::StageFiles(paths));
    }
    if ui.input(|i| !i.raw.hovered_files.is_empty()) {
        let rect = ui.max_rect().shrink(6.0);
        let painter = ui.ctx().layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            Id::unique("chat-drop"),
        ));
        painter.rect(
            rect,
            CornerRadius::same(12),
            theme.colors.overlay_scrim,
            egui::Stroke::new(2.0, theme.colors.accent),
            egui::StrokeKind::Inside,
        );
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "Drop files to attach them",
            theme.typography.bold_font(theme.typography.lg),
            theme.colors.text,
        );
    }
}

/// Staged files and running or failed uploads of the visible conversation.
pub(super) fn render_file_strip(
    ui: &mut Ui,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
    side: i8,
    room: f32,
) {
    let conversation = srv.visible_conversation();
    let uploads = srv
        .uploads
        .iter()
        .filter(|u| u.conversation == conversation);
    if srv.pending_attachments.is_empty() && uploads.clone().next().is_none() {
        return;
    }
    let c = &theme.colors;
    let small = vec2(22.0, 22.0);
    let chip = |ui: &mut Ui, add: &mut dyn FnMut(&mut Ui)| {
        egui::Frame::NONE
            .fill(c.bg_panel)
            .stroke(c.border_stroke())
            .corner_radius(CornerRadius::same(theme.radius.md))
            .inner_margin(egui::Margin::symmetric(8, 4))
            .show(ui, |ui| ui.horizontal(add));
    };
    let name_label = |ui: &mut Ui, name: &str, detail: &str| {
        let name = sanitize_display_text(name);
        ui.scope(|ui| {
            // The rest of the row is for the progress and the buttons.
            ui.set_max_width(ui.available_width() / 2.0);
            let text = egui::RichText::new(name.as_str()).size(12.0).color(c.text);
            ui.add(egui::Label::new(text).truncate())
                .on_hover_text(&name);
        });
        ui.label(egui::RichText::new(detail).size(11.0).color(c.text_faint));
    };
    let mut remove = None;
    egui::Frame::NONE
        .outer_margin(egui::Margin {
            left: side,
            right: side,
            top: 6,
            bottom: 0,
        })
        .show(ui, |ui| {
            ScrollArea::vertical()
                .id_salt("composer-files")
                .max_height((room - 200.0).clamp(34.0, 120.0))
                .show(ui, |ui| {
                    // One file per row: a wrapped row of frames would push Send out of a narrow chat.
                    ui.vertical(|ui| {
                        for upload in uploads {
                            chip(ui, &mut |ui| {
                                name_label(ui, &upload.name, "");
                                let (label, action) = if let Some(error) = &upload.error {
                                    let error = egui::RichText::new(sanitize_display_text(error))
                                        .size(11.0)
                                        .color(c.danger);
                                    ui.scope(|ui| {
                                        // Room for the retry and remove buttons.
                                        ui.set_max_width((ui.available_width() - 72.0).max(24.0));
                                        ui.add(egui::Label::new(error).truncate());
                                    });
                                    if icon_button_sized(
                                        ui,
                                        theme,
                                        Icon::Refresh,
                                        "Retry upload",
                                        small,
                                        false,
                                        false,
                                    )
                                    .clicked()
                                    {
                                        tool(
                                            actions,
                                            ChatToolAction::RetryUpload(upload.id.clone()),
                                        );
                                    }
                                    (
                                        "Remove file",
                                        ChatToolAction::CancelUpload(upload.id.clone()),
                                    )
                                } else {
                                    ui.add(
                                        egui::ProgressBar::new(safe_unit_f32(
                                            upload.progress.unwrap_or(0.0),
                                        ))
                                        .desired_width(90.0)
                                        .show_percentage(),
                                    );
                                    (
                                        "Cancel upload",
                                        ChatToolAction::CancelUpload(upload.id.clone()),
                                    )
                                };
                                if icon_button_sized(
                                    ui,
                                    theme,
                                    Icon::Close,
                                    label,
                                    small,
                                    false,
                                    false,
                                )
                                .clicked()
                                {
                                    tool(actions, action);
                                }
                            });
                        }
                        for (i, file) in srv.pending_attachments.iter().enumerate() {
                            ui.push_id(file.id, |ui| {
                                chip(ui, &mut |ui| {
                                    name_label(ui, &file.name, &format_bytes(file.size_bytes));
                                    if icon_button_sized(
                                        ui,
                                        theme,
                                        Icon::Close,
                                        "Remove file",
                                        small,
                                        false,
                                        false,
                                    )
                                    .clicked()
                                    {
                                        remove = Some(i);
                                    }
                                });
                            });
                        }
                    });
                });
        });
    if let Some(i) = remove {
        srv.pending_attachments.remove(i);
    }
}

/// Everything that lies above the chat: the open tool and the open attachment.
pub(crate) fn render_overlays(
    ctx: &egui::Context,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    if srv.attachment_view.is_some() {
        render_attachment_view(ctx, theme, srv, actions);
    }
    let escape = srv.composer_panel != ComposerPanel::None
        && srv.attachment_view.is_none()
        && ctx.input(|i| i.key_pressed(Key::Escape));
    let mut panel = std::mem::take(&mut srv.composer_panel);
    let keep = match &mut panel {
        ComposerPanel::None => false,
        ComposerPanel::Emoji(emoji) => render_emoji_picker(ctx, theme, srv, emoji, actions),
        ComposerPanel::Poll(form) => render_poll_form(ctx, theme, form, actions),
        ComposerPanel::Voice(voice) => render_voice_recorder(ctx, theme, voice, actions),
        ComposerPanel::Discussions(state) => render_discussions(ctx, theme, srv, state, actions),
    };
    if keep && !escape {
        srv.composer_panel = panel;
    } else if let ComposerPanel::Voice(_) = panel {
        tool(actions, ChatToolAction::DiscardRecording);
    } else if panel != ComposerPanel::None {
        srv.composer_focus = true;
    }
}

fn error_line(ui: &mut Ui, theme: &Theme, error: &str) {
    ui.label(
        egui::RichText::new(sanitize_display_text(error))
            .size(theme.typography.sm)
            .color(theme.colors.danger),
    );
}

fn render_emoji_picker(
    ctx: &egui::Context,
    theme: &Theme,
    srv: &mut ServerTabState,
    panel: &mut EmojiPanel,
    actions: &mut Vec<UiAction>,
) -> bool {
    let screen = ctx.content_rect();
    let size = vec2(
        348.0_f32.min(screen.width() - 24.0),
        420.0_f32.min(screen.height() - 120.0),
    );
    let mut chosen = None;
    let area = egui::Area::new(Id::unique("emoji-picker"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::RIGHT_BOTTOM, vec2(-24.0, -86.0))
        .show(ctx, |ui| {
            egui::Frame::popup(&ctx.global_style())
                .fill(theme.colors.bg_raised)
                .stroke(theme.colors.border_stroke())
                .show(ui, |ui| {
                    ui.set_width(size.x);
                    let search = search_input(
                        ui,
                        theme,
                        "emoji-search",
                        &mut panel.query,
                        "Search emoji",
                        "Search emoji",
                    );
                    if panel.focus_search {
                        panel.focus_search = false;
                        search.request_focus();
                    }
                    let enter = search.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    ScrollArea::vertical()
                        .id_salt("emoji-scroll")
                        .max_height(size.y)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            chosen = emoji_sections(ui, theme, srv, panel, actions, enter);
                        });
                });
        });
    if let Some(emoji) = chosen {
        tool(actions, ChatToolAction::EmojiUsed(emoji.clone()));
        srv.composer_insert = Some(emoji);
        return false;
    }
    // A click elsewhere closes the picker, but not the one that opened it.
    let outside = ctx.input(|i| {
        i.pointer.any_click()
            && i.pointer
                .interact_pos()
                .is_some_and(|p| !area.response.rect.contains(p))
    });
    let just_opened = std::mem::take(&mut panel.just_opened);
    !outside || just_opened
}

/// What the server accepts as the name of an emoji.
fn valid_shortcode(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

/// Renames and deletes the emoji of the server (`openEmojiManager`).
fn manage_emoji(
    ui: &mut Ui,
    theme: &Theme,
    srv: &ServerTabState,
    panel: &mut EmojiPanel,
    actions: &mut Vec<UiAction>,
) {
    if button(ui, theme, "Back to all emoji", ButtonVariant::Ghost).clicked() {
        panel.managing = false;
        panel.renaming = None;
        panel.deleting = None;
        panel.error = None;
    }
    if let Some(error) = &panel.error {
        error_line(ui, theme, error);
    }
    if srv.server_emoji.is_empty() {
        ui.label(egui::RichText::new("No server emoji").color(theme.colors.text_faint));
    }
    let idle = !panel.busy;
    for emoji in &srv.server_emoji {
        let name = &emoji.name;
        let shown = format!(":{}:", sanitize_display_text(name));
        if panel.deleting.as_ref() == Some(name) {
            ui.label(format!(
                "Delete {shown} for everyone? This cannot be undone."
            ));
            ui.horizontal(|ui| {
                if button_enabled(ui, theme, "Delete", ButtonVariant::Danger, idle).clicked() {
                    panel.busy = true;
                    tool(actions, ChatToolAction::DeleteServerEmoji(name.clone()));
                }
                if button(ui, theme, "Keep", ButtonVariant::Secondary).clicked() {
                    panel.deleting = None;
                }
            });
            continue;
        }
        if let Some((_, new_name)) = panel.renaming.as_mut().filter(|(old, _)| old == name) {
            ui.label(format!(
                "New name of {shown} (sent messages keep the old one)"
            ));
            let mut keep = false;
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 160.0).max(80.0);
                crate::widgets::text_input_with_width(
                    ui,
                    theme,
                    "emoji-new-name",
                    new_name,
                    "New name",
                    false,
                    "New emoji name (a-z, digits, _ and -)",
                    width,
                );
                let new = new_name.trim();
                let valid = idle && new != name && valid_shortcode(new);
                if button_enabled(ui, theme, "Rename", ButtonVariant::Primary, valid).clicked() {
                    panel.busy = true;
                    let (name, new_name) = (name.clone(), new.to_owned());
                    tool(
                        actions,
                        ChatToolAction::RenameServerEmoji { name, new_name },
                    );
                }
                keep = button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked();
            });
            if keep {
                panel.renaming = None;
            }
            continue;
        }
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::hover());
            if let Some(image) = &emoji.image {
                let id = Id::unique(("server-emoji", &format!(":{name}:")));
                egui::Image::new(&texture(ui.ctx(), id, image)).paint_at(ui, rect);
            }
            ui.label(&shown);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let size = vec2(26.0, 26.0);
                let label = format!("Delete {shown}");
                if icon_button_sized(ui, theme, Icon::Trash, &label, size, false, true).clicked() {
                    panel.deleting = Some(name.clone());
                    panel.renaming = None;
                }
                let label = format!("Rename {shown}");
                if icon_button_sized(ui, theme, Icon::Edit, &label, size, false, false).clicked() {
                    panel.renaming = Some((name.clone(), name.clone()));
                    panel.deleting = None;
                }
            });
        });
    }
}

fn emoji_sections(
    ui: &mut Ui,
    theme: &Theme,
    srv: &ServerTabState,
    panel: &mut EmojiPanel,
    actions: &mut Vec<UiAction>,
    enter: bool,
) -> Option<String> {
    if panel.managing {
        manage_emoji(ui, theme, srv, panel, actions);
        return None;
    }
    let heading = |ui: &mut Ui, text: &str| {
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(text)
                .size(theme.typography.xs)
                .strong()
                .color(theme.colors.text_dim),
        );
    };
    let mut chosen = None;
    let mut grid = |ui: &mut Ui, section: &str, list: &[String]| {
        ui.push_id(section, |ui| {
            ui.spacing_mut().item_spacing = vec2(2.0, 2.0);
            ui.horizontal_wrapped(|ui| {
                for emoji in list {
                    if let Some(picked) = emoji_button(ui, theme, &srv.server_emoji, emoji, actions)
                    {
                        chosen = Some(picked);
                    }
                }
            });
        });
    };
    let names = || srv.server_emoji.iter().map(|e| e.name.as_str());
    if !panel.query.trim().is_empty() {
        let mut found = search_emoji(&panel.query, names());
        found.truncate(80);
        if enter && let Some(first) = found.first() {
            return Some(first.clone());
        }
        if found.is_empty() {
            ui.label(egui::RichText::new("No matching emoji").color(theme.colors.text_faint));
        }
        grid(ui, "results", &found);
        return chosen;
    }
    let known = |list: &[String]| -> Vec<String> {
        let built_in = unique_emoji();
        let is_known = |e: &&String| {
            built_in.iter().any(|(_, b)| b == e)
                || names().any(|n| e.trim_matches(':') == n && e.starts_with(':'))
        };
        list.iter().filter(is_known).cloned().collect()
    };
    for (title, list) in [
        ("Favorites", known(&panel.favorites)),
        ("Recently used", known(&panel.recents)),
    ] {
        if !list.is_empty() {
            heading(ui, title);
            grid(ui, title, &list);
        }
    }
    let all = unique_emoji();
    for (title, from, to) in EMOJI_SECTIONS {
        heading(ui, title);
        let list: Vec<String> = all[from..to.min(all.len())]
            .iter()
            .map(|(_, e)| (*e).to_owned())
            .collect();
        grid(ui, title, &list);
    }
    heading(ui, "Server emoji");
    let custom: Vec<String> = names().map(|n| format!(":{n}:")).collect();
    grid(ui, "server", &custom);
    if !custom.is_empty() && button(ui, theme, "Rename or delete…", ButtonVariant::Ghost).clicked()
    {
        panel.managing = true;
        panel.error = None;
    }
    ui.horizontal(|ui| {
        let width = (ui.available_width() - 90.0).max(80.0);
        crate::widgets::text_input_with_width(
            ui,
            theme,
            "emoji-upload-name",
            &mut panel.upload_name,
            "New shortcode",
            false,
            "Emoji shortcode (a-z, digits, _ and -)",
            width,
        );
        let name = panel.upload_name.trim();
        let valid = valid_shortcode(name);
        if button_enabled(ui, theme, "Upload…", ButtonVariant::Secondary, valid).clicked() {
            tool(actions, ChatToolAction::UploadServerEmoji(name.to_owned()));
        }
    });
    if let Some(error) = &panel.error {
        error_line(ui, theme, error);
    }
    chosen
}

fn emoji_button(
    ui: &mut Ui,
    theme: &Theme,
    server: &[ServerEmoji],
    emoji: &str,
    actions: &mut Vec<UiAction>,
) -> Option<String> {
    let custom = server.iter().find(|e| {
        emoji
            .strip_prefix(':')
            .and_then(|n| n.strip_suffix(':'))
            .is_some_and(|n| n == e.name)
    });
    let label = match custom {
        Some(e) => format!(":{}:", e.name),
        None => crate::model::EMOJI
            .iter()
            .find(|(_, e, _)| *e == emoji)
            .map_or_else(|| emoji.to_owned(), |(code, ..)| format!(":{code}:")),
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(34.0, 32.0), Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::accesskit::Role::Button, true, label.as_str())
    });
    if ui.is_rect_visible(rect) {
        if resp.hovered() || resp.has_focus() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(6), theme.colors.bg_hover);
        }
        if let Some(image) = custom.and_then(|e| e.image.as_ref()) {
            let handle = texture(ui.ctx(), Id::unique(("server-emoji", &label)), image);
            egui::Image::new(&handle)
                .fit_to_exact_size(vec2(24.0, 24.0))
                .paint_at(
                    ui,
                    egui::Rect::from_center_size(rect.center(), vec2(24.0, 24.0)),
                );
        } else {
            let (text, size) = if custom.is_some() {
                ("…", 14.0)
            } else {
                (emoji, 20.0)
            };
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                text,
                theme.typography.body_font(size),
                theme.colors.text,
            );
        }
    }
    let favorite = resp.secondary_clicked() || resp.clicked() && ui.input(|i| i.modifiers.alt);
    let clicked = resp.clicked() && !favorite;
    resp.on_hover_text(format!(
        "{label}\nRight-click or Alt+click to change favorites"
    ));
    if favorite {
        tool(
            actions,
            ChatToolAction::ToggleEmojiFavorite(emoji.to_owned()),
        );
    }
    clicked.then(|| emoji.to_owned())
}

/// The options of a poll form, or why it cannot be created (`validatePoll`).
pub fn poll_options(form: &PollForm) -> Result<Vec<String>, &'static str> {
    let options: Vec<String> = form
        .options
        .lines()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect();
    let question = form.question.trim();
    let mut seen = std::collections::HashSet::new();
    if question.is_empty() || question.chars().count() > 300 {
        Err("Enter a question of up to 300 characters.")
    } else if !(2..=10).contains(&options.len()) {
        Err("Enter 2 to 10 options, one per line.")
    } else if options.iter().any(|o| o.chars().count() > 80) {
        Err("Each option can have up to 80 characters.")
    } else if !options.iter().all(|o| seen.insert(o.to_lowercase())) {
        Err("Each option must be different.")
    } else {
        Ok(options)
    }
}

fn field_label(ui: &mut Ui, theme: &Theme, text: &str) {
    ui.add_space(6.0);
    ui.label(
        egui::RichText::new(text)
            .size(theme.typography.sm)
            .color(theme.colors.text_dim),
    );
}

fn render_poll_form(
    ctx: &egui::Context,
    theme: &Theme,
    form: &mut PollForm,
    actions: &mut Vec<UiAction>,
) -> bool {
    let mut open = true;
    let closed = modal_frame(
        ctx,
        theme,
        "poll-form",
        "Create poll",
        vec2(480.0, 460.0),
        |ui| {
            ui.add_enabled_ui(!form.busy, |ui| {
                field_label(ui, theme, "Question");
                text_input(
                    ui,
                    theme,
                    "poll-question",
                    &mut form.question,
                    "",
                    false,
                    "Question",
                );
                field_label(ui, theme, "Options — one per line (2–10)");
                multiline(
                    ui,
                    theme,
                    "poll-options",
                    &mut form.options,
                    5,
                    "Poll options",
                );
                ui.add_space(8.0);
                ui.checkbox(&mut form.multiple, "Allow multiple answers");
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Ends in");
                    for duration in PollDuration::ALL {
                        ui.selectable_value(&mut form.duration, duration, duration.label());
                    }
                });
            });
            if let Some(error) = &form.error {
                ui.add_space(6.0);
                error_line(ui, theme, error);
            }
            ui.add_space(14.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = if form.busy {
                    "Creating…"
                } else {
                    "Create poll"
                };
                if button_enabled(ui, theme, label, ButtonVariant::Primary, !form.busy).clicked() {
                    match poll_options(form) {
                        Ok(_) => tool(actions, ChatToolAction::CreatePoll),
                        Err(error) => form.error = Some(error.to_owned()),
                    }
                }
                if button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked() {
                    open = false;
                }
            });
        },
    );
    open && !closed
}

pub(super) fn multiline(
    ui: &mut Ui,
    theme: &Theme,
    id: &str,
    value: &mut String,
    rows: usize,
    label: &str,
) {
    ScrollArea::vertical()
        .id_salt((id, "scroll"))
        .max_height(rows as f32 * 24.0 + 16.0)
        .show(ui, |ui| {
            let resp = ui.add(
                TextEdit::multiline(value)
                    .id_salt(id)
                    .desired_rows(rows)
                    .desired_width(f32::INFINITY)
                    .font(theme.typography.body_font(theme.typography.body)),
            );
            resp.widget_info(|| {
                let mut info = egui::WidgetInfo::text_edit(true, &*value, &*value, "");
                info.label = Some(label.to_owned());
                info
            });
        });
}

fn render_voice_recorder(
    ctx: &egui::Context,
    theme: &Theme,
    voice: &mut VoiceRecorder,
    actions: &mut Vec<UiAction>,
) -> bool {
    let c = &theme.colors;
    let mut open = true;
    let closed = modal_frame(
        ctx,
        theme,
        "voice-recorder",
        "Voice message",
        vec2(480.0, 320.0),
        |ui| {
            ui.label(
            egui::RichText::new(
                "Record up to 5 minutes. Preview locally before sending; your recording uses encrypted attachments.",
            )
            .size(theme.typography.sm)
            .color(c.text_dim),
        );
            ui.add_space(10.0);
            let status = match voice.phase {
                RecorderPhase::Idle => "",
                RecorderPhase::Recording => "Recording",
                RecorderPhase::Ready | RecorderPhase::Playing => "Ready to preview or send",
            };
            if !status.is_empty() {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "{} / {}",
                            clock_time(voice.elapsed_ms),
                            clock_time(VOICE_MAX_MS)
                        ))
                        .font(theme.typography.mono_font(theme.typography.body))
                        .color(c.text),
                    );
                    ui.label(egui::RichText::new(status).color(c.text_dim));
                });
            }
            if voice.phase == RecorderPhase::Recording {
                let (rect, resp) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 10.0), Sense::hover());
                resp.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::accesskit::Role::Meter,
                        true,
                        "Recording microphone level",
                    )
                });
                let share = safe_unit_f32((voice.level_db + 60.0) / 60.0);
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(5), c.bg_hover);
                let filled = egui::Rect::from_min_max(
                    rect.min,
                    pos2(rect.left() + rect.width() * share, rect.bottom()),
                );
                let color = if voice.level_db > -1.0 {
                    c.danger
                } else {
                    c.accent
                };
                ui.painter()
                    .rect_filled(filled, CornerRadius::same(5), color);
                if voice.elapsed_ms + 30_000 >= VOICE_MAX_MS {
                    ui.label(
                        egui::RichText::new(
                            "30 seconds left. Recording stops automatically at 5:00.",
                        )
                        .color(c.warn),
                    );
                }
            }
            if let Some(error) = &voice.error {
                error_line(ui, theme, error);
            }
            ui.add_space(14.0);
            ui.horizontal_wrapped(|ui| {
                let phase = voice.phase;
                let has_recording = matches!(phase, RecorderPhase::Ready | RecorderPhase::Playing);
                if phase == RecorderPhase::Recording {
                    if button(ui, theme, "Stop recording", ButtonVariant::Primary).clicked() {
                        tool(actions, ChatToolAction::StopRecording);
                    }
                } else {
                    let label = if has_recording {
                        "Record again"
                    } else {
                        "Start recording"
                    };
                    let variant = if has_recording {
                        ButtonVariant::Secondary
                    } else {
                        ButtonVariant::Primary
                    };
                    if button(ui, theme, label, variant).clicked() {
                        tool(actions, ChatToolAction::StartRecording);
                    }
                }
                if has_recording {
                    let label = if phase == RecorderPhase::Playing {
                        "Stop preview"
                    } else {
                        "Play preview"
                    };
                    if button(ui, theme, label, ButtonVariant::Secondary).clicked() {
                        tool(actions, ChatToolAction::ToggleRecordingPreview);
                    }
                    if button(ui, theme, "Send voice message", ButtonVariant::Primary).clicked() {
                        tool(actions, ChatToolAction::SendRecording);
                    }
                }
                if button(ui, theme, "Discard", ButtonVariant::Ghost).clicked() {
                    open = false;
                }
            });
        },
    );
    open && !closed
}

fn render_attachment_view(
    ctx: &egui::Context,
    theme: &Theme,
    srv: &mut ServerTabState,
    actions: &mut Vec<UiAction>,
) {
    let Some(view) = &srv.attachment_view else {
        return;
    };
    let c = &theme.colors;
    let title = sanitize_display_text(&view.name);
    let screen = ctx.content_rect();
    let large = matches!(
        view.content,
        AttachmentContent::Image(_) | AttachmentContent::Text(_)
    );
    let size = if large {
        vec2(screen.width() * 0.8, screen.height() * 0.85)
    } else {
        vec2(520.0, 320.0)
    };
    let closed = modal_frame(ctx, theme, "attachment-view", &title, size, |ui| {
        let mut meta = if view.size_bytes > 0 {
            format_bytes(view.size_bytes)
        } else {
            "Size unknown".to_owned()
        };
        if view.encrypted {
            meta.push_str(" · encrypted");
        }
        ui.label(
            egui::RichText::new(meta)
                .size(theme.typography.sm)
                .color(c.text_faint),
        );
        ui.add_space(8.0);
        let body_h = (size.y - 190.0).max(80.0);
        match &view.content {
            AttachmentContent::Loading(progress) => {
                ui.label("Loading…");
                ui.add(
                    egui::ProgressBar::new(safe_unit_f32(progress.unwrap_or(0.0)))
                        .show_percentage(),
                );
            }
            AttachmentContent::Image(image) => {
                let handle = image.texture(ctx);
                ui.vertical_centered(|ui| {
                    ui.add(
                        egui::Image::new(&handle)
                            .max_size(vec2(ui.available_width(), body_h))
                            .alt_text(title.as_str()),
                    );
                });
            }
            AttachmentContent::Text(text) => {
                ScrollArea::both()
                    .id_salt("attachment-text")
                    .max_height(body_h)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(sanitize_multiline_text(text))
                                    .font(theme.typography.mono_font(12.5)),
                            )
                            .extend()
                            .selectable(true),
                        );
                    });
            }
            AttachmentContent::Unsupported => {
                ui.label("There is no preview for this file. Save it to open it.");
            }
            AttachmentContent::Failed(error) => error_line(ui, theme, error),
        }
        ui.add_space(10.0);
        attachment_buttons(ui, theme, view, actions);
    });
    let escape = ctx.input(|i| i.key_pressed(Key::Escape));
    if closed || escape {
        // The bridge clears the view, because it has to cancel the download first.
        tool(actions, ChatToolAction::CloseAttachment);
    }
}

fn attachment_buttons(
    ui: &mut Ui,
    theme: &Theme,
    view: &AttachmentView,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let loading = matches!(view.content, AttachmentContent::Loading(_));
    match &view.save {
        SaveState::Saved(path) => {
            ui.label(format!(
                "Saved to {}",
                sanitize_display_text(&path.display().to_string())
            ));
        }
        SaveState::ConfirmOpen(_) => {
            ui.label(
                egui::RichText::new(
                    "This type of file can run programs or change your computer. Open it only if you trust the sender.",
                )
                .color(c.warn),
            );
        }
        SaveState::Failed(error) => error_line(ui, theme, error),
        SaveState::Saving(progress) => {
            ui.label("Saving…");
            if let Some(progress) = progress {
                ui.add(egui::ProgressBar::new(safe_unit_f32(*progress)).show_percentage());
            }
        }
        SaveState::Idle => {}
    }
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        if loading || matches!(view.save, SaveState::Saving(_)) {
            if button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked() {
                tool(actions, ChatToolAction::CancelAttachment);
            }
            return;
        }
        if matches!(view.content, AttachmentContent::Failed(_))
            && button(ui, theme, "Retry", ButtonVariant::Primary).clicked()
        {
            actions.push(UiAction::OpenAttachment(view.id.clone()));
        }
        match &view.save {
            SaveState::ConfirmOpen(_) => {
                if button(ui, theme, "Open anyway", ButtonVariant::Danger).clicked() {
                    tool(actions, ChatToolAction::OpenSavedFile { confirmed: true });
                }
                if button(ui, theme, "Show in folder", ButtonVariant::Secondary).clicked() {
                    tool(actions, ChatToolAction::ShowSavedFile);
                }
            }
            SaveState::Saved(_) => {
                if button(ui, theme, "Open file", ButtonVariant::Primary).clicked() {
                    tool(actions, ChatToolAction::OpenSavedFile { confirmed: false });
                }
                if button(ui, theme, "Show in folder", ButtonVariant::Secondary).clicked() {
                    tool(actions, ChatToolAction::ShowSavedFile);
                }
            }
            _ => {
                if button(ui, theme, "Save as…", ButtonVariant::Primary).clicked() {
                    tool(actions, ChatToolAction::SaveAttachment(view.id.clone()));
                }
            }
        }
        if button(ui, theme, "Copy file name", ButtonVariant::Ghost).clicked() {
            actions.push(UiAction::CopyText(view.name.clone()));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_image_never_shows_the_texture_of_the_one_before() {
        let ctx = egui::Context::default();
        let key = Id::unique("test-image");
        let image = |shade| {
            std::sync::Arc::new(egui::ColorImage::filled(
                [4, 4],
                egui::Color32::from_gray(shade),
            ))
        };
        let mut before = None;
        // Each image is freed first, so that the next one may get its address.
        for shade in 0..50 {
            let image = image(shade);
            let id = texture(&ctx, key, &image).id();
            assert_eq!(texture(&ctx, key, &image).id(), id);
            assert_ne!(before.replace(id), Some(id));
        }
    }

    #[test]
    fn poll_form_accepts_only_what_the_server_accepts() {
        let form = |question: &str, options: &str| PollForm {
            question: question.to_owned(),
            options: options.to_owned(),
            ..Default::default()
        };
        assert_eq!(
            poll_options(&form("Lunch?", " Pizza \n\nSoup")).unwrap(),
            ["Pizza", "Soup"]
        );
        for bad in [
            form("", "a\nb"),
            form("q", "only one"),
            form("q", "same\nSame"),
            form("q", &format!("a\n{}", "x".repeat(81))),
            form("q", "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11"),
            form(&"q".repeat(301), "a\nb"),
        ] {
            assert!(poll_options(&bad).is_err());
        }
    }
}
