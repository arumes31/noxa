//! CLI argument parsing, `noxa://` protocol URL validation, updater supervisor
//! mode detection, and secret-free desktop diagnostics.

use std::fmt;
use std::path::PathBuf;

use noxa_client::desktop::{
    MINIMIZED_ARGUMENT, StartupMode, UPDATE_SUPERVISOR_ARGUMENT, deep_link_arg, detect_startup_mode,
};
use noxa_client::fs_util::user_config_dir;
use noxa_client::security::srv::server_address;
use noxa_client::tofu::normalize_server_addr;
use noxa_ui::{SOUND_CATALOG, SPEECH_CATALOG_DE, SPEECH_CATALOG_EN};
use serde::{Deserialize, Serialize};
use url::Url;

/// Usage banner printed for `--help` / `-h`.
pub const USAGE: &str = "\
noxa-client — noXa native Rust desktop client

USAGE:
    noxa-client [OPTIONS] [noxa://URL]

OPTIONS:
    --version, -version         Print build version and exit
    --licenses                  Print third-party licence notices and exit
    --help, -h                  Print this help text and exit
    --data-dir <PATH>           Override local client data/config directory
    --assets-dir <PATH>         Override local frontend audio assets directory
    --headless                  Run headless software egui event loop
    --max-frames <N>            Stop headless loop after N frames (default: 4)
    --minimized                 Start minimized/hidden to system tray
    --connect <ADDR>            Pre-populate / target server address (host[:port])
    --print-diagnostics         Print version, paths, audio catalogs, and capabilities
    --noxa-update-supervisor    Run updater supervisor handoff mode
";

/// Parsed `noxa://` protocol deep-link target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolUrl {
    /// Original validated `noxa://...` argument string.
    pub raw: String,
    /// Normalized `host:port` (or `host`) authority extracted from the URL.
    pub server_addr: String,
    /// Optional path (for example `/invite/12`).
    pub path: String,
    /// Optional fragment (for example invite token).
    pub fragment: Option<String>,
}

/// Validates and parses a `noxa://` protocol URL using
/// [`noxa_client::desktop::deep_link_arg`] and `url::Url`.
pub fn parse_protocol_url(raw: &str) -> Result<ProtocolUrl, String> {
    let accepted = deep_link_arg(raw);
    if accepted.is_empty() {
        return Err("invalid noxa:// protocol URL".to_owned());
    }
    let after_scheme = accepted
        .get(..7)
        .filter(|prefix| prefix.eq_ignore_ascii_case("noxa://"))
        .map(|_| &accepted[7..])
        .ok_or_else(|| "unsupported protocol scheme".to_owned())?;
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err("noxa:// URL must not contain userinfo credentials".to_owned());
    }
    let parsed = Url::parse(&accepted).map_err(|e| format!("invalid noxa:// URL: {e}"))?;
    if !parsed.scheme().eq_ignore_ascii_case("noxa") {
        return Err(format!("unsupported protocol scheme: {}", parsed.scheme()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("noxa:// URL must not contain userinfo credentials".to_owned());
    }
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "noxa:// URL requires a host".to_owned())?;
    if parsed.port() == Some(0) {
        return Err("noxa:// URL port must be 1..65535".to_owned());
    }
    let raw_addr = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let (normalized, _) =
        server_address(&raw_addr).map_err(|e| format!("invalid noxa:// server address: {e}"))?;
    let server_addr = if parsed.port().is_some() {
        normalize_server_addr(&normalized)
            .map_err(|e| format!("invalid noxa:// server address: {e}"))?
    } else {
        normalized
    };
    Ok(ProtocolUrl {
        raw: accepted,
        server_addr,
        path: parsed.path().to_owned(),
        fragment: parsed.fragment().map(str::to_owned),
    })
}

/// Runtime options for launching the desktop client host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientLaunchConfig {
    /// Override for the client data/config directory (`settings.json`,
    /// `known_servers.json`, `identities/`, `client.log`).
    pub data_dir: Option<PathBuf>,
    /// Optional override for the local audio/speech assets directory.
    pub assets_dir: Option<PathBuf>,
    /// Run deterministic software `egui::Context` headless frame loop.
    pub headless: bool,
    /// Number of frames to execute in headless mode (`0` = run until close).
    pub max_frames: usize,
    /// Start hidden/minimized to tray unless a deep link overrides visibility.
    pub minimized: bool,
    /// Optional `--connect <addr>` target.
    pub connect_addr: Option<String>,
    /// Optional `noxa://...` protocol URL argument.
    pub protocol_url: Option<ProtocolUrl>,
    /// Raw CLI arguments (excluding argv[0]) for `prepare_startup`.
    pub raw_args: Vec<String>,
    /// A window start skipped arguments it does not understand.
    pub arguments_ignored: bool,
}

impl Default for ClientLaunchConfig {
    fn default() -> Self {
        Self {
            data_dir: None,
            assets_dir: None,
            headless: false,
            max_frames: 4,
            minimized: false,
            connect_addr: None,
            protocol_url: None,
            raw_args: Vec::new(),
            arguments_ignored: false,
        }
    }
}

