//! Comprehensive headless verification suite for `noxa-ui`.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use egui::{
    Color32, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, ViewportId,
    accesskit::Role, vec2,
};
use noxa_client::app::SavedMessageReference;
use noxa_client::e2ee::DeviceWarning;
use noxa_client::{Bookmark, RecentServer, Settings, TrustStatus, validate_settings};
use noxa_ui::{
    ANIMATION_FPS, ActiveCallState, AdminRoleEntry, AdminTab, AnimationClock, AttachmentItem,
    AuditLogEntry, BanEntry, BlockedPerson, ButtonVariant, CenterViewMode, ChannelKind,
    ChannelNotifyDialog, ChannelTreeItem, ChatMessageItem, ChatToolAction, ComposerScope,
    ConfirmDialogState, ConnectionQuality, ConversationKey, DEVICE_LINK_UNKNOWN, DeliveryReceipt,
    DeviceLinkAction, DeviceLinkOffer, DeviceLinkStep, DialogState, DmConversationItem,
    E2eeBadgeState, Icon, LinkedDeviceEntry, LocalIdentityItem, MAX_TOASTS, MemberEntry,
    ModerationDialog, ModerationKind, ModerationRights, NativeHotkeyCapture, NoxaUiShell,
    OutboxItem, OutboxState, OwnStatus, PokeDialog, PollItem, PollOptionItem, PresenceStatus,
    ReactionChip, ReplyPreview, RulesPrompt, SOUND_CATALOG, SPEECH_CATALOG_DE, SPEECH_CATALOG_EN,
    SearchHit, ServerTabState, SettingsTab, SoundCategory, SpeakingRingState, SpeechLocale,
    StageLayout, StatusDialog, StatusExpiry, StreamQuality, StreamWatch, Theme, ThemeId,
    ToastSlideAnim, ToastTone, TofuPrompt, UiAction, UiState, UpdateCountdownAnim, UpdaterPhase,
    VideoTileKind, VideoTileState, VoiceDiagnosticsSummary, WebhookEntry, alternate_ease_in_out,
    build_font_definitions, button, css_filter_brightness_saturate, find_sound_cue,
    find_speech_cue, format_stream_stats, icon_button, is_safe_http_url, paint_icon,
    parse_hex_color, redact_error_secrets, sanitize_display_text, search_input, server_initial,
};

fn raw_input_sized(width: f32, height: f32) -> RawInput {
    RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, height))),
        viewport_id: ViewportId::ROOT,
        ..Default::default()
    }
}

fn run_shell_frame(
    ctx: &egui::Context,
    shell: &mut NoxaUiShell,
    state: &mut UiState,
    raw: RawInput,
    dt_secs: f32,
) -> (egui::FullOutput, Vec<UiAction>) {
    let mut emitted = Vec::new();
    let mut out = ctx.run_ui(raw, |ui| {
        emitted = shell.render_ui(ui, state, dt_secs);
    });
    out.textures_delta.clear();
    (out, emitted)
}

fn sample_workspace_state(message_count: usize) -> UiState {
    let mut state = UiState {
        show_login: false,
        unread_notifications: 2,
        ..Default::default()
    };

    let messages: Vec<ChatMessageItem> = (0..message_count)
        .map(|i| ChatMessageItem {
            read_only: false,
            unquotable: false,
            id: i as u64 + 1,
            author_uid: if i % 2 == 0 { "u-alice" } else { "u-bob" }.to_owned(),
            author_name: if i % 2 == 0 { "Alice" } else { "Bob" }.to_owned(),
            author_initials: if i % 2 == 0 { "A" } else { "B" }.to_owned(),
            author_color_hex: if i % 2 == 0 { "#34d9ef" } else { "#f2c078" }.to_owned(),
            timestamp: "14:22".to_owned(),
            sent_at_ms: 0,
            text: format!("Message #{i}: testing virtualized cross-message text selection."),
            version: 1,
            edited: i == 0,
            is_self: i % 2 == 0,
            is_system: false,
            e2ee_state: if i % 3 == 0 {
                E2eeBadgeState::Verified
            } else {
                E2eeBadgeState::Encrypted
            },
            reply_to: (i == 1).then(|| ReplyPreview {
                message_id: 1,
                author_name: "Alice".to_owned(),
                excerpt: "Message #0".to_owned(),
            }),
            reactions: if i == 0 {
                vec![ReactionChip {
                    emoji: "👍".to_owned(),
                    count: 3,
                    reacted_by_self: true,
                }]
            } else {
                Vec::new()
            },
            thread_count: if i == 0 { 4 } else { 0 },
            pinned: i == 0,
            saved: i == 1,
            attachments: if i == 0 {
                vec![AttachmentItem {
                    id: "att-1".to_owned(),
                    file_name: "architecture.pdf".to_owned(),
                    size_bytes: 2_450_000,
                    mime_type: "application/pdf".to_owned(),
                    encrypted: true,
                    upload_progress: Some(0.65),
                    download_progress: None,
                    is_voice_note: false,
                    duration_secs: None,
                    ..Default::default()
                }]
            } else {
                Vec::new()
            },
            poll: (i == 0).then(|| PollItem {
                id: "poll-1".to_owned(),
                question: "Next release window?".to_owned(),
                options: vec![
                    PollOptionItem {
                        id: "opt-1".to_owned(),
                        label: "Friday".to_owned(),
                        votes: 4,
                        voted_by_self: true,
                    },
                    PollOptionItem {
                        id: "opt-2".to_owned(),
                        label: "Monday".to_owned(),
                        votes: 2,
                        voted_by_self: false,
                    },
                ],
                total_votes: 6,
                multi_select: false,
                closed: false,
                ..Default::default()
            }),
            receipt: Some(DeliveryReceipt::Read),
        })
        .collect();

    state.servers.push(ServerTabState {
        tab_id: "srv-1".to_owned(),
        label: "Arctic Ops".to_owned(),
        addr: "voice.example.org:9443".to_owned(),
        nickname: "Alice".to_owned(),
        server_summary: "4 online · E2EE".to_owned(),
        server_version: "0.7.1".to_owned(),
        connected: true,
        reconnecting: false,
        latency_ms: Some(24),
        unread_count: 1,
        has_mention: true,
        can_manage_access: true,
        center_mode: CenterViewMode::ChannelChat,
        active_channel_id: 1,
        voice_channel_id: 1,
        active_dm_id: Some("dm-bob".to_owned()),
        details_open: true,
        channels: vec![
            ChannelTreeItem {
                id: 1,
                parent_id: 0,
                name: "Lobby".to_owned(),
                topic: "General voice & chat".to_owned(),
                kind: ChannelKind::Voice,
                depth: 0,
                recording: true,
                unread_count: 2,
                mention_count: 1,
                is_current_voice: true,
                ..Default::default()
            },
            ChannelTreeItem {
                id: 2,
                parent_id: 0,
                name: "deployments".to_owned(),
                topic: "Release coordination".to_owned(),
                kind: ChannelKind::Text,
                depth: 0,
                ..Default::default()
            },
        ],
        members: vec![
            MemberEntry {
                unique_id: "u-alice".to_owned(),
                nickname: "Alice".to_owned(),
                avatar_initials: "A".to_owned(),
                avatar_color_hex: "#34d9ef".to_owned(),
                presence: PresenceStatus::Online,
                voice_channel_id: 1,
                speaking: true,
                streaming: true,
                role_name: "Admin".to_owned(),
                is_self: true,
                ..Default::default()
            },
            MemberEntry {
                unique_id: "u-bob".to_owned(),
                nickname: "Bob".to_owned(),
                avatar_initials: "B".to_owned(),
                avatar_color_hex: "#f2c078".to_owned(),
                presence: PresenceStatus::Away,
                voice_channel_id: 1,
                muted: true,
                connecting: true,
                ..Default::default()
            },
        ],
        messages,
        dm_conversations: vec![DmConversationItem {
            id: "dm-bob".to_owned(),
            peer_uid: "u-bob".to_owned(),
            title: "Bob".to_owned(),
            is_group: false,
            member_count: 2,
            presence: PresenceStatus::Away,
            last_preview: "See you in lobby".to_owned(),
            last_timestamp: "14:20".to_owned(),
            unread_count: 1,
            e2ee_state: E2eeBadgeState::Verified,
            typing_peers: vec!["Bob".to_owned()],
            disappearing_ttl_secs: Some(3600),
            ..Default::default()
        }],
        active_call: Some(ActiveCallState {
            call_id: "call-1".to_owned(),
            label: "Lobby Voice".to_owned(),
            is_private_call: false,
            incoming_ringing: false,
            connection_phase: noxa_ui::CallConnectionPhase::Media,
            media_direction: String::new(),
            duration_secs: 420,
            mic_muted: false,
            mic_level: 0.0,
            deafened: false,
            ptt_mode: true,
            ptt_active: false,
            camera_on: true,
            screen_sharing: true,
            camera_busy: false,
            screen_busy: false,
            live: true,
            share: Some(noxa_ui::OwnShareStatus {
                source: "Display 1".to_owned(),
                width: 1920,
                height: 1080,
                fps: 29.7,
                bitrate_bps: 4_200_000,
                viewers: vec!["Ann".to_owned(), "Bob".to_owned()],
                viewer_count: Some(3),
                ..Default::default()
            }),
            low_bandwidth: false,
            recording_active: true,
            safety_number: Some("12345 67890 54321".to_owned()),
            verification: noxa_client::app::ContactVerification::Unverified,
            diagnostics: VoiceDiagnosticsSummary {
                rtt_ms: 24,
                jitter_ms: 1.4,
                packet_loss_pct: 0.0,
                codec: "Opus 48kHz".to_owned(),
                bitrate_kbps: 64,
                e2ee_epoch: 7,
            },
        }),
        video_tiles: vec![
            VideoTileState {
                id: "tile-1".to_owned(),
                owner_uid: "u-alice".to_owned(),
                owner_name: "Alice".to_owned(),
                kind: VideoTileKind::ScreenShare,
                height: 1080,
                fps: 60.0,
                bitrate_bps: 6_200_000,
                is_live: true,
                audio_source: true,
                focused: true,
                muted: false,
                quality: StreamQuality::High1080p60,
                ..VideoTileState::default()
            },
            VideoTileState {
                id: "tile-2".to_owned(),
                owner_uid: "u-bob".to_owned(),
                owner_name: "Bob".to_owned(),
                kind: VideoTileKind::Camera,
                height: 720,
                fps: 30.0,
                bitrate_bps: 1_500_000,
                is_live: true,
                audio_source: false,
                focused: false,
                muted: false,
                quality: StreamQuality::Auto,
                ..VideoTileState::default()
            },
        ],
        ..Default::default()
    });

    state.push_toast(1, "Connected", "Joined Arctic Ops", ToastTone::Success);
    state
}

#[test]
fn themes_and_local_fonts_cover_all_palettes() {
    assert_eq!(ThemeId::ALL.len(), 5);
    let mut bgs = BTreeSet::new();
    for &id in ThemeId::ALL {
        assert_eq!(ThemeId::from_setting(id.as_str()), id);
        let theme = Theme::from_id(id);
        let visuals = theme.to_visuals();
        assert_eq!(visuals.dark_mode, id.is_dark());
        bgs.insert((
            theme.colors.bg.r(),
            theme.colors.bg.g(),
            theme.colors.bg.b(),
        ));
    }
    assert_eq!(
        bgs.len(),
        5,
        "all 5 themes should have distinct backgrounds"
    );

    let settings = Settings {
        theme: "light".to_owned(),
        accent_color: "#ff6600".to_owned(),
        ui_font_size: 16,
        ..Default::default()
    };
    let custom = Theme::from_settings(&settings);
    assert_eq!(custom.id, ThemeId::Light);
    assert_eq!(custom.colors.accent, parse_hex_color("#ff6600").unwrap());
    assert_eq!(custom.typography.base_size, 16.0);

    let fonts = build_font_definitions();
    assert!(fonts.font_data.contains_key("outfit-latin"));
    assert!(fonts.font_data.contains_key("outfit-latin-ext"));
    assert!(fonts.font_data.contains_key("jetbrains-mono"));
}

#[test]
fn animations_match_css_and_js_timings_and_reduce_motion() {
    // Exact values from rust/spikes/ui-egui/src/main.rs `speaking_animation_timing`
    let near = |t: f64, want: f32| {
        let got = alternate_ease_in_out(t, 1.1);
        assert!((got - want).abs() < 0.002, "t={t}: got {got}, want {want}");
    };
    near(0.0, 0.0);
    near(0.275, 0.129);
    near(0.55, 0.5);
    near(1.1, 1.0);
    near(1.65, 0.5);
    near(2.2, 0.0);

    // Speaking ring reduced-motion matches speaking-avatar.css & speaking-avatar.js
    let reduced = SpeakingRingState::evaluate(12.34, true);
    assert!((reduced.brightness - 1.22).abs() < 1e-5);
    assert!((reduced.saturate - 1.08).abs() < 1e-5);
    assert!((reduced.plasma_time - 0.9).abs() < 1e-9);
    assert!(reduced.plasma_radius(0.0).is_finite());

    // 30 FPS paced clock
    let mut clock = AnimationClock::new(false);
    assert_eq!(ANIMATION_FPS, 30.0);
    assert!(!clock.advance(0.01));
    assert!(clock.advance(0.025));
    assert_eq!(clock.paced_tick_count(), 1);
    assert!(!clock.advance(f32::NAN));
    assert!(!clock.advance(-1.0));

    // Update countdown + bloom
    let mut countdown = UpdateCountdownAnim::new(10.0);
    assert!(!countdown.tick(4.0));
    assert!((countdown.remaining_fraction() - 0.6).abs() < 1e-5);
    assert_eq!(countdown.bloom_opacity(true), 1.0);
    assert!(countdown.tick(6.0));
    assert_eq!(countdown.remaining_secs, 0.0);

    // Toast rise-only 150ms animation (`REVIEW-584-585.md` #12)
    let entering = ToastSlideAnim::evaluate(0.075, 4.0, false, false);
    assert!(
        !entering.finished
            && entering.opacity > 0.0
            && entering.offset_x == 0.0
            && entering.offset_y > 0.0
    );
    let reduced_toast = ToastSlideAnim::evaluate(0.05, 4.0, false, true);
    assert_eq!(reduced_toast.opacity, 1.0);
    assert_eq!(reduced_toast.offset_x, 0.0);
    assert_eq!(reduced_toast.offset_y, 0.0);
    let done = ToastSlideAnim::evaluate(4.5, 4.0, false, false);
    assert!(done.finished);
}

#[test]
fn audio_and_speech_catalogs_match_existing_wav_assets() {
    assert_eq!(SOUND_CATALOG.len(), 33);
    assert_eq!(SPEECH_CATALOG_EN.len(), 129);
    assert_eq!(SPEECH_CATALOG_DE.len(), 129);
    assert_eq!(SoundCategory::ALL.len(), 5);

    assert!(find_sound_cue("connection_connected").is_some());
    assert!(find_sound_cue("ptt_on").is_some());
    assert!(find_speech_cue(SpeechLocale::En, "microphone_muted").is_some());
    assert!(find_speech_cue(SpeechLocale::De, "microphone_muted").is_some());

    let en_ids: BTreeSet<&str> = SPEECH_CATALOG_EN.iter().map(|c| c.id).collect();
    let de_ids: BTreeSet<&str> = SPEECH_CATALOG_DE.iter().map(|c| c.id).collect();
    assert_eq!(
        en_ids, de_ids,
        "EN and DE speech catalogs must have identical IDs"
    );

    // Verify every single catalog path points to an existing WAV file in the repo
    // without duplicating binary assets into noxa-ui.
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("repo root");
    for cue in SOUND_CATALOG {
        let p = cue.resolve_from_repo(&repo_root);
        assert!(p.is_file(), "missing sound wav: {}", p.display());
    }
    for cue in SPEECH_CATALOG_EN.iter().chain(SPEECH_CATALOG_DE.iter()) {
        let p = cue.resolve_from_repo(&repo_root);
        assert!(p.is_file(), "missing speech wav: {}", p.display());
    }
}

#[test]
fn model_helpers_match_shell_model_js() {
    assert_eq!(
        format_stream_stats(1080, 60.0, 6_200_000),
        "1080p60 · 6.2 Mbps"
    );
    assert_eq!(format_stream_stats(720, 30.0, 512_000), "720p30 · 512 kbps");
    assert_eq!(format_stream_stats(0, 0.0, 0), "");

    assert_eq!(server_initial("  [noXa] Ops"), "N");
    assert_eq!(server_initial(""), "");

    assert_eq!(
        ConnectionQuality::from_latency_ms(Some(25)),
        ConnectionQuality::Good
    );
    assert_eq!(
        ConnectionQuality::from_latency_ms(Some(140)),
        ConnectionQuality::Fair
    );
    assert_eq!(
        ConnectionQuality::from_latency_ms(Some(320)),
        ConnectionQuality::Poor
    );
    assert_eq!(
        ConnectionQuality::from_latency_ms(None),
        ConnectionQuality::Unknown
    );

    let tofu = TofuPrompt {
        server_addr: "voice.example.org:9443".to_owned(),
        fingerprint: "aa:bb".to_owned(),
        previous_fingerprint: Some("cc:dd".to_owned()),
        trust_status: TrustStatus::Mismatch,
    };
    assert!(tofu.is_mismatch());
}

#[test]
fn headless_renders_login_tofu_and_rules_flows() {
    let ctx = egui::Context::default();
    let mut shell = NoxaUiShell::default();
    let mut state = UiState::default();
    state.login.bookmarks.push(Bookmark {
        name: "Home Server".to_owned(),
        addr: "home.example.org:9443".to_owned(),
        nickname: "Alice".to_owned(),
        ..Default::default()
    });
    state.login.recents.push(RecentServer {
        addr: "recent.example.org:9443".to_owned(),
        nickname: "Alice".to_owned(),
        ..Default::default()
    });
    state.login.options_expanded = true;

    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    assert!(!out.shapes.is_empty());

    // TOFU prompt
    state.login.tofu_prompt = Some(TofuPrompt {
        server_addr: "voice.example.org:9443".to_owned(),
        fingerprint: "SHA256:0123456789abcdef".to_owned(),
        previous_fingerprint: Some("SHA256:fedcba9876543210".to_owned()),
        trust_status: TrustStatus::Mismatch,
    });
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    assert!(!out.shapes.is_empty());

    // Rules prompt
    state.login.tofu_prompt = None;
    state.login.rules_prompt = Some(RulesPrompt {
        server_name: "Arctic Ops".to_owned(),
        version: "v2".to_owned(),
        rules_text: "Be respectful and keep channels tidy.".to_owned(),
        accepted_checked: true,
    });
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    assert!(!out.shapes.is_empty());
}

#[test]
fn headless_renders_workspace_10k_messages_dm_stage_and_all_modals() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(10_000);

    // 1. Virtualized 10,000-message chat log + AccessKit tree verification
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    assert!(!out.shapes.is_empty());
    let ak = out
        .platform_output
        .accesskit_update
        .expect("AccessKit tree must be emitted when enabled");
    let roles: BTreeSet<Role> = ak.nodes.iter().map(|(_, n)| n.role()).collect();
    assert!(
        roles.contains(&Role::Toolbar),
        "top bar toolbar landmark missing"
    );
    assert!(
        roles.contains(&Role::Navigation),
        "sidebar navigation landmark missing"
    );
    assert!(roles.contains(&Role::Main), "main content landmark missing");
    assert!(
        roles.contains(&Role::Complementary),
        "details complementary landmark missing"
    );
    assert!(roles.contains(&Role::List), "chat list role missing");
    assert!(roles.contains(&Role::Button), "button roles missing");

    // 2. Direct Messages view & Channel Files view
    state.active_server_mut().unwrap().center_mode = CenterViewMode::DirectMessages;
    run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    state.active_server_mut().unwrap().center_mode = CenterViewMode::ChannelFiles;
    run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );

    // 3. Stage view across all 4 layouts + incoming call banner
    state.active_server_mut().unwrap().center_mode = CenterViewMode::Stage;
    state
        .active_server_mut()
        .unwrap()
        .active_call
        .as_mut()
        .unwrap()
        .incoming_ringing = true;
    for layout in [
        StageLayout::Grid,
        StageLayout::Focus,
        StageLayout::Stack,
        StageLayout::Theater,
    ] {
        state.active_server_mut().unwrap().stage_layout = layout;
        let (out, _) = run_shell_frame(
            &ctx,
            &mut shell,
            &mut state,
            raw_input_sized(1280.0, 800.0),
            0.016,
        );
        assert!(!out.shapes.is_empty());
    }

    // 4. Settings modal: render EVERY SINGLE ONE of the 10 tabs
    state.settings_draft.linked_devices.push(LinkedDeviceEntry {
        device_id: "dev-1".to_owned(),
        label: "Desktop Workstation".to_owned(),
        fingerprint: "ED25519:abcd1234".to_owned(),
        is_current: false,
        verified: true,
        warning: Some(DeviceWarning::OtherKey),
        last_seen: "Just now".to_owned(),
    });
    state.dialog = DialogState::Settings;
    for &tab in SettingsTab::ALL {
        state.settings_draft.active_tab = tab;
        let (out, _) = run_shell_frame(
            &ctx,
            &mut shell,
            &mut state,
            raw_input_sized(1280.0, 800.0),
            0.016,
        );
        assert!(!out.shapes.is_empty());
    }

    // 5. Admin modal: render all 5 tabs
    state.admin_panel.roles.push(AdminRoleEntry {
        id: "r-mod".to_owned(),
        name: "Moderator".to_owned(),
        color_hex: "#34d9ef".to_owned(),
        member_count: 3,
        capabilities: vec![("channel.create".to_owned(), true)],
        ..Default::default()
    });
    state.admin_panel.bans.push(BanEntry {
        id: "ban-1".to_owned(),
        target_name: "Spammer".to_owned(),
        reason: "Flooding".to_owned(),
        expires_at: "Permanent".to_owned(),
    });
    state.admin_panel.audit_entries.push(AuditLogEntry {
        timestamp: "2026-12-28T12:00:00Z".to_owned(),
        actor: "Alice".to_owned(),
        action: "role.update".to_owned(),
        detail: "Updated Moderator".to_owned(),
    });
    state.admin_panel.webhooks.push(WebhookEntry {
        id: "wh-1".to_owned(),
        name: "CI Bot".to_owned(),
        channel_name: "deployments".to_owned(),
        enabled: true,
    });
    state.dialog = DialogState::Admin;
    for &tab in AdminTab::ALL {
        state.admin_panel.active_tab = tab;
        run_shell_frame(
            &ctx,
            &mut shell,
            &mut state,
            raw_input_sized(1280.0, 800.0),
            0.016,
        );
    }

    // 6. Unified Search, Quick Switcher, Updater phases, Confirm, About
    state.unified_search.hits.push(SearchHit {
        channel_name: "Lobby".to_owned(),
        author_name: "Alice".to_owned(),
        timestamp: "14:22".to_owned(),
        snippet: "architecture.pdf".to_owned(),
        has_attachment: true,
        ..Default::default()
    });
    state.dialog = DialogState::UnifiedSearch;
    run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );

    state.dialog = DialogState::QuickSwitcher {
        query: "audio".to_owned(),
    };
    run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );

    state.updater.visible = true;
    state.updater.current_version = "0.7.1".to_owned();
    state.updater.target_version = "0.7.2".to_owned();
    state.updater.progress_pct = 62.0;
    state.updater.countdown_secs = Some(15.0);
    state.dialog = DialogState::Updater;
    for phase in [
        UpdaterPhase::Available,
        UpdaterPhase::Downloading,
        UpdaterPhase::ReadyToRestart,
        UpdaterPhase::Error,
    ] {
        state.updater.phase = phase;
        run_shell_frame(
            &ctx,
            &mut shell,
            &mut state,
            raw_input_sized(1280.0, 800.0),
            0.016,
        );
    }

    state.dialog = DialogState::Confirm(ConfirmDialogState {
        id: "confirm-leave".to_owned(),
        title: "Disconnect".to_owned(),
        body: "Leave the server?".to_owned(),
        confirm_label: "Disconnect".to_owned(),
        danger: true,
        ..Default::default()
    });
    run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );

    state.dialog = DialogState::About;
    run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
}

#[test]
fn keyboard_shortcuts_open_and_escape_dismisses_modals() {
    let ctx = egui::Context::default();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(5);

    // Ctrl+K opens Quick Switcher
    let mut raw = raw_input_sized(1280.0, 800.0);
    raw.events.push(Event::Key {
        key: Key::K,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::COMMAND,
    });
    let (_, actions) = run_shell_frame(&ctx, &mut shell, &mut state, raw, 0.016);
    assert!(matches!(state.dialog, DialogState::QuickSwitcher { .. }));
    assert!(actions.contains(&UiAction::OpenQuickSwitcher));

    // Escape closes active dialog
    let mut esc = raw_input_sized(1280.0, 800.0);
    esc.events.push(Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    let (_, actions) = run_shell_frame(&ctx, &mut shell, &mut state, esc, 0.016);
    assert_eq!(state.dialog, DialogState::None);
    assert!(actions.contains(&UiAction::CloseDialog));
}

#[test]
fn tooltip_contract_icon_only_has_tooltip_and_text_button_has_none() {
    let ctx = egui::Context::default();
    noxa_ui::install_fonts(&ctx);
    let theme = Theme::default();
    ctx.all_styles_mut(|s| {
        s.interaction.tooltip_delay = 0.0;
    });

    let mut icon_center = Pos2::ZERO;
    let mut text_center = Pos2::ZERO;
    let mut icon_id = egui::Id::NULL;
    let mut text_id = egui::Id::NULL;

    // Frame 1: locate both buttons
    let mut out = ctx.run_ui(raw_input_sized(400.0, 200.0), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let ir = icon_button(ui, &theme, Icon::Close, "Close item", false, false);
            icon_center = ir.rect.center();
            icon_id = ir.id;
            let tr = button(ui, &theme, "Save Changes", ButtonVariant::Primary);
            text_center = tr.rect.center();
            text_id = tr.id;
        });
    });
    out.textures_delta.clear();

    // Hover icon-only button across two frames so egui opens the tooltip popup
    for step in 0..2 {
        let mut hover_icon = raw_input_sized(400.0, 200.0);
        hover_icon.time = Some(1.0 + step as f64 * 0.5);
        hover_icon.events.push(Event::PointerMoved(icon_center));
        let mut out = ctx.run_ui(hover_icon, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let r = icon_button(ui, &theme, Icon::Close, "Close item", false, false);
                assert!(r.hovered());
                let _ = button(ui, &theme, "Save Changes", ButtonVariant::Primary);
            });
        });
        out.textures_delta.clear();
    }
    assert!(
        egui::Tooltip::was_tooltip_open_last_frame(&ctx, icon_id),
        "icon-only button MUST show hover tooltip"
    );

    // Hover text button across two frames: MUST NOT display tooltip popup
    for step in 0..2 {
        let mut hover_text = raw_input_sized(400.0, 200.0);
        hover_text.time = Some(3.0 + step as f64 * 0.5);
        hover_text.events.push(Event::PointerMoved(text_center));
        let mut out = ctx.run_ui(hover_text, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = icon_button(ui, &theme, Icon::Close, "Close item", false, false);
                let r = button(ui, &theme, "Save Changes", ButtonVariant::Primary);
                assert!(r.hovered());
            });
        });
        out.textures_delta.clear();
    }
    assert!(
        !egui::Tooltip::was_tooltip_open_last_frame(&ctx, text_id),
        "button with visible text MUST NOT show hover tooltip"
    );
}

fn find_ak_node_rect(out: &egui::FullOutput, label: &str) -> Option<Rect> {
    let ak = out.platform_output.accesskit_update.as_ref()?;
    for (_, node) in &ak.nodes {
        if (node.label() == Some(label) || node.value() == Some(label))
            && let Some(b) = node.bounds()
        {
            return Some(Rect::from_min_max(
                Pos2::new(b.x0 as f32, b.y0 as f32),
                Pos2::new(b.x1 as f32, b.y1 as f32),
            ));
        }
    }
    None
}

fn click_at(
    ctx: &egui::Context,
    shell: &mut NoxaUiShell,
    state: &mut UiState,
    pos: Pos2,
    size: (f32, f32),
) -> (egui::FullOutput, Vec<UiAction>) {
    let mut down = raw_input_sized(size.0, size.1);
    down.events.push(Event::PointerMoved(pos));
    down.events.push(Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    let (_, mut acts) = run_shell_frame(ctx, shell, state, down, 0.016);

    let mut up = raw_input_sized(size.0, size.1);
    up.events.push(Event::PointerMoved(pos));
    up.events.push(Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    let (out, more) = run_shell_frame(ctx, shell, state, up, 0.016);
    acts.extend(more);
    (out, acts)
}

#[test]
fn modal_backdrop_click_keeps_dialog_above_scrim_and_blocks_background_keyboard() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(3);

    // Frame 1: focus the background chat composer.
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    let composer_rect = find_ak_node_rect(&out, "Message composer").expect("composer rect");
    click_at(
        &ctx,
        &mut shell,
        &mut state,
        composer_rect.center(),
        (1280.0, 800.0),
    );

    // Open About modal while composer was focused.
    state.dialog = DialogState::About;
    run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );

    // Typing + Enter while modal is open MUST NOT reach the background chat composer.
    let mut type_raw = raw_input_sized(1280.0, 800.0);
    type_raw.events.push(Event::Text("leaked".to_owned()));
    type_raw.events.push(Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    let (_, acts) = run_shell_frame(&ctx, &mut shell, &mut state, type_raw, 0.016);
    assert!(
        state.active_server().unwrap().composer_text.is_empty(),
        "background composer received text behind modal"
    );
    assert!(
        !acts
            .iter()
            .any(|a| matches!(a, UiAction::SendMessage { .. })),
        "background composer submitted behind modal"
    );

    // Click outside the modal on the backdrop scrim, then click the modal's Close dialog icon.
    let (after_backdrop, _) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        Pos2::new(10.0, 790.0),
        (1280.0, 800.0),
    );
    assert_eq!(state.dialog, DialogState::About);
    let close_rect =
        find_ak_node_rect(&after_backdrop, "Close dialog").expect("modal close icon rect");
    let (_, close_acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        close_rect.center(),
        (1280.0, 800.0),
    );
    assert_eq!(
        state.dialog,
        DialogState::None,
        "modal close button must still receive clicks after clicking backdrop"
    );
    assert!(close_acts.contains(&UiAction::CloseDialog));
}

#[test]
fn vector_icons_render_every_variant_without_glyph_fallbacks() {
    let ctx = egui::Context::default();
    noxa_ui::install_fonts(&ctx);
    for &icon in Icon::ALL {
        let mut out = ctx.run_ui(raw_input_sized(64.0, 64.0), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let rect = Rect::from_min_size(Pos2::new(8.0, 8.0), vec2(24.0, 24.0));
                paint_icon(ui, icon, rect, Color32::WHITE);
            });
        });
        out.textures_delta.clear();
        assert!(
            !out.shapes.is_empty(),
            "vector icon {icon:?} produced no painted shapes"
        );
    }
}

#[test]
fn dm_send_requires_selected_conversation_and_forces_direct_scope() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);

    // Enter DM mode with NO active DM conversation while composer_scope was Server.
    {
        let srv = state.active_server_mut().unwrap();
        srv.center_mode = CenterViewMode::DirectMessages;
        srv.active_dm_id = None;
        srv.composer_scope = ComposerScope::Server;
        srv.composer_text = "secret dm".to_owned();
    }
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    let send_rect = find_ak_node_rect(&out, "Send").expect("Send button");
    let (_, acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        send_rect.center(),
        (1280.0, 800.0),
    );
    assert!(
        !acts
            .iter()
            .any(|a| matches!(a, UiAction::SendMessage { .. })),
        "DM submission must be blocked when no DM conversation is selected"
    );

    // Select a valid DM conversation while composer_scope is still Server -> MUST send as Direct.
    // Text from before the selection had no recipient and must not go to this one.
    state.active_server_mut().unwrap().active_dm_id = Some("dm-bob".to_owned());
    run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    assert_eq!(state.active_server().unwrap().composer_text, "");
    state.active_server_mut().unwrap().composer_text = "secret dm".to_owned();
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    let send_rect = find_ak_node_rect(&out, "Send").expect("Send button");
    let (_, acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        send_rect.center(),
        (1280.0, 800.0),
    );
    assert!(
        acts.iter().any(|a| matches!(
            a,
            UiAction::SendMessage {
                channel_id: 0,
                dm_id: Some(dm),
                scope: ComposerScope::Direct,
                text,
                ..
            } if dm == "dm-bob" && text == "secret dm"
        )),
        "expected Direct DM SendMessage, got {acts:?}"
    );
}

#[test]
fn variable_height_chat_virtualization_renders_tall_message_and_large_history() {
    let ctx = egui::Context::default();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(300);
    // Make message #0 very tall (many wrapped lines + attachment + poll + link preview).
    state.active_server_mut().unwrap().messages[0].text = (0..40)
        .map(|i| format!("Tall line {i} with extra wrapped content"))
        .collect::<Vec<_>>()
        .join("\n");

    for _ in 0..3 {
        let (out, _) = run_shell_frame(
            &ctx,
            &mut shell,
            &mut state,
            raw_input_sized(1280.0, 800.0),
            0.016,
        );
        assert!(!out.shapes.is_empty());
    }
}

