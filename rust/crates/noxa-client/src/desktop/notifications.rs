//! Native desktop notifications: silent balloon notifications, Windows Action
//! Center toast registration/XML builder/activation routing, and WinToast
//! backend trait abstractions.
//!
//! Port of:
//! - `client/notify_other.go`, `client/notify_windows.go`
//! - `client/native_toast.go`
//! - `client/internal/wintoast/wintoast.go`, `wintoast_other.go`,
//!   `wintoast_windows.go`, `activator_windows.go`

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;

// ---------------------------------------------------------------------------
// Silent Windows balloon notifications (`notify_other.go`, `notify_windows.go`)
// ---------------------------------------------------------------------------

pub const ERR_BALLOON_UNSUPPORTED: &str = "native notifications are only supported on Windows";
pub const NOTIFICATION_NO_SOUND: u32 = 0x10;
pub const NOTIFY_NIF_INFO: u32 = 0x10;
pub const NOTIFY_NIF_GUID: u32 = 0x20;
pub const NOTIFY_NIF_REALTIME: u32 = 0x40;
pub const NOTIFY_ICON_ID: u32 = 0x564F_4943; // "VOIC"
pub const NOTIFY_TITLE_MAX_UTF16: usize = 63;
pub const NOTIFY_INFO_MAX_UTF16: usize = 255;

/// Prepared payload for a silent Win32 `Shell_NotifyIconW` balloon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SilentBalloonData {
    pub id: u32,
    pub flags: u32,
    pub info_flags: u32,
    pub title_utf16: Vec<u16>,
    pub info_utf16: Vec<u16>,
}

fn encode_utf16_bounded(value: &str, max_units: usize) -> Vec<u16> {
    let mut out = Vec::with_capacity(max_units.min(value.len()));
    let mut buf = [0u16; 2];
    for ch in value.chars() {
        let units = ch.encode_utf16(&mut buf);
        if out.len() + units.len() > max_units {
            break;
        }
        out.extend_from_slice(units);
    }
    out
}

/// Encodes `title` and `text` into bounded UTF-16 buffers (63 / 255 code units)
/// without splitting surrogate pairs, with `NIF_INFO | NIF_REALTIME` and
/// `NIIF_INFO | NIIF_NOSOUND`.
pub fn build_silent_balloon_data(title: &str, text: &str) -> SilentBalloonData {
    let title_utf16 = encode_utf16_bounded(title, NOTIFY_TITLE_MAX_UTF16);
    let info_utf16 = encode_utf16_bounded(text, NOTIFY_INFO_MAX_UTF16);
    SilentBalloonData {
        id: NOTIFY_ICON_ID,
        flags: NOTIFY_NIF_INFO | NOTIFY_NIF_REALTIME,
        info_flags: 1 | NOTIFICATION_NO_SOUND,
        title_utf16,
        info_utf16,
    }
}

/// Platform backend for silent balloon notifications.
pub trait BalloonBackend: Send + Sync {
    fn show_silent_balloon(&self, data: &SilentBalloonData) -> Result<(), String>;
}

/// Non-Windows stub matching `client/notify_other.go`.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedBalloonBackend;

impl BalloonBackend for UnsupportedBalloonBackend {
    fn show_silent_balloon(&self, _data: &SilentBalloonData) -> Result<(), String> {
        Err(ERR_BALLOON_UNSUPPORTED.to_string())
    }
}

/// Coalescing balloon notifier (`Notify` in `notify_windows.go`): concurrent
/// bursts drop silently instead of queuing.
pub struct BalloonNotifier {
    backend: Arc<dyn BalloonBackend>,
    busy: Mutex<()>,
}

impl BalloonNotifier {
    pub fn new(backend: Arc<dyn BalloonBackend>) -> Self {
        Self {
            backend,
            busy: Mutex::new(()),
        }
    }

    pub fn unsupported() -> Self {
        Self::new(Arc::new(UnsupportedBalloonBackend))
    }

    /// Shows a silent balloon, or returns `""` immediately if another balloon
    /// is already being shown.
    pub fn notify(&self, title: &str, text: &str) -> String {
        let Ok(_guard) = self.busy.try_lock() else {
            return String::new();
        };
        let data = build_silent_balloon_data(title, text);
        match self.backend.show_silent_balloon(&data) {
            Ok(()) => String::new(),
            Err(err) => err,
        }
    }
}

