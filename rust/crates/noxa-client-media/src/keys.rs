//! Media key distribution, a port of `shared/media-keys.js`.
//!
//! Keys travel only as authenticated ratchet controls to one device each; the
//! server and the SFU see ciphertext. A new epoch starts with the session,
//! when the recipient devices change, when a local publication starts or
//! stops, and every [`RENEW`]. A joiner never receives an earlier epoch, a
//! departed device never a later one.
//!
//! A fresh epoch carries new random keys and activates only after its
//! controls had time to arrive. A join may instead continue the chain: the
//! next keys are HKDF of the current ones, which every listener has already
//! derived, so the switch is immediate and the joiner still cannot read back.
//! A removal always starts a fresh chain and is bounded: at most
//! [`REMOVAL_BOUND`] after it was seen, nothing is encrypted under a key the
//! removed device holds, even if that means silence.
//!
//! The engine does no I/O. Feed it rosters, controls, send results and time;
//! take sends from [`KeyEngine::poll_send`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hkdf::Hkdf;
use noxa_client::e2ee::{
    CALL_MEDIA_SCOPE_TYPE, MEDIA_KEY_CONTROL_KIND, MediaControlScope, MediaKeyEvent,
    MediaKeyRequest,
};
use noxa_framecrypt::MAX_EPOCHS;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::crypto::{MediaCrypto, Slot, SlotKeys};

const CHANNEL_SCOPE_TYPE: &str = "channel-media";
const DATA_VERSION: i64 = 1;
/// Appended to a sender's session: it pre-derives successors and never
/// numbers a fresh epoch e+1.
const RATCHET_FEATURE: &str = "r1";
const RATCHET_INFO: &str = "noxa-media-ratchet-v1";
const MAX_PENDING: usize = 64;
/// So that one account cannot take the places of the others.
const MAX_PENDING_PER_SENDER: usize = 8;
const CONCURRENCY: usize = 6;

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

pub const RENEW: Duration = ms(300_000);
/// Time receivers get to drain a delivered control.
pub const ACTIVATE_DELAY: Duration = ms(2_500);
pub const REMOVAL_ACTIVATE_DELAY: Duration = ms(1_000);
/// One slow device never holds all listeners on the old epoch longer.
pub const ACTIVATE_MAX_WAIT: Duration = ms(8_000);
/// How long a sender's previous epoch stays usable: its longest activation
/// wait plus grace for late packets.
pub const SWITCH_GRACE: Duration = ms(8_000 + 2_500 + 10_000);
pub const SENDER_RETIRE: Duration = ms(1_500);
pub const DEBOUNCE: Duration = ms(200);
pub const JOIN_DEBOUNCE: Duration = ms(50);
/// The debounce plus the 2 s activation deadline.
pub const REMOVAL_BOUND: Duration = ms(2_200);
pub const SEND_TIMEOUT: Duration = ms(20_000);
pub const RETRY_FAILED: Duration = ms(10_000);
pub const MAX_RETRY_DELAY: Duration = ms(60_000);
pub const CONTROL_TTL_SECONDS: u64 = 120;
pub const PENDING: Duration = ms(15_000);
pub const MEMBERSHIP_SETTLE: Duration = ms(5_000);
const STATUS_THROTTLE: Duration = ms(250);
/// How long somebody sends without a key we know before it counts as lost.
const KEY_LOST: Duration = ms(5_000);
/// The wait after asking for a lost key; it doubles with every try.
const ASK_AGAIN: Duration = ms(10_000);
const MAX_ASKS: u32 = 4;
/// A retry finishes the attempt before it only while the server still takes
/// that one: 120 s less the 30 s at which the client gives it up.
const SAME_ATTEMPT: Duration = ms(80_000);
const RETRY_REKEY_MAX: Duration = ms(2_000);

/// The monotonic and the wall clock at one moment.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    pub mono: Instant,
    pub wall_ms: u64,
}

impl Clock {
    pub fn now() -> Self {
        let wall = SystemTime::now().duration_since(UNIX_EPOCH);
        Self {
            mono: Instant::now(),
            wall_ms: wall.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        }
    }
}

/// What a key belongs to: a voice channel or one private call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaScope {
    Channel(i64),
    Call(String),
}

impl MediaScope {
    fn wire(&self) -> MediaControlScope {
        let (scope_type, id) = match self {
            Self::Channel(id) => (CHANNEL_SCOPE_TYPE, id.to_string()),
            Self::Call(id) => (CALL_MEDIA_SCOPE_TYPE, id.clone()),
        };
        MediaControlScope {
            scope_type: scope_type.to_owned(),
            id,
        }
    }

    /// The voice channel a control is for.
    pub(crate) fn channel_of(event: &MediaKeyEvent) -> Option<Self> {
        let scope = Self::Channel(event.scope.id.parse().ok()?);
        (scope.valid() && scope.wire() == event.scope).then_some(scope)
    }

    fn valid(&self) -> bool {
        match self {
            // The largest integer the web client represents exactly.
            Self::Channel(id) => (1..=(1 << 53) - 1).contains(id),
            Self::Call(id) => {
                id.len() <= 128
                    && id.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            }
        }
    }
}

/// One session in the member list the voice UI shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterMember {
    pub client_id: String,
    pub unique_id: String,
    /// The session's Olm device; empty when it cannot take part.
    pub media_device: String,
    pub scope: MediaScope,
    pub invisible: bool,
    pub nickname: String,
}

/// This session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub client_id: String,
    pub principal: String,
    pub device: String,
}

/// Account and device.
type Id = (String, String);

/// A device that gets this session's keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Recipient {
    pub principal: String,
    pub device: String,
    #[serde(rename = "clientID")]
    pub client_id: String,
    pub nickname: String,
}

impl Recipient {
    fn id(&self) -> Id {
        (self.principal.clone(), self.device.clone())
    }
}

fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic())
}

/// The other media devices in `scope`, sorted, one entry per device. Members
/// the user cannot see never get a key.
pub fn recipients_of(
    roster: &[RosterMember],
    own: &Identity,
    scope: &MediaScope,
) -> Vec<Recipient> {
    let each = recipients_of_each(roster, own, scope);
    let seen: BTreeMap<Id, Recipient> = each.map(|r| (r.id(), r)).collect();
    seen.into_values().collect()
}

/// The same, one entry per session.
fn recipients_of_each<'a>(
    roster: &'a [RosterMember],
    own: &'a Identity,
    scope: &'a MediaScope,
) -> impl Iterator<Item = Recipient> + 'a {
    roster
        .iter()
        .filter(move |m| {
            m.scope == *scope
                && !m.invisible
                && !m.client_id.is_empty()
                && m.client_id != own.client_id
                && m.media_device != own.device
                && valid_id(&m.media_device)
                && valid_id(&m.unique_id)
        })
        .map(|m| Recipient {
            principal: m.unique_id.clone(),
            device: m.media_device.clone(),
            client_id: m.client_id.clone(),
            nickname: m.nickname.clone(),
        })
}

/// Whether `scope` has a member that was not in it before.
pub(crate) fn someone_joined(
    before: &[RosterMember],
    after: &[RosterMember],
    scope: &MediaScope,
) -> bool {
    let listens = |m: &&RosterMember| m.scope == *scope && !m.invisible;
    let same = |a: &RosterMember, b: &RosterMember| {
        (&a.client_id, &a.unique_id, &a.media_device)
            == (&b.client_id, &b.unique_id, &b.media_device)
    };
    after
        .iter()
        .filter(listens)
        .any(|a| !before.iter().filter(listens).any(|b| same(a, b)))
}

