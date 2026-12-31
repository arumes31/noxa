//! Deterministic per-frame animation clock and effect evaluators.
//!
//! Ported from `client/frontend/src/animation-clock.js`, `speaking-avatar.js`,
//! `speaking-avatar.css`, `style.css`, and `updater.css`, with full reduced-motion
//! compliance (ADR-005).

use std::f64::consts::{PI, TAU};
use std::sync::OnceLock;

use egui::Color32;

/// Ambient decorative animation cadence (`animation-clock.js`).
pub const ANIMATION_FPS: f32 = 30.0;

/// Nominal milliseconds per paced ambient frame (`1000 / 30`).
pub const ANIMATION_FRAME_MS: f32 = 1000.0 / ANIMATION_FPS;

/// Nominal seconds per paced ambient frame (`1.0 / 30.0`), used for tick accumulation.
pub const ANIMATION_FRAME_SECS: f64 = 1.0 / (ANIMATION_FPS as f64);

/// Timer jitter slack in milliseconds (`animation-clock.js`).
pub const ANIMATION_FRAME_SLACK_MS: f32 = 4.0;

/// Effective wake-up scheduling interval in seconds (`(33.33 - 4.0) / 1000`).
///
/// Used only when scheduling the next wake-up timer (`request_repaint_after`)
/// so OS timer jitter does not drop a valid frame, without inflating tick cadence.
pub const PACED_FRAME_INTERVAL_SECS: f64 =
    ((ANIMATION_FRAME_MS - ANIMATION_FRAME_SLACK_MS) / 1000.0) as f64;

/// `speaking-avatar.css`: `1.1s ease-in-out infinite alternate`.
pub const SPEAKING_LIGHT_PERIOD_SECS: f64 = 1.1;

/// `speaking-avatar.js`: `now / 1000 * 1.3` plasma speed multiplier.
pub const SPEAKING_PLASMA_SPEED: f64 = 1.3;

/// `speaking-avatar.js`: static plasma phase used when `prefers-reduced-motion` is active.
pub const SPEAKING_PLASMA_REDUCED_PHASE: f64 = 0.9;

/// `style.css`: `talk-pulse 1.2s ease-in-out infinite`.
pub const TALK_BANNER_PULSE_SECS: f64 = 1.2;

/// `style.css`: `member-connecting-wave 1.6s linear infinite`.
pub const MEMBER_CONNECTING_WAVE_SECS: f64 = 1.6;

/// `style.css`: toast enter animation duration (`0.15s ease`, rise only — `REVIEW-584-585.md` #12).
pub const TOAST_ENTER_SECS: f32 = 0.15;

/// `style.css`: toast exit animation duration (`0.30s ease`).
pub const TOAST_EXIT_SECS: f32 = 0.30;

/// `style.css`: toast horizontal slide offset (`0px`, rise-only entry).
pub const TOAST_SLIDE_PX: f32 = 0.0;

/// `updater.css`: download bloom duration (`540ms`).
pub const UPDATE_BLOOM_SECS: f32 = 0.54;

/// `update-logo.js`: cubic-out progress tween duration (`420ms`).
pub const UPDATE_LOGO_TWEEN_SECS: f32 = 0.42;

/// `update-logo.js`: fraction of download progress allocated to voice bars (`0.18`).
pub const UPDATE_LOGO_BAR_SHARE: f32 = 0.18;

/// `update-logo.js`: progress window width per body packet (`0.10`).
pub const UPDATE_LOGO_PACKET_WINDOW: f32 = 0.10;

/// `connect-splash.js`: quip rotation interval (`2400ms`).
pub const CONNECT_SPLASH_QUIP_SECS: f32 = 2.4;

/// `connect-splash.js`: minimum visible duration on successful connect (`3000ms`).
pub const CONNECT_SPLASH_MIN_VISIBLE_SECS: f32 = 3.0;

/// `connect-splash.css`: fade-in duration (`220ms`).
pub const CONNECT_SPLASH_IN_SECS: f32 = 0.22;

/// `connect-splash.css`: fade-out duration (`260ms`).
pub const CONNECT_SPLASH_OUT_SECS: f32 = 0.26;

/// `connect-splash.css`: quip swap slide-in duration (`320ms`).
pub const CONNECT_QUIP_SWAP_SECS: f32 = 0.32;

/// `update-intro.js`: full post-update intro duration (`4500ms`).
pub const UPDATE_INTRO_DURATION_SECS: f32 = 4.5;

/// `update-intro.js`: reduced-motion post-update intro duration (`1200ms`).
pub const UPDATE_INTRO_REDUCED_DURATION_SECS: f32 = 1.2;

/// `connect-splash.css`: C20 logo slide delay (`1300ms`) and duration (`700ms`).
pub const UPDATE_INTRO_SLIDE_DELAY_SECS: f32 = 1.3;
pub const UPDATE_INTRO_SLIDE_DUR_SECS: f32 = 0.7;

/// `connect-splash.css`: C20 staggered `n o X a` letter delays and reveal duration.
pub const UPDATE_INTRO_LETTER_DELAYS_SECS: [f32; 4] = [1.60, 1.68, 1.76, 1.84];
pub const UPDATE_INTRO_LETTER_DUR_SECS: f32 = 0.52;