// ---------------------------------------------------------------------------
// WinToast types, registration planning & backend trait (`internal/wintoast`)
// ---------------------------------------------------------------------------

pub const ERR_WINTOAST_UNSUPPORTED: &str =
    "windows toast notifications are not supported on this platform";
pub const WINTOAST_MAX_TAG_LEN: usize = 64;
pub const WINTOAST_MAX_GROUP_LEN: usize = 64;
pub const WINTOAST_MAX_USER_INPUTS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WinToastError {
    Unsupported,
    MissingRegistrationFields,
    InvalidClsid(String),
    NotRegistered,
    Platform(String),
}

impl fmt::Display for WinToastError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str(ERR_WINTOAST_UNSUPPORTED),
            Self::MissingRegistrationFields => {
                f.write_str("wintoast: AppID, CLSID and Executable are required")
            }
            Self::InvalidClsid(detail) => write!(f, "wintoast: CLSID: {detail}"),
            Self::NotRegistered => f.write_str("wintoast: not registered"),
            Self::Platform(detail) => write!(f, "wintoast: {detail}"),
        }
    }
}

impl std::error::Error for WinToastError {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WinToastAppData {
    pub app_id: String,
    pub display_name: String,
    pub clsid: String,
    pub executable: String,
    pub icon_path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WinToastUserData {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WinToast {
    pub xml: String,
    pub tag: String,
    pub group: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WinToastRegistrationPlan {
    pub app_key: String,
    pub app_values: Vec<(String, String)>,
    pub server_key: String,
    pub server_value: String,
    pub clsid_normalized: String,
}

/// Validates a braced Windows GUID (`{8-4-4-4-12}` hex) and returns its
/// canonical uppercase form.
pub fn parse_windows_guid(input: &str) -> Result<String, WinToastError> {
    let bytes = input.as_bytes();
    if bytes.len() != 38 || bytes[0] != b'{' || bytes[37] != b'}' {
        return Err(WinToastError::InvalidClsid(
            "invalid GUID format".to_string(),
        ));
    }
    let inner = &input[1..37];
    let parts: Vec<&str> = inner.split('-').collect();
    if parts.len() != 5 {
        return Err(WinToastError::InvalidClsid(
            "invalid GUID format".to_string(),
        ));
    }
    for (part, want) in parts.iter().zip([8usize, 4, 4, 4, 12]) {
        if part.len() != want || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(WinToastError::InvalidClsid(
                "invalid GUID format".to_string(),
            ));
        }
    }
    Ok(format!("{{{}}}", inner.to_ascii_uppercase()))
}

/// Computes the per-user HKCU registry layout for unpackaged Windows toast
/// registration (`Register` in `wintoast_windows.go`).
pub fn plan_wintoast_registration(
    data: &WinToastAppData,
) -> Result<WinToastRegistrationPlan, WinToastError> {
    if data.app_id.is_empty() || data.clsid.is_empty() || data.executable.is_empty() {
        return Err(WinToastError::MissingRegistrationFields);
    }
    if data.app_id.len() > 128
        || data.app_id.contains("..")
        || data
            .app_id
            .chars()
            .any(|c| c.is_control() || matches!(c, '\\' | '/' | '"' | '\''))
    {
        return Err(WinToastError::Platform("invalid AppID".to_string()));
    }
    if data.executable.chars().any(|c| c.is_control() || c == '"') {
        return Err(WinToastError::Platform("invalid Executable".to_string()));
    }
    if data.icon_path.chars().any(|c| c.is_control() || c == '"') {
        return Err(WinToastError::Platform("invalid IconPath".to_string()));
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
        ("CustomActivator".to_string(), clsid_normalized.clone()),
    ];
    if !data.icon_path.is_empty() {
        app_values.push(("IconUri".to_string(), data.icon_path.clone()));
    }
    let server_key = format!(r"Software\Classes\CLSID\{clsid_normalized}\LocalServer32");
    let server_value = format!("\"{}\"", data.executable);
    Ok(WinToastRegistrationPlan {
        app_key,
        app_values,
        server_key,
        server_value,
        clsid_normalized,
    })
}

/// Caps inline toast user inputs to [`WINTOAST_MAX_USER_INPUTS`] (16).
pub fn clamp_wintoast_user_inputs(inputs: &[WinToastUserData]) -> Vec<WinToastUserData> {
    inputs
        .iter()
        .take(WINTOAST_MAX_USER_INPUTS)
        .cloned()
        .collect()
}

pub type ToastActivationCallback = Arc<dyn Fn(&str, &str, &[WinToastUserData]) + Send + Sync>;

/// Platform backend for Windows Action Center toast notifications.
pub trait ToastBackend: Send + Sync {
    fn set_callback(&self, cb: Option<ToastActivationCallback>);
    fn register(&self, data: &WinToastAppData) -> Result<(), WinToastError>;
    fn show(&self, app_id: &str, toast: &WinToast) -> Result<(), WinToastError>;
    fn remove(&self, app_id: &str, group: &str, tag: &str) -> Result<(), WinToastError>;
    fn clear(&self, app_id: &str) -> Result<(), WinToastError>;
}

/// Portable non-Windows stub matching `wintoast_other.go`.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedToastBackend;

impl ToastBackend for UnsupportedToastBackend {
    fn set_callback(&self, _cb: Option<ToastActivationCallback>) {}

    fn register(&self, _data: &WinToastAppData) -> Result<(), WinToastError> {
        Err(WinToastError::Unsupported)
    }

    fn show(&self, _app_id: &str, _toast: &WinToast) -> Result<(), WinToastError> {
        Err(WinToastError::Unsupported)
    }

    fn remove(&self, _app_id: &str, _group: &str, _tag: &str) -> Result<(), WinToastError> {
        Err(WinToastError::Unsupported)
    }

    fn clear(&self, _app_id: &str) -> Result<(), WinToastError> {
        Err(WinToastError::Unsupported)
    }
}

// ---------------------------------------------------------------------------
// Action Center toast XML builder, token state & manager (`native_toast.go`)
// ---------------------------------------------------------------------------

pub const NATIVE_TOAST_APP_ID: &str = "noXa.Desktop";
pub const NATIVE_TOAST_CLSID: &str = "{13143946-1C65-46E6-A846-858A8077F17A}";
pub const NATIVE_TOAST_GROUP: &str = "noxa";
pub const NATIVE_TOAST_PREFIX: &str = "noxa-toast:v1:";
pub const NATIVE_TOAST_INPUT_ID: &str = "reply";

pub const NATIVE_TOAST_MAX_TITLE: usize = 128;
pub const NATIVE_TOAST_MAX_BODY: usize = 512;
pub const NATIVE_TOAST_MAX_LABEL: usize = 64;
pub const NATIVE_TOAST_MAX_REPLY: usize = 8192;
pub const NATIVE_TOAST_MAX_TOKENS: usize = 200;
pub const NATIVE_TOAST_TOKEN_TTL: Duration = Duration::from_secs(24 * 60 * 60);
pub const NATIVE_TOAST_EVENT: &str = "native_toast_activation";
pub const ERR_INVALID_NATIVE_TOAST: &str = "invalid native notification";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeToastRequest {
    pub token: String,
    pub conversation: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub replyable: bool,
    /// A ringing call: it stays on the screen with buttons to answer or decline.
    #[serde(default)]
    pub call: bool,
    #[serde(default)]
    pub reply_label: String,
    #[serde(default)]
    pub read_label: String,
    #[serde(default)]
    pub placeholder: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeToastActivation {
    pub token: String,
    pub action: String,
    pub conversation: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reply: String,
}

/// Validates that `token` is exactly 32 lowercase hex characters.
pub fn valid_toast_token(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Maps `conversation` to a stable 32-hex-char Action Center tag without
/// leaking the raw conversation key (`conversationToastTag`).
pub fn conversation_toast_tag(conversation: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"noxa-toast-tag\x00");
    hasher.update(conversation.as_bytes());
    let sum = hasher.finalize();
    hex::encode(&sum[..16])
}

/// Trims and clips `value` to at most `limit` Unicode scalar values, appending
/// `'…'` when truncated (`clipRunes` in `native_toast.go`).
pub fn clip_runes(value: &str, limit: usize) -> String {
    let trimmed = value.trim();
    if limit == 0 {
        return String::new();
    }
    let count = trimmed.chars().count();
    if count <= limit {
        return trimmed.to_string();
    }
    let prefix: String = trimmed.chars().take(limit - 1).collect();
    format!("{}…", prefix.trim())
}

/// Escapes XML text and attribute values following Go's `encoding/xml.EscapeText`,
/// replacing disallowed XML 1.0 control characters with U+FFFD so malicious
/// payloads cannot inject XML tags or break WinRT `XmlDocument.LoadXml`.
pub fn escape_toast_xml(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("&#34;"),
            '\'' => out.push_str("&#39;"),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\t' => out.push_str("&#x9;"),
            '\n' => out.push_str("&#xA;"),
            '\r' => out.push_str("&#xD;"),
            c if is_valid_xml_char(c) => out.push(c),
            _ => out.push('\u{FFFD}'),
        }
    }
}

fn is_valid_xml_char(c: char) -> bool {
    let cp = c as u32;
    cp == 0x09
        || cp == 0x0A
        || cp == 0x0D
        || (0x20..=0xD7FF).contains(&cp)
        || (0xE000..=0xFFFD).contains(&cp)
        || (0x10000..=0x10FFFF).contains(&cp)
}

/// Builds the silent Windows Action Center toast XML for `req`
/// (`buildToastXML` in `native_toast.go`).
pub fn build_toast_xml(req: &NativeToastRequest) -> Result<String, String> {
    if !valid_toast_token(&req.token) || req.conversation.trim().is_empty() {
        return Err(ERR_INVALID_NATIVE_TOAST.to_string());
    }
    let mut title = clip_runes(&req.title, NATIVE_TOAST_MAX_TITLE);
    if title.is_empty() {
        title = "noXa".to_string();
    }
    let body = clip_runes(&req.body, NATIVE_TOAST_MAX_BODY);
    let mut b = String::with_capacity(512);
    b.push_str(if req.call {
        "<toast scenario=\"incomingCall\" launch=\""
    } else {
        "<toast launch=\""
    });
    b.push_str(NATIVE_TOAST_PREFIX);
    b.push_str("open:");
    b.push_str(&req.token);
    b.push_str("\" activationType=\"foreground\"><visual><binding template=\"ToastGeneric\"><text hint-maxLines=\"1\">");
    escape_toast_xml(&mut b, &title);
    b.push_str("</text>");
    if !body.is_empty() {
        b.push_str("<text>");
        escape_toast_xml(&mut b, &body);
        b.push_str("</text>");
    }
    b.push_str("</binding></visual><audio silent=\"true\"/>");

    if req.call {
        let (prefix, token) = (NATIVE_TOAST_PREFIX, &req.token);
        // Answering brings the window to the front, declining does not.
        b.push_str(&format!(
            "<actions><action content=\"Answer\" arguments=\"{prefix}answer:{token}\" activationType=\"foreground\"/>\
             <action content=\"Decline\" arguments=\"{prefix}decline:{token}\" activationType=\"background\"/>"
        ));
        b.push_str("</actions></toast>");
        return Ok(b);
    }

    let mut read_label = clip_runes(&req.read_label, NATIVE_TOAST_MAX_LABEL);
    if read_label.is_empty() {
        read_label = "Mark as read".to_string();
    }
    b.push_str("<actions>");
    if req.replyable {
        let mut reply_label = clip_runes(&req.reply_label, NATIVE_TOAST_MAX_LABEL);
        if reply_label.is_empty() {
            reply_label = "Reply".to_string();
        }
        b.push_str("<input id=\"");
        b.push_str(NATIVE_TOAST_INPUT_ID);
        b.push_str("\" type=\"text\" placeHolderContent=\"");
        escape_toast_xml(
            &mut b,
            &clip_runes(&req.placeholder, NATIVE_TOAST_MAX_LABEL),
        );
        b.push_str("\"/><action content=\"");
        escape_toast_xml(&mut b, &reply_label);
        b.push_str("\" arguments=\"");
        b.push_str(NATIVE_TOAST_PREFIX);
        b.push_str("reply:");
        b.push_str(&req.token);
        b.push_str("\" activationType=\"background\" hint-inputId=\"");
        b.push_str(NATIVE_TOAST_INPUT_ID);
        b.push_str("\"/>");
    }
    b.push_str("<action content=\"");
    escape_toast_xml(&mut b, &read_label);
    b.push_str("\" arguments=\"");
    b.push_str(NATIVE_TOAST_PREFIX);
    b.push_str("read:");
    b.push_str(&req.token);
    b.push_str("\" activationType=\"background\"/></actions></toast>");
    Ok(b)
}

/// Validates and parses an Action Center activation callback payload
/// (`parseToastActivation` in `native_toast.go`).
pub fn parse_toast_activation(
    arguments: &str,
    inputs: &[WinToastUserData],
) -> Result<NativeToastActivation, String> {
    let Some(rest) = arguments.strip_prefix(NATIVE_TOAST_PREFIX) else {
        return Err(ERR_INVALID_NATIVE_TOAST.to_string());
    };
    let Some((action, token)) = rest.split_once(':') else {
        return Err(ERR_INVALID_NATIVE_TOAST.to_string());
    };
    if !valid_toast_token(token) {
        return Err(ERR_INVALID_NATIVE_TOAST.to_string());
    }
    let mut activation = NativeToastActivation {
        token: token.to_string(),
        action: action.to_string(),
        conversation: String::new(),
        reply: String::new(),
    };
    match action {
        "open" | "read" | "answer" | "decline" => {}
        "reply" => {
            for input in inputs {
                if input.key == NATIVE_TOAST_INPUT_ID {
                    activation.reply = input.value.trim().to_string();
                }
            }
            if activation.reply.is_empty()
                || activation.reply.chars().count() > NATIVE_TOAST_MAX_REPLY
            {
                return Err(ERR_INVALID_NATIVE_TOAST.to_string());
            }
        }
        _ => return Err(ERR_INVALID_NATIVE_TOAST.to_string()),
    }
    Ok(activation)
}

#[derive(Debug, Clone)]
struct NativeToastEntry {
    conversation: String,
    replyable: bool,
    expires: Instant,
}

/// Bounded, expiring single-use toast token ledger (`nativeToastState`).
#[derive(Debug, Default)]
pub struct NativeToastState {
    available: bool,
    tokens: HashMap<String, NativeToastEntry>,
}

impl NativeToastState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_available(&self) -> bool {
        self.available
    }

