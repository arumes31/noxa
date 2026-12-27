//! PostgreSQL-backed authentication service (port of `internal/auth/service.go`,
//! `integration.go`, and `integration_scopes.go`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use curve25519_dalek::edwards::CompressedEdwardsY;
use noxa_store::Store;
use time::OffsetDateTime;
use tokio_postgres::error::SqlState;
use zeroize::Zeroizing;

use crate::error::Error;
use crate::identity::{
    DUMMY_CHALLENGE_PUBLIC_KEY, canonical_public_key, generate_identity_key_pair, load_public_key,
    unique_id_from_public_key, verify_login_challenge,
};
use crate::integration::{IntegrationPrincipal, same_ban_ip};
use crate::integration_scopes::{
    INTEGRATION_SCOPES, IntegrationScopeState, normalize_integration_scopes,
};
use crate::limiter::{LoginFailureLimiter, account_password_scope};
use crate::password::{MAX_PASSWORD_BYTES, dummy_password_hash, hash_password, verify_password};
use crate::source::{parse_addr_with_zone, unmap_ip};

/// Minimum password length for new registrations (12 bytes).
pub const MIN_REGISTRATION_PASSWORD_BYTES: usize = 12;

/// Validates a new-account registration password (`12..=256` bytes).
pub fn validate_registration_password(password: &str) -> Result<(), Error> {
    if password.len() < MIN_REGISTRATION_PASSWORD_BYTES {
        return Err(Error::PasswordTooShort);
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(Error::PasswordTooLong);
    }
    Ok(())
}

/// User identity fields returned after successful authentication or lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: i64,
    pub unique_id: String,
    pub nickname: String,
    pub display_name: String,
    pub is_bot: bool,
}

/// Active ban record from the `bans` table. `expires_at` is `None` for
/// permanent bans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ban {
    pub id: i64,
    pub ban_type: i32,
    pub value: String,
    pub reason: String,
    pub expires_at: Option<OffsetDateTime>,
}

/// Custom password verifier hook (defaults to [`verify_password`]).
pub type PasswordVerifier = Arc<dyn Fn(&str, &str) -> Result<(), Error> + Send + Sync>;

/// Custom login-challenge verifier hook (defaults to [`verify_login_challenge`]).
pub type ChallengeVerifier =
    Arc<dyn Fn(&str, &str, &[u8], &[u8]) -> Result<(), Error> + Send + Sync>;

static NEXT_ISSUER_ID: AtomicU64 = AtomicU64::new(1);

/// Registration and authentication service backed by [`Store`].
/// Passwords are verified on every call (no positive-result cache).
pub struct AuthService {
    issuer_id: u64,
    store: Arc<Store>,
    verify_password: RwLock<Option<PasswordVerifier>>,
    verify_challenge: RwLock<Option<ChallengeVerifier>>,
    login_limiter: RwLock<Option<Arc<LoginFailureLimiter>>>,
}

impl AuthService {
    /// Constructs an `AuthService` backed by `store`.
    #[must_use]
    pub fn new(store: Arc<Store>) -> Self {
        Self {
            issuer_id: NEXT_ISSUER_ID.fetch_add(1, Ordering::Relaxed),
            store,
            verify_password: RwLock::new(None),
            verify_challenge: RwLock::new(None),
            login_limiter: RwLock::new(None),
        }
    }

    /// Installs the process-wide login limiter so failed password attempts
    /// also count against the account's alias identifier budget.
    pub fn set_login_limiter(&self, limiter: Option<Arc<LoginFailureLimiter>>) {
        *self
            .login_limiter
            .write()
            .unwrap_or_else(|e| e.into_inner()) = limiter;
    }

    /// Overrides the password verification callback (used in tests to count
    /// verification calls or inject fast parameters).
    pub fn set_password_verifier(&self, verifier: Option<PasswordVerifier>) {
        *self
            .verify_password
            .write()
            .unwrap_or_else(|e| e.into_inner()) = verifier;
    }

    /// Overrides the identity challenge verification callback (used in tests).
    pub fn set_challenge_verifier(&self, verifier: Option<ChallengeVerifier>) {
        *self
            .verify_challenge
            .write()
            .unwrap_or_else(|e| e.into_inner()) = verifier;
    }

