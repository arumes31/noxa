//! Unit tests porting every Go test from client/internal/nativecapture
//! (pipeline_test.go, audio_test.go, encoder_test.go, studio_test.go) AND
//! PR #428's duplication_test.go and tonemap_test.go.

use noxa_client_internal_nativecapture::{
    AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, AudioFramer, AudioMode, CaptureStep, Crop,
    DEFAULT_SDR_WHITE, DUP_RETRY_BURST, DUP_RETRY_DELAY_NANOS, DUP_RETRY_SLOW_NANOS, DupRetry,
    EncoderCandidate, FLIGHT_HOLD_NANOS, FULLSCREEN_POLL_NANOS, Flight, LAYER_CAMERA,
    LAYER_DISPLAY, LAYER_OVERLAY, Layer, MAX_STUDIO_LAYERS, MonitorCaptureState, MultiSliceTracker,
    POINTER_COLOR, POINTER_MASKED_COLOR, POINTER_MONOCHROME, PixelRect, RESIZE_SETTLE_NANOS, RectF,
    Region, Scene, SizeHold, Source, TONE_KNEE, TONE_MAX_INPUT, Transition, audio_plan, bgra_rows,
    clamp_scene, crop_rect, cursor_bgra, cursor_quad, f32_to_half, fade_progress, free_slot,
    half_to_f32, matches_adapter, output_size, placement, rank_encoders, scene_sources,
    sdr_white_from_milli_units, slice_count, srgb_encode, take_flight, tone_map, tone_map_rgb8,
    tone_map_scrgb_rgba16f_to_bgra8, validate_duplication_desc,
};
use noxa_gocompat_time::Time;

const MS: i64 = 1_000_000;
const SEC: i64 = 1_000_000_000;

fn near_rect(a: RectF, b: RectF) -> bool {
    const EPS: f64 = 1e-9;
    (a.x - b.x).abs() < EPS
        && (a.y - b.y).abs() < EPS
        && (a.w - b.w).abs() < EPS
        && (a.h - b.h).abs() < EPS
}

// --- pipeline_test.go ---

#[test]
fn output_size_fits_even_and_never_upscales() {
    let cases = [
        (2560, 1440, 1920, 1080, 1920, 1080),
        (3440, 1440, 1920, 1080, 1920, 802),
        (1281, 721, 1920, 1080, 1280, 720),
        (1080, 1920, 1920, 1080, 606, 1080),
        (800, 600, 0, 0, 800, 600),
        (1, 1, 1920, 1080, 2, 2),
        (0, 600, 1920, 1080, 0, 0),
    ];
    for (w, h, mw, mh, ow, oh) in cases {
        assert_eq!(output_size(w, h, mw, mh), (ow, oh));
    }
}

#[test]
fn free_slot_skips_textures_the_encoder_holds() {
    let now = Time::from_unix(1000, 0);
    let held = [
        Flight {
            at: now,
            slot: 0,
            ts: 0,
        },
        Flight {
            at: now,
            slot: 1,
            ts: 0,
        },
    ];
    assert_eq!(free_slot(0, 4, &held, now), Some(2));
    assert_eq!(free_slot(3, 4, &held, now), Some(3));
    let mut all = [
        held[0],
        held[1],
        Flight {
            at: now,
            slot: 2,
            ts: 0,
        },
        Flight {
            at: now,
            slot: 3,
            ts: 0,
        },
    ];
    assert_eq!(free_slot(0, 4, &all, now), None);
    // A frame the encoder dropped without output frees its slot after FLIGHT_HOLD_NANOS.
    all[0].at = now.add(-FLIGHT_HOLD_NANOS);
    assert_eq!(free_slot(0, 4, &all, now), Some(0));
}

