//! Session resumption (`session_resume.go`) and update handover standby/commit
//! (`update_handover.go`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use noxa_authorization::{Capability, RoleEvaluator};
use noxa_gocompat_time::Time;
use noxa_netproto::{
    AuthResponse, DEPARTURE_CONNECTION_LOST, DEPARTURE_RECONNECTING, DEPARTURE_UPDATING,
    MSG_AUTH_RESPONSE, MSG_HANDOVER_COMMIT, REASON_HANDOVER_UNAVAILABLE,
};
use noxa_state::Client as StateClient;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::auth_handlers::AuthIdentity;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, EVENT_USER_LEFT, TcpServer, UserEvent,
    event_envelope, system_time_to_go,
};

/// How long a lost or updating session keeps its place awaiting resume (2 minutes).
pub const RESUME_GRACE_WINDOW: Duration = Duration::from_secs(120);

/// Hard cap on tracked live or parked resume tokens (16384).
pub const RESUME_TOKEN_MAX: usize = 16_384;

/// Maximum wait for a half-open old connection to finish cleanup during resume takeover.
pub const RESUME_TAKEOVER_WAIT: Duration = Duration::from_secs(5);

/// Default standby window for update handover (20 seconds).
pub const DEFAULT_HANDOVER_STANDBY_WINDOW: Duration = Duration::from_secs(20);

/// Default commit window for update handover (15 seconds).
pub const DEFAULT_HANDOVER_COMMIT_WINDOW: Duration = Duration::from_secs(15);

/// Event sent to ask parties to re-watch streams after a session resume.
pub const EVENT_STREAM_WATCH_RESUME: &str = "stream_watch_resume";

/// One active stream watch preserved across a resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeWatch {
    pub client_id: String,
    pub slot: String,
}

/// Departed session state carried into a resume.
#[derive(Debug, Clone)]
pub struct ResumeParked {
    pub client_id: String,
    pub unique_id: String,
    pub channel_id: i64,
    pub channel_password: String,
    pub self_muted: bool,
    pub self_deafened: bool,
    pub server_muted: bool,
    pub server_deafened: bool,
    pub voice_revision: i64,
    pub status: String,
    pub status_message: String,
    pub watching: Vec<ResumeWatch>,
    pub watchers: Vec<ResumeWatch>,
    pub silent: bool,
}

/// An entry in [`ResumeStore`].
#[derive(Clone)]
pub struct ResumeEntry {
    pub token: [u8; 32],
    pub hash: [u8; 32],
    pub client_id: String,
    pub unique_id: String,
    pub binding: String,
    pub owner: Arc<Client>,
    pub parked: Option<ResumeParked>,
    pub at: Time,
    pub claimed: bool,
    pub standby: Option<Arc<Client>>,
    pub(crate) revocation_epoch: u64,
}

/// Computes the identity+signing-key binding string for a resume token.
/// Ephemeral guests bind to `"guest:"` so resume restores their old guest ID.
#[must_use]
pub fn resume_binding(unique_id: &str, signing_key: &str) -> String {
    if signing_key.is_empty() && unique_id.starts_with("guest:") {
        return "guest:".to_string();
    }
    format!("{unique_id}|{signing_key}")
}

type ClockFn = Arc<dyn Fn() -> Time + Send + Sync>;

struct ResumeStoreInner {
    by_hash: HashMap<[u8; 32], String>,
    by_client: HashMap<String, ResumeEntry>,
    epoch: u64,
    revoked_accounts: HashMap<String, (u64, Time)>,
    revoked_devices: HashMap<(String, String), (u64, Time)>,
    revoked_bindings: HashMap<String, (u64, Time)>,
}

/// In-memory store of resume tokens and parked sessions.
pub struct ResumeStore {
    clock: Mutex<Option<ClockFn>>,
    inner: Mutex<ResumeStoreInner>,
}

