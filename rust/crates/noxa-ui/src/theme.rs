//! noXa native `egui` design-system tokens, themes, and local font registration.
//!
//! Ported from `client/frontend/src/style.css`, `workspace.css`, `midnight.css`,
//! `connect-splash.css`, `updater.css`, and `rust/spikes/ui-egui/src/main.rs`.
//! All fonts (`Sora`, `Outfit`, and `JetBrains Mono`) are embedded locally — zero
//! external CDN requests.

use std::collections::HashSet;
use std::io::Read as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use egui::{
    Color32, ColorImage, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Shadow,
    Stroke, TextFormat, TextStyle, Visuals,
    epaint::text::{
        FallbackRequest, FontInsert, FontPriority, FontProvider, Fonts, GlyphBitmap,
        GlyphRasterizer, InsertFontFamily, RasterizedGlyph, TextOptions, VariationCoords,
        ViewportKey, has_emoji_presentation,
    },
    style::{ScrollStyle, Selection, WidgetVisuals, Widgets},
};
use serde::{Deserialize, Serialize};

/// Embedded local variable font assets (`Sora`, `Outfit`, `JetBrains Mono`).
const FONT_SORA_LATIN: &[u8] = include_bytes!("../assets/fonts/Sora-latin-wght.ttf");
const FONT_SORA_LATIN_EXT: &[u8] = include_bytes!("../assets/fonts/Sora-latin-ext-wght.ttf");
const FONT_OUTFIT_LATIN: &[u8] = include_bytes!("../assets/fonts/Outfit-latin-wght.ttf");
const FONT_OUTFIT_LATIN_EXT: &[u8] = include_bytes!("../assets/fonts/Outfit-latin-ext-wght.ttf");
const FONT_JETBRAINS_MONO: &[u8] = include_bytes!("../assets/fonts/JetBrainsMono-latin-wght.ttf");

static OS_REDUCE_MOTION_PROVIDER: OnceLock<fn() -> bool> = OnceLock::new();

/// Register a platform callback (for example `noxa_client_win32::os_prefers_reduced_motion`)
/// used by [`os_prefers_reduced_motion`] while keeping `noxa-ui` `#![forbid(unsafe_code)]`.
pub fn set_os_reduced_motion_provider(provider: fn() -> bool) {
    let _ = OS_REDUCE_MOTION_PROVIDER.set(provider);
}

/// Query the host operating system's reduced-motion accessibility preference.
///
/// Honors `NOXA_REDUCE_MOTION` (`1`/`true`/`0`/`false`) as an explicit override,
/// otherwise delegates to the registered platform provider (if any).
pub fn os_prefers_reduced_motion() -> bool {
    if let Ok(val) = std::env::var("NOXA_REDUCE_MOTION") {
        let trimmed = val.trim();
        if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
            return true;
        }
        if trimmed == "0" || trimmed.eq_ignore_ascii_case("false") {
            return false;
        }
    }
    OS_REDUCE_MOTION_PROVIDER.get().is_some_and(|f| f())
}

/// 5-color deterministic Arctic avatar palette matching Go `workspace-ui.js`.
pub const AVATAR_PALETTE: [Color32; 5] = [
    rgb(0x70b7f5),
    rgb(0xaa92e8),
    rgb(0x73c590),
    rgb(0xec91b3),
    rgb(0xefb36f),
];

/// Deterministically map a user/channel key to one of the 5 Go avatar colors
/// using Go's exact `h = h * 31 + codepoint` hash (`workspace-ui.js:22-27`).
pub fn avatar_color_for_key(key: &str) -> Color32 {
    let mut hash: u32 = 0;
    for ch in key.chars() {
        hash = hash.wrapping_mul(31).wrapping_add(ch as u32);
    }
    AVATAR_PALETTE[(hash as usize) % AVATAR_PALETTE.len()]
}

/// Construct an opaque sRGB `Color32` from a 24-bit `0xRRGGBB` hex constant.
pub const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb(
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
    )
}

/// Parse a `#RRGGBB` or `RRGGBB` hex string into an opaque `Color32`.
pub fn parse_hex_color(raw: &str) -> Option<Color32> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let val = u32::from_str_radix(hex, 16).ok()?;
    Some(rgb(val))
}

/// Built-in noXa visual themes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeId {
    /// OLED Midnight (`midnight.css`) — default desktop palette.
    #[default]
    Midnight,
    /// Arctic / Classic Dark (`workspace.css`, `arctic-*.css`).
    ArcticDark,
    /// Deep Space Console Dark (`style.css` `:root`).
    ConsoleDark,
    /// Daylight theme (`updater.css` / `connect-splash.css` `data-theme="light"`).
    Light,
    /// High-Contrast theme (`data-theme="hc"`).
    HighContrast,
}

impl ThemeId {
    /// All built-in themes in display order.
    pub const ALL: &'static [ThemeId] = &[
        ThemeId::Midnight,
        ThemeId::ArcticDark,
        ThemeId::ConsoleDark,
        ThemeId::Light,
        ThemeId::HighContrast,
    ];

    /// Resolve a persisted `Settings::theme` string into a `ThemeId`.
    pub fn from_setting(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "midnight" | "oled" | "oled-midnight" | "" => Self::Midnight,
            "arctic" | "arctic-dark" | "arctic-night" | "dark" => Self::ArcticDark,
            "console" | "console-dark" | "classic" => Self::ConsoleDark,
            "light" | "daylight" => Self::Light,
            "hc" | "high-contrast" | "high_contrast" => Self::HighContrast,
            _ => Self::Midnight,
        }
    }

    /// Canonical string identifier matching `noxa-client` settings.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Midnight => "midnight",
            Self::ArcticDark => "arctic",
            Self::ConsoleDark => "console",
            Self::Light => "light",
            Self::HighContrast => "hc",
        }
    }

    /// Human-readable theme name for settings dropdowns.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Midnight => "OLED Midnight",
            Self::ArcticDark => "Arctic Night",
            Self::ConsoleDark => "Console Dark",
            Self::Light => "Light",
            Self::HighContrast => "High Contrast",
        }
    }

    /// Returns `true` for dark-mode themes.
    pub const fn is_dark(self) -> bool {
        !matches!(self, Self::Light)
    }
}

