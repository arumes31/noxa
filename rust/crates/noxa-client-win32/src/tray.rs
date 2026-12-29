//! Native Windows system tray backend (`Shell_NotifyIconW`, dedicated
//! message-only HWND thread, `CreateIconFromResourceEx`, popup context menu).

use std::sync::Arc;
#[cfg(target_os = "windows")]
use std::sync::Mutex;

use noxa_client::desktop::{TrayBackend, TrayIconKey, TrayMenuState};

/// Callback emitted when a native tray menu item triggers an app event.
pub type TrayEventCallback = Arc<dyn Fn(&str, Option<&str>) + Send + Sync>;

/// Callbacks wired from the native tray icon into the host window and UI bridge.
#[derive(Clone)]
pub struct Win32TrayCallbacks {
    pub show_window: Arc<dyn Fn() + Send + Sync>,
    pub hide_window: Arc<dyn Fn() + Send + Sync>,
    pub emit_event: TrayEventCallback,
}

/// Native Windows [`TrayBackend`] backed by a dedicated message-only Win32
/// window (`HWND_MESSAGE`), `Shell_NotifyIconW`, `CreateIconFromResourceEx`,
/// and right-click popup context menu (`CreatePopupMenu` / `TrackPopupMenuEx`).
pub struct Win32TrayBackend {
    callbacks: Win32TrayCallbacks,
    #[cfg(target_os = "windows")]
    inner: Mutex<Option<win32_impl::TrayThreadHandle>>,
}

impl Win32TrayBackend {
    /// Spawns the dedicated Win32 tray window thread and adds the initial
    /// notification area icon.
    pub fn new(callbacks: Win32TrayCallbacks) -> Result<Arc<Self>, String> {
        #[cfg(target_os = "windows")]
        {
            let handle = win32_impl::spawn_tray_thread(callbacks.clone())?;
            Ok(Arc::new(Self {
                callbacks,
                inner: Mutex::new(Some(handle)),
            }))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = callbacks;
            Err("Win32TrayBackend is only supported on Windows".to_owned())
        }
    }

    /// Cleanly removes the tray icon (`NIM_DELETE`), destroys cached `HICON`s,
    /// closes the message-only HWND (`WM_CLOSE`), and joins the worker thread.
    pub fn close(&self) {
        #[cfg(target_os = "windows")]
        {
            let handle = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(handle) = handle {
                handle.close();
            }
        }
    }
}

impl Drop for Win32TrayBackend {
    fn drop(&mut self) {
        self.close();
    }
}

impl TrayBackend for Win32TrayBackend {
    fn set_icon(&self, _key: TrayIconKey, icon_bytes: &[u8]) {
        #[cfg(target_os = "windows")]
        {
            if let Some(handle) = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                handle.send_command(win32_impl::TrayCommand::SetIcon(icon_bytes.to_vec()));
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = icon_bytes;
        }
    }

    fn set_title(&self, title: &str) {
        #[cfg(target_os = "windows")]
        {
            if let Some(handle) = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                handle.send_command(win32_impl::TrayCommand::SetTitle(title.to_owned()));
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = title;
        }
    }

    fn set_tooltip(&self, tooltip: &str) {
        #[cfg(target_os = "windows")]
        {
            if let Some(handle) = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                handle.send_command(win32_impl::TrayCommand::SetTooltip(tooltip.to_owned()));
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = tooltip;
        }
    }

    fn update_menu(&self, menu: &TrayMenuState) {
        #[cfg(target_os = "windows")]
        {
            if let Some(handle) = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                handle.send_command(win32_impl::TrayCommand::UpdateMenu(menu.clone()));
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = menu;
        }
    }

    fn show_window(&self) {
        (self.callbacks.show_window)();
    }

    fn hide_window(&self) {
        (self.callbacks.hide_window)();
    }

    fn emit_event(&self, event: &str, payload: Option<&str>) {
        (self.callbacks.emit_event)(event, payload);
    }
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::collections::VecDeque;
    use std::mem;
    use std::ptr;
    use std::sync::{Arc, Mutex, Once, mpsc};
    use std::thread::JoinHandle;

