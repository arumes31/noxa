//! Native Windows screen/window discovery and GDI thumbnail capture backend
//! implementing [`noxa_client::desktop::NativeCaptureBackend`] (port of
//! `client/internal/nativecapture/wgc_windows.go` and `thumbs_windows.go`).
//! Capture itself is in [`crate::media`].
//!
//! Uses deadlock-free `InternalGetWindowText` (never `GetWindowTextW`) during
//! window enumeration, skips cloaked/zero-area/tool/excluded/self-helper
//! windows, and renders bounded JPEG picker thumbnails via `PrintWindow`
//! (`PW_RENDERFULLCONTENT`, failing closed without screen `BitBlt` fallback)
//! and screen `StretchBlt` with RAII GDI cleanup.

use std::collections::HashMap;
use std::time::Duration;

use image::ExtendedColorType;
use image::codecs::jpeg::JpegEncoder;
use noxa_client::desktop::{
    AudioMode, AudioPacket, Camera, CaptureConfig, CaptureError, CapturedFrame, MonitorTarget,
    NativeAudioSession, NativeCaptureBackend, NativeCaptureSession, Source, WindowTarget,
    bgra_rows, output_size,
};

/// Default JPEG quality for native picker thumbnails (matching `thumbs_windows.go`).
pub const THUMBNAIL_JPEG_QUALITY: u8 = 70;

/// Detailed Windows display metadata returned by `EnumDisplayMonitors` +
/// `GetMonitorInfoW`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Win32MonitorInfo {
    pub index: i32,
    pub handle: u64,
    pub device_name: String,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub primary: bool,
}

impl Win32MonitorInfo {
    #[must_use]
    pub const fn width(&self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    #[must_use]
    pub const fn height(&self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }
}

/// Fits `(src_w, src_h)` into `(max_w, max_h)` preserving aspect ratio with
/// even output dimensions and never upscaling.
#[must_use]
pub fn thumbnail_output_size(src_w: i32, src_h: i32, max_w: i32, max_h: i32) -> (i32, i32) {
    output_size(src_w, src_h, max_w, max_h)
}

/// Converts `h` rows of `w` BGRA pixels (supporting positive top-down or
/// negative bottom-up stride via [`bgra_rows`]) into tightly packed top-down
/// RGBA8 pixels with alpha forced to `255`.
#[must_use]
pub fn bgra_to_rgba(src: &[u8], w: usize, h: usize, stride: isize) -> Option<Vec<u8>> {
    let mut out = bgra_rows(src, w, h, stride)?;
    for px in out.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
        px[3] = 255;
    }
    Some(out)
}

/// Converts top-down BGRA8 pixels (`w * h * 4` bytes) into a JPEG thumbnail at
/// the requested `quality` (1..=100).
pub fn encode_bgra_thumbnail_jpeg(
    bgra: &[u8],
    w: u32,
    h: u32,
    quality: u8,
) -> Result<Vec<u8>, String> {
    if w == 0 || h == 0 {
        return Err("thumbnail dimensions must be non-zero".to_owned());
    }
    let expected = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "thumbnail pixel buffer overflow".to_owned())?;
    if bgra.len() < expected {
        return Err(format!(
            "thumbnail BGRA buffer truncated: expected {expected} bytes, got {}",
            bgra.len()
        ));
    }
    let rgb_len = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| "thumbnail RGB buffer overflow".to_owned())?;
    let mut rgb = Vec::with_capacity(rgb_len);
    for px in bgra[..expected].as_chunks::<4>().0 {
        rgb.push(px[2]);
        rgb.push(px[1]);
        rgb.push(px[0]);
    }
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, quality.clamp(1, 100));
    encoder
        .encode(&rgb, w, h, ExtendedColorType::Rgb8)
        .map_err(|e| format!("encode thumbnail JPEG: {e}"))?;
    Ok(out)
}

/// Decodes a picker JPEG thumbnail into `(width, height, rgba8_pixels)` for
/// direct `egui::ColorImage` upload without pulling `image` into `noxa-ui`.
#[must_use]
pub fn decode_thumbnail_jpeg_rgba(jpeg: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let img = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    Some((w, h, rgba.into_raw()))
}

