//! Stream diagnostics query/export, source/codec/HEVC capability gates, and
//! per-stream video quality tuning (port of `client/stream_diagnostic_export.go`,
//! `client/stream_diagnostics.go`, `client/stream_source_quality.go`, and
//! `client/stream_video_quality.go`).

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, MAX_VOICE_TELEMETRY_BYTES, MSG_MEDIA_CONTROL_SAVED,
    MSG_VIDEO_QUALITY, MSG_VIDEO_STREAM_CONTROL, MSG_VIDEO_STREAM_RESULT, MediaControlSaved,
    MessageType, VideoQuality, VideoStreamControl, VideoStreamDiagnostics, VideoStreamResult,
    decode,
};

use crate::fs_util::write_private_file_atomic;

use super::conn::ConnManager;
use super::media_control::validate_media_control_reply;

// --- stream_diagnostic_export.go ---

/// Maximum accepted JSON snapshot size for stream diagnostic export (16 MiB).
pub const MAX_STREAM_DIAGNOSTIC_EXPORT_BYTES: usize = 16 << 20;

/// Default filename offered to save dialogs for stream diagnostics.
pub const DEFAULT_STREAM_DIAGNOSTICS_FILENAME: &str = "noxa-stream-diagnostics.json";

/// Bounded status tokens returned to the renderer (never native paths or OS errors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveDiagnosticOutcome {
    Saved,
    Cancelled,
    Busy,
    Error,
}

impl SaveDiagnosticOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Saved => "saved",
            Self::Cancelled => "cancelled",
            Self::Busy => "busy",
            Self::Error => "error",
        }
    }
}

/// Single-flight exporter matching Go's `streamDiagnosticExportMu.TryLock()`.
#[derive(Debug, Default)]
pub struct StreamDiagnosticExporter {
    gate: Mutex<()>,
}

impl StreamDiagnosticExporter {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            gate: Mutex::new(()),
        }
    }

    /// Saves `contents` after prompting `pick_path`, returning `"busy"` if an
    /// export is already in progress (`SaveStreamDiagnostics`).
    pub fn save_with<F>(&self, contents: &str, pick_path: F) -> SaveDiagnosticOutcome
    where
        F: FnOnce() -> Result<Option<PathBuf>, String>,
    {
        let _guard = match self.gate.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return SaveDiagnosticOutcome::Busy,
        };
        save_stream_diagnostics(contents, pick_path, |path, data| {
            write_private_file_atomic(path, data).map_err(|e| e.to_string())
        })
    }
}

/// Validates and writes a redacted JSON diagnostics snapshot using injectable
/// dialog & file-write seams (`saveStreamDiagnostics`).
pub fn save_stream_diagnostics<F, W>(
    contents: &str,
    pick_path: F,
    write_file: W,
) -> SaveDiagnosticOutcome
where
    F: FnOnce() -> Result<Option<PathBuf>, String>,
    W: FnOnce(&Path, &[u8]) -> Result<(), String>,
{
    if contents.is_empty()
        || contents.len() > MAX_STREAM_DIAGNOSTIC_EXPORT_BYTES
        || !contents.trim_start().starts_with('{')
        || serde_json::from_str::<serde_json::Value>(contents).is_err()
    {
        return SaveDiagnosticOutcome::Error;
    }
    let path = match pick_path() {
        Ok(Some(p)) if !p.as_os_str().is_empty() => p,
        Ok(_) => return SaveDiagnosticOutcome::Cancelled,
        Err(_) => return SaveDiagnosticOutcome::Error,
    };
    match write_file(&path, contents.as_bytes()) {
        Ok(()) => SaveDiagnosticOutcome::Saved,
        Err(_) => SaveDiagnosticOutcome::Error,
    }
}

// --- stream_diagnostics.go ---

/// Reports whether stream diagnostics are supported on this authenticated
/// role-mode connection (`SupportsStreamDiagnosticsForTab`).
#[must_use]
pub fn supports_stream_diagnostics(cm: &ConnManager) -> bool {
    let snap = cm.session_snapshot();
    snap.connected
        && !snap.client_id.is_empty()
        && snap.caps.stream_diagnostics
        && snap.authorization_model == AUTHORIZATION_MODEL_ROLES_V1
}

