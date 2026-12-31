//! Layout and typing behaviour of the message composer.

use egui::{
    Event, ImeEvent, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, ViewportId, vec2,
};
use noxa_client::Settings;
use noxa_client::app::{ContactVerification, SavedMessageReference};
use noxa_client::e2ee::E2eeDiagnostics;
use noxa_ui::{
    BlockedPerson, CenterViewMode, ChannelTreeItem, ChatMessageItem, ChatToolAction, ComposerPanel,
    ComposerScope, DialogState, DmConversationItem, EmojiPanel, EncryptionDetails,
    EncryptionDialog, MemberEntry, NoxaUiShell, OlderMessages, PinnedMessages, ReplyPreview,
    ServerEmoji, ServerTabState, Theme, UiAction, UiState, UploadItem,
};

const TOOLS: [&str; 6] = [
    "Attach files",
    "Record voice message",
    "Discussions",
    "Create poll",
    "Open emoji picker",
    "Send",
];

struct Screen {
    ctx: egui::Context,
    shell: NoxaUiShell,
    state: UiState,
    size: (f32, f32),
    /// Extra zoom, as Windows display scaling applies it.
    scale: f32,
}

impl Screen {
    fn new(width: f32, height: f32, scale: f32) -> Self {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut state = UiState {
            show_login: false,
            ..UiState::default()
        };
        state.servers.push(ServerTabState {
            tab_id: "tab-1".to_owned(),
            connected: true,
            active_channel_id: 2,
            chat_max_bytes: 4096,
            channels: vec![
                ChannelTreeItem {
                    id: 2,
                    name: "general".to_owned(),
                    ..Default::default()
                },
                ChannelTreeItem {
                    id: 3,
                    name: "random".to_owned(),
                    ..Default::default()
                },
            ],
            dm_conversations: vec![
                DmConversationItem {
                    id: "dm-1".to_owned(),
                    title: "Bob".to_owned(),
                    ..Default::default()
                },
                DmConversationItem {
                    id: "group-1".to_owned(),
                    title: "Team".to_owned(),
                    is_group: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        let mut screen = Self {
            ctx,
            shell: NoxaUiShell::new(Theme::from_settings(&Settings::default())),
            state,
            size: (width, height),
            scale,
        };
        for _ in 0..4 {
            screen.frame(vec![]);
        }
        screen
    }

    fn srv(&mut self) -> &mut ServerTabState {
        &mut self.state.servers[0]
    }

    fn frame(&mut self, events: Vec<Event>) -> (egui::FullOutput, Vec<UiAction>) {
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                vec2(self.size.0 / self.scale, self.size.1 / self.scale),
            )),
            events,
            ..Default::default()
        };
        raw.viewports
            .entry(ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(self.scale);
        let mut actions = Vec::new();
        let mut out = self.ctx.run_ui(raw, |ui| {
            actions.extend(self.shell.render_ui(ui, &mut self.state, 0.016));
        });
        out.textures_delta.clear();
        (out, actions)
    }

    fn rect(&mut self, label: &str) -> Rect {
        // Panels take their height from the frame before.
        self.frame(vec![]);
        self.frame(vec![]);
        let (out, _) = self.frame(vec![]);
        let update = out.platform_output.accesskit_update.expect("accesskit");
        let bounds = update
            .nodes
            .iter()
            .filter(|(_, n)| n.label() == Some(label) || n.value() == Some(label))
            .find_map(|(_, n)| n.bounds())
            .unwrap_or_else(|| panic!("no control \"{label}\""));
        // AccessKit reports physical pixels.
        let point = |x: f64, y: f64| Pos2::new(x as f32 / self.scale, y as f32 / self.scale);
        Rect::from_min_max(point(bounds.x0, bounds.y0), point(bounds.x1, bounds.y1))
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) -> Vec<UiAction> {
        self.frame(vec![Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }])
        .1
    }

    fn typing(&mut self, text: &str) -> Vec<UiAction> {
        self.frame(vec![Event::Text(text.to_owned())]).1
    }

    fn click(&mut self, label: &str) -> Vec<UiAction> {
        let pos = self.rect(label).center();
        let mut all = Vec::new();
        for pressed in [true, false] {
            all.extend(
                self.frame(vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ])
                .1,
            );
        }
        all
    }
}