impl Default for ResumeStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ResumeStore {
    #[must_use]
    pub fn new() -> Self {
        Self {
            clock: Mutex::new(None),
            inner: Mutex::new(ResumeStoreInner {
                by_hash: HashMap::new(),
                by_client: HashMap::new(),
                epoch: 0,
                revoked_accounts: HashMap::new(),
                revoked_devices: HashMap::new(),
                revoked_bindings: HashMap::new(),
            }),
        }
    }

    /// Overrides the clock for deterministic tests.
    pub fn set_clock(&self, clock: Option<ClockFn>) {
        *self.clock.lock().unwrap_or_else(|e| e.into_inner()) = clock;
    }

    #[must_use]
    pub fn now(&self) -> Time {
        let guard = self.clock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = guard.as_ref() {
            f()
        } else {
            system_time_to_go(SystemTime::now())
        }
    }

    /// Issues a fresh 32-byte random URL-safe base64 resume token for `owner`.
    pub fn issue(&self, owner: &Arc<Client>, unique_id: &str, binding: &str) -> String {
        let mut token = [0u8; 32];
        if getrandom::fill(&mut token).is_err() {
            return String::new();
        }
        self.issue_token(owner, unique_id, binding, token)
    }

    /// Reissues `presented` for `owner` (used during update handover commit).
    pub fn reissue(
        &self,
        owner: &Arc<Client>,
        unique_id: &str,
        binding: &str,
        presented: &str,
    ) -> String {
        match URL_SAFE_NO_PAD.decode(presented) {
            Ok(raw) if raw.len() == 32 => {
                let mut token = [0u8; 32];
                token.copy_from_slice(&raw);
                self.issue_token(owner, unique_id, binding, token)
            }
            _ => self.issue(owner, unique_id, binding),
        }
    }

    fn issue_token(
        &self,
        owner: &Arc<Client>,
        unique_id: &str,
        binding: &str,
        token: [u8; 32],
    ) -> String {
        let now = self.now();
        let client_id = owner.id();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::delete_by_client_locked(&mut inner, &client_id);
        if inner.by_client.len() >= RESUME_TOKEN_MAX {
            Self::prune_locked(&mut inner, now);
            if inner.by_client.len() >= RESUME_TOKEN_MAX {
                return String::new();
            }
        }
        let revocation_epoch = inner.epoch;
        let hash: [u8; 32] = Sha256::digest(token).into();
        inner.by_hash.insert(hash, client_id.clone());
        inner.by_client.insert(
            client_id.clone(),
            ResumeEntry {
                token,
                hash,
                client_id,
                unique_id: unique_id.to_string(),
                binding: binding.to_string(),
                owner: Arc::clone(owner),
                parked: None,
                at: Time::default(),
                claimed: false,
                standby: None,
                revocation_epoch,
            },
        );
        URL_SAFE_NO_PAD.encode(token)
    }

    fn match_client_id_locked(
        inner: &ResumeStoreInner,
        presented: &str,
        binding: &str,
    ) -> Option<String> {
        let raw = URL_SAFE_NO_PAD.decode(presented).ok()?;
        if raw.len() != 32 {
            return None;
        }
        let hash: [u8; 32] = Sha256::digest(&raw).into();
        let client_id = inner.by_hash.get(&hash)?;
        let entry = inner.by_client.get(client_id)?;
        if entry.claimed {
            return None;
        }
        let token_ok = entry.token.as_slice().ct_eq(&raw).unwrap_u8();
        let binding_ok = entry
            .binding
            .as_bytes()
            .ct_eq(binding.as_bytes())
            .unwrap_u8();
        if (token_ok & binding_ok) != 1 {
            return None;
        }
        Some(client_id.clone())
    }

