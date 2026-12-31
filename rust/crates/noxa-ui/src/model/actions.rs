//! `UiAction`: everything a view can ask the host to do.

use std::fmt;

use noxa_client::Settings;
use noxa_client::app::SavedMessageReference;
use noxa_client::desktop::{AudioMode, Region};
use noxa_client_video::quality::SharePreset;

use super::admin::AdminTab;
use super::call::{StageLayout, StreamQuality};
use super::chat_tools::ChatToolAction;
use super::dialogs::{ChannelNotifyDialog, ModerationDialog, PokeDialog};
use super::links::PreviewKey;
use super::server::ComposerScope;
use super::settings::SettingsTab;
use super::text::without_invite_token;
use crate::audio_catalog::SpeechLocale;
use crate::theme::ThemeId;

/// Typed actions emitted by `NoxaUiShell::render` for the host runtime to handle.
///
/// Custom `Debug` redacts credential fields (`ConnectSubmit::password`).
#[derive(Clone, PartialEq)]
pub enum UiAction {
    // Window chrome (ADR-001)
    WindowMinimize,
    WindowToggleMaximize,
    WindowClose,
    Quit,
    WindowStartDrag,

    // Server tabs & navigation
    SelectServerTab(usize),
    CloseServerTab(usize),
    OpenAddServer,
    OpenNotifications,
    ClearNotifications,
    OpenQuickSwitcher,
    OpenUnifiedSearch,
    OpenSettings(SettingsTab),
    OpenAdminPanel(AdminTab),
    OpenUpdaterModal,
    OpenAbout,
    CloseDialog,

    // Login, TOFU & Rules
    ConnectSubmit {
        addr: String,
        nickname: String,
        display_name: String,
        password: String,
        server_password: String,
        remember_password: bool,
        guest_mode: bool,
    },
    SelectBookmark(usize),
    SelectRecentServer(usize),
    ToggleBookmark {
        addr: String,
        nickname: String,
    },
    RefreshSavedPasswordHint {
        addr: String,
        nickname: String,
    },
    TofuAccept {
        server_addr: String,
        fingerprint: String,
    },
    TofuReject {
        server_addr: String,
    },
    AcceptServerRules {
        version: String,
    },
    DeclineServerRules,
    RetryTabConnection,
    StopTabReconnect,
    OpenTabConnectionSettings,

    // Channels & DMs
    SelectChannel(i64),
    JoinVoiceChannel(i64),
    ToggleChannelCollapse(i64),
    CollapseAllChannels(bool),
    CreateChannelPrompt,
    EditChannelPrompt(i64),
    /// Sends what the channel dialog (`UiState::channel_form`) holds.
    SubmitChannelForm,
    OpenChannelAccess(i64),
    /// Something done in the open access editor.
    ChannelAccess(super::AccessAction),
    OpenDirectMessages,
    SelectDmConversation(String),
    /// Asks before the stored history of this private chat is deleted.
    ClearDmHistory(String),
    SetDmTimer {
        peer: String,
        seconds: i64,
    },
    StartNewDm,
    ToggleDetailsPanel,
    SelectMember(Option<String>),
    OpenMemberDm(String),
    OpenPoke {
        client_id: String,
        nickname: String,
    },
    PokeMember(PokeDialog),
    OpenStatusDialog,
    OpenChannelNotify(i64),
    SaveChannelNotify(ChannelNotifyDialog),
    MoveMemberToMyChannel {
        client_id: String,
    },
    KickMemberFromChannel {
        client_id: String,
    },
    KickMemberFromServer {
        client_id: String,
        nickname: String,
    },
    BanMember {
        client_id: String,
        nickname: String,
    },
    /// The user confirmed the kick or ban dialog.
    SubmitModeration(ModerationDialog),
    AddContact(String),
    SetUserBlocked {
        unique_id: String,
        blocked: bool,
    },
    OpenBlockedPeople,
    ToggleServerMuteMember {
        client_id: String,
        muted: bool,
    },
    ToggleServerDeafenMember {
        client_id: String,
        deafened: bool,
    },
    OpenServerInfo,
    OpenClientInfo {
        client_id: String,
        unique_id: String,
        nickname: String,
    },
    SaveUserNote {
        unique_id: String,
        note: String,
    },
    DeleteChannelPrompt {
        channel_id: i64,
        channel_name: String,
    },
    CopyText(String),
    ToggleCompactMode,
    ToggleDnd,
    DismissAnnouncement,
    /// Takes the new devices of the contact with this unique ID as known.
    DismissNewDevices(String),
    DismissPokes,
    /// `status` is `online`, `away`, `busy` or `invisible`.
    SetStatus {
        status: String,
        message: String,
        /// Unix milliseconds, 0 for never.
        expires_at: i64,
    },
    ClosePoll(u64),
    ToggleAlwaysOnTop,
    DisconnectCurrentTab,

