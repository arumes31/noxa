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
pub mod voice_model;
pub mod widgets;

pub use animations::{
    ANIMATION_FPS, ANIMATION_FRAME_MS, ANIMATION_FRAME_SECS, ANIMATION_FRAME_SLACK_MS,
    AnimationClock, CALL_LINK_SPIN_SECS, CONNECT_QUIP_COUNT, CONNECT_QUIP_SWAP_SECS,
    CONNECT_QUIPS_DE, CONNECT_QUIPS_EN, CONNECT_SPLASH_IN_SECS, CONNECT_SPLASH_MIN_VISIBLE_SECS,
    CONNECT_SPLASH_OUT_SECS, CONNECT_SPLASH_QUIP_SECS, LogoChoreography, LogoMotionPacket,
    LogoPacketPart, LogoPacketPlacement, MEMBER_KEY_SPIN_SECS, MODAL_FADE_IN_SECS,
    PACED_FRAME_INTERVAL_SECS, SPEAKING_LIGHT_PERIOD_SECS, SPEAKING_PLASMA_REDUCED_PHASE,
    SPEAKING_PLASMA_SPEED, SpeakingRingState, TOAST_ENTER_SECS, TOAST_EXIT_SECS, ToastSlideAnim,
    UPDATE_BLOOM_SECS, UPDATE_INTRO_DURATION_SECS, UPDATE_INTRO_LETTER_DELAYS_SECS,
    UPDATE_INTRO_LETTER_DUR_SECS, UPDATE_INTRO_REDUCED_DURATION_SECS,
    UPDATE_INTRO_SLIDE_DELAY_SECS, UPDATE_INTRO_SLIDE_DUR_SECS, UPDATE_LOGO_BAR_SHARE,
    UPDATE_LOGO_PACKET_WINDOW, UPDATE_LOGO_TWEEN_SECS, UnreadPulse, UpdateCountdownAnim,
    UpdateLogoPacket, UpdatePacketState, alternate_ease_in_out, call_link_spin_angle, connect_quip,
    css_filter_brightness_saturate, cubic_bezier, cubic_bezier_ease, cubic_bezier_ease_in_out,
    cubic_bezier_ease_out, logo_bar_meter, logo_comet_position, logo_geometry,
    logo_geometry_cached, member_key_spin_angle, place_logo_packet, shuffled_quip_indices,
    update_logo_packets, update_logo_packets_cached, update_packet_state,
};
pub use audio_catalog::{
    FRONTEND_ASSETS_REL_DIR, SOUND_CATALOG, SPEECH_CATALOG_DE, SPEECH_CATALOG_EN, SoundCategory,
    SoundConcurrency, SoundCue, SpeechCue, SpeechLocale, find_sound_cue, find_speech_cue,
    sound_cues_in_category, speech_catalog,
};
pub use model::{
    ActiveCallState, AdminPanelState, AdminRoleEntry, AdminTab, AttachmentContent, AttachmentItem,
    AttachmentSource, AttachmentView, AuditLogEntry, BAN_DURATIONS, BanEntry, BlockedPerson,
    CallConnectionPhase, CenterViewMode, ChannelFormKind, ChannelFormState, ChannelKind,
    ChannelNotifyDialog, ChannelTreeItem, ChatMessageItem, ChatToolAction, ComposerDraft,
    ComposerPanel, ComposerScope, ConfirmDialogState, ConnectSplashState, ConnectionOverlayState,
    ConnectionQuality, ConversationKey, DeliveryReceipt, DialogState, DiscussionMode,
    DiscussionsPanel, DmConversationItem, E2eeBadgeState, EmojiPanel, EncryptionDetails,
    EncryptionDialog, FailedSend, FileKey, FileSortColumn, IdentityBackupFile, LinkPreviews,
    LinkedDeviceEntry, LocalIdentityItem, LoginErrorField, LoginFormState,
    MAX_MODERATION_REASON_BYTES, MAX_SHORT_MESSAGE_BYTES, MAX_TOASTS, MemberEntry,
    ModerationDialog, ModerationKind, ModerationRights, NativeHotkeyCapture, NewWebhook,
    NotificationEntry, OlderMessages, OwnStatus, PasswordChange, PendingAttachment, PlayerArea,
    PokeDialog, PokeEntry, PollDuration, PollForm, PollItem, PollOptionItem, PresenceStatus,
    PreviewContent, PreviewEntry, PreviewKey, PreviewProvider, PreviewState, PreviewTarget,
    ReactionChip, RecorderPhase, ReplyPreview, RulesPrompt, SafetyNumberTarget, SaveState,
    ScreenSharePickerState, ScreenShareSourceItem, SearchHit, SearchScopeTab, ServerEmoji,
    ServerTabState, SettingsDraft, SettingsTab, StageLayout, StageSideTab, StatusDialog,
    StatusExpiry, StreamQuality, ToastItem, ToastTone, TofuPrompt, UiAction, UiState,
    UnifiedSearchState, UpdateIntroState, UpdaterBannerState, UpdaterPhase, UploadItem,
    VideoPlayer, VideoTileKind, VideoTileState, VoiceDiagnosticsSummary, VoicePlayback,
    VoiceRecorder, WebhookEntry, format_stream_stats, is_safe_http_url, message_previews,
    message_wants_preview, record_emoji_use, safe_clamp_f32, safe_unit_f32, sanitize_display_text,
    sanitize_multiline_text, server_initial,
    ChannelNotifyDialog, ChannelTreeItem, ChatMessageItem, ChatToolAction, ClientInfoDialogState,
    ClientVoiceStatsView, ComposerDraft, ComposerPanel, ComposerScope, ConfirmDialogState,
    ConnectSplashState, ConnectionHistorySample, ConnectionOverlayState, ConnectionQuality,
    ConversationKey, DeliveryReceipt, DialogState, DiscussionMode, DiscussionsPanel,
    DmConversationItem, E2eeBadgeState, EmojiPanel, EncryptionDetails, EncryptionDialog,
    FailedSend, FileKey, FileSortColumn, IdentityBackupFile, LinkPreviews, LinkedDeviceEntry,
    LocalIdentityItem, LoginErrorField, LoginFormState, MAX_CONNECTION_HISTORY_SAMPLES,
    MAX_MODERATION_REASON_BYTES, MAX_TOASTS, MemberEntry, ModerationDialog, ModerationKind,
    ModerationRights, NativeHotkeyCapture, NewWebhook, NotificationEntry, OlderMessages, OwnStatus,
    PasswordChange, PendingAttachment, PlayerArea, PokeDialog, PokeEntry, PollDuration, PollForm,
    PollItem, PollOptionItem, PresenceStatus, PreviewContent, PreviewEntry, PreviewKey,
    PreviewProvider, PreviewState, PreviewTarget, ReactionChip, RecorderPhase, ReplyPreview,
    RulesPrompt, SafetyNumberTarget, SaveState, ScreenSharePickerState, ScreenShareSourceItem,
    SearchHit, SearchScopeTab, ServerEmoji, ServerInfoDialogState, ServerOverviewView,
    ServerTabState, ServerTrafficSummaryView, SettingsDraft, SettingsTab, StageLayout,
    StageSideTab, StatusDialog, StatusExpiry, StreamQuality, ToastItem, ToastTone, TofuPrompt,
    TrafficCountsView, UiAction, UiState, UnifiedSearchState, UpdateIntroState, UpdaterBannerState,
    UpdaterPhase, UploadItem, VideoPlayer, VideoTileKind, VideoTileState, VoiceDiagnosticsSummary,
    VoicePlayback, VoiceRecorder, WebhookEntry, format_bitrate, format_bytes, format_duration,
    format_stream_stats, format_transport, is_safe_http_url, message_previews,
    message_wants_preview, record_emoji_use, safe_clamp_f32, safe_unit_f32, sanitize_display_text,
    sanitize_multiline_text, server_initial,
};
pub use shell::NoxaUiShell;
pub use theme::{
    AVATAR_PALETTE, ColorTokens, RadiusTokens, SpacingTokens, Theme, ThemeId, TypographyTokens,
    avatar_color_for_key, blend, build_font_definitions, install_fonts, os_prefers_reduced_motion,
    parse_hex_color, rgb, set_os_reduced_motion_provider,
};
pub use views::chat::poll_options;
pub use views::login::redact_error_secrets;
pub use voice_model::{
    AudioDeviceItem, MicCheckPhase, MicCheckState, MicrophoneState, PeerAudioStats, VoiceAction,
    VoiceNetwork, VoiceUiState,
};
pub use widgets::{
    BadgeTone, ButtonVariant, ContextMenuItem, Icon, badge_pill, button, button_enabled,
    confirm_dialog, context_menu_items, dropdown, hold_button_enabled, icon_button,
    icon_button_sized, inline_icon, modal_frame, modal_frame_custom, named_region, paint_avatar,
    paint_card, paint_glow, paint_icon, paint_noxa_logo_mark, paint_status_dot, search_input,
    set_context_reduce_motion, text_input, text_input_with_width, toast_overlay, toggle_switch,
    window_control_button, window_control_button_sized,
};
