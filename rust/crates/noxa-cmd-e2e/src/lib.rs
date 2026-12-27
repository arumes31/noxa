//! Live-server end-to-end checklist runner for noXa (port of `cmd/e2e`).

pub mod client;
pub mod files;
pub mod nacl;
pub mod query;
pub mod role_native;
pub mod role_profile;
pub mod role_protocol;
pub mod role_scenarios;
pub mod stream;
pub mod tls;

use std::collections::HashSet;
use std::io::Write;
use std::time::Duration;

use noxa_config::{
    DEFAULT_FILE_ADDR, DEFAULT_HEALTH_ADDR, DEFAULT_QUERY_ADDR, DEFAULT_TCP_ADDR, DEFAULT_UDP_ADDR,
};
use noxa_gocompat_strconv::quote;
use noxa_netproto::AUTHORIZATION_MODEL_ROLES_V1;

pub use client::{
    Client, EventEnvelope, await_scope_key, chaos_join, check_chaos_outage_reply,
    check_chat_history, dial_auth, dial_guest, e2e_open_dm, e2e_open_scope, e2e_seal_dm,
    e2e_seal_scope, fetch_pub, history_body, rand_hex, read_enc_channel_chat, read_event,
    read_event_raw, read_of_type, read_of_type_raw, wait_for_move, write_enc_channel_chat,
};
pub use files::{
    FT_CHUNK, FT_DIGEST, FT_INIT, FT_STATUS, MAX_DOWNLOAD_FILE_BYTES, check_files,
    check_role_files, dial_file_transfer, download_file, expect_revoked_role_transfer,
    file_transfer_addr, read_role_file_denial, read_status_frame, upload_file, write_ft_json,
};
pub use query::{
    LineReader, MAX_QUERY_RESPONSE_BYTES, QueryDecode, QueryEncode, QuerySession, dial_query,
    e2e_query_command, e2e_query_json, e2e_query_json_empty, query_response_timeout,
};
pub use role_native::{
    check_denied_role_channel_delete, check_role_direct_chat, check_role_edit_delete,
    check_role_native_login, check_role_native_session_traffic, check_role_rejected_chat,
    expect_role_native_error, read_role_chat, read_role_chat_rejection, read_role_rejection_frame,
    role_scenario_history, send_role_chat, validate_role_native_error,
};
pub use role_profile::{
    CheckCtx, ROLE_CHECK_NAMES, canonical_role_policy, check_healthz, check_metrics, check_readyz,
    check_role_profile_baseline, check_udp, check_udp_addrs, format_check_failure, http_get,
    parse_http_target, run_role_checks, validate_e2e_profile, verify_role_policy_restored,
};
pub use role_protocol::{
    e2e_advertised_models, e2e_authorization_model, e2e_check_authorization_model,
    escape_e2e_query, role_snapshot_contains, unescape_e2e_query, wait_for_role_membership,
    wait_for_role_membership_raw,
};
pub use role_scenarios::{
    RoleScenario, check_role_channel_lifecycle, check_role_hierarchy, check_role_lifecycle,
    expect_role_query_error, join_errors, prepare_role_scenario,
};
pub use stream::{
    ControlStream, DeadlineTcpStream, TcpControlStream, TlsControlStream, clear_e2e_read_deadline,
    read_frame_sync, report_e2e_cleanup_error, write_frame_sync, write_msg,
};
pub use tls::{
    ControlTlsConfig, ControlTlsMode, complete_tls_handshake, control_tls_config, dial_tcp,
    fingerprint_verified_tls_config, is_loopback_endpoint, join_host_port, parse_tls_fingerprint,
    server_name_for_address, server_name_for_host, split_host_port, verify_pinned_certs,
};

/// Default per-operation read timeout matching `cmd/e2e`'s `readTimeout`.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Environment variables supplying account/server passwords when the
/// corresponding CLI flags are omitted.
pub const PASSWORD_ENV: [(&str, &str); 4] = [
    ("alice-pass", "E2E_ALICE_PASS"),
    ("bob-pass", "E2E_BOB_PASS"),
    ("admin-pass", "E2E_ADMIN_PASS"),
    ("server-password", "E2E_SERVER_PASS"),
];

