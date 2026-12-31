//! E2E profile validation, health/UDP probes, baseline/restoration checks,
//! and the 11-step roles-v1 checklist runner (port of `cmd/e2e/role_profile.go`
//! plus health/UDP checks in `cmd/e2e/main.go`).

use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Empty};
use hyper::Request;
use hyper_util::rt::TokioIo;
use noxa_authorization::{Capability, RoleEvaluator, RolePolicy};
use noxa_netproto::{AUTHORIZATION_MODEL_ROLES_V1, UDP_MSG_PING, UDP_MSG_PONG, WireEncode};
use noxa_traffic::udp::TimedUdpSocket;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::client::Client;
use crate::query::{QuerySession, dial_query};
use crate::role_native::{check_role_native_login, check_role_native_session_traffic};
use crate::role_scenarios::{
    RoleScenario, check_role_channel_lifecycle, check_role_hierarchy, check_role_lifecycle,
    prepare_role_scenario,
};
use crate::tls::{server_name_for_address, system_verified_tls_config};
use crate::{Options, READ_TIMEOUT};

/// Shared state passed across checklist stages.
pub struct CheckCtx {
    pub opts: Options,
    pub alice: Option<Client>,
    pub bob: Option<Client>,
    pub guest: Option<Client>,
    pub channel_id: i64,
}

impl CheckCtx {
    #[must_use]
    pub fn new(opts: Options) -> Self {
        Self {
            opts,
            alice: None,
            bob: None,
            guest: None,
            channel_id: 0,
        }
    }

    pub fn close(&mut self) {
        if let Some(mut c) = self.alice.take() {
            c.close();
        }
        if let Some(mut c) = self.bob.take() {
            c.close();
        }
        if let Some(mut c) = self.guest.take() {
            c.close();
        }
    }
}

impl Drop for CheckCtx {
    fn drop(&mut self) {
        self.close();
    }
}

/// Validates E2E profile options before making any network calls.
pub fn validate_e2e_profile(o: &Options) -> Result<(), String> {
    if o.authorization_model != AUTHORIZATION_MODEL_ROLES_V1 {
        return Err("-authorization-model must be roles-v1".to_owned());
    }
    if o.chaos {
        return Err("-chaos is not supported by the roles-v1 checklist".to_owned());
    }
    if o.file_payload <= 0 || o.file_payload > (16 << 20) {
        return Err("role file payload must be between 1 byte and 16 MiB".to_owned());
    }
    Ok(())
}

/// Ordered list of the 11 roles-v1 checklist stage names.
pub const ROLE_CHECK_NAMES: [&str; 11] = [
    "healthz",
    "readyz",
    "metrics",
    "udp-ping-pong",
    "role-fixture-preflight",
    "role-native-authentication",
    "role-lifecycle",
    "role-hierarchy-and-revocation",
    "role-channel-and-access",
    "role-native-chat-and-files",
    "role-policy-restored",
];

/// Parses an HTTP/HTTPS URL into `(is_https, authority, path_and_query)`
/// without double-bracketing IPv6 literals already bracketed by `url::Url`.
pub fn parse_http_target(raw_url: &str) -> Result<(bool, String, String), String> {
    let parsed = Url::parse(raw_url).map_err(|e| e.to_string())?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("unsupported URL scheme {scheme:?}"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("URL {raw_url:?} missing host"))?
        .to_owned();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| format!("URL {raw_url:?} missing port"))?;
    let authority = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let mut path = parsed.path().to_owned();
    if let Some(q) = parsed.query() {
        path.push('?');
        path.push_str(q);
    }
    Ok((scheme == "https", authority, path))
}

/// Executes a bounded (1 MiB, 5s) HTTP/1.1 GET over HTTP or HTTPS (TLS 1.3
/// via `noxa_tlscert::provider()`, zero `ring`).
pub fn http_get(raw_url: &str) -> Result<(u16, String), String> {
    let (is_https, authority, path) = parse_http_target(raw_url)?;
    let tls_server_name = if is_https {
        Some(server_name_for_address(&authority)?)
    } else {
        None
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async move {
        tokio::time::timeout(READ_TIMEOUT, async move {
            let tcp = TcpStream::connect(&authority)
                .await
                .map_err(|e| e.to_string())?;
            let req = Request::builder()
                .method("GET")
                .uri(&path)
                .header("host", &authority)
                .header("connection", "close")
                .body(Empty::<hyper::body::Bytes>::new())
                .map_err(|e| e.to_string())?;

            let resp = if let Some(server_name) = tls_server_name {
                let connector = TlsConnector::from(Arc::new(system_verified_tls_config()));
                let tls = connector
                    .connect(server_name, tcp)
                    .await
                    .map_err(|e| e.to_string())?;
                let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
                    .await
                    .map_err(|e| e.to_string())?;
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                sender.send_request(req).await.map_err(|e| e.to_string())?
            } else {
                let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
                    .await
                    .map_err(|e| e.to_string())?;
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                sender.send_request(req).await.map_err(|e| e.to_string())?
            };

            let status = resp.status().as_u16();
            let mut body = resp.into_body();
            let mut collected = Vec::new();
            while let Some(frame_res) = body.frame().await {
                let frame = frame_res.map_err(|e| e.to_string())?;
                if let Some(data) = frame.data_ref() {
                    let remaining = (1usize << 20).saturating_sub(collected.len());
                    if remaining == 0 {
                        break;
                    }
                    let take = data.len().min(remaining);
                    collected.extend_from_slice(&data[..take]);
                    if collected.len() >= (1usize << 20) {
                        break;
                    }
                }
            }
            Ok((status, String::from_utf8_lossy(&collected).into_owned()))
        })
        .await
        .map_err(|_| "request timed out".to_owned())?
    })
}

