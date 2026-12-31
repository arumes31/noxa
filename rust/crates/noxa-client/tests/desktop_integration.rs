//! Comprehensive integration tests for Phase 7 Wave 7D-2b (`noxa_client::desktop`).
//!
//! Covers all 5 ported desktop subsystems:
//! 1. System integration, MOTW, opacity, CPU, display-capture power, priority
//!    boost, single-instance locking, folder validation, and headless startup.
//! 2. Hotkeys, profile merging, legacy DE/EN char scanning, Windows VK/chord
//!    resolution, and generation-fenced PTT state transitions.
//! 3. System tray state machine, analytic SDF icon rasterizer, ICO packer/reader,
//!    lazy cache, tray controller, taskbar overlay queue, balloons, WinToast,
//!    and Action Center toast XML escaping/activation routing.
//! 4. Gaming overlay snapshot normalization, priority row selection, placement,
//!    presence/fade/auto-hide timing, FNV-1a phase, contour extraction, and
//!    static + animated RGBA/BGRA rendering.
//! 5. Native capture core (audio framing/plan, encoder ranking & multi-slice
//!    rejection, Studio scene clamping/placement/fade/BGRA, pipeline crop/size/
//!    flight/debounce/ring slots), sender trace, native share diagnostics/stall
//!    watchdog/overlays/keyring/sessions, and private-call screen-share fanout.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use image::{ImageFormat, Rgba, RgbaImage};
use noxa_client::desktop::*;
use noxa_client::settings::{HotkeyProfile, Settings};
use noxa_netproto::{IceCandidate, IceServer, MediaLimits};

fn temp_dir(label: &str) -> PathBuf {
    let mut rnd = [0u8; 8];
    let _ = getrandom::fill(&mut rnd);
    let dir = std::env::temp_dir().join(format!("noxa-w7d2b-{label}-{}", hex::encode(rnd)));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn sample_png_bytes(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut img = RgbaImage::new(w, h);
    for p in img.pixels_mut() {
        *p = Rgba(rgba);
    }
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, ImageFormat::Png)
        .expect("encode png");
    buf.into_inner()
}

// ===========================================================================
// 1. Desktop Integration, System, MOTW, Power, Priority Boost & Startup
// ===========================================================================

#[test]
fn desktop_launch_args_deep_links_and_single_instance_policy() {
    let args = vec![
        "--minimized".to_string(),
        "noxa://invite/abc123?foo=bar".to_string(),
    ];
    let state = capture_launch(&args, false, false, |_| None);
    // Deep link wins over --minimized so the user sees confirmation UI.
    assert!(!state.launch_hidden);
    assert_eq!(state.launch_deep_link, "noxa://invite/abc123?foo=bar");
    assert!(state.single_instance_enabled);
    assert!(!state.single_instance_adopt);

    // Pure --minimized launch hides window.
    let min_only = capture_launch(&["--minimized".to_string()], false, false, |_| None);
    assert!(min_only.launch_hidden);
    assert!(min_only.launch_deep_link.is_empty());

    // Updater env vars disable immediate single-instance lock & enable adoption.
    for env_key in [
        UPDATE_HANDOVER_ENV,
        UPDATE_READY_ADDRESS_ENV,
        UPDATE_READY_NONCE_ENV,
        UPDATE_RECONNECT_ENV,
        UPDATE_WINDOW_ENV,
    ] {
        let s = capture_launch(&[], false, false, |k| {
            (k == env_key).then(|| "1".to_string())
        });
        assert!(!s.single_instance_enabled, "env {env_key} must exempt lock");
        assert!(s.single_instance_adopt);
    }

    // Deep-link validation rejects quotes, backslashes, spaces, control chars, oversize.
    assert_eq!(deep_link_arg("NOXA://join/room"), "NOXA://join/room");
    assert!(deep_link_arg("noxa://").is_empty());
    assert!(deep_link_arg("https://example.com").is_empty());
    assert!(deep_link_arg("noxa://bad\"quote").is_empty());
    assert!(deep_link_arg("noxa://bad\\slash").is_empty());
    assert!(deep_link_arg("noxa://bad space").is_empty());
    let too_long = format!("noxa://{}", "a".repeat(DEEP_LINK_MAX_LENGTH));
    assert!(deep_link_arg(&too_long).is_empty());

    assert_eq!(
        autostart_command(r"C:\Apps\noXa.exe"),
        r#""C:\Apps\noXa.exe" --minimized"#
    );
    assert_eq!(
        protocol_command(r"C:\Apps\noXa.exe"),
        r#""C:\Apps\noXa.exe" "%1""#
    );
    assert_eq!(protocol_registry_entries(r"C:\Apps\noXa.exe").len(), 3);
}

