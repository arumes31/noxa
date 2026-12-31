//! Server Information (`#161`) and Member Client Info (`#152`) modal state and formatters.

use serde::{Deserialize, Serialize};

/// Maximum number of 2-second samples retained for the 60-second history charts.
pub const MAX_CONNECTION_HISTORY_SAMPLES: usize = 30;

/// Time span of the history charts in seconds.
pub const CONNECTION_HISTORY_WINDOW_SECS: i64 = 60;

/// Byte counts for one traffic window.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrafficCountsView {
    pub in_bytes: u64,
    pub out_bytes: u64,
}

/// Server-wide traffic summary returned inside `ServerOverview`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerTrafficSummaryView {
    pub since_start: TrafficCountsView,
    pub days_7: Option<TrafficCountsView>,
    pub days_30: Option<TrafficCountsView>,
    pub all_time: Option<TrafficCountsView>,
    pub recording_since: i64,
    pub persisted_at: i64,
    pub storage_ok: bool,
}

/// Server-wide voice & traffic overview returned inside `ServerInfoResponse`.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerOverviewView {
    pub clients: i64,
    pub latency_ms: Option<f64>,
    pub latency_samples: i64,
    pub loss_percent: Option<f64>,
    pub loss_samples: i64,
    pub jitter_ms: Option<f64>,
    pub jitter_samples: i64,
    pub traffic: Option<ServerTrafficSummaryView>,
}

/// One sample for the latency & audio-loss sparklines in `DialogState::ServerInfo`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ConnectionHistorySample {
    /// Unix time (seconds) of the measurement.
    #[serde(default)]
    pub at_unix: i64,
    pub ping_ms: Option<f64>,
    pub loss_pct: Option<f64>,
}

/// State of the Server Information modal (`#161`, mirrors `server-info.js`).
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerInfoDialogState {
    pub tab_id: String,
    pub addr: String,
    pub loading: bool,
    pub error: Option<String>,
    pub name: String,
    pub version: String,
    pub platform: String,
    pub uptime_seconds: Option<i64>,
    /// Unix timestamp (seconds) when `uptime_seconds` was reported by the server.
    pub uptime_observed_unix: i64,
    pub clients_online: Option<i64>,
    pub max_clients: Option<i64>,
    pub channels_online: Option<i64>,
    pub overview: Option<ServerOverviewView>,
    pub self_ping_ms: Option<i64>,
    pub self_connected_at: Option<i64>,
    pub self_transport: String,
    /// Received control bytes (`ClientInfoResponse::bytes_out`, since server counts `bytes_out` as downloads).
    pub self_control_in_bytes: Option<u64>,
    /// Sent control bytes (`ClientInfoResponse::bytes_in`, since server counts `bytes_in` as uploads).
    pub self_control_out_bytes: Option<u64>,
    pub history: Vec<ConnectionHistorySample>,
    /// Current Unix timestamp (seconds) updated on each refresh/tick for deterministic duration display.
    pub now_unix: i64,
}

impl ServerInfoDialogState {
    /// Current server uptime in seconds, advancing smoothly between refreshes.
    #[must_use]
    pub fn current_uptime_secs(&self) -> Option<u64> {
        let base = self.uptime_seconds.filter(|&v| v >= 0)? as u64;
        let extra = if self.uptime_observed_unix > 0 && self.now_unix > self.uptime_observed_unix {
            (self.now_unix - self.uptime_observed_unix) as u64
        } else {
            0
        };
        Some(base.saturating_add(extra))
    }

    /// Current session duration in seconds (`now_unix - self_connected_at`).
    #[must_use]
    pub fn connected_duration_secs(&self) -> Option<u64> {
        let since = self.self_connected_at.filter(|&v| v > 0)?;
        if self.now_unix <= 0 {
            return None;
        }
        Some(self.now_unix.saturating_sub(since).max(0) as u64)
    }

    /// Appends a latency/loss sample taken at `at_unix` and keeps only the last
    /// [`CONNECTION_HISTORY_WINDOW_SECS`] (slow answers must not stretch the window).
    pub fn push_history_sample(
        &mut self,
        at_unix: i64,
        ping_ms: Option<f64>,
        loss_pct: Option<f64>,
    ) {
        self.history.push(ConnectionHistorySample {
            at_unix,
            ping_ms,
            loss_pct,
        });
        self.history
            .retain(|s| at_unix.saturating_sub(s.at_unix) < CONNECTION_HISTORY_WINDOW_SECS);
        if self.history.len() > MAX_CONNECTION_HISTORY_SAMPLES {
            let overflow = self.history.len() - MAX_CONNECTION_HISTORY_SAMPLES;
            self.history.drain(0..overflow);
        }
    }
}

