#![forbid(unsafe_code)]
//! Clicks every control of the chat view and follows files through the bridge.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use egui::accesskit::{Action, Role};
use egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect, vec2};
use noxa_client_win32::{FileDialogs, FileKind};
use noxa_cmd_client::bridge::{BridgeConfig, ClientUiBridge};
use noxa_cmd_client::host::{DesktopWindowHost, HeadlessWindowHost};
use noxa_ui::{
    AttachmentContent, AttachmentView, CenterViewMode, ChannelTreeItem, ChatToolAction,
    ComposerPanel, ComposerScope, ConversationKey, DialogState, DmConversationItem, Picture,
    PictureState, Pictures, PollItem, PollOptionItem, SaveState, ServerTabState, SettingsTab,
    ToastTone, UiAction, UiState,
};
use serde_json::json;

const TAB: &str = "tab-a";
const SIZE: (f32, f32) = (1280.0, 800.0);

/// Answers dialogs at once and notes what was asked.
#[derive(Default)]
struct FakeDialogs {
    files: Vec<PathBuf>,
    save_as: Option<PathBuf>,
    folder: Option<PathBuf>,
    calls: Mutex<Vec<String>>,
}

impl FakeDialogs {
    fn note(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

impl FileDialogs for FakeDialogs {
    fn pick_files(&self, _: &str, kind: FileKind) -> Result<Vec<PathBuf>, String> {
        self.note(format!("pick {kind:?}"));
        Ok(self.files.clone())
    }

    fn pick_folder(&self, _: &str) -> Result<Option<PathBuf>, String> {
        self.note("pick folder".to_owned());
        Ok(self.folder.clone())
    }

    fn save_file(&self, _: &str, name: &str) -> Result<Option<PathBuf>, String> {
        self.note(format!("save {name}"));
        Ok(self.save_as.clone())
    }

    fn open_file(&self, path: &Path) -> Result<(), String> {
        self.note(format!("open {}", path.display()));
        Ok(())
    }
}

struct App {
    ctx: egui::Context,
    bridge: ClientUiBridge,
    host: Arc<HeadlessWindowHost>,
    dialogs: Arc<FakeDialogs>,
    time: f64,
}

struct Control {
    label: String,
    rect: Rect,
}

impl App {
    fn new(dialogs: FakeDialogs) -> Self {
        let host = Arc::new(HeadlessWindowHost::default());
        let dialogs = Arc::new(dialogs);
        let mut config = BridgeConfig::with_host(Arc::clone(&host) as Arc<dyn DesktopWindowHost>);
        config.file_dialogs = Some(Arc::clone(&dialogs) as Arc<dyn FileDialogs>);
        let mut bridge = ClientUiBridge::new(config);
        bridge.drain_events();
        let ui = bridge.ui_state_mut();
        ui.show_login = false;
        ui.servers = vec![ServerTabState {
            tab_id: TAB.to_owned(),
            connected: true,
            active_channel_id: 2,
            channels: vec![ChannelTreeItem {
                id: 2,
                name: "general".to_owned(),
                ..Default::default()
            }],
            dm_conversations: vec![
                DmConversationItem {
                    id: "bob".to_owned(),
                    peer_uid: "bob".to_owned(),
                    title: "Bob".to_owned(),
                    ..Default::default()
                },
                DmConversationItem {
                    id: "b3f1c2d4-0000-4000-8000-000000000001".to_owned(),
                    title: "Team".to_owned(),
                    is_group: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }];
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        Self {
            ctx,
            bridge,
            host,
            dialogs,
            time: 0.0,
        }
    }

    fn srv(&mut self) -> &mut ServerTabState {
        &mut self.bridge.ui_state_mut().servers[0]
    }

    /// A message as the server sends it, so files pass the real parser.
    fn message(&mut self, id: u64, channel_id: i64, text: &str) {
        self.bridge.apply_app_event_for_tab(
            Some(TAB),
            "chat_message",
            &json!({"id": id, "channel_id": channel_id, "from": "Alice", "from_unique_id": "alice", "text": text}),
        );
    }

    fn frame(&mut self, events: Vec<Event>) -> egui::FullOutput {
        self.time += 0.02;
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(SIZE.0, SIZE.1))),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let mut actions = Vec::new();
        let mut out = self
            .ctx
            .run_ui(raw, |ui| actions = self.bridge.render_ui(ui, 0.02));
        out.textures_delta.clear();
        for action in actions {
            self.bridge.dispatch_rendered_ui_action(action);
        }
        out
    }

    fn settle(&mut self) {
        for _ in 0..4 {
            self.frame(vec![]);
        }
    }

    fn controls(&mut self) -> Vec<Control> {
        let out = self.frame(vec![]);
        let update = out.platform_output.accesskit_update.expect("accesskit");
        update
            .nodes
            .iter()
            .filter(|(_, n)| {
                !n.is_disabled()
                    && n.supports_action(Action::Click)
                    && !matches!(n.role(), Role::TextInput | Role::MultilineTextInput)
            })
            .filter_map(|(_, n)| {
                let b = n.bounds()?;
                let point = |x: f64, y: f64| Pos2::new(x as f32, y as f32);
                Some(Control {
                    label: n.label().or(n.value()).unwrap_or_default().to_owned(),
                    rect: Rect::from_min_max(point(b.x0, b.y0), point(b.x1, b.y1)),
                })
            })
            .collect()
    }

    fn click(&mut self, at: Pos2) {
        self.frame(vec![Event::PointerMoved(at)]);
        for pressed in [true, false] {
            self.frame(vec![Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            }]);
        }
    }

    /// Lets background work finish until `done`, or fails.
    async fn until(&mut self, what: &str, done: impl Fn(&mut Self) -> bool) {
        for _ in 0..500 {
            self.bridge.drain_events();
            if done(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out: {what}");
    }

    /// Everything a click can change except toasts.
    fn effects(&self) -> String {
        let state = self.bridge.ui_state();
        format!(
            "{:?}{:?}{:?}{:?}{:?}",
            state.servers,
            state.dialog,
            self.bridge.last_copied_text(),
            self.dialogs.calls.lock().unwrap(),
            self.bridge.app().get_settings(),
        )
    }
}

fn view(app: &mut App, name: &str) {
    let srv = app.srv();
    match name {
        "channel" | "files" | "stage" => srv.active_dm_id = None,
        "server" => srv.composer_scope = ComposerScope::Server,
        "direct" => srv.active_dm_id = Some("bob".to_owned()),
        "group" => srv.active_dm_id = Some("b3f1c2d4-0000-4000-8000-000000000001".to_owned()),
        other => panic!("{other}"),
    }
    srv.center_mode = match name {
        "files" => CenterViewMode::ChannelFiles,
        "stage" => CenterViewMode::Stage,
        "direct" | "group" => CenterViewMode::DirectMessages,
        _ => CenterViewMode::ChannelChat,
    };
}

/// The user saw buttons that only said "Emoji picker opened.": such a toast,
/// however its text is made, must never be all a control does.
#[tokio::test]
async fn no_chat_control_only_shows_a_message() {
    let mut app = App::new(FakeDialogs::default());
    let file = "[file:0123456789abcdef0123456789abcdef.vcx#c2VjcmV0#nx1;s=5#notes.txt]";
    let mut clicked = BTreeSet::new();
    let mut idle = Vec::new();
    for name in ["channel", "server", "direct", "group", "stage", "files"] {
        let mut state = app.bridge.ui_state().clone();
        state.toasts.clear();
        *app.bridge.ui_state_mut() = state;
        view(&mut app, name);
        app.settle();
        let id = ["channel", "server", "direct", "group", "stage", "files"]
            .iter()
            .position(|n| *n == name)
            .unwrap() as u64
            * 10;
        let messages = &mut app.srv().messages;
        messages.clear();
        for (offset, is_self) in [(1, false), (2, true)] {
            messages.push(noxa_ui::ChatMessageItem {
                id: 100 + id + offset,
                author_uid: format!("user-{offset}"),
                author_name: format!("User {offset}"),
                text: format!("message {offset}"),
                is_self,
                ..Default::default()
            });
        }
        messages[0].attachments = attachments(file);
        messages[0].poll = (name == "channel").then(|| PollItem {
            id: "101".to_owned(),
            question: "Lunch?".to_owned(),
            options: ["Soup", "Pizza"]
                .iter()
                .enumerate()
                .map(|(i, label)| PollOptionItem {
                    id: i.to_string(),
                    label: (*label).to_owned(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });
        app.settle();
        let baseline: UiState = app.bridge.ui_state().clone();

        // The message toolbar appears under the pointer, so look once without
        // it and once over each message.
        let mut hovers = vec![None];
        let out = app.frame(vec![]);
        let update = out.platform_output.accesskit_update.expect("accesskit");
        hovers.extend(update.nodes.iter().filter_map(|(_, n)| {
            let text = n.value().or(n.label())?;
            let b = n.bounds()?;
            text.starts_with("message ")
                .then(|| Some(Pos2::new(b.x0 as f32 + 2.0, (b.y0 + b.y1) as f32 / 2.0)))
        }));
        for hover in hovers {
            let look = |app: &mut App| {
                *app.bridge.ui_state_mut() = baseline.clone();
                let at = hover.unwrap_or(Pos2::new(1.0, 799.0));
                app.frame(vec![Event::PointerMoved(at)]);
                app.settle();
                let all = app.controls();
                all.into_iter()
                    // The center column: no sidebar, title bar or details panel.
                    .filter(|c| c.rect.center().y > 40.0 && c.rect.center().x > 250.0)
                    .filter(|c| c.rect.center().x < SIZE.0 - 10.0)
                    .collect::<Vec<_>>()
            };
            for label in look(&mut app).into_iter().map(|c| c.label) {
                if !clicked.insert((name, label.clone())) {
                    continue;
                }
                let mut controls = look(&mut app).into_iter();
                let Some(control) = controls.find(|c| c.label == label) else {
                    continue;
                };
                let before = app.effects();
                let toasts = app.bridge.ui_state().toasts.len();
                app.click(control.rect.center());
                for _ in 0..3 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    app.bridge.drain_events();
                }
                app.frame(vec![]);
                let changed = app.effects() != before;
                let toast = app
                    .bridge
                    .ui_state()
                    .toasts
                    .get(toasts..)
                    .and_then(|t| t.last());
                // A failed request, here always "not connected", is an answer.
                let info = toast.filter(|t| !matches!(t.tone, ToastTone::Error | ToastTone::Warn));
                if let (false, Some(toast)) = (changed, info) {
                    idle.push(format!(
                        "{name}: {} -> {}: {}",
                        control.label, toast.title, toast.body
                    ));
                }
            }
        }
    }
    assert!(idle.is_empty(), "only a message:\n{}", idle.join("\n"));
    for label in [
        "Attach files",
        "Record voice message",
        "Create poll",
        "Open emoji picker",
        "Discussions",
    ] {
        assert!(
            clicked.contains(&("channel", label.to_owned())),
            "{label} not clicked: {clicked:?}"
        );
    }
}

fn attachments(text: &str) -> Vec<noxa_ui::AttachmentItem> {
    let mut app = App::new(FakeDialogs::default());
    app.message(1, 2, text);
    app.srv().messages[0].attachments.clone()
}

#[tokio::test]
async fn chosen_files_stay_with_the_conversation_and_survive_a_failed_upload() {
    let dir = std::env::temp_dir().join(format!("noxa-chat-controls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("plan.txt");
    std::fs::write(&path, b"plan").unwrap();
    let mut app = App::new(FakeDialogs {
        files: vec![path],
        ..Default::default()
    });
    app.settle();
    app.bridge.dispatch_ui_action(UiAction::TriggerAttachFiles);
    // The user moves on while the dialog is open.
    view(&mut app, "direct");
    app.settle();
    let channel = ConversationKey::Channel(2);
    app.until("staged", |a| {
        a.srv()
            .drafts
            .get(&ConversationKey::Channel(2))
            .is_some_and(|d| !d.attachments.is_empty())
    })
    .await;
    assert!(app.srv().pending_attachments.is_empty());

    view(&mut app, "channel");
    app.settle();
    assert_eq!(app.srv().pending_attachments[0].name, "plan.txt");
    let send = app
        .controls()
        .into_iter()
        .find(|c| c.label == "Send")
        .unwrap();
    app.click(send.rect.center());
    assert!(app.srv().pending_attachments.is_empty());
    // Without a connection the file waits for another try.
    app.until("failed", |a| {
        a.srv().uploads.iter().any(|u| u.error.is_some())
    })
    .await;
    let upload = app.srv().uploads[0].clone();
    assert_eq!(
        (upload.name.as_str(), &upload.conversation),
        ("plan.txt", &channel)
    );
    app.bridge
        .dispatch_ui_action(UiAction::ChatTool(ChatToolAction::RetryUpload(
            upload.id.clone(),
        )));
    assert_eq!(app.srv().uploads[0].error, None);
    app.until("failed again", |a| a.srv().uploads[0].error.is_some())
        .await;
    app.bridge
        .dispatch_ui_action(UiAction::ChatTool(ChatToolAction::CancelUpload(upload.id)));
    assert!(app.srv().uploads.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_file_opens_and_dangerous_types_ask_first() {
    let mut app = App::new(FakeDialogs::default());
    app.message(
        1,
        2,
        "[file:0123456789abcdef0123456789abcdef.vcx#c2VjcmV0#nx1;s=5#notes.txt]",
    );
    let item = app.srv().messages[0].attachments[0].clone();
    assert_eq!(
        (item.file_name.as_str(), item.key.0.as_str()),
        ("notes.txt", "c2VjcmV0")
    );
    app.bridge
        .dispatch_ui_action(UiAction::OpenAttachment(item.id));
    let view = app.srv().attachment_view.as_ref().unwrap();
    assert_eq!(view.content, AttachmentContent::Loading(None));
    app.until("answer", |a| {
        let view = a.srv().attachment_view.as_ref().unwrap();
        matches!(view.content, AttachmentContent::Failed(_))
    })
    .await;

    let tool = |app: &mut App, action| app.bridge.dispatch_ui_action(UiAction::ChatTool(action));
    let saved = std::env::temp_dir().join("setup.exe");
    app.srv().attachment_view = Some(AttachmentView {
        save: SaveState::Saved(saved.clone()),
        ..Default::default()
    });
    tool(&mut app, ChatToolAction::OpenSavedFile { confirmed: false });
    let state = |app: &mut App| app.srv().attachment_view.as_ref().unwrap().save.clone();
    assert_eq!(state(&mut app), SaveState::ConfirmOpen(saved.clone()));
    assert!(app.dialogs.calls.lock().unwrap().is_empty());
    tool(&mut app, ChatToolAction::ShowSavedFile);
    assert_eq!(app.host.opened_folders(), [saved.parent().unwrap()]);
    tool(&mut app, ChatToolAction::OpenSavedFile { confirmed: true });
    let call = format!("open {}", saved.display());
    app.until("opened", |a| {
        *a.dialogs.calls.lock().unwrap() == [call.clone()]
    })
    .await;
}

#[tokio::test]
async fn a_picture_in_a_message_loads_when_it_is_drawn() {
    const FILE: &str = "[file:0123456789abcdef0123456789abcdef.vcx#c2VjcmV0#nx1;s=5#cat.png]";
    let mut app = App::new(FakeDialogs::default());
    app.message(1, 2, FILE);
    let id = app.srv().messages[0].attachments[0].id.clone();
    view(&mut app, "channel");
    assert_eq!(app.srv().pictures.show(&id), None);
    app.settle();
    // There is no connection. The place stays, and a click tells more.
    app.until("answer", |a| {
        a.srv().pictures.show(&id) == Some(&PictureState::Failed)
    })
    .await;
    let picture = |app: &mut App| {
        let mut all = app.controls().into_iter();
        all.find(|c| c.label == "Open picture cat.png").unwrap()
    };
    let place = picture(&mut app).rect;
    assert_eq!(place.height(), 220.0);
    app.click(place.center());
    assert_eq!(app.srv().attachment_view.as_ref().unwrap().name, "cat.png");

    // The same stored file with another key is not the picture that was loaded.
    let image = egui::ColorImage::filled([1, 1], egui::Color32::WHITE);
    let shown = Picture::new(vec![(image, Duration::ZERO)]);
    let here = app.srv().pictures.place.clone();
    app.srv().pictures.finish(&here, &id, shown);
    app.message(2, 2, &FILE.replace("c2VjcmV0", "b3RoZXI"));
    let other = app.srv().messages[1].attachments[0].id.clone();
    assert!(matches!(
        app.srv().pictures.show(&id),
        Some(PictureState::Ready(_))
    ));
    assert_eq!(app.srv().pictures.show(&other), None);
    app.bridge
        .dispatch_ui_action(UiAction::OpenAttachment(other.clone()));
    assert_eq!(app.srv().attachment_view.as_ref().unwrap().id, other);

    // What is not shown, such as messages of blocked people, never loads.
    app.srv().messages.clear();
    app.srv().pictures = Pictures::default();
    app.srv().pictures.place = here;
    assert!(app.srv().pictures.begin_load(&id));
    app.bridge
        .dispatch_ui_action(UiAction::LoadPicture(id.clone()));
    assert_eq!(app.srv().pictures.show(&id), Some(&PictureState::Failed));
}

#[tokio::test]
async fn closing_a_preview_leaves_the_download_to_cancel() {
    let mut app = App::new(FakeDialogs::default());
    let view = AttachmentView {
        id: "file".to_owned(),
        content: AttachmentContent::Loading(None),
        ..Default::default()
    };
    app.srv().attachment_view = Some(view.clone());
    app.settle();
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(SIZE.0, SIZE.1))),
        events: vec![Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        ..Default::default()
    };
    let mut actions = Vec::new();
    let _ = app
        .ctx
        .run_ui(raw, |ui| actions = app.bridge.render_ui(ui, 0.02));
    // The bridge finds the running download in the view, so it must still be there.
    let close = UiAction::ChatTool(ChatToolAction::CloseAttachment);
    assert!(actions.contains(&close), "{actions:?}");
    assert_eq!(app.srv().attachment_view, Some(view));
    app.bridge.dispatch_ui_action(close);
    assert_eq!(app.srv().attachment_view, None);
}

#[tokio::test]
async fn composer_buttons_open_their_tools() {
    let mut app = App::new(FakeDialogs::default());
    app.settle();
    type IsOpen = fn(&ComposerPanel) -> bool;
    let tools: [(&str, IsOpen); 4] = [
        ("Open emoji picker", |p| {
            matches!(p, ComposerPanel::Emoji(_))
        }),
        ("Create poll", |p| matches!(p, ComposerPanel::Poll(_))),
        ("Record voice message", |p| {
            matches!(p, ComposerPanel::Voice(_))
        }),
        ("Discussions", |p| {
            matches!(p, ComposerPanel::Discussions(_))
        }),
    ];
    for (label, open) in tools {
        app.srv().composer_panel = ComposerPanel::None;
        app.settle();
        let button = app
            .controls()
            .into_iter()
            .find(|c| c.label == label)
            .unwrap();
        app.click(button.rect.center());
        assert!(open(&app.srv().composer_panel), "{label}");
    }
    assert_eq!(app.bridge.ui_state().dialog, DialogState::None);
}

#[tokio::test]
async fn files_go_to_the_chosen_download_folder_without_asking() {
    let dir = std::env::temp_dir().join(format!("noxa-downloads-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut app = App::new(FakeDialogs {
        folder: Some(dir.clone()),
        ..Default::default()
    });
    app.bridge
        .dispatch_ui_action(UiAction::OpenSettings(SettingsTab::AccountIdentity));
    // The answer for settings that were closed is not for the next ones.
    app.bridge.dispatch_ui_action(UiAction::PickDownloadFolder);
    app.bridge.dispatch_ui_action(UiAction::CloseDialog);
    app.bridge
        .dispatch_ui_action(UiAction::OpenSettings(SettingsTab::AccountIdentity));
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        app.bridge.drain_events();
    }
    assert_eq!(app.dialogs.calls.lock().unwrap().len(), 1);
    let draft = &app.bridge.ui_state().settings_draft;
    assert!(draft.settings.download_folder.is_empty() && !draft.dirty);

    app.bridge.dispatch_ui_action(UiAction::PickDownloadFolder);
    app.until("folder", |a| a.bridge.ui_state().settings_draft.dirty)
        .await;
    let draft = app.bridge.ui_state().settings_draft.settings.clone();
    app.bridge
        .dispatch_ui_action(UiAction::SaveSettings(Box::new(draft)));
    let saved = app.bridge.app().get_settings().download_folder;
    assert_eq!(
        Path::new(&saved).canonicalize().unwrap(),
        dir.canonicalize().unwrap()
    );

    app.message(
        1,
        2,
        "[file:0123456789abcdef0123456789abcdef.vcx#c2VjcmV0#nx1;s=5#notes.txt]",
    );
    let id = app.srv().messages[0].attachments[0].id.clone();
    let save = UiAction::ChatTool(ChatToolAction::SaveAttachment(id));
    app.dialogs.calls.lock().unwrap().clear();
    app.bridge.dispatch_ui_action(save.clone());
    // It goes straight to the download, which fails: there is no server.
    app.until("download", |a| {
        let view = a.srv().attachment_view.as_ref().unwrap();
        matches!(view.save, SaveState::Failed(_))
    })
    .await;
    assert!(app.dialogs.calls.lock().unwrap().is_empty());

    // A file with that name is never overwritten.
    std::fs::write(dir.join("notes.txt"), "mine").unwrap();
    app.bridge.dispatch_ui_action(save);
    app.until("dialog", |a| {
        *a.dialogs.calls.lock().unwrap() == ["save notes.txt"]
    })
    .await;
    let _ = std::fs::remove_dir_all(dir);
}
