//! Server-side per-scope chat key manager and legacy plaintext-to-ciphertext
//! backfill (port of `internal/server/chatkeys.go` and `chatmigrate.go`).
//!
//! Uses pure-Rust XSalsa20-Poly1305 (`crypto_secretbox`) + X25519 + HSalsa20 +
//! Blake2b-192 anonymous sealed boxes compatible with
//! `golang.org/x/crypto/nacl/{box,secretbox}`, zero `unsafe`, zero `ring`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use blake2::digest::consts::U24;
use blake2::{Blake2b, Digest};
use crypto_secretbox::aead::{Aead, KeyInit};
use crypto_secretbox::{Nonce, XSalsa20Poly1305};
use noxa_chatcrypto::KekRing;
use noxa_netproto::ChannelKey;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::Mutex as AsyncMutex;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

use crate::content_store::ChatStore;
use crate::deps::{BackendError, ChatKeySealer, ScopeKeyStore};
use crate::hub::GLOBAL_CHAT_SCOPE;

/// Caps the per-scope in-memory cache of retired generations.
pub const MAX_ARCHIVAL_GENERATIONS: usize = 64;

/// Caps sealed generations piggybacked onto one history/pins/key response.
pub const MAX_KEYS_PER_RESPONSE: usize = 64;

/// Server setting key stamping completion of legacy plaintext backfill.
pub const BACKFILL_MARKER: &str = "chat_ciphertext_backfill_at";

/// Page size for resumable legacy plaintext backfill.
pub const BACKFILL_PAGE_SIZE: i64 = 500;

/// Operator warning logged after encrypting legacy chat history in place.
pub const DEAD_TUPLE_WARNING: &str = "legacy chat history encrypted in place. THE OLD PLAINTEXT IS NOT GONE: \
run VACUUM (FULL, ANALYZE) chat_messages, then rotate or destroy every base \
backup and WAL archive taken before this upgrade.";

/// Poly1305 authentication tag overhead in bytes (`secretbox.Overhead`).
const SECRETBOX_OVERHEAD: usize = 16;

/// Overhead of `box_seal_anonymous`: 32-byte ephemeral public key + 16-byte tag.
const ANONYMOUS_OVERHEAD: usize = 32 + SECRETBOX_OVERHEAD;

/// Structured errors from [`ChatKeyManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatKeyError {
    NoScopeKey,
    Unconfigured,
    InvalidPublicKey,
    InvalidCiphertext,
    DecryptFailed,
    Internal(String),
}

