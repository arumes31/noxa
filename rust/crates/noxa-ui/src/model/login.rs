//! Login form, TOFU and rules prompts, connect splash.

use std::fmt;

use noxa_client::{Bookmark, RecentServer, TrustStatus};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize as _;

use super::text::without_invite_token;
use crate::animations::{
    CONNECT_QUIP_SWAP_SECS, CONNECT_SPLASH_MIN_VISIBLE_SECS, CONNECT_SPLASH_OUT_SECS,
    CONNECT_SPLASH_QUIP_SECS, connect_quip, shuffled_quip_indices,
};

fn serialize_addr<S: serde::Serializer>(addr: &str, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(without_invite_token(addr))
}

mod trust_status_serde {
    use noxa_client::TrustStatus;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &TrustStatus, s: S) -> Result<S::Ok, S::Error> {
        let tag = match v {
            TrustStatus::Unknown => "unknown",
            TrustStatus::Ok => "ok",
            TrustStatus::Mismatch => "mismatch",
        };
        s.serialize_str(tag)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<TrustStatus, D::Error> {
        let raw = String::deserialize(d)?;
        match raw.as_str() {
            "ok" => Ok(TrustStatus::Ok),
            "mismatch" => Ok(TrustStatus::Mismatch),
            _ => Ok(TrustStatus::Unknown),
        }
    }
}

/// TOFU certificate verification prompt (`noxa_client::TrustStatus`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TofuPrompt {
    pub server_addr: String,
    pub fingerprint: String,
    pub previous_fingerprint: Option<String>,
    #[serde(with = "trust_status_serde")]
    pub trust_status: TrustStatus,
}

impl TofuPrompt {
    /// Returns `true` when the certificate fingerprint changed from a previously pinned value.
    pub const fn is_mismatch(&self) -> bool {
        matches!(self.trust_status, TrustStatus::Mismatch)
    }
}

/// Server rules acceptance prompt shown before entering a server.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulesPrompt {
    pub server_name: String,
    pub version: String,
    pub rules_text: String,
    pub accepted_checked: bool,
}

/// Target field highlighted by a login validation/auth error (`login.css`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoginErrorField {
    Addr,
    Nickname,
    Password,
    ServerPassword,
}

/// Login / connect screen state.
///
/// `password` and `server_password` are excluded from serialization and redacted
/// in `Debug` output so credentials cannot leak into logs, snapshots, or crash reports.
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginFormState {
    /// May be a pasted invite with its token.
    #[serde(serialize_with = "serialize_addr")]
    pub addr: String,
    pub nickname: String,
    pub display_name: String,
    #[serde(skip)]
    pub password: String,
    #[serde(skip)]
    pub server_password: String,
    pub remember_password: bool,
    pub has_saved_password: bool,
    pub password_hint: Option<String>,
    pub guest_mode: bool,
    pub connecting: bool,
    pub error: Option<String>,
    pub error_category: Option<String>,
    pub error_field: Option<LoginErrorField>,
    pub error_technical_details: Option<String>,
    pub error_details_expanded: bool,
    pub passkey_prompt: Option<String>,
    pub tofu_prompt: Option<TofuPrompt>,
    pub rules_prompt: Option<RulesPrompt>,
    pub bookmarks: Vec<Bookmark>,
    pub recents: Vec<RecentServer>,
    pub identity_uid_short: String,
    pub client_version: String,
    pub options_expanded: bool,
    pub motion_paused: bool,
    /// When `true`, the login view will request focus on `#login-addr` on the next frame.
    #[serde(skip)]
    pub focus_addr_requested: bool,
}