#[test]
fn take_flight_skips_inputs_the_encoder_dropped() {
    let t0 = Time::from_unix(1000, 0);
    let fl = [
        Flight {
            at: t0,
            slot: 0,
            ts: 10,
        },
        Flight {
            at: t0.add(MS),
            slot: 1,
            ts: 20,
        },
        Flight {
            at: t0.add(2 * MS),
            slot: 2,
            ts: 30,
        },
    ];
    let (rest, at) = take_flight(&fl, 20, true);
    assert_eq!(at, Some(fl[1].at));
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].ts, 30);

    let (rest, at) = take_flight(&fl, 0, false);
    assert_eq!(at, Some(fl[0].at));
    assert_eq!(rest.len(), 2);

    let (_, at) = take_flight(&[], 5, true);
    assert_eq!(at, None);
}

#[test]
fn size_hold_rebuilds_only_once_the_size_settles() {
    let now = Time::from_unix(1000, 0);
    let mut s = SizeHold::default();
    assert!(!s.rebuild(800, 600, 800, 600, now));
    // Dragging an edge: a new size every frame never rebuilds.
    for i in 0..10 {
        assert!(!s.rebuild(800, 600, 810 + i, 600, now.add(i * 50 * MS)));
    }
    let last = now.add(9 * 50 * MS);
    assert!(!s.rebuild(800, 600, 819, 600, last.add(RESIZE_SETTLE_NANOS - MS)));
    assert!(s.rebuild(800, 600, 819, 600, last.add(RESIZE_SETTLE_NANOS)));
    // Returning to the pipeline size cancels a pending change.
    s.rebuild(800, 600, 900, 600, now);
    s.rebuild(800, 600, 800, 600, now);
    assert!(!s.rebuild(800, 600, 900, 600, now.add(RESIZE_SETTLE_NANOS)));
}

// --- audio_test.go ---

#[test]
fn audio_plan_matches_go() {
    assert_eq!(
        audio_plan("application", true),
        vec![AudioMode::Application, AudioMode::System]
    );
    assert_eq!(audio_plan("application", false), vec![AudioMode::System]);
    assert_eq!(audio_plan("system", true), vec![AudioMode::System]);
    assert_eq!(audio_plan("system", false), vec![AudioMode::System]);
    assert_eq!(audio_plan("none", true), Vec::<AudioMode>::new());
    assert_eq!(audio_plan("", false), Vec::<AudioMode>::new());
    assert_eq!(audio_plan("bogus", true), Vec::<AudioMode>::new());
}

#[test]
fn audio_framer_cuts_packets_and_restarts_on_gap_or_discontinuity() {
    let mut f = AudioFramer::new();
    let t0 = Time::from_unix(100, 0);
    let packet = |n: usize, from: i16| -> Vec<i16> {
        let mut pcm = vec![0i16; 2 * n];
        for i in 0..n {
            let v = from + i as i16;
            pcm[2 * i] = v;
            pcm[2 * i + 1] = v;
        }
        pcm
    };
    let at = |sample: i64| t0.add(sample * SEC / (AUDIO_RATE as i64));

    let mut got: Vec<(i16, Time)> = Vec::new();
    let mut n = 0usize;
    for i in 0..5 {
        let size = if i == 2 { 336 } else { 480 };
        f.push(&packet(size, n as i16), at(n as i64), false, |pcm, ts| {
            assert_eq!(pcm.len(), AUDIO_FRAME * AUDIO_CHANNELS);
            got.push((pcm[0], ts));
        });
        n += size;
    }
    assert_eq!(got, vec![(0, t0), (960, at(960))]);

    // A gap drops the partial frame and dates the next one by its packet.
    got.clear();
    f.push(&packet(960, 10000), at(10000), false, |pcm, ts| {
        got.push((pcm[0], ts));
    });
    assert_eq!(got, vec![(10000, at(10000))]);

    // A discontinuity flag restarts even without a time gap.
    got.clear();
    f.push(&packet(480, 10960), at(10960), false, |pcm, ts| {
        got.push((pcm[0], ts));
    });
    f.push(&packet(960, 20000), at(11440), true, |pcm, ts| {
        got.push((pcm[0], ts));
    });
    assert_eq!(got, vec![(20000, at(11440))]);
}

// --- encoder_test.go ---