/// Reads an eligible publication's diagnostics without starting a watch
/// (`StreamDiagnosticsForTab`).
pub async fn stream_diagnostics(
    cm: &ConnManager,
    publisher_id: &str,
    slot: &str,
    generation: &str,
    session: &str,
) -> Result<VideoStreamDiagnostics, String> {
    let snap = cm.session_snapshot();
    if !snap.caps.stream_diagnostics || snap.authorization_model != AUTHORIZATION_MODEL_ROLES_V1 {
        return Err("stream diagnostics are not supported by this server".to_owned());
    }
    if !snap.connected || snap.client_id.is_empty() {
        return Err("not authenticated".to_owned());
    }
    let generation_id = generation.parse::<u64>().ok().filter(|&v| v != 0);
    let epoch = session.parse::<u64>().ok().filter(|&v| v != 0);
    let (Some(generation_id), Some(epoch)) = (generation_id, epoch) else {
        return Err("invalid stream diagnostics scope".to_owned());
    };
    if publisher_id.is_empty() || publisher_id.len() > 128 || (slot != "cam" && slot != "screen") {
        return Err("invalid stream diagnostics scope".to_owned());
    }

    let request = VideoStreamControl {
        action: "diagnostics".to_owned(),
        publisher_id: publisher_id.to_owned(),
        slot: slot.to_owned(),
        generation: generation_id,
        session: epoch,
        ..Default::default()
    };
    let frame = cm
        .request_on(
            snap.epoch,
            MSG_VIDEO_STREAM_CONTROL,
            MSG_VIDEO_STREAM_RESULT,
            &request,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;

    let after = cm.session_snapshot();
    if !after.connected || after.epoch != snap.epoch || after.client_id != snap.client_id {
        return Err("stream connection changed".to_owned());
    }
    if frame.payload.len() > MAX_VOICE_TELEMETRY_BYTES {
        return Err("invalid stream diagnostics acknowledgement".to_owned());
    }
    let result = decode::<VideoStreamResult>(Some(&frame))
        .map_err(|_| "invalid stream diagnostics acknowledgement".to_owned())?;
    if result.action != request.action
        || result.publisher_id != publisher_id
        || result.slot != slot
        || result.generation != generation_id
        || result.session != epoch
    {
        return Err("invalid stream diagnostics acknowledgement".to_owned());
    }
    let Some(details) = result.diagnostics else {
        return Err("stream diagnostics unavailable for this publication".to_owned());
    };
    if details.publisher_id != publisher_id
        || details.slot != slot
        || details.generation != generation_id
        || details.session != epoch
        || details.layers.len() > 4
    {
        return Err("stream diagnostics unavailable for this publication".to_owned());
    }
    if let Some(sender_report) = &details.sender_report {
        if sender_report.rows.len() > 8 {
            return Err("invalid stream sender diagnostics".to_owned());
        }
        for row in &sender_report.rows {
            if !row.valid() || row.generation != generation_id || row.slot != slot {
                return Err("invalid stream sender diagnostics".to_owned());
            }
        }
    }
    Ok(details)
}

/// Reports whether a frame payload is a read-only stream diagnostics request
/// (`isStreamDiagnosticsRead`), allowing timeout drain without disconnect.
#[must_use]
pub fn is_stream_diagnostics_read(kind: MessageType, payload: &[u8]) -> bool {
    if kind != MSG_VIDEO_STREAM_CONTROL {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(payload)
        .ok()
        .and_then(|v| {
            v.get("action")
                .and_then(serde_json::Value::as_str)
                .map(|a| a == "diagnostics")
        })
        .unwrap_or(false)
}

// --- stream_source_quality.go ---

/// Reports whether in-place video codec refresh is supported
/// (`SupportsStreamCodecRefreshForTab`).
#[must_use]
pub fn supports_stream_codec_refresh(cm: &ConnManager) -> bool {
    let snap = cm.session_snapshot();
    snap.connected
        && !snap.client_id.is_empty()
        && snap.caps.stream_codec_refresh
        && snap.caps.stream_codec
        && snap.caps.stream_source_quality
        && snap.authorization_model == AUTHORIZATION_MODEL_ROLES_V1
}

/// Reports whether receiver recovery reset is supported
/// (`SupportsStreamReceiverRecoveryForTab`).
#[must_use]
pub fn supports_stream_receiver_recovery(cm: &ConnManager) -> bool {
    let snap = cm.session_snapshot();
    snap.connected
        && !snap.client_id.is_empty()
        && snap.caps.stream_receiver_recovery
        && snap.authorization_model == AUTHORIZATION_MODEL_ROLES_V1
}

/// Reports whether single-codec video negotiation is supported
/// (`SupportsStreamCodecForTab`).
#[must_use]
pub fn supports_stream_codec(cm: &ConnManager) -> bool {
    let snap = cm.session_snapshot();
    snap.connected
        && !snap.client_id.is_empty()
        && snap.caps.stream_codec
        && snap.authorization_model == AUTHORIZATION_MODEL_ROLES_V1
}

/// Reports whether source-quality publications with generation-scoped upload
/// demand are supported (`SupportsStreamSourceQualityForTab`).
#[must_use]
pub fn supports_stream_source_quality(cm: &ConnManager) -> bool {
    let snap = cm.session_snapshot();
    snap.connected
        && !snap.client_id.is_empty()
        && snap.caps.stream_source_quality
        && snap.authorization_model == AUTHORIZATION_MODEL_ROLES_V1
}

/// Reports whether HEVC publication negotiation is supported
/// (`SupportsStreamHEVCForTab`).
#[must_use]
pub fn supports_stream_hevc(cm: &ConnManager) -> bool {
    let snap = cm.session_snapshot();
    snap.connected
        && !snap.client_id.is_empty()
        && snap.caps.stream_hevc
        && snap.caps.stream_codec
        && snap.caps.stream_source_quality
        && snap.authorization_model == AUTHORIZATION_MODEL_ROLES_V1
}

// --- stream_video_quality.go ---

/// Reports whether independent per-stream video quality is supported
/// (`SupportsStreamVideoQualityForTab`).
#[must_use]
pub fn supports_stream_video_quality(cm: &ConnManager) -> bool {
    let snap = cm.session_snapshot();
    snap.connected
        && snap.caps.stream_video_quality
        && snap.authorization_model == AUTHORIZATION_MODEL_ROLES_V1
}

/// Tunes only the identified active video publication (`SetStreamVideoQualityForTab`).
pub async fn set_stream_video_quality(
    cm: &ConnManager,
    publisher_id: &str,
    slot: &str,
    generation: &str,
    session: &str,
    quality: &str,
) -> Result<(), String> {
    let snap = cm.session_snapshot();
    if !snap.caps.stream_video_quality || snap.authorization_model != AUTHORIZATION_MODEL_ROLES_V1 {
        return Err("independent stream quality is not supported by this server".to_owned());
    }
    if !snap.connected || snap.client_id.is_empty() {
        return Err("not authenticated".to_owned());
    }
    if publisher_id.is_empty()
        || (slot != "cam" && slot != "screen")
        || !matches!(quality, "high" | "mid" | "low" | "default")
    {
        return Err("invalid stream quality selection".to_owned());
    }
    let generation_id = generation
        .parse::<u64>()
        .ok()
        .filter(|&v| v != 0)
        .ok_or_else(|| "invalid stream publication".to_owned())?;
    let epoch = session
        .parse::<u64>()
        .ok()
        .filter(|&v| v != 0)
        .ok_or_else(|| "invalid stream session".to_owned())?;

    let req = VideoQuality {
        quality: quality.to_owned(),
        ack_requested: true,
        publisher_id: publisher_id.to_owned(),
        slot: slot.to_owned(),
        generation: generation_id,
        session: epoch,
    };
    let frame = cm
        .request_on(
            snap.epoch,
            MSG_VIDEO_QUALITY,
            MSG_MEDIA_CONTROL_SAVED,
            &req,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;

    validate_media_control_reply(
        &frame,
        &MediaControlSaved {
            operation: MSG_VIDEO_QUALITY,
            client_id: snap.client_id,
            quality: quality.to_owned(),
            publisher_id: publisher_id.to_owned(),
            slot: slot.to_owned(),
            generation: generation_id,
            session: epoch,
            ..Default::default()
        },
    )
}
