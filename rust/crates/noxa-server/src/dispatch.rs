//! Main control-channel frame dispatcher (`dispatch` in `tcp.go` and
//! `handlePing` in `handlers.go`), with an extensible hook
//! ([`crate::deps::ExtensionDispatcher`]) so Waves 6B–6E add handlers cleanly.

use std::sync::Arc;
use std::time::SystemTime;

use noxa_netproto::{
    Frame, MSG_AUTH_SIGNATURE, MSG_AUTHENTICATE, MSG_AVATAR_GET, MSG_AVATAR_SET, MSG_BAN_LIST,
    MSG_CHANNEL_ICON_GET, MSG_CHANNEL_ICON_SET, MSG_CHANNEL_SUBSCRIBE, MSG_CHAT_KEY_REQUEST,
    MSG_CLIENT_INFO_QUERY, MSG_COMPLAINT, MSG_COMPLAINT_CLEAR, MSG_COMPLAINT_LIST,
    MSG_DEVICE_REQUEST, MSG_DISPLAY_NAME_SET, MSG_GOODBYE, MSG_HANDOVER_COMMIT, MSG_INGRESS_SHIELD,
    MSG_KEY_PUBLISH, MSG_KEY_REQUEST, MSG_OLM_ADMISSION_REQUEST, MSG_OLM_DIRECTORY_REQUEST,
    MSG_PING, MSG_POKE, MSG_PONG, MSG_PRE_KEY_PUBLISH, MSG_PRE_KEY_QUERY,
    MSG_ROLE_CHANNEL_ICON_SET, MSG_SCREEN_SHARE, MSG_SERVER_BANNER_GET, MSG_SERVER_BANNER_SET,
    MSG_SERVER_CONFIG_QUERY, MSG_SERVER_CONFIG_SET, MSG_SERVER_ICON_GET, MSG_SERVER_ICON_SET,
    MSG_SERVER_INFO_QUERY, MSG_SERVER_RULES_ACCEPT, MSG_SET_STATUS, MSG_SPOKEN_NAME_GET,
    MessageType, Pong, REQUEST_RATE_LIMIT_MESSAGE,
};

use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_NOT_AUTHENTICATED,
    ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNKNOWN, TcpServer, goodbye_is_update, system_time_to_go,
};

/// Message types allowed while a client still owes server rules acceptance
/// (`allowedWhileRulesPending` in `tcp.go`).
#[must_use]
pub fn allowed_while_rules_pending(mt: MessageType) -> bool {
    matches!(
        mt,
        MSG_SERVER_RULES_ACCEPT | MSG_PING | MSG_PONG | MSG_GOODBYE
    )
}

