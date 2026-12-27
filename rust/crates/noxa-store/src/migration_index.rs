//! Catalog verification and interrupted-index recovery for non-transactional
//! `CREATE [UNIQUE] INDEX CONCURRENTLY` migrations (port of
//! `internal/store/migration_index.go`).

use std::time::Duration;

use noxa_gocompat_strconv::quote;
use tokio_postgres::Client;

use crate::error::Error;
use crate::migration_sql::{
    ConcurrentIndexSpec, QualifiedIdentifier, parse_non_transactional_migration, quote_identifier,
};

const INDEX_PROBE_TABLE: &str = "noxa_migration_index_probe";
const INDEX_PROBE_NAME: &str = "noxa_migration_index_probe_idx";

#[derive(Debug, Clone)]
struct ResolvedTable {
    oid: i64,
    schema: String,
    name: String,
}

/// Catalog fingerprint of a PostgreSQL index used to verify concurrent-index
/// definitions against the embedded migration's temp-table probe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexFingerprint {
    pub unique: bool,
    pub nulls_not_distinct: bool,
    pub method: String,
    pub key_count: i32,
    pub elements: Vec<String>,
    pub predicate: String,
    pub options: Vec<String>,
    pub tablespace: String,
}

#[derive(Debug, Clone)]
struct ExpectedConcurrentIndex {
    spec: ConcurrentIndexSpec,
    table: ResolvedTable,
    index_schema: String,
    fingerprint: IndexFingerprint,
    already_valid: bool,
}

#[derive(Debug, Clone, Copy)]
struct CatalogIndex {
    oid: i64,
    table_oid: i64,
    valid: bool,
    ready: bool,
    live: bool,
}

/// Executes one verified concurrent-index statement through a dedicated
/// connection in autocommit mode without releasing the migration advisory lock.
pub(crate) async fn apply_non_transactional_migration(
    client: &Client,
    content: &str,
) -> Result<(), Error> {
    let spec = parse_non_transactional_migration(content).map_err(Error::message)?;
    let expected = prepare_concurrent_index(client, spec).await?;
    if !expected.already_valid {
        client
            .batch_execute(&expected.spec.statement)
            .await
            .map_err(|e| Error::database("", e))?;
    }
    verify_concurrent_index(client, &expected).await
}

async fn prepare_concurrent_index(
    client: &Client,
    spec: ConcurrentIndexSpec,
) -> Result<ExpectedConcurrentIndex, Error> {
    let mut expected = build_expected_concurrent_index(client, spec).await?;

    let Some(actual) =
        find_exact_index(client, &expected.index_schema, &expected.spec.index.name).await?
    else {
        return Ok(expected);
    };

    if actual.table_oid != expected.table.oid {
        return Err(Error::message(format!(
            "concurrent index {}.{} belongs to table OID {}, want {}.{} (OID {})",
            expected.index_schema,
            expected.spec.index.name,
            actual.table_oid,
            expected.table.schema,
            expected.table.name,
            expected.table.oid,
        )));
    }

    if !actual.valid {
        let drop_statement = format!(
            "DROP INDEX CONCURRENTLY {}.{}",
            quote_identifier(&expected.index_schema),
            quote_identifier(&expected.spec.index.name)
        );
        client.batch_execute(&drop_statement).await.map_err(|e| {
            Error::database(
                format!(
                    "dropping invalid concurrent index {}.{}",
                    expected.index_schema, expected.spec.index.name
                ),
                e,
            )
        })?;
        return Ok(expected);
    }

    if !actual.ready || !actual.live {
        return Err(Error::message(format!(
            "concurrent index {}.{} is valid but not ready/live",
            expected.index_schema, expected.spec.index.name
        )));
    }

    let actual_fingerprint = read_index_fingerprint(client, actual.oid).await?;
    let difference = compare_index_fingerprints(&expected.fingerprint, &actual_fingerprint);
    if !difference.is_empty() {
        return Err(Error::message(format!(
            "concurrent index {}.{} has the wrong definition: {difference}",
            expected.index_schema, expected.spec.index.name
        )));
    }

    expected.already_valid = true;
    Ok(expected)
}

async fn verify_concurrent_index(
    client: &Client,
    expected: &ExpectedConcurrentIndex,
) -> Result<(), Error> {
    let Some(actual) =
        find_exact_index(client, &expected.index_schema, &expected.spec.index.name).await?
    else {
        return Err(Error::message(format!(
            "concurrent index {}.{} is missing after creation",
            expected.index_schema, expected.spec.index.name
        )));
    };
    if actual.table_oid != expected.table.oid {
        return Err(Error::message(format!(
            "concurrent index {}.{} targets table OID {} after creation, want {}",
            expected.index_schema, expected.spec.index.name, actual.table_oid, expected.table.oid
        )));
    }
    if !actual.valid || !actual.ready || !actual.live {
        return Err(Error::message(format!(
            "concurrent index {}.{} is invalid or not ready/live after creation",
            expected.index_schema, expected.spec.index.name
        )));
    }
    let actual_fingerprint = read_index_fingerprint(client, actual.oid).await?;
    let difference = compare_index_fingerprints(&expected.fingerprint, &actual_fingerprint);
    if !difference.is_empty() {
        return Err(Error::message(format!(
            "concurrent index {}.{} has the wrong definition after creation: {difference}",
            expected.index_schema, expected.spec.index.name
        )));
    }
    Ok(())
}

