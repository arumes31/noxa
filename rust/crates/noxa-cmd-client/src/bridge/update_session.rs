//! Keeps the user signed in across a restart into an update: the open server
//! tabs with their voice channel and mute, the viewed conversations and drafts.
//!
//! Keys and passwords travel only in the encrypted, short-lived envelope of the
//! updater's `ReconnectCoordinator`. Drafts can be larger than an environment
//! variable, so they wait in a file encrypted for this Windows user.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_client::app::tabs::{ConnectTabResult, SignedInTab};
use noxa_client::fs_util::write_private_file_atomic;
use noxa_client::identity::Identity;
use noxa_client::keyprotect::KeyProtector;
use noxa_client::runtime::media_control::set_audio_state;
use noxa_client::runtime::session_control::join_channel_acknowledged;
use noxa_client::{App, LoginPasswords};
use noxa_client_updater::{
    AudioPrivacyState, ConnectOutcome, Error, HandoverBeginFn, ReconnectBackend,
    RestoreConnectionResult, SecretProtector, UpdateIdentity, UpdateReconnectEnvelope,
};
use noxa_netproto::JoinChannel;
use noxa_ui::model::{
    AttachmentSource, ComposerDraft, ConversationKey, FailedSend, PendingAttachment,
};
use noxa_ui::{
    CenterViewMode, ComposerScope, ConnectSplashState, ReplyPreview, ServerTabState, ToastTone,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use zeroize::Zeroizing;

use super::events::{BridgeAsyncOutcome, BridgeEvent};
use super::helpers::current_unix_ms;
use super::reconnect::UpdateSession;
use super::voice_session::{Command, VoiceManager, lock};
use super::{ClientUiBridge, PendingConnectContext};

/// Belongs to the tab restored first, never to a sign-in from the form. Flagged
/// bookmarks count down from it.
const RESTORE_ATTEMPT: u64 = u64::MAX;
const OTHER_ATTEMPT: u64 = 0;
const VIEWS_FILE: &str = "update-drafts.bin";
/// The next version starts within the time the updater waits for it.
const LAST_CHANGES_TTL_MS: i64 = 120_000;
/// Drafts are otherwise kept in memory only, so they do not wait for ever.
const VIEWS_TTL_MS: i64 = Duration::from_secs(24 * 3600).as_millis() as i64;

/// Steps of a restoration that change the window.
#[derive(Debug)]
pub enum SessionOutcome {
    /// Shows whose sign-in is running, and fills the form in case it fails.
    SigningIn {
        attempt_id: u64,
        addr: String,
        nickname: String,
        display_name: String,
    },
    /// Mute of a restored tab, sent before it connects.
    Audio {
        tab_id: String,
        audio: AudioPrivacyState,
    },
    Notice {
        title: String,
        text: String,
    },
    /// Answered once no question about another sign-in is open.
    NextTurn(oneshot::Sender<()>),
}

/// Captures and restores the sign-ins of all tabs.
#[derive(Clone)]
pub struct ClientUpdateSession {
    app: Arc<App>,
    key_protector: Arc<dyn KeyProtector>,
    tx: mpsc::Sender<BridgeEvent>,
    /// Mute per tab at the time of the capture.
    audio: Arc<Mutex<HashMap<String, AudioPrivacyState>>>,
    voice: VoiceManager,
    /// Voice channel and mute per tab when the previous version closed.
    changed: Arc<Mutex<HashMap<String, (i64, AudioPrivacyState)>>>,
    /// Tabs to restore after the first one.
    others: Arc<Mutex<Vec<UpdateReconnectEnvelope>>>,
}

impl ClientUpdateSession {
    /// The tab to restore first and the others.
    fn captured_tabs(&self) -> Option<(SignedInTab, Vec<SignedInTab>)> {
        if !self.key_protector.available() {
            return None; // the next start shows the normal sign-in
        }
        let mut tabs = self.app.signed_in_tabs();
        if tabs.is_empty() {
            return None;
        }
        let first = tabs.iter().position(|tab| tab.active).unwrap_or(0);
        Some((tabs.remove(first), tabs))
    }

    fn envelope(&self, tab: &SignedInTab) -> Option<UpdateReconnectEnvelope> {
        let audio = lock(&self.audio)
            .get(&tab.tab_id)
            .copied()
            .unwrap_or(SILENT_UNKNOWN);
        let (id, passwords) = (tab.identity.as_ref()?, &tab.passwords);
        let (server, account, token) = &tab.resume_token;
        Some(UpdateReconnectEnvelope {
            version: 1,
            expires: 0,
            tab_id: tab.tab_id.clone(),
            addr: tab.addr.clone(),
            nickname: tab.nickname.clone(),
            display_name: tab.display_name.clone(),
            bookmark: tab.bookmark.clone(),
            channel_id: tab.channel_id,
            identity: UpdateIdentity {
                public_key: id.public_key.clone(),
                private_key: id.private_key.clone(),
                x25519_public: id.x25519_public.clone(),
                x25519_private: id.x25519_private.clone(),
                name: id.name.clone(),
                created_at: id.created_at,
                exported_at: id.exported_at,
                security_counter: id.security_counter,
                security_level: id.security_level,
                protection: id.protection.clone(),
            },
            passwords: noxa_client_updater::LoginPasswords {
                password: passwords.password.clone(),
                server_password: passwords.server_password.clone(),
            },
            muted: audio.muted,
            deafened: audio.deafened,
            muted_before_deafen: audio.muted_before_deafen,
            stream: None,
            resume_token: token.as_str().to_owned(),
            resume_scope: (!token.is_empty()).then(|| (server.clone(), account.clone())),
            others: Vec::new(),
        })
    }

    async fn send(&self, outcome: BridgeAsyncOutcome) {
        let _ = self.tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
    }

    async fn completed(&self, attempt_id: u64, addr: &str, nickname: &str, r: ConnectTabResult) {
        self.send(BridgeAsyncOutcome::ConnectCompleted {
            attempt_id,
            reconnect_tab_id: None,
            addr: addr.to_owned(),
            nickname: nickname.to_owned(),
            result: r,
        })
        .await;
    }

    async fn notice(&self, title: &str, text: String) {
        self.send(BridgeAsyncOutcome::Session(SessionOutcome::Notice {
            title: title.to_owned(),
            text,
        }))
        .await;
    }

    async fn tab_event(&self, name: &str, tab_id: &str) {
        let event = BridgeEvent::AppEvent {
            origin_tab_id: Some(tab_id.to_owned()),
            name: name.to_owned(),
            payload: tab_id.into(),
        };
        let _ = self.tx.send(event).await;
    }

    async fn signing_in(&self, attempt_id: u64, addr: &str, nickname: &str, display_name: &str) {
        self.send(BridgeAsyncOutcome::Session(SessionOutcome::SigningIn {
            attempt_id,
            addr: addr.to_owned(),
            nickname: nickname.to_owned(),
            display_name: display_name.to_owned(),
        }))
        .await;
    }

    /// Signs in and restores the mute, but joins no voice channel yet.
    async fn sign_in(&self, saved: &UpdateReconnectEnvelope) -> Result<String, String> {
        let (id, passwords) = (&saved.identity, &saved.passwords);
        let (server, account) = saved.resume_scope.clone().unwrap_or_default();
        let audio = AudioPrivacyState {
            muted: saved.muted || saved.deafened,
            deafened: saved.deafened,
            muted_before_deafen: saved.muted_before_deafen,
        };
        let place = self.tx.reserve().await.map_err(|e| e.to_string())?;
        // The server may put us in a channel at once, and the window may be too
        // late to say so: the microphone has to know before anything is sent.
        let prepare = |tab_id: &str| {
            self.voice.send(Command::Audio {
                tab: tab_id.to_owned(),
                muted: audio.muted,
                deafened: audio.deafened,
            });
            place.send(BridgeEvent::AsyncOutcome(BridgeAsyncOutcome::Session(
                SessionOutcome::Audio {
                    tab_id: tab_id.to_owned(),
                    audio,
                },
            )));
        };
        let tab = SignedInTab {
            tab_id: String::new(),
            addr: saved.addr.clone(),
            nickname: saved.nickname.clone(),
            display_name: saved.display_name.clone(),
            bookmark: saved.bookmark.clone(),
            channel_id: saved.channel_id,
            connected: false,
            // Never takes the view away from a tab the user opened meanwhile.
            active: false,
            identity: Some(Identity {
                public_key: id.public_key.clone(),
                private_key: id.private_key.clone(),
                x25519_public: id.x25519_public.clone(),
                x25519_private: id.x25519_private.clone(),
                name: id.name.clone(),
                created_at: id.created_at,
                exported_at: id.exported_at,
                security_counter: id.security_counter,
                security_level: id.security_level,
                protection: id.protection.clone(),
                needs_encryption_protection: false,
            }),
            passwords: LoginPasswords {
                password: passwords.password.clone(),
                server_password: passwords.server_password.clone(),
            },
            resume_token: (server, account, Zeroizing::new(saved.resume_token.clone())),
        };
        let result = self.app.connect_new_tab(tab, prepare).await;
        if !result.error.is_empty() {
            return Err(result.error);
        }
        let tab_id = result.tab_id;
        // Only the tab in view tells the server by itself.
        if audio.muted
            && let Some(cm) = self.app.tab_cm_by_id(&tab_id)
            && let Err(error) = set_audio_state(&cm, audio.muted, audio.deafened).await
        {
            tracing::warn!(%error, "could not restore the mute after the update");
        }
        Ok(tab_id)
    }

    /// Goes back to the channel, also in a tab that is not in view.
    async fn rejoin(&self, tab_id: &str, channel_id: i64) -> Option<String> {
        let cm = self.app.tab_cm_by_id(tab_id)?;
        let request = JoinChannel {
            channel_id,
            ..Default::default()
        };
        let joined = join_channel_acknowledged(&cm, request).await;
        let error = joined.err()?;
        Some(format!("Could not join the voice channel again: {error}"))
    }

    async fn finish(self, result: RestoreConnectionResult) {
        if !result.attempted {
            self.connect_flagged_bookmarks().await;
            return;
        }
        if let Some(error) = result.error {
            if result.addr.is_empty() {
                // Nothing usable was handed over: the normal sign-in stays.
                self.notice("Please sign in again", error).await;
            } else {
                let failed = ConnectTabResult {
                    error,
                    ..Default::default()
                };
                self.completed(RESTORE_ATTEMPT, &result.addr, &result.nick, failed)
                    .await;
            }
        } else if let Some(tab_id) = result.tab_id {
            let mut done = ConnectTabResult {
                tab_id,
                ..Default::default()
            };
            if result.reconnect {
                done.error = result.warning.clone().unwrap_or_default();
            }
            self.completed(RESTORE_ATTEMPT, &result.addr, &result.nick, done)
                .await;
            if let Some(warning) = result.warning.filter(|_| !result.reconnect) {
                self.notice(&result.addr, warning).await;
            }
        }
        let others = std::mem::take(&mut *lock(&self.others));
        for saved in others {
            match self.sign_in(&saved).await {
                Ok(tab_id) => {
                    let warning = if saved.channel_id > 0 {
                        self.rejoin(&tab_id, saved.channel_id).await
                    } else {
                        None
                    };
                    let done = ConnectTabResult {
                        tab_id,
                        ..Default::default()
                    };
                    let lost = (!self.is_connected(&done.tab_id)).then(|| done.tab_id.clone());
                    self.completed(OTHER_ATTEMPT, &saved.addr, &saved.nickname, done)
                        .await;
                    if let Some(tab_id) = lost {
                        // The window knows the tab only now. It connects it
                        // again, unless the server sent the user away.
                        if self.app.tab_sent_away(&tab_id) {
                            self.tab_event("tab_reconnect_disabled", &tab_id).await;
                        }
                        self.tab_event("tab_disconnected", &tab_id).await;
                        continue;
                    }
                    if let Some(warning) = warning {
                        self.notice(&saved.addr, warning).await;
                    }
                }
                Err(error) => {
                    self.notice(&format!("Could not sign in to {} again", saved.addr), error)
                        .await;
                }
            }
        }
    }

    /// Normal start: opens the bookmarks marked for it, as guest like the old
    /// client. A server that wants a password leaves the filled form.
    async fn connect_flagged_bookmarks(&self) {
        let bookmarks = self.app.get_settings().bookmarks;
        let flagged = bookmarks.iter().filter(|b| b.auto_connect);
        for (n, bookmark) in flagged.enumerate() {
            let (turn, my_turn) = oneshot::channel();
            self.send(BridgeAsyncOutcome::Session(SessionOutcome::NextTurn(turn)))
                .await;
            if my_turn.await.is_err() {
                return; // the client closes
            }
            let attempt_id = RESTORE_ATTEMPT - n as u64;
            let (addr, nickname) = (&bookmark.addr, &bookmark.nickname);
            self.signing_in(attempt_id, addr, nickname, &bookmark.nickname_override)
                .await;
            let result = self
                .app
                .connect_named_bookmark_tab_with_id(
                    &bookmark.name,
                    addr,
                    nickname,
                    &bookmark.nickname_override,
                    "",
                    "",
                )
                .await;
            self.completed(attempt_id, addr, nickname, result).await;
        }
    }
}

/// A tab the capture knows no mute for comes back muted.
const SILENT_UNKNOWN: AudioPrivacyState = AudioPrivacyState {
    muted: true,
    deafened: false,
    muted_before_deafen: true,
};

impl SecretProtector for ClientUpdateSession {
    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, Error> {
        self.key_protector
            .protect(plaintext)
            .map_err(|e| Error::msg(e.to_string()))
    }

    fn unprotect(&self, ciphertext: &[u8]) -> Result<Vec<u8>, Error> {
        self.key_protector
            .unprotect(ciphertext)
            .map(|mut plain| std::mem::take(&mut *plain))
            .map_err(|e| Error::msg(e.to_string()))
    }
}

impl UpdateSession for ClientUpdateSession {
    fn backend(&self) -> &dyn ReconnectBackend {
        self
    }

    fn protector(&self) -> &dyn SecretProtector {
        self
    }

    fn restored(&self, result: RestoreConnectionResult) {
        tokio::spawn(self.clone().finish(result));
    }

    fn capture_audio(&self, tabs: HashMap<String, AudioPrivacyState>) {
        *lock(&self.audio) = tabs;
    }

    fn changed_since_capture(&self, tabs: HashMap<String, (i64, AudioPrivacyState)>) {
        *lock(&self.changed) = tabs;
    }
}

impl ReconnectBackend for ClientUpdateSession {
    fn snapshot_active_connection(&self) -> Option<(UpdateReconnectEnvelope, String)> {
        let (first, others) = self.captured_tabs()?;
        let mut saved = self.envelope(&first)?;
        saved.others = others.iter().filter_map(|tab| self.envelope(tab)).collect();
        // The session ID is only for the live handover, which this client declines.
        Some((saved, String::new()))
    }

    fn refresh(&self, saved: &mut UpdateReconnectEnvelope) {
        let changed = lock(&self.changed);
        let mut others = std::mem::take(&mut saved.others);
        for tab in others.iter_mut().chain([&mut *saved]) {
            if let Some((channel_id, audio)) = changed.get(&tab.tab_id) {
                tab.channel_id = *channel_id;
                tab.muted = audio.muted || audio.deafened;
                tab.deafened = audio.deafened;
                tab.muted_before_deafen = audio.muted_before_deafen;
            }
        }
        saved.others = others;
    }

    fn tab_count(&self) -> usize {
        self.app.list_tabs().len()
    }

    fn emit_restoring(&self, privacy: AudioPrivacyState) {
        self.app.set_muted(privacy.muted || privacy.deafened);
    }

    fn connect<'a>(
        &'a self,
        saved: &'a UpdateReconnectEnvelope,
        _on_handover_begin: Option<HandoverBeginFn>,
    ) -> Pin<Box<dyn Future<Output = ConnectOutcome> + Send + 'a>> {
        Box::pin(async move {
            lock(&self.others).clone_from(&saved.others);
            let name = &saved.display_name;
            self.signing_in(RESTORE_ATTEMPT, &saved.addr, &saved.nickname, name)
                .await;
            let (tab_id, failure) = match self.sign_in(saved).await {
                Ok(tab_id) => (tab_id, None),
                Err(error) => (String::new(), Some(error)),
            };
            ConnectOutcome {
                connected: self.is_connected(&tab_id),
                tab_id,
                client_id: String::new(),
                failure,
                handover_committed: false,
            }
        })
    }

    fn join_channel<'a>(
        &'a self,
        tab_id: &'a str,
        channel_id: i64,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(self.rejoin(tab_id, channel_id))
    }

    fn is_connected(&self, tab_id: &str) -> bool {
        self.app
            .tab_cm_by_id(tab_id)
            .is_some_and(|cm| cm.connected())
    }

    fn can_activate_restored_tab(&self, tab_id: &str) -> bool {
        self.app.tab_cm_by_id(tab_id).is_some()
    }

    fn activate_restored_tab(
        &self,
        _tab_id: &str,
        _saved: &UpdateReconnectEnvelope,
        _connected: bool,
    ) -> bool {
        true // selected and recorded while connecting
    }

    fn close_tab(&self, tab_id: &str) {
        if self.app.tab_cm_by_id(tab_id).is_none() {
            return;
        }
        let (app, tab_id) = (Arc::clone(&self.app), tab_id.to_owned());
        tokio::spawn(async move { app.disconnect_tab(&tab_id).await });
    }

    // The bridge already sees it in the server's own events.
    fn emit_voice_restored(&self, _tab_id: &str, _client_id: &str, _channel_id: i64) {}

    fn emit_disconnected(&self, tab_id: &str) {
        let (session, tab_id) = (self.clone(), tab_id.to_owned());
        tokio::spawn(async move { session.tab_event("tab_disconnected", &tab_id).await });
    }
}

