//! Standard gRPC status codes, trailer percent-encoding, and domain-error
//! mapping (matching `google.golang.org/grpc/codes` and `roleStatus`).

use std::fmt;

use noxa_netproto::MEDIA_E2EE_REASON_CHANNEL_FULL;
use noxa_query::BackendError;

/// Standard gRPC status codes (RFC / gRPC over HTTP/2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Code {
    Ok = 0,
    Canceled = 1,
    Unknown = 2,
    InvalidArgument = 3,
    DeadlineExceeded = 4,
    NotFound = 5,
    AlreadyExists = 6,
    PermissionDenied = 7,
    ResourceExhausted = 8,
    FailedPrecondition = 9,
    Aborted = 10,
    OutOfRange = 11,
    Unimplemented = 12,
    Internal = 13,
    Unavailable = 14,
    DataLoss = 15,
    Unauthenticated = 16,
}

impl Code {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Ok,
            1 => Self::Canceled,
            2 => Self::Unknown,
            3 => Self::InvalidArgument,
            4 => Self::DeadlineExceeded,
            5 => Self::NotFound,
            6 => Self::AlreadyExists,
            7 => Self::PermissionDenied,
            8 => Self::ResourceExhausted,
            9 => Self::FailedPrecondition,
            10 => Self::Aborted,
            11 => Self::OutOfRange,
            12 => Self::Unimplemented,
            13 => Self::Internal,
            14 => Self::Unavailable,
            15 => Self::DataLoss,
            16 => Self::Unauthenticated,
            _ => Self::Unknown,
        }
    }
}

/// gRPC status returned in HTTP/2 `grpc-status` and `grpc-message` trailers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub code: Code,
    pub message: String,
}

impl Status {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn ok() -> Self {
        Self::new(Code::Ok, "")
    }

    pub fn invalid_argument(msg: impl Into<String>) -> Self {
        Self::new(Code::InvalidArgument, msg)
    }

    pub fn unauthenticated(msg: impl Into<String>) -> Self {
        Self::new(Code::Unauthenticated, msg)
    }

    pub fn permission_denied(msg: impl Into<String>) -> Self {
        Self::new(Code::PermissionDenied, msg)
    }

    pub fn failed_precondition(msg: impl Into<String>) -> Self {
        Self::new(Code::FailedPrecondition, msg)
    }

    pub fn resource_exhausted(msg: impl Into<String>) -> Self {
        Self::new(Code::ResourceExhausted, msg)
    }

    pub fn aborted(msg: impl Into<String>) -> Self {
        Self::new(Code::Aborted, msg)
    }

    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self::new(Code::Unavailable, msg)
    }

    pub fn unimplemented(msg: impl Into<String>) -> Self {
        Self::new(Code::Unimplemented, msg)
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(Code::Internal, msg)
    }

    pub fn deadline_exceeded(msg: impl Into<String>) -> Self {
        Self::new(Code::DeadlineExceeded, msg)
    }

    pub fn canceled(msg: impl Into<String>) -> Self {
        Self::new(Code::Canceled, msg)
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "rpc error: code = {:?} desc = {}",
            self.code, self.message
        )
    }
}

impl std::error::Error for Status {}

/// Percent-encodes a gRPC status message per the gRPC over HTTP/2 spec
/// (printable ASCII 0x20..=0x7E except `%`, everything else `%XX`).
pub fn percent_encode_grpc_message(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    for &b in msg.as_bytes() {
        if (0x20..=0x7e).contains(&b) && b != b'%' {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Decodes a percent-encoded `grpc-message` trailer value.
pub fn percent_decode_grpc_message(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi as u8) << 4) | (lo as u8));
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Maps a [`BackendError`] to the exact gRPC [`Status`] produced by Go's
/// `roleStatus`.
pub fn role_status(err: BackendError) -> Status {
    match err {
        BackendError::IntegrationDenied => {
            Status::unauthenticated("invalid integration credentials")
        }
        BackendError::RoleForbidden => Status::permission_denied("role operation forbidden"),
        BackendError::RoleConflict => Status::aborted("permissions changed; refresh before saving"),
        BackendError::RoleInvalid => Status::invalid_argument("invalid role operation"),
        BackendError::MediaE2eeChannelFull => {
            Status::resource_exhausted(MEDIA_E2EE_REASON_CHANNEL_FULL)
        }
        BackendError::ResponseTooLarge => {
            Status::resource_exhausted("protected response exceeds limit")
        }
        BackendError::Canceled => Status::canceled("context canceled"),
        BackendError::DeadlineExceeded => Status::deadline_exceeded("context deadline exceeded"),
        BackendError::Unavailable(_) | BackendError::Other(_) => {
            Status::unavailable("integration authorization unavailable")
        }
    }
}
