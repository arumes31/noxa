//! Native Windows global hotkey & passive Push-to-Talk backend
//! (`RegisterHotKey` / `UnregisterHotKey` + passive `GetAsyncKeyState` polling,
//! matching `client/hotkeys.go` and `client/ptt_windows.go`).

use std::sync::Arc;
#[cfg(target_os = "windows")]
use std::sync::Mutex;

use noxa_client::desktop::{
    HotkeyBackend, HotkeyPressCallback, HotkeyRegistrationHandle, HotkeySpec,
};

/// Native Windows [`HotkeyBackend`]:
/// - `"ptt"` (hold chord) uses passive `GetAsyncKeyState` polling at
///   [`noxa_client::desktop::PASSIVE_HOTKEY_POLL_INTERVAL`] (10ms) so the key
///   is never swallowed from foreground games/applications.
/// - Standard toggle actions (`mute_toggle`, `deafen_toggle`, `whisper_reply`,
///   `compact_toggle`, `zen_toggle`) register with `RegisterHotKey` /
///   `UnregisterHotKey` on a dedicated Win32 message thread.
pub struct Win32HotkeyBackend {
    #[cfg(target_os = "windows")]
    service: Mutex<Option<win32_impl::HotkeyThreadService>>,
}

impl Default for Win32HotkeyBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Win32HotkeyBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "windows")]
            service: Mutex::new(None),
        }
    }
}

impl Drop for Win32HotkeyBackend {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            if let Some(svc) = self
                .service
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                svc.shutdown();
            }
        }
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
            if action == "ptt" {
                return win32_impl::spawn_passive_monitor(spec.clone(), on_press);
            }
            let mut guard = self.service.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(win32_impl::HotkeyThreadService::start()?);
            }
            guard
                .as_ref()
                .expect("hotkey thread initialized")
                .register(spec, on_press)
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
}

/// Reusable Win32 hotkey ID allocator strictly bounded to `0x0001..=0xBFFF`
/// (per Win32 `RegisterHotKey` application ID range).
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
struct HotkeyIdPool {
    next: i32,
    free: Vec<i32>,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
impl HotkeyIdPool {
    const MIN_ID: i32 = 0x0001;
    const MAX_ID: i32 = 0xBFFF;

    fn new() -> Self {
        Self {
            next: Self::MIN_ID,
            free: Vec::new(),
        }
    }

    fn alloc(&mut self) -> Option<i32> {
        if let Some(id) = self.free.pop() {
            return Some(id);
        }
        if self.next <= Self::MAX_ID {
            let id = self.next;
            self.next += 1;
            Some(id)
        } else {
            None
        }
    }

    fn release(&mut self, id: i32) {
        if (Self::MIN_ID..=Self::MAX_ID).contains(&id) && !self.free.contains(&id) {
            self.free.push(id);
        }
    }
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::collections::{HashMap, VecDeque};
    use std::mem;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, Once, mpsc};
    use std::thread::JoinHandle;

