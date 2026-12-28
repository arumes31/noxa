//! Comprehensive headless verification suite for `noxa-ui`.

use std::collections::BTreeSet;
use std::path::Path;

use egui::{Event, Key, Modifiers, Pos2, RawInput, Rect, ViewportId, accesskit::Role, vec2};
use noxa_client::{Bookmark, RecentServer, Settings, TrustStatus};
use noxa_ui::{
    ANIMATION_FPS, ActiveCallState, AdminRoleEntry, AdminTab, AnimationClock, AttachmentItem,
    AuditLogEntry, BanEntry, ButtonVariant, CenterViewMode, ChannelKind, ChannelTreeItem,
    ChatMessageItem, ConfirmDialogState, ConnectionQuality, DeliveryReceipt, DialogState,
    DmConversationItem, E2eeBadgeState, LinkPreviewCard, LinkPreviewKind, LinkedDeviceEntry,
    MemberEntry, NoxaUiShell, PollItem, PollOptionItem, PresenceStatus, ReactionChip, ReplyPreview,
    RulesPrompt, SOUND_CATALOG, SPEECH_CATALOG_DE, SPEECH_CATALOG_EN, SearchHit, ServerTabState,
    SettingsTab, SoundCategory, SpeakingRingState, SpeechLocale, StageLayout, StreamQuality, Theme,
    ThemeId, ToastSlideAnim, ToastTone, TofuPrompt, UiAction, UiState, UpdateCountdownAnim,
    UpdaterPhase, VideoTileKind, VideoTileState, VoiceDiagnosticsSummary, WebhookEntry,
    alternate_ease_in_out, build_font_definitions, button, find_sound_cue, find_speech_cue,
    format_stream_stats, icon_button, parse_hex_color, server_initial,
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
            id: i as u64 + 1,
            author_uid: if i % 2 == 0 { "u-alice" } else { "u-bob" }.to_owned(),
            author_name: if i % 2 == 0 { "Alice" } else { "Bob" }.to_owned(),
            author_initials: if i % 2 == 0 { "A" } else { "B" }.to_owned(),
            author_color_hex: if i % 2 == 0 { "#34d9ef" } else { "#f2c078" }.to_owned(),
            timestamp: "14:22".to_owned(),
            text: format!("Message #{i}: testing virtualized cross-message text selection."),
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
            }),
            link_preview: (i == 0).then(|| LinkPreviewCard {
                kind: LinkPreviewKind::YouTube,
                provider_label: "▶ YouTube".to_owned(),
                title: "noXa Native UI Walkthrough".to_owned(),
                author: "noXa Dev".to_owned(),
                description: "Pure-Rust egui desktop shell overview".to_owned(),
                site: "youtube.com".to_owned(),
                url: "https://youtube.com/watch?v=example".to_owned(),
                image_blocked: false,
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
        }],
        active_call: Some(ActiveCallState {
            call_id: "call-1".to_owned(),
            label: "Lobby Voice".to_owned(),
            is_private_call: false,
            incoming_ringing: false,
            duration_secs: 420,
            mic_muted: false,
            deafened: false,
            ptt_mode: true,
            ptt_active: false,
            camera_on: true,
            screen_sharing: true,
            low_bandwidth: false,
            recording_active: true,
            safety_number: Some("12345 67890 54321".to_owned()),
            e2ee_verified: false,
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

    // Toast slide animation
    let entering = ToastSlideAnim::evaluate(0.125, 4.0, false, false);
    assert!(!entering.finished && entering.opacity > 0.0 && entering.offset_x > 0.0);
    let reduced_toast = ToastSlideAnim::evaluate(0.05, 4.0, false, true);
    assert_eq!(reduced_toast.opacity, 1.0);
    assert_eq!(reduced_toast.offset_x, 0.0);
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
    state.login.passkey_prompt = Some("Touch your security key...".to_owned());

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
        message_id: 1,
        channel_id: 1,
        channel_name: "Lobby".to_owned(),
        author_name: "Alice".to_owned(),
        timestamp: "14:22".to_owned(),
        snippet: "architecture.pdf".to_owned(),
        has_attachment: true,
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
            let ir = icon_button(ui, &theme, "×", "Close item", false, false);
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
                let r = icon_button(ui, &theme, "×", "Close item", false, false);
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
                let _ = icon_button(ui, &theme, "×", "Close item", false, false);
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