#[test]
fn activation_meter_edits_the_threshold_at_its_visible_position() {
    for size in [(1280.0, 800.0), (960.0, 720.0)] {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = NoxaUiShell::default();
        let mut state = sample_workspace_state(1);
        state.dialog = DialogState::Settings;
        state.settings_draft.active_tab = SettingsTab::AudioVoice;
        state.voice.mic_check.phase = noxa_ui::MicCheckPhase::Testing;
        state.voice.mic_check.level = 0.25;
        for _ in 0..3 {
            run_shell_frame(
                &ctx,
                &mut shell,
                &mut state,
                raw_input_sized(size.0, size.1),
                0.016,
            );
        }
        let (out, _) = run_shell_frame(
            &ctx,
            &mut shell,
            &mut state,
            raw_input_sized(size.0, size.1),
            0.016,
        );
        let meter = find_ak_node_rect(&out, "Voice activation threshold").unwrap();
        let value = find_ak_node_rect(&out, "Threshold percentage").unwrap();
        assert!(
            meter.right() <= value.left() && value.right() <= size.0,
            "{meter:?} {value:?}"
        );
        for fraction in [0.75, 0.25] {
            state.voice.mic_check.level = fraction;
            let (out, _) = run_shell_frame(
                &ctx,
                &mut shell,
                &mut state,
                raw_input_sized(size.0, size.1),
                0.016,
            );
            let meter = find_ak_node_rect(&out, "Voice activation threshold").unwrap();
            assert!(
                out.shapes.iter().any(|paint| {
                    matches!(&paint.shape, egui::Shape::Rect(fill)
                    if fill.rect.min.distance(meter.min) < 1.0
                        && (fill.rect.width() - meter.width() * fraction).abs() < 1.0
                        && paint.clip_rect.contains_rect(meter))
                }),
                "live level {fraction} must be visible inside {meter:?}"
            );
            let at = Pos2::new(meter.left() + meter.width() * fraction, meter.center().y);
            click_at(&ctx, &mut shell, &mut state, at, size);
            let actual = state.settings_draft.settings.vad_threshold;
            assert!(
                (actual - f64::from(fraction) * 100.0).abs() < 3.0,
                "{meter:?} at {at:?} got {actual}"
            );
            assert!(state.settings_draft.dirty);
        }
        let start = meter.center();
        let end = Pos2::new(meter.right() - 1.0, start.y);
        for (pos, pressed) in [(start, Some(true)), (end, None), (end, Some(false))] {
            let mut input = raw_input_sized(size.0, size.1);
            input.events.push(Event::PointerMoved(pos));
            if let Some(pressed) = pressed {
                input.events.push(Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                });
            }
            run_shell_frame(&ctx, &mut shell, &mut state, input, 0.016);
        }
        assert!(state.settings_draft.settings.vad_threshold > 97.0);
    }
}

#[test]
fn vad_threshold_stays_on_1_to_100_percentage_scale_and_validates() {
    let ctx = egui::Context::default();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);
    state.dialog = DialogState::Settings;
    state.settings_draft.active_tab = SettingsTab::AudioVoice;
    assert_eq!(state.settings_draft.settings.vad_threshold, 50.0);

    run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    assert!(
        (state.settings_draft.settings.vad_threshold - 50.0).abs() < 1e-6,
        "rendering AudioVoice tab must not clamp vad_threshold from 50.0 to 1.0 (got {})",
        state.settings_draft.settings.vad_threshold
    );
    assert!(validate_settings(&state.settings_draft.settings).is_ok());
    for saved in [0.0, 110.0] {
        state.settings_draft.settings.vad_threshold = saved;
        run_shell_frame(
            &ctx,
            &mut shell,
            &mut state,
            raw_input_sized(1280.0, 800.0),
            0.016,
        );
        assert_eq!(state.settings_draft.settings.vad_threshold, saved);
        assert!(!state.settings_draft.dirty);
    }
}

#[test]
fn ptt_hold_disabled_without_voice_and_releases_when_pointer_drifts_outside() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);

    // 1. Without active voice call, pressing Hold to Talk must not activate PTT.
    state.active_server_mut().unwrap().active_call = None;
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    let ptt_rect = find_ak_node_rect(&out, "Hold to talk").expect("PTT button");
    let (_, acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        ptt_rect.center(),
        (1280.0, 800.0),
    );
    assert!(!acts.contains(&UiAction::SetPttActive(true)));

    // 2. With active voice call, press on button, drift outside, then release -> emits SetPttActive(false).
    state = sample_workspace_state(1);
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    let ptt_rect = find_ak_node_rect(&out, "Hold to talk").expect("PTT button");
    let mut press = raw_input_sized(1280.0, 800.0);
    press.events.push(Event::PointerMoved(ptt_rect.center()));
    press.events.push(Event::PointerButton {
        pos: ptt_rect.center(),
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    let (_, down_acts) = run_shell_frame(&ctx, &mut shell, &mut state, press, 0.016);
    assert!(down_acts.contains(&UiAction::SetPttActive(true)));
    assert!(
        state
            .active_server()
            .unwrap()
            .active_call
            .as_ref()
            .unwrap()
            .ptt_active
    );

    // Release far outside the button rect
    let outside = Pos2::new(950.0, 120.0);
    let mut release = raw_input_sized(1280.0, 800.0);
    release.events.push(Event::PointerMoved(outside));
    release.events.push(Event::PointerButton {
        pos: outside,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    let (_, up_acts) = run_shell_frame(&ctx, &mut shell, &mut state, release, 0.016);
    assert!(
        up_acts.contains(&UiAction::SetPttActive(false)),
        "PTT must release when mouse button is released outside button rect"
    );
    assert!(
        !state
            .active_server()
            .unwrap()
            .active_call
            .as_ref()
            .unwrap()
            .ptt_active
    );

    // 3. Keyboard-owned PTT (not pressed via pointer) must remain active across idle frames.
    state
        .active_server_mut()
        .unwrap()
        .active_call
        .as_mut()
        .unwrap()
        .ptt_active = true;
    let (_, idle_acts) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    assert!(!idle_acts.contains(&UiAction::SetPttActive(false)));
    assert!(
        state
            .active_server()
            .unwrap()
            .active_call
            .as_ref()
            .unwrap()
            .ptt_active
    );
}

#[test]
fn stage_back_to_chat_and_sidebar_channel_click_exit_stage() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    state.active_server_mut().unwrap().center_mode = CenterViewMode::Stage;

    // 1. Stage header "Back to Chat" exits Stage
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    let back_rect = find_ak_node_rect(&out, "Back to Chat").expect("Back to Chat button");
    click_at(
        &ctx,
        &mut shell,
        &mut state,
        back_rect.center(),
        (1280.0, 800.0),
    );
    assert_eq!(
        state.active_server().unwrap().center_mode,
        CenterViewMode::ChannelChat
    );

    // 2. Sidebar text channel click from Stage exits Stage
    state.active_server_mut().unwrap().center_mode = CenterViewMode::Stage;
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    let ch_rect =
        find_ak_node_rect(&out, "Text channel deployments").expect("deployments text channel");
    click_at(
        &ctx,
        &mut shell,
        &mut state,
        ch_rect.center(),
        (1280.0, 800.0),
    );
    assert_eq!(
        state.active_server().unwrap().center_mode,
        CenterViewMode::ChannelChat
    );
    assert_eq!(state.active_server().unwrap().active_channel_id, 2);
}

#[test]
fn tofu_mismatch_puts_abort_first_suppresses_shortcuts_and_bookmark_clears_password() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = UiState::default();
    state.login.tofu_prompt = Some(TofuPrompt {
        server_addr: "voice.example.org:9443".to_owned(),
        fingerprint: String::new(),
        previous_fingerprint: Some("SHA256:old".to_owned()),
        trust_status: TrustStatus::Mismatch,
    });

    // Ctrl+K and Ctrl+, must be suppressed during TOFU gate
    let mut shortcut = raw_input_sized(1280.0, 800.0);
    shortcut.events.push(Event::Key {
        key: Key::K,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::COMMAND,
    });
    let (out, acts) = run_shell_frame(&ctx, &mut shell, &mut state, shortcut, 0.016);
    assert_eq!(state.dialog, DialogState::None);
    assert!(!acts.contains(&UiAction::OpenQuickSwitcher));
    assert!(
        find_ak_node_rect(&out, "Admin").is_none(),
        "Admin menu must be hidden while login/TOFU gate is active"
    );

    let abort_rect = find_ak_node_rect(&out, "Abort Connection").expect("Abort Connection button");
    let replace_rect = find_ak_node_rect(&out, "Replace Pinned Certificate")
        .expect("Replace Pinned Certificate button");
    assert!(
        abort_rect.left() < replace_rect.left(),
        "Abort Connection must appear before Replace Pinned Certificate on mismatch"
    );

    // Clicking disabled Replace button with empty fingerprint must NOT emit TofuAccept
    let (_, accept_acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        replace_rect.center(),
        (1280.0, 800.0),
    );
    assert!(
        !accept_acts
            .iter()
            .any(|a| matches!(a, UiAction::TofuAccept { .. }))
    );

    // Selecting a different bookmark clears the previous server's password
    state.login.tofu_prompt = None;
    state.login.addr = "server-a.example:9443".to_owned();
    state.login.password = "server-a-secret".to_owned();
    state.login.bookmarks.push(Bookmark {
        name: "Server B".to_owned(),
        addr: "server-b.example:9443".to_owned(),
        nickname: "Alice".to_owned(),
        ..Default::default()
    });
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    let bm_rect =
        find_ak_node_rect(&out, "Alice @ server-b.example:9443").expect("bookmark button");
    click_at(
        &ctx,
        &mut shell,
        &mut state,
        bm_rect.center(),
        (1280.0, 800.0),
    );
    assert_eq!(state.login.addr, "server-b.example:9443");
    assert!(
        state.login.password.is_empty(),
        "switching to a different server must clear previous password"
    );
}

#[test]
fn only_plain_http_urls_are_safe() {
    assert!(is_safe_http_url("https://example.org/watch?v=1"));
    assert!(is_safe_http_url("HTTP://localhost:8080/ok"));
    assert!(is_safe_http_url("https://[::1]:8443/path"));
    assert!(!is_safe_http_url("javascript:alert(1)"));
    assert!(!is_safe_http_url("file:///C:/Windows/System32/calc.exe"));
    assert!(!is_safe_http_url(
        "data:text/html,<script>alert(1)</script>"
    ));
    assert!(!is_safe_http_url("https:///no-host"));
    assert!(!is_safe_http_url("https://user@phish.example/"));
    assert!(!is_safe_http_url("https://example.org/bad\nline"));
}

#[test]
fn password_is_redacted_in_debug_and_skipped_in_serde() {
    let mut state = UiState::default();
    state.login.password = "super-secret-pass-99".to_owned();

    let dbg_login = format!("{:?}", state.login);
    assert!(dbg_login.contains("[REDACTED]"));
    assert!(!dbg_login.contains("super-secret-pass-99"));

    // Verify `#[serde(skip)]` on `LoginFormState::password` without adding dev-dependencies.
    struct FieldCollector {
        keys: Vec<&'static str>,
        strings: Vec<String>,
    }
    #[derive(Debug)]
    struct DummyErr;
    impl std::fmt::Display for DummyErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("dummy")
        }
    }
    impl std::error::Error for DummyErr {}
    impl serde::ser::Error for DummyErr {
        fn custom<T: std::fmt::Display>(_msg: T) -> Self {
            Self
        }
    }
    struct NoopSeq<'a>(&'a mut FieldCollector);
    impl serde::ser::SerializeSeq for NoopSeq<'_> {
        type Ok = ();
        type Error = DummyErr;
        fn serialize_element<T: ?Sized + serde::Serialize>(
            &mut self,
            v: &T,
        ) -> Result<(), DummyErr> {
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), DummyErr> {
            Ok(())
        }
    }
    impl serde::ser::SerializeTuple for NoopSeq<'_> {
        type Ok = ();
        type Error = DummyErr;
        fn serialize_element<T: ?Sized + serde::Serialize>(
            &mut self,
            v: &T,
        ) -> Result<(), DummyErr> {
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), DummyErr> {
            Ok(())
        }
    }
    impl serde::ser::SerializeTupleStruct for NoopSeq<'_> {
        type Ok = ();
        type Error = DummyErr;
        fn serialize_field<T: ?Sized + serde::Serialize>(&mut self, v: &T) -> Result<(), DummyErr> {
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), DummyErr> {
            Ok(())
        }
    }
    impl serde::ser::SerializeTupleVariant for NoopSeq<'_> {
        type Ok = ();
        type Error = DummyErr;
        fn serialize_field<T: ?Sized + serde::Serialize>(&mut self, v: &T) -> Result<(), DummyErr> {
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), DummyErr> {
            Ok(())
        }
    }
    impl serde::ser::SerializeMap for NoopSeq<'_> {
        type Ok = ();
        type Error = DummyErr;
        fn serialize_key<T: ?Sized + serde::Serialize>(&mut self, k: &T) -> Result<(), DummyErr> {
            k.serialize(&mut *self.0)
        }
        fn serialize_value<T: ?Sized + serde::Serialize>(&mut self, v: &T) -> Result<(), DummyErr> {
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), DummyErr> {
            Ok(())
        }
    }
    impl serde::ser::SerializeStruct for NoopSeq<'_> {
        type Ok = ();
        type Error = DummyErr;
        fn serialize_field<T: ?Sized + serde::Serialize>(
            &mut self,
            key: &'static str,
            v: &T,
        ) -> Result<(), DummyErr> {
            self.0.keys.push(key);
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), DummyErr> {
            Ok(())
        }
    }
    impl serde::ser::SerializeStructVariant for NoopSeq<'_> {
        type Ok = ();
        type Error = DummyErr;
        fn serialize_field<T: ?Sized + serde::Serialize>(
            &mut self,
            key: &'static str,
            v: &T,
        ) -> Result<(), DummyErr> {
            self.0.keys.push(key);
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), DummyErr> {
            Ok(())
        }
    }
    impl<'a> serde::Serializer for &'a mut FieldCollector {
        type Ok = ();
        type Error = DummyErr;
        type SerializeSeq = NoopSeq<'a>;
        type SerializeTuple = NoopSeq<'a>;
        type SerializeTupleStruct = NoopSeq<'a>;
        type SerializeTupleVariant = NoopSeq<'a>;
        type SerializeMap = NoopSeq<'a>;
        type SerializeStruct = NoopSeq<'a>;
        type SerializeStructVariant = NoopSeq<'a>;

        fn serialize_bool(self, _: bool) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_i8(self, _: i8) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_i16(self, _: i16) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_i32(self, _: i32) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_i64(self, _: i64) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_u8(self, _: u8) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_u16(self, _: u16) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_u32(self, _: u32) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_u64(self, _: u64) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_f32(self, _: f32) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_f64(self, _: f64) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_char(self, _: char) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_str(self, v: &str) -> Result<(), DummyErr> {
            self.strings.push(v.to_owned());
            Ok(())
        }
        fn serialize_bytes(self, _: &[u8]) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_none(self) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_some<T: ?Sized + serde::Serialize>(self, v: &T) -> Result<(), DummyErr> {
            v.serialize(self)
        }
        fn serialize_unit(self) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_unit_struct(self, _: &'static str) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_unit_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
        ) -> Result<(), DummyErr> {
            Ok(())
        }
        fn serialize_newtype_struct<T: ?Sized + serde::Serialize>(
            self,
            _: &'static str,
            v: &T,
        ) -> Result<(), DummyErr> {
            v.serialize(self)
        }
        fn serialize_newtype_variant<T: ?Sized + serde::Serialize>(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            v: &T,
        ) -> Result<(), DummyErr> {
            v.serialize(self)
        }
        fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, DummyErr> {
            Ok(NoopSeq(self))
        }
        fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, DummyErr> {
            Ok(NoopSeq(self))
        }
        fn serialize_tuple_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeTupleStruct, DummyErr> {
            Ok(NoopSeq(self))
        }
        fn serialize_tuple_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeTupleVariant, DummyErr> {
            Ok(NoopSeq(self))
        }
        fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, DummyErr> {
            Ok(NoopSeq(self))
        }
        fn serialize_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeStruct, DummyErr> {
            Ok(NoopSeq(self))
        }
        fn serialize_struct_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeStructVariant, DummyErr> {
            Ok(NoopSeq(self))
        }
    }

    let mut collector = FieldCollector {
        keys: Vec::new(),
        strings: Vec::new(),
    };
    serde::Serialize::serialize(&state.login, &mut collector).expect("serialize login state");
    assert!(
        !collector.keys.contains(&"password"),
        "LoginFormState::password must be skipped during serialization"
    );
    assert!(
        !collector
            .strings
            .iter()
            .any(|s| s.contains("super-secret-pass-99")),
        "password value must not appear in serialized LoginFormState"
    );

    let act = UiAction::ConnectSubmit {
        addr: "voice.example:9443".to_owned(),
        nickname: "Alice".to_owned(),
        display_name: String::new(),
        password: "super-secret-pass-99".to_owned(),
        server_password: "secret-server-pass-42".to_owned(),
        remember_password: false,
        guest_mode: false,
    };
    let dbg_act = format!("{act:?}");
    assert!(dbg_act.contains("[REDACTED]"));
    assert!(!dbg_act.contains("super-secret-pass-99"));
    assert!(!dbg_act.contains("secret-server-pass-42"));
}

#[test]
fn settings_cancel_and_escape_revert_changes_and_escape_on_confirm_emits_false() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);

    // Open Settings and make uncommitted changes
    state.settings_draft.begin_edit();
    state.dialog = DialogState::Settings;
    state.settings_draft.settings.display_name = "TempName".to_owned();
    state.settings_draft.settings.reduce_motion = true;
    state.settings_draft.settings.speech_language = "de".to_owned();
    state.settings_draft.speech_locale = SpeechLocale::De;

    // Run 2 frames so egui::Modal completes its initial centering sizing pass.
    run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    let cancel_rect = find_ak_node_rect(&out, "Cancel").expect("Settings Cancel button");
    click_at(
        &ctx,
        &mut shell,
        &mut state,
        cancel_rect.center(),
        (1280.0, 800.0),
    );
    assert_eq!(state.dialog, DialogState::None);
    assert!(state.settings_draft.settings.display_name.is_empty());
    assert!(!state.settings_draft.settings.reduce_motion);
    assert_eq!(state.settings_draft.speech_locale, SpeechLocale::En);

    // Escape on Confirm dialog must emit ConfirmDialogResult { confirmed: false }
    state.dialog = DialogState::Confirm(ConfirmDialogState {
        id: "confirm-kick".to_owned(),
        title: "Kick".to_owned(),
        body: "Kick user?".to_owned(),
        confirm_label: "Kick".to_owned(),
        danger: true,
        ..Default::default()
    });
    let mut esc = raw_input_sized(1280.0, 800.0);
    esc.events.push(Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    let (_, acts) = run_shell_frame(&ctx, &mut shell, &mut state, esc, 0.016);
    assert_eq!(state.dialog, DialogState::None);
    assert!(acts.contains(&UiAction::ConfirmDialogResult {
        id: "confirm-kick".to_owned(),
        confirmed: false,
    }));
}

#[test]
fn top_bar_with_eight_long_server_tabs_keeps_window_controls_in_viewport() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);

    for i in 2..=8 {
        state.servers.push(ServerTabState {
            tab_id: format!("srv-{i}"),
            label: format!("Very Long Organization Voice Server Name #{i}"),
            connected: true,
            ..Default::default()
        });
    }

    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    for control in ["Minimize window", "Maximize window", "Close window"] {
        let rect = find_ak_node_rect(&out, control)
            .unwrap_or_else(|| panic!("missing window control: {control}"));
        assert!(
            rect.left() >= 0.0 && rect.right() <= 1280.5,
            "window control `{control}` pushed outside 1280px viewport: {rect:?}"
        );
    }
}

#[test]
fn pokes_collect_in_one_popup_above_other_dialogs() {
    let poke = |nickname: &str, message: &str| noxa_ui::PokeEntry {
        nickname: nickname.to_owned(),
        message: message.to_owned(),
        ..Default::default()
    };
    let pokes = vec![poke("Alice", "wake up"), poke("", "")];
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(3);
    state.dialog = DialogState::About;
    state.incoming_pokes.clone_from(&pokes);
    for _ in 0..2 {
        run_shell_frame(
            &ctx,
            &mut shell,
            &mut state,
            raw_input_sized(1400.0, 900.0),
            0.5,
        );
    }
    let input = raw_input_sized(1400.0, 900.0);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
    for text in [
        "You were poked",
        "Alice poked you",
        "wake up",
        "Someone poked you",
        "No message included.",
    ] {
        assert!(find_ak_node_rect(&out, text).is_some(), "'{text}' missing");
    }

    let mut input = raw_input_sized(1400.0, 900.0);
    input.events.push(Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    let (_, actions) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
    assert_eq!(actions, [UiAction::DismissPokes]);
    assert!(state.incoming_pokes.is_empty());
    assert_eq!(state.dialog, DialogState::About);

    state.incoming_pokes = pokes;
    let actions = click_label(&ctx, &mut shell, &mut state, "OK");
    assert!(actions.contains(&UiAction::DismissPokes));
    assert!(state.incoming_pokes.is_empty());
}

#[test]
fn a_new_device_of_a_contact_shows_only_in_the_chat_with_them() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(3);
    let srv = &mut state.servers[state.active_server_idx];
    srv.center_mode = CenterViewMode::DirectMessages;
    srv.active_call = None;
    srv.dm_conversations = vec![DmConversationItem {
        id: "uid-bob".to_owned(),
        peer_uid: "uid-bob".to_owned(),
        title: "Bob".to_owned(),
        ..Default::default()
    }];
    srv.active_dm_id = Some("uid-bob".to_owned());
    let text = "Bob added a new device. It receives your new messages. If you doubt it, ask them in another way.";
    for (uid, shown) in [("uid-eve", false), ("uid-bob", true)] {
        let srv = &mut state.servers[state.active_server_idx];
        srv.contact_new_devices.insert(uid.to_owned(), Vec::new());
        let input = raw_input_sized(1400.0, 900.0);
        let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
        assert_eq!(find_ak_node_rect(&out, text).is_some(), shown, "{uid}");
    }
    let actions = click_label(&ctx, &mut shell, &mut state, "Dismiss");
    assert!(actions.contains(&UiAction::DismissNewDevices("uid-bob".to_owned())));
}

#[test]
fn announcement_banner_shows_the_full_text_until_dismissed() {
    let text = format!("Maintenance {}", "tonight ".repeat(40).trim_end());
    for mode in [
        CenterViewMode::ChannelChat,
        CenterViewMode::DirectMessages,
        CenterViewMode::Stage,
    ] {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = NoxaUiShell::default();
        let mut state = sample_workspace_state(3);
        state.servers[state.active_server_idx].center_mode = mode;
        // The panel of a private call floats above the page.
        state.servers[state.active_server_idx].active_call = None;
        state.servers[state.active_server_idx].announcement = Some(text.clone());
        let input = raw_input_sized(1400.0, 900.0);
        let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
        assert!(find_ak_node_rect(&out, &format!("📢 {text}")).is_some());
        let actions = click_label(&ctx, &mut shell, &mut state, "Dismiss");
        assert!(
            actions.contains(&UiAction::DismissAnnouncement),
            "{mode:?}: {:?}",
            find_ak_node_rect(&out, "Dismiss")
        );
    }
}

#[test]
fn misc_fixes_clock_filter_sanitize_toast_cap_and_search_clear() {
    // 1. AnimationClock records exactly 30 paced ticks per second
    let mut clock = AnimationClock::new(false);
    assert!(clock.advance(1.0));
    assert_eq!(clock.paced_tick_count(), 30);

    // 2. css_filter_brightness_saturate preserves translucent colors at (1.0, 1.0)
    let translucent = Color32::from_rgba_unmultiplied(200, 100, 50, 128);
    assert_eq!(
        css_filter_brightness_saturate(translucent, 1.0, 1.0),
        translucent
    );

    // 3. sanitize_display_text strips C0, C1, and BiDi override characters
    assert_eq!(
        sanitize_display_text("safe\u{202E}txt.exe\x07\u{0085}"),
        "safetxt.exe"
    );

    // 4. Toast queue is bounded to MAX_TOASTS (8)
    let mut state = sample_workspace_state(1);
    for id in 2..=20 {
        state.push_toast(id, "T", "Body", ToastTone::Info);
    }
    assert_eq!(state.toasts.len(), MAX_TOASTS);

    // 5. Reduced motion still schedules toast expiration repaint
    let ctx = egui::Context::default();
    let mut shell = NoxaUiShell::default();
    state.settings_draft.settings.reduce_motion = true;
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    let repaint_after = out.viewport_output[&ViewportId::ROOT].repaint_delay;
    assert!(
        repaint_after.as_secs_f32() <= 5.0,
        "reduced motion must still schedule repaint for active toast expiration (got {repaint_after:?})"
    );

    // 6. search_input marks response changed when Clear icon is clicked
    let sctx = egui::Context::default();
    sctx.enable_accesskit();
    noxa_ui::install_fonts(&sctx);
    let theme = Theme::default();
    let mut query = "hello".to_owned();
    let mut out = sctx.run_ui(raw_input_sized(400.0, 100.0), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            search_input(ui, &theme, "s-test", &mut query, "Search", "Search");
        });
    });
    out.textures_delta.clear();
    let clear_rect = find_ak_node_rect(&out, "Clear search").expect("Clear search icon button");
    let mut down = raw_input_sized(400.0, 100.0);
    down.events.push(Event::PointerMoved(clear_rect.center()));
    down.events.push(Event::PointerButton {
        pos: clear_rect.center(),
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    let mut changed_on_clear = false;
    let _ = sctx.run_ui(down, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let r = search_input(ui, &theme, "s-test", &mut query, "Search", "Search");
            changed_on_clear |= r.changed();
        });
    });
    let mut up = raw_input_sized(400.0, 100.0);
    up.events.push(Event::PointerMoved(clear_rect.center()));
    up.events.push(Event::PointerButton {
        pos: clear_rect.center(),
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    let _ = sctx.run_ui(up, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let r = search_input(ui, &theme, "s-test", &mut query, "Search", "Search");
            changed_on_clear |= r.changed();
        });
    });
    assert!(query.is_empty());
    assert!(
        changed_on_clear,
        "clearing search_input must call mark_changed()"
    );
}

#[test]
fn variable_font_weights_and_aurora_login_screen_work() {
    // 1. Variable font definitions must explicitly pin wght coordinates so text
    // never renders at the hairline minimum axis (100).
    let defs = noxa_ui::build_font_definitions();
    let check_weight = |key: &str, expected: f32| {
        let data = defs
            .font_data
            .get(key)
            .unwrap_or_else(|| panic!("missing font_data entry {key}"));
        let coords = data.tweak.coords.as_ref();
        assert!(
            coords
                .iter()
                .any(|(tag, val)| tag.into_bytes() == *b"wght" && (*val - expected).abs() < 0.01),
            "font {key} must pin wght={expected}, got {coords:?}"
        );
    };
    check_weight("outfit-latin", 400.0);
    check_weight("outfit-latin-ext", 400.0);
    check_weight("jetbrains-mono", 400.0);
    check_weight("outfit-latin-500", 500.0);
    check_weight("outfit-latin-600", 600.0);
    check_weight("outfit-latin-700", 700.0);

    // 2. Aurora login screen renders Pause toggle, Optional details accordion,
    // unified Recent servers with Edit button, and triggers ConnectSubmit.
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = UiState {
        show_login: true,
        ..Default::default()
    };
    state.login.addr = "wowcraft.pw".to_owned();
    state.login.nickname = "Daniel".to_owned();
    state.login.identity_uid_short = "cm45L1ZaV2ZF...".to_owned();
    state.login.client_version = "0.7.52".to_owned();
    state.login.bookmarks.push(Bookmark {
        name: "Daniel @ wowcraft.pw".to_owned(),
        addr: "wowcraft.pw".to_owned(),
        nickname: "Daniel".to_owned(),
        ..Default::default()
    });
    state.login.recents.push(RecentServer {
        addr: "wowcraft.pw".to_owned(),
        nickname: "owner".to_owned(),
        ..Default::default()
    });

    assert!(
        state.has_active_animations(),
        "login aurora rain should request paced animations while unpaused"
    );

    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.033,
    );
    let pause_rect = find_ak_node_rect(&out, "Pause").expect("Pause motion toggle");
    click_at(
        &ctx,
        &mut shell,
        &mut state,
        pause_rect.center(),
        (1280.0, 960.0),
    );
    assert!(state.login.motion_paused);
    assert!(
        !state.has_active_animations(),
        "pausing aurora rain should stop background animation repaints"
    );

    // Click Connect before expanding Optional details so it sits comfortably inside viewport.
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.016,
    );
    let connect_rect = find_ak_node_rect(&out, "Connect").expect("Connect primary button");
    let (_, acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        connect_rect.center(),
        (1280.0, 960.0),
    );
    assert!(acts.iter().any(|a| matches!(
        a,
        UiAction::ConnectSubmit { addr, nickname, .. }
            if addr == "wowcraft.pw" && nickname == "Daniel"
    )));

    let opt_rect = find_ak_node_rect(&out, "Optional details").expect("Optional details accordion");
    click_at(
        &ctx,
        &mut shell,
        &mut state,
        opt_rect.center(),
        (1280.0, 960.0),
    );
    assert!(state.login.options_expanded);

    // 3. Switching accounts on the same server still zeroizes any typed password.
    state.login.options_expanded = false;
    state.login.password = "secret-for-daniel".to_owned();
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.016,
    );
    let owner_rect =
        find_ak_node_rect(&out, "owner @ wowcraft.pw").expect("same-server recent row");
    click_at(
        &ctx,
        &mut shell,
        &mut state,
        owner_rect.center(),
        (1280.0, 960.0),
    );
    assert_eq!(state.login.nickname, "owner");
    assert!(
        state.login.password.is_empty(),
        "switching accounts on the same server must clear password"
    );

    // 4. Light and HighContrast login screens must not request idle 30 FPS aurora repaints,
    // and custom accent_color must propagate to colors.login_accent.
    state.login.motion_paused = false;
    state.settings_draft.settings.theme = "light".to_owned();
    assert!(!state.has_active_animations());
    state.settings_draft.settings.theme = "hc".to_owned();
    assert!(!state.has_active_animations());
    let custom_settings = Settings {
        accent_color: "#ff5500".to_owned(),
        ..Default::default()
    };
    let custom_theme = Theme::from_settings(&custom_settings);
    assert_eq!(custom_theme.colors.login_accent, custom_theme.colors.accent);
}

