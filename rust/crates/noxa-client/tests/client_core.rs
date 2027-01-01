//! Comprehensive unit & integration tests ported from Wave 7A Go tests
//! (`client/*_test.go`).

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use noxa_client::bookmark_export::{
    BookmarkExportOutcome, BookmarkExporter, MAX_BOOKMARK_EXPORT_BYTES, is_credential_key,
    prepare_bookmark_export, save_bookmark_export,
};
use noxa_client::config_migration::migrate_legacy_config;
use noxa_client::identity::{
    DPAPI_PREFIX, Identity, IdentityManager, PROTECTION_DPAPI, decode_identity, export_identity_to,
    identity_id_from_name, load_identity_at_strict, load_or_create_identity_at,
    migrate_legacy_identity, migrate_legacy_identity_checked, resolve_active_in,
    save_identity_with_protection, security_level, stamp_identity_exported, validate_identity_id,
};
use noxa_client::identity_local_data::{
    DeletionFence, LocalTomb, RATCHET_CONFLICT, RATCHET_ERASING, RATCHET_TOMBSTONE, ServerScope,
    chat_tab_layout_name, collect_server_scopes, dm_pin_owner_tag, dm_pin_path_for,
    erase_committed_tombstone, finish_identity_local_deletion, live_ratchet_keys,
    local_server_owner, local_tombs, owned_dm_pins, ratchet_store_key, read_local_tomb,
    restore_local_tomb, sweep_identity_local_tombs, tombstone_identity_local_data,
};
use noxa_client::keyprotect::{KeyProtectError, KeyProtector, NoopKeyProtector};
use noxa_client::login_passwords::{
    LoginCredentialManager, LoginPasswordStore, LoginPasswords, LoginRequest, login_password_key,
};
use noxa_client::security::download::{
    DownloadHistory, DownloadReservationRegistry, MAX_DOWNLOAD_HISTORY, partial_download_path,
};
use noxa_client::security::external_url::external_url;
use noxa_client::security::hotkeyspec::{
    Key, Modifier, parse_hotkey_spec, parse_hotkey_spec_posix, parse_hotkey_spec_windows,
    scanned_character_key, validate_hotkey_spec,
};
use noxa_client::security::log_redaction::redact_log_secrets;
use noxa_client::security::logrotate::{
    DailyLogCache, DailyLogWriter, PRUNE_CHECK_BYTES, is_rotated_log_name,
};
use noxa_client::security::safety_qr::{
    SAFETY_QR_SCHEME_PAIRWISE, device_number, safety_account_digest, safety_number,
    safety_qr_image, safety_qr_payload,
};
use noxa_client::security::session_helpers::{
    PositionalInput, build_lobby_privacy_request, check_lobby_privacy_precondition,
    positional_input_path, prepare_display_name_request, read_positional_input,
    validate_display_name_ack, validate_lobby_privacy_ack, validate_publish_position,
    validate_spoken_name_language, validate_spoken_name_response,
};
use noxa_client::security::srv::{
    SrvLookupError, SrvRecord, canonical_server_destination, resolve_server_addresses,
    server_address,
};
use noxa_client::settings::{
    Bookmark, SETTINGS_VERSION, SettingsStore, bounded_emoji_list, decode_settings_json,
    default_settings, format_auto_away_message, load_settings_at, merge_go_owned,
    merge_settings_edit, migrate_settings, normalize_settings, overlay_blue_color,
    save_settings_at, save_settings_at_with_rename, valid_overlay_color,
    validate_camera_background, validate_settings,
};
use noxa_client::tofu::{
    KnownServers, TrustStatus, decode_known_servers, normalize_fingerprint, normalize_server_addr,
    secure_equal_fold,
};
use noxa_netproto::{DisplayNameSaved, PositionUpdate, SpokenNameData, StatusSaved};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use zeroize::Zeroizing;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).unwrap();
        let path = std::env::temp_dir().join(format!("noxa-client-{tag}-{}", hex::encode(rnd)));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct MockProtector {
    available: AtomicBool,
    fail_protect: AtomicBool,
    fail_unprotect: AtomicBool,
    tag: String,
}

impl MockProtector {
    fn new(available: bool) -> Arc<Self> {
        Arc::new(Self {
            available: AtomicBool::new(available),
            fail_protect: AtomicBool::new(false),
            fail_unprotect: AtomicBool::new(false),
            tag: "MockDPAPI".to_string(),
        })
    }
}

impl KeyProtector for MockProtector {
    fn available(&self) -> bool {
        self.available.load(Ordering::Relaxed)
    }

    fn protection_name(&self) -> &str {
        &self.tag
    }

    fn protect(&self, plain: &[u8]) -> Result<Vec<u8>, KeyProtectError> {
        if self.fail_protect.load(Ordering::Relaxed) {
            return Err(KeyProtectError("unavailable".to_string()));
        }
        let mut out = b"MOCK:".to_vec();
        out.extend_from_slice(plain);
        Ok(out)
    }

