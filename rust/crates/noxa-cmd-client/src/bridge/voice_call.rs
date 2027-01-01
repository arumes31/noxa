//! Private calls. Media only ever starts after this user pressed start or
//! accept here; what the server reports can end a call, but not begin one.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use noxa_client::app::E2eeAppHook;
use noxa_client::e2ee::{ERR_DM_IDENTITY_CHANGED, ERR_DM_IDENTITY_SUBSTITUTED};
use noxa_client::runtime::ConnManager;
use noxa_client::runtime::private_calls::{private_call, stop_private_call};
use noxa_client_media::call::{self, CallConfig, CallEnd, CallEvent, CallHandle};
use noxa_client_media::link::{ConnCallLink, ConnLink, PinnedCallKeys};
use noxa_client_media::{Codec, Slot};
use noxa_netproto::{
    CALL_STATE_ELSEWHERE, CallParticipant, CallRequest, CallSession, CallSignal, MSG_CALL_REQUEST,
};
use noxa_ui::ToastTone;
use serde_json::Value;

use super::voice_session::{
    Actor, Note, Notice, Place, Session, Target, connection_name, message, reason_text,
};

const POLL: Duration = Duration::from_secs(2);
/// The key of the contact may be missing for a while.
const NUMBER_RETRY: Duration = Duration::from_secs(10);
/// Signals that came before our media was ready.
const MAX_WAITING: usize = 64;
const MAX_VERSIONS: usize = 256;
const TITLE: &str = "Private call";
/// The revision of a call that is over for us.
const OVER: i64 = i64::MAX;

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct CallView {
    pub camera: Option<Instant>,
    pub id: String,
    /// We are being called and have not answered.
    pub incoming: bool,
    /// Nobody else has answered yet.
    pub waiting: bool,
    pub conversation: String,
    /// The other participants, by unique ID.
    pub peers: Vec<String>,
    /// To compare with the contact, in calls between two.
    pub safety_number: Option<String>,
    /// Where its mark is stored (`E2eeDiagnostics::comparison`).
    pub comparison: String,
    pub seconds: u64,
}

struct Call {
    session: CallSession,
    cm: Arc<ConnManager>,
    uid: String,
    polled: Instant,
    polling: bool,
    waiting: Vec<CallSignal>,
    safety_number: Option<CallNumber>,
    number_asked: Instant,
    connected: Option<Instant>,
}

impl Call {
    fn me(&self) -> Option<&CallParticipant> {
        self.session.participant(&self.uid)
    }

    fn accepted(&self) -> impl Iterator<Item = &CallParticipant> {
        let people = self.session.participants.iter();
        people.filter(|p| p.state == "accepted")
    }
}

/// The number to compare with `peer` and the key of its mark.
pub(super) struct CallNumber {
    peer: String,
    number: String,
    comparison: String,
}

#[derive(Default)]
pub(super) struct Calls {
    current: Option<Call>,
    starting: bool,
    starting_camera: Option<Instant>,
    accepted_camera: Option<(String, Instant)>,
    versions: HashMap<String, i64>,
    consent: HashSet<String>,
    /// Goes out with the next status.
    pub(super) notice: Option<Notice>,
}

impl Calls {
    pub(super) fn busy(&self) -> bool {
        self.current.is_some()
    }

    pub(super) fn id(&self) -> Option<&str> {
        self.current.as_ref().map(|call| call.session.id.as_str())
    }

    pub(super) fn user_of(&self, client: &str) -> Option<String> {
        let people = &self.current.as_ref()?.session.participants;
        let person = people.iter().find(|p| p.client_id == client)?;
        Some(person.unique_id.clone())
    }

    fn remember(&mut self, id: &str, revision: i64) {
        if self.versions.len() >= MAX_VERSIONS && !self.versions.contains_key(id) {
            self.versions.clear();
            self.consent.clear();
            // The running call keeps its consent.
            if let Some(call) = &self.current {
                self.versions
                    .insert(call.session.id.clone(), call.session.revision);
            }
        }
        self.versions.insert(id.to_owned(), revision);
    }

