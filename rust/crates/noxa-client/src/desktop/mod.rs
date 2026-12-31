//! Client OS/Desktop integration, startup bootstrap, global hotkeys & PTT,
//! system tray & taskbar overlay, native notifications & WinToast, gaming
//! overlay, native screen/call share, sender trace, and native capture
//! pipeline core (Phase 7 Wave 7D-2b).

pub mod capture_awake;
pub mod gaming_overlay;
pub mod hotkeys;
pub mod native_capture;
pub mod native_share;
pub mod notifications;
pub mod startup;
pub mod system;
pub mod tray;

pub use capture_awake::{AwakeCaptureBackend, keep_awake};
pub use gaming_overlay::{
    AlphaMask, FallbackLabelRasterizer, GamingOverlayBackend, GamingOverlayController,
    GamingOverlayMonitor, GamingOverlayPeek, GamingOverlaySnapshot, GamingOverlaySpeaker,
    GamingOverlayWindow, OVERLAY_COMB_AMPLITUDE, OVERLAY_CONTOUR_GAP, OVERLAY_CURSOR_POLL,
    OVERLAY_FADE_DURATION, OVERLAY_IDLE_AFTER, OVERLAY_MAX_AVATAR_DATA_URL_BYTES,
    OVERLAY_MAX_AVATAR_SIDE, OVERLAY_MAX_SURFACE_HEIGHT, OVERLAY_MAX_SURFACE_WIDTH,
    OVERLAY_MOTION_SPEED, OVERLAY_PEEK_FONT, OVERLAY_PEEK_GAP, OVERLAY_PEEK_HOLD,
    OVERLAY_PEEK_LEFT, OVERLAY_PEEK_LINE, OVERLAY_PEEK_LINES, OVERLAY_PEEK_NAME_MAX,
    OVERLAY_PEEK_RESERVED, OVERLAY_PEEK_WIDTH, OVERLAY_QUIET_HOLD, OverlayContourColumn,
    OverlayLabelRasterizer, OverlayPresence, OverlayRenderer, OverlayScene, OverlaySurfaceBackend,
    RgbaSurface, UnsupportedGamingOverlayBackend, WDA_EXCLUDE_FROM_CAPTURE,
    build_gaming_overlay_preview, gaming_overlay_placement, gaming_overlay_placement_sized,
    normalize_gaming_overlay, normalize_overlay_color, normalize_overlay_peek, overlay_avatar,
    overlay_content_size, overlay_fade_out, overlay_ink_width, overlay_member_key,
    overlay_name_contour, overlay_peek_top, overlay_presentation, overlay_rows_by_priority,
    overlay_speaker_phase, overlay_text, overlay_tint, select_overlay_monitor,
    validate_overlay_surface_size,
};
pub use hotkeys::{
    FlagRegistrationHandle, HOTKEY_ACTIONS, HotkeyBackend, HotkeyBinding, HotkeyCapture,
    HotkeyEvent, HotkeyManager, HotkeyPressCallback, HotkeyRegistrationHandle, HotkeySpec,
    HotkeyStatus, Key, LEGACY_CHAR_BINDINGS, Modifier, PASSIVE_HOTKEY_POLL_INTERVAL,
    PHYSICAL_SCAN_KEY, PassiveChordState, UnsupportedHotkeyBackend, VK_CONTROL, VK_LWIN, VK_MENU,
    VK_RWIN, VK_SHIFT, hotkey_profile_specs, hotkey_spec_for, is_valid_hotkey_action,
    parse_hotkey_spec, parse_hotkey_spec_posix, parse_hotkey_spec_windows,
    parse_hotkey_spec_with_char_scanner, scanned_character_key, validate_hotkey_spec,
    windows_chord_pressed_vk, windows_virtual_key,
};
pub use native_capture::{
    AUDIO_BITRATE, AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_FRAME_DURATION, AUDIO_RATE, AudioFramer,
    AudioMode, AudioPacket, Camera, CaptureConfig, CaptureError, CaptureStats, CapturedFrame, Crop,
    ERR_CAPTURE_AUDIO_UNSUPPORTED, ERR_CAPTURE_CAMERA_BUSY, ERR_CAPTURE_OPUS_UNAVAILABLE,
    ERR_CAPTURE_SOURCE_CLOSED, ERR_CAPTURE_UNSUPPORTED, EncoderCandidate, EncoderInfo, FLIGHT_HOLD,
    Flight, LAYER_CAMERA, LAYER_DISPLAY, LAYER_OVERLAY, Layer, MAX_STUDIO_LAYERS, MonitorTarget,
    MultiSliceTracker, NV12_RING_SIZE, NativeAudioSession, NativeCaptureBackend,
    NativeCaptureSession, OverlayImage, PixelRect, RESIZE_SETTLE, RectF, Region, Scene, SizeHold,
    Source, Transition, UnsupportedNativeCaptureBackend, WindowTarget, audio_plan, bgra_rows,
    clamp_scene, crop_rect, fade_progress, free_slot, matches_adapter, output_size, placement,
    rank_encoders, scene_sources, slice_count, split_annex_b, take_flight,
};
pub use native_share::{
    CallCandidate, CallTargetDiff, ERR_SENDER_TRACE_UNAVAILABLE, MEDIA_KEYRING_SLOTS,
    MEDIA_MAX_EPOCHS, MirroredMediaKey, NATIVE_CALL_ANSWER_TIMEOUT, NATIVE_CALL_CANDIDATE_BATCH,
    NATIVE_CALL_MAX_CANDIDATES, NATIVE_CALL_MAX_CANDIDATES_PAYLOAD, NATIVE_CONNECT_TIMEOUT,
    NATIVE_DIAGNOSTICS_LIMIT, NATIVE_OVERLAY_BYTES, NATIVE_OVERLAY_SIDE, NATIVE_REASON_LIMIT,
    NATIVE_RECONNECT_LIMIT, NATIVE_SHARE_EVENT, NATIVE_THUMBNAIL_LIMIT, NATIVE_VIDEO_TIMEOUT,
    NativeCallFanoutState, NativeCallPeerState, NativeCallShareRequest, NativeFrameDiag,
    NativeKeyOp, NativeMediaKeyring, NativeQualityLevel, NativeSample, NativeSenderStats,
    NativeShareEventData, NativeShareKeyStore, NativeShareRequest, NativeShareSessionState,
    NativeShareSnapshot, NativeShareStatus, NativeShareUpdate, NativeStallState, NativeStudioScene,
    SenderTraceBackend, UnsupportedSenderTraceBackend, arm_sender_trace_checked,
    call_relay_servers, compute_native_share_status, decode_overlays, native_bitrate_cap,
    native_call_available, native_camera_reason, native_diagnostics_row, native_picker_source,
    native_screen_preview, native_screen_thumbnails, native_share_codec_unsupported,
    native_share_decision, native_stall_idle, native_stall_reason, native_stats_at, studio_audio,
    validate_call_uuid,
};
pub use notifications::{
    BalloonBackend, BalloonNotifier, ERR_BALLOON_UNSUPPORTED, ERR_INVALID_NATIVE_TOAST,
    ERR_WINTOAST_UNSUPPORTED, NATIVE_TOAST_APP_ID, NATIVE_TOAST_CLSID, NATIVE_TOAST_EVENT,
    NATIVE_TOAST_GROUP, NATIVE_TOAST_INPUT_ID, NATIVE_TOAST_MAX_BODY, NATIVE_TOAST_MAX_LABEL,
    NATIVE_TOAST_MAX_REPLY, NATIVE_TOAST_MAX_TITLE, NATIVE_TOAST_MAX_TOKENS, NATIVE_TOAST_PREFIX,
    NATIVE_TOAST_TOKEN_TTL, NOTIFICATION_NO_SOUND, NOTIFY_ICON_ID, NOTIFY_INFO_MAX_UTF16,
    NOTIFY_NIF_GUID, NOTIFY_NIF_INFO, NOTIFY_NIF_REALTIME, NOTIFY_TITLE_MAX_UTF16,
    NativeToastActivation, NativeToastManager, NativeToastRequest, NativeToastState,
    SilentBalloonData, ToastActivationCallback, ToastBackend, UnsupportedBalloonBackend,
    UnsupportedToastBackend, WINTOAST_MAX_GROUP_LEN, WINTOAST_MAX_TAG_LEN,
    WINTOAST_MAX_USER_INPUTS, WinToast, WinToastAppData, WinToastError, WinToastRegistrationPlan,
    WinToastUserData, build_silent_balloon_data, build_toast_xml, clamp_wintoast_user_inputs,
    clip_runes, conversation_toast_tag, escape_toast_xml, parse_toast_activation,
    parse_windows_guid, plan_wintoast_registration, valid_toast_token,
};
pub use startup::{
    DEFAULT_WINDOW_BG_RGBA, DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, StartupMode, StartupPlan,
    StartupRequest, UPDATE_SUPERVISOR_ARGUMENT, WINDOW_TITLE, WindowLaunchOptions,
    build_window_launch_options, client_log_dir, detect_startup_mode, prepare_startup,
};
pub use system::{
    AUTOSTART_RUN_KEY, AUTOSTART_VALUE_NAME, BoostedProcess, CaptureBoost, CpuSampler,
    CpuTimeBackend, DEEP_LINK_EVENT, DEEP_LINK_MAX_LENGTH, DEEP_LINK_SCHEME,
    DISPLAY_CAPTURE_DISPLAY_REQUIRED, DISPLAY_CAPTURE_LEASE_TTL, DISPLAY_CAPTURE_SYSTEM_REQUIRED,
    DeepLinkInbox, DesktopIntegrationBackend, DesktopRegistrySnapshot, DisplayCapturePower,
    DisplayCapturePowerBackend, ERR_DISPLAY_CAPTURE_POWER_UNSUPPORTED, FileSingleInstanceLock,
    GPU_PRIORITY_HIGH, GPU_PRIORITY_UNTOUCHED, LWA_ALPHA, LaunchState, MAX_DISPLAY_CAPTURE_LEASES,
    MINIMIZED_ARGUMENT, MotwBackend, MotwPathError, NoopDesktopIntegrationBackend,
    NoopPriorityBoostBackend, NoopWindowControlBackend, OPACITY_FLOOR, OpenFolderBackend,
    OsMotwBackend, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
    PRIORITY_ABOVE_NORMAL_CLASS, PRIORITY_BELOW_NORMAL_CLASS, PRIORITY_IDLE_CLASS,
    PRIORITY_NORMAL_CLASS, PROTOCOL_COMMAND_KEY, PROTOCOL_DESCRIPTION, PROTOCOL_KEY, PowerCancelFn,
    PowerScheduleFn, PowerTransitionTracker, PriorityBoostBackend, SINGLE_INSTANCE_ADOPT_RETRY,
    SINGLE_INSTANCE_COPY_KIND, SINGLE_INSTANCE_COPY_MAX, SINGLE_INSTANCE_ID,
    STATUS_INVALID_PARAMETER, SecondInstanceData, SystemOpenFolderBackend, SystemTimes,
    UPDATE_HANDOVER_ENV, UPDATE_READY_ADDRESS_ENV, UPDATE_READY_NONCE_ENV, UPDATE_RECONNECT_ENV,
    UPDATE_STARTUP_PENDING_MESSAGE, UPDATE_WINDOW_ENV, UnsupportedCpuBackend,
    UnsupportedDisplayCapturePower, WAILS_INSTANCE_PREFIX, WAILS_WINDOW_CLASS, WS_EX_LAYERED,
    WindowCandidate, WindowControlBackend, ZONE_IDENTIFIER, autostart_command, capture_launch,
    compute_boosted_priorities, deep_link_arg, filetime_value, mark_downloaded,
    mark_downloaded_with, normalize_window_opacity, opacity_to_alpha, parse_second_instance_copy,
    protocol_command, protocol_registry_entries, read_launch_args, resolve_windows_explorer_path,
    run_windows_desktop, select_window_for_process, single_instance_allowed, validate_local_folder,
    validate_motw_target_path,
};
pub use tray::{
    EMBEDDED_TRAY_ICON_32_PNG, EMBEDDED_TRAY_ICON_192_PNG, EMBEDDED_TRAY_ICON_ICO, IntRect,
    NoopTaskbarBackend, Nrgba, TRAY_AMBER, TRAY_BLACK, TRAY_COUNT_RED, TRAY_CYAN, TRAY_GRAY,
    TRAY_GREEN, TRAY_HALO, TRAY_HALO_SOFT, TRAY_ICO_SIZES, TRAY_ICON_SIZE, TRAY_INK, TRAY_RED,
    TRAY_STATE_COUNT, TRAY_UNREAD_BUCKETS, TRAY_UNREAD_MAX, TRAY_VIOLET, TRAY_WHITE,
    TaskbarBackend, TaskbarOverlayQueue, TaskbarOverlayState, TrayBackend, TrayCanvas,
    TrayController, TrayGlyph, TrayIcoImage, TrayIconCache, TrayIconKey, TrayIconState,
    TrayMenuState, TrayPresentation, TrayStatus, embedded_brand_logo_rgba, encode_rgba_png,
    taskbar_clamp_metric, tray_alpha_mask, tray_area_mask, tray_badge, tray_encode_icon,
    tray_has_corner_badge, tray_ico, tray_ico_entry, tray_logo_tint, tray_overlay_image,
    tray_present, tray_state_for, tray_state_image, tray_unread_bucket,
};
