//! Batched retention pruning for delivered offline messages, audit log rows,
//! and daily audit summaries (port of `internal/store/retention.go`).

use std::future::Future;
use std::time::Duration;

use time::{Date, OffsetDateTime, UtcOffset};
use tokio::time::Instant;

use crate::error::Error;
use crate::store::Store;

const PRUNE_BATCH: i64 = 500;
const PRUNE_BATCH_I32: i32 = 500;

enum PruneTarget {
    DeliveredOfflineMessages { cutoff: OffsetDateTime },
    AuditLog { cutoff: OffsetDateTime },
    DailyAuditSummary { cutoff: Date },
}

impl PruneTarget {
    fn name(&self) -> &'static str {
        match self {
            Self::DeliveredOfflineMessages { .. } => "delivered offline messages",
            Self::AuditLog { .. } => "audit log",
            Self::DailyAuditSummary { .. } => "daily audit summary",
        }
    }
}

impl Store {
    /// Removes expired rows from each retained dataset in round-robin batches
    /// of 500, each in its own short transaction (`lock_timeout = '1s'`,
    /// `statement_timeout = '3s'`). Pending offline deliveries are never
    /// removed, and one failing dataset does not stop the others.
    pub async fn prune_expired_data(&self, now: OffsetDateTime) -> Result<(), Error> {
        self.prune_expired_data_with_budget(now, None).await
    }

    /// Like [`Self::prune_expired_data`], bounding total execution time to
    /// `budget` when `Some`. Matching Go's `PruneExpiredData`, running out of
    /// budget after deleting at least one row returns `Ok(())` (or any prior
    /// non-timeout batch error) so remaining backlogs drain on subsequent runs;
    /// expiring before making any progress returns [`Error::DeadlineExceeded`].
    pub async fn prune_expired_data_with_budget(
        &self,
        now: OffsetDateTime,
        budget: Option<Duration>,
    ) -> Result<(), Error> {
        let now_utc = now.to_offset(UtcOffset::UTC);
        let audit_cutoff = now_utc - time::Duration::days(180);
        let sets = [
            PruneTarget::DeliveredOfflineMessages {
                cutoff: now_utc - time::Duration::days(30),
            },
            PruneTarget::AuditLog {
                cutoff: audit_cutoff,
            },
            PruneTarget::DailyAuditSummary {
                cutoff: audit_cutoff.date(),
            },
        ];
        let names = [sets[0].name(), sets[1].name(), sets[2].name()];
        let deadline = budget.map(|b| Instant::now() + b);

        run_prune_loop(&names, deadline, |i| self.prune_one_batch(&sets[i])).await
    }

    async fn prune_one_batch(&self, target: &PruneTarget) -> Result<i64, Error> {
        let mut client = self.get_client("pruning expired data").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("starting prune transaction", e))?;

        let body_res: Result<i64, Error> = async {
            tx.batch_execute("SET LOCAL lock_timeout = '1s'; SET LOCAL statement_timeout = '3s'")
                .await
                .map_err(|e| Error::database("setting prune timeouts", e))?;

            let removed = match target {
                PruneTarget::DeliveredOfflineMessages { cutoff } => {
                    let row = tx
                        .query_one(
                            "WITH gone AS (DELETE FROM offline_messages WHERE id IN ( \
                                SELECT id FROM offline_messages WHERE delivered_at < $1 \
                                ORDER BY delivered_at, id LIMIT $2 FOR UPDATE SKIP LOCKED \
                             ) RETURNING 1) SELECT count(*) FROM gone",
                            &[cutoff, &PRUNE_BATCH],
                        )
                        .await
                        .map_err(|e| Error::database("", e))?;
                    row.get::<_, i64>(0)
                }
                PruneTarget::AuditLog { cutoff } => {
                    let row = tx
                        .query_one(
                            "SELECT public.noxa_prune_audit_log($1, $2)",
                            &[cutoff, &PRUNE_BATCH_I32],
                        )
                        .await
                        .map_err(|e| Error::database("", e))?;
                    i64::from(row.get::<_, i32>(0))
                }
                PruneTarget::DailyAuditSummary { cutoff } => {
                    let row = tx
                        .query_one(
                            "WITH gone AS (DELETE FROM audit_log_daily WHERE (day, action, target) IN ( \
                                SELECT day, action, target FROM audit_log_daily WHERE day < $1 \
                                ORDER BY day, action, target LIMIT $2 FOR UPDATE SKIP LOCKED \
                             ) RETURNING 1) SELECT count(*) FROM gone",
                            &[cutoff, &PRUNE_BATCH],
                        )
                        .await
                        .map_err(|e| Error::database("", e))?;
                    row.get::<_, i64>(0)
                }
            };
            Ok(removed)
        }
        .await;