    /// Spends a presented token if it matches `binding` within the grace window.
    pub fn claim(&self, presented: &str, binding: &str) -> Option<(String, Arc<Client>)> {
        let now = self.now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let client_id = Self::match_client_id_locked(&inner, presented, binding)?;
        let grace_nanos = RESUME_GRACE_WINDOW.as_nanos() as i64;
        if let Some(entry) = inner.by_client.get(&client_id)
            && entry.parked.is_some()
            && now.sub(entry.at) > grace_nanos
        {
            Self::delete_by_client_locked(&mut inner, &client_id);
            return None;
        }
        let entry = inner.by_client.get_mut(&client_id)?;
        let hash = entry.hash;
        entry.claimed = true;
        let owner = Arc::clone(&entry.owner);
        inner.by_hash.remove(&hash);
        Some((client_id, owner))
    }

    /// Hands over the parked entry for a claimed `client_id`.
    pub fn take_parked(&self, client_id: &str) -> Option<ResumeEntry> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ready = inner
            .by_client
            .get(client_id)
            .is_some_and(|e| e.claimed && e.parked.is_some());
        if !ready {
            return None;
        }
        let entry = inner.by_client.remove(client_id)?;
        inner.by_hash.remove(&entry.hash);
        Some(entry)
    }

    /// Releases a claim whose takeover did not complete.
    pub fn abandon(&self, client_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let is_live = match inner.by_client.get(client_id) {
            Some(e) if e.claimed => e.parked.is_none(),
            _ => return,
        };
        if is_live {
            Self::delete_by_client_locked(&mut inner, client_id);
        } else if let Some(entry) = inner.by_client.get_mut(client_id) {
            entry.claimed = false;
            let hash = entry.hash;
            inner.by_hash.insert(hash, client_id.to_owned());
        }
    }

    /// Puts a taken entry back when the resuming login was refused afterwards.
    /// Rejects reinstatement if the entry's owner, account, or device was
    /// revoked while checked out.
    pub fn reinstate(&self, mut entry: ResumeEntry) {
        let now = self.now();
        let grace_nanos = RESUME_GRACE_WINDOW.as_nanos() as i64;
        if entry.owner.session_revoked() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.by_client.contains_key(&entry.client_id) || now.sub(entry.at) > grace_nanos {
            return;
        }
        if inner
            .revoked_accounts
            .get(&entry.unique_id)
            .is_some_and(|&(ep, _)| ep > entry.revocation_epoch)
        {
            return;
        }
        if inner
            .revoked_bindings
            .get(&entry.binding)
            .is_some_and(|&(ep, _)| ep > entry.revocation_epoch)
        {
            return;
        }
        let dev_id = entry.owner.current_device_id();
        if !dev_id.is_empty()
            && inner
                .revoked_devices
                .get(&(entry.unique_id.clone(), dev_id))
                .is_some_and(|&(ep, _)| ep > entry.revocation_epoch)
        {
            return;
        }
        entry.claimed = false;
        inner.by_hash.insert(entry.hash, entry.client_id.clone());
        inner.by_client.insert(entry.client_id.clone(), entry);
    }

    /// Parks a departed session's state for the grace window.
    pub fn park(&self, owner: &Arc<Client>, parked: ResumeParked, now: Time) -> bool {
        let cid = owner.id();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = inner.by_client.get_mut(&cid) else {
            return false;
        };
        if !Arc::ptr_eq(&entry.owner, owner) {
            return false;
        }
        entry.parked = Some(parked);
        entry.at = now;
        true
    }

    /// Revokes `owner`'s resume token.
    pub fn revoke(&self, owner: &Arc<Client>) {
        let cid = owner.id();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matches = inner
            .by_client
            .get(&cid)
            .is_some_and(|e| Arc::ptr_eq(&e.owner, owner));
        if matches {
            Self::delete_by_client_locked(&mut inner, &cid);
        }
    }

    /// Revokes every token for `unique_id` and records a grace-window tombstone
    /// so entries temporarily checked out via [`Self::take_parked`] cannot be
    /// reinstated.
    pub fn revoke_account(&self, unique_id: &str) {
        if unique_id.is_empty() {
            return;
        }
        let now = self.now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.epoch = inner.epoch.saturating_add(1);
        let ep = inner.epoch;
        inner
            .revoked_accounts
            .insert(unique_id.to_owned(), (ep, now));
        Self::prune_revocations_locked(&mut inner, now);
        let ids: Vec<String> = inner
            .by_client
            .iter()
            .filter(|(_, e)| e.unique_id == unique_id)
            .map(|(k, _)| k.clone())
            .collect();
        for id in ids {
            Self::delete_by_client_locked(&mut inner, &id);
        }
    }

    /// Revokes every live or parked token of `unique_id` belonging to any
    /// device in `device_ids` or bound to any signing key in `signing_keys`,
    /// and records grace-window tombstones so checked-out entries cannot be
    /// reinstated.
    pub fn revoke_devices(
        &self,
        unique_id: &str,
        device_ids: &std::collections::HashSet<&str>,
        signing_keys: &std::collections::HashSet<&str>,
    ) {
        if unique_id.is_empty() || (device_ids.is_empty() && signing_keys.is_empty()) {
            return;
        }
        let now = self.now();
        let bindings: std::collections::HashSet<String> = signing_keys
            .iter()
            .filter(|k| !k.is_empty())
            .map(|k| resume_binding(unique_id, k))
            .collect();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.epoch = inner.epoch.saturating_add(1);
        let ep = inner.epoch;
        for &dev_id in device_ids {
            if !dev_id.is_empty() {
                inner
                    .revoked_devices
                    .insert((unique_id.to_owned(), dev_id.to_owned()), (ep, now));
            }
        }
        for binding in &bindings {
            inner.revoked_bindings.insert(binding.clone(), (ep, now));
        }
        Self::prune_revocations_locked(&mut inner, now);
        let ids: Vec<String> = inner
            .by_client
            .iter()
            .filter(|(_, e)| {
                if e.unique_id != unique_id {
                    return false;
                }
                let dev_id = e.owner.current_device_id();
                if !dev_id.is_empty() && device_ids.contains(dev_id.as_str()) {
                    return true;
                }
                bindings.contains(&e.binding)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for id in ids {
            Self::delete_by_client_locked(&mut inner, &id);
        }
    }

    fn prune_revocations_locked(inner: &mut ResumeStoreInner, now: Time) {
        let grace_nanos = RESUME_GRACE_WINDOW.as_nanos() as i64;
        inner
            .revoked_accounts
            .retain(|_, &mut (_, at)| now.sub(at) <= grace_nanos);
        inner
            .revoked_devices
            .retain(|_, &mut (_, at)| now.sub(at) <= grace_nanos);
        inner
            .revoked_bindings
            .retain(|_, &mut (_, at)| now.sub(at) <= grace_nanos);
    }

    /// Expires a parked entry matching `(client_id, at)`.
    pub fn expire(&self, client_id: &str, at: Time) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matches = inner
            .by_client
            .get(client_id)
            .is_some_and(|e| e.parked.is_some() && !e.claimed && e.at == at);
        if !matches {
            return false;
        }
        Self::delete_by_client_locked(&mut inner, client_id);
        true
    }

    /// Marks the token's live session as having a pending update handover standby.
    pub fn begin_handover(
        &self,
        presented: &str,
        binding: &str,
        standby: &Arc<Client>,
    ) -> Option<String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let client_id = Self::match_client_id_locked(&inner, presented, binding)?;
        let entry = inner.by_client.get_mut(&client_id)?;
        if entry.parked.is_some() || entry.standby.is_some() {
            return None;
        }
        entry.standby = Some(Arc::clone(standby));
        Some(client_id)
    }

    /// Clears a standby mark if still owned by `standby`.
    pub fn end_handover(&self, client_id: &str, standby: &Arc<Client>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.by_client.get_mut(client_id)
            && entry
                .standby
                .as_ref()
                .is_some_and(|s| Arc::ptr_eq(s, standby))
        {
            entry.standby = None;
        }
    }

    /// Number of tracked tokens (live or parked).
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_client
            .len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn prune_locked(inner: &mut ResumeStoreInner, now: Time) {
        let grace_nanos = RESUME_GRACE_WINDOW.as_nanos() as i64;
        let expired: Vec<String> = inner
            .by_client
            .iter()
            .filter(|(_, e)| e.parked.is_some() && !e.claimed && now.sub(e.at) > grace_nanos)
            .map(|(k, _)| k.clone())
            .collect();
        for id in expired {
            Self::delete_by_client_locked(inner, &id);
        }
    }

    fn delete_by_client_locked(inner: &mut ResumeStoreInner, client_id: &str) {
        if let Some(entry) = inner.by_client.remove(client_id)
            && inner
                .by_hash
                .get(&entry.hash)
                .is_some_and(|id| id == client_id)
        {
            inner.by_hash.remove(&entry.hash);
        }
    }
}