    /// A call that was stopped here never gets consent again.
    fn grant(&mut self, id: &str) -> bool {
        self.versions.get(id) != Some(&OVER) && {
            self.consent.insert(id.to_owned());
            true
        }
    }
}

impl Actor {
    pub(super) fn blocked(&self, uid: &str) -> bool {
        self.settings.blocked_users.iter().any(|b| b == uid)
    }

    fn blocked_users(&self) -> HashSet<String> {
        self.settings.blocked_users.iter().cloned().collect()
    }

    fn name(&self, uid: &str) -> String {
        let nickname = self.roster.nickname(uid);
        nickname.unwrap_or_else(|| uid.chars().take(12).collect())
    }

    /// The user confirmed leaving the voice channel, if there was one.
    pub(super) fn start_call(
        &mut self,
        target: String,
        conversation: String,
        camera: Option<Instant>,
    ) {
        if self.calls.busy() || self.calls.starting {
            let text = "Finish your current private call first.".to_owned();
            self.tell(TITLE, text, ToastTone::Warn);
            return;
        }
        if !target.is_empty() && self.blocked(&target) {
            let text = "You blocked this user.".to_owned();
            self.tell(TITLE, text, ToastTone::Warn);
            return;
        }
        self.calls.starting_camera = camera;
        self.request_call(CallRequest {
            action: "start".to_owned(),
            target,
            conversation_id: conversation,
            ..CallRequest::default()
        });
    }

    pub(super) fn accept_call(&mut self, id: &str) {
        let ringing = self.calls.current.as_ref().is_some_and(|call| {
            call.session.id == id && call.me().is_some_and(|me| me.state == "ringing")
        });
        if !ringing || self.calls.starting || !self.calls.grant(id) {
            return;
        }
        self.calls.starting_camera = None;
        self.request_call(CallRequest {
            action: "accept".to_owned(),
            id: id.to_owned(),
            ..CallRequest::default()
        });
    }

    fn request_call(&mut self, request: CallRequest) {
        let (Some(cm), Some(app)) = (self.cm(), self.app.upgrade()) else {
            self.tell(TITLE, "Not connected.".to_owned(), ToastTone::Error);
            return;
        };
        self.calls.starting = true;
        let leave = self.me().is_some_and(|me| me.channel_id > 0);
        let (tab, login, notes) = (self.tab.clone(), self.login, self.notes.clone());
        tokio::spawn(async move {
            let result = async {
                if leave {
                    app.join_channel_for_tab(&tab, 0).await?;
                }
                let result = private_call(&cm, request).await?;
                result
                    .call
                    .ok_or_else(|| "invalid call response".to_owned())
            };
            let result = result.await;
            if let Err(mpsc_error) = notes.send(Note::CallStarted(login, Arc::clone(&cm), result))
                && let Note::CallStarted(_, _, Ok(call)) = mpsc_error.0
            {
                let _ = stop_private_call(&cm, &call.id).await;
            }
        });
    }

    /// `cm` is the connection the call was asked for on.
    pub(super) fn call_started(
        &mut self,
        login: u64,
        cm: Arc<ConnManager>,
        call: Result<CallSession, String>,
    ) {
        if login != self.login {
            // The tab changed meanwhile; nobody is here for this call.
            if let Ok(call) = call {
                tokio::spawn(async move { stop_private_call(&cm, &call.id).await });
            }
            return;
        }
        self.calls.starting = false;
        let camera = self.calls.starting_camera.take();
        match call {
            Ok(call) => {
                if self.calls.grant(&call.id) {
                    self.calls.accepted_camera = camera.map(|time| (call.id.clone(), time));
                    // News of this call may have come before the consent.
                    let newer = self.calls.current.as_ref().map(|c| c.session.clone());
                    self.apply_call(call);
                    if let Some(newer) = newer {
                        self.apply_call(newer);
                    }
                }
            }
            Err(error) => {
                // The server does not say which of these it is.
                let why = if error.contains("no available participants") {
                    "This person is not available, or may not take calls on this server."
                } else {
                    &error
                };
                self.tell(TITLE, format!("Call failed: {why}"), ToastTone::Error);
            }
        }
    }

