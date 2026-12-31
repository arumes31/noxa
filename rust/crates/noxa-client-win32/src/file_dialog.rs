//! Native file dialogs and opening a saved file with its program.

use std::path::{Path, PathBuf};

/// Which files the open dialog offers first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Any,
    Gif,
    /// PNG, JPEG, GIF and WebP.
    Image,
}

/// Asks the user for files. All calls block until the dialog closes, so they
/// belong on a worker thread.
pub trait FileDialogs: Send + Sync {
    /// Existing files to read; empty when the user cancelled.
    fn pick_files(&self, title: &str, kind: FileKind) -> Result<Vec<PathBuf>, String>;
    /// An existing folder; `None` when the user cancelled.
    fn pick_folder(&self, title: &str) -> Result<Option<PathBuf>, String>;
    /// Where to save `name`; `None` when the user cancelled.
    fn save_file(&self, title: &str, name: &str) -> Result<Option<PathBuf>, String>;
    /// Opens a file with the program the system has for its type.
    fn open_file(&self, path: &Path) -> Result<(), String>;
}

/// The dialogs of the operating system.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemFileDialogs;

/// Extensions of files that run code or change the system when opened.
const DANGEROUS: &[&str] = &[
    "ade",
    "adp",
    "appimage",
    "application",
    "appref-ms",
    "appx",
    "appxbundle",
    "bat",
    "bin",
    "chm",
    "cmd",
    "com",
    "command",
    "cpl",
    "csh",
    "deb",
    "desktop",
    "diagcab",
    "dll",
    "dmg",
    "docm",
    "dotm",
    "exe",
    "fish",
    "gadget",
    "hta",
    "htm",
    "html",
    "img",
    "inf",
    "ins",
    "iso",
    "isp",
    "jar",
    "jnlp",
    "js",
    "jse",
    "ksh",
    "lnk",
    "msc",
    "msi",
    "msix",
    "msixbundle",
    "msp",
    "mst",
    "pif",
    "pkg",
    "potm",
    "ppam",
    "ppsm",
    "pptm",
    "ps1",
    "ps1xml",
    "ps2",
    "psc1",
    "psd1",
    "psm1",
    "py",
    "pyc",
    "pyw",
    "pyz",
    "rb",
    "reg",
    "rpm",
    "run",
    "scf",
    "scr",
    "sct",
    "search-ms",
    "settingcontent-ms",
    "sh",
    "shb",
    "shs",
    "svg",
    "sys",
    "theme",
    "udl",
    "url",
    "vb",
    "vbe",
    "vbs",
    "vhd",
    "vhdx",
    "website",
    "workflow",
    "ws",
    "wsc",
    "wsf",
    "wsh",
    "xbap",
    "xhtml",
    "xht",
    "xlam",
    "xll",
    "xlsm",
    "xltm",
    "zsh",
];

/// Whether opening the file needs the user's confirmation first. A name
/// without a normal extension is treated as dangerous too.
#[must_use]
pub fn is_dangerous_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    // Windows ignores trailing dots and spaces.
    let name = name.trim_end_matches(['.', ' ']);
    match name.rsplit_once('.') {
        Some((_, extension)) => {
            extension.is_empty()
                || !extension.bytes().all(|b| b.is_ascii_alphanumeric())
                || DANGEROUS.contains(&extension)
        }
        None => true,
    }
}

impl FileDialogs for SystemFileDialogs {
    fn pick_files(&self, title: &str, kind: FileKind) -> Result<Vec<PathBuf>, String> {
        system::pick_files(title, kind)
    }

    fn pick_folder(&self, title: &str) -> Result<Option<PathBuf>, String> {
        system::pick_folder(title)
    }

    fn save_file(&self, title: &str, name: &str) -> Result<Option<PathBuf>, String> {
        system::save_file(title, name)
    }

    fn open_file(&self, path: &Path) -> Result<(), String> {
        if !path.is_absolute() {
            return Err("the file has no full path".to_owned());
        }
        if !path.is_file() {
            return Err("The file was moved or deleted.".to_owned());
        }
        system::open_file(path)
    }
}