impl TcpServer {
    /// Routes a single inbound control-channel frame to its handler.
    pub async fn dispatch(&self, client: &Arc<Client>, frame: &Frame) -> Result<(), DispatchError> {
        let mt = MessageType(frame.msg_type);

        // A handover standby may only commit or exchange heartbeats.
        if client.in_handover_standby()
            && mt != MSG_HANDOVER_COMMIT
            && mt != MSG_PING
            && mt != MSG_PONG
        {
            return Err(DispatchError::HandoverUnavailable);
        }

        // Pre-auth frame budget (16 auth/signature/device frames per connection).
        if !client.is_authed()
            && matches!(
                mt,
                MSG_AUTHENTICATE | MSG_AUTH_SIGNATURE | MSG_DEVICE_REQUEST
            )
            && client.increment_auth_requests()
        {
            return Err(DispatchError::AuthBudgetExhausted);
        }

        let now = SystemTime::now();
        if !client.is_authed() && self.preauth_gate(client, frame, mt, now).await? {
            return Ok(());
        }

        if !client.is_authed()
            && !matches!(
                mt,
                MSG_AUTHENTICATE
                    | MSG_AUTH_SIGNATURE
                    | MSG_PING
                    | MSG_DEVICE_REQUEST
                    | MSG_HANDOVER_COMMIT
                    | MSG_PONG
            )
        {
            return self
                .send_error_for(client, mt, ERR_CODE_NOT_AUTHENTICATED, "not authenticated")
                .await;
        }

        if client.is_authed() && !client.allow_request(mt, system_time_to_go(now)) {
            return self
                .send_error_for(client, mt, ERR_CODE_MALFORMED, REQUEST_RATE_LIMIT_MESSAGE)
                .await;
        }

        if client.rules_blocked() && !allowed_while_rules_pending(mt) {
            return self
                .send_error_for(
                    client,
                    mt,
                    ERR_CODE_PERMISSION_DENIED,
                    "accept the server rules before continuing",
                )
                .await;
        }

        // As in Go, a request that meets a policy change (a new public channel,
        // an edited role) waits for it instead of failing.
        if client.is_authed()
            && !matches!(mt, MSG_PING | MSG_PONG | MSG_GOODBYE)
            && let Some(authority) = self.deps.authority.as_ref()
            && let Err(err) = authority.wait_for_policy_change().await
        {
            return self.send_role_error(client, mt, err).await;
        }

        match mt {
            MSG_AUTHENTICATE => self.handle_authenticate(client, mt, frame).await,
            MSG_AUTH_SIGNATURE => self.handle_auth_signature(client, mt, frame).await,
            MSG_PING => self.handle_ping(client).await,
            MSG_PONG => {
                client.note_pong();
                Ok(())
            }
            MSG_HANDOVER_COMMIT => self.handle_handover_commit(client).await,
            MSG_GOODBYE => {
                client.mark_goodbye(goodbye_is_update(&frame.payload));
                Ok(())
            }
            MSG_SET_STATUS => self.handle_set_status(client, mt, frame).await,
            MSG_POKE => self.handle_poke(client, mt, frame).await,
            MSG_SERVER_INFO_QUERY => self.handle_server_info_query(client, mt, frame).await,
            MSG_DISPLAY_NAME_SET => self.handle_display_name_set(client, mt, frame).await,
            MSG_SPOKEN_NAME_GET => self.handle_spoken_name_get(client, mt, frame).await,
            MSG_CHANNEL_SUBSCRIBE => self.handle_channel_subscribe(client, mt, frame).await,
            MSG_SERVER_CONFIG_QUERY => self.handle_server_config_query(client, mt, frame).await,
            MSG_SERVER_CONFIG_SET => self.handle_server_config_set(client, mt, frame).await,
            MSG_INGRESS_SHIELD => self.handle_ingress_shield(client, mt, frame).await,
            MSG_BAN_LIST => self.handle_ban_list(client, mt, frame).await,
            MSG_SERVER_RULES_ACCEPT => self.handle_server_rules_accept(client, mt, frame).await,
            MSG_DEVICE_REQUEST => {
                if self.deps.devices.is_none()
                    && let Some(ext) = self.deps.extension_dispatcher.as_ref()
                    && ext.dispatch(self, client, mt, frame).await?
                {
                    return Ok(());
                }
                self.handle_device_request(client, mt, frame).await
            }
            MSG_KEY_PUBLISH => self.handle_key_publish(client, mt, frame).await,
            MSG_KEY_REQUEST => self.handle_key_request(client, mt, frame).await,
            MSG_CHAT_KEY_REQUEST => {
                if self.deps.chat_keys.is_none()
                    && let Some(ext) = self.deps.extension_dispatcher.as_ref()
                    && ext.dispatch(self, client, mt, frame).await?
                {
                    return Ok(());
                }
                self.handle_chat_key_request(client, mt, frame).await
            }
            MSG_PRE_KEY_PUBLISH => self.handle_prekey_publish(client, mt, frame).await,
            MSG_PRE_KEY_QUERY => self.handle_prekey_query(client, mt, frame).await,
            MSG_OLM_DIRECTORY_REQUEST => self.handle_olm_directory(client, frame).await,
            MSG_OLM_ADMISSION_REQUEST => self.handle_olm_admission(client, frame).await,
            MSG_AVATAR_SET
            | MSG_AVATAR_GET
            | MSG_CHANNEL_ICON_SET
            | MSG_ROLE_CHANNEL_ICON_SET
            | MSG_CHANNEL_ICON_GET
            | MSG_SERVER_BANNER_SET
            | MSG_SERVER_BANNER_GET
            | MSG_SERVER_ICON_SET
            | MSG_SERVER_ICON_GET => {
                if let Some(ext) = self.deps.extension_dispatcher.as_ref()
                    && ext.dispatch(self, client, mt, frame).await?
                {
                    return Ok(());
                }
                match mt {
                    MSG_AVATAR_SET => self.handle_avatar_set(client, mt, frame).await,
                    MSG_AVATAR_GET => self.handle_avatar_get(client, mt, frame).await,
                    MSG_CHANNEL_ICON_SET => self.handle_channel_icon_set(client, mt, frame).await,
                    MSG_ROLE_CHANNEL_ICON_SET => {
                        self.handle_role_channel_icon_set(client, mt, frame).await
                    }
                    MSG_CHANNEL_ICON_GET => self.handle_channel_icon_get(client, mt, frame).await,
                    MSG_SERVER_BANNER_SET => self.handle_server_banner_set(client, mt, frame).await,
                    MSG_SERVER_BANNER_GET => self.handle_server_banner_get(client, mt, frame).await,
                    MSG_SERVER_ICON_SET => self.handle_server_icon_set(client, mt, frame).await,
                    MSG_SERVER_ICON_GET => self.handle_server_icon_get(client, mt, frame).await,
                    _ => unreachable!(),
                }
            }
            MSG_CLIENT_INFO_QUERY => {
                if let Some(ext) = self.deps.extension_dispatcher.as_ref()
                    && ext.dispatch(self, client, mt, frame).await?
                {
                    return Ok(());
                }
                self.handle_client_info_query(client, mt, frame).await
            }
            MSG_COMPLAINT => self.handle_complaint(client, mt, frame).await,
            MSG_COMPLAINT_LIST => self.handle_complaint_list(client, mt, frame).await,
            MSG_COMPLAINT_CLEAR => self.handle_complaint_clear(client, mt, frame).await,
            MSG_SCREEN_SHARE => {
                if let Some(ext) = self.deps.extension_dispatcher.as_ref()
                    && ext.dispatch(self, client, mt, frame).await?
                {
                    return Ok(());
                }
                self.handle_screen_share(client, mt, frame).await
            }
            _ => {
                if let Some(ext) = self.deps.extension_dispatcher.as_ref()
                    && ext.dispatch(self, client, mt, frame).await?
                {
                    return Ok(());
                }
                tracing::warn!(
                    client_id = %client.id(),
                    msg_type = frame.msg_type,
                    "unknown message type"
                );
                self.send_error_for(
                    client,
                    mt,
                    ERR_CODE_UNKNOWN,
                    &format!("unknown message type {}", frame.msg_type),
                )
                .await
            }
        }
    }

    /// Handles `MsgPing`, arming fast-heartbeat tracking on the first post-login ping.
    async fn handle_ping(&self, client: &Client) -> Result<(), DispatchError> {
        tracing::debug!(client_id = %client.id(), "ping received");
        client.arm_fast_heartbeat_if_announced();
        self.write_message(client, MSG_PONG, &Pong).await
    }
}
