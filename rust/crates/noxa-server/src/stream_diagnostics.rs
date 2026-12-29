//! Stream diagnostics, operator diagnostics enrichment, route diagnostics, and
//! upstream timing diagnostics handlers (port of `stream_diagnostics.go`,
//! `stream_operator_diagnostics.go`, `stream_operator_route.go`, and
//! `stream_operator_timing.go`).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_netproto::{
    MAX_VIDEO_OPERATOR_PUBLICATIONS, MAX_VIDEO_OPERATOR_VIEWERS, VideoOperatorDiagnostics,
    VideoOperatorPublication, VideoOperatorViewer, VideoSenderDiagnostics, VideoSenderReport,
    VideoStreamControl, VideoStreamDiagnostics,
};
use noxa_webrtc::{
    SLOT_CAM, SLOT_SCREEN, StreamRouteDiagnostics, StreamRouteRequest, StreamTimingDiagnostics,
    StreamTimingRequest,
};
use serde::Serialize;
use tokio::sync::watch;

use crate::hub::{Client, TcpServer};
use crate::voice_handlers::MediaVoiceBackend;

/// Maximum JSON size returned by the local operator streams endpoint (2 MiB).
pub const MAX_STREAM_OPERATOR_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Maximum per-publication JSON size logged by [`log_stream_status`] (64 KiB).
pub const MAX_STREAM_STATUS_LOG_BYTES: usize = 64 * 1024;

/// Maximum query string length for `/debug/streams` and `/debug/stream-route`.
pub const MAX_STREAM_OPERATOR_QUERY_BYTES: usize = 512;

/// Maximum query string length for `/debug/stream-timing`.
pub const MAX_STREAM_TIMING_QUERY_BYTES: usize = 768;

/// HTTP-like response returned by local diagnostic handlers (decoupled from
/// any specific HTTP server crate so callers can mount it on any loopback mux).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticHttpResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub cache_control: &'static str,
    pub allow: Option<&'static str>,
    pub body: Vec<u8>,
}

impl DiagnosticHttpResponse {
    pub(crate) fn error(status: u16, msg: &str) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8",
            cache_control: "no-store",
            allow: None,
            body: msg.as_bytes().to_vec(),
        }
    }

    pub(crate) fn method_not_allowed(allow: &'static str) -> Self {
        Self {
            status: 405,
            content_type: "text/plain; charset=utf-8",
            cache_control: "no-store",
            allow: Some(allow),
            body: Vec::new(),
        }
    }

    pub(crate) fn json_bytes(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type: "application/json",
            cache_control: "no-store",
            allow: None,
            body,
        }
    }
}

fn system_time_millis(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as i64
}

// --- Per-viewer stream diagnostics (stream_diagnostics.go) ---

/// Queries per-viewer stream diagnostics and attaches the publisher's latest
/// validated `VideoSenderReport` (`streamDiagnostics` in `stream_diagnostics.go`).
pub fn stream_diagnostics(
    server: &TcpServer,
    voice: &dyn MediaVoiceBackend,
    client: &Client,
    channel_id: i64,
    request: &VideoStreamControl,
) -> Result<VideoStreamDiagnostics, String> {
    if !voice.supports_stream_diagnostics() {
        return Err("stream diagnostics unavailable".to_string());
    }
    let Some(state) = server.deps.state.as_ref() else {
        return Err("stream unavailable".to_string());
    };
    let Some(publisher) = server.client_by_id(&request.publisher_id) else {
        return Err("stream unavailable".to_string());
    };
    let Some(member) = state.get_client(&request.publisher_id) else {
        return Err("stream unavailable".to_string());
    };
    if !publisher.is_authed() || member.channel_id != channel_id {
        return Err("stream unavailable".to_string());
    }
    let mut result = voice.stream_diagnostics(
        &client.id(),
        &request.publisher_id,
        &request.slot,
        request.generation,
        request.session,
    )?;
    if result.publisher_id != request.publisher_id
        || result.slot != request.slot
        || result.generation != request.generation
        || result.session != request.session
    {
        return Err("stream diagnostics scope changed".to_string());
    }
    let sample = publisher.overview_sample();
    if let (Some(report), Some(received_at)) = (sample.voice_telemetry, sample.voice_telemetry_at)
        && report.channel_id == channel_id
        && sample.voice_telemetry_epoch == member.channel_epoch
    {
        attach_video_sender_report(
            &mut result,
            &report.video_senders,
            received_at,
            SystemTime::now(),
        );
    }
    Ok(result)
}

