//! Bounded control-connection close reasons
//! (port of `internal/netproto/close_reason.go`).

use std::fmt;
use std::io::ErrorKind;

use crate::FrameError;

/// Fixed diagnostic category describing observed control-connection termination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ControlCloseReason(&'static str);

impl ControlCloseReason {
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for ControlCloseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

pub const CONTROL_CLOSE_EOF: ControlCloseReason = ControlCloseReason("eof");
pub const CONTROL_CLOSE_UNEXPECTED_EOF: ControlCloseReason = ControlCloseReason("unexpected_eof");
pub const CONTROL_CLOSE_LOCAL: ControlCloseReason = ControlCloseReason("local_close");
pub const CONTROL_CLOSE_READ_TIMEOUT: ControlCloseReason = ControlCloseReason("read_timeout");
pub const CONTROL_CLOSE_READ_ERROR: ControlCloseReason = ControlCloseReason("read_error");
pub const CONTROL_CLOSE_WRITE_TIMEOUT: ControlCloseReason = ControlCloseReason("write_timeout");
pub const CONTROL_CLOSE_WRITE_ERROR: ControlCloseReason = ControlCloseReason("write_error");
pub const CONTROL_CLOSE_REQUEST_TIMEOUT: ControlCloseReason = ControlCloseReason("request_timeout");
pub const CONTROL_CLOSE_REQUEST_DRAIN_TIMEOUT: ControlCloseReason =
    ControlCloseReason("request_drain_timeout");
pub const CONTROL_CLOSE_PROTOCOL_ERROR: ControlCloseReason = ControlCloseReason("protocol_error");
pub const CONTROL_CLOSE_PANIC: ControlCloseReason = ControlCloseReason("panic");
pub const CONTROL_CLOSE_SERVER_INACTIVITY: ControlCloseReason =
    ControlCloseReason("server_inactivity");
pub const CONTROL_CLOSE_AUTH_TIMEOUT: ControlCloseReason = ControlCloseReason("auth_timeout");
pub const CONTROL_CLOSE_FRAME_TOO_LARGE: ControlCloseReason = ControlCloseReason("frame_too_large");
pub const CONTROL_CLOSE_PREAUTH_REJECTED: ControlCloseReason =
    ControlCloseReason("preauth_rejected");
pub const CONTROL_CLOSE_SHUTDOWN: ControlCloseReason = ControlCloseReason("shutdown");
pub const CONTROL_CLOSE_KICKED: ControlCloseReason = ControlCloseReason("kicked");

/// Every close reason, for bounded metric labels.
pub const CONTROL_CLOSE_REASONS: [ControlCloseReason; 17] = [
    CONTROL_CLOSE_EOF,
    CONTROL_CLOSE_UNEXPECTED_EOF,
    CONTROL_CLOSE_LOCAL,
    CONTROL_CLOSE_READ_TIMEOUT,
    CONTROL_CLOSE_READ_ERROR,
    CONTROL_CLOSE_WRITE_TIMEOUT,
    CONTROL_CLOSE_WRITE_ERROR,
    CONTROL_CLOSE_REQUEST_TIMEOUT,
    CONTROL_CLOSE_REQUEST_DRAIN_TIMEOUT,
    CONTROL_CLOSE_PROTOCOL_ERROR,
    CONTROL_CLOSE_PANIC,
    CONTROL_CLOSE_SERVER_INACTIVITY,
    CONTROL_CLOSE_AUTH_TIMEOUT,
    CONTROL_CLOSE_FRAME_TOO_LARGE,
    CONTROL_CLOSE_PREAUTH_REJECTED,
    CONTROL_CLOSE_SHUTDOWN,
    CONTROL_CLOSE_KICKED,
];

/// Classifies a failed framed read without formatting the error.
pub fn control_read_close_reason(err: &FrameError) -> ControlCloseReason {
    match err {
        FrameError::Closed { .. } => CONTROL_CLOSE_LOCAL,
        FrameError::TooLarge => CONTROL_CLOSE_FRAME_TOO_LARGE,
        FrameError::InvalidLength(_) => CONTROL_CLOSE_PROTOCOL_ERROR,
        FrameError::Eof { .. } => CONTROL_CLOSE_EOF,
        FrameError::UnexpectedEof { .. } => CONTROL_CLOSE_UNEXPECTED_EOF,
        FrameError::Io { source, .. } if source.kind() == ErrorKind::TimedOut => {
            CONTROL_CLOSE_READ_TIMEOUT
        }
        FrameError::Io { .. } => CONTROL_CLOSE_READ_ERROR,
    }
}

/// Classifies a failed write without formatting the error.
pub fn control_write_close_reason(err: &FrameError) -> ControlCloseReason {
    match err {
        FrameError::Closed { .. } => CONTROL_CLOSE_LOCAL,
        FrameError::Io { source, .. } if source.kind() == ErrorKind::TimedOut => {
            CONTROL_CLOSE_WRITE_TIMEOUT
        }
        _ => CONTROL_CLOSE_WRITE_ERROR,
    }
}