#[test]
fn rank_encoders_prefers_capture_adapter() {
    let infos = [
        EncoderCandidate {
            name: "NVIDIA NVENC".into(),
            hardware: true,
            ..Default::default()
        },
        EncoderCandidate {
            name: "AMD AMF".into(),
            hardware: true,
            luid: 1,
            ..Default::default()
        },
        EncoderCandidate {
            name: "AMD AMF".into(),
            hardware: true,
            luid: 7,
            on_adapter: true,
            ..Default::default()
        },
        EncoderCandidate {
            name: "Microsoft H.264 Encoder".into(),
            ..Default::default()
        },
    ];
    assert_eq!(rank_encoders(&infos, |_| false), vec![2, 0, 1, 3]);
    assert_eq!(rank_encoders(&infos, |i| i.name == "AMD AMF"), vec![0, 3]);
    assert_eq!(
        rank_encoders(
            &[EncoderCandidate {
                name: "Microsoft H.264 Encoder".into(),
                ..Default::default()
            }],
            |_| false,
        ),
        vec![0]
    );
    assert_eq!(
        infos[2].to_string(),
        r#""AMD AMF" vendor=? hw async=false luid=0000000000000007 on-adapter"#
    );
}

#[test]
fn matches_adapter_checks_luid_and_vendor() {
    const LUID: u64 = 0xD881;
    const INTEL: u32 = 0x8086;
    const AMD: u32 = 0x1002;
    let cases = [
        (
            EncoderCandidate {
                hardware: true,
                luid: LUID,
                vendor_id: "VEN_1002".into(),
                ..Default::default()
            },
            true,
        ),
        (
            EncoderCandidate {
                hardware: true,
                luid: 0x1234,
                vendor_id: "VEN_8086".into(),
                ..Default::default()
            },
            false,
        ),
        (
            EncoderCandidate {
                hardware: true,
                vendor_id: "ven_8086".into(),
                ..Default::default()
            },
            true,
        ),
        (
            EncoderCandidate {
                hardware: true,
                vendor_id: "VEN_10DE".into(),
                ..Default::default()
            },
            false,
        ),
        (
            EncoderCandidate {
                vendor_id: "VEN_8086".into(),
                ..Default::default()
            },
            false,
        ),
    ];
    for (info, want) in cases {
        assert_eq!(matches_adapter(&info, LUID, INTEL, true), want);
    }
    let intel_mft = EncoderCandidate {
        hardware: true,
        vendor_id: "VEN_8086".into(),
        ..Default::default()
    };
    assert!(!matches_adapter(&intel_mft, LUID, AMD, true));
    assert!(!matches_adapter(&intel_mft, LUID, INTEL, false));
}

#[test]
fn multi_slice_reopen_decision() {
    let nal = |header: u8, body: &[u8]| -> Vec<u8> {
        let mut out = vec![0, 0, 0, 1, header];
        out.extend_from_slice(body);
        out
    };
    let one = [nal(0x67, &[1]), nal(0x68, &[2]), nal(0x65, &[3])].concat();
    let two = [
        nal(0x67, &[1]),
        nal(0x68, &[2]),
        nal(0x65, &[3]),
        nal(0x65, &[4]),
    ]
    .concat();
    assert_eq!(slice_count(&one), 1);
    assert_eq!(slice_count(&two), 2);
    assert_eq!(slice_count(&nal(0x41, &[5])), 1);

    let tracker = MultiSliceTracker::new();
    let hw = EncoderCandidate {
        name: "test multi-slice hw".into(),
        hardware: true,
        ..Default::default()
    };
    assert!(!tracker.is_rejected(&hw));
    assert!(tracker.reject(&hw));
    assert!(tracker.is_rejected(&hw));

    let sw = EncoderCandidate {
        name: "test multi-slice sw".into(),
        ..Default::default()
    };
    assert!(!tracker.reject(&sw));
    assert!(!tracker.is_rejected(&sw));
}

// --- studio_test.go ---

