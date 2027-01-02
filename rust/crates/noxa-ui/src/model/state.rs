//! `UiState`: the complete UI state rendered each frame.

use noxa_client::app::SavedMessageReference;
use serde::{Deserialize, Serialize};

use super::admin::AdminPanelState;
use super::call::{CallConnectionPhase, ScreenSharePickerState};
use super::channel_access::ChannelAccessState;
use super::channel_form::ChannelFormState;
use super::device_link::DeviceLinkDialog;
use super::dialogs::{
    BlockedPerson, DialogState, NotificationEntry, PokeEntry, ToastItem, ToastTone,
    UnifiedSearchState,
};
use super::info::{ClientInfoDialogState, ServerInfoDialogState};
use super::login::{ConnectSplashState, LoginFormState};
use super::server::{ConnectionOverlayState, ServerTabState};
use super::settings::SettingsDraft;
use super::updater::{UpdateIntroState, UpdaterBannerState};
use crate::theme::ThemeId;

/// Maximum number of concurrent floating toast notifications kept in `UiState`.
pub const MAX_TOASTS: usize = 8;

/// Complete declarative UI state rendered each frame by `NoxaUiShell`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiState {
    pub window_maximized: bool,
    pub compact_mode: bool,
    /// Only the channels and the voice controls are shown. Never saved.
    #[serde(skip)]
    pub zen_mode: bool,
    pub show_login: bool,
    pub alpha_badge: Option<String>,
    pub unread_notifications: u32,
    pub notifications: Vec<NotificationEntry>,
    /// Pokes for the poke popup, oldest first.
    #[serde(default)]
    pub incoming_pokes: Vec<PokeEntry>,
    /// Local time minus UTC, for the quiet hours.
    #[serde(default)]
    pub utc_offset_minutes: i64,
    pub servers: Vec<ServerTabState>,
    pub active_server_idx: usize,
    pub login: LoginFormState,
    pub settings_draft: SettingsDraft,
    /// The device that gets a copy of the private messages, and the sent and
    /// all parts. One copy runs at a time, also while Settings is closed.
    #[serde(skip)]
    pub history_copy: Option<(String, usize, usize)>,
    pub admin_panel: AdminPanelState,
    pub unified_search: UnifiedSearchState,
    pub updater: UpdaterBannerState,
    pub screen_share_picker: ScreenSharePickerState,
    pub connect_splash: Option<ConnectSplashState>,
    pub update_intro: Option<UpdateIntroState>,
    pub update_transition_blocking: bool,
    pub dialog: DialogState,
    pub channel_form: ChannelFormState,
    #[serde(default)]
    pub server_info: ServerInfoDialogState,
    #[serde(default)]
    pub client_info: ClientInfoDialogState,
    /// Latest `ClientInfo` snapshot for the member currently inspected in the right-hand details drawer.
    #[serde(skip)]
    pub inspected_member_info: Option<ClientInfoDialogState>,
    /// QR code of the number in `DialogState::Encryption`.
    #[serde(skip)]
    pub safety_qr: Option<std::sync::Arc<egui::ColorImage>>,
    /// "PWA / Mobile login" with its secret code; never saved.
    #[serde(skip)]
    pub device_link: DeviceLinkDialog,
    pub channel_access: ChannelAccessState,
    pub toasts: Vec<ToastItem>,
    pub blocked_people: Vec<BlockedPerson>,
    /// Bookmarks of the active server with their labels.
    #[serde(skip)]
    pub saved_messages: Vec<(String, SavedMessageReference)>,
    /// Restores `DialogState::Settings` when closing `DialogState::BlockedPeople`
    /// opened from Settings so unsaved edits and live previews are not orphaned.
    #[serde(skip)]
    pub blocked_people_return_to_settings: bool,
    #[serde(default)]
    pub voice: crate::voice_model::VoiceUiState,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            window_maximized: false,
            compact_mode: false,
            zen_mode: false,
            show_login: true,
            alpha_badge: Some("ALPHA".to_owned()),
            unread_notifications: 0,
            notifications: Vec::new(),
            incoming_pokes: Vec::new(),
            utc_offset_minutes: 0,
            servers: Vec::new(),
            active_server_idx: 0,
            login: LoginFormState::default(),
            settings_draft: SettingsDraft::default(),
            admin_panel: AdminPanelState::default(),
            unified_search: UnifiedSearchState::default(),
            updater: UpdaterBannerState::default(),
            screen_share_picker: ScreenSharePickerState::default(),
            connect_splash: None,
            update_intro: None,
            update_transition_blocking: false,
            dialog: DialogState::None,
            channel_form: ChannelFormState::default(),
            server_info: ServerInfoDialogState::default(),
            client_info: ClientInfoDialogState::default(),
            inspected_member_info: None,
            safety_qr: None,
            device_link: DeviceLinkDialog::default(),
            channel_access: ChannelAccessState::default(),
            toasts: Vec::new(),
            blocked_people: Vec::new(),
            saved_messages: Vec::new(),
            blocked_people_return_to_settings: false,
            history_copy: None,
            voice: crate::voice_model::VoiceUiState::default(),
        }
    }
}

