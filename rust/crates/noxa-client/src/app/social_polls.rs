//! Presence status, pokes, public server info, channel polls, and webhooks
//! (port of `client/social.go`, `client/poll.go`, and `client/webhook.go`).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_netproto::{
    MSG_POKE, MSG_POKE_ACCEPTED, MSG_POLL_REQUEST, MSG_POLL_STATE, MSG_SERVER_INFO_QUERY,
    MSG_SERVER_INFO_RESPONSE, MSG_SET_STATUS, MSG_STATUS_SAVED, MSG_WEBHOOK_REQUEST,
    MSG_WEBHOOK_RESULT, Poke, PokeAccepted, PollDefinition, PollRequest, PollState,
    ServerInfoQuery, ServerInfoResponse, SetStatus, WebhookRequest, WebhookResult, decode,
    encode_poll,
};
use serde::Deserialize;

use crate::runtime::ConnManager;
use crate::settings::AUTO_AWAY_SENTINEL;

use super::App;

#[derive(Deserialize)]
struct ExplicitStatusSaved {
    #[serde(default)]
    client_id: String,
    status: Option<String>,
    message: Option<String>,
}

/// Validates a decoded [`PollState`] against the originating [`PollRequest`]
/// (`PollForTab` in `client/poll.go`).
pub fn validate_poll_state(msg: &PollRequest, result: &PollState) -> Result<(), String> {
    if result.message_id != msg.message_id
        || result.action != msg.action
        || result.version == 0
        || result.counts.len() < 2
        || result.counts.len() > 10
        || result.total_voters < 0
    {
        return Err("invalid poll response".to_owned());
    }
    for &count in &result.counts {
        if count < 0 || count > result.total_voters {
            return Err("invalid poll counts".to_owned());
        }
    }
    let mut choices = result.choices.clone();
    choices.sort_unstable();
    let count_len = result.counts.len() as i64;
    for (i, &choice) in choices.iter().enumerate() {
        if choice < 0 || choice >= count_len || (i > 0 && choices[i - 1] == choice) {
            return Err("invalid poll ballot".to_owned());
        }
    }
    if msg.action == "close" && !result.closed {
        return Err("poll closure not acknowledged".to_owned());
    }
    if msg.action == "vote" {
        let mut want = msg.choices.clone();
        want.sort_unstable();
        if want != choices {
            return Err("poll ballot not acknowledged".to_owned());
        }
    }
    Ok(())
}

/// Validates a decoded [`WebhookResult`] against the originating
/// [`WebhookRequest`] (`WebhookForTab` in `client/webhook.go`).
pub fn validate_webhook_result(
    request: &WebhookRequest,
    result: &WebhookResult,
) -> Result<(), String> {
    if result.action != request.action
        || result.channel_id != request.channel_id
        || result.hooks.len() > 20
        || (request.action != "create" && !result.token.is_empty())
    {
        return Err("invalid webhook response".to_owned());
    }
    Ok(())
}

/// Matches Go's `strings.ToLower` (Unicode simple 1-to-1 per-rune lowercase
/// mapping: `U+0130` `'İ'` maps to `'i'` rather than `"i\u{0307}"`, and `'Σ'`
/// always maps to `'σ'`).
fn go_simple_to_lower(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c == '\u{0130}' {
                'i'
            } else {
                c.to_lowercase().next().unwrap_or(c)
            }
        })
        .collect()
}

