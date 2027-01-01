//! Bridge event types, async outcomes, and the `App` event sink.

use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use noxa_authorization::Role;
use noxa_client::app::{App, ConnectTabResult, DeviceList};
use noxa_client::desktop::{HotkeyEvent, NativeToastActivation};
use noxa_client::e2ee::{DmEntry, DmPeer};
use noxa_client::ratchet::RatchetRecord;
use noxa_client::runtime::EventSink;
use noxa_client_updater::UpdateInfo;
use noxa_netproto::{
    AuditLogResponse, BanListResponse, ChannelInviteResult, ChatHistoryResponse,
    ClientInfoResponse, ConversationResult, DeviceInfo, MemberVoiceState, PollState,
    RoleChannelResult, RoleChannelState, RoleState, ServerInfoResponse, SpokenNameData,
    WebhookResult,
};
use noxa_ui::{ActiveCallState, ConversationKey, ReplyPreview, UpdaterPhase};
use serde_json::Value;
use tokio::sync::mpsc;

use super::channel_access::ChannelAccessOutcome;
use super::cues::NameRequest;
use super::own_status::StatusChange;
use super::share_picker::ShareSources;
use super::tabs::extract_payload_tab_id;
use super::voice_session::VoiceManager;

/// High-bit namespace base for locally decrypted Olm ratchet messages so their
/// UI IDs never collide with positive 63-bit server channel message IDs.
pub const LOCAL_RATCHET_MSG_ID_BASE: u64 = 1u64 << 63;

/// Disjoint high-bit namespace base for persisted `.vcxdm` DM history messages
/// so their UI IDs never collide with server IDs or live Olm ratchet IDs.
pub(super) const LOCAL_DM_HISTORY_MSG_ID_BASE: u64 = LOCAL_RATCHET_MSG_ID_BASE | (1u64 << 62);

/// 62-bit sequence mask shared by `LOCAL_RATCHET_MSG_ID_BASE` and
/// `LOCAL_DM_HISTORY_MSG_ID_BASE`.
pub(super) const LOCAL_MSG_ID_SEQ_MASK: u64 = (1u64 << 62) - 1;

/// Bounded capacity of the bridge event queue (`App`, desktop controllers, and
/// async worker completions) and maximum events drained per frame.
pub const BRIDGE_EVENT_CHANNEL_CAPACITY: usize = 4096;

/// Locally decrypted Olm Double Ratchet event delivered over the dedicated
/// lossless in-process channel from [`HostE2eeHooks`] to [`ClientUiBridge`].
#[derive(Debug)]
pub struct LocalRatchetBridgeEvent {
    pub tab_id: String,
    pub record: Box<RatchetRecord>,
    pub is_new: bool,
}

/// Events queued from `noxa-client`, desktop controllers, and async worker tasks
/// into [`ClientUiBridge`].
pub enum BridgeEvent {
    /// Raw event emitted by `noxa-client::App` / `ConnManager` via `EventSink`,
    /// tagged with the originating `tab_id` captured at emit time.
    AppEvent {
        origin_tab_id: Option<String>,
        name: String,
        payload: Value,
    },
    /// Global hotkey event from [`HotkeyManager`].
    Hotkey(HotkeyEvent),
    /// Native OS toast notification activation from [`NativeToastManager`].
    ToastActivation(NativeToastActivation),
    /// System tray menu command from [`BridgeTrayBackend`].
    TrayCommand {
        event: String,
        payload: Option<String>,
    },
    /// Locally decrypted Olm Double Ratchet record emitted directly from
    /// [`HostE2eeHooks`] over the trusted in-process channel (never from
    /// untrusted server `MSG_EVENT` frames).
    LocalRatchetMessage {
        tab_id: String,
        record: Box<RatchetRecord>,
        is_new: bool,
    },
    /// Completion of an async action dispatched by [`ClientUiBridge`].
    AsyncOutcome(BridgeAsyncOutcome),
}

