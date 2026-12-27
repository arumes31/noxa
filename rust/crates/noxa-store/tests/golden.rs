use std::fs;
use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer as _, SigningKey};
use noxa_netproto::device_approval_transcript;
use noxa_olmdir::{RESET_VERSION, Reset as OlmReset};
use noxa_store::{
    AUDIT_DETAIL_VERSION, AUDIT_PARTITION_MONTHS_AHEAD, DEFAULT_OLM_PENDING_ACCOUNT_BYTES,
    DEFAULT_OLM_PENDING_ACCOUNT_CONTROL_BYTES, DEFAULT_OLM_PENDING_DEVICE_BYTES,
    DEFAULT_OLM_PENDING_DEVICE_COPIES, DEFAULT_OLM_PENDING_GLOBAL_BYTES,
    DEFAULT_OLM_PENDING_SENDER_BYTES, DEFAULT_OLM_PENDING_SENDER_CONTROL_BYTES,
    DEVICE_KIND_DESKTOP, DEVICE_KIND_WEB, DEVICE_REVOKED_BY_ADMIN_RESET,
    DEVICE_REVOKED_BY_INTEGRATION, DEVICE_REVOKED_BY_USER, DEVICE_REVOKED_IDLE, Device,
    ERR_CHANNEL_INVITE_UNAVAILABLE, ERR_CHAT_EDIT_CONFLICT, ERR_COMPLAINT_LIMIT,
    ERR_DEVICE_KEY_IN_USE, ERR_DEVICE_LIMIT, ERR_DEVICE_NOT_FOUND, ERR_FILE_EXISTS,
    ERR_FILE_NOT_FOUND, ERR_FRESH_DATABASE_REQUIRED, ERR_HISTORY_LIMIT, ERR_NO_PII,
    ERR_NO_PREKEY_BUNDLE, ERR_OLM_ACCOUNT_CHANGED, ERR_OLM_AUTHORITY, ERR_OLM_CONFLICT,
    ERR_OLM_EXHAUSTED, ERR_OLM_INCOMPLETE, ERR_OLM_LIMIT, ERR_OLM_RETIRED,
    ERR_PASSKEY_HANDLE_CONFLICT, ERR_PASSKEY_NOT_FOUND, ERR_PIN_LIMIT, ERR_REACTION_LIMIT,
    ERR_ROLE_PROCESS_BUSY, ERR_ROLE_SETUP_ALREADY_ACTIVE, ERR_ROLE_SETUP_NOT_READY,
    ERR_ROLE_SETUP_OWNER_NOT_FOUND, ERR_ROLE_SETUP_SCHEMA_UNAVAILABLE, ERR_SPOOL_FULL,
    ERR_WEBHOOK_DENIED, ERR_WEBHOOK_RATE, IndexFingerprint, MAX_LISTED_COMPLAINTS,
    MAX_OPEN_COMPLAINTS, MAX_PINS_PER_CHANNEL, MAX_REACTION_LABELS_PER_MESSAGE,
    MAX_REACTIONS_PER_USER, OLM_ABANDONED_EPOCH_GRACE, OLM_DEVICE_PAIR_CLAIMS_PER_DAY,
    OLM_TOTAL_CLAIMS_PER_DAY, PIICipher, RoleChannelSettings, WEBHOOK_RATE_LIMIT,
    WEBHOOK_RATE_WINDOW, add_months, audit_partition_for, audit_quote_ident, audit_quote_literal,
    canonical_device_key, canonical_migration_sql, compare_index_fingerprints, dm_trusted,
    load_embedded_migrations, month_start, no_transaction_migration, normalize_device_name,
    olm_key_lifecycle_proof, olm_reset_digest, parse_audit_partition,
    parse_non_transactional_migration, pending_limit, pii_aad, push_auth_aad, quote_identifier,
    split_postgresql_statements,
};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hex_decode(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex length: {s}");
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16).expect("hex hi") as u8;
        let lo = (bytes[i + 1] as char).to_digit(16).expect("hex lo") as u8;
        out.push((hi << 4) | lo);
        i += 2;
    }
    out
}

