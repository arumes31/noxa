//! "PWA / Mobile login": links a phone to this account.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_client::e2ee::{
    DEVICE_LINK_TTL, DeviceEventView, DeviceLinkState, DeviceLinkView, ERR_DEVICES_UNSUPPORTED,
    ERR_LINK_RESULT_UNKNOWN, device_label,
};
use noxa_netproto::{
    DEVICE_EVENT_LINK_CLAIMED, DEVICE_EVENT_LINKED, DeviceResult, LINK_STATE_APPROVED,
    LINK_STATE_DENIED,
};
use noxa_ui::{
    DEVICE_LINK_UNKNOWN, DeviceLinkAction, DeviceLinkDialog, DeviceLinkOffer, DeviceLinkStep,
    DialogState, ToastTone,
};
use serde_json::Value;
use url::Url;
use zeroize::Zeroizing;

use super::ClientUiBridge;
use super::events::{BridgeAsyncOutcome, BridgeEvent, wake_repaint};
use super::files::decode_image;

const TITLE: &str = "PWA / Mobile login";

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

/// The link behind the open window.
pub(super) struct OpenDeviceLink {
    /// Which link this is; answers for earlier ones are not shown.
    request: u64,
    tab_id: String,
    /// Empty while there is nothing to withdraw.
    link_id: String,
    links: Arc<DeviceLinkState>,
    /// When the code ends.
    ends: Instant,
    claim: Option<DeviceEventView>,
}

#[derive(Debug)]
pub enum DeviceLinkOutcome {
    Created {
        request: u64,
        tab_id: String,
        result: Result<DeviceLinkView, String>,
        arrived: Instant,
    },
    Decided {
        request: u64,
        tab_id: String,
        /// What the window shows next.
        step: DeviceLinkStep,
    },
}

/// Public address of the web app behind a link, never with the link's secret.
fn web_app_address(link: &str) -> String {
    let Ok(url) = Url::parse(link) else {
        return String::new();
    };
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if url.scheme() != "https" && !(local && url.scheme() == "http") {
        return String::new();
    }
    format!("{}/app/", url.origin().ascii_serialization())
}

fn offer(view: &DeviceLinkView) -> DeviceLinkOffer {
    let qr = view
        .qr
        .strip_prefix("data:image/png;base64,")
        .and_then(|code| STANDARD.decode(code).ok())
        .and_then(|png| decode_image(&png, 1024).ok())
        .map(Arc::new);
    DeviceLinkOffer {
        code: Zeroizing::new(view.code.clone()),
        code_shown: false,
        qr,
        seconds_left: DEVICE_LINK_TTL.as_secs(),
        web_app: web_app_address(&view.url),
        other_host: view
            .host_mismatch
            .then(|| (view.link_host.clone(), view.server_host.clone())),
    }
}

fn decided(result: Result<DeviceResult, String>) -> DeviceLinkStep {
    match result {
        Ok(res) if res.state == LINK_STATE_APPROVED => {
            let name = device_label(&res.device.map(|d| d.name).unwrap_or_default());
            DeviceLinkStep::Approved(if name.is_empty() {
                "The device".to_owned()
            } else {
                name
            })
        }
        Ok(res) if res.state == LINK_STATE_DENIED => DeviceLinkStep::Denied,
        Ok(_) => DeviceLinkStep::Expired,
        Err(err) if err == ERR_LINK_RESULT_UNKNOWN => DeviceLinkStep::Unknown,
        Err(err) => DeviceLinkStep::Failed(err),
    }
}

impl ClientUiBridge {
    pub(super) fn action_device_link(&mut self, action: DeviceLinkAction) {
        match action {
            DeviceLinkAction::Open => self.open_device_link(),
            DeviceLinkAction::NewCode => self.request_device_link(),
            DeviceLinkAction::Approve(number) => self.decide_device_link(Some(number)),
            DeviceLinkAction::Deny => self.decide_device_link(None),
        }
    }

