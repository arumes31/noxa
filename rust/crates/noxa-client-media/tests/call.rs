//! A private call between three sessions over a real TURN server.

mod common;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use common::{Turn, delivered, until, vp8};
use noxa_client::e2ee::MediaKeyRequest;
use noxa_client::runtime::private_calls::PrivateCallDescription;
use noxa_client_media::call::{
    self, CallConfig, CallEnd, CallEvent, CallHandle, CallLink, CallOutputs,
};
use noxa_client_media::keys::{Identity, KeyStatus};
use noxa_client_media::{
    Codec, EncodedFrame, LinkState, MediaLink, MediaReason, ReceivedFrame, Slot,
};
use noxa_netproto::{CallParticipant, CallSession, CallSignal, IceServer};

/// The tests share their people, and one process keeps one replay line per
/// device.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Default)]
struct Server {
    clients: Mutex<HashMap<String, CallHandle>>,
    /// How long offers and answers take, in milliseconds.
    delay: [AtomicU64; 2],
}

impl Server {
    fn client(&self, name: &str) -> Option<CallHandle> {
        self.clients.lock().unwrap().get(name).cloned()
    }
}

struct Link {
    server: Arc<Server>,
    name: String,
    /// The relay lease.
    generation: AtomicU64,
    ice: Mutex<Vec<IceServer>>,
}

impl MediaLink for Link {
    async fn identity(&self) -> Result<Identity, MediaReason> {
        Ok(Identity {
            client_id: format!("client-{}", self.name),
            principal: self.name.clone(),
            device: format!("device-{}", self.name),
        })
    }
    fn current(&self) -> bool {
        true
    }
    async fn ice_servers(&self) -> Vec<IceServer> {
        self.ice.lock().unwrap().clone()
    }
    async fn relay_generation(&self) -> Result<u64, String> {
        Ok(self.generation.load(Ordering::Relaxed))
    }
    async fn send_key(&self, request: MediaKeyRequest, _: Weak<()>) -> Result<(), String> {
        let to = self.server.client(&request.principal);
        let event = delivered(&request, &self.name, &format!("device-{}", self.name));
        to.ok_or("device_unavailable")?.media_key(event);
        Ok(())
    }
}

/// The body is readable here; sealing it is the adapter's work.
impl CallLink for Link {
    async fn describe(
        &self,
        target: String,
        reply: bool,
        kind: &'static str,
        payload: String,
        _: Weak<()>,
    ) -> Result<(), String> {
        assert!(!reply);
        // Only relay addresses may reach a call partner.
        for candidate in payload.split("candidate:").skip(1) {
            assert!(candidate.contains("typ relay raddr 0.0.0.0"), "{candidate}");
        }
        let description = PrivateCallDescription {
            call_id: "three".to_owned(),
            from: self.name.clone(),
            to: target.clone(),
            kind: kind.to_owned(),
            sdp: payload,
            ..PrivateCallDescription::default()
        };
        if let Some(n) = ["offer", "answer"].iter().position(|k| *k == kind) {
            let delay = self.server.delay[n].load(Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let to = self.server.client(&target).ok_or("not connected")?;
        to.signal(CallSignal {
            call_id: "three".to_owned(),
            from: self.name.clone(),
            to: target,
            body: serde_json::to_string(&description).unwrap(),
        });
        Ok(())
    }

    async fn open(&self, signal: CallSignal) -> Result<PrivateCallDescription, String> {
        serde_json::from_str(&signal.body).map_err(|e| e.to_string())
    }
}

fn call_of(accepted: &[&str], revision: i64) -> CallSession {
    let participant = |name: &str| CallParticipant {
        unique_id: name.to_owned(),
        client_id: format!("client-{name}"),
        device_id: format!("device-{name}"),
        state: if accepted.contains(&name) {
            "accepted".to_owned()
        } else {
            "left".to_owned()
        },
        ..CallParticipant::default()
    };
    CallSession {
        id: "three".to_owned(),
        revision,
        participants: ["ann", "bob", "cem"].map(participant).to_vec(),
        ..CallSession::default()
    }
}

#[derive(Default)]
struct Seen {
    frames: Vec<ReceivedFrame>,
    states: BTreeMap<String, LinkState>,
    media: BTreeMap<String, (bool, bool)>,
    keys: Option<KeyStatus>,
    closed: Option<CallEnd>,
}

struct Client {
    name: &'static str,
    link: Arc<Link>,
    handle: CallHandle,
    seen: Arc<Mutex<Seen>>,
}

fn collect(mut outputs: CallOutputs) -> Arc<Mutex<Seen>> {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let to = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(frame) = outputs.frames.recv() => to.lock().unwrap().frames.push(frame),
                event = outputs.events.recv() => {
                    let mut seen = to.lock().unwrap();
                    match event {
                        Some(CallEvent::State { uid, state }) => {
                            seen.states.insert(uid, state);
                        }
                        Some(CallEvent::PeerMedia { uid, camera, screen }) => {
                            seen.media.insert(uid, (camera, screen));
                        }
                        Some(CallEvent::Keys(status)) => seen.keys = Some(status),
                        Some(CallEvent::Closed(end)) => seen.closed = Some(end),
                        Some(_) => {}
                        None => return,
                    }
                }
            }
        }
    });
    seen
}