/// Semantic color palette tokens for all surfaces, text, borders, and signals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorTokens {
    pub bg: Color32,
    pub bg_raised: Color32,
    pub bg_panel: Color32,
    pub bg_hover: Color32,
    pub glass_bg: Color32,
    pub glass_border: Color32,
    pub border: Color32,
    pub border_accent: Color32,
    pub text: Color32,
    pub text_dim: Color32,
    pub text_faint: Color32,
    pub accent: Color32,
    pub accent_dim: Color32,
    pub on_accent: Color32,
    pub warn: Color32,
    pub danger: Color32,
    pub online: Color32,
    pub tab_online_dot: Color32,
    pub latency_good: Color32,
    pub live_badge: Color32,
    pub recording: Color32,
    pub close_hover: Color32,
    pub overlay_scrim: Color32,
    pub login_bg: Color32,
    pub login_card: Color32,
    pub login_field: Color32,
    pub login_border: Color32,
    pub login_accent: Color32,
}

impl ColorTokens {
    /// Return the palette for a built-in `ThemeId`.
    pub const fn for_theme(id: ThemeId) -> Self {
        match id {
            ThemeId::Midnight => Self {
                bg: rgb(0x03070a),
                bg_raised: rgb(0x070d12),
                bg_panel: rgb(0x0c141c),
                bg_hover: rgb(0x13222c),
                glass_bg: Color32::from_rgba_premultiplied(11, 18, 25, 224),
                glass_border: Color32::from_rgba_premultiplied(7, 29, 32, 34),
                border: rgb(0x20313e),
                border_accent: rgb(0x34d9ef),
                text: rgb(0xedf4f8),
                text_dim: rgb(0xb5c4d1),
                text_faint: rgb(0x8a9dad),
                accent: rgb(0x34d9ef),
                accent_dim: rgb(0x0b2833),
                on_accent: rgb(0x041319),
                warn: rgb(0xf2c078),
                danger: rgb(0xff8294),
                online: rgb(0x58d68d),
                tab_online_dot: rgb(0x73c590),
                latency_good: rgb(0x54dfac),
                live_badge: rgb(0xff5577),
                recording: rgb(0xff8f9c),
                close_hover: rgb(0xc42b1c),
                overlay_scrim: Color32::from_rgba_premultiplied(2, 8, 16, 170),
                login_bg: rgb(0x06151e),
                login_card: rgb(0x0a1e29),
                login_field: rgb(0x071923),
                login_border: rgb(0x294652),
                login_accent: rgb(0x61e3ef),
            },
            ThemeId::ArcticDark => Self {
                bg: rgb(0x101820),
                bg_raised: rgb(0x121c25),
                bg_panel: rgb(0x16212b),
                bg_hover: rgb(0x20313e),
                glass_bg: Color32::from_rgba_premultiplied(20, 29, 38, 226),
                glass_border: Color32::from_rgba_premultiplied(10, 30, 33, 36),
                border: rgb(0x2a3b49),
                border_accent: rgb(0x4ad8ed),
                text: rgb(0xe7edf3),
                text_dim: rgb(0xbbc8d4),
                text_faint: rgb(0x97a9ba),
                accent: rgb(0x4ad8ed),
                accent_dim: rgb(0x173e4a),
                on_accent: rgb(0x04121c),
                warn: rgb(0xf2c078),
                danger: rgb(0xff919d),
                online: rgb(0x5ee3a1),
                tab_online_dot: rgb(0x73c590),
                latency_good: rgb(0x5ee3a1),
                live_badge: rgb(0xff5577),
                recording: rgb(0xff8f9c),
                close_hover: rgb(0xc42b1c),
                overlay_scrim: Color32::from_rgba_premultiplied(2, 8, 16, 165),
                login_bg: rgb(0x06151e),
                login_card: rgb(0x0a1e29),
                login_field: rgb(0x071923),
                login_border: rgb(0x34535f),
                login_accent: rgb(0x61e3ef),
            },
            ThemeId::ConsoleDark => Self {
                bg: rgb(0x0b0e11),
                bg_raised: rgb(0x111417),
                bg_panel: rgb(0x1d2023),
                bg_hover: rgb(0x272a2e),
                glass_bg: Color32::from_rgba_premultiplied(20, 23, 26, 232),
                glass_border: Color32::from_rgba_premultiplied(0, 34, 36, 36),
                border: rgb(0x3a494b),
                border_accent: rgb(0x00f2ff),
                text: rgb(0xe1e2e7),
                text_dim: rgb(0xb9cacb),
                text_faint: rgb(0x849495),
                accent: rgb(0x00f2ff),
                accent_dim: rgb(0x0b2a30),
                on_accent: rgb(0x002022),
                warn: rgb(0xfeb700),
                danger: rgb(0xffb4ab),
                online: rgb(0x58d68d),
                tab_online_dot: rgb(0x73c590),
                latency_good: rgb(0x54dfac),
                live_badge: rgb(0xff5577),
                recording: rgb(0xff8f9c),
                close_hover: rgb(0xc42b1c),
                overlay_scrim: Color32::from_rgba_premultiplied(4, 7, 9, 195),
                login_bg: rgb(0x0b0e11),
                login_card: rgb(0x111417),
                login_field: rgb(0x0b0e11),
                login_border: rgb(0x3a494b),
                login_accent: rgb(0x00f2ff),
            },
            ThemeId::Light => Self {
                bg: rgb(0xf6fafd),
                bg_raised: rgb(0xeaf2f8),
                bg_panel: rgb(0xffffff),
                bg_hover: rgb(0xddecf5),
                glass_bg: Color32::from_rgba_premultiplied(235, 235, 235, 235),
                glass_border: Color32::from_rgba_premultiplied(2, 22, 26, 44),
                border: rgb(0xcfdde8),
                border_accent: rgb(0x0b7f95),
                text: rgb(0x10202e),
                text_dim: rgb(0x415668),
                text_faint: rgb(0x607486),
                accent: rgb(0x0b7f95),
                accent_dim: rgb(0xd4edf3),
                on_accent: rgb(0xffffff),
                warn: rgb(0xa85f00),
                danger: rgb(0xc42b3c),
                online: rgb(0x1b8a5a),
                tab_online_dot: rgb(0x1b8a5a),
                latency_good: rgb(0x1b8a5a),
                live_badge: rgb(0xd93055),
                recording: rgb(0xd93055),
                close_hover: rgb(0xc42b1c),
                overlay_scrim: Color32::from_rgba_premultiplied(16, 32, 46, 110),
                login_bg: rgb(0xeaf2f8),
                login_card: rgb(0xffffff),
                login_field: rgb(0xf6fafd),
                login_border: rgb(0xcfdde8),
                login_accent: rgb(0x0b7f95),
            },
            ThemeId::HighContrast => Self {
                bg: rgb(0x000000),
                bg_raised: rgb(0x000000),
                bg_panel: rgb(0x151515),
                bg_hover: rgb(0x282828),
                glass_bg: rgb(0x101010),
                glass_border: rgb(0xffffff),
                border: rgb(0xffffff),
                border_accent: rgb(0x9fe3ff),
                text: rgb(0xffffff),
                text_dim: rgb(0xf0f4f8),
                text_faint: rgb(0xd4dde6),
                accent: rgb(0x9fe3ff),
                accent_dim: rgb(0x183440),
                on_accent: rgb(0x000000),
                warn: rgb(0xffd452),
                danger: rgb(0xff7a8a),
                online: rgb(0x6cffb0),
                tab_online_dot: rgb(0x6cffb0),
                latency_good: rgb(0x6cffb0),
                live_badge: rgb(0xff4d6d),
                recording: rgb(0xff7a8a),
                close_hover: rgb(0xd92b2b),
                overlay_scrim: Color32::from_rgba_premultiplied(0, 0, 0, 215),
                login_bg: rgb(0x000000),
                login_card: rgb(0x121212),
                login_field: rgb(0x000000),
                login_border: rgb(0xffffff),
                login_accent: rgb(0x9fe3ff),
            },
        }
    }