    /// Asks the server for the current state of a call.
    pub(super) fn fetch_call(&mut self, id: &str) {
        let Some(cm) = self.cm() else {
            return;
        };
        let (id, login, notes) = (id.to_owned(), self.login, self.notes.clone());
        tokio::spawn(async move {
            let request = CallRequest {
                action: "get".to_owned(),
                id: id.clone(),
                ..CallRequest::default()
            };
            let result = private_call(&cm, request).await;
            let call =
                result.and_then(|r| r.call.ok_or_else(|| "invalid call response".to_owned()));
            let _ = notes.send(Note::CallState(login, id, call));
        });
    }

    pub(super) fn call_state(&mut self, id: &str, call: Result<CallSession, String>) {
        if let Some(current) = &mut self.calls.current
            && current.session.id == id
        {
            current.polling = false;
        }
        match call {
            Ok(call) => self.apply_call(call),
            Err(error) => tracing::debug!(%error, "private call state"),
        }
    }

    pub(super) fn poll_call(&mut self, now: Instant) {
        let in_channel = self.me().is_some_and(|me| me.channel_id > 0);
        let Some(call) = &mut self.calls.current else {
            return;
        };
        if now.duration_since(call.polled) < POLL {
            return;
        }
        call.polled = now;
        if in_channel && call.me().is_some_and(|me| me.state == "accepted") {
            self.end_call(true);
        } else if !std::mem::replace(&mut call.polling, true) {
            let id = call.session.id.clone();
            self.fetch_call(&id);
        }
        if let Some(call) = &mut self.calls.current
            && call.safety_number.is_none()
            && now.duration_since(call.number_asked) >= NUMBER_RETRY
        {
            call.number_asked = now;
            self.find_safety_number();
        }
    }

    fn apply_call(&mut self, session: CallSession) {
        let seen = self.calls.versions.get(&session.id).copied().unwrap_or(0);
        if session.revision < seen || seen == OVER {
            return;
        }
        let over = session.ended_at != 0;
        let revision = if over { OVER } else { session.revision };
        self.calls.remember(&session.id, revision);
        let Some(cm) = self.cm() else {
            return;
        };
        let uid = cm.session_snapshot().unique_id;
        let ours = self.calls.id() == Some(session.id.as_str());
        let state = session.participant(&uid).map(|me| me.state.clone());
        let state = state.as_deref().unwrap_or_default();
        if over || !matches!(state, "accepted" | "ringing") {
            if ours {
                let rang = self
                    .calls
                    .current
                    .as_ref()
                    .is_some_and(|c| c.me().is_some_and(|me| me.state == "ringing"));
                if state == CALL_STATE_ELSEWHERE && rang {
                    let text = "Answered on another device.".to_owned();
                    self.tell(TITLE, text, ToastTone::Info);
                }
                // The server knows already.
                self.end_call(false);
            }
            return;
        }
        let ringing = state == "ringing";
        if ringing && (self.blocked(&session.caller) || (self.calls.busy() && !ours)) {
            self.calls.remember(&session.id, OVER);
            tokio::spawn(async move { stop_private_call(&cm, &session.id).await });
            return;
        }
        if self.calls.busy() && !ours {
            // We were called while our own call was being set up.
            if self.calls.consent.contains(&session.id) {
                self.calls.remember(&session.id, OVER);
                tokio::spawn(async move { stop_private_call(&cm, &session.id).await });
            }
            return;
        }
        if let Some(call) = &mut self.calls.current {
            let before = peers(call);
            call.session = session;
            if peers(call) != before {
                // The number belongs to one contact, not to the call.
                call.safety_number = None;
                call.number_asked = Instant::now();
                self.find_safety_number();
            }
        } else {
            if ringing {
                self.calls.notice = Some(Notice::IncomingCall {
                    id: session.id.clone(),
                    name: self.name(&session.caller),
                    caller: session.caller.clone(),
                });
            }
            self.calls.current = Some(Call {
                session,
                cm,
                uid,
                polled: Instant::now(),
                polling: false,
                waiting: Vec::new(),
                safety_number: None,
                number_asked: Instant::now(),
                connected: None,
            });
            self.find_safety_number();
        }
        self.call_media(ringing);
    }