impl fmt::Display for ChatKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoScopeKey => f.write_str("no chat key generation for this scope"),
            Self::Unconfigured => f.write_str("chat key persistence is not configured"),
            Self::InvalidPublicKey => {
                f.write_str("invalid X25519 public key (want 32-byte base64)")
            }
            Self::InvalidCiphertext => f.write_str("invalid scope ciphertext"),
            Self::DecryptFailed => f.write_str("scope decryption failed"),
            Self::Internal(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ChatKeyError {}

// --- Pure-Rust NaCl secretbox / box_seal_anonymous helpers ---

/// Generates an X25519 `(public, private)` keypair using OS randomness.
pub fn generate_x25519_keypair() -> Result<([u8; 32], [u8; 32]), ChatKeyError> {
    let mut priv_bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(priv_bytes.as_mut())
        .map_err(|e| ChatKeyError::Internal(format!("generating X25519 key: {e}")))?;
    let secret = StaticSecret::from(*priv_bytes);
    let public = PublicKey::from(&secret);
    Ok((*public.as_bytes(), secret.to_bytes()))
}

/// Encrypts `plaintext` with XSalsa20-Poly1305 (`nacl/secretbox.Seal`).
#[must_use]
pub fn secretbox_seal(plaintext: &[u8], nonce: &[u8; 24], key: &[u8; 32]) -> Vec<u8> {
    let cipher = XSalsa20Poly1305::new(key.into());
    cipher
        .encrypt(Nonce::from_slice(nonce), plaintext)
        .expect("secretbox encryption does not fail for bounded messages")
}

/// Decrypts `ciphertext` with XSalsa20-Poly1305 (`nacl/secretbox.Open`).
#[must_use]
pub fn secretbox_open(ciphertext: &[u8], nonce: &[u8; 24], key: &[u8; 32]) -> Option<Vec<u8>> {
    if ciphertext.len() < SECRETBOX_OVERHEAD {
        return None;
    }
    let cipher = XSalsa20Poly1305::new(key.into());
    cipher.decrypt(Nonce::from_slice(nonce), ciphertext).ok()
}

fn box_precompute(peer_public: &[u8; 32], own_private: &[u8; 32]) -> Option<Zeroizing<[u8; 32]>> {
    let secret = StaticSecret::from(*own_private);
    let shared = secret.diffie_hellman(&PublicKey::from(*peer_public));
    if !shared.was_contributory() {
        return None;
    }
    let zero_nonce = [0u8; 16];
    let mut derived = salsa20::hsalsa::<salsa20::cipher::consts::U10>(
        shared.as_bytes().into(),
        (&zero_nonce).into(),
    );
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&derived);
    derived.as_mut_slice().zeroize();
    Some(out)
}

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
) -> Result<Vec<u8>, ChatKeyError> {
    let (eph_pub, eph_priv_raw) = generate_x25519_keypair()?;
    let eph_priv = Zeroizing::new(eph_priv_raw);
    let shared =
        box_precompute(recipient_public, &eph_priv).ok_or(ChatKeyError::InvalidPublicKey)?;
    let nonce = anonymous_nonce(&eph_pub, recipient_public);
    let sealed = secretbox_seal(plaintext, &nonce, &shared);
    let mut out = Vec::with_capacity(32 + sealed.len());
    out.extend_from_slice(&eph_pub);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Opens an anonymous sealed box (`nacl/box.OpenAnonymous`).
#[must_use]
pub fn box_open_anonymous(
    sealed: &[u8],
    recipient_public: &[u8; 32],
    recipient_private: &[u8; 32],
) -> Option<Vec<u8>> {
    if sealed.len() < ANONYMOUS_OVERHEAD {
        return None;
    }
    let eph_pub: [u8; 32] = sealed[..32].try_into().ok()?;
    let shared = box_precompute(&eph_pub, recipient_private)?;
    let nonce = anonymous_nonce(&eph_pub, recipient_public);
    secretbox_open(&sealed[32..], &nonce, &shared)
}

/// Encrypts `plain` with a raw 32-byte scope key (`base64(nonce[24] || secretbox)`).
pub fn seal_scope_body(key: &[u8; 32], plain: &str) -> Result<String, ChatKeyError> {
    let mut nonce = [0u8; 24];
    getrandom::fill(&mut nonce)
        .map_err(|e| ChatKeyError::Internal(format!("generating nonce: {e}")))?;
    let sealed = secretbox_seal(plain.as_bytes(), &nonce, key);
    let mut combined = Vec::with_capacity(24 + sealed.len());
    combined.extend_from_slice(&nonce);
    combined.extend_from_slice(&sealed);
    Ok(BASE64_STANDARD.encode(combined))
}

/// Decrypts a scope-encrypted body (`base64(nonce[24] || secretbox)`).
pub fn open_scope_body(key: &[u8; 32], blob_b64: &str) -> Result<String, ChatKeyError> {
    let raw = BASE64_STANDARD
        .decode(blob_b64)
        .map_err(|_| ChatKeyError::InvalidCiphertext)?;
    if raw.len() < 24 {
        return Err(ChatKeyError::InvalidCiphertext);
    }
    let nonce: [u8; 24] = raw[..24]
        .try_into()
        .map_err(|_| ChatKeyError::InvalidCiphertext)?;
    let plain = secretbox_open(&raw[24..], &nonce, key).ok_or(ChatKeyError::DecryptFailed)?;
    String::from_utf8(plain).map_err(|_| ChatKeyError::DecryptFailed)
}

// --- ChatKeyManager ---

#[derive(Default)]
struct ScopeEntry {
    loaded: bool,
    deleted: bool,
    cur_id: u32,
    cur_key: [u8; 32],
    old: HashMap<u32, [u8; 32]>,
    old_lru: VecDeque<u32>,
}

impl Drop for ScopeEntry {
    fn drop(&mut self) {
        self.cur_key.zeroize();
        for key in self.old.values_mut() {
            key.zeroize();
        }
    }
}

/// Failure callback invoked on public [`ChatKeyManager`] operation boundaries.
pub type ChatKeyFailureFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Generates, persists, caches, seals, and rotates per-scope chat keys
/// (`chatKeyManager` in `chatkeys.go`).
pub struct ChatKeyManager {
    scopes: StdMutex<HashMap<i64, Arc<AsyncMutex<ScopeEntry>>>>,
    store: Option<Arc<dyn ScopeKeyStore>>,
    kek: Option<Arc<KekRing>>,
    on_failure: Option<ChatKeyFailureFn>,
}

impl ChatKeyManager {
    #[must_use]
    pub fn new(
        store: Option<Arc<dyn ScopeKeyStore>>,
        kek: Option<Arc<KekRing>>,
        on_failure: Option<ChatKeyFailureFn>,
    ) -> Self {
        Self {
            scopes: StdMutex::new(HashMap::new()),
            store,
            kek,
            on_failure,
        }
    }

    fn report_failure(&self, operation: &str) {
        if let Some(cb) = self.on_failure.as_ref() {
            cb(operation);
        }
    }

    /// Reports whether both persistence and KEK wrapping are wired.
    #[must_use]
    pub fn configured(&self) -> bool {
        self.store.is_some() && self.kek.is_some()
    }

    fn entry(&self, scope: i64) -> Arc<AsyncMutex<ScopeEntry>> {
        let mut map = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(scope)
                .or_insert_with(|| Arc::new(AsyncMutex::new(ScopeEntry::default()))),
        )
    }

    /// Drops the cache entry of a scope that has no key, so lookups of made-up
    /// scope ids do not grow the map.
    fn evict_if_empty(&self, scope: i64, entry_arc: &Arc<AsyncMutex<ScopeEntry>>, e: &ScopeEntry) {
        if e.deleted || e.cur_id != 0 || !e.old.is_empty() {
            return;
        }
        let mut map = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(&scope)
            .is_some_and(|cur| Arc::ptr_eq(cur, entry_arc))
            && Arc::strong_count(entry_arc) == 2
        {
            map.remove(&scope);
        }
    }

    /// Number of currently cached scope entries (for observability & tests).
    #[must_use]
    pub fn cached_scope_count(&self) -> usize {
        self.scopes.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    async fn load_locked(&self, entry: &mut ScopeEntry, scope: i64) -> Result<(), ChatKeyError> {
        if entry.deleted {
            return Err(ChatKeyError::NoScopeKey);
        }
        if entry.loaded {
            return Ok(());
        }
        let (Some(store), Some(kek)) = (self.store.as_ref(), self.kek.as_ref()) else {
            return Err(ChatKeyError::Unconfigured);
        };
        let row = store
            .current_scope_key(scope)
            .await
            .map_err(|e| ChatKeyError::Internal(format!("loading scope key: {e}")))?;
        let Some(row) = row else {
            entry.loaded = true;
            return Ok(());
        };
        let key = kek.unwrap(row.kek_id, &row.wrapped).map_err(|e| {
            ChatKeyError::Internal(format!(
                "unwrapping scope {scope} generation {}: {e}",
                row.key_id
            ))
        })?;
        entry.cur_id = row.key_id;
        entry.cur_key = key;
        entry.loaded = true;
        Ok(())
    }

    async fn mint_locked(
        &self,
        entry: &mut ScopeEntry,
        scope: i64,
    ) -> Result<(u32, Zeroizing<[u8; 32]>), ChatKeyError> {
        if entry.deleted {
            return Err(ChatKeyError::NoScopeKey);
        }
        let (Some(store), Some(kek)) = (self.store.as_ref(), self.kek.as_ref()) else {
            return Err(ChatKeyError::Unconfigured);
        };
        let id = store
            .alloc_scope_key_id(scope)
            .await
            .map_err(|e| ChatKeyError::Internal(format!("allocating scope key id: {e}")))?;
        let mut key = Zeroizing::new([0u8; 32]);
        getrandom::fill(key.as_mut())
            .map_err(|e| ChatKeyError::Internal(format!("generating scope key: {e}")))?;
        let (kek_id, wrapped) = kek
            .wrap(&key)
            .map_err(|e| ChatKeyError::Internal(format!("wrapping scope key: {e}")))?;
        store
            .insert_scope_key(scope, id, &wrapped, kek_id)
            .await
            .map_err(|e| ChatKeyError::Internal(format!("persisting scope key: {e}")))?;
        entry.cur_id = id;
        entry.cur_key = *key;
        entry.loaded = true;
        Ok((id, key))
    }

    fn cache_old_locked(entry: &mut ScopeEntry, id: u32, key: [u8; 32]) {
        if id == 0 {
            return;
        }
        if !entry.old.contains_key(&id) {
            entry.old_lru.push_back(id);
        }
        entry.old.insert(id, key);
        while entry.old_lru.len() > MAX_ARCHIVAL_GENERATIONS {
            if let Some(evicted) = entry.old_lru.pop_front()
                && let Some(mut k) = entry.old.remove(&evicted)
            {
                k.zeroize();
            }
        }
    }

    /// Returns the scope's current generation, minting generation 1 when the
    /// scope has none. Callers must authorize scope membership first.
    pub async fn ensure_scope(
        &self,
        scope: i64,
    ) -> Result<(u32, Zeroizing<[u8; 32]>), ChatKeyError> {
        let res = async {
            let entry_arc = self.entry(scope);
            let mut entry = entry_arc.lock().await;
            self.load_locked(&mut entry, scope).await?;
            if entry.cur_id != 0 {
                return Ok((entry.cur_id, Zeroizing::new(entry.cur_key)));
            }
            self.mint_locked(&mut entry, scope).await
        }
        .await;
        if res.is_err() {
            self.report_failure("ensure");
        }
        res
    }

    /// Returns the scope's current generation and NEVER mints.
    pub async fn current(&self, scope: i64) -> Result<(u32, Zeroizing<[u8; 32]>), ChatKeyError> {
        let entry_arc = self.entry(scope);
        let mut entry = entry_arc.lock().await;
        let loaded = self.load_locked(&mut entry, scope).await;
        self.evict_if_empty(scope, &entry_arc, &entry);
        loaded?;
        if entry.cur_id == 0 {
            return Err(ChatKeyError::NoScopeKey);
        }
        Ok((entry.cur_id, Zeroizing::new(entry.cur_key)))
    }

    /// Returns one specific generation of `scope`, reading and unwrapping it
    /// from the store on cache miss. Never mints.
    pub async fn at(
        &self,
        scope: i64,
        generation: u32,
    ) -> Result<Zeroizing<[u8; 32]>, ChatKeyError> {
        if generation == 0 {
            return Err(ChatKeyError::NoScopeKey);
        }
        let entry_arc = self.entry(scope);
        let mut entry = entry_arc.lock().await;
        let loaded = self.load_locked(&mut entry, scope).await;
        self.evict_if_empty(scope, &entry_arc, &entry);
        loaded?;
        if entry.cur_id == generation {
            return Ok(Zeroizing::new(entry.cur_key));
        }
        if let Some(&k) = entry.old.get(&generation) {
            return Ok(Zeroizing::new(k));
        }
        let (Some(store), Some(kek)) = (self.store.as_ref(), self.kek.as_ref()) else {
            return Err(ChatKeyError::Unconfigured);
        };
        let row = store
            .get_scope_key(scope, generation)
            .await
            .map_err(|e| ChatKeyError::Internal(format!("loading scope key generation: {e}")))?;
        let Some(row) = row else {
            return Err(ChatKeyError::NoScopeKey);
        };
        let key = Zeroizing::new(kek.unwrap(row.kek_id, &row.wrapped).map_err(|e| {
            ChatKeyError::Internal(format!(
                "unwrapping scope {scope} generation {generation}: {e}"
            ))
        })?);
        Self::cache_old_locked(&mut entry, generation, *key);
        Ok(key)
    }

    /// Retires the scope's current generation and installs a fresh generation.
    pub async fn rotate(&self, scope: i64) -> Result<(u32, Zeroizing<[u8; 32]>), ChatKeyError> {
        let res = async {
            let entry_arc = self.entry(scope);
            let mut entry = entry_arc.lock().await;
            self.load_locked(&mut entry, scope).await?;
            if entry.cur_id == 0 {
                return self.mint_locked(&mut entry, scope).await;
            }
            let (Some(store), Some(kek)) = (self.store.as_ref(), self.kek.as_ref()) else {
                return Err(ChatKeyError::Unconfigured);
            };
            let id = store
                .alloc_scope_key_id(scope)
                .await
                .map_err(|e| ChatKeyError::Internal(format!("allocating scope key id: {e}")))?;
            let mut key = Zeroizing::new([0u8; 32]);
            getrandom::fill(key.as_mut())
                .map_err(|e| ChatKeyError::Internal(format!("generating scope key: {e}")))?;
            let (kek_id, wrapped) = kek
                .wrap(&key)
                .map_err(|e| ChatKeyError::Internal(format!("wrapping scope key: {e}")))?;
            store
                .rotate_scope_key(scope, id, &wrapped, kek_id)
                .await
                .map_err(|e| ChatKeyError::Internal(format!("rotating scope key: {e}")))?;
            let prev_id = entry.cur_id;
            let prev_key = entry.cur_key;
            Self::cache_old_locked(&mut entry, prev_id, prev_key);
            entry.cur_id = id;
            entry.cur_key = *key;
            Ok((id, key))
        }
        .await;
        if res.is_err() {
            self.report_failure("rotate");
        }
        res
    }

    /// Seals one generation of `scope` for `member_pub_b64` (either a raw
    /// 32-byte X25519 base64 key or a signed `noxa_e2ee::KeyRecord`) using
    /// anonymous NaCl box.
    pub async fn seal_for(
        &self,
        scope: i64,
        generation: u32,
        member_pub_b64: &str,
    ) -> Result<ChannelKey, ChatKeyError> {
        let res = async {
            let pub_arr: [u8; 32] = if let Ok(rec) = noxa_e2ee::decode_key_record(member_pub_b64) {
                rec.encryption_key
                    .try_into()
                    .map_err(|_| ChatKeyError::InvalidPublicKey)?
            } else {
                let pub_raw = BASE64_STANDARD
                    .decode(member_pub_b64)
                    .map_err(|_| ChatKeyError::InvalidPublicKey)?;
                pub_raw
                    .try_into()
                    .map_err(|_| ChatKeyError::InvalidPublicKey)?
            };
            let key = self.at(scope, generation).await?;
            let sealed = box_seal_anonymous(key.as_slice(), &pub_arr)?;
            Ok(ChannelKey {
                channel_id: scope,
                key_id: generation,
                sealed_key: BASE64_STANDARD.encode(sealed),
            })
        }
        .await;
        if res.is_err() {
            self.report_failure("seal_key");
        }
        res
    }

    /// Decrypts a scope-encrypted body under explicit generation `generation`.
    pub async fn open(
        &self,
        scope: i64,
        generation: u32,
        blob_b64: &str,
    ) -> Result<String, ChatKeyError> {
        let res = async {
            let key = self.at(scope, generation).await?;
            open_scope_body(&key, blob_b64)
        }
        .await;
        if res.is_err() {
            self.report_failure("decrypt");
        }
        res
    }

    /// Encrypts `plain` under `scope`'s current generation (never mints).
    pub async fn seal(&self, scope: i64, plain: &str) -> Result<(u32, String), ChatKeyError> {
        let res = async {
            let (id, key) = self.current(scope).await?;
            let ct = seal_scope_body(&key, plain)?;
            Ok((id, ct))
        }
        .await;
        if res.is_err() {
            self.report_failure("encrypt");
        }
        res
    }

    /// Invalidates cached key material for a deleted channel (`scope > 0`).
    /// Never-loaded scopes are not allocated; global scope (`0`) is untouched.
    pub async fn forget_deleted_scope(&self, scope: i64) {
        if scope <= 0 {
            return;
        }
        let maybe_entry = {
            let map = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&scope).cloned()
        };
        let Some(entry_arc) = maybe_entry else {
            return;
        };
        let mut entry = entry_arc.lock().await;
        entry.deleted = true;
        entry.cur_id = 0;
        entry.cur_key.zeroize();
        for k in entry.old.values_mut() {
            k.zeroize();
        }
        entry.old.clear();
        entry.old_lru.clear();
        entry.loaded = true;
    }

    /// Seals every requested generation in `gens` for `member_pub`, newest
    /// first up to [`MAX_KEYS_PER_RESPONSE`]. Overflow sets `truncated = true`
    /// rather than reporting generations as refused.
    pub async fn scope_key_bundle(
        &self,
        scope: i64,
        member_pub: &str,
        gens: &HashSet<u32>,
    ) -> (Vec<ChannelKey>, Vec<u32>, bool) {
        let mut ordered: Vec<u32> = gens.iter().copied().collect();
        ordered.sort_unstable_by(|a, b| b.cmp(a));
        let mut keys = Vec::new();
        let mut refused = Vec::new();
        let mut truncated = false;
        for generation in ordered {
            if keys.len() + refused.len() >= MAX_KEYS_PER_RESPONSE {
                truncated = true;
                break;
            }
            match self.seal_for(scope, generation, member_pub).await {
                Ok(ck) => keys.push(ck),
                Err(_) => refused.push(generation),
            }
        }
        keys.sort_unstable_by_key(|k| k.key_id);
        refused.sort_unstable();
        (keys, refused, truncated)
    }
}

