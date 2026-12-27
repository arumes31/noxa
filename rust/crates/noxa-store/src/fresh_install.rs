//! Fresh-database install generation check and claim (port of
//! `internal/store/fresh_install.go`).

use crate::error::Error;
use crate::store::Store;

/// Current install generation marker written to `public.noxa_install_generation`.
pub const INSTALL_GENERATION: &str = "roles-v1";

impl Store {
    /// Claims an empty database for `roles-v1`, or verifies a prior claim.
    /// Rejects databases from earlier releases with [`Error::FreshDatabaseRequired`].
    pub async fn ensure_fresh_install(&self) -> Result<(), Error> {
        let mut client = self.get_client("checking install generation").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("starting install generation transaction", e))?;

        let result: Result<(), Error> = async {
            let row = tx
                .query_one(
                    "SELECT \
                        pg_catalog.to_regclass('public.noxa_install_generation') IS NOT NULL, \
                        EXISTS (SELECT 1 FROM pg_catalog.pg_class c \
                            JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                            WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p'))",
                    &[],
                )
                .await
                .map_err(|e| Error::database("checking install generation", e))?;

            let marker: bool = row.get(0);
            let existing_tables: bool = row.get(1);

            if marker {
                let gen_row = tx
                    .query_one("SELECT generation FROM public.noxa_install_generation", &[])
                    .await
                    .map_err(|e| Error::database("reading install generation", e))?;
                let generation: String = gen_row.get(0);
                if generation != INSTALL_GENERATION {
                    return Err(Error::FreshDatabaseRequired);
                }
                return Ok(());
            }

            if existing_tables {
                return Err(Error::FreshDatabaseRequired);
            }

            tx.batch_execute(
                "CREATE TABLE public.noxa_install_generation ( \
                    generation TEXT PRIMARY KEY CHECK (generation = 'roles-v1') \
                 )",
            )
            .await
            .map_err(|e| Error::database("creating install generation", e))?;

            tx.execute(
                "INSERT INTO public.noxa_install_generation (generation) VALUES ($1)",
                &[&INSTALL_GENERATION],
            )
            .await
            .map_err(|e| Error::database("recording install generation", e))?;

            Ok(())
        }
        .await;

        if let Err(err) = result {
            let _ = tx.rollback().await;
            return Err(err);
        }

        tx.commit()
            .await
            .map_err(|e| Error::database("committing install generation", e))?;
        Ok(())
    }

    /// Verifies the `roles-v1` install marker without writing.
    pub async fn check_fresh_install(&self) -> Result<(), Error> {
        let client = self.get_client("checking install generation").await?;
        let row = client
            .query_one(
                "SELECT pg_catalog.to_regclass('public.noxa_install_generation') IS NOT NULL",
                &[],
            )
            .await
            .map_err(|e| Error::database("checking install generation", e))?;
        let marker: bool = row.get(0);
        if !marker {
            return Err(Error::FreshDatabaseRequired);
        }

        let gen_row = client
            .query_opt("SELECT generation FROM public.noxa_install_generation", &[])
            .await
            .map_err(|e| Error::database("checking install generation", e))?;
        let Some(gen_row) = gen_row else {
            return Err(Error::FreshDatabaseRequired);
        };
        let generation: String = gen_row.get(0);
        if generation != INSTALL_GENERATION {
            return Err(Error::FreshDatabaseRequired);
        }
        Ok(())
    }
}