/// E2E checklist runner options matching `cmd/e2e`'s CLI flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub authorization_model: String,
    pub addr: String,
    pub query_addr: String,
    pub health_url: String,
    pub udp_addr: String,
    pub file_addr: String,
    pub alice_uid: String,
    pub alice_pass: String,
    pub alice_nickname: String,
    pub bob_uid: String,
    pub bob_pass: String,
    pub admin_uid: String,
    pub admin_pass: String,
    pub server_pass: String,
    pub file_payload: i64,
    pub tls_verify: bool,
    pub tls_pin: String,
    pub tls_insecure: bool,
    pub chaos: bool,
    pub chaos_stop_cmd: String,
    pub chaos_start_cmd: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            authorization_model: AUTHORIZATION_MODEL_ROLES_V1.to_owned(),
            addr: format!("127.0.0.1{DEFAULT_TCP_ADDR}"),
            query_addr: DEFAULT_QUERY_ADDR.to_owned(),
            health_url: format!("http://127.0.0.1{DEFAULT_HEALTH_ADDR}"),
            udp_addr: format!("127.0.0.1{DEFAULT_UDP_ADDR}"),
            file_addr: format!("127.0.0.1{DEFAULT_FILE_ADDR}"),
            alice_uid: String::new(),
            alice_pass: String::new(),
            alice_nickname: "alice".to_owned(),
            bob_uid: String::new(),
            bob_pass: String::new(),
            admin_uid: String::new(),
            admin_pass: String::new(),
            server_pass: String::new(),
            file_payload: 64 * 1024,
            tls_verify: false,
            tls_pin: String::new(),
            tls_insecure: false,
            chaos: false,
            chaos_stop_cmd: "docker compose stop postgres".to_owned(),
            chaos_start_cmd: "docker compose start postgres".to_owned(),
        }
    }
}

impl Options {
    /// Extracts the selected TLS control-channel mode.
    #[must_use]
    pub fn tls_mode(&self) -> ControlTlsMode {
        ControlTlsMode {
            verify: self.tls_verify,
            pin: self.tls_pin.clone(),
            insecure: self.tls_insecure,
        }
    }
}

/// Parsed CLI flags for `noxa-e2e`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedArgs {
    Help,
    Run {
        options: Box<Options>,
        explicit_flags: HashSet<String>,
    },
}

fn parse_go_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoIntError {
    Syntax,
    Range,
}

impl GoIntError {
    fn as_go_flag_message(self) -> &'static str {
        match self {
            Self::Syntax => "parse error",
            Self::Range => "value out of range",
        }
    }
}

fn parse_go_int64(s: &str) -> Result<i64, GoIntError> {
    if s.is_empty() {
        return Err(GoIntError::Syntax);
    }
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    if rest.is_empty() {
        return Err(GoIntError::Syntax);
    }
    let (radix, digits, saw_prefix) =
        if let Some(r) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
            (16u32, r, true)
        } else if let Some(r) = rest.strip_prefix("0b").or_else(|| rest.strip_prefix("0B")) {
            (2u32, r, true)
        } else if let Some(r) = rest.strip_prefix("0o").or_else(|| rest.strip_prefix("0O")) {
            (8u32, r, true)
        } else if rest.starts_with('0') && rest.len() > 1 {
            (8u32, &rest[1..], true)
        } else {
            (10u32, rest, false)
        };
    if digits.is_empty() {
        return Err(GoIntError::Syntax);
    }
    let mut clean = String::with_capacity(digits.len());
    let mut prev_underscore = false;
    for (idx, b) in digits.bytes().enumerate() {
        if b == b'_' {
            if (idx == 0 && !saw_prefix) || prev_underscore || idx + 1 == digits.len() {
                return Err(GoIntError::Syntax);
            }
            prev_underscore = true;
        } else {
            if !b.is_ascii() || !(b as char).is_digit(radix) {
                return Err(GoIntError::Syntax);
            }
            prev_underscore = false;
            clean.push(b as char);
        }
    }
    if clean.is_empty() {
        return Err(GoIntError::Syntax);
    }
    let mag = u64::from_str_radix(&clean, radix).map_err(|_| GoIntError::Range)?;
    if neg {
        if mag == (i64::MAX as u64) + 1 {
            Ok(i64::MIN)
        } else if mag <= i64::MAX as u64 {
            Ok(-(mag as i64))
        } else {
            Err(GoIntError::Range)
        }
    } else {
        i64::try_from(mag).map_err(|_| GoIntError::Range)
    }
}

