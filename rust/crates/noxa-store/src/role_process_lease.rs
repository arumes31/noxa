//! Dedicated-connection PostgreSQL advisory lock lease for `roles-v1`
//! processes (port of `internal/store/role_process_lease.go`).

use std::time::Duration;

use tokio::sync::Mutex;

use crate::dsn::{DedicatedClient, parse_dsn};
use crate::error::Error;

/// Separate from the migration advisory lock: spans the whole serving process
/// or offline operator command ("noxarole").
pub const ROLE_PROCESS_LOCK_ID: i64 = 0x6e6f_7861_726f_6c65;

const LEASE_TIMEOUT: Duration = Duration::from_secs(5);

struct LeaseInner {
    conn: Option<DedicatedClient>,
    backend_pid: i32,
    closed: bool,
}

/// Pins one dedicated PostgreSQL session and its exclusive session-level
/// advisory lock.
pub struct RoleProcessLease {
    inner: Mutex<LeaseInner>,
}

/// Fails immediately with [`Error::RoleProcessBusy`] when another server or
/// offline operator command holds the database-wide `roles-v1` process lease.
pub async fn acquire_role_process_lease(database_url: &str) -> Result<RoleProcessLease, Error> {
    let dsn = parse_dsn(database_url)
        .map_err(|e| Error::message(format!("opening role process lease database: {e}")))?;

    let dedicated =
        DedicatedClient::connect(&dsn, Some(LEASE_TIMEOUT), "connecting role process lease")
            .await?;

    let row = match tokio::time::timeout(
        LEASE_TIMEOUT,
        dedicated.client.query_one(
            "SELECT pg_try_advisory_lock($1), pg_backend_pid()",
            &[&ROLE_PROCESS_LOCK_ID],
        ),
    )
    .await
    {
        Ok(Ok(row)) => row,
        Ok(Err(err)) => {
            dedicated.close();
            return Err(Error::database("acquiring role process lease", err));
        }
        Err(_) => {
            dedicated.close();
            return Err(Error::DeadlineExceeded(
                "acquiring role process lease: context deadline exceeded".to_owned(),
            ));
        }
    };

    let acquired: bool = row.get(0);
    let backend_pid: i32 = row.get(1);
    if !acquired {
        dedicated.close();
        return Err(Error::RoleProcessBusy);
    }

    Ok(RoleProcessLease {
        inner: Mutex::new(LeaseInner {
            conn: Some(dedicated),
            backend_pid,
            closed: false,
        }),
    })
}

impl RoleProcessLease {
    /// Detects a dropped or replaced PostgreSQL session or externally
    /// unlocked advisory lock.
    pub async fn check(&self) -> Result<(), Error> {
        let guard = self.inner.lock().await;
        if guard.closed {
            return Err(Error::RoleProcessLeaseLost);
        }
        let Some(ref conn) = guard.conn else {
            return Err(Error::RoleProcessLeaseLost);
        };

        let class_id = ((ROLE_PROCESS_LOCK_ID >> 32) & 0xffff_ffff) as u32;
        let obj_id = (ROLE_PROCESS_LOCK_ID & 0xffff_ffff) as u32;

        let row = conn
            .client
            .query_one(
                "SELECT pg_backend_pid(), EXISTS ( \
                    SELECT 1 FROM pg_locks WHERE locktype='advisory' AND pid=pg_backend_pid() \
                        AND classid=$1::oid AND objid=$2::oid AND objsubid=1 \
                        AND mode='ExclusiveLock' AND granted \
                 )",
                &[&class_id, &obj_id],
            )
            .await
            .map_err(|e| Error::database("checking role process lease", e))?;

        let backend_pid: i32 = row.get(0);
        let held: bool = row.get(1);
        if backend_pid != guard.backend_pid || !held {
            return Err(Error::RoleProcessLeaseLost);
        }
        Ok(())
    }

    /// Releases the advisory lock and closes the dedicated session. Idempotent.
    pub async fn close(&self) -> Result<(), Error> {
        let mut guard = self.inner.lock().await;
        if guard.closed {
            return Ok(());
        }
        guard.closed = true;
        let Some(conn) = guard.conn.take() else {
            return Ok(());
        };
        drop(guard);

        let unlock_result = tokio::time::timeout(
            LEASE_TIMEOUT,
            conn.client
                .query_one("SELECT pg_advisory_unlock($1)", &[&ROLE_PROCESS_LOCK_ID]),
        )
        .await;

        conn.close();

        match unlock_result {
            Ok(Ok(row)) => {
                let released: bool = row.get(0);
                if !released {
                    return Err(Error::RoleProcessLeaseLost);
                }
                Ok(())
            }
            Ok(Err(err)) => Err(Error::database("releasing role process lease", err)),
            Err(_) => Err(Error::DeadlineExceeded(
                "releasing role process lease: context deadline exceeded".to_owned(),
            )),
        }
    }

    /// Exposes the pinned connection for tests that simulate an externally
    /// unlocked advisory lock.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) async fn unlock_for_test(&self) -> Result<bool, Error> {
        let guard = self.inner.lock().await;
        let Some(ref conn) = guard.conn else {
            return Err(Error::RoleProcessLeaseLost);
        };
        let row = conn
            .client
            .query_one("SELECT pg_advisory_unlock($1)", &[&ROLE_PROCESS_LOCK_ID])
            .await
            .map_err(|e| Error::database("unlocking test lease", e))?;
        Ok(row.get(0))
    }
}