/// `call-connection.css`: `call-link-spin 1.4s linear infinite`.
pub const CALL_LINK_SPIN_SECS: f64 = 1.4;

/// `style.css`: per-member E2EE media key spin (`1.0s linear infinite`).
pub const MEMBER_KEY_SPIN_SECS: f64 = 1.0;

/// `arctic-settings.css`: `w8c-fade-in 150ms ease`.
pub const MODAL_FADE_IN_SECS: f32 = 0.15;

/// Number of rotating playful connect quips (`connect-messages.js`).
pub const CONNECT_QUIP_COUNT: usize = 56;

/// Deterministic animation clock driven by explicit frame deltas (`dt_secs`).
///
/// Using an explicit clock (rather than reading wall-clock time internally)
/// guarantees reproducible headless tests and exact frame pacing.
#[derive(Debug, Clone, PartialEq)]
pub struct AnimationClock {
    elapsed_secs: f64,
    paced_accumulator_secs: f64,
    frame_count: u64,
    paced_tick_count: u64,
    reduce_motion: bool,
}

impl Default for AnimationClock {
    fn default() -> Self {
        Self::new(false)
    }
}

impl AnimationClock {
    /// Create a new clock starting at `0.0` seconds.
    pub const fn new(reduce_motion: bool) -> Self {
        Self {
            elapsed_secs: 0.0,
            paced_accumulator_secs: 0.0,
            frame_count: 0,
            paced_tick_count: 0,
            reduce_motion,
        }
    }

    /// Enable or disable reduced-motion mode.
    pub fn set_reduce_motion(&mut self, reduce_motion: bool) {
        self.reduce_motion = reduce_motion;
    }

    /// Whether reduced-motion mode is currently active.
    pub const fn reduce_motion(&self) -> bool {
        self.reduce_motion
    }

    /// Total accumulated elapsed time in seconds.
    pub const fn elapsed_secs(&self) -> f64 {
        self.elapsed_secs
    }

    /// Total frames advanced.
    pub const fn frame_count(&self) -> u64 {
        self.frame_count
    }

    /// Total 30 FPS paced ambient ticks elapsed.
    pub const fn paced_tick_count(&self) -> u64 {
        self.paced_tick_count
    }

    /// Advance the clock by `dt_secs` (clamped to `[0.0, 1.0]` to guard against
    /// NaN, negative values, or system sleep spikes).
    ///
    /// Returns `true` when one or more 30 FPS paced ambient ticks elapsed.
    pub fn advance(&mut self, dt_secs: f32) -> bool {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            f64::from(dt_secs.min(1.0))
        } else {
            0.0
        };
        self.frame_count = self.frame_count.saturating_add(1);
        self.elapsed_secs += dt;
        self.paced_accumulator_secs += dt;

        // Guard against floating-point representation error on exact multiples like `1.0 / 30.0`.
        const EPS: f64 = 1e-9;
        if self.paced_accumulator_secs + EPS >= ANIMATION_FRAME_SECS {
            let ticks = ((self.paced_accumulator_secs + EPS) / ANIMATION_FRAME_SECS).floor() as u64;
            let advanced = ticks.max(1);
            self.paced_tick_count = self.paced_tick_count.saturating_add(advanced);
            self.paced_accumulator_secs =
                (self.paced_accumulator_secs - (advanced as f64) * ANIMATION_FRAME_SECS).max(0.0);
            true
        } else {
            false
        }
    }

    /// Evaluate the speaking avatar animation state for the current instant.
    pub fn speaking_ring(&self) -> SpeakingRingState {
        SpeakingRingState::evaluate(self.elapsed_secs, self.reduce_motion)
    }

    /// Evaluate the unread / talk-banner pulse for the current instant.
    pub fn unread_pulse(&self) -> UnreadPulse {
        UnreadPulse::evaluate(self.elapsed_secs, self.reduce_motion)
    }

    /// Evaluate a connecting-member shimmer phase in `[0.0, 1.0]`.
    pub fn connecting_wave_phase(&self) -> f32 {
        if self.reduce_motion {
            0.5
        } else {
            ((self.elapsed_secs % MEMBER_CONNECTING_WAVE_SECS) / MEMBER_CONNECTING_WAVE_SECS) as f32
        }
    }
}

