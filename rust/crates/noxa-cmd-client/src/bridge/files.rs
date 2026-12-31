//! Attachments of messages: reading references, preview, save and open.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use egui::ColorImage;
use noxa_client::app::App;
use noxa_client::app::chat_attachments::{
    AttachmentLocation, ERR_CHAT_ATTACHMENT_DESTINATION_EXISTS, safe_attachment_filename,
    split_file_ref, upload_error_stage, write_chat_attachment_atomically,
};
use noxa_client::app::conversations::conversation_attachment_location;
use noxa_client::app::files::{ERR_TRANSFER_CANCELED, mark_downloaded};
use noxa_client_win32::{decode_bounded_image_rgba, is_dangerous_file};
use noxa_ui::{
    AttachmentContent, AttachmentItem, AttachmentView, ChatMessageItem, FileKey,
    MAX_INLINE_PICTURE_BYTES, Picture, SaveState, ToastTone, is_picture_name,
    sanitize_display_text,
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::chat::current_view_scope;
use super::chat_tools::{ChatOutcome, Reporter, decode_peaks};
use super::{ChatScope, ClientUiBridge};

/// `attachment-preview.js` TEXT_EXTS.
const TEXT_EXTENSIONS: &[&str] = &[
    "txt", "md", "log", "csv", "tsv", "json", "yaml", "yml", "toml", "ini", "conf", "cfg", "xml",
    "go", "js", "mjs", "ts", "tsx", "jsx", "py", "rb", "rs", "java", "kt", "c", "h", "cpp", "hpp",
    "cs", "php", "sh", "bash", "ps1", "sql", "css", "scss", "html", "lua", "swift", "diff",
    "patch",
];
/// `attachment-preview.js` TEXT_MAX_B64, in bytes.
const MAX_TEXT_BYTES: usize = 384 * 1024;
const BAD_PICTURE: &str = "This picture is damaged or too large to show.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewKind {
    Image,
    Text,
}

fn preview_kind(item: &AttachmentItem) -> Option<PreviewKind> {
    let (_, extension) = item.file_name.rsplit_once('.')?;
    let extension = extension.to_lowercase();
    if is_picture_name(&item.file_name) {
        return Some(PreviewKind::Image);
    }
    let fits = item.size_bytes <= MAX_TEXT_BYTES as u64;
    (fits && TEXT_EXTENSIONS.contains(&extension.as_str())).then_some(PreviewKind::Text)
}

/// How much of a picture is decoded.
struct PictureLimits {
    /// Pictures with a longer side are refused before any pixel is decoded.
    source: u32,
    /// Size to keep, for still and for moving pictures.
    side: u32,
    moving_side: u32,
    moving_bytes: usize,
}

const IN_DIALOG: PictureLimits = PictureLimits {
    source: 16_384,
    side: 2048,
    moving_side: 640,
    moving_bytes: 128 << 20,
};
/// Loads without a click, so it costs less.
const IN_MESSAGE: PictureLimits = PictureLimits {
    source: 8192,
    side: 640,
    moving_side: 360,
    moving_bytes: 48 << 20,
};
/// Encryption adds a little to [`MAX_INLINE_PICTURE_BYTES`].
const MAX_INLINE_TRANSFER: i64 = (MAX_INLINE_PICTURE_BYTES + (64 << 10)) as i64;
const MAX_MOVING_PIXELS: u64 = 4096 * 4096;
const MAX_MOVING_FRAMES: usize = 2000;

fn decode_picture(bytes: &[u8], limits: &PictureLimits) -> Option<Picture> {
    let frames = decode_moving(bytes, limits).or_else(|| {
        let still = decode_bounded_image_rgba(bytes, limits.source, limits.side)?;
        Some(vec![(color_image(still), Duration::ZERO)])
    })?;
    Picture::new(frames)
}

fn color_image((width, height, pixels): (u32, u32, Vec<u8>)) -> ColorImage {
    ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &pixels)
}

