//! Updater dialog/banner state and the post-update intro.

use serde::{Deserialize, Serialize};

use crate::animations::{
    CONNECT_SPLASH_OUT_SECS, UPDATE_BLOOM_SECS, UPDATE_INTRO_DURATION_SECS,
    UPDATE_INTRO_REDUCED_DURATION_SECS, UPDATE_LOGO_TWEEN_SECS,
};

/// C20 post-update intro overlay state (`update-intro.js` / `connect-splash.css`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateIntroState {
    pub elapsed_secs: f32,
    pub leaving: bool,
    pub leaving_elapsed_secs: f32,
    pub duration_secs: f32,
}

impl UpdateIntroState {
    /// Start the 4.5s C20 post-update greeting.
    pub fn start() -> Self {
        Self {
            elapsed_secs: 0.0,
            leaving: false,
            leaving_elapsed_secs: 0.0,
            duration_secs: UPDATE_INTRO_DURATION_SECS,
        }
    }

    /// Begin the 260ms fade-out (instant under reduced motion).
    pub fn begin_leave(&mut self) {
        if !self.leaving {
            self.leaving = true;
            self.leaving_elapsed_secs = 0.0;
        }
    }

    /// Advance intro timers; returns `false` when the intro is complete.
    pub fn tick(&mut self, dt_secs: f32, reduce_motion: bool) -> bool {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs.min(0.25)
        } else {
            0.0
        };
        self.elapsed_secs += dt;
        let max_dur = if reduce_motion {
            self.duration_secs.min(UPDATE_INTRO_REDUCED_DURATION_SECS)
        } else {
            self.duration_secs
        };
        if !self.leaving && self.elapsed_secs >= max_dur {
            if reduce_motion {
                return false;
            }
            self.leaving = true;
            self.leaving_elapsed_secs = 0.0;
        }
        if self.leaving {
            if reduce_motion {
                return false;
            }
            self.leaving_elapsed_secs += dt;
            if self.leaving_elapsed_secs >= CONNECT_SPLASH_OUT_SECS {
                return false;
            }
        }
        true
    }
}

/// Auto-updater lifecycle phase (`updater.css`, `noxa-client-updater`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdaterPhase {
    #[default]
    Idle,
    Checking,
    Available,
    Downloading,
    Verifying,
    Installing,
    ReadyToRestart,
    Error,
}

impl UpdaterPhase {
    /// Returns `true` while the updater modal must stay open and cannot be closed.
    pub const fn locks_modal_close(self) -> bool {
        matches!(self, Self::Downloading | Self::Verifying | Self::Installing)
    }

    /// Returns `true` when the L04 packet-assembly download view should be displayed.
    pub const fn is_download_view(self) -> bool {
        matches!(
            self,
            Self::Downloading | Self::Verifying | Self::Installing | Self::ReadyToRestart
        )
    }
}

/// Top-bar updater indicator and L04 updater progress/restart modal state.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdaterBannerState {
    pub visible: bool,
    pub phase: UpdaterPhase,
    pub current_version: String,
    pub target_version: String,
    pub progress_pct: f32,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
    pub is_patch: bool,
    pub patch_size_bytes: u64,
    pub cancelling: bool,
    pub countdown_secs: Option<f32>,
    /// The automatic restart waits until the user leaves voice or a call.
    #[serde(default)]
    pub restart_waits_for_call: bool,
    pub auto_install_secs: Option<f32>,
    pub release_notes: String,
    pub error_message: Option<String>,
    /// Elapsed time of the `540ms` L04 download bloom animation.
    #[serde(skip)]
    pub download_bloom_elapsed: f32,
    /// Smoothed `[0.0, 1.0]` download ratio currently painted by the L04 packet logo.
    #[serde(skip)]
    pub shown_progress_ratio: Option<f32>,
    #[serde(skip)]
    pub tween_from_ratio: f32,
    #[serde(skip)]
    pub tween_target_ratio: Option<f32>,
    #[serde(skip)]
    pub tween_elapsed_secs: f32,
}

