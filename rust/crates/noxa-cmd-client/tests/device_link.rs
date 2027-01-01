#![forbid(unsafe_code)]

//! "PWA / Mobile login": a phone is linked only after the user compared the
//! number of its own key, and the link never outlives its window.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_auth::{generate_identity_key_pair, sign_challenge, verify_challenge};
use noxa_client::app::App;
use noxa_client::e2ee::device_key_number;
use noxa_client::identity::{Identity, IdentityManager};
use noxa_client::runtime::{
    ConnCapabilities, ConnConfig, ConnManager, DialedStream, EventSink, TransportKind,
    read_frame_async, write_frame_async,
};
use noxa_cmd_client::bridge::{BridgeConfig, ClientUiBridge};
use noxa_cmd_client::e2ee_hooks::HostE2eeHooks;
use noxa_cmd_client::host::{DesktopWindowHost, HeadlessWindowHost};
use noxa_netproto::{
    DEVICE_ACTION_LINK_CANCEL, DEVICE_ACTION_LINK_CREATE, DEVICE_ACTION_LINK_DECIDE,
    DEVICE_ACTION_LIST, DEVICE_EVENT_LINK_CLAIMED, DEVICE_EVENT_LINKED, DeviceEvent, DeviceInfo,
    DeviceRequest, DeviceResult, Error, Frame, LINK_STATE_APPROVED, LINK_STATE_DENIED,
    MSG_DEVICE_EVENT, MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT, MSG_ERROR, MessageType, decode,
    device_approval_transcript, device_key_claim_transcript, encode,
};
use noxa_ui::{
    DeviceLinkAction, DeviceLinkOffer, DeviceLinkStep, DialogState, ServerTabState, SettingsTab,
    UiAction,
};
use serde_json::Value;
use tokio::io::{DuplexStream, ReadHalf, WriteHalf};

const CODE: &str = "ABCD-EFGH";

/// Hands the events of the connection to its tab.
#[derive(Default)]
struct Relay(Mutex<Option<(Weak<App>, String)>>);

impl EventSink for Relay {
    fn emit(&self, name: &str, payload: Value) {
        if let Some((app, tab_id)) = &*self.0.lock().unwrap()
            && let Some(app) = app.upgrade()
        {
            app.relay_tab_event_from(tab_id, None, name, payload);
        }
    }
}

#[derive(Default)]
struct Script {
    /// What the server was asked about links.
    seen: Vec<DeviceRequest>,
    /// Answers to `link_create`; without one the server makes `link-<n>`.
    create: VecDeque<Frame>,
    /// Keeps the answer to `link_create` back until this is false.
    slow: bool,
    /// Answers a decision with something else.
    unclear: bool,
    /// What the list of devices shows.
    listed: Vec<DeviceInfo>,
    /// The phone as the server lists it once it is approved.
    linked: DeviceInfo,
}

struct Phone {
    ed25519: String,
    private: String,
    x25519: String,
}

impl Phone {
    fn new() -> Self {
        let (ed25519, private) = generate_identity_key_pair().unwrap();
        let keys = Identity::generate("phone").unwrap();
        Self {
            ed25519,
            private: private.to_string(),
            x25519: STANDARD.encode(keys.x25519_public().unwrap()),
        }
    }

    fn claims(&self, link: &str) -> DeviceEvent {
        let proof =
            device_key_claim_transcript(&format!("link:{link}"), &self.ed25519, &self.x25519);
        DeviceEvent {
            event: DEVICE_EVENT_LINK_CLAIMED.to_owned(),
            link_id: link.to_owned(),
            // The server writes this: it must never stand beside the number.
            platform: "11111 22222 33333 44444".to_owned(),
            ed25519_public_key: self.ed25519.clone(),
            x25519_public_key: self.x25519.clone(),
            key_claim: sign_challenge(&self.private, &proof).unwrap().to_vec(),
            via: "qr".to_owned(),
            ..DeviceEvent::default()
        }
    }

    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            device_id: "phone".to_owned(),
            kind: "web".to_owned(),
            name: "Ada's phone".to_owned(),
            ed25519_public: self.ed25519.clone(),
            x25519_public: self.x25519.clone(),
            ..DeviceInfo::default()
        }
    }
}