impl Client {
    fn join(server: &Arc<Server>, turn: &Turn, name: &'static str, call: CallSession) -> Self {
        let link = Arc::new(Link {
            server: Arc::clone(server),
            name: name.to_owned(),
            generation: AtomicU64::new(1),
            ice: Mutex::new(turn.servers(name, name == "bob")),
        });
        let config = CallConfig {
            call,
            uid: name.to_owned(),
            connection: format!("call-{name}"),
            blocked: HashSet::new(),
            publish: vec![(Slot::Mic, Codec::Opus)],
        };
        let (handle, outputs) = call::start(Arc::clone(&link), config);
        let mut clients = server.clients.lock().unwrap();
        clients.insert(name.to_owned(), handle.clone());
        let talking = handle.clone();
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_millis(20));
            for n in 0..u32::MAX {
                timer.tick().await;
                talking.send_frame(
                    Slot::Mic,
                    EncodedFrame {
                        codec: Codec::Opus,
                        rtp_timestamp: n * 960,
                        data: speech(name, n).into(),
                        keyframe: true,
                        audio_level: None,
                    },
                );
            }
        });
        Self {
            name,
            link,
            handle,
            seen: collect(outputs),
        }
    }

    /// The relay lease is replaced, and the old one ends soon after.
    async fn new_relay(&self, turn: &Turn) {
        let old = self.link.ice.lock().unwrap()[0].username.clone();
        turn.manager.set_grant_refresh_at_for_test(&old, 0);
        let new = turn.servers(self.name, self.name == "bob");
        assert_ne!(new[0].username, old);
        *self.link.ice.lock().unwrap() = new;
        self.link.generation.fetch_add(1, Ordering::Relaxed);
        self.handle.relay_changed();
        tokio::time::sleep(Duration::from_secs(5)).await;
        let past = SystemTime::now() - Duration::from_secs(1);
        turn.manager.set_grant_expires_for_test(&old, past);
    }

    fn got(&self, from: &str, slot: Slot) -> usize {
        let seen = self.seen.lock().unwrap();
        let client = format!("client-{from}");
        let of = |f: &&ReceivedFrame| f.client == client && f.slot == slot;
        seen.frames.iter().filter(of).count()
    }
}