/// Attaches matching sender-side telemetry rows (age `<= 15000ms`, matching
/// `generation`, `slot`, `ssrc`, `rid`, and `received_at >= layer.started_at`)
/// (`attachVideoSenderReport` in `stream_diagnostics.go`).
pub fn attach_video_sender_report(
    result: &mut VideoStreamDiagnostics,
    rows: &[VideoSenderDiagnostics],
    received: SystemTime,
    now: SystemTime,
) {
    let age = now
        .duration_since(received)
        .unwrap_or(Duration::ZERO)
        .as_millis() as i64;
    if age > 15_000 {
        return;
    }
    let received_ms = system_time_millis(received);
    let mut matched = Vec::new();
    for row in rows {
        if row.generation != result.generation || row.slot != result.slot {
            continue;
        }
        if result.layers.iter().any(|layer| {
            row.ssrc == layer.ssrc && row.rid == layer.rid && received_ms >= layer.started_at
        }) {
            matched.push(row.clone());
        }
    }
    if !matched.is_empty() {
        result.sender_report = Some(VideoSenderReport {
            received_at: received_ms,
            age_ms: age,
            stale: false,
            rows: matched,
        });
    }
}

// --- Query string parser (strict URL query without extra crates) ---

fn parse_query_strict(raw: &str) -> Option<HashMap<String, Vec<String>>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    if raw.is_empty() {
        return Some(out);
    }
    for part in raw.split('&') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.split_once('=') {
            Some((k, v)) => (k, v),
            None => (part, ""),
        };
        let key = percent_decode_query(k)?;
        let val = percent_decode_query(v)?;
        out.entry(key).or_default().push(val);
    }
    Some(out)
}