#[test]
fn wave1_sora_font_scrollbars_login_parity_splash_intro_l04_updater_and_overlays() {
    use noxa_ui::{
        CallConnectionPhase, ConnectSplashState, ConnectionOverlayState, LoginErrorField,
        LogoChoreography, LogoPacketPart, UpdateIntroState, avatar_color_for_key,
        build_font_definitions, connect_quip, logo_geometry, place_logo_packet,
        shuffled_quip_indices, update_logo_packets, update_packet_state,
    };

    // 1. Sora Variable font is registered with display families & pinned weights.
    let defs = build_font_definitions();
    assert!(defs.font_data.contains_key("sora-latin"));
    assert!(defs.font_data.contains_key("sora-latin-600"));
    assert!(defs.font_data.contains_key("sora-latin-700"));
    assert!(
        defs.families
            .contains_key(&egui::FontFamily::Name(std::sync::Arc::from(
                "display-semibold"
            )))
    );
    assert!(
        defs.families
            .contains_key(&egui::FontFamily::Name(std::sync::Arc::from(
                "display-bold"
            )))
    );
    assert_eq!(avatar_color_for_key("alice"), avatar_color_for_key("alice"));

    // 2. ScrollStyle matches scrollbars.css (6px floating pill).
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = UiState {
        show_login: true,
        ..Default::default()
    };
    state.login.addr = "wowcraft.pw".to_owned();
    state.login.nickname = "Daniel".to_owned();
    state.login.bookmarks.push(Bookmark {
        name: "Daniel @ wowcraft.pw".to_owned(),
        addr: "wowcraft.pw".to_owned(),
        nickname: "Daniel".to_owned(),
        ..Default::default()
    });
    state.login.error = Some("Invalid server password".to_owned());
    state.login.error_category = Some("Authentication".to_owned());
    state.login.error_technical_details = Some("MSG_ERROR code=401".to_owned());

    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.016,
    );
    assert_eq!(ctx.global_style().spacing.scroll.bar_width, 6.0);
    assert!(ctx.global_style().spacing.scroll.floating);
    // Standalone login caption bar is minimal: no Settings/About buttons on login bar.
    assert!(
        find_ak_node_rect(&out, "Settings").is_none(),
        "standalone login caption bar must not show workspace Settings button"
    );
    assert!(
        find_ak_node_rect(&out, "About").is_none(),
        "standalone login caption bar must not show workspace About button"
    );
    // Clickable gold star emits ToggleBookmark.
    let star_rect = find_ak_node_rect(&out, "Remove bookmark").expect("gold star toggle");
    let (_, acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        star_rect.center(),
        (1280.0, 960.0),
    );
    assert!(acts.iter().any(|a| matches!(
        a,
        UiAction::ToggleBookmark { addr, nickname }
            if addr == "wowcraft.pw" && nickname == "Daniel"
    )));

    // Inline server password field error auto-expands Optional details.
    state.login.error_field = Some(LoginErrorField::ServerPassword);
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.016,
    );
    assert!(state.login.options_expanded);
    assert!(
        find_ak_node_rect(&out, "Server password").is_some(),
        "Server password (optional) input must render in Optional details"
    );

    // 3. C04 Connect Splash geometry, quips, settle, and fade-out.
    let geo = logo_geometry();
    assert!(
        geo.iter()
            .filter(|p| p.part == LogoPacketPart::Ring)
            .count()
            == 60
    );
    assert!(geo.iter().any(|p| p.part == LogoPacketPart::X));
    assert!(geo.iter().any(|p| p.part == LogoPacketPart::Bar));
    let settled_pl = place_logo_packet(&geo[0], LogoChoreography::Trace, 3.0);
    assert!((settled_pl.alpha - 1.0).abs() < 1e-5);
    let order = shuffled_quip_indices(7, Some(3));
    assert_eq!(order.len(), 56);
    assert_ne!(order[0], 3);
    assert!(connect_quip(0, false).ends_with('…'));
    assert!(connect_quip(0, true).ends_with('…'));

    state.connect_splash = Some(ConnectSplashState::start("wowcraft.pw", false, 42));
    assert!(state.has_active_animations());
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.1,
    );
    state.connect_splash.as_mut().unwrap().settle();
    assert!(!state.connect_splash.as_mut().unwrap().tick(0.2, true));
    state.connect_splash = None;

    // 4. C20 Post-Update Intro & Update Transition Blocker.
    state.update_intro = Some(UpdateIntroState::start());
    state.update_transition_blocking = true;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.2,
    );
    state.update_intro = None;
    state.update_transition_blocking = false;

    // 5. L04 Updater voice-first packet assembly + close-lock during Downloading.
    let upd_pkts = update_logo_packets();
    let max_bar_start = upd_pkts
        .iter()
        .filter(|p| p.part == LogoPacketPart::Bar)
        .map(|p| p.start)
        .fold(0.0_f32, f32::max);
    let min_body_start = upd_pkts
        .iter()
        .filter(|p| p.part != LogoPacketPart::Bar)
        .map(|p| p.start)
        .fold(1.0_f32, f32::min);
    assert!(
        max_bar_start < min_body_start,
        "L04 voice-first ordering must assemble bars before ring/X"
    );
    let full = update_packet_state(&upd_pkts[0], Some(1.0));
    assert!((full.alpha - 1.0).abs() < 1e-5);
    let ghost_only = update_packet_state(&upd_pkts[0], None);
    assert_eq!(ghost_only.alpha, 0.0);

    state.dialog = DialogState::Updater;
    state.updater.visible = true;
    state.updater.current_version = "0.7.51".to_owned();
    state.updater.target_version = "0.7.52".to_owned();
    state.updater.phase = UpdaterPhase::Downloading;
    state.updater.downloaded_bytes = 5 * 1024 * 1024;
    state.updater.total_bytes = 10 * 1024 * 1024;
    state.updater.speed_bps = 2 * 1024 * 1024;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.1,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.1,
    );
    assert!(
        find_ak_node_rect(&out, "Cancel download").is_some(),
        "L04 Downloading phase must expose Cancel download button"
    );
    // Escape must NOT close the L04 updater while downloading.
    let mut esc_input = raw_input_sized(1280.0, 960.0);
    esc_input.events.push(egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut state, esc_input, 0.016);
    assert_eq!(
        state.dialog,
        DialogState::Updater,
        "Escape must stay locked during active L04 download"
    );
    // ReadyToRestart unlocks Escape and shows Restart now.
    state.updater.phase = UpdaterPhase::ReadyToRestart;
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Restart now").is_some());
    state.dialog = DialogState::None;

    // 6. Workspace Connection-Lost Overlay & 3-Step Call Connection Status.
    let mut ws = sample_workspace_state(1);
    ws.servers[0].connection_overlay = Some(ConnectionOverlayState::Reconnecting {
        attempt: 2,
        next_retry_secs: Some(4.0),
    });
    if let Some(call) = ws.servers[0].active_call.as_mut() {
        call.connection_phase = CallConnectionPhase::Connecting;
    }
    ws.servers[0].members[0].key_pending = true;
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1280.0, 960.0),
        0.033,
    );
    assert!(find_ak_node_rect(&out, "Retry now").is_some());
    assert!(find_ak_node_rect(&out, "Stop retrying").is_some());
    assert!(find_ak_node_rect(&out, "Connection settings").is_some());
}

#[test]
fn wave2_five_ts3_menus_midnight_sidebar_voice_dock_room_hero_and_member_inspector() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    state.servers[0].details_open = true;
    state.servers[0]
        .active_call
        .as_mut()
        .unwrap()
        .incoming_ringing = true;

    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.033,
    );

    // 1. All 5 TS3 top-level menus + Search pill render in connected workspace.
    for menu_label in ["Connections", "Settings", "View", "Tools", "Help"] {
        assert!(
            find_ak_node_rect(&out, menu_label).is_some(),
            "top bar must render '{menu_label}' dropdown menu"
        );
    }
    assert!(find_ak_node_rect(&out, "Search or jump to").is_some());

    // 2. Sidebar collapsible filter tools, Messages row, incoming call banner, and crimson Leave voice bar.
    state.servers[0].tree_tools_open = true;
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Collapse all channels").is_some());
    assert!(find_ak_node_rect(&out, "Expand all channels").is_some());
    assert!(find_ak_node_rect(&out, "Messages").is_some());
    assert!(find_ak_node_rect(&out, "Accept").is_some());
    assert!(find_ak_node_rect(&out, "Decline").is_some());
    let leave_rect = find_ak_node_rect(&out, "Leave voice channel")
        .expect("Leave voice channel button must render in voice dock");
    assert!(
        leave_rect.bottom() <= 900.0,
        "Leave voice bar must stay inside viewport even with incoming call banner, got bottom={}",
        leave_rect.bottom()
    );

    // 3. Room Overview mode shows the 3 live room action buttons and clickable member rows
    //    ("Channel access & roles" stays hidden until `feat/client-channel-access` lands).
    assert!(find_ak_node_rect(&out, "Open channel chat").is_some());
    assert!(find_ak_node_rect(&out, "Open channel files").is_some());
    assert!(find_ak_node_rect(&out, "Show pinned messages").is_some());
    assert!(find_ak_node_rect(&out, "Channel access & roles").is_none());

    // 4. Clicking a member switches Right Details into Member Inspector mode with Back button.
    let inspect_rect =
        find_ak_node_rect(&out, "Inspect member Alice").expect("Alice member row in room overview");
    let (_, acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        inspect_rect.center(),
        (1400.0, 900.0),
    );
    assert!(
        acts.iter()
            .any(|a| matches!(a, UiAction::SelectMember(Some(u)) if u == "u-alice"))
    );
    assert_eq!(
        state.servers[0].selected_member_uid.as_deref(),
        Some("u-alice")
    );

    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Back to room overview").is_some());
    assert!(find_ak_node_rect(&out, "Copy User ID").is_some());

    // 5. Compact mode hides top bar and shows Exit compact mode pill.
    state.compact_mode = true;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Connections").is_none());
    let exit_rect = find_ak_node_rect(&out, "Exit compact mode")
        .expect("Exit compact mode pill must render when compact_mode is active");
    if let Some(close_details_rect) = find_ak_node_rect(&out, "Close room details") {
        assert!(
            !exit_rect.intersects(close_details_rect),
            "Exit compact mode bar must not overlap Close room details button"
        );
    }
    // Suppresses compact exit bar while a modal dialog is open
    state.dialog = DialogState::About;
    let (modal_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&modal_out, "Exit compact mode").is_none());
    state.dialog = DialogState::None;
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let exit_rect = find_ak_node_rect(&out, "Exit compact mode")
        .expect("Exit compact mode pill must return after modal closes");
    let (_, acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        exit_rect.center(),
        (1400.0, 900.0),
    );
    assert!(
        acts.iter()
            .any(|a| matches!(a, UiAction::ToggleCompactMode))
    );
    assert!(!state.compact_mode);
}

#[test]
fn wave3_arctic_dm_5col_files_thread_drawer_split_stage_theater_and_floating_call() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(4);
    state.servers[0].messages[0].text =
        "Check `cargo test` with @alice\n```rust\nfn ok() {}\n```".to_owned();
    state.servers[0].messages[0]
        .attachments
        .push(AttachmentItem {
            id: "vn-1".to_owned(),
            file_name: "note.ogg".to_owned(),
            size_bytes: 24_000,
            mime_type: "audio/ogg".to_owned(),
            encrypted: true,
            upload_progress: None,
            download_progress: None,
            is_voice_note: true,
            duration_secs: Some(12.0),
            ..Default::default()
        });
    state.servers[0].active_thread_msg_id = Some(state.servers[0].messages[0].id);

    // 1. Channel chat: markdown code block, voice note player, thread drawer, floating private call
    state.servers[0].active_call = Some(ActiveCallState {
        call_id: "priv-call-1".to_owned(),
        label: "Bob".to_owned(),
        is_private_call: true,
        incoming_ringing: false,
        ..Default::default()
    });
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Copy code block").is_some());
    assert!(find_ak_node_rect(&out, "Close thread drawer").is_some());
    assert!(find_ak_node_rect(&out, "Open Stage").is_some());

    // 2. 5-Column File Browser with sortable headers and Upload File
    state.servers[0].center_mode = CenterViewMode::ChannelFiles;
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Upload File").is_some());
    assert!(find_ak_node_rect(&out, "Sort by Name").is_some());
    assert!(find_ak_node_rect(&out, "Sort by Size").is_some());

    // 3. 2-Column Arctic DM View with search + Voice/Video call buttons
    state.servers[0].center_mode = CenterViewMode::DirectMessages;
    state.servers[0].active_dm_id = state.servers[0]
        .dm_conversations
        .first()
        .map(|d| d.id.clone());
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Start new direct message").is_some());
    let call_rect = find_ak_node_rect(&out, "Start voice call").expect("DM voice call button");
    let (_, acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        call_rect.center(),
        (1400.0, 900.0),
    );
    assert!(
        acts.iter()
            .any(|a| matches!(a, UiAction::StartPrivateCall { video: false, .. }))
    );

    // 4. Split Stage with draggable splitter, Theater collapsible panel, and Fullscreen HUD
    state.servers[0].center_mode = CenterViewMode::Stage;
    state.servers[0].stage_layout = StageLayout::Grid;
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Resize stage and chat split").is_some());

    state.servers[0].stage_layout = StageLayout::Theater;
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Collapse theater side panel").is_some());

    state.servers[0].stage_fullscreen = true;
    if let Some(call) = state.servers[0].active_call.as_mut() {
        call.recording_active = true;
    }
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Exit Fullscreen").is_some());
    assert!(find_ak_node_rect(&out, "RECORDING ACTIVE").is_some());

    // Pressing Escape exits Stage fullscreen when no modal is open
    let mut esc_in = raw_input_sized(1400.0, 900.0);
    esc_in.events.push(Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    let (_, esc_acts) = run_shell_frame(&ctx, &mut shell, &mut state, esc_in, 0.016);
    assert!(!state.servers[0].stage_fullscreen);
    assert!(
        esc_acts
            .iter()
            .any(|a| matches!(a, UiAction::ToggleStageFullscreen))
    );
}

#[test]
fn wave4_arctic_settings_overlay_grid_spotlight_search_2col_admin_notifications_and_qr() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(3);
    state.notifications.push(noxa_ui::NotificationEntry {
        id: 1,
        title: "Mentioned by Alice".to_owned(),
        body: "Please check #lobby".to_owned(),
        timestamp: "12:05".to_owned(),
        unread: true,
        ..Default::default()
    });

    // 1. Arctic Settings: Gaming Overlay 16:9 preview + clickable 3x3 anchor grid
    state.dialog = DialogState::Settings;
    state.settings_draft.active_tab = SettingsTab::GamingOverlay;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let anchor_rect = find_ak_node_rect(&out, "Anchor overlay bottom right")
        .expect("3x3 gaming overlay anchor button");
    let _ = click_at(
        &ctx,
        &mut shell,
        &mut state,
        anchor_rect.center(),
        (1400.0, 900.0),
    );
    assert_eq!(
        state.settings_draft.settings.gaming_overlay_position,
        "bottom-right"
    );

    // 2. Spotlight Quick Switcher keyboard ArrowDown + Enter navigation
    state.dialog = DialogState::QuickSwitcher {
        query: String::new(),
    };
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let mut nav_in = raw_input_sized(1400.0, 900.0);
    nav_in.events.push(Event::Key {
        key: Key::ArrowDown,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    nav_in.events.push(Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    let (_, nav_acts) = run_shell_frame(&ctx, &mut shell, &mut state, nav_in, 0.016);
    assert_eq!(state.dialog, DialogState::None);
    assert!(!nav_acts.is_empty());

    // 3. 2-Column Unified Search with 5 scope tabs + right Context Preview Pane
    state.unified_search.hits.push(SearchHit {
        channel_name: "lobby".to_owned(),
        author_name: "Alice".to_owned(),
        timestamp: "14:22".to_owned(),
        snippet: "Release checklist ready".to_owned(),
        has_attachment: true,
        ..Default::default()
    });
    state.dialog = DialogState::UnifiedSearch;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Messages").is_some());
    assert!(find_ak_node_rect(&out, "Jump to message").is_some());

    // 4. 2-Column Admin Panel: Roles & Channel Invites summary + Copy Link
    state.admin_panel.active_tab = AdminTab::ChannelInvites;
    state.admin_panel.invite_url = "https://noxa.example/invite/abc".to_owned();
    state.dialog = DialogState::Admin;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Copy Link").is_some());

    // 5. Notifications Center & E2EE Safety Number QR modal
    state.dialog = DialogState::Notifications;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Clear All").is_some());

    state.dialog = DialogState::SafetyNumber {
        peer_name: "Alice".to_owned(),
        fingerprint: "12345 67890 11223 44556".to_owned(),
        verification: noxa_client::app::ContactVerification::Changed,
        target: noxa_ui::SafetyNumberTarget::Call,
    };
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Copy Fingerprint").is_some());
    assert!(find_ak_node_rect(&out, "Mark Verified").is_some());
    // The same warning as in the encryption dialog.
    assert!(find_ak_node_rect(&out, "Safety number changed").is_some());
    let warning = "This is not the number you compared before. Alice may have a new device or account key, or somebody is in between. Compare it again before you trust it. You both need the newest version of noXa: older ones show another number.";
    assert!(find_ak_node_rect(&out, warning).is_some());
}

#[test]
fn wave4_review_regressions_device_safety_search_jump_admin_invites_dnd_and_small_viewport() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(3);
    state.servers[0].active_channel_id = 1;
    state.settings_draft.linked_devices.push(LinkedDeviceEntry {
        device_id: "dev-laptop".to_owned(),
        label: "Work Laptop".to_owned(),
        fingerprint: "ABCD-1234-EF56".to_owned(),
        last_seen: "just now".to_owned(),
        is_current: false,
        verified: false,
        warning: None,
    });
    state.settings_draft.linked_devices.push(LinkedDeviceEntry {
        device_id: "this-device".to_owned(),
        is_current: true,
        verified: true,
        ..Default::default()
    });

    // 1. All 8 Gaming Overlay anchor slots produce valid settings
    state.dialog = DialogState::Settings;
    state.settings_draft.active_tab = SettingsTab::GamingOverlay;
    for (tip, expected_pos) in [
        ("Anchor overlay top left", "top-left"),
        ("Anchor overlay top center", "custom"),
        ("Anchor overlay top right", "top-right"),
        ("Anchor overlay center left", "center-left"),
        ("Anchor overlay center right", "custom"),
        ("Anchor overlay bottom left", "bottom-left"),
        ("Anchor overlay bottom center", "custom"),
        ("Anchor overlay bottom right", "bottom-right"),
    ] {
        let _ = run_shell_frame(
            &ctx,
            &mut shell,
            &mut state,
            raw_input_sized(1400.0, 900.0),
            0.016,
        );
        let (out, _) = run_shell_frame(
            &ctx,
            &mut shell,
            &mut state,
            raw_input_sized(1400.0, 900.0),
            0.016,
        );
        let r = find_ak_node_rect(&out, tip).unwrap_or_else(|| panic!("missing anchor {tip}"));
        let _ = click_at(&ctx, &mut shell, &mut state, r.center(), (1400.0, 900.0));
        assert_eq!(
            state.settings_draft.settings.gaming_overlay_position,
            expected_pos
        );
        assert!(validate_settings(&state.settings_draft.settings).is_ok());
    }

    // 2. DND quiet hours validation and overnight wraparound
    assert!(noxa_client::is_in_dnd_quiet_hours(
        "22:00",
        "08:00",
        23 * 60 + 30
    ));
    assert!(noxa_client::is_in_dnd_quiet_hours("22:00", "08:00", 2 * 60));
    assert!(!noxa_client::is_in_dnd_quiet_hours(
        "22:00",
        "08:00",
        12 * 60
    ));
    let bad_dnd = Settings {
        dnd_from: "99:99".to_owned(),
        dnd_to: "08:00".to_owned(),
        ..Settings::default()
    };
    assert!(validate_settings(&bad_dnd).is_err());

    // 3. Devices & E2EE Trust "Compare number" -> "Mark Verified" verifies device, NOT active call, and returns to Settings
    state.settings_draft.active_tab = SettingsTab::DevicesE2eeTrust;
    state.dialog = DialogState::Settings;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let sn_btn = find_ak_node_rect(&out, "Compare number").expect("Device Safety # button");
    let _ = click_at(
        &ctx,
        &mut shell,
        &mut state,
        sn_btn.center(),
        (1400.0, 900.0),
    );
    assert!(matches!(state.dialog, DialogState::SafetyNumber { .. }));
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let verify_btn = find_ak_node_rect(&out, "Mark Verified").expect("Mark Verified button");
    let (_, verify_acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        verify_btn.center(),
        (1400.0, 900.0),
    );
    assert!(
        !verify_acts
            .iter()
            .any(|a| matches!(a, UiAction::VerifyCallSafetyNumber)),
        "device verification must never verify an active call"
    );
    assert!(verify_acts.iter().any(|a| matches!(
        a,
        UiAction::VerifyDeviceSafetyNumber { device_id, .. } if device_id == "dev-laptop"
    )));
    assert_eq!(state.dialog, DialogState::Settings);
    // Only a checked signature makes it verified, never the button.
    assert!(!state.settings_draft.linked_devices[0].verified);

    // 4. Unified Search: per-row "Jump" works + scope tabs (Files / Members / Channels) render distinct views
    state.unified_search.hits = vec![SearchHit {
        target: SavedMessageReference {
            kind: "channel".to_owned(),
            channel_id: 1,
            message_id: 42,
            ..Default::default()
        },
        channel_name: "lobby".to_owned(),
        author_name: "Alice".to_owned(),
        timestamp: "14:22".to_owned(),
        snippet: "Ship Wave 4".to_owned(),
        ..Default::default()
    }];
    state.unified_search.scope_tab = noxa_ui::SearchScopeTab::All;
    state.dialog = DialogState::UnifiedSearch;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let jump_btn = find_ak_node_rect(&out, "Jump").expect("per-row Jump button");
    let (_, jump_acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        jump_btn.center(),
        (1400.0, 900.0),
    );
    assert!(jump_acts.iter().any(|a| matches!(
        a,
        UiAction::OpenSavedMessage(to) if (to.channel_id, to.message_id) == (1, 42)
    )));

    // Scope tabs: Members & Channels produce their own distinct preview actions
    state.dialog = DialogState::UnifiedSearch;
    state.unified_search.scope_tab = noxa_ui::SearchScopeTab::Members;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Open Direct Message").is_some());

    state.unified_search.scope_tab = noxa_ui::SearchScopeTab::Channels;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(find_ak_node_rect(&out, "Switch to channel").is_some());

    // 5. Admin: stale selected_role_id recovers + switching to Channel Invites resolves non-zero channel_id & non-empty access_kind
    state.admin_panel.selected_role_id = Some("deleted-role".to_owned());
    state.admin_panel.roles = vec![AdminRoleEntry {
        id: "r-mod".to_owned(),
        name: "Moderator".to_owned(),
        color_hex: "#34d9ef".to_owned(),
        member_count: 2,
        capabilities: vec![("kick".to_owned(), true)],
        ..Default::default()
    }];
    state.admin_panel.invite_channel_id = 0;
    state.admin_panel.invite_access_kind.clear();
    state.admin_panel.active_tab = AdminTab::Roles;
    state.dialog = DialogState::Admin;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert_eq!(state.admin_panel.selected_role_id.as_deref(), Some("r-mod"));
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let inv_tab = find_ak_node_rect(&out, "Channel Invites").expect("Channel Invites tab");
    let _ = click_at(
        &ctx,
        &mut shell,
        &mut state,
        inv_tab.center(),
        (1400.0, 900.0),
    );
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let regen_btn = find_ak_node_rect(&out, "Regenerate Invite").expect("Regenerate Invite btn");
    let (_, regen_acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        regen_btn.center(),
        (1400.0, 900.0),
    );
    assert!(regen_acts.iter().any(|a| matches!(
        a,
        UiAction::RegenerateChannelInvite {
            channel_id: 1,
            access_kind
        } if access_kind == "member"
    )));

    // The server knows only member and guest invites; the card shows the live link,
    // not what is picked for the next one.
    let combo = find_ak_node_rect(&out, "Registered members").expect("invite access drop-down");
    let _ = click_at(
        &ctx,
        &mut shell,
        &mut state,
        combo.center(),
        (1400.0, 900.0),
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let guests = find_ak_node_rect(&out, "Members and guests").expect("guest option");
    for wrong in ["open", "invite-only", "password"] {
        assert!(find_ak_node_rect(&out, wrong).is_none(), "{wrong} offered");
    }
    let _ = click_at(
        &ctx,
        &mut shell,
        &mut state,
        guests.center(),
        (1400.0, 900.0),
    );
    assert_eq!(state.admin_panel.invite_access_kind, "guest");
    assert!(state.admin_panel.invite_link_access.is_empty());

    // 6. Small viewport (800x480) + max font size (20px): Settings Cancel stays visible & clickable
    state.settings_draft.settings.ui_font_size = 20;
    state.settings_draft.active_tab = SettingsTab::AccountIdentity;
    state.dialog = DialogState::Settings;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(800.0, 480.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(800.0, 480.0),
        0.016,
    );
    let cancel_rect = find_ak_node_rect(&out, "Cancel").expect("Settings Cancel at 800x480");
    assert!(
        cancel_rect.max.y <= 480.0,
        "Cancel button clipped below 480px viewport: {cancel_rect:?}"
    );
}

#[test]
fn wave2_compact_dropdowns_leaf_chevrons_latency_pill_and_original_logo() {
    // 1. Original embedded `icon-192.png` brand logo decodes cleanly.
    let (w, h, rgba) =
        noxa_client::embedded_brand_logo_rgba().expect("embedded icon-192.png must decode");
    assert_eq!((*w, *h), (192, 192));
    assert_eq!(rgba.len(), 192 * 192 * 4);

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);

    // 2. Connected server with latency_ms == None still renders `#voice-latency` as "— ms".
    state.servers[0].connected = true;
    state.servers[0].latency_ms = None;
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(
        find_ak_node_rect(&out, "Latency — ms (unknown)").is_some(),
        "latency pill must show '— ms' while awaiting first pong"
    );

    // Updating latency_ms displays numeric RTT in the top bar.
    state.servers[0].latency_ms = Some(24);
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(
        find_ak_node_rect(&out, "Latency 24 ms (good)").is_some(),
        "latency pill must show numeric RTT once measured"
    );

    // 3. Opening the View dropdown menu stays compact (~210px, never ~600px).
    let view_btn = find_ak_node_rect(&out, "View").expect("View menu button");
    let (_, _) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        view_btn.center(),
        (1400.0, 900.0),
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let compact_row =
        find_ak_node_rect(&out, "Compact mode").expect("Compact mode menu item in View dropdown");
    assert!(
        compact_row.width() < 260.0,
        "View dropdown row must stay compact (~210px), got width={}",
        compact_row.width()
    );

    // 4. Leaf voice channel with no members and no children has NO expand/collapse chevron.
    state.servers[0].channels = vec![
        ChannelTreeItem {
            id: 1,
            parent_id: 0,
            name: "Parent".to_owned(),
            kind: ChannelKind::Voice,
            depth: 0,
            ..Default::default()
        },
        ChannelTreeItem {
            id: 2,
            parent_id: 1,
            name: "EmptyLeaf".to_owned(),
            kind: ChannelKind::Voice,
            depth: 1,
            ..Default::default()
        },
    ];
    state.servers[0].members.clear();
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let collapse_buttons = out
        .platform_output
        .accesskit_update
        .as_ref()
        .map(|u| {
            u.nodes
                .iter()
                .filter(|(_, n)| matches!(n.label(), Some("Collapse channel" | "Expand channel")))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(
        collapse_buttons, 1,
        "only parent channel should render a chevron; leaf channel must hide it"
    );
}

#[test]
fn wave2_privacy_direct_recipient_reset_defaults_and_fallback_fonts() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);

    // 1. Privacy guard: channel view with ComposerScope::Direct and no active DM
    // must NOT silently emit SendMessage, and must display a visible recipient prompt.
    state.servers[0].center_mode = CenterViewMode::ChannelChat;
    state.servers[0].composer_scope = ComposerScope::Direct;
    state.servers[0].active_dm_id = None;
    state.servers[0].composer_text = "private secret".to_owned();
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let send_rect = find_ak_node_rect(&out, "Send").expect("Send button");
    let (_, acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        send_rect.center(),
        (1400.0, 900.0),
    );
    assert!(
        !acts
            .iter()
            .any(|a| matches!(a, UiAction::SendMessage { .. })),
        "must not send Direct message without a visible explicit recipient: {acts:?}"
    );

    // 2. Data-loss guard: Reset Defaults on AudioVoice resets only AudioVoice fields
    // and preserves muted_users, user_volumes, hotkey_profiles, whisper_clients, and other tabs.
    state.dialog = DialogState::Settings;
    state.settings_draft.active_tab = SettingsTab::AudioVoice;
    state.settings_draft.settings.volume = 175;
    state.settings_draft.settings.display_name = "KeepMyDisplayName".to_owned();
    state.settings_draft.settings.muted_users = vec!["u-troll".to_owned()];
    state
        .settings_draft
        .settings
        .user_volumes
        .insert("u-bob".to_owned(), 140);
    state
        .settings_draft
        .settings
        .hotkey_profiles
        .insert("gaming".to_owned(), Default::default());
    state.settings_draft.settings.whisper_clients = vec!["u-lead".to_owned()];
    // Run 2 frames so egui::Modal completes its initial centering sizing pass.
    run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let reset_rect = find_ak_node_rect(&out, "Reset Defaults").expect("Reset Defaults button");
    let (_, _) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        reset_rect.center(),
        (1400.0, 900.0),
    );
    assert_eq!(
        state.settings_draft.settings.volume,
        noxa_client::Settings::default().volume,
        "AudioVoice volume must reset to default"
    );
    assert_eq!(
        state.settings_draft.settings.display_name, "KeepMyDisplayName",
        "AccountIdentity display_name must be preserved when resetting AudioVoice"
    );
    assert_eq!(
        state.settings_draft.settings.muted_users,
        vec!["u-troll".to_owned()],
        "muted_users must never be wiped by Reset Defaults"
    );
    assert_eq!(
        state.settings_draft.settings.user_volumes.get("u-bob"),
        Some(&140),
        "user_volumes must never be wiped by Reset Defaults"
    );
    assert!(
        state
            .settings_draft
            .settings
            .hotkey_profiles
            .contains_key("gaming"),
        "hotkey_profiles must never be wiped by Reset Defaults"
    );
    assert_eq!(
        state.settings_draft.settings.whisper_clients,
        vec!["u-lead".to_owned()],
        "whisper_clients must never be wiped by Reset Defaults"
    );

    // 3. Fallback fonts: build_font_definitions keeps egui's built-in Unicode/Emoji
    // fallbacks in every family and install_fonts wires the lazy OS fallback provider.
    let defs = noxa_ui::build_font_definitions();
    for fam in defs.families.values() {
        assert!(
            fam.len() > 3,
            "font family should include built-in fallback fonts beyond primary Latin set: {fam:?}"
        );
    }
    noxa_ui::install_fonts(&ctx);
    let sample =
        "v0.7.57 → v0.7.58 | Привет | Ελληνικά | مرحبا | 中文 | 日本語 | 한국어 | สวัสดี | 𠮷 | 😀👍";
    let mut font_out = ctx.run_ui(raw_input_sized(800.0, 200.0), |ui| {
        for fam in [
            egui::FontFamily::Proportional,
            egui::FontFamily::Name(std::sync::Arc::from("bold")),
            egui::FontFamily::Name(std::sync::Arc::from("semibold")),
            egui::FontFamily::Monospace,
        ] {
            let galley = ui.painter().layout_no_wrap(
                sample.to_owned(),
                egui::FontId::new(14.0, fam),
                egui::Color32::WHITE,
            );
            assert!(galley.size().x > 100.0);
        }
    });
    font_out.textures_delta.clear();

    // 4. Channel Invites tab switch must sync invite_channel_id to the active channel
    // and clear any stale invite_url / invite_active from a previously viewed channel.
    state.dialog = DialogState::Admin;
    state.admin_panel.active_tab = AdminTab::Roles;
    state.admin_panel.invite_channel_id = 1;
    state.admin_panel.invite_url = "noxa://voice.example/invite/1#secret-channel-a".to_owned();
    state.admin_panel.invite_active = true;
    state.servers[0].channels.push(ChannelTreeItem {
        id: 20,
        parent_id: 0,
        name: "ChannelB".to_owned(),
        kind: ChannelKind::Voice,
        ..Default::default()
    });
    state.servers[0].active_channel_id = 20;
    run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (invite_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let invite_tab_rect = find_ak_node_rect(&invite_out, "Channel Invites")
        .expect("Channel Invites tab button should be rendered");
    let (_, tab_actions) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        invite_tab_rect.center(),
        (1400.0, 900.0),
    );
    assert_eq!(
        state.admin_panel.invite_channel_id, 20,
        "switching to Channel Invites must target the active channel (20), not stale channel 1"
    );
    assert!(
        state.admin_panel.invite_url.is_empty(),
        "switching invite channels must clear the previous channel's invite_url"
    );
    assert!(
        !state.admin_panel.invite_active,
        "switching invite channels must reset invite_active until loaded"
    );
    assert!(
        tab_actions
            .iter()
            .any(|a| matches!(a, UiAction::LoadAdminTab(AdminTab::ChannelInvites))),
        "clicking Channel Invites must dispatch LoadAdminTab(ChannelInvites)"
    );
}

