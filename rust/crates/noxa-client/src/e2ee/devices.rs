//! Linked device management: QR/code device linking, SAS & key-claim
//! verification, device confirmation/endorsement, signed device revocation
//! requests, read/activity reporting, and passkey auto-endorsement
//! (port of `client/devices.go`).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD};
use noxa_auth::{canonical_public_key, load_public_key, sign_challenge};
use noxa_devicetrust::verify_key_claim;
use noxa_netproto::{
    DEVICE_ACTION_ACTIVITY, DEVICE_ACTION_ENDORSE, DEVICE_ACTION_KEY_CLAIM,
    DEVICE_ACTION_LINK_CANCEL, DEVICE_ACTION_LINK_CREATE, DEVICE_ACTION_LINK_DECIDE,
    DEVICE_ACTION_LIST, DEVICE_ACTION_READ, DEVICE_ACTION_RENAME, DEVICE_ACTION_REVOKE,
    DEVICE_EVENT_ENDORSED, DEVICE_EVENT_LINK_CLAIMED, DEVICE_EVENT_LINKED, DEVICE_EVENT_REVOKED,
    DEVICE_REVOCATION_REASON_USER, DeviceEvent, DeviceInfo, DeviceRequest, DeviceResult,
    ReadMarker, device_approval_transcript, device_key_claim_ref, device_key_claim_transcript,
    device_link_binding_transcript, device_revocation_transcript, key_fingerprint,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tracing::warn;
use url::Url;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::identity::Identity;
use crate::security::safety_qr::{device_number, safety_qr_image};

use super::dm_devices::{DmTrustedDevice, parse_device_x25519};

/// Error returned when a server does not advertise `devices_v1`
/// (`errDevicesUnsupported`).
pub const ERR_DEVICES_UNSUPPORTED: &str = "this server does not support linked devices yet";

/// The server did not answer an approval properly, so the device may be linked.
pub const ERR_LINK_RESULT_UNKNOWN: &str = "the server did not say whether the device is linked";

/// How long a link waits for its device. Counted from the answer, because the
/// end that the server names is on the server's clock.
pub const DEVICE_LINK_TTL: Duration = Duration::from_secs(120);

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
/// dialog (`DeviceLinkView`). The URL, the code and the QR code let anybody claim
/// the link, so `Debug` leaves them out.
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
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

impl fmt::Debug for DeviceLinkView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceLinkView")
            .field("link_id", &self.link_id)
            .field("expires_at", &self.expires_at)
            .field("link_host", &self.link_host)
            .field("server_host", &self.server_host)
            .finish_non_exhaustive()
    }
}

/// What is wrong with how the server lists one of the account's devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceWarning {
    /// This account signed another key for it than the server lists.
    OtherKey,
    /// The list leaves it out, but messages are still sealed to it.
    Hidden,
    /// The list leaves it out, and the signed directory could not be loaded.
    HiddenUnclear,
    /// It was confirmed once; its ID is now listed with another key.
    HiddenRekeyed,
    /// It was confirmed once; no list shows it and no signed removal exists.
    HiddenGone,
}

/// Starts the [`DeviceView::row_id`] of a hidden device. A server that lists an
/// ID like this wants it to be taken for one.
pub const HIDDEN_ROW: &str = "hidden:";

/// One row of the "PWA / Mobile login" device list (`DeviceView`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeviceView {
    pub info: DeviceInfo,
    /// The number to compare, from the listed signing key ([`device_key_number`]).
    pub number: String,
    pub needs_confirm: bool,
    /// Set by [`mark_trusted_devices`]: a signature of this account covers
    /// exactly the listed keys. Never taken from the server's own flags.
    pub trusted: bool,
    /// `info` then carries the keys this account signed, not the listed ones.
    pub warning: Option<DeviceWarning>,
}