#[async_trait]
impl ChatKeySealer for ChatKeyManager {
    fn configured(&self) -> bool {
        Self::configured(self)
    }

    async fn seal_current_for(
        &self,
        scope: i64,
        x25519_public_key: &str,
    ) -> Result<Option<ChannelKey>, BackendError> {
        if x25519_public_key.is_empty() {
            return Ok(None);
        }
        let (generation, _) = self
            .ensure_scope(scope)
            .await
            .map_err(|e| BackendError::Internal(e.to_string()))?;
        let ck = self
            .seal_for(scope, generation, x25519_public_key)
            .await
            .map_err(|e| BackendError::Internal(e.to_string()))?;
        Ok(Some(ck))
    }

    async fn rotate_scope_key(&self, scope: i64) -> bool {
        self.rotate(scope)
            .await
            .inspect_err(
                |err| tracing::warn!(scope, error = %err, "rotating scope chat key failed"),
            )
            .is_ok()
    }
}

// --- Legacy plaintext backfill (chatmigrate.go) ---

/// Converts pre-012 plaintext chat history to ciphertext in place (or purges it
/// when `mode == "purge"`), seals legacy `"motd"` and `"announcement"` settings
/// under the global scope, validates no plaintext remains, and stamps
/// [`BACKFILL_MARKER`]. Idempotent and resumable by row ID.
pub async fn encrypt_legacy_chat_history(
    chat_store: &dyn ChatStore,
    chat_keys: &ChatKeyManager,
    mode: &str,
) -> Result<i64, String> {
    if !chat_keys.configured() {
        return Err(ChatKeyError::Unconfigured.to_string());
    }
    let mode = if mode.is_empty() { "encrypt" } else { mode };
    if mode != "encrypt" && mode != "purge" {
        return Err(format!(
            "invalid chat_legacy_history {mode:?}: must be \"encrypt\" or \"purge\""
        ));
    }
    if backfill_already_done(chat_store).await? {
        return Ok(0);
    }

    let converted = if mode == "purge" {
        chat_store
            .purge_legacy_plaintext()
            .await
            .map_err(|e| e.to_string())?
    } else {
        seal_legacy_rows(chat_store, chat_keys).await?
    };

    seal_legacy_server_settings(chat_store, chat_keys).await?;

    let remaining = chat_store
        .count_plaintext_bodies()
        .await
        .map_err(|e| format!("auditing plaintext chat bodies: {e}"))?;
    if remaining != 0 {
        return Err(format!(
            "legacy chat backfill left {remaining} plaintext bodies behind"
        ));
    }

    chat_store
        .validate_chat_no_plaintext()
        .await
        .map_err(|e| format!("validating chat plaintext constraints: {e}"))?;

    let stamp = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string());
    chat_store
        .set_server_setting(BACKFILL_MARKER, &stamp, 0)
        .await
        .map_err(|e| format!("stamping {BACKFILL_MARKER}: {e}"))?;

    if mode == "purge" {
        tracing::warn!(
            rows = converted,
            "legacy chat history purged (chat_legacy_history=purge)"
        );
    } else {
        tracing::warn!(rows = converted, "{DEAD_TUPLE_WARNING}");
    }
    Ok(converted)
}