/// Digest of a set of devices, compared between members as a warning.
pub fn membership_digest<'a>(devices: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let lines: BTreeSet<String> = devices
        .into_iter()
        .map(|(principal, device)| format!("{principal}\n{device}\n"))
        .collect();
    let mut hash = Sha256::new();
    lines.iter().for_each(|line| hash.update(line));
    URL_SAFE_NO_PAD.encode(hash.finalize())
}

/// The successor keys of one epoch. One-way: they never reveal `keys`.
pub fn ratchet_keys(keys: &SlotKeys) -> SlotKeys {
    std::array::from_fn(|i| {
        let mut out = Zeroizing::new([0; 32]);
        let info = format!("{RATCHET_INFO}|{}", Slot::ALL[i].as_str());
        Hkdf::<Sha256>::new(Some(&[0; 32]), &keys[i][..])
            .expand(info.as_bytes(), &mut out[..])
            .expect("32 bytes are within the HKDF limit");
        out
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireKeys {
    mic: Zeroizing<String>,
    cam: Zeroizing<String>,
    screen: Zeroizing<String>,
    screenaudio: Zeroizing<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireData {
    v: i64,
    client: String,
    session: String,
    kid: u8,
    members: String,
    n: u32,
    keys: WireKeys,
}

/// The validated content of a media-key control.
pub struct KeyControl {
    pub client: String,
    pub session: String,
    pub kid: u8,
    pub members: String,
    pub count: u32,
    pub keys: SlotKeys,
}

/// Validates a delivered control for `scope`. The error is the reason the
/// web client counts.
pub fn parse_control(
    event: &MediaKeyEvent,
    scope: &MediaScope,
) -> Result<KeyControl, &'static str> {
    if event.kind != MEDIA_KEY_CONTROL_KIND {
        return Err("kind");
    }
    if event.scope != scope.wire() {
        return Err("scope");
    }
    if !(1..=(1 << 53) - 1).contains(&event.epoch) {
        return Err("epoch");
    }
    let raw = event.data.as_ref().ok_or("data")?;
    let d: WireData = serde_json::from_str(raw.get()).map_err(|_| "data")?;
    if d.v != DATA_VERSION {
        return Err("version");
    }
    if !valid_id(&d.client)
        || !valid_id(&d.session)
        || d.kid > 15
        || d.members.len() > 64
        || !(1..=10_000).contains(&d.n)
    {
        return Err("data");
    }
    let decode = |text: &str| -> Option<Zeroizing<[u8; 32]>> {
        let bytes = Zeroizing::new(STANDARD.decode(text).ok()?);
        Some(Zeroizing::new(bytes.as_slice().try_into().ok()?))
    };
    let k = &d.keys;
    let keys = [&k.mic, &k.cam, &k.screen, &k.screenaudio].map(|text| decode(text));
    let [Some(mic), Some(cam), Some(screen), Some(audio)] = keys else {
        return Err("keys");
    };
    Ok(KeyControl {
        client: d.client,
        session: d.session,
        kid: d.kid,
        members: d.members,
        count: d.n,
        keys: [mic, cam, screen, audio],
    })
}

fn has_ratchet(session: &str) -> bool {
    session.split('.').skip(1).any(|tag| tag == RATCHET_FEATURE)
}

fn random<const N: usize>() -> Result<Zeroizing<[u8; N]>, String> {
    let mut out = Zeroizing::new([0; N]);
    getrandom::fill(&mut out[..]).map_err(|e| e.to_string())?;
    Ok(out)
}

fn new_session() -> Result<String, String> {
    let id = URL_SAFE_NO_PAD.encode(&random::<16>()?[..]);
    Ok(format!("{id}.{RATCHET_FEATURE}"))
}

fn uuid_v4() -> Result<String, String> {
    let mut b = random::<16>()?;
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let n = u128::from_be_bytes(*b);
    Ok(format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        n >> 96,
        n >> 80 & 0xffff,
        n >> 64 & 0xffff,
        n >> 48 & 0xffff,
        n & 0xffff_ffff_ffff
    ))
}

/// The highest epoch issued or accepted per device in this process, across
/// engines: a new engine never goes below it, even if the wall clock stepped
/// back. Accepted epochs count per server connection, because accounts and
/// devices mean something only on the server that named them.
static ISSUED: Mutex<BTreeMap<Id, u64>> = Mutex::new(BTreeMap::new());
static ACCEPTED: Mutex<BTreeMap<(String, Id), u64>> = Mutex::new(BTreeMap::new());

fn issued(id: &Id) -> u64 {
    let map = ISSUED.lock().unwrap_or_else(PoisonError::into_inner);
    map.get(id).copied().unwrap_or(0)
}

/// Holds controls that arrive before the engine runs in their scope, the
/// newest per scope and publisher device: the server may deliver a key for the
/// next channel before we hear that we were moved there.
#[derive(Default)]
pub struct KeyInbox {
    /// By sender, device, client and scope.
    pending: BTreeMap<(String, String, String, String), (Instant, MediaKeyEvent)>,
}

impl KeyInbox {
    fn fresh(event: &MediaKeyEvent, received: Instant, clock: Clock) -> bool {
        u64::try_from(event.expires_at).is_ok_and(|s| s.saturating_mul(1000) > clock.wall_ms)
            && clock.mono.saturating_duration_since(received)
                < Duration::from_secs(CONTROL_TTL_SECONDS)
    }

    pub fn receive(
        &mut self,
        event: MediaKeyEvent,
        scope: &MediaScope,
        clock: Clock,
    ) -> Result<(), &'static str> {
        self.pending.retain(|_, (at, e)| Self::fresh(e, *at, clock));
        let control = parse_control(&event, scope)?;
        if !valid_id(&event.sender) || !valid_id(&event.sender_device) {
            return Err("sender");
        }
        if !Self::fresh(&event, clock.mono, clock) {
            return Err("expired");
        }
        let key = (
            event.sender.clone(),
            event.sender_device.clone(),
            control.client,
            event.scope.id.clone(),
        );
        match self.pending.get(&key) {
            Some((_, old)) if old.epoch >= event.epoch => return Err("stale"),
            None if self.pending.len() >= MAX_PENDING
                || self.pending.keys().filter(|k| k.0 == key.0).count()
                    >= MAX_PENDING_PER_SENDER =>
            {
                return Err("pending-full");
            }
            _ => {}
        }
        self.pending.insert(key, (clock.mono, event));
        Ok(())
    }

    /// Takes everything for `scope` that has not expired.
    pub fn drain(&mut self, scope: &MediaScope, clock: Clock) -> Vec<MediaKeyEvent> {
        let scope = scope.wire();
        self.pending
            .extract_if(.., |_, (_, e)| e.scope == scope)
            .filter(|(_, (at, e))| Self::fresh(e, *at, clock))
            .map(|(_, (_, e))| e)
            .collect()
    }
}

/// Why a rekey runs; a pending reason is replaced only by an equal or higher
/// one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    Membership,
    Publication,
    Start,
    Renewal,
    Removal,
}

impl Reason {
    fn rank(self) -> u8 {
        match self {
            Self::Membership | Self::Publication => 1,
            Self::Start | Self::Renewal => 2,
            Self::Removal => 3,
        }
    }
}

/// One control to deliver. Report the outcome with [`KeyEngine::sent`].
pub struct KeySend {
    pub id: u64,
    pub request: MediaKeyRequest,
    /// Ends when the engine gave this delivery up or replaced its key.
    pub wanted: Weak<()>,
}

