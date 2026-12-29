//! Windows desktop system backends:
//! - [`Win32DesktopIntegrationBackend`] (HKCU Run autostart + `noxa://` protocol)
//! - [`Win32DisplayCapturePowerBackend`] (`SetThreadExecutionState` keep-awake)
//! - [`Win32PriorityBoostBackend`] (`GetPriorityClass` / `SetPriorityClass`)
//! - [`Win32CpuTimeBackend`] (`GetSystemTimes`)
//! - [`Win32BalloonBackend`] (`Shell_NotifyIconW` `NIF_INFO` silent balloon)
//! - [`Win32WindowControlBackend`] (`EnumWindows` + `WS_EX_LAYERED` opacity + `FlashWindow`)
//! - [`Win32TaskbarBackend`] (`WM_SETICON` small/big window icons)
//! - [`Win32ToastBackend`] (HKCU `AppUserModelId` / `CLSID\LocalServer32` + balloon fallback)

#[cfg(target_os = "windows")]
use std::collections::HashSet;
#[cfg(target_os = "windows")]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};

use noxa_client::desktop::{
    BalloonBackend, CpuTimeBackend, DesktopIntegrationBackend, DisplayCapturePowerBackend,
    PriorityBoostBackend, SecondInstanceData, SilentBalloonData, SystemTimes, TaskbarBackend,
    ToastActivationCallback, ToastBackend, TrayIconKey, WinToast, WinToastAppData, WinToastError,
    WindowControlBackend, build_silent_balloon_data, plan_wintoast_registration,
};

// ---------------------------------------------------------------------------
// Shared UTF-16, XML text extraction & overlay HWND tracking helpers
// ---------------------------------------------------------------------------

/// Encodes `value` into a NUL-terminated UTF-16 vector (useful for Win32 `*W` APIs).
#[must_use]
pub fn to_wide_nul(value: &str) -> Vec<u16> {
    let mut out: Vec<u16> = value.encode_utf16().filter(|&u| u != 0).collect();
    out.push(0);
    out
}

/// Encodes `value` into at most `max_units` UTF-16 code units plus a trailing
/// NUL without splitting surrogate pairs.
#[must_use]
pub fn encode_utf16_bounded_nul(value: &str, max_units: usize) -> Vec<u16> {
    let mut out = Vec::with_capacity(max_units.saturating_add(1).min(value.len() + 1));
    let mut buf = [0u16; 2];
    for ch in value.chars() {
        if ch == '\0' {
            continue;
        }
        let units = ch.encode_utf16(&mut buf);
        if out.len() + units.len() > max_units {
            break;
        }
        out.extend_from_slice(units);
    }
    out.push(0);
    out
}

/// Extracts `(title, body)` text elements from Windows toast XML for silent
/// balloon fallback rendering.
#[must_use]
pub fn extract_toast_xml_texts(xml: &str) -> (String, String) {
    let mut texts = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<text") {
        let after_tag = &rest[start + 5..];
        let Some(open_end) = after_tag.find('>') else {
            break;
        };
        let content_start = &after_tag[open_end + 1..];
        let Some(close) = content_start.find("</text>") else {
            break;
        };
        texts.push(unescape_xml_entities(&content_start[..close]));
        rest = &content_start[close + 7..];
        if texts.len() >= 2 {
            break;
        }
    }
    let title = texts
        .first()
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| "noXa".to_owned());
    let body = texts.get(1).cloned().unwrap_or_default();
    (title, body)
}

fn unescape_xml_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        let tail = &rest[idx..];
        if let Some(semi) = tail.find(';') {
            let entity = &tail[1..semi];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" | "#34" => out.push('"'),
                "apos" | "#39" => out.push('\''),
                "#x9" | "#9" => out.push('\t'),
                "#xA" | "#xa" | "#10" => out.push('\n'),
                "#xD" | "#xd" | "#13" => out.push('\r'),
                _ => {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            rest = &tail[semi + 1..];
        } else {
            out.push_str(tail);
            return out;
        }
    }
    out.push_str(rest);
    out
}

/// Reports whether a Win32 window class belongs to internal noXa helper
/// windows or well-known OS/runtime hidden helper windows (IME/OLE/Cicero)
/// that must never be selected as the main application window.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn is_excluded_window_class(class_name: &str) -> bool {
    class_name.starts_with("NoXa")
        || matches!(
            class_name,
            "Default IME"
                | "MSCTFIME UI"
                | "OleMainThreadWndClass"
                | "CicMarshalWndClass"
                | "MS_WebcheckMonitor"
        )
}

#[cfg(target_os = "windows")]
fn overlay_hwnds() -> &'static Mutex<HashSet<usize>> {
    static HWNDS: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
    HWNDS.get_or_init(|| Mutex::new(HashSet::new()))
}

#[cfg(target_os = "windows")]
pub(crate) fn register_overlay_hwnd(hwnd: usize) {
    if hwnd != 0 {
        overlay_hwnds()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(hwnd);
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn unregister_overlay_hwnd(hwnd: usize) {
    if hwnd != 0 {
        overlay_hwnds()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&hwnd);
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn is_overlay_hwnd(hwnd: usize) -> bool {
    overlay_hwnds()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&hwnd)
}

// ---------------------------------------------------------------------------
// 1. Desktop integration (HKCU Run autostart + noxa:// protocol)
// ---------------------------------------------------------------------------

/// Native Windows [`DesktopIntegrationBackend`] managing HKCU Run autostart
/// and HKCU `Software\Classes\noxa` protocol registration.
#[derive(Debug, Default)]
pub struct Win32DesktopIntegrationBackend {
    startup_mu: Mutex<()>,
}

impl Win32DesktopIntegrationBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            startup_mu: Mutex::new(()),
        }
    }
}