/// Update handover state stored on a `Client`.
#[derive(Debug, Clone)]
pub struct HandoverStandby {
    pub token: String,
    pub client_id: String,
    pub identity: AuthIdentity,
    pub deadline: Option<SystemTime>,
    pub committing: bool,
    pub slot_held: bool,
}

/// RAII guard that abandons a claimed resume entry if `claim_resume` is
/// dropped/cancelled before `take_parked` succeeds.
struct ResumeClaimGuard<'a> {
    store: &'a ResumeStore,
    client_id: Option<String>,
}

impl Drop for ResumeClaimGuard<'_> {
    fn drop(&mut self) {
        if let Some(cid) = self.client_id.take() {
            self.store.abandon(&cid);
        }
    }
}

/// RAII guard releasing handover reservations and standby markers on drop or
/// cancellation of `handle_handover_commit`.
struct HandoverCommitGuard<'a> {
    server: &'a TcpServer,
    client: &'a Arc<Client>,
    standby_client_id: Option<String>,
}

impl Drop for HandoverCommitGuard<'_> {
    fn drop(&mut self) {
        self.server.release_handover_slot(self.client);
        self.client.drop_handover();
        if let Some(cid) = self.standby_client_id.take() {
            self.server.resume.end_handover(&cid, self.client);
        }
    }
}