    fn unprotect(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyProtectError> {
        if self.fail_unprotect.load(Ordering::Relaxed) {
            return Err(KeyProtectError("different OS account".to_string()));
        }
        let Some(rest) = blob.strip_prefix(b"MOCK:") else {
            return Err(KeyProtectError("corrupt mock blob".to_string()));
        };
        Ok(Zeroizing::new(rest.to_vec()))
    }
}

// --- TOFU (`client/tofu_test.go`) ---------------------------------------------

#[test]
fn tofu_first_seen_match_mismatch_persistence_and_corrupt_fail_closed() {
    let dir = TempDir::new("tofu");
    let path = dir.path().join("known_servers.json");
    let ks = KnownServers::load_at(&path);

    let addr = "example.com:12333";
    assert_eq!(ks.verify(addr, "aa:bb:cc").unwrap(), TrustStatus::Unknown);
    assert!(!ks.pinned(addr).unwrap());

    ks.trust(addr, "aa:bb:cc").unwrap();
    assert_eq!(ks.verify(addr, "aa:bb:cc").unwrap(), TrustStatus::Ok);
    assert_eq!(ks.verify(addr, "AA:BB:CC").unwrap(), TrustStatus::Ok);
    assert!(ks.pinned(addr).unwrap());

    // Mismatch then explicit re-trust.
    assert_eq!(ks.verify(addr, "new-fp").unwrap(), TrustStatus::Mismatch);
    ks.trust(addr, "new-fp").unwrap();
    assert_eq!(ks.verify(addr, "new-fp").unwrap(), TrustStatus::Ok);

    // Persistence across reload.
    ks.trust("b:2", "fp-b").unwrap();
    let reloaded = KnownServers::load_at(&path);
    assert_eq!(reloaded.verify(addr, "new-fp").unwrap(), TrustStatus::Ok);
    assert_eq!(reloaded.verify("b:2", "fp-b").unwrap(), TrustStatus::Ok);
    assert_eq!(
        reloaded.verify("c:3", "fp-c").unwrap(),
        TrustStatus::Unknown
    );

    // Corrupt store fails closed and is never overwritten.
    let corrupt_path = dir.path().join("corrupt.json");
    fs::write(&corrupt_path, b"{not-json").unwrap();
    let corrupt = KnownServers::load_at(&corrupt_path);
    assert!(
        corrupt
            .verify("server.test:12333", "fp")
            .unwrap_err()
            .is_unavailable()
    );
    assert!(
        corrupt
            .pinned("server.test:12333")
            .unwrap_err()
            .is_unavailable()
    );
    assert!(
        corrupt
            .trust("server.test:12333", "fp")
            .unwrap_err()
            .is_unavailable()
    );
    assert_eq!(fs::read_to_string(&corrupt_path).unwrap(), "{not-json");
}

#[test]
fn tofu_aliases_conflicts_normalize_addr_and_fingerprint() {
    assert_eq!(
        normalize_server_addr(" Example.COM.:12333 ").unwrap(),
        "example.com:12333"
    );
    assert_eq!(
        normalize_server_addr("127.0.0.1:12").unwrap(),
        "127.0.0.1:12"
    );
    assert_eq!(
        normalize_server_addr("[2001:0db8::1]:443").unwrap(),
        "[2001:db8::1]:443"
    );
    for invalid in ["host", "host:0", "host:65536", "[::1]", ":123"] {
        assert!(normalize_server_addr(invalid).is_err(), "{invalid}");
    }

    let ok = decode_known_servers(
        br#"{"servers":{"EXAMPLE.com.:123":"same","example.com:123":"same"}}"#,
    )
    .unwrap();
    assert_eq!(ok.len(), 1);
    assert_eq!(ok.get("example.com:123").map(String::as_str), Some("same"));

    let conflict =
        decode_known_servers(br#"{"servers":{"EXAMPLE.com.:123":"one","example.com:123":"two"}}"#);
    assert!(conflict.is_err());

    let fp = noxa_tlscert::fingerprint_der(b"certificate");
    assert_eq!(normalize_fingerprint(&fp.to_uppercase()).unwrap(), fp);
    for bad in ["", "aa:bb", &format!("{}gg", "gg:".repeat(31))] {
        assert!(normalize_fingerprint(bad).is_err(), "{bad}");
    }
    assert!(secure_equal_fold("AA:BB", "aa:bb"));
    assert!(!secure_equal_fold("aa:bb", "aa:bc"));
}

// --- Config Migration (`client/config_migration_test.go`) ---------------------

#[test]
fn config_migration_preserves_and_rejects_files() {
    let dir = TempDir::new("cfgmig");
    let legacy = dir.path().join("voicx");
    fs::create_dir_all(legacy.join("identities")).unwrap();
    for name in ["settings.json", "known_servers.json", "identities/key.json"] {
        fs::write(legacy.join(name), name).unwrap();
    }
    migrate_legacy_config(dir.path()).unwrap();
    for name in ["settings.json", "known_servers.json", "identities/key.json"] {
        assert_eq!(
            fs::read_to_string(dir.path().join("noxa").join(name)).unwrap(),
            name
        );
    }
    // Idempotent repeat.
    migrate_legacy_config(dir.path()).unwrap();

    // Existing noxa wins over voicx.
    let dir2 = TempDir::new("cfgmig-both");
    for name in ["voicx", "noxa"] {
        fs::create_dir_all(dir2.path().join(name)).unwrap();
        fs::write(dir2.path().join(name).join("identity.json"), name).unwrap();
    }
    migrate_legacy_config(dir2.path()).unwrap();
    assert_eq!(
        fs::read_to_string(dir2.path().join("noxa/identity.json")).unwrap(),
        "noxa"
    );

    // Non-directory fails closed.
    for name in ["voicx", "noxa"] {
        let dir3 = TempDir::new("cfgmig-file");
        let p = dir3.path().join(name);
        fs::write(&p, "keep").unwrap();
        assert!(migrate_legacy_config(dir3.path()).is_err());
        assert_eq!(fs::read_to_string(&p).unwrap(), "keep");
    }
}

// --- Settings & Migration (`client/settings_test.go`) -------------------------

#[test]
fn settings_defaults_migrations_normalization_and_validation() {
    let def = default_settings();
    assert_eq!(def.settings_version, SETTINGS_VERSION);
    assert!(def.play_sounds);
    assert_eq!(def.theme, "midnight");
    assert_eq!(def.hotkey_ptt, "");
    assert_eq!(def.hotkey_mute, "");
    assert_eq!(def.hotkey_zen, "Ctrl+Shift+Z");
    assert_eq!(def.whisper_reply_hotkey, "Ctrl+R");
    assert_eq!(def.chat_undo_seconds, 0);
    assert_eq!(def.updates_check_interval_hours, 2);
    assert_eq!(def.event_sounds.len(), 35);
    assert!(validate_settings(&def).is_ok());

    // Pre-v1 migration restores play_sounds, auto_away_message, window_opacity,
    // unbinds legacy Space PTT, enables reconnect_on_loss, splits legacy event
    // sounds, upgrades sound pack, moves theme to midnight, clears undo=5.
    let mut old = default_settings();
    old.settings_version = 0;
    old.play_sounds = false;
    old.auto_away_message.clear();
    old.window_opacity = 0;
    old.chat_notification_level.clear();
    old.hotkey_ptt = "Space".to_string();
    old.reconnect_on_loss = false;
    old.sound_volume = 0;
    old.spoken_messages = true;
    old.sound_pack = "retro".to_string();
    old.event_sounds.insert("join".to_string(), false);
    old.event_sounds.insert("kick".to_string(), false);
    old.gaming_overlay_scale = 100;
    old.gaming_overlay_position = "top-right".to_string();
    old.theme = "dark".to_string();
    old.chat_undo_seconds = 5;

    let migrated = migrate_settings(old);
    assert_eq!(migrated.settings_version, SETTINGS_VERSION);
    assert!(migrated.play_sounds);
    assert_eq!(migrated.auto_away_message, "auto-away");
    assert_eq!(migrated.window_opacity, 100);
    assert_eq!(migrated.chat_notification_level, "all");
    assert_eq!(migrated.hotkey_ptt, "");
    assert!(migrated.reconnect_on_loss);
    assert!(!migrated.spoken_messages);
    assert_eq!(migrated.sound_pack, "noxa");
    assert_eq!(migrated.event_sounds.get("own_channel_join"), Some(&false));
    assert_eq!(migrated.event_sounds.get("ban"), Some(&false));
    assert_eq!(migrated.gaming_overlay_scale, 80);
    assert_eq!(migrated.gaming_overlay_position, "center-left");
    assert_eq!(migrated.theme, "midnight");
    assert_eq!(migrated.chat_undo_seconds, 0);

    // Clamping & presentation normalization.
    let mut wild = default_settings();
    wild.updates_check_interval_hours = 99;
    wild.gaming_overlay_scale = 10;
    wild.gaming_overlay_opacity = 999;
    wild.gaming_overlay_self_color = "bad".to_string();
    wild.gaming_overlay_blue_start = 100;
    wild.gaming_overlay_blue_end = 150;
    wild.sidebar_width = 999;
    wild.details_width = 0;
    wild.chat_max_lines = 5;
    wild.emoji_recents = vec![
        "a".into(),
        "a".into(),
        "".into(),
        "x".repeat(65),
        "b".into(),
    ];
    let norm = normalize_settings(wild);
    assert_eq!(norm.updates_check_interval_hours, 2);
    assert_eq!(norm.gaming_overlay_scale, 75);
    assert_eq!(norm.gaming_overlay_opacity, 100);
    assert_eq!(norm.gaming_overlay_self_color, "#43c798");
    assert_eq!(norm.gaming_overlay_blue_start, 180);
    assert_eq!(norm.gaming_overlay_blue_end, 200);
    assert_eq!(norm.sidebar_width, 560);
    assert_eq!(norm.details_width, 0);
    assert_eq!(norm.chat_max_lines, 10);
    assert_eq!(norm.emoji_recents, vec!["a", "b"]);
    assert_eq!(bounded_emoji_list(&["a".into(), "b".into()], 1), vec!["a"]);
    assert!(valid_overlay_color("#43C798"));
    assert!(!valid_overlay_color("43c798"));
    assert!(!valid_overlay_color("#+12345"));
    assert!(!valid_overlay_color("#-12345"));
    assert_eq!(overlay_blue_color(180), "#36e0e0");
    assert_eq!(overlay_blue_color(-1000), "#36ffe0");
    assert_eq!(overlay_blue_color(1000), "#3600e0");

    // Validation errors.
    let mut bad = default_settings();
    bad.volume = 201;
    assert_eq!(
        validate_settings(&bad).unwrap_err(),
        "volume must be 0..200"
    );
    bad.volume = 100;
    for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        bad.vad_threshold = non_finite;
        assert!(validate_settings(&bad).is_err(), "vad={non_finite}");
    }
    bad.vad_threshold = 50.0;
    bad.hotkey_ptt = "Hyper+X".to_string();
    assert!(
        validate_settings(&bad)
            .unwrap_err()
            .starts_with("ptt hotkey:")
    );

    // Camera background validation.
    assert!(validate_camera_background("").is_ok());
    assert!(validate_camera_background("data:image/gif;base64,AAAA").is_err());
    let valid_qr = safety_qr_image(
        "noxa-sn:v1:o:me:peer:0000000000000000000000000000000000000000000000000000000000000000",
    )
    .unwrap();
    assert!(validate_camera_background(&valid_qr).is_ok());

    // Auto-away UTF-8 boundary clamping.
    let multibyte = "ä".repeat(120); // 240 bytes
    let clamped = format_auto_away_message(&multibyte);
    assert!(clamped.len() <= 200);
    assert_eq!(clamped.len(), 200);
    assert_eq!(format_auto_away_message("   "), "auto-away");
}

#[test]
fn settings_store_roundtrip_mistyped_recovery_merge_conflicts_and_atomic_failure() {
    let dir = TempDir::new("settings");
    let path = dir.path().join("settings.json");

    // Mistyped field falls back to default while preserving valid fields.
    fs::write(
        &path,
        br#"{"volume":"loud","chat_max_lines":420,"event_sounds":{"dm":false}}"#,
    )
    .unwrap();
    let loaded = load_settings_at(&path);
    assert_eq!(loaded.volume, 100);
    assert_eq!(loaded.chat_max_lines, 420);
    assert_eq!(loaded.event_sounds.get("dm"), Some(&false));
    assert_eq!(loaded.event_sounds.get("mention"), Some(&true));

    // Corrupt file falls back to defaults.
    let corrupt = decode_settings_json(b"{broken");
    assert_eq!(corrupt, default_settings());

    // Atomic rename failure preserves existing file.
    save_settings_at(&path, &loaded).unwrap();
    let before = fs::read_to_string(&path).unwrap();
    let mut changed = loaded.clone();
    changed.volume = 55;
    let err = save_settings_at_with_rename(&path, &changed, |_, _| {
        Err(std::io::Error::other("injected rename error"))
    });
    assert!(err.is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), before);

    // Transactional SettingsStore: 3-way merge, Go-owned preservation, snooze, recents.
    let store = SettingsStore::open(&path);
    let draft_a = store.get_settings();
    let mut draft_b = store.get_settings();
    draft_b.volume = 80;
    store.save_settings(draft_b).unwrap();

    // Non-conflicting edit on draft_a succeeds and keeps draft_b's volume=80.
    let mut draft_a_ok = draft_a.clone();
    draft_a_ok.chat_max_lines = 500;
    store.save_settings(draft_a_ok).unwrap();
    let cur = store.get_settings();
    assert_eq!(cur.volume, 80);
    assert_eq!(cur.chat_max_lines, 500);