    fn open_device_link(&mut self) {
        let server = self.ui_state.active_server().filter(|s| s.connected);
        let Some(tab_id) = server.map(|s| s.tab_id.clone()) else {
            self.push_toast(TITLE, "Connect to a server first.", ToastTone::Warn);
            return;
        };
        self.end_device_link();
        self.ui_state.device_link = DeviceLinkDialog {
            step: DeviceLinkStep::Creating,
            return_to_settings: self.ui_state.dialog == DialogState::Settings,
        };
        self.ui_state.dialog = DialogState::DeviceLink;
        self.device_link = Some(OpenDeviceLink {
            request: 0,
            tab_id,
            link_id: String::new(),
            links: Arc::default(),
            ends: Instant::now(),
            claim: None,
        });
        self.request_device_link();
    }

    /// Withdraws the link of the window, if there is one, and makes another.
    fn request_device_link(&mut self) {
        let Some(open) = &mut self.device_link else {
            return;
        };
        open.request = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        open.links = Arc::default();
        open.claim = None;
        let old = std::mem::take(&mut open.link_id);
        let (request, tab_id, links) = (open.request, open.tab_id.clone(), open.links.clone());
        self.ui_state.device_link.step = DeviceLinkStep::Creating;
        let app = Arc::clone(&self.app);
        self.device_link_task(async move {
            if !old.is_empty() {
                let _ = app.cancel_device_link_for_tab(&tab_id, &old).await;
            }
            let result = app.create_device_link_for_tab(&tab_id, &links).await;
            DeviceLinkOutcome::Created {
                request,
                tab_id,
                result,
                arrived: Instant::now(),
            }
        });
    }

    fn device_link_task(&mut self, work: impl Future<Output = DeviceLinkOutcome> + Send + 'static) {
        let tx = self.event_tx.clone();
        let repaint_ctx = Arc::clone(&self.repaint_ctx);
        let _ = self.spawn_task(async move {
            let outcome = BridgeAsyncOutcome::DeviceLink(work.await);
            let _ = tx.send(BridgeEvent::AsyncOutcome(outcome)).await;
            wake_repaint(&repaint_ctx);
        });
    }

    fn withdraw_device_link(&mut self, tab_id: String, link_id: String) {
        if link_id.is_empty() {
            return;
        }
        let app = Arc::clone(&self.app);
        let _ = self.spawn_task(async move {
            // Without an answer the link ends by itself after two minutes.
            let _ = app.cancel_device_link_for_tab(&tab_id, &link_id).await;
        });
    }

    /// Approves with the number that was on the screen, or denies.
    fn decide_device_link(&mut self, shown: Option<String>) {
        let DeviceLinkStep::Claimed { deciding, .. } = &mut self.ui_state.device_link.step else {
            return;
        };
        let Some(open) = &mut self.device_link else {
            return;
        };
        let Some(claim) = open.claim.as_ref().filter(|_| !*deciding) else {
            return;
        };
        *deciding = true;
        // The decision ends the link. Withdrawing it then would keep the new
        // device from learning that it was approved.
        open.link_id.clear();
        let (request, tab_id, links) = (open.request, open.tab_id.clone(), open.links.clone());
        let claim = claim.event.clone();
        if shown.is_some() {
            self.approved_device_key
                .clone_from(&claim.ed25519_public_key);
        }
        let app = Arc::clone(&self.app);
        self.device_link_task(async move {
            let approve = shown.is_some();
            let number = shown.unwrap_or_default();
            let result = app
                .decide_device_link_for_tab(&tab_id, &links, &claim, approve, &number)
                .await;
            DeviceLinkOutcome::Decided {
                request,
                tab_id,
                step: decided(result),
            }
        });
    }