async fn build_expected_concurrent_index(
    client: &Client,
    spec: ConcurrentIndexSpec,
) -> Result<ExpectedConcurrentIndex, Error> {
    let table = resolve_concurrent_index_table(client, &spec.table).await?;
    let index_schema = table.schema.clone();
    if !spec.index.schema.is_empty() && spec.index.schema != index_schema {
        return Err(Error::message(format!(
            "concurrent index schema {} differs from target table schema {}",
            quote(spec.index.schema.as_bytes()),
            quote(index_schema.as_bytes()),
        )));
    }

    cleanup_probe_table(client).await?;

    let result = async {
        let create_probe_table = format!(
            "CREATE TEMP TABLE {} (LIKE {}.{})",
            quote_identifier(INDEX_PROBE_TABLE),
            quote_identifier(&table.schema),
            quote_identifier(&table.name),
        );
        client
            .batch_execute(&create_probe_table)
            .await
            .map_err(|e| Error::database("creating concurrent-index probe table", e))?;

        let mut create_probe_index = String::from("CREATE ");
        if spec.unique {
            create_probe_index.push_str("UNIQUE ");
        }
        create_probe_index.push_str("INDEX ");
        create_probe_index.push_str(&quote_identifier(INDEX_PROBE_NAME));
        create_probe_index.push_str(" ON pg_temp.");
        create_probe_index.push_str(&quote_identifier(INDEX_PROBE_TABLE));
        create_probe_index.push(' ');
        create_probe_index.push_str(&spec.probe_suffix);

        client
            .batch_execute(&create_probe_index)
            .await
            .map_err(|e| Error::database("creating expected concurrent-index probe", e))?;

        let row = client
            .query_one(
                "SELECT oid::bigint \
                 FROM pg_catalog.pg_class \
                 WHERE relnamespace = pg_catalog.pg_my_temp_schema() \
                   AND relname = $1 \
                   AND relkind IN ('i', 'I')",
                &[&INDEX_PROBE_NAME],
            )
            .await
            .map_err(|e| Error::database("finding concurrent-index probe", e))?;
        let probe_oid: i64 = row.get(0);

        let mut fingerprint = read_index_fingerprint(client, probe_oid)
            .await
            .map_err(|e| {
                Error::message(format!("reading expected concurrent-index definition: {e}"))
            })?;
        fingerprint.tablespace = spec.tablespace_name.clone();

        Ok(ExpectedConcurrentIndex {
            spec,
            table,
            index_schema,
            fingerprint,
            already_valid: false,
        })
    }
    .await;

    let cleanup_err = cleanup_probe_table(client).await.err();
    match (result, cleanup_err) {
        (Ok(expected), None) => Ok(expected),
        (Ok(_), Some(err)) => Err(err),
        (Err(err), None) => Err(err),
        (Err(err), Some(cerr)) => Err(Error::join(Some(err), Some(cerr)).expect("non-empty")),
    }
}

async fn cleanup_probe_table(client: &Client) -> Result<(), Error> {
    let stmt = format!(
        "DROP TABLE IF EXISTS pg_temp.{}",
        quote_identifier(INDEX_PROBE_TABLE)
    );
    tokio::time::timeout(Duration::from_secs(5), client.batch_execute(&stmt))
        .await
        .map_err(|_| {
            Error::DeadlineExceeded(
                "dropping concurrent-index probe table: context deadline exceeded".to_owned(),
            )
        })?
        .map_err(|e| Error::database("dropping concurrent-index probe table", e))
}

async fn resolve_concurrent_index_table(
    client: &Client,
    identity: &QualifiedIdentifier,
) -> Result<ResolvedTable, Error> {
    let lookup = if identity.schema.is_empty() {
        quote_identifier(&identity.name)
    } else {
        format!(
            "{}.{}",
            quote_identifier(&identity.schema),
            quote_identifier(&identity.name)
        )
    };
    let row = client
        .query_opt(
            "SELECT c.oid::bigint, n.nspname, c.relname \
             FROM pg_catalog.pg_class AS c \
             JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace \
             WHERE c.oid = pg_catalog.to_regclass($1) \
               AND c.relkind IN ('r', 'p', 'm')",
            &[&lookup],
        )
        .await
        .map_err(|e| {
            Error::database(
                format!("resolving concurrent-index target table {lookup}"),
                e,
            )
        })?;

    let Some(row) = row else {
        return Err(Error::message(format!(
            "concurrent-index target table {lookup} does not exist"
        )));
    };
    Ok(ResolvedTable {
        oid: row.get(0),
        schema: row.get(1),
        name: row.get(2),
    })
}