    // Conflicting edit on volume from stale draft_a is rejected.
    let mut draft_a_conflict = draft_a;
    draft_a_conflict.volume = 33;
    let err = store.save_settings(draft_a_conflict).unwrap_err();
    assert!(err.contains("settings changed elsewhere (volume)"), "{err}");

    // Snooze & recents are Go-owned and preserved across frontend saves.
    assert!(store.set_notification_snooze(15).is_err());
    let until = store.set_notification_snooze(30).unwrap();
    assert!(until > 0);
    store
        .record_recent_connection("one:12333", "Alice", "Public Alice")
        .unwrap();
    store
        .record_recent_connection("two:12333", "Bob", "")
        .unwrap();
    store
        .record_recent_connection("one:12333", "Alice", "")
        .unwrap();
    let snap = store.get_settings();
    assert_eq!(snap.recents.len(), 2);
    assert_eq!(snap.recents[0].addr, "one:12333");
    assert_eq!(snap.recents[0].display_name, "");

    let mut cur_for_go_owned = snap.clone();
    cur_for_go_owned.active_identity = "work".to_string();
    let merged = merge_go_owned(&cur_for_go_owned, default_settings());
    assert_eq!(merged.active_identity, "work");
    assert_eq!(merged.notification_snooze_until, until);
    assert_eq!(merged.recents.len(), 2);

    // Invalid baseline rejected.
    let mut bad_base = default_settings();
    bad_base.settings_base = "{bad".to_string();
    assert!(merge_settings_edit(&cur, bad_base).is_err());
}

// --- Bookmark Export (`client/bookmark_export_test.go`) -----------------------

#[test]
fn bookmark_export_strips_secrets_and_attaches_only_with_opt_in() {
    assert!(is_credential_key("password"));
    assert!(is_credential_key("server_password"));
    assert!(is_credential_key("apiKey"));
    assert!(is_credential_key("api_key"));
    assert!(is_credential_key("pw"));
    assert!(is_credential_key("spw"));
    assert!(!is_credential_key("color"));
    assert!(!is_credential_key("password123"));

    let input = r##"{"format":"noxa-bookmarks","version":1,"api_key":"top-secret","meta":{"token":"nested-secret","version":2},"bookmarks":[{"name":"Home","addr":"voice.example:12333","nickname":"dan","password":"hunter2","server_password":"x","token":"abc","nested":{"api_key":"k","color":"#fff"},"pw":"p","spw":"s"}]}"##;
    let raw = prepare_bookmark_export::<fn(&str, &str) -> Result<LoginPasswords, String>>(
        input,
        false,
        Some(|_, _| panic!("lookup must not run without opt-in")),
    )
    .unwrap();
    let text = String::from_utf8(raw).unwrap();
    for forbidden in [
        "hunter2",
        "top-secret",
        "nested-secret",
        "\"password\"",
        "server_password",
        "\"token\"",
        "api_key",
        "\"pw\"",
        "\"spw\"",
    ] {
        assert!(!text.contains(forbidden), "leaked {forbidden}:\n{text}");
    }
    assert!(text.contains("\"include_credentials\": false"));
    assert!(text.contains("#fff"));
    assert!(text.contains("\"version\": 2"));

    let input2 = r#"{"format":"noxa-bookmarks","version":1,"bookmarks":[{"name":"A","addr":"a.example","nickname":"dan"},{"name":"B","addr":"b.example","nickname":"dan"},{"name":"guest","addr":"c.example"}]}"#;
    let raw2 = prepare_bookmark_export(
        input2,
        true,
        Some(|addr: &str, _nick: &str| match addr {
            "a.example" => Ok(LoginPasswords {
                password: "acct".to_string(),
                server_password: "srv".to_string(),
            }),
            "b.example" => Err("store locked".to_string()),
            other => panic!("unexpected lookup for {other}"),
        }),
    )
    .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&raw2).unwrap();
    assert_eq!(v["include_credentials"], true);
    assert_eq!(v["bookmarks"][0]["password"], "acct");
    assert_eq!(v["bookmarks"][0]["server_password"], "srv");
    assert!(v["bookmarks"][1].get("password").is_none());
    assert!(v["bookmarks"][2].get("password").is_none());

    for bad in [
        "",
        "[]",
        "{",
        r#"{"bookmarks":"nope"}"#,
        &"{".repeat(MAX_BOOKMARK_EXPORT_BYTES + 1),
    ] {
        assert!(
            prepare_bookmark_export::<fn(&str, &str) -> Result<LoginPasswords, String>>(
                bad, false, None
            )
            .is_err()
        );
    }

    let exporter = BookmarkExporter::default();
    let valid_small = r#"{"bookmarks":[{"name":"A","addr":"a","nickname":"n","password":"p"}]}"#;
    assert_eq!(
        save_bookmark_export::<fn(&str, &str) -> Result<LoginPasswords, String>, _, _>(
            valid_small,
            false,
            None,
            |_| Ok(None),
            |_, _| Ok(()),
        ),
        BookmarkExportOutcome::Cancelled
    );
    let written = Mutex::new(Vec::new());
    let outcome = exporter.export::<fn(&str, &str) -> Result<LoginPasswords, String>, _, _>(
        valid_small,
        false,
        None,
        |default_name| {
            assert_eq!(default_name, "noxa-bookmarks.json");
            Ok(Some(PathBuf::from("out.json")))
        },
        |_, bytes| {
            *written.lock().unwrap() = bytes.to_vec();
            Ok(())
        },
    );
    assert_eq!(outcome, BookmarkExportOutcome::Saved);
    assert!(
        !String::from_utf8(written.into_inner().unwrap())
            .unwrap()
            .contains("\"p\"")
    );
}

// --- Login Passwords & Memory (`client/login_passwords_test.go`) --------------

#[test]
fn login_passwords_protection_scoping_and_forget_race() {
    let dir = TempDir::new("loginpw");
    let mock = MockProtector::new(true);
    let store = LoginPasswordStore::new(dir.path(), mock.clone());

    let first = LoginPasswords {
        password: "account-secret".to_string(),
        server_password: "server-secret".to_string(),
    };
    store.save("one:12333", "Alice", &first).unwrap();
    assert_eq!(store.load("one:12333", "Alice").unwrap(), first);
    assert_eq!(
        store.load("two:12333", "Alice").unwrap(),
        LoginPasswords::default()
    );
    assert_eq!(
        store.load("one:12333", "Bob").unwrap(),
        LoginPasswords::default()
    );

    // Swapped record file for different account fails scope verification.
    let raw = fs::read(store.path("one:12333", "Alice")).unwrap();
    fs::write(store.path("one:12333", "Bob"), &raw).unwrap();
    assert!(store.load("one:12333", "Bob").is_err());
    store.remove("one:12333", "Bob").unwrap();

    // Protection failure preserves previous record.
    mock.fail_protect.store(true, Ordering::Relaxed);
    assert!(
        store
            .save(
                "one:12333",
                "Alice",
                &LoginPasswords {
                    password: "new".to_string(),
                    server_password: String::new(),
                }
            )
            .is_err()
    );
    mock.fail_protect.store(false, Ordering::Relaxed);
    assert_eq!(store.load("one:12333", "Alice").unwrap(), first);

    // Unprotect failure never treats unreadable file as empty guest login.
    mock.fail_unprotect.store(true, Ordering::Relaxed);
    assert!(store.load("one:12333", "Alice").is_err());
    mock.fail_unprotect.store(false, Ordering::Relaxed);

    // Unavailable protector refuses plaintext fallback.
    let noop_store = LoginPasswordStore::new(dir.path(), Arc::new(NoopKeyProtector));
    assert!(noop_store.save("one:12333", "Alice", &first).is_err());

    // LoginCredentialManager: forget during connect suppresses post-connect save.
    let mgr = LoginCredentialManager::new(store);
    let status = mgr.status("one:12333", "Alice");
    assert!(status.supported && status.available && status.account_saved && status.server_saved);

    let prepared = mgr
        .prepare_login(LoginRequest {
            bookmark: String::new(),
            addr: "one:12333".to_string(),
            nickname: "Alice".to_string(),
            display_name: String::new(),
            password: String::new(),
            server_password: String::new(),
            remember_passwords: true,
            use_saved_account: true,
            use_saved_server: true,
        })
        .unwrap();
    assert_eq!(prepared.passwords, first);
    mgr.forget("one:12333", "Alice").unwrap();
    assert_eq!(mgr.commit_after_connect(&prepared), None);
    let after = mgr.status("one:12333", "Alice");
    assert!(!after.account_saved && !after.server_saved);

    assert_eq!(login_password_key("a", "b").len(), 64);
}

// --- Identity & Local Data (`client/identity*_test.go`) -----------------------

