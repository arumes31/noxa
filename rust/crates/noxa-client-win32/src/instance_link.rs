//! Single-instance link shared with the old Go client: Wails' named mutex plus
//! a message-only window that receives the arguments of later launches as
//! `WM_COPYDATA` (port of `client/single_instance_windows.go`).
//!
//! Speaking the same protocol keeps a Go client and a Rust client from writing
//! the same data at the same time, whichever of them started first.

use std::sync::Arc;

use noxa_client::desktop::SecondInstanceData;

/// Receives the arguments of a later launch. Runs on the link's own thread and
/// must not block: the later process waits for it.
pub type SecondInstanceCallback = Arc<dyn Fn(SecondInstanceData) + Send + Sync>;

/// Held single-instance claim; dropping it lets another process become first.
pub struct InstanceLink {
    #[cfg(target_os = "windows")]
    _inner: win32_impl::Link,
}

impl InstanceLink {
    /// Claims `unique_id`, or returns `Ok(None)` while another process holds it.
    /// Always succeeds on platforms without the Go client's lock.
    pub fn try_acquire(
        unique_id: &str,
        on_second_instance: SecondInstanceCallback,
    ) -> Result<Option<Self>, String> {
        #[cfg(target_os = "windows")]
        {
            Ok(
                win32_impl::Link::try_acquire(unique_id, on_second_instance)?
                    .map(|inner| Self { _inner: inner }),
            )
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (unique_id, on_second_instance);
            Ok(Some(Self {}))
        }
    }

    /// Forwards launch arguments to the process holding `unique_id` and reports
    /// whether it took them.
    #[must_use]
    pub fn notify_first(unique_id: &str, data: &SecondInstanceData) -> bool {
        #[cfg(target_os = "windows")]
        {
            win32_impl::notify_first(unique_id, data)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (unique_id, data);
            false
        }
    }
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::io;
    use std::ptr;
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::Duration;

