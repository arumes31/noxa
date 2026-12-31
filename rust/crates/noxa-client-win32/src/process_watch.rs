//! Waits for the client that handed an update over to its supervisor
//! (port of `openUpdateProcess` / `updateProcessHandle` in
//! `client/updater_handoff_windows.go`).

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Identity of a running process. `created` is its Windows creation time, so a
/// reused process ID is never mistaken for the original.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub created: u64,
}

/// Verified handle of a running process.
pub struct WatchedProcess {
    #[cfg(target_os = "windows")]
    inner: win32_impl::Handle,
}

impl WatchedProcess {
    /// Opens `identity` and checks that it is still the same process, started
    /// from `expected_image`.
    pub fn open(identity: ProcessIdentity, expected_image: &Path) -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            let inner = win32_impl::Handle::open(identity.pid)?;
            if inner.created()? != identity.created {
                return Err("update process identity changed".to_owned());
            }
            if !noxa_client_updater::cleanup::same_update_path(
                Path::new(&inner.image()?),
                expected_image,
            ) {
                return Err("update process runs another executable".to_owned());
            }
            Ok(Self { inner })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (identity, expected_image);
            Err("waiting for another process is only supported on Windows".to_owned())
        }
    }

    /// Blocks until the process has exited; `false` when `timeout` passed first.
    pub fn wait(&self, timeout: Duration) -> Result<bool, String> {
        #[cfg(target_os = "windows")]
        {
            self.inner.wait(timeout)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = timeout;
            Ok(false)
        }
    }
}

/// Identity of the current process.
pub fn current_process_identity() -> Result<ProcessIdentity, String> {
    #[cfg(target_os = "windows")]
    {
        let pid = std::process::id();
        Ok(ProcessIdentity {
            pid,
            created: win32_impl::Handle::open(pid)?.created()?,
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("process identities are only supported on Windows".to_owned())
    }
}

#[cfg(target_os = "windows")]
mod win32_impl {
    use std::io;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{
        CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        QueryFullProcessImageNameW, WaitForSingleObject,
    };

    pub(super) struct Handle(HANDLE);

    // SAFETY: A process handle may be used and closed from any thread.
    #[allow(unsafe_code)]
    unsafe impl Send for Handle {}
    // SAFETY: Every call below only reads kernel state.
    #[allow(unsafe_code)]
    unsafe impl Sync for Handle {}

    impl Drop for Handle {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: The handle came from `OpenProcess` and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    impl Handle {
        #[allow(unsafe_code)]
        pub(super) fn open(pid: u32) -> Result<Self, String> {
            // SAFETY: Takes only values; a failure returns a null handle.
            let handle = unsafe {
                OpenProcess(
                    PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    pid,
                )
            };
            if handle.is_null() {
                return Err(format!(
                    "open update process {pid}: {}",
                    io::Error::last_os_error()
                ));
            }
            Ok(Self(handle))
        }

        #[allow(unsafe_code)]
        pub(super) fn created(&self) -> Result<u64, String> {
            let mut times = [FILETIME::default(); 4];
            let [created, exited, kernel, user] = &mut times;
            // SAFETY: The handle is open and all four outputs are writable.
            if unsafe { GetProcessTimes(self.0, created, exited, kernel, user) } == 0 {
                return Err(format!(
                    "read update process times: {}",
                    io::Error::last_os_error()
                ));
            }
            Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
        }

        #[allow(unsafe_code)]
        pub(super) fn image(&self) -> Result<String, String> {
            let mut buffer = vec![0u16; 32_768];
            let mut len = buffer.len() as u32;
            // SAFETY: `buffer` holds `len` units; the call updates `len` to the
            // number written.
            if unsafe { QueryFullProcessImageNameW(self.0, 0, buffer.as_mut_ptr(), &mut len) } == 0
            {
                return Err(format!(
                    "read update process image: {}",
                    io::Error::last_os_error()
                ));
            }
            Ok(String::from_utf16_lossy(&buffer[..len as usize]))
        }

        #[allow(unsafe_code)]
        pub(super) fn wait(&self, timeout: Duration) -> Result<bool, String> {
            // Never `INFINITE` (`u32::MAX`).
            let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
            // SAFETY: The handle is open with `SYNCHRONIZE` access.
            match unsafe { WaitForSingleObject(self.0, millis) } {
                WAIT_OBJECT_0 => Ok(true),
                WAIT_TIMEOUT => Ok(false),
                _ => Err(format!(
                    "wait for update process: {}",
                    io::Error::last_os_error()
                )),
            }
        }
    }
}
