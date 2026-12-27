//! Traffic checkpoint and history persistence (port of `internal/store/traffic.go`).

use noxa_traffic::{Bucket, Counts, History, StoreFuture};
use time::{Duration, OffsetDateTime};
use tokio_postgres::IsolationLevel;

use crate::error::Error;
use crate::store::Store;

const RETENTION_31_DAYS_SECONDS: i64 = 31 * 24 * 60 * 60;

impl Store {
    /// Atomically checkpoints an instance's cumulative totals and 5-minute
    /// rolling buckets using `GREATEST` for retry idempotency, pruning buckets
    /// older than 31 days.
    pub async fn save_traffic_checkpoint(
        &self,
        instance: &str,
        started: i64,
        total: Counts,
        buckets: &[Bucket],
    ) -> Result<(), Error> {
        if instance.len() != 32
            || started <= 0
            || total.in_bytes < 0
            || total.out_bytes < 0
            || buckets.len() > 10_000
        {
            return Err(Error::message("invalid traffic checkpoint"));
        }
        for bucket in buckets {
            if bucket.start <= 0
                || bucket.start % 300 != 0
                || bucket.counts.in_bytes < 0
                || bucket.counts.out_bytes < 0
            {
                return Err(Error::message("invalid traffic bucket"));
            }
        }

        let mut client = self.get_client("saving traffic checkpoint").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("saving traffic checkpoint", e))?;

        let body_res: Result<(), Error> = async {
            tx.execute(
                "INSERT INTO server_traffic_totals(instance_id, started_at, in_bytes, out_bytes) \
                 VALUES($1, $2, $3, $4) \
                 ON CONFLICT(instance_id) DO UPDATE \
                 SET in_bytes = GREATEST(server_traffic_totals.in_bytes, EXCLUDED.in_bytes), \
                     out_bytes = GREATEST(server_traffic_totals.out_bytes, EXCLUDED.out_bytes)",
                &[&instance, &started, &total.in_bytes, &total.out_bytes],
            )
            .await
            .map_err(|e| Error::database("saving traffic totals", e))?;

            for bucket in buckets {
                tx.execute(
                    "INSERT INTO server_traffic_buckets(instance_id, bucket_start, in_bytes, out_bytes) \
                     VALUES($1, $2, $3, $4) \
                     ON CONFLICT(instance_id, bucket_start) DO UPDATE \
                     SET in_bytes = GREATEST(server_traffic_buckets.in_bytes, EXCLUDED.in_bytes), \
                         out_bytes = GREATEST(server_traffic_buckets.out_bytes, EXCLUDED.out_bytes)",
                    &[
                        &instance,
                        &bucket.start,
                        &bucket.counts.in_bytes,
                        &bucket.counts.out_bytes,
                    ],
                )
                .await
                .map_err(|e| Error::database("saving traffic bucket", e))?;
            }

            let cutoff = (OffsetDateTime::now_utc() - Duration::days(31)).unix_timestamp();
            tx.execute(
                "DELETE FROM server_traffic_buckets WHERE bucket_start < $1",
                &[&cutoff],
            )
            .await
            .map_err(|e| Error::database("pruning traffic buckets", e))?;
            Ok(())
        }
        .await;

        if let Err(err) = body_res {
            let _ = tx.rollback().await;
            return Err(err);
        }
        tx.commit()
            .await
            .map_err(|e| Error::database("committing traffic checkpoint", e))?;
        Ok(())
    }

    /// Loads aggregate all-time totals and the last 31 days of summed 5-minute
    /// buckets from one consistent `REPEATABLE READ` read-only snapshot.
    pub async fn load_traffic_history(&self, now: i64) -> Result<History, Error> {
        let mut client = self.get_client("loading traffic history").await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(|e| Error::database("loading traffic history", e))?;

        let body_res: Result<History, Error> = async {
            let row = tx
                .query_one(
                    "SELECT COALESCE(SUM(in_bytes), 0)::bigint, \
                            COALESCE(SUM(out_bytes), 0)::bigint, \
                            COALESCE(MIN(started_at), 0) \
                     FROM server_traffic_totals",
                    &[],
                )
                .await
                .map_err(|e| Error::database("loading traffic totals", e))?;
            let total = Counts {
                in_bytes: row.get(0),
                out_bytes: row.get(1),
            };
            let since: i64 = row.get(2);

            let cutoff = now - RETENTION_31_DAYS_SECONDS;
            let rows = tx
                .query(
                    "SELECT bucket_start, SUM(in_bytes)::bigint, SUM(out_bytes)::bigint \
                     FROM server_traffic_buckets \
                     WHERE bucket_start >= $1 \
                     GROUP BY bucket_start ORDER BY bucket_start",
                    &[&cutoff],
                )
                .await
                .map_err(|e| Error::database("loading traffic buckets", e))?;

            let buckets = rows
                .into_iter()
                .map(|r| Bucket {
                    start: r.get(0),
                    counts: Counts {
                        in_bytes: r.get(1),
                        out_bytes: r.get(2),
                    },
                })
                .collect();

            Ok(History {
                total,
                buckets,
                since,
            })
        }
        .await;

        let history = match body_res {
            Ok(h) => h,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing traffic history read", e))?;
        Ok(history)
    }
}

impl noxa_traffic::Store for Store {
    fn save_traffic_checkpoint<'a>(
        &'a self,
        instance: &'a str,
        started: i64,
        total: Counts,
        batch: &'a [Bucket],
    ) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            Store::save_traffic_checkpoint(self, instance, started, total, batch)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn load_traffic_history<'a>(&'a self, now: i64) -> StoreFuture<'a, History> {
        Box::pin(async move {
            Store::load_traffic_history(self, now)
                .await
                .map_err(|e| e.to_string())
        })
    }
}
