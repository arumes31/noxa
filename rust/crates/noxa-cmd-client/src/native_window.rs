//! Native GPU window host built on `eframe 0.38.1` (`glow`),
//! implementing [`DesktopWindowHost`] and driving [`ClientUiBridge`] inside a
//! frameless ADR-001 viewport (`1280×800`, min `960×600`, title `"noXa"`).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use egui::{
    CursorIcon, IconData, ResizeDirection, UserAttentionType, ViewportCommand, WindowLevel,
};
use noxa_client::desktop::{
    EMBEDDED_TRAY_ICON_192_PNG, WINDOW_TITLE, WindowControlBackend, normalize_window_opacity,
};
use noxa_client::security::external_url::external_url;
use noxa_client_updater::{
    Error as UpdaterError, UpdateWindowPlacement, WindowHandoff, WindowPlacementBackend,
};
use noxa_client_win32::Win32WindowPlacement;
use noxa_ui::UiAction;
use tracing::{error, info, warn};

use crate::bridge::ClientUiBridge;
use crate::host::{DesktopWindowHost, HeadlessRunSummary};
use crate::video_host::VideoHost;

/// Default ADR-001 initial window size in logical points.
pub const DEFAULT_WINDOW_SIZE: [f32; 2] = [1280.0, 800.0];
/// Default ADR-001 minimum window size in logical points.
pub const MIN_WINDOW_SIZE: [f32; 2] = [960.0, 600.0];
/// Tried in this order until a window opens.
#[cfg(windows)]
const RENDERERS: [eframe::Renderer; 2] = [eframe::Renderer::Glow, eframe::Renderer::Wgpu];
#[cfg(not(windows))]
const RENDERERS: [eframe::Renderer; 1] = [eframe::Renderer::Glow];
/// The processor draws the window: animations would keep every core busy.
static SOFTWARE_DRAWING: AtomicBool = AtomicBool::new(false);
/// Border width (in logical points) for frameless edge resize handles.
const RESIZE_EDGE_PX: f32 = 5.0;
/// Idle fallback event-poll cadence when visible; background `EventSink` and
/// local ratchet notifications wake repaints immediately via `egui::Context`.
const BACKGROUND_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Maximum entries kept in the in-memory opened URL/folder diagnostic buffers.
const MAX_OPEN_HISTORY: usize = 64;

/// Builds the ADR-001 frameless [`eframe::NativeOptions`] viewport
/// (`with_decorations(false)`, `1280×800`, min `960×600`).
///
/// Until a real OS tray icon backend is attached (`has_os_tray == true`),
/// starting minimized leaves the viewport visible on the OS taskbar (minimized
/// via [`ViewportCommand::Minimized(true)`] in [`EframeWindowHost::hide_to_tray`])
/// instead of hiding it invisibly with `with_visible(false)` so the user can
/// always restore the window from the taskbar.
#[must_use]
pub fn build_native_options(title: &str, start_hidden: bool) -> eframe::NativeOptions {
    build_native_options_with_tray(title, start_hidden, false)
}

/// Same as [`build_native_options`] with an explicit flag indicating whether a
/// real OS system tray icon is available to restore an invisibly hidden window.
#[must_use]
pub fn build_native_options_with_tray(
    title: &str,
    start_hidden: bool,
    has_os_tray: bool,
) -> eframe::NativeOptions {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(title)
        .with_decorations(false)
        .with_inner_size(DEFAULT_WINDOW_SIZE)
        .with_min_inner_size(MIN_WINDOW_SIZE);
    if let Some((width, height, rgba)) =
        noxa_client_win32::decode_png_rgba(EMBEDDED_TRAY_ICON_192_PNG)
    {
        viewport = viewport.with_icon(Arc::new(IconData {
            rgba,
            width,
            height,
        }));
    }
    if start_hidden && has_os_tray {
        viewport = viewport.with_visible(false).with_active(false);
    }
    eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    }
}

