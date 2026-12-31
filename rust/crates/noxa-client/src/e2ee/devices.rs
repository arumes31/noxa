//! Linked device management: QR/code device linking, SAS & key-claim
//! verification, device confirmation/endorsement, signed device revocation
//! requests, read/activity reporting, and passkey auto-endorsement
//! (port of `client/devices.go`).

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD};
use noxa_auth::{canonical_public_key, load_public_key, sign_challenge};
use noxa_deviceproof::verify as verify_passkey_proof;
use noxa_devicetrust::verify_key_claim;
use noxa_netproto::{
    DEVICE_ACTION_ACTIVITY, DEVICE_ACTION_ENDORSE, DEVICE_ACTION_KEY_CLAIM,
    DEVICE_ACTION_LINK_CANCEL, DEVICE_ACTION_LINK_CREATE, DEVICE_ACTION_LINK_DECIDE,
    DEVICE_ACTION_LIST, DEVICE_ACTION_READ, DEVICE_ACTION_RENAME, DEVICE_ACTION_REVOKE,
    DEVICE_EVENT_ENDORSED, DEVICE_EVENT_LINK_CLAIMED, DEVICE_EVENT_LINKED, DEVICE_EVENT_REVOKED,
    DEVICE_REVOCATION_REASON_USER, DeviceEvent, DeviceInfo, DeviceRequest, DeviceResult,
    KeyResponse, ReadMarker, device_approval_transcript, device_key_claim_ref,
    device_key_claim_transcript, device_link_binding_transcript, device_revocation_transcript,
    key_fingerprint, link_claim_transcript, link_sas,
};
use serde::{Deserialize, Serialize};
use tracing::warn;
use url::Url;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::identity::Identity;
use crate::security::safety_qr::safety_qr_image;

use super::device_revocations::OwnDeviceRevocations;
use super::dm_devices::{DmTrustedDevice, parse_device_x25519, verify_dm_devices};
use super::signed_device_revocations::{
    SignedRevocationPin, revoked_device, without_pinned_revocations, without_revoked_approvers,
};

/// Error returned when a server does not advertise `devices_v1`
/// (`errDevicesUnsupported`).
pub const ERR_DEVICES_UNSUPPORTED: &str = "this server does not support linked devices yet";

/// Minimum spacing between desktop input-activity reports (`deviceActivityInterval`).
pub const DEVICE_ACTIVITY_INTERVAL: Duration = Duration::from_secs(60);

/// Link keys retained in memory while a device link is pending (`deviceLinkKeys`).
/// Zeroized on drop.
#[derive(Clone, Default, Zeroize, ZeroizeOnDrop)]
pub struct DeviceLinkKeys {
    pub secret: Vec<u8>,
    pub code: String,
    pub claimed_ed25519: String,
    pub claimed_x25519: String,
}

/// View of a newly created device link shown in the "PWA / Mobile login"
/// dialog (`DeviceLinkView`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceLinkView {
    pub link_id: String,
    pub url: String,
    pub code: String,
    pub expires_at: i64,
    /// PNG data URL of `url`.
    pub qr: String,
    pub link_host: String,
    pub server_host: String,
    pub host_mismatch: bool,
}

/// One row of the "PWA / Mobile login" device list (`DeviceView`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeviceView {
    pub info: DeviceInfo,
    pub needs_confirm: bool,
    /// Set by [`mark_trusted_devices`]: a signature of this account covers
    /// exactly the listed keys. Never taken from the server's own flags.
    pub trusted: bool,
}

/// Device event plus locally derived SAS and fingerprint (`deviceEventView`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeviceEventView {
    pub event: DeviceEvent,
    pub sas: String,
    pub fingerprint: String,
}

/// Tracks the session's active pending device link(s) and activity throttling.
#[derive(Default)]
pub struct DeviceLinkState {
    links: Mutex<HashMap<String, DeviceLinkKeys>>,
    activity_reported_at: Mutex<Option<Instant>>,
}

