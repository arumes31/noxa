//! Offline user registration CLI for noXa (port of `cmd/adduser`).

use std::future::Future;
use std::io::{Read, Write};
use std::time::Duration;

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use ed25519_dalek::SigningKey;
use noxa_config::{GoDuration, parse_go_duration};
use noxa_gocompat_strconv::quote;
use noxa_store::{Store, acquire_role_process_lease};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::prelude::*;
use zeroize::Zeroizing;

/// Default migration timeout (`5m`), matching Go's `cmd/adduser`.
pub const DEFAULT_MIGRATION_TIMEOUT: GoDuration = GoDuration::from_mins(5);

/// Maximum password length in bytes, matching `auth.MaxPasswordBytes`.
pub const MAX_PASSWORD_BYTES: usize = 256;

/// Minimum password length for new registrations, matching `auth.minRegistrationPasswordBytes`.
pub const MIN_REGISTRATION_PASSWORD_BYTES: usize = 12;

/// Argon2id parameters matching `internal/auth/password.go`.
const ARGON_TIME: u32 = 3;
const ARGON_MEMORY_KIB: u32 = 64 * 1024;
const ARGON_THREADS: u32 = 4;
const ARGON_KEY_LEN: usize = 32;
const ARGON_SALT_LEN: usize = 16;
const ARGON2ID_VERSION: u32 = 19;

const LEASE_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Every known integration scope in Go's stable `auth.IntegrationScopes` order.
pub const INTEGRATION_SCOPES: [&str; 14] = [
    "server:read",
    "server:manage",
    "roles:read",
    "roles:manage",
    "channels:manage",
    "members:voice",
    "members:move",
    "members:kick",
    "members:ban",
    "devices:manage",
    "audit:read",
    "complaints:manage",
    "events:read",
    "messages:manage",
];

/// Parsed CLI flags for `noxa-adduser`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedArgs {
    Help,
    Run(AddUserOptions),
}

/// Flag values accepted by `noxa-adduser`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddUserOptions {
    pub nickname: String,
    pub password_stdin: bool,
    pub bot: bool,
    pub integration: bool,
    pub scope_list: String,
    pub db: String,
    pub migration_timeout: GoDuration,
}

