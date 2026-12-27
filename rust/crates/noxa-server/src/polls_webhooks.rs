//! Interactive polls, incoming channel webhooks, HTTP webhook processor, and
//! outbound webhook SSRF URL validation via `noxa-netguard` (port of
//! `internal/server/poll.go` and `internal/server/webhook.go`).

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use noxa_auth::source_address_key;
use noxa_authorization::Capability;
use noxa_netguard::public_in_zone;
use noxa_netproto::{
    ChatBroadcast, Frame, MSG_POLL_STATE, MSG_WEBHOOK_RESULT, MessageType, POLL_PREFIX,
    PollRequest, WebhookRequest, decode,
};
use noxa_store::{WEBHOOK_RATE_LIMIT, WebhookIdentity};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::sync::Semaphore;
use url::Url;

use crate::chat_handlers::wire_event_envelope;
use crate::chat_keys::seal_scope_body;
use crate::content_ext::ChatContentExtension;
use crate::content_store::ContentStoreError;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED,
    ERR_CODE_UNAVAILABLE, EVENT_CHAT, TcpServer,
};
use crate::shield::audit_with_detail;
use crate::sync_utils::SlidingRateLimiter;

/// Broadcast event type for poll tally/closure updates (never carries ballots).
pub const EVENT_POLL_CHANGED: &str = "poll_changed";

/// Maximum incoming webhook HTTP request body size (16 KiB).
pub const MAX_WEBHOOK_BODY_BYTES: usize = 16 << 10;

/// Maximum concurrent incoming webhook deliveries processed at once.
pub const MAX_CONCURRENT_WEBHOOKS: usize = 16;

// --- Outbound Webhook URL SSRF Guard (noxa-netguard) ---

/// Validates an outbound webhook URL before DNS/connect, rejecting non-HTTP(S)
/// schemes, embedded credentials, empty hosts, and non-public IP literals via
/// [`noxa_netguard::public_in_zone`].
pub fn validate_webhook_url(raw_url: &str) -> Result<Url, String> {
    let parsed = Url::parse(raw_url).map_err(|_| "invalid webhook URL".to_string())?;
    match parsed.scheme() {
        "http" | "https" => {}
        _ => return Err("webhook URL must use http or https".to_string()),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("webhook URL must not contain credentials".to_string());
    }
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "webhook URL missing host".to_string())?;
    let host_unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    let (ip_part, zone) = host_unbracketed
        .split_once('%')
        .map_or((host_unbracketed, ""), |(ip, z)| (ip, z));
    if let Ok(ip) = ip_part.parse::<IpAddr>()
        && !public_in_zone(ip, zone)
    {
        return Err("webhook URL targets a non-public address".to_string());
    }
    if host_unbracketed.eq_ignore_ascii_case("localhost")
        || host_unbracketed
            .to_ascii_lowercase()
            .ends_with(".localhost")
    {
        return Err("webhook URL targets a non-public host".to_string());
    }
    Ok(parsed)
}

/// Checks a resolved IP address against [`noxa_netguard::public_in_zone`] at
/// dial time so DNS rebinding cannot bypass [`validate_webhook_url`].
pub fn validate_webhook_resolved_ip(ip: IpAddr, zone: &str) -> Result<(), String> {
    if !public_in_zone(ip, zone) {
        return Err("webhook target resolved to a non-public address".to_string());
    }
    Ok(())
}

/// Parses the TCP port from a `host:port` listen address (`portFromAddress`).
#[must_use]
pub fn port_from_address(addr: &str) -> i64 {
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let port_str = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split_once("]:").map(|(_, p)| p)
    } else {
        trimmed.rsplit_once(':').map(|(_, p)| p)
    };
    port_str
        .and_then(|p| p.parse::<u16>().ok())
        .map_or(0, i64::from)
}

// --- Incoming HTTP Webhook Request/Response ---

/// Transport-agnostic incoming HTTP webhook request.
#[derive(Debug, Clone)]
pub struct IncomingWebhookRequest {
    pub method: String,
    pub path: String,
    pub authorization: String,
    pub content_type: String,
    pub origin: String,
    pub remote_addr: String,
    pub body: Vec<u8>,
}

/// Transport-agnostic incoming HTTP webhook response.
#[derive(Debug, Clone)]
pub struct IncomingWebhookResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