    /// Encrypts and records the user's last IP address via `Store::set_user_pii`.
    pub async fn record_last_ip(&self, user_id: i64, ip: &str) -> Result<(), Error> {
        self.store
            .set_user_pii(user_id, None, Some(ip))
            .await
            .map_err(|e| Error::message(e.to_string()))
    }

    /// Registers a standard user account and returns its derived unique ID.
    pub async fn register_user(&self, nickname: &str, password: &str) -> Result<String, Error> {
        self.register_user_with_flags(nickname, password, false, false, None)
            .await
    }

    /// Registers an account with optional bot, integration, and scope ceiling
    /// flags in a single store transaction.
    pub async fn register_user_with_flags(
        &self,
        nickname: &str,
        password: &str,
        is_bot: bool,
        integration: bool,
        scopes: Option<&[String]>,
    ) -> Result<String, Error> {
        validate_registration_password(password)?;
        let (pub_pem, _priv_pem) = generate_identity_key_pair()
            .map_err(|e| Error::message(format!("generating identity key pair: {e}")))?;
        let unique_id = unique_id_from_public_key(&pub_pem)
            .map_err(|e| Error::message(format!("deriving unique id: {e}")))?;

        let pw_owned = Zeroizing::new(password.to_owned());
        let hash = tokio::task::spawn_blocking(move || hash_password(&pw_owned))
            .await
            .map_err(|e| Error::message(format!("hashing password: {e}")))?
            .map_err(|e| Error::message(format!("hashing password: {e}")))?;

        match self
            .store
            .register_user_with_flags(
                &unique_id,
                nickname,
                &hash,
                &pub_pem,
                is_bot,
                integration,
                scopes,
            )
            .await
        {
            Ok(_) => {
                tracing::info!(
                    unique_id = %unique_id,
                    nickname = %nickname,
                    "user registered"
                );
                Ok(unique_id)
            }
            Err(err) if err.is_unique_violation() => Err(Error::UserExists),
            Err(err) => Err(Error::message(format!("inserting user: {err}"))),
        }
    }