impl DeviceLinkState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the pending link map with only the newest created link.
    pub fn set_only_link(&self, link_id: String, keys: DeviceLinkKeys) {
        let mut map = self.links.lock().unwrap_or_else(PoisonError::into_inner);
        map.clear();
        map.insert(link_id, keys);
    }

    /// Returns a clone of the pending link keys for `link_id`.
    #[must_use]
    pub fn get(&self, link_id: &str) -> Option<DeviceLinkKeys> {
        self.links
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(link_id)
            .cloned()
    }

    /// Updates `claimed_ed25519` and `claimed_x25519` if `link_id` is still pending.
    pub fn record_claimed_keys(&self, link_id: &str, ed25519_pub: &str, x25519_pub: &str) {
        let mut map = self.links.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get_mut(link_id) {
            entry.claimed_ed25519 = ed25519_pub.to_owned();
            entry.claimed_x25519 = x25519_pub.to_owned();
        }
    }

    /// Removes a pending link.
    pub fn remove(&self, link_id: &str) {
        self.links
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(link_id);
    }

    /// Clears all pending links and activity throttling (e.g. on disconnect).
    pub fn clear(&self) {
        self.links
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        *self
            .activity_reported_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Reports whether an input-activity update is due at `now` and stamps it if so.
    pub fn claim_activity_report(
        &self,
        supports_devices: bool,
        connected: bool,
        now: Instant,
    ) -> bool {
        let mut last = self
            .activity_reported_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let due = supports_devices
            && connected
            && last.is_none_or(|t| now.saturating_duration_since(t) >= DEVICE_ACTIVITY_INTERVAL);
        if due {
            *last = Some(now);
        }
        due
    }
}

/// Extracts the host part of a `"host:port"` connect address (`connectedHost`).
#[must_use]
pub fn connected_host(addr: &str) -> String {
    if let Some(stripped) = addr.strip_prefix('[')
        && let Some((host, rest)) = stripped.split_once(']')
        && (rest.is_empty() || rest.starts_with(':'))
    {
        return host.to_owned();
    }
    if let Some((host, port)) = addr.rsplit_once(':')
        && !host.contains(':')
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
    {
        return host.to_owned();
    }
    addr.to_owned()
}

/// Compares hostnames case-insensitively, ignoring IPv6 brackets and trailing
/// dot (`sameHost`).
#[must_use]
pub fn same_host(a: &str, b: &str) -> bool {
    let norm = |h: &str| {
        let trimmed = h.trim_matches(['[', ']']).to_ascii_lowercase();
        trimmed.strip_suffix('.').unwrap_or(&trimmed).to_owned()
    };
    !a.is_empty() && norm(a) == norm(b)
}

/// Returns the WebAuthn relying-party host derived from `addr`, or `""` for IP
/// literals / unparseable addresses (`passkeyRPHost`).
#[must_use]
pub fn passkey_rp_host(addr: &str) -> String {
    let host = connected_host(addr);
    let trimmed = host.trim_matches(['[', ']']).to_ascii_lowercase();
    let host = trimmed.strip_suffix('.').unwrap_or(&trimmed);
    if host.is_empty() || host.parse::<IpAddr>().is_ok() {
        return String::new();
    }
    host.to_owned()
}

/// Checks relayed claimed device keys before signing any approval or binding
/// transcript (`validClaimedDeviceKeys`).
///
/// The Ed25519 PEM must equal the canonical single-key encoding up to benign
/// CRLF / missing trailing LF differences, and the X25519 key must be canonical
/// standard base64 of a valid non-zero, non-low-order 32-byte key with no
/// embedded CR/LF.
#[must_use]
pub fn valid_claimed_device_keys(ed25519_public: &str, x25519_public: &str) -> bool {
    let Ok(canonical) = canonical_public_key(ed25519_public) else {
        return false;
    };
    let mut benign = ed25519_public.replace("\r\n", "\n");
    if !benign.ends_with('\n') {
        benign.push('\n');
    }
    if benign != canonical {
        return false;
    }
    let Some(x) = parse_device_x25519(x25519_public) else {
        return false;
    };
    !(x25519_public.contains(['\r', '\n']) || BASE64_STD.encode(x) != x25519_public)
}

/// Renders a device-link URL as a Medium-EC QR code PNG data URL
/// (`deviceLinkQR`).
pub fn device_link_qr(url: &str) -> Result<String, String> {
    safety_qr_image(url)
}