/// What a tab showed and what was typed in it.
#[derive(Serialize, Deserialize)]
pub(super) struct SavedView {
    addr: String,
    unique_id: String,
    /// Tab in the previous version, with its voice channel and mute.
    tab_id: String,
    voice_channel_id: i64,
    audio: Option<AudioPrivacyState>,
    saved_at_ms: i64,
    channel_id: i64,
    scope: ComposerScope,
    /// Direct message or private group in view.
    direct: Option<String>,
    drafts: Vec<SavedDraft>,
}

#[derive(Serialize, Deserialize)]
struct SavedDraft {
    conversation: ConversationKey,
    text: String,
    reply_to: Option<ReplyPreview>,
    editing: Option<(u64, String)>,
    /// Text and reason of messages that could not be sent.
    failed: Vec<(String, String)>,
    attachments: Vec<SavedAttachment>,
}

#[derive(Serialize, Deserialize)]
struct SavedAttachment {
    name: String,
    size_bytes: u64,
    path: Option<std::path::PathBuf>,
    /// Base64 of a pasted image.
    bytes: Option<String>,
}

impl SavedDraft {
    fn new(conversation: ConversationKey, draft: ComposerDraft) -> Self {
        // Direct messages get new local numbers in the next process.
        let numbered = !matches!(conversation, ConversationKey::Direct(_));
        Self {
            conversation,
            // While the arrow keys show an older text, the unsent one waits aside.
            text: match draft.recall {
                Some((_, unsent)) if !unsent.is_empty() => unsent,
                _ => draft.text,
            },
            reply_to: draft.reply_to.filter(|_| numbered),
            editing: draft.editing.filter(|_| numbered),
            failed: draft
                .failed_sends
                .into_iter()
                .map(|f| (f.text, f.error))
                .collect(),
            attachments: draft
                .attachments
                .into_iter()
                .map(|a| {
                    let (path, bytes) = match a.source {
                        AttachmentSource::Path(path) => (Some(path), None),
                        AttachmentSource::Bytes(raw) => (None, Some(STANDARD.encode(raw))),
                    };
                    SavedAttachment {
                        name: a.name,
                        size_bytes: a.size_bytes,
                        path,
                        bytes,
                    }
                })
                .collect(),
        }
    }