/// Opens a web page in the user's browser. Blocks until the system has taken the address.
///
/// # Errors
///
/// For anything but a plain http(s) address, or when the system has no browser for it.
pub fn open_web_page(url: &str) -> Result<(), String> {
    let web = url.starts_with("https://") || url.starts_with("http://");
    if !web || url.contains(|c: char| c.is_control() || c.is_whitespace()) {
        return Err("not a web address".to_owned());
    }
    system::open_file(Path::new(url))
}

#[cfg(target_os = "windows")]
mod system {
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    use std::path::{Path, PathBuf};

    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
        CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{
        FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR,
        FOS_PICKFOLDERS, FileOpenDialog, FileSaveDialog, IFileDialog, IFileOpenDialog,
        IFileSaveDialog, IShellItem, SIGDN_FILESYSPATH,
    };
    use windows::core::{HRESULT, HSTRING, Interface, PCWSTR, w};
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, SW_SHOWNORMAL,
    };

    use super::FileKind;

    /// Runs `work` on its own thread: shell objects need a single-threaded COM
    /// apartment, which worker threads must not become.
    #[allow(unsafe_code)]
    fn on_shell_thread<T: Send>(
        work: impl FnOnce() -> Result<T, String> + Send,
    ) -> Result<T, String> {
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    // SAFETY: Plain per-thread initialization of a new thread.
                    unsafe {
                        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
                    }
                    .ok()
                    .map_err(|e| e.message())?;
                    let result = work();
                    // SAFETY: Balances the successful call above; `work` has
                    // dropped every COM pointer it made.
                    unsafe { CoUninitialize() };
                    result
                })
                .join()
                .unwrap_or_else(|_| Err("the file dialog failed".to_owned()))
        })
    }

    /// Our own window when it is in front, so the dialog stays above it.
    #[allow(unsafe_code)]
    fn owner() -> Option<HWND> {
        let mut process = 0;
        // SAFETY: Both calls accept any window handle, also a null one, and
        // `process` is a live local.
        let window = unsafe {
            let window = GetForegroundWindow();
            GetWindowThreadProcessId(window, &mut process);
            window
        };
        (process == std::process::id()).then_some(HWND(window.cast()))
    }

    /// Shows the dialog; `false` when the user cancelled.
    #[allow(unsafe_code)]
    fn show(dialog: &IFileDialog, title: &str) -> Result<bool, String> {
        // SAFETY: `dialog` is a live COM pointer on its own apartment thread
        // and the string outlives the call that copies it.
        let result = unsafe {
            dialog
                .SetTitle(&HSTRING::from(title))
                .and_then(|()| dialog.Show(owner()))
        };
        match result {
            Ok(()) => Ok(true),
            Err(e) if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => Ok(false),
            Err(e) => Err(e.message()),
        }
    }

    #[allow(unsafe_code)]
    fn path(item: &IShellItem) -> Result<PathBuf, String> {
        // SAFETY: `item` is live; the returned string is NUL-terminated, owned
        // by us and freed exactly once after it was copied.
        unsafe {
            let raw = item
                .GetDisplayName(SIGDN_FILESYSPATH)
                .map_err(|e| e.message())?;
            let path = std::ffi::OsString::from_wide(raw.as_wide());
            CoTaskMemFree(Some(raw.as_ptr().cast()));
            Ok(path.into())
        }
    }

    pub(super) fn pick_files(title: &str, kind: FileKind) -> Result<Vec<PathBuf>, String> {
        on_shell_thread(|| pick(title, kind))
    }

    #[allow(unsafe_code)]
    fn pick(title: &str, kind: FileKind) -> Result<Vec<PathBuf>, String> {
        let filter = match kind {
            FileKind::Any => None,
            FileKind::Gif => Some((w!("GIF"), w!("*.gif"))),
            FileKind::Image => Some((
                w!("PNG, JPEG, GIF, WebP"),
                w!("*.png;*.jpg;*.jpeg;*.gif;*.webp"),
            )),
        };
        // SAFETY: COM is initialized on this thread, the class matches the
        // interface, and the filter strings are static.
        let dialog = unsafe {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| e.message())?;
            let options = dialog.GetOptions().map_err(|e| e.message())?;
            let mut options = options | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_NOCHANGEDIR;
            if kind == FileKind::Any {
                options |= FOS_ALLOWMULTISELECT;
            }
            dialog.SetOptions(options).map_err(|e| e.message())?;
            if let Some((name, spec)) = filter {
                dialog
                    .SetFileTypes(&[COMDLG_FILTERSPEC {
                        pszName: name,
                        pszSpec: spec,
                    }])
                    .map_err(|e| e.message())?;
            }
            dialog
        };
        if !show(&dialog.cast().map_err(|e| e.message())?, title)? {
            return Ok(Vec::new());
        }
        // SAFETY: The dialog returned with a selection; all pointers are live.
        unsafe {
            let items = dialog.GetResults().map_err(|e| e.message())?;
            (0..items.GetCount().map_err(|e| e.message())?)
                .map(|i| path(&items.GetItemAt(i).map_err(|e| e.message())?))
                .collect()
        }
    }

    pub(super) fn pick_folder(title: &str) -> Result<Option<PathBuf>, String> {
        on_shell_thread(|| folder(title))
    }

    #[allow(unsafe_code)]
    fn folder(title: &str) -> Result<Option<PathBuf>, String> {
        // SAFETY: COM is initialized on this thread and the class matches the
        // interface.
        let dialog = unsafe {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| e.message())?;
            let options = dialog.GetOptions().map_err(|e| e.message())?;
            dialog
                .SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR)
                .map_err(|e| e.message())?;
            dialog
        };
        if !show(&dialog.cast().map_err(|e| e.message())?, title)? {
            return Ok(None);
        }
        // SAFETY: The dialog returned with a result; the pointer is live.
        path(&unsafe { dialog.GetResult() }.map_err(|e| e.message())?).map(Some)
    }

    pub(super) fn save_file(title: &str, name: &str) -> Result<Option<PathBuf>, String> {
        on_shell_thread(|| save(title, name))
    }

    #[allow(unsafe_code)]
    fn save(title: &str, name: &str) -> Result<Option<PathBuf>, String> {
        // SAFETY: COM is initialized on this thread, the class matches the
        // interface, and the string outlives the call that copies it.
        let dialog = unsafe {
            let dialog: IFileSaveDialog =
                CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| e.message())?;
            let options = dialog.GetOptions().map_err(|e| e.message())?;
            dialog
                .SetOptions(options | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR)
                .and_then(|()| dialog.SetFileName(&HSTRING::from(name)))
                .map_err(|e| e.message())?;
            dialog
        };
        if !show(&dialog.cast().map_err(|e| e.message())?, title)? {
            return Ok(None);
        }
        // SAFETY: The dialog returned with a result; the pointer is live.
        path(&unsafe { dialog.GetResult() }.map_err(|e| e.message())?).map(Some)
    }

    #[allow(unsafe_code)]
    pub(super) fn open_file(file: &Path) -> Result<(), String> {
        let wide: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
        on_shell_thread(|| {
            let verb: PCWSTR = w!("open");
            // SAFETY: Verb and file are NUL-terminated and outlive the call,
            // the other pointers may be null.
            let code = unsafe {
                ShellExecuteW(
                    std::ptr::null_mut(),
                    verb.0,
                    wide.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    SW_SHOWNORMAL,
                )
            } as usize;
            match code {
                33.. => Ok(()),
                // SE_ERR_NOASSOC, SE_ERR_ASSOCINCOMPLETE
                31 | 27 => Err("No program is set up to open this type of file.".to_owned()),
                5 => Err("Windows denied opening the file.".to_owned()),
                _ => Err(format!("Windows could not open the file (error {code}).")),
            }
        })
    }
}