pub fn check_healthz(c: &mut CheckCtx) -> Result<(), String> {
    let (code, _) = http_get(&format!("{}/healthz", c.opts.health_url))?;
    if code != 200 {
        return Err(format!("healthz status = {code}, want 200"));
    }
    Ok(())
}

pub fn check_readyz(c: &mut CheckCtx) -> Result<(), String> {
    let (code, _) = http_get(&format!("{}/readyz", c.opts.health_url))?;
    if code != 200 {
        return Err(format!("readyz status = {code}, want 200"));
    }
    Ok(())
}

pub fn check_metrics(c: &mut CheckCtx) -> Result<(), String> {
    let (code, body) = http_get(&format!("{}/metrics", c.opts.health_url))?;
    if code != 200 {
        return Err(format!("metrics status = {code}, want 200"));
    }
    if !body.contains("noxa_clients_connected") {
        return Err("metrics body missing noxa_clients_connected".to_owned());
    }
    Ok(())
}

/// Probes `addrs` for a UDP PING/PONG reply, preferring IPv4 (matching Go's
/// `ResolveUDPAddr`) and retrying the full ping/pong exchange across remaining
/// addresses within a shared `timeout` budget.
pub fn check_udp_addrs(addrs: &[SocketAddr], timeout: Duration) -> Result<(), String> {
    if addrs.is_empty() {
        return Err("no UDP addresses to probe".to_owned());
    }
    let mut ordered = addrs.to_vec();
    ordered.sort_by_key(|a| a.is_ipv6());

    let deadline = Instant::now() + timeout;
    let mut last_err = None;
    for (idx, target) in ordered.iter().enumerate() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(last_err
                .map(|e: std::io::Error| e.to_string())
                .unwrap_or_else(|| "i/o timeout".to_owned()));
        }
        let left = (ordered.len() - idx) as u32;
        let attempt_timeout = (remaining / left).max(Duration::from_millis(1));
        let bind_addr = if target.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let sock = match UdpSocket::bind(bind_addr).and_then(|s| {
            s.connect(target)?;
            TimedUdpSocket::new(s, attempt_timeout)
        }) {
            Ok(s) => s,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        if let Err(e) = sock.get_ref().send(&[UDP_MSG_PING]) {
            last_err = Some(e);
            continue;
        }
        let mut buf = [0u8; 64];
        match sock.recv_from(&mut buf) {
            Ok((n, _)) if n >= 1 && buf[0] == UDP_MSG_PONG => return Ok(()),
            Ok((n, _)) => return Err(format!("reply = {}, want pong", hex::encode(&buf[..n]))),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "UDP ping/pong failed".to_owned()))
}

pub fn check_udp(c: &mut CheckCtx) -> Result<(), String> {
    let addrs: Vec<_> = c
        .opts
        .udp_addr
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .collect();
    if addrs.is_empty() {
        return Err(format!("unable to resolve {}", c.opts.udp_addr));
    }
    check_udp_addrs(&addrs, READ_TIMEOUT)
}

/// Validates that guest (0), Alice, and Bob hold baseline public chat
/// permissions and no elevated administrative/moderation privileges.
pub fn check_role_profile_baseline(
    alice_user_id: i64,
    bob_user_id: i64,
    policy: &RolePolicy,
) -> Result<(), String> {
    let evaluator = RoleEvaluator::new(policy.clone()).map_err(|e| e.to_string())?;
    for user_id in [0, alice_user_id, bob_user_id] {
        for cap in [
            Capability::VIEW_CHANNEL,
            Capability::READ_HISTORY,
            Capability::SEND_MESSAGES,
        ] {
            if !evaluator.evaluate(user_id, 0, &cap).allowed {
                return Err(format!("role fixture user {user_id} requires public {cap}"));
            }
        }
        for cap in [
            Capability::ADMINISTRATOR,
            Capability::MANAGE_ROLES,
            Capability::MANAGE_CHANNELS,
            Capability::MANAGE_MESSAGES,
            Capability::BYPASS_SLOWMODE,
        ] {
            if evaluator.evaluate(user_id, 0, &cap).allowed {
                return Err(format!("role fixture user {user_id} must not have {cap}"));
            }
        }
    }
    Ok(())
}