#[test]
fn identity_roundtrip_protection_pow_migration_and_manager_lifecycle() {
    let dir = TempDir::new("id");
    let mock = MockProtector::new(true);

    // Validate IDs cannot escape store.
    assert!(validate_identity_id("default").is_ok());
    assert!(validate_identity_id("work-2").is_ok());
    for bad in ["", "../escape", "a/b", "A", "has space", "foo.bar"] {
        assert!(validate_identity_id(bad).is_err(), "{bad}");
    }

    // Load or create with protection enabled.
    let id_path = dir.path().join("identities").join("default.json");
    let created = load_or_create_identity_at(&id_path, mock.as_ref(), true).unwrap();
    assert_eq!(created.protection, PROTECTION_DPAPI);
    let disk = fs::read_to_string(&id_path).unwrap();
    assert!(disk.contains(DPAPI_PREFIX));
    assert!(!disk.contains(&created.private_key));
    assert!(!disk.contains(&created.x25519_private));

    // Reload unlocks both keys identically.
    let reloaded = load_identity_at_strict(&id_path, mock.as_ref()).unwrap();
    assert_eq!(reloaded.private_key, created.private_key);
    assert_eq!(reloaded.x25519_private, created.x25519_private);
    assert_eq!(reloaded.unique_id().unwrap(), created.unique_id().unwrap());
    let (xp, xs) = reloaded.x25519().unwrap();
    assert_ne!(xp, [0u8; 32]);
    assert_ne!(xs, [0u8; 32]);

    // Unreadable protected file (another machine / NoopKeyProtector) fails closed.
    assert!(decode_identity(disk.as_bytes(), &NoopKeyProtector).is_err());

    // Export writes portable plaintext and stamps exported_at on live file.
    let export_path = dir.path().join("backup.json");
    export_identity_to(&export_path, &id_path, &reloaded, mock.as_ref(), true).unwrap();
    let exported = decode_identity(&fs::read(&export_path).unwrap(), &NoopKeyProtector).unwrap();
    assert_eq!(exported.protection, "");
    assert_eq!(exported.private_key, reloaded.private_key);
    assert!(exported.exported_at > 0);
    let stamped = load_identity_at_strict(&id_path, mock.as_ref()).unwrap();
    assert_eq!(stamped.exported_at, exported.exported_at);

    // Regeneration race: stale export stamp never overwrites newer key.
    let mut newer = Identity::generate("default").unwrap();
    save_identity_with_protection(&id_path, &mut newer, mock.as_ref(), true, true).unwrap();
    stamp_identity_exported(&id_path, &reloaded, 999, mock.as_ref(), true).unwrap();
    let after_race = load_identity_at_strict(&id_path, mock.as_ref()).unwrap();
    assert_eq!(after_race.unique_id().unwrap(), newer.unique_id().unwrap());
    assert_eq!(after_race.exported_at, 0);

    // Manager lifecycle: create, switch, rename, delete rules, reset, PoW, protection toggle.
    let mgr_dir = TempDir::new("idmgr");
    let mgr = IdentityManager::new(mgr_dir.path(), "", "off", Some(mock.clone()));
    let list = mgr.list_identities();
    assert_eq!(list.len(), 1);
    assert!(mgr.identity_backup_pending());

    let work_id = mgr.create_identity("Work").unwrap();
    assert_eq!(work_id, "work");
    assert_eq!(
        identity_id_from_name(&mgr.identities_dir(), "Work"),
        "work-2"
    );
    mgr.switch_identity(&work_id).unwrap();
    assert_eq!(mgr.active_identity_id(), "work");
    mgr.rename_identity(&work_id, "Office").unwrap();
    assert_eq!(
        mgr.list_identities()
            .iter()
            .find(|e| e.id == "work")
            .unwrap()
            .name,
        "Office"
    );

    // Unexported delete requires confirmation.
    assert!(mgr.delete_identity(&work_id, false).is_err());
    mgr.delete_identity(&work_id, true).unwrap();
    assert_eq!(mgr.list_identities().len(), 1);
    // Cannot delete last identity.
    assert!(mgr.delete_identity("default", true).is_err());

    // Apply protection auto -> off preserves keys.
    mgr.set_protection_mode("auto");
    mgr.apply_identity_protection().unwrap();
    assert_eq!(mgr.list_identities()[0].protection, PROTECTION_DPAPI);
    mgr.set_protection_mode("off");
    mgr.apply_identity_protection().unwrap();
    assert_eq!(mgr.list_identities()[0].protection, "plaintext");

    // Reset requires exact expected UID and preserves local name.
    let before_reset = mgr.list_identities()[0].clone();
    assert!(mgr.reset_identity("default", "wrong-uid").is_err());
    mgr.reset_identity("default", &before_reset.unique_id)
        .unwrap();
    let after_reset = mgr.list_identities()[0].clone();
    assert_ne!(after_reset.unique_id, before_reset.unique_id);
    assert_eq!(after_reset.name, before_reset.name);

    // PoW security level improvement.
    let res = mgr.improve_identity_level("default", 8, 5);
    assert!(res.error.is_empty(), "{}", res.error);
    assert!(res.level >= 8);
    let reloaded_pow =
        load_identity_at_strict(Path::new(&after_reset.path), mock.as_ref()).unwrap();
    assert_eq!(
        security_level(&reloaded_pow.public_key, reloaded_pow.security_counter),
        res.level
    );

    // Legacy migration copies root/identity.json -> identities/default.json without deleting legacy.
    let leg_dir = TempDir::new("idleg");
    let mut leg_id = Identity::generate("legacy").unwrap();
    let leg_path = leg_dir.path().join("identity.json");
    save_identity_with_protection(&leg_path, &mut leg_id, &NoopKeyProtector, false, false).unwrap();
    let (active, active_path) = resolve_active_in(
        leg_dir.path(),
        &leg_dir.path().join("identities"),
        "missing",
    );
    assert_eq!(active, "default");
    assert!(active_path.exists());
    assert!(leg_path.exists());
    migrate_legacy_identity(leg_dir.path(), &leg_dir.path().join("identities"));
}

