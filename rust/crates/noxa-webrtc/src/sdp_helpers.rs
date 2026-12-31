//! SDP budget validation, extension ID stabilization, published video SDP
//! inspection, native peer offer validation, DTLS fingerprint extraction,
//! slot naming/diffing, and STUN username parsing (`peer.go`,
//! `peer_extensions.go`, `peer_video_bounds.go`, `published_video_sdp_log.go`,
//! `native_peer.go`, `voice.go`, `router_slots.go`, `engine.go`).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::IpAddr;

use crate::rtp::{SLOT_CAM, SLOT_MIC, SLOT_SCREEN, SLOT_SCREEN_AUDIO};

/// Separator between publisher ID and non-default slot name in MSID track and
/// stream IDs (`router.go:slotSep`).
pub const SLOT_SEP: &str = "|";

/// Bounds the `a=ssrc` / `a=ssrc-group` lines a remote description may carry
/// (`peer.go:maxRemoteSSRCAttributes`).
pub const MAX_REMOTE_SSRC_ATTRIBUTES: usize = 512;
/// Bounds the `m=` sections a remote description may carry
/// (`peer.go:maxRemoteMediaSections`).
pub const MAX_REMOTE_MEDIA_SECTIONS: usize = 384;
/// Bounds distinct remote ICE candidates per ICE credential epoch
/// (`peer.go:maxRemoteICECandidates`).
pub const MAX_REMOTE_ICE_CANDIDATES: usize = 64;
/// Bounds `a=rid` lines and simulcast layer tracks per peer (`peer.go:maxRemoteRIDs`).
pub const MAX_REMOTE_RIDS: usize = 16;
/// Bounds per-section video formats recorded in negotiation logs
/// (`published_video_sdp_log.go:maxLoggedVideoFormats`).
pub const MAX_LOGGED_VIDEO_FORMATS: usize = 24;

/// Structured peer / signaling error matching Go's exported `Err*` sentinels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerError {
    NoPeer,
    PeerReset(String),
    PeerNotNegotiated,
    OfferCollision,
    SdpTooManyRids,
    TooManyIceCandidates,
    SdpTooManySsrcs,
    SdpTooManyMediaSections,
    NativeSlot,
    EngineClosed,
    /// The media socket refused a datagram.
    Send {
        kind: std::io::ErrorKind,
        os_error: Option<i32>,
    },
    Other(String),
}

impl fmt::Display for PeerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPeer => write!(f, "webrtc: no peer connection for client"),
            Self::PeerReset(detail) if detail.is_empty() => {
                write!(f, "webrtc: media negotiation requires reconnect")
            }
            Self::PeerReset(detail) => {
                write!(f, "webrtc: media negotiation requires reconnect: {detail}")
            }
            Self::PeerNotNegotiated => write!(f, "webrtc: initial negotiation not complete"),
            Self::OfferCollision => write!(f, "webrtc negotiation collision"),
            Self::SdpTooManyRids => {
                write!(
                    f,
                    "webrtc: session description declares too many simulcast layers"
                )
            }
            Self::TooManyIceCandidates => write!(f, "webrtc: too many remote ICE candidates"),
            Self::SdpTooManySsrcs => {
                write!(f, "webrtc: session description declares too many SSRCs")
            }
            Self::SdpTooManyMediaSections => {
                write!(
                    f,
                    "webrtc: session description declares too many media sections"
                )
            }
            Self::NativeSlot => write!(
                f,
                "webrtc: the native media peer may only send declared screen and screenaudio tracks"
            ),
            Self::EngineClosed => write!(f, "webrtc: engine is closed"),
            Self::Send {
                os_error: Some(code),
                ..
            } => write!(f, "send_to: {}", std::io::Error::from_raw_os_error(*code)),
            Self::Send { kind, .. } => write!(f, "send_to: {kind}"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for PeerError {}

/// Engine key of `client_id`'s native media peer (`native_peer.go:NativePeerID`).
pub fn native_peer_id(client_id: &str) -> String {
    format!("{client_id}{SLOT_SEP}native")
}

/// Reports whether the native media peer may publish `slot` (`router_slots.go:nativeSlot`).
pub fn native_slot(slot: &str) -> bool {
    slot == SLOT_SCREEN || slot == SLOT_SCREEN_AUDIO
}

/// Reports whether `slot` is a default slot (`mic` or `cam`).
pub fn is_default_slot(slot: &str) -> bool {
    slot == SLOT_MIC || slot == SLOT_CAM
}

/// Returns the default slot for an undeclared track of the given kind.
pub fn default_slot(is_video: bool) -> &'static str {
    if is_video { SLOT_CAM } else { SLOT_MIC }
}