    /// Apply an optional custom `#RRGGBB` accent override from user settings.
    pub fn with_accent_override(mut self, custom_hex: &str) -> Self {
        if let Some(accent) = parse_hex_color(custom_hex) {
            self.accent = accent;
            self.border_accent = accent;
            self.login_accent = accent;
            self.accent_dim = blend(self.bg_panel, accent, 0.22);
            let luma = 0.2126 * f32::from(accent.r())
                + 0.7152 * f32::from(accent.g())
                + 0.0722 * f32::from(accent.b());
            self.on_accent = if luma > 135.0 {
                rgb(0x041319)
            } else {
                Color32::WHITE
            };
        }
        self
    }

    /// Convenience 1px border stroke.
    pub const fn border_stroke(&self) -> Stroke {
        Stroke {
            width: 1.0,
            color: self.border,
        }
    }

    /// Convenience 1px accent border stroke.
    pub const fn accent_stroke(&self) -> Stroke {
        Stroke {
            width: 1.0,
            color: self.border_accent,
        }
    }
}

/// Linearly blend two opaque sRGB colors (`t` in `0.0..=1.0`).
pub fn blend(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 {
        (f32::from(x) * (1.0 - t) + f32::from(y) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

/// Adjust a server-supplied role hex color so it stays legible against
/// the current theme's panel/raised surfaces (lifts near-black colors on
/// dark themes and darkens near-white/pastel colors on light themes).
pub fn readable_role_color(role_col: Color32, theme: &Theme) -> Color32 {
    let luma = 0.2126 * (f32::from(role_col.r()) / 255.0)
        + 0.7152 * (f32::from(role_col.g()) / 255.0)
        + 0.0722 * (f32::from(role_col.b()) / 255.0);
    if theme.id.is_dark() {
        if luma < 0.40 {
            let t = ((0.40 - luma) / 0.40).clamp(0.25, 0.78);
            blend(role_col, theme.colors.text, t)
        } else {
            role_col
        }
    } else if luma > 0.55 {
        let t = ((luma - 0.55) / 0.45).clamp(0.30, 0.78);
        blend(role_col, theme.colors.text, t)
    } else {
        role_col
    }
}

/// Spacing and layout dimension tokens matching `midnight.css` and `workspace.css`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpacingTokens {
    pub xs: f32,
    pub sm: f32,
    pub md: f32,
    pub lg: f32,
    pub xl: f32,
    pub top_bar_height: f32,
    pub sidebar_width: f32,
    pub details_width: f32,
    pub row_gap: f32,
    pub composer_min_height: f32,
}

impl Default for SpacingTokens {
    fn default() -> Self {
        Self {
            xs: 4.0,
            sm: 6.0,
            md: 10.0,
            lg: 14.0,
            xl: 20.0,
            top_bar_height: 44.0,
            sidebar_width: 270.0,
            details_width: 280.0,
            row_gap: 2.0,
            composer_min_height: 54.0,
        }
    }
}

/// Corner radius tokens across surfaces, buttons, pills, and cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RadiusTokens {
    pub xs: u8,
    pub sm: u8,
    pub md: u8,
    pub lg: u8,
    pub xl: u8,
    pub pill: u8,
}

impl Default for RadiusTokens {
    fn default() -> Self {
        Self {
            xs: 3,
            sm: 4,
            md: 7,
            lg: 10,
            xl: 14,
            pill: 99,
        }
    }
}

/// Typography scale tokens (`ui_font_size` defaults to `14.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TypographyTokens {
    pub base_size: f32,
    pub xs: f32,
    pub sm: f32,
    pub body: f32,
    pub md: f32,
    pub lg: f32,
    pub xl: f32,
    pub display: f32,
    pub line_height_ratio: f32,
    pub use_mono_body: bool,
    pub use_display_body: bool,
}

