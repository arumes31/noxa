//! Headless noXa client simulator for load testing (port of `cmd/loadtest`).

pub mod nacl;
pub mod protocol;
pub mod relay;
pub mod role_protocol;
pub mod tls;
pub mod webrtc_client;

use std::collections::{BTreeMap, HashSet};
use std::fmt::{self, Write as _};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use noxa_config::{DEFAULT_TCP_ADDR, DEFAULT_UDP_ADDR, GoDuration, parse_go_duration};
use noxa_gocompat_strconv::quote;
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, AuthResponse, Authenticate, IceCandidate, JoinChannel,
    MSG_AUTH_RESPONSE, MSG_AUTHENTICATE, MSG_CHANNEL_KEY, MSG_CHAT_SEND, MSG_ERROR, MSG_EVENT,
    MSG_ICE_CANDIDATE, MSG_JOIN_CHANNEL, MSG_PING, MSG_PONG, MSG_SNAPSHOT, MSG_WEBRTC_OFFER,
    MessageType, Ping, Pong, UDP_MSG_PING, decode,
};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio_rustls::TlsConnector;

pub use protocol::{
    ControlWriter, FrameReader, ProtocolError, read_frame_async, read_of_type,
    read_rtp_identifiers, read_webrtc_answer, write_frame_async,
};
pub use role_protocol::{
    LoadChat, await_role_join, await_role_join_with_timeouts, selected_authorization_model,
    snapshot_has_member, validate_authorization_model,
};
pub use tls::{
    ControlTlsConfig, control_tls_config, fingerprint_verified_tls_config, is_loopback_endpoint,
    parse_tls_fingerprint, server_name_for_address, server_name_for_host, split_host_port,
    verify_pinned_certs,
};
pub use webrtc_client::{OpusPublisher, answer_renegotiation, start_opus_publisher};

/// Load-test parameters matching `cmd/loadtest`'s CLI flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub addr: String,
    pub udp_addr: String,
    pub clients: i64,
    pub duration: GoDuration,
    pub ramp: GoDuration,
    pub unique_id: String,
    pub password: String,
    pub channel: i64,
    pub udp: bool,
    pub anonymous: bool,
    pub tls_verify: bool,
    pub tls_pin: String,
    pub tls_insecure: bool,
    pub webrtc: bool,
    pub relay_only: bool,
    pub authorization_model: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            addr: format!("127.0.0.1{DEFAULT_TCP_ADDR}"),
            udp_addr: format!("127.0.0.1{DEFAULT_UDP_ADDR}"),
            clients: 10,
            duration: GoDuration::from_secs(30),
            ramp: GoDuration::from_secs(5),
            unique_id: String::new(),
            password: String::new(),
            channel: 1,
            udp: false,
            anonymous: false,
            tls_verify: false,
            tls_pin: String::new(),
            tls_insecure: false,
            webrtc: false,
            relay_only: false,
            authorization_model: AUTHORIZATION_MODEL_ROLES_V1.to_owned(),
        }
    }
}

/// Parsed CLI result matching Go's `flag.Parse()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedArgs {
    Help,
    Run(Box<Options>),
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

/// Parses `noxa-loadtest` CLI flags matching Go's `flag.CommandLine` syntax
/// and error wording.
pub fn parse_args(args: &[String]) -> Result<ParsedArgs, String> {
    let mut opts = Options::default();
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
            "udp" | "anonymous" | "tls" | "tls-insecure" | "webrtc" | "ice-relay-only" => {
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
                    "udp" => opts.udp = parsed,
                    "anonymous" => opts.anonymous = parsed,
                    "tls" => opts.tls_verify = parsed,
                    "tls-insecure" => opts.tls_insecure = parsed,
                    "webrtc" => opts.webrtc = parsed,
                    "ice-relay-only" => opts.relay_only = parsed,
                    _ => unreachable!(),
                }
                i += 1;
            }
            "addr"
            | "udp-addr"
            | "unique-id"
            | "password"
            | "tls-fingerprint"
            | "authorization-model" => {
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
                    "addr" => opts.addr = val,
                    "udp-addr" => opts.udp_addr = val,
                    "unique-id" => opts.unique_id = val,
                    "password" => opts.password = val,
                    "tls-fingerprint" => opts.tls_pin = val,
                    "authorization-model" => opts.authorization_model = val,
                    _ => unreachable!(),
                }
            }
            "clients" | "channel" => {
                let raw = if let Some(v) = inline_val {
                    i += 1;
                    v.to_owned()
                } else if i + 1 < args.len() {
                    let v = args[i + 1].clone();
                    i += 2;
                    v
                } else {
                    return Err(format!("flag needs an argument: -{name}"));
                };
                let v = parse_go_int64(&raw).map_err(|err| {
                    format!(
                        "invalid value {} for flag -{name}: {}",
                        quote(raw.as_bytes()),
                        err.as_go_flag_message()
                    )
                })?;
                match name {
                    "clients" => opts.clients = v,
                    "channel" => opts.channel = v,
                    _ => unreachable!(),
                }
            }
            "duration" | "ramp" => {
                let raw = if let Some(v) = inline_val {
                    i += 1;
                    v.to_owned()
                } else if i + 1 < args.len() {
                    let v = args[i + 1].clone();
                    i += 2;
                    v
                } else {
                    return Err(format!("flag needs an argument: -{name}"));
                };
                let d = parse_go_duration(&raw).map_err(|_| {
                    format!(
                        "invalid value {} for flag -{name}: parse error",
                        quote(raw.as_bytes())
                    )
                })?;
                match name {
                    "duration" => opts.duration = d,
                    "ramp" => opts.ramp = d,
                    _ => unreachable!(),
                }
            }
            _ => return Err(format!("flag provided but not defined: -{name}")),
        }
    }

    Ok(ParsedArgs::Run(Box::new(opts)))
}