/// One of my epochs and who got it.
struct Material {
    kid: u8,
    keys: SlotKeys,
    members: String,
    count: usize,
    /// Every device that can derive this chain's later epochs.
    chain: BTreeSet<Id>,
    /// Devices that derived this epoch themselves.
    inherited: BTreeSet<Id>,
    ok: BTreeSet<Id>,
    failed: BTreeMap<Id, String>,
    /// Deliveries that may be unfinished on the server, by their logical ID.
    begun: BTreeMap<Id, (String, Instant)>,
}

impl Material {
    fn holds(&self, id: &Id) -> bool {
        self.ok.contains(id) || self.inherited.contains(id)
    }
}

/// The delivery of one epoch to some recipients.
struct Job {
    id: u64,
    epoch: u64,
    queue: VecDeque<Recipient>,
    in_flight: usize,
    expires_at: i64,
    data: Zeroizing<Vec<u8>>,
    /// Retry round; `None` for the first distribution.
    attempt: Option<u32>,
}

struct InFlight {
    job: u64,
    epoch: u64,
    recipient: Recipient,
    deadline: Instant,
    wanted: Option<Arc<()>>,
}

struct Removal {
    seq: u64,
    due_at: Instant,
    due: bool,
}

/// An epoch that is installed but not yet used.
struct Activation {
    epoch: u64,
    /// The epoch's place in the order of removals; later removals are not
    /// covered by it.
    created: u64,
    previous: u64,
    recipients: Vec<Recipient>,
    /// Covers a removal: activates at that removal's deadline at the latest.
    urgent: bool,
    started: Instant,
    settled: Option<Instant>,
}

struct Retry {
    epoch: u64,
    attempt: u32,
    at: Option<Instant>,
}

#[derive(Default)]
struct Publisher {
    principal: String,
    device: String,
    session: String,
    members: String,
    count: u32,
    announced: u64,
    installed: u64,
    /// The successor this device derived ahead of the sender's control.
    next: u64,
}

struct PendingControl {
    event: MediaKeyEvent,
    control: KeyControl,
    at: Instant,
}

/// State of my encryption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyState {
    Off,
    /// No epoch is active yet; own media is dropped.
    Keying,
    /// A removed device still holds the last epoch; own media is dropped.
    Paused,
    /// Encrypted, but some device did not get the key.
    Partial,
    Encrypted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyParticipant {
    #[serde(rename = "clientID")]
    pub client_id: String,
    /// It holds the key my media uses.
    pub sent: bool,
    /// I hold the key its media uses.
    pub received: bool,
    pub failed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyFailure {
    pub principal: String,
    pub device: String,
    #[serde(rename = "clientID")]
    pub client_id: String,
    pub reason: String,
}

/// Every per-recipient field refers to the active epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyStatus {
    pub state: KeyState,
    pub epoch: u64,
    pub recipients: usize,
    pub delivered: usize,
    pub waiting: usize,
    pub participants: Vec<KeyParticipant>,
    pub failed: Vec<KeyFailure>,
    pub key_holders: Vec<Recipient>,
    /// Clients whose authenticated member list differs from mine.
    pub membership_mismatch: Vec<String>,
    pub devices: usize,
    pub members: String,
    pub publishers: usize,
    pub error: String,
}

impl KeyStatus {
    pub fn off() -> Self {
        Self {
            state: KeyState::Off,
            epoch: 0,
            recipients: 0,
            delivered: 0,
            waiting: 0,
            participants: Vec::new(),
            failed: Vec::new(),
            key_holders: Vec::new(),
            membership_mismatch: Vec::new(),
            devices: 0,
            members: String::new(),
            publishers: 0,
            error: String::new(),
        }
    }
}

/// Distributes and installs the keys of one media session.
pub struct KeyEngine {
    crypto: MediaCrypto,
    own: Identity,
    own_id: Id,
    scope: MediaScope,
    connection: String,
    session: String,
    roster: Vec<RosterMember>,
    roster_at: Instant,
    recipients: Vec<Recipient>,

    epoch: u64,
    active: u64,
    kid: u8,
    active_recipients: Vec<Recipient>,
    material: BTreeMap<u64, Material>,
    seq: u64,

    reason: Option<Reason>,
    debounce: Option<Instant>,
    removal_debounce: bool,
    again: bool,
    activation: Option<Activation>,
    renew_at: Instant,
    removals: Vec<Removal>,
    paused: bool,
    run_failures: u32,
    run_retry: Option<Instant>,
    sender_retire: Vec<(Instant, u64)>,

    jobs: Vec<Job>,
    in_flight: HashMap<u64, InFlight>,
    outbox: VecDeque<KeySend>,
    next_id: u64,
    failed: BTreeMap<Id, Recipient>,
    retry: Option<Retry>,
    /// Devices that may hold a key of this session.
    keyed: HashSet<Id>,
    /// Devices whose delivery failed as revoked: never again recipients.
    revoked: HashSet<Id>,

    publishers: BTreeMap<String, Publisher>,
    pending: Vec<PendingControl>,
    grace: Vec<(Instant, String, u64)>,
    settle_at: Option<Instant>,
    mismatch: Vec<String>,

    status_at: Option<Instant>,
    error: String,
    ignored: BTreeMap<&'static str, u64>,

    /// Tries to get a lost key, per client: how many, and the last one.
    asks: BTreeMap<String, (u32, Instant)>,
    /// When the next try may run.
    ask_at: Instant,
}

impl KeyEngine {
    /// Starts keying. `connection` names the server connection whose controls
    /// this engine receives (the tab ID).
    pub fn start(
        own: Identity,
        scope: MediaScope,
        connection: &str,
        roster: Vec<RosterMember>,
        clock: Clock,
    ) -> Result<Self, String> {
        Self::with_crypto(MediaCrypto::new(), 0, own, scope, connection, roster, clock)
    }

    fn with_crypto(
        crypto: MediaCrypto,
        next_id: u64,
        own: Identity,
        scope: MediaScope,
        connection: &str,
        roster: Vec<RosterMember>,
        clock: Clock,
    ) -> Result<Self, String> {
        if !scope.valid()
            || own.client_id.is_empty()
            || !valid_id(&own.principal)
            || !valid_id(&own.device)
        {
            return Err("encrypted media needs a signed-in device".to_owned());
        }
        let own_id = (own.principal.clone(), own.device.clone());
        let session = new_session()?;
        let now = clock.mono;
        let mut engine = Self {
            crypto,
            recipients: recipients_of(&roster, &own, &scope),
            epoch: issued(&own_id),
            own,
            own_id,
            scope,
            connection: connection.to_owned(),
            session,
            roster,
            roster_at: now,
            active: 0,
            kid: 15,
            active_recipients: Vec::new(),
            material: BTreeMap::new(),
            seq: 0,
            reason: None,
            debounce: None,
            removal_debounce: false,
            again: false,
            activation: None,
            renew_at: now + RENEW,
            removals: Vec::new(),
            paused: false,
            run_failures: 0,
            run_retry: None,
            sender_retire: Vec::new(),
            jobs: Vec::new(),
            in_flight: HashMap::new(),
            outbox: VecDeque::new(),
            next_id,
            failed: BTreeMap::new(),
            retry: None,
            keyed: HashSet::new(),
            revoked: HashSet::new(),
            publishers: BTreeMap::new(),
            pending: Vec::new(),
            grace: Vec::new(),
            settle_at: Some(now + MEMBERSHIP_SETTLE),
            mismatch: Vec::new(),
            status_at: Some(now),
            error: String::new(),
            ignored: BTreeMap::new(),
            asks: BTreeMap::new(),
            ask_at: now,
        };
        engine.schedule(Reason::Start, Duration::ZERO, now);
        engine.handle_timeout(clock);
        Ok(engine)
    }

