//! Exclusive-fullscreen DXGI Desktop Duplication fallback state machine,
//! reopen backoff and cursor shape conversion. Ported from PR #428
//! (`duplication.go` and pure state transitions of `duplication_windows.go`).

use noxa_gocompat_time::Time;

/// Number of fast retry attempts during a mode switch / alt-tab before
/// dropping to the slow retry interval.
pub const DUP_RETRY_BURST: usize = 20;
/// Fast retry delay (250 ms).
pub const DUP_RETRY_DELAY_NANOS: i64 = 250_000_000;
/// Slow retry delay after the burst is exhausted (5 s).
pub const DUP_RETRY_SLOW_NANOS: i64 = 5_000_000_000;
/// How often a monitor share polls Windows for an exclusive-fullscreen app
/// (500 ms).
pub const FULLSCREEN_POLL_NANOS: i64 = 500_000_000;

/// `DXGI_OUTDUPL_POINTER_SHAPE_TYPE` constants.
pub const POINTER_MONOCHROME: u32 = 1;
pub const POINTER_COLOR: u32 = 2;
pub const POINTER_MASKED_COLOR: u32 = 4;

/// Bounds how often a lost or refused Desktop Duplication is reopened (mode
/// switch, alt-tab, secure desktop): [`DUP_RETRY_BURST`] attempts
/// [`DUP_RETRY_DELAY_NANOS`] apart cover a mode switch, later ones come every
/// [`DUP_RETRY_SLOW_NANOS`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DupRetry {
    failures: usize,
    next: Time,
}

impl DupRetry {
    pub const fn new() -> Self {
        Self {
            failures: 0,
            next: Time::from_unix(-62_135_596_800, 0),
        }
    }

    /// Reports whether an attempt is allowed at `now` (`!now.Before(r.next)`).
    pub const fn due(&self, now: Time) -> bool {
        now.sub(self.next) >= 0
    }

    /// Records a failed reopen attempt at `now` and schedules the next retry.
    pub fn failed(&mut self, now: Time) {
        self.failures = self.failures.saturating_add(1);
        let delay = if self.failures >= DUP_RETRY_BURST {
            DUP_RETRY_SLOW_NANOS
        } else {
            DUP_RETRY_DELAY_NANOS
        };
        self.next = now.add(delay);
    }

    /// Resets failure state after a successful frame or fallback exit.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Consecutive failure count since the last reset.
    pub const fn failures(&self) -> usize {
        self.failures
    }

    /// True on the exact failure that exhausted the fast burst (used to log
    /// once that Desktop Duplication is unavailable).
    pub const fn hit_burst_limit(&self) -> bool {
        self.failures == DUP_RETRY_BURST
    }
}

/// Converts a Desktop Duplication pointer shape (`w x h`, rows of `pitch`
/// bytes) to straight-alpha BGRA of `w x out_h` pixels; returns `None` for a
/// shape it cannot read.
///
/// shortcut: pixels that invert the screen (text cursor) are drawn opaque
/// black instead; upgrade to a blend with the desktop if inverted cursors
/// matter.
pub fn cursor_bgra(kind: u32, w: i64, h: i64, pitch: i64, data: &[u8]) -> Option<(Vec<u8>, usize)> {
    if w <= 0 || h <= 0 || w > 1024 || h > 2048 || pitch <= 0 {
        return None;
    }
    let w_usize = usize::try_from(w).ok()?;
    let h_usize = usize::try_from(h).ok()?;
    let pitch_usize = usize::try_from(pitch).ok()?;
    if data.len() < pitch_usize.checked_mul(h_usize)? {
        return None;
    }
    match kind {
        POINTER_MONOCHROME => {
            // A 1 bpp AND mask above a 1 bpp XOR mask.
            let out_h = h_usize / 2;
            if out_h == 0 || pitch_usize < w_usize.div_ceil(8) {
                return None;
            }
            let mut pix = vec![0u8; w_usize * out_h * 4];
            for y in 0..out_h {
                for x in 0..w_usize {
                    let bit = 0x80u8 >> (x % 8);
                    let and = (data[y * pitch_usize + x / 8] & bit) != 0;
                    let xor = (data[(y + out_h) * pitch_usize + x / 8] & bit) != 0;
                    let o = &mut pix[(y * w_usize + x) * 4..(y * w_usize + x) * 4 + 4];
                    if !and && xor {
                        o.copy_from_slice(&[255, 255, 255, 255]);
                    } else if !and || xor {
                        // Black, or inverted drawn opaque black.
                        o[3] = 255;
                    }
                }
            }
            Some((pix, out_h))
        }
        POINTER_COLOR | POINTER_MASKED_COLOR => {
            let row = w_usize * 4;
            if pitch_usize < row {
                return None;
            }
            let mut pix = vec![0u8; row * h_usize];
            for y in 0..h_usize {
                pix[y * row..(y + 1) * row]
                    .copy_from_slice(&data[y * pitch_usize..y * pitch_usize + row]);
            }
            if kind == POINTER_MASKED_COLOR {
                // Alpha is a mask: 0 replaces the screen, 0xFF XORs it
                // (black: unchanged).
                for px in pix.as_chunks_mut::<4>().0 {
                    if px[3] != 0 && (px[0] | px[1] | px[2]) == 0 {
                        px[3] = 0;
                    } else {
                        px[3] = 255;
                    }
                }
            }
            Some((pix, h_usize))
        }
        _ => None,
    }
}