/// Maps a known slot name to `Some(is_video)`, or `None` for unknown slots.
pub fn slot_is_video(slot: &str) -> Option<bool> {
    match slot {
        SLOT_MIC | SLOT_SCREEN_AUDIO => Some(false),
        SLOT_CAM | SLOT_SCREEN => Some(true),
        _ => None,
    }
}

/// MSID stream ID for a publisher's default tracks (`router_slots.go:publisherStreamID`).
pub fn publisher_stream_id(publisher_id: &str) -> String {
    format!("noxa-{publisher_id}")
}

/// MSID track ID a subscriber sees for `(publisher_id, slot)` (`router_slots.go:slotTrackID`).
pub fn slot_track_id(publisher_id: &str, slot: &str) -> String {
    if slot == SLOT_MIC {
        publisher_id.to_owned()
    } else {
        format!("{publisher_id}{SLOT_SEP}{slot}")
    }
}

/// MSID stream ID for `(publisher_id, slot)` (`router_slots.go:slotStreamID`).
pub fn slot_stream_id(publisher_id: &str, slot: &str) -> String {
    if slot == SLOT_MIC {
        publisher_stream_id(publisher_id)
    } else {
        format!("{}{SLOT_SEP}{slot}", publisher_stream_id(publisher_id))
    }
}

/// Reports `(added, removed)` slots between `before` and `after`
/// (`router_slots.go:slotDiff`).
pub fn slot_diff(before: &[String], after: &[String]) -> (Vec<String>, Vec<String>) {
    let had: HashSet<&str> = before.iter().map(String::as_str).collect();
    let has: HashSet<&str> = after.iter().map(String::as_str).collect();
    let added = after
        .iter()
        .filter(|s| !had.contains(s.as_str()))
        .cloned()
        .collect();
    let removed = before
        .iter()
        .filter(|s| !has.contains(s.as_str()))
        .cloned()
        .collect();
    (added, removed)
}

/// Filters host-only bridge adapters from ICE gathering (`engine.go:usableICEInterface`).
pub fn usable_ice_interface(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    for prefix in ["docker", "veth", "virbr", "vboxnet", "vmnet", "br-"] {
        if n.starts_with(prefix) {
            return false;
        }
    }
    true
}

/// Splits SDP text on both CR and LF like Pion's SDP lexer.
fn sdp_lines(sdp: &str) -> impl Iterator<Item = &str> {
    sdp.split(['\r', '\n']).filter(|l| !l.is_empty())
}

/// Enforces remote SDP attribute budgets (`peer.go:checkRemoteSDPBudget`).
pub fn check_remote_sdp_budget(sdp: &str) -> Result<(), PeerError> {
    let (mut ssrcs, mut sections, mut candidates, mut rids) = (0usize, 0usize, 0usize, 0usize);
    for line in sdp_lines(sdp) {
        let line = line.trim();
        if line.starts_with("a=ssrc") {
            ssrcs += 1;
            if ssrcs > MAX_REMOTE_SSRC_ATTRIBUTES {
                return Err(PeerError::SdpTooManySsrcs);
            }
        }
        if line.starts_with("a=rid") {
            rids += 1;
            if rids > MAX_REMOTE_RIDS {
                return Err(PeerError::SdpTooManyRids);
            }
        }
        if line.starts_with("m=") {
            sections += 1;
            if sections > MAX_REMOTE_MEDIA_SECTIONS {
                return Err(PeerError::SdpTooManyMediaSections);
            }
        }
        if line.starts_with("a=candidate:") {
            candidates += 1;
            if candidates > MAX_REMOTE_ICE_CANDIDATES {
                return Err(PeerError::TooManyIceCandidates);
            }
        }
    }
    Ok(())
}

/// Extracts all `candidate:...` attribute values from a remote SDP description
/// (`peer.go:descriptionCandidates`).
pub fn description_candidates(sdp: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in sdp_lines(sdp) {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("a=candidate:") {
            out.push(format!("candidate:{rest}"));
        }
    }
    out
}

