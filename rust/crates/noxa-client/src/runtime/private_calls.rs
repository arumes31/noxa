//! Authenticated private call signaling, sub-connection description validation,
//! participant key binding, and call signal pacing (port of
//! `client/private_calls.go`).

use std::sync::Weak;
use std::time::{Duration, Instant};

use noxa_e2ee::parse_key_record;
use noxa_netproto::{
    CALL_STATE_ELSEWHERE, CallParticipant, CallRequest, CallResult, CallSignal,
    MAX_CONVERSATION_MEMBERS, MSG_CALL_REQUEST, MSG_CALL_RESULT, MessageType, decode,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::e2ee::{DmTrustedDevice, open_dm, parse_device_x25519, seal_dm};

use super::conn::{ConnManager, SessionSnapshot};

/// Feature token advertised in main offers/answers when native screen
/// sub-connections are supported (`callFeatureScreenSub`).
pub const CALL_FEATURE_SCREEN_SUB: &str = "screen-sub";

/// Sub-connection tag for native screen offers/candidates (`callSubScreen`).
pub const CALL_SUB_SCREEN: &str = "screen";

/// Sub-connection tag for viewer screen answers/candidates (`callSubScreenReply`).
pub const CALL_SUB_SCREEN_REPLY: &str = "screen-reply";

/// Features advertised in main call offers and answers (`callFeatures`).
pub const CALL_FEATURES: [&str; 1] = [CALL_FEATURE_SCREEN_SUB];

/// Minimum spacing between outbound call signals for one session
/// (`callSignalSpacing`, stays safely under the server's 32/s per-account limit).
pub const CALL_SIGNAL_SPACING: Duration = Duration::from_millis(55);

/// Largest sealed body of a call signal.
pub const MAX_CALL_SIGNAL_BODY: usize = 96_000;

/// Sealed private call SDP / ICE candidate description (`PrivateCallDescription`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivateCallDescription {
    #[serde(default)]
    pub call_id: String,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub to: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub sdp: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sub: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
}

/// Validates sub-connection and feature fields (`validCallDescriptionShape`).
#[must_use]
pub fn valid_call_description_shape(d: &PrivateCallDescription) -> bool {
    if d.features.len() > 8 {
        return false;
    }
    for f in &d.features {
        if f.is_empty() || f.len() > 32 {
            return false;
        }
    }
    match d.sub.as_str() {
        "" => true,
        CALL_SUB_SCREEN => d.features.is_empty() && (d.kind == "offer" || d.kind == "candidates"),
        CALL_SUB_SCREEN_REPLY => {
            d.features.is_empty() && (d.kind == "answer" || d.kind == "candidates")
        }
        _ => false,
    }
}

#[derive(Deserialize)]
struct WireCallCandidate {
    candidate: Option<String>,
    #[serde(rename = "sdpMid")]
    sdp_mid: Option<String>,
    #[serde(rename = "sdpMLineIndex")]
    sdp_mline_index: Option<i64>,
    #[serde(rename = "usernameFragment")]
    username_fragment: Option<String>,
}

/// Validates SDP or bounded ICE candidate batch payload (`validPrivateCallPayload`).
#[must_use]
pub fn valid_private_call_payload(kind: &str, payload: &str) -> bool {
    if payload.is_empty() || payload.len() > 60_000 {
        return false;
    }
    if kind == "offer" || kind == "answer" {
        return true;
    }
    if kind != "candidates" || payload.len() > 32_768 {
        return false;
    }
    let Ok(candidates) = serde_json::from_str::<Vec<Option<WireCallCandidate>>>(payload) else {
        return false;
    };
    if candidates.is_empty() || candidates.len() > 16 {
        return false;
    }
    for entry in candidates {
        let Some(entry) = entry else {
            return false;
        };
        let Some(cand) = &entry.candidate else {
            return false;
        };
        if cand.len() > 2048 || !cand.starts_with("candidate:") {
            return false;
        }
        if entry.sdp_mid.is_none() && entry.sdp_mline_index.is_none() {
            return false;
        }
        if let Some(mid) = &entry.sdp_mid
            && mid.len() > 64
        {
            return false;
        }
        if let Some(idx) = entry.sdp_mline_index
            && !(0..=255).contains(&idx)
        {
            return false;
        }
        if let Some(ufrag) = &entry.username_fragment
            && ufrag.len() > 256
        {
            return false;
        }
    }
    true
}