impl DesktopIntegrationBackend for Win32DesktopIntegrationBackend {
    fn start_with_windows_enabled(&self) -> bool {
        let _guard = self.startup_mu.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(target_os = "windows")]
        {
            win32_impl::reg_query_string(
                noxa_client::desktop::AUTOSTART_RUN_KEY,
                noxa_client::desktop::AUTOSTART_VALUE_NAME,
            )
            .is_some()
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    fn set_start_with_windows(&self, enabled: bool) -> Result<(), String> {
        let _guard = self.startup_mu.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(target_os = "windows")]
        {
            if !enabled {
                return win32_impl::reg_delete_value(
                    noxa_client::desktop::AUTOSTART_RUN_KEY,
                    noxa_client::desktop::AUTOSTART_VALUE_NAME,
                );
            }
            let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
            let exe_str = exe
                .to_str()
                .ok_or_else(|| "executable path is not valid UTF-8".to_owned())?;
            let cmd = noxa_client::desktop::autostart_command(exe_str);
            if cmd.is_empty() {
                return Err("executable path failed autostart validation".to_owned());
            }
            win32_impl::reg_set_string(
                noxa_client::desktop::AUTOSTART_RUN_KEY,
                noxa_client::desktop::AUTOSTART_VALUE_NAME,
                &cmd,
            )
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = enabled;
            Ok(())
        }
    }

    fn register_desktop_integration(&self, exe: &str) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            {
                let _guard = self.startup_mu.lock().unwrap_or_else(|e| e.into_inner());
                let expected = noxa_client::desktop::autostart_command(exe);
                if !expected.is_empty()
                    && let Some(current) = win32_impl::reg_query_string(
                        noxa_client::desktop::AUTOSTART_RUN_KEY,
                        noxa_client::desktop::AUTOSTART_VALUE_NAME,
                    )
                    && current != expected
                {
                    win32_impl::reg_set_string(
                        noxa_client::desktop::AUTOSTART_RUN_KEY,
                        noxa_client::desktop::AUTOSTART_VALUE_NAME,
                        &expected,
                    )?;
                }
            }
            for (path, name, value) in noxa_client::desktop::protocol_registry_entries(exe) {
                if win32_impl::reg_query_string(&path, &name).as_deref() != Some(value.as_str()) {
                    win32_impl::reg_set_string(&path, &name, &value)?;
                }
            }
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = exe;
            Ok(())
        }
    }

    fn try_adopt_single_instance(
        &self,
        _unique_id: &str,
        _on_second_instance: Arc<dyn Fn(SecondInstanceData) + Send + Sync>,
    ) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// 2. Display capture power (SetThreadExecutionState on dedicated thread)
// ---------------------------------------------------------------------------

/// Native Windows [`DisplayCapturePowerBackend`] driving
/// `SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED)`
/// on a dedicated worker thread so execution-state flags apply cleanly regardless
/// of which Tokio/UI thread acquires or releases a capture lease.
pub struct Win32DisplayCapturePowerBackend {
    #[cfg(target_os = "windows")]
    inner: Mutex<win32_impl::PowerState>,
}

impl Default for Win32DisplayCapturePowerBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Win32DisplayCapturePowerBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "windows")]
            inner: Mutex::new(win32_impl::PowerState::new()),
        }
    }
}

impl Drop for Win32DisplayCapturePowerBackend {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

impl DisplayCapturePowerBackend for Win32DisplayCapturePowerBackend {
    fn create(&self) -> Result<usize, String> {
        #[cfg(target_os = "windows")]
        {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .create_handle()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(noxa_client::desktop::ERR_DISPLAY_CAPTURE_POWER_UNSUPPORTED.to_owned())
        }
    }

    fn set(&self, handle: usize, kind: u32) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_kind(handle, kind, true)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (handle, kind);
            Ok(())
        }
    }

    fn clear(&self, handle: usize, kind: u32) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_kind(handle, kind, false)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (handle, kind);
            Ok(())
        }
    }

    fn close(&self, handle: usize) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .close_handle(handle)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = handle;
            Ok(())
        }
    }

    fn state(&self) -> Result<(u64, bool), String> {
        #[cfg(target_os = "windows")]
        {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .snapshot()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(noxa_client::desktop::ERR_DISPLAY_CAPTURE_POWER_UNSUPPORTED.to_owned())
        }
    }

    fn shutdown(&self) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .shutdown()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Process priority boost (GetPriorityClass / SetPriorityClass)
// ---------------------------------------------------------------------------

/// Native Windows [`PriorityBoostBackend`] elevating the current process to
/// `ABOVE_NORMAL_PRIORITY_CLASS` (without ever lowering higher classes) and
/// restoring the saved priority class when released.
#[derive(Debug, Default)]
pub struct Win32PriorityBoostBackend {
    #[cfg(target_os = "windows")]
    saved_class: Mutex<Option<u32>>,
}

impl Win32PriorityBoostBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "windows")]
            saved_class: Mutex::new(None),
        }
    }
}

