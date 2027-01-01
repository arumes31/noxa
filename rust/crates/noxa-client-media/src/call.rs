//! The media of one private call: a connection to every other participant.
//!
//! Call partners never learn each other's address, so every path runs over
//! TURN relays; without one there is no call. Descriptions and candidates
//! travel sealed for the partner's device, and the frames are encrypted under
//! keys of the call. That proves which device speaks, not which person: the
//! contact counts as verified only when both people compared the safety
//! number, and nothing here claims that.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use noxa_client::e2ee::MediaKeyEvent;
use noxa_client::runtime::private_calls::{
    CALL_SUB_SCREEN, MAX_CALL_SIGNAL_BODY, PrivateCallDescription,
};
use noxa_netproto::{
    CallSession, CallSignal, IceServer, MAX_CONVERSATION_MEMBERS, MEDIA_E2EE_VERSION,
};
use rtc::peer_connection::transport::RTCIceCandidateInit;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::crypto::Slot;
use crate::keys::{
    Clock, Identity, KeyEngine, KeyInbox, KeyStatus, MediaScope, RosterMember, someone_joined,
};
use crate::peer::{ConnectionState, NetMsg, Peer, PeerConfig, PeerEvent, ice_identity, sections};
use crate::recovery::{Care, RelayCare};
use crate::session::{
    Admission, Commands, FRAME_QUEUE, Inlet, KeyResult, LinkState, MediaLink, MediaReason,
    OrderedFrame, deliver_keys, fetch_lease, video_targets,
};
use crate::{Codec, EncodedFrame, ReceivedFrame, TransportStats};

const TICK: Duration = Duration::from_secs(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Both offered at once: after how long without an answer the offer that stands
/// goes out again, and then after twice that time.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(3);
const CANDIDATE_DELAY: Duration = Duration::from_millis(150);
const CANDIDATE_BATCH: usize = 16;
const MAX_CANDIDATES: usize = 64;
const MAX_SIGNALS: usize = 256;
/// One participant may send this many signals at once and then one per
/// interval. An offer costs us an answer, and we may send about 18 a second.
const SIGNAL_BURST: u32 = 32;
const SIGNAL_INTERVAL: Duration = Duration::from_millis(250);
/// How long a signal may wait for the acceptance of its sender.
const HOLD: Duration = Duration::from_secs(30);
const NET_QUEUE: usize = 1024;
const CHANNEL_LABEL: &str = "call-media";
const AUDIO_SLOTS: [Slot; 2] = [Slot::Mic, Slot::ScreenAudio];
const VIDEO_SLOTS: [Slot; 2] = [Slot::Cam, Slot::Screen];

/// The sealed call signalling of a server connection.
pub trait CallLink: MediaLink {
    /// Seals and sends one description or candidate batch to `target`'s
    /// answering device. `reply` marks our side of its screen connection.
    /// Once `peer` has ended, nothing may be sent any more: the account may
    /// be back with a new connection.
    fn describe(
        &self,
        target: String,
        reply: bool,
        kind: &'static str,
        payload: String,
        peer: Weak<()>,
    ) -> impl Future<Output = Result<(), String>> + Send;
    /// Opens a received signal; fails unless its sender sealed it for us.
    fn open(
        &self,
        signal: CallSignal,
    ) -> impl Future<Output = Result<PrivateCallDescription, String>> + Send;
}

pub struct CallConfig {
    /// The call as the server reported it, with us accepted. Starting this
    /// session is the user's consent to send: start or accept was pressed.
    pub call: CallSession,
    /// Our account.
    pub uid: String,
    /// Names the server connection (the tab ID); key epochs count per name.
    pub connection: String,
    pub blocked: HashSet<String>,
    pub publish: Vec<(Slot, Codec)>,
}

/// Why a call's media ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallEnd {
    /// Closed here, or we are no longer part of the call.
    Left,
    /// The server offers no TURN relay.
    NoRelay,
    /// That participant's app cannot encrypt calls.
    PeerOutdated(String),
    ConnectFailed(String),
    Signaling(String),
    Media(MediaReason),
}

#[derive(Debug, Clone)]
pub enum CallEvent {
    State {
        uid: String,
        state: LinkState,
    },
    Keys(KeyStatus),
    /// What a participant shares right now.
    PeerMedia {
        uid: String,
        camera: bool,
        screen: bool,
    },
    KeyframeNeeded(Slot),
    TargetBitrate {
        slot: Slot,
        bits_per_second: i64,
    },
    /// The media is over. The call itself is not: unless the server ended it,
    /// leave it there too. Nothing follows.
    Closed(CallEnd),
}

enum Command {
    Call(CallSession, HashSet<String>),
    Signal(CallSignal),
    MediaKey(MediaKeyEvent),
    Publish(Slot, Codec),
    Unpublish(Slot),
    RequestKeyframe(String, Slot),
    RelayChanged,
    Close,
}

/// Controls a running call. Dropping every clone ends its media.
#[derive(Clone)]
pub struct CallHandle {
    inlet: Inlet<Command>,
    stats: watch::Receiver<BTreeMap<String, TransportStats>>,
}

pub struct CallOutputs {
    pub events: mpsc::UnboundedReceiver<CallEvent>,
    /// Frames name the participant's client ID. They are dropped while this
    /// is full.
    pub frames: mpsc::Receiver<ReceivedFrame>,
}

impl CallHandle {
    fn send(&self, command: Command) {
        self.inlet.send(command);
    }

    /// The call changed on the server, or the block list here.
    pub fn set_call(&self, call: CallSession, blocked: HashSet<String>) {
        self.send(Command::Call(call, blocked));
    }

    /// A sealed signal. One of a participant the call does not show as
    /// accepted yet waits for the next [`Self::set_call`].
    pub fn signal(&self, signal: CallSignal) {
        self.send(Command::Signal(signal));
    }

    pub fn media_key(&self, event: MediaKeyEvent) {
        self.send(Command::MediaKey(event));
    }

    pub fn publish(&self, slot: Slot, codec: Codec) {
        self.send(Command::Publish(slot, codec));
    }

    pub fn unpublish(&self, slot: Slot) {
        self.send(Command::Unpublish(slot));
    }

    /// Queues one encoded frame for everybody who is in the call now, see
    /// [`crate::voice::VoiceHandle::send_frame`]. `false`: dropped.
    pub fn send_frame(&self, slot: Slot, frame: EncodedFrame) -> bool {
        self.inlet.send_frame(slot, frame)
    }

    pub fn request_keyframe(&self, client: &str, slot: Slot) {
        self.send(Command::RequestKeyframe(client.to_owned(), slot));
    }

    pub fn relay_changed(&self) {
        self.send(Command::RelayChanged);
    }

    /// By account.
    pub fn stats(&self) -> watch::Receiver<BTreeMap<String, TransportStats>> {
        self.stats.clone()
    }

    pub fn close(&self) {
        self.send(Command::Close);
    }
}

/// Starts the media of a call this user started or accepted. Must run in a
/// tokio runtime.
pub fn start<L: CallLink>(link: Arc<L>, config: CallConfig) -> (CallHandle, CallOutputs) {
    let (inlet, commands, frames) = Inlet::new();
    let (event_tx, events) = mpsc::unbounded_channel();
    let (played, frames_out) = mpsc::channel(FRAME_QUEUE);
    let (stats_tx, stats) = watch::channel(BTreeMap::new());
    let call = Call::new(link, config, event_tx, played, stats_tx);
    tokio::spawn(call.run(commands, frames));
    let handle = CallHandle { inlet, stats };
    let outputs = CallOutputs {
        events,
        frames: frames_out,
    };
    (handle, outputs)
}

