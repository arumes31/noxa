//! "PWA / Mobile login": what the window that links a phone shows.

use std::fmt;
use std::sync::Arc;

use zeroize::Zeroizing;

/// Contents of `DialogState::DeviceLink`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeviceLinkDialog {
    pub step: DeviceLinkStep,
    /// Opened from the settings, which come back when it closes.
    pub return_to_settings: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum DeviceLinkStep {
    /// Waits for the server to make the link.
    #[default]
    Creating,
    Waiting(DeviceLinkOffer),
    Expired,
    /// A device opened the link. Starts as [`DeviceLinkStep::claimed`].
    Claimed {
        /// Calculated from the key of that device. Nothing else about the
        /// device is shown: the server could have written it.
        number: String,
        /// The decision is on its way.
        deciding: bool,
        /// When the number appeared (UI time). Nobody compares it at once, so
        /// a click that was meant for something else must not approve.
        shown_at: Option<f64>,
    },
    /// A second device opened the same link, so nobody knows which is which.
    ClaimedTwice,
    /// With the name of the new device.
    Approved(String),
    Denied,
    /// The approval went out, but no answer came back.
    Unknown,
    /// This server has no web app.
    Unsupported,
    Failed(String),
}

impl DeviceLinkStep {
    /// A device with this number asks, and nothing is decided yet.
    #[must_use]
    pub fn claimed(number: String) -> Self {
        Self::Claimed {
            number,
            deciding: false,
            shown_at: None,
        }
    }
}

/// For [`DeviceLinkStep::Unknown`].
pub const DEVICE_LINK_UNKNOWN: &str = "The server did not answer, so the device may be linked or \
    not. Check the list in Settings → Devices & E2EE Trust before you try again.";

/// A link that waits for a phone. Who knows the code or the picture can open
/// it, so `Debug` leaves them out.
#[derive(Clone, Default, PartialEq)]
pub struct DeviceLinkOffer {
    pub code: Zeroizing<String>,
    pub code_shown: bool,
    pub qr: Option<Arc<egui::ColorImage>>,
    pub seconds_left: u64,
    /// Public address of the web app, without the secret. Empty if it may not
    /// be opened.
    pub web_app: String,
    /// The host of the link and the one of the server, if they differ.
    pub other_host: Option<(String, String)>,
}

impl fmt::Debug for DeviceLinkOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceLinkOffer")
            .field("seconds_left", &self.seconds_left)
            .finish_non_exhaustive()
    }
}

/// Everything that can be done in the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceLinkAction {
    Open,
    /// Withdraws the link and makes another one.
    NewCode,
    /// With the number that was on the screen.
    Approve(String),
    Deny,
}
