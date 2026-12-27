//! Pure state & validation helpers for lobby privacy, display name updates,
//! spoken-name audio clips, and local game positional audio input
//! (ports of `client/lobby_privacy.go`, `client/display_name.go`,
//! `client/spoken_names.go`, and `client/positional.go`).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use noxa_netproto::{
    DisplayNameSaved, DisplayNameSet, PositionUpdate, SetStatus, SpokenNameData, StatusSaved,
    normalize_display_name,
};
use serde::{Deserialize, Serialize};

// --- Lobby Privacy (`client/lobby_privacy.go`) --------------------------------

/// Builds the privacy-only `SetStatus` request sent to acknowledge lobby privacy.
pub fn build_lobby_privacy_request(hidden: bool) -> SetStatus {
    SetStatus {
        ack_requested: true,
        privacy_only: true,
        hide_lobby_presence: Some(hidden),
        ..Default::default()
    }
}

/// Validates a server's `StatusSaved` acknowledgement for lobby privacy.
pub fn validate_lobby_privacy_ack(
    expected_client_id: &str,
    expected_hidden: bool,
    reply: &StatusSaved,
) -> Result<(), String> {
    if reply.client_id != expected_client_id || reply.hide_lobby_presence != Some(expected_hidden) {
        return Err("server did not confirm lobby privacy".to_string());
    }
    Ok(())
}

/// Checks whether a connection needs a lobby privacy update and can accept one.
/// Returns `Ok(false)` when already applied or disconnected, `Ok(true)` when a
/// request should be sent, or `Err` when the server lacks the capability.
pub fn check_lobby_privacy_precondition(
    connected: bool,
    supported: bool,
    applied: bool,
    desired_hidden: bool,
) -> Result<bool, String> {
    if !connected || desired_hidden == applied {
        return Ok(false);
    }
    if !supported {
        return Err(
            "lobby privacy saved, but this server must be upgraded to apply it".to_string(),
        );
    }
    Ok(true)
}

// --- Display Name (`client/display_name.go`) ----------------------------------

/// Validates and normalizes a display name and builds a `DisplayNameSet` request.
pub fn prepare_display_name_request(name: &str) -> Result<DisplayNameSet, String> {
    let normalized = normalize_display_name(name).map_err(|e| e.to_string())?;
    Ok(DisplayNameSet {
        nickname: normalized,
    })
}

/// Validates a server's `DisplayNameSaved` acknowledgement against the active
/// session and requested display name.
pub fn validate_display_name_ack(
    expected_client_id: &str,
    expected_name: &str,
    saved: &DisplayNameSaved,
) -> Result<(), String> {
    if saved.client_id != expected_client_id || saved.nickname != expected_name {
        return Err("display name acknowledgement does not match the request".to_string());
    }
    Ok(())
}

// --- Spoken Names (`client/spoken_names.go`) ----------------------------------

/// Maximum WAV spoken-name clip length: 44-byte RIFF header + 4s of 24 kHz PCM16.
pub const MAX_SPOKEN_NAME_BYTES: usize = 44 + 4 * 24000 * 2;
const MAX_SPOKEN_NAME_BASE64_LEN: usize = MAX_SPOKEN_NAME_BYTES.div_ceil(3) * 4;

/// Validates the requested spoken-name language (`"en"` or `"de"`).
pub fn validate_spoken_name_language(language: &str) -> Result<(), String> {
    if language != "en" && language != "de" {
        return Err("unsupported language".to_string());
    }
    Ok(())
}

/// Validates a `SpokenNameData` payload received from a server, stripping
/// unexpected fields for `pending` responses and rejecting non-RIFF or
/// oversized audio clips.
pub fn validate_spoken_name_response(
    client_id: &str,
    language: &str,
    data: SpokenNameData,
) -> Result<SpokenNameData, String> {
    if data.client_id != client_id || data.language != language || data.nickname.is_empty() {
        return Err("invalid spoken name".to_string());
    }
    if data.pending {
        return Ok(SpokenNameData {
            client_id: client_id.to_string(),
            language: language.to_string(),
            nickname: data.nickname,
            key: String::new(),
            data_base64: String::new(),
            pending: true,
        });
    }
    if data.data_base64.len() > MAX_SPOKEN_NAME_BASE64_LEN {
        return Err("invalid spoken name".to_string());
    }
    let raw = BASE64_STD
        .decode(data.data_base64.as_bytes())
        .map_err(|_| "invalid spoken name".to_string())?;
    if raw.len() > MAX_SPOKEN_NAME_BYTES || !raw.starts_with(b"RIFF") || data.key.len() != 64 {
        return Err("invalid spoken name".to_string());
    }
    Ok(data)
}

// --- Positional Audio (`client/positional.go`) --------------------------------

/// Local game positional audio input read from `<settings_dir>/positional/input.json`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PositionalInput {
    pub position: PositionUpdate,
    pub forward: [f64; 3],
    pub up: [f64; 3],
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PositionalInputWire {
    #[serde(default)]
    channel_id: i64,
    #[serde(default)]
    context: String,
    #[serde(default)]
    x: f64,
    #[serde(default)]
    y: f64,
    #[serde(default)]
    z: f64,
    #[serde(default)]
    forward: [f64; 3],
    #[serde(default)]
    up: [f64; 3],
}

