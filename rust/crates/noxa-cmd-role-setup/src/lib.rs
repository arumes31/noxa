//! Offline `roles-v1` database inspection and explicit activation CLI
//! (port of `cmd/role-setup`).

use std::future::Future;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use noxa_chatcrypto::load_kek_ring;
use noxa_config::{GoDuration, parse_go_duration};
use noxa_store::{Error as StoreError, RoleSetupReport, Store, acquire_role_process_lease};
use tokio::sync::watch;
use zeroize::Zeroizing;

/// Default inspection/activation query timeout (`10s`).
pub const DEFAULT_QUERY_TIMEOUT: GoDuration = GoDuration::from_secs(10);

/// Default chat master KEK ring path when `NOXA_CHAT_MASTER_KEY_FILE` is unset.
pub const DEFAULT_CHAT_MASTER_KEY_FILE: &str = "./data/keys/chat_master.key";

/// Exact phrase required with `-activate -confirm`.
pub const ACTIVATION_CONFIRMATION: &str = "ACTIVATE-ROLES-V1";

const LEASE_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Exact usage text printed to stdout for `-h` / `-help`.
pub const USAGE_TEXT: &str = concat!(
    "Usage: role-setup -owner-uid <unique-id> [-query-timeout 10s]\n",
    "       role-setup -owner-uid <unique-id> -activate -confirm ACTIVATE-ROLES-V1 [-chat-master-key-file path]\n",
    "Database: NOXA_DATABASE_URL. Inspection is read-only. Activation requires the server to be stopped,\n",
    "rotates current scope keys and cannot be repeated. The schema migration removes legacy authority data.",
);

/// Narrow error category projected to operator diagnostics without ever
/// exposing raw driver errors, DSNs, SQL values, or credential material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError {
    OwnerNotFound,
    SchemaUnavailable,
    FreshDatabaseRequired,
    AlreadyActive,
    NotReady,
    ProcessBusy,
    DeadlineExceeded,
    Canceled,
    Other(String),
}

impl CommandError {
    /// Exact narrow diagnostic line (without the `"role-setup: "` prefix).
    #[must_use]
    pub fn diagnostic(&self) -> &'static str {
        match self {
            Self::OwnerNotFound => {
                "selected owner unique ID was not found; nickname fallback is not supported"
            }
            Self::SchemaUnavailable => {
                "fresh-version schema is unavailable; initialize the empty database first"
            }
            Self::FreshDatabaseRequired => "roles-v1 requires a fresh PostgreSQL database",
            Self::AlreadyActive => "roles-v1 is already active; repeated activation is refused",
            Self::NotReady => {
                "prepared policy is not a clean closed baseline; inspect and repair it before activation"
            }
            Self::ProcessBusy => {
                "another roles-v1 server or operator command is using this database; stop it before activation"
            }
            Self::DeadlineExceeded => "inspection query deadline exceeded",
            Self::Canceled => "inspection canceled",
            Self::Other(_) => {
                "database inspection failed; verify connectivity, schema and read permissions"
            }
        }
    }

    #[must_use]
    pub fn from_store(err: StoreError) -> Self {
        if err.is_role_setup_owner_not_found() {
            Self::OwnerNotFound
        } else if err.is_role_setup_schema_unavailable() {
            Self::SchemaUnavailable
        } else if err.is_fresh_database_required() {
            Self::FreshDatabaseRequired
        } else if err.is_role_setup_already_active() {
            Self::AlreadyActive
        } else if err.is_role_setup_not_ready() {
            Self::NotReady
        } else if err.is_role_process_busy() {
            Self::ProcessBusy
        } else if err.is_deadline_exceeded() {
            Self::DeadlineExceeded
        } else {
            Self::Other(err.to_string())
        }
    }

    /// Precedence matching Go's `errors.Join` + diagnostic `switch` order.
    fn precedence(&self) -> u8 {
        match self {
            Self::OwnerNotFound => 0,
            Self::SchemaUnavailable => 1,
            Self::FreshDatabaseRequired => 2,
            Self::AlreadyActive => 3,
            Self::NotReady => 4,
            Self::ProcessBusy => 5,
            Self::DeadlineExceeded => 6,
            Self::Canceled => 7,
            Self::Other(_) => 8,
        }
    }
}