/// Evaluate CSS `cubic-bezier(p1x, p1y, p2x, p2y)` for `x` in `0.0..=1.0`.
pub fn cubic_bezier(p1x: f64, p1y: f64, p2x: f64, p2y: f64, x: f64) -> f32 {
    let x = if x.is_finite() {
        x.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let bez = |p1: f64, p2: f64, u: f64| {
        3.0 * p1 * u * (1.0 - u).powi(2) + 3.0 * p2 * u * u * (1.0 - u) + u.powi(3)
    };
    let (mut lo, mut hi) = (0.0_f64, 1.0_f64);
    for _ in 0..24 {
        let mid = 0.5 * (lo + hi);
        if bez(p1x, p2x, mid) < x {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    bez(p1y, p2y, 0.5 * (lo + hi)) as f32
}

/// Evaluate CSS `cubic-bezier(0.25, 0.1, 0.25, 1.0)` (`ease`) for `x` in `0.0..=1.0`.
pub fn cubic_bezier_ease(x: f64) -> f32 {
    cubic_bezier(0.25, 0.1, 0.25, 1.0, x)
}

/// Evaluate CSS `cubic-bezier(0.0, 0.0, 0.58, 1.0)` (`ease-out`) for `x` in `0.0..=1.0`.
pub fn cubic_bezier_ease_out(x: f64) -> f32 {
    cubic_bezier(0.0, 0.0, 0.58, 1.0, x)
}

/// Evaluate CSS `cubic-bezier(0.42, 0.0, 0.58, 1.0)` (`ease-in-out`) for `x` in `0.0..=1.0`.
pub fn cubic_bezier_ease_in_out(x: f64) -> f32 {
    cubic_bezier(0.42, 0.0, 0.58, 1.0, x)
}

/// CSS `animation-direction: alternate` with `ease-in-out`: `0 -> 1 -> 0`, one way per `period_secs`.
pub fn alternate_ease_in_out(elapsed_secs: f64, period_secs: f64) -> f32 {
    if !elapsed_secs.is_finite() || !period_secs.is_finite() || period_secs <= 0.0 {
        return 0.0;
    }
    let t = (elapsed_secs.max(0.0) / period_secs) % 2.0;
    let x = if t > 1.0 { 2.0 - t } else { t };
    cubic_bezier_ease_in_out(x)
}

/// Apply CSS `filter: brightness(b) saturate(s)` to an sRGB color (unmultiplying alpha first).
pub fn css_filter_brightness_saturate(col: Color32, brightness: f32, saturate: f32) -> Color32 {
    let [ur, ug, ub, ua] = col.to_srgba_unmultiplied();
    let brightness = if brightness.is_finite() {
        brightness.max(0.0)
    } else {
        1.0
    };
    let saturate = if saturate.is_finite() {
        saturate.max(0.0)
    } else {
        1.0
    };
    let [r, g, b] = [ur, ug, ub].map(|v| f32::from(v) * brightness);
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let channel = |v: f32| (luma + (v - luma) * saturate).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgba_unmultiplied(channel(r), channel(g), channel(b), ua)
}

/// Evaluated state of the speaking avatar light and plasma halo (`speaking-avatar.js` / `.css`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpeakingRingState {
    /// Normalized alternate ease-in-out phase `[0.0, 1.0]` (`0.5` under reduced motion).
    pub light_phase: f32,
    /// CSS brightness multiplier (`1.12..=1.32`, static `1.22` under reduced motion).
    pub brightness: f32,
    /// CSS saturation multiplier (`1.04..=1.12`, static `1.08` under reduced motion).
    pub saturate: f32,
    /// Plasma wave clock (`elapsed * 1.3`, static `0.9` under reduced motion).
    pub plasma_time: f64,
    /// Outer glow intensity `[0.4, 0.75]`.
    pub glow_alpha: f32,
}

impl SpeakingRingState {
    /// Evaluate the speaking ring at `elapsed_secs`.
    pub fn evaluate(elapsed_secs: f64, reduce_motion: bool) -> Self {
        let elapsed = if elapsed_secs.is_finite() && elapsed_secs > 0.0 {
            elapsed_secs
        } else {
            0.0
        };
        let light_phase = if reduce_motion {
            0.5
        } else {
            alternate_ease_in_out(elapsed, SPEAKING_LIGHT_PERIOD_SECS)
        };
        let plasma_time = if reduce_motion {
            SPEAKING_PLASMA_REDUCED_PHASE
        } else {
            elapsed * SPEAKING_PLASMA_SPEED
        };
        Self {
            light_phase,
            brightness: 1.12 + 0.20 * light_phase,
            saturate: 1.04 + 0.08 * light_phase,
            plasma_time,
            glow_alpha: 0.45 + 0.25 * light_phase,
        }
    }

    /// Modulate an avatar's base fill color with the current brightness/saturation phase.
    pub fn modulate_avatar(&self, base: Color32) -> Color32 {
        css_filter_brightness_saturate(base, self.brightness, self.saturate)
    }

    /// Evaluate the speaking plasma ring radius at `angle_rad` (`speaking-avatar.js` `drawPlasma`).
    pub fn plasma_radius(&self, angle_rad: f64) -> f32 {
        let t = self.plasma_time;
        let pulse = 0.5 + 0.32 * (6.3 * t).sin() + 0.18 * (10.1 * t + 0.7).sin();
        let r = 16.2
            + 1.1 * (9.0 * angle_rad + t * 5.0).sin()
            + 0.65 * (13.0 * angle_rad - t * 6.4).sin()
            + 0.45 * (5.0 * angle_rad + t * 2.3).sin()
            + 0.7 * angle_rad.cos().powi(2) * pulse;
        r as f32
    }

    /// Sample `steps` points around the plasma ring scaled around `center` for a given avatar radius.
    pub fn sample_ring_points(
        &self,
        center: egui::Pos2,
        avatar_radius: f32,
        steps: usize,
    ) -> Vec<egui::Pos2> {
        let steps = steps.max(8);
        let safe_r = if avatar_radius.is_finite() && avatar_radius > 0.0 {
            avatar_radius
        } else {
            13.0
        };
        let scale = safe_r / 13.0;
        (0..=steps)
            .map(|i| {
                let angle = (i as f64 / steps as f64) * TAU;
                let dist = self.plasma_radius(angle) * scale;
                egui::pos2(
                    center.x + (angle.cos() as f32) * dist,
                    center.y + (angle.sin() as f32) * dist,
                )
            })
            .collect()
    }

    /// Sample one of the 4 swaying side echo arcs (`side` in `0..2`, `echo` in `0..2`)
    /// matching `speaking-avatar.js::drawPlasma`.
    pub fn sample_echo_arc_points(
        &self,
        center: egui::Pos2,
        avatar_radius: f32,
        side: u8,
        echo: u8,
        steps: usize,
    ) -> Vec<egui::Pos2> {
        let steps = steps.max(8);
        let safe_r = if avatar_radius.is_finite() && avatar_radius > 0.0 {
            avatar_radius
        } else {
            13.0
        };
        let scale = safe_r / 13.0;
        let t = self.plasma_time;
        let side_f = f64::from(side.min(1));
        let echo_f = f64::from(echo.min(1));
        let sway = (1.0 + (t * 4.3 + side_f * PI + echo_f * 0.9).sin()) * 0.5;
        let start = side_f * PI - 0.67;
        let length = 1.34;
        (0..=steps)
            .map(|i| {
                let angle = start + (i as f64 / steps as f64) * length;
                let r = 18.5
                    + echo_f * 1.8
                    + 2.1 * sway
                    + 0.45 * (9.0 * angle + t * 5.0 + echo_f).sin()
                    + 0.2 * (13.0 * angle - t * 6.4).sin();
                let dist = (r as f32) * scale;
                egui::pos2(
                    center.x + (angle.cos() as f32) * dist,
                    center.y + (angle.sin() as f32) * dist,
                )
            })
            .collect()
    }
}

/// Unread / talk-banner pulse evaluator (`style.css` `talk-pulse`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnreadPulse {
    /// Pulse factor in `[0.0, 1.0]` (`0.5` under reduced motion).
    pub factor: f32,
    /// Recommended halo alpha `[0.25, 0.55]`.
    pub glow_alpha: f32,
}

impl UnreadPulse {
    pub fn evaluate(elapsed_secs: f64, reduce_motion: bool) -> Self {
        let factor = if reduce_motion {
            0.5
        } else {
            alternate_ease_in_out(elapsed_secs, TALK_BANNER_PULSE_SECS * 0.5)
        };
        Self {
            factor,
            glow_alpha: 0.25 + 0.30 * factor,
        }
    }
}

/// Updater countdown & download bloom animation (`updater.css`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UpdateCountdownAnim {
    pub total_secs: f32,
    pub remaining_secs: f32,
    pub bloom_elapsed_secs: f32,
}