/// [`DesktopWindowHost`] implementation bridging `ClientUiBridge` and
/// `BridgeDesktopHooks` onto a native `eframe` GPU viewport via queued
/// [`egui::ViewportCommand`]s.
pub struct EframeWindowHost {
    title: String,
    has_os_tray: AtomicBool,
    window_control: Option<Arc<dyn WindowControlBackend>>,
    egui_ctx: Mutex<Option<egui::Context>>,
    pending_commands: Mutex<VecDeque<ViewportCommand>>,
    close_requested: AtomicBool,
    minimized: AtomicBool,
    maximized: AtomicBool,
    hidden: AtomicBool,
    always_on_top: AtomicBool,
    opacity: AtomicI32,
    focus_count: AtomicU64,
    flash_count: AtomicU64,
    drag_count: AtomicU64,
    opened_urls: Mutex<VecDeque<String>>,
    opened_folders: Mutex<VecDeque<PathBuf>>,
    update_window: OnceLock<WindowHandoff>,
}

impl Default for EframeWindowHost {
    fn default() -> Self {
        Self::new(WINDOW_TITLE)
    }
}

impl EframeWindowHost {
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            has_os_tray: AtomicBool::new(false),
            window_control: None,
            egui_ctx: Mutex::new(None),
            pending_commands: Mutex::new(VecDeque::new()),
            close_requested: AtomicBool::new(false),
            minimized: AtomicBool::new(false),
            maximized: AtomicBool::new(false),
            hidden: AtomicBool::new(false),
            always_on_top: AtomicBool::new(false),
            opacity: AtomicI32::new(100),
            focus_count: AtomicU64::new(0),
            flash_count: AtomicU64::new(0),
            drag_count: AtomicU64::new(0),
            opened_urls: Mutex::new(VecDeque::new()),
            opened_folders: Mutex::new(VecDeque::new()),
            update_window: OnceLock::new(),
        }
    }

    /// Configures whether a real OS system tray icon is available to restore a
    /// hidden window (defaults to `false`).
    #[must_use]
    pub fn with_os_tray(self, has_os_tray: bool) -> Self {
        self.has_os_tray.store(has_os_tray, Ordering::Release);
        self
    }

    /// Updates whether a real OS system tray icon actually initialized and is
    /// available to restore a hidden window.
    pub fn set_os_tray(&self, has_os_tray: bool) {
        self.has_os_tray.store(has_os_tray, Ordering::Release);
    }

    /// Attaches a platform [`WindowControlBackend`] (e.g. `Win32WindowControlBackend`
    /// on Windows) to enable real layered-window opacity and taskbar flashing.
    #[must_use]
    pub fn with_window_control(mut self, backend: Arc<dyn WindowControlBackend>) -> Self {
        self.window_control = Some(backend);
        self
    }

    /// Place of the previous version's window, used once when the window is made.
    pub fn set_update_window(&self, handoff: WindowHandoff) {
        let _ = self.update_window.set(handoff);
    }

    /// Reports whether a real OS system tray backend is attached.
    #[must_use]
    pub fn has_os_tray(&self) -> bool {
        self.has_os_tray.load(Ordering::Acquire)
    }

    /// Attaches the live `eframe` [`egui::Context`] so background calls to
    /// window commands immediately wake the event loop.
    pub fn attach_context(&self, ctx: egui::Context) {
        *self.egui_ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
    }

    /// Drains all queued [`ViewportCommand`]s to be sent on the UI thread.
    #[must_use]
    pub fn drain_viewport_commands(&self) -> Vec<ViewportCommand> {
        let mut queue = self
            .pending_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        queue.drain(..).collect()
    }

    /// Synchronizes the maximized flag observed from OS viewport state.
    pub fn sync_maximized_from_viewport(&self, maximized: bool) {
        self.maximized.store(maximized, Ordering::Release);
    }

    #[must_use]
    pub fn drag_count(&self) -> u64 {
        self.drag_count.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn opened_urls(&self) -> Vec<String> {
        self.opened_urls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn opened_folders(&self) -> Vec<PathBuf> {
        self.opened_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    fn enqueue(&self, cmd: ViewportCommand) {
        self.pending_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(cmd);
        if let Some(ctx) = self
            .egui_ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            ctx.request_repaint();
        }
    }
}

impl WindowPlacementBackend for EframeWindowHost {
    fn capture(&self) -> Result<Option<UpdateWindowPlacement>, UpdaterError> {
        Win32WindowPlacement.capture()
    }

    fn apply(&self, placement: UpdateWindowPlacement) -> Result<(), UpdaterError> {
        Win32WindowPlacement.apply(placement)?;
        if placement.maximized && !self.is_hidden() && !self.maximized.load(Ordering::Acquire) {
            self.toggle_maximize();
        }
        Ok(())
    }
}

impl DesktopWindowHost for EframeWindowHost {
    fn title(&self) -> &str {
        &self.title
    }

    fn minimize(&self) {
        self.minimized.store(true, Ordering::Release);
        self.enqueue(ViewportCommand::Minimized(true));
    }

    fn toggle_maximize(&self) -> bool {
        let prev = self.maximized.fetch_xor(true, Ordering::AcqRel);
        let next = !prev;
        self.enqueue(ViewportCommand::Maximized(next));
        next
    }

    fn close(&self) {
        self.close_requested.store(true, Ordering::Release);
        self.enqueue(ViewportCommand::Close);
    }

    fn focus(&self) {
        self.minimized.store(false, Ordering::Release);
        self.hidden.store(false, Ordering::Release);
        self.focus_count.fetch_add(1, Ordering::AcqRel);
        self.enqueue(ViewportCommand::Visible(true));
        self.enqueue(ViewportCommand::Minimized(false));
        self.enqueue(ViewportCommand::Focus);
    }

    fn hide_to_tray(&self) {
        if self.has_os_tray() {
            self.hidden.store(true, Ordering::Release);
            self.enqueue(ViewportCommand::Visible(false));
        } else {
            // Without a real OS tray icon, minimize to the taskbar rather than
            // hiding invisibly so the user can always restore the window.
            self.minimized.store(true, Ordering::Release);
            self.enqueue(ViewportCommand::Minimized(true));
        }
    }

    fn show_from_tray(&self) {
        self.hidden.store(false, Ordering::Release);
        self.minimized.store(false, Ordering::Release);
        self.enqueue(ViewportCommand::Visible(true));
        self.enqueue(ViewportCommand::Minimized(false));
        self.enqueue(ViewportCommand::Focus);
    }

    fn set_os_tray(&self, active: bool) {
        EframeWindowHost::set_os_tray(self, active);
    }

    fn set_opacity(&self, pct: i32) -> Result<(), String> {
        let Some(ref wc) = self.window_control else {
            return Err("native window opacity is not supported by eframe/winit".to_owned());
        };
        let normalized = normalize_window_opacity(pct);
        wc.set_window_opacity(normalized)?;
        self.opacity.store(normalized, Ordering::Release);
        Ok(())
    }

    fn set_always_on_top(&self, on: bool) {
        self.always_on_top.store(on, Ordering::Release);
        self.enqueue(ViewportCommand::WindowLevel(if on {
            WindowLevel::AlwaysOnTop
        } else {
            WindowLevel::Normal
        }));
    }

    fn start_drag(&self) {
        self.drag_count.fetch_add(1, Ordering::AcqRel);
        self.enqueue(ViewportCommand::StartDrag);
    }

    fn flash(&self) {
        self.flash_count.fetch_add(1, Ordering::AcqRel);
        if let Some(ref wc) = self.window_control {
            let _ = wc.flash_window_once();
        }
        self.enqueue(ViewportCommand::RequestUserAttention(
            UserAttentionType::Informational,
        ));
    }

    fn open_external_url(&self, url: &str) -> Result<(), String> {
        let validated =
            external_url(url).ok_or_else(|| format!("refused unsafe external URL: {url:?}"))?;
        {
            let mut history = self.opened_urls.lock().unwrap_or_else(|e| e.into_inner());
            while history.len() >= MAX_OPEN_HISTORY {
                history.pop_front();
            }
            history.push_back(validated.clone());
        }
        // Without a window nobody clicked. egui's own `open_url` does nothing here: eframe is
        // built without its `links` feature.
        if self
            .egui_ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            std::thread::spawn(move || {
                if let Err(err) = noxa_client_win32::open_web_page(&validated) {
                    warn!(%err, "could not open a link in the browser");
                }
            });
        }
        Ok(())
    }

    fn open_local_folder(&self, dir: &Path) -> Result<(), String> {
        let meta = std::fs::metadata(dir)
            .map_err(|e| format!("folder does not exist ({}): {e}", dir.display()))?;
        if !meta.is_dir() {
            return Err(format!("path is not a directory: {}", dir.display()));
        }
        let canon = std::fs::canonicalize(dir)
            .map_err(|e| format!("resolve folder ({}): {e}", dir.display()))?;
        #[cfg(target_os = "windows")]
        let mut cmd = {
            let target = normalize_windows_explorer_path(&canon);
            let mut c = Command::new(noxa_client::desktop::resolve_windows_explorer_path());
            c.arg(&target);
            c
        };
        #[cfg(target_os = "macos")]
        let mut cmd = {
            let mut c = Command::new("open");
            c.arg(&canon);
            c
        };
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let mut cmd = {
            let mut c = Command::new("xdg-open");
            c.arg(&canon);
            c
        };
        cmd.spawn()
            .map_err(|e| format!("failed to open local folder {}: {e}", canon.display()))?;
        let mut history = self
            .opened_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while history.len() >= MAX_OPEN_HISTORY {
            history.pop_front();
        }
        history.push_back(canon);
        Ok(())
    }

    fn is_close_requested(&self) -> bool {
        self.close_requested.load(Ordering::Acquire)
    }

    fn is_minimized(&self) -> bool {
        self.minimized.load(Ordering::Acquire)
    }

    fn is_maximized(&self) -> bool {
        self.maximized.load(Ordering::Acquire)
    }

    fn is_hidden(&self) -> bool {
        self.hidden.load(Ordering::Acquire)
    }

    fn is_always_on_top(&self) -> bool {
        self.always_on_top.load(Ordering::Acquire)
    }

    fn opacity(&self) -> i32 {
        self.opacity.load(Ordering::Acquire)
    }

    fn focus_count(&self) -> u64 {
        self.focus_count.load(Ordering::Acquire)
    }

    fn flash_count(&self) -> u64 {
        self.flash_count.load(Ordering::Acquire)
    }
}