    use noxa_client::desktop::{
        SINGLE_INSTANCE_COPY_KIND, SINGLE_INSTANCE_COPY_MAX, SecondInstanceData,
        WAILS_INSTANCE_PREFIX, parse_second_instance_copy,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, WPARAM,
    };
    use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        FindWindowExW, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, GetWindowThreadProcessId,
        HWND_MESSAGE, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SMTO_ABORTIFHUNG,
        SendMessageTimeoutW, SetWindowLongPtrW, WM_CLOSE, WM_COPYDATA, WM_DESTROY, WNDCLASSEXW,
    };

    use super::SecondInstanceCallback;
    use crate::system::to_wide_nul;

    struct Mutex(HANDLE);

    // SAFETY: A kernel handle may be used and closed from any thread; this type
    // never waits on the mutex, so thread ownership does not matter.
    #[allow(unsafe_code)]
    unsafe impl Send for Mutex {}
    // SAFETY: See above; there is no shared access besides closing on drop.
    #[allow(unsafe_code)]
    unsafe impl Sync for Mutex {}

    impl Drop for Mutex {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: The handle was returned by `CreateMutexW` and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub(super) struct Link {
        hwnd: usize,
        thread: Option<JoinHandle<()>>,
        _mutex: Mutex,
    }

    impl Drop for Link {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: Posting to a window handle has no memory requirements; the
            // window belongs to our thread, which ends on `WM_CLOSE`.
            let posted = unsafe { PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0) } != 0;
            if posted && let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn mutex_name(unique_id: &str) -> Vec<u16> {
        to_wide_nul(&format!("{WAILS_INSTANCE_PREFIX}{unique_id}sim"))
    }

    fn window_names(unique_id: &str) -> (Vec<u16>, Vec<u16>) {
        let id = format!("{WAILS_INSTANCE_PREFIX}{unique_id}");
        (
            to_wide_nul(&format!("{id}-sic")),
            to_wide_nul(&format!("{id}-siw")),
        )
    }

    impl Link {
        #[allow(unsafe_code)]
        pub(super) fn try_acquire(
            unique_id: &str,
            callback: SecondInstanceCallback,
        ) -> Result<Option<Self>, String> {
            let name = mutex_name(unique_id);
            // SAFETY: `name` is NUL-terminated and outlives the call. The last
            // error is read directly afterwards on the same thread.
            let (handle, error) =
                unsafe { (CreateMutexW(ptr::null(), 0, name.as_ptr()), GetLastError()) };
            if handle.is_null() {
                return Err(format!(
                    "create single-instance mutex: {}",
                    io::Error::from_raw_os_error(error as i32)
                ));
            }
            // Also when it exists already: an open handle would keep the name
            // alive after its owner exits, with no window to forward to.
            let mutex = Mutex(handle);
            if error == ERROR_ALREADY_EXISTS {
                return Ok(None);
            }
            let (class, window) = window_names(unique_id);
            let (tx, rx) = mpsc::sync_channel(1);
            let thread = std::thread::Builder::new()
                .name("noxa-win32-instance".to_owned())
                .spawn(move || run_window(&class, &window, callback, &tx))
                .map_err(|e| format!("spawn single-instance window thread: {e}"))?;
            let hwnd = rx
                .recv()
                .map_err(|_| "single-instance window thread stopped".to_owned())??;
            Ok(Some(Self {
                hwnd,
                thread: Some(thread),
                _mutex: mutex,
            }))
        }
    }

    #[allow(unsafe_code)]
    fn run_window(
        class: &[u16],
        window: &[u16],
        callback: SecondInstanceCallback,
        created: &mpsc::SyncSender<Result<usize, String>>,
    ) {
        // SAFETY: All names are NUL-terminated and outlive the calls. The boxed
        // callback is owned by the window until the loop below has ended.
        unsafe {
            let instance = GetModuleHandleW(ptr::null());
            let class_info = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            // Fails harmlessly when an earlier link of this process registered it.
            RegisterClassExW(&class_info);
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                window.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                instance,
                ptr::null(),
            );
            if hwnd.is_null() {
                let _ = created.send(Err(format!(
                    "create single-instance window: {}",
                    io::Error::last_os_error()
                )));
                return;
            }
            let state = Box::into_raw(Box::new(callback));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
            let _ = created.send(Ok(hwnd as usize));
            let mut message: MSG = std::mem::zeroed();
            while GetMessageW(&mut message, ptr::null_mut(), 0, 0) > 0 {
                DispatchMessageW(&message);
            }
            drop(Box::from_raw(state));
        }
    }

    #[allow(unsafe_code)]
    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: Windows calls this on the window's own thread. `GWLP_USERDATA`
        // holds the callback until the message loop ends, and for `WM_COPYDATA`
        // the system keeps the sent structure and bytes valid for this call.
        unsafe {
            match message {
                WM_COPYDATA if lparam != 0 => {
                    let copied = &*(lparam as *const COPYDATASTRUCT);
                    let units = copied.cbData as usize / 2;
                    if copied.lpData.is_null() || units == 0 || units > SINGLE_INSTANCE_COPY_MAX {
                        return 0;
                    }
                    // The bytes carry no alignment guarantee.
                    let source = copied.lpData.cast::<u16>();
                    let payload: Vec<u16> =
                        (0..units).map(|i| source.add(i).read_unaligned()).collect();
                    let callback =
                        GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const SecondInstanceCallback;
                    if !callback.is_null()
                        && let Some(data) = parse_second_instance_copy(copied.dwData, &payload)
                    {
                        let callback = SecondInstanceCallback::clone(&*callback);
                        // A panic must not unwind through this system callback.
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            callback(data);
                        }));
                    }
                    0
                }
                WM_CLOSE => {
                    DestroyWindow(hwnd);
                    0
                }
                WM_DESTROY => {
                    PostQuitMessage(0);
                    0
                }
                _ => DefWindowProcW(hwnd, message, wparam, lparam),
            }
        }
    }

    #[allow(unsafe_code)]
    pub(super) fn notify_first(unique_id: &str, data: &SecondInstanceData) -> bool {
        let payload = to_wide_nul(
            &serde_json::json!({
                "Args": data.args,
                "WorkingDirectory": data.working_directory,
            })
            .to_string(),
        );
        if payload.len() > SINGLE_INSTANCE_COPY_MAX {
            return false;
        }
        let (class, window) = window_names(unique_id);
        // The first process creates its window just after its mutex.
        for attempt in 0..20 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(100));
            }
            // SAFETY: Names are NUL-terminated; `copied` and `payload` outlive
            // the synchronous send, and the receiver gets its own copy.
            unsafe {
                let hwnd = FindWindowExW(
                    HWND_MESSAGE,
                    ptr::null_mut(),
                    class.as_ptr(),
                    window.as_ptr(),
                );
                if hwnd.is_null() {
                    continue;
                }
                // Only this process was started by the user, so only it can let
                // the first one come to the foreground.
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, &mut pid);
                AllowSetForegroundWindow(pid);
                let copied = COPYDATASTRUCT {
                    dwData: SINGLE_INSTANCE_COPY_KIND,
                    cbData: (payload.len() * 2) as u32,
                    lpData: payload.as_ptr().cast_mut().cast(),
                };
                let mut result = 0usize;
                return SendMessageTimeoutW(
                    hwnd,
                    WM_COPYDATA,
                    0,
                    (&raw const copied) as LPARAM,
                    SMTO_ABORTIFHUNG,
                    5_000,
                    &mut result,
                ) != 0;
            }
        }
        false
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    fn unique(name: &str) -> String {
        format!("noxa-test-{name}-{}", std::process::id())
    }

    #[test]
    fn second_claim_is_refused_and_its_arguments_reach_the_first() {
        let id = unique("link");
        let (tx, rx) = mpsc::channel();
        let first = InstanceLink::try_acquire(&id, Arc::new(move |d| tx.send(d).unwrap()))
            .unwrap()
            .expect("first claim");
        assert!(
            InstanceLink::try_acquire(&id, Arc::new(|_| {}))
                .unwrap()
                .is_none(),
            "a second process must not become first"
        );
        let sent = SecondInstanceData {
            args: vec!["noxa://example.com:9000/ü".to_owned()],
            working_directory: r"C:\work".to_owned(),
        };
        assert!(InstanceLink::notify_first(&id, &sent));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), sent);

        drop(first);
        assert!(
            InstanceLink::try_acquire(&id, Arc::new(|_| {}))
                .unwrap()
                .is_some(),
            "the claim must be free after its owner is gone"
        );
    }
}
