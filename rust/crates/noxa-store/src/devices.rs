//! Linked account device persistence, canonical Ed25519 PEM keys, signed
//! revocations, and idle expiry (port of `internal/store/devices.go`).

use base64::Engine as _;
use base64::alphabet::STANDARD as B64_ALPHA;
use base64::engine::general_purpose::{GeneralPurpose, PAD, STANDARD};
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;
use tokio_postgres::types::ToSql;

use crate::error::Error;
use crate::olm_pending::CLOSE_ENDED_DEVICE_DELIVERIES;
use crate::olm_rosters::{
    bump_mutation_principals, bump_olm_roster, lock_mutation_principals_limited, lock_olm_rosters,
};
use crate::store::{Store, new_uuid_v4};

/// Device kind for native desktop clients.
pub const DEVICE_KIND_DESKTOP: &str = "desktop";

/// Device kind for web clients.
pub const DEVICE_KIND_WEB: &str = "web";

/// Device revocation reasons.
pub const DEVICE_REVOKED_BY_USER: &str = "user";
pub const DEVICE_REVOKED_BY_ADMIN_RESET: &str = "admin_reset";
pub const DEVICE_REVOKED_IDLE: &str = "idle";
pub const DEVICE_REVOKED_BY_INTEGRATION: &str = "integration";

const DEVICE_REVOCATION_WINDOW: &str = "90 days";

const GO_PEM_BASE64: GeneralPurpose =
    GeneralPurpose::new(&B64_ALPHA, PAD.with_decode_allow_trailing_bits(true));

pub(crate) const DEVICE_COLUMNS: &str = "device_id, principal, COALESCE(user_id, 0), kind, name, \
    ed25519_public, x25519_public, first_device, approved_by, approval_signature, created_at, \
    last_seen_at, expiry_warned_at, revoked_at, revoked_reason, passkey_proof, key_proven, \
    key_claim";

/// One linked device of an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub device_id: String,
    pub principal: String,
    /// `0` for linked guests.
    pub user_id: i64,
    pub kind: String,
    pub name: String,
    pub ed25519_public: String,
    pub x25519_public: String,
    pub first_device: bool,
    pub approved_by: String,
    pub approval_signature: Vec<u8>,
    pub passkey_proof: Vec<u8>,
    pub created_at: OffsetDateTime,
    pub last_seen_at: OffsetDateTime,
    pub expiry_warned_at: Option<OffsetDateTime>,
    pub revoked_at: Option<OffsetDateTime>,
    pub revoked_reason: String,
    pub key_unproven: bool,
    pub key_claim: Vec<u8>,
}

impl Device {
    /// Reports whether the device is not revoked.
    #[must_use]
    pub fn active(&self) -> bool {
        self.revoked_at.is_none()
    }
}

/// Parameters describing a device to register with [`Store::add_device`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewDevice {
    pub principal: String,
    pub user_id: i64,
    pub kind: String,
    pub name: String,
    pub ed25519_public: String,
    pub x25519_public: String,
    pub approved_by: String,
    pub approval_signature: Vec<u8>,
    pub passkey_proof: Vec<u8>,
    pub require_credential_id: Option<Vec<u8>>,
    pub key_unproven: bool,
}

/// Revoking device's signature over `netproto.DeviceRevocationTranscript`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SignedRevocation {
    pub signer_device_id: String,
    pub signed_at: i64,
    pub signature: Vec<u8>,
}

/// A revoked device as listed by the key directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRevocation {
    pub device_id: String,
    pub ed25519_public: String,
    pub x25519_public: String,
    pub revoked_at: OffsetDateTime,
    pub reason: String,
    pub signed: SignedRevocation,
}

