//! Runtime server configuration (`serverconfig.go`), server overview snapshots
//! (`server_overview.go`), ban list administration (`admin.go`), display name
//! updates (`display_name.go`), spoken name clips (`speech_names.go`), and
//! terminal/shutdown announcements (`terminal_events.go`).

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use noxa_auth::source_address_key;
use noxa_authorization::{Capability, Error as AuthzError};
use noxa_config::Config;
use noxa_netproto::{
    BanEntry, BanList, BanListResponse, DisplayNameSaved, DisplayNameSet, Frame,
    MSG_BAN_LIST_RESPONSE, MSG_DISPLAY_NAME_SAVED, MSG_EVENT, MSG_SERVER_CONFIG_RESPONSE,
    MSG_SPOKEN_NAME_DATA, MediaLimits, MessageType, ServerConfig, ServerConfigQuery,
    ServerOverview, SpokenNameData, SpokenNameGet, decode, normalize_display_name,
};
use noxa_speechnames::Error as SpeechError;
use noxa_store::BanRecord;
use serde::Serialize;

use crate::deps::ServerSettingsStore;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND, ERR_CODE_UNAVAILABLE, TcpServer,
    event_envelope,
};

/// Broadcast event type for scheduled shutdown countdowns.
pub const EVENT_SHUTDOWN_SCHEDULED: &str = "server_shutdown_scheduled";

/// Broadcast event type for display name changes.
pub const EVENT_NICKNAME_CHANGED: &str = "nickname_changed";

/// Per-account burst of new spoken-name syntheses (10 clips per 10 minutes).
pub const SPEECH_SYNTHESIS_BURST: usize = 10;

/// Sliding window for spoken-name synthesis rate limiting (10 minutes).
pub const SPEECH_SYNTHESIS_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Limit for a terminal event before closing a socket: waiting for the writes
/// before it and writing it.
pub const TERMINAL_EVENT_TIMEOUT: Duration = Duration::from_millis(150);

// --- Persisted Server Config Loader (serverconfig.go) ---

/// Applies administrator-managed persisted runtime settings onto `cfg`.
/// Missing keys retain their startup `config.yaml`/env values.
pub async fn load_persisted_server_config(
    cfg: &mut Config,
    settings: &dyn ServerSettingsStore,
) -> Result<(), String> {
    let mut loaded = cfg.clone();
    let base_keys = [
        "max_clients_override",
        "client_timeout_seconds",
        "default_opus_bitrate",
        "default_opus_fec",
        "default_opus_dtx",
        "default_opus_stereo",
    ];
    let media_keys = ["video_max_bitrate", "video_max_width", "video_max_height"];
    let mut all_keys = Vec::with_capacity(base_keys.len() + media_keys.len());
    all_keys.extend_from_slice(&base_keys);
    all_keys.extend_from_slice(&media_keys);

    let values = settings
        .get_plain_server_settings(&all_keys)
        .await
        .map_err(|e| format!("loading persisted server configuration: {e}"))?;

    let parse_int = |key: &str, value: &str, min: i64, max: i64| -> Result<i64, String> {
        let n: i64 = value
            .parse()
            .map_err(|_| format!("loading {key}: invalid persisted integer {value:?}"))?;
        if n < min || n > max {
            return Err(format!(
                "loading {key}: invalid persisted integer {value:?}"
            ));
        }
        Ok(n)
    };
    let parse_go_bool = |key: &str, value: &str| -> Result<bool, String> {
        match value {
            "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(true),
            "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(false),
            _ => Err(format!(
                "loading {key}: invalid persisted boolean {value:?}"
            )),
        }
    };

    if let Some(v) = values.get("max_clients_override").filter(|s| !s.is_empty()) {
        loaded.max_clients = parse_int("max_clients_override", v, 0, 100_000)?;
    }
    if let Some(v) = values
        .get("client_timeout_seconds")
        .filter(|s| !s.is_empty())
    {
        loaded.client_timeout_seconds = parse_int("client_timeout_seconds", v, 30, 86_400)?;
    }
    if let Some(v) = values.get("default_opus_bitrate").filter(|s| !s.is_empty()) {
        loaded.default_opus_bitrate = parse_int("default_opus_bitrate", v, 6_000, 510_000)?;
    }
    if let Some(v) = values.get("default_opus_fec").filter(|s| !s.is_empty()) {
        loaded.default_opus_fec = parse_go_bool("default_opus_fec", v)?;
    }
    if let Some(v) = values.get("default_opus_dtx").filter(|s| !s.is_empty()) {
        loaded.default_opus_dtx = parse_go_bool("default_opus_dtx", v)?;
    }
    if let Some(v) = values.get("default_opus_stereo").filter(|s| !s.is_empty()) {
        loaded.default_opus_stereo = parse_go_bool("default_opus_stereo", v)?;
    }

    let mut media_found = 0usize;
    if let Some(v) = values.get("video_max_bitrate") {
        media_found += 1;
        loaded.video_max_bitrate = parse_int("video_max_bitrate", v, 0, 100_000_000)?;
    }
    if let Some(v) = values.get("video_max_width") {
        media_found += 1;
        loaded.video_max_width = parse_int("video_max_width", v, 0, 16_383)?;
    }
    if let Some(v) = values.get("video_max_height") {
        media_found += 1;
        loaded.video_max_height = parse_int("video_max_height", v, 0, 16_383)?;
    }
    if media_found != 0 {
        let limits = MediaLimits {
            video_max_bitrate: loaded.video_max_bitrate,
            video_max_width: loaded.video_max_width,
            video_max_height: loaded.video_max_height,
        };
        if media_found != media_keys.len() || !limits.valid() {
            return Err("invalid or incomplete persisted media limits".to_string());
        }
    }
    *cfg = loaded;
    Ok(())
}