/// `eframe::App` adapter driving [`ClientUiBridge`] and [`EframeWindowHost`].
pub struct NoxaEframeApp {
    bridge: Option<ClientUiBridge>,
    host: Arc<EframeWindowHost>,
    runtime: tokio::runtime::Handle,
    last_frame_at: Instant,
    summary: Arc<Mutex<HeadlessRunSummary>>,
    ctx_attached: bool,
    initial_opacity_applied: bool,
    window_icon_refreshed_on_focus: bool,
    prev_viewport_minimized: bool,
    video: VideoHost,
    on_first_frame: Option<Box<dyn FnOnce() + Send>>,
}

impl NoxaEframeApp {
    #[must_use]
    pub fn new(
        bridge: ClientUiBridge,
        host: Arc<EframeWindowHost>,
        runtime: tokio::runtime::Handle,
        summary: Arc<Mutex<HeadlessRunSummary>>,
    ) -> Self {
        Self {
            bridge: Some(bridge),
            host,
            runtime,
            last_frame_at: Instant::now(),
            summary,
            ctx_attached: false,
            initial_opacity_applied: false,
            window_icon_refreshed_on_focus: false,
            prev_viewport_minimized: false,
            video: VideoHost::default(),
            on_first_frame: None,
        }
    }

    /// Registers a one-shot callback fired immediately after the first
    /// successful frame render (used to defer post-update readiness
    /// confirmation until `eframe` GPU/window initialization succeeds).
    #[must_use]
    pub fn with_on_first_frame(mut self, callback: Box<dyn FnOnce() + Send>) -> Self {
        self.on_first_frame = Some(callback);
        self
    }

