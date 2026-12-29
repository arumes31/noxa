//! CLI dispatch (`--version`, `-version`, `rewrap-chat-keys`, `--reset-chat-keys`)
//! (port of `main`, `hasFlag`, `rewrapChatKeys`, and `resetChatKeys` in `cmd/server/main.go`).

use std::io::{BufRead, Write};
use std::time::Duration;

use noxa_store::{Store, acquire_role_process_lease};
use tracing_subscriber::prelude::*;
use zeroize::Zeroizing;

/// Reports whether `args[1..]` carries `name`.
#[must_use]
pub fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().skip(1).any(|a| a == name)
}

/// Top-level CLI entrypoint shared by `main.rs` and tests.
pub async fn dispatch_cli(args: &[String], stdout: &mut dyn Write) -> Result<(), String> {
    if let Some(first) = args.get(1) {
        if first == "--version" || first == "-version" {
            writeln!(stdout, "{}", noxa_version::string()).map_err(|e| e.to_string())?;
            return Ok(());
        }
        if first == "rewrap-chat-keys" {
            return rewrap_chat_keys().await;
        }
    }
    let reset = has_flag(args, "--reset-chat-keys");
    crate::run::run_with_options(reset).await
}

/// Installs the global `noxa-logging` subscriber once for the process.
pub(crate) fn init_logging(dev_mode: bool, log_level: &str) -> Result<(), String> {
    let log_cfg =
        noxa_logging::new(dev_mode, log_level).map_err(|e| format!("initializing logger: {e}"))?;
    let subscriber = tracing_subscriber::registry()
        .with(log_cfg.level_filter())
        .with(log_cfg.layer(std::io::stderr()));
    let _ = tracing::subscriber::set_global_default(subscriber);
    Ok(())
}

/// Re-wraps every stored scope key generation whose `kek_id` differs from the
/// newest KEK in the configured ring. The scope keys themselves are unchanged,
/// so every stored message still opens.
pub async fn rewrap_chat_keys() -> Result<(), String> {
    let cfg = noxa_config::load().map_err(|e| format!("loading config: {e}"))?;
    init_logging(cfg.dev_mode, &cfg.log_level)?;

    let lease = acquire_role_process_lease(&cfg.database_url)
        .await
        .map_err(|e| format!("acquiring offline role process lease: {e}"))?;

    let result = rewrap_chat_keys_with_config(&cfg).await;
    let lease_err = lease.close().await.err().map(|e| e.to_string());
    match (result, lease_err) {
        (Ok(()), None) => Ok(()),
        (Err(e), None) => Err(e),
        (Ok(()), Some(le)) => Err(le),
        (Err(e), Some(le)) => Err(format!("{e}\n{le}")),
    }
}

async fn rewrap_chat_keys_with_config(cfg: &noxa_config::Config) -> Result<(), String> {
    let max_open = usize::try_from(cfg.db_max_open_conns.max(1)).unwrap_or(25);
    let max_idle = usize::try_from(cfg.db_max_idle_conns.max(0)).unwrap_or(5);
    let max_life = cfg
        .db_conn_max_lifetime
        .to_std_duration()
        .unwrap_or_else(|| Duration::from_secs(300));
    let db_store = Store::new(&cfg.database_url, max_open, max_idle, max_life)
        .await
        .map_err(|e| format!("opening store: {e}"))?;

    let run_res = async {
        db_store
            .check_fresh_install()
            .await
            .map_err(|e| e.to_string())?;

        let env_key = Zeroizing::new(std::env::var("NOXA_CHAT_MASTER_KEY").unwrap_or_default());
        let ring = noxa_chatcrypto::load_kek_ring(
            std::path::Path::new(&cfg.chat_master_key_file),
            &env_key,
            false,
        )
        .map_err(|e| format!("loading chat master key: {e}"))?;
        let newest = ring.newest_id();

        struct Pending {
            scope: i64,
            key_id: i64,
            key: Zeroizing<[u8; 32]>,
        }

        let client = db_store
            .pool()
            .get()
            .await
            .map_err(|e| format!("listing scope keys: {e}"))?;
        let newest_i32 = i32::from(newest);
        let rows = client
            .query(
                "SELECT scope_id, key_id, wrapped_key, kek_id FROM chat_scope_keys WHERE kek_id <> $1",
                &[&newest_i32],
            )
            .await
            .map_err(|e| format!("listing scope keys: {e}"))?;

        let mut todo: Vec<Pending> = Vec::with_capacity(rows.len());
        for row in rows {
            let scope: i64 = row.get(0);
            let key_id: i64 = row.get(1);
            let wrapped: Vec<u8> = row.get(2);
            let kek_id: i32 = row.get(3);
            let stored_kek_id = noxa_safecast::i64_to_u16(i64::from(kek_id)).map_err(|e| {
                format!("scope {scope} generation {key_id} has invalid kek id {kek_id}: {e}")
            })?;
            let key = ring
                .unwrap(stored_kek_id, &wrapped)
                .map_err(|e| format!("unwrapping scope {scope} generation {key_id}: {e}"))?;
            todo.push(Pending {
                scope,
                key_id,
                key: Zeroizing::new(key),
            });
        }

        for p in &todo {
            let (kek_id, wrapped) = ring
                .wrap(&p.key)
                .map_err(|e| format!("wrapping scope {} generation {}: {e}", p.scope, p.key_id))?;
            let kek_id_i32 = i32::from(kek_id);
            client
                .execute(
                    "UPDATE chat_scope_keys SET wrapped_key = $1, kek_id = $2 WHERE scope_id = $3 AND key_id = $4",
                    &[&wrapped, &kek_id_i32, &p.scope, &p.key_id],
                )
                .await
                .map_err(|e| {
                    format!("rewrapping scope {} generation {}: {e}", p.scope, p.key_id)
                })?;
        }

        tracing::info!(
            generations = todo.len(),
            kek_id = newest,
            fingerprint = %ring.fingerprint(),
            "chat scope keys rewrapped"
        );
        Ok(())
    }
    .await;

    db_store.close();
    run_res
}

