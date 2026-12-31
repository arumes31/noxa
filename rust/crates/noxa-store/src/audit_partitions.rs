//! Monthly `audit_log` partition creation, default-partition row migration,
//! retention dropping, and coverage checks (port of
//! `internal/store/audit_partitions.go`).

use std::collections::BTreeSet;

use time::format_description::well_known::Rfc3339;
use time::{Date, Duration, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};
use tokio_postgres::GenericClient;

use crate::error::Error;
use crate::store::Store;

/// How many months beyond the current month `noxa-migrate` keeps partitioned
/// in advance.
pub const AUDIT_PARTITION_MONTHS_AHEAD: i32 = 12;

/// Server row retention for audit events (`PruneExpiredData`); partition
/// retention never drops a partition holding a row newer than 180 days.
pub const AUDIT_ROW_RETENTION: Duration = Duration::days(180);

const AUDIT_PARTITION_LOCK_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtext('noxa.audit_log.partitions'))";

/// Summary of changes made by [`Store::maintain_audit_partitions`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditPartitionReport {
    pub created: Vec<String>,
    pub moved_rows: i64,
    pub dropped: Vec<String>,
    pub dropped_rows: i64,
}

/// Coverage status reported by [`Store::audit_partition_coverage`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuditPartitionCoverage {
    pub next_month_ready: bool,
    pub default_has_rows: bool,
    pub partitioned: bool,
}

/// Truncates `t` in UTC to the first instant (`00:00:00Z`) of its calendar month.
#[must_use]
pub fn month_start(t: OffsetDateTime) -> OffsetDateTime {
    let utc = t.to_offset(UtcOffset::UTC);
    let date = Date::from_calendar_date(utc.year(), utc.month(), 1).expect("day 1 is always valid");
    date.with_time(Time::MIDNIGHT).assume_utc()
}

/// Fallibly adds `delta_months` calendar months to a UTC month-start timestamp,
/// returning an error if the resulting year falls outside `time`'s supported
/// calendar range (`-9999..=9999`).
pub fn checked_add_months(
    month: OffsetDateTime,
    delta_months: i32,
) -> Result<OffsetDateTime, Error> {
    let utc = month.to_offset(UtcOffset::UTC);
    let total =
        i64::from(utc.year()) * 12 + i64::from(u8::from(utc.month()) - 1) + i64::from(delta_months);
    let year_i64 = total.div_euclid(12);
    let year = i32::try_from(year_i64).map_err(|_| {
        Error::message(format!(
            "audit partitions: year {year_i64} out of supported range"
        ))
    })?;
    let month_idx = (total.rem_euclid(12) + 1) as u8;
    let month_enum = Month::try_from(month_idx)
        .map_err(|_| Error::message(format!("audit partitions: invalid month {month_idx}")))?;
    let date = Date::from_calendar_date(year, month_enum, 1).map_err(|e| {
        Error::message(format!(
            "audit partitions: date {year:04}-{month_idx:02}-01 out of range: {e}"
        ))
    })?;
    Ok(date.with_time(Time::MIDNIGHT).assume_utc())
}

/// Adds `delta_months` calendar months to a UTC month-start timestamp,
/// matching Go's `monthStart.AddDate(0, delta, 0)`.
///
/// Panics if the resulting year falls outside `-9999..=9999`; prefer
/// [`checked_add_months`] on untrusted or runtime-configured offsets.
#[must_use]
pub fn add_months(month: OffsetDateTime, delta_months: i32) -> OffsetDateTime {
    checked_add_months(month, delta_months).expect("valid calendar date")
}

/// Returns the partition table name `audit_log_YYYYMM` for `month`.
#[must_use]
pub fn audit_partition_for(month: OffsetDateTime) -> String {
    let utc = month.to_offset(UtcOffset::UTC);
    format!("audit_log_{:04}{:02}", utc.year(), u8::from(utc.month()))
}

/// Parses `audit_log_YYYYMM` into the UTC start of that month, returning
/// `None` for non-matching names or out-of-range months.
#[must_use]
pub fn parse_audit_partition(name: &str) -> Option<OffsetDateTime> {
    let digits = name.strip_prefix("audit_log_")?;
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year: i32 = digits[0..4].parse().ok()?;
    let month_num: u8 = digits[4..6].parse().ok()?;
    let month = Month::try_from(month_num).ok()?;
    let date = Date::from_calendar_date(year, month, 1).ok()?;
    Some(date.with_time(Time::MIDNIGHT).assume_utc())
}