impl UiState {
    /// Returns a shared reference to the currently active server tab, if any.
    pub fn active_server(&self) -> Option<&ServerTabState> {
        self.servers.get(self.active_server_idx)
    }

    /// Returns a mutable reference to the currently active server tab, if any.
    pub fn active_server_mut(&mut self) -> Option<&mut ServerTabState> {
        self.servers.get_mut(self.active_server_idx)
    }

    /// Whether the poke pop-up is on screen; full-screen overlays go first.
    pub fn shows_pokes(&self) -> bool {
        !self.incoming_pokes.is_empty()
            && !self.update_transition_blocking
            && self.connect_splash.is_none()
            && self.update_intro.is_none()
    }

    /// Returns `true` when the login screen, TOFU fingerprint check, or server
    /// rules acceptance gate is active and workspace actions must be suppressed.
    pub fn is_auth_gate_active(&self) -> bool {
        self.show_login
            || self.servers.is_empty()
            || self.login.tofu_prompt.is_some()
            || self.login.rules_prompt.is_some()
    }

    /// Push a transient toast notification (bounded to [`MAX_TOASTS`]).
    ///
    /// Error and warning toasts automatically redact credentials/tokens/secrets
    /// so raw backend or server errors never leak sensitive values in pop-ups
    /// (`REVIEW-584-585.md` #3).
    pub fn push_toast(
        &mut self,
        id: u64,
        title: impl Into<String>,
        body: impl Into<String>,
        tone: ToastTone,
    ) {
        while self.toasts.len() >= MAX_TOASTS {
            self.toasts.remove(0);
        }
        let raw_body = body.into();
        let body = if matches!(tone, ToastTone::Error | ToastTone::Warn) {
            crate::views::login::redact_error_secrets(&raw_body)
        } else {
            raw_body
        };
        self.toasts.push(ToastItem {
            id,
            title: title.into(),
            body,
            tone,
            age_secs: 0.0,
            duration_secs: 4.0,
            dismissing: false,
        });
    }

