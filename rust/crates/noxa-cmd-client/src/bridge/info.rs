//! Server Information (`#161`), Member Connection Info (`#152`), and local user notes.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use noxa_netproto::{ClientInfoResponse, ServerInfoResponse, ServerOverview, VoiceDiagnostics};
use noxa_ui::{
    ClientInfoDialogState, ClientVoiceStatsView, DialogState, ServerInfoDialogState,
    ServerOverviewView, ServerTrafficSummaryView, ToastTone, TrafficCountsView, VoiceUiState,
    sanitize_display_text,
};

use super::ClientUiBridge;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};

const DIALOG_POLL_INTERVAL: Duration = Duration::from_secs(2);
const INSPECTOR_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Per-bridge polling/sequence state for `ServerInfo`, `ClientInfo`, and the member inspector.
#[derive(Debug, Default)]
pub(super) struct InfoPollState {
    server_seq: u64,
    server_in_flight: bool,
    server_last_poll: Option<Instant>,
    client_seq: u64,
    client_in_flight: bool,
    client_last_poll: Option<Instant>,
    inspector_seq: u64,
    inspector_in_flight: bool,
    inspector_target: Option<(String, String)>,
    inspector_last_poll: Option<Instant>,
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn non_neg_u64(v: i64) -> Option<u64> {
    (v >= 0).then_some(v as u64)
}

/// Returns `true` when the server disclosed connection statistics (`VIEW_CONNECTION_INFO`
/// or own session). When withheld, `noxa-server` leaves `connected_at`, `idle_seconds`,
/// `bytes_in`, `bytes_out` at `0` and `transport` empty, so zeros must not be presented
/// as measured values.
fn connection_stats_disclosed(resp: &ClientInfoResponse) -> bool {
    resp.connected_at > 0
        || !resp.transport.is_empty()
        || resp.bytes_in > 0
        || resp.bytes_out > 0
        || resp.idle_seconds > 0
}

fn map_server_overview(ov: &ServerOverview) -> ServerOverviewView {
    let traffic = ov.traffic.map(|t| {
        let to_view = |in_bytes: i64, out_bytes: i64| TrafficCountsView {
            in_bytes: u64::try_from(in_bytes.max(0)).unwrap_or(0),
            out_bytes: u64::try_from(out_bytes.max(0)).unwrap_or(0),
        };
        ServerTrafficSummaryView {
            since_start: to_view(t.since_start.in_bytes, t.since_start.out_bytes),
            days_7: t.days_7.map(|c| to_view(c.in_bytes, c.out_bytes)),
            days_30: t.days_30.map(|c| to_view(c.in_bytes, c.out_bytes)),
            all_time: t.all_time.map(|c| to_view(c.in_bytes, c.out_bytes)),
            recording_since: t.recording_since,
            persisted_at: t.persisted_at,
            storage_ok: t.storage_ok,
        }
    });
    ServerOverviewView {
        clients: ov.clients,
        latency_ms: ov.latency_ms,
        latency_samples: ov.latency_samples,
        loss_percent: ov.loss_percent,
        loss_samples: ov.loss_samples,
        jitter_ms: ov.jitter_ms,
        jitter_samples: ov.jitter_samples,
        traffic,
    }
}

/// Builds scoped voice stats for one member strictly for the direction labeled
/// in the UI:
/// - `is_self` ("Voice (sent from here)"): only outgoing microphone sender
///   telemetry from `server_diag.client_report.senders` (never inbound
///   `voice.network.jitter_ms`, total transport `kbps_out`, or inbound
///   `transport.receiver_reports`).
/// - `!is_self` ("Voice (received here)"): strictly our local reception of that
///   member (`voice.peer_stats` and `voice.user_levels`), never the remote
///   member's own inbound `server_diag` (which describes what they hear from
///   other speakers).
pub(super) fn build_client_voice_stats(
    voice: &VoiceUiState,
    in_voice: bool,
    client_id: &str,
    unique_id: &str,
    is_self: bool,
    server_diag: Option<&VoiceDiagnostics>,
) -> ClientVoiceStatsView {
    let mut stats = ClientVoiceStatsView {
        is_self,
        has_voice: in_voice,
        ..ClientVoiceStatsView::default()
    };

    if !in_voice {
        stats.status_note = Some("No active voice session".to_owned());
        return stats;
    }

    if is_self {
        // Remote receiver reports about our own packets: outgoing by definition.
        stats.loss_percent = voice.network.mic_loss_out_pct.map(f64::from);
        if let Some(diag) = server_diag
            && let Some(report) = &diag.client_report
            && let Some(sender) = report.report.senders.first()
        {
            stats.packets_sent = sender
                .packets_sent
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v as u64);
            stats.bitrate_bps = sender
                .bitrate_bps
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v as u64);
        }
        if stats.loss_percent.is_none()
            && stats.packets_sent.is_none()
            && stats.bitrate_bps.is_none()
        {
            stats.status_note = Some("No outgoing voice telemetry yet".to_owned());
        }
        return stats;
    }

    // Another member: strictly use our own live received track stats for that publisher.
    // A track without packets measured nothing yet.
    if let Some(peer) = voice
        .peer_stats
        .iter()
        .find(|p| p.client_id == client_id && p.packets_received.saturating_add(p.packets_lost) > 0)
    {
        let total = peer.packets_received.saturating_add(peer.packets_lost);
        stats.loss_percent = Some(peer.packets_lost as f64 * 100.0 / total as f64);
        if peer.jitter_ms.is_finite() && peer.jitter_ms >= 0.0 {
            stats.jitter_ms = Some(peer.jitter_ms);
        }
        stats.packets_received = Some(peer.packets_received);
        stats.packets_lost = Some(peer.packets_lost);
        if peer.bitrate_bps > 0 {
            stats.bitrate_bps = Some(peer.bitrate_bps);
        }
    }
    // Callers pass an empty `unique_id` when the account has several sessions:
    // levels are kept per account, so they could belong to another device.
    if !unique_id.is_empty()
        && let Some(&level) = voice.user_levels.get(unique_id)
        && level.is_finite()
    {
        stats.audio_level_pct = Some(f64::from(level.clamp(0.0, 1.0)) * 100.0);
    }

    if stats.loss_percent.is_none() && stats.packets_received.is_none() {
        stats.status_note = Some("No active voice stream from this user".to_owned());
    }
    stats
}

impl ClientUiBridge {
    /// The account key of `uid` for audio levels, or empty when the account has
    /// another session in this tab: levels are kept per account, not per device.
    fn level_key(&self, tab_id: &str, client_id: &str, uid: &str) -> String {
        let shared = self
            .ui_state
            .servers
            .iter()
            .find(|s| s.tab_id == tab_id)
            .is_some_and(|s| {
                s.members
                    .iter()
                    .any(|m| m.unique_id == uid && m.client_id != client_id)
            });
        if shared {
            String::new()
        } else {
            uid.to_owned()
        }
    }

