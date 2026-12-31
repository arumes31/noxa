//! E2EE public-key directory, per-scope chat key manager (`ChatKeyManager`),
//! scope key rotation/sealing, and asynchronous X3DH prekey handlers
//! (port of `internal/server/e2e.go`, `prekeys.go`, and `chatkeys.go`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use blake2::digest::consts::U24;
use blake2::{Blake2b, Digest};
use crypto_secretbox::aead::{Aead, KeyInit};
use crypto_secretbox::{Nonce, XSalsa20Poly1305};
use noxa_auth::{load_public_key, source_address_key};
use noxa_authorization::{Capability, Error as AuthzError};
use noxa_chatcrypto::KekRing;
use noxa_e2ee::{
    PreKeyBundle as E2eePreKeyBundle, equal_fingerprint, parse_key_record, verify_pre_key_bundle,
};
use noxa_netproto::{
    ChannelKey, ChatKeyBundle, ChatKeyRequest, Error as WireError, Frame, KeyPublish, KeyRequest,
    KeyResponse, MSG_CHANNEL_KEY, MSG_CHAT_KEY_BUNDLE, MSG_ERROR, MSG_KEY_RESPONSE,
    MSG_PRE_KEY_BUNDLE, MessageType, PreKeyBundle, PreKeyPublish, PreKeyQuery, decode,
};
use noxa_store::{PreKey as StorePreKey, PreKeyBundle as StorePreKeyBundle};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

use crate::deps::{BackendError, ChatKeySealer, ScopeKeyStore};
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND, ERR_CODE_PERMISSION_DENIED,
    ERR_CODE_UNAVAILABLE, GLOBAL_CHAT_SCOPE, TcpServer,
};

/// Maximum retired generations cached in RAM per scope (`maxArchivalGenerations`).
pub const MAX_ARCHIVAL_GENERATIONS: usize = 64;

/// Maximum key IDs served in one `ChatKeyRequest` (`maxKeysPerResponse`).
pub const MAX_KEYS_PER_RESPONSE: usize = 64;

/// Maximum one-time prekeys accepted in a single `PreKeyPublish`.
pub const MAX_PUBLISHED_ONE_TIME_PREKEYS: usize = 100;

/// Public-key lookup budget per source `/64` per 10-second window (`keyLookups`).
pub const KEY_LOOKUPS_PER_WINDOW: usize = 60;

/// Window duration for public-key lookup rate limiting.
pub const KEY_LOOKUP_WINDOW: Duration = Duration::from_secs(10);

/// How many members' copies of a new chat key are sealed at once.
pub(crate) const MAX_SEALS: usize = 16;

const SEAL_LIMIT: Duration = Duration::from_secs(30);

/// Runs `sealing` when it is its turn; the limit counts from then. `None` when
/// it takes too long. Deliver afterwards, so that a slow client holds no turn.
pub(crate) async fn seal_in_turn<T>(
    turns: &tokio::sync::Semaphore,
    sealing: impl Future<Output = T>,
) -> Option<T> {
    let _turn = turns.acquire().await.ok()?;
    tokio::time::timeout(SEAL_LIMIT, sealing).await.ok()
}

// --- Pure-Rust NaCl box.SealAnonymous & secretbox (zero new crates) ---

fn anonymous_nonce(ephemeral_public: &[u8; 32], recipient_public: &[u8; 32]) -> [u8; 24] {
    let mut hasher = Blake2b::<U24>::new();
    hasher.update(ephemeral_public);
    hasher.update(recipient_public);
    let digest = hasher.finalize();
    let mut nonce = [0u8; 24];
    nonce.copy_from_slice(&digest);
    nonce
}

/// Seals `plaintext` anonymously to `recipient_public` (`nacl/box.SealAnonymous`).
pub fn box_seal_anonymous(
    plaintext: &[u8],
    recipient_public: &[u8; 32],
) -> Result<Vec<u8>, String> {
    let mut eph_priv_raw = Zeroizing::new([0u8; 32]);
    getrandom::fill(eph_priv_raw.as_mut()).map_err(|e| format!("generating ephemeral key: {e}"))?;
    let eph_secret = StaticSecret::from(*eph_priv_raw);
    let eph_pub = *PublicKey::from(&eph_secret).as_bytes();
    let shared = eph_secret.diffie_hellman(&PublicKey::from(*recipient_public));
    if !shared.was_contributory() {
        return Err("non-contributory X25519 public key".to_string());
    }
    let zero_nonce = [0u8; 16];
    let mut derived = salsa20::hsalsa::<salsa20::cipher::consts::U10>(
        shared.as_bytes().into(),
        (&zero_nonce).into(),
    );
    let mut sym = Zeroizing::new([0u8; 32]);
    sym.copy_from_slice(&derived);
    derived.as_mut_slice().zeroize();

    let nonce = anonymous_nonce(&eph_pub, recipient_public);
    let cipher = XSalsa20Poly1305::new((&*sym).into());
    let sealed = cipher
        .encrypt(Nonce::from_slice(&nonce), plaintext)
        .map_err(|_| "anonymous box seal failed".to_string())?;
    let mut out = Vec::with_capacity(32 + sealed.len());
    out.extend_from_slice(&eph_pub);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Encrypts `plaintext` with XSalsa20-Poly1305 (`nacl/secretbox.Seal`).
pub fn secretbox_seal(plaintext: &[u8], nonce: &[u8; 24], key: &[u8; 32]) -> Vec<u8> {
    let cipher = XSalsa20Poly1305::new(key.into());
    cipher
        .encrypt(Nonce::from_slice(nonce), plaintext)
        .expect("secretbox encryption does not fail for bounded messages")
}

/// Decrypts `ciphertext` with XSalsa20-Poly1305 (`nacl/secretbox.Open`).
#[must_use]
pub fn secretbox_open(ciphertext: &[u8], nonce: &[u8; 24], key: &[u8; 32]) -> Option<Vec<u8>> {
    if ciphertext.len() < 16 {
        return None;
    }
    let cipher = XSalsa20Poly1305::new(key.into());
    cipher.decrypt(Nonce::from_slice(nonce), ciphertext).ok()
}

// --- Per-scope ChatKeyManager (port of chatkeys.go) ---

struct ScopeEntry {
    loaded: bool,
    deleted: bool,
    cur_id: u32,
    cur_key: Zeroizing<[u8; 32]>,
    old: HashMap<u32, Zeroizing<[u8; 32]>>,
    old_lru: VecDeque<u32>,
}

impl Default for ScopeEntry {
    fn default() -> Self {
        Self {
            loaded: false,
            deleted: false,
            cur_id: 0,
            cur_key: Zeroizing::new([0u8; 32]),
            old: HashMap::new(),
            old_lru: VecDeque::new(),
        }
    }
}

impl fmt::Debug for ScopeEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScopeEntry")
            .field("loaded", &self.loaded)
            .field("deleted", &self.deleted)
            .field("cur_id", &self.cur_id)
            .field("cur_key", &"[REDACTED]")
            .field("old_count", &self.old.len())
            .finish()
    }
}

/// Generates, wraps with `KekRing`, persists in `ScopeKeyStore`, rotates, and
/// seals per-scope symmetric chat keys (`chatKeyManager` in `chatkeys.go`).
pub struct ChatKeyManager {
    scopes: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<ScopeEntry>>>>,
    store: Arc<dyn ScopeKeyStore>,
    kek: Arc<KekRing>,
}

impl fmt::Debug for ChatKeyManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatKeyManager")
            .field("kek_newest_id", &self.kek.newest_id())
            .finish()
    }
}

impl ChatKeyManager {
    #[must_use]
    pub fn new(store: Arc<dyn ScopeKeyStore>, kek: Arc<KekRing>) -> Self {
        Self {
            scopes: Mutex::new(HashMap::new()),
            store,
            kek,
        }
    }

