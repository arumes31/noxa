//! Encrypted channel & private-call media-key control bridge, target
//! validation, status reporting, and key-free log diagnostics
//! (port of `client/media_e2ee.go` and `checkMediaKeyTarget` from
//! `client/media_roster.go`).

use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use noxa_admission::{ControlBody, ControlScope};
use noxa_netproto::{
    CAPABILITY_MEDIA_E2EE, CallRequest, CallResult, MEDIA_E2EE_VERSION, TrackSlot, WebRTCOffer,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tracing::warn;

use crate::ratchet::{RatchetControl, RatchetControlIntent, RatchetError, RatchetOutcome};

pub use crate::ratchet::wire::{
    DOORBELL_DRAIN_INTERVAL, OLM_PENDING_EVENT, doorbell_drain_wait, is_olm_doorbell, log_code,
};

use super::call_media_e2ee::{
    CALL_MEDIA_SCOPE_TYPE, CallMediaStateCache, check_call_media_key_target,
};

/// Control kind for media keys (`mediaKeyControlKind`).
pub const MEDIA_KEY_CONTROL_KIND: &str = "media-key";

/// Error when a channel media-key scope is not this session's current voice
/// channel (`errMediaKeyScope`).
pub const ERR_MEDIA_KEY_SCOPE: &str = "media key scope is not your current voice channel";

/// Error when a channel media-key target is not a visible media device in the
/// sender's current voice channel (`errMediaKeyTarget`).
pub const ERR_MEDIA_KEY_TARGET: &str =
    "media key target is not a media device in your voice channel";

/// Error returned when a connection benchmark is requested under Media E2EE.
pub const ERR_CONNECTION_BENCHMARK_E2EE: &str = "connection_benchmark_unavailable_e2ee: connection benchmark is unavailable on encrypted voice channels";

/// Maximum failure codes tracked by [`MediaKeyFailureLimiter`].
const MAX_MEDIA_FAILURE_CODES: usize = 64;

/// Wire-compatible serde wrapper for `noxa_admission::ControlScope`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaControlScope {
    #[serde(rename = "type")]
    pub scope_type: String,
    pub id: String,
}

impl From<&ControlScope> for MediaControlScope {
    fn from(s: &ControlScope) -> Self {
        Self {
            scope_type: s.r#type.clone(),
            id: s.id.clone(),
        }
    }
}

impl From<&MediaControlScope> for ControlScope {
    fn from(s: &MediaControlScope) -> Self {
        Self {
            r#type: s.scope_type.clone(),
            id: s.id.clone(),
        }
    }
}

/// Frontend view of one delivered media-key control (`mediaKeyEvent`).
#[derive(Clone, Serialize, Deserialize)]
pub struct MediaKeyEvent {
    pub sender: String,
    pub sender_device: String,
    pub kind: String,
    pub scope: MediaControlScope,
    pub epoch: i64,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Box<RawValue>>,
}

impl fmt::Debug for MediaKeyEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaKeyEvent")
            .field("sender", &self.sender)
            .field("sender_device", &self.sender_device)
            .field("kind", &self.kind)
            .field("scope", &self.scope)
            .field("epoch", &self.epoch)
            .field("expires_at", &self.expires_at)
            .field("data", &self.data.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Builds a [`MediaKeyEvent`] from a delivered [`RatchetControl`] if and only
/// if it is a non-empty `"media-key"` control (`relayMediaKey`).
#[must_use]
pub fn media_key_event_from_control(ctl: &RatchetControl) -> Option<MediaKeyEvent> {
    if ctl.kind != MEDIA_KEY_CONTROL_KIND || ctl.data.is_empty() {
        return None;
    }
    let data_str = std::str::from_utf8(&ctl.data).ok()?;
    let raw = RawValue::from_string(data_str.to_owned()).ok()?;
    Some(MediaKeyEvent {
        sender: ctl.sender.clone(),
        sender_device: ctl.sender_device.clone(),
        kind: ctl.kind.clone(),
        scope: MediaControlScope::from(&ctl.scope),
        epoch: ctl.epoch,
        expires_at: ctl.expires_at,
        data: Some(raw),
    })
}

/// Request from the frontend to send one `"media-key"` control (`MediaKeyRequest`).
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaKeyRequest {
    pub logical_id: String,
    pub principal: String,
    pub device: String,
    pub kind: String,
    pub scope: MediaControlScope,
    pub epoch: i64,
    pub expires_at: i64,
    #[serde(default, with = "raw_json_bytes")]
    pub data: Vec<u8>,
}

impl fmt::Debug for MediaKeyRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaKeyRequest")
            .field("logical_id", &self.logical_id)
            .field("principal", &self.principal)
            .field("device", &self.device)
            .field("kind", &self.kind)
            .field("scope", &self.scope)
            .field("epoch", &self.epoch)
            .field("expires_at", &self.expires_at)
            .field(
                "data",
                &if self.data.is_empty() {
                    "[EMPTY]"
                } else {
                    "[REDACTED]"
                },
            )
            .finish()
    }
}

