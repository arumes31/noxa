//! Client minimum version enforcement (`client_minimum.go`) and
//! authorization model negotiation (`authorization_model.go`).

use noxa_netproto::{AUTHORIZATION_MODEL_ROLES_V1, AuthResponse, MSG_AUTH_RESPONSE};
use noxa_version::{ClientMinimum, client_recommended};

use crate::hub::{Client, DispatchError, TcpServer};

/// Formats the rejection reason for a client that cannot produce the
/// server-bound login proof, matching Go's `boundLoginRejection`.
#[must_use]
pub fn bound_login_rejection_for(client_version: &str, server_short: &str) -> String {
    let installed = if client_version.is_empty() {
        "unknown"
    } else {
        client_version
    };
    format!(
        "client version rejected: installed {installed}; required >={server_short}; update noXa to connect"
    )
}

/// Formats the rejection reason against the default unstamped server version
/// (`noxa_version::Metadata::default().short()`).
#[must_use]
pub fn bound_login_rejection(client_version: &str) -> String {
    bound_login_rejection_for(client_version, &noxa_version::Metadata::default().short())
}

impl TcpServer {
    /// Resolves the configured `client_min_version` against the server version.
    pub fn client_minimum_policy(&self) -> Result<ClientMinimum, noxa_version::Error> {
        let minimum = {
            let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
            if cfg.client_min_version.is_empty() {
                "0.0.0".to_string()
            } else {
                cfg.client_min_version.clone()
            }
        };
        ClientMinimum::new(&minimum, &self.server_short_version())
    }

    /// Returns a human-readable rejection reason, or `""` when allowed.
    #[must_use]
    pub fn client_version_rejection(&self, client_version: &str) -> String {
        match self.client_minimum_policy() {
            Ok(policy) => policy.rejection(client_version),
            Err(_) => {
                "client version policy unavailable; contact the server administrator".to_string()
            }
        }
    }

    /// Populates `client_min_version` and `client_recommended_version` on an
    /// `AuthResponse`.
    pub fn announce_client_versions(&self, resp: &mut AuthResponse) {
        if let Ok(policy) = self.client_minimum_policy() {
            resp.client_min_version = policy.required().to_string();
        }
        let configured = {
            let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
            cfg.client_recommended_version.clone()
        };
        let short = self.server_short_version();
        if let Ok(recommended) = client_recommended(&configured, &short) {
            resp.client_recommended_version = recommended.to_string();
        }
    }

    /// Invalidates any pending challenge and replies with an `AuthResponse`
    /// carrying the version rejection reason.
    pub async fn reject_client_version(
        &self,
        client: &Client,
        reason: String,
    ) -> Result<(), DispatchError> {
        client.begin_authorization_negotiation("");
        let mut resp = AuthResponse {
            authorization_model: self.required_authorization_model().to_string(),
            reason,
            ..Default::default()
        };
        self.announce_client_versions(&mut resp);
        self.write_message(client, MSG_AUTH_RESPONSE, &resp).await
    }

    /// Returns the required authorization model (`"roles-v1"` when a role
    /// authority is installed, `""` otherwise).
    #[must_use]
    pub fn required_authorization_model(&self) -> &'static str {
        if self.deps.authority.is_some() {
            AUTHORIZATION_MODEL_ROLES_V1
        } else {
            ""
        }
    }

    /// Negotiates the authorization model for a new authentication attempt.
    /// Always clears any previous negotiation and pending challenge first.
    pub fn negotiate_authorization(&self, client: &Client, models: &[String]) -> bool {
        client.begin_authorization_negotiation("");
        let required = self.required_authorization_model();
        if required.is_empty() {
            return true;
        }
        if models.len() > 8 || !models.iter().any(|m| m == required) {
            return false;
        }
        client.begin_authorization_negotiation(required);
        true
    }

    /// Rejects a client that does not support the required authorization model.
    pub async fn reject_authorization_model(&self, client: &Client) -> Result<(), DispatchError> {
        self.write_message(
            client,
            MSG_AUTH_RESPONSE,
            &AuthResponse {
                authorization_model: self.required_authorization_model().to_string(),
                reason: "unsupported authorization model; upgrade your noXa client".to_string(),
                ..Default::default()
            },
        )
        .await
    }
}
