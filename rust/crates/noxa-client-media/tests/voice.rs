//! Voice sessions against the real SFU of the server and a real TURN server.

mod common;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use common::{Turn, delivered, until, vp8};
use noxa_client::e2ee::MediaKeyRequest;
use noxa_client_media::keys::{Identity, KeyState, KeyStatus, MediaScope, RosterMember};
use noxa_client_media::voice::{self, VoiceConfig, VoiceEvent, VoiceHandle, VoiceLink};
use noxa_client_media::{
    AudioLevel, Codec, EncodedFrame, LinkState, MediaLink, MediaReason, ReceivedFrame, Slot,
};
use noxa_netproto::{IceCandidate, IceServer, MediaLimits, WebRTCOffer};
use noxa_turn::Manager;
use noxa_webrtc::{
    Engine, MediaPolicy, MediaWriteError, NetworkConfig, Router, RtpPacket, TrackWriter,
    VideoBounds, Voice,
};

const CHANNEL: i64 = 5;

/// The server: the real SFU, and what the control connection would carry.
struct Server {
    /// Tests share one process, and with it the replay lines of the devices.
    name: String,
    voice: Arc<Voice>,
    udp: String,
    /// Every key that was handed over: from, to, channel.
    keys: Mutex<Vec<[String; 3]>>,
    /// The next key like this is accepted and then lost.
    lose: Mutex<Option<[String; 3]>>,
    /// Whose path loses video packets.
    lossy: Mutex<HashMap<String, Lossy>>,
    clients: Mutex<HashMap<String, VoiceHandle>>,
    roster: Mutex<Vec<RosterMember>>,
}

impl Server {
    fn start() -> Arc<Self> {
        // Another process may take the free port before the engine does.
        let start = |_| {
            let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let udp = probe.local_addr().unwrap().to_string();
            drop(probe);
            let network = NetworkConfig {
                udp_addr: udp.clone(),
                ..NetworkConfig::default()
            };
            let policy = MediaPolicy { e2ee: true };
            let bounds = VideoBounds::default();
            let engine = Engine::new_with_media_policy(&[], false, network, bounds, policy);
            Some((engine.ok()?, udp))
        };
        let (engine, udp) = (0..20).find_map(start).expect("a free port");
        let voice = Voice::new(engine, Router::new());
        let server = Arc::new(Self {
            name: udp.clone(),
            voice: Arc::clone(&voice),
            udp,
            keys: Mutex::default(),
            lose: Mutex::default(),
            lossy: Mutex::default(),
            clients: Mutex::default(),
            roster: Mutex::default(),
        });
        let weak = Arc::downgrade(&server);
        voice.set_offer_sender(Some(Arc::new(move |id: &str, sdp: &str| {
            let server = weak.upgrade().ok_or("server gone")?;
            let handle = server.client(id).ok_or("client gone")?;
            handle.server_offer(sdp.to_owned());
            Ok(())
        })));
        server
    }

    fn user(&self, id: &str) -> String {
        format!("user-{}-{id}", self.name.replace(':', "-"))
    }

    fn client(&self, id: &str) -> Option<VoiceHandle> {
        self.clients.lock().unwrap().get(id).cloned()
    }

    fn announce(&self) {
        let roster = self.roster.lock().unwrap().clone();
        for handle in self.clients.lock().unwrap().values() {
            handle.set_roster(roster.clone());
        }
    }

    /// `id` leaves the channel; its session is told nothing.
    fn remove(&self, id: &str) -> VoiceHandle {
        self.roster.lock().unwrap().retain(|m| m.client_id != id);
        let handle = self.clients.lock().unwrap().remove(id).unwrap();
        self.voice.leave_channel(id, CHANNEL);
        self.announce();
        handle
    }
}

/// Stands between a client and the server and drops every 25th video packet.
#[derive(Clone)]
struct Lossy {
    addr: String,
    lost: Arc<AtomicU64>,
    repaired: Arc<AtomicBool>,
}