    fn into_draft(self) -> (ConversationKey, ComposerDraft) {
        let mut draft = ComposerDraft {
            text: self.text,
            reply_to: self.reply_to,
            editing: self.editing,
            ..Default::default()
        };
        draft.failed_sends = self
            .failed
            .into_iter()
            .map(|(text, error)| FailedSend {
                text,
                reply_to: None,
                error,
            })
            .collect();
        for file in self.attachments {
            let source = match (file.path, file.bytes) {
                (Some(path), _) => AttachmentSource::Path(path),
                (None, Some(b64)) => match STANDARD.decode(b64) {
                    Ok(raw) => AttachmentSource::Bytes(raw.into()),
                    Err(_) => continue,
                },
                _ => continue,
            };
            draft.attachments.push(PendingAttachment {
                id: u64::MAX - draft.attachments.len() as u64,
                name: file.name,
                size_bytes: file.size_bytes,
                source,
            });
        }
        (self.conversation, draft)
    }
}

/// Puts the composer content of the visible conversation to the other drafts.
fn park_composer(srv: &mut ServerTabState) {
    srv.sync_composer();
    srv.center_mode = CenterViewMode::DirectMessages;
    srv.active_dm_id = None;
    srv.sync_composer();
}

impl ClientUiBridge {
    /// Keeps the user signed in across updates. Call it once, right after the
    /// bridge is built.
    pub fn keep_session_across_updates(&mut self, key_protector: Arc<dyn KeyProtector>) {
        let session = ClientUpdateSession {
            app: Arc::clone(&self.app),
            key_protector,
            tx: self.event_tx.clone(),
            audio: Arc::default(),
            voice: self.voice.clone(),
            changed: Arc::default(),
            others: Arc::default(),
        };
        self.set_update_session(Arc::new(session));
    }