#[test]
fn identity_local_data_tombstone_restore_conflict_and_sweep() {
    let dir = TempDir::new("localdata");
    let data_root = dir.path().join("data");
    let ids_dir = dir.path().join("identities");
    fs::create_dir_all(&ids_dir).unwrap();

    let mut id = Identity::generate("alice").unwrap();
    let id_file = ids_dir.join("alice.json");
    save_identity_with_protection(&id_file, &mut id, &NoopKeyProtector, false, false).unwrap();

    let fence = DeletionFence::new();
    assert!(!fence.is_deleted(&id.public_key));
    fence.mark_deleted(&id.public_key);
    assert!(fence.is_deleted(&id.public_key));
    fence.restore(&id.public_key);
    assert!(!fence.is_deleted(&id.public_key));

    let (x_pub, _) = id.x25519().unwrap();
    let ed_pub = noxa_auth::load_public_key(&id.public_key).unwrap();
    let scopes = collect_server_scopes(
        &[("voice.example:12333".to_string(), "aa:bb".to_string())],
        [],
        ["voice.example"],
    );
    let owner = hex::encode(local_server_owner(x_pub, "voice.example:12333", "aa:bb"));
    let layout = hex::encode(chat_tab_layout_name(x_pub, "voice.example:12333", "aa:bb"));
    let outbox_file = data_root.join("outbox").join(format!("{owner}.sealed"));
    let saved_file = data_root
        .join("saved-messages")
        .join(format!("{owner}.json"));
    let layout_file = data_root
        .join("chat-tab-layout")
        .join(format!("{layout}.sealed"));
    let pin_file = dm_pin_path_for(&data_root, &ed_pub, "voice.example:12333", "peer-uid");
    for p in [&outbox_file, &saved_file, &layout_file, &pin_file] {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, format!(r#"{{"owner":"{}"}}"#, dm_pin_owner_tag(&ed_pub))).unwrap();
    }
    assert_eq!(owned_dm_pins(&data_root, &ed_pub).len(), 1);

    let tomb_dir = tombstone_identity_local_data(
        &data_root,
        &data_root,
        &id,
        &scopes,
        &[],
        &["peer-uid".to_string()],
    )
    .unwrap()
    .expect("tombstone created");

    // All 4 files moved into tombstone (pin found twice moved once).
    assert!(
        !outbox_file.exists()
            && !saved_file.exists()
            && !layout_file.exists()
            && !pin_file.exists()
    );
    let manifest = read_local_tomb(&tomb_dir).unwrap();
    assert_eq!(manifest.entries.len(), 4);

    // Live identity + uncommitted tombstone -> sweep restores all files!
    let base = data_root.join("identity-deletion");
    assert!(sweep_identity_local_tombs(&base, &ids_dir));
    assert!(
        outbox_file.exists() && saved_file.exists() && layout_file.exists() && pin_file.exists()
    );
    assert!(local_tombs(&base, None).is_empty());

    // Recreate tombstone and simulate conflict on outbox_file.
    let tomb_dir2 = tombstone_identity_local_data(
        &data_root,
        &data_root,
        &id,
        &scopes,
        &[],
        &["peer-uid".to_string()],
    )
    .unwrap()
    .unwrap();
    fs::write(&outbox_file, "recreated").unwrap();
    restore_local_tomb(&tomb_dir2).unwrap();
    let tombs = local_tombs(&base, Some(&ratchet_store_key(&id.public_key)));
    assert_eq!(tombs.len(), 1);
    assert_eq!(tombs[0].marker, RATCHET_CONFLICT);

    // Delete identity file -> sweep erases conflict tombstone too.
    fs::remove_file(&id_file).unwrap();
    let (live, complete) = live_ratchet_keys(&ids_dir);
    assert!(complete && live.is_empty());
    assert!(sweep_identity_local_tombs(&base, &ids_dir));
    assert!(local_tombs(&base, None).is_empty());

    // Uncommitted tombstone + incomplete liveness refuses re-import.
    let stray = base.join(format!(
        "{}{}1",
        ratchet_store_key(&id.public_key),
        RATCHET_TOMBSTONE
    ));
    let mut lt = LocalTomb::new(&stray);
    let tmp_file = data_root.join("extra.tmp");
    fs::write(&tmp_file, "x").unwrap();
    lt.move_files("outbox", &[tmp_file]).unwrap();
    assert!(finish_identity_local_deletion(&base, &id.public_key, false).is_err());
    finish_identity_local_deletion(&base, &id.public_key, true).unwrap();
    assert!(local_tombs(&base, None).is_empty());

    // Explicit eraseCommittedTombstone renames to .erasing- and removes.
    let erasing_test = base.join(format!(
        "{}{}2",
        ratchet_store_key(&id.public_key),
        RATCHET_TOMBSTONE
    ));
    fs::create_dir_all(&erasing_test).unwrap();
    assert!(erase_committed_tombstone(&erasing_test));
    assert!(!erasing_test.exists());
    assert!(RATCHET_ERASING.starts_with('.'));
}

// --- Security Helpers (`external_url`, `download`, `log_redaction`, `logrotate`,
// `safety_qr`, `srv`, `hotkeyspec`, `lobby_privacy`, `display_name`,
// `spoken_names`, `positional`) ------------------------------------------------

#[test]
fn external_url_allowlist() {
    for (raw, want) in [
        (
            "https://example.com/a?b=c#d",
            Some("https://example.com/a?b=c#d"),
        ),
        ("HTTP://example.com", Some("http://example.com")),
        ("http://[::1]:8080/", Some("http://[::1]:8080/")),
        (
            "http://[fe80::1%25eth0]:8080/",
            Some("http://[fe80::1%25eth0]:8080/"),
        ),
        (
            "https://example.com/hello world?q=a b#frag \"x\"",
            Some("https://example.com/hello%20world?q=a b#frag%20%22x%22"),
        ),
        (
            "https://example.com/café?a=1#héllo",
            Some("https://example.com/caf%C3%A9?a=1#h%C3%A9llo"),
        ),
        (
            "https://example.com/%2Ffoo",
            Some("https://example.com/%2Ffoo"),
        ),
        (
            r#"https://example.com/a"b<c>d\e"#,
            Some("https://example.com/a%22b%3Cc%3Ed%5Ce"),
        ),
        ("https://   /path", None),
        (r"https://evil.com\@trusted.com", None),
        ("https://bad host.example/", None),
        ("https://example.com foo", None),
        ("https://example.com\"foo/", None),
        ("https://[not an ip]/", None),
        ("https://[notanip]/", None),
        ("https://user name@example.com/path", None),
        ("https://example.com/path#bad%ZZ", None),
        ("file:///C:/Windows/calc.exe", None),
        (r"\\host\share\x.exe", None),
        ("ms-settings:", None),
        ("javascript:alert(1)", None),
        ("https:///nohost", None),
        ("https:example.com", None),
        ("//example.com", None),
        ("https://example.com/\0", None),
        ("", None),
    ] {
        assert_eq!(external_url(raw).as_deref(), want, "raw={raw:?}");
    }
}

#[test]
fn download_destination_and_folder_history() {
    let dir = TempDir::new("dl");
    let reg = DownloadReservationRegistry::new();
    let target = dir.path().join("report.pdf");
    let guard = reg.reserve(&target).unwrap();
    assert!(reg.reserve(&target).is_err());
    // Completed filename ending in .vcxpart lives in the separate destination namespace.
    let vcxpart_dest = dir.path().join("report.pdf.vcxpart");
    let vcx_guard = reg.reserve(&vcxpart_dest).unwrap();
    drop(vcx_guard);
    // Reserving the dedicated partial path directly must collide with `target`.
    let part = partial_download_path(&target).unwrap();
    fs::create_dir_all(part.parent().unwrap()).unwrap();
    assert!(reg.reserve(&part).is_err());
    drop(guard);
    assert!(reg.reserve(&target).is_ok());

    let hist = DownloadHistory::new();
    for i in 0..120 {
        hist.remember(&i.to_string(), &dir.path().join(format!("f{i}.txt")));
    }
    assert_eq!(hist.len(), MAX_DOWNLOAD_HISTORY);
    assert!(hist.folder_for("0").is_none());
    assert_eq!(hist.folder_for("119").as_deref(), Some(dir.path()));
    assert!(hist.open_folder("unknown", |_| Ok(())).is_err());
    let mut revealed = None;
    hist.open_folder("119", |p| {
        revealed = Some(p.to_path_buf());
        Ok(())
    })
    .unwrap();
    assert_eq!(revealed.as_deref(), Some(dir.path()));
}

#[test]
fn log_redaction_and_daily_log_rotation() {
    let link = "https://chat.example.test/link#id=QmFzZTY0VXJsSWQ&k=c2VjcmV0c2VjcmV0c2VjcmV0c2VjcmV0c2VjcmV0c2VjcmV0";
    for (input, want) in [
        (
            format!("device link {link} created"),
            "device link https://chat.example.test/link#[redacted] created".to_string(),
        ),
        (
            "typed code 7KQ3-PX2M for the phone".to_string(),
            "typed code [redacted] for the phone".to_string(),
        ),
        (
            "resolution 2345-6789 stays".to_string(),
            "resolution 2345-6789 stays".to_string(),
        ),
        (
            r#"result {"link_id":"abc","secret":"c2Vj","code":"7KQ3-PX2M","qr":"data:image/png;base64,AAAA"}"#.to_string(),
            r#"result {"link_id":"abc","secret":"[redacted]","code":"[redacted]","qr":"[redacted]"}"#.to_string(),
        ),
        (
            "https://x.test/app/?token=abc123&page=2".to_string(),
            "https://x.test/app/?token=[redacted]&page=2".to_string(),
        ),
        (
            format!("img data:image/png;base64,{}", "Q".repeat(100)),
            "img data:image/png;base64,[redacted]".to_string(),
        ),
        (
            "avatar override upload failed: timeout".to_string(),
            "avatar override upload failed: timeout".to_string(),
        ),
    ] {
        assert_eq!(
            String::from_utf8(redact_log_secrets(input.as_bytes())).unwrap(),
            want
        );
    }

    assert!(is_rotated_log_name("client-20260801.log", "client", ".log"));
    assert!(is_rotated_log_name(
        "client-20260801-120000.log",
        "client",
        ".log"
    ));
    assert!(!is_rotated_log_name(
        "client-unrelated.log",
        "client",
        ".log"
    ));
    assert!(!is_rotated_log_name("a-b", "a", "-b"));

    let dir = TempDir::new("logrot");
    let clock = Arc::new(Mutex::new(
        OffsetDateTime::from_unix_timestamp(1_785_585_600).unwrap(), // 2026-08-01 12:00:00Z
    ));
    let clock_clone = Arc::clone(&clock);
    let mut writer = DailyLogWriter::with_clock(
        dir.path(),
        "client.log",
        Arc::new(move || *clock_clone.lock().unwrap()),
    )
    .unwrap();
    let secret_line = "pairing https://chat.example.test/link#id=abc&k=secret code 7KQ3-PX2M\n";
    assert_eq!(
        writer.write(secret_line.as_bytes()).unwrap(),
        secret_line.len()
    );

    // Advance one day -> rotates.
    *clock.lock().unwrap() += time::Duration::hours(24);
    writer.write_all(b"second\n").unwrap();

    let unrelated = dir.path().join("client-unrelated.log");
    fs::write(&unrelated, vec![b'z'; 32]).unwrap();
    let old = dir.path().join("client-20260701.log");
    fs::write(&old, vec![b'o'; 32]).unwrap();
    writer.configure_limits(16, 10 << 20);
    writer.set_since_prune(PRUNE_CHECK_BYTES - 1);
    writer.write_all(b"x").unwrap();
    writer.close().unwrap();

    assert!(!old.exists(), "oldest rotated log should be pruned");
    assert!(unrelated.exists(), "unrelated log must not be pruned");

    // Same-second size rotations preserve every segment.
    let dir2 = TempDir::new("logrot-seg");
    let fixed = OffsetDateTime::from_unix_timestamp(1_785_585_600).unwrap();
    let mut seg_writer =
        DailyLogWriter::with_clock(dir2.path(), "chat.log", Arc::new(move || fixed)).unwrap();
    seg_writer.configure_limits(50 << 20, 8);
    for i in 0..5 {
        seg_writer
            .write_all(format!("segment-{i}\n").as_bytes())
            .unwrap();
    }
    seg_writer.close().unwrap();
    let rotated_count = fs::read_dir(dir2.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("chat-"))
        .count();
    assert_eq!(rotated_count, 4);

    // A file that another program holds cannot be renamed; logging goes on.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let held_dir = TempDir::new("logheld");
        let mut held =
            DailyLogWriter::with_clock(held_dir.path(), "client.log", Arc::new(move || fixed))
                .unwrap();
        held.configure_limits(50 << 20, 4);
        held.write_all(b"first\n").unwrap();
        const SHARE_READ_WRITE_BUT_NOT_DELETE: u32 = 3;
        let _viewer = fs::OpenOptions::new()
            .read(true)
            .share_mode(SHARE_READ_WRITE_BUT_NOT_DELETE)
            .open(held_dir.path().join("client.log"))
            .unwrap();
        held.write_all(b"second\n").unwrap();
        held.close().unwrap();
        assert_eq!(
            fs::read_to_string(held_dir.path().join("client.log")).unwrap(),
            "first\nsecond\n"
        );
    }

    // DailyLogCache reuses writer and clears on close_all.
    let cache = DailyLogCache::new();
    let dir3 = TempDir::new("logcache");
    cache.append(dir3.path(), "chat.log", "one\n");
    cache.append(dir3.path(), "chat.log", "two\n");
    assert_eq!(cache.len(), 1);
    cache.close_all();
    assert!(cache.is_empty());
    assert_eq!(
        fs::read_to_string(dir3.path().join("chat.log")).unwrap(),
        "one\ntwo\n"
    );
}