    /// Executes one UI render pass, flushes queued viewport commands, records
    /// frame stats, and triggers the deferred first-frame callback once.
    pub fn render_ui_frame(&mut self, ui: &mut egui::Ui) {
        let now = Instant::now();
        let dt_secs = now
            .saturating_duration_since(self.last_frame_at)
            .as_secs_f32()
            .clamp(1.0 / 240.0, 0.1);
        self.last_frame_at = now;

        let Some(bridge) = self.bridge.as_mut() else {
            return;
        };

        let _rt_guard = self.runtime.enter();

        let actions = bridge.render_ui(ui, dt_secs);
        let action_count = actions.len();
        for action in actions {
            bridge.dispatch_rendered_ui_action(action);
        }
        self.video.sync(ui.ctx(), bridge);
        let opacity = if self.initial_opacity_applied {
            self.host.opacity()
        } else {
            normalize_window_opacity(bridge.app().get_settings().window_opacity)
        };

        resize_edges(ui);

        self.flush_viewport_commands(ui.ctx());

        {
            let mut s = self.summary.lock().unwrap_or_else(|e| e.into_inner());
            s.frames_rendered += 1;
            s.total_actions_dispatched += action_count;
            s.close_requested = self.host.is_close_requested();
        }

        // Again in every frame: winit drops it when it shows the window or changes its style.
        self.initial_opacity_applied |= opacity == 100 || self.host.set_opacity(opacity).is_ok();

        if let Some(cb) = self.on_first_frame.take() {
            cb();
        }
    }