/// Reports whether `offer_sdp` carries new remote ICE credentials relative to
/// `current_ufrag` (`peer.go:offerRestartsICE`).
pub fn offer_restarts_ice(offer_sdp: &str, current_ufrag: &str) -> bool {
    if current_ufrag.is_empty() {
        return false;
    }
    let Some(parsed) = parse_sdp_sections(offer_sdp) else {
        return false;
    };
    if parsed
        .session_attrs
        .iter()
        .any(|(k, v)| k == "ice-ufrag" && v == current_ufrag)
    {
        return false;
    }
    for media in &parsed.media {
        if media
            .attrs
            .iter()
            .any(|(k, v)| k == "ice-ufrag" && v == current_ufrag)
        {
            return false;
        }
    }
    true
}

/// Extracts the first `ice-ufrag` from an SDP description.
pub fn extract_sdp_ufrag(sdp: &str) -> Option<String> {
    for line in sdp_lines(sdp) {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("a=ice-ufrag:") {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_owned());
            }
        }
    }
    None
}

/// Extracts the first `ice-pwd` from an SDP description.
pub fn extract_sdp_pwd(sdp: &str) -> Option<String> {
    for line in sdp_lines(sdp) {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("a=ice-pwd:") {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_owned());
            }
        }
    }
    None
}

/// Extracts the single unambiguous remote DTLS fingerprint from an SDP
/// description (`voice.go:remoteFingerprint`).
pub fn remote_fingerprint(raw: &str) -> Result<String, PeerError> {
    let parsed = parse_sdp_sections(raw)
        .ok_or_else(|| PeerError::Other("parsing remote SDP: invalid SDP".to_owned()))?;
    let mut fingerprint = String::new();
    let mut read = |attrs: &[(String, String)]| -> Result<(), PeerError> {
        for (k, v) in attrs {
            if k != "fingerprint" {
                continue;
            }
            let normalized = v
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            if normalized.is_empty() || (!fingerprint.is_empty() && fingerprint != normalized) {
                return Err(PeerError::Other(
                    "inconsistent remote DTLS fingerprint".to_owned(),
                ));
            }
            fingerprint = normalized;
        }
        Ok(())
    };
    read(&parsed.session_attrs)?;
    for media in &parsed.media {
        read(&media.attrs)?;
    }
    if fingerprint.is_empty() {
        return Err(PeerError::Other(
            "remote DTLS fingerprint missing".to_owned(),
        ));
    }
    Ok(fingerprint)
}

/// Keeps established RTP header extension IDs and assigns never-negotiated
/// server extensions downward from 246..=16 (`peer_extensions.go:stabilizeOfferExtensions`).
pub fn stabilize_offer_extensions(offer: &str, remote: &str) -> Result<String, String> {
    fn parse_ext(line: &str) -> Option<(String, String)> {
        let rest = line.strip_prefix("a=extmap:")?;
        let mut fields = rest.split_whitespace();
        let first = fields.next()?;
        let uri = fields.next()?;
        let raw_id = first.split('/').next()?;
        let id: i32 = raw_id.parse().ok()?;
        if !(1..=246).contains(&id) {
            return None;
        }
        Some((id.to_string(), uri.to_owned()))
    }

    let mut established: HashSet<(String, String)> = HashSet::new();
    let mut used: HashSet<String> = HashSet::new();
    for line in remote.split('\n') {
        if let Some(ext) = parse_ext(line) {
            used.insert(ext.0.clone());
            established.insert(ext);
        }
    }

    let mut lines: Vec<String> = offer.split("\r\n").map(str::to_owned).collect();
    let mut replacements: HashMap<(String, String), String> = HashMap::new();
    let mut next_id: i32 = 246;
    for line in &mut lines {
        let Some(ext) = parse_ext(line) else {
            continue;
        };
        if established.contains(&ext) {
            continue;
        }
        let id = if let Some(existing) = replacements.get(&ext) {
            existing.clone()
        } else {
            while next_id >= 16 && used.contains(&next_id.to_string()) {
                next_id -= 1;
            }
            if next_id < 16 {
                return Err("webrtc: no free two-byte RTP extension ID".to_owned());
            }
            let assigned = next_id.to_string();
            used.insert(assigned.clone());
            replacements.insert(ext, assigned.clone());
            next_id -= 1;
            assigned
        };
        let value = line.strip_prefix("a=extmap:").unwrap_or("");
        let id_end = value.find(['/', ' ', '\t']).unwrap_or(value.len());
        *line = format!("a=extmap:{id}{}", &value[id_end..]);
    }
    Ok(lines.join("\r\n"))
}

