//! The media session of one voice channel on one server connection.
//!
//! One task owns the peer and the keys. It negotiates with the server's SFU
//! in both directions, restarts ICE and replaces the peer on its own, and
//! keeps the keys and replay windows across replacements in the same channel.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use noxa_client::e2ee::{MediaKeyEvent, build_secure_webrtc_offer};
use noxa_netproto::{
    IceCandidate, IceServer, MEDIA_E2EE_VERSION, MediaLimits, TrackSlot, WebRTCOffer,
};
use rtc::peer_connection::transport::RTCIceCandidateInit;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::crypto::Slot;
use crate::keys::{
    Clock, Identity, KeyEngine, KeyInbox, KeyStatus, MediaScope, RosterMember, someone_joined,
};
use crate::peer::{
    ConnectionState, NetMsg, Peer, PeerConfig, PeerEvent, channel_bindings, far_session,
    ice_identity,
};
use crate::recovery::{Care, Ladder, Rebuild, Receiver, RelayCare, SPEAKER_SAMPLE, SpeakerWatch};
use crate::session::{
    Admission, Commands, FRAME_QUEUE, Inlet, KeyResult, LinkState, MediaLink, MediaReason,
    OrderedFrame, deliver_keys, fetch_lease, video_targets,
};
use crate::{Codec, EncodedFrame, ReceivedFrame, TransportStats};

const TICK: Duration = Duration::from_secs(1);
/// How long the server's own offer may take to arrive after a collision.
const COLLISION_WAIT: Duration = Duration::from_millis(500);
const COLLISION_RETRIES: u8 = 2;
const ANSWER_RETRIES: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(300)];
const NET_QUEUE: usize = 1024;
const MAX_CANDIDATES: usize = 256;

/// The voice signalling of a server connection.
pub trait VoiceLink: MediaLink {
    /// Sends an offer and waits for the answer.
    fn offer(&self, offer: WebRTCOffer) -> impl Future<Output = Result<String, String>> + Send;
    fn answer(&self, sdp: String) -> impl Future<Output = Result<(), String>> + Send;
    fn candidate(&self, candidate: IceCandidate)
    -> impl Future<Output = Result<(), String>> + Send;
    fn limits(&self) -> MediaLimits;
}

pub struct VoiceConfig {
    pub channel: i64,
    /// Names the server connection (the tab ID); key epochs count per name.
    pub connection: String,
    pub roster: Vec<RosterMember>,
    pub publish: Vec<(Slot, Codec)>,
    /// Use TURN relays only.
    pub relay_only: bool,
}

#[derive(Debug, Clone)]
pub enum VoiceEvent {
    State(LinkState),
    /// Who we have a media section for, after every negotiation.
    Tracks(Vec<(String, Slot)>),
    Keys(KeyStatus),
    /// The encoder of this video must produce a keyframe.
    KeyframeNeeded(Slot),
    TargetBitrate {
        slot: Slot,
        bits_per_second: i64,
    },
    /// An offer for a changed publication failed; what ran before goes on.
    NegotiationFailed(String),
    /// The session is over. Nothing follows.
    Closed(MediaReason),
}

enum Command {
    Publish(Slot, Codec),
    Unpublish(Slot),
    Roster(Vec<RosterMember>),
    MediaKey(MediaKeyEvent),
    ServerOffer(String),
    Candidate(IceCandidate),
    Move(i64, Vec<RosterMember>),
    Speakers(HashSet<String>),
    LimitsChanged,
    RequestKeyframe(String, Slot),
    RelayChanged,
    NetworkChanged,
    Resumed,
    Close,
}

/// Controls a running session. Dropping every clone ends it.
#[derive(Clone)]
pub struct VoiceHandle {
    inlet: Inlet<Command>,
    stats: watch::Receiver<TransportStats>,
}

/// What a session reports.
pub struct VoiceOutputs {
    pub events: mpsc::UnboundedReceiver<VoiceEvent>,
    /// Frames are dropped while this is full.
    pub frames: mpsc::Receiver<ReceivedFrame>,
}

impl VoiceHandle {
    fn send(&self, command: Command) {
        self.inlet.send(command);
    }

    /// Starts sending `slot`. Repeating it for a published slot only changes
    /// the preferred codec.
    pub fn publish(&self, slot: Slot, codec: Codec) {
        self.send(Command::Publish(slot, codec));
    }

    pub fn unpublish(&self, slot: Slot) {
        self.send(Command::Unpublish(slot));
    }