/// The frames of a moving GIF or WebP; `None` for pictures that stand still.
/// shortcut: a very long one starts again before its end, decode while playing if that matters.
fn decode_moving(bytes: &[u8], limits: &PictureLimits) -> Option<Vec<(ColorImage, Duration)>> {
    use image::{AnimationDecoder as _, ImageDecoder as _, ImageFormat, codecs};
    let data = std::io::Cursor::new(bytes);
    let fits = |(w, h): (u32, u32)| {
        w.max(h) <= limits.source && u64::from(w) * u64::from(h) <= MAX_MOVING_PIXELS
    };
    let source = match image::guess_format(bytes).ok()? {
        ImageFormat::Gif => {
            let gif = codecs::gif::GifDecoder::new(data).ok()?;
            fits(gif.dimensions()).then(|| gif.into_frames())?
        }
        ImageFormat::WebP => {
            let webp = codecs::webp::WebPDecoder::new(data).ok()?;
            (webp.has_animation() && fits(webp.dimensions())).then(|| webp.into_frames())?
        }
        _ => return None,
    };
    let (mut frames, mut used) = (Vec::new(), 0);
    for frame in source.take(MAX_MOVING_FRAMES) {
        // A damaged end does not spoil the frames before it.
        let Ok(frame) = frame else { break };
        let delay = Duration::from(frame.delay());
        let mut picture = image::DynamicImage::ImageRgba8(frame.into_buffer());
        if picture.width().max(picture.height()) > limits.moving_side {
            picture = picture.thumbnail(limits.moving_side, limits.moving_side);
        }
        let picture = picture.into_rgba8();
        used += picture.len();
        if used > limits.moving_bytes {
            break;
        }
        let (width, height) = picture.dimensions();
        // Browsers do the same with files that name no useful time.
        let delay = if delay <= Duration::from_millis(10) {
            Duration::from_millis(100)
        } else {
            delay
        };
        frames.push((color_image((width, height, picture.into_raw())), delay));
    }
    (frames.len() > 1).then_some(frames)
}

/// Decodes a picture within fixed limits and shrinks it to `max_side`.
pub(super) fn decode_image(bytes: &[u8], max_side: u32) -> Result<ColorImage, String> {
    let still = decode_bounded_image_rgba(bytes, 16_384, max_side).ok_or(BAD_PICTURE)?;
    Ok(color_image(still))
}

