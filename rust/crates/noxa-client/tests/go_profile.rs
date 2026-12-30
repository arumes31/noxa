//! Loads a data directory written by the original Go client
//! (`tests/fixtures/go-v0.7.50/profile_gen_test.go`): users who upgrade must
//! keep every setting, contact pin, message and list.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use noxa_auth::load_public_key;
use noxa_client::app::*;
use noxa_client::e2ee::{
    DmHistoryStore, DmLog, DmTrustStore, own_revocations_path, read_dm_pin, read_own_revocations,
    read_signed_revocations, signed_revocations_path,
};
use noxa_client::identity::load_identity_at_strict;
use noxa_client::identity_local_data::dm_pin_path_for;
use noxa_client::keyprotect::NoopKeyProtector;
use noxa_client::runtime::*;
use noxa_client::security::srv::canonical_server_destination;
use noxa_client::settings::load_settings_at;
use noxa_client::tofu::{KnownServers, TrustStatus};
use serde_json::Value;

const ADDR: &str = "Example.COM:12333";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/go-v0.7.50")
}

fn expected(name: &str) -> Value {
    serde_json::from_slice(&fs::read(fixtures().join(name)).unwrap()).unwrap()
}

struct Copy(PathBuf);

impl Copy {
    /// A private copy, so that no test can change the fixture.
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("noxa-go-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        copy_dir(&fixtures().join("profile"), &dir);
        Self(dir)
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().map(Result::unwrap) {
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn identity(profile: &Path) -> noxa_client::identity::Identity {
    load_identity_at_strict(&profile.join("identities/default.json"), &NoopKeyProtector).unwrap()
}

#[test]
fn every_setting_is_kept() {
    let profile = Copy::new("settings");
    let got = serde_json::to_value(load_settings_at(&profile.0.join("settings.json"))).unwrap();
    let Value::Object(mut want) = expected("expected-settings.json") else {
        panic!("not an object");
    };
    // Go writes a nil list as null, Rust as an empty one.
    for map in ["keywords", "recent_channels"] {
        assert!(want[map]["no-list"].is_null());
        want[map]["no-list"] = Value::Array(Vec::new());
    }
    for (key, value) in &want {
        assert_eq!(got.get(key), Some(value), "{key}");
    }
    assert_eq!(got.as_object().unwrap().len(), want.len());
}

#[test]
fn known_servers_stay_pinned() {
    let profile = Copy::new("servers");
    let servers = KnownServers::load_at(profile.0.join("known_servers.json"));
    for (addr, fingerprint) in [(ADDR, "aa:bb"), ("[2001:db8::1]:12333", "cc:dd")] {
        assert_eq!(servers.verify(addr, fingerprint), Ok(TrustStatus::Ok));
        assert_eq!(servers.verify(addr, "ee:ff"), Ok(TrustStatus::Mismatch));
    }
}

#[test]
fn dm_history_opens_and_cleared_conversations_stay_cleared() {
    let profile = Copy::new("dm");
    let store = DmHistoryStore::for_identity(
        profile.0.join("dmhistory"),
        &identity(&profile.0),
        Arc::default(),
    )
    .unwrap();
    let want: DmLog = serde_json::from_value(expected("expected-dm.json")).unwrap();
    let got = store.load("bob").unwrap();
    assert_eq!(got.messages.len(), 2);
    assert_eq!(got, want);
    assert_eq!(
        serde_json::to_value(&got).unwrap(),
        expected("expected-dm.json")
    );

    // Go stores the empty list of a cleared conversation as null.
    let cleared = store.load("cleared").unwrap();
    assert!(cleared.messages.is_empty() && cleared.cleared_at > 0.0);
    assert_eq!(cleared.disappearing, 60);
}

#[test]
fn contact_pins_and_revocations_are_kept() {
    let profile = Copy::new("pins");
    let id = identity(&profile.0);
    let local = load_public_key(&id.public_key).unwrap();
    let server = canonical_server_destination(ADDR).unwrap();
    let pin = read_dm_pin(&dm_pin_path_for(&profile.0, &local, &server, "bob")).unwrap();
    assert_eq!(pin.fingerprint, format!("{:064x}", 10));
    assert_eq!(pin.retired, [format!("{:064x}", 11)]);
    assert_eq!(pin.ratchet_reset, pin.fingerprint);
    assert!(!pin.owner.is_empty());

    let trust = DmTrustStore::new(&profile.0, Arc::default());
    let own = own_revocations_path(&trust, &id, ADDR, "own-account").unwrap();
    let own = read_own_revocations(&own).unwrap();
    assert_eq!(own.devices, ["old-phone"]);
    assert_eq!(own.signing_keys["old-phone"], local);

    let signed = signed_revocations_path(&trust, &id, ADDR, "bob").unwrap();
    let signed = read_signed_revocations(&signed).unwrap();
    assert_eq!(signed.pins[0].device_id, "stolen");
    assert_eq!(signed.pins[0].signed_at, 9);
}

#[tokio::test]
async fn outbox_saved_messages_and_tab_layout_open() {
    let profile = Copy::new("tools");
    let id = identity(&profile.0);
    let uid = id.unique_id().unwrap();
    let cm = ConnManager::new(ConnConfig {
        tab_id: "a".to_owned(),
        identity: Some(id),
        ..Default::default()
    });
    let (client_io, _server_io) = tokio::io::duplex(64 * 1024);
    cm.attach_stream(DialedStream {
        stream: Box::new(client_io),
        transport: TransportKind::Plaintext,
        remote_addr: Some(ADDR.to_owned()),
    });
    cm.configure_session_for_test(ADDR, "self", &uid, "dev", "", Default::default());
    cm.remember_outbox_server();
    let app = App::with_config(AppConfig {
        config_dir: Some(profile.0.clone()),
        settings_path: Some(profile.0.join("settings.json")),
        ..Default::default()
    });
    let tab = app.register_tab_with_cm(cm, ADDR, "me", "", true);

    let outbox = app
        .chat_outbox_for_tab(
            &tab,
            ChatOutboxRequest {
                action: "list".to_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(outbox.entries[0].text, "queued <text>");
    assert_eq!(outbox.entries[0].reply_to_id, 31);

    let list = || {
        let request = SavedMessageRequest {
            action: "list".to_owned(),
            ..Default::default()
        };
        app.saved_messages_for_tab(&tab, request)
            .unwrap()
            .references
    };
    let saved = list();
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[0].client_message_id, "id-1");
    assert_eq!(saved[1].collection, "Work");

    let owner = app.dm_history_context_for_tab(&tab).unwrap();
    let layout = app.chat_tab_layout_for_context(&owner).unwrap();
    assert_eq!(layout.order, ["dm:bob", "ch:7"]);
    assert_eq!(layout.names["dm:bob"], "Bob");

    // Go also wrote an empty list of saved messages as null.
    let dir = profile.0.join("saved-messages");
    let file = fs::read_dir(dir).unwrap().next().unwrap().unwrap().path();
    fs::write(file, "null").unwrap();
    assert!(list().is_empty());
}