    use noxa_client::desktop::{
        HotkeyPressCallback, HotkeyRegistrationHandle, HotkeySpec, Modifier,
        PASSIVE_HOTKEY_POLL_INTERVAL, PassiveChordState, windows_virtual_key,
    };
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, GetKeyboardLayout, HKL, MAPVK_VSC_TO_VK_EX, MOD_ALT, MOD_CONTROL,
        MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, MapVirtualKeyExW, RegisterHotKey, UnregisterHotKey,
        VkKeyScanExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
        GetForegroundWindow, GetMessageW, GetWindowLongPtrW, GetWindowThreadProcessId,
        HWND_MESSAGE, IsWindow, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
        SetWindowLongPtrW, TranslateMessage, WM_APP, WM_CLOSE, WM_DESTROY, WM_HOTKEY, WM_NCCREATE,
        WNDCLASSEXW,
    };

    use super::HotkeyIdPool;
    use crate::system::to_wide_nul;

    const HOTKEY_CLASS_NAME: &str = "NoXaHotkeyMessageWindow";
    const WM_HOTKEY_COMMAND: u32 = WM_APP + 10;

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
    fn map_scan_code(sc: u16) -> u16 {
        let hkl = foreground_keyboard_layout();
        // SAFETY: `MapVirtualKeyExW` is a pure Win32 mapping lookup.
        unsafe { MapVirtualKeyExW(u32::from(sc), MAPVK_VSC_TO_VK_EX, hkl) as u16 }
    }

    #[allow(unsafe_code)]
    fn key_pressed(vk: u16) -> bool {
        // SAFETY: `GetAsyncKeyState` is observational and does not consume input.
        let state = unsafe { GetAsyncKeyState(i32::from(vk)) };
        (state as u16) & 0x8000 != 0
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

    // --- Passive GetAsyncKeyState polling handle (PTT / hold chords) ---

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
        spec: HotkeySpec,
        on_press: HotkeyPressCallback,
    ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("noxa-win32-ptt".to_owned())
            .spawn(move || {
                let mut chord = PassiveChordState::new(spec);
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
            .map_err(|e| format!("spawn Win32 passive PTT thread: {e}"))?;
        Ok(Arc::new(PassiveHandle {
            stop,
            thread: Mutex::new(Some(thread)),
        }))
    }

    // --- RegisterHotKey / UnregisterHotKey dedicated message thread ---

    enum HotkeyServiceCmd {
        Register {
            id: i32,
            mods: u32,
            vk: u32,
            on_press: HotkeyPressCallback,
            reply: mpsc::SyncSender<Result<(), String>>,
        },
        Unregister {
            id: i32,
        },
    }

    struct HotkeyShared {
        queue: VecDeque<HotkeyServiceCmd>,
        id_pool: HotkeyIdPool,
    }

    struct RegisteredHandle {
        id: i32,
        hwnd: usize,
        alive: Arc<AtomicBool>,
        shared: Arc<Mutex<HotkeyShared>>,
        stopped: AtomicBool,
    }

    impl HotkeyRegistrationHandle for RegisteredHandle {
        #[allow(unsafe_code)]
        fn stop(&self) {
            if self.stopped.swap(true, Ordering::AcqRel) {
                return;
            }
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if !self.alive.load(Ordering::Acquire) {
                return;
            }
            shared
                .queue
                .push_back(HotkeyServiceCmd::Unregister { id: self.id });
            // SAFETY: `self.alive` is true while holding `self.shared`; the worker
            // clears `self.alive` under this same lock before `DestroyWindow`.
            unsafe {
                PostMessageW(self.hwnd as HWND, WM_HOTKEY_COMMAND, 0, 0);
            }
        }
    }

    impl Drop for RegisteredHandle {
        fn drop(&mut self) {
            self.stop();
        }
    }

    struct HotkeyThreadState {
        hwnd: HWND,
        alive: Arc<AtomicBool>,
        shared: Arc<Mutex<HotkeyShared>>,
        callbacks: HashMap<i32, HotkeyPressCallback>,
    }

    impl HotkeyThreadState {
        #[allow(unsafe_code)]
        fn drain_commands(&mut self) {
            let cmds: Vec<HotkeyServiceCmd> = {
                let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                shared.queue.drain(..).collect()
            };
            for cmd in cmds {
                match cmd {
                    HotkeyServiceCmd::Register {
                        id,
                        mods,
                        vk,
                        on_press,
                        reply,
                    } => {
                        // SAFETY: `self.hwnd` is owned by this thread; `RegisterHotKey`
                        // binds `(id, mods, vk)` to this thread's message queue.
                        let ok = unsafe { RegisterHotKey(self.hwnd, id, mods, vk) };
                        if ok != 0 {
                            self.callbacks.insert(id, on_press);
                            let _ = reply.send(Ok(()));
                        } else {
                            let err = std::io::Error::last_os_error();
                            self.shared
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .id_pool
                                .release(id);
                            let _ = reply.send(Err(format!("RegisterHotKey failed: {err}")));
                        }
                    }
                    HotkeyServiceCmd::Unregister { id } => {
                        self.callbacks.remove(&id);
                        // SAFETY: Unregisters hotkey `id` previously registered on `self.hwnd`.
                        unsafe {
                            UnregisterHotKey(self.hwnd, id);
                        }
                        self.shared
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .id_pool
                            .release(id);
                    }
                }
            }
        }

        #[allow(unsafe_code)]
        fn mark_dead_and_unregister_all(&mut self) {
            let drained: Vec<HotkeyServiceCmd> = {
                let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                self.alive.store(false, Ordering::Release);
                shared.queue.drain(..).collect()
            };
            // Drop any pending `Register` reply senders outside the lock so blocked
            // callers wake immediately with an error instead of deadlocking.
            drop(drained);
            for id in self.callbacks.keys().copied().collect::<Vec<_>>() {
                // SAFETY: Unregisters every live hotkey owned by `self.hwnd`.
                unsafe {
                    UnregisterHotKey(self.hwnd, id);
                }
            }
            self.callbacks.clear();
        }
    }

    #[allow(unsafe_code)]
    unsafe extern "system" fn hotkey_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let handled = std::panic::catch_unwind(|| {
            // SAFETY: Reads the `HotkeyThreadState` pointer set on this thread.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut HotkeyThreadState;
            match msg {
                WM_NCCREATE => 1,
                WM_HOTKEY_COMMAND => {
                    if !ptr.is_null() {
                        // SAFETY: Exclusively owned by this message-loop thread until `WM_DESTROY`.
                        unsafe { (*ptr).drain_commands() };
                    }
                    0
                }
                WM_HOTKEY => {
                    if !ptr.is_null() {
                        // SAFETY: Clone callback before invoking so no reference to `*ptr`
                        // is held across user callback execution.
                        let cb = unsafe { (*ptr).callbacks.get(&(wparam as i32)).cloned() };
                        if let Some(cb) = cb {
                            cb(true);
                        }
                    }
                    0
                }
                WM_CLOSE => {
                    if !ptr.is_null() {
                        // SAFETY: Mark dead under queue lock, drain pending replies, and
                        // unregister all hotkeys before `DestroyWindow`.
                        unsafe { (*ptr).mark_dead_and_unregister_all() };
                    }
                    // SAFETY: Triggers `WM_DESTROY` and loop shutdown.
                    unsafe {
                        DestroyWindow(hwnd);
                    }
                    0
                }
                WM_DESTROY => {
                    if !ptr.is_null() {
                        // SAFETY: Reclaims boxed `HotkeyThreadState` once and clears `GWLP_USERDATA`.
                        unsafe {
                            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                            let mut st = Box::from_raw(ptr);
                            st.mark_dead_and_unregister_all();
                        }
                    }
                    // SAFETY: Exits `GetMessageW` loop on this thread.
                    unsafe {
                        PostQuitMessage(0);
                    }
                    0
                }
                // SAFETY: Default Win32 message processing.
                _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
            }
        });
        handled.unwrap_or(0)
    }

    #[allow(unsafe_code)]
    fn register_hotkey_class() -> Result<(), String> {
        static REGISTER_ONCE: Once = Once::new();
        static REGISTER_ERR: Mutex<Option<String>> = Mutex::new(None);
        REGISTER_ONCE.call_once(|| {
            let class_name = to_wide_nul(HOTKEY_CLASS_NAME);
            // SAFETY: `GetModuleHandleW(null)` returns current module handle.
            let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
            let wc = WNDCLASSEXW {
                cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(hotkey_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: ptr::null_mut(),
                hCursor: ptr::null_mut(),
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: ptr::null_mut(),
            };
            // SAFETY: `wc` and `class_name` stay alive for `RegisterClassExW`.
            let atom = unsafe { RegisterClassExW(&wc) };
            if atom == 0 {
                let err = std::io::Error::last_os_error();
                *REGISTER_ERR.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(format!("RegisterClassExW({HOTKEY_CLASS_NAME}): {err}"));
            }
        });
        if let Some(err) = REGISTER_ERR
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Err(err);
        }
        Ok(())
    }

    pub(super) struct HotkeyThreadService {
        hwnd: usize,
        alive: Arc<AtomicBool>,
        shared: Arc<Mutex<HotkeyShared>>,
        thread: Option<JoinHandle<()>>,
    }

    impl HotkeyThreadService {
        #[allow(unsafe_code)]
        pub(super) fn start() -> Result<Self, String> {
            register_hotkey_class()?;
            let alive = Arc::new(AtomicBool::new(true));
            let alive_worker = Arc::clone(&alive);
            let shared = Arc::new(Mutex::new(HotkeyShared {
                queue: VecDeque::new(),
                id_pool: HotkeyIdPool::new(),
            }));
            let shared_worker = Arc::clone(&shared);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<usize, String>>(1);
            let thread = std::thread::Builder::new()
                .name("noxa-win32-hotkeys".to_owned())
                .spawn(move || {
                    let class_name = to_wide_nul(HOTKEY_CLASS_NAME);
                    let title = to_wide_nul("noXa Hotkeys");
                    // SAFETY: Creates a dedicated message-only HWND on this thread.
                    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
                    let hwnd = unsafe {
                        CreateWindowExW(
                            0,
                            class_name.as_ptr(),
                            title.as_ptr(),
                            0,
                            0,
                            0,
                            0,
                            0,
                            HWND_MESSAGE,
                            ptr::null_mut(),
                            hinstance,
                            ptr::null(),
                        )
                    };
                    if hwnd.is_null() {
                        let err = std::io::Error::last_os_error();
                        let _ = ready_tx.send(Err(format!("CreateWindowExW(hotkeys): {err}")));
                        return;
                    }
                    let state = Box::into_raw(Box::new(HotkeyThreadState {
                        hwnd,
                        alive: Arc::clone(&alive_worker),
                        shared: Arc::clone(&shared_worker),
                        callbacks: HashMap::new(),
                    }));
                    // SAFETY: Stores `state` pointer; freed in `WM_DESTROY`.
                    unsafe {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
                    }
                    let _ = ready_tx.send(Ok(hwnd as usize));

                    // SAFETY: Standard Win32 message loop.
                    let mut msg: MSG = unsafe { mem::zeroed() };
                    loop {
                        let ret = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
                        if ret <= 0 {
                            break;
                        }
                        unsafe {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }

                    // Ensure `alive` is cleared, pending `reply` senders are dropped,
                    // and `hwnd`/state are freed even when `GetMessageW` returns `-1`.
                    let drained: Vec<HotkeyServiceCmd> = {
                        let mut sh = shared_worker.lock().unwrap_or_else(|e| e.into_inner());
                        alive_worker.store(false, Ordering::Release);
                        sh.queue.drain(..).collect()
                    };
                    drop(drained);
                    // SAFETY: On this owning thread, destroy `hwnd` if still alive and
                    // reclaim any remaining boxed `HotkeyThreadState` without leaking.
                    unsafe {
                        if IsWindow(hwnd) != 0 {
                            DestroyWindow(hwnd);
                        }
                        if IsWindow(hwnd) != 0 {
                            let remaining =
                                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut HotkeyThreadState;
                            if !remaining.is_null() {
                                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                                let mut st = Box::from_raw(remaining);
                                st.mark_dead_and_unregister_all();
                            }
                        }
                    }
                })
                .map_err(|e| format!("spawn Win32 hotkey thread: {e}"))?;

            match ready_rx.recv() {
                Ok(Ok(hwnd)) => Ok(Self {
                    hwnd,
                    alive,
                    shared,
                    thread: Some(thread),
                }),
                Ok(Err(err)) => {
                    let _ = thread.join();
                    Err(err)
                }
                Err(_) => {
                    let _ = thread.join();
                    Err("Win32 hotkey thread exited before initialization".to_owned())
                }
            }
        }

        #[allow(unsafe_code)]
        pub(super) fn register(
            &self,
            spec: &HotkeySpec,
            on_press: HotkeyPressCallback,
        ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
            let vk = windows_virtual_key(spec.key, map_scan_code)
                .ok_or_else(|| "unsupported virtual key for Win32 hotkey".to_owned())?;
            let mut mods = MOD_NOREPEAT;
            for &m in &spec.modifiers {
                match m {
                    Modifier::Alt => mods |= MOD_ALT,
                    Modifier::Ctrl => mods |= MOD_CONTROL,
                    Modifier::Shift => mods |= MOD_SHIFT,
                    Modifier::Win => mods |= MOD_WIN,
                }
            }
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            let id = {
                let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                if !self.alive.load(Ordering::Acquire) {
                    return Err("Win32 hotkey thread is not running".to_owned());
                }
                let Some(id) = shared.id_pool.alloc() else {
                    return Err("Win32 hotkey ID pool exhausted (0x0001..=0xBFFF)".to_owned());
                };
                shared.queue.push_back(HotkeyServiceCmd::Register {
                    id,
                    mods,
                    vk: u32::from(vk),
                    on_press,
                    reply: reply_tx,
                });
                // SAFETY: `self.alive` is true and `self.shared` is locked across
                // `PostMessageW`, preventing `DestroyWindow` from running concurrently.
                let posted = unsafe { PostMessageW(self.hwnd as HWND, WM_HOTKEY_COMMAND, 0, 0) };
                if posted == 0 {
                    let err = std::io::Error::last_os_error();
                    shared.queue.pop_back();
                    shared.id_pool.release(id);
                    return Err(format!("PostMessageW(WM_HOTKEY_COMMAND): {err}"));
                }
                id
            };
            match reply_rx.recv() {
                Ok(Ok(())) => Ok(Arc::new(RegisteredHandle {
                    id,
                    hwnd: self.hwnd,
                    alive: Arc::clone(&self.alive),
                    shared: Arc::clone(&self.shared),
                    stopped: AtomicBool::new(false),
                })),
                Ok(Err(err)) => Err(err),
                Err(_) => Err("Win32 hotkey thread stopped unexpectedly".to_owned()),
            }
        }

        #[allow(unsafe_code)]
        pub(super) fn shutdown(mut self) {
            {
                let _shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                if self.alive.load(Ordering::Acquire) {
                    // SAFETY: `self.alive` is true under `self.shared`; posting
                    // `WM_CLOSE` closes the hotkey HWND and exits its message loop.
                    unsafe {
                        PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
                    }
                }
            }
            if let Some(thread) = self.thread.take()
                && thread.thread().id() != std::thread::current().id()
            {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::HotkeyIdPool;

    #[test]
    fn hotkey_id_pool_recycles_within_win32_bounds() {
        let mut pool = HotkeyIdPool::new();
        let first = pool.alloc().expect("first id");
        let second = pool.alloc().expect("second id");
        assert_eq!(first, HotkeyIdPool::MIN_ID);
        assert_eq!(second, HotkeyIdPool::MIN_ID + 1);
        pool.release(first);
        assert_eq!(pool.alloc(), Some(first));

        // Exhaust the pool to MAX_ID, verify None, then release and recycle.
        let mut last = second;
        while let Some(id) = pool.alloc() {
            assert!((HotkeyIdPool::MIN_ID..=HotkeyIdPool::MAX_ID).contains(&id));
            last = id;
        }
        assert_eq!(last, HotkeyIdPool::MAX_ID);
        assert_eq!(pool.alloc(), None);

        pool.release(0x0042);
        assert_eq!(pool.alloc(), Some(0x0042));
        assert_eq!(pool.alloc(), None);
    }
}

#[cfg(all(test, target_os = "windows"))]
mod windows_tests {
    use super::*;
    use noxa_client::desktop::{Key, Modifier};

    #[test]
    fn win32_passive_ptt_starts_and_stops_cleanly() {
        let backend = Win32HotkeyBackend::new();
        assert!(backend.passive_available());
        let spec = HotkeySpec {
            modifiers: vec![Modifier::Ctrl, Modifier::Alt],
            key: Key::F(24),
        };
        let handle = backend
            .register("ptt", &spec, Arc::new(|_| {}))
            .expect("register passive PTT");
        handle.stop();
    }
}