#[test]
fn safety_qr_payload_digest_and_png_rendering() {
    let digest = Sha256::digest(b"pair");
    let got = safety_qr_payload(SAFETY_QR_SCHEME_PAIRWISE, "me+/=", "peer_-", &digest).unwrap();
    assert_eq!(
        got,
        format!("noxa-sn:v1:o:me+/=:peer_-:{}", hex::encode(digest))
    );

    assert!(safety_qr_payload("f", "me", "peer", &[0u8; 32]).is_err());
    assert!(safety_qr_payload(SAFETY_QR_SCHEME_PAIRWISE, "me:x", "peer", &[0u8; 32]).is_err());
    assert!(safety_qr_payload(SAFETY_QR_SCHEME_PAIRWISE, "me", "peer", &[0u8; 16]).is_err());

    let mut a = [0u8; 32];
    let mut b = [0u8; 32];
    for i in 0..32 {
        a[i] = (i + 1) as u8;
        b[i] = (255 - i) as u8;
    }
    let want = "e200abab4ea245b1e2afa3bdc19ebcddc989198272cf2106175570f259e85684";
    assert_eq!(
        hex::encode(safety_account_digest("alice+/=", &a, "Bob_-", &b)),
        want
    );
    assert_eq!(
        hex::encode(safety_account_digest("Bob_-", &b, "alice+/=", &a)),
        want
    );

    // The same file as in mobile/unit/safety-qr.test.mjs.
    let vector = include_str!("../../../../shared/safety-number-vector.json");
    let vector: serde_json::Value = serde_json::from_str(vector).unwrap();
    let text = |value: &serde_json::Value| value.as_str().unwrap().to_owned();
    let hash =
        |key: &serde_json::Value| hex::encode(Sha256::digest(hex::decode(text(key)).unwrap()));
    let (alice, bob) = (&vector["alice"], &vector["bob"]);
    let (alice_uid, bob_uid) = (text(&alice["unique_id"]), text(&bob["unique_id"]));
    let (alice, bob) = (hash(&alice["signing_key"]), hash(&bob["signing_key"]));
    let shown = safety_number(&alice_uid, &alice, &bob_uid, &bob).unwrap();
    assert_eq!(shown.0, text(&vector["number"]));
    assert_eq!(hex::encode(shown.1), text(&vector["digest"]));
    assert_eq!(
        safety_number(&bob_uid, &bob, &alice_uid, &alice),
        Some(shown)
    );
    let foreign = hash(&vector["foreign_signing_key"]);
    let fooled = safety_number(&alice_uid, &alice, &bob_uid, &foreign).unwrap();
    assert_eq!(fooled.0, text(&vector["foreign_number"]));
    assert_eq!(safety_number(&alice_uid, &alice, &bob_uid, ""), None);
    for (key, number) in [
        (&vector["bob"]["signing_key"], "bob_device_number"),
        (&vector["foreign_signing_key"], "foreign_device_number"),
    ] {
        let key: [u8; 32] = hex::decode(text(key)).unwrap().try_into().unwrap();
        assert_eq!(device_number(&key), text(&vector[number]));
    }
    assert_eq!(safety_number(&alice_uid, &alice, "a|b", &bob), None);

    let url = safety_qr_image(&format!("noxa-sn:v1:k:me:peer:{}", "ab".repeat(32))).unwrap();
    let b64 = url.strip_prefix("data:image/png;base64,").unwrap();
    let png = BASE64_STD.decode(b64).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
}

#[test]
fn srv_and_hotkeyspec_and_session_helpers() {
    // SRV
    assert_eq!(
        server_address("voice.example").unwrap(),
        (
            "voice.example:12333".to_string(),
            "voice.example".to_string()
        )
    );
    assert_eq!(
        canonical_server_destination("Voice.Example.").unwrap(),
        "voice.example:12333"
    );
    assert_eq!(
        server_address("fe80::1%eth0").unwrap(),
        ("[fe80::1%eth0]:12333".to_string(), String::new())
    );
    let (addrs, trust) = resolve_server_addresses("voice.example", |svc, proto, host| {
        assert_eq!((svc, proto, host), ("noxa", "tcp", "voice.example"));
        Ok(vec![
            Some(SrvRecord {
                target: "first.example.".to_string(),
                port: 23456,
                priority: 0,
                weight: 0,
            }),
            Some(SrvRecord {
                target: "backup.example.".to_string(),
                port: 34567,
                priority: 10,
                weight: 0,
            }),
        ])
    })
    .unwrap();
    assert_eq!(addrs, vec!["first.example:23456", "backup.example:34567"]);
    assert_eq!(trust, "voice.example:12333");

    let (nx_addrs, nx_trust) =
        resolve_server_addresses("voice.example", |_, _, _| Err(SrvLookupError::NotFound)).unwrap();
    assert_eq!(nx_addrs, vec!["voice.example:12333"]);
    assert_eq!(nx_trust, "voice.example:12333");

    assert!(
        resolve_server_addresses("voice.example", |_, _, _| {
            Ok(vec![Some(SrvRecord {
                target: ".".to_string(),
                port: 0,
                priority: 0,
                weight: 0,
            })])
        })
        .is_err()
    );
    for bad_target in ["..", "bad host.example.", "bad\nhost.example."] {
        assert!(
            resolve_server_addresses("voice.example", |_, _, _| {
                Ok(vec![Some(SrvRecord {
                    target: bad_target.to_string(),
                    port: 12333,
                    priority: 0,
                    weight: 0,
                })])
            })
            .is_err(),
            "target={bad_target:?}"
        );
    }

    // Hotkeys
    let parsed = parse_hotkey_spec("Ctrl+M").unwrap();
    assert_eq!(parsed.modifiers, vec![Modifier::Ctrl]);
    assert_eq!(parsed.key, Key::Letter('M'));
    assert!(validate_hotkey_spec("").is_ok());
    assert!(validate_hotkey_spec("Ctrl+Shift+F24").is_ok());
    assert!(validate_hotkey_spec("Ctrl+Banana").is_err());
    assert!(parse_hotkey_spec_posix("Backquote").is_err());
    assert_eq!(
        parse_hotkey_spec_windows("Backquote").unwrap().key,
        Key::PhysicalScan(0x29)
    );
    assert_eq!(
        parse_hotkey_spec_windows("Minus").unwrap().key,
        Key::PhysicalScan(0x0C)
    );
    assert_eq!(
        validate_hotkey_spec("Backquote").is_ok(),
        cfg!(target_os = "windows")
    );
    assert_eq!(
        scanned_character_key((1 << 8) | 0x31),
        Some((vec![Modifier::Shift], Key::VirtualKey(0x31)))
    );
    assert_eq!(scanned_character_key(0xFFFF), None);

    // Lobby privacy
    assert!(check_lobby_privacy_precondition(true, false, false, true).is_err());
    assert!(!check_lobby_privacy_precondition(true, true, true, true).unwrap());
    assert!(check_lobby_privacy_precondition(true, true, false, true).unwrap());
    let req = build_lobby_privacy_request(true);
    assert!(req.ack_requested && req.privacy_only && req.hide_lobby_presence == Some(true));
    assert!(
        validate_lobby_privacy_ack(
            "self",
            true,
            &StatusSaved {
                client_id: "self".to_string(),
                hide_lobby_presence: Some(true),
                ..Default::default()
            }
        )
        .is_ok()
    );
    assert!(
        validate_lobby_privacy_ack(
            "self",
            true,
            &StatusSaved {
                client_id: "self".to_string(),
                hide_lobby_presence: None,
                ..Default::default()
            }
        )
        .is_err()
    );

    // Display name
    let dn_req = prepare_display_name_request(" Daniel ").unwrap();
    assert_eq!(dn_req.nickname, "Daniel");
    assert!(
        validate_display_name_ack(
            "self",
            "Daniel",
            &DisplayNameSaved {
                client_id: "self".to_string(),
                nickname: "Daniel".to_string(),
            }
        )
        .is_ok()
    );
    assert!(
        validate_display_name_ack(
            "self",
            "Daniel",
            &DisplayNameSaved {
                client_id: "other".to_string(),
                nickname: "Daniel".to_string(),
            }
        )
        .is_err()
    );

    // Spoken names
    assert!(validate_spoken_name_language("de").is_ok());
    assert!(validate_spoken_name_language("fr").is_err());
    let valid_clip = SpokenNameData {
        client_id: "c7".to_string(),
        language: "de".to_string(),
        nickname: "Joshi".to_string(),
        key: "a".repeat(64),
        data_base64: BASE64_STD.encode(b"RIFF....WAVE"),
        pending: false,
    };
    assert!(validate_spoken_name_response("c7", "de", valid_clip.clone()).is_ok());
    let mut bad_clip = valid_clip.clone();
    bad_clip.data_base64 = BASE64_STD.encode(b"<html>");
    assert!(validate_spoken_name_response("c7", "de", bad_clip).is_err());
    let mut oversized_clip = valid_clip;
    oversized_clip.data_base64 = "A"
        .repeat(noxa_client::security::session_helpers::MAX_SPOKEN_NAME_BYTES.div_ceil(3) * 4 + 4);
    assert!(validate_spoken_name_response("c7", "de", oversized_clip).is_err());
    let pending = validate_spoken_name_response(
        "c7",
        "de",
        SpokenNameData {
            client_id: "c7".to_string(),
            language: "de".to_string(),
            nickname: "Joshi".to_string(),
            key: "ignored".to_string(),
            data_base64: "ignored".to_string(),
            pending: true,
        },
    )
    .unwrap();
    assert!(pending.pending && pending.data_base64.is_empty());

    // Positional audio
    let pdir = TempDir::new("pos");
    let settings_file = pdir.path().join("settings.json");
    let pos_path = positional_input_path(&settings_file).unwrap();
    fs::create_dir_all(pos_path.parent().unwrap()).unwrap();
    fs::write(
        &pos_path,
        r#"{"x":3,"y":1,"z":-2,"context":"test-map","forward":[0,0,-1],"up":[0,1,0]}"#,
    )
    .unwrap();
    let now = SystemTime::now();
    assert!(read_positional_input(false, Some(&pos_path), now).is_err());
    let got: PositionalInput = read_positional_input(true, Some(&pos_path), now).unwrap();
    assert_eq!(got.position.x, 3.0);
    assert_eq!(got.position.context, "test-map");
    assert!(read_positional_input(true, Some(&pos_path), now + Duration::from_secs(5)).is_err());
    assert!(
        validate_publish_position(
            true,
            &PositionUpdate {
                channel_id: 1,
                x: 1.0,
                y: 2.0,
                z: 3.0,
                context: "m".to_string(),
            }
        )
        .is_ok()
    );
    assert!(validate_publish_position(false, &PositionUpdate::default()).is_err());
    let _ = (
        Bookmark::default(),
        BTreeMap::<String, String>::new(),
        UNIX_EPOCH,
    );
}

