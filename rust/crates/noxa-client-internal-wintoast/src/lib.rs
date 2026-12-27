//! Windows Action Center toast notifications for an unpackaged desktop app.
//!
//! Port of `client/internal/wintoast`. All cross-platform types, error
//! definitions, registration plan validation (AppUserModelID, CLSID GUID,
//! HKCU registry paths), callback management, and activation input bounds live
//! here. The Windows WinRT/COM toast delivery and HKCU registry activator wait
//! for real Windows desktop hardware testing; `register`, `show`, `remove` and
//! `clear` currently report [`Error::Unsupported`].

use std::fmt;
use std::sync::{Arc, OnceLock, RwLock};

/// Exact error message of Go's `wintoast.ErrUnsupported`.
pub const ERR_UNSUPPORTED: &str = "windows toast notifications are not supported on this platform";

/// Maximum length of a Windows toast tag (IToastNotification2).
pub const MAX_TAG_LEN: usize = 64;

/// Maximum length of a Windows toast group (IToastNotification2).
pub const MAX_GROUP_LEN: usize = 64;

/// Maximum number of inline input key/value pairs accepted from an activation.
pub const MAX_USER_INPUTS: usize = 16;

/// Errors returned by Windows toast operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Toast notifications are not supported on this platform (or the Windows
    /// WinRT/COM backend is not enabled yet).
    Unsupported,
    /// One of `AppData.app_id`, `clsid` or `executable` was empty.
    MissingRegistrationFields,
    /// `AppData.clsid` is not a valid Windows GUID (`{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`).
    InvalidClsid(String),
    /// `show`, `remove` or `clear` was called before `register`.
    NotRegistered,
    /// A platform/COM/registry error message.
    Platform(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str(ERR_UNSUPPORTED),
            Self::MissingRegistrationFields => {
                f.write_str("wintoast: AppID, CLSID and Executable are required")
            }
            Self::InvalidClsid(detail) => write!(f, "wintoast: CLSID: {detail}"),
            Self::NotRegistered => f.write_str("wintoast: not registered"),
            Self::Platform(detail) => write!(f, "wintoast: {detail}"),
        }
    }
}

impl std::error::Error for Error {}

/// Identifies the application to Windows Action Center and COM activation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppData {
    /// AppUserModelID, e.g. `"noXa.Desktop"`.
    pub app_id: String,
    /// Name shown in Action Center and Windows Settings.
    pub display_name: String,
    /// Activator class GUID, `"{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}"`.
    pub clsid: String,
    /// Executable path launched by COM (`-Embedding`) when the app is closed.
    pub executable: String,
    /// Optional PNG/ICO icon path written as `IconUri`.
    pub icon_path: String,
}

/// One inline input value of an activated toast (`input id -> text`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserData {
    pub key: String,
    pub value: String,
}

/// One toast notification: finished XML plus optional tag and group.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Toast {
    pub xml: String,
    /// Up to 64 characters.
    pub tag: String,
    /// Up to 64 characters.
    pub group: String,
}

/// Callback receiving toast activations.
pub type Callback = Arc<dyn Fn(&str, &str, &[UserData]) + Send + Sync>;

/// Per-user HKCU registry writes required to register an unpackaged app's
/// toast activator on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationPlan {
    /// HKCU subkey `Software\Classes\AppUserModelId\<app_id>`.
    pub app_key: String,
    /// Registry string values under `app_key` (`DisplayName`, `CustomActivator`,
    /// and optionally `IconUri`), in deterministic order.
    pub app_values: Vec<(String, String)>,
    /// HKCU subkey `Software\Classes\CLSID\<clsid>\LocalServer32`.
    pub server_key: String,
    /// Default value `""` under `server_key`: `"<executable>"`.
    pub server_value: String,
    /// Canonical braced uppercase GUID `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`.
    pub clsid_normalized: String,
}

