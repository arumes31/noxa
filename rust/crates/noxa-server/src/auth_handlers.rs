//! Authentication handshakes, identity challenge verification, guest/bot/password
//! login, and authenticated session publication (port of `handlers_auth.go` and
//! `handlers_auth_session.go`).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_auth::{
    ReserveOutcome, User, account_password_scope, canonical_public_key, generate_challenge,
    login_failure_scope, source_address_key, unique_id_from_public_key, verify_login_challenge,
    verify_password,
};
use noxa_authorization::{Capability, Error as AuthzError};
use noxa_netproto::{
    AUTH_CHALLENGE_SCHEME_V2, AuthChallenge, AuthResponse, AuthSignature, Authenticate,
    CAPABILITY_DEVICES, CAPABILITY_DM_DEVICES, CAPABILITY_FAST_HEARTBEAT, CAPABILITY_HANDOVER,
    CAPABILITY_INGRESS_SHIELD, CAPABILITY_LOBBY_PRIVACY, CAPABILITY_MANAGED_RELAY,
    CAPABILITY_MEDIA_E2EE, CAPABILITY_NATIVE_MEDIA_PEER, CAPABILITY_OLM_ADMISSION,
    CAPABILITY_OLM_DIRECTORY, CAPABILITY_SPOKEN_NAMES, CAPABILITY_WEB_LOGIN,
    CLIENT_FEATURE_BOUND_LOGIN, CLIENT_FEATURE_BUSY, CLIENT_FEATURE_FAST_HEARTBEAT,
    CLIENT_FEATURE_GOODBYE, CLIENT_FEATURE_RESUME, Frame, MAX_DISPLAY_NAME_LENGTH,
    MSG_AUTH_CHALLENGE, MSG_AUTH_RESPONSE, MSG_SERVER_RULES, MessageType,
    REASON_HANDOVER_UNAVAILABLE, REASON_NO_SERVER_BINDING, REASON_SERVER_BUSY, ServerRules,
    ServerRulesAccept, decode, login_binding_origin, normalize_display_name, valid_client_version,
};
use noxa_olmdir::server_binding;
use noxa_state::Client as StateClient;

use crate::client_minimum::bound_login_rejection_for;
use crate::deps::BackendError;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_UNAVAILABLE, EVENT_ANNOUNCEMENT,
    EVENT_USER_JOINED, GLOBAL_CHAT_SCOPE, TcpServer, UserEvent, event_envelope, system_time_to_go,
};
use crate::session_resume::resume_binding;

/// Lifetime of a pending Ed25519 challenge-response challenge (30 seconds).
pub const AUTH_CHALLENGE_TTL: Duration = Duration::from_secs(30);

/// Rejection reason for integration-only accounts attempting TCP control login.
pub const INTEGRATION_ONLY_REASON: &str = "integration-only account cannot connect as a user";

/// Resolved identity of an authenticated client.
#[derive(Debug, Clone)]
pub struct AuthIdentity {
    pub unique_id: String,
    pub nickname: String,
    pub user_id: i64,
    pub bot: bool,
    pub guest: bool,
    pub custom_name: bool,
}

/// Generates an ephemeral `"guest:<16hex>"` unique ID.
#[must_use]
pub fn new_guest_unique_id() -> String {
    let mut b = [0u8; 8];
    if getrandom::fill(&mut b).is_err() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_nanos();
        return format!("guest:{nanos:x}");
    }
    format!("guest:{}", hex::encode(b))
}