    /// Queues one encoded frame. `false`: dropped, the session is busy or over.
    /// A queued frame only reaches those who could listen when it was handed
    /// in: a move, a join or a restarted publication drops it.
    pub fn send_frame(&self, slot: Slot, frame: EncodedFrame) -> bool {
        self.inlet.send_frame(slot, frame)
    }

    /// The member list changed (any channel; entries name their own).
    pub fn set_roster(&self, roster: Vec<RosterMember>) {
        self.send(Command::Roster(roster));
    }

    /// A delivered `media-key` control of this connection.
    pub fn media_key(&self, event: MediaKeyEvent) {
        self.send(Command::MediaKey(event));
    }

    /// The server offers changed media ("offer" event).
    pub fn server_offer(&self, sdp: String) {
        self.send(Command::ServerOffer(sdp));
    }

    /// A candidate of the server ("ice" event).
    pub fn server_candidate(&self, candidate: IceCandidate) {
        self.send(Command::Candidate(candidate));
    }

    /// The server moved us to another channel on the same connection.
    pub fn move_channel(&self, channel: i64, roster: Vec<RosterMember>) {
        self.send(Command::Move(channel, roster));
    }

    /// Client IDs whose voice should arrive right now: speaking, in our
    /// channel, not whispering and not muted by the server; none while we are
    /// deafened by the server.
    pub fn set_speakers(&self, clients: HashSet<String>) {
        self.send(Command::Speakers(clients));
    }

    /// The server's media limits changed.
    pub fn limits_changed(&self) {
        self.send(Command::LimitsChanged);
    }

    /// The decoder of this video lost its reference.
    pub fn request_keyframe(&self, client: &str, slot: Slot) {
        self.send(Command::RequestKeyframe(client.to_owned(), slot));
    }

    /// The relay lease changed ("relay_changed" event).
    pub fn relay_changed(&self) {
        self.send(Command::RelayChanged);
    }

    pub fn network_changed(&self) {
        self.send(Command::NetworkChanged);
    }

    /// The computer woke up from sleep.
    pub fn resumed(&self) {
        self.send(Command::Resumed);
    }

    pub fn stats(&self) -> watch::Receiver<TransportStats> {
        self.stats.clone()
    }

    pub fn close(&self) {
        self.send(Command::Close);
    }
}

/// Starts the media session of a voice channel. Must run in a tokio runtime.
pub fn start<L: VoiceLink>(link: Arc<L>, config: VoiceConfig) -> (VoiceHandle, VoiceOutputs) {
    let (inlet, commands, frames) = Inlet::new();
    let (event_tx, events) = mpsc::unbounded_channel();
    let (played, frames_out) = mpsc::channel(FRAME_QUEUE);
    let (stats_tx, stats) = watch::channel(TransportStats::default());
    let voice = Voice::new(link, config, event_tx, played, stats_tx);
    tokio::spawn(voice.run(commands, frames));
    let handle = VoiceHandle { inlet, stats };
    let outputs = VoiceOutputs {
        events,
        frames: frames_out,
    };
    (handle, outputs)
}

struct Boot {
    identity: Identity,
    generation: u64,
    servers: Vec<IceServer>,
}

