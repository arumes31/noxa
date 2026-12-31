//! Two clients and a real server; started by `scripts/live-client-test.sh`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use noxa_authorization::{
    Capability, ChannelChangeKind, OverrideEffect, RoleChange, RoleChangeKind, RoleOverride,
};
use noxa_client::app::ContactVerification;
use noxa_client::identity::IdentityManager;
use noxa_client_win32::{FileDialogs, FileKind};
use noxa_netproto::{ConversationRequest, RoleChannelAccess, RoleChannelChange, RoleChannelQuery};
use noxa_ui::{
    AttachmentContent, ChatToolAction, ComposerPanel, ComposerScope, ConversationKey,
    EncryptionDetails, PollForm, SaveState, ServerTabState,
};

use super::*;
use crate::host::HeadlessWindowHost;

const WAIT: Duration = Duration::from_secs(120);

/// Saves every file under the path set last.
#[derive(Default)]
struct SaveDialog(Mutex<PathBuf>);

impl FileDialogs for SaveDialog {
    fn pick_files(&self, _: &str, _: FileKind) -> Result<Vec<PathBuf>, String> {
        Ok(Vec::new())
    }

    fn pick_folder(&self, _: &str) -> Result<Option<PathBuf>, String> {
        Ok(None)
    }

    fn save_file(&self, _: &str, _: &str) -> Result<Option<PathBuf>, String> {
        Ok(Some(self.0.lock().unwrap().clone()))
    }

    fn open_file(&self, _: &Path) -> Result<(), String> {
        Ok(())
    }
}

struct Client {
    bridge: ClientUiBridge,
    dialog: Arc<SaveDialog>,
    tab: String,
}

