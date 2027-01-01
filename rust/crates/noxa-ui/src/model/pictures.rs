//! Pictures shown directly in messages (`image-thumbs.js`), and how moving ones run
//! (`chat-gif-playback.js`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use egui::{ColorImage, TextureHandle, TextureOptions};

use super::{AttachmentItem, ConversationKey};

/// Seconds without the keyboard focus after which moving pictures stop.
const STOP_AFTER: f64 = 60.0;
/// Pictures of one server that load at the same time.
const MAX_LOADING: usize = 3;
/// Memory for the decrypted pictures of one server.
const MAX_BYTES: usize = 192 << 20;

/// A picture seen this recently is on screen and stays, whatever the memory: it would load
/// again at once.
const ON_SCREEN: Duration = Duration::from_secs(2);

/// Largest picture that loads without a click (`chat-ui-attachments.js` INLINE_MAX_B64).
pub const MAX_INLINE_PICTURE_BYTES: u64 = 6 << 20;

/// `chat-ui-attachments.js` IMAGE_EXTS.
#[must_use]
pub fn is_picture_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, extension)| {
        ["png", "jpg", "jpeg", "gif", "webp"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

impl AttachmentItem {
    /// Whether the message shows this file as a picture instead of a card.
    #[must_use]
    pub fn shows_picture(&self) -> bool {
        is_picture_name(&self.file_name)
            && self.size_bytes <= MAX_INLINE_PICTURE_BYTES
            && self.upload_progress.is_none()
    }
}

/// A decoded picture. Clones share it, so a moving one runs only once.
#[derive(Clone)]
pub struct Picture(Arc<Mutex<Playback>>);

struct Playback {
    size: [usize; 2],
    bytes: usize,
    /// Empty once the texture of a picture that stands still exists.
    frames: Vec<(ColorImage, Duration)>,
    texture: Option<TextureHandle>,
    frame: usize,
    /// When the next frame is due.
    next: f64,
    last_focus: f64,
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Picture({:?})", self.resolution())
    }
}

impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Picture {
    /// `frames` with the time each one stays; one frame for a picture that stands still.
    /// `None` without frames.
    #[must_use]
    pub fn new(frames: Vec<(ColorImage, Duration)>) -> Option<Self> {
        Some(Self(Arc::new(Mutex::new(Playback {
            size: frames.first()?.0.resolution(),
            bytes: frames
                .iter()
                .map(|(image, _)| image.pixels().len() * 4)
                .sum(),
            frames,
            texture: None,
            frame: 0,
            next: 0.0,
            last_focus: 0.0,
        }))))
    }

    fn lock(&self) -> MutexGuard<'_, Playback> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn resolution(&self) -> [usize; 2] {
        self.lock().size
    }

    /// What to draw now, and a repaint for the next frame. A picture that is not drawn asks
    /// for nothing, so it stops outside the view.
    pub fn texture(&self, ctx: &egui::Context) -> TextureHandle {
        let (now, focused) = ctx.input(|i| (i.time, i.focused));
        let mut guard = self.lock();
        let p = &mut *guard;
        let texture = p.texture.get_or_insert_with(|| {
            let first = if p.frames.len() > 1 {
                p.next = now + p.frames[0].1.as_secs_f64();
                p.last_focus = now;
                p.frames[0].0.clone()
            } else {
                p.frames.pop().map(|(image, _)| image).unwrap_or_default()
            };
            ctx.load_texture("chat-picture", first, TextureOptions::LINEAR)
        });
        if focused {
            p.last_focus = now;
        }
        if p.frames.len() > 1
            && now - p.last_focus < STOP_AFTER
            && !crate::widgets::context_reduce_motion(ctx)
        {
            if now >= p.next {
                p.frame = (p.frame + 1) % p.frames.len();
                let (image, delay) = &p.frames[p.frame];
                texture.set(image.clone(), TextureOptions::LINEAR);
                p.next = now + delay.as_secs_f64();
            }
            ctx.request_repaint_after(Duration::from_secs_f64(p.next - now));
        }
        texture.clone()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PictureState {
    Loading,
    Ready(Picture),
    /// Tried again when the conversation is opened the next time.
    Failed,
}

/// Pictures in the messages of one server. Memory only.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Pictures {
    /// The conversation on screen. A picture belongs to the one it was loaded for.
    pub place: ConversationKey,
    entries: HashMap<(ConversationKey, String), (PictureState, Instant)>,
}

impl Pictures {
    /// The picture of an attachment on screen; `None` while others load first.
    pub fn show(&mut self, id: &str) -> Option<&PictureState> {
        let (state, used) = self.entries.get_mut(&(self.place.clone(), id.to_owned()))?;
        *used = Instant::now();
        Some(state)
    }

    /// Marks an unknown picture as loading. `false`: known, or others have to finish first.
    #[must_use]
    pub fn begin_load(&mut self, id: &str) -> bool {
        let loading = |(state, _): &&(PictureState, Instant)| *state == PictureState::Loading;
        let key = (self.place.clone(), id.to_owned());
        if self.entries.contains_key(&key)
            || self.entries.values().filter(loading).count() >= MAX_LOADING
        {
            return false;
        }
        self.entries
            .insert(key, (PictureState::Loading, Instant::now()));
        true
    }

    /// Stores the result, and forgets the pictures nobody saw for the longest time.
    pub fn finish(&mut self, place: &ConversationKey, id: &str, picture: Option<Picture>) {
        let loaded = (place.clone(), id.to_owned());
        let Some((state, _)) = self.entries.get_mut(&loaded) else {
            return;
        };
        *state = picture.map_or(PictureState::Failed, PictureState::Ready);
        let bytes = |state: &PictureState| match state {
            PictureState::Ready(picture) => picture.lock().bytes,
            _ => 0,
        };
        let mut total: usize = self.entries.values().map(|(state, _)| bytes(state)).sum();
        while total > MAX_BYTES {
            let oldest = self
                .entries
                .iter()
                .filter(|(key, (state, used))| {
                    **key != loaded && bytes(state) > 0 && used.elapsed() > ON_SCREEN
                })
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, (state, _))| (key.clone(), bytes(state)));
            let Some((key, size)) = oldest else { return };
            self.entries.remove(&key);
            total -= size;
        }
    }

    pub fn forget(&mut self, ids: &HashSet<String>) {
        self.entries.retain(|(_, id), _| !ids.contains(id));
    }

    pub fn forget_failures(&mut self) {
        self.entries
            .retain(|_, (state, _)| *state != PictureState::Failed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(side: usize, frames: usize) -> Picture {
        let image = ColorImage::filled([side, side], egui::Color32::WHITE);
        Picture::new(vec![(image, Duration::from_millis(100)); frames]).unwrap()
    }

    #[test]
    fn a_picture_moves_in_view_and_rests_without_focus_or_motion() {
        let ctx = egui::Context::default();
        let moving = picture(2, 3);
        let frame_at = |time: f64, focused: bool| {
            let input = egui::RawInput {
                time: Some(time),
                focused,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                let _ = moving.texture(ui.ctx());
            });
            out.textures_delta.clear();
            moving.lock().frame
        };
        assert_eq!(frame_at(1.0, true), 0);
        assert_eq!(frame_at(1.05, true), 0);
        assert_eq!(frame_at(1.11, true), 1);
        assert_eq!(frame_at(1.22, true), 2);
        assert_eq!(frame_at(1.33, true), 0);
        assert_eq!(frame_at(50.0, false), 1, "not at once");
        assert_eq!(frame_at(90.0, false), 1);
        assert_eq!(frame_at(91.0, true), 2, "goes on with the focus");
        crate::widgets::set_context_reduce_motion(&ctx, true);
        assert_eq!(frame_at(92.0, true), 2, "reduced motion");
    }

    #[test]
    fn only_a_few_load_at_once_and_the_oldest_make_room() {
        let mut pictures = Pictures::default();
        let here = ConversationKey::Nowhere;
        for id in ["a", "b", "c"] {
            assert!(pictures.begin_load(id));
        }
        assert!(!pictures.begin_load("a"), "loads already");
        assert!(!pictures.begin_load("d"), "three are enough");
        pictures.finish(&here, "a", None);
        assert!(pictures.begin_load("d"));
        assert!(!pictures.begin_load("a"), "failed");
        pictures.forget_failures();
        pictures.finish(&here, "gone", Some(picture(1, 1)));
        assert_eq!(pictures.entries.len(), 3);

        // 80 MB each: there is room for two.
        let large = || Some(picture(4500, 1));
        pictures.finish(&here, "b", large());
        pictures.finish(&here, "c", large());
        pictures.finish(&here, "d", large());
        assert_eq!(pictures.entries.len(), 3, "all are on screen");
        let ago = |secs| Instant::now().checked_sub(Duration::from_secs(secs));
        pictures
            .entries
            .get_mut(&(here.clone(), "b".to_owned()))
            .unwrap()
            .1 = ago(5).unwrap();
        pictures
            .entries
            .get_mut(&(here.clone(), "c".to_owned()))
            .unwrap()
            .1 = ago(9).unwrap();
        pictures.finish(&here, "d", large());
        assert!(pictures.show("c").is_none(), "seen the longest time ago");
        assert!(pictures.show("b").is_some() && pictures.show("d").is_some());
        pictures.place = ConversationKey::Channel(2);
        assert!(pictures.show("b").is_none(), "another conversation");
    }

    #[test]
    fn pictures_are_known_by_their_name() {
        assert!(is_picture_name("a.b.PNG") && is_picture_name("x.webp"));
        assert!(!is_picture_name("png") && !is_picture_name("a.svg"));
    }
}
