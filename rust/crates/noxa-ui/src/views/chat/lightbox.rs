//! A picture opened with a click, full size over the app (`chat-media-lightbox.js`).

use egui::{CursorIcon, Id, Sense};

/// Shows `picture` over everything else. Returns `true` when the user closes it: by a click,
/// or with Escape.
pub(super) fn render_lightbox(
    ctx: &egui::Context,
    picture: &egui::TextureHandle,
    name: &str,
) -> bool {
    let screen = ctx.content_rect().size() * 0.92;
    let size = picture.resolution_vec2();
    let scale = (screen.x / size.x).min(screen.y / size.y).min(1.0);
    let modal = egui::Modal::new(Id::unique("chat-lightbox"))
        .frame(egui::Frame::NONE)
        .show(ctx, |ui| {
            let resp = ui.add(
                egui::Image::new((picture.id(), size * scale))
                    .corner_radius(10)
                    .alt_text(name)
                    .sense(Sense::click()),
            );
            resp.on_hover_cursor(CursorIcon::ZoomOut).clicked()
        });
    modal.inner || modal.should_close()
}