impl Client {
    async fn login(dir: PathBuf, addr: &str, nickname: &str, password: &str) -> Self {
        std::fs::create_dir_all(&dir).unwrap();
        let identities = IdentityManager::new(&dir, "default", "off", None);
        let hooks = HostE2eeHooks::new(&dir, identities.deletion_fence());
        let dialog = Arc::new(SaveDialog::default());
        let mut config =
            BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default())).with_e2ee_hooks(hooks);
        config.app_config = AppConfig {
            settings: Settings::default(),
            settings_path: Some(dir.join("settings.json")),
            known_servers: Some(Arc::new(KnownServers::load_at(dir.join("known.json")))),
            identity_manager: Some(identities),
            quic_dialer: Some(Arc::new(crate::QuinnQuicDialer::new())),
            config_dir: Some(dir),
            ..AppConfig::default()
        };
        config.file_dialogs = Some(Arc::clone(&dialog) as Arc<dyn FileDialogs>);
        let mut bridge = ClientUiBridge::new(config);
        bridge.dispatch_ui_action(UiAction::ConnectSubmit {
            addr: addr.to_owned(),
            nickname: nickname.to_owned(),
            display_name: nickname.to_owned(),
            password: password.to_owned(),
            server_password: String::new(),
            remember_password: false,
            guest_mode: false,
        });
        let mut client = Self {
            bridge,
            dialog,
            tab: String::new(),
        };
        client.tab = client
            .until("the login", |b| {
                let srv = b.ui_state.active_server()?;
                srv.connected.then(|| srv.tab_id.clone())
            })
            .await;
        client
    }

    async fn until<T>(&mut self, what: &str, done: impl Fn(&ClientUiBridge) -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            self.bridge.drain_events();
            if let Some(found) = done(&self.bridge) {
                return found;
            }
            if start.elapsed() > WAIT {
                let ui = &self.bridge.ui_state;
                let srv = ui.active_server();
                panic!(
                    "no answer: {what}\nlogin: {:?}\ntoasts: {:?}\nsend error: {:?}\nuploads: {:?}\nfailed: {:?}\npolls: {:?}",
                    ui.login.error,
                    ui.toasts,
                    srv.and_then(|s| s.send_error.as_ref()),
                    srv.map(|s| &s.uploads),
                    srv.map(|s| &s.failed_sends),
                    self.bridge
                        .scoped_messages
                        .values()
                        .flatten()
                        .filter_map(|m| m.poll.as_ref())
                        .collect::<Vec<_>>(),
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn message(
        &mut self,
        what: &str,
        wanted: impl Fn(&ChatMessageItem) -> bool,
    ) -> ChatMessageItem {
        self.until(what, |b| {
            let mut all = b.scoped_messages.values().flatten();
            all.find(|m| wanted(m)).cloned()
        })
        .await
    }

    async fn uploads_end(&mut self) {
        self.until("the end of the uploads", |b| {
            b.ui_state.active_server()?.uploads.is_empty().then_some(())
        })
        .await;
    }

    fn srv(&mut self) -> &mut ServerTabState {
        self.bridge.ui_state.active_server_mut().unwrap()
    }

    /// What the composer does on Enter.
    fn submit(&mut self, text: &str) {
        let srv = self.srv();
        srv.outgoing_attachments = std::mem::take(&mut srv.pending_attachments);
        let (channel_id, dm_id, scope) = match srv.visible_conversation() {
            ConversationKey::Channel(id) => (id, None, ComposerScope::Channel),
            ConversationKey::Direct(id) => (0, Some(id), ComposerScope::Direct),
            other => panic!("{other:?}"),
        };
        self.bridge.dispatch_ui_action(UiAction::SendMessage {
            channel_id,
            dm_id,
            scope,
            text: text.to_owned(),
            reply_to_id: None,
        });
    }

    fn draw(&mut self) {
        let ctx = egui::Context::default();
        for _ in 0..3 {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| drop(self.bridge.render_ui(ui, 0.02)));
            output.textures_delta.clear();
        }
    }

    fn tool(&mut self, action: ChatToolAction) {
        self.bridge.dispatch_ui_action(UiAction::ChatTool(action));
    }

    /// Opens a received file, saves it, and returns what is on the disk.
    async fn save(&mut self, id: &str, path: PathBuf) -> Vec<u8> {
        *self.dialog.0.lock().unwrap() = path.clone();
        self.tool(ChatToolAction::SaveAttachment(id.to_owned()));
        self.until("the saved file", |b| {
            match &b.ui_state.active_server()?.attachment_view.as_ref()?.save {
                SaveState::Saved(_) => Some(()),
                SaveState::Failed(error) => panic!("saving failed: {error}"),
                _ => None,
            }
        })
        .await;
        self.tool(ChatToolAction::CloseAttachment);
        std::fs::read(path).unwrap()
    }
}

/// Files, a picture, a voice message and emoji from one client to the other.
async fn exchange(from: &mut Client, to: &mut Client, dir: &Path, place: &str) {
    let text_file = format!("Grüße from {place}\n").repeat(9000).into_bytes();
    let picture = chat_tools::encode_png(&egui::ColorImage::filled(
        [64, 48],
        egui::Color32::from_rgb(12, 200, 90),
    ))
    .unwrap();
    let voice: Vec<u8> = (0..40_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let (text_name, picture_name) = (format!("{place} notes.txt"), format!("{place}.png"));
    std::fs::write(dir.join(&text_name), &text_file).unwrap();
    std::fs::write(dir.join(&picture_name), &picture).unwrap();

    from.tool(ChatToolAction::StageFiles(vec![
        dir.join(&text_name),
        dir.join(&picture_name),
    ]));
    from.until("the staged files", |b| {
        (b.ui_state.active_server()?.pending_attachments.len() == 2).then_some(())
    })
    .await;
    let words = format!("emoji 😀👍🏽 in {place}");
    from.submit(&words);
    // The text follows the files, so the sender has to go on running.
    from.uploads_end().await;
    to.message("text with emoji", |m| m.text == words).await;

    from.bridge.set_recording(&voice);
    from.tool(ChatToolAction::SendRecording);
    from.uploads_end().await;

    for (name, bytes) in [(&text_name, &text_file), (&picture_name, &picture)] {
        let message = to
            .message(name, |m| {
                m.attachments.iter().any(|a| a.file_name == **name)
            })
            .await;
        let id = message.attachments[0].id.clone();
        to.bridge
            .dispatch_ui_action(UiAction::OpenAttachment(id.clone()));
        let shown = to
            .until("the preview", |b| {
                match &b
                    .ui_state
                    .active_server()?
                    .attachment_view
                    .as_ref()?
                    .content
                {
                    AttachmentContent::Loading(_) => None,
                    AttachmentContent::Image(image) => Some(format!("{:?}", image.resolution())),
                    AttachmentContent::Text(text) => Some(text.lines().next()?.to_owned()),
                    AttachmentContent::Failed(error) => panic!("{name}: {error}"),
                    _ => panic!("{name}: no preview"),
                }
            })
            .await;
        let wanted = if name.ends_with("png") {
            "[64, 48]".to_owned()
        } else {
            format!("Grüße from {place}")
        };
        assert_eq!(shown, wanted);
        let saved = to.save(&id, dir.join(format!("got {name}"))).await;
        assert!(saved == **bytes, "{name} changed on its way");
    }
    let message = to
        .message("the voice message", |m| {
            m.attachments
                .iter()
                .any(|a| a.is_voice_note && a.duration_secs == Some(1.5))
        })
        .await;
    let id = message.attachments[0].id.clone();
    let saved = to.save(&id, dir.join(format!("got {place}.ogg"))).await;
    assert!(saved == voice, "the voice message changed on its way");
    println!("live: files, picture, voice message and emoji arrived in the {place}");
}

async fn edit_and_delete(from: &mut Client, to: &mut Client, place: &str) {
    from.submit("first words");
    let id = from
        .message("own message", |m| m.text == "first words")
        .await
        .id;
    let theirs = to
        .message("message to edit", |m| m.text == "first words")
        .await
        .id;
    from.bridge.dispatch_ui_action(UiAction::EditMessage {
        message_id: id,
        new_text: "other words".to_owned(),
    });
    to.message("the edit", |m| {
        m.id == theirs && m.text == "other words" && m.edited
    })
    .await;
    from.bridge.dispatch_ui_action(UiAction::DeleteMessage(id));
    let DialogState::Confirm(question) = from.bridge.ui_state.dialog.clone() else {
        panic!("deleting must ask first");
    };
    from.bridge
        .dispatch_ui_action(UiAction::ConfirmDialogResult {
            id: question.id,
            confirmed: true,
        });
    for client in [from, to] {
        client
            .until("the deletion", |b| {
                let mut all = b.scoped_messages.values().flatten();
                all.all(|m| m.text != "other words").then_some(())
            })
            .await;
    }
    println!("live: edit and delete work in the {place}");
}

/// Saves a received message, forgets what is in memory, and jumps back to it.
async fn save_and_jump(client: &mut Client, words: &str, place: &str) {
    let id = client
        .message("a message to save", |m| m.text == words)
        .await
        .id;
    client.bridge.refresh_active_server_messages();
    let is_saved = |client: &mut Client| {
        client.bridge.refresh_active_server_messages();
        client.srv().messages.iter().any(|m| m.id == id && m.saved)
    };
    client
        .bridge
        .dispatch_ui_action(UiAction::ToggleSaveMessage(id));
    let tab = client.tab.clone();
    client.bridge.saved.forget_refs(&tab);
    assert!(is_saved(client), "the {place} message was not kept");

    client
        .bridge
        .dispatch_ui_action(UiAction::OpenSavedMessages);
    let saved = client.bridge.ui_state.saved_messages[0].1.clone();
    client
        .bridge
        .dispatch_ui_action(UiAction::OpenSavedMessage(saved.clone()));
    assert_eq!(client.srv().highlighted_msg_id.take(), Some(id), "{place}");
    client
        .bridge
        .dispatch_ui_action(UiAction::RemoveSavedMessage(saved));
    assert!(!is_saved(client));
    println!("live: a message in the {place} was saved, found again and removed");
}

/// Both windows show the same safety number, and comparing it is remembered.
async fn compare_safety_numbers(owner: &mut Client, peer: &mut Client) {
    async fn shown(client: &mut Client) -> (String, ContactVerification) {
        client
            .bridge
            .dispatch_ui_action(UiAction::OpenEncryptionDetails);
        client
            .until("the encryption details", |b| match &b.ui_state.dialog {
                DialogState::Encryption(dialog) => match &dialog.details {
                    EncryptionDetails::Loaded(found, state) => {
                        assert!(found.active, "{}", found.unavailable);
                        assert!(b.ui_state.safety_qr.is_some());
                        Some((found.safety_number.clone(), *state))
                    }
                    EncryptionDetails::Failed(error) => panic!("{error}"),
                    EncryptionDetails::Loading => None,
                },
                _ => None,
            })
            .await
    }
    let (number, state) = shown(owner).await;
    assert_eq!(
        (state, number.is_empty()),
        (ContactVerification::Unverified, false)
    );
    assert_eq!(shown(peer).await.0, number);
    peer.bridge.dispatch_ui_action(UiAction::CloseDialog);
    owner.draw();
    owner
        .bridge
        .dispatch_ui_action(UiAction::VerifySafetyNumber);
    owner
        .until("the end of the comparison", |b| {
            (b.ui_state.dialog == DialogState::None).then_some(())
        })
        .await;
    assert_eq!(shown(owner).await, (number, ContactVerification::Verified));
    owner.bridge.dispatch_ui_action(UiAction::CloseDialog);
    println!("live: both sides see the same safety number");
}

async fn poll(from: &mut Client, to: &mut Client) {
    from.srv().composer_panel = ComposerPanel::Poll(PollForm {
        question: "Tea?".to_owned(),
        options: "yes\nno".to_owned(),
        ..Default::default()
    });
    from.tool(ChatToolAction::CreatePoll);
    let is_poll = |m: &ChatMessageItem| m.poll.as_ref().is_some_and(|p| p.version > 0);
    let poll = to.message("the poll", is_poll).await.poll.unwrap();
    to.bridge.dispatch_ui_action(UiAction::VotePoll {
        poll_id: poll.id.clone(),
        option_id: "1".to_owned(),
    });
    from.message("the vote", |m| {
        m.poll
            .as_ref()
            .is_some_and(|p| p.total_votes == 1 && p.options[1].votes == 1)
    })
    .await;
    from.message("the own poll", is_poll).await;
    from.bridge
        .dispatch_ui_action(UiAction::ClosePoll(poll.id.parse().unwrap()));
    for client in [from, to] {
        client
            .message("the closed poll", |m| {
                m.poll.as_ref().is_some_and(|p| p.closed)
            })
            .await;
    }
    println!("live: a poll was created, answered and closed");
}

/// Texts that are hard to lay out arrive unchanged, and both windows can draw them.
async fn odd_texts(from: &mut Client, to: &mut Client) {
    let texts = [
        "https://example.org/straße?q=ü#ß (https://пример.рф/путь).".to_owned(),
        "http://é.example".to_owned(),
        "Donaudampfschifffahrt".repeat(60),
        "שלום עולם, مرحبا بالعالم, mixed עברית and English 123".to_owned(),
        "👩‍👩‍👧‍👦🏳️‍🌈👍🏽🇩🇪".repeat(40),
        "e\u{301}\u{323}\u{302}".repeat(200),
        "# 1. * _x_ `code` **bold** ~~gone~~ 0123456789 #*©™".to_owned(),
        "<b>no</b><script>alert(1)</script> &amp; [a](javascript:b)".to_owned(),
    ];
    from.submit("");
    from.submit(" \n\t ");
    for text in &texts {
        from.submit(text);
        to.message(text, |m| m.text == *text).await;
        for client in [&mut *from, &mut *to] {
            client.draw();
        }
    }
    let mut all = to.bridge.scoped_messages.values().flatten();
    assert!(
        all.all(|m| !m.text.trim().is_empty() || !m.attachments.is_empty() || m.poll.is_some()),
        "an empty message arrived"
    );
    println!("live: {} odd texts arrived and were drawn", texts.len());
}

/// Lets everyone read, write and exchange files; new servers allow nothing.
async fn open_channel(owner: &Client) -> i64 {
    let (app, tab) = (&owner.bridge.app, owner.tab.as_str());
    let allowed = [
        Capability::VIEW_CHANNEL,
        Capability::READ_HISTORY,
        Capability::SEND_MESSAGES,
        Capability::UPLOAD_FILES,
        Capability::DOWNLOAD_FILES,
    ];
    let policy = app.role_state_for_tab(tab, 0).await.unwrap().policy;
    let mut everyone = policy
        .roles
        .iter()
        .find(|r| r.id == policy.everyone_id)
        .unwrap()
        .clone();
    everyone.permissions = allowed.to_vec();
    app.role_change_for_tab(
        tab,
        &RoleChange {
            kind: RoleChangeKind::ROLE_UPDATE,
            expected_revision: policy.revision,
            role_id: everyone.id,
            role: everyone,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let query = RoleChannelQuery {
        kind: ChannelChangeKind::CREATE,
        channel_id: 0,
    };
    let state = app.role_channel_state_for_tab(tab, &query).await.unwrap();
    let mut settings = state.settings;
    settings.name = "live test".to_owned();
    let overrides = allowed.map(|capability| RoleOverride {
        role_id: policy.everyone_id,
        user_id: 0,
        capability,
        effect: OverrideEffect::ALLOW,
    });
    let change = RoleChannelChange {
        kind: ChannelChangeKind::CREATE,
        expected_revision: state.revision,
        channel_type: 2,
        settings: Some(settings),
        access: Some(RoleChannelAccess {
            synced: false,
            overrides: overrides.into(),
        }),
        ..Default::default()
    };
    let created = app.change_role_channel_for_tab(tab, &change).await.unwrap();
    created.channel_id
}

async fn open_group(owner: &mut Client, peer: &mut Client, peer_uid: &str) {
    let request = |action: &str| ConversationRequest {
        action: action.to_owned(),
        name: "Live group".to_owned(),
        ..Default::default()
    };
    let app = Arc::clone(&owner.bridge.app);
    let made = app
        .conversation_for_tab(&owner.tab, request("create"))
        .await
        .unwrap();
    let group = made.conversations[0].clone();
    for (client, action) in [(&*owner, "invite"), (&*peer, "accept")] {
        let app = &client.bridge.app;
        let get = ConversationRequest {
            id: group.id.clone(),
            ..request("get")
        };
        let now = app.conversation_for_tab(&client.tab, get).await.unwrap();
        let change = ConversationRequest {
            id: group.id.clone(),
            revision: now.conversations[0].revision,
            target: if action == "invite" { peer_uid } else { "" }.to_owned(),
            ..request(action)
        };
        app.conversation_for_tab(&client.tab, change).await.unwrap();
    }
    for client in [owner, peer] {
        client
            .bridge
            .dispatch_ui_action(UiAction::OpenDirectMessages);
        client
            .until("the group", |b| {
                let mut all = b.ui_state.active_server()?.dm_conversations.iter();
                all.any(|d| d.id == group.id).then_some(())
            })
            .await;
        let select = UiAction::SelectDmConversation(group.id.clone());
        client.bridge.dispatch_ui_action(select);
    }
}

fn own_uid(client: &Client) -> String {
    client
        .bridge
        .self_ids_for_tab(&client.tab, Some(&client.tab))
        .1
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_works_against_a_real_server() {
    let (Ok(addr), Ok(password)) = (
        std::env::var("NOXA_LIVE_ADDR"),
        std::env::var("NOXA_LIVE_PASSWORD"),
    ) else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("noxa-live-{}", std::process::id()));
    let mut owner = Client::login(dir.join("owner"), &addr, "live-owner", &password).await;
    let mut peer = Client::login(dir.join("peer"), &addr, "live-peer", &password).await;

    let channel = open_channel(&owner).await;
    for client in [&mut owner, &mut peer] {
        client
            .until("the channel", |b| {
                let mut all = b.ui_state.active_server()?.channels.iter();
                all.any(|c| c.id == channel).then_some(())
            })
            .await;
        client
            .bridge
            .dispatch_ui_action(UiAction::SelectChannel(channel));
        client
            .until("the channel key", |b| {
                b.app.cm_load()?.scope_keys().current(channel).map(drop)
            })
            .await;
    }
    exchange(&mut owner, &mut peer, &dir, "channel").await;
    edit_and_delete(&mut owner, &mut peer, "channel").await;
    poll(&mut owner, &mut peer).await;
    save_and_jump(&mut peer, "emoji 😀👍🏽 in channel", "channel").await;
    odd_texts(&mut owner, &mut peer).await;

    let (owner_uid, peer_uid) = (own_uid(&owner), own_uid(&peer));
    owner.bridge.action_open_member_dm(peer_uid.clone());
    peer.bridge.action_open_member_dm(owner_uid);
    exchange(&mut owner, &mut peer, &dir, "private message").await;
    edit_and_delete(&mut owner, &mut peer, "private message").await;
    compare_safety_numbers(&mut owner, &mut peer).await;
    let words = "emoji 😀👍🏽 in private message";
    save_and_jump(&mut peer, words, "private message").await;

    open_group(&mut owner, &mut peer, &peer_uid).await;
    exchange(&mut owner, &mut peer, &dir, "group").await;

    drop((owner, peer));
    let _ = std::fs::remove_dir_all(dir);
}