/// Formats `month` as `YYYY-MM` (matching Go's `month.Format("2006-01")`).
#[must_use]
pub fn format_year_month(month: OffsetDateTime) -> String {
    let utc = month.to_offset(UtcOffset::UTC);
    format!("{:04}-{:02}", utc.year(), u8::from(utc.month()))
}

/// Quotes a PostgreSQL identifier using Go's `auditQuoteIdent`.
#[must_use]
pub fn audit_quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Quotes a PostgreSQL single-quoted string literal using Go's `auditQuoteLiteral`.
#[must_use]
pub fn audit_quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[derive(Debug, Clone, Copy)]
struct AuditPartitionState {
    exists: bool,
    attached: bool,
    bounds_match: bool,
}

struct AuditPartitionChild {
    schema: String,
    name: String,
}

impl Store {
    /// Creates monthly `audit_log` partitions from the current month through
    /// [`AUDIT_PARTITION_MONTHS_AHEAD`] months ahead plus any month present in
    /// `public.audit_log_default` (moving those rows out of DEFAULT), and drops
    /// expired partitions when `retention_months > 0`.
    pub async fn maintain_audit_partitions(
        &self,
        now: OffsetDateTime,
        retention_months: i32,
    ) -> Result<AuditPartitionReport, Error> {
        let mut report = AuditPartitionReport::default();
        if retention_months < 0 {
            return Err(Error::message(format!(
                "audit partitions: retention {retention_months} months must not be negative"
            )));
        }
        if !self.audit_log_partitioned().await? {
            return Ok(report);
        }

        let current = month_start(now);
        let mut wanted = BTreeSet::new();
        for i in 0..=AUDIT_PARTITION_MONTHS_AHEAD {
            wanted.insert(checked_add_months(current, i)?);
        }

        {
            let client = self
                .get_client("audit partitions: reading default partition")
                .await?;
            let rows = client
                .query(
                    "SELECT DISTINCT date_trunc('month', created_at AT TIME ZONE 'UTC') \
                     FROM public.audit_log_default",
                    &[],
                )
                .await
                .map_err(|e| Error::database("audit partitions: reading default partition", e))?;
            for row in rows {
                let month_naive: PrimitiveDateTime = row.get(0);
                wanted.insert(month_start(month_naive.assume_utc()));
            }
        }

        for month in wanted {
            let (created, moved) = self.ensure_audit_partition(month).await?;
            if created {
                report.created.push(audit_partition_for(month));
                report.moved_rows += moved;
            }
        }

        if retention_months > 0 {
            let cutoff = checked_add_months(current, -retention_months)?;
            let (dropped, dropped_rows) = self.drop_audit_partitions_before(now, cutoff).await?;
            report.dropped = dropped;
            report.dropped_rows = dropped_rows;
        }

        Ok(report)
    }