/// Validates a native media peer offer: only `screen` and `screenaudio` slots
/// are allowed, and every sending media section must declare an MSID track ID
/// mapped to a slot of matching kind (`native_peer.go:checkNativeOffer`).
pub fn check_native_offer(
    offer_sdp: &str,
    slots: &HashMap<String, String>,
) -> Result<(), PeerError> {
    for slot in slots.values() {
        if !native_slot(slot) {
            return Err(PeerError::NativeSlot);
        }
    }
    let parsed = parse_sdp_sections(offer_sdp)
        .ok_or_else(|| PeerError::Other("parsing remote SDP: invalid SDP".to_owned()))?;
    for media in &parsed.media {
        let is_video = match media.media.as_str() {
            "audio" => false,
            "video" => true,
            _ => continue,
        };
        if media.port == 0 {
            continue;
        }
        let mut sending = true;
        for (k, _) in &media.attrs {
            if k == "recvonly" || k == "inactive" {
                sending = false;
            }
        }
        if !sending {
            continue;
        }
        let msid = media
            .attrs
            .iter()
            .find(|(k, _)| k == "msid")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        let fields: Vec<&str> = msid.split_whitespace().collect();
        if fields.len() != 2 {
            return Err(PeerError::NativeSlot);
        }
        let slot = slots.get(fields[1]).map(String::as_str).unwrap_or("");
        if slot_is_video(slot) != Some(is_video) {
            return Err(PeerError::NativeSlot);
        }
    }
    Ok(())
}

/// Summary of one client-published video m-section paired with the server's
/// answer (`published_video_sdp_log.go:publishedVideoSection`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedVideoSection {
    pub mid: String,
    pub track_id: String,
    pub offer_direction: String,
    pub offer_formats: Vec<String>,
    pub answer_port: i32,
    pub answer_direction: String,
    pub answer_formats: Vec<String>,
    pub answered: bool,
}

impl PublishedVideoSection {
    pub fn rejected(&self) -> bool {
        if !self.answered || self.answer_port == 0 {
            return true;
        }
        self.answer_direction != "recvonly" && self.answer_direction != "sendrecv"
    }
}

/// Pairs client sending video m-sections with answer sections by `mid`
/// (`published_video_sdp_log.go:publishedVideoSections`).
pub fn published_video_sections(
    offer_sdp: &str,
    answer_sdp: &str,
) -> Result<Vec<PublishedVideoSection>, String> {
    let offer = parse_sdp_sections(offer_sdp).ok_or_else(|| "invalid offer SDP".to_owned())?;
    let answer = parse_sdp_sections(answer_sdp).ok_or_else(|| "invalid answer SDP".to_owned())?;

    let mut answers: HashMap<&str, &SdpMediaSection> = HashMap::new();
    for m in &answer.media {
        if let Some(mid) = m.attr("mid") {
            answers.insert(mid, m);
        }
    }
    let mut sections = Vec::new();
    for m in &offer.media {
        if m.media != "video" {
            continue;
        }
        let direction = media_direction(&offer.session_attrs, &m.attrs);
        if direction != "sendonly" && direction != "sendrecv" {
            continue;
        }
        let mid = m.attr("mid").unwrap_or("").to_owned();
        let mut section = PublishedVideoSection {
            mid: mid.clone(),
            track_id: msid_track_id(&m.attrs),
            offer_direction: direction.to_owned(),
            offer_formats: video_formats(m),
            answer_port: 0,
            answer_direction: String::new(),
            answer_formats: Vec::new(),
            answered: false,
        };
        if !mid.is_empty()
            && let Some(reply) = answers.get(mid.as_str())
        {
            section.answered = true;
            section.answer_port = reply.port;
            section.answer_direction =
                media_direction(&answer.session_attrs, &reply.attrs).to_owned();
            section.answer_formats = video_formats(reply);
        }
        sections.push(section);
    }
    Ok(sections)
}

/// Validated offered video section metadata (`inspect_offered_video_sections`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OfferedVideoSections {
    pub orders: HashMap<String, Vec<String>>,
    pub inactive: HashMap<String, bool>,
}