/// Constructs a [`DeviceLinkView`] from a server `link_create` result, building
/// the `#id=...&k=...&a=...` fragment locally so a server can never inject a
/// different approver fingerprint (`CreateDeviceLinkForTab`).
pub fn build_device_link_view(
    result: &DeviceResult,
    identity: &Identity,
    connected_addr: &str,
    links: &DeviceLinkState,
) -> Result<DeviceLinkView, String> {
    if result.link_id.is_empty()
        || result.secret.len() != 32
        || result.url.is_empty()
        || result.code.is_empty()
    {
        return Err("invalid device link response".to_owned());
    }
    let base = result.url.split('#').next().unwrap_or("");
    if base.is_empty() || base.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("invalid device link response".to_owned());
    }
    let parsed = Url::parse(base).map_err(|_| "invalid device link response".to_owned())?;
    let host = parsed
        .host_str()
        .ok_or_else(|| "invalid device link response".to_owned())?;
    if !matches!(parsed.scheme(), "https" | "http")
        || host.is_empty()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
    {
        return Err("invalid device link response".to_owned());
    }
    let server_host = connected_host(connected_addr);
    let link_host = host.trim_matches(['[', ']']).to_owned();
    let approver_fp = key_fingerprint(&identity.public_key);
    let k_enc = Zeroizing::new(URL_SAFE_NO_PAD.encode(&result.secret));
    // Match Go's url.Values.Encode() alphabetical key order: a, id, k.
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair("a", &approver_fp);
    serializer.append_pair("id", &result.link_id);
    serializer.append_pair("k", &k_enc);
    let fragment = serializer.finish();
    let full_url = format!("{base}#{fragment}");
    let qr = device_link_qr(&full_url)?;
    links.set_only_link(
        result.link_id.clone(),
        DeviceLinkKeys {
            secret: result.secret.clone(),
            code: result.code.replace('-', ""),
            claimed_ed25519: String::new(),
            claimed_x25519: String::new(),
        },
    );
    Ok(DeviceLinkView {
        link_id: result.link_id.clone(),
        url: full_url,
        code: result.code.clone(),
        expires_at: result.expires_at,
        qr,
        host_mismatch: !same_host(&link_host, &server_host),
        link_host,
        server_host,
    })
}

/// Result of inspecting an incoming [`DeviceEvent`] (`handleDeviceEvent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessedDeviceEvent {
    pub view: DeviceEventView,
    /// True when the account's own verified device list must be forgotten.
    pub forget_own_devices: bool,
    /// True when a newly linked device carries a passkey proof for background
    /// auto-endorsement.
    pub check_passkey_approval: bool,
}

/// Processes a [`DeviceEvent`] against pending `links`, deriving SAS &
/// fingerprint on verified `link_claimed` events and dropping claims for
/// unknown links or invalid key claims (`handleDeviceEvent`).
#[must_use]
pub fn process_device_event(
    event: DeviceEvent,
    links: &DeviceLinkState,
) -> Option<ProcessedDeviceEvent> {
    let forget_own_devices = matches!(
        event.event.as_str(),
        DEVICE_EVENT_LINKED | DEVICE_EVENT_REVOKED | DEVICE_EVENT_ENDORSED
    );
    let mut view = DeviceEventView {
        event: event.clone(),
        sas: String::new(),
        fingerprint: String::new(),
    };
    if event.event == DEVICE_EVENT_LINK_CLAIMED {
        let keys = links.get(&event.link_id)?;
        let (link_key, reference): (&[u8], String) = if event.via == "code" {
            (keys.code.as_bytes(), format!("code:{}", keys.code))
        } else {
            (&keys.secret, format!("link:{}", event.link_id))
        };
        if !verify_key_claim(
            &reference,
            &event.ed25519_public_key,
            &event.x25519_public_key,
            &event.key_claim,
        ) {
            warn!(link_id = %event.link_id, "device link: dropping claim without valid key claim");
            return None;
        }
        links.record_claimed_keys(
            &event.link_id,
            &event.ed25519_public_key,
            &event.x25519_public_key,
        );
        let transcript = link_claim_transcript(
            &event.link_id,
            &event.ed25519_public_key,
            &event.x25519_public_key,
        );
        view.sas = link_sas(link_key, &transcript);
        view.fingerprint = key_fingerprint(&event.ed25519_public_key);
    }
    let check_passkey_approval = event.event == DEVICE_EVENT_LINKED
        && event
            .device
            .as_ref()
            .is_some_and(|d| d.passkey_proof.as_ref().is_some_and(|p| !p.is_empty()));
    Some(ProcessedDeviceEvent {
        view,
        forget_own_devices,
        check_passkey_approval,
    })
}