/// Parses `noxa-e2e` CLI flags matching Go's `flag.CommandLine` syntax and
/// error wording.
pub fn parse_args(args: &[String]) -> Result<ParsedArgs, String> {
    let mut opts = Options::default();
    let mut explicit = HashSet::new();
    let mut i = 0usize;

    while i < args.len() {
        let arg = &args[i];
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        if arg == "--" {
            break;
        }
        let stripped = arg.strip_prefix("--").unwrap_or(&arg[1..]);
        if stripped.is_empty() || stripped.starts_with('-') || stripped.starts_with('=') {
            return Err(format!("bad flag syntax: {arg}"));
        }
        let (name, inline_val) = match stripped.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (stripped, None),
        };
        match name {
            "h" | "help" => return Ok(ParsedArgs::Help),
            "tls" | "tls-insecure" | "chaos" => {
                let parsed = match inline_val {
                    None => true,
                    Some(v) => parse_go_bool(v).ok_or_else(|| {
                        format!(
                            "invalid boolean value {} for -{name}: parse error",
                            quote(v.as_bytes())
                        )
                    })?,
                };
                match name {
                    "tls" => opts.tls_verify = parsed,
                    "tls-insecure" => opts.tls_insecure = parsed,
                    "chaos" => opts.chaos = parsed,
                    _ => unreachable!(),
                }
                explicit.insert(name.to_owned());
                i += 1;
            }
            "authorization-model"
            | "addr"
            | "query-addr"
            | "health-url"
            | "udp-addr"
            | "file-addr"
            | "alice-uid"
            | "alice-pass"
            | "alice-nick"
            | "bob-uid"
            | "bob-pass"
            | "admin-uid"
            | "admin-pass"
            | "server-password"
            | "tls-fingerprint"
            | "chaos-stop-cmd"
            | "chaos-start-cmd" => {
                let val = if let Some(v) = inline_val {
                    i += 1;
                    v.to_owned()
                } else if i + 1 < args.len() {
                    let v = args[i + 1].clone();
                    i += 2;
                    v
                } else {
                    return Err(format!("flag needs an argument: -{name}"));
                };
                match name {
                    "authorization-model" => opts.authorization_model = val,
                    "addr" => opts.addr = val,
                    "query-addr" => opts.query_addr = val,
                    "health-url" => opts.health_url = val,
                    "udp-addr" => opts.udp_addr = val,
                    "file-addr" => opts.file_addr = val,
                    "alice-uid" => opts.alice_uid = val,
                    "alice-pass" => opts.alice_pass = val,
                    "alice-nick" => opts.alice_nickname = val,
                    "bob-uid" => opts.bob_uid = val,
                    "bob-pass" => opts.bob_pass = val,
                    "admin-uid" => opts.admin_uid = val,
                    "admin-pass" => opts.admin_pass = val,
                    "server-password" => opts.server_pass = val,
                    "tls-fingerprint" => opts.tls_pin = val,
                    "chaos-stop-cmd" => opts.chaos_stop_cmd = val,
                    "chaos-start-cmd" => opts.chaos_start_cmd = val,
                    _ => unreachable!(),
                }
                explicit.insert(name.to_owned());
            }
            "file-payload" => {
                let raw = if let Some(v) = inline_val {
                    i += 1;
                    v.to_owned()
                } else if i + 1 < args.len() {
                    let v = args[i + 1].clone();
                    i += 2;
                    v
                } else {
                    return Err("flag needs an argument: -file-payload".to_owned());
                };
                opts.file_payload = parse_go_int64(&raw).map_err(|err| {
                    format!(
                        "invalid value {} for flag -file-payload: {}",
                        quote(raw.as_bytes()),
                        err.as_go_flag_message()
                    )
                })?;
                explicit.insert(name.to_owned());
            }
            _ => return Err(format!("flag provided but not defined: -{name}")),
        }
    }

    Ok(ParsedArgs::Run {
        options: Box::new(opts),
        explicit_flags: explicit,
    })
}

/// Fills password fields not explicitly set on the command line from their
/// environment variables. An explicit flag (even empty) wins.
pub fn apply_password_env(
    opts: &mut Options,
    explicit: &HashSet<String>,
    env: impl Fn(&str) -> String,
) {
    if !explicit.contains("alice-pass") {
        opts.alice_pass = env("E2E_ALICE_PASS");
    }
    if !explicit.contains("bob-pass") {
        opts.bob_pass = env("E2E_BOB_PASS");
    }
    if !explicit.contains("admin-pass") {
        opts.admin_pass = env("E2E_ADMIN_PASS");
    }
    if !explicit.contains("server-password") {
        opts.server_pass = env("E2E_SERVER_PASS");
    }
}