/// Validates offered video `a=fmtp` lines (rejecting malformed or duplicate
/// per-payload `fmtp`) and extracts per-mid offered payload order and inactive
/// flag (`peer_video_bounds.go:setVideoBoundsCodecPreferences`).
pub fn inspect_offered_video_sections(offer_sdp: &str) -> Result<OfferedVideoSections, String> {
    let parsed = parse_sdp_sections(offer_sdp)
        .ok_or_else(|| "reading offered video codecs: invalid SDP".to_owned())?;
    let mut orders = HashMap::new();
    let mut inactive_offers = HashMap::new();
    for media in &parsed.media {
        if media.media != "video" {
            continue;
        }
        let mut formats: HashSet<u8> = HashSet::new();
        for (k, v) in &media.attrs {
            if k != "fmtp" {
                continue;
            }
            let fields: Vec<&str> = v.split_whitespace().collect();
            if fields.len() < 2 {
                return Err("invalid video format parameters".to_owned());
            }
            let pt: u8 = fields[0]
                .parse()
                .ok()
                .filter(|&p| p <= 127)
                .ok_or_else(|| "ambiguous video format parameters".to_owned())?;
            if !formats.insert(pt) {
                return Err("ambiguous video format parameters".to_owned());
            }
        }
        let mid = media.attr("mid").unwrap_or("").to_owned();
        let inactive = media.attrs.iter().any(|(k, _)| k == "inactive") || media.port == 0;
        inactive_offers.insert(mid.clone(), inactive);
        orders.insert(mid, media.formats.clone());
    }
    Ok(OfferedVideoSections {
        orders,
        inactive: inactive_offers,
    })
}

/// Extracts the IP address from an ICE candidate attribute string
/// (`candidate:<foundation> <component> <protocol> <priority> <ip> <port> ...`).
pub fn candidate_ip(candidate: &str) -> Option<IpAddr> {
    let trimmed = candidate.trim();
    let body = trimmed
        .strip_prefix("a=candidate:")
        .or_else(|| trimmed.strip_prefix("candidate:"))
        .unwrap_or(trimmed);
    let mut fields = body.split_whitespace();
    let _foundation = fields.next()?;
    let _component = fields.next()?;
    let _protocol = fields.next()?;
    let _priority = fields.next()?;
    let ip_str = fields.next()?;
    ip_str.parse::<IpAddr>().ok()
}

/// Extracts `(local_ufrag, remote_ufrag)` from the USERNAME attribute of a
/// STUN Binding Request (`0x0001`) or Binding Response (`0x0101`)
/// (RFC 5389 / RFC 8445).
pub fn stun_username(datagram: &[u8]) -> Option<(&str, &str)> {
    // STUN header is 20 bytes: type 0x0001 (Binding Request) or 0x0101
    // (Binding Response), magic cookie 0x2112A442.
    if datagram.len() < 20
        || !matches!((datagram[0], datagram[1]), (0x00, 0x01) | (0x01, 0x01))
        || datagram[4..8] != [0x21, 0x12, 0xA4, 0x42]
    {
        return None;
    }
    let msg_len = u16::from_be_bytes([datagram[2], datagram[3]]) as usize;
    if !msg_len.is_multiple_of(4) || 20 + msg_len > datagram.len() {
        return None;
    }
    let body = &datagram[..20 + msg_len];
    let mut at = 20;
    while at + 4 <= body.len() {
        let attr_type = u16::from_be_bytes([body[at], body[at + 1]]);
        let attr_len = u16::from_be_bytes([body[at + 2], body[at + 3]]) as usize;
        let value_end = at.checked_add(4)?.checked_add(attr_len)?;
        let value = body.get(at + 4..value_end)?;
        if attr_type == 0x0006 {
            let text = std::str::from_utf8(value).ok()?;
            let (local, remote) = text.split_once(':')?;
            return Some((local, remote));
        }
        let padded = attr_len.checked_add(3)? & !3;
        at = at.checked_add(4)?.checked_add(padded)?;
    }
    None
}

/// Reports whether a valid STUN header represents a response (success or error).
pub fn stun_is_response(datagram: &[u8]) -> bool {
    datagram.len() >= 20
        && (datagram[0] & 0xC0) == 0
        && datagram[4..8] == [0x21, 0x12, 0xA4, 0x42]
        && (u16::from_be_bytes([datagram[0], datagram[1]]) & 0x0100) != 0
}