async fn find_exact_index(
    client: &Client,
    schema: &str,
    name: &str,
) -> Result<Option<CatalogIndex>, Error> {
    let row = client
        .query_opt(
            "SELECT c.oid::bigint, i.indrelid::bigint, \
                    i.indisvalid, i.indisready, i.indislive \
             FROM pg_catalog.pg_class AS c \
             JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace \
             JOIN pg_catalog.pg_index AS i ON i.indexrelid = c.oid \
             WHERE n.nspname = $1 \
               AND c.relname = $2 \
               AND c.relkind IN ('i', 'I')",
            &[&schema, &name],
        )
        .await
        .map_err(|e| Error::database(format!("finding concurrent index {schema}.{name}"), e))?;

    Ok(row.map(|r| CatalogIndex {
        oid: r.get(0),
        table_oid: r.get(1),
        valid: r.get(2),
        ready: r.get(3),
        live: r.get(4),
    }))
}

async fn read_index_fingerprint(
    client: &Client,
    index_oid: i64,
) -> Result<IndexFingerprint, Error> {
    let row = client
        .query_one(
            "SELECT i.indisunique, i.indnullsnotdistinct, \
                    am.amname, i.indnkeyatts::int4, i.indnatts::int4, \
                    COALESCE(pg_catalog.pg_get_expr(i.indpred, i.indrelid, false), ''), \
                    COALESCE(c.reloptions, ARRAY[]::text[]), \
                    COALESCE(ts.spcname, '') \
             FROM pg_catalog.pg_index AS i \
             JOIN pg_catalog.pg_class AS c ON c.oid = i.indexrelid \
             JOIN pg_catalog.pg_am AS am ON am.oid = c.relam \
             LEFT JOIN pg_catalog.pg_tablespace AS ts ON ts.oid = c.reltablespace \
             WHERE i.indexrelid = ($1::bigint)::oid",
            &[&index_oid],
        )
        .await
        .map_err(|e| {
            Error::database(
                format!("reading index catalog definition for OID {index_oid}"),
                e,
            )
        })?;

    let unique: bool = row.get(0);
    let nulls_not_distinct: bool = row.get(1);
    let method: String = row.get(2);
    let key_count: i32 = row.get(3);
    let element_count: i32 = row.get(4);
    let predicate: String = row.get(5);
    let mut options: Vec<String> = row.get(6);
    let tablespace: String = row.get(7);
    options.sort();

    let mut elements = Vec::with_capacity(usize::try_from(element_count.max(0)).unwrap_or(0));
    for position in 1..=element_count {
        let elem_row = client
            .query_one(
                "SELECT pg_catalog.pg_get_indexdef(($1::bigint)::oid, $2::int4, false)",
                &[&index_oid, &position],
            )
            .await
            .map_err(|e| {
                Error::database(
                    format!("reading index element {position} for OID {index_oid}"),
                    e,
                )
            })?;
        let element: String = elem_row.get(0);
        elements.push(element.trim().to_owned());
    }

    Ok(IndexFingerprint {
        unique,
        nulls_not_distinct,
        method,
        key_count,
        elements,
        predicate,
        options,
        tablespace,
    })
}

/// Compares two index fingerprints and returns the first human-readable
/// mismatch using Go's exact `compareIndexFingerprints` wording, or `""` if
/// equal.
#[must_use]
pub fn compare_index_fingerprints(want: &IndexFingerprint, got: &IndexFingerprint) -> String {
    if want.unique != got.unique {
        format!("unique = {}, want {}", got.unique, want.unique)
    } else if want.nulls_not_distinct != got.nulls_not_distinct {
        format!(
            "NULLS NOT DISTINCT = {}, want {}",
            got.nulls_not_distinct, want.nulls_not_distinct
        )
    } else if want.method != got.method {
        format!(
            "access method = {}, want {}",
            quote(got.method.as_bytes()),
            quote(want.method.as_bytes()),
        )
    } else if want.key_count != got.key_count {
        format!("key count = {}, want {}", got.key_count, want.key_count)
    } else if want.elements != got.elements {
        format!(
            "ordered key/INCLUDE elements = {}, want {}",
            quote_slice(&got.elements),
            quote_slice(&want.elements),
        )
    } else if want.predicate != got.predicate {
        format!(
            "predicate = {}, want {}",
            quote(got.predicate.as_bytes()),
            quote(want.predicate.as_bytes()),
        )
    } else if want.options != got.options {
        format!(
            "storage options = {}, want {}",
            quote_slice(&got.options),
            quote_slice(&want.options),
        )
    } else if want.tablespace != got.tablespace {
        format!(
            "tablespace = {}, want {}",
            quote(got.tablespace.as_bytes()),
            quote(want.tablespace.as_bytes()),
        )
    } else {
        String::new()
    }
}

fn quote_slice(items: &[String]) -> String {
    let mut out = String::from("[");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&quote(item.as_bytes()));
    }
    out.push(']');
    out
}