#[test]
fn crop_rect_matches_frame_geometry() {
    assert_eq!(
        crop_rect(1920, 1080, None),
        PixelRect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080
        }
    );
    assert_eq!(
        crop_rect(
            1920,
            1080,
            Some(&Region {
                x: 0.25,
                y: 0.25,
                width: 0.5,
                height: 0.5
            })
        ),
        PixelRect {
            x: 480,
            y: 270,
            w: 960,
            h: 540
        }
    );
    assert_eq!(
        crop_rect(
            1001,
            777,
            Some(&Region {
                x: 0.1,
                y: 0.1,
                width: 0.3,
                height: 0.3
            })
        ),
        PixelRect {
            x: 100,
            y: 76,
            w: 300,
            h: 232
        }
    );
    assert_eq!(
        crop_rect(
            640,
            480,
            Some(&Region {
                x: 0.999,
                y: 1.5,
                width: 0.5,
                height: -1.0
            })
        ),
        PixelRect {
            x: 638,
            y: 478,
            w: 2,
            h: 2
        }
    );
    assert_eq!(
        crop_rect(
            640,
            480,
            Some(&Region {
                x: -1.0,
                y: 0.0,
                width: 2.0,
                height: 1.0
            })
        ),
        PixelRect {
            x: 0,
            y: 0,
            w: 640,
            h: 480
        }
    );
}

#[test]
fn placement_fits_cropped_picture_in_box() {
    let (dst, uv) = placement(
        &Layer {
            x: 0.0,
            y: 0.0,
            w: 0.5,
            h: 1.0,
            ..Default::default()
        },
        1280,
        720,
        1920,
        1080,
    );
    assert!(near_rect(
        dst,
        RectF {
            x: 0.0,
            y: 0.25,
            w: 0.5,
            h: 0.5
        }
    ));
    assert_eq!(
        uv,
        RectF {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0
        }
    );

    let (dst, uv) = placement(
        &Layer {
            x: 0.0,
            y: 0.0,
            w: 0.5,
            h: 1.0,
            crop: Crop {
                l: 0.25,
                t: 0.0,
                r: 0.25,
                b: 0.0,
            },
            ..Default::default()
        },
        1280,
        720,
        1920,
        1080,
    );
    assert!(near_rect(
        dst,
        RectF {
            x: 0.0,
            y: 0.0,
            w: 0.5,
            h: 1.0
        }
    ));
    assert!(near_rect(
        uv,
        RectF {
            x: 0.25,
            y: 0.0,
            w: 0.5,
            h: 1.0
        }
    ));

    let (dst, _) = placement(
        &Layer {
            x: 0.5,
            y: 0.5,
            w: 0.5,
            h: 0.5,
            ..Default::default()
        },
        1000,
        1000,
        64,
        64,
    );
    assert!(near_rect(
        dst,
        RectF {
            x: 0.5,
            y: 0.5,
            w: 0.5,
            h: 0.5
        }
    ));

    let (dst, _) = placement(
        &Layer {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 0.5,
            ..Default::default()
        },
        1000,
        1000,
        64,
        64,
    );
    assert!(near_rect(
        dst,
        RectF {
            x: 0.25,
            y: 0.0,
            w: 0.5,
            h: 0.5
        }
    ));

    let (dst, _) = placement(
        &Layer {
            x: 0.1,
            y: 0.2,
            w: 0.3,
            h: 0.4,
            ..Default::default()
        },
        1280,
        720,
        0,
        0,
    );
    assert_eq!(
        dst,
        RectF {
            x: 0.1,
            y: 0.2,
            w: 0.3,
            h: 0.4
        }
    );
}

#[test]
fn fade_progress_matches_go() {
    let start = Time::from_unix(100, 0);
    let cases = [
        (0, 300, 0.0, false),
        (150 * MS, 300, 0.5, false),
        (300 * MS, 300, 1.0, true),
        (SEC, 300, 1.0, true),
        (-SEC, 300, 0.0, false),
        (0, 0, 1.0, true),
    ];
    for (after, ms, want_p, want_done) in cases {
        let (p, done) = fade_progress(start, start.add(after), ms);
        assert!((p - want_p).abs() < 1e-9);
        assert_eq!(done, want_done);
    }
}