impl PriorityBoostBackend for Win32PriorityBoostBackend {
    fn apply(&self, on: bool) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            let mut guard = self.saved_class.lock().unwrap_or_else(|e| e.into_inner());
            if !on {
                if let Some(prev) = *guard {
                    win32_impl::set_current_priority_class(prev)?;
                    *guard = None;
                }
                return Ok(());
            }
            if guard.is_some() {
                return Ok(());
            }
            let current = win32_impl::get_current_priority_class()?;
            let (boosted, _) = noxa_client::desktop::compute_boosted_priorities(
                current,
                noxa_client::desktop::GPU_PRIORITY_UNTOUCHED,
            );
            if boosted != current {
                win32_impl::set_current_priority_class(boosted)?;
            }
            *guard = Some(current);
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = on;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Host CPU time sampler (GetSystemTimes)
// ---------------------------------------------------------------------------

/// Native Windows [`CpuTimeBackend`] calling `GetSystemTimes`.
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32CpuTimeBackend;

impl CpuTimeBackend for Win32CpuTimeBackend {
    fn system_times(&self) -> Option<SystemTimes> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::get_system_times()
        }
        #[cfg(not(target_os = "windows"))]
        {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Silent balloon notifications (Shell_NotifyIconW NIF_INFO)
// ---------------------------------------------------------------------------

/// Native Windows [`BalloonBackend`] posting silent `Shell_NotifyIconW`
/// `NIF_INFO` balloon notifications.
#[derive(Debug, Default)]
pub struct Win32BalloonBackend;

impl Win32BalloonBackend {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl BalloonBackend for Win32BalloonBackend {
    fn show_silent_balloon(&self, data: &SilentBalloonData) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::show_silent_balloon(data)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = data;
            Err(noxa_client::desktop::ERR_BALLOON_UNSUPPORTED.to_owned())
        }
    }
}

// ---------------------------------------------------------------------------
// 6. Main window opacity & flash (EnumWindows + SetLayeredWindowAttributes)
// ---------------------------------------------------------------------------

/// Native Windows [`WindowControlBackend`] locating the process's main top-level
/// HWND via `EnumWindows` + `GetWindowThreadProcessId` and applying real
/// layered-window opacity (`WS_EX_LAYERED` + `SetLayeredWindowAttributes`) and
/// taskbar flash (`FlashWindow`).
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32WindowControlBackend;

impl WindowControlBackend for Win32WindowControlBackend {
    fn flash_window_once(&self) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::flash_main_window()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(())
        }
    }

    fn set_window_opacity(&self, pct: i32) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            let alpha = noxa_client::desktop::opacity_to_alpha(pct);
            win32_impl::set_main_window_opacity(alpha)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = pct;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// 7. Taskbar icon updates (WM_SETICON)
// ---------------------------------------------------------------------------

/// Native Windows [`TaskbarBackend`] updating the main window's small and large
/// icons (`WM_SETICON`) with cached process-lifetime `HICON` handles.
pub struct Win32TaskbarBackend {
    #[cfg(target_os = "windows")]
    cache: Mutex<win32_impl::TaskbarIconHandles>,
}

impl Default for Win32TaskbarBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Win32TaskbarBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "windows")]
            cache: Mutex::new(win32_impl::TaskbarIconHandles::new()),
        }
    }
}

impl TaskbarBackend for Win32TaskbarBackend {
    fn set_taskbar_icon(&self, key: TrayIconKey) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            win32_impl::set_taskbar_window_icon(&mut guard, key)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = key;
            Ok(())
        }
    }

    fn shutdown_taskbar_overlay(&self) -> Result<(), String> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 8. Windows Toast registration (HKCU AppUserModelId + CLSID + balloon fallback)
// ---------------------------------------------------------------------------

/// Native Windows [`ToastBackend`] registering HKCU `AppUserModelId` and
/// `CLSID\LocalServer32` from [`plan_wintoast_registration`] and delivering
/// notifications via [`Win32BalloonBackend`] silent balloon fallback.
pub struct Win32ToastBackend {
    callback: Mutex<Option<ToastActivationCallback>>,
    registered: Mutex<bool>,
    #[cfg(target_os = "windows")]
    active_balloons: Mutex<std::collections::HashMap<(String, String), (usize, u32)>>,
}

impl Default for Win32ToastBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Win32ToastBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            callback: Mutex::new(None),
            registered: Mutex::new(false),
            #[cfg(target_os = "windows")]
            active_balloons: Mutex::new(std::collections::HashMap::new()),
        }
    }
}

impl ToastBackend for Win32ToastBackend {
    fn set_callback(&self, cb: Option<ToastActivationCallback>) {
        *self.callback.lock().unwrap_or_else(|e| e.into_inner()) = cb;
    }

    fn register(&self, data: &WinToastAppData) -> Result<(), WinToastError> {
        let plan = plan_wintoast_registration(data)?;
        #[cfg(target_os = "windows")]
        {
            for (name, value) in &plan.app_values {
                win32_impl::reg_set_string(&plan.app_key, name, value)
                    .map_err(WinToastError::Platform)?;
            }
            win32_impl::reg_set_string(&plan.server_key, "", &plan.server_value)
                .map_err(WinToastError::Platform)?;
            *self.registered.lock().unwrap_or_else(|e| e.into_inner()) = true;
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = plan;
            Err(WinToastError::Unsupported)
        }
    }

    fn show(&self, _app_id: &str, toast: &WinToast) -> Result<(), WinToastError> {
        if !*self.registered.lock().unwrap_or_else(|e| e.into_inner()) {
            return Err(WinToastError::NotRegistered);
        }
        // Reject actionable/inline-reply toasts honestly so `NativeToastManager`
        // does not retain dead reply tokens; the bridge falls back to text-only
        // `BalloonNotifier` delivery when native toast delivery fails.
        if toast.xml.contains("<actions") || toast.xml.contains("<input") {
            return Err(WinToastError::Unsupported);
        }
        #[cfg(target_os = "windows")]
        {
            let (title, body) = extract_toast_xml_texts(&toast.xml);
            let balloon_data = build_silent_balloon_data(&title, &body);
            let (hwnd, uid) = win32_impl::show_silent_balloon_tracked(&balloon_data)
                .map_err(WinToastError::Platform)?;
            if !toast.tag.is_empty() {
                let mut map = self
                    .active_balloons
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some((old_hwnd, old_uid)) =
                    map.insert((toast.group.clone(), toast.tag.clone()), (hwnd, uid))
                {
                    win32_impl::delete_balloon_uid(old_hwnd, old_uid);
                }
            }
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = toast;
            Err(WinToastError::Unsupported)
        }
    }

