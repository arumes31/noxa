//! Reports when the computer goes to sleep and wakes up
//! (`display_capture_power_windows.go`, `main-voice.js`).

/// Calls back with `PBT_APMSUSPEND`, `PBT_APMRESUMESUSPEND` or
/// `PBT_APMRESUMEAUTOMATIC` until it is dropped.
#[derive(Debug)]
pub struct PowerWatch {
    #[cfg(target_os = "windows")]
    handle: isize,
}

impl PowerWatch {
    /// `on_event` runs on a system thread and must return quickly.
    pub fn start(on_event: impl Fn(u32) + Send + Sync + 'static) -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::register(Box::new(on_event)).map(|handle| Self { handle })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = on_event;
            Err("sleep and wake-up are not reported on this platform".to_owned())
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for PowerWatch {
    fn drop(&mut self) {
        win32_impl::unregister(self.handle);
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod win32_impl {
    use std::ffi::c_void;

    use windows_sys::Win32::System::Power::{
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification,
        PowerUnregisterSuspendResumeNotification,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_CALLBACK;

    pub(super) type OnEvent = Box<dyn Fn(u32) + Send + Sync>;

    pub(super) unsafe extern "system" fn notify(
        context: *const c_void,
        kind: u32,
        _setting: *const c_void,
    ) -> u32 {
        // SAFETY: `register` passes a leaked `OnEvent`, which lives forever.
        let on_event = unsafe { &*context.cast::<OnEvent>() };
        on_event(kind);
        0
    }

    pub(super) fn register(on_event: OnEvent) -> Result<isize, String> {
        // Never freed: Windows may still be calling back while it is unregistered.
        let context: &'static OnEvent = Box::leak(Box::new(on_event));
        let mut subscription = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(notify),
            Context: std::ptr::from_ref(context).cast_mut().cast(),
        };
        let mut handle: *mut c_void = std::ptr::null_mut();
        // SAFETY: The descriptor and the out-pointer are live locals; callback
        // and context stay valid for the whole process.
        let status = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                (&raw mut subscription).cast(),
                &mut handle,
            )
        };
        if status != 0 {
            return Err(format!(
                "PowerRegisterSuspendResumeNotification: {}",
                std::io::Error::from_raw_os_error(status.cast_signed())
            ));
        }
        Ok(handle as isize)
    }

    pub(super) fn unregister(handle: isize) {
        // SAFETY: `handle` came from `register` and is released only once.
        unsafe { PowerUnregisterSuspendResumeNotification(handle) };
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    #[test]
    #[allow(unsafe_code)]
    fn windows_accepts_the_watch_and_its_callback_passes_the_event_on() {
        drop(PowerWatch::start(|_| {}).unwrap());

        let seen = Arc::new(AtomicU32::new(0));
        let sink = Arc::clone(&seen);
        let on_event: win32_impl::OnEvent =
            Box::new(move |kind| sink.store(kind, Ordering::SeqCst));
        // SAFETY: The context is a live `OnEvent`, as in `register`.
        unsafe { win32_impl::notify((&raw const on_event).cast(), 18, std::ptr::null()) };
        assert_eq!(seen.load(Ordering::SeqCst), 18);
    }
}
