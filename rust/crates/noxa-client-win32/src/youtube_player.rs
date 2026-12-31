//! Inline YouTube player: one WebView2 in a child window of the app, locked down to
//! YouTube's privacy-enhanced embed page (ADR-019).
//!
//! Nothing here runs before [`YouTubePlayer::open`], which the app only calls after the
//! user pressed play. The web content gets no bridge to the app, no permissions, no
//! downloads and no windows of its own, and its InPrivate profile is deleted afterwards.
//!
//! All methods must be called on the thread that owns the main window.

use std::path::Path;
use std::sync::Arc;

/// Address of the page around the video. The app answers it itself; `.invalid` never leads
/// anywhere. YouTube refuses players without a referrer (error 153), and this one names no
/// user, server or project.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const PLAYER_PAGE: &str = "https://desktop-app.invalid/";

/// Hosts the player page may load frames from.
const FRAME_HOSTS: [&str; 6] = [
    "youtube-nocookie.com",
    "youtube.com",
    "google.com",
    "doubleclick.net",
    "googlesyndication.com",
    "googleapis.com",
];

/// Rectangle in physical pixels, relative to the app window's client area.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PixelRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Where the video is, how much of it the scroll area shows, and which menus, tooltips and
/// notifications lie on top of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoPlacement {
    pub rect: PixelRect,
    pub clip: PixelRect,
    pub holes: Vec<PixelRect>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoPlayerEvent {
    /// The video entered or left full screen.
    Fullscreen(bool),
    /// The user followed a link in the player. Always a plain https address.
    OpenExternal(String),
    /// The player cannot go on; the caller closes it and offers the browser.
    Failed(String),
}

/// The embed page of a video, or `None` unless `id` is an exact 11-character ID.
#[must_use]
pub fn embed_url(id: &str) -> Option<String> {
    let valid = id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    valid.then(|| format!("https://www.youtube-nocookie.com/embed/{id}?autoplay=1&rel=0"))
}

/// The page around the video. It may show YouTube's privacy-enhanced player and nothing else.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn player_page(embed: &str) -> String {
    format!(
        "<!doctype html><meta charset=utf-8>\
         <meta http-equiv=Content-Security-Policy content=\"default-src 'none'; \
         frame-src https://www.youtube-nocookie.com; style-src 'unsafe-inline'\">\
         <style>html,body,iframe{{margin:0;border:0;width:100%;height:100%;display:block;\
         overflow:hidden;background:#000}}</style>\
         <iframe src=\"{embed}\" title=\"YouTube video\" allowfullscreen \
         allow=\"autoplay; encrypted-media; fullscreen\" \
         referrerpolicy=strict-origin-when-cross-origin></iframe>"
    )
}

/// Host of a plain https URL: no credentials, no port, nothing a parser could read twice.
fn https_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let host = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let plain = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'));
    plain.then_some(host)
}

fn on_host(url: &str, domains: &[&str]) -> bool {
    https_host(url).is_some_and(|host| {
        domains.iter().any(|domain| {
            host.strip_suffix(domain)
                .is_some_and(|head| head.is_empty() || head.ends_with('.'))
        })
    })
}

/// Whether a frame inside the player may load `url`.
#[must_use]
pub fn is_allowed_frame(url: &str) -> bool {
    url == "about:blank" || url == "about:srcdoc" || on_host(url, &FRAME_HOSTS)
}

/// Deletes what earlier players left in `root`. Call once at the start, before a player opens.
pub fn purge_player_data(root: &Path) {
    let _ = std::fs::remove_dir_all(root);
}

/// The open player. Dropping it stops the video and deletes its browser profile.
pub struct YouTubePlayer {
    #[cfg(target_os = "windows")]
    inner: win32_impl::Player,
}

impl YouTubePlayer {
    /// Opens the player for `video_id`. Its browser profile is created below `data_root`.
    /// `wake` is called whenever [`Self::poll`] has something new.
    ///
    /// # Errors
    ///
    /// Without a WebView2 runtime, with an invalid ID, or on platforms other than Windows.
    pub fn open(
        video_id: &str,
        data_root: &Path,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let url = embed_url(video_id).ok_or_else(|| "invalid video ID".to_owned())?;
        #[cfg(target_os = "windows")]
        {
            win32_impl::Player::open(&url, data_root, wake).map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (url, data_root, wake);
            Err("the inline player needs Windows".to_owned())
        }
    }