    fn remove(&self, _app_id: &str, group: &str, tag: &str) -> Result<(), WinToastError> {
        #[cfg(target_os = "windows")]
        {
            let removed = self
                .active_balloons
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(group.to_owned(), tag.to_owned()));
            if let Some((hwnd, uid)) = removed {
                win32_impl::delete_balloon_uid(hwnd, uid);
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (group, tag);
        }
        Ok(())
    }

    fn clear(&self, _app_id: &str) -> Result<(), WinToastError> {
        #[cfg(target_os = "windows")]
        {
            let entries: Vec<(usize, u32)> = self
                .active_balloons
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain()
                .map(|(_, v)| v)
                .collect();
            for (hwnd, uid) in entries {
                win32_impl::delete_balloon_uid(hwnd, uid);
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Windows FFI implementations (zero unsafe on non-Windows)
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::collections::HashMap;
    use std::io;
    use std::mem;
    use std::ptr;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::Duration;

    use noxa_client::desktop::{
        DISPLAY_CAPTURE_DISPLAY_REQUIRED, DISPLAY_CAPTURE_SYSTEM_REQUIRED, PowerTransitionTracker,
        SilentBalloonData, SystemTimes, TrayIconKey, filetime_value, taskbar_clamp_metric,
        tray_encode_icon, tray_ico_entry,
    };
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, FILETIME, HWND, LPARAM,
    };
    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, EXECUTION_STATE,
        SetThreadExecutionState,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, GetPriorityClass, GetSystemTimes, SetPriorityClass,
    };
    use windows_sys::Win32::UI::Shell::{
        NIF_INFO, NIF_REALTIME, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateIconFromResourceEx, DestroyIcon, EnumWindows, FlashWindow, GW_OWNER, GWL_EXSTYLE,
        GWL_STYLE, GetClassNameW, GetSystemMetrics, GetWindow, GetWindowLongW,
        GetWindowThreadProcessId, HICON, ICON_BIG, ICON_SMALL, InternalGetWindowText, IsWindow,
        IsWindowVisible, LWA_ALPHA, PostMessageW, SM_CXICON, SM_CXSMICON,
        SetLayeredWindowAttributes, SetWindowLongW, WM_SETICON, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
        WS_OVERLAPPEDWINDOW,
    };

    use super::{is_excluded_window_class, is_overlay_hwnd, to_wide_nul};

    // --- HKCU Registry helpers ---

    #[allow(unsafe_code)]
    pub(super) fn reg_query_string(subkey: &str, value_name: &str) -> Option<String> {
        let subkey_w = to_wide_nul(subkey);
        let value_w = to_wide_nul(value_name);
        let mut hkey: HKEY = ptr::null_mut();
        // SAFETY: `subkey_w` is NUL-terminated UTF-16 and `hkey` is a valid out-pointer.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let mut kind: u32 = 0;
        let mut byte_len: u32 = 0;
        // SAFETY: First call queries required buffer byte size with null data pointer.
        let size_status = unsafe {
            RegQueryValueExW(
                hkey,
                value_w.as_ptr(),
                ptr::null(),
                &mut kind,
                ptr::null_mut(),
                &mut byte_len,
            )
        };
        if size_status != ERROR_SUCCESS || kind != REG_SZ || byte_len == 0 || byte_len > 65_536 {
            // SAFETY: Close the opened registry handle.
            unsafe {
                RegCloseKey(hkey);
            }
            return None;
        }
        let word_len = (byte_len as usize).div_ceil(2);
        let mut buf = vec![0u16; word_len];
        let mut actual_bytes = (buf.len() * 2) as u32;
        // SAFETY: `buf` has capacity `actual_bytes` bytes for `RegQueryValueExW`.
        let read_status = unsafe {
            RegQueryValueExW(
                hkey,
                value_w.as_ptr(),
                ptr::null(),
                &mut kind,
                buf.as_mut_ptr().cast::<u8>(),
                &mut actual_bytes,
            )
        };
        // SAFETY: Always close `hkey`.
        unsafe {
            RegCloseKey(hkey);
        }
        if read_status != ERROR_SUCCESS {
            return None;
        }
        let valid_words = (actual_bytes as usize / 2).min(buf.len());
        let slice = &buf[..valid_words];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        Some(String::from_utf16_lossy(&slice[..end]))
    }

    #[allow(unsafe_code)]
    pub(super) fn reg_set_string(
        subkey: &str,
        value_name: &str,
        value: &str,
    ) -> Result<(), String> {
        let subkey_w = to_wide_nul(subkey);
        let value_name_w = to_wide_nul(value_name);
        let value_w = to_wide_nul(value);
        let mut hkey: HKEY = ptr::null_mut();
        // SAFETY: Creates or opens HKCU subkey with `KEY_SET_VALUE`.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                ptr::null(),
                &mut hkey,
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!("RegCreateKeyExW(HKCU\\{subkey}): error {status}"));
        }
        let byte_len = (value_w.len() * 2) as u32;
        // SAFETY: `value_w` is NUL-terminated UTF-16 of `byte_len` bytes.
        let set_status = unsafe {
            RegSetValueExW(
                hkey,
                value_name_w.as_ptr(),
                0,
                REG_SZ,
                value_w.as_ptr().cast::<u8>(),
                byte_len,
            )
        };
        // SAFETY: Close `hkey`.
        unsafe {
            RegCloseKey(hkey);
        }
        if set_status != ERROR_SUCCESS {
            return Err(format!(
                "RegSetValueExW(HKCU\\{subkey}\\{value_name}): error {set_status}"
            ));
        }
        Ok(())
    }

    #[allow(unsafe_code)]
    pub(super) fn reg_delete_value(subkey: &str, value_name: &str) -> Result<(), String> {
        let subkey_w = to_wide_nul(subkey);
        let value_name_w = to_wide_nul(value_name);
        let mut hkey: HKEY = ptr::null_mut();
        // SAFETY: Open HKCU subkey to delete `value_name`.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if status != ERROR_SUCCESS {
            return Err(format!("RegOpenKeyExW(HKCU\\{subkey}): error {status}"));
        }
        // SAFETY: `value_name_w` is NUL-terminated UTF-16.
        let del_status = unsafe { RegDeleteValueW(hkey, value_name_w.as_ptr()) };
        // SAFETY: Close `hkey`.
        unsafe {
            RegCloseKey(hkey);
        }
        if del_status != ERROR_SUCCESS && del_status != ERROR_FILE_NOT_FOUND {
            return Err(format!(
                "RegDeleteValueW(HKCU\\{subkey}\\{value_name}): error {del_status}"
            ));
        }
        Ok(())
    }

    // --- Display capture power worker (SetThreadExecutionState) ---

    enum PowerCmd {
        Apply {
            flags: EXECUTION_STATE,
            reply: mpsc::SyncSender<Result<(), String>>,
        },
        Shutdown,
    }

    pub(super) struct PowerState {
        next_handle: usize,
        active_handle: Option<usize>,
        display_req: bool,
        system_req: bool,
        closed: bool,
        tracker: PowerTransitionTracker,
        tx: Option<mpsc::Sender<PowerCmd>>,
        thread: Option<JoinHandle<()>>,
    }

    impl PowerState {
        pub(super) fn new() -> Self {
            Self {
                next_handle: 1,
                active_handle: None,
                display_req: false,
                system_req: false,
                closed: false,
                tracker: PowerTransitionTracker::new(),
                tx: None,
                thread: None,
            }
        }

        #[allow(unsafe_code)]
        fn ensure_worker(&mut self) -> Result<&mpsc::Sender<PowerCmd>, String> {
            if self.tx.is_none() {
                let (tx, rx) = mpsc::channel::<PowerCmd>();
                let handle = std::thread::Builder::new()
                    .name("noxa-win32-power".to_owned())
                    .spawn(move || {
                        while let Ok(cmd) = rx.recv() {
                            match cmd {
                                PowerCmd::Apply { flags, reply } => {
                                    // SAFETY: `SetThreadExecutionState` sets execution
                                    // state flags strictly for this dedicated worker thread.
                                    let prev = unsafe { SetThreadExecutionState(flags) };
                                    if prev == 0 {
                                        let _ = reply
                                            .send(Err("SetThreadExecutionState failed".to_owned()));
                                    } else {
                                        let _ = reply.send(Ok(()));
                                    }
                                }
                                PowerCmd::Shutdown => {
                                    // SAFETY: Reset execution state before thread exit.
                                    unsafe {
                                        SetThreadExecutionState(ES_CONTINUOUS);
                                    }
                                    break;
                                }
                            }
                        }
                    })
                    .map_err(|e| format!("spawn Win32 power thread: {e}"))?;
                self.tx = Some(tx);
                self.thread = Some(handle);
            }
            Ok(self.tx.as_ref().expect("worker spawned"))
        }

        fn apply_flags(&mut self) -> Result<(), String> {
            let mut flags: EXECUTION_STATE = ES_CONTINUOUS;
            if self.display_req {
                flags |= ES_DISPLAY_REQUIRED;
            }
            if self.system_req {
                flags |= ES_SYSTEM_REQUIRED;
            }
            let tx = self.ensure_worker()?;
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            tx.send(PowerCmd::Apply {
                flags,
                reply: reply_tx,
            })
            .map_err(|_| "Win32 power worker stopped".to_owned())?;
            reply_rx
                .recv()
                .map_err(|_| "Win32 power worker disconnected".to_owned())?
        }

        pub(super) fn create_handle(&mut self) -> Result<usize, String> {
            if self.closed {
                return Err("display capture power backend is closed".to_owned());
            }
            self.ensure_worker()?;
            let h = self.next_handle;
            self.next_handle = self.next_handle.wrapping_add(1).max(1);
            self.active_handle = Some(h);
            Ok(h)
        }

        pub(super) fn set_kind(
            &mut self,
            handle: usize,
            kind: u32,
            enabled: bool,
        ) -> Result<(), String> {
            if self.active_handle != Some(handle) {
                return Ok(());
            }
            if kind == DISPLAY_CAPTURE_DISPLAY_REQUIRED {
                self.display_req = enabled;
            } else if kind == DISPLAY_CAPTURE_SYSTEM_REQUIRED {
                self.system_req = enabled;
            }
            self.apply_flags()
        }

        pub(super) fn close_handle(&mut self, handle: usize) -> Result<(), String> {
            if self.active_handle == Some(handle) {
                self.active_handle = None;
                self.display_req = false;
                self.system_req = false;
                if self.tx.is_some() {
                    let _ = self.apply_flags();
                }
            }
            Ok(())
        }

        pub(super) fn snapshot(&self) -> Result<(u64, bool), String> {
            if self.closed {
                return Err("display capture power backend is closed".to_owned());
            }
            // shortcut: WM_POWERBROADCAST suspend/resume listener is not yet
            // wired into `self.tracker`; wire it when real WGC/DXGI display
            // capture sessions subscribe to power-transition leases.
            Ok(self.tracker.snapshot())
        }

        pub(super) fn shutdown(&mut self) -> Result<(), String> {
            if self.closed {
                return Ok(());
            }
            self.closed = true;
            self.active_handle = None;
            self.display_req = false;
            self.system_req = false;
            if let Some(tx) = self.tx.take() {
                let _ = tx.send(PowerCmd::Shutdown);
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            Ok(())
        }
    }

    // --- Priority class helpers ---

    #[allow(unsafe_code)]
    pub(super) fn get_current_priority_class() -> Result<u32, String> {
        // SAFETY: `GetCurrentProcess` returns the pseudo-handle for this process.
        let class = unsafe { GetPriorityClass(GetCurrentProcess()) };
        if class == 0 {
            return Err(format!("GetPriorityClass: {}", io::Error::last_os_error()));
        }
        Ok(class)
    }

    #[allow(unsafe_code)]
    pub(super) fn set_current_priority_class(class: u32) -> Result<(), String> {
        // SAFETY: Sets the scheduling priority class for the current process.
        let ok = unsafe { SetPriorityClass(GetCurrentProcess(), class) };
        if ok == 0 {
            return Err(format!("SetPriorityClass: {}", io::Error::last_os_error()));
        }
        Ok(())
    }

    // --- CPU system times ---

    #[allow(unsafe_code)]
    pub(super) fn get_system_times() -> Option<SystemTimes> {
        let mut idle = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut user = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        // SAFETY: All three pointers reference valid writable stack `FILETIME`s.
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        if ok == 0 {
            return None;
        }
        Some(SystemTimes {
            idle: filetime_value(idle.dwHighDateTime, idle.dwLowDateTime),
            kernel: filetime_value(kernel.dwHighDateTime, kernel.dwLowDateTime),
            user: filetime_value(user.dwHighDateTime, user.dwLowDateTime),
        })
    }

    // --- Main process HWND discovery via EnumWindows ---

    struct WindowSearch {
        pid: u32,
        include_hidden: bool,
        visible: HWND,
        hidden_named: HWND,
        hidden_overlapped: HWND,
    }

    #[allow(unsafe_code)]
    unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> i32 {
        let search_ptr = lparam as *mut WindowSearch;
        if search_ptr.is_null() || hwnd.is_null() || is_overlay_hwnd(hwnd as usize) {
            return 1;
        }
        // SAFETY: `search_ptr` points to the stack-owned `WindowSearch` alive for
        // the synchronous duration of `EnumWindows`.
        let search = unsafe { &mut *search_ptr };
        let mut pid: u32 = 0;
        // SAFETY: `GetWindowThreadProcessId` writes the owner PID into `pid`.
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if pid != search.pid {
            return 1;
        }
        // Skip owned dialogs/popups so we only target the primary top-level window.
        // SAFETY: `GetWindow(hwnd, GW_OWNER)` is a read-only query.
        if !unsafe { GetWindow(hwnd, GW_OWNER) }.is_null() {
            return 1;
        }
        // Skip tool windows (e.g. tray helper, floating palettes, IME helpers).
        // SAFETY: `GetWindowLongW(hwnd, GWL_EXSTYLE)` is a read-only query.
        let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if ex_style & WS_EX_TOOLWINDOW != 0 {
            return 1;
        }
        // Skip our own `NoXa*` helper classes and known OS/runtime IME/OLE classes.
        let mut class_buf = [0u16; 128];
        // SAFETY: `GetClassNameW` writes up to `class_buf.len()` UTF-16 code units.
        let class_len =
            unsafe { GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32) };
        if class_len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..class_len as usize]);
            if is_excluded_window_class(&class_name) {
                return 1;
            }
        }

        // SAFETY: `IsWindowVisible` is a read-only query.
        let is_visible = unsafe { IsWindowVisible(hwnd) } != 0;
        if is_visible {
            search.visible = hwnd;
            return 0;
        }

        if !search.include_hidden {
            return 1;
        }

        // Hidden fallback: only accept windows matching the `"noXa"` title or
        // `WS_OVERLAPPEDWINDOW`, and keep enumerating in case a visible window exists.
        // Use `InternalGetWindowText` (kernel-buffer read without cross-thread
        // `SendMessageW(WM_GETTEXT)`) to avoid AB-BA deadlocks with `TrayController::inner`.
        if search.hidden_named.is_null() {
            let mut title_buf = [0u16; 128];
            // SAFETY: `InternalGetWindowText` writes up to `title_buf.len()` UTF-16 code units
            // directly from kernel state without dispatching messages to the owning thread.
            let title_len = unsafe {
                InternalGetWindowText(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32)
            };
            if title_len > 0 {
                let title = String::from_utf16_lossy(&title_buf[..title_len as usize]);
                if title.to_ascii_lowercase().contains("noxa") {
                    search.hidden_named = hwnd;
                    return 1;
                }
            }
        }
        if search.hidden_overlapped.is_null() {
            // SAFETY: `GetWindowLongW(hwnd, GWL_STYLE)` is a read-only query.
            let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
            if style & WS_OVERLAPPEDWINDOW == WS_OVERLAPPEDWINDOW {
                search.hidden_overlapped = hwnd;
            }
        }
        1
    }

    #[allow(unsafe_code)]
    pub(super) fn find_main_window(include_hidden: bool) -> HWND {
        // SAFETY: `GetCurrentProcessId` returns the current process ID.
        let pid = unsafe { GetCurrentProcessId() };
        let mut search = WindowSearch {
            pid,
            include_hidden,
            visible: ptr::null_mut(),
            hidden_named: ptr::null_mut(),
            hidden_overlapped: ptr::null_mut(),
        };
        // SAFETY: `EnumWindows` invokes `enum_window_proc` synchronously on this
        // thread while `search` lives on the stack.
        unsafe {
            EnumWindows(
                Some(enum_window_proc),
                (&mut search as *mut WindowSearch) as LPARAM,
            );
        }
        if !search.visible.is_null() {
            search.visible
        } else if !search.hidden_named.is_null() {
            search.hidden_named
        } else {
            search.hidden_overlapped
        }
    }

    #[allow(unsafe_code)]
    pub(super) fn flash_main_window() -> Result<(), String> {
        let hwnd = find_main_window(false);
        if hwnd.is_null() {
            return Ok(());
        }
        // SAFETY: `hwnd` is a top-level window belonging to this process.
        unsafe {
            FlashWindow(hwnd, 1);
        }
        Ok(())
    }

    #[allow(unsafe_code)]
    pub(super) fn set_main_window_opacity(alpha: u8) -> Result<(), String> {
        let hwnd = find_main_window(true);
        if hwnd.is_null() {
            return Err("no window yet".to_owned());
        }
        // SAFETY: `GetWindowLongW`/`SetWindowLongW` with `GWL_EXSTYLE` operate on
        // the low 32-bit extended style flags (including `WS_EX_LAYERED`).
        let style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if style & WS_EX_LAYERED == 0 {
            unsafe {
                SetWindowLongW(hwnd, GWL_EXSTYLE, (style | WS_EX_LAYERED) as i32);
            }
        }
        // SAFETY: Applies `LWA_ALPHA` opacity byte to our layered window.
        let ok = unsafe { SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA) };
        if ok == 0 {
            return Err(format!("set opacity: {}", io::Error::last_os_error()));
        }
        Ok(())
    }

    // --- Silent balloon notifications ---

    static NEXT_BALLOON_UID: AtomicU32 = AtomicU32::new(1);

    #[allow(unsafe_code)]
    pub(super) fn delete_balloon_uid(target_hwnd: usize, uid: u32) {
        let target = target_hwnd as HWND;
        // SAFETY: Verify `target` is still a live window owned by this process
        // before passing it to `Shell_NotifyIconW(NIM_DELETE, ...)`.
        let mut owner_pid: u32 = 0;
        let still_ours = !target.is_null() && unsafe { IsWindow(target) } != 0 && {
            unsafe { GetWindowThreadProcessId(target, &mut owner_pid) };
            owner_pid == std::process::id()
        };
        if still_ours {
            let mut del: NOTIFYICONDATAW = unsafe { mem::zeroed() };
            del.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
            del.hWnd = target;
            del.uID = uid;
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &del);
            }
        }
    }

    #[allow(unsafe_code)]
    pub(super) fn show_silent_balloon_tracked(
        data: &SilentBalloonData,
    ) -> Result<(usize, u32), String> {
        let hwnd = find_main_window(true);
        if hwnd.is_null() {
            return Err("no window available for native notification".to_owned());
        }
        // Allocate a unique monotonic uID per transient balloon so back-to-back
        // notifications within 3 seconds never collide on `NIM_ADD` or cancel each
        // other early (distinct from `TRAY_ICON_UID = 0x4E58_5452`).
        let uid = 0x4E59_0000u32 | (NEXT_BALLOON_UID.fetch_add(1, Ordering::Relaxed) & 0xFFFF);
        // SAFETY: All-zero initialization of C ABI `NOTIFYICONDATAW`.
        let mut nid: NOTIFYICONDATAW = unsafe { mem::zeroed() };
        nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = uid;
        nid.uFlags = NIF_INFO | NIF_REALTIME;
        nid.dwInfoFlags = data.info_flags;
        let title_len = data.title_utf16.len().min(nid.szInfoTitle.len() - 1);
        nid.szInfoTitle[..title_len].copy_from_slice(&data.title_utf16[..title_len]);
        let info_len = data.info_utf16.len().min(nid.szInfo.len() - 1);
        nid.szInfo[..info_len].copy_from_slice(&data.info_utf16[..info_len]);

        // SAFETY: `nid` is initialized with a valid live `hwnd` for `Shell_NotifyIconW`.
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
        if ok == 0 {
            return Err("native notification failed".to_owned());
        }
        let cleanup_hwnd = hwnd as usize;
        let cleanup_id = uid;
        let _ = std::thread::Builder::new()
            .name("noxa-win32-balloon-cleanup".to_owned())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                delete_balloon_uid(cleanup_hwnd, cleanup_id);
            });
        Ok((cleanup_hwnd, uid))
    }

    pub(super) fn show_silent_balloon(data: &SilentBalloonData) -> Result<(), String> {
        show_silent_balloon_tracked(data).map(|_| ())
    }

    // --- Taskbar WM_SETICON cache ---

    pub(super) struct TaskbarIconHandles {
        icons: HashMap<TrayIconKey, [usize; 2]>,
    }

    impl TaskbarIconHandles {
        pub(super) fn new() -> Self {
            Self {
                icons: HashMap::new(),
            }
        }
    }

    #[allow(unsafe_code)]
    fn create_icon(png_bytes: &[u8], dim: usize) -> Result<HICON, String> {
        let owned = png_bytes.to_vec();
        // SAFETY: `owned` is a contiguous PNG resource buffer alive across the call.
        let handle = unsafe {
            CreateIconFromResourceEx(
                owned.as_ptr(),
                owned.len() as u32,
                1,
                0x0003_0000,
                dim as i32,
                dim as i32,
                0,
            )
        };
        if handle.is_null() {
            return Err(format!(
                "CreateIconFromResourceEx: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(handle)
    }

    #[allow(unsafe_code)]
    pub(super) fn set_taskbar_window_icon(
        cache: &mut TaskbarIconHandles,
        key: TrayIconKey,
    ) -> Result<(), String> {
        if !key.valid() {
            return Err(format!("invalid taskbar icon key {:?}", key));
        }
        let hwnd = find_main_window(true);
        if hwnd.is_null() {
            return Ok(());
        }
        let handles = if let Some(&pair) = cache.icons.get(&key) {
            pair
        } else {
            let ico = tray_encode_icon(key, true)
                .ok_or_else(|| "failed to encode taskbar icon".to_owned())?;
            // SAFETY: `GetSystemMetrics` is a read-only system query.
            let small_dim =
                taskbar_clamp_metric(unsafe { GetSystemMetrics(SM_CXSMICON) }.max(0) as usize, 16);
            let big_dim =
                taskbar_clamp_metric(unsafe { GetSystemMetrics(SM_CXICON) }.max(0) as usize, 32);
            let small_png = tray_ico_entry(&ico, small_dim)
                .ok_or_else(|| "missing small taskbar icon entry".to_owned())?;
            let big_png = tray_ico_entry(&ico, big_dim)
                .ok_or_else(|| "missing big taskbar icon entry".to_owned())?;
            let small = create_icon(small_png, small_dim)?;
            let big = match create_icon(big_png, big_dim) {
                Ok(h) => h,
                Err(err) => {
                    // SAFETY: Clean up `small` because it was never installed.
                    unsafe {
                        DestroyIcon(small);
                    }
                    return Err(err);
                }
            };
            let pair = [small as usize, big as usize];
            cache.icons.insert(key, pair);
            pair
        };

        // SAFETY: Process-lifetime cached `HICON` handles are posted via
        // `WM_SETICON` (`ICON_SMALL`, `ICON_BIG`) to our main top-level window.
        let ok_small =
            unsafe { PostMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, handles[0] as LPARAM) };
        let ok_big =
            unsafe { PostMessageW(hwnd, WM_SETICON, ICON_BIG as usize, handles[1] as LPARAM) };
        if ok_small == 0 || ok_big == 0 {
            return Err(format!(
                "PostMessageW(WM_SETICON): {}",
                io::Error::last_os_error()
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_bounded_never_splits_surrogates() {
        // U+1F600 encodes to 2 UTF-16 code units.
        let s = "a😀b";
        let encoded = encode_utf16_bounded_nul(s, 2);
        // 'a' (1 unit) fits; '😀' (2 units) would exceed limit 2 so stops cleanly.
        assert_eq!(encoded, vec![b'a' as u16, 0]);

        let encoded3 = encode_utf16_bounded_nul(s, 3);
        assert_eq!(encoded3.len(), 4); // 'a' + 2 surrogate units + NUL
        assert_eq!(*encoded3.last().unwrap(), 0);
    }

    #[test]
    fn excluded_window_classes_filter_helpers_and_ime_ole() {
        assert!(is_excluded_window_class("NoXaGamingOverlay"));
        assert!(is_excluded_window_class("NoXaTrayMessageWindow"));
        assert!(is_excluded_window_class("NoXaHotkeyMessageWindow"));
        assert!(is_excluded_window_class("Default IME"));
        assert!(is_excluded_window_class("MSCTFIME UI"));
        assert!(is_excluded_window_class("OleMainThreadWndClass"));
        assert!(is_excluded_window_class("CicMarshalWndClass"));
        assert!(is_excluded_window_class("MS_WebcheckMonitor"));
        assert!(!is_excluded_window_class("Window Class"));
    }

    #[test]
    fn extract_toast_xml_texts_parses_and_unescapes() {
        let xml = r#"<toast><visual><binding template="ToastGeneric"><text hint-maxLines="1">Alice &amp; Bob</text><text>Hello &lt;world&gt; &#34;hi&#34;</text></binding></visual></toast>"#;
        let (title, body) = extract_toast_xml_texts(xml);
        assert_eq!(title, "Alice & Bob");
        assert_eq!(body, "Hello <world> \"hi\"");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn win32_cpu_priority_and_power_live_smoke() {
        let cpu = Win32CpuTimeBackend;
        let times = cpu.system_times().expect("GetSystemTimes should succeed");
        assert!(times.kernel > 0);

        let boost = Win32PriorityBoostBackend::new();
        boost.apply(true).expect("boost priority on");
        boost.apply(false).expect("restore priority off");

        let power = Win32DisplayCapturePowerBackend::new();
        let h = power.create().expect("create power handle");
        power
            .set(h, noxa_client::desktop::DISPLAY_CAPTURE_SYSTEM_REQUIRED)
            .expect("set system required");
        power
            .set(h, noxa_client::desktop::DISPLAY_CAPTURE_DISPLAY_REQUIRED)
            .expect("set display required");
        power
            .clear(h, noxa_client::desktop::DISPLAY_CAPTURE_DISPLAY_REQUIRED)
            .expect("clear display required");
        power
            .clear(h, noxa_client::desktop::DISPLAY_CAPTURE_SYSTEM_REQUIRED)
            .expect("clear system required");
        power.close(h).expect("close handle");
        power.shutdown().expect("shutdown power backend");
    }
}
