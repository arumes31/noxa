//! Authentication primitives, Argon2id password hashing, Ed25519 identity
//! challenge-response, integration principals & scope ceilings, bounded login
//! failure rate limiting, and PostgreSQL-backed [`AuthService`] (port of
//! `internal/auth`).

mod error;
mod identity;
mod integration;
mod integration_scopes;
mod limiter;
mod password;
mod service;
mod source;

pub use error::Error;
pub use identity::{
    DUMMY_CHALLENGE_PUBLIC_KEY, LOGIN_CHALLENGE_DOMAIN, LOGIN_CHALLENGE_SIZE, canonical_public_key,
    generate_challenge, generate_identity_key_pair, load_private_key, load_public_key,
    login_challenge_message, sign_challenge, sign_login_challenge, unique_id_from_public_key,
    verify_challenge, verify_login_challenge,
};
pub use integration::{IntegrationPrincipal, same_ban_ip};
pub use integration_scopes::{
    INTEGRATION_SCOPES, IntegrationScopeState, SCOPE_AUDIT_READ, SCOPE_CHANNELS_MANAGE,
    SCOPE_COMPLAINTS, SCOPE_DEVICES_MANAGE, SCOPE_EVENTS_READ, SCOPE_MEMBERS_BAN,
    SCOPE_MEMBERS_KICK, SCOPE_MEMBERS_MOVE, SCOPE_MEMBERS_VOICE, SCOPE_MESSAGES_MANAGE,
    SCOPE_ROLES_MANAGE, SCOPE_ROLES_READ, SCOPE_SERVER_MANAGE, SCOPE_SERVER_READ,
    normalize_integration_scopes,
};
pub use limiter::{
    DEFAULT_LOGIN_FAILURE_LOCKOUT, DEFAULT_LOGIN_FAILURE_MAX_CONCURRENT_KDF,
    DEFAULT_LOGIN_FAILURE_MAX_ENTRIES, DEFAULT_LOGIN_FAILURE_MAX_FAILURES,
    DEFAULT_LOGIN_FAILURE_TTL, KdfPermit, LoginAttempt, LoginFailureLimiter,
    LoginFailureLimiterConfig, ReserveOutcome, account_password_scope, login_failure_scope,
};
pub use password::{
    ARGON_KEY_LEN, ARGON_MAX_ENCODED_LENGTH, ARGON_MAX_HASH_LENGTH, ARGON_MAX_MEMORY,
    ARGON_MAX_SALT_LENGTH, ARGON_MAX_THREADS, ARGON_MAX_TIME, ARGON_MEMORY, ARGON_SALT_LEN,
    ARGON_THREADS, ARGON_TIME, ARGON2ID_VERSION, ArgonParams, MAX_PASSWORD_BYTES, ParsedHash,
    dummy_password_hash, generate_salt, hash_password, hash_password_with_params,
    parse_encoded_hash, verify_password,
};
pub use service::{
    AuthService, Ban, ChallengeVerifier, MIN_REGISTRATION_PASSWORD_BYTES, PasswordVerifier, User,
    validate_registration_password,
};
pub use source::{host_only, source_address_key};