/// Flags devices in `views` missing from `trusted` when `self_device` is
/// itself in `trusted` (`markUnconfirmedDevices`).
pub fn mark_unconfirmed_devices(
    views: &mut [DeviceView],
    self_device: &str,
    trusted: &[DmTrustedDevice],
) {
    let known: HashSet<&str> = trusted.iter().map(|d| d.device_id.as_str()).collect();
    if !known.contains(self_device) {
        return;
    }
    for v in views.iter_mut() {
        let d = &v.info;
        v.needs_confirm = !d.first_device
            && !d.current
            && d.device_id != self_device
            && d.revoked_at == 0
            && !known.contains(d.device_id.as_str());
    }
}

/// Flags devices in `views` whose listed signing and encryption keys are the
/// ones `trusted` verified for that device ID.
pub fn mark_trusted_devices(views: &mut [DeviceView], trusted: &[DmTrustedDevice]) {
    for v in views.iter_mut() {
        let d = &v.info;
        v.trusted = d.revoked_at == 0
            && trusted.iter().any(|t| {
                t.device_id == d.device_id
                    && load_public_key(&d.ed25519_public).is_ok_and(|key| key == t.signing)
                    && parse_device_x25519(&d.x25519_public) == Some(t.x25519)
            });
    }
}

/// Whether `list` shows the device `own_id` exactly once and with this
/// device's real signing key. The list's own `current` flag proves nothing.
/// Old servers share no signing key of any device; nothing can be confirmed
/// there, so their lists pass.
#[must_use]
pub fn own_device_listed(list: &[DeviceInfo], own_id: &str, own_ed25519: &str) -> bool {
    if list.iter().all(|d| d.ed25519_public.is_empty()) {
        return true;
    }
    let mut own = list.iter().filter(|d| d.device_id == own_id);
    let (false, Some(own), None) = (own_id.is_empty(), own.next(), own.next()) else {
        return false;
    };
    load_public_key(&own.ed25519_public)
        .is_ok_and(|listed| load_public_key(own_ed25519).is_ok_and(|real| listed == real))
}

/// Builds a `DeviceActionEndorse` request after re-verifying the target device
/// in `fresh_list` against the reviewed `(ed25519_public, x25519_public)` keys
/// and its self-signed key claim (`ConfirmDeviceForTab`).
#[allow(clippy::too_many_arguments)]
pub fn build_confirm_device_request(
    principal: &str,
    self_device: &str,
    device_id: &str,
    ed25519_public: &str,
    x25519_public: &str,
    fresh_list: &[DeviceInfo],
    identity: &Identity,
) -> Result<DeviceRequest, String> {
    if self_device.is_empty() {
        return Err("this desktop is not registered as a device yet".to_owned());
    }
    if device_id.is_empty() || device_id == self_device {
        return Err("choose another device to confirm".to_owned());
    }
    let target = fresh_list
        .iter()
        .find(|d| d.device_id == device_id)
        .filter(|d| !d.first_device && d.revoked_at == 0)
        .ok_or_else(|| "this device can no longer be confirmed".to_owned())?;
    let signing_key = &target.ed25519_public;
    if signing_key.is_empty() {
        return Err(
            "this server does not share the device's signing key; update the server to confirm devices"
                .to_owned(),
        );
    }
    if ed25519_public.is_empty()
        || x25519_public.is_empty()
        || signing_key != ed25519_public
        || target.x25519_public != x25519_public
    {
        return Err(
            "the device's keys changed since they were shown; review the device again before confirming it"
                .to_owned(),
        );
    }
    if key_fingerprint(signing_key) != target.fingerprint {
        return Err("the device's key does not match its fingerprint".to_owned());
    }
    if parse_device_x25519(&target.x25519_public).is_none() {
        return Err("the device has no valid encryption key".to_owned());
    }
    if !valid_claimed_device_keys(signing_key, &target.x25519_public) {
        return Err("the device's keys are not in the expected format".to_owned());
    }
    if !verify_key_claim(
        &device_key_claim_ref(principal),
        signing_key,
        &target.x25519_public,
        &target.key_claim,
    ) {
        return Err(
            "this device has not proven its encryption key; sign in on it with an up-to-date noXa (the server must be up to date too), then confirm it again"
                .to_owned(),
        );
    }
    let transcript =
        device_approval_transcript(principal, self_device, signing_key, &target.x25519_public);
    let signature = sign_challenge(&identity.private_key, &transcript)
        .map_err(|e| e.to_string())?
        .to_vec();
    Ok(DeviceRequest {
        action: DEVICE_ACTION_ENDORSE.to_owned(),
        device_id: device_id.to_owned(),
        signature,
        ..Default::default()
    })
}