/// Exact usage text matching Go's `flag.Usage` for `cmd/e2e`.
#[must_use]
pub fn usage(program: &str) -> String {
    format!(
        concat!(
            "Usage of {program}:\n",
            "  -addr string\n    \tcontrol channel address (default \"127.0.0.1{tcp}\")\n",
            "  -admin-pass string\n    \tadmin's password (or $E2E_ADMIN_PASS)\n",
            "  -admin-uid string\n    \tadmin's unique ID (ServerQuery)\n",
            "  -alice-nick string\n    \talice's account nickname (nickname-login check) (default \"alice\")\n",
            "  -alice-pass string\n    \talice's password (or $E2E_ALICE_PASS; prefer the environment so it stays out of the process list)\n",
            "  -alice-uid string\n    \talice's unique ID\n",
            "  -authorization-model string\n    \trequired authorization model (roles-v1) (default \"roles-v1\")\n",
            "  -bob-pass string\n    \tbob's password (or $E2E_BOB_PASS)\n",
            "  -bob-uid string\n    \tbob's unique ID\n",
            "  -chaos\n    \tadditionally run the database chaos drill (467): stops PostgreSQL mid-traffic and verifies recovery (needs Docker; disruptive)\n",
            "  -chaos-start-cmd string\n    \tcommand that brings the database back up (split on whitespace, run without a shell) (default \"docker compose start postgres\")\n",
            "  -chaos-stop-cmd string\n    \tcommand that takes the database down (split on whitespace, run without a shell) (default \"docker compose stop postgres\")\n",
            "  -file-addr string\n    \tfile-transfer address (fallback; the port from the init response wins) (default \"127.0.0.1{file}\")\n",
            "  -file-payload int\n    \tupload test payload size in bytes (default 65536)\n",
            "  -health-url string\n    \thealth endpoint base URL (default \"http://127.0.0.1{health}\")\n",
            "  -query-addr string\n    \tServerQuery address (default \"{query}\")\n",
            "  -server-password string\n    \tglobal server password (if set; or $E2E_SERVER_PASS)\n",
            "  -tls\n    \tdial the control channel with TLS 1.3 and verify the server with system roots\n",
            "  -tls-fingerprint string\n    \tdial the control channel with TLS 1.3 and require this SHA-256 certificate fingerprint\n",
            "  -tls-insecure\n    \tdial with unverified TLS 1.3 (explicit loopback-only test mode)\n",
            "  -udp-addr string\n    \tUDP media address (default \"127.0.0.1{udp}\")\n",
        ),
        program = program,
        tcp = DEFAULT_TCP_ADDR,
        file = DEFAULT_FILE_ADDR,
        health = DEFAULT_HEALTH_ADDR,
        query = DEFAULT_QUERY_ADDR,
        udp = DEFAULT_UDP_ADDR,
    )
}

/// Validates TLS and required credential CLI flags (exit code 2 on error).
pub fn validate_cli_options(opts: &Options) -> Result<(), String> {
    control_tls_config(&opts.addr, &opts.tls_mode())?;
    let required: [(&str, &str, Option<&str>); 6] = [
        ("alice-uid", &opts.alice_uid, None),
        ("alice-pass", &opts.alice_pass, Some("E2E_ALICE_PASS")),
        ("bob-uid", &opts.bob_uid, None),
        ("bob-pass", &opts.bob_pass, Some("E2E_BOB_PASS")),
        ("admin-uid", &opts.admin_uid, None),
        ("admin-pass", &opts.admin_pass, Some("E2E_ADMIN_PASS")),
    ];
    for (name, val, env_name) in required {
        if val.is_empty() {
            if let Some(env) = env_name {
                return Err(format!("-{name} or ${env} is required"));
            }
            return Err(format!("-{name} is required"));
        }
    }
    Ok(())
}

/// Validates profile options and runs the checklist, returning exit code
/// (0 = all passed, 1 = check failed, 2 = invalid profile options).
pub fn run_checks(o: Options, stdout: &mut impl Write) -> i32 {
    if let Err(err) = validate_e2e_profile(&o) {
        let _ = writeln!(stdout, "FAIL options: {err}");
        return 2;
    }
    run_role_checks(o, stdout)
}

/// CLI entrypoint returning process exit code (0, 1, or 2).
pub fn cli_main(
    program: &str,
    args: &[String],
    env: impl Fn(&str) -> String,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> i32 {
    let (mut opts, explicit) = match parse_args(args) {
        Ok(ParsedArgs::Help) => {
            let _ = write!(stderr, "{}", usage(program));
            return 0;
        }
        Ok(ParsedArgs::Run {
            options,
            explicit_flags,
        }) => (*options, explicit_flags),
        Err(err) => {
            let _ = writeln!(stderr, "{err}");
            let _ = write!(stderr, "{}", usage(program));
            return 2;
        }
    };

    apply_password_env(&mut opts, &explicit, env);

    if let Err(err) = validate_cli_options(&opts) {
        let _ = writeln!(stderr, "e2e: {err}");
        return 2;
    }

    run_checks(opts, stdout)
}