/// The accepted participants, as members of the call's key scope.
pub fn call_roster(call: &CallSession) -> Vec<RosterMember> {
    if call.ended_at != 0 {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    call.participants
        .iter()
        .filter(|p| p.state == "accepted" && !p.unique_id.is_empty())
        .filter(|p| !p.client_id.is_empty() && !p.device_id.is_empty())
        .filter(|p| seen.insert(p.unique_id.clone()))
        .map(|p| RosterMember {
            client_id: p.client_id.clone(),
            unique_id: p.unique_id.clone(),
            media_device: p.device_id.clone(),
            scope: MediaScope::Call(call.id.clone()),
            invisible: false,
            nickname: String::new(),
        })
        .collect()
}

/// What each side says about itself on the data channel. Apps that cannot
/// encrypt calls omit `e2ee`.
#[derive(Serialize, Deserialize)]
struct MediaState {
    #[serde(default)]
    camera: bool,
    #[serde(default)]
    screen: bool,
    #[serde(default)]
    e2ee: String,
}

struct Boot {
    identity: Identity,
    generation: u64,
    servers: Vec<IceServer>,
}

enum Note {
    Boot(Result<Boot, MediaReason>),
    /// With [`Call::visit`] of the sender when the signal arrived.
    Opened(String, u64, Result<PrivateCallDescription, String>),
    /// A description (`true`) or a candidate batch of this peer was sent.
    Sent(u64, bool, Result<(), String>),
    Lease(u64, Result<(u64, Vec<IceServer>), String>),
}

struct Outgoing {
    peer: u64,
    /// Gone with the connection: its signals are not for the next one.
    alive: Weak<()>,
    target: String,
    reply: bool,
    kind: &'static str,
    payload: String,
}

/// The candidates of one connection, in both directions.
#[derive(Default)]
struct Trickle {
    /// The description they belong to is on its way.
    described: bool,
    local: VecDeque<RTCIceCandidateInit>,
    local_count: usize,
    send_at: Option<Instant>,
    sending: bool,
    remote: VecDeque<RTCIceCandidateInit>,
    remote_count: usize,
}

struct Connection {
    uid: String,
    client: String,
    alive: Arc<()>,
    /// The participant's separate connection for a native screen share.
    screen: bool,
    peer: Peer,
    offering: bool,
    /// Our first offer stands against theirs, but may never have arrived: they
    /// had blocked us. When it is sent again, and how long that waited.
    answer_by: Option<(Instant, Duration)>,
    sends_added: bool,
    trickle: Trickle,
    care: RelayCare,
    connect_by: Option<Instant>,
    state: LinkState,
    was_connected: bool,
    /// The participant's camera and screen, as last reported.
    shares: Option<(bool, bool)>,
}

struct Held {
    from: String,
    visit: u64,
    description: PrivateCallDescription,
    until: Instant,
}

struct Call<L> {
    link: Arc<L>,
    call: CallSession,
    uid: String,
    connection: String,
    blocked: HashSet<String>,
    published: [Option<Codec>; 4],
    admission: Admission,

    keys: Option<KeyEngine>,
    early_keys: KeyInbox,
    generation: u64,
    servers: Vec<IceServer>,
    connections: BTreeMap<u64, Connection>,
    next_id: u64,
    /// Signals that wait for keys or for the sender's acceptance.
    held: VecDeque<Held>,
    /// When each participant's signal allowance is full again.
    allowance: HashMap<String, Instant>,
    /// How often each account's session in this call has ended. What was sent
    /// before that is not for the account's next connection.
    visits: HashMap<String, u64>,
    /// Unblocked here: they do not know that their connection is gone, so the
    /// new offer comes from us.
    unblocked: HashSet<String>,

    tick_at: Instant,
    net_tx: mpsc::Sender<NetMsg>,
    net: mpsc::Receiver<NetMsg>,
    note_tx: mpsc::UnboundedSender<Note>,
    notes: mpsc::UnboundedReceiver<Note>,
    key_tx: mpsc::UnboundedSender<KeyResult>,
    key_results: mpsc::UnboundedReceiver<KeyResult>,
    incoming: mpsc::Sender<(u64, CallSignal)>,
    outgoing: mpsc::Sender<Outgoing>,
    tasks: JoinSet<()>,

    events: mpsc::UnboundedSender<CallEvent>,
    played: mpsc::Sender<ReceivedFrame>,
    stats: watch::Sender<BTreeMap<String, TransportStats>>,
    closed: Option<CallEnd>,
}

impl<L: CallLink> Call<L> {
    fn new(
        link: Arc<L>,
        config: CallConfig,
        events: mpsc::UnboundedSender<CallEvent>,
        played: mpsc::Sender<ReceivedFrame>,
        stats: watch::Sender<BTreeMap<String, TransportStats>>,
    ) -> Self {
        let (net_tx, net) = mpsc::channel(NET_QUEUE);
        let (note_tx, notes) = mpsc::unbounded_channel();
        let (key_tx, key_results) = mpsc::unbounded_channel();
        let (incoming, mut signals) =
            mpsc::channel::<(u64, CallSignal)>(MAX_CONVERSATION_MEMBERS * SIGNAL_BURST as usize);
        let (outgoing, mut sends) = mpsc::channel::<Outgoing>(MAX_SIGNALS);
        let mut tasks = JoinSet::new();
        // One worker each way: an offer never overtakes its candidates, and
        // the account's signal allowance is used one at a time.
        let (opening, opened) = (Arc::clone(&link), note_tx.clone());
        tasks.spawn(async move {
            while let Some((visit, signal)) = signals.recv().await {
                let from = signal.from.clone();
                let _ = opened.send(Note::Opened(from, visit, opening.open(signal).await));
            }
        });
        let (sending, sent) = (Arc::clone(&link), note_tx.clone());
        tasks.spawn(async move {
            while let Some(m) = sends.recv().await {
                if m.alive.strong_count() == 0 {
                    continue;
                }
                let description = m.kind != "candidates";
                let result = sending.describe(m.target, m.reply, m.kind, m.payload, m.alive);
                let _ = sent.send(Note::Sent(m.peer, description, result.await));
            }
        });
        let mut published = [None; 4];
        for (slot, codec) in config.publish {
            published[slot as usize] = Some(codec);
        }
        Self {
            link,
            call: config.call,
            uid: config.uid,
            connection: config.connection,
            blocked: config.blocked,
            published,
            admission: Admission::default(),
            keys: None,
            early_keys: KeyInbox::default(),
            generation: 0,
            servers: Vec::new(),
            connections: BTreeMap::new(),
            next_id: 0,
            held: VecDeque::new(),
            allowance: HashMap::new(),
            visits: HashMap::new(),
            unblocked: HashSet::new(),
            tick_at: Instant::now() + TICK,
            net_tx,
            net,
            note_tx,
            notes,
            key_tx,
            key_results,
            incoming,
            outgoing,
            tasks,
            events,
            played,
            stats,
            closed: None,
        }
    }

    async fn run(
        mut self,
        mut commands: Commands<Command>,
        mut frames: mpsc::Receiver<OrderedFrame>,
    ) {
        let (link, notes) = (Arc::clone(&self.link), self.note_tx.clone());
        self.tasks.spawn(async move {
            let boot = async {
                let identity = link.identity().await?;
                let generation = link.relay_generation().await.unwrap_or(0);
                Ok(Boot {
                    identity,
                    generation,
                    servers: link.ice_servers().await,
                })
            };
            let _ = notes.send(Note::Boot(boot.await));
        });
        loop {
            self.step(Clock::now()).await;
            if let Some(end) = self.closed.take() {
                self.connections.clear();
                self.emit(CallEvent::Closed(end));
                return;
            }
            let wake = tokio::time::Instant::from_std(self.wake_at(Instant::now()));
            tokio::select! {
                // Commands first: they decide about the frames.
                biased;
                command = commands.recv() => {
                    let (order, command) = command.unwrap_or((u64::MAX, Command::Close));
                    self.admission.command(order);
                    self.command(command, Clock::now());
                }
                Some(note) = self.notes.recv() => self.note(note, Clock::now()).await,
                Some((id, result)) = self.key_results.recv() => {
                    if let Some(keys) = &mut self.keys {
                        keys.sent(id, result, Clock::now());
                    }
                }
                Some((order, slot, frame)) = frames.recv() => {
                    if self.admission.admits(order, slot) {
                        self.send_frame(slot, &frame);
                    }
                }
                Some(message) = self.net.recv() => self.network(message, Instant::now()),
                () = tokio::time::sleep_until(wake) => {}
            }
        }
    }

    fn emit(&self, event: CallEvent) {
        let _ = self.events.send(event);
    }

    fn close(&mut self, end: CallEnd) {
        self.closed.get_or_insert(end);
    }

    /// An error on one connection: a lost screen share is only that, and a
    /// blocked participant is not missed. Anything else ends the call.
    fn fail(&mut self, id: u64, end: CallEnd) {
        let c = self.connections.get(&id);
        if c.is_some_and(|c| c.screen || self.blocked.contains(&c.uid)) {
            tracing::warn!("a participant's connection ended: {end:?}");
            if let Some(c) = self.connections.remove(&id).filter(|c| !c.screen) {
                *self.visits.entry(c.uid).or_default() += 1;
            }
        } else {
            self.close(end);
        }
    }

    // --- participants -------------------------------------------------------

    fn in_call(&self, uid: &str) -> bool {
        let accepted = |uid: &str| {
            let p = self.call.participant(uid);
            p.is_some_and(|p| p.state == "accepted")
        };
        self.call.ended_at == 0 && accepted(&self.uid) && accepted(uid)
    }

    fn accepted(&self, uid: &str) -> bool {
        !self.blocked.contains(uid) && self.in_call(uid)
    }

    /// The connection to somebody blocked stays, without sound, pictures or
    /// keys: without it the call would end for the other side after a while.
    fn keeps(&self, c: &Connection) -> bool {
        let silent = self.blocked.contains(&c.uid);
        self.in_call(&c.uid)
            && self.client_of(&c.uid) == c.client
            && (!silent || c.was_connected && !c.screen)
    }

    fn client_of(&self, uid: &str) -> String {
        let p = self.call.participant(uid);
        p.map(|p| p.client_id.clone()).unwrap_or_default()
    }

    fn roster(&self) -> Vec<RosterMember> {
        let mut roster = call_roster(&self.call);
        roster.retain(|m| !self.blocked.contains(&m.unique_id));
        roster
    }

    fn call_changed(&mut self, call: CallSession, blocked: HashSet<String>, clock: Clock) {
        if call.id != self.call.id || call.revision < self.call.revision {
            return;
        }
        let before = self.roster();
        let people = call_roster(&self.call);
        self.call = call;
        let unblocked: Vec<String> = self.blocked.difference(&blocked).cloned().collect();
        let readmitted = !unblocked.is_empty();
        self.unblocked.extend(unblocked);
        self.unblocked.retain(|uid| !blocked.contains(uid));
        let was_blocked = std::mem::replace(&mut self.blocked, blocked);
        let me = self.call.participant(&self.uid);
        if self.call.ended_at != 0 || me.is_none_or(|p| p.state != "accepted") {
            return self.close(CallEnd::Left);
        }
        let roster = self.roster();
        if someone_joined(&before, &roster, &MediaScope::Call(self.call.id.clone())) {
            self.admission.new_audience();
        }
        if let Some(keys) = &mut self.keys {
            if readmitted {
                keys.readmit();
            }
            keys.set_roster(roster, clock);
        }
        let gone: Vec<u64> = self
            .connections
            .iter()
            .filter(|(_, c)| !self.keeps(c))
            .map(|(id, _)| *id)
            .collect();
        for id in gone {
            self.connections.remove(&id);
        }
        let connections = &self.connections;
        self.unblocked
            .retain(|uid| !connections.values().any(|c| !c.screen && c.uid == *uid));
        let changed = self
            .connections
            .iter()
            .filter(|(_, c)| was_blocked.contains(&c.uid) != self.blocked.contains(&c.uid));
        for id in changed.map(|(id, _)| *id).collect::<Vec<_>>() {
            self.send_state(id);
        }
        for was in people {
            let uid = was.unique_id;
            let over = !self.accepted(&uid) || self.client_of(&uid) != was.client_id;
            if over && self.main(&uid).is_none() {
                *self.visits.entry(uid).or_default() += 1;
            }
        }
        let mut held = std::mem::take(&mut self.held);
        held.retain(|h| self.may_signal(&h.from) && self.visit(&h.from) == h.visit);
        self.held = held;
        let call = &self.call;
        self.allowance
            .retain(|uid, _| call.participant(uid).is_some());
        // The slowest path may be gone.
        self.report_bitrate();
    }

    /// Connects to everybody who accepted. Of two accounts the lower one
    /// offers; the other waits for that offer.
    async fn connect(&mut self, now: Instant) -> Result<(), CallEnd> {
        if self.keys.is_none() {
            return Ok(());
        }
        let others: Vec<String> = self
            .call
            .participants
            .iter()
            .map(|p| p.unique_id.clone())
            .filter(|uid| *uid != self.uid && self.accepted(uid))
            .filter(|uid| self.main(uid).is_none())
            .collect();
        for uid in others {
            let failed = |e: String| CallEnd::Signaling(e);
            let id = self
                .add_connection(&uid, false, now)
                .await
                .map_err(failed)?;
            if self.unblocked.remove(&uid) || self.uid < uid {
                let c = self.connections.get_mut(&id).expect("just added");
                add_sends(&mut c.peer, &self.published).map_err(failed)?;
                c.sends_added = true;
                c.peer.create_channel(CHANNEL_LABEL).map_err(failed)?;
                self.offer(id, false).map_err(failed)?;
            }
        }
        self.held.retain(|h| h.until > now);
        let (ready, waiting) = std::mem::take(&mut self.held)
            .into_iter()
            .partition::<VecDeque<Held>, _>(|h| self.accepted(&h.from));
        self.held = waiting;
        for h in ready {
            self.description(h.from, h.visit, h.description, now).await;
        }
        Ok(())
    }

    fn main(&self, uid: &str) -> Option<u64> {
        self.connection_of(uid, false)
    }

    fn connection_of(&self, uid: &str, screen: bool) -> Option<u64> {
        let mut all = self.connections.iter();
        all.find(|(_, c)| c.uid == uid && c.screen == screen)
            .map(|(id, _)| *id)
    }

    async fn add_connection(
        &mut self,
        uid: &str,
        screen: bool,
        now: Instant,
    ) -> Result<u64, String> {
        self.next_id += 1;
        let id = self.next_id;
        let config = PeerConfig {
            id,
            ice_servers: self.servers.clone(),
            relay_only: true,
        };
        let peer = Peer::new(config, self.net_tx.clone()).await?;
        self.connections.insert(
            id,
            Connection {
                uid: uid.to_owned(),
                client: self.client_of(uid),
                alive: Arc::new(()),
                screen,
                peer,
                offering: false,
                answer_by: None,
                sends_added: false,
                trickle: Trickle::default(),
                care: RelayCare::new(self.generation, now),
                connect_by: (!screen).then_some(now + CONNECT_TIMEOUT),
                state: LinkState::Connecting,
                was_connected: false,
                shares: None,
            },
        );
        if !screen {
            self.emit(CallEvent::State {
                uid: uid.to_owned(),
                state: LinkState::Connecting,
            });
        }
        Ok(id)
    }

    // --- signalling ---------------------------------------------------------

    fn send(&mut self, id: u64, kind: &'static str, payload: String) {
        let Some(c) = self.connections.get(&id) else {
            return;
        };
        let message = Outgoing {
            peer: id,
            alive: Arc::downgrade(&c.alive),
            target: c.uid.clone(),
            reply: c.screen,
            kind,
            payload,
        };
        if self.outgoing.try_send(message).is_err() {
            self.close(CallEnd::Signaling("too many call signals".to_owned()));
        }
    }

    fn offer(&mut self, id: u64, restart: bool) -> Result<(), String> {
        let Some(c) = self.connections.get_mut(&id) else {
            return Ok(());
        };
        c.trickle = Trickle::default();
        match c.peer.offer(restart) {
            Ok(sdp) => {
                c.offering = true;
                self.send(id, "offer", sdp);
                Ok(())
            }
            Err(e) => {
                c.peer.rollback();
                Err(e)
            }
        }
    }

    /// Somebody blocked is only heard about the connection that stays: it ends
    /// if it cannot follow a new relay.
    fn may_signal(&self, uid: &str) -> bool {
        let heard = !self.blocked.contains(uid) || self.main(uid).is_some();
        heard && self.call.participant(uid).is_some()
    }

    fn visit(&self, uid: &str) -> u64 {
        self.visits.get(uid).copied().unwrap_or(0)
    }

    /// Takes a received signal. What a participant sends too much is dropped:
    /// nobody may end the call for the others or fill our queues.
    fn signal(&mut self, signal: CallSignal, now: Instant) {
        if signal.call_id != self.call.id
            || !self.may_signal(&signal.from)
            || signal.body.len() > MAX_CALL_SIGNAL_BODY
        {
            return;
        }
        let full = self.allowance.entry(signal.from.clone()).or_insert(now);
        let next = (*full).max(now) + SIGNAL_INTERVAL;
        if next > now + SIGNAL_INTERVAL * SIGNAL_BURST {
            tracing::debug!("a call participant sends too many signals");
            return;
        }
        *full = next;
        let visit = self.visit(&signal.from);
        if self.incoming.try_send((visit, signal)).is_err() {
            tracing::debug!("too many call signals wait");
        }
    }

    async fn description(
        &mut self,
        from: String,
        visit: u64,
        d: PrivateCallDescription,
        now: Instant,
    ) {
        if self.visit(&from) != visit {
            return;
        }
        let silent = self.blocked.contains(&from);
        let kept = self.main(&from).filter(|_| silent);
        if self.keys.is_none() || (!self.accepted(&from) && kept.is_none()) {
            // It can overtake the call state that accepts its sender.
            let theirs = self.held.iter().filter(|h| h.from == from).count();
            if theirs < SIGNAL_BURST as usize && self.may_signal(&from) {
                self.held.push_back(Held {
                    from,
                    visit,
                    description: d,
                    until: now + HOLD,
                });
            }
            return;
        }
        let screen = d.sub == CALL_SUB_SCREEN;
        if !screen && !d.sub.is_empty() {
            return; // an answer to a screen connection we never offer
        }
        if kept.is_some_and(|id| {
            screen || d.kind == "offer" && self.connections[&id].replaced_by(&d.sdp)
        }) {
            return; // nothing new from somebody blocked
        }
        if d.kind == "offer"
            && let Some(old) = self.connection_of(&from, screen)
            && (screen || self.connections[&old].replaced_by(&d.sdp))
        {
            // The sharer, or the participant, started over.
            self.connections.remove(&old);
        }
        let id = match self.connection_of(&from, screen) {
            Some(id) => id,
            None if d.kind == "offer" => match self.add_connection(&from, screen, now).await {
                Ok(id) => id,
                Err(e) => {
                    tracing::warn!("a call connection failed: {e}");
                    if !screen {
                        self.close(CallEnd::Signaling(e));
                    }
                    return;
                }
            },
            None => return,
        };
        if let Err(e) = self.apply(id, &from, &d, now) {
            self.fail(id, CallEnd::Signaling(e));
        }
    }

    fn apply(
        &mut self,
        id: u64,
        from: &str,
        d: &PrivateCallDescription,
        now: Instant,
    ) -> Result<(), String> {
        let Some(c) = self.connections.get_mut(&id) else {
            return Ok(());
        };
        match d.kind.as_str() {
            "candidates" => {
                let batch: Vec<RTCIceCandidateInit> =
                    serde_json::from_str(&d.sdp).map_err(|_| "invalid call candidates")?;
                c.trickle.remote_count += batch.len();
                if batch.is_empty()
                    || batch.len() > CANDIDATE_BATCH
                    || c.trickle.remote_count > MAX_CANDIDATES
                {
                    return Err("invalid call candidates".to_owned());
                }
                c.trickle.remote.extend(batch);
            }
            "offer" => {
                if c.offering {
                    // Both offered: the lower account's offer stands.
                    if self.uid.as_str() < from {
                        if c.peer.remote_sdp().is_none() && c.answer_by.is_none() {
                            c.answer_by = Some((now + ANSWER_TIMEOUT, ANSWER_TIMEOUT));
                        }
                        return Ok(());
                    }
                    c.peer.rollback();
                    c.offering = false;
                }
                let known = c.peer.remote_sdp().map(ice_identity);
                let restarted = known.is_some_and(|known| known != ice_identity(&d.sdp));
                c.trickle = Trickle::default();
                c.peer.accept_offer(&d.sdp)?;
                if !c.screen && !c.sends_added {
                    add_sends(&mut c.peer, &self.published)?;
                    c.sends_added = true;
                }
                c.bind(&d.sdp);
                let answer = c.peer.answer(restarted)?;
                self.send(id, "answer", answer);
            }
            "answer" if c.offering => {
                // Every later offer restarts ICE and is answered with new
                // credentials: this is one more answer to a repeated offer.
                if c.peer.remote_sdp().map(ice_identity) == Some(ice_identity(&d.sdp)) {
                    return Ok(());
                }
                c.offering = false;
                c.answer_by = None;
                c.peer.accept_answer(&d.sdp)?;
                c.bind(&d.sdp);
            }
            _ => {}
        }
        if let Some(c) = self.connections.get_mut(&id)
            && c.peer.remote_sdp().is_some()
            && !c.offering
        {
            for candidate in c.trickle.remote.drain(..) {
                if let Err(e) = c.peer.add_remote_candidate(candidate) {
                    tracing::debug!("a call candidate was not used: {e}");
                }
            }
        }
        Ok(())
    }

    fn send_candidates(&mut self, now: Instant) {
        let mut batches = Vec::new();
        for (id, c) in &mut self.connections {
            let t = &mut c.trickle;
            if !t.described || t.sending || t.local.is_empty() {
                continue;
            }
            // Collect the ones that come close together.
            if *t.send_at.get_or_insert(now + CANDIDATE_DELAY) > now {
                continue;
            }
            t.send_at = None;
            t.sending = true;
            let n = t.local.len().min(CANDIDATE_BATCH);
            let batch: Vec<RTCIceCandidateInit> = t.local.drain(..n).collect();
            batches.push((*id, serde_json::to_string(&batch).unwrap_or_default()));
        }
        for (id, batch) in batches {
            self.send(id, "candidates", batch);
        }
    }

    // --- events -------------------------------------------------------------

    fn command(&mut self, command: Command, clock: Clock) {
        match command {
            Command::Close => self.close(CallEnd::Left),
            Command::Call(call, blocked) => self.call_changed(call, blocked, clock),
            Command::Signal(signal) => self.signal(signal, clock.mono),
            Command::MediaKey(event) => {
                let result = match &mut self.keys {
                    Some(keys) => keys.receive(event, clock).map(|_| ()),
                    None => {
                        let scope = MediaScope::Call(self.call.id.clone());
                        self.early_keys.receive(event, &scope, clock)
                    }
                };
                if let Err(reason) = result {
                    tracing::debug!("call key not used: {reason}");
                }
            }
            Command::Publish(slot, codec) => {
                // Frames in the old codec are of no use with the new one.
                if self.published[slot as usize].replace(codec) != Some(codec) {
                    self.admission.restart(slot);
                }
                self.published_changed(clock);
            }
            Command::Unpublish(slot) => {
                if self.published[slot as usize].take().is_some() {
                    self.published_changed(clock);
                }
            }
            Command::RequestKeyframe(client, slot) => {
                let of = self.connections.values_mut();
                for c in of.filter(|c| c.client == client) {
                    c.peer.request_keyframe(&client, slot, clock.mono);
                }
            }
            Command::RelayChanged => {
                for c in self.connections.values_mut() {
                    c.care.wake(clock.mono);
                }
            }
        }
    }

    /// Every section exists since the first offer, so a share starts and
    /// stops without negotiating across the whole call.
    fn published_changed(&mut self, clock: Clock) {
        let published = self.published;
        for c in self.connections.values_mut().filter(|c| c.sends_added) {
            if let Err(e) = add_sends(&mut c.peer, &published) {
                tracing::warn!("a call track did not start: {e}");
            }
        }
        if let Some(keys) = &mut self.keys {
            keys.publications_changed(clock);
        }
        let ids: Vec<u64> = self.connections.keys().copied().collect();
        for id in ids {
            self.send_state(id);
        }
        self.report_bitrate();
    }

    fn send_state(&mut self, id: u64) {
        let c = self.connections.get(&id);
        let shown = c.is_some_and(|c| !self.blocked.contains(&c.uid));
        let state = MediaState {
            camera: shown && self.published[Slot::Cam as usize].is_some(),
            screen: shown && self.published[Slot::Screen as usize].is_some(),
            e2ee: MEDIA_E2EE_VERSION.to_owned(),
        };
        if let Some(c) = self.connections.get_mut(&id)
            && let Ok(text) = serde_json::to_string(&state)
        {
            c.peer.send_text(text);
        }
    }

    async fn note(&mut self, note: Note, clock: Clock) {
        let now = clock.mono;
        match note {
            Note::Boot(Err(reason)) => self.close(CallEnd::Media(reason)),
            Note::Boot(Ok(boot)) => {
                if !Peer::has_relay_server(&boot.servers) {
                    return self.close(CallEnd::NoRelay);
                }
                self.generation = boot.generation;
                self.servers = boot.servers;
                let scope = MediaScope::Call(self.call.id.clone());
                let keys = KeyEngine::start(
                    boot.identity,
                    scope.clone(),
                    &self.connection,
                    self.roster(),
                    clock,
                );
                match keys {
                    Ok(mut keys) => {
                        for event in self.early_keys.drain(&scope, clock) {
                            let _ = keys.receive(event, clock);
                        }
                        self.keys = Some(keys);
                    }
                    Err(e) => {
                        tracing::warn!("call keys: {e}");
                        self.close(CallEnd::Media(MediaReason::Unavailable));
                    }
                }
            }
            Note::Opened(from, visit, Ok(description)) => {
                self.description(from, visit, description, now).await;
            }
            // Someone's forgery or a key change must not end the call.
            Note::Opened(_, _, Err(e)) => tracing::warn!("a call signal was refused: {e}"),
            Note::Sent(id, _, Err(e)) => {
                if self.connections.contains_key(&id) {
                    self.fail(id, CallEnd::Signaling(e));
                }
            }
            Note::Sent(id, description, Ok(())) => {
                if let Some(c) = self.connections.get_mut(&id) {
                    if description {
                        c.trickle.described = true;
                    } else {
                        c.trickle.sending = false;
                    }
                }
            }
            Note::Lease(id, lease) => self.lease(id, lease, now),
        }
    }

    fn lease(&mut self, id: u64, lease: Result<(u64, Vec<IceServer>), String>, now: Instant) {
        let Some(c) = self.connections.get_mut(&id) else {
            return;
        };
        let (generation, servers) = match lease {
            Ok(lease) => lease,
            Err(e) => {
                tracing::debug!("relay lease check failed: {e}");
                c.care.fetch_failed(now);
                return;
            }
        };
        let connected = c.peer.state() == ConnectionState::Connected;
        let selected = c.peer.selected_relay(now);
        let (install, care) = c.care.fetched(generation, selected, connected, now);
        if install {
            c.peer.replace_relays(servers.clone());
            if generation > self.generation {
                self.generation = generation;
                self.servers = servers;
            }
        }
        self.relay_care(id, care);
    }

    fn relay_care(&mut self, id: u64, care: Care) {
        let Some(c) = self.connections.get(&id) else {
            return;
        };
        match care {
            Care::Fetch => {
                let (link, notes) = (Arc::clone(&self.link), self.note_tx.clone());
                let known = c.care.generation();
                self.tasks.spawn(async move {
                    let lease = fetch_lease(&*link, known).await;
                    let _ = notes.send(Note::Lease(id, lease));
                });
            }
            // Only the sharer restarts a screen connection.
            Care::Restart if !c.offering && !c.screen && c.peer.remote_sdp().is_some() => {
                if let Err(e) = self.offer(id, true) {
                    tracing::warn!("moving a call to the new relay failed: {e}");
                }
            }
            Care::Restart | Care::Nothing | Care::Failed => {}
        }
    }

    fn send_frame(&mut self, slot: Slot, frame: &EncodedFrame) {
        if self.published[slot as usize].is_none() {
            return;
        }
        let Some(keys) = &mut self.keys else { return };
        let now = Instant::now();
        let blocked = &self.blocked;
        let hears = |c: &&mut Connection| !c.screen && !blocked.contains(&c.uid);
        for c in self.connections.values_mut().filter(hears) {
            if let Err(reason) = c.peer.send_frame(slot, frame, keys.crypto(), now) {
                c.peer.count_unsent(reason);
            }
        }
    }

    fn network(&mut self, first: NetMsg, now: Instant) {
        let mut next = Some(first);
        for _ in 0..64 {
            let Some(message) = next.take() else { return };
            let id = message.peer;
            let mut out = Vec::new();
            if let Some(c) = self.connections.get_mut(&id) {
                c.peer.receive(message, now, &mut out);
            }
            self.peer_events(id, out);
            next = self.net.try_recv().ok();
        }
        if let Some(message) = next
            && let Some(c) = self.connections.get_mut(&message.peer)
        {
            let (id, mut out) = (message.peer, Vec::new());
            c.peer.receive(message, now, &mut out);
            self.peer_events(id, out);
        }
    }

    fn peer_events(&mut self, id: u64, events: Vec<PeerEvent>) {
        for event in events {
            let Some(c) = self.connections.get_mut(&id) else {
                return;
            };
            let silent = self.blocked.contains(&c.uid);
            match event {
                PeerEvent::Frame(_) | PeerEvent::KeyframeNeeded(_) if silent => {}
                PeerEvent::State(state) => self.transport_changed(id, state),
                PeerEvent::Candidate(candidate) => {
                    c.trickle.local_count += 1;
                    if c.trickle.local_count <= MAX_CANDIDATES {
                        c.trickle.local.push_back(candidate);
                    }
                }
                PeerEvent::Frame(frame) => {
                    if let Err(full) = self.played.try_send(frame)
                        && let Some(c) = self.connections.get_mut(&id)
                    {
                        c.peer.frame_dropped(&full.into_inner());
                    }
                }
                PeerEvent::KeyframeNeeded(slot) => self.emit(CallEvent::KeyframeNeeded(slot)),
                PeerEvent::TargetBitrate => self.report_bitrate(),
                PeerEvent::ChannelOpen => self.send_state(id),
                PeerEvent::ChannelText(text) => {
                    // A malformed message says nothing about encryption.
                    let Ok(state) = serde_json::from_str::<MediaState>(&text) else {
                        continue;
                    };
                    let uid = c.uid.clone();
                    if state.e2ee != MEDIA_E2EE_VERSION {
                        let end = CallEnd::PeerOutdated(uid);
                        // Somebody blocked must not end the call.
                        return if silent {
                            self.fail(id, end);
                        } else {
                            self.close(end);
                        };
                    }
                    let shares = Some((state.camera, state.screen));
                    if std::mem::replace(&mut c.shares, shares) == shares {
                        continue;
                    }
                    self.emit(CallEvent::PeerMedia {
                        uid,
                        camera: state.camera,
                        screen: state.screen,
                    });
                }
            }
        }
    }

    fn transport_changed(&mut self, id: u64, state: ConnectionState) {
        let Some(c) = self.connections.get_mut(&id) else {
            return;
        };
        let link = match state {
            ConnectionState::Connected => {
                c.connect_by = None;
                c.was_connected = true;
                LinkState::Connected
            }
            ConnectionState::Failed => {
                let uid = c.uid.clone();
                return self.fail(id, CallEnd::ConnectFailed(uid));
            }
            _ if c.was_connected => LinkState::Reconnecting,
            _ => LinkState::Connecting,
        };
        let changed = std::mem::replace(&mut c.state, link) != link;
        if changed && !c.screen {
            let uid = c.uid.clone();
            self.emit(CallEvent::State { uid, state: link });
            self.report_bitrate();
        }
    }

    /// One encoder serves everybody, so the slowest path decides.
    fn report_bitrate(&self) {
        let connected = |c: &&Connection| {
            !c.screen && c.state == LinkState::Connected && !self.blocked.contains(&c.uid)
        };
        let all = self.connections.values().filter(connected);
        let Some(total) = all.map(|c| c.peer.target_bitrate()).min() else {
            return;
        };
        let published = |slot| self.published[slot as usize].is_some();
        for (slot, bits_per_second) in video_targets(total, 0, published) {
            self.emit(CallEvent::TargetBitrate {
                slot,
                bits_per_second,
            });
        }
    }

    // --- time ---------------------------------------------------------------

    async fn step(&mut self, clock: Clock) {
        let now = clock.mono;
        if let Some(keys) = &mut self.keys {
            if keys.poll_timeout() <= now {
                keys.handle_timeout(clock);
            }
            deliver_keys(keys, &self.link, &mut self.tasks, &self.key_tx);
            if let Some(status) = keys.poll_status(now) {
                let _ = self.events.send(CallEvent::Keys(status));
            }
        }
        if let Err(end) = self.connect(now).await {
            return self.close(end);
        }
        let ids: Vec<u64> = self.connections.keys().copied().collect();
        for &id in &ids {
            let mut out = Vec::new();
            if let (Some(c), Some(keys)) = (self.connections.get_mut(&id), &mut self.keys) {
                c.peer.poll(now, keys.crypto(), &mut out);
            }
            self.peer_events(id, out);
            let Some(c) = self.connections.get_mut(&id) else {
                continue;
            };
            if c.connect_by.is_some_and(|at| at <= now) {
                let uid = c.uid.clone();
                return self.close(CallEnd::ConnectFailed(uid));
            }
            // The same offer with its candidates: a late answer fits as well.
            let again = c.answer_by.filter(|(at, _)| *at <= now).map(|(_, wait)| {
                c.answer_by = Some((now + wait * 2, wait * 2));
                c.peer.local_sdp()
            });
            let care = c.care.poll(c.peer.relay_ready(), now);
            if let Some(sdp) = again.flatten() {
                self.send(id, "offer", sdp);
            }
            self.relay_care(id, care);
        }
        self.send_candidates(now);
        for c in self.connections.values_mut() {
            c.peer.flush();
        }
        if self.tick_at <= now {
            self.tick_at = now + TICK;
            while self.tasks.try_join_next().is_some() {}
            if !self.link.current() {
                return self.close(CallEnd::Media(MediaReason::Closed));
            }
            let main = self.connections.values_mut().filter(|c| !c.screen);
            let stats = main.map(|c| (c.uid.clone(), c.peer.stats(now))).collect();
            self.stats.send_replace(stats);
        }
    }

    fn wake_at(&mut self, now: Instant) -> Instant {
        let mut at = self.tick_at;
        if let Some(keys) = &self.keys {
            at = at.min(keys.poll_timeout());
        }
        for c in self.connections.values_mut() {
            let more = [
                Some(c.peer.poll_timeout(now)),
                c.care.at(),
                c.connect_by,
                c.answer_by.map(|(at, _)| at),
                c.trickle.send_at,
            ];
            at = more.into_iter().flatten().fold(at, Instant::min);
        }
        at
    }
}

impl Connection {
    /// Whether an offer comes from a new connection of the participant: a
    /// restart of the old one keeps its certificate.
    fn replaced_by(&self, offer: &str) -> bool {
        let certificate = |sdp: &str| {
            let line = sdp.lines().find_map(|l| l.strip_prefix("a=fingerprint:"));
            line.map(|l| l.trim().to_ascii_lowercase())
        };
        let known = self.peer.remote_sdp().and_then(certificate);
        known.is_some() && certificate(offer).is_some_and(|new| Some(new) != known)
    }

    /// The sections of a call have a fixed order: microphone and screen audio,
    /// camera and screen. A screen connection has at most one of each kind.
    fn bind(&mut self, sdp: &str) {
        let (mut audio, mut video) = if self.screen {
            (AUDIO_SLOTS[1..].iter(), VIDEO_SLOTS[1..].iter())
        } else {
            (AUDIO_SLOTS.iter(), VIDEO_SLOTS.iter())
        };
        let mut bindings = HashMap::new();
        for section in sections(sdp) {
            let slot = match section.kind.as_str() {
                "audio" => audio.next(),
                "video" => video.next(),
                _ => None,
            };
            if let Some(slot) = slot {
                bindings.insert(section.mid, (self.client.clone(), *slot));
            }
        }
        self.peer.bind(bindings);
    }
}

/// Gives every slot a sending section, in the order both sides count, and
/// sends on the published ones.
fn add_sends(peer: &mut Peer, published: &[Option<Codec>; 4]) -> Result<(), String> {
    for slot in [Slot::Mic, Slot::Cam, Slot::Screen, Slot::ScreenAudio] {
        let fallback = if slot.is_video() {
            Codec::Vp8
        } else {
            Codec::Opus
        };
        peer.add_send(slot, published[slot as usize].unwrap_or(fallback))?;
        if published[slot as usize].is_none() {
            peer.stop_send(slot);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
pub(crate) mod common;

/// Partners that only other apps are: the raw transport plays them.
#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use noxa_client::e2ee::MediaKeyRequest;
    use noxa_netproto::CallParticipant;

    use super::common::{Turn, delivered, until, vp8};
    use super::*;
    use crate::keys::Clock;

    struct Link {
        servers: Vec<IceServer>,
        /// What the session under test ("b") sent.
        said: Mutex<Vec<(bool, String, String)>>,
        keys: Mutex<Vec<MediaKeyEvent>>,
    }

    fn who(name: &str) -> Identity {
        Identity {
            client_id: format!("client-{name}"),
            principal: name.to_owned(),
            device: format!("device-{name}"),
        }
    }

    impl MediaLink for Link {
        async fn identity(&self) -> Result<Identity, MediaReason> {
            Ok(who("b"))
        }
        fn current(&self) -> bool {
            true
        }
        async fn ice_servers(&self) -> Vec<IceServer> {
            self.servers.clone()
        }
        async fn relay_generation(&self) -> Result<u64, String> {
            Ok(1)
        }
        async fn send_key(&self, request: MediaKeyRequest, _: Weak<()>) -> Result<(), String> {
            let event = delivered(&request, "b", "device-b");
            self.keys.lock().unwrap().push(event);
            Ok(())
        }
    }

    impl CallLink for Link {
        async fn describe(
            &self,
            _: String,
            reply: bool,
            kind: &'static str,
            payload: String,
            _: Weak<()>,
        ) -> Result<(), String> {
            let mut said = self.said.lock().unwrap();
            said.push((reply, kind.to_owned(), payload));
            Ok(())
        }
        async fn open(&self, signal: CallSignal) -> Result<PrivateCallDescription, String> {
            serde_json::from_str(&signal.body).map_err(|e| e.to_string())
        }
    }

    fn call(id: &str) -> CallSession {
        let participant = |name: &str| CallParticipant {
            unique_id: name.to_owned(),
            client_id: who(name).client_id,
            state: "accepted".to_owned(),
            device_id: who(name).device,
            ..CallParticipant::default()
        };
        CallSession {
            id: id.to_owned(),
            revision: 1,
            participants: vec![participant("a"), participant("b")],
            ..CallSession::default()
        }
    }

    struct Partner {
        _turn: Turn,
        link: Arc<Link>,
        handle: CallHandle,
        outputs: CallOutputs,
        id: String,
        sub: &'static str,
        peer: Peer,
        net: mpsc::Receiver<NetMsg>,
        keys: KeyEngine,
        answered: usize,
        events: Vec<PeerEvent>,
    }

    impl Partner {
        /// "a", the lower account, offering to the session of "b".
        async fn new(id: &str, sub: &'static str) -> Self {
            let turn = Turn::start(Vec::new()).await;
            let link = Arc::new(Link {
                servers: turn.servers("b", false),
                said: Mutex::default(),
                keys: Mutex::default(),
            });
            let config = CallConfig {
                call: call(id),
                uid: "b".to_owned(),
                connection: format!("{id}-b"),
                blocked: HashSet::new(),
                publish: Vec::new(),
            };
            let (handle, outputs) = start(Arc::clone(&link), config);
            let (tx, net) = mpsc::channel(256);
            let config = PeerConfig {
                id: 1,
                ice_servers: turn.servers("a", false),
                relay_only: true,
            };
            let keys = KeyEngine::start(
                who("a"),
                MediaScope::Call(id.to_owned()),
                &format!("{id}-a"),
                call_roster(&call(id)),
                Clock::now(),
            );
            Self {
                _turn: turn,
                link,
                handle,
                outputs,
                id: id.to_owned(),
                sub,
                peer: Peer::new(config, tx).await.unwrap(),
                net,
                keys: keys.unwrap(),
                answered: 0,
                events: Vec::new(),
            }
        }

        fn say(&self, kind: &str, payload: String) {
            let description = PrivateCallDescription {
                call_id: self.id.clone(),
                from: "a".to_owned(),
                to: "b".to_owned(),
                kind: kind.to_owned(),
                sdp: payload,
                sub: self.sub.to_owned(),
                features: Vec::new(),
            };
            self.handle.signal(CallSignal {
                call_id: self.id.clone(),
                from: "a".to_owned(),
                to: "b".to_owned(),
                body: serde_json::to_string(&description).unwrap(),
            });
        }

        async fn turn_once(&mut self) {
            let clock = Clock::now();
            self.keys.handle_timeout(clock);
            while let Some(send) = self.keys.poll_send() {
                let event = delivered(&send.request, "a", "device-a");
                self.handle.media_key(event);
                self.keys.sent(send.id, Ok(()), clock);
            }
            for event in std::mem::take(&mut *self.link.keys.lock().unwrap()) {
                let _ = self.keys.receive(event, clock);
            }
            let said = self.link.said.lock().unwrap().clone();
            for (reply, kind, payload) in said.into_iter().skip(self.answered) {
                self.answered += 1;
                assert_eq!(reply, !self.sub.is_empty());
                if kind == "answer" {
                    self.peer.accept_answer(&payload).unwrap();
                } else {
                    let batch: Vec<RTCIceCandidateInit> = serde_json::from_str(&payload).unwrap();
                    for candidate in batch {
                        self.peer.add_remote_candidate(candidate).unwrap();
                    }
                }
            }
            let mut out = Vec::new();
            while let Ok(message) = self.net.try_recv() {
                self.peer.receive(message, clock.mono, &mut out);
            }
            self.peer.poll(clock.mono, self.keys.crypto(), &mut out);
            for event in out {
                if let PeerEvent::Candidate(candidate) = &event {
                    self.say("candidates", serde_json::to_string(&[candidate]).unwrap());
                }
                self.events.push(event);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn an_app_without_call_encryption_ends_the_call() {
        let mut a = Partner::new("outdated", "").await;
        add_sends(&mut a.peer, &[None; 4]).unwrap();
        a.peer.create_channel(CHANNEL_LABEL).unwrap();
        let offer = a.peer.offer(false).unwrap();
        a.say("offer", offer);
        let end = Instant::now() + Duration::from_secs(25);
        loop {
            assert!(Instant::now() < end, "timed out");
            a.turn_once().await;
            if a.events.iter().any(|e| matches!(e, PeerEvent::ChannelOpen)) {
                a.peer
                    .send_text(r#"{"camera":false,"screen":false}"#.to_owned());
                a.events.clear();
            }
            if let Ok(CallEvent::Closed(why)) = a.outputs.events.try_recv() {
                assert_eq!(why, CallEnd::PeerOutdated("a".to_owned()));
                return;
            }
        }
    }

    #[tokio::test]
    async fn somebody_blocked_cannot_end_the_call() {
        let id = "outdated-blocked";
        let mut a = Partner::new(id, "").await;
        add_sends(&mut a.peer, &[None; 4]).unwrap();
        a.peer.create_channel(CHANNEL_LABEL).unwrap();
        let offer = a.peer.offer(false).unwrap();
        a.say("offer", offer);
        let mut end = Instant::now() + Duration::from_secs(25);
        let mut said = false;
        while Instant::now() < end {
            a.turn_once().await;
            if !said && a.events.iter().any(|e| matches!(e, PeerEvent::ChannelOpen)) {
                a.handle.set_call(call(id), HashSet::from(["a".to_owned()]));
                a.peer
                    .send_text(r#"{"camera":false,"screen":false}"#.to_owned());
                said = true;
                end = Instant::now() + Duration::from_secs(2);
            }
            while let Ok(event) = a.outputs.events.try_recv() {
                assert!(!matches!(event, CallEvent::Closed(_)), "{event:?}");
            }
        }
        assert!(said, "timed out");
    }

    #[tokio::test]
    async fn a_native_screen_share_arrives_on_its_own_connection() {
        let mut a = Partner::new("screen", CALL_SUB_SCREEN).await;
        a.peer.add_send(Slot::Screen, Codec::Vp8).unwrap();
        a.peer.add_send(Slot::ScreenAudio, Codec::Opus).unwrap();
        let offer = a.peer.offer(false).unwrap();
        a.say("offer", offer);
        let end = Instant::now() + Duration::from_secs(25);
        let mut seen = HashSet::new();
        for n in 0..u32::MAX {
            assert!(Instant::now() < end, "timed out");
            a.turn_once().await;
            for (slot, codec, data, rate) in [
                (Slot::Screen, Codec::Vp8, vp8(true, 7, 3_000), 90),
                (Slot::ScreenAudio, Codec::Opus, vec![0xf8, 1, 2, 3], 48),
            ] {
                let frame = EncodedFrame {
                    codec,
                    rtp_timestamp: n * 10 * rate,
                    data: data.into(),
                    keyframe: true,
                    audio_level: None,
                };
                let now = Instant::now();
                let _ = a.peer.send_frame(slot, &frame, a.keys.crypto(), now);
            }
            while let Ok(frame) = a.outputs.frames.try_recv() {
                assert_eq!(frame.client, "client-a");
                let want = if frame.slot == Slot::Screen {
                    vp8(true, 7, 3_000)
                } else {
                    vec![0xf8, 1, 2, 3]
                };
                assert_eq!(frame.data, want);
                seen.insert(frame.slot as usize);
            }
            if seen.len() == 2 {
                break;
            }
        }
        assert!(seen.contains(&(Slot::Screen as usize)));
        // Its end is not the end of the call.
        let Partner {
            peer, mut outputs, ..
        } = a;
        drop(peer);
        tokio::time::sleep(Duration::from_secs(1)).await;
        while let Ok(event) = outputs.events.try_recv() {
            assert!(!matches!(event, CallEvent::Closed(_)), "{event:?}");
        }
    }

    #[tokio::test]
    async fn without_a_relay_there_is_no_call() {
        let link = Arc::new(Link {
            servers: Vec::new(),
            said: Mutex::default(),
            keys: Mutex::default(),
        });
        let config = CallConfig {
            call: call("bare"),
            uid: "b".to_owned(),
            connection: "bare".to_owned(),
            blocked: HashSet::new(),
            publish: Vec::new(),
        };
        let (_handle, mut outputs) = start(link, config);
        let mut end = None;
        until("the end", 5, || {
            if let Ok(CallEvent::Closed(why)) = outputs.events.try_recv() {
                end = Some(why);
            }
            end.is_some()
        })
        .await;
        assert_eq!(end, Some(CallEnd::NoRelay));
    }

    #[tokio::test]
    async fn the_bitrate_rises_when_the_slowest_participant_leaves() {
        let participant = |name: &str| CallParticipant {
            unique_id: name.to_owned(),
            client_id: who(name).client_id,
            state: "accepted".to_owned(),
            device_id: who(name).device,
            ..CallParticipant::default()
        };
        let mut all = call("rate");
        all.participants.push(participant("c"));
        let turn = Turn::start(Vec::new()).await;
        let link = Arc::new(Link {
            servers: Vec::new(),
            said: Mutex::default(),
            keys: Mutex::default(),
        });
        let config = CallConfig {
            call: all.clone(),
            uid: "b".to_owned(),
            connection: "rate".to_owned(),
            blocked: HashSet::new(),
            publish: vec![(Slot::Cam, Codec::Vp8)],
        };
        let (events, mut out) = mpsc::unbounded_channel();
        let (played, _frames) = mpsc::channel(1);
        let (stats, _) = watch::channel(BTreeMap::new());
        let mut session = Call::new(link, config, events, played, stats);
        session.servers = turn.servers("b", false);
        for (uid, target) in [("a", 300_000), ("c", 3_000_000)] {
            let now = Instant::now();
            let id = session.add_connection(uid, false, now).await.unwrap();
            let c = session.connections.get_mut(&id).unwrap();
            c.state = LinkState::Connected;
            c.peer.set_target_bitrate(target);
        }
        let mut reported = || {
            let events = std::iter::from_fn(|| out.try_recv().ok());
            let targets = events.filter_map(|event| match event {
                CallEvent::TargetBitrate {
                    bits_per_second, ..
                } => Some(bits_per_second),
                _ => None,
            });
            targets.last()
        };
        session.report_bitrate();
        let slow = reported().unwrap();
        all.participants[0].state = "left".to_owned();
        all.revision = 2;
        session.call_changed(all, HashSet::new(), Clock::now());
        let fast = reported().expect("a new target");
        assert!(fast > slow * 5, "{slow} {fast}");
    }

    /// The session of "b", driven by hand: nothing runs between two awaits.
    fn by_hand(call: CallSession) -> (Call<Link>, mpsc::UnboundedReceiver<CallEvent>) {
        let link = Arc::new(Link {
            servers: Vec::new(),
            said: Mutex::default(),
            keys: Mutex::default(),
        });
        let config = CallConfig {
            connection: call.id.clone(),
            call,
            uid: "b".to_owned(),
            blocked: HashSet::new(),
            publish: Vec::new(),
        };
        let (events, out) = mpsc::unbounded_channel();
        let (played, _) = mpsc::channel(1);
        let (stats, _) = watch::channel(BTreeMap::new());
        (Call::new(link, config, events, played, stats), out)
    }

    fn with_c(id: &str, state: &str) -> CallSession {
        let mut call = call(id);
        call.participants.push(CallParticipant {
            unique_id: "c".to_owned(),
            client_id: who("c").client_id,
            state: state.to_owned(),
            device_id: who("c").device,
            ..CallParticipant::default()
        });
        call
    }

    #[tokio::test]
    async fn a_flood_of_signals_neither_ends_the_call_nor_silences_the_others() {
        let (mut session, _out) = by_hand(with_c("flood", "ringing"));
        let mut clock = Clock::now();
        let say = |session: &mut Call<Link>, from: &str, size: usize, clock: Clock| {
            let before = session.incoming.capacity();
            let signal = CallSignal {
                call_id: "flood".to_owned(),
                from: from.to_owned(),
                to: "b".to_owned(),
                body: "x".repeat(size),
            };
            session.command(Command::Signal(signal), clock);
            before - session.incoming.capacity()
        };
        let taken = |session: &mut Call<Link>, from: &str, clock| -> usize {
            (0..1_000).map(|_| say(session, from, 1, clock)).sum()
        };
        assert_eq!(taken(&mut session, "stranger", clock), 0);
        assert_eq!(taken(&mut session, "a", clock), SIGNAL_BURST as usize);
        assert_eq!(taken(&mut session, "c", clock), SIGNAL_BURST as usize);
        clock.mono += SIGNAL_INTERVAL * 3;
        assert_eq!(taken(&mut session, "a", clock), 3);
        clock.mono += HOLD;
        assert_eq!(say(&mut session, "a", MAX_CALL_SIGNAL_BODY + 1, clock), 0);
        assert_eq!(say(&mut session, "a", 1, clock), 1);
        assert_eq!(session.closed, None);
    }

    #[tokio::test]
    async fn a_second_answer_is_not_taken_for_the_one_to_a_restart() {
        let turn = Turn::start(Vec::new()).await;
        let (mut session, _out) = by_hand(call("twice"));
        session.servers = turn.servers("b", false);
        let now = Instant::now();
        let id = session.add_connection("a", false, now).await.unwrap();
        let ours = &mut session.connections.get_mut(&id).unwrap().peer;
        add_sends(ours, &[None; 4]).unwrap();
        ours.create_channel(CHANNEL_LABEL).unwrap();
        let (tx, _net) = mpsc::channel(256);
        let config = PeerConfig {
            id: 1,
            ice_servers: turn.servers("a", false),
            relay_only: true,
        };
        let mut far = Peer::new(config, tx).await.unwrap();
        let mut answer = |session: &Call<Link>, restarted: bool| {
            let offer = session.connections[&id].peer.local_sdp().unwrap();
            far.accept_offer(&offer).unwrap();
            PrivateCallDescription {
                kind: "answer".to_owned(),
                sdp: far.answer(restarted).unwrap(),
                ..PrivateCallDescription::default()
            }
        };
        let used = |session: &Call<Link>| {
            session.connections[&id]
                .peer
                .remote_sdp()
                .map(str::to_owned)
        };

        session.offer(id, false).unwrap();
        let (first, second) = (answer(&session, false), answer(&session, false));
        session.apply(id, "a", &first, now).unwrap();
        session.offer(id, true).unwrap();
        let restart = answer(&session, true);
        session.apply(id, "a", &second, now).unwrap();
        assert!(
            session.connections[&id].offering,
            "still waits for its answer"
        );
        session.apply(id, "a", &restart, now).unwrap();
        assert!(!session.connections[&id].offering);
        let used = used(&session).unwrap();
        assert_eq!(ice_identity(&used), ice_identity(&restart.sdp));
        assert_ne!(ice_identity(&used), ice_identity(&first.sdp));
    }

    #[tokio::test]
    async fn signals_never_reach_the_next_connection_of_an_account() {
        let turn = Turn::start(Vec::new()).await;
        let (mut session, _out) = by_hand(call("again"));
        session.servers = turn.servers("b", false);
        let start = Clock::now();
        let scope = MediaScope::Call("again".to_owned());
        let keys = KeyEngine::start(who("b"), scope, "again", session.roster(), start);
        session.keys = Some(keys.unwrap());
        // An offer that ends the call if it is applied.
        let offer = || CallSignal {
            call_id: "again".to_owned(),
            from: "a".to_owned(),
            to: "b".to_owned(),
            body: r#"{"type":"offer","sdp":"no description"}"#.to_owned(),
        };
        let change = |session: &mut Call<Link>, state: &str, client: &str| {
            let mut now = call("again");
            now.revision = session.call.revision + 1;
            now.participants[0].state = state.to_owned();
            now.participants[0].client_id = client.to_owned();
            session.call_changed(now, HashSet::new(), start);
        };
        let id = session.add_connection("a", false, start.mono).await;
        session.send(id.unwrap(), "answer", "old".to_owned());
        // One waits to be opened, one was opened while the sender was away.
        session.command(Command::Signal(offer()), start);
        change(&mut session, "left", "client-a");
        let note = session.notes.recv().await.unwrap();
        session.note(note, start).await;
        change(&mut session, "accepted", "client-a");
        session.command(Command::Signal(offer()), start);
        change(&mut session, "accepted", "client-a2");
        let note = session.notes.recv().await.unwrap();
        session.note(note, start).await;
        session.connect(start.mono).await.unwrap();
        assert_eq!(session.closed, None);

        let id = session.main("a").unwrap();
        session.send(id, "answer", "new".to_owned());
        assert!(matches!(
            session.notes.recv().await,
            Some(Note::Sent(of, true, Ok(()))) if of == id
        ));
        let said = session.link.said.lock().unwrap().clone();
        assert_eq!(said, [(false, "answer".to_owned(), "new".to_owned())]);

        // The new session is heard.
        session.command(Command::Signal(offer()), start);
        let note = session.notes.recv().await.unwrap();
        session.note(note, start).await;
        assert!(matches!(session.closed, Some(CallEnd::Signaling(_))));
    }

    #[tokio::test]
    async fn somebody_blocked_is_heard_only_about_the_connection_that_stays() {
        let turn = Turn::start(Vec::new()).await;
        let (mut session, _out) = by_hand(call("kept"));
        session.servers = turn.servers("b", false);
        let start = Clock::now();
        let scope = MediaScope::Call("kept".to_owned());
        let keys = KeyEngine::start(who("b"), scope, "kept", session.roster(), start);
        session.keys = Some(keys.unwrap());
        let id = session.add_connection("a", false, start.mono).await;
        let id = id.unwrap();
        session.connections.get_mut(&id).unwrap().was_connected = true;
        let blocked = HashSet::from(["a".to_owned()]);
        session.call_changed(call("kept"), blocked, start);
        assert!(session.may_signal("a"));
        assert_eq!(session.visit("a"), 0);

        let offer = |sub: &str| PrivateCallDescription {
            kind: "offer".to_owned(),
            sdp: "no description".to_owned(),
            sub: sub.to_owned(),
            ..PrivateCallDescription::default()
        };
        let screen = offer(CALL_SUB_SCREEN);
        session
            .description("a".to_owned(), 0, screen, start.mono)
            .await;
        assert_eq!(session.connections.len(), 1);

        // What breaks the connection ends only that, and nothing follows.
        session
            .description("a".to_owned(), 0, offer(""), start.mono)
            .await;
        assert!(session.connections.is_empty() && session.closed.is_none());
        assert!(!session.may_signal("a"));
        assert_eq!(session.visit("a"), 1);
        session.connect(start.mono).await.unwrap();
        assert!(session.connections.is_empty());
    }

    #[tokio::test]
    async fn a_waiting_signal_ends_with_its_time_or_its_sender() {
        let (mut session, _out) = by_hand(with_c("held", "accepted"));
        let start = Clock::now();
        let offer = || PrivateCallDescription {
            kind: "offer".to_owned(),
            ..PrivateCallDescription::default()
        };
        for from in ["stranger", "a", "c"] {
            for _ in 0..100 {
                session
                    .description(from.to_owned(), 0, offer(), start.mono)
                    .await;
            }
        }
        let of = |session: &Call<Link>, uid: &str| {
            let held = session.held.iter();
            held.filter(|h| h.from == uid).count()
        };
        let burst = SIGNAL_BURST as usize;
        assert_eq!(of(&session, "stranger"), 0);
        assert_eq!((of(&session, "a"), of(&session, "c")), (burst, burst));

        let mut call = with_c("held", "left");
        call.revision = 2;
        session.call_changed(call.clone(), HashSet::new(), start);
        assert_eq!((of(&session, "a"), of(&session, "c")), (burst, 0));
        call.revision = 3;
        session.call_changed(call.clone(), HashSet::from(["a".to_owned()]), start);
        assert_eq!(of(&session, "a"), 0);

        // Waiting for an acceptance does not renew the time.
        call.participants[2].state = "ringing".to_owned();
        call.revision = 4;
        let blocked = HashSet::from(["a".to_owned()]);
        session.call_changed(call, blocked, start);
        let scope = MediaScope::Call("held".to_owned());
        let keys = KeyEngine::start(who("b"), scope, "held", session.roster(), start);
        session.keys = Some(keys.unwrap());
        session
            .description("c".to_owned(), 1, offer(), start.mono)
            .await;
        session.connect(start.mono + HOLD / 2).await.unwrap();
        assert_eq!(of(&session, "c"), 1);
        session.connect(start.mono + HOLD).await.unwrap();
        assert_eq!(of(&session, "c"), 0);
        assert!(session.connections.is_empty());
    }
}