/// Between two paths of zenity's answer. A file name may hold a line break, but
/// no dialog returns a path with `//` in it.
#[cfg(any(not(target_os = "windows"), test))]
const SEPARATOR: &str = "//\n";

/// The paths in a dialog program's answer, which ends with one line break.
#[cfg(any(not(target_os = "windows"), test))]
fn chosen_paths(answer: &str) -> Result<Vec<PathBuf>, String> {
    let answer = answer.strip_suffix('\n').unwrap_or(answer);
    answer
        .split(SEPARATOR)
        .map(|path| {
            if path.starts_with('/') {
                Ok(PathBuf::from(path))
            } else {
                Err("The file dialog gave no usable file name.".to_owned())
            }
        })
        .collect()
}

#[cfg(not(target_os = "windows"))]
mod system {
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::{FileKind, SEPARATOR, chosen_paths};

    /// Runs the first dialog program that is installed; empty on cancel.
    fn ask(zenity: &[&str], kdialog: &[&str]) -> Result<Vec<PathBuf>, String> {
        for (program, args) in [("zenity", zenity), ("kdialog", kdialog)] {
            match Command::new(program).args(args).output() {
                Ok(out) if out.status.success() => {
                    let text = String::from_utf8(out.stdout)
                        .map_err(|_| "the file name is not valid text".to_owned())?;
                    return chosen_paths(&text);
                }
                Ok(_) => return Ok(Vec::new()),
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        Err("Install zenity or kdialog to choose files, or drop files on the window.".to_owned())
    }

    pub(super) fn pick_files(title: &str, kind: FileKind) -> Result<Vec<PathBuf>, String> {
        let patterns = match kind {
            FileKind::Any => "*",
            FileKind::Gif => "*.gif",
            FileKind::Image => "*.png *.jpg *.jpeg *.gif *.webp",
        };
        let title = format!("--title={title}");
        let filter = format!("--file-filter={patterns}");
        let separator = format!("--separator={SEPARATOR}");
        let mut zenity = vec!["--file-selection", &title, &filter, &separator];
        // shortcut: one file at a time, because kdialog separates several only
        // by line breaks; revisit when it offers another separator.
        let kdialog = [&*title, "--getopenfilename", ".", patterns];
        if kind == FileKind::Any {
            zenity.push("--multiple");
        }
        ask(&zenity, &kdialog)
    }

    pub(super) fn pick_folder(title: &str) -> Result<Option<PathBuf>, String> {
        let title = format!("--title={title}");
        let zenity = ["--file-selection", "--directory", &title];
        let kdialog = [&*title, "--getexistingdirectory", "."];
        Ok(ask(&zenity, &kdialog)?.pop())
    }

    pub(super) fn save_file(title: &str, name: &str) -> Result<Option<PathBuf>, String> {
        let title = format!("--title={title}");
        let file = format!("--filename={name}");
        let zenity = ["--file-selection", "--save", &title, &file];
        let kdialog = [&*title, "--getsavefilename", name];
        Ok(ask(&zenity, &kdialog)?.pop())
    }

    pub(super) fn open_file(path: &Path) -> Result<(), String> {
        let program = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let status = Command::new(program)
            .arg(path)
            .status()
            .map_err(|e| e.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err("No program is set up to open this type of file.".to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_pages_open_in_the_browser() {
        for bad in [
            "",
            "C:\\Windows\\notepad.exe",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ms-settings:",
            "https://a.example/ b",
            "https://a.example/\0",
        ] {
            assert!(open_web_page(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn programs_need_a_confirmation() {
        for name in [
            "a.exe",
            "A.EXE",
            "a.txt.bat",
            "a.exe. ",
            "a.lnk",
            "noext",
            "a.pdf:x",
            "a.",
        ] {
            assert!(is_dangerous_file(Path::new(name)), "{name}");
        }
        for name in [
            "a.pdf",
            "photo.JPG",
            "notes.txt",
            "a.b.png",
            "song.ogg",
            "a.zip",
        ] {
            assert!(!is_dangerous_file(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn line_breaks_in_file_names_add_no_other_files() {
        let paths = |answer: &str| chosen_paths(answer).unwrap();
        // A folder named "x" + line break: must not become "/etc/passwd".
        assert_eq!(
            paths("/tmp/x\n/etc/passwd\n"),
            [Path::new("/tmp/x\n/etc/passwd")]
        );
        assert_eq!(
            paths("/a/one\ntwo//\n/b/three\n\n"),
            [Path::new("/a/one\ntwo"), Path::new("/b/three\n")]
        );
        assert!(chosen_paths("/a//\nb\n").is_err());
        assert!(chosen_paths("\n").is_err());
    }

    #[test]
    fn only_existing_files_with_a_full_path_are_opened() {
        assert!(SystemFileDialogs.open_file(Path::new("x.txt")).is_err());
        let missing = std::env::temp_dir().join("noxa-no-such-file.txt");
        assert!(SystemFileDialogs.open_file(&missing).is_err());
    }
}