impl Lossy {
    async fn new(server: &str, uplink: bool) -> Self {
        let near = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let far = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        far.connect(server).await.unwrap();
        let addr = near.local_addr().unwrap().to_string();
        let lost = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&lost);
        let repaired = Arc::new(AtomicBool::new(false));
        let clean = Arc::clone(&repaired);
        tokio::spawn(async move {
            let (mut up, mut down, mut video) = (vec![0; 4096], vec![0; 4096], 0u64);
            let mut client = None;
            // Big SRTP packets; everything small is audio or control.
            let mut passes = |packet: &[u8]| {
                if clean.load(Ordering::Relaxed) || packet.len() < 600 || packet[0] >> 6 != 2 {
                    return true;
                }
                video += 1;
                if video % 25 == 0 {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                video % 25 != 0
            };
            loop {
                tokio::select! {
                    Ok((n, from)) = near.recv_from(&mut up) => {
                        client = Some(from);
                        if !uplink || passes(&up[..n]) {
                            let _ = far.send(&up[..n]).await;
                        }
                    }
                    Ok(n) = far.recv(&mut down) => {
                        if let Some(client) = client
                            && (uplink || passes(&down[..n]))
                        {
                            let _ = near.send_to(&down[..n], client).await;
                        }
                    }
                }
            }
        });
        Self {
            addr,
            lost,
            repaired,
        }
    }

    /// Our own candidates stay hidden, so the server answers on this path.
    fn offer(sdp: &str) -> String {
        let lines = sdp.lines().filter(|l| !l.starts_with("a=candidate"));
        lines.map(|l| format!("{l}\r\n")).collect()
    }

    fn answer(&self, sdp: &str, server: &str) -> String {
        let spaced = |addr: &str| addr.replace(':', " ");
        assert!(sdp.contains(&spaced(server)), "{sdp}");
        sdp.replace(&spaced(server), &spaced(&self.addr))
    }
}

struct Link {
    server: Arc<Server>,
    id: String,
    ice: Mutex<Vec<IceServer>>,
    generation: AtomicU64,
    alive: AtomicBool,
}

impl MediaLink for Link {
    async fn identity(&self) -> Result<Identity, MediaReason> {
        Ok(Identity {
            client_id: self.id.clone(),
            principal: self.server.user(&self.id),
            device: format!("device-{}", self.id),
        })
    }

    fn current(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    async fn ice_servers(&self) -> Vec<IceServer> {
        self.ice.lock().unwrap().clone()
    }

    async fn relay_generation(&self) -> Result<u64, String> {
        Ok(self.generation.load(Ordering::Relaxed))
    }

    async fn send_key(&self, request: MediaKeyRequest, _: Weak<()>) -> Result<(), String> {
        let target = request.device.strip_prefix("device-").unwrap();
        let handle = self.server.client(target).ok_or("device_unavailable")?;
        let (user, device) = (self.server.user(&self.id), format!("device-{}", self.id));
        let key = [&self.id, target, &request.scope.id].map(str::to_owned);
        let lost = self.server.lose.lock().unwrap().take_if(|l| *l == key);
        if lost.is_none() {
            handle.media_key(delivered(&request, &user, &device));
        }
        self.server.keys.lock().unwrap().push(key);
        Ok(())
    }
}

impl VoiceLink for Link {
    async fn offer(&self, offer: WebRTCOffer) -> Result<String, String> {
        assert_eq!(offer.media_e2ee, noxa_netproto::MEDIA_E2EE_VERSION);
        let (server, id) = (Arc::clone(&self.server), self.id.clone());
        let lossy = server.lossy.lock().unwrap().get(&id).cloned();
        let work = move || {
            let sdp = match &lossy {
                Some(_) => Lossy::offer(&offer.sdp),
                None => offer.sdp.clone(),
            };
            let slots = offer.tracks.into_iter().map(|t| (t.track_id, t.slot));
            server.voice.declare_track_slots(&id, &slots.collect());
            let handle = server.client(&id).ok_or("client gone")?;
            let hidden = lossy.is_some();
            let trickle = move |candidate: &str, mid: &str, index: u16| {
                if hidden {
                    return;
                }
                handle.server_candidate(IceCandidate {
                    candidate: candidate.to_owned(),
                    sdp_mid: mid.to_owned(),
                    sdp_mline_index: index,
                    peer: String::new(),
                });
            };
            let answer = server
                .voice
                .handle_offer(&id, &sdp, Some(Arc::new(trickle)))
                .map_err(|e| e.to_string())?;
            Ok(match lossy {
                Some(lossy) => lossy.answer(&answer, &server.udp),
                None => answer,
            })
        };
        tokio::task::spawn_blocking(work).await.unwrap()
    }