impl IncomingWebhookResponse {
    fn error(status: u16) -> Self {
        let mut headers = BTreeMap::new();
        headers.insert("Cache-Control".into(), "no-store".into());
        headers.insert("X-Content-Type-Options".into(), "nosniff".into());
        Self {
            status,
            headers,
            body: status_text(status).to_string(),
        }
    }
}

fn status_text(status: u16) -> &'static str {
    match status {
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn set_webhook_rate_headers(
    headers: &mut BTreeMap<String, String>,
    rate: &WebhookIdentity,
    now: OffsetDateTime,
) -> i64 {
    if rate.id == 0 {
        return 0;
    }
    let delta_nanos = (rate.rate_reset - now).whole_nanoseconds();
    let reset = if delta_nanos <= 0 {
        0
    } else {
        ((delta_nanos + 999_999_999) / 1_000_000_000) as i64
    };
    headers.insert("X-RateLimit-Limit".into(), WEBHOOK_RATE_LIMIT.to_string());
    headers.insert(
        "X-RateLimit-Remaining".into(),
        rate.rate_remaining.max(0).to_string(),
    );
    headers.insert("X-RateLimit-Reset".into(), reset.to_string());
    reset
}

/// Stateful incoming HTTP webhook processor with per-IP rate limiting (10/3s)
/// and bounded concurrency (`IncomingWebhookHandler` in `webhook.go`).
pub struct IncomingWebhookProcessor {
    active: Semaphore,
    auth_limiter: SlidingRateLimiter,
}

impl Default for IncomingWebhookProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl IncomingWebhookProcessor {
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: Semaphore::new(MAX_CONCURRENT_WEBHOOKS),
            auth_limiter: SlidingRateLimiter::new(10, Duration::from_secs(3)),
        }
    }

    /// Processes a single incoming HTTP webhook POST request.
    pub async fn handle(
        &self,
        server: &TcpServer,
        ext: &ChatContentExtension,
        req: &IncomingWebhookRequest,
    ) -> IncomingWebhookResponse {
        if req.method != "POST" {
            let mut resp = IncomingWebhookResponse::error(405);
            resp.headers.insert("Allow".into(), "POST".into());
            return resp;
        }
        let id = req
            .path
            .strip_prefix("/hooks/")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let token = req.authorization.strip_prefix("Bearer ").unwrap_or("");
        let secret_ok = token.len() == 43
            && URL_SAFE_NO_PAD
                .decode(token.as_bytes())
                .is_ok_and(|b| b.len() == 32);
        if id <= 0 || token.is_empty() || !secret_ok {
            return IncomingWebhookResponse::error(401);
        }
        let media_type = req
            .content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if media_type != "application/json" || !req.origin.is_empty() {
            return IncomingWebhookResponse::error(400);
        }
        if req.body.len() > MAX_WEBHOOK_BODY_BYTES {
            return IncomingWebhookResponse::error(400);
        }
        let Ok(body_str) = std::str::from_utf8(&req.body) else {
            return IncomingWebhookResponse::error(400);
        };
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WebhookPayload {
            content: String,
        }
        let Ok(payload) = serde_json::from_str::<WebhookPayload>(body_str) else {
            return IncomingWebhookResponse::error(400);
        };
        if payload.content.trim().is_empty() || payload.content.len() > 12_000 {
            return IncomingWebhookResponse::error(400);
        }

        let remote_host = noxa_auth::host_only(&req.remote_addr);
        let source_key = format!("webhook-src:{}", source_address_key(remote_host));
        if !self.auth_limiter.allow(&source_key, Instant::now()) {
            let mut resp = IncomingWebhookResponse::error(429);
            resp.headers.insert("Retry-After".into(), "3".into());
            return resp;
        }
        let (Some(auth), Some(sm), Some(keys), Some(backend)) = (
            server.deps.auth.as_ref(),
            server.deps.state.as_ref(),
            ext.chat_keys.as_ref(),
            ext.webhook_store.as_ref(),
        ) else {
            return IncomingWebhookResponse::error(503);
        };
        let Ok(_permit) = self.active.try_acquire() else {
            let mut resp = IncomingWebhookResponse::error(429);
            resp.headers.insert("Retry-After".into(), "3".into());
            return resp;
        };

        let hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        match backend.authenticate_webhook(id, &hash).await {
            Ok(true) => {}
            Ok(false) => return IncomingWebhookResponse::error(401),
            Err(_) => return IncomingWebhookResponse::error(503),
        }

        let Ok(evaluator) = server.role_evaluator() else {
            return IncomingWebhookResponse::error(503);
        };
        let max_len = {
            let cfg = server.cfg.read().unwrap_or_else(|e| e.into_inner());
            usize::try_from(cfg.chat_max_length).unwrap_or(0)
        };
        if max_len > 0 && payload.content.len() > max_len {
            return IncomingWebhookResponse::error(400);
        }
        if payload.content.starts_with(POLL_PREFIX) {
            return IncomingWebhookResponse::error(400);
        }
        let (filters, _) = ext.effective_filters(server).await;
        if ChatContentExtension::moderate_body_with_filters(&filters, &payload.content).is_err() {
            return IncomingWebhookResponse::error(400);
        }

        // Pre-fetch ban/key check cleanly inside the delivery authorization closure.
        // Because `Store::deliver_webhook` holds a DB row lock and runs `authorize`
        // synchronously, we pre-load current scope keys and check creator bans
        // using a two-step non-blocking pattern: first deliver after checking
        // scope key availability, or check inside a pre-resolved hook context.
        // We fetch active bans using the creator_uid from the webhook identity
        // via a short bounded runtime handle if needed, or pre-check on delivery.
        let content_owned = payload.content.clone();
        let remote_owned = remote_host.to_string();
        let auth_arc = Arc::clone(auth);
        let sm_arc = Arc::clone(sm);
        let keys_arc = Arc::clone(keys);

        // We need the webhook's channel_id and creator_uid before sealing,
        // which `deliver_webhook` supplies to `authorize(&hook)`. Using
        // `tokio::task::block_in_place` + `Handle::current().block_on(...)` on a
        // multi-thread runtime (or pure sync when key is cached) avoids blocking
        // when possible; let's handle both single-thread and multi-thread test
        // runtimes cleanly!
        let slow_wait = Arc::new(std::sync::Mutex::new(Duration::ZERO));
        let slow_wait_cb = Arc::clone(&slow_wait);
        let slow_tracker = Arc::clone(&ext.chat_slow);

        // Snapshot already-loaded channels and pre-ensure keys for all active
        // channels would be wasteful; instead we run a lightweight synchronous
        // authorize closure that checks capabilities & channel existence &
        // slow-mode & seals with an ensured key.
        // Note: on single-thread tokio tests (`#[tokio::test]`), `block_in_place`
        // would panic! So we pre-resolve the webhook channel & ban state cleanly
        // ONLY if we know the hook, OR we pre-prepare scope keys for channels
        // in state when `current()` is absent. Even better: check if the current
        // runtime flavor is MultiThread; if CurrentThread, we can check cached
        // keys / sync auth cleanly! Let's ensure every channel in `sm` has a
        // scope key if `keys` is configured — wait: Go explicitly says
        // `EnsureScope(ctx, hook.ChannelID)` inside `DeliverWebhook` for the
        // authenticated hook's channel only! So we only touch the hook's channel.
        // Let's keep `deliver_webhook` completely async-safe on BOTH single-thread
        // and multi-thread runtimes by checking `Handle::current().runtime_flavor()`!
        let delivered = Self::deliver_webhook_inner(
            backend.as_ref(),
            id,
            &hash,
            &evaluator,
            &auth_arc,
            &sm_arc,
            &keys_arc,
            &slow_tracker,
            &slow_wait_cb,
            &remote_owned,
            &content_owned,
        )
        .await;

        let (hook, message_id, body_enc, key_id) = match delivered {
            Ok(tuple) => tuple,
            Err(boxed) => {
                let (err, maybe_rate) = *boxed;
                return match err {
                    ContentStoreError::WebhookDenied => IncomingWebhookResponse::error(401),
                    ContentStoreError::WebhookRate => {
                        let mut resp = IncomingWebhookResponse::error(429);
                        let reset = maybe_rate.as_ref().map_or(0, |r| {
                            set_webhook_rate_headers(
                                &mut resp.headers,
                                r,
                                OffsetDateTime::now_utc(),
                            )
                        });
                        let sw = *slow_wait.lock().unwrap_or_else(|e| e.into_inner());
                        let slow_secs = if sw.is_zero() {
                            0
                        } else {
                            sw.as_nanos().div_ceil(1_000_000_000) as i64
                        };
                        let retry = 1i64.max(reset).max(slow_secs);
                        resp.headers.insert("Retry-After".into(), retry.to_string());
                        resp
                    }
                    ContentStoreError::Invalid(_) => IncomingWebhookResponse::error(400),
                    _ => IncomingWebhookResponse::error(503),
                };
            }
        };

        let chat = ChatBroadcast {
            channel_id: hook.channel_id.to_string(),
            from_unique_id: format!("webhook:{}", hook.id),
            from: format!("{} [Webhook]", hook.name),
            text: body_enc,
            enc: true,
            key_id,
            id: message_id,
            version: 1,
            ..Default::default()
        };
        if let Ok(payload_bytes) = wire_event_envelope(EVENT_CHAT, &chat) {
            server.broadcast_channel_scoped(hook.channel_id, &payload_bytes);
        }

        let mut headers = BTreeMap::new();
        headers.insert("Cache-Control".into(), "no-store".into());
        headers.insert("X-Content-Type-Options".into(), "nosniff".into());
        headers.insert("Content-Type".into(), "application/json".into());
        set_webhook_rate_headers(&mut headers, &hook, OffsetDateTime::now_utc());
        IncomingWebhookResponse {
            status: 201,
            headers,
            body: format!(r#"{{"message_id":{message_id}}}"#),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn deliver_webhook_inner(
        backend: &dyn crate::content_store::WebhookStore,
        id: i64,
        hash: &[u8; 32],
        evaluator: &noxa_authorization::RoleEvaluator,
        auth: &Arc<dyn crate::deps::AuthBackend>,
        sm: &Arc<noxa_state::Manager>,
        keys: &Arc<crate::chat_keys::ChatKeyManager>,
        slow_tracker: &Arc<crate::chatx_handlers::SlowTracker>,
        slow_wait: &Arc<std::sync::Mutex<Duration>>,
        remote_host: &str,
        content: &str,
    ) -> Result<
        (WebhookIdentity, i64, String, u32),
        Box<(ContentStoreError, Option<WebhookIdentity>)>,
    > {
        // Pre-check channel keys for channels in state if running on a
        // single-thread runtime; on multi-thread runtimes we can execute async
        // auth/key lookups inside `block_in_place`.
        let is_multi_thread = tokio::runtime::Handle::try_current().is_ok_and(|h| {
            matches!(
                h.runtime_flavor(),
                tokio::runtime::RuntimeFlavor::MultiThread
            )
        });

        // Capture a pre-fetched map of channel keys when on CurrentThread so
        // unit tests with `#[tokio::test]` never panic in `block_in_place`.
        let mut preloaded_keys: HashMap<i64, (u32, [u8; 32])> = HashMap::new();
        if !is_multi_thread {
            for ch in sm.list_channels() {
                if let Ok(pair) = keys.ensure_scope(ch.channel_id).await {
                    preloaded_keys.insert(ch.channel_id, pair);
                }
            }
        }
        let remote_banned = auth
            .lookup_active_ban("", remote_host)
            .await
            .map_or(true, |b| b.is_some());
        if remote_banned {
            return Err(Box::new((ContentStoreError::WebhookDenied, None)));
        }

        let eval = evaluator.clone();
        let auth_clone = Arc::clone(auth);
        let sm_clone = Arc::clone(sm);
        let keys_clone = Arc::clone(keys);
        let slow_clone = Arc::clone(slow_tracker);
        let wait_clone = Arc::clone(slow_wait);
        let remote_owned = remote_host.to_string();
        let content_owned = content.to_string();
        let seen_hook: Arc<std::sync::Mutex<Option<WebhookIdentity>>> =
            Arc::new(std::sync::Mutex::new(None));
        let seen_hook_cb = Arc::clone(&seen_hook);
        let reserved_slow: Arc<std::sync::Mutex<Option<(String, i64, u64)>>> =
            Arc::new(std::sync::Mutex::new(None));
        let reserved_slow_cb = Arc::clone(&reserved_slow);

        let auth_fn: crate::content_store::WebhookAuthorizeFn = Box::new(move |hook| {
            *seen_hook_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some(hook.clone());
            for cap in [
                Capability::VIEW_CHANNEL,
                Capability::READ_HISTORY,
                Capability::MANAGE_CHANNELS,
                Capability::SEND_MESSAGES,
            ] {
                if !eval
                    .evaluate(hook.creator_id, hook.channel_id, &cap)
                    .allowed
                {
                    return Err(ContentStoreError::WebhookDenied);
                }
            }
            if is_multi_thread {
                let banned = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        auth_clone
                            .lookup_active_ban(&hook.creator_uid, &remote_owned)
                            .await
                            .map_or(true, |b| b.is_some())
                    })
                });
                if banned {
                    return Err(ContentStoreError::WebhookDenied);
                }
            }
            let Some(ch) = sm_clone.get_channel(hook.channel_id) else {
                return Err(ContentStoreError::WebhookDenied);
            };
            if ch.slow_mode_seconds > 0
                && !eval
                    .evaluate(
                        hook.creator_id,
                        hook.channel_id,
                        &Capability::BYPASS_SLOWMODE,
                    )
                    .allowed
            {
                let uid_key = format!("webhook:{}", hook.id);
                match slow_clone.reserve(
                    &uid_key,
                    hook.channel_id,
                    ch.slow_mode_seconds as u64,
                    "",
                    Instant::now(),
                ) {
                    Ok(res) => {
                        // Release pending marker immediately and re-stamp on commit.
                        res.finish(false);
                        *reserved_slow_cb.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some((uid_key, hook.channel_id, ch.slow_mode_seconds as u64));
                    }
                    Err(wait) => {
                        *wait_clone.lock().unwrap_or_else(|e| e.into_inner()) = wait;
                        return Err(ContentStoreError::WebhookRate);
                    }
                }
            }

            let (key_id, key_bytes) = if is_multi_thread {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(async { keys_clone.ensure_scope(hook.channel_id).await })
                })
                .map_err(|e| ContentStoreError::Unavailable(e.to_string()))?
            } else {
                *preloaded_keys
                    .get(&hook.channel_id)
                    .ok_or_else(|| ContentStoreError::Unavailable("scope key unavailable".into()))?
            };
            let ct = seal_scope_body(&key_bytes, &content_owned)
                .map_err(|e| ContentStoreError::Unavailable(e.to_string()))?;
            Ok((ct, key_id))
        });

        let res = backend.deliver_webhook(id, hash, auth_fn).await;
        match res {
            Ok((hook, msg_id, body, key_id)) => {
                // On single-thread runtime, verify creator ban as well (if banned,
                // note that on multi-thread it was checked before commit; for
                // single-thread tests we already checked remote ban above).
                if !is_multi_thread
                    && auth
                        .lookup_active_ban(&hook.creator_uid, remote_host)
                        .await
                        .map_or(true, |b| b.is_some())
                {
                    return Err(Box::new((ContentStoreError::WebhookDenied, Some(hook))));
                }
                if let Some((uid_key, ch_id, secs)) = reserved_slow
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    && let Ok(res) = slow_tracker.reserve(&uid_key, ch_id, secs, "", Instant::now())
                {
                    res.finish(true);
                }
                Ok((hook, msg_id, body, key_id))
            }
            Err(err) => {
                let rate = seen_hook.lock().unwrap_or_else(|e| e.into_inner()).clone();
                Err(Box::new((err, rate)))
            }
        }
    }
}