fn percent_decode_query(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = hex_val(bytes[i + 1])?;
                let lo = hex_val(bytes[i + 2])?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// --- Operator stream diagnostics (stream_operator_diagnostics.go) ---

/// Validates and parses the `/debug/streams` filter query
/// (`streamOperatorFilter` in `stream_operator_diagnostics.go`).
#[must_use]
pub fn stream_operator_filter(raw: &str) -> Option<(String, String)> {
    if raw.len() > MAX_STREAM_OPERATOR_QUERY_BYTES {
        return None;
    }
    let query = parse_query_strict(raw)?;
    for (key, values) in &query {
        if (key != "publisher_id" && key != "nickname") || values.len() != 1 {
            return None;
        }
    }
    let id = query
        .get("publisher_id")
        .and_then(|v| v.first())
        .cloned()
        .unwrap_or_default();
    let nickname = query
        .get("nickname")
        .and_then(|v| v.first())
        .cloned()
        .unwrap_or_default();
    if id.len() > 80 || nickname.len() > 128 || (!id.is_empty() && !nickname.is_empty()) {
        return None;
    }
    let bad_chars = |s: &str| s.chars().any(|c| matches!(c, '\0' | '\r' | '\n' | '\t'));
    if bad_chars(&id) || bad_chars(&nickname) {
        return None;
    }
    Some((id, nickname))
}

fn stream_operator_member(
    server: &TcpServer,
    id: &str,
    channel_id: i64,
) -> Option<(Arc<Client>, noxa_state::Client)> {
    let client = server.client_by_id(id)?;
    if !client.is_authed() {
        return None;
    }
    let member = server.deps.state.as_ref()?.get_client(id)?;
    if member.channel_id != channel_id {
        return None;
    }
    Some((client, member))
}

/// Enriches and bounds a [`VideoOperatorDiagnostics`] snapshot with live
/// publisher/viewer metadata and sender telemetry (`enrichStreamOperatorSnapshot`).
#[must_use]
pub fn enrich_stream_operator_snapshot(
    server: &TcpServer,
    snapshot: &VideoOperatorDiagnostics,
    id_filter: &str,
    nickname_filter: &str,
    now: SystemTime,
) -> VideoOperatorDiagnostics {
    let mut result = VideoOperatorDiagnostics {
        sampled_at: snapshot.sampled_at,
        truncated: snapshot.truncated,
        publications: Vec::new(),
    };
    let mut pubs = snapshot.publications.as_slice();
    if pubs.len() > MAX_VIDEO_OPERATOR_PUBLICATIONS {
        pubs = &pubs[..MAX_VIDEO_OPERATOR_PUBLICATIONS];
        result.truncated = true;
    }
    for publication in pubs {
        let Some((publisher, member)) =
            stream_operator_member(server, &publication.publisher_id, publication.channel_id)
        else {
            continue;
        };
        if (!id_filter.is_empty() && publication.publisher_id != id_filter)
            || (!nickname_filter.is_empty() && !unicode_case_eq(&member.nickname, nickname_filter))
        {
            continue;
        }
        let mut enriched: VideoOperatorPublication = publication.clone();
        enriched.publisher_nickname = member.nickname.clone();
        enriched.publisher_version = publisher.client_version();
        enriched.sender_report = None;
        if enriched.layers.len() > 4 {
            enriched.layers.truncate(4);
        }
        let sample = publisher.overview_sample();
        if let (Some(report), Some(received_at)) =
            (sample.voice_telemetry, sample.voice_telemetry_at)
            && report.channel_id == enriched.channel_id
            && sample.voice_telemetry_epoch == member.channel_epoch
        {
            let mut scoped = VideoStreamDiagnostics {
                publisher_id: enriched.publisher_id.clone(),
                slot: enriched.slot.clone(),
                generation: enriched.generation,
                layers: enriched.layers.clone(),
                ..Default::default()
            };
            attach_video_sender_report(&mut scoped, &report.video_senders, received_at, now);
            enriched.sender_report = scoped.sender_report;
        }
        let mut viewers = enriched.viewers.as_slice();
        if viewers.len() > MAX_VIDEO_OPERATOR_VIEWERS {
            viewers = &viewers[..MAX_VIDEO_OPERATOR_VIEWERS];
            enriched.viewers_truncated = true;
        }
        let mut out_viewers: Vec<VideoOperatorViewer> = Vec::with_capacity(viewers.len());
        for viewer in viewers {
            let Some((vclient, vmember)) =
                stream_operator_member(server, &viewer.client_id, enriched.channel_id)
            else {
                continue;
            };
            let mut v = viewer.clone();
            v.nickname = vmember.nickname;
            v.client_version = vclient.client_version();
            out_viewers.push(v);
        }
        enriched.viewers = out_viewers;
        result.publications.push(enriched);
    }
    result
}

/// Evaluates an HTTP GET request for `/debug/streams`
/// (`StreamOperatorDiagnosticsHandler` in `stream_operator_diagnostics.go`).
#[must_use]
pub fn handle_stream_operator_diagnostics_http(
    server: &TcpServer,
    voice: Option<&dyn MediaVoiceBackend>,
    remote_ip: IpAddr,
    method: &str,
    raw_query: &str,
    headers: &HashMap<String, String>,
) -> DiagnosticHttpResponse {
    if !is_direct_loopback(remote_ip, headers) {
        return DiagnosticHttpResponse::error(403, "local operator only");
    }
    if method != "GET" {
        return DiagnosticHttpResponse::method_not_allowed("GET");
    }
    let Some((id, nickname)) = stream_operator_filter(raw_query) else {
        return DiagnosticHttpResponse::error(400, "invalid diagnostic filter");
    };
    if server.deps.state.is_none() {
        return DiagnosticHttpResponse::error(503, "stream diagnostics unavailable");
    }
    let Some(snapshot) = voice.and_then(|v| v.video_operator_diagnostics()) else {
        return DiagnosticHttpResponse::error(503, "stream diagnostics unavailable");
    };
    let result =
        enrich_stream_operator_snapshot(server, &snapshot, &id, &nickname, SystemTime::now());
    let mut encoded = Vec::new();
    if noxa_netproto::WireEncode::wire_encode(&result, &mut encoded).is_err()
        || encoded.len() > MAX_STREAM_OPERATOR_RESPONSE_BYTES
    {
        return DiagnosticHttpResponse::error(503, "stream diagnostics unavailable");
    }
    DiagnosticHttpResponse::json_bytes(encoded)
}

/// Periodically logs one structured info line per active publication until
/// `stop_rx` fires (`LogStreamStatus` in `stream_operator_diagnostics.go`).
pub async fn log_stream_status(
    server: Arc<TcpServer>,
    voice: Arc<dyn MediaVoiceBackend>,
    interval: Duration,
    mut stop_rx: watch::Receiver<bool>,
) {
    if interval.is_zero() || server.deps.state.is_none() {
        return;
    }
    let mut ticker = tokio::time::interval(interval);
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = stop_rx.wait_for(|&s| s) => return,
            _ = ticker.tick() => {
                let Some(snapshot) = voice.video_operator_diagnostics() else {
                    continue;
                };
                if snapshot.publications.is_empty() {
                    continue;
                }
                let enriched = enrich_stream_operator_snapshot(&server, &snapshot, "", "", SystemTime::now());
                for pub_item in enriched.publications {
                    let mut bytes = Vec::new();
                    if noxa_netproto::WireEncode::wire_encode(&pub_item, &mut bytes).is_ok()
                        && bytes.len() <= MAX_STREAM_STATUS_LOG_BYTES
                    {
                        let json = String::from_utf8_lossy(&bytes);
                        tracing::info!(
                            publisher = %pub_item.publisher_nickname,
                            slot = %pub_item.slot,
                            viewers = pub_item.viewers.len(),
                            publication = %json,
                            "stream status"
                        );
                    } else {
                        tracing::info!(
                            publisher = %pub_item.publisher_nickname,
                            slot = %pub_item.slot,
                            viewers = pub_item.viewers.len(),
                            publication_omitted = true,
                            "stream status"
                        );
                    }
                }
            }
        }
    }
}

