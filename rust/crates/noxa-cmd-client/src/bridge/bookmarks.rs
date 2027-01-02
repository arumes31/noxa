//! The saved servers (`bookmarkCurrent` and `manageBookmarks` in `menu.js`).

use noxa_client::{Bookmark, Settings, sort_bookmarks};
use noxa_ui::{BookmarkChange, DialogState, ToastTone};

use super::ClientUiBridge;
use super::connection::server_of_invite;

fn number_bookmarks(bookmarks: &mut [Bookmark]) {
    let mut in_folder = std::collections::HashMap::new();
    for b in bookmarks {
        let next = in_folder.entry(b.folder.clone()).or_insert(0);
        b.order = *next;
        *next += 1;
    }
}

impl ClientUiBridge {
    pub(super) fn action_toggle_bookmark(&mut self, addr: String, nickname: String) {
        // A pasted invite is saved as its server, without the secret token.
        let addr = server_of_invite(&addr);
        let addr_norm = addr.trim().to_ascii_lowercase();
        let nick_trim = nickname.trim().to_owned();
        match self.app.update_settings(|s| {
            let existing = s.bookmarks.iter().position(|b| {
                b.addr.trim().to_ascii_lowercase() == addr_norm && b.nickname.trim() == nick_trim
            });
            if let Some(pos) = existing {
                s.bookmarks.remove(pos);
            } else {
                sort_bookmarks(&mut s.bookmarks);
                s.bookmarks.insert(
                    0,
                    noxa_client::Bookmark {
                        name: addr.clone(),
                        addr: addr.clone(),
                        nickname: nick_trim.clone(),
                        ..Default::default()
                    },
                );
                number_bookmarks(&mut s.bookmarks);
            }
        }) {
            Ok(updated) => self.show_bookmarks(updated),
            Err(error) => self.push_toast("Bookmark not saved", &error, ToastTone::Error),
        }
    }

    pub(super) fn action_change_bookmark(&mut self, bookmark: &Bookmark, change: BookmarkChange) {
        let mut found = false;
        let result = self.app.update_settings(|s| {
            sort_bookmarks(&mut s.bookmarks);
            let Some(at) = s.bookmarks.iter().position(|b| b.is_entry(bookmark)) else {
                return;
            };
            found = true;
            let same_folder = |other: Option<&Bookmark>| {
                other.is_some_and(|b| b.folder == s.bookmarks[at].folder)
            };
            match change {
                BookmarkChange::Up if at > 0 && same_folder(s.bookmarks.get(at - 1)) => {
                    s.bookmarks.swap(at, at - 1);
                }
                BookmarkChange::Down if same_folder(s.bookmarks.get(at + 1)) => {
                    s.bookmarks.swap(at, at + 1);
                }
                BookmarkChange::Up | BookmarkChange::Down => {}
                BookmarkChange::Remove => {
                    s.bookmarks.remove(at);
                }
                BookmarkChange::Edit { name, folder } => {
                    let mut edited = s.bookmarks.remove(at);
                    if !name.trim().is_empty() {
                        edited.name = name.trim().to_owned();
                    }
                    let folder = folder.trim();
                    if edited.folder == folder {
                        s.bookmarks.insert(at, edited);
                    } else {
                        // Last in its new folder.
                        edited.folder = folder.to_owned();
                        s.bookmarks.push(edited);
                    }
                }
            }
            number_bookmarks(&mut s.bookmarks);
        });
        match result {
            Ok(updated) => self.show_bookmarks(updated),
            Err(error) => {
                self.push_toast("Bookmark not saved", &error, ToastTone::Error);
                return;
            }
        }
        if !found {
            self.push_toast(
                "Bookmark not saved",
                "It was changed elsewhere. Please try again.",
                ToastTone::Warn,
            );
        }
        if let DialogState::Bookmarks { edit } = &mut self.ui_state.dialog
            && edit.as_ref().is_some_and(|e| e.bookmark.is_entry(bookmark))
        {
            *edit = None;
        }
    }

