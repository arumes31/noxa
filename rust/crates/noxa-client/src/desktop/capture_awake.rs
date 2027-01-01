//! The computer stays awake while a screen is captured (`AcquireDisplayCaptureLease`
//! and `client/frontend/src/display-capture-lease.js`).
//!
//! The lease belongs to the running capture itself, so every end of a share
//! releases it: stop, leaving, a lost connection, a failed capture, closing.

use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tracing::warn;

use super::native_capture::{
    AudioMode, AudioPacket, Camera, CaptureConfig, CaptureError, CaptureStats, CapturedFrame,
    EncoderInfo, MonitorTarget, NativeAudioSession, NativeCaptureBackend, NativeCaptureSession,
    OverlayImage, Scene, Source, WindowTarget,
};
use super::system::DisplayCapturePower;

/// A lease ends after 120 s without this, should its keeper hang.
const REFRESH: Duration = Duration::from_secs(15);

/// A [`NativeCaptureBackend`] whose captures keep the computer awake.
pub struct AwakeCaptureBackend {
    inner: Arc<dyn NativeCaptureBackend>,
    power: Arc<DisplayCapturePower>,
}

impl AwakeCaptureBackend {
    pub fn new(inner: Arc<dyn NativeCaptureBackend>, power: Arc<DisplayCapturePower>) -> Self {
        Self { inner, power }
    }
}

impl NativeCaptureBackend for AwakeCaptureBackend {
    fn supported(&self) -> bool {
        self.inner.supported()
    }

    fn monitors(&self) -> Vec<MonitorTarget> {
        self.inner.monitors()
    }

    fn windows(&self) -> Vec<WindowTarget> {
        self.inner.windows()
    }

    fn cameras(&self) -> Vec<Camera> {
        self.inner.cameras()
    }

    fn foreground_window(&self) -> u64 {
        self.inner.foreground_window()
    }

    fn window_state(&self, hwnd: u64) -> (bool, bool) {
        self.inner.window_state(hwnd)
    }

    fn thumbnails(
        &self,
        sources: &[Source],
        max_w: i32,
        max_h: i32,
        budget: Duration,
    ) -> HashMap<Source, Vec<u8>> {
        self.inner.thumbnails(sources, max_w, max_h, budget)
    }

    fn start(
        &self,
        cfg: CaptureConfig,
        on_frame: Box<dyn Fn(CapturedFrame) + Send + Sync>,
    ) -> Result<Box<dyn NativeCaptureSession>, CaptureError> {
        let session = self.inner.start(cfg, on_frame)?;
        Ok(keep_awake(session, Arc::clone(&self.power)))
    }

    fn start_audio(
        &self,
        mode: AudioMode,
        window: u64,
        on_packet: Box<dyn Fn(AudioPacket) + Send + Sync>,
    ) -> Result<Box<dyn NativeAudioSession>, CaptureError> {
        self.inner.start_audio(mode, window, on_packet)
    }
}

/// Keeps the computer and its displays awake until this capture is closed,
/// dropped or has failed. Without that protection the capture still runs.
pub fn keep_awake(
    session: Box<dyn NativeCaptureSession>,
    power: Arc<DisplayCapturePower>,
) -> Box<dyn NativeCaptureSession> {
    keep_awake_every(session, power, REFRESH)
}

fn keep_awake_every(
    session: Box<dyn NativeCaptureSession>,
    power: Arc<DisplayCapturePower>,
    refresh: Duration,
) -> Box<dyn NativeCaptureSession> {
    let inner: Arc<dyn NativeCaptureSession> = Arc::from(session);
    let failure = Arc::new(Mutex::new(None));
    let (keeper, ended) = mpsc::channel::<()>();
    let (watched, found) = (Arc::downgrade(&inner), Arc::clone(&failure));
    // Windows answers a request for power on another thread: never wait for it here.
    let thread = std::thread::Builder::new()
        .name("noxa-capture-awake".to_owned())
        .spawn(move || {
            let mut lease: Option<String> = None;
            let mut warned = false;
            loop {
                {
                    // A capture that broke while nobody asks for its error.
                    let mut found = found.lock().unwrap_or_else(PoisonError::into_inner);
                    if found.is_none() {
                        *found = watched.upgrade().and_then(|s| s.take_failure());
                    }
                    if found.is_some() {
                        break;
                    }
                }
                // Sleep ends every lease; the capture that goes on gets a new one.
                if let Some(id) = lease.take_if(|id| power.refresh(id).is_err()) {
                    let _ = power.release(&id);
                }
                if lease.is_none() {
                    match power.acquire() {
                        Ok(id) => lease = Some(id),
                        Err(error) if !warned => {
                            warned = true;
                            warn!(%error, "the computer can sleep during this screen share");
                        }
                        Err(_) => {}
                    }
                }
                if ended.recv_timeout(refresh) != Err(RecvTimeoutError::Timeout) {
                    break;
                }
            }
            if let Some(id) = lease
                && let Err(error) = power.release(&id)
            {
                warn!(%error, "the end of a screen share did not let the computer sleep");
            }
        });
    if let Err(error) = thread {
        warn!(%error, "the computer can sleep during this screen share");
    }
    Box::new(AwakeSession {
        inner,
        failure,
        keeper: Mutex::new(Some(keeper)),
    })
}