// --- Stream Route Diagnostics (stream_operator_route.go) ---

/// Validates and parses the `/debug/stream-route` query string
/// (`streamRouteQuery` in `stream_operator_route.go`).
#[must_use]
pub fn stream_route_query(raw: &str) -> Option<StreamRouteRequest> {
    if raw.len() > MAX_STREAM_OPERATOR_QUERY_BYTES {
        return None;
    }
    let values = parse_query_strict(raw)?;
    stream_route_from_values(&values)
}

fn stream_route_from_values(values: &HashMap<String, Vec<String>>) -> Option<StreamRouteRequest> {
    for (key, items) in values {
        if items.len() != 1
            || !matches!(
                key.as_str(),
                "publisher_id" | "slot" | "generation" | "ssrc" | "route_token"
            )
        {
            return None;
        }
    }
    let publisher_id = values.get("publisher_id")?.first()?.clone();
    let slot = values.get("slot")?.first()?.clone();
    let gen_str = values.get("generation")?.first()?;
    let ssrc_str = values.get("ssrc")?.first()?;
    let route_token = values
        .get("route_token")
        .and_then(|v| v.first())
        .cloned()
        .unwrap_or_default();

    if publisher_id.is_empty()
        || publisher_id.len() > 80
        || publisher_id
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\r' | '\n' | '\0'))
        || (slot != SLOT_SCREEN && slot != SLOT_CAM)
    {
        return None;
    }
    let generation: u64 = gen_str.parse().ok()?;
    let ssrc: u32 = ssrc_str.parse().ok()?;
    if generation == 0
        || ssrc == 0
        || generation.to_string() != *gen_str
        || ssrc.to_string() != *ssrc_str
    {
        return None;
    }
    if values.contains_key("route_token") {
        let decoded = hex::decode(&route_token).ok()?;
        if decoded.len() != 32 || hex::encode(&decoded) != route_token {
            return None;
        }
    }
    Some(StreamRouteRequest {
        publisher_id,
        slot,
        generation,
        ssrc,
        route_token,
    })
}