// --- Terminal Events & Shutdown Countdown (terminal_events.go) ---

#[derive(Debug, Serialize)]
pub(crate) struct ShutdownScheduledEvent {
    pub seconds: i64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub reconnect_jitter: i64,
}

fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

/// Rounds `after` up to whole seconds matching Go's `shutdownSeconds`.
#[must_use]
pub fn shutdown_seconds(after: Duration) -> i64 {
    let nanos = after.as_nanos();
    let rounded = nanos.saturating_add(999_999_999) / 1_000_000_000;
    i64::try_from(rounded).unwrap_or(i64::MAX)
}

/// Masks IP ban values (`ban_type == 0`) when the caller lacks `VIEW_REMOTE_ADDRESSES`.
#[must_use]
pub fn ban_value_for(ban: &BanRecord, show_addresses: bool) -> String {
    if ban.ban_type == 0 && !show_addresses {
        "hidden".to_string()
    } else {
        ban.value.clone()
    }
}

impl TcpServer {
    /// Returns the runtime [`ServerConfig`] snapshot.
    #[must_use]
    pub fn server_config(&self) -> ServerConfig {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        ServerConfig {
            max_clients: cfg.max_clients,
            client_timeout_seconds: cfg.client_timeout_seconds,
            opus_bitrate: cfg.default_opus_bitrate,
            opus_fec: cfg.default_opus_fec,
            opus_dtx: cfg.default_opus_dtx,
            opus_stereo: cfg.default_opus_stereo,
            media_limits_management: self.deps.media_limits_management,
        }
    }

    /// Returns the effective max-clients cap, honoring any persisted override.
    pub async fn effective_max_clients(&self) -> i64 {
        let max = {
            let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
            cfg.max_clients
        };
        if let Some(raw) = self.server_setting_plain("max_clients_override").await
            && let Ok(override_val) = raw.parse::<i64>()
            && override_val >= 0
        {
            return override_val;
        }
        max
    }

