//! The screen-share picker: what can be shared, with pictures that follow while
//! it is open, and which source is chosen at first (`native-share.js`:
//! `nativeSourceOptions`, `video-publication.js`: `openShareDialog`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use noxa_client::SharedSource;
use noxa_client::desktop::{NativeCaptureBackend, Source, WindowTarget};
use noxa_ui::{DialogState, ScreenShareSourceItem, SharePreview};

use super::ClientUiBridge;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::voice_session::lock;

const REFRESH: Duration = Duration::from_millis(1500);
/// Drawing takes time, so only so many get a picture.
const MAX_PICTURES: usize = 32;

/// The search for sources that runs, and the last one.
#[derive(Default)]
pub(super) struct PickerScan {
    running: Option<u64>,
    done: Option<Instant>,
    /// The source whose large picture was asked for.
    large: Option<String>,
}

/// What one search found.
#[derive(Debug, Default)]
pub struct ShareSources {
    pub items: Vec<ScreenShareSourceItem>,
    pub preview: Option<SharePreview>,
    pub error: Option<String>,
}

/// The source a picker ID means.
pub(super) fn source(id: &str) -> Option<Source> {
    let mut source = Source::default();
    if let Some(handle) = id.strip_prefix("window:") {
        source.window = handle.parse().ok().filter(|handle| *handle != 0)?;
    } else {
        source.monitor = id.strip_prefix("monitor:")?.parse().ok()?;
    }
    Some(source)
}

/// A running game covers its screen: those come first, and the one in front
/// before the others. The rest stays as Windows stacks it.
fn games_first(windows: &mut [WindowTarget], foreground: u64) {
    windows.sort_by_key(|w| match (w.fullscreen, w.handle == foreground) {
        (true, true) => 0,
        (true, false) => 1,
        _ => 2,
    });
}

fn scan(capture: &dyn NativeCaptureBackend, large: Option<&str>) -> ShareSources {
    if !capture.supported() {
        return ShareSources {
            error: Some("Screen capture is not supported on this platform.".to_owned()),
            ..ShareSources::default()
        };
    }
    let mut windows = capture.windows();
    games_first(&mut windows, capture.foreground_window());
    let monitors = capture.monitors().into_iter().map(|m| {
        let primary = if m.primary { " (Primary)" } else { "" };
        ScreenShareSourceItem {
            id: format!("monitor:{}", m.index),
            title: format!("Display {}{primary}", m.index + 1),
            is_display: true,
            primary: m.primary,
            width: u32::try_from(m.width).unwrap_or(0),
            height: u32::try_from(m.height).unwrap_or(0),
            ..ScreenShareSourceItem::default()
        }
    });
    let windows = windows.into_iter().map(|w| ScreenShareSourceItem {
        id: format!("window:{}", w.handle),
        title: if w.title.is_empty() {
            w.exe.clone()
        } else {
            w.title
        },
        app_name: w.exe,
        game: w.fullscreen,
        ..ScreenShareSourceItem::default()
    });
    let mut items: Vec<_> = monitors.chain(windows).collect();
    let drawn = items.iter().filter_map(|i| source(&i.id));
    let drawn: Vec<Source> = drawn.take(MAX_PICTURES).collect();
    let pictures = capture.thumbnails(&drawn, 320, 180, Duration::from_secs(1));
    let picture = |of: &Source, from: &std::collections::HashMap<Source, Vec<u8>>| {
        noxa_client_win32::decode_thumbnail_jpeg_rgba(from.get(of)?)
    };
    for item in &mut items {
        item.thumbnail_rgba = source(&item.id).and_then(|s| picture(&s, &pictures));
    }
    let preview = large.and_then(|id| {
        items.iter().find(|i| i.id == id)?;
        let of = source(id)?;
        let pictures =
            capture.thumbnails(std::slice::from_ref(&of), 1280, 720, Duration::from_secs(2));
        let (width, height, rgba) = picture(&of, &pictures)?;
        Some(SharePreview {
            source_id: id.to_owned(),
            width,
            height,
            rgba,
        })
    });
    ShareSources {
        items,
        preview,
        error: None,
    }
}

