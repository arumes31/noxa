//! Every control must do something. Each `UiAction` runs against a headless
//! client with a real server, and an action that only shows a message (or only
//! changes the picture) fails unless it is listed as a known fake with an owner.
//! A listed fake that starts to do something fails too, so the list shrinks.
#![forbid(unsafe_code)]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use noxa_authorization::{Capability, Role, RolePolicy};
use noxa_cmd_client::bridge::{BridgeAsyncOutcome, BridgeEvent};
use noxa_cmd_client::host::DesktopWindowHost;
use noxa_netproto::*;
use noxa_ui::*;
use serde_json::Value;
use support::{CHANNEL, TestClient, TestServer};

const OTHER: &str = "c-other";
const MESSAGE: u64 = 7;
const OLD_TOAST: u64 = u64::MAX;

const SETTINGS_TEST: &str = "bridge/settings.rs: bridge_snooze_audio_previews_identities";
const DESKTOP_TEST: &str =
    "bridge/settings.rs: bridge_start_with_windows_and_overlay_preview_wire_backends";
const DEVICE_LINK: &str = "device_link.rs, where a phone asks";
/// Tiles come only from real streams, so a made-up one is gone at once.
const CHOSEN_TILE: &str = "bridge/voice.rs: a_chosen_tile_stays_chosen_while_its_stream_goes_on";
const WITH_DATABASE: &str = "voice_e2e.rs, which needs a database";
const MICROPHONE: &str = "needs sound devices; noxa-client-audio tests voice notes with fake ones";
// Running these here would switch on the microphone of this computer.
const MIC_CHECK: &str = "bridge/voice.rs: changing_playback_device_during_mic_test_restarts; \
    bridge/voice_session.rs: a_stopped_microphone_test_stays_stopped";