fn confirm_reset_chat_keys<R: BufRead, W: Write>(
    stdin: &mut R,
    stderr: &mut W,
) -> Result<(), String> {
    let _ = writeln!(
        stderr,
        "--reset-chat-keys DESTROYS all chat history: every scope key generation"
    );
    let _ = writeln!(
        stderr,
        "is dropped and every stored message is tombstoned. This cannot be undone."
    );
    let _ = write!(stderr, "Type yes to continue: ");
    let _ = stderr.flush();

    let mut line = String::new();
    stdin
        .read_line(&mut line)
        .map_err(|e| format!("reading the --reset-chat-keys confirmation: {e}"))?;
    if !line.trim().eq_ignore_ascii_case("yes") {
        return Err("--reset-chat-keys not confirmed".to_owned());
    }
    Ok(())
}

/// Destructively tombstones all chat history and drops every scope key
/// generation after an explicit interactive `yes` confirmation on stdin.
pub async fn reset_chat_keys(db_store: &Store) -> Result<(), String> {
    tokio::task::spawn_blocking(|| {
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        let mut stderr = std::io::stderr();
        confirm_reset_chat_keys(&mut reader, &mut stderr)
    })
    .await
    .map_err(|e| format!("reading the --reset-chat-keys confirmation: {e}"))??;
    execute_reset_chat_keys(db_store).await
}

/// Testable implementation of [`reset_chat_keys`] accepting explicit I/O streams.
pub async fn reset_chat_keys_with_io<R: BufRead, W: Write>(
    db_store: &Store,
    stdin: &mut R,
    stderr: &mut W,
) -> Result<(), String> {
    confirm_reset_chat_keys(stdin, stderr)?;
    execute_reset_chat_keys(db_store).await
}

async fn execute_reset_chat_keys(db_store: &Store) -> Result<(), String> {
    let mut client = db_store
        .pool()
        .get()
        .await
        .map_err(|e| format!("beginning chat key reset: {e}"))?;
    let tx = client
        .transaction()
        .await
        .map_err(|e| format!("beginning chat key reset: {e}"))?;

    // Tombstone first: a message row referencing a generation that no longer
    // exists would decrypt to nothing, undetectably and forever.
    let stmts = [
        "UPDATE chat_messages SET body = '', body_enc = '', key_id = 0, deleted_at = COALESCE(deleted_at, NOW())",
        // Discussion posts are sealed with the same scope keys. key_id keeps
        // its CHECK (> 0); the tombstone and empty body make it inert.
        "UPDATE discussion_messages SET body_enc = '', deleted_at = COALESCE(deleted_at, NOW())",
        "UPDATE server_settings SET value = '', key_id = 0 WHERE key IN ('motd', 'announcement')",
        "DELETE FROM chat_scope_keys",
        "DELETE FROM chat_scope_seq",
    ];
    for q in stmts {
        if let Err(err) = tx.execute(q, &[]).await {
            let _ = tx.rollback().await;
            return Err(format!("resetting chat keys: {err}"));
        }
    }
    tx.commit()
        .await
        .map_err(|e| format!("committing the chat key reset: {e}"))?;

    tracing::warn!(
        "chat keys reset: all chat history has been tombstoned and every scope key generation dropped"
    );
    Ok(())
}
