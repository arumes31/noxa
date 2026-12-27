#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ed25519_dalek::SigningKey;
use noxa_e2ee_durable::{
    DEVICE_PAIR_SCOPE, Namespace, Protection, Ref, SessionContext, Snapshot, Store, TRUST,
    identity_protection,
};
use noxa_e2ee_ratchet::{Engine, Envelope, Request, Response};

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("noxa-durable-{prefix}-{pid}-{id}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub fn test_ns() -> Namespace {
    Namespace::new("authenticated-server", "alice", "local-device")
}

pub fn test_protection(byte: u8) -> Protection {
    identity_protection(&[byte; 32])
}

pub fn open_test(dir: &Path) -> Store {
    Store::open(
        dir,
        test_ns(),
        test_protection(7),
        Duration::from_millis(100),
    )
    .expect("open test store")
}

pub fn read_test(s: &Store, refs: &[Ref]) -> Snapshot {
    s.read(refs).expect("read snapshot")
}

pub fn trusted(s: &Store, id: &str) {
    let snap = read_test(s, &[Ref::new(TRUST, id)]);
    s.set_trust(&snap, id, b"independently verified peer", false)
        .expect("set trust");
}

pub fn apply_test(core: &Engine, req: &Request) -> Response {
    core.apply(req).expect("ratchet apply")
}

pub fn context_for(peer: &str) -> SessionContext {
    SessionContext {
        local_account_id: "local".to_owned(),
        local_epoch: 1,
        peer_epoch: 1,
        peer_principal: peer.to_owned(),
        peer_device: format!("{peer}-device"),
        peer_identity: format!("{peer}-olm"),
        scope: DEVICE_PAIR_SCOPE.to_owned(),
        protocol: "noxa-olm-v1".to_owned(),
    }
}

pub fn gen_ed25519_key(seed_byte: u8) -> [u8; 64] {
    let seed = [seed_byte; 32];
    let sk = SigningKey::from_bytes(&seed);
    let pk = sk.verifying_key().to_bytes();
    let mut out = [0u8; 64];
    out[..32].copy_from_slice(&seed);
    out[32..].copy_from_slice(&pk);
    out
}

pub fn encode_envelope(env: &Envelope) -> Vec<u8> {
    serde_json::to_vec(env).expect("encode ratchet envelope")
}