impl TypographyTokens {
    /// Build a typography scale derived from the user's base font size (`10..=24` px).
    pub fn from_base_size(px: i32, ui_font: &str) -> Self {
        let base = (px.clamp(10, 24)) as f32;
        let scale = base / 14.0;
        Self {
            base_size: base,
            xs: (11.0 * scale).round(),
            sm: (12.0 * scale).round(),
            body: base,
            md: (15.0 * scale).round(),
            lg: (18.0 * scale).round(),
            xl: (22.0 * scale).round(),
            display: (30.0 * scale).round(),
            line_height_ratio: 1.65,
            use_mono_body: ui_font.eq_ignore_ascii_case("jetbrains"),
            use_display_body: ui_font.eq_ignore_ascii_case("sora"),
        }
    }

    /// Primary body `FontFamily` respecting the user's font preference.
    pub fn body_family(&self) -> FontFamily {
        if self.use_mono_body {
            FontFamily::Monospace
        } else if self.use_display_body {
            FontFamily::Name(Arc::from("display"))
        } else {
            FontFamily::Proportional
        }
    }

    /// Body `FontId` at the given pixel size (Regular 400).
    pub fn body_font(&self, size: f32) -> FontId {
        FontId::new(size, self.body_family())
    }

    /// Medium (500) `FontId` at the given pixel size.
    pub fn medium_font(&self, size: f32) -> FontId {
        if self.use_mono_body {
            FontId::new(size, FontFamily::Name(Arc::from("mono-medium")))
        } else if self.use_display_body {
            FontId::new(size, FontFamily::Name(Arc::from("display-medium")))
        } else {
            FontId::new(size, FontFamily::Name(Arc::from("medium")))
        }
    }

    /// SemiBold (600) `FontId` at the given pixel size.
    pub fn semibold_font(&self, size: f32) -> FontId {
        if self.use_mono_body {
            FontId::new(size, FontFamily::Name(Arc::from("mono-semibold")))
        } else if self.use_display_body {
            FontId::new(size, FontFamily::Name(Arc::from("display-semibold")))
        } else {
            FontId::new(size, FontFamily::Name(Arc::from("semibold")))
        }
    }

    /// Bold (700) `FontId` at the given pixel size.
    pub fn bold_font(&self, size: f32) -> FontId {
        if self.use_mono_body {
            FontId::new(size, FontFamily::Name(Arc::from("mono-bold")))
        } else if self.use_display_body {
            FontId::new(size, FontFamily::Name(Arc::from("display-bold")))
        } else {
            FontId::new(size, FontFamily::Name(Arc::from("bold")))
        }
    }

    /// Monospace Bold (700) `FontId` at the given pixel size.
    pub fn mono_bold_font(&self, size: f32) -> FontId {
        FontId::new(size, FontFamily::Name(Arc::from("mono-bold")))
    }

    /// Sora display Regular (400) `FontId` (`--font-display`).
    pub fn display_font(&self, size: f32) -> FontId {
        FontId::new(size, FontFamily::Name(Arc::from("display")))
    }

    /// Sora display SemiBold (600) `FontId` (login wordmark & headings).
    pub fn display_semibold_font(&self, size: f32) -> FontId {
        FontId::new(size, FontFamily::Name(Arc::from("display-semibold")))
    }

    /// Sora display Bold (700) `FontId` (post-update C20 wordmark).
    pub fn display_bold_font(&self, size: f32) -> FontId {
        FontId::new(size, FontFamily::Name(Arc::from("display-bold")))
    }

    /// Monospace `FontId` at the given pixel size.
    pub fn mono_font(&self, size: f32) -> FontId {
        FontId::new(size, FontFamily::Monospace)
    }

    /// Build a variable-weight `TextFormat` for `LayoutJob` text runs.
    pub fn text_format(&self, size: f32, weight: f32, color: Color32) -> TextFormat {
        TextFormat {
            font_id: self.body_font(size),
            color,
            coords: VariationCoords::new([(b"wght", weight)]),
            ..Default::default()
        }
    }

    /// Build a monospace `TextFormat`.
    pub fn mono_format(&self, size: f32, color: Color32) -> TextFormat {
        TextFormat {
            font_id: self.mono_font(size),
            color,
            ..Default::default()
        }
    }
}

impl Default for TypographyTokens {
    fn default() -> Self {
        Self::from_base_size(14, "outfit")
    }
}

/// Complete resolved noXa design-system theme.
#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    pub id: ThemeId,
    pub colors: ColorTokens,
    pub spacing: SpacingTokens,
    pub radius: RadiusTokens,
    pub typography: TypographyTokens,
}

impl Default for Theme {
    fn default() -> Self {
        Self::from_id(ThemeId::Midnight)
    }
}

impl Theme {
    /// Construct a `Theme` from a built-in `ThemeId`.
    pub fn from_id(id: ThemeId) -> Self {
        Self {
            id,
            colors: ColorTokens::for_theme(id),
            spacing: SpacingTokens::default(),
            radius: RadiusTokens::default(),
            typography: TypographyTokens::default(),
        }
    }

    /// Construct a `Theme` from persisted `noxa-client` settings.
    pub fn from_settings(settings: &noxa_client::Settings) -> Self {
        let id = ThemeId::from_setting(&settings.theme);
        let colors = ColorTokens::for_theme(id).with_accent_override(&settings.accent_color);
        let mut spacing = SpacingTokens::default();
        if settings.sidebar_width >= 190 && settings.sidebar_width <= 520 {
            spacing.sidebar_width = settings.sidebar_width as f32;
        }
        if settings.details_width >= 220 && settings.details_width <= 520 {
            spacing.details_width = settings.details_width as f32;
        }
        let typography = TypographyTokens::from_base_size(settings.ui_font_size, &settings.ui_font);
        Self {
            id,
            colors,
            spacing,
            radius: RadiusTokens::default(),
            typography,
        }
    }