    pub(super) fn outcome_device_link(&mut self, outcome: DeviceLinkOutcome) {
        let current = self.device_link.as_ref().map(|open| open.request);
        match outcome {
            DeviceLinkOutcome::Created {
                request,
                tab_id,
                result,
                arrived,
            } => {
                if current != Some(request) {
                    // The window closed while the server made the link.
                    if let Ok(view) = result {
                        self.withdraw_device_link(tab_id, view.link_id.clone());
                    }
                    return;
                }
                self.ui_state.device_link.step = match result {
                    Ok(view) => {
                        if let Some(open) = &mut self.device_link {
                            open.link_id.clone_from(&view.link_id);
                            open.ends = arrived + DEVICE_LINK_TTL;
                        }
                        DeviceLinkStep::Waiting(offer(&view))
                    }
                    Err(err)
                        if err.contains(ERR_DEVICES_UNSUPPORTED)
                            || err.contains("not enabled the mobile web app") =>
                    {
                        DeviceLinkStep::Unsupported
                    }
                    Err(err) => DeviceLinkStep::Failed(err),
                };
            }
            DeviceLinkOutcome::Decided {
                request,
                tab_id,
                step,
            } => {
                if matches!(step, DeviceLinkStep::Approved(_) | DeviceLinkStep::Unknown) {
                    self.load_linked_devices(tab_id);
                } else {
                    self.approved_device_key.clear();
                }
                if current == Some(request) {
                    self.ui_state.device_link.step = step;
                    return;
                }
                // The window is gone, but the user must learn how it ended.
                let (text, tone) = match step {
                    DeviceLinkStep::Approved(name) => {
                        (format!("{name} is linked."), ToastTone::Success)
                    }
                    DeviceLinkStep::Denied => {
                        ("The sign-in was denied.".to_owned(), ToastTone::Info)
                    }
                    DeviceLinkStep::Unknown => (DEVICE_LINK_UNKNOWN.to_owned(), ToastTone::Warn),
                    DeviceLinkStep::Failed(err) => (err, ToastTone::Error),
                    _ => ("This code expired.".to_owned(), ToastTone::Warn),
                };
                self.push_toast(TITLE, &text, tone);
            }
        }
    }

    /// Nothing is confirmed here, whatever proof the server sends along: only
    /// the user can, by comparing the device's number.
    pub(super) fn event_device_event(&mut self, tab_id: Option<&str>, payload: &Value) {
        let tab_id = tab_id.map_or_else(|| self.active_tab_id(), str::to_owned);
        let text = payload
            .as_str()
            .map_or_else(|| payload.to_string(), str::to_owned);
        let open = self.device_link.as_ref().filter(|o| o.tab_id == tab_id);
        let links = open.map(|o| o.links.clone()).unwrap_or_default();
        let found = self
            .app
            .device_event_for_tab(&tab_id, text.as_bytes(), &links);
        let Some(view) = found else {
            return;
        };
        if view.event.event == DEVICE_EVENT_LINK_CLAIMED {
            self.device_link_claimed(view);
            return;
        }
        let approved = view.event.device.as_ref().is_some_and(|d| {
            !d.ed25519_public.is_empty() && d.ed25519_public == self.approved_device_key
        });
        if view.event.event == DEVICE_EVENT_LINKED && !approved {
            self.push_toast(
                "New device",
                "A new device signed in to your account. It can read your private messages only \
                 after you confirm it. Check it in Settings → Devices & E2EE Trust, and revoke it \
                 there if it is not yours.",
                ToastTone::Warn,
            );
        }
    }

    fn device_link_claimed(&mut self, view: DeviceEventView) {
        let Some(open) = &mut self.device_link else {
            return;
        };
        let step = &mut self.ui_state.device_link.step;
        if view.second_claim {
            if matches!(step, DeviceLinkStep::Claimed { deciding: true, .. }) {
                self.push_toast(
                    TITLE,
                    "A second device used the same link. Your decision counts only for the device \
                     whose number you compared. Check the list of your devices.",
                    ToastTone::Warn,
                );
                return;
            }
            open.claim = None;
            let (tab_id, link_id) = (open.tab_id.clone(), std::mem::take(&mut open.link_id));
            *step = DeviceLinkStep::ClaimedTwice;
            self.withdraw_device_link(tab_id, link_id);
            return;
        }
        // The same claim once more changes nothing.
        if open.claim.is_some() {
            return;
        }
        *step = if view.number.is_empty() {
            DeviceLinkStep::Failed("the new device has no valid key".to_owned())
        } else {
            DeviceLinkStep::claimed(view.number.clone())
        };
        open.claim = Some(view);
    }