impl DeviceView {
    /// The row's name in the interface. A hidden device can have the ID of a
    /// listed one, so its number stands in for it.
    #[must_use]
    pub fn row_id(&self) -> String {
        if self.is_hidden() {
            format!("{HIDDEN_ROW}{}", self.number)
        } else {
            self.info.device_id.clone()
        }
    }

    /// Whether this row comes from this desktop's record, not from the server.
    #[must_use]
    pub fn is_hidden(&self) -> bool {
        !matches!(self.warning, None | Some(DeviceWarning::OtherKey))
    }

    /// The row of a device the server does not list as it should.
    #[must_use]
    pub fn hidden(device: &DmTrustedDevice, warning: DeviceWarning) -> Self {
        let (ed25519_public, x25519_public) = device_key_texts(device);
        Self {
            info: DeviceInfo {
                device_id: device.device_id.clone(),
                kind: device.kind.clone(),
                ed25519_public,
                x25519_public,
                ..Default::default()
            },
            number: device_number(&device.signing),
            warning: Some(warning),
            ..Default::default()
        }
    }
}

/// Device event plus what this client computed for it (`deviceEventView`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeviceEventView {
    /// As the server sent it. Its texts (`platform`) must not stand beside the
    /// number.
    pub event: DeviceEvent,
    /// The number of the claimed key. The user compares it with the one the new
    /// device shows; [`build_decide_device_link_request`] signs only this key.
    /// The server knows the link's secret and code, so nothing made from them
    /// can prove which device claimed it.
    pub number: String,
    /// Another device claimed the link as well. The link is gone: warn, and let
    /// the user start again.
    pub second_claim: bool,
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

    /// Keeps the keys of the first claim. A claim with other keys removes the
    /// link and returns false: the user may be comparing the first ones.
    #[must_use]
    pub fn record_claimed_keys(&self, link_id: &str, ed25519_pub: &str, x25519_pub: &str) -> bool {
        let mut map = self.links.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = map.get_mut(link_id) else {
            return false;
        };
        if entry.claimed_ed25519.is_empty() {
            entry.claimed_ed25519 = ed25519_pub.to_owned();
            entry.claimed_x25519 = x25519_pub.to_owned();
        }
        let same = entry.claimed_ed25519 == ed25519_pub && entry.claimed_x25519 == x25519_pub;
        if !same {
            map.remove(link_id);
        }
        same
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
/// different approver (`CreateDeviceLinkForTab`). `a` is the full digest of this
/// device's key: 64 bits of it would not name one key.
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
    let approver = hex::encode(Sha256::digest(identity.public_key.trim()));
    let k_enc = Zeroizing::new(URL_SAFE_NO_PAD.encode(&result.secret));
    // Match Go's url.Values.Encode() alphabetical key order: a, id, k.
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair("a", &approver);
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
}