    pub fn set_available(&mut self, available: bool) {
        self.available = available;
    }

    /// Remembers `token` for `conversation`, pruning expired entries and
    /// evicting the oldest entry when at [`NATIVE_TOAST_MAX_TOKENS`].
    pub fn issue(&mut self, token: &str, conversation: &str, now: Instant) {
        self.issue_with_replyable(token, conversation, true, now);
    }

    /// Remembers `token` for `conversation` with its `replyable` capability,
    /// pruning expired entries and evicting the oldest entry when at
    /// [`NATIVE_TOAST_MAX_TOKENS`].
    pub fn issue_with_replyable(
        &mut self,
        token: &str,
        conversation: &str,
        replyable: bool,
        now: Instant,
    ) {
        self.tokens.retain(|_, entry| now < entry.expires);
        while self.tokens.len() >= NATIVE_TOAST_MAX_TOKENS {
            let oldest = self
                .tokens
                .iter()
                .min_by_key(|(_, entry)| entry.expires)
                .map(|(k, _)| k.clone());
            if let Some(key) = oldest {
                self.tokens.remove(&key);
            } else {
                break;
            }
        }
        self.tokens.insert(
            token.to_string(),
            NativeToastEntry {
                conversation: conversation.to_string(),
                replyable,
                expires: now + NATIVE_TOAST_TOKEN_TTL,
            },
        );
    }