    fn flush_viewport_commands(&self, ctx: &egui::Context) {
        for cmd in self.host.drain_viewport_commands() {
            ctx.send_viewport_cmd(cmd);
        }
    }

    fn shutdown_bridge(&mut self) {
        let Some(mut bridge) = self.bridge.take() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        self.runtime.spawn(async move {
            bridge.shutdown().await;
            let _ = tx.send(());
        });
        if rx.recv_timeout(Duration::from_secs(10)).is_err() {
            warn!("eframe on_exit: timed out waiting for ClientUiBridge shutdown");
        }
    }
}

impl Drop for NoxaEframeApp {
    fn drop(&mut self) {
        self.shutdown_bridge();
    }
}

impl eframe::App for NoxaEframeApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.ctx_attached {
            self.host.attach_context(ctx.clone());
            if let Some(bridge) = self.bridge.as_ref() {
                bridge.attach_repaint_context(ctx.clone());
            }
            self.ctx_attached = true;
        }

        let Some(bridge) = self.bridge.as_mut() else {
            return;
        };

        let _rt_guard = self.runtime.enter();

        if let Some(maximized) = ctx.input(|i| i.viewport().maximized) {
            self.host.sync_maximized_from_viewport(maximized);
            bridge.ui_state_mut().window_maximized = maximized;
        }

        if ctx.input(|i| i.viewport().visible()) == Some(false) {
            self.video.window_hidden();
        }

        if let Some(minimized) = ctx.input(|i| i.viewport().minimized) {
            let became_minimized = minimized && !self.prev_viewport_minimized;
            self.prev_viewport_minimized = minimized;
            if became_minimized
                && self.host.has_os_tray()
                && bridge.app().get_settings().minimize_to_tray
            {
                ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                self.host.hide_to_tray();
                bridge.tray().mark_hidden();
            } else {
                self.host.minimized.store(minimized, Ordering::Release);
            }
        }

        if !self.window_icon_refreshed_on_focus && ctx.input(|i| i.viewport().focused == Some(true))
        {
            self.window_icon_refreshed_on_focus = true;
            bridge.tray().refresh_window_icon();
        }

        if ctx.input(|i| i.viewport().close_requested()) && !self.host.is_close_requested() {
            bridge.dispatch_ui_action(UiAction::WindowClose);
            if !self.host.is_close_requested() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            }
        }

        let drained = bridge.drain_events();
        {
            let mut s = self.summary.lock().unwrap_or_else(|e| e.into_inner());
            s.total_events_drained += drained;
            s.close_requested = self.host.is_close_requested();
        }

        self.flush_viewport_commands(ctx);

        if drained > 0 {
            ctx.request_repaint();
        } else {
            // Keep background poll running even while hidden in the system tray
            // so reconnect timers, periodic updates, and hotkey events never stall.
            ctx.request_repaint_after(BACKGROUND_POLL_INTERVAL);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.render_ui_frame(ui);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.video = VideoHost::default();
        self.shutdown_bridge();
        info!("noxa-client native eframe window closed");
    }
}