/// Snapshot captured before voice teardown and parked only after extension
/// disconnect cleanup finishes.
pub(crate) struct PreparedPark {
    parked: ResumeParked,
}

impl TcpServer {
    /// Spends the client's presented resume token before session publication.
    /// Closes any half-open old connection silently and awaits its cleanup.
    pub async fn claim_resume(&self, client: &Arc<Client>, unique_id: &str) -> Option<ResumeEntry> {
        let token = client.take_resume_offer();
        if token.is_empty() {
            return None;
        }
        let binding = resume_binding(unique_id, &client.session_key());
        let (client_id, owner) = self.resume.claim(&token, &binding)?;
        let mut claim_guard = ResumeClaimGuard {
            store: &self.resume,
            client_id: Some(client_id.clone()),
        };
        if Arc::ptr_eq(&owner, client) {
            return None;
        }
        owner.mark_resume_takeover();
        owner.close_connection();
        if tokio::time::timeout(RESUME_TAKEOVER_WAIT, owner.wait_gone())
            .await
            .is_err()
        {
            return None;
        }
        let entry = self.resume.take_parked(&client_id);
        if entry.is_some() {
            claim_guard.client_id = None;
        }
        entry
    }

    /// Announces departure if a silent resume takeover was later refused.
    pub fn announce_lost_takeover(&self, entry: &mut ResumeEntry) {
        let Some(parked) = entry.parked.as_mut() else {
            return;
        };
        if !parked.silent {
            return;
        }
        parked.silent = false;
        let event = UserEvent {
            client_id: entry.client_id.clone(),
            unique_id: entry.unique_id.clone(),
            nickname: entry.owner.nickname(),
            ..Default::default()
        };
        if parked.status == "invisible" {
            self.broadcast_to_admins(EVENT_USER_LEFT, &event, &entry.unique_id, None);
        } else {
            self.broadcast_user_event(EVENT_USER_LEFT, &event);
        }
    }