    /// Convert this design-system theme into `egui::Visuals`.
    pub fn to_visuals(&self) -> Visuals {
        let c = &self.colors;
        let mut visuals = if self.id.is_dark() {
            Visuals::dark()
        } else {
            Visuals::light()
        };

        visuals.dark_mode = self.id.is_dark();
        visuals.override_text_color = Some(c.text);
        visuals.hyperlink_color = c.accent;
        visuals.faint_bg_color = c.bg_raised;
        visuals.extreme_bg_color = c.bg;
        visuals.warn_fg_color = c.warn;
        visuals.error_fg_color = c.danger;
        visuals.window_fill = c.bg_raised;
        visuals.panel_fill = c.bg;
        visuals.window_stroke = c.border_stroke();
        visuals.window_corner_radius = CornerRadius::same(self.radius.lg);
        visuals.window_shadow = Shadow {
            offset: [0, 12],
            blur: 36,
            spread: 0,
            color: Color32::from_black_alpha(if self.id.is_dark() { 0x77 } else { 45 }),
        };
        visuals.popup_shadow = visuals.window_shadow;
        visuals.selection = Selection {
            bg_fill: c.accent.gamma_multiply(0.35),
            stroke: Stroke::new(1.0, c.accent),
        };
        visuals.text_cursor.stroke = Stroke::new(1.5, c.accent);

        let r_sm = CornerRadius::same(self.radius.sm);
        visuals.widgets = Widgets {
            noninteractive: WidgetVisuals {
                bg_fill: c.bg_raised,
                weak_bg_fill: c.bg_panel,
                bg_stroke: c.border_stroke(),
                corner_radius: r_sm,
                fg_stroke: Stroke::new(1.0, c.text_dim),
                expansion: 0.0,
            },
            inactive: WidgetVisuals {
                bg_fill: c.bg_panel,
                weak_bg_fill: c.bg_panel,
                bg_stroke: c.border_stroke(),
                corner_radius: r_sm,
                fg_stroke: Stroke::new(1.0, c.text),
                expansion: 0.0,
            },
            hovered: WidgetVisuals {
                bg_fill: c.bg_hover,
                weak_bg_fill: c.bg_hover,
                bg_stroke: c.accent_stroke(),
                corner_radius: r_sm,
                fg_stroke: Stroke::new(1.0, c.text),
                expansion: 0.0,
            },
            active: WidgetVisuals {
                bg_fill: c.accent_dim,
                weak_bg_fill: c.accent_dim,
                bg_stroke: Stroke::new(1.5, c.accent),
                corner_radius: r_sm,
                fg_stroke: Stroke::new(1.0, c.text),
                expansion: 0.0,
            },
            open: WidgetVisuals {
                bg_fill: c.bg_hover,
                weak_bg_fill: c.bg_panel,
                bg_stroke: c.accent_stroke(),
                corner_radius: r_sm,
                fg_stroke: Stroke::new(1.0, c.text),
                expansion: 0.0,
            },
        };
        visuals
    }

    /// Apply this theme's visuals, text styles, and spacing to an `egui::Context`.
    pub fn apply(&self, ctx: &egui::Context) {
        let visuals = self.to_visuals();
        let typo = self.typography;
        let sp = self.spacing;
        ctx.set_theme(if self.id.is_dark() {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        });
        ctx.all_styles_mut(|style| {
            style.visuals = visuals.clone();
            style.spacing.item_spacing = egui::vec2(sp.sm, sp.sm);
            style.spacing.button_padding = egui::vec2(sp.md, sp.sm);
            style.spacing.window_margin = egui::Margin::same(sp.lg as i8);
            // Thin 6px pill scrollbars matching `scrollbars.css`.
            style.spacing.scroll = ScrollStyle {
                floating: true,
                bar_width: 6.0,
                handle_min_length: 28.0,
                bar_inner_margin: 2.0,
                bar_outer_margin: 2.0,
                floating_width: 6.0,
                floating_allocated_width: 0.0,
                foreground_color: false,
                dormant_background_opacity: 0.0,
                active_background_opacity: 0.0,
                interact_background_opacity: 0.0,
                dormant_handle_opacity: 0.35,
                active_handle_opacity: 0.55,
                interact_handle_opacity: 0.90,
                ..ScrollStyle::floating()
            };
            style
                .text_styles
                .insert(TextStyle::Small, typo.body_font(typo.sm));
            style
                .text_styles
                .insert(TextStyle::Body, typo.body_font(typo.body));
            style
                .text_styles
                .insert(TextStyle::Button, typo.body_font(typo.body));
            style
                .text_styles
                .insert(TextStyle::Heading, typo.semibold_font(typo.lg));
            style
                .text_styles
                .insert(TextStyle::Monospace, typo.mono_font(typo.sm));
        });
    }
}

fn font_data_with_weight(bytes: &'static [u8], weight: f32) -> Arc<FontData> {
    let mut data = FontData::from_static(bytes);
    data.tweak.coords = VariationCoords::new([(b"wght", weight)]);
    Arc::new(data)
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x2E80..=0x2FFF
            | 0x3000..=0x303F
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    )
}

fn is_kana_char(ch: char) -> bool {
    matches!(ch as u32, 0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF65..=0xFF9F)
}

fn is_hangul_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF
    )
}

fn is_arabic_or_hebrew_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF
    )
}

fn is_indic_char(ch: char) -> bool {
    matches!(ch as u32, 0x0900..=0x0DFF)
}

fn is_thai_char(ch: char) -> bool {
    matches!(ch as u32, 0x0E00..=0x0E7F)
}

fn is_emoji_or_symbol_char(ch: char) -> bool {
    matches!(ch as u32, 0x2000..=0x2BFF | 0x1F000..=0x1FAFF)
}

fn is_general_fallback_char(_ch: char) -> bool {
    true
}

