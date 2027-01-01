//! End-to-end and unit integration tests for the Phase 7 Wave 7C-1 client
//! Double Ratchet orchestration layer (`rust/crates/noxa-client/src/ratchet/`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STD, STANDARD_NO_PAD};
use noxa_admission::{
    ControlBody, ControlScope, Copy as AdmissionCopy, Manifest, Receipt, Target,
    digest as admission_digest, open as admission_open,
};
use noxa_auth::{generate_identity_key_pair, load_private_key};
use noxa_client::e2ee::{
    DmEntry, DmLog, MediaKeyFailureLimiter, MediaKeyRequest, send_media_key_with,
};
use noxa_client::identity::{Identity, write_identity_at};
use noxa_client::identity_local_data::{
    DeletionFence, RATCHET_CONFLICT, RATCHET_ERASING, RATCHET_TOMBSTONE, live_ratchet_keys,
    ratchet_store_key,
};
use noxa_client::keyprotect::{KeyProtectError, KeyProtector, NoopKeyProtector};
use noxa_client::ratchet::{
    ApplyRecordResult, ControlDispatcher, DeletionOutcome, DmLogIndex, ERR_RATCHET_ERASED_LATER,
    OlmTrustExpectation, OwnedStoreLocks, RATCHET_PROTOCOL, RATCHET_RETIRE_WIN, RatchetConfig,
    RatchetConnectionContext, RatchetConsumer, RatchetControl, RatchetControlIntent, RatchetCore,
    RatchetDeletionHost, RatchetDeps, RatchetDeviceKeyProvider, RatchetError, RatchetIntent,
    RatchetLiveness, RatchetRecord, RatchetSessionHost, RatchetSessionManager, RatchetSigner,
    RatchetStore, RatchetTransportClient, apply_ratchet_record, delete_identity_with_stores,
    doorbell_drain_wait, finish_ratchet_deletion, finish_ratchet_deletion_with_eraser, log_code,
    open_durable_ratchets_with_policy, ratchet_binding_for, ratchet_body_sent_at,
    ratchet_chat_body, ratchet_check_fanout, ratchet_code, ratchet_control_disposition,
    ratchet_deterministic, ratchet_initial_one_time_key, ratchet_json, ratchet_latest_attempts,
    ratchet_receive_disposition, ratchet_resolve_order, ratchet_same_content, ratchet_semantic_key,
    ratchet_short_id, ratchet_store_dir, ratchet_valid_delivery_id, recovery_failure_text,
    resolve_ratchet_tombstones, rfail, shared_ratchet_engine, sweep_ratchet_tombstones,
    verify_olm_bundle_evidence, verify_reserved_claim,
};
use noxa_e2ee_durable::{
    self as durable, ACCOUNT, Error as DurableError, KeyClosure, Namespace, OBLIGATION,
    OTKObligation, Ref, Store, encode_key_closure, encode_reset,
};
use noxa_e2ee_ratchet::{self as ratchet_core, OP_NEW_ACCOUNT, Request, Response};
use noxa_netproto::{OlmAdmissionRequest, OlmDirectoryRequest, OlmDirectoryResult};
use noxa_olmdir::{
    Bundle, Key as DirKey, PROTOCOL as OLMDIR_PROTOCOL, RESET_VERSION, Reset, ResetPin,
    ResetReceipt, VERSION as OLMDIR_VERSION, publication_digest, verify_reset_chain,
};
use zeroize::Zeroizing;