    /// Starts or updates the media: only with consent, and when somebody
    /// else is there.
    fn call_media(&mut self, ringing: bool) {
        let blocked = self.blocked_users();
        let Some(call) = &self.calls.current else {
            return;
        };
        let id = &call.session.id;
        let place = Place::Call(id.clone());
        if self.session.as_ref().is_some_and(|s| s.place == place) {
            if let Some(Target::Call(handle)) =
                self.session.as_ref().and_then(|s| s.target.as_ref())
            {
                handle.set_call(call.session.clone(), blocked);
                self.call_tracks();
            }
            return;
        }
        if ringing || call.accepted().count() < 2 || !self.calls.consent.contains(id) {
            return;
        }
        self.end_session();
        self.session = Some(Session::new(place));
        self.boot();
    }

    /// The secure channel of this login is ready, the call's media can start.
    pub(super) fn start_call_media(&mut self, link: ConnLink) -> Option<CallHandle> {
        let blocked = self.blocked_users();
        let hooks = self.hooks.clone()?;
        let call = self.calls.current.as_mut()?;
        // Nobody is asked here about a changed identity: such a call is
        // refused until the contact was confirmed in the messages.
        let keys = PinnedCallKeys::new(
            Arc::clone(&call.cm),
            Arc::clone(&hooks) as Arc<dyn E2eeAppHook>,
            Arc::clone(hooks.trust_store()),
            None,
        );
        let link = ConnCallLink::new(link, call.session.id.clone(), Arc::new(keys));
        let config = CallConfig {
            call: call.session.clone(),
            uid: call.uid.clone(),
            connection: connection_name(&self.tab, &call.cm),
            blocked,
            publish: vec![(Slot::Mic, Codec::Opus)],
        };
        let (handle, outputs) = call::start(Arc::new(link), config);
        for signal in call.waiting.drain(..) {
            handle.signal(signal);
        }
        let generation = self.generation;
        self.pump(outputs.events, outputs.frames, move |event| {
            Note::Call(generation, event)
        });
        self.call_tracks();
        Some(handle)
    }

    pub(super) fn call_signal(&mut self, data: &Value) {
        let Some(signal) = message::<CallSignal>(MSG_CALL_REQUEST, data) else {
            return;
        };
        let blocked = self.blocked(&signal.from);
        let handle = match self.session.as_ref().and_then(|s| s.target.clone()) {
            Some(Target::Call(handle)) => Some(handle),
            _ => None,
        };
        let Some(call) = &mut self.calls.current else {
            return;
        };
        if call.session.id != signal.call_id {
            return;
        }
        match handle {
            // It hears somebody blocked only about the connection that stays.
            Some(handle) => handle.signal(signal),
            None if blocked => {}
            None if call.waiting.len() < MAX_WAITING => call.waiting.push(signal),
            None => {}
        }
    }