/// Validates `data` and computes the HKCU registry plan matching Go's
/// `wintoast.Register` on Windows.
pub fn plan_registration(data: &AppData) -> Result<RegistrationPlan, Error> {
    if data.app_id.is_empty() || data.clsid.is_empty() || data.executable.is_empty() {
        return Err(Error::MissingRegistrationFields);
    }
    let clsid_normalized = parse_windows_guid(&data.clsid)?;
    let display_name = if data.display_name.is_empty() {
        data.app_id.clone()
    } else {
        data.display_name.clone()
    };
    let app_key = format!(r"Software\Classes\AppUserModelId\{}", data.app_id);
    let mut app_values = vec![
        ("DisplayName".to_string(), display_name),
        ("CustomActivator".to_string(), data.clsid.clone()),
    ];
    if !data.icon_path.is_empty() {
        app_values.push(("IconUri".to_string(), data.icon_path.clone()));
    }
    let server_key = format!(r"Software\Classes\CLSID\{}\LocalServer32", data.clsid);
    let server_value = format!("\"{}\"", data.executable);
    Ok(RegistrationPlan {
        app_key,
        app_values,
        server_key,
        server_value,
        clsid_normalized,
    })
}

/// Parses a braced Windows GUID (`{8-4-4-4-12}` hex) as `windows.GUIDFromString`
/// requires and returns its canonical braced uppercase form.
pub fn parse_windows_guid(input: &str) -> Result<String, Error> {
    let bytes = input.as_bytes();
    if bytes.len() != 38 || bytes[0] != b'{' || bytes[37] != b'}' {
        return Err(Error::InvalidClsid("invalid GUID format".to_string()));
    }
    let inner = &input[1..37];
    let parts: Vec<&str> = inner.split('-').collect();
    if parts.len() != 5 {
        return Err(Error::InvalidClsid("invalid GUID format".to_string()));
    }
    let expected_lens = [8, 4, 4, 4, 12];
    for (part, want) in parts.iter().zip(expected_lens) {
        if part.len() != want || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::InvalidClsid("invalid GUID format".to_string()));
        }
    }
    Ok(format!("{{{}}}", inner.to_ascii_uppercase()))
}

/// Caps activation user inputs to [`MAX_USER_INPUTS`] (16), matching Go's
/// `copyUserData` bound in `activator_windows.go`.
pub fn clamp_user_inputs(inputs: &[UserData]) -> Vec<UserData> {
    inputs.iter().take(MAX_USER_INPUTS).cloned().collect()
}

fn callback_slot() -> &'static RwLock<Option<Callback>> {
    static SLOT: OnceLock<RwLock<Option<Callback>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(None))
}

/// Installs the activation handler. Passing `None` resets it to a no-op.
pub fn set_callback(cb: Option<Callback>) {
    if let Ok(mut guard) = callback_slot().write() {
        *guard = cb;
    }
}

/// Invokes the currently installed activation callback (if any) with inputs
/// bounded to [`MAX_USER_INPUTS`]. Used by tests and the future Windows COM
/// activator wiring.
pub fn dispatch_activation(app_id: &str, arguments: &str, inputs: &[UserData]) {
    let cb = callback_slot().read().ok().and_then(|g| g.clone());
    if let Some(cb) = cb {
        let clamped = clamp_user_inputs(inputs);
        cb(app_id, arguments, &clamped);
    }
}

/// Registers the application for Windows toasts.
///
/// Reports [`Error::Unsupported`] off Windows (and while the Windows
/// WinRT/COM backend awaits real Windows desktop hardware testing).
pub fn register(_data: &AppData) -> Result<(), Error> {
    Err(Error::Unsupported)
}

/// Displays a toast for `app_id`, replacing an earlier toast with the same tag
/// and group.
pub fn show(_app_id: &str, _toast: &Toast) -> Result<(), Error> {
    Err(Error::Unsupported)
}

/// Removes the toast identified by `group` and `tag` from Action Center.
pub fn remove(_app_id: &str, _group: &str, _tag: &str) -> Result<(), Error> {
    Err(Error::Unsupported)
}

/// Removes every toast for `app_id` from Action Center.
pub fn clear(_app_id: &str) -> Result<(), Error> {
    Err(Error::Unsupported)
}