impl UpdateCountdownAnim {
    /// Create a countdown timer starting at `total_secs`.
    pub fn new(total_secs: f32) -> Self {
        let total = if total_secs.is_finite() {
            total_secs.max(0.0)
        } else {
            0.0
        };
        Self {
            total_secs: total,
            remaining_secs: total,
            bloom_elapsed_secs: 0.0,
        }
    }

    /// Advance by `dt_secs`; returns `true` when the countdown reaches `0`.
    pub fn tick(&mut self, dt_secs: f32) -> bool {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs
        } else {
            0.0
        };
        let bloom = if self.bloom_elapsed_secs.is_finite() {
            self.bloom_elapsed_secs
        } else {
            0.0
        };
        let rem = if self.remaining_secs.is_finite() {
            self.remaining_secs
        } else {
            0.0
        };
        self.bloom_elapsed_secs = (bloom + dt).min(UPDATE_BLOOM_SECS);
        self.remaining_secs = (rem - dt).max(0.0);
        self.remaining_secs <= 0.0
    }

    /// Remaining ratio in `[0.0, 1.0]`.
    pub fn remaining_fraction(&self) -> f32 {
        if !self.total_secs.is_finite()
            || self.total_secs <= 0.0
            || !self.remaining_secs.is_finite()
        {
            0.0
        } else {
            (self.remaining_secs / self.total_secs).clamp(0.0, 1.0)
        }
    }

    /// Download panel bloom opacity (`[0.0, 1.0]`, immediate `1.0` under reduced motion).
    ///
    /// Matches `updater.css` `cubic-bezier(0.2, 0.7, 0.2, 1.0)`.
    pub fn bloom_opacity(&self, reduce_motion: bool) -> f32 {
        if reduce_motion || UPDATE_BLOOM_SECS <= 0.0 {
            1.0
        } else {
            let elapsed = if self.bloom_elapsed_secs.is_finite() {
                self.bloom_elapsed_secs
            } else {
                0.0
            };
            let x = f64::from((elapsed / UPDATE_BLOOM_SECS).clamp(0.0, 1.0));
            cubic_bezier(0.2, 0.7, 0.2, 1.0, x)
        }
    }
}

