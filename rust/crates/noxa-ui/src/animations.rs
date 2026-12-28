//! Deterministic per-frame animation clock and effect evaluators.
//!
//! Ported from `client/frontend/src/animation-clock.js`, `speaking-avatar.js`,
//! `speaking-avatar.css`, `style.css`, and `updater.css`, with full reduced-motion
//! compliance (ADR-005).

use std::f64::consts::TAU;

use egui::Color32;

/// Ambient decorative animation cadence (`animation-clock.js`).
pub const ANIMATION_FPS: f32 = 30.0;

/// Nominal milliseconds per paced ambient frame (`1000 / 30`).
pub const ANIMATION_FRAME_MS: f32 = 1000.0 / ANIMATION_FPS;

/// Timer jitter slack in milliseconds (`animation-clock.js`).
pub const ANIMATION_FRAME_SLACK_MS: f32 = 4.0;

/// Effective paced frame interval in seconds (`(33.33 - 4.0) / 1000`).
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

/// `style.css`: toast enter animation duration (`0.25s ease`).
pub const TOAST_ENTER_SECS: f32 = 0.25;

/// `style.css`: toast exit animation duration (`0.30s ease`).
pub const TOAST_EXIT_SECS: f32 = 0.30;

/// `style.css`: toast horizontal slide offset (`12px`).
pub const TOAST_SLIDE_PX: f32 = 12.0;

/// `updater.css`: download bloom duration (`540ms`).
pub const UPDATE_BLOOM_SECS: f32 = 0.54;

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
    /// Returns `true` when a 30 FPS paced ambient tick occurred.
    pub fn advance(&mut self, dt_secs: f32) -> bool {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            f64::from(dt_secs.min(1.0))
        } else {
            0.0
        };
        self.frame_count = self.frame_count.saturating_add(1);
        self.elapsed_secs += dt;
        self.paced_accumulator_secs += dt;

        if self.paced_accumulator_secs >= PACED_FRAME_INTERVAL_SECS {
            let ticks = (self.paced_accumulator_secs / PACED_FRAME_INTERVAL_SECS).floor() as u64;
            self.paced_tick_count = self.paced_tick_count.saturating_add(ticks.max(1));
            self.paced_accumulator_secs %= PACED_FRAME_INTERVAL_SECS;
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

/// Evaluate CSS `cubic-bezier(0.42, 0.0, 0.58, 1.0)` (`ease-in-out`) for `x` in `0.0..=1.0`.
pub fn cubic_bezier_ease_in_out(x: f64) -> f32 {
    let x = x.clamp(0.0, 1.0);
    let bez = |p1: f64, p2: f64, u: f64| {
        3.0 * p1 * u * (1.0 - u).powi(2) + 3.0 * p2 * u * u * (1.0 - u) + u.powi(3)
    };
    let (mut lo, mut hi) = (0.0_f64, 1.0_f64);
    for _ in 0..24 {
        let mid = 0.5 * (lo + hi);
        if bez(0.42, 0.58, mid) < x {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    bez(0.0, 1.0, 0.5 * (lo + hi)) as f32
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

/// Apply CSS `filter: brightness(b) saturate(s)` to an sRGB color.
pub fn css_filter_brightness_saturate(col: Color32, brightness: f32, saturate: f32) -> Color32 {
    let [r, g, b] = [col.r(), col.g(), col.b()].map(|v| f32::from(v) * brightness);
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let channel = |v: f32| (luma + (v - luma) * saturate).clamp(0.0, 255.0) as u8;
    Color32::from_rgba_unmultiplied(channel(r), channel(g), channel(b), col.a())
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
        let light_phase = if reduce_motion {
            0.5
        } else {
            alternate_ease_in_out(elapsed_secs, SPEAKING_LIGHT_PERIOD_SECS)
        };
        let plasma_time = if reduce_motion {
            SPEAKING_PLASMA_REDUCED_PHASE
        } else {
            elapsed_secs * SPEAKING_PLASMA_SPEED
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
        let scale = avatar_radius / 13.0;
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
        let total = total_secs.max(0.0);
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
        self.bloom_elapsed_secs = (self.bloom_elapsed_secs + dt).min(UPDATE_BLOOM_SECS);
        self.remaining_secs = (self.remaining_secs - dt).max(0.0);
        self.remaining_secs <= 0.0
    }

    /// Remaining ratio in `[0.0, 1.0]`.
    pub fn remaining_fraction(&self) -> f32 {
        if self.total_secs <= 0.0 {
            0.0
        } else {
            (self.remaining_secs / self.total_secs).clamp(0.0, 1.0)
        }
    }

    /// Download panel bloom opacity (`[0.0, 1.0]`, immediate `1.0` under reduced motion).
    pub fn bloom_opacity(&self, reduce_motion: bool) -> f32 {
        if reduce_motion || UPDATE_BLOOM_SECS <= 0.0 {
            1.0
        } else {
            let x = f64::from((self.bloom_elapsed_secs / UPDATE_BLOOM_SECS).clamp(0.0, 1.0));
            cubic_bezier_ease_in_out(x)
        }
    }
}

/// Toast slide-in / fade-out animation evaluator (`style.css` `toast-in` / `.toast.out`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToastSlideAnim {
    pub opacity: f32,
    pub offset_x: f32,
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
        let age = age_secs.max(0.0);
        let duration = duration_secs.max(TOAST_ENTER_SECS + TOAST_EXIT_SECS);
        let exit_start = (duration - TOAST_EXIT_SECS).max(0.0);

        if dismissing || age >= duration {
            return Self {
                opacity: 0.0,
                offset_x: if reduce_motion { 0.0 } else { TOAST_SLIDE_PX },
                finished: true,
            };
        }

        if reduce_motion {
            return Self {
                opacity: 1.0,
                offset_x: 0.0,
                finished: false,
            };
        }

        if age < TOAST_ENTER_SECS {
            let p = cubic_bezier_ease_in_out(f64::from(age / TOAST_ENTER_SECS));
            Self {
                opacity: p,
                offset_x: TOAST_SLIDE_PX * (1.0 - p),
                finished: false,
            }
        } else if age >= exit_start {
            let p = cubic_bezier_ease_in_out(f64::from(
                ((age - exit_start) / TOAST_EXIT_SECS).clamp(0.0, 1.0),
            ));
            Self {
                opacity: 1.0 - p,
                offset_x: TOAST_SLIDE_PX * p,
                finished: false,
            }
        } else {
            Self {
                opacity: 1.0,
                offset_x: 0.0,
                finished: false,
            }
        }
    }
}