    /// Mute of every open tab.
    pub(super) fn audio_by_tab(&self) -> HashMap<String, AudioPrivacyState> {
        self.ui_state
            .servers
            .iter()
            .map(|srv| {
                let (muted, deafened) = srv.active_call.as_ref().map_or_else(
                    || {
                        self.tab_muted_fallback
                            .get(&srv.tab_id)
                            .copied()
                            .unwrap_or_default()
                    },
                    |call| (call.mic_muted, call.deafened),
                );
                let before = self.pre_deafen_muted.get(&srv.tab_id).copied();
                let audio = AudioPrivacyState {
                    muted,
                    deafened,
                    muted_before_deafen: before.unwrap_or(muted),
                };
                (srv.tab_id.clone(), audio)
            })
            .collect()
    }

    fn own_unique_id(&self, tab_id: &str) -> String {
        self.app
            .tab_cm_by_id(tab_id)
            .map(|cm| cm.session_snapshot().unique_id)
            .unwrap_or_default()
    }

    /// Writes views and drafts of all tabs for the next start.
    pub(super) fn save_update_views(&self) -> Result<(), String> {
        let mut views: Vec<SavedView> = Vec::new();
        let audio = self.audio_by_tab();
        let tabs = self.app.signed_in_tabs();
        for srv in &self.ui_state.servers {
            let unique_id = self.own_unique_id(&srv.tab_id);
            if unique_id.is_empty() {
                continue;
            }
            let direct = (srv.center_mode == CenterViewMode::DirectMessages)
                .then(|| srv.active_dm_id.clone())
                .flatten();
            let (channel_id, scope) = (srv.active_channel_id, srv.composer_scope);
            let signed_in = tabs.iter().find(|tab| tab.tab_id == srv.tab_id);
            let mut srv = srv.clone();
            park_composer(&mut srv);
            views.push(SavedView {
                addr: srv.addr.clone(),
                unique_id,
                tab_id: srv.tab_id.clone(),
                voice_channel_id: signed_in.map_or(0, |tab| tab.channel_id),
                audio: signed_in.and_then(|tab| audio.get(&tab.tab_id).copied()),
                saved_at_ms: current_unix_ms(),
                channel_id,
                scope,
                direct,
                drafts: srv
                    .drafts
                    .drain()
                    .filter(|(key, _)| *key != ConversationKey::Nowhere)
                    .map(|(key, draft)| SavedDraft::new(key, draft))
                    .collect(),
            });
        }
        let waiting = self.update_views.iter().filter(|old| {
            !views
                .iter()
                .any(|v| v.addr == old.addr && v.unique_id == old.unique_id)
        });
        let all: Vec<&SavedView> = views.iter().chain(waiting).collect();
        let result = self.write_update_views(&all);
        if all.iter().all(|view| view.drafts.is_empty()) {
            // Only the selected channel and the last changes would be lost.
            if let Err(error) = result {
                tracing::warn!(%error, "the view is not handed to the next version");
            }
            return Ok(());
        }
        result.map_err(|e| format!("Your unsent messages could not be kept: {e}"))
    }