struct AwakeSession {
    inner: Arc<dyn NativeCaptureSession>,
    /// An error that the keeper found first.
    failure: Arc<Mutex<Option<CaptureError>>>,
    /// Dropping it ends the keeper, which releases the lease.
    keeper: Mutex<Option<Sender<()>>>,
}

impl AwakeSession {
    fn let_sleep(&self) {
        *self.keeper.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

impl NativeCaptureSession for AwakeSession {
    fn request_keyframe(&self) {
        self.inner.request_keyframe();
    }

    fn set_paused(&self, paused: bool) {
        self.inner.set_paused(paused);
    }

    fn set_fps(&self, fps: i32) {
        self.inner.set_fps(fps);
    }

    fn set_bitrate(&self, bitrate: i64) {
        self.inner.set_bitrate(bitrate);
    }

    fn set_max_size(&self, max_w: i32, max_h: i32) {
        self.inner.set_max_size(max_w, max_h);
    }

    fn set_scene(&self, scene: Scene, overlays: Vec<OverlayImage>) {
        self.inner.set_scene(scene, overlays);
    }

    fn info(&self) -> EncoderInfo {
        self.inner.info()
    }

    fn stats(&self) -> CaptureStats {
        self.inner.stats()
    }

    fn take_failure(&self) -> Option<CaptureError> {
        let mut found = self.failure.lock().unwrap_or_else(PoisonError::into_inner);
        let failure = found.take().or_else(|| self.inner.take_failure());
        if failure.is_some() {
            self.let_sleep();
        }
        failure
    }

    fn preview(&self, max_w: i32, max_h: i32) -> Option<OverlayImage> {
        self.inner.preview(max_w, max_h)
    }

    fn close(&self) {
        // First: closing waits for the encoder and could hang with its driver.
        self.let_sleep();
        self.inner.close();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Instant;

    use super::*;
    use crate::desktop::{CaptureBoost, DisplayCapturePowerBackend, PriorityBoostBackend};

    /// What Windows was asked for: a bit for the display, one for the system.
    #[derive(Default)]
    struct Requests {
        held: AtomicU64,
        sleeps: AtomicU64,
        boosted: AtomicBool,
    }

    impl DisplayCapturePowerBackend for Requests {
        fn create(&self) -> Result<usize, String> {
            Ok(1)
        }
        fn set(&self, _: usize, kind: u32) -> Result<(), String> {
            self.held.fetch_or(1 << kind, Ordering::SeqCst);
            Ok(())
        }
        fn clear(&self, _: usize, kind: u32) -> Result<(), String> {
            self.held.fetch_and(!(1 << kind), Ordering::SeqCst);
            Ok(())
        }
        fn close(&self, _: usize) -> Result<(), String> {
            Ok(())
        }
        fn state(&self) -> Result<(u64, bool), String> {
            Ok((self.sleeps.load(Ordering::SeqCst), false))
        }
        fn shutdown(&self) -> Result<(), String> {
            Ok(())
        }
    }

    impl PriorityBoostBackend for Requests {
        fn apply(&self, on: bool) -> Result<(), String> {
            self.boosted.store(on, Ordering::SeqCst);
            Ok(())
        }
    }

    #[derive(Default)]
    struct Capture {
        broken: AtomicBool,
        closed: AtomicBool,
    }

    impl NativeCaptureSession for Arc<Capture> {
        fn request_keyframe(&self) {}
        fn set_paused(&self, _: bool) {}
        fn set_fps(&self, _: i32) {}
        fn set_bitrate(&self, _: i64) {}
        fn set_max_size(&self, _: i32, _: i32) {}
        fn set_scene(&self, _: Scene, _: Vec<OverlayImage>) {}
        fn info(&self) -> EncoderInfo {
            EncoderInfo::default()
        }
        fn stats(&self) -> CaptureStats {
            CaptureStats::default()
        }
        fn take_failure(&self) -> Option<CaptureError> {
            let broken = self.broken.swap(false, Ordering::SeqCst);
            broken.then(|| CaptureError::Backend("the driver crashed".to_owned()))
        }
        fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    struct Fixture {
        requests: Arc<Requests>,
        power: Arc<DisplayCapturePower>,
        capture: Arc<Capture>,
    }

    impl Fixture {
        fn new() -> Self {
            let requests = Arc::new(Requests::default());
            let boost = CaptureBoost::new(Arc::clone(&requests) as _);
            let power = DisplayCapturePower::with_boost(Arc::clone(&requests) as _, boost);
            Self {
                requests,
                power: Arc::new(power),
                capture: Arc::default(),
            }
        }

        fn share(&self, refresh: Duration) -> Box<dyn NativeCaptureSession> {
            let capture = Box::new(Arc::clone(&self.capture));
            let session = keep_awake_every(capture, Arc::clone(&self.power), refresh);
            self.wait(true, "a share keeps the computer awake");
            session
        }

        fn wait(&self, awake: bool, what: &str) {
            let end = Instant::now() + Duration::from_secs(10);
            let expected = (if awake { 0b11 } else { 0 }, awake);
            let now = || {
                let held = self.requests.held.load(Ordering::SeqCst);
                (held, self.requests.boosted.load(Ordering::SeqCst))
            };
            while now() != expected {
                assert!(Instant::now() < end, "{what}: {:?}", now());
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    const NEVER: Duration = Duration::from_secs(3600);
    const OFTEN: Duration = Duration::from_millis(5);

    #[test]
    fn closing_or_dropping_a_share_lets_the_computer_sleep() {
        let f = Fixture::new();
        let session = f.share(NEVER);
        session.close();
        f.wait(false, "after close");
        assert!(f.capture.closed.load(Ordering::SeqCst));
        drop(f.share(NEVER));
        f.wait(false, "after drop");
    }

    #[test]
    fn a_second_share_keeps_the_computer_awake_when_the_first_ends() {
        let f = Fixture::new();
        let (first, second) = (f.share(NEVER), f.share(NEVER));
        let end = Instant::now() + Duration::from_secs(10);
        while f.power.active_lease_count() != 2 {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(2));
        }
        first.close();
        while f.power.active_lease_count() != 1 {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(2));
        }
        f.wait(true, "one share is left");
        second.close();
        f.wait(false, "after the last one");
    }

    #[test]
    fn a_broken_capture_lets_the_computer_sleep_and_still_tells_its_error() {
        let f = Fixture::new();
        // Nobody asks for the error.
        let session = f.share(OFTEN);
        f.capture.broken.store(true, Ordering::SeqCst);
        f.wait(false, "after the failure");
        assert!(session.take_failure().is_some());
        assert!(session.take_failure().is_none());
        // The owner asks first.
        let session = f.share(NEVER);
        f.capture.broken.store(true, Ordering::SeqCst);
        assert!(session.take_failure().is_some());
        f.wait(false, "after the error was taken");
    }

    #[test]
    fn a_share_runs_on_when_windows_refuses_to_stay_awake() {
        let capture = Arc::new(Capture::default());
        let session = keep_awake_every(
            Box::new(Arc::clone(&capture)),
            Arc::new(DisplayCapturePower::unsupported()),
            OFTEN,
        );
        std::thread::sleep(OFTEN * 5);
        assert!(session.take_failure().is_none());
        assert!(!capture.closed.load(Ordering::SeqCst));
        session.close();
        assert!(capture.closed.load(Ordering::SeqCst));
    }

    #[test]
    fn a_share_that_outlives_sleep_keeps_the_computer_awake_again() {
        let f = Fixture::new();
        let _session = f.share(OFTEN);
        // Windows drops the requests when it sleeps.
        f.requests.held.store(0, Ordering::SeqCst);
        f.requests.sleeps.fetch_add(1, Ordering::SeqCst);
        f.wait(true, "after waking up");
        f.power.shutdown().unwrap();
        f.wait(false, "after the app was closed");
        std::thread::sleep(OFTEN * 5);
        f.wait(
            false,
            "a share that is still open changes nothing after that",
        );
    }
}