#[test]
fn desktop_deep_link_inbox_and_second_instance_copy_and_file_lock() {
    let inbox = DeepLinkInbox::new();
    let emitted = Arc::new(Mutex::new(Vec::new()));
    let e1 = Arc::clone(&emitted);
    inbox.deliver("noxa://first", |ev, link| {
        e1.lock().unwrap().push((ev.to_string(), link.to_string()));
    });
    inbox.deliver("noxa://second", |ev, link| {
        e1.lock().unwrap().push((ev.to_string(), link.to_string()));
    });
    assert!(emitted.lock().unwrap().is_empty());
    assert_eq!(inbox.take(), "noxa://second");
    assert_eq!(inbox.take(), "");

    let e2 = Arc::clone(&emitted);
    inbox.deliver("noxa://third", |ev, link| {
        e2.lock().unwrap().push((ev.to_string(), link.to_string()));
    });
    assert_eq!(
        *emitted.lock().unwrap(),
        vec![(DEEP_LINK_EVENT.to_string(), "noxa://third".to_string())]
    );

    // WM_COPYDATA UTF-16 JSON parsing.
    let json = r#"{"Args":["noXa.exe","noxa://room"],"WorkingDirectory":"C:\\"}"#;
    let mut utf16: Vec<u16> = json.encode_utf16().collect();
    utf16.push(0);
    utf16.extend_from_slice(&[0x41, 0x42]); // trailing garbage after NUL ignored
    let parsed = parse_second_instance_copy(SINGLE_INSTANCE_COPY_KIND, &utf16)
        .expect("parse valid second instance copy");
    assert_eq!(parsed.args, vec!["noXa.exe", "noxa://room"]);
    assert_eq!(parsed.working_directory, r"C:\");
    assert!(parse_second_instance_copy(999, &utf16).is_none());
    let oversized = vec![b' ' as u16; SINGLE_INSTANCE_COPY_MAX + 1];
    assert!(parse_second_instance_copy(SINGLE_INSTANCE_COPY_KIND, &oversized).is_none());

    // File single-instance lock exclusivity & release.
    let dir = temp_dir("single-instance");
    let lock_path = dir.join("instance.lock");
    let first = FileSingleInstanceLock::try_acquire(&lock_path)
        .expect("acquire 1")
        .expect("lock acquired");
    assert!(
        FileSingleInstanceLock::try_acquire(&lock_path)
            .expect("acquire 2")
            .is_none(),
        "second concurrent lock must block"
    );
    drop(first);
    let reacquired = FileSingleInstanceLock::try_acquire(&lock_path)
        .expect("reacquire")
        .expect("reacquired after drop");
    drop(reacquired);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn desktop_windows_lifecycle_starts_and_quits_tray_cleanly() {
    let tray_started = Arc::new(AtomicBool::new(false));
    let tray_quit = Arc::new(AtomicBool::new(false));
    let (quit_tx, quit_rx) = std::sync::mpsc::channel::<()>();

    let ts = Arc::clone(&tray_started);
    let tq = Arc::clone(&tray_quit);
    run_windows_desktop(
        |start_tray| {
            start_tray();
            start_tray(); // idempotent
        },
        move |ready| {
            ts.store(true, Ordering::SeqCst);
            ready();
            let _ = quit_rx.recv();
        },
        move || {
            tq.store(true, Ordering::SeqCst);
            let _ = quit_tx.send(());
        },
    );
    assert!(tray_started.load(Ordering::SeqCst));
    assert!(tray_quit.load(Ordering::SeqCst));

    // Secondary forwarded instance that exits without calling start_tray never quits tray.
    let never_quit = Arc::new(AtomicBool::new(false));
    let nq = Arc::clone(&never_quit);
    run_windows_desktop(
        |_start_tray| {},
        |_ready| panic!("tray must not start"),
        move || nq.store(true, Ordering::SeqCst),
    );
    assert!(!never_quit.load(Ordering::SeqCst));
}

#[test]
fn system_cpu_opacity_window_select_motw_and_open_folder() {
    struct MockCpu(Mutex<Vec<SystemTimes>>);
    impl CpuTimeBackend for MockCpu {
        fn system_times(&self) -> Option<SystemTimes> {
            let mut g = self.0.lock().unwrap();
            if g.is_empty() {
                None
            } else {
                Some(g.remove(0))
            }
        }
    }
    let sampler = CpuSampler::new(Arc::new(MockCpu(Mutex::new(vec![
        SystemTimes {
            idle: 100,
            kernel: 200,
            user: 100,
        },
        SystemTimes {
            idle: 125,
            kernel: 250,
            user: 150,
        }, // total delta = 100, idle delta = 25 => 75%
    ]))));
    assert_eq!(sampler.sample_percent(), -1.0);
    assert!((sampler.sample_percent() - 75.0).abs() < 1e-6);
    assert_eq!(sampler.sample_percent(), -1.0);
    assert_eq!(filetime_value(1, 2), (1u64 << 32) | 2);

    // Opacity clamping & alpha mapping.
    assert_eq!(normalize_window_opacity(0), 100);
    assert_eq!(normalize_window_opacity(150), 100);
    assert_eq!(normalize_window_opacity(5), OPACITY_FLOOR);
    assert_eq!(normalize_window_opacity(50), 50);
    assert_eq!(opacity_to_alpha(100), 255);
    assert_eq!(opacity_to_alpha(20), 51);

    // Window lookup excludes overlay and respects visibility/class.
    let windows = vec![
        WindowCandidate {
            hwnd: 1,
            pid: 42,
            class_name: "NoXaGamingOverlay".to_string(),
            visible: true,
            is_gaming_overlay: true,
        },
        WindowCandidate {
            hwnd: 2,
            pid: 42,
            class_name: WAILS_WINDOW_CLASS.to_string(),
            visible: false,
            is_gaming_overlay: false,
        },
        WindowCandidate {
            hwnd: 3,
            pid: 42,
            class_name: "Dialog".to_string(),
            visible: true,
            is_gaming_overlay: false,
        },
    ];
    assert_eq!(
        select_window_for_process(&windows, 42, None, false),
        Some(3)
    );
    assert_eq!(
        select_window_for_process(&windows, 42, Some(WAILS_WINDOW_CLASS), true),
        Some(2)
    );
    assert_eq!(
        select_window_for_process(&windows, 42, Some(WAILS_WINDOW_CLASS), false),
        None
    );

    // MOTW path validation & writer.
    struct MockMotw(Mutex<Vec<(PathBuf, String)>>);
    impl MotwBackend for MockMotw {
        fn write_zone_identifier(&self, ads_path: &Path, content: &str) -> std::io::Result<()> {
            self.0
                .lock()
                .unwrap()
                .push((ads_path.to_path_buf(), content.to_string()));
            Ok(())
        }
    }
    let motw = MockMotw(Mutex::new(Vec::new()));
    mark_downloaded_with(Path::new(r"C:\Users\alice\Downloads\file.zip"), &motw)
        .expect("valid windows path");
    assert_eq!(
        *motw.0.lock().unwrap(),
        vec![(
            PathBuf::from(r"C:\Users\alice\Downloads\file.zip:Zone.Identifier"),
            ZONE_IDENTIFIER.to_string()
        )]
    );
    assert_eq!(
        validate_motw_target_path(Path::new(r"\\?\C:\Downloads\file.exe")),
        Ok(PathBuf::from(r"\\?\C:\Downloads\file.exe:Zone.Identifier"))
    );
    assert_eq!(
        validate_motw_target_path(Path::new("")),
        Err(MotwPathError::Empty)
    );
    assert_eq!(
        validate_motw_target_path(Path::new("a\0b")),
        Err(MotwPathError::ContainsNul)
    );
    assert_eq!(
        validate_motw_target_path(Path::new("../escape.exe")),
        Err(MotwPathError::RelativeTraversal)
    );
    assert_eq!(
        validate_motw_target_path(Path::new(r"C:\dir\..\escape.exe")),
        Err(MotwPathError::RelativeTraversal)
    );
    assert_eq!(
        validate_motw_target_path(Path::new("C:relative.exe")),
        Err(MotwPathError::DriveRelative)
    );
    assert_eq!(
        validate_motw_target_path(Path::new(r"\\?\C:relative.exe")),
        Err(MotwPathError::DriveRelative)
    );
    assert_eq!(
        validate_motw_target_path(Path::new(r"C:\dir\file.txt:evil")),
        Err(MotwPathError::ContainsStreamColon)
    );
    assert_eq!(
        validate_motw_target_path(Path::new(r"\\?\C:\dir\file.txt:evil")),
        Err(MotwPathError::ContainsStreamColon)
    );
    assert_eq!(
        validate_motw_target_path(Path::new("/tmp/folder/")),
        Err(MotwPathError::MissingFileName)
    );

    // Folder validation rejects files and accepts directories.
    let dir = temp_dir("open-folder");
    let file_path = dir.join("note.txt");
    std::fs::write(&file_path, b"hi").unwrap();
    assert!(validate_local_folder(&dir).is_ok());
    assert_eq!(
        validate_local_folder(&file_path).unwrap_err(),
        "download folder is no longer a directory"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn system_display_capture_power_and_priority_boost() {
    struct MockPowerBackend {
        tracker: PowerTransitionTracker,
        created: AtomicUsize,
        closed: AtomicUsize,
        sets: Mutex<Vec<u32>>,
        clears: Mutex<Vec<u32>>,
    }
    impl DisplayCapturePowerBackend for MockPowerBackend {
        fn create(&self) -> Result<usize, String> {
            Ok(self.created.fetch_add(1, Ordering::SeqCst) + 1)
        }
        fn set(&self, _h: usize, kind: u32) -> Result<(), String> {
            self.sets.lock().unwrap().push(kind);
            Ok(())
        }
        fn clear(&self, _h: usize, kind: u32) -> Result<(), String> {
            self.clears.lock().unwrap().push(kind);
            Ok(())
        }
        fn close(&self, _h: usize) -> Result<(), String> {
            self.closed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn state(&self) -> Result<(u64, bool), String> {
            Ok(self.tracker.snapshot())
        }
        fn shutdown(&self) -> Result<(), String> {
            Ok(())
        }
    }

    let now = Arc::new(Mutex::new(Instant::now()));
    let boost_events = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(MockPowerBackend {
        tracker: PowerTransitionTracker::new(),
        created: AtomicUsize::new(0),
        closed: AtomicUsize::new(0),
        sets: Mutex::new(Vec::new()),
        clears: Mutex::new(Vec::new()),
    });

    let now_c = Arc::clone(&now);
    let be_c = Arc::clone(&boost_events);
    let mgr = DisplayCapturePower::with_hooks(
        Arc::clone(&backend) as Arc<dyn DisplayCapturePowerBackend>,
        Arc::new(move || *now_c.lock().unwrap()),
        Some(Arc::new(move |on| be_c.lock().unwrap().push(on))),
    );

    let l1 = mgr.acquire().expect("lease 1");
    let l2 = mgr.acquire().expect("lease 2");
    assert_eq!(mgr.active_lease_count(), 2);
    assert_eq!(backend.created.load(Ordering::SeqCst), 1);
    assert_eq!(
        *backend.sets.lock().unwrap(),
        vec![
            DISPLAY_CAPTURE_SYSTEM_REQUIRED,
            DISPLAY_CAPTURE_DISPLAY_REQUIRED
        ]
    );

    // Suspend invalidates all leases and blocks until interactive resume.
    backend.tracker.record_event(PBT_APMSUSPEND);
    assert!(mgr.refresh(&l1).is_err());
    assert_eq!(mgr.active_lease_count(), 0);
    assert_eq!(backend.closed.load(Ordering::SeqCst), 1);

    // Automatic resume stays blocked; interactive resume unblocks.
    backend.tracker.record_event(PBT_APMRESUMEAUTOMATIC);
    assert!(mgr.acquire().is_err());
    backend.tracker.record_event(PBT_APMRESUMESUSPEND);
    let l3 = mgr.acquire().expect("lease after interactive resume");
    assert_eq!(mgr.active_lease_count(), 1);

    // Expiration sweeps stale leases and releases OS handle.
    *now.lock().unwrap() += DISPLAY_CAPTURE_LEASE_TTL + Duration::from_secs(1);
    mgr.sweep_expired().expect("sweep");
    assert_eq!(mgr.active_lease_count(), 0);
    assert!(mgr.refresh(&l3).is_err());
    let _ = l2;
    mgr.shutdown().expect("shutdown");
    assert!(mgr.acquire().is_err());

    // Priority boost refcounting and non-lowering calculation.
    assert_eq!(
        compute_boosted_priorities(PRIORITY_NORMAL_CLASS, 1),
        (PRIORITY_ABOVE_NORMAL_CLASS, GPU_PRIORITY_HIGH)
    );
    assert_eq!(
        compute_boosted_priorities(0x0000_0080, GPU_PRIORITY_UNTOUCHED),
        (0x0000_0080, GPU_PRIORITY_UNTOUCHED)
    );

    struct FailBoost(Mutex<Vec<bool>>);
    impl PriorityBoostBackend for FailBoost {
        fn apply(&self, on: bool) -> Result<(), String> {
            self.0.lock().unwrap().push(on);
            Err("denied".to_string())
        }
    }
    let fb = Arc::new(FailBoost(Mutex::new(Vec::new())));
    let boost = CaptureBoost::new(Arc::clone(&fb) as Arc<dyn PriorityBoostBackend>);
    boost.set("capture", true);
    boost.set("studio", true);
    assert!(boost.active());
    boost.set("capture", false);
    assert!(boost.active());
    boost.set("studio", false);
    assert!(!boost.active());
    assert_eq!(boost.logged_error_count(), 1); // deduplicated
    assert_eq!(*fb.0.lock().unwrap(), vec![true, true, true, false]);
}

#[test]
fn startup_bootstrap_modes_and_window_options() {
    assert!(matches!(
        detect_startup_mode(&[UPDATE_SUPERVISOR_ARGUMENT]),
        StartupMode::UpdateSupervisor { .. }
    ));
    assert_eq!(
        detect_startup_mode(&["--update-supervisor"]),
        StartupMode::Normal
    );
    assert_eq!(
        detect_startup_mode(&[UPDATE_SUPERVISOR_ARGUMENT, "--extra"]),
        StartupMode::Normal
    );
    let dir = temp_dir("startup");
    let plan = prepare_startup(
        StartupRequest {
            args: vec!["--minimized".to_string()],
            config_root: Some(dir.clone()),
            started_after_update: false,
            incoming_handover: false,
            update_startup_pending: false,
            is_windows: true,
        },
        |_| None,
    )
    .expect("prepare startup");
    assert_eq!(plan.mode, StartupMode::Normal);
    assert!(plan.window.frameless);
    assert!(plan.window.start_hidden);
    assert_eq!(
        plan.window.single_instance_id.as_deref(),
        Some(SINGLE_INSTANCE_ID)
    );
    assert!(plan.consume_update_reconnect);
    assert!(plan.log_writer.is_some());
    assert_eq!(plan.config_dir, Some(client_log_dir(&dir)));
    let _ = std::fs::remove_dir_all(&dir);
}

// ===========================================================================
// 2. Hotkeys & Push-to-Talk
// ===========================================================================

#[test]
fn hotkeys_parsing_profiles_passive_chord_and_generation_fencing() {
    // Legacy DE/EN character scanner appends Shift without duplicating.
    let parsed = parse_hotkey_spec_with_char_scanner("Ctrl+!", true, |ch| {
        assert_eq!(ch, '!');
        Some((1 << 8) | 0x31) // Shift + '1'
    })
    .expect("scan !");
    assert_eq!(parsed.modifiers, vec![Modifier::Ctrl, Modifier::Shift]);
    assert_eq!(parsed.key, Key::VirtualKey(0x31));

    // Windows VK & passive chord edge detection.
    let spec = parse_hotkey_spec_windows("Ctrl+Backquote").expect("parse windows scan key");
    let mut chord = PassiveChordState::new(spec);
    let map_scan = |sc: u16| if sc == 0x29 { 0xC0 } else { 0 };
    assert_eq!(chord.poll(map_scan, |vk| vk == 0xC0), None); // Ctrl not held
    assert_eq!(
        chord.poll(map_scan, |vk| vk == 0xC0 || vk == VK_CONTROL),
        Some(true)
    );
    assert_eq!(
        chord.poll(map_scan, |vk| vk == 0xC0 || vk == VK_CONTROL),
        None
    );
    assert!(chord.is_down());
    assert!(chord.cancel());
    assert!(!chord.cancel());

    // Profile merge over defaults.
    let mut settings = Settings {
        hotkey_ptt: "Space".to_string(),
        hotkey_mute: "Ctrl+M".to_string(),
        ..Default::default()
    };
    settings.hotkey_profiles.insert(
        "fps".to_string(),
        HotkeyProfile {
            ptt: "F13".to_string(),
            ..Default::default()
        },
    );
    let merged = hotkey_profile_specs(&settings, "fps");
    assert_eq!(merged["ptt"], "F13");
    assert_eq!(merged["mute_toggle"], "Ctrl+M");

    // HotkeyManager generation fencing & PTT release on rebind.
    struct MockHotkeyBackend {
        callbacks: Mutex<Vec<(String, HotkeyPressCallback, Arc<FlagRegistrationHandle>)>>,
    }
    impl HotkeyBackend for MockHotkeyBackend {
        fn passive_available(&self) -> bool {
            true
        }
        fn register(
            &self,
            action: &str,
            _spec: &HotkeySpec,
            on_press: HotkeyPressCallback,
        ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
            let handle = FlagRegistrationHandle::new();
            self.callbacks.lock().unwrap().push((
                action.to_string(),
                on_press,
                Arc::clone(&handle),
            ));
            Ok(handle)
        }
    }

    let backend = Arc::new(MockHotkeyBackend {
        callbacks: Mutex::new(Vec::new()),
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let ev_c = Arc::clone(&events);
    let mgr = HotkeyManager::new(
        Arc::clone(&backend) as Arc<dyn HotkeyBackend>,
        Arc::new(move |ev| ev_c.lock().unwrap().push(ev)),
    );

    mgr.set_hotkey(&mut settings, "ptt", "F5")
        .expect("bind ptt");
    let (cb1, h1) = {
        let g = backend.callbacks.lock().unwrap();
        let entry = g.iter().find(|(a, _, _)| a == "ptt").unwrap();
        (Arc::clone(&entry.1), Arc::clone(&entry.2))
    };
    cb1(true);
    cb1(true); // deduplicated
    // Rebinding while PTT is held emits ptt_up and stops old handle.
    mgr.set_hotkey(&mut settings, "ptt", "F6")
        .expect("rebind ptt");
    assert!(h1.is_stopped());
    // Stale callback from old generation is ignored.
    cb1(false);

    let triggered: Vec<String> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            HotkeyEvent::Triggered(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(triggered, vec!["ptt_down", "ptt_up"]);
    assert!(mgr.set_hotkey(&mut settings, "bogus", "F1").is_err());
    mgr.close();
}

// ===========================================================================
// 3. Tray, Taskbar Overlay, Balloons, WinToast & Native Toasts
// ===========================================================================

#[test]
fn tray_state_rasterizer_ico_controller_and_taskbar_queue() {
    // State priority: Disconnected > BothMuted > MicMuted > TalkingDeafened > Deafened > NoChannel > Talking > Idle.
    assert_eq!(
        tray_state_for(TrayStatus {
            connected: false,
            in_channel: true,
            speaking: true,
            ..Default::default()
        }),
        TrayIconState::Disconnected
    );
    assert_eq!(
        tray_state_for(TrayStatus {
            connected: true,
            in_channel: true,
            speaking: true,
            deafened: true,
            ..Default::default()
        }),
        TrayIconState::TalkingDeafened
    );
    let p = tray_present(TrayStatus {
        connected: true,
        in_channel: true,
        speaking: true,
        unread: 12,
        mentions: 2,
        ..Default::default()
    });
    assert_eq!(p.icon.state, TrayIconState::Talking);
    assert_eq!(p.icon.unread, 10);
    assert_eq!(p.title, "noXa · Talking");
    assert_eq!(
        p.tooltip,
        "noXa — Talking — 12 unread message(s) — 2 unread mention(s)"
    );

    // Rasterize all 8 states + overlay discs + pack/parse multi-size ICO.
    for state in TrayIconState::ALL {
        let key = TrayIconKey { state, unread: 3 };
        let img = tray_state_image(32, key);
        assert_eq!(img.dimensions(), (32, 32));
        assert!(img.pixels().any(|px| px[3] > 0));
        let ov = tray_overlay_image(state, 16);
        assert_eq!(ov.dimensions(), (16, 16));
        assert!(ov.pixels().any(|px| px[3] > 0));
    }
    let ico = tray_encode_icon(
        TrayIconKey {
            state: TrayIconState::BothMuted,
            unread: 10,
        },
        true,
    )
    .expect("encode multi-size ICO");
    let e32 = tray_ico_entry(&ico, 32).expect("find 32px entry");
    assert!(e32.starts_with(b"\x89PNG\r\n\x1a\n"));
    let e64 = tray_ico_entry(&ico, 64).expect("find 64px entry");
    assert!(e64.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_ne!(e32.len(), e64.len());

    // TrayController deduplication & menu updates.
    struct MockTrayBackend {
        icon_updates: AtomicUsize,
        titles: Mutex<Vec<String>>,
        events: Mutex<Vec<String>>,
        menus: Mutex<Vec<TrayMenuState>>,
        shown: AtomicUsize,
        hidden: AtomicUsize,
    }
    impl TrayBackend for MockTrayBackend {
        fn set_icon(&self, _key: TrayIconKey, _bytes: &[u8]) {
            self.icon_updates.fetch_add(1, Ordering::SeqCst);
        }
        fn set_title(&self, title: &str) {
            self.titles.lock().unwrap().push(title.to_string());
        }
        fn set_tooltip(&self, _tooltip: &str) {}
        fn update_menu(&self, menu: &TrayMenuState) {
            self.menus.lock().unwrap().push(menu.clone());
        }
        fn show_window(&self) {
            self.shown.fetch_add(1, Ordering::SeqCst);
        }
        fn hide_window(&self) {
            self.hidden.fetch_add(1, Ordering::SeqCst);
        }
        fn emit_event(&self, event: &str, _payload: Option<&str>) {
            self.events.lock().unwrap().push(event.to_string());
        }
    }

    let tb = Arc::new(MockTrayBackend {
        icon_updates: AtomicUsize::new(0),
        titles: Mutex::new(Vec::new()),
        events: Mutex::new(Vec::new()),
        menus: Mutex::new(Vec::new()),
        shown: AtomicUsize::new(0),
        hidden: AtomicUsize::new(0),
    });
    let ctl = TrayController::new(
        Arc::clone(&tb) as Arc<dyn TrayBackend>,
        Arc::new(NoopTaskbarBackend),
        false,
        false,
    );
    ctl.set_window_ready(true);
    ctl.set_connected(true);
    ctl.set_voice_state(false, true, false, true);
    ctl.set_voice_state(false, true, false, true); // deduplicated
    assert_eq!(tb.icon_updates.load(Ordering::SeqCst), 2);
    ctl.disconnect_active();
    ctl.reconnect_last(); // ignored while connected
    assert_eq!(*tb.events.lock().unwrap(), vec!["tray_disconnect"]);
    ctl.toggle_window();
    assert_eq!(tb.hidden.load(Ordering::SeqCst), 1);
    ctl.mark_shown();
    assert!(ctl.visible());

    // Taskbar overlay queue coalescing & generation bump.
    let q = TaskbarOverlayQueue::new();
    assert!(q.publish(100, TrayIconState::Idle));
    assert!(!q.publish(100, TrayIconState::Idle)); // coalesced
    assert!(q.publish(100, TrayIconState::Talking));
    let s1 = q.take_next().expect("state 1");
    assert_eq!(s1.mode, TrayIconState::Talking);
    assert_eq!(s1.generation, 0);
    assert!(q.take_next().is_none());
    assert!(q.window_event(100, false));
    let s2 = q.take_next().expect("state 2 after TaskbarButtonCreated");
    assert_eq!(s2.generation, 1);
    assert!(q.window_event(100, true));
    let s3 = q.take_next().expect("state 3 after destroy");
    assert_eq!(s3.hwnd, 0);
    assert_eq!(s3.generation, 2);
    q.stop();
    assert!(!q.publish(100, TrayIconState::Idle));
}

#[test]
fn notifications_balloon_wintoast_xml_escaping_and_activation_routing() {
    // Silent balloon encoding & unsupported fallback.
    let balloon = build_silent_balloon_data(&"A".repeat(100), &"B".repeat(400));
    assert_eq!(balloon.title_utf16.len(), NOTIFY_TITLE_MAX_UTF16);
    assert_eq!(balloon.info_utf16.len(), NOTIFY_INFO_MAX_UTF16);
    assert_ne!(balloon.info_flags & NOTIFICATION_NO_SOUND, 0);
    assert_eq!(
        BalloonNotifier::unsupported().notify("Hi", "Body"),
        ERR_BALLOON_UNSUPPORTED
    );

    // WinToast GUID & HKCU registration plan.
    let plan = plan_wintoast_registration(&WinToastAppData {
        app_id: NATIVE_TOAST_APP_ID.to_string(),
        display_name: "noXa".to_string(),
        clsid: "{13143946-1c65-46e6-a846-858a8077f17a}".to_string(),
        executable: r"C:\Apps\noXa.exe".to_string(),
        icon_path: r"C:\Apps\icon.png".to_string(),
    })
    .expect("plan wintoast");
    assert_eq!(plan.clsid_normalized, NATIVE_TOAST_CLSID);
    assert_eq!(plan.app_values.len(), 3);
    assert!(parse_windows_guid("not-a-guid").is_err());

    // Toast XML injection escaping & activation token lifecycle.
    let tok1 = "0123456789abcdef0123456789abcdef".to_string();
    let tok2 = "fedcba9876543210fedcba9876543210".to_string();
    let req = NativeToastRequest {
        token: tok1.clone(),
        conversation: "dm:alice".to_string(),
        title: "Alice <script>\"&'\x01".to_string(),
        body: "Hello\nWorld <img/>".to_string(),
        replyable: true,
        call: false,
        reply_label: "Send & Reply".to_string(),
        read_label: "Done".to_string(),
        placeholder: "Type \"here\"".to_string(),
    };
    let xml = build_toast_xml(&req).expect("build xml");
    assert!(xml.contains("&lt;script&gt;&#34;&amp;&#39;\u{FFFD}"));
    assert!(xml.contains("Hello&#xA;World &lt;img/&gt;"));
    assert!(xml.contains("<audio silent=\"true\"/>"));
    assert!(!xml.contains("<script>"));

    // Mock toast backend testing show -> replace -> activate order (emit before raise).
    struct MockToastBackend {
        shown: Mutex<Vec<WinToast>>,
        removed: Mutex<Vec<(String, String)>>,
    }
    impl ToastBackend for MockToastBackend {
        fn set_callback(&self, _cb: Option<ToastActivationCallback>) {}
        fn register(&self, _data: &WinToastAppData) -> Result<(), WinToastError> {
            Ok(())
        }
        fn show(&self, _app_id: &str, toast: &WinToast) -> Result<(), WinToastError> {
            self.shown.lock().unwrap().push(toast.clone());
            Ok(())
        }
        fn remove(&self, _app_id: &str, group: &str, tag: &str) -> Result<(), WinToastError> {
            self.removed
                .lock()
                .unwrap()
                .push((group.to_string(), tag.to_string()));
            Ok(())
        }
        fn clear(&self, _app_id: &str) -> Result<(), WinToastError> {
            Ok(())
        }
    }

    let order = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(MockToastBackend {
        shown: Mutex::new(Vec::new()),
        removed: Mutex::new(Vec::new()),
    });
    let o1 = Arc::clone(&order);
    let o2 = Arc::clone(&order);
    let mgr = NativeToastManager::new(
        Arc::clone(&backend) as Arc<dyn ToastBackend>,
        Arc::new(move |act| {
            o1.lock()
                .unwrap()
                .push(format!("emit:{}:{}", act.action, act.reply))
        }),
        Arc::new(move || o2.lock().unwrap().push("raise".to_string())),
    );
    assert!(mgr.init(r"C:\Apps\noXa.exe", ""));
    let t0 = Instant::now();
    mgr.show(&req, t0).expect("show 1");

    // Replacing the same conversation retires tok1 and keeps tok2.
    let mut req2 = req.clone();
    req2.token = tok2.clone();
    mgr.show(&req2, t0 + Duration::from_secs(1))
        .expect("show 2");
    // Retired tok1 open raises window without emitting activation.
    mgr.handle_activation(&format!("{NATIVE_TOAST_PREFIX}open:{tok1}"), &[], t0);
    assert_eq!(*order.lock().unwrap(), vec!["raise"]);

    // Live tok2 reply emits without raising.
    mgr.handle_activation(
        &format!("{NATIVE_TOAST_PREFIX}reply:{tok2}"),
        &[WinToastUserData {
            key: NATIVE_TOAST_INPUT_ID.to_string(),
            value: "  hi back!  ".to_string(),
        }],
        t0 + Duration::from_secs(2),
    );
    assert_eq!(*order.lock().unwrap(), vec!["raise", "emit:reply:hi back!"]);
    // Replaying consumed tok2 does nothing.
    mgr.handle_activation(
        &format!("{NATIVE_TOAST_PREFIX}reply:{tok2}"),
        &[WinToastUserData {
            key: NATIVE_TOAST_INPUT_ID.to_string(),
            value: "replay".to_string(),
        }],
        t0 + Duration::from_secs(3),
    );
    assert_eq!(order.lock().unwrap().len(), 2);
}

// ===========================================================================
// 4. Gaming Overlay
// ===========================================================================

#[test]
fn gaming_overlay_normalization_presence_placement_and_rendering() {
    // BiDi/control stripping.
    assert_eq!(overlay_text("  A\u{202E}lex\x07\n ", 48), "Alex");

    // Priority selection keeps active speakers when > 8 members.
    let mut speakers = Vec::new();
    for i in 0..10 {
        speakers.push(GamingOverlaySpeaker {
            id: format!("u{i}"),
            name: format!("User{i}"),
            speaking: i >= 8,
            muted: false,
            color: "#ff00aa".to_string(),
            avatar: String::new(),
        });
    }
    let chosen = overlay_rows_by_priority(&speakers, 8);
    assert_eq!(chosen.len(), 8);
    assert!(chosen.iter().any(|s| s.id == "u8"));
    assert!(chosen.iter().any(|s| s.id == "u9"));

    // Preview & placement math.
    let settings = Settings {
        gaming_overlay: true,
        gaming_overlay_chat_peek: true,
        gaming_overlay_only_speaking: true,
        gaming_overlay_auto_hide: true,
        gaming_overlay_animate: true,
        ..Default::default()
    };
    let preview = build_gaming_overlay_preview(settings.clone());
    assert!(preview.active);
    assert_eq!(preview.speakers.len(), 2);
    assert_eq!(preview.peek.len(), 1);

    let mon = GamingOverlayMonitor {
        id: "mon1".to_string(),
        name: "Primary".to_string(),
        width: 1920,
        height: 1080,
        primary: true,
        work_left: 0,
        work_top: 0,
        work_width: 1920,
        work_height: 1040,
    };
    let (x, y, w, h) = gaming_overlay_placement(preview.clone(), &mon);
    assert!(x >= 0 && y >= 0 && w > 0 && h > 0);
    assert_eq!(
        select_overlay_monitor(std::slice::from_ref(&mon), "missing").id,
        "mon1"
    );

    // Presence timing: speaker holds 3s then fades over 600ms; peek holds 5.4s.
    let mut presence = OverlayPresence::new();
    let t0 = Instant::now();
    let s_live = presence.scene(preview.clone(), t0);
    assert!(s_live.visible());
    assert_eq!(s_live.row_alpha, vec![1.0, 1.0]);

    let mut quiet_snap = preview.clone();
    for sp in &mut quiet_snap.speakers {
        sp.speaking = false;
    }
    let s_hold = presence.scene(quiet_snap.clone(), t0 + Duration::from_secs(2));
    assert!(s_hold.visible());
    assert!((s_hold.row_alpha[0] - 1.0).abs() < 1e-6);

    // Cursor movement resets auto-hide idle timer.
    assert!(!presence.observe_cursor(10, 10, t0 + Duration::from_secs(3)));
    assert!(presence.observe_cursor(20, 10, t0 + Duration::from_millis(3300)));
    let s_fade = presence.scene(quiet_snap.clone(), t0 + Duration::from_millis(3300));
    assert!(s_fade.changing);
    assert!(s_fade.row_alpha[0] > 0.0 && s_fade.row_alpha[0] < 1.0);

    // Renderer produces non-empty RGBA and BGRA surfaces with avatar PNG.
    let mut render_snap = preview;
    let png_b64 = BASE64_STD.encode(sample_png_bytes(16, 16, [255, 0, 128, 255]));
    render_snap.speakers[0].avatar = format!("data:image/png;base64,{png_b64}");
    let mut renderer = OverlayRenderer::new(
        &render_snap,
        w as usize,
        h as usize,
        &FallbackLabelRasterizer,
    )
    .expect("create overlay renderer");
    renderer.apply(&s_live);
    let frame = renderer.render(0.5);
    assert!(frame.pix.iter().any(|&b| b != 0));
    let bgra = frame.to_bgra_bytes();
    assert_eq!(bgra.len(), frame.pix.len());
    assert_eq!(
        overlay_speaker_phase("preview-alex", "Alex"),
        overlay_speaker_phase("preview-alex", "Alex")
    );
}

// ===========================================================================
// 5. Native Capture Core, Sender Trace, Native Share & Private Call Share
// ===========================================================================

#[test]
fn native_capture_audio_encoder_studio_and_pipeline_math() {
    // Audio plan & 20ms framer.
    assert_eq!(
        audio_plan("application", true),
        vec![AudioMode::Application, AudioMode::System]
    );
    assert_eq!(audio_plan("application", false), vec![AudioMode::System]);
    assert!(audio_plan("none", true).is_empty());

    let mut framer = AudioFramer::new();
    let t0 = Instant::now();
    let chunk = vec![100i16; AUDIO_FRAME * AUDIO_CHANNELS / 2];
    let mut emitted = Vec::new();
    framer.push(&chunk, t0, false, |frame, ts| {
        emitted.push((frame.len(), ts));
    });
    assert!(emitted.is_empty());
    framer.push(
        &chunk,
        t0 + Duration::from_millis(10),
        false,
        |frame, ts| {
            emitted.push((frame.len(), ts));
        },
    );
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].0, AUDIO_FRAME * AUDIO_CHANNELS);
    assert_eq!(emitted[0].1, t0);

    // Encoder adapter match, ranking & multi-slice tracker.
    let infos = vec![
        EncoderCandidate {
            name: "MS H264 SW".to_string(),
            vendor: "microsoft".to_string(),
            hardware: false,
            ..Default::default()
        },
        EncoderCandidate {
            name: "AMD HW".to_string(),
            vendor: "amd".to_string(),
            vendor_id: "VEN_1002".to_string(),
            hardware: true,
            on_adapter: true,
            ..Default::default()
        },
        EncoderCandidate {
            name: "Intel HW".to_string(),
            vendor: "intel".to_string(),
            hardware: true,
            luid: 0xDEAD,
            on_adapter: false,
            ..Default::default()
        },
    ];
    assert!(matches_adapter(&infos[1], 0, 0x1002, true));
    assert!(matches_adapter(&infos[2], 0xDEAD, 0, false));
    let tracker = MultiSliceTracker::new();
    assert_eq!(
        rank_encoders(&infos, |e| tracker.is_rejected(e)),
        vec![1, 2, 0]
    );
    assert!(tracker.reject(&infos[1]));
    assert!(!tracker.reject(&infos[0])); // SW never rejected
    assert_eq!(
        rank_encoders(&infos, |e| tracker.is_rejected(e)),
        vec![2, 0]
    );

    // Annex-B slice count (SPS=7, PPS=8, IDR=5, IDR=5 => 2 slices).
    let au = [
        0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xce, 0, 0, 0, 1, 0x65, 0x88, 0, 0, 1, 0x65, 0x99,
    ];
    assert_eq!(slice_count(&au), 2);

    // Pipeline geometry, flight tracking, resize debounce & ring slots.
    assert_eq!(output_size(2560, 1440, 1920, 1080), (1920, 1080));
    assert_eq!(output_size(1280, 720, 1920, 1080), (1280, 720));
    let cropped = crop_rect(
        1920,
        1080,
        Some(&Region {
            x: 0.25,
            y: 0.5,
            width: 0.5,
            height: 0.5,
        }),
    );
    assert_eq!(
        cropped,
        PixelRect {
            x: 480,
            y: 540,
            w: 960,
            h: 540
        }
    );

    let flights = vec![
        Flight {
            at: t0,
            slot: 0,
            ts: 100,
        },
        Flight {
            at: t0 + Duration::from_millis(16),
            slot: 1,
            ts: 200,
        },
    ];
    let (rem, captured) = take_flight(&flights, 200, true);
    assert!(rem.is_empty());
    assert_eq!(captured, Some(t0 + Duration::from_millis(16)));
    assert_eq!(
        free_slot(0, NV12_RING_SIZE, &flights, t0 + Duration::from_millis(20)),
        Some(2)
    );

    let mut hold = SizeHold::new();
    assert!(!hold.should_rebuild(1920, 1080, 1280, 720, t0));
    assert!(!hold.should_rebuild(1920, 1080, 1280, 720, t0 + Duration::from_millis(200)));
    assert!(hold.should_rebuild(1920, 1080, 1280, 720, t0 + RESIZE_SETTLE));

    // Studio clamping, placement, fade & bottom-up BGRA rows.
    let raw_scene = Scene {
        take: 1,
        transition: Transition {
            kind: "invalid".to_string(),
            ms: 9999,
        },
        layers: vec![
            Layer {
                kind: LAYER_DISPLAY.to_string(),
                source: Source {
                    monitor: 0,
                    studio: true,
                    ..Default::default()
                },
                x: -0.5,
                y: 0.9,
                w: 0.5,
                h: 0.5,
                crop: Crop {
                    l: 0.9,
                    t: f64::NAN,
                    r: 0.0,
                    b: 0.0,
                },
                ..Default::default()
            },
            Layer {
                kind: LAYER_OVERLAY.to_string(),
                overlay: 5, // out of bounds for overlay_count = 1
                ..Default::default()
            },
        ],
    };
    let clamped = clamp_scene(&raw_scene, 1);
    assert_eq!(clamped.transition.kind, "fade");
    assert_eq!(clamped.transition.ms, 1500);
    assert_eq!(clamped.layers.len(), 1);
    assert!(!clamped.layers[0].source.studio);
    assert_eq!(clamped.layers[0].crop.l, 0.45);
    assert_eq!(clamped.layers[0].crop.t, 0.0);

    let (dst, uv) = placement(&clamped.layers[0], 1920, 1080, 1920, 1080);
    assert!(dst.w > 0.0 && dst.h > 0.0 && uv.w > 0.0);
    assert_eq!(
        fade_progress(t0, t0 + Duration::from_millis(250), 500),
        (0.5, false)
    );
    assert_eq!(
        fade_progress(t0, t0 + Duration::from_millis(600), 500),
        (1.0, true)
    );

    // Bottom-up 2x2 BGRA -> top-down with alpha forced 255.
    let bottom_up = vec![
        1, 2, 3, 0, 4, 5, 6, 0, // row 0 (bottom)
        7, 8, 9, 0, 10, 11, 12, 0, // row 1 (top)
    ];
    let top_down = bgra_rows(&bottom_up, 2, 2, -8).expect("bgra_rows");
    assert_eq!(top_down[..4], [7, 8, 9, 255]);
    assert_eq!(top_down[8..12], [1, 2, 3, 255]);
}

#[test]
fn native_share_diagnostics_keyring_sessions_sender_trace_and_call_fanout() {
    // Sender trace requires authentication.
    let trace_backend = UnsupportedSenderTraceBackend;
    assert_eq!(
        arm_sender_trace_checked(false, "", "screen", &trace_backend).unwrap_err(),
        "not authenticated"
    );
    assert_eq!(
        arm_sender_trace_checked(true, "c1", "screen", &trace_backend).unwrap_err(),
        ERR_SENDER_TRACE_UNAVAILABLE
    );

    // Diagnostics schedule, frame diag dedup & stall watchdog.
    assert_eq!(native_stats_at(0), Duration::from_secs(2));
    assert_eq!(native_stats_at(1), Duration::from_secs(5));
    assert_eq!(native_stats_at(2), Duration::from_secs(10));
    assert_eq!(native_stats_at(3), Duration::from_secs(70));

    let diag = NativeFrameDiag::new();
    assert!(diag.note("dropped", "no active key", true));
    assert!(!diag.note("dropped", "no active key", true));
    assert_eq!(diag.dropped.load(Ordering::Relaxed), 2);
    assert_eq!(diag.no_key.load(Ordering::Relaxed), 2);
    assert_eq!(diag.distinct_reason_count(), 1);

    let t0 = Instant::now();
    let stall_conn = NativeStallState {
        offered: Some(t0),
        ..Default::default()
    };
    assert!(native_stall_reason(stall_conn, t0 + Duration::from_secs(14)).is_none());
    assert!(native_stall_reason(stall_conn, t0 + Duration::from_secs(15)).is_some());
    assert!(native_stall_idle(false, 1, false, true));
    assert!(!native_stall_idle(true, 1, false, true));

    // Native share bitrate cap, failure decision, picker source & overlay decode.
    assert_eq!(
        native_bitrate_cap(
            10_000_000,
            MediaLimits {
                video_max_bitrate: 8_000_000,
                ..Default::default()
            }
        ),
        6_800_000
    );
    assert_eq!(
        native_share_decision(&CaptureError::SourceClosed, 0),
        "ended"
    );
    assert_eq!(
        native_share_decision(&CaptureError::Backend("lost".into()), 0),
        "restart"
    );
    assert_eq!(
        native_share_decision(&CaptureError::Backend("lost".into()), 1),
        "failed"
    );
    assert_eq!(native_camera_reason("open: camera busy"), "busy");
    assert_eq!(native_camera_reason("unplugged"), "unavailable");
    assert!(!native_share_codec_unsupported("h264"));
    assert!(native_share_codec_unsupported("vp9"));
    assert_eq!(
        native_picker_source("m:2"),
        Some(Source {
            monitor: 2,
            ..Default::default()
        })
    );
    assert_eq!(
        native_picker_source("w:12345"),
        Some(Source {
            window: 12345,
            ..Default::default()
        })
    );
    assert!(native_picker_source("m:+1").is_none());
    assert!(native_picker_source("w:0").is_none());

    // Overlay PNG decode & Studio session state machine.
    let good_png = sample_png_bytes(8, 8, [10, 20, 30, 255]);
    assert_eq!(
        decode_overlays(std::slice::from_ref(&good_png))
            .unwrap()
            .len(),
        1
    );
    assert!(decode_overlays(&[b"not-a-png".to_vec()]).is_err());

    let req = NativeShareRequest {
        id: "share-1".to_string(),
        source: Source {
            studio: true,
            ..Default::default()
        },
        max_width: 1920,
        max_height: 1080,
        fps: 60,
        bitrate: 6_000_000,
        audio: String::new(),
        studio: Some(NativeStudioScene {
            scene: Scene {
                take: 1,
                layers: vec![Layer {
                    kind: LAYER_DISPLAY.to_string(),
                    source: Source {
                        window: 99,
                        ..Default::default()
                    },
                    audio: true,
                    ..Default::default()
                }],
                ..Default::default()
            },
            overlays: vec![good_png.clone()],
        }),
    };
    let (mut session, overlays) =
        NativeShareSessionState::from_request(&req).expect("studio start");
    assert_eq!(overlays.len(), 1);
    assert_eq!(session.audio_mode, AudioMode::Application);
    assert_eq!(session.audio_window, 99);
    assert!(
        session
            .apply_update(&NativeShareUpdate {
                id: "share-1".to_string(),
                generation: 2,
                upload_active: true,
                codec: "h264".to_string(),
            })
            .expect("update")
    );
    assert!(
        session
            .apply_update(&NativeShareUpdate {
                id: "share-1".to_string(),
                generation: 1, // stale
                upload_active: true,
                codec: "h264".to_string(),
            })
            .is_err()
    );
    assert!(
        session
            .apply_update(&NativeShareUpdate {
                id: "share-1".to_string(),
                generation: 3,
                upload_active: true,
                codec: "av1".to_string(),
            })
            .is_err()
    );
    assert!(session.failed);

    // Diagnostics row passes `VideoSenderDiagnostics::valid()`.
    let prev = NativeSample {
        at: t0,
        captured: 0,
        encoded: 0,
        sent: 0,
        keyframes: 0,
        bytes: 0,
        retransmit_bytes: 0,
        encode_time: Duration::ZERO,
    };
    let cur = NativeSample {
        at: t0 + Duration::from_secs(1),
        captured: 60,
        encoded: 60,
        sent: 60,
        keyframes: 1,
        bytes: 500_000,
        retransmit_bytes: 5_000,
        encode_time: Duration::from_millis(120),
    };
    let row = native_diagnostics_row(
        Some(prev),
        cur,
        &CaptureStats {
            captured: 60,
            encoded: 60,
            keyframes: 1,
            width: 1920,
            height: 1080,
            encode_time: Duration::from_millis(120),
            ..Default::default()
        },
        &NativeSenderStats {
            ssrc: 0x12345678,
            frames_sent: 60,
            packets_sent: 500,
            bytes_sent: 500_000,
            retransmitted_packets: 5,
            retransmitted_bytes: 5_000,
            estimate_bps: 8_000_000,
            has_remote: true,
            rtt: Duration::from_millis(24),
            fraction_lost: 0.01,
            ..Default::default()
        },
        &EncoderInfo {
            name: "NVIDIA H.264".to_string(),
            vendor: "nvidia".to_string(),
            hardware: true,
        },
        NativeQualityLevel {
            max_width: 1920,
            max_height: 1080,
            fps: 60,
            bitrate: 6_000_000,
        },
        2,
    );
    assert!(row.valid());
    assert_eq!(row.codec, "video/h264");
    assert_eq!(row.capture_backend, "native");

    // Keystore isolates channel vs call and wipes previous call keys on switch.
    let mut ks = NativeShareKeyStore::new();
    let key_b64 = BASE64_STD.encode([7u8; 32]);
    ks.apply(&NativeKeyOp {
        slot: "screen".to_string(),
        call: "11111111-2222-3333-4444-555555555555".to_string(),
        op: "key".to_string(),
        epoch: 1,
        kid: 3,
        key: key_b64.clone(),
    })
    .expect("set call 1 key");
    ks.apply(&NativeKeyOp {
        slot: "screen".to_string(),
        call: "11111111-2222-3333-4444-555555555555".to_string(),
        op: "activate".to_string(),
        epoch: 1,
        ..Default::default()
    })
    .expect("activate call 1 key");
    assert!(
        ks.call_video("11111111-2222-3333-4444-555555555555")
            .unwrap()
            .active()
            .is_some()
    );
    // Switching to another call drops the old call's keys.
    ks.apply(&NativeKeyOp {
        slot: "screen".to_string(),
        call: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string(),
        op: "key".to_string(),
        epoch: 2,
        kid: 1,
        key: key_b64,
    })
    .expect("set call 2 key");
    assert!(
        ks.call_video("11111111-2222-3333-4444-555555555555")
            .is_none()
    );

    // Private call relay filtering & fanout state.
    let servers = vec![
        IceServer {
            urls: vec!["stun:stun.example:3478".to_string()],
            ..Default::default()
        },
        IceServer {
            urls: vec!["turns:turn.example:5349".to_string()],
            username: "u".to_string(),
            credential: "p".to_string(),
        },
    ];
    let relays = call_relay_servers(&servers).expect("relay filter");
    assert_eq!(relays.len(), 1);
    assert!(call_relay_servers(&servers[..1]).is_err());

    let call_id = "123e4567-e89b-12d3-a456-426614174000";
    assert!(validate_call_uuid(call_id));
    assert!(!validate_call_uuid("123E4567-E89B-12D3-A456-426614174000")); // must be lowercase
    let fanout = NativeCallFanoutState::new(call_id, "self-uid").expect("create fanout");
    assert!(fanout.set_targets(&["self-uid".to_string()]).is_err());
    let diff = fanout
        .set_targets(&["bob".to_string(), "carol".to_string()])
        .expect("set targets");
    assert_eq!(diff.added, vec!["bob", "carol"]);
    assert_eq!(fanout.record_estimate("bob", 4_000_000), Some(4_000_000));
    assert_eq!(fanout.record_estimate("carol", 1_500_000), Some(1_500_000));
    for i in 0..20 {
        fanout
            .queue_local_candidate(
                "bob",
                &IceCandidate {
                    candidate: format!("cand-{i}"),
                    sdp_mid: "0".to_string(),
                    sdp_mline_index: 0,
                    peer: String::new(),
                },
            )
            .expect("queue cand");
    }
    assert_eq!(
        fanout.take_local_candidate_batch("bob").len(),
        NATIVE_CALL_CANDIDATE_BATCH
    );
    assert_eq!(fanout.take_local_candidate_batch("bob").len(), 4);
    assert!(!fanout.record_peer_lost("bob"));
    assert!(!fanout.record_peer_lost("bob"));
    assert!(!fanout.record_peer_lost("bob"));
    assert!(fanout.record_peer_lost("bob")); // 4th exceeds NATIVE_RECONNECT_LIMIT (3)

    // Thumbnails helper with mock backend.
    struct MockCaptureBackend;
    impl NativeCaptureBackend for MockCaptureBackend {
        fn supported(&self) -> bool {
            true
        }
        fn monitors(&self) -> Vec<MonitorTarget> {
            vec![MonitorTarget {
                index: 0,
                width: 1920,
                height: 1080,
                primary: true,
            }]
        }
        fn windows(&self) -> Vec<WindowTarget> {
            Vec::new()
        }
        fn cameras(&self) -> Vec<Camera> {
            Vec::new()
        }
        fn foreground_window(&self) -> u64 {
            0
        }
        fn window_state(&self, _hwnd: u64) -> (bool, bool) {
            (true, false)
        }
        fn thumbnails(
            &self,
            sources: &[Source],
            _max_w: i32,
            _max_h: i32,
            _budget: Duration,
        ) -> HashMap<Source, Vec<u8>> {
            sources
                .iter()
                .map(|s| (s.clone(), vec![0xFF, 0xD8, 0xFF]))
                .collect()
        }
        fn start(
            &self,
            _cfg: CaptureConfig,
            _on_frame: Box<dyn Fn(CapturedFrame) + Send + Sync>,
        ) -> Result<Box<dyn NativeCaptureSession>, CaptureError> {
            Err(CaptureError::Unsupported)
        }
        fn start_audio(
            &self,
            _mode: AudioMode,
            _window: u64,
            _on_packet: Box<dyn Fn(AudioPacket) + Send + Sync>,
        ) -> Result<Box<dyn NativeAudioSession>, CaptureError> {
            Err(CaptureError::AudioUnsupported)
        }
    }
    let st = compute_native_share_status(true, &MockCaptureBackend, true, true);
    assert!(st.available && st.call_available);
    let thumbs =
        native_screen_thumbnails(&["m:0".to_string(), "bad".to_string()], &MockCaptureBackend);
    assert!(thumbs["m:0"].starts_with("data:image/jpeg;base64,"));
    assert!(
        native_screen_preview("m:0", &MockCaptureBackend).starts_with("data:image/jpeg;base64,")
    );
}

// ===========================================================================
// 6. Targeted Review-Fix Regressions (All Three Pre-Merge Reviews)
// ===========================================================================

#[test]
fn review_regression_media_keyring_invariants_and_keystore_isolation() {
    let mut ring = NativeMediaKeyring::new();
    let k1 = BASE64_STD.encode([1u8; 32]);
    let k2 = BASE64_STD.encode([2u8; 32]);
    let k3 = BASE64_STD.encode([3u8; 32]);
    let k4 = BASE64_STD.encode([4u8; 32]);
    let k5 = BASE64_STD.encode([5u8; 32]);
    let k6 = BASE64_STD.encode([6u8; 32]);

    // Invalid epoch (0, > i64::MAX) and kid >= 16 are rejected.
    assert!(
        ring.apply(&NativeKeyOp {
            op: "key".to_string(),
            epoch: 0,
            kid: 0,
            key: k1.clone(),
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        ring.apply(&NativeKeyOp {
            op: "key".to_string(),
            epoch: (i64::MAX as u64) + 1,
            kid: 0,
            key: k1.clone(),
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        ring.apply(&NativeKeyOp {
            op: "key".to_string(),
            epoch: 1,
            kid: MEDIA_KEYRING_SLOTS,
            key: k1.clone(),
            ..Default::default()
        })
        .is_err()
    );

    // Install epoch 1, idempotent re-install succeeds, conflicting key fails.
    ring.apply(&NativeKeyOp {
        op: "key".to_string(),
        epoch: 1,
        kid: 1,
        key: k1.clone(),
        ..Default::default()
    })
    .expect("install epoch 1");
    ring.apply(&NativeKeyOp {
        op: "key".to_string(),
        epoch: 1,
        kid: 1,
        key: k1.clone(),
        ..Default::default()
    })
    .expect("idempotent re-install");
    assert!(
        ring.apply(&NativeKeyOp {
            op: "key".to_string(),
            epoch: 1,
            kid: 1,
            key: k2.clone(),
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        ring.apply(&NativeKeyOp {
            op: "key".to_string(),
            epoch: 1,
            kid: 2,
            key: k1.clone(),
            ..Default::default()
        })
        .is_err()
    );

    // Install epoch 3 on kid 3, then reject older epoch 2 trying to take kid 3.
    ring.apply(&NativeKeyOp {
        op: "key".to_string(),
        epoch: 3,
        kid: 3,
        key: k3.clone(),
        ..Default::default()
    })
    .expect("install epoch 3");
    assert!(
        ring.apply(&NativeKeyOp {
            op: "key".to_string(),
            epoch: 2,
            kid: 3,
            key: k2.clone(),
            ..Default::default()
        })
        .is_err()
    );
    // Epoch 2 on free slot 2 succeeds; activate 3, then reject downgrade to 1.
    ring.apply(&NativeKeyOp {
        op: "key".to_string(),
        epoch: 2,
        kid: 2,
        key: k2.clone(),
        ..Default::default()
    })
    .expect("install epoch 2");
    ring.apply(&NativeKeyOp {
        op: "activate".to_string(),
        epoch: 3,
        ..Default::default()
    })
    .expect("activate 3");
    assert!(
        ring.apply(&NativeKeyOp {
            op: "activate".to_string(),
            epoch: 1,
            ..Default::default()
        })
        .is_err()
    );
    // Debug must not leak key bytes.
    assert!(format!("{:?}", ring.active().unwrap()).contains("REDACTED"));

    // Exceeding max_epochs (4) evicts & retires the oldest epoch (1).
    ring.apply(&NativeKeyOp {
        op: "key".to_string(),
        epoch: 4,
        kid: 4,
        key: k4,
        ..Default::default()
    })
    .expect("install epoch 4");
    ring.apply(&NativeKeyOp {
        op: "key".to_string(),
        epoch: 5,
        kid: 5,
        key: k5,
        ..Default::default()
    })
    .expect("install epoch 5 evicts 1");
    assert_eq!(ring.epoch_count(), MEDIA_MAX_EPOCHS);
    assert_eq!(ring.retired_through(), 1);
    assert!(
        ring.apply(&NativeKeyOp {
            op: "key".to_string(),
            epoch: 1,
            kid: 6,
            key: k1.clone(),
            ..Default::default()
        })
        .is_err()
    );

    // Forget retires through newest (5) so epoch 5 cannot return.
    ring.apply(&NativeKeyOp {
        op: "forget".to_string(),
        ..Default::default()
    })
    .expect("forget");
    assert_eq!(ring.epoch_count(), 0);
    assert!(ring.active().is_none());
    assert!(
        ring.apply(&NativeKeyOp {
            op: "key".to_string(),
            epoch: 5,
            kid: 5,
            key: k6,
            ..Default::default()
        })
        .is_err()
    );

    // NativeShareKeyStore must NOT wipe an active call on invalid call UUID or malformed op.
    let mut ks = NativeShareKeyStore::new();
    let call1 = "11111111-2222-3333-4444-555555555555";
    let call2 = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    ks.apply(&NativeKeyOp {
        slot: "screen".to_string(),
        call: call1.to_string(),
        op: "key".to_string(),
        epoch: 1,
        kid: 0,
        key: k1,
    })
    .expect("call1 key");
    ks.apply(&NativeKeyOp {
        slot: "screen".to_string(),
        call: call1.to_string(),
        op: "activate".to_string(),
        epoch: 1,
        ..Default::default()
    })
    .expect("call1 activate");
    assert!(
        ks.apply(&NativeKeyOp {
            slot: "screen".to_string(),
            call: "NOT-A-UUID".to_string(),
            op: "forget".to_string(),
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        ks.apply(&NativeKeyOp {
            slot: "screen".to_string(),
            call: call2.to_string(),
            op: "key".to_string(),
            epoch: 0, // invalid
            kid: 0,
            key: "not-base64!".to_string(),
        })
        .is_err()
    );
    assert!(
        ks.call_video(call1).unwrap().active().is_some(),
        "invalid op for another call must not wipe live call keys"
    );
}

#[test]
fn review_regression_studio_base64_overlays_and_clamped_audio_consistency() {
    let png = sample_png_bytes(4, 4, [255, 128, 0, 255]);
    let b64 = BASE64_STD.encode(&png);
    let json = format!(
        r#"{{"take":"3","layers":[],"transition":{{"kind":"cut","ms":0}},"overlays":["{b64}"]}}"#
    );
    let parsed: NativeStudioScene =
        serde_json::from_str(&json).expect("deserialize base64 overlays from JS");
    assert_eq!(parsed.scene.take, 3);
    assert_eq!(parsed.overlays, vec![png.clone()]);
    let roundtrip = serde_json::to_string(&parsed).expect("serialize base64 overlays");
    assert!(roundtrip.contains(&b64));

    // Null overlays also deserialize cleanly to empty Vec.
    let null_scene: NativeStudioScene =
        serde_json::from_str(r#"{"take":"1","layers":[],"overlays":null}"#).unwrap();
    assert!(null_scene.overlays.is_empty());

    // 17 valid overlay layers + 18th audio-enabled display layer: clamp_scene drops
    // the 18th layer so session audio MUST be None (matching clamped video).
    let mut layers = Vec::new();
    for _ in 0..MAX_STUDIO_LAYERS {
        layers.push(Layer {
            kind: LAYER_OVERLAY.to_string(),
            overlay: 0,
            ..Default::default()
        });
    }
    layers.push(Layer {
        kind: LAYER_DISPLAY.to_string(),
        source: Source {
            monitor: 0,
            ..Default::default()
        },
        audio: true,
        ..Default::default()
    });
    let req = NativeShareRequest {
        id: "studio-clamp".to_string(),
        source: Source {
            studio: true,
            ..Default::default()
        },
        studio: Some(NativeStudioScene {
            scene: Scene {
                take: 1,
                layers: layers.clone(),
                ..Default::default()
            },
            overlays: vec![png.clone()],
        }),
        ..Default::default()
    };
    let (mut session, _) = NativeShareSessionState::from_request(&req).expect("from_request");
    assert_eq!(session.scene.layers.len(), MAX_STUDIO_LAYERS);
    assert_eq!(session.audio_mode, AudioMode::None);

    let (applied, audio_changed, _) = session
        .apply_studio_scene(
            "studio-clamp",
            &NativeStudioScene {
                scene: Scene {
                    take: 2,
                    layers,
                    ..Default::default()
                },
                overlays: vec![png],
            },
        )
        .expect("apply_studio_scene");
    assert!(applied);
    assert!(!audio_changed);
    assert_eq!(session.audio_mode, AudioMode::None);
}

#[test]
fn review_regression_relay_filter_diagnostics_underflow_and_call_fanout() {
    // Mixed IceServer.urls must strip stun: and malformed/whitespace turn: URLs.
    let mixed = vec![IceServer {
        urls: vec![
            "stun:stun.example:3478".to_string(),
            "turn: bad host:3478".to_string(),
            "turn:".to_string(),
            "turns:relay.example:5349?transport=tcp".to_string(),
        ],
        username: "u".to_string(),
        credential: "p".to_string(),
    }];
    let relays = call_relay_servers(&mixed).expect("filtered relay");
    assert_eq!(
        relays[0].urls,
        vec!["turns:relay.example:5349?transport=tcp".to_string()]
    );

    // Counter reset in native_diagnostics_row must not underflow panic.
    let t0 = Instant::now();
    let prev = NativeSample {
        at: t0,
        captured: 100,
        encoded: 50,
        sent: 100,
        keyframes: 1,
        bytes: 10_000,
        retransmit_bytes: 0,
        encode_time: Duration::from_millis(10),
    };
    let cur_reset = NativeSample {
        at: t0 + Duration::from_secs(1),
        captured: 10, // reset < prev.captured
        encoded: 60,
        sent: 5, // reset < prev.sent
        keyframes: 1,
        bytes: 20_000,
        retransmit_bytes: 0,
        encode_time: Duration::from_millis(20),
    };
    let row = native_diagnostics_row(
        Some(prev),
        cur_reset,
        &CaptureStats::default(),
        &NativeSenderStats::default(),
        &EncoderInfo::default(),
        NativeQualityLevel::default(),
        1,
    );
    assert!(row.sample_ms.is_none());

    // native_bitrate_cap must not overflow on i64::MAX limits.
    assert_eq!(
        native_bitrate_cap(
            5_000_000,
            MediaLimits {
                video_max_bitrate: i64::MAX,
                ..Default::default()
            }
        ),
        5_000_000
    );

    // Call fanout: reconnect resets ICE candidate budgets & rotates link_id;
    // stale link callbacks are rejected; close() rejects subsequent set_targets.
    let fanout =
        NativeCallFanoutState::new("123e4567-e89b-12d3-a456-426614174000", "self").unwrap();
    fanout.set_targets(&["bob".to_string()]).unwrap();
    let link1 = fanout.active_link_id("bob").expect("link 1");
    for i in 0..NATIVE_CALL_MAX_CANDIDATES {
        fanout
            .queue_local_candidate_for_link(
                "bob",
                link1,
                &IceCandidate {
                    candidate: format!("c{i}"),
                    ..Default::default()
                },
            )
            .expect("fill 64 local candidates");
    }
    assert!(
        fanout
            .queue_local_candidate_for_link("bob", link1, &IceCandidate::default())
            .is_err()
    );
    assert_eq!(fanout.record_peer_lost_for_link("bob", link1), Some(false));
    let link2 = fanout.active_link_id("bob").expect("link 2");
    assert_ne!(link1, link2);
    // Stale link1 callbacks rejected.
    assert!(
        fanout
            .queue_local_candidate_for_link("bob", link1, &IceCandidate::default())
            .is_err()
    );
    assert!(fanout.record_peer_lost_for_link("bob", link1).is_none());
    // Fresh link2 has full 64-candidate budget again.
    fanout
        .queue_local_candidate_for_link("bob", link2, &IceCandidate::default())
        .expect("fresh candidate budget after reconnect");
    // Oversized remote candidates payload rejected.
    let huge = " ".repeat(NATIVE_CALL_MAX_CANDIDATES_PAYLOAD + 1);
    assert!(fanout.accept_remote_candidates("bob", &huge).is_err());

    fanout.close();
    assert!(fanout.is_closed());
    assert!(fanout.set_targets(&["carol".to_string()]).is_err());
    assert_eq!(fanout.viewer_count(), 0);
}

#[test]
fn review_regression_hotkeys_immediate_press_close_release_and_trim() {
    // Immediate synchronous key-down fired inside backend.register must not be dropped,
    // and close() while PTT is held must emit ptt_up.
    struct ImmediatePressBackend;
    impl HotkeyBackend for ImmediatePressBackend {
        fn passive_available(&self) -> bool {
            true
        }
        fn register(
            &self,
            action: &str,
            _spec: &HotkeySpec,
            on_press: HotkeyPressCallback,
        ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
            if action == "ptt" {
                on_press(true);
            }
            Ok(FlagRegistrationHandle::new())
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let ev_c = Arc::clone(&events);
    let mgr = HotkeyManager::new(
        Arc::new(ImmediatePressBackend),
        Arc::new(move |ev| ev_c.lock().unwrap().push(ev)),
    );
    let mut settings = Settings::default();
    mgr.set_hotkey(&mut settings, "ptt", "  F5  ")
        .expect("trimmed ptt");
    assert_eq!(settings.hotkey_ptt, "F5");
    mgr.close();

    let triggered: Vec<String> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            HotkeyEvent::Triggered(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(triggered, vec!["ptt_down", "ptt_up"]);
}

#[test]
fn review_regression_tray_overlay_capture_notifications_and_system() {
    // 1. Tray: toggle_window before window_ready does not flip visible;
    //    refresh_window_icon derives Disconnected from initial status.
    struct RecordingTaskbar(Mutex<Vec<TrayIconKey>>);
    impl TaskbarBackend for RecordingTaskbar {
        fn set_taskbar_icon(&self, key: TrayIconKey) -> Result<(), String> {
            self.0.lock().unwrap().push(key);
            Ok(())
        }
        fn shutdown_taskbar_overlay(&self) -> Result<(), String> {
            Ok(())
        }
    }
    struct NoopTray;
    impl TrayBackend for NoopTray {
        fn set_icon(&self, _k: TrayIconKey, _b: &[u8]) {}
        fn set_title(&self, _t: &str) {}
        fn set_tooltip(&self, _t: &str) {}
        fn update_menu(&self, _m: &TrayMenuState) {}
        fn show_window(&self) {}
        fn hide_window(&self) {}
        fn emit_event(&self, _e: &str, _p: Option<&str>) {}
    }
    let taskbar = Arc::new(RecordingTaskbar(Mutex::new(Vec::new())));
    let ctl = TrayController::new(
        Arc::new(NoopTray),
        Arc::clone(&taskbar) as Arc<dyn TaskbarBackend>,
        true,
        false,
    );
    assert!(!ctl.visible());
    ctl.toggle_window(); // not ready yet -> visible must remain false
    assert!(!ctl.visible());
    ctl.refresh_window_icon();
    assert_eq!(
        taskbar.0.lock().unwrap()[0].state,
        TrayIconState::Disconnected
    );

    // 2. Gaming overlay: oversized surface rejected, tiny glyph mask (<5px) no panic,
    //    non-positive/NaN contour scale returns empty, extreme placement no overflow.
    let snap = GamingOverlaySnapshot {
        active: true,
        scale: 100,
        position: "custom".to_string(),
        x: 50,
        y: 50,
        speakers: vec![GamingOverlaySpeaker {
            id: "a".to_string(),
            name: "A".to_string(),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(
        OverlayRenderer::new(
            &snap,
            OVERLAY_MAX_SURFACE_WIDTH + 1,
            100,
            &FallbackLabelRasterizer
        )
        .is_err()
    );
    let tiny_mask = FallbackLabelRasterizer
        .rasterize("Hi", 10, 3, 12, false)
        .expect("tiny height < 5 must not panic");
    assert_eq!(tiny_mask.height, 3);
    assert!(overlay_name_contour(&tiny_mask, 0, 0, 0.0).is_empty());
    assert!(overlay_name_contour(&tiny_mask, 0, 0, f64::NAN).is_empty());
    let big_mon = GamingOverlayMonitor {
        work_left: 0,
        work_top: 0,
        work_width: i32::MAX,
        work_height: i32::MAX,
        ..Default::default()
    };
    let (_, _, pw, ph) = gaming_overlay_placement_sized(&snap, &big_mon, 100, 100);
    assert_eq!((pw, ph), (100, 100));

    // 3. Native capture: split_annex_b leading non-zero rejection & trailing zero trim,
    //    Source Eq/Hash consistency for -0.0 and NaN, output_size no upscale, take_flight
    //    preserves flights when ts < oldest, placement guards NaN/0, AudioFramer trims odd PCM.
    assert!(split_annex_b(&[0xFF, 0, 0, 1, 0x65]).is_empty());
    assert_eq!(
        split_annex_b(&[0, 0, 0, 1, 0x65, 0x88, 0, 0]),
        vec![&[0x65u8, 0x88][..]]
    );
    let s_pos_zero = Source {
        region: Some(Region {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        }),
        ..Default::default()
    };
    let s_neg_zero = Source {
        region: Some(Region {
            x: -0.0,
            y: -0.0,
            width: 1.0,
            height: 1.0,
        }),
        ..Default::default()
    };
    assert_eq!(s_pos_zero, s_neg_zero);
    let mut source_set = std::collections::HashSet::new();
    source_set.insert(s_pos_zero);
    assert!(source_set.contains(&s_neg_zero));
    let s_nan1 = Source {
        region: Some(Region {
            x: f64::NAN,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        }),
        ..Default::default()
    };
    let s_nan2 = Source {
        region: Some(Region {
            x: f64::NAN,
            y: -0.0,
            width: 1.0,
            height: 1.0,
        }),
        ..Default::default()
    };
    assert_eq!(s_nan1, s_nan2);
    source_set.insert(s_nan1);
    assert!(source_set.contains(&s_nan2));

    assert_eq!(output_size(1, 100, 1, 100), (0, 0));
    let t0 = Instant::now();
    let fl = vec![Flight {
        at: t0,
        slot: 0,
        ts: 10,
    }];
    let (rem, got) = take_flight(&fl, 9, true);
    assert_eq!(rem.len(), 1);
    assert!(got.is_none());
    let (rem_no_ts, got_no_ts) = take_flight(&fl, 9, false);
    assert!(rem_no_ts.is_empty());
    assert_eq!(got_no_ts, Some(t0));

    let bad_layer = Layer {
        x: f64::NAN,
        y: f64::INFINITY,
        w: 0.5,
        h: 0.5,
        crop: Crop {
            l: 0.5,
            r: 0.5,
            t: 0.0,
            b: 0.0,
        },
        ..Default::default()
    };
    let (dst, uv) = placement(&bad_layer, 1920, 1080, 1920, 1080);
    assert!(dst.x.is_finite() && dst.y.is_finite() && uv.w.is_finite());

    let mut framer = AudioFramer::new();
    framer.push(&[1, 2, 3], t0, false, |_, _| {});
    assert_eq!(framer.buffered_samples(), 2);

    // 4. Notifications: UTF-16 surrogate pair not split, non-replyable rejects reply,
    //    plan_wintoast_registration validates fields & uses clsid_normalized,
    //    register failure clears callback.
    let title_with_emoji = format!("{}😀", "a".repeat(NOTIFY_TITLE_MAX_UTF16 - 1));
    let balloon = build_silent_balloon_data(&title_with_emoji, "ok");
    assert_eq!(balloon.title_utf16.len(), NOTIFY_TITLE_MAX_UTF16 - 1);
    assert!(String::from_utf16(&balloon.title_utf16).is_ok());

    let plan = plan_wintoast_registration(&WinToastAppData {
        app_id: "noXa.Desktop".to_string(),
        display_name: "noXa".to_string(),
        clsid: "{13143946-1c65-46e6-a846-858a8077f17a}".to_string(),
        executable: r"C:\Apps\noXa.exe".to_string(),
        icon_path: String::new(),
    })
    .expect("plan");
    assert!(plan.server_key.contains(NATIVE_TOAST_CLSID));
    assert!(
        plan_wintoast_registration(&WinToastAppData {
            app_id: r"bad\id".to_string(),
            clsid: NATIVE_TOAST_CLSID.to_string(),
            executable: r"C:\Apps\noXa.exe".to_string(),
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        plan_wintoast_registration(&WinToastAppData {
            app_id: "noXa.Desktop".to_string(),
            clsid: NATIVE_TOAST_CLSID.to_string(),
            executable: "C:\\bad\"exe".to_string(),
            ..Default::default()
        })
        .is_err()
    );

    struct FailRegToast(Mutex<bool>);
    impl ToastBackend for FailRegToast {
        fn set_callback(&self, cb: Option<ToastActivationCallback>) {
            *self.0.lock().unwrap() = cb.is_some();
        }
        fn register(&self, _d: &WinToastAppData) -> Result<(), WinToastError> {
            Err(WinToastError::Platform("boom".to_string()))
        }
        fn show(&self, _a: &str, _t: &WinToast) -> Result<(), WinToastError> {
            Ok(())
        }
        fn remove(&self, _a: &str, _g: &str, _t: &str) -> Result<(), WinToastError> {
            Ok(())
        }
        fn clear(&self, _a: &str) -> Result<(), WinToastError> {
            Ok(())
        }
    }
    let fail_toast_backend = Arc::new(FailRegToast(Mutex::new(false)));
    let fail_mgr = NativeToastManager::new(
        Arc::clone(&fail_toast_backend) as Arc<dyn ToastBackend>,
        Arc::new(|_| {}),
        Arc::new(|| {}),
    );
    assert!(!fail_mgr.init(r"C:\Apps\noXa.exe", ""));
    assert!(
        !*fail_toast_backend.0.lock().unwrap(),
        "callback must be cleared when register fails"
    );

    struct OkToast;
    impl ToastBackend for OkToast {
        fn set_callback(&self, _cb: Option<ToastActivationCallback>) {}
        fn register(&self, _d: &WinToastAppData) -> Result<(), WinToastError> {
            Ok(())
        }
        fn show(&self, _a: &str, _t: &WinToast) -> Result<(), WinToastError> {
            Ok(())
        }
        fn remove(&self, _a: &str, _g: &str, _t: &str) -> Result<(), WinToastError> {
            Ok(())
        }
        fn clear(&self, _a: &str) -> Result<(), WinToastError> {
            Ok(())
        }
    }
    let emitted_toasts = Arc::new(Mutex::new(Vec::new()));
    let et = Arc::clone(&emitted_toasts);
    let ok_mgr = NativeToastManager::new(
        Arc::new(OkToast),
        Arc::new(move |act| et.lock().unwrap().push(act)),
        Arc::new(|| {}),
    );
    assert!(ok_mgr.init(r"C:\Apps\noXa.exe", ""));
    let non_reply_tok = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
    ok_mgr
        .show(
            &NativeToastRequest {
                token: non_reply_tok.clone(),
                conversation: "dm:bob".to_string(),
                title: "Bob".to_string(),
                replyable: false,
                ..Default::default()
            },
            t0,
        )
        .unwrap();
    ok_mgr.handle_activation(
        &format!("{NATIVE_TOAST_PREFIX}reply:{non_reply_tok}"),
        &[WinToastUserData {
            key: NATIVE_TOAST_INPUT_ID.to_string(),
            value: "forged".to_string(),
        }],
        t0 + Duration::from_secs(1),
    );
    assert!(emitted_toasts.lock().unwrap().is_empty());

    // 5. System: run_windows_desktop unblocks if tray_fn panics; folder/command hardening;
    //    DisplayCapturePower clears handle when blocked even without epoch change & runs scheduler.
    run_windows_desktop(
        |start_tray| start_tray(),
        |_ready| panic!("simulated tray worker panic"),
        || {},
    );
    assert!(validate_local_folder(Path::new("-rf")).is_err());
    assert!(validate_local_folder(Path::new(",select")).is_err());
    assert!(validate_local_folder(Path::new("relative/path")).is_err());
    assert!(autostart_command("C:\\bad\"quote.exe").is_empty());
    assert!(protocol_command("C:\\bad\nnewline.exe").is_empty());
    assert!(protocol_registry_entries("C:\\bad\"quote.exe").is_empty());
    assert!(
        resolve_windows_explorer_path()
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with("explorer.exe")
    );

    struct BlockedSameEpochBackend {
        blocked: AtomicBool,
        closed: AtomicUsize,
    }
    impl DisplayCapturePowerBackend for BlockedSameEpochBackend {
        fn create(&self) -> Result<usize, String> {
            Ok(1)
        }
        fn set(&self, _h: usize, _k: u32) -> Result<(), String> {
            Ok(())
        }
        fn clear(&self, _h: usize, _k: u32) -> Result<(), String> {
            Ok(())
        }
        fn close(&self, _h: usize) -> Result<(), String> {
            self.closed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn state(&self) -> Result<(u64, bool), String> {
            Ok((0, self.blocked.load(Ordering::SeqCst)))
        }
        fn shutdown(&self) -> Result<(), String> {
            Ok(())
        }
    }
    let p_backend = Arc::new(BlockedSameEpochBackend {
        blocked: AtomicBool::new(false),
        closed: AtomicUsize::new(0),
    });
    type ScheduledCb = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;
    let scheduled_cb: ScheduledCb = Arc::new(Mutex::new(None));
    let sc_c = Arc::clone(&scheduled_cb);
    let now_clk = Arc::new(Mutex::new(t0));
    let nc = Arc::clone(&now_clk);
    let power = DisplayCapturePower::with_scheduler(
        Arc::clone(&p_backend) as Arc<dyn DisplayCapturePowerBackend>,
        Arc::new(move || *nc.lock().unwrap()),
        None,
        Some(Arc::new(move |_delay, cb| {
            *sc_c.lock().unwrap() = Some(cb);
            Box::new(|| {})
        })),
    );
    let lease = power.acquire().expect("acquire");
    assert!(power.next_expiry().is_some());
    // Blocked becomes true WITHOUT epoch changing -> must clear leases and close handle.
    p_backend.blocked.store(true, Ordering::SeqCst);
    assert!(power.refresh(&lease).is_err());
    assert_eq!(power.active_lease_count(), 0);
    assert_eq!(p_backend.closed.load(Ordering::SeqCst), 1);

    // Unblock, re-acquire, advance clock past TTL, fire scheduled callback.
    p_backend.blocked.store(false, Ordering::SeqCst);
    let _lease2 = power.acquire().expect("re-acquire");
    assert_eq!(power.active_lease_count(), 1);
    *now_clk.lock().unwrap() += DISPLAY_CAPTURE_LEASE_TTL + Duration::from_secs(1);
    if let Some(cb) = scheduled_cb.lock().unwrap().take() {
        cb();
    }
    assert_eq!(power.active_lease_count(), 0);
}

#[test]
fn coderabbit_pr545_review_regressions() {
    // 1. Gaming overlay: OverlayRenderer::new bounds scale BEFORE first rasterize call.
    struct PanicOnRasterize;
    impl OverlayLabelRasterizer for PanicOnRasterize {
        fn rasterize(
            &self,
            _text: &str,
            _w: usize,
            _h: usize,
            _font_size: usize,
            _centered: bool,
        ) -> Result<AlphaMask, String> {
            panic!("rasterizer must not be called for out-of-range scale");
        }
    }
    let bad_scale_snap = GamingOverlaySnapshot {
        active: true,
        scale: i32::MAX,
        speakers: vec![GamingOverlaySpeaker {
            id: "s1".to_string(),
            name: "Alice".to_string(),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(OverlayRenderer::new(&bad_scale_snap, 1, 1, &PanicOnRasterize).is_err());
    let mut over_max = bad_scale_snap.clone();
    over_max.scale = 201;
    assert!(OverlayRenderer::new(&over_max, 100, 100, &PanicOnRasterize).is_err());
    let mut valid_max = bad_scale_snap;
    valid_max.scale = 200;
    assert!(OverlayRenderer::new(&valid_max, 256, 256, &FallbackLabelRasterizer).is_ok());

    // 2. Hotkeys: HotkeyManager uses backend.scan_character in set_hotkey, set_hotkeys,
    //    and apply_hotkey on Windows, preserving required Shift modifier for "Ctrl+!".
    struct ScannerHotkeyBackend {
        registered: Mutex<Vec<(String, HotkeySpec)>>,
    }
    struct DummyHandle;
    impl HotkeyRegistrationHandle for DummyHandle {
        fn stop(&self) {}
    }
    impl HotkeyBackend for ScannerHotkeyBackend {
        fn passive_available(&self) -> bool {
            true
        }
        fn register(
            &self,
            action: &str,
            spec: &HotkeySpec,
            _on_press: HotkeyPressCallback,
        ) -> Result<Arc<dyn HotkeyRegistrationHandle>, String> {
            self.registered
                .lock()
                .unwrap()
                .push((action.to_string(), spec.clone()));
            Ok(Arc::new(DummyHandle))
        }
        fn scan_character(&self, ch: char) -> Option<u16> {
            match ch {
                '!' => Some(0x0131), // Shift + '1' (0x31)
                _ => None,
            }
        }
    }
    let hk_backend = Arc::new(ScannerHotkeyBackend {
        registered: Mutex::new(Vec::new()),
    });
    let hk_events = Arc::new(Mutex::new(Vec::new()));
    let hke = Arc::clone(&hk_events);
    let hk_mgr = HotkeyManager::new(
        Arc::clone(&hk_backend) as Arc<dyn HotkeyBackend>,
        Arc::new(move |ev| hke.lock().unwrap().push(ev)),
    );
    hk_mgr.set_windows_keys(true);
    let mut hk_settings = Settings::default();
    hk_mgr
        .set_hotkey(&mut hk_settings, "ptt", "Ctrl+!")
        .expect("Ctrl+! must validate and bind via character scanner");
    assert_eq!(hk_settings.hotkey_ptt, "Ctrl+!");
    hk_mgr
        .set_hotkeys(&mut hk_settings, "Ctrl+!", "Ctrl+Shift+!", "")
        .expect("set_hotkeys must accept scanned characters");
    hk_backend.registered.lock().unwrap().clear();
    hk_mgr.apply_hotkey("ptt", "Ctrl+!");
    let reg = hk_backend.registered.lock().unwrap().clone();
    assert_eq!(
        reg,
        vec![(
            "ptt".to_string(),
            HotkeySpec {
                modifiers: vec![Modifier::Ctrl, Modifier::Shift],
                key: Key::VirtualKey(0x31),
            }
        )]
    );
    hk_mgr.close();

    // 3. Native capture: Scene deserializes explicit `"layers": null` as empty Vec.
    let null_scene: Scene =
        serde_json::from_str(r#"{"take":"7","layers":null,"transition":{"kind":"fade","ms":250}}"#)
            .expect("Scene must accept layers: null");
    assert_eq!(null_scene.take, 7);
    assert!(null_scene.layers.is_empty());
    assert_eq!(null_scene.transition.ms, 250);

    // 4. Native share: call_relay_servers rejects non-ASCII TURN URLs without UTF-8 slice panic.
    let bad_utf8_servers = vec![IceServer {
        urls: vec![
            "turn:é".to_string(),
            "turns:é".to_string(),
            "éééééé".to_string(),
        ],
        username: "u".to_string(),
        credential: "p".to_string(),
    }];
    assert!(call_relay_servers(&bad_utf8_servers).is_err());
    let mixed_utf8_servers = vec![IceServer {
        urls: vec![
            "turn:é".to_string(),
            "turn:relay.example.com:3478".to_string(),
        ],
        username: "u".to_string(),
        credential: "p".to_string(),
    }];
    let filtered = call_relay_servers(&mixed_utf8_servers).expect("keep valid turn url");
    assert_eq!(filtered[0].urls, vec!["turn:relay.example.com:3478"]);

    // 5. Notifications: failed reinitialization resets availability along with clearing callback.
    struct ToggleRegToastBackend {
        fail_register: AtomicBool,
        has_callback: AtomicBool,
    }
    impl ToastBackend for ToggleRegToastBackend {
        fn set_callback(&self, cb: Option<ToastActivationCallback>) {
            self.has_callback.store(cb.is_some(), Ordering::SeqCst);
        }
        fn register(&self, _data: &WinToastAppData) -> Result<(), WinToastError> {
            if self.fail_register.load(Ordering::SeqCst) {
                Err(WinToastError::Platform("re-reg failed".to_string()))
            } else {
                Ok(())
            }
        }
        fn show(&self, _app_id: &str, _toast: &WinToast) -> Result<(), WinToastError> {
            Ok(())
        }
        fn remove(&self, _app_id: &str, _group: &str, _tag: &str) -> Result<(), WinToastError> {
            Ok(())
        }
        fn clear(&self, _app_id: &str) -> Result<(), WinToastError> {
            Ok(())
        }
    }
    let toast_be = Arc::new(ToggleRegToastBackend {
        fail_register: AtomicBool::new(false),
        has_callback: AtomicBool::new(false),
    });
    let toast_mgr = NativeToastManager::new(
        Arc::clone(&toast_be) as Arc<dyn ToastBackend>,
        Arc::new(|_| {}),
        Arc::new(|| {}),
    );
    assert!(toast_mgr.init(r"C:\Apps\noXa.exe", ""));
    assert!(toast_mgr.available());
    assert!(toast_be.has_callback.load(Ordering::SeqCst));
    toast_be.fail_register.store(true, Ordering::SeqCst);
    assert!(!toast_mgr.init(r"C:\Apps\noXa.exe", ""));
    assert!(!toast_mgr.available());
    assert!(!toast_be.has_callback.load(Ordering::SeqCst));
    assert!(
        toast_mgr
            .show(
                &NativeToastRequest {
                    token: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
                    conversation: "dm:a".to_string(),
                    title: "Hi".to_string(),
                    ..Default::default()
                },
                Instant::now(),
            )
            .is_err()
    );

    // 6. System: run_windows_desktop unblocks shutdown on tray panic even when
    //    run_window retains a clone of start_tray past return.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let retained: Mutex<Option<Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);
        run_windows_desktop(
            |start_tray| {
                *retained.lock().unwrap() = Some(Arc::clone(&start_tray));
                start_tray();
            },
            |_ready| panic!("tray worker panic with retained start_tray"),
            || {},
        );
        // `retained` is still alive until after `run_windows_desktop` returns!
        assert!(retained.lock().unwrap().is_some());
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("run_windows_desktop must not deadlock when start_tray is retained");

    // 7. System: DisplayCapturePower Drop releases power requests, handle, backend, and boost.
    struct DropCheckPowerBackend {
        clears: Mutex<Vec<u32>>,
        closed: AtomicUsize,
        shutdowns: AtomicUsize,
    }
    impl DisplayCapturePowerBackend for DropCheckPowerBackend {
        fn create(&self) -> Result<usize, String> {
            Ok(42)
        }
        fn set(&self, _h: usize, _k: u32) -> Result<(), String> {
            Ok(())
        }
        fn clear(&self, _h: usize, kind: u32) -> Result<(), String> {
            self.clears.lock().unwrap().push(kind);
            Ok(())
        }
        fn close(&self, _h: usize) -> Result<(), String> {
            self.closed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn state(&self) -> Result<(u64, bool), String> {
            Ok((0, false))
        }
        fn shutdown(&self) -> Result<(), String> {
            self.shutdowns.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
    let drop_be = Arc::new(DropCheckPowerBackend {
        clears: Mutex::new(Vec::new()),
        closed: AtomicUsize::new(0),
        shutdowns: AtomicUsize::new(0),
    });
    let drop_boosts = Arc::new(Mutex::new(Vec::new()));
    let db_c = Arc::clone(&drop_boosts);
    {
        let mgr = DisplayCapturePower::with_hooks(
            Arc::clone(&drop_be) as Arc<dyn DisplayCapturePowerBackend>,
            Arc::new(Instant::now),
            Some(Arc::new(move |on| db_c.lock().unwrap().push(on))),
        );
        let _lease = mgr.acquire().expect("acquire before drop");
    }
    assert_eq!(
        *drop_be.clears.lock().unwrap(),
        vec![
            DISPLAY_CAPTURE_DISPLAY_REQUIRED,
            DISPLAY_CAPTURE_SYSTEM_REQUIRED
        ]
    );
    assert_eq!(drop_be.closed.load(Ordering::SeqCst), 1);
    assert_eq!(drop_be.shutdowns.load(Ordering::SeqCst), 1);
    assert_eq!(drop_boosts.lock().unwrap().last().copied(), Some(false));

    // 8. System: DisplayCapturePower::with_hooks installs a default expiry scheduler
    //    that automatically expires an abandoned lease and clears boost.
    let sched_be = Arc::new(DropCheckPowerBackend {
        clears: Mutex::new(Vec::new()),
        closed: AtomicUsize::new(0),
        shutdowns: AtomicUsize::new(0),
    });
    let sched_boosts = Arc::new(Mutex::new(Vec::new()));
    let sb_c = Arc::clone(&sched_boosts);
    let base_t = Instant::now();
    let clock_calls = Arc::new(AtomicUsize::new(0));
    let cc = Arc::clone(&clock_calls);
    let sched_mgr = DisplayCapturePower::with_hooks(
        Arc::clone(&sched_be) as Arc<dyn DisplayCapturePowerBackend>,
        Arc::new(move || match cc.fetch_add(1, Ordering::SeqCst) {
            0 => base_t, // acquire_locked sets deadline = base_t + 120s
            1 => base_t + DISPLAY_CAPTURE_LEASE_TTL - Duration::from_millis(25), // arm_locked computes ~25ms delay
            _ => base_t + DISPLAY_CAPTURE_LEASE_TTL + Duration::from_secs(1), // on_timer sees expired
        }),
        Some(Arc::new(move |on| sb_c.lock().unwrap().push(on))),
    );
    let _abandoned = sched_mgr.acquire().expect("acquire abandoned lease");
    let wait_start = Instant::now();
    while sched_mgr.active_lease_count() > 0 && wait_start.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        sched_mgr.active_lease_count(),
        0,
        "default scheduler must expire abandoned lease"
    );
    assert_eq!(sched_be.closed.load(Ordering::SeqCst), 1);
    assert_eq!(sched_boosts.lock().unwrap().last().copied(), Some(false));

    // 9 & 10. Tray: toggle_window menu publication and refresh_window_icon taskbar updates
    //         are serialized with controller state transitions.
    struct DelayedTrayBackend {
        delay_first_menu: AtomicBool,
        menu_entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        menus: Mutex<Vec<String>>,
    }
    impl TrayBackend for DelayedTrayBackend {
        fn set_icon(&self, _key: TrayIconKey, _ico: &[u8]) {}
        fn set_title(&self, _title: &str) {}
        fn set_tooltip(&self, _tooltip: &str) {}
        fn update_menu(&self, menu: &TrayMenuState) {
            if self.delay_first_menu.swap(false, Ordering::SeqCst) {
                if let Some(tx) = self.menu_entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            self.menus
                .lock()
                .unwrap()
                .push(menu.show_hide_title.clone());
        }
        fn show_window(&self) {}
        fn hide_window(&self) {}
        fn emit_event(&self, _name: &str, _payload: Option<&str>) {}
    }
    struct DelayedTaskbarBackend {
        delay_first_icon: AtomicBool,
        icon_entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        icons: Mutex<Vec<TrayIconState>>,
    }
    impl TaskbarBackend for DelayedTaskbarBackend {
        fn set_taskbar_icon(&self, key: TrayIconKey) -> Result<(), String> {
            if self.delay_first_icon.swap(false, Ordering::SeqCst) {
                if let Some(tx) = self.icon_entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            self.icons.lock().unwrap().push(key.state);
            Ok(())
        }
        fn shutdown_taskbar_overlay(&self) -> Result<(), String> {
            Ok(())
        }
    }
    let (menu_tx, menu_rx) = std::sync::mpsc::channel();
    let (icon_tx, icon_rx) = std::sync::mpsc::channel();
    let delayed_tray = Arc::new(DelayedTrayBackend {
        delay_first_menu: AtomicBool::new(true),
        menu_entered: Mutex::new(Some(menu_tx)),
        menus: Mutex::new(Vec::new()),
    });
    let delayed_taskbar = Arc::new(DelayedTaskbarBackend {
        delay_first_icon: AtomicBool::new(false),
        icon_entered: Mutex::new(Some(icon_tx)),
        icons: Mutex::new(Vec::new()),
    });
    let tray_ctrl = Arc::new(TrayController::new(
        Arc::clone(&delayed_tray) as Arc<dyn TrayBackend>,
        Arc::clone(&delayed_taskbar) as Arc<dyn TaskbarBackend>,
        false,
        false,
    ));
    tray_ctrl.set_window_ready(true);
    let c1 = Arc::clone(&tray_ctrl);
    let t1 = std::thread::spawn(move || c1.toggle_window());
    menu_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("t1 in update_menu");
    let c2 = Arc::clone(&tray_ctrl);
    let t2 = std::thread::spawn(move || c2.toggle_window());
    t1.join().unwrap();
    t2.join().unwrap();
    let expected_title = if tray_ctrl.visible() {
        "Hide noXa"
    } else {
        "Show noXa"
    };
    assert_eq!(
        delayed_tray
            .menus
            .lock()
            .unwrap()
            .last()
            .map(String::as_str),
        Some(expected_title),
        "menu title must match final visibility after concurrent toggles"
    );

    // Refresh window icon serialized against concurrent set_voice_state(MicMuted).
    tray_ctrl.set_connected(true);
    delayed_taskbar.icons.lock().unwrap().clear();
    delayed_taskbar
        .delay_first_icon
        .store(true, Ordering::SeqCst);
    let c3 = Arc::clone(&tray_ctrl);
    let t3 = std::thread::spawn(move || c3.refresh_window_icon());
    icon_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("t3 in set_taskbar_icon");
    let c4 = Arc::clone(&tray_ctrl);
    let t4 = std::thread::spawn(move || c4.set_voice_state(false, true, false, true));
    t3.join().unwrap();
    t4.join().unwrap();
    assert_eq!(
        delayed_taskbar.icons.lock().unwrap().last().copied(),
        Some(TrayIconState::MicMuted),
        "delayed refresh must not overwrite newer MicMuted taskbar icon"
    );

    // 11. TaskbarOverlayQueue: fresh publication after intervening state change is delivered
    //     even when its value matches the previously attempted state.
    let ov_q = TaskbarOverlayQueue::new();
    assert!(ov_q.publish(100, TrayIconState::Idle));
    assert_eq!(
        ov_q.take_next(),
        Some(TaskbarOverlayState {
            hwnd: 100,
            mode: TrayIconState::Idle,
            generation: 0,
        })
    );
    // Immediate duplicate still coalesces and does not retry.
    assert!(!ov_q.publish(100, TrayIconState::Idle));
    assert_eq!(ov_q.take_next(), None);
    // Intervening state change back to Idle schedules one fresh attempt.
    assert!(ov_q.publish(100, TrayIconState::Talking));
    assert!(ov_q.publish(100, TrayIconState::Idle));
    assert_eq!(
        ov_q.take_next(),
        Some(TaskbarOverlayState {
            hwnd: 100,
            mode: TrayIconState::Idle,
            generation: 0,
        })
    );
    assert_eq!(ov_q.take_next(), None);
}