    async fn answer(&self, sdp: String) -> Result<(), String> {
        let (server, id) = (Arc::clone(&self.server), self.id.clone());
        let work = move || {
            server
                .voice
                .handle_answer(&id, &sdp)
                .map_err(|e| e.to_string())
        };
        tokio::task::spawn_blocking(work).await.unwrap()
    }

    async fn candidate(&self, c: IceCandidate) -> Result<(), String> {
        if self.server.lossy.lock().unwrap().contains_key(&self.id) {
            return Ok(());
        }
        let voice = &self.server.voice;
        voice
            .add_ice_candidate(&self.id, &c.candidate, &c.sdp_mid, c.sdp_mline_index)
            .map_err(|e| e.to_string())
    }

    fn limits(&self) -> MediaLimits {
        MediaLimits::default()
    }
}

#[derive(Default)]
struct Seen {
    frames: Vec<ReceivedFrame>,
    states: Vec<LinkState>,
    keys: Option<KeyStatus>,
    keyframes: usize,
    closed: Option<MediaReason>,
    failed: Vec<String>,
}

struct Client {
    id: String,
    handle: VoiceHandle,
    link: Arc<Link>,
    seen: Arc<Mutex<Seen>>,
}

impl Client {
    /// Joins the channel. With `ice` it may use that relay and nothing else.
    fn join(server: &Arc<Server>, id: &str, ice: Option<Vec<IceServer>>) -> Self {
        let link = Arc::new(Link {
            server: Arc::clone(server),
            id: id.to_owned(),
            generation: AtomicU64::new(u64::from(ice.is_some())),
            ice: Mutex::new(ice.clone().unwrap_or_default()),
            alive: AtomicBool::new(true),
        });
        server.roster.lock().unwrap().push(RosterMember {
            client_id: id.to_owned(),
            unique_id: server.user(id),
            media_device: format!("device-{id}"),
            scope: MediaScope::Channel(CHANNEL),
            invisible: false,
            nickname: String::new(),
        });
        server.voice.join_channel(id, CHANNEL);
        let config = VoiceConfig {
            channel: CHANNEL,
            connection: format!("{}-{id}", server.name),
            roster: server.roster.lock().unwrap().clone(),
            publish: vec![(Slot::Mic, Codec::Opus)],
            relay_only: ice.is_some(),
        };
        let (handle, mut outputs) = voice::start(Arc::clone(&link), config);
        server
            .clients
            .lock()
            .unwrap()
            .insert(id.to_owned(), handle.clone());
        server.announce();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let to = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(frame) = outputs.frames.recv() => to.lock().unwrap().frames.push(frame),
                    event = outputs.events.recv() => {
                        let mut seen = to.lock().unwrap();
                        match event {
                            Some(VoiceEvent::State(state)) => seen.states.push(state),
                            Some(VoiceEvent::Keys(status)) => seen.keys = Some(status),
                            Some(VoiceEvent::KeyframeNeeded(_)) => seen.keyframes += 1,
                            Some(VoiceEvent::Closed(reason)) => seen.closed = Some(reason),
                            Some(VoiceEvent::NegotiationFailed(e)) => seen.failed.push(e),
                            Some(_) => {}
                            None => return,
                        }
                    }
                }
            }
        });
        let talking = handle.clone();
        let who = id.as_bytes()[0];
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_millis(20));
            for n in 0..u32::MAX {
                timer.tick().await;
                let frame = EncodedFrame {
                    codec: Codec::Opus,
                    rtp_timestamp: n * 960,
                    data: speech(who, n).into(),
                    keyframe: true,
                    audio_level: Some(AudioLevel {
                        level: 20,
                        voice: true,
                    }),
                };
                if !talking.send_frame(Slot::Mic, frame) && n > 100_000 {
                    return;
                }
            }
        });
        Self {
            id: id.to_owned(),
            handle,
            link,
            seen,
        }
    }

    fn heard(&self, from: &Client, slot: Slot) -> usize {
        let seen = self.seen.lock().unwrap();
        let of = |f: &&ReceivedFrame| f.client == from.id && f.slot == slot;
        seen.frames.iter().filter(of).count()
    }

    fn forget(&self) {
        self.seen.lock().unwrap().frames.clear();
    }

    fn report(&self) -> String {
        let seen = self.seen.lock().unwrap();
        let stats = self.handle.stats().borrow().clone();
        let failed = &seen.failed;
        format!(
            "{}: {:?} {:?} {failed:?} {stats:?}",
            self.id, seen.states, seen.keys
        )
    }

    fn epoch(&self) -> u64 {
        self.seen
            .lock()
            .unwrap()
            .keys
            .as_ref()
            .map_or(0, |k| k.epoch)
    }
}