impl fmt::Debug for BridgeEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AppEvent {
                origin_tab_id,
                name,
                ..
            } => f
                .debug_struct("AppEvent")
                .field("origin_tab_id", origin_tab_id)
                .field("name", name)
                .finish_non_exhaustive(),
            Self::Hotkey(ev) => f.debug_tuple("Hotkey").field(ev).finish(),
            Self::ToastActivation(act) => f.debug_tuple("ToastActivation").field(act).finish(),
            Self::TrayCommand { event, payload } => f
                .debug_struct("TrayCommand")
                .field("event", event)
                .field("payload", payload)
                .finish(),
            Self::LocalRatchetMessage {
                tab_id,
                record,
                is_new,
            } => f
                .debug_struct("LocalRatchetMessage")
                .field("tab_id", tab_id)
                .field("key", &record.key)
                .field("is_new", is_new)
                .finish_non_exhaustive(),
            Self::AsyncOutcome(out) => f.debug_tuple("AsyncOutcome").field(out).finish(),
        }
    }
}

/// Async task completions routed back onto the UI thread.
#[derive(Debug)]
pub enum BridgeAsyncOutcome {
    /// Composer tools and attachments.
    Chat(super::chat_tools::ChatOutcome),
    /// Sign-ins restored after an update.
    Session(super::update_session::SessionOutcome),
    ConnectCompleted {
        attempt_id: u64,
        reconnect_tab_id: Option<String>,
        addr: String,
        nickname: String,
        result: ConnectTabResult,
    },
    SendMessageFailed {
        tab_id: String,
        send_seq: u64,
        /// Conversation the text was written in; it returns there.
        conversation: ConversationKey,
        text: String,
        reply_to: Option<ReplyPreview>,
        error: String,
        /// The outbox keeps it, as it may have arrived.
        in_outbox: bool,
    },
    SendMessageSucceeded {
        tab_id: String,
        send_seq: u64,
    },
    JoinVoiceSucceeded {
        tab_id: String,
        channel_id: i64,
        voice_seq: u64,
    },
    JoinVoiceFailed {
        tab_id: String,
        channel_id: i64,
        prev_voice_channel_id: i64,
        prev_active_call: Option<Box<ActiveCallState>>,
        voice_seq: u64,
        error: String,
    },
    RulesAcceptResult {
        tab_id: String,
        version: String,
        result: Result<(), String>,
    },
    RoleStateLoaded {
        tab_id: String,
        result: Result<RoleState, String>,
    },
    RoleUpdateCompleted {
        tab_id: String,
        role_id: String,
        updated_role: Role,
        previous_capabilities: Vec<(String, bool)>,
        result: Result<i64, String>,
    },
    LinkPreviewLoaded {
        tab_id: String,
        key: noxa_ui::PreviewKey,
        result: Result<super::previews::LoadedPreview, String>,
    },
    MutationNotice {
        title: String,
        result: Result<String, String>,
    },
    UpdateCheckCompleted {
        seq: u64,
        result: Result<UpdateInfo, String>,
        quiet: bool,
    },
    UpdateDownloadProgress {
        downloaded: u64,
        total: u64,
        speed_bps: u64,
        phase: UpdaterPhase,
        patch: bool,
    },
    UpdatePhaseChanged {
        phase: UpdaterPhase,
    },
    UpdateDownloadCompleted {
        result: Result<(), String>,
    },
    UpdateApplyFailed {
        error: String,
    },
    BenchmarkCompleted {
        summary: String,
    },
    DevicesLoaded {
        tab_id: String,
        result: Result<DeviceList, String>,
    },
    DeviceConfirmCompleted {
        tab_id: String,
        /// The device with the keys that were signed.
        device: Box<DeviceInfo>,
        result: Result<(), String>,
        /// The list as loaded after the answer.
        devices: Result<DeviceList, String>,
    },
    DeviceLink(super::device_link::DeviceLinkOutcome),
    /// What a recovery of secure messaging did, or why it did not.
    SecureRecovery(Result<&'static str, String>),
    /// Parts of a history copy that were sent, and all of them.
    HistoryCopyProgress {
        device_id: String,
        sent: usize,
        total: usize,
    },
    /// How many messages a device got, or why it did not get all of them.
    HistoryCopied {
        name: String,
        result: Result<usize, String>,
    },
    /// The name that the server keeps for the device, or why it keeps the old one.
    DeviceRenamed {
        tab_id: String,
        device_id: String,
        result: Result<String, String>,
    },
    DeviceRevokeCompleted {
        tab_id: String,
        device_id: String,
        result: Result<(), String>,
    },
    IdentityExportCompleted {
        result: Result<PathBuf, String>,
    },
    MultiDeviceDmDecrypted {
        tab_id: String,
        payload: Value,
        result: Result<String, String>,
    },
    ChannelHistoryLoaded {
        tab_id: String,
        channel_id: i64,
        before_id: i64,
        result: Result<ChatHistoryResponse, String>,
    },
    LocalDmHistoryLoaded {
        revision: u64,
        tab_id: String,
        result: Result<Vec<(DmPeer, Vec<DmEntry>)>, String>,
    },
    ConversationsLoaded {
        tab_id: String,
        result: Result<ConversationResult, String>,
    },
    ConversationHistoryLoaded {
        tab_id: String,
        conversation_id: String,
        before_id: i64,
        result: Result<ConversationResult, String>,
    },
    ScreenShareSourcesLoaded {
        scan_gen: u64,
        found: Box<ShareSources>,
    },
    ReconnectTimerFired {
        tab_id: String,
        attempt: u32,
    },
    BansLoaded {
        tab_id: String,
        result: Result<BanListResponse, String>,
    },
    AuditLogLoaded {
        tab_id: String,
        result: Result<AuditLogResponse, String>,
    },
    WebhookCreated {
        tab_id: String,
        name: String,
        result: Result<WebhookResult, String>,
    },
    WebhooksLoaded {
        tab_id: String,
        channel_id: i64,
        result: Result<WebhookResult, String>,
    },
    ChannelInviteLoaded {
        tab_id: String,
        channel_id: i64,
        notify_on_success: bool,
        result: Result<ChannelInviteResult, String>,
    },
    BanRevoked {
        tab_id: String,
        ban_id: String,
        result: Result<String, String>,
    },
    WebhookRevoked {
        tab_id: String,
        hook_id: String,
        result: Result<String, String>,
    },
    InviteResolved {
        tab_id: String,
        result: Result<bool, String>,
    },
    ChannelFormLoaded {
        seq: u64,
        result: Result<Box<RoleChannelState>, String>,
    },
    Roles(super::roles::RolesOutcome),
    ChannelAccess {
        serial: u64,
        outcome: ChannelAccessOutcome,
    },
    ChannelFormSaved {
        seq: u64,
        tab_id: String,
        name: String,
        created: bool,
        result: Result<RoleChannelResult, String>,
    },
    ChannelDeleted {
        tab_id: String,
        new_revision: Option<i64>,
        result: Result<String, String>,
    },
    AvatarLoaded {
        tab_id: String,
        unique_id: String,
        image: Vec<u8>,
    },
    /// The granted folder from the settings page; `None` when cancelled.
    DownloadFolderPicked {
        request: u64,
        picked: Result<Option<std::path::PathBuf>, String>,
    },
    ReadReceiptSent {
        tab_id: String,
        peer: String,
        sent: bool,
    },
    GroupReadSent {
        tab_id: String,
        id: String,
        accepted: Option<i64>,
    },
    GroupNewsLoaded {
        tab_id: String,
        group: Box<noxa_netproto::Conversation>,
        messages: Vec<noxa_netproto::ConversationMessage>,
        message_id: i64,
        invitation: bool,
        removals: u32,
    },
    DiscussionNewsLoaded {
        tab_id: String,
        channel_id: i64,
        thread_id: i64,
        title: Option<String>,
    },
    StatusSet {
        tab_id: String,
        status: String,
        change: StatusChange,
        result: Result<(), String>,
    },
    SpokenNameLoaded {
        request: NameRequest,
        result: Result<SpokenNameData, String>,
    },
    PollLoaded {
        tab_id: String,
        message_id: u64,
        result: Result<PollState, String>,
    },
    ServerInfoLoaded {
        tab_id: String,
        seq: u64,
        server: Result<Box<ServerInfoResponse>, String>,
        self_info: Option<Result<Box<ClientInfoResponse>, String>>,
    },
    ClientInfoLoaded {
        tab_id: String,
        client_id: String,
        seq: u64,
        result: Result<Box<ClientInfoResponse>, String>,
    },
    InspectedMemberInfoLoaded {
        tab_id: String,
        client_id: String,
        seq: u64,
        result: Result<Box<ClientInfoResponse>, String>,
    },
    MemberVoiceUpdated {
        tab_id: String,
        title: String,
        success_msg: String,
        result: Result<MemberVoiceState, String>,
    },
}

/// `noxa_client::runtime::EventSink` forwarding every `App` / `ConnManager` event
/// into the bridge's bounded `mpsc` queue, capturing originating tab identity,
/// waking any attached `egui::Context` repaint loop, and flagging queue overflows
/// for authoritative UI resync.
pub struct BridgeEventSink {
    tx: mpsc::Sender<BridgeEvent>,
    overflowed: Arc<AtomicBool>,
    app: Mutex<Weak<App>>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
    voice: Mutex<Option<VoiceManager>>,
}

impl BridgeEventSink {
    #[must_use]
    pub fn new(tx: mpsc::Sender<BridgeEvent>) -> Self {
        Self::with_overflow_flag(tx, Arc::new(AtomicBool::new(false)))
    }