/// Sets presence status on `cm` (`setStatus` in `client/social.go`).
pub async fn set_status_on(cm: &ConnManager, status: &str, message: &str) -> Result<(), String> {
    let ack = cm.uses_role_authorization();
    let msg = SetStatus {
        status: status.to_owned(),
        message: message.to_owned(),
        ack_requested: ack,
        ..Default::default()
    };
    if !ack {
        return cm
            .write(MSG_SET_STATUS, &msg)
            .await
            .map_err(|e| e.to_string());
    }
    let client_id = cm.client_id_snapshot();
    if client_id.is_empty() {
        return Err("not authenticated".to_owned());
    }
    let mut normalized = go_simple_to_lower(status.trim());
    if normalized == "online" {
        normalized.clear();
    }
    let frame = cm
        .request(
            MSG_SET_STATUS,
            MSG_STATUS_SAVED,
            &msg,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    let saved: ExplicitStatusSaved =
        serde_json::from_slice(&frame.payload).map_err(|e| e.to_string())?;
    if saved.client_id != client_id
        || saved.status.as_deref() != Some(normalized.as_str())
        || saved.message.as_deref() != Some(message)
    {
        return Err("status acknowledgement does not match the request".to_owned());
    }
    Ok(())
}

/// Sends a poke on `cm`, awaiting `PokeAccepted` in role mode (`poke`).
pub async fn poke_on(cm: &ConnManager, client_id: &str, message: &str) -> Result<(), String> {
    let acknowledge = cm.uses_role_authorization();
    let msg = Poke {
        client_id: client_id.to_owned(),
        message: message.to_owned(),
        ack_requested: acknowledge,
    };
    if !acknowledge {
        return cm.write(MSG_POKE, &msg).await.map_err(|e| e.to_string());
    }
    let frame = cm
        .request(MSG_POKE, MSG_POKE_ACCEPTED, &msg, Duration::from_secs(5))
        .await
        .map_err(|e| e.to_string())?;
    let accepted = decode::<PokeAccepted>(Some(&frame)).map_err(|e| e.to_string())?;
    if client_id.is_empty() || accepted.client_id != client_id {
        return Err("poke acknowledgement does not match the target".to_owned());
    }
    Ok(())
}

/// Fetches public server info from `cm` (`serverInfo`).
pub async fn server_info_on(cm: &ConnManager) -> Result<ServerInfoResponse, String> {
    let frame = cm
        .request(
            MSG_SERVER_INFO_QUERY,
            MSG_SERVER_INFO_RESPONSE,
            &ServerInfoQuery,
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<ServerInfoResponse>(Some(&frame)).map_err(|e| e.to_string())
}

impl App {
    /// Sets presence status on the active tab (`SetStatus`).
    pub async fn set_status(&self, status: &str, message: &str) -> Result<(), String> {
        let cm = self.require_cm()?;
        self.set_status_with(&cm, status, message).await
    }

    /// Sets presence status on `tab_id` (`SetStatusForTab`).
    pub async fn set_status_for_tab(
        &self,
        tab_id: &str,
        status: &str,
        message: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        self.set_status_with(&cm, status, message).await
    }

    async fn set_status_with(
        &self,
        cm: &ConnManager,
        status: &str,
        message: &str,
    ) -> Result<(), String> {
        let resolved;
        let effective_msg = if status == "away" && message == AUTO_AWAY_SENTINEL {
            resolved = self.auto_away_message();
            resolved.as_str()
        } else {
            message
        };
        set_status_on(cm, status, effective_msg).await
    }

    /// Sends a poke on the active tab (`Poke`).
    pub async fn poke(&self, client_id: &str, message: &str) -> Result<(), String> {
        let cm = self.require_cm()?;
        poke_on(&cm, client_id, message).await
    }

    /// Sends a poke on `tab_id` (`PokeForTab`).
    pub async fn poke_for_tab(
        &self,
        tab_id: &str,
        client_id: &str,
        message: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        poke_on(&cm, client_id, message).await
    }

    /// Queries public server info on the active tab (`ServerInfo`).
    pub async fn server_info(&self) -> Result<ServerInfoResponse, String> {
        let cm = self.require_cm()?;
        server_info_on(&cm).await
    }

    /// Queries public server info on `tab_id` (`ServerInfoForTab`).
    pub async fn server_info_for_tab(&self, tab_id: &str) -> Result<ServerInfoResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        server_info_on(&cm).await
    }

    /// Creates a poll in a channel or global chat on `tab_id` (`CreatePollForTab`).
    pub async fn create_poll_for_tab(
        &self,
        tab_id: &str,
        scope: &str,
        target: &str,
        poll: &PollDefinition,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        if scope != "channel" && scope != "global" {
            return Err("polls require a channel or global chat".to_owned());
        }
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        poll.validate(now_unix).map_err(|e| e.to_string())?;
        let body = encode_poll(poll);
        self.send_chat_with(&cm, scope, target, &body, 0).await
    }

    /// Queries, votes on, or closes a poll on `tab_id` (`PollForTab`).
    pub async fn poll_for_tab(&self, tab_id: &str, msg: PollRequest) -> Result<PollState, String> {
        let cm = self.require_tab_cm(tab_id)?;
        let frame = cm
            .request(
                MSG_POLL_REQUEST,
                MSG_POLL_STATE,
                &msg,
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| e.to_string())?;
        // Mirror Go's `result.Choices == nil` check: a JSON response where
        // `choices` is omitted or null fails validation.
        let raw_obj: serde_json::Value =
            serde_json::from_slice(&frame.payload).map_err(|e| e.to_string())?;
        if raw_obj
            .get("choices")
            .is_none_or(serde_json::Value::is_null)
        {
            return Err("invalid poll response".to_owned());
        }
        let result = decode::<PollState>(Some(&frame)).map_err(|e| e.to_string())?;
        validate_poll_state(&msg, &result)?;
        Ok(result)
    }

    /// Lists, creates, or revokes channel webhooks on `tab_id` (`WebhookForTab`).
    pub async fn webhook_for_tab(
        &self,
        tab_id: &str,
        request: WebhookRequest,
    ) -> Result<WebhookResult, String> {
        if !request.valid() {
            return Err("invalid webhook request".to_owned());
        }
        let cm = self.require_tab_cm(tab_id)?;
        let frame = cm
            .request(
                MSG_WEBHOOK_REQUEST,
                MSG_WEBHOOK_RESULT,
                &request,
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| e.to_string())?;
        let result = decode::<WebhookResult>(Some(&frame)).map_err(|e| e.to_string())?;
        validate_webhook_result(&request, &result)?;
        Ok(result)
    }
}