/// Evaluates an HTTP GET request for `/debug/stream-route`
/// (`StreamRouteDiagnosticsHandler` in `stream_operator_route.go`).
#[must_use]
pub fn handle_stream_route_diagnostics_http(
    server: &TcpServer,
    voice: Option<&dyn MediaVoiceBackend>,
    remote_ip: IpAddr,
    method: &str,
    raw_query: &str,
    headers: &HashMap<String, String>,
) -> DiagnosticHttpResponse {
    if !is_direct_loopback(remote_ip, headers) {
        return DiagnosticHttpResponse::error(403, "local operator only");
    }
    if method != "GET" {
        return DiagnosticHttpResponse::method_not_allowed("GET");
    }
    let Some(request) = stream_route_query(raw_query) else {
        return DiagnosticHttpResponse::error(400, "invalid route scope");
    };
    let Some(state) = server.deps.state.as_ref() else {
        return DiagnosticHttpResponse::error(503, "route unavailable");
    };
    let Some(voice) = voice else {
        return DiagnosticHttpResponse::error(503, "route unavailable");
    };
    let Some(client) = server.client_by_id(&request.publisher_id) else {
        return DiagnosticHttpResponse::error(409, "route unavailable or changed");
    };
    let Some(member) = state.get_client(&request.publisher_id) else {
        return DiagnosticHttpResponse::error(409, "route unavailable or changed");
    };
    if !client.is_authed() || member.channel_id <= 0 {
        return DiagnosticHttpResponse::error(409, "route unavailable or changed");
    }
    let channel = member.channel_id;
    let epoch = member.channel_epoch;
    let Ok(result) = voice.stream_route_diagnostics(&request) else {
        return DiagnosticHttpResponse::error(409, "route unavailable or changed");
    };
    let same = server
        .client_by_id(&request.publisher_id)
        .is_some_and(|cur| Arc::ptr_eq(&cur, &client));
    let after = state.get_client(&request.publisher_id);
    let matches_scope = same
        && client.is_authed()
        && after.is_some_and(|a| a.channel_id == channel && a.channel_epoch == epoch)
        && result.channel_id == channel
        && result.publisher_id == request.publisher_id
        && result.slot == request.slot
        && result.generation == request.generation
        && result.ssrc == request.ssrc;
    if !matches_scope {
        return DiagnosticHttpResponse::error(409, "route unavailable or changed");
    }
    encode_json_ok(&result)
}

// --- Stream Timing Diagnostics (stream_operator_timing.go) ---

/// Validates and parses the `/debug/stream-timing` query string
/// (`streamTimingQuery` in `stream_operator_timing.go`).
#[must_use]
pub fn stream_timing_query(raw: &str) -> Option<StreamTimingRequest> {
    if raw.len() > MAX_STREAM_TIMING_QUERY_BYTES {
        return None;
    }
    let mut values = parse_query_strict(raw)?;
    let peer_vals = values.remove("peer_id")?;
    let stamp_vals = values.remove("ingress_started_at")?;
    if peer_vals.len() != 1 || stamp_vals.len() != 1 {
        return None;
    }
    let peer_id = peer_vals[0].clone();
    let stamp_str = &stamp_vals[0];
    if peer_id.is_empty()
        || peer_id.len() > 80
        || peer_id
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\r' | '\n' | '\0'))
    {
        return None;
    }
    let ingress_started_at: i64 = stamp_str.parse().ok()?;
    if ingress_started_at <= 0 || ingress_started_at.to_string() != *stamp_str {
        return None;
    }
    let route = stream_route_from_values(&values)?;
    if route.route_token.is_empty() {
        return None;
    }
    Some(StreamTimingRequest {
        route,
        peer_id,
        ingress_started_at,
    })
}