enum Rule {
    /// The request reaches the server.
    Sends(MessageType),
    /// The server answers with this text. For requests the test server's
    /// recorder does not see because the core handles them.
    ServerSays(&'static str),
    /// Something at this path of [`observe`] changes, and that is the whole job.
    Changes(&'static str),
    /// Only a message, or only a change of the picture at `shows`.
    /// When that picture itself becomes real without anything else observable
    /// here (sound, for example), take the entry out by hand.
    Fake {
        owner: &'static str,
        shows: &'static [&'static str],
    },
    /// Not provable here; says what covers it.
    Elsewhere(&'static str),
}
use Rule::{Changes, Elsewhere, Fake, Sends, ServerSays};

struct Row {
    action: UiAction,
    setup: fn(&mut TestClient),
    rule: Rule,
}

/// One row for each variant. The match has no wildcard, so a new `UiAction`
/// does not compile until someone classifies it here.
macro_rules! controls {
    ($($pattern:pat, $action:expr, $setup:expr, $rule:expr;)*) => {
        #[allow(dead_code)]
        fn every_action_is_listed(action: &UiAction) {
            match action { $($pattern => {})* }
        }

        fn rows() -> Vec<Row> {
            vec![$({
                let action = $action;
                assert!(matches!(action, $pattern), "{action:?} is in the wrong row");
                Row { action, setup: $setup, rule: $rule }
            }),*]
        }
    };
}

fn none(_: &mut TestClient) {}

fn ui(c: &mut TestClient) -> &mut UiState {
    c.bridge.ui_state_mut()
}

fn tab(c: &mut TestClient) -> &mut ServerTabState {
    ui(c).active_server_mut().expect("server tab")
}

fn in_background_tab(c: &mut TestClient) {
    let mut second = tab(c).clone();
    second.tab_id = "second".to_owned();
    ui(c).servers.push(second);
}

fn tofu(c: &mut TestClient) {
    ui(c).login.tofu_prompt = Some(TofuPrompt {
        server_addr: "voice.test:9987".to_owned(),
        fingerprint: ["ab"; 32].join(":"),
        previous_fingerprint: None,
        trust_status: noxa_client::tofu::TrustStatus::Mismatch,
    });
}

fn device_link(c: &mut TestClient) {
    c.bridge
        .dispatch_ui_action(UiAction::DeviceLink(DeviceLinkAction::Open));
}

fn roles(c: &mut TestClient) {
    let id = tab(c).tab_id.clone();
    let state = RoleState {
        policy: RolePolicy {
            revision: 1,
            owner_id: 42,
            everyone_id: 1,
            roles: vec![Role {
                id: 2,
                permissions: vec![Capability::CONNECT],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    c.bridge.apply_role_state(&id, &state);
}

fn chat_key(c: &mut TestClient) {
    tab(c).active_channel_id = CHANNEL;
    let connection = c.bridge.app().cm_load().expect("connection");
    connection.scope_keys().put(CHANNEL, 1, [7; 32]);
}

fn webhooks(c: &mut TestClient) {
    channel(c);
    c.bridge
        .dispatch_ui_action(UiAction::OpenAdminPanel(AdminTab::Webhooks));
}

/// A poll whose votes are known.
fn poll(c: &mut TestClient) {
    channel(c);
    let tab_id = tab(c).tab_id.clone();
    let text = r#"[noxa-poll:v1]{"question":"?","options":["a","b"],"closes_at":9999999999}"#;
    let message = serde_json::json!({"id": 20, "channel_id": CHANNEL, "from": "X", "text": text});
    let events = [
        BridgeEvent::AppEvent {
            origin_tab_id: Some(tab_id.clone()),
            name: "event".to_owned(),
            payload: serde_json::json!({"type": "chat", "data": message}),
        },
        BridgeEvent::AsyncOutcome(BridgeAsyncOutcome::PollLoaded {
            tab_id,
            message_id: 20,
            result: Ok(PollState {
                message_id: 20,
                counts: vec![0, 0],
                version: 1,
                ..Default::default()
            }),
        }),
    ];
    for event in events {
        c.bridge.event_sender().try_send(event).unwrap();
        c.bridge.drain_events();
    }
}

/// A text channel is open.
fn channel(c: &mut TestClient) {
    tab(c).active_channel_id = CHANNEL;
}

/// The open channel has more messages than the page that is loaded.
fn long_history(c: &mut TestClient) {
    channel(c);
    let messages = (100..150).map(|id| ChatHistoryEntry {
        id,
        body: text("old"),
        ..Default::default()
    });
    let loaded = BridgeAsyncOutcome::ChannelHistoryLoaded {
        tab_id: tab(c).tab_id.clone(),
        channel_id: CHANNEL,
        before_id: 0,
        result: Ok(ChatHistoryResponse {
            messages: messages.collect(),
            ..Default::default()
        }),
    };
    let sender = c.bridge.event_sender();
    sender.try_send(BridgeEvent::AsyncOutcome(loaded)).unwrap();
}

fn opened_file(c: &mut TestClient) {
    tab(c).attachment_view = Some(AttachmentView {
        id: text("file"),
        name: text("notes.txt"),
        size_bytes: 1,
        encrypted: false,
        content: AttachmentContent::Loading(None),
        save: SaveState::Idle,
    });
}

fn tool(action: ChatToolAction) -> UiAction {
    UiAction::ChatTool(action)
}

fn text(s: &str) -> String {
    s.to_owned()
}

controls! {
    // Window
    UiAction::WindowMinimize, UiAction::WindowMinimize, none, Changes("host.minimized");
    UiAction::WindowToggleMaximize, UiAction::WindowToggleMaximize, none, Changes("host.maximized");
    UiAction::WindowClose, UiAction::WindowClose, none, Elsewhere("last_actions");
    UiAction::Quit, UiAction::Quit, none, Elsewhere("last_actions");
    UiAction::WindowStartDrag, UiAction::WindowStartDrag, none, Changes("host.drags");

    // Tabs and dialogs
    UiAction::SelectServerTab(_), UiAction::SelectServerTab(1), in_background_tab, Changes("ui.active_server_idx");
    UiAction::CloseServerTab(_), UiAction::CloseServerTab(1), in_background_tab, Changes("ui.servers.1");
    UiAction::OpenAddServer, UiAction::OpenAddServer, none, Changes("ui.show_login");
    UiAction::OpenNotifications, UiAction::OpenNotifications, none, Changes("ui.dialog");
    UiAction::ClearNotifications, UiAction::ClearNotifications, |c| ui(c).unread_notifications = 3, Changes("ui.unread_notifications");
    UiAction::DismissNewDevices(_), UiAction::DismissNewDevices(text("uid-other")), |c| { tab(c).contact_new_devices.insert(text("uid-other"), Vec::new()); }, Changes("ui.servers.0.contact_new_devices");
    UiAction::DismissAnnouncement, UiAction::DismissAnnouncement, |c| tab(c).announcement = Some(text("news")), Changes("disk.settings.json");
    UiAction::OpenQuickSwitcher, UiAction::OpenQuickSwitcher, none, Changes("ui.dialog");
    UiAction::OpenUnifiedSearch, UiAction::OpenUnifiedSearch, none, Changes("ui.dialog");
    UiAction::OpenSettings(_), UiAction::OpenSettings(SettingsTab::default()), none, Changes("ui.dialog");
    UiAction::OpenAdminPanel(_), UiAction::OpenAdminPanel(AdminTab::Roles), none, Changes("ui.dialog");
    UiAction::OpenUpdaterModal, UiAction::OpenUpdaterModal, none, Changes("ui.dialog");
    UiAction::OpenAbout, UiAction::OpenAbout, none, Changes("ui.dialog");
    UiAction::CloseDialog, UiAction::CloseDialog, |c| ui(c).dialog = DialogState::About, Changes("ui.dialog");

    // Login, certificate and rules
    UiAction::ConnectSubmit { .. }, UiAction::ConnectSubmit {
        addr: text("127.0.0.1:1"), nickname: text("n"), display_name: text("n"), password: text("p"),
        server_password: String::new(), remember_password: false, guest_mode: false,
    }, none, Elsewhere("TestClient::connect logs in with it");
    UiAction::SelectBookmark(_), UiAction::SelectBookmark(0), |c| ui(c).login.bookmarks = vec![noxa_client::Bookmark {
        addr: text("bookmark.test"), ..Default::default()
    }], Changes("ui.login.addr");
    UiAction::SelectRecentServer(_), UiAction::SelectRecentServer(0), |c| ui(c).login.addr.clear(), Changes("ui.login.addr");
    UiAction::ToggleBookmark { .. }, UiAction::ToggleBookmark { addr: text("a.test"), nickname: text("n") }, none, Changes("disk.settings.json");
    UiAction::RefreshSavedPasswordHint { .. }, UiAction::RefreshSavedPasswordHint { addr: text("a.test"), nickname: text("n") },
        |c| ui(c).login.has_saved_password = true, Changes("ui.login.has_saved_password");
    UiAction::TofuAccept { .. }, UiAction::TofuAccept { server_addr: text("voice.test:9987"), fingerprint: ["ab"; 32].join(":") }, tofu, Changes("disk.known_servers.json");
    UiAction::TofuReject { .. }, UiAction::TofuReject { server_addr: text("voice.test:9987") }, tofu, Changes("ui.login.tofu_prompt");
    UiAction::AcceptServerRules { .. }, UiAction::AcceptServerRules { version: text("v1") }, none, Elsewhere("rules_prompt.rs");
    UiAction::DeclineServerRules, UiAction::DeclineServerRules, none, Elsewhere("rules_prompt.rs");
    UiAction::RetryTabConnection, UiAction::RetryTabConnection, none, Elsewhere("last_actions");
    UiAction::StopTabReconnect, UiAction::StopTabReconnect, |c| tab(c).reconnecting = true, Changes("ui.servers.0.reconnecting");
    UiAction::OpenTabConnectionSettings, UiAction::OpenTabConnectionSettings, none, Changes("ui.show_login");

    // Channels, members and direct messages
    UiAction::SelectChannel(_), UiAction::SelectChannel(CHANNEL), none, Sends(MSG_CHAT_HISTORY);
    UiAction::JoinVoiceChannel(_), UiAction::JoinVoiceChannel(CHANNEL), none, Sends(MSG_JOIN_CHANNEL);
    UiAction::ToggleChannelCollapse(_), UiAction::ToggleChannelCollapse(CHANNEL), none, Changes("ui.servers.0.channels");
    UiAction::CollapseAllChannels(_), UiAction::CollapseAllChannels(true), none, Changes("ui.servers.0.channels");
    UiAction::CreateChannelPrompt, UiAction::CreateChannelPrompt, none, Sends(MSG_ROLE_CHANNEL_QUERY);
    UiAction::EditChannelPrompt(_), UiAction::EditChannelPrompt(CHANNEL), none, Sends(MSG_ROLE_CHANNEL_QUERY);
    UiAction::OpenChannelAccess(_), UiAction::OpenChannelAccess(CHANNEL), none, Sends(MSG_ROLE_QUERY);
    UiAction::ChannelAccess(_), UiAction::ChannelAccess(AccessAction::Check), none, Elsewhere("channel_access.rs");
    UiAction::SubmitChannelForm, UiAction::SubmitChannelForm, none, Elsewhere("channel_form.rs");
    UiAction::OpenDirectMessages, UiAction::OpenDirectMessages, none, Elsewhere("client_host_e2e.rs: wave_c1_e2ee_dm_send_receive");
    UiAction::SetDmTimer { .. }, UiAction::SetDmTimer { peer: text("dm"), seconds: 300 }, none, Elsewhere("olm_e2e.rs");
    UiAction::SelectDmConversation(_), UiAction::SelectDmConversation(text("dm")), none, Changes("ui.servers.0.active_dm_id");
    UiAction::ClearDmHistory(_), UiAction::ClearDmHistory(text("dm")),
        |c| tab(c).dm_conversations = vec![DmConversationItem { id: text("dm"), ..Default::default() }], Changes("ui.dialog");
    UiAction::StartNewDm, UiAction::StartNewDm, none, Changes("ui.dialog");
    UiAction::ToggleDetailsPanel, UiAction::ToggleDetailsPanel, none, Changes("ui.servers.0.details_open");
    UiAction::SelectMember(_), UiAction::SelectMember(Some(text("uid-other"))), none, Changes("ui.servers.0.selected_member_uid");
    UiAction::OpenMemberDm(_), UiAction::OpenMemberDm(text("uid-other")), none, Changes("ui.servers.0.active_dm_id");
    UiAction::OpenPoke { .. }, UiAction::OpenPoke { client_id: text(OTHER), nickname: text("Other") }, none, Changes("ui.dialog");
    UiAction::PokeMember(_), UiAction::PokeMember(PokeDialog { tab_id: text("tab-1"), client_id: text(OTHER), nickname: text("Other"), message: text("hi") }), none, ServerSays("not");
    UiAction::DismissPokes, UiAction::DismissPokes, |c| ui(c).incoming_pokes = vec![PokeEntry::default()], Changes("ui.incoming_pokes");
    UiAction::MoveMemberToMyChannel { .. }, UiAction::MoveMemberToMyChannel { client_id: text(OTHER) }, none, Sends(MSG_MOVE_CLIENT);
    UiAction::KickMemberFromChannel { .. }, UiAction::KickMemberFromChannel { client_id: text(OTHER) }, none, Changes("ui.dialog");
    UiAction::KickMemberFromServer { .. }, UiAction::KickMemberFromServer { client_id: text(OTHER), nickname: text("Other") }, none, Changes("ui.dialog");
    UiAction::BanMember { .. }, UiAction::BanMember { client_id: text(OTHER), nickname: text("Other") }, none, Changes("ui.dialog");
    UiAction::SubmitModeration(_), UiAction::SubmitModeration(ModerationDialog::default()), none, Elsewhere("privacy_session.rs");
    UiAction::AddContact(_), UiAction::AddContact(text("uid-new-contact")), none, Changes("disk.settings.json");
    // Blocks first, so that later rows start without a blocked person.
    UiAction::SetUserBlocked { .. }, UiAction::SetUserBlocked { unique_id: text("uid-other"), blocked: false },
        |c| c.bridge.dispatch_ui_action(UiAction::SetUserBlocked { unique_id: text("uid-other"), blocked: true }), Changes("disk.settings.json");
    UiAction::OpenBlockedPeople, UiAction::OpenBlockedPeople, none, Changes("ui.dialog");
    UiAction::ToggleServerMuteMember { .. }, UiAction::ToggleServerMuteMember { client_id: text(OTHER), muted: true }, none, Sends(MSG_MEMBER_VOICE_SET);
    UiAction::ToggleServerDeafenMember { .. }, UiAction::ToggleServerDeafenMember { client_id: text(OTHER), deafened: true }, none, Sends(MSG_MEMBER_VOICE_SET);
    UiAction::OpenServerInfo, UiAction::OpenServerInfo, none, Changes("ui.server_info.version");
    UiAction::OpenClientInfo { .. }, UiAction::OpenClientInfo { client_id: text(OTHER), unique_id: text("uid-other"), nickname: text("Other") }, none, Changes("ui.client_info.error");
    UiAction::SaveUserNote { .. }, UiAction::SaveUserNote { unique_id: text("uid-other"), note: text("Squad lead") }, none, Changes("disk.settings.json");
    UiAction::DeleteChannelPrompt { .. }, UiAction::DeleteChannelPrompt { channel_id: CHANNEL, channel_name: text("Lobby") }, none, Changes("ui.dialog");
    UiAction::CopyText(_), UiAction::CopyText(text("copied")), none, Changes("clipboard");
    UiAction::ToggleCompactMode, UiAction::ToggleCompactMode, none, Changes("disk.settings.json");
    UiAction::ToggleDnd, UiAction::ToggleDnd, none, Changes("disk.settings.json");
    // The member entry changes only after the server has confirmed it.
    UiAction::SetStatus { .. }, UiAction::SetStatus { status: text("busy"), message: String::new(), expires_at: 0 }, none, Changes("ui.servers.0.members");
    UiAction::OpenStatusDialog, UiAction::OpenStatusDialog, none, Changes("ui.dialog");
    UiAction::OpenChannelNotify(_), UiAction::OpenChannelNotify(CHANNEL), none, Changes("ui.dialog");
    UiAction::SaveChannelNotify(_), UiAction::SaveChannelNotify(ChannelNotifyDialog { tab_id: text("tab-1"), channel_id: CHANNEL, muted: true, ..Default::default() }),
        |c| c.bridge.dispatch_ui_action(UiAction::OpenChannelNotify(CHANNEL)), Changes("disk.settings.json");
    UiAction::ToggleAlwaysOnTop, UiAction::ToggleAlwaysOnTop, none, Changes("host.always_on_top");
    UiAction::DisconnectCurrentTab, UiAction::DisconnectCurrentTab, none, Elsewhere("last_actions");

    // Voice and stage
    UiAction::ToggleMicMute, UiAction::ToggleMicMute, none, Sends(MSG_AUDIO_STATE_SET);
    UiAction::ToggleDeafen, UiAction::ToggleDeafen, none, Sends(MSG_AUDIO_STATE_SET);
    UiAction::SetPttActive(_), UiAction::SetPttActive(true), none, Elsewhere(WITH_DATABASE);
    UiAction::ToggleCamera, UiAction::ToggleCamera, none, Elsewhere(WITH_DATABASE);
    UiAction::ToggleScreenShare, UiAction::ToggleScreenShare, none, Changes("ui.dialog");
    UiAction::ChangeScreenShare, UiAction::ChangeScreenShare, none, Changes("ui.dialog");
    UiAction::RefreshScreenShareSources, UiAction::RefreshScreenShareSources, |c| ui(c).screen_share_picker.sources = vec![ScreenShareSourceItem {
        id: text("old"), ..Default::default()
    }], Changes("ui.screen_share_picker.sources");
    UiAction::StartScreenShare { .. }, UiAction::StartScreenShare { source_id: text("monitor:0"), audio: Default::default(), quality: Default::default(), ceiling: 0, region: None }, none, Elsewhere(WITH_DATABASE);
    UiAction::StopScreenShare, UiAction::StopScreenShare, none, Elsewhere(WITH_DATABASE);
    UiAction::ToggleLowBandwidth, UiAction::ToggleLowBandwidth, none, Sends(MSG_VIDEO_QUALITY);
    UiAction::DisconnectVoice, UiAction::DisconnectVoice, none, Sends(MSG_JOIN_CHANNEL);
    UiAction::OpenVoiceDiagnostics, UiAction::OpenVoiceDiagnostics, none, Changes("ui.dialog");
    UiAction::AcceptPrivateCall(_), UiAction::AcceptPrivateCall(text("call")), none, Elsewhere(WITH_DATABASE);
    UiAction::DeclinePrivateCall(_), UiAction::DeclinePrivateCall(text("call")), none, Elsewhere(WITH_DATABASE);
    UiAction::StartPrivateCall { .. }, UiAction::StartPrivateCall { peer_uid: text("uid-other"), video: false }, none, Elsewhere(WITH_DATABASE);
    UiAction::SetStageLayout(_), UiAction::SetStageLayout(StageLayout::Theater), none, Changes("ui.servers.0.stage_layout");
    UiAction::OpenStage, UiAction::OpenStage, none, Changes("ui.servers.0.center_mode");
    UiAction::ToggleStageFullscreen, UiAction::ToggleStageFullscreen, none, Changes("ui.servers.0.stage_fullscreen");
    UiAction::FocusVideoTile(_), UiAction::FocusVideoTile(text("tile")), none, Elsewhere(CHOSEN_TILE);
    UiAction::SetVideoTileQuality { .. }, UiAction::SetVideoTileQuality { tile_id: text("tile"), quality: StreamQuality::Low480p30 }, none, Elsewhere("noxa-client tests the request; nothing tests the way from the button to it");
    UiAction::WatchStream { .. }, UiAction::WatchStream { tile_id: text("tile"), watch: true }, none, Elsewhere(WITH_DATABASE);
    UiAction::SelectStageAudioSource(_), UiAction::SelectStageAudioSource(text("tile")), none, Elsewhere(CHOSEN_TILE);
    UiAction::VerifyCallSafetyNumber, UiAction::VerifyCallSafetyNumber, none, Elsewhere(WITH_DATABASE);
    UiAction::VerifyDeviceSafetyNumber { .. }, UiAction::VerifyDeviceSafetyNumber { device_id: text("device"), fingerprint: text("short…key") }, none, Elsewhere("device_confirm.rs");
    UiAction::OpenEncryptionDetails, UiAction::OpenEncryptionDetails, none, Elsewhere("encryption_dialog.rs");
    UiAction::VerifySafetyNumber, UiAction::VerifySafetyNumber, none, Elsewhere("encryption_dialog.rs");

    // Chat
    UiAction::SetComposerScope(_), UiAction::SetComposerScope(ComposerScope::Server), none, Changes("ui.servers.0.composer_scope");
    UiAction::LoadOlderMessages, UiAction::LoadOlderMessages, long_history, Sends(MSG_CHAT_HISTORY);
    UiAction::SendMessage { .. }, UiAction::SendMessage {
        channel_id: CHANNEL, dm_id: None, scope: ComposerScope::Channel, text: text("hello"), reply_to_id: None,
    }, chat_key, Sends(MSG_CHAT_SEND);
    UiAction::CopyMessageText(_), UiAction::CopyMessageText(MESSAGE), none, Changes("clipboard");
    UiAction::ReplyToMessage(_), UiAction::ReplyToMessage(MESSAGE), none, Changes("chat.reply_to");
    UiAction::ToggleReaction { .. }, UiAction::ToggleReaction { message_id: MESSAGE, emoji: text("👍") }, none, Sends(MSG_CHAT_REACT);
    UiAction::OpenThread(_), UiAction::OpenThread(MESSAGE), none, Changes("ui.servers.0.active_thread_msg_id");
    UiAction::TogglePinMessage(_), UiAction::TogglePinMessage(MESSAGE), none, Sends(MSG_CHAT_PIN);
    UiAction::ToggleSaveMessage(_), UiAction::ToggleSaveMessage(MESSAGE), none, Changes("disk.saved-messages");
    UiAction::OpenPinnedMessages, UiAction::OpenPinnedMessages, none, Sends(MSG_CHAT_PINS);
    UiAction::UnpinMessage(_), UiAction::UnpinMessage(MESSAGE), |client| client.bridge.dispatch_ui_action(UiAction::OpenPinnedMessages), Sends(MSG_CHAT_PIN);
    UiAction::OpenSavedMessages, UiAction::OpenSavedMessages, none, Changes("ui.dialog");
    UiAction::OpenSavedMessage(_), UiAction::OpenSavedMessage(bookmark(CHANNEL)), none, Changes("ui.servers.0.active_channel_id");
    UiAction::MoveSavedMessage(_), UiAction::MoveSavedMessage(bookmark(0)), saved, Changes("disk.saved-messages");
    UiAction::RemoveSavedMessage(_), UiAction::RemoveSavedMessage(bookmark(0)), saved, Changes("disk.saved-messages");
    UiAction::EditMessage { .. }, UiAction::EditMessage { message_id: MESSAGE, new_text: text("edited") }, chat_key, Sends(MSG_CHAT_EDIT);
    UiAction::DeleteMessage(_), UiAction::DeleteMessage(MESSAGE), none, Changes("ui.dialog");
    UiAction::VotePoll { .. }, UiAction::VotePoll { poll_id: text("20"), option_id: text("0") }, poll, Sends(MSG_POLL_REQUEST);
    UiAction::ClosePoll(_), UiAction::ClosePoll(20), poll, Sends(MSG_POLL_REQUEST);
    UiAction::LoadPicture(_), UiAction::LoadPicture(text("file")), none, Elsewhere("chat_controls.rs");
    UiAction::OpenAttachment(_), UiAction::OpenAttachment(text("file")), none, Elsewhere("chat_controls.rs");
    UiAction::TriggerAttachFiles, UiAction::TriggerAttachFiles, channel, Changes("dialogs");
    UiAction::TriggerVoiceNote, UiAction::TriggerVoiceNote, channel, Changes("chat.panel");
    UiAction::OpenCreatePoll, UiAction::OpenCreatePoll, channel, Changes("chat.panel");
    UiAction::OpenEmojiPicker, UiAction::OpenEmojiPicker, channel, Changes("chat.panel");
    // The typing message itself follows the text, see `typing_tells_the_channel`.
    UiAction::ChatTool(ChatToolAction::Typing), tool(ChatToolAction::Typing), channel, Changes("chat.max_bytes");
    UiAction::ChatTool(ChatToolAction::AttachGif), tool(ChatToolAction::AttachGif), channel, Changes("dialogs");
    UiAction::ChatTool(ChatToolAction::StageImage(_)), tool(ChatToolAction::StageImage(egui::ColorImage::filled([1, 1], egui::Color32::RED).into())), channel, Changes("chat.staged");
    UiAction::ChatTool(ChatToolAction::StageFiles(_)), tool(ChatToolAction::StageFiles(vec![concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml").into()])), channel, Changes("chat.staged");
    UiAction::ChatTool(ChatToolAction::CancelUpload(_)), tool(ChatToolAction::CancelUpload(text("1"))), none, Elsewhere("chat_controls.rs");
    UiAction::ChatTool(ChatToolAction::RetryUpload(_)), tool(ChatToolAction::RetryUpload(text("1"))), none, Elsewhere("chat_controls.rs");
    UiAction::ChatTool(ChatToolAction::EmojiUsed(_)), tool(ChatToolAction::EmojiUsed(text("🦊"))), none, Changes("disk.settings.json");
    UiAction::ChatTool(ChatToolAction::ToggleEmojiFavorite(_)), tool(ChatToolAction::ToggleEmojiFavorite(text("🦊"))), none, Changes("disk.settings.json");
    UiAction::ChatTool(ChatToolAction::UploadServerEmoji(_)), tool(ChatToolAction::UploadServerEmoji(text("fox"))), none, Changes("dialogs");
    UiAction::ChatTool(ChatToolAction::RenameServerEmoji { .. }), tool(ChatToolAction::RenameServerEmoji { name: text("fox"), new_name: text("wolf") }), none, Sends(MSG_EMOJI_RENAME);
    UiAction::ChatTool(ChatToolAction::DeleteServerEmoji(_)), tool(ChatToolAction::DeleteServerEmoji(text("fox"))), none, Sends(MSG_EMOJI_DELETE);
    UiAction::ChatTool(ChatToolAction::CreatePoll), tool(ChatToolAction::CreatePoll), |c| {
        channel(c);
        tab(c).composer_panel = ComposerPanel::Poll(PollForm { question: text("?"), options: text("a\nb"), ..Default::default() });
    }, Sends(MSG_CHAT_SEND);
    UiAction::ChatTool(ChatToolAction::StartRecording), tool(ChatToolAction::StartRecording), none, Elsewhere(MICROPHONE);
    UiAction::ChatTool(ChatToolAction::StopRecording), tool(ChatToolAction::StopRecording), none, Elsewhere(MICROPHONE);
    UiAction::ChatTool(ChatToolAction::ToggleRecordingPreview), tool(ChatToolAction::ToggleRecordingPreview), none, Elsewhere(MICROPHONE);
    UiAction::ChatTool(ChatToolAction::SendRecording), tool(ChatToolAction::SendRecording), none, Elsewhere(MICROPHONE);
    UiAction::ChatTool(ChatToolAction::DiscardRecording), tool(ChatToolAction::DiscardRecording), none, Elsewhere(MICROPHONE);
    UiAction::ChatTool(ChatToolAction::ToggleVoice(_)), tool(ChatToolAction::ToggleVoice(text("file"))), none, Elsewhere(MICROPHONE);
    UiAction::ChatTool(ChatToolAction::SeekVoice(_)), tool(ChatToolAction::SeekVoice(0.5)), none, Elsewhere(MICROPHONE);
    UiAction::ChatTool(ChatToolAction::SaveAttachment(_)), tool(ChatToolAction::SaveAttachment(text("file"))), opened_file, Changes("dialogs");
    UiAction::ChatTool(ChatToolAction::CancelAttachment), tool(ChatToolAction::CancelAttachment), opened_file, Changes("chat.view");
    UiAction::ChatTool(ChatToolAction::OpenSavedFile { .. }), tool(ChatToolAction::OpenSavedFile { confirmed: true }), none, Elsewhere("chat_controls.rs");
    UiAction::ChatTool(ChatToolAction::ShowSavedFile), tool(ChatToolAction::ShowSavedFile), none, Elsewhere("chat_controls.rs");
    UiAction::ChatTool(ChatToolAction::CloseAttachment), tool(ChatToolAction::CloseAttachment), opened_file, Changes("chat.view");
    UiAction::ChatTool(ChatToolAction::StopAskingToDelete), tool(ChatToolAction::StopAskingToDelete), none, Changes("disk.settings.json");
    UiAction::ChatTool(ChatToolAction::OpenOutbox), tool(ChatToolAction::OpenOutbox), none, Changes("ui.dialog");
    UiAction::ChatTool(ChatToolAction::QueueWhenOnline), tool(ChatToolAction::QueueWhenOnline), none, Elsewhere("outbox.rs");
    UiAction::ChatTool(ChatToolAction::SendOutbox(_)), tool(ChatToolAction::SendOutbox(text("1"))), none, Elsewhere("outbox.rs");
    UiAction::ChatTool(ChatToolAction::CancelOutbox { .. }), tool(ChatToolAction::CancelOutbox { id: text("1"), edit: true }), none, Elsewhere("outbox.rs");
    UiAction::ChatTool(ChatToolAction::ResetOutbox), tool(ChatToolAction::ResetOutbox), none, Elsewhere("outbox.rs");
    UiAction::ChatTool(ChatToolAction::OpenDiscussions), tool(ChatToolAction::OpenDiscussions), channel, Sends(MSG_DISCUSSION_REQUEST);
    UiAction::ChatTool(ChatToolAction::Discussion { .. }), tool(ChatToolAction::Discussion {
        request: Box::new(DiscussionsPanel { channel_id: CHANNEL, ..Default::default() }.refresh()), append: false,
    }), channel, Sends(MSG_DISCUSSION_REQUEST);
    UiAction::LoadLinkPreview { .. }, UiAction::LoadLinkPreview {
        tab_id: String::new(), message_id: MESSAGE, key: PreviewKey { provider: PreviewProvider::YouTube, resource: String::new() },
    }, none, Elsewhere("link_previews.rs");
    UiAction::OpenLinkUrl(_), UiAction::OpenLinkUrl(text("https://example.org/")), none, Changes("host.opened_urls");
    UiAction::JumpToSearchHit { .. }, UiAction::JumpToSearchHit { channel_id: CHANNEL, message_id: MESSAGE }, none, Changes("ui.servers.0.active_channel_id");

    // Settings
    UiAction::ApplyTheme(_), UiAction::ApplyTheme(ThemeId::ConsoleDark), none, Changes("ui.settings_draft.settings.theme");
    UiAction::SaveSettings(_), UiAction::SaveSettings(Box::new(noxa_client::Settings {
        chat_font_size: 19, ..noxa_client::settings::default_settings()
    })), none, Changes("disk.settings.json");
    UiAction::RunConnectionBenchmark, UiAction::RunConnectionBenchmark, none, Changes("draft.benchmark");
    UiAction::ReloadSettingsBaseline, UiAction::ReloadSettingsBaseline, |c| ui(c).settings_draft.save_conflict = true, Changes("draft.save_conflict");
    UiAction::OpenIdentityBackupFolder, UiAction::OpenIdentityBackupFolder, none, Changes("host.opened_folders");
    UiAction::RestoreIdentityEncrypted, UiAction::RestoreIdentityEncrypted, none, Elsewhere(SETTINGS_TEST);
    UiAction::CreateIdentity(_), UiAction::CreateIdentity(text("Second")), none, Changes("ui.settings_draft.identities");
    UiAction::SwitchIdentity(_), UiAction::SwitchIdentity(text("default")), none, Elsewhere(SETTINGS_TEST);
    UiAction::RenameIdentity { .. }, UiAction::RenameIdentity { id: text("default"), name: text("Main") }, none, Elsewhere(SETTINGS_TEST);
    UiAction::DeleteIdentity { .. }, UiAction::DeleteIdentity { id: text("default"), confirm_unexported: true }, none, Elsewhere(SETTINGS_TEST);
    UiAction::SnoozeNotifications(_), UiAction::SnoozeNotifications(30), none, Changes("disk.settings.json");
    UiAction::PreviewSoundCue { .. }, UiAction::PreviewSoundCue { cue_id: text("message"), volume_pct: 100 }, none, Elsewhere(SETTINGS_TEST);
    UiAction::PreviewSpeechCue { .. }, UiAction::PreviewSpeechCue { locale: SpeechLocale::En, volume_pct: 100 }, none, Elsewhere(SETTINGS_TEST);
    UiAction::PickDownloadFolder, UiAction::PickDownloadFolder, none, Elsewhere("chat_controls.rs");
    UiAction::SetStartWithWindows(_), UiAction::SetStartWithWindows(true), none, Elsewhere(DESKTOP_TEST);
    UiAction::PreviewGamingOverlay(_), UiAction::PreviewGamingOverlay(Box::default()), none, Elsewhere(DESKTOP_TEST);
    UiAction::SetHotkeyRecording(_), UiAction::SetHotkeyRecording(true), none, Elsewhere(DESKTOP_TEST);
    UiAction::ExportIdentity, UiAction::ExportIdentity, |c| ui(c).settings_draft.export_passphrase = text("a long passphrase"), Changes("disk.identity-backup.noxaid");
    UiAction::CopyHistoryToDevice { .. }, UiAction::CopyHistoryToDevice { device_id: text("device"), days: -1 }, none, Elsewhere("device_confirm.rs");
    UiAction::RenameDevice { .. }, UiAction::RenameDevice { device_id: text("device"), name: text("Desk") }, none, Sends(MSG_DEVICE_REQUEST);
    UiAction::RevokeDevice(_), UiAction::RevokeDevice(text("device")), none, Sends(MSG_DEVICE_REQUEST);
    UiAction::DeviceLink(DeviceLinkAction::Open), UiAction::DeviceLink(DeviceLinkAction::Open), none, Sends(MSG_DEVICE_REQUEST);
    UiAction::DeviceLink(DeviceLinkAction::NewCode), UiAction::DeviceLink(DeviceLinkAction::NewCode), device_link, Sends(MSG_DEVICE_REQUEST);
    UiAction::DeviceLink(DeviceLinkAction::Approve(_)), UiAction::DeviceLink(DeviceLinkAction::Approve(text("number"))), none, Elsewhere(DEVICE_LINK);
    UiAction::DeviceLink(DeviceLinkAction::Deny), UiAction::DeviceLink(DeviceLinkAction::Deny), none, Elsewhere(DEVICE_LINK);

    // Voice
    UiAction::Voice(VoiceAction::Retry), UiAction::Voice(VoiceAction::Retry), none, Elsewhere(WITH_DATABASE);
    UiAction::Voice(VoiceAction::SetUserVolume { .. }), UiAction::Voice(VoiceAction::SetUserVolume { unique_id: text("uid-other"), percent: 50 }), none, Changes("disk.settings.json");
    UiAction::Voice(VoiceAction::SetUserMuted { .. }), UiAction::Voice(VoiceAction::SetUserMuted { unique_id: text("uid-other"), muted: true }), none, Changes("disk.settings.json");
    UiAction::Voice(VoiceAction::SetShareVolume { .. }), UiAction::Voice(VoiceAction::SetShareVolume { unique_id: text("uid-other"), percent: 50 }), none, Changes("disk.settings.json");
    UiAction::Voice(VoiceAction::SetShareMuted { .. }), UiAction::Voice(VoiceAction::SetShareMuted { unique_id: text("uid-other"), muted: true }), none, Changes("disk.settings.json");
    UiAction::Voice(VoiceAction::SetPrioritySpeaker(_)), UiAction::Voice(VoiceAction::SetPrioritySpeaker(true)), none, Elsewhere(WITH_DATABASE);
    UiAction::Voice(VoiceAction::SetWhisper(_)), UiAction::Voice(VoiceAction::SetWhisper(true)), none, Fake { owner: "nobody; the server refuses whispering", shows: &[] };
    UiAction::Voice(VoiceAction::RefreshDevices), UiAction::Voice(VoiceAction::RefreshDevices), none, Elsewhere(MICROPHONE);
    UiAction::Voice(VoiceAction::StartMicTest { .. }), UiAction::Voice(VoiceAction::StartMicTest { loopback: false }), none, Elsewhere(MIC_CHECK);
    UiAction::Voice(VoiceAction::SetMicLoopback(_)), UiAction::Voice(VoiceAction::SetMicLoopback(true)), none, Elsewhere(MIC_CHECK);
    UiAction::Voice(VoiceAction::RecordMicSample), UiAction::Voice(VoiceAction::RecordMicSample), none, Elsewhere(MIC_CHECK);
    UiAction::Voice(VoiceAction::PlayMicSample), UiAction::Voice(VoiceAction::PlayMicSample), none, Elsewhere(MIC_CHECK);
    UiAction::Voice(VoiceAction::CalibrateMic), UiAction::Voice(VoiceAction::CalibrateMic), none, Elsewhere(MIC_CHECK);
    UiAction::Voice(VoiceAction::StopMicCheck), UiAction::Voice(VoiceAction::StopMicCheck), none, Elsewhere(MIC_CHECK);
    UiAction::RecoverSecureMessaging, UiAction::RecoverSecureMessaging, none, Changes("ui.dialog");
    UiAction::CancelSecureMessagingRecovery, UiAction::CancelSecureMessagingRecovery, none, Changes("ui.dialog");

    // Administration
    UiAction::LoadAdminTab(_), UiAction::LoadAdminTab(AdminTab::AuditLog), none, Sends(MSG_AUDIT_LOG);
    UiAction::Roles(_), UiAction::Roles(RolesAction::SearchMembers), none, Elsewhere("roles_admin.rs");
    UiAction::SaveRolePermissions { .. }, UiAction::SaveRolePermissions { role_id: text("2"), capabilities: vec![] }, roles, Sends(MSG_ROLE_CHANGE);
    UiAction::RevokeBan(_), UiAction::RevokeBan(text("5")), none, Sends(MSG_ROLE_BAN_REMOVE);
    UiAction::CreateWebhook { .. }, UiAction::CreateWebhook { name: text("ci") }, webhooks, Sends(MSG_WEBHOOK_REQUEST);
    UiAction::RevokeWebhook(_), UiAction::RevokeWebhook(text("3")), webhooks, Sends(MSG_WEBHOOK_REQUEST);
    UiAction::RegenerateChannelInvite { .. }, UiAction::RegenerateChannelInvite { channel_id: CHANNEL, access_kind: text("member") }, none, Sends(MSG_CHANNEL_INVITE_REQUEST);
    UiAction::RevokeChannelInvite { .. }, UiAction::RevokeChannelInvite { channel_id: CHANNEL }, none, Sends(MSG_CHANNEL_INVITE_REQUEST);

    // Updater, which needs a signed release feed
    UiAction::CheckForUpdates, UiAction::CheckForUpdates, none, Elsewhere("noxa-client-updater tests");
    UiAction::StartUpdateDownload, UiAction::StartUpdateDownload, none, Elsewhere("noxa-client-updater tests");
    UiAction::CancelUpdateDownload, UiAction::CancelUpdateDownload, none, Elsewhere("noxa-client-updater tests");
    UiAction::RestartToApplyUpdate, UiAction::RestartToApplyUpdate, none, Elsewhere("noxa-client-updater tests");
    UiAction::DismissUpdater, UiAction::DismissUpdater, |c| ui(c).updater.visible = true, Changes("ui.updater.visible");
    UiAction::DismissUpdateIntro, UiAction::DismissUpdateIntro, |c| ui(c).update_intro = Some(UpdateIntroState::start()), Changes("ui.update_intro");

    // Confirmations and messages
    UiAction::ConfirmDialogResult { .. }, UiAction::ConfirmDialogResult { id: format!("delete-msg-{MESSAGE}"), confirmed: true },
        |c| c.bridge.dispatch_ui_action(UiAction::DeleteMessage(MESSAGE)), Sends(MSG_CHAT_DELETE);
    UiAction::DismissToast(_), UiAction::DismissToast(OLD_TOAST), |c| ui(c).toasts = vec![ToastItem { id: OLD_TOAST, ..Default::default() }], Changes("old_toast");
}

/// The bookmark of [`MESSAGE`], in a collection of its own.
fn bookmark(channel_id: i64) -> noxa_client::app::SavedMessageReference {
    noxa_client::app::SavedMessageReference {
        kind: text("channel"),
        channel_id,
        message_id: MESSAGE as i64,
        collection: text("Later"),
        ..Default::default()
    }
}

fn saved(c: &mut TestClient) {
    c.bridge
        .dispatch_ui_action(UiAction::ToggleSaveMessage(MESSAGE));
}

/// The other confirmation shares a variant with deleting a message.
fn more_rows() -> Vec<Row> {
    vec![Row {
        action: UiAction::ConfirmDialogResult {
            id: format!("delete-ch-{CHANNEL}"),
            confirmed: true,
        },
        setup: |c| {
            roles(c);
            c.bridge.dispatch_ui_action(UiAction::DeleteChannelPrompt {
                channel_id: CHANNEL,
                channel_name: text("Lobby"),
            });
        },
        rule: Sends(MSG_ROLE_CHANNEL_CHANGE),
    }]
}

/// A tab in a call, with one other member, one message and one video.
fn furnish(state: &mut UiState) {
    let server = state.active_server_mut().expect("server tab");
    server.active_channel_id = 0;
    server.voice_channel_id = CHANNEL;
    server.members.push(MemberEntry {
        client_id: text(OTHER),
        unique_id: text("uid-other"),
        nickname: text("Other"),
        voice_channel_id: CHANNEL,
        ..Default::default()
    });
    server.messages = vec![ChatMessageItem {
        id: MESSAGE,
        text: text("hello"),
        ..Default::default()
    }];
    server.active_call = Some(ActiveCallState {
        call_id: text("call"),
        incoming_ringing: true,
        ..Default::default()
    });
}

fn flatten(path: &str, value: &Value, out: &mut BTreeMap<String, String>) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, value) in map {
                flatten(&format!("{path}.{key}"), value, out);
            }
        }
        Value::Array(list) if !list.is_empty() => {
            for (i, value) in list.iter().enumerate() {
                flatten(&format!("{path}.{i}"), value, out);
            }
        }
        _ => {
            out.insert(path.to_owned(), value.to_string());
        }
    }
}

fn hash_of(data: &[u8]) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    std::hash::Hasher::write(&mut hasher, data);
    std::hash::Hasher::finish(&hasher)
}

/// Everything an action can visibly do, except messages.
fn observe(c: &TestClient, server: &TestServer) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let state = c.bridge.ui_state();
    let mut value = serde_json::to_value(state).expect("ui state");
    value.as_object_mut().unwrap().remove("toasts");
    flatten("ui", &value, &mut out);
    // Pings arrive all the time.
    let ping = [".latency_ms", ".latency_sample_seq", ".rtt_ms"];
    out.retain(|path, _| !ping.iter().any(|end| path.ends_with(end)));
    let mut put = |key: &str, value: String| out.insert(key.to_owned(), value);
    let old = state.toasts.iter().any(|t| t.id == OLD_TOAST);
    put("old_toast", old.to_string());
    put("clipboard", format!("{:?}", c.bridge.last_copied_text()));
    put("dialogs", c.dialogs.asked().to_string());
    let draft = &state.settings_draft;
    put("draft.save_conflict", draft.save_conflict.to_string());
    put("draft.benchmark", format!("{:?}", draft.benchmark_summary));
    if let Some(srv) = state.active_server() {
        put("chat.panel", format!("{:?}", srv.composer_panel));
        put("chat.view", format!("{:?}", srv.attachment_view));
        put("chat.staged", format!("{:?}", srv.pending_attachments));
        put("chat.reply_to", format!("{:?}", srv.reply_to));
        put("chat.max_bytes", srv.chat_max_bytes.to_string());
    }
    let h = &c.host;
    put("host.minimized", h.is_minimized().to_string());
    put("host.maximized", h.is_maximized().to_string());
    put("host.hidden", h.is_hidden().to_string());
    put("host.close_requested", h.is_close_requested().to_string());
    put("host.always_on_top", h.is_always_on_top().to_string());
    put("host.drags", h.drag_count().to_string());
    put("host.opened_urls", format!("{:?}", h.opened_urls()));
    put("host.opened_folders", format!("{:?}", h.opened_folders()));
    let seen = server.script.seen.lock().unwrap().clone();
    for (mt, _) in &seen {
        let count = seen.iter().filter(|(other, _)| other == mt).count();
        put(&format!("server.{}", mt.0), count.to_string());
    }
    for file in std::fs::read_dir(c.dir.join("saved-messages"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let data = std::fs::read(file.path()).expect("saved messages");
        put("disk.saved-messages", format!("{:?}", hash_of(&data)));
    }
    for file in std::fs::read_dir(&c.dir)
        .expect("client directory")
        .flatten()
    {
        if let Ok(data) = std::fs::read(file.path()) {
            let mut name = file.file_name().to_string_lossy().into_owned();
            // The real name has the time in it.
            if name.starts_with("identity-backup-") {
                name = "identity-backup.noxaid".to_owned();
            }
            put(&format!("disk.{name}"), format!("{:?}", hash_of(&data)));
        }
    }
    out
}

fn changed(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let keys = before.keys().chain(after.keys());
    keys.filter(|k| before.get(*k) != after.get(*k))
        .cloned()
        .collect()
}

fn under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// Handles events until nothing arrives for a moment, or for half a second at most.
async fn settle(c: &mut TestClient) {
    let mut quiet = 0;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let idle = c.bridge.drain_events() == 0;
        quiet = if idle { quiet + 1 } else { 0 };
        if quiet == 4 {
            return;
        }
    }
}

async fn check(
    c: &mut TestClient,
    server: &TestServer,
    base: &UiState,
    row: Row,
) -> Option<String> {
    let name = format!("{:?}", row.action);
    if let Elsewhere(proof) = row.rule {
        println!("{name}: see {proof}");
        return None;
    }
    println!("{name}");
    *ui(c) = base.clone();
    (row.setup)(c);
    settle(c).await;
    let before = observe(c, server);
    let told = c.bridge.ui_state().toasts.len();
    c.bridge.dispatch_ui_action(row.action);

    if let Fake { owner, shows } = row.rule {
        for _ in 0..3 {
            settle(c).await;
        }
        let changes = changed(&before, &observe(c, server));
        let real: Vec<_> = changes
            .iter()
            // The list of notifications keeps a copy of each message, and the
            // client registers its device by itself after the login.
            .filter(|path| {
                let device = format!("server.{}", MSG_DEVICE_REQUEST.0);
                let always = ["ui.notifications", "ui.unread_notifications", &device];
                let mut shown = always.iter().chain(shows);
                !shown.any(|prefix| under(path, prefix))
            })
            .collect();
        if !real.is_empty() {
            return Some(format!(
                "{name} is listed as a fake of {owner} but now does {real:?}; give it a real rule"
            ));
        }
        if changes.is_empty() && c.bridge.ui_state().toasts.len() == told {
            return Some(format!("{name} does not even show a message any more"));
        }
        return None;
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let changes = changed(&before, &observe(c, server));
        let done = match &row.rule {
            Sends(mt) => changes.contains(&format!("server.{}", mt.0)),
            Changes(prefix) => changes.iter().any(|path| under(path, prefix)),
            ServerSays(words) => c.bridge.ui_state().toasts
                [told.min(c.bridge.ui_state().toasts.len())..]
                .iter()
                .any(|t| t.tone == ToastTone::Error && t.body.contains(words)),
            Fake { .. } | Elsewhere(_) => unreachable!(),
        };
        if done {
            return None;
        }
        if tokio::time::Instant::now() >= deadline {
            let toasts = &c.bridge.ui_state().toasts;
            return Some(format!(
                "{name} did not do its job; it changed {changes:?} and said {toasts:?}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        c.bridge.drain_events();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_control_does_something_or_is_a_known_fake() {
    let mut client = TestClient::new("control-audit");
    let (server, _) = client.connect(|_| {}).await;
    settle(&mut client).await;
    furnish(ui(&mut client));
    let base = client.bridge.ui_state().clone();
    let mut problems = Vec::new();
    for row in rows().into_iter().chain(more_rows()) {
        problems.extend(check(&mut client, &server, &base, row).await);
    }
    client.close().await;
    server.stop().await;
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_tells_the_channel() {
    let mut client = TestClient::new("control-typing");
    let (server, _) = client.connect(|_| {}).await;
    channel(&mut client);
    settle(&mut client).await;
    assert_eq!(server.script.count(MSG_TYPING), 0);
    tab(&mut client).composer_text = text("hello");
    let script = std::sync::Arc::clone(&server.script);
    client
        .until("the typing message", 10, move |_| {
            script.count(MSG_TYPING) == 1
        })
        .await;
    client.close().await;
    server.stop().await;
}

/// Actions that end the connection or the program.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn last_actions() {
    let mut client = TestClient::new("control-last");
    let (server, tab) = client.connect(|_| {}).await;
    client
        .bridge
        .dispatch_ui_action(UiAction::DisconnectCurrentTab);
    let gone = tab.clone();
    client
        .until("the disconnect", 10, move |b| {
            !b.app().tab_cm_by_id(&gone).is_some_and(|cm| cm.connected())
        })
        .await;

    let (again, tab) = client.connect(|_| {}).await;
    again.stop().await;
    let lost = tab.clone();
    client
        .until("the lost connection", 10, move |b| {
            !b.app().tab_cm_by_id(&lost).is_some_and(|cm| cm.connected())
        })
        .await;
    client
        .until("the tab to show it", 10, |b| {
            b.ui_state().active_server().is_some_and(|s| !s.connected)
        })
        .await;
    client.bridge.ui_state_mut().toasts.clear();
    client
        .bridge
        .dispatch_ui_action(UiAction::RetryTabConnection);
    client
        .until("the failed attempt", 30, |b| {
            b.ui_state()
                .toasts
                .iter()
                .any(|t| t.title == "Connection failed")
        })
        .await;

    client.bridge.dispatch_ui_action(UiAction::WindowClose);
    settle(&mut client).await;
    assert!(client.host.is_close_requested() || client.host.is_hidden());
    client.close().await;

    let mut client = TestClient::new("control-quit");
    client.bridge.dispatch_ui_action(UiAction::Quit);
    assert!(client.host.is_close_requested());
    client.close().await;
    server.stop().await;
}