    pub(super) fn call_event(&mut self, event: CallEvent) {
        match event {
            CallEvent::State { uid, state } => {
                if state == noxa_client_media::LinkState::Connecting {
                    // A new connection: it tells anew what is shared.
                    self.videos.shares.remove(&uid);
                }
                if let Some(session) = &mut self.session {
                    session.links.insert(uid, state);
                }
                self.shares_connected(state);
                self.call_tracks();
            }
            CallEvent::Keys(keys) => self.set_keys(keys),
            CallEvent::PeerMedia {
                uid,
                camera,
                screen,
            } => {
                self.videos.shares.insert(uid, (camera, screen));
                self.call_tracks();
            }
            CallEvent::KeyframeNeeded(slot) => self.keyframe_needed(slot),
            CallEvent::TargetBitrate {
                slot,
                bits_per_second,
            } => self.target_bitrate(slot, bits_per_second),
            CallEvent::Closed(end) => match end {
                CallEnd::Left => self.end_call(true),
                CallEnd::NoRelay => self.call_failed(
                    "Private calls need a TURN relay, and this server has none. Ask its administrator."
                        .to_owned(),
                ),
                CallEnd::PeerOutdated(uid) => self.call_failed(format!(
                    "{} needs to update noXa: private calls are now end-to-end encrypted.",
                    self.name(&uid)
                )),
                CallEnd::ConnectFailed(uid) => {
                    self.call_failed(format!("No connection to {}.", self.name(&uid)));
                }
                CallEnd::Signaling(error) => self.call_failed(refusal(&error)),
                CallEnd::Media(reason) => self.call_failed(reason_text(reason).to_owned()),
            },
        }
    }

    /// The clients and accounts of the others in the call.
    pub(super) fn call_people(&self) -> Vec<(String, String)> {
        let Some(call) = &self.calls.current else {
            return Vec::new();
        };
        let others = call.accepted().filter(|p| p.unique_id != call.uid);
        others
            .map(|p| (p.client_id.clone(), p.unique_id.clone()))
            .collect()
    }

    /// Everybody in the call may send voice, pictures and screen sound.
    fn call_tracks(&mut self) {
        self.sync_call_videos();
        let people = self.call_people();
        let tracks = people
            .iter()
            .flat_map(|(client, _)| {
                [Slot::Mic, Slot::ScreenAudio].map(|slot| (client.clone(), slot))
            })
            .collect();
        self.set_tracks(tracks);
    }

    /// The names of those in the call who are not reached.
    pub(super) fn call_missing(&self, session: &Session) -> Vec<String> {
        let Some(call) = &self.calls.current else {
            return Vec::new();
        };
        let others = call.accepted().map(|p| &p.unique_id);
        others
            .filter(|uid| {
                **uid != call.uid
                    && session.links.get(*uid) != Some(&noxa_client_media::LinkState::Connected)
            })
            .map(|uid| self.name(uid))
            .collect()
    }

    pub(super) fn call_failed(&mut self, why: String) {
        self.end_call(true);
        self.tell(TITLE, format!("Call failed: {why}"), ToastTone::Error);
    }

    /// Hangs up, declines or forgets the call. `leave`: also tell the server.
    pub(super) fn end_call(&mut self, leave: bool) {
        let Some(call) = self.calls.current.take() else {
            return;
        };
        let id = call.session.id.clone();
        self.calls.remember(&id, OVER);
        self.calls.consent.remove(&id);
        if matches!(
            self.session.as_ref().map(|s| &s.place),
            Some(Place::Call(_))
        ) {
            self.end_session();
        }
        if leave && call.session.ended_at == 0 {
            tokio::spawn(async move {
                if let Err(error) = stop_private_call(&call.cm, &id).await {
                    tracing::debug!(%error, "the call was not left on the server");
                }
            });
        }
    }

    /// The block list may have changed.
    pub(super) fn calls_settings_changed(&mut self) {
        let Some(call) = &self.calls.current else {
            return;
        };
        let ringing = call.me().is_some_and(|me| me.state == "ringing");
        if ringing && self.blocked(&call.session.caller) {
            self.end_call(true);
        } else {
            self.call_media(ringing);
        }
    }