/// Decodes an untrusted JPEG or PNG into `(width, height, rgba8_pixels)`, at most
/// `fit_side` pixels wide and high. Pictures larger than `max_side` in either direction
/// are refused before any pixel is decoded. Slow for large pictures: not for the UI thread.
#[must_use]
pub fn decode_bounded_image_rgba(
    bytes: &[u8],
    max_side: u32,
    fit_side: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(max_side);
    limits.max_image_height = Some(max_side);
    reader.limits(limits);
    let mut img = reader.decode().ok()?;
    if img.width() > fit_side || img.height() > fit_side {
        img = img.thumbnail(fit_side, fit_side);
    }
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    (w > 0 && h > 0).then(|| (w, h, rgba.into_raw()))
}

/// Decodes an embedded PNG image into `(width, height, rgba8_pixels)` for
/// window icon setup (`egui::IconData`) without pulling `image` into `noxa-cmd-client`.
#[must_use]
pub fn decode_png_rgba(png: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    Some((w, h, rgba.into_raw()))
}

/// Native Windows [`NativeCaptureBackend`] providing real monitor/window
/// discovery, foreground/window state queries, and GDI JPEG picker thumbnails.
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32NativeCaptureBackend;

impl Win32NativeCaptureBackend {
    /// Enumerates Windows monitors with device names, virtual-desktop rects,
    /// primary flags, and deterministic handle IDs.
    #[must_use]
    pub fn detailed_monitors(&self) -> Vec<Win32MonitorInfo> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::enumerate_monitors()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Vec::new()
        }
    }
}

impl NativeCaptureBackend for Win32NativeCaptureBackend {
    fn supported(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            crate::media::supported()
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    fn monitors(&self) -> Vec<MonitorTarget> {
        self.detailed_monitors()
            .into_iter()
            .map(|m| MonitorTarget {
                index: m.index,
                width: m.width(),
                height: m.height(),
                primary: m.primary,
            })
            .collect()
    }

    fn windows(&self) -> Vec<WindowTarget> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::enumerate_windows()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Vec::new()
        }
    }

    fn cameras(&self) -> Vec<Camera> {
        crate::default_camera_backend().cameras()
    }

    fn foreground_window(&self) -> u64 {
        #[cfg(target_os = "windows")]
        {
            win32_impl::foreground_window()
        }
        #[cfg(not(target_os = "windows"))]
        {
            0
        }
    }

    fn window_state(&self, hwnd: u64) -> (bool, bool) {
        #[cfg(target_os = "windows")]
        {
            win32_impl::window_state(hwnd)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = hwnd;
            (false, false)
        }
    }

    fn thumbnails(
        &self,
        sources: &[Source],
        max_w: i32,
        max_h: i32,
        budget: Duration,
    ) -> HashMap<Source, Vec<u8>> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::render_thumbnails(sources, max_w, max_h, budget)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (sources, max_w, max_h, budget);
            HashMap::new()
        }
    }

    fn start(
        &self,
        cfg: CaptureConfig,
        on_frame: Box<dyn Fn(CapturedFrame) + Send + Sync>,
    ) -> Result<Box<dyn NativeCaptureSession>, CaptureError> {
        #[cfg(target_os = "windows")]
        {
            crate::media::start(cfg, on_frame)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (cfg, on_frame);
            Err(CaptureError::Unsupported)
        }
    }

    fn start_audio(
        &self,
        mode: AudioMode,
        window: u64,
        on_packet: Box<dyn Fn(AudioPacket) + Send + Sync>,
    ) -> Result<Box<dyn NativeAudioSession>, CaptureError> {
        #[cfg(target_os = "windows")]
        {
            crate::media::start_audio(mode, window, on_packet)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (mode, window, on_packet);
            Err(CaptureError::AudioUnsupported)
        }
    }
}

/// The handle of a monitor that [`NativeCaptureBackend::monitors`] listed.
#[cfg(target_os = "windows")]
pub(crate) fn monitor_handle(index: i32) -> Option<u64> {
    let monitors = win32_impl::enumerate_monitors();
    Some(monitors.get(usize::try_from(index).ok()?)?.handle)
}

