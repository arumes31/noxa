//! Console output of the client, which Windows starts as a GUI program.

/// Connects this process to the console it was started from. Without it, text
/// for a terminal is lost. Output that goes to a file or pipe is left alone.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn attach_parent_console() {
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    // SAFETY: no pointers; without a parent console the call only fails.
    unsafe {
        if GetStdHandle(STD_OUTPUT_HANDLE).is_null() {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Only Windows separates console and GUI programs.
#[cfg(not(target_os = "windows"))]
pub fn attach_parent_console() {}