    /// Moves the video, or hides it with `None`. A hidden video keeps playing.
    pub fn place(&mut self, placement: Option<&VideoPlacement>) {
        #[cfg(target_os = "windows")]
        self.inner.place(placement);
        #[cfg(not(target_os = "windows"))]
        let _ = placement;
    }

    /// While on hold the video neither plays nor sounds, also when it is still loading.
    /// Afterwards the user starts it again in the player.
    pub fn hold(&self, on: bool) {
        #[cfg(target_os = "windows")]
        self.inner.hold(on);
        #[cfg(not(target_os = "windows"))]
        let _ = on;
    }

    /// The app window's client area, for full screen.
    #[must_use]
    pub fn client_rect(&self) -> PixelRect {
        #[cfg(target_os = "windows")]
        {
            self.inner.client_rect()
        }
        #[cfg(not(target_os = "windows"))]
        {
            PixelRect::default()
        }
    }

    /// Gives the keyboard back to the app after the user clicked outside the video.
    pub fn focus_app(&self) {
        #[cfg(target_os = "windows")]
        self.inner.focus_app();
    }

    /// Events since the last call.
    pub fn poll(&mut self) -> Vec<VideoPlayerEvent> {
        #[cfg(target_os = "windows")]
        {
            self.inner.poll()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Vec::new()
        }
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod win32_impl {
    use std::cell::{Cell, RefCell};
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_COLOR, COREWEBVIEW2_PERMISSION_STATE_DENY,
        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT, CreateCoreWebView2EnvironmentWithOptions,
        GetAvailableCoreWebView2BrowserVersionString, ICoreWebView2, ICoreWebView2_4,
        ICoreWebView2_8, ICoreWebView2_18, ICoreWebView2Controller, ICoreWebView2Controller2,
        ICoreWebView2Controller4, ICoreWebView2Environment, ICoreWebView2Environment10,
        ICoreWebView2EnvironmentOptions, ICoreWebView2Frame, ICoreWebView2Frame2,
        ICoreWebView2Settings3, ICoreWebView2Settings4,
    };
    use webview2_com::{
        ContainsFullScreenElementChangedEventHandler, CoreWebView2EnvironmentOptions,
        CreateCoreWebView2ControllerCompletedHandler,
        CreateCoreWebView2EnvironmentCompletedHandler, DownloadStartingEventHandler,
        FrameCreatedEventHandler, LaunchingExternalUriSchemeEventHandler,
        MoveFocusRequestedEventHandler, NavigationCompletedEventHandler,
        NavigationStartingEventHandler, NewWindowRequestedEventHandler,
        PermissionRequestedEventHandler, ProcessFailedEventHandler,
        WebResourceRequestedEventHandler, take_pwstr,
    };
    use windows::Win32::Foundation::{E_FAIL, HWND, RECT};
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Shell::SHCreateMemStream;
    use windows::core::{BOOL, HSTRING, Interface, PCWSTR, PWSTR, w};
    use windows_sys::Win32::Foundation as sys;
    use windows_sys::Win32::Graphics::Gdi::{
        BLACK_BRUSH, CombineRgn, CreateRectRgn, DeleteObject, GetStockObject, RGN_DIFF,
        SetWindowRgn,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetForegroundWindow,
        HWND_TOP, RegisterClassW, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos,
        ShowWindow, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
    };

    use super::{
        PLAYER_PAGE, PixelRect, VideoPlacement, VideoPlayerEvent, https_host, is_allowed_frame,
        player_page,
    };

    const CLASS_NAME: PCWSTR = w!("NoXaVideoHost");

    /// Leaves the COM apartment again. Must drop after every COM pointer.
    struct ComApartment;

    impl ComApartment {
        fn enter() -> Result<Self, String> {
            // SAFETY: joins this thread to a single-threaded apartment; the matching
            // `CoUninitialize` runs in `Drop`. It fails when the thread is in another mode.
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
                .ok()
                .map_err(|e| format!("COM apartment: {e}"))?;
            Ok(Self)
        }
    }

    impl Drop for ComApartment {
        fn drop(&mut self) {
            // SAFETY: balances the successful `CoInitializeEx` of `enter` on this thread.
            unsafe { CoUninitialize() };
        }
    }

    /// Pauses the video, and also one that the page starts later.
    const HOLD: PCWSTR = w!("window.noxaHold ??= e => e.target.pause();\
         document.addEventListener('play', window.noxaHold, true);\
         document.querySelector('video')?.pause()");
    const RELEASE: PCWSTR = w!("document.removeEventListener('play', window.noxaHold, true)");

    /// State the browser's callbacks share with the player. They run on the window thread
    /// while it dispatches messages, so no borrow may be held across a COM call.
    struct Shared {
        host: sys::HWND,
        app: sys::HWND,
        embed: String,
        controller: RefCell<Option<ICoreWebView2Controller>>,
        /// YouTube's player inside our page.
        frame: RefCell<Option<ICoreWebView2Frame>>,
        events: RefCell<Vec<VideoPlayerEvent>>,
        size: Cell<(i32, i32)>,
        visible: Cell<bool>,
        held: Cell<bool>,
        closed: Cell<bool>,
        loaded: Cell<bool>,
        wake: Arc<dyn Fn() + Send + Sync>,
    }

    impl Shared {
        fn push(&self, event: VideoPlayerEvent) {
            self.events.borrow_mut().push(event);
            (self.wake)();
        }

        fn fail(&self, what: &str, error: &dyn std::fmt::Display) {
            self.push(VideoPlayerEvent::Failed(format!("{what}: {error}")));
        }

        fn open_link(&self, by_user: BOOL, url: String) {
            if by_user.as_bool() && https_host(&url).is_some() {
                self.push(VideoPlayerEvent::OpenExternal(url));
            }
        }

        fn controller(&self) -> Option<ICoreWebView2Controller> {
            self.controller.borrow().clone()
        }

        /// Brings the browser to `held`. Called again for everything that loads later.
        fn apply_hold(&self) {
            let on = self.held.get();
            if let Some(controller) = self.controller() {
                // SAFETY: the controller is alive and used on its own thread.
                let muted = unsafe {
                    controller
                        .CoreWebView2()
                        .and_then(|webview| webview.cast::<ICoreWebView2_8>())
                        .and_then(|webview| webview.SetIsMuted(on))
                };
                if let Err(err) = muted {
                    self.fail("mute", &err);
                }
            }
            let Some(frame) = self.frame.borrow().clone() else {
                return;
            };
            let script = if on { HOLD } else { RELEASE };
            // SAFETY: the frame is used on the browser's thread; the script is a static string.
            let _ = unsafe {
                frame
                    .cast::<ICoreWebView2Frame2>()
                    .and_then(|frame| frame.ExecuteScript(script, None))
            };
        }

        fn apply_layout(&self) {
            let Some(controller) = self.controller() else {
                return;
            };
            let (right, bottom) = self.size.get();
            let bounds = RECT {
                left: 0,
                top: 0,
                right,
                bottom,
            };
            // SAFETY: the controller is alive and used on its own thread.
            unsafe {
                let _ = controller.SetBounds(bounds);
                let _ = controller.SetIsVisible(self.visible.get());
            }
        }

        fn focus_app(&self) {
            // SAFETY: `app` is the window of this thread; the calls only read and set focus.
            unsafe {
                if GetForegroundWindow() == self.app && GetFocus() != self.app {
                    SetFocus(self.app);
                }
            }
        }
    }

    pub(super) struct Player {
        shared: Rc<Shared>,
        profile: PathBuf,
        placement: Option<VideoPlacement>,
        _com: ComApartment,
    }

    impl Player {
        pub(super) fn open(
            url: &str,
            data_root: &Path,
            wake: Arc<dyn Fn() + Send + Sync>,
        ) -> Result<Self, String> {
            require_runtime()?;
            let app = crate::system::win32_impl::find_main_window(false);
            if app.is_null() {
                return Err("no app window".to_owned());
            }
            let com = ComApartment::enter()?;
            static NEXT: AtomicU32 = AtomicU32::new(1);
            let profile = data_root.join(format!(
                "{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&profile).map_err(|e| format!("player folder: {e}"))?;
            let shared = Rc::new(Shared {
                host: create_host_window(app)?,
                app,
                embed: url.to_owned(),
                controller: RefCell::new(None),
                frame: RefCell::new(None),
                events: RefCell::new(Vec::new()),
                size: Cell::new((0, 0)),
                visible: Cell::new(false),
                held: Cell::new(false),
                closed: Cell::new(false),
                loaded: Cell::new(false),
                wake,
            });
            // From here on `Drop` cleans up.
            let player = Self {
                shared: Rc::clone(&shared),
                profile,
                placement: None,
                _com: com,
            };
            start_environment(&shared, &player.profile)
                .map_err(|e| format!("start WebView2: {e}"))?;
            Ok(player)
        }

        pub(super) fn place(&mut self, placement: Option<&VideoPlacement>) {
            if self.placement.as_ref() == placement {
                return;
            }
            self.placement = placement.cloned();
            let s = &self.shared;
            let Some(p) = placement else {
                // SAFETY: `host` is our own child window.
                unsafe { ShowWindow(s.host, SW_HIDE) };
                s.visible.set(false);
                s.apply_layout();
                return;
            };
            let (w, h) = (
                (p.rect.right - p.rect.left).max(1),
                (p.rect.bottom - p.rect.top).max(1),
            );
            set_region(s.host, p);
            // SAFETY: `host` is our own child window; positions are client coordinates of
            // its parent. The call neither activates it nor keeps pointers.
            unsafe {
                SetWindowPos(
                    s.host,
                    HWND_TOP,
                    p.rect.left,
                    p.rect.top,
                    w,
                    h,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            if s.size.get() != (w, h) || !s.visible.get() {
                s.size.set((w, h));
                s.visible.set(true);
                s.apply_layout();
            }
            if let Some(controller) = s.controller() {
                // SAFETY: the controller is alive and used on its own thread.
                let _ = unsafe { controller.NotifyParentWindowPositionChanged() };
            }
        }

        pub(super) fn hold(&self, on: bool) {
            if self.shared.held.replace(on) != on {
                self.shared.apply_hold();
            }
        }

        pub(super) fn client_rect(&self) -> PixelRect {
            let mut rect = sys::RECT::default();
            // SAFETY: writes the client rectangle of the app window into `rect`.
            unsafe { GetClientRect(self.shared.app, &mut rect) };
            PixelRect {
                left: 0,
                top: 0,
                right: rect.right,
                bottom: rect.bottom,
            }
        }

        pub(super) fn focus_app(&self) {
            self.shared.focus_app();
        }

        pub(super) fn poll(&mut self) -> Vec<VideoPlayerEvent> {
            self.shared.events.take()
        }
    }

    impl Drop for Player {
        fn drop(&mut self) {
            self.shared.closed.set(true);
            self.shared.focus_app();
            self.shared.frame.borrow_mut().take();
            let controller = self.shared.controller.borrow_mut().take();
            if let Some(controller) = controller {
                // SAFETY: closes the browser on its own thread; this also drops the event
                // handlers and with them their references to `shared`.
                let _ = unsafe { controller.Close() };
            }
            // SAFETY: `host` is our own child window.
            unsafe { DestroyWindow(self.shared.host) };
            // The browser process lets go of its profile a moment later.
            let profile = std::mem::take(&mut self.profile);
            std::thread::spawn(move || {
                for _ in 0..60 {
                    if std::fs::remove_dir_all(&profile).is_ok() || !profile.exists() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
                tracing::warn!("video player profile could not be removed yet");
            });
        }
    }

    fn require_runtime() -> Result<(), String> {
        let mut version = PWSTR::null();
        // SAFETY: writes a CoTaskMem string into `version`, which `take_pwstr` frees.
        let found =
            unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version) };
        let version = take_pwstr(version);
        match found {
            Ok(()) if !version.is_empty() => Ok(()),
            _ => Err("the WebView2 runtime is not installed".to_owned()),
        }
    }

    /// # Safety
    ///
    /// Called by Windows with the arguments of a window message.
    unsafe extern "system" fn host_proc(
        hwnd: sys::HWND,
        msg: u32,
        wparam: sys::WPARAM,
        lparam: sys::LPARAM,
    ) -> sys::LRESULT {
        // SAFETY: passes the message on unchanged.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn create_host_window(app: sys::HWND) -> Result<sys::HWND, String> {
        // SAFETY: all pointers are static strings or outlive the calls. Registering the
        // class again fails harmlessly. The new window is a child of our own app window.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(ptr::null());
            let class = WNDCLASSW {
                lpfnWndProc: Some(host_proc),
                hInstance: instance,
                lpszClassName: CLASS_NAME.as_ptr(),
                hbrBackground: GetStockObject(BLACK_BRUSH),
                ..Default::default()
            };
            RegisterClassW(&class);
            CreateWindowExW(
                0,
                CLASS_NAME.as_ptr(),
                ptr::null(),
                WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                0,
                0,
                1,
                1,
                app,
                ptr::null_mut(),
                instance,
                ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(format!("video window: {}", std::io::Error::last_os_error()));
        }
        Ok(hwnd)
    }

    /// Cuts the window to its visible part minus everything that lies on top of it. Cut-out
    /// parts are neither painted nor clickable, so menus above the video work.
    fn set_region(host: sys::HWND, p: &VideoPlacement) {
        let local = |r: &PixelRect| {
            // SAFETY: creates a region from plain numbers.
            unsafe {
                CreateRectRgn(
                    r.left - p.rect.left,
                    r.top - p.rect.top,
                    r.right - p.rect.left,
                    r.bottom - p.rect.top,
                )
            }
        };
        let region = local(&p.clip);
        for hole in &p.holes {
            let hole = local(hole);
            // SAFETY: both regions are ours; `hole` is freed right after its only use.
            unsafe {
                CombineRgn(region, region, hole, RGN_DIFF);
                DeleteObject(hole);
            }
        }
        // SAFETY: on success the system owns `region`, else it is still ours to free.
        unsafe {
            if SetWindowRgn(host, region, 1) == 0 {
                DeleteObject(region);
            }
        }
    }

    fn start_environment(shared: &Rc<Shared>, profile: &Path) -> windows::core::Result<()> {
        let options = CoreWebView2EnvironmentOptions::default();
        // SAFETY: `options` is not shared yet.
        unsafe {
            // Play was already pressed in the app. No sign-in with the Windows account.
            options.set_additional_browser_arguments(
                "--autoplay-policy=no-user-gesture-required".to_owned(),
            );
            options.set_allow_single_sign_on_using_os_primary_account(false);
            options.set_exclusive_user_data_folder_access(true);
        }
        let options: ICoreWebView2EnvironmentOptions = options.into();
        let state = Rc::clone(shared);
        let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |result, environment| {
                let created = result
                    .and_then(|()| environment.ok_or_else(|| E_FAIL.into()))
                    .and_then(|environment| start_controller(&state, &environment));
                if let Err(e) = created {
                    state.fail("start WebView2", &e);
                }
                Ok(())
            },
        ));
        // SAFETY: the strings outlive the call; the handler is reference counted.
        unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                &HSTRING::from(profile.as_os_str()),
                &options,
                &handler,
            )
        }
    }