/// The counter comes from the timestamp, so a receiver can check the content.
fn speech(who: u8, n: u32) -> Vec<u8> {
    let mut data = vec![0xf8, who];
    data.extend_from_slice(&n.to_be_bytes());
    data.extend_from_slice(b"what I say in private");
    data
}

fn check_speech(client: &Client) {
    for f in &client.seen.lock().unwrap().frames {
        if f.slot == Slot::Mic {
            assert_eq!(
                f.data,
                speech(f.client.as_bytes()[0], f.rtp_timestamp / 960)
            );
        }
    }
}

async fn all_hear(clients: &[&Client], frames: usize) {
    clients.iter().for_each(|c| c.forget());
    for a in clients {
        for b in clients.iter().filter(|b| b.id != a.id) {
            let what = format!("{} hears {}", a.id, b.id);
            let end = Instant::now() + Duration::from_secs(40);
            while a.heard(b, Slot::Mic) < frames {
                assert!(
                    Instant::now() < end,
                    "timed out: {what}\n{}\n{}",
                    a.report(),
                    b.report()
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        check_speech(a);
    }
}

/// What the server can record of a channel.
#[derive(Default)]
struct Tap(Mutex<Vec<(u32, Vec<u8>)>>);

impl TrackWriter for Tap {
    fn write_rtp(&self, packet: &RtpPacket) -> Result<(), MediaWriteError> {
        let packet = (packet.header.timestamp, packet.payload.clone());
        self.0.lock().unwrap().push(packet);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_members_talk_and_share_video_and_one_leaves() {
    let server = Server::start();
    let turn = Turn::start(vec![server.udp.clone()]).await;
    let one = Client::join(&server, "1", None);
    let two = Client::join(&server, "2", None);
    let three = Client::join(&server, "3", Some(turn.servers("s3", false)));
    all_hear(&[&one, &two, &three], 50).await;
    let state = one.seen.lock().unwrap().keys.clone().unwrap();
    assert_eq!((state.state, state.devices), (KeyState::Encrypted, 2));

    // The third member has no direct path.
    let relayed = three.handle.stats();
    until("statistics", 5, || relayed.borrow().rtt_ms.is_some()).await;
    assert_eq!(relayed.borrow().local_candidate, "relay");
    until("rates", 5, || relayed.borrow().bitrate_in > Some(1_000)).await;
    assert_eq!(relayed.borrow().tracks.len(), 2);
    until("own loss", 10, || relayed.borrow().mic_loss_out.is_some()).await;
    assert!(!one.handle.stats().borrow().relayed());

    // One shares a camera, the others watch it.
    one.handle.publish(Slot::Cam, Codec::Vp8);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let publication = server.voice.publish_video("1", "cam", 0, true).unwrap();
    for id in ["2", "3"] {
        let session = server.voice.video_watch_session(id);
        let watching = server
            .voice
            .watch_video(id, "1", "cam", publication, 1, session, true);
        assert!(watching.unwrap());
    }
    let camera = one.handle.clone();
    let filming = tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_millis(33));
        for n in 0..u32::MAX {
            timer.tick().await;
            let keyframe = n.is_multiple_of(30);
            camera.send_frame(
                Slot::Cam,
                EncodedFrame {
                    codec: Codec::Vp8,
                    rtp_timestamp: n * 3000,
                    data: vp8(keyframe, (n % 251) as u8, 6_000).into(),
                    keyframe,
                    audio_level: None,
                },
            );
        }
    });
    for watcher in [&two, &three] {
        let what = format!("{} sees the camera", watcher.id);
        until(&what, 30, || watcher.heard(&one, Slot::Cam) >= 40).await;
        let seen = watcher.seen.lock().unwrap();
        let video: Vec<_> = seen.frames.iter().filter(|f| f.slot == Slot::Cam).collect();
        assert!(video[0].keyframe && video[0].codec == Codec::Vp8);
        for f in video {
            let n = f.rtp_timestamp / 3000;
            assert_eq!(f.data, vp8(n.is_multiple_of(30), (n % 251) as u8, 6_000));
        }
    }
    filming.abort();

    // The third leaves: new keys, and the others go on without a gap.
    let before = (one.epoch(), two.epoch());
    let gone = server.remove("3");
    until("new keys", 10, || {
        one.epoch() > before.0 + 1 && two.epoch() > before.1 + 1
    })
    .await;
    assert_eq!(one.seen.lock().unwrap().keys.as_ref().unwrap().devices, 1);
    all_hear(&[&one, &two], 50).await;

    gone.close();
    until("the end", 5, || three.seen.lock().unwrap().closed.is_some()).await;
    // A lost control connection ends the session by itself.
    two.link.alive.store(false, Ordering::Relaxed);
    until("the end", 5, || {
        two.seen.lock().unwrap().closed == Some(MediaReason::Closed)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_server_sees_only_ciphertext() {
    let server = Server::start();
    let one = Client::join(&server, "1", None);
    let two = Client::join(&server, "2", None);
    let tap = Arc::new(Tap::default());
    let writer: Arc<dyn TrackWriter> = Arc::clone(&tap) as _;
    server.voice.add_tap(CHANNEL, "tap", Some(writer), None);
    all_hear(&[&one, &two], 50).await;
    let taken = tap.0.lock().unwrap();
    let private = b"in private";
    assert!(!taken.is_empty());
    assert!(
        taken
            .iter()
            .all(|(_, p)| !p.windows(private.len()).any(|w| w == private))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_renewed_relay_lease_moves_the_media_over_tcp() {
    let server = Server::start();
    let turn = Turn::start(vec![server.udp.clone()]).await;
    let one = Client::join(&server, "1", None);
    let two = Client::join(&server, "2", Some(turn.servers("old", true)));
    all_hear(&[&one, &two], 50).await;
    *two.link.ice.lock().unwrap() = turn.servers("new", true);
    two.link.generation.store(2, Ordering::Relaxed);
    two.handle.relay_changed();
    tokio::time::sleep(Duration::from_secs(4)).await;
    // The old allocation is not needed any more.
    turn.manager.revoke("old");
    all_hear(&[&one, &two], 100).await;
    assert_eq!(two.handle.stats().borrow().local_candidate, "relay");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn voice_comes_back_after_the_server_lost_the_peer() {
    let server = Server::start();
    let one = Client::join(&server, "1", None);
    let two = Client::join(&server, "2", None);
    all_hear(&[&one, &two], 50).await;
    let keys = two.epoch();
    server.voice.close_peer("2");
    server.voice.join_channel("2", CHANNEL);
    let lost = || {
        let seen = two.seen.lock().unwrap();
        seen.states
            .iter()
            .filter(|s| **s != LinkState::Connected)
            .count()
            >= 2
    };
    until("the loss is reported", 40, lost).await;
    until("the connection is back", 60, || {
        two.seen.lock().unwrap().states.last() == Some(&LinkState::Connected)
    })
    .await;
    all_hear(&[&one, &two], 50).await;
    // Same channel, same keys.
    assert_eq!(two.epoch(), keys);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_moved_to_another_channel_gets_new_keys_there() {
    let server = Server::start();
    let one = Client::join(&server, "1", None);
    let two = Client::join(&server, "2", None);
    let three = Client::join(&server, "3", None);
    all_hear(&[&one, &two, &three], 20).await;
    {
        let mut roster = server.roster.lock().unwrap();
        for m in roster.iter_mut().filter(|m| m.client_id != "1") {
            m.scope = MediaScope::Channel(6);
        }
        let roster = roster.clone();
        for c in [&two, &three] {
            server.voice.leave_channel(&c.id, CHANNEL);
            server.voice.join_channel(&c.id, 6);
            c.handle.move_channel(6, roster.clone());
        }
        one.handle.set_roster(roster);
    }
    all_hear(&[&two, &three], 50).await;
    one.forget();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(one.heard(&two, Slot::Mic), 0);
    let speaking: HashSet<String> = HashSet::from(["3".to_owned()]);
    two.handle.set_speakers(speaking);
}

/// Frames that wait in the queue, marked by their time.
const QUEUED: u32 = 1_000_000;

fn hand_in(client: &Client, frames: u32) {
    let who = client.id.as_bytes()[0];
    for n in QUEUED..QUEUED + frames {
        let frame = EncodedFrame {
            codec: Codec::Opus,
            rtp_timestamp: n * 960,
            data: speech(who, n).into(),
            keyframe: true,
            audio_level: None,
        };
        assert!(client.handle.send_frame(Slot::Mic, frame));
    }
}

// One thread: the session runs only while the test waits, so everything
// handed in between two waits is still queued.
#[tokio::test]
async fn what_was_said_before_a_move_never_reaches_the_new_channel() {
    let server = Server::start();
    let one = Client::join(&server, "1", None);
    let two = Client::join(&server, "2", None);
    all_hear(&[&one, &two], 20).await;
    let tap = Arc::new(Tap::default());
    let writer: Arc<dyn TrackWriter> = Arc::clone(&tap) as _;
    server.voice.add_tap(6, "tap", Some(writer), None);

    server.voice.leave_channel("1", CHANNEL);
    server.voice.join_channel("1", 6);
    let mut roster = server.roster.lock().unwrap().clone();
    roster[0].scope = MediaScope::Channel(6);
    hand_in(&one, 100);
    one.handle.move_channel(6, roster);
    until("speech in the new channel", 20, || {
        tap.0.lock().unwrap().len() > 50
    })
    .await;
    let old = |(at, _): &&(u32, Vec<u8>)| *at >= QUEUED * 960;
    assert_eq!(tap.0.lock().unwrap().iter().filter(old).count(), 0);
}

#[tokio::test]
async fn a_restarted_publication_or_a_join_drops_what_was_queued() {
    let server = Server::start();
    let one = Client::join(&server, "1", None);
    let two = Client::join(&server, "2", None);
    all_hear(&[&one, &two], 20).await;
    let queued = || {
        let seen = two.seen.lock().unwrap();
        let old = |f: &&ReceivedFrame| f.rtp_timestamp >= QUEUED * 960;
        seen.frames.iter().filter(old).count()
    };
    hand_in(&one, 100);
    one.handle.unpublish(Slot::Mic);
    one.handle.publish(Slot::Mic, Codec::Opus);
    all_hear(&[&one, &two], 50).await;
    assert_eq!(queued(), 0);

    let mut roster = server.roster.lock().unwrap().clone();
    let mut joiner = roster[0].clone();
    joiner.client_id = "9".to_owned();
    joiner.unique_id = server.user("9");
    joiner.media_device = "device-9".to_owned();
    roster.push(joiner);
    hand_in(&one, 100);
    one.handle.set_roster(roster);
    all_hear(&[&one, &two], 50).await;
    assert_eq!(queued(), 0);

    // Muting ends with silence, not with a cut: these are still for them.
    hand_in(&one, 10);
    until("queued speech", 5, || queued() > 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_old_relay_stays_until_a_new_one_works() {
    let server = Server::start();
    let turn = Turn::start(vec![server.udp.clone()]).await;
    let one = Client::join(&server, "1", None);
    let two = Client::join(&server, "2", Some(turn.servers("old", true)));
    all_hear(&[&one, &two], 50).await;

    // The new lease names a relay that is not up yet.
    // Both sockets keep its port free of other programs without answering.
    // UDP first: Windows gives TCP ports in a row, which may all be taken for UDP.
    let (addr, reserved) = (0..200)
        .find_map(|_| {
            let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = udp.local_addr().unwrap();
            let tcp = tokio::net::TcpSocket::new_v4().unwrap();
            tcp.bind(addr).ok()?;
            Some((addr.to_string(), (tcp, udp)))
        })
        .expect("a port that is free for TCP and UDP");
    let manager = Manager::new("test", 32, 1 << 22);
    manager.register("new", "new");
    manager.authorize("new", true);
    let lease = manager.issue("new").unwrap();
    *two.link.ice.lock().unwrap() = vec![IceServer {
        urls: vec![format!("turn:{addr}?transport=tcp")],
        username: lease.username,
        credential: lease.password,
    }];
    two.link.generation.store(2, Ordering::Relaxed);
    // The server renews an authorization while its session is alive.
    let sessions = [
        (Arc::clone(&turn.manager), "old"),
        (Arc::clone(&manager), "new"),
    ];
    tokio::spawn(async move {
        loop {
            sessions.iter().for_each(|(m, s)| m.authorize(s, true));
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    let states = two.seen.lock().unwrap().states.len();
    two.handle.relay_changed();
    for _ in 0..4 {
        all_hear(&[&one, &two], 45).await;
    }
    assert_eq!(two.seen.lock().unwrap().states.len(), states);
    // Any other ICE restart keeps the old relay too.
    two.handle.resumed();
    tokio::time::sleep(Duration::from_secs(1)).await;
    all_hear(&[&one, &two], 50).await;

    drop(reserved);
    let _new = Turn::start_at(&addr, manager, vec![server.udp.clone()]).await;
    // The retries are at most 30 s apart. A restart must not lose the media.
    for _ in 0..35 {
        all_hear(&[&one, &two], 45).await;
    }
    drop(turn);
    all_hear(&[&one, &two], 100).await;
    assert_eq!(two.handle.stats().borrow().local_candidate, "relay");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lost_video_packets_are_sent_again_in_both_directions() {
    for uplink in [true, false] {
        let server = Server::start();
        let path = Lossy::new(&server.udp, uplink).await;
        let whose = if uplink { "1" } else { "2" };
        server
            .lossy
            .lock()
            .unwrap()
            .insert(whose.to_owned(), path.clone());
        let one = Client::join(&server, "1", None);
        let two = Client::join(&server, "2", None);
        all_hear(&[&one, &two], 50).await;
        one.handle.publish(Slot::Cam, Codec::Vp8);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let publication = server.voice.publish_video("1", "cam", 0, true).unwrap();
        let session = server.voice.video_watch_session("2");
        let watching = server
            .voice
            .watch_video("2", "1", "cam", publication, 1, session, true);
        assert!(watching.unwrap());
        let camera = one.handle.clone();
        let bytes = Arc::new(AtomicUsize::new(6_000));
        let size = Arc::clone(&bytes);
        // One keyframe a second: a loss that is not repaired freezes the rest.
        let filming = tokio::spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_millis(33));
            for n in 0..u32::MAX {
                timer.tick().await;
                let keyframe = n.is_multiple_of(30);
                let frame = EncodedFrame {
                    codec: Codec::Vp8,
                    rtp_timestamp: n * 3000,
                    data: vp8(keyframe, (n % 251) as u8, size.load(Ordering::Relaxed)).into(),
                    keyframe,
                    audio_level: None,
                };
                camera.send_frame(Slot::Cam, frame);
            }
        });
        until("the camera", 30, || two.heard(&one, Slot::Cam) >= 10).await;
        two.forget();
        let before = path.lost.load(Ordering::Relaxed);
        until("300 frames", 30, || two.heard(&one, Slot::Cam) >= 300).await;
        let lost = path.lost.load(Ordering::Relaxed) - before;
        let times: Vec<u32> = {
            let seen = two.seen.lock().unwrap();
            let frames = seen.frames.iter().filter(|f| f.slot == Slot::Cam);
            frames.map(|f| f.rtp_timestamp / 3000).collect()
        };
        // At 4% loss GCC can hold its rate indefinitely. Restore the path
        // after measuring repairs, then offer more than the starting bitrate.
        path.repaired.store(true, Ordering::Relaxed);
        bytes.store(12_000, Ordering::Relaxed);
        until("the estimate", 30, || {
            one.handle.stats().borrow().available_outgoing_bitrate != 2_500_000
        })
        .await;
        filming.abort();
        let missing = (times[times.len() - 1] - times[0] + 1) as usize - times.len();
        let seen = format!("uplink {uplink}: {lost} packets lost, {missing} frames missing");
        println!("{seen}");
        // Without repairs most frames are missing. A busy machine is late for some.
        assert!(lost >= 30 && missing * 3 <= times.len(), "{seen}");
    }
}

/// Two members are moved to channel 6. What the third party of the story, the
/// server, tells them may overtake each other, and a key may be lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_moved_member_hears_the_others_in_every_order_of_events() {
    for order in [
        "key first",
        "roster, key, move",
        "move, key, roster",
        "lost",
    ] {
        let server = Server::start();
        let two = Client::join(&server, "2", None);
        let three = Client::join(&server, "3", None);
        all_hear(&[&two, &three], 20).await;
        let before = server.roster.lock().unwrap().clone();
        let mut roster = before.clone();
        for m in &mut roster {
            m.scope = MediaScope::Channel(6);
        }
        for c in [&two, &three] {
            server.voice.leave_channel(&c.id, CHANNEL);
            server.voice.join_channel(&c.id, 6);
        }
        let key = ["2", "3", "6"].map(str::to_owned);
        if order == "lost" {
            *server.lose.lock().unwrap() = Some(key.clone());
        }
        if order.starts_with("roster") {
            three.handle.set_roster(roster.clone());
        }
        if order.starts_with("move") {
            let mut old = before;
            old[1].scope = MediaScope::Channel(6);
            three.handle.move_channel(6, old);
        }
        two.handle.move_channel(6, roster.clone());
        until(order, 10, || server.keys.lock().unwrap().contains(&key)).await;
        if order.starts_with("move") {
            three.handle.set_roster(roster);
        } else {
            three.handle.move_channel(6, roster);
        }
        println!("{order}");
        all_hear(&[&two, &three], 20).await;
    }
}