/// Checks whether a request originated directly from loopback with no proxy
/// forwarding headers (`health.DirectLoopback` in `stream_operator_timing.go`).
#[must_use]
pub fn is_direct_loopback(remote_ip: IpAddr, headers: &HashMap<String, String>) -> bool {
    if !remote_ip.to_canonical().is_loopback() {
        return false;
    }
    for key in headers.keys() {
        let lower = key.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "forwarded"
                | "x-forwarded-for"
                | "x-forwarded-host"
                | "x-forwarded-proto"
                | "x-real-ip"
        ) {
            return false;
        }
    }
    true
}

/// Evaluates an HTTP GET/POST/DELETE request for `/debug/stream-timing`
/// (`StreamTimingDiagnosticsHandler` in `stream_operator_timing.go`).
#[must_use]
pub fn handle_stream_timing_diagnostics_http(
    server: &TcpServer,
    voice: Option<&dyn MediaVoiceBackend>,
    remote_ip: IpAddr,
    method: &str,
    raw_query: &str,
    headers: &HashMap<String, String>,
    content_length: u64,
) -> DiagnosticHttpResponse {
    if !is_direct_loopback(remote_ip, headers) {
        return DiagnosticHttpResponse::error(403, "local operator only");
    }
    let action = match method {
        "GET" => "read",
        "POST" => "arm",
        "DELETE" => "stop",
        _ => return DiagnosticHttpResponse::method_not_allowed("GET, POST, DELETE"),
    };
    let header_get = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    };
    if !header_get("Origin").is_empty()
        || content_length != 0
        || (action != "read" && header_get("X-NoXa-Diagnostic") != "upstream-timing")
    {
        return DiagnosticHttpResponse::error(400, "explicit local operation required");
    }
    let Some(request) = stream_timing_query(raw_query) else {
        return DiagnosticHttpResponse::error(400, "invalid timing scope");
    };
    let Some(state) = server.deps.state.as_ref() else {
        return DiagnosticHttpResponse::error(503, "timing unavailable");
    };
    let Some(voice) = voice else {
        return DiagnosticHttpResponse::error(503, "timing unavailable");
    };

    let mut admitted: Option<(Arc<Client>, i64, u64)> = None;
    if action == "arm" {
        let Some(client) = server.client_by_id(&request.route.publisher_id) else {
            return DiagnosticHttpResponse::error(409, "timing scope changed");
        };
        let Some(member) = state.get_client(&request.route.publisher_id) else {
            return DiagnosticHttpResponse::error(409, "timing scope changed");
        };
        if !client.is_authed() || member.channel_id <= 0 {
            return DiagnosticHttpResponse::error(409, "timing scope changed");
        }
        admitted = Some((client, member.channel_id, member.channel_epoch));
    }

    let Ok(result) = voice.stream_timing_diagnostics(&request, action) else {
        return DiagnosticHttpResponse::error(409, "timing unavailable or changed");
    };

    if let Some((admitted_client, channel, epoch)) = admitted {
        let same = server
            .client_by_id(&request.route.publisher_id)
            .is_some_and(|cur| Arc::ptr_eq(&cur, &admitted_client));
        let after = state.get_client(&request.route.publisher_id);
        let unchanged = same
            && admitted_client.is_authed()
            && after.is_some_and(|a| a.channel_id == channel && a.channel_epoch == epoch);
        if !unchanged {
            let _ = voice.stream_timing_diagnostics(&request, "stop");
            return DiagnosticHttpResponse::error(409, "timing scope changed");
        }
    }

    encode_json_ok(&result)
}

fn encode_json_ok<T: Serialize>(value: &T) -> DiagnosticHttpResponse {
    match serde_json::to_vec(value) {
        Ok(bytes) => DiagnosticHttpResponse::json_bytes(bytes),
        Err(_) => DiagnosticHttpResponse::error(503, "diagnostics encoding failed"),
    }
}

/// Unicode case-insensitive string equality compatible with Go's
/// `strings.EqualFold` for diagnostic nickname filters.
pub(crate) fn unicode_case_eq(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    a.to_lowercase() == b.to_lowercase()
}

/// Helper alias re-exported for callers inspecting route/timing responses.
pub type StreamTimingResult = Result<StreamTimingDiagnostics, String>;
pub type StreamRouteResult = Result<StreamRouteDiagnostics, String>;
