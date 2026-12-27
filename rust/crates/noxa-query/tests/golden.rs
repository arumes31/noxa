use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use noxa_auth::IntegrationPrincipal;
use noxa_broadcast::{ChannelNode, ClientInfo, TreeSnapshot};
use noxa_query::{
    BackendError, DeliverFn, HostKey, QueryBackend, RoleIntegrationBackend, Server,
    ServerConfigOptions, Session, command_scope,
};
use noxa_state::Channel;
use serde::Serialize;

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

struct GoldenBackend;

#[async_trait]
impl RoleIntegrationBackend for GoldenBackend {
    fn role_integrations_enabled(&self) -> bool {
        true
    }

    async fn authenticate_integration(
        &self,
        identifier: &str,
        password: &str,
        _remote_ip: &str,
    ) -> Result<IntegrationPrincipal, BackendError> {
        if identifier == "integration" && password == "pw" {
            return Ok(IntegrationPrincipal::default());
        }
        Err(BackendError::IntegrationDenied)
    }

    async fn with_integration_snapshot<'a>(
        &'a self,
        _principal: &'a IntegrationPrincipal,
        deliver: DeliverFn<'a, TreeSnapshot>,
    ) -> Result<(), BackendError> {
        let snap = TreeSnapshot {
            root_channels: vec![ChannelNode {
                channel: Channel {
                    channel_id: 2,
                    parent_id: 0,
                    name: "visible child".into(),
                    topic: "safe | topic\nline2".into(),
                    client_count: 1,
                    opus_bitrate: 32000,
                    opus_fec: true,
                    ..Default::default()
                },
                children: Vec::new(),
                clients: vec![ClientInfo {
                    client_id: "c-visible".into(),
                    unique_id: "uid=1".into(),
                    nickname: "member / 1".into(),
                    channel_id: 2,
                    ..Default::default()
                }],
                access: None,
            }],
            ..Default::default()
        };
        deliver(snap).await
    }
}

impl QueryBackend for GoldenBackend {}

#[derive(Serialize)]
struct VerifyPayload {
    host_key_pem: String,
    host_fingerprint: String,
    wire_responses: Vec<String>,
}

#[test]
fn golden() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let text = include_str!("../../../golden/query/golden.txt");

    let mut seed = [0u8; 32];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = 0x40u8.wrapping_add(i as u8);
    }
    let hk = HostKey::from_seed(seed);

    let srv = Server::with_options(
        ServerConfigOptions::default(),
        Some(Arc::new(GoldenBackend)),
    );
    let mut sess = Session::new("127.0.0.1");
    let mut wire_for_verify = Vec::new();

    let mut count = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "ssh_fp" => format!("ssh_fp\t{}", hk.fingerprint_sha256()),
            "scope" => {
                let name = fields[1];
                match command_scope(name) {
                    Some(sc) => format!("scope\t{name}\ttrue\t{sc}"),
                    None => format!("scope\t{name}\tfalse\t"),
                }
            }
            "hint" => format!(
                "hint\t{}",
                hex_encode(format!("{}\n", srv.banner_hint()).as_bytes())
            ),
            "wire" => {
                let name = fields[1];
                let cmd = match name {
                    "unauthed_clientlist" => "clientlist",
                    "help" => "help",
                    "bad_login_model" => "login integration pw",
                    "bad_login_pw" => "login integration wrong authorization_model=roles-v1",
                    "login_ok" => "login integration pw authorization_model=roles-v1",
                    "clientlist" => "clientlist",
                    "channellist" => "channellist",
                    "channelinfo_ok" => "channelinfo cid=2",
                    "channelinfo_missing" => "channelinfo cid=99",
                    "legacy_blocked" => "servergroupadd name=admin",
                    "logout" => "logout",
                    "after_logout" => "channellist",
                    "quit" => "quit",
                    other => panic!("unknown wire case {other}"),
                };
                let mut out = Vec::new();
                rt.block_on(srv.execute(&mut sess, &mut out, cmd));
                if matches!(name, "clientlist" | "channellist" | "channelinfo_ok") {
                    wire_for_verify.push(String::from_utf8(out.clone()).unwrap());
                }
                format!("wire\t{name}\t{}", hex_encode(&out))
            }
            other => panic!("unexpected golden line {}: {other}", idx + 1),
        };
        assert_eq!(got, line, "golden mismatch on line {}", idx + 1);
        count += 1;
    }

    if let Ok(out_dir) = std::env::var("NOXA_GOLDEN_OUT") {
        let payload = VerifyPayload {
            host_key_pem: hk.to_pkcs8_pem(),
            host_fingerprint: hk.fingerprint_sha256(),
            wire_responses: wire_for_verify,
        };
        fs::write(
            PathBuf::from(out_dir).join("query_interop.json"),
            serde_json::to_vec(&payload).unwrap(),
        )
        .unwrap();
    }

    println!("golden query: {count} lines");
}