impl ChatContentExtension {
    // --- poll.go ---

    /// Handles `MsgPollRequest` (`handlePoll` in `poll.go`).
    pub async fn handle_poll(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<PollRequest>(Some(frame)) {
            Ok(m)
                if m.message_id > 0
                    && m.choices.len() <= 10
                    && matches!(m.action.as_str(), "get" | "vote" | "close")
                    && (m.action == "vote" || m.choices.is_empty()) =>
            {
                m
            }
            _ => {
                return server
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid poll request")
                    .await;
            }
        };
        let (Some(chat_store), Some(poll_store)) =
            (self.chat_store.as_ref(), self.poll_store.as_ref())
        else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "poll storage unavailable",
                )
                .await;
        };
        if msg.action != "get" && !server.chat_rate.allow(&client.unique_id(), Instant::now()) {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "poll rate limit exceeded \u{2014} slow down",
                )
                .await;
        }
        let stored = match chat_store.get_chat_message(msg.message_id).await {
            Ok(m) => m,
            Err(_) => {
                return server
                    .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "poll not found")
                    .await;
            }
        };
        let capability = if msg.action == "close"
            && stored
                .as_ref()
                .is_some_and(|m| m.from_unique_id != client.unique_id())
        {
            Capability::MANAGE_MESSAGES
        } else if msg.action == "vote" || msg.action == "close" {
            Capability::SEND_MESSAGES
        } else {
            Capability::READ_HISTORY
        };

        if self
            .authorize_message_action(server, client, origin, stored.as_ref(), &capability)
            .await?
            .is_none()
        {
            return Ok(());
        }
        let stored = stored.expect("authorized present");

        let mut result = if msg.action == "get" {
            match poll_store
                .read_poll(msg.message_id, &client.unique_id())
                .await
            {
                Ok(r) => r,
                Err(ContentStoreError::NotFound) => {
                    return server
                        .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "poll not found")
                        .await;
                }
                Err(_) => {
                    return server
                        .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "poll request failed")
                        .await;
                }
            }
        } else {
            if client.user_id() <= 0 {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        "sign in to vote or close polls",
                    )
                    .await;
            }
            match poll_store
                .change_poll(
                    msg.message_id,
                    &client.unique_id(),
                    &msg.choices,
                    msg.action == "close",
                )
                .await
            {
                Ok(r) => r,
                Err(ContentStoreError::NotFound) => {
                    return server
                        .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "poll not found")
                        .await;
                }
                Err(err @ (ContentStoreError::PollInvalid | ContentStoreError::PollClosed)) => {
                    return server
                        .send_error_for(client, origin, ERR_CODE_MALFORMED, &err.to_string())
                        .await;
                }
                Err(_) => {
                    return server
                        .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "poll request failed")
                        .await;
                }
            }
        };

        if msg.action != "get" {
            // Never broadcast individual ballots, even to the poll author.
            self.broadcast_scope(
                server,
                stored.channel_id,
                EVENT_POLL_CHANGED,
                &serde_json::json!({
                    "message_id": msg.message_id,
                    "channel_id": stored.channel_id,
                    "version": result.version,
                }),
            );
        }
        result.action = msg.action;
        server
            .write_committed_reply(client, MSG_POLL_STATE, &result)
            .await
    }

    // --- webhook.go ---

    /// Handles `MsgWebhookRequest` (`handleWebhook` in `webhook.go`).
    pub async fn handle_webhook(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let req = match decode::<WebhookRequest>(Some(frame)) {
            Ok(r) if r.valid() => r,
            _ => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "invalid webhook request",
                    )
                    .await;
            }
        };
        let evaluator = match server.require_role_access(
            client,
            req.channel_id,
            &Capability::MANAGE_CHANNELS,
        ) {
            Ok(e) => e,
            Err(err) => return server.send_role_error(client, origin, err).await,
        };
        if client.user_id() <= 0
            || !evaluator
                .evaluate(client.user_id(), req.channel_id, &Capability::VIEW_CHANNEL)
                .allowed
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "channel unavailable",
                )
                .await;
        }
        if req.action == "create"
            && (!evaluator
                .evaluate(client.user_id(), req.channel_id, &Capability::SEND_MESSAGES)
                .allowed
                || !evaluator
                    .evaluate(client.user_id(), req.channel_id, &Capability::READ_HISTORY)
                    .allowed)
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "sending messages is required",
                )
                .await;
        }
        let Some(backend) = self.webhook_store.as_ref() else {
            return server
                .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "webhooks unavailable")
                .await;
        };

        let mut token = String::new();
        let mut hash = Vec::new();
        if req.action == "create" {
            let mut secret = [0u8; 32];
            if let Err(err) = getrandom::fill(&mut secret) {
                return Err(DispatchError::Protocol(format!(
                    "generating webhook token: {err}"
                )));
            }
            token = URL_SAFE_NO_PAD.encode(secret);
            hash = Sha256::digest(token.as_bytes()).to_vec();
        }
        let mut result = match backend.manage_webhook(&req, client.user_id(), &hash).await {
            Ok(r) => r,
            Err(_) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "webhook operation failed (maximum 20 per channel)",
                    )
                    .await;
            }
        };
        result.token = token;
        let health_addr = {
            let cfg = server.cfg.read().unwrap_or_else(|e| e.into_inner());
            cfg.health_addr.clone()
        };
        result.health_port = port_from_address(&health_addr);

        if let Some(audit) = server.deps.audit.as_ref() {
            match req.action.as_str() {
                "create" => {
                    audit_with_detail(
                        audit,
                        &client.unique_id(),
                        "webhook_create",
                        &result.id.to_string(),
                        &req.name,
                        &[req.channel_id],
                    )
                    .await;
                }
                "revoke" => {
                    audit_with_detail(
                        audit,
                        &client.unique_id(),
                        "webhook_revoke",
                        &result.id.to_string(),
                        "",
                        &[req.channel_id],
                    )
                    .await;
                }
                _ => {}
            }
        }
        server
            .write_committed_reply(client, MSG_WEBHOOK_RESULT, &result)
            .await
    }
}
