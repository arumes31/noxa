//! Native Windows gaming overlay backend (layered topmost click-through HWND,
//! `SetWindowDisplayAffinity(WDA_EXCLUDE_FROM_CAPTURE)`, and GDI
//! `CreateDIBSection` with `UpdateLayeredWindow` blitting `RgbaSurface`,
//! matching `client/gaming_overlay_windows.go` and
//! `client/gaming_overlay_surface_windows.go`).

use std::sync::Arc;

use noxa_client::desktop::{GamingOverlayBackend, GamingOverlayMonitor, GamingOverlayWindow};

/// Native Windows [`GamingOverlayBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32GamingOverlayBackend;

impl GamingOverlayBackend for Win32GamingOverlayBackend {
    fn available(&self) -> bool {
        cfg!(target_os = "windows")
    }

    fn monitors(&self) -> Vec<GamingOverlayMonitor> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::enumerate_monitors()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Vec::new()
        }
    }

    fn create_window(&self) -> Result<Arc<dyn GamingOverlayWindow>, String> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::Win32OverlayWindow::spawn().map(|w| w as Arc<dyn GamingOverlayWindow>)
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err("gaming overlay is available on Windows only".to_owned())
        }
    }
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::ffi::c_void;
    use std::io;
    use std::mem;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, Once, mpsc};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use noxa_client::desktop::{
        AlphaMask, GamingOverlayMonitor, GamingOverlaySnapshot, GamingOverlayWindow,
        OVERLAY_CURSOR_POLL, OverlayLabelRasterizer, OverlayPresence, OverlayRenderer, RgbaSurface,
        WDA_EXCLUDE_FROM_CAPTURE, gaming_overlay_placement, gaming_overlay_placement_sized,
        select_overlay_monitor, validate_overlay_surface_size,
    };
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
        BLENDFUNCTION, BeginPaint, CreateCompatibleDC, CreateDIBSection, CreateFontW,
        DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
        DeleteDC, DeleteObject, DrawTextW, EndPaint, EnumDisplayMonitors, GdiFlush,
        GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFOEXW, PAINTSTRUCT,
        SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
        HTTRANSPARENT, HWND_TOPMOST, MA_NOACTIVATE, MSG, PM_REMOVE, PeekMessageW, RegisterClassExW,
        SPI_GETWORKAREA, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
        SetWindowDisplayAffinity, SetWindowPos, ShowWindow, SystemParametersInfoW, ULW_ALPHA,
        UpdateLayeredWindow, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WNDCLASSEXW,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        WS_POPUP,
    };

    use crate::system::{register_overlay_hwnd, to_wide_nul, unregister_overlay_hwnd};

    const OVERLAY_CLASS_NAME: &str = "NoXaGamingOverlay";

    // --- Monitor enumeration ---

    #[allow(unsafe_code)]
    unsafe extern "system" fn enum_monitor_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> i32 {
        let list_ptr = lparam as *mut Vec<GamingOverlayMonitor>;
        if list_ptr.is_null() {
            return 1;
        }
        // SAFETY: All-zero initialization of C ABI `MONITORINFOEXW` with `cbSize` set.
        let mut info: MONITORINFOEXW = unsafe { mem::zeroed() };
        info.monitorInfo.cbSize = mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `GetMonitorInfoW` fills the full `MONITORINFOEXW` synchronously;
        // derive the pointer from `info` so provenance covers `szDevice`.
        let ok = unsafe { GetMonitorInfoW(hmonitor, (&mut info as *mut MONITORINFOEXW).cast()) };
        if ok != 0 {
            let end = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let id = String::from_utf16_lossy(&info.szDevice[..end]);
            let m = info.monitorInfo.rcMonitor;
            let w = info.monitorInfo.rcWork;
            // SAFETY: `list_ptr` is owned by the synchronous `EnumDisplayMonitors` caller.
            unsafe {
                (*list_ptr).push(GamingOverlayMonitor {
                    name: id.clone(),
                    id,
                    width: m.right - m.left,
                    height: m.bottom - m.top,
                    primary: (info.monitorInfo.dwFlags & 1) != 0,
                    work_left: w.left,
                    work_top: w.top,
                    work_width: w.right - w.left,
                    work_height: w.bottom - w.top,
                });
            }
        }
        1
    }

    #[allow(unsafe_code)]
    pub(super) fn enumerate_monitors() -> Vec<GamingOverlayMonitor> {
        let mut monitors: Vec<GamingOverlayMonitor> = Vec::new();
        // SAFETY: `EnumDisplayMonitors` invokes `enum_monitor_proc` synchronously.
        unsafe {
            EnumDisplayMonitors(
                ptr::null_mut(),
                ptr::null(),
                Some(enum_monitor_proc),
                (&mut monitors as *mut Vec<GamingOverlayMonitor>) as LPARAM,
            );
        }
        if monitors.is_empty() {
            let mut area = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            // SAFETY: `SystemParametersInfoW(SPI_GETWORKAREA)` fills `area`.
            unsafe {
                SystemParametersInfoW(
                    SPI_GETWORKAREA,
                    0,
                    (&mut area as *mut RECT).cast::<c_void>(),
                    0,
                );
            }
            if area.right > area.left && area.bottom > area.top {
                monitors.push(GamingOverlayMonitor {
                    id: "primary".to_owned(),
                    name: "Primary".to_owned(),
                    width: area.right - area.left,
                    height: area.bottom - area.top,
                    primary: true,
                    work_left: area.left,
                    work_top: area.top,
                    work_width: area.right - area.left,
                    work_height: area.bottom - area.top,
                });
            }
        }
        monitors
    }

    // --- 32-bit top-down DIB surface + UpdateLayeredWindow ---

    struct DibSurface {
        dc: HDC,
        bitmap: HBITMAP,
        previous: HGDIOBJ,
        pixels: *mut u8,
        width: usize,
        height: usize,
    }

    impl DibSurface {
        #[allow(unsafe_code)]
        fn new(width: usize, height: usize) -> Result<Self, String> {
            validate_overlay_surface_size(width, height)?;
            let w = i32::try_from(width).map_err(|_| "overlay width overflow".to_owned())?;
            let h = i32::try_from(height).map_err(|_| "overlay height overflow".to_owned())?;

            // SAFETY: Creates a memory DC compatible with the screen.
            let dc = unsafe { CreateCompatibleDC(ptr::null_mut()) };
            if dc.is_null() {
                return Err("CreateCompatibleDC failed".to_owned());
            }

            // SAFETY: Zero-initialized `BITMAPINFO` with 32-bit top-down (`-h`) BI_RGB header.
            let mut info: BITMAPINFO = unsafe { mem::zeroed() };
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };
            let mut bits: *mut c_void = ptr::null_mut();
            // SAFETY: `CreateDIBSection` allocates a `width * height * 4` byte
            // buffer owned by `bitmap` until deleted.
            let bitmap = unsafe {
                CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0)
            };
            if bitmap.is_null() || bits.is_null() {
                // SAFETY: Clean up `bitmap` (if allocated) and `dc` on failure.
                unsafe {
                    if !bitmap.is_null() {
                        DeleteObject(bitmap.cast());
                    }
                    DeleteDC(dc);
                }
                return Err("CreateDIBSection failed".to_owned());
            }
            // SAFETY: Select `bitmap` into `dc`; restore `previous` on drop.
            let previous = unsafe { SelectObject(dc, bitmap.cast()) };
            if previous.is_null() {
                // SAFETY: Release `bitmap` and `dc` on selection failure.
                unsafe {
                    DeleteObject(bitmap.cast());
                    DeleteDC(dc);
                }
                return Err("SelectObject(overlay bitmap) failed".to_owned());
            }
            Ok(Self {
                dc,
                bitmap,
                previous,
                pixels: bits.cast::<u8>(),
                width,
                height,
            })
        }

        #[allow(unsafe_code)]
        fn pixel_slice_mut(&mut self) -> &mut [u8] {
            let len = self.width * self.height * 4;
            // SAFETY: `self.pixels` points to the live `width * height * 4` DIB buffer
            // exclusively owned by this thread until `Drop`.
            unsafe { std::slice::from_raw_parts_mut(self.pixels, len) }
        }

        #[allow(unsafe_code)]
        fn present(
            &mut self,
            hwnd: HWND,
            frame: &RgbaSurface,
            x: i32,
            y: i32,
            opacity: i32,
        ) -> Result<(), String> {
            let bgra = frame.to_bgra_bytes();
            let dst = self.pixel_slice_mut();
            if bgra.len() != dst.len() {
                return Err("overlay surface size mismatch".to_owned());
            }
            dst.copy_from_slice(&bgra);

            let dst_pt = POINT { x, y };
            let src_pt = POINT { x: 0, y: 0 };
            let size = SIZE {
                cx: self.width as i32,
                cy: self.height as i32,
            };
            let alpha = ((opacity.clamp(20, 100) * 255) / 100) as u8;
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            // SAFETY: `UpdateLayeredWindow` synchronously reads `dst_pt`, `size`,
            // `self.dc`, `src_pt`, and `blend` on the owning window thread.
            let ok = unsafe {
                UpdateLayeredWindow(
                    hwnd,
                    ptr::null_mut(),
                    &dst_pt,
                    &size,
                    self.dc,
                    &src_pt,
                    0,
                    &blend,
                    ULW_ALPHA,
                )
            };
            if ok == 0 {
                return Err(format!(
                    "UpdateLayeredWindow: {}",
                    io::Error::last_os_error()
                ));
            }
            Ok(())
        }
    }

    impl Drop for DibSurface {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: Deselect `bitmap` before deleting `bitmap` and `dc`.
            unsafe {
                if !self.previous.is_null() {
                    SelectObject(self.dc, self.previous);
                }
                if !self.bitmap.is_null() {
                    DeleteObject(self.bitmap.cast());
                }
                if !self.dc.is_null() {
                    DeleteDC(self.dc);
                }
            }
        }
    }

    // --- GDI Segoe UI label rasterizer ---

    struct GdiLabelRasterizer;

    impl OverlayLabelRasterizer for GdiLabelRasterizer {
        #[allow(unsafe_code)]
        fn rasterize(
            &self,
            text: &str,
            width: usize,
            height: usize,
            font_size: usize,
            centered: bool,
        ) -> Result<AlphaMask, String> {
            let mut surface = DibSurface::new(width.max(1), height.max(1))?;
            surface.pixel_slice_mut().fill(0);

            let face = to_wide_nul("Segoe UI");
            let font_h = -(font_size.min(i32::MAX as usize) as i32);
            // SAFETY: Creates a grayscale antialiased Segoe UI font handle.
            let font = unsafe {
                CreateFontW(
                    font_h,
                    0,
                    0,
                    0,
                    500,
                    0,
                    0,
                    0,
                    1,
                    0,
                    0,
                    ANTIALIASED_QUALITY as u32,
                    0,
                    face.as_ptr(),
                )
            };
            if font.is_null() {
                return Err("CreateFontW failed".to_owned());
            }
            // SAFETY: Select font, draw UTF-16 text into DIB, flush GDI, restore & delete font.
            unsafe {
                let prev_font = SelectObject(surface.dc, font.cast());
                SetTextColor(surface.dc, 0x00FF_FFFF);
                SetBkMode(surface.dc, TRANSPARENT as i32);
                let chars: Vec<u16> = text.encode_utf16().collect();
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: surface.width as i32,
                    bottom: surface.height as i32,
                };
                let mut flags = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS;
                if centered {
                    flags |= DT_CENTER;
                }
                if !chars.is_empty() {
                    DrawTextW(
                        surface.dc,
                        chars.as_ptr(),
                        chars.len() as i32,
                        &mut rect,
                        flags,
                    );
                }
                GdiFlush();
                SelectObject(surface.dc, prev_font);
                DeleteObject(font.cast());
            }

            let (mask_w, mask_h) = (surface.width, surface.height);
            let pix = surface.pixel_slice_mut();
            let mut mask = AlphaMask::new(mask_w, mask_h);
            for (i, dst) in mask.pix.iter_mut().enumerate() {
                let base = i * 4;
                *dst = pix[base].max(pix[base + 1]).max(pix[base + 2]);
            }
            Ok(mask)
        }
    }

    // --- Window procedure & dedicated overlay thread ---

    #[allow(unsafe_code)]
    unsafe extern "system" fn overlay_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_NCHITTEST => HTTRANSPARENT as LRESULT,
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                // SAFETY: Satisfies Win32 `WM_PAINT` with paired `BeginPaint`/`EndPaint`.
                let mut ps: PAINTSTRUCT = unsafe { mem::zeroed() };
                unsafe {
                    BeginPaint(hwnd, &mut ps);
                    EndPaint(hwnd, &ps);
                }
                0
            }
            // SAFETY: Default Win32 message processing.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    #[allow(unsafe_code)]
    fn register_overlay_class() -> Result<(), String> {
        static REGISTER_ONCE: Once = Once::new();
        static REGISTER_ERR: Mutex<Option<String>> = Mutex::new(None);
        REGISTER_ONCE.call_once(|| {
            let class_name = to_wide_nul(OVERLAY_CLASS_NAME);
            // SAFETY: `GetModuleHandleW(null)` returns current module handle.
            let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
            let wc = WNDCLASSEXW {
                cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(overlay_wnd_proc),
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
            // SAFETY: `wc` and `class_name` are valid across `RegisterClassExW`.
            let atom = unsafe { RegisterClassExW(&wc) };
            if atom == 0 {
                let err = io::Error::last_os_error();
                *REGISTER_ERR.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(format!("RegisterClassExW({OVERLAY_CLASS_NAME}): {err}"));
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

    struct OverlaySharedState {
        latest: GamingOverlaySnapshot,
        preview: GamingOverlaySnapshot,
        preview_until: Option<Instant>,
    }

    struct OverlayHwndGuard(HWND);

    impl Drop for OverlayHwndGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            unregister_overlay_hwnd(self.0 as usize);
            // SAFETY: Destroys the overlay HWND owned by this thread.
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }

    pub(super) struct Win32OverlayWindow {
        shared: Arc<Mutex<OverlaySharedState>>,
        stop: Arc<AtomicBool>,
        thread: Mutex<Option<JoinHandle<()>>>,
    }

    impl Win32OverlayWindow {
        #[allow(unsafe_code)]
        pub(super) fn spawn() -> Result<Arc<Self>, String> {
            register_overlay_class()?;
            let shared = Arc::new(Mutex::new(OverlaySharedState {
                latest: GamingOverlaySnapshot::default(),
                preview: GamingOverlaySnapshot::default(),
                preview_until: None,
            }));
            let stop = Arc::new(AtomicBool::new(false));
            let shared_worker = Arc::clone(&shared);
            let stop_worker = Arc::clone(&stop);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

            let thread = std::thread::Builder::new()
                .name("noxa-win32-overlay".to_owned())
                .spawn(move || {
                    let class_name = to_wide_nul(OVERLAY_CLASS_NAME);
                    let ex_style = WS_EX_LAYERED
                        | WS_EX_TRANSPARENT
                        | WS_EX_TOPMOST
                        | WS_EX_TOOLWINDOW
                        | WS_EX_NOACTIVATE;
                    // SAFETY: Creates the layered topmost click-through overlay HWND.
                    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
                    let hwnd = unsafe {
                        CreateWindowExW(
                            ex_style,
                            class_name.as_ptr(),
                            class_name.as_ptr(),
                            WS_POPUP,
                            0,
                            0,
                            280,
                            64,
                            ptr::null_mut(),
                            ptr::null_mut(),
                            hinstance,
                            ptr::null(),
                        )
                    };
                    if hwnd.is_null() {
                        let err = io::Error::last_os_error();
                        let _ = ready_tx.send(Err(format!("CreateWindowExW(overlay): {err}")));
                        return;
                    }
                    register_overlay_hwnd(hwnd as usize);
                    let hwnd_guard = OverlayHwndGuard(hwnd);
                    // Exclude the overlay from screen shares/recordings on Win10 2004+.
                    // SAFETY: Best-effort affinity setting on our own overlay HWND.
                    unsafe {
                        SetWindowDisplayAffinity(hwnd_guard.0, WDA_EXCLUDE_FROM_CAPTURE);
                    }
                    let _ = ready_tx.send(Ok(()));

                    run_overlay_loop(hwnd_guard.0, &shared_worker, &stop_worker);
                    drop(hwnd_guard);
                })
                .map_err(|e| format!("spawn Win32 gaming overlay thread: {e}"))?;

            match ready_rx.recv() {
                Ok(Ok(())) => Ok(Arc::new(Self {
                    shared,
                    stop,
                    thread: Mutex::new(Some(thread)),
                })),
                Ok(Err(err)) => {
                    let _ = thread.join();
                    Err(err)
                }
                Err(_) => {
                    let _ = thread.join();
                    Err("Win32 gaming overlay thread exited before initialization".to_owned())
                }
            }
        }
    }

    #[allow(unsafe_code)]
    fn run_overlay_loop(hwnd: HWND, shared: &Mutex<OverlaySharedState>, stop: &AtomicBool) {
        let started = Instant::now();
        let mut visible = false;
        let mut monitors: Vec<GamingOverlayMonitor> = Vec::new();
        let mut monitor_refresh: Option<Instant> = None;
        let mut presence = OverlayPresence::new();
        let mut last_poll = Instant::now();
        let mut polling = false;
        let mut last_layout = String::new();
        let mut last_frame_key = String::new();
        let mut renderer: Option<OverlayRenderer> = None;
        let mut surface: Option<DibSurface> = None;
        let rasterizer = GdiLabelRasterizer;

        while !stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(50));
            if stop.load(Ordering::Acquire) {
                break;
            }
            // Pump pending window messages on this thread.
            // SAFETY: Non-blocking `PeekMessageW`/`DispatchMessageW` for `hwnd`.
            let mut msg: MSG = unsafe { mem::zeroed() };
            while unsafe { PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) } != 0 {
                unsafe {
                    DispatchMessageW(&msg);
                }
            }

            let now = Instant::now();
            let mut snapshot = {
                let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                if guard.preview_until.is_some_and(|until| now < until) {
                    guard.preview.clone()
                } else {
                    guard.latest.clone()
                }
            };
            // Keep unchanged active call snapshots alive until an explicit
            // inactive update arrives (the Rust bridge pushes on state change).
            if !snapshot.active {
                snapshot = GamingOverlaySnapshot::default();
            }

            let mut scene = presence.scene(snapshot.clone(), now);
            if scene.hideable
                && (!polling || now.saturating_duration_since(last_poll) >= OVERLAY_CURSOR_POLL)
            {
                last_poll = now;
                let mut pt = POINT { x: 0, y: 0 };
                // SAFETY: `GetCursorPos` writes cursor coordinates into `pt`.
                if unsafe { GetCursorPos(&mut pt) } != 0 && presence.observe_cursor(pt.x, pt.y, now)
                {
                    scene = presence.scene(snapshot, now);
                }
            }
            polling = scene.hideable;

            if !scene.visible() {
                if visible {
                    // SAFETY: Hide overlay window without destroying it.
                    unsafe {
                        ShowWindow(hwnd, SW_HIDE);
                    }
                    visible = false;
                }
                last_layout.clear();
                last_frame_key.clear();
                renderer = None;
                surface = None;
                continue;
            }

            let s = scene.snapshot.clone();
            if monitor_refresh
                .is_none_or(|last| now.saturating_duration_since(last) > Duration::from_secs(1))
            {
                monitors = enumerate_monitors();
                monitor_refresh = Some(now);
            }
            let monitor = select_overlay_monitor(&monitors, &s.monitor);
            let (x, y, width, height) = gaming_overlay_placement(s.clone(), &monitor);

            let mut layout_snap = s.clone();
            for sp in &mut layout_snap.speakers {
                sp.speaking = false;
            }
            let layout_json = serde_json::to_string(&layout_snap).unwrap_or_default();
            let layout_key = format!("{layout_json}|{x},{y},{width},{height}");
            let animating = s.animate && s.speakers.iter().any(|sp| sp.speaking);
            let speaking_flags: Vec<bool> = s.speakers.iter().map(|sp| sp.speaking).collect();
            let frame_key = format!(
                "{:?}|{:?}|{:?}",
                scene.row_alpha, scene.peek_alpha, speaking_flags
            );

            if layout_key == last_layout
                && visible
                && !animating
                && !scene.changing
                && frame_key == last_frame_key
            {
                continue;
            }

            if layout_key != last_layout || renderer.is_none() {
                surface = None;
                match OverlayRenderer::new(
                    &s,
                    width.max(1) as usize,
                    height.max(1) as usize,
                    &rasterizer,
                ) {
                    Ok(r) => {
                        let (rw, rh) = r.dimensions();
                        match DibSurface::new(rw, rh) {
                            Ok(dib) => {
                                renderer = Some(r);
                                surface = Some(dib);
                                last_layout = layout_key;
                            }
                            Err(_) => {
                                renderer = None;
                                unsafe {
                                    ShowWindow(hwnd, SW_HIDE);
                                }
                                visible = false;
                                continue;
                            }
                        }
                    }
                    Err(_) => {
                        renderer = None;
                        unsafe {
                            ShowWindow(hwnd, SW_HIDE);
                        }
                        visible = false;
                        continue;
                    }
                }
            }

            let Some(rend) = renderer.as_mut() else {
                continue;
            };
            let Some(dib) = surface.as_mut() else {
                continue;
            };
            rend.apply(&scene);
            let (rw, rh) = rend.dimensions();
            let (px, py, _, _) = gaming_overlay_placement_sized(&s, &monitor, rw as i32, rh as i32);
            let seconds = if s.animate {
                now.saturating_duration_since(started).as_secs_f64()
            } else {
                0.0
            };
            let frame = rend.render(seconds);
            if dib.present(hwnd, frame, px, py, s.opacity).is_err() {
                unsafe {
                    ShowWindow(hwnd, SW_HIDE);
                }
                visible = false;
                continue;
            }
            if !visible {
                // SAFETY: Show topmost without stealing focus or activation.
                unsafe {
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
                visible = true;
            }
            last_frame_key = frame_key;
        }
    }

    impl GamingOverlayWindow for Win32OverlayWindow {
        fn update(&self, snapshot: GamingOverlaySnapshot) {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.latest = snapshot;
        }

        fn preview(&self, snapshot: GamingOverlaySnapshot) {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.preview = snapshot;
            guard.preview_until = Some(Instant::now() + Duration::from_secs(5));
        }

        fn close(&self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take()
                && handle.thread().id() != std::thread::current().id()
            {
                let _ = handle.join();
            }
        }
    }

    impl Drop for Win32OverlayWindow {
        fn drop(&mut self) {
            self.close();
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
mod windows_tests {
    use super::*;

    #[test]
    fn win32_gaming_overlay_monitors_and_lifecycle() {
        let backend = Win32GamingOverlayBackend;
        assert!(backend.available());
        let _monitors = backend.monitors();
        let window = backend.create_window().expect("create overlay window");
        window.close();
    }
}