/// Exact usage text matching Go's `flag.Usage` for `cmd/loadtest`.
#[must_use]
pub fn usage(program: &str) -> String {
    format!(
        concat!(
            "Usage of {program}:\n",
            "  -addr string\n    \tcontrol channel address (default \"127.0.0.1{tcp}\")\n",
            "  -anonymous\n    \tconnect as anonymous guests (loadtest-N nicknames; -unique-id/-password not needed)\n",
            "  -authorization-model string\n    \trequired server authorization model (roles-v1) (default \"roles-v1\")\n",
            "  -channel int\n    \tchannel ID to join (0 = don't join) (default 1)\n",
            "  -clients int\n    \tnumber of simulated clients (default 10)\n",
            "  -duration duration\n    \tload duration (default 30s)\n",
            "  -ice-relay-only\n    \trequire TURN relay candidates (for the Toxiproxy chaos profile)\n",
            "  -password string\n    \taccount password\n",
            "  -ramp duration\n    \tramp-up period over which clients start (default 5s)\n",
            "  -tls\n    \tdial with TLS 1.3 and verify the server with system roots\n",
            "  -tls-fingerprint string\n    \tdial with TLS 1.3 and require this SHA-256 certificate fingerprint\n",
            "  -tls-insecure\n    \tdial with unverified TLS 1.3 (explicit loopback-only test mode)\n",
            "  -udp\n    \talso send UDP pings to exercise the UDP path\n",
            "  -udp-addr string\n    \tUDP media address (with -udp) (default \"127.0.0.1{udp}\")\n",
            "  -unique-id string\n    \taccount unique ID (shared by all clients)\n",
            "  -webrtc\n    \tpublish a continuous Opus RTP stream from every simulated client\n",
        ),
        program = program,
        tcp = DEFAULT_TCP_ADDR,
        udp = DEFAULT_UDP_ADDR,
    )
}

/// Validates CLI options before starting the load run (exit code 2 on error).
pub fn validate_cli_options(opts: &Options) -> Result<(), String> {
    control_tls_config(opts)?;
    if !opts.anonymous && (opts.unique_id.is_empty() || opts.password.is_empty()) {
        return Err("-unique-id and -password are required (or use -anonymous)".to_owned());
    }
    if opts.clients < 1 {
        return Err("-clients must be >= 1".to_owned());
    }
    Ok(())
}

/// Fixed, secret-free classification of one client's authentication failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthFailure {
    pub stage: String,
    pub category: String,
    pub server_code: u16,
    pub has_code: bool,
}

impl fmt::Display for AuthFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "stage={} category={}", self.stage, self.category)?;
        if self.has_code {
            write!(f, " server_code={}", self.server_code)?;
        }
        Ok(())
    }
}

/// Accumulated load-test metrics across all simulated clients.
#[derive(Default)]
pub struct Stats {
    pub connects_ok: AtomicI64,
    pub connects_fail: AtomicI64,
    pub auth_ok: AtomicI64,
    pub auth_fail: AtomicI64,
    auth_failures: Mutex<BTreeMap<usize, AuthFailure>>,
    pub session_fail: AtomicI64,
    pub chat_sent: AtomicI64,
    pub chat_recv: AtomicI64,
    chat_confirmed: Mutex<HashSet<usize>>,
    pub chat_participants: AtomicI64,
    pub pongs: AtomicI64,
    pub webrtc_ok: AtomicI64,
    pub webrtc_fail: AtomicI64,
    pub rtp_sent: AtomicI64,
    rtp_senders: Mutex<HashSet<usize>>,
    pub rtp_send_participants: AtomicI64,
    pub rtp_recv: AtomicI64,
    pub rtp_receivers: AtomicI64,
    receiver_packets: Mutex<BTreeMap<usize, i64>>,
    /// Buckets: <10ms, <50ms, <100ms, <500ms, <1s, >=1s.
    pub auth_latency: [AtomicI64; 6],
}