    fn find_safety_number(&self) {
        let (Some(call), Some(hooks)) = (&self.calls.current, self.hooks.clone()) else {
            return;
        };
        let [peer] = &*peers(call) else {
            return;
        };
        let (peer, id, login) = (peer.clone(), call.session.id.clone(), self.login);
        let (cm, notes) = (Arc::clone(&call.cm), self.notes.clone());
        tokio::spawn(async move {
            if let Some((number, comparison)) = hooks.safety_number(&cm, &peer).await {
                let number = CallNumber {
                    peer,
                    number,
                    comparison,
                };
                let _ = notes.send(Note::SafetyNumber(login, id, number));
            }
        });
    }

    pub(super) fn safety_number(&mut self, login: u64, id: &str, number: CallNumber) {
        if login == self.login
            && let Some(call) = &mut self.calls.current
            && call.session.id == id
            && *peers(call) == [number.peer.clone()]
        {
            call.safety_number = Some(number);
        }
    }

    pub(super) fn call_view(&mut self) -> Option<CallView> {
        let connected = self.session.as_ref().is_some_and(|s| {
            matches!(s.place, Place::Call(_))
                && s.links
                    .values()
                    .any(|l| *l == noxa_client_media::LinkState::Connected)
        });
        let call = self.calls.current.as_mut()?;
        if connected && call.connected.is_none() {
            call.connected = Some(Instant::now());
        }
        let peers = peers(call);
        let number = call.safety_number.as_ref();
        let number = number.filter(|n| *peers == [n.peer.clone()]);
        Some(CallView {
            camera: self
                .calls
                .accepted_camera
                .as_ref()
                .filter(|(id, _)| id == &call.session.id)
                .map(|(_, time)| *time),
            id: call.session.id.clone(),
            incoming: call.me().is_some_and(|me| me.state == "ringing"),
            waiting: call.accepted().count() < 2,
            conversation: call.session.conversation_id.clone(),
            safety_number: number.map(|n| n.number.clone()),
            comparison: number.map_or_else(String::new, |n| n.comparison.clone()),
            peers,
            seconds: call.connected.map_or(0, |at| at.elapsed().as_secs()),
        })
    }
}

fn peers(call: &Call) -> Vec<String> {
    let people = call.session.participants.iter();
    people
        .filter(|p| p.unique_id != call.uid && matches!(p.state.as_str(), "accepted" | "ringing"))
        .map(|p| p.unique_id.clone())
        .collect()
}