    // Voice & Stage controls
    ToggleMicMute,
    ToggleDeafen,
    SetPttActive(bool),
    ToggleCamera,
    ToggleScreenShare,
    /// Opens the picker for the running share.
    ChangeScreenShare,
    RefreshScreenShareSources,
    StartScreenShare {
        source_id: String,
        audio: AudioMode,
        quality: SharePreset,
        /// Bits per second; 0 is automatic.
        ceiling: i64,
        /// The part of a screen, in fractions of it.
        region: Option<Region>,
    },
    StopScreenShare,
    ToggleLowBandwidth,
    DisconnectVoice,
    OpenVoiceDiagnostics,
    AcceptPrivateCall(String),
    DeclinePrivateCall(String),
    StartPrivateCall {
        peer_uid: String,
        video: bool,
    },
    SetStageLayout(StageLayout),
    OpenStage,
    ToggleStageFullscreen,
    FocusVideoTile(String),
    /// Watch the stream of a tile (again), stop watching it, or dismiss it.
    WatchStream {
        tile_id: String,
        watch: bool,
    },
    SetVideoTileQuality {
        tile_id: String,
        quality: StreamQuality,
    },
    SelectStageAudioSource(String),
    Voice(crate::voice_model::VoiceAction),
    VerifyCallSafetyNumber,
    VerifyDeviceSafetyNumber {
        device_id: String,
        fingerprint: String,
    },
    /// Asks, then gives this device new secure-message keys.
    RecoverSecureMessaging,
    /// Asks, then gives up a recovery that waits for the server.
    CancelSecureMessagingRecovery,

    // Chat & messages
    SetComposerScope(ComposerScope),
    /// Fetches the page before the oldest loaded message of the visible conversation.
    LoadOlderMessages,
    SendMessage {
        channel_id: i64,
        dm_id: Option<String>,
        scope: ComposerScope,
        text: String,
        reply_to_id: Option<u64>,
    },
    CopyMessageText(u64),
    ReplyToMessage(u64),
    ToggleReaction {
        message_id: u64,
        emoji: String,
    },
    OpenThread(u64),
    TogglePinMessage(u64),
    ToggleSaveMessage(u64),
    OpenPinnedMessages,
    /// Takes back a pin from the list of pinned messages.
    UnpinMessage(u64),
    OpenSavedMessages,
    /// Encryption of the visible conversation.
    OpenEncryptionDetails,
    /// The number in `DialogState::Encryption` was compared.
    VerifySafetyNumber,
    /// Shows the message a bookmark names.
    OpenSavedMessage(SavedMessageReference),
    /// Puts a bookmark into the collection named in the reference.
    MoveSavedMessage(SavedMessageReference),
    RemoveSavedMessage(SavedMessageReference),
    EditMessage {
        message_id: u64,
        new_text: String,
    },
    DeleteMessage(u64),
    VotePoll {
        poll_id: String,
        option_id: String,
    },
    OpenAttachment(String),
    /// Fetches the picture of an attachment that is on screen.
    LoadPicture(String),
    TriggerAttachFiles,
    TriggerVoiceNote,
    OpenCreatePoll,
    OpenEmojiPicker,
    ChatTool(ChatToolAction),
    OpenLinkUrl(String),
    /// Ask the server for a preview of a link in this channel message.
    LoadLinkPreview {
        tab_id: String,
        message_id: u64,
        key: PreviewKey,
    },
    JumpToSearchHit {
        channel_id: i64,
        message_id: u64,
    },

