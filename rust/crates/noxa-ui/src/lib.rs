//! Native `egui` design-system crate and desktop UI shell for noXa
//! (ADR-001, ADR-005, ADR-006).
//!
//! Built directly on pure-Rust `egui` (`#![forbid(unsafe_code)]`, zero GPU/OS
//! dependencies in library/CI builds) so every screen, widget, theme, animation,
//! and AccessKit tree renders deterministically in headless tests and mounts
//! inside an `eframe::App` host wrapper.

#![forbid(unsafe_code)]

pub mod animations;
pub mod audio_catalog;
pub mod model;
pub mod shell;
pub mod theme;
pub mod views;
pub mod widgets;

pub use animations::{
    ANIMATION_FPS, ANIMATION_FRAME_MS, ANIMATION_FRAME_SECS, ANIMATION_FRAME_SLACK_MS,
    AnimationClock, PACED_FRAME_INTERVAL_SECS, SPEAKING_LIGHT_PERIOD_SECS,
    SPEAKING_PLASMA_REDUCED_PHASE, SPEAKING_PLASMA_SPEED, SpeakingRingState, TOAST_ENTER_SECS,
    TOAST_EXIT_SECS, ToastSlideAnim, UnreadPulse, UpdateCountdownAnim, alternate_ease_in_out,
    css_filter_brightness_saturate, cubic_bezier, cubic_bezier_ease_in_out,
};
pub use audio_catalog::{
    FRONTEND_ASSETS_REL_DIR, SOUND_CATALOG, SPEECH_CATALOG_DE, SPEECH_CATALOG_EN, SoundCategory,
    SoundConcurrency, SoundCue, SpeechCue, SpeechLocale, find_sound_cue, find_speech_cue,
    sound_cues_in_category, speech_catalog,
};
pub use model::{
    ActiveCallState, AdminPanelState, AdminRoleEntry, AdminTab, AttachmentItem, AuditLogEntry,
    BanEntry, CenterViewMode, ChannelKind, ChannelTreeItem, ChatMessageItem, ComposerScope,
    ConfirmDialogState, ConnectionQuality, DeliveryReceipt, DialogState, DmConversationItem,
    E2eeBadgeState, LinkPreviewCard, LinkPreviewKind, LinkedDeviceEntry, LoginFormState,
    MAX_TOASTS, MemberEntry, PollItem, PollOptionItem, PresenceStatus, ReactionChip, ReplyPreview,
    RulesPrompt, SearchHit, ServerTabState, SettingsDraft, SettingsTab, StageLayout, StreamQuality,
    ToastItem, ToastTone, TofuPrompt, UiAction, UiState, UnifiedSearchState, UpdaterBannerState,
    UpdaterPhase, VideoTileKind, VideoTileState, VoiceDiagnosticsSummary, WebhookEntry,
    format_stream_stats, is_safe_http_url, safe_clamp_f32, safe_unit_f32, sanitize_display_text,
    server_initial,
};
pub use shell::NoxaUiShell;
pub use theme::{
    ColorTokens, RadiusTokens, SpacingTokens, Theme, ThemeId, TypographyTokens, blend,
    build_font_definitions, install_fonts, parse_hex_color, rgb,
};
pub use widgets::{
    BadgeTone, ButtonVariant, ContextMenuItem, Icon, badge_pill, button, button_enabled,
    confirm_dialog, context_menu_items, dropdown, hold_button_enabled, icon_button,
    icon_button_sized, inline_icon, modal_frame, named_region, paint_avatar, paint_card,
    paint_glow, paint_icon, paint_status_dot, search_input, text_input, text_input_with_width,
    toast_overlay, toggle_switch, window_control_button,
};