/// Toast slide-in / fade-out animation evaluator (`style.css` `toast-in` / `.toast.out`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToastSlideAnim {
    pub opacity: f32,
    pub offset_x: f32,
    pub offset_y: f32,
    pub finished: bool,
}

impl ToastSlideAnim {
    /// Evaluate a toast at `age_secs` given `duration_secs` and whether it is dismissing.
    pub fn evaluate(
        age_secs: f32,
        duration_secs: f32,
        dismissing: bool,
        reduce_motion: bool,
    ) -> Self {
        let age = if age_secs.is_finite() {
            age_secs.max(0.0)
        } else {
            0.0
        };
        let dur_in = if duration_secs.is_finite() {
            duration_secs
        } else {
            4.0
        };
        let duration = dur_in.max(TOAST_ENTER_SECS + TOAST_EXIT_SECS);
        let exit_start = (duration - TOAST_EXIT_SECS).max(0.0);

        if dismissing || age >= duration {
            return Self {
                opacity: 0.0,
                offset_x: if reduce_motion { 0.0 } else { TOAST_SLIDE_PX },
                offset_y: 0.0,
                finished: true,
            };
        }

        if reduce_motion {
            return Self {
                opacity: 1.0,
                offset_x: 0.0,
                offset_y: 0.0,
                finished: false,
            };
        }

        if age < TOAST_ENTER_SECS {
            let p = cubic_bezier_ease_out(f64::from(age / TOAST_ENTER_SECS));
            Self {
                opacity: p,
                offset_x: 0.0,
                offset_y: 8.0 * (1.0 - p),
                finished: false,
            }
        } else if age >= exit_start {
            let p = cubic_bezier_ease(f64::from(
                ((age - exit_start) / TOAST_EXIT_SECS).clamp(0.0, 1.0),
            ));
            Self {
                opacity: 1.0 - p,
                offset_x: TOAST_SLIDE_PX * p,
                offset_y: 0.0,
                finished: false,
            }
        } else {
            Self {
                opacity: 1.0,
                offset_x: 0.0,
                offset_y: 0.0,
                finished: false,
            }
        }
    }
}

/// Evaluate the 3-step call connection spinner rotation angle in radians (`call-connection.css`).
pub fn call_link_spin_angle(elapsed_secs: f64, reduce_motion: bool) -> f32 {
    if reduce_motion || !elapsed_secs.is_finite() {
        0.0
    } else {
        (((elapsed_secs.max(0.0) % CALL_LINK_SPIN_SECS) / CALL_LINK_SPIN_SECS) * TAU) as f32
    }
}

/// Evaluate the per-member media key spinner rotation angle in radians (`1.0s`).
pub fn member_key_spin_angle(elapsed_secs: f64, reduce_motion: bool) -> f32 {
    if reduce_motion || !elapsed_secs.is_finite() {
        0.0
    } else {
        (((elapsed_secs.max(0.0) % MEMBER_KEY_SPIN_SECS) / MEMBER_KEY_SPIN_SECS) * TAU) as f32
    }
}

// ---------------------------------------------------------------------------
// Packet-based logo motion (`logo-motion.js` C04 trace & C20 converge)
// ---------------------------------------------------------------------------

/// Part of the 200x200 packet logo mark (`logo-motion.js` & `update-logo.js`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogoPacketPart {
    Ring,
    X,
    Bar,
}

/// One packet dot/square in the 200x200 noXa mark (`logo-motion.js`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogoMotionPacket {
    pub part: LogoPacketPart,
    pub bar: usize,
    pub x: f32,
    pub y: f32,
    pub size: f32,
    pub angle: Option<f32>,
    pub order: f32,
    pub r1: f32,
    pub r2: f32,
}

/// Choreography mode for `logo-motion.js`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogoChoreography {
    /// C04 connect splash: comet traces the ring, then X, then voice bars.
    Trace,
    /// C20 post-update intro: packets converge radially from 320..400px.
    Converge,
}

impl LogoChoreography {
    /// Settle duration in seconds (`logo-motion.js`).
    pub const fn settle_secs(self) -> f32 {
        match self {
            Self::Trace => 2.0,
            Self::Converge => 1.3,
        }
    }
}

/// Per-packet displacement and alpha returned by [`place_logo_packet`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogoPacketPlacement {
    pub dx: f32,
    pub dy: f32,
    pub alpha: f32,
}

fn logo_jitter(index: usize, salt: f64) -> f32 {
    let value = ((index as f64) * 127.1 + salt * 311.7).sin() * 43758.5453;
    (value - value.floor()) as f32
}

fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// Build the exact 200x200 packet geometry from `client/frontend/src/logo-motion.js`.
pub fn logo_geometry() -> Vec<LogoMotionPacket> {
    let mut packets = Vec::with_capacity(256);

    // 60-dot outer ring (r = 92)
    for i in 0..60 {
        let angle = (i as f32) / 60.0 * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
        packets.push(LogoMotionPacket {
            part: LogoPacketPart::Ring,
            bar: 0,
            x: 100.0 + angle.cos() * 92.0,
            y: 100.0 + angle.sin() * 92.0,
            size: 7.0,
            angle: Some(angle),
            order: (i as f32) / 60.0,
            r1: 0.0,
            r2: 0.0,
        });
    }

    // Two X strokes, 16 steps x 3 parallel rows (-6.5, 0, +6.5)
    let strokes = [
        (54.0_f32, 52.0_f32, 146.0_f32, 148.0_f32),
        (146.0, 52.0, 54.0, 148.0),
    ];
    for (stroke_idx, (x1, y1, x2, y2)) in strokes.into_iter().enumerate() {
        let dx = x2 - x1;
        let dy = y2 - y1;
        let len = dx.hypot(dy);
        let nx = -dy / len;
        let ny = dx / len;
        for j in 0..=15 {
            let t = (j as f32) / 15.0;
            for offset in [-6.5_f32, 0.0, 6.5] {
                packets.push(LogoMotionPacket {
                    part: LogoPacketPart::X,
                    bar: 0,
                    x: x1 + dx * t + nx * offset,
                    y: y1 + dy * t + ny * offset,
                    size: 7.0,
                    angle: None,
                    order: (stroke_idx as f32 + t) * 0.5,
                    r1: 0.0,
                    r2: 0.0,
                });
            }
        }
    }

    // 6-pair symmetrical voice equalizer bars [7, 13, 21, 29, 19, 11]
    let heights = [7.0_f32, 13.0, 21.0, 29.0, 19.0, 11.0];
    for (bar, height) in heights.into_iter().enumerate() {
        for side in [-1.0_f32, 1.0] {
            let x = 100.0 + side * (80.0 - (bar as f32) * 5.4);
            let mut y = -height;
            while y <= height + 0.1 {
                packets.push(LogoMotionPacket {
                    part: LogoPacketPart::Bar,
                    bar,
                    x,
                    y: 100.0 + y,
                    size: 3.6,
                    angle: None,
                    order: (bar as f32) / 6.0,
                    r1: 0.0,
                    r2: 0.0,
                });
                y += 5.0;
            }
        }
    }

    for (index, packet) in packets.iter_mut().enumerate() {
        packet.r1 = logo_jitter(index, 1.0);
        packet.r2 = logo_jitter(index, 2.0);
    }
    packets
}

/// Cached immutable slice of [`logo_geometry`] for zero-allocation per-frame rendering.
pub fn logo_geometry_cached() -> &'static [LogoMotionPacket] {
    static CACHE: OnceLock<Vec<LogoMotionPacket>> = OnceLock::new();
    CACHE.get_or_init(logo_geometry).as_slice()
}

/// Evaluate one packet's offset and opacity at elapsed time `t` seconds (`logo-motion.js`).
pub fn place_logo_packet(
    packet: &LogoMotionPacket,
    choreography: LogoChoreography,
    t: f32,
) -> LogoPacketPlacement {
    let t = if t.is_finite() { t.max(0.0) } else { 0.0 };
    match choreography {
        LogoChoreography::Trace => {
            let start = match packet.part {
                LogoPacketPart::Ring => packet.order * 0.9,
                LogoPacketPart::X => 0.95 + packet.order * 0.6,
                LogoPacketPart::Bar => 1.6 + packet.order * 0.3,
            };
            let p = ease_out_cubic(((t - start) / 0.35).clamp(0.0, 1.0));
            let angle = packet
                .angle
                .unwrap_or_else(|| (packet.y - 100.0).atan2(packet.x - 100.0));
            LogoPacketPlacement {
                dx: -angle.sin() * 14.0 * (1.0 - p),
                dy: angle.cos() * 14.0 * (1.0 - p),
                alpha: p,
            }
        }
        LogoChoreography::Converge => {
            let start = packet.r2 * 0.5;
            let p = ease_out_cubic(((t - start) / 0.75).clamp(0.0, 1.0));
            let angle = packet.r1 * std::f32::consts::TAU;
            let distance = (320.0 + packet.r2 * 80.0) * (1.0 - p);
            LogoPacketPlacement {
                dx: angle.cos() * distance,
                dy: angle.sin() * distance,
                alpha: (p * 2.0).clamp(0.0, 1.0),
            }
        }
    }
}

/// Audio-level metering multiplier for bar packets while a connection is pending (`logo-motion.js`).
pub fn logo_bar_meter(packet: &LogoMotionPacket, t: f32) -> f32 {
    if packet.part != LogoPacketPart::Bar {
        return 1.0;
    }
    let column = packet.bar * 2 + usize::from(packet.x >= 100.0);
    let freq = 2.1 + logo_jitter(column, 5.0) * 1.7;
    let phase = logo_jitter(column, 6.0) * 6.0;
    0.5 + 0.5 * (t * freq + phase).sin().abs()
}

/// Orbiting comet position in 200x200 logo coordinates for C04 `Trace` choreography.
pub fn logo_comet_position(t: f32, busy: bool) -> Option<(f32, f32)> {
    if !t.is_finite() || (t >= 0.95 && !busy) {
        return None;
    }
    let turn = if t < 0.95 {
        t / 0.9
    } else {
        1.0 + (t - 0.95) / 2.4
    };
    let angle = turn * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
    Some((100.0 + angle.cos() * 92.0, 100.0 + angle.sin() * 92.0))
}

