//! Keeps the inline video window (`noxa_client_win32::YouTubePlayer`) on the place the chat
//! view reserved for it.

use std::path::PathBuf;
use std::sync::Arc;

use egui::{Context, LayerId, Rect, Vec2, ViewportCommand};
use noxa_client_win32::{
    PixelRect, VideoPlacement, VideoPlayerEvent, YouTubePlayer, purge_player_data,
};
use noxa_ui::{PlayerArea, UiAction, VideoPlayer};

use crate::bridge::ClientUiBridge;

#[derive(Default)]
pub(crate) struct VideoHost {
    open: Option<(VideoPlayer, YouTubePlayer)>,
    fullscreen: bool,
    /// Window size of the full screen that is ending, until the window is small again.
    leaving: Option<Vec2>,
    /// On screen at the last look; it pauses once when it leaves the screen.
    playing: bool,
    purged: bool,
}

impl VideoHost {
    /// Opens, moves or closes the video. Call after every frame, on the window's thread.
    pub(crate) fn sync(&mut self, ctx: &Context, bridge: &mut ClientUiBridge) {
        if !std::mem::replace(&mut self.purged, true)
            && let Ok(root) = data_root(bridge)
        {
            purge_player_data(&root);
        }
        let (wanted, area) = bridge
            .ui_state_mut()
            .active_server_mut()
            .map(|srv| {
                let previews = &mut srv.link_previews;
                (previews.player.clone(), previews.player_area.take())
            })
            .unwrap_or_default();
        if self.open.as_ref().map(|(video, _)| video) != wanted.as_ref() {
            self.close(ctx);
        }
        let Some(video) = wanted else { return };
        if self.open.is_none() {
            match self.start(ctx, bridge, &video) {
                Ok(player) => self.open = Some((video.clone(), player)),
                Err(reason) => return self.give_up(ctx, bridge, &video, &reason),
            }
        }
        let Some((_, player)) = &mut self.open else {
            return;
        };
        for event in player.poll() {
            match event {
                VideoPlayerEvent::Fullscreen(on) => {
                    self.fullscreen = on;
                    self.leaving = (!on).then(|| ctx.content_rect().size());
                    ctx.send_viewport_cmd(ViewportCommand::Fullscreen(on));
                }
                VideoPlayerEvent::OpenExternal(url) => {
                    bridge.dispatch_ui_action(UiAction::OpenLinkUrl(url));
                }
                VideoPlayerEvent::Failed(reason) => {
                    return self.give_up(ctx, bridge, &video, &reason);
                }
            }
        }
        if self.fullscreen {
            let rect = player.client_rect();
            player.place(Some(&VideoPlacement {
                rect,
                clip: rect,
                holes: Vec::new(),
            }));
        } else {
            let on_screen = area.filter(|area| area.clip.is_positive());
            let leaving = self.leaving.is_some();
            if self
                .leaving
                .is_some_and(|full| full != ctx.content_rect().size())
            {
                // The large window showed the end of the chat, so the chat is there now.
                self.leaving = None;
                if let Some(srv) = bridge.ui_state_mut().active_server_mut() {
                    srv.link_previews.reveal_player = true;
                }
                ctx.request_repaint();
            }
            if on_screen.is_none() && !leaving && std::mem::take(&mut self.playing) {
                player.pause();
            }
            self.playing = on_screen.is_some() || leaving && self.playing;
            player.place(on_screen.and_then(|area| placement(ctx, &area)).as_ref());
            if ctx.input(|i| i.pointer.any_pressed()) {
                player.focus_app();
            }
        }
    }

    /// Pauses the video while the app window is minimized or in the tray.
    pub(crate) fn window_hidden(&mut self) {
        if let Some((_, player)) = &self.open
            && std::mem::take(&mut self.playing)
        {
            player.pause();
        }
    }

    /// Stops the video and closes its window.
    pub(crate) fn close(&mut self, ctx: &Context) {
        self.open = None;
        self.leaving = None;
        if std::mem::take(&mut self.fullscreen) {
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
        }
    }

