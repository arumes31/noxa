//! Read-only runtime schema and privilege boundary verification (port of
//! `internal/store/runtime_schema.go`).

use std::collections::HashMap;

use crate::error::Error;
use crate::store::{Store, applied_migrations_on, load_embedded_migrations};

impl Store {
    /// Read-only verification that the database has the `roles-v1` install
    /// marker, matches every embedded migration filename and SHA-256 checksum,
    /// and has validated chat plaintext-prohibition constraints.
    pub async fn check_schema(&self) -> Result<(), Error> {
        self.check_fresh_install().await?;
        let migrations = load_embedded_migrations();
        let client = self.get_client("reading migration ledger").await?;
        let applied = client
            .answered(applied_migrations_on(&***client.object()))
            .await
            .map_err(|e| {
                Error::message(format!(
                    "reading migration ledger; run noxa-migrate offline: {e}"
                ))
            })?;

        if applied.len() != migrations.len() {
            return Err(Error::message(
                "database schema differs from this binary; run the matching noxa-migrate offline",
            ));
        }

        let expected: HashMap<&str, &str> = migrations
            .iter()
            .map(|m| (m.filename.as_str(), m.checksum.as_str()))
            .collect();

        for record in &applied {
            let Some(&expected_checksum) = expected.get(record.filename.as_str()) else {
                return Err(Error::message(format!(
                    "migration {} is missing or has checksum drift; inspect with noxa-migrate offline",
                    record.filename
                )));
            };
            if record.checksum.as_deref() != Some(expected_checksum) {
                return Err(Error::message(format!(
                    "migration {} is missing or has checksum drift; inspect with noxa-migrate offline",
                    record.filename
                )));
            }
        }

        let row = client
            .query_one(
                "SELECT count(*) = 2 AND bool_and(convalidated) \
                 FROM pg_catalog.pg_constraint \
                 WHERE conrelid = 'public.chat_messages'::regclass \
                   AND conname IN ('chat_messages_no_plaintext', 'chat_messages_sealed')",
                &[],
            )
            .await
            .map_err(|e| Error::database("checking chat plaintext constraints", e))?;
        let sealed: Option<bool> = row.get(0);
        if !sealed.unwrap_or(false) {
            return Err(Error::message(
                "chat plaintext constraints require offline backfill and validation",
            ));
        }
        Ok(())
    }

    /// Fails closed for owner/superuser connections, role escalation, schema
    /// creation, TEMP creation, and mutable migration ledgers.
    pub async fn check_runtime_privileges(&self) -> Result<(), Error> {
        const QUERY: &str = "SELECT \
 EXISTS (SELECT 1 FROM pg_catalog.pg_roles r WHERE \
   pg_catalog.pg_has_role(current_user, r.oid, 'MEMBER') AND \
   (r.rolsuper OR r.rolcreaterole OR r.rolcreatedb OR r.rolreplication OR r.rolbypassrls \
    OR r.rolname IN ('pg_read_server_files','pg_write_server_files','pg_execute_server_program'))) \
 OR EXISTS (SELECT 1 FROM pg_catalog.pg_database d WHERE d.datname=current_database() \
   AND pg_catalog.pg_has_role(current_user,d.datdba,'MEMBER')) \
 OR pg_catalog.has_database_privilege(current_user, current_database(), 'CREATE') \
 OR pg_catalog.has_database_privilege(current_user, current_database(), 'TEMP') \
 OR EXISTS (SELECT 1 FROM pg_catalog.pg_namespace n WHERE n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' \
   AND (pg_catalog.has_schema_privilege(current_user, n.oid, 'CREATE') \
     OR pg_catalog.pg_has_role(current_user,n.nspowner,'MEMBER'))) \
 OR EXISTS (SELECT 1 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace \
   WHERE n.nspname='public' AND pg_catalog.pg_has_role(current_user,c.relowner,'MEMBER')) \
 OR EXISTS (SELECT 1 FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace \
   WHERE n.nspname='public' AND pg_catalog.pg_has_role(current_user,p.proowner,'MEMBER')) \
 OR pg_catalog.has_table_privilege(current_user, 'public.schema_migrations', 'INSERT,UPDATE,DELETE,TRUNCATE,TRIGGER') \
 OR pg_catalog.has_table_privilege(current_user, 'public.noxa_install_generation', 'INSERT,UPDATE,DELETE,TRUNCATE,TRIGGER')";

        let client = self
            .get_client("checking runtime database privileges")
            .await?;
        let row = client
            .query_one(QUERY, &[])
            .await
            .map_err(|e| Error::database("checking runtime database privileges", e))?;
        let is_unsafe: bool = row.get(0);
        if is_unsafe {
            return Err(Error::message(
                "runtime database role has administrative privileges; use the separate DML-only role and keep migration credentials offline",
            ));
        }
        Ok(())
    }

    /// Runs the full serving-process runtime schema check: [`Self::check_schema`]
    /// followed by [`Self::check_runtime_privileges`].
    pub async fn verify_runtime_schema(&self) -> Result<(), Error> {
        self.check_schema().await?;
        self.check_runtime_privileges().await
    }
}