    /// Reports whether next month's audit partition is attached with matching
    /// bounds and whether any row currently sits in `public.audit_log_default`.
    pub async fn audit_partition_coverage(
        &self,
        now: OffsetDateTime,
    ) -> Result<AuditPartitionCoverage, Error> {
        if !self.audit_log_partitioned().await? {
            return Ok(AuditPartitionCoverage::default());
        }
        let next = checked_add_months(month_start(now), 1)?;
        let next_end = checked_add_months(next, 1)?;
        let client = self
            .get_client("audit partitions: checking coverage")
            .await?;
        let state = client
            .answered(audit_partition_state_of(
                &***client.object(),
                &audit_partition_for(next),
                next,
                next_end,
            ))
            .await?;
        let row = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM public.audit_log_default)",
                &[],
            )
            .await
            .map_err(|e| Error::database("audit partitions: checking default partition", e))?;
        let default_has_rows: bool = row.get(0);
        Ok(AuditPartitionCoverage {
            next_month_ready: state.attached && state.bounds_match,
            default_has_rows,
            partitioned: true,
        })
    }

    async fn audit_log_partitioned(&self) -> Result<bool, Error> {
        let client = self
            .get_client("audit partitions: checking audit_log")
            .await?;
        let row = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_partitioned_table \
                 WHERE partrelid = to_regclass('public.audit_log'))",
                &[],
            )
            .await
            .map_err(|e| Error::database("audit partitions: checking audit_log", e))?;
        Ok(row.get(0))
    }

    async fn ensure_audit_partition(&self, month: OffsetDateTime) -> Result<(bool, i64), Error> {
        let name = audit_partition_for(month);
        let from = month;
        let to = checked_add_months(month, 1)?;
        let mut client = self
            .get_client("audit partitions: opening transaction")
            .await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("audit partitions: starting transaction", e))?;

        let body_res: Result<Option<i64>, Error> = async {
            tx.execute(AUDIT_PARTITION_LOCK_SQL, &[])
                .await
                .map_err(|e| Error::database("audit partitions: locking maintenance", e))?;

            let state = audit_partition_state_of(&**tx, &name, from, to).await?;
            if state.attached && state.bounds_match {
                return Ok(None);
            }
            if state.exists {
                return Err(Error::message(format!(
                    "audit partitions: table public.{name} exists but is not audit_log's partition for {}; inspect it before running noxa-migrate again",
                    format_year_month(month)
                )));
            }

            tx.batch_execute("LOCK TABLE public.audit_log_default IN SHARE ROW EXCLUSIVE MODE")
                .await
                .map_err(|e| Error::database("audit partitions: locking default partition", e))?;

            let count_row = tx
                .query_one(
                    "SELECT count(*) FROM public.audit_log_default WHERE created_at >= $1 AND created_at < $2",
                    &[&from, &to],
                )
                .await
                .map_err(|e| Error::database("audit partitions: counting default rows", e))?;
            let moved: i64 = count_row.get(0);

            let ident = audit_quote_ident(&name);
            let from_rfc3339 = from
                .format(&Rfc3339)
                .map_err(|e| Error::message(format!("formatting partition start: {e}")))?;
            let to_rfc3339 = to
                .format(&Rfc3339)
                .map_err(|e| Error::message(format!("formatting partition end: {e}")))?;
            let bounds = format!(
                "FOR VALUES FROM ({}) TO ({})",
                audit_quote_literal(&from_rfc3339),
                audit_quote_literal(&to_rfc3339),
            );

            if moved == 0 {
                let create_sql = format!(
                    "CREATE TABLE public.{ident} PARTITION OF public.audit_log {bounds}"
                );
                tx.batch_execute(&create_sql)
                    .await
                    .map_err(|e| Error::database(format!("audit partitions: creating {name}"), e))?;
            } else {
                let from_lit = audit_quote_literal(&from_rfc3339);
                let to_lit = audit_quote_literal(&to_rfc3339);
                let stmts = [
                    format!(
                        "CREATE TABLE public.{ident} (LIKE public.audit_log INCLUDING DEFAULTS INCLUDING CONSTRAINTS)"
                    ),
                    format!(
                        "INSERT INTO public.{ident} (id, actor_unique_id, action, target, detail, created_at, scope_channel_ids) \
                         SELECT id, actor_unique_id, action, target, detail, created_at, scope_channel_ids FROM public.audit_log_default \
                         WHERE created_at >= {from_lit} AND created_at < {to_lit}"
                    ),
                    format!(
                        "DELETE FROM public.audit_log_default WHERE created_at >= {from_lit} AND created_at < {to_lit}"
                    ),
                    format!("ALTER TABLE public.audit_log ATTACH PARTITION public.{ident} {bounds}"),
                ];
                for stmt in stmts {
                    tx.batch_execute(&stmt).await.map_err(|e| {
                        Error::database(
                            format!("audit partitions: moving default rows into {name}"),
                            e,
                        )
                    })?;
                }
            }

            tx.execute(
                "SELECT public.noxa_copy_table_acl('public.audit_log'::regclass, ('public.' || quote_ident($1))::regclass)",
                &[&name],
            )
            .await
            .map_err(|e| Error::database(format!("audit partitions: granting {name}"), e))?;

            Ok(Some(moved))
        }
        .await;

        match body_res {
            Ok(Some(moved)) => {
                tx.commit().await.map_err(|e| {
                    Error::database(format!("audit partitions: committing {name}"), e)
                })?;
                Ok((true, moved))
            }
            Ok(None) => {
                let _ = tx.rollback().await;
                Ok((false, 0))
            }
            Err(err) => {
                let _ = tx.rollback().await;
                Err(err)
            }
        }
    }

    async fn drop_audit_partitions_before(
        &self,
        now: OffsetDateTime,
        cutoff: OffsetDateTime,
    ) -> Result<(Vec<String>, i64), Error> {
        let children = self.audit_partition_children().await?;
        let mut dropped = Vec::new();
        let mut total = 0i64;
        let row_retention_cutoff = now - AUDIT_ROW_RETENTION;

        for child in children {
            let Some(month) = parse_audit_partition(&child.name) else {
                continue;
            };
            let month_end = checked_add_months(month, 1)?;
            if month_end > cutoff {
                continue;
            }
            let name = child.name;
            let qualified = format!(
                "{}.{}",
                audit_quote_ident(&child.schema),
                audit_quote_ident(&name)
            );

            let mut client = self
                .get_client("audit partitions: opening drop transaction")
                .await?;
            let tx = client
                .transaction()
                .await
                .map_err(|e| Error::database("audit partitions: starting drop transaction", e))?;

            let body_res: Result<Option<i64>, Error> = async {
                tx.execute(AUDIT_PARTITION_LOCK_SQL, &[])
                    .await
                    .map_err(|e| Error::database("audit partitions: locking maintenance", e))?;

                let bounds_row = tx
                    .query_opt(
                        "SELECT pg_get_expr(c.relpartbound, c.oid) = format('FOR VALUES FROM (%L) TO (%L)', $2::timestamptz, $3::timestamptz) \
                         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_inherits i ON i.inhrelid = c.oid \
                         WHERE c.oid = to_regclass($1) AND i.inhparent = 'public.audit_log'::regclass",
                        &[&qualified, &month, &month_end],
                    )
                    .await
                    .map_err(|e| Error::database(format!("audit partitions: inspecting {name}"), e))?;

                let bounds_match = bounds_row
                    .and_then(|r| r.get::<_, Option<bool>>(0))
                    .unwrap_or(false);
                if !bounds_match {
                    return Ok(None);
                }

                let stats_row = tx
                    .query_one(
                        &format!("SELECT count(*), max(created_at) FROM {qualified}"),
                        &[],
                    )
                    .await
                    .map_err(|e| Error::database(format!("audit partitions: counting {name}"), e))?;
                let count: i64 = stats_row.get(0);
                let newest: Option<OffsetDateTime> = stats_row.get(1);
                if let Some(newest_ts) = newest
                    && newest_ts >= row_retention_cutoff
                {
                    return Ok(None);
                }

                let detail = format!(
                    "retention removed {count} audit rows from {}",
                    format_year_month(month)
                );
                tx.execute(
                    "INSERT INTO public.audit_log (actor_unique_id, action, target, detail, scope_channel_ids) \
                     VALUES ('system:noxa-migrate', 'audit.partition_dropped', $1, $2, '{}')",
                    &[&name, &detail],
                )
                .await
                .map_err(|e| {
                    Error::database(format!("audit partitions: recording drop of {name}"), e)
                })?;

                tx.batch_execute(&format!("DROP TABLE {qualified}"))
                    .await
                    .map_err(|e| Error::database(format!("audit partitions: dropping {name}"), e))?;

                Ok(Some(count))
            }
            .await;

            match body_res {
                Ok(Some(count)) => {
                    tx.commit().await.map_err(|e| {
                        Error::database(format!("audit partitions: committing drop of {name}"), e)
                    })?;
                    dropped.push(name);
                    total += count;
                }
                Ok(None) => {
                    let _ = tx.rollback().await;
                }
                Err(err) => {
                    let _ = tx.rollback().await;
                    return Err(err);
                }
            }
        }

        Ok((dropped, total))
    }

    async fn audit_partition_children(&self) -> Result<Vec<AuditPartitionChild>, Error> {
        let client = self
            .get_client("audit partitions: listing children")
            .await?;
        let rows = client
            .query(
                "SELECT n.nspname, c.relname FROM pg_catalog.pg_inherits i \
                 JOIN pg_catalog.pg_class c ON c.oid = i.inhrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE i.inhparent = to_regclass('public.audit_log') ORDER BY c.relname",
                &[],
            )
            .await
            .map_err(|e| Error::database("audit partitions: listing children", e))?;
        Ok(rows
            .into_iter()
            .map(|r| AuditPartitionChild {
                schema: r.get(0),
                name: r.get(1),
            })
            .collect())
    }
}

async fn audit_partition_state_of<C: GenericClient>(
    client: &C,
    name: &str,
    from: OffsetDateTime,
    to: OffsetDateTime,
) -> Result<AuditPartitionState, Error> {
    let row = client
        .query_one(
            "SELECT t.oid IS NOT NULL, \
                COALESCE(i.inhparent = 'public.audit_log'::regclass, false), \
                COALESCE(pg_get_expr(c.relpartbound, c.oid) = format('FOR VALUES FROM (%L) TO (%L)', $2::timestamptz, $3::timestamptz), false) \
             FROM (SELECT to_regclass('public.' || quote_ident($1)) AS oid) t \
             LEFT JOIN pg_catalog.pg_class c ON c.oid = t.oid \
             LEFT JOIN pg_catalog.pg_inherits i ON i.inhrelid = t.oid",
            &[&name, &from, &to],
        )
        .await
        .map_err(|e| Error::database(format!("audit partitions: inspecting {name}"), e))?;
    Ok(AuditPartitionState {
        exists: row.get(0),
        attached: row.get(1),
        bounds_match: row.get(2),
    })
}