    /// Advance toast timers and prune expired toasts.
    pub fn tick_toasts(&mut self, dt_secs: f32) {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs
        } else {
            0.0
        };
        for toast in &mut self.toasts {
            let age = if toast.age_secs.is_finite() {
                toast.age_secs.max(0.0)
            } else {
                0.0
            };
            toast.age_secs = age + dt;
        }
        self.toasts.retain(|t| {
            let dur = if t.duration_secs.is_finite() {
                t.duration_secs.max(0.55)
            } else {
                4.0
            };
            !t.dismissing && t.age_secs.is_finite() && t.age_secs < dur
        });
    }

    /// Advance connect splash, post-update intro, L04 updater, and reconnect countdowns.
    ///
    /// Returns `true` when `update_intro` finished naturally on this tick so the
    /// shell can emit [`UiAction::DismissUpdateIntro`].
    pub fn tick_overlays(&mut self, dt_secs: f32, reduce_motion: bool) -> bool {
        if let Some(splash) = self.connect_splash.as_mut()
            && !splash.tick(dt_secs, reduce_motion)
        {
            self.connect_splash = None;
        }
        let mut intro_finished = false;
        if let Some(intro) = self.update_intro.as_mut()
            && !intro.tick(dt_secs, reduce_motion)
        {
            self.update_intro = None;
            intro_finished = true;
        }
        self.updater.tick(dt_secs, reduce_motion);

        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs.min(0.25)
        } else {
            0.0
        };
        for srv in &mut self.servers {
            if let Some(ConnectionOverlayState::Reconnecting {
                next_retry_secs: Some(secs),
                ..
            }) = srv.connection_overlay.as_mut()
                && secs.is_finite()
            {
                *secs = (*secs - dt).max(0.0);
            }
        }
        intro_finished
    }

    /// Earliest deadline (in seconds) at which a toast, overlay, or updater countdown
    /// needs a repaint even when reduced motion is enabled.
    pub fn next_timer_repaint_secs(&self) -> Option<f32> {
        let mut soonest: Option<f32> = None;
        let mut consider = |rem: f32| {
            let clamped = rem.max(0.016);
            soonest = Some(match soonest {
                Some(cur) => cur.min(clamped),
                None => clamped,
            });
        };
        for toast in &self.toasts {
            if toast.dismissing {
                continue;
            }
            let age = if toast.age_secs.is_finite() {
                toast.age_secs.max(0.0)
            } else {
                0.0
            };
            let dur = if toast.duration_secs.is_finite() {
                toast.duration_secs.max(0.55)
            } else {
                4.0
            };
            consider(dur - age);
        }
        if let Some(secs) = self.updater.countdown_secs
            && secs.is_finite()
            && secs > 0.0
        {
            consider(secs.min(0.25));
        }
        if let Some(secs) = self.updater.auto_install_secs
            && secs.is_finite()
            && secs > 0.0
        {
            consider(secs.min(0.25));
        }
        if self.connect_splash.is_some() {
            consider(0.25);
        }
        if self.update_intro.is_some() {
            consider(0.15);
        }
        if let Some(srv) = self.active_server()
            && matches!(
                srv.connection_overlay,
                Some(ConnectionOverlayState::Reconnecting {
                    next_retry_secs: Some(s),
                    ..
                }) if s.is_finite() && s > 0.0
            )
        {
            consider(0.25);
        }
        soonest
    }

    /// Returns `true` when any continuous visual animation needs frame repaints.
    pub fn has_active_animations(&self) -> bool {
        if self.connect_splash.is_some()
            || self.update_intro.is_some()
            || self.update_transition_blocking
        {
            return true;
        }
        let login_aurora = matches!(
            ThemeId::from_setting(&self.settings_draft.settings.theme),
            ThemeId::Midnight | ThemeId::ArcticDark | ThemeId::ConsoleDark
        );
        if login_aurora && (self.show_login || self.servers.is_empty()) && !self.login.motion_paused
        {
            return true;
        }
        if !self.toasts.is_empty() {
            return true;
        }
        if (self.dialog == DialogState::Updater && self.updater.is_animating_l04())
            || self
                .updater
                .countdown_secs
                .is_some_and(|s| s.is_finite() && s > 0.0)
            || self
                .updater
                .auto_install_secs
                .is_some_and(|s| s.is_finite() && s > 0.0)
        {
            return true;
        }
        if let Some(srv) = self.active_server()
            && (srv
                .members
                .iter()
                .any(|m| m.speaking || m.connecting || m.key_pending)
                || srv.active_call.as_ref().is_some_and(|c| {
                    c.ptt_active
                        || c.incoming_ringing
                        || ((srv.voice_channel_id > 0 || c.is_private_call)
                            && c.connection_phase == CallConnectionPhase::Connecting)
                }))
        {
            return true;
        }
        false
    }
}