/// Scoped voice statistics for a single member (`#152`, mirrors `clientinfo.js` Voice section).
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientVoiceStatsView {
    pub is_self: bool,
    pub has_voice: bool,
    pub loss_percent: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub jitter_buffer_ms: Option<f64>,
    pub jitter_buffer_target_ms: Option<f64>,
    pub concealment_percent: Option<f64>,
    pub concealment_events: Option<u64>,
    pub packets_received: Option<u64>,
    pub packets_lost: Option<u64>,
    pub packets_sent: Option<u64>,
    pub bitrate_bps: Option<u64>,
    pub audio_level_pct: Option<f64>,
    /// Empty when a stream is active; otherwise explains why values are `"—"`.
    pub status_note: Option<String>,
}

/// State of the Member Connection Info dialog (`#152`, mirrors `clientinfo.js:467`).
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientInfoDialogState {
    pub tab_id: String,
    pub client_id: String,
    pub unique_id: String,
    pub nickname: String,
    pub is_self: bool,
    pub loading: bool,
    pub error: Option<String>,
    pub client_version: String,
    pub connected_at: Option<i64>,
    pub idle_seconds: Option<i64>,
    pub ping_ms: Option<i64>,
    pub ip: String,
    pub port: i64,
    pub transport: String,
    pub bytes_in: Option<u64>,
    pub bytes_out: Option<u64>,
    pub role_name: String,
    pub role_color_hex: String,
    /// Per-user local note stored in `settings.user_notes[unique_id]`.
    pub local_note: String,
    /// Last committed value of `local_note`, used to know whether the user has unsaved edits.
    pub saved_note: String,
    pub voice_stats: ClientVoiceStatsView,
    pub now_unix: i64,
}

impl ClientInfoDialogState {
    /// Connected duration in seconds (`now_unix - connected_at`), if both are known.
    #[must_use]
    pub fn connected_duration_secs(&self) -> Option<u64> {
        let since = self.connected_at.filter(|&v| v > 0)?;
        if self.now_unix <= 0 {
            return None;
        }
        Some(self.now_unix.saturating_sub(since).max(0) as u64)
    }

    /// Formatted remote address (`ip:port`) when the server disclosed it.
    #[must_use]
    pub fn formatted_address(&self) -> Option<String> {
        let ip = self.ip.trim();
        if ip.is_empty() {
            return None;
        }
        if self.port > 0 {
            if ip.contains(':') && !ip.starts_with('[') {
                Some(format!("[{ip}]:{}", self.port))
            } else {
                Some(format!("{ip}:{}", self.port))
            }
        } else {
            Some(ip.to_owned())
        }
    }
}

/// Formats a byte total using binary units (`B`, `KiB`, `MiB`, `GiB`, `TiB`), matching `connection-stats.js`.
#[must_use]
pub fn format_bytes(value: Option<u64>) -> String {
    let Some(bytes) = value else {
        return "—".to_owned();
    };
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut scaled = bytes as f64;
    let mut unit = 0usize;
    while scaled >= 1024.0 && unit + 1 < UNITS.len() {
        scaled /= 1024.0;
        unit += 1;
    }
    format!("{scaled:.2} {}", UNITS[unit])
}

/// Formats a bitrate in bits per second (`kbit/s` or `Mbit/s`), matching `connection-stats.js`.
#[must_use]
pub fn format_bitrate(bits_per_second: Option<u64>) -> String {
    let Some(bps) = bits_per_second else {
        return "—".to_owned();
    };
    if bps >= 1_000_000 {
        format!("{:.2} Mbit/s", bps as f64 / 1_000_000.0)
    } else {
        format!("{} kbit/s", (bps + 500) / 1000)
    }
}

/// Formats a duration in seconds (`Xd Xh Xm Xs` or `Xh Xm Xs`), matching `connection-stats.js`.
#[must_use]
pub fn format_duration(seconds: Option<u64>) -> String {
    let Some(total) = seconds else {
        return "—".to_owned();
    };
    let days = total / 86_400;
    let hours = (total / 3_600) % 24;
    let minutes = (total / 60) % 60;
    let secs = total % 60;
    if days > 0 {
        format!("{days}d {hours}h {minutes}m {secs}s")
    } else {
        format!("{hours}h {minutes}m {secs}s")
    }
}

/// Formats a transport identifier (`quic`, `tcp`, `ws`) for display, matching `clientinfo.js`.
#[must_use]
pub fn format_transport(transport: &str) -> &'static str {
    match transport.trim().to_ascii_lowercase().as_str() {
        "quic" => "QUIC",
        "tcp" => "TCP",
        "ws" | "websocket" => "WebSocket",
        _ => "Unknown",
    }
}