    /// Handles `MsgServerConfigQuery`.
    pub async fn handle_server_config_query(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        if let Err(err) = decode::<ServerConfigQuery>(Some(frame)) {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed server_config_query: {err}"),
                )
                .await;
        }
        if let Err(err) = self.require_role_access(client, 0, &Capability::MANAGE_SERVER) {
            return self.send_role_error(client, origin, err).await;
        }
        self.write_message(client, MSG_SERVER_CONFIG_RESPONSE, &self.server_config())
            .await
    }

    /// Handles `MsgServerConfigSet`.
    pub async fn handle_server_config_set(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ServerConfig>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed server_config_set: {err}"),
                    )
                    .await;
            }
        };
        // Serialize config saves and re-verify MANAGE_SERVER under config_save_mu
        // so a queued save cannot commit after the actor's role is revoked.
        let _save_guard = self.config_save_mu.lock().await;
        if let Err(err) = self.require_role_access(client, 0, &Capability::MANAGE_SERVER) {
            return self.send_role_error(client, origin, err).await;
        }
        match self
            .save_server_config_locked(&client.unique_id(), msg)
            .await
        {
            Ok(saved) => {
                drop(_save_guard);
                self.write_committed_reply(client, MSG_SERVER_CONFIG_RESPONSE, &saved)
                    .await
            }
            Err(AuthzError::RoleInvalid(_)) => {
                drop(_save_guard);
                self.send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid server configuration limits",
                )
                .await
            }
            Err(_) => {
                drop(_save_guard);
                self.send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "saving server configuration failed",
                )
                .await
            }
        }
    }

    /// Persists, publishes, and audits runtime server configuration changes.
    pub async fn save_server_config(
        &self,
        actor: &str,
        msg: ServerConfig,
    ) -> Result<ServerConfig, AuthzError> {
        let _save_guard = self.config_save_mu.lock().await;
        self.save_server_config_locked(actor, msg).await
    }

    async fn save_server_config_locked(
        &self,
        actor: &str,
        mut msg: ServerConfig,
    ) -> Result<ServerConfig, AuthzError> {
        if !msg.valid_limits() {
            return Err(AuthzError::RoleInvalid(None));
        }
        let Some(settings) = self.deps.settings.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        let mut values = HashMap::with_capacity(6);
        values.insert("max_clients_override".into(), msg.max_clients.to_string());
        values.insert(
            "client_timeout_seconds".into(),
            msg.client_timeout_seconds.to_string(),
        );
        values.insert("default_opus_bitrate".into(), msg.opus_bitrate.to_string());
        values.insert("default_opus_fec".into(), msg.opus_fec.to_string());
        values.insert("default_opus_dtx".into(), msg.opus_dtx.to_string());
        values.insert("default_opus_stereo".into(), msg.opus_stereo.to_string());

        settings
            .set_server_settings(&values, 0)
            .await
            .map_err(|e| {
                AuthzError::Unavailable(Some(format!("saving server configuration: {e}")))
            })?;
        {
            let mut cfg = self.cfg.write().unwrap_or_else(|e| e.into_inner());
            cfg.max_clients = msg.max_clients;
            cfg.client_timeout_seconds = msg.client_timeout_seconds;
            cfg.default_opus_bitrate = msg.opus_bitrate;
            cfg.default_opus_fec = msg.opus_fec;
            cfg.default_opus_dtx = msg.opus_dtx;
            cfg.default_opus_stereo = msg.opus_stereo;
        }
        self.audit(
            actor,
            "server_config_set",
            "server",
            &format!(
                "max_clients={} timeout={} opus={}",
                msg.max_clients, msg.client_timeout_seconds, msg.opus_bitrate
            ),
        )
        .await;
        msg.media_limits_management = self.deps.media_limits_management;
        Ok(msg)
    }

    /// Computes a point-in-time [`ServerOverview`] aggregating fresh RTT,
    /// packet-weighted audio loss, mean receiver jitter, and traffic history
    /// (`server_overview.go`).
    #[must_use]
    pub fn server_overview(&self, now: SystemTime) -> Option<ServerOverview> {
        let sm = self.deps.state.as_ref()?;
        let observed_at = now
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_millis() as i64;
        let mut result = ServerOverview {
            observed_at,
            ..Default::default()
        };
        let mut rtt = 0.0f64;
        let mut jitter = 0.0f64;
        let mut received = 0.0f64;
        let mut lost = 0.0f64;

        for client in self.all_clients() {
            if !client.is_authed() {
                continue;
            }
            let Some(member) = sm.get_client(&client.id()) else {
                continue;
            };
            result.clients += 1;
            let sample = client.overview_sample();
            if sample.rtt_known
                && sample.rtt_observed_at.is_some_and(|obs| {
                    now.duration_since(obs)
                        .is_ok_and(|age| age <= Duration::from_secs(30))
                })
            {
                rtt += (sample.rtt_ns as f64) / 1_000_000.0;
                result.latency_samples += 1;
            }
            if let Some(report) = sample.voice_telemetry
                && sample.voice_telemetry_at.is_some_and(|at| {
                    now.duration_since(at)
                        .is_ok_and(|age| age <= Duration::from_secs(15))
                })
                && sample.voice_telemetry_epoch == member.channel_epoch
                && report.channel_id == member.channel_id
                && member.channel_id > 0
            {
                for track in &report.tracks {
                    if !track.codec.is_empty()
                        && !track.codec.to_ascii_lowercase().starts_with("audio/")
                    {
                        continue;
                    }
                    if let (Some(rx), Some(tx_lost)) = (track.packets_received, track.packets_lost)
                    {
                        let non_neg_lost = tx_lost.max(0.0);
                        if rx + non_neg_lost > 0.0 {
                            received += rx;
                            lost += non_neg_lost;
                            result.loss_samples += 1;
                        }
                    }
                    if let (Some(j), Some(rx)) = (track.jitter_ms, track.packets_received)
                        && rx > 0.0
                    {
                        jitter += j;
                        result.jitter_samples += 1;
                    }
                }
            }
        }

        if result.latency_samples > 0 {
            result.latency_ms = Some(rtt / (result.latency_samples as f64));
        }
        if result.jitter_samples > 0 {
            result.jitter_ms = Some(jitter / (result.jitter_samples as f64));
        }
        if received + lost > 0.0 {
            result.loss_percent = Some(100.0 * lost / (received + lost));
        }
        if let Some(history) = self.deps.traffic_history.as_ref() {
            result.traffic = Some(history.snapshot());
        }
        Some(result)
    }

    // --- Ban List Administration (admin.go) ---

    /// Handles `MsgBanList`.
    pub async fn handle_ban_list(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        if let Err(err) = decode::<BanList>(Some(frame)) {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed ban_list: {err}"),
                )
                .await;
        }
        let evaluator = match self.require_role_access(client, 0, &Capability::BAN_MEMBERS) {
            Ok(e) => e,
            Err(err) => return self.send_role_error(client, origin, err).await,
        };
        let Some(ban_admin) = self.deps.ban_admin.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "ban store unavailable",
                )
                .await;
        };
        let bans = match ban_admin.list_bans().await {
            Ok(list) => list,
            Err(_) => {
                return self
                    .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "ban list failed")
                    .await;
            }
        };
        let show_addresses = evaluator
            .evaluate(client.user_id(), 0, &Capability::VIEW_REMOTE_ADDRESSES)
            .allowed;
        let entries = bans
            .iter()
            .map(|b| BanEntry {
                id: b.id,
                ban_type: i64::from(b.ban_type),
                value: ban_value_for(b, show_addresses),
                reason: b.reason.clone(),
                banned_by: b.banned_by.clone(),
                created_at: b.created_at.unix_timestamp(),
                expires_at: b.expires_at.map_or(0, |ts| ts.unix_timestamp()),
            })
            .collect();
        self.write_message(
            client,
            MSG_BAN_LIST_RESPONSE,
            &BanListResponse { bans: entries },
        )
        .await
    }

    // --- Display Name Changes (display_name.go) ---

    /// Handles `MsgDisplayNameSet`.
    pub async fn handle_display_name_set(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let Ok(msg) = decode::<DisplayNameSet>(Some(frame)) else {
            return self
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "malformed display name")
                .await;
        };
        let mut name = match normalize_display_name(&msg.nickname) {
            Ok(n) => n,
            Err(err) => {
                return self
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, &err.to_string())
                    .await;
            }
        };
        let Some(sm) = self.deps.state.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "state backend unavailable",
                )
                .await;
        };
        if let Err(err) = self.require_role_session(client) {
            return self.send_role_error(client, origin, err).await;
        }
        let touched_name: Option<String>;
        {
            let _meta = self.role_metadata_mu.lock().await;
            let _action = client.lock_role_request().await;
            let cid = client.id();
            if client.is_web_transport() {
                name = self.dedupe_nickname(&name, true, &cid);
            }
            let current = sm.get_client(&cid);
            if current.as_ref().is_some_and(|c| c.nickname == name) {
                return self
                    .write_metadata_reply(
                        client,
                        MSG_DISPLAY_NAME_SAVED,
                        &DisplayNameSaved {
                            client_id: cid,
                            nickname: name,
                        },
                    )
                    .await;
            }
            for member in sm.list_clients() {
                if member.client_id != cid && member.nickname == name {
                    return self
                        .send_metadata_error_for(
                            client,
                            origin,
                            ERR_CODE_MALFORMED,
                            "display name is already in use",
                        )
                        .await;
                }
            }
            if !sm.set_nickname(&cid, &name) {
                return self
                    .send_metadata_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "session unavailable",
                    )
                    .await;
            }
            client.set_nickname(&name);
            touched_name = Some(name.clone());
            let ev = DisplayNameSaved {
                client_id: cid,
                nickname: name,
            };
            #[derive(Serialize)]
            struct NickEvent<'a> {
                client_id: &'a str,
                nickname: &'a str,
            }
            let nick_ev = NickEvent {
                client_id: &ev.client_id,
                nickname: &ev.nickname,
            };
            if current.as_ref().is_some_and(|c| sm.presence_hidden(c)) {
                self.broadcast_to_admins(
                    EVENT_NICKNAME_CHANGED,
                    &nick_ev,
                    &client.unique_id(),
                    None,
                );
            } else {
                self.broadcast_event(EVENT_NICKNAME_CHANGED, &nick_ev);
            }
            self.write_metadata_reply(client, MSG_DISPLAY_NAME_SAVED, &ev)
                .await?;
        }
        if let (Some(sn), Some(n)) = (self.deps.speech_names.as_ref(), touched_name.as_deref()) {
            sn.touch(n);
        }
        Ok(())
    }

    // --- Spoken Name Synthesis (speech_names.go) ---

    fn allow_speech_synthesis(&self, client: &Client) -> bool {
        let key = if client.user_id() == 0 {
            format!("ip:{}", source_address_key(&client.remote_ip()))
        } else {
            format!("uid:{}", client.unique_id())
        };
        self.speech_synth_rate.allow(&key, Instant::now())
    }

    /// Handles `MsgSpokenNameGet`.
    pub async fn handle_spoken_name_get(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let Ok(msg) = decode::<SpokenNameGet>(Some(frame)) else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid spoken name request",
                )
                .await;
        };
        if (msg.language != "en" && msg.language != "de") || msg.client_id.len() > 128 {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid spoken name request",
                )
                .await;
        }
        let (Some(sn), Some(sm)) = (self.deps.speech_names.as_ref(), self.deps.state.as_ref())
        else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "spoken names unavailable",
                )
                .await;
        };
        if !sn.enabled() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "spoken names unavailable",
                )
                .await;
        }
        let evaluator = match self.require_role_session(client) {
            Ok(e) => e,
            Err(err) => return self.send_role_error(client, origin, err).await,
        };
        let nickname = sm
            .get_client(&msg.client_id)
            .filter(|member| {
                evaluator
                    .evaluate(
                        client.user_id(),
                        member.channel_id,
                        &Capability::VIEW_CHANNEL,
                    )
                    .allowed
                    && (!sm.presence_hidden(member)
                        || evaluator
                            .evaluate(client.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                            .allowed)
            })
            .map(|m| m.nickname)
            .unwrap_or_default();
        if nickname.is_empty() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_NOT_FOUND,
                    "no spoken name for this session",
                )
                .await;
        }
        let allow_cb = || self.allow_speech_synthesis(client);
        let mut reply = SpokenNameData {
            client_id: msg.client_id,
            language: msg.language.clone(),
            nickname: nickname.clone(),
            ..Default::default()
        };
        let (key, clip_res) = sn.clip(&msg.language, &nickname, &allow_cb);
        reply.key = key;
        match clip_res {
            Ok(wav) => {
                reply.data_base64 = BASE64_STANDARD.encode(wav);
            }
            Err(SpeechError::Pending) => {
                reply.pending = true;
            }
            Err(SpeechError::RateLimited) => {
                return self
                    .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "spoken names busy")
                    .await;
            }
            Err(SpeechError::Unspeakable) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_FOUND,
                        "nothing speakable in this name",
                    )
                    .await;
            }
            Err(SpeechError::Unavailable) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "spoken name unavailable",
                    )
                    .await;
            }
        }
        self.write_message(client, MSG_SPOKEN_NAME_DATA, &reply)
            .await
    }

    // --- Scheduled Shutdown & Terminal Events (terminal_events.go) ---

    /// Announces an orderly shutdown in `after`, storing the target deadline
    /// so clients connecting afterward also receive the countdown.
    pub fn announce_shutdown(&self, after: Duration) {
        let seconds = shutdown_seconds(after);
        if seconds < 1 {
            return;
        }
        let target = SystemTime::now()
            .checked_add(after)
            .unwrap_or_else(SystemTime::now);
        let target_nanos = target
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_nanos() as i64;
        self.shutdown_at_nanos.store(target_nanos, Ordering::SeqCst);
        tracing::info!(seconds, "announcing scheduled shutdown");
        self.broadcast_event(
            EVENT_SHUTDOWN_SCHEDULED,
            &ShutdownScheduledEvent {
                seconds,
                reconnect_jitter: self.reconnect_jitter_seconds(),
            },
        );
    }

    /// Returns the `server_shutdown_scheduled` event envelope if a shutdown is pending.
    #[must_use]
    pub fn pending_shutdown_event(&self, now: SystemTime) -> Option<Vec<u8>> {
        let at_nanos = self.shutdown_at_nanos.load(Ordering::SeqCst);
        if at_nanos <= 0 {
            return None;
        }
        let target = UNIX_EPOCH + Duration::from_nanos(at_nanos as u64);
        let rem = target.duration_since(now).ok()?;
        let seconds = shutdown_seconds(rem);
        if seconds < 1 {
            return None;
        }
        event_envelope(
            EVENT_SHUTDOWN_SCHEDULED,
            &ShutdownScheduledEvent {
                seconds,
                reconnect_jitter: self.reconnect_jitter_seconds(),
            },
        )
        .ok()
    }

    /// Best-effort bounded write of a terminal `MsgEvent` directly to `client`
    /// before closing its connection (`sendTerminalEvent` in `terminal_events.go`).
    pub async fn send_terminal_event<T: Serialize>(&self, client: &Client, event: &str, data: &T) {
        write_terminal_event(client, event, data).await;
    }
}