    fn show_bookmarks(&mut self, updated: Settings) {
        self.ui_state.login.bookmarks = updated.bookmarks.clone();
        sort_bookmarks(&mut self.ui_state.login.bookmarks);
        self.ui_state.settings_draft.settings.bookmarks = updated.bookmarks.clone();
        if let Some(ref mut committed) = self.ui_state.settings_draft.committed_snapshot {
            committed.bookmarks = updated.bookmarks.clone();
        }
        *self
            .settings_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = updated;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use noxa_client::app::AppConfig;
    use noxa_ui::{BookmarkEdit, UiAction};

    use super::*;
    use crate::bridge::BridgeConfig;
    use crate::host::HeadlessWindowHost;

    fn bookmark(name: &str, folder: &str, order: i32) -> Bookmark {
        Bookmark {
            name: name.to_owned(),
            addr: format!("{name}.test"),
            nickname: "n".to_owned(),
            folder: folder.to_owned(),
            order,
            profile: "game".to_owned(),
            ..Default::default()
        }
    }

    fn names(bookmarks: &[Bookmark]) -> Vec<&str> {
        bookmarks.iter().map(|b| b.name.as_str()).collect()
    }

    #[test]
    fn bookmarks_are_renamed_moved_and_removed() {
        let dir = std::env::temp_dir().join(format!("noxa-bookmarks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
        cfg.app_config = AppConfig {
            settings: Settings {
                // As the old client saved them, in no order.
                bookmarks: vec![
                    bookmark("d", "Work", 0),
                    bookmark("b", "", 1),
                    bookmark("c", "", 2),
                    bookmark("a", "", 0),
                ],
                ..Default::default()
            },
            settings_path: Some(dir.join("settings.json")),
            config_dir: Some(dir.clone()),
            ..Default::default()
        };
        let mut bridge = ClientUiBridge::new(cfg);
        assert_eq!(
            names(&bridge.ui_state().login.bookmarks),
            ["a", "b", "c", "d"]
        );
        // The number of a row is a number in this order.
        bridge.dispatch_ui_action(UiAction::SelectBookmark(3));
        assert_eq!(bridge.ui_state().login.addr, "d.test");

        let mut change = |at: usize, change: BookmarkChange| {
            let shown = Box::new(bridge.ui_state().login.bookmarks[at].clone());
            bridge.ui_state_mut().dialog = DialogState::Bookmarks {
                edit: Some(BookmarkEdit {
                    bookmark: (*shown).clone(),
                    name: String::new(),
                    folder: String::new(),
                }),
            };
            bridge.dispatch_ui_action(UiAction::ChangeBookmark(shown, change));
            assert_eq!(
                bridge.ui_state().dialog,
                DialogState::Bookmarks { edit: None }
            );
            bridge.ui_state().login.bookmarks.clone()
        };
        let edit = |name: &str, folder: &str| BookmarkChange::Edit {
            name: name.to_owned(),
            folder: folder.to_owned(),
        };
        assert_eq!(names(&change(2, BookmarkChange::Up)), ["a", "c", "b", "d"]);
        assert_eq!(
            names(&change(0, BookmarkChange::Down)),
            ["c", "a", "b", "d"]
        );
        // Not out of the folder.
        assert_eq!(
            names(&change(2, BookmarkChange::Down)),
            ["c", "a", "b", "d"]
        );
        assert_eq!(names(&change(3, BookmarkChange::Up)), ["c", "a", "b", "d"]);

        let renamed = change(0, edit(" Home ", ""));
        assert_eq!(names(&renamed), ["Home", "a", "b", "d"]);
        assert_eq!(renamed[0].addr, "c.test");
        assert_eq!(renamed[0].profile, "game", "the rest stays as it was");
        assert_eq!(
            names(&change(0, edit(" ", " Work "))),
            ["a", "b", "d", "Home"]
        );
        let left = change(1, BookmarkChange::Remove);
        assert_eq!(names(&left), ["a", "d", "Home"]);
        assert_eq!(bridge.app().get_settings().bookmarks, left);

        // Somebody else changed it: nothing is saved.
        let gone = Box::new(bookmark("b", "", 0));
        bridge.dispatch_ui_action(UiAction::ChangeBookmark(gone, BookmarkChange::Remove));
        assert_eq!(bridge.app().get_settings().bookmarks, left);
        assert!(!bridge.ui_state().toasts.is_empty());
        bridge.dispatch_ui_action(UiAction::ToggleBookmark {
            addr: "z.test".to_owned(),
            nickname: String::new(),
        });
        let saved = bridge.app().get_settings().bookmarks;
        assert_eq!(names(&saved), ["z.test", "a", "d", "Home"]);
        assert_eq!((saved[0].order, saved[1].order), (0, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