/// Builds a signed (when possible) or unsigned `DeviceActionRevoke` request
/// from `fresh_list`, returning `(request, listed_ed25519_public)`
/// (`signedRevokeRequest`).
pub fn build_signed_revoke_request(
    principal: &str,
    self_device: &str,
    device_id: &str,
    fresh_list: Option<&[DeviceInfo]>,
    identity: &Identity,
    now_unix: i64,
) -> Result<(DeviceRequest, String), String> {
    let mut req = DeviceRequest {
        action: DEVICE_ACTION_REVOKE.to_owned(),
        device_id: device_id.to_owned(),
        ..Default::default()
    };
    if principal.is_empty() || self_device.is_empty() {
        return Ok((req, String::new()));
    }
    let list = fresh_list.ok_or_else(|| "device list required".to_owned())?;
    let target = list
        .iter()
        .find(|d| d.device_id == device_id)
        .ok_or_else(|| "device not found".to_owned())?;
    let self_info = list.iter().find(|d| d.device_id == self_device);
    let can_sign = self_info.is_some_and(|s| s.first_device || s.confirmed)
        && !target.ed25519_public.is_empty()
        && valid_claimed_device_keys(&target.ed25519_public, &target.x25519_public);
    if !can_sign {
        return Ok((req, target.ed25519_public.clone()));
    }
    let transcript = device_revocation_transcript(
        principal,
        self_device,
        device_id,
        &target.ed25519_public,
        &target.x25519_public,
        now_unix,
        DEVICE_REVOCATION_REASON_USER,
    );
    let signature = sign_challenge(&identity.private_key, &transcript)
        .map_err(|e| e.to_string())?
        .to_vec();
    req.signature = signature;
    req.revoked_at = now_unix;
    Ok((req, target.ed25519_public.clone()))
}

/// Verifies that the verified signing key (if any) matches the target key in
/// `listed_ed25519` before executing a revoke (`revokeOwnDevice` guard).
pub fn resolve_revoke_signing_key(
    verified_signing: Option<[u8; 32]>,
    listed_ed25519: &str,
) -> Result<Option<[u8; 32]>, String> {
    match load_public_key(listed_ed25519) {
        Err(_) => Ok(None),
        Ok(target) => {
            if let Some(verified) = verified_signing
                && target != verified
            {
                return Err("the device list changed while revoking; try again".to_owned());
            }
            Ok(verified_signing)
        }
    }
}