/// Validates a `DXGI_OUTDUPL_DESC` against PR #428's limits: unrotated
/// (`rotation <= 1`), matching pixel format, and non-zero dimensions.
pub fn validate_duplication_desc(
    width: u32,
    height: u32,
    rotation: u32,
    format: u32,
    want_format: u32,
) -> Result<(), String> {
    if rotation > 1 || format != want_format || width == 0 || height == 0 {
        return Err(format!(
            "desktop duplication: unsupported output (rotation {rotation}, format {format})"
        ));
    }
    Ok(())
}

/// Normalized `[x, y, w, h]` quad rectangle for drawing a cursor texture over
/// a `frame_w x frame_h` frame, matching `painter.paint` in PR #428.
pub fn cursor_quad(
    x: i32,
    y: i32,
    cursor_w: i32,
    cursor_h: i32,
    frame_w: i32,
    frame_h: i32,
) -> [f32; 4] {
    if frame_w <= 0 || frame_h <= 0 {
        return [0.0; 4];
    }
    let fw = frame_w as f32;
    let fh = frame_h as f32;
    [
        x as f32 / fw,
        y as f32 / fh,
        cursor_w as f32 / fw,
        cursor_h as f32 / fh,
    ]
}

/// Action decided by [`MonitorCaptureState::step`] for one capture tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStep {
    /// Emit the WGC frame; keep duplication closed.
    EmitWgc,
    /// Emit the WGC frame and open Desktop Duplication for subsequent ticks.
    EmitWgcAndOpenDup,
    /// Emit the WGC frame and close the now-unneeded Desktop Duplication.
    EmitWgcAndCloseDup,
    /// Open Desktop Duplication (if due) and acquire a frame from it.
    OpenAndAcquireDup,
    /// Acquire a frame from the already-open Desktop Duplication (bridging
    /// until the first WGC frame arrives after exclusive fullscreen ends).
    AcquireDup,
    /// Nothing to emit on this tick.
    Idle,
}

/// Pure state machine mirroring `monitorCapture` in PR #428's
/// `duplication_windows.go`: WGC stays primary, Desktop Duplication opens
/// lazily only while an exclusive-fullscreen game owns the shared monitor,
/// bridges until the first WGC frame returns, and backs off bounded by
/// [`DupRetry`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MonitorCaptureState {
    polled: Time,
    exclusive: bool,
    dup_open: bool,
    retry: DupRetry,
}

impl MonitorCaptureState {
    pub const fn new() -> Self {
        Self {
            polled: Time::from_unix(-62_135_596_800, 0),
            exclusive: false,
            dup_open: false,
            retry: DupRetry::new(),
        }
    }

    pub const fn is_exclusive(&self) -> bool {
        self.exclusive
    }

    pub const fn is_dup_open(&self) -> bool {
        self.dup_open
    }

    pub const fn retry(&self) -> &DupRetry {
        &self.retry
    }

    /// Returns whether the exclusive-fullscreen status should be re-polled at
    /// `now` (at most once every [`FULLSCREEN_POLL_NANOS`]).
    pub const fn should_poll(&self, now: Time) -> bool {
        now.sub(self.polled) >= FULLSCREEN_POLL_NANOS
    }

    /// Records the polled exclusive-fullscreen state at `now` and returns
    /// `true` if the state changed.
    pub fn record_poll(&mut self, now: Time, exclusive: bool) -> bool {
        self.polled = now;
        let changed = exclusive != self.exclusive;
        self.exclusive = exclusive;
        changed
    }

    /// Decides what to do on one tick given whether WGC delivered a frame.
    /// When `wgc_available` is true, WGC frames are used only if we are not
    /// in exclusive fullscreen or no duplication is currently open.
    pub fn step(&mut self, now: Time, wgc_available: bool) -> CaptureStep {
        let use_wgc = wgc_available && (!self.exclusive || !self.dup_open);
        if use_wgc {
            if self.exclusive {
                if !self.dup_open && self.retry.due(now) {
                    return CaptureStep::EmitWgcAndOpenDup;
                }
                return CaptureStep::EmitWgc;
            }
            if self.dup_open {
                self.dup_open = false;
                self.retry.reset();
                return CaptureStep::EmitWgcAndCloseDup;
            }
            self.retry.reset();
            return CaptureStep::EmitWgc;
        }
        if self.exclusive {
            if !self.dup_open {
                if self.retry.due(now) {
                    return CaptureStep::OpenAndAcquireDup;
                }
                return CaptureStep::Idle;
            }
            return CaptureStep::AcquireDup;
        }
        if self.dup_open {
            return CaptureStep::AcquireDup;
        }
        CaptureStep::Idle
    }

    /// Marks Desktop Duplication as successfully opened.
    pub fn on_dup_opened(&mut self) {
        self.dup_open = true;
    }

    /// Marks Desktop Duplication as having delivered a frame (resets backoff).
    pub fn on_dup_frame(&mut self) {
        self.retry.reset();
    }

    /// Marks Desktop Duplication open or acquire failure (closes dup and
    /// advances backoff). Returns `true` if the fast burst was just exhausted.
    pub fn on_dup_error(&mut self, now: Time) -> bool {
        self.dup_open = false;
        self.retry.failed(now);
        self.retry.hit_burst_limit()
    }
}