    // Settings
    ApplyTheme(ThemeId),
    SaveSettings(Box<Settings>),
    ReloadSettingsBaseline,
    RunConnectionBenchmark,
    SetStartWithWindows(bool),
    PreviewGamingOverlay(Box<Settings>),
    SetHotkeyRecording(bool),
    /// Ask for the folder that saved files go to.
    PickDownloadFolder,
    ExportIdentity,
    OpenIdentityBackupFolder,
    RestoreIdentityEncrypted,
    CreateIdentity(String),
    SwitchIdentity(String),
    RenameIdentity {
        id: String,
        name: String,
    },
    DeleteIdentity {
        id: String,
        confirm_unexported: bool,
    },
    /// Mutes notifications for that many minutes; 0 ends it.
    SnoozeNotifications(i32),
    PreviewSoundCue {
        cue_id: String,
        volume_pct: i32,
    },
    PreviewSpeechCue {
        locale: SpeechLocale,
        volume_pct: i32,
    },
    RevokeDevice(String),
    RenameDevice {
        device_id: String,
        name: String,
    },
    /// Something done in "PWA / Mobile login".
    DeviceLink(super::DeviceLinkAction),
    /// Copies the private messages of the last days (-1: all) to a device.
    CopyHistoryToDevice {
        device_id: String,
        days: i64,
    },

    // Admin
    LoadAdminTab(AdminTab),
    /// Something done in the Roles tab besides saving a role.
    Roles(super::RolesAction),
    SaveRolePermissions {
        role_id: String,
        capabilities: Vec<(String, bool)>,
    },
    RevokeBan(String),
    CreateWebhook {
        name: String,
    },
    RevokeWebhook(String),
    RegenerateChannelInvite {
        channel_id: i64,
        access_kind: String,
    },
    RevokeChannelInvite {
        channel_id: i64,
    },

    // Updater & Intro
    CheckForUpdates,
    StartUpdateDownload,
    CancelUpdateDownload,
    RestartToApplyUpdate,
    DismissUpdater,
    DismissUpdateIntro,

    // Dialogs & toasts
    ConfirmDialogResult {
        id: String,
        confirmed: bool,
    },
    DismissToast(u64),
}