impl UpdaterBannerState {
    /// Measured download ratio `[0.0, 1.0]` when byte progress is known (`update-core.js`).
    pub fn measured_ratio(&self) -> Option<f32> {
        if matches!(
            self.phase,
            UpdaterPhase::Verifying | UpdaterPhase::Installing | UpdaterPhase::ReadyToRestart
        ) {
            return Some(1.0);
        }
        if self.total_bytes > 0 {
            Some(
                ((self.downloaded_bytes as f64) / (self.total_bytes as f64)).clamp(0.0, 1.0) as f32,
            )
        } else if self.progress_pct.is_finite() && self.progress_pct > 0.0 {
            Some((self.progress_pct / 100.0).clamp(0.0, 1.0))
        } else {
            None
        }
    }

    /// Tick L04 download bloom, 420ms cubic-out packet ratio tween, and countdowns.
    pub fn tick(&mut self, dt_secs: f32, reduce_motion: bool) {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs.min(0.25)
        } else {
            0.0
        };
        if self.phase.is_download_view() {
            if reduce_motion {
                self.download_bloom_elapsed = UPDATE_BLOOM_SECS;
            } else {
                self.download_bloom_elapsed =
                    (self.download_bloom_elapsed + dt).min(UPDATE_BLOOM_SECS);
            }
        } else {
            self.download_bloom_elapsed = 0.0;
        }

        let target = self.measured_ratio();
        if target != self.tween_target_ratio {
            match (self.shown_progress_ratio, target) {
                (Some(cur), Some(next)) if next > cur && !reduce_motion => {
                    self.tween_from_ratio = cur;
                    self.tween_target_ratio = Some(next);
                    self.tween_elapsed_secs = 0.0;
                }
                (None, Some(next)) if next > 0.0 && !reduce_motion => {
                    self.tween_from_ratio = 0.0;
                    self.shown_progress_ratio = Some(0.0);
                    self.tween_target_ratio = Some(next);
                    self.tween_elapsed_secs = 0.0;
                }
                _ => {
                    self.shown_progress_ratio = target;
                    self.tween_target_ratio = target;
                    self.tween_elapsed_secs = UPDATE_LOGO_TWEEN_SECS;
                }
            }
        }

        if let Some(goal) = self.tween_target_ratio
            && self
                .shown_progress_ratio
                .is_some_and(|s| (goal - s).abs() > 1e-4)
        {
            if reduce_motion {
                self.shown_progress_ratio = Some(goal);
                self.tween_elapsed_secs = UPDATE_LOGO_TWEEN_SECS;
            } else {
                self.tween_elapsed_secs =
                    (self.tween_elapsed_secs + dt).min(UPDATE_LOGO_TWEEN_SECS);
                let t = (self.tween_elapsed_secs / UPDATE_LOGO_TWEEN_SECS).clamp(0.0, 1.0);
                let eased = 1.0 - (1.0 - t).powi(3);
                self.shown_progress_ratio =
                    Some(self.tween_from_ratio + (goal - self.tween_from_ratio) * eased);
            }
        }

        if let Some(secs) = self.countdown_secs {
            if secs.is_finite() && secs > dt {
                self.countdown_secs = Some(secs - dt);
            } else {
                self.countdown_secs = None;
            }
        }
        if let Some(secs) = self.auto_install_secs {
            if secs.is_finite() && secs > dt {
                self.auto_install_secs = Some(secs - dt);
            } else {
                self.auto_install_secs = None;
            }
        }
    }

    /// Returns `true` when the L04 bloom or packet ratio tween is still animating.
    pub fn is_animating_l04(&self) -> bool {
        if self.phase.is_download_view() && self.download_bloom_elapsed < UPDATE_BLOOM_SECS {
            return true;
        }
        if let (Some(cur), Some(goal)) = (self.shown_progress_ratio, self.tween_target_ratio)
            && (goal - cur).abs() > 1e-4
        {
            return true;
        }
        false
    }
}