/// Builds a `DeviceActionLinkDecide` request, signing approval and (when
/// `server_binding` is present) the TLS server binding (`DecideDeviceLinkForTab`).
#[allow(clippy::too_many_arguments)]
pub fn build_decide_device_link_request(
    links: &DeviceLinkState,
    principal: &str,
    self_device: &str,
    link_id: &str,
    approve: bool,
    ed25519_public: &str,
    x25519_public: &str,
    identity: &Identity,
    server_binding: Option<&str>,
) -> Result<DeviceRequest, String> {
    let link = links
        .get(link_id)
        .ok_or_else(|| "this link is no longer pending".to_owned())?;
    if approve
        && (link.claimed_ed25519.is_empty()
            || link.claimed_ed25519 != ed25519_public
            || link.claimed_x25519 != x25519_public)
    {
        return Err("the claiming device's keys are not the ones it proved".to_owned());
    }
    let mut request = DeviceRequest {
        action: DEVICE_ACTION_LINK_DECIDE.to_owned(),
        link_id: link_id.to_owned(),
        approve,
        ..Default::default()
    };
    if approve && !valid_claimed_device_keys(ed25519_public, x25519_public) {
        return Err("the claiming device's keys are invalid".to_owned());
    }
    if approve {
        if self_device.is_empty() {
            return Err("this desktop is not registered as a device yet".to_owned());
        }
        let transcript =
            device_approval_transcript(principal, self_device, ed25519_public, x25519_public);
        request.signature = sign_challenge(&identity.private_key, &transcript)
            .map_err(|e| e.to_string())?
            .to_vec();
        if let Some(binding) = server_binding
            && !binding.is_empty()
        {
            request.server_binding = binding.to_owned();
            let bound = device_link_binding_transcript(
                principal,
                self_device,
                ed25519_public,
                x25519_public,
                binding,
            );
            request.binding_signature = sign_challenge(&identity.private_key, &bound)
                .map_err(|e| e.to_string())?
                .to_vec();
        }
    }
    Ok(request)
}

/// Builds a `DeviceActionKeyClaim` request binding this device's canonical
/// Ed25519 public key and X25519 public key to `principal` (`publishKeyClaim`).
pub fn build_publish_key_claim_request(
    principal: &str,
    identity: &Identity,
) -> Result<DeviceRequest, String> {
    let signing = canonical_public_key(&identity.public_key).map_err(|e| e.to_string())?;
    let encryption = identity.x25519_public()?;
    let transcript = device_key_claim_transcript(
        &device_key_claim_ref(principal),
        &signing,
        &BASE64_STD.encode(encryption),
    );
    let claim = sign_challenge(&identity.private_key, &transcript)
        .map_err(|e| e.to_string())?
        .to_vec();
    Ok(DeviceRequest {
        action: DEVICE_ACTION_KEY_CLAIM.to_owned(),
        signature: claim,
        ..Default::default()
    })
}

/// Builds a `DeviceActionRename` request (`RenameDeviceForTab`).
pub fn build_rename_device_request(device_id: &str, name: &str) -> Result<DeviceRequest, String> {
    let req = DeviceRequest {
        action: DEVICE_ACTION_RENAME.to_owned(),
        device_id: device_id.to_owned(),
        name: name.trim().to_owned(),
        ..Default::default()
    };
    if !req.valid() {
        return Err("invalid device request".to_owned());
    }
    Ok(req)
}

/// Builds a `DeviceActionLinkCancel` request (`CancelDeviceLinkForTab`).
#[must_use]
pub fn build_cancel_device_link_request(link_id: &str) -> DeviceRequest {
    DeviceRequest {
        action: DEVICE_ACTION_LINK_CANCEL.to_owned(),
        link_id: link_id.to_owned(),
        ..Default::default()
    }
}

/// Builds a `DeviceActionRead` request (`ReportReadForTab`).
pub fn build_report_read_request(
    scope: &str,
    id: &str,
    message_id: &str,
) -> Result<DeviceRequest, String> {
    let req = DeviceRequest {
        action: DEVICE_ACTION_READ.to_owned(),
        read: Some(ReadMarker {
            scope: scope.to_owned(),
            id: id.to_owned(),
            message_id: message_id.to_owned(),
        }),
        ..Default::default()
    };
    if !req.valid() {
        return Err("invalid read marker".to_owned());
    }
    Ok(req)
}

/// Builds a `DeviceActionActivity` request (`reportActivity`).
#[must_use]
pub fn build_activity_request() -> DeviceRequest {
    DeviceRequest {
        action: DEVICE_ACTION_ACTIVITY.to_owned(),
        active: true,
        ..Default::default()
    }
}

/// Builds a `DeviceActionList` request.
#[must_use]
pub fn build_list_devices_request() -> DeviceRequest {
    DeviceRequest {
        action: DEVICE_ACTION_LIST.to_owned(),
        ..Default::default()
    }
}

