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

/// Tells the user why the program ends; nobody sees the output of a GUI program.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn show_error(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_SETFOREGROUND, MessageBoxW,
    };
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (title, text) = (wide(title), wide(text));
    // SAFETY: both strings end with a zero and live until the box is closed.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

/// Elsewhere the error is in the terminal.
#[cfg(not(target_os = "windows"))]
pub fn show_error(_title: &str, _text: &str) {}

/// Only Windows separates console and GUI programs.
#[cfg(not(target_os = "windows"))]
pub fn attach_parent_console() {}

/// Removes a variable from this process, so that no program started later
/// inherits its value.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn forget_env(name: &str) {
    // SAFETY: only unsafe on systems where other threads may read the
    // environment without a lock; Windows guards it itself.
    unsafe { std::env::remove_var(name) }
}

/// Only the Windows client hands secrets over this way.
#[cfg(not(target_os = "windows"))]
pub fn forget_env(_name: &str) {}
