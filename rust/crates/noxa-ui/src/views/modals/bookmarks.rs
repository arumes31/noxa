//! The saved servers: names, folders and order (`manageBookmarks` in `menu.js`).

use egui::{ScrollArea, vec2};

use crate::model::{
    BookmarkChange, BookmarkEdit, DialogState, UiAction, UiState, sanitize_display_text,
};
use crate::theme::Theme;
use crate::views::login::bookmark_label;
use crate::widgets::{ButtonVariant, button, button_enabled, modal_frame, text_input};

pub(super) fn render_bookmarks_modal(
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut UiState,
    mut edit: Option<BookmarkEdit>,
    actions: &mut Vec<UiAction>,
) {
    let c = &theme.colors;
    let hint = |text: &str| {
        egui::RichText::new(text)
            .size(theme.typography.sm)
            .color(c.text_dim)
    };
    let closed = modal_frame(
        ctx,
        theme,
        "bookmarks-modal",
        "Bookmarks",
        vec2(560.0, 480.0),
        |ui| {
            let bookmarks = &state.login.bookmarks;
            if bookmarks.is_empty() {
                ui.label(hint(
                    "No bookmarks yet. The star next to a recent server saves it.",
                ));
                return;
            }
            let has_folders = bookmarks.iter().any(|b| !b.folder.is_empty());
            ScrollArea::vertical()
                .id_salt("bookmarks-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (at, bookmark) in bookmarks.iter().enumerate() {
                        let above = at.checked_sub(1).map(|i| &bookmarks[i]);
                        let below = bookmarks.get(at + 1);
                        let first = above.is_none_or(|b| b.folder != bookmark.folder);
                        let last = below.is_none_or(|b| b.folder != bookmark.folder);
                        if first && has_folders {
                            ui.add_space(6.0);
                            ui.label(if bookmark.folder.is_empty() {
                                hint("No folder")
                            } else {
                                hint(&sanitize_display_text(&bookmark.folder))
                            });
                        }
                        ui.push_id(at, |ui| {
                            let mut change = |change| {
                                let bookmark = Box::new(bookmark.clone());
                                actions.push(UiAction::ChangeBookmark(bookmark, change));
                            };
                            if let Some(open) =
                                edit.as_mut().filter(|e| e.bookmark.is_entry(bookmark))
                            {
                                text_input(
                                    ui,
                                    theme,
                                    "name",
                                    &mut open.name,
                                    "Name",
                                    false,
                                    "Bookmark name",
                                );
                                text_input(
                                    ui,
                                    theme,
                                    "folder",
                                    &mut open.folder,
                                    "Folder, for example Work",
                                    false,
                                    "Bookmark folder",
                                );
                                let cancelled = ui.horizontal(|ui| {
                                    let named = !open.name.trim().is_empty();
                                    if button_enabled(
                                        ui,
                                        theme,
                                        "Save",
                                        ButtonVariant::Primary,
                                        named,
                                    )
                                    .clicked()
                                    {
                                        change(BookmarkChange::Edit {
                                            name: open.name.clone(),
                                            folder: open.folder.clone(),
                                        });
                                    }
                                    button(ui, theme, "Cancel", ButtonVariant::Secondary).clicked()
                                });
                                if cancelled.inner {
                                    edit = None;
                                }
                                return;
                            }
                            ui.label(egui::RichText::new(bookmark_label(bookmark)).strong());
                            ui.horizontal(|ui| {
                                for (label, enabled, to) in [
                                    ("Up", !first, BookmarkChange::Up),
                                    ("Down", !last, BookmarkChange::Down),
                                ] {
                                    let variant = ButtonVariant::Secondary;
                                    if button_enabled(ui, theme, label, variant, enabled).clicked()
                                    {
                                        change(to);
                                    }
                                }
                                if button(ui, theme, "Edit", ButtonVariant::Secondary).clicked() {
                                    edit = Some(BookmarkEdit {
                                        bookmark: bookmark.clone(),
                                        name: bookmark.name.clone(),
                                        folder: bookmark.folder.clone(),
                                    });
                                }
                                if button(ui, theme, "Delete", ButtonVariant::Secondary).clicked() {
                                    change(BookmarkChange::Remove);
                                }
                                ui.label(hint(&sanitize_display_text(&bookmark.addr)));
                            });
                        });
                        ui.add_space(6.0);
                    }
                });
        },
    );
    if closed {
        state.dialog = DialogState::None;
        actions.push(UiAction::CloseDialog);
    } else if matches!(state.dialog, DialogState::Bookmarks { .. }) {
        state.dialog = DialogState::Bookmarks { edit };
    }
}