    /// Snapshots a departing session's state (including `video_watch_pairs`)
    /// before voice teardown so it can be parked only after extension
    /// disconnect cleanup completes.
    pub(crate) fn prepare_park_session(
        &self,
        client: &Arc<Client>,
        removed: &StateClient,
    ) -> PreparedPark {
        let channel_password = self
            .deps
            .state
            .as_ref()
            .and_then(|sm| sm.get_channel(removed.channel_id))
            .map(|ch| ch.password_hash)
            .unwrap_or_default();
        let (watching, watchers) = self
            .deps
            .voice
            .as_ref()
            .map(|v| v.video_watch_pairs(&client.id()))
            .unwrap_or_default();
        PreparedPark {
            parked: ResumeParked {
                client_id: client.id(),
                silent: client.is_resume_takeover(),
                unique_id: removed.unique_id.clone(),
                channel_id: removed.channel_id,
                channel_password,
                self_muted: removed.self_muted,
                self_deafened: removed.self_deafened,
                server_muted: removed.server_muted,
                server_deafened: removed.server_deafened,
                voice_revision: removed.voice_revision,
                status: removed.status.clone(),
                status_message: removed.status_message.clone(),
                watching: watching
                    .into_iter()
                    .map(|(client_id, slot)| ResumeWatch { client_id, slot })
                    .collect(),
                watchers: watchers
                    .into_iter()
                    .map(|(client_id, slot)| ResumeWatch { client_id, slot })
                    .collect(),
            },
        }
    }

