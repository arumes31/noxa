use std::fs;
use std::path::PathBuf;
use std::process::Command;

use noxa_authorization::{
    Capability, ChannelChangeKind, ChannelPolicy, OverrideEffect, Role, RoleChange, RoleChangeKind,
    RoleMember, RoleOverride, RolePolicy,
};
use noxa_broadcast::{ChannelNode, ClientInfo, TreeSnapshot};
use noxa_cmd_e2e::nacl::{box_open_anonymous, box_seal_anonymous, generate_keypair, random_bytes};
use noxa_cmd_e2e::{
    canonical_role_policy, e2e_open_dm, e2e_open_scope, e2e_query_command, e2e_seal_dm,
    e2e_seal_scope, escape_e2e_query, file_transfer_addr, query_response_timeout,
    role_snapshot_contains, unescape_e2e_query,
};
use noxa_netproto::{AccessCheck, RoleChannelQuery};
use noxa_state::Channel;

fn hex_encode(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

fn hex_decode_str(s: &str) -> String {
    String::from_utf8(hex::decode(s).expect("valid hex")).expect("valid utf8")
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/cmd-e2e/golden.txt");
    let bin = env!("CARGO_BIN_EXE_noxa-e2e");

    let mut count = 0usize;
    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields[0] {
            "cli" => {
                let name = fields[1];
                let args_raw = hex_decode_str(fields[2]);
                let args: Vec<&str> = if args_raw.is_empty() {
                    Vec::new()
                } else {
                    args_raw.split('\0').collect()
                };
                let env_raw = hex_decode_str(fields[3]);

                let mut cmd = Command::new(bin);
                cmd.args(&args);
                for (k, _) in std::env::vars() {
                    if k.starts_with("E2E_") {
                        cmd.env_remove(&k);
                    }
                }
                if !env_raw.is_empty() {
                    for kv in env_raw.split('\0') {
                        let (k, v) = kv.split_once('=').expect("env key=val");
                        cmd.env(k, v);
                    }
                }
                let output = cmd.output().expect("spawn noxa-e2e");
                let code = output.status.code().unwrap_or(-1);
                let mut combined = output.stdout;
                combined.extend_from_slice(&output.stderr);
                let combined_str = String::from_utf8_lossy(&combined).replace(bin, "<bin>");

                let got = format!(
                    "cli\t{name}\t{}\t{}\t{code}\t{}",
                    fields[2],
                    fields[3],
                    hex_encode(combined_str.as_bytes()),
                );
                assert_eq!(
                    got,
                    line,
                    "line {} ({name}): got {:?}, want {:?}",
                    index + 1,
                    combined_str,
                    hex_decode_str(fields[5]),
                );
            }
            "qesc" => {
                let raw = hex_decode_str(fields[1]);
                let esc = escape_e2e_query(&raw);
                let unesc = unescape_e2e_query(&esc).expect("unescape");
                assert_eq!(unesc, raw);
                let got = format!("qesc\t{}\t{}", fields[1], hex_encode(esc.as_bytes()));
                assert_eq!(got, line, "line {}", index + 1);
            }
            "qunesc_err" => {
                let bad = hex_decode_str(fields[1]);
                let err = unescape_e2e_query(&bad).expect_err("expected error");
                let got = format!("qunesc_err\t{}\t{}", fields[1], hex_encode(err.as_bytes()));
                assert_eq!(got, line, "line {}", index + 1);
            }
            "qtimeout" => {
                let cmd = hex_decode_str(fields[1]);
                let secs = query_response_timeout(&cmd).as_secs();
                let got = format!("qtimeout\t{}\t{secs}", fields[1]);
                assert_eq!(got, line, "line {}", index + 1);
            }
            "qcmd" => {
                let name = fields[1];
                let cmd = match name {
                    "rolelist" => e2e_query_command::<serde_json::Value>("rolelist", None).unwrap(),
                    "channelquery" => e2e_query_command(
                        "channelquery",
                        Some(&RoleChannelQuery {
                            kind: ChannelChangeKind::CREATE,
                            channel_id: 0,
                        }),
                    )
                    .unwrap(),
                    "accesscheck" => e2e_query_command(
                        "accesscheck",
                        Some(&AccessCheck {
                            user_id: 3,
                            channel_id: 7,
                            capability: Capability::SEND_MESSAGES,
                            expected_revision: 5,
                        }),
                    )
                    .unwrap(),
                    "rolechange" => e2e_query_command(
                        "rolechange",
                        Some(&RoleChange {
                            kind: RoleChangeKind::ROLE_DELETE,
                            expected_revision: 5,
                            role_id: 42,
                            ..RoleChange::default()
                        }),
                    )
                    .unwrap(),
                    other => panic!("unknown qcmd {other}"),
                };
                let got = format!("qcmd\t{name}\t{}", hex_encode(cmd.as_bytes()));
                assert_eq!(
                    got,
                    line,
                    "line {} ({name}): got {:?}, want {:?}",
                    index + 1,
                    cmd,
                    hex_decode_str(fields[2]),
                );
            }
            "canonical_policy" => {
                let p = RolePolicy {
                    revision: 1,
                    owner_id: 1,
                    everyone_id: 10,
                    roles: vec![
                        Role {
                            id: 10,
                            name: "@everyone".to_owned(),
                            position: 0,
                            permissions: vec![
                                Capability::SEND_MESSAGES,
                                Capability::VIEW_CHANNEL,
                                Capability::READ_HISTORY,
                                Capability::CONNECT,
                            ],
                            ..Role::default()
                        },
                        Role {
                            id: 30,
                            name: "higher".to_owned(),
                            position: 20,
                            ..Role::default()
                        },
                        Role {
                            id: 20,
                            name: "lower".to_owned(),
                            position: 10,
                            ..Role::default()
                        },
                    ],
                    members: vec![
                        RoleMember {
                            user_id: 5,
                            role_ids: vec![30, 20],
                        },
                        RoleMember {
                            user_id: 2,
                            role_ids: vec![20],
                        },
                    ],
                    channels: vec![
                        ChannelPolicy {
                            channel_id: 9,
                            overrides: vec![
                                RoleOverride {
                                    role_id: 0,
                                    user_id: 3,
                                    capability: Capability::SEND_MESSAGES,
                                    effect: OverrideEffect::ALLOW,
                                },
                                RoleOverride {
                                    role_id: 10,
                                    user_id: 0,
                                    capability: Capability::SEND_MESSAGES,
                                    effect: OverrideEffect::DENY,
                                },
                            ],
                            ..ChannelPolicy::default()
                        },
                        ChannelPolicy {
                            channel_id: 4,
                            ..ChannelPolicy::default()
                        },
                    ],
                    ..RolePolicy::default()
                };
                let canon = canonical_role_policy(&p).expect("canonical");
                let got = format!("canonical_policy\t{}", hex_encode(canon.as_bytes()));
                assert_eq!(
                    got,
                    line,
                    "line {}: got {:?}, want {:?}",
                    index + 1,
                    canon,
                    hex_decode_str(fields[1]),
                );
            }
            "snap_member" => {
                let cid = fields[1];
                let ch: i64 = fields[2].parse().unwrap();
                let snap = TreeSnapshot {
                    unassigned_clients: vec![ClientInfo {
                        client_id: "lobby".to_owned(),
                        channel_id: 0,
                        ..ClientInfo::default()
                    }],
                    root_channels: vec![ChannelNode {
                        channel: Channel {
                            channel_id: 1,
                            ..Channel::default()
                        },
                        clients: vec![ClientInfo {
                            client_id: "c1".to_owned(),
                            channel_id: 1,
                            ..ClientInfo::default()
                        }],
                        children: vec![ChannelNode {
                            channel: Channel {
                                channel_id: 2,
                                ..Channel::default()
                            },
                            clients: vec![ClientInfo {
                                client_id: "c2".to_owned(),
                                channel_id: 2,
                                ..ClientInfo::default()
                            }],
                            ..ChannelNode::default()
                        }],
                        ..ChannelNode::default()
                    }],
                    ..TreeSnapshot::default()
                };
                let got = format!(
                    "snap_member\t{cid}\t{ch}\t{}",
                    role_snapshot_contains(&snap, cid, ch)
                );
                assert_eq!(got, line, "line {}", index + 1);
            }
            "ft_addr" => {
                let ctrl = fields[1];
                let fb = fields[2];
                let port: i64 = fields[3].parse().unwrap();
                let addr = file_transfer_addr(ctrl, fb, port);
                let got = format!("ft_addr\t{ctrl}\t{fb}\t{port}\t{addr}");
                assert_eq!(got, line, "line {}", index + 1);
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        }
        count += 1;
    }

    // Verify Rust opens Go-generated NaCl scope, DM, and anonymous ciphertexts.
    if let Some(in_dir) = std::env::var_os("NOXA_GOLDEN_IN").map(PathBuf::from) {
        let raw = fs::read_to_string(in_dir.join("go_nacl.txt"))
            .expect("NOXA_GOLDEN_IN set but go_nacl.txt is missing");
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 3, "expected 3 Go NaCl vectors");

        let p0: Vec<&str> = lines[0].split('\t').collect();
        assert_eq!(p0.len(), 3);
        let sk: [u8; 32] = hex::decode(p0[0])
            .expect("hex")
            .try_into()
            .expect("32-byte scope key");
        let want0 = hex_decode_str(p0[2]);
        let got0 = e2e_open_scope(p0[1], &sk).expect("open Go scope ciphertext");
        assert_eq!(got0, want0);

        let p1: Vec<&str> = lines[1].split('\t').collect();
        assert_eq!(p1.len(), 4);
        let spub: [u8; 32] = hex::decode(p1[0])
            .expect("hex")
            .try_into()
            .expect("32-byte sender pub");
        let rpriv: [u8; 32] = hex::decode(p1[1])
            .expect("hex")
            .try_into()
            .expect("32-byte recip priv");
        let want1 = hex_decode_str(p1[3]);
        let got1 = e2e_open_dm(p1[2], &spub, &rpriv).expect("open Go DM ciphertext");
        assert_eq!(got1, want1);

        let p2: Vec<&str> = lines[2].split('\t').collect();
        assert_eq!(p2.len(), 4);
        let rpub: [u8; 32] = hex::decode(p2[0])
            .expect("hex")
            .try_into()
            .expect("32-byte recip pub");
        let rpriv2: [u8; 32] = hex::decode(p2[1])
            .expect("hex")
            .try_into()
            .expect("32-byte recip priv");
        let sealed = hex::decode(p2[2]).expect("hex");
        let want2 = hex::decode(p2[3]).expect("hex");
        let got2 = box_open_anonymous(&sealed, &rpub, &rpriv2).expect("open Go anonymous box");
        assert_eq!(got2, want2);
    }

    // Export Rust-generated NaCl scope, DM, and anonymous ciphertexts for Go `-verify`.
    if let Some(out_dir) = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from) {
        let scope_key = random_bytes::<32>().expect("scope key");
        let scope_plain = "rust-to-go e2e scope chat";
        let scope_blob = e2e_seal_scope(scope_plain, &scope_key).expect("seal scope");

        let (sender_pub, sender_priv) = generate_keypair().expect("sender keypair");
        let (recip_pub, recip_priv) = generate_keypair().expect("recip keypair");
        let dm_plain = "rust-to-go e2e direct message";
        let dm_blob = e2e_seal_dm(dm_plain, &recip_pub, &sender_priv).expect("seal dm");

        let anon_plain = random_bytes::<32>().expect("anon key");
        let anon_sealed = box_seal_anonymous(&anon_plain, &recip_pub).expect("seal anon");

        let payload = format!(
            "{}\t{scope_blob}\t{}\n{}\t{}\t{dm_blob}\t{}\n{}\t{}\t{}\t{}\n",
            hex_encode(&scope_key),
            hex_encode(scope_plain.as_bytes()),
            hex_encode(&sender_pub),
            hex_encode(&recip_priv),
            hex_encode(dm_plain.as_bytes()),
            hex_encode(&recip_pub),
            hex_encode(&recip_priv),
            hex_encode(&anon_sealed),
            hex_encode(&anon_plain),
        );
        fs::write(out_dir.join("e2e_nacl.txt"), payload).expect("write e2e_nacl.txt");
    }

    println!("golden cmd-e2e: {count} lines");
}