impl ClientLaunchConfig {
    /// Resolves the effective client data directory (either explicit `--data-dir`
    /// or `<UserConfigDir>/noxa`).
    pub fn resolved_data_dir(&self) -> Result<PathBuf, String> {
        if let Some(ref dir) = self.data_dir {
            return Ok(dir.clone());
        }
        Ok(user_config_dir()
            .map_err(|e| format!("cannot determine user config dir: {e}"))?
            .join("noxa"))
    }

    /// Returns the preferred initial server address from `--connect` or `noxa://`.
    #[must_use]
    pub fn initial_server_addr(&self) -> Option<&str> {
        self.connect_addr
            .as_deref()
            .or_else(|| self.protocol_url.as_ref().map(|u| u.server_addr.as_str()))
    }
}

/// Top-level CLI command parsed from command-line arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    Version,
    Licenses,
    Help,
    UpdateSupervisor { args: Vec<String> },
    PrintDiagnostics(ClientLaunchConfig),
    Run(ClientLaunchConfig),
}

/// Parse CLI arguments (`argv` including program name at index 0, or `args` without it).
pub fn parse_cli_args<S: AsRef<str>>(argv: &[S]) -> Result<CliCommand, String> {
    let args: Vec<String> = argv.iter().skip(1).map(|s| s.as_ref().to_owned()).collect();
    parse_cli_tail(&args)
}

/// Parse CLI arguments excluding `argv[0]`.
pub fn parse_cli_tail<S: AsRef<str>>(args: &[S]) -> Result<CliCommand, String> {
    let raw_args: Vec<String> = args.iter().map(|s| s.as_ref().to_owned()).collect();

    // Exact Go updater supervisor mode detection via noxa-client::desktop::detect_startup_mode.
    if let StartupMode::UpdateSupervisor { args: sup_args } = detect_startup_mode(&raw_args) {
        return Ok(CliCommand::UpdateSupervisor { args: sup_args });
    }
    if raw_args.iter().any(|a| a == UPDATE_SUPERVISOR_ARGUMENT) {
        return Err(format!(
            "{UPDATE_SUPERVISOR_ARGUMENT} does not accept additional arguments"
        ));
    }

    let mut cfg = ClientLaunchConfig {
        raw_args: raw_args.clone(),
        ..ClientLaunchConfig::default()
    };
    let mut print_diagnostics = false;
    let mut rejected: Option<String> = None;

    let mut i = 0usize;
    while i < raw_args.len() {
        let arg = raw_args[i].as_str();
        match arg {
            "--version" | "-version" | "-V" => return Ok(CliCommand::Version),
            "--licenses" => return Ok(CliCommand::Licenses),
            "--help" | "-help" | "-h" => return Ok(CliCommand::Help),
            "--headless" => {
                cfg.headless = true;
            }
            "--print-diagnostics" => {
                print_diagnostics = true;
            }
            MINIMIZED_ARGUMENT => {
                cfg.minimized = true;
            }
            "--data-dir" => {
                let Some(val) = raw_args.get(i + 1) else {
                    return Err("--data-dir requires a path value".to_owned());
                };
                if val.trim().is_empty() {
                    return Err("--data-dir must not be empty".to_owned());
                }
                cfg.data_dir = Some(PathBuf::from(val));
                i += 1;
            }
            "--assets-dir" => {
                let Some(val) = raw_args.get(i + 1) else {
                    return Err("--assets-dir requires a path value".to_owned());
                };
                if val.trim().is_empty() {
                    return Err("--assets-dir must not be empty".to_owned());
                }
                cfg.assets_dir = Some(PathBuf::from(val));
                i += 1;
            }
            "--max-frames" => {
                let Some(val) = raw_args.get(i + 1) else {
                    return Err("--max-frames requires a numeric value".to_owned());
                };
                cfg.max_frames = val
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --max-frames value: {val:?}"))?;
                i += 1;
            }
            "--connect" => {
                let Some(val) = raw_args.get(i + 1) else {
                    return Err("--connect requires a server address".to_owned());
                };
                let (normalized, _) = server_address(val.trim())
                    .map_err(|e| format!("invalid --connect address {val:?}: {e}"))?;
                cfg.connect_addr = Some(normalized);
                i += 1;
            }
            _ if arg.starts_with("--data-dir=") => {
                let val = &arg["--data-dir=".len()..];
                if val.trim().is_empty() {
                    return Err("--data-dir must not be empty".to_owned());
                }
                cfg.data_dir = Some(PathBuf::from(val));
            }
            _ if arg.starts_with("--assets-dir=") => {
                let val = &arg["--assets-dir=".len()..];
                if val.trim().is_empty() {
                    return Err("--assets-dir must not be empty".to_owned());
                }
                cfg.assets_dir = Some(PathBuf::from(val));
            }
            _ if arg.starts_with("--max-frames=") => {
                let val = &arg["--max-frames=".len()..];
                cfg.max_frames = val
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --max-frames value: {val:?}"))?;
            }
            _ if arg.starts_with("--connect=") => {
                let val = &arg["--connect=".len()..];
                let (normalized, _) = server_address(val.trim())
                    .map_err(|e| format!("invalid --connect address {val:?}: {e}"))?;
                cfg.connect_addr = Some(normalized);
            }
            _ if arg.starts_with('-') => {
                rejected.get_or_insert_with(|| format!("unknown flag: {arg}"));
            }
            _ if arg
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("noxa://")) =>
            {
                match parse_protocol_url(arg) {
                    Ok(_) if cfg.protocol_url.is_some() => {
                        rejected.get_or_insert_with(|| {
                            "only one noxa:// protocol URL may be provided".to_owned()
                        });
                    }
                    Ok(url) => cfg.protocol_url = Some(url),
                    Err(err) => {
                        rejected.get_or_insert(err);
                    }
                }
            }
            _ => {
                rejected.get_or_insert_with(|| format!("unexpected argument: {arg}"));
            }
        }
        i += 1;
    }
    if let Some(reason) = rejected {
        if cfg.headless || print_diagnostics {
            return Err(reason);
        }
        // A user who clicks a broken link still gets the window.
        cfg.arguments_ignored = true;
    }

    if print_diagnostics {
        Ok(CliCommand::PrintDiagnostics(cfg))
    } else {
        Ok(CliCommand::Run(cfg))
    }
}