#[test]
fn clamp_scene_bounds_untrusted_input() {
    let input = Scene {
        take: 7,
        transition: Transition {
            kind: "wipe".into(),
            ms: 99999,
        },
        layers: vec![
            Layer {
                kind: LAYER_DISPLAY.into(),
                source: Source {
                    monitor: 1,
                    studio: true,
                    region: Some(Region::default()),
                    ..Default::default()
                },
                camera: "x".into(),
                x: 0.9,
                w: 0.5,
                h: f64::NAN,
                crop: Crop {
                    l: 2.0,
                    t: -1.0,
                    ..Default::default()
                },
                ..Default::default()
            },
            Layer {
                kind: LAYER_OVERLAY.into(),
                overlay: 3,
                ..Default::default()
            },
            Layer {
                kind: LAYER_OVERLAY.into(),
                overlay: 0,
                x: 0.5,
                ..Default::default()
            },
            Layer {
                kind: "script".into(),
                ..Default::default()
            },
            Layer {
                kind: LAYER_CAMERA.into(),
                camera: "cam".into(),
                source: Source {
                    window: 5,
                    ..Default::default()
                },
                audio: true,
                w: 1.0,
                h: 1.0,
                ..Default::default()
            },
        ],
    };
    let out = clamp_scene(&input, 1);
    assert_eq!(
        out.transition,
        Transition {
            kind: "fade".into(),
            ms: 1500
        }
    );
    assert_eq!(out.take, 7);
    assert_eq!(out.layers.len(), 3);
    let d = &out.layers[0];
    assert_eq!(
        d.source,
        Source {
            monitor: 1,
            ..Default::default()
        }
    );
    assert_eq!(d.camera, "");
    assert_eq!(d.w, 0.5);
    assert_eq!(d.x, 0.5);
    assert_eq!(d.h, 0.02);
    assert_eq!(
        d.crop,
        Crop {
            l: 0.45,
            t: 0.0,
            r: 0.0,
            b: 0.0
        }
    );
    assert_eq!(
        out.layers[1],
        Layer {
            kind: LAYER_OVERLAY.into(),
            ..Default::default()
        }
    );
    assert_eq!(out.layers[2].source, Source::default());
    assert!(!out.layers[2].audio);
    assert_eq!(out.layers[2].camera, "cam");

    let many = Scene {
        layers: vec![
            Layer {
                kind: LAYER_CAMERA.into(),
                camera: "c".into(),
                ..Default::default()
            };
            40
        ],
        ..Default::default()
    };
    assert_eq!(clamp_scene(&many, 0).layers.len(), MAX_STUDIO_LAYERS);
}

