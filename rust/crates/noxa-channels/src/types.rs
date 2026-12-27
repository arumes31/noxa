//! Channel persistence types and validation (port of `internal/channels/types.go`).

use crate::error::Error;

/// Integer discriminator for temporary channels.
pub const CHANNEL_TYPE_TEMPORARY: i8 = 0;
/// Integer discriminator for semi-permanent channels.
pub const CHANNEL_TYPE_SEMI_PERMANENT: i8 = 1;
/// Integer discriminator for permanent channels.
pub const CHANNEL_TYPE_PERMANENT: i8 = 2;

/// Distinguishes temporary, semi-permanent, and permanent channels.
/// Mirrors the `channel_type SMALLINT` column in the `channels` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i8)]
pub enum ChannelType {
    /// Automatically deleted after a grace period once empty.
    Temporary = CHANNEL_TYPE_TEMPORARY,
    /// Persists across restarts; may be explicitly deleted.
    SemiPermanent = CHANNEL_TYPE_SEMI_PERMANENT,
    /// Persists across restarts and intended to be long-lived.
    Permanent = CHANNEL_TYPE_PERMANENT,
}

impl ChannelType {
    #[must_use]
    pub const fn as_i8(self) -> i8 {
        self as i8
    }

    #[must_use]
    pub const fn as_i16(self) -> i16 {
        self as i16
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self as i64
    }
}

/// Validates an integer before converting it to [`ChannelType`], rejecting
/// out-of-range values (such as `-1` or `256`) that narrowing would wrap.
pub fn parse_channel_type(value: i64) -> Result<ChannelType, Error> {
    match value {
        0 => Ok(ChannelType::Temporary),
        1 => Ok(ChannelType::SemiPermanent),
        2 => Ok(ChannelType::Permanent),
        other => Err(Error::InvalidChannelType(other)),
    }
}