fn make_temp_dir(tag: &str) -> PathBuf {
    let mut rnd = [0u8; 8];
    getrandom::fill(&mut rnd).expect("random");
    let dir = std::env::temp_dir().join(format!("noxa-ratchet-{tag}-{}", hex::encode(rnd)));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct TempDirGuard(PathBuf);
impl TempDirGuard {
    fn new(tag: &str) -> Self {
        Self(make_temp_dir(tag))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn gen_ed25519() -> ([u8; 32], Zeroizing<[u8; 64]>, String, Zeroizing<String>) {
    let (pub_pem, priv_pem) = generate_identity_key_pair().expect("ed25519 keygen");
    let priv_bytes = load_private_key(&priv_pem).expect("load private key");
    let mut pub_bytes = [0u8; 32];
    pub_bytes.copy_from_slice(&priv_bytes[32..64]);
    (pub_bytes, priv_bytes, pub_pem, priv_pem)
}

fn gen_curve_b64() -> String {
    let pub_x = noxa_e2ee::generate_x25519().expect("x25519").public;
    STANDARD_NO_PAD.encode(pub_x)
}

fn gen_signing_b64() -> String {
    let (pub_ed, _, _, _) = gen_ed25519();
    STANDARD_NO_PAD.encode(pub_ed)
}

struct StaticSigner {
    priv_key: Zeroizing<[u8; 64]>,
    pub_key: [u8; 32],
}

impl StaticSigner {
    fn new(priv_key: Zeroizing<[u8; 64]>) -> Self {
        let mut pub_key = [0u8; 32];
        pub_key.copy_from_slice(&priv_key[32..64]);
        Self { priv_key, pub_key }
    }
}

impl RatchetSigner for StaticSigner {
    fn sign_bundle(&self, bundle: Bundle) -> Result<Bundle, RatchetError> {
        bundle
            .sign(&self.priv_key[..])
            .map_err(|e| RatchetError::wrapped("invalid", e.to_string()))
    }

    fn sign_reset(&self, reset: Reset) -> Result<Reset, RatchetError> {
        reset
            .sign(&self.priv_key[..])
            .map_err(|e| RatchetError::wrapped("invalid", e.to_string()))
    }

    fn own_key(&self) -> Option<[u8; 32]> {
        Some(self.pub_key)
    }
}

struct PassThroughSigner;
impl RatchetSigner for PassThroughSigner {
    fn sign_bundle(&self, bundle: Bundle) -> Result<Bundle, RatchetError> {
        Ok(bundle)
    }
}

struct FakeCore;
impl RatchetCore for FakeCore {
    fn apply(&self, _req: &Request) -> Result<Response, ratchet_core::Error> {
        // Return an uncoded "ratchet: ..." error matching Go's fake core.
        let bad = Request::new("invalid_op", vec![1u8; 32]);
        ratchet_core::Engine::new().apply(&bad)
    }
}

struct FnTransport<A, D> {
    adm: A,
    dir: D,
}

impl<A, D> RatchetTransportClient for FnTransport<A, D>
where
    A: Fn(OlmAdmissionRequest) -> Result<Vec<u8>, RatchetError> + Send + Sync,
    D: Fn(OlmDirectoryRequest) -> Result<OlmDirectoryResult, RatchetError> + Send + Sync,
{
    fn admission(&self, req: OlmAdmissionRequest) -> Result<Vec<u8>, RatchetError> {
        (self.adm)(req)
    }
    fn directory(&self, req: OlmDirectoryRequest) -> Result<OlmDirectoryResult, RatchetError> {
        (self.dir)(req)
    }
}

struct MapDeviceKeys {
    keys: Mutex<HashMap<(String, String), [u8; 32]>>,
}

impl MapDeviceKeys {
    fn new() -> Self {
        Self {
            keys: Mutex::new(HashMap::new()),
        }
    }
    fn insert(&self, principal: &str, device: &str, key: [u8; 32]) {
        self.keys
            .lock()
            .unwrap()
            .insert((principal.to_owned(), device.to_owned()), key);
    }
}

impl RatchetDeviceKeyProvider for MapDeviceKeys {
    fn device_key(
        &self,
        principal: &str,
        device: &str,
        _fresh: bool,
    ) -> Result<[u8; 32], RatchetError> {
        self.keys
            .lock()
            .unwrap()
            .get(&(principal.to_owned(), device.to_owned()))
            .copied()
            .ok_or_else(|| rfail("untrusted_device"))
    }
}

// --- Full in-memory authenticated Olm server for E2E orchestration tests ---

#[derive(Clone)]
struct ServerDelivery {
    id: String,
    digest: String,
    source_bundle: Bundle,
    target_bundle: Bundle,
    manifest_json: Vec<u8>,
    copy: AdmissionCopy,
    acked: bool,
}

#[derive(Clone)]
struct ServerAttempt {
    manifest: Manifest,
    parts: BTreeMap<i64, Vec<u8>>,
    receipt: Option<Receipt>,
}

type BundleStoreMap = Mutex<HashMap<(String, String), (Bundle, Vec<String>)>>;

struct OlmTestServer {
    server: String,
    /// `(principal, device)` -> latest published Bundle + remaining OTK IDs
    bundles: BundleStoreMap,
    /// `(principal, device)` -> Ed25519 verifying key
    device_keys: Mutex<HashMap<(String, String), [u8; 32]>>,
    /// `claim_id` -> `(Bundle, key_id)`
    claims: Mutex<HashMap<String, (Bundle, String)>>,
    /// `(sender_device, epoch, attempt_id)` -> ServerAttempt
    attempts: Mutex<HashMap<(String, i64, String), ServerAttempt>>,
    /// `(target_principal, target_device)` -> deliveries
    deliveries: Mutex<HashMap<(String, String), Vec<ServerDelivery>>>,
    /// `group_id` -> list of member principals
    groups: Mutex<HashMap<String, Vec<String>>>,
    /// `(principal, device)` -> signed resets
    resets: Mutex<HashMap<(String, String), Vec<Reset>>>,
    seq: AtomicUsize,
    /// Sees every admission request before it is handled, and may refuse it.
    before: Mutex<Option<BeforeRequest>>,
}

type BeforeRequest =
    Arc<dyn Fn(&str, &OlmAdmissionRequest) -> Result<(), RatchetError> + Send + Sync>;

impl OlmTestServer {
    fn new(server: &str) -> Arc<Self> {
        Arc::new(Self {
            server: server.to_owned(),
            bundles: Mutex::new(HashMap::new()),
            device_keys: Mutex::new(HashMap::new()),
            claims: Mutex::new(HashMap::new()),
            attempts: Mutex::new(HashMap::new()),
            deliveries: Mutex::new(HashMap::new()),
            groups: Mutex::new(HashMap::new()),
            resets: Mutex::new(HashMap::new()),
            seq: AtomicUsize::new(1),
            before: Mutex::default(),
        })
    }

    fn register_device(&self, principal: &str, device: &str, pub_key: [u8; 32]) {
        self.device_keys
            .lock()
            .unwrap()
            .insert((principal.to_owned(), device.to_owned()), pub_key);
    }

    fn register_group(&self, group_id: &str, members: &[&str]) {
        self.groups.lock().unwrap().insert(
            group_id.to_owned(),
            members.iter().map(|s| (*s).to_owned()).collect(),
        );
    }

    fn reverse_deliveries(&self, principal: &str, device: &str) {
        if let Some(list) = self
            .deliveries
            .lock()
            .unwrap()
            .get_mut(&(principal.to_owned(), device.to_owned()))
        {
            list.reverse();
        }
    }

    fn unack_all(&self, principal: &str, device: &str) {
        if let Some(list) = self
            .deliveries
            .lock()
            .unwrap()
            .get_mut(&(principal.to_owned(), device.to_owned()))
        {
            for d in list {
                d.acked = false;
            }
        }
    }

    fn delivery_deadline(&self, principal: &str, device: &str, idx: usize) -> i64 {
        let deliveries = self.deliveries.lock().unwrap();
        let delivery = &deliveries[&(principal.to_owned(), device.to_owned())][idx];
        let manifest: serde_json::Value = serde_json::from_slice(&delivery.manifest_json).unwrap();
        manifest["deadline"].as_i64().unwrap()
    }

    fn tamper_delivery_envelope(&self, principal: &str, device: &str, idx: usize) {
        if let Some(list) = self
            .deliveries
            .lock()
            .unwrap()
            .get_mut(&(principal.to_owned(), device.to_owned()))
            && let Some(d) = list.get_mut(idx)
        {
            d.acked = false;
            // Mutate ciphertext payload inside envelope while keeping outer binding valid.
            if let Some(ref mut env_bytes) = d.copy.envelope
                && let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(env_bytes)
                && let Some(msg) = v.get_mut("message")
                && let Some(body) = msg.get_mut("body")
            {
                *body = serde_json::Value::String("AAAAtamperedAAAA".to_owned());
                *env_bytes = serde_json::to_vec(&v).unwrap();
            }
        }
    }

    fn client_for(self: &Arc<Self>, principal: &str, device: &str) -> Arc<OlmServerClient> {
        Arc::new(OlmServerClient {
            srv: Arc::clone(self),
            principal: principal.to_owned(),
            device: device.to_owned(),
        })
    }

    fn handle_directory(
        &self,
        caller_principal: &str,
        caller_device: &str,
        req: OlmDirectoryRequest,
    ) -> Result<OlmDirectoryResult, RatchetError> {
        match req.action.as_str() {
            "publish" => {
                let b = req.bundle.ok_or_else(|| rfail("invalid"))?;
                let mut map = self.bundles.lock().unwrap();
                let key = (caller_principal.to_owned(), caller_device.to_owned());
                if let Some((cur, _)) = map.get(&key)
                    && b.account_epoch < cur.account_epoch
                {
                    return Err(rfail("account-change-required"));
                }
                let otks = b.one_time_keys.iter().map(|k| k.id.clone()).collect();
                map.insert(key, (b, otks));
                Ok(OlmDirectoryResult {
                    request_id: req.request_id,
                    action: req.action,
                    ..Default::default()
                })
            }
            "own_state" => {
                let map = self.bundles.lock().unwrap();
                let key = (caller_principal.to_owned(), caller_device.to_owned());
                match map.get(&key) {
                    Some((b, _)) => Ok(OlmDirectoryResult {
                        request_id: req.request_id,
                        action: req.action,
                        bundle: Some(b.clone()),
                        ..Default::default()
                    }),
                    None => Err(rfail("absent")),
                }
            }
            "claim" => {
                let mut claims = self.claims.lock().unwrap();
                if let Some((b, key_id)) = claims.get(&req.request_id) {
                    return Ok(OlmDirectoryResult {
                        request_id: req.request_id,
                        action: req.action,
                        claim_until: req.claim_until,
                        bundle: Some(b.clone()),
                        key_id: key_id.clone(),
                        ..Default::default()
                    });
                }
                let mut bundles = self.bundles.lock().unwrap();
                let target_key = (req.principal.clone(), req.device_id.clone());
                let Some((b, otks)) = bundles.get_mut(&target_key) else {
                    return Err(rfail("exhausted"));
                };
                let Some(key_id) = otks.pop() else {
                    return Err(rfail("exhausted"));
                };
                let bundle = b.clone();
                claims.insert(req.request_id.clone(), (bundle.clone(), key_id.clone()));
                Ok(OlmDirectoryResult {
                    request_id: req.request_id,
                    action: req.action,
                    claim_until: req.claim_until,
                    bundle: Some(bundle),
                    key_id,
                    ..Default::default()
                })
            }
            _ => Err(rfail("invalid")),
        }
    }

    fn handle_admission(
        &self,
        caller_principal: &str,
        caller_device: &str,
        req: OlmAdmissionRequest,
    ) -> Result<Vec<u8>, RatchetError> {
        match req.action.as_str() {
            "snapshot" => {
                let bundles = self.bundles.lock().unwrap();
                let principals: Vec<String> = if req.scope == "group" {
                    self.groups
                        .lock()
                        .unwrap()
                        .get(&req.conversation)
                        .cloned()
                        .unwrap_or_default()
                } else if req.peer == caller_principal {
                    vec![caller_principal.to_owned()]
                } else {
                    vec![caller_principal.to_owned(), req.peer.clone()]
                };
                let rosters: Vec<serde_json::Value> = principals
                    .iter()
                    .map(|p| serde_json::json!({"principal": p, "version": 1}))
                    .collect();
                let mut targets: Vec<serde_json::Value> = Vec::new();
                for ((p, d), (b, _)) in bundles.iter() {
                    if !principals.contains(p) {
                        continue;
                    }
                    let is_local = p == caller_principal && d == caller_device;
                    if !req.target_device.is_empty() && !is_local && d != &req.target_device {
                        continue;
                    }
                    targets.push(serde_json::json!({
                        "principal": p,
                        "device": d,
                        "account_epoch": b.account_epoch,
                        "identity": b.identity,
                        "local": is_local,
                    }));
                }
                let resp = serde_json::json!({
                    "revision": if req.scope == "group" { 1 } else { 0 },
                    "epoch": if req.scope == "group" { 1 } else { 0 },
                    "rosters": rosters,
                    "targets": targets,
                });
                Ok(serde_json::to_vec(&resp).unwrap())
            }
            "status" => {
                let attempts = self.attempts.lock().unwrap();
                let key = (
                    caller_device.to_owned(),
                    req.account_epoch,
                    req.attempt_id.clone(),
                );
                let rcpt = match attempts.get(&key).and_then(|a| a.receipt.as_ref()) {
                    Some(r) => receipt_json(r),
                    None => serde_json::json!({
                        "state": "absent",
                        "attempt_id": req.attempt_id,
                        "digest": "",
                        "server": self.server,
                        "account_epoch": req.account_epoch,
                        "logical_id": "",
                    }),
                };
                Ok(serde_json::to_vec(&rcpt).unwrap())
            }
            "begin" => {
                let m = req.manifest.ok_or_else(|| rfail("invalid"))?;
                let mb = m.bytes().map_err(|_| rfail("invalid"))?;
                let key = (
                    caller_device.to_owned(),
                    m.account_epoch,
                    m.attempt_id.clone(),
                );
                let mut attempts = self.attempts.lock().unwrap();
                attempts.entry(key).or_insert(ServerAttempt {
                    manifest: m.clone(),
                    parts: BTreeMap::new(),
                    receipt: None,
                });
                let rcpt = serde_json::json!({
                    "state": "pending",
                    "attempt_id": m.attempt_id,
                    "digest": admission_digest(&mb),
                    "server": m.server,
                    "account_epoch": m.account_epoch,
                    "logical_id": m.logical_id,
                });
                Ok(serde_json::to_vec(&rcpt).unwrap())
            }
            "put_part" => {
                let key = (
                    caller_device.to_owned(),
                    req.account_epoch,
                    req.attempt_id.clone(),
                );
                let mut attempts = self.attempts.lock().unwrap();
                let att = attempts.get_mut(&key).ok_or_else(|| rfail("invalid"))?;
                att.parts.insert(req.part, req.data);
                Ok(b"{}".to_vec())
            }
            "finalize" => {
                let key = (
                    caller_device.to_owned(),
                    req.account_epoch,
                    req.attempt_id.clone(),
                );
                let mut attempts = self.attempts.lock().unwrap();
                let logical = attempts.get(&key).map(|a| a.manifest.logical_id.clone());
                let again = attempts.iter().any(|(k, a)| {
                    k.0 == key.0
                        && Some(&a.manifest.logical_id) == logical.as_ref()
                        && a.receipt.as_ref().is_some_and(|r| r.state == "accepted")
                });
                let att = attempts.get_mut(&key).ok_or_else(|| rfail("invalid"))?;
                let parts: Vec<Vec<u8>> = (0..att.manifest.parts.len() as i64)
                    .map(|i| att.parts.get(&i).cloned().unwrap_or_default())
                    .collect();
                let copies = admission_open(&att.manifest, &parts).map_err(|_| rfail("invalid"))?;
                let mb = att.manifest.bytes().map_err(|_| rfail("invalid"))?;
                let msg_id = format!("msg-{}", self.seq.fetch_add(1, Ordering::SeqCst));
                if again {
                    let rcpt = Receipt {
                        state: "rejected".to_owned(),
                        attempt_id: att.manifest.attempt_id.clone(),
                        digest: admission_digest(&mb),
                        server: att.manifest.server.clone(),
                        account_epoch: att.manifest.account_epoch,
                        logical_id: att.manifest.logical_id.clone(),
                        message_id: String::new(),
                        reason: "logical-accepted".to_owned(),
                    };
                    att.receipt = Some(rcpt.clone());
                    return Ok(serde_json::to_vec(&receipt_json(&rcpt)).unwrap());
                }
                let rcpt = Receipt {
                    state: "accepted".to_owned(),
                    attempt_id: att.manifest.attempt_id.clone(),
                    digest: admission_digest(&mb),
                    server: att.manifest.server.clone(),
                    account_epoch: att.manifest.account_epoch,
                    logical_id: att.manifest.logical_id.clone(),
                    message_id: msg_id,
                    reason: String::new(),
                };
                att.receipt = Some(rcpt.clone());

                let bundles = self.bundles.lock().unwrap();
                let src_bundle = bundles
                    .get(&(caller_principal.to_owned(), caller_device.to_owned()))
                    .map(|(b, _)| b.clone())
                    .ok_or_else(|| rfail("invalid"))?;
                let mut delivs = self.deliveries.lock().unwrap();
                for cp in copies {
                    let tgt_bundle = bundles
                        .get(&(cp.principal.clone(), cp.device.clone()))
                        .map(|(b, _)| b.clone())
                        .ok_or_else(|| rfail("invalid"))?;
                    let did = format!("deliv-{}", self.seq.fetch_add(1, Ordering::SeqCst));
                    let digest = admission_digest(cp.envelope.as_deref().unwrap_or_default());
                    delivs
                        .entry((cp.principal.clone(), cp.device.clone()))
                        .or_default()
                        .push(ServerDelivery {
                            id: did,
                            digest,
                            source_bundle: src_bundle.clone(),
                            target_bundle: tgt_bundle,
                            manifest_json: mb.clone(),
                            copy: cp,
                            acked: false,
                        });
                }
                Ok(serde_json::to_vec(&receipt_json(&rcpt)).unwrap())
            }
            "abort" => {
                let m = req.manifest.ok_or_else(|| rfail("invalid"))?;
                let mb = m.bytes().map_err(|_| rfail("invalid"))?;
                let rcpt = Receipt {
                    state: "aborted".to_owned(),
                    attempt_id: m.attempt_id.clone(),
                    digest: admission_digest(&mb),
                    server: m.server.clone(),
                    account_epoch: m.account_epoch,
                    logical_id: m.logical_id.clone(),
                    message_id: String::new(),
                    reason: "aborted".to_owned(),
                };
                let key = (
                    caller_device.to_owned(),
                    m.account_epoch,
                    m.attempt_id.clone(),
                );
                self.attempts.lock().unwrap().insert(
                    key,
                    ServerAttempt {
                        manifest: m,
                        parts: BTreeMap::new(),
                        receipt: Some(rcpt.clone()),
                    },
                );
                Ok(serde_json::to_vec(&receipt_json(&rcpt)).unwrap())
            }
            "retire_receipt" => Ok(b"{}".to_vec()),
            "deliveries" => {
                let delivs = self.deliveries.lock().unwrap();
                let list = delivs
                    .get(&(caller_principal.to_owned(), caller_device.to_owned()))
                    .cloned()
                    .unwrap_or_default();
                let items: Vec<serde_json::Value> = list
                    .into_iter()
                    .filter(|d| !d.acked)
                    .map(|d| {
                        let m_val: serde_json::Value =
                            serde_json::from_slice(&d.manifest_json).unwrap();
                        let env_val: serde_json::Value =
                            serde_json::from_slice(d.copy.envelope.as_deref().unwrap_or(b"null"))
                                .unwrap();
                        serde_json::json!({
                            "id": d.id,
                            "digest": d.digest,
                            "source_bundle": d.source_bundle,
                            "target_bundle": d.target_bundle,
                            "manifest": m_val,
                            "copy": {
                                "principal": d.copy.principal,
                                "device": d.copy.device,
                                "account_epoch": d.copy.account_epoch,
                                "session_id": d.copy.session_id,
                                "claim_id": d.copy.claim_id,
                                "envelope": env_val,
                            }
                        })
                    })
                    .collect();
                Ok(serde_json::to_vec(&serde_json::json!({
                    "deliveries": items,
                    "after": "",
                    "has_more": false,
                }))
                .unwrap())
            }
            "receive_ack" => {
                let mut delivs = self.deliveries.lock().unwrap();
                if let Some(list) =
                    delivs.get_mut(&(caller_principal.to_owned(), caller_device.to_owned()))
                {
                    for d in list {
                        if d.id == req.delivery_id && d.digest == req.digest {
                            d.acked = true;
                        }
                    }
                }
                Ok(b"{}".to_vec())
            }
            "reset" => {
                let r = req.reset.ok_or_else(|| rfail("invalid"))?;
                let b = req.bundle.ok_or_else(|| rfail("invalid"))?;
                let key = (caller_principal.to_owned(), caller_device.to_owned());
                let dev_key = *self
                    .device_keys
                    .lock()
                    .unwrap()
                    .get(&key)
                    .ok_or_else(|| rfail("authority-required"))?;
                let mut bundles = self.bundles.lock().unwrap();
                let (cur, _) = bundles
                    .get(&key)
                    .cloned()
                    .ok_or_else(|| rfail("authority-required"))?;
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs() as i64;
                if req.account_epoch != cur.account_epoch
                    || r.verify(
                        &dev_key,
                        &self.server,
                        caller_principal,
                        caller_device,
                        cur.account_epoch,
                        &cur.identity,
                        &cur.signing,
                    )
                    .is_err()
                    || r.generation != cur.generation + 1
                    || b.verify(&dev_key, &self.server, caller_principal, caller_device, now)
                        .is_err()
                {
                    return Err(rfail("authority-required"));
                }
                let otks = b.one_time_keys.iter().map(|k| k.id.clone()).collect();
                bundles.insert(key.clone(), (b.clone(), otks));
                self.resets
                    .lock()
                    .unwrap()
                    .entry(key)
                    .or_default()
                    .push(r.clone());
                let digest = publication_digest(&b).map_err(|_| rfail("invalid"))?;
                let rcpt = ResetReceipt {
                    server: self.server.clone(),
                    device: caller_device.to_owned(),
                    transition_id: r.transition_id.clone(),
                    account_epoch: r.new_epoch,
                    digest: admission_digest(&encode_reset(&r)),
                    publication_digest: digest,
                };
                Ok(serde_json::to_vec(&rcpt).unwrap())
            }
            "reset_chain" => {
                let resets = self.resets.lock().unwrap();
                let mut out = Vec::new();
                for ((_, dev), list) in resets.iter() {
                    if dev == &req.target_device {
                        for r in list {
                            if r.old_epoch >= req.after_epoch {
                                out.push(r.clone());
                            }
                        }
                    }
                }
                Ok(serde_json::to_vec(&out).unwrap())
            }
            _ => Err(rfail("invalid")),
        }
    }
}

fn receipt_json(r: &Receipt) -> serde_json::Value {
    serde_json::json!({
        "state": r.state,
        "attempt_id": r.attempt_id,
        "digest": r.digest,
        "server": r.server,
        "account_epoch": r.account_epoch,
        "logical_id": r.logical_id,
        "message_id": r.message_id,
        "reason": r.reason,
    })
}

struct OlmServerClient {
    srv: Arc<OlmTestServer>,
    principal: String,
    device: String,
}

impl RatchetTransportClient for OlmServerClient {
    fn admission(&self, req: OlmAdmissionRequest) -> Result<Vec<u8>, RatchetError> {
        let before = self.srv.before.lock().unwrap().clone();
        if let Some(before) = before {
            before(&self.device, &req)?;
        }
        self.srv
            .handle_admission(&self.principal, &self.device, req)
    }
    fn directory(&self, req: OlmDirectoryRequest) -> Result<OlmDirectoryResult, RatchetError> {
        self.srv
            .handle_directory(&self.principal, &self.device, req)
    }
}

impl RatchetDeviceKeyProvider for OlmTestServer {
    fn device_key(
        &self,
        principal: &str,
        device: &str,
        _fresh: bool,
    ) -> Result<[u8; 32], RatchetError> {
        self.device_keys
            .lock()
            .unwrap()
            .get(&(principal.to_owned(), device.to_owned()))
            .copied()
            .ok_or_else(|| rfail("untrusted_device"))
    }
}

fn make_e2e_consumer(
    srv: &Arc<OlmTestServer>,
    principal: &str,
    device: &str,
    tmp: &Path,
) -> (Arc<RatchetConsumer>, [u8; 32], Zeroizing<[u8; 64]>) {
    let (pub_k, priv_k, _, _) = gen_ed25519();
    srv.register_device(principal, device, pub_k);
    (
        open_e2e_consumer(srv, principal, device, tmp, &priv_k),
        pub_k,
        priv_k,
    )
}

/// Also opens the store of a consumer that is gone, like a new start.
fn open_e2e_consumer(
    srv: &Arc<OlmTestServer>,
    principal: &str,
    device: &str,
    tmp: &Path,
    priv_k: &Zeroizing<[u8; 64]>,
) -> Arc<RatchetConsumer> {
    let ns = Namespace::new(&srv.server, principal, device);
    let store_dir = tmp.join(format!("{principal}-{device}"));
    let store = Arc::new(
        Store::open(
            &store_dir,
            ns.clone(),
            durable::identity_protection(&[7u8; 32]),
            Duration::ZERO,
        )
        .expect("open store"),
    );
    Arc::new(
        RatchetConsumer::new(RatchetDeps {
            store: RatchetStore::Direct(store),
            core: shared_ratchet_engine(),
            namespace: ns,
            transport: srv.client_for(principal, device),
            device_keys: srv.clone(),
            signer: Arc::new(StaticSigner::new(priv_k.clone())),
            assert_current: Arc::new(|| Ok(())),
            trust_reset: None,
            store_full: None,
            attempt_ttl: 300,
            refresh_every: Duration::from_secs(3600),
            now: None,
            before_commit: None,
        })
        .expect("new consumer"),
    )
}

fn media_key(id: &str, to: (&str, &str), epoch: i64) -> RatchetControlIntent {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    RatchetControlIntent {
        logical_id: id.into(),
        principal: to.0.into(),
        device: to.1.into(),
        body: ControlBody {
            kind: "media-key".into(),
            scope: ControlScope {
                r#type: "channel".into(),
                id: "7".into(),
            },
            epoch,
            expires_at: now.as_secs() as i64 + 120,
            data: Some(br#"{"k":"v"}"#.to_vec()),
        },
    }
}

/// The epochs of the media keys `consumer` receives.
fn received_keys(consumer: &RatchetConsumer) -> Arc<Mutex<Vec<i64>>> {
    let keys = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&keys);
    consumer.on_control(Arc::new(move |c| sink.lock().unwrap().push(c.epoch)));
    keys
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(std::time::Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A slow server: what is given up while it waits never goes out, and keys of
/// others arrive before all that waits.
#[test]
fn outdated_controls_stay_here_and_a_fetch_waits_for_one_send_only() {
    let tmp = TempDirGuard::new("outdated");
    let srv = OlmTestServer::new(&format!("tls-sha256:{}", "d".repeat(64)));
    let (alice, _, _) = make_e2e_consumer(&srv, "alice", "a1", tmp.path());
    let (bob, _, _) = make_e2e_consumer(&srv, "bob", "b1", tmp.path());
    alice.drain().unwrap();
    bob.drain().unwrap();
    let (at_alice, at_bob) = (received_keys(&alice), received_keys(&bob));
    bob.send_control(media_key("from-bob", ("alice", "a1"), 50))
        .unwrap();

    // Alice's requests in order; the first send stops until it is let go.
    let go = Arc::new(AtomicBool::new(false));
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let (go_c, seen_c) = (Arc::clone(&go), Arc::clone(&seen));
    *srv.before.lock().unwrap() = Some(Arc::new(move |device, req| {
        if device == "a1" {
            seen_c.lock().unwrap().push(req.action.clone());
            while !go_c.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }));
    let wanted: Vec<Arc<()>> = (0..6).map(|_| Arc::new(())).collect();
    let results = std::thread::scope(|s| {
        let mut sends = Vec::new();
        for (n, token) in wanted.iter().enumerate() {
            let (alice, token) = (&alice, Arc::downgrade(token));
            sends.push(s.spawn(move || {
                let key = media_key(&format!("k{n}"), ("bob", "b1"), n as i64 + 1);
                alice.send_control_while(key, &token).map(|_| ())
            }));
            if n == 0 {
                wait_for("the first send runs", || !seen.lock().unwrap().is_empty());
            }
        }
        // The running one goes on, two of those that wait are given up.
        std::thread::sleep(Duration::from_millis(200));
        let fetch = s.spawn(|| alice.drain().map(|_| ()));
        std::thread::sleep(Duration::from_millis(200));
        let mut wanted = wanted;
        for n in [4, 2, 0] {
            wanted.remove(n);
        }
        go.store(true, Ordering::SeqCst);
        fetch.join().unwrap().unwrap();
        let results: Vec<_> = sends.into_iter().map(|t| t.join().unwrap()).collect();
        drop(wanted);
        results
    });
    *srv.before.lock().unwrap() = None;
    for (n, result) in results.iter().enumerate() {
        match n {
            2 | 4 => assert_eq!(result.as_ref().unwrap_err().code(), "outdated"),
            _ => assert!(result.is_ok(), "send {n}: {result:?}"),
        }
    }
    bob.drain().unwrap();
    wait_for("bob has them", || at_bob.lock().unwrap().len() >= 4);
    let mut got = at_bob.lock().unwrap().clone();
    got.sort_unstable();
    assert_eq!(got, [1, 2, 4, 6]);
    wait_for("alice has hers", || *at_alice.lock().unwrap() == [50]);
    let seen = seen.lock().unwrap();
    let before = seen.iter().take_while(|a| *a != "deliveries");
    let sent_first = before.filter(|a| *a == "snapshot").count();
    assert_eq!(sent_first, 1, "{seen:?}");
}

/// Fetching all the time must not keep the sends back.
#[test]
fn sends_and_fetches_take_turns() {
    let tmp = TempDirGuard::new("turns");
    let srv = OlmTestServer::new(&format!("tls-sha256:{}", "e".repeat(64)));
    let (alice, _, _) = make_e2e_consumer(&srv, "alice", "a1", tmp.path());
    let (bob, _, _) = make_e2e_consumer(&srv, "bob", "b1", tmp.path());
    alice.drain().unwrap();
    bob.drain().unwrap();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen_c = Arc::clone(&seen);
    *srv.before.lock().unwrap() = Some(Arc::new(move |device, req| {
        if device == "a1" && matches!(req.action.as_str(), "snapshot" | "deliveries") {
            seen_c.lock().unwrap().push(req.action.clone());
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }));
    let left = AtomicUsize::new(6);
    std::thread::scope(|s| {
        for n in 0..6 {
            let (alice, left) = (&alice, &left);
            s.spawn(move || {
                let key = media_key(&format!("t{n}"), ("bob", "b1"), n + 1);
                alice.send_control(key).unwrap();
                left.fetch_sub(1, Ordering::SeqCst);
            });
        }
        for _ in 0..2 {
            s.spawn(|| {
                while left.load(Ordering::SeqCst) > 0 {
                    alice.drain().unwrap();
                }
            });
        }
    });
    let seen = seen.lock().unwrap();
    let first = seen.iter().position(|a| a == "snapshot").unwrap();
    let last = seen.iter().rposition(|a| a == "snapshot").unwrap();
    for two in seen[first..=last].windows(2) {
        assert_ne!(two[0], two[1], "{seen:?}");
    }
}

/// Stopped after the new keys are stored and before the open attempts are
/// finished, both are complete after the next start, each once.
#[test]
fn a_stop_between_fetching_and_finishing_loses_nothing() {
    let tmp = TempDirGuard::new("stop");
    let srv = OlmTestServer::new(&format!("tls-sha256:{}", "f".repeat(64)));
    let (alice, _, alice_key) = make_e2e_consumer(&srv, "alice", "a1", tmp.path());
    let (bob, _, _) = make_e2e_consumer(&srv, "bob", "b1", tmp.path());
    alice.drain().unwrap();
    bob.drain().unwrap();
    let (at_alice, at_bob) = (received_keys(&alice), received_keys(&bob));

    let refuse = |action: &'static str| -> Option<BeforeRequest> {
        Some(Arc::new(move |device, req| {
            if device == "a1" && req.action == action {
                return Err(rfail("unavailable"));
            }
            Ok(())
        }))
    };
    *srv.before.lock().unwrap() = refuse("finalize");
    let open = alice.send_control(media_key("open", ("bob", "b1"), 1));
    assert_eq!(open.unwrap_err().code(), "unavailable");
    bob.send_control(media_key("new", ("alice", "a1"), 2))
        .unwrap();
    // The first request for the open attempt is as far as it comes.
    *srv.before.lock().unwrap() = refuse("status");
    let _ = alice.drain();
    wait_for("alice has the key", || *at_alice.lock().unwrap() == [2]);
    bob.drain().unwrap();
    assert!(at_bob.lock().unwrap().is_empty());
    alice.close();
    drop(alice);

    *srv.before.lock().unwrap() = None;
    let alice = open_e2e_consumer(&srv, "alice", "a1", tmp.path(), &alice_key);
    let again = received_keys(&alice);
    alice.drain().unwrap();
    bob.drain().unwrap();
    wait_for("bob has the key", || *at_bob.lock().unwrap() == [1]);
    // Repeating the finished one counts as delivered and delivers nothing.
    let intent = media_key("open", ("bob", "b1"), 1);
    let request = MediaKeyRequest {
        logical_id: intent.logical_id,
        principal: intent.principal,
        device: intent.device,
        kind: intent.body.kind,
        epoch: intent.body.epoch,
        expires_at: intent.body.expires_at,
        data: intent.body.data.unwrap(),
        ..Default::default()
    };
    let (result, sent) = send_media_key_with(
        &request,
        &MediaKeyFailureLimiter::new(),
        std::time::Instant::now(),
        |_| Ok(()),
        |mut control| {
            control.body.scope = intent.body.scope;
            alice.send_control(control)
        },
    );
    assert_eq!((result.state.as_str(), sent), ("accepted", Ok(())));
    alice.drain().unwrap();
    bob.drain().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(*at_bob.lock().unwrap(), [1]);
    assert!(again.lock().unwrap().is_empty(), "stored once");
}

// ============================================================================
// 1. Pure Rules & Receive Classification
// ============================================================================

#[test]
fn pure_rules_and_receive_classification() {
    let relabel = |err: RatchetError| -> String {
        let e = ratchet_deterministic::<i32, _>("invalid_evidence", || Err(err)).unwrap_err();
        ratchet_code(&e).to_owned()
    };
    assert_eq!(
        relabel(RatchetError::uncoded("core rejected")),
        "invalid_evidence"
    );
    assert_eq!(relabel(rfail("something_else")), "invalid_evidence");
    for code in [
        "core_unavailable",
        "fenced",
        "rate-limit",
        "unavailable",
        "conflict",
        "aborted",
        "local_conflict",
        "lost_key",
        "unauthenticated",
        "digest_mismatch",
        "invalid",
    ] {
        assert_eq!(relabel(rfail(code)), code);
    }
    assert_eq!(
        relabel(RatchetError::from_durable(DurableError::Conflict)),
        "conflict"
    );

    assert_eq!(
        ratchet_receive_disposition("core_unavailable", false),
        "retry"
    );
    assert_eq!(ratchet_receive_disposition("rate-limit", true), "retry");
    assert_eq!(ratchet_receive_disposition("", false), "retry");
    assert_eq!(ratchet_receive_disposition("lost_key", true), "skip");
    assert_eq!(ratchet_receive_disposition("unauthenticated", true), "skip");
    assert_eq!(ratchet_receive_disposition("lost_key", false), "quarantine");
    assert_eq!(
        ratchet_receive_disposition("digest_mismatch", true),
        "quarantine"
    );
    assert_eq!(ratchet_receive_disposition("invalid", true), "quarantine");

    // Semantic keys: no HTML escaping, sender-qualified.
    assert_eq!(
        ratchet_semantic_key("a<b", "m&1"),
        r#"["noxa-olm-v1","a<b","m&1"]"#
    );
    assert_ne!(
        ratchet_semantic_key("alice", "m1"),
        ratchet_semantic_key("bob", "m1")
    );

    // Fanout bounds.
    let mk_targets = |n: usize| vec![Target::default(); n];
    assert!(ratchet_check_fanout("direct", &mk_targets(20)).is_ok());
    assert!(ratchet_check_fanout("direct", &mk_targets(21)).is_err());
    assert!(ratchet_check_fanout("group", &mk_targets(160)).is_ok());
    assert!(ratchet_check_fanout("group", &mk_targets(161)).is_err());
    assert!(ratchet_check_fanout("group", &[]).is_err());

    // Numeric & epoch latest-attempt ordering.
    let logical: HashMap<&str, &str> =
        [("1:9", "a"), ("1:10", "a"), ("1:2", "b"), ("2:1", "a")].into();
    let got = ratchet_latest_attempts(&["1:9".into(), "1:10".into(), "1:2".into()], |id| {
        logical[id].to_owned()
    });
    assert_eq!(got, vec!["1:2", "1:10"]);
    let got2 = ratchet_latest_attempts(&["2:1".into(), "1:10".into()], |id| logical[id].to_owned());
    assert_eq!(got2, vec!["2:1"]);

    // Olm v1 prekey OTK parser.
    let mut raw = vec![3, 0x0a, 32];
    raw.extend_from_slice(&[7u8; 32]);
    raw.extend_from_slice(&[1, 2, 3]);
    let otk = ratchet_initial_one_time_key(&BASE64_STD.encode(&raw)).unwrap();
    assert_eq!(otk, STANDARD_NO_PAD.encode([7u8; 32]));
    for bad in [
        "".to_owned(),
        "!!!".to_owned(),
        BASE64_STD.encode([2, 0x0a, 32]),
        "A".repeat(9000),
    ] {
        assert_eq!(
            ratchet_initial_one_time_key(&bad).unwrap_err().code(),
            "invalid"
        );
    }

    // Delivery ID validation (including Unicode Cf U+200B).
    assert!(ratchet_valid_delivery_id("d-1"));
    assert!(!ratchet_valid_delivery_id(""));
    assert!(!ratchet_valid_delivery_id("bad\x00id"));
    assert!(!ratchet_valid_delivery_id(&"x".repeat(600)));
    assert!(!ratchet_valid_delivery_id("a\u{200b}b"));

    // UTF-8 safe short ID truncation.
    assert_eq!(ratchet_short_id("abcdefghijk"), "abcdefgh");
    assert_eq!(ratchet_short_id("🔐🔑🌐✨🔥🚀🎉💡⚡"), "🔐🔑🌐✨🔥🚀🎉💡");

    // SentAt & same-content check.
    assert_eq!(
        ratchet_body_sent_at(br#"{"text":"x","sentAt":12.5}"#, 1.0),
        12.5
    );
    assert_eq!(ratchet_body_sent_at(b"{}", 3.0), 3.0);
    let rec = RatchetRecord {
        scope: "direct".into(),
        peer: "bob".into(),
        purpose: "chat".into(),
        body: br#"{"text":"hi","sentAt":1.5}"#.to_vec(),
        ..Default::default()
    };
    assert!(ratchet_same_content(
        &rec,
        &RatchetIntent {
            scope: "direct".into(),
            peer: "bob".into(),
            purpose: "chat".into(),
            body: ratchet_chat_body("hi"),
            ..Default::default()
        }
    ));
    assert!(!ratchet_same_content(
        &rec,
        &RatchetIntent {
            scope: "direct".into(),
            peer: "bob".into(),
            purpose: "chat".into(),
            body: ratchet_chat_body("other"),
            ..Default::default()
        }
    ));

    // Resolve order never strands old attempts.
    let ids: Vec<String> = (1..=200).rev().map(|i| format!("1:{i}")).collect();
    let order = ratchet_resolve_order(&ids, RATCHET_RETIRE_WIN);
    assert_eq!(order.len(), 2 * RATCHET_RETIRE_WIN);
    assert_eq!(order[0], "1:1");
    assert_eq!(order[RATCHET_RETIRE_WIN - 1], "1:64");
    assert_eq!(order[RATCHET_RETIRE_WIN], "1:137");
    assert_eq!(order[order.len() - 1], "1:200");

    // Helper checks.
    assert_eq!(log_code("rate-limit"), "rate-limit");
    assert_eq!(log_code("bad space"), "unknown");
    assert_eq!(log_code(&"a".repeat(25)), "unknown");
    assert_eq!(
        doorbell_drain_wait(Duration::from_millis(100)),
        Duration::from_millis(150)
    );
    assert_eq!(
        doorbell_drain_wait(Duration::from_millis(500)),
        Duration::ZERO
    );
}

// ============================================================================
// 2. Platform Store Protection (Windows DPAPI vs non-Windows fallback)
// ============================================================================

struct MockOsProtector;
impl KeyProtector for MockOsProtector {
    fn available(&self) -> bool {
        true
    }
    fn protection_name(&self) -> &str {
        "Mock DPAPI"
    }
    fn protect(&self, plain: &[u8]) -> Result<Vec<u8>, KeyProtectError> {
        let mut out = b"mock:".to_vec();
        out.extend_from_slice(plain);
        Ok(out)
    }
    fn unprotect(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyProtectError> {
        blob.strip_prefix(b"mock:")
            .map(|b| Zeroizing::new(b.to_vec()))
            .ok_or_else(|| KeyProtectError("bad mock blob".into()))
    }
}

#[test]
fn durable_ratchet_platform_protection_policy() {
    let tmp = TempDirGuard::new("store-prot");
    let ns = Namespace::new("authenticated-server", "alice", "device");
    let secret = [7u8; 32];

    // Windows-like policy: unavailable OS protector MUST fail closed.
    let err = open_durable_ratchets_with_policy(
        tmp.path(),
        ns.clone(),
        &secret,
        Arc::new(NoopKeyProtector),
        true,
    )
    .unwrap_err();
    assert_eq!(err, DurableError::Unavailable);

    // Non-Windows fallback preserves master key across reopen.
    let h1 = open_durable_ratchets_with_policy(
        tmp.path(),
        ns.clone(),
        &secret,
        Arc::new(NoopKeyProtector),
        false,
    )
    .expect("open fallback");
    let key1 = h1.core_key().expect("core key");
    h1.close().expect("close");

    let h2 = open_durable_ratchets_with_policy(
        tmp.path(),
        ns.clone(),
        &secret,
        Arc::new(NoopKeyProtector),
        false,
    )
    .expect("reopen fallback");
    assert_eq!(key1, h2.core_key().expect("core key 2"));
    h2.close().expect("close 2");

    // OS protector works under require_os_protection=true.
    let tmp2 = TempDirGuard::new("store-os");
    let h3 = open_durable_ratchets_with_policy(
        tmp2.path(),
        ns,
        &secret,
        Arc::new(MockOsProtector),
        true,
    )
    .expect("open mock os");
    assert!(h3.core_key().is_some());
    h3.close().expect("close 3");
}

// ============================================================================
// 3. End-to-End Multi-Device Fan-Out, Out-of-Order Decrypt, Replay & Group
// ============================================================================

#[test]
fn e2e_multi_device_send_ooo_receive_replay_and_group() {
    let tmp = TempDirGuard::new("e2e");
    let server = format!("tls-sha256:{}", "e".repeat(64));
    let srv = OlmTestServer::new(&server);
    srv.register_group("grp-1", &["alice", "bob"]);

    let (alice, _, _) = make_e2e_consumer(&srv, "alice", "a1", tmp.path());
    let (bob1, _, _) = make_e2e_consumer(&srv, "bob", "b1", tmp.path());
    let (bob2, _, _) = make_e2e_consumer(&srv, "bob", "b2", tmp.path());

    // Initial drain establishes readiness and publishes prekey bundles for all 3 devices.
    assert!(alice.drain().unwrap().is_empty());
    assert!(bob1.drain().unwrap().is_empty());
    assert!(bob2.drain().unwrap().is_empty());

    let bob1_received: Arc<Mutex<Vec<(RatchetRecord, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let bob1_cb = Arc::clone(&bob1_received);
    bob1.project(Arc::new(move |rec, is_new| {
        bob1_cb.lock().unwrap().push((rec, is_new));
    }));
    let bob2_received: Arc<Mutex<Vec<(RatchetRecord, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let bob2_cb = Arc::clone(&bob2_received);
    bob2.project(Arc::new(move |rec, is_new| {
        bob2_cb.lock().unwrap().push((rec, is_new));
    }));

    // Alice sends 3 direct messages to Bob (fanning out to BOTH b1 and b2).
    for (id, text) in [("m1", "first"), ("m2", "second"), ("m3", "third")] {
        let out = alice
            .send(RatchetIntent {
                logical_id: id.into(),
                scope: "direct".into(),
                peer: "bob".into(),
                purpose: "chat".into(),
                body: ratchet_chat_body(text),
                ..Default::default()
            })
            .expect("alice send");
        assert_eq!(out.receipt.as_ref().unwrap().state, "accepted");
        assert!(!out.reused);
    }

    // Idempotent logical ID reuse returns the original committed record.
    let reused = alice
        .send(RatchetIntent {
            logical_id: "m1".into(),
            scope: "direct".into(),
            peer: "bob".into(),
            purpose: "chat".into(),
            body: ratchet_chat_body("different text"),
            ..Default::default()
        })
        .expect("reused send");
    assert!(reused.reused);
    assert!(String::from_utf8_lossy(&reused.record.body).contains("first"));

    // Bob's device 1 receives all 3 in order.
    assert!(bob1.drain().unwrap().is_empty());
    {
        let got = bob1_received.lock().unwrap();
        assert_eq!(got.len(), 3);
        assert!(got.iter().all(|(_, is_new)| *is_new));
        let texts: Vec<String> = got
            .iter()
            .map(|(r, _)| noxa_client::ratchet::ratchet_body_text(&r.body))
            .collect();
        assert_eq!(texts, vec!["first", "second", "third"]);
    }

    // Bob's device 2 receives M3, M2, M1 OUT OF ORDER (initial prekey is M1, so
    // M3 and M2 cannot open a brand-new session until M1 creates the session —
    // let's first deliver M1 so the session is established, then send M4 & M5
    // and deliver M5 before M4 to exercise Double Ratchet out-of-order decrypt!).
    assert!(bob2.drain().unwrap().is_empty());
    assert_eq!(bob2_received.lock().unwrap().len(), 3);

    // Now Bob's b2 has an established session with Alice. Alice sends M4 and M5;
    // reverse delivery order so b2 decrypts M5 BEFORE M4!
    for (id, text) in [("m4", "fourth"), ("m5", "fifth")] {
        alice
            .send(RatchetIntent {
                logical_id: id.into(),
                scope: "direct".into(),
                peer: "bob".into(),
                purpose: "chat".into(),
                body: ratchet_chat_body(text),
                ..Default::default()
            })
            .expect("send m4/m5");
    }
    srv.reverse_deliveries("bob", "b2");
    assert!(bob2.drain().unwrap().is_empty());
    {
        let got = bob2_received.lock().unwrap();
        let last_two: Vec<String> = got[got.len() - 2..]
            .iter()
            .map(|(r, _)| noxa_client::ratchet::ratchet_body_text(&r.body))
            .collect();
        assert_eq!(last_two, vec!["fifth", "fourth"]);
    }

    // Duplicate / lost-ACK replay on bob1: re-delivering the exact same envelope
    // succeeds with is_new=false and does not re-decrypt.
    let prev_count = bob1_received.lock().unwrap().len();
    srv.unack_all("bob", "b1");
    assert!(bob1.drain().unwrap().is_empty());
    {
        let got = bob1_received.lock().unwrap();
        // M1..M3 are replayed (is_new=false), M4..M5 are newly decrypted (is_new=true).
        assert_eq!(got.len(), prev_count + 5);
        assert!(!got[prev_count].1); // M1 replayed -> is_new=false
        assert!(got[prev_count + 3].1); // M4 new -> is_new=true
    }

    // Tampered envelope on an already-committed delivery ID -> digest_mismatch quarantine!
    srv.tamper_delivery_envelope("bob", "b1", 0);
    let q = bob1.drain().unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].code, "digest_mismatch");
    // Dated when it was sent, not when it could not be read.
    let sent_at = srv.delivery_deadline("bob", "b1", 0) - 300;
    assert_eq!(q[0].seen_at, sent_at as f64);

    // Bi-directional reply: bob1 replies to alice.
    let alice_received: Arc<Mutex<Vec<RatchetRecord>>> = Arc::new(Mutex::new(Vec::new()));
    let alice_cb = Arc::clone(&alice_received);
    alice.project(Arc::new(move |rec, is_new| {
        if is_new {
            alice_cb.lock().unwrap().push(rec);
        }
    }));
    bob1.send(RatchetIntent {
        logical_id: "b-reply-1".into(),
        scope: "direct".into(),
        peer: "alice".into(),
        purpose: "chat".into(),
        body: ratchet_chat_body("hello back"),
        ..Default::default()
    })
    .expect("bob reply");
    assert!(alice.drain().unwrap().is_empty());
    assert_eq!(
        noxa_client::ratchet::ratchet_body_text(&alice_received.lock().unwrap()[0].body),
        "hello back"
    );

    // Group fan-out send & receive.
    alice
        .send(RatchetIntent {
            logical_id: "g-msg-1".into(),
            scope: "group".into(),
            conversation: "grp-1".into(),
            purpose: "chat".into(),
            body: ratchet_chat_body("group hello"),
            ..Default::default()
        })
        .expect("group send");
    bob2.drain().unwrap();
    let bob2_hist = bob2.history().unwrap();
    assert!(
        bob2_hist
            .iter()
            .any(|r| r.scope == "group" && r.conversation == "grp-1")
    );

    // Archive redaction replaces body with {"expired":true}.
    let target_key = ratchet_semantic_key("alice", "m1");
    let mut targets = BTreeSet::new();
    targets.insert(target_key);
    let (found, blocked) = alice.redact(&targets).expect("redact");
    assert_eq!(found.len(), 1);
    assert!(blocked.is_empty());
    let alice_hist = alice.history().unwrap();
    let m1_rec = alice_hist.iter().find(|r| r.logical_id == "m1").unwrap();
    assert_eq!(m1_rec.body, br#"{"expired":true}"#);
}

// ============================================================================
// 4. Ratchet Controls (Validation, E2E Delivery, Expiration, Dispatcher)
// ============================================================================

#[test]
fn ratchet_controls_e2e_routing_and_validation() {
    let tmp = TempDirGuard::new("controls");
    let server = format!("tls-sha256:{}", "c".repeat(64));
    let srv = OlmTestServer::new(&server);
    let (alice, _, _) = make_e2e_consumer(&srv, "alice", "a1", tmp.path());
    let (bob, _, _) = make_e2e_consumer(&srv, "bob", "b1", tmp.path());

    alice.drain().unwrap();
    bob.drain().unwrap();

    let projected = Arc::new(AtomicUsize::new(0));
    let proj_c = Arc::clone(&projected);
    bob.project(Arc::new(move |_, _| {
        proj_c.fetch_add(1, Ordering::SeqCst);
    }));
    let handed: Arc<Mutex<Vec<RatchetControl>>> = Arc::new(Mutex::new(Vec::new()));
    let handed_c = Arc::clone(&handed);
    bob.on_control(Arc::new(move |ctl| {
        handed_c.lock().unwrap().push(ctl);
    }));

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let out = alice
        .send_control(RatchetControlIntent {
            logical_id: "ctl-1".into(),
            principal: "bob".into(),
            device: "b1".into(),
            body: ControlBody {
                kind: "media-key".into(),
                scope: ControlScope {
                    r#type: "channel".into(),
                    id: "7".into(),
                },
                epoch: 2,
                expires_at: now + 120,
                data: Some(br#"{"k":"v"}"#.to_vec()),
            },
        })
        .expect("send control");
    assert_eq!(out.receipt.as_ref().unwrap().state, "accepted");

    assert!(bob.drain().unwrap().is_empty());
    assert_eq!(
        projected.load(Ordering::SeqCst),
        0,
        "controls never reach chat projectors"
    );
    {
        let h = handed.lock().unwrap();
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].kind, "media-key");
        assert_eq!(h[0].scope.id, "7");
        assert_eq!(h[0].epoch, 2);
        assert_eq!(h[0].data, br#"{"k":"v"}"#);
    }
    // Controls never appear in history().
    assert!(bob.history().unwrap().is_empty());
    assert!(alice.history().unwrap().is_empty());

    // Local seal validation rejects bad control intents before any network call.
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let ns = Namespace::new(&server, "alice", "a1");
    let store = Arc::new(
        Store::open(
            tmp.path().join("val"),
            ns.clone(),
            durable::identity_protection(&[9u8; 32]),
            Duration::ZERO,
        )
        .unwrap(),
    );
    let vc = RatchetConsumer::new(RatchetDeps {
        store: RatchetStore::Direct(store),
        core: Arc::new(FakeCore),
        namespace: ns,
        transport: Arc::new(FnTransport {
            adm: move |_: OlmAdmissionRequest| {
                calls_c.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            },
            dir: |_: OlmDirectoryRequest| Err(rfail("unavailable")),
        }),
        device_keys: Arc::new(MapDeviceKeys::new()),
        signer: Arc::new(PassThroughSigner),
        assert_current: Arc::new(|| Ok(())),
        trust_reset: None,
        store_full: None,
        attempt_ttl: 300,
        refresh_every: Duration::from_secs(3600),
        now: None,
        before_commit: None,
    })
    .unwrap();
    let a = vc.authority_for_test().unwrap();
    let good = format!(
        r#"{{"kind":"media-key","scope":{{"type":"channel","id":"7"}},"epoch":1,"expires_at":{}}}"#,
        now + 60
    )
    .into_bytes();
    for bad_intent in [
        RatchetIntent {
            logical_id: "c1".into(),
            scope: "direct".into(),
            peer: "bob".into(),
            purpose: "control".into(),
            body: good.clone(),
            ..Default::default()
        },
        RatchetIntent {
            logical_id: "c1".into(),
            scope: "direct".into(),
            peer: "alice".into(),
            device: "a1".into(),
            purpose: "control".into(),
            body: good.clone(),
            ..Default::default()
        },
        RatchetIntent {
            logical_id: "c1".into(),
            scope: "group".into(),
            conversation: "g".into(),
            device: "b1".into(),
            purpose: "control".into(),
            body: good.clone(),
            ..Default::default()
        },
        RatchetIntent {
            logical_id: "c1".into(),
            scope: "direct".into(),
            peer: "bob".into(),
            device: "b1".into(),
            purpose: "control".into(),
            reference: "m".into(),
            body: good,
            ..Default::default()
        },
        RatchetIntent {
            logical_id: "c1".into(),
            scope: "direct".into(),
            peer: "bob".into(),
            device: "b1".into(),
            purpose: "control".into(),
            body: format!(
                r#"{{"kind":"media-key","scope":{{"type":"channel","id":"7"}},"epoch":1,"expires_at":{}}}"#,
                now + 20
            )
            .into_bytes(),
            ..Default::default()
        },
    ] {
        assert_eq!(vc.seal_for_test(&a, bad_intent, false).unwrap_err().code(), "invalid");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Control disposition checks.
    assert_eq!(
        ratchet_control_disposition(
            format!(
                r#"{{"kind":"media-key","scope":{{"type":"call","id":"c"}},"epoch":0,"expires_at":{}}}"#,
                now - 1
            )
            .as_bytes(),
            now
        ),
        "expired"
    );
    assert_eq!(
        ratchet_control_disposition(br#"{"kind":"media-key"}"#, now),
        "invalid"
    );

    // ControlDispatcher ordered delivery + panic isolation.
    let disp = ControlDispatcher::new();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_c = Arc::clone(&seen);
    disp.on_control(Arc::new(|_| panic!("handler panic must be isolated")));
    disp.on_control(Arc::new(move |ctl| {
        seen_c.lock().unwrap().push(ctl.logical_id);
    }));
    disp.attach();
    for id in ["k1", "k2", "k3"] {
        disp.dispatch(RatchetControl {
            logical_id: id.into(),
            ..Default::default()
        });
    }
    for _ in 0..100 {
        if seen.lock().unwrap().len() == 3 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(*seen.lock().unwrap(), vec!["k1", "k2", "k3"]);
    disp.detach();
}

// ============================================================================
// 5. Drain Page Shapes, Config Bounds, Claim Reuse & OTK Closure
// ============================================================================

#[test]
fn config_bounds_and_drain_page_shapes() {
    let tmp = TempDirGuard::new("pages");
    let server = format!("tls-sha256:{}", "e".repeat(64));
    let ns = Namespace::new(&server, "alice", "a1");
    let mk_consumer = |sub: &str, ttl: i64, page: &'static str| {
        let store = Arc::new(
            Store::open(
                tmp.path().join(sub),
                ns.clone(),
                durable::identity_protection(&[9u8; 32]),
                Duration::ZERO,
            )
            .unwrap(),
        );
        RatchetConsumer::new(RatchetDeps {
            store: RatchetStore::Direct(store),
            core: Arc::new(FakeCore),
            namespace: ns.clone(),
            transport: Arc::new(FnTransport {
                adm: move |_: OlmAdmissionRequest| Ok(page.as_bytes().to_vec()),
                dir: |_: OlmDirectoryRequest| Err(rfail("unavailable")),
            }),
            device_keys: Arc::new(MapDeviceKeys::new()),
            signer: Arc::new(PassThroughSigner),
            assert_current: Arc::new(|| Ok(())),
            trust_reset: None,
            store_full: None,
            attempt_ttl: ttl,
            refresh_every: Duration::from_secs(3600),
            now: None,
            before_commit: None,
        })
    };

    assert_eq!(
        mk_consumer("bad1", 30, "{}").err().unwrap().code(),
        "invalid_config"
    );
    assert_eq!(
        mk_consumer("bad2", 3600, "{}").err().unwrap().code(),
        "invalid_config"
    );

    for (idx, page) in [
        r#"{"after":"","has_more":false}"#,
        r#"{"deliveries":null,"has_more":false}"#,
        r#"{"deliveries":{},"has_more":false}"#,
        "null",
    ]
    .iter()
    .enumerate()
    {
        let c = mk_consumer(&format!("p{idx}"), 300, page).unwrap();
        c.mark_ready_for_test("id", 1, i64::MAX / 2);
        assert_eq!(c.drain().unwrap_err().code(), "invalid");
    }

    let malformed_page = Box::leak(
        format!(
            r#"{{"deliveries":[{{"manifest":{{}}}},{{"id":"bad\u0000id","manifest":null}},null,{{"id":"{}","copy":{{}}}}],"after":"","has_more":false}}"#,
            "x".repeat(600)
        )
        .into_boxed_str(),
    );
    let c = mk_consumer("mal", 300, malformed_page).unwrap();
    c.mark_ready_for_test("id", 1, i64::MAX / 2);
    let first = c.drain().unwrap();
    assert_eq!(first.len(), 4);
    for q in &first {
        assert_eq!(q.code, "invalid");
        assert!(q.id.starts_with("malformed:"));
    }
    c.close();
    assert_eq!(c.drain().unwrap_err().code(), "fenced");
}

#[test]
fn durable_claim_reuse_across_fresh_consumers() {
    let tmp = TempDirGuard::new("claim-reuse");
    let server = format!("tls-sha256:{}", "e".repeat(64));
    let ns = Namespace::new(&server, "alice", "a1");
    let store = Arc::new(
        Store::open(
            tmp.path(),
            ns.clone(),
            durable::identity_protection(&[9u8; 32]),
            Duration::ZERO,
        )
        .unwrap(),
    );
    let (bob_pub, _, _, _) = gen_ed25519();
    let bob_identity = gen_curve_b64();
    let claims: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let run_once = || {
        let claims_c = Arc::clone(&claims);
        let bob_id_c = bob_identity.clone();
        let keys = Arc::new(MapDeviceKeys::new());
        keys.insert("bob", "b1", bob_pub);
        let c = RatchetConsumer::new(RatchetDeps {
            store: RatchetStore::Direct(Arc::clone(&store)),
            core: Arc::new(FakeCore),
            namespace: ns.clone(),
            transport: Arc::new(FnTransport {
                adm: move |_: OlmAdmissionRequest| {
                    Ok(serde_json::to_vec(&serde_json::json!({
                        "rosters": [{"principal": "alice", "version": 1}, {"principal": "bob", "version": 1}],
                        "targets": [
                            {"principal": "alice", "device": "a1", "account_epoch": 1, "identity": "", "local": true},
                            {"principal": "bob", "device": "b1", "account_epoch": 1, "identity": bob_id_c}
                        ]
                    }))
                    .unwrap())
                },
                dir: move |r: OlmDirectoryRequest| {
                    if r.action == "claim" {
                        claims_c.lock().unwrap().push(r.request_id);
                    }
                    Err(rfail("unavailable"))
                },
            }),
            device_keys: keys,
            signer: Arc::new(PassThroughSigner),
            assert_current: Arc::new(|| Ok(())),
            trust_reset: None,
            store_full: None,
            attempt_ttl: 300,
            refresh_every: Duration::from_secs(3600),
            now: None,
            before_commit: None,
        })
        .unwrap();
        let a = c.authority_for_test().unwrap();
        let err = c
            .seal_for_test(
                &a,
                RatchetIntent {
                    logical_id: "hello".into(),
                    scope: "direct".into(),
                    peer: "bob".into(),
                    body: br#"{"text":"hi"}"#.to_vec(),
                    ..Default::default()
                },
                false,
            )
            .unwrap_err();
        assert_eq!(err.code(), "unavailable");
    };

    run_once();
    run_once();
    run_once();

    let got = claims.lock().unwrap();
    assert_eq!(got.len(), 6);
    let (s0, s1) = (&got[0], &got[2]);
    assert_ne!(s0, s1);
    assert_eq!(
        &got[..5],
        &[s0.clone(), s0.clone(), s1.clone(), s0.clone(), s1.clone()]
    );
    assert!(got[5].starts_with("claim:"));
    assert_ne!(&got[5], s0);
    assert_ne!(&got[5], s1);
}

#[test]
fn otk_closure_retires_only_server_proved_closed_keys() {
    let tmp = TempDirGuard::new("otk-close");
    let server = format!("tls-sha256:{}", "e".repeat(64));
    let ns = Namespace::new(&server, "alice", "a1");
    let store = Arc::new(
        Store::open(
            tmp.path(),
            ns.clone(),
            durable::identity_protection(&[9u8; 32]),
            Duration::ZERO,
        )
        .unwrap(),
    );
    let (pub_k, priv_k, _, _) = gen_ed25519();
    let _ = pub_k;
    let asked: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let closed_target: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let forge = Arc::new(AtomicBool::new(false));
    let clock = Arc::new(Mutex::new(SystemTime::now()));

    let asked_c = Arc::clone(&asked);
    let closed_c = Arc::clone(&closed_target);
    let forge_c = Arc::clone(&forge);
    let srv_c = server.clone();
    let clock_c = Arc::clone(&clock);
    let c = RatchetConsumer::new(RatchetDeps {
        store: RatchetStore::Direct(Arc::clone(&store)),
        core: shared_ratchet_engine(),
        namespace: ns.clone(),
        transport: Arc::new(FnTransport {
            adm: move |r: OlmAdmissionRequest| {
                assert_eq!(r.action, "close_keys");
                asked_c.lock().unwrap().push(r.keys.clone());
                let want = closed_c.lock().unwrap().clone();
                let mut out = Vec::new();
                for (i, id) in r.keys.iter().enumerate() {
                    let state = if id == &want {
                        "closed"
                    } else if i % 2 == 0 {
                        "available"
                    } else {
                        "reserved"
                    };
                    let mut kc = KeyClosure {
                        server: srv_c.clone(),
                        device: "a1".into(),
                        account_epoch: r.account_epoch,
                        key_id: id.clone(),
                        state: state.into(),
                        proof: String::new(),
                    };
                    kc.proof = if forge_c.load(Ordering::SeqCst) {
                        admission_digest(b"forged")
                    } else {
                        admission_digest(&encode_key_closure(&kc))
                    };
                    out.push(kc);
                }
                Ok(serde_json::to_vec(&out).unwrap())
            },
            dir: |r: OlmDirectoryRequest| {
                Ok(OlmDirectoryResult {
                    request_id: r.request_id,
                    action: r.action,
                    ..Default::default()
                })
            },
        }),
        device_keys: Arc::new(MapDeviceKeys::new()),
        signer: Arc::new(StaticSigner::new(priv_k)),
        assert_current: Arc::new(|| Ok(())),
        trust_reset: None,
        store_full: None,
        attempt_ttl: 300,
        refresh_every: Duration::from_secs(3600),
        now: Some(Arc::new(move || *clock_c.lock().unwrap())),
        before_commit: None,
    })
    .unwrap();

    // Commit an initial publication with 3 OTKs.
    let snap = store.read(&[]).unwrap();
    let a = store.account_authority(snap.fence).unwrap();
    let mut create = Request::new(OP_NEW_ACCOUNT, store.core_key().unwrap());
    create.count = 3;
    let created = ratchet_core::Engine::new().apply(&create).unwrap();
    let bundle_keys = created.bundle.as_ref().unwrap().one_time_keys.clone();
    let issued = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let signed = Bundle {
        version: OLMDIR_VERSION.into(),
        protocol: OLMDIR_PROTOCOL.into(),
        server: server.clone(),
        principal: "alice".into(),
        device_id: "a1".into(),
        account_epoch: a.epoch,
        generation: 1,
        issued_at: issued,
        expires_at: issued + 6 * 86400,
        identity: created.bundle.as_ref().unwrap().identity.clone(),
        signing: created.bundle.as_ref().unwrap().signing.clone(),
        one_time_keys: bundle_keys
            .iter()
            .map(|k| DirKey {
                id: k.id.clone(),
                key: k.key.clone(),
            })
            .collect(),
        signature: Vec::new(),
    };
    let pub_id = format!("pub:{}:0000000001", a.account_id);
    let mut otks = BTreeMap::new();
    for k in &bundle_keys {
        otks.insert(
            format!("{}:{}", a.account_id, k.id),
            OTKObligation {
                account_id: a.account_id.clone(),
                publication_id: pub_id.clone(),
                expires_at: signed.expires_at,
                account_epoch: a.epoch,
                key_id: k.id.clone(),
                public_key: k.key.clone(),
                ..Default::default()
            },
        );
    }
    let s = store.read(&[Ref::new(ACCOUNT, &a.account_id)]).unwrap();
    store
        .commit_publication_for_account(
            &s,
            &a.account_id,
            &pub_id,
            created.account.as_bytes(),
            &serde_json::to_vec(&signed).unwrap(),
            &otks,
        )
        .unwrap();

    // Unexpired: nothing asked.
    *closed_target.lock().unwrap() = bundle_keys[0].id.clone();
    c.close_keys_for_test(&a).unwrap();
    assert!(asked.lock().unwrap().is_empty());

    // Advance past expiry: key 0 closed & removed from real account.
    *clock.lock().unwrap() = SystemTime::now() + Duration::from_secs(7 * 86400);
    c.close_keys_for_test(&a).unwrap();
    assert_eq!(asked.lock().unwrap().len(), 1);
    assert_eq!(asked.lock().unwrap()[0].len(), 3);

    let ob_refs = store.pending_refs(OBLIGATION, "", 200).unwrap();
    let ob_snap = store.read(&ob_refs).unwrap();
    let obs: HashMap<String, OTKObligation> = ob_refs
        .iter()
        .map(|r| {
            let o: OTKObligation = serde_json::from_slice(&ob_snap.records[r].data).unwrap();
            (o.key_id.clone(), o)
        })
        .collect();
    assert!(obs[&bundle_keys[0].id].closed);
    assert!(!obs[&bundle_keys[1].id].closed);
    assert!(!obs[&bundle_keys[2].id].closed);

    // Forged proof fails atomically without closing key 1.
    *closed_target.lock().unwrap() = bundle_keys[1].id.clone();
    forge.store(true, Ordering::SeqCst);
    assert!(c.close_keys_for_test(&a).is_err());
    let ob_snap2 = store.read(&ob_refs).unwrap();
    let o1: OTKObligation = serde_json::from_slice(
        &ob_snap2.records[&Ref::new(
            OBLIGATION,
            format!("{}:{}", a.account_id, bundle_keys[1].id),
        )]
            .data,
    )
    .unwrap();
    assert!(!o1.closed);
}

// ============================================================================
// 6. Trust Promotion, Historical Receive Window & Device Revocation
// ============================================================================

#[test]
fn trust_promotion_historical_window_and_revocation() {
    let tmp = TempDirGuard::new("trust");
    let server = format!("tls-sha256:{}", "e".repeat(64));
    let (dave_pub, dave_priv, _, _) = gen_ed25519();
    let (id1, sg1) = (gen_curve_b64(), gen_signing_b64());
    let (id2, sg2) = (gen_curve_b64(), gen_signing_b64());
    let reset = Reset {
        version: RESET_VERSION.into(),
        server: server.clone(),
        principal: "dave".into(),
        device: "d1".into(),
        transition_id: "t1".into(),
        old_epoch: 1,
        old_identity: id1.clone(),
        old_signing: sg1.clone(),
        new_epoch: 2,
        new_identity: id2.clone(),
        new_signing: sg2.clone(),
        generation: 2,
        publication_digest: "cd".repeat(32),
        reason: "lost".into(),
        signature: Vec::new(),
    }
    .sign(&dave_priv[..])
    .unwrap();

    let chain: Arc<Mutex<Vec<Reset>>> = Arc::new(Mutex::new(Vec::new()));
    let clock = Arc::new(Mutex::new(SystemTime::now()));
    let ns = Namespace::new(&server, "alice", "a1");
    let store = Arc::new(
        Store::open(
            tmp.path(),
            ns.clone(),
            durable::identity_protection(&[9u8; 32]),
            Duration::ZERO,
        )
        .unwrap(),
    );
    let keys = Arc::new(MapDeviceKeys::new());
    keys.insert("dave", "d1", dave_pub);
    keys.insert("me", "phone", dave_pub);
    keys.insert("me", "tablet", dave_pub);

    let chain_c = Arc::clone(&chain);
    let clock_c = Arc::clone(&clock);
    let c = RatchetConsumer::new(RatchetDeps {
        store: RatchetStore::Direct(Arc::clone(&store)),
        core: Arc::new(FakeCore),
        namespace: ns,
        transport: Arc::new(FnTransport {
            adm: move |r: OlmAdmissionRequest| {
                assert_eq!(r.action, "reset_chain");
                Ok(serde_json::to_vec(&*chain_c.lock().unwrap()).unwrap())
            },
            dir: |_: OlmDirectoryRequest| Err(rfail("unavailable")),
        }),
        device_keys: keys,
        signer: Arc::new(PassThroughSigner),
        assert_current: Arc::new(|| Ok(())),
        trust_reset: None,
        store_full: None,
        attempt_ttl: 300,
        refresh_every: Duration::from_secs(3600),
        now: Some(Arc::new(move || *clock_c.lock().unwrap())),
        before_commit: None,
    })
    .unwrap();

    let a = c.authority_for_test().unwrap();
    c.adopt_for_test(
        "dave",
        "d1",
        &Bundle {
            account_epoch: 1,
            identity: id1.clone(),
            signing: sg1.clone(),
            ..Default::default()
        },
    )
    .unwrap();

    // Unchained epoch 2 -> account_changed.
    assert_eq!(
        c.promote_for_test(&a, "dave", "d1", 2, &id2, false)
            .unwrap_err()
            .code(),
        "account_changed"
    );

    // Valid chain promotes & keeps epoch 1 in history.
    *chain.lock().unwrap() = vec![reset];
    let (ep, id, sg, hist_len) = c
        .promote_for_test(&a, "dave", "d1", 2, &id2, false)
        .unwrap();
    assert_eq!((ep, id, sg, hist_len), (2, id2.clone(), sg2.clone(), 1));

    // Historical epoch 1 accepted for receive_only within 7 days, never for send.
    let (old_ep, _, _, _) = c.promote_for_test(&a, "dave", "d1", 1, &id1, true).unwrap();
    assert_eq!(old_ep, 1);
    assert_eq!(
        c.promote_for_test(&a, "dave", "d1", 1, &id1, false)
            .unwrap_err()
            .code(),
        "account_changed"
    );

    // Past 7-day window -> rejected even for receive_only.
    let orig_now = *clock.lock().unwrap();
    *clock.lock().unwrap() = orig_now + Duration::from_secs(8 * 86400);
    assert_eq!(
        c.promote_for_test(&a, "dave", "d1", 1, &id1, true)
            .unwrap_err()
            .code(),
        "account_changed"
    );
    *clock.lock().unwrap() = orig_now;

    // Forged transition rejected.
    let (_, forger_priv, _, _) = gen_ed25519();
    let (id3, sg3) = (gen_curve_b64(), gen_signing_b64());
    let forged = Reset {
        version: RESET_VERSION.into(),
        server,
        principal: "dave".into(),
        device: "d1".into(),
        transition_id: "t2".into(),
        old_epoch: 2,
        old_identity: id2,
        old_signing: sg2,
        new_epoch: 3,
        new_identity: id3.clone(),
        new_signing: sg3,
        generation: 2,
        publication_digest: "cd".repeat(32),
        reason: "restored".into(),
        signature: Vec::new(),
    }
    .sign(&forger_priv[..])
    .unwrap();
    *chain.lock().unwrap() = vec![forged];
    assert_eq!(
        c.promote_for_test(&a, "dave", "d1", 3, &id3, false)
            .unwrap_err()
            .code(),
        "account_changed"
    );

    // Device revocation is permanent and survives reset_trust.
    c.trust_for_test("me", "phone").unwrap();
    c.revoke_device("me", "phone").unwrap();
    c.revoke_device("me", "phone").unwrap(); // idempotent
    assert_eq!(
        c.trust_for_test("me", "phone").unwrap_err().code(),
        "revoked"
    );
    c.revoke_device("me", "tablet").unwrap(); // pre-revoke unseen device
    assert_eq!(
        c.trust_for_test("me", "tablet").unwrap_err().code(),
        "revoked"
    );
    c.reset_trust_records_for_test("me").unwrap();
    assert_eq!(
        c.trust_for_test("me", "phone").unwrap_err().code(),
        "revoked"
    );
}

// ============================================================================
// 7. Recovery Ceremony (Restored Store, Cert Rotation, Hostile own_state, Cancel)
// ============================================================================

#[test]
fn recovery_ceremony_restored_cert_rotation_hostile_and_cancel() {
    let tmp = TempDirGuard::new("recovery");
    let server = format!("tls-sha256:{}", "e".repeat(64));
    let srv = OlmTestServer::new(&server);
    let (pub_k, priv_k, _, _) = gen_ed25519();
    srv.register_device("alice", "a1", pub_k);

    // Seed server with an older epoch-3, generation-5 signed publication (lost local store).
    let mut create = Request::new(OP_NEW_ACCOUNT, vec![7u8; 32]);
    create.count = 1;
    let created = ratchet_core::Engine::new().apply(&create).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let old_bundle = Bundle {
        version: OLMDIR_VERSION.into(),
        protocol: OLMDIR_PROTOCOL.into(),
        server: server.clone(),
        principal: "alice".into(),
        device_id: "a1".into(),
        account_epoch: 3,
        generation: 5,
        issued_at: now - 30 * 86400,
        expires_at: now - 25 * 86400,
        identity: created.bundle.as_ref().unwrap().identity.clone(),
        signing: created.bundle.as_ref().unwrap().signing.clone(),
        one_time_keys: created
            .bundle
            .as_ref()
            .unwrap()
            .one_time_keys
            .iter()
            .map(|k| DirKey {
                id: k.id.clone(),
                key: k.key.clone(),
            })
            .collect(),
        signature: Vec::new(),
    }
    .sign(&priv_k[..])
    .unwrap();
    srv.bundles.lock().unwrap().insert(
        ("alice".into(), "a1".into()),
        (
            old_bundle.clone(),
            old_bundle
                .one_time_keys
                .iter()
                .map(|k| k.id.clone())
                .collect(),
        ),
    );

    let ns = Namespace::new(&server, "alice", "a1");
    let store = Arc::new(
        Store::open(
            tmp.path().join("s1"),
            ns.clone(),
            durable::identity_protection(&[9u8; 32]),
            Duration::ZERO,
        )
        .unwrap(),
    );
    let c = RatchetConsumer::new(RatchetDeps {
        store: RatchetStore::Direct(Arc::clone(&store)),
        core: shared_ratchet_engine(),
        namespace: ns.clone(),
        transport: srv.client_for("alice", "a1"),
        device_keys: srv.clone(),
        signer: Arc::new(StaticSigner::new(priv_k.clone())),
        assert_current: Arc::new(|| Ok(())),
        trust_reset: None,
        store_full: None,
        attempt_ttl: 300,
        refresh_every: Duration::from_secs(3600),
        now: None,
        before_commit: None,
    })
    .unwrap();

    // Mark sticky recovery_required and recover.
    c.set_sticky_for_test(Some(rfail("recovery_required")));
    assert_eq!(c.sticky_code(), "recovery_required");
    c.recover_account("restored").expect("recover to epoch 4");
    assert_eq!(c.sticky_code(), "");

    let a = c.authority_for_test().unwrap();
    assert_eq!(a.epoch, 4);
    assert!(!a.blocked);
    let latest = c.latest_publication_for_test(&a).unwrap().unwrap();
    assert_eq!(latest.account_epoch, 4);
    assert_eq!(latest.generation, 6);

    // Peer holding old epoch-3 pin verifies the signed chain to epoch 4.
    let resets = srv
        .resets
        .lock()
        .unwrap()
        .get(&("alice".into(), "a1".into()))
        .cloned()
        .unwrap();
    let (pin, passed) = verify_reset_chain(
        &ResetPin {
            epoch: 3,
            identity: old_bundle.identity.clone(),
            signing: old_bundle.signing.clone(),
        },
        &ResetPin {
            epoch: 4,
            identity: latest.identity.clone(),
            signing: latest.signing.clone(),
        },
        &pub_k,
        &server,
        "alice",
        "a1",
        |_| Ok::<_, ()>(resets.clone()),
    )
    .unwrap();
    assert_eq!(pin.epoch, 4);
    assert_eq!(passed.len(), 1);

    // Repeating recovery returns not_needed.
    assert_eq!(
        c.recover_account("restored").unwrap_err().code(),
        "not_needed"
    );
    assert_eq!(
        recovery_failure_text(&rfail("not_needed")),
        "secure messaging on this device does not need recovery"
    );

    // Cancel recovery when nothing is pending -> not_needed.
    assert_eq!(c.cancel_recovery().unwrap_err().code(), "not_needed");

    // Hostile forged own_state is refused with invalid_evidence.
    let (_, forger_priv, _, _) = gen_ed25519();
    let forged = Bundle {
        account_epoch: 5,
        generation: 7,
        signature: Vec::new(),
        ..old_bundle.clone()
    }
    .sign(&forger_priv[..])
    .unwrap();
    let ns2 = Namespace::new(&server, "alice", "a1");
    let store2 = Arc::new(
        Store::open(
            tmp.path().join("s2"),
            ns2.clone(),
            durable::identity_protection(&[9u8; 32]),
            Duration::ZERO,
        )
        .unwrap(),
    );
    let forged_c = forged.clone();
    let c2 = RatchetConsumer::new(RatchetDeps {
        store: RatchetStore::Direct(Arc::clone(&store2)),
        core: shared_ratchet_engine(),
        namespace: ns2,
        transport: Arc::new(FnTransport {
            adm: |_: OlmAdmissionRequest| Err(rfail("unavailable")),
            dir: move |r: OlmDirectoryRequest| {
                Ok(OlmDirectoryResult {
                    request_id: r.request_id,
                    action: r.action,
                    bundle: Some(forged_c.clone()),
                    ..Default::default()
                })
            },
        }),
        device_keys: Arc::new(MapDeviceKeys::new()),
        signer: Arc::new(StaticSigner::new(priv_k.clone())),
        assert_current: Arc::new(|| Ok(())),
        trust_reset: None,
        store_full: None,
        attempt_ttl: 300,
        refresh_every: Duration::from_secs(3600),
        now: None,
        before_commit: None,
    })
    .unwrap();
    assert_eq!(
        c2.recover_account("restored").unwrap_err().code(),
        "invalid_evidence"
    );

    // Pending recovery -> cancel_recovery returns "cancelled" on positive not-applied evidence.
    let store3 = Arc::new(
        Store::open(
            tmp.path().join("s3"),
            ns.clone(),
            durable::identity_protection(&[9u8; 32]),
            Duration::ZERO,
        )
        .unwrap(),
    );
    let srv_c = Arc::clone(&srv);
    let c3 = RatchetConsumer::new(RatchetDeps {
        store: RatchetStore::Direct(Arc::clone(&store3)),
        core: shared_ratchet_engine(),
        namespace: ns,
        transport: Arc::new(FnTransport {
            adm: |_: OlmAdmissionRequest| Err(rfail("unavailable")),
            dir: move |r: OlmDirectoryRequest| srv_c.handle_directory("alice", "a1", r),
        }),
        device_keys: srv.clone(),
        signer: Arc::new(StaticSigner::new(priv_k)),
        assert_current: Arc::new(|| Ok(())),
        trust_reset: None,
        store_full: None,
        attempt_ttl: 300,
        refresh_every: Duration::from_secs(3600),
        now: None,
        before_commit: None,
    })
    .unwrap();
    assert_eq!(
        c3.recover_account("restored").unwrap_err().code(),
        "recovery_pending"
    );
    let s3 = store3.read(&[]).unwrap();
    assert!(store3.account_authority(s3.fence).unwrap().blocked);
    assert_eq!(c3.cancel_recovery().unwrap(), "cancelled");
    let s3_after = store3.read(&[]).unwrap();
    assert!(!store3.account_authority(s3_after.fence).unwrap().blocked);
}

// ============================================================================
// 8. Tombstones, Resumable Deletion, Rollback & Symlink Safety
// ============================================================================

type DeletionStageHook = Box<dyn Fn(&str, &[(PathBuf, PathBuf)]) + Send + Sync>;

struct TestDeletionHost {
    stopped: AtomicUsize,
    restarted: AtomicUsize,
    stage_hook: Option<DeletionStageHook>,
}

impl RatchetDeletionHost for TestDeletionHost {
    fn stop_sessions_for_identity(&self, _public_key: &str) {
        self.stopped.fetch_add(1, Ordering::SeqCst);
    }
    fn restart_stopped_sessions(&self, _public_key: &str) {
        self.restarted.fetch_add(1, Ordering::SeqCst);
    }
    fn tombstone_local_data(&self) -> Result<Option<PathBuf>, String> {
        Ok(None)
    }
    fn on_stage(&self, stage: &str, moved: &[(PathBuf, PathBuf)]) {
        if let Some(ref hook) = self.stage_hook {
            hook(stage, moved);
        }
    }
}

fn write_test_file(dir: &Path, name: &str, content: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(name), content).unwrap();
}

#[test]
fn tombstone_sweep_deletion_rollback_and_reimport_safety() {
    let tmp = TempDirGuard::new("tombstones");
    let ids_dir = tmp.path().join("identities");
    let base = tmp.path().join("ratchet");
    fs::create_dir_all(&ids_dir).unwrap();
    fs::create_dir_all(&base).unwrap();

    let id1 = Identity::generate("one").unwrap();
    let id2 = Identity::generate("two").unwrap();
    let id1_path = ids_dir.join("one.json");
    let id2_path = ids_dir.join("two.json");
    write_identity_at(&id1_path, &serde_json::to_vec(&id1).unwrap()).unwrap();
    write_identity_at(&id2_path, &serde_json::to_vec(&id2).unwrap()).unwrap();

    let locks = OwnedStoreLocks::new();
    let fence = DeletionFence::new();
    let live1 = ratchet_store_dir(&base, &id1.public_key);
    let live2 = ratchet_store_dir(&base, &id2.public_key);

    // 1. Sweep restores authoritative .deleted- over fresh live dir, moving fresh dir aside to .conflict-.
    let tomb1 = base.join(format!(
        "{}{RATCHET_TOMBSTONE}x",
        ratchet_store_key(&id1.public_key)
    ));
    write_test_file(&tomb1, "old.db", "authoritative");
    write_test_file(&live1, "fresh.db", "fresh");
    sweep_ratchet_tombstones(std::slice::from_ref(&base), &ids_dir, &locks);
    assert!(!tomb1.exists());
    assert_eq!(
        fs::read_to_string(live1.join("old.db")).unwrap(),
        "authoritative"
    );
    let conflicts: Vec<_> = fs::read_dir(&base)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name().to_string_lossy().starts_with(&format!(
                "{}{RATCHET_CONFLICT}",
                ratchet_store_key(&id1.public_key)
            ))
        })
        .collect();
    assert_eq!(conflicts.len(), 1);
    assert!(conflicts[0].path().join("fresh.db").exists());

    // 2. Unknown liveness never erases uncommitted .deleted- or live dir next to .erasing-.
    let broken_id = ids_dir.join("broken.json");
    fs::write(&broken_id, "{not json").unwrap();
    let (_, complete) = live_ratchet_keys(&ids_dir);
    assert!(!complete);
    let orphan_key = "ab".repeat(16);
    let orphan_tomb = base.join(format!("{orphan_key}{RATCHET_TOMBSTONE}y"));
    let bare_erasing = base.join(format!("{}{RATCHET_ERASING}z", "cd".repeat(16)));
    write_test_file(&orphan_tomb, "a.db", "maybe-live");
    write_test_file(&bare_erasing, "a.db", "deleted");
    sweep_ratchet_tombstones(std::slice::from_ref(&base), &ids_dir, &locks);
    assert!(
        orphan_tomb.exists(),
        "unknown liveness must not erase .deleted-"
    );
    assert!(!bare_erasing.exists(), "bare .erasing- is always erased");
    fs::remove_file(&broken_id).unwrap();
    sweep_ratchet_tombstones(std::slice::from_ref(&base), &ids_dir, &locks);
    assert!(!orphan_tomb.exists(), "known-absent tombstone is erased");

    // 3. Held store blocks deletion and rolls back cleanly (fence lifted, store intact).
    write_test_file(&live2, "keep.db", "keep");
    let ns1 = Namespace::new(format!("tls-sha256:{}", "a".repeat(64)), "u1", "d1");
    let held = Store::open(
        &live1,
        ns1,
        durable::identity_protection(&[3u8; 32]),
        Duration::ZERO,
    )
    .unwrap();
    let host = TestDeletionHost {
        stopped: AtomicUsize::new(0),
        restarted: AtomicUsize::new(0),
        stage_hook: None,
    };
    let err = delete_identity_with_stores(
        &id1.public_key,
        Some(&id1_path),
        std::slice::from_ref(&base),
        None,
        &ids_dir,
        &fence,
        &locks,
        &host,
    )
    .unwrap_err();
    assert!(err.contains("in use"));
    assert!(!fence.is_deleted(&id1.public_key));
    assert_eq!(host.restarted.load(Ordering::SeqCst), 1);
    assert!(id1_path.exists());
    held.close().unwrap();

    // 4. Reopened before commit rolls back and preserves identity.
    let host_before = TestDeletionHost {
        stopped: AtomicUsize::new(0),
        restarted: AtomicUsize::new(0),
        stage_hook: Some(Box::new(|stage, moved| {
            if stage == "before-commit" {
                for (dir, tomb) in moved {
                    let _ = fs::rename(tomb, dir);
                }
            }
        })),
    };
    let err = delete_identity_with_stores(
        &id1.public_key,
        Some(&id1_path),
        std::slice::from_ref(&base),
        None,
        &ids_dir,
        &fence,
        &locks,
        &host_before,
    )
    .unwrap_err();
    assert!(err.contains("reopened"));
    assert!(id1_path.exists());
    assert!(live1.exists());

    // 5. Successful deletion removes identity, store, AND .conflict- dirs while keeping id2.
    let res = delete_identity_with_stores(
        &id1.public_key,
        Some(&id1_path),
        std::slice::from_ref(&base),
        None,
        &ids_dir,
        &fence,
        &locks,
        &host,
    )
    .unwrap();
    assert_eq!(res, DeletionOutcome::Deleted);
    assert!(!id1_path.exists());
    assert!(!live1.exists());
    assert!(live2.join("keep.db").exists());
    assert!(fence.is_deleted(&id1.public_key));

    // 6. finish_ratchet_deletion refuses import if erase fails, and cleans up on retry.
    let leftover = base.join(format!(
        "{}{RATCHET_TOMBSTONE}held",
        ratchet_store_key(&id1.public_key)
    ));
    write_test_file(&leftover, "a.db", "deleted");
    let mut failing_rm = |_: &Path| Err(std::io::Error::other("erase failed"));
    let import_err = finish_ratchet_deletion_with_eraser(
        std::slice::from_ref(&base),
        None,
        &ids_dir,
        &id1.public_key,
        &locks,
        &mut failing_rm,
    )
    .unwrap_err();
    assert!(import_err.contains("still being finished"));
    finish_ratchet_deletion(
        std::slice::from_ref(&base),
        None,
        &ids_dir,
        &id1.public_key,
        &locks,
    )
    .unwrap();
    assert!(!leftover.exists());

    // 7. Notice prefix contract with UI.
    assert!(ERR_RATCHET_ERASED_LATER.starts_with("the identity was deleted, but "));

    // 8. Symlink safety: a symlink at the store path is refused by deletion.
    #[cfg(unix)]
    {
        let sym_id = Identity::generate("sym").unwrap();
        let sym_path = ids_dir.join("sym.json");
        write_identity_at(&sym_path, &serde_json::to_vec(&sym_id).unwrap()).unwrap();
        let target_outside = tmp.path().join("outside");
        write_test_file(&target_outside, "secret.txt", "do-not-delete");
        let sym_store = ratchet_store_dir(&base, &sym_id.public_key);
        std::os::unix::fs::symlink(&target_outside, &sym_store).unwrap();
        let sym_err = delete_identity_with_stores(
            &sym_id.public_key,
            Some(&sym_path),
            std::slice::from_ref(&base),
            None,
            &ids_dir,
            &fence,
            &locks,
            &host,
        )
        .unwrap_err();
        assert!(sym_err.contains("symlink"));
        assert!(target_outside.join("secret.txt").exists());
    }

    // 9. Resolve tombstone directly on a live identity.
    let tomb2 = base.join(format!(
        "{}{RATCHET_TOMBSTONE}r",
        ratchet_store_key(&id2.public_key)
    ));
    write_test_file(&tomb2, "restored.db", "data");
    fs::remove_dir_all(&live2).unwrap();
    locks.with_identity_lock(&id2.public_key, || {
        resolve_ratchet_tombstones(
            &base,
            &ratchet_store_key(&id2.public_key),
            RatchetLiveness::Yes,
        )
        .unwrap();
    });
    assert!(live2.join("restored.db").exists());
}

// ============================================================================
// 9. Session Manager Lifecycle, Binding & DM Log Projection
// ============================================================================

struct TestSessionHost {
    srv: Arc<OlmTestServer>,
    principal: String,
    device: String,
    events: Mutex<Vec<String>>,
    projected: Mutex<Vec<RatchetRecord>>,
}

impl RatchetSessionHost for TestSessionHost {
    fn admission_request(
        &self,
        _conn_id: u64,
        req: OlmAdmissionRequest,
    ) -> Result<Vec<u8>, RatchetError> {
        self.srv
            .handle_admission(&self.principal, &self.device, req)
    }
    fn directory_request(
        &self,
        _conn_id: u64,
        req: OlmDirectoryRequest,
    ) -> Result<OlmDirectoryResult, RatchetError> {
        self.srv
            .handle_directory(&self.principal, &self.device, req)
    }
    fn device_key(
        &self,
        _conn_id: u64,
        principal: &str,
        device: &str,
        _fresh: bool,
    ) -> Result<[u8; 32], RatchetError> {
        self.srv.device_key(principal, device, false)
    }
    fn on_project(&self, _: &str, records: &[RatchetRecord], _: bool, _: bool) {
        self.projected.lock().unwrap().extend_from_slice(records);
    }
    fn on_emit_event(&self, event_json: &str) {
        self.events.lock().unwrap().push(event_json.to_owned());
    }
}

#[test]
fn session_manager_lifecycle_and_dm_projection() {
    let tmp = TempDirGuard::new("session");
    let fp = "a".repeat(64);
    let binding = ratchet_binding_for(&fp, "").unwrap();
    assert_eq!(binding, format!("tls-sha256:{fp}"));
    assert!(ratchet_binding_for("", "").is_err());

    let srv = OlmTestServer::new(&binding);
    let id_alice = Identity::generate("alice").unwrap();
    let alice_pub = noxa_auth::load_public_key(&id_alice.public_key).unwrap();
    srv.register_device("alice", "a1", alice_pub);

    let host = Arc::new(TestSessionHost {
        srv: Arc::clone(&srv),
        principal: "alice".into(),
        device: "a1".into(),
        events: Mutex::new(Vec::new()),
        projected: Mutex::new(Vec::new()),
    });
    let mgr = RatchetSessionManager::new(
        Arc::clone(&host) as Arc<dyn RatchetSessionHost>,
        Arc::new(DeletionFence::new()),
        Arc::new(OwnedStoreLocks::new()),
        true,
        Some(RatchetConfig {
            dir: tmp.path().to_path_buf(),
            binding: binding.clone(),
            poll: Duration::from_secs(60),
            protection: Some(durable::identity_protection(&[5u8; 32])),
            attempt_ttl: 300,
        }),
    );

    mgr.attach_connection(RatchetConnectionContext {
        conn_id: 1,
        epoch: 1,
        identity: Some(id_alice),
        unique_id: "alice".into(),
        device_id: "a1".into(),
        fingerprint: fp,
        keyless: false,
        supports_olm: true,
    });
    mgr.start_ratchet_recorded(1).expect("start ratchet");
    assert!(mgr.ratchet_consumer_on(Some(1)).is_ok());
    mgr.ring_ratchet();
    mgr.detach();
    assert!(mgr.ratchet_consumer_on(Some(1)).is_err());
    mgr.close();

    // Mixed legacy + Olm DM projection & status non-regression.
    let mut log = DmLog {
        peer: "bob".into(),
        messages: vec![DmEntry {
            seq: 1,
            from_unique_id: "bob".into(),
            body: "legacy m1".into(),
            sent_at: 50,
            client_msg_id: "m1".into(),
            enc_verified: true,
            enc_mode: "e2e".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let olm_m1 = RatchetRecord {
        protocol: RATCHET_PROTOCOL.into(),
        sender: "bob".into(),
        logical_id: "m1".into(),
        key: ratchet_semantic_key("bob", "m1"),
        scope: "direct".into(),
        peer: "bob".into(),
        purpose: "chat".into(),
        body: ratchet_json(&serde_json::json!({"text": "olm m1"})),
        sent_at: 100.0,
        ..Default::default()
    };
    let mut index = DmLogIndex::of(&log);
    assert_eq!(
        apply_ratchet_record(&mut log, &mut index, &olm_m1, false, "", Vec::new(), 100),
        ApplyRecordResult::Changed
    );
    assert_eq!(log.messages.len(), 2);
    // Idempotent replay.
    assert_eq!(
        apply_ratchet_record(&mut log, &mut index, &olm_m1, true, "", Vec::new(), 100),
        ApplyRecordResult::Unchanged
    );
    // Out-of-order edit returns PendingChange.
    let early_edit = RatchetRecord {
        protocol: RATCHET_PROTOCOL.into(),
        sender: "me".into(),
        logical_id: "e1".into(),
        scope: "direct".into(),
        peer: "bob".into(),
        purpose: "edit".into(),
        reference: "n1".into(),
        body: ratchet_json(&serde_json::json!({"text": "mine (edited)"})),
        sent_at: 101.0,
        is_self: true,
        status: "accepted".into(),
        ..Default::default()
    };
    let pending =
        match apply_ratchet_record(&mut log, &mut index, &early_edit, true, "", Vec::new(), 101) {
            ApplyRecordResult::PendingChange(ch) => ch,
            other => panic!("expected PendingChange, got {other:?}"),
        };
    // Target message arrives with pending edit applied immediately.
    let orig_n1 = RatchetRecord {
        protocol: RATCHET_PROTOCOL.into(),
        sender: "me".into(),
        logical_id: "n1".into(),
        key: ratchet_semantic_key("me", "n1"),
        scope: "direct".into(),
        peer: "bob".into(),
        purpose: "chat".into(),
        body: ratchet_json(&serde_json::json!({"text": "mine"})),
        sent_at: 100.0,
        is_self: true,
        status: "accepted".into(),
        ..Default::default()
    };
    assert_eq!(
        apply_ratchet_record(&mut log, &mut index, &orig_n1, true, "", vec![pending], 101),
        ApplyRecordResult::Changed
    );
    assert_eq!(log.messages[2].body, "mine (edited)");
    assert!(log.messages[2].edited);

    // Terminal status never regresses to pending.
    let stale_pending = RatchetRecord {
        status: "pending".into(),
        ..orig_n1
    };
    assert_eq!(
        apply_ratchet_record(
            &mut log,
            &mut index,
            &stale_pending,
            true,
            "",
            Vec::new(),
            102
        ),
        ApplyRecordResult::Unchanged
    );
    assert_eq!(log.messages[2].status, "accepted");

    // Olm bundle evidence & reserved claim verification edge cases.
    let (ed_pub, ed_priv, _, _) = gen_ed25519();
    let otk_val = gen_curve_b64();
    let now_s = 1_700_000_000i64;
    let signed = Bundle {
        version: OLMDIR_VERSION.into(),
        protocol: OLMDIR_PROTOCOL.into(),
        server: binding.clone(),
        principal: "bob".into(),
        device_id: "b1".into(),
        account_epoch: 1,
        generation: 1,
        issued_at: now_s - 60,
        expires_at: now_s + 3600,
        identity: gen_curve_b64(),
        signing: gen_signing_b64(),
        one_time_keys: vec![DirKey {
            id: "AAAAAAAAAAE".into(),
            key: otk_val.clone(),
        }],
        signature: Vec::new(),
    }
    .sign(&ed_priv[..])
    .unwrap();
    let x = OlmTrustExpectation {
        signing_key: ed_pub.to_vec(),
        server: binding,
        principal: "bob".into(),
        device: "b1".into(),
        account_epoch: 1,
        identity: signed.identity.clone(),
    };
    assert!(verify_olm_bundle_evidence(&signed, &x).is_ok());
    let claimed =
        verify_reserved_claim(Some(&signed), &x, "AAAAAAAAAAE", now_s + 1800, now_s).unwrap();
    assert_eq!(claimed.key, otk_val);
    assert!(verify_reserved_claim(None, &x, "AAAAAAAAAAE", now_s + 1800, now_s).is_err());
    assert!(verify_reserved_claim(Some(&signed), &x, "AAAAAAAAAAE", now_s - 1, now_s).is_err());
}

// ============================================================================
// 10. Consolidated Review Regression Tests (Neon High + Local CodeRabbit CLI)
// ============================================================================

#[test]
fn control_quarantine_bounded_without_evicting_chat_placeholders() {
    let tmp = TempDirGuard::new("qcontrol-cap");
    let server = format!("tls-sha256:{}", "d".repeat(64));
    let ns = Namespace::new(&server, "alice", "a1");
    let store = Arc::new(
        Store::open(
            tmp.path(),
            ns.clone(),
            durable::identity_protection(&[7u8; 32]),
            Duration::ZERO,
        )
        .unwrap(),
    );
    let (_, priv_key, _, _) = gen_ed25519();

    // Build 1 unreadable chat delivery + 4105 unreadable control deliveries
    // (> MAX_QUARANTINE_ENTRIES = 4096) across pages.
    let total_controls = 4105usize;
    let chat_id = "deliv-chat-0001";
    let mut all_deliveries: Vec<serde_json::Value> = Vec::with_capacity(1 + total_controls);
    all_deliveries.push(serde_json::json!({
        "id": chat_id,
        "digest": "0".repeat(64),
        "manifest": {
            "version": "1",
            "server": server,
            "sender": "bob",
            "device": "b1",
            "account_epoch": 1,
            "logical_id": "msg-chat-1",
            "scope": "direct",
            "peer": "alice",
            "purpose": "chat",
            "targets": []
        }
    }));
    for i in 0..total_controls {
        all_deliveries.push(serde_json::json!({
            "id": format!("deliv-ctl-{i:05}"),
            "digest": "0".repeat(64),
            "manifest": {
                "version": "1",
                "server": server,
                "sender": "bob",
                "device": "b1",
                "account_epoch": 1,
                "logical_id": format!("ctl-{i:05}"),
                "scope": "direct",
                "peer": "alice",
                "purpose": "control",
                "targets": []
            }
        }));
    }

    let pages = Arc::new(all_deliveries);
    let page_size = 500usize;
    let delivery_calls = Arc::new(AtomicUsize::new(0));
    let pages_t = Arc::clone(&pages);
    let calls_t = Arc::clone(&delivery_calls);

    let transport = Arc::new(FnTransport {
        adm: move |req: OlmAdmissionRequest| {
            if req.action == "deliveries" {
                calls_t.fetch_add(1, Ordering::SeqCst);
                let start: usize = if req.after.is_empty() {
                    0
                } else {
                    req.after.parse().unwrap_or(pages_t.len())
                };
                let end = (start + page_size).min(pages_t.len());
                let slice = &pages_t[start..end];
                let has_more = end < pages_t.len();
                let resp = serde_json::json!({
                    "deliveries": slice,
                    "after": end.to_string(),
                    "has_more": has_more,
                });
                return Ok(serde_json::to_vec(&resp).unwrap());
            }
            Ok(b"{}".to_vec())
        },
        dir: move |_req: OlmDirectoryRequest| Ok(OlmDirectoryResult::default()),
    });

    let consumer = RatchetConsumer::new(RatchetDeps {
        store: RatchetStore::Direct(store),
        core: shared_ratchet_engine(),
        namespace: ns,
        transport,
        device_keys: Arc::new(MapDeviceKeys::new()),
        signer: Arc::new(StaticSigner::new(priv_key)),
        assert_current: Arc::new(|| Ok(())),
        trust_reset: None,
        store_full: None,
        attempt_ttl: 300,
        refresh_every: Duration::from_secs(3600),
        now: None,
        before_commit: None,
    })
    .unwrap();

    let placeholders = consumer.drain().expect("drain succeeds");
    // Unreadable controls must NEVER evict genuine unreadable chat placeholders
    // and must NEVER appear in the placeholder list.
    assert_eq!(placeholders.len(), 1);
    assert_eq!(placeholders[0].id, chat_id);
    assert_eq!(placeholders[0].peer, "bob");

    // A second drain still preserves the chat placeholder.
    let placeholders2 = consumer.drain().expect("second drain succeeds");
    assert_eq!(placeholders2.len(), 1);
    assert_eq!(placeholders2[0].id, chat_id);
    assert!(delivery_calls.load(Ordering::SeqCst) >= 2);
}

#[test]
fn copies_that_cannot_be_read_are_not_asked_for_on_every_poll() {
    let tmp = TempDirGuard::new("skip-seen");
    let server = format!("tls-sha256:{}", "d".repeat(64));
    let ns = Namespace::new(&server, "alice", "a1");
    let store = Arc::new(
        Store::open(
            tmp.path(),
            ns.clone(),
            durable::identity_protection(&[7u8; 32]),
            Duration::ZERO,
        )
        .unwrap(),
    );
    let (_, priv_key, _, _) = gen_ed25519();
    let placed = |seconds: u64| {
        format!(
            "z{:016x}-00000000-0000-4000-8000-000000000000",
            seconds * 1_000_000
        )
    };
    let ids = Arc::new(Mutex::new(BTreeSet::from(
        [1000, 1100, 1200, 1300, 1400].map(placed),
    )));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (ids_t, asked_t) = (Arc::clone(&ids), Arc::clone(&asked));
    let transport = Arc::new(FnTransport {
        // Pages of two, as the real server makes them.
        adm: move |req: OlmAdmissionRequest| {
            if req.action != "deliveries" {
                return Ok(b"{}".to_vec());
            }
            asked_t.lock().unwrap().push(req.after.clone());
            let ids = ids_t.lock().unwrap();
            let page: Vec<&String> = ids.iter().filter(|id| **id > req.after).take(2).collect();
            let deliveries: Vec<_> = page
                .iter()
                .map(|id| serde_json::json!({ "id": id }))
                .collect();
            let resp = serde_json::json!({
                "deliveries": deliveries,
                "after": page.last().map_or(req.after.as_str(), |id| id.as_str()),
                "has_more": page.len() == 2,
            });
            Ok(serde_json::to_vec(&resp).unwrap())
        },
        dir: move |_req: OlmDirectoryRequest| Ok(OlmDirectoryResult::default()),
    });
    let consumer = RatchetConsumer::new(RatchetDeps {
        store: RatchetStore::Direct(store),
        core: shared_ratchet_engine(),
        namespace: ns,
        transport,
        device_keys: Arc::new(MapDeviceKeys::new()),
        signer: Arc::new(StaticSigner::new(priv_key)),
        assert_current: Arc::new(|| Ok(())),
        trust_reset: None,
        store_full: None,
        attempt_ttl: 300,
        refresh_every: Duration::from_secs(3600),
        now: None,
        before_commit: None,
    })
    .unwrap();

    let poll = |rung| {
        asked.lock().unwrap().clear();
        let waiting = consumer.poll(rung).unwrap().len();
        (waiting, asked.lock().unwrap().clone())
    };
    let add = |id: String| ids.lock().unwrap().insert(id);

    let (waiting, rounds) = poll(false);
    assert_eq!((waiting, rounds.len()), (5, 3));
    // Later only what is new, and the last minute once more.
    let start = placed(1340)[..17].to_owned();
    assert_eq!(poll(false), (5, vec![start]));
    // Accepted at the same time, but visible later.
    add(placed(1399));
    assert_eq!(poll(false).0, 6);

    // The server announced something that is not behind the start, for example
    // an older server, whose IDs are random: everything is asked for at once.
    add("0aaaaaaa-0000-4000-8000-000000000000".to_owned());
    assert_eq!(poll(false).0, 6);
    let (waiting, rounds) = poll(true);
    assert!(waiting == 7 && rounds.contains(&String::new()));
    add(placed(1500));
    let (waiting, rounds) = poll(true);
    assert!(waiting == 8 && !rounds.contains(&String::new()));

    // `drain` and a trust reset start at the beginning.
    consumer.reset_trust("bob").unwrap();
    assert_eq!(poll(false).1[0], "");
    asked.lock().unwrap().clear();
    consumer.drain().unwrap();
    assert_eq!(asked.lock().unwrap()[0], "");
}

#[test]
fn session_manager_drop_breaks_arc_cycle_without_close() {
    let tmp = TempDirGuard::new("weak-drop");
    let fp = "b".repeat(64);
    let binding = ratchet_binding_for(&fp, "").unwrap();
    let srv = OlmTestServer::new(&binding);
    let id_alice = Identity::generate("alice-drop").unwrap();
    let alice_pub = noxa_auth::load_public_key(&id_alice.public_key).unwrap();
    srv.register_device("alice", "a1", alice_pub);

    let host = Arc::new(TestSessionHost {
        srv: Arc::clone(&srv),
        principal: "alice".into(),
        device: "a1".into(),
        events: Mutex::new(Vec::new()),
        projected: Mutex::new(Vec::new()),
    });
    let mgr = RatchetSessionManager::new(
        Arc::clone(&host) as Arc<dyn RatchetSessionHost>,
        Arc::new(DeletionFence::new()),
        Arc::new(OwnedStoreLocks::new()),
        true,
        Some(RatchetConfig {
            dir: tmp.path().to_path_buf(),
            binding,
            poll: Duration::from_secs(60),
            protection: Some(durable::identity_protection(&[9u8; 32])),
            attempt_ttl: 300,
        }),
    );

    let pub_key = id_alice.public_key.clone();
    mgr.attach_connection(RatchetConnectionContext {
        conn_id: 1,
        epoch: 1,
        identity: Some(id_alice),
        unique_id: "alice".into(),
        device_id: "a1".into(),
        fingerprint: fp,
        keyless: false,
        supports_olm: true,
    });
    mgr.start_ratchet_recorded(1).expect("start ratchet");

    let consumer_weak = {
        let c = mgr.ratchet_consumer_on(Some(1)).expect("consumer active");
        Arc::downgrade(&c)
    };
    assert!(consumer_weak.upgrade().is_some());

    // Drop the manager WITHOUT calling close() or detach().
    // Because assert_current holds a Weak<Mutex<SessionManagerState>>, the
    // RatchetSession drops, joins ratchet-drain, and closes the durable handle.
    // A worker may still hold a reference for a moment; a cycle would last.
    drop(mgr);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while consumer_weak.strong_count() > 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        consumer_weak.strong_count(),
        0,
        "RatchetConsumer leaked via strong Arc cycle after RatchetSessionManager drop"
    );

    // Durable store lock must also be released.
    let store_dir = ratchet_store_dir(tmp.path(), &pub_key);
    let lock = loop {
        match durable::lock_for_destroy(&store_dir) {
            Ok(lock) => break lock,
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("store unlocked after manager drop: {err}"),
        }
    };
    lock.release();
}

#[test]
fn sync_own_revocations_runs_before_session_publish_and_drain() {
    struct SyncOrderHost {
        srv: Arc<OlmTestServer>,
        principal: String,
        device: String,
        mgr_slot: Mutex<Option<Arc<RatchetSessionManager>>>,
        sync_called: AtomicBool,
        session_unpublished_during_sync: AtomicBool,
        drain_before_sync: AtomicBool,
        detach_during_sync: bool,
    }

    impl RatchetSessionHost for SyncOrderHost {
        fn admission_request(
            &self,
            _conn_id: u64,
            req: OlmAdmissionRequest,
        ) -> Result<Vec<u8>, RatchetError> {
            if req.action == "deliveries" && !self.sync_called.load(Ordering::SeqCst) {
                self.drain_before_sync.store(true, Ordering::SeqCst);
            }
            self.srv
                .handle_admission(&self.principal, &self.device, req)
        }
        fn directory_request(
            &self,
            _conn_id: u64,
            req: OlmDirectoryRequest,
        ) -> Result<OlmDirectoryResult, RatchetError> {
            self.srv
                .handle_directory(&self.principal, &self.device, req)
        }
        fn device_key(
            &self,
            _conn_id: u64,
            principal: &str,
            device: &str,
            _fresh: bool,
        ) -> Result<[u8; 32], RatchetError> {
            self.srv.device_key(principal, device, false)
        }
        fn on_sync_own_revocations(&self, consumer: &RatchetConsumer) {
            if let Some(ref mgr) = *self.mgr_slot.lock().unwrap() {
                if mgr.ratchet_consumer_on(Some(1)).is_err() {
                    self.session_unpublished_during_sync
                        .store(true, Ordering::SeqCst);
                }
                if self.detach_during_sync {
                    mgr.detach();
                }
            }
            // Also verify revoking a device works directly on the consumer before publish.
            let _ = consumer.revoke_device(&self.principal, "revoked-dev");
            self.sync_called.store(true, Ordering::SeqCst);
        }
    }

    let tmp = TempDirGuard::new("sync-order");
    let fp = "c".repeat(64);
    let binding = ratchet_binding_for(&fp, "").unwrap();
    let srv = OlmTestServer::new(&binding);
    let id_alice = Identity::generate("alice-sync").unwrap();
    let alice_pub = noxa_auth::load_public_key(&id_alice.public_key).unwrap();
    srv.register_device("alice", "a1", alice_pub);

    // 1. Normal start: on_sync_own_revocations runs BEFORE publish and BEFORE drain.
    let host = Arc::new(SyncOrderHost {
        srv: Arc::clone(&srv),
        principal: "alice".into(),
        device: "a1".into(),
        mgr_slot: Mutex::new(None),
        sync_called: AtomicBool::new(false),
        session_unpublished_during_sync: AtomicBool::new(false),
        drain_before_sync: AtomicBool::new(false),
        detach_during_sync: false,
    });
    let mgr = Arc::new(RatchetSessionManager::new(
        Arc::clone(&host) as Arc<dyn RatchetSessionHost>,
        Arc::new(DeletionFence::new()),
        Arc::new(OwnedStoreLocks::new()),
        true,
        Some(RatchetConfig {
            dir: tmp.path().join("ok"),
            binding: binding.clone(),
            poll: Duration::from_secs(60),
            protection: Some(durable::identity_protection(&[11u8; 32])),
            attempt_ttl: 300,
        }),
    ));
    *host.mgr_slot.lock().unwrap() = Some(Arc::clone(&mgr));
    mgr.attach_connection(RatchetConnectionContext {
        conn_id: 1,
        epoch: 1,
        identity: Some(id_alice.clone()),
        unique_id: "alice".into(),
        device_id: "a1".into(),
        fingerprint: fp.clone(),
        keyless: false,
        supports_olm: true,
    });
    mgr.start_ratchet_recorded(1).expect("start succeeds");
    assert!(host.sync_called.load(Ordering::SeqCst));
    assert!(
        host.session_unpublished_during_sync.load(Ordering::SeqCst),
        "ratchet_sess must NOT be published before on_sync_own_revocations finishes"
    );
    assert!(
        !host.drain_before_sync.load(Ordering::SeqCst),
        "drain loop must NOT run before on_sync_own_revocations finishes"
    );
    assert!(mgr.ratchet_consumer_on(Some(1)).is_ok());

    // Verify attach_connection stops the previous session cleanly.
    let prev_weak = Arc::downgrade(&mgr.ratchet_consumer_on(Some(1)).unwrap());
    mgr.attach_connection(RatchetConnectionContext {
        conn_id: 2,
        epoch: 2,
        identity: Some(id_alice.clone()),
        unique_id: "alice".into(),
        device_id: "a1".into(),
        fingerprint: fp.clone(),
        keyless: false,
        supports_olm: true,
    });
    assert!(mgr.ratchet_consumer_on(Some(1)).is_err());
    assert!(prev_weak.upgrade().is_none());
    *host.mgr_slot.lock().unwrap() = None;
    mgr.close();

    // 2. Detach during on_sync_own_revocations: re-check still_valid aborts publish.
    let host2 = Arc::new(SyncOrderHost {
        srv: Arc::clone(&srv),
        principal: "alice".into(),
        device: "a1".into(),
        mgr_slot: Mutex::new(None),
        sync_called: AtomicBool::new(false),
        session_unpublished_during_sync: AtomicBool::new(false),
        drain_before_sync: AtomicBool::new(false),
        detach_during_sync: true,
    });
    let mgr2 = Arc::new(RatchetSessionManager::new(
        Arc::clone(&host2) as Arc<dyn RatchetSessionHost>,
        Arc::new(DeletionFence::new()),
        Arc::new(OwnedStoreLocks::new()),
        true,
        Some(RatchetConfig {
            dir: tmp.path().join("detached"),
            binding,
            poll: Duration::from_secs(60),
            protection: Some(durable::identity_protection(&[12u8; 32])),
            attempt_ttl: 300,
        }),
    ));
    *host2.mgr_slot.lock().unwrap() = Some(Arc::clone(&mgr2));
    mgr2.attach_connection(RatchetConnectionContext {
        conn_id: 1,
        epoch: 1,
        identity: Some(id_alice),
        unique_id: "alice".into(),
        device_id: "a1".into(),
        fingerprint: fp,
        keyless: false,
        supports_olm: true,
    });
    let err = mgr2.start_ratchet_recorded(1).unwrap_err();
    assert!(err.contains("not ready"));
    assert!(mgr2.ratchet_consumer_on(Some(1)).is_err());
    *host2.mgr_slot.lock().unwrap() = None;
    mgr2.close();
}

#[test]
fn tombstone_dedup_bases_preimport_scan_errors_rollback_lock_and_symlink_before_lock() {
    let tmp = TempDirGuard::new("tomb-fixes");
    let base = tmp.path().join("ratchet");
    let ids_dir = tmp.path().join("identities");
    fs::create_dir_all(&base).unwrap();
    fs::create_dir_all(&ids_dir).unwrap();

    let id1 = Identity::generate("dup-base").unwrap();
    let id1_path = ids_dir.join("dup-base.json");
    write_identity_at(&id1_path, &serde_json::to_vec(&id1).unwrap()).unwrap();
    let store_dir = ratchet_store_dir(&base, &id1.public_key);
    write_test_file(&store_dir, "ns.db", "store-data");

    let fence = DeletionFence::new();
    let locks = Arc::new(OwnedStoreLocks::new());

    // 1. Duplicate bases (including non-canonical `.` form) must NOT self-contend.
    let dup_bases = vec![base.clone(), base.join("."), base.clone()];
    let host = TestDeletionHost {
        stopped: AtomicUsize::new(0),
        restarted: AtomicUsize::new(0),
        stage_hook: None,
    };
    let out = delete_identity_with_stores(
        &id1.public_key,
        Some(&id1_path),
        &dup_bases,
        None,
        &ids_dir,
        &fence,
        &locks,
        &host,
    )
    .expect("duplicate bases should be deduplicated without lock self-contention");
    assert_eq!(out, DeletionOutcome::Deleted);
    assert!(!id1_path.exists());
    assert!(!store_dir.exists());

    // 2. Pre-import tombstone scan propagates non-NotFound errors (e.g. ENOTDIR when base is a file),
    // while still ignoring genuine NotFound bases.
    let not_a_dir = tmp.path().join("regular-file");
    fs::write(&not_a_dir, b"not a directory").unwrap();
    let scan_err = finish_ratchet_deletion(
        std::slice::from_ref(&not_a_dir),
        None,
        &ids_dir,
        &id1.public_key,
        &locks,
    )
    .unwrap_err();
    assert!(scan_err.contains("could not be scanned"));

    let missing_base = tmp.path().join("does-not-exist");
    finish_ratchet_deletion(
        std::slice::from_ref(&missing_base),
        None,
        &ids_dir,
        &id1.public_key,
        &locks,
    )
    .expect("NotFound base is treated as absent");

    // 3. Rollback drops the identity lock BEFORE invoking restart_stopped_sessions,
    // so a synchronous lock_identity inside restart_stopped_sessions does NOT deadlock.
    struct ReentrantRestartHost {
        locks: Arc<OwnedStoreLocks>,
        restarted: AtomicBool,
    }
    impl RatchetDeletionHost for ReentrantRestartHost {
        fn stop_sessions_for_identity(&self, _public_key: &str) {}
        fn restart_stopped_sessions(&self, public_key: &str) {
            let _g = self.locks.lock_identity(public_key);
            self.restarted.store(true, Ordering::SeqCst);
        }
        fn tombstone_local_data(&self) -> Result<Option<PathBuf>, String> {
            Err("simulated local tombstone failure".to_owned())
        }
    }
    let id2 = Identity::generate("rollback-lock").unwrap();
    let id2_path = ids_dir.join("rollback-lock.json");
    write_identity_at(&id2_path, &serde_json::to_vec(&id2).unwrap()).unwrap();
    let store2 = ratchet_store_dir(&base, &id2.public_key);
    write_test_file(&store2, "ns.db", "store2");
    let reentrant_host = ReentrantRestartHost {
        locks: Arc::clone(&locks),
        restarted: AtomicBool::new(false),
    };
    let rb_err = delete_identity_with_stores(
        &id2.public_key,
        Some(&id2_path),
        std::slice::from_ref(&base),
        None,
        &ids_dir,
        &fence,
        &locks,
        &reentrant_host,
    )
    .unwrap_err();
    assert!(rb_err.contains("simulated local tombstone failure"));
    assert!(reentrant_host.restarted.load(Ordering::SeqCst));
    assert!(store2.join("ns.db").exists());

    // 4. Symlink check runs BEFORE lock_for_destroy (no `.lock` created in target)
    // and `.erasing-` cleanup refuses symlinks without following them.
    #[cfg(unix)]
    {
        let sym_id = Identity::generate("sym-prelock").unwrap();
        let sym_path = ids_dir.join("sym-prelock.json");
        write_identity_at(&sym_path, &serde_json::to_vec(&sym_id).unwrap()).unwrap();
        let outside = tmp.path().join("outside-prelock");
        write_test_file(&outside, "secret.txt", "untouched");
        let sym_store = ratchet_store_dir(&base, &sym_id.public_key);
        std::os::unix::fs::symlink(&outside, &sym_store).unwrap();

        let err = delete_identity_with_stores(
            &sym_id.public_key,
            Some(&sym_path),
            std::slice::from_ref(&base),
            None,
            &ids_dir,
            &fence,
            &locks,
            &host,
        )
        .unwrap_err();
        assert!(err.contains("symlink"));
        assert!(
            !outside.join(".lock").exists(),
            "lock_for_destroy must NOT create .lock inside symlink target"
        );
        assert!(outside.join("secret.txt").exists());

        // Remove identity file to simulate committed deletion + `.erasing-` marker next to symlink.
        fs::remove_file(&sym_path).unwrap();
        let key = ratchet_store_key(&sym_id.public_key);
        let erasing_marker = base.join(format!("{key}{RATCHET_ERASING}leftover"));
        fs::create_dir_all(&erasing_marker).unwrap();

        locks.with_store_lock(&key, || {
            resolve_ratchet_tombstones(&base, &key, RatchetLiveness::No).unwrap();
        });
        assert!(outside.join("secret.txt").exists());
        assert!(!outside.join(".lock").exists());

        let fin_err = finish_ratchet_deletion(
            std::slice::from_ref(&base),
            None,
            &ids_dir,
            &sym_id.public_key,
            &locks,
        )
        .unwrap_err();
        assert!(fin_err.contains("symlink"));
        assert!(outside.join("secret.txt").exists());
        assert!(!outside.join(".lock").exists());
    }
}