/// Lazy on-demand OS fallback font provider registered per font file via
/// `egui::Context::add_font_provider`.
///
/// Reads each OS font file at most once (cached in `OnceLock<Option<FontData>>`
/// whose backing `Blob` is reference-counted so clones do not duplicate bytes),
/// tracks attempted families per provider so Regular, Bold, SemiBold, Display,
/// and Monospace families each receive the font on demand, and registers one
/// provider per candidate file so `epaint` advances to the next candidate when
/// an earlier file lacks the requested glyph (e.g. Thai or CJK Extension B).
struct SingleOsFontProvider {
    name: &'static str,
    path: PathBuf,
    matches: fn(char) -> bool,
    cached_data: OnceLock<Option<FontData>>,
    attempted_families: Mutex<HashSet<FontFamily>>,
}

fn os_fallback_font_providers() -> Vec<SingleOsFontProvider> {
    let make =
        |name: &'static str, path: PathBuf, matches: fn(char) -> bool| SingleOsFontProvider {
            name,
            path,
            matches,
            cached_data: OnceLock::new(),
            attempted_families: Mutex::new(HashSet::new()),
        };
    #[cfg(target_os = "windows")]
    {
        let windir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let fonts = windir.join("Fonts");
        vec![
            make(
                "sys-segoe-sym",
                fonts.join("seguisym.ttf"),
                is_emoji_or_symbol_char,
            ),
            make(
                "sys-segoe-emoji",
                fonts.join("seguiemj.ttf"),
                is_emoji_or_symbol_char,
            ),
            make("sys-yugothic", fonts.join("YuGothR.ttc"), is_kana_char),
            make("sys-malgun", fonts.join("malgun.ttf"), is_hangul_char),
            make("sys-msyh", fonts.join("msyh.ttc"), is_cjk_char),
            make("sys-simsun-extb", fonts.join("simsunb.ttf"), is_cjk_char),
            make("sys-nirmala", fonts.join("Nirmala.ttc"), is_indic_char),
            make("sys-leelawadee", fonts.join("leelawui.ttf"), is_thai_char),
            make("sys-segoe-ui", fonts.join("segoeui.ttf"), |ch| {
                is_arabic_or_hebrew_char(ch) || is_general_fallback_char(ch)
            }),
        ]
    }
    #[cfg(target_os = "macos")]
    {
        vec![
            make(
                "sys-geeza-pro",
                PathBuf::from("/System/Library/Fonts/GeezaPro.ttc"),
                is_arabic_or_hebrew_char,
            ),
            make(
                "sys-pingfang",
                PathBuf::from("/System/Library/Fonts/PingFang.ttc"),
                |ch| is_cjk_char(ch) || is_kana_char(ch) || is_hangul_char(ch),
            ),
            make(
                "sys-apple-symbols",
                PathBuf::from("/System/Library/Fonts/Apple Symbols.ttf"),
                is_emoji_or_symbol_char,
            ),
            make(
                "sys-devanagari",
                PathBuf::from("/System/Library/Fonts/Supplemental/DevanagariMT.ttc"),
                is_indic_char,
            ),
            make(
                "sys-thonburi",
                PathBuf::from("/System/Library/Fonts/Supplemental/Thonburi.ttc"),
                is_thai_char,
            ),
            make(
                "sys-arial-unicode",
                PathBuf::from("/System/Library/Fonts/Supplemental/Arial Unicode.ttf"),
                is_general_fallback_char,
            ),
        ]
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        vec![
            make(
                "sys-noto-arabic",
                PathBuf::from("/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf"),
                is_arabic_or_hebrew_char,
            ),
            make(
                "sys-noto-cjk",
                PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
                |ch| is_cjk_char(ch) || is_kana_char(ch) || is_hangul_char(ch),
            ),
            make(
                "sys-noto-symbols",
                PathBuf::from("/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf"),
                is_emoji_or_symbol_char,
            ),
            make(
                "sys-noto-indic",
                PathBuf::from("/usr/share/fonts/truetype/noto/NotoSansDevanagari-Regular.ttf"),
                is_indic_char,
            ),
            make(
                "sys-noto-thai",
                PathBuf::from("/usr/share/fonts/truetype/noto/NotoSansThai-Regular.ttf"),
                is_thai_char,
            ),
            make(
                "sys-dejavu-sans",
                PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"),
                is_general_fallback_char,
            ),
            make(
                "sys-noto-sans",
                PathBuf::from("/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf"),
                is_general_fallback_char,
            ),
        ]
    }
}

impl FontProvider for SingleOsFontProvider {
    fn font_for(&self, request: &FallbackRequest<'_>) -> Option<FontInsert> {
        // Bounded cap large enough for multi-weight CJK TTC collections (e.g. macOS PingFang.ttc ~80 MiB).
        const MAX_FONT_BYTES: usize = 128 * 1024 * 1024;
        let first_ch = request.cluster.chars().next()?;
        if !(self.matches)(first_ch) {
            return None;
        }
        {
            let mut attempted = self
                .attempted_families
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !attempted.insert(request.family.clone()) {
                return None;
            }
        }
        let data = self
            .cached_data
            .get_or_init(|| {
                let file = std::fs::File::open(&self.path).ok()?;
                let mut bytes = Vec::new();
                let mut limited = file.take((MAX_FONT_BYTES as u64) + 1);
                if limited.read_to_end(&mut bytes).is_err()
                    || bytes.is_empty()
                    || bytes.len() > MAX_FONT_BYTES
                {
                    return None;
                }
                Some(FontData::from_owned(bytes))
            })
            .as_ref()?;
        Some(FontInsert::new(
            self.name,
            data.clone(),
            vec![InsertFontFamily {
                family: request.family.clone(),
                priority: FontPriority::Lowest,
            }],
        ))
    }
}