mod raw_json_bytes {
    use serde::{Deserializer, Serializer};

    use super::*;

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        if bytes.is_empty() {
            return s.serialize_none();
        }
        let text = std::str::from_utf8(bytes).map_err(serde::ser::Error::custom)?;
        let raw = RawValue::from_string(text.to_owned()).map_err(serde::ser::Error::custom)?;
        raw.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let opt: Option<Box<RawValue>> = Option::deserialize(d)?;
        Ok(opt.map(|r| r.get().as_bytes().to_vec()).unwrap_or_default())
    }
}

/// Admission result of sending a media-key control (`MediaKeyResult`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaKeyResult {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub code: String,
}

/// Per-client entry tracked by the voice channel media roster.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MediaRosterEntry {
    pub channel: i64,
    pub unique_id: String,
    pub device: String,
    pub status: String,
}

/// Validates a media-key target against either the active private call or the
/// session's current voice-channel media roster (`checkMediaKeyTarget`).
#[allow(clippy::too_many_arguments)]
pub fn check_media_key_target<F>(
    req: &MediaKeyRequest,
    own_uid: &str,
    own_client_id: &str,
    own_device_id: &str,
    roster: &HashMap<String, MediaRosterEntry>,
    call_cache: &CallMediaStateCache,
    now: Instant,
    request_call: F,
) -> Result<(), String>
where
    F: FnMut(CallRequest) -> Result<CallResult, String>,
{
    if req.scope.scope_type == CALL_MEDIA_SCOPE_TYPE {
        return check_call_media_key_target(
            call_cache,
            own_uid,
            own_client_id,
            own_device_id,
            req,
            now,
            request_call,
        );
    }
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
    if own_client_id.is_empty() {
        return Err(ERR_MEDIA_KEY_SCOPE.to_owned());
    }
    let Some(self_entry) = roster.get(own_client_id) else {
        return Err(ERR_MEDIA_KEY_SCOPE.to_owned());
    };
    if self_entry.channel != channel {
        return Err(ERR_MEDIA_KEY_SCOPE.to_owned());
    }
    for (client_id, e) in roster {
        if client_id != own_client_id
            && e.channel == channel
            && e.status != "invisible"
            && e.unique_id == req.principal
            && e.device == req.device
            && req.device != own_device_id
        {
            return Ok(());
        }
    }
    Err(ERR_MEDIA_KEY_TARGET.to_owned())
}

/// Rate-limits media-key send failure log lines to at most once per minute per
/// sanitized code (`mediaKeyFailures` + `logMediaKeyFailure`).
#[derive(Default)]
pub struct MediaKeyFailureLimiter {
    last_logged: Mutex<HashMap<String, Instant>>,
}

impl MediaKeyFailureLimiter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a failure code and returns `Some(sanitized_code)` if this code
    /// should be logged now (at most once per minute per code).
    pub fn record(&self, raw_code: &str, now: Instant) -> Option<String> {
        let code = log_code(raw_code);
        let mut map = self
            .last_logged
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let repeated = map
            .get(code)
            .is_some_and(|t| now.saturating_duration_since(*t) < Duration::from_secs(60));
        if repeated {
            return None;
        }
        if !map.contains_key(code) && map.len() >= MAX_MEDIA_FAILURE_CODES {
            map.clear();
        }
        map.insert(code.to_owned(), now);
        Some(code.to_owned())
    }

    /// Clears rate-limit state (e.g. on disconnect).
    pub fn clear(&self) {
        self.last_logged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// Validates and sends one `"media-key"` control via `send_control`
/// (`connManager.sendMediaKey`).
pub fn send_media_key_with<Check, SendFn>(
    req: &MediaKeyRequest,
    failures: &MediaKeyFailureLimiter,
    now: Instant,
    check_target: Check,
    send_control: SendFn,
) -> (MediaKeyResult, Result<(), String>)
where
    Check: FnOnce(&MediaKeyRequest) -> Result<(), String>,
    SendFn: FnOnce(RatchetControlIntent) -> Result<RatchetOutcome, RatchetError>,
{
    if req.kind != MEDIA_KEY_CONTROL_KIND || req.data.is_empty() {
        return (
            MediaKeyResult {
                state: String::new(),
                code: "invalid".to_owned(),
            },
            Err("invalid".to_owned()),
        );
    }
    if let Err(err) = check_target(req) {
        return (
            MediaKeyResult {
                state: String::new(),
                code: "not_recipient".to_owned(),
            },
            Err(err),
        );
    }
    let intent = RatchetControlIntent {
        logical_id: req.logical_id.clone(),
        principal: req.principal.clone(),
        device: req.device.clone(),
        body: ControlBody {
            kind: req.kind.clone(),
            scope: ControlScope::from(&req.scope),
            epoch: req.epoch,
            expires_at: req.expires_at,
            data: Some(req.data.clone()),
        },
    };
    match send_control(intent) {
        Ok(out) => match out.receipt {
            Some(receipt) => (
                MediaKeyResult {
                    state: receipt.state,
                    code: String::new(),
                },
                Ok(()),
            ),
            None => {
                if let Some(c) = failures.record("unavailable", now) {
                    warn!(code = %c, "media key: send failed");
                }
                (
                    MediaKeyResult {
                        state: String::new(),
                        code: "unavailable".to_owned(),
                    },
                    Err("unavailable".to_owned()),
                )
            }
        },
        // The attempt before this retry was finished meanwhile.
        Err(err) if err.code() == "logical-accepted" => (
            MediaKeyResult {
                state: "accepted".to_owned(),
                code: String::new(),
            },
            Ok(()),
        ),
        Err(err) => {
            let code = if err.code().is_empty() {
                "unavailable".to_owned()
            } else {
                err.code().to_owned()
            };
            if let Some(c) = failures.record(&code, now) {
                warn!(code = %c, "media key: send failed");
            }
            (
                MediaKeyResult {
                    state: String::new(),
                    code: code.clone(),
                },
                Err(code),
            )
        }
    }
}

/// Key-free voice key diagnostic summary (`MediaKeyDiag`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaKeyDiag {
    pub state: String,
    pub recipients: i64,
    pub delivered: i64,
    pub waiting: i64,
    pub publishers: i64,
    #[serde(default)]
    pub failed: HashMap<String, i64>,
    #[serde(default)]
    pub ignored: HashMap<String, i64>,
}