// ---------------------------------------------------------------------------
// L04 Updater voice-first packet assembly (`update-logo.js`)
// ---------------------------------------------------------------------------

/// One packet in the L04 voice-first update logo (`update-logo.js`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UpdateLogoPacket {
    pub part: LogoPacketPart,
    pub bar: usize,
    pub x: f32,
    pub y: f32,
    pub ox: f32,
    pub oy: f32,
    pub size: f32,
    pub start: f32,
}

/// Evaluated position and alpha of one L04 packet for a given download ratio.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UpdatePacketState {
    pub progress: f32,
    pub x: f32,
    pub y: f32,
    pub alpha: f32,
}

/// Build the exact L04 voice-first packet assembly table (`update-logo.js`).
pub fn update_logo_packets() -> Vec<UpdateLogoPacket> {
    let base = logo_geometry();
    let mut packets: Vec<UpdateLogoPacket> = base
        .into_iter()
        .map(|p| UpdateLogoPacket {
            part: p.part,
            bar: p.bar,
            x: p.x,
            y: p.y,
            ox: p.x,
            oy: 100.0,
            size: p.size,
            start: 0.0,
        })
        .collect();

    // Sort non-bar body packets deterministically by `jitter(index, 1)`
    let mut body_indices: Vec<(usize, f32)> = packets
        .iter()
        .enumerate()
        .filter(|(_, p)| p.part != LogoPacketPart::Bar)
        .enumerate()
        .map(|(body_idx, (pkt_idx, _))| (pkt_idx, logo_jitter(body_idx, 1.0)))
        .collect();
    body_indices.sort_by(|a, b| a.1.total_cmp(&b.1));

    let body_denom = body_indices.len().saturating_sub(1).max(1) as f32;
    for (rank, (pkt_idx, _)) in body_indices.into_iter().enumerate() {
        let p = &mut packets[pkt_idx];
        p.start = UPDATE_LOGO_BAR_SHARE
            + (rank as f32) / body_denom
                * (1.0 - UPDATE_LOGO_BAR_SHARE - UPDATE_LOGO_PACKET_WINDOW);
        p.ox = if p.x < 100.0 { 40.0 } else { 160.0 };
        p.oy = 100.0;
    }

    for p in &mut packets {
        if p.part == LogoPacketPart::Bar {
            p.start =
                (p.bar as f32) / 6.0 * (UPDATE_LOGO_BAR_SHARE - UPDATE_LOGO_PACKET_WINDOW * 0.6);
            p.ox = p.x;
            p.oy = 100.0;
        }
    }
    packets
}

/// Cached immutable slice of [`update_logo_packets`] for zero-allocation per-frame rendering.
pub fn update_logo_packets_cached() -> &'static [UpdateLogoPacket] {
    static CACHE: OnceLock<Vec<UpdateLogoPacket>> = OnceLock::new();
    CACHE.get_or_init(update_logo_packets).as_slice()
}

/// Evaluate one L04 packet for download ratio in `[0.0, 1.0]` (`None` = ghost only).
pub fn update_packet_state(packet: &UpdateLogoPacket, ratio: Option<f32>) -> UpdatePacketState {
    let Some(r) = ratio.filter(|v| v.is_finite()) else {
        return UpdatePacketState {
            progress: 0.0,
            x: packet.ox,
            y: packet.oy,
            alpha: 0.0,
        };
    };
    let span = if packet.part == LogoPacketPart::Bar {
        UPDATE_LOGO_PACKET_WINDOW * 0.6
    } else {
        UPDATE_LOGO_PACKET_WINDOW
    };
    let linear = if r >= 1.0 {
        1.0
    } else {
        ((r - packet.start) / span).clamp(0.0, 1.0)
    };
    let eased = ease_out_cubic(linear);
    UpdatePacketState {
        progress: linear,
        x: packet.ox + (packet.x - packet.ox) * eased,
        y: packet.oy + (packet.y - packet.oy) * eased,
        alpha: (linear * 3.0).clamp(0.0, 1.0),
    }
}

// ---------------------------------------------------------------------------
// 56 playful EN / DE connect quips (`connect-messages.js`)
// ---------------------------------------------------------------------------