/// Processes a [`DeviceEvent`] against pending `links`, computing the number of
/// the claimed key on verified `link_claimed` events and dropping claims for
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
        number: String::new(),
        second_claim: false,
    };
    if event.event == DEVICE_EVENT_LINK_CLAIMED {
        let keys = links.get(&event.link_id)?;
        let reference = if event.via == "code" {
            format!("code:{}", keys.code)
        } else {
            format!("link:{}", event.link_id)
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
        if links.record_claimed_keys(
            &event.link_id,
            &event.ed25519_public_key,
            &event.x25519_public_key,
        ) {
            view.number = device_key_number(&event.ed25519_public_key);
        } else {
            warn!(link_id = %event.link_id, "device link: claimed by a second device");
            view.second_claim = true;
        }
    }
    Some(ProcessedDeviceEvent {
        view,
        forget_own_devices,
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

/// The signing and encryption key a listing carries for a device, if both are usable.
#[must_use]
pub fn listed_keys(device: &DeviceInfo) -> Option<([u8; 32], [u8; 32])> {
    let signing = load_public_key(&device.ed25519_public).ok()?;
    Some((signing, parse_device_x25519(&device.x25519_public)?))
}

/// The keys of a verified device as the wire carries them (PEM and base64).
fn device_key_texts(device: &DmTrustedDevice) -> (String, String) {
    let signing = BASE64_STD.encode(device.signing);
    let pem = format!("-----BEGIN PUBLIC KEY-----\n{signing}\n-----END PUBLIC KEY-----\n");
    (pem, BASE64_STD.encode(device.x25519))
}

/// Flags devices in `views` whose listed signing and encryption keys are the
/// ones `trusted` verified for that device ID. When the server lists others, the
/// view gets the verified ones, which receive the messages.
pub fn mark_trusted_devices(views: &mut [DeviceView], trusted: &[DmTrustedDevice]) {
    for v in views.iter_mut() {
        let d = &mut v.info;
        if let Some(t) = trusted.iter().find(|t| t.device_id == d.device_id)
            && !d.current
            && !d.ed25519_public.is_empty()
            && listed_keys(d) != Some((t.signing, t.x25519))
        {
            v.warning = Some(DeviceWarning::OtherKey);
            v.number = device_number(&t.signing);
            (d.ed25519_public, d.x25519_public) = device_key_texts(t);
            continue;
        }
        v.trusted = d.revoked_at == 0
            && trusted.iter().any(|t| {
                t.device_id == d.device_id
                    && load_public_key(&d.ed25519_public).is_ok_and(|key| key == t.signing)
                    && parse_device_x25519(&d.x25519_public) == Some(t.x25519)
            });
    }
}

/// Whether `list` shows the device `own_id` exactly once and with this
/// device's real keys. The list's own `current` flag proves nothing.
/// Old servers share no signing key of any device; nothing can be confirmed
/// there, so their lists pass.
#[must_use]
pub fn own_device_listed(
    list: &[DeviceInfo],
    own_id: &str,
    own_ed25519: &str,
    own_x25519: &[u8; 32],
) -> bool {
    if list.iter().all(|d| d.ed25519_public.is_empty()) {
        return true;
    }
    let mut own = list.iter().filter(|d| d.device_id == own_id);
    let (false, Some(own), None) = (own_id.is_empty(), own.next(), own.next()) else {
        return false;
    };
    (own.x25519_public.is_empty()
        || parse_device_x25519(&own.x25519_public).as_ref() == Some(own_x25519))
        && load_public_key(&own.ed25519_public)
            .is_ok_and(|listed| load_public_key(own_ed25519).is_ok_and(|real| listed == real))
}

/// A device name from the server as it may be shown: short, without control or
/// invisible characters, and with its digits hidden when there are more than
/// eight, or five in a row, so that it cannot pass for (part of) a device
/// number. The same as `shownName` of the web app.
#[must_use]
pub fn device_label(name: &str) -> String {
    let hidden = |c: char| {
        c.is_control()
            // Default_Ignorable_Code_Point, line separators and annotations.
            || matches!(u32::from(c), 0xAD | 0x34F | 0x61C | 0x115F..=0x1160 | 0x17B4..=0x17B5
                | 0x180B..=0x180F | 0x200B..=0x200F | 0x2028..=0x202E | 0x2060..=0x206F | 0x3164
                | 0xFE00..=0xFE0F | 0xFEFF | 0xFFA0 | 0xFFF0..=0xFFFB | 0x1BCA0..=0x1BCA3
                | 0x1D173..=0x1D17A | 0xE0000..=0xE0FFF)
    };
    let name: String = name.chars().filter(|&c| !hidden(c)).collect();
    let name: String = name.trim().chars().take(64).collect();
    let longest_run = name
        .split(|c: char| !c.is_numeric())
        .map(|run| run.chars().count());
    if name.chars().filter(|c| c.is_numeric()).count() > 8 || longest_run.max() >= Some(5) {
        return name.replace(char::is_numeric, "•");
    }
    name
}

/// The number the user compares for a device, or empty without a usable key.
#[must_use]
pub fn device_key_number(ed25519_public: &str) -> String {
    load_public_key(ed25519_public)
        .map(|key| device_number(&key))
        .unwrap_or_default()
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
/// (`signedRevokeRequest`). The signature names the keys `verified` has, the
/// device's entry in the list this client checked, and only without one those
/// the server lists: what is not named stays valid. Returns the request and
/// whether the server lists other keys than `verified`.
pub fn build_signed_revoke_request(
    principal: &str,
    self_device: &str,
    device_id: &str,
    fresh_list: Option<&[DeviceInfo]>,
    verified: Option<&DmTrustedDevice>,
    identity: &Identity,
    now_unix: i64,
) -> Result<(DeviceRequest, bool), String> {
    let mut req = DeviceRequest {
        action: DEVICE_ACTION_REVOKE.to_owned(),
        device_id: device_id.to_owned(),
        ..Default::default()
    };
    if principal.is_empty() || self_device.is_empty() {
        return Ok((req, false));
    }
    let list = fresh_list.ok_or_else(|| "device list required".to_owned())?;
    let listed = list.iter().find(|d| d.device_id == device_id);
    let (ed25519, x25519) = match (verified, listed) {
        (Some(v), _) => device_key_texts(v),
        (None, Some(d)) => (d.ed25519_public.clone(), d.x25519_public.clone()),
        (None, None) => return Err("device not found".to_owned()),
    };
    let differs = verified.is_some_and(|v| {
        listed.is_none_or(|d| {
            !d.ed25519_public.is_empty() && listed_keys(d) != Some((v.signing, v.x25519))
        })
    });
    let self_info = list.iter().find(|d| d.device_id == self_device);
    let can_sign = (verified.is_some() || self_info.is_some_and(|s| s.first_device || s.confirmed))
        && !ed25519.is_empty()
        && valid_claimed_device_keys(&ed25519, &x25519);
    if !can_sign {
        return Ok((req, differs));
    }
    let transcript = device_revocation_transcript(
        principal,
        self_device,
        device_id,
        &ed25519,
        &x25519,
        now_unix,
        DEVICE_REVOCATION_REASON_USER,
    );
    let signature = sign_challenge(&identity.private_key, &transcript)
        .map_err(|e| e.to_string())?
        .to_vec();
    req.signature = signature;
    req.revoked_at = now_unix;
    Ok((req, differs))
}

/// The error when the server did not confirm the revocation of a device whose
/// key it hides; this desktop has recorded it anyway.
#[must_use]
pub fn hidden_key_revoke_error(err: &str) -> String {
    format!(
        "This desktop no longer sends to the device, but the server did not confirm the \
         revocation ({err}). Your contacts and your other devices may still send to it. Tell them."
    )
}

/// The error when the server did not confirm the revocation of a device that
/// has the account's own key, as this desktop itself does.
#[must_use]
pub fn shared_key_revoke_error(err: &str) -> String {
    format!(
        "It was not cut off ({err}). This device has the key that all computers of your account \
         share, so nothing can block it alone and your private messages still go to it. If it is \
         lost or stolen, use a new identity. If you do not know it, the server may have listed \
         this computer twice."
    )
}

/// Builds a `DeviceActionLinkDecide` request, signing approval and (when
/// `server_binding` is present) the TLS server binding (`DecideDeviceLinkForTab`).
/// `number` is the one the user compared; an approval signs only its key.
#[allow(clippy::too_many_arguments)]
pub fn build_decide_device_link_request(
    links: &DeviceLinkState,
    principal: &str,
    self_device: &str,
    link_id: &str,
    approve: bool,
    ed25519_public: &str,
    x25519_public: &str,
    number: &str,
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
    if approve && (number.is_empty() || device_key_number(ed25519_public) != number) {
        return Err("the number is not the one of the claiming device".to_owned());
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
