//! The picture of a role: a small PNG carried as a data URL.

use std::fmt;

use crate::roles::RoleEvaluator;

pub const MAX_ROLE_ICON_BYTES: usize = 8 * 1024;
pub const MAX_ROLE_ICON_DIMENSION: i64 = 32;
/// Keeps the shared image dictionary of a snapshot and the management
/// response below the frame limit.
pub const MAX_ROLE_ICON_IMAGES_ENCODED: usize = 128 * 1024;
const PREFIX: &str = "data:image/png;base64,";

/// Why the picture of a role is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconError {
    Form,
    Encoding,
    Dimensions,
    Png,
}

impl fmt::Display for IconError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Form => "role icon must be a PNG up to 8 KiB and 32 x 32 pixels",
            Self::Encoding => "invalid role icon encoding",
            Self::Dimensions => "role icon must be at most 32 x 32 pixels",
            Self::Png => "invalid role icon PNG",
        })
    }
}

impl std::error::Error for IconError {}

pub(crate) fn validate_role_icon(value: Option<&str>) -> Result<(), IconError> {
    let raw = value.unwrap_or("");
    if raw.is_empty() {
        return Ok(());
    }
    let longest = PREFIX.len() + MAX_ROLE_ICON_BYTES.div_ceil(3) * 4;
    let Some(encoded) = raw.strip_prefix(PREFIX).filter(|_| raw.len() <= longest) else {
        return Err(IconError::Form);
    };
    // Go's decoder skips line breaks; the canonical encoding has none.
    let data = noxa_gocompat_base64::decode_std_strict(encoded.as_bytes())
        .ok()
        .filter(|data| data.len() <= MAX_ROLE_ICON_BYTES && !encoded.contains(['\r', '\n']))
        .ok_or(IconError::Encoding)?;
    let side = 1..=MAX_ROLE_ICON_DIMENSION;
    noxa_gocompat_png::decode_config(&data)
        .filter(|config| side.contains(&config.width) && side.contains(&config.height))
        .ok_or(IconError::Dimensions)?;
    if noxa_gocompat_png::decodes(&data) {
        Ok(())
    } else {
        Err(IconError::Png)
    }
}

impl RoleEvaluator {
    /// The picture of a role, or nothing. It exposes one public cosmetic and
    /// no authority data.
    pub fn role_image(&self, role_id: i64) -> &str {
        self.roles
            .get(&role_id)
            .and_then(|r| r.icon_image.as_deref())
            .unwrap_or("")
    }
}
