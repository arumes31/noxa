//! Native GPU window host built on `eframe 0.38.1` (`glow`),
//! implementing [`DesktopWindowHost`] and driving [`ClientUiBridge`] inside a
//! frameless ADR-001 viewport (`1280×800`, min `960×600`, title `"noXa"`).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{CursorIcon, ResizeDirection, UserAttentionType, ViewportCommand, WindowLevel};
use noxa_client::desktop::WINDOW_TITLE;
use noxa_client::security::external_url::external_url;
use noxa_ui::UiAction;
use tracing::{info, warn};

use crate::bridge::ClientUiBridge;
use crate::host::{DesktopWindowHost, HeadlessRunSummary};

/// Default ADR-001 initial window size in logical points.
pub const DEFAULT_WINDOW_SIZE: [f32; 2] = [1280.0, 800.0];
/// Default ADR-001 minimum window size in logical points.
pub const MIN_WINDOW_SIZE: [f32; 2] = [960.0, 600.0];
/// Border width (in logical points) for frameless edge resize handles.
const RESIZE_EDGE_PX: f32 = 5.0;
/// Idle fallback event-poll cadence when visible; background `EventSink` and
/// local ratchet notifications wake repaints immediately via `egui::Context`.
const BACKGROUND_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Maximum entries kept in the in-memory opened URL/folder diagnostic buffers.
const MAX_OPEN_HISTORY: usize = 64;

/// Builds the ADR-001 frameless [`eframe::NativeOptions`] viewport
/// (`with_decorations(false)`, `1280×800`, min `960×600`).
#[must_use]
pub fn build_native_options(title: &str, start_hidden: bool) -> eframe::NativeOptions {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(title)
        .with_decorations(false)
        .with_inner_size(DEFAULT_WINDOW_SIZE)
        .with_min_inner_size(MIN_WINDOW_SIZE);
    if start_hidden {
        viewport = viewport.with_visible(false);
    }
    eframe::NativeOptions {
        viewport,
        ..Default::default()
    }
}

/// [`DesktopWindowHost`] implementation bridging `ClientUiBridge` and
/// `BridgeDesktopHooks` onto a native `eframe` GPU viewport via queued
/// [`egui::ViewportCommand`]s.
pub struct EframeWindowHost {
    title: String,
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
        }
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
        self.hidden.store(true, Ordering::Release);
        self.enqueue(ViewportCommand::Visible(false));
    }

    fn show_from_tray(&self) {
        self.hidden.store(false, Ordering::Release);
        self.minimized.store(false, Ordering::Release);
        self.enqueue(ViewportCommand::Visible(true));
        self.enqueue(ViewportCommand::Minimized(false));
        self.enqueue(ViewportCommand::Focus);
    }

    fn set_opacity(&self, _pct: i32) -> Result<(), String> {
        Err("native window opacity is not supported by eframe/winit".to_owned())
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
        if let Some(ctx) = self
            .egui_ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            ctx.open_url(egui::OpenUrl::new_tab(validated));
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
        } else if !self.host.is_hidden() {
            ctx.request_repaint_after(BACKGROUND_POLL_INTERVAL);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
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

        resize_edges(ui);

        self.flush_viewport_commands(ui.ctx());

        let mut s = self.summary.lock().unwrap_or_else(|e| e.into_inner());
        s.frames_rendered += 1;
        s.total_actions_dispatched += action_count;
        s.close_requested = self.host.is_close_requested();
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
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
    let options = build_native_options(title, start_hidden);
    let summary = Arc::new(Mutex::new(HeadlessRunSummary {
        frames_rendered: 0,
        total_events_drained: 0,
        total_actions_dispatched: 0,
        close_requested: false,
    }));
    let summary_for_app = Arc::clone(&summary);
    let app_title = title.to_owned();

    let run_res = eframe::run_native(
        &app_title,
        options,
        Box::new(move |cc| {
            host.attach_context(cc.egui_ctx.clone());
            bridge.attach_repaint_context(cc.egui_ctx.clone());
            Ok(Box::new(NoxaEframeApp::new(
                bridge,
                host,
                runtime,
                summary_for_app,
            )))
        }),
    );

    if let Err(err) = run_res {
        return Err(format!("native eframe window host failed: {err}"));
    }

    let final_summary = summary.lock().unwrap_or_else(|e| e.into_inner()).clone();
    Ok(final_summary)
}

/// Strips Windows `\\?\` verbatim path prefixes before passing a canonicalized
/// path to `explorer.exe` (`\\?\UNC\server\share` -> `\\server\share`,
/// `\\?\C:\...` -> `C:\...`), leaving non-verbatim paths unchanged.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn normalize_windows_explorer_path(path: &Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(r"UNC\") {
            return PathBuf::from(format!(r"\\{}", &rest[4..]));
        }
        if rest.len() >= 3
            && rest.as_bytes()[0].is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':'
            && rest.as_bytes()[2] == b'\\'
        {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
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
    }
}