#[test]
fn delete_identity_erases_local_data_and_reimport_stays_empty() {
    let dir = TempDir::new("id-delete-local");
    let root = dir.path();
    let mock = MockProtector::new(true);

    // Pin a server in known_servers.json so IdentityManager discovers it too.
    let ks = KnownServers::load_at(root.join("known_servers.json"));
    ks.trust("noxa.example:7700", "aa11").unwrap();

    let mgr = IdentityManager::new(root, "", "off", Some(mock.clone()));
    let initial = mgr.list_identities();
    assert_eq!(initial.len(), 1);
    let other_id = mgr.create_identity("Other").unwrap();

    let mine_path = mgr.identities_dir().join("default.json");
    let other_path = mgr.identities_dir().join(format!("{other_id}.json"));
    let mine = load_identity_at_strict(&mine_path, mock.as_ref()).unwrap();
    let theirs = load_identity_at_strict(&other_path, mock.as_ref()).unwrap();

    let create_local_files = |id: &Identity| -> (Vec<PathBuf>, PathBuf) {
        let (x_pub, _) = id.x25519().unwrap();
        let ed_pub = noxa_auth::load_public_key(&id.public_key).unwrap();
        let owner = hex::encode(local_server_owner(x_pub, "noxa.example:7700", "aa11"));
        let layout = hex::encode(chat_tab_layout_name(x_pub, "noxa.example:7700", "aa11"));
        let dm_log = root.join("dmhistory").join(format!("{owner}.vcxdm"));
        let outbox = root.join("outbox").join(format!("{owner}.sealed"));
        let saved = root.join("saved-messages").join(format!("{owner}.json"));
        let tab = root
            .join("chat-tab-layout")
            .join(format!("{layout}.sealed"));
        let pin = dm_pin_path_for(root, &ed_pub, "noxa.example:7700", "peer-a");
        let all = vec![dm_log.clone(), outbox, saved, tab, pin];
        for p in &all {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, format!(r#"{{"owner":"{}"}}"#, dm_pin_owner_tag(&ed_pub))).unwrap();
        }
        (all, dm_log)
    };

    let (mine_files, mine_dm) = create_local_files(&mine);
    let (their_files, _) = create_local_files(&theirs);

    // Delete `default`: erases its local data, leaves `other`'s intact, sets deletion fence.
    mgr.delete_identity_with_local_data("default", true, &[], &[mine_dm], &["peer-a".to_string()])
        .unwrap();
    for p in &mine_files {
        assert!(
            !p.exists(),
            "deleted identity file must be gone: {}",
            p.display()
        );
    }
    for p in &their_files {
        assert!(
            p.exists(),
            "other identity file must survive: {}",
            p.display()
        );
    }
    assert!(local_tombs(&mgr.local_deletion_base(), None).is_empty());
    assert!(mgr.deletion_fence().is_deleted(&mine.public_key));

    // Simulate a crash-after-commit leftover tombstone for `mine` before re-import.
    let leftover = mgr.local_deletion_base().join(format!(
        "{}{}leftover",
        ratchet_store_key(&mine.public_key),
        RATCHET_TOMBSTONE
    ));
    fs::create_dir_all(&leftover).unwrap();

    // Corrupting another identity file makes liveness incomplete -> re-import must refuse.
    let corrupt_path = mgr.identities_dir().join("corrupt.json");
    fs::write(&corrupt_path, b"{broken").unwrap();
    assert!(
        mgr.adopt_imported_identity(mine.clone(), "default.json")
            .is_err()
    );
    assert!(
        leftover.exists(),
        "tombstone must be preserved when liveness is incomplete"
    );
    fs::remove_file(&corrupt_path).unwrap();

    // With complete liveness, re-importing `mine` finishes/erases the leftover tombstone
    // and lifts the fence without resurrecting old local data.
    let reimported_id = mgr
        .adopt_imported_identity(mine.clone(), "default.json")
        .unwrap();
    assert!(!reimported_id.is_empty());
    assert!(
        !leftover.exists(),
        "re-import must erase leftover tombstone"
    );
    assert!(!mgr.deletion_fence().is_deleted(&mine.public_key));
    for p in &mine_files {
        assert!(
            !p.exists(),
            "re-import must not resurrect deleted local data: {}",
            p.display()
        );
    }
    for p in &their_files {
        assert!(
            p.exists(),
            "other identity data must remain intact: {}",
            p.display()
        );
    }
}

#[test]
fn tombstone_rejects_relative_paths_rolls_back_and_skips_pin_symlinks() {
    let dir = TempDir::new("tomb-safety");
    let root = dir.path();

    // 1. LocalTomb::move_files rejects relative paths before moving anything.
    let abs_file = root.join("keep.sealed");
    fs::write(&abs_file, b"important").unwrap();
    let tomb_dir = root.join("identity-deletion").join("key.deleted-rel");
    let mut tomb = LocalTomb::new(&tomb_dir);
    let err = tomb
        .move_files(
            "outbox",
            &[abs_file.clone(), PathBuf::from("relative.sealed")],
        )
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        abs_file.exists(),
        "existing absolute file must not be moved on validation error"
    );
    assert!(!tomb_dir.exists());

    // 2. Partial failure in tombstone_identity_local_data rolls back earlier batches.
    let id = Identity::generate("partial").unwrap();
    let dm_log = root.join("dmhistory").join("chat.vcxdm");
    fs::create_dir_all(dm_log.parent().unwrap()).unwrap();
    fs::write(&dm_log, b"history").unwrap();
    let relative_pin_root = PathBuf::from("relative-pin-root");
    let scopes = vec![ServerScope {
        canonical: "noxa.example:7700".to_string(),
        fingerprint: "aa11".to_string(),
    }];
    let err = tombstone_identity_local_data(
        root,
        &relative_pin_root,
        &id,
        &scopes,
        std::slice::from_ref(&dm_log),
        &["peer-a".to_string()],
    )
    .unwrap_err();
    assert_eq!(
        err.tomb_dir, None,
        "rollback should leave no stranded tombstone"
    );
    assert!(
        dm_log.exists(),
        "dm_log moved in step 1 must be restored on step 2 failure"
    );
    assert!(local_tombs(&root.join("identity-deletion"), None).is_empty());

    // 3. owned_dm_pins ignores symlinks inside dm-identities/ (Unix).
    #[cfg(unix)]
    {
        let ed_pub = noxa_auth::load_public_key(&id.public_key).unwrap();
        let outside = root.join("outside-secret.json");
        fs::write(
            &outside,
            format!(r#"{{"owner":"{}"}}"#, dm_pin_owner_tag(&ed_pub)),
        )
        .unwrap();
        let pins_dir = root.join("dm-identities");
        fs::create_dir_all(&pins_dir).unwrap();
        std::os::unix::fs::symlink(&outside, pins_dir.join("escape.json")).unwrap();
        assert!(
            owned_dm_pins(root, &ed_pub).is_empty(),
            "symlinks inside dm-identities/ must never be followed"
        );
    }

    // 4. live_ratchet_keys marks complete=false when an identity file is corrupt.
    let ids_dir = root.join("identities");
    fs::create_dir_all(&ids_dir).unwrap();
    fs::write(ids_dir.join("broken.json"), b"{not-json").unwrap();
    let (keys, complete) = live_ratchet_keys(&ids_dir);
    assert!(keys.is_empty());
    assert!(!complete);
}

#[test]
fn stamp_identity_exported_serialized_against_concurrent_reset_and_delete() {
    let dir = TempDir::new("id-stamp-race");
    let mock = MockProtector::new(true);
    let mgr = Arc::new(IdentityManager::new(
        dir.path(),
        "",
        "off",
        Some(mock.clone()),
    ));
    let _ = mgr.list_identities();

    // Race stamp_identity_exported against reset_identity across iterations.
    for round in 0..8 {
        let path = mgr.identities_dir().join("default.json");
        let before = load_identity_at_strict(&path, mock.as_ref()).unwrap();
        let old_uid = before.unique_id().unwrap();

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let m1 = Arc::clone(&mgr);
        let b1 = Arc::clone(&barrier);
        let p1 = path.clone();
        let exp1 = before.clone();
        let t_stamp = std::thread::spawn(move || {
            b1.wait();
            let _ = m1.stamp_identity_exported(&p1, &exp1, 1_700_000_000 + round);
        });

        let m2 = Arc::clone(&mgr);
        let b2 = Arc::clone(&barrier);
        let uid2 = old_uid.clone();
        let t_reset = std::thread::spawn(move || {
            b2.wait();
            m2.reset_identity("default", &uid2).unwrap();
        });

        t_stamp.join().unwrap();
        t_reset.join().unwrap();

        let after = load_identity_at_strict(&path, mock.as_ref()).unwrap();
        assert_ne!(
            after.unique_id().unwrap(),
            old_uid,
            "stale export stamp must never overwrite reset key"
        );
        assert_eq!(
            after.exported_at, 0,
            "stale export stamp must never mark the replacement key as exported"
        );
    }

    // Race stamp_identity_exported against delete_identity: deleted file must never be recreated.
    for round in 0..8 {
        let name = format!("Temp{round}");
        let id_stem = mgr.create_identity(&name).unwrap();
        let path = mgr.identities_dir().join(format!("{id_stem}.json"));
        let loaded = load_identity_at_strict(&path, mock.as_ref()).unwrap();

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let m1 = Arc::clone(&mgr);
        let b1 = Arc::clone(&barrier);
        let p1 = path.clone();
        let exp1 = loaded.clone();
        let t_stamp = std::thread::spawn(move || {
            b1.wait();
            let _ = m1.stamp_identity_exported(&p1, &exp1, 1_700_000_100 + round);
        });

        let m2 = Arc::clone(&mgr);
        let b2 = Arc::clone(&barrier);
        let stem2 = id_stem.clone();
        let t_delete = std::thread::spawn(move || {
            b2.wait();
            m2.delete_identity(&stem2, true).unwrap();
        });

        t_stamp.join().unwrap();
        t_delete.join().unwrap();

        assert!(
            !path.exists(),
            "stale export stamp must never recreate a deleted identity file"
        );
    }
}

#[test]
fn secret_types_redact_debug_output() {
    let id = Identity::generate("debug-test").unwrap();
    let id_dbg = format!("{id:?}");
    assert!(id_dbg.contains("[REDACTED]"));
    assert!(!id_dbg.contains(&id.private_key));
    assert!(!id_dbg.contains(&id.x25519_private));

    let pw = LoginPasswords {
        password: "super-secret-account-pw".to_string(),
        server_password: "super-secret-server-pw".to_string(),
    };
    let pw_dbg = format!("{pw:?}");
    assert!(pw_dbg.contains("[REDACTED]"));
    assert!(!pw_dbg.contains("super-secret-account-pw"));
    assert!(!pw_dbg.contains("super-secret-server-pw"));

    let req = LoginRequest {
        bookmark: String::new(),
        addr: "voice.example:12333".to_string(),
        nickname: "alice".to_string(),
        display_name: String::new(),
        password: "req-account-secret".to_string(),
        server_password: "req-server-secret".to_string(),
        remember_passwords: false,
        use_saved_account: false,
        use_saved_server: false,
    };
    let req_dbg = format!("{req:?}");
    assert!(req_dbg.contains("[REDACTED]"));
    assert!(!req_dbg.contains("req-account-secret"));
    assert!(!req_dbg.contains("req-server-secret"));

    let dir = TempDir::new("dbg-prepared");
    let store = LoginPasswordStore::new(dir.path(), MockProtector::new(true));
    let mgr = LoginCredentialManager::new(store);
    let prepared = mgr.prepare_login(req).unwrap();
    let prep_dbg = format!("{prepared:?}");
    assert!(prep_dbg.contains("[REDACTED]"));
    assert!(!prep_dbg.contains("req-account-secret"));
    assert!(!prep_dbg.contains("req-server-secret"));
}

#[test]
fn coderabbit_wave7a_regressions_identities_log_redaction_and_hue() {
    // 1. overlay_blue_color handles i32::MIN without overflow.
    assert_eq!(overlay_blue_color(i32::MIN), "#36ffe0");

    // 2. list_identities updates active_identity_id() to the resolved identity.
    let dir = TempDir::new("id-active-sync");
    let mgr = IdentityManager::new(dir.path(), "", "off", Some(MockProtector::new(false)));
    assert_eq!(mgr.active_identity_id(), "");
    let rows = mgr.list_identities();
    assert_eq!(rows.len(), 1);
    assert_eq!(mgr.active_identity_id(), rows[0].id);

    // 3. Concurrent create_identity across two separate IdentityManager instances
    //    produces distinct files instead of overwriting the same stem.
    let dir2 = TempDir::new("id-concurrent-create");
    let d1 = dir2.path().to_path_buf();
    let d2 = dir2.path().to_path_buf();
    let t1 = std::thread::spawn(move || {
        let m = IdentityManager::new(&d1, "", "off", Some(MockProtector::new(false)));
        m.create_identity("Work").unwrap()
    });
    let t2 = std::thread::spawn(move || {
        let m = IdentityManager::new(&d2, "", "off", Some(MockProtector::new(false)));
        m.create_identity("Work").unwrap()
    });
    let s1 = t1.join().unwrap();
    let s2 = t2.join().unwrap();
    assert_ne!(
        s1, s2,
        "concurrent create_identity across managers must allocate distinct stems"
    );

    // 4. DailyLogWriter redacts secrets split across two Write::write calls.
    let log_dir = TempDir::new("log-split-redact");
    let fixed = OffsetDateTime::from_unix_timestamp(1_785_585_600).unwrap();
    let mut writer =
        DailyLogWriter::with_clock(log_dir.path(), "split.log", Arc::new(move || fixed)).unwrap();
    writer.write_all(b"GET /app?token=").unwrap();
    writer.write_all(b"opaque_secret_value\n").unwrap();
    writer.close().unwrap();
    let persisted = fs::read_to_string(log_dir.path().join("split.log")).unwrap();
    assert!(
        !persisted.contains("opaque_secret_value"),
        "secret split across write boundaries leaked: {persisted}"
    );
    assert!(persisted.contains("?token=[redacted]"));

    // 5. Repeated http:// tokens without /link# scan in linear time.
    let spam = "http://".repeat(10_000);
    let out = redact_log_secrets(spam.as_bytes());
    assert_eq!(out, spam.as_bytes());
}

#[test]
fn migrate_legacy_identity_checked_never_overwrites_or_swallows_dir_errors() {
    let dir = TempDir::new("id-migrate-checked");
    let ids_dir = dir.path().join("identities");
    fs::create_dir_all(&ids_dir).unwrap();

    let legacy_id = Identity::generate("legacy").unwrap();
    let newer_id = Identity::generate("newer").unwrap();
    let legacy_raw = serde_json::to_vec_pretty(&legacy_id).unwrap();
    let newer_raw = serde_json::to_vec_pretty(&newer_id).unwrap();
    fs::write(dir.path().join("identity.json"), &legacy_raw).unwrap();
    let default_path = ids_dir.join("default.json");
    fs::write(&default_path, &newer_raw).unwrap();

    // Existing default.json must remain intact.
    migrate_legacy_identity_checked(dir.path(), &ids_dir).unwrap();
    assert_eq!(fs::read(&default_path).unwrap(), newer_raw);

    // Non-NotFound directory errors (e.g. ENOTDIR when identities path is a file)
    // must propagate rather than being swallowed as an empty store.
    let bad_dir = TempDir::new("id-migrate-enotdir");
    fs::write(bad_dir.path().join("identity.json"), &legacy_raw).unwrap();
    let not_a_dir = bad_dir.path().join("identities");
    fs::write(&not_a_dir, b"not a directory").unwrap();
    let err_notdir = migrate_legacy_identity_checked(bad_dir.path(), &not_a_dir)
        .expect_err("non-directory identities path must propagate error");
    assert!(
        err_notdir.contains("reading identities directory"),
        "err={err_notdir}"
    );

    // On Unix, a write/traverse-only identities/ dir (0300) cannot be enumerated:
    // migration must propagate the directory-access error instead of treating the
    // store as empty and overwriting default.json.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Skip permission assertion only when running as root (UID 0 bypasses 0300).
        let is_root = fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("Uid:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .map(|u| u == "0")
            })
            .unwrap_or(false);
        if !is_root {
            fs::set_permissions(&ids_dir, fs::Permissions::from_mode(0o300)).unwrap();
            let err = migrate_legacy_identity_checked(dir.path(), &ids_dir)
                .expect_err("0300 directory enumeration error must propagate");
            assert!(err.contains("reading identities directory"), "err={err}");
            fs::set_permissions(&ids_dir, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(
                fs::read(&default_path).unwrap(),
                newer_raw,
                "newer default.json must not be overwritten by legacy copy"
            );
        }
    }
}
