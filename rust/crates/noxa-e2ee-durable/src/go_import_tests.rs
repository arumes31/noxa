//! Tests of the bbolt reader and importer against files written by the
//! original Go client (`tests/fixtures/go-v0.7.50/gen.go`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use noxa_e2ee_ratchet::{
    Binding, Engine, Envelope, OP_DECRYPT, OP_ENCRYPT, Request, VERSION as RATCHET_VERSION,
};
use serde::Deserialize;

use crate::go_import::{backup_path, import_go_store, state_path, temp_path};
use crate::{
    DEVICE_PAIR_SCOPE, Error, INBOX, Namespace, OutboundRecord, Protection, Ref, SESSION,
    SendCandidate, SessionContext, SessionState, Store, TRUST, bbolt, identity_protection,
};

const ALICE: &[u8] = include_bytes!("../tests/fixtures/go-v0.7.50/alice.bbolt");
const BOB: &[u8] = include_bytes!("../tests/fixtures/go-v0.7.50/bob.bbolt");
const EMPTY: &[u8] = include_bytes!("../tests/fixtures/go-v0.7.50/empty.bbolt");

#[derive(Deserialize)]
struct Expected {
    files: BTreeMap<String, String>,
    alice_records: i64,
    bob_records: i64,
    pending: Envelope,
    next: Envelope,
}

fn expected() -> Expected {
    serde_json::from_str(include_str!("../tests/fixtures/go-v0.7.50/expected.json")).unwrap()
}

struct Profile {
    dir: PathBuf,
    name: &'static str,
}

impl Profile {
    /// A store directory as the Go client left it.
    fn new(name: &'static str, file: &[u8]) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "noxa-go-import-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = Self { dir, name };
        fs::write(p.db(), file).unwrap();
        p
    }

    fn db(&self) -> PathBuf {
        self.dir.join(&expected().files[self.name])
    }

    fn protection(&self) -> Protection {
        identity_protection(&[self.name.as_bytes()[0].to_ascii_uppercase(); 32])
    }

    fn open(&self) -> Result<Store, Error> {
        Store::open(
            &self.dir,
            Namespace::new("server", self.name, format!("{}-dev", self.name)),
            self.protection(),
            Duration::from_millis(50),
        )
    }