    /// Taken only once: a view that keeps waiting for its sign-in must not
    /// unmute a tab of a later start, which may have the same number.
    pub(super) fn take_last_audio_and_channels(
        &mut self,
    ) -> HashMap<String, (i64, AudioPrivacyState)> {
        let now = current_unix_ms();
        let views = self.update_views.iter_mut();
        views
            .filter_map(|v| {
                let audio = v.audio.take()?;
                Some((v, audio))
            })
            .filter(|(v, _)| now - v.saved_at_ms < LAST_CHANGES_TTL_MS)
            .map(|(v, audio)| (v.tab_id.clone(), (v.voice_channel_id, audio)))
            .collect()
    }

    /// Brings the file back to what still waits for its sign-in.
    pub(super) fn reset_update_views(&self) {
        if let Err(error) = self.write_update_views(&self.update_views.iter().collect::<Vec<_>>()) {
            tracing::warn!(%error, "could not update the saved drafts");
        }
    }

    fn write_update_views(&self, views: &[&SavedView]) -> Result<(), String> {
        let Some(session) = &self.update_session else {
            return Ok(());
        };
        let path = self.app.config_dir()?.join(VIEWS_FILE);
        if views.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            };
        }
        let plain = Zeroizing::new(serde_json::to_vec(views).map_err(|e| e.to_string())?);
        let raw = session
            .protector()
            .protect(&plain)
            .map_err(|e| e.to_string())?;
        write_private_file_atomic(&path, &raw).map_err(|e| e.to_string())
    }

    pub(super) fn read_update_views(&self, protector: &dyn SecretProtector) -> Vec<SavedView> {
        let Some(raw) = self
            .app
            .config_dir()
            .ok()
            .and_then(|dir| std::fs::read(dir.join(VIEWS_FILE)).ok())
        else {
            return Vec::new();
        };
        let views: Result<Vec<SavedView>, String> = protector
            .unprotect(&raw)
            .map_err(|e| e.to_string())
            .and_then(|plain| {
                serde_json::from_slice(&Zeroizing::new(plain)).map_err(|e| e.to_string())
            });
        let mut views = views.unwrap_or_else(|error| {
            tracing::warn!(%error, "the drafts saved before the update cannot be read");
            Vec::new()
        });
        let now = current_unix_ms();
        views.retain(|v| (0..VIEWS_TTL_MS).contains(&(now - v.saved_at_ms)));
        views
    }

    /// Shows the conversation and drafts of before the update in a tab that has
    /// just signed in.
    pub(super) fn restore_update_view(&mut self, tab_id: &str) {
        if self.update_views.is_empty() {
            return;
        }
        let unique_id = self.own_unique_id(tab_id);
        let dm_supported = self.dm_e2ee_supported;
        let Some(srv) = self
            .ui_state
            .servers
            .iter_mut()
            .find(|s| s.tab_id == tab_id)
        else {
            return;
        };
        let Some(pos) = self
            .update_views
            .iter()
            .position(|v| v.addr == srv.addr && v.unique_id == unique_id)
        else {
            return;
        };
        let view = self.update_views.remove(pos);
        let before = (srv.center_mode, srv.active_dm_id.clone());
        park_composer(srv);
        (srv.center_mode, srv.active_dm_id) = before;
        for draft in view.drafts {
            let (key, draft) = draft.into_draft();
            srv.drafts.entry(key).or_insert(draft); // newer text wins
        }
        // A tab that is not in view gets its channels when it is selected.
        if srv.channels.is_empty() || srv.channels.iter().any(|c| c.id == view.channel_id) {
            srv.active_channel_id = view.channel_id;
        }
        let direct = view.direct.filter(|_| dm_supported);
        if direct.is_some() {
            srv.center_mode = CenterViewMode::DirectMessages;
            srv.composer_scope = ComposerScope::Direct;
            srv.active_dm_id.clone_from(&direct);
        } else if view.scope != ComposerScope::Direct {
            srv.composer_scope = view.scope;
        }
        srv.sync_composer();
        let channel_id = srv.active_channel_id;
        self.refresh_active_server_messages();
        if channel_id > 0 {
            self.ensure_channel_history_loaded(tab_id, channel_id);
        }
        self.reset_update_views();
    }

    /// Lets the next automatic sign-in go on. It would take the form away from
    /// a question about the certificate or the rules of another server.
    pub(super) fn poll_waiting_sign_in(&mut self) {
        let login = &self.ui_state.login;
        if self.pending_connect.is_none()
            && login.tofu_prompt.is_none()
            && login.rules_prompt.is_none()
            && let Some(turn) = self.waiting_sign_in.take()
        {
            let _ = turn.send(());
        }
    }

    pub(super) fn outcome_session(&mut self, outcome: SessionOutcome) {
        match outcome {
            SessionOutcome::SigningIn {
                attempt_id,
                addr,
                nickname,
                display_name,
            } => {
                if self.pending_connect.is_some() {
                    return; // the user is already signing in by hand
                }
                let german = self
                    .ui_state
                    .settings_draft
                    .settings
                    .speech_language
                    .eq_ignore_ascii_case("de");
                self.ui_state.connect_splash =
                    Some(ConnectSplashState::start(&addr, german, attempt_id));
                let login = &mut self.ui_state.login;
                login.connecting = true;
                login.addr.clone_from(&addr);
                login.nickname.clone_from(&nickname);
                login.display_name.clone_from(&display_name);
                self.pending_connect = Some(PendingConnectContext {
                    attempt_id,
                    reconnect_tab_id: None,
                    addr,
                    nickname,
                    display_name,
                    password: Zeroizing::default(),
                    server_password: Zeroizing::default(),
                    remember_password: false,
                    guest_mode: false,
                });
            }
            SessionOutcome::Audio { tab_id, audio } => {
                if audio.deafened {
                    self.pre_deafen_muted
                        .insert(tab_id.clone(), audio.muted_before_deafen);
                }
                self.choose_audio(tab_id, audio.muted, audio.deafened);
                self.sync_voice_controllers();
            }
            SessionOutcome::Notice { title, text } => {
                self.push_toast(&title, &text, ToastTone::Warn);
            }
            SessionOutcome::NextTurn(turn) => self.waiting_sign_in = Some(turn),
        }
    }
}