/// Deduplicates `nickname` against `taken`, giving mobile/web sessions their
/// own `#M1`, `#M2` namespace and desktop sessions `#2`, `#3` (`dedupeNickname`
/// in `handlers_auth.go`).
#[must_use]
pub fn dedupe_nickname_against(nickname: &str, mobile: bool, taken: &HashSet<String>) -> String {
    let mut base_name = nickname;
    if mobile
        && let Some(at) = nickname.rfind("#M")
        && at > 0
        && let Ok(n) = nickname[at + 2..].parse::<i64>()
        && n > 0
    {
        base_name = &nickname[..at];
    }
    if !mobile && !taken.contains(base_name) {
        return base_name.to_string();
    }
    let start: usize = if mobile { 1 } else { 2 };
    for i in start.. {
        let suffix = if mobile {
            format!("#M{i}")
        } else {
            format!("#{i}")
        };
        let limit = MAX_DISPLAY_NAME_LENGTH.saturating_sub(suffix.len());
        let truncated: String = base_name.chars().take(limit).collect();
        let candidate = format!("{truncated}{suffix}");
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!("unbounded suffix loop")
}

impl TcpServer {
    /// Computes the server identity a login proof on `client` must bind to:
    /// `origin:<web_origin>` for web clients, or `tls-sha256:<fingerprint>` for
    /// native TLS clients. Empty when TLS is disabled.
    #[must_use]
    pub fn login_binding(&self, client: &Client) -> String {
        if client.is_web_transport() {
            let origin = client.web_origin();
            if origin.is_empty() {
                return String::new();
            }
            return login_binding_origin(&origin);
        }
        server_binding(&self.tls_fingerprint()).unwrap_or_default()
    }

    /// Exposes public guest-admission policy flags `(allow_anonymous, password_required)`.
    #[must_use]
    pub fn web_guest_login_policy(&self) -> (bool, bool) {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        (
            cfg.allow_anonymous,
            !self.deps.server_password_hash.is_empty(),
        )
    }

    /// Deduplicates `nickname` against currently authenticated sessions.
    #[must_use]
    pub fn dedupe_nickname(&self, nickname: &str, mobile: bool, exclude: &str) -> String {
        let mut taken = HashSet::new();
        for c in self.all_clients() {
            if c.is_authed() && c.id() != exclude {
                taken.insert(c.nickname());
            }
        }
        dedupe_nickname_against(nickname, mobile, &taken)
    }

    /// Handles `MsgAuthenticate`.
    pub async fn handle_authenticate(
        &self,
        client: &Arc<Client>,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let mut msg = match decode::<Authenticate>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed authenticate: {err}"),
                    )
                    .await;
            }
        };
        if client.is_authed() {
            return self
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "already authenticated")
                .await;
        }
        if !valid_client_version(&msg.client_version) {
            return self
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid client version")
                .await;
        }
        let announces_goodbye = msg
            .client_features
            .iter()
            .any(|f| f == CLIENT_FEATURE_GOODBYE);
        let announces_fast_hb = msg
            .client_features
            .iter()
            .any(|f| f == CLIENT_FEATURE_FAST_HEARTBEAT);
        let announces_resume = msg
            .client_features
            .iter()
            .any(|f| f == CLIENT_FEATURE_RESUME);
        client.set_auth_metadata(
            &msg.client_version,
            announces_goodbye,
            announces_fast_hb,
            msg.hide_lobby_presence,
        );
        client.set_resume_offer(msg.resume_token.clone(), announces_resume);
        if !client.request_handover(msg.handover) {
            return Err(DispatchError::HandoverUnavailable);
        }
        let version_rejection = self.client_version_rejection(&msg.client_version);
        if !version_rejection.is_empty() {
            return self.reject_client_version(client, version_rejection).await;
        }
        let wants_challenge =
            msg.password.is_empty() && (!msg.anonymous || !msg.username.is_empty());
        if wants_challenge
            && !msg
                .client_features
                .iter()
                .any(|f| f == CLIENT_FEATURE_BOUND_LOGIN)
        {
            return self
                .reject_client_version(
                    client,
                    bound_login_rejection_for(&msg.client_version, &self.server_short_version()),
                )
                .await;
        }
        let proof_challenge = if !msg.password.is_empty() && !msg.public_key_proof.is_empty() {
            client.take_challenge("").map(|(ch, _)| ch)
        } else {
            None
        };
        if !self.negotiate_authorization(client, &msg.authorization_models) {
            return self.reject_authorization_model(client).await;
        }
        if !msg.nickname.is_empty() {
            match normalize_display_name(&msg.nickname) {
                Ok(n) => msg.nickname = n,
                Err(err) => {
                    return self
                        .write_message(
                            client,
                            MSG_AUTH_RESPONSE,
                            &AuthResponse {
                                reason: err.to_string(),
                                ..Default::default()
                            },
                        )
                        .await;
                }
            }
        }
        if !msg.x25519_public_key.is_empty() {
            client.set_x25519(&msg.x25519_public_key);
        }
        let Some(auth_backend) = self.deps.auth.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "authentication backend unavailable",
                )
                .await;
        };
        if msg.anonymous && !msg.password.is_empty() {
            self.metrics_sink()
                .inc_auth_failure("tcp", "invalid_credentials");
            return self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: "anonymous login takes no password".to_string(),
                        ..Default::default()
                    },
                )
                .await;
        }

        let ip = client.remote_ip();
        let source = source_address_key(&ip);
        let server_password_scope =
            login_failure_scope(&format!("tcp-server-password:{source}"), "");
        let account_source_scope = login_failure_scope(&format!("tcp:{source}"), "");
        let principal_scope = login_failure_scope("tcp", &msg.username);
        let account_scope = account_password_scope(&msg.username);

        // IP ban check runs before any password verification.
        match self.ban_reject_reason(client, "", &ip).await {
            Err(_) => {
                return self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: "internal error".to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
            Ok(Some(reason)) => {
                self.metrics_sink().inc_auth_failure("tcp", "banned");
                return self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason,
                            ..Default::default()
                        },
                    )
                    .await;
            }
            Ok(None) => {}
        }

        // Global server password check (with verifiedSecrets KDF cache).
        if !self.deps.server_password_hash.is_empty() {
            let hash = &self.deps.server_password_hash;
            if self.verified_secrets.known(hash, &msg.server_password) {
                match self
                    .login_limiter
                    .reserve_signature(&[server_password_scope.as_str()])
                {
                    Some(attempt) => attempt.cancel(),
                    None => {
                        return self
                            .refuse_login_attempt(client, false, &msg.client_features)
                            .await;
                    }
                }
            } else {
                let attempt = match self
                    .login_limiter
                    .reserve_password(&[server_password_scope.as_str()])
                {
                    ReserveOutcome::Allowed(a) => a,
                    ReserveOutcome::Busy => {
                        return self
                            .refuse_login_attempt(client, true, &msg.client_features)
                            .await;
                    }
                    ReserveOutcome::Locked => {
                        return self
                            .refuse_login_attempt(client, false, &msg.client_features)
                            .await;
                    }
                };
                if self
                    .verify_server_password(&msg.server_password, hash)
                    .await
                    .is_err()
                {
                    attempt.fail();
                    self.metrics_sink()
                        .inc_auth_failure("tcp", "server_password");
                    return self
                        .write_message(
                            client,
                            MSG_AUTH_RESPONSE,
                            &AuthResponse {
                                reason: "invalid server password".to_string(),
                                ..Default::default()
                            },
                        )
                        .await;
                }
                attempt.succeed(&[server_password_scope.as_str()]);
                self.verified_secrets.remember(hash, &msg.server_password);
            }
        }

        // Immediate ephemeral guest login.
        if msg.anonymous && msg.username.is_empty() && msg.password.is_empty() {
            return self
                .complete_guest_auth(client, new_guest_unique_id(), msg.nickname)
                .await;
        }

        // Challenge-response handshake (no password).
        if msg.password.is_empty() {
            match self
                .login_limiter
                .reserve_signature(&[account_source_scope.as_str()])
            {
                Some(attempt) => attempt.cancel(),
                None => {
                    self.metrics_sink().inc_auth_failure("tcp", "locked_out");
                    return self
                        .write_message(
                            client,
                            MSG_AUTH_RESPONSE,
                            &AuthResponse {
                                reason: "too many failed logins, try again later".to_string(),
                                ..Default::default()
                            },
                        )
                        .await;
                }
            }
            if self.login_binding(client).is_empty() {
                return self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: REASON_NO_SERVER_BINDING.to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
            let challenge = match generate_challenge() {
                Ok(ch) => ch,
                Err(err) => {
                    tracing::warn!(client_id = %client.id(), error = %err, "challenge generation failed");
                    return self
                        .write_message(
                            client,
                            MSG_AUTH_RESPONSE,
                            &AuthResponse {
                                reason: "internal error".to_string(),
                                ..Default::default()
                            },
                        )
                        .await;
                }
            };
            client.set_challenge(
                msg.username,
                msg.nickname,
                challenge.to_vec(),
                SystemTime::now() + AUTH_CHALLENGE_TTL,
            );
            return self
                .write_message(
                    client,
                    MSG_AUTH_CHALLENGE,
                    &AuthChallenge {
                        challenge: challenge.to_vec(),
                        scheme: AUTH_CHALLENGE_SCHEME_V2.to_string(),
                    },
                )
                .await;
        }

        // Registered user password login.
        let attempt = match self.login_limiter.reserve_password(&[
            account_source_scope.as_str(),
            principal_scope.as_str(),
            account_scope.as_str(),
        ]) {
            ReserveOutcome::Allowed(a) => a,
            ReserveOutcome::Busy => {
                return self
                    .refuse_login_attempt(client, true, &msg.client_features)
                    .await;
            }
            ReserveOutcome::Locked => {
                return self
                    .refuse_login_attempt(client, false, &msg.client_features)
                    .await;
            }
        };

        let user = match auth_backend
            .authenticate_identifier(&msg.username, &msg.password)
            .await
        {
            Ok(Some(u)) => u,
            Ok(None) | Err(BackendError::UserNotFound) => {
                attempt.fail();
                self.metrics_sink()
                    .inc_auth_failure("tcp", "invalid_credentials");
                return self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: "invalid credentials".to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
            Err(err) => {
                attempt.cancel();
                tracing::warn!(client_id = %client.id(), error = %err, "authenticate failed");
                return self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: "internal error".to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
        };

        client.set_auth_signing_key(String::new(), false);
        if !msg.public_key.is_empty() {
            let proven = proof_challenge.as_deref().is_some_and(|ch| {
                verify_login_challenge(
                    &msg.public_key,
                    &self.login_binding(client),
                    ch,
                    &msg.public_key_proof,
                )
                .is_ok()
            });
            if let Ok(canonical) = canonical_public_key(&msg.public_key) {
                msg.public_key = canonical;
            }
            if let Err(err) = auth_backend
                .bind_public_key(user.id, &msg.public_key, proven)
                .await
            {
                tracing::warn!(client_id = %client.id(), error = %err, "public key binding failed");
            } else {
                client.set_auth_signing_key(msg.public_key.clone(), proven);
            }
        }
        attempt.succeed(&[principal_scope.as_str(), account_scope.as_str()]);
        self.complete_auth_for_user(client, &user, msg.nickname)
            .await
    }

    async fn refuse_login_attempt(
        &self,
        client: &Client,
        busy: bool,
        features: &[String],
    ) -> Result<(), DispatchError> {
        if busy {
            self.metrics_sink().inc_auth_failure("tcp", "busy");
            let reason = if features.iter().any(|f| f == CLIENT_FEATURE_BUSY) {
                REASON_SERVER_BUSY
            } else {
                "too many failed logins, try again later"
            };
            return self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: reason.to_string(),
                        ..Default::default()
                    },
                )
                .await;
        }
        self.metrics_sink().inc_auth_failure("tcp", "locked_out");
        self.write_message(
            client,
            MSG_AUTH_RESPONSE,
            &AuthResponse {
                reason: "too many failed logins, try again later".to_string(),
                ..Default::default()
            },
        )
        .await
    }

    async fn verify_server_password(
        &self,
        password: &str,
        encoded_hash: &str,
    ) -> Result<(), noxa_auth::Error> {
        if let Some(verifier) = self.deps.verify_server_password.clone() {
            let pw = password.to_string();
            let h = encoded_hash.to_string();
            return tokio::task::spawn_blocking(move || verifier(&pw, &h))
                .await
                .map_err(|_| noxa_auth::Error::PasswordMismatch)?;
        }
        let pw = password.to_string();
        let h = encoded_hash.to_string();
        tokio::task::spawn_blocking(move || verify_password(&pw, &h))
            .await
            .map_err(|_| noxa_auth::Error::PasswordMismatch)?
    }

    /// Handles `MsgAuthSignature`.
    pub async fn handle_auth_signature(
        &self,
        client: &Arc<Client>,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<AuthSignature>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed auth_signature: {err}"),
                    )
                    .await;
            }
        };
        if client.is_authed() {
            return self
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "already authenticated")
                .await;
        }
        if client.negotiated_authorization_model() != self.required_authorization_model() {
            return self.reject_authorization_model(client).await;
        }
        if !msg.x25519_public_key.is_empty() {
            client.set_x25519(&msg.x25519_public_key);
        }
        let Some(auth_backend) = self.deps.auth.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "authentication backend unavailable",
                )
                .await;
        };
        if !msg.public_key.is_empty() {
            return self.handle_guest_signature(client, msg).await;
        }

        let Some((challenge, nickname)) = client.take_challenge(&msg.unique_id) else {
            self.metrics_sink()
                .inc_auth_failure("tcp", "invalid_credentials");
            return self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: "no pending challenge".to_string(),
                        ..Default::default()
                    },
                )
                .await;
        };

        let source_scope = login_failure_scope(
            &format!("tcp:{}", source_address_key(&client.remote_ip())),
            "",
        );
        let Some(attempt) = self
            .login_limiter
            .reserve_signature(&[source_scope.as_str()])
        else {
            self.metrics_sink().inc_auth_failure("tcp", "locked_out");
            return self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: "too many failed logins, try again later".to_string(),
                        ..Default::default()
                    },
                )
                .await;
        };

        let (verified_key, verified) = match auth_backend
            .authenticate_identity_challenge(
                &msg.unique_id,
                &self.login_binding(client),
                &challenge,
                &msg.signature,
            )
            .await
        {
            Ok(pair) => pair,
            Err(BackendError::UserNotFound) => {
                attempt.fail();
                self.metrics_sink()
                    .inc_auth_failure("tcp", "invalid_credentials");
                return self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: "invalid credentials".to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
            Err(err) => {
                attempt.cancel();
                tracing::warn!(client_id = %client.id(), error = %err, "challenge verification failed");
                return self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: "internal error".to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
        };
        if !verified {
            attempt.fail();
            self.metrics_sink()
                .inc_auth_failure("tcp", "invalid_credentials");
            return self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: "invalid credentials".to_string(),
                        ..Default::default()
                    },
                )
                .await;
        }
        client.set_auth_signing_key(verified_key, true);
        attempt.succeed(&[]);
        self.complete_auth(client, &msg.unique_id, nickname).await
    }

    async fn handle_guest_signature(
        &self,
        client: &Arc<Client>,
        mut msg: AuthSignature,
    ) -> Result<(), DispatchError> {
        let Some((challenge, nickname)) = client.take_challenge("") else {
            self.metrics_sink()
                .inc_auth_failure("tcp", "invalid_credentials");
            return self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: "no pending challenge".to_string(),
                        ..Default::default()
                    },
                )
                .await;
        };
        let source_scope = login_failure_scope(
            &format!("tcp:{}", source_address_key(&client.remote_ip())),
            "",
        );
        let unique_id = match unique_id_from_public_key(&msg.public_key) {
            Ok(uid) => uid,
            Err(_) => {
                let Some(attempt) = self
                    .login_limiter
                    .reserve_signature(&[source_scope.as_str()])
                else {
                    self.metrics_sink().inc_auth_failure("tcp", "locked_out");
                    return self
                        .write_message(
                            client,
                            MSG_AUTH_RESPONSE,
                            &AuthResponse {
                                reason: "too many failed logins, try again later".to_string(),
                                ..Default::default()
                            },
                        )
                        .await;
                };
                attempt.fail();
                self.metrics_sink()
                    .inc_auth_failure("tcp", "invalid_credentials");
                return self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: "invalid public key".to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
        };
        if let Ok(canonical) = canonical_public_key(&msg.public_key) {
            msg.public_key = canonical;
        }
        let Some(attempt) = self
            .login_limiter
            .reserve_signature(&[source_scope.as_str()])
        else {
            self.metrics_sink().inc_auth_failure("tcp", "locked_out");
            return self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: "too many failed logins, try again later".to_string(),
                        ..Default::default()
                    },
                )
                .await;
        };
        if verify_login_challenge(
            &msg.public_key,
            &self.login_binding(client),
            &challenge,
            &msg.signature,
        )
        .is_err()
        {
            attempt.fail();
            self.metrics_sink()
                .inc_auth_failure("tcp", "invalid_credentials");
            return self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: "invalid credentials".to_string(),
                        ..Default::default()
                    },
                )
                .await;
        }

        client.set_auth_signing_key(msg.public_key.clone(), true);

        // Linked device lookup (Wave 5B/6B hook or built-in DeviceStore).
        let device_lookup = if let Some(dev) = self.deps.device_proof.as_ref() {
            Some(dev.device_login_principal(&msg.public_key).await)
        } else if self.deps.devices.is_some() {
            Some(
                self.device_login_principal_from_store(&msg.public_key)
                    .await,
            )
        } else {
            None
        };
        if let Some(res) = device_lookup {
            match res {
                Err(BackendError::DeviceRevoked) => {
                    attempt.fail();
                    self.metrics_sink()
                        .inc_auth_failure("tcp", "device_revoked");
                    return self
                        .write_message(
                            client,
                            MSG_AUTH_RESPONSE,
                            &AuthResponse {
                                reason: "this device was signed out; link it again".to_string(),
                                ..Default::default()
                            },
                        )
                        .await;
                }
                Err(err) => {
                    attempt.cancel();
                    tracing::warn!(client_id = %client.id(), error = %err, "device lookup failed");
                    return self
                        .write_message(
                            client,
                            MSG_AUTH_RESPONSE,
                            &AuthResponse {
                                reason: "internal error".to_string(),
                                ..Default::default()
                            },
                        )
                        .await;
                }
                Ok(Some((principal, user_id))) if principal != unique_id => {
                    attempt.succeed(&[]);
                    if user_id > 0 {
                        return self.complete_auth(client, &principal, nickname).await;
                    }
                    return self.complete_guest_auth(client, principal, nickname).await;
                }
                Ok(_) => {}
            }
        }

        let auth_backend = self
            .deps
            .auth
            .as_ref()
            .expect("checked auth backend present");
        match auth_backend.lookup_user(&unique_id).await {
            Ok(_) => {
                attempt.succeed(&[]);
                return self.complete_auth(client, &unique_id, nickname).await;
            }
            Err(BackendError::UserNotFound) => {}
            Err(err) => {
                attempt.cancel();
                tracing::warn!(client_id = %client.id(), error = %err, "user lookup failed");
                return self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: "internal error".to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
        }

        match auth_backend
            .lookup_user_by_public_key(&msg.public_key)
            .await
        {
            Ok(user) => {
                attempt.succeed(&[]);
                return self.complete_auth_for_user(client, &user, nickname).await;
            }
            Err(BackendError::UserNotFound) => {}
            Err(err) => {
                attempt.cancel();
                tracing::warn!(client_id = %client.id(), error = %err, "user lookup by public key failed");
                return self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: "internal error".to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
        }

        attempt.succeed(&[]);
        client.set_verified_guest_key(msg.public_key);
        self.complete_guest_auth(client, unique_id, nickname).await
    }

    /// Checks whether `unique_id` or `ip` is actively banned.
    pub async fn ban_reject_reason(
        &self,
        client: &Client,
        unique_id: &str,
        ip: &str,
    ) -> Result<Option<String>, BackendError> {
        let Some(auth_backend) = self.deps.auth.as_ref() else {
            return Ok(None);
        };
        let ban = match auth_backend.lookup_active_ban(unique_id, ip).await {
            Ok(b) => b,
            Err(err) => {
                tracing::warn!(client_id = %client.id(), error = %err, "ban lookup failed");
                return Err(err);
            }
        };
        let Some(ban) = ban else {
            return Ok(None);
        };
        let reason = if ban.reason.is_empty() {
            "banned".to_string()
        } else {
            format!("banned: {}", ban.reason)
        };
        tracing::info!(
            client_id = %client.id(),
            unique_id,
            ip,
            ban_id = ban.id,
            "banned client rejected"
        );
        Ok(Some(reason))
    }

    pub(crate) async fn session_device_rejection(
        &self,
        client: &Client,
        unique_id: &str,
    ) -> Result<Option<String>, BackendError> {
        if let Some(dev) = self.deps.device_proof.as_ref() {
            let (key, proven) = client.auth_signing_key();
            return dev
                .session_device_rejection(unique_id, &key, proven, client.is_web_transport())
                .await;
        }
        self.session_device_rejection_from_store(client, unique_id)
            .await
    }

    async fn complete_auth(
        &self,
        client: &Arc<Client>,
        unique_id: &str,
        display_name: String,
    ) -> Result<(), DispatchError> {
        let Some(auth_backend) = self.deps.auth.as_ref() else {
            return self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: "internal error".to_string(),
                        ..Default::default()
                    },
                )
                .await;
        };
        let user = match auth_backend.lookup_user(unique_id).await {
            Ok(u) => u,
            Err(BackendError::UserNotFound) => {
                return self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: "invalid credentials".to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
            Err(err) => {
                tracing::warn!(client_id = %client.id(), error = %err, "user lookup failed");
                return self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: "internal error".to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
        };
        self.complete_auth_for_user(client, &user, display_name)
            .await
    }

    async fn complete_auth_for_user(
        &self,
        client: &Arc<Client>,
        user: &User,
        display_name: String,
    ) -> Result<(), DispatchError> {
        let mut nickname = if !user.display_name.is_empty() {
            user.display_name.clone()
        } else {
            user.nickname.clone()
        };
        if !display_name.is_empty() {
            nickname = display_name.clone();
        }
        if nickname.is_empty() {
            nickname = user.unique_id.clone();
        }
        self.finish_auth(
            client,
            AuthIdentity {
                unique_id: user.unique_id.clone(),
                nickname,
                user_id: user.id,
                bot: user.is_bot,
                guest: false,
                custom_name: !display_name.is_empty(),
            },
        )
        .await
    }

    async fn complete_guest_auth(
        &self,
        client: &Arc<Client>,
        unique_id: String,
        nickname: String,
    ) -> Result<(), DispatchError> {
        let nickname = if nickname.is_empty() {
            "guest".to_string()
        } else {
            nickname
        };
        self.finish_auth(
            client,
            AuthIdentity {
                unique_id,
                nickname,
                user_id: 0,
                bot: false,
                guest: true,
                custom_name: true,
            },
        )
        .await
    }

    /// Shared tail of all authentication paths (`finishAuth` in
    /// `handlers_auth_session.go`).
    pub async fn finish_auth(
        &self,
        client: &Arc<Client>,
        mut id: AuthIdentity,
    ) -> Result<(), DispatchError> {
        let client_version = client.client_version();
        let version_rejection = self.client_version_rejection(&client_version);
        if !version_rejection.is_empty() {
            return self.reject_client_version(client, version_rejection).await;
        }
        if client.negotiated_authorization_model() != self.required_authorization_model() {
            return self.reject_authorization_model(client).await;
        }
        if id.user_id > 0
            && let Some(authority) = self.deps.authority.as_ref()
        {
            let no_live = self.no_live_member_session(id.user_id);
            if authority
                .refresh_if_changed(id.user_id, no_live)
                .await
                .is_err()
            {
                return self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: "internal error".to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
        }
        if client.handover_requested() {
            return self.enter_handover_standby(client, id).await;
        }

        let mut resumed = self.claim_resume(client, &id.unique_id).await;
        if resumed.is_none() && client.handover_committing() {
            let _ = self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: REASON_HANDOVER_UNAVAILABLE.to_string(),
                        ..Default::default()
                    },
                )
                .await;
            return Err(DispatchError::HandoverUnavailable);
        }
        let mut parked = resumed.as_ref().and_then(|r| r.parked.clone());
        if let Some(ref p) = parked {
            id.unique_id = p.unique_id.clone();
        }

        let mut rejection = String::new();
        let mut rejection_label = "";
        let mut kept_token = String::new();

        let admission_result: Result<(), AuthzError> = async {
            // Acquire the shared policy lease BEFORE locking `role_metadata_mu`
            // (global lock order: policy_gate (shared) -> role_metadata_mu).
            // Holding the lease through policy evaluation, session publication,
            // and resume restoration ensures concurrent policy mutations wait
            // and unavailable authorization fails cleanly with a retryable
            // `"internal error"` AuthResponse instead of aborting mid-handshake.
            let policy_lease = if let Some(authority) = self.deps.authority.as_ref() {
                Some(authority.acquire_shared_policy_lease().await?)
            } else {
                None
            };
            let _meta = self.role_metadata_mu.lock().await;
            if client.session_revoked() {
                return Err(AuthzError::RoleForbidden);
            }
            let Some(auth_backend) = self.deps.auth.as_ref() else {
                return Err(AuthzError::Unavailable(None));
            };
            let ip = client.remote_ip();
            match self.ban_reject_reason(client, &id.unique_id, &ip).await {
                Ok(Some(reason)) => {
                    rejection = reason;
                    rejection_label = "banned";
                    return Err(AuthzError::RoleForbidden);
                }
                Err(err) => return Err(AuthzError::Unavailable(Some(err.to_string()))),
                Ok(None) => {}
            }
            match self.session_device_rejection(client, &id.unique_id).await {
                Ok(Some(reason)) => {
                    rejection = reason;
                    rejection_label = "device_revoked";
                    return Err(AuthzError::RoleForbidden);
                }
                Err(err) => return Err(AuthzError::Unavailable(Some(err.to_string()))),
                Ok(None) => {}
            }
            if id.guest && id.user_id == 0 && !id.unique_id.starts_with("guest:") {
                match auth_backend.lookup_user(&id.unique_id).await {
                    Ok(user) => {
                        id.user_id = user.id;
                        id.bot = user.is_bot;
                        id.guest = false;
                    }
                    Err(BackendError::UserNotFound) => {}
                    Err(err) => return Err(AuthzError::Unavailable(Some(err.to_string()))),
                }
            }
            if id.user_id > 0 {
                match auth_backend.is_integration_only(&id.unique_id).await {
                    Ok(true) => {
                        rejection = INTEGRATION_ONLY_REASON.to_string();
                        rejection_label = "integration_only";
                        return Err(AuthzError::RoleForbidden);
                    }
                    Err(err) => return Err(AuthzError::Unavailable(Some(err.to_string()))),
                    Ok(false) => {}
                }
            }
            if id.guest && client.is_web_transport() {
                let (allowed, _) = self.web_guest_login_policy();
                if !allowed {
                    rejection = "guest login is disabled on this server".to_string();
                    rejection_label = "guest_disabled";
                    return Err(AuthzError::RoleForbidden);
                }
            }
            let max_clients = self.effective_max_clients().await;
            let handover_target = client.handover_target();
            if max_clients > 0 && (self.session_count(&handover_target) as i64) >= max_clients {
                rejection = "server is full".to_string();
                rejection_label = "full";
                return Err(AuthzError::RoleForbidden);
            }
            if id.user_id == 0
                && self.guest_sessions_from(client) >= self.guest_sessions_per_address()
            {
                rejection = "too many guest sessions from your address".to_string();
                rejection_label = "guest_limit";
                return Err(AuthzError::RoleForbidden);
            }
            if id.custom_name || client.is_web_transport() {
                id.nickname = self.dedupe_nickname(&id.nickname, client.is_web_transport(), "");
            }
            if let Some(ref p) = parked {
                let stale = self
                    .deps
                    .state
                    .as_ref()
                    .is_some_and(|sm| sm.get_client(&p.client_id).is_some());
                if stale || !self.adopt_client_id(client, &p.client_id) {
                    parked = None;
                }
            }
            client.set_identity(&id.unique_id, &id.nickname, id.user_id, id.bot);
            if let Some(sn) = self.deps.speech_names.as_ref() {
                sn.touch(&id.nickname);
            }
            self.publish_authenticated_session(client, &id);
            self.release_handover_slot(client);
            let h_token = client.handover_token();
            if !h_token.is_empty() && parked.is_some() {
                kept_token = self.resume.reissue(
                    client,
                    &id.unique_id,
                    &resume_binding(&id.unique_id, &client.session_key()),
                    &h_token,
                );
            }
            if let Some(ref p) = parked {
                self.restore_resumed_session(
                    client,
                    p,
                    id.guest,
                    policy_lease.as_ref().map(|l| &l.evaluator),
                )
                .await;
                let (key, _) = client.presence_session_key();
                self.presence.drop_kept(&key, &client.id());
            }
            Ok(())
        }
        .await;

        if admission_result.is_err() {
            if let Some(mut entry) = resumed.take() {
                self.announce_lost_takeover(&mut entry);
                self.resume.reinstate(entry);
            }
            if rejection.is_empty() {
                rejection = "internal error".to_string();
            } else {
                self.metrics_sink().inc_auth_failure("tcp", rejection_label);
            }
            return self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: rejection,
                        ..Default::default()
                    },
                )
                .await;
        }

        if client.session_revoked() {
            return Err(DispatchError::Protocol("session revoked".into()));
        }

        if !id.guest
            && let Some(auth_backend) = self.deps.auth.as_ref()
        {
            let ip = client.remote_ip();
            if !ip.is_empty()
                && let Err(err) = auth_backend.record_last_ip(id.user_id, &ip).await
            {
                tracing::warn!(error = %err, "recording encrypted login IP failed");
            }
        }

        if client.session_revoked() {
            return Err(DispatchError::Protocol("session revoked".into()));
        }

        tracing::info!(
            client_id = %client.id(),
            unique_id = %id.unique_id,
            nickname = %id.nickname,
            guest = id.guest,
            "client authenticated"
        );

        // Advertise only capabilities whose handlers are wired in this server
        // build; extension Waves 6B–6E declare their own via ExtensionDispatcher.
        let mut capabilities: Vec<String> = vec![
            CAPABILITY_INGRESS_SHIELD,
            CAPABILITY_LOBBY_PRIVACY,
            CAPABILITY_HANDOVER,
            CAPABILITY_FAST_HEARTBEAT,
        ]
        .into_iter()
        .map(String::from)
        .collect();

        if self
            .deps
            .speech_names
            .as_ref()
            .is_some_and(|sn| sn.enabled())
        {
            capabilities.push(CAPABILITY_SPOKEN_NAMES.to_string());
        }
        if self.deps.relay.is_some() {
            capabilities.push(CAPABILITY_MANAGED_RELAY.to_string());
        }
        if self
            .deps
            .voice
            .as_ref()
            .is_some_and(|v| v.is_native_peer_backend())
        {
            capabilities.push(CAPABILITY_NATIVE_MEDIA_PEER.to_string());
        }
        let mut device_id = String::new();
        if self.deps.device_proof.is_some() || self.deps.devices.is_some() {
            let web_enabled = self
                .cfg
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .web
                .enabled;
            if web_enabled {
                capabilities.push(CAPABILITY_WEB_LOGIN.to_string());
            }
            capabilities.push(CAPABILITY_DEVICES.to_string());
            capabilities.push(CAPABILITY_DM_DEVICES.to_string());
            let olm_avail = self
                .deps
                .device_proof
                .as_ref()
                .is_some_and(|d| d.olm_directory_available())
                || self.olm_directory().is_some();
            if olm_avail {
                capabilities.push(CAPABILITY_OLM_DIRECTORY.to_string());
                if self.deps.olm_admission_enabled || self.deps.device_proof.is_some() {
                    capabilities.push(CAPABILITY_OLM_ADMISSION.to_string());
                }
                if self.media_e2ee_available() || self.deps.device_proof.is_some() {
                    capabilities.push(CAPABILITY_MEDIA_E2EE.to_string());
                }
            }
            if let Some(dev) = self.deps.device_proof.as_ref() {
                let (sig_key, proven) = client.auth_signing_key();
                device_id = dev
                    .attach_session_device(&client.id(), &id.unique_id, &sig_key, proven)
                    .await;
                if !device_id.is_empty() {
                    self.set_client_device_id(client, &device_id);
                }
            } else {
                device_id = self
                    .attach_session_device_from_store(client, &id.unique_id)
                    .await;
            }
        }
        if let Some(ext) = self.deps.extension_dispatcher.as_ref() {
            for cap in ext.capabilities(self) {
                if !capabilities.iter().any(|existing| existing == cap) {
                    capabilities.push(cap.to_string());
                }
            }
        }
        if client.session_revoked() {
            return Err(DispatchError::Protocol("session revoked".into()));
        }
        let resume_token = if !kept_token.is_empty() {
            kept_token
        } else {
            self.resume.issue(
                client,
                &id.unique_id,
                &resume_binding(&id.unique_id, &client.session_key()),
            )
        };
        let ice_servers = self
            .deps
            .ice_servers
            .as_ref()
            .map(|f| f(&id.unique_id))
            .unwrap_or_default();

        let mut resp = AuthResponse {
            authorization_model: self.required_authorization_model().to_string(),
            ok: true,
            client_id: client.id(),
            device_id,
            unique_id: id.unique_id.clone(),
            nickname: id.nickname.clone(),
            guest: id.guest,
            tls_fingerprint: self.tls_fingerprint(),
            capabilities,
            resume_token,
            resumed: parked.is_some(),
            ice_servers,
            ..Default::default()
        };
        self.announce_client_versions(&mut resp);

        // Keeps a policy change out until the client has its first state. A
        // login that met one got no chat keys, or was cut off at the snapshot.
        let policy = match self.deps.authority {
            Some(_) => Some(
                self.lease_role_session(client)
                    .await
                    .map_err(|e| DispatchError::Protocol(e.to_string()))?,
            ),
            None => None,
        };
        let can_view = policy.as_ref().is_none_or(|p| {
            p.evaluator
                .evaluate(client.user_id(), 0, &Capability::VIEW_CHANNEL)
                .allowed
        });
        if can_view {
            self.attach_chat_keys_and_motd(client, &mut resp).await;
        }
        if self.deps.authority.is_some() {
            let _action = client.lock_role_request().await;
            if client.session_revoked() || client.is_closed() {
                return Err(DispatchError::Protocol("session revoked".into()));
            }
            if self
                .require_role_access(client, GLOBAL_CHAT_SCOPE, &Capability::VIEW_CHANNEL)
                .is_err()
            {
                resp.chat_keys.clear();
                resp.motd.clear();
                resp.motd_enc = false;
                resp.motd_key_id = 0;
            }
            let wrote_auth = if let Some(ext) = self.deps.extension_dispatcher.as_ref() {
                ext.write_auth_response(self, client, &mut resp).await?
            } else {
                false
            };
            if !wrote_auth {
                self.write_metadata_reply(client, MSG_AUTH_RESPONSE, &resp)
                    .await?;
            }
        } else {
            if client.session_revoked() || client.is_closed() {
                return Err(DispatchError::Protocol("session revoked".into()));
            }
            let wrote_auth = if let Some(ext) = self.deps.extension_dispatcher.as_ref() {
                ext.write_auth_response(self, client, &mut resp).await?
            } else {
                false
            };
            if !wrote_auth {
                self.write_message(client, MSG_AUTH_RESPONSE, &resp).await?;
            }
        }

        self.send_snapshot(client).await?;
        self.send_subscription_state(client).await?;

        if client.session_revoked() {
            return Err(DispatchError::Protocol("session revoked".into()));
        }
        if let Some(payload) = self.pending_shutdown_event(SystemTime::now()) {
            self.write_role_broadcast(client, &payload).await?;
        }

        if client.session_revoked() {
            return Err(DispatchError::Protocol("session revoked".into()));
        }
        if let Some((ann, key_gen)) = self.server_setting_sealed("announcement").await
            && !ann.is_empty()
        {
            if client.session_revoked() {
                return Err(DispatchError::Protocol("session revoked".into()));
            }
            #[derive(serde::Serialize)]
            struct AnnData<'a> {
                text: &'a str,
                enc: bool,
                key_id: u32,
            }
            if let Ok(payload) = event_envelope(
                EVENT_ANNOUNCEMENT,
                &AnnData {
                    text: &ann,
                    enc: key_gen > 0,
                    key_id: key_gen,
                },
            ) {
                self.write_role_broadcast(client, &payload).await?;
            }
        }

        if client.session_revoked() {
            return Err(DispatchError::Protocol("session revoked".into()));
        }
        drop(policy);
        client.flush_replies().await;
        // Arm the rules gate after identity and the tree reach the client.
        // Post-auth extension hooks (such as offline spool replay) run in
        // `transport.rs` immediately after `auth_deadline` is cleared so slow
        // spool lookups cannot trip `CONTROL_CLOSE_AUTH_TIMEOUT`.
        self.send_pending_rules(client, id.guest).await;
        if client.is_closed() || client.session_revoked() {
            return Err(DispatchError::Protocol("session revoked".into()));
        }

        // Announce join / resume.
        let hidden = self
            .deps
            .state
            .as_ref()
            .and_then(|sm| sm.get_client(&client.id()).map(|m| sm.presence_hidden(&m)))
            .unwrap_or(false);

        if let Some(ref p) = parked {
            let join_ev = UserEvent {
                client_id: client.id(),
                unique_id: id.unique_id.clone(),
                nickname: id.nickname.clone(),
                on_mobile: client.is_web_transport(),
                resumed: true,
                ..Default::default()
            };
            if hidden {
                self.broadcast_to_admins(EVENT_USER_JOINED, &join_ev, &id.unique_id, None);
            } else {
                self.broadcast_user_event(EVENT_USER_JOINED, &join_ev);
            }
            if let Some(member) = self
                .deps
                .state
                .as_ref()
                .and_then(|sm| sm.get_client(&client.id()))
                && member.channel_id > 0
            {
                let _ = self.deliver_scope_key(client, member.channel_id).await;
            }
            self.resume_stream_watches(client, p);
            return Ok(());
        }

        let (key, _) = client.presence_session_key();
        let now = SystemTime::now();
        let go_now = system_time_to_go(now);
        let overlapping = self.mark_replaced_sessions(client, now);
        let returned = self.presence.note_return(&client.id(), &key, go_now);
        let reconnected = !returned
            && self
                .presence
                .note_join(&client.id(), &key, overlapping, go_now);
        let join_ev = UserEvent {
            client_id: client.id(),
            unique_id: id.unique_id.clone(),
            nickname: id.nickname.clone(),
            on_mobile: client.is_web_transport(),
            reconnected,
            returned,
            ..Default::default()
        };
        if hidden {
            self.broadcast_to_admins(EVENT_USER_JOINED, &join_ev, &id.unique_id, None);
        } else {
            self.broadcast_user_event(EVENT_USER_JOINED, &join_ev);
        }
        Ok(())
    }

    fn publish_authenticated_session(&self, client: &Arc<Client>, id: &AuthIdentity) {
        let hide_lobby = client.hide_lobby_presence();
        let cid = client.id();
        if let Some(relay) = self.deps.relay.as_ref() {
            relay.register(&cid, &id.unique_id);
        }
        if let Some(sm) = self.deps.state.as_ref() {
            sm.add_client(StateClient {
                client_id: cid.clone(),
                user_id: id.user_id,
                unique_id: id.unique_id.clone(),
                nickname: id.nickname.clone(),
                connected_at: Some(SystemTime::now()),
                is_bot: self.client_is_bot(client),
                on_mobile: client.is_web_transport(),
                hide_lobby_presence: hide_lobby,
                ..Default::default()
            });
            let x25519 = client.x25519();
            if !x25519.is_empty() {
                sm.set_e2e_public_key(&cid, &x25519);
            }
        }
        if let Some(bc) = self.deps.broadcast.as_ref() {
            match bc.register(&cid) {
                Ok(rx) => {
                    self.spawn_broadcast_writer(Arc::clone(client), rx);
                }
                Err(err) => {
                    tracing::warn!(client_id = %cid, error = %err, "broadcast register failed");
                }
            }
        }
    }

    async fn attach_chat_keys_and_motd(&self, client: &Client, resp: &mut AuthResponse) {
        let pub_key = client.x25519();
        if pub_key.is_empty() {
            return;
        }
        match self
            .seal_current_scope_key(GLOBAL_CHAT_SCOPE, &pub_key)
            .await
        {
            Ok(Some(ck)) => resp.chat_keys = vec![ck],
            Ok(None) => return,
            Err(err) => {
                tracing::warn!(
                    client_id = %client.id(),
                    error = %err,
                    "global chat key unavailable at auth"
                );
                return;
            }
        }
        if let Some((motd, motd_gen)) = self.server_setting_sealed("motd").await
            && !motd.is_empty()
        {
            resp.motd = motd;
            resp.motd_enc = true;
            resp.motd_key_id = motd_gen;
        }
    }

    /// Delivers the operator's server rules when `client` still owes an answer
    /// and arms the session rules gate (`sendPendingRules` in `handlers_rules.go`).
    /// Fails closed by closing the connection if the rules lookup fails.
    pub async fn send_pending_rules(&self, client: &Client, guest: bool) {
        let Some(rules) = self.deps.rules.as_ref() else {
            return;
        };
        let (text, hash, pending) = if guest {
            match rules.text().await {
                Ok((text, hash)) => {
                    let pending = !hash.is_empty();
                    (text, hash, pending)
                }
                Err(err) => {
                    tracing::warn!(
                        client_id = %client.id(),
                        error = %err,
                        "reading the server rules failed"
                    );
                    client.close_connection();
                    return;
                }
            }
        } else {
            match rules.pending(client.user_id()).await {
                Ok(p) => (p.text, p.hash, p.pending),
                Err(err) => {
                    tracing::warn!(
                        client_id = %client.id(),
                        error = %err,
                        "reading the server rules failed"
                    );
                    client.close_connection();
                    return;
                }
            }
        };
        if !pending {
            return;
        }
        if self.set_session_rules_pending(client, true).await.is_err() {
            client.close_connection();
            return;
        }
        if let Err(err) = self
            .write_message(client, MSG_SERVER_RULES, &ServerRules { text, hash })
            .await
        {
            tracing::warn!(
                client_id = %client.id(),
                error = %err,
                "sending the server rules failed"
            );
        }
    }

    /// Handles `MsgServerRulesAccept` (`handleServerRulesAccept` in `handlers_rules.go`).
    pub async fn handle_server_rules_accept(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ServerRulesAccept>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed server_rules_accept: {err}"),
                    )
                    .await;
            }
        };
        if self.deps.authority.is_some()
            && let Err(err) = self.require_role_session(client)
        {
            return self.send_role_error(client, origin, err).await;
        }
        let Some(rules) = self.deps.rules.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "server rules unavailable",
                )
                .await;
        };
        let (text, hash) = match rules.text().await {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(
                    client_id = %client.id(),
                    error = %err,
                    "reading the server rules failed"
                );
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "server rules unavailable",
                    )
                    .await;
            }
        };
        if hash.is_empty() || msg.hash != hash {
            self.send_error_for(
                client,
                origin,
                ERR_CODE_MALFORMED,
                "the server rules changed since they were shown",
            )
            .await?;
            if let Err(err) = self
                .set_session_rules_pending(client, !hash.is_empty())
                .await
            {
                return self.send_role_error(client, origin, err).await;
            }
            return self
                .write_message(client, MSG_SERVER_RULES, &ServerRules { text, hash })
                .await;
        }
        if client.user_id() != 0
            && let Err(err) = rules.accept(client.user_id(), &msg.hash).await
        {
            tracing::warn!(
                client_id = %client.id(),
                error = %err,
                "recording the rules acceptance failed"
            );
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "recording the acceptance failed",
                )
                .await;
        }
        if let Err(err) = self.set_session_rules_pending(client, false).await {
            return self.send_role_error(client, origin, err).await;
        }
        self.write_message(client, MSG_SERVER_RULES, &ServerRules::default())
            .await
    }

    async fn set_session_rules_pending(
        &self,
        client: &Client,
        pending: bool,
    ) -> Result<(), AuthzError> {
        let _meta = self.role_metadata_mu.lock().await;
        let _action = client.lock_role_action().await;
        if self.deps.authority.is_some() {
            let _ = self.require_role_session(client)?;
        }
        client.set_rules_pending(pending);
        if pending && let Some(relay) = self.deps.relay.as_ref() {
            relay.authorize(&client.id(), false);
        }
        Ok(())
    }
}