fn speech(name: &str, n: u32) -> Vec<u8> {
    [&[0xf8][..], name.as_bytes(), &n.to_be_bytes()].concat()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_people_call_over_relays_and_one_hangs_up() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let server = Arc::new(Server::default());
    let turn = Turn::start(Vec::new()).await;
    // Ann called and Bob accepted; Cem answers later.
    let two = call_of(&["ann", "bob"], 1);
    let mut all = vec![
        Client::join(&server, &turn, "ann", two.clone()),
        Client::join(&server, &turn, "bob", two),
    ];
    until("the first two talk", 30, || {
        all[0].got("bob", Slot::Mic) > 20 && all[1].got("ann", Slot::Mic) > 20
    })
    .await;
    let three = call_of(&["ann", "bob", "cem"], 2);
    // Cem's offers may come before the others learn about Cem.
    all.push(Client::join(&server, &turn, "cem", three.clone()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    for c in &all {
        c.handle.set_call(three.clone(), HashSet::new());
    }
    for a in &all {
        for b in all.iter().filter(|b| b.name != a.name) {
            let what = format!("{} hears {}", a.name, b.name);
            until(&what, 30, || a.got(b.name, Slot::Mic) > 50).await;
        }
        for f in &a.seen.lock().unwrap().frames {
            let name = f.client.strip_prefix("client-").unwrap();
            assert_eq!(f.data, speech(name, f.rtp_timestamp / 960));
        }
    }
    let stats = all[0].handle.stats();
    until("statistics", 5, || stats.borrow().len() == 2).await;
    assert!(stats.borrow().values().all(|s| s.relayed()));

    // Bob turns the camera on: no negotiation, both others see it.
    all[1].handle.publish(Slot::Cam, Codec::Vp8);
    let camera = all[1].handle.clone();
    let filming = tokio::spawn(async move {
        for n in 0..u32::MAX {
            camera.send_frame(
                Slot::Cam,
                EncodedFrame {
                    codec: Codec::Vp8,
                    rtp_timestamp: n * 3000,
                    data: vp8(n.is_multiple_of(10), 9, 4_000).into(),
                    keyframe: n.is_multiple_of(10),
                    audio_level: None,
                },
            );
            tokio::time::sleep(Duration::from_millis(33)).await;
        }
    });
    for c in [&all[0], &all[2]] {
        until("the camera", 15, || c.got("bob", Slot::Cam) > 20).await;
        let seen = c.seen.lock().unwrap();
        assert_eq!(seen.media["bob"], (true, false));
    }
    filming.abort();

    // Cem hangs up: the others get new keys and go on.
    let before = all[0].seen.lock().unwrap().keys.clone().unwrap().epoch;
    let two = call_of(&["ann", "bob"], 3);
    for c in &all {
        c.handle.set_call(two.clone(), HashSet::new());
    }
    until("the end for Cem", 5, || {
        all[2].seen.lock().unwrap().closed == Some(CallEnd::Left)
    })
    .await;
    until("new keys", 10, || {
        let seen = all[0].seen.lock().unwrap();
        seen.keys.as_ref().is_some_and(|k| k.epoch > before + 1)
    })
    .await;
    let heard = all[0].got("bob", Slot::Mic);
    until("the call goes on", 10, || {
        all[0].got("bob", Slot::Mic) > heard + 50
    })
    .await;
    let seen = all[0].seen.lock().unwrap();
    assert_eq!(seen.states["bob"], LinkState::Connected);
    assert_eq!(seen.closed, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whoever_unblocks_the_other_talks_to_them_again() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let server = Arc::new(Server::default());
    let turn = Turn::start(Vec::new()).await;
    let two = call_of(&["ann", "bob"], 1);
    let ann = Client::join(&server, &turn, "ann", two.clone());
    let bob = Client::join(&server, &turn, "bob", two.clone());
    let talk = async |what: &str| {
        let (a, b) = (ann.got("bob", Slot::Mic), bob.got("ann", Slot::Mic));
        until(what, 20, || {
            ann.got("bob", Slot::Mic) > a + 20 && bob.got("ann", Slot::Mic) > b + 20
        })
        .await;
    };
    talk("both talk").await;
    keep_relay(&turn);
    ann.handle.publish(Slot::Cam, Codec::Vp8);
    let camera = |of: &Client, from: &str| {
        let seen = of.seen.lock().unwrap();
        seen.media.get(from).is_some_and(|m| m.0)
    };
    // The lower account offers by itself, the higher one usually waits.
    for (who, other) in [(&ann, "bob"), (&bob, "ann")] {
        let blocked = HashSet::from([other.to_owned()]);
        who.handle.set_call(two.clone(), blocked);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let silent = if who.name == "ann" { &bob } else { &ann };
        let heard = || (who.got(other, Slot::Mic), silent.got(who.name, Slot::Mic));
        let before = heard();
        // Longer than it takes to notice a lost connection: it is still there,
        // so the call does not end for the other side.
        tokio::time::sleep(Duration::from_secs(8)).await;
        assert_eq!(heard(), before);
        let link = silent.seen.lock().unwrap().states[who.name];
        assert_eq!(link, LinkState::Connected);
        assert!(!camera(silent, who.name), "a blocked person sees no camera");
        who.handle.set_call(two.clone(), HashSet::new());
        talk(&format!("{} unblocked {other}", who.name)).await;
        until("the camera is back", 5, || camera(&bob, "ann")).await;
    }
    assert_eq!(ann.seen.lock().unwrap().closed, None);
    assert_eq!(bob.seen.lock().unwrap().closed, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_relay_during_a_block_does_not_end_the_call() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let server = Arc::new(Server::default());
    let turn = Turn::start(Vec::new()).await;
    let two = call_of(&["ann", "bob"], 1);
    let ann = Client::join(&server, &turn, "ann", two.clone());
    let bob = Client::join(&server, &turn, "bob", two.clone());
    until("both talk", 20, || {
        ann.got("bob", Slot::Mic) > 20 && bob.got("ann", Slot::Mic) > 20
    })
    .await;
    keep_relay(&turn);
    let blocked = HashSet::from(["ann".to_owned()]);
    bob.handle.set_call(two.clone(), blocked);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let heard = || (ann.got("bob", Slot::Mic), bob.got("ann", Slot::Mic));
    let before = heard();
    // Once the blocked side moves, once the other.
    ann.new_relay(&turn).await;
    bob.new_relay(&turn).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(heard(), before);
    for (who, other) in [(&ann, "bob"), (&bob, "ann")] {
        let seen = who.seen.lock().unwrap();
        assert_eq!(seen.states[other], LinkState::Connected);
        assert_eq!(seen.closed, None);
    }
    bob.handle.set_call(two, HashSet::new());
    until("both talk again", 20, || {
        ann.got("bob", Slot::Mic) > before.0 + 20 && bob.got("ann", Slot::Mic) > before.1 + 20
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_offer_that_was_blocked_is_made_again_after_unblocking() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let server = Arc::new(Server::default());
    let turn = Turn::start(Vec::new()).await;
    let two = call_of(&["ann", "bob"], 1);
    // The higher account blocks before the first offer of the lower one comes.
    let bob = Client::join(&server, &turn, "bob", two.clone());
    let blocked = HashSet::from(["ann".to_owned()]);
    bob.handle.set_call(two.clone(), blocked);
    let ann = Client::join(&server, &turn, "ann", two.clone());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(bob.got("ann", Slot::Mic), 0);
    bob.handle.set_call(two, HashSet::new());
    until("both talk", 20, || {
        ann.got("bob", Slot::Mic) > 20 && bob.got("ann", Slot::Mic) > 20
    })
    .await;
    assert_eq!(ann.seen.lock().unwrap().closed, None);
    assert_eq!(bob.seen.lock().unwrap().closed, None);
}

/// As the server does; without it the relay stops after 15 seconds.
fn keep_relay(turn: &Turn) {
    let relay = Arc::downgrade(&turn.manager);
    tokio::spawn(async move {
        while let Some(relay) = relay.upgrade() {
            relay.authorize("ann", true);
            relay.authorize("bob", true);
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
}

/// Ann's offer is on its way when Bob unblocks Ann and offers too.
async fn crossing_offers(turn: &Turn, answer: u64) -> [Client; 2] {
    let server = Arc::new(Server {
        delay: [AtomicU64::new(1_500), AtomicU64::new(answer)],
        ..Server::default()
    });
    let two = call_of(&["ann", "bob"], 1);
    let bob = Client::join(&server, turn, "bob", two.clone());
    let blocked = HashSet::from(["ann".to_owned()]);
    bob.handle.set_call(two.clone(), blocked);
    let ann = Client::join(&server, turn, "ann", two.clone());
    tokio::time::sleep(Duration::from_millis(700)).await;
    bob.handle.set_call(two, HashSet::new());
    keep_relay(turn);
    [ann, bob]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crossing_offers_connect_when_the_answer_takes_long() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let turn = Turn::start(Vec::new()).await;
    for answer in [4_000, 8_000] {
        let [ann, bob] = crossing_offers(&turn, answer).await;
        until("both talk", 25, || {
            ann.got("bob", Slot::Mic) > 20 && bob.got("ann", Slot::Mic) > 20
        })
        .await;
        // The offer that came twice, and its answer, change nothing.
        tokio::time::sleep(Duration::from_millis(answer + 1_000)).await;
        let before = (ann.got("bob", Slot::Mic), bob.got("ann", Slot::Mic));
        until("they still talk", 5, || {
            ann.got("bob", Slot::Mic) > before.0 + 50 && bob.got("ann", Slot::Mic) > before.1 + 50
        })
        .await;
        assert_eq!(ann.seen.lock().unwrap().closed, None);
        assert_eq!(bob.seen.lock().unwrap().closed, None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_that_never_comes_ends_the_call_in_time() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let turn = Turn::start(Vec::new()).await;
    let start = std::time::Instant::now();
    let [ann, _bob] = crossing_offers(&turn, 600_000).await;
    until("ann gives up", 40, || {
        ann.seen.lock().unwrap().closed.is_some()
    })
    .await;
    let failed = Some(CallEnd::ConnectFailed("bob".to_owned()));
    assert_eq!(ann.seen.lock().unwrap().closed, failed);
    let after = start.elapsed().as_secs();
    assert!((29..36).contains(&after), "after {after} s");
}

// One thread: what is handed in between two waits is still queued.
#[tokio::test]
async fn a_restarted_camera_does_not_show_what_was_queued() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let server = Arc::new(Server::default());
    let turn = Turn::start(Vec::new()).await;
    let two = call_of(&["ann", "bob"], 1);
    let ann = Client::join(&server, &turn, "ann", two.clone());
    let bob = Client::join(&server, &turn, "bob", two);
    let film = |tag: u8, n: u32| {
        let frame = EncodedFrame {
            codec: Codec::Vp8,
            rtp_timestamp: n * 3000,
            data: vp8(true, tag, 500).into(),
            keyframe: true,
            audio_level: None,
        };
        ann.handle.send_frame(Slot::Cam, frame)
    };
    ann.handle.publish(Slot::Cam, Codec::Vp8);
    let mut n = 0;
    until("the camera", 30, || {
        n += 1;
        film(1, n);
        bob.got("ann", Slot::Cam) > 10
    })
    .await;
    for _ in 0..50 {
        n += 1;
        assert!(film(2, n));
    }
    ann.handle.unpublish(Slot::Cam);
    ann.handle.publish(Slot::Cam, Codec::Vp8);
    let shows = |tag: u8| {
        let seen = bob.seen.lock().unwrap();
        seen.frames.iter().any(|f| f.data == vp8(true, tag, 500))
    };
    until("the new picture", 10, || {
        n += 1;
        film(3, n);
        shows(3)
    })
    .await;
    assert!(!shows(2));

    // Neither does one that goes on in another codec.
    for _ in 0..50 {
        n += 1;
        assert!(film(4, n));
    }
    ann.handle.publish(Slot::Cam, Codec::H264);
    ann.handle.publish(Slot::Cam, Codec::Vp8);
    until("the picture after the change", 10, || {
        n += 1;
        film(5, n);
        shows(5)
    })
    .await;
    assert!(!shows(4));
}