    /// Consumes `token` at most once, returning its conversation if live.
    pub fn take(&mut self, token: &str, now: Instant) -> Option<String> {
        self.take_for_action(token, "open", now)
    }

    /// Consumes `token` at most once for `action`, rejecting `"reply"` on
    /// non-replyable toasts.
    pub fn take_for_action(&mut self, token: &str, action: &str, now: Instant) -> Option<String> {
        let entry = self.tokens.remove(token)?;
        if now >= entry.expires {
            return None;
        }
        if action == "reply" && !entry.replyable {
            return None;
        }
        Some(entry.conversation)
    }

    /// Finalizes a `show` attempt: on success retires older tokens for the same
    /// conversation; on failure drops only the newly issued token.
    pub fn settle(&mut self, token: &str, conversation: &str, shown: bool) {
        self.tokens.retain(|key, entry| {
            let remove = (shown && key != token && entry.conversation == conversation)
                || (!shown && key == token);
            !remove
        });
    }

    /// Drops tokens for `conversation` (or all tokens when `conversation` is empty).
    pub fn forget(&mut self, conversation: &str) {
        if conversation.is_empty() {
            self.tokens.clear();
        } else {
            self.tokens
                .retain(|_, entry| entry.conversation != conversation);
        }
    }

    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }
}