impl From<PositionalInputWire> for PositionalInput {
    fn from(w: PositionalInputWire) -> Self {
        Self {
            position: PositionUpdate {
                channel_id: w.channel_id,
                context: w.context,
                x: w.x,
                y: w.y,
                z: w.z,
            },
            forward: w.forward,
            up: w.up,
        }
    }
}

impl Serialize for PositionalInput {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        PositionalInputWire {
            channel_id: self.position.channel_id,
            context: self.position.context.clone(),
            x: self.position.x,
            y: self.position.y,
            z: self.position.z,
            forward: self.forward,
            up: self.up,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PositionalInput {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let opt = Option::<PositionalInputWire>::deserialize(deserializer)?;
        let Some(wire) = opt else {
            return Err(serde::de::Error::custom("null positional input"));
        };
        Ok(wire.into())
    }
}

/// Computes `<settings_dir>/positional/input.json` from a settings file path.
pub fn positional_input_path(settings_path: &Path) -> Option<PathBuf> {
    if settings_path.as_os_str().is_empty() {
        return None;
    }
    let dir = settings_path.parent().unwrap_or_else(|| Path::new("."));
    Some(dir.join("positional").join("input.json"))
}

/// Reads and validates bounded, fresh local game positional input.
pub fn read_positional_input(
    enabled: bool,
    path: Option<&Path>,
    now: SystemTime,
) -> Result<PositionalInput, String> {
    if !enabled {
        return Err("positional audio is disabled".to_string());
    }
    let Some(path) = path.filter(|p| !p.as_os_str().is_empty()) else {
        return Err("positional input unavailable".to_string());
    };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| "no positional input".to_string())?;
    let root = Dir::open_ambient_dir(parent, ambient_authority())
        .map_err(|_| "no positional input".to_string())?;
    // Reject non-regular files (such as FIFOs without a writer) before opening,
    // and open non-blocking on Unix so a concurrent swap to a FIFO cannot block.
    let pre_meta = root
        .symlink_metadata(file_name)
        .map_err(|_| "no positional input".to_string())?;
    if !pre_meta.is_file() || pre_meta.len() > 4096 {
        return Err("positional input is stale or invalid".to_string());
    }
    let mut opts = cap_std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.custom_flags(0o4000); // O_NONBLOCK on Linux
    }
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.custom_flags(0x0004); // O_NONBLOCK on macOS/FreeBSD
    }
    let mut file = root
        .open_with(file_name, &opts)
        .map_err(|_| "no positional input".to_string())?;
    let meta = file
        .metadata()
        .map_err(|_| "positional input is stale or invalid".to_string())?;
    if !meta.is_file() || meta.len() > 4096 {
        return Err("positional input is stale or invalid".to_string());
    }
    let modified = meta
        .modified()
        .map_err(|_| "positional input is stale or invalid".to_string())?
        .into_std();
    let too_old = now
        .duration_since(modified)
        .map(|age| age > Duration::from_secs(2))
        .unwrap_or(false);
    let too_future = modified
        .duration_since(now)
        .map(|ahead| ahead > Duration::from_secs(1))
        .unwrap_or(false);
    if too_old || too_future {
        return Err("positional input is stale or invalid".to_string());
    }
    let mut data = Vec::new();
    file.by_ref()
        .take(4097)
        .read_to_end(&mut data)
        .map_err(|_| "invalid positional input".to_string())?;
    if data.len() > 4096 {
        return Err("invalid positional input".to_string());
    }
    let input: PositionalInput =
        serde_json::from_slice(&data).map_err(|_| "invalid positional input".to_string())?;
    validate_positional_input(&input)?;
    Ok(input)
}

/// Validates position coordinates and orthogonal unit listener vectors.
pub fn validate_positional_input(input: &PositionalInput) -> Result<(), String> {
    if !input.position.valid_position() {
        return Err("invalid positional input".to_string());
    }
    let mut front_len = 0.0_f64;
    let mut up_len = 0.0_f64;
    let mut dot = 0.0_f64;
    for i in 0..3 {
        let f = input.forward[i];
        let u = input.up[i];
        if f.is_nan() || f.is_infinite() || u.is_nan() || u.is_infinite() {
            return Err("invalid listener orientation".to_string());
        }
        front_len += f * f;
        up_len += u * u;
        dot += f * u;
    }
    if !(0.5..=1.5).contains(&front_len) || !(0.5..=1.5).contains(&up_len) || dot.abs() > 0.1 {
        return Err("listener orientation must use orthogonal unit vectors".to_string());
    }
    Ok(())
}

/// Validates preconditions before publishing a position update (`PublishPositionForTab`).
pub fn validate_publish_position(enabled: bool, position: &PositionUpdate) -> Result<(), String> {
    if !enabled || position.channel_id <= 0 || !position.valid_position() {
        return Err("invalid or disabled positional input".to_string());
    }
    Ok(())
}
