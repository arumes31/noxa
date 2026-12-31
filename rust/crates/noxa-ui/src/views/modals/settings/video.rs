//! Settings page: camera and video.

use egui::{CornerRadius, Ui};

use super::{
    SETTINGS_FEATURES, SYSTEM_DEFAULT, device_dropdown, labeled_slider, setting_row_gated,
};
use crate::model::UiState;
use crate::theme::Theme;
use crate::widgets::{BadgeTone, badge_pill, dropdown, toggle_switch};

/// Supported discrete camera FPS values matching `noxa-client/src/settings.rs::validate_settings`.
const SUPPORTED_CAMERA_FPS: &[i32] = &[0, 15, 30, 60];

/// Supported camera background effect modes (`OPT-086`).
const CAMERA_BACKGROUNDS: &[&str] = &["none", "blur", "replace"];

/// Supported built-in replacement scenes (`OPT-087`).
const CAMERA_SCENES: &[&str] = &["slate", "warm", "studio"];
const CAMERA_SCENES_WITH_CUSTOM: &[&str] = &["slate", "warm", "studio", "custom"];

fn camera_fps_label(fps: i32) -> &'static str {
    match fps {
        0 => "Auto",
        15 => "15 FPS",
        30 => "30 FPS",
        60 => "60 FPS",
        _ => "30 FPS",
    }
}

fn camera_background_label(mode: &str) -> &'static str {
    match mode {
        "blur" => "Blur background",
        "replace" => "Replace with scene",
        _ => "None",
    }
}

fn camera_scene_label(scene: &str) -> &'static str {
    match scene {
        "warm" => "Warm",
        "studio" => "Studio",
        "custom" => "Custom image",
        _ => "Slate",
    }
}

/// Resets the settings owned by this page to their defaults.
pub(super) fn reset_defaults(s: &mut noxa_client::Settings, def: noxa_client::Settings) {
    s.camera_device_id = def.camera_device_id;
    s.camera_fps = def.camera_fps;
    s.camera_background = def.camera_background;
    s.camera_background_scene = def.camera_background_scene;
    s.camera_mirror_preview = def.camera_mirror_preview;
    s.camera_blur_strength = def.camera_blur_strength;
    s.low_bandwidth = def.low_bandwidth;
}

pub(super) fn render(ui: &mut Ui, theme: &Theme, state: &mut UiState) {
    let c = &theme.colors;
    let draft = &mut state.settings_draft;
    let s = &mut draft.settings;
    let avail = SETTINGS_FEATURES.video_capture;

    if !avail {
        egui::Frame::NONE
            .fill(c.bg_panel)
            .stroke(c.border_stroke())
            .corner_radius(CornerRadius::same(theme.radius.md))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    badge_pill(ui, theme, "Not available yet", BadgeTone::Warn);
                    ui.label(
                        egui::RichText::new(
                            "Camera & Video controls are disabled until native video capture wiring lands.",
                        )
                        .size(theme.typography.xs)
                        .color(c.text_dim),
                    );
                });
            });
        ui.add_space(8.0);
    }

    let named = |name: &String| crate::voice_model::AudioDeviceItem {
        id: name.clone(),
        name: name.clone(),
    };
    let listed = draft.camera_devices.iter();
    let cameras: Vec<_> = listed.filter(|n| *n != SYSTEM_DEFAULT).map(named).collect();
    setting_row_gated(
        ui,
        theme,
        "Camera device",
        "Video capture device for camera streams.",
        avail,
        |ui| {
            if device_dropdown(ui, "set-camera-device", &mut s.camera_device_id, &cameras) {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Camera FPS",
        "Supported capture frame rates (Auto, 15, 30, or 60 FPS).",
        avail,
        |ui| {
            let mut fps = if SUPPORTED_CAMERA_FPS.contains(&s.camera_fps) {
                s.camera_fps
            } else {
                30
            };
            if dropdown(
                ui,
                theme,
                "set-camera-fps",
                &mut fps,
                SUPPORTED_CAMERA_FPS,
                camera_fps_label,
            ) {
                s.camera_fps = fps;
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Background effect",
        "Apply blur or a virtual backdrop behind your camera feed.",
        avail,
        |ui| {
            let mut bg = match s.camera_background.as_str() {
                "blur" => "blur",
                "replace" => "replace",
                _ => "none",
            };
            if dropdown(
                ui,
                theme,
                "set-camera-background",
                &mut bg,
                CAMERA_BACKGROUNDS,
                camera_background_label,
            ) {
                s.camera_background = bg.to_owned();
                draft.dirty = true;
            }
        },
    );
    if s.camera_background == "replace" {
        setting_row_gated(
            ui,
            theme,
            "Replacement scene",
            "Built-in backdrop used when Replace with scene is active.",
            avail,
            |ui| {
                let has_custom = s.camera_background_scene == "custom"
                    || !s.camera_background_image.trim().is_empty();
                let options = if has_custom {
                    CAMERA_SCENES_WITH_CUSTOM
                } else {
                    CAMERA_SCENES
                };
                let mut scene = match s.camera_background_scene.as_str() {
                    "warm" => "warm",
                    "studio" => "studio",
                    "custom" => "custom",
                    _ => "slate",
                };
                if dropdown(
                    ui,
                    theme,
                    "set-camera-scene",
                    &mut scene,
                    options,
                    camera_scene_label,
                ) {
                    s.camera_background_scene = scene.to_owned();
                    draft.dirty = true;
                }
            },
        );
    }
    setting_row_gated(
        ui,
        theme,
        "Mirror local camera preview",
        "Flip self-preview horizontally.",
        avail,
        |ui| {
            if toggle_switch(
                ui,
                theme,
                &mut s.camera_mirror_preview,
                "Mirror camera preview",
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Background blur strength",
        "Virtual camera blur radius (2-30).",
        avail,
        |ui| {
            if labeled_slider(
                ui,
                &mut s.camera_blur_strength,
                2..=30,
                "Background blur strength",
                None,
            )
            .changed()
            {
                draft.dirty = true;
            }
        },
    );
    setting_row_gated(
        ui,
        theme,
        "Low-bandwidth mode",
        "Reduce video bitrate on constrained links.",
        avail,
        |ui| {
            if toggle_switch(ui, theme, &mut s.low_bandwidth, "Low bandwidth mode").changed() {
                draft.dirty = true;
            }
        },
    );
}