/// Without this event the client takes the close for a lost connection and
/// connects again, so it waits for a write that is under way.
pub(crate) async fn write_terminal_event<T: Serialize>(client: &Client, event: &str, data: &T) {
    let Ok(payload) = event_envelope(event, data) else {
        return;
    };
    let frame = Frame::new(MSG_EVENT.raw(), payload);
    let deadline = tokio::time::Instant::now() + TERMINAL_EVENT_TIMEOUT;
    let sent = match client.wmu.lock_timeout(TERMINAL_EVENT_TIMEOUT).await {
        Some(_guard) => {
            let left = deadline.duration_since(tokio::time::Instant::now());
            client.write_frame_with_timeout(&frame, left).await.is_ok()
        }
        None => false,
    };
    if !sent {
        tracing::warn!(client_id = %client.id(), event, "client closed without being told why");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::Deps;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt as _, DuplexStream, duplex};

    fn connected(server: &TcpServer, id: &str) -> (Arc<Client>, DuplexStream) {
        let (ours, line) = duplex(4096);
        let address = "127.0.0.1:1001".to_string();
        let client = Client::new(
            id.to_string(),
            address,
            false,
            String::new(),
            "tls",
            Some(Box::new(ours)),
        );
        client.set_identity(id, id, 1, false);
        server.register_client(&client);
        (client, line)
    }

    async fn everything(mut line: DuplexStream) -> String {
        let mut read = Vec::new();
        line.read_to_end(&mut read).await.unwrap();
        String::from_utf8_lossy(&read).into_owned()
    }

    /// A write that is just under way does not cost the client the reason, and
    /// a client that is stuck keeps neither the caller nor the others.
    #[tokio::test(start_paused = true)]
    async fn the_last_event_waits_for_a_write_under_way_but_not_long() {
        let server = TcpServer::new(Config::default(), Deps::default());
        let (busy, busy_line) = connected(&server, "busy");
        let (stuck, stuck_line) = connected(&server, "stuck");
        let _never_ends = stuck.wmu.lock().await;

        let started = tokio::time::Instant::now();
        server.send_terminal_event(&stuck, "kicked", &()).await;
        assert_eq!(started.elapsed().as_millis() / 10, 15);

        let writes = busy.wmu.lock().await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(writes);
        });
        server.shutdown(Duration::from_secs(5)).await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(400));
        assert!(busy.is_closed() && stuck.is_closed());
        assert!(everything(busy_line).await.contains("server_shutdown"));
        assert_eq!(everything(stuck_line).await, "");
    }

    /// Kick and ban, by both of their ways: a write under way is waited for,
    /// a stuck client is closed all the same.
    #[tokio::test(start_paused = true)]
    async fn a_removed_client_is_told_before_it_is_closed() {
        use crate::rules_moderation::KickEvent;
        let policy = noxa_authorization::RolePolicy {
            revision: 1,
            owner_id: 99,
            everyone_id: 1,
            roles: vec![noxa_authorization::Role {
                id: 1,
                name: "@everyone".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let evaluator = noxa_authorization::RoleEvaluator::new(policy).unwrap();
        let server = TcpServer::new(Config::default(), Deps::default());
        let content = crate::content_ext::ChatContentExtension::default();
        let roles = crate::role_admin_ext::RolesAdminExtension::default();
        for (ban, stuck) in [(false, false), (true, false), (false, true), (true, true)] {
            for by_roles in [false, true] {
                let (client, line) = connected(&server, "c-1");
                let writes = client.wmu.lock().await;
                let free = Duration::from_millis(if stuck { 60_000 } else { 50 });
                tokio::spawn(async move {
                    tokio::time::sleep(free).await;
                    drop(writes);
                });
                let reason = "be nice".to_string();
                let event = KickEvent {
                    from_server: true,
                    ban,
                    reason,
                    ..Default::default()
                };
                let started = tokio::time::Instant::now();
                if by_roles {
                    roles
                        .remove_role_session(&server, &client, &event, &evaluator)
                        .await;
                } else {
                    content
                        .remove_role_session_locked(&server, &client, &event)
                        .await;
                }
                assert!(client.is_closed());
                assert!(started.elapsed() < Duration::from_millis(200));
                let told = everything(line).await;
                assert_eq!(
                    told.contains("be nice"),
                    !stuck,
                    "{ban} {stuck} {by_roles}: {told}"
                );
            }
        }
    }
}