#[test]
fn p20_p15_reduced_motion_focus_stale_latency_login_errors_and_remember_guard() {
    use noxa_ui::views::login::classify_login_error;
    use noxa_ui::{ConnectionOverlayState, LoginErrorField};

    // 1. Login error classifier (1:1 with `login-errors.js`) + full secret redaction.
    let min_ver = classify_login_error(
        "client version rejected: installed 0.7.50; required >=0.7.60; update noXa to connect",
    );
    assert_eq!(min_ver.category, "Version");
    assert!(min_ver.offer_update);
    assert!(
        min_ver.summary.contains("0.7.50") && min_ver.summary.contains("0.7.60"),
        "minimumVersion summary must include installed and required versions: {}",
        min_ver.summary
    );
    assert!(min_ver.technical_details.is_some());

    // Must NOT misclassify policy-unavailable as minimumVersion or TLS wrapper as certificate.
    let policy_unavail =
        classify_login_error("client version policy unavailable; contact the server administrator");
    assert_eq!(policy_unavail.category, "");
    assert!(!policy_unavail.offer_update);

    let tls_refused =
        classify_login_error("TLS connection failed: dial tcp 1.2.3.4:443: connection refused");
    assert_eq!(tls_refused.category, "Network");
    assert_eq!(tls_refused.field, Some(LoginErrorField::Addr));

    let tls_timeout = classify_login_error("TLS handshake timed out");
    assert_eq!(tls_timeout.category, "Network");

    let cert_err = classify_login_error("x509: certificate has expired or is not yet valid");
    assert_eq!(cert_err.category, "Secure connection / certificate");

    let banned_reason = classify_login_error("banned: Spamming in Lobby");
    assert_eq!(banned_reason.category, "Authentication");
    assert!(
        banned_reason.summary.contains("Spamming in Lobby"),
        "ban reason must remain visible in original case: {}",
        banned_reason.summary
    );

    let restarting = classify_login_error("server is restarting; try again in 42 seconds");
    assert_eq!(restarting.category, "Network");
    assert!(restarting.summary.contains("42"));

    assert_eq!(
        classify_login_error("server is busy, try again in a moment").category,
        "Network"
    );
    assert_eq!(
        classify_login_error("permission denied").category,
        "Authorization"
    );
    assert_eq!(
        classify_login_error("guests are not allowed").category,
        "Authorization"
    );
    assert_eq!(
        classify_login_error("server address is required").field,
        Some(LoginErrorField::Addr)
    );
    assert_eq!(
        classify_login_error("nickname is required").field,
        Some(LoginErrorField::Nickname)
    );
    assert_eq!(
        classify_login_error("display name must be between 1 and 64 characters").field,
        Some(LoginErrorField::Nickname)
    );
    assert_eq!(
        classify_login_error("saved password is no longer available; enter it again").field,
        Some(LoginErrorField::Password)
    );

    let srv_pwd = classify_login_error("invalid server password");
    assert_eq!(srv_pwd.category, "Authentication");
    assert_eq!(srv_pwd.field, Some(LoginErrorField::ServerPassword));

    let dns_err = classify_login_error("failed to lookup address information: no such host");
    assert_eq!(dns_err.category, "Name resolution");
    assert_eq!(dns_err.field, Some(LoginErrorField::Addr));

    // Secret redaction must scrub all common inline credential forms (including unknown errors).
    let secret_blob = concat!(
        "err password: p1 password= p2 \"password\":\"p3\" ",
        "wss://alice:p4@voice.example/ws noxa://voice.example/invite#p5 ",
        "Authorization: Basic p6 token=p7&token=p8 ",
        "Bearer p9 Bearer p10 api_key=p11 passwd=p12"
    );
    let redacted = classify_login_error(secret_blob);
    for leaked in [
        "p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p10", "p11", "p12",
    ] {
        assert!(
            !redacted.summary.contains(leaked),
            "secret `{leaked}` leaked in redacted summary: {:?}",
            redacted.summary
        );
    }
    assert!(
        redacted
            .summary
            .contains("wss://alice:[redacted]@voice.example/ws")
            && redacted
                .summary
                .contains("noxa://voice.example/invite#[redacted]")
            && redacted.summary.contains("Authorization: [redacted]"),
        "expected redacted placeholders in summary: {:?}",
        redacted.summary
    );

    // 2. Login UI: backend `"auth_error"` category classifies, AND a second failed login
    //    (with stale `error_category` + `error_field` still set) re-classifies & redacts cleanly.
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = UiState {
        show_login: true,
        ..Default::default()
    };
    state.login.addr = "voice.example".to_owned();
    state.login.nickname = "Daniel".to_owned();
    state.login.remember_password = true;
    state.login.error_category = Some("auth_error".to_owned());
    state.login.error = Some("invalid credentials".to_owned());

    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    assert_eq!(
        state.login.error_category.as_deref(),
        Some("Authentication")
    );
    assert_eq!(state.login.error_field, Some(LoginErrorField::Password));

    // Second failure without clearing stale `error_category` / `error_field`:
    // must re-classify to Version, clear stale Password field error, and show Update now CTA.
    state.login.options_expanded = false;
    state.login.error = Some(
        "client version rejected: installed 0.7.50; required >=0.7.60; update noXa to connect"
            .to_owned(),
    );
    // Settle measured card height after collapsing Optional details before clicking Update now.
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.016,
    );
    let (out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.016,
    );
    assert_eq!(state.login.error_category.as_deref(), Some("Version"));
    assert_eq!(state.login.error_field, None);
    assert!(state.login.error_technical_details.is_some());
    let update_rect = find_ak_node_rect(&out, "Update now")
        .expect("minimum-version login error must render an Update now CTA button");
    let (_, update_acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        update_rect.center(),
        (1280.0, 960.0),
    );
    assert!(
        update_acts
            .iter()
            .any(|a| matches!(a, UiAction::OpenUpdaterModal))
            && update_acts
                .iter()
                .any(|a| matches!(a, UiAction::CheckForUpdates)),
        "Update now button must open updater modal and trigger update check: {update_acts:?}"
    );

    // Third failure: unknown error with secret must redact secret and drop stale Update now CTA.
    state.dialog = DialogState::None;
    state.login.error = Some("unexpected failure: password=hunter2".to_owned());
    let (out_next, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 800.0),
        0.016,
    );
    assert_eq!(state.login.error_category, None);
    assert!(
        state
            .login
            .error
            .as_deref()
            .is_some_and(|e| e.contains("password=[redacted]") && !e.contains("hunter2")),
        "second unknown failure must still redact secrets: {:?}",
        state.login.error
    );
    assert!(
        find_ak_node_rect(&out_next, "Update now").is_none(),
        "stale Update now CTA must not linger on unrelated errors"
    );

    // 2b. Unchecking "Remember passwords" on Server A must NOT overwrite Server B's saved
    //     preference, and checking it on Server B must NOT enable it for Server C.
    state.dialog = DialogState::None;
    state.login.error = None;
    state.login.options_expanded = true;
    state.login.remember_password = true;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.016,
    );
    let (rem_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.016,
    );
    let rem_rect = find_ak_node_rect(&rem_out, "Remember passwords for this connection")
        .expect("Remember passwords checkbox must be rendered when optional details are expanded");
    let _ = click_at(
        &ctx,
        &mut shell,
        &mut state,
        rem_rect.center(),
        (1280.0, 960.0),
    );
    assert!(
        !state.login.remember_password,
        "clicking Remember passwords checkbox must toggle it off for Server A"
    );
    // Simulate switching to Bookmark B whose bridge lookup set remember_password = true:
    state.login.addr = "server-b.example".to_owned();
    state.login.nickname = "Bob".to_owned();
    state.login.remember_password = true;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.016,
    );
    assert!(
        state.login.remember_password,
        "Server A's remember_password=false override must not overwrite Server B"
    );
    // Submitting Server B must send remember_password: true (never deleting B's saved creds).
    let (b_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1280.0, 960.0),
        0.016,
    );
    let connect_rect =
        find_ak_node_rect(&b_out, "Connect").expect("Connect button must be rendered");
    let (_, sub_acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        connect_rect.center(),
        (1280.0, 960.0),
    );
    assert!(
        sub_acts.iter().any(|a| matches!(
            a,
            UiAction::ConnectSubmit { addr, remember_password: true, .. }
                if addr == "server-b.example"
        )),
        "Connect on Server B must preserve remember_password=true: {sub_acts:?}"
    );

    // 3. Stale latency after 15 s real elapsed time, hidden when disconnected, and fresh on reconnect.
    let mut ws = sample_workspace_state(2);
    ws.dialog = DialogState::None;
    ws.servers[0].connected = true;
    ws.servers[0].reconnecting = false;
    ws.servers[0].latency_ms = Some(24);
    ws.servers[0].unread_count = 3;
    ws.servers[0].has_mention = true;
    ws.unread_notifications = 2;

    let mut fresh_in = raw_input_sized(1400.0, 900.0);
    fresh_in.time = Some(100.0);
    let (ws_out_fresh, _) = run_shell_frame(&ctx, &mut shell, &mut ws, fresh_in, 0.016);
    assert!(
        find_ak_node_rect(&ws_out_fresh, "Latency 24 ms (good)").is_some(),
        "fresh 24 ms reading must report good quality"
    );

    // Advance real input clock past LATENCY_STALE_SECS (15s) even on a single idle frame.
    let mut stale_in = raw_input_sized(1400.0, 900.0);
    stale_in.time = Some(116.0);
    let (ws_out_stale, _) = run_shell_frame(&ctx, &mut shell, &mut ws, stale_in, 0.1);
    assert!(
        find_ak_node_rect(&ws_out_stale, "Latency 24 ms (stale)").is_some(),
        "latency unchanged for >15s real elapsed time must transition to stale state"
    );

    // Disconnecting must hide the stale latency pill and clear its timestamp so reconnecting
    // later with the same RTT starts fresh instead of immediately showing stale.
    // Also verify connection-lost overlay preserves raw kick reason verbatim (`connection-overlay.js:60`).
    ws.servers[0].connected = false;
    ws.servers[0].connection_overlay = Some(ConnectionOverlayState::Disconnected {
        reason: Some("Kicked by Alex: spamming".to_owned()),
    });
    let mut disc_in = raw_input_sized(1400.0, 900.0);
    disc_in.time = Some(117.0);
    let (ws_out_disc, _) = run_shell_frame(&ctx, &mut shell, &mut ws, disc_in, 0.016);
    assert!(
        find_ak_node_rect(&ws_out_disc, "Latency 24 ms (good)").is_none()
            && find_ak_node_rect(&ws_out_disc, "Latency 24 ms (stale)").is_none(),
        "disconnected server must not display stale latency pill"
    );
    assert!(
        find_ak_node_rect(&ws_out_disc, "Kicked by Alex: spamming").is_some(),
        "disconnected overlay must keep raw kick reason verbatim"
    );
    ws.servers[0].connection_overlay = None;
    ws.servers[0].connected = true;
    let mut reconn_in = raw_input_sized(1400.0, 900.0);
    reconn_in.time = Some(140.0);
    let (ws_out_reconn, _) = run_shell_frame(&ctx, &mut shell, &mut ws, reconn_in, 0.016);
    assert!(
        find_ak_node_rect(&ws_out_reconn, "Latency 24 ms (good)").is_some(),
        "reconnecting with same RTT after disconnect must start fresh, not stale"
    );

    // 4. Dialog focus restoration (`A11Y-003`): closing a modal restores focus to the opener
    //    on the following frame (after egui drops the modal layer), and falls back to a live
    //    landmark when the opener was transient (e.g. a closed menu item).
    let composer_rect = find_ak_node_rect(&ws_out_reconn, "Message composer")
        .or_else(|| find_ak_node_rect(&ws_out_reconn, "Write a message…"))
        .expect("composer input must exist in workspace");
    let _ = click_at(
        &ctx,
        &mut shell,
        &mut ws,
        composer_rect.center(),
        (1400.0, 900.0),
    );
    let opener_id = ctx
        .memory(|m| m.focused())
        .expect("clicking composer must focus it before opening modal");

    // Open About dialog -> background focus is surrendered.
    ws.dialog = DialogState::About;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert_ne!(
        ctx.memory(|m| m.focused()),
        Some(opener_id),
        "opening modal must surrender background opener focus"
    );

    // Close About via Escape, then run the next frame so deferred focus restore runs
    // after egui has dropped the previous modal layer.
    let mut esc_modal = raw_input_sized(1400.0, 900.0);
    esc_modal.events.push(egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, esc_modal, 0.016);
    assert_eq!(ws.dialog, DialogState::None);
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(opener_id),
        "focus must be restored to the dialog opener after modal closes"
    );

    // Transient opener (e.g. a menu item that no longer exists) must fall back to a live control.
    let ghost_opener = egui::Id::unique("transient-closed-menu-item");
    ctx.memory_mut(|m| m.request_focus(ghost_opener));
    ws.dialog = DialogState::About;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    ws.dialog = DialogState::None;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let fallback_focused = ctx.memory(|m| m.focused());
    assert!(
        fallback_focused.is_some() && fallback_focused != Some(ghost_opener),
        "closing a dialog opened from a transient menu item must fall back to a live control, got: {fallback_focused:?}"
    );

    // 5. Escape exits stage_fullscreen before compact_mode, then exits compact_mode (`START-018`).
    //    Ensure no text edit holds keyboard input when testing workspace Escape.
    ctx.memory_mut(|m| {
        if let Some(fid) = m.focused() {
            m.surrender_focus(fid);
        }
    });
    ws.compact_mode = true;
    ws.servers[0].center_mode = CenterViewMode::Stage;
    ws.servers[0].stage_fullscreen = true;
    let mut esc_stage = raw_input_sized(1400.0, 900.0);
    esc_stage.events.push(egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let (_, esc_stage_acts) = run_shell_frame(&ctx, &mut shell, &mut ws, esc_stage, 0.016);
    assert!(
        !ws.servers[0].stage_fullscreen && ws.compact_mode,
        "Escape must leave stage fullscreen before exiting compact mode"
    );
    assert!(
        esc_stage_acts
            .iter()
            .any(|a| matches!(a, UiAction::ToggleStageFullscreen)),
        "Escape in stage fullscreen must emit ToggleStageFullscreen"
    );

    let mut esc_input = raw_input_sized(1400.0, 900.0);
    esc_input.events.push(egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let (_, esc_acts) = run_shell_frame(&ctx, &mut shell, &mut ws, esc_input, 0.016);
    assert!(!ws.compact_mode, "Escape must exit compact mode");
    assert!(
        esc_acts
            .iter()
            .any(|a| matches!(a, UiAction::ToggleCompactMode)),
        "Escape in compact mode must emit ToggleCompactMode"
    );

    // 6. Menus/popups always keep egui's global animation_time at 0.0 so they never fade in (`REVIEW-584-585.md` #12).
    assert_eq!(
        ctx.global_style().animation_time,
        0.0,
        "animation_time must remain 0.0 so menus open immediately without fade-in"
    );
    ws.settings_draft.settings.reduce_motion = true;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert_eq!(
        ctx.global_style().animation_time,
        0.0,
        "animation_time must be 0.0 when reduced motion is active"
    );
}

#[test]
fn p16_settings_transactional_save_validation_apply_sliders_and_device_default() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    state.dialog = DialogState::Settings;
    state.settings_draft.active_tab = SettingsTab::AppearanceThemes;
    state.voice.input_devices = vec![noxa_ui::AudioDeviceItem {
        id: "{0.0.1}.{mic}".to_owned(),
        name: "USB Studio Mic".to_owned(),
    }];

    // 1. Appearance tab: Window opacity slider, UI font size slider (accessible names),
    //    invalid accent blocks Save/Apply without closing or discarding edits.
    state.settings_draft.settings.accent_color = "not-a-hex".to_owned();
    state.settings_draft.dirty = true;
    // Run an initial sizing pass so egui::Modal finalizes layout and AccessKit bounds.
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (app_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(
        find_ak_node_rect(&app_out, "Window opacity").is_some(),
        "Window opacity slider must have an accessible name"
    );
    assert!(
        find_ak_node_rect(&app_out, "UI font size").is_some(),
        "UI font size slider must have an accessible name"
    );
    let save_rect =
        find_ak_node_rect(&app_out, "Save Settings").expect("Save Settings button must exist");
    let (_, bad_save_acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        save_rect.center(),
        (1400.0, 900.0),
    );
    assert_eq!(
        state.dialog,
        DialogState::Settings,
        "invalid accent must prevent closing Settings modal"
    );
    assert!(
        !bad_save_acts
            .iter()
            .any(|a| matches!(a, UiAction::SaveSettings(_))),
        "invalid accent must not emit SaveSettings"
    );
    assert_eq!(
        state.settings_draft.settings.accent_color, "not-a-hex",
        "validation error must preserve the user's draft edits"
    );

    // 2. Fix accent color + set a legacy single-char layout hotkey ("ö"), then click Apply ->
    //    emits SaveSettings carrying settings_base and keeps the Settings modal open.
    state.settings_draft.settings.settings_base = r#"{"volume":100}"#.to_owned();
    state.settings_draft.settings.accent_color = "#43c798".to_owned();
    state.settings_draft.settings.hotkey_ptt = "ö".to_owned();
    state.settings_draft.settings.ui_font = "sora".to_owned();
    state.settings_draft.settings.window_opacity = 85;
    let (apply_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let apply_rect = find_ak_node_rect(&apply_out, "Apply").expect("Apply button must exist");
    let (_, apply_acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        apply_rect.center(),
        (1400.0, 900.0),
    );
    assert_eq!(
        state.dialog,
        DialogState::Settings,
        "Apply must keep Settings modal open"
    );
    let saved_payload = apply_acts
        .iter()
        .find_map(|a| match a {
            UiAction::SaveSettings(s) => Some(s.as_ref()),
            _ => None,
        })
        .expect("Apply must emit UiAction::SaveSettings");
    assert_eq!(
        saved_payload.settings_base, r#"{"volume":100}"#,
        "SaveSettings payload must preserve transactional settings_base"
    );
    assert_eq!(saved_payload.hotkey_ptt, "ö");
    assert_eq!(saved_payload.ui_font, "sora");
    assert_eq!(saved_payload.window_opacity, 85);
    assert_ne!(
        state
            .settings_draft
            .committed_snapshot
            .as_ref()
            .map(|c| c.window_opacity),
        Some(85),
        "Apply must NOT overwrite committed_snapshot before bridge confirms persistence"
    );

    // 2a. Invalid deafen hotkey must block Apply/Save just like inline validation.
    state.settings_draft.settings.hotkey_deafen = "NotARealKey".to_owned();
    let (bad_hk_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let apply_rect = find_ak_node_rect(&bad_hk_out, "Apply").expect("Apply button must exist");
    let (_, bad_hk_acts) = click_at(
        &ctx,
        &mut shell,
        &mut state,
        apply_rect.center(),
        (1400.0, 900.0),
    );
    assert!(
        !bad_hk_acts
            .iter()
            .any(|a| matches!(a, UiAction::SaveSettings(_))),
        "invalid deafen hotkey must block SaveSettings"
    );
    state.settings_draft.settings.hotkey_deafen.clear();

    // 2b. Reset Defaults on Account & Identity must NOT erase the user's display_name.
    state.settings_draft.active_tab = SettingsTab::AccountIdentity;
    state.settings_draft.settings.display_name = "Daniel".to_owned();
    state.settings_draft.settings.auto_away_minutes = 60;
    let (acc_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let reset_rect =
        find_ak_node_rect(&acc_out, "Reset Defaults").expect("Reset Defaults button must exist");
    let _ = click_at(
        &ctx,
        &mut shell,
        &mut state,
        reset_rect.center(),
        (1400.0, 900.0),
    );
    assert_eq!(
        state.settings_draft.settings.display_name, "Daniel",
        "Reset Defaults on Account must preserve display_name"
    );
    assert_eq!(
        state.settings_draft.settings.auto_away_minutes,
        Settings::default().auto_away_minutes,
        "Reset Defaults on Account must reset auto_away_minutes"
    );
    // A folder that is still being chosen does not undo a later Clear or reset.
    for name in ["Clear", "Reset Defaults"] {
        state.settings_draft.settings.download_folder = "C:/Downloads".to_owned();
        state.settings_draft.folder_request = Some(7);
        let input = raw_input_sized(1400.0, 900.0);
        let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.016);
        let place = find_ak_node_rect(&out, name).expect(name).center();
        let _ = click_at(&ctx, &mut shell, &mut state, place, (1400.0, 900.0));
        assert!(state.settings_draft.settings.download_folder.is_empty());
        assert_eq!(state.settings_draft.folder_request, None, "{name}");
    }

    // 3. Audio tab: System Default remains available even with other devices,
    //    and Output volume / VAD threshold sliders have accessible names.
    state.settings_draft.active_tab = SettingsTab::AudioVoice;
    state.settings_draft.settings.capture_device_id = "{0.0.1}.{mic}".to_owned();
    let (audio_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(
        find_ak_node_rect(&audio_out, "Output volume").is_some()
            && find_ak_node_rect(&audio_out, "Voice activation threshold").is_some(),
        "audio sliders must have accessible names"
    );
    assert!(
        find_ak_node_rect(&audio_out, "Not available yet").is_none()
            && find_ak_node_rect(&audio_out, "Test microphone").is_some(),
        "the audio controls work"
    );
    assert!(
        find_ak_node_rect(&audio_out, "USB Studio Mic").is_some(),
        "capture device dropdown must display the saved device"
    );

    // ArrowDown while an enabled ComboBox popup (UI font on Appearance) is open must NOT switch Settings tabs.
    state.settings_draft.active_tab = SettingsTab::AppearanceThemes;
    state.settings_draft.settings.ui_font = "outfit".to_owned();
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let (font_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let font_rect =
        find_ak_node_rect(&font_out, "Outfit").expect("UI font dropdown must display Outfit");
    let _ = click_at(
        &ctx,
        &mut shell,
        &mut state,
        font_rect.center(),
        (1400.0, 900.0),
    );
    let (combo_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(
        find_ak_node_rect(&combo_out, "Sora").is_some(),
        "clicking UI font ComboBox must open options including Sora"
    );
    let mut down_in_combo = raw_input_sized(1400.0, 900.0);
    down_in_combo.events.push(egui::Event::Key {
        key: egui::Key::ArrowDown,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut state, down_in_combo, 0.016);
    assert_eq!(
        state.settings_draft.active_tab,
        SettingsTab::AppearanceThemes,
        "ArrowDown with open ComboBox popup must not switch Settings tab"
    );
    // Close the ComboBox popup cleanly before continuing.
    let mut esc_combo = raw_input_sized(1400.0, 900.0);
    esc_combo.events.push(egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut state, esc_combo, 0.016);
    state.dialog = DialogState::Settings;

    // 3b. Video tab preserves and displays 'custom' background scene as 'Custom image'.
    state.settings_draft.active_tab = SettingsTab::VideoCapture;
    state.settings_draft.settings.camera_background = "replace".to_owned();
    state.settings_draft.settings.camera_background_scene = "custom".to_owned();
    let (vid_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(
        find_ak_node_rect(&vid_out, "Custom image").is_some(),
        "existing custom camera scene must display as 'Custom image' instead of 'Slate'"
    );

    // 4. Bilingual German settings search (including uppercase Unicode 'GERÄTE') + match count
    //    + keyboard rail navigation both when a rail item is focused and when focus is idle.
    state.settings_draft.search_query = "GERÄTE".to_owned();
    let (de_upper_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(
        find_ak_node_rect(&de_upper_out, "Devices & E2EE Trust").is_some(),
        "uppercase German query 'GERÄTE' must match Devices & E2EE Trust via Unicode lowercase"
    );

    state.settings_draft.search_query = "mikrofon".to_owned();
    let (de_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(
        find_ak_node_rect(&de_out, "Audio & Voice").is_some(),
        "German synonym 'mikrofon' must match Audio & Voice"
    );
    assert!(
        find_ak_node_rect(&de_out, "1 matching category").is_some(),
        "settings search must show matching category count"
    );

    state.settings_draft.search_query.clear();
    state.settings_draft.active_tab = SettingsTab::AccountIdentity;
    // Focus the Account & Identity rail item directly, then verify ArrowDown and End still work
    // even though egui_wants_keyboard_input() is true while a rail item holds focus.
    let (rail_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut state,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let rail_rect = find_ak_node_rect(&rail_out, "Account & Identity")
        .expect("Account & Identity rail tab must exist");
    let _ = click_at(
        &ctx,
        &mut shell,
        &mut state,
        rail_rect.center(),
        (1400.0, 900.0),
    );
    ctx.memory_mut(|m| m.request_focus(egui::Id::unique(("settings-rail-tab", 0usize))));
    let mut down_key = raw_input_sized(1400.0, 900.0);
    down_key.events.push(egui::Event::Key {
        key: egui::Key::ArrowDown,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut state, down_key, 0.016);
    assert_eq!(
        state.settings_draft.active_tab,
        SettingsTab::DevicesE2eeTrust,
        "ArrowDown while a rail item is focused must advance to the next category"
    );
    let mut end_key = raw_input_sized(1400.0, 900.0);
    end_key.events.push(egui::Event::Key {
        key: egui::Key::End,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut state, end_key, 0.016);
    assert_eq!(
        state.settings_draft.active_tab,
        SettingsTab::Updates,
        "End key on settings rail must jump to last category"
    );
}

#[test]
fn p12_sidebar_details_and_review581_recheck_regressions() {
    use noxa_ui::views::login::classify_login_error;
    use noxa_ui::{PresenceStatus, Theme, ThemeId};

    // 1. REVIEW-581 Defect A (multi-byte UTF-8 after marker must not panic),
    //    Defect B (extended secret forms + preserve normal URL anchors),
    //    and Defect C (TLS handshake timeout -> Network, not Certificate).
    let nbsp_err = classify_login_error("auth failed password:\u{00A0} bearer \u{00A0}");
    assert!(!nbsp_err.summary.is_empty());

    let secrets = concat!(
        "err password = p1 \"password\" : \"p2\" pwd=p3 passphrase: p4 ",
        "api-key: p5 https://p6@host.example/ws ",
        "https://docs.example/guide#install noxa://host.example/invite#p7 ",
        "连接失败：noxa://host.example/invite#p8 “https://alice:p9@host.example ",
        "session_token=p10 client_secret=p11 X-Api-Key: p12 ",
        "Proxy-Authorization: Basic p13 \"client_secret\" : \"p14\" ",
        "token=Bearer p15 Bearer \"p16\" Bearer 'p17'"
    );
    let redacted = classify_login_error(secrets);
    for leaked in [
        "p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p10", "p11", "p12", "p13", "p14",
        "p15", "p16", "p17",
    ] {
        assert!(
            !redacted.summary.contains(leaked),
            "secret `{leaked}` leaked in summary: {:?}",
            redacted.summary
        );
    }
    assert!(
        redacted
            .summary
            .contains("https://docs.example/guide#install"),
        "normal documentation URL #anchor must not be over-redacted: {:?}",
        redacted.summary
    );
    assert!(
        redacted
            .summary
            .contains("noxa://host.example/invite#[redacted]"),
        "noxa:// invite fragment must still be redacted: {:?}",
        redacted.summary
    );

    let tls_hs_timeout = classify_login_error("TLS handshake timeout");
    assert_eq!(
        tls_hs_timeout.category, "Network",
        "TLS handshake timeout must classify as Network, not Certificate"
    );
    assert_eq!(
        classify_login_error("permission denied: approval timeout").category,
        "Authorization",
        "permission timeout must stay Authorization, not Network"
    );
    assert_ne!(
        classify_login_error("passkey ceremony timeout").category,
        "Network",
        "generic non-network timeout must not be misclassified as Network"
    );

    // 2. REVIEW-581 Defect D & role color legibility: active widget fg_stroke must match
    //    readable c.text in dark & light, and readable_role_color must lift dark / darken light.
    for tid in [ThemeId::Midnight, ThemeId::Light] {
        let theme = Theme::from_id(tid);
        let visuals = theme.to_visuals();
        assert_eq!(
            visuals.widgets.active.fg_stroke.color, theme.colors.text,
            "active widget text color must stay high-contrast c.text for {tid:?}"
        );
        let lifted_black = noxa_ui::theme::readable_role_color(egui::Color32::BLACK, &theme);
        let adjusted_white = noxa_ui::theme::readable_role_color(egui::Color32::WHITE, &theme);
        if theme.id.is_dark() {
            assert!(
                lifted_black.r() > 80 && lifted_black.g() > 80,
                "near-black role color must be lifted on dark theme: {lifted_black:?}"
            );
        } else {
            assert!(
                adjusted_white.r() < 160 && adjusted_white.g() < 160,
                "near-white role color must be darkened on light theme: {adjusted_white:?}"
            );
        }
    }

    // 3. REVIEW-581 #7: password error at 960x600 auto-expands Optional details and focuses password.
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut login_state = UiState {
        show_login: true,
        ..Default::default()
    };
    login_state.login.addr = "voice.example".to_owned();
    login_state.login.nickname = "Daniel".to_owned();
    login_state.login.error = Some("invalid credentials".to_owned());
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut login_state,
        raw_input_sized(960.0, 600.0),
        0.016,
    );
    // Run settle frames so ScrollArea measures the expanded card, applies scroll_to_me,
    // and AccessKit reflects the final scrolled bounds + focus.
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut login_state,
        raw_input_sized(960.0, 600.0),
        0.016,
    );
    let (login_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut login_state,
        raw_input_sized(960.0, 600.0),
        0.016,
    );
    assert!(
        login_state.login.options_expanded,
        "password error must expand Optional details"
    );
    let pwd_rect = find_ak_node_rect(&login_out, "Account password")
        .expect("Account password input must be rendered after expanding Optional details");
    assert!(
        pwd_rect.top() >= 0.0 && pwd_rect.bottom() <= 600.0,
        "Account password input must scroll inside the 960x600 viewport, got {pwd_rect:?}"
    );
    let ak_focus = login_out
        .platform_output
        .accesskit_update
        .as_ref()
        .map(|u| u.focus);
    let pwd_is_focused = login_out
        .platform_output
        .accesskit_update
        .as_ref()
        .is_some_and(|u| {
            u.nodes.iter().any(|(id, node)| {
                Some(*id) == ak_focus && node.label().is_some_and(|l| l == "Account password")
            })
        });
    assert!(
        pwd_is_focused,
        "password error must specifically focus the Account password field"
    );

    // 4. P12 Sidebar & Room Details:
    //    - #159 lobby member (voice_channel_id = 0) appears under Home channel
    //    - #150 channel tree ArrowDown / ArrowLeft / ArrowRight / Shift+F10 keyboard navigation
    //    - #153 text channel context menu
    //    - #152 & #245 room access badges + own latency hidden on other members' cards
    let mut ws = sample_workspace_state(2);
    ws.servers[0].connected = true;
    ws.servers[0].latency_ms = Some(24);
    ws.servers[0].details_open = true;
    let home_id = ws.servers[0].channels[0].id;
    ws.servers[0].channels[0].system_kind = "home".to_owned();
    ws.servers[0].channels[0].password_protected = true;
    ws.servers[0].channels[0].slow_mode_secs = 10;
    ws.servers[0].channels.push(ChannelTreeItem {
        id: 25,
        parent_id: home_id,
        name: "SubRoom".to_owned(),
        kind: ChannelKind::Voice,
        depth: 1,
        unread_count: 5,
        ..Default::default()
    });
    ws.servers[0].channels.push(ChannelTreeItem {
        id: 30,
        parent_id: 0,
        name: "announcements".to_owned(),
        kind: ChannelKind::Text,
        ..Default::default()
    });
    ws.servers[0].members.push(MemberEntry {
        unique_id: "u-lobby".to_owned(),
        client_id: "c-lobby".to_owned(),
        nickname: "LobbyGuest".to_owned(),
        avatar_initials: "LG".to_owned(),
        presence: PresenceStatus::Online,
        voice_channel_id: 0,
        is_self: false,
        ..Default::default()
    });

    let (ws_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(
        find_ak_node_rect(&ws_out, "LobbyGuest").is_some(),
        "online lobby member (voice_channel_id == 0) must render under Home channel"
    );
    assert!(
        find_ak_node_rect(&ws_out, "Password protected").is_some()
            && find_ak_node_rect(&ws_out, "Slow mode 10s").is_some(),
        "room overview must show channel access summary badges"
    );

    // Focus Home channel row -> ArrowLeft collapses it -> ArrowRight expands it again ->
    // ArrowDown advances by exactly 1 row (no double-move from Focus::end_pass).
    let tab_id = ws.servers[0].tab_id.clone();
    let home_row_id = egui::Id::unique(("sidebar-voice-ch", tab_id.as_str(), home_id));
    ctx.memory_mut(|m| m.request_focus(home_row_id));
    let mut left_key = raw_input_sized(1400.0, 900.0);
    left_key.events.push(egui::Event::Key {
        key: egui::Key::ArrowLeft,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, left_key, 0.016);
    assert!(
        ws.servers[0].channels[0].collapsed,
        "ArrowLeft on expanded voice channel must collapse it"
    );
    let mut right_key = raw_input_sized(1400.0, 900.0);
    right_key.events.push(egui::Event::Key {
        key: egui::Key::ArrowRight,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, right_key, 0.016);
    assert!(
        !ws.servers[0].channels[0].collapsed,
        "ArrowRight on collapsed voice channel must expand it"
    );

    // Shift+Enter on a focused non-current voice channel joins voice without triggering SelectChannel.
    let sub_row_id = egui::Id::unique(("sidebar-voice-ch", tab_id.as_str(), 25i64));
    ctx.memory_mut(|m| m.request_focus(sub_row_id));
    // Run one settle frame so focus lock is armed on the focused row.
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    let mut shift_enter_key = raw_input_sized(1400.0, 900.0);
    shift_enter_key.events.push(egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::SHIFT,
    });
    let (_, se_acts) = run_shell_frame(&ctx, &mut shell, &mut ws, shift_enter_key, 0.016);
    assert!(
        se_acts
            .iter()
            .any(|a| matches!(a, UiAction::JoinVoiceChannel(25))),
        "Shift+Enter on focused non-current voice channel must emit JoinVoiceChannel(25): {se_acts:?}"
    );
    assert!(
        !se_acts
            .iter()
            .any(|a| matches!(a, UiAction::SelectChannel(25))),
        "Shift+Enter must not also emit SelectChannel(25): {se_acts:?}"
    );

    // Focus text channel -> Shift+F10 WITH pointer inside viewport opens context menu and keeps it visible on frame 2.
    ctx.memory_mut(|m| {
        m.request_focus(egui::Id::unique((
            "sidebar-text-ch",
            tab_id.as_str(),
            30i64,
        )));
    });
    let mut ctx_key = raw_input_sized(1400.0, 900.0);
    ctx_key
        .events
        .push(egui::Event::PointerMoved(egui::pos2(600.0, 400.0)));
    ctx_key.events.push(egui::Event::Key {
        key: egui::Key::F10,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::SHIFT,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, ctx_key, 0.016);
    let mut frame2_with_ptr = raw_input_sized(1400.0, 900.0);
    frame2_with_ptr
        .events
        .push(egui::Event::PointerMoved(egui::pos2(600.0, 400.0)));
    let (menu_out, _) = run_shell_frame(&ctx, &mut shell, &mut ws, frame2_with_ptr, 0.016);
    assert!(
        find_ak_node_rect(&menu_out, "Delete channel…").is_some(),
        "Shift+F10 on focused text channel must stay open on frame 2 even when mouse pointer is inside viewport"
    );

    // Close menu via Escape, then inspect another member (is_self = false) -> must NOT show our Latency: 24 ms.
    let mut esc_in = raw_input_sized(1400.0, 900.0);
    esc_in.events.push(egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, esc_in, 0.016);

    ws.servers[0].selected_member_uid = Some("u-lobby".to_owned());
    let (other_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(
        find_ak_node_rect(&other_out, "Latency: 24 ms (good)").is_none(),
        "other member's inspector card must never show our own local latency"
    );

    // Inspecting self (is_self = true) DOES show local latency.
    let self_uid = ws.servers[0]
        .members
        .iter()
        .find(|m| m.is_self)
        .expect("sample workspace must have a self member")
        .unique_id
        .clone();
    ws.servers[0].selected_member_uid = Some(self_uid);
    let (self_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(
        find_ak_node_rect(&self_out, "Latency: 24 ms (good)").is_some(),
        "self member inspector card must still show own local latency"
    );

    // Disconnected voice dock must NOT show "good" quality label.
    ws.servers[0].connected = false;
    let (disc_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1400.0, 900.0),
        0.016,
    );
    assert!(
        find_ak_node_rect(&disc_out, "good").is_none(),
        "disconnected voice dock must not show 'good' connection quality"
    );
}

#[test]
fn settings_p16_part2_search_jump_notifications_snooze_identities_and_benchmark() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::new(Theme::from_id(ThemeId::Midnight));
    let mut ws = sample_workspace_state(2);
    let sz = (1400.0, 900.0);

    // 1. Per-setting multi-word search jump (`INTERFACE-GAPS.md` #169)
    ws.dialog = DialogState::Settings;
    ws.settings_draft.active_tab = SettingsTab::AccountIdentity;
    ws.settings_draft.search_query = "quiet hours".to_owned();
    // Initial sizing pass so egui::Modal finalizes layout and AccessKit bounds.
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let (search_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let jump_rect = find_ak_node_rect(
        &search_out,
        "Quiet hours schedule in Notifications & Sounds",
    )
    .expect(
        "per-setting multi-word search must surface clickable jump row for Quiet hours schedule",
    );
    let (_, jump_acts) = click_at(&ctx, &mut shell, &mut ws, jump_rect.center(), sz);
    assert_eq!(
        ws.settings_draft.active_tab,
        SettingsTab::NotificationsSounds,
        "clicking a per-setting search result must switch to its target tab"
    );
    assert_eq!(
        ws.settings_draft.highlighted_setting,
        Some((
            SettingsTab::NotificationsSounds,
            "Quiet hours schedule".to_owned()
        )),
        "clicking a per-setting search result must highlight the jumped setting row"
    );
    assert!(
        jump_acts
            .iter()
            .any(|a| matches!(a, UiAction::OpenSettings(SettingsTab::NotificationsSounds))),
        "jumping to a setting must emit OpenSettings for the target tab"
    );

    // 2. Notifications & Sounds silence-reason banner + Test Speech + Listen (`INTERFACE-GAPS.md` #167)
    ws.settings_draft.search_query.clear();
    ws.settings_draft.settings.dnd_enabled = true;
    ws.settings_draft.settings.sound_volume = 75;
    ws.settings_draft.settings.speech_volume = 90;
    ws.settings_draft.speech_locale = SpeechLocale::De;
    let (notif_set_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    assert!(
        find_ak_node_rect(&notif_set_out, "Audio partially or fully silenced").is_some(),
        "DND enabled must render the live silence-reason banner"
    );
    let test_speech_rect = find_ak_node_rect(&notif_set_out, "Test Speech")
        .expect("Notifications settings must render Test Speech button");
    let (_, speech_acts) = click_at(&ctx, &mut shell, &mut ws, test_speech_rect.center(), sz);
    assert!(
        speech_acts.iter().any(|a| matches!(
            a,
            UiAction::PreviewSpeechCue {
                locale: SpeechLocale::De,
                volume_pct: 90
            }
        )),
        "clicking Test Speech must emit PreviewSpeechCue with draft locale & volume: {speech_acts:?}"
    );
    let (notif_after_speech, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let listen_rect = find_ak_node_rect(&notif_after_speech, "Listen")
        .expect("Sound Cue Catalog must render Listen preview buttons");
    let (_, sound_acts) = click_at(&ctx, &mut shell, &mut ws, listen_rect.center(), sz);
    assert!(
        sound_acts
            .iter()
            .any(|a| matches!(a, UiAction::PreviewSoundCue { volume_pct: 75, .. })),
        "clicking Listen must emit PreviewSoundCue with draft sound_volume: {sound_acts:?}"
    );

    // 3. Notifications modal Snooze bar (`INTERFACE-GAPS.md` #166) — gated until
    //    `bridge/notifications.rs` enforces `notification_snooze_until` on delivery.
    ws.dialog = DialogState::Notifications;
    ws.settings_draft.settings.notification_snooze_until = i64::MAX; // must not overflow
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let (notif_modal_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    assert!(
        find_ak_node_rect(&notif_modal_out, "Not available yet").is_none()
            && find_ak_node_rect(&notif_modal_out, "60 min").is_some(),
        "Notifications modal must offer the Snooze bar"
    );

    // 4. Account & Identity: Local Identities list, Switch, Restore & redaction (`INTERFACE-GAPS.md` #58)
    ws.dialog = DialogState::Settings;
    ws.settings_draft.active_tab = SettingsTab::AccountIdentity;
    ws.settings_draft.restore_passphrase = "super-secret-restore-pass".to_owned();
    let dbg_str = format!("{:?}", ws.settings_draft);
    assert!(
        !dbg_str.contains("super-secret-restore-pass"),
        "SettingsDraft Debug output must redact restore_passphrase"
    );
    ws.settings_draft.identities = vec![
        LocalIdentityItem {
            id: "default".to_owned(),
            name: "Main".to_owned(),
            unique_id: "UID-MAIN-111".to_owned(),
            active: true,
            exported_at: "2026-12-30".to_owned(),
            protection: "dpapi".to_owned(),
            ..Default::default()
        },
        LocalIdentityItem {
            id: "work".to_owned(),
            name: "Work".to_owned(),
            unique_id: "UID-WORK-222".to_owned(),
            active: false,
            exported_at: String::new(),
            protection: "plaintext".to_owned(),
            ..Default::default()
        },
    ];
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    // Scroll the Account & Identity pane down so Local Identities + Restore Backup are inside the ScrollArea clip.
    let mut hover_in = raw_input_sized(sz.0, sz.1);
    hover_in
        .events
        .push(Event::PointerMoved(Pos2::new(sz.0 * 0.6, sz.1 * 0.5)));
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, hover_in, 0.016);
    let mut scroll_dn = raw_input_sized(sz.0, sz.1);
    scroll_dn.events.push(Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, -900.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, scroll_dn, 0.016);
    let mut acc_out = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    )
    .0;
    for _ in 0..15 {
        acc_out = run_shell_frame(
            &ctx,
            &mut shell,
            &mut ws,
            raw_input_sized(sz.0, sz.1),
            0.016,
        )
        .0;
    }
    let use_rect = find_ak_node_rect(&acc_out, "Use")
        .expect("inactive local identity must render a Use button");
    let (_, use_acts) = click_at(&ctx, &mut shell, &mut ws, use_rect.center(), sz);
    assert!(
        use_acts
            .iter()
            .any(|a| matches!(a, UiAction::SwitchIdentity(id) if id == "work")),
        "clicking Use must emit SwitchIdentity(\"work\"): {use_acts:?}"
    );
    let (acc_out2, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let restore_rect = find_ak_node_rect(&acc_out2, "Restore Backup")
        .expect("Account & Identity must render Restore Backup button");
    let (_, restore_acts) = click_at(&ctx, &mut shell, &mut ws, restore_rect.center(), sz);
    assert!(
        restore_acts
            .iter()
            .any(|a| matches!(a, UiAction::RestoreIdentityEncrypted)),
        "clicking Restore Backup must emit RestoreIdentityEncrypted: {restore_acts:?}"
    );

    // 5. Network & Diagnostics inline benchmark card (`INTERFACE-GAPS.md` #69)
    ws.settings_draft.active_tab = SettingsTab::NetworkDiagnostics;
    ws.settings_draft.benchmark_running = false;
    ws.settings_draft.benchmark_summary =
        Some("RTT avg 14.0 ms (min 12 ms / max 17 ms) • Replies 5/5 (0% loss)".to_owned());
    // Settle ScrollArea width after switching from taller AccountIdentity page.
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let (net_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    assert!(
        find_ak_node_rect(&net_out, "Latest Benchmark").is_some(),
        "Network & Diagnostics must render inline Latest Benchmark card when summary is present"
    );
    let run_rect = find_ak_node_rect(&net_out, "Run Benchmark")
        .expect("Network & Diagnostics must render Run Benchmark button");
    let (_, bench_acts) = click_at(&ctx, &mut shell, &mut ws, run_rect.center(), sz);
    assert!(
        bench_acts
            .iter()
            .any(|a| matches!(a, UiAction::RunConnectionBenchmark)),
        "clicking Run Benchmark must emit RunConnectionBenchmark: {bench_acts:?}"
    );
    assert!(
        ws.settings_draft.benchmark_running,
        "clicking Run Benchmark must set benchmark_running = true until completed"
    );

    // 6. REVIEW-584-585.md regressions:
    //    (a) Redaction gaps & automatic toast redaction
    let red1 = redact_error_secrets("password: hunter two");
    assert_eq!(red1, "password: [redacted]");
    let red2 = redact_error_secrets(r#"{\"password\":\"hunter2\"}"#);
    assert!(
        !red2.contains("hunter2"),
        "escaped JSON must redact: {red2}"
    );
    let red3 = redact_error_secrets(
        "Cookie: sid=abc; auth=SECRET2\nprivate_key=k99 x25519_private=x77 otp=123456",
    );
    assert!(
        !red3.contains("abc")
            && !red3.contains("SECRET2")
            && !red3.contains("k99")
            && !red3.contains("x77")
            && !red3.contains("123456"),
        "cookie/second-cookie/private_key/x25519_private/otp must redact: {red3}"
    );
    let red_pem = redact_error_secrets(
        "bad key -----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\n-----END PRIVATE KEY----- end",
    );
    assert!(
        !red_pem.contains("MIIEvQIBADANBg") && red_pem.contains("[redacted private key]"),
        "PEM private key block must redact: {red_pem}"
    );
    let red_tab_bearer = redact_error_secrets("header Bearer\tTABSECRET123 failed");
    assert!(
        !red_tab_bearer.contains("TABSECRET123"),
        "tab-separated Bearer token must redact: {red_tab_bearer}"
    );
    let red_url_comma = redact_error_secrets("GET https://alice:abc,def@example.com/ failed");
    assert!(
        !red_url_comma.contains("abc") && !red_url_comma.contains("def"),
        "comma in URL password must redact: {red_url_comma}"
    );
    let red_url_semi = redact_error_secrets("GET https://alice:abc;def@example.com/ failed");
    assert!(
        !red_url_semi.contains("abc") && !red_url_semi.contains("def"),
        "semicolon in URL password must redact: {red_url_semi}"
    );
    let keep_port_email =
        redact_error_secrets("GET https://example.com:8080/users/alice@example.com ok");
    assert_eq!(
        keep_port_email, "GET https://example.com:8080/users/alice@example.com ok",
        "URL with numeric port and @ in path must not be falsely redacted"
    );
    let red_pw_prose = redact_error_secrets("password: not my real password");
    assert!(
        !red_pw_prose.contains("real"),
        "password starting with 'not' must still redact: {red_pw_prose}"
    );
    let red_pw_unknown = redact_error_secrets("password: unknown");
    assert!(
        !red_pw_unknown.contains("unknown"),
        "single-word password 'unknown' must still redact: {red_pw_unknown}"
    );
    let red4 = redact_error_secrets("dial user:pass@host:12333 failed");
    assert!(
        !red4.contains("pass"),
        "bare user:pass@host:port must redact: {red4}"
    );
    let red5 = redact_error_secrets("GET https://user:p/w@host/path failed");
    assert!(
        !red5.contains("p/w"),
        "slash in URL password must redact: {red5}"
    );
    let red6 = redact_error_secrets("password:\u{00A0}secretval");
    assert!(
        !red6.contains("secretval"),
        "NBSP after password: must redact: {red6}"
    );
    assert_eq!(
        redact_error_secrets("bearer of bad news"),
        "bearer of bad news",
        "prose 'bearer of bad news' must not false-positive"
    );
    assert_eq!(
        redact_error_secrets("the token: expired at 12:00"),
        "the token: expired at 12:00",
        "prose 'the token: expired at' must not false-positive"
    );
    ws.push_toast(
        999,
        "Auth error",
        "token=LIVE_TOAST_SECRET",
        ToastTone::Error,
    );
    assert!(
        ws.toasts
            .last()
            .is_some_and(|t| !t.body.contains("LIVE_TOAST_SECRET")),
        "push_toast must redact secrets in Error toasts"
    );

    //    (b) Details panel: Channel access & roles stays hidden until feat/client-channel-access lands,
    //        and member card omits the server's version.
    ws.dialog = DialogState::None;
    ws.servers[0].details_open = true;
    ws.servers[0].selected_member_uid = None;
    ws.servers[0].can_manage_access = true;
    let (no_access_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    assert!(
        find_ak_node_rect(&no_access_out, "Channel access & roles").is_none(),
        "Channel access & roles tile must remain hidden until feat/client-channel-access lands"
    );
    ws.servers[0].selected_member_uid = Some(ws.servers[0].members[0].unique_id.clone());
    let (mem_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    assert!(
        find_ak_node_rect(&mem_out, "Version: 0.7.1").is_none(),
        "member card must not display the server's version as the member's version"
    );

    //    (c) Save conflict offers Reload Baseline & Keep Edits button.
    ws.dialog = DialogState::Settings;
    ws.settings_draft.save_status_is_error = true;
    ws.settings_draft.save_conflict = true;
    ws.settings_draft.save_status = Some("settings changed elsewhere (window_opacity)".to_owned());
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let (conf_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let reload_rect = find_ak_node_rect(&conf_out, "Reload Baseline & Keep Edits")
        .expect("save conflict must offer Reload Baseline & Keep Edits button");
    let (_, reload_acts) = click_at(&ctx, &mut shell, &mut ws, reload_rect.center(), sz);
    assert!(
        reload_acts
            .iter()
            .any(|a| matches!(a, UiAction::ReloadSettingsBaseline)),
        "clicking Reload Baseline & Keep Edits must emit ReloadSettingsBaseline"
    );

    //    (d) Focus handoff after login -> workspace transition.
    let login_ctx = egui::Context::default();
    login_ctx.enable_accesskit();
    let mut login_shell = NoxaUiShell::new(Theme::from_id(ThemeId::Midnight));
    let mut trans_ws = sample_workspace_state(1);
    trans_ws.show_login = true;
    let _ = run_shell_frame(
        &login_ctx,
        &mut login_shell,
        &mut trans_ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    trans_ws.show_login = false;
    let _ = run_shell_frame(
        &login_ctx,
        &mut login_shell,
        &mut trans_ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let _ = run_shell_frame(
        &login_ctx,
        &mut login_shell,
        &mut trans_ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    assert!(
        login_ctx.memory(|m| m.focused()).is_some(),
        "transitioning from login to workspace must focus a workspace landmark control"
    );
}

#[test]
fn a_private_chat_timer_changes_only_that_conversation() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    state.toasts.clear();
    state.servers[0].center_mode = CenterViewMode::DirectMessages;
    click_label(&ctx, &mut shell, &mut state, "Timer · 1 hour");
    let acts = click_label(&ctx, &mut shell, &mut state, "5 minutes");
    assert!(acts.contains(&UiAction::SetDmTimer {
        peer: "dm-bob".into(),
        seconds: 300
    }));
    state.servers[0].dm_conversations[0].is_group = true;
    let input = raw_input_sized(1400.0, 900.0);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
    assert!(find_ak_node_rect(&out, "Timer · 1 hour").is_none());
}

/// Renders one frame, clicks the control named `label` and returns the actions.
fn click_label(
    ctx: &egui::Context,
    shell: &mut NoxaUiShell,
    state: &mut UiState,
    label: &str,
) -> Vec<UiAction> {
    let size = (1400.0, 900.0);
    // Dialogs need a second frame to settle.
    let _ = run_shell_frame(ctx, shell, state, raw_input_sized(size.0, size.1), 0.5);
    let (out, _) = run_shell_frame(ctx, shell, state, raw_input_sized(size.0, size.1), 0.5);
    let rect = find_ak_node_rect(&out, label).unwrap_or_else(|| panic!("'{label}' is missing"));
    click_at(ctx, shell, state, rect.center(), size).1
}

#[test]
fn a_private_chat_but_no_group_offers_to_delete_its_history() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    // The sample connection toast covers the conversation menu.
    state.toasts.clear();
    let srv = &mut state.servers[0];
    srv.center_mode = CenterViewMode::DirectMessages;
    srv.active_dm_id = Some("dm-bob".to_owned());
    click_label(&ctx, &mut shell, &mut state, "More conversation options");
    let acts = click_label(&ctx, &mut shell, &mut state, "Delete history…");
    let asked = |a: &UiAction| matches!(a, UiAction::ClearDmHistory(id) if id == "dm-bob");
    assert!(acts.iter().any(asked));

    state.servers[0].dm_conversations[0].is_group = true;
    let input = raw_input_sized(1400.0, 900.0);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
    assert!(find_ak_node_rect(&out, "More conversation options").is_none());
}

#[test]
fn profile_blocks_kicks_and_bans_only_as_far_as_the_user_may() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    let srv = &mut state.servers[0];
    srv.details_open = true;
    srv.selected_member_uid = Some("u-alice".to_owned());
    let alice = srv.members.iter_mut().find(|m| m.unique_id == "u-alice");
    let alice = alice.expect("alice");
    alice.client_id = "c-alice".to_owned();
    alice.is_self = false;
    let nickname = alice.nickname.clone();

    let block = |blocked| UiAction::SetUserBlocked {
        unique_id: "u-alice".to_owned(),
        blocked,
    };
    assert!(click_label(&ctx, &mut shell, &mut state, "Block").contains(&block(true)));
    assert!(
        click_label(&ctx, &mut shell, &mut state, "Ban").contains(&UiAction::BanMember {
            client_id: "c-alice".to_owned(),
            nickname: nickname.clone(),
        })
    );
    let kick = UiAction::KickMemberFromServer {
        client_id: "c-alice".to_owned(),
        nickname,
    };
    assert!(click_label(&ctx, &mut shell, &mut state, "Kick").contains(&kick));

    let srv = &mut state.servers[0];
    srv.moderation_rights = Some(ModerationRights::default());
    for m in &mut srv.members {
        m.blocked = m.unique_id == "u-alice";
    }
    assert!(click_label(&ctx, &mut shell, &mut state, "Unblock").contains(&block(false)));
    let input = raw_input_sized(1400.0, 900.0);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
    for label in ["Kick", "Ban"] {
        assert!(find_ak_node_rect(&out, label).is_none(), "{label} shown");
    }
}

#[test]
fn a_hidden_message_offers_no_reply() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    for hidden in [false, true] {
        let mut state = sample_workspace_state(0);
        state.servers[0].messages = vec![ChatMessageItem {
            id: 7,
            author_name: "Eve".to_owned(),
            text: "placeholder".to_owned(),
            unquotable: hidden,
            ..Default::default()
        }];
        let input = raw_input_sized(1400.0, 900.0);
        let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
        assert!(find_ak_node_rect(&out, "placeholder").is_some());
        let reply = find_ak_node_rect(&out, "Reply to message");
        assert_eq!(reply.is_none(), hidden);
    }
}

#[test]
fn moderation_dialog_returns_reason_and_duration_and_the_block_list_removes_people() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    let dialog = ModerationDialog {
        tab_id: "srv-1".to_owned(),
        client_id: "c-eve".to_owned(),
        nickname: "Eve".to_owned(),
        kind: ModerationKind::Ban,
        reason: "spam".to_owned(),
        ban_seconds: 300,
    };
    state.dialog = DialogState::Moderation(dialog.clone());
    let actions = click_label(&ctx, &mut shell, &mut state, "Ban");
    assert!(actions.contains(&UiAction::SubmitModeration(dialog.clone())));
    assert_eq!(state.dialog, DialogState::None);

    state.dialog = DialogState::Moderation(dialog);
    let actions = click_label(&ctx, &mut shell, &mut state, "Cancel");
    let submitted = |a: &UiAction| matches!(a, UiAction::SubmitModeration(_));
    assert!(!actions.iter().any(submitted));
    assert_eq!(state.dialog, DialogState::None);

    state.dialog = DialogState::BlockedPeople;
    state.blocked_people = vec![BlockedPerson {
        unique_id: "u-eve".to_owned(),
        name: "Eve".to_owned(),
    }];
    let actions = click_label(&ctx, &mut shell, &mut state, "Unblock");
    assert!(actions.contains(&UiAction::SetUserBlocked {
        unique_id: "u-eve".to_owned(),
        blocked: false,
    }));
}

#[test]
fn the_outbox_offers_to_undo_to_retry_and_to_queue() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let item = |id: &str, state, due_at, conversation| OutboxItem {
        id: id.to_owned(),
        conversation,
        destination: "#general".to_owned(),
        text: "hello".to_owned(),
        reply_to_id: 0,
        state,
        error: String::new(),
        due_at,
    };
    let srv = state.active_server_mut().unwrap();
    let here = srv.visible_conversation();
    let later = now.as_millis() as i64 + 30_000;
    srv.outbox = vec![item("held", OutboxState::Held, later, here)];
    let cancel = |id: &str, edit| {
        let id = id.to_owned();
        UiAction::ChatTool(ChatToolAction::CancelOutbox { id, edit })
    };
    let actions = click_label(&ctx, &mut shell, &mut state, "Undo");
    assert!(actions.contains(&cancel("held", true)));
    let actions = click_label(&ctx, &mut shell, &mut state, "Outbox (1)");
    assert!(actions.contains(&UiAction::ChatTool(ChatToolAction::OpenOutbox)));

    // Another conversation: no editing, as the text would land in the wrong place.
    let elsewhere = ConversationKey::Direct("eve".to_owned());
    state.active_server_mut().unwrap().outbox =
        vec![item("lost", OutboxState::Uncertain, 0, elsewhere)];
    state.dialog = DialogState::Outbox;
    let actions = click_label(&ctx, &mut shell, &mut state, "Retry");
    let retry = ChatToolAction::SendOutbox("lost".to_owned());
    assert!(actions.contains(&UiAction::ChatTool(retry)));
    let actions = click_label(&ctx, &mut shell, &mut state, "Remove message");
    assert!(actions.contains(&cancel("lost", false)));

    // Under an earlier certificate it can only be read, copied and removed.
    let here = state.active_server().unwrap().visible_conversation();
    state.active_server_mut().unwrap().outbox =
        vec![item("old", OutboxState::OldCertificate, 0, here)];
    let actions = click_label(&ctx, &mut shell, &mut state, "Copy");
    assert!(actions.contains(&UiAction::CopyText("hello".to_owned())));
    let frame = raw_input_sized(1400.0, 900.0);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, frame, 0.5);
    assert!(find_ak_node_rect(&out, "Remove message").is_some());
    for missing in ["Send now", "Retry", "Edit"] {
        assert!(find_ak_node_rect(&out, missing).is_none(), "{missing}");
    }

    // The offer to queue a text appears only while the server is away.
    state.dialog = DialogState::None;
    let srv = state.active_server_mut().unwrap();
    srv.outbox.clear();
    srv.composer_text = "later".to_owned();
    srv.send_error = Some("not connected".to_owned());
    let frame = raw_input_sized(1400.0, 900.0);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, frame, 0.5);
    assert!(find_ak_node_rect(&out, "Queue when online").is_none());
    state.active_server_mut().unwrap().connected = false;
    let actions = click_label(&ctx, &mut shell, &mut state, "Queue when online");
    assert!(actions.contains(&UiAction::ChatTool(ChatToolAction::QueueWhenOnline)));
}

#[test]
fn status_dialog_offers_only_what_is_allowed_and_sends_text_and_end() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);
    let dialog = StatusDialog {
        tab_id: state.active_server().unwrap().tab_id.clone(),
        status: OwnStatus::Busy,
        message: " in a meeting ".to_owned(),
        expiry: StatusExpiry::Custom,
        current_end: 0,
        custom_minutes: "soon".to_owned(),
    };
    state.dialog = DialogState::Status(dialog.clone());
    let sent = |actions: Vec<UiAction>| {
        actions.into_iter().find_map(|a| match a {
            UiAction::SetStatus {
                status,
                message,
                expires_at,
            } => Some((status, message, expires_at)),
            _ => None,
        })
    };
    // Not a number of minutes: nothing to set yet.
    assert_eq!(sent(click_label(&ctx, &mut shell, &mut state, "Set")), None);
    assert!(matches!(state.dialog, DialogState::Status(_)));

    state.dialog = DialogState::Status(StatusDialog {
        expiry: StatusExpiry::Never,
        ..dialog.clone()
    });
    let set = sent(click_label(&ctx, &mut shell, &mut state, "Set"));
    let expected = ("busy".to_owned(), "in a meeting".to_owned(), 0);
    assert_eq!(set, Some(expected));
    assert_eq!(state.dialog, DialogState::None);

    // The server counts bytes: 199 and a letter of two bytes are too long.
    let long = format!("{}ü", "a".repeat(199));
    state.dialog = DialogState::Status(StatusDialog {
        message: long,
        expiry: StatusExpiry::Never,
        ..dialog.clone()
    });
    let set = sent(click_label(&ctx, &mut shell, &mut state, "Set"));
    assert_eq!(set.map(|(_, text, _)| text), Some("a".repeat(199)));

    // The end the status already has stays when only the text changes.
    state.dialog = DialogState::Status(StatusDialog {
        expiry: StatusExpiry::Keep(7_000),
        current_end: 7_000,
        ..dialog.clone()
    });
    let input = raw_input_sized(1400.0, 900.0);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
    assert!(find_ak_node_rect(&out, "As set before").is_some());
    let set = sent(click_label(&ctx, &mut shell, &mut state, "Set"));
    assert_eq!(set.map(|(_, _, end)| end), Some(7_000));

    for allowed in [false, true] {
        state.active_server_mut().unwrap().can_set_invisible = allowed;
        state.dialog = DialogState::Status(dialog.clone());
        let _ = click_label(&ctx, &mut shell, &mut state, "Busy");
        let input = raw_input_sized(1400.0, 900.0);
        let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
        let offered = find_ak_node_rect(&out, "Invisible (admin only)").is_some();
        assert_eq!(offered, allowed);
        let _ = click_label(&ctx, &mut shell, &mut state, "Away");
    }
}

#[test]
fn status_ends_after_the_chosen_time_in_local_time() {
    const HOUR: i64 = 60 * 60_000;
    let at = |expiry: StatusExpiry, custom: &str| expiry.expires_at(22 * HOUR, 60, custom);
    assert_eq!(at(StatusExpiry::Never, ""), Some(0));
    assert_eq!(at(StatusExpiry::FourHours, ""), Some(26 * HOUR));
    // 23:00 local time: one hour is left of today.
    assert_eq!(at(StatusExpiry::Today, ""), Some(23 * HOUR - 1));
    assert_eq!(
        at(StatusExpiry::Custom, " 90 "),
        Some(22 * HOUR + 90 * 60_000)
    );
    assert_eq!(
        at(StatusExpiry::Custom, "999999"),
        Some((22 + 7 * 24) * HOUR)
    );
    for bad in ["", "0", "-5", "x"] {
        assert_eq!(at(StatusExpiry::Custom, bad), None, "{bad}");
    }
}

#[test]
fn poke_dialog_takes_a_message_and_enter_sends_it() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);
    let poke = PokeDialog {
        tab_id: state.active_server().unwrap().tab_id.clone(),
        client_id: "c-bob".to_owned(),
        nickname: "Bob".to_owned(),
        message: String::new(),
    };
    state.dialog = DialogState::Poke(poke.clone());
    let mut frame = |state: &mut UiState, events: Vec<egui::Event>| {
        let mut input = raw_input_sized(1400.0, 900.0);
        input.events = events;
        run_shell_frame(&ctx, &mut shell, state, input, 0.5).1
    };
    // The server counts bytes, here two for each letter.
    state.dialog = DialogState::Poke(PokeDialog {
        message: "ü".repeat(101),
        ..poke.clone()
    });
    let _ = frame(&mut state, vec![]);
    let short = PokeDialog {
        message: "ü".repeat(100),
        ..poke.clone()
    };
    assert_eq!(state.dialog, DialogState::Poke(short));
    state.dialog = DialogState::Poke(poke.clone());
    // The field has the focus without a click.
    let _ = frame(&mut state, vec![]);
    let _ = frame(&mut state, vec![egui::Event::Text("coffee?".to_owned())]);
    let enter = egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    let actions = frame(&mut state, vec![enter]);
    let sent = PokeDialog {
        message: "coffee?".to_owned(),
        ..poke.clone()
    };
    assert!(actions.contains(&UiAction::PokeMember(sent)), "{actions:?}");
    assert_eq!(state.dialog, DialogState::None);

    // The dialog of a server that is no longer in view goes away.
    state.dialog = DialogState::Poke(PokeDialog {
        tab_id: "another".to_owned(),
        ..poke
    });
    let _ = frame(&mut state, vec![]);
    assert_eq!(state.dialog, DialogState::None);
}

#[test]
fn channel_notifications_open_from_the_menu_and_a_muted_channel_is_marked() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);
    let srv = state.active_server_mut().unwrap();
    srv.addr = "a.example:1".to_owned();
    let tab_id = srv.tab_id.clone();
    let channel = srv
        .channels
        .iter()
        .find(|c| c.kind == ChannelKind::Text)
        .unwrap();
    let (id, name) = (channel.id, channel.name.clone());
    let size = (1400.0, 900.0);
    let mut row = format!("Text channel {name}");
    for muted in [false, true] {
        if muted {
            let over = noxa_client::settings::ChannelOverride {
                muted: true,
                ..Default::default()
            };
            let map = &mut state.settings_draft.settings.channel_notify;
            map.insert(format!("a.example:1#{id}"), over);
            row.push_str(", notifications off");
            let font = egui::FontId::proportional(14.0);
            assert!(ctx.fonts_mut(|f| f.has_glyphs(&font, "🔕")));
        }
        let input = raw_input_sized(size.0, size.1);
        let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
        assert!(find_ak_node_rect(&out, &row).is_some(), "{row}");
    }
    let input = raw_input_sized(size.0, size.1);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
    let pos = find_ak_node_rect(&out, &row).unwrap().center();
    for pressed in [true, false] {
        let mut input = raw_input_sized(size.0, size.1);
        input.events = vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Secondary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let _ = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
    }
    let actions = click_label(&ctx, &mut shell, &mut state, "Notifications");
    assert!(
        actions.contains(&UiAction::OpenChannelNotify(id)),
        "{actions:?}"
    );

    let dialog = ChannelNotifyDialog {
        tab_id,
        channel_id: id,
        channel_name: name,
        joins: "off".to_owned(),
        watch_threshold: 4,
        ..Default::default()
    };
    state.dialog = DialogState::ChannelNotify(dialog.clone());
    // "On" never did more than "Inherit", so it is no choice.
    let _ = click_label(&ctx, &mut shell, &mut state, "Inherit");
    let input = raw_input_sized(1400.0, 900.0);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
    assert!(find_ak_node_rect(&out, "Off").is_some());
    assert!(find_ak_node_rect(&out, "On").is_none());
    let _ = click_label(&ctx, &mut shell, &mut state, "Inherit");
    let _ = click_label(&ctx, &mut shell, &mut state, "Mute channel entirely");
    let actions = click_label(&ctx, &mut shell, &mut state, "Save");
    let saved = ChannelNotifyDialog {
        muted: true,
        ..dialog
    };
    assert!(
        actions.contains(&UiAction::SaveChannelNotify(saved)),
        "{actions:?}"
    );
}

#[test]
fn p16_identity_delete_confirmation_notes_found_and_missing_backup_file() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::new(Theme::from_id(ThemeId::Midnight));
    let mut ws = sample_workspace_state(1);
    let sz = (1280.0, 900.0);

    ws.dialog = DialogState::Settings;
    ws.settings_draft.active_tab = SettingsTab::AccountIdentity;
    ws.settings_draft.identities = vec![
        LocalIdentityItem {
            id: "alpha".to_owned(),
            name: "Alpha".to_owned(),
            unique_id: "UIDALPHA1111".to_owned(),
            active: true,
            exported_at: "2026-12-30T10:00:00Z".to_owned(),
            protection: "dpapi".to_owned(),
            ..Default::default()
        },
        LocalIdentityItem {
            id: "beta".to_owned(),
            name: "Beta".to_owned(),
            unique_id: "UIDBETA2222".to_owned(),
            active: false,
            exported_at: "2026-12-30T11:00:00Z".to_owned(),
            protection: "dpapi".to_owned(),
            ..Default::default()
        },
    ];
    ws.settings_draft.backup_files = vec![noxa_ui::IdentityBackupFile {
        path: r"C:\cfg\identity-backup-UIDALPHA11-20261230-100000Z.noxaid".to_owned(),
        filename: "identity-backup-UIDALPHA11-20261230-100000Z.noxaid".to_owned(),
        modified: "2026-12-30 10:00 UTC".to_owned(),
    }];

    // 1. Alpha has a matching backup file -> shows "Known backup file:" and no missing-file warning.
    ws.settings_draft.confirm_delete_identity_id = Some("alpha".to_owned());
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let (alpha_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    assert!(
        find_ak_node_rect(
            &alpha_out,
            r"Known backup file: C:\cfg\identity-backup-UIDALPHA11-20261230-100000Z.noxaid",
        )
        .is_some(),
        "delete confirmation must show the known backup file path when present"
    );
    assert!(
        find_ak_node_rect(
            &alpha_out,
            "Warning: this identity was exported before, but no matching backup file was found in the local backup folder.",
        )
        .is_none(),
        "missing-backup warning must not appear when a matching backup file is present"
    );

    // 2. Beta was exported before, but its backup file is missing -> must warn clearly.
    ws.settings_draft.confirm_delete_identity_id = Some("beta".to_owned());
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let (beta_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    assert!(
        find_ak_node_rect(
            &beta_out,
            "Warning: this identity was exported before, but no matching backup file was found in the local backup folder.",
        )
        .is_some(),
        "delete confirmation must warn when a backed-up identity's backup file cannot be found"
    );
}

#[test]
fn a_wrong_key_for_this_device_is_a_warning_and_stops_every_comparison() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    state.dialog = DialogState::Settings;
    state.settings_draft.active_tab = SettingsTab::DevicesE2eeTrust;
    let own = LinkedDeviceEntry {
        device_id: "this-device".to_owned(),
        is_current: true,
        ..Default::default()
    };
    state.settings_draft.linked_devices = vec![
        LinkedDeviceEntry {
            device_id: "phone".to_owned(),
            label: "Phone".to_owned(),
            fingerprint: "ABCD-1234".to_owned(),
            ..Default::default()
        },
        own,
    ];
    state.settings_draft.own_device_number = "1111 2222 3333 4444 5555".to_owned();
    let warning = "Warning: the server does not list this device with its real key. Somebody may be trying to read your messages. No device can be confirmed until this is solved. The real number of this device is 1111-2222. Reconnect and open this page again. If the warning stays, do not write private messages on this server and ask its administrator in another way.";
    // A new device compares nothing either: it would show a foreign number.
    for (number, confirmed) in [
        (None, true),
        (None, false),
        (Some("1111-2222".to_owned()), true),
    ] {
        let warned = number.is_some();
        state.settings_draft.linked_devices[1].verified = confirmed;
        state.settings_draft.own_key_warning = number;
        let mut frame = || {
            run_shell_frame(
                &ctx,
                &mut shell,
                &mut state,
                raw_input_sized(1400.0, 900.0),
                0.5,
            )
        };
        let _ = frame();
        let (out, _) = frame();
        assert_eq!(find_ak_node_rect(&out, warning).is_some(), warned);
        let compares = find_ak_node_rect(&out, "Compare number").is_some();
        assert_eq!(compares, confirmed && !warned);
        // Only this device's own number is visible, never one of the list.
        assert!(find_ak_node_rect(&out, "Number of this device").is_some());
        assert!(find_ak_node_rect(&out, "1111 2222 3333 4444\n5555").is_some());
        assert!(find_ak_node_rect(&out, "ABCD-1234").is_none());
    }
}

#[test]
fn history_is_offered_only_to_a_confirmed_device_and_once_at_a_time() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    state.dialog = DialogState::Settings;
    state.settings_draft.active_tab = SettingsTab::DevicesE2eeTrust;
    let device = |id: &str, is_current, verified| LinkedDeviceEntry {
        device_id: id.to_owned(),
        label: id.to_owned(),
        is_current,
        verified,
        ..Default::default()
    };
    let offered = |shell: &mut NoxaUiShell, state: &mut UiState| {
        let input = || raw_input_sized(1400.0, 900.0);
        let _ = run_shell_frame(&ctx, shell, state, input(), 0.5);
        let (out, _) = run_shell_frame(&ctx, shell, state, input(), 0.5);
        find_ak_node_rect(&out, "Copy history").is_some()
    };
    for (own, phone) in [(true, false), (false, true)] {
        state.settings_draft.linked_devices =
            vec![device("desktop", true, own), device("phone", false, phone)];
        assert!(!offered(&mut shell, &mut state));
    }
    state.settings_draft.linked_devices =
        vec![device("desktop", true, true), device("phone", false, true)];
    click_label(&ctx, &mut shell, &mut state, "Copy history");
    let acts = click_label(&ctx, &mut shell, &mut state, "Last 30 days");
    assert!(acts.iter().any(
        |a| matches!(a, UiAction::CopyHistoryToDevice { device_id, days: 30 } if device_id == "phone")
    ));
    state.history_copy = Some(("phone".to_owned(), 1, 3));
    assert!(!offered(&mut shell, &mut state));
    let input = raw_input_sized(1400.0, 900.0);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input, 0.5);
    assert!(find_ak_node_rect(&out, "Copying history… 1/3").is_some());
}

#[test]
fn a_device_is_renamed_in_its_row() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    state.dialog = DialogState::Settings;
    state.settings_draft.active_tab = SettingsTab::DevicesE2eeTrust;
    state.settings_draft.linked_devices = vec![LinkedDeviceEntry {
        device_id: "phone".to_owned(),
        label: "Phone ••••••".to_owned(),
        ..Default::default()
    }];
    let renamed = |acts: &[UiAction]| {
        acts.iter().any(
            |a| matches!(a, UiAction::RenameDevice { device_id, name } if device_id == "phone" && name == "Tablet"),
        )
    };
    // Unchanged, the hidden digits must not become the name.
    click_label(&ctx, &mut shell, &mut state, "Rename");
    let acts = click_label(&ctx, &mut shell, &mut state, "Save name");
    assert!(
        !acts
            .iter()
            .any(|a| matches!(a, UiAction::RenameDevice { .. }))
    );
    assert!(state.settings_draft.device_rename.is_none());

    click_label(&ctx, &mut shell, &mut state, "Rename");
    state.settings_draft.device_rename = Some(("phone".to_owned(), "Tablet".to_owned()));
    let acts = click_label(&ctx, &mut shell, &mut state, "Save name");
    assert!(renamed(&acts));
}

#[test]
fn a_device_listed_with_another_key_can_be_compared_but_never_confirmed() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    state.dialog = DialogState::Settings;
    state.settings_draft.active_tab = SettingsTab::DevicesE2eeTrust;
    let device = |id: &str| LinkedDeviceEntry {
        device_id: id.to_owned(),
        label: id.to_owned(),
        fingerprint: "ABCD-1234".to_owned(),
        ..Default::default()
    };
    state.settings_draft.linked_devices = vec![
        LinkedDeviceEntry {
            is_current: true,
            verified: true,
            ..device("desktop")
        },
        LinkedDeviceEntry {
            warning: Some(DeviceWarning::OtherKey),
            ..device("phone")
        },
    ];
    let size = (1400.0, 900.0);
    let frame = |shell: &mut NoxaUiShell, state: &mut UiState| {
        let _ = run_shell_frame(&ctx, shell, state, raw_input_sized(size.0, size.1), 0.5);
        run_shell_frame(&ctx, shell, state, raw_input_sized(size.0, size.1), 0.5).0
    };
    let out = frame(&mut shell, &mut state);
    let warning = "Warning: the server lists another key for this device than the one your account confirmed. Compare its number first. If it is the same, the device is fine and the server is wrong. Revoke the device only if its number differs.";
    assert!(find_ak_node_rect(&out, warning).is_some());
    // The list can be below the visible part of the page: no click by position.
    let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
    let (compare, _) = nodes
        .iter()
        .find(|(_, node)| node.label() == Some("Compare number"))
        .expect("Compare number");
    let mut press = raw_input_sized(size.0, size.1);
    press.events.push(Event::AccessKitActionRequest(
        egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::Click,
            target_tree: egui::accesskit::TreeId::ROOT,
            target_node: *compare,
            data: None,
        },
    ));
    let _ = run_shell_frame(&ctx, &mut shell, &mut state, press, 0.016);
    let out = frame(&mut shell, &mut state);
    assert!(find_ak_node_rect(&out, "ABCD-1234").is_some());
    assert!(find_ak_node_rect(&out, "Mark Verified").is_none());
}

#[test]
fn sidebar_member_menu_and_settings_privacy_controls_match_rights() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::new(Theme::from_id(ThemeId::Midnight));
    let mut ws = sample_workspace_state(1);
    let sz = (1280.0, 900.0);

    // Ensure non-self ("Bob") and self ("Alice") are both rendered under a voice channel.
    let srv = &mut ws.servers[0];
    let voice_ch_id = srv
        .channels
        .iter()
        .find(|c| c.kind == noxa_ui::ChannelKind::Voice)
        .expect("voice channel")
        .id;
    let other = srv
        .members
        .iter_mut()
        .find(|m| !m.is_self)
        .expect("non-self member");
    other.voice_channel_id = voice_ch_id;
    other.client_id = "c-other".to_owned();
    other.blocked = false;
    let other_uid = other.unique_id.clone();
    let other_nick = other.nickname.clone();

    let self_member = srv
        .members
        .iter_mut()
        .find(|m| m.is_self)
        .expect("self member");
    self_member.voice_channel_id = voice_ch_id;
    self_member.client_id = "c-self".to_owned();
    let self_row_label = format!("{} (you)", self_member.nickname);

    // Target specifically the sidebar member `Role::ListItem` (never an unrelated label).
    let right_click_member = |ctx: &egui::Context,
                              shell: &mut NoxaUiShell,
                              ws: &mut UiState,
                              row_label: &str|
     -> egui::FullOutput {
        let (base_out, _) = run_shell_frame(ctx, shell, ws, raw_input_sized(sz.0, sz.1), 0.016);
        let row_rect = base_out
            .platform_output
            .accesskit_update
            .as_ref()
            .and_then(|ak| {
                ak.nodes.iter().find_map(|(_, node)| {
                    if node.role() == Role::ListItem
                        && node.label() == Some(row_label)
                        && let Some(b) = node.bounds()
                    {
                        Some(Rect::from_min_max(
                            Pos2::new(b.x0 as f32, b.y0 as f32),
                            Pos2::new(b.x1 as f32, b.y1 as f32),
                        ))
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_else(|| panic!("sidebar member list item '{row_label}' missing"));
        let pos = row_rect.center();
        let mut down = raw_input_sized(sz.0, sz.1);
        down.events.push(Event::PointerMoved(pos));
        down.events.push(Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: Modifiers::NONE,
        });
        let _ = run_shell_frame(ctx, shell, ws, down, 0.016);
        let mut up = raw_input_sized(sz.0, sz.1);
        up.events.push(Event::PointerMoved(pos));
        up.events.push(Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: Modifiers::NONE,
        });
        let _ = run_shell_frame(ctx, shell, ws, up, 0.016);
        run_shell_frame(ctx, shell, ws, raw_input_sized(sz.0, sz.1), 0.016).0
    };

    let close_popup_with_escape =
        |ctx: &egui::Context, shell: &mut NoxaUiShell, ws: &mut UiState| {
            let mut esc = raw_input_sized(sz.0, sz.1);
            esc.events.push(Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
            let _ = run_shell_frame(ctx, shell, ws, esc, 0.016);
        };

    let menu = right_click_member(&ctx, &mut shell, &mut ws, &other_nick);
    let call = find_ak_node_rect(&menu, "Start call").unwrap();
    let (_, calls) = click_at(&ctx, &mut shell, &mut ws, call.center(), sz);
    assert!(calls.contains(&UiAction::StartPrivateCall {
        peer_uid: other_uid.clone(),
        video: false
    }));
    let menu = right_click_member(&ctx, &mut shell, &mut ws, &other_nick);
    let add = find_ak_node_rect(&menu, "Add contact").unwrap();
    let (_, contacts) = click_at(&ctx, &mut shell, &mut ws, add.center(), sz);
    assert!(contacts.contains(&UiAction::AddContact(other_uid.clone())));

    // 1. Unknown/default rights: Block, Kick from channel, Kick from server, and Ban are shown.
    let menu_out = right_click_member(&ctx, &mut shell, &mut ws, &other_nick);
    let dm = find_ak_node_rect(&menu_out, "Send private message").unwrap();
    let info = find_ak_node_rect(&menu_out, "Client info").unwrap();
    let voice = find_ak_node_rect(&menu_out, "Mute voice").unwrap();
    let share = find_ak_node_rect(&menu_out, "Reset share volume").unwrap();
    assert!(
        dm.bottom() <= info.top() && info.bottom() < voice.top() && voice.bottom() < share.top()
    );
    assert!(share.right() <= dm.right());
    let (_, audio) = click_at(&ctx, &mut shell, &mut ws, voice.center(), sz);
    assert!(
        audio.contains(&UiAction::Voice(noxa_ui::VoiceAction::SetUserMuted {
            unique_id: other_uid.clone(),
            muted: true,
        })),
        "{audio:?}"
    );
    let (_, reset) = click_at(&ctx, &mut shell, &mut ws, share.center(), sz);
    assert!(
        reset.contains(&UiAction::Voice(noxa_ui::VoiceAction::SetShareVolume {
            unique_id: other_uid.clone(),
            percent: 100,
        })),
        "{reset:?}"
    );
    let block_rect = find_ak_node_rect(&menu_out, "Block").expect("Block item in member menu");
    assert!(find_ak_node_rect(&menu_out, "Kick from channel").is_some());
    assert!(find_ak_node_rect(&menu_out, "Kick from server").is_some());
    assert!(find_ak_node_rect(&menu_out, "Ban").is_some());
    let (_, block_acts) = click_at(&ctx, &mut shell, &mut ws, block_rect.center(), sz);
    assert!(
        block_acts.contains(&UiAction::SetUserBlocked {
            unique_id: other_uid.clone(),
            blocked: true,
        }),
        "clicking Block must emit SetUserBlocked(true): {block_acts:?}"
    );

    let menu_out = right_click_member(&ctx, &mut shell, &mut ws, &other_nick);
    let kick_ch_rect =
        find_ak_node_rect(&menu_out, "Kick from channel").expect("Kick from channel item");
    let (_, kick_ch_acts) = click_at(&ctx, &mut shell, &mut ws, kick_ch_rect.center(), sz);
    assert!(
        kick_ch_acts.contains(&UiAction::KickMemberFromChannel {
            client_id: "c-other".to_owned(),
        }),
        "clicking Kick from channel must emit KickMemberFromChannel: {kick_ch_acts:?}"
    );

    let menu_out = right_click_member(&ctx, &mut shell, &mut ws, &other_nick);
    let ban_rect = find_ak_node_rect(&menu_out, "Ban").expect("Ban item in member menu");
    let last = find_ak_node_rect(&menu_out, "Copy unique ID").unwrap();
    assert!(last.bottom() <= sz.1, "last menu row {last:?}");
    let (_, ban_acts) = click_at(&ctx, &mut shell, &mut ws, ban_rect.center(), sz);
    assert!(
        ban_acts.contains(&UiAction::BanMember {
            client_id: "c-other".to_owned(),
            nickname: other_nick.clone(),
        }),
        "clicking Ban must emit BanMember: {ban_acts:?}"
    );

    let menu_out = right_click_member(&ctx, &mut shell, &mut ws, &other_nick);
    let kick_rect =
        find_ak_node_rect(&menu_out, "Kick from server").expect("Kick from server item");
    let (_, kick_acts) = click_at(&ctx, &mut shell, &mut ws, kick_rect.center(), sz);
    assert!(
        kick_acts.contains(&UiAction::KickMemberFromServer {
            client_id: "c-other".to_owned(),
            nickname: other_nick.clone(),
        }),
        "clicking Kick from server must emit KickMemberFromServer: {kick_acts:?}"
    );

    // 2. Blocked member + denied kick/ban rights: shows Unblock, hides Kick from server & Ban.
    ws.servers[0].moderation_rights = Some(ModerationRights {
        kick: false,
        ban: false,
    });
    for m in &mut ws.servers[0].members {
        if m.unique_id == other_uid {
            m.blocked = true;
        }
    }
    let menu_out = right_click_member(&ctx, &mut shell, &mut ws, &other_nick);
    assert!(find_ak_node_rect(&menu_out, "Block").is_none());
    assert!(find_ak_node_rect(&menu_out, "Kick from server").is_none());
    assert!(find_ak_node_rect(&menu_out, "Ban").is_none());
    let unblock_rect =
        find_ak_node_rect(&menu_out, "Unblock").expect("Unblock item for blocked member");
    let (_, unblock_acts) = click_at(&ctx, &mut shell, &mut ws, unblock_rect.center(), sz);
    assert!(
        unblock_acts.contains(&UiAction::SetUserBlocked {
            unique_id: other_uid.clone(),
            blocked: false,
        }),
        "clicking Unblock must emit SetUserBlocked(false): {unblock_acts:?}"
    );

    // 3. Kick allowed, Ban denied: shows Kick from server, hides Ban.
    ws.servers[0].moderation_rights = Some(ModerationRights {
        kick: true,
        ban: false,
    });
    let menu_out = right_click_member(&ctx, &mut shell, &mut ws, &other_nick);
    assert!(find_ak_node_rect(&menu_out, "Kick from server").is_some());
    assert!(find_ak_node_rect(&menu_out, "Ban").is_none());
    close_popup_with_escape(&ctx, &mut shell, &mut ws);

    // 4. Empty unique_id hides Block/Unblock, and voice_channel_id == 0 (lobby) hides Kick from channel.
    ws.servers[0].channels[0].system_kind = "home".to_owned();
    for m in &mut ws.servers[0].members {
        if m.unique_id == other_uid {
            m.unique_id.clear();
            m.voice_channel_id = 0;
        }
    }
    let lobby_menu = right_click_member(&ctx, &mut shell, &mut ws, &other_nick);
    assert!(
        find_ak_node_rect(&lobby_menu, "Member info").is_some(),
        "lobby member context menu must open"
    );
    assert!(
        find_ak_node_rect(&lobby_menu, "Block").is_none()
            && find_ak_node_rect(&lobby_menu, "Unblock").is_none(),
        "member without unique_id must not offer Block/Unblock"
    );
    assert!(
        find_ak_node_rect(&lobby_menu, "Kick from channel").is_none(),
        "lobby member (voice_channel_id == 0) must not offer Kick from channel"
    );
    close_popup_with_escape(&ctx, &mut shell, &mut ws);

    // 5. Self member context menu opens with Member info + Copy user ID and never offers
    //    Block, Unblock, Kick from channel, Kick from server, or Ban.
    ws.servers[0].moderation_rights = None;
    let self_menu = right_click_member(&ctx, &mut shell, &mut ws, &self_row_label);
    assert!(find_ak_node_rect(&self_menu, "Mute voice").is_none());
    assert!(find_ak_node_rect(&self_menu, "Start call").is_none());
    assert!(
        find_ak_node_rect(&self_menu, "Member info").is_some()
            && find_ak_node_rect(&self_menu, "Copy user ID").is_some(),
        "self member context menu must actually open before asserting forbidden items"
    );
    for forbidden in [
        "Block",
        "Unblock",
        "Kick from channel",
        "Kick from server",
        "Ban",
    ] {
        assert!(
            find_ak_node_rect(&self_menu, forbidden).is_none(),
            "self member menu must not offer '{forbidden}'"
        );
    }
    close_popup_with_escape(&ctx, &mut shell, &mut ws);

    // 6. Settings -> Account & Identity: Blocked people button, count badge, search index,
    //    Hide my presence in the lobby switch, and returning to Settings on BlockedPeople close.
    let find_control_rect = |out: &egui::FullOutput, label: &str| -> Option<Rect> {
        let ak = out.platform_output.accesskit_update.as_ref()?;
        for (_, node) in &ak.nodes {
            if matches!(
                node.role(),
                Role::Switch | Role::CheckBox | Role::Button | Role::RadioButton
            ) && (node.label() == Some(label) || node.value() == Some(label))
                && let Some(b) = node.bounds()
            {
                return Some(Rect::from_min_max(
                    Pos2::new(b.x0 as f32, b.y0 as f32),
                    Pos2::new(b.x1 as f32, b.y1 as f32),
                ));
            }
        }
        None
    };
    ws.dialog = DialogState::Settings;
    ws.settings_draft.active_tab = SettingsTab::AccountIdentity;
    ws.settings_draft.settings.hide_lobby_presence = false;
    ws.settings_draft.settings.blocked_users.clear();
    ws.settings_draft.dirty = false;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let (set_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    assert!(
        find_ak_node_rect(&set_out, "0 blocked").is_none(),
        "blocked count pill must be hidden when blocked_users is empty"
    );
    let hide_rect = find_control_rect(&set_out, "Hide my presence in the lobby")
        .expect("Hide my presence in the lobby toggle");
    let _ = click_at(&ctx, &mut shell, &mut ws, hide_rect.center(), sz);
    assert!(
        ws.settings_draft.settings.hide_lobby_presence,
        "toggling Hide my presence in the lobby must update draft.settings.hide_lobby_presence"
    );
    assert!(ws.settings_draft.dirty);

    ws.settings_draft.settings.blocked_users = vec!["u-1".to_owned(), "u-2".to_owned()];
    let (set_out2, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    assert!(
        find_ak_node_rect(&set_out2, "2 blocked").is_some(),
        "blocked count pill must show active blocked count"
    );
    let blocked_btn =
        find_control_rect(&set_out2, "Blocked people").expect("Blocked people button in Settings");
    let (_, open_blocked_acts) = click_at(&ctx, &mut shell, &mut ws, blocked_btn.center(), sz);
    assert!(
        open_blocked_acts.contains(&UiAction::OpenBlockedPeople),
        "clicking Blocked people in Settings must emit OpenBlockedPeople: {open_blocked_acts:?}"
    );
    assert!(
        ws.blocked_people_return_to_settings,
        "opening Blocked people from Settings must arm return_to_settings"
    );

    // Simulate bridge switching to BlockedPeople, then Escape must restore Settings with unsaved draft intact.
    ws.dialog = DialogState::BlockedPeople;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let mut esc = raw_input_sized(sz.0, sz.1);
    esc.events.push(Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    let (_, esc_acts) = run_shell_frame(&ctx, &mut shell, &mut ws, esc, 0.016);
    assert_eq!(
        ws.dialog,
        DialogState::Settings,
        "closing BlockedPeople opened from Settings via Escape must return to Settings"
    );
    assert!(
        !esc_acts.contains(&UiAction::CloseDialog),
        "returning to Settings must not emit CloseDialog"
    );
    assert!(
        ws.settings_draft.dirty && ws.settings_draft.settings.hide_lobby_presence,
        "unsaved Settings edits must stay intact when returning from BlockedPeople"
    );

    // Also verify modal Close button (X) restores Settings when opened from Settings, and
    // closes to DialogState::None when opened directly outside Settings.
    ws.blocked_people_return_to_settings = true;
    ws.dialog = DialogState::BlockedPeople;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let (bp_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let close_rect =
        find_ak_node_rect(&bp_out, "Close dialog").expect("Blocked people Close dialog button");
    let (_, close_acts) = click_at(&ctx, &mut shell, &mut ws, close_rect.center(), sz);
    assert_eq!(ws.dialog, DialogState::Settings);
    assert!(!close_acts.contains(&UiAction::CloseDialog));

    ws.blocked_people_return_to_settings = false;
    ws.dialog = DialogState::BlockedPeople;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let (bp_out2, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let close_rect2 =
        find_ak_node_rect(&bp_out2, "Close dialog").expect("Blocked people Close dialog button");
    let (_, close_acts2) = click_at(&ctx, &mut shell, &mut ws, close_rect2.center(), sz);
    assert_eq!(ws.dialog, DialogState::None);
    assert!(close_acts2.contains(&UiAction::CloseDialog));

    // Verify Settings search index finds "Blocked people" from another tab and jumps to AccountIdentity.
    ws.dialog = DialogState::Settings;
    ws.settings_draft.active_tab = SettingsTab::Updates;
    ws.settings_draft.search_query = "blocked".to_owned();
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let (search_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let jump_rect = find_ak_node_rect(&search_out, "Blocked people in Account & Identity")
        .expect("Settings search must surface Blocked people jump entry");
    let _ = click_at(&ctx, &mut shell, &mut ws, jump_rect.center(), sz);
    assert_eq!(
        ws.settings_draft.active_tab,
        SettingsTab::AccountIdentity,
        "clicking Blocked people search jump must navigate to AccountIdentity"
    );
}

#[test]
fn channel_dialog_sends_the_form_and_wipes_the_password() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);
    let size = (1400.0, 900.0);
    let mut click = |state: &mut UiState, label: &str| {
        let mut out = None;
        for _ in 0..3 {
            let input = raw_input_sized(size.0, size.1);
            out = Some(run_shell_frame(&ctx, &mut shell, state, input, 0.2).0);
        }
        let button = find_ak_node_rect(&out.unwrap(), label)
            .unwrap_or_else(|| panic!("no control \"{label}\""));
        click_at(&ctx, &mut shell, state, button.center(), size).1
    };

    state.dialog = DialogState::ChannelForm;
    state.channel_form.password = "secret".to_owned();
    let actions = click(&mut state, "Join channel");
    assert!(actions.contains(&UiAction::SubmitChannelForm));

    // Nothing to save before the settings of the channel are known.
    state.channel_form.kind = noxa_ui::ChannelFormKind::Edit;
    let actions = click(&mut state, "Save");
    assert!(!actions.contains(&UiAction::SubmitChannelForm));
    state.channel_form.loaded = true;
    state.channel_form.name = "Lobby".to_owned();
    let actions = click(&mut state, "Save");
    assert!(actions.contains(&UiAction::SubmitChannelForm));

    // Another dialog replaces this one.
    state.dialog = DialogState::About;
    let input = raw_input_sized(size.0, size.1);
    run_shell_frame(&ctx, &mut shell, &mut state, input, 0.2);
    assert!(state.channel_form.password.is_empty());
}

#[test]
fn a_new_webhook_shows_its_address_and_token_to_copy() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);
    let size = (1400.0, 900.0);
    state.dialog = DialogState::Admin;
    state.admin_panel.active_tab = AdminTab::Webhooks;
    state.admin_panel.new_webhook = Some(noxa_ui::NewWebhook {
        id: 3,
        name: "ci".to_owned(),
        token: "the-token".to_owned().into(),
        health_port: 8080,
    });
    for (label, copied) in [("Copy path", "/hooks/3"), ("Copy token", "the-token")] {
        let mut out = None;
        for _ in 0..3 {
            let input = raw_input_sized(size.0, size.1);
            out = Some(run_shell_frame(&ctx, &mut shell, &mut state, input, 0.2).0);
        }
        let button = find_ak_node_rect(&out.unwrap(), label).expect(label);
        let actions = click_at(&ctx, &mut shell, &mut state, button.center(), size).1;
        assert!(actions.contains(&UiAction::CopyText(copied.to_owned())));
    }

    // No second webhook before this token was saved.
    state.admin_panel.new_webhook_name = "next".to_owned();
    let mut click = |state: &mut UiState, label: &str| {
        let mut out = None;
        for _ in 0..3 {
            let input = raw_input_sized(size.0, size.1);
            out = Some(run_shell_frame(&ctx, &mut shell, state, input, 0.2).0);
        }
        let button = find_ak_node_rect(&out.unwrap(), label).expect(label);
        click_at(&ctx, &mut shell, state, button.center(), size).1
    };
    let next = UiAction::CreateWebhook {
        name: "next".to_owned(),
    };
    assert!(!click(&mut state, "Create Webhook").contains(&next));
    click(&mut state, "Token saved");
    assert!(state.admin_panel.new_webhook.is_none());
    assert!(click(&mut state, "Create Webhook").contains(&next));
}

#[test]
fn p16_part3_hotkey_recorder_overlay_safe_zones_and_general_settings() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::new(Theme::from_id(ThemeId::Midnight));
    let mut ws = sample_workspace_state(1);
    let sz = (1280.0, 1280.0);

    let find_topmost_rect = |out: &egui::FullOutput, label: &str| -> Option<Rect> {
        let ak = out.platform_output.accesskit_update.as_ref()?;
        ak.nodes
            .iter()
            .filter_map(|(_, node)| {
                if (node.label() == Some(label) || node.value() == Some(label))
                    && let Some(b) = node.bounds()
                {
                    Some(Rect::from_min_max(
                        Pos2::new(b.x0 as f32, b.y0 as f32),
                        Pos2::new(b.x1 as f32, b.y1 as f32),
                    ))
                } else {
                    None
                }
            })
            .min_by(|a, b| a.top().total_cmp(&b.top()))
    };

    // 1. Hotkey recorder (`INTERFACE-GAPS.md` #164): Record -> Escape cancels WITHOUT closing
    //    Settings, Ctrl+Shift+M captures canonical spec, Backspace clears binding.
    ws.dialog = DialogState::Settings;
    ws.settings_draft.active_tab = SettingsTab::HotkeysPtt;
    ws.settings_draft.settings.hotkey_ptt = "Space".to_owned();
    ws.settings_draft.dirty = false;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let (hk_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let record_rect =
        find_topmost_rect(&hk_out, "Record").expect("Hotkeys tab must render Record button");
    let (_, rec_start_acts) = click_at(&ctx, &mut shell, &mut ws, record_rect.center(), sz);
    assert_eq!(
        ws.settings_draft.recording_hotkey_id.as_deref(),
        Some("hk-ptt"),
        "clicking first Record button must arm hotkey recording for hk-ptt"
    );
    assert!(
        rec_start_acts.contains(&UiAction::SetHotkeyRecording(true)),
        "arming hotkey recording must emit SetHotkeyRecording(true): {rec_start_acts:?}"
    );

    // Pressing Escape cancels recording without closing the Settings modal or changing hotkey_ptt.
    // Global hotkeys stay suspended until the key is released so a still-held PTT key cannot fire.
    let mut esc_in = raw_input_sized(sz.0, sz.1);
    esc_in.events.push(Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    let (_, esc_down_acts) = run_shell_frame(&ctx, &mut shell, &mut ws, esc_in, 0.016);
    assert_eq!(
        ws.dialog,
        DialogState::Settings,
        "Escape during hotkey capture must not close Settings"
    );
    assert!(
        ws.settings_draft.recording_hotkey_id.is_none(),
        "Escape must cancel active hotkey capture"
    );
    assert!(
        !esc_down_acts.contains(&UiAction::SetHotkeyRecording(false)),
        "global hotkeys must stay suspended until the captured key is released: {esc_down_acts:?}"
    );
    // Holding Escape long enough to trigger OS key auto-repeat must NOT close Settings.
    let mut esc_rep = raw_input_sized(sz.0, sz.1);
    esc_rep.events.push(Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: true,
        modifiers: Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, esc_rep, 0.016);
    assert_eq!(
        ws.dialog,
        DialogState::Settings,
        "Escape auto-repeat before key-up must not close Settings"
    );
    let mut esc_up = raw_input_sized(sz.0, sz.1);
    esc_up.events.push(Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: false,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    let (_, esc_up_acts) = run_shell_frame(&ctx, &mut shell, &mut ws, esc_up, 0.016);
    assert!(
        esc_up_acts.contains(&UiAction::SetHotkeyRecording(false)),
        "releasing the key must restore global hotkeys via SetHotkeyRecording(false): {esc_up_acts:?}"
    );
    assert_eq!(ws.settings_draft.settings.hotkey_ptt, "Space");

    // Re-arm recording and press Ctrl+Backspace -> modified Backspace records "Ctrl+Backspace"
    // rather than clearing or getting stuck.
    let (hk_out_mod_bs, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let record_rect_mod_bs =
        find_topmost_rect(&hk_out_mod_bs, "Record").expect("Record button before Ctrl+Backspace");
    let _ = click_at(&ctx, &mut shell, &mut ws, record_rect_mod_bs.center(), sz);
    let mut mod_bs_in = raw_input_sized(sz.0, sz.1);
    mod_bs_in.events.push(Event::Key {
        key: Key::Backspace,
        physical_key: Some(Key::Backspace),
        pressed: true,
        repeat: false,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        },
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, mod_bs_in, 0.016);
    assert_eq!(
        ws.settings_draft.settings.hotkey_ptt, "Ctrl+Backspace",
        "Ctrl+Backspace must record as a valid modified hotkey instead of clearing"
    );
    let mut mod_bs_up = raw_input_sized(sz.0, sz.1);
    mod_bs_up.events.push(Event::Key {
        key: Key::Backspace,
        physical_key: Some(Key::Backspace),
        pressed: false,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, mod_bs_up, 0.016);

    // Re-arm recording and press ArrowUp -> captures "Up" and does NOT switch settings tabs via rail nav.
    let (hk_out_arrow, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let record_rect_arrow =
        find_topmost_rect(&hk_out_arrow, "Record").expect("Record button before ArrowUp");
    let _ = click_at(&ctx, &mut shell, &mut ws, record_rect_arrow.center(), sz);
    let mut arrow_in = raw_input_sized(sz.0, sz.1);
    arrow_in.events.push(Event::Key {
        key: Key::ArrowUp,
        physical_key: Some(Key::ArrowUp),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, arrow_in, 0.016);
    assert_eq!(
        ws.settings_draft.active_tab,
        SettingsTab::HotkeysPtt,
        "ArrowUp while recording must not trigger left-rail tab navigation"
    );
    assert_eq!(
        ws.settings_draft.settings.hotkey_ptt, "Up",
        "ArrowUp must be recordable as Up"
    );

    // Re-arm recording and simulate a QWERTZ Z press (logical Z, physical Y) -> records "Z", not "Y".
    let (hk_out_qwertz, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let record_rect_qwertz =
        find_topmost_rect(&hk_out_qwertz, "Record").expect("Record button before QWERTZ Z");
    let _ = click_at(&ctx, &mut shell, &mut ws, record_rect_qwertz.center(), sz);
    let mut qwertz_in = raw_input_sized(sz.0, sz.1);
    qwertz_in.events.push(Event::Key {
        key: Key::Z,
        physical_key: Some(Key::Y),
        pressed: true,
        repeat: false,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        },
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, qwertz_in, 0.016);
    assert_eq!(
        ws.settings_draft.settings.hotkey_ptt, "Ctrl+Z",
        "QWERTZ logical Z (physical Y) must record logical Ctrl+Z, not physical Ctrl+Y"
    );

    // Re-arm recording and simulate physical punctuation (Semicolon = Ö on DE layout) ->
    // records canonical punctuation and renders friendly hotkey_label ("Key: Ctrl+Ö / ;" on Windows).
    let (hk_out_punct, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let record_rect_punct =
        find_topmost_rect(&hk_out_punct, "Record").expect("Record button before punctuation");
    let _ = click_at(&ctx, &mut shell, &mut ws, record_rect_punct.center(), sz);
    let mut punct_in = raw_input_sized(sz.0, sz.1);
    punct_in.events.push(Event::Key {
        key: Key::Semicolon,
        physical_key: Some(Key::Semicolon),
        pressed: true,
        repeat: false,
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        },
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, punct_in, 0.016);
    if cfg!(target_os = "windows") {
        assert_eq!(ws.settings_draft.settings.hotkey_ptt, "Ctrl+Semicolon");
        let (hk_label_out, _) = run_shell_frame(
            &ctx,
            &mut shell,
            &mut ws,
            raw_input_sized(sz.0, sz.1),
            0.016,
        );
        assert!(
            find_ak_node_rect(&hk_label_out, "Key: Ctrl+Ö / ;").is_some(),
            "canonical punctuation binding must show human-readable hotkey_label"
        );
    }

    // Re-arm recording and click the Settings search input -> focusing a TextEdit must cancel recording.
    let (hk_out_focus, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let record_rect_focus =
        find_topmost_rect(&hk_out_focus, "Record").expect("Record button before search focus");
    let _ = click_at(&ctx, &mut shell, &mut ws, record_rect_focus.center(), sz);
    assert_eq!(
        ws.settings_draft.recording_hotkey_id.as_deref(),
        Some("hk-ptt")
    );
    let search_rect = find_ak_node_rect(&hk_out_focus, "Filter settings")
        .expect("Settings search box must be present");
    let (_, focus_cancel_acts) = click_at(&ctx, &mut shell, &mut ws, search_rect.center(), sz);
    assert!(
        ws.settings_draft.recording_hotkey_id.is_none(),
        "focusing a TextEdit must cancel active hotkey recording"
    );
    assert!(
        focus_cancel_acts.contains(&UiAction::SetHotkeyRecording(false)),
        "canceling recording via TextEdit focus must emit SetHotkeyRecording(false): {focus_cancel_acts:?}"
    );

    // Re-arm recording and lose window focus -> must cancel recording and emit SetHotkeyRecording(false).
    let (hk_out_blur, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let record_rect_blur =
        find_topmost_rect(&hk_out_blur, "Record").expect("Record button before window blur");
    let _ = click_at(&ctx, &mut shell, &mut ws, record_rect_blur.center(), sz);
    assert_eq!(
        ws.settings_draft.recording_hotkey_id.as_deref(),
        Some("hk-ptt")
    );
    let mut blur_in = raw_input_sized(sz.0, sz.1);
    blur_in.focused = false;
    let (_, blur_acts) = run_shell_frame(&ctx, &mut shell, &mut ws, blur_in, 0.016);
    assert!(
        ws.settings_draft.recording_hotkey_id.is_none(),
        "losing window focus must cancel active hotkey recording"
    );
    assert!(
        blur_acts.contains(&UiAction::SetHotkeyRecording(false)),
        "losing window focus must emit SetHotkeyRecording(false): {blur_acts:?}"
    );

    // Re-arm recording and press Ctrl+Shift+M -> captures "Ctrl+Shift+M".
    let (hk_out2, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let record_rect2 = find_topmost_rect(&hk_out2, "Record").expect("Record button after cancel");
    let _ = click_at(&ctx, &mut shell, &mut ws, record_rect2.center(), sz);
    let mut chord_in = raw_input_sized(sz.0, sz.1);
    chord_in.events.push(Event::Key {
        key: Key::M,
        physical_key: Some(Key::M),
        pressed: true,
        repeat: false,
        modifiers: Modifiers {
            ctrl: true,
            shift: true,
            ..Modifiers::NONE
        },
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, chord_in, 0.016);
    assert_eq!(
        ws.settings_draft.settings.hotkey_ptt, "Ctrl+Shift+M",
        "recording Ctrl+Shift+M must write canonical spec into hotkey_ptt"
    );
    assert!(ws.settings_draft.dirty);
    assert!(ws.settings_draft.recording_hotkey_id.is_none());

    // Re-arm recording and press Backspace -> clears binding to "".
    let (hk_out3, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let record_rect3 = find_topmost_rect(&hk_out3, "Record").expect("Record button before clear");
    let _ = click_at(&ctx, &mut shell, &mut ws, record_rect3.center(), sz);
    let mut bs_in = raw_input_sized(sz.0, sz.1);
    bs_in.events.push(Event::Key {
        key: Key::Backspace,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, bs_in, 0.016);
    assert!(
        ws.settings_draft.settings.hotkey_ptt.is_empty(),
        "pressing Backspace during hotkey capture must clear the binding"
    );

    // Clipboard shortcuts (`Event::Copy`, `Event::Cut`, `Event::Paste`) never
    // arrive as `Event::Key` in egui-winit: recorder must disarm with a clear
    // notice and MUST NOT capture the next unrelated key press.
    for (ev_label, ev) in [
        ("Copy", Event::Copy),
        ("Cut", Event::Cut),
        ("Paste", Event::Paste("clip".to_owned())),
    ] {
        let (hk_out_cb, _) = run_shell_frame(
            &ctx,
            &mut shell,
            &mut ws,
            raw_input_sized(sz.0, sz.1),
            0.016,
        );
        let rec_rect = find_topmost_rect(&hk_out_cb, "Record").expect("Record button before clip");
        let _ = click_at(&ctx, &mut shell, &mut ws, rec_rect.center(), sz);
        assert_eq!(
            ws.settings_draft.recording_hotkey_id.as_deref(),
            Some("hk-ptt")
        );
        let mut clip_in = raw_input_sized(sz.0, sz.1);
        clip_in.events.push(ev);
        let _ = run_shell_frame(&ctx, &mut shell, &mut ws, clip_in, 0.016);
        assert!(
            ws.settings_draft.recording_hotkey_id.is_none(),
            "{ev_label} must disarm hotkey recorder"
        );
        let notice = ws
            .settings_draft
            .hotkey_capture_notice
            .as_ref()
            .expect("clipboard shortcut must set inline notice");
        assert_eq!(notice.0, "hk-ptt");
        assert!(
            notice.1.contains("Clipboard shortcuts"),
            "{ev_label} notice must explain clipboard shortcut limitation: {:?}",
            notice.1
        );
        // A following unrelated key press must NOT be captured into hotkey_ptt.
        let mut next_key = raw_input_sized(sz.0, sz.1);
        next_key.events.push(Event::Key {
            key: Key::K,
            physical_key: Some(Key::K),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        let _ = run_shell_frame(&ctx, &mut shell, &mut ws, next_key, 0.016);
        assert!(
            ws.settings_draft.settings.hotkey_ptt.is_empty(),
            "unrelated key after {ev_label} must not be captured into hotkey_ptt"
        );
    }

    // Unsupported egui keys (e.g. BrowserBack / F25) must also disarm the
    // recorder with feedback instead of staying armed and stealing the next key.
    {
        let (hk_out_unsup, _) = run_shell_frame(
            &ctx,
            &mut shell,
            &mut ws,
            raw_input_sized(sz.0, sz.1),
            0.016,
        );
        let rec_rect = find_topmost_rect(&hk_out_unsup, "Record").expect("Record before unsup");
        let _ = click_at(&ctx, &mut shell, &mut ws, rec_rect.center(), sz);
        let mut unsup_in = raw_input_sized(sz.0, sz.1);
        unsup_in.events.push(Event::Key {
            key: Key::BrowserBack,
            physical_key: Some(Key::BrowserBack),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        let _ = run_shell_frame(&ctx, &mut shell, &mut ws, unsup_in, 0.016);
        assert!(
            ws.settings_draft.recording_hotkey_id.is_none(),
            "unsupported key must disarm hotkey recorder"
        );
        assert!(
            ws.settings_draft
                .hotkey_capture_notice
                .as_ref()
                .is_some_and(|(slot, msg)| slot == "hk-ptt" && msg.contains("cannot be captured")),
            "unsupported key must show capture notice: {:?}",
            ws.settings_draft.hotkey_capture_notice
        );
    }

    // With the keyboard read by the bridge, that shortcut counts, whatever egui
    // makes of the keys, and recording lasts until they are released.
    let key_1 = Event::Key {
        key: Key::Num1,
        physical_key: Some(Key::Num1),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    };
    for (spec, event, focused) in [
        ("Numpad1", Some(key_1.clone()), true),
        ("Ctrl+V", Some(Event::Paste("clip".to_owned())), true),
        ("CapsLock", None, true),
        ("Win+E", None, false),
    ] {
        let idle = || raw_input_sized(sz.0, sz.1);
        // The keys of the steps before were never let go.
        let mut all_up = idle();
        all_up.events.push(Event::WindowFocused(false));
        run_shell_frame(&ctx, &mut shell, &mut ws, all_up, 0.016);
        let (out, _) = run_shell_frame(&ctx, &mut shell, &mut ws, idle(), 0.016);
        let record = find_topmost_rect(&out, "Record").expect("Record button");
        ws.settings_draft.native_hotkey_capture = Some(NativeHotkeyCapture::default());
        let _ = click_at(&ctx, &mut shell, &mut ws, record.center(), sz);
        let mut frame = |ws: &mut UiState, events: Vec<Event>, focused: bool| {
            let mut raw = raw_input_sized(sz.0, sz.1);
            raw.events = events;
            raw.focused = focused;
            run_shell_frame(&ctx, &mut shell, ws, raw, 0.016)
        };
        frame(&mut ws, vec![key_1.clone()], true);
        assert!(
            ws.settings_draft.recording_hotkey_id.is_some(),
            "egui's guess does not count"
        );
        ws.settings_draft.native_hotkey_capture = Some(NativeHotkeyCapture {
            pressed: Some(spec.to_owned()),
            held: true,
        });
        frame(&mut ws, event.into_iter().collect(), focused);
        assert_eq!(ws.settings_draft.settings.hotkey_ptt, spec);
        assert!(ws.settings_draft.recording_hotkey_id.is_none());
        assert!(ws.settings_draft.hotkey_capture_notice.is_none());
        let mut key_up = key_1.clone();
        if let Event::Key { pressed, .. } = &mut key_up {
            *pressed = false;
        }
        frame(&mut ws, vec![key_up], focused);
        assert!(
            ws.settings_draft.awaiting_hotkey_release,
            "{spec} is still held"
        );
        ws.settings_draft.native_hotkey_capture = Some(NativeHotkeyCapture::default());
        let (_, actions) = frame(&mut ws, vec![], true);
        assert!(!ws.settings_draft.awaiting_hotkey_release);
        assert!(
            actions.contains(&UiAction::SetHotkeyRecording(false)),
            "{spec}: {actions:?}"
        );
    }
    // Escape and Delete win over a key that follows in the same frame, but
    // Win+Delete is a shortcut: egui does not see the Win key.
    for (key, spec, expected) in [
        (Key::Escape, "F9", "Win+E"),
        (Key::Escape, "Win+Delete", "Win+E"),
        (Key::Delete, "Win+Delete", "Win+Delete"),
        (Key::Delete, "Win+E", ""),
    ] {
        let mut all_up = raw_input_sized(sz.0, sz.1);
        all_up.events.push(Event::WindowFocused(false));
        run_shell_frame(&ctx, &mut shell, &mut ws, all_up, 0.016);
        ws.settings_draft.awaiting_hotkey_release = false;
        ws.settings_draft.recording_hotkey_id = Some("hk-ptt".to_owned());
        ws.settings_draft.native_hotkey_capture = Some(NativeHotkeyCapture {
            pressed: Some(spec.to_owned()),
            held: true,
        });
        let mut raw = raw_input_sized(sz.0, sz.1);
        raw.events.push(Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        run_shell_frame(&ctx, &mut shell, &mut ws, raw, 0.016);
        assert!(ws.settings_draft.recording_hotkey_id.is_none());
        assert_eq!(ws.settings_draft.settings.hotkey_ptt, expected);
    }
    ws.settings_draft.native_hotkey_capture = None;

    // Tab and Shift+Tab must be captured by the recorder even though egui's
    // focus traversal inspects Tab during `begin_pass`.
    for (mods, expected) in [
        (Modifiers::NONE, "Tab"),
        (
            Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
            "Shift+Tab",
        ),
    ] {
        let (hk_out_tab, _) = run_shell_frame(
            &ctx,
            &mut shell,
            &mut ws,
            raw_input_sized(sz.0, sz.1),
            0.016,
        );
        let rec_rect = find_topmost_rect(&hk_out_tab, "Record").expect("Record button before Tab");
        let _ = click_at(&ctx, &mut shell, &mut ws, rec_rect.center(), sz);
        assert_eq!(
            ws.settings_draft.recording_hotkey_id.as_deref(),
            Some("hk-ptt")
        );
        let mut tab_in = raw_input_sized(sz.0, sz.1);
        tab_in.events.push(Event::Key {
            key: Key::Tab,
            physical_key: Some(Key::Tab),
            pressed: true,
            repeat: false,
            modifiers: mods,
        });
        let _ = run_shell_frame(&ctx, &mut shell, &mut ws, tab_in, 0.016);
        assert_eq!(
            ws.settings_draft.settings.hotkey_ptt, expected,
            "recorder must capture {expected} instead of letting focus traversal cancel it"
        );
        assert!(ws.settings_draft.recording_hotkey_id.is_none());
        // Release Tab so the next iteration is a fresh key press (not repeat).
        let mut tab_up = raw_input_sized(sz.0, sz.1);
        tab_up.events.push(Event::Key {
            key: Key::Tab,
            physical_key: Some(Key::Tab),
            pressed: false,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        let _ = run_shell_frame(&ctx, &mut shell, &mut ws, tab_up, 0.016);
    }

    // 2. Gaming Overlay safe zones + swatches + live preview (`INTERFACE-GAPS.md` #248).
    let scroll_settings_pane =
        |ctx: &egui::Context, shell: &mut NoxaUiShell, ws: &mut UiState, dy: f32| {
            let mut move_in = raw_input_sized(sz.0, sz.1);
            move_in
                .events
                .push(Event::PointerMoved(Pos2::new(sz.0 * 0.6, sz.1 * 0.5)));
            let _ = run_shell_frame(ctx, shell, ws, move_in, 0.016);
            let mut wheel = raw_input_sized(sz.0, sz.1);
            wheel.events.push(Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, dy),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: Modifiers::NONE,
            });
            let _ = run_shell_frame(ctx, shell, ws, wheel, 0.016);
            let mut out = run_shell_frame(ctx, shell, ws, raw_input_sized(sz.0, sz.1), 0.016).0;
            for _ in 0..15 {
                out = run_shell_frame(ctx, shell, ws, raw_input_sized(sz.0, sz.1), 0.016).0;
            }
            out
        };
    ws.settings_draft.active_tab = SettingsTab::GamingOverlay;
    ws.settings_draft.settings.gaming_overlay_position = "top-left".to_owned();
    ws.settings_draft.settings.gaming_overlay_game_ui = "shooter".to_owned();
    ws.settings_draft.settings.gaming_overlay_avoid_zones = false;
    ws.settings_draft.settings.gaming_overlay_scale = 80;
    ws.settings_draft.settings.gaming_overlay_only_speaking = true;
    ws.settings_draft.overlay_monitors = vec![
        (
            "mon-1".to_owned(),
            "Display 1 (2560×1440, Primary)".to_owned(),
        ),
        ("mon-2".to_owned(), "Display 2 (1920×1080)".to_owned()),
    ];
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    // Scroll down to "Avoid HUD safe zones" so its toggle is inside the ScrollArea clip.
    let ovl_out = scroll_settings_pane(&ctx, &mut shell, &mut ws, -900.0);
    // Turning on Avoid HUD safe zones must snap top-left out of Shooter's MINIMAP zone.
    let avoid_rect = find_ak_node_rect(&ovl_out, "Avoid game UI zones")
        .expect("Avoid game UI zones toggle must be enabled and present");
    let _ = click_at(&ctx, &mut shell, &mut ws, avoid_rect.center(), sz);
    assert!(ws.settings_draft.settings.gaming_overlay_avoid_zones);
    assert_ne!(
        ws.settings_draft.settings.gaming_overlay_position, "top-left",
        "enabling avoid_zones on Shooter must snap top-left out of MINIMAP zone"
    );
    assert!(
        ws.settings_draft.overlay_placement_notice.is_some(),
        "auto-snap must show an inline placement notice"
    );
    let snapped_pos = ws.settings_draft.settings.gaming_overlay_position.clone();

    // Scroll back to the top for the 3x3 anchor grid and Preview Overlay button.
    let ovl_out2 = scroll_settings_pane(&ctx, &mut shell, &mut ws, 900.0);
    let top_left_rect =
        find_ak_node_rect(&ovl_out2, "Anchor overlay top left").expect("top-left anchor cell");
    let (ovl_after_tl, _) = click_at(&ctx, &mut shell, &mut ws, top_left_rect.center(), sz);
    assert_eq!(
        ws.settings_draft.settings.gaming_overlay_position, snapped_pos,
        "clicking a HUD-blocked anchor must not move the overlay into the zone"
    );

    let preview_rect =
        find_ak_node_rect(&ovl_after_tl, "Preview Overlay").expect("Preview Overlay button");
    let (_, preview_acts) = click_at(&ctx, &mut shell, &mut ws, preview_rect.center(), sz);
    assert!(
        preview_acts
            .iter()
            .any(|a| matches!(a, UiAction::PreviewGamingOverlay(_))),
        "clicking Preview Overlay must emit PreviewGamingOverlay: {preview_acts:?}"
    );

    // Scroll to Own speaker color swatches and click Cyan (#34d9ef).
    let ovl_out3 = scroll_settings_pane(&ctx, &mut shell, &mut ws, -450.0);
    let cyan_rect = find_ak_node_rect(&ovl_out3, "Cyan (#34d9ef)").expect("Cyan own-color swatch");
    let _ = click_at(&ctx, &mut shell, &mut ws, cyan_rect.center(), sz);
    assert_eq!(
        ws.settings_draft.settings.gaming_overlay_self_color,
        "#34d9ef"
    );

    // Disconnected saved monitor must display "(disconnected)" in the selector.
    ws.settings_draft.settings.gaming_overlay_monitor = "mon-old".to_owned();
    let ovl_top_disc = scroll_settings_pane(&ctx, &mut shell, &mut ws, 900.0);
    assert!(
        find_ak_node_rect(&ovl_top_disc, "mon-old (disconnected)").is_some(),
        "disconnected overlay monitor must display with (disconnected) suffix"
    );

    // Clicking Reset Defaults on GamingOverlay must clear stale overlay_placement_notice.
    assert!(ws.settings_draft.overlay_placement_notice.is_some());
    let reset_rect = find_ak_node_rect(&ovl_top_disc, "Reset Defaults")
        .expect("Reset Defaults button on Settings footer");
    let _ = click_at(&ctx, &mut shell, &mut ws, reset_rect.center(), sz);
    assert!(
        ws.settings_draft.overlay_placement_notice.is_none(),
        "Reset Defaults on GamingOverlay must clear stale overlay_placement_notice"
    );

    // Rendering at 200% scale with silent members visible (100% nominal height)
    // at fractional viewport sizes must never panic when clamping badge bounds.
    ws.settings_draft.settings.gaming_overlay_scale = 200;
    ws.settings_draft.settings.gaming_overlay_only_speaking = false;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(1281.0, 801.0),
        0.016,
    );
    ws.settings_draft.settings.gaming_overlay_scale = 80;
    ws.settings_draft.settings.gaming_overlay_only_speaking = true;

    // 3. General settings on Account & Identity (`INTERFACE-GAPS.md` #163):
    //    Start with Windows toggle + non-Windows search filtering + Download folder.
    let find_control_rect = |out: &egui::FullOutput, label: &str| -> Option<Rect> {
        let ak = out.platform_output.accesskit_update.as_ref()?;
        for (_, node) in &ak.nodes {
            if matches!(
                node.role(),
                Role::Switch | Role::CheckBox | Role::Button | Role::RadioButton
            ) && (node.label() == Some(label) || node.value() == Some(label))
                && let Some(b) = node.bounds()
            {
                return Some(Rect::from_min_max(
                    Pos2::new(b.x0 as f32, b.y0 as f32),
                    Pos2::new(b.x1 as f32, b.y1 as f32),
                ));
            }
        }
        None
    };
    ws.settings_draft.active_tab = SettingsTab::AccountIdentity;
    ws.settings_draft.start_with_windows_supported = true;
    ws.settings_draft.start_with_windows = false;
    ws.settings_draft.settings.download_folder = r"D:\Downloads\noXa".to_owned();
    ws.settings_draft.dirty = false;
    ws.settings_draft.save_status = None;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    // Scroll down slightly so "Start with Windows" (Row 6) is comfortably centered
    // inside the 500px ScrollArea viewport across Windows, Linux, and macOS font metrics.
    let acc_out = scroll_settings_pane(&ctx, &mut shell, &mut ws, -220.0);
    let sww_rect =
        find_control_rect(&acc_out, "Start with Windows").expect("Start with Windows toggle");
    let (_, sww_acts) = click_at(&ctx, &mut shell, &mut ws, sww_rect.center(), sz);
    assert!(
        sww_acts.contains(&UiAction::SetStartWithWindows(true)),
        "toggling Start with Windows must emit SetStartWithWindows(true): {sww_acts:?}"
    );
    let browse = find_control_rect(&acc_out, "Browse…").expect("Browse button");
    let (_, browse_acts) = click_at(&ctx, &mut shell, &mut ws, browse.center(), sz);
    assert!(browse_acts.contains(&UiAction::PickDownloadFolder));
    let reset_acc_rect = find_ak_node_rect(&acc_out, "Reset Defaults")
        .expect("Reset Defaults button on Account tab");
    let _ = click_at(&ctx, &mut shell, &mut ws, reset_acc_rect.center(), sz);
    assert_eq!(ws.settings_draft.settings.download_folder, "");

    // On non-Windows hosts (`start_with_windows_supported == false`), Start with Windows must be
    // omitted from both the Account tab and Settings search hits.
    ws.settings_draft.start_with_windows_supported = false;
    ws.settings_draft.search_query = "autostart".to_owned();
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let (non_win_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    assert!(
        find_control_rect(&non_win_out, "Start with Windows").is_none(),
        "Start with Windows toggle must be hidden when unsupported"
    );
    assert!(
        find_ak_node_rect(&non_win_out, "Start with Windows in Account & Identity").is_none(),
        "Start with Windows must be filtered out of Settings search when unsupported"
    );
}

#[test]
fn a_lost_microphone_stays_visible_until_it_works_again() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    state.voice.microphone = noxa_ui::MicrophoneState::Disconnected {
        device: "Headset".to_owned(),
    };
    let retry = UiAction::Voice(noxa_ui::VoiceAction::Retry);
    assert!(click_label(&ctx, &mut shell, &mut state, "Retry").contains(&retry));
    let notice = "Microphone disconnected: Headset. You can still listen.";
    let input = || raw_input_sized(1400.0, 900.0);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input(), 0.5);
    assert!(find_ak_node_rect(&out, notice).is_some());
    let mute = find_ak_node_rect(&out, "Mute microphone").expect("the buttons below still fit");
    assert!(mute.bottom() <= 900.0, "{mute:?}");

    state.voice.microphone = noxa_ui::MicrophoneState::Off;
    let _ = run_shell_frame(&ctx, &mut shell, &mut state, input(), 0.5);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, input(), 0.5);
    assert!(find_ak_node_rect(&out, notice).is_none());
}

#[test]
fn priority_speaking_can_be_switched_in_a_voice_channel_only() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    let set = |active| UiAction::Voice(noxa_ui::VoiceAction::SetPrioritySpeaker(active));
    let mut press = |state: &mut UiState, label: &str| {
        click_label(&ctx, &mut shell, state, "Voice settings");
        click_label(&ctx, &mut shell, state, label)
    };
    state.servers[0].voice_channel_id = 1;
    assert!(press(&mut state, "Become priority speaker").contains(&set(true)));
    for member in &mut state.servers[0].members {
        member.priority_speaker = member.is_self;
    }
    assert!(press(&mut state, "Stop being priority speaker").contains(&set(false)));
    // Out of the channel there is nothing to stop, and nothing to start either.
    state.servers[0].voice_channel_id = 0;
    let actions = press(&mut state, "Become priority speaker");
    assert!(!actions.contains(&set(false)) && !actions.contains(&set(true)));
}

#[test]
fn a_person_can_be_made_quieter_or_silent_for_this_user_only() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    let srv = &mut state.servers[0];
    srv.details_open = true;
    srv.selected_member_uid = Some("u-alice".to_owned());
    for member in &mut srv.members {
        member.is_self = false;
    }
    let actions = click_label(&ctx, &mut shell, &mut state, "Volume of this person");
    let volume = actions.iter().find_map(|action| match action {
        UiAction::Voice(noxa_ui::VoiceAction::SetUserVolume { unique_id, percent }) => {
            Some((unique_id.as_str(), *percent))
        }
        _ => None,
    });
    let (who, percent) = volume.unwrap_or_else(|| panic!("no volume in {actions:?}"));
    assert_eq!(who, "u-alice");
    assert!((0..=200).contains(&percent));
    let mute = UiAction::Voice(noxa_ui::VoiceAction::SetUserMuted {
        unique_id: "u-alice".to_owned(),
        muted: true,
    });
    assert!(click_label(&ctx, &mut shell, &mut state, "Mute for me").contains(&mute));
}

/// Numbers of the sample messages that can be seen, from top to bottom.
fn visible_messages(out: &egui::FullOutput) -> Vec<usize> {
    fn collect(shape: &egui::Shape, clip: Rect, found: &mut Vec<(f32, usize)>) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, clip, found)),
            egui::Shape::Text(text) => {
                let number = text
                    .galley
                    .job
                    .text
                    .strip_prefix("Message #")
                    .and_then(|rest| rest.split_once(": testing"))
                    .and_then(|(n, _)| n.parse().ok());
                if let Some(n) = number
                    && clip.y_range().contains(text.pos.y + 6.0)
                {
                    found.push((text.pos.y, n));
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    for clipped in &out.shapes {
        collect(&clipped.shape, clipped.clip_rect, &mut found);
    }
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    found.into_iter().map(|(_, n)| n).collect()
}

#[test]
fn chat_opens_at_the_newest_message_and_scrolls() {
    let ctx = egui::Context::default();
    let mut shell = NoxaUiShell::default();
    let size = (1280.0, 800.0);
    let mut state = sample_workspace_state(200);
    let mut all = std::mem::take(&mut state.active_server_mut().unwrap().messages);
    for msg in all.iter_mut().skip(1).step_by(3) {
        msg.text.push_str(&"\nmore text".repeat(6));
    }
    let mut last = Vec::new();
    let mut frames = |state: &mut UiState, n: usize, wheel: f32, what: &str| {
        for _ in 0..n {
            let mut raw = raw_input_sized(size.0, size.1);
            raw.events
                .push(Event::PointerMoved(Pos2::new(700.0, 400.0)));
            if wheel != 0.0 {
                raw.events.push(Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: vec2(0.0, wheel),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: Modifiers::NONE,
                });
            }
            let (out, _) = run_shell_frame(&ctx, &mut shell, state, raw, 0.016);
            last = visible_messages(&out);
        }
        println!(
            "{what}: {:?}..{:?} ({})",
            last.first(),
            last.last(),
            last.len()
        );
        last.clone()
    };
    let newest = |seen: &[usize]| seen.last().copied();
    frames(&mut state, 5, 0.0, "empty");
    state.active_server_mut().unwrap().messages = all[..50].to_vec();
    let open = frames(&mut state, 5, 0.0, "history arrived");
    assert_eq!(
        newest(&open),
        Some(49),
        "a chat opens at its newest message"
    );

    let mut before = open;
    for _ in 0..12 {
        frames(&mut state, 1, 3.0, "three notches up");
        let now = frames(&mut state, 20, 0.0, "  settled");
        assert!(
            now[0] <= before[0] && before[0] - now[0] <= 3,
            "{before:?} -> {now:?}"
        );
        before = now;
    }
    assert!(
        before[0] < 40,
        "the wheel must reach older messages: {before:?}"
    );
    let still = frames(&mut state, 30, 0.0, "resting");
    assert_eq!(still, before, "the log must not move by itself");
    state.active_server_mut().unwrap().messages = all[..51].to_vec();
    let still = frames(&mut state, 20, 0.0, "a message arrives");
    assert_eq!(still, before, "a new message must not pull the reader away");

    // Another conversation starts at its end, the first one keeps its place.
    let srv = state.active_server_mut().unwrap();
    srv.active_channel_id = 2;
    srv.messages = all[100..180].to_vec();
    let other = frames(&mut state, 20, 0.0, "another channel");
    assert_eq!(newest(&other), Some(179));
    let srv = state.active_server_mut().unwrap();
    srv.active_channel_id = 1;
    srv.messages = all[..51].to_vec();
    let back = frames(&mut state, 20, 0.0, "back again");
    assert_eq!(back, before);

    // The chat of the whole server is its own conversation; a selected direct
    // message does not change the channel that is on screen.
    let srv = state.active_server_mut().unwrap();
    srv.composer_scope = ComposerScope::Server;
    srv.messages = all[100..180].to_vec();
    let server = frames(&mut state, 20, 0.0, "server chat");
    assert_eq!(newest(&server), Some(179));
    let srv = state.active_server_mut().unwrap();
    srv.composer_scope = ComposerScope::Channel;
    srv.active_dm_id = Some("dm-other".to_owned());
    srv.messages = all[..51].to_vec();
    let back = frames(&mut state, 20, 0.0, "back to the channel");
    assert_eq!(back, before);

    frames(&mut state, 100, 5.0, "to the top");
    assert_eq!(frames(&mut state, 20, 0.0, "  settled").first(), Some(&0));
    frames(&mut state, 150, -5.0, "to the end");
    let end = frames(&mut state, 20, 0.0, "  settled");
    assert_eq!(newest(&end), Some(50));
    state.active_server_mut().unwrap().messages = all[..52].to_vec();
    let end = frames(&mut state, 20, 0.0, "a message arrives at the end");
    assert_eq!(newest(&end), Some(51), "the end follows new messages");
}

#[test]
fn mic_check_ui_controls_loopback_record_play_and_auto_calibrate() {
    use noxa_ui::{MicCheckPhase, VoiceAction};

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let sz = (1280.0, 800.0);
    let mut ws = sample_workspace_state(2);
    ws.dialog = DialogState::Settings;
    ws.settings_draft.active_tab = SettingsTab::AudioVoice;
    ws.settings_draft.settings.vad_threshold = 45.0;
    ws.settings_draft.dirty = false;

    let find_control_rect = |out: &egui::FullOutput, label: &str| -> Option<Rect> {
        let ak = out.platform_output.accesskit_update.as_ref()?;
        for (_, node) in &ak.nodes {
            if matches!(
                node.role(),
                Role::Button | Role::Switch | Role::CheckBox | Role::RadioButton
            ) && (node.label() == Some(label) || node.value() == Some(label))
                && let Some(b) = node.bounds()
            {
                return Some(Rect::from_min_max(
                    Pos2::new(b.x0 as f32, b.y0 as f32),
                    Pos2::new(b.x1 as f32, b.y1 as f32),
                ));
            }
        }
        None
    };

    // Scroll down slightly so the "Test your microphone" section is centered in the viewport.
    let mut move_in = raw_input_sized(sz.0, sz.1);
    move_in
        .events
        .push(Event::PointerMoved(Pos2::new(sz.0 * 0.6, sz.1 * 0.5)));
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, move_in, 0.016);
    let mut wheel = raw_input_sized(sz.0, sz.1);
    wheel.events.push(Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, -240.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: Modifiers::NONE,
    });
    let _ = run_shell_frame(&ctx, &mut shell, &mut ws, wheel, 0.016);
    let mut out = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    )
    .0;
    for _ in 0..12 {
        out = run_shell_frame(
            &ctx,
            &mut shell,
            &mut ws,
            raw_input_sized(sz.0, sz.1),
            0.016,
        )
        .0;
    }

    // 1. Clicking "Test microphone" emits StartMicTest { loopback: false }.
    let test_rect =
        find_control_rect(&out, "Test microphone").expect("Test microphone button must exist");
    let (_, acts) = click_at(&ctx, &mut shell, &mut ws, test_rect.center(), sz);
    assert!(
        acts.contains(&UiAction::Voice(VoiceAction::StartMicTest {
            loopback: false
        })),
        "Test microphone must emit StartMicTest: {acts:?}"
    );

    // 2. While Testing, Loopback toggle is enabled and emits SetMicLoopback(true),
    //    and Stop emits StopMicCheck.
    ws.voice.mic_check.phase = MicCheckPhase::Testing;
    ws.voice.mic_check.device = "USB Mic".to_owned();
    ws.voice.mic_check.level = 0.4;
    ws.voice.mic_check.level_db = -18.5;
    ws.voice.mic_check.quality = "Good".to_owned();
    let (test_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let loop_rect = find_control_rect(&test_out, "Loopback test (hear yourself — use headphones!)")
        .expect("Loopback switch must be rendered");
    let (_, loop_acts) = click_at(&ctx, &mut shell, &mut ws, loop_rect.center(), sz);
    assert!(
        loop_acts.contains(&UiAction::Voice(VoiceAction::SetMicLoopback(true))),
        "toggling loopback during live mic test must emit SetMicLoopback(true): {loop_acts:?}"
    );
    let stop_rect = find_control_rect(&test_out, "Stop").expect("Stop button during mic test");
    let (_, stop_acts) = click_at(&ctx, &mut shell, &mut ws, stop_rect.center(), sz);
    assert!(
        stop_acts.contains(&UiAction::Voice(VoiceAction::StopMicCheck)),
        "Stop button must emit StopMicCheck: {stop_acts:?}"
    );

    // 3. Idle: "Record 5 seconds" emits RecordMicSample; once recorded,
    //    "Listen to recording" emits PlayMicSample.
    ws.voice.mic_check.phase = MicCheckPhase::Idle;
    ws.voice.mic_check.has_recording = false;
    let (idle_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let rec_rect =
        find_control_rect(&idle_out, "Record 5 seconds").expect("Record 5 seconds button");
    let (_, rec_acts) = click_at(&ctx, &mut shell, &mut ws, rec_rect.center(), sz);
    assert!(
        rec_acts.contains(&UiAction::Voice(VoiceAction::RecordMicSample)),
        "Record 5 seconds must emit RecordMicSample: {rec_acts:?}"
    );

    ws.voice.mic_check.has_recording = true;
    let (rec_done_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let play_rect = find_control_rect(&rec_done_out, "Listen to recording").expect("Listen button");
    let (_, play_acts) = click_at(&ctx, &mut shell, &mut ws, play_rect.center(), sz);
    assert!(
        play_acts.contains(&UiAction::Voice(VoiceAction::PlayMicSample)),
        "Listen to recording must emit PlayMicSample: {play_acts:?}"
    );

    // 4. "Auto-calibrate" emits CalibrateMic; once suggested_threshold arrives,
    //    "Use suggested threshold" applies it to settings.vad_threshold and marks dirty.
    let cal_rect = find_control_rect(&rec_done_out, "Auto-calibrate").expect("Auto-calibrate");
    let (_, cal_acts) = click_at(&ctx, &mut shell, &mut ws, cal_rect.center(), sz);
    assert!(
        cal_acts.contains(&UiAction::Voice(VoiceAction::CalibrateMic)),
        "Auto-calibrate must emit CalibrateMic: {cal_acts:?}"
    );

    ws.voice.mic_check.phase = MicCheckPhase::CalibratingSilence;
    ws.voice.mic_check.seconds_left = 4;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    ws.voice.mic_check.phase = MicCheckPhase::CalibratingSpeech;
    ws.voice.mic_check.seconds_left = 3;
    let _ = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );

    ws.voice.mic_check.phase = MicCheckPhase::Idle;
    ws.voice.mic_check.suggested_threshold = Some(18.5);
    let (cal_done_out, _) = run_shell_frame(
        &ctx,
        &mut shell,
        &mut ws,
        raw_input_sized(sz.0, sz.1),
        0.016,
    );
    let apply_rect = find_control_rect(&cal_done_out, "Use suggested threshold")
        .expect("Use suggested threshold button");
    let _ = click_at(&ctx, &mut shell, &mut ws, apply_rect.center(), sz);
    assert!((ws.settings_draft.settings.vad_threshold - 18.5).abs() < 0.01);
    assert!(ws.settings_draft.dirty);
}

#[test]
fn server_info_client_info_and_server_deafen_ui() {
    use noxa_ui::{
        ClientInfoDialogState, ClientVoiceStatsView, ConnectionHistorySample,
        ServerInfoDialogState, ServerOverviewView, ServerTrafficSummaryView, TrafficCountsView,
    };

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut ws = sample_workspace_state(2);
    let sz = (1280.0, 820.0);
    let srv_label = ws.servers[0].label.clone();

    let find_node_rect = |out: &egui::FullOutput, label: &str| -> Option<Rect> {
        let ak = out.platform_output.accesskit_update.as_ref()?;
        let mut found = None;
        for (_, node) in &ak.nodes {
            if (node.label() == Some(label) || node.value() == Some(label))
                && let Some(b) = node.bounds()
            {
                found = Some(Rect::from_min_max(
                    Pos2::new(b.x0 as f32, b.y0 as f32),
                    Pos2::new(b.x1 as f32, b.y1 as f32),
                ));
            }
        }
        found
    };
    let find_button_rect = |out: &egui::FullOutput, label: &str| -> Option<Rect> {
        let ak = out.platform_output.accesskit_update.as_ref()?;
        let mut found = None;
        for (_, node) in &ak.nodes {
            if node.role() == Role::Button
                && (node.label() == Some(label) || node.value() == Some(label))
                && let Some(b) = node.bounds()
            {
                found = Some(Rect::from_min_max(
                    Pos2::new(b.x0 as f32, b.y0 as f32),
                    Pos2::new(b.x1 as f32, b.y1 as f32),
                ));
            }
        }
        found
    };

    let has_painted_text = |out: &egui::FullOutput, needle: &str| -> bool {
        fn walk(shape: &egui::epaint::Shape, needle: &str) -> bool {
            match shape {
                egui::epaint::Shape::Text(t) => t.galley.text().contains(needle),
                egui::epaint::Shape::Vec(v) => v.iter().any(|s| walk(s, needle)),
                _ => false,
            }
        }
        out.shapes.iter().any(|cs| walk(&cs.shape, needle))
    };
    let settle_frame =
        |ctx: &egui::Context, shell: &mut NoxaUiShell, ws: &mut UiState| -> egui::FullOutput {
            let _ = run_shell_frame(ctx, shell, ws, raw_input_sized(sz.0, sz.1), 0.016);
            run_shell_frame(ctx, shell, ws, raw_input_sized(sz.0, sz.1), 0.016).0
        };

    // 1. Clicking the server name in the sidebar header emits OpenServerInfo (#161).
    let out = settle_frame(&ctx, &mut shell, &mut ws);
    let srv_rect = find_node_rect(&out, &srv_label).expect("server header label");
    let (_, srv_acts) = click_at(&ctx, &mut shell, &mut ws, srv_rect.center(), sz);
    assert!(
        srv_acts.contains(&UiAction::OpenServerInfo),
        "clicking server header must emit OpenServerInfo: {srv_acts:?}"
    );

    // 2. Render DialogState::ServerInfo with overview, traffic, and history; Copy & Close work.
    ws.server_info = ServerInfoDialogState {
        tab_id: ws.servers[0].tab_id.clone(),
        addr: "wowcraft.pw:9443".to_owned(),
        loading: false,
        name: "Wowcraft Voice".to_owned(),
        version: "0.7.70".to_owned(),
        platform: "linux/amd64".to_owned(),
        uptime_seconds: Some(3661),
        uptime_observed_unix: 1000,
        now_unix: 1005,
        clients_online: Some(8),
        max_clients: Some(64),
        channels_online: Some(6),
        overview: Some(ServerOverviewView {
            clients: 8,
            latency_ms: Some(21.0),
            latency_samples: 16,
            loss_percent: Some(0.10),
            loss_samples: 16,
            jitter_ms: Some(1.8),
            jitter_samples: 16,
            traffic: Some(ServerTrafficSummaryView {
                since_start: TrafficCountsView {
                    in_bytes: 2048,
                    out_bytes: 4096,
                },
                storage_ok: true,
                ..ServerTrafficSummaryView::default()
            }),
        }),
        self_ping_ms: Some(17),
        self_connected_at: Some(900),
        self_transport: "quic".to_owned(),
        self_control_in_bytes: Some(1024),
        self_control_out_bytes: Some(512),
        history: vec![
            ConnectionHistorySample {
                at_unix: 1003,
                ping_ms: Some(16.0),
                loss_pct: Some(0.0),
            },
            ConnectionHistorySample {
                at_unix: 1005,
                ping_ms: Some(18.0),
                loss_pct: Some(0.2),
            },
        ],
        error: None,
    };
    ws.dialog = DialogState::ServerInfo;
    let si_out = settle_frame(&ctx, &mut shell, &mut ws);
    assert!(has_painted_text(&si_out, "Wowcraft Voice"));
    assert!(has_painted_text(&si_out, "wowcraft.pw:9443"));
    assert!(has_painted_text(&si_out, "1h 1m 6s"));
    assert!(has_painted_text(&si_out, "8 / 64"));
    let copy_rect = find_button_rect(&si_out, "Copy").expect("Copy server address button");
    let (_, copy_acts) = click_at(&ctx, &mut shell, &mut ws, copy_rect.center(), sz);
    assert!(
        copy_acts.contains(&UiAction::CopyText("wowcraft.pw:9443".to_owned())),
        "Copy button must emit CopyText with server address: {copy_acts:?}"
    );
    let close_rect = find_button_rect(&si_out, "Close").expect("ServerInfo Close button");
    let (_, close_acts) = click_at(&ctx, &mut shell, &mut ws, close_rect.center(), sz);
    assert_eq!(ws.dialog, DialogState::None);
    assert!(
        close_acts.contains(&UiAction::CloseDialog),
        "ServerInfo Close must emit CloseDialog: {close_acts:?}"
    );

    // 3. Render DialogState::ClientInfo (#152) with connection stats, voice stats, and note save.
    ws.client_info = ClientInfoDialogState {
        tab_id: ws.servers[0].tab_id.clone(),
        client_id: "cid-peer".to_owned(),
        unique_id: "uid-peer".to_owned(),
        nickname: "PeerOne".to_owned(),
        is_self: false,
        loading: false,
        client_version: "0.7.70".to_owned(),
        connected_at: Some(900),
        idle_seconds: Some(45),
        ping_ms: Some(29),
        ip: String::new(),
        port: 0,
        transport: "quic".to_owned(),
        bytes_in: Some(12_288),
        bytes_out: Some(24_576),
        role_name: "Member".to_owned(),
        role_color_hex: "#55aaee".to_owned(),
        local_note: "Edited note".to_owned(),
        saved_note: String::new(),
        voice_stats: ClientVoiceStatsView {
            is_self: false,
            has_voice: true,
            loss_percent: Some(0.5),
            jitter_ms: Some(2.2),
            jitter_buffer_ms: Some(35.0),
            jitter_buffer_target_ms: Some(30.0),
            concealment_percent: Some(0.12),
            concealment_events: Some(2),
            packets_received: Some(400),
            packets_lost: Some(2),
            bitrate_bps: Some(32_000),
            audio_level_pct: Some(55.0),
            ..ClientVoiceStatsView::default()
        },
        now_unix: 1000,
        error: None,
    };
    ws.dialog = DialogState::ClientInfo;
    let ci_out = settle_frame(&ctx, &mut shell, &mut ws);
    assert!(
        has_painted_text(&ci_out, "Hidden (requires remote address permission)"),
        "empty IP must show permission notice"
    );
    for (loading, error) in [(true, None), (false, Some("no answer".to_owned()))] {
        (ws.client_info.loading, ws.client_info.error) = (loading, error);
        let out = settle_frame(&ctx, &mut shell, &mut ws);
        assert!(!has_painted_text(
            &out,
            "Hidden (requires remote address permission)"
        ));
    }
    (ws.client_info.loading, ws.client_info.error) = (false, None);
    let ci_out = settle_frame(&ctx, &mut shell, &mut ws);
    assert!(has_painted_text(&ci_out, "0.5 %"));
    assert!(has_painted_text(&ci_out, "35 ms avg (target 30 ms)"));
    let save_note_rect = find_button_rect(&ci_out, "Save").expect("Save local note button");
    let (_, note_acts) = click_at(&ctx, &mut shell, &mut ws, save_note_rect.center(), sz);
    assert!(
        note_acts.contains(&UiAction::SaveUserNote {
            unique_id: "uid-peer".to_owned(),
            note: "Edited note".to_owned(),
        }),
        "clicking Save on local note must emit SaveUserNote: {note_acts:?}"
    );
    assert!(
        ws.client_info.saved_note.is_empty(),
        "saved_note must remain unchanged until bridge persistence succeeds so failed saves stay retryable"
    );
    let ci_close = find_button_rect(&ci_out, "Close").expect("ClientInfo Close button");
    let (_, ci_close_acts) = click_at(&ctx, &mut shell, &mut ws, ci_close.center(), sz);
    assert_eq!(ws.dialog, DialogState::None);
    assert!(
        ci_close_acts.contains(&UiAction::CloseDialog),
        "ClientInfo Close must emit CloseDialog: {ci_close_acts:?}"
    );

    // 4. Member inspector (#152 + #160): shows "Server deafened" and fetched member stats
    //    without showing our own latency on another member's card.
    if let Some(peer) = ws.servers[0].members.iter_mut().find(|m| !m.is_self) {
        peer.client_id = "cid-peer".to_owned();
        peer.unique_id = "uid-peer".to_owned();
        peer.server_deafened = true;
        peer.deafened = true;
    }
    ws.servers[0].details_open = true;
    ws.servers[0].selected_member_uid = Some("uid-peer".to_owned());
    ws.inspected_member_info = Some(ws.client_info.clone());
    let det_out = settle_frame(&ctx, &mut shell, &mut ws);
    assert!(
        has_painted_text(&det_out, "Audio: Server deafened"),
        "member inspector must display Server deafened status"
    );
    assert!(
        has_painted_text(&det_out, "Ping: 29 ms"),
        "member inspector must display fetched member ping"
    );
    let conn_btn = find_button_rect(&det_out, "Connection info…")
        .expect("Connection info button in member inspector");
    let (_, conn_acts) = click_at(&ctx, &mut shell, &mut ws, conn_btn.center(), sz);
    assert!(
        conn_acts.iter().any(
            |a| matches!(a, UiAction::OpenClientInfo { client_id, .. } if client_id == "cid-peer")
        ),
        "Connection info button must emit OpenClientInfo: {conn_acts:?}"
    );
}

#[test]
fn the_access_editor_saves_only_what_was_shown() {
    use noxa_ui::{
        AccessAction, AccessCell, AccessPreset, AccessRole, AccessRow, ChannelAccessState,
    };
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);
    let size = (1400.0, 900.0);
    let mut click = |state: &mut UiState, label: &str| {
        let mut out = None;
        for _ in 0..3 {
            let input = raw_input_sized(size.0, size.1);
            out = Some(run_shell_frame(&ctx, &mut shell, state, input, 0.2).0);
        }
        let button = find_ak_node_rect(&out.unwrap(), label)
            .unwrap_or_else(|| panic!("no control \"{label}\""));
        click_at(&ctx, &mut shell, state, button.center(), size).1
    };
    state.dialog = DialogState::ChannelAccess;
    state.channel_access = ChannelAccessState {
        channel_name: "Lobby".to_owned(),
        loaded: true,
        dirty: true,
        roles: vec![AccessRole {
            id: 1,
            name: "Everyone".to_owned(),
            hint: String::new(),
        }],
        rows: vec![AccessRow {
            label: "Voice".to_owned(),
            cells: vec![AccessCell {
                allowed: true,
                custom: false,
                enabled: true,
            }],
        }],
        presets: vec![noxa_ui::AccessChoice {
            value: AccessPreset::Private,
            label: "Private".to_owned(),
            enabled: true,
        }],
        ..Default::default()
    };
    let reset = UiAction::ChannelAccess(AccessAction::ResetAll);
    assert!(!click(&mut state, "Reset rules").contains(&reset));
    state.channel_access.can_reset = true;
    // Shown although there are unsaved changes.
    state.channel_access.kept = Some("Kept: Ash.".to_owned());
    assert!(click(&mut state, "Reset rules").contains(&reset));
    click(&mut state, "Kept: Ash.");
    let save = UiAction::ChannelAccess(AccessAction::Save);
    assert!(!click(&mut state, "Save").contains(&save));
    state.channel_access.reviewed = true;
    assert!(click(&mut state, "Save").contains(&save));

    let toggle = UiAction::ChannelAccess(AccessAction::Toggle { row: 0, role_id: 1 });
    assert!(click(&mut state, "Voice for Everyone").contains(&toggle));
    let preset = UiAction::ChannelAccess(AccessAction::Preset(AccessPreset::Private));
    assert!(click(&mut state, "Private").contains(&preset));
}

#[test]
fn channel_menus_offer_access_only_to_those_who_may_change_it() {
    let size = (1400.0, 900.0);
    for (channel, may_change) in [(0, true), (0, false), (1, true), (1, false)] {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut shell = NoxaUiShell::default();
        let mut state = sample_workspace_state(1);
        state.servers[0].channels[channel].can_manage_access = may_change;
        let name = state.servers[0].channels[channel].name.clone();
        let mut frame = |events: Vec<Event>| {
            let mut input = raw_input_sized(size.0, size.1);
            input.events = events;
            run_shell_frame(&ctx, &mut shell, &mut state, input, 0.2).0
        };
        frame(Vec::new());
        let out = frame(Vec::new());
        let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
        let row = nodes.iter().find_map(|(_, node)| {
            let label = node.label().or(node.value()).unwrap_or_default();
            let bounds = node.bounds().filter(|b| b.x1 < 400.0)?;
            (label.contains(" channel ") && label.contains(&name)).then_some(bounds)
        });
        let row = row.unwrap_or_else(|| panic!("no row for {name}"));
        let pos = Pos2::new(row.x0 as f32 + 40.0, ((row.y0 + row.y1) / 2.0) as f32);
        for pressed in [true, false] {
            frame(vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Secondary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ]);
        }
        let menu = frame(Vec::new());
        assert!(find_ak_node_rect(&menu, "Copy channel ID").is_some());
        let offered = find_ak_node_rect(&menu, "Channel access…").is_some();
        assert_eq!(offered, may_change, "{name}");
    }
}

#[test]
fn the_roles_tab_creates_moves_deletes_and_gives_roles() {
    use egui::accesskit::Role;
    use noxa_ui::{RoleMemberRow, RolesAction};
    let size = (1400.0, 1400.0);
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);
    let mut click = |state: &mut UiState, label: &str| {
        let mut out = None;
        for _ in 0..3 {
            let input = raw_input_sized(size.0, size.1);
            out = Some(run_shell_frame(&ctx, &mut shell, state, input, 0.2).0);
        }
        let out = out.unwrap();
        let tree = out.platform_output.accesskit_update.as_ref().unwrap();
        // The text beside a switch has the same name.
        let control = tree.nodes.iter().find(|(_, node)| {
            let role = node.role();
            node.label() == Some(label) && matches!(role, Role::Button | Role::Switch)
        });
        let control = control.unwrap_or_else(|| panic!("no control \"{label}\""));
        let place = control.1.bounds().unwrap();
        let center = Pos2::new(
            ((place.x0 + place.x1) / 2.0) as f32,
            ((place.y0 + place.y1) / 2.0) as f32,
        );
        click_at(&ctx, &mut shell, state, center, size).1
    };
    let role = |id: &str, name: &str| AdminRoleEntry {
        id: id.to_owned(),
        name: name.to_owned(),
        capabilities: vec![("speak".to_owned(), false), ("ban".to_owned(), false)],
        locked: vec!["ban".to_owned()],
        can_move_up: true,
        ..Default::default()
    };
    state.dialog = DialogState::Admin;
    let panel = &mut state.admin_panel;
    panel.active_tab = AdminTab::Roles;
    panel.roles = vec![role("2", "Helper")];
    panel.role_tools.saved = panel.roles.clone();
    panel.role_tools.new_name = "Team".to_owned();
    panel.role_tools.members = Some(vec![RoleMemberRow {
        user_id: 7,
        unique_id: "anna".to_owned(),
        name: "Anna".to_owned(),
        role_ids: vec![],
        manageable: true,
    }]);
    let sent = |action| vec![UiAction::Roles(action)];
    assert_eq!(click(&mut state, "Create role"), sent(RolesAction::Create));
    let up = RolesAction::Move {
        role_id: 2,
        up: true,
    };
    assert_eq!(click(&mut state, "Move up"), sent(up));
    let give = RolesAction::SetMember {
        unique_id: "anna".to_owned(),
        role_id: 2,
        has: true,
    };
    assert_eq!(click(&mut state, "Helper for Anna"), sent(give));

    // Deleting asks first.
    assert!(click(&mut state, "Delete role…").is_empty());
    assert_eq!(
        click(&mut state, "Delete role"),
        sent(RolesAction::Delete(2))
    );

    // A right that is not ours to give stays as it is.
    click(&mut state, "ban");
    assert!(!state.admin_panel.roles_are_edited());
    click(&mut state, "speak");
    assert!(state.admin_panel.roles_are_edited());
    // An unsaved edit would be lost by a change that loads the roles again.
    assert!(click(&mut state, "Move up").is_empty());
    assert_eq!(click(&mut state, "Discard"), sent(RolesAction::Discard));
}

#[test]
fn a_new_device_is_approved_by_its_number_and_never_by_enter() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(1);
    state.dialog = DialogState::DeviceLink;
    state.device_link.return_to_settings = true;
    let asked = |action| vec![UiAction::DeviceLink(action)];
    let size = (1400.0, 900.0);

    // The typed code stays hidden until the user asks for it.
    state.device_link.step = DeviceLinkStep::Waiting(DeviceLinkOffer {
        code: "ABCD-EFGH".to_owned().into(),
        seconds_left: 90,
        ..Default::default()
    });
    let shown = |state: &mut UiState, shell: &mut NoxaUiShell, label: &str| {
        let _ = run_shell_frame(&ctx, shell, state, raw_input_sized(size.0, size.1), 0.5);
        let (out, _) = run_shell_frame(&ctx, shell, state, raw_input_sized(size.0, size.1), 0.5);
        find_ak_node_rect(&out, label)
    };
    assert!(shown(&mut state, &mut shell, "Expires in 90 s").is_some());
    let not_shared = "Do not do this while you share your screen: who sees the code can use it.";
    assert!(shown(&mut state, &mut shell, not_shared).is_some());
    assert!(shown(&mut state, &mut shell, "ABCD-EFGH").is_none());
    assert!(click_label(&ctx, &mut shell, &mut state, "Show code").is_empty());
    assert!(shown(&mut state, &mut shell, "ABCD-EFGH").is_some());

    // A device asks: the window passes on the number that it shows.
    let number = "11111 22222 33333 44444 55555".to_owned();
    state.device_link.step = DeviceLinkStep::claimed(number.clone());
    let lines = "11111 22222 33333 44444\n55555";
    assert!(shown(&mut state, &mut shell, lines).is_some());
    let approve = asked(DeviceLinkAction::Approve(number));
    // Not at once: a click meant for something else approves nobody.
    assert!(click_label(&ctx, &mut shell, &mut state, "Approve").is_empty());
    let mut later = raw_input_sized(size.0, size.1);
    later.time = Some(ctx.input(|i| i.time) + 1.1);
    let _ = run_shell_frame(&ctx, &mut shell, &mut state, later, 0.5);
    assert_eq!(
        click_label(&ctx, &mut shell, &mut state, "Approve"),
        approve
    );
    assert_eq!(
        click_label(&ctx, &mut shell, &mut state, "Deny"),
        asked(DeviceLinkAction::Deny)
    );

    // Enter approves nobody, even with the button in focus; Space does.
    let button = shown(&mut state, &mut shell, "Approve").expect("Approve");
    let mut press = |state: &mut UiState, key: Key| {
        let mut send = |pressed| {
            let mut raw = raw_input_sized(size.0, size.1);
            raw.events.push(Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
            run_shell_frame(&ctx, &mut shell, state, raw, 0.016).1
        };
        let done = send(true);
        assert!(send(false).is_empty());
        done
    };
    let in_focus = || {
        let id = ctx.memory(|m| m.focused())?;
        Some(ctx.read_response(id)?.rect.center())
    };
    assert!(!in_focus().is_some_and(|at| button.contains(at)));
    assert!(press(&mut state, Key::Enter).is_empty());
    for _ in 0..20 {
        if in_focus().is_some_and(|at| button.contains(at)) {
            break;
        }
        assert!(press(&mut state, Key::Tab).is_empty());
    }
    assert!(in_focus().is_some_and(|at| button.contains(at)));
    assert!(press(&mut state, Key::Enter).is_empty());
    assert_eq!(press(&mut state, Key::Space), approve);

    // Escape closes the window and leads back to where it was opened.
    let _ = press(&mut state, Key::Escape);
    assert_eq!(state.dialog, DialogState::Settings);

    // Without an answer the window says where to look.
    state.dialog = DialogState::DeviceLink;
    state.device_link.step = DeviceLinkStep::Unknown;
    assert!(shown(&mut state, &mut shell, DEVICE_LINK_UNKNOWN).is_some());
}

#[test]
fn stage_tiles_offer_show_and_dismiss_streams() {
    let size = (1400.0, 900.0);
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(3);
    state.servers[0].center_mode = CenterViewMode::Stage;
    state.servers[0].video_tiles.truncate(1);
    let mut frame = |state: &mut UiState| {
        let raw = raw_input_sized(size.0, size.1);
        run_shell_frame(&ctx, &mut shell, state, raw.clone(), 0.016);
        let (out, _) = run_shell_frame(&ctx, &mut shell, state, raw, 0.016);
        let button = |label: &str| find_ak_node_rect(&out, label);
        let found = ["Watch", "Stop watching", "Dismiss", "Try again"].map(button);
        let click = found.iter().flatten().next().map(|rect| rect.center());
        let actions = click.map(|at| click_at(&ctx, &mut shell, state, at, size).1);
        (
            found.map(|rect| rect.is_some()),
            actions.unwrap_or_default(),
        )
    };
    let asks = |actions: &[UiAction], on: bool| {
        actions.iter().any(|a| {
            matches!(a, UiAction::WatchStream { tile_id, watch } if tile_id == "tile-1" && *watch == on)
        })
    };

    let tile = |state: &mut UiState, watch| state.servers[0].video_tiles[0].watch = watch;
    tile(&mut state, StreamWatch::Offered);
    let (buttons, actions) = frame(&mut state);
    assert_eq!(buttons, [true, false, false, false]);
    assert!(asks(&actions, true));

    tile(&mut state, StreamWatch::Watching);
    let picture = noxa_client_video::RgbaFrame {
        seq: 1,
        width: 2,
        height: 2,
        video_width: 2,
        video_height: 2,
        rtp_timestamp: 0,
        rgba: vec![255; 16],
    };
    state.servers[0].video_tiles[0].picture = Some(std::sync::Arc::new(picture));
    let (buttons, actions) = frame(&mut state);
    assert_eq!(buttons, [false, true, false, false]);
    assert!(asks(&actions, false));
    // The size on the display is what gets decoded.
    let shown = state.servers[0].video_tiles[0].shown.expect("it is seen");
    assert!(shown[0] > 300 && shown[1] > 150, "{shown:?}");

    // Behind the chat nobody sees it.
    state.servers[0].center_mode = CenterViewMode::ChannelChat;
    frame(&mut state);
    assert_eq!(state.servers[0].video_tiles[0].shown, None);
    state.servers[0].center_mode = CenterViewMode::Stage;

    tile(&mut state, StreamWatch::Ended);
    let (buttons, actions) = frame(&mut state);
    assert_eq!(buttons, [false, false, true, false]);
    assert!(asks(&actions, false));

    // A private call shows everything; there is nothing to choose.
    tile(&mut state, StreamWatch::Direct);
    assert_eq!(frame(&mut state).0, [false; 4]);
    // Nor about what the user shows.
    tile(&mut state, StreamWatch::Own);
    assert_eq!(frame(&mut state).0, [false; 4]);
}

#[test]
fn the_camera_button_waits_while_the_camera_starts() {
    let size = (1400.0, 900.0);
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(3);
    state.servers[0].center_mode = CenterViewMode::Stage;
    for busy in [false, true] {
        state.servers[0].active_call.as_mut().unwrap().camera_busy = busy;
        let raw = raw_input_sized(size.0, size.1);
        run_shell_frame(&ctx, &mut shell, &mut state, raw.clone(), 0.016);
        let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, raw, 0.016);
        for button in ["Camera On", "Turn camera off"] {
            let at = find_ak_node_rect(&out, button).expect(button).center();
            let (_, actions) = click_at(&ctx, &mut shell, &mut state, at, size);
            let pressed = actions.contains(&UiAction::ToggleCamera);
            assert_eq!(pressed, !busy, "{button}, busy: {busy}");
        }
    }
}

#[test]
fn the_stage_says_what_is_shared_and_lets_it_change() {
    for size in [(960.0, 720.0), (1400.0, 900.0)] {
        check_share_controls(size);
    }
}

fn check_share_controls(size: (f32, f32)) {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(3);
    state.servers[0].center_mode = CenterViewMode::Stage;
    let call = state.servers[0].active_call.as_ref().unwrap();
    assert_eq!(
        call.share.as_ref().unwrap().summary(),
        "1920 × 1080 · 30 FPS · 4.20 Mbit/s · No sound · Watching: 3 (Ann, Bob)"
    );
    let raw = raw_input_sized(size.0, size.1);
    run_shell_frame(&ctx, &mut shell, &mut state, raw.clone(), 0.016);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, raw, 0.016);
    for (button, wanted) in [
        ("Change source or quality", UiAction::ChangeScreenShare),
        ("Stop sharing", UiAction::ToggleScreenShare),
    ] {
        let at = find_ak_node_rect(&out, button).expect(button).center();
        let (_, actions) = click_at(&ctx, &mut shell, &mut state, at, size);
        assert!(actions.contains(&wanted), "{actions:?}");
    }
}

#[test]
fn the_sound_of_a_share_is_muted_for_this_user_only() {
    let size = (1400.0, 900.0);
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(3);
    state.servers[0].center_mode = CenterViewMode::Stage;
    state.servers[0].video_tiles[0].volume = Some(80);
    let raw = raw_input_sized(size.0, size.1);
    run_shell_frame(&ctx, &mut shell, &mut state, raw.clone(), 0.016);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, raw.clone(), 0.016);
    let at = find_ak_node_rect(&out, "Volume of this screen share").expect("the button");
    click_at(&ctx, &mut shell, &mut state, at.center(), size);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, raw, 0.016);
    let at = find_ak_node_rect(&out, "Mute for me").expect("the switch");
    let (_, actions) = click_at(&ctx, &mut shell, &mut state, at.center(), size);
    let wanted = UiAction::Voice(noxa_ui::VoiceAction::SetShareMuted {
        unique_id: "u-alice".to_owned(),
        muted: true,
    });
    assert!(actions.contains(&wanted), "{actions:?}");
}

#[test]
fn the_viewers_list_says_who_is_live_and_who_watches() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(3);
    let srv = &mut state.servers[0];
    srv.center_mode = CenterViewMode::Stage;
    srv.stage_layout = StageLayout::Theater;
    srv.stage_side_tab = noxa_ui::StageSideTab::Viewers;
    srv.members[0].client_id = "a".to_owned();
    srv.members[1].client_id = "b".to_owned();
    srv.video_tiles.truncate(1);
    srv.video_tiles[0].id = "a|screen".to_owned();
    srv.video_tiles[0].viewers = vec!["b".to_owned()];
    let raw = raw_input_sized(1400.0, 900.0);
    run_shell_frame(&ctx, &mut shell, &mut state, raw.clone(), 0.016);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, raw, 0.016);
    find_ak_node_rect(&out, "Viewers (2)").expect("everybody in the channel");
    find_ak_node_rect(&out, "WATCHING").expect("who watches");
}

#[test]
fn the_screen_picker_asks_for_what_was_chosen() {
    use noxa_client::desktop::AudioMode;
    use noxa_client_video::quality::SharePreset;

    let size = (1400.0, 900.0);
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut shell = NoxaUiShell::default();
    let mut state = sample_workspace_state(2);
    state.dialog = DialogState::ScreenSharePicker;
    let call = state.servers[0].active_call.as_mut().unwrap();
    call.screen_sharing = false;
    let picker = &mut state.screen_share_picker;
    picker.sources = vec![noxa_ui::ScreenShareSourceItem {
        id: "monitor:0".to_owned(),
        title: "Screen 1".to_owned(),
        is_display: true,
        width: 1920,
        height: 1080,
        thumbnail_rgba: Some((16, 9, vec![255; 16 * 9 * 4])),
        ..Default::default()
    }];
    picker.selected_source_id = Some("monitor:0".to_owned());
    // A whole screen has no window whose sound could be taken.
    picker.audio = AudioMode::Application;
    picker.quality = SharePreset::Qhd;
    picker.ceiling = 4_000_000;
    let raw = raw_input_sized(size.0, size.1);
    run_shell_frame(&ctx, &mut shell, &mut state, raw.clone(), 0.016);
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, raw.clone(), 0.016);
    let at = find_ak_node_rect(&out, "Select an area").expect("the area");
    click_at(&ctx, &mut shell, &mut state, at.center(), size);
    let region = state.screen_share_picker.region.clone();
    assert!(region.is_some());
    let (out, _) = run_shell_frame(&ctx, &mut shell, &mut state, raw, 0.016);
    let at = find_ak_node_rect(&out, "Share").expect("the button");
    let (_, actions) = click_at(&ctx, &mut shell, &mut state, at.center(), size);
    let wanted = UiAction::StartScreenShare {
        source_id: "monitor:0".to_owned(),
        audio: AudioMode::None,
        quality: SharePreset::Qhd,
        ceiling: 4_000_000,
        region,
    };
    assert!(actions.contains(&wanted), "{actions:?}");
    assert_eq!(state.dialog, DialogState::None);
}