/// Starts the native `eframe 0.38.1` (`glow`) event loop for
/// `bridge` and returns the session frame/event summary once the window exits.
pub fn run_eframe_host(
    title: &str,
    start_hidden: bool,
    host: Arc<EframeWindowHost>,
    bridge: ClientUiBridge,
    runtime: tokio::runtime::Handle,
) -> Result<HeadlessRunSummary, String> {
    run_eframe_host_with_ready_hook(title, start_hidden, host, bridge, runtime, None)
}

/// Same as [`run_eframe_host`] with an optional one-shot callback invoked after
/// the first successful frame render.
pub fn run_eframe_host_with_ready_hook(
    title: &str,
    start_hidden: bool,
    host: Arc<EframeWindowHost>,
    bridge: ClientUiBridge,
    runtime: tokio::runtime::Handle,
    on_first_frame: Option<Box<dyn FnOnce() + Send>>,
) -> Result<HeadlessRunSummary, String> {
    noxa_ui::set_os_reduced_motion_provider(|| {
        SOFTWARE_DRAWING.load(Ordering::Relaxed) || noxa_client_win32::os_prefers_reduced_motion()
    });
    let summary = Arc::new(Mutex::new(HeadlessRunSummary {
        frames_rendered: 0,
        total_events_drained: 0,
        total_actions_dispatched: 0,
        close_requested: false,
    }));
    // Taken by the first window that opens.
    let mut parts = Some((bridge, runtime, on_first_frame));
    let mut result = Ok(());
    // `eframe` would panic, and no window could follow.
    let skipped = usize::from(cfg!(windows) && !noxa_client_win32::opengl_has_pixel_format());
    if skipped > 0 {
        warn!("OpenGL has no pixel format; drawing with Direct3D");
    }
    for renderer in RENDERERS.into_iter().skip(skipped) {
        if let Err(err) = &result {
            warn!(error = %err, "OpenGL does not work here; drawing with Direct3D");
        }
        let mut options = build_native_options_with_tray(title, start_hidden, host.has_os_tray());
        options.renderer = renderer;
        let (host, summary, parts_for_app) = (Arc::clone(&host), Arc::clone(&summary), &mut parts);
        let create: eframe::AppCreator<'_> = Box::new(move |cc| {
            let (bridge, runtime, on_first_frame) =
                parts_for_app.take().ok_or("the window was opened before")?;
            #[cfg(windows)]
            if let Some(gpu) = &cc.wgpu_render_state {
                let adapter = gpu.adapter.get_info();
                info!(name = %adapter.name, kind = ?adapter.device_type, "drawing with Direct3D");
                SOFTWARE_DRAWING.store(
                    adapter.device_type == eframe::wgpu::DeviceType::Cpu,
                    Ordering::Relaxed,
                );
            }
            host.attach_context(cc.egui_ctx.clone());
            bridge.attach_repaint_context(cc.egui_ctx.clone());
            // Frames keep running until the goodbye is spoken.
            bridge.app().ready_for_close_notifications();
            // Before the first frame, so the window does not jump.
            if let Some(handoff) = host.update_window.get()
                && let Err(err) = handoff.restore_once(&*host)
            {
                warn!(error = %err, "the window keeps its default place");
            }
            if start_hidden && !host.has_os_tray() && !host.is_minimized() {
                host.minimize();
            }
            let mut app = NoxaEframeApp::new(bridge, host, runtime, summary);
            if let Some(cb) = on_first_frame {
                app = app.with_on_first_frame(cb);
            }
            Ok(Box::new(app))
        });
        result = eframe::run_native(title, options, create);
        // An app that ran cannot start again.
        if result.is_ok() || parts.is_none() {
            break;
        }
    }

    if let Err(err) = result {
        error!(error = %err, "the window could not be opened");
        return Err(if parts.is_none() {
            format!("native eframe window host failed: {err}")
        } else {
            format!("The window could not be opened. A newer graphics driver may help.\n\n{err}")
        });
    }

    let final_summary = summary.lock().unwrap_or_else(|e| e.into_inner()).clone();
    Ok(final_summary)
}