fn sha1_digest(input: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((input.len() + 9 + 63) & !63);
    msg.extend_from_slice(input);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub(crate) fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha1_digest(key);
        k[..20].copy_from_slice(&hashed);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Vec::with_capacity(64 + data.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(data);
    let inner_hash = sha1_digest(&inner);

    let mut outer = [0u8; 84];
    outer[..64].copy_from_slice(&opad);
    outer[64..].copy_from_slice(&inner_hash);
    sha1_digest(&outer)
}

/// Verifies RFC 5389 §15.4 `MESSAGE-INTEGRITY` (HMAC-SHA1) on a STUN datagram
/// using `key` (the peer's short-term ICE password), rejecting messages with
/// missing/invalid MACs or unexpected attributes after `MESSAGE-INTEGRITY`.
pub fn verify_stun_message_integrity(datagram: &[u8], key: &[u8]) -> bool {
    if key.is_empty() || datagram.len() < 20 {
        return false;
    }
    if (datagram[0] & 0xC0) != 0 || datagram[4..8] != [0x21, 0x12, 0xA4, 0x42] {
        return false;
    }
    let msg_len = u16::from_be_bytes([datagram[2], datagram[3]]) as usize;
    if !msg_len.is_multiple_of(4) || 20 + msg_len > datagram.len() {
        return false;
    }
    let body = &datagram[..20 + msg_len];
    let mut at = 20;
    while at + 4 <= body.len() {
        let attr_type = u16::from_be_bytes([body[at], body[at + 1]]);
        let attr_len = u16::from_be_bytes([body[at + 2], body[at + 3]]) as usize;
        let Some(value_end) = at.checked_add(4).and_then(|v| v.checked_add(attr_len)) else {
            return false;
        };
        if value_end > body.len() {
            return false;
        }
        let Some(padded) = attr_len.checked_add(3).map(|v| v & !3) else {
            return false;
        };
        let Some(next_at) = at.checked_add(4).and_then(|v| v.checked_add(padded)) else {
            return false;
        };
        if attr_type == 0x0008 {
            if attr_len != 20 {
                return false;
            }
            // Per RFC 5389 §15.4, only a single trailing FINGERPRINT (0x8028,
            // 4 bytes) may follow MESSAGE-INTEGRITY.
            if next_at != body.len() {
                if next_at + 8 != body.len() {
                    return false;
                }
                let trail_type = u16::from_be_bytes([body[next_at], body[next_at + 1]]);
                let trail_len = u16::from_be_bytes([body[next_at + 2], body[next_at + 3]]);
                if trail_type != 0x8028 || trail_len != 4 {
                    return false;
                }
            }
            let Ok(adjusted_len) = u16::try_from((at - 20) + 24) else {
                return false;
            };
            let mut signed = Vec::with_capacity(at);
            signed.extend_from_slice(&body[0..2]);
            signed.extend_from_slice(&adjusted_len.to_be_bytes());
            signed.extend_from_slice(&body[4..at]);
            let expected = hmac_sha1(key, &signed);
            let actual = &body[at + 4..at + 24];
            let mut diff = 0u8;
            for i in 0..20 {
                diff |= expected[i] ^ actual[i];
            }
            return diff == 0;
        }
        at = next_at;
    }
    false
}

/// Removes embedded `a=candidate:` lines whose IP address is rejected by
/// `permits`, recognizing `\r\n`, `\n`, and bare `\r` separators while
/// preserving original line endings.
pub fn filter_sdp_candidates<F>(sdp: &str, mut permits: F) -> String
where
    F: FnMut(IpAddr) -> bool,
{
    let mut out = String::with_capacity(sdp.len());
    let bytes = sdp.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
        let mut end = start;
        while end < bytes.len() && bytes[end] != b'\n' && bytes[end] != b'\r' {
            end += 1;
        }
        if end < bytes.len() {
            if bytes[end] == b'\r' && end + 1 < bytes.len() && bytes[end + 1] == b'\n' {
                end += 2;
            } else {
                end += 1;
            }
        }
        let raw = &sdp[start..end];
        start = end;
        let trimmed = raw.trim();
        if trimmed.starts_with("a=candidate:")
            && let Some(ip) = candidate_ip(trimmed)
            && !permits(ip)
        {
            continue;
        }
        out.push_str(raw);
    }
    out
}

// ---------------------------------------------------------------------------
// Minimal RFC 8866 SDP section parser (zero external crate ambiguity)
// ---------------------------------------------------------------------------

struct SdpParsed {
    session_attrs: Vec<(String, String)>,
    media: Vec<SdpMediaSection>,
}

struct SdpMediaSection {
    media: String,
    port: i32,
    formats: Vec<String>,
    attrs: Vec<(String, String)>,
}