impl fmt::Debug for UiAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WindowMinimize => f.write_str("WindowMinimize"),
            Self::WindowToggleMaximize => f.write_str("WindowToggleMaximize"),
            Self::WindowClose => f.write_str("WindowClose"),
            Self::Quit => f.write_str("Quit"),
            Self::WindowStartDrag => f.write_str("WindowStartDrag"),
            Self::SelectServerTab(v) => f.debug_tuple("SelectServerTab").field(v).finish(),
            Self::CloseServerTab(v) => f.debug_tuple("CloseServerTab").field(v).finish(),
            Self::OpenAddServer => f.write_str("OpenAddServer"),
            Self::OpenNotifications => f.write_str("OpenNotifications"),
            Self::ClearNotifications => f.write_str("ClearNotifications"),
            Self::OpenQuickSwitcher => f.write_str("OpenQuickSwitcher"),
            Self::OpenUnifiedSearch => f.write_str("OpenUnifiedSearch"),
            Self::OpenSettings(v) => f.debug_tuple("OpenSettings").field(v).finish(),
            Self::OpenAdminPanel(v) => f.debug_tuple("OpenAdminPanel").field(v).finish(),
            Self::OpenUpdaterModal => f.write_str("OpenUpdaterModal"),
            Self::OpenAbout => f.write_str("OpenAbout"),
            Self::CloseDialog => f.write_str("CloseDialog"),
            Self::ConnectSubmit {
                addr,
                nickname,
                display_name,
                password: _,
                server_password: _,
                remember_password,
                guest_mode,
            } => f
                .debug_struct("ConnectSubmit")
                .field("addr", &without_invite_token(addr))
                .field("nickname", nickname)
                .field("display_name", display_name)
                .field("password", &"[REDACTED]")
                .field("server_password", &"[REDACTED]")
                .field("remember_password", remember_password)
                .field("guest_mode", guest_mode)
                .finish(),
            Self::SelectBookmark(v) => f.debug_tuple("SelectBookmark").field(v).finish(),
            Self::SelectRecentServer(v) => f.debug_tuple("SelectRecentServer").field(v).finish(),
            Self::ToggleBookmark { addr, nickname } => f
                .debug_struct("ToggleBookmark")
                .field("addr", &without_invite_token(addr))
                .field("nickname", nickname)
                .finish(),
            Self::RefreshSavedPasswordHint { addr, nickname } => f
                .debug_struct("RefreshSavedPasswordHint")
                .field("addr", &without_invite_token(addr))
                .field("nickname", nickname)
                .finish(),
            Self::TofuAccept {
                server_addr,
                fingerprint,
            } => f
                .debug_struct("TofuAccept")
                .field("server_addr", server_addr)
                .field("fingerprint", fingerprint)
                .finish(),
            Self::TofuReject { server_addr } => f
                .debug_struct("TofuReject")
                .field("server_addr", server_addr)
                .finish(),
            Self::AcceptServerRules { version } => f
                .debug_struct("AcceptServerRules")
                .field("version", version)
                .finish(),
            Self::DeclineServerRules => f.write_str("DeclineServerRules"),
            Self::RetryTabConnection => f.write_str("RetryTabConnection"),
            Self::StopTabReconnect => f.write_str("StopTabReconnect"),
            Self::OpenTabConnectionSettings => f.write_str("OpenTabConnectionSettings"),
            Self::SelectChannel(v) => f.debug_tuple("SelectChannel").field(v).finish(),
            Self::JoinVoiceChannel(v) => f.debug_tuple("JoinVoiceChannel").field(v).finish(),
            Self::ToggleChannelCollapse(v) => {
                f.debug_tuple("ToggleChannelCollapse").field(v).finish()
            }
            Self::CollapseAllChannels(v) => f.debug_tuple("CollapseAllChannels").field(v).finish(),
            Self::CreateChannelPrompt => f.write_str("CreateChannelPrompt"),
            Self::EditChannelPrompt(v) => f.debug_tuple("EditChannelPrompt").field(v).finish(),
            Self::SubmitChannelForm => f.write_str("SubmitChannelForm"),
            Self::OpenChannelAccess(v) => f.debug_tuple("OpenChannelAccess").field(v).finish(),
            Self::ChannelAccess(v) => f.debug_tuple("ChannelAccess").field(v).finish(),
            Self::OpenDirectMessages => f.write_str("OpenDirectMessages"),
            Self::SetDmTimer { seconds, .. } => f.debug_tuple("SetDmTimer").field(seconds).finish(),
            Self::SelectDmConversation(v) => {
                f.debug_tuple("SelectDmConversation").field(v).finish()
            }
            Self::ClearDmHistory(v) => f.debug_tuple("ClearDmHistory").field(v).finish(),
            Self::StartNewDm => f.write_str("StartNewDm"),
            Self::ToggleDetailsPanel => f.write_str("ToggleDetailsPanel"),
            Self::SelectMember(v) => f.debug_tuple("SelectMember").field(v).finish(),
            Self::OpenMemberDm(v) => f.debug_tuple("OpenMemberDm").field(v).finish(),
            Self::OpenPoke {
                client_id,
                nickname,
            } => f
                .debug_struct("OpenPoke")
                .field("client_id", client_id)
                .field("nickname", nickname)
                .finish(),
            Self::PokeMember(dialog) => f.debug_tuple("PokeMember").field(dialog).finish(),
            Self::OpenStatusDialog => f.write_str("OpenStatusDialog"),
            Self::OpenChannelNotify(v) => f.debug_tuple("OpenChannelNotify").field(v).finish(),
            Self::SaveChannelNotify(dialog) => {
                f.debug_tuple("SaveChannelNotify").field(dialog).finish()
            }
            Self::MoveMemberToMyChannel { client_id } => f
                .debug_struct("MoveMemberToMyChannel")
                .field("client_id", client_id)
                .finish(),
            Self::KickMemberFromChannel { client_id } => f
                .debug_struct("KickMemberFromChannel")
                .field("client_id", client_id)
                .finish(),
            Self::KickMemberFromServer {
                client_id,
                nickname,
            } => f
                .debug_struct("KickMemberFromServer")
                .field("client_id", client_id)
                .field("nickname", nickname)
                .finish(),
            Self::BanMember {
                client_id,
                nickname,
            } => f
                .debug_struct("BanMember")
                .field("client_id", client_id)
                .field("nickname", nickname)
                .finish(),
            Self::SubmitModeration(dialog) => {
                f.debug_tuple("SubmitModeration").field(dialog).finish()
            }
            Self::AddContact(_) => f.write_str("AddContact"),
            Self::SetUserBlocked { unique_id, blocked } => f
                .debug_struct("SetUserBlocked")
                .field("unique_id", unique_id)
                .field("blocked", blocked)
                .finish(),
            Self::OpenBlockedPeople => f.write_str("OpenBlockedPeople"),
            Self::ToggleServerMuteMember { client_id, muted } => f
                .debug_struct("ToggleServerMuteMember")
                .field("client_id", client_id)
                .field("muted", muted)
                .finish(),
            Self::ToggleServerDeafenMember {
                client_id,
                deafened,
            } => f
                .debug_struct("ToggleServerDeafenMember")
                .field("client_id", client_id)
                .field("deafened", deafened)
                .finish(),
            Self::OpenServerInfo => f.write_str("OpenServerInfo"),
            Self::OpenClientInfo {
                client_id,
                unique_id,
                nickname,
            } => f
                .debug_struct("OpenClientInfo")
                .field("client_id", client_id)
                .field("unique_id", unique_id)
                .field("nickname", nickname)
                .finish(),
            Self::SaveUserNote { unique_id, .. } => f
                .debug_struct("SaveUserNote")
                .field("unique_id", unique_id)
                .field("note", &"[REDACTED]")
                .finish(),
            Self::DeleteChannelPrompt {
                channel_id,
                channel_name,
            } => f
                .debug_struct("DeleteChannelPrompt")
                .field("channel_id", channel_id)
                .field("channel_name", channel_name)
                .finish(),
            Self::CopyText(_) => f.write_str("CopyText([REDACTED])"),
            Self::ToggleCompactMode => f.write_str("ToggleCompactMode"),
            Self::ToggleDnd => f.write_str("ToggleDnd"),
            Self::DismissAnnouncement => f.write_str("DismissAnnouncement"),
            Self::DismissNewDevices(uid) => f.debug_tuple("DismissNewDevices").field(uid).finish(),
            Self::DismissPokes => f.write_str("DismissPokes"),
            Self::SetStatus {
                status,
                message,
                expires_at,
            } => f
                .debug_struct("SetStatus")
                .field("status", status)
                .field("message", message)
                .field("expires_at", expires_at)
                .finish(),
            Self::ClosePoll(v) => f.debug_tuple("ClosePoll").field(v).finish(),
            Self::ToggleAlwaysOnTop => f.write_str("ToggleAlwaysOnTop"),
            Self::DisconnectCurrentTab => f.write_str("DisconnectCurrentTab"),
            Self::ToggleMicMute => f.write_str("ToggleMicMute"),
            Self::ToggleDeafen => f.write_str("ToggleDeafen"),
            Self::SetPttActive(v) => f.debug_tuple("SetPttActive").field(v).finish(),
            Self::ToggleCamera => f.write_str("ToggleCamera"),
            Self::ToggleScreenShare => f.write_str("ToggleScreenShare"),
            Self::ChangeScreenShare => f.write_str("ChangeScreenShare"),
            Self::RefreshScreenShareSources => f.write_str("RefreshScreenShareSources"),
            Self::StartScreenShare {
                source_id,
                audio,
                quality,
                ceiling,
                region,
            } => f
                .debug_struct("StartScreenShare")
                .field("source_id", source_id)
                .field("audio", audio)
                .field("quality", quality)
                .field("ceiling", ceiling)
                .field("region", region)
                .finish(),
            Self::StopScreenShare => f.write_str("StopScreenShare"),
            Self::ToggleLowBandwidth => f.write_str("ToggleLowBandwidth"),
            Self::DisconnectVoice => f.write_str("DisconnectVoice"),
            Self::OpenVoiceDiagnostics => f.write_str("OpenVoiceDiagnostics"),
            Self::AcceptPrivateCall(v) => f.debug_tuple("AcceptPrivateCall").field(v).finish(),
            Self::DeclinePrivateCall(v) => f.debug_tuple("DeclinePrivateCall").field(v).finish(),
            Self::StartPrivateCall { peer_uid, video } => f
                .debug_struct("StartPrivateCall")
                .field("peer_uid", peer_uid)
                .field("video", video)
                .finish(),
            Self::SetStageLayout(v) => f.debug_tuple("SetStageLayout").field(v).finish(),
            Self::OpenStage => f.write_str("OpenStage"),
            Self::ToggleStageFullscreen => f.write_str("ToggleStageFullscreen"),
            Self::WatchStream { tile_id, watch } => f
                .debug_struct("WatchStream")
                .field("tile_id", tile_id)
                .field("watch", watch)
                .finish(),
            Self::FocusVideoTile(v) => f.debug_tuple("FocusVideoTile").field(v).finish(),
            Self::SetVideoTileQuality { tile_id, quality } => f
                .debug_struct("SetVideoTileQuality")
                .field("tile_id", tile_id)
                .field("quality", quality)
                .finish(),
            Self::SelectStageAudioSource(v) => {
                f.debug_tuple("SelectStageAudioSource").field(v).finish()
            }
            Self::Voice(action) => f.debug_tuple("Voice").field(action).finish(),
            Self::VerifyCallSafetyNumber => f.write_str("VerifyCallSafetyNumber"),
            Self::RecoverSecureMessaging => f.write_str("RecoverSecureMessaging"),
            Self::CancelSecureMessagingRecovery => f.write_str("CancelSecureMessagingRecovery"),
            Self::VerifyDeviceSafetyNumber {
                device_id,
                fingerprint,
            } => f
                .debug_struct("VerifyDeviceSafetyNumber")
                .field("device_id", device_id)
                .field("fingerprint", fingerprint)
                .finish(),
            Self::SetComposerScope(v) => f.debug_tuple("SetComposerScope").field(v).finish(),
            Self::LoadOlderMessages => f.write_str("LoadOlderMessages"),
            Self::SendMessage {
                channel_id,
                dm_id,
                scope,
                text,
                reply_to_id,
            } => f
                .debug_struct("SendMessage")
                .field("channel_id", channel_id)
                .field("dm_id", dm_id)
                .field("scope", scope)
                .field("text", text)
                .field("reply_to_id", reply_to_id)
                .finish(),
            Self::CopyMessageText(v) => f.debug_tuple("CopyMessageText").field(v).finish(),
            Self::ReplyToMessage(v) => f.debug_tuple("ReplyToMessage").field(v).finish(),
            Self::ToggleReaction { message_id, emoji } => f
                .debug_struct("ToggleReaction")
                .field("message_id", message_id)
                .field("emoji", emoji)
                .finish(),
            Self::OpenThread(v) => f.debug_tuple("OpenThread").field(v).finish(),
            Self::TogglePinMessage(v) => f.debug_tuple("TogglePinMessage").field(v).finish(),
            Self::ToggleSaveMessage(v) => f.debug_tuple("ToggleSaveMessage").field(v).finish(),
            Self::OpenEncryptionDetails => f.write_str("OpenEncryptionDetails"),
            Self::VerifySafetyNumber => f.write_str("VerifySafetyNumber"),
            Self::OpenPinnedMessages => f.write_str("OpenPinnedMessages"),
            Self::UnpinMessage(id) => f.debug_tuple("UnpinMessage").field(id).finish(),
            Self::OpenSavedMessages => f.write_str("OpenSavedMessages"),
            Self::OpenSavedMessage(_) => f.write_str("OpenSavedMessage"),
            Self::MoveSavedMessage(_) => f.write_str("MoveSavedMessage"),
            Self::RemoveSavedMessage(_) => f.write_str("RemoveSavedMessage"),
            Self::EditMessage {
                message_id,
                new_text,
            } => f
                .debug_struct("EditMessage")
                .field("message_id", message_id)
                .field("new_text", new_text)
                .finish(),
            Self::DeleteMessage(v) => f.debug_tuple("DeleteMessage").field(v).finish(),
            Self::VotePoll { poll_id, option_id } => f
                .debug_struct("VotePoll")
                .field("poll_id", poll_id)
                .field("option_id", option_id)
                .finish(),
            Self::LoadPicture(v) => f.debug_tuple("LoadPicture").field(v).finish(),
            Self::OpenAttachment(v) => f.debug_tuple("OpenAttachment").field(v).finish(),
            Self::TriggerAttachFiles => f.write_str("TriggerAttachFiles"),
            Self::TriggerVoiceNote => f.write_str("TriggerVoiceNote"),
            Self::OpenCreatePoll => f.write_str("OpenCreatePoll"),
            Self::ChatTool(v) => f.debug_tuple("ChatTool").field(v).finish(),
            Self::OpenEmojiPicker => f.write_str("OpenEmojiPicker"),
            Self::OpenLinkUrl(v) => f.debug_tuple("OpenLinkUrl").field(v).finish(),
            Self::LoadLinkPreview {
                tab_id,
                message_id,
                key,
            } => f
                .debug_struct("LoadLinkPreview")
                .field("tab_id", tab_id)
                .field("message_id", message_id)
                .field("key", key)
                .finish(),
            Self::JumpToSearchHit {
                channel_id,
                message_id,
            } => f
                .debug_struct("JumpToSearchHit")
                .field("channel_id", channel_id)
                .field("message_id", message_id)
                .finish(),
            Self::ApplyTheme(v) => f.debug_tuple("ApplyTheme").field(v).finish(),
            Self::SaveSettings(v) => f.debug_tuple("SaveSettings").field(v).finish(),
            Self::ReloadSettingsBaseline => f.write_str("ReloadSettingsBaseline"),
            Self::RunConnectionBenchmark => f.write_str("RunConnectionBenchmark"),
            Self::SetStartWithWindows(v) => f.debug_tuple("SetStartWithWindows").field(v).finish(),
            Self::PreviewGamingOverlay(v) => {
                f.debug_tuple("PreviewGamingOverlay").field(v).finish()
            }
            Self::SetHotkeyRecording(v) => f.debug_tuple("SetHotkeyRecording").field(v).finish(),
            Self::PickDownloadFolder => f.write_str("PickDownloadFolder"),
            Self::ExportIdentity => f.write_str("ExportIdentity"),
            Self::OpenIdentityBackupFolder => f.write_str("OpenIdentityBackupFolder"),
            Self::RestoreIdentityEncrypted => f.write_str("RestoreIdentityEncrypted"),
            Self::CreateIdentity(v) => f.debug_tuple("CreateIdentity").field(v).finish(),
            Self::SwitchIdentity(v) => f.debug_tuple("SwitchIdentity").field(v).finish(),
            Self::RenameIdentity { id, name } => f
                .debug_struct("RenameIdentity")
                .field("id", id)
                .field("name", name)
                .finish(),
            Self::DeleteIdentity {
                id,
                confirm_unexported,
            } => f
                .debug_struct("DeleteIdentity")
                .field("id", id)
                .field("confirm_unexported", confirm_unexported)
                .finish(),
            Self::SnoozeNotifications(v) => f.debug_tuple("SnoozeNotifications").field(v).finish(),
            Self::PreviewSoundCue { cue_id, volume_pct } => f
                .debug_struct("PreviewSoundCue")
                .field("cue_id", cue_id)
                .field("volume_pct", volume_pct)
                .finish(),
            Self::PreviewSpeechCue { locale, volume_pct } => f
                .debug_struct("PreviewSpeechCue")
                .field("locale", locale)
                .field("volume_pct", volume_pct)
                .finish(),
            Self::RevokeDevice(v) => f.debug_tuple("RevokeDevice").field(v).finish(),
            Self::RenameDevice { device_id, name } => f
                .debug_struct("RenameDevice")
                .field("device_id", device_id)
                .field("name", name)
                .finish(),
            Self::DeviceLink(v) => f.debug_tuple("DeviceLink").field(v).finish(),
            Self::CopyHistoryToDevice { device_id, days } => f
                .debug_struct("CopyHistoryToDevice")
                .field("device_id", device_id)
                .field("days", days)
                .finish(),
            Self::LoadAdminTab(v) => f.debug_tuple("LoadAdminTab").field(v).finish(),
            Self::Roles(v) => f.debug_tuple("Roles").field(v).finish(),
            Self::SaveRolePermissions {
                role_id,
                capabilities,
            } => f
                .debug_struct("SaveRolePermissions")
                .field("role_id", role_id)
                .field("capabilities", capabilities)
                .finish(),
            Self::RevokeBan(v) => f.debug_tuple("RevokeBan").field(v).finish(),
            Self::CreateWebhook { name } => {
                f.debug_struct("CreateWebhook").field("name", name).finish()
            }
            Self::RevokeWebhook(v) => f.debug_tuple("RevokeWebhook").field(v).finish(),
            Self::RegenerateChannelInvite {
                channel_id,
                access_kind,
            } => f
                .debug_struct("RegenerateChannelInvite")
                .field("channel_id", channel_id)
                .field("access_kind", access_kind)
                .finish(),
            Self::RevokeChannelInvite { channel_id } => f
                .debug_struct("RevokeChannelInvite")
                .field("channel_id", channel_id)
                .finish(),
            Self::CheckForUpdates => f.write_str("CheckForUpdates"),
            Self::StartUpdateDownload => f.write_str("StartUpdateDownload"),
            Self::CancelUpdateDownload => f.write_str("CancelUpdateDownload"),
            Self::RestartToApplyUpdate => f.write_str("RestartToApplyUpdate"),
            Self::DismissUpdater => f.write_str("DismissUpdater"),
            Self::DismissUpdateIntro => f.write_str("DismissUpdateIntro"),
            Self::ConfirmDialogResult { id, confirmed } => f
                .debug_struct("ConfirmDialogResult")
                .field("id", id)
                .field("confirmed", confirmed)
                .finish(),
            Self::DismissToast(v) => f.debug_tuple("DismissToast").field(v).finish(),
        }
    }
}