impl Stats {
    /// Creates a new zeroed [`Stats`] accumulator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Retains fixed classifications, never credentials, peer messages,
    /// decoded payloads, or arbitrary transport error text. At most one
    /// failure is recorded per client index.
    pub fn record_auth_failure(&self, index: usize, stage: &str, err: Option<&ProtocolError>) {
        let mut failure = AuthFailure {
            stage: stage.to_owned(),
            category: "transport".to_owned(),
            server_code: 0,
            has_code: false,
        };
        match err {
            Some(ProtocolError::ServerReply { code }) => {
                failure.category = "server_error".to_owned();
                failure.server_code = *code;
                failure.has_code = true;
            }
            Some(ProtocolError::MalformedServerReply) => {
                failure.category = "malformed_response".to_owned();
            }
            Some(ProtocolError::AuthorizationModelMismatch) => {
                failure.category = "authorization_model_mismatch".to_owned();
            }
            Some(e) if stage == "decode" => {
                let _ = e;
                failure.category = "malformed_response".to_owned();
            }
            Some(e) if e.is_timeout() && stage != "rejected" => {
                failure.category = "timeout".to_owned();
            }
            _ if stage == "decode" => {
                failure.category = "malformed_response".to_owned();
            }
            _ if stage == "rejected" => {
                failure.category = "rejected".to_owned();
            }
            _ => {}
        }
        let mut map = self.auth_failures.lock().expect("lock");
        if let std::collections::btree_map::Entry::Vacant(e) = map.entry(index) {
            e.insert(failure);
            self.auth_fail.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Returns the recorded auth failure for client `index`, if any.
    #[must_use]
    pub fn auth_failure(&self, index: usize) -> Option<AuthFailure> {
        self.auth_failures
            .lock()
            .expect("lock")
            .get(&index)
            .cloned()
    }

    /// Records one sent RTP packet for client `index`.
    pub fn record_sent_rtp(&self, index: usize) {
        let mut set = self.rtp_senders.lock().expect("lock");
        if set.insert(index) {
            self.rtp_send_participants.fetch_add(1, Ordering::Relaxed);
        }
        self.rtp_sent.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one received RTP packet for client `index`.
    pub fn record_received_rtp(&self, index: usize) {
        let mut map = self.receiver_packets.lock().expect("lock");
        let entry = map.entry(index).or_insert_with(|| {
            self.rtp_receivers.fetch_add(1, Ordering::Relaxed);
            0
        });
        *entry += 1;
        self.rtp_recv.fetch_add(1, Ordering::Relaxed);
    }

    /// Records confirmation of client `index`'s first encrypted self-echo.
    pub fn record_chat_confirmed(&self, index: usize) {
        let mut set = self.chat_confirmed.lock().expect("lock");
        if set.insert(index) {
            self.chat_participants.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records an auth round-trip latency into the six Go histogram buckets.
    pub fn bucket_latency(&self, d: Duration) {
        let idx = if d < Duration::from_millis(10) {
            0
        } else if d < Duration::from_millis(50) {
            1
        } else if d < Duration::from_millis(100) {
            2
        } else if d < Duration::from_millis(500) {
            3
        } else if d < Duration::from_secs(1) {
            4
        } else {
            5
        };
        self.auth_latency[idx].fetch_add(1, Ordering::Relaxed);
    }

    /// Fails closed on missing clients as well as explicitly counted errors.
    /// Successful local RTP writes do not establish delivery through the SFU.
    pub fn result(&self, opts: &Options) -> Result<(), String> {
        let want = opts.clients;
        if self.connects_ok.load(Ordering::Relaxed) != want
            || self.connects_fail.load(Ordering::Relaxed) != 0
            || self.auth_ok.load(Ordering::Relaxed) != want
            || self.auth_fail.load(Ordering::Relaxed) != 0
        {
            return Err(
                "not all requested clients connected and authenticated successfully".into(),
            );
        }
        if self.session_fail.load(Ordering::Relaxed) != 0 {
            return Err("one or more control sessions failed before the requested duration".into());
        }
        if selected_authorization_model(opts) == AUTHORIZATION_MODEL_ROLES_V1
            && self.chat_participants.load(Ordering::Relaxed) != want
        {
            return Err(
                "encrypted chat acceptance was not observed for every requested client".into(),
            );
        }
        if opts.webrtc {
            if self.webrtc_ok.load(Ordering::Relaxed) != want
                || self.webrtc_fail.load(Ordering::Relaxed) != 0
                || self.rtp_sent.load(Ordering::Relaxed) == 0
                || self.rtp_send_participants.load(Ordering::Relaxed) != want
            {
                return Err(
                    "not all requested clients established WebRTC and published RTP successfully"
                        .into(),
                );
            }
            if opts.channel != 0
                && opts.clients > 1
                && self.rtp_receivers.load(Ordering::Relaxed) != want
            {
                return Err("RTP reception was not observed on every requested client".into());
            }
        }
        Ok(())
    }

    /// Formats the final loadtest report matching `cmd/loadtest`'s `stats.print`.
    #[must_use]
    pub fn format_report(&self, opts: &Options) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "--- loadtest report ---");
        let _ = writeln!(
            out,
            "clients={} duration={} ramp={} authorization_model={}",
            opts.clients, opts.duration, opts.ramp, opts.authorization_model
        );
        let _ = writeln!(
            out,
            "connects: ok={} fail={}",
            self.connects_ok.load(Ordering::Relaxed),
            self.connects_fail.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            out,
            "auth:     ok={} fail={}",
            self.auth_ok.load(Ordering::Relaxed),
            self.auth_fail.load(Ordering::Relaxed)
        );
        let mut model_mismatch = false;
        let failures = self.auth_failures.lock().expect("lock");
        let n_clients = opts.clients.max(0) as usize;
        for i in 0..n_clients {
            if let Some(failure) = failures.get(&i) {
                let _ = writeln!(out, "auth_failure client={i} {failure}");
                model_mismatch =
                    model_mismatch || failure.category == "authorization_model_mismatch";
            }
        }
        drop(failures);
        if model_mismatch {
            let _ = writeln!(out, "the server must support authorization_model=roles-v1");
        }
        let _ = writeln!(
            out,
            "sessions: fail={}",
            self.session_fail.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            out,
            "chat:     sent={} received={}",
            self.chat_sent.load(Ordering::Relaxed),
            self.chat_recv.load(Ordering::Relaxed)
        );
        if selected_authorization_model(opts) == AUTHORIZATION_MODEL_ROLES_V1 {
            let _ = writeln!(
                out,
                "chat:     confirmed_clients={}",
                self.chat_participants.load(Ordering::Relaxed)
            );
        }
        let _ = writeln!(out, "pongs:    {}", self.pongs.load(Ordering::Relaxed));
        if opts.webrtc {
            let _ = writeln!(
                out,
                "webrtc:  ok={} fail={} opus_rtp_sent={} opus_rtp_received={} receivers={}",
                self.webrtc_ok.load(Ordering::Relaxed),
                self.webrtc_fail.load(Ordering::Relaxed),
                self.rtp_sent.load(Ordering::Relaxed),
                self.rtp_recv.load(Ordering::Relaxed),
                self.rtp_receivers.load(Ordering::Relaxed)
            );
            let recv = self.receiver_packets.lock().expect("lock");
            for i in 0..n_clients {
                let packets = recv.get(&i).copied().unwrap_or(0);
                let _ = writeln!(out, "receiver client={i} opus_rtp_received={packets}");
            }
        }
        let _ = writeln!(
            out,
            "auth latency (ms): <10={} <50={} <100={} <500={} <1000={} >=1000={}",
            self.auth_latency[0].load(Ordering::Relaxed),
            self.auth_latency[1].load(Ordering::Relaxed),
            self.auth_latency[2].load(Ordering::Relaxed),
            self.auth_latency[3].load(Ordering::Relaxed),
            self.auth_latency[4].load(Ordering::Relaxed),
            self.auth_latency[5].load(Ordering::Relaxed),
        );
        out
    }
}

/// Prints the server TLS fingerprint at most once per process.
static LOGGED_FP: AtomicBool = AtomicBool::new(false);

/// Executes the load test: starts `opts.clients` simulated clients staggered
/// over `opts.ramp`, runs for `opts.duration`, and checks `stats.result`.
pub async fn run(opts: Options, stats: Arc<Stats>) -> Result<(), String> {
    validate_authorization_model(&opts.authorization_model)?;

    let duration_ns = opts.duration.as_nanos().max(0) as u64;
    let duration = Duration::from_nanos(duration_ns);
    let ramp_ns = opts.ramp.as_nanos().max(0) as u64;

    let (cancel_tx, cancel_rx) = watch::channel(duration_ns == 0);
    let timer_handle = if duration_ns > 0 {
        let timeout_tx = cancel_tx.clone();
        Some(tokio::spawn(async move {
            tokio::time::sleep(duration).await;
            let _ = timeout_tx.send(true);
        }))
    } else {
        None
    };

    // Account clients share an IP and principal. Serialize only authentication
    // so their in-flight verifications respect the server's login limiter.
    let login_gate = if opts.anonymous {
        None
    } else {
        Some(Arc::new(Semaphore::new(1)))
    };

    // Build the verified TLS configuration once per run so simulated clients
    // do not reload the native system certificate store during the ramp.
    let shared_tls = control_tls_config(&opts)?.map(Arc::new);

    let n_clients = opts.clients.max(0) as usize;
    let mut handles = Vec::with_capacity(n_clients);
    let mut ramp_rx = cancel_rx.clone();

    for i in 0..n_clients {
        if ramp_ns > 0 && i > 0 && opts.clients > 0 {
            let delay = Duration::from_nanos(ramp_ns / (opts.clients as u64));
            let stopped = tokio::select! {
                _ = ramp_rx.changed() => *ramp_rx.borrow(),
                _ = tokio::time::sleep(delay) => *ramp_rx.borrow(),
            };
            if stopped {
                break;
            }
        }
        let client_opts = opts.clone();
        let client_stats = Arc::clone(&stats);
        let client_cancel = cancel_rx.clone();
        let client_gate = login_gate.clone();
        let client_tls = shared_tls.clone();
        handles.push(tokio::spawn(async move {
            simulate_client_with_tls(
                client_cancel,
                client_opts,
                client_stats,
                i,
                client_gate,
                client_tls,
            )
            .await;
        }));
    }

    for handle in handles {
        let _ = handle.await;
    }
    let _ = cancel_tx.send(true);
    if let Some(h) = timer_handle {
        h.abort();
    }
    stats.result(&opts)
}

enum ControlStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

async fn dial_control(
    opts: &Options,
    preloaded_tls: Option<&Arc<ControlTlsConfig>>,
) -> Result<ControlStream, String> {
    let owned_tls;
    let tls_cfg: Option<&ControlTlsConfig> = match preloaded_tls {
        Some(cfg) => Some(cfg.as_ref()),
        None => {
            owned_tls = control_tls_config(opts)?;
            owned_tls.as_ref()
        }
    };
    let tcp = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(&opts.addr))
        .await
        .map_err(|_| "connect timeout".to_owned())?
        .map_err(|e| e.to_string())?;
    let Some(tls_cfg) = tls_cfg else {
        return Ok(ControlStream::Plain(tcp));
    };
    let connector = TlsConnector::from(Arc::clone(&tls_cfg.config));
    let tls_stream = tokio::time::timeout(
        Duration::from_secs(5),
        connector.connect(tls_cfg.server_name.clone(), tcp),
    )
    .await
    .map_err(|_| "TLS handshake timeout".to_owned())?
    .map_err(|e| e.to_string())?;
    if !LOGGED_FP.swap(true, Ordering::AcqRel)
        && let Some(certs) = tls_stream.get_ref().1.peer_certificates()
        && let Some(leaf) = certs.first()
    {
        println!(
            "loadtest: server TLS fingerprint: {}",
            noxa_tlscert::fingerprint_der(leaf.as_ref())
        );
    }
    Ok(ControlStream::Tls(Box::new(tls_stream)))
}

/// Runs one simulated client connection lifecycle.
pub async fn simulate_client(
    cancel_rx: watch::Receiver<bool>,
    opts: Options,
    stats: Arc<Stats>,
    index: usize,
    login_gate: Option<Arc<Semaphore>>,
) {
    simulate_client_with_tls(cancel_rx, opts, stats, index, login_gate, None).await;
}

async fn simulate_client_with_tls(
    mut cancel_rx: watch::Receiver<bool>,
    opts: Options,
    stats: Arc<Stats>,
    index: usize,
    login_gate: Option<Arc<Semaphore>>,
    shared_tls: Option<Arc<ControlTlsConfig>>,
) {
    if validate_authorization_model(&opts.authorization_model).is_err() {
        stats.record_auth_failure(
            index,
            "model",
            Some(&ProtocolError::AuthorizationModelMismatch),
        );
        return;
    }
    let model = selected_authorization_model(&opts);
    let chat = if model == AUTHORIZATION_MODEL_ROLES_V1 {
        match LoadChat::new() {
            Ok(c) => Some(Arc::new(c)),
            Err(e) => {
                stats.record_auth_failure(index, "keys", Some(&ProtocolError::Message(e)));
                return;
            }
        }
    } else {
        None
    };

    // Do not open waiting sockets: the server's authentication deadline starts
    // when it accepts a connection, before this client's turn in the gate.
    let mut login_permit = if let Some(ref gate) = login_gate {
        if *cancel_rx.borrow() {
            stats.record_auth_failure(index, "wait", Some(&ProtocolError::Timeout));
            return;
        }
        tokio::select! {
            permit = gate.clone().acquire_owned() => match permit {
                Ok(p) => Some(p),
                Err(_) => {
                    stats.record_auth_failure(index, "wait", Some(&ProtocolError::Timeout));
                    return;
                }
            },
            _ = cancel_rx.changed() => {
                stats.record_auth_failure(index, "wait", Some(&ProtocolError::Timeout));
                return;
            }
        }
    } else {
        None
    };

    let stream = match dial_control(&opts, shared_tls.as_ref()).await {
        Ok(s) => s,
        Err(_) => {
            stats.connects_fail.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };
    stats.connects_ok.fetch_add(1, Ordering::Relaxed);

    match stream {
        ControlStream::Plain(tcp) => {
            let (reader, writer) = tokio::io::split(tcp);
            run_client_session(
                reader,
                writer,
                cancel_rx,
                &opts,
                stats,
                index,
                model,
                chat,
                &mut login_permit,
            )
            .await;
        }
        ControlStream::Tls(tls) => {
            let (reader, writer) = tokio::io::split(*tls);
            run_client_session(
                reader,
                writer,
                cancel_rx,
                &opts,
                stats,
                index,
                model,
                chat,
                &mut login_permit,
            )
            .await;
        }
    }
}

#[derive(Deserialize)]
struct SimpleEvent {
    #[serde(rename = "type", default)]
    kind: String,
}

#[allow(clippy::too_many_arguments)]
async fn run_client_session<R, W>(
    reader: R,
    writer: W,
    mut cancel_rx: watch::Receiver<bool>,
    opts: &Options,
    stats: Arc<Stats>,
    index: usize,
    model: &str,
    chat: Option<Arc<LoadChat>>,
    login_permit: &mut Option<tokio::sync::OwnedSemaphorePermit>,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut reader = FrameReader::new(reader);
    let ctrl_writer = ControlWriter::with_cancel(writer, cancel_rx.clone());

    let mut auth_msg = if opts.anonymous {
        Authenticate {
            anonymous: true,
            nickname: format!("loadtest-{index}"),
            ..Authenticate::default()
        }
    } else {
        Authenticate {
            username: opts.unique_id.clone(),
            password: opts.password.clone(),
            ..Authenticate::default()
        }
    };
    if let Some(ref c) = chat {
        auth_msg.authorization_models = vec![model.to_owned()];
        auth_msg.x25519_public_key = c.public_key_base64();
    }

    let start = Instant::now();
    if let Err(err) = ctrl_writer.write_msg(MSG_AUTHENTICATE, &auth_msg).await {
        stats.record_auth_failure(index, "write", Some(&err));
        return;
    }
    let frame = match read_of_type(
        &mut reader,
        MSG_AUTH_RESPONSE,
        Duration::from_secs(5),
        |_| Ok(()),
    )
    .await
    {
        Ok(f) => f,
        Err(err) => {
            stats.record_auth_failure(index, "read", Some(&err));
            return;
        }
    };
    stats.bucket_latency(start.elapsed());

    let resp: AuthResponse = match decode(Some(&frame)) {
        Ok(r) => r,
        Err(err) => {
            stats.record_auth_failure(
                index,
                "decode",
                Some(&ProtocolError::Message(err.to_string())),
            );
            return;
        }
    };
    if !resp.ok {
        if !resp.authorization_model.is_empty() && resp.authorization_model != model {
            stats.record_auth_failure(
                index,
                "model",
                Some(&ProtocolError::AuthorizationModelMismatch),
            );
            return;
        }
        stats.record_auth_failure(index, "rejected", None);
        return;
    }
    if resp.authorization_model != model {
        stats.record_auth_failure(
            index,
            "model",
            Some(&ProtocolError::AuthorizationModelMismatch),
        );
        return;
    }
    stats.auth_ok.fetch_add(1, Ordering::Relaxed);
    drop(login_permit.take());

    if let Some(ref c) = chat {
        for key in &resp.chat_keys {
            if c.install(key).is_err() {
                stats.session_fail.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
    }

    // Consume the initial snapshot.
    if read_of_type(&mut reader, MSG_SNAPSHOT, Duration::from_secs(5), |f| {
        if let Some(ref c) = chat {
            c.observe(f)
        } else {
            Ok(())
        }
    })
    .await
    .is_err()
    {
        stats.session_fail.fetch_add(1, Ordering::Relaxed);
        return;
    }

    // Request channel membership; receiver evidence verifies media delivery.
    if opts.channel != 0 {
        if ctrl_writer
            .write_msg(
                MSG_JOIN_CHANNEL,
                &JoinChannel {
                    channel_id: opts.channel,
                    ack_requested: chat.is_some(),
                    ..JoinChannel::default()
                },
            )
            .await
            .is_err()
        {
            stats.session_fail.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if let Some(ref c) = chat
            && role_protocol::await_role_join_with_cancel(
                &mut reader,
                &ctrl_writer,
                c,
                &resp.client_id,
                opts.channel,
                &mut cancel_rx,
            )
            .await
            .is_err()
        {
            stats.session_fail.fetch_add(1, Ordering::Relaxed);
            return;
        }
    }

    let publisher = if opts.webrtc {
        let loopback = is_loopback_endpoint(&opts.addr);
        let chat_obs = chat.clone();
        match start_opus_publisher(
            &mut reader,
            &ctrl_writer,
            &resp.ice_servers,
            opts.relay_only,
            loopback,
            cancel_rx.clone(),
            Arc::clone(&stats),
            index,
            move |f| {
                if let Some(ref c) = chat_obs {
                    c.observe(f)
                } else {
                    Ok(())
                }
            },
        )
        .await
        {
            Ok(p) => Some(p),
            Err(err) => {
                eprintln!("loadtest: client {index}: WebRTC setup failed: {err}");
                stats.webrtc_fail.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
    } else {
        None
    };

    // Optional UDP pinger: one ping packet per second.
    let (udp_stop_tx, udp_stop_rx) = watch::channel(false);
    let udp_handle = if opts.udp {
        let addr = opts.udp_addr.clone();
        Some(tokio::spawn(udp_pinger(addr, udp_stop_rx)))
    } else {
        None
    };

    // Reader task: count pongs, decrypt/confirm chat events, handle pings/renegotiation.
    let (read_err_tx, mut read_err_rx) = mpsc::channel::<()>(1);
    let reader_writer = ctrl_writer.clone();
    let reader_stats = Arc::clone(&stats);
    let reader_chat = chat.clone();
    let reader_client_id = resp.client_id.clone();
    let reader_cancel = cancel_rx.clone();
    let reader_pc = publisher.as_ref().map(|p| Arc::clone(p.peer()));
    let reader_relay = publisher.as_ref().and_then(|p| p.relay().cloned());
    let reader_handle = tokio::spawn(async move {
        let res: Result<(), ProtocolError> = async {
            loop {
                let frame = reader.read_frame().await?;
                match MessageType(frame.msg_type) {
                    MSG_PONG => {
                        reader_stats.pongs.fetch_add(1, Ordering::Relaxed);
                    }
                    MSG_EVENT => {
                        if let Some(ref c) = reader_chat {
                            let (received, confirmed) = c
                                .receive(&frame, &reader_client_id)
                                .map_err(ProtocolError::Message)?;
                            if received {
                                reader_stats.chat_recv.fetch_add(1, Ordering::Relaxed);
                            }
                            if confirmed {
                                reader_stats.record_chat_confirmed(index);
                            }
                        } else if let Ok(ev) = serde_json::from_slice::<SimpleEvent>(&frame.payload)
                            && ev.kind == "chat"
                        {
                            reader_stats.chat_recv.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    MSG_ERROR => return Err(ProtocolError::ControlRejected),
                    MSG_CHANNEL_KEY => {
                        if let Some(ref c) = reader_chat {
                            c.observe(&frame)?;
                        }
                    }
                    MSG_PING => {
                        reader_writer.write_msg(MSG_PONG, &Pong).await?;
                    }
                    MSG_ICE_CANDIDATE => {
                        if let Some(ref pc) = reader_pc
                            && let Ok(mut cand) = decode::<IceCandidate>(Some(&frame))
                        {
                            if let Some(relay) = &reader_relay {
                                let Some(stand_in) = relay.remote_candidate(&cand.candidate).await
                                else {
                                    continue;
                                };
                                cand.candidate = stand_in;
                            }
                            let _ = pc.add_ice_candidate(
                                &cand.candidate,
                                Some(&cand.sdp_mid),
                                Some(cand.sdp_mline_index),
                            );
                        }
                    }
                    MSG_WEBRTC_OFFER => {
                        if let Some(ref pc) = reader_pc
                            && let Err(err) = answer_renegotiation(
                                &reader_writer,
                                pc,
                                reader_relay.as_deref(),
                                &frame,
                            )
                            .await
                        {
                            if !*reader_cancel.borrow() {
                                reader_stats.webrtc_fail.fetch_add(1, Ordering::Relaxed);
                            }
                            return Err(err);
                        }
                    }
                    _ => {}
                }
            }
        }
        .await;
        if let Err(err) = res
            && (!*reader_cancel.borrow() || matches!(err, ProtocolError::ControlRejected))
        {
            reader_stats.session_fail.fetch_add(1, Ordering::Relaxed);
        }
        let _ = read_err_tx.send(()).await;
    });

    let mut failed_initial = false;
    if let Some(ref c) = chat {
        match c.message() {
            Ok(msg) => {
                if ctrl_writer.write_msg(MSG_CHAT_SEND, &msg).await.is_err() {
                    stats.session_fail.fetch_add(1, Ordering::Relaxed);
                    failed_initial = true;
                } else {
                    stats.chat_sent.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(_) => {
                stats.session_fail.fetch_add(1, Ordering::Relaxed);
                failed_initial = true;
            }
        }
    }

    if !failed_initial {
        let mut chat_ticker = tokio::time::interval(Duration::from_secs(2));
        chat_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        chat_ticker.tick().await;
        let mut ping_ticker = tokio::time::interval(Duration::from_secs(5));
        ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ping_ticker.tick().await;

        loop {
            if *cancel_rx.borrow() {
                break;
            }
            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        break;
                    }
                }
                _ = read_err_rx.recv() => {
                    break;
                }
                _ = chat_ticker.tick() => {
                    let Some(ref c) = chat else { continue; };
                    match c.message() {
                        Ok(msg) => {
                            if ctrl_writer.write_msg(MSG_CHAT_SEND, &msg).await.is_err() {
                                if !*cancel_rx.borrow() {
                                    stats.session_fail.fetch_add(1, Ordering::Relaxed);
                                }
                                break;
                            }
                            stats.chat_sent.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            stats.session_fail.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                    }
                }
                _ = ping_ticker.tick() => {
                    if ctrl_writer.write_msg(MSG_PING, &Ping).await.is_err() {
                        if !*cancel_rx.borrow() {
                            stats.session_fail.fetch_add(1, Ordering::Relaxed);
                        }
                        break;
                    }
                }
            }
        }
    }

    let _ = udp_stop_tx.send(true);
    if let Some(h) = udp_handle {
        h.abort();
        let _ = h.await;
    }
    // Abort and await the reader BEFORE shutting down the writer so a stalled
    // reader write cannot hold `ctrl_writer`'s mutex across shutdown.
    reader_handle.abort();
    let _ = reader_handle.await;
    ctrl_writer.shutdown().await;
    if let Some(p) = publisher {
        p.close().await;
    }
}

async fn udp_pinger(addr: String, mut stop_rx: watch::Receiver<bool>) {
    let Ok(resolved) = tokio::net::lookup_host(&addr).await else {
        return;
    };
    // Prefer IPv4 addresses first, matching Go's `net.ResolveUDPAddr("udp", ...)`.
    let mut addrs: Vec<std::net::SocketAddr> = resolved.collect();
    addrs.sort_by_key(|a| a.is_ipv6());
    let mut connected = None;
    for target in addrs {
        let bind_addr = if target.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        if let Ok(sock) = UdpSocket::bind(bind_addr).await
            && sock.connect(target).await.is_ok()
        {
            connected = Some(sock);
            break;
        }
    }
    let Some(sock) = connected else {
        return;
    };
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    return;
                }
            }
            _ = ticker.tick() => {
                let _ = sock.send(&[UDP_MSG_PING]).await;
            }
        }
    }
}

/// CLI entrypoint returning process exit code (0 = success, 1 = run failed,
/// 2 = flag/validation error).
pub fn cli_main(
    program: &str,
    args: &[String],
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> i32 {
    let opts = match parse_args(args) {
        Ok(ParsedArgs::Help) => {
            let _ = write!(stderr, "{}", usage(program));
            return 0;
        }
        Ok(ParsedArgs::Run(o)) => *o,
        Err(err) => {
            let _ = writeln!(stderr, "{err}");
            let _ = write!(stderr, "{}", usage(program));
            return 2;
        }
    };

    if let Err(err) = validate_cli_options(&opts) {
        let _ = writeln!(stderr, "loadtest: {err}");
        return 2;
    }

    if opts.webrtc && opts.clients < 100 {
        let _ = writeln!(
            stderr,
            "loadtest: -webrtc is intended for the 100-client SFU profile; continuing with the requested smaller count"
        );
    }

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let _ = writeln!(stderr, "loadtest: runtime init failed: {err}");
            return 1;
        }
    };

    let stats = Arc::new(Stats::new());
    let result = rt.block_on(run(opts.clone(), Arc::clone(&stats)));
    let _ = write!(stdout, "{}", stats.format_report(&opts));
    if let Err(err) = result {
        let _ = writeln!(stderr, "loadtest: {err}");
        return 1;
    }
    0
}