/// The colour emoji font of the operating system; nothing is bundled.
fn color_emoji_font() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("WINDIR")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
            .join(r"Fonts\seguiemj.ttf")
    }
    #[cfg(target_os = "macos")]
    {
        PathBuf::from("/System/Library/Fonts/Apple Color Emoji.ttc")
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        PathBuf::from("/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf")
    }
}

/// Draws emoji in colour with the system font. Everything else, also digits and
/// symbols such as `#`, `©` or `✔`, and every emoji that the font does not have
/// stays with the normal fonts.
fn color_emoji_rasterizer(path: PathBuf) -> GlyphRasterizer {
    let fonts = OnceLock::new();
    GlyphRasterizer::new("noxa::color_emoji", move |request| {
        if !has_emoji_presentation(request.cluster) {
            return None;
        }
        let fonts: &Option<Mutex<Fonts>> = fonts.get_or_init(|| {
            let font = FontInsert::new(
                "color-emoji",
                FontData::from_owned(std::fs::read(&path).ok()?),
                vec![],
            );
            // A provider, because a damaged file in the definitions would panic.
            let provider = move |_: &FallbackRequest<'_>| Some(font.clone());
            Some(Mutex::new(
                Fonts::new(TextOptions::default(), FontDefinitions::empty())
                    .with_font_providers(vec![Arc::new(provider)]),
            ))
        });
        let mut fonts = fonts.as_ref()?.lock().unwrap_or_else(|e| e.into_inner());
        fonts.begin_pass(TextOptions::default(), ViewportKey::default());
        let galley = fonts.with_pixels_per_point(1.0).layout_no_wrap(
            request.cluster.to_owned(),
            FontId::proportional(request.font_size_px),
            Color32::WHITE,
        );
        let glyphs = &galley.rows.first()?.row.glyphs;
        let mut drawn = glyphs.iter().filter(|g| !g.uv_rect.is_nothing());
        // Several glyphs are a sequence that the font does not know as one picture.
        let (glyph, None) = (drawn.next()?, drawn.next()) else {
            return None;
        };
        if !glyph.is_color {
            return None;
        }
        let (min, max) = (glyph.uv_rect.min, glyph.uv_rect.max);
        let atlas = fonts.texture_atlas().image();
        let size = [usize::from(max[0] - min[0]), usize::from(max[1] - min[1])];
        let pixels = (min[1]..max[1])
            .flat_map(|y| (min[0]..max[0]).map(move |x| (usize::from(x), usize::from(y))))
            .map(|at| atlas[at])
            .collect();
        Some(RasterizedGlyph {
            bitmap: GlyphBitmap {
                image: ColorImage::new(size, pixels),
                offset_px: glyph.uv_rect.offset,
                is_color: true,
            },
            advance_px: glyphs.iter().map(|g| g.advance_width).sum(),
        })
    })
    .with_priority(FontPriority::Highest)
}