fn hex_decode_str(s: &str) -> String {
    String::from_utf8(hex_decode(s)).expect("valid utf8")
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/store/golden.txt");
    let migrations = load_embedded_migrations();
    let mut migration_cursor = 0usize;

    let in_dir = std::env::var_os("NOXA_GOLDEN_IN").map(PathBuf::from);
    let out_dir = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from);
    let go_cipher = in_dir.as_ref().and_then(|d| {
        let key_path = d.join("go_pii.key");
        key_path
            .exists()
            .then(|| PIICipher::load_or_create(&key_path).expect("load go_pii.key"))
    });

    let rust_pii_out = out_dir.as_ref().map(|d| {
        let key_path = d.join("rust_pii.key");
        let cipher = PIICipher::load_or_create(&key_path).expect("create rust_pii.key");
        (d.clone(), cipher)
    });
    let mut rust_blobs_manifest = String::new();
    let mut rust_push_manifest = String::new();

    let tmp_dir = std::env::temp_dir().join(format!("noxa-store-golden-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).unwrap();

    let mut count = 0usize;

    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "const" => match fields[1] {
                "AuditPartitionMonthsAhead" => {
                    format!("const\tAuditPartitionMonthsAhead\t{AUDIT_PARTITION_MONTHS_AHEAD}")
                }
                "MaxOpenComplaints" => {
                    format!("const\tMaxOpenComplaints\t{MAX_OPEN_COMPLAINTS}")
                }
                "MaxListedComplaints" => {
                    format!("const\tMaxListedComplaints\t{MAX_LISTED_COMPLAINTS}")
                }
                "AuditDetailVersion" => {
                    format!("const\tAuditDetailVersion\t{AUDIT_DETAIL_VERSION}")
                }
                "MaxPinsPerChannel" => {
                    format!("const\tMaxPinsPerChannel\t{MAX_PINS_PER_CHANNEL}")
                }
                "MaxReactionsPerUser" => {
                    format!("const\tMaxReactionsPerUser\t{MAX_REACTIONS_PER_USER}")
                }
                "MaxReactionLabelsPerMessage" => {
                    format!("const\tMaxReactionLabelsPerMessage\t{MAX_REACTION_LABELS_PER_MESSAGE}")
                }
                "DeviceKindDesktop" => format!("const\tDeviceKindDesktop\t{DEVICE_KIND_DESKTOP}"),
                "DeviceKindWeb" => format!("const\tDeviceKindWeb\t{DEVICE_KIND_WEB}"),
                "DeviceRevokedByUser" => {
                    format!("const\tDeviceRevokedByUser\t{DEVICE_REVOKED_BY_USER}")
                }
                "DeviceRevokedByAdminReset" => {
                    format!("const\tDeviceRevokedByAdminReset\t{DEVICE_REVOKED_BY_ADMIN_RESET}")
                }
                "DeviceRevokedIdle" => format!("const\tDeviceRevokedIdle\t{DEVICE_REVOKED_IDLE}"),
                "DeviceRevokedByIntegration" => {
                    format!("const\tDeviceRevokedByIntegration\t{DEVICE_REVOKED_BY_INTEGRATION}")
                }
                "WebhookRateLimit" => format!("const\tWebhookRateLimit\t{WEBHOOK_RATE_LIMIT}"),
                "WebhookRateWindowSecs" => format!(
                    "const\tWebhookRateWindowSecs\t{}",
                    WEBHOOK_RATE_WINDOW.as_secs()
                ),
                "OlmDevicePairClaimsPerDay" => {
                    format!("const\tOlmDevicePairClaimsPerDay\t{OLM_DEVICE_PAIR_CLAIMS_PER_DAY}")
                }
                "OlmTotalClaimsPerDay" => {
                    format!("const\tOlmTotalClaimsPerDay\t{OLM_TOTAL_CLAIMS_PER_DAY}")
                }
                "OlmPendingGlobalBytes" => {
                    format!("const\tOlmPendingGlobalBytes\t{DEFAULT_OLM_PENDING_GLOBAL_BYTES}")
                }
                "OlmPendingAccountBytes" => {
                    format!("const\tOlmPendingAccountBytes\t{DEFAULT_OLM_PENDING_ACCOUNT_BYTES}")
                }
                "OlmPendingSenderBytes" => {
                    format!("const\tOlmPendingSenderBytes\t{DEFAULT_OLM_PENDING_SENDER_BYTES}")
                }
                "OlmPendingSenderControlBytes" => format!(
                    "const\tOlmPendingSenderControlBytes\t{DEFAULT_OLM_PENDING_SENDER_CONTROL_BYTES}"
                ),
                "OlmPendingAccountControlBytes" => format!(
                    "const\tOlmPendingAccountControlBytes\t{DEFAULT_OLM_PENDING_ACCOUNT_CONTROL_BYTES}"
                ),
                "OlmPendingDeviceBytes" => {
                    format!("const\tOlmPendingDeviceBytes\t{DEFAULT_OLM_PENDING_DEVICE_BYTES}")
                }
                "OlmPendingDeviceCopies" => {
                    format!("const\tOlmPendingDeviceCopies\t{DEFAULT_OLM_PENDING_DEVICE_COPIES}")
                }
                "OlmAbandonedEpochGraceSecs" => format!(
                    "const\tOlmAbandonedEpochGraceSecs\t{}",
                    OLM_ABANDONED_EPOCH_GRACE.as_secs()
                ),
                other => panic!("line {}: unknown const {other}", index + 1),
            },
            "sentinel" => {
                let val = match fields[1] {
                    "ErrFreshDatabaseRequired" => ERR_FRESH_DATABASE_REQUIRED,
                    "ErrRoleProcessBusy" => ERR_ROLE_PROCESS_BUSY,
                    "ErrNoPII" => ERR_NO_PII,
                    "ErrSpoolFull" => ERR_SPOOL_FULL,
                    "ErrRoleSetupOwnerNotFound" => ERR_ROLE_SETUP_OWNER_NOT_FOUND,
                    "ErrRoleSetupSchemaUnavailable" => ERR_ROLE_SETUP_SCHEMA_UNAVAILABLE,
                    "ErrRoleSetupAlreadyActive" => ERR_ROLE_SETUP_ALREADY_ACTIVE,
                    "ErrRoleSetupNotReady" => ERR_ROLE_SETUP_NOT_READY,
                    "ErrChannelInviteUnavailable" => ERR_CHANNEL_INVITE_UNAVAILABLE,
                    "ErrComplaintLimit" => ERR_COMPLAINT_LIMIT,
                    "ErrFileNotFound" => ERR_FILE_NOT_FOUND,
                    "ErrFileExists" => ERR_FILE_EXISTS,
                    "ErrChatEditConflict" => ERR_CHAT_EDIT_CONFLICT,
                    "ErrPinLimit" => ERR_PIN_LIMIT,
                    "ErrReactionLimit" => ERR_REACTION_LIMIT,
                    "ErrDeviceNotFound" => ERR_DEVICE_NOT_FOUND,
                    "ErrDeviceLimit" => ERR_DEVICE_LIMIT,
                    "ErrDeviceKeyInUse" => ERR_DEVICE_KEY_IN_USE,
                    "ErrHistoryLimit" => ERR_HISTORY_LIMIT,
                    "ErrNoPreKeyBundle" => ERR_NO_PREKEY_BUNDLE,
                    "ErrPasskeyNotFound" => ERR_PASSKEY_NOT_FOUND,
                    "ErrPasskeyHandleConflict" => ERR_PASSKEY_HANDLE_CONFLICT,
                    "ErrWebhookDenied" => ERR_WEBHOOK_DENIED,
                    "ErrWebhookRate" => ERR_WEBHOOK_RATE,
                    "ErrOlmAuthority" => ERR_OLM_AUTHORITY,
                    "ErrOlmConflict" => ERR_OLM_CONFLICT,
                    "ErrOlmAccountChanged" => ERR_OLM_ACCOUNT_CHANGED,
                    "ErrOlmExhausted" => ERR_OLM_EXHAUSTED,
                    "ErrOlmLimit" => ERR_OLM_LIMIT,
                    "ErrOlmRetired" => ERR_OLM_RETIRED,
                    "ErrOlmIncomplete" => ERR_OLM_INCOMPLETE,
                    other => panic!("line {}: unknown sentinel {other}", index + 1),
                };
                format!("sentinel\t{}\t{val}", fields[1])
            }
            "canonical" => {
                let raw = hex_decode(fields[2]);
                let canon = canonical_migration_sql(&raw);
                let sum = sha256_hex(&canon);
                format!(
                    "canonical\t{}\t{}\t{}\t{sum}",
                    fields[1],
                    fields[2],
                    hex_encode(&canon)
                )
            }
            "notx" => {
                let raw = hex_decode(fields[2]);
                let flag = no_transaction_migration(&raw);
                format!("notx\t{}\t{}\t{flag}", fields[1], fields[2])
            }
            "migrations_count" => {
                format!("migrations_count\t{}", migrations.len())
            }
            "migration" => {
                let m = &migrations[migration_cursor];
                migration_cursor += 1;
                format!(
                    "migration\t{}\t{}\t{}\t{}",
                    m.filename,
                    m.content.len(),
                    m.checksum,
                    m.non_transactional
                )
            }
            "split" => {
                let sql = hex_decode_str(fields[2]);
                match split_postgresql_statements(&sql) {
                    Ok(stmts) => {
                        let enc: Vec<String> =
                            stmts.iter().map(|s| hex_encode(s.as_bytes())).collect();
                        format!(
                            "split\t{}\t{}\tok\t{}\t{}",
                            fields[1],
                            fields[2],
                            stmts.len(),
                            enc.join(",")
                        )
                    }
                    Err(err) => format!("split\t{}\t{}\terr\t{err}", fields[1], fields[2]),
                }
            }
            "parse_nontx" => {
                let sql = hex_decode_str(fields[2]);
                match parse_non_transactional_migration(&sql) {
                    Ok(spec) => format!(
                        "parse_nontx\t{}\t{}\tok\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                        fields[1],
                        fields[2],
                        spec.unique,
                        hex_encode(spec.index.schema.as_bytes()),
                        hex_encode(spec.index.name.as_bytes()),
                        hex_encode(spec.table.schema.as_bytes()),
                        hex_encode(spec.table.name.as_bytes()),
                        hex_encode(spec.tablespace_name.as_bytes()),
                        hex_encode(spec.probe_suffix.as_bytes()),
                    ),
                    Err(err) => format!("parse_nontx\t{}\t{}\terr\t{err}", fields[1], fields[2]),
                }
            }
            "quote_ident" => {
                let raw = hex_decode_str(fields[1]);
                let q = quote_identifier(&raw);
                format!("quote_ident\t{}\t{}", fields[1], hex_encode(q.as_bytes()))
            }
            "fp_cmp" => {
                let base = IndexFingerprint {
                    unique: true,
                    nulls_not_distinct: false,
                    method: "btree".to_owned(),
                    key_count: 2,
                    elements: vec!["channel_id".to_owned(), "client_msg_id".to_owned()],
                    predicate: "client_msg_id IS NOT NULL".to_owned(),
                    options: vec!["fillfactor=80".to_owned()],
                    tablespace: "fast".to_owned(),
                };
                let mut got_fp = base.clone();
                match fields[1] {
                    "equal" => {}
                    "unique" => got_fp.unique = false,
                    "nulls_not_distinct" => got_fp.nulls_not_distinct = true,
                    "method" => got_fp.method = "hash".to_owned(),
                    "key_count" => got_fp.key_count = 1,
                    "elements" => {
                        got_fp.elements = vec!["channel_id".to_owned(), "other".to_owned()]
                    }
                    "predicate" => got_fp.predicate = String::new(),
                    "options" => got_fp.options = vec!["fillfactor=90".to_owned()],
                    "tablespace" => got_fp.tablespace = String::new(),
                    other => panic!("line {}: unknown fp_cmp case {other}", index + 1),
                }
                let diff = compare_index_fingerprints(&base, &got_fp);
                format!("fp_cmp\t{}\t{diff}", fields[1])
            }
            "audit_month" => {
                let ts = OffsetDateTime::parse(fields[1], &Rfc3339).expect("rfc3339");
                let ms = month_start(ts);
                let next12 = add_months(ms, AUDIT_PARTITION_MONTHS_AHEAD);
                let cutoff6 = add_months(ms, -6);
                let part_name = audit_partition_for(ms);
                format!(
                    "audit_month\t{}\t{}\t{}\t{}\t{}",
                    fields[1],
                    ms.format(&Rfc3339).unwrap(),
                    part_name,
                    next12.format(&Rfc3339).unwrap(),
                    cutoff6.format(&Rfc3339).unwrap(),
                )
            }
            "audit_parse" => match parse_audit_partition(fields[1]) {
                Some(ts) => format!(
                    "audit_parse\t{}\ttrue\t{}",
                    fields[1],
                    ts.format(&Rfc3339).unwrap()
                ),
                None => format!("audit_parse\t{}\tfalse\t-", fields[1]),
            },
            "audit_quote" => {
                let raw = hex_decode_str(fields[1]);
                let qi = audit_quote_ident(&raw);
                let ql = audit_quote_literal(&raw);
                format!(
                    "audit_quote\t{}\t{}\t{}",
                    fields[1],
                    hex_encode(qi.as_bytes()),
                    hex_encode(ql.as_bytes()),
                )
            }
            "pii_key_len" => {
                let len: usize = fields[1].parse().unwrap();
                let res = match PIICipher::new(&vec![0u8; len]) {
                    Ok(_) => "ok".to_owned(),
                    Err(e) => e.to_string(),
                };
                format!("pii_key_len\t{len}\t{res}")
            }
            "pii_load_err" => match fields[1] {
                "short_31" => {
                    let p = tmp_dir.join("short.key");
                    fs::write(&p, vec![0u8; 31]).unwrap();
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
                    }
                    let err = PIICipher::load_or_create(&p).unwrap_err();
                    format!("pii_load_err\tshort_31\t{err}")
                }
                "broad_0644" => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let p = tmp_dir.join("broad.key");
                        fs::write(&p, vec![0u8; 32]).unwrap();
                        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
                        let err = PIICipher::load_or_create(&p).unwrap_err();
                        format!("pii_load_err\tbroad_0644\t{err}")
                    }
                    #[cfg(not(unix))]
                    {
                        line.to_owned()
                    }
                }
                other => panic!("line {}: unknown pii_load_err {other}", index + 1),
            },
            "pii_interop" => {
                let id = fields[1];
                let uid: i64 = fields[2].parse().unwrap();
                let field = fields[3];
                let plain = hex_decode_str(fields[4]);
                let aad = pii_aad(uid, field);

                // 1. Decrypt Go's sealed blob when NOXA_GOLDEN_IN is provided.
                if let (Some(d), Some(cipher)) = (&in_dir, &go_cipher) {
                    let go_blob =
                        fs::read(d.join(format!("go_pii_{id}.bin"))).expect("read Go PII blob");
                    let opened = cipher.open(&go_blob, &aad).expect("Rust opens Go PII blob");
                    assert_eq!(opened, plain, "Go->Rust PII mismatch for {id}");
                    assert!(
                        cipher.open(&go_blob, &pii_aad(uid + 1, field)).is_err(),
                        "Rust accepted wrong userID on Go PII blob"
                    );
                }

                // 2. Seal with Rust cipher (roundtrip + export for Go -verify).
                let local_cipher = PIICipher::new(&[0x42u8; 32]).unwrap();
                let local_blob = local_cipher.seal(&plain, &aad).unwrap();
                assert_eq!(local_cipher.open(&local_blob, &aad).unwrap(), plain);

                if let Some((_, cipher)) = &rust_pii_out {
                    let out_blob = cipher.seal(&plain, &aad).unwrap();
                    assert_eq!(out_blob.len(), local_blob.len());
                    use std::fmt::Write as _;
                    let _ = writeln!(
                        rust_blobs_manifest,
                        "{uid}\t{field}\t{}\t{}",
                        fields[4],
                        hex_encode(&out_blob)
                    );
                }

                format!(
                    "pii_interop\t{id}\t{uid}\t{field}\t{}\t{}",
                    fields[4],
                    local_blob.len()
                )
            }
            "role_channel_settings_valid" => {
                let s = match fields[1] {
                    "valid_basic" => RoleChannelSettings {
                        name: "General".to_owned(),
                        topic: "Welcome".to_owned(),
                        description: "Desc".to_owned(),
                        order_index: 1,
                        max_clients: 10,
                        slow_mode_seconds: 5,
                        opus_bitrate: 48_000,
                        ..RoleChannelSettings::default()
                    },
                    "empty_name" => RoleChannelSettings {
                        name: "   ".to_owned(),
                        ..RoleChannelSettings::default()
                    },
                    "nul_topic" => RoleChannelSettings {
                        name: "General".to_owned(),
                        topic: "bad\0topic".to_owned(),
                        ..RoleChannelSettings::default()
                    },
                    "nul_desc" => RoleChannelSettings {
                        name: "General".to_owned(),
                        description: "bad\0desc".to_owned(),
                        ..RoleChannelSettings::default()
                    },
                    "neg_slowmode" => RoleChannelSettings {
                        name: "General".to_owned(),
                        slow_mode_seconds: -1,
                        ..RoleChannelSettings::default()
                    },
                    "neg_max_clients" => RoleChannelSettings {
                        name: "General".to_owned(),
                        max_clients: -1,
                        ..RoleChannelSettings::default()
                    },
                    "excess_bitrate" => RoleChannelSettings {
                        name: "General".to_owned(),
                        opus_bitrate: 510_001,
                        ..RoleChannelSettings::default()
                    },
                    "max_bitrate" => RoleChannelSettings {
                        name: "General".to_owned(),
                        opus_bitrate: 510_000,
                        ..RoleChannelSettings::default()
                    },
                    other => panic!("line {}: unknown settings case {other}", index + 1),
                };
                format!("role_channel_settings_valid\t{}\t{}", fields[1], s.valid())
            }
            "norm_dev_name" => {
                let raw = hex_decode_str(fields[2]);
                let got = normalize_device_name(&raw);
                format!(
                    "norm_dev_name\t{}\t{}\t{}",
                    fields[1],
                    fields[2],
                    hex_encode(got.as_bytes())
                )
            }
            "canon_dev_key" => {
                let raw = hex_decode_str(fields[2]);
                let (ok, out) = match canonical_device_key(&raw) {
                    Some(k) => (true, k),
                    None => (false, String::new()),
                };
                format!(
                    "canon_dev_key\t{}\t{}\t{ok}\t{}",
                    fields[1],
                    fields[2],
                    hex_encode(out.as_bytes())
                )
            }
            "dm_trusted" => {
                let make_dev_key = |seed: u8| -> (SigningKey, String, String) {
                    let mut s = [0u8; 32];
                    s[0] = seed;
                    s[31] = seed.wrapping_mul(17).wrapping_add(3);
                    let sk = SigningKey::from_bytes(&s);
                    let pk = sk.verifying_key().to_bytes();
                    let pem = format!(
                        "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
                        STANDARD.encode(pk)
                    );
                    let mut x = [seed.wrapping_add(7); 32];
                    x[0] &= 248;
                    x[31] = (x[31] & 127) | 64;
                    (sk, pem, STANDARD.encode(x))
                };
                let (root_sk, root_pem, root_x) = make_dev_key(1);
                let (child_sk, child_pem, child_x) = make_dev_key(2);
                let (_, grand_pem, grand_x) = make_dev_key(3);
                let child_sig = root_sk
                    .sign(&device_approval_transcript(
                        "alice", "root", &child_pem, &child_x,
                    ))
                    .to_bytes()
                    .to_vec();
                let grand_sig = child_sk
                    .sign(&device_approval_transcript(
                        "alice", "child", &grand_pem, &grand_x,
                    ))
                    .to_bytes()
                    .to_vec();
                let base_dev =
                    |id: &str,
                     kind: &str,
                     ed: &str,
                     x: &str,
                     first: bool,
                     by: &str,
                     sig: Vec<u8>,
                     revoked: Option<OffsetDateTime>| Device {
                        device_id: id.to_owned(),
                        principal: "alice".to_owned(),
                        user_id: 0,
                        kind: kind.to_owned(),
                        name: id.to_owned(),
                        ed25519_public: ed.to_owned(),
                        x25519_public: x.to_owned(),
                        first_device: first,
                        approved_by: by.to_owned(),
                        approval_signature: sig,
                        passkey_proof: Vec::new(),
                        created_at: OffsetDateTime::UNIX_EPOCH,
                        last_seen_at: OffsetDateTime::UNIX_EPOCH,
                        expiry_warned_at: None,
                        revoked_at: revoked,
                        revoked_reason: String::new(),
                        key_unproven: false,
                        key_claim: Vec::new(),
                    };
                let root_dev = base_dev(
                    "root",
                    DEVICE_KIND_DESKTOP,
                    &root_pem,
                    &root_x,
                    true,
                    "",
                    Vec::new(),
                    None,
                );
                let child_dev = base_dev(
                    "child",
                    DEVICE_KIND_WEB,
                    &child_pem,
                    &child_x,
                    false,
                    "root",
                    child_sig,
                    None,
                );
                let grand_dev = base_dev(
                    "grand",
                    DEVICE_KIND_WEB,
                    &grand_pem,
                    &grand_x,
                    false,
                    "child",
                    grand_sig,
                    None,
                );
                let unapproved_dev = base_dev(
                    "unapproved",
                    DEVICE_KIND_WEB,
                    &grand_pem,
                    &grand_x,
                    false,
                    "",
                    Vec::new(),
                    None,
                );
                let mut revoked_child = child_dev.clone();
                revoked_child.revoked_at =
                    Some(OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap());

                let res = match fields[1] {
                    "full_chain" => {
                        dm_trusted("alice", &[root_dev, child_dev, grand_dev, unapproved_dev])
                    }
                    "revoked_intermediate" => {
                        dm_trusted("alice", &[root_dev, revoked_child, grand_dev])
                    }
                    "invalid_root_fallback" => dm_trusted("alice", &[child_dev, unapproved_dev]),
                    other => panic!("line {}: unknown dm_trusted case {other}", index + 1),
                };
                let ids: Vec<String> = res.into_iter().map(|d| d.device_id).collect();
                format!("dm_trusted\t{}\t{}", fields[1], ids.join(","))
            }
            "olm_pending_limit" => {
                let limit: i64 = fields[1].parse().unwrap();
                let control: bool = fields[2].parse().unwrap();
                let got = pending_limit(limit, control);
                format!("olm_pending_limit\t{limit}\t{control}\t{got}")
            }
            "olm_key_lifecycle_proof" => {
                let server = hex_decode_str(fields[2]);
                let device = hex_decode_str(fields[3]);
                let epoch: i64 = fields[4].parse().unwrap();
                let key_id = hex_decode_str(fields[5]);
                let state = fields[6];
                let proof = olm_key_lifecycle_proof(&server, &device, epoch, &key_id, state);
                format!(
                    "olm_key_lifecycle_proof\t{}\t{}\t{}\t{epoch}\t{}\t{state}\t{proof}",
                    fields[1], fields[2], fields[3], fields[5]
                )
            }
            "push_auth_interop" => {
                let device_id = fields[1];
                let raw_auth = hex_decode(fields[2]);
                let aad = push_auth_aad(device_id);

                if let (Some(d), Some(cipher)) = (&in_dir, &go_cipher) {
                    let go_blob = fs::read(d.join("go_push_auth.bin")).expect("read go_push_auth");
                    let opened = cipher
                        .open_bytes(&go_blob, &aad)
                        .expect("Rust opens Go push auth blob");
                    assert_eq!(opened, raw_auth);
                    assert!(
                        cipher
                            .open_bytes(&go_blob, &push_auth_aad("other-device"))
                            .is_err()
                    );
                }

                let local_cipher = PIICipher::new(&[0x42u8; 32]).unwrap();
                let local_blob = local_cipher.seal_bytes(&raw_auth, &aad).unwrap();
                assert_eq!(
                    local_cipher.open_bytes(&local_blob, &aad).unwrap(),
                    raw_auth
                );

                if let Some((_, cipher)) = &rust_pii_out {
                    let out_blob = cipher.seal_bytes(&raw_auth, &aad).unwrap();
                    use std::fmt::Write as _;
                    let _ = writeln!(
                        rust_push_manifest,
                        "{device_id}\t{}\t{}",
                        fields[2],
                        hex_encode(&out_blob)
                    );
                }

                format!(
                    "push_auth_interop\t{device_id}\t{}\t{}",
                    fields[2],
                    local_blob.len()
                )
            }
            "olm_reset_digest" => {
                let transition_id = hex_decode_str(fields[2]);
                let sig: Vec<u8> = (1u8..=64).collect();
                let rec = OlmReset {
                    version: RESET_VERSION.to_owned(),
                    server: format!("tls-sha256:{}", "a".repeat(64)),
                    principal: "alice".to_owned(),
                    device: "dev-1".to_owned(),
                    transition_id,
                    old_epoch: 1,
                    old_identity: "A".repeat(43),
                    old_signing: "B".repeat(43),
                    new_epoch: 2,
                    new_identity: "C".repeat(43),
                    new_signing: "D".repeat(43),
                    generation: 2,
                    publication_digest: "e".repeat(64),
                    reason: "lost".to_owned(),
                    signature: sig,
                };
                let got_digest = olm_reset_digest(&rec).unwrap();
                format!(
                    "olm_reset_digest\t{}\t{}\t{got_digest}",
                    fields[1], fields[2]
                )
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }

    if let Some((out_d, _)) = rust_pii_out {
        fs::write(out_d.join("pii_blobs.txt"), rust_blobs_manifest).unwrap();
        fs::write(out_d.join("push_auth_blobs.txt"), rust_push_manifest).unwrap();
    }

    assert_eq!(
        migration_cursor,
        migrations.len(),
        "not all embedded migrations were checked"
    );
    let _ = fs::remove_dir_all(&tmp_dir);
    println!("golden store: {count} lines");
}