fn refusal(error: &str) -> String {
    if error.contains(ERR_DM_IDENTITY_CHANGED) {
        "The identity key of this contact has changed, so the call was refused. Ask your contact on another way whether they use a new identity."
            .to_owned()
    } else if error.contains(ERR_DM_IDENTITY_SUBSTITUTED) {
        "The server offered a key that does not belong to this contact, so the call was refused."
            .to_owned()
    } else {
        error.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use noxa_client::e2ee::signed_e2e_key_record;
    use noxa_client::identity::Identity;
    use noxa_client::runtime::{
        ConnConfig, DialedStream, TransportKind, read_frame_async, write_frame_async,
    };
    use noxa_netproto::{
        CallResult, KeyRequest, KeyResponse, MSG_CALL_RESULT, MSG_KEY_RESPONSE, decode, encode,
    };

    use super::*;
    use crate::e2ee_hooks::HostE2eeHooks;

    #[test]
    fn a_call_stopped_here_never_gets_consent_again() {
        let mut calls = Calls::default();
        assert!(calls.grant("a"));
        calls.remember("a", OVER);
        calls.consent.remove("a");
        assert!(!calls.grant("a"));
        assert!(calls.consent.is_empty());
        assert!(calls.grant("b"));
    }

    #[tokio::test]
    async fn a_failing_channel_does_not_decline_a_ringing_call() {
        let (mut actor, _) = super::super::voice_session::tests::actor();
        actor.session = Some(Session::new(Place::Channel(1)));
        actor.calls.current = Some(Call {
            session: CallSession::default(),
            cm: ConnManager::new(ConnConfig::default()),
            uid: "me".to_owned(),
            polled: Instant::now(),
            polling: false,
            waiting: Vec::new(),
            safety_number: None,
            number_asked: Instant::now(),
            connected: None,
        });
        actor.fail("no sound".to_owned());
        assert!(actor.calls.busy());
        let error = actor.session.as_ref().and_then(Session::error);
        assert_eq!(error, Some("no sound"));

        // The media of the call itself.
        actor.session = Some(Session::new(Place::Call(String::new())));
        actor.fail("no sound".to_owned());
        assert!(!actor.calls.busy() && actor.session.is_none());
    }

    #[tokio::test]
    async fn a_call_that_starts_after_a_tab_change_ends_on_its_own_server() {
        let connection = || {
            let cm = ConnManager::new(ConnConfig {
                heartbeat_interval: Duration::ZERO,
                ..ConnConfig::default()
            });
            let (client, server) = tokio::io::duplex(64 * 1024);
            cm.attach_stream(DialedStream {
                stream: Box::new(client),
                transport: TransportKind::TcpTls,
                remote_addr: None,
            });
            cm.configure_session_for_test("s", "c-me", "me", "d", "", Default::default());
            (cm, server)
        };
        let person = |uid: &str| CallParticipant {
            unique_id: uid.to_owned(),
            client_id: format!("c-{uid}"),
            state: "accepted".to_owned(),
            ..CallParticipant::default()
        };
        let session = CallSession {
            id: "late".to_owned(),
            caller: "me".to_owned(),
            revision: 1,
            participants: vec![person("me"), person("ben")],
            ..CallSession::default()
        };
        let (old, mut old_server) = connection();
        let (new, mut new_server) = connection();
        let (mut actor, _) = super::super::voice_session::tests::actor();
        actor.cm = Some(new);
        let login = actor.login;
        actor.login += 1;
        actor.call_started(login, old, Ok(session.clone()));

        for action in ["get", "leave"] {
            let frame = read_frame_async(&mut old_server);
            let frame = tokio::time::timeout(Duration::from_secs(5), frame).await;
            let request: CallRequest = decode(Some(&frame.expect(action).unwrap())).unwrap();
            assert_eq!((&*request.action, &*request.id), (action, "late"));
            let result = CallResult {
                action: action.to_owned(),
                call: Some(session.clone()),
                ..CallResult::default()
            };
            let answer = encode(MSG_CALL_RESULT, &result).unwrap();
            write_frame_async(&mut old_server, &answer).await.unwrap();
        }
        assert!(!actor.calls.busy());
        let other = read_frame_async(&mut new_server);
        let other = tokio::time::timeout(Duration::from_millis(100), other).await;
        assert!(other.is_err(), "the server of the other tab was asked");
    }

    #[tokio::test]
    async fn a_missing_safety_number_is_asked_for_again() {
        let ben = Identity::generate("ben").unwrap();
        let cm = ConnManager::new(ConnConfig {
            heartbeat_interval: Duration::ZERO,
            identity: Some(Identity::generate("me").unwrap()),
            ..ConnConfig::default()
        });
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        cm.attach_stream(DialedStream {
            stream: Box::new(client),
            transport: TransportKind::TcpTls,
            remote_addr: None,
        });
        cm.configure_session_for_test("127.0.0.1", "c", "me", "d", "", Default::default());
        let person = |uid: &str| CallParticipant {
            unique_id: uid.to_owned(),
            state: "accepted".to_owned(),
            ..CallParticipant::default()
        };
        let (mut actor, _) = super::super::voice_session::tests::actor();
        let dir = std::env::temp_dir().join(format!("noxa-number-{}", std::process::id()));
        let fence = noxa_client::identity_local_data::DeletionFence::new();
        actor.hooks = Some(HostE2eeHooks::new(&dir, Arc::new(fence)));
        let (notes, mut noted) = tokio::sync::mpsc::unbounded_channel();
        actor.notes = notes;
        let start = Instant::now();
        actor.calls.current = Some(Call {
            session: CallSession {
                id: "call".to_owned(),
                participants: vec![person("me"), person("ben")],
                ..CallSession::default()
            },
            cm,
            uid: "me".to_owned(),
            polled: start,
            polling: true,
            waiting: Vec::new(),
            safety_number: None,
            number_asked: start,
            connected: None,
        });
        // The first question is answered without a key, the second with one.
        actor.find_safety_number();
        for key in ["", &signed_e2e_key_record(&ben, "ben").unwrap()] {
            let asked = tokio::time::timeout(Duration::from_secs(5), read_frame_async(&mut server));
            asked.await.expect("asked for the key").unwrap();
            let answer = KeyResponse {
                unique_id: "ben".to_owned(),
                public_key: key.to_owned(),
                ..KeyResponse::default()
            };
            let answer = encode(MSG_KEY_RESPONSE, &answer).unwrap();
            write_frame_async(&mut server, &answer).await.unwrap();
            if key.is_empty() {
                actor.poll_call(start + POLL);
                let early = read_frame_async(&mut server);
                let early = tokio::time::timeout(Duration::from_millis(100), early).await;
                assert!(early.is_err(), "asked again at once");
                actor.poll_call(start + NUMBER_RETRY);
            }
        }
        let note = tokio::time::timeout(Duration::from_secs(5), noted.recv()).await;
        let Ok(Some(Note::SafetyNumber(login, id, number))) = note else {
            panic!("no number");
        };
        let same = || CallNumber {
            peer: number.peer.clone(),
            number: number.number.clone(),
            comparison: number.comparison.clone(),
        };
        actor.safety_number(login + 1, &id, same());
        assert_eq!(actor.call_view().unwrap().safety_number, None);
        actor.safety_number(login, &id, same());
        let view = actor.call_view().unwrap();
        assert_eq!(view.safety_number.unwrap().split(' ').count(), 12);
        assert!(!view.comparison.is_empty());

        // The server puts somebody else into the same call: neither the number
        // of Ben nor a late answer about him counts for that person.
        let app = noxa_client::app::App::new();
        let cm = Arc::clone(&actor.calls.current.as_ref().unwrap().cm);
        actor.tab = app.register_tab_with_cm(cm, "127.0.0.1", "me", "", true);
        actor.app = Arc::downgrade(&app);
        for (revision, others) in [&["eve"][..], &["ben"], &["ben", "eve"], &["ben"]]
            .into_iter()
            .enumerate()
        {
            let people = std::iter::once("me").chain(others.iter().copied());
            actor.apply_call(CallSession {
                id: "call".to_owned(),
                revision: revision as i64 + 1,
                participants: people.map(person).collect(),
                ..CallSession::default()
            });
            let view = actor.call_view().unwrap();
            assert_eq!(view.peers, others);
            assert_eq!((view.safety_number, &*view.comparison), (None, ""));
            // Only a call between two has a number. A known key needs no question.
            if others == ["eve"] {
                let asked = read_frame_async(&mut server);
                let asked = tokio::time::timeout(Duration::from_secs(5), asked).await;
                let asked: KeyRequest = decode(Some(&asked.unwrap().unwrap())).unwrap();
                assert_eq!(asked.unique_id, "eve");
            }
            actor.safety_number(login, &id, same());
            let shown = actor.call_view().unwrap().safety_number.is_some();
            assert_eq!(shown, others == ["ben"], "{others:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_changed_contact_key_is_explained() {
        let text = refusal(&format!("call: {ERR_DM_IDENTITY_CHANGED}"));
        assert!(text.contains("has changed") && text.contains("refused"));
        assert_eq!(refusal("timeout"), "timeout");
    }
}