/// The source to choose when none is chosen or the chosen one (`gone`) ended:
/// what was shared last, else a running game, else the main screen.
fn preselect(
    items: &[ScreenShareSourceItem],
    last: Option<&SharedSource>,
    gone: Option<&str>,
) -> Option<String> {
    let window = match gone {
        Some(id) => id.starts_with("window:"),
        None => last.map_or_else(
            || items.iter().any(|i| !i.is_display && i.game),
            |l| l.window,
        ),
    };
    let of_kind = |window: bool| {
        let mut all = items.iter().filter(move |i| i.is_display != window);
        let last = last.filter(|l| l.window == window);
        let find = |fits: &dyn Fn(&ScreenShareSourceItem) -> bool| {
            let mut all = items.iter().filter(|i| i.is_display != window);
            all.find(|i| fits(i))
        };
        let app = |i: &ScreenShareSourceItem| {
            last.is_some_and(|l| !l.exe.is_empty() && l.exe.eq_ignore_ascii_case(&i.app_name))
        };
        let found = if window {
            find(&|i| app(i) && last.is_some_and(|l| l.title == i.title))
                .or_else(|| find(&app))
                .or_else(|| find(&|i| i.game))
        } else {
            let same = |i: &ScreenShareSourceItem| {
                last.is_some_and(|l| l.id == i.id && (l.width, l.height) == (i.width, i.height))
            };
            find(&same).or_else(|| find(&|i| i.primary))
        };
        found.or_else(|| all.next())
    };
    let found = of_kind(window).or_else(|| of_kind(!window));
    found.map(|i| i.id.clone())
}

impl ClientUiBridge {
    /// Opens the picker; `change`: for a share that runs, with its source and
    /// quality chosen.
    pub(super) fn open_share_picker(&mut self, change: bool) {
        let picker = &mut self.ui_state.screen_share_picker;
        if change {
            let generation = picker.scan_gen;
            picker.clone_from(&self.shared_options);
            picker.scan_gen = generation;
        } else {
            picker.selected_source_id = None;
            picker.region = None;
            picker.audio = Default::default();
            picker.window_audio = None;
        }
        self.ui_state.dialog = DialogState::ScreenSharePicker;
        self.action_refresh_screen_share_sources();
    }

    pub(super) fn action_refresh_screen_share_sources(&mut self) {
        let picker = &mut self.ui_state.screen_share_picker;
        picker.loading = true;
        picker.error = None;
        self.forget_share_sources();
        self.spawn_share_scan();
    }

    /// Also the answer to a search that still runs is void then.
    pub(super) fn forget_share_sources(&mut self) {
        let picker = &mut self.ui_state.screen_share_picker;
        picker.sources.clear();
        picker.preview = None;
        picker.scan_gen = picker.scan_gen.wrapping_add(1);
    }

    /// Every frame: the pictures of an open picker follow what they show.
    pub(super) fn poll_share_picker(&mut self) {
        let picker = &self.ui_state.screen_share_picker;
        if self.ui_state.dialog != DialogState::ScreenSharePicker
            || self.share_scan.running == Some(picker.scan_gen)
        {
            return;
        }
        let due = self
            .share_scan
            .done
            .is_none_or(|at| at.elapsed() >= REFRESH);
        if due || self.share_scan.large != picker.selected_source_id {
            self.spawn_share_scan();
        }
    }