async fn backfill_already_done(chat_store: &dyn ChatStore) -> Result<bool, String> {
    let (stamp, _) = chat_store
        .get_server_setting(BACKFILL_MARKER)
        .await
        .map_err(|e| format!("reading {BACKFILL_MARKER}: {e}"))?;
    if stamp.is_empty() {
        return Ok(false);
    }
    let remaining = chat_store
        .count_plaintext_bodies()
        .await
        .map_err(|e| format!("auditing plaintext chat bodies: {e}"))?;
    if remaining != 0 {
        return Err(format!(
            "{BACKFILL_MARKER} is set but {remaining} chat bodies are still plaintext"
        ));
    }
    Ok(true)
}

async fn seal_legacy_rows(
    chat_store: &dyn ChatStore,
    chat_keys: &ChatKeyManager,
) -> Result<i64, String> {
    let mut after_id = 0i64;
    let mut total = 0i64;
    loop {
        let rows = chat_store
            .legacy_plaintext_page(after_id, BACKFILL_PAGE_SIZE)
            .await
            .map_err(|e| format!("reading legacy chat page: {e}"))?;
        if rows.is_empty() {
            return Ok(total);
        }
        for row in rows {
            chat_keys
                .ensure_scope(row.channel_id)
                .await
                .map_err(|e| format!("minting scope {} for legacy chat: {e}", row.channel_id))?;
            let (key_id, ct) = chat_keys
                .seal(row.channel_id, &row.body)
                .await
                .map_err(|e| format!("sealing legacy chat row {}: {e}", row.id))?;
            chat_store
                .set_chat_ciphertext(row.id, &ct, key_id)
                .await
                .map_err(|e| e.to_string())?;
            total += 1;
            after_id = row.id;
        }
    }
}

async fn seal_legacy_server_settings(
    chat_store: &dyn ChatStore,
    chat_keys: &ChatKeyManager,
) -> Result<(), String> {
    chat_keys
        .ensure_scope(GLOBAL_CHAT_SCOPE)
        .await
        .map_err(|e| format!("minting the global scope for server settings: {e}"))?;
    for key in ["motd", "announcement"] {
        let (value, generation) = chat_store
            .get_server_setting(key)
            .await
            .map_err(|e| format!("reading server setting {key}: {e}"))?;
        if value.is_empty() || generation != 0 {
            continue;
        }
        let (id, ct) = chat_keys
            .seal(GLOBAL_CHAT_SCOPE, &value)
            .await
            .map_err(|e| format!("sealing server setting {key}: {e}"))?;
        chat_store
            .set_server_setting(key, &ct, id)
            .await
            .map_err(|e| format!("storing sealed server setting {key}: {e}"))?;
    }
    Ok(())
}