/// Reports whether a frame payload represents a read-only private call query
/// (`get` or `history`), allowing timeout drain without disconnect
/// (`isPrivateCallRead`).
#[must_use]
pub fn is_private_call_read(kind: MessageType, payload: &[u8]) -> bool {
    if kind != MSG_CALL_REQUEST {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(payload)
        .ok()
        .and_then(|v| {
            v.get("action")
                .and_then(serde_json::Value::as_str)
                .map(|a| a == "get" || a == "history")
        })
        .unwrap_or(false)
}

/// Reports whether this session may inspect the account's call participation
/// (`callParticipantVisible`).
#[must_use]
pub fn call_participant_visible(participant: &CallParticipant, client_id: &str) -> bool {
    if participant.client_id == client_id {
        return true;
    }
    if participant.client_id.is_empty() && participant.state == "ringing" {
        return true;
    }
    participant.state == CALL_STATE_ELSEWHERE
}

/// The session of the connection `epoch`, never the one of a later login.
pub fn session_on(cm: &ConnManager, epoch: u64) -> Result<SessionSnapshot, String> {
    let snap = cm.session_snapshot();
    if snap.connected && snap.epoch == epoch {
        Ok(snap)
    } else {
        Err("the connection has changed".to_owned())
    }
}

/// Sends a `CallRequest` on the current connection and validates the returned
/// `CallResult` against its session (`privateCallRequest`).
pub async fn private_call_request(
    cm: &ConnManager,
    request: CallRequest,
) -> Result<CallResult, String> {
    private_call_request_on(cm, cm.current_epoch(), request).await
}

/// [`private_call_request`] on the connection `epoch` only.
pub async fn private_call_request_on(
    cm: &ConnManager,
    epoch: u64,
    request: CallRequest,
) -> Result<CallResult, String> {
    call_request_while(cm, epoch, request, None).await
}

/// With `wanted`, the request is dropped when that ended before it was sent.
async fn call_request_while(
    cm: &ConnManager,
    epoch: u64,
    request: CallRequest,
    wanted: Option<&Weak<()>>,
) -> Result<CallResult, String> {
    // Before the request: the server may close right after the last answer.
    let snap = session_on(cm, epoch)?;
    let (send, reply, timeout) = (MSG_CALL_REQUEST, MSG_CALL_RESULT, Duration::from_secs(10));
    let answer = match wanted {
        Some(wanted) => {
            cm.request_on_while(wanted, epoch, send, reply, &request, timeout)
                .await
        }
        None => cm.request_on(epoch, send, reply, &request, timeout).await,
    };
    let frame = answer.map_err(|e| e.to_string())?;
    let result = decode::<CallResult>(Some(&frame)).map_err(|e| e.to_string())?;
    if result.action != request.action || result.history.len() > 50 {
        return Err("invalid call response".to_owned());
    }
    if request.action != "history" {
        let Some(call) = &result.call else {
            return Err("invalid call state".to_owned());
        };
        if call.id.is_empty()
            || call.revision <= 0
            || call.participants.len() < 2
            || call.participants.len() > MAX_CONVERSATION_MEMBERS
            || (request.action != "start" && call.id != request.id)
        {
            return Err("invalid call state".to_owned());
        }
        let Some(participant) = call.participant(&snap.unique_id) else {
            return Err("call belongs to another session".to_owned());
        };
        if !call_participant_visible(participant, &snap.client_id) {
            return Err("call belongs to another session".to_owned());
        }
    }
    Ok(result)
}

/// Executes a non-signaling private call lifecycle action (`PrivateCallForTab`).
pub async fn private_call(cm: &ConnManager, request: CallRequest) -> Result<CallResult, String> {
    if request.action == "signal" {
        return Err("use authenticated call signaling".to_owned());
    }
    private_call_request(cm, request).await
}

/// Stops (declines or leaves) an existing active call on `cm` without starting
/// media (`StopPrivateCallForTab`).
pub async fn stop_private_call(cm: &ConnManager, call_id: &str) -> Result<(), String> {
    let epoch = cm.current_epoch();
    let result = private_call_request_on(
        cm,
        epoch,
        CallRequest {
            action: "get".to_owned(),
            id: call_id.to_owned(),
            ..Default::default()
        },
    )
    .await?;
    let Some(call) = result.call else {
        return Ok(());
    };
    if call.ended_at != 0 {
        return Ok(());
    }
    let snap = session_on(cm, epoch)?;
    let Some(participant) = call.participant(&snap.unique_id) else {
        return Ok(());
    };
    let action = if participant.state == "ringing" {
        "decline"
    } else if participant.state == "accepted" {
        "leave"
    } else {
        return Ok(());
    };
    private_call_request_on(
        cm,
        epoch,
        CallRequest {
            action: action.to_owned(),
            id: call_id.to_owned(),
            ..Default::default()
        },
    )
    .await
    .map(|_| ())
}

/// Opens and authenticates a NaCl-sealed private call signal against the
/// expected recipient UID, call ID, sender UID, and payload shape
/// (`openPrivateCallDescription`).
pub fn open_private_call_description(
    signal: &CallSignal,
    uid: &str,
    peer_pub: &[u8; 32],
    own_priv: &[u8; 32],
) -> Result<PrivateCallDescription, String> {
    if signal.body.len() > MAX_CALL_SIGNAL_BODY || signal.to != uid {
        return Err("invalid call signal recipient".to_owned());
    }
    let plain = Zeroizing::new(open_dm(&signal.body, peer_pub, own_priv)?);
    let description: PrivateCallDescription =
        serde_json::from_str(&plain).map_err(|e| e.to_string())?;
    if description.call_id != signal.call_id
        || description.from != signal.from
        || description.to != uid
        || !valid_private_call_payload(&description.kind, &description.sdp)
        || !valid_call_description_shape(&description)
    {
        return Err("call description authentication failed".to_owned());
    }
    Ok(description)
}

/// Peer-key & trusted-device resolution seam used by [`private_call_peer_key`]
/// so the runtime cleanly integrates with Wave 7C-2's `PubKeyCache`,
/// `DmTrustStore`, and `DmDeviceCache` without circular coupling.
pub trait CallPeerKeyResolver: Send + Sync {
    /// Looks up a legacy cached peer X25519 key when the call has no
    /// `key_binding`.
    fn peer_pub_key(&self, uid: &str) -> Option<[u8; 32]>;

    /// Verifies this session's own key record from the call snapshot
    /// (`verifyMessageKey`).
    fn verify_own_key(
        &self,
        uid: &str,
        encoded: &str,
        own_pub: &[u8; 32],
    ) -> Result<[u8; 32], String>;

    /// Verifies a peer's signed key record from the call snapshot
    /// (`verifyPeerRecord`).
    fn verify_peer_record(&self, uid: &str, encoded: &str) -> Result<[u8; 32], String>;

    /// Returns verified trusted devices for `uid` (`dmDeviceList`).
    fn dm_device_list(
        &self,
        uid: &str,
        force_refresh: bool,
    ) -> Result<Vec<DmTrustedDevice>, String>;
}

/// Resolves and verifies a peer's pinned X25519 call key from an authoritative
/// `CallRequest { action: "get" }` snapshot (`privateCallPeerKey`) of the
/// connection `epoch`.
pub async fn private_call_peer_key(
    cm: &ConnManager,
    epoch: u64,
    resolver: &dyn CallPeerKeyResolver,
    call_id: &str,
    target: &str,
    own_pub: &[u8; 32],
) -> Result<[u8; 32], String> {
    let result = private_call_request_on(
        cm,
        epoch,
        CallRequest {
            action: "get".to_owned(),
            id: call_id.to_owned(),
            ..Default::default()
        },
    )
    .await?;
    let uid = session_on(cm, epoch)?.unique_id;
    let call = result.call.ok_or_else(|| "invalid call state".to_owned())?;
    let Some(me) = call.participant(&uid) else {
        return Err("call participant is no longer active".to_owned());
    };
    let Some(peer) = call.participant(target) else {
        return Err("call participant is no longer active".to_owned());
    };
    if call.ended_at != 0 || me.state != "accepted" || peer.state != "accepted" || target == uid {
        return Err("call participant is no longer active".to_owned());
    }

    let bound = call.key_binding || call.participants.iter().any(|p| !p.public_key.is_empty());
    if !bound {
        return resolver
            .peer_pub_key(target)
            .ok_or_else(|| "call peer encryption key unavailable".to_owned());
    }
    if !call.key_binding {
        return Err("invalid call device key binding".to_owned());
    }
    for participant in &call.participants {
        if participant.state != "accepted" {
            continue;
        }
        let record_ok = parse_key_record(&participant.public_key, &participant.unique_id).is_ok();
        let device_ok = parse_device_x25519(&participant.public_key).is_some();
        if participant.client_id.is_empty()
            || (!record_ok && (participant.device_id.is_empty() || !device_ok))
        {
            return Err("invalid call participant encryption key".to_owned());
        }
    }

    let local_key = resolver
        .verify_own_key(&uid, &me.public_key, own_pub)
        .map_err(|_| "call belongs to another encryption device".to_owned())?;
    if &local_key != own_pub {
        return Err("call belongs to another encryption device".to_owned());
    }
    if parse_key_record(&peer.public_key, target).is_err() && !peer.device_id.is_empty() {
        return verify_call_device_key(resolver, target, &peer.device_id, &peer.public_key);
    }
    resolver.verify_peer_record(target, &peer.public_key)
}

/// Accepts a device-bound call key only when the device is present in the
/// peer's trusted device list (`verifyCallDeviceKey`).
pub fn verify_call_device_key(
    resolver: &dyn CallPeerKeyResolver,
    uid: &str,
    device_id: &str,
    encoded: &str,
) -> Result<[u8; 32], String> {
    let key = parse_device_x25519(encoded)
        .ok_or_else(|| "invalid call participant encryption key".to_owned())?;
    for force in [false, true] {
        let devices = resolver.dm_device_list(uid, force)?;
        for d in devices {
            if d.device_id == device_id && d.x25519 == key {
                return Ok(key);
            }
        }
    }
    Err("the answering device is not confirmed for this contact".to_owned())
}

/// Seals and relays one private call description with pacing
/// (`sendPrivateCallDescription`). It belongs to the connection `epoch`: after
/// another login it fails instead of reaching the new server. `peer` ends with
/// the call connection the description is about: a participant who joined
/// again must not get it for the next one.
#[allow(clippy::too_many_arguments)]
pub async fn send_private_call_description(
    cm: &ConnManager,
    epoch: u64,
    resolver: &dyn CallPeerKeyResolver,
    call_id: &str,
    target: &str,
    sub: &str,
    kind: &str,
    sdp: &str,
    peer: &Weak<()>,
) -> Result<(), String> {
    let mut description = PrivateCallDescription {
        call_id: String::new(),
        from: String::new(),
        to: String::new(),
        kind: kind.to_owned(),
        sdp: sdp.to_owned(),
        sub: sub.to_owned(),
        features: if sub.is_empty() && (kind == "offer" || kind == "answer") {
            CALL_FEATURES.iter().map(|s| (*s).to_owned()).collect()
        } else {
            Vec::new()
        },
    };
    if !valid_private_call_payload(&description.kind, &description.sdp)
        || !valid_call_description_shape(&description)
    {
        return Err("invalid call description".to_owned());
    }
    let id = cm.identity()?;
    let (own_pub, own_priv) = id.x25519()?;
    let own_priv = Zeroizing::new(own_priv);
    let peer_pub = private_call_peer_key(cm, epoch, resolver, call_id, target, &own_pub).await?;
    let snap = session_on(cm, epoch)?;
    description.call_id = call_id.to_owned();
    description.from = snap.unique_id;
    description.to = target.to_owned();

    let plain = Zeroizing::new(serde_json::to_string(&description).map_err(|e| e.to_string())?);
    let sealed = seal_dm(&plain, &peer_pub, &own_priv)?;
    // Serialize pacing across the actual request send so queued callers waiting
    // behind a slow MSG_CALL_RESULT cannot burst above the 32/s server budget.
    let mut next_slot = cm.call_signal_pace_lock().await;
    if let Some(deadline) = *next_slot {
        let now = Instant::now();
        if deadline > now {
            tokio::time::sleep(deadline - now).await;
        }
    }
    // Checked again right before it is sent, but here it saves a slot.
    if peer.strong_count() == 0 {
        return Err("the call connection has ended".to_owned());
    }
    *next_slot = Some(Instant::now() + CALL_SIGNAL_SPACING);
    let res = call_request_while(
        cm,
        epoch,
        CallRequest {
            action: "signal".to_owned(),
            id: call_id.to_owned(),
            target: target.to_owned(),
            signal: sealed,
            ..Default::default()
        },
        Some(peer),
    )
    .await
    .map(|_| ());
    *next_slot = Some(Instant::now() + CALL_SIGNAL_SPACING);
    res
}

/// Answers a peer's native screen sub-connection (`SendPrivateCallScreenReplyForTab`).
#[allow(clippy::too_many_arguments)]
pub async fn send_private_call_screen_reply(
    cm: &ConnManager,
    epoch: u64,
    resolver: &dyn CallPeerKeyResolver,
    call_id: &str,
    target: &str,
    kind: &str,
    sdp: &str,
    peer: &Weak<()>,
) -> Result<(), String> {
    send_private_call_description(
        cm,
        epoch,
        resolver,
        call_id,
        target,
        CALL_SUB_SCREEN_REPLY,
        kind,
        sdp,
        peer,
    )
    .await
}

/// Verifies the sender's pinned key for `signal` and opens the sealed
/// [`PrivateCallDescription`] (`OpenPrivateCallDescriptionForTab`) on the
/// connection `epoch`.
pub async fn open_private_call_description_for_conn(
    cm: &ConnManager,
    epoch: u64,
    resolver: &dyn CallPeerKeyResolver,
    signal: &CallSignal,
) -> Result<PrivateCallDescription, String> {
    // Before the server is asked: anyone in the call can send garbage.
    if signal.body.len() > MAX_CALL_SIGNAL_BODY || signal.to != session_on(cm, epoch)?.unique_id {
        return Err("invalid call signal recipient".to_owned());
    }
    let id = cm.identity()?;
    let (own_pub, own_priv) = id.x25519()?;
    let own_priv = Zeroizing::new(own_priv);
    let (call_id, from) = (&signal.call_id, &signal.from);
    let peer_pub = private_call_peer_key(cm, epoch, resolver, call_id, from, &own_pub).await?;
    let snap = session_on(cm, epoch)?;
    open_private_call_description(signal, &snap.unique_id, &peer_pub, &own_priv)
}