pub(crate) fn scan_device(row: &tokio_postgres::Row) -> Device {
    let approval_signature: Option<Vec<u8>> = row.get(9);
    let passkey_proof: Option<Vec<u8>> = row.get(15);
    let proven: bool = row.get(16);
    let key_claim: Option<Vec<u8>> = row.get(17);
    Device {
        device_id: row.get(0),
        principal: row.get(1),
        user_id: row.get(2),
        kind: row.get(3),
        name: row.get(4),
        ed25519_public: row.get(5),
        x25519_public: row.get(6),
        first_device: row.get(7),
        approved_by: row.get(8),
        approval_signature: approval_signature.unwrap_or_default(),
        created_at: row.get(10),
        last_seen_at: row.get(11),
        expiry_warned_at: row.get(12),
        revoked_at: row.get(13),
        revoked_reason: row.get(14),
        passkey_proof: passkey_proof.unwrap_or_default(),
        key_unproven: !proven,
        key_claim: key_claim.unwrap_or_default(),
    }
}

/// Trims whitespace, collapses internal runs of whitespace to single spaces,
/// defaults empty names to `"Device"`, and bounds the result to 64 Unicode
/// scalar values.
#[must_use]
pub fn normalize_device_name(name: &str) -> String {
    let mut normalized = String::new();
    for (i, field) in name.split_whitespace().enumerate() {
        if i > 0 {
            normalized.push(' ');
        }
        normalized.push_str(field);
    }
    if normalized.is_empty() {
        return "Device".to_owned();
    }
    normalized.chars().take(64).collect()
}

