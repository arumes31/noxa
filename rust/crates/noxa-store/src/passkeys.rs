//! WebAuthn passkey credential persistence (port of `internal/store/passkeys.go`).

use time::OffsetDateTime;

use crate::devices::normalize_device_name;
use crate::error::Error;
use crate::olm_rosters::lock_olm_rosters;
use crate::store::Store;

const PASSKEY_COLUMNS: &str = "credential_id, principal, user_handle, device_id, name, \
    credential::text, created_at, last_used_at, dm_certificate";

/// Stored WebAuthn credential record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passkey {
    pub credential_id: Vec<u8>,
    pub principal: String,
    pub user_handle: Vec<u8>,
    pub device_id: String,
    pub name: String,
    pub credential: Vec<u8>,
    pub dm_certificate: Vec<u8>,
    pub created_at: OffsetDateTime,
    pub last_used_at: Option<OffsetDateTime>,
}

fn scan_passkey(row: &tokio_postgres::Row) -> Passkey {
    let credential_json: String = row.get(5);
    let dm_certificate: Option<Vec<u8>> = row.get(8);
    Passkey {
        credential_id: row.get(0),
        principal: row.get(1),
        user_handle: row.get(2),
        device_id: row.get(3),
        name: row.get(4),
        credential: credential_json.into_bytes(),
        created_at: row.get(6),
        last_used_at: row.get(7),
        dm_certificate: dm_certificate.unwrap_or_default(),
    }
}

impl Store {
    /// Returns the account's WebAuthn user handle, generating a random 32-byte
    /// handle when the account has no passkeys yet.
    pub async fn passkey_user_handle(&self, principal: &str) -> Result<Vec<u8>, Error> {
        let client = self.get_client("loading passkey user handle").await?;
        let row = client
            .query_opt(
                "SELECT user_handle FROM webauthn_credentials WHERE principal = $1 ORDER BY id LIMIT 1",
                &[&principal],
            )
            .await
            .map_err(|e| Error::database("loading passkey user handle", e))?;
        if let Some(row) = row {
            return Ok(row.get(0));
        }
        let mut handle = vec![0u8; 32];
        getrandom::fill(&mut handle)
            .map_err(|e| Error::message(format!("generating passkey user handle: {e}")))?;
        Ok(handle)
    }

    /// Stores a verified WebAuthn credential for an active device of `p.principal`.
    pub async fn add_passkey(&self, p: &Passkey) -> Result<(), Error> {
        let credential_str = std::str::from_utf8(&p.credential)
            .map_err(|e| Error::message(format!("adding passkey: invalid credential JSON: {e}")))?;
        let mut client = self.get_client("adding passkey").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("adding passkey", e))?;

        let body_res: Result<(), Error> = async {
            let _ = lock_olm_rosters(&tx, std::slice::from_ref(&p.principal)).await?;
            let existing = tx
                .query_opt(
                    "SELECT user_handle FROM webauthn_credentials WHERE principal = $1 ORDER BY id LIMIT 1",
                    &[&p.principal],
                )
                .await
                .map_err(|e| Error::database("adding passkey", e))?;
            if let Some(row) = existing {
                let handle: Vec<u8> = row.get(0);
                if handle != p.user_handle {
                    return Err(Error::PasskeyHandleConflict);
                }
            }

            let name = normalize_device_name(&p.name);
            let dm_cert: Option<&[u8]> =
                (!p.dm_certificate.is_empty()).then_some(p.dm_certificate.as_slice());
            let inserted = tx
                .execute(
                    "INSERT INTO webauthn_credentials \
                     (credential_id, principal, user_handle, device_id, name, credential, dm_certificate) \
                     SELECT $1, $2, $3, $4, $5, $6::text::jsonb, $7 FROM user_devices \
                     WHERE device_id = $4 AND principal = $2 AND revoked_at IS NULL",
                    &[
                        &p.credential_id,
                        &p.principal,
                        &p.user_handle,
                        &p.device_id,
                        &name,
                        &credential_str,
                        &dm_cert,
                    ],
                )
                .await
                .map_err(|e| Error::database("adding passkey", e))?;
            if inserted != 1 {
                return Err(Error::DeviceNotFound);
            }
            Ok(())
        }
        .await;

        if let Err(err) = body_res {
            let _ = tx.rollback().await;
            return Err(err);
        }
        tx.commit()
            .await
            .map_err(|e| Error::database("adding passkey", e))?;
        Ok(())
    }

    /// Lists the account's passkeys, oldest first.
    pub async fn passkeys(&self, principal: &str) -> Result<Vec<Passkey>, Error> {
        let client = self.get_client("listing passkeys").await?;
        let q = format!(
            "SELECT {PASSKEY_COLUMNS} FROM webauthn_credentials WHERE principal = $1 ORDER BY id"
        );
        let rows = client
            .query(&q, &[&principal])
            .await
            .map_err(|e| Error::database("listing passkeys", e))?;
        Ok(rows.iter().map(scan_passkey).collect())
    }

    /// Lists the passkeys belonging to a WebAuthn user handle, oldest first.
    pub async fn passkeys_by_handle(&self, handle: &[u8]) -> Result<Vec<Passkey>, Error> {
        let client = self.get_client("listing passkeys").await?;
        let q = format!(
            "SELECT {PASSKEY_COLUMNS} FROM webauthn_credentials WHERE user_handle = $1 ORDER BY id"
        );
        let rows = client
            .query(&q, &[&handle])
            .await
            .map_err(|e| Error::database("listing passkeys", e))?;
        Ok(rows.iter().map(scan_passkey).collect())
    }

    /// Updates the stored credential JSON (sign counter and flags) and stamps
    /// `last_used_at`.
    pub async fn record_passkey_use(
        &self,
        credential_id: &[u8],
        credential: &[u8],
    ) -> Result<(), Error> {
        let credential_str = std::str::from_utf8(credential).map_err(|e| {
            Error::message(format!(
                "recording passkey use: invalid credential JSON: {e}"
            ))
        })?;
        let client = self.get_client("recording passkey use").await?;
        client
            .execute(
                "UPDATE webauthn_credentials SET credential = $2::text::jsonb, last_used_at = now() \
                 WHERE credential_id = $1",
                &[&credential_id, &credential_str],
            )
            .await
            .map_err(|e| Error::database("recording passkey use", e))?;
        Ok(())
    }

    /// Deletes one passkey belonging to `principal`, serialized with
    /// passkey-authorized device creation under the principal's Olm roster lock.
    pub async fn delete_passkey(&self, principal: &str, credential_id: &[u8]) -> Result<(), Error> {
        let mut client = self.get_client("deleting passkey").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("deleting passkey", e))?;

        let body_res: Result<(), Error> = async {
            let _ = lock_olm_rosters(&tx, &[principal.to_owned()]).await?;
            let deleted = tx
                .execute(
                    "DELETE FROM webauthn_credentials WHERE principal = $1 AND credential_id = $2",
                    &[&principal, &credential_id],
                )
                .await
                .map_err(|e| Error::database("deleting passkey", e))?;
            if deleted != 1 {
                return Err(Error::PasskeyNotFound);
            }
            Ok(())
        }
        .await;

        if let Err(err) = body_res {
            let _ = tx.rollback().await;
            return Err(err);
        }
        tx.commit()
            .await
            .map_err(|e| Error::database("deleting passkey", e))?;
        Ok(())
    }
}
