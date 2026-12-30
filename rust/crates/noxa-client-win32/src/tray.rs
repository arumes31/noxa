//! Native Windows system tray backend (`Shell_NotifyIconW`, dedicated
//! hidden top-level HWND thread with `TaskbarCreated` recovery,
//! `CreateIconFromResourceEx`, popup context menu).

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

/// Native Windows [`TrayBackend`] backed by a dedicated hidden top-level Win32
/// window (so `TaskbarCreated` broadcasts restore the icon after Explorer
/// restarts), `Shell_NotifyIconW`, `CreateIconFromResourceEx`, and right-click
/// popup context menu (`CreatePopupMenu` / `TrackPopupMenuEx`).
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
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::mem;
    use std::ptr;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};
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
        GetMessageW, GetSystemMetrics, GetWindowLongPtrW, HICON, IsWindow, MF_GRAYED, MF_SEPARATOR,
        MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
        SM_CXSMICON, SetForegroundWindow, SetWindowLongPtrW, TPM_NONOTIFY, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, TrackPopupMenuEx, TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU,
        WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NCCREATE, WM_NULL, WM_RBUTTONUP,
        WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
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
        ReaddIcon,
    }

    type TrayStateHandle = Rc<RefCell<TrayWindowState>>;

    pub(super) struct TrayThreadHandle {
        hwnd: usize,
        alive: Arc<AtomicBool>,
        queue: Arc<Mutex<VecDeque<TrayCommand>>>,
        thread: Option<JoinHandle<()>>,
    }

    impl TrayThreadHandle {
        #[allow(unsafe_code)]
        pub(super) fn send_command(&self, cmd: TrayCommand) {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if !self.alive.load(Ordering::Acquire) {
                return;
            }
            q.push_back(cmd);
            // SAFETY: `self.alive` is checked while holding `self.queue`, and
            // `DestroyWindow` only runs after `self.alive` is cleared under this
            // exact lock, so `self.hwnd` is guaranteed live and non-recycled.
            unsafe {
                PostMessageW(self.hwnd as HWND, WM_TRAY_COMMAND, 0, 0);
            }
        }

        #[allow(unsafe_code)]
        pub(super) fn close(mut self) {
            {
                let _q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                if self.alive.load(Ordering::Acquire) {
                    // SAFETY: Posting `WM_CLOSE` while holding `self.queue` with
                    // `alive == true` guarantees `self.hwnd` is still live.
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

    struct TrayWindowState {
        hwnd: HWND,
        callbacks: Win32TrayCallbacks,
        alive: Arc<AtomicBool>,
        queue: Arc<Mutex<VecDeque<TrayCommand>>>,
        menu: TrayMenuState,
        tooltip: String,
        hicon: HICON,
        icon_added: bool,
        taskbar_created_msg: u32,
        menu_open: bool,
    }

    impl TrayWindowState {
        fn new(
            hwnd: HWND,
            callbacks: Win32TrayCallbacks,
            alive: Arc<AtomicBool>,
            queue: Arc<Mutex<VecDeque<TrayCommand>>>,
            taskbar_created_msg: u32,
        ) -> Self {
            Self {
                hwnd,
                callbacks,
                alive,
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
                taskbar_created_msg,
                menu_open: false,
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
    }

    #[allow(unsafe_code)]
    fn init_tray_icon(state: &TrayStateHandle) -> bool {
        let new_icon = create_hicon_from_bytes(EMBEDDED_TRAY_ICON_ICO);
        if new_icon.is_null() {
            tracing::warn!("win32 tray: create_hicon_from_bytes returned null for embedded icon");
        }
        let nid = {
            let mut st = state.borrow_mut();
            st.hicon = new_icon;
            st.build_nid(NIF_MESSAGE | NIF_TIP | NIF_ICON)
        };
        // Retry briefly in case Explorer's notification area is still coming up at logon.
        let mut added = false;
        for delay_ms in [0u64, 150, 350, 750] {
            if delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            // SAFETY: `nid` is initialized and no `RefCell` borrow is held across
            // `Shell_NotifyIconW`, preventing re-entrant aliasing if Win32 dispatches
            // synchronous cross-thread messages (e.g. `TaskbarCreated`).
            let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
            if ok != 0 {
                added = true;
                break;
            }
            tracing::warn!(delay_ms, "win32 tray: Shell_NotifyIconW(NIM_ADD) failed");
        }
        if let Ok(mut st) = state.try_borrow_mut()
            && st.alive.load(Ordering::Acquire)
        {
            st.icon_added = added;
        }
        if added {
            tracing::info!("win32 tray: notification icon added");
        }
        added
    }

    #[allow(unsafe_code)]
    fn drain_tray_commands(state: &TrayStateHandle) {
        let cmds: Vec<TrayCommand> = {
            let Ok(st) = state.try_borrow() else {
                return;
            };
            if !st.alive.load(Ordering::Acquire) {
                return;
            }
            let mut q = st.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.drain(..).collect()
        };
        for cmd in cmds {
            let is_alive = state
                .try_borrow()
                .is_ok_and(|st| st.alive.load(Ordering::Acquire));
            if !is_alive {
                return;
            }
            match cmd {
                TrayCommand::SetIcon(bytes) => {
                    let new_icon = create_hicon_from_bytes(&bytes);
                    if new_icon.is_null() {
                        continue;
                    }
                    let prepared = {
                        let Ok(mut st) = state.try_borrow_mut() else {
                            // SAFETY: Clean up unused icon handle.
                            unsafe {
                                DestroyIcon(new_icon);
                            }
                            continue;
                        };
                        if !st.alive.load(Ordering::Acquire) {
                            drop(st);
                            // SAFETY: Clean up unused icon handle after close.
                            unsafe {
                                DestroyIcon(new_icon);
                            }
                            return;
                        }
                        let old_icon = st.hicon;
                        st.hicon = new_icon;
                        let (msg, flags) = if st.icon_added {
                            (NIM_MODIFY, NIF_ICON)
                        } else {
                            (NIM_ADD, NIF_MESSAGE | NIF_ICON | NIF_TIP)
                        };
                        let nid = st.build_nid(flags);
                        (old_icon, msg, nid)
                    };
                    let (old_icon, msg, nid) = prepared;
                    let was_added = state.try_borrow().is_ok_and(|st| st.icon_added);
                    // SAFETY: No `RefCell` borrow is held across `Shell_NotifyIconW`.
                    let ok = unsafe { Shell_NotifyIconW(msg, &nid) };
                    let restored_cb = if ok != 0 {
                        state.try_borrow_mut().ok().and_then(|mut st| {
                            if st.alive.load(Ordering::Acquire) {
                                st.icon_added = true;
                                (!was_added).then(|| Arc::clone(&st.callbacks.emit_event))
                            } else {
                                None
                            }
                        })
                    } else {
                        tracing::warn!(msg, "win32 tray: Shell_NotifyIconW icon update failed");
                        None
                    };
                    if let Some(emit) = restored_cb {
                        emit("tray_registration_restored", None);
                    }
                    if !old_icon.is_null() {
                        // SAFETY: `old_icon` was replaced by `new_icon`.
                        unsafe {
                            DestroyIcon(old_icon);
                        }
                    }
                }
                TrayCommand::SetTitle(title) => {
                    let nid = {
                        let Ok(mut st) = state.try_borrow_mut() else {
                            continue;
                        };
                        if !st.tooltip.is_empty() {
                            None
                        } else {
                            st.tooltip = title;
                            st.icon_added.then(|| st.build_nid(NIF_TIP))
                        }
                    };
                    if let Some(nid) = nid {
                        // SAFETY: No `RefCell` borrow is held across `Shell_NotifyIconW`.
                        unsafe {
                            Shell_NotifyIconW(NIM_MODIFY, &nid);
                        }
                    }
                }
                TrayCommand::SetTooltip(tip) => {
                    let nid = {
                        let Ok(mut st) = state.try_borrow_mut() else {
                            continue;
                        };
                        st.tooltip = tip;
                        st.icon_added.then(|| st.build_nid(NIF_TIP))
                    };
                    if let Some(nid) = nid {
                        // SAFETY: No `RefCell` borrow is held across `Shell_NotifyIconW`.
                        unsafe {
                            Shell_NotifyIconW(NIM_MODIFY, &nid);
                        }
                    }
                }
                TrayCommand::UpdateMenu(menu) => {
                    if let Ok(mut st) = state.try_borrow_mut() {
                        st.menu = menu;
                    }
                }
                TrayCommand::ReaddIcon => {
                    let (nid, emit_event, alive) = {
                        let Ok(mut st) = state.try_borrow_mut() else {
                            continue;
                        };
                        if !st.alive.load(Ordering::Acquire) {
                            return;
                        }
                        st.icon_added = false;
                        if st.hicon.is_null() {
                            st.hicon = create_hicon_from_bytes(EMBEDDED_TRAY_ICON_ICO);
                        }
                        (
                            st.build_nid(NIF_MESSAGE | NIF_ICON | NIF_TIP),
                            Arc::clone(&st.callbacks.emit_event),
                            Arc::clone(&st.alive),
                        )
                    };
                    // Retry with the same startup delays in case Explorer's
                    // notification area is still coming up after a crash/restart.
                    let mut added = false;
                    for delay_ms in [0u64, 150, 350, 750] {
                        if !alive.load(Ordering::Acquire) {
                            return;
                        }
                        if delay_ms > 0 {
                            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                            if !alive.load(Ordering::Acquire) {
                                return;
                            }
                        }
                        // SAFETY: No `RefCell` borrow is held across `Shell_NotifyIconW`.
                        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
                        if ok != 0 {
                            added = true;
                            break;
                        }
                        tracing::warn!(
                            delay_ms,
                            "win32 tray: Shell_NotifyIconW(NIM_ADD) re-add failed"
                        );
                    }
                    if let Ok(mut st) = state.try_borrow_mut()
                        && st.alive.load(Ordering::Acquire)
                    {
                        st.icon_added = added;
                    }
                    if added {
                        tracing::info!("win32 tray: notification icon re-added");
                        emit_event("tray_registration_restored", None);
                    } else {
                        tracing::warn!(
                            "win32 tray: notification icon re-add exhausted retries; reporting loss"
                        );
                        emit_event("tray_registration_lost", None);
                    }
                }
            }
        }
    }

    #[allow(unsafe_code)]
    fn mark_dead_and_cleanup(state: &TrayStateHandle) {
        let (delete_nid, old_icon) = {
            let Ok(mut st) = state.try_borrow_mut() else {
                return;
            };
            {
                let mut q = st.queue.lock().unwrap_or_else(|e| e.into_inner());
                st.alive.store(false, Ordering::Release);
                q.clear();
            }
            let delete_nid = if st.icon_added {
                st.icon_added = false;
                Some(st.build_nid(0))
            } else {
                None
            };
            let old_icon = st.hicon;
            st.hicon = ptr::null_mut();
            (delete_nid, old_icon)
        };
        if let Some(nid) = delete_nid {
            // SAFETY: No `RefCell` borrow is held across `Shell_NotifyIconW(NIM_DELETE)`.
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &nid);
            }
        }
        if !old_icon.is_null() {
            // SAFETY: `old_icon` was taken out of `TrayWindowState`.
            unsafe {
                DestroyIcon(old_icon);
            }
        }
    }

    #[allow(unsafe_code)]
    fn clone_state_handle(hwnd: HWND) -> Option<TrayStateHandle> {
        // SAFETY: `GWLP_USERDATA` stores a `Box<TrayStateHandle>` owned by this
        // thread until `WM_DESTROY` reclaims it. Cloning the `Rc` keeps the
        // state alive even if `WM_DESTROY` runs re-entrantly during Win32 calls.
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayStateHandle;
        if ptr.is_null() {
            None
        } else {
            Some(unsafe { Rc::clone(&*ptr) })
        }
    }

    struct MenuOpenResetGuard {
        state: TrayStateHandle,
    }

    impl Drop for MenuOpenResetGuard {
        fn drop(&mut self) {
            if let Ok(mut st) = self.state.try_borrow_mut() {
                st.menu_open = false;
            }
        }
    }

    #[allow(unsafe_code)]
    fn show_context_menu_popup(hwnd: HWND, menu: &TrayMenuState) -> usize {
        // SAFETY: All Win32 menu APIs are called on the owning HWND thread with
        // valid NUL-terminated UTF-16 labels and cleaned up via `DestroyMenu`.
        // No reference to `TrayWindowState` is held across `TrackPopupMenuEx`.
        unsafe {
            let hmenu = CreatePopupMenu();
            if hmenu.is_null() {
                return 0;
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
            append(CMD_SHOW_HIDE, &menu.show_hide_title, true);
            AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
            append(CMD_MUTE, &menu.mute_title, true);
            append(CMD_DEAFEN, &menu.deafen_title, true);
            AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
            append(CMD_RECONNECT, "Reconnect", menu.reconnect_enabled);
            append(CMD_DISCONNECT, "Disconnect", menu.disconnect_enabled);
            AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
            append(CMD_QUIT, "Quit noXa", true);

            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            SetForegroundWindow(hwnd);
            let selected = TrackPopupMenuEx(
                hmenu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                pt.x,
                pt.y,
                hwnd,
                ptr::null(),
            );
            if IsWindow(hwnd) != 0 {
                PostMessageW(hwnd, WM_NULL, 0, 0);
            }
            DestroyMenu(hmenu);
            selected as usize
        }
    }

    fn dispatch_context_menu_selection(selected: usize, callbacks: &Win32TrayCallbacks) {
        match selected {
            CMD_SHOW_HIDE => (callbacks.emit_event)("tray_toggle_window", None),
            CMD_MUTE => (callbacks.emit_event)("tray_mute", None),
            CMD_DEAFEN => (callbacks.emit_event)("tray_deafen", None),
            CMD_RECONNECT => (callbacks.emit_event)("tray_reconnect", None),
            CMD_DISCONNECT => (callbacks.emit_event)("tray_disconnect", None),
            CMD_QUIT => (callbacks.emit_event)("tray_quit", None),
            _ => {}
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
            match msg {
                WM_NCCREATE => 1,
                WM_TRAY_COMMAND => {
                    if let Some(state) = clone_state_handle(hwnd) {
                        drain_tray_commands(&state);
                    }
                    0
                }
                WM_TRAY_CALLBACK => {
                    let event = (lparam as u32) & 0xFFFF;
                    if let Some(state) = clone_state_handle(hwnd) {
                        match event {
                            WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                                let show_window = state
                                    .try_borrow()
                                    .ok()
                                    .map(|st| Arc::clone(&st.callbacks.show_window));
                                if let Some(cb) = show_window {
                                    cb();
                                }
                            }
                            WM_RBUTTONUP | WM_CONTEXTMENU => {
                                let menu_ctx = state.try_borrow_mut().ok().and_then(|mut st| {
                                    if st.menu_open || !st.alive.load(Ordering::Acquire) {
                                        None
                                    } else {
                                        st.menu_open = true;
                                        Some((st.menu.clone(), st.callbacks.clone()))
                                    }
                                });
                                if let Some((menu, callbacks)) = menu_ctx {
                                    let selected = {
                                        let _reset = MenuOpenResetGuard {
                                            state: Rc::clone(&state),
                                        };
                                        show_context_menu_popup(hwnd, &menu)
                                    };
                                    dispatch_context_menu_selection(selected, &callbacks);
                                }
                            }
                            _ => {}
                        }
                    }
                    0
                }
                WM_CLOSE => {
                    if let Some(state) = clone_state_handle(hwnd) {
                        mark_dead_and_cleanup(&state);
                    }
                    // SAFETY: Destroys this tray window, triggering `WM_DESTROY`.
                    unsafe {
                        DestroyWindow(hwnd);
                    }
                    0
                }
                WM_DESTROY => {
                    // SAFETY: Take back ownership of the boxed `TrayStateHandle`
                    // exactly once and clear `GWLP_USERDATA`. Any active stack
                    // frame holding a cloned `Rc` keeps `TrayWindowState` alive
                    // safely until it unwinds.
                    let ptr =
                        unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TrayStateHandle;
                    if !ptr.is_null() {
                        unsafe {
                            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        }
                        let state = unsafe { Box::from_raw(ptr) };
                        mark_dead_and_cleanup(&state);
                    }
                    // SAFETY: Ends the tray thread's `GetMessageW` loop.
                    unsafe {
                        PostQuitMessage(0);
                    }
                    0
                }
                _ => {
                    if let Some(state) = clone_state_handle(hwnd) {
                        let readd_ctx = state.try_borrow().ok().and_then(|st| {
                            if st.taskbar_created_msg != 0 && msg == st.taskbar_created_msg {
                                Some((Arc::clone(&st.alive), Arc::clone(&st.queue)))
                            } else {
                                None
                            }
                        });
                        if let Some((alive, queue)) = readd_ctx {
                            // Defer `Shell_NotifyIconW(NIM_ADD)` out of the
                            // synchronous `TaskbarCreated` broadcast via
                            // `PostMessageW` so re-entrancy is impossible.
                            let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                            if alive.load(Ordering::Acquire) {
                                q.push_back(TrayCommand::ReaddIcon);
                                // SAFETY: `alive` is true under `queue` lock.
                                unsafe {
                                    PostMessageW(hwnd, WM_TRAY_COMMAND, 0, 0);
                                }
                            }
                            return 0;
                        }
                    }
                    // SAFETY: Standard Win32 default message processing.
                    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
                }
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
        let alive = Arc::new(AtomicBool::new(true));
        let alive_for_thread = Arc::clone(&alive);
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let queue_for_thread = Arc::clone(&queue);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<usize, String>>(1);

        let thread = std::thread::Builder::new()
            .name("noxa-win32-tray".to_owned())
            .spawn(move || {
                let class_name = to_wide_nul(TRAY_CLASS_NAME);
                let title = to_wide_nul("noXa Tray");
                let taskbar_msg_name = to_wide_nul("TaskbarCreated");
                // SAFETY: `RegisterWindowMessageW` takes a valid NUL-terminated UTF-16 string.
                let taskbar_created_msg =
                    unsafe { RegisterWindowMessageW(taskbar_msg_name.as_ptr()) };
                // SAFETY: Create a hidden top-level zero-size window (not `HWND_MESSAGE`)
                // so Explorer `TaskbarCreated` broadcasts reach this tray window.
                let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
                let hwnd = unsafe {
                    CreateWindowExW(
                        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        class_name.as_ptr(),
                        title.as_ptr(),
                        WS_POPUP,
                        0,
                        0,
                        0,
                        0,
                        ptr::null_mut(),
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

                let state: TrayStateHandle = Rc::new(RefCell::new(TrayWindowState::new(
                    hwnd,
                    callbacks,
                    Arc::clone(&alive_for_thread),
                    Arc::clone(&queue_for_thread),
                    taskbar_created_msg,
                )));
                let state_ptr = Box::into_raw(Box::new(Rc::clone(&state)));
                // SAFETY: Store `state_ptr` on this thread's HWND; `WM_DESTROY` reclaims it.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
                }
                let added = init_tray_icon(&state);
                if !added {
                    // Initial `Shell_NotifyIconW(NIM_ADD)` failed (e.g. headless
                    // session without an Explorer notification area); clean up
                    // window and state and report failure so the host falls back
                    // to ordinary taskbar minimize rather than hiding invisibly.
                    mark_dead_and_cleanup(&state);
                    drop(state);
                    // SAFETY: Destroy this thread's HWND and reclaim `GWLP_USERDATA`.
                    unsafe {
                        if IsWindow(hwnd) != 0 {
                            DestroyWindow(hwnd);
                        }
                        if IsWindow(hwnd) != 0 {
                            let remaining =
                                GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayStateHandle;
                            if !remaining.is_null() {
                                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                                let st = Box::from_raw(remaining);
                                mark_dead_and_cleanup(&st);
                            }
                        }
                    }
                    let _ = ready_tx.send(Err("Shell_NotifyIconW(NIM_ADD) failed".to_owned()));
                    return;
                }
                drop(state);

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

                // Clean up even if `GetMessageW` exited with `-1` without `WM_DESTROY`.
                {
                    let mut q = queue_for_thread.lock().unwrap_or_else(|e| e.into_inner());
                    alive_for_thread.store(false, Ordering::Release);
                    q.clear();
                }
                // SAFETY: On this owning thread, destroy `hwnd` if still alive and
                // reclaim any remaining boxed `TrayStateHandle` without leaking.
                unsafe {
                    if IsWindow(hwnd) != 0 {
                        DestroyWindow(hwnd);
                    }
                    if IsWindow(hwnd) != 0 {
                        let remaining =
                            GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayStateHandle;
                        if !remaining.is_null() {
                            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                            let st = Box::from_raw(remaining);
                            mark_dead_and_cleanup(&st);
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn Win32 tray thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(hwnd)) => Ok(TrayThreadHandle {
                hwnd,
                alive,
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
        let tray = match Win32TrayBackend::new(callbacks) {
            Ok(tray) => tray,
            Err(err) if err.contains("Shell_NotifyIconW(NIM_ADD) failed") => {
                // Headless Windows CI runners without an Explorer shell fail
                // `NIM_ADD` cleanly so the host keeps taskbar-minimize fallback.
                return;
            }
            Err(err) => panic!("start Win32 tray backend: {err}"),
        };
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
