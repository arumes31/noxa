//! Batched retention pruning for delivered offline messages, audit log rows,
//! and daily audit summaries (port of `internal/store/retention.go`).

use time::{Date, Duration, OffsetDateTime, UtcOffset};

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
        let now_utc = now.to_offset(UtcOffset::UTC);
        let audit_cutoff = now_utc - Duration::days(180);
        let sets = [
            PruneTarget::DeliveredOfflineMessages {
                cutoff: now_utc - Duration::days(30),
            },
            PruneTarget::AuditLog {
                cutoff: audit_cutoff,
            },
            PruneTarget::DailyAuditSummary {
                cutoff: audit_cutoff.date(),
            },
        ];

        let mut failed: Option<Error> = None;
        let mut done = [false; 3];
        let mut remaining = sets.len();

        while remaining > 0 {
            for (i, set) in sets.iter().enumerate() {
                if done[i] {
                    continue;
                }
                match self.prune_one_batch(set).await {
                    Ok(removed) => {
                        if removed < PRUNE_BATCH {
                            done[i] = true;
                            remaining -= 1;
                        }
                    }
                    Err(err) => {
                        failed = Error::join(
                            failed,
                            Some(Error::message(format!("pruning {}: {err}", set.name()))),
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