/// Text for the preview; `None` for binary content (`decodeTextPreview`).
fn decode_text(bytes: &[u8]) -> Option<String> {
    if bytes.len() > MAX_TEXT_BYTES || bytes.contains(&0) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    Some(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// Says what went wrong with a file in words that help.
pub(super) fn friendly_file_error(error: &str) -> String {
    let error = match upload_error_stage(error) {
        Some(_) => error.split_once("] ").map_or(error, |(_, rest)| rest),
        None => error,
    };
    let lower = error.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    if error == ERR_TRANSFER_CANCELED {
        "Canceled.".to_owned()
    } else if error == ERR_CHAT_ATTACHMENT_DESTINATION_EXISTS {
        "A file with this name already exists there. Choose another name.".to_owned()
    } else if has(&["file not found"]) {
        "This file was deleted from the server.".to_owned()
    } else if has(&[
        "no space left",
        "not enough space",
        "disk is full",
        "os error 112",
    ]) {
        "The disk is full.".to_owned()
    } else if has(&["access is denied", "os error 5)", "os error 13"]) {
        "The system does not allow access to this file or folder.".to_owned()
    } else if has(&["permission denied"]) {
        "You do not have the right to use files here.".to_owned()
    } else {
        sanitize_display_text(error)
    }
}

/// What is needed to download one attachment. The key stays in memory.
#[derive(Clone)]
pub(super) struct AttachmentFetch {
    tab_id: String,
    id: String,
    location: AttachmentLocation,
    storage: String,
    key: String,
}

fn transfer_id(purpose: &str, id: &str) -> String {
    format!("chat-{purpose}-{id}")
}

impl AttachmentFetch {
    pub(super) async fn run(
        &self,
        app: &App,
        purpose: &str,
        on_progress: &(dyn Fn(i64) + Send + Sync),
    ) -> Result<Arc<[u8]>, String> {
        let id = transfer_id(purpose, &self.id);
        let (tab, at) = (&self.tab_id, self.location.clone());
        app.fetch_attachment_for_tab(tab, &id, at, &self.storage, &self.key, on_progress)
            .await
            .map(Arc::from)
    }

    /// Like [`Self::run`], with progress in the attachment view.
    async fn run_visibly(
        &self,
        app: &App,
        purpose: &str,
        report: &Reporter,
    ) -> Result<Arc<[u8]>, String> {
        let last = Mutex::new(None::<Instant>);
        self.run(app, purpose, &|received| {
            let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
            if last.is_none_or(|t| t.elapsed() > Duration::from_millis(100)) {
                *last = Some(Instant::now());
                report.try_send(ChatOutcome::FetchProgress {
                    tab_id: self.tab_id.clone(),
                    id: self.id.clone(),
                    received,
                });
            }
        })
        .await
    }
}

/// Parses `[file:storage#keyB64#meta#name]` tokens out of chat text into
/// [`AttachmentItem`] entries so raw file encryption keys never render in chat.
pub(super) fn extract_file_attachments(body: &str) -> (String, Vec<AttachmentItem>) {
    if !body.contains("[file:") {
        return (body.to_owned(), Vec::new());
    }
    let mut clean = String::with_capacity(body.len());
    let mut attachments = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find("[file:") {
        clean.push_str(&rest[..start]);
        let after = &rest[start + 6..];
        let Some(end) = after.find(']') else {
            // A cut-off token may still contain the key.
            if after.contains('#') {
                clean.push_str("[file]");
            } else {
                clean.push_str(&rest[start..]);
            }
            rest = "";
            break;
        };
        let capture = &after[..end];
        let (storage, key_b64, name, meta) = split_file_ref(capture);
        // A `#` left in the ID means that the token was incomplete.
        if !storage.is_empty() && !name.is_empty() && !storage.contains('#') {
            let is_voice = meta.duration_ms > 0;
            attachments.push(AttachmentItem {
                // Hashed, because it holds the key.
                id: Sha256::digest(capture)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect(),
                storage: storage.to_owned(),
                file_name: sanitize_display_text(name),
                size_bytes: u64::try_from(meta.size.max(0)).unwrap_or(0),
                is_voice_note: is_voice,
                duration_secs: is_voice.then(|| (meta.duration_ms as f32) / 1000.0),
                encrypted: !key_b64.is_empty(),
                key: FileKey(key_b64.to_owned()),
                peaks: decode_peaks(&meta.peaks),
                ..Default::default()
            });
        } else {
            clean.push_str("[file]");
        }
        rest = &after[end + 1..];
    }
    clean.push_str(rest);
    (clean.trim().to_owned(), attachments)
}

impl ClientUiBridge {
    pub(super) fn project_ft_progress(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let Some(id) = payload.get("id").and_then(Value::as_str) else {
            return;
        };
        let done = payload
            .get("transferred")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let total = payload.get("total").and_then(Value::as_f64).unwrap_or(0.0);
        let pct = if total > 0.0 {
            Some((done / total).clamp(0.0, 1.0) as f32)
        } else {
            None
        };
        let direction = payload
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or("upload");
        if let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) {
            let tab_id = self.ui_state.servers[idx].tab_id.clone();
            self.upload_progress(&tab_id, id, pct);
            let update_att = |msg: &mut ChatMessageItem| {
                for att in &mut msg.attachments {
                    if att.storage == id {
                        if direction == "download" {
                            att.download_progress = pct;
                        } else {
                            att.upload_progress = pct;
                        }
                    }
                }
            };
            for msg in &mut self.ui_state.servers[idx].messages {
                update_att(msg);
            }
            for ((tid, _), msgs) in &mut self.scoped_messages {
                if tid == &tab_id {
                    for msg in msgs {
                        update_att(msg);
                    }
                }
            }
        }
    }

    /// An attachment by its ID, the conversation in view first.
    fn find_attachment(&self, tab_id: &str, id: &str) -> Option<(ChatScope, AttachmentItem)> {
        let find = |messages: &[ChatMessageItem]| {
            let mut all = messages.iter().flat_map(|m| &m.attachments);
            all.find(|a| a.id == id).cloned()
        };
        let srv = self.ui_state.servers.iter().find(|s| s.tab_id == tab_id)?;
        if let Some(scope) = current_view_scope(srv)
            && let Some(item) = find(&srv.messages)
        {
            return Some((scope, item));
        }
        self.scoped_messages
            .iter()
            .filter(|((tab, _), _)| tab == tab_id)
            .find_map(|((_, scope), messages)| Some((scope.clone(), find(messages)?)))
    }

    pub(super) fn attachment_fetch(&self, tab_id: &str, id: &str) -> Option<AttachmentFetch> {
        let (scope, item) = self.find_attachment(tab_id, id)?;
        let srv = self.ui_state.servers.iter().find(|s| s.tab_id == tab_id)?;
        let channel = |channel_id| AttachmentLocation {
            channel_id,
            folder: String::new(),
        };
        let location = match scope {
            ChatScope::Channel(channel_id) => channel(channel_id),
            ChatScope::Dm(dm)
                if srv
                    .dm_conversations
                    .iter()
                    .any(|d| d.id == dm && d.is_group) =>
            {
                conversation_attachment_location(&dm).ok()?
            }
            ChatScope::Dm(_) => channel(0),
        };
        Some(AttachmentFetch {
            tab_id: tab_id.to_owned(),
            id: id.to_owned(),
            location,
            storage: item.storage,
            key: item.key.0,
        })
    }

    fn attachment_view(&mut self, tab_id: &str, id: &str) -> Option<&mut AttachmentView> {
        self.chat_tab_mut(tab_id)?
            .attachment_view
            .as_mut()
            .filter(|v| v.id == id)
    }

    pub(super) fn action_open_attachment(&mut self, id: String) {
        let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone()) else {
            return;
        };
        let (Some((_, item)), Some(fetch)) = (
            self.find_attachment(&tab_id, &id),
            self.attachment_fetch(&tab_id, &id),
        ) else {
            let text = "This file is not in a loaded conversation. Open its message first.";
            self.push_toast("File", text, ToastTone::Warn);
            return;
        };
        self.close_attachment();
        let kind = preview_kind(&item);
        if let Some(srv) = self.chat_tab_mut(&tab_id) {
            srv.attachment_view = Some(AttachmentView {
                id: id.clone(),
                name: item.file_name,
                size_bytes: item.size_bytes,
                encrypted: item.encrypted,
                content: match kind {
                    Some(_) => AttachmentContent::Loading(None),
                    None => AttachmentContent::Unsupported,
                },
                save: SaveState::Idle,
            });
        }
        let Some(kind) = kind else {
            return;
        };
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            let (content, bytes) = match fetch.run_visibly(&app, "open", &report).await {
                Ok(bytes) => {
                    let data = Arc::clone(&bytes);
                    let content = tokio::task::spawn_blocking(move || match kind {
                        PreviewKind::Image => decode_picture(&data, &IN_DIALOG).map_or_else(
                            || AttachmentContent::Failed(BAD_PICTURE.to_owned()),
                            AttachmentContent::Image,
                        ),
                        PreviewKind::Text => decode_text(&data)
                            .map_or(AttachmentContent::Unsupported, AttachmentContent::Text),
                    })
                    .await
                    .unwrap_or(AttachmentContent::Unsupported);
                    (content, Some(bytes))
                }
                Err(error) => (AttachmentContent::Failed(friendly_file_error(&error)), None),
            };
            report
                .send(ChatOutcome::Opened {
                    tab_id,
                    id,
                    content,
                    bytes,
                })
                .await;
        });
    }

    /// The view asks for a picture that came on screen. Only shown messages count: those of
    /// blocked people are kept, but hidden.
    pub(super) fn action_load_picture(&mut self, id: String) {
        let Some(srv) = self.ui_state.active_server() else {
            return;
        };
        let tab_id = srv.tab_id.clone();
        let place = srv.pictures.place.clone();
        let mut shown = srv.messages.iter().flat_map(|m| &m.attachments);
        let fetch = shown
            .any(|a| a.id == id && a.shows_picture())
            .then(|| self.attachment_fetch(&tab_id, &id))
            .flatten();
        let Some(fetch) = fetch else {
            if let Some(srv) = self.chat_tab_mut(&tab_id) {
                srv.pictures.finish(&place, &id, None);
            }
            return;
        };
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            // The message can lie about the size, or not name it.
            let too_large = tokio::sync::Notify::new();
            let watch = |received: i64| {
                if received > MAX_INLINE_TRANSFER {
                    too_large.notify_one();
                }
            };
            let fetched = tokio::select! {
                fetched = fetch.run(&app, "show", &watch) => fetched,
                () = too_large.notified() => Err("larger than announced".to_owned()),
            };
            let picture = match fetched {
                Ok(bytes) if bytes.len() as u64 <= MAX_INLINE_PICTURE_BYTES => {
                    tokio::task::spawn_blocking(move || decode_picture(&bytes, &IN_MESSAGE))
                        .await
                        .unwrap_or_default()
                }
                Ok(_) => None,
                Err(error) => {
                    tracing::debug!(%error, "a picture in a message did not load");
                    None
                }
            };
            report
                .send(ChatOutcome::PictureLoaded {
                    tab_id,
                    place,
                    id,
                    picture,
                })
                .await;
        });
    }

    pub(super) fn attachment_opened(
        &mut self,
        tab_id: String,
        id: String,
        content: AttachmentContent,
        bytes: Option<Arc<[u8]>>,
    ) {
        if let Some(view) = self.attachment_view(&tab_id, &id) {
            view.content = content;
            self.chat_tools.opened = bytes.map(|b| (tab_id, id, b));
        }
    }

    pub(super) fn fetch_progress(&mut self, tab_id: &str, id: &str, received: i64) {
        if let Some(view) = self.attachment_view(tab_id, id) {
            let share = (view.size_bytes > 0)
                .then(|| (received as f64 / view.size_bytes as f64).clamp(0.0, 1.0) as f32);
            if let SaveState::Saving(progress) = &mut view.save {
                *progress = share;
            } else if let AttachmentContent::Loading(progress) = &mut view.content {
                *progress = share;
            }
        }
    }

    pub(super) fn save_attachment(&mut self, id: String) {
        let Some(dialogs) = self.file_dialogs() else {
            return;
        };
        let Some(tab_id) = self.ui_state.active_server().map(|s| s.tab_id.clone()) else {
            return;
        };
        if self.attachment_view(&tab_id, &id).is_none() {
            self.action_open_attachment(id.clone());
        }
        let Some(view) = self.attachment_view(&tab_id, &id) else {
            return;
        };
        view.save = SaveState::Saving(None);
        let name = safe_attachment_filename(&view.name);
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        self.spawn_task(async move {
            let picked =
                // The folder may be on a network drive that is gone, which takes long.
                // A name that is taken there is asked for as well.
                tokio::task::spawn_blocking(move || match app.download_path(&name) {
                    Some(path) => Ok(Some(path)),
                    None => dialogs.save_file("Save attachment", &name),
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            let outcome = match picked {
                Ok(path) => ChatOutcome::SavePath { tab_id, id, path },
                Err(error) => ChatOutcome::Saved {
                    tab_id,
                    id,
                    result: Err(error),
                },
            };
            report.send(outcome).await;
        });
    }

    pub(super) fn save_to(&mut self, tab_id: &str, id: &str, path: Option<PathBuf>) {
        let opened = self
            .chat_tools
            .opened
            .as_ref()
            .filter(|(tab, file, _)| tab == tab_id && file == id)
            .map(|(_, _, bytes)| Arc::clone(bytes));
        let fetch = self.attachment_fetch(tab_id, id);
        // Closed or canceled while the dialog was open.
        let Some(view) = self
            .attachment_view(tab_id, id)
            .filter(|v| matches!(v.save, SaveState::Saving(_)))
        else {
            return;
        };
        let (Some(path), Some(fetch)) = (path, fetch) else {
            view.save = SaveState::Idle;
            return;
        };
        let (app, report) = (Arc::clone(&self.app), self.reporter());
        let (tab_id, id) = (tab_id.to_owned(), id.to_owned());
        self.spawn_task(async move {
            let bytes = match opened {
                Some(bytes) => Ok(bytes),
                None => fetch.run_visibly(&app, "save", &report).await,
            };
            let result = match bytes {
                Ok(bytes) => tokio::task::spawn_blocking(move || {
                    write_chat_attachment_atomically(&path, &bytes)?;
                    mark_downloaded(&path);
                    Ok(path)
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string())),
                Err(error) => Err(error),
            };
            report.send(ChatOutcome::Saved { tab_id, id, result }).await;
        });
    }

    pub(super) fn saved(&mut self, tab_id: &str, id: &str, result: Result<PathBuf, String>) {
        let message = match &result {
            Ok(_) => None,
            Err(error) => Some(friendly_file_error(error)),
        };
        if let Some(view) = self.attachment_view(tab_id, id) {
            view.save = match (result, message) {
                (Ok(path), _) => SaveState::Saved(path),
                (Err(_), message) => SaveState::Failed(message.unwrap_or_default()),
            };
        } else if let Some(message) = message
            && message != "Canceled."
        {
            self.push_toast("File not saved", &message, ToastTone::Error);
        }
    }

    pub(super) fn cancel_attachment(&mut self) {
        let Some(srv) = self.ui_state.active_server_mut() else {
            return;
        };
        let tab_id = srv.tab_id.clone();
        let Some(view) = &mut srv.attachment_view else {
            return;
        };
        let id = view.id.clone();
        if matches!(view.save, SaveState::Saving(_)) {
            view.save = SaveState::Idle;
        }
        if matches!(view.content, AttachmentContent::Loading(_)) {
            view.content = AttachmentContent::Failed("Canceled.".to_owned());
        }
        self.cancel_attachment_transfers(&tab_id, &id);
    }

    fn cancel_attachment_transfers(&self, tab_id: &str, id: &str) {
        for purpose in ["open", "save"] {
            let id = transfer_id(purpose, id);
            let _ = self.app.cancel_transfer_for_tab(tab_id, &id);
        }
    }

    /// Ends the preview; a save that runs already goes on.
    pub(super) fn close_attachment(&mut self) {
        self.chat_tools.opened = None;
        let Some(srv) = self.ui_state.active_server_mut() else {
            return;
        };
        let tab_id = srv.tab_id.clone();
        if let Some(view) = srv.attachment_view.take()
            && matches!(view.content, AttachmentContent::Loading(_))
        {
            let id = transfer_id("open", &view.id);
            let _ = self.app.cancel_transfer_for_tab(&tab_id, &id);
        }
    }

    pub(super) fn open_saved_file(&mut self, confirmed: bool) {
        let Some(view) = self
            .ui_state
            .active_server_mut()
            .and_then(|s| s.attachment_view.as_mut())
        else {
            return;
        };
        let path = match &view.save {
            SaveState::Saved(path) if !confirmed && is_dangerous_file(path) => {
                view.save = SaveState::ConfirmOpen(path.clone());
                return;
            }
            SaveState::Saved(path) => path.clone(),
            SaveState::ConfirmOpen(path) if confirmed => path.clone(),
            _ => return,
        };
        view.save = SaveState::Saved(path.clone());
        let Some(dialogs) = self.file_dialogs() else {
            return;
        };
        let report = self.reporter();
        self.spawn_task(async move {
            let result = tokio::task::spawn_blocking(move || dialogs.open_file(&path))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            report.send(ChatOutcome::OpenedFile(result)).await;
        });
    }

    pub(super) fn show_saved_file(&mut self) {
        let folder = self.ui_state.active_server().and_then(|srv| {
            match &srv.attachment_view.as_ref()?.save {
                SaveState::Saved(path) | SaveState::ConfirmOpen(path) => {
                    Some(path.parent()?.to_path_buf())
                }
                _ => None,
            }
        });
        if let Some(folder) = folder
            && let Err(error) = self.host.open_local_folder(&folder)
        {
            self.push_toast("Show in folder", &error, ToastTone::Error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_file_references_never_show_the_key() {
        const KEY: &str = "c2VjcmV0LWtleQ==";
        for broken in [
            format!("a [file:id1#{KEY}] b"),
            format!("a [file:#{KEY}#photo.png] b"),
            format!("a [file:id1#{KEY}#] b"),
            format!("a [file:id1#{KEY}#photo.png"),
        ] {
            let (text, files) = extract_file_attachments(&broken);
            assert!(text.starts_with("a [file]"), "{text}");
            assert!(!text.contains(KEY) && files.is_empty(), "{text} {files:?}");
        }
        let (_, files) = extract_file_attachments(&format!("[file:a#{KEY}#x.png][file:a#b#x.png]"));
        assert_eq!(files[0].storage, files[1].storage);
        assert_ne!(files[0].id, files[1].id, "another key is another file");
        assert!(!files[0].id.contains(KEY));
        let (text, _) = extract_file_attachments("plain [file: see below");
        assert_eq!(text, "plain [file: see below");
    }

    fn file(name: &str, size_bytes: u64) -> AttachmentItem {
        AttachmentItem {
            file_name: name.to_owned(),
            size_bytes,
            ..Default::default()
        }
    }

    struct NoDialogs(Mutex<Vec<String>>);

    impl noxa_client_win32::FileDialogs for NoDialogs {
        fn pick_files(
            &self,
            _: &str,
            _: noxa_client_win32::FileKind,
        ) -> Result<Vec<PathBuf>, String> {
            unreachable!()
        }
        fn pick_folder(&self, _: &str) -> Result<Option<PathBuf>, String> {
            unreachable!()
        }
        fn save_file(&self, _: &str, name: &str) -> Result<Option<PathBuf>, String> {
            self.0.lock().unwrap().push(name.to_owned());
            Ok(None)
        }
        fn open_file(&self, _: &std::path::Path) -> Result<(), String> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn saving_without_asking_stays_in_the_folder_and_overwrites_nothing() {
        let root = std::env::temp_dir().join(format!("noxa-save-{}", std::process::id()));
        let folder = root.join("downloads");
        std::fs::create_dir_all(&folder).unwrap();
        let dialogs = Arc::new(NoDialogs(Mutex::default()));
        let host = Arc::new(crate::host::HeadlessWindowHost::default());
        let mut cfg = crate::bridge::BridgeConfig::with_host(host);
        cfg.app_config.settings.download_folder = folder.to_string_lossy().into_owned();
        cfg.file_dialogs = Some(Arc::clone(&dialogs) as _);
        let mut bridge = ClientUiBridge::new(cfg);
        let item = AttachmentItem {
            id: "f".to_owned(),
            ..file("..\\../evil.exe", 5)
        };
        bridge.ui_state.servers = vec![noxa_ui::ServerTabState {
            tab_id: "t".to_owned(),
            active_channel_id: 2,
            messages: vec![ChatMessageItem {
                attachments: vec![item.clone()],
                ..Default::default()
            }],
            attachment_view: Some(AttachmentView {
                id: item.id,
                name: item.file_name,
                ..Default::default()
            }),
            ..Default::default()
        }];
        let bytes = Arc::from(&b"hello"[..]);
        bridge.chat_tools.opened = Some(("t".to_owned(), "f".to_owned(), bytes));

        let target = folder.join("evil.exe");
        // The second time the name is taken, so the user is asked and cancels.
        for expected in [SaveState::Saved(target.clone()), SaveState::Idle] {
            bridge.save_attachment("f".to_owned());
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                bridge.drain_events();
                let view = bridge.attachment_view("t", "f").unwrap();
                if !matches!(view.save, SaveState::Saving(_)) {
                    assert_eq!(view.save, expected);
                    break;
                }
                assert!(Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(std::fs::read(&target).unwrap(), b"hello");
        }
        assert_eq!(*dialogs.0.lock().unwrap(), ["evil.exe"]);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        #[cfg(windows)]
        {
            let mark = format!("{}:Zone.Identifier", target.display());
            assert!(std::fs::read_to_string(mark).unwrap().contains("ZoneId=3"));
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn only_safe_types_get_a_preview() {
        assert_eq!(preview_kind(&file("a.PNG", 9)), Some(PreviewKind::Image));
        assert_eq!(preview_kind(&file("a.rs", 9)), Some(PreviewKind::Text));
        assert_eq!(preview_kind(&file("a.log", 9_000_000)), None);
        assert_eq!(preview_kind(&file("a.exe", 9)), None);
        assert_eq!(preview_kind(&file("png", 9)), None);
    }

    #[test]
    fn text_previews_refuse_binary_content() {
        let text = decode_text(b"\xef\xbb\xbfa\r\nb\rc").unwrap();
        assert_eq!(text, "a\nb\nc");
        assert_eq!(decode_text(b"a\0b"), None);
        assert_eq!(decode_text(&[0xff, 0xfe]), None);
        assert_eq!(decode_text(&vec![b'a'; MAX_TEXT_BYTES + 1]), None);
    }

    #[test]
    fn pictures_are_shrunk_and_damage_is_reported() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::new(400, 100)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        assert_eq!(
            decode_image(png.get_ref(), 200).unwrap().resolution(),
            [200, 50]
        );
        assert!(decode_image(&png.get_ref()[..40], 200).is_err());
        assert!(decode_image(b"not a picture", 200).is_err());
    }

    #[test]
    fn moving_pictures_keep_their_frames_within_the_limits() {
        let gif = |count: usize, side: u32, ms: u32| {
            let mut out = Vec::new();
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut out);
            for n in 0..count {
                let color = image::Rgba([n as u8, 0, 0, 255]);
                let picture = image::RgbaImage::from_pixel(side, side, color);
                let delay = image::Delay::from_numer_denom_ms(ms, 1);
                let frame = image::Frame::from_parts(picture, 0, 0, delay);
                encoder.encode_frame(frame).unwrap();
            }
            drop(encoder);
            out
        };
        let frames = decode_moving(&gif(3, 800, 50), &IN_DIALOG).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[2].0.resolution(), [640, 640]);
        assert_eq!(frames[2].1, Duration::from_millis(50));
        let hasty = decode_moving(&gif(2, 4, 0), &IN_MESSAGE).unwrap();
        assert_eq!(hasty[0].1, Duration::from_millis(100));
        let long = gif(MAX_MOVING_FRAMES + 5, 1, 50);
        let frames = decode_moving(&long, &IN_MESSAGE).unwrap();
        assert_eq!(frames.len(), MAX_MOVING_FRAMES);
        let small = PictureLimits {
            moving_bytes: 4 * 4 * 4 * 2,
            ..IN_MESSAGE
        };
        assert_eq!(decode_moving(&gif(9, 4, 50), &small).unwrap().len(), 2);

        let flat = PictureLimits {
            source: 7,
            ..IN_MESSAGE
        };
        assert!(decode_moving(&gif(2, 8, 50), &flat).is_none(), "one side");
        assert!(decode_picture(&gif(2, 8, 50), &flat).is_none());

        assert!(decode_moving(&gif(1, 4, 50), &IN_DIALOG).is_none());
        let still = decode_picture(&gif(1, 4, 50), &IN_DIALOG).unwrap();
        assert_eq!(still.resolution(), [4, 4]);
        assert!(decode_picture(&gif(3, 4, 50)[..20], &IN_DIALOG).is_none());
        assert!(decode_picture(b"GIF89a", &IN_DIALOG).is_none());
    }

    #[test]
    fn errors_say_what_to_do() {
        for (error, text) in [
            ("file not found", "deleted from the server"),
            ("permission denied", "right to use files"),
            (
                "There is not enough space on the disk. (os error 112)",
                "disk is full",
            ),
            ("Access is denied. (os error 5)", "does not allow"),
            (ERR_CHAT_ATTACHMENT_DESTINATION_EXISTS, "another name"),
        ] {
            assert!(friendly_file_error(error).contains(text), "{error}");
        }
    }
}