    fn assert_refused_unchanged(&self, before: &[u8], message: &str) {
        let err = self.open().unwrap_err().to_string();
        assert!(err.contains(message), "{err}");
        assert_eq!(fs::read(self.db()).unwrap(), before);
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn session(s: &Store) -> SessionState {
    let r = Ref::new(SESSION, "dm");
    serde_json::from_slice(&s.read(std::slice::from_ref(&r)).unwrap().records[&r].data).unwrap()
}

fn decrypt(s: &Store, envelope: &Envelope) -> noxa_e2ee_ratchet::Response {
    let mut req = Request::new(OP_DECRYPT, s.core_key().unwrap());
    req.session = String::from_utf8(session(s).snapshot).unwrap();
    req.binding = Some(envelope.binding.clone());
    req.envelope = Some(envelope.clone());
    Engine::new().apply(&req).unwrap()
}

fn is_redb(path: &Path) -> bool {
    fs::read(path).unwrap().starts_with(b"redb")
}

#[test]
fn redb_alone_rejects_the_go_file_and_leaves_it_unchanged() {
    // What v0.7.51 to v0.7.57 did: no state is created next to the Go file.
    let p = Profile::new("alice", ALICE);
    assert!(redb::Database::create(p.db()).is_err());
    assert_eq!(fs::read(p.db()).unwrap(), ALICE);
}

#[test]
fn imported_conversation_continues_in_both_directions() {
    let (a, b) = (Profile::new("alice", ALICE), Profile::new("bob", BOB));
    let (alice, bob) = (a.open().unwrap(), b.open().unwrap());
    let want = expected();
    assert_eq!(alice.usage().unwrap().0, want.alice_records);
    assert_eq!(bob.usage().unwrap().0, want.bob_records);

    // History, trust and the unsent message are all there.
    let inbox = Ref::new(INBOX, "m2");
    let trust = Ref::new(TRUST, "friend-59 <&>");
    let snap = alice.read(&[inbox.clone(), trust.clone()]).unwrap();
    assert!(snap.records[&inbox].data.len() > 9000);
    assert_eq!(snap.records[&trust].revision, 1);
    let outbox = |id: &str| -> OutboundRecord {
        let sent = alice.retry_send(snap.fence, id).unwrap();
        serde_json::from_slice(&sent.data).unwrap()
    };
    assert_eq!(outbox("m1").status, "sent");

    // The pending envelope is sent again as it was, not encrypted again.
    let unsent = outbox("m3");
    assert_eq!(unsent.status, "pending");
    let envelope: Envelope = serde_json::from_slice(&unsent.packets[0].envelope).unwrap();
    assert_eq!(envelope, want.pending);

    assert_eq!(decrypt(&bob, &want.pending).plaintext, "are you there?");
    let received = decrypt(&alice, &want.next);
    assert_eq!(received.plaintext, "after the upgrade");

    // A new message uses the key after m3: Bob can read it after m3, and its
    // ciphertext differs from everything sent before.
    let binding = Binding {
        message_id: "m5".to_owned(),
        ..want.pending.binding.clone()
    };
    let mut req = Request::new(OP_ENCRYPT, alice.core_key().unwrap());
    req.session = String::from_utf8(session(&alice).snapshot).unwrap();
    req.binding = Some(binding.clone());
    req.plaintext = "from Rust".to_owned();
    let sent = Engine::new().apply(&req).unwrap();
    let envelope = sent.envelope.clone().unwrap();
    assert_eq!(envelope.version, RATCHET_VERSION);
    let snap = alice
        .read(&[Ref::new(TRUST, "bob"), Ref::new(SESSION, "dm")])
        .unwrap();
    let context: SessionContext = session(&alice).context;
    assert_eq!(context.scope, DEVICE_PAIR_SCOPE);
    alice
        .commit_send(
            &snap,
            "m5",
            &[SendCandidate {
                session_id: "dm".to_owned(),
                trust_id: "bob".to_owned(),
                state: sent.session.clone().into_bytes(),
                envelope: serde_json::to_vec(&envelope).unwrap(),
                context,
                ..SendCandidate::default()
            }],
            b"from Rust",
        )
        .unwrap();

    let mut req = Request::new(OP_DECRYPT, bob.core_key().unwrap());
    req.session = decrypt(&bob, &want.pending).session.clone();
    req.binding = Some(binding);
    req.envelope = Some(envelope);
    assert_eq!(Engine::new().apply(&req).unwrap().plaintext, "from Rust");
}

#[test]
fn import_keeps_a_backup_and_runs_once() {
    let p = Profile::new("alice", ALICE);
    p.open().unwrap().close().unwrap();
    assert!(is_redb(&p.db()));
    assert_eq!(fs::read(backup_path(&p.db())).unwrap(), ALICE);
    assert!(!temp_path(&p.db()).exists());
    if let Some(dir) = std::env::var_os("NOXA_KEEP_IMPORTED") {
        fs::copy(p.db(), dir).unwrap(); // for `gen.go -refuse`
    }

    let s = p.open().unwrap();
    let snap = s.read(&[Ref::new(TRUST, "new")]).unwrap();
    s.set_trust(&snap, "new", b"v", false).unwrap();
    let count = s.usage().unwrap().0;
    s.close().unwrap();
    assert_eq!(p.open().unwrap().usage().unwrap().0, count);
}

#[test]
fn old_go_file_put_back_after_the_import_is_refused() {
    let p = Profile::new("alice", ALICE);
    p.open().unwrap().close().unwrap();
    let newer = fs::read(p.db()).unwrap();
    fs::copy(backup_path(&p.db()), p.db()).unwrap();
    p.assert_refused_unchanged(ALICE, "already imported");
    fs::write(p.db(), newer).unwrap();
    p.open().unwrap();
}

#[test]
fn import_recovers_from_a_crash_at_every_step() {
    // Before the replacement: leftovers of any content are overwritten.
    let p = Profile::new("alice", ALICE);
    fs::write(state_path(&p.db()), b"").unwrap();
    fs::write(temp_path(&p.db()), b"half a database").unwrap();
    fs::write(backup_path(&p.db()), &ALICE[..5000]).unwrap();
    p.open().unwrap().close().unwrap();
    assert_eq!(fs::read(backup_path(&p.db())).unwrap(), ALICE);

    // After the replacement, before the import was recorded.
    fs::write(state_path(&p.db()), b"").unwrap();
    p.open().unwrap().close().unwrap();
    fs::write(p.db(), ALICE).unwrap();
    p.assert_refused_unchanged(ALICE, "already imported");
}

#[test]
fn a_running_go_client_blocks_the_import() {
    let p = Profile::new("alice", ALICE);
    let go = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(p.db())
        .unwrap();
    // bbolt holds this flock; on Windows its write access is enough.
    #[cfg(unix)]
    go.lock().unwrap();
    assert!(matches!(p.open(), Err(Error::InUse)));
    drop(go);
    p.open().unwrap();
}

/// A Go client that already waits for its lock must not get the old file.
#[cfg(unix)]
#[test]
fn replaced_file_is_unusable_for_a_waiting_go_client() {
    use std::io::Read as _;
    let p = Profile::new("alice", ALICE);
    let mut waiting = fs::File::open(p.db()).unwrap();
    p.open().unwrap().close().unwrap();
    waiting.try_lock().unwrap();
    let mut old = Vec::new();
    waiting.read_to_end(&mut old).unwrap();
    assert_eq!(old.len(), ALICE.len());
    assert!(crate::bbolt::read(&old).is_err());
}

#[test]
fn unfinished_first_start_becomes_a_new_store() {
    let p = Profile::new("alice", EMPTY);
    assert_eq!(p.open().unwrap().usage().unwrap().0, 0);
}

#[test]
fn wrong_identity_changes_nothing() {
    let p = Profile::new("alice", ALICE);
    let err = Store::open(
        &p.dir,
        Namespace::new("server", "alice", "alice-dev"),
        identity_protection(&[1; 32]),
        Duration::from_millis(50),
    )
    .unwrap_err();
    assert!(err.to_string().contains("cannot be unlocked"), "{err}");
    assert_eq!(fs::read(p.db()).unwrap(), ALICE);
    p.open().unwrap();
}

#[test]
fn damaged_files_are_reported_and_kept() {
    let used = meta(ALICE).0 * 4096;
    let p = Profile::new("alice", &ALICE[..used - 4096]);
    p.assert_refused_unchanged(&ALICE[..used - 4096], "cut short");

    let mut bad = ALICE.to_vec();
    bad[32..80].fill(0xff);
    bad[4096 + 32..4096 + 80].fill(0xff);
    fs::write(p.db(), &bad).unwrap();
    p.assert_refused_unchanged(&bad, "no valid header");
}

#[test]
fn used_store_that_looks_empty_is_refused() {
    // Element count of the newest root page set to zero: both headers stay valid.
    let mut bad = ALICE.to_vec();
    bad[28 * 4096 + 10..28 * 4096 + 12].fill(0);
    let p = Profile::new("alice", &bad);
    p.assert_refused_unchanged(&bad, "contents are missing");

    // One header lost: the other may predate the first commit.
    let mut bad = EMPTY.to_vec();
    bad[4096 + 32..4096 + 80].fill(0xff);
    fs::write(p.db(), &bad).unwrap();
    p.assert_refused_unchanged(&bad, "contents are missing");
}

#[test]
fn redb_store_containing_the_bbolt_magic_is_not_imported() {
    let p = Profile::new("alice", ALICE);
    p.open().unwrap().close().unwrap();
    // Free space of the new store, at an offset where bbolt keeps a header.
    let mut data = fs::read(p.db()).unwrap();
    data[4096 + 16..4096 + 20].copy_from_slice(&0xED0C_DAED_u32.to_le_bytes());
    assert!(crate::bbolt::is_bbolt(&data));
    fs::write(p.db(), &data).unwrap();
    if let Err(err) = p.open() {
        assert!(!err.to_string().contains("previous noXa version"), "{err}");
        assert!(!err.to_string().contains("out of date"), "{err}");
    }
}

/// Page count and newest meta page of a fixture.
fn meta(data: &[u8]) -> (usize, usize) {
    let u64_at = |at: usize| u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
    let newest = if u64_at(64) > u64_at(4096 + 64) {
        0
    } else {
        4096
    };
    (u64_at(newest + 56) as usize, newest)
}

fn next_random(state: &mut u64) -> usize {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    (*state >> 8) as usize
}

/// Random damage never panics, and an accepted file has exactly the original
/// records: nothing is lost or altered without an error.
#[test]
fn random_damage_is_never_imported_silently() {
    let original = bbolt::read(ALICE).unwrap();
    let (pages, newest) = meta(ALICE);
    let mut seed = 0x9e37_79b9_7f4a_7c15;
    let mut rejected = 0;
    for round in 0..5_000 {
        let mut data = ALICE.to_vec();
        for _ in 0..=round % 3 {
            // Every second round hits the start of a page, where the structure is.
            let page = 2 + next_random(&mut seed) % (pages - 2);
            let range = if round % 2 == 0 { 256 } else { 4096 };
            let at = page * 4096 + next_random(&mut seed) % range;
            data[at] = match round % 5 {
                0 => 0xff,
                1 => 0,
                _ => data[at] ^ (1 << (next_random(&mut seed) % 8)),
            };
        }
        match bbolt::read(&data) {
            Err(_) => rejected += 1,
            // Changes inside keys and values are caught by the decryption.
            Ok(buckets) => assert!(buckets.len() <= original.len()),
        }
    }
    assert!(rejected > 500, "{rejected}");

    // Wrong root, page count and page size with a correct checksum.
    for field in [24, 25, 32, 56, 57] {
        for value in 0..=255 {
            let mut data = ALICE.to_vec();
            data[newest + field] = value;
            let mut fnv = 0xcbf2_9ce4_8422_2325_u64;
            for b in &data[newest + 16..newest + 72] {
                fnv = (fnv ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3);
            }
            data[newest + 72..newest + 80].copy_from_slice(&fnv.to_le_bytes());
            let _ = bbolt::read(&data);
        }
    }
    for len in (0..ALICE.len()).step_by(97) {
        let _ = bbolt::read(&ALICE[..len]);
        let _ = bbolt::is_bbolt(&ALICE[..len]);
    }

    // The whole import, for damage in keys and values too.
    let p = Profile::new("bob", BOB);
    let ns = crate::json_wire::encode_namespace(&Namespace::new("server", "bob", "bob-dev"));
    let (pages, _) = meta(BOB);
    let before = bbolt::read(BOB).unwrap();
    for _ in 0..60 {
        let mut data = BOB.to_vec();
        let at = 8192 + next_random(&mut seed) % ((pages - 2) * 4096);
        data[at] ^= 1 << (next_random(&mut seed) % 8);
        let same = bbolt::read(&data).is_ok_and(|now| now == before);
        fs::write(p.db(), &data).unwrap();
        let result = import_go_store(&p.db(), &ns, &p.protection(), Duration::ZERO);
        assert_eq!(result.is_ok(), same, "byte {at}: {result:?}");
        if !same {
            assert_eq!(fs::read(p.db()).unwrap(), data);
        }
        drop(result);
        let _ = fs::remove_file(state_path(&p.db()));
    }
}