pub const CONNECT_QUIPS_EN: [&str; CONNECT_QUIP_COUNT] = [
    "Charging the hamsters…",
    "Waking up the packets…",
    "Polishing the X…",
    "Untangling the cables…",
    "Warming up the microphones…",
    "Teaching bits to queue politely…",
    "Feeding the server its morning coffee…",
    "Counting packets twice, just in case…",
    "Tuning the waveform…",
    "Asking the router nicely…",
    "Brushing the latency off…",
    "Herding stray datagrams…",
    "Inflating the bandwidth…",
    "Greasing the sockets…",
    "Lining up the voice bars…",
    "Convincing the firewall we're friends…",
    "Handing out encryption keys…",
    "Whispering to the server…",
    "Defrosting Arctic Night…",
    "Spinning up the echo cancellers…",
    "Rolling out the red carpet for your voice…",
    "Shaking hands with TLS…",
    "Sorting packets by colour…",
    "Tightening the jitter buffer…",
    "Calibrating the ping-o-meter…",
    "Rounding up the codecs…",
    "Checking under the server for monsters…",
    "Folding the latency into a smaller shape…",
    "Giving the hamsters a pep talk…",
    "Making sure voice goes first…",
    "Unrolling the channel tree…",
    "Dusting off the speakers…",
    "Persuading electrons to hurry up…",
    "Plugging in the internet…",
    "Tuning the ring to 440 Hz…",
    "Negotiating with the NAT…",
    "Building a bridge, packet by packet…",
    "Charging the flux capacitor…",
    "Telling the server you're coming…",
    "Clearing the airwaves…",
    "Stretching the packets before the run…",
    "Loading friendly noises…",
    "Checking that the mute button is not muted…",
    "Reticulating the splines…",
    "Laying the voice carpet…",
    "Pre-heating the microphones…",
    "Asking the packets to form a queue…",
    "Turning it off and on again (just kidding)…",
    "Counting to ten in binary…",
    "Unboxing fresh packets…",
    "Calming the nervous bits…",
    "Sharpening the X…",
    "Watering the server farm…",
    "Tidying the channel list…",
    "Synchronising the hamster wheels…",
    "Almost there, the packets can see the server…",
];

pub const CONNECT_QUIPS_DE: [&str; CONNECT_QUIP_COUNT] = [
    "Die Hamster werden aufgeladen…",
    "Pakete werden geweckt…",
    "Das X wird poliert…",
    "Kabelsalat wird entwirrt…",
    "Mikrofone werden vorgewärmt…",
    "Bits lernen, sich höflich anzustellen…",
    "Der Server bekommt seinen Morgenkaffee…",
    "Pakete werden zur Sicherheit doppelt gezählt…",
    "Die Wellenform wird gestimmt…",
    "Der Router wird freundlich gefragt…",
    "Die Latenz wird abgestaubt…",
    "Verirrte Datagramme werden eingesammelt…",
    "Die Bandbreite wird aufgepumpt…",
    "Die Sockets werden geölt…",
    "Die Sprachbalken stellen sich auf…",
    "Die Firewall wird überzeugt, dass wir Freunde sind…",
    "Schlüssel werden verteilt…",
    "Dem Server wird etwas zugeflüstert…",
    "Arctic Night wird aufgetaut…",
    "Die Echounterdrückung läuft warm…",
    "Für deine Stimme wird der rote Teppich ausgerollt…",
    "TLS bekommt einen Handschlag…",
    "Pakete werden nach Farben sortiert…",
    "Der Jitter-Puffer wird nachgezogen…",
    "Das Ping-o-Meter wird kalibriert…",
    "Die Codecs werden zusammengetrommelt…",
    "Unter dem Server wird nach Monstern gesucht…",
    "Die Latenz wird kleiner gefaltet…",
    "Die Hamster bekommen eine Motivationsrede…",
    "Es wird sichergestellt, dass Sprache vorgeht…",
    "Der Kanalbaum wird ausgerollt…",
    "Die Lautsprecher werden entstaubt…",
    "Elektronen werden zur Eile gebeten…",
    "Das Internet wird eingesteckt…",
    "Der Ring wird auf 440 Hz gestimmt…",
    "Mit dem NAT wird verhandelt…",
    "Eine Brücke wird gebaut, Paket für Paket…",
    "Der Fluxkompensator wird geladen…",
    "Der Server erfährt, dass du kommst…",
    "Der Äther wird freigeräumt…",
    "Die Pakete dehnen sich vor dem Lauf…",
    "Freundliche Geräusche werden geladen…",
    "Es wird geprüft, ob die Stummtaste nicht stumm ist…",
    "Die Splines werden retikuliert…",
    "Der Sprachteppich wird verlegt…",
    "Die Mikrofone werden vorgeheizt…",
    "Die Pakete stellen sich in eine Reihe…",
    "Aus- und wieder einschalten (nur ein Scherz)…",
    "Es wird binär bis zehn gezählt…",
    "Frische Pakete werden ausgepackt…",
    "Nervöse Bits werden beruhigt…",
    "Das X wird geschärft…",
    "Die Serverfarm wird gegossen…",
    "Die Kanalliste wird aufgeräumt…",
    "Die Hamsterräder werden synchronisiert…",
    "Fast geschafft, die Pakete sehen den Server schon…",
];

/// Look up a localized connect quip by index.
pub fn connect_quip(index: usize, german: bool) -> &'static str {
    let idx = index % CONNECT_QUIP_COUNT;
    if german {
        CONNECT_QUIPS_DE[idx]
    } else {
        CONNECT_QUIPS_EN[idx]
    }
}

/// Produce a deterministic Fisher-Yates shuffle of `0..CONNECT_QUIP_COUNT`
/// whose first element never repeats `avoid` (`connect-messages.js`).
pub fn shuffled_quip_indices(seed: u64, avoid: Option<usize>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..CONNECT_QUIP_COUNT).collect();
    let mut state = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    for i in (1..order.len()).rev() {
        // SplitMix64 step for uniform deterministic shuffles
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let j = (z as usize) % (i + 1);
        order.swap(i, j);
    }
    if order.len() > 1 && Some(order[0]) == avoid {
        order.swap(0, 1);
    }
    order
}
