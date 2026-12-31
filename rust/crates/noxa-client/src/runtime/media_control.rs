//! Voice, video, media control, managed relay, positional audio, spoken names,
//! media limits, and channel media roster runtime operations
//! (port of `client/audio_state.go`, `client/voice_diagnostics.go`,
//! `client/voice_queue.go`, `client/video_stream.go`, `client/relay.go`,
//! `client/positional.go`, `client/spoken_names.go`,
//! `client/media_control_ack.go`, `client/media_limits_management.go`,
//! `client/media_limits_update.go`, `client/media_roster.go`, and
//! `client/media_tabs.go`).

use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Weak;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, AudioStateSaved, AudioStateSet, Frame, IceCandidate, IceServer,
    MAX_VOICE_TELEMETRY_BYTES, MSG_AUDIO_STATE_SAVED, MSG_AUDIO_STATE_SET, MSG_ICE_CANDIDATE,
    MSG_MEDIA_CONTROL_SAVED, MSG_MEDIA_LIMITS_SAVED, MSG_MEDIA_LIMITS_SET, MSG_POSITION_UPDATE,
    MSG_PRIORITY_SPEAKER, MSG_RELAY_REQUEST, MSG_RELAY_RESPONSE, MSG_SCREEN_SHARE,
    MSG_SPOKEN_NAME_DATA, MSG_SPOKEN_NAME_GET, MSG_VIDEO_QUALITY, MSG_VIDEO_STREAM_CONTROL,
    MSG_VIDEO_STREAM_RESULT, MSG_VOICE_QUEUE_REQUEST, MSG_VOICE_QUEUE_RESULT, MSG_VOICE_TELEMETRY,
    MSG_WEBRTC_ANSWER, MSG_WEBRTC_OFFER, MSG_WHISPER_SET, MediaControlSaved, MediaLimits,
    MediaLimitsChanged, MediaLimitsSaved, PositionUpdate, PrioritySpeaker, RelayRequest,
    RelayResponse, ScreenShare, SpokenNameData, SpokenNameGet, VideoQuality, VideoStreamControl,
    VideoStreamResult, VoiceQueueRequest, VoiceQueueResult, VoiceTelemetry, WebRTCAnswer,
    WebRTCOffer, WhisperSet, decode, encode,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::e2ee::{
    CALL_MEDIA_SCOPE_TYPE, CallMediaStateCache, ERR_MEDIA_KEY_SCOPE, ERR_MEDIA_KEY_TARGET,
    MediaKeyRequest, MediaRosterEntry, check_call_media_key_target,
};

use super::conn::{ConnError, ConnManager, RELAY_GATE_ID};

// --- audio_state.go ---