    /// Verifies an Ed25519 login challenge signature bound to `server_binding`
    /// using the account's proven public key. Missing, unproven, or malformed
    /// stored keys still execute verification against [`DUMMY_CHALLENGE_PUBLIC_KEY`]
    /// so every path performs the same signature work.
    pub async fn authenticate_identity_challenge(
        &self,
        unique_id: &str,
        server_binding: &str,
        challenge: &[u8],
        signature: &[u8],
    ) -> Result<(String, bool), Error> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| Error::message(format!("querying user public key: {e}")))?;
        let row = client
            .query_opt(
                "SELECT CASE WHEN public_key_proven THEN COALESCE(public_key, '') ELSE '' END \
                 FROM users WHERE unique_id = $1",
                &[&unique_id],
            )
            .await
            .map_err(|e| Error::message(format!("querying user public key: {e}")))?;
        drop(client);

        let missing = row.is_none();
        let pub_pem: String = row.map_or_else(String::new, |r| r.get(0));

        let key_usable = !missing
            && load_public_key(&pub_pem)
                .ok()
                .is_some_and(|raw| CompressedEdwardsY(raw).decompress().is_some());

        let verification_key = if key_usable {
            pub_pem.as_str()
        } else {
            DUMMY_CHALLENGE_PUBLIC_KEY
        };
        let verification_err =
            self.run_challenge_verifier(verification_key, server_binding, challenge, signature);

        if missing {
            return Err(Error::UserNotFound);
        }
        if !key_usable || verification_err.is_err() {
            return Ok((String::new(), false));
        }
        Ok((pub_pem, true))
    }

    /// Looks up a user by unique ID, returning [`Error::UserNotFound`] if absent.
    pub async fn lookup_user(&self, unique_id: &str) -> Result<User, Error> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| Error::message(format!("querying user: {e}")))?;
        let row = client
            .query_opt(
                "SELECT id, unique_id, COALESCE(nickname, ''), is_bot, \
                        COALESCE(identity_display_name, '') \
                 FROM users WHERE unique_id = $1",
                &[&unique_id],
            )
            .await
            .map_err(|e| Error::message(format!("querying user: {e}")))?;
        let Some(row) = row else {
            return Err(Error::UserNotFound);
        };
        Ok(User {
            id: row.get(0),
            unique_id: row.get(1),
            nickname: row.get(2),
            is_bot: row.get(3),
            display_name: row.get(4),
        })
    }

    /// Returns the first active server-wide ban matching `unique_id` (type 1)
    /// or `ip` (type 0), ignoring expired and channel-scoped bans.
    pub async fn lookup_active_ban(&self, unique_id: &str, ip: &str) -> Result<Option<Ban>, Error> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| Error::message(format!("querying active ban: {e}")))?;
        let rows = client
            .query(
                "SELECT id, ban_type, value, COALESCE(reason, ''), expires_at \
                 FROM bans \
                 WHERE channel_id IS NULL \
                   AND ((ban_type = 1 AND value = $1) OR ban_type = 0) \
                   AND (expires_at IS NULL OR expires_at > NOW()) \
                 ORDER BY id",
                &[&unique_id],
            )
            .await
            .map_err(|e| Error::message(format!("querying active ban: {e}")))?;
        for row in rows {
            let ban_type: i16 = row.get(1);
            let value: String = row.get(2);
            if ban_type == 0 && !same_ban_ip(&value, ip) {
                continue;
            }
            return Ok(Some(Ban {
                id: row.get(0),
                ban_type: i32::from(ban_type),
                value,
                reason: row.get(3),
                expires_at: row.get(4),
            }));
        }
        Ok(None)
    }

    /// Authenticates either a unique ID or nickname (unique-ID precedence),
    /// performing exactly one real or dummy Argon2id verification per call.
    pub async fn authenticate_identifier(
        &self,
        identifier: &str,
        password: &str,
    ) -> Result<Option<User>, Error> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| Error::message(format!("querying user credential: {e}")))?;
        let row = client
            .query_opt(
                "SELECT id, unique_id, COALESCE(nickname, ''), is_bot, COALESCE(password_hash, '') \
                 FROM users \
                 WHERE unique_id = $1 OR nickname = $1 \
                 ORDER BY CASE WHEN unique_id = $1 THEN 0 ELSE 1 END \
                 LIMIT 1",
                &[&identifier],
            )
            .await
            .map_err(|e| Error::message(format!("querying user credential: {e}")))?;
        drop(client);

        let Some(row) = row else {
            self.verify_unknown_password(identifier, password).await;
            return Err(Error::UserNotFound);
        };
        let user = User {
            id: row.get(0),
            unique_id: row.get(1),
            nickname: row.get(2),
            display_name: String::new(),
            is_bot: row.get(3),
        };
        let hash: String = row.get(4);
        if !self.verify_credential(identifier, password, &hash).await {
            if let Some(limiter) = self
                .login_limiter
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                let id_scope = account_password_scope(identifier);
                let uid_scope = account_password_scope(&user.unique_id);
                if user.nickname.is_empty() {
                    limiter.record_alias_failure(&id_scope, &[&uid_scope]);
                } else {
                    let nick_scope = account_password_scope(&user.nickname);
                    limiter.record_alias_failure(&id_scope, &[&uid_scope, &nick_scope]);
                }
            }
            return Ok(None);
        }
        Ok(Some(user))
    }

    /// Looks up the single user whose proven public key matches `public_key`.
    /// Refuses keys bound to more than one account.
    pub async fn lookup_user_by_public_key(&self, public_key: &str) -> Result<User, Error> {
        let canonical = canonical_public_key(public_key).unwrap_or_else(|_| public_key.to_owned());
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| Error::message(format!("querying user by public key: {e}")))?;
        let rows = client
            .query(
                "SELECT id, unique_id, COALESCE(nickname, ''), is_bot, \
                        COALESCE(identity_display_name, '') \
                 FROM users \
                 WHERE (public_key = $1 OR public_key = $2) AND public_key_proven \
                 LIMIT 2",
                &[&canonical, &public_key],
            )
            .await
            .map_err(|e| Error::message(format!("querying user by public key: {e}")))?;
        match rows.len() {
            0 => Err(Error::UserNotFound),
            1 => {
                let row = &rows[0];
                Ok(User {
                    id: row.get(0),
                    unique_id: row.get(1),
                    nickname: row.get(2),
                    is_bot: row.get(3),
                    display_name: row.get(4),
                })
            }
            _ => Err(Error::message(
                "public key is bound to more than one account",
            )),
        }
    }

    /// Records a client's Ed25519 identity public key on `user_id`, refusing
    /// keys belonging to another account, derived account, or device.
    pub async fn bind_public_key(
        &self,
        user_id: i64,
        public_key: &str,
        proven: bool,
    ) -> Result<(), Error> {
        let derived_uid = unique_id_from_public_key(public_key)
            .map_err(|e| Error::message(format!("binding public key: {e}")))?;
        let canonical = canonical_public_key(public_key)
            .map_err(|e| Error::message(format!("binding public key: {e}")))?;

        let mut client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| Error::message(format!("binding public key: {e}")))?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::message(format!("binding public key: {e}")))?;

        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('user_devices_key:' || $1, 0))",
            &[&canonical],
        )
        .await
        .map_err(|e| Error::message(format!("binding public key: {e}")))?;

        if proven {
            tx.execute(
                "UPDATE users SET public_key = NULL, public_key_proven = TRUE \
                 WHERE id <> $1 AND NOT public_key_proven AND (public_key = $2 OR public_key = $3)",
                &[&user_id, &canonical, &public_key],
            )
            .await
            .map_err(|e| Error::message(format!("binding public key: {e}")))?;
        }

        let affected = match tx
            .execute(
                "UPDATE users SET public_key = CASE \
                     WHEN NOT $5::boolean AND public_key_proven AND public_key IS NOT NULL \
                          AND public_key NOT IN ($2, $4) THEN public_key \
                     ELSE $2 END, \
                     public_key_proven = $5::boolean OR COALESCE(public_key_proven AND public_key IS NOT NULL, FALSE) \
                 WHERE id = $1 AND NOT EXISTS ( \
                     SELECT 1 FROM users other \
                     WHERE other.id <> $1 AND (other.public_key = $2 OR other.public_key = $4 OR other.unique_id = $3) \
                 ) AND NOT EXISTS ( \
                     SELECT 1 FROM user_devices d \
                     WHERE d.key_proven AND d.user_id IS DISTINCT FROM $1 \
                       AND (d.principal = $3 OR d.ed25519_public = $2 OR d.ed25519_public = $4) \
                 )",
                &[&user_id, &canonical, &derived_uid, &public_key, &proven],
            )
            .await
        {
            Ok(n) => n,
            Err(e) if is_pg_unique_violation(&e) => return Err(Error::PublicKeyInUse),
            Err(e) => return Err(Error::message(format!("binding public key: {e}"))),
        };

        if affected == 0 {
            return Err(Error::PublicKeyInUse);
        }
        tx.commit()
            .await
            .map_err(|e| Error::message(format!("binding public key: {e}")))?;
        Ok(())
    }

    /// Stores a user's X25519 E2EE public key.
    pub async fn set_e2e_public_key(&self, user_id: i64, public_key: &str) -> Result<(), Error> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| Error::message(format!("storing e2e public key: {e}")))?;
        client
            .execute(
                "UPDATE users SET e2e_public_key = $2 WHERE id = $1",
                &[&user_id, &public_key],
            )
            .await
            .map_err(|e| Error::message(format!("storing e2e public key: {e}")))?;
        Ok(())
    }

    /// Returns a user's X25519 E2EE public key (`""` if never published, or
    /// [`Error::UserNotFound`] for unknown users).
    pub async fn get_e2e_public_key(&self, unique_id: &str) -> Result<String, Error> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| Error::message(format!("loading e2e public key: {e}")))?;
        let row = client
            .query_opt(
                "SELECT COALESCE(e2e_public_key, '') FROM users WHERE unique_id = $1",
                &[&unique_id],
            )
            .await
            .map_err(|e| Error::message(format!("loading e2e public key: {e}")))?;
        let Some(row) = row else {
            return Err(Error::UserNotFound);
        };
        Ok(row.get(0))
    }

    /// Authenticates an integration account using one password verification
    /// and validates eligibility, scope ceiling, and server-wide bans.
    pub async fn authenticate_integration(
        &self,
        identifier: &str,
        password: &str,
        remote_ip: &str,
    ) -> Result<IntegrationPrincipal, Error> {
        let user = match self.authenticate_identifier(identifier, password).await {
            Ok(Some(u)) => u,
            Ok(None) | Err(Error::UserNotFound) => return Err(Error::IntegrationDenied),
            Err(e) => return Err(e),
        };
        let Some((ip, zone)) = parse_addr_with_zone(remote_ip) else {
            return Err(Error::IntegrationDenied);
        };
        if zone.is_some() || ip.is_unspecified() {
            return Err(Error::IntegrationDenied);
        }
        let canonical_ip = unmap_ip(ip).to_string();
        let (scopes, scoped, scope_revision) = self.load_integration_scopes(user.id).await?;
        let principal = IntegrationPrincipal {
            issuer_id: self.issuer_id,
            user_id: user.id,
            unique_id: user.unique_id,
            remote_ip: canonical_ip,
            scoped,
            scopes,
            scope_revision,
        };
        self.validate_integration(&principal).await?;
        Ok(principal)
    }

    /// Re-validates an [`IntegrationPrincipal`] against current account
    /// eligibility, scope revision, and active server-wide bans in one SQL
    /// snapshot.
    pub async fn validate_integration(
        &self,
        principal: &IntegrationPrincipal,
    ) -> Result<(), Error> {
        if principal.issuer_id != self.issuer_id
            || principal.user_id <= 0
            || principal.unique_id.is_empty()
            || principal.remote_ip.is_empty()
        {
            return Err(Error::IntegrationDenied);
        }
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| Error::message(format!("validating integration identity: {e}")))?;
        let row = client
            .query_one(
                "SELECT EXISTS ( \
                     SELECT 1 FROM users u \
                     WHERE u.id = $1 AND u.unique_id = $2 AND u.integration_enabled \
                       AND u.integration_scope_revision = $3 \
                       AND NOT EXISTS ( \
                           SELECT 1 FROM bans b WHERE b.channel_id IS NULL \
                             AND b.ban_type = 1 AND b.value = $2 \
                             AND (b.expires_at IS NULL OR b.expires_at > NOW()) \
                       ) \
                 ), ARRAY(SELECT value FROM bans WHERE channel_id IS NULL AND ban_type = 0 \
                     AND (expires_at IS NULL OR expires_at > NOW()))",
                &[
                    &principal.user_id,
                    &principal.unique_id,
                    &principal.scope_revision,
                ],
            )
            .await
            .map_err(|e| Error::message(format!("validating integration identity: {e}")))?;
        let eligible: bool = row.get(0);
        let banned_ips: Vec<String> = row.get(1);
        if !eligible {
            return Err(Error::IntegrationDenied);
        }
        for value in &banned_ips {
            if same_ban_ip(value, &principal.remote_ip) {
                return Err(Error::IntegrationDenied);
            }
        }
        Ok(())
    }

    /// Reads the current integration scope ceiling for an integration-enabled
    /// account.
    pub async fn get_integration_scopes(
        &self,
        unique_id: &str,
    ) -> Result<IntegrationScopeState, Error> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| Error::message(format!("finding integration account: {e}")))?;
        let row = client
            .query_opt(
                "SELECT id FROM users WHERE unique_id = $1 AND integration_enabled",
                &[&unique_id],
            )
            .await
            .map_err(|e| Error::message(format!("finding integration account: {e}")))?;
        let Some(row) = row else {
            return Err(Error::IntegrationNotFound);
        };
        let id: i64 = row.get(0);
        drop(client);
        let (scopes, scoped, _) = self.load_integration_scopes(id).await?;
        Ok(IntegrationScopeState {
            unique_id: unique_id.to_owned(),
            full: !scoped,
            scopes,
        })
    }

    /// Updates an integration account's scope ceiling (`full = true` clears
    /// it) and unconditionally increments `integration_scope_revision`.
    pub async fn set_integration_scopes(
        &self,
        unique_id: &str,
        full: bool,
        scopes: Option<&[String]>,
    ) -> Result<IntegrationScopeState, Error> {
        let normalized: Option<Vec<String>> = if full {
            None
        } else {
            Some(normalize_integration_scopes(scopes.unwrap_or(&[]))?)
        };
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| Error::message(format!("storing integration scopes: {e}")))?;
        let affected = client
            .execute(
                "UPDATE users SET integration_scopes = $2, \
                     integration_scope_revision = integration_scope_revision + 1 \
                 WHERE unique_id = $1 AND integration_enabled",
                &[&unique_id, &normalized],
            )
            .await
            .map_err(|e| Error::message(format!("storing integration scopes: {e}")))?;
        if affected == 0 {
            return Err(Error::IntegrationNotFound);
        }
        Ok(IntegrationScopeState {
            unique_id: unique_id.to_owned(),
            full,
            scopes: normalized.unwrap_or_default(),
        })
    }

    async fn load_integration_scopes(
        &self,
        user_id: i64,
    ) -> Result<(Vec<String>, bool, i64), Error> {
        let client = self
            .store
            .pool()
            .get()
            .await
            .map_err(|e| Error::message(format!("reading integration scopes: {e}")))?;
        let row = client
            .query_one(
                "SELECT integration_scopes IS NOT NULL, COALESCE(integration_scopes, '{}'), \
                        integration_scope_revision \
                 FROM users WHERE id = $1",
                &[&user_id],
            )
            .await
            .map_err(|e| Error::message(format!("reading integration scopes: {e}")))?;
        let scoped: bool = row.get(0);
        let list: Vec<String> = row.get(1);
        let revision: i64 = row.get(2);
        if !scoped {
            return Ok((Vec::new(), false, revision));
        }
        let known = INTEGRATION_SCOPES
            .iter()
            .filter(|&&scope| list.iter().any(|item| item == scope))
            .map(|&s| s.to_owned())
            .collect();
        Ok((known, true, revision))
    }

    async fn verify_credential(&self, identifier: &str, password: &str, hash: &str) -> bool {
        if hash.is_empty() {
            self.verify_unknown_password(identifier, password).await;
            return false;
        }
        self.run_password_verifier(identifier, password, Some(hash))
            .await
            .is_ok()
    }

    async fn verify_unknown_password(&self, identifier: &str, password: &str) {
        let _ = self.run_password_verifier(identifier, password, None).await;
    }

    async fn run_password_verifier(
        &self,
        identifier: &str,
        password: &str,
        hash: Option<&str>,
    ) -> Result<(), Error> {
        let custom = self
            .verify_password
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // Retain the global KDF concurrency permit inside the blocking task so
        // cancelling/dropping the awaiting login cannot free the KDF slot while
        // the unabortable Argon2id work is still executing.
        let kdf_permit = self
            .login_limiter
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|limiter| limiter.kdf_permit_for_scope(&account_password_scope(identifier)));
        let pw = Zeroizing::new(password.to_owned());
        let h = hash.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            let _kdf_permit = kdf_permit;
            let effective_hash = h.as_deref().unwrap_or_else(|| dummy_password_hash());
            match custom {
                Some(f) => f(&pw, effective_hash),
                None => verify_password(&pw, effective_hash),
            }
        })
        .await
        .map_err(|e| Error::message(format!("password verification task failed: {e}")))?
    }

    fn run_challenge_verifier(
        &self,
        key: &str,
        binding: &str,
        challenge: &[u8],
        signature: &[u8],
    ) -> Result<(), Error> {
        let custom = self
            .verify_challenge
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match custom {
            Some(f) => f(key, binding, challenge, signature),
            None => verify_login_challenge(key, binding, challenge, signature),
        }
    }
}

fn is_pg_unique_violation(err: &tokio_postgres::Error) -> bool {
    err.code() == Some(&SqlState::UNIQUE_VIOLATION)
}