/// Error returned by [`run_with_cancel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    /// Account with the same nickname or unique ID already exists (exit 0).
    UserExists,
    /// Any validation, database, or runtime failure (exit 1).
    Other(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UserExists => f.write_str("user already exists"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for RunError {}

fn parse_go_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

/// Parses `noxa-adduser` flags matching Go's `flag.CommandLine` syntax and
/// error wording.
pub fn parse_args(args: &[String]) -> Result<ParsedArgs, String> {
    let mut opts = AddUserOptions {
        nickname: String::new(),
        password_stdin: false,
        bot: false,
        integration: false,
        scope_list: String::new(),
        db: String::new(),
        migration_timeout: DEFAULT_MIGRATION_TIMEOUT,
    };
    let mut i = 0usize;

    while i < args.len() {
        let arg = &args[i];
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        if arg == "--" {
            break;
        }
        let stripped = arg.strip_prefix("--").unwrap_or(&arg[1..]);
        if stripped.is_empty() || stripped.starts_with('-') || stripped.starts_with('=') {
            return Err(format!("bad flag syntax: {arg}"));
        }
        let (name, inline_val) = match stripped.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (stripped, None),
        };
        match name {
            "h" | "help" => return Ok(ParsedArgs::Help),
            "password-stdin" | "bot" | "integration" => {
                let parsed = match inline_val {
                    None => true,
                    Some(v) => parse_go_bool(v).ok_or_else(|| {
                        format!(
                            "invalid boolean value {} for -{name}: parse error",
                            quote(v.as_bytes())
                        )
                    })?,
                };
                match name {
                    "password-stdin" => opts.password_stdin = parsed,
                    "bot" => opts.bot = parsed,
                    "integration" => opts.integration = parsed,
                    _ => unreachable!(),
                }
                i += 1;
            }
            "nickname" | "integration-scopes" | "db" => {
                let val = if let Some(v) = inline_val {
                    i += 1;
                    v.to_owned()
                } else if i + 1 < args.len() {
                    let v = args[i + 1].clone();
                    i += 2;
                    v
                } else {
                    return Err(format!("flag needs an argument: -{name}"));
                };
                match name {
                    "nickname" => opts.nickname = val,
                    "integration-scopes" => opts.scope_list = val,
                    "db" => opts.db = val,
                    _ => unreachable!(),
                }
            }
            "migration-timeout" => {
                let raw = if let Some(v) = inline_val {
                    i += 1;
                    v.to_owned()
                } else if i + 1 < args.len() {
                    let v = args[i + 1].clone();
                    i += 2;
                    v
                } else {
                    return Err("flag needs an argument: -migration-timeout".to_owned());
                };
                opts.migration_timeout = parse_go_duration(&raw).map_err(|_| {
                    format!(
                        "invalid value {} for flag -migration-timeout: parse error",
                        quote(raw.as_bytes())
                    )
                })?;
            }
            _ => return Err(format!("flag provided but not defined: -{name}")),
        }
    }

    Ok(ParsedArgs::Run(opts))
}

/// Usage text matching Go's `flag.Usage` for `cmd/adduser`.
#[must_use]
pub fn usage(program: &str) -> String {
    format!(
        concat!(
            "Usage of {program}:\n",
            "  -bot\n    \tmark an account as a bot (identity only; grants no permissions)\n",
            "  -db string\n    \tdatabase DSN (default: NOXA_DATABASE_URL; required when unset)\n",
            "  -integration\n    \tallow role-mode integration login (grants no permissions)\n",
            "  -integration-scopes string\n    \tcomma-separated integration scope ceiling, e.g. messages:manage,events:read (default: no ceiling)\n",
            "  -migration-timeout duration\n    \tmaximum time to wait for the migration lock and apply migrations (default 5m0s)\n",
            "  -nickname string\n    \tuser nickname (required)\n",
            "  -password-stdin\n    \tread one password line from standard input (required)\n",
        ),
        program = program
    )
}

/// Resolves the database DSN from explicit `-db` flag or `NOXA_DATABASE_URL`.
pub fn database_dsn(explicit: &str, env: impl Fn(&str) -> String) -> Result<String, String> {
    if !explicit.is_empty() {
        return Ok(explicit.to_owned());
    }
    let from_env = env("NOXA_DATABASE_URL");
    if !from_env.is_empty() {
        return Ok(from_env);
    }
    Err("database DSN is required: set -db or NOXA_DATABASE_URL".to_owned())
}

/// Reads a single password line from `input` without ever including the input
/// in error messages. Permits one optional trailing `\r\n` or `\n` and
/// preserves leading/trailing spaces as password data.
pub fn read_password(input: impl Read) -> Result<Zeroizing<String>, String> {
    let mut raw = Zeroizing::new(Vec::new());
    input
        .take((MAX_PASSWORD_BYTES + 3) as u64)
        .read_to_end(&mut raw)
        .map_err(|_| "reading password from stdin failed".to_owned())?;
    let s = std::str::from_utf8(&raw).map_err(|_| {
        "password must be one non-empty line within the supported length".to_owned()
    })?;
    let trimmed = s.strip_suffix('\n').unwrap_or(s);
    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
    if trimmed.is_empty() || trimmed.len() > MAX_PASSWORD_BYTES || trimmed.contains(['\r', '\n']) {
        return Err("password must be one non-empty line within the supported length".to_owned());
    }
    Ok(Zeroizing::new(trimmed.to_owned()))
}

/// Validates and normalizes `-integration-scopes` into Go's stable
/// [`INTEGRATION_SCOPES`] order. Returns `Ok(None)` when unset (no ceiling).
pub fn parse_scopes(list: &str, integration: bool) -> Result<Option<Vec<String>>, String> {
    if list.trim().is_empty() {
        return Ok(None);
    }
    if !integration {
        return Err("-integration-scopes requires -integration".to_owned());
    }
    let raw: Vec<&str> = list.split(',').map(str::trim).collect();
    normalize_integration_scopes(&raw).map(Some).map_err(|_| {
        format!(
            "invalid -integration-scopes (known: {})",
            INTEGRATION_SCOPES.join(",")
        )
    })
}

/// Validates scopes and returns them in the stable [`INTEGRATION_SCOPES`] order.
pub fn normalize_integration_scopes(scopes: &[&str]) -> Result<Vec<String>, &'static str> {
    if scopes.len() > INTEGRATION_SCOPES.len() {
        return Err("invalid integration scope");
    }
    let mut seen = [false; 14];
    for &scope in scopes {
        let Some(pos) = INTEGRATION_SCOPES.iter().position(|&known| known == scope) else {
            return Err("invalid integration scope");
        };
        if seen[pos] {
            return Err("invalid integration scope");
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

/// Validates registration password length (`12..=256` bytes).
pub fn validate_registration_password(password: &str) -> Result<(), String> {
    if password.len() < MIN_REGISTRATION_PASSWORD_BYTES {
        return Err("password must be at least 12 bytes".to_owned());
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err("password exceeds maximum length".to_owned());
    }
    Ok(())
}

/// Generates a fresh Ed25519 identity public key PEM and its double-base64
/// SHA-256 unique ID, matching `internal/auth/identity.go` byte-for-byte.
pub fn generate_identity() -> Result<(String, String), String> {
    let mut seed = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *seed).map_err(|e| format!("generating identity key pair: {e}"))?;
    let signing = SigningKey::from_bytes(&seed);
    let pub_bytes = signing.verifying_key().to_bytes();
    let pub_pem = format!(
        "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
        BASE64_STANDARD.encode(pub_bytes)
    );
    let unique_id = unique_id_from_raw_public_key(&pub_bytes);
    Ok((pub_pem, unique_id))
}

/// Derives the TeamSpeak-style double-base64 SHA-256 unique ID from a raw
/// 32-byte Ed25519 public key.
#[must_use]
pub fn unique_id_from_raw_public_key(pub_bytes: &[u8; 32]) -> String {
    let digest = Sha256::digest(pub_bytes);
    let first = BASE64_STANDARD.encode(digest);
    BASE64_STANDARD.encode(first.as_bytes())
}

/// Derives an Argon2id password hash matching `internal/auth/password.go`
/// (`argon2id$v=19$m=65536,t=3,p=4$<b64 salt>$<b64 hash>`).
pub fn hash_password(password: &str) -> Result<String, String> {
    if password.is_empty() {
        return Err("password must not be empty".to_owned());
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err("password exceeds maximum length".to_owned());
    }
    let mut salt = [0u8; ARGON_SALT_LEN];
    getrandom::fill(&mut salt).map_err(|e| format!("generating salt: {e}"))?;
    hash_password_with_salt(password, &salt)
}

/// Deterministic helper computing the encoded Argon2id hash with an explicit salt.
pub fn hash_password_with_salt(password: &str, salt: &[u8]) -> Result<String, String> {
    let params = Params::new(
        ARGON_MEMORY_KIB,
        ARGON_TIME,
        ARGON_THREADS,
        Some(ARGON_KEY_LEN),
    )
    .map_err(|e| format!("configuring argon2id: {e}"))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut hash = Zeroizing::new([0u8; ARGON_KEY_LEN]);
    argon2
        .hash_password_into(password.as_bytes(), salt, &mut *hash)
        .map_err(|e| format!("hashing password: {e}"))?;
    Ok(format!(
        "argon2id$v={ARGON2ID_VERSION}$m={ARGON_MEMORY_KIB},t={ARGON_TIME},p={ARGON_THREADS}${}${}",
        BASE64_STANDARD.encode(salt),
        BASE64_STANDARD.encode(*hash),
    ))
}

/// Runs the full offline `adduser` workflow against PostgreSQL.
#[expect(clippy::too_many_arguments)]
pub async fn run_with_cancel(
    nickname: &str,
    password: &str,
    bot: bool,
    integration: bool,
    scopes: Option<&[String]>,
    explicit_dsn: &str,
    migration_timeout: GoDuration,
    env: impl Fn(&str) -> String,
    out: &mut dyn Write,
    cancel: watch::Receiver<bool>,
) -> Result<String, RunError> {
    if migration_timeout.as_nanos() <= 0 {
        return Err(RunError::Other(format!(
            "migration timeout must be positive, got {migration_timeout}"
        )));
    }
    let migration_timeout_std = migration_timeout.to_std_duration().ok_or_else(|| {
        RunError::Other(format!(
            "migration timeout must be positive, got {migration_timeout}"
        ))
    })?;
    let dsn = database_dsn(explicit_dsn, env).map_err(RunError::Other)?;

    let log_cfg =
        noxa_logging::new(false, "info").map_err(|e| RunError::Other(format!("logger: {e}")))?;
    let subscriber = tracing_subscriber::registry()
        .with(log_cfg.level_filter())
        .with(log_cfg.layer(std::io::stderr()));

    let unique_id = register_in_database(
        &dsn,
        nickname,
        password,
        bot,
        integration,
        scopes,
        migration_timeout_std,
        cancel,
    )
    .with_subscriber(subscriber)
    .await?;

    let _ = writeln!(
        out,
        "registered user {}\nunique_id: {unique_id}\nbot: {bot}\nintegration: {integration}",
        quote(nickname.as_bytes())
    );
    Ok(unique_id)
}

#[expect(clippy::too_many_arguments)]
async fn register_in_database(
    dsn: &str,
    nickname: &str,
    password: &str,
    bot: bool,
    integration: bool,
    scopes: Option<&[String]>,
    migration_timeout: Duration,
    mut cancel: watch::Receiver<bool>,
) -> Result<String, RunError> {
    let lease = race_cancel(
        &mut cancel,
        async {
            acquire_role_process_lease(dsn)
                .await
                .map_err(|e| RunError::Other(format!("acquiring offline role process lease: {e}")))
        },
        "acquiring offline role process lease: context canceled",
    )
    .await?;

    let work_res: Result<String, RunError> = async {
        let store = race_cancel(
            &mut cancel,
            async {
                Store::new(dsn, 5, 1, Duration::from_secs(60))
                    .await
                    .map_err(|e| RunError::Other(format!("opening store: {e}")))
            },
            "opening store: context canceled",
        )
        .await?;

        let inner: Result<String, RunError> = async {
            race_cancel(
                &mut cancel,
                async {
                    tokio::time::timeout(migration_timeout, async {
                        store
                            .ensure_fresh_install()
                            .await
                            .map_err(|e| RunError::Other(format!("running migrations: {e}")))?;
                        store
                            .migrate_context(migration_timeout)
                            .await
                            .map_err(|e| RunError::Other(format!("running migrations: {e}")))?;
                        Ok(())
                    })
                    .await
                    .map_err(|_| {
                        RunError::Other("running migrations: context deadline exceeded".to_owned())
                    })?
                },
                "running migrations: context canceled",
            )
            .await?;

            race_cancel(
                &mut cancel,
                async {
                    tokio::time::timeout(REGISTRATION_TIMEOUT, async {
                        lease.check().await.map_err(|e| {
                            RunError::Other(format!(
                                "checking offline role process lease before registration: {e}"
                            ))
                        })?;

                        validate_registration_password(password).map_err(RunError::Other)?;
                        let (pub_pem, unique_id) = generate_identity().map_err(RunError::Other)?;
                        let password_owned = Zeroizing::new(password.to_owned());
                        let hash =
                            tokio::task::spawn_blocking(move || hash_password(&password_owned))
                                .await
                                .map_err(|e| RunError::Other(format!("hashing password: {e}")))?
                                .map_err(|e| RunError::Other(format!("hashing password: {e}")))?;

                        match store
                            .register_user_with_flags(
                                &unique_id,
                                nickname,
                                &hash,
                                &pub_pem,
                                bot,
                                integration,
                                scopes,
                            )
                            .await
                        {
                            Ok(_) => {}
                            Err(err) if err.is_unique_violation() => {
                                return Err(RunError::UserExists);
                            }
                            Err(err) => {
                                return Err(RunError::Other(format!("inserting user: {err}")));
                            }
                        }

                        tracing::info!(
                            unique_id = %unique_id,
                            nickname = %nickname,
                            "user registered"
                        );

                        lease.check().await.map_err(|e| {
                            RunError::Other(format!(
                                "checking offline role process lease after registration: {e}"
                            ))
                        })?;
                        Ok(unique_id)
                    })
                    .await
                    .map_err(|_| {
                        RunError::Other("registering user: context deadline exceeded".to_owned())
                    })?
                },
                "registering user: context canceled",
            )
            .await
        }
        .await;

        store.close();
        inner
    }
    .await;

    let close_res = tokio::time::timeout(LEASE_CLOSE_TIMEOUT, lease.close())
        .await
        .map_err(|_| {
            RunError::Other(
                "releasing offline role process lease: context deadline exceeded".to_owned(),
            )
        })
        .and_then(|res| res.map_err(|e| RunError::Other(e.to_string())));

    match (work_res, close_res) {
        (Ok(uid), Ok(())) => Ok(uid),
        (Err(e), Ok(())) => Err(e),
        (Ok(_), Err(e)) => Err(e),
        (Err(RunError::UserExists), Err(e)) => Err(e),
        (Err(RunError::Other(a)), Err(RunError::Other(b))) => {
            Err(RunError::Other(format!("{a}\n{b}")))
        }
        (Err(e), Err(_)) => Err(e),
    }
}

async fn wait_for_cancel(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    while cancel.changed().await.is_ok() {
        if *cancel.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

async fn race_cancel<T>(
    cancel: &mut watch::Receiver<bool>,
    fut: impl Future<Output = Result<T, RunError>>,
    cancel_msg: &str,
) -> Result<T, RunError> {
    if *cancel.borrow() {
        return Err(RunError::Other(cancel_msg.to_owned()));
    }
    tokio::select! {
        biased;
        () = wait_for_cancel(cancel) => Err(RunError::Other(cancel_msg.to_owned())),
        res = fut => res,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>(_: &T) {}

    #[test]
    fn register_future_is_send() {
        let (_tx, rx) = watch::channel(false);
        let fut = register_in_database(
            "postgres://unused",
            "alice",
            "strong-password",
            false,
            false,
            None,
            Duration::from_secs(5),
            rx,
        );
        assert_send(&fut);
    }

    #[test]
    fn database_dsn_precedence_and_required() {
        assert_eq!(
            database_dsn("postgres://explicit", |_| "postgres://env".into()).unwrap(),
            "postgres://explicit"
        );
        assert_eq!(
            database_dsn("", |_| "postgres://env".into()).unwrap(),
            "postgres://env"
        );
        let err = database_dsn("", |_| String::new()).unwrap_err();
        assert!(err.contains("NOXA_DATABASE_URL"));
    }

    #[test]
    fn read_password_preserves_spaces_and_rejects_excess() {
        for input in [
            " strong secret ",
            " strong secret \n",
            " strong secret \r\n",
        ] {
            let got = read_password(input.as_bytes()).unwrap();
            assert_eq!(got.as_str(), " strong secret ");
        }
        let too_long = "x".repeat(MAX_PASSWORD_BYTES + 1);
        for bad in ["", "\n", "first\nsecond", too_long.as_str()] {
            assert!(read_password(bad.as_bytes()).is_err(), "accepted {bad:?}");
        }
        assert!(read_password(&b"bad\xffpass\n"[..]).is_err());
        let exact = format!("{}\r\n", "x".repeat(MAX_PASSWORD_BYTES));
        assert!(read_password(exact.as_bytes()).is_ok());
    }

    #[test]
    fn parse_scopes_normalizes_and_validates() {
        assert_eq!(parse_scopes("", false).unwrap(), None);
        let got = parse_scopes(" events:read , messages:manage", true)
            .unwrap()
            .unwrap();
        assert_eq!(got, vec!["events:read", "messages:manage"]);
        assert!(parse_scopes("events:read", false).is_err());
        assert!(parse_scopes("events:read,bogus", true).is_err());
        assert!(parse_scopes("events:read,events:read", true).is_err());
    }
}