fn merge_cleanup_result(
    work_res: Result<RoleSetupReport, CommandError>,
    close_res: Result<(), CommandError>,
) -> Result<RoleSetupReport, CommandError> {
    match (work_res, close_res) {
        (Ok(report), Ok(())) => Ok(report),
        (Ok(_), Err(close_err)) => Err(close_err),
        (Err(work_err), Ok(())) => Err(work_err),
        (Err(work_err), Err(close_err)) => {
            if close_err.precedence() < work_err.precedence() {
                Err(close_err)
            } else {
                Err(work_err)
            }
        }
    }
}

/// Parsed CLI options for `role-setup`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedArgs {
    Help,
    Run {
        owner_uid: String,
        query_timeout: GoDuration,
        activate: bool,
        confirm: String,
        chat_master_key_file: String,
        positional: Vec<String>,
    },
}

fn parse_go_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

/// Parses `role-setup` CLI flags matching Go's `flag.FlagSet` (`ContinueOnError`).
pub fn parse_args(args: &[String], env: &dyn Fn(&str) -> String) -> Result<ParsedArgs, String> {
    let mut owner_uid = String::new();
    let mut query_timeout = DEFAULT_QUERY_TIMEOUT;
    let mut activate = false;
    let mut confirm = String::new();
    let env_key_file = env("NOXA_CHAT_MASTER_KEY_FILE");
    let mut chat_master_key_file = if !env_key_file.trim().is_empty() {
        env_key_file.trim().to_owned()
    } else {
        DEFAULT_CHAT_MASTER_KEY_FILE.to_owned()
    };
    let mut positional = Vec::new();
    let mut i = 0usize;

    while i < args.len() {
        let arg = &args[i];
        if !arg.starts_with('-') || arg == "-" {
            positional.extend_from_slice(&args[i..]);
            break;
        }
        if arg == "--" {
            positional.extend_from_slice(&args[i + 1..]);
            break;
        }
        let stripped = arg.strip_prefix("--").unwrap_or(&arg[1..]);
        if stripped.is_empty() || stripped.starts_with('-') || stripped.starts_with('=') {
            return Err("invalid flag syntax".to_owned());
        }
        let (name, inline_val) = match stripped.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (stripped, None),
        };
        match name {
            "h" | "help" => return Ok(ParsedArgs::Help),
            "activate" => {
                activate = match inline_val {
                    None => true,
                    Some(v) => parse_go_bool(v).ok_or_else(|| "invalid boolean flag".to_owned())?,
                };
                i += 1;
            }
            "owner-uid" | "confirm" | "chat-master-key-file" => {
                let val = if let Some(v) = inline_val {
                    i += 1;
                    v.to_owned()
                } else if i + 1 < args.len() {
                    let v = args[i + 1].clone();
                    i += 2;
                    v
                } else {
                    return Err("flag needs an argument".to_owned());
                };
                match name {
                    "owner-uid" => owner_uid = val,
                    "confirm" => confirm = val,
                    "chat-master-key-file" => chat_master_key_file = val,
                    _ => unreachable!(),
                }
            }
            "query-timeout" => {
                let raw = if let Some(v) = inline_val {
                    i += 1;
                    v.to_owned()
                } else if i + 1 < args.len() {
                    let v = args[i + 1].clone();
                    i += 2;
                    v
                } else {
                    return Err("flag needs an argument".to_owned());
                };
                query_timeout =
                    parse_go_duration(&raw).map_err(|_| "invalid duration".to_owned())?;
            }
            _ => return Err("unknown flag".to_owned()),
        }
    }

    Ok(ParsedArgs::Run {
        owner_uid,
        query_timeout,
        activate,
        confirm,
        chat_master_key_file,
        positional,
    })
}

