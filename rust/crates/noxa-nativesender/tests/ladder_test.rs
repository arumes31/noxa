use noxa_gocompat_time::Time;
use noxa_nativesender::{Ladder, Level, MIN_BITRATE, UPGRADE_HOLD_NANOS};

#[test]
fn ladder_steps_bitrate_then_fps_then_resolution() {
    let top = Level {
        max_width: 1920,
        max_height: 1080,
        fps: 60,
        bitrate: 8_000_000,
    };
    let mut l = Ladder::new(top, 8_000_000);
    let now = Time::from_unix(0, 0);
    assert_eq!(l.update(20_000_000, now), top);

    let got = l.update(7_000_000, now);
    assert_eq!(got.fps, 60);
    assert_eq!(got.max_height, 1080);
    assert_eq!(got.bitrate, 5_950_000);

    let got = l.update(3_000_000, now);
    assert_eq!(got.fps, 30);
    assert_eq!(got.max_height, 1080);

    let got = l.update(1_500_000, now);
    assert_eq!(got.fps, 30);
    assert_eq!(got.max_height, 720);
    assert_eq!(got.max_width, 1280);

    let got = l.update(100_000, now);
    assert_eq!(got.bitrate, MIN_BITRATE);
}

#[test]
fn ladder_upgrade_needs_sustained_headroom() {
    let top = Level {
        max_width: 1920,
        max_height: 1080,
        fps: 60,
        bitrate: 8_000_000,
    };
    let mut l = Ladder::new(top, 1_000_000);
    let start = Time::from_unix(0, 0);
    assert_eq!(l.current().max_height, 720);
    assert_eq!(l.current().fps, 30);

    // Just above 1080p threshold: no headroom, stay at 720p.
    assert_eq!(l.update(2_200_000, start).max_height, 720);

    // Enough headroom but not long enough.
    l.update(3_500_000, start);
    let mid = l.update(3_500_000, start.add(UPGRADE_HOLD_NANOS / 2));
    assert_eq!(mid.max_height, 720);
    assert_eq!(mid.bitrate, 2_975_000);

    let upgraded = l.update(3_500_000, start.add(UPGRADE_HOLD_NANOS));
    assert_eq!(upgraded.max_height, 1080);
    assert_eq!(upgraded.fps, 30);

    // A dip resets the hold.
    l.update(20_000_000, start.add(UPGRADE_HOLD_NANOS));
    l.update(3_000_000, start.add(UPGRADE_HOLD_NANOS + 1_000_000_000));
    let after_dip = l.update(20_000_000, start.add(UPGRADE_HOLD_NANOS + 2_000_000_000));
    assert_eq!(after_dip.fps, 30);
}

#[test]
fn ladder_respects_user_profile() {
    let profile = Level {
        max_width: 1280,
        max_height: 720,
        fps: 30,
        bitrate: 2_500_000,
    };
    let mut l = Ladder::new(profile, 2_500_000);
    assert_eq!(l.update(50_000_000, Time::from_unix(0, 0)), profile);
}