    fn entry(&self, scope: i64) -> Arc<tokio::sync::Mutex<ScopeEntry>> {
        let mut map = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(scope)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(ScopeEntry::default()))),
        )
    }

    async fn load_locked(&self, e: &mut ScopeEntry, scope: i64) -> Result<(), BackendError> {
        if e.deleted {
            return Err(BackendError::NotFound);
        }
        if e.loaded {
            return Ok(());
        }
        let row = self.store.current_scope_key(scope).await?;
        if let Some(row) = row {
            let unwrapped = self.kek.unwrap(row.kek_id, &row.wrapped).map_err(|err| {
                BackendError::Internal(format!("unwrapping scope {scope}: {err}"))
            })?;
            e.cur_id = row.key_id;
            *e.cur_key = unwrapped;
        }
        e.loaded = true;
        Ok(())
    }

    async fn mint_locked(
        &self,
        e: &mut ScopeEntry,
        scope: i64,
    ) -> Result<(u32, Zeroizing<[u8; 32]>), BackendError> {
        if e.deleted {
            return Err(BackendError::NotFound);
        }
        let id = self.store.alloc_scope_key_id(scope).await?;
        let mut key = Zeroizing::new([0u8; 32]);
        getrandom::fill(key.as_mut())
            .map_err(|err| BackendError::Internal(format!("generating scope key: {err}")))?;
        let (kek_id, wrapped) = self
            .kek
            .wrap(&key)
            .map_err(|err| BackendError::Internal(format!("wrapping scope key: {err}")))?;
        self.store
            .insert_scope_key(scope, id, &wrapped, kek_id)
            .await?;
        e.cur_id = id;
        *e.cur_key = *key;
        e.loaded = true;
        Ok((id, key))
    }

    fn cache_old_locked(e: &mut ScopeEntry, id: u32, key: [u8; 32]) {
        if id == 0 {
            return;
        }
        if !e.old.contains_key(&id) {
            e.old_lru.push_back(id);
        }
        e.old.insert(id, Zeroizing::new(key));
        while e.old_lru.len() > MAX_ARCHIVAL_GENERATIONS {
            if let Some(oldest) = e.old_lru.pop_front() {
                e.old.remove(&oldest);
            }
        }
    }

    fn evict_if_empty(
        &self,
        scope: i64,
        entry: &Arc<tokio::sync::Mutex<ScopeEntry>>,
        e: &ScopeEntry,
    ) {
        if e.deleted || e.cur_id != 0 || !e.old.is_empty() {
            return;
        }
        let mut map = self.scopes.lock().unwrap_or_else(|err| err.into_inner());
        if map.get(&scope).is_some_and(|cur| Arc::ptr_eq(cur, entry))
            && Arc::strong_count(entry) == 2
        {
            map.remove(&scope);
        }
    }

    /// Number of currently cached scope entries (for observability & tests).
    #[must_use]
    pub fn cached_scope_count(&self) -> usize {
        self.scopes
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .len()
    }

    /// Returns the scope's current generation, minting generation 1 if absent.
    pub async fn ensure_scope(
        &self,
        scope: i64,
    ) -> Result<(u32, Zeroizing<[u8; 32]>), BackendError> {
        let entry = self.entry(scope);
        let mut e = entry.lock().await;
        self.load_locked(&mut e, scope).await?;
        if e.cur_id != 0 {
            return Ok((e.cur_id, e.cur_key.clone()));
        }
        self.mint_locked(&mut e, scope).await
    }

    /// Returns the scope's current generation without minting.
    pub async fn current(&self, scope: i64) -> Result<(u32, Zeroizing<[u8; 32]>), BackendError> {
        let entry = self.entry(scope);
        let mut e = entry.lock().await;
        if let Err(err) = self.load_locked(&mut e, scope).await {
            self.evict_if_empty(scope, &entry, &e);
            return Err(err);
        }
        if e.cur_id == 0 {
            self.evict_if_empty(scope, &entry, &e);
            return Err(BackendError::NotFound);
        }
        Ok((e.cur_id, e.cur_key.clone()))
    }

    /// Returns a specific generation of `scope`, loading from store on cache miss.
    pub async fn at(
        &self,
        scope: i64,
        generation: u32,
    ) -> Result<Zeroizing<[u8; 32]>, BackendError> {
        if generation == 0 {
            return Err(BackendError::NotFound);
        }
        let entry = self.entry(scope);
        let mut e = entry.lock().await;
        if let Err(err) = self.load_locked(&mut e, scope).await {
            self.evict_if_empty(scope, &entry, &e);
            return Err(err);
        }
        if e.cur_id == generation {
            return Ok(e.cur_key.clone());
        }
        if let Some(cached) = e.old.get(&generation) {
            return Ok(cached.clone());
        }
        let row = match self.store.get_scope_key(scope, generation).await {
            Ok(Some(row)) => row,
            Ok(None) => {
                self.evict_if_empty(scope, &entry, &e);
                return Err(BackendError::NotFound);
            }
            Err(err) => {
                self.evict_if_empty(scope, &entry, &e);
                return Err(err);
            }
        };
        let key = self
            .kek
            .unwrap(row.kek_id, &row.wrapped)
            .map_err(|err| BackendError::Internal(format!("unwrapping scope {scope}: {err}")))?;
        Self::cache_old_locked(&mut e, generation, key);
        Ok(Zeroizing::new(key))
    }

    /// Rotates `scope` to a new key generation and caches the retired one.
    pub async fn rotate(&self, scope: i64) -> Result<(u32, Zeroizing<[u8; 32]>), BackendError> {
        let entry = self.entry(scope);
        let mut e = entry.lock().await;
        self.load_locked(&mut e, scope).await?;
        if e.cur_id == 0 {
            return self.mint_locked(&mut e, scope).await;
        }
        let id = self.store.alloc_scope_key_id(scope).await?;
        let mut key = Zeroizing::new([0u8; 32]);
        getrandom::fill(key.as_mut())
            .map_err(|err| BackendError::Internal(format!("generating scope key: {err}")))?;
        let (kek_id, wrapped) = self
            .kek
            .wrap(&key)
            .map_err(|err| BackendError::Internal(format!("wrapping scope key: {err}")))?;
        self.store
            .rotate_scope_key(scope, id, &wrapped, kek_id)
            .await?;
        let old_id = e.cur_id;
        let old_key = *e.cur_key;
        Self::cache_old_locked(&mut e, old_id, old_key);
        e.cur_id = id;
        *e.cur_key = *key;
        Ok((id, key))
    }

    /// Seals one specific generation of `scope` for `member_pub_b64` via
    /// `box_seal_anonymous`.
    pub async fn seal_for(
        &self,
        scope: i64,
        generation: u32,
        member_pub_b64: &str,
    ) -> Result<ChannelKey, BackendError> {
        let pub_raw = STANDARD
            .decode(member_pub_b64)
            .map_err(|_| BackendError::Internal("invalid X25519 public key".into()))?;
        let pub_arr: [u8; 32] = pub_raw
            .try_into()
            .map_err(|_| BackendError::Internal("invalid X25519 public key".into()))?;
        let key = self.at(scope, generation).await?;
        let sealed = box_seal_anonymous(&*key, &pub_arr).map_err(BackendError::Internal)?;
        Ok(ChannelKey {
            channel_id: scope,
            key_id: generation,
            sealed_key: STANDARD.encode(sealed),
        })
    }

    /// Encrypts plaintext with the scope's current generation.
    pub async fn seal(&self, scope: i64, plain: &str) -> Result<(u32, String), BackendError> {
        let (id, key) = self.current(scope).await?;
        let mut nonce = [0u8; 24];
        getrandom::fill(&mut nonce)
            .map_err(|err| BackendError::Internal(format!("generating nonce: {err}")))?;
        let sealed = secretbox_seal(plain.as_bytes(), &nonce, &key);
        let mut combined = Vec::with_capacity(24 + sealed.len());
        combined.extend_from_slice(&nonce);
        combined.extend_from_slice(&sealed);
        Ok((id, STANDARD.encode(combined)))
    }

    /// Decrypts a scope-encrypted message body (`base64(nonce || secretbox)`).
    pub async fn open(
        &self,
        scope: i64,
        generation: u32,
        blob_b64: &str,
    ) -> Result<String, BackendError> {
        let key = self.at(scope, generation).await?;
        let raw = STANDARD
            .decode(blob_b64)
            .map_err(|_| BackendError::Internal("invalid scope ciphertext".into()))?;
        if raw.len() < 24 {
            return Err(BackendError::Internal("invalid scope ciphertext".into()));
        }
        let nonce: [u8; 24] = raw[..24].try_into().expect("24 bytes");
        let plain = secretbox_open(&raw[24..], &nonce, &key)
            .ok_or_else(|| BackendError::Internal("scope decryption failed".into()))?;
        String::from_utf8(plain)
            .map_err(|_| BackendError::Internal("scope decryption failed".into()))
    }

    /// Zeroizes and marks a deleted channel scope as unavailable.
    pub async fn forget_deleted_scope(&self, scope: i64) {
        if scope <= 0 {
            return;
        }
        let entry = {
            let map = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&scope).cloned()
        };
        if let Some(entry) = entry {
            let mut e = entry.lock().await;
            e.deleted = true;
            e.cur_id = 0;
            e.cur_key.zeroize();
            e.old.clear();
            e.old_lru.clear();
            e.loaded = true;
        }
    }
}

