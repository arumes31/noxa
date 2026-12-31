//! State badge on the taskbar button (port of `client/taskbar_overlay_windows.go`).

use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

use noxa_client::desktop::{
    TaskbarOverlayQueue, TaskbarOverlayState, TrayIconState, encode_rgba_png, taskbar_clamp_metric,
    tray_overlay_image,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Shell::{ITaskbarList3, TaskbarList};
use windows::Win32::UI::WindowsAndMessaging::HICON;
use windows::core::HSTRING;
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CWPSTRUCT, CallNextHookEx, GetSystemMetrics, GetWindowThreadProcessId, HHOOK,
    RegisterWindowMessageW, SM_CXSMICON, SetWindowsHookExW, UnhookWindowsHookEx, WH_CALLWNDPROC,
    WM_NCDESTROY,
};

/// A hook procedure has no context of its own, so there is one per process.
struct Shared {
    queue: TaskbarOverlayQueue,
    wake: SyncSender<()>,
    /// The watched window.
    target: AtomicUsize,
    /// `TaskbarButtonCreated`: a new button has lost its badge.
    created: u32,
}

static SHARED: OnceLock<Result<Shared, String>> = OnceLock::new();

/// Shows `state` on the taskbar button of `hwnd`, a window of this process.
pub(crate) fn publish(hwnd: usize, state: TrayIconState) -> Result<(), String> {
    let shared = SHARED.get_or_init(start).as_ref().map_err(Clone::clone)?;
    if shared.queue.publish(hwnd, state) {
        let _ = shared.wake.try_send(());
    }
    Ok(())
}

fn start() -> Result<Shared, String> {
    let name: Vec<u16> = "TaskbarButtonCreated\0".encode_utf16().collect();
    // SAFETY: `name` is NUL-terminated and outlives the call.
    #[allow(unsafe_code)]
    let created = unsafe { RegisterWindowMessageW(name.as_ptr()) };
    if created == 0 {
        return Err("taskbar message unavailable".to_owned());
    }
    // One waiting wake-up is enough: the queue keeps only the newest state.
    let (wake, woken) = sync_channel(1);
    std::thread::Builder::new()
        .name("noxa-taskbar".to_owned())
        .spawn(move || run(&woken))
        .map_err(|e| format!("start taskbar thread: {e}"))?;
    Ok(Shared {
        queue: TaskbarOverlayQueue::new(),
        wake,
        target: AtomicUsize::new(0),
        created,
    })
}

fn shared() -> Option<&'static Shared> {
    SHARED.get()?.as_ref().ok()
}

fn describe(state: TrayIconState) -> &'static str {
    match state {
        TrayIconState::Idle => "In a channel, microphone on",
        TrayIconState::Talking => "Talking",
        TrayIconState::MicMuted => "Microphone muted",
        TrayIconState::Deafened => "Audio muted",
        TrayIconState::BothMuted => "Microphone and audio muted",
        TrayIconState::TalkingDeafened => "Talking; audio muted",
        TrayIconState::Disconnected => "Not connected",
        TrayIconState::NoChannel => "Connected, not in a channel",
    }
}

/// Watches the messages of our own window only; input is not touched.
#[allow(unsafe_code)]
unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0
        && lparam != 0
        && let Some(shared) = shared()
    {
        // SAFETY: Windows lends a valid `CWPSTRUCT` for the time of this call.
        let message = unsafe { &*(lparam as *const CWPSTRUCT) };
        let hwnd = message.hwnd as usize;
        if hwnd == shared.target.load(Ordering::Acquire)
            && (message.message == shared.created || message.message == WM_NCDESTROY)
            && shared
                .queue
                .window_event(hwnd, message.message == WM_NCDESTROY)
        {
            let _ = shared.wake.try_send(());
        }
    }
    // SAFETY: Passes the unchanged arguments on, as every hook must.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

/// Thread of `hwnd`, or `None` when the window is not ours or gone.
#[allow(unsafe_code)]
fn window_thread(hwnd: usize) -> Option<u32> {
    let mut process = 0;
    // SAFETY: Any window handle is accepted, and `process` is a live local.
    let thread = unsafe { GetWindowThreadProcessId(hwnd as _, &mut process) };
    (thread != 0 && process == std::process::id()).then_some(thread)
}

#[derive(Default)]
struct Badge {
    hook: Option<(HHOOK, usize)>,
    list: Option<ITaskbarList3>,
    icons: HashMap<TrayIconState, usize>,
}