/// Decodes the first valid PEM block in `data`, matching Go's
/// `encoding/pem.Decode`. Returns `(block_type, has_headers, bytes)`.
pub(crate) fn pem_decode(data: &[u8]) -> Option<(String, bool, Vec<u8>)> {
    const BEGIN: &[u8] = b"-----BEGIN ";
    const END: &[u8] = b"\n-----END ";
    const END_OF_LINE: &[u8] = b"-----";

    fn find(data: &[u8], what: &[u8]) -> Option<usize> {
        data.windows(what.len()).position(|w| w == what)
    }

    fn get_line(data: &[u8]) -> (&[u8], &[u8], usize) {
        let (mut end, next) = match data.iter().position(|&b| b == b'\n') {
            Some(at) => (at, at + 1),
            None => (data.len(), data.len()),
        };
        if next > end && end > 0 && data[end - 1] == b'\r' {
            end -= 1;
        }
        let mut line = &data[..end];
        while let [head @ .., b' ' | b'\t'] = line {
            line = head;
        }
        (line, &data[next..], next)
    }

    let mut rest = data;
    let mut end_trailer_index: isize = 0;
    loop {
        let start = usize::try_from(end_trailer_index).unwrap_or(0);
        rest = rest.get(start..)?;

        let mut end_index = find(rest, END)? as isize;
        end_trailer_index = end_index + END.len() as isize;
        let before = &rest[..end_index as usize];
        let Some(begin_index) = before.windows(BEGIN.len()).rposition(|w| w == BEGIN) else {
            continue;
        };
        if begin_index > 0 && rest[begin_index - 1] != b'\n' {
            continue;
        }
        let skip = begin_index + BEGIN.len();
        rest = &rest[skip..];
        end_index -= skip as isize;
        end_trailer_index -= skip as isize;

        let (type_line, after, consumed) = get_line(rest);
        rest = after;
        end_index -= consumed as isize;
        end_trailer_index -= consumed as isize;
        let Some(kind) = type_line.strip_suffix(END_OF_LINE) else {
            continue;
        };

        let mut has_headers = false;
        loop {
            if rest.is_empty() {
                return None;
            }
            let (line, next, consumed) = get_line(rest);
            if !line.contains(&b':') {
                break;
            }
            has_headers = true;
            rest = next;
            end_index -= consumed as isize;
            end_trailer_index -= consumed as isize;
        }
        if has_headers {
            let (line, next, consumed) = get_line(rest);
            if !line.is_empty() {
                continue;
            }
            rest = next;
            end_index -= consumed as isize;
            end_trailer_index -= consumed as isize;
        }

        let Some(end_trailer) = usize::try_from(end_trailer_index)
            .ok()
            .and_then(|at| rest.get(at..))
        else {
            continue;
        };
        let end_trailer_len = kind.len() + END_OF_LINE.len();
        if end_trailer.len() < end_trailer_len {
            continue;
        }
        let (end_trailer, rest_of_end_line) = end_trailer.split_at(end_trailer_len);
        if !end_trailer.starts_with(kind) || !end_trailer.ends_with(END_OF_LINE) {
            continue;
        }
        if !get_line(rest_of_end_line).0.is_empty() {
            continue;
        }

        let mut bytes = Vec::new();
        if end_index > 0 {
            let b64: Vec<u8> = rest[..end_index as usize]
                .iter()
                .copied()
                .filter(|&b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                .collect();
            match GO_PEM_BASE64.decode(&b64) {
                Ok(decoded) => bytes = decoded,
                Err(_) => continue,
            }
        }
        return Some((
            String::from_utf8_lossy(kind).into_owned(),
            has_headers,
            bytes,
        ));
    }
}

/// Returns the canonical PEM spelling of an Ed25519 public key (matching Go's
/// `CanonicalDeviceKey`), or `None` if `public_key_pem` is not a header-free
/// 32-byte `PUBLIC KEY` PEM block.
#[must_use]
pub fn canonical_device_key(public_key_pem: &str) -> Option<String> {
    let (block_type, has_headers, bytes) = pem_decode(public_key_pem.as_bytes())?;
    if block_type != "PUBLIC KEY" || has_headers || bytes.len() != 32 {
        return None;
    }
    Some(format!(
        "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
        STANDARD.encode(&bytes)
    ))
}

/// Derives the key-based account unique ID (double standard base64 of SHA-256
/// of the raw 32-byte key), matching `auth.UniqueIDFromPublicKey`.
#[must_use]
pub(crate) fn device_key_unique_id(public_key_pem: &str) -> Option<String> {
    let (block_type, has_headers, bytes) = pem_decode(public_key_pem.as_bytes())?;
    if block_type != "PUBLIC KEY" || has_headers || bytes.len() != 32 {
        return None;
    }
    let digest = Sha256::digest(&bytes);
    let first = STANDARD.encode(digest);
    Some(STANDARD.encode(first.as_bytes()))
}

fn revoking_devices(update: &str) -> String {
    ending_devices(update, true)
}

fn ending_devices(update: &str, remove_passkeys: bool) -> String {
    let drop = if remove_passkeys {
        "dropped AS (DELETE FROM webauthn_credentials w USING revoked WHERE w.device_id = revoked.device_id),"
    } else {
        ""
    };
    format!(
        "WITH revoked AS ({update}), \
         {drop} \
         unsubscribed AS (DELETE FROM push_subscriptions p USING revoked WHERE p.device_id = revoked.device_id), \
         closed AS ({CLOSE_ENDED_DEVICE_DELIVERIES}), \
         forgotten AS (DELETE FROM device_history_chunks h USING revoked WHERE h.device_id = revoked.device_id), \
         unspooled AS (DELETE FROM offline_messages o USING revoked \
             WHERE o.to_user_id = revoked.user_id AND o.to_device_id = revoked.device_id AND o.delivered_at IS NULL) \
         SELECT {DEVICE_COLUMNS} FROM revoked ORDER BY created_at, id"
    )
}

impl Store {
    /// Registers a device under the principal's active-device limit.
    /// The principal's first active device is marked as `first_device = true`.
    pub async fn add_device(&self, mut d: NewDevice, limit: i64) -> Result<Device, Error> {
        if d.principal.is_empty() || d.ed25519_public.is_empty() {
            return Err(Error::message(
                "adding device: principal and identity key are required",
            ));
        }
        if d.kind != DEVICE_KIND_DESKTOP && d.kind != DEVICE_KIND_WEB {
            return Err(Error::message(format!(
                "adding device: invalid kind {:?}",
                d.kind
            )));
        }

        let submitted = d.ed25519_public.clone();
        if let Some(canonical) = canonical_device_key(&d.ed25519_public) {
            d.ed25519_public = canonical;
        }

        let mut client = self.get_client("adding device").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("adding device", e))?;

        let body_res: Result<Device, Error> = async {
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended('user_devices:' || $1, 0))",
                &[&d.principal],
            )
            .await
            .map_err(|e| Error::database("adding device: locking principal", e))?;

            let mut rosters = vec![d.principal.clone()];
            let mut claimants = Vec::new();
            if !d.key_unproven {
                let rows = tx
                    .query(
                        "SELECT DISTINCT principal FROM user_devices \
                         WHERE NOT key_proven AND principal <> $3 \
                           AND (ed25519_public = $1 OR ed25519_public = $2)",
                        &[&d.ed25519_public, &submitted, &d.principal],
                    )
                    .await
                    .map_err(|e| Error::database("adding device", e))?;
                for row in rows {
                    claimants.push(row.get::<_, String>(0));
                }
                rosters.extend(claimants.iter().cloned());
            }

            let _ = lock_olm_rosters(&tx, &rosters).await?;

            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtextextended('user_devices_key:' || $1, 0))",
                &[&d.ed25519_public],
            )
            .await
            .map_err(|e| Error::database("adding device: locking key", e))?;

            if let Some(ref cred_id) = d.require_credential_id {
                let present: bool = tx
                    .query_one(
                        "SELECT EXISTS(SELECT 1 FROM webauthn_credentials WHERE principal = $1 AND credential_id = $2)",
                        &[&d.principal, cred_id],
                    )
                    .await
                    .map_err(|e| Error::database("adding device", e))?
                    .get(0);
                if !present {
                    return Err(Error::PasskeyNotFound);
                }
            }

            if !claimants.is_empty() {
                tx.execute(
                    "DELETE FROM user_devices \
                     WHERE NOT key_proven AND principal = ANY($3) \
                       AND (ed25519_public = $1 OR ed25519_public = $2)",
                    &[&d.ed25519_public, &submitted, &claimants],
                )
                .await
                .map_err(|e| Error::database("adding device", e))?;
                for p in &claimants {
                    bump_olm_roster(&tx, p).await?;
                }
            }

            let exists: bool = tx
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM user_devices WHERE ed25519_public = $1 OR ed25519_public = $2)",
                    &[&d.ed25519_public, &submitted],
                )
                .await
                .map_err(|e| Error::database("adding device", e))?
                .get(0);
            if exists {
                return Err(Error::DeviceKeyInUse);
            }

            if let Some(derived) = device_key_unique_id(&d.ed25519_public) {
                let identity: bool = tx
                    .query_one(
                        "SELECT EXISTS(SELECT 1 FROM users WHERE unique_id <> $1 \
                         AND (unique_id = $2 OR ((public_key = $3 OR public_key = $4) AND (public_key_proven OR $5))))",
                        &[
                            &d.principal,
                            &derived,
                            &d.ed25519_public,
                            &submitted,
                            &d.key_unproven,
                        ],
                    )
                    .await
                    .map_err(|e| Error::database("adding device", e))?
                    .get(0);
                if identity {
                    return Err(Error::DeviceKeyInUse);
                }
            }

            let active: i64 = tx
                .query_one(
                    "SELECT count(*) FROM user_devices WHERE principal = $1 AND revoked_at IS NULL",
                    &[&d.principal],
                )
                .await
                .map_err(|e| Error::database("adding device: counting devices", e))?
                .get(0);
            if limit > 0 && active >= limit {
                return Err(Error::DeviceLimit);
            }

            let device_id = new_uuid_v4()?;
            let user_id: Option<i64> = (d.user_id > 0).then_some(d.user_id);
            let name = normalize_device_name(&d.name);
            let first_device = active == 0;
            let approval_sig: Option<&[u8]> =
                (!d.approval_signature.is_empty()).then_some(d.approval_signature.as_slice());
            let passkey_proof: Option<&[u8]> =
                (!d.passkey_proof.is_empty()).then_some(d.passkey_proof.as_slice());
            let proven = !d.key_unproven;

            let insert_q = format!(
                "INSERT INTO user_devices \
                 (device_id, principal, user_id, kind, name, ed25519_public, x25519_public, \
                  first_device, approved_by, approval_signature, passkey_proof, key_proven) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
                 RETURNING {DEVICE_COLUMNS}"
            );
            let row = tx
                .query_one(
                    &insert_q,
                    &[
                        &device_id,
                        &d.principal,
                        &user_id,
                        &d.kind,
                        &name,
                        &d.ed25519_public,
                        &d.x25519_public,
                        &first_device,
                        &d.approved_by,
                        &approval_sig,
                        &passkey_proof,
                        &proven,
                    ],
                )
                .await
                .map_err(|e| Error::database("adding device", e))?;
            let device = scan_device(&row);
            bump_olm_roster(&tx, &d.principal).await?;
            Ok(device)
        }
        .await;

        let device = match body_res {
            Ok(dev) => dev,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("adding device", e))?;
        Ok(device)
    }

    /// Marks that a session signed for the device's key.
    pub async fn mark_device_key_proven(&self, device_id: &str) -> Result<(), Error> {
        let client = self.get_client("marking device key proven").await?;
        client
            .execute(
                "UPDATE user_devices SET key_proven = TRUE WHERE device_id = $1",
                &[&device_id],
            )
            .await
            .map_err(|e| Error::database("marking device key proven", e))?;
        Ok(())
    }

    /// Stores an active device's own 64-byte key claim.
    pub async fn set_device_key_claim(
        &self,
        principal: &str,
        device_id: &str,
        claim: &[u8],
    ) -> Result<Device, Error> {
        let client = self.get_client("storing device key claim").await?;
        let q = format!(
            "UPDATE user_devices SET key_claim = $3 \
             WHERE principal = $1 AND device_id = $2 AND revoked_at IS NULL \
             RETURNING {DEVICE_COLUMNS}"
        );
        let row = client
            .query_opt(&q, &[&principal, &device_id, &claim])
            .await
            .map_err(|e| Error::database("storing device key claim", e))?;
        row.as_ref().map(scan_device).ok_or(Error::DeviceNotFound)
    }

    /// Returns the device registered with `ed25519_public` (revoked or not).
    pub async fn device_by_key(&self, ed25519_public: &str) -> Result<Device, Error> {
        let canonical =
            canonical_device_key(ed25519_public).unwrap_or_else(|| ed25519_public.to_owned());
        let client = self.get_client("loading device").await?;
        let q = format!(
            "SELECT {DEVICE_COLUMNS} FROM user_devices \
             WHERE ed25519_public = $1 OR ed25519_public = $2 \
             ORDER BY ed25519_public = $1 DESC LIMIT 1"
        );
        let row = client
            .query_opt(&q, &[&canonical, &ed25519_public])
            .await
            .map_err(|e| Error::database("loading device", e))?;
        row.as_ref().map(scan_device).ok_or(Error::DeviceNotFound)
    }

    /// Returns the principal's device by ID (revoked or not).
    pub async fn device_by_id(&self, principal: &str, device_id: &str) -> Result<Device, Error> {
        let client = self.get_client("loading device").await?;
        let q = format!(
            "SELECT {DEVICE_COLUMNS} FROM user_devices WHERE principal = $1 AND device_id = $2"
        );
        let row = client
            .query_opt(&q, &[&principal, &device_id])
            .await
            .map_err(|e| Error::database("loading device", e))?;
        row.as_ref().map(scan_device).ok_or(Error::DeviceNotFound)
    }

    /// Lists the principal's devices, oldest first.
    pub async fn list_devices(
        &self,
        principal: &str,
        include_revoked: bool,
    ) -> Result<Vec<Device>, Error> {
        let client = self.get_client("listing devices").await?;
        let mut q = format!("SELECT {DEVICE_COLUMNS} FROM user_devices WHERE principal = $1");
        if !include_revoked {
            q.push_str(" AND revoked_at IS NULL");
        }
        q.push_str(" ORDER BY created_at, id");
        let rows = client
            .query(&q, &[&principal])
            .await
            .map_err(|e| Error::database("listing devices", e))?;
        Ok(rows.iter().map(scan_device).collect())
    }

    /// Records activity on an active device and clears any pending idle-expiry
    /// warning.
    pub async fn touch_device(&self, device_id: &str, at: OffsetDateTime) -> Result<(), Error> {
        let client = self.get_client("touching device").await?;
        client
            .execute(
                "UPDATE user_devices SET last_seen_at = GREATEST(last_seen_at, $2), expiry_warned_at = NULL \
                 WHERE device_id = $1 AND revoked_at IS NULL",
                &[&device_id, &at],
            )
            .await
            .map_err(|e| Error::database("touching device", e))?;
        Ok(())
    }

    /// Changes an active device's display name.
    pub async fn rename_device(
        &self,
        principal: &str,
        device_id: &str,
        name: &str,
    ) -> Result<Device, Error> {
        let normalized = normalize_device_name(name);
        let client = self.get_client("renaming device").await?;
        let q = format!(
            "UPDATE user_devices SET name = $3 \
             WHERE principal = $1 AND device_id = $2 AND revoked_at IS NULL \
             RETURNING {DEVICE_COLUMNS}"
        );
        let row = client
            .query_opt(&q, &[&principal, &device_id, &normalized])
            .await
            .map_err(|e| Error::database("renaming device", e))?;
        row.as_ref().map(scan_device).ok_or(Error::DeviceNotFound)
    }

    /// Signs out a device: invalidates its key and clears push/history/Olm
    /// pending state while retaining passkeys.
    pub async fn sign_out_device(&self, principal: &str, device_id: &str) -> Result<Device, Error> {
        let mut client = self.get_client("signing out device").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("signing out device", e))?;

        let body_res: Result<Device, Error> = async {
            let _ = lock_olm_rosters(&tx, &[principal.to_owned()]).await?;
            let q = ending_devices(
                "UPDATE user_devices SET revoked_at = now(), revoked_reason = 'user' \
                 WHERE principal = $1 AND device_id = $2 AND revoked_at IS NULL RETURNING *",
                false,
            );
            let row = tx
                .query_opt(&q, &[&principal, &device_id])
                .await
                .map_err(|e| Error::database("signing out device", e))?;
            let Some(row) = row else {
                return Err(Error::DeviceNotFound);
            };
            let d = scan_device(&row);
            bump_olm_roster(&tx, principal).await?;
            Ok(d)
        }
        .await;

        let d = match body_res {
            Ok(dev) => dev,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("signing out device", e))?;
        Ok(d)
    }

    /// Revokes a device and removes any passkeys retained by a prior sign-out.
    pub async fn revoke_device(
        &self,
        principal: &str,
        device_id: &str,
        reason: &str,
    ) -> Result<Device, Error> {
        self.revoke_device_inner(principal, device_id, reason, None)
            .await
    }

    /// Revokes a device for its user and persists the revoking device's
    /// signature in the same transaction.
    pub async fn revoke_device_signed(
        &self,
        principal: &str,
        device_id: &str,
        sig: &SignedRevocation,
    ) -> Result<Device, Error> {
        if sig.signer_device_id.is_empty() || sig.signed_at <= 0 || sig.signature.len() != 64 {
            return Err(Error::message("invalid device revocation signature"));
        }
        self.revoke_device_inner(principal, device_id, DEVICE_REVOKED_BY_USER, Some(sig))
            .await
    }

    async fn revoke_device_inner(
        &self,
        principal: &str,
        device_id: &str,
        reason: &str,
        sig: Option<&SignedRevocation>,
    ) -> Result<Device, Error> {
        let mut client = self.get_client("revoking device").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("revoking device", e))?;

        let body_res: Result<Device, Error> = async {
            let _ = lock_olm_rosters(&tx, &[principal.to_owned()]).await?;
            let q = revoking_devices(
                "UPDATE user_devices SET revoked_at = now(), revoked_reason = $3 \
                 WHERE principal = $1 AND device_id = $2 \
                   AND (revoked_at IS NULL OR EXISTS \
                        (SELECT 1 FROM webauthn_credentials w WHERE w.device_id = user_devices.device_id)) \
                 RETURNING *",
            );
            let row = tx
                .query_opt(&q, &[&principal, &device_id, &reason])
                .await
                .map_err(|e| Error::database("revoking device", e))?;
            let Some(row) = row else {
                return Err(Error::DeviceNotFound);
            };
            let d = scan_device(&row);
            if let Some(sig) = sig {
                let sig_bytes = sig.signature.as_slice();
                tx.execute(
                    "INSERT INTO device_revocations \
                     (device_id, principal, signer_device_id, signed_at, reason, signature) \
                     VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (device_id) DO NOTHING",
                    &[
                        &d.device_id,
                        &principal,
                        &sig.signer_device_id,
                        &sig.signed_at,
                        &reason,
                        &sig_bytes,
                    ],
                )
                .await
                .map_err(|e| Error::database("storing device revocation", e))?;
            }
            bump_olm_roster(&tx, principal).await?;
            Ok(d)
        }
        .await;

        let d = match body_res {
            Ok(dev) => dev,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("revoking device", e))?;
        Ok(d)
    }

    /// Lists up to `limit` recently revoked trusted devices, newest first.
    pub async fn list_device_revocations(
        &self,
        principal: &str,
        limit: i64,
    ) -> Result<Vec<DeviceRevocation>, Error> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let client = self.get_client("listing device revocations").await?;
        let q = format!(
            "SELECT d.device_id, d.ed25519_public, d.x25519_public, d.revoked_at, d.revoked_reason, \
                    COALESCE(r.signer_device_id, ''), COALESCE(r.signed_at, 0), r.signature \
             FROM user_devices d LEFT JOIN device_revocations r ON r.device_id = d.device_id \
             WHERE d.principal = $1 AND d.revoked_at IS NOT NULL \
               AND d.revoked_at > now() - interval '{DEVICE_REVOCATION_WINDOW}' \
               AND (d.first_device OR octet_length(d.approval_signature) > 0) \
             ORDER BY d.revoked_at DESC, d.id DESC LIMIT $2"
        );
        let rows = client
            .query(&q, &[&principal, &limit])
            .await
            .map_err(|e| Error::database("listing device revocations", e))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let sig: Option<Vec<u8>> = r.get(7);
                DeviceRevocation {
                    device_id: r.get(0),
                    ed25519_public: r.get(1),
                    x25519_public: r.get(2),
                    revoked_at: r.get(3),
                    reason: r.get(4),
                    signed: SignedRevocation {
                        signer_device_id: r.get(5),
                        signed_at: r.get(6),
                        signature: sig.unwrap_or_default(),
                    },
                }
            })
            .collect())
    }

    async fn update_locked_devices_batch(
        &self,
        limit: i64,
        predicate: &str,
        selection_args: &[&(dyn ToSql + Sync)],
        update: &str,
        update_args: &[&(dyn ToSql + Sync)],
    ) -> Result<(Vec<Device>, bool), Error> {
        let mut client = self.get_client("updating locked devices").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("updating locked devices", e))?;

        let body_res: Result<(Vec<Device>, bool), Error> = async {
            let principals =
                lock_mutation_principals_limited(&tx, predicate, selection_args, limit).await?;
            let more = limit > 0 && principals.len() as i64 == limit;
            if principals.is_empty() {
                return Ok((Vec::new(), false));
            }
            let mut sel_params: Vec<&(dyn ToSql + Sync)> =
                Vec::with_capacity(selection_args.len() + 1);
            sel_params.extend_from_slice(selection_args);
            sel_params.push(&principals);
            let sel_q = format!(
                "SELECT device_id FROM user_devices \
                 WHERE ({predicate}) AND principal = ANY(${}) \
                 ORDER BY device_id COLLATE \"C\" FOR UPDATE",
                sel_params.len()
            );
            let id_rows = tx
                .query(&sel_q, &sel_params)
                .await
                .map_err(|e| Error::database("locking devices", e))?;
            let ids: Vec<String> = id_rows.into_iter().map(|r| r.get(0)).collect();
            if ids.is_empty() {
                return Ok((Vec::new(), false));
            }

            let mut upd_params: Vec<&(dyn ToSql + Sync)> =
                Vec::with_capacity(update_args.len() + 1);
            upd_params.push(&ids);
            upd_params.extend_from_slice(update_args);
            let rows = tx
                .query(update, &upd_params)
                .await
                .map_err(|e| Error::database("updating locked devices", e))?;
            let out: Vec<Device> = rows.iter().map(scan_device).collect();
            bump_mutation_principals(&tx, &ids).await?;
            Ok((out, more))
        }
        .await;

        let res = match body_res {
            Ok((out, more)) if out.is_empty() && !more => {
                let _ = tx.rollback().await;
                return Ok((Vec::new(), false));
            }
            Ok(v) => v,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing locked device update", e))?;
        Ok(res)
    }

    /// Revokes every active device of `principal` except `keep` (may be empty)
    /// and returns the revoked devices.
    pub async fn reset_devices(
        &self,
        principal: &str,
        keep: &str,
        reason: &str,
    ) -> Result<Vec<Device>, Error> {
        let update = revoking_devices(
            "UPDATE user_devices SET revoked_at = now(), revoked_reason = $2 \
             WHERE device_id = ANY($1) RETURNING *",
        );
        let (revoked, _) = self
            .update_locked_devices_batch(
                0,
                "principal = $1 AND device_id <> $2 AND (revoked_at IS NULL OR EXISTS \
                 (SELECT 1 FROM webauthn_credentials w WHERE w.device_id = user_devices.device_id))",
                &[&principal, &keep],
                &update,
                &[&reason],
            )
            .await
            .map_err(|e| Error::with_context("resetting devices", e))?;
        Ok(revoked)
    }

    /// Marks non-first devices idle since `warn_before` as warned and revokes
    /// non-first devices idle since `revoke_before`. Returns `(warned, revoked)`.
    pub async fn expire_idle_devices(
        &self,
        warn_before: OffsetDateTime,
        revoke_before: OffsetDateTime,
    ) -> Result<(Vec<Device>, Vec<Device>), Error> {
        let batch_limit = self.idle_expiry_batch();
        let revoke_update = revoking_devices(
            "UPDATE user_devices SET revoked_at = now(), revoked_reason = 'idle' \
             WHERE device_id = ANY($1) RETURNING *",
        );
        let mut revoked = Vec::new();
        loop {
            let (batch, more) = self
                .update_locked_devices_batch(
                    batch_limit,
                    "revoked_at IS NULL AND NOT first_device AND last_seen_at < $1",
                    &[&revoke_before],
                    &revoke_update,
                    &[],
                )
                .await
                .map_err(|e| Error::with_context("revoking idle devices", e))?;
            revoked.extend(batch);
            if !more {
                break;
            }
        }

        let warn_update = format!(
            "UPDATE user_devices SET expiry_warned_at = now() \
             WHERE device_id = ANY($1) RETURNING {DEVICE_COLUMNS}"
        );
        let mut warned = Vec::new();
        loop {
            let (batch, more) = self
                .update_locked_devices_batch(
                    batch_limit,
                    "revoked_at IS NULL AND NOT first_device AND expiry_warned_at IS NULL AND last_seen_at < $1",
                    &[&warn_before],
                    &warn_update,
                    &[],
                )
                .await
                .map_err(|e| Error::with_context("warning idle devices", e))?;
            warned.extend(batch);
            if !more {
                break;
            }
        }
        Ok((warned, revoked))
    }
}