impl SdpMediaSection {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

fn parse_sdp_sections(raw: &str) -> Option<SdpParsed> {
    let mut has_v = false;
    let mut session_attrs = Vec::new();
    let mut media: Vec<SdpMediaSection> = Vec::new();

    for line in sdp_lines(raw) {
        let line = line.trim_end();
        if line.len() < 2 || line.as_bytes()[1] != b'=' {
            return None;
        }
        let kind = line.as_bytes()[0] as char;
        let value = &line[2..];
        match kind {
            'v' => {
                if value != "0" {
                    return None;
                }
                has_v = true;
            }
            'm' => {
                let mut fields = value.split_whitespace();
                let media_kind = fields.next()?.to_owned();
                let port_token = fields.next()?;
                let port_str = port_token.split('/').next()?;
                let port: i32 = port_str.parse().ok()?;
                let _proto = fields.next()?;
                let formats: Vec<String> = fields.map(str::to_owned).collect();
                media.push(SdpMediaSection {
                    media: media_kind,
                    port,
                    formats,
                    attrs: Vec::new(),
                });
            }
            'a' => {
                let (k, v) = match value.split_once(':') {
                    Some((k, v)) => (k.to_owned(), v.to_owned()),
                    None => (value.to_owned(), String::new()),
                };
                if let Some(cur) = media.last_mut() {
                    cur.attrs.push((k, v));
                } else {
                    session_attrs.push((k, v));
                }
            }
            _ => {}
        }
    }
    if !has_v {
        return None;
    }
    Some(SdpParsed {
        session_attrs,
        media,
    })
}

fn direction_in(attrs: &[(String, String)]) -> Option<&'static str> {
    for (k, _) in attrs {
        match k.as_str() {
            "sendrecv" => return Some("sendrecv"),
            "sendonly" => return Some("sendonly"),
            "recvonly" => return Some("recvonly"),
            "inactive" => return Some("inactive"),
            _ => {}
        }
    }
    None
}

fn media_direction(
    session_attrs: &[(String, String)],
    media_attrs: &[(String, String)],
) -> &'static str {
    direction_in(media_attrs)
        .or_else(|| direction_in(session_attrs))
        .unwrap_or("sendrecv")
}

fn msid_track_id(attrs: &[(String, String)]) -> String {
    if let Some((_, value)) = attrs.iter().find(|(k, _)| k == "msid") {
        let fields: Vec<&str> = value.split_whitespace().collect();
        if fields.len() >= 2 {
            return fields[1].to_owned();
        }
        return String::new();
    }
    for (k, v) in attrs {
        if k != "ssrc" {
            continue;
        }
        let fields: Vec<&str> = v.split_whitespace().collect();
        if fields.len() == 3 && fields[1].starts_with("msid:") {
            return fields[2].to_owned();
        }
    }
    String::new()
}