/// Runs `role-setup` with injectable inspection/activation hooks (matching Go's
/// `run(...)` test seam). Returns the process exit code (`0` or `1`).
pub async fn run_with_hooks<InspectF, InspectFut, ActivateF, ActivateFut>(
    args: &[String],
    env: impl Fn(&str) -> String,
    out: &mut dyn Write,
    diagnostics: &mut dyn Write,
    inspect: InspectF,
    activate: ActivateF,
) -> u8
where
    InspectF: FnOnce(String, String, Duration) -> InspectFut,
    InspectFut: Future<Output = Result<RoleSetupReport, CommandError>>,
    ActivateF: FnOnce(String, String, String, Zeroizing<String>, Duration) -> ActivateFut,
    ActivateFut: Future<Output = Result<RoleSetupReport, CommandError>>,
{
    let parsed = match parse_args(args, &env) {
        Ok(ParsedArgs::Help) => {
            if writeln!(out, "{USAGE_TEXT}").is_err() {
                return 1;
            }
            return 0;
        }
        Ok(ParsedArgs::Run {
            owner_uid,
            query_timeout,
            activate: activate_roles,
            confirm,
            chat_master_key_file,
            positional,
        }) => (
            owner_uid,
            query_timeout,
            activate_roles,
            confirm,
            chat_master_key_file,
            positional,
        ),
        Err(_) => {
            let _ = writeln!(diagnostics, "role-setup: invalid arguments; use -help");
            return 1;
        }
    };

    let (owner_uid, query_timeout, activate_roles, confirm, key_file, positional) = parsed;
    let Some(timeout_std) = query_timeout.to_std_duration().filter(|d| !d.is_zero()) else {
        let _ = writeln!(
            diagnostics,
            "role-setup: an exact -owner-uid and positive -query-timeout are required; no positional arguments"
        );
        return 1;
    };

    if !positional.is_empty()
        || owner_uid.trim().is_empty()
        || (activate_roles && (confirm != ACTIVATION_CONFIRMATION || key_file.trim().is_empty()))
        || (!activate_roles && !confirm.is_empty())
    {
        let _ = writeln!(
            diagnostics,
            "role-setup: an exact -owner-uid and positive -query-timeout are required; no positional arguments"
        );
        return 1;
    }

    let dsn = env("NOXA_DATABASE_URL");
    if dsn.trim().is_empty() {
        let _ = writeln!(
            diagnostics,
            "role-setup: set NOXA_DATABASE_URL to the database to inspect"
        );
        return 1;
    }

    let result = if activate_roles {
        let env_key = Zeroizing::new(env("NOXA_CHAT_MASTER_KEY"));
        activate(dsn, owner_uid, key_file, env_key, timeout_std).await
    } else {
        inspect(dsn, owner_uid, timeout_std).await
    };

    let report = match result {
        Ok(r) => r,
        Err(err) => {
            let _ = writeln!(diagnostics, "role-setup: {}", err.diagnostic());
            return 1;
        }
    };

    let encoded = match serde_json::to_string_pretty(&report) {
        Ok(s) => s,
        Err(_) => {
            let _ = writeln!(diagnostics, "role-setup: writing report failed");
            return 1;
        }
    };
    if writeln!(out, "{encoded}").is_err() {
        let _ = writeln!(diagnostics, "role-setup: writing report failed");
        return 1;
    }
    0
}

/// Runs `role-setup` against live PostgreSQL with cancellation support.
pub async fn run_with_cancel(
    args: &[String],
    env: impl Fn(&str) -> String,
    out: &mut dyn Write,
    diagnostics: &mut dyn Write,
    cancel: watch::Receiver<bool>,
) -> u8 {
    let cancel_inspect = cancel.clone();
    let cancel_activate = cancel;
    run_with_hooks(
        args,
        env,
        out,
        diagnostics,
        move |dsn, owner_uid, timeout| inspect_database(dsn, owner_uid, timeout, cancel_inspect),
        move |dsn, owner_uid, key_file, env_key, timeout| {
            activate_database(dsn, owner_uid, key_file, env_key, timeout, cancel_activate)
        },
    )
    .await
}