#[async_trait]
impl ChatKeySealer for ChatKeyManager {
    fn configured(&self) -> bool {
        true
    }

    async fn seal_current_for(
        &self,
        scope: i64,
        x25519_public_key: &str,
    ) -> Result<Option<ChannelKey>, BackendError> {
        let (generation, _) = self.ensure_scope(scope).await?;
        let ck = self.seal_for(scope, generation, x25519_public_key).await?;
        Ok(Some(ck))
    }

    async fn rotate_scope_key(&self, scope: i64) -> bool {
        self.rotate(scope).await.is_ok()
    }
}

impl TcpServer {
    /// Handles `MsgKeyPublish` (`handleKeyPublish` in `e2e.go`).
    pub async fn handle_key_publish(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        if self.deps.authority.is_some()
            && let Err(err) = self.require_role_session(client)
        {
            return self.send_role_error(client, origin, err).await;
        }
        let mut msg = match decode::<KeyPublish>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed key_publish: {err}"),
                    )
                    .await;
            }
        };
        let published = msg.public_key.clone();
        let mut signed = String::new();
        if let Ok(record) = parse_key_record(&published, &client.unique_id()) {
            let (signer, _) = client.auth_signing_key();
            let authenticated = load_public_key(&signer);
            if !matches!(
                authenticated,
                Ok(auth_key) if auth_key.as_slice() == record.signing_key.as_slice()
            ) {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        "encryption identity does not match authenticated identity",
                    )
                    .await;
            }
            signed = published.clone();
            msg.public_key = STANDARD.encode(&record.encryption_key);
        }
        let Ok(raw) = STANDARD.decode(&msg.public_key) else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid public key (want 32-byte base64 X25519)",
                )
                .await;
        };
        if raw.len() != 32 {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid public key (want 32-byte base64 X25519)",
                )
                .await;
        }
        let Some(sm) = self.deps.state.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "state backend unavailable",
                )
                .await;
        };

        if client.user_id() != 0
            && !client.is_web_transport()
            && let Some(auth_backend) = self.deps.auth.as_ref()
            && auth_backend
                .set_e2e_public_key(client.user_id(), &published)
                .await
                .is_err()
        {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "encryption directory unavailable",
                )
                .await;
        }
        client.set_dm_key_record(signed);
        client.set_x25519(&msg.public_key);
        sm.set_e2e_public_key(&client.id(), &msg.public_key);

        // Automatic scope delivery is optional; denied scopes send no key.
        self.deliver_scope_key_optional(client, GLOBAL_CHAT_SCOPE)
            .await?;
        if let Some(sc) = sm.get_client(&client.id())
            && sc.channel_id != 0
        {
            self.deliver_scope_key_optional(client, sc.channel_id)
                .await?;
        }
        Ok(())
    }

    async fn deliver_scope_key_optional(
        &self,
        client: &Client,
        scope: i64,
    ) -> Result<(), DispatchError> {
        if self.deps.authority.is_some() {
            match self.require_role_access(client, scope, &Capability::VIEW_CHANNEL) {
                Ok(_) => {}
                Err(AuthzError::RoleForbidden) => return Ok(()),
                Err(err) => return Err(DispatchError::Protocol(err.to_string())),
            }
        }
        let pub_key = self
            .deps
            .state
            .as_ref()
            .and_then(|sm| sm.get_client(&client.id()))
            .map(|c| c.e2e_public_key)
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| client.x25519());
        if pub_key.is_empty() {
            return Ok(());
        }
        if let Some(ck) = self.seal_current_scope_key(scope, &pub_key).await? {
            if self.deps.authority.is_some() {
                let _action = client.lock_role_request().await;
                if client.session_revoked() || client.is_closed() {
                    return Ok(());
                }
                match self.require_role_access(client, scope, &Capability::VIEW_CHANNEL) {
                    Ok(_) => {}
                    Err(AuthzError::RoleForbidden) => return Ok(()),
                    Err(err) => return Err(DispatchError::Protocol(err.to_string())),
                }
                self.write_metadata_reply(client, MSG_CHANNEL_KEY, &ck)
                    .await?;
            } else {
                self.write_message(client, MSG_CHANNEL_KEY, &ck).await?;
            }
        }
        Ok(())
    }

    /// Reports whether either the built-in `ChatKeyManager` or a configured
    /// custom `deps.chat_key_sealer` is available.
    #[must_use]
    pub(crate) fn has_chat_key_manager(&self) -> bool {
        self.chat_keys.is_some()
            || self
                .deps
                .chat_key_sealer
                .as_ref()
                .is_some_and(|s| s.configured())
    }

    /// Seals the current scope key using the built-in `ChatKeyManager` (when
    /// configured) or falling back to a configured custom `deps.chat_key_sealer`.
    /// Uses the same precedence as [`Self::do_rotate_scope_key`].
    pub(crate) async fn seal_current_scope_key(
        &self,
        scope: i64,
        x25519_pub: &str,
    ) -> Result<Option<ChannelKey>, DispatchError> {
        if let Some(mgr) = self.chat_keys.as_ref() {
            return mgr
                .seal_current_for(scope, x25519_pub)
                .await
                .map_err(|e| DispatchError::Protocol(e.to_string()));
        }
        if let Some(sealer) = self.deps.chat_key_sealer.as_ref()
            && sealer.configured()
        {
            return sealer
                .seal_current_for(scope, x25519_pub)
                .await
                .map_err(|e| DispatchError::Protocol(e.to_string()));
        }
        Ok(None)
    }

    /// Handles `MsgKeyRequest` (`handleKeyRequest` in `e2e.go`).
    pub async fn handle_key_request(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let evaluator = if self.deps.authority.is_some() {
            match self.require_role_session(client) {
                Ok(e) => Some(e),
                Err(err) => return self.send_role_error(client, origin, err).await,
            }
        } else {
            None
        };
        let msg = match decode::<KeyRequest>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed key_request: {err}"),
                    )
                    .await;
            }
        };
        if msg.unique_id.is_empty() {
            return self
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "unique_id is required")
                .await;
        }
        let rate_key = format!("key:{}", source_address_key(&client.remote_ip()));
        if let Err(retry) = self
            .key_lookup_rate
            .allow_with_retry(&rate_key, Instant::now())
        {
            return self
                .write_message(
                    client,
                    MSG_ERROR,
                    &WireError {
                        code: ERR_CODE_MALFORMED,
                        message: "key lookup rate limit exceeded \u{2014} slow down".to_string(),
                        origin_type: origin.raw(),
                        retry_after_ms: retry.as_millis() as i64 + 1,
                        ..Default::default()
                    },
                )
                .await;
        }

        // Anti-harvesting gate: a device-less anonymous guest may resolve only
        // itself or an online visible co-member.
        if client.user_id() == 0
            && client.current_device_id().is_empty()
            && msg.unique_id != client.unique_id()
            && !self.guest_shares_scope(evaluator.as_ref(), client, &msg.unique_id)
        {
            return self
                .write_message(
                    client,
                    MSG_KEY_RESPONSE,
                    &KeyResponse {
                        unique_id: msg.unique_id,
                        ..Default::default()
                    },
                )
                .await;
        }

        let mut pub_key = String::new();
        if let Some(auth_backend) = self.deps.auth.as_ref() {
            match auth_backend.get_e2e_public_key(&msg.unique_id).await {
                Ok(key) => pub_key = key,
                Err(BackendError::UserNotFound) => {}
                Err(_) => {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "encryption directory unavailable",
                        )
                        .await;
                }
            }
        }
        if pub_key.is_empty()
            && self.deps.state.is_some()
            && let Some(session) = self.client_by_unique_id(&msg.unique_id)
            && session.user_id() == 0
        {
            pub_key = self.sender_dm_key(&session).unwrap_or_default();
        }

        let mut devices = Vec::new();
        let mut revocations = Vec::new();
        if msg.devices && (client.user_id() != 0 || !client.current_device_id().is_empty()) {
            devices = match self.dm_devices(&msg.unique_id).await {
                Ok(d) => d,
                Err(_) => {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "encryption directory unavailable",
                        )
                        .await;
                }
            };
            revocations = match self.dm_revocations(&msg.unique_id).await {
                Ok(r) => r,
                Err(_) => {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_UNAVAILABLE,
                            "encryption directory unavailable",
                        )
                        .await;
                }
            };
        }

        self.write_message(
            client,
            MSG_KEY_RESPONSE,
            &KeyResponse {
                unique_id: msg.unique_id,
                public_key: pub_key,
                devices,
                revocations,
            },
        )
        .await
    }

    fn guest_shares_scope(
        &self,
        evaluator: Option<&noxa_authorization::RoleEvaluator>,
        guest: &Client,
        target_unique_id: &str,
    ) -> bool {
        if self.deps.state.is_none() {
            return false;
        }
        let Some(eval) = evaluator else {
            return false;
        };
        for id in self.session_ids_by_unique_id(target_unique_id) {
            if self.role_poke_target_visible(eval, guest, &id) {
                return true;
            }
        }
        false
    }

    /// Rotates a channel's scope chat key and redistributes the new generation
    /// to all current members and subscribers, coalescing rapid leaves within
    /// `cfg.chat_key_rotate_min_secs` (`rotateScopeKey` in `e2e.go`).
    pub async fn rotate_scope_key(self: &Arc<Self>, channel_id: i64) {
        if channel_id == 0 || self.deps.state.is_none() {
            return;
        }
        if !self.has_chat_key_manager() {
            return;
        }
        let window_secs = self
            .cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .chat_key_rotate_min_secs;
        if window_secs <= 0 && self.do_rotate_scope_key(channel_id).await {
            return;
        }
        let first = Duration::from_secs(window_secs.max(1) as u64);
        let (srv, pending) = (Arc::clone(self), Arc::clone(&self.rot_pending));
        self.rotate_until_done(&pending, channel_id, first, move || {
            let srv = Arc::clone(&srv);
            async move { srv.do_rotate_scope_key(channel_id).await }
        });
    }

    /// Runs `rotate` after `delay` and again until it succeeds: with a rotation
    /// left out, whoever left the channel would keep a valid key. A second call
    /// for a scope that still waits joins the first one.
    pub(crate) fn rotate_until_done<F, Fut>(
        &self,
        pending: &Arc<Mutex<HashSet<i64>>>,
        scope: i64,
        mut delay: Duration,
        rotate: F,
    ) where
        F: Fn() -> Fut + Send + 'static,
        Fut: Future<Output = bool> + Send,
    {
        fn waits(pending: &Mutex<HashSet<i64>>) -> std::sync::MutexGuard<'_, HashSet<i64>> {
            pending.lock().unwrap_or_else(|e| e.into_inner())
        }
        if !waits(pending).insert(scope) {
            return;
        }
        let pending = Arc::clone(pending);
        let mut stop = self.stop_tx.subscribe();
        tokio::spawn(async move {
            let mut retry = Duration::from_secs(1);
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = stop.wait_for(|&s| s) => return,
                }
                // A leave during the rotation needs another one.
                waits(&pending).remove(&scope);
                if rotate().await || !waits(&pending).insert(scope) {
                    return;
                }
                tracing::warn!(scope, "chat key rotation failed; it is repeated");
                delay = retry;
                retry = (retry * 2).min(Duration::from_secs(30));
            }
        });
    }

    async fn deliver_rotated_scope_key(
        &self,
        turns: &tokio::sync::Semaphore,
        client: &Client,
        channel_id: i64,
    ) {
        if self.is_stopping() {
            return;
        }
        let pub_key = self
            .deps
            .state
            .as_ref()
            .and_then(|sm| sm.get_client(&client.id()))
            .map(|c| c.e2e_public_key)
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| client.x25519());
        if pub_key.is_empty() {
            return;
        }
        let sealing = self.seal_current_scope_key(channel_id, &pub_key);
        if let Some(Ok(Some(ck))) = seal_in_turn(turns, sealing).await {
            self.deliver_sealed_key(client, channel_id, &ck).await;
        }
    }

    /// Queues a rotated key for `client`, who must still see the channel. Waits
    /// for a running policy change: without the key the client cannot write.
    pub(crate) async fn deliver_sealed_key(&self, client: &Client, scope: i64, key: &ChannelKey) {
        // Both are held until the key has its place in the line: somebody removed
        // from the server meanwhile must not get it.
        let _allowed = if self.deps.authority.is_some() {
            let Some(policy) = self.lease_when_available(client).await else {
                return;
            };
            let action = client.lock_role_request().await;
            if self.is_stopping()
                || client.session_revoked()
                || client.is_closed()
                || !policy
                    .evaluator
                    .evaluate(client.user_id(), scope, &Capability::VIEW_CHANNEL)
                    .allowed
            {
                return;
            }
            Some((policy, action))
        } else {
            None
        };
        let _ = self
            .write_metadata_reply(client, MSG_CHANNEL_KEY, key)
            .await;
    }

    /// Performs one scope key rotation and fans out the sealed generation to
    /// remaining channel members and subscribers (`doRotateScopeKey`). Returns
    /// `false` when the key could not be rotated and it must be tried again.
    pub async fn do_rotate_scope_key(&self, channel_id: i64) -> bool {
        if self.is_stopping() || channel_id == 0 {
            return true;
        }
        let Some(sm) = self.deps.state.as_ref() else {
            return true;
        };
        if let Some(mgr) = self.chat_keys.as_ref() {
            if let Err(err) = mgr.rotate(channel_id).await {
                tracing::warn!(channel_id, error = %err, "chat key rotation failed");
                return false;
            }
        } else if let Some(sealer) = self.deps.chat_key_sealer.as_ref()
            && sealer.configured()
        {
            if !sealer.rotate_scope_key(channel_id).await {
                return false;
            }
        } else {
            return true;
        }

        let mut seen = HashSet::new();
        let mut recipients = Vec::new();
        for member in sm.channel_members(channel_id) {
            if seen.insert(member.client_id.clone())
                && let Some(client) = self.client_by_id(&member.client_id)
            {
                recipients.push(client);
            }
        }
        // Unchecked: the delivery checks each one, once the policy is there.
        for subscriber in sm.channel_subscribers(channel_id) {
            if seen.insert(subscriber.client_id.clone())
                && let Some(client) = self.client_by_id(&subscriber.client_id)
            {
                recipients.push(client);
            }
        }
        let turns = Arc::new(tokio::sync::Semaphore::new(MAX_SEALS));
        if let Some(srv) = self.weak_self().and_then(|w| w.upgrade()) {
            let mut set = tokio::task::JoinSet::new();
            for client in recipients {
                let srv = Arc::clone(&srv);
                let turns = Arc::clone(&turns);
                set.spawn(async move {
                    srv.deliver_rotated_scope_key(&turns, &client, channel_id)
                        .await;
                });
            }
            while set.join_next().await.is_some() {}
        } else {
            for client in recipients {
                self.deliver_rotated_scope_key(&turns, &client, channel_id)
                    .await;
            }
        }
        tracing::debug!(channel_id, "chat key rotated");
        true
    }

    /// Handles `MsgChatKeyRequest` (`handleChatKeyRequest` in `e2e.go`).
    pub async fn handle_chat_key_request(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChatKeyRequest>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed chat_key_request: {err}"),
                    )
                    .await;
            }
        };
        if self.deps.authority.is_some()
            && let Err(err) =
                self.require_role_access(client, msg.channel_id, &Capability::READ_HISTORY)
        {
            return self.send_role_error(client, origin, err).await;
        }
        if msg.key_ids.is_empty() || msg.key_ids.len() > MAX_KEYS_PER_RESPONSE {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "key_ids count must be 1..64",
                )
                .await;
        }
        if !self.chat_rate.allow(&client.unique_id(), Instant::now()) {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "chat rate limit exceeded \u{2014} slow down",
                )
                .await;
        }
        let Some(sm) = self.deps.state.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat key manager unavailable",
                )
                .await;
        };
        let Some(mgr) = self.chat_keys.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat key manager unavailable",
                )
                .await;
        };
        let sc = sm.get_client(&client.id());
        let pub_key = sc.map(|c| c.e2e_public_key).unwrap_or_default();
        if pub_key.is_empty() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "e2e public key not published",
                )
                .await;
        }
        let readable = if self.deps.authority.is_some() {
            self.require_role_access(client, msg.channel_id, &Capability::VIEW_CHANNEL)
                .is_ok()
        } else {
            true
        };
        if !readable {
            return self
                .write_message(
                    client,
                    MSG_CHAT_KEY_BUNDLE,
                    &ChatKeyBundle {
                        channel_id: msg.channel_id,
                        keys: Vec::new(),
                        refused: msg.key_ids,
                        truncated: false,
                    },
                )
                .await;
        }
        let mut bundle = ChatKeyBundle {
            channel_id: msg.channel_id,
            keys: Vec::new(),
            refused: Vec::new(),
            truncated: false,
        };
        for id in msg.key_ids {
            match mgr.seal_for(msg.channel_id, id, &pub_key).await {
                Ok(ck) => bundle.keys.push(ck),
                Err(_) => bundle.refused.push(id),
            }
        }
        if self.deps.authority.is_none() {
            return self
                .write_message(client, MSG_CHAT_KEY_BUNDLE, &bundle)
                .await;
        }
        self.write_if_allowed(
            client,
            origin,
            bundle.channel_id,
            &Capability::READ_HISTORY,
            MSG_CHAT_KEY_BUNDLE,
            &bundle,
        )
        .await
    }

    /// Handles `MsgPreKeyPublish` (`handlePreKeyPublish` in `prekeys.go`).
    pub async fn handle_prekey_publish(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        if self.deps.authority.is_some()
            && let Err(err) = self.require_role_session(client)
        {
            return self.send_role_error(client, origin, err).await;
        }
        let msg = match decode::<PreKeyPublish>(Some(frame)) {
            Ok(m) => m,
            Err(_) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "malformed prekey publish",
                    )
                    .await;
            }
        };
        if client.user_id() <= 0 {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "registered account required for asynchronous prekeys",
                )
                .await;
        }
        let Some(prekeys) = self.deps.prekeys.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "prekey store unavailable",
                )
                .await;
        };
        let bundle = E2eePreKeyBundle {
            identity_dh: msg.identity_dh.clone(),
            signing_public: msg.signing_public.clone(),
            signed_pre_key_id: msg.signed_prekey_id,
            signed_pre_key: msg.signed_prekey.clone(),
            signature: msg.signature.clone(),
            ..Default::default()
        };
        if msg.signed_prekey_id == 0
            || !verify_pre_key_bundle(&bundle)
            || msg.one_time_prekeys.len() > MAX_PUBLISHED_ONE_TIME_PREKEYS
        {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid signed prekey bundle",
                )
                .await;
        }
        let auth_key = client.device_session_key();
        if !auth_key.is_empty() {
            let bound = load_public_key(&auth_key);
            if !matches!(bound, Ok(k) if k.as_slice() == msg.signing_public.as_slice()) {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        "prekey signing key does not match authenticated identity",
                    )
                    .await;
            }
        }
        let rate_key = format!("{}:prekey-publish", client.unique_id());
        if !self.chat_rate.allow(&rate_key, Instant::now()) {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "prekey publish rate limit exceeded",
                )
                .await;
        }
        let mut seen = HashSet::with_capacity(msg.one_time_prekeys.len());
        let mut one_time = Vec::with_capacity(msg.one_time_prekeys.len());
        for key in &msg.one_time_prekeys {
            if key.key_id == 0 || key.public_key.len() != 32 || !seen.insert(key.key_id) {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "invalid or duplicate one-time prekey",
                    )
                    .await;
            }
            one_time.push(StorePreKey {
                key_id: key.key_id,
                public_key: key.public_key.clone(),
                signature: Vec::new(),
                one_time: true,
            });
        }
        match prekeys.prekey_identity(client.user_id()).await {
            Ok(prev) if !prev.is_empty() && !equal_fingerprint(&prev, &msg.identity_dh) => {
                self.audit(
                    &client.unique_id(),
                    "e2ee_identity_changed",
                    &client.unique_id(),
                    "signed prekey identity changed",
                )
                .await;
            }
            Ok(_) | Err(BackendError::NoPreKeyBundle) => {}
            Err(_) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "loading stored prekey identity failed",
                    )
                    .await;
            }
        }
        let store_bundle = StorePreKeyBundle {
            identity_dh: msg.identity_dh,
            signing_public: msg.signing_public,
            signed_prekey_id: msg.signed_prekey_id,
            signed_prekey: msg.signed_prekey,
            signature: msg.signature,
            one_time_prekey: None,
        };
        if prekeys
            .publish_prekey_bundle(client.user_id(), &store_bundle, &one_time)
            .await
            .is_err()
        {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "publishing prekeys failed",
                )
                .await;
        }
        self.audit(
            &client.unique_id(),
            "e2ee_prekeys_publish",
            &client.unique_id(),
            &format!("one_time={}", one_time.len()),
        )
        .await;
        Ok(())
    }

    /// Handles `MsgPreKeyQuery` (`handlePreKeyQuery` in `prekeys.go`).
    pub async fn handle_prekey_query(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        if self.deps.authority.is_some()
            && let Err(err) = self.require_role_session(client)
        {
            return self.send_role_error(client, origin, err).await;
        }
        let msg = match decode::<PreKeyQuery>(Some(frame)) {
            Ok(m) if !m.unique_id.is_empty() => m,
            _ => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "target unique ID is required",
                    )
                    .await;
            }
        };
        if client.user_id() <= 0 {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "registered account required for asynchronous prekeys",
                )
                .await;
        }
        let rate_key = format!("{}:prekey", client.unique_id());
        if !self.chat_rate.allow(&rate_key, Instant::now()) {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "prekey query rate limit exceeded",
                )
                .await;
        }
        let (Some(prekeys), Some(auth_backend)) =
            (self.deps.prekeys.as_ref(), self.deps.auth.as_ref())
        else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "prekey directory unavailable",
                )
                .await;
        };
        let target = match auth_backend.lookup_user(&msg.unique_id).await {
            Ok(u) => u,
            Err(_) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_FOUND,
                        "prekey bundle not found",
                    )
                    .await;
            }
        };
        let bundle = match prekeys.consume_prekey_bundle(target.id).await {
            Ok(b) => b,
            Err(BackendError::NoPreKeyBundle) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_FOUND,
                        "prekey bundle not found",
                    )
                    .await;
            }
            Err(_) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "loading prekey bundle failed",
                    )
                    .await;
            }
        };
        let mut response = PreKeyBundle {
            unique_id: msg.unique_id,
            identity_dh: bundle.identity_dh,
            signing_public: bundle.signing_public,
            signed_prekey_id: bundle.signed_prekey_id,
            signed_prekey: bundle.signed_prekey,
            signature: bundle.signature,
            one_time_key_id: 0,
            one_time_prekey: Vec::new(),
        };
        if let Some(otk) = bundle.one_time_prekey {
            response.one_time_key_id = otk.key_id;
            response.one_time_prekey = otk.public_key;
        }
        self.write_message(client, MSG_PRE_KEY_BUNDLE, &response)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::{Deps, StaticRoleAuthority};
    use crate::transport::read_frame_limit_async;
    use noxa_authorization::{ChannelPolicy, Role, RolePolicy};
    use noxa_chatcrypto::load_kek_ring;
    use noxa_config::Config;
    use noxa_e2ee::generate_x25519;
    use noxa_state::{Channel, Client as StateClient, Manager as StateManager};
    use noxa_store::ScopeKey;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::duplex;

    #[derive(Default)]
    struct TestScopeKeys {
        rows: Mutex<HashMap<(i64, u32), ScopeKey>>,
        next_id: Mutex<HashMap<i64, u32>>,
    }

    #[async_trait]
    impl ScopeKeyStore for TestScopeKeys {
        async fn current_scope_key(&self, scope: i64) -> Result<Option<ScopeKey>, BackendError> {
            let rows = self.rows.lock().unwrap();
            let best = rows
                .iter()
                .filter(|((s, _), _)| *s == scope)
                .max_by_key(|((_, id), _)| *id)
                .map(|(_, v)| v.clone());
            Ok(best)
        }
        async fn get_scope_key(
            &self,
            scope: i64,
            key_id: u32,
        ) -> Result<Option<ScopeKey>, BackendError> {
            Ok(self.rows.lock().unwrap().get(&(scope, key_id)).cloned())
        }
        async fn alloc_scope_key_id(&self, scope: i64) -> Result<u32, BackendError> {
            let mut next = self.next_id.lock().unwrap();
            let e = next.entry(scope).or_insert(0);
            *e += 1;
            Ok(*e)
        }
        async fn insert_scope_key(
            &self,
            scope: i64,
            key_id: u32,
            wrapped: &[u8],
            kek_id: u16,
        ) -> Result<(), BackendError> {
            self.rows.lock().unwrap().insert(
                (scope, key_id),
                ScopeKey {
                    key_id,
                    wrapped: wrapped.to_vec(),
                    kek_id,
                    created_at: time::OffsetDateTime::now_utc(),
                    retired_at: None,
                },
            );
            Ok(())
        }
        async fn rotate_scope_key(
            &self,
            scope: i64,
            key_id: u32,
            wrapped: &[u8],
            kek_id: u16,
        ) -> Result<(), BackendError> {
            self.insert_scope_key(scope, key_id, wrapped, kek_id).await
        }
        async fn count_scope_keys(&self) -> Result<i64, BackendError> {
            Ok(self.rows.lock().unwrap().len() as i64)
        }
    }

    #[tokio::test]
    async fn do_rotate_scope_key_enforces_view_channel_and_prefers_state_key() {
        let state = Arc::new(StateManager::new());
        state.add_channel(Channel {
            channel_id: 10,
            name: "Restricted".to_string(),
            ..Default::default()
        });
        // User 1 is owner (has VIEW_CHANNEL on channel 10); user 2 only has @everyone (empty perms).
        let policy = RolePolicy {
            revision: 1,
            owner_id: 1,
            everyone_id: 1,
            roles: vec![Role {
                id: 1,
                name: "@everyone".to_string(),
                permissions: vec![],
                ..Default::default()
            }],
            channels: vec![ChannelPolicy {
                channel_id: 10,
                ..Default::default()
            }],
            ..Default::default()
        };
        let kek_b64 = STANDARD.encode([0x5au8; 32]);
        let kek = Arc::new(load_kek_ring(Path::new(""), &kek_b64, false).unwrap());
        let server = TcpServer::new(
            Config::default(),
            Deps {
                state: Some(state.clone()),
                authority: Some(Arc::new(StaticRoleAuthority::new(policy))),
                scope_keys: Some(Arc::new(TestScopeKeys::default())),
                chat_kek: Some(kek),
                ..Default::default()
            },
        );

        let (w1, mut r1) = duplex(16 * 1024);
        let c1 = Client::new(
            "c-allow".to_string(),
            "127.0.0.1:1001".to_string(),
            false,
            String::new(),
            "tcp",
            Some(Box::new(w1)),
        );
        c1.set_identity("u1", "Allowed", 1, false);
        c1.set_x25519("stale-invalid-key-not-used");

        let (w2, mut r2) = duplex(16 * 1024);
        let c2 = Client::new(
            "c-deny".to_string(),
            "127.0.0.1:1002".to_string(),
            false,
            String::new(),
            "tcp",
            Some(Box::new(w2)),
        );
        c2.set_identity("u2", "Denied", 2, false);

        let kp1 = generate_x25519().unwrap();
        let kp2 = generate_x25519().unwrap();
        let x1_b64 = STANDARD.encode(kp1.public);
        let x2_b64 = STANDARD.encode(kp2.public);
        c2.set_x25519(&x2_b64);

        server.register_client(&c1);
        server.register_client(&c2);
        state.add_client(StateClient {
            client_id: "c-allow".to_string(),
            unique_id: "u1".to_string(),
            user_id: 1,
            e2e_public_key: x1_b64,
            ..Default::default()
        });
        state.add_client(StateClient {
            client_id: "c-deny".to_string(),
            unique_id: "u2".to_string(),
            user_id: 2,
            e2e_public_key: x2_b64,
            ..Default::default()
        });
        state.move_client("c-allow", 10).unwrap();
        state.move_client("c-deny", 10).unwrap();

        server.do_rotate_scope_key(10).await;

        // Allowed client MUST receive the rotated key (sealed using state's fresh X25519 key).
        let f1 = tokio::time::timeout(
            Duration::from_secs(2),
            read_frame_limit_async(&mut r1, 64 * 1024),
        )
        .await
        .expect("allowed client receives rotated key")
        .unwrap();
        assert_eq!(f1.msg_type, MSG_CHANNEL_KEY.raw());
        let ck: ChannelKey = decode(Some(&f1)).unwrap();
        assert_eq!(ck.channel_id, 10);
        assert_eq!(ck.key_id, 1);

        // Denied client MUST NOT receive the rotated key even though it is listed in channel_members.
        let denied_res = tokio::time::timeout(
            Duration::from_millis(100),
            read_frame_limit_async(&mut r2, 64 * 1024),
        )
        .await;
        assert!(
            denied_res.is_err(),
            "denied client without VIEW_CHANNEL must not receive rotated scope key"
        );
    }

    #[tokio::test]
    async fn do_rotate_scope_key_rechecks_view_channel_after_async_seal() {
        use crate::deps::RoleAuthorityBackend;
        use noxa_authorization::RoleEvaluator;
        use std::sync::atomic::AtomicBool;

        struct ToggleAuth {
            allow: AtomicBool,
        }
        #[async_trait]
        impl RoleAuthorityBackend for ToggleAuth {
            fn evaluator(&self) -> Result<RoleEvaluator, AuthzError> {
                let perms = if self.allow.load(Ordering::SeqCst) {
                    vec![Capability::VIEW_CHANNEL]
                } else {
                    Vec::new()
                };
                RoleEvaluator::new(RolePolicy {
                    revision: 1,
                    owner_id: 99,
                    everyone_id: 1,
                    roles: vec![Role {
                        id: 1,
                        name: "@everyone".to_string(),
                        permissions: perms,
                        ..Default::default()
                    }],
                    channels: vec![ChannelPolicy {
                        channel_id: 10,
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .map_err(AuthzError::from)
            }
            async fn refresh_if_changed(&self, _: i64, _: bool) -> Result<(), AuthzError> {
                Ok(())
            }
        }

        struct RevokingSealer {
            auth: Arc<ToggleAuth>,
            rotations: AtomicUsize,
        }
        #[async_trait]
        impl ChatKeySealer for RevokingSealer {
            fn configured(&self) -> bool {
                true
            }
            async fn seal_current_for(
                &self,
                scope: i64,
                _: &str,
            ) -> Result<Option<ChannelKey>, BackendError> {
                // Revoke VIEW_CHANNEL while the async seal is in flight.
                self.auth.allow.store(false, Ordering::SeqCst);
                Ok(Some(ChannelKey {
                    channel_id: scope,
                    key_id: 2,
                    sealed_key: "sealed".to_string(),
                }))
            }
            async fn rotate_scope_key(&self, _: i64) -> bool {
                self.rotations.fetch_add(1, Ordering::SeqCst);
                true
            }
        }

        let auth = Arc::new(ToggleAuth {
            allow: AtomicBool::new(true),
        });
        let sealer = Arc::new(RevokingSealer {
            auth: Arc::clone(&auth),
            rotations: AtomicUsize::new(0),
        });
        let state = Arc::new(StateManager::new());
        state.add_channel(Channel {
            channel_id: 10,
            name: "Restricted".to_string(),
            ..Default::default()
        });
        let server = TcpServer::new(
            Config::default(),
            Deps {
                state: Some(Arc::clone(&state)),
                authority: Some(auth),
                chat_key_sealer: Some(Arc::clone(&sealer) as Arc<dyn ChatKeySealer>),
                ..Default::default()
            },
        );
        let (s1, mut r1) = duplex(16 * 1024);
        let c1 = Client::new(
            "c-rev".to_string(),
            "127.0.0.1:1001".to_string(),
            false,
            String::new(),
            "tls",
            Some(Box::new(s1)),
        );
        c1.set_identity("u1", "User1", 1, false);
        server.register_client(&c1);
        state.add_client(StateClient {
            client_id: "c-rev".to_string(),
            unique_id: "u1".to_string(),
            user_id: 1,
            e2e_public_key: STANDARD.encode([0x22u8; 32]),
            ..Default::default()
        });
        state.move_client("c-rev", 10).unwrap();

        server.do_rotate_scope_key(10).await;
        assert_eq!(sealer.rotations.load(Ordering::SeqCst), 1);
        let res = tokio::time::timeout(
            Duration::from_millis(80),
            read_frame_limit_async(&mut r1, 64 * 1024),
        )
        .await;
        assert!(
            res.is_err(),
            "client whose VIEW_CHANNEL was revoked during async seal must not receive MSG_CHANNEL_KEY"
        );
    }

    /// A server where the owner sits in channel 10, and the owner's end of the line.
    fn server_with_member(
        sealer: Option<Arc<dyn ChatKeySealer>>,
    ) -> (Arc<TcpServer>, Arc<Client>, tokio::io::DuplexStream) {
        let state = Arc::new(StateManager::new());
        state.add_channel(Channel {
            channel_id: 10,
            ..Default::default()
        });
        let server = TcpServer::new(
            Config::default(),
            Deps {
                state: Some(Arc::clone(&state)),
                authority: Some(Arc::new(StaticRoleAuthority::new(RolePolicy {
                    revision: 1,
                    owner_id: 1,
                    everyone_id: 1,
                    roles: vec![Role {
                        id: 1,
                        name: "@everyone".to_string(),
                        ..Default::default()
                    }],
                    channels: vec![ChannelPolicy {
                        channel_id: 10,
                        ..Default::default()
                    }],
                    ..Default::default()
                }))),
                chat_key_sealer: sealer,
                ..Default::default()
            },
        );
        let (ours, theirs) = duplex(16 * 1024);
        let client = Client::new(
            "c-1".to_string(),
            "127.0.0.1:1001".to_string(),
            false,
            String::new(),
            "tls",
            Some(Box::new(ours)),
        );
        client.set_identity("u1", "User1", 1, false);
        client.set_x25519("key");
        server.register_client(&client);
        state.add_client(StateClient {
            client_id: "c-1".to_string(),
            unique_id: "u1".to_string(),
            user_id: 1,
            ..Default::default()
        });
        state.move_client("c-1", 10).unwrap();
        (server, client, theirs)
    }

    #[tokio::test(start_paused = true)]
    async fn slow_sealing_does_not_rotate_again() {
        struct SlowSealer(AtomicUsize);
        #[async_trait]
        impl ChatKeySealer for SlowSealer {
            fn configured(&self) -> bool {
                true
            }
            async fn seal_current_for(
                &self,
                scope: i64,
                key: &str,
            ) -> Result<Option<ChannelKey>, BackendError> {
                if key == "stuck" {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(Duration::from_secs(15)).await;
                Ok(Some(ChannelKey {
                    channel_id: scope,
                    key_id: 2,
                    sealed_key: "sealed".to_string(),
                }))
            }
            async fn rotate_scope_key(&self, _: i64) -> bool {
                self.0.fetch_add(1, Ordering::SeqCst);
                true
            }
        }
        let sealer = Arc::new(SlowSealer(Default::default()));
        let (server, _client, mut line) = server_with_member(Some(Arc::clone(&sealer) as _));
        // Sorts before "c-1"; its key is never sealed.
        let (ours, _theirs) = tokio::io::duplex(1024);
        let stuck = Client::new(
            "a-1".to_string(),
            "127.0.0.1:1002".to_string(),
            false,
            String::new(),
            "tls",
            Some(Box::new(ours)),
        );
        stuck.set_identity("u1", "User1", 1, false);
        stuck.set_x25519("stuck");
        server.register_client(&stuck);
        let state = server.deps.state.as_ref().unwrap();
        state.add_client(StateClient {
            client_id: "a-1".to_string(),
            ..Default::default()
        });
        state.move_client("a-1", 10).unwrap();
        crate::content_ext::ChatContentExtension::new()
            .rotate_and_redistribute_scope_key(&server, 10)
            .await;
        tokio::time::sleep(Duration::from_secs(300)).await;
        assert_eq!(sealer.0.load(Ordering::SeqCst), 1);
        let frame = read_frame_limit_async(&mut line, 64 * 1024).await.unwrap();
        assert_eq!(frame.msg_type, MSG_CHANNEL_KEY.raw());
    }

    /// Keys are sealed a few at a time. A key that is never sealed and clients
    /// whose delivery has to wait keep the new key from nobody else.
    #[tokio::test(start_paused = true)]
    async fn few_keys_are_sealed_at_once_and_all_others_arrive() {
        #[derive(Default)]
        struct Counting(AtomicUsize, AtomicUsize);
        #[async_trait]
        impl ChatKeySealer for Counting {
            fn configured(&self) -> bool {
                true
            }
            async fn seal_current_for(
                &self,
                scope: i64,
                key: &str,
            ) -> Result<Option<ChannelKey>, BackendError> {
                let now = self.0.fetch_add(1, Ordering::SeqCst) + 1;
                self.1.fetch_max(now, Ordering::SeqCst);
                if key == "stuck" {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
                self.0.fetch_sub(1, Ordering::SeqCst);
                Ok(Some(ChannelKey {
                    channel_id: scope,
                    key_id: 2,
                    sealed_key: "sealed".to_string(),
                }))
            }
            async fn rotate_scope_key(&self, _: i64) -> bool {
                true
            }
        }
        for of_server in [false, true] {
            let sealer = Arc::new(Counting::default());
            let (server, _client, _line) = server_with_member(Some(Arc::clone(&sealer) as _));
            let state = server.deps.state.clone().unwrap();
            let mut lines = Vec::new();
            let mut held = Vec::new();
            // They sort before "c-1": first the stuck one, then 20 busy ones.
            for i in 0..60 {
                let id = format!("a-{i:02}");
                let (ours, theirs) = duplex(16 * 1024);
                let client = Client::new(
                    id.clone(),
                    "127.0.0.1:1002".to_string(),
                    false,
                    String::new(),
                    "tls",
                    Some(Box::new(ours)),
                );
                client.set_identity("u1", "User1", 1, false);
                client.set_x25519(if i == 0 { "stuck" } else { "key" });
                server.register_client(&client);
                state.add_client(StateClient {
                    client_id: id.clone(),
                    ..Default::default()
                });
                state.move_client(&id, 10).unwrap();
                lines.push(theirs);
                held.push(client);
            }
            let mut busy = Vec::new();
            for client in &held[1..=20] {
                busy.push(client.lock_role_request().await);
            }
            let rotating = Arc::clone(&server);
            let rotation = tokio::spawn(async move {
                if of_server {
                    rotating.do_rotate_scope_key(10).await;
                } else {
                    crate::content_ext::ChatContentExtension::new()
                        .rotate_and_redistribute_scope_key(&rotating, 10)
                        .await;
                }
            });
            for line in &mut lines[21..] {
                let read = read_frame_limit_async(line, 64 * 1024);
                // The rotation itself may start a minute later.
                let limit = Duration::from_secs(120);
                let frame = tokio::time::timeout(limit, read).await.unwrap().unwrap();
                assert_eq!(frame.msg_type, MSG_CHANNEL_KEY.raw());
            }
            assert_eq!(sealer.1.load(Ordering::SeqCst), MAX_SEALS);
            drop(busy);
            for line in &mut lines[1..=20] {
                read_frame_limit_async(line, 64 * 1024).await.unwrap();
            }
            rotation.await.unwrap();
        }
    }

    /// A policy that is refused at once, for as long as one asks, still ends.
    #[tokio::test(start_paused = true)]
    async fn an_outage_answered_at_once_closes_the_client() {
        struct Down;
        #[async_trait]
        impl crate::deps::RoleAuthorityBackend for Down {
            fn evaluator(&self) -> Result<noxa_authorization::RoleEvaluator, AuthzError> {
                Err(AuthzError::Unavailable(None))
            }
            async fn refresh_if_changed(&self, _: i64, _: bool) -> Result<(), AuthzError> {
                Ok(())
            }
        }
        let server = TcpServer::new(
            Config::default(),
            Deps {
                authority: Some(Arc::new(Down)),
                ..Default::default()
            },
        );
        let (ours, _line) = duplex(1024);
        let client = Client::new(
            "c-1".to_string(),
            "127.0.0.1:1001".to_string(),
            false,
            String::new(),
            "tls",
            Some(Box::new(ours)),
        );
        server.register_client(&client);
        let started = tokio::time::Instant::now();
        let limit = Duration::from_secs(600);
        let lease = tokio::time::timeout(limit, server.lease_when_available(&client)).await;
        assert!(lease.expect("it never gives up").is_none());
        assert!(client.is_closed());
        assert!((60..=121).contains(&started.elapsed().as_secs()));
    }

    /// What waits for a client that does not read is limited in time, counted
    /// from the start, and in bytes.
    #[tokio::test(start_paused = true)]
    async fn queued_frames_have_a_common_deadline_and_a_byte_limit() {
        let frame = |size| noxa_netproto::Frame::new(MSG_CHANNEL_KEY.raw(), vec![0; size]);
        let (_server, client, _line) = server_with_member(None);
        let _busy = client.wmu.lock().await;
        client.queue_frame(frame(10), Duration::from_millis(1500));
        tokio::time::sleep(Duration::from_millis(1400)).await;
        assert!(!client.is_closed());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(client.is_closed(), "waited longer than its limit");

        let (_server, client, _line) = server_with_member(None);
        let _busy = client.wmu.lock().await;
        // The subscriptions, then the tree of a large server, twice.
        for size in [100, 2 << 20, 100, 2 << 20] {
            client.queue_frame(frame(size), Duration::from_secs(5));
        }
        assert!(!client.is_closed(), "large trees are allowed");
        for _ in 0..3 {
            client.queue_frame(frame(200 << 10), Duration::from_secs(5));
        }
        assert!(client.is_closed(), "too much waits");
    }

    /// The time to wait for the turn and the time to write are one limit.
    #[tokio::test(start_paused = true)]
    async fn an_answer_does_not_wait_forever_for_its_turn() {
        let (server, client, _line) = server_with_member(None);
        let _busy = client.wmu.lock().await;
        let key = ChannelKey::default();
        let write = server.write_if_allowed(
            &client,
            noxa_netproto::MSG_CHAT_KEY_REQUEST,
            10,
            &Capability::VIEW_CHANNEL,
            MSG_CHANNEL_KEY,
            &key,
        );
        let limit = Duration::from_secs(60);
        assert!(tokio::time::timeout(limit, write).await.unwrap().is_err());
        assert!(client.is_closed());
    }

    /// A snapshot still waiting to be written must not hide a newer one.
    #[tokio::test]
    async fn a_waiting_snapshot_does_not_suppress_a_later_change() {
        let (server, client, mut line) = server_with_member(None);
        let state = server.deps.state.clone().unwrap();
        let changed = br#"{"type":"status_changed","data":{}}"#;
        let snapshot = || {
            let policy = server.deps.authority.as_ref().unwrap().evaluator().unwrap();
            server.role_broadcast_frame(&client, changed, &policy)
        };
        let busy = client.wmu.lock().await;
        server.send_snapshot(&client).await.unwrap();
        assert!(snapshot().is_none(), "the waiting one says the same");
        state.set_status("c-1", "away", "");
        assert!(snapshot().is_some());
        drop(busy);
        read_frame_limit_async(&mut line, 64 * 1024).await.unwrap();
        client.flush_replies().await;
        state.set_status("c-1", "", "");
        assert!(snapshot().is_some(), "the client would keep \"away\"");
    }
}