fn video_formats(media: &SdpMediaSection) -> Vec<String> {
    let mut names: HashMap<&str, &str> = HashMap::new();
    let mut params: HashMap<&str, &str> = HashMap::new();
    for (k, v) in &media.attrs {
        let Some((payload, rest)) = v.split_once(' ') else {
            continue;
        };
        if payload.parse::<u8>().ok().filter(|&p| p <= 127).is_none() {
            continue;
        }
        match k.as_str() {
            "rtpmap" => {
                names.insert(payload, rest);
            }
            "fmtp" => {
                params.insert(payload, rest);
            }
            _ => {}
        }
    }
    let mut formats = Vec::with_capacity(media.formats.len().min(MAX_LOGGED_VIDEO_FORMATS));
    for payload in &media.formats {
        if formats.len() == MAX_LOGGED_VIDEO_FORMATS {
            formats.push("...".to_owned());
            break;
        }
        let name = names.get(payload.as_str()).copied().unwrap_or("");
        let mut entry = format!("{payload} {name}");
        if let Some(fmtp) = params.get(payload.as_str())
            && !fmtp.is_empty()
        {
            entry.push_str(" [");
            entry.push_str(fmtp);
            entry.push(']');
        }
        formats.push(entry);
    }
    formats
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_stun(msg_type: [u8; 2], declared_len: u16, attrs: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(20 + attrs.len());
        out.extend_from_slice(&msg_type);
        out.extend_from_slice(&declared_len.to_be_bytes());
        out.extend_from_slice(&[0x21, 0x12, 0xA4, 0x42]);
        out.extend_from_slice(&[0x55u8; 12]);
        out.extend_from_slice(attrs);
        out
    }

    #[test]
    fn stun_username_bounds_and_request_response_support() {
        // Valid Binding Request (0x0001) and Binding Response (0x0101)
        let mut attr = vec![0x00, 0x06, 0x00, 0x09];
        attr.extend_from_slice(b"loc1:rem1");
        attr.extend_from_slice(&[0, 0, 0]); // pad to 4 bytes -> 16 bytes total
        assert_eq!(
            stun_username(&build_stun([0x00, 0x01], 16, &attr)),
            Some(("loc1", "rem1"))
        );
        assert_eq!(
            stun_username(&build_stun([0x01, 0x01], 16, &attr)),
            Some(("loc1", "rem1"))
        );

        // Truncated datagram: declared msg_len > available bytes -> None
        assert_eq!(stun_username(&build_stun([0x00, 0x01], 24, &attr)), None);
        // Unaligned msg_len (not multiple of 4) -> None
        assert_eq!(stun_username(&build_stun([0x00, 0x01], 13, &attr)), None);
        // Attribute extending past declared msg_len even if trailing bytes exist -> None
        assert_eq!(stun_username(&build_stun([0x00, 0x01], 8, &attr)), None);
        // Unsupported STUN type (Indication 0x0011) -> None
        assert_eq!(stun_username(&build_stun([0x00, 0x11], 16, &attr)), None);
    }

    #[test]
    fn filter_sdp_candidates_strips_disallowed_ips() {
        let sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=candidate:1 1 udp 2122260223 169.254.169.254 5000 typ host\r\na=candidate:2 1 udp 2122260223 203.0.113.10 5001 typ host\r\n";
        let filtered = filter_sdp_candidates(sdp, |ip| !ip.to_string().starts_with("169.254."));
        assert!(!filtered.contains("169.254.169.254"));
        assert!(filtered.contains("203.0.113.10"));

        // Bare CR line endings must also be parsed and filtered.
        let cr_sdp = "v=0\rm=audio 9 UDP/TLS/RTP/SAVPF 111\ra=candidate:1 1 udp 2122260223 169.254.169.254 5000 typ host\ra=candidate:2 1 udp 2122260223 203.0.113.10 5001 typ host\r";
        let cr_filtered =
            filter_sdp_candidates(cr_sdp, |ip| !ip.to_string().starts_with("169.254."));
        assert!(!cr_filtered.contains("169.254.169.254"));
        assert!(cr_filtered.contains("203.0.113.10"));
        assert!(cr_filtered.contains("v=0\rm=audio"));
    }

    #[test]
    fn sha1_and_stun_message_integrity_verification() {
        // FIPS 180-4 SHA-1("abc") vector.
        let digest = sha1_digest(b"abc");
        assert_eq!(
            digest,
            [
                0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a, 0xba, 0x3e, 0x25, 0x71, 0x78, 0x50,
                0xc2, 0x6c, 0x9c, 0xd0, 0xd8, 0x9d
            ]
        );

        let key = b"ice-password-secret-1234";
        let mut attr = vec![0x00, 0x06, 0x00, 0x09];
        attr.extend_from_slice(b"loc1:rem1");
        attr.extend_from_slice(&[0, 0, 0]);
        let mi_len = (attr.len() + 24) as u16;
        let mut pkt = build_stun([0x00, 0x01], mi_len, &attr);
        let mac = hmac_sha1(key, &pkt);
        pkt.extend_from_slice(&[0x00, 0x08, 0x00, 0x14]);
        pkt.extend_from_slice(&mac);

        assert!(verify_stun_message_integrity(&pkt, key));
        assert!(!verify_stun_message_integrity(&pkt, b"wrong-key"));

        // Appending a FINGERPRINT (0x8028, len 4) after MESSAGE-INTEGRITY stays valid.
        let mut with_fp = pkt.clone();
        let fp_len = (attr.len() + 24 + 8) as u16;
        with_fp[2..4].copy_from_slice(&fp_len.to_be_bytes());
        with_fp.extend_from_slice(&[0x80, 0x28, 0x00, 0x04, 1, 2, 3, 4]);
        assert!(verify_stun_message_integrity(&with_fp, key));

        // Appending a non-FINGERPRINT attribute after MESSAGE-INTEGRITY must fail.
        let mut with_extra = pkt.clone();
        with_extra[2..4].copy_from_slice(&fp_len.to_be_bytes());
        with_extra.extend_from_slice(&[0x00, 0x24, 0x00, 0x04, 1, 2, 3, 4]);
        assert!(!verify_stun_message_integrity(&with_extra, key));
    }
}