/// Read-only inspection of `owner_uid` against PostgreSQL without migrating or
/// modifying any row.
pub async fn inspect_database(
    dsn: String,
    owner_uid: String,
    timeout: Duration,
    mut cancel: watch::Receiver<bool>,
) -> Result<RoleSetupReport, CommandError> {
    let store = race_cancel(&mut cancel, async {
        Store::new(&dsn, 1, 1, Duration::from_secs(60))
            .await
            .map_err(CommandError::from_store)
    })
    .await?;

    let res = race_cancel(&mut cancel, async {
        tokio::time::timeout(timeout, async {
            store
                .check_fresh_install()
                .await
                .map_err(CommandError::from_store)?;
            store
                .inspect_role_setup(&owner_uid)
                .await
                .map_err(CommandError::from_store)
        })
        .await
        .map_err(|_| CommandError::DeadlineExceeded)?
    })
    .await;

    store.close();
    res
}

/// Explicitly prepares (if unprepared) and activates `roles-v1` offline under
/// the database-wide [`noxa_store::RoleProcessLease`], rotating all scope keys.
pub async fn activate_database(
    dsn: String,
    owner_uid: String,
    key_file: String,
    env_key: Zeroizing<String>,
    timeout: Duration,
    mut cancel: watch::Receiver<bool>,
) -> Result<RoleSetupReport, CommandError> {
    let lease = race_cancel(&mut cancel, async {
        acquire_role_process_lease(&dsn)
            .await
            .map_err(CommandError::from_store)
    })
    .await?;

    let work_res: Result<RoleSetupReport, CommandError> = async {
        let store = race_cancel(&mut cancel, async {
            Store::new(&dsn, 1, 1, Duration::from_secs(60))
                .await
                .map_err(CommandError::from_store)
        })
        .await?;

        let inner = race_cancel(&mut cancel, async {
            tokio::time::timeout(timeout, async {
                lease.check().await.map_err(CommandError::from_store)?;
                store
                    .check_fresh_install()
                    .await
                    .map_err(CommandError::from_store)?;
                let before = store
                    .inspect_role_setup(&owner_uid)
                    .await
                    .map_err(CommandError::from_store)?;
                if before.active {
                    return Err(CommandError::AlreadyActive);
                }
                let key_count = store
                    .count_scope_keys()
                    .await
                    .map_err(CommandError::from_store)?;
                let ring = load_kek_ring(Path::new(&key_file), &env_key, key_count == 0)
                    .map_err(|e| CommandError::Other(e.to_string()))?;

                if !before.configured {
                    if before.state != "unprepared" {
                        return Err(CommandError::NotReady);
                    }
                    store
                        .prepare_role_policy(before.owner.identity.user_id)
                        .await
                        .map_err(CommandError::from_store)?;
                }

                store
                    .activate_prepared_role_policy(&owner_uid, || {
                        let mut key = Zeroizing::new([0u8; 32]);
                        getrandom::fill(&mut *key).map_err(|e| {
                            StoreError::InvalidConfig(format!("generating scope key: {e}"))
                        })?;
                        ring.wrap(&key)
                            .map_err(|e| StoreError::InvalidConfig(e.to_string()))
                    })
                    .await
                    .map_err(CommandError::from_store)?;

                lease.check().await.map_err(CommandError::from_store)?;
                store
                    .inspect_role_setup(&owner_uid)
                    .await
                    .map_err(CommandError::from_store)
            })
            .await
            .map_err(|_| CommandError::DeadlineExceeded)?
        })
        .await;

        store.close();
        inner
    }
    .await;

    let close_res = tokio::time::timeout(LEASE_CLOSE_TIMEOUT, lease.close())
        .await
        .map_err(|_| CommandError::DeadlineExceeded)
        .and_then(|res| res.map_err(CommandError::from_store));

    merge_cleanup_result(work_res, close_res)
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
    fut: impl Future<Output = Result<T, CommandError>>,
) -> Result<T, CommandError> {
    if *cancel.borrow() {
        return Err(CommandError::Canceled);
    }
    tokio::select! {
        biased;
        () = wait_for_cancel(cancel) => Err(CommandError::Canceled),
        res = fut => res,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noxa_store::{RoleSetupIdentity, RoleSetupOwner};

    fn assert_send<T: Send>(_: &T) {}

    struct FailingWriter;
    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("output unavailable"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn async_entrypoints_are_send() {
        let (_tx, rx) = watch::channel(false);
        let f1 = inspect_database(
            "dsn".into(),
            "uid".into(),
            Duration::from_secs(5),
            rx.clone(),
        );
        assert_send(&f1);
        let f2 = activate_database(
            "dsn".into(),
            "uid".into(),
            "key".into(),
            Zeroizing::new(String::new()),
            Duration::from_secs(5),
            rx,
        );
        assert_send(&f2);
    }

    #[test]
    fn maps_store_deadline_exceeded_to_command_deadline_exceeded() {
        let err = CommandError::from_store(StoreError::DeadlineExceeded(
            "pinging database: context deadline exceeded".to_owned(),
        ));
        assert_eq!(err, CommandError::DeadlineExceeded);
        assert_eq!(err.diagnostic(), "inspection query deadline exceeded");
    }

    #[test]
    fn preserves_lease_cleanup_deadline_when_kek_load_fails() {
        let merged = merge_cleanup_result(
            Err(CommandError::Other("chat KEK ring missing".to_owned())),
            Err(CommandError::DeadlineExceeded),
        );
        assert_eq!(merged, Err(CommandError::DeadlineExceeded));
        assert_eq!(
            merged.unwrap_err().diagnostic(),
            "inspection query deadline exceeded"
        );

        assert_eq!(
            merge_cleanup_result(
                Err(CommandError::Canceled),
                Err(CommandError::DeadlineExceeded),
            ),
            Err(CommandError::DeadlineExceeded)
        );
        assert_eq!(
            merge_cleanup_result(
                Err(CommandError::AlreadyActive),
                Err(CommandError::DeadlineExceeded),
            ),
            Err(CommandError::AlreadyActive)
        );
        assert_eq!(
            merge_cleanup_result(
                Err(CommandError::Other("kek error".to_owned())),
                Err(CommandError::Other("close error".to_owned())),
            ),
            Err(CommandError::Other("kek error".to_owned()))
        );
    }

    #[tokio::test]
    async fn inspects_exact_owner_and_projects_json() {
        let mut out = Vec::new();
        let mut diag = Vec::new();
        let args: Vec<String> = ["-owner-uid", "exact-owner", "-query-timeout", "12s"]
            .into_iter()
            .map(String::from)
            .collect();
        let code = run_with_hooks(
            &args,
            |_| "secret-dsn".to_owned(),
            &mut out,
            &mut diag,
            |dsn, uid, timeout| async move {
                assert_eq!(dsn, "secret-dsn");
                assert_eq!(uid, "exact-owner");
                assert_eq!(timeout, Duration::from_secs(12));
                Ok(RoleSetupReport {
                    state: "prepared_inactive".to_owned(),
                    owner: RoleSetupOwner {
                        identity: RoleSetupIdentity {
                            unique_id: uid,
                            ..RoleSetupIdentity::default()
                        },
                        ..RoleSetupOwner::default()
                    },
                    ..RoleSetupReport::default()
                })
            },
            |_, _, _, _, _| async { unreachable!() },
        )
        .await;
        let out_str = String::from_utf8(out).unwrap();
        assert_eq!(code, 0);
        assert!(diag.is_empty());
        assert!(out_str.contains("\"state\": \"prepared_inactive\""));
        assert!(!out_str.contains("secret-dsn"));
    }

    #[tokio::test]
    async fn rejects_invalid_requests_before_database_access() {
        for raw in [
            vec![],
            vec!["-owner-uid", " "],
            vec!["-owner-uid", "u", "-query-timeout", "0s"],
            vec!["-owner-uid", "u", "-prepare"],
            vec!["-owner-uid", "u", "unexpected"],
            vec!["-owner-uid", "u", "-activate"],
            vec!["-owner-uid", "u", "-activate", "-confirm", "yes"],
            vec!["-owner-uid", "u", "-confirm", "ACTIVATE-ROLES-V1"],
        ] {
            let args: Vec<String> = raw.into_iter().map(String::from).collect();
            let mut out = Vec::new();
            let mut diag = Vec::new();
            let code = run_with_hooks(
                &args,
                |_| "dsn".to_owned(),
                &mut out,
                &mut diag,
                |_, _, _| async { panic!("invalid request reached inspect") },
                |_, _, _, _, _| async { panic!("invalid request reached activate") },
            )
            .await;
            assert_eq!(code, 1, "args={args:?}");
            assert!(out.is_empty(), "args={args:?}");
        }
    }

    #[tokio::test]
    async fn does_not_print_driver_secrets() {
        for cause in [
            CommandError::Other("driver includes secret-password and secret-dsn".to_owned()),
            CommandError::OwnerNotFound,
            CommandError::SchemaUnavailable,
            CommandError::DeadlineExceeded,
            CommandError::Canceled,
        ] {
            let args = vec!["-owner-uid".to_owned(), "owner".to_owned()];
            let mut out = Vec::new();
            let mut diag = Vec::new();
            let code = run_with_hooks(
                &args,
                |_| "secret-dsn".to_owned(),
                &mut out,
                &mut diag,
                |_, _, _| async move { Err(cause) },
                |_, _, _, _, _| async { unreachable!() },
            )
            .await;
            let diag_str = String::from_utf8(diag).unwrap();
            assert_eq!(code, 1);
            assert!(out.is_empty());
            assert!(!diag_str.is_empty());
            assert!(!diag_str.contains("secret-"));
        }
    }

    #[tokio::test]
    async fn reports_output_failure() {
        for raw in [vec!["-help"], vec!["-owner-uid", "owner"]] {
            let args: Vec<String> = raw.into_iter().map(String::from).collect();
            let mut diag = Vec::new();
            let code = run_with_hooks(
                &args,
                |_| "dsn".to_owned(),
                &mut FailingWriter,
                &mut diag,
                |_, _, _| async {
                    Ok(RoleSetupReport {
                        state: "unprepared".to_owned(),
                        ..RoleSetupReport::default()
                    })
                },
                |_, _, _, _, _| async { unreachable!() },
            )
            .await;
            assert_eq!(code, 1);
        }
    }

    #[tokio::test]
    async fn respects_env_key_file_on_activate() {
        let args: Vec<String> = [
            "-owner-uid",
            "owner",
            "-activate",
            "-confirm",
            "ACTIVATE-ROLES-V1",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let mut out = Vec::new();
        let mut diag = Vec::new();
        let code = run_with_hooks(
            &args,
            |k| match k {
                "NOXA_CHAT_MASTER_KEY_FILE" => "/custom/chat_master.key".to_owned(),
                "NOXA_DATABASE_URL" => "secret-dsn".to_owned(),
                _ => String::new(),
            },
            &mut out,
            &mut diag,
            |_, _, _| async { unreachable!() },
            |_, _, key_file, _, _| async move {
                assert_eq!(key_file, "/custom/chat_master.key");
                Ok(RoleSetupReport {
                    state: "active".to_owned(),
                    active: true,
                    ..RoleSetupReport::default()
                })
            },
        )
        .await;
        assert_eq!(code, 0);
        assert!(diag.is_empty());
    }
}