    #[must_use]
    pub fn with_overflow_flag(tx: mpsc::Sender<BridgeEvent>, overflowed: Arc<AtomicBool>) -> Self {
        Self::with_overflow_and_waker(tx, overflowed, Arc::new(Mutex::new(None)))
    }

    #[must_use]
    pub fn with_overflow_and_waker(
        tx: mpsc::Sender<BridgeEvent>,
        overflowed: Arc<AtomicBool>,
        repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
    ) -> Self {
        Self {
            tx,
            overflowed,
            app: Mutex::new(Weak::new()),
            repaint_ctx,
            voice: Mutex::new(None),
        }
    }

    /// Media events go to the voice session directly: the UI queue can
    /// overflow, and it waits for the next frame.
    pub(super) fn attach_voice(&self, voice: VoiceManager) {
        *self.voice.lock().unwrap_or_else(|e| e.into_inner()) = Some(voice);
    }

    /// Binds `app` so [`EventSink::emit`] captures the active tab's identity at
    /// emit time even when an event payload does not carry `tab_id`.
    pub fn bind_app(&self, app: &Arc<App>) {
        *self.app.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(app);
    }

    /// Returns the shared overflow indicator flag set whenever `try_send`
    /// encounters a full bounded queue.
    #[must_use]
    pub fn overflow_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.overflowed)
    }

    fn resolve_origin_tab_id(&self, payload: &Value) -> Option<String> {
        if let Some(tid) = extract_payload_tab_id(payload) {
            return Some(tid);
        }
        let app = self
            .app
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()?;
        if let Some(cm) = app.cm_load() {
            let tid = cm.tab_id();
            if !tid.is_empty() {
                return Some(tid.to_owned());
            }
        }
        app.list_tabs().into_iter().find(|t| t.active).map(|t| t.id)
    }
}

impl EventSink for BridgeEventSink {
    fn emit(&self, name: &str, payload: Value) {
        let origin_tab_id = self.resolve_origin_tab_id(&payload);
        if let Some(voice) = &*self.voice.lock().unwrap_or_else(|e| e.into_inner()) {
            voice.app_event(origin_tab_id.as_deref(), name, &payload);
        }
        match self.tx.try_send(BridgeEvent::AppEvent {
            origin_tab_id,
            name: name.to_owned(),
            payload,
        }) {
            Ok(()) => wake_repaint(&self.repaint_ctx),
            Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.overflowed.store(true, Ordering::Release);
                wake_repaint(&self.repaint_ctx);
            }
        }
    }
}

pub(super) fn wake_repaint(repaint_ctx: &Mutex<Option<egui::Context>>) {
    if let Some(ctx) = repaint_ctx
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        ctx.request_repaint();
    }
}