type Writer = Arc<tokio::sync::Mutex<WriteHalf<DuplexStream>>>;

async fn send(io: &Writer, frame: &Frame) {
    write_frame_async(&mut *io.lock().await, frame)
        .await
        .unwrap();
}

fn now() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(now.as_secs()).unwrap()
}

fn link(id: &str, expires_at: i64) -> Frame {
    let link = DeviceResult {
        action: DEVICE_ACTION_LINK_CREATE.to_owned(),
        link_id: id.to_owned(),
        secret: vec![7; 32],
        code: CODE.to_owned(),
        url: format!("https://chat.example/link#id={id}"),
        expires_at,
        ..DeviceResult::default()
    };
    encode(MSG_DEVICE_RESULT, &link).unwrap()
}

async fn serve(mut io: ReadHalf<DuplexStream>, out: Writer, script: Arc<Mutex<Script>>) {
    let mut links = 0;
    while let Ok(frame) = read_frame_async(&mut io).await {
        if MessageType(frame.msg_type) != MSG_DEVICE_REQUEST {
            continue;
        }
        let req = decode::<DeviceRequest>(Some(&frame)).unwrap();
        if req.action.starts_with("link_") {
            script.lock().unwrap().seen.push(req.clone());
        }
        let mut res = DeviceResult {
            action: req.action.clone(),
            link_id: req.link_id.clone(),
            ..DeviceResult::default()
        };
        if req.action == DEVICE_ACTION_LINK_CREATE {
            links += 1;
            while script.lock().unwrap().slow {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let prepared = script.lock().unwrap().create.pop_front();
            let made = prepared.unwrap_or_else(|| link(&format!("link-{links}"), now() + 120));
            send(&out, &made).await;
            continue;
        }
        if req.action == DEVICE_ACTION_LIST {
            res.devices.clone_from(&script.lock().unwrap().listed);
        }
        if req.action == DEVICE_ACTION_LINK_DECIDE {
            res.state = if req.approve {
                let info = script.lock().unwrap().linked.clone();
                // As the real server: every device hears of it before the answer.
                let event = DeviceEvent {
                    event: DEVICE_EVENT_LINKED.to_owned(),
                    device: Some(info.clone()),
                    ..DeviceEvent::default()
                };
                send(&out, &encode(MSG_DEVICE_EVENT, &event).unwrap()).await;
                res.device = Some(info);
                LINK_STATE_APPROVED.to_owned()
            } else {
                LINK_STATE_DENIED.to_owned()
            };
        }
        if req.action == DEVICE_ACTION_LINK_DECIDE && script.lock().unwrap().unclear {
            res.action = "other".to_owned();
        }
        send(&out, &encode(MSG_DEVICE_RESULT, &res).unwrap()).await;
    }
}

struct Desk {
    bridge: ClientUiBridge,
    script: Arc<Mutex<Script>>,
    out: Writer,
    me: Identity,
    cm: Arc<ConnManager>,
    server: tokio::task::JoinHandle<()>,
    dir: PathBuf,
}

impl Desk {
    fn new(name: &str, devices: bool) -> Self {
        let dir =
            std::env::temp_dir().join(format!("noxa-device-link-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ids = IdentityManager::new(&dir, "default", "off", None);
        let (me, _) = ids.active_identity().unwrap();
        let hooks = HostE2eeHooks::new(&dir, ids.deletion_fence());
        let mut cfg = BridgeConfig::with_host(
            Arc::new(HeadlessWindowHost::default()) as Arc<dyn DesktopWindowHost>
        )
        .with_e2ee_hooks(hooks);
        cfg.app_config.config_dir = Some(dir.clone());
        cfg.app_config.identity_manager = Some(ids);
        let mut bridge = ClientUiBridge::new(cfg);
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let sink = Arc::new(Relay::default());
        let cm = ConnManager::new(ConnConfig {
            tab_id: "tab-1".to_owned(),
            sink: Some(sink.clone()),
            identity: Some(me.clone()),
            ..ConnConfig::default()
        });
        cm.configure_session_for_test(
            "chat.example:9987",
            "cid-1",
            &me.unique_id().unwrap(),
            "desktop",
            "legacy",
            ConnCapabilities {
                devices,
                ..ConnCapabilities::default()
            },
        );
        // First, so that the tab starts connected.
        cm.attach_stream(DialedStream {
            stream: Box::new(client_io),
            transport: TransportKind::TcpTls,
            remote_addr: None,
        });
        let app = Arc::clone(bridge.app());
        let tab_id =
            app.register_tab_with_cm(Arc::clone(&cm), "chat.example:9987", "Ada", "", true);
        *sink.0.lock().unwrap() = Some((Arc::downgrade(&app), tab_id.clone()));
        bridge.ui_state_mut().servers = vec![ServerTabState {
            tab_id,
            connected: true,
            ..ServerTabState::default()
        }];
        bridge.ui_state_mut().active_server_idx = 0;
        let script = Arc::new(Mutex::new(Script::default()));
        let (read, write) = tokio::io::split(server_io);
        let out = Arc::new(tokio::sync::Mutex::new(write));
        let server = tokio::spawn(serve(read, Arc::clone(&out), Arc::clone(&script)));
        Self {
            bridge,
            script,
            out,
            me,
            cm,
            server,
            dir,
        }
    }

    fn act(&mut self, action: DeviceLinkAction) {
        self.bridge.dispatch_ui_action(UiAction::DeviceLink(action));
    }

    fn step(&self) -> &DeviceLinkStep {
        &self.bridge.ui_state().device_link.step
    }

    async fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        for _ in 0..1000 {
            self.bridge.drain_events();
            if done(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "timed out waiting for {what}; the window shows {:?}",
            self.step()
        );
    }

    /// Opens the window and waits for its code.
    async fn open(&mut self) -> DeviceLinkOffer {
        self.act(DeviceLinkAction::Open);
        assert_eq!(self.bridge.ui_state().dialog, DialogState::DeviceLink);
        self.offer().await
    }

    async fn offer(&mut self) -> DeviceLinkOffer {
        self.until("the code", |d| {
            matches!(d.step(), DeviceLinkStep::Waiting(_))
        })
        .await;
        let DeviceLinkStep::Waiting(offer) = self.step() else {
            unreachable!()
        };
        offer.clone()
    }

    async fn tell(&self, event: &DeviceEvent) {
        send(&self.out, &encode(MSG_DEVICE_EVENT, event).unwrap()).await;
    }

    async fn claimed_by(&mut self, phone: &Phone, link: &str) {
        self.tell(&phone.claims(link)).await;
        let number = device_key_number(&phone.ed25519);
        assert_eq!(number.split(' ').count(), 12);
        self.until("the claim", |d| {
            *d.step() == DeviceLinkStep::claimed(number.clone())
        })
        .await;
    }

    /// The requests of this kind that the server got.
    fn seen(&self, action: &str) -> Vec<DeviceRequest> {
        let script = self.script.lock().unwrap();
        let of_kind = script.seen.iter().filter(|r| r.action == action);
        of_kind.cloned().collect()
    }

    fn withdrawn(&self) -> Vec<String> {
        let cancels = self.seen(DEVICE_ACTION_LINK_CANCEL);
        cancels.into_iter().map(|r| r.link_id).collect()
    }

    /// Gives wrong requests the time to arrive.
    async fn settle(&mut self) {
        for _ in 0..20 {
            self.bridge.drain_events();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The rows of the device page when the server lists `devices`.
    async fn rows_with(&mut self, devices: &[DeviceInfo]) -> Vec<String> {
        self.script.lock().unwrap().listed = devices.to_vec();
        let page = UiAction::OpenSettings(SettingsTab::DevicesE2eeTrust);
        self.bridge
            .ui_state_mut()
            .settings_draft
            .own_device_number
            .clear();
        self.bridge.dispatch_ui_action(page);
        tokio::time::timeout(Duration::from_secs(5), async {
            while self
                .bridge
                .ui_state()
                .settings_draft
                .own_device_number
                .is_empty()
            {
                self.bridge.drain_events();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("device list response");
        let rows = &self.bridge.ui_state().settings_draft.linked_devices;
        rows.iter().map(|d| d.device_id.clone()).collect()
    }

    fn end(self) {
        self.cm.close_now();
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn a_phone_is_linked_after_its_number_was_compared() {
    let mut desk = Desk::new("approve", true);
    desk.bridge.ui_state_mut().dialog = DialogState::Settings;
    let offer = desk.open().await;
    assert_eq!(*offer.code, CODE);
    assert!(!offer.code_shown && offer.qr.is_some() && offer.other_host.is_none());
    assert_eq!(offer.web_app, "https://chat.example/app/");
    assert!((1..=120).contains(&offer.seconds_left));
    // Neither the code nor the secret reaches a log or a saved state.
    let state = desk.bridge.ui_state();
    let saved = serde_json::to_string(state).unwrap();
    for text in [format!("{state:?}"), saved] {
        assert!(!text.contains(CODE) && !text.contains("BwcHBwcH"));
    }

    let phone = Phone::new();
    desk.script.lock().unwrap().linked = phone.info();
    desk.claimed_by(&phone, "link-1").await;
    // Nothing that the server wrote stands beside the number.
    assert!(!format!("{:?}", desk.step()).contains("11111 22222"));
    assert!(desk.seen(DEVICE_ACTION_LINK_DECIDE).is_empty());

    desk.act(DeviceLinkAction::Approve(device_key_number(&phone.ed25519)));
    // A second press while the decision is on its way.
    desk.act(DeviceLinkAction::Approve(device_key_number(&phone.ed25519)));
    desk.until("the approval", |d| {
        *d.step() == DeviceLinkStep::Approved("Ada's phone".to_owned())
    })
    .await;
    let decisions = desk.seen(DEVICE_ACTION_LINK_DECIDE);
    assert_eq!(decisions.len(), 1);
    assert!(decisions[0].approve);
    let principal = desk.me.unique_id().unwrap();
    let signed = device_approval_transcript(&principal, "desktop", &phone.ed25519, &phone.x25519);
    verify_challenge(&desk.me.public_key, &signed, &decisions[0].signature).unwrap();
    // The warning about new devices is for those the user did not approve.
    let warned = |d: &Desk| {
        let toasts = &d.bridge.ui_state().toasts;
        toasts.iter().any(|t| t.title == "New device")
    };
    assert!(!warned(&desk));
    let stranger = DeviceEvent {
        event: DEVICE_EVENT_LINKED.to_owned(),
        device: Some(Phone::new().info()),
        ..DeviceEvent::default()
    };
    desk.tell(&stranger).await;
    desk.until("the warning", warned).await;

    // Closing now must not take the approval back.
    desk.bridge.ui_state_mut().dialog = DialogState::Settings;
    desk.settle().await;
    assert!(desk.withdrawn().is_empty());
    desk.end();
}

#[tokio::test]
async fn another_number_than_the_one_of_the_device_signs_nothing() {
    let mut desk = Desk::new("number", true);
    desk.open().await;
    let phone = Phone::new();
    desk.claimed_by(&phone, "link-1").await;
    let other = device_key_number(&Phone::new().ed25519);
    desk.act(DeviceLinkAction::Approve(other));
    desk.until("the refusal", |d| {
        matches!(d.step(), DeviceLinkStep::Failed(_))
    })
    .await;
    desk.act(DeviceLinkAction::Approve(device_key_number(&phone.ed25519)));
    desk.settle().await;
    assert!(desk.seen(DEVICE_ACTION_LINK_DECIDE).is_empty());
    desk.end();
}

#[tokio::test]
async fn a_denied_phone_gets_no_signature() {
    let mut desk = Desk::new("deny", true);
    desk.open().await;
    // A claim that proves nothing is not even shown.
    let phone = Phone::new();
    let mut forged = phone.claims("link-1");
    forged.ed25519_public_key = Phone::new().ed25519;
    desk.tell(&forged).await;
    desk.settle().await;
    assert!(matches!(desk.step(), DeviceLinkStep::Waiting(_)));

    desk.claimed_by(&phone, "link-1").await;
    desk.act(DeviceLinkAction::Deny);
    desk.until("the denial", |d| *d.step() == DeviceLinkStep::Denied)
        .await;
    let decisions = desk.seen(DEVICE_ACTION_LINK_DECIDE);
    assert_eq!(decisions.len(), 1);
    assert!(!decisions[0].approve && decisions[0].signature.is_empty());
    desk.end();
}

#[tokio::test]
async fn a_second_device_on_the_same_link_stops_everything() {
    let mut desk = Desk::new("second", true);
    desk.open().await;
    let phone = Phone::new();
    desk.claimed_by(&phone, "link-1").await;
    desk.tell(&Phone::new().claims("link-1")).await;
    desk.until("the warning", |d| *d.step() == DeviceLinkStep::ClaimedTwice)
        .await;
    desk.until("the withdrawal", |d| d.withdrawn() == ["link-1"])
        .await;
    desk.act(DeviceLinkAction::Approve(device_key_number(&phone.ed25519)));
    desk.tell(&phone.claims("link-1")).await;
    desk.settle().await;
    assert_eq!(*desk.step(), DeviceLinkStep::ClaimedTwice);
    assert!(desk.seen(DEVICE_ACTION_LINK_DECIDE).is_empty());

    desk.act(DeviceLinkAction::NewCode);
    desk.offer().await;
    desk.claimed_by(&phone, "link-2").await;
    desk.end();
}

#[tokio::test]
async fn the_link_ends_with_its_window() {
    let mut desk = Desk::new("close", true);
    desk.open().await;
    desk.bridge.ui_state_mut().dialog = DialogState::None;
    desk.until("the withdrawal", |d| d.withdrawn() == ["link-1"])
        .await;
    assert_eq!(*desk.step(), DeviceLinkStep::Creating);
    desk.tell(&Phone::new().claims("link-1")).await;
    desk.settle().await;
    assert_eq!(desk.bridge.ui_state().dialog, DialogState::None);
    assert_eq!(*desk.step(), DeviceLinkStep::Creating);

    // Closed before the server answered: the late link ends as well.
    desk.script.lock().unwrap().slow = true;
    desk.act(DeviceLinkAction::Open);
    desk.until("the request", |d| {
        d.seen(DEVICE_ACTION_LINK_CREATE).len() == 2
    })
    .await;
    desk.bridge.ui_state_mut().dialog = DialogState::None;
    desk.settle().await;
    desk.script.lock().unwrap().slow = false;
    desk.until("the late withdrawal", |d| {
        d.withdrawn() == ["link-1", "link-2"]
    })
    .await;

    // Another window takes its place: the user learns that the link is gone.
    let told = |d: &Desk, text: &str| {
        let toasts = &d.bridge.ui_state().toasts;
        toasts.iter().any(|t| t.body.contains(text))
    };
    assert!(!told(&desk, "withdrawn"));
    desk.open().await;
    desk.bridge.ui_state_mut().dialog = DialogState::About;
    desk.until("the withdrawal", |d| d.withdrawn().len() == 3)
        .await;
    assert!(told(&desk, "another window opened"));
    assert_eq!(desk.bridge.ui_state().dialog, DialogState::About);

    // The connection ends: the window closes and says why.
    desk.bridge.ui_state_mut().dialog = DialogState::None;
    desk.open().await;
    desk.bridge.ui_state_mut().servers[0].connected = false;
    desk.bridge.drain_events();
    assert_eq!(desk.bridge.ui_state().dialog, DialogState::None);
    assert!(told(&desk, "left the server"));
    desk.end();
}

#[tokio::test]
async fn an_approval_without_a_clear_answer_does_not_count_as_failed() {
    let mut desk = Desk::new("unclear", true);
    desk.open().await;
    let phone = Phone::new();
    desk.script.lock().unwrap().linked = phone.info();
    desk.script.lock().unwrap().unclear = true;
    desk.claimed_by(&phone, "link-1").await;
    desk.act(DeviceLinkAction::Approve(device_key_number(&phone.ed25519)));
    desk.until("the unknown result", |d| {
        *d.step() == DeviceLinkStep::Unknown
    })
    .await;
    // The user did approve this device.
    let toasts = &desk.bridge.ui_state().toasts;
    assert!(toasts.iter().all(|t| t.title != "New device"));
    desk.settle().await;

    // The list tells later that the approval worked, and from then on the
    // server cannot hide this phone. Other keys under its ID prove nothing.
    assert_eq!(desk.rows_with(&[Phone::new().info()]).await, ["phone"]);
    assert!(desk.rows_with(&[]).await.is_empty());
    assert_eq!(desk.rows_with(&[phone.info()]).await, ["phone"]);
    let hidden = format!("hidden:{}", device_key_number(&phone.ed25519));
    assert_eq!(desk.rows_with(&[]).await, [hidden]);

    // A denial that gets lost approves nobody, so it stays a plain error.
    desk.open().await;
    desk.claimed_by(&phone, "link-2").await;
    desk.act(DeviceLinkAction::Deny);
    desk.until("the error", |d| {
        matches!(d.step(), DeviceLinkStep::Failed(_))
    })
    .await;
    desk.end();
}

#[tokio::test]
async fn a_code_is_renewed_and_a_server_without_the_web_app_says_so() {
    let mut desk = Desk::new("expiry", true);
    let refused = |text: &str| {
        let error = Error {
            code: 503,
            message: text.to_owned(),
            origin_type: MSG_DEVICE_REQUEST.0,
            ..Error::default()
        };
        encode(MSG_ERROR, &error).unwrap()
    };
    desk.script.lock().unwrap().create = VecDeque::from([
        link("old", now() - 1),
        link("new", now() + 120),
        refused("the limit of devices is reached"),
        refused("this server has not enabled the mobile web app"),
    ]);
    // The end that the server names is on its own clock: 120 s count from here.
    let offer = desk.open().await;
    assert!((100..=120).contains(&offer.seconds_left));
    desk.act(DeviceLinkAction::NewCode);
    desk.offer().await;
    assert_eq!(desk.withdrawn(), ["old"]);
    desk.act(DeviceLinkAction::NewCode);
    desk.until(
        "the error",
        |d| matches!(d.step(), DeviceLinkStep::Failed(e) if e.contains("limit of devices")),
    )
    .await;
    desk.act(DeviceLinkAction::NewCode);
    desk.until("the missing web app", |d| {
        *d.step() == DeviceLinkStep::Unsupported
    })
    .await;
    desk.end();

    // An older server does not know devices at all and is not even asked.
    let mut desk = Desk::new("old-server", false);
    desk.act(DeviceLinkAction::Open);
    desk.until("the missing feature", |d| {
        *d.step() == DeviceLinkStep::Unsupported
    })
    .await;
    assert!(desk.seen(DEVICE_ACTION_LINK_CREATE).is_empty());
    desk.end();
}