    fn spawn_share_scan(&mut self) {
        let scan_gen = self.ui_state.screen_share_picker.scan_gen;
        let large = self.ui_state.screen_share_picker.selected_source_id.clone();
        self.share_scan = PickerScan {
            running: Some(scan_gen),
            done: None,
            large: large.clone(),
        };
        let capture = Arc::clone(&self.native_capture);
        let tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let found = tokio::task::spawn_blocking(move || scan(&*capture, large.as_deref()));
            let found = found.await.unwrap_or_else(|e| ShareSources {
                error: Some(format!("Failed to list capture sources: {e}")),
                ..ShareSources::default()
            });
            let outcome = BridgeAsyncOutcome::ScreenShareSourcesLoaded {
                scan_gen,
                found: Box::new(found),
            };
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint);
        });
    }

    pub(super) fn outcome_screen_share_sources_loaded(
        &mut self,
        scan_gen: u64,
        found: ShareSources,
    ) {
        let picker = &mut self.ui_state.screen_share_picker;
        if picker.scan_gen != scan_gen {
            return; // closed or started anew meanwhile
        }
        self.share_scan.running = None;
        self.share_scan.done = Some(Instant::now());
        picker.loading = false;
        picker.error = found.error;
        picker.sources = found.items;
        picker.scan_gen = picker.scan_gen.wrapping_add(1);
        let chosen = picker.selected_source_id.as_deref();
        if chosen.is_none_or(|id| !picker.sources.iter().any(|s| s.id == id)) {
            let settings = lock(&self.settings_snapshot);
            let last = settings.last_shared_source.as_ref();
            picker.selected_source_id = preselect(&picker.sources, last, chosen);
            // An area belongs to the screen it was drawn on.
            picker.region = None;
        }
        picker.preview = found
            .preview
            .filter(|p| Some(&p.source_id) == picker.selected_source_id.as_ref());
    }

    /// Chosen again when the picker opens the next time.
    pub(super) fn remember_shared_source(&mut self, id: &str) {
        let sources = &self.ui_state.screen_share_picker.sources;
        let Some(item) = sources.iter().find(|s| s.id == id) else {
            return;
        };
        let shared = SharedSource {
            window: !item.is_display,
            id: item.id.clone(),
            exe: item.app_name.clone(),
            title: item.title.clone(),
            width: item.width,
            height: item.height,
        };
        if lock(&self.settings_snapshot).last_shared_source.as_ref() == Some(&shared) {
            return;
        }
        let saved = self.try_change_settings(|s| s.last_shared_source = Some(shared.clone()));
        if let Err(error) = saved {
            tracing::warn!(%error, "the shared source was not remembered");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, title: &str, exe: &str) -> ScreenShareSourceItem {
        ScreenShareSourceItem {
            id: id.to_owned(),
            title: title.to_owned(),
            app_name: exe.to_owned(),
            is_display: id.starts_with("monitor:"),
            ..ScreenShareSourceItem::default()
        }
    }

    #[test]
    fn a_running_game_is_the_first_window() {
        let window = |handle, fullscreen| WindowTarget {
            handle,
            fullscreen,
            ..WindowTarget::default()
        };
        let mut windows = [
            window(1, false),
            window(2, true),
            window(3, false),
            window(4, true),
        ];
        games_first(&mut windows, 4);
        assert_eq!(windows.map(|w| w.handle), [4, 2, 1, 3]);
    }

    #[test]
    fn the_last_source_is_chosen_again_only_if_it_is_the_same() {
        let mut all = [
            item("monitor:0", "", ""),
            item("monitor:1", "", ""),
            item("window:5", "Inbox", "mail.exe"),
            item("window:6", "Level 1", "Game.exe"),
            item("window:7", "Level 2", "Game.exe"),
        ];
        all[1].primary = true;
        (all[0].width, all[0].height) = (1920, 1080);
        let choose = |all: &[_], last: Option<&SharedSource>, gone| {
            preselect(all, last, gone).unwrap_or_default()
        };
        assert_eq!(choose(&all, None, None), "monitor:1");
        let mut screen = SharedSource {
            id: "monitor:0".to_owned(),
            width: 1920,
            height: 1080,
            ..SharedSource::default()
        };
        assert_eq!(choose(&all, Some(&screen), None), "monitor:0");
        // Another screen got its number.
        screen.width = 800;
        assert_eq!(choose(&all, Some(&screen), None), "monitor:1");
        // A window has another number each time.
        let mut window = SharedSource {
            window: true,
            id: "window:99".to_owned(),
            exe: "game.exe".to_owned(),
            title: "Level 2".to_owned(),
            ..SharedSource::default()
        };
        assert_eq!(choose(&all, Some(&window), None), "window:7");
        window.title = "Level 3".to_owned();
        assert_eq!(choose(&all, Some(&window), None), "window:6");
        window.exe = "gone.exe".to_owned();
        assert_eq!(choose(&all, Some(&window), None), "window:5");
        all[3].game = true;
        assert_eq!(choose(&all, None, None), "window:6");
        assert_eq!(choose(&all, Some(&screen), None), "monitor:1");
        assert_eq!(choose(&all, Some(&window), None), "window:6");
        // A closed window is replaced by a window, if there is one.
        assert_eq!(choose(&all, None, Some("window:1")), "window:6");
        assert_eq!(choose(&all[..2], None, Some("window:1")), "monitor:1");
        assert_eq!(preselect(&[], None, None), None);
    }
}