impl fmt::Debug for LoginFormState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginFormState")
            .field("addr", &without_invite_token(&self.addr))
            .field("nickname", &self.nickname)
            .field("display_name", &self.display_name)
            .field("password", &"[REDACTED]")
            .field("server_password", &"[REDACTED]")
            .field("remember_password", &self.remember_password)
            .field("has_saved_password", &self.has_saved_password)
            .field("password_hint", &self.password_hint)
            .field("guest_mode", &self.guest_mode)
            .field("connecting", &self.connecting)
            .field("error", &self.error)
            .field("error_category", &self.error_category)
            .field("error_field", &self.error_field)
            .field("error_technical_details", &self.error_technical_details)
            .field("error_details_expanded", &self.error_details_expanded)
            .field("passkey_prompt", &self.passkey_prompt)
            .field("tofu_prompt", &self.tofu_prompt)
            .field("rules_prompt", &self.rules_prompt)
            .field("bookmarks", &self.bookmarks)
            .field("recents", &self.recents)
            .field("identity_uid_short", &self.identity_uid_short)
            .field("client_version", &self.client_version)
            .field("options_expanded", &self.options_expanded)
            .field("motion_paused", &self.motion_paused)
            .finish()
    }
}

impl Drop for LoginFormState {
    fn drop(&mut self) {
        self.password.zeroize();
        self.server_password.zeroize();
    }
}

/// C04 full-screen connect splash state (`connect-splash.js` / `.css`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectSplashState {
    pub host: String,
    pub elapsed_secs: f32,
    pub settled: bool,
    pub leaving: bool,
    pub leaving_elapsed_secs: f32,
    pub quip_order: Vec<usize>,
    pub quip_pos: usize,
    pub quip_timer_secs: f32,
    pub quip_swap_elapsed: f32,
    pub german: bool,
    pub seed: u64,
}

impl ConnectSplashState {
    /// Start a new C04 connect splash for `host`.
    pub fn start(host: impl Into<String>, german: bool, seed: u64) -> Self {
        Self {
            host: host.into(),
            elapsed_secs: 0.0,
            settled: false,
            leaving: false,
            leaving_elapsed_secs: 0.0,
            quip_order: shuffled_quip_indices(seed, None),
            quip_pos: 0,
            quip_timer_secs: 0.0,
            quip_swap_elapsed: 0.0,
            german,
            seed,
        }
    }

    /// Return the currently active playful quip string.
    pub fn current_quip(&self) -> &'static str {
        let idx = self.quip_order.get(self.quip_pos).copied().unwrap_or(0);
        connect_quip(idx, self.german)
    }

    /// Signal that the connection succeeded: stop orbiting comet, rest bars,
    /// wait until 3s min hold, then fade out over 260ms.
    pub fn settle(&mut self) {
        self.settled = true;
    }

    /// Advance splash timers; returns `false` when the splash has finished and should be removed.
    pub fn tick(&mut self, dt_secs: f32, reduce_motion: bool) -> bool {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs.min(0.25)
        } else {
            0.0
        };
        self.elapsed_secs += dt;
        self.quip_swap_elapsed = (self.quip_swap_elapsed + dt).min(CONNECT_QUIP_SWAP_SECS);

        if self.settled {
            if reduce_motion {
                return false;
            }
            if !self.leaving && self.elapsed_secs >= CONNECT_SPLASH_MIN_VISIBLE_SECS {
                self.leaving = true;
                self.leaving_elapsed_secs = 0.0;
            }
            if self.leaving {
                self.leaving_elapsed_secs += dt;
                if self.leaving_elapsed_secs >= CONNECT_SPLASH_OUT_SECS {
                    return false;
                }
            }
            return true;
        }

        // Rotate playful quips every 2400ms while connecting
        self.quip_timer_secs += dt;
        if self.quip_timer_secs >= CONNECT_SPLASH_QUIP_SECS {
            self.quip_timer_secs -= CONNECT_SPLASH_QUIP_SECS;
            self.quip_pos += 1;
            if self.quip_pos >= self.quip_order.len() {
                let last = self.quip_order.last().copied();
                self.seed = self.seed.wrapping_add(1);
                self.quip_order = shuffled_quip_indices(self.seed, last);
                self.quip_pos = 0;
            }
            self.quip_swap_elapsed = 0.0;
        }
        true
    }
}
