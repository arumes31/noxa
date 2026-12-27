//! Integration scope constants, validation, and stable ordering
//! (port of `internal/auth/integration_scopes.go`).

use crate::error::Error;

pub const SCOPE_SERVER_READ: &str = "server:read";
pub const SCOPE_SERVER_MANAGE: &str = "server:manage";
pub const SCOPE_ROLES_READ: &str = "roles:read";
pub const SCOPE_ROLES_MANAGE: &str = "roles:manage";
pub const SCOPE_CHANNELS_MANAGE: &str = "channels:manage";
pub const SCOPE_MEMBERS_VOICE: &str = "members:voice";
pub const SCOPE_MEMBERS_MOVE: &str = "members:move";
pub const SCOPE_MEMBERS_KICK: &str = "members:kick";
pub const SCOPE_MEMBERS_BAN: &str = "members:ban";
pub const SCOPE_DEVICES_MANAGE: &str = "devices:manage";
pub const SCOPE_AUDIT_READ: &str = "audit:read";
pub const SCOPE_COMPLAINTS: &str = "complaints:manage";
pub const SCOPE_EVENTS_READ: &str = "events:read";
pub const SCOPE_MESSAGES_MANAGE: &str = "messages:manage";

/// All 14 integration scopes in Go's exact stable order.
pub const INTEGRATION_SCOPES: [&str; 14] = [
    SCOPE_SERVER_READ,
    SCOPE_SERVER_MANAGE,
    SCOPE_ROLES_READ,
    SCOPE_ROLES_MANAGE,
    SCOPE_CHANNELS_MANAGE,
    SCOPE_MEMBERS_VOICE,
    SCOPE_MEMBERS_MOVE,
    SCOPE_MEMBERS_KICK,
    SCOPE_MEMBERS_BAN,
    SCOPE_DEVICES_MANAGE,
    SCOPE_AUDIT_READ,
    SCOPE_COMPLAINTS,
    SCOPE_EVENTS_READ,
    SCOPE_MESSAGES_MANAGE,
];

/// An integration account's current scope ceiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrationScopeState {
    pub unique_id: String,
    pub full: bool,
    pub scopes: Vec<String>,
}

/// Validates `scopes` and returns them in [`INTEGRATION_SCOPES`] order.
/// An empty list is valid and allows nothing.
pub fn normalize_integration_scopes<S: AsRef<str>>(scopes: &[S]) -> Result<Vec<String>, Error> {
    if scopes.len() > INTEGRATION_SCOPES.len() {
        return Err(Error::IntegrationScopeInvalid);
    }
    let mut seen = [false; 14];
    for scope in scopes {
        let s = scope.as_ref();
        let Some(pos) = INTEGRATION_SCOPES.iter().position(|&known| known == s) else {
            return Err(Error::IntegrationScopeInvalid);
        };
        if seen[pos] {
            return Err(Error::IntegrationScopeInvalid);
        }
        seen[pos] = true;
    }
    let mut out = Vec::with_capacity(scopes.len());
    for (idx, &known) in INTEGRATION_SCOPES.iter().enumerate() {
        if seen[idx] {
            out.push(known.to_owned());
        }
    }
    Ok(out)
}
