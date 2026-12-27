//! Offline PostgreSQL migration and `audit_log` partition maintenance CLI
//! (port of `cmd/migrate`).

use std::time::Duration;

use noxa_config::{GoDuration, parse_go_duration};
use noxa_gocompat_strconv::quote;
use noxa_store::{Store, acquire_role_process_lease};
use time::OffsetDateTime;
use tracing_subscriber::prelude::*;

/// Default migration timeout (`5m`), matching Go's `cmd/migrate`.
pub const DEFAULT_TIMEOUT: GoDuration = GoDuration::from_mins(5);

/// Result of parsing `cmd/migrate` CLI flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedArgs {
    Run { timeout: GoDuration },
    Help,
}

/// Parses `noxa-migrate` flags (`-timeout`, `-h`/`-help`), matching Go's
/// `flag.FlagSet` syntax and error wording.
pub fn parse_args(args: &[String]) -> Result<ParsedArgs, String> {
    let mut timeout = DEFAULT_TIMEOUT;
    let mut i = 0usize;

    while i < args.len() {
        let arg = &args[i];
        if !arg.starts_with('-') || arg == "-" {
            // Go's flag.FlagSet stops parsing flags at the first positional argument.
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
            "timeout" => {
                let raw = if let Some(v) = inline_val {
                    i += 1;
                    v.to_owned()
                } else if i + 1 < args.len() {
                    let v = args[i + 1].clone();
                    i += 2;
                    v
                } else {
                    return Err("flag needs an argument: -timeout".to_owned());
                };
                timeout = parse_go_duration(&raw).map_err(|_| {
                    format!(
                        "invalid value {} for flag -timeout: parse error",
                        quote(raw.as_bytes())
                    )
                })?;
            }
            _ => return Err(format!("flag provided but not defined: -{name}")),
        }
    }

    Ok(ParsedArgs::Run { timeout })
}

/// Usage text matching Go's `flag.Usage` for `cmd/migrate`.
#[must_use]
pub fn usage(program: &str) -> String {
    format!(
        "Usage of {program}:\n  -timeout duration\n    \tmaximum time to wait for the migration lock and apply migrations (default 5m0s)\n"
    )
}

/// Executes the full offline migration workflow:
/// 1. Validates `timeout > 0`.
/// 2. Loads configuration (`noxa_config::load`) and initializes JSON logging.
/// 3. Acquires the exclusive `roles-v1` offline process lease.
/// 4. Opens the PostgreSQL store pool.
/// 5. Checks the lease, claims/verifies fresh install, runs all embedded
///    migrations, and re-checks the lease within `timeout`.
/// 6. Maintains `audit_log` monthly partitions and applies partition retention
///    within `timeout`.
/// 7. Closes the store and releases the process lease, joining any close error.
pub async fn run(timeout: GoDuration) -> Result<(), String> {
    if timeout.as_nanos() <= 0 {
        return Err(format!("migration timeout must be positive, got {timeout}"));
    }
    let timeout_std = timeout
        .to_std_duration()
        .ok_or_else(|| format!("migration timeout must be positive, got {timeout}"))?;

    let cfg = noxa_config::load().map_err(|e| format!("loading config: {e}"))?;
    let log_cfg = noxa_logging::new(cfg.dev_mode, &cfg.log_level)
        .map_err(|e| format!("initializing logger: {e}"))?;

    let subscriber = tracing_subscriber::registry()
        .with(log_cfg.level_filter())
        .with(log_cfg.layer(std::io::stderr()));
    let _guard = tracing::subscriber::set_default(subscriber);

    run_with_config(&cfg, timeout_std).await
}

/// Executes the migration workflow using an already-loaded [`noxa_config::Config`].
pub async fn run_with_config(cfg: &noxa_config::Config, timeout: Duration) -> Result<(), String> {
    tracing::info!(
        database_url = %cfg.redacted_database_url(),
        "initializing fresh-version schema"
    );

    let lease = acquire_role_process_lease(&cfg.database_url)
        .await
        .map_err(|e| format!("acquiring offline role process lease: {e}"))?;

    let max_open = usize::try_from(cfg.db_max_open_conns.max(0)).unwrap_or(0);
    let max_idle = usize::try_from(cfg.db_max_idle_conns.max(0)).unwrap_or(0);
    let conn_max_lifetime = cfg
        .db_conn_max_lifetime
        .to_std_duration()
        .unwrap_or(Duration::ZERO);

    let work_res: Result<(), String> = async {
        let store = Store::new(&cfg.database_url, max_open, max_idle, conn_max_lifetime)
            .await
            .map_err(|e| format!("opening store: {e}"))?;

        let inner: Result<(), String> = async {
            let migration_res: Result<(), String> = tokio::time::timeout(timeout, async {
                lease.check().await.map_err(|e| {
                    format!("checking offline role process lease before migration: {e}")
                })?;
                store
                    .ensure_fresh_install()
                    .await
                    .map_err(|e| format!("applying migrations: {e}"))?;
                store
                    .migrate()
                    .await
                    .map_err(|e| format!("applying migrations: {e}"))?;
                lease
                    .check()
                    .await
                    .map_err(|e| format!("applying migrations: {e}"))?;
                Ok(())
            })
            .await
            .map_err(|_| "applying migrations: context deadline exceeded".to_owned())?;
            migration_res?;

            let retention = i32::try_from(cfg.audit_partition_retention_months).unwrap_or(i32::MAX);
            let report = tokio::time::timeout(
                timeout,
                store.maintain_audit_partitions(OffsetDateTime::now_utc(), retention),
            )
            .await
            .map_err(|_| "maintaining audit_log partitions: context deadline exceeded".to_owned())?
            .map_err(|e| format!("maintaining audit_log partitions: {e}"))?;

            tracing::info!(
                created = ?report.created,
                moved_rows = report.moved_rows,
                dropped = ?report.dropped,
                dropped_rows = report.dropped_rows,
                "audit_log partitions maintained"
            );
            tracing::info!("fresh-version schema ready");
            Ok(())
        }
        .await;

        store.close();
        inner
    }
    .await;

    let close_res = lease.close().await.map_err(|e| e.to_string());
    match (work_res, close_res) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(e), Ok(())) => Err(e),
        (Ok(()), Err(e)) => Err(e),
        (Err(a), Err(b)) => Err(format!("{a}\n{b}")),
    }
}