/// Strips Windows `\\?\` verbatim path prefixes before passing a canonicalized
/// path to `explorer.exe` (`\\?\UNC\server\share` -> `\\server\share`,
/// `\\?\C:\...` -> `C:\...`), leaving non-verbatim paths unchanged.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn normalize_windows_explorer_path(path: &Path) -> PathBuf {
    noxa_client_updater::plain_windows_path(path)
}

/// Frameless windows have no OS resize border in winit; trigger edge resize
/// when the pointer hovers/presses within 5 logical points of any window edge.
fn resize_edges(ui: &egui::Ui) {
    if ui.ctx().egui_is_using_pointer() {
        return;
    }
    let rect = ui.max_rect();
    let Some(pos) = ui.input(|i| i.pointer.hover_pos()) else {
        return;
    };
    if ui.input(|i| i.viewport().maximized.unwrap_or(false)) {
        return;
    }
    let (l, r, t, b) = (
        pos.x < rect.left() + RESIZE_EDGE_PX,
        pos.x > rect.right() - RESIZE_EDGE_PX,
        pos.y < rect.top() + RESIZE_EDGE_PX,
        pos.y > rect.bottom() - RESIZE_EDGE_PX,
    );
    let (dir, cursor) = match (l, r, t, b) {
        (true, _, true, _) => (ResizeDirection::NorthWest, CursorIcon::ResizeNorthWest),
        (_, true, true, _) => (ResizeDirection::NorthEast, CursorIcon::ResizeNorthEast),
        (true, _, _, true) => (ResizeDirection::SouthWest, CursorIcon::ResizeSouthWest),
        (_, true, _, true) => (ResizeDirection::SouthEast, CursorIcon::ResizeSouthEast),
        (true, ..) => (ResizeDirection::West, CursorIcon::ResizeWest),
        (_, true, ..) => (ResizeDirection::East, CursorIcon::ResizeEast),
        (_, _, true, _) => (ResizeDirection::North, CursorIcon::ResizeNorth),
        (_, _, _, true) => (ResizeDirection::South, CursorIcon::ResizeSouth),
        _ => return,
    };
    ui.ctx().set_cursor_icon(cursor);
    if ui.input(|i| i.pointer.primary_pressed()) {
        ui.ctx()
            .send_viewport_cmd(ViewportCommand::BeginResize(dir));
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_windows_explorer_path;
    use std::path::{Path, PathBuf};

    #[test]
    fn normalize_windows_explorer_path_strips_verbatim_prefixes() {
        assert_eq!(
            normalize_windows_explorer_path(Path::new(r"\\?\C:\Users\Daniel\Downloads")),
            PathBuf::from(r"C:\Users\Daniel\Downloads")
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new(r"\\?\C:\")),
            PathBuf::from(r"C:\")
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new(r"\\?\UNC\fileserver\share\dir")),
            PathBuf::from(r"\\fileserver\share\dir")
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new(r"\\?\unc\fileserver\share")),
            PathBuf::from(r"\\fileserver\share")
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new(r"C:\Users\Daniel")),
            PathBuf::from(r"C:\Users\Daniel")
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new("/home/user/downloads")),
            PathBuf::from("/home/user/downloads")
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new(r"\\?\C:\数据")),
            PathBuf::from(r"C:\数据")
        );
        assert_eq!(
            normalize_windows_explorer_path(Path::new(r"\\?\UNC\服务器\共享")),
            PathBuf::from(r"\\服务器\共享")
        );
    }
}