    fn start_controller(
        shared: &Rc<Shared>,
        environment: &ICoreWebView2Environment,
    ) -> windows::core::Result<()> {
        if shared.closed.get() {
            return Ok(());
        }
        let environment10: ICoreWebView2Environment10 = environment.cast()?;
        let state = Rc::clone(shared);
        let env = environment.clone();
        let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
            move |result, controller| {
                let ready = result
                    .and_then(|()| controller.ok_or_else(|| E_FAIL.into()))
                    .and_then(|controller| {
                        if state.closed.get() {
                            // SAFETY: the player was closed meanwhile; so is its browser.
                            return unsafe { controller.Close() };
                        }
                        *state.controller.borrow_mut() = Some(controller.clone());
                        load_video(&state, &env, &controller)
                    });
                if let Err(e) = ready {
                    state.fail("prepare player", &e);
                }
                Ok(())
            },
        ));
        // SAFETY: `host` lives until the player drops, which `closed` reports above.
        unsafe {
            let options = environment10.CreateCoreWebView2ControllerOptions()?;
            options.SetIsInPrivateModeEnabled(true)?;
            environment10.CreateCoreWebView2ControllerWithOptions(
                HWND(shared.host),
                &options,
                &handler,
            )
        }
    }

    /// Locks the browser down, then loads the embed page. Any failure stops before loading.
    fn load_video(
        shared: &Rc<Shared>,
        environment: &ICoreWebView2Environment,
        controller: &ICoreWebView2Controller,
    ) -> windows::core::Result<()> {
        // SAFETY: plain COM calls on the thread that owns the browser; strings and handlers
        // outlive the calls.
        unsafe {
            let webview = controller.CoreWebView2()?;
            restrict_settings(&webview)?;
            controller
                .cast::<ICoreWebView2Controller2>()?
                .SetDefaultBackgroundColor(COREWEBVIEW2_COLOR {
                    A: 255,
                    R: 0,
                    G: 0,
                    B: 0,
                })?;
            controller
                .cast::<ICoreWebView2Controller4>()?
                .SetAllowExternalDrop(false)?;
            serve_page(shared, environment, &webview)?;
            add_handlers(shared, &webview, controller)?;
            shared.apply_layout();
            shared.apply_hold();
            webview.Navigate(&HSTRING::from(PLAYER_PAGE))
        }
    }

    /// Answers [`PLAYER_PAGE`] from memory; no server is asked for it.
    ///
    /// # Safety
    ///
    /// Must run on the thread that owns the browser.
    unsafe fn serve_page(
        shared: &Rc<Shared>,
        environment: &ICoreWebView2Environment,
        webview: &ICoreWebView2,
    ) -> windows::core::Result<()> {
        let page = player_page(&shared.embed);
        let environment = environment.clone();
        let mut token = 0i64;
        // SAFETY: the handler is reference counted and runs on this thread; the stream
        // copies the page.
        unsafe {
            webview.AddWebResourceRequestedFilter(
                &HSTRING::from(PLAYER_PAGE),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
            )?;
            webview.add_WebResourceRequested(
                &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let body = SHCreateMemStream(Some(page.as_bytes()));
                    let response = environment.CreateWebResourceResponse(
                        body.as_ref(),
                        200,
                        w!("OK"),
                        w!("Content-Type: text/html; charset=utf-8"),
                    )?;
                    args.SetResponse(&response)
                })),
                &mut token,
            )
        }
    }

    /// # Safety
    ///
    /// Must run on the thread that owns the browser.
    unsafe fn restrict_settings(webview: &ICoreWebView2) -> windows::core::Result<()> {
        // SAFETY: plain setters, called on the browser's thread as required above.
        unsafe {
            let settings = webview.Settings()?;
            settings.SetAreDevToolsEnabled(false)?;
            settings.SetAreDefaultContextMenusEnabled(false)?;
            settings.SetAreHostObjectsAllowed(false)?;
            settings.SetIsWebMessageEnabled(false)?;
            settings.SetAreDefaultScriptDialogsEnabled(false)?;
            settings.SetIsStatusBarEnabled(false)?;
            settings.SetIsZoomControlEnabled(false)?;
            settings.SetIsBuiltInErrorPageEnabled(false)?;
            settings
                .cast::<ICoreWebView2Settings3>()?
                .SetAreBrowserAcceleratorKeysEnabled(false)?;
            let autofill: ICoreWebView2Settings4 = settings.cast()?;
            autofill.SetIsPasswordAutosaveEnabled(false)?;
            autofill.SetIsGeneralAutofillEnabled(false)
        }
    }

    /// # Safety
    ///
    /// Must run on the thread that owns the browser.
    unsafe fn add_handlers(
        shared: &Rc<Shared>,
        webview: &ICoreWebView2,
        controller: &ICoreWebView2Controller,
    ) -> windows::core::Result<()> {
        // The tokens are not needed: closing the controller removes every handler.
        let mut token = 0i64;
        // SAFETY: handlers are reference counted by the browser and run on this thread;
        // every out-pointer is a local, and `take_pwstr` frees the strings.
        unsafe {
            let state = Rc::clone(shared);
            webview.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut uri = PWSTR::null();
                    args.Uri(&mut uri)?;
                    let uri = take_pwstr(uri);
                    if uri != PLAYER_PAGE {
                        args.SetCancel(true)?;
                        let mut user = BOOL::default();
                        args.IsUserInitiated(&mut user)?;
                        state.open_link(user, uri);
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            webview.add_FrameNavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut uri = PWSTR::null();
                    args.Uri(&mut uri)?;
                    if !is_allowed_frame(&take_pwstr(uri)) {
                        args.SetCancel(true)?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            let state = Rc::clone(shared);
            webview.cast::<ICoreWebView2_4>()?.add_FrameCreated(
                &FrameCreatedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    state.frame.borrow_mut().get_or_insert(args.Frame()?);
                    Ok(())
                })),
                &mut token,
            )?;
            let state = Rc::clone(shared);
            webview.add_FrameNavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut ok = BOOL::default();
                    args.IsSuccess(&mut ok)?;
                    // Later failures are links that were followed and handled above.
                    if ok.as_bool() {
                        state.loaded.set(true);
                        if state.held.get() {
                            state.apply_hold();
                        }
                    } else if !state.loaded.get() {
                        state.fail("load video", &"YouTube could not be reached");
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            let state = Rc::clone(shared);
            webview.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    args.SetHandled(true)?;
                    let mut user = BOOL::default();
                    args.IsUserInitiated(&mut user)?;
                    let mut uri = PWSTR::null();
                    args.Uri(&mut uri)?;
                    state.open_link(user, take_pwstr(uri));
                    Ok(())
                })),
                &mut token,
            )?;
            webview.add_PermissionRequested(
                &PermissionRequestedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)
                })),
                &mut token,
            )?;
            webview.cast::<ICoreWebView2_4>()?.add_DownloadStarting(
                &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    args.SetCancel(true)?;
                    args.SetHandled(true)
                })),
                &mut token,
            )?;
            webview
                .cast::<ICoreWebView2_18>()?
                .add_LaunchingExternalUriScheme(
                    &LaunchingExternalUriSchemeEventHandler::create(Box::new(move |_, args| {
                        let Some(args) = args else { return Ok(()) };
                        args.SetCancel(true)
                    })),
                    &mut token,
                )?;
            let state = Rc::clone(shared);
            webview.add_ContainsFullScreenElementChanged(
                &ContainsFullScreenElementChangedEventHandler::create(Box::new(
                    move |webview, _| {
                        let Some(webview) = webview else {
                            return Ok(());
                        };
                        let mut on = BOOL::default();
                        webview.ContainsFullScreenElement(&mut on)?;
                        state.push(VideoPlayerEvent::Fullscreen(on.as_bool()));
                        Ok(())
                    },
                )),
                &mut token,
            )?;
            let state = Rc::clone(shared);
            webview.add_ProcessFailed(
                &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut kind = Default::default();
                    args.ProcessFailedKind(&mut kind)?;
                    // The browser restarts its other helper processes by itself.
                    if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                        || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                    {
                        state.fail("play video", &"the player stopped working");
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            // Tab out of the player leads back into the app.
            let state = Rc::clone(shared);
            controller.add_MoveFocusRequested(
                &MoveFocusRequestedEventHandler::create(Box::new(move |_, args| {
                    state.focus_app();
                    match args {
                        Some(args) => args.SetHandled(true),
                        None => Ok(()),
                    }
                })),
                &mut token,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_shows_only_the_privacy_player() {
        let embed = embed_url("dQw4w9WgXcQ").unwrap();
        let page = player_page(&embed);
        assert!(page.contains(&format!("<iframe src=\"{embed}\"")));
        assert!(page.contains("default-src 'none'; frame-src https://www.youtube-nocookie.com;"));
        assert_eq!(
            page.matches("http").count(),
            3,
            "http-equiv, the policy, the video"
        );
    }

    #[test]
    fn only_exact_video_ids_get_a_page() {
        assert_eq!(
            embed_url("dQw4w9WgXcQ").as_deref(),
            Some("https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ?autoplay=1&rel=0")
        );
        for bad in [
            "",
            "short",
            "dQw4w9WgXcQQ",
            "dQw4w9WgXc/",
            "../../evil1",
            "dQw4w9WgXc\n",
            "äääää1",
        ] {
            assert_eq!(embed_url(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn frames_stay_on_youtube() {
        for good in [
            "about:blank",
            "https://www.youtube-nocookie.com/embed/x",
            "https://googleads.g.doubleclick.net/pagead/x",
            "https://www.google.com/recaptcha",
        ] {
            assert!(is_allowed_frame(good), "{good}");
        }
        for bad in [
            "http://www.youtube.com/",
            "https://youtube.com.evil.example/",
            "https://evilyoutube.com/",
            "https://youtube.com@evil.example/",
            "https://youtube.com:8443/",
            r"https://evil.example\.youtube.com/",
            "data:text/html,x",
            "file:///C:/",
            "javascript:1",
        ] {
            assert!(!is_allowed_frame(bad), "{bad}");
        }
        assert!(https_host("https://en.wikipedia.org/wiki/Cat").is_some());
        assert!(https_host("https://a@evil.example/").is_none());
    }
}
