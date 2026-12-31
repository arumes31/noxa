//! Listen-only global hotkeys: polls `GetAsyncKeyState`, so games and other
//! programs still receive the keys (matching `client/ptt_windows.go`).

use std::sync::Arc;

use noxa_client::desktop::{
    HotkeyBackend, HotkeyPressCallback, HotkeyRegistrationHandle, HotkeySpec,
};

/// Native Windows [`HotkeyBackend`], polling every
/// [`noxa_client::desktop::PASSIVE_HOTKEY_POLL_INTERVAL`]. It never uses
/// `RegisterHotKey`, which would take the key away from all other programs.
#[derive(Debug, Default)]
pub struct Win32HotkeyBackend;

impl Win32HotkeyBackend {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl HotkeyBackend for Win32HotkeyBackend {
    fn passive_available(&self) -> bool {
        cfg!(target_os = "windows")
    }

    fn register(
        &self,
        action: &str,
        spec: &HotkeySpec,
        on_press: HotkeyPressCallback,
    ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::spawn_passive_monitor(action, spec.clone(), on_press)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (spec, on_press);
            Err(format!(
                "{action}: Win32 hotkeys are unavailable on this platform"
            ))
        }
    }

    fn scan_character(&self, ch: char) -> Option<u16> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::vk_key_scan(ch)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = ch;
            None
        }
    }

    #[cfg(target_os = "windows")]
    fn map_scan_code(&self, scan_code: u16) -> u16 {
        win32_impl::map_scan_code(scan_code)
    }

    #[cfg(target_os = "windows")]
    fn key_down(&self, vk: u16) -> bool {
        win32_impl::key_pressed(vk)
    }

    #[cfg(target_os = "windows")]
    fn window_in_front(&self) -> bool {
        win32_impl::window_in_front()
    }
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use noxa_client::desktop::{
        HotkeyPressCallback, HotkeyRegistrationHandle, HotkeySpec, PASSIVE_HOTKEY_POLL_INTERVAL,
        PassiveChordState,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, GetKeyboardLayout, HKL, MAPVK_VSC_TO_VK_EX, MapVirtualKeyExW,
        VkKeyScanExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    #[allow(unsafe_code)]
    fn foreground_keyboard_layout() -> HKL {
        // SAFETY: `GetForegroundWindow`, `GetWindowThreadProcessId`, and
        // `GetKeyboardLayout` are thread-safe read-only Win32 queries.
        unsafe {
            let fg = GetForegroundWindow();
            let tid = if fg.is_null() {
                0
            } else {
                GetWindowThreadProcessId(fg, ptr::null_mut())
            };
            GetKeyboardLayout(tid)
        }
    }

    #[allow(unsafe_code)]
    pub(super) fn map_scan_code(sc: u16) -> u16 {
        let hkl = foreground_keyboard_layout();
        // SAFETY: `MapVirtualKeyExW` is a pure Win32 mapping lookup.
        unsafe { MapVirtualKeyExW(u32::from(sc), MAPVK_VSC_TO_VK_EX, hkl) as u16 }
    }

    #[allow(unsafe_code)]
    pub(super) fn key_pressed(vk: u16) -> bool {
        // SAFETY: `GetAsyncKeyState` is observational and does not consume input.
        let state = unsafe { GetAsyncKeyState(i32::from(vk)) };
        (state as u16) & 0x8000 != 0
    }

    #[allow(unsafe_code)]
    pub(super) fn window_in_front() -> bool {
        let mut process = 0;
        // SAFETY: read-only queries; a null or closed window leaves `process` at 0.
        unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
        process == std::process::id()
    }

    #[allow(unsafe_code)]
    pub(super) fn vk_key_scan(ch: char) -> Option<u16> {
        let mut buf = [0u16; 2];
        let units = ch.encode_utf16(&mut buf);
        if units.len() != 1 {
            return None;
        }
        let hkl = foreground_keyboard_layout();
        // SAFETY: `VkKeyScanExW` performs a read-only layout lookup.
        let raw = unsafe { VkKeyScanExW(units[0], hkl) };
        if raw == -1 { None } else { Some(raw as u16) }
    }

    struct PassiveHandle {
        stop: Arc<AtomicBool>,
        thread: Mutex<Option<JoinHandle<()>>>,
    }

    impl HotkeyRegistrationHandle for PassiveHandle {
        fn stop(&self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take()
                && handle.thread().id() != std::thread::current().id()
            {
                let _ = handle.join();
            }
        }
    }

    impl Drop for PassiveHandle {
        fn drop(&mut self) {
            self.stop();
        }
    }

    pub(super) fn spawn_passive_monitor(
        action: &str,
        spec: HotkeySpec,
        on_press: HotkeyPressCallback,
    ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);
        let mut chord = PassiveChordState::start(action, spec, map_scan_code, key_pressed);
        let thread = std::thread::Builder::new()
            .name(format!("noxa-hotkey-{action}"))
            .spawn(move || {
                while !stop_worker.load(Ordering::Acquire) {
                    if let Some(down) = chord.poll(map_scan_code, key_pressed) {
                        on_press(down);
                    }
                    std::thread::sleep(PASSIVE_HOTKEY_POLL_INTERVAL);
                }
                if chord.cancel() {
                    on_press(false);
                }
            })
            .map_err(|e| format!("spawn hotkey thread: {e}"))?;
        Ok(Arc::new(PassiveHandle {
            stop,
            thread: Mutex::new(Some(thread)),
        }))
    }
}

#[cfg(all(test, target_os = "windows"))]
mod windows_tests {
    use super::*;
    use noxa_client::desktop::{Key, Modifier};

    #[test]
    #[allow(unsafe_code)]
    fn no_action_takes_its_key_away_from_other_programs() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            MOD_ALT, MOD_CONTROL, MOD_SHIFT, RegisterHotKey, UnregisterHotKey, VK_F24,
        };
        let backend = Win32HotkeyBackend::new();
        assert!(backend.passive_available());
        let spec = HotkeySpec {
            modifiers: vec![Modifier::Ctrl, Modifier::Alt, Modifier::Shift],
            key: Key::F(24),
        };
        for action in noxa_client::desktop::HOTKEY_ACTIONS {
            let handle = backend.register(action, &spec, Arc::new(|_| {})).unwrap();
            // SAFETY: Registers for this thread only and is undone below.
            let free = unsafe {
                RegisterHotKey(
                    std::ptr::null_mut(),
                    1,
                    MOD_CONTROL | MOD_ALT | MOD_SHIFT,
                    u32::from(VK_F24),
                )
            } != 0;
            // SAFETY: Same thread and id as above.
            unsafe { UnregisterHotKey(std::ptr::null_mut(), 1) };
            handle.stop();
            assert!(free, "{action} blocks the key in all of Windows");
        }
    }
}