/// Results of signalling requests, for the peer that asked.
enum Note {
    Boot(Result<Boot, MediaReason>),
    Answer(Result<String, String>),
    Answered(Result<(), String>),
    Lease(Result<(u64, Vec<IceServer>), String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Nego {
    Idle,
    Offering {
        restart: bool,
    },
    /// The server is offering too; its offer goes first.
    Collided {
        restart: bool,
        until: Instant,
    },
    Answering,
}

struct Voice<L> {
    link: Arc<L>,
    channel: i64,
    connection: String,
    relay_only: bool,
    roster: Vec<RosterMember>,
    published: [Option<Codec>; 4],
    admission: Admission,
    speaking: HashSet<String>,
    limits: MediaLimits,

    keys: Option<KeyEngine>,
    /// Keys that came before we knew who we are.
    early_keys: KeyInbox,

    peer: Option<Peer>,
    /// Counts peers; results for an earlier one are ignored.
    peer_id: u64,
    nego: Nego,
    collisions: u8,
    want_offer: bool,
    want_restart: bool,
    server_offer: Option<String>,
    local_candidates: Vec<RTCIceCandidateInit>,
    server_candidates: VecDeque<IceCandidate>,
    /// Some peer of this scope was connected.
    was_connected: bool,
    state: LinkState,

    ladder: Ladder,
    rebuild: Rebuild,
    care: RelayCare,
    watch: SpeakerWatch,
    sample_at: Instant,
    tick_at: Instant,

    net_tx: mpsc::Sender<NetMsg>,
    net: mpsc::Receiver<NetMsg>,
    note_tx: mpsc::UnboundedSender<(u64, Note)>,
    notes: mpsc::UnboundedReceiver<(u64, Note)>,
    key_tx: mpsc::UnboundedSender<KeyResult>,
    key_results: mpsc::UnboundedReceiver<KeyResult>,
    candidate_tx: mpsc::UnboundedSender<IceCandidate>,
    tasks: JoinSet<()>,

    events: mpsc::UnboundedSender<VoiceEvent>,
    played: mpsc::Sender<ReceivedFrame>,
    stats: watch::Sender<TransportStats>,
    closed: Option<MediaReason>,
}

impl<L: VoiceLink> Voice<L> {
    fn new(
        link: Arc<L>,
        config: VoiceConfig,
        events: mpsc::UnboundedSender<VoiceEvent>,
        played: mpsc::Sender<ReceivedFrame>,
        stats: watch::Sender<TransportStats>,
    ) -> Self {
        let now = Instant::now();
        let (net_tx, net) = mpsc::channel(NET_QUEUE);
        let (note_tx, notes) = mpsc::unbounded_channel();
        let (key_tx, key_results) = mpsc::unbounded_channel();
        let (candidate_tx, mut candidates) = mpsc::unbounded_channel();
        let mut tasks = JoinSet::new();
        // One sender keeps the candidates in order.
        let sending = Arc::clone(&link);
        tasks.spawn(async move {
            while let Some(candidate) = candidates.recv().await {
                if let Err(e) = sending.candidate(candidate).await {
                    tracing::debug!("sending a voice candidate failed: {e}");
                }
            }
        });
        let mut published = [None; 4];
        for (slot, codec) in config.publish {
            published[slot as usize] = Some(codec);
        }
        let limits = link.limits();
        Self {
            link,
            channel: config.channel,
            connection: config.connection,
            relay_only: config.relay_only,
            roster: config.roster,
            published,
            admission: Admission::default(),
            speaking: HashSet::new(),
            limits,
            keys: None,
            early_keys: KeyInbox::default(),
            peer: None,
            peer_id: 0,
            nego: Nego::Idle,
            collisions: 0,
            want_offer: false,
            want_restart: false,
            server_offer: None,
            local_candidates: Vec::new(),
            server_candidates: VecDeque::new(),
            was_connected: false,
            state: LinkState::Connecting,
            ladder: Ladder::default(),
            rebuild: Rebuild::default(),
            care: RelayCare::new(0, now),
            watch: SpeakerWatch::default(),
            sample_at: now + SPEAKER_SAMPLE,
            tick_at: now + TICK,
            net_tx,
            net,
            note_tx,
            notes,
            key_tx,
            key_results,
            candidate_tx,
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
        self.emit(VoiceEvent::State(self.state));
        self.boot(Instant::now());
        loop {
            self.step(Clock::now());
            if let Some(reason) = self.closed {
                self.peer = None;
                self.emit(VoiceEvent::Closed(reason));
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
                Some((peer, note)) = self.notes.recv() => {
                    if peer == self.peer_id {
                        self.note(note, Clock::now()).await;
                    }
                }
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

    fn emit(&self, event: VoiceEvent) {
        let _ = self.events.send(event);
    }

    fn close(&mut self, reason: MediaReason) {
        self.closed.get_or_insert(reason);
    }

    fn spawn_note(&mut self, work: impl Future<Output = Note> + Send + 'static) {
        let (peer, notes) = (self.peer_id, self.note_tx.clone());
        self.tasks.spawn(async move {
            let _ = notes.send((peer, work.await));
        });
    }

    fn connected(&self) -> bool {
        self.transport() == Some(ConnectionState::Connected)
    }

    fn transport(&self) -> Option<ConnectionState> {
        self.peer.as_ref().map(Peer::state)
    }

    fn failed(&self) -> bool {
        self.transport() == Some(ConnectionState::Failed)
    }

    // --- starting -----------------------------------------------------------

    /// Starts a new peer; the old one and everything about it is gone.
    fn boot(&mut self, now: Instant) {
        self.peer = None;
        self.peer_id += 1;
        self.nego = Nego::Idle;
        self.collisions = 0;
        self.want_offer = false;
        self.want_restart = false;
        self.server_offer = None;
        self.local_candidates.clear();
        self.server_candidates.clear();
        self.ladder = Ladder::default();
        self.watch.new_peer();
        self.rebuild.started(now);
        let link = Arc::clone(&self.link);
        self.spawn_note(async move {
            Note::Boot(
                async {
                    let identity = link.identity().await?;
                    // Voice also works without a lease, on direct paths.
                    let generation = link.relay_generation().await.unwrap_or(0);
                    Ok(Boot {
                        identity,
                        generation,
                        servers: link.ice_servers().await,
                    })
                }
                .await,
            )
        });
    }

    async fn booted(&mut self, boot: Boot, clock: Clock) -> Result<(), String> {
        if self.keys.is_none() {
            let scope = MediaScope::Channel(self.channel);
            let mut keys = KeyEngine::start(
                boot.identity,
                scope.clone(),
                &self.connection,
                self.roster.clone(),
                clock,
            )?;
            if keys.is_invisible() {
                self.close(MediaReason::Invisible);
                return Ok(());
            }
            for event in self.early_keys.drain(&scope, clock) {
                let _ = keys.receive(event, clock);
            }
            self.keys = Some(keys);
        }
        self.care = RelayCare::new(boot.generation, clock.mono);
        let config = PeerConfig {
            id: self.peer_id,
            ice_servers: boot.servers,
            relay_only: self.relay_only,
        };
        let mut peer = Peer::new(config, self.net_tx.clone()).await?;
        // The microphone section exists from the start, so unmuting later
        // needs no negotiation and the offer is never empty.
        peer.add_send(Slot::Mic, Codec::Opus)?;
        self.peer = Some(peer);
        self.want_offer = true;
        Ok(())
    }

    fn start_failed(&mut self, reason: MediaReason, now: Instant) {
        if reason.terminal() {
            self.close(reason);
        } else {
            self.rebuild.schedule(now);
        }
    }

    // --- events -------------------------------------------------------------

    fn command(&mut self, command: Command, clock: Clock) {
        let now = clock.mono;
        match command {
            Command::Close => self.close(MediaReason::Closed),
            Command::Publish(slot, codec) => {
                let old = self.published[slot as usize].replace(codec);
                self.want_offer |= self.peer.is_some();
                if old != Some(codec) {
                    // Frames in the old codec are of no use with the new one.
                    self.admission.restart(slot);
                }
                if old.is_none() {
                    self.published_changed(clock);
                }
            }
            Command::Unpublish(slot) => {
                if self.published[slot as usize].take().is_some() {
                    self.published_changed(clock);
                }
            }
            Command::Roster(roster) => {
                if someone_joined(&self.roster, &roster, &MediaScope::Channel(self.channel)) {
                    self.admission.new_audience();
                }
                self.roster.clone_from(&roster);
                if let Some(keys) = &mut self.keys {
                    keys.set_roster(roster, clock);
                    if keys.is_invisible() {
                        self.close(MediaReason::Invisible);
                    }
                }
            }
            Command::MediaKey(event) => {
                let scope = MediaScope::channel_of(&event);
                let here = scope == Some(MediaScope::Channel(self.channel));
                let result = match (&mut self.keys, scope) {
                    (Some(keys), _) if here => keys.receive(event, clock).map(|_| ()),
                    // Its room may be the one we are being moved to.
                    (_, Some(scope)) => self.early_keys.receive(event, &scope, clock),
                    (_, None) => Err("scope"),
                };
                if let Err(reason) = result {
                    tracing::debug!("media key not used: {reason}");
                }
            }
            Command::ServerOffer(sdp) => self.server_offer = Some(sdp),
            // They pile up while the server owes us its first description.
            Command::Candidate(candidate) => {
                if self.server_candidates.len() < MAX_CANDIDATES {
                    self.server_candidates.push_back(candidate);
                }
            }
            Command::Move(channel, roster) => self.move_channel(channel, roster, clock),
            Command::Speakers(speaking) => self.speaking = speaking,
            Command::LimitsChanged => {
                let old = std::mem::replace(&mut self.limits, self.link.limits());
                // The answer to a new offer carries the new dimensions.
                self.want_restart |= self.peer.is_some()
                    && (old.video_max_width, old.video_max_height)
                        != (self.limits.video_max_width, self.limits.video_max_height);
                self.report_bitrate();
            }
            Command::RequestKeyframe(client, slot) => {
                if let Some(peer) = &mut self.peer {
                    peer.request_keyframe(&client, slot, now);
                }
            }
            Command::RelayChanged => self.care.wake(now),
            Command::NetworkChanged => {
                self.care.wake(now);
                let failed = self.failed();
                self.ladder.nudge(failed, now);
            }
            Command::Resumed => {
                self.care.wake(now);
                self.want_restart |= self.peer.is_some();
            }
        }
    }

    fn published_changed(&mut self, clock: Clock) {
        if let Some(peer) = &mut self.peer {
            for slot in Slot::ALL {
                if self.published[slot as usize].is_none() {
                    peer.stop_send(slot);
                }
            }
        }
        if let Some(keys) = &mut self.keys {
            keys.publications_changed(clock);
        }
        self.report_bitrate();
    }

    fn move_channel(&mut self, channel: i64, roster: Vec<RosterMember>, clock: Clock) {
        if channel == self.channel {
            return self.command(Command::Roster(roster), clock);
        }
        self.admission.new_audience();
        self.channel = channel;
        self.roster.clone_from(&roster);
        self.speaking.clear();
        self.watch = SpeakerWatch::default();
        if self.rebuild.at().is_none() {
            self.rebuild = Rebuild::default();
        }
        if let Some(keys) = self.keys.take() {
            let scope = MediaScope::Channel(channel);
            match keys.rescope(scope.clone(), roster, clock) {
                Ok(keys) if keys.is_invisible() => self.close(MediaReason::Invisible),
                Ok(mut keys) => {
                    for event in self.early_keys.drain(&scope, clock) {
                        let _ = keys.receive(event, clock);
                    }
                    self.keys = Some(keys);
                }
                Err(e) => {
                    tracing::error!("voice keys for the new channel: {e}");
                    self.close(MediaReason::Unavailable);
                }
            }
        }
    }

    async fn note(&mut self, note: Note, clock: Clock) {
        let now = clock.mono;
        match note {
            Note::Boot(Ok(boot)) => {
                if let Err(e) = self.booted(boot, clock).await {
                    tracing::warn!("starting voice failed: {e}");
                    self.start_failed(MediaReason::Unavailable, now);
                }
            }
            Note::Boot(Err(reason)) => self.start_failed(reason, now),
            Note::Answer(result) => self.offer_done(result, now),
            Note::Answered(result) => {
                if let Err(e) = result {
                    // The server repeats an offer it got no answer for.
                    tracing::warn!("answering the voice server failed: {e}");
                }
                self.nego = Nego::Idle;
            }
            Note::Lease(Err(e)) => {
                tracing::debug!("relay lease check failed: {e}");
                let care = self.care.fetch_failed(now);
                self.relay_care(care, now);
            }
            Note::Lease(Ok((generation, servers))) => {
                let connected = self.connected();
                let Some(peer) = &mut self.peer else { return };
                let selected = peer.selected_relay(now);
                let (install, care) = self.care.fetched(generation, selected, connected, now);
                if install {
                    peer.replace_relays(servers);
                }
                self.relay_care(care, now);
            }
        }
    }

    fn relay_care(&mut self, care: Care, now: Instant) {
        match care {
            Care::Nothing => {}
            Care::Fetch => {
                let (link, known) = (Arc::clone(&self.link), self.care.generation());
                self.spawn_note(async move { Note::Lease(fetch_lease(&*link, known).await) });
            }
            Care::Restart => self.want_restart = true,
            // Media on a direct path or a still valid relay is left alone.
            Care::Failed if self.connected() => {}
            Care::Failed => self.plan_restart(now),
        }
    }

    fn send_frame(&mut self, slot: Slot, frame: &EncodedFrame) {
        if self.published[slot as usize].is_none() {
            return;
        }
        if let (Some(peer), Some(keys)) = (&mut self.peer, &mut self.keys)
            && let Err(reason) = peer.send_frame(slot, frame, keys.crypto(), Instant::now())
        {
            peer.count_unsent(reason);
        }
    }

    fn network(&mut self, first: NetMsg, now: Instant) {
        let mut out = Vec::new();
        let mut next = Some(first);
        // A burst is read as one, so a video frame costs one round.
        for _ in 0..64 {
            let Some(message) = next.take() else { break };
            if let Some(peer) = &mut self.peer
                && message.peer == self.peer_id
            {
                peer.receive(message, now, &mut out);
            }
            next = self.net.try_recv().ok();
        }
        if let Some(message) = next
            && let Some(peer) = &mut self.peer
            && message.peer == self.peer_id
        {
            peer.receive(message, now, &mut out);
        }
        self.peer_events(out, now);
    }

    fn peer_events(&mut self, events: Vec<PeerEvent>, now: Instant) {
        for event in events {
            match event {
                PeerEvent::State(state) => self.transport_changed(state, now),
                PeerEvent::Candidate(candidate) => self.local_candidates.push(candidate),
                PeerEvent::Frame(frame) => {
                    if let Err(full) = self.played.try_send(frame)
                        && let Some(peer) = &mut self.peer
                    {
                        peer.frame_dropped(&full.into_inner());
                    }
                }
                PeerEvent::KeyframeNeeded(slot) => self.emit(VoiceEvent::KeyframeNeeded(slot)),
                PeerEvent::TargetBitrate => self.report_bitrate(),
                PeerEvent::ChannelOpen | PeerEvent::ChannelText(_) => {}
            }
        }
    }

    fn report_bitrate(&self) {
        let Some(peer) = &self.peer else { return };
        let limit = self.limits.video_max_bitrate;
        let published = |slot| self.published[slot as usize].is_some();
        for (slot, bits_per_second) in video_targets(peer.target_bitrate(), limit, published) {
            self.emit(VoiceEvent::TargetBitrate {
                slot,
                bits_per_second,
            });
        }
    }

    fn transport_changed(&mut self, state: ConnectionState, now: Instant) {
        match state {
            ConnectionState::Connected => {
                self.was_connected = true;
                self.ladder = Ladder::default();
                self.rebuild.connected();
                self.report_bitrate();
            }
            ConnectionState::Failed | ConnectionState::Disconnected => self.plan_restart(now),
            ConnectionState::New | ConnectionState::Connecting => {}
        }
    }

    fn plan_restart(&mut self, now: Instant) {
        let failed = self.failed();
        if self.ladder.schedule(failed, now) {
            self.rebuild.schedule(now);
        }
    }

    // --- negotiation --------------------------------------------------------

    fn negotiate(&mut self, now: Instant) {
        if self.peer.is_none() {
            return;
        }
        if let Nego::Collided { restart, until } = self.nego {
            if self.server_offer.is_some() {
                // Take the server's offer, then make ours again.
                self.want_offer = true;
                self.want_restart |= restart;
                self.nego = Nego::Idle;
            } else if until <= now {
                self.nego = Nego::Idle;
                self.offer_failed("webrtc negotiation collision", restart, now);
            }
        }
        if self.nego != Nego::Idle {
            return;
        }
        if let Some(sdp) = self.server_offer.take() {
            self.take_server_offer(&sdp);
        }
        if self.nego == Nego::Idle && (self.want_offer || self.want_restart) {
            self.make_offer(now);
        }
        if self.nego == Nego::Idle {
            self.exchange_candidates();
        }
    }

    fn make_offer(&mut self, now: Instant) {
        self.want_offer = false;
        let restart = std::mem::take(&mut self.want_restart);
        let Some(peer) = &mut self.peer else { return };
        // There is no path to restart before the first answer.
        let restart = restart && peer.remote_sdp().is_some();
        let mut prepare = || {
            for slot in Slot::ALL {
                if let Some(codec) = self.published[slot as usize] {
                    peer.add_send(slot, codec)?;
                }
            }
            let sdp = peer.offer(restart)?;
            let tracks = peer
                .track_slots()
                .into_iter()
                .map(|(track_id, slot)| TrackSlot {
                    track_id,
                    slot: slot.as_str().to_owned(),
                });
            build_secure_webrtc_offer(&sdp, tracks.collect(), MEDIA_E2EE_VERSION)
        };
        match prepare() {
            Ok(offer) => {
                self.nego = Nego::Offering { restart };
                let link = Arc::clone(&self.link);
                self.spawn_note(async move { Note::Answer(link.offer(offer).await) });
            }
            Err(e) => {
                peer.rollback();
                self.offer_failed(&e, restart, now);
            }
        }
    }

    fn offer_done(&mut self, result: Result<String, String>, now: Instant) {
        let Nego::Offering { restart } = self.nego else {
            return;
        };
        self.nego = Nego::Idle;
        let Some(peer) = &mut self.peer else { return };
        if let (Ok(sdp), Some(old)) = (&result, peer.remote_sdp())
            && far_session(sdp) != far_session(old)
        {
            // The server lost its side and answered with a new one. That one
            // never saw our DTLS handshake, so only a new peer reaches it.
            tracing::info!("the voice server replaced its connection");
            peer.rollback();
            return self.rebuild.schedule(now);
        }
        let applied = result.and_then(|sdp| peer.accept_answer(&sdp).map(|()| sdp));
        match applied {
            Ok(sdp) => {
                self.collisions = 0;
                self.bind(&sdp);
                if restart && !self.connected() {
                    self.plan_restart(now);
                }
            }
            Err(e) => {
                peer.rollback();
                if e.contains("webrtc negotiation collision") && self.collisions < COLLISION_RETRIES
                {
                    self.collisions += 1;
                    self.nego = Nego::Collided {
                        restart,
                        until: now + COLLISION_WAIT,
                    };
                } else {
                    self.offer_failed(&e, restart, now);
                }
            }
        }
    }

    fn offer_failed(&mut self, error: &str, restart: bool, now: Instant) {
        self.collisions = 0;
        tracing::warn!("voice negotiation failed: {error}");
        let reason = MediaReason::parse(error);
        let started = self.peer.as_ref().is_some_and(|p| p.remote_sdp().is_some());
        match reason {
            Some(reason) if reason.terminal() => self.close(reason),
            _ if !started => self.rebuild.schedule(now),
            _ if restart && !self.connected() => self.plan_restart(now),
            _ => self.emit(VoiceEvent::NegotiationFailed(error.to_owned())),
        }
    }

    /// Answers an offer of the server: members came, left or publish.
    fn take_server_offer(&mut self, sdp: &str) {
        let Some(peer) = &mut self.peer else { return };
        // An offer for a peer that was replaced meanwhile.
        let known = peer.remote_sdp().map(ice_identity);
        if known.is_none_or(|known| known.is_empty() || known != ice_identity(sdp)) {
            tracing::debug!("ignoring an offer for another voice connection");
            return;
        }
        if let Err(e) = peer.accept_offer(sdp) {
            tracing::warn!("the voice server's offer was not usable: {e}");
            peer.rollback_remote();
            self.want_offer = true;
            return;
        }
        // Bind before answering: media may follow at once, and a reused
        // section must not play under its former name.
        self.bind(sdp);
        let Some(peer) = &mut self.peer else { return };
        match peer.answer(false) {
            Ok(answer) => {
                self.nego = Nego::Answering;
                let link = Arc::clone(&self.link);
                self.spawn_note(async move {
                    let mut result = link.answer(answer.clone()).await;
                    for wait in ANSWER_RETRIES {
                        if result.is_ok() {
                            break;
                        }
                        tokio::time::sleep(wait).await;
                        result = link.answer(answer.clone()).await;
                    }
                    Note::Answered(result)
                });
            }
            Err(e) => {
                tracing::warn!("answering the voice server's offer failed: {e}");
                peer.rollback_remote();
                self.want_offer = true;
            }
        }
    }

    fn bind(&mut self, sdp: &str) {
        let bindings = channel_bindings(sdp);
        let mut tracks: Vec<(String, Slot)> = bindings.values().cloned().collect();
        tracks.sort();
        if let Some(peer) = &mut self.peer {
            peer.bind(bindings);
        }
        self.emit(VoiceEvent::Tracks(tracks));
    }

    /// Trickles candidates in both directions once both sides know the
    /// descriptions they belong to.
    fn exchange_candidates(&mut self) {
        let Some(peer) = self.peer.as_mut().filter(|p| p.remote_sdp().is_some()) else {
            return;
        };
        for local in self.local_candidates.drain(..) {
            let _ = self.candidate_tx.send(IceCandidate {
                candidate: local.candidate,
                sdp_mid: local.sdp_mid.unwrap_or_default(),
                sdp_mline_index: local.sdp_mline_index.unwrap_or(0),
                peer: String::new(),
            });
        }
        for remote in self.server_candidates.drain(..) {
            let init = RTCIceCandidateInit {
                candidate: remote.candidate,
                sdp_mid: Some(remote.sdp_mid),
                sdp_mline_index: Some(remote.sdp_mline_index),
                ..Default::default()
            };
            if let Err(e) = peer.add_remote_candidate(init) {
                tracing::debug!("voice candidate of the server not used: {e}");
            }
        }
    }

    // --- time ---------------------------------------------------------------

    fn step(&mut self, clock: Clock) {
        let now = clock.mono;
        if let Some(keys) = &mut self.keys {
            if keys.poll_timeout() <= now {
                keys.handle_timeout(clock);
            }
            deliver_keys(keys, &self.link, &mut self.tasks, &self.key_tx);
            if let Some(status) = keys.poll_status(now) {
                let _ = self.events.send(VoiceEvent::Keys(status));
            }
        }
        let mut out = Vec::new();
        if let (Some(peer), Some(keys)) = (&mut self.peer, &mut self.keys) {
            peer.poll(now, keys.crypto(), &mut out);
        }
        self.peer_events(out, now);
        if self.ladder.take_due(now) {
            if self.connected() {
                self.ladder = Ladder::default();
            } else {
                self.want_restart = true;
            }
        }
        if self.rebuild.take_due(now) {
            tracing::info!("replacing the voice connection");
            self.boot(now);
        }
        if let Some(peer) = &self.peer {
            let care = self.care.poll(peer.relay_ready(), now);
            self.relay_care(care, now);
        }
        if self.sample_at <= now {
            self.sample_at = now + SPEAKER_SAMPLE;
            self.sample_speakers(now);
        }
        if self.tick_at <= now {
            self.tick_at = now + TICK;
            self.tick(now);
        }
        self.negotiate(now);
        if let Some(peer) = &mut self.peer {
            peer.flush();
        }
        self.report_state();
    }

    fn tick(&mut self, now: Instant) {
        while self.tasks.try_join_next().is_some() {}
        if !self.link.current() {
            return self.close(MediaReason::Closed);
        }
        let stats = match &mut self.peer {
            Some(peer) => peer.stats(now),
            None => TransportStats::default(),
        };
        self.stats.send_replace(stats);
    }

    fn sample_speakers(&mut self, now: Instant) {
        let (Some(peer), Some(keys)) = (&self.peer, &self.keys) else {
            return;
        };
        if peer.state() != ConnectionState::Connected || self.nego != Nego::Idle {
            return;
        }
        let receiver = |client: &str| {
            if !peer.receives(client, Slot::Mic) {
                return Receiver::Missing;
            }
            let (ssrc, packets) = peer.packets(client, Slot::Mic).unwrap_or((0, 0));
            Receiver::Packets(ssrc, packets)
        };
        let keyed = |client: &str| keys.verified_publisher(client).is_some();
        if self.watch.sample(&self.speaking, receiver, keyed, now) {
            tracing::info!("a speaking member is silent here, negotiating again");
            self.want_offer = true;
        }
    }

    fn report_state(&mut self) {
        let state = if self.connected() {
            LinkState::Connected
        } else if self.ladder.exhausted() {
            LinkState::Unstable
        } else if self.was_connected {
            LinkState::Reconnecting
        } else {
            LinkState::Connecting
        };
        if state != self.state {
            self.state = state;
            self.emit(VoiceEvent::State(state));
        }
    }

    fn wake_at(&mut self, now: Instant) -> Instant {
        let collided = match self.nego {
            Nego::Collided { until, .. } => Some(until),
            _ => None,
        };
        let keys = self.keys.as_ref().map(KeyEngine::poll_timeout);
        let peer = self.peer.as_mut().map(|p| p.poll_timeout(now));
        let care = self.peer.as_ref().and_then(|_| self.care.at());
        [
            collided,
            keys,
            peer,
            care,
            self.ladder.at(),
            self.rebuild.at(),
        ]
        .into_iter()
        .flatten()
        .chain([self.sample_at])
        .fold(self.tick_at, Instant::min)
    }
}

#[cfg(test)]
mod tests {
    use noxa_client::e2ee::MediaKeyRequest;

    use super::*;

    struct Silent;

    impl MediaLink for Silent {
        async fn identity(&self) -> Result<Identity, MediaReason> {
            std::future::pending().await
        }
        fn current(&self) -> bool {
            true
        }
        async fn ice_servers(&self) -> Vec<IceServer> {
            Vec::new()
        }
        async fn relay_generation(&self) -> Result<u64, String> {
            Ok(0)
        }
        async fn send_key(&self, _: MediaKeyRequest, _: std::sync::Weak<()>) -> Result<(), String> {
            Ok(())
        }
    }

    impl VoiceLink for Silent {
        async fn offer(&self, _: WebRTCOffer) -> Result<String, String> {
            std::future::pending().await
        }
        async fn answer(&self, _: String) -> Result<(), String> {
            Ok(())
        }
        async fn candidate(&self, _: IceCandidate) -> Result<(), String> {
            Ok(())
        }
        fn limits(&self) -> MediaLimits {
            MediaLimits::default()
        }
    }

    #[tokio::test]
    async fn early_server_candidates_are_limited() {
        let config = VoiceConfig {
            channel: 1,
            connection: "early-candidates".to_owned(),
            roster: Vec::new(),
            publish: Vec::new(),
            relay_only: false,
        };
        let (events, _out) = mpsc::unbounded_channel();
        let (played, _frames) = mpsc::channel(1);
        let (stats, _) = watch::channel(TransportStats::default());
        let mut voice = Voice::new(Arc::new(Silent), config, events, played, stats);
        for _ in 0..MAX_CANDIDATES * 4 {
            voice.command(Command::Candidate(IceCandidate::default()), Clock::now());
        }
        assert_eq!(voice.server_candidates.len(), MAX_CANDIDATES);
        assert!(voice.closed.is_none());
    }
}