    pub(super) fn action_open_server_info(&mut self) {
        let Some(srv) = self.ui_state.active_server() else {
            self.push_toast(
                "Server information",
                "Connect to a server to view its information.",
                ToastTone::Warn,
            );
            return;
        };
        if !srv.connected {
            self.push_toast(
                "Server information",
                "Connect to a server to view its information.",
                ToastTone::Warn,
            );
            return;
        }
        let tab_id = srv.tab_id.clone();
        let addr = srv.addr.clone();
        let name = srv.label.clone();
        let version = srv.server_version.clone();
        let self_ping_ms = srv.latency_ms.map(i64::from);

        self.ui_state.server_info = ServerInfoDialogState {
            tab_id,
            addr,
            loading: true,
            error: None,
            name,
            version,
            self_ping_ms,
            now_unix: now_unix_secs(),
            ..ServerInfoDialogState::default()
        };
        self.ui_state.dialog = DialogState::ServerInfo;
        self.info_poll.server_seq = self.info_poll.server_seq.wrapping_add(1);
        self.info_poll.server_in_flight = false;
        self.info_poll.server_last_poll = None;
        self.request_server_info_refresh();
    }

    pub(super) fn action_open_client_info(
        &mut self,
        client_id: String,
        unique_id: String,
        nickname: String,
    ) {
        // The dialog may still show somebody else.
        self.save_typed_note();
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        if !srv.connected {
            self.push_toast(
                "Connection info",
                "Connect to a server to view member information.",
                ToastTone::Warn,
            );
            return;
        }
        // Match by exact session `client_id` first so multi-session accounts open
        // the clicked session rather than whichever session appears first by UID.
        let member = if !client_id.is_empty() {
            srv.members.iter().find(|m| m.client_id == client_id)
        } else if !unique_id.is_empty() {
            srv.members.iter().find(|m| m.unique_id == unique_id)
        } else {
            None
        }
        .cloned();
        let resolved_cid = member
            .as_ref()
            .map(|m| m.client_id.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or(client_id);
        if resolved_cid.is_empty() {
            self.push_toast(
                "Connection info",
                "This member is not currently connected.",
                ToastTone::Warn,
            );
            return;
        }
        let resolved_uid = member
            .as_ref()
            .map(|m| m.unique_id.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or(unique_id);
        let resolved_nick = member
            .as_ref()
            .map(|m| m.nickname.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or(nickname);
        let is_self = member.as_ref().is_some_and(|m| m.is_self);
        let role_name = member
            .as_ref()
            .map(|m| m.role_name.clone())
            .unwrap_or_default();
        let role_color_hex = member
            .as_ref()
            .map(|m| m.role_color_hex.clone())
            .unwrap_or_default();
        let tab_id = srv.tab_id.clone();
        let in_voice = srv.voice_channel_id > 0 || srv.active_call.is_some();
        let local_note = if resolved_uid.is_empty() {
            String::new()
        } else {
            self.app
                .get_settings()
                .user_notes
                .get(&resolved_uid)
                .cloned()
                .unwrap_or_default()
        };
        let level_uid = self.level_key(&tab_id, &resolved_cid, &resolved_uid);
        let voice_stats = build_client_voice_stats(
            &self.ui_state.voice,
            in_voice,
            &resolved_cid,
            &level_uid,
            is_self,
            None,
        );
        self.ui_state.client_info = ClientInfoDialogState {
            tab_id,
            client_id: resolved_cid,
            unique_id: resolved_uid,
            nickname: sanitize_display_text(&resolved_nick),
            is_self,
            loading: true,
            error: None,
            role_name,
            role_color_hex,
            local_note: local_note.clone(),
            saved_note: local_note,
            voice_stats,
            now_unix: now_unix_secs(),
            ..ClientInfoDialogState::default()
        };
        self.ui_state.dialog = DialogState::ClientInfo;
        self.info_poll.client_seq = self.info_poll.client_seq.wrapping_add(1);
        self.info_poll.client_in_flight = false;
        self.info_poll.client_last_poll = None;
        self.request_client_info_refresh();
    }

    /// Keeps a note that was typed but not saved when its dialog goes away.
    pub(super) fn save_typed_note(&mut self) {
        let info = &mut self.ui_state.client_info;
        if info.local_note.trim() == info.saved_note.trim() {
            return;
        }
        // Tried once; a failure is shown.
        info.saved_note.clone_from(&info.local_note);
        let (uid, note) = (info.unique_id.clone(), info.local_note.clone());
        self.action_save_user_note(uid, note);
    }

    pub(super) fn action_save_user_note(&mut self, unique_id: String, note: String) {
        if unique_id.is_empty() {
            return;
        }
        let trimmed = note.trim().to_owned();
        let uid = unique_id.clone();
        let saved = trimmed.clone();
        match self.try_change_settings(move |s| {
            if saved.is_empty() {
                s.user_notes.remove(&uid);
            } else {
                s.user_notes.insert(uid.clone(), saved.clone());
            }
        }) {
            Ok(()) => {
                if self.ui_state.client_info.unique_id == unique_id {
                    self.ui_state.client_info.local_note = trimmed.clone();
                    self.ui_state.client_info.saved_note = trimmed;
                }
                self.push_toast("Note saved", "Updated local member note.", ToastTone::Info);
            }
            Err(err) => {
                self.push_toast("Note error", &err, ToastTone::Error);
            }
        }
    }

    /// Periodic poll & tab-lifecycle sync for `ServerInfo`, `ClientInfo`, and the member inspector.
    pub(super) fn poll_info_dialogs(&mut self) {
        let now = Instant::now();
        let now_unix = now_unix_secs();
        let visible = !self.host.is_hidden() && !self.host.is_minimized();

        // 1. Server Info modal lifecycle + 2s refresh while visible
        if self.ui_state.dialog == DialogState::ServerInfo {
            let still_valid = self
                .ui_state
                .active_server()
                .is_some_and(|srv| srv.connected && srv.tab_id == self.ui_state.server_info.tab_id);
            if !still_valid {
                self.ui_state.dialog = DialogState::None;
                self.info_poll.server_in_flight = false;
            } else if visible {
                self.ui_state.server_info.now_unix = now_unix;
                let due = self
                    .info_poll
                    .server_last_poll
                    .is_none_or(|t| now.saturating_duration_since(t) >= DIALOG_POLL_INTERVAL);
                if due && !self.info_poll.server_in_flight {
                    self.request_server_info_refresh();
                }
            }
        }

        // 2. Client Info modal lifecycle + 2s refresh while visible + live local voice stats
        if self.ui_state.dialog == DialogState::ClientInfo {
            let active = self.ui_state.active_server().and_then(|srv| {
                (srv.connected && srv.tab_id == self.ui_state.client_info.tab_id)
                    .then(|| srv.voice_channel_id > 0 || srv.active_call.is_some())
            });
            if let Some(in_voice) = active {
                if visible {
                    // Refresh live role chip from roster snapshot if it changed.
                    let live_role = self.ui_state.active_server().and_then(|srv| {
                        srv.members
                            .iter()
                            .find(|m| m.client_id == self.ui_state.client_info.client_id)
                            .map(|m| (m.role_name.clone(), m.role_color_hex.clone()))
                    });
                    if let Some((role_name, role_color_hex)) = live_role {
                        // Stands still once the person has left.
                        self.ui_state.client_info.now_unix = now_unix;
                        self.ui_state.client_info.role_name = role_name;
                        self.ui_state.client_info.role_color_hex = role_color_hex;
                    }
                    if !self.info_poll.client_in_flight {
                        let due = self.info_poll.client_last_poll.is_none_or(|t| {
                            now.saturating_duration_since(t) >= DIALOG_POLL_INTERVAL
                        });
                        if due {
                            self.request_client_info_refresh();
                        } else if !self.ui_state.client_info.is_self {
                            // Keep live received voice stats & audio level current between polls.
                            let cid = self.ui_state.client_info.client_id.clone();
                            let tab = self.ui_state.client_info.tab_id.clone();
                            let uid =
                                self.level_key(&tab, &cid, &self.ui_state.client_info.unique_id);
                            self.ui_state.client_info.voice_stats = build_client_voice_stats(
                                &self.ui_state.voice,
                                in_voice,
                                &cid,
                                &uid,
                                false,
                                None,
                            );
                        }
                    }
                }
            } else {
                self.ui_state.dialog = DialogState::None;
                self.info_poll.client_in_flight = false;
            }
        }
        if self.ui_state.dialog != DialogState::ClientInfo {
            self.save_typed_note();
        }

        // 3. Member Inspector card (`details.rs`) auto-fetch for selected member
        let inspector_target = self.ui_state.active_server().and_then(|srv| {
            if !srv.connected || !srv.details_open {
                return None;
            }
            let member = srv.selected_member()?;
            if member.client_id.is_empty() {
                return None;
            }
            Some((srv.tab_id.clone(), member.client_id.clone()))
        });
        match inspector_target {
            None => {
                self.info_poll.inspector_target = None;
                self.info_poll.inspector_in_flight = false;
                self.ui_state.inspected_member_info = None;
            }
            Some(target) => {
                let target_changed = self.info_poll.inspector_target.as_ref() != Some(&target);
                if target_changed {
                    self.info_poll.inspector_target = Some(target.clone());
                    self.info_poll.inspector_in_flight = false;
                    self.info_poll.inspector_last_poll = None;
                    self.ui_state.inspected_member_info = None;
                }
                if visible {
                    let due = self.info_poll.inspector_last_poll.is_none_or(|t| {
                        now.saturating_duration_since(t) >= INSPECTOR_POLL_INTERVAL
                    });
                    if due && !self.info_poll.inspector_in_flight {
                        self.request_inspector_info_refresh(&target.0, &target.1);
                    }
                }
            }
        }
    }

    fn request_server_info_refresh(&mut self) {
        let tab_id = self.ui_state.server_info.tab_id.clone();
        self.info_poll.server_last_poll = Some(Instant::now());
        if tab_id.is_empty() || !self.app.connected() {
            self.ui_state.server_info.loading = false;
            return;
        }
        let self_cid = self.self_ids_for_tab(&tab_id, Some(&tab_id)).0;
        self.info_poll.server_seq = self.info_poll.server_seq.wrapping_add(1);
        let seq = self.info_poll.server_seq;
        self.info_poll.server_in_flight = true;

        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let spawned = self.spawn_task(async move {
            let server_fut = async { app.server_info_for_tab(&tab_id).await.map(Box::new) };
            let self_fut = async {
                if self_cid.is_empty() {
                    None
                } else {
                    Some(
                        app.get_client_info_for_tab(&tab_id, &self_cid)
                            .await
                            .map(Box::new),
                    )
                }
            };
            let (server, self_info) = tokio::join!(server_fut, self_fut);
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ServerInfoLoaded {
                        tab_id,
                        seq,
                        server,
                        self_info,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        });
        if !spawned {
            self.info_poll.server_in_flight = false;
            self.ui_state.server_info.loading = false;
        }
    }

    fn request_client_info_refresh(&mut self) {
        let tab_id = self.ui_state.client_info.tab_id.clone();
        let client_id = self.ui_state.client_info.client_id.clone();
        self.info_poll.client_last_poll = Some(Instant::now());
        if tab_id.is_empty() || client_id.is_empty() || !self.app.connected() {
            self.ui_state.client_info.loading = false;
            return;
        }
        self.info_poll.client_seq = self.info_poll.client_seq.wrapping_add(1);
        let seq = self.info_poll.client_seq;
        self.info_poll.client_in_flight = true;

        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let spawned = self.spawn_task(async move {
            let result = app
                .get_client_info_for_tab(&tab_id, &client_id)
                .await
                .map(Box::new);
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::ClientInfoLoaded {
                        tab_id,
                        client_id,
                        seq,
                        result,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        });
        if !spawned {
            self.info_poll.client_in_flight = false;
            self.ui_state.client_info.loading = false;
        }
    }

    fn request_inspector_info_refresh(&mut self, tab_id: &str, client_id: &str) {
        self.info_poll.inspector_last_poll = Some(Instant::now());
        if tab_id.is_empty() || client_id.is_empty() || !self.app.connected() {
            return;
        }
        self.info_poll.inspector_seq = self.info_poll.inspector_seq.wrapping_add(1);
        let seq = self.info_poll.inspector_seq;
        self.info_poll.inspector_in_flight = true;

        let tab_id = tab_id.to_owned();
        let client_id = client_id.to_owned();
        let app = Arc::clone(&self.app);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let spawned = self.spawn_task(async move {
            let result = app
                .get_client_info_for_tab(&tab_id, &client_id)
                .await
                .map(Box::new);
            let _ = tx
                .send(BridgeEvent::AsyncOutcome(
                    BridgeAsyncOutcome::InspectedMemberInfoLoaded {
                        tab_id,
                        client_id,
                        seq,
                        result,
                    },
                ))
                .await;
            wake_repaint(&repaint);
        });
        if !spawned {
            self.info_poll.inspector_in_flight = false;
        }
    }

    pub(super) fn outcome_server_info_loaded(
        &mut self,
        tab_id: String,
        seq: u64,
        server: Result<Box<ServerInfoResponse>, String>,
        self_info: Option<Result<Box<ClientInfoResponse>, String>>,
    ) {
        if seq != self.info_poll.server_seq || self.ui_state.server_info.tab_id != tab_id {
            return;
        }
        self.info_poll.server_in_flight = false;
        if self.ui_state.dialog != DialogState::ServerInfo {
            return;
        }
        let now_unix = now_unix_secs();
        let in_voice = self.ui_state.active_server().is_some_and(|s| {
            s.tab_id == tab_id && (s.voice_channel_id > 0 || s.active_call.is_some())
        });
        let mut errors = Vec::new();
        let state = &mut self.ui_state.server_info;
        state.loading = false;
        state.now_unix = now_unix;

        match server {
            Ok(resp) => {
                if !resp.name.is_empty() {
                    state.name = sanitize_display_text(&resp.name);
                }
                state.version = sanitize_display_text(&resp.version);
                state.platform = sanitize_display_text(&resp.platform);
                state.uptime_seconds = Some(resp.uptime_seconds);
                state.uptime_observed_unix = now_unix;
                state.clients_online = Some(resp.clients_online);
                state.max_clients = Some(resp.max_clients);
                state.channels_online = Some(resp.channels_online);
                state.overview = resp.overview.as_ref().map(map_server_overview);
            }
            Err(_) => {
                errors.push("Server details unavailable");
            }
        }

        let mut ping_sample = None;
        match self_info {
            Some(Ok(info)) => {
                state.self_ping_ms = (info.ping_ms >= 0).then_some(info.ping_ms);
                ping_sample = state.self_ping_ms.map(|v| v as f64);
                state.self_connected_at = (info.connected_at > 0).then_some(info.connected_at);
                state.self_transport = info.transport;
                // Server counts bytes_in as uploads (client out) and bytes_out as downloads (client in).
                state.self_control_in_bytes = non_neg_u64(info.bytes_out);
                state.self_control_out_bytes = non_neg_u64(info.bytes_in);
            }
            Some(Err(_)) => {
                errors.push("Connection statistics unavailable");
            }
            None => {}
        }

        let loss_sample = in_voice
            .then(|| self.ui_state.voice.incoming_mic_quality().0)
            .flatten();
        state.push_history_sample(now_unix, ping_sample, loss_sample);
        state.error = (!errors.is_empty()).then(|| errors.join(". "));
    }

    pub(super) fn outcome_client_info_loaded(
        &mut self,
        tab_id: String,
        client_id: String,
        seq: u64,
        result: Result<Box<ClientInfoResponse>, String>,
    ) {
        if seq != self.info_poll.client_seq
            || self.ui_state.client_info.tab_id != tab_id
            || self.ui_state.client_info.client_id != client_id
        {
            return;
        }
        self.info_poll.client_in_flight = false;
        if self.ui_state.dialog != DialogState::ClientInfo {
            return;
        }
        let in_voice = self.ui_state.active_server().is_some_and(|s| {
            s.tab_id == tab_id && (s.voice_channel_id > 0 || s.active_call.is_some())
        });
        let voice = self.ui_state.voice.clone();
        let level_uid = self.level_key(&tab_id, &client_id, &self.ui_state.client_info.unique_id);
        let info = &mut self.ui_state.client_info;
        info.loading = false;

        match result {
            Ok(resp) => {
                info.now_unix = now_unix_secs();
                let stats_disclosed = connection_stats_disclosed(&resp);
                info.error = None;
                if !resp.nickname.is_empty() {
                    info.nickname = sanitize_display_text(&resp.nickname);
                }
                if !resp.unique_id.is_empty() {
                    info.unique_id = resp.unique_id;
                }
                info.client_version = sanitize_display_text(&resp.client_version);
                info.connected_at = (resp.connected_at > 0).then_some(resp.connected_at);
                info.idle_seconds =
                    (stats_disclosed && resp.idle_seconds >= 0).then_some(resp.idle_seconds);
                info.ping_ms = (resp.ping_ms >= 0).then_some(resp.ping_ms);
                info.ip = resp.ip;
                info.port = resp.port;
                info.transport = resp.transport;
                // The server counts what it receives as `bytes_in`; for the member that is "out".
                info.bytes_in = stats_disclosed
                    .then(|| non_neg_u64(resp.bytes_out))
                    .flatten();
                info.bytes_out = stats_disclosed
                    .then(|| non_neg_u64(resp.bytes_in))
                    .flatten();
                info.voice_stats = build_client_voice_stats(
                    &voice,
                    in_voice,
                    &info.client_id,
                    &level_uid,
                    info.is_self,
                    resp.voice_diagnostics.as_ref(),
                );
            }
            Err(_) => {
                info.error = Some("Connection details temporarily unavailable.".to_owned());
                info.voice_stats = build_client_voice_stats(
                    &voice,
                    in_voice,
                    &info.client_id,
                    &level_uid,
                    info.is_self,
                    None,
                );
            }
        }
    }

    pub(super) fn outcome_inspected_member_info_loaded(
        &mut self,
        tab_id: String,
        client_id: String,
        seq: u64,
        result: Result<Box<ClientInfoResponse>, String>,
    ) {
        if seq != self.info_poll.inspector_seq {
            return;
        }
        self.info_poll.inspector_in_flight = false;
        let still_selected = self
            .info_poll
            .inspector_target
            .as_ref()
            .is_some_and(|(t, c)| t == &tab_id && c == &client_id);
        if !still_selected {
            return;
        }
        let Ok(resp) = result else {
            return;
        };
        let (in_voice, is_self, uid) = self
            .ui_state
            .active_server()
            .filter(|s| s.tab_id == tab_id)
            .map(|s| {
                let in_v = s.voice_channel_id > 0 || s.active_call.is_some();
                let mem = s.members.iter().find(|m| m.client_id == client_id);
                (
                    in_v,
                    mem.is_some_and(|m| m.is_self),
                    mem.map(|m| m.unique_id.clone())
                        .unwrap_or_else(|| resp.unique_id.clone()),
                )
            })
            .unwrap_or((false, false, resp.unique_id.clone()));
        let level_uid = self.level_key(&tab_id, &client_id, &uid);
        let voice_stats = build_client_voice_stats(
            &self.ui_state.voice,
            in_voice,
            &client_id,
            &level_uid,
            is_self,
            resp.voice_diagnostics.as_ref(),
        );
        let stats_disclosed = connection_stats_disclosed(&resp);
        self.ui_state.inspected_member_info = Some(ClientInfoDialogState {
            tab_id,
            client_id,
            unique_id: uid,
            nickname: sanitize_display_text(&resp.nickname),
            is_self,
            loading: false,
            error: None,
            client_version: sanitize_display_text(&resp.client_version),
            connected_at: (resp.connected_at > 0).then_some(resp.connected_at),
            idle_seconds: (stats_disclosed && resp.idle_seconds >= 0).then_some(resp.idle_seconds),
            ping_ms: (resp.ping_ms >= 0).then_some(resp.ping_ms),
            ip: resp.ip,
            port: resp.port,
            transport: resp.transport,
            // The server counts what it receives as `bytes_in`; for the member that is "out".
            bytes_in: stats_disclosed
                .then(|| non_neg_u64(resp.bytes_out))
                .flatten(),
            bytes_out: stats_disclosed
                .then(|| non_neg_u64(resp.bytes_in))
                .flatten(),
            voice_stats,
            now_unix: now_unix_secs(),
            ..ClientInfoDialogState::default()
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use noxa_client::app::AppConfig;
    use noxa_client::settings::Settings;
    use noxa_netproto::{
        ClientInfoResponse, MemberVoiceState, ServerInfoResponse, ServerOverview,
        VoiceClientReport, VoiceDiagnostics, VoiceReceiverDiagnostics, VoiceTelemetry,
    };
    use noxa_ui::{
        DialogState, MAX_CONNECTION_HISTORY_SAMPLES, MemberEntry, PeerAudioStats, ServerTabState,
        UiAction,
    };
    use serde_json::json;

    use crate::bridge::{BridgeAsyncOutcome, BridgeConfig, ClientUiBridge};
    use crate::host::HeadlessWindowHost;

    fn test_bridge() -> ClientUiBridge {
        let mut cfg = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
        cfg.app_config = AppConfig {
            settings: Settings::default(),
            ..AppConfig::default()
        };
        let mut bridge = ClientUiBridge::new(cfg);
        bridge.ui_state.show_login = false;
        bridge.ui_state.settings_draft.identity_uid = "uid-alice".to_owned();
        bridge.ui_state.servers = vec![
            ServerTabState {
                tab_id: "tab-a".to_owned(),
                label: "Alpha".to_owned(),
                addr: "alpha.example:9443".to_owned(),
                nickname: "Alice".to_owned(),
                connected: true,
                voice_channel_id: 1,
                members: vec![
                    MemberEntry {
                        unique_id: "uid-alice".to_owned(),
                        client_id: "cid-alice".to_owned(),
                        nickname: "Alice".to_owned(),
                        voice_channel_id: 1,
                        is_self: true,
                        ..MemberEntry::default()
                    },
                    MemberEntry {
                        unique_id: "uid-bob".to_owned(),
                        client_id: "cid-bob".to_owned(),
                        nickname: "Bob".to_owned(),
                        voice_channel_id: 1,
                        role_name: "Moderator".to_owned(),
                        role_color_hex: "#44cc88".to_owned(),
                        ..MemberEntry::default()
                    },
                ],
                ..ServerTabState::default()
            },
            ServerTabState {
                tab_id: "tab-b".to_owned(),
                label: "Beta".to_owned(),
                addr: "beta.example:9443".to_owned(),
                nickname: "Alice".to_owned(),
                connected: true,
                ..ServerTabState::default()
            },
        ];
        bridge.ui_state.active_server_idx = 0;
        bridge
    }

    #[test]
    fn server_info_opens_populates_swaps_control_bytes_and_closes_on_tab_switch() {
        let mut bridge = test_bridge();

        // Disconnected tab refuses to open and warns.
        bridge.ui_state.servers[0].connected = false;
        bridge.dispatch_ui_action(UiAction::OpenServerInfo);
        assert_eq!(bridge.ui_state.dialog, DialogState::None);
        assert!(
            bridge
                .ui_state
                .toasts
                .iter()
                .any(|t| t.title == "Server information")
        );

        // Connected tab opens ServerInfo dialog and populates details & overview.
        bridge.ui_state.servers[0].connected = true;
        bridge.dispatch_ui_action(UiAction::OpenServerInfo);
        assert_eq!(bridge.ui_state.dialog, DialogState::ServerInfo);
        assert_eq!(bridge.ui_state.server_info.tab_id, "tab-a");
        assert_eq!(bridge.ui_state.server_info.addr, "alpha.example:9443");

        let seq = bridge.info_poll.server_seq;
        // Incoming audio loss comes from the received microphones only (5 of 100 lost).
        bridge.ui_state.voice.network.loss_in_pct = 40.0;
        bridge.ui_state.voice.peer_stats.push(PeerAudioStats {
            client_id: "cid-bob".to_owned(),
            packets_received: 95,
            packets_lost: 5,
            jitter_ms: 2.0,
            bitrate_bps: 32_000,
        });
        let server_resp = ServerInfoResponse {
            name: "Alpha Voice".to_owned(),
            version: "0.7.70".to_owned(),
            platform: "linux/amd64".to_owned(),
            uptime_seconds: 90_061,
            clients_online: 14,
            max_clients: 128,
            channels_online: 9,
            overview: Some(ServerOverview {
                clients: 14,
                latency_ms: Some(24.0),
                latency_samples: 42,
                loss_percent: Some(0.35),
                loss_samples: 40,
                jitter_ms: Some(2.4),
                jitter_samples: 40,
                traffic: Some(
                    serde_json::from_value(json!({
                        "since_start": { "in_bytes": 1_048_576, "out_bytes": 2_097_152 },
                        "recording_since": 0,
                        "persisted_at": 0,
                        "checkpoint_seconds": 0,
                        "bucket_seconds": 0,
                        "storage_ok": false
                    }))
                    .expect("traffic summary"),
                ),
                ..ServerOverview::default()
            }),
            ..ServerInfoResponse::default()
        };
        let self_resp = ClientInfoResponse {
            ping_ms: 19,
            connected_at: 1_700_000_000,
            transport: "quic".to_owned(),
            // Server counts bytes_in as uploads (client out) and bytes_out as downloads (client in).
            bytes_in: 4096,
            bytes_out: 8192,
            ..ClientInfoResponse::default()
        };
        bridge.apply_async_outcome(BridgeAsyncOutcome::ServerInfoLoaded {
            tab_id: "tab-a".to_owned(),
            seq,
            server: Ok(Box::new(server_resp.clone())),
            self_info: Some(Ok(Box::new(self_resp.clone()))),
        });

        let info = &bridge.ui_state.server_info;
        assert!(!info.loading);
        assert_eq!(info.name, "Alpha Voice");
        assert_eq!(info.version, "0.7.70");
        assert_eq!(info.platform, "linux/amd64");
        assert_eq!(info.clients_online, Some(14));
        assert_eq!(info.max_clients, Some(128));
        assert_eq!(info.channels_online, Some(9));
        assert_eq!(info.self_ping_ms, Some(19));
        assert_eq!(info.self_control_in_bytes, Some(8192));
        assert_eq!(info.self_control_out_bytes, Some(4096));
        assert_eq!(info.history.len(), 1);
        assert_eq!(info.history[0].ping_ms, Some(19.0));
        assert_eq!(info.history[0].loss_pct, Some(5.0));
        let ov = info.overview.as_ref().expect("overview populated");
        assert_eq!(ov.clients, 14);
        assert!(!ov.traffic.as_ref().expect("traffic").storage_ok);

        // Stale sequence is ignored.
        bridge.apply_async_outcome(BridgeAsyncOutcome::ServerInfoLoaded {
            tab_id: "tab-a".to_owned(),
            seq: seq.wrapping_add(99),
            server: Ok(Box::new(ServerInfoResponse {
                name: "Stale".to_owned(),
                ..ServerInfoResponse::default()
            })),
            self_info: None,
        });
        assert_eq!(bridge.ui_state.server_info.name, "Alpha Voice");

        // History caps at MAX_CONNECTION_HISTORY_SAMPLES and keeps only the last 60 seconds.
        for i in 0..(MAX_CONNECTION_HISTORY_SAMPLES as i64 + 5) {
            bridge
                .ui_state
                .server_info
                .push_history_sample(10_000 + i, Some(10.0), Some(0.0));
        }
        assert_eq!(
            bridge.ui_state.server_info.history.len(),
            MAX_CONNECTION_HISTORY_SAMPLES
        );
        // Slow answers: a sample older than 60 s drops out even below the cap.
        bridge.ui_state.server_info.history.clear();
        bridge
            .ui_state
            .server_info
            .push_history_sample(20_000, Some(1.0), None);
        bridge
            .ui_state
            .server_info
            .push_history_sample(20_030, Some(2.0), None);
        bridge
            .ui_state
            .server_info
            .push_history_sample(20_061, Some(3.0), None);
        let kept: Vec<_> = bridge
            .ui_state
            .server_info
            .history
            .iter()
            .map(|s| s.at_unix)
            .collect();
        assert_eq!(kept, vec![20_030, 20_061]);

        // Switching to another tab closes the per-server dialog on drain_events.
        bridge.ui_state.active_server_idx = 1;
        bridge.drain_events();
        assert_eq!(bridge.ui_state.dialog, DialogState::None);
    }

    #[test]
    fn server_deafen_projection_tracks_revision_and_never_sets_self_deafen() {
        let mut bridge = test_bridge();
        let mut commands = bridge.voice.listen();

        // Snapshot with server_deafened=true on self must NOT set active_call.deafened or
        // send VoiceCommand::Audio { deafened: true } (which would close the mic).
        let snap = json!({
            "server_name": "Alpha",
            "self_client_id": "cid-alice",
            "root_channels": [{
                "id": 1,
                "name": "Lobby",
                "clients": [
                    {
                        "client_id": "cid-alice",
                        "unique_id": "uid-alice",
                        "nickname": "Alice",
                        "channel_id": 1,
                        "self_muted": false,
                        "self_deafened": false,
                        "server_muted": false,
                        "server_deafened": true,
                        "voice_revision": 4
                    },
                    {
                        "client_id": "cid-bob",
                        "unique_id": "uid-bob",
                        "nickname": "Bob",
                        "channel_id": 1,
                        "self_muted": false,
                        "self_deafened": false,
                        "server_muted": false,
                        "server_deafened": false,
                        "voice_revision": 1
                    }
                ]
            }]
        });
        bridge.project_snapshot(Some("tab-a"), &snap);

        let srv = &bridge.ui_state.servers[0];
        let alice = srv
            .members
            .iter()
            .find(|m| m.client_id == "cid-alice")
            .unwrap();
        assert!(alice.server_deafened);
        assert!(alice.deafened);
        assert!(!alice.self_deafened);
        assert_eq!(alice.voice_revision, 4);
        assert!(
            !srv.active_call.as_ref().expect("in channel").deafened,
            "server_deafened must never flip local self-deafen state on active_call"
        );
        while let Ok(cmd) = commands.try_recv() {
            if let crate::bridge::voice_session::Command::Audio { deafened, .. } = cmd {
                assert!(
                    !deafened,
                    "server_deafened must never send VoiceCommand::Audio(deafened=true)"
                );
            }
        }

        // member_voice_changed updates server_deafened and respects voice_revision.
        bridge.project_member_voice_changed(
            Some("tab-a"),
            &json!({ "client_id": "cid-bob", "muted": false, "deafened": true, "revision": 2 }),
        );
        let bob = bridge.ui_state.servers[0]
            .members
            .iter()
            .find(|m| m.client_id == "cid-bob")
            .unwrap();
        assert!(bob.server_deafened);
        assert!(bob.deafened);
        assert_eq!(bob.voice_revision, 2);

        // Older revision is ignored.
        bridge.project_member_voice_changed(
            Some("tab-a"),
            &json!({ "client_id": "cid-bob", "muted": false, "deafened": false, "revision": 1 }),
        );
        let bob = bridge.ui_state.servers[0]
            .members
            .iter()
            .find(|m| m.client_id == "cid-bob")
            .unwrap();
        assert!(
            bob.server_deafened,
            "stale revision must not revert server_deafened"
        );

        // A snapshot taken before revision 2 must not undo the server deafen either.
        bridge.project_snapshot(Some("tab-a"), &snap);
        let bob = bridge.ui_state.servers[0]
            .members
            .iter()
            .find(|m| m.client_id == "cid-bob")
            .unwrap();
        assert!(
            bob.server_deafened,
            "old snapshot must keep server_deafened"
        );
        assert_eq!(bob.voice_revision, 2);

        // Acknowledged MemberVoiceUpdated applies newer revision and clears deafened when self_deafened=false.
        bridge.apply_async_outcome(BridgeAsyncOutcome::MemberVoiceUpdated {
            tab_id: "tab-a".to_owned(),
            title: "Voice moderation".to_owned(),
            success_msg: "Server undeafened user".to_owned(),
            result: Ok(MemberVoiceState {
                revision: 3,
                client_id: "cid-bob".to_owned(),
                channel_id: 1,
                muted: false,
                deafened: false,
            }),
        });
        let bob = bridge.ui_state.servers[0]
            .members
            .iter()
            .find(|m| m.client_id == "cid-bob")
            .unwrap();
        assert!(!bob.server_deafened);
        assert!(!bob.deafened);
        assert_eq!(bob.voice_revision, 3);
    }

    #[test]
    fn client_info_and_inspector_populate_voice_stats_and_preserve_unsaved_notes() {
        let mut bridge = test_bridge();
        bridge
            .app
            .update_settings(|s| {
                s.user_notes
                    .insert("uid-bob".to_owned(), "Squad lead".to_owned());
            })
            .expect("seed user note");
        bridge.ui_state.voice.peer_stats.push(PeerAudioStats {
            client_id: "cid-bob".to_owned(),
            packets_received: 950,
            packets_lost: 50,
            jitter_ms: 3.5,
            bitrate_bps: 48_000,
        });
        bridge
            .ui_state
            .voice
            .user_levels
            .insert("uid-bob".to_owned(), 0.42);

        bridge.dispatch_ui_action(UiAction::OpenClientInfo {
            client_id: "cid-bob".to_owned(),
            unique_id: "uid-bob".to_owned(),
            nickname: "Bob".to_owned(),
        });
        assert_eq!(bridge.ui_state.dialog, DialogState::ClientInfo);
        assert_eq!(bridge.ui_state.client_info.local_note, "Squad lead");
        assert_eq!(bridge.ui_state.client_info.saved_note, "Squad lead");
        assert_eq!(
            bridge.ui_state.client_info.voice_stats.loss_percent,
            Some(5.0)
        );

        // User edits local_note before the async refresh finishes; refresh must NOT clobber it.
        bridge.ui_state.client_info.local_note = "Squad lead (editing)".to_owned();
        let seq = bridge.info_poll.client_seq;
        let resp = ClientInfoResponse {
            client_version: "0.7.70".to_owned(),
            client_id: "cid-bob".to_owned(),
            unique_id: "uid-bob".to_owned(),
            nickname: "Bob".to_owned(),
            connected_at: 1_700_000_000,
            idle_seconds: 125,
            ping_ms: 31,
            ip: "198.51.100.42".to_owned(),
            port: 54321,
            transport: "quic".to_owned(),
            bytes_in: 65_536,
            bytes_out: 131_072,
            voice_diagnostics: Some(VoiceDiagnostics {
                client_report: Some(VoiceClientReport {
                    report: VoiceTelemetry {
                        tracks: vec![VoiceReceiverDiagnostics {
                            publisher_id: "cid-bob".to_owned(),
                            buffer_ms: Some(42.0),
                            buffer_target_ms: Some(40.0),
                            concealment_percent: Some(0.15),
                            concealment_events: Some(3.0),
                            ..VoiceReceiverDiagnostics::default()
                        }],
                        ..VoiceTelemetry::default()
                    },
                    ..VoiceClientReport::default()
                }),
                ..VoiceDiagnostics::default()
            }),
            ..ClientInfoResponse::default()
        };
        bridge.apply_async_outcome(BridgeAsyncOutcome::ClientInfoLoaded {
            tab_id: "tab-a".to_owned(),
            client_id: "cid-bob".to_owned(),
            seq,
            result: Ok(Box::new(resp.clone())),
        });

        let ci = &bridge.ui_state.client_info;
        assert!(!ci.loading);
        assert_eq!(ci.client_version, "0.7.70");
        assert_eq!(
            ci.formatted_address().as_deref(),
            Some("198.51.100.42:54321")
        );
        assert_eq!(ci.ping_ms, Some(31));
        assert_eq!(ci.idle_seconds, Some(125));
        assert_eq!(ci.bytes_in, Some(131_072));
        assert_eq!(ci.bytes_out, Some(65_536));
        assert_eq!(ci.local_note, "Squad lead (editing)");
        // Remote member's own VoiceDiagnostics receiver tracks (what Bob hears from others)
        // must NEVER be mixed into our local "Voice (received here)" stats for Bob.
        assert_eq!(ci.voice_stats.jitter_buffer_ms, None);
        assert_eq!(ci.voice_stats.concealment_events, None);
        assert_eq!(ci.voice_stats.packets_received, Some(950));
        assert_eq!(ci.voice_stats.packets_lost, Some(50));
        assert_eq!(ci.voice_stats.bitrate_bps, Some(48_000));

        // Withheld VIEW_CONNECTION_INFO (connected_at=0, transport="", bytes=0, idle=0)
        // must yield None instead of fake zero idle time / zero traffic.
        bridge.apply_async_outcome(BridgeAsyncOutcome::ClientInfoLoaded {
            tab_id: "tab-a".to_owned(),
            client_id: "cid-bob".to_owned(),
            seq,
            result: Ok(Box::new(ClientInfoResponse {
                client_version: "0.7.70".to_owned(),
                client_id: "cid-bob".to_owned(),
                unique_id: "uid-bob".to_owned(),
                nickname: "Bob".to_owned(),
                ping_ms: 31,
                ..ClientInfoResponse::default()
            })),
        });
        assert_eq!(bridge.ui_state.client_info.connected_at, None);
        assert_eq!(bridge.ui_state.client_info.idle_seconds, None);
        assert_eq!(bridge.ui_state.client_info.bytes_in, None);
        assert_eq!(bridge.ui_state.client_info.bytes_out, None);

        // SaveUserNote persists to settings; empty string removes the entry.
        bridge.dispatch_ui_action(UiAction::SaveUserNote {
            unique_id: "uid-bob".to_owned(),
            note: "  Team captain  ".to_owned(),
        });
        assert_eq!(
            bridge
                .app
                .get_settings()
                .user_notes
                .get("uid-bob")
                .map(String::as_str),
            Some("Team captain")
        );
        bridge.dispatch_ui_action(UiAction::SaveUserNote {
            unique_id: "uid-bob".to_owned(),
            note: "   ".to_owned(),
        });
        assert!(!bridge.app.get_settings().user_notes.contains_key("uid-bob"));

        // Inspector auto-tracking: selecting Bob with details open accepts InspectedMemberInfoLoaded
        // and closing details clears inspected_member_info.
        bridge.ui_state.dialog = DialogState::None;
        bridge.ui_state.servers[0].details_open = true;
        bridge.ui_state.servers[0].selected_member_uid = Some("uid-bob".to_owned());
        bridge.drain_events();
        let insp_seq = bridge.info_poll.inspector_seq;
        bridge.apply_async_outcome(BridgeAsyncOutcome::InspectedMemberInfoLoaded {
            tab_id: "tab-a".to_owned(),
            client_id: "cid-bob".to_owned(),
            seq: insp_seq,
            result: Ok(Box::new(resp)),
        });
        let insp = bridge
            .ui_state
            .inspected_member_info
            .as_ref()
            .expect("inspector info populated");
        assert_eq!(insp.client_version, "0.7.70");
        assert_eq!(insp.ping_ms, Some(31));

        // Disconnecting while BOTH ClientInfo and inspector are open closes ClientInfo AND
        // clears inspected_member_info on the same drain_events pass.
        bridge.ui_state.dialog = DialogState::ClientInfo;
        bridge.ui_state.client_info.tab_id = "tab-a".to_owned();
        bridge.ui_state.servers[0].connected = false;
        bridge.drain_events();
        assert_eq!(bridge.ui_state.dialog, DialogState::None);
        assert!(bridge.ui_state.inspected_member_info.is_none());
    }

    #[test]
    fn multi_session_client_info_and_self_voice_stats_scoping() {
        let mut bridge = test_bridge();
        // Add a second session for Bob with the same unique_id ("uid-bob").
        bridge.ui_state.servers[0].members.push(MemberEntry {
            unique_id: "uid-bob".to_owned(),
            client_id: "cid-bob-mobile".to_owned(),
            nickname: "Bob (Mobile)".to_owned(),
            voice_channel_id: 1,
            on_mobile: true,
            ..MemberEntry::default()
        });

        // Clicking the 2nd session must resolve to "cid-bob-mobile", NOT the earlier "cid-bob".
        bridge.dispatch_ui_action(UiAction::OpenClientInfo {
            client_id: "cid-bob-mobile".to_owned(),
            unique_id: "uid-bob".to_owned(),
            nickname: "Bob (Mobile)".to_owned(),
        });
        assert_eq!(bridge.ui_state.client_info.client_id, "cid-bob-mobile");
        assert_eq!(bridge.ui_state.client_info.nickname, "Bob (Mobile)");

        // Self outgoing voice stats must NOT pull inbound jitter_ms or total transport kbps_out.
        bridge.ui_state.voice.network.jitter_ms = 14.5;
        bridge.ui_state.voice.network.kbps_out = Some(2500);
        bridge.ui_state.voice.network.loss_out_pct = 9.0; // the shared screen
        bridge.ui_state.voice.network.mic_loss_out_pct = Some(1.5);
        let self_stats = super::build_client_voice_stats(
            &bridge.ui_state.voice,
            true,
            "cid-alice",
            "uid-alice",
            true,
            None,
        );
        assert_eq!(self_stats.jitter_ms, None);
        assert_eq!(self_stats.bitrate_bps, None);
        // Loss reported by the receivers of our own packets is outgoing.
        assert_eq!(self_stats.loss_percent, Some(1.5));
        assert!(self_stats.status_note.is_none());

        // Two sessions of one account share the per-account level: not shown.
        bridge
            .ui_state
            .voice
            .user_levels
            .insert("uid-bob".to_owned(), 0.8);
        assert_eq!(bridge.level_key("tab-a", "cid-bob-mobile", "uid-bob"), "");
        assert_eq!(
            bridge.level_key("tab-a", "cid-alice", "uid-alice"),
            "uid-alice"
        );
        let mobile = super::build_client_voice_stats(
            &bridge.ui_state.voice,
            true,
            "cid-bob-mobile",
            "",
            false,
            None,
        );
        assert_eq!(mobile.audio_level_pct, None);

        // Not in voice: never leaks remote VoiceDiagnostics under "Voice (received here)".
        let remote_diag = VoiceDiagnostics {
            client_report: Some(VoiceClientReport {
                report: VoiceTelemetry {
                    tracks: vec![VoiceReceiverDiagnostics {
                        publisher_id: "cid-carol".to_owned(),
                        loss_percent: Some(9.5),
                        jitter_ms: Some(12.0),
                        buffer_ms: Some(50.0),
                        ..VoiceReceiverDiagnostics::default()
                    }],
                    ..VoiceTelemetry::default()
                },
                ..VoiceClientReport::default()
            }),
            ..VoiceDiagnostics::default()
        };
        let off_voice = super::build_client_voice_stats(
            &bridge.ui_state.voice,
            false,
            "cid-bob",
            "uid-bob",
            false,
            Some(&remote_diag),
        );
        assert_eq!(off_voice.loss_percent, None);
        assert_eq!(off_voice.jitter_ms, None);
        assert_eq!(off_voice.jitter_buffer_ms, None);
        assert_eq!(
            off_voice.status_note.as_deref(),
            Some("No active voice session")
        );

        // Local toggle-deafen while server_deafened=true preserves server_deafened and
        // never clobbers self_deafened.
        if let Some(me) = bridge.ui_state.servers[0]
            .members
            .iter_mut()
            .find(|m| m.is_self)
        {
            me.server_deafened = true;
            me.deafened = true;
            me.self_deafened = false;
        }
        bridge.dispatch_ui_action(UiAction::ToggleDeafen);
        bridge.dispatch_ui_action(UiAction::ToggleDeafen);
        let me = bridge.ui_state.servers[0]
            .members
            .iter()
            .find(|m| m.is_self)
            .unwrap();
        assert!(!me.self_deafened);
        assert!(me.server_deafened);
        assert!(me.deafened);
    }
    #[test]
    fn moderation_counts_from_zero_in_a_new_session() {
        let mut bridge = test_bridge();
        let change = |bridge: &mut ClientUiBridge, muted: bool, revision: i64| {
            bridge.project_member_voice_changed(
                Some("tab-a"),
                &json!({ "client_id": "cid-bob", "muted": muted, "deafened": false,
                         "revision": revision }),
            );
            bridge.ui_state.servers[0].members[1].server_muted
        };
        assert!(change(&mut bridge, true, 5));
        assert!(!change(&mut bridge, false, 6));
        assert!(!change(&mut bridge, true, 1), "older");

        // An older server forgets the count when Bob's session resumes.
        let joined = json!({ "client_id": "cid-bob", "unique_id": "uid-bob",
                             "nickname": "Bob", "resumed": true });
        bridge.project_user_joined(Some("tab-a"), &joined);
        assert!(change(&mut bridge, true, 1));

        // A restarted server forgets all of them.
        assert!(!change(&mut bridge, false, 6));
        bridge.event_disconnected(Some("tab-a"), "tab_disconnected", &json!("tab-a"));
        assert!(change(&mut bridge, true, 1));
    }

    #[test]
    fn nothing_is_shown_as_measured_before_it_was() {
        let mut bridge = test_bridge();
        let voice = &mut bridge.ui_state.voice;
        voice.peer_stats.push(PeerAudioStats {
            client_id: "cid-bob".to_owned(),
            ..PeerAudioStats::default()
        });
        for (client, is_self) in [("cid-alice", true), ("cid-bob", false)] {
            let stats = super::build_client_voice_stats(voice, true, client, "", is_self, None);
            assert_eq!(stats.loss_percent, None, "{client}");
            assert!(stats.status_note.is_some(), "{client}");
        }
    }

    #[test]
    fn a_typed_note_is_kept_for_its_person_however_the_dialog_ends() {
        let mut bridge = test_bridge();
        let open = |bridge: &mut ClientUiBridge, who: &str| {
            bridge.dispatch_ui_action(UiAction::OpenClientInfo {
                client_id: format!("cid-{who}"),
                unique_id: format!("uid-{who}"),
                nickname: who.to_owned(),
            });
        };
        let note = |bridge: &ClientUiBridge, who: &str| {
            let notes = bridge.app.get_settings().user_notes;
            notes.get(&format!("uid-{who}")).cloned()
        };
        // Close, X and Escape.
        open(&mut bridge, "bob");
        bridge.ui_state.client_info.local_note = "one".to_owned();
        bridge.ui_state.dialog = DialogState::None;
        bridge.dispatch_ui_action(UiAction::CloseDialog);
        bridge.drain_events();
        assert_eq!(note(&bridge, "bob").as_deref(), Some("one"));

        // Another person's dialog replaces it.
        open(&mut bridge, "bob");
        bridge.ui_state.client_info.local_note = "two".to_owned();
        open(&mut bridge, "alice");
        assert_eq!(note(&bridge, "bob").as_deref(), Some("two"));
        assert_eq!(note(&bridge, "alice"), None);

        // The connection drops.
        open(&mut bridge, "bob");
        bridge.ui_state.client_info.local_note = "three".to_owned();
        bridge.ui_state.servers[0].connected = false;
        bridge.drain_events();
        assert_eq!(bridge.ui_state.dialog, DialogState::None);
        assert_eq!(note(&bridge, "bob").as_deref(), Some("three"));
    }

    #[test]
    fn the_inspector_asks_for_the_chosen_session() {
        let mut bridge = test_bridge();
        let srv = &mut bridge.ui_state.servers[0];
        let mut phone = srv.members[1].clone();
        phone.client_id = "cid-bob-mobile".to_owned();
        srv.members.push(phone);
        srv.details_open = true;
        srv.selected_member_uid = Some("uid-bob".to_owned());
        srv.selected_member_client = "cid-bob-mobile".to_owned();
        let asked = |bridge: &mut ClientUiBridge| {
            bridge.drain_events();
            bridge.info_poll.inspector_target.clone().unwrap().1
        };
        assert_eq!(asked(&mut bridge), "cid-bob-mobile");
        // It leaves; the other session of the account is shown.
        bridge.ui_state.servers[0].members.pop();
        assert_eq!(asked(&mut bridge), "cid-bob");
    }

    #[test]
    fn the_connection_time_stops_when_the_person_leaves() {
        let mut bridge = test_bridge();
        bridge.dispatch_ui_action(UiAction::OpenClientInfo {
            client_id: "cid-bob".to_owned(),
            unique_id: "uid-bob".to_owned(),
            nickname: "Bob".to_owned(),
        });
        bridge.ui_state.client_info.now_unix = 1;
        bridge.ui_state.servers[0].members.pop();
        bridge.drain_events();
        assert_eq!(bridge.ui_state.client_info.now_unix, 1);
    }
}