/// Formats a key-free client log line for [`MediaKeyDiag`] (`mediaKeyStatusLine`).
#[must_use]
pub fn media_key_status_line(d: &MediaKeyDiag) -> String {
    format!(
        "media key: state={} recipients={} delivered={} waiting={} publishers={} failed=[{}] ignored=[{}]",
        log_code(&d.state),
        d.recipients,
        d.delivered,
        d.waiting,
        d.publishers,
        log_counts(&d.failed),
        log_counts(&d.ignored),
    )
}

/// Sanitizes, sorts, and caps diagnostic code counts at 12 entries (`logCounts`).
#[must_use]
pub fn log_counts(counts: &HashMap<String, i64>) -> String {
    let mut parts: Vec<String> = counts
        .iter()
        .map(|(code, n)| format!("{}:{n}", log_code(code)))
        .collect();
    parts.sort();
    if parts.len() > 12 {
        parts.truncate(12);
    }
    parts.join(" ")
}

/// Reports whether and as whom the client can publish encrypted channel media
/// (`MediaE2EEStatus`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaE2eeStatus {
    pub supported: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub principal: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub device: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// Evaluates [`MediaE2eeStatus`] from session state (`connManager.mediaE2EEStatus`).
#[must_use]
pub fn media_e2ee_status(
    supports_media_e2ee: bool,
    keyless: bool,
    unique_id: &str,
    device_id: &str,
    client_id: &str,
    ratchet_ready: bool,
) -> MediaE2eeStatus {
    let mut st = MediaE2eeStatus {
        supported: supports_media_e2ee,
        principal: unique_id.to_owned(),
        device: device_id.to_owned(),
        client_id: client_id.to_owned(),
        reason: String::new(),
    };
    let is_keyless = keyless || unique_id.starts_with("guest:");
    if !st.supported {
        st.reason = "server_outdated".to_owned();
    } else if is_keyless {
        st.reason = "keyless_guest".to_owned();
    } else if st.device.is_empty() {
        st.reason = "no_device".to_owned();
    } else if !ratchet_ready {
        st.reason = "secure_unavailable".to_owned();
    }
    st
}

/// Reports whether `caps` advertises `CAPABILITY_MEDIA_E2EE` (`mediaE2EESupported`).
#[must_use]
pub fn media_e2ee_supported(caps: &[String]) -> bool {
    caps.iter().any(|c| c == CAPABILITY_MEDIA_E2EE)
}

/// Builds an encrypted channel `WebRTCOffer` after verifying `version == MEDIA_E2EE_VERSION`
/// (`WebRTCOfferSecureForTab`).
pub fn build_secure_webrtc_offer(
    sdp: &str,
    tracks: Vec<TrackSlot>,
    version: &str,
) -> Result<WebRTCOffer, String> {
    if version != MEDIA_E2EE_VERSION {
        return Err("unsupported encrypted media version".to_owned());
    }
    Ok(WebRTCOffer {
        sdp: sdp.to_owned(),
        tracks,
        media_e2ee: version.to_owned(),
        peer: String::new(),
    })
}