/// High-level Action Center toast coordinator (`native_toast.go`).
pub struct NativeToastManager {
    backend: Arc<dyn ToastBackend>,
    emit: Arc<dyn Fn(NativeToastActivation) + Send + Sync>,
    raise: Arc<dyn Fn() + Send + Sync>,
    /// Serializes `show` and `clear` transactions so replacement and settlement
    /// never race, while keeping `state` free for activation callbacks.
    op_lock: Mutex<()>,
    state: Mutex<NativeToastState>,
}

impl NativeToastManager {
    pub fn new(
        backend: Arc<dyn ToastBackend>,
        emit: Arc<dyn Fn(NativeToastActivation) + Send + Sync>,
        raise: Arc<dyn Fn() + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            backend,
            emit,
            raise,
            op_lock: Mutex::new(()),
            state: Mutex::new(NativeToastState::new()),
        })
    }

    /// Registers the app with the toast backend, installs the activation
    /// callback, and clears stale toasts from prior runs.
    pub fn init(self: &Arc<Self>, executable: &str, icon_path: &str) -> bool {
        let _op_guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let data = WinToastAppData {
            app_id: NATIVE_TOAST_APP_ID.to_string(),
            display_name: "noXa".to_string(),
            clsid: NATIVE_TOAST_CLSID.to_string(),
            executable: executable.to_string(),
            icon_path: icon_path.to_string(),
        };
        let weak = Arc::downgrade(self);
        self.backend
            .set_callback(Some(Arc::new(move |_app_id, arguments, inputs| {
                if let Some(mgr) = weak.upgrade() {
                    let clamped = clamp_wintoast_user_inputs(inputs);
                    mgr.handle_activation(arguments, &clamped, Instant::now());
                }
            })));
        if let Err(err) = self.backend.register(&data) {
            self.backend.set_callback(None);
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_available(false);
            if err != WinToastError::Unsupported {
                warn!(error = %err, "native notifications unavailable");
            }
            return false;
        }
        let _ = self.backend.clear(NATIVE_TOAST_APP_ID);
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_available(true);
        true
    }

    pub fn available(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_available()
    }

    /// Shows or replaces the conversation's toast (`ShowNativeToast`).
    pub fn show(&self, req: &NativeToastRequest, now: Instant) -> Result<(), String> {
        let _op_guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.available() {
            return Err("native notifications are unavailable".to_string());
        }
        let xml = build_toast_xml(req)?;
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .issue_with_replyable(&req.token, &req.conversation, req.replyable, now);

        let toast = WinToast {
            xml,
            tag: conversation_toast_tag(&req.conversation),
            group: NATIVE_TOAST_GROUP.to_string(),
        };
        let res = self.backend.show(NATIVE_TOAST_APP_ID, &toast);
        self.state.lock().unwrap_or_else(|e| e.into_inner()).settle(
            &req.token,
            &req.conversation,
            res.is_ok(),
        );

        if let Err(err) = res {
            warn!(error = %err, "native notification failed");
            return Err("native notification failed".to_string());
        }
        Ok(())
    }

    /// Removes the conversation's toast (or all toasts when `conversation` is empty).
    pub fn clear(&self, conversation: &str) {
        let _op_guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.available() {
            return;
        }
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .forget(conversation);
        if conversation.is_empty() {
            let _ = self.backend.clear(NATIVE_TOAST_APP_ID);
        } else {
            let _ = self.backend.remove(
                NATIVE_TOAST_APP_ID,
                NATIVE_TOAST_GROUP,
                &conversation_toast_tag(conversation),
            );
        }
    }

    /// Validates an incoming activation, emits the activation BEFORE raising
    /// the window, and raises on `"open"` and `"answer"` (including stale prior-run toasts).
    pub fn handle_activation(&self, arguments: &str, inputs: &[WinToastUserData], now: Instant) {
        let Ok(mut activation) = parse_toast_activation(arguments, inputs) else {
            if arguments.starts_with(&format!("{NATIVE_TOAST_PREFIX}open:")) || arguments.is_empty()
            {
                (self.raise)();
            }
            return;
        };
        let conversation = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_for_action(&activation.token, &activation.action, now);
        if let Some(conv) = conversation {
            activation.conversation = conv;
            (self.emit)(activation.clone());
        }
        if matches!(activation.action.as_str(), "open" | "answer") {
            (self.raise)();
        }
    }
}