    /// Commits a previously prepared parked snapshot into [`ResumeStore`] once
    /// disconnect cleanup (including extension teardown) has finished.
    pub(crate) fn commit_park_session(
        &self,
        client: &Arc<Client>,
        mut prepared: PreparedPark,
        reason: &str,
        revoked: bool,
        now: Time,
    ) -> &'static str {
        let keepable = client.user_id() != 0;
        let is_takeover = client.is_resume_takeover();
        let kept = if revoked {
            ""
        } else if is_takeover {
            DEPARTURE_RECONNECTING
        } else if reason == DEPARTURE_UPDATING && keepable {
            DEPARTURE_UPDATING
        } else if reason == DEPARTURE_CONNECTION_LOST && client.resumable() && keepable {
            DEPARTURE_RECONNECTING
        } else {
            ""
        };
        if kept.is_empty() {
            self.resume.revoke(client);
            return "";
        }
        prepared.parked.silent = is_takeover;
        if !self.resume.park(client, prepared.parked, now) {
            return "";
        }
        kept
    }

    /// Decides whether a departing session keeps its place and parks its state.
    pub fn park_session(
        &self,
        client: &Arc<Client>,
        removed: &StateClient,
        reason: &str,
        revoked: bool,
        now: Time,
    ) -> &'static str {
        let prepared = self.prepare_park_session(client, removed);
        self.commit_park_session(client, prepared, reason, revoked, now)
    }

    /// Restores a resumed session's audio state, presence status, and channel
    /// membership after re-checking authorization and rules.
    pub async fn restore_resumed_session(
        &self,
        client: &Client,
        parked: &ResumeParked,
        guest: bool,
        evaluator: Option<&RoleEvaluator>,
    ) {
        let Some(sm) = self.deps.state.as_ref() else {
            return;
        };
        let cid = client.id();
        sm.set_audio_state(&cid, parked.self_muted, parked.self_deafened);
        sm.raise_voice_revision(&cid, parked.voice_revision);
        if parked.server_muted || parked.server_deafened {
            let _ = sm.set_server_voice_state(
                &cid,
                Some(parked.server_muted),
                Some(parked.server_deafened),
            );
        }
        let mut status = parked.status.clone();
        if status == "invisible"
            && evaluator.is_none_or(|e| {
                !e.evaluate(client.user_id(), 0, &Capability::ADMINISTRATOR)
                    .allowed
            })
        {
            status.clear();
        }
        if !status.is_empty() || !parked.status_message.is_empty() {
            sm.set_status(&cid, &status, &parked.status_message);
        }
        let Some(e) = evaluator else {
            return;
        };
        if parked.channel_id <= 0 {
            return;
        }
        let channel_id = parked.channel_id;
        let user_id = client.user_id();
        let Some(ch) = sm.get_channel(channel_id) else {
            return;
        };
        if ch.text_only
            || !e
                .evaluate(user_id, channel_id, &Capability::CONNECT)
                .allowed
        {
            return;
        }
        if !ch.password_hash.is_empty()
            && ch.password_hash != parked.channel_password
            && !e
                .evaluate(user_id, channel_id, &Capability::BYPASS_CHANNEL_PASSWORD)
                .allowed
        {
            return;
        }
        if self.rules_owed(client, guest).await {
            return;
        }
        let _action = client.lock_role_action().await;
        let Ok(undo_seat) = self.carry_media_seat(&cid, channel_id) else {
            return;
        };
        let moved = if let Some(channels) = self.deps.channels.as_ref() {
            channels
                .move_client_within_capacity(&cid, channel_id)
                .await
                .is_ok()
        } else {
            sm.move_client_within_capacity(&cid, channel_id).is_ok()
        };
        if !moved {
            undo_seat.undo();
            return;
        }
        if let Some(voice) = self.deps.voice.as_ref() {
            voice.join_channel(&cid, channel_id);
        }
        if let Some(ext) = self.deps.extension_dispatcher.as_ref()
            && let Some(server) = self.self_arc()
        {
            ext.on_channel_joined(&server, &cid);
        }
    }

    /// Reports whether `client` still owes rules acceptance before joining channels.
    pub async fn rules_owed(&self, client: &Client, guest: bool) -> bool {
        let Some(rules) = self.deps.rules.as_ref() else {
            return false;
        };
        if guest {
            match rules.text().await {
                Ok((_, hash)) => !hash.is_empty(),
                Err(_) => true,
            }
        } else {
            match rules.pending(client.user_id()).await {
                Ok(p) => p.pending,
                Err(_) => true,
            }
        }
    }

    /// Sends `stream_watch_resume` hints to the resumed client and its former watchers.
    pub fn resume_stream_watches(&self, client: &Client, parked: &ResumeParked) {
        let Some(bc) = self.deps.broadcast.as_ref() else {
            return;
        };
        let cid = client.id();
        let send = |recipient: &str, publisher: &str, slot: &str| {
            #[derive(Serialize)]
            struct ResumeHint<'a> {
                publisher_id: &'a str,
                slot: &'a str,
            }
            if let Ok(payload) = event_envelope(
                EVENT_STREAM_WATCH_RESUME,
                &ResumeHint {
                    publisher_id: publisher,
                    slot,
                },
            ) {
                let _ = bc.broadcast_to_client(recipient, &payload);
            }
        };
        for w in &parked.watching {
            send(&cid, &w.client_id, &w.slot);
        }
        for w in &parked.watchers {
            if w.client_id != cid {
                send(&w.client_id, &cid, &w.slot);
            }
        }
    }

    /// Validates a `stream_watch_resume` event at delivery time.
    #[must_use]
    pub fn stream_watch_resume_visible(
        &self,
        recipient: &Client,
        evaluator: &RoleEvaluator,
        data: &[u8],
    ) -> bool {
        #[derive(Deserialize)]
        struct WatchEvent {
            #[serde(default)]
            publisher_id: String,
            #[serde(default)]
            slot: String,
        }
        let Ok(ev) = serde_json::from_slice::<WatchEvent>(data) else {
            return false;
        };
        if ev.publisher_id.is_empty()
            || ev.publisher_id == recipient.id()
            || !matches!(ev.slot.as_str(), "screen" | "cam")
        {
            return false;
        }
        let Some(sm) = self.deps.state.as_ref() else {
            return false;
        };
        let Some(publisher) = sm.get_client(&ev.publisher_id) else {
            return false;
        };
        if publisher.channel_id <= 0
            || !evaluator
                .evaluate(
                    recipient.user_id(),
                    publisher.channel_id,
                    &Capability::VIEW_CHANNEL,
                )
                .allowed
        {
            return false;
        }
        !sm.presence_hidden(&publisher)
            || publisher.unique_id == recipient.unique_id()
            || evaluator
                .evaluate(recipient.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                .allowed
    }

    // --- Update Handover (update_handover.go) ---

    /// Places a verified handover login into standby without publishing a session.
    pub async fn enter_handover_standby(
        &self,
        client: &Arc<Client>,
        identity: AuthIdentity,
    ) -> Result<(), DispatchError> {
        let token = client.take_resume_offer();
        let binding = resume_binding(&identity.unique_id, &client.session_key());
        let Some(client_id) = self.resume.begin_handover(&token, &binding, client) else {
            client.drop_handover();
            let _ = self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: REASON_HANDOVER_UNAVAILABLE.to_string(),
                        ..Default::default()
                    },
                )
                .await;
            return Err(DispatchError::HandoverUnavailable);
        };
        let deadline = SystemTime::now() + self.handover_standby_window();
        client.set_handover_standby(HandoverStandby {
            token,
            client_id: client_id.clone(),
            identity: identity.clone(),
            deadline: Some(deadline),
            committing: false,
            slot_held: false,
        });
        self.write_message(
            client,
            MSG_AUTH_RESPONSE,
            &AuthResponse {
                authorization_model: self.required_authorization_model().to_string(),
                ok: true,
                standby: true,
                client_id,
                unique_id: identity.unique_id,
                ..Default::default()
            },
        )
        .await
    }

    /// Completes a pending update handover standby through the regular resume path.
    pub async fn handle_handover_commit(&self, client: &Arc<Client>) -> Result<(), DispatchError> {
        let now = SystemTime::now();
        let (has_handover, standby_opt) = client.begin_handover_commit(now);
        if !has_handover {
            return self
                .send_error_for(
                    client,
                    MSG_HANDOVER_COMMIT,
                    ERR_CODE_MALFORMED,
                    "no update handover is pending",
                )
                .await;
        }
        let Some(standby) = standby_opt else {
            let _ = self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: REASON_HANDOVER_UNAVAILABLE.to_string(),
                        ..Default::default()
                    },
                )
                .await;
            return Err(DispatchError::HandoverUnavailable);
        };

        let mut commit_guard = HandoverCommitGuard {
            server: self,
            client,
            standby_client_id: Some(standby.client_id.clone()),
        };

        // Pre-check admission before closing the live old session.
        let admission = self
            .handover_admission(client, &standby.identity.unique_id)
            .await;
        match admission {
            Ok(Some(reason)) => {
                drop(commit_guard);
                let _ = self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason,
                            ..Default::default()
                        },
                    )
                    .await;
                return Err(DispatchError::HandoverUnavailable);
            }
            Err(_) => {
                drop(commit_guard);
                let _ = self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: "internal error".to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
                return Err(DispatchError::HandoverUnavailable);
            }
            Ok(None) => {}
        }

        self.resume.end_handover(&standby.client_id, client);
        commit_guard.standby_client_id = None;
        client.set_resume_offer(standby.token, true);
        client.set_handover_slot_held(true);
        self.reserve_handover_slot(&standby.client_id);

        let result = self.finish_auth(client, standby.identity).await;
        drop(commit_guard);
        result
    }

    async fn handover_admission(
        &self,
        client: &Client,
        unique_id: &str,
    ) -> Result<Option<String>, DispatchError> {
        if self.deps.auth.is_none() {
            return Err(DispatchError::HandoverUnavailable);
        }
        let ip = client.remote_ip();
        if let Some(reason) = self
            .ban_reject_reason(client, unique_id, &ip)
            .await
            .map_err(|_| DispatchError::HandoverUnavailable)?
        {
            return Ok(Some(reason));
        }
        self.session_device_rejection(client, unique_id)
            .await
            .map_err(|_| DispatchError::HandoverUnavailable)
    }
}