fn sent(actions: &[UiAction]) -> Vec<String> {
    actions
        .iter()
        .filter_map(|a| match a {
            UiAction::SendMessage { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn one_centred_line_that_is_never_cut_off() {
    for (width, height, scale) in [
        (1280.0, 800.0, 1.0),
        (960.0, 600.0, 1.0),
        (1280.0, 800.0, 1.5),
        (960.0, 600.0, 1.5),
    ] {
        let mut screen = Screen::new(width, height, scale);
        // Smaller than the minimum window, there is no room for the details pane.
        screen.srv().details_open = width / scale > 800.0;
        for scope in [ComposerScope::Channel, ComposerScope::Server] {
            screen.srv().composer_scope = scope;
            for text in ["", "a longer message that takes some room in the line"] {
                screen.srv().composer_text = text.to_owned();
                let field = screen.rect("Message composer");
                let right = width / scale;
                let at = format!("{width}x{height} at {scale}, {scope:?}, {text:?}");
                let mut previous = f32::MIN;
                let selector = screen.rect(scope.label());
                assert!(!selector.intersects(field.shrink(1.0)), "{at}");
                for tool in TOOLS {
                    let tool_rect = screen.rect(tool).shrink(1.0);
                    assert!(!selector.intersects(tool_rect), "{tool} covers it: {at}");
                    let rect = screen.rect(tool);
                    assert!(rect.right() <= right - 8.0, "{tool} is cut off: {at}");
                    assert!(rect.left() >= previous - 0.5, "{tool} overlaps: {at}");
                    previous = rect.right();
                    if field.bottom() > rect.top() + 1.0 {
                        assert!(
                            (rect.center().y - field.center().y).abs() < 1.5,
                            "{tool} is not on the text line: {at}"
                        );
                        assert!(field.right() <= screen.rect(TOOLS[0]).left() + 0.5, "{at}");
                    }
                }
                assert!(field.width() >= 60.0, "{at}: {field:?}");
            }
        }
    }
}

#[test]
fn attached_files_never_push_the_buttons_out_of_the_window() {
    for (width, height, scale) in [(960.0, 600.0, 1.0), (1280.0, 800.0, 1.5)] {
        let mut screen = Screen::new(width, height, scale);
        screen.srv().details_open = true;
        let conversation = screen.srv().visible_conversation();
        let upload = |id: &str, progress, error: Option<&str>| UploadItem {
            id: id.to_owned(),
            conversation: conversation.clone(),
            name: format!("{id} a rather long file name that does not fit.pdf"),
            progress,
            error: error.map(str::to_owned),
        };
        screen.srv().uploads = vec![
            upload("one", Some(0.4), None),
            upload(
                "two",
                None,
                Some("You do not have the right to use files here."),
            ),
        ];
        let right = width / scale - 8.0;
        for label in ["Send", "Cancel upload", "Retry upload", "Remove file"] {
            assert!(
                screen.rect(label).right() <= right,
                "{label} at {width} {scale}"
            );
        }
    }
}

#[test]
fn nothing_overlaps_with_a_long_text_and_files_in_a_low_window() {
    for (width, height, scale) in [(1280.0, 800.0, 1.5), (960.0, 600.0, 1.5)] {
        for direct in [false, true] {
            let mut screen = Screen::new(width, height, scale);
            let srv = screen.srv();
            if direct {
                srv.center_mode = CenterViewMode::DirectMessages;
                srv.active_dm_id = Some("dm-1".to_owned());
            }
            srv.messages = (1..30)
                .map(|id| ChatMessageItem {
                    id,
                    text: format!("Message {id}"),
                    ..Default::default()
                })
                .collect();
            srv.composer_text = "A long line that has to wrap in the field.\n".repeat(12);
            let conversation = srv.visible_conversation();
            srv.uploads = ["one", "two"]
                .map(|id| UploadItem {
                    id: id.to_owned(),
                    conversation: conversation.clone(),
                    name: format!("{id}.pdf"),
                    progress: Some(0.4),
                    error: None,
                })
                .into();
            for _ in 0..4 {
                screen.frame(vec![]);
            }
            let last = screen.rect("Message 29");
            let file = screen.rect("one.pdf");
            let field = screen.rect("Message composer");
            let send = screen.rect("Send");
            let place = format!("{width} {scale} direct {direct}: {last:?} {file:?} {field:?}");
            assert!(last.bottom() <= file.top(), "{place}");
            assert!(file.bottom() <= field.top(), "{place}");
            assert!(send.bottom() <= height / scale, "{place} {send:?}");
        }
    }
}

#[test]
fn box_grows_with_the_text_and_stops_at_a_third_of_the_window() {
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    let empty = screen.rect("Message composer");
    assert!((empty.height() - 36.0).abs() < 1.5, "{empty:?}");
    screen.srv().composer_text = "one\ntwo\nthree\nfour".to_owned();
    let four = screen.rect("Message composer");
    assert!(four.height() > empty.height() + 30.0);
    assert!(
        (four.bottom() - empty.bottom()).abs() < 1.5,
        "grows upwards"
    );
    screen.srv().composer_text = "line\n".repeat(200);
    let send = screen.rect("Send");
    let emoji = screen.rect("Open emoji picker");
    assert!(
        send.bottom() < 800.0 && send.top() > 800.0 * 0.5,
        "{send:?}"
    );
    assert!((send.center().y - emoji.center().y).abs() < 1.5);
}

#[test]
fn enter_sends_with_ctrl_and_alt_but_not_with_shift_or_while_composing() {
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    // The field has the focus after opening the chat and keeps it after sending.
    for modifiers in [Modifiers::NONE, Modifiers::CTRL, Modifiers::ALT] {
        screen.typing("hello");
        assert_eq!(screen.srv().composer_text, "hello");
        assert_eq!(sent(&screen.key(Key::Enter, modifiers)), ["hello"]);
        assert_eq!(screen.srv().composer_text, "");
        screen.frame(vec![]);
    }
    screen.typing("a");
    assert!(sent(&screen.key(Key::Enter, Modifiers::SHIFT)).is_empty());
    screen.typing("b");
    assert_eq!(screen.srv().composer_text, "a\nb");

    let ime = |text: &str| {
        Event::Ime(ImeEvent::Preedit {
            text: text.to_owned(),
            active_range_chars: None,
        })
    };
    screen.frame(vec![ime("に")]);
    assert!(sent(&screen.key(Key::Enter, Modifiers::NONE)).is_empty());
    screen.frame(vec![Event::Ime(ImeEvent::Commit("に".to_owned()))]);
    assert_eq!(sent(&screen.key(Key::Enter, Modifiers::NONE)), ["a\nbに"]);
}

#[test]
fn undo_paste_and_sent_history_work_per_conversation() {
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    for text in ["first", "second"] {
        screen.typing(text);
        screen.key(Key::Enter, Modifiers::NONE);
        screen.frame(vec![]);
    }
    screen.key(Key::ArrowUp, Modifiers::NONE);
    assert_eq!(screen.srv().composer_text, "second");
    screen.key(Key::ArrowUp, Modifiers::NONE);
    assert_eq!(screen.srv().composer_text, "first");
    screen.key(Key::ArrowDown, Modifiers::NONE);
    screen.key(Key::ArrowDown, Modifiers::NONE);
    assert_eq!(screen.srv().composer_text, "");

    screen.frame(vec![Event::Paste("pasted\ntext".to_owned())]);
    assert_eq!(screen.srv().composer_text, "pasted\ntext");
    screen.srv().active_channel_id = 3;
    screen.frame(vec![]);
    screen.frame(vec![]);
    assert_eq!(screen.srv().composer_text, "");
    // Undo here must not bring back what was written in the other channel.
    screen.key(Key::Z, Modifiers::COMMAND);
    assert_eq!(screen.srv().composer_text, "");
    screen.key(Key::ArrowUp, Modifiers::NONE);
    assert_eq!(screen.srv().composer_text, "");
}

#[test]
fn chosen_emoji_goes_to_the_caret() {
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    screen.typing("ab");
    screen.key(Key::ArrowLeft, Modifiers::NONE);
    screen.srv().composer_panel = ComposerPanel::Emoji(Default::default());
    screen.frame(vec![]);
    let actions = screen.click(":thumbsup:");
    assert!(actions.iter().any(|a| matches!(
        a,
        UiAction::ChatTool(ChatToolAction::EmojiUsed(e)) if e.starts_with('👍')
    )));
    screen.frame(vec![]);
    let text = screen.srv().composer_text.clone();
    assert!(
        text.starts_with('a') && text.ends_with('b') && text.contains('👍'),
        "{text}"
    );
    screen.typing("!");
    assert!(screen.srv().composer_text.ends_with("!b"));
}

#[test]
fn counter_uses_the_server_limit() {
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    screen.srv().composer_text = "äö".to_owned();
    screen.rect("2 characters · 4 / 4096 bytes");
}

#[test]
fn direct_and_group_chats_keep_the_line_inside_the_window() {
    for (width, scale) in [(1280.0, 1.0), (960.0, 1.0), (960.0, 1.5)] {
        let mut screen = Screen::new(width, 600.0, scale);
        for id in ["dm-1", "group-1"] {
            screen.srv().center_mode = CenterViewMode::DirectMessages;
            screen.srv().active_dm_id = Some(id.to_owned());
            for tool in ["Attach files", "Record voice message", "Send a GIF", "Send"] {
                let rect = screen.rect(tool);
                assert!(
                    rect.right() <= width / scale - 8.0,
                    "{tool} {id} {width} {scale}"
                );
            }
            screen.typing("hi");
            assert_eq!(sent(&screen.key(Key::Enter, Modifiers::NONE)), ["hi"]);
        }
    }
}

fn messages(ids: std::ops::Range<u64>) -> Vec<ChatMessageItem> {
    ids.map(|id| ChatMessageItem {
        id,
        author_uid: format!("u{}", id % 3),
        author_name: "Alice".to_owned(),
        sent_at_ms: id as i64 * 60_000,
        // Rows of very different height, most of them never measured yet.
        text: format!("No. {id}{}", " and more words".repeat(id as usize * 7 % 90)),
        ..Default::default()
    })
    .collect()
}

#[test]
fn older_messages_load_at_the_top_and_keep_the_place() {
    for direct in [false, true] {
        let mut screen = Screen::new(1280.0, 800.0, 1.0);
        if direct {
            screen.srv().center_mode = CenterViewMode::DirectMessages;
            screen.srv().active_dm_id = Some("group-1".to_owned());
        }
        let log = |screen: &mut Screen, ids, older| {
            let srv = screen.state.active_server_mut().unwrap();
            srv.messages = messages(ids);
            srv.older_messages = older;
        };
        log(&mut screen, 100..150, OlderMessages::More);
        let mut asked = Vec::new();
        for _ in 0..4 {
            asked.extend(screen.frame(vec![]).1);
        }
        assert!(!asked.contains(&UiAction::LoadOlderMessages), "at the end");
        let wheel = |y: f32| {
            vec![
                Event::PointerMoved(Pos2::new(640.0, 300.0)),
                Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, y),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: Modifiers::NONE,
                },
            ]
        };
        for _ in 0..200 {
            asked.extend(screen.frame(wheel(150.0)).1);
            if asked.contains(&UiAction::LoadOlderMessages) {
                break;
            }
        }
        assert!(asked.contains(&UiAction::LoadOlderMessages), "at the top");
        for _ in 0..60 {
            screen.frame(vec![]);
        }

        let seen = messages(100..101)[0].text.clone();
        let before = screen.rect(&seen);
        log(&mut screen, 50..150, OlderMessages::More);
        let after = screen.rect(&seen);
        assert!((after.top() - before.top()).abs() < 1.0, "{before} {after}");

        // Up through rows that were never measured: nothing jumps by itself.
        for _ in 0..10 {
            screen.frame(wheel(40.0));
        }
        log(&mut screen, 50..150, OlderMessages::None);
        for _ in 0..300 {
            screen.frame(wheel(150.0));
        }
        assert!(screen.rect("Beginning of the conversation").top() > 0.0);

        log(&mut screen, 50..150, OlderMessages::Failed);
        let retry = screen.click("Could not load older messages. Try again");
        assert!(retry.contains(&UiAction::LoadOlderMessages));
    }
}

#[test]
fn a_jump_shows_the_message_and_ends() {
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    screen.srv().messages = messages(0..150);
    for wanted in [20, 149, 3] {
        screen.srv().highlighted_msg_id = Some(messages(wanted..wanted + 1)[0].id);
        let text = messages(wanted..wanted + 1)[0].text.clone();
        let rect = screen.rect(&text);
        assert!(
            rect.top() > 60.0 && rect.bottom() < 780.0,
            "{wanted}: {rect}"
        );
        assert_eq!(screen.srv().highlighted_msg_id, None);
        // At the end the last rows may still settle by a few points.
        let moved = (screen.rect(&text).top() - rect.top()).abs();
        assert!(moved < 30.0, "{wanted} moved by {moved}");
    }
}

#[test]
fn saved_messages_are_filtered_moved_and_opened() {
    let saved = |id: i64, collection: &str| {
        let reference = SavedMessageReference {
            kind: "channel".to_owned(),
            channel_id: 2,
            message_id: id,
            collection: collection.to_owned(),
            ..Default::default()
        };
        (format!("general · Message {id}"), reference)
    };
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    screen.state.saved_messages = vec![saved(7, "work"), saved(8, "")];
    screen.state.dialog = DialogState::SavedMessages {
        collection: Some("work".to_owned()),
    };
    let opened = screen.click("general · Message 7");
    assert!(opened.contains(&UiAction::OpenSavedMessage(saved(7, "work").1)));
    let removed = screen.click("Remove");
    assert!(removed.contains(&UiAction::RemoveSavedMessage(saved(7, "work").1)));

    screen.state.saved_messages = vec![saved(8, "")];
    screen.click("Collection of this message");
    screen.typing(" later ");
    let moved = screen.click("Move");
    assert!(moved.contains(&UiAction::MoveSavedMessage(saved(8, "later").1)));
}

#[test]
fn the_encryption_dialog_shows_a_number_only_when_it_can_be_compared() {
    const NUMBER: &str = "12345 67890";
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    screen.srv().center_mode = CenterViewMode::DirectMessages;
    screen.srv().active_dm_id = Some("dm-1".to_owned());
    let opened = screen.click("Encryption diagnostics");
    assert!(opened.contains(&UiAction::OpenEncryptionDetails));

    let shows = |screen: &mut Screen, label: &str| {
        let (out, _) = screen.frame(vec![]);
        let nodes = out.platform_output.accesskit_update.unwrap().nodes;
        let mut texts = nodes.iter().filter_map(|(_, n)| n.label().or(n.value()));
        texts.any(|text| text.contains(label))
    };
    let mut open = |peer: &str, details| {
        screen.state.dialog = DialogState::Encryption(EncryptionDialog {
            request: 1,
            tab_id: "tab-1".to_owned(),
            peer_uid: peer.to_owned(),
            peer_name: "Bob".to_owned(),
            details,
        });
        screen.frame(vec![]);
        let number = shows(&mut screen, NUMBER);
        let button = shows(&mut screen, "Mark verified");
        (number, button)
    };
    let loaded = |verification| {
        let found = E2eeDiagnostics {
            safety_number: NUMBER.to_owned(),
            ..Default::default()
        };
        EncryptionDetails::Loaded(Box::new(found), verification)
    };
    assert_eq!(
        open("bob", loaded(ContactVerification::Verified)),
        (true, false)
    );
    assert_eq!(
        open("bob", loaded(ContactVerification::Changed)),
        (true, true)
    );
    assert_eq!(
        open("bob", loaded(ContactVerification::Outdated)),
        (true, true)
    );
    assert_eq!(
        open("bob", loaded(ContactVerification::Unavailable)),
        (false, false)
    );
    assert_eq!(
        open("", loaded(ContactVerification::Unavailable)),
        (false, false)
    );
    let failed = EncryptionDetails::Failed("no answer".to_owned());
    assert_eq!(open("bob", failed), (false, false));
    assert_eq!(
        open("bob", loaded(ContactVerification::Unverified)),
        (true, true)
    );
    let verified = screen.click("Mark verified");
    assert!(verified.contains(&UiAction::VerifySafetyNumber));
}

#[test]
fn a_new_direct_message_lists_people() {
    let person = |uid: &str, name: &str| BlockedPerson {
        unique_id: uid.to_owned(),
        name: name.to_owned(),
    };
    let member = |uid: &str, name: &str, is_self| MemberEntry {
        unique_id: uid.to_owned(),
        nickname: name.to_owned(),
        is_self,
        ..Default::default()
    };
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    screen.srv().members = vec![member("me", "Myself", true), member("eve", "Eve", false)];
    let open = |query: &str| DialogState::NewDirectMessage {
        query: query.to_owned(),
        contacts: vec![person("eve", "Eve again"), person("zoe", "Zoë")],
    };
    for (query, label, uid) in [
        ("", "Eve", "eve"),
        ("ZOË", "Zoë", "zoe"),
        (
            "account-1234",
            "Use account ID account-1234",
            "account-1234",
        ),
    ] {
        screen.state.dialog = open(query);
        let actions = screen.click(label);
        assert!(
            actions.contains(&UiAction::OpenMemberDm(uid.to_owned())),
            "{label}"
        );
        assert_eq!(screen.state.dialog, DialogState::None);
    }
}

#[test]
fn moderators_can_delete_messages_of_others_only_in_their_channels() {
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    screen.srv().messages = vec![ChatMessageItem {
        id: 7,
        author_name: "Eve".to_owned(),
        text: "Hello".to_owned(),
        ..Default::default()
    }];
    let mut offered = |moderated: i64, dm: Option<&str>| {
        screen.srv().moderated_channels = [moderated].into();
        if dm.is_some() {
            screen.srv().center_mode = CenterViewMode::DirectMessages;
        }
        screen.srv().active_dm_id = dm.map(str::to_owned);
        let pos = screen.rect("Hello").center();
        screen.frame(vec![Event::PointerMoved(pos)]);
        let (out, _) = screen.frame(vec![Event::PointerMoved(pos)]);
        let nodes = out.platform_output.accesskit_update.unwrap().nodes;
        let has = |label| nodes.iter().any(|(_, n)| n.label() == Some(label));
        assert!(!has("Edit message"));
        has("Delete message")
    };
    assert!(offered(2, None));
    assert!(!offered(3, None), "another channel");
    assert!(!offered(2, Some("dm-1")), "a private chat");
}

#[test]
fn a_server_emoji_is_deleted_only_after_a_question() {
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    screen.srv().server_emoji = vec![ServerEmoji {
        name: "fox".to_owned(),
        image: None,
    }];
    let panel = EmojiPanel {
        managing: true,
        ..Default::default()
    };
    screen.srv().composer_panel = ComposerPanel::Emoji(panel);
    let tools = |actions: Vec<UiAction>| -> Vec<ChatToolAction> {
        let tool = |action| match action {
            UiAction::ChatTool(tool) => Some(tool),
            _ => None,
        };
        actions.into_iter().filter_map(tool).collect()
    };
    assert!(tools(screen.click("Delete :fox:")).is_empty());
    let delete = ChatToolAction::DeleteServerEmoji("fox".to_owned());
    assert_eq!(tools(screen.click("Delete")), [delete]);

    let ComposerPanel::Emoji(panel) = &mut screen.srv().composer_panel else {
        panic!("the picker closed");
    };
    // The same name or one with capitals would be refused.
    panel.busy = false;
    panel.deleting = None;
    panel.renaming = Some(("fox".to_owned(), "Fox".to_owned()));
    assert!(tools(screen.click("Rename")).is_empty());
    if let ComposerPanel::Emoji(panel) = &mut screen.srv().composer_panel {
        panel.renaming = Some(("fox".to_owned(), "wolf".to_owned()));
    }
    let rename = ChatToolAction::RenameServerEmoji {
        name: "fox".to_owned(),
        new_name: "wolf".to_owned(),
    };
    assert_eq!(tools(screen.click("Rename")), [rename]);
}

#[test]
fn a_thread_shows_its_replies_while_the_first_message_is_missing() {
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    let mut reply = messages(100..101).remove(0);
    reply.author_name = "Replier".to_owned();
    reply.reply_to = Some(ReplyPreview {
        message_id: 7,
        ..Default::default()
    });
    screen.srv().messages = vec![reply];
    screen.srv().active_thread_msg_id = Some(7);
    screen.srv().older_messages = OlderMessages::Loading;
    screen.rect("Loading the first message…");
    screen.rect("1 reply");
    screen.srv().older_messages = OlderMessages::Failed;
    let retry = screen.click("Try again");
    assert!(retry.contains(&UiAction::OpenThread(7)), "{retry:?}");
    screen.srv().older_messages = OlderMessages::None;
    screen.rect("The first message is not available any more.");
}

#[test]
fn days_and_new_messages_are_marked_and_the_end_is_one_click_away() {
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    let message = |id: u64| ChatMessageItem {
        id,
        author_uid: format!("user-{id}"),
        author_name: "Eve".to_owned(),
        text: format!("Text {id}"),
        sent_at_ms: 1_700_000_000_000 + i64::try_from(id / 30).unwrap() * 86_400_000,
        ..Default::default()
    };
    let shows = |screen: &mut Screen, label: &str| {
        let (out, _) = screen.frame(vec![]);
        let nodes = out.platform_output.accesskit_update.unwrap().nodes;
        let mut texts = nodes.iter().filter_map(|(_, n)| n.label().or(n.value()));
        texts.any(|text| text == label)
    };
    let settle = |screen: &mut Screen| {
        for _ in 0..6 {
            screen.frame(vec![]);
        }
    };
    screen.srv().messages = (0..60).map(message).collect();
    settle(&mut screen);
    assert!(shows(&mut screen, "Text 59"));
    assert!(!shows(&mut screen, "Newest messages"));

    screen.srv().highlighted_msg_id = Some(30);
    settle(&mut screen);
    assert!(shows(&mut screen, "15 November 2023"));
    assert!(shows(&mut screen, "Newest messages"));
    screen.srv().messages.push(message(60));
    settle(&mut screen);
    assert!(!shows(&mut screen, "Text 60"));
    screen.click("1 new message");
    settle(&mut screen);
    assert!(shows(&mut screen, "Text 60"));
    assert!(shows(&mut screen, "New messages"));
    assert!(!shows(&mut screen, "1 new message"));
}

#[test]
fn pinned_messages_can_be_opened_and_taken_back() {
    let mut screen = Screen::new(1280.0, 800.0, 1.0);
    screen.click("More channel options");
    screen.frame(vec![]);
    let opened = screen.click("Pinned messages");
    assert!(opened.contains(&UiAction::OpenPinnedMessages));
    screen.state.dialog = DialogState::PinnedMessages(PinnedMessages {
        tab_id: "tab-1".to_owned(),
        channel_id: 2,
        pins: Some(Ok(vec![(7, "Eve: Rules".to_owned())])),
    });
    let unpinned = screen.click("Unpin");
    assert!(unpinned.contains(&UiAction::UnpinMessage(7)));
    let target = SavedMessageReference {
        kind: "channel".to_owned(),
        channel_id: 2,
        message_id: 7,
        ..Default::default()
    };
    let jumped = screen.click("Go to message");
    assert!(jumped.contains(&UiAction::OpenSavedMessage(target)));
}