    use noxa_client::desktop::{
        EMBEDDED_TRAY_ICON_ICO, TrayMenuState, taskbar_clamp_metric, tray_ico_entry,
    };
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos,
        GetMessageW, GetSystemMetrics, GetWindowLongPtrW, HICON, HWND_MESSAGE, MF_GRAYED,
        MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SM_CXSMICON,
        SetForegroundWindow, SetWindowLongPtrW, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
        TrackPopupMenuEx, TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY,
        WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NCCREATE, WM_NULL, WM_RBUTTONUP, WNDCLASSEXW,
    };

    use super::Win32TrayCallbacks;
    use crate::system::{encode_utf16_bounded_nul, to_wide_nul};

    const TRAY_CLASS_NAME: &str = "NoXaTrayMessageWindow";
    const TRAY_ICON_UID: u32 = 0x4E58_5452; // "NXTR"
    const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
    const WM_TRAY_COMMAND: u32 = WM_APP + 2;

    const CMD_SHOW_HIDE: usize = 1001;
    const CMD_MUTE: usize = 1002;
    const CMD_DEAFEN: usize = 1003;
    const CMD_RECONNECT: usize = 1004;
    const CMD_DISCONNECT: usize = 1005;
    const CMD_QUIT: usize = 1006;

    pub(super) enum TrayCommand {
        SetIcon(Vec<u8>),
        SetTitle(String),
        SetTooltip(String),
        UpdateMenu(TrayMenuState),
    }

    pub(super) struct TrayThreadHandle {
        hwnd: usize,
        queue: Arc<Mutex<VecDeque<TrayCommand>>>,
        thread: Option<JoinHandle<()>>,
    }

    impl TrayThreadHandle {
        #[allow(unsafe_code)]
        pub(super) fn send_command(&self, cmd: TrayCommand) {
            self.queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(cmd);
            // SAFETY: `self.hwnd` is the live message-only window created on the
            // tray thread; `PostMessageW` is thread-safe and ignores stale handles.
            unsafe {
                PostMessageW(self.hwnd as HWND, WM_TRAY_COMMAND, 0, 0);
            }
        }

        #[allow(unsafe_code)]
        pub(super) fn close(mut self) {
            // SAFETY: Posting `WM_CLOSE` wakes `GetMessageW` on the tray thread,
            // which removes the tray icon, destroys the window, and exits cleanly.
            unsafe {
                PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    struct TrayWindowState {
        hwnd: HWND,
        callbacks: Win32TrayCallbacks,
        queue: Arc<Mutex<VecDeque<TrayCommand>>>,
        menu: TrayMenuState,
        tooltip: String,
        hicon: HICON,
        icon_added: bool,
    }

    impl TrayWindowState {
        fn new(
            hwnd: HWND,
            callbacks: Win32TrayCallbacks,
            queue: Arc<Mutex<VecDeque<TrayCommand>>>,
        ) -> Self {
            Self {
                hwnd,
                callbacks,
                queue,
                menu: TrayMenuState {
                    show_hide_title: "Hide noXa".to_owned(),
                    mute_title: "Mute microphone".to_owned(),
                    deafen_title: "Mute audio".to_owned(),
                    reconnect_enabled: true,
                    disconnect_enabled: false,
                },
                tooltip: "noXa".to_owned(),
                hicon: ptr::null_mut(),
                icon_added: false,
            }
        }

        #[allow(unsafe_code)]
        fn init_icon(&mut self) {
            self.hicon = create_hicon_from_bytes(EMBEDDED_TRAY_ICON_ICO);
            let mut nid = self.build_nid(NIF_MESSAGE | NIF_TIP | NIF_ICON);
            nid.uCallbackMessage = WM_TRAY_CALLBACK;
            nid.hIcon = self.hicon;
            // SAFETY: `nid` is fully initialized with `cbSize = size_of::<NOTIFYICONDATAW>()`.
            let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
            self.icon_added = ok != 0;
        }

        #[allow(unsafe_code)]
        fn apply_icon(&mut self, bytes: &[u8]) {
            let new_icon = create_hicon_from_bytes(bytes);
            if new_icon.is_null() {
                return;
            }
            let old_icon = self.hicon;
            self.hicon = new_icon;
            let nid = self.build_nid(NIF_ICON);
            let msg = if self.icon_added { NIM_MODIFY } else { NIM_ADD };
            // SAFETY: `nid` is valid and `self.hicon` is a live HICON.
            let ok = unsafe { Shell_NotifyIconW(msg, &nid) };
            if ok != 0 {
                self.icon_added = true;
            }
            if !old_icon.is_null() {
                // SAFETY: `old_icon` was created by `CreateIconFromResourceEx`
                // and has been replaced by `new_icon`.
                unsafe {
                    DestroyIcon(old_icon);
                }
            }
        }

        #[allow(unsafe_code)]
        fn apply_tooltip(&mut self, tooltip: String) {
            self.tooltip = tooltip;
            if !self.icon_added {
                return;
            }
            let nid = self.build_nid(NIF_TIP);
            // SAFETY: `nid` is valid and initialized.
            unsafe {
                Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
        }

        fn build_nid(&self, flags: u32) -> NOTIFYICONDATAW {
            // SAFETY: `NOTIFYICONDATAW` is a plain C ABI struct where all-zeros
            // is a valid initial representation before setting `cbSize`.
            #[allow(unsafe_code)]
            let mut nid: NOTIFYICONDATAW = unsafe { mem::zeroed() };
            nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_ICON_UID;
            nid.uFlags = flags;
            nid.uCallbackMessage = WM_TRAY_CALLBACK;
            nid.hIcon = self.hicon;
            let encoded = encode_utf16_bounded_nul(&self.tooltip, 127);
            let copy_len = encoded.len().min(nid.szTip.len());
            nid.szTip[..copy_len].copy_from_slice(&encoded[..copy_len]);
            nid
        }

        fn drain_commands(&mut self) {
            let cmds: Vec<TrayCommand> = {
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                q.drain(..).collect()
            };
            for cmd in cmds {
                match cmd {
                    TrayCommand::SetIcon(bytes) => self.apply_icon(&bytes),
                    TrayCommand::SetTitle(title) => {
                        if self.tooltip.is_empty() {
                            self.apply_tooltip(title);
                        }
                    }
                    TrayCommand::SetTooltip(tip) => self.apply_tooltip(tip),
                    TrayCommand::UpdateMenu(menu) => self.menu = menu,
                }
            }
        }

        #[allow(unsafe_code)]
        fn show_context_menu(&self) {
            // SAFETY: All Win32 menu APIs are called on the owning HWND thread
            // with valid NUL-terminated UTF-16 labels and cleaned up via `DestroyMenu`.
            unsafe {
                let hmenu = CreatePopupMenu();
                if hmenu.is_null() {
                    return;
                }
                let append = |id: usize, text: &str, enabled: bool| {
                    let wide = to_wide_nul(text);
                    let flags = if enabled {
                        MF_STRING
                    } else {
                        MF_STRING | MF_GRAYED
                    };
                    AppendMenuW(hmenu, flags, id, wide.as_ptr());
                };
                append(CMD_SHOW_HIDE, &self.menu.show_hide_title, true);
                AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
                append(CMD_MUTE, &self.menu.mute_title, true);
                append(CMD_DEAFEN, &self.menu.deafen_title, true);
                AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
                append(CMD_RECONNECT, "Reconnect", self.menu.reconnect_enabled);
                append(CMD_DISCONNECT, "Disconnect", self.menu.disconnect_enabled);
                AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
                append(CMD_QUIT, "Quit noXa", true);

                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                SetForegroundWindow(self.hwnd);
                let selected = TrackPopupMenuEx(
                    hmenu,
                    TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                    pt.x,
                    pt.y,
                    self.hwnd,
                    ptr::null(),
                );
                PostMessageW(self.hwnd, WM_NULL, 0, 0);
                DestroyMenu(hmenu);

                match selected as usize {
                    CMD_SHOW_HIDE => (self.callbacks.emit_event)("tray_toggle_window", None),
                    CMD_MUTE => (self.callbacks.emit_event)("tray_mute", None),
                    CMD_DEAFEN => (self.callbacks.emit_event)("tray_deafen", None),
                    CMD_RECONNECT => (self.callbacks.emit_event)("tray_reconnect", None),
                    CMD_DISCONNECT => (self.callbacks.emit_event)("tray_disconnect", None),
                    CMD_QUIT => (self.callbacks.emit_event)("tray_quit", None),
                    _ => {}
                }
            }
        }

        #[allow(unsafe_code)]
        fn cleanup(&mut self) {
            if self.icon_added {
                let nid = self.build_nid(0);
                // SAFETY: `nid` identifies the active notification icon owned by `self.hwnd`.
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &nid);
                }
                self.icon_added = false;
            }
            if !self.hicon.is_null() {
                // SAFETY: `self.hicon` was created by `CreateIconFromResourceEx`.
                unsafe {
                    DestroyIcon(self.hicon);
                }
                self.hicon = ptr::null_mut();
            }
        }
    }

    #[allow(unsafe_code)]
    fn create_hicon_from_bytes(bytes: &[u8]) -> HICON {
        // SAFETY: `GetSystemMetrics` is safe to query on any thread.
        let raw_dim = unsafe { GetSystemMetrics(SM_CXSMICON) };
        let dim = taskbar_clamp_metric(raw_dim.max(0) as usize, 16);
        let payload: Vec<u8> = if let Some(entry) = tray_ico_entry(bytes, dim) {
            entry.to_vec()
        } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            bytes.to_vec()
        } else {
            return ptr::null_mut();
        };
        if payload.is_empty() {
            return ptr::null_mut();
        }
        // SAFETY: `payload` is an owned, contiguous PNG buffer alive for the
        // synchronous `CreateIconFromResourceEx` call (version `0x0003_0000`).
        unsafe {
            CreateIconFromResourceEx(
                payload.as_ptr(),
                payload.len() as u32,
                1,
                0x0003_0000,
                dim as i32,
                dim as i32,
                0,
            )
        }
    }

    #[allow(unsafe_code)]
    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let handled = std::panic::catch_unwind(|| {
            // SAFETY: `GetWindowLongPtrW` reads the `TrayWindowState` pointer
            // stored during `CreateWindowExW` on this same OS thread.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TrayWindowState;
            match msg {
                WM_NCCREATE => 1,
                WM_TRAY_COMMAND => {
                    if !ptr.is_null() {
                        // SAFETY: `ptr` is exclusively owned by this window thread
                        // until `WM_DESTROY` frees it.
                        unsafe { (*ptr).drain_commands() };
                    }
                    0
                }
                WM_TRAY_CALLBACK => {
                    let event = (lparam as u32) & 0xFFFF;
                    if !ptr.is_null() {
                        // SAFETY: `ptr` is valid on this window thread until `WM_DESTROY`.
                        let state = unsafe { &*ptr };
                        match event {
                            WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                                (state.callbacks.show_window)();
                            }
                            WM_RBUTTONUP | WM_CONTEXTMENU => {
                                state.show_context_menu();
                            }
                            _ => {}
                        }
                    }
                    0
                }
                WM_CLOSE => {
                    if !ptr.is_null() {
                        // SAFETY: `ptr` is valid on this window thread until `WM_DESTROY`.
                        unsafe { (*ptr).cleanup() };
                    }
                    // SAFETY: Destroys this message-only window, triggering `WM_DESTROY`.
                    unsafe {
                        DestroyWindow(hwnd);
                    }
                    0
                }
                WM_DESTROY => {
                    if !ptr.is_null() {
                        // SAFETY: Take back ownership of the boxed `TrayWindowState`
                        // exactly once and clear `GWLP_USERDATA`.
                        unsafe {
                            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                            let mut state = Box::from_raw(ptr);
                            state.cleanup();
                        }
                    }
                    // SAFETY: Ends the tray thread's `GetMessageW` loop.
                    unsafe {
                        PostQuitMessage(0);
                    }
                    0
                }
                // SAFETY: Standard Win32 default message processing.
                _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
            }
        });
        handled.unwrap_or_default()
    }

    #[allow(unsafe_code)]
    fn register_tray_class() -> Result<(), String> {
        static REGISTER_ONCE: Once = Once::new();
        static REGISTER_ERR: Mutex<Option<String>> = Mutex::new(None);
        REGISTER_ONCE.call_once(|| {
            let class_name = to_wide_nul(TRAY_CLASS_NAME);
            // SAFETY: `GetModuleHandleW(null)` returns the current executable HMODULE.
            let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
            let wc = WNDCLASSEXW {
                cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(tray_wnd_proc),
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
            // SAFETY: `wc` is valid and `class_name` stays alive across registration.
            let atom = unsafe { RegisterClassExW(&wc) };
            if atom == 0 {
                let err = std::io::Error::last_os_error();
                *REGISTER_ERR.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(format!("RegisterClassExW({TRAY_CLASS_NAME}): {err}"));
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

    #[allow(unsafe_code)]
    pub(super) fn spawn_tray_thread(
        callbacks: Win32TrayCallbacks,
    ) -> Result<TrayThreadHandle, String> {
        register_tray_class()?;
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let queue_for_thread = Arc::clone(&queue);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<usize, String>>(1);

        let thread = std::thread::Builder::new()
            .name("noxa-win32-tray".to_owned())
            .spawn(move || {
                let class_name = to_wide_nul(TRAY_CLASS_NAME);
                let title = to_wide_nul("noXa Tray");
                // SAFETY: Create a message-only window (`HWND_MESSAGE`) owned by
                // this dedicated Win32 message-pump thread.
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
                    let _ = ready_tx.send(Err(format!("CreateWindowExW(tray): {err}")));
                    return;
                }

                let mut state = Box::new(TrayWindowState::new(hwnd, callbacks, queue_for_thread));
                state.init_icon();
                let state_ptr = Box::into_raw(state);
                // SAFETY: Store `state_ptr` on this thread's HWND; `WM_DESTROY` reclaims it.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
                }

                let _ = ready_tx.send(Ok(hwnd as usize));

                // SAFETY: Standard Win32 message loop for this thread's HWND.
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
            })
            .map_err(|e| format!("spawn Win32 tray thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(hwnd)) => Ok(TrayThreadHandle {
                hwnd,
                queue,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err("Win32 tray thread exited before initialization".to_owned())
            }
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
mod windows_tests {
    use super::*;
    use noxa_client::desktop::{EMBEDDED_TRAY_ICON_ICO, TrayIconState};

    #[test]
    fn win32_tray_lifecycle_clean_shutdown() {
        let callbacks = Win32TrayCallbacks {
            show_window: Arc::new(|| {}),
            hide_window: Arc::new(|| {}),
            emit_event: Arc::new(|_, _| {}),
        };
        let tray = Win32TrayBackend::new(callbacks).expect("start Win32 tray backend");
        tray.set_icon(
            TrayIconKey {
                state: TrayIconState::Idle,
                unread: 0,
            },
            EMBEDDED_TRAY_ICON_ICO,
        );
        tray.set_title("noXa · In a channel");
        tray.set_tooltip("noXa — In a channel");
        tray.update_menu(&TrayMenuState {
            show_hide_title: "Hide noXa".to_owned(),
            mute_title: "Mute microphone".to_owned(),
            deafen_title: "Mute audio".to_owned(),
            reconnect_enabled: false,
            disconnect_enabled: true,
        });
        tray.close();
    }
}