        let removed = match body_res {
            Ok(n) => n,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };

        tx.commit()
            .await
            .map_err(|e| Error::database("committing prune batch", e))?;
        Ok(removed)
    }
}

async fn run_prune_loop<F, Fut>(
    names: &[&str],
    deadline: Option<Instant>,
    mut run_batch: F,
) -> Result<(), Error>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = Result<i64, Error>>,
{
    let mut failed: Option<Error> = None;
    let mut done = vec![false; names.len()];
    let mut remaining = names.len();
    let mut progress = false;

    let deadline_result = |failed: Option<Error>, progress: bool| -> Result<(), Error> {
        if progress {
            return match failed {
                None => Ok(()),
                Some(err) => Err(err),
            };
        }
        Err(Error::join(
            failed,
            Some(Error::DeadlineExceeded(
                "pruning expired data: context deadline exceeded".to_owned(),
            )),
        )
        .expect("non-empty join"))
    };

    while remaining > 0 {
        for (i, &name) in names.iter().enumerate() {
            if done[i] {
                continue;
            }
            let batch_res = if let Some(dl) = deadline {
                let Some(left) = dl.checked_duration_since(Instant::now()) else {
                    return deadline_result(failed, progress);
                };
                if left.is_zero() {
                    return deadline_result(failed, progress);
                }
                match tokio::time::timeout(left, run_batch(i)).await {
                    Ok(res) => res,
                    Err(_) => return deadline_result(failed, progress),
                }
            } else {
                run_batch(i).await
            };

            match batch_res {
                Ok(removed) => {
                    if removed > 0 {
                        progress = true;
                    }
                    if removed < PRUNE_BATCH {
                        done[i] = true;
                        remaining -= 1;
                    }
                }
                Err(err) => {
                    failed = Error::join(
                        failed,
                        Some(Error::message(format!("pruning {name}: {err}"))),
                    );
                    done[i] = true;
                    remaining -= 1;
                }
            }
        }
    }

    match failed {
        None => Ok(()),
        Some(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test]
    async fn zero_budget_returns_deadline_exceeded_without_running_batches() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let err = run_prune_loop(&["a", "b", "c"], Some(Instant::now()), move |_| {
            let calls_ref = Arc::clone(&calls_ref);
            async move {
                calls_ref.fetch_add(1, Ordering::Relaxed);
                Ok(1)
            }
        })
        .await
        .unwrap_err();
        assert!(err.is_deadline_exceeded(), "unexpected error: {err}");
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn partial_drain_returns_ok_when_budget_expires_after_progress() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let deadline = Instant::now() + Duration::from_millis(60);
        let res = run_prune_loop(&["a", "b", "c"], Some(deadline), move |idx| {
            let calls_ref = Arc::clone(&calls_ref);
            async move {
                calls_ref.fetch_add(1, Ordering::Relaxed);
                if idx == 0 {
                    Ok(PRUNE_BATCH)
                } else {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    Ok(0)
                }
            }
        })
        .await;
        assert!(
            res.is_ok(),
            "partial drain after progress must succeed: {res:?}"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn partial_drain_preserves_prior_non_timeout_error() {
        let deadline = Instant::now() + Duration::from_millis(60);
        let err = run_prune_loop(&["a", "b", "c"], Some(deadline), |idx| async move {
            match idx {
                0 => Err(Error::message("dataset a failed")),
                1 => Ok(PRUNE_BATCH),
                _ => {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    Ok(0)
                }
            }
        })
        .await
        .unwrap_err();
        assert!(
            !err.is_deadline_exceeded(),
            "timeout must be suppressed after progress: {err}"
        );
        assert!(
            err.to_string().contains("pruning a: dataset a failed"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn budget_expiry_without_progress_returns_deadline_exceeded_with_prior_error() {
        let deadline = Instant::now() + Duration::from_millis(60);
        let err = run_prune_loop(&["a", "b", "c"], Some(deadline), |idx| async move {
            match idx {
                0 => Err(Error::message("dataset a failed")),
                _ => {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    Ok(0)
                }
            }
        })
        .await
        .unwrap_err();
        assert!(
            err.is_deadline_exceeded(),
            "expected deadline exceeded: {err}"
        );
        assert!(
            err.to_string().contains("pruning a: dataset a failed"),
            "{err}"
        );
    }
}