/// Verifies that the final role policy matches the initial policy ignoring
/// revision number, slice ordering, and sparse role position gaps (preserving
/// relative rank).
pub fn verify_role_policy_restored(
    initial: &RolePolicy,
    final_policy: &RolePolicy,
) -> Result<(), String> {
    let before = canonical_role_policy(initial)?;
    let after = canonical_role_policy(final_policy)?;
    if before != after {
        return Err(
            "final role policy differs from the initial policy; inspect test resources".to_owned(),
        );
    }
    Ok(())
}

/// Produces the canonical Go-compatible JSON representation of `policy` used
/// to compare policy restoration without mutating the caller's snapshot.
pub fn canonical_role_policy(policy: &RolePolicy) -> Result<String, String> {
    let evaluator = RoleEvaluator::new(policy.clone()).map_err(|e| e.to_string())?;
    let mut p = evaluator.policy().clone();
    p.revision = 1;
    // Role deletion compacts sparse positions; preserve relative rank only.
    p.roles.sort_by_key(|r| r.position);
    for (i, role) in p.roles.iter_mut().enumerate() {
        role.position = i as i64;
    }
    p.roles.sort_by_key(|r| r.id);
    for role in &mut p.roles {
        role.permissions.sort();
    }
    p.members.sort_by_key(|m| m.user_id);
    for member in &mut p.members {
        member.role_ids.sort();
    }
    p.channels.sort_by_key(|c| c.channel_id);
    for ch in &mut p.channels {
        ch.overrides.sort_by(|a, b| {
            a.role_id
                .cmp(&b.role_id)
                .then_with(|| a.user_id.cmp(&b.user_id))
                .then_with(|| a.capability.cmp(&b.capability))
        });
    }
    let mut out = Vec::new();
    p.wire_encode(&mut out)?;
    String::from_utf8(out).map_err(|e| e.to_string())
}

/// Formats one checklist stage result line (and stop summary on failure).
#[must_use]
pub fn format_check_failure(name: &str, err: &str, passed: usize, total: usize) -> String {
    format!(
        "FAIL {name}: {err}\n{passed}/{total} role checks passed; stopped before later checks\n"
    )
}

/// Runs the 11-stage roles-v1 checklist, stopping at the first failed stage.
pub fn run_role_checks(o: Options, out: &mut impl Write) -> i32 {
    let mut c = CheckCtx::new(o.clone());
    let mut scenario: Option<RoleScenario> = None;
    let mut alice_query: Option<QuerySession> = None;
    let mut initial: Option<RolePolicy> = None;

    let total = ROLE_CHECK_NAMES.len();
    for (i, name) in ROLE_CHECK_NAMES.iter().enumerate() {
        let res = match *name {
            "healthz" => check_healthz(&mut c),
            "readyz" => check_readyz(&mut c),
            "metrics" => check_metrics(&mut c),
            "udp-ping-pong" => check_udp(&mut c),
            "role-fixture-preflight" => (|| {
                let owner = dial_query(
                    &o.query_addr,
                    &o.admin_uid,
                    &o.admin_pass,
                    &[AUTHORIZATION_MODEL_ROLES_V1],
                )?;
                let mut s = prepare_role_scenario(owner, &o.alice_uid, &o.bob_uid)?;
                let init_policy = s.policy()?;
                check_role_profile_baseline(s.alice.user_id, s.bob.user_id, &init_policy)?;
                let aq = dial_query(
                    &o.query_addr,
                    &o.alice_uid,
                    &o.alice_pass,
                    &[AUTHORIZATION_MODEL_ROLES_V1],
                )?;
                scenario = Some(s);
                initial = Some(init_policy);
                alice_query = Some(aq);
                Ok(())
            })(),
            "role-native-authentication" => check_role_native_login(&mut c),
            "role-lifecycle" => check_role_lifecycle(scenario.as_mut().expect("preflight")),
            "role-hierarchy-and-revocation" => check_role_hierarchy(
                scenario.as_mut().expect("preflight"),
                alice_query.as_mut().expect("preflight"),
            ),
            "role-channel-and-access" => {
                check_role_channel_lifecycle(scenario.as_mut().expect("preflight"))
            }
            "role-native-chat-and-files" => {
                check_role_native_session_traffic(scenario.as_mut().expect("preflight"), &mut c)
            }
            "role-policy-restored" => (|| {
                let final_p = scenario.as_mut().expect("preflight").policy()?;
                verify_role_policy_restored(initial.as_ref().expect("preflight"), &final_p)
            })(),
            _ => unreachable!(),
        };
        if let Err(err) = res {
            let _ = write!(out, "{}", format_check_failure(name, &err, i, total));
            if let Some(mut aq) = alice_query {
                aq.close();
            }
            if let Some(mut s) = scenario {
                s.query.close();
            }
            c.close();
            return 1;
        }
        let _ = writeln!(out, "PASS {name}");
    }

    if let Some(mut aq) = alice_query {
        aq.close();
    }
    if let Some(mut s) = scenario {
        s.query.close();
    }
    c.close();
    let _ = writeln!(out, "{total}/{total} role checks passed");
    0
}