    /// Runs the countdown, and withdraws the link once its window is gone,
    /// however that happened.
    pub(super) fn poll_device_link(&mut self) {
        let Some(open) = &self.device_link else {
            return;
        };
        let server = self.ui_state.active_server();
        let here = server.is_some_and(|s| s.connected && s.tab_id == open.tab_id);
        let back = if self.ui_state.device_link.return_to_settings {
            DialogState::Settings
        } else {
            DialogState::None
        };
        let mut why = None;
        if !here && self.ui_state.dialog == DialogState::DeviceLink {
            self.ui_state.dialog = back;
            why = Some("The link was withdrawn because you left the server.");
        } else if self.ui_state.dialog != back && self.ui_state.dialog != DialogState::None {
            why = Some("The link was withdrawn because another window opened. Create a new one.");
        }
        if self.ui_state.dialog != DialogState::DeviceLink {
            // A decision that is on its way tells its result itself.
            let undecided = matches!(
                self.ui_state.device_link.step,
                DeviceLinkStep::Creating
                    | DeviceLinkStep::Waiting(_)
                    | DeviceLinkStep::Claimed {
                        deciding: false,
                        ..
                    }
            );
            if matches!(self.ui_state.device_link.step, DeviceLinkStep::Unknown) {
                self.push_toast(TITLE, DEVICE_LINK_UNKNOWN, ToastTone::Warn);
            } else if let Some(why) = why.filter(|_| undecided) {
                self.push_toast(TITLE, why, ToastTone::Warn);
            }
            self.end_device_link();
            return;
        }
        let left = open.ends.saturating_duration_since(Instant::now());
        if let DeviceLinkStep::Waiting(offer) = &mut self.ui_state.device_link.step {
            offer.seconds_left = left.as_secs();
            if left.is_zero() {
                self.ui_state.device_link.step = DeviceLinkStep::Expired;
            }
        }
    }

    fn end_device_link(&mut self) {
        if let Some(open) = self.device_link.take() {
            self.withdraw_device_link(open.tab_id, open.link_id);
        }
        self.ui_state.device_link = DeviceLinkDialog::default();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use noxa_ui::ServerTabState;

    use super::*;
    use crate::bridge::BridgeConfig;
    use crate::host::HeadlessWindowHost;

    #[test]
    fn a_code_ends_by_the_time_since_its_arrival() {
        let dir = std::env::temp_dir().join(format!("noxa-device-link-end-{}", std::process::id()));
        let mut config = BridgeConfig::with_host(Arc::new(HeadlessWindowHost::default()));
        config.app_config.config_dir = Some(dir.clone());
        let mut bridge = ClientUiBridge::new(config);
        bridge.ui_state.servers = vec![ServerTabState {
            tab_id: "tab-1".to_owned(),
            connected: true,
            ..ServerTabState::default()
        }];
        bridge.ui_state.active_server_idx = 0;
        bridge.ui_state.dialog = DialogState::DeviceLink;
        bridge.ui_state.device_link.step = DeviceLinkStep::Waiting(DeviceLinkOffer::default());
        bridge.device_link = Some(OpenDeviceLink {
            request: 0,
            tab_id: "tab-1".to_owned(),
            link_id: "link-1".to_owned(),
            links: Arc::default(),
            ends: Instant::now() + Duration::from_secs(60),
            claim: None,
        });
        bridge.poll_device_link();
        let DeviceLinkStep::Waiting(offer) = &bridge.ui_state.device_link.step else {
            panic!("the code ended too early");
        };
        assert!((1..60).contains(&offer.seconds_left));
        bridge.device_link.as_mut().unwrap().ends = Instant::now();
        bridge.poll_device_link();
        assert_eq!(bridge.ui_state.device_link.step, DeviceLinkStep::Expired);
        drop(bridge);
        let _ = std::fs::remove_dir_all(dir);
    }
}