/// Builds a `DeviceActionLinkCreate` request.
#[must_use]
pub fn build_create_link_request() -> DeviceRequest {
    DeviceRequest {
        action: DEVICE_ACTION_LINK_CREATE.to_owned(),
        ..Default::default()
    }
}

/// Evaluates `list` of devices against `directory`, `pins`, `own_revoked`, and
/// `rp_host` and returns signed `DeviceActionEndorse` requests for every
/// unconfirmed `"web"` device with a valid key-bound passkey proof
/// (`approvePasskeyDevices`).
#[allow(clippy::too_many_arguments)]
pub fn compute_passkey_endorsements<ApplyRevFn>(
    principal: &str,
    self_device: &str,
    addr: &str,
    identity: &Identity,
    directory: &KeyResponse,
    list: &[DeviceInfo],
    mut pins: Vec<SignedRevocationPin>,
    own_revoked: &OwnDeviceRevocations,
    mut apply_revocations: ApplyRevFn,
) -> Result<Vec<DeviceRequest>, String>
where
    ApplyRevFn: FnMut(&[DmTrustedDevice]) -> Result<Vec<SignedRevocationPin>, String>,
{
    let rp_host = passkey_rp_host(addr);
    if self_device.is_empty() || rp_host.is_empty() {
        return Ok(Vec::new());
    }
    let pinned = load_public_key(&identity.public_key).map_err(|e| e.to_string())?;
    let encryption = identity.x25519_public()?;

    let filtered_first = without_revoked_approvers(&directory.devices, &pins, own_revoked);
    let trusted = verify_dm_devices(principal, &pinned, encryption, &filtered_first)?;
    pins = apply_revocations(&trusted)?;

    let filtered_second = without_revoked_approvers(&directory.devices, &pins, own_revoked);
    let trusted = verify_dm_devices(principal, &pinned, encryption, &filtered_second)?;
    let trusted = without_pinned_revocations(&trusted, &pins);

    let mut server_revoked = HashSet::new();
    for d in &directory.devices {
        if d.revoked_at != 0 {
            server_revoked.insert(d.device_id.clone());
            pins.push(SignedRevocationPin {
                device_id: d.device_id.clone(),
                ed25519_public: d.ed25519_public.clone(),
                signer_id: String::new(),
                signed_at: 0,
            });
        }
    }
    let known: HashSet<&str> = trusted.iter().map(|d| d.device_id.as_str()).collect();
    if !known.contains(self_device) {
        return Ok(Vec::new());
    }

    let revoked_pred = |d: &noxa_netproto::DmDevice| -> bool {
        server_revoked.contains(&d.device_id) || revoked_device(d, &pins, own_revoked)
    };

    let mut out = Vec::new();
    for target in list {
        let Some(proof) = target.passkey_proof.as_deref() else {
            continue;
        };
        if proof.is_empty()
            || target.kind != "web"
            || target.device_id == self_device
            || known.contains(target.device_id.as_str())
            || target.first_device
            || target.revoked_at != 0
        {
            continue;
        }
        if !valid_claimed_device_keys(&target.ed25519_public, &target.x25519_public) {
            continue;
        }
        // Reject locally/signed/server-revoked target devices before endorsing.
        let target_dm = noxa_netproto::DmDevice {
            device_id: target.device_id.clone(),
            ed25519_public: target.ed25519_public.clone(),
            first_device: target.first_device,
            ..Default::default()
        };
        if revoked_pred(&target_dm) {
            continue;
        }
        if verify_passkey_proof(
            principal,
            &pinned,
            &target.ed25519_public,
            &target.x25519_public,
            proof,
            &rp_host,
            Some(&revoked_pred),
        )
        .is_err()
        {
            continue;
        }
        let transcript = device_approval_transcript(
            principal,
            self_device,
            &target.ed25519_public,
            &target.x25519_public,
        );
        let Ok(sig) = sign_challenge(&identity.private_key, &transcript) else {
            continue;
        };
        out.push(DeviceRequest {
            action: DEVICE_ACTION_ENDORSE.to_owned(),
            device_id: target.device_id.clone(),
            signature: sig.to_vec(),
            ..Default::default()
        });
    }
    Ok(out)
}
