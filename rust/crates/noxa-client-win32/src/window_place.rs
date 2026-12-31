//! Place of the main window across a restart into an update
//! (port of `client/update_window_windows.go`).

use noxa_client_updater::{
    ChildProcess, Error, OsProcessLauncher, ProcessLauncher, UpdateWindowPlacement,
    WindowPlacementBackend,
};

/// Reads and sets the place of this process's main window.
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32WindowPlacement;

impl WindowPlacementBackend for Win32WindowPlacement {
    fn capture(&self) -> Result<Option<UpdateWindowPlacement>, Error> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::capture(crate::system::main_window())
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(None)
        }
    }

    /// Sets the normal rectangle and leaves the window hidden. The caller shows
    /// it, and maximizes it when `placement.maximized` is set.
    fn apply(&self, placement: UpdateWindowPlacement) -> Result<(), Error> {
        #[cfg(target_os = "windows")]
        {
            win32_impl::apply(crate::system::main_window(), placement)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = placement;
            Ok(())
        }
    }
}

/// Starts the next version and lets it bring its window to the front, which
/// Windows otherwise reserves for the program the user works in.
#[derive(Debug, Default, Clone, Copy)]
pub struct ForegroundLauncher;

impl ProcessLauncher for ForegroundLauncher {
    fn spawn(
        &self,
        exe: &std::path::Path,
        env: &[(String, String)],
    ) -> Result<Box<dyn ChildProcess>, Error> {
        let child = OsProcessLauncher.spawn(exe, env)?;
        #[cfg(target_os = "windows")]
        win32_impl::allow_foreground(child.pid());
        Ok(child)
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod win32_impl {
    use std::io;

    use noxa_client_updater::{Error, UpdateWindowPlacement};
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, GetWindowPlacement, SW_HIDE, SW_SHOWMAXIMIZED,
        SetWindowPlacement, WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED,
    };

    fn empty() -> WINDOWPLACEMENT {
        WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        }
    }

    pub(super) fn capture(hwnd: HWND) -> Result<Option<UpdateWindowPlacement>, Error> {
        if hwnd.is_null() {
            return Ok(None);
        }
        let mut place = empty();
        // SAFETY: `place` is a valid, sized `WINDOWPLACEMENT` for this call.
        if unsafe { GetWindowPlacement(hwnd, &mut place) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let rect = place.rcNormalPosition;
        Ok(Some(UpdateWindowPlacement {
            version: 1,
            expires: 0,
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
            maximized: place.showCmd == SW_SHOWMAXIMIZED as u32
                || place.flags & WPF_RESTORETOMAXIMIZED != 0,
        }))
    }

    pub(super) fn apply(hwnd: HWND, saved: UpdateWindowPlacement) -> Result<(), Error> {
        if hwnd.is_null() {
            return Err(Error::msg("main window unavailable"));
        }
        let mut place = empty();
        place.showCmd = SW_HIDE as u32;
        place.rcNormalPosition = RECT {
            left: saved.left,
            top: saved.top,
            right: saved.right,
            bottom: saved.bottom,
        };
        // Twice: moving to a screen with another scale makes the window resize
        // itself, the second call then sets the saved size.
        for _ in 0..2 {
            // SAFETY: `place` is a valid, sized `WINDOWPLACEMENT` for this call.
            if unsafe { SetWindowPlacement(hwnd, &place) } == 0 {
                return Err(io::Error::last_os_error().into());
            }
        }
        Ok(())
    }

    pub(super) fn allow_foreground(pid: u64) {
        if let Ok(pid) = u32::try_from(pid) {
            // SAFETY: Takes a process id by value; failing only keeps the default.
            unsafe { AllowSetForegroundWindow(pid) };
        }
    }

    #[cfg(test)]
    mod tests {
        use std::ptr;

        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, IsWindowVisible, WS_OVERLAPPEDWINDOW,
        };

        use super::*;

        #[test]
        fn place_of_a_hidden_window_survives_a_round_trip() {
            let class: Vec<u16> = "Static\0".encode_utf16().collect();
            // SAFETY: A built-in window class, never shown, destroyed below.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    ptr::null(),
                    WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    300,
                    300,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null(),
                )
            };
            assert!(!hwnd.is_null());
            let before = capture(hwnd).unwrap().unwrap();
            let wanted = UpdateWindowPlacement {
                left: 40,
                top: 50,
                right: 640,
                bottom: 530,
                ..before
            };
            apply(hwnd, wanted).unwrap();
            let after = capture(hwnd).unwrap().unwrap();
            // SAFETY: `hwnd` is the live window created above.
            let visible = unsafe { IsWindowVisible(hwnd) } != 0;
            // SAFETY: Same thread that created the window.
            unsafe { DestroyWindow(hwnd) };
            assert_ne!(before, wanted);
            assert_eq!(after, wanted);
            assert!(!visible, "the window must not flash before its first frame");
        }
    }
}