/// Whether a window still exists, and whether it is minimized.
#[cfg(target_os = "windows")]
pub(crate) fn window_state(hwnd: u64) -> (bool, bool) {
    win32_impl::window_state(hwnd)
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::mem;
    use std::path::Path;
    use std::ptr;
    use std::sync::{Condvar, Mutex, OnceLock, mpsc};
    use std::time::{Duration, Instant};

    use noxa_client::desktop::{Source, WindowTarget};
    use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
        CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GdiFlush,
        GetDC, GetMonitorInfoW, HALFTONE, HBITMAP, HDC, HGDIOBJ, HMONITOR,
        MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow, ReleaseDC,
        SRCCOPY, SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt,
    };
    use windows_sys::Win32::Storage::Xps::PrintWindow;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW,
        GetWindowRect, GetWindowThreadProcessId, InternalGetWindowText, IsHungAppWindow, IsIconic,
        IsWindow, IsWindowVisible, PW_RENDERFULLCONTENT, WS_EX_TOOLWINDOW,
    };

    use super::{
        THUMBNAIL_JPEG_QUALITY, Win32MonitorInfo, encode_bgra_thumbnail_jpeg, thumbnail_output_size,
    };
    use crate::system::{is_excluded_window_class, is_overlay_hwnd};

    const MAX_ENUM_WINDOWS: usize = 256;
    const MAX_THUMB_WINDOW_SIDE: i32 = 16_384;
    const MAX_THUMB_WORKERS: usize = 4;

    // --- Monitor enumeration ---

    #[allow(unsafe_code)]
    unsafe extern "system" fn enum_monitor_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> i32 {
        let out_ptr = lparam as *mut Vec<Win32MonitorInfo>;
        if out_ptr.is_null() {
            return 1;
        }
        // SAFETY: All-zero initialization of C ABI `MONITORINFOEXW` with `cbSize` set.
        let mut info: MONITORINFOEXW = unsafe { mem::zeroed() };
        info.monitorInfo.cbSize = mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: Derive the pointer from the full `MONITORINFOEXW` allocation
        // (not `&mut info.monitorInfo`) so `GetMonitorInfoW` has provenance over
        // both `monitorInfo` and `szDevice`.
        if unsafe { GetMonitorInfoW(hmonitor, (&raw mut info).cast::<MONITORINFO>()) } != 0 {
            let end = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let device_name = String::from_utf16_lossy(&info.szDevice[..end]);
            let r = info.monitorInfo.rcMonitor;
            // SAFETY: `out_ptr` is owned by the synchronous `EnumDisplayMonitors` caller.
            unsafe {
                let list = &mut *out_ptr;
                let index = list.len() as i32;
                list.push(Win32MonitorInfo {
                    index,
                    handle: hmonitor as usize as u64,
                    device_name,
                    left: r.left,
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                    primary: (info.monitorInfo.dwFlags & 1) != 0,
                });
            }
        }
        1
    }

    #[allow(unsafe_code)]
    pub(super) fn enumerate_monitors() -> Vec<Win32MonitorInfo> {
        let mut monitors: Vec<Win32MonitorInfo> = Vec::new();
        // SAFETY: `EnumDisplayMonitors` invokes `enum_monitor_proc` synchronously.
        unsafe {
            EnumDisplayMonitors(
                ptr::null_mut(),
                ptr::null(),
                Some(enum_monitor_proc),
                (&mut monitors as *mut Vec<Win32MonitorInfo>) as LPARAM,
            );
        }
        monitors
    }

    // --- Window enumeration (deadlock-free via InternalGetWindowText) ---

    struct EnumWindowsContext {
        self_pid: u32,
        out: Vec<WindowTarget>,
    }

    #[allow(unsafe_code)]
    fn process_exe_basename(pid: u32) -> String {
        if pid == 0 {
            return String::new();
        }
        // SAFETY: Opens target process strictly for querying its image path.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return String::new();
        }
        let mut buf = vec![0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` has capacity `len` UTF-16 code units.
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
        // SAFETY: Always close the opened process handle.
        unsafe {
            CloseHandle(handle);
        }
        if ok == 0 || len == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
        Path::new(&full)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_owned()
    }

    #[allow(unsafe_code)]
    fn covers_monitor(hwnd: HWND, rect: RECT) -> bool {
        // SAFETY: Queries monitor nearest to `hwnd`.
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if monitor.is_null() {
            return false;
        }
        // SAFETY: Zero-initialized `MONITORINFO` with `cbSize` set.
        let mut info: MONITORINFO = unsafe { mem::zeroed() };
        info.cbSize = mem::size_of::<MONITORINFO>() as u32;
        // SAFETY: `GetMonitorInfoW` fills `info` synchronously.
        if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
            return false;
        }
        let m = info.rcMonitor;
        rect.left <= m.left && rect.top <= m.top && rect.right >= m.right && rect.bottom >= m.bottom
    }

    #[allow(unsafe_code)]
    unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> i32 {
        let ctx_ptr = lparam as *mut EnumWindowsContext;
        if ctx_ptr.is_null() {
            return 1;
        }
        // SAFETY: `ctx_ptr` is owned by the synchronous `EnumWindows` caller.
        let ctx = unsafe { &mut *ctx_ptr };
        if ctx.out.len() >= MAX_ENUM_WINDOWS {
            return 0;
        }
        // SAFETY: Standard read-only Win32 window queries.
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        // SAFETY: `GetWindowLongPtrW` reads extended style without sending messages.
        let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        if (ex_style & WS_EX_TOOLWINDOW) != 0 {
            return 1;
        }
        let mut cloaked: u32 = 0;
        // SAFETY: Queries DWM cloaked status (suspended UWP / other virtual desktops).
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED as u32,
                (&mut cloaked as *mut u32).cast::<c_void>(),
                mem::size_of::<u32>() as u32,
            )
        };
        if hr == 0 && cloaked != 0 {
            return 1;
        }
        let mut pid: u32 = 0;
        // SAFETY: Retrieves owning process ID without cross-thread send.
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if pid == ctx.self_pid || is_overlay_hwnd(hwnd as usize) {
            return 1;
        }
        let mut class_buf = [0u16; 128];
        // SAFETY: `GetClassNameW` reads kernel class table without sending messages.
        let class_len =
            unsafe { GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32) };
        if class_len > 0 {
            let class_name =
                String::from_utf16_lossy(&class_buf[..(class_len as usize).min(class_buf.len())]);
            if is_excluded_window_class(&class_name) {
                return 1;
            }
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: Reads window rectangle.
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0
            || rect.right <= rect.left
            || rect.bottom <= rect.top
        {
            return 1;
        }
        let mut title_buf = [0u16; 256];
        // SAFETY: `InternalGetWindowText` copies the caption directly from kernel
        // state without sending `WM_GETTEXT` (immune to hung-window deadlocks).
        let title_len =
            unsafe { InternalGetWindowText(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32) };
        if title_len <= 0 {
            return 1;
        }
        let title =
            String::from_utf16_lossy(&title_buf[..(title_len as usize).min(title_buf.len())]);
        let exe = process_exe_basename(pid);
        let fullscreen = !exe.eq_ignore_ascii_case("explorer.exe") && covers_monitor(hwnd, rect);
        ctx.out.push(WindowTarget {
            handle: hwnd as usize as u64,
            title,
            exe,
            fullscreen,
        });
        1
    }

    #[allow(unsafe_code)]
    pub(super) fn enumerate_windows() -> Vec<WindowTarget> {
        // SAFETY: `GetCurrentProcessId` has no preconditions.
        let self_pid = unsafe { GetCurrentProcessId() };
        let mut ctx = EnumWindowsContext {
            self_pid,
            out: Vec::new(),
        };
        // SAFETY: `EnumWindows` invokes `enum_windows_proc` synchronously.
        unsafe {
            EnumWindows(
                Some(enum_windows_proc),
                (&mut ctx as *mut EnumWindowsContext) as LPARAM,
            );
        }
        ctx.out
    }

    #[allow(unsafe_code)]
    pub(super) fn foreground_window() -> u64 {
        // SAFETY: `GetForegroundWindow` returns the current foreground HWND or null.
        unsafe { GetForegroundWindow() as usize as u64 }
    }

    #[allow(unsafe_code)]
    pub(super) fn window_state(hwnd: u64) -> (bool, bool) {
        if hwnd == 0 {
            return (false, false);
        }
        let Ok(raw) = usize::try_from(hwnd) else {
            return (false, false);
        };
        let h = raw as HWND;
        // SAFETY: `IsWindow` and `IsIconic` safely validate arbitrary HWNDs.
        unsafe { (IsWindow(h) != 0, IsIconic(h) != 0) }
    }

    // --- RAII GDI guards for leak-free thumbnail capture ---

    struct ScreenDcGuard(HDC);
    impl Drop for ScreenDcGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Releases screen DC acquired via `GetDC(null)`.
                unsafe {
                    ReleaseDC(ptr::null_mut(), self.0);
                }
            }
        }
    }

    struct MemDcGuard(HDC);
    impl Drop for MemDcGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Deletes memory DC created via `CreateCompatibleDC`.
                unsafe {
                    DeleteDC(self.0);
                }
            }
        }
    }

    struct BitmapGuard(HBITMAP);
    impl Drop for BitmapGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Deletes bitmap created via `CreateCompatibleBitmap` or `CreateDIBSection`.
                unsafe {
                    DeleteObject(self.0.cast());
                }
            }
        }
    }

    const HGDI_ERROR_OBJ: HGDIOBJ = usize::MAX as HGDIOBJ;

    #[inline]
    fn is_invalid_gdi_obj(obj: HGDIOBJ) -> bool {
        obj.is_null() || obj == HGDI_ERROR_OBJ
    }

    struct SelectedObjectGuard {
        dc: HDC,
        previous: HGDIOBJ,
    }
    impl Drop for SelectedObjectGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            if !self.dc.is_null() && !is_invalid_gdi_obj(self.previous) {
                // SAFETY: Restores previous GDI object before bitmap/DC deletion.
                unsafe {
                    SelectObject(self.dc, self.previous);
                }
            }
        }
    }

    #[allow(unsafe_code)]
    fn stretch_dc_to_jpeg(
        src_dc: HDC,
        src_rect: RECT,
        out_w: i32,
        out_h: i32,
    ) -> Result<Vec<u8>, String> {
        if out_w <= 0 || out_h <= 0 {
            return Err("thumbnail output size is empty".to_owned());
        }
        let src_w = src_rect.right.saturating_sub(src_rect.left);
        let src_h = src_rect.bottom.saturating_sub(src_rect.top);
        if src_w <= 0 || src_h <= 0 {
            return Err("thumbnail source rect is empty".to_owned());
        }

        // SAFETY: Zero-initialized top-down (`-out_h`) 32-bit BI_RGB `BITMAPINFO`.
        let mut info: BITMAPINFO = unsafe { mem::zeroed() };
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: out_w,
            biHeight: -out_h,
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
        // SAFETY: Allocates a `out_w * out_h * 4` byte DIB section owned by `_dib`.
        let dib = unsafe {
            CreateDIBSection(src_dc, &info, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0)
        };
        if dib.is_null() || bits.is_null() {
            if !dib.is_null() {
                unsafe {
                    DeleteObject(dib.cast());
                }
            }
            return Err("CreateDIBSection failed".to_owned());
        }
        let _dib = BitmapGuard(dib);

        // SAFETY: Creates memory DC compatible with `src_dc`.
        let mem_dc = unsafe { CreateCompatibleDC(src_dc) };
        if mem_dc.is_null() {
            return Err("CreateCompatibleDC failed".to_owned());
        }
        let _mem_dc = MemDcGuard(mem_dc);

        // SAFETY: Selects `dib` into `mem_dc`; `_sel` restores before `_mem_dc`/`_dib` drop.
        let prev = unsafe { SelectObject(mem_dc, dib.cast()) };
        if is_invalid_gdi_obj(prev) {
            return Err("SelectObject(DIB) failed".to_owned());
        }
        let _sel = SelectedObjectGuard {
            dc: mem_dc,
            previous: prev,
        };

        // SAFETY: Configures HALFTONE filtering and copies/scales pixels into `dib`.
        let ok = unsafe {
            SetStretchBltMode(mem_dc, HALFTONE);
            SetBrushOrgEx(mem_dc, 0, 0, ptr::null_mut());
            if src_w == out_w && src_h == out_h {
                BitBlt(
                    mem_dc,
                    0,
                    0,
                    out_w,
                    out_h,
                    src_dc,
                    src_rect.left,
                    src_rect.top,
                    SRCCOPY,
                )
            } else {
                StretchBlt(
                    mem_dc,
                    0,
                    0,
                    out_w,
                    out_h,
                    src_dc,
                    src_rect.left,
                    src_rect.top,
                    src_w,
                    src_h,
                    SRCCOPY,
                )
            }
        };
        if ok == 0 {
            return Err("StretchBlt/BitBlt failed".to_owned());
        }
        // SAFETY: Flush GDI batch before reading DIB memory directly.
        unsafe {
            GdiFlush();
        }

        let byte_len = (out_w as usize)
            .checked_mul(out_h as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "DIB byte length overflow".to_owned())?;
        // SAFETY: `bits` is valid for `byte_len` bytes while `_dib` is alive.
        let pixels = unsafe { std::slice::from_raw_parts(bits.cast::<u8>(), byte_len) };
        encode_bgra_thumbnail_jpeg(pixels, out_w as u32, out_h as u32, THUMBNAIL_JPEG_QUALITY)
    }

    #[allow(unsafe_code)]
    fn capture_single_thumbnail(src: &Source, max_w: i32, max_h: i32) -> Result<Vec<u8>, String> {
        if src.window != 0 {
            let (alive, minimized) = window_state(src.window);
            let Ok(raw) = usize::try_from(src.window) else {
                return Err("invalid HWND".to_owned());
            };
            let hwnd = raw as HWND;
            // SAFETY: `IsHungAppWindow` safely checks whether `hwnd` is unresponsive.
            let hung = unsafe { IsHungAppWindow(hwnd) } != 0;
            if !alive || minimized || hung {
                return Err("window not drawable".to_owned());
            }
            let mut r = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            // SAFETY: Queries window screen bounds.
            if unsafe { GetWindowRect(hwnd, &mut r) } == 0 {
                return Err("GetWindowRect failed".to_owned());
            }
            let w = r.right.saturating_sub(r.left);
            let h = r.bottom.saturating_sub(r.top);
            if w <= 0 || h <= 0 || w > MAX_THUMB_WINDOW_SIDE || h > MAX_THUMB_WINDOW_SIDE {
                return Err("window has no drawable area".to_owned());
            }
            let (out_w, out_h) = thumbnail_output_size(w, h, max_w, max_h);
            if out_w <= 0 || out_h <= 0 {
                return Err("thumbnail output dimensions too small".to_owned());
            }

            // SAFETY: Acquires virtual desktop DC; released by `_screen`.
            let screen = unsafe { GetDC(ptr::null_mut()) };
            if screen.is_null() {
                return Err("GetDC(null) failed".to_owned());
            }
            let _screen = ScreenDcGuard(screen);

            // SAFETY: Allocates compatible memory DC + bitmap for `PrintWindow`/`BitBlt`.
            let mem_dc = unsafe { CreateCompatibleDC(screen) };
            if mem_dc.is_null() {
                return Err("CreateCompatibleDC failed".to_owned());
            }
            let _mem_dc = MemDcGuard(mem_dc);

            // SAFETY: Allocates `w x h` compatible bitmap owned by `_bmp`.
            let bmp = unsafe { CreateCompatibleBitmap(screen, w, h) };
            if bmp.is_null() {
                return Err("CreateCompatibleBitmap failed".to_owned());
            }
            let _bmp = BitmapGuard(bmp);

            // SAFETY: Selects `bmp` into `mem_dc`; `_sel` restores before drop.
            let prev = unsafe { SelectObject(mem_dc, bmp.cast()) };
            if is_invalid_gdi_obj(prev) {
                return Err("SelectObject(window bitmap) failed".to_owned());
            }
            let _sel = SelectedObjectGuard {
                dc: mem_dc,
                previous: prev,
            };

            // Fail closed on `PrintWindow` failure: never fall back to screen
            // `BitBlt`, which could capture occluding or
            // `WDA_EXCLUDEFROMCAPTURE`-protected windows and mislabel them.
            // SAFETY: `mem_dc` has a valid `w x h` bitmap selected.
            let printed = unsafe { PrintWindow(hwnd, mem_dc, PW_RENDERFULLCONTENT) };
            if printed == 0 {
                return Err("PrintWindow failed".to_owned());
            }
            let local_rect = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            stretch_dc_to_jpeg(mem_dc, local_rect, out_w, out_h)
        } else {
            let monitors = enumerate_monitors();
            let idx = usize::try_from(src.monitor).map_err(|_| "no such monitor".to_owned())?;
            let mon = monitors
                .get(idx)
                .ok_or_else(|| "no such monitor".to_owned())?;
            let r = RECT {
                left: mon.left,
                top: mon.top,
                right: mon.right,
                bottom: mon.bottom,
            };
            let (out_w, out_h) = thumbnail_output_size(mon.width(), mon.height(), max_w, max_h);
            if out_w <= 0 || out_h <= 0 {
                return Err("thumbnail output dimensions too small".to_owned());
            }
            // SAFETY: Acquires virtual screen DC; released by `_screen`.
            let screen = unsafe { GetDC(ptr::null_mut()) };
            if screen.is_null() {
                return Err("GetDC(null) failed".to_owned());
            }
            let _screen = ScreenDcGuard(screen);
            stretch_dc_to_jpeg(screen, r, out_w, out_h)
        }
    }

    // Process-wide semaphore bounding concurrent GDI thumbnail worker threads
    // (mirroring Go's `thumbSlots = make(chan struct{}, 4)`).
    struct ThumbSemaphore {
        in_use: Mutex<usize>,
        cvar: Condvar,
    }

    impl ThumbSemaphore {
        fn global() -> &'static Self {
            static SEM: OnceLock<ThumbSemaphore> = OnceLock::new();
            SEM.get_or_init(|| ThumbSemaphore {
                in_use: Mutex::new(0),
                cvar: Condvar::new(),
            })
        }

        fn try_acquire_until(&self, deadline: Instant) -> Option<ThumbSlotGuard> {
            let mut count = self.in_use.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if *count < MAX_THUMB_WORKERS {
                    *count += 1;
                    return Some(ThumbSlotGuard);
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return None;
                }
                let (next, _) = self
                    .cvar
                    .wait_timeout(count, rem)
                    .unwrap_or_else(|e| e.into_inner());
                count = next;
            }
        }

        fn release(&self) {
            let mut count = self.in_use.lock().unwrap_or_else(|e| e.into_inner());
            *count = count.saturating_sub(1);
            self.cvar.notify_one();
        }
    }

    struct ThumbSlotGuard;
    impl Drop for ThumbSlotGuard {
        fn drop(&mut self) {
            ThumbSemaphore::global().release();
        }
    }

    pub(super) fn render_thumbnails(
        sources: &[Source],
        max_w: i32,
        max_h: i32,
        budget: Duration,
    ) -> HashMap<Source, Vec<u8>> {
        if sources.is_empty() || budget.is_zero() {
            return HashMap::new();
        }
        let now = Instant::now();
        let deadline = now
            .checked_add(budget)
            .or_else(|| now.checked_add(Duration::from_secs(3600)))
            .unwrap_or(now);
        let (tx, rx) = mpsc::channel::<(Source, Option<Vec<u8>>)>();
        let mut launched = 0usize;
        let mut received = 0usize;
        let mut out = HashMap::with_capacity(sources.len());

        let drain_ready = |rx: &mpsc::Receiver<(Source, Option<Vec<u8>>)>,
                           out: &mut HashMap<Source, Vec<u8>>,
                           received: &mut usize| {
            while let Ok((src, maybe_jpg)) = rx.try_recv() {
                *received += 1;
                if let Some(jpg) = maybe_jpg
                    && !jpg.is_empty()
                {
                    out.insert(src, jpg);
                }
            }
        };

        for src in sources {
            drain_ready(&rx, &mut out, &mut received);
            let Some(slot) = ThumbSemaphore::global().try_acquire_until(deadline) else {
                break;
            };
            let src_cloned = src.clone();
            let tx_cloned = tx.clone();
            let spawn_res = std::thread::Builder::new()
                .name("noxa-win32-thumb".to_owned())
                .spawn(move || {
                    let _slot = slot;
                    let jpg = capture_single_thumbnail(&src_cloned, max_w, max_h).ok();
                    let _ = tx_cloned.send((src_cloned, jpg));
                });
            if spawn_res.is_ok() {
                launched += 1;
            }
        }
        drop(tx);

        while received < launched {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            match rx.recv_timeout(rem) {
                Ok((src, Some(jpg))) if !jpg.is_empty() => {
                    received += 1;
                    out.insert(src, jpg);
                }
                Ok(_) => {
                    received += 1;
                }
                Err(_) => break,
            }
        }
        drain_ready(&rx, &mut out, &mut received);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_decode_refuses_large_and_broken_pictures_and_shrinks_the_rest() {
        let jpeg = encode_bgra_thumbnail_jpeg(&vec![90u8; 200 * 100 * 4], 200, 100, 80)
            .expect("jpeg fixture");
        let (w, h, rgba) = decode_bounded_image_rgba(&jpeg, 200, 200).expect("fits");
        assert_eq!((w, h, rgba.len()), (200, 100, 200 * 100 * 4));
        let (w, h, rgba) = decode_bounded_image_rgba(&jpeg, 200, 50).expect("shrunk");
        assert_eq!((w, h, rgba.len()), (50, 25, 50 * 25 * 4));
        assert!(decode_bounded_image_rgba(&jpeg, 199, 50).is_none());
        assert!(decode_bounded_image_rgba(&jpeg[..40], 200, 50).is_none());
        assert!(decode_bounded_image_rgba(b"<svg/>", 200, 50).is_none());
    }

    #[test]
    fn thumbnail_aspect_ratio_scaling_is_even_and_never_upscales() {
        assert_eq!(thumbnail_output_size(1920, 1080, 320, 180), (320, 180));
        assert_eq!(thumbnail_output_size(1920, 1080, 300, 300), (300, 168));
        assert_eq!(thumbnail_output_size(100, 50, 320, 180), (100, 50));
        assert_eq!(thumbnail_output_size(0, 100, 320, 180), (0, 0));
        assert_eq!(thumbnail_output_size(1920, 1080, 1, 1), (0, 0));
    }

    #[test]
    fn bgra_to_rgba_converts_top_down_and_bottom_up_and_forces_alpha() {
        // 2x2 BGRA: row 0 = [B=1,G=2,R=3,A=0], [B=4,G=5,R=6,A=10];
        //           row 1 = [B=7,G=8,R=9,A=20], [B=10,G=11,R=12,A=30]
        let src = [
            1u8, 2, 3, 0, 4, 5, 6, 10, // row 0
            7, 8, 9, 20, 10, 11, 12, 30, // row 1
        ];
        let top_down = bgra_to_rgba(&src, 2, 2, 8).expect("top-down BGRA->RGBA");
        assert_eq!(
            top_down,
            vec![
                3, 2, 1, 255, 6, 5, 4, 255, // row 0
                9, 8, 7, 255, 12, 11, 10, 255, // row 1
            ]
        );

        let bottom_up = bgra_to_rgba(&src, 2, 2, -8).expect("bottom-up BGRA->RGBA");
        assert_eq!(
            bottom_up,
            vec![
                9, 8, 7, 255, 12, 11, 10, 255, // former row 1
                3, 2, 1, 255, 6, 5, 4, 255, // former row 0
            ]
        );

        assert!(bgra_to_rgba(&src[..8], 2, 2, 8).is_none());
        assert!(bgra_to_rgba(&src, 0, 2, 8).is_none());
    }

    #[test]
    fn encode_bgra_thumbnail_jpeg_produces_valid_jpeg() {
        // 4x4 solid blue-ish BGRA image
        let mut bgra = Vec::with_capacity(4 * 4 * 4);
        for _ in 0..16 {
            bgra.extend_from_slice(&[200u8, 120, 40, 255]);
        }
        let jpg = encode_bgra_thumbnail_jpeg(&bgra, 4, 4, THUMBNAIL_JPEG_QUALITY)
            .expect("encode JPEG thumbnail");
        assert!(
            jpg.starts_with(&[0xFF, 0xD8, 0xFF]),
            "JPEG SOI marker missing"
        );
        assert!(jpg.ends_with(&[0xFF, 0xD9]), "JPEG EOI marker missing");

        assert!(encode_bgra_thumbnail_jpeg(&bgra[..10], 4, 4, 70).is_err());
        assert!(encode_bgra_thumbnail_jpeg(&bgra, 0, 4, 70).is_err());
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn capture_is_refused_elsewhere() {
        let backend = Win32NativeCaptureBackend;
        assert!(!backend.supported());
        assert_eq!(
            backend
                .start(CaptureConfig::default(), Box::new(|_| {}))
                .err(),
            Some(CaptureError::Unsupported)
        );
        assert_eq!(
            backend
                .start_audio(AudioMode::System, 0, Box::new(|_| {}))
                .err(),
            Some(CaptureError::AudioUnsupported)
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn win32_native_capture_discovery_and_thumbnails_smoke() {
        let backend = Win32NativeCaptureBackend;
        assert!(backend.supported());

        let monitors = backend.monitors();
        let detailed = backend.detailed_monitors();
        assert_eq!(monitors.len(), detailed.len());
        for m in &monitors {
            assert!(m.width > 0 && m.height > 0);
        }

        let _windows = backend.windows();
        let _fg = backend.foreground_window();
        assert_eq!(backend.window_state(0), (false, false));

        if !monitors.is_empty() {
            let src = Source {
                monitor: 0,
                window: 0,
                region: None,
                studio: false,
            };
            let thumbs =
                backend.thumbnails(std::slice::from_ref(&src), 320, 180, Duration::from_secs(2));
            if let Some(jpg) = thumbs.get(&src) {
                assert!(jpg.starts_with(&[0xFF, 0xD8, 0xFF]));
            }
        }
    }
}