    /// Moves the same peer to another channel: every key of the old scope is
    /// forgotten before the new epochs start.
    pub fn rescope(
        self,
        scope: MediaScope,
        roster: Vec<RosterMember>,
        clock: Clock,
    ) -> Result<Self, String> {
        let mut crypto = self.crypto;
        crypto.forget_all();
        // Results of deliveries of the old scope still arrive: their numbers
        // must not come again.
        Self::with_crypto(
            crypto,
            self.next_id,
            self.own,
            scope,
            &self.connection,
            roster,
            clock,
        )
    }

    pub fn crypto(&mut self) -> &mut MediaCrypto {
        &mut self.crypto
    }

    pub fn identity(&self) -> &Identity {
        &self.own
    }

    pub fn scope(&self) -> &MediaScope {
        &self.scope
    }

    /// An invisible session must not send keys: it would hear nothing and
    /// reveal itself. The caller ends the media session.
    pub fn is_invisible(&self) -> bool {
        self.roster
            .iter()
            .any(|m| m.client_id == self.own.client_id && m.invisible)
    }

    /// Why received controls were not used, by reason.
    pub fn ignored(&self) -> &BTreeMap<&'static str, u64> {
        &self.ignored
    }

    // --- roster and schedule ---------------------------------------------

    pub fn set_roster(&mut self, roster: Vec<RosterMember>, clock: Clock) {
        let now = clock.mono;
        let old = std::mem::replace(&mut self.roster, roster);
        if self.is_invisible() {
            return;
        }
        self.roster_at = now;
        self.settle_at = Some(now + MEMBERSHIP_SETTLE);
        // Publishers that left, or whose device or channel changed, lose
        // their keys.
        let gone: Vec<String> = self
            .publishers
            .iter()
            .filter(|(client, p)| !self.bound(client, &p.principal, &p.device))
            .map(|(client, _)| client.clone())
            .collect();
        for client in gone {
            self.publishers.remove(&client);
            self.crypto.forget_receive(&client);
        }
        let named = |client: &String| self.roster.iter().any(|m| m.client_id == *client);
        self.asks.retain(|client, _| named(client));
        self.drain_pending(clock);
        let recipients = self.current_recipients();
        let ids: BTreeSet<Id> = recipients.iter().map(Recipient::id).collect();
        let before: BTreeSet<Id> = self.recipients.iter().map(Recipient::id).collect();
        // The new session of a device that is still listed has none of the
        // keys its old one got.
        let was_here = |r: &Recipient| {
            recipients_of_each(&old, &self.own, &self.scope)
                .any(|o| o.id() == r.id() && o.client_id == r.client_id)
        };
        let restarted = recipients_of_each(&self.roster, &self.own, &self.scope)
            .any(|r| before.contains(&r.id()) && !was_here(&r));
        if ids == before {
            self.recipients.clone_from(&recipients);
        }
        if restarted {
            self.schedule(Reason::Renewal, DEBOUNCE, now);
        }
        if ids != before {
            let removal = !before.is_subset(&ids);
            if removal {
                self.note_removal(now);
            }
            self.recipients = recipients;
            if removal {
                self.schedule(Reason::Removal, DEBOUNCE, now);
            } else {
                self.schedule(
                    Reason::Membership,
                    self.join_debounce(Reason::Membership),
                    now,
                );
            }
        }
        self.advance(clock);
    }

    /// Before the roster names somebody again whom only this device had left
    /// out: their key is gone here, and they do not know that. A new session
    /// makes everybody send theirs again.
    pub fn readmit(&mut self) {
        if let Ok(session) = new_session() {
            self.session = session;
        }
    }

    /// A local track started or stopped.
    pub fn publications_changed(&mut self, clock: Clock) {
        let delay = self.join_debounce(Reason::Publication);
        self.schedule(Reason::Publication, delay, clock.mono);
        self.advance(clock);
    }

    fn current_recipients(&self) -> Vec<Recipient> {
        let mut all = recipients_of(&self.roster, &self.own, &self.scope);
        all.retain(|r| !self.revoked.contains(&r.id()));
        all
    }

    fn is_recipient(&self, id: &Id) -> bool {
        self.recipients.iter().any(|r| r.id() == *id)
    }

    /// A rekey that switches at once goes out almost at once; one that waits
    /// for activation first collects close joins.
    fn join_debounce(&self, reason: Reason) -> Duration {
        let pending = match self.reason {
            Some(old) if old.rank() > reason.rank() => old,
            _ => reason,
        };
        let ids = self.recipients.iter().map(Recipient::id).collect();
        if self.active == 0 || self.can_ratchet(Some(pending), &ids) {
            JOIN_DEBOUNCE
        } else {
            DEBOUNCE
        }
    }

    fn schedule(&mut self, reason: Reason, delay: Duration, now: Instant) {
        if self.reason.is_none_or(|old| reason.rank() >= old.rank()) {
            self.reason = Some(reason);
        }
        // Later roster changes never postpone a removal.
        if self.removal_debounce {
            return;
        }
        self.removal_debounce = reason == Reason::Removal;
        self.debounce = Some(now + delay);
    }

    // --- removals ----------------------------------------------------------

    fn note_removal(&mut self, now: Instant) {
        self.seq += 1;
        self.removals.push(Removal {
            seq: self.seq,
            due_at: now + REMOVAL_BOUND,
            due: false,
        });
        // The removed device may hold an epoch that is still waiting: it is
        // dropped and the next one follows at once.
        if let Some(a) = self.activation.take_if(|a| !a.urgent) {
            self.discard(a.epoch, a.previous);
        }
    }

    /// Drops an epoch that never became active; the previous one stays.
    fn discard(&mut self, epoch: u64, previous: u64) {
        self.crypto.retire_one_send(&self.own.client_id, epoch);
        self.material.remove(&epoch);
        self.drop_outdated_sends();
        if self.epoch == epoch {
            self.failed.clear();
            self.retry = None;
            if previous != 0 {
                self.epoch = previous;
            }
            if let Some(old) = self.material.get(&self.epoch) {
                self.kid = old.kid;
            }
        }
        self.again = true;
    }

    fn removal_due(&mut self, now: Instant) {
        let mut reached = false;
        for r in &mut self.removals {
            if !r.due && r.due_at <= now {
                r.due = true;
                reached = true;
            }
        }
        // No epoch without that device is active yet: be silent until one is.
        if reached && self.active != 0 && !self.paused {
            self.crypto
                .retire_one_send(&self.own.client_id, self.active);
            self.paused = true;
            self.status_at = Some(now);
        }
    }

    // --- rekey -------------------------------------------------------------

    /// Starts due epochs until one waits for its activation.
    fn run(&mut self, clock: Clock) {
        if self.activation.is_some() {
            self.again = true;
            return;
        }
        loop {
            self.again = false;
            if let Err(error) = self.rekey(clock) {
                self.rekey_failed(error, clock.mono);
                return;
            }
            if self.activation.is_some() {
                return;
            }
            if !self.again {
                self.run_failures = 0;
                self.run_retry = None;
                return;
            }
        }
    }

    fn rekey_failed(&mut self, error: String, now: Instant) {
        self.error = error;
        self.again = false;
        self.status_at = Some(now);
        if !self.removals.is_empty() {
            let wait = ms(100 << self.run_failures.min(10)).min(RETRY_REKEY_MAX);
            self.run_failures += 1;
            self.run_retry = Some(now + wait);
        }
    }

    fn rekey(&mut self, clock: Clock) -> Result<(), String> {
        let now = clock.mono;
        self.seq += 1;
        let created = self.seq;
        let urgent = !self.removals.is_empty();
        let reason = self.reason.take();
        let previous = self.active;
        if self.is_invisible() {
            return Ok(());
        }
        self.recipients = self.current_recipients();
        let ids: BTreeSet<Id> = self.recipients.iter().map(Recipient::id).collect();
        let head = if self.can_ratchet(reason, &ids) {
            self.material.get(&previous)
        } else {
            None
        };
        let (epoch, kid, keys, chain, inherited) = if let Some(head) = head {
            let chain = head.chain.union(&ids).cloned().collect();
            (
                previous + 1,
                (head.kid + 1) % 16,
                ratchet_keys(&head.keys),
                chain,
                head.ok.clone(),
            )
        } else {
            // e+1 and its key slot are reserved for the successor receivers
            // derived, so a removed device has no key in the new slot at all.
            let epoch = (self.epoch + 2)
                .max(issued(&self.own_id) + 2)
                .max(clock.wall_ms);
            let keys = [random()?, random()?, random()?, random()?];
            (epoch, (self.kid + 2) % 16, keys, ids, BTreeSet::new())
        };
        let ratcheted = head.is_some();
        ISSUED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(self.own_id.clone(), epoch);
        self.crypto
            .set_send_keys(&self.own.client_id, epoch, kid, &keys, now)
            .map_err(|e| e.to_string())?;
        let own = (self.own.principal.as_str(), self.own.device.as_str());
        let members = membership_digest(
            self.recipients
                .iter()
                .map(|r| (r.principal.as_str(), r.device.as_str()))
                .chain([own]),
        );
        self.epoch = epoch;
        self.kid = kid;
        self.failed.clear();
        self.retry = None;
        self.material.insert(
            epoch,
            Material {
                kid,
                keys,
                members,
                count: self.recipients.len() + 1,
                chain,
                inherited,
                ok: BTreeSet::new(),
                failed: BTreeMap::new(),
                begun: BTreeMap::new(),
            },
        );
        self.activation = Some(Activation {
            epoch,
            created,
            previous,
            recipients: self.recipients.clone(),
            urgent,
            started: now,
            settled: self.recipients.is_empty().then_some(now),
        });
        self.distribute(epoch, self.recipients.clone(), None, clock);
        // Before the first epoch nobody can decrypt this sender, and every
        // listener already holds a ratcheted one: nothing to wait for.
        if previous == 0 || ratcheted {
            self.finish_activation(clock)?;
        }
        Ok(())
    }

    /// Whether the next epoch may be the active one's successor: only for a
    /// join or a publication change, and only while every device that ever
    /// held this chain is still a recipient and has derived the successor.
    fn can_ratchet(&self, reason: Option<Reason>, recipients: &BTreeSet<Id>) -> bool {
        if !matches!(reason, Some(Reason::Membership | Reason::Publication))
            || !self.removals.is_empty()
            || self.paused
            || self.active == 0
            || self.epoch != self.active
            || issued(&self.own_id) != self.active
        {
            return false;
        }
        self.material.get(&self.active).is_some_and(|head| {
            head.chain.iter().all(|id| {
                recipients.contains(id)
                    && !self.revoked.contains(id)
                    && head.ok.contains(id)
                    && self.ratchet_capable(id)
            })
        })
    }

    /// Every session the roster binds to that device announced support.
    fn ratchet_capable(&self, (principal, device): &Id) -> bool {
        let mut own = self
            .publishers
            .values()
            .filter(|p| p.principal == *principal && p.device == *device)
            .peekable();
        own.peek().is_some()
            && own.all(|p| has_ratchet(&p.session))
            && self
                .roster
                .iter()
                .filter(|m| {
                    m.scope == self.scope && m.unique_id == *principal && m.media_device == *device
                })
                .all(|m| self.publishers.contains_key(&m.client_id))
    }

    fn activation_at(&self, a: &Activation) -> Option<Instant> {
        if a.urgent {
            let covered = self.removals.iter().filter(|r| r.seq < a.created);
            let deadline = covered.map(|r| r.due_at).min();
            let settled = a.settled.map(|t| t + REMOVAL_ACTIVATE_DELAY);
            [deadline, settled].into_iter().flatten().min()
        } else {
            let limit = a.started + ACTIVATE_MAX_WAIT;
            Some(a.settled.map_or(limit, |t| t.min(limit)) + ACTIVATE_DELAY)
        }
    }

    fn finish_activation(&mut self, clock: Clock) -> Result<(), String> {
        let now = clock.mono;
        let Some(a) = self.activation.take() else {
            return Ok(());
        };
        // A device removed after this epoch was created may hold it, and its
        // deadline has passed: this epoch must never be used.
        if self.removals.iter().any(|r| r.due && r.seq > a.created) {
            self.discard(a.epoch, a.previous);
            return Ok(());
        }
        self.crypto.activate(a.epoch).map_err(|e| e.to_string())?;
        self.active = a.epoch;
        self.active_recipients = a.recipients;
        self.paused = false;
        self.error.clear();
        self.schedule_retry(a.epoch, now);
        self.material = self.material.split_off(&a.epoch);
        self.drop_outdated_sends();
        self.removals.retain(|r| r.seq > a.created);
        self.again |= !self.removals.is_empty();
        if a.previous != 0 {
            self.sender_retire.push((now + SENDER_RETIRE, a.previous));
        }
        self.status_at = Some(now);
        Ok(())
    }

    // --- delivery ----------------------------------------------------------

    fn distribute(
        &mut self,
        epoch: u64,
        recipients: Vec<Recipient>,
        attempt: Option<u32>,
        clock: Clock,
    ) {
        let Some(m) = self.material.get(&epoch) else {
            return;
        };
        let key = |slot: Slot| Zeroizing::new(STANDARD.encode(&m.keys[slot as usize][..]));
        let data = WireData {
            v: DATA_VERSION,
            client: self.own.client_id.clone(),
            session: self.session.clone(),
            kid: m.kid,
            members: m.members.clone(),
            n: u32::try_from(m.count).unwrap_or(u32::MAX),
            keys: WireKeys {
                mic: key(Slot::Mic),
                cam: key(Slot::Cam),
                screen: key(Slot::Screen),
                screenaudio: key(Slot::ScreenAudio),
            },
        };
        self.next_id += 1;
        self.jobs.push(Job {
            id: self.next_id,
            epoch,
            queue: recipients.into(),
            in_flight: 0,
            expires_at: i64::try_from(clock.wall_ms / 1000 + CONTROL_TTL_SECONDS)
                .unwrap_or(i64::MAX),
            data: Zeroizing::new(serde_json::to_vec(&data).expect("plain strings and numbers")),
            attempt,
        });
        self.pump(clock);
    }

    /// What still waits for its turn is not sent any more.
    fn drop_outdated_sends(&mut self) {
        for f in self.in_flight.values_mut() {
            if !self.material.contains_key(&f.epoch) {
                f.wanted = None;
            }
        }
    }

    /// Fills the send slots and closes finished jobs.
    fn pump(&mut self, clock: Clock) {
        let now = clock.mono;
        let mut at = 0;
        while at < self.jobs.len() {
            let epoch = self.jobs[at].epoch;
            // A dropped or replaced epoch is not worth delivering any more.
            if !self.material.contains_key(&epoch) {
                self.jobs[at].queue.clear();
            }
            while self.jobs[at].in_flight < CONCURRENCY {
                let Some(r) = self.jobs[at].queue.pop_front() else {
                    break;
                };
                if self.is_invisible() {
                    self.record(epoch, &r, Err("stopped".to_owned()), now);
                    continue;
                }
                if !self.is_recipient(&r.id()) {
                    continue;
                }
                let begun = self.material.get(&epoch).and_then(|m| m.begun.get(&r.id()));
                let logical_id = match begun
                    .filter(|(_, at)| now.saturating_duration_since(*at) < SAME_ATTEMPT)
                {
                    Some((id, _)) => id.clone(),
                    None => match uuid_v4() {
                        Ok(id) => {
                            if let Some(m) = self.material.get_mut(&epoch) {
                                m.begun.insert(r.id(), (id.clone(), now));
                            }
                            id
                        }
                        Err(e) => {
                            self.record(epoch, &r, Err(e), now);
                            continue;
                        }
                    },
                };
                let wanted = Arc::new(());
                self.next_id += 1;
                let job = &mut self.jobs[at];
                job.in_flight += 1;
                self.outbox.push_back(KeySend {
                    id: self.next_id,
                    request: MediaKeyRequest {
                        logical_id,
                        principal: r.principal.clone(),
                        device: r.device.clone(),
                        kind: MEDIA_KEY_CONTROL_KIND.to_owned(),
                        scope: self.scope.wire(),
                        epoch: i64::try_from(epoch).unwrap_or(i64::MAX),
                        expires_at: job.expires_at,
                        data: job.data.to_vec(),
                    },
                    wanted: Arc::downgrade(&wanted),
                });
                self.in_flight.insert(
                    self.next_id,
                    InFlight {
                        job: job.id,
                        epoch,
                        recipient: r,
                        deadline: now + SEND_TIMEOUT,
                        wanted: Some(wanted),
                    },
                );
            }
            if self.jobs[at].in_flight == 0 && self.jobs[at].queue.is_empty() {
                let job = self.jobs.remove(at);
                self.job_done(&job, now);
            } else {
                at += 1;
            }
        }
    }

    fn job_done(&mut self, job: &Job, now: Instant) {
        if job.epoch != self.epoch {
            return;
        }
        if let Some(attempt) = job.attempt {
            self.status_at = Some(now);
            self.retry = (!self.failed.is_empty()).then(|| Retry {
                epoch: job.epoch,
                attempt: attempt + 1,
                at: Some(now + (RETRY_FAILED * (attempt + 1)).min(MAX_RETRY_DELAY)),
            });
        } else if let Some(a) = self.activation.as_mut().filter(|a| a.epoch == job.epoch) {
            a.settled = Some(now);
        } else {
            self.status_at = Some(now);
            self.schedule_retry(job.epoch, now);
        }
    }

    /// The next control to deliver.
    pub fn poll_send(&mut self) -> Option<KeySend> {
        self.outbox.pop_front()
    }

    /// Reports a delivery: `Err` carries the failure code.
    pub fn sent(&mut self, id: u64, result: Result<(), String>, clock: Clock) {
        self.finish_send(id, result, clock);
        self.advance(clock);
    }

    fn finish_send(&mut self, id: u64, result: Result<(), String>, clock: Clock) {
        // A result after the timeout was already counted.
        let Some(sent) = self.in_flight.remove(&id) else {
            return;
        };
        if let Some(job) = self.jobs.iter_mut().find(|j| j.id == sent.job) {
            job.in_flight -= 1;
        }
        self.record(sent.epoch, &sent.recipient, result, clock.mono);
        self.pump(clock);
    }

    fn record(&mut self, epoch: u64, r: &Recipient, result: Result<(), String>, now: Instant) {
        let id = r.id();
        if let Some(m) = self.material.get_mut(&epoch) {
            match &result {
                Ok(()) => {
                    m.ok.insert(id.clone());
                    m.failed.remove(&id);
                }
                Err(reason) => {
                    m.failed.insert(id.clone(), reason.clone());
                    // After any other answer the attempt is over, or there is none.
                    if !matches!(
                        reason.as_str(),
                        "unavailable" | "timeout" | "limit" | "rate-limit" | "uncertain"
                    ) {
                        m.begun.remove(&id);
                    }
                }
            }
        }
        let status = now + STATUS_THROTTLE;
        self.status_at = Some(self.status_at.map_or(status, |t| t.min(status)));
        match result {
            Ok(()) => {
                self.keyed.insert(id.clone());
                if self.epoch == epoch {
                    self.failed.remove(&id);
                }
            }
            // Such a device could derive the next epoch itself: drop it and
            // start fresh. One that never held a key is only retried.
            Err(reason)
                if reason == "revoked"
                    || (reason == "untrusted_device" && self.keyed.contains(&id)) =>
            {
                self.failed.remove(&id);
                if self.revoked.insert(id.clone()) {
                    self.recipients.retain(|c| c.id() != id);
                    self.note_removal(now);
                    self.schedule(Reason::Removal, Duration::ZERO, now);
                }
            }
            Err(reason) => {
                // It may still have arrived.
                if reason == "timeout" {
                    self.keyed.insert(id.clone());
                }
                if self.epoch == epoch {
                    self.failed.insert(id, r.clone());
                    if self.active == epoch {
                        self.schedule_retry(epoch, now);
                    }
                }
            }
        }
    }

    /// One retry loop per epoch, never postponed once armed.
    fn schedule_retry(&mut self, epoch: u64, now: Instant) {
        if !self.failed.is_empty() && self.retry.as_ref().is_none_or(|r| r.epoch != epoch) {
            self.retry = Some(Retry {
                epoch,
                attempt: 1,
                at: Some(now + RETRY_FAILED),
            });
        }
    }

    fn retry_failed(&mut self, clock: Clock) {
        let Some(retry) = &mut self.retry else { return };
        retry.at = None;
        let (epoch, attempt) = (retry.epoch, retry.attempt);
        let again: Vec<Recipient> = self
            .failed
            .values()
            .filter(|r| self.is_recipient(&r.id()))
            .cloned()
            .collect();
        if epoch != self.epoch || again.is_empty() {
            self.retry = None;
        } else {
            self.distribute(epoch, again, Some(attempt), clock);
        }
    }

    // --- receiving ---------------------------------------------------------

    fn ignore(&mut self, reason: &'static str) -> Result<u64, &'static str> {
        *self.ignored.entry(reason).or_default() += 1;
        Err(reason)
    }

    /// Takes a delivered control. `Err("pending")` means the roster does not
    /// name that device yet.
    pub fn receive(&mut self, event: MediaKeyEvent, clock: Clock) -> Result<u64, &'static str> {
        let control = match parse_control(&event, &self.scope) {
            Ok(control) => control,
            Err(reason) => return self.ignore(reason),
        };
        if !valid_id(&event.sender) || !valid_id(&event.sender_device) {
            return self.ignore("sender");
        }
        if event.sender_device == self.own.device {
            return self.ignore("own");
        }
        let now = clock.mono;
        let result = if self.bound(&control.client, &event.sender, &event.sender_device) {
            self.apply(&event, control, now)
        } else {
            self.pending
                .retain(|p| now.saturating_duration_since(p.at) < PENDING);
            let line = |p: &PendingControl| {
                let e = &p.event;
                (
                    e.sender.clone(),
                    e.sender_device.clone(),
                    p.control.client.clone(),
                )
            };
            let new = PendingControl {
                event,
                control,
                at: now,
            };
            // Not only the newest: its publisher still sends under the one
            // before until everybody has it.
            let same =
                |p: &PendingControl| line(p) == line(&new) && p.event.epoch == new.event.epoch;
            if self.pending.iter().any(same) {
                return self.ignore("stale");
            }
            let theirs = |p: &PendingControl| p.event.sender == new.event.sender;
            if self.pending.iter().filter(|p| theirs(p)).count() >= MAX_PENDING_PER_SENDER {
                let oldest = self.pending.iter().position(theirs).expect("counted");
                self.pending.remove(oldest);
            }
            if self.pending.len() >= MAX_PENDING {
                return self.ignore("pending-full");
            }
            self.pending.push(new);
            Err("pending")
        };
        self.advance(clock);
        result
    }

    /// Members whose key got lost: they send, but nothing we can open.
    fn lost(&self) -> Vec<String> {
        let clients = self.crypto.unreadable_for(KEY_LOST);
        let sends_keys = |client: &&str| {
            let mut each = recipients_of_each(&self.roster, &self.own, &self.scope);
            each.any(|r| r.client_id == *client && !self.revoked.contains(&r.id()))
        };
        clients
            .filter(|c| self.asks.get(*c).is_none_or(|(n, _)| *n < MAX_ASKS))
            .filter(sends_keys)
            .map(str::to_owned)
            .collect()
    }

    /// Nobody repeats a control that was delivered and then lost. Every client,
    /// the web one too, sends its key again to a device with a new session.
    /// shortcut: all members answer, not only the one whose key is missing;
    /// add a request to the protocol if channels get so big that it matters.
    fn ask_for_lost_keys(&mut self, clock: Clock) {
        let now = clock.mono;
        if self.ask_at > now || self.is_invisible() {
            return;
        }
        // Forged frames, or a key alone, give no new tries: only a frame that
        // opened does, and only after a while.
        let crypto = &self.crypto;
        self.asks.retain(|client, (_, last)| {
            !crypto.opened(client) || now.saturating_duration_since(*last) < RENEW
        });
        let lost = self.lost();
        let tries = |c: &String| self.asks.get(c).map_or(0, |(n, _)| *n);
        let Some(tries) = lost.iter().map(tries).max() else {
            return;
        };
        // A renewal makes the whole room reply. Give slow initial deliveries
        // one extra interval, without spending a retry or waiting indefinitely.
        if !self.jobs.is_empty() && self.asks.is_empty() {
            for client in lost {
                self.asks.insert(client, (0, now));
            }
            self.ask_at = now + KEY_LOST;
            return;
        }
        self.ask_at = now + ASK_AGAIN * 2u32.pow(tries);
        let Ok(session) = new_session() else { return };
        tracing::debug!("asking again for the keys of {} members", lost.len());
        self.session = session;
        for client in lost {
            self.crypto.watch_again(&client);
            let ask = self.asks.entry(client).or_insert((0, now));
            *ask = (ask.0 + 1, now);
        }
        self.schedule(Reason::Renewal, DEBOUNCE, now);
    }

    /// The roster names this device for this client, in this scope.
    fn bound(&self, client: &str, principal: &str, device: &str) -> bool {
        self.roster
            .iter()
            .find(|m| m.client_id == client)
            .is_some_and(|m| {
                m.scope == self.scope
                    && !m.invisible
                    && !device.is_empty()
                    && m.unique_id == principal
                    && m.media_device == device
            })
    }

    fn drain_pending(&mut self, clock: Clock) {
        for p in std::mem::take(&mut self.pending) {
            if clock.mono.saturating_duration_since(p.at) >= PENDING {
                continue;
            }
            if self.bound(&p.control.client, &p.event.sender, &p.event.sender_device) {
                let _ = self.apply(&p.event, p.control, clock.mono);
            } else {
                self.pending.push(p);
            }
        }
    }

    fn apply(
        &mut self,
        event: &MediaKeyEvent,
        control: KeyControl,
        now: Instant,
    ) -> Result<u64, &'static str> {
        let epoch = event.epoch.unsigned_abs();
        // Replays, expired retries and reordered older controls never install
        // a key: one rising epoch line per sending device.
        let device: Id = (event.sender.clone(), event.sender_device.clone());
        {
            let mut lines = ACCEPTED.lock().unwrap_or_else(PoisonError::into_inner);
            let last = lines.entry((self.connection.clone(), device)).or_default();
            if epoch <= *last {
                drop(lines);
                return self.ignore("stale");
            }
            *last = epoch;
        }
        let client = control.client;
        let state = self.publishers.entry(client.clone()).or_default();
        let stale_next = std::mem::take(&mut state.next);
        if stale_next != 0 && stale_next != epoch {
            self.crypto.retire_one_receive(&client, stale_next);
        }
        if state.device != event.sender_device {
            *state = Publisher {
                principal: event.sender.clone(),
                device: event.sender_device.clone(),
                ..Publisher::default()
            };
        }
        // A restarted session on the same device lost my keys.
        let restarted = !state.session.is_empty() && state.session != control.session;
        state.session = control.session;
        state.members = control.members;
        state.count = control.count;
        state.announced = epoch;
        let previous = state.installed;
        let status = now + STATUS_THROTTLE;
        self.status_at = Some(self.status_at.map_or(status, |t| t.min(status)));
        self.settle_at = Some(now + MEMBERSHIP_SETTLE);
        if self
            .crypto
            .set_receive_keys(&client, epoch, control.kid, &control.keys, now)
            .is_err()
        {
            // No slot may use a partly installed epoch.
            self.crypto.retire_one_receive(&client, epoch);
            return self.ignore("install");
        }
        state.installed = epoch;
        if previous != 0 {
            // Installing already retired what is older than MAX_EPOCHS keys.
            let mut theirs = self.grace.iter().filter(|g| g.1 == client);
            if theirs.clone().count() >= MAX_EPOCHS {
                let oldest = theirs.next().map(|g| g.2);
                self.grace.retain(|g| g.1 != client || Some(g.2) != oldest);
            }
            self.grace
                .push((now + SWITCH_GRACE, client.clone(), previous));
        }
        // Derive the successor now, so a join on the sender's side switches
        // without a gap here. A fresh epoch retires it.
        if has_ratchet(&state.session) {
            state.next = epoch + 1;
            let _ = self.crypto.set_receive_keys(
                &client,
                epoch + 1,
                (control.kid + 1) % 16,
                &ratchet_keys(&control.keys),
                now,
            );
        }
        self.status_at = Some(now);
        if restarted {
            self.schedule(Reason::Renewal, DEBOUNCE, now);
        }
        Ok(epoch)
    }

    /// The account whose device delivered the key this client's media uses,
    /// or `None` while there is none or the roster changed.
    pub fn verified_publisher(&self, client: &str) -> Option<&str> {
        let p = self.publishers.get(client)?;
        (p.installed != 0 && self.bound(client, &p.principal, &p.device))
            .then_some(p.principal.as_str())
    }

    fn check_membership(&mut self, now: Instant) {
        if now.saturating_duration_since(self.roster_at) < MEMBERSHIP_SETTLE {
            return;
        }
        let own = membership_digest(
            self.roster
                .iter()
                .filter(|m| m.scope == self.scope && !m.invisible && !m.media_device.is_empty())
                .map(|m| (m.unique_id.as_str(), m.media_device.as_str())),
        );
        let mismatch: Vec<String> = self
            .publishers
            .iter()
            .filter(|(_, p)| !p.members.is_empty() && p.members != own)
            .map(|(client, _)| client.clone())
            .collect();
        if mismatch != self.mismatch {
            self.mismatch = mismatch;
            self.status_at = Some(now);
        }
    }

    // --- status ------------------------------------------------------------

    /// The status when it changed since the last call.
    pub fn poll_status(&mut self, now: Instant) -> Option<KeyStatus> {
        self.status_at.take_if(|at| *at <= now)?;
        Some(self.status())
    }

    pub fn status(&self) -> KeyStatus {
        let tally = self.material.get(&self.active);
        let holds = |id: &Id| tally.is_some_and(|t| t.holds(id));
        let failure = |id: &Id| tally.and_then(|t| t.failed.get(id)).filter(|_| !holds(id));
        let current: Vec<&Recipient> = self
            .active_recipients
            .iter()
            .filter(|r| self.is_recipient(&r.id()))
            .collect();
        let holders: Vec<Recipient> = current
            .iter()
            .filter(|r| holds(&r.id()))
            .map(|&r| r.clone())
            .collect();
        let failed: Vec<KeyFailure> = current
            .iter()
            .filter_map(|r| {
                Some(KeyFailure {
                    principal: r.principal.clone(),
                    device: r.device.clone(),
                    client_id: r.client_id.clone(),
                    reason: failure(&r.id())?.clone(),
                })
            })
            .collect();
        let ready = |client: &str| {
            let p = self.publishers.get(client);
            p.is_some_and(|p| p.announced != 0 && p.installed == p.announced)
        };
        KeyStatus {
            state: if self.active == 0 {
                KeyState::Keying
            } else if self.paused {
                KeyState::Paused
            } else if failed.is_empty() {
                KeyState::Encrypted
            } else {
                KeyState::Partial
            },
            epoch: self.active,
            recipients: current.len(),
            delivered: holders.len(),
            waiting: current.len() - holders.len() - failed.len(),
            // Keys go to devices; rows and tiles are per client.
            participants: recipients_of_each(&self.roster, &self.own, &self.scope)
                .map(|r| KeyParticipant {
                    sent: holds(&r.id()),
                    received: ready(&r.client_id),
                    failed: failure(&r.id()).is_some(),
                    client_id: r.client_id,
                })
                .collect(),
            failed,
            key_holders: holders,
            membership_mismatch: self.mismatch.clone(),
            devices: self.recipients.len(),
            members: tally.map(|t| t.members.clone()).unwrap_or_default(),
            publishers: self.publishers.len(),
            error: self.error.clone(),
        }
    }

    // --- time --------------------------------------------------------------

    /// When [`Self::handle_timeout`] must be called next.
    pub fn poll_timeout(&self) -> Instant {
        let retry = self.retry.as_ref().and_then(|r| r.at);
        let activation = self.activation.as_ref().and_then(|a| self.activation_at(a));
        [
            self.debounce,
            self.run_retry,
            self.settle_at,
            self.status_at,
            (!self.is_invisible() && !self.lost().is_empty()).then_some(self.ask_at),
            retry,
            activation,
        ]
        .into_iter()
        .flatten()
        .chain(self.removals.iter().filter(|r| !r.due).map(|r| r.due_at))
        .chain(self.in_flight.values().map(|f| f.deadline))
        .chain(self.sender_retire.iter().map(|(at, _)| *at))
        .chain(self.grace.iter().map(|(at, ..)| *at))
        .fold(self.renew_at, Instant::min)
    }

    pub fn handle_timeout(&mut self, clock: Clock) {
        let now = clock.mono;
        self.removal_due(now);
        let late: Vec<u64> = self
            .in_flight
            .iter()
            .filter(|(_, f)| f.deadline <= now)
            .map(|(&id, _)| id)
            .collect();
        for id in late {
            self.finish_send(id, Err("timeout".to_owned()), clock);
        }
        for (_, epoch) in self.sender_retire.extract_if(.., |(at, _)| *at <= now) {
            self.crypto.retire_send(&self.own.client_id, epoch);
        }
        for (_, client, epoch) in self.grace.extract_if(.., |(at, ..)| *at <= now) {
            self.crypto.retire_receive(&client, epoch);
        }
        if self.renew_at <= now {
            self.renew_at = now + RENEW;
            self.schedule(Reason::Renewal, Duration::ZERO, now);
        }
        if self.settle_at.take_if(|at| *at <= now).is_some() {
            self.check_membership(now);
        }
        self.ask_for_lost_keys(clock);
        if self
            .retry
            .as_ref()
            .is_some_and(|r| r.at.is_some_and(|at| at <= now))
        {
            self.retry_failed(clock);
        }
        self.advance(clock);
    }

    /// Runs whatever became possible: activations and pending rekeys.
    fn advance(&mut self, clock: Clock) {
        let now = clock.mono;
        let due = self
            .activation
            .as_ref()
            .and_then(|a| self.activation_at(a))
            .is_some_and(|at| at <= now);
        if due && let Err(error) = self.finish_activation(clock) {
            self.rekey_failed(error, now);
        }
        let mut run = self.again && self.activation.is_none();
        if self.debounce.take_if(|at| *at <= now).is_some() {
            self.removal_debounce = false;
            run = true;
        }
        if self.run_retry.take_if(|at| *at <= now).is_some() {
            run = true;
        }
        if run {
            self.run(clock);
        }
        self.pump(clock);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_publisher_cannot_pile_up_key_changes() {
        let scope = MediaScope::Channel(5);
        let member = |n: u8| RosterMember {
            client_id: format!("c{n}"),
            unique_id: format!("grace-u{n}"),
            media_device: format!("d{n}"),
            scope: scope.clone(),
            invisible: false,
            nickname: String::new(),
        };
        let own = Identity {
            client_id: "c1".to_owned(),
            principal: "grace-u1".to_owned(),
            device: "d1".to_owned(),
        };
        let mut clock = Clock::now();
        let roster = vec![member(1), member(2), member(3)];
        let mut e = KeyEngine::start(own, scope.clone(), "grace", roster, clock).unwrap();
        let text = STANDARD.encode([7; 32]);
        let install = |e: &mut KeyEngine, n: u8, epoch: i64| {
            let event = json!({
                "sender": format!("grace-u{n}"), "sender_device": format!("d{n}"),
                "kind": MEDIA_KEY_CONTROL_KIND, "scope": scope.wire(),
                "epoch": epoch, "expires_at": 0,
                "data": {
                    "v": 1, "client": format!("c{n}"), "session": "s", "kid": epoch % 16,
                    "members": "", "n": 1,
                    "keys": { "mic": text, "cam": text, "screen": text, "screenaudio": text },
                },
            });
            let event = serde_json::from_value(event).unwrap();
            assert_eq!(e.receive(event, clock), Ok(epoch.unsigned_abs()));
        };
        install(&mut e, 3, 1);
        install(&mut e, 3, 2);
        for epoch in 1..200 {
            install(&mut e, 2, epoch);
        }
        assert_eq!(e.grace.len(), MAX_EPOCHS + 1);
        let last = e.grace.iter().filter(|g| g.1 == "c2").map(|g| g.2).max();
        assert_eq!(last, Some(198));
        clock.mono += SWITCH_GRACE;
        e.handle_timeout(clock);
        assert!(e.grace.is_empty());
    }
}