impl Badge {
    #[allow(unsafe_code)]
    fn watch(&mut self, shared: &Shared, hwnd: usize) -> Result<(), String> {
        if self.hook.is_some_and(|(_, watched)| watched == hwnd) {
            return Ok(());
        }
        shared.target.store(0, Ordering::Release);
        if let Some((old, _)) = self.hook.take() {
            // SAFETY: This thread set the hook and removes it once.
            unsafe { UnhookWindowsHookEx(old) };
        }
        if hwnd == 0 {
            return Ok(());
        }
        let thread = window_thread(hwnd).ok_or("the window is gone")?;
        // SAFETY: A hook for one thread of this process; `hook` is static code.
        let handle =
            unsafe { SetWindowsHookExW(WH_CALLWNDPROC, Some(hook), std::ptr::null_mut(), thread) };
        if handle.is_null() {
            return Err(format!(
                "SetWindowsHookExW: {}",
                std::io::Error::last_os_error()
            ));
        }
        self.hook = Some((handle, hwnd));
        shared.target.store(hwnd, Ordering::Release);
        Ok(())
    }

    #[allow(unsafe_code)]
    fn icon(&mut self, state: TrayIconState) -> Result<HICON, String> {
        if let Some(&icon) = self.icons.get(&state) {
            return Ok(HICON(icon as _));
        }
        // SAFETY: `GetSystemMetrics` is a read-only system query.
        let raw = unsafe { GetSystemMetrics(SM_CXSMICON) };
        let size = taskbar_clamp_metric(usize::try_from(raw).unwrap_or(0), 16);
        let png = encode_rgba_png(&tray_overlay_image(state, size)).ok_or("no badge picture")?;
        let icon = crate::system::icon_from_png(&png, size)? as usize;
        self.icons.insert(state, icon);
        Ok(HICON(icon as _))
    }

    #[allow(unsafe_code)]
    fn apply(&mut self, shared: &Shared, next: TaskbarOverlayState) -> Result<(), String> {
        self.watch(shared, next.hwnd)?;
        if next.hwnd == 0 {
            self.list = None;
            return Ok(());
        }
        let icon = self.icon(next.mode)?;
        let list = match &self.list {
            Some(list) => list.clone(),
            None => {
                // SAFETY: COM is initialized on this thread and the class
                // matches the interface.
                let list: ITaskbarList3 =
                    unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER) }
                        .map_err(|e| e.message())?;
                // SAFETY: `list` is live.
                unsafe { list.HrInit() }.map_err(|e| e.message())?;
                self.list.insert(list).clone()
            }
        };
        // Starting COM can take long; the window or the state may have changed.
        if shared.queue.desired() != Some(next) || window_thread(next.hwnd).is_none() {
            return Ok(());
        }
        let text = HSTRING::from(describe(next.mode));
        // SAFETY: The window is ours, and icon and text outlive the call.
        unsafe { list.SetOverlayIcon(HWND(next.hwnd as _), icon, &text) }.map_err(|e| {
            self.list = None;
            e.message()
        })
    }
}

fn run(woken: &Receiver<()>) {
    // SAFETY: Plain per-thread initialization; the thread lives as long as the
    // process, so nothing has to undo it.
    #[allow(unsafe_code)]
    let started = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if started.is_err() {
        tracing::warn!("taskbar badge: COM is unavailable");
        return;
    }
    let mut badge = Badge::default();
    while woken.recv().is_ok() {
        let Some(shared) = shared() else {
            continue;
        };
        if let Some(next) = shared.queue.take_next()
            && let Err(error) = badge.apply(shared, next)
        {
            tracing::warn!(%error, "taskbar badge");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, SendMessageW, WS_OVERLAPPEDWINDOW,
    };

    use super::*;

    fn wait_for(what: &str, done: impl Fn(&Shared) -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !done(shared().unwrap()) {
            assert!(Instant::now() < until, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn a_new_taskbar_button_gets_the_badge_again() {
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        // SAFETY: A hidden window of a system class, owned by this thread.
        let window = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                10,
                10,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!window.is_null());
        let hwnd = window as usize;
        publish(hwnd, TrayIconState::MicMuted).unwrap();
        wait_for("the window is watched", |s| {
            s.target.load(Ordering::Acquire) == hwnd
        });
        let before = shared().unwrap().queue.desired().unwrap();
        // SAFETY: The window belongs to this thread and is destroyed once.
        unsafe { SendMessageW(window, shared().unwrap().created, 0, 0) };
        let after = shared().unwrap().queue.desired().unwrap();
        assert_eq!(after.generation, before.generation + 1);
        assert_eq!((after.hwnd, after.mode), (hwnd, TrayIconState::MicMuted));
        // SAFETY: See above.
        unsafe { DestroyWindow(window) };
        wait_for("a closed window is let go", |s| {
            s.target.load(Ordering::Acquire) == 0
        });
    }

    #[test]
    fn every_state_has_a_badge() {
        let mut badge = Badge::default();
        for state in TrayIconState::ALL {
            assert!(!badge.icon(state).unwrap().is_invalid());
        }
    }
}