/// Announces self mute/deafen on supporting servers; local controls still work
/// immediately on older servers (`SetAudioStateForTab`).
pub async fn set_audio_state(cm: &ConnManager, muted: bool, deafened: bool) -> Result<(), String> {
    let _guard = cm.audio_state_lock().await;
    let snap = cm.session_snapshot();
    if !snap.caps.audio_state {
        return Ok(());
    }
    if !snap.connected || snap.client_id.is_empty() {
        return Err("not authenticated".to_owned());
    }
    let effective_muted = muted || deafened;
    let frame = cm
        .request_on(
            snap.epoch,
            MSG_AUDIO_STATE_SET,
            MSG_AUDIO_STATE_SAVED,
            &AudioStateSet {
                muted: effective_muted,
                deafened,
            },
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    let saved = decode::<AudioStateSaved>(Some(&frame)).map_err(|e| e.to_string())?;
    if saved.client_id != snap.client_id
        || saved.muted != effective_muted
        || saved.deafened != deafened
    {
        return Err("audio state acknowledgement does not match the request".to_owned());
    }
    if !cm.is_epoch_active(snap.epoch) {
        return Err("connection changed while updating audio state".to_owned());
    }
    Ok(())
}

// --- voice_diagnostics.go ---

/// Sends voice session telemetry after capability negotiation, pinning to the
/// captured connection epoch and trimming tracks if JSON exceeds
/// [`MAX_VOICE_TELEMETRY_BYTES`] (`ReportVoiceDiagnosticsForTab`).
pub async fn report_voice_diagnostics(
    cm: &ConnManager,
    mut report: VoiceTelemetry,
    client_version: &str,
) -> Result<(), String> {
    let snap = cm.session_snapshot();
    if !snap.caps.voice_telemetry {
        return Ok(());
    }
    if !snap.connected {
        return Err("not connected".to_owned());
    }
    report.client_version = client_version.to_owned();
    if !report.valid() {
        return Err("invalid voice diagnostics".to_owned());
    }
    loop {
        let frame = encode(MSG_VOICE_TELEMETRY, &report).map_err(|e| e.to_string())?;
        if frame.payload.len() <= MAX_VOICE_TELEMETRY_BYTES {
            break;
        }
        if report.tracks.is_empty() {
            return Err("voice diagnostics exceed payload limit".to_owned());
        }
        report.tracks.pop();
        report.truncated = true;
    }
    cm.write_on(snap.epoch, MSG_VOICE_TELEMETRY, &report)
        .await
        .map_err(|e| e.to_string())
}

// --- voice_queue.go ---

/// Executes a voice queue request and verifies the acknowledgement matches
/// (`VoiceQueueForTab`).
pub async fn voice_queue(
    cm: &ConnManager,
    request: VoiceQueueRequest,
) -> Result<VoiceQueueResult, String> {
    let frame = cm
        .request(
            MSG_VOICE_QUEUE_REQUEST,
            MSG_VOICE_QUEUE_RESULT,
            &request,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    let result = decode::<VoiceQueueResult>(Some(&frame)).map_err(|e| e.to_string())?;
    if result.channel_id != request.channel_id || result.action != request.action {
        return Err("voice queue acknowledgement mismatch".to_owned());
    }
    Ok(result)
}

// --- video_stream.go ---

/// Validates a client HEVC level_id against ITU-T H.265 table A.8
/// (`validClientHEVCLevel`).
#[must_use]
pub const fn valid_client_hevc_level(level: u8) -> bool {
    matches!(
        level,
        30 | 60 | 63 | 90 | 93 | 120 | 123 | 150 | 153 | 156 | 180 | 183 | 186
    )
}

/// Validates offered video codecs and HEVC level (`validClientVideoCodecs`).
#[must_use]
pub fn valid_client_video_codecs(codecs: &[String], level: u8, hevc_supported: bool) -> bool {
    if codecs.is_empty() || codecs.len() > 3 || !codecs.iter().any(|c| c == "vp8") {
        return false;
    }
    let mut seen = HashSet::with_capacity(codecs.len());
    for codec in codecs {
        if !matches!(codec.as_str(), "vp8" | "h264" | "h265") || !seen.insert(codec.as_str()) {
            return false;
        }
    }
    if seen.contains("h265") {
        hevc_supported && valid_client_hevc_level(level)
    } else {
        level == 0
    }
}

/// Sends an acknowledged `VideoStreamControl` request pinned to the current
/// connection epoch and validates the full catalog response
/// (`VideoStreamControlForTab`).
pub async fn video_stream_control(
    cm: &ConnManager,
    mut msg: VideoStreamControl,
) -> Result<VideoStreamResult, String> {
    let snap = cm.session_snapshot();
    if !snap.connected {
        return Err("not connected".to_owned());
    }
    let source_supported = snap.caps.stream_source_quality;
    let codec_supported = snap.caps.stream_codec;
    let recovery_supported = snap.caps.stream_receiver_recovery;
    let codec_refresh_supported = snap.caps.stream_codec_refresh;
    let hevc_supported = snap.caps.stream_hevc && source_supported && codec_supported;
    let is_roles = snap.authorization_model == AUTHORIZATION_MODEL_ROLES_V1;

    if msg.action == "receiver_reset"
        && (!recovery_supported
            || !is_roles
            || snap.client_id.is_empty()
            || msg.publisher_id.is_empty()
            || (msg.slot != "cam" && msg.slot != "screen")
            || msg.generation == 0
            || msg.session == 0
            || msg.revision == 0
            || !msg.active
            || !msg.jpeg.is_empty())
    {
        return Err("invalid or unsupported receiver recovery".to_owned());
    }
    if (!msg.quality_mode.is_empty() && msg.quality_mode != "source")
        || (!msg.quality_mode.is_empty() && msg.action != "publish")
    {
        return Err("invalid publication quality mode".to_owned());
    }
    if msg.quality_mode == "source" && (!source_supported || !is_roles || snap.client_id.is_empty())
    {
        return Err("source quality publications are not supported by this server".to_owned());
    }
    if (msg.codec_revision != 0
        && (!hevc_supported
            || msg.action != "publish"
            || !msg.active
            || msg.quality_mode != "source"
            || msg.codecs.is_empty()))
        || (msg.action == "publish"
            && msg.codecs.iter().any(|c| c == "h265")
            && msg.codec_revision == 0)
    {
        return Err("invalid publication codec revision".to_owned());
    }
    if !msg.codecs.is_empty() || msg.hevc_level_id != 0 {
        if msg.action == "publish"
            && msg.active
            && msg.generation != 0
            && (!codec_refresh_supported || msg.quality_mode != "source")
        {
            return Err("in-place video codec refresh is not supported".to_owned());
        }
        if !codec_supported
            || !is_roles
            || snap.client_id.is_empty()
            || (msg.action != "publish" && msg.action != "watch")
            || !valid_client_video_codecs(&msg.codecs, msg.hevc_level_id, hevc_supported)
        {
            return Err("invalid or unsupported video codec capabilities".to_owned());
        }
    }
    if msg.action == "publish" || msg.action == "preview_upload" {
        msg.publisher_id = snap.client_id.clone();
    }

    let frame = cm
        .request_on(
            snap.epoch,
            MSG_VIDEO_STREAM_CONTROL,
            MSG_VIDEO_STREAM_RESULT,
            &msg,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;

    let after = cm.session_snapshot();
    if !after.connected || after.epoch != snap.epoch || after.client_id != snap.client_id {
        return Err("stream connection changed".to_owned());
    }

    let raw: serde_json::Map<String, Value> =
        serde_json::from_slice(&frame.payload).map_err(|e| e.to_string())?;
    for key in [
        "action",
        "publisher_id",
        "slot",
        "generation",
        "revision",
        "session",
        "active",
        "streams",
        "preview_at",
    ] {
        match raw.get(key) {
            Some(v) if !v.is_null() => {}
            // Rust servers up to 0.7.64 write null for an empty list.
            Some(_) if matches!(key, "streams") => {}
            _ => return Err("incomplete video stream acknowledgement".to_owned()),
        }
    }

    let result = decode::<VideoStreamResult>(Some(&frame)).map_err(|e| e.to_string())?;
    let new_publication = msg.action == "publish" && msg.active && msg.generation == 0;
    if result.action != msg.action
        || result.publisher_id != msg.publisher_id
        || result.slot != msg.slot
        || result.revision != msg.revision
        || result.active != msg.active
        || (msg.action == "list" && result.session == 0)
        || (msg.action != "list" && result.session != msg.session)
        || (msg.action == "publish" && msg.active && result.generation == 0)
        || (!new_publication && result.generation != msg.generation)
    {
        return Err("video stream acknowledgement does not match request".to_owned());
    }
    if (!result.quality_mode.is_empty() && result.quality_mode != "source")
        || (msg.action == "publish"
            && msg.active
            && msg.quality_mode == "source"
            && (result.quality_mode != "source" || result.upload_active.is_none()))
    {
        return Err("invalid source quality acknowledgement".to_owned());
    }
    if (!result.codec.is_empty()
        && (msg.action != "publish"
            || (result.codec != "vp8"
                && result.codec != "h264"
                && (result.codec != "h265" || !hevc_supported))))
        || (msg.action == "publish"
            && msg.active
            && !msg.codecs.is_empty()
            && !msg.codecs.iter().any(|c| c == &result.codec))
    {
        return Err("invalid publication codec acknowledgement".to_owned());
    }
    if result.codec_revision != msg.codec_revision {
        return Err("invalid publication codec revision acknowledgement".to_owned());
    }
    if (result.codec == "h265"
        && (!valid_client_hevc_level(result.hevc_level_id)
            || result.hevc_level_id != msg.hevc_level_id))
        || (result.codec != "h265" && result.hevc_level_id != 0)
    {
        return Err("invalid publication HEVC level".to_owned());
    }
    for stream in &result.streams {
        let bad_codec_rev = stream.codec_revision != 0
            && (!hevc_supported || stream.publisher_id != snap.client_id);
        let bad_hevc = (stream.codec == "h265" && !valid_client_hevc_level(stream.hevc_level_id))
            || (stream.codec != "h265" && stream.hevc_level_id != 0);
        let bad_basics = stream.publisher_id.is_empty()
            || stream.generation == 0
            || (stream.slot != "cam" && stream.slot != "screen");
        let bad_quality = (!stream.quality_mode.is_empty() && stream.quality_mode != "source")
            || (stream.upload_active.is_some() && stream.publisher_id != snap.client_id);
        let bad_codec = !stream.codec.is_empty()
            && (stream.publisher_id != snap.client_id
                || (stream.codec != "vp8"
                    && stream.codec != "h264"
                    && (stream.codec != "h265" || !hevc_supported)));
        if bad_codec_rev || bad_hevc || bad_basics || bad_quality || bad_codec {
            return Err("invalid video stream catalog".to_owned());
        }
    }
    Ok(result)
}

// --- relay.go ---

/// Refreshes the managed TURN relay lease if due on `epoch` (`refreshRelay`).
pub async fn refresh_relay(cm: &ConnManager, epoch: u64) -> Result<(), String> {
    let gate = cm.request_gate(RELAY_GATE_ID);
    let _guard = gate.lock().await;

    let Some(due) = cm.relay_refresh_due(epoch) else {
        return Ok(());
    };
    if !due {
        return Ok(());
    }

    let req = RelayRequest {
        action: "refresh".to_owned(),
        ..Default::default()
    };
    let frame = match cm
        .request_on(
            epoch,
            MSG_RELAY_REQUEST,
            MSG_RELAY_RESPONSE,
            &req,
            Duration::from_secs(10),
        )
        .await
    {
        Ok(f) => f,
        Err(err) => {
            cm.defer_relay_refresh(epoch, Duration::from_secs(15));
            return Err(err.to_string());
        }
    };

    let lease = decode::<RelayResponse>(Some(&frame)).map_err(|e| e.to_string())?;
    let max_lease_ms = i64::try_from(Duration::from_secs(3600).as_millis()).unwrap_or(3_600_000);
    let lease_span = lease.expires_at.checked_sub(lease.issued_at);
    if lease.action != "refresh"
        || lease.generation == 0
        || lease.expires_at <= lease.server_time
        || lease_span.is_none_or(|span| span > max_lease_ms)
        || lease.refresh_at >= lease.expires_at
        || lease.ice_servers.is_empty()
    {
        return Err("invalid relay lease".to_owned());
    }

    let delta_ms = lease.refresh_at.saturating_sub(lease.server_time);
    let next_wait = if delta_ms > 0 {
        Duration::from_millis(u64::try_from(delta_ms).unwrap_or(u64::MAX))
            .max(Duration::from_secs(5))
    } else {
        Duration::from_secs(5)
    };
    let next_refresh = Instant::now() + next_wait;
    let changed = cm.install_relay_lease(epoch, lease, next_refresh)?;
    if changed {
        cm.emit("relay_changed", Value::String(String::new()));
    }
    Ok(())
}

/// Spawns the background relay-lease renewal loop for `epoch` using a `Weak`
/// manager reference (`relayRenewalLoop`), dynamically pacing sleeps to the
/// lease's `refresh_at` deadline (clamped to `[1s, 30s]`).
pub fn spawn_relay_renewal_loop(cm: Weak<ConnManager>, epoch: u64) {
    tokio::spawn(async move {
        loop {
            let Some(manager) = cm.upgrade() else {
                return;
            };
            if !manager.is_managed_relay_active(epoch) {
                return;
            }
            let _ = refresh_relay(&manager, epoch).await;
            let Some(sleep_dur) = manager.next_relay_renewal_sleep(epoch) else {
                return;
            };
            drop(manager);
            tokio::time::sleep(sleep_dur).await;
        }
    });
}

/// Refreshes and returns the current relay lease metadata with ICE credentials
/// stripped (`GetRelayLeaseForTab`).
pub async fn get_relay_lease(cm: &ConnManager) -> Result<RelayResponse, String> {
    let epoch = cm.current_epoch();
    refresh_relay(cm, epoch).await?;
    let mut lease = cm.relay_lease_snapshot();
    lease.ice_servers.clear();
    Ok(lease)
}

/// Revokes relay lease(s) on the server (`RevokeRelayForTab`).
pub async fn revoke_relay(
    cm: &ConnManager,
    session_id: &str,
    all_sessions: bool,
) -> Result<(), String> {
    let req = RelayRequest {
        action: "revoke".to_owned(),
        session_id: session_id.to_owned(),
        all_sessions,
    };
    cm.request(
        MSG_RELAY_REQUEST,
        MSG_RELAY_RESPONSE,
        &req,
        Duration::from_secs(10),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

// --- positional.go ---

/// Local positional audio payload read from `<settings_dir>/positional/input.json`
/// (`PositionalInput`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PositionalInput {
    #[serde(default)]
    pub channel_id: i64,
    #[serde(default)]
    pub context: String,
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
    #[serde(default)]
    pub z: f64,
    #[serde(default)]
    pub forward: [f64; 3],
    #[serde(default)]
    pub up: [f64; 3],
}

impl PositionalInput {
    #[must_use]
    pub fn position_update(&self) -> PositionUpdate {
        PositionUpdate {
            channel_id: self.channel_id,
            context: self.context.clone(),
            x: self.x,
            y: self.y,
            z: self.z,
        }
    }
}

/// Returns `<settings_dir>/positional/input.json` (`PositionalInputPath`).
#[must_use]
pub fn positional_input_path(settings_file: &Path) -> Option<PathBuf> {
    if settings_file.as_os_str().is_empty() {
        return None;
    }
    let dir = settings_file.parent()?;
    Some(dir.join("positional").join("input.json"))
}

/// Reads fresh, bounded local positional input confined to its parent directory
/// using `cap_std::fs::Dir` (`ReadPositionalInput`).
pub fn read_positional_input(
    enabled: bool,
    settings_file: &Path,
) -> Result<PositionalInput, String> {
    if !enabled {
        return Err("positional audio is disabled".to_owned());
    }
    let Some(path) = positional_input_path(settings_file) else {
        return Err("positional input unavailable".to_owned());
    };
    let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) else {
        return Err("positional input unavailable".to_owned());
    };
    let root = Dir::open_ambient_dir(parent, ambient_authority())
        .map_err(|_| "no positional input".to_owned())?;
    let file = root
        .open(file_name)
        .map_err(|_| "no positional input".to_owned())?;
    let meta = file
        .metadata()
        .map_err(|_| "positional input is stale or invalid".to_owned())?;
    if !meta.is_file() || meta.len() > 4096 {
        return Err("positional input is stale or invalid".to_owned());
    }
    let modified: SystemTime = meta
        .modified()
        .map_err(|_| "positional input is stale or invalid".to_owned())?
        .into_std();
    let now = SystemTime::now();
    if let Ok(age) = now.duration_since(modified) {
        if age > Duration::from_secs(2) {
            return Err("positional input is stale or invalid".to_owned());
        }
    } else if let Ok(ahead) = modified.duration_since(now)
        && ahead > Duration::from_secs(1)
    {
        return Err("positional input is stale or invalid".to_owned());
    }

    let mut data = Vec::new();
    file.take(4097)
        .read_to_end(&mut data)
        .map_err(|_| "invalid positional input".to_owned())?;
    if data.len() > 4096 {
        return Err("invalid positional input".to_owned());
    }
    let input: PositionalInput =
        serde_json::from_slice(&data).map_err(|_| "invalid positional input".to_owned())?;
    if !input.position_update().valid_position() {
        return Err("invalid positional input".to_owned());
    }

    let mut front_len_sq = 0.0_f64;
    let mut up_len_sq = 0.0_f64;
    let mut dot = 0.0_f64;
    for i in 0..3 {
        let f = input.forward[i];
        let u = input.up[i];
        if !f.is_finite() || !u.is_finite() {
            return Err("invalid listener orientation".to_owned());
        }
        front_len_sq += f * f;
        up_len_sq += u * u;
        dot += f * u;
    }
    if !(0.5..=1.5).contains(&front_len_sq) || !(0.5..=1.5).contains(&up_len_sq) || dot.abs() > 0.1
    {
        return Err("listener orientation must use orthogonal unit vectors".to_owned());
    }
    Ok(input)
}

/// Publishes a validated positional update to the server (`PublishPositionForTab`).
pub async fn publish_position(
    cm: &ConnManager,
    enabled: bool,
    position: PositionUpdate,
) -> Result<(), String> {
    if !enabled || position.channel_id <= 0 || !position.valid_position() {
        return Err("invalid or disabled positional input".to_owned());
    }
    cm.write(MSG_POSITION_UPDATE, &position)
        .await
        .map_err(|e| e.to_string())
}

// --- spoken_names.go ---

/// Maximum spoken-name WAV clip size: 44-byte RIFF header + 4 s of 24 kHz PCM16
/// (`maxSpokenNameBytes`).
pub const MAX_SPOKEN_NAME_BYTES: usize = 44 + 4 * 24_000 * 2;

/// Fetches the spoken name clip for a session present on the server
/// (`GetSpokenNameForTab`).
pub async fn get_spoken_name(
    cm: &ConnManager,
    client_id: &str,
    language: &str,
) -> Result<SpokenNameData, String> {
    if language != "en" && language != "de" {
        return Err("unsupported language".to_owned());
    }
    let snap = cm.session_snapshot();
    if !snap.caps.spoken_names {
        return Err("server spoken names unavailable".to_owned());
    }
    if !snap.connected {
        return Err("not connected".to_owned());
    }
    let req = SpokenNameGet {
        client_id: client_id.to_owned(),
        language: language.to_owned(),
    };
    let frame = cm
        .request_on(
            snap.epoch,
            MSG_SPOKEN_NAME_GET,
            MSG_SPOKEN_NAME_DATA,
            &req,
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    let data = decode::<SpokenNameData>(Some(&frame)).map_err(|e| e.to_string())?;
    if data.client_id != client_id || data.language != language || data.nickname.is_empty() {
        return Err("invalid spoken name".to_owned());
    }
    if data.pending {
        return Ok(SpokenNameData {
            client_id: client_id.to_owned(),
            language: language.to_owned(),
            nickname: data.nickname,
            pending: true,
            ..Default::default()
        });
    }
    let raw = BASE64_STD
        .decode(data.data_base64.as_bytes())
        .map_err(|_| "invalid spoken name".to_owned())?;
    if raw.len() > MAX_SPOKEN_NAME_BYTES || !raw.starts_with(b"RIFF") || data.key.len() != 64 {
        return Err("invalid spoken name".to_owned());
    }
    Ok(data)
}

// --- media_control_ack.go ---

/// Executes a media control mutation (priority speaker, whisper, screen share,
/// or video quality), awaiting `MediaControlSaved` in role mode (`mediaControl`).
pub async fn media_control(cm: &ConnManager, mut want: MediaControlSaved) -> Result<(), String> {
    let snap = cm.session_snapshot();
    let ack = snap.authorization_model == AUTHORIZATION_MODEL_ROLES_V1;
    if !ack {
        return match want.operation {
            MSG_PRIORITY_SPEAKER => cm
                .write_on(
                    snap.epoch,
                    MSG_PRIORITY_SPEAKER,
                    &PrioritySpeaker {
                        active: want.active,
                        ack_requested: false,
                    },
                )
                .await
                .map_err(|e| e.to_string()),
            MSG_WHISPER_SET => cm
                .write_on(
                    snap.epoch,
                    MSG_WHISPER_SET,
                    &WhisperSet {
                        unique_ids: want.unique_ids,
                        channel_ids: want.channel_ids,
                        active: want.active,
                        ack_requested: false,
                    },
                )
                .await
                .map_err(|e| e.to_string()),
            MSG_SCREEN_SHARE => cm
                .write_on(
                    snap.epoch,
                    MSG_SCREEN_SHARE,
                    &ScreenShare {
                        active: want.active,
                        max_height: want.max_height,
                        ack_requested: false,
                    },
                )
                .await
                .map_err(|e| e.to_string()),
            MSG_VIDEO_QUALITY => cm
                .write_on(
                    snap.epoch,
                    MSG_VIDEO_QUALITY,
                    &VideoQuality {
                        quality: want.quality,
                        ack_requested: false,
                        publisher_id: want.publisher_id,
                        slot: want.slot,
                        generation: want.generation,
                        session: want.session,
                    },
                )
                .await
                .map_err(|e| e.to_string()),
            _ => Err("unsupported media control".to_owned()),
        };
    }

    want.client_id = snap.client_id;
    if want.client_id.is_empty() {
        return Err("not authenticated".to_owned());
    }
    let timeout = Duration::from_secs(10);
    let frame = match want.operation {
        MSG_PRIORITY_SPEAKER => {
            cm.request_on(
                snap.epoch,
                MSG_PRIORITY_SPEAKER,
                MSG_MEDIA_CONTROL_SAVED,
                &PrioritySpeaker {
                    active: want.active,
                    ack_requested: true,
                },
                timeout,
            )
            .await
        }
        MSG_WHISPER_SET => {
            cm.request_on(
                snap.epoch,
                MSG_WHISPER_SET,
                MSG_MEDIA_CONTROL_SAVED,
                &WhisperSet {
                    unique_ids: want.unique_ids.clone(),
                    channel_ids: want.channel_ids.clone(),
                    active: want.active,
                    ack_requested: true,
                },
                timeout,
            )
            .await
        }
        MSG_SCREEN_SHARE => {
            cm.request_on(
                snap.epoch,
                MSG_SCREEN_SHARE,
                MSG_MEDIA_CONTROL_SAVED,
                &ScreenShare {
                    active: want.active,
                    max_height: want.max_height,
                    ack_requested: true,
                },
                timeout,
            )
            .await
        }
        MSG_VIDEO_QUALITY => {
            cm.request_on(
                snap.epoch,
                MSG_VIDEO_QUALITY,
                MSG_MEDIA_CONTROL_SAVED,
                &VideoQuality {
                    quality: want.quality.clone(),
                    ack_requested: true,
                    publisher_id: want.publisher_id.clone(),
                    slot: want.slot.clone(),
                    generation: want.generation,
                    session: want.session,
                },
                timeout,
            )
            .await
        }
        _ => return Err("unsupported media control".to_owned()),
    }
    .map_err(|e| e.to_string())?;

    validate_media_control_reply(&frame, &want)
}

/// Validates that `frame` carries every required non-null field of
/// [`MediaControlSaved`] and matches `want` exactly (`validateMediaControlReply`).
pub fn validate_media_control_reply(frame: &Frame, want: &MediaControlSaved) -> Result<(), String> {
    let raw: serde_json::Map<String, Value> =
        serde_json::from_slice(&frame.payload).map_err(|e| e.to_string())?;
    for key in [
        "operation",
        "client_id",
        "active",
        "max_height",
        "quality",
        "unique_ids",
        "channel_ids",
    ] {
        match raw.get(key) {
            Some(v) if !v.is_null() => {}
            // Rust servers up to 0.7.64 write null for an empty list.
            Some(_) if matches!(key, "unique_ids" | "channel_ids") => {}
            _ => return Err("incomplete media control acknowledgement".to_owned()),
        }
    }
    let saved = decode::<MediaControlSaved>(Some(frame)).map_err(|e| e.to_string())?;
    if saved.operation != want.operation
        || saved.client_id != want.client_id
        || saved.active != want.active
        || saved.max_height != want.max_height
        || saved.quality != want.quality
        || saved.publisher_id != want.publisher_id
        || saved.slot != want.slot
        || saved.generation != want.generation
        || saved.session != want.session
        || saved.unique_ids != want.unique_ids
        || saved.channel_ids != want.channel_ids
    {
        return Err("media control acknowledgement does not match the request".to_owned());
    }
    Ok(())
}

// --- media_limits_management.go & media_limits_update.go ---

/// Replaces video publishing ceilings on the server (`setMediaLimits`).
pub async fn set_media_limits(
    cm: &ConnManager,
    limits: MediaLimits,
) -> Result<MediaLimitsSaved, String> {
    if !limits.valid() {
        return Err("invalid media limits".to_owned());
    }
    let frame = cm
        .request(
            MSG_MEDIA_LIMITS_SET,
            MSG_MEDIA_LIMITS_SAVED,
            &limits,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    if !has_complete_media_limit_fields(&frame.payload) {
        return Err("incomplete media limits acknowledgement".to_owned());
    }
    let saved = decode::<MediaLimitsSaved>(Some(&frame)).map_err(|e| e.to_string())?;
    if !saved.limits.valid() {
        return Err("invalid media limits acknowledgement".to_owned());
    }
    Ok(saved)
}

/// Decodes and validates a server-pushed `MediaLimitsChanged` frame
/// (`decodeMediaLimitsChanged`).
pub fn decode_media_limits_changed(frame: &Frame) -> Result<MediaLimitsChanged, String> {
    if !has_complete_media_limit_fields(&frame.payload) {
        return Err("incomplete media limits update".to_owned());
    }
    let update = decode::<MediaLimitsChanged>(Some(frame)).map_err(|e| e.to_string())?;
    if update.revision == 0 || !update.limits.valid() {
        return Err("invalid media limits update".to_owned());
    }
    Ok(update)
}

/// Checks whether an `AuthResponse` frame's nested `media_limits` object
/// contains all three required non-null limit fields (`hasCompleteAuthMediaLimits`).
#[must_use]
pub fn has_complete_auth_media_limits(frame: &Frame) -> bool {
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&frame.payload) else {
        return false;
    };
    let Some(limits_val) = map.get("media_limits") else {
        return false;
    };
    let Ok(bytes) = serde_json::to_vec(limits_val) else {
        return false;
    };
    has_complete_media_limit_fields(&bytes)
}

/// Checks whether a JSON object contains non-null `video_max_bitrate`,
/// `video_max_width`, and `video_max_height` (`hasCompleteMediaLimitFields`).
#[must_use]
pub fn has_complete_media_limit_fields(payload: &[u8]) -> bool {
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(payload) else {
        return false;
    };
    for key in ["video_max_bitrate", "video_max_width", "video_max_height"] {
        match map.get(key) {
            Some(v) if !v.is_null() => {}
            _ => return false,
        }
    }
    true
}

// --- media_roster.go ---

/// Maximum remembered channels for departed sessions (`mediaRosterLastChannelMax`).
pub const MEDIA_ROSTER_LAST_CHANNEL_MAX: usize = 256;

/// Defensive upper bound on tracked sessions in a single connection's roster.
pub const MAX_MEDIA_ROSTER_ENTRIES: usize = 16_384;

/// Native channel roster used to validate media-key targets before sealing
/// (`client/media_roster.go`).
#[derive(Debug, Default, Clone)]
pub struct MediaRoster {
    entries: HashMap<String, MediaRosterEntry>,
    last_channel: HashMap<String, i64>,
}

#[derive(Deserialize)]
struct RosterClientWire {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    unique_id: String,
    #[serde(default)]
    media_device: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    channel_id: i64,
}

#[derive(Deserialize)]
struct RosterChannelNodeWire {
    #[serde(default)]
    clients: Option<Vec<Option<RosterClientWire>>>,
    #[serde(default)]
    children: Option<Vec<Option<RosterChannelNodeWire>>>,
}

#[derive(Deserialize)]
struct RosterSnapshotWire {
    #[serde(default)]
    root_channels: Option<Vec<Option<RosterChannelNodeWire>>>,
    #[serde(default)]
    unassigned_clients: Option<Vec<Option<RosterClientWire>>>,
}

#[derive(Deserialize)]
struct RosterEventDataWire {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    unique_id: Option<String>,
    #[serde(default)]
    channel_id: Option<i64>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    media_device: Option<String>,
}

#[derive(Deserialize)]
struct RosterEventWire {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    data: Option<RosterEventDataWire>,
}

impl MediaRoster {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.last_channel.clear();
    }

    #[must_use]
    pub fn entries(&self) -> &HashMap<String, MediaRosterEntry> {
        &self.entries
    }

    /// Replaces the roster from an authoritative snapshot (`noteRosterSnapshot`).
    pub fn note_snapshot(&mut self, payload: &[u8]) {
        let Ok(snap) = serde_json::from_slice::<RosterSnapshotWire>(payload) else {
            return;
        };
        let mut roster = HashMap::new();
        fn add(roster: &mut HashMap<String, MediaRosterEntry>, c: Option<RosterClientWire>) {
            let Some(c) = c else { return };
            if c.client_id.is_empty() || roster.len() >= MAX_MEDIA_ROSTER_ENTRIES {
                return;
            }
            roster.insert(
                c.client_id,
                MediaRosterEntry {
                    unique_id: c.unique_id,
                    device: c.media_device,
                    status: c.status,
                    channel: c.channel_id,
                },
            );
        }
        fn visit(
            roster: &mut HashMap<String, MediaRosterEntry>,
            nodes: Option<Vec<Option<RosterChannelNodeWire>>>,
        ) {
            let Some(nodes) = nodes else { return };
            for node in nodes.into_iter().flatten() {
                if let Some(clients) = node.clients {
                    for c in clients {
                        add(roster, c);
                    }
                }
                visit(roster, node.children);
            }
        }
        visit(&mut roster, snap.root_channels);
        if let Some(unassigned) = snap.unassigned_clients {
            for c in unassigned {
                add(&mut roster, c);
            }
        }
        self.entries = roster;
        self.last_channel.clear();
    }

    /// Applies an incremental membership event (`noteRosterEvent`).
    pub fn note_event(&mut self, payload: &str) {
        let Ok(env) = serde_json::from_str::<RosterEventWire>(payload) else {
            return;
        };
        let Some(d) = env.data else { return };
        if d.client_id.is_empty() {
            return;
        }
        let existing = self.entries.contains_key(&d.client_id);
        match env.kind.as_str() {
            "user_joined" => {
                if !existing && self.entries.len() >= MAX_MEDIA_ROSTER_ENTRIES {
                    return;
                }
                let mut entry = self.entries.get(&d.client_id).cloned().unwrap_or_default();
                let mut channel = entry.channel;
                if let Some(last) = self.last_channel.remove(&d.client_id) {
                    channel = last;
                }
                if let Some(ch) = d.channel_id {
                    channel = ch;
                }
                if let Some(uid) = d.unique_id {
                    entry.unique_id = uid;
                }
                if let Some(status) = d.status {
                    entry.status = status;
                }
                if let Some(device) = d.media_device {
                    entry.device = device;
                }
                entry.channel = channel;
                self.entries.insert(d.client_id, entry);
            }
            "user_left" => {
                if let Some(entry) = self.entries.remove(&d.client_id)
                    && entry.channel != 0
                {
                    if self.last_channel.len() >= MEDIA_ROSTER_LAST_CHANNEL_MAX {
                        self.last_channel.clear();
                    }
                    self.last_channel.insert(d.client_id, entry.channel);
                }
            }
            "user_moved" => {
                if let Some(entry) = self.entries.get_mut(&d.client_id) {
                    entry.channel = d.channel_id.unwrap_or(0);
                }
            }
            "status_changed" => {
                if let Some(entry) = self.entries.get_mut(&d.client_id) {
                    entry.status = d.status.unwrap_or_default();
                }
            }
            "media_device_changed" => {
                if let Some(entry) = self.entries.get_mut(&d.client_id) {
                    entry.device = d.media_device.unwrap_or_default();
                }
            }
            _ => {}
        }
    }

    /// Validates a `channel-media` key target against this roster
    /// (`checkMediaKeyTarget` for channel scopes).
    pub fn check_channel_media_key_target(
        &self,
        self_client_id: &str,
        self_device_id: &str,
        req: &MediaKeyRequest,
    ) -> Result<(), String> {
        if req.scope.scope_type != "channel-media" {
            return Err(ERR_MEDIA_KEY_SCOPE.to_owned());
        }
        let Ok(channel) = req.scope.id.parse::<i64>() else {
            return Err(ERR_MEDIA_KEY_SCOPE.to_owned());
        };
        if channel <= 0 || channel.to_string() != req.scope.id {
            return Err(ERR_MEDIA_KEY_SCOPE.to_owned());
        }
        if req.principal.is_empty() || req.device.is_empty() {
            return Err(ERR_MEDIA_KEY_TARGET.to_owned());
        }
        let Some(self_entry) = self.entries.get(self_client_id) else {
            return Err(ERR_MEDIA_KEY_SCOPE.to_owned());
        };
        if self_client_id.is_empty() || self_entry.channel != channel {
            return Err(ERR_MEDIA_KEY_SCOPE.to_owned());
        }
        for (client_id, e) in &self.entries {
            if client_id != self_client_id
                && e.channel == channel
                && e.status != "invisible"
                && e.unique_id == req.principal
                && e.device == req.device
                && req.device != self_device_id
            {
                return Ok(());
            }
        }
        Err(ERR_MEDIA_KEY_TARGET.to_owned())
    }
}

/// Checks a media-key target for either a channel scope (via the connection's
/// [`MediaRoster`]) or a private-call scope (via [`CallMediaStateCache`]).
pub fn check_conn_media_key_target<F>(
    cm: &ConnManager,
    call_cache: &CallMediaStateCache,
    req: &MediaKeyRequest,
    request_call: F,
) -> Result<(), String>
where
    F: FnMut(noxa_netproto::CallRequest) -> Result<noxa_netproto::CallResult, String>,
{
    let snap = cm.session_snapshot();
    if req.scope.scope_type == CALL_MEDIA_SCOPE_TYPE {
        return check_call_media_key_target(
            call_cache,
            &snap.unique_id,
            &snap.client_id,
            &snap.device_id,
            req,
            Instant::now(),
            request_call,
        );
    }
    cm.check_channel_media_key_target(req)
}

/// Cheaply pre-filters raw event JSON for roster-relevant event types
/// (`isRosterEvent`).
#[must_use]
pub fn is_roster_event(payload: &[u8]) -> bool {
    const KINDS: [&[u8]; 5] = [
        br#""user_joined""#,
        br#""user_left""#,
        br#""user_moved""#,
        br#""status_changed""#,
        br#""media_device_changed""#,
    ];
    KINDS
        .iter()
        .any(|needle| payload.windows(needle.len()).any(|w| w == *needle))
}

// --- media_tabs.go ---

/// Changes priority speaker state (`SetPrioritySpeakerForTab`).
pub async fn set_priority_speaker(cm: &ConnManager, active: bool) -> Result<(), String> {
    media_control(
        cm,
        MediaControlSaved {
            operation: MSG_PRIORITY_SPEAKER,
            active,
            ..Default::default()
        },
    )
    .await
}

/// Configures whisper routing (`WhisperSetForTab`).
pub async fn whisper_set(
    cm: &ConnManager,
    unique_ids: Vec<String>,
    channel_ids: Vec<i64>,
    active: bool,
) -> Result<(), String> {
    media_control(
        cm,
        MediaControlSaved {
            operation: MSG_WHISPER_SET,
            unique_ids,
            channel_ids,
            active,
            ..Default::default()
        },
    )
    .await
}

/// Declares or stops screen sharing (`SetScreenShareForTab`).
pub async fn set_screen_share(cm: &ConnManager, active: bool) -> Result<(), String> {
    set_screen_share_quality(cm, active, 0).await
}

/// Declares screen sharing and capture height (`SetScreenShareQualityForTab`).
pub async fn set_screen_share_quality(
    cm: &ConnManager,
    active: bool,
    max_height: i64,
) -> Result<(), String> {
    media_control(
        cm,
        MediaControlSaved {
            operation: MSG_SCREEN_SHARE,
            active,
            max_height,
            ..Default::default()
        },
    )
    .await
}

/// Requests the received video layer (`SetVideoQualityForTab`).
pub async fn set_video_quality(cm: &ConnManager, quality: &str) -> Result<(), String> {
    media_control(
        cm,
        MediaControlSaved {
            operation: MSG_VIDEO_QUALITY,
            quality: quality.to_owned(),
            ..Default::default()
        },
    )
    .await
}

/// Refreshes managed relay if due (tolerating transient failure) and returns
/// the current ICE servers snapshot (`GetICEServersForTab`).
pub async fn get_ice_servers(cm: &ConnManager) -> Vec<IceServer> {
    let epoch = cm.current_epoch();
    let _ = refresh_relay(cm, epoch).await;
    cm.ice_servers_snapshot()
}

/// Reads the current media publishing limits (`GetMediaLimitsForTab`).
#[must_use]
pub fn get_media_limits(cm: &ConnManager) -> MediaLimits {
    cm.media_limits_snapshot()
}

/// Sends a WebRTC offer on the login `epoch` and waits for the server's answer. Dropping it
/// before that closes the connection. Sends nothing when `wanted` ended before it was this
/// offer's turn.
pub async fn send_webrtc_offer(
    cm: &ConnManager,
    epoch: u64,
    offer: &WebRTCOffer,
    wanted: &Weak<()>,
) -> Result<String, ConnError> {
    let (send, reply) = (MSG_WEBRTC_OFFER, MSG_WEBRTC_ANSWER);
    let frame = cm
        .request_on_while(wanted, epoch, send, reply, offer, Duration::from_secs(10))
        .await?;
    decode::<WebRTCAnswer>(Some(&frame))
        .map(|answer| answer.sdp)
        .map_err(|e| ConnError::Protocol(e.to_string()))
}

/// Sends a WebRTC SDP answer on this connection (`WebRTCAnswerForTab`).
pub async fn send_webrtc_answer(cm: &ConnManager, sdp: &str) -> Result<(), String> {
    cm.write(
        MSG_WEBRTC_ANSWER,
        &WebRTCAnswer {
            sdp: sdp.to_owned(),
            peer: String::new(),
        },
    )
    .await
    .map_err(|e| e.to_string())
}

/// Sends an ICE candidate on this connection (`SendICECandidateForTab`).
pub async fn send_ice_candidate(
    cm: &ConnManager,
    candidate: &str,
    sdp_mid: &str,
    sdp_mline_index: u16,
) -> Result<(), String> {
    cm.write(
        MSG_ICE_CANDIDATE,
        &IceCandidate {
            candidate: candidate.to_owned(),
            sdp_mid: sdp_mid.to_owned(),
            sdp_mline_index,
            peer: String::new(),
        },
    )
    .await
    .map_err(|e| e.to_string())
}