    fn start(
        &self,
        ctx: &Context,
        bridge: &ClientUiBridge,
        video: &VideoPlayer,
    ) -> Result<YouTubePlayer, String> {
        let ctx = ctx.clone();
        YouTubePlayer::open(
            &video.video_id,
            &data_root(bridge)?,
            Arc::new(move || ctx.request_repaint()),
        )
    }

    /// Without a working player the video opens in the browser: play was pressed for it.
    fn give_up(
        &mut self,
        ctx: &Context,
        bridge: &mut ClientUiBridge,
        video: &VideoPlayer,
        reason: &str,
    ) {
        self.close(ctx);
        bridge.video_player_failed(reason);
        bridge.dispatch_ui_action(UiAction::OpenLinkUrl(video.url.clone()));
    }
}

fn data_root(bridge: &ClientUiBridge) -> Result<PathBuf, String> {
    Ok(bridge.app().config_dir()?.join("video-player"))
}

/// Where the video goes, or `None` when nothing of it can be seen. A native window always
/// covers what egui draws, so everything above the chat is cut out of it, and a dialog
/// hides it completely.
fn placement(ctx: &Context, area: &PlayerArea) -> Option<VideoPlacement> {
    let covering: Vec<Rect> = ctx.memory(|m| {
        if m.top_modal_layer().is_some() {
            return None;
        }
        let layers: Vec<LayerId> = m.layer_ids().collect();
        let own = layers.iter().position(|l| *l == area.layer)?;
        Some(
            layers[own + 1..]
                .iter()
                .filter(|l| m.areas().is_visible(l))
                .filter_map(|l| m.area_rect(l.id))
                .collect(),
        )
    })?;
    // Files dragged over the chat show where to drop them.
    if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
        return None;
    }
    let scale = ctx.pixels_per_point();
    Some(VideoPlacement {
        rect: pixels(area.rect, scale),
        clip: pixels(area.clip, scale),
        holes: covering
            .into_iter()
            .filter(|r| r.intersects(area.clip))
            .map(|r| pixels(r.expand(1.0), scale))
            .collect(),
    })
}

fn pixels(r: Rect, scale: f32) -> PixelRect {
    PixelRect {
        left: (r.left() * scale).round() as i32,
        top: (r.top() * scale).round() as i32,
        right: (r.right() * scale).round() as i32,
        bottom: (r.bottom() * scale).round() as i32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Area, Id, Order, pos2, vec2};

    #[test]
    fn menus_are_cut_out_and_dialogs_hide_the_video() {
        let ctx = Context::default();
        ctx.set_pixels_per_point(1.5);
        let rect = Rect::from_min_size(pos2(100.0, 100.0), vec2(320.0, 200.0));
        let mut layer = LayerId::background();
        for dialog in [false, true] {
            for _ in 0..2 {
                let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                    let ctx = ui.ctx().clone();
                    Area::new(Id::unique("chat"))
                        .order(Order::Background)
                        .fixed_pos(pos2(0.0, 0.0))
                        .show(&ctx, |ui| {
                            layer = ui.layer_id();
                            ui.allocate_space(vec2(600.0, 400.0));
                        });
                    Area::new(Id::unique("menu"))
                        .order(Order::Foreground)
                        .fixed_pos(pos2(150.0, 150.0))
                        .show(&ctx, |ui| ui.allocate_space(vec2(50.0, 40.0)));
                    if dialog {
                        egui::Modal::new(Id::unique("dialog")).show(&ctx, |ui| ui.label("x"));
                    }
                });
                out.textures_delta.clear();
            }
            let area = PlayerArea {
                rect,
                clip: rect,
                layer,
            };
            let placed = placement(&ctx, &area);
            assert_eq!(placed.is_none(), dialog);
            if let Some(p) = placed {
                assert_eq!((p.rect.left, p.rect.bottom), (150, 450));
                assert_eq!(p.holes.len(), 1);
                assert!(p.holes[0].left <= 225 && p.holes[0].right >= 300);
            }
        }
    }
}