#[test]
fn scene_sources_deduplicates() {
    let a = Scene {
        layers: vec![
            Layer {
                kind: LAYER_DISPLAY.into(),
                source: Source {
                    monitor: 0,
                    ..Default::default()
                },
                ..Default::default()
            },
            Layer {
                kind: LAYER_CAMERA.into(),
                camera: "c1".into(),
                ..Default::default()
            },
            Layer {
                kind: LAYER_OVERLAY.into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let b = Scene {
        layers: vec![
            Layer {
                kind: LAYER_DISPLAY.into(),
                source: Source {
                    monitor: 0,
                    ..Default::default()
                },
                ..Default::default()
            },
            Layer {
                kind: LAYER_DISPLAY.into(),
                source: Source {
                    window: 9,
                    ..Default::default()
                },
                ..Default::default()
            },
            Layer {
                kind: LAYER_CAMERA.into(),
                camera: "c1".into(),
                ..Default::default()
            },
            Layer {
                kind: LAYER_CAMERA.into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let (displays, cameras) = scene_sources(&[Some(&a), None, Some(&b)]);
    assert_eq!(displays.len(), 2);
    assert_eq!(
        displays[1],
        Source {
            window: 9,
            ..Default::default()
        }
    );
    assert_eq!(cameras, vec!["c1".to_string()]);
}

#[test]
fn bgra_rows_flips_bottom_up_and_forces_alpha() {
    let src = [
        1, 1, 1, 0, 2, 2, 2, 0, 9, 9, 9, 9, // bottom row
        3, 3, 3, 0, 4, 4, 4, 0, 9, 9, 9, 9, // top row
    ];
    let want = [3, 3, 3, 255, 4, 4, 4, 255, 1, 1, 1, 255, 2, 2, 2, 255];
    assert_eq!(bgra_rows(&src, 2, 2, -12).as_deref(), Some(want.as_slice()));
    let top_down = bgra_rows(&src, 2, 2, 12).expect("top-down");
    assert_eq!(&top_down[..8], &[1, 1, 1, 255, 2, 2, 2, 255]);
    assert_eq!(bgra_rows(&src[..19], 2, 2, 12), None);
    assert_eq!(bgra_rows(&src, 4, 2, 12), None);
}

// --- PR #428: duplication_test.go + MonitorCaptureState ---

#[test]
fn dup_retry_is_bounded() {
    let mut now = Time::from_unix(1000, 0);
    let mut r = DupRetry::default();
    assert!(r.due(now), "the first attempt is immediate");
    let mut attempts = 0;
    let end = now.add((DUP_RETRY_BURST as i64) * DUP_RETRY_DELAY_NANOS);
    while now.sub(end) < 0 {
        if r.due(now) {
            attempts += 1;
            r.failed(now);
        }
        now = now.add(MS);
    }
    assert_eq!(attempts, DUP_RETRY_BURST);
    assert!(!r.due(now.add(DUP_RETRY_SLOW_NANOS - SEC)));
    assert!(r.due(now.add(DUP_RETRY_SLOW_NANOS)));
}

#[test]
fn cursor_bgra_conversions_and_bounds() {
    // Monochrome 8x2 (AND rows, then XOR rows): pixels 0..3 of row 0 are
    // black, white, transparent, inverted (drawn opaque black).
    let mono = [0b0011_1111, 0xFF, 0b0101_0000, 0x00];
    let (pix, h) = cursor_bgra(POINTER_MONOCHROME, 8, 4, 1, &mono).expect("mono");
    assert_eq!(h, 2);
    assert_eq!(pix.len(), 8 * 2 * 4);
    let expected_first_four = [
        [0, 0, 0, 255],
        [255, 255, 255, 255],
        [0, 0, 0, 0],
        [0, 0, 0, 255],
    ];
    for (i, want) in expected_first_four.iter().enumerate() {
        assert_eq!(&pix[i * 4..i * 4 + 4], want);
    }
    assert_eq!(&pix[8 * 4..], &[0u8; 8 * 4]);

    // Colour: rows copied without pitch padding.
    let color = [1, 2, 3, 4, 9, 9, 5, 6, 7, 8, 9, 9];
    let (pix, h) = cursor_bgra(POINTER_COLOR, 1, 2, 6, &color).expect("color");
    assert_eq!(h, 2);
    assert_eq!(pix, vec![1, 2, 3, 4, 5, 6, 7, 8]);

    // Masked colour: mask 0 is opaque, mask 0xFF over black leaves the screen.
    let masked = [10, 20, 30, 0, 0, 0, 0, 0xFF, 1, 1, 1, 0xFF];
    let (pix, h) = cursor_bgra(POINTER_MASKED_COLOR, 3, 1, 12, &masked).expect("masked");
    assert_eq!(h, 1);
    assert_eq!(pix, vec![10, 20, 30, 255, 0, 0, 0, 0, 1, 1, 1, 255]);

    // Rejected invalid inputs.
    assert_eq!(cursor_bgra(POINTER_COLOR, 2, 2, 8, &[0; 15]), None);
    assert_eq!(cursor_bgra(POINTER_COLOR, 2, 1, 4, &[0; 8]), None);
    assert_eq!(cursor_bgra(3, 1, 1, 4, &[0; 4]), None);
    assert_eq!(cursor_bgra(POINTER_COLOR, 0, 1, 4, &[0; 4]), None);
    assert_eq!(cursor_bgra(POINTER_MONOCHROME, 8, 1, 1, &[0; 1]), None);
    assert_eq!(
        cursor_bgra(POINTER_COLOR, 5000, 1, 20000, &[0; 20000]),
        None
    );
    assert_eq!(cursor_bgra(POINTER_COLOR, -1, 1, 4, &[0; 4]), None);
}

#[test]
fn monitor_capture_state_machine_switches_cleanly() {
    let t0 = Time::from_unix(1000, 0);
    let mut st = MonitorCaptureState::new();
    assert!(st.should_poll(t0));
    assert!(!st.record_poll(t0, false));
    assert!(!st.should_poll(t0.add(FULLSCREEN_POLL_NANOS - MS)));
    assert!(st.should_poll(t0.add(FULLSCREEN_POLL_NANOS)));

    // Outside exclusive fullscreen: WGC only, never opens dup.
    assert_eq!(st.step(t0, true), CaptureStep::EmitWgc);
    assert_eq!(st.step(t0, false), CaptureStep::Idle);
    assert!(!st.is_dup_open());

    // Enter exclusive fullscreen: if WGC still yields a frame, emit it & open dup.
    let t1 = t0.add(FULLSCREEN_POLL_NANOS);
    assert!(st.record_poll(t1, true));
    assert_eq!(st.step(t1, true), CaptureStep::EmitWgcAndOpenDup);
    st.on_dup_opened();
    assert!(st.is_dup_open());

    // While dup is open under exclusive fullscreen, WGC frames are ignored and dup delivers.
    assert_eq!(st.step(t1.add(16 * MS), true), CaptureStep::AcquireDup);
    st.on_dup_frame();

    // Leave exclusive fullscreen: dup bridges while WGC has no frame yet, then first WGC frame closes it.
    let t2 = t1.add(FULLSCREEN_POLL_NANOS);
    assert!(st.record_poll(t2, false));
    assert_eq!(st.step(t2, false), CaptureStep::AcquireDup);
    assert_eq!(
        st.step(t2.add(16 * MS), true),
        CaptureStep::EmitWgcAndCloseDup
    );
    assert!(!st.is_dup_open());

    // Error backoff under exclusive fullscreen: does not spin faster than DUP_RETRY_DELAY_NANOS.
    let t3 = t2.add(FULLSCREEN_POLL_NANOS);
    st.record_poll(t3, true);
    assert_eq!(st.step(t3, false), CaptureStep::OpenAndAcquireDup);
    assert!(!st.on_dup_error(t3));
    assert_eq!(st.step(t3.add(50 * MS), false), CaptureStep::Idle);
    assert_eq!(
        st.step(t3.add(DUP_RETRY_DELAY_NANOS), false),
        CaptureStep::OpenAndAcquireDup
    );

    // Output descriptor validation & cursor quad.
    assert!(validate_duplication_desc(1920, 1080, 1, 87, 87).is_ok());
    assert!(validate_duplication_desc(1920, 1080, 2, 87, 87).is_err());
    assert!(validate_duplication_desc(1920, 1080, 1, 10, 87).is_err());
    assert!(validate_duplication_desc(0, 1080, 1, 87, 87).is_err());
    assert_eq!(
        cursor_quad(100, 200, 32, 32, 1000, 1000),
        [0.1, 0.2, 0.032, 0.032]
    );
}

// --- PR #428: tonemap_test.go ---

#[test]
fn tone_map_leaves_sdr_range_unchanged() {
    for white in [1.0, 2.5, 3.0, 6.25] {
        let mut step = 0;
        while (step as f64) * 0.01 <= TONE_KNEE {
            let v = (step as f64) * 0.01;
            let want = srgb_encode(v);
            let (r, g, b) = tone_map(v * white, v * white, v * white, white);
            assert!((r - want).abs() <= 1e-9 && g == r && b == r);
            let (r, g, b) = tone_map(v * white, v * white / 2.0, 0.0, white);
            assert!(
                (r - want).abs() <= 1e-9 && (g - srgb_encode(v / 2.0)).abs() <= 1e-9 && b == 0.0
            );
            step += 1;
        }
    }
    let (r, _, _) = tone_map(3.0, 3.0, 3.0, 3.0);
    assert!((0.95..1.0).contains(&r), "SDR white became {r}");
    assert!((srgb_encode(1.0) - 1.0).abs() <= 1e-12);
}

#[test]
fn tone_map_is_monotonic_and_compresses_highlights() {
    let mut prev = -1.0;
    for i in 0..200_000 {
        let v = (i as f64) * 0.001;
        let (r, _, _) = tone_map(v, v, v, 1.0);
        assert!(r >= prev, "not monotonic at {v}: {r} after {prev}");
        if v > TONE_KNEE {
            assert!(r > prev, "highlight detail lost at {v}");
        }
        prev = r;
    }
    let knee = srgb_encode(TONE_KNEE);
    for v in [1.5, 4.0, 12.5, 125.0, 10_000.0, TONE_MAX_INPUT] {
        let (r, g, b) = tone_map(v, v / 2.0, v / 4.0, 1.0);
        assert!(r > knee && r < 1.0);
        assert!(g < r && b < g && b > 0.0);
    }
}

#[test]
fn tone_map_has_no_nan_and_converts_scrgb_rgba16f() {
    let inf = f64::INFINITY;
    let nan = f64::NAN;
    let cases = [
        [0.0, 0.0, 0.0, 1.0],
        [0.0, 0.0, 0.0, 0.0],
        [-1.0, -0.5, 2.0, 1.0],
        [1e30, 1e30, 1e30, 1.0],
        [inf, 0.0, 0.0, 1.0],
        [inf, inf, inf, 3.0],
        [nan, 1.0, 1.0, 1.0],
        [nan, nan, nan, nan],
        [1.0, 1.0, 1.0, nan],
        [1.0, 1.0, 1.0, -2.0],
        [1.0, 1.0, 1.0, inf],
        [f64::NEG_INFINITY, 0.0, 0.0, 1.0],
    ];
    for c in cases {
        let (r, g, b) = tone_map(c[0], c[1], c[2], c[3]);
        for v in [r, g, b] {
            assert!(!v.is_nan() && (0.0..=1.0).contains(&v), "bad {v} for {c:?}");
        }
    }
    assert_eq!(tone_map(0.0, 0.0, 0.0, 1.0), (0.0, 0.0, 0.0));
    assert!(tone_map(inf, inf, inf, 1.0).0 < 1.0);
    assert_eq!(
        tone_map(1.0, 1.0, 1.0, 0.0),
        tone_map(1.0, 1.0, 1.0, DEFAULT_SDR_WHITE)
    );
    assert_eq!(sdr_white_from_milli_units(0), DEFAULT_SDR_WHITE);
    assert_eq!(sdr_white_from_milli_units(3000), 3.0);

    // Half-float round trip and CPU scRGB RGBA16F -> BGRA8 pass.
    let mut pix = Vec::new();
    let sample = [12.0_f32, 3.0, 0.75, 1.0];
    for v in sample {
        pix.extend_from_slice(&f32_to_half(v).to_le_bytes());
    }
    assert!((half_to_f32(f32_to_half(12.0)) - 12.0).abs() < 1e-3);
    assert!(half_to_f32(f32_to_half(f32::INFINITY)).is_infinite());
    let bgra = tone_map_scrgb_rgba16f_to_bgra8(&pix, 3.0).expect("bgra");
    let [wr, wg, wb] = tone_map_rgb8(12.0, 3.0, 0.75, 3.0);
    assert_eq!(bgra, vec![wb, wg, wr, 255]);
    assert_eq!(tone_map_scrgb_rgba16f_to_bgra8(&[0; 7], 3.0), None);
}