/// Secret-free diagnostic report printed for `--print-diagnostics`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientDiagnostics {
    pub version: String,
    pub version_short: String,
    pub data_dir: String,
    pub settings_path: String,
    pub known_servers_path: String,
    pub identities_dir: String,
    pub assets_dir: Option<String>,
    pub sound_cues_total: usize,
    pub speech_cues_en_total: usize,
    pub speech_cues_de_total: usize,
    pub capabilities: DesktopCapabilities,
}

/// Desktop capability availability flags (contains zero secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopCapabilities {
    pub headless_egui: bool,
    pub native_gpu_surface: bool,
    pub system_tray: bool,
    pub global_hotkeys: bool,
    pub native_toasts: bool,
    pub gaming_overlay: bool,
    pub display_capture_power: bool,
    pub auto_updater: bool,
}

impl ClientDiagnostics {
    /// Collects secret-free diagnostics for `cfg`.
    pub fn collect(cfg: &ClientLaunchConfig, assets_dir: Option<PathBuf>) -> Self {
        let data_dir = cfg
            .resolved_data_dir()
            .unwrap_or_else(|_| PathBuf::from("<unavailable>"));
        Self {
            version: noxa_version::string(),
            version_short: noxa_version::short(),
            settings_path: data_dir.join("settings.json").display().to_string(),
            known_servers_path: data_dir.join("known_servers.json").display().to_string(),
            identities_dir: data_dir.join("identities").display().to_string(),
            data_dir: data_dir.display().to_string(),
            assets_dir: assets_dir.map(|p| p.display().to_string()),
            sound_cues_total: SOUND_CATALOG.len(),
            speech_cues_en_total: SPEECH_CATALOG_EN.len(),
            speech_cues_de_total: SPEECH_CATALOG_DE.len(),
            capabilities: DesktopCapabilities {
                headless_egui: true,
                native_gpu_surface: true,
                system_tray: noxa_client_win32::has_os_tray(),
                global_hotkeys: cfg!(target_os = "windows"),
                native_toasts: cfg!(target_os = "windows"),
                gaming_overlay: cfg!(target_os = "windows"),
                display_capture_power: cfg!(target_os = "windows"),
                auto_updater: true,
            },
        }
    }
}

impl fmt::Display for ClientDiagnostics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "noXa Desktop Client Diagnostics")?;
        writeln!(f, "  version:            {}", self.version)?;
        writeln!(f, "  data_dir:           {}", self.data_dir)?;
        writeln!(f, "  settings_path:      {}", self.settings_path)?;
        writeln!(f, "  known_servers_path: {}", self.known_servers_path)?;
        writeln!(f, "  identities_dir:     {}", self.identities_dir)?;
        writeln!(
            f,
            "  assets_dir:         {}",
            self.assets_dir.as_deref().unwrap_or("<embedded>")
        )?;
        writeln!(f, "  sound_cues:         {}", self.sound_cues_total)?;
        writeln!(f, "  speech_cues_en:     {}", self.speech_cues_en_total)?;
        writeln!(f, "  speech_cues_de:     {}", self.speech_cues_de_total)?;
        writeln!(
            f,
            "  capabilities:       headless_egui={} native_gpu_surface={} tray={} hotkeys={} toasts={} overlay={} display_power={} updater={}",
            self.capabilities.headless_egui,
            self.capabilities.native_gpu_surface,
            self.capabilities.system_tray,
            self.capabilities.global_hotkeys,
            self.capabilities.native_toasts,
            self.capabilities.gaming_overlay,
            self.capabilities.display_capture_power,
            self.capabilities.auto_updater,
        )
    }
}