/// Build `egui::FontDefinitions` using the bundled local `Sora`, `Outfit`, and
/// `JetBrains Mono` fonts, backed by `egui`'s built-in fallback fonts
/// (`Ubuntu-Light`, `Hack`, `NotoEmoji-Regular`, `emoji-icon-font`) so arrows,
/// Cyrillic, Greek, and monochrome Emoji never render as replacement boxes
/// even in minimal environments without OS fonts.
///
/// Explicitly pins the variable-font `wght` axis (Regular 400, Medium 500,
/// SemiBold 600, Bold 700) so text renders crisply instead of falling back to
/// the minimum hairline `100` weight axis value.
pub fn build_font_definitions() -> FontDefinitions {
    let mut defs = FontDefinitions::default();
    let mut fallback_chain = Vec::new();
    for fam in [FontFamily::Proportional, FontFamily::Monospace] {
        if let Some(list) = defs.families.get(&fam) {
            for name in list {
                if !fallback_chain.iter().any(|existing| existing == name) {
                    fallback_chain.push(name.clone());
                }
            }
        }
    }

    // Sora Display Variable (400 / 500 / 600 / 700)
    defs.font_data.insert(
        "sora-latin".to_owned(),
        font_data_with_weight(FONT_SORA_LATIN, 400.0),
    );
    defs.font_data.insert(
        "sora-latin-ext".to_owned(),
        font_data_with_weight(FONT_SORA_LATIN_EXT, 400.0),
    );
    defs.font_data.insert(
        "sora-latin-500".to_owned(),
        font_data_with_weight(FONT_SORA_LATIN, 500.0),
    );
    defs.font_data.insert(
        "sora-latin-ext-500".to_owned(),
        font_data_with_weight(FONT_SORA_LATIN_EXT, 500.0),
    );
    defs.font_data.insert(
        "sora-latin-600".to_owned(),
        font_data_with_weight(FONT_SORA_LATIN, 600.0),
    );
    defs.font_data.insert(
        "sora-latin-ext-600".to_owned(),
        font_data_with_weight(FONT_SORA_LATIN_EXT, 600.0),
    );
    defs.font_data.insert(
        "sora-latin-700".to_owned(),
        font_data_with_weight(FONT_SORA_LATIN, 700.0),
    );
    defs.font_data.insert(
        "sora-latin-ext-700".to_owned(),
        font_data_with_weight(FONT_SORA_LATIN_EXT, 700.0),
    );

    // Regular (400) — default Proportional & Monospace families
    defs.font_data.insert(
        "outfit-latin".to_owned(),
        font_data_with_weight(FONT_OUTFIT_LATIN, 400.0),
    );
    defs.font_data.insert(
        "outfit-latin-ext".to_owned(),
        font_data_with_weight(FONT_OUTFIT_LATIN_EXT, 400.0),
    );
    defs.font_data.insert(
        "jetbrains-mono".to_owned(),
        font_data_with_weight(FONT_JETBRAINS_MONO, 400.0),
    );

    // Medium (500)
    defs.font_data.insert(
        "outfit-latin-500".to_owned(),
        font_data_with_weight(FONT_OUTFIT_LATIN, 500.0),
    );
    defs.font_data.insert(
        "outfit-latin-ext-500".to_owned(),
        font_data_with_weight(FONT_OUTFIT_LATIN_EXT, 500.0),
    );
    defs.font_data.insert(
        "jetbrains-mono-500".to_owned(),
        font_data_with_weight(FONT_JETBRAINS_MONO, 500.0),
    );

    // SemiBold (600)
    defs.font_data.insert(
        "outfit-latin-600".to_owned(),
        font_data_with_weight(FONT_OUTFIT_LATIN, 600.0),
    );
    defs.font_data.insert(
        "outfit-latin-ext-600".to_owned(),
        font_data_with_weight(FONT_OUTFIT_LATIN_EXT, 600.0),
    );
    defs.font_data.insert(
        "jetbrains-mono-600".to_owned(),
        font_data_with_weight(FONT_JETBRAINS_MONO, 600.0),
    );

    // Bold (700)
    defs.font_data.insert(
        "outfit-latin-700".to_owned(),
        font_data_with_weight(FONT_OUTFIT_LATIN, 700.0),
    );
    defs.font_data.insert(
        "outfit-latin-ext-700".to_owned(),
        font_data_with_weight(FONT_OUTFIT_LATIN_EXT, 700.0),
    );
    defs.font_data.insert(
        "jetbrains-mono-700".to_owned(),
        font_data_with_weight(FONT_JETBRAINS_MONO, 700.0),
    );

    let with_fallbacks = |primary: &[&str]| -> Vec<String> {
        let mut chain: Vec<String> = primary.iter().map(|s| (*s).to_owned()).collect();
        chain.extend(fallback_chain.iter().cloned());
        chain
    };

    defs.families.insert(
        FontFamily::Proportional,
        with_fallbacks(&["outfit-latin", "outfit-latin-ext", "jetbrains-mono"]),
    );
    defs.families.insert(
        FontFamily::Monospace,
        with_fallbacks(&["jetbrains-mono", "outfit-latin", "outfit-latin-ext"]),
    );
    defs.families.insert(
        FontFamily::Name(Arc::from("medium")),
        with_fallbacks(&[
            "outfit-latin-500",
            "outfit-latin-ext-500",
            "jetbrains-mono-500",
        ]),
    );
    defs.families.insert(
        FontFamily::Name(Arc::from("semibold")),
        with_fallbacks(&[
            "outfit-latin-600",
            "outfit-latin-ext-600",
            "jetbrains-mono-600",
        ]),
    );
    defs.families.insert(
        FontFamily::Name(Arc::from("bold")),
        with_fallbacks(&[
            "outfit-latin-700",
            "outfit-latin-ext-700",
            "jetbrains-mono-700",
        ]),
    );
    defs.families.insert(
        FontFamily::Name(Arc::from("display")),
        with_fallbacks(&["sora-latin", "sora-latin-ext", "outfit-latin"]),
    );
    defs.families.insert(
        FontFamily::Name(Arc::from("display-medium")),
        with_fallbacks(&["sora-latin-500", "sora-latin-ext-500", "outfit-latin-500"]),
    );
    defs.families.insert(
        FontFamily::Name(Arc::from("display-semibold")),
        with_fallbacks(&["sora-latin-600", "sora-latin-ext-600", "outfit-latin-600"]),
    );
    defs.families.insert(
        FontFamily::Name(Arc::from("display-bold")),
        with_fallbacks(&["sora-latin-700", "sora-latin-ext-700", "outfit-latin-700"]),
    );
    defs.families.insert(
        FontFamily::Name(Arc::from("mono-medium")),
        with_fallbacks(&[
            "jetbrains-mono-500",
            "outfit-latin-500",
            "outfit-latin-ext-500",
        ]),
    );
    defs.families.insert(
        FontFamily::Name(Arc::from("mono-semibold")),
        with_fallbacks(&[
            "jetbrains-mono-600",
            "outfit-latin-600",
            "outfit-latin-ext-600",
        ]),
    );
    defs.families.insert(
        FontFamily::Name(Arc::from("mono-bold")),
        with_fallbacks(&[
            "jetbrains-mono-700",
            "outfit-latin-700",
            "outfit-latin-ext-700",
        ]),
    );
    defs
}

/// Install noXa's bundled local fonts (`Sora` + `Outfit` + `JetBrains Mono`),
/// built-in Unicode/Emoji fallbacks, and a lazy OS fallback font provider for
/// on-demand Arabic/CJK/Indic/Symbol glyph discovery.
pub fn install_fonts(ctx: &egui::Context) {
    ctx.set_fonts(build_font_definitions());
    for provider in os_fallback_font_providers() {
        ctx.add_font_provider(Arc::new(provider));
    }
    ctx.add_glyph_rasterizer(color_emoji_rasterizer(color_emoji_font()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_color(path: PathBuf, text: &str) -> bool {
        let mut fonts = Fonts::new(TextOptions::default(), build_font_definitions())
            .with_glyph_rasterizer(color_emoji_rasterizer(path));
        let galley = fonts.with_pixels_per_point(1.5).layout_no_wrap(
            text.to_owned(),
            FontId::proportional(14.0),
            Color32::WHITE,
        );
        galley.rows[0].row.glyphs.iter().any(|g| g.is_color)
    }

    #[test]
    fn only_emoji_are_drawn_in_colour() {
        for text in ["0123456789", "#*", "©®™", "→✔♥☎", "❤\u{fe0e}", "Hello"] {
            assert!(!is_color(color_emoji_font(), text), "{text:?}");
        }
        // Without the system font the bundled one draws them, in one colour.
        assert!(!is_color(PathBuf::from("no such font"), "😀"));
        if cfg!(not(target_os = "windows")) && !color_emoji_font().exists() {
            return;
        }
        for text in [
            "😀",
            "❤\u{fe0f}",
            "👍🏽",
            "👩\u{200d}💻",
            "✅",
            "1\u{fe0f}\u{20e3}",
        ] {
            assert!(is_color(color_emoji_font(), text), "{text:?}");
        }
    }
}
