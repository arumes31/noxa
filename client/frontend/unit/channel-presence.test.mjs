import test from 'node:test';
import assert from 'node:assert/strict';
import { captureChannelPresence, channelPresenceChanges, departureCue, keptPlaceMoveIn, keptPlaceReturn } from '../src/channel-presence.js';

const member = (id, channel_id = 7) => ({ client_id: id, nickname: id, channel_id });
const state = (clients, extra = {}) => ({ activeTabID: 'server-a', serverGeneration: 1, sessionGeneration: 1,
    myClientID: 'self', myChannelID: 7, clients: [member('self'), ...clients], ...extra });
const changes = (before, after) => channelPresenceChanges(captureChannelPresence(before), captureChannelPresence(after));

test('live membership snapshots use neutral departure speech without inferring a disconnect', () => {
    const before = state([member('disconnected'), member('left'), member('moved')]);
    const after = state([member('left', 0), member('moved', 8)]);
    assert.deepEqual(changes(before, after).map(change => [change.client.client_id, change.speechEvent]),
        [['disconnected', 'user_leave'], ['left', 'user_leave'], ['moved', 'user_leave']]);
});

test('joins notify only in the current channel; repeated or legacy-updated snapshots stay quiet', () => {
    const before = state([member('peer', 8), member('elsewhere', 9)]);
    const after = state([member('peer'), member('elsewhere', 10)]);
    assert.deepEqual(changes(before, after).map(change => [change.client.client_id, change.soundEvent]), [['peer', 'user_join']]);
    assert.deepEqual(changes(after, after), []);
    assert.deepEqual(changes(state([]), state([member('new')])).map(change => change.soundEvent), ['user_join']);
    assert.deepEqual(changes(state([member('elsewhere', 9)]), state([])), []);
});

test('initial snapshots, replay, reconnect, tab switches and own channel changes stay quiet', () => {
    const before = state([member('peer')]);
    assert.deepEqual(channelPresenceChanges(null, captureChannelPresence(before)), []);
    for (const extra of [{ activeTabID: 'server-b' }, { serverGeneration: 2 }, { sessionGeneration: 2 },
        { myClientID: 'new-self' }, { myChannelID: 8 }, { myChannelID: 0 }, { replayingTabID: 'server-a' }]) {
        assert.deepEqual(changes(before, state([], extra)), []);
    }
    assert.deepEqual(changes({ ...before, replayingTabID: 'server-a' }, state([])), []);
    assert.deepEqual(changes(before, state([], { clients: [] })), []);
});

test('membership comparison normalizes numeric channel IDs without mutating inputs', () => {
    const before = state([member('peer', '7')]);
    const after = state([member('peer', '8')]);
    assert.equal(changes(before, after)[0].speechEvent, 'user_leave');
    assert.equal(before.clients[1].channel_id, '7');
});


test('arrival uses the committed new token and departure retains the shared previous token', () => {
    const before = state([{ ...member('leaving'), presence_token: 'old-visit' }, { ...member('arriving', 8), presence_token: 'other-visit' }]);
    const after = state([{ ...member('leaving', 8), presence_token: 'next-visit' }, { ...member('arriving'), presence_token: 'new-visit' }]);
    const events = changes(before, after);
    assert.equal(events.find(change => change.client.client_id === 'leaving').client.presence_token, 'old-visit');
    assert.equal(events.find(change => change.client.client_id === 'arriving').client.presence_token, 'new-visit');
});


test('different destination visibility cannot change the spoken departure or its shared token', async () => {
    const { presenceSpeechKey, variedSpeechClip } = await import('../src/speech-variation.js');
    const before = state([{ ...member('peer'), presence_token: 'shared-visit' }]);
    const visible = changes(before, state([{ ...member('peer', 8), presence_token: 'next-visit' }]))[0];
    const restricted = changes(before, state([]))[0];
    assert.equal(visible.speechEvent, 'user_leave');
    assert.equal(restricted.speechEvent, 'user_leave');
    assert.equal(visible.soundEvent, restricted.soundEvent, 'identical preference gates regardless of destination visibility');
    assert.notEqual(visible.message, restricted.message, 'authorized local text can retain destination knowledge');
    const clip = change => variedSpeechClip(change.speechEvent, presenceSpeechKey(change.client, 7));
    assert.equal(clip(visible), clip(restricted));
});


test('arrival audio policy is identical whether the previous channel was visible or private', () => {
    const after = state([{ ...member('peer'), presence_token: 'new-visit' }]);
    const known = changes(state([member('peer', 8)]), after)[0];
    const unknown = changes(state([]), after)[0];
    assert.equal(known.soundEvent, 'user_join');
    assert.equal(unknown.soundEvent, 'user_join');
    assert.equal(known.speechEvent, unknown.speechEvent);
    assert.equal(known.client.presence_token, unknown.client.presence_token);
});

test('a lost connection and a reconnect use their own cues; a replaced session stays silent', () => {
    const before = state([member('dropped'), member('replaced'), member('left'), member('quit')]);
    const after = state([member('back')], {
        presenceDepartures: { dropped: 'connection_lost', replaced: 'replaced', quit: 'disconnected' },
        presenceReconnected: new Set(['back']),
    });
    assert.deepEqual(changes(before, after).map(change => [change.client.client_id, change.message, change.speechEvent]), [
        ['dropped', 'runtime.connectionLostUser', 'user_connection_lost'],
        // Without a reason the member may have moved to a channel this client cannot see.
        ['left', 'runtime.left', 'user_leave'],
        ['quit', 'runtime.leftServer', 'user_disconnected'],
        ['back', 'runtime.reconnectedUser', 'user_reconnected'],
    ]);
});

test('after the own reconnect only the server announcement plays while the roster refills', async () => {
    const { notePresenceDrop, notePresenceRestored, presenceCueSuppressed, RECONNECT_SETTLE_MS, RECONNECT_KNOWN_MS } = await import('../src/channel-presence.js');
    const s = state([{ ...member('peer'), unique_id: 'peer-uid' }, { ...member('other', 9), unique_id: 'other-uid' }]);
    notePresenceDrop(s);
    assert.deepEqual([...s.presenceBeforeDrop], ['peer-uid'], 'only members of the own channel are remembered');
    notePresenceRestored(s, 1000);
    const join = uid => ({ kind: 'join', client: { unique_id: uid } });
    assert.equal(presenceCueSuppressed(s, join('stranger'), 1000 + RECONNECT_SETTLE_MS - 1), true, 'the settle window is quiet');
    assert.equal(presenceCueSuppressed(s, join('peer-uid'), 1000 + RECONNECT_SETTLE_MS + 1), true, 'a member from before the drop reappears quietly');
    assert.equal(presenceCueSuppressed(s, join('peer-uid'), 1000 + RECONNECT_SETTLE_MS + 2), false, 'only once');
    assert.equal(presenceCueSuppressed(s, join('stranger'), 1000 + RECONNECT_SETTLE_MS + 1), false, 'a genuine join after the window announces');
    assert.equal(presenceCueSuppressed(s, { kind: 'leave', client: { unique_id: 'peer-uid' } }, 1000 + RECONNECT_KNOWN_MS - 1), false, 'leaves after the window announce');
    notePresenceDrop(s);
    s.presenceBeforeDrop.add('early-uid');
    notePresenceRestored(s, 3000);
    assert.equal(presenceCueSuppressed(s, join('early-uid'), 3001), true, 'a return inside the settle window is quiet');
    assert.equal(presenceCueSuppressed(s, join('early-uid'), 3000 + RECONNECT_SETTLE_MS + 1), false, 'and consumed, so a later rejoin announces');
    notePresenceDrop(s);
    s.presenceBeforeDrop.add('late-uid');
    notePresenceRestored(s, 5000);
    assert.equal(presenceCueSuppressed(s, join('late-uid'), 5000 + RECONNECT_KNOWN_MS + 1), false, 'the known set expires');
});

test('an updating member keeps its place quietly, returns silently, and expires into a plain leave', async () => {
    const { departureCue, arrivalCue } = await import('../src/channel-presence.js');
    const before = state([member('peer')]);
    const updating = state([{ ...member('peer'), updating: true }]);
    const quiet = changes(before, updating);
    assert.deepEqual(quiet.map(change => [change.client.client_id, change.kind, change.message, change.soundEvent, change.quiet]),
        [['peer', 'updating', 'runtime.updatingUser', undefined, true]]);
    assert.deepEqual(changes(updating, updating), [], 'the status is announced once');
    assert.deepEqual(changes(state([]), updating), [], 'a kept place is no arrival');

    const returned = state([member('peer-new')], { presenceDepartures: { peer: 'replaced' }, presenceReturned: new Set(['peer-new']) });
    assert.deepEqual(changes(updating, returned), [], 'a return clears the status without join or reconnect sounds');

    const expired = changes(updating, state([]));
    assert.deepEqual(expired.map(change => [change.kind, change.message, change.soundEvent]), [['leave', 'runtime.left', 'user_leave']]);

    assert.equal(departureCue('updating').quiet, true);
    assert.equal(departureCue('updating').soundEvent, undefined);
    assert.equal(arrivalCue(false, true), null);
    assert.equal(arrivalCue(true).speechEvent, 'user_reconnected');
});

test('a reconnecting member shows its own quiet badge and a resume under the same client ID is silent', async () => {
    const { departureCue } = await import('../src/channel-presence.js');
    const before = state([member('peer')]);
    const reconnecting = state([{ ...member('peer'), reconnecting: true }]);
    assert.deepEqual(changes(before, reconnecting).map(change => [change.kind, change.message, change.soundEvent, change.quiet]),
        [['reconnecting', 'runtime.reconnectingUser', undefined, true]]);
    assert.deepEqual(changes(reconnecting, reconnecting), [], 'announced once');
    assert.deepEqual(changes(state([]), reconnecting), [], 'a kept place is no arrival');
    assert.deepEqual(changes(reconnecting, state([member('peer')])), [], 'a resume clears the badge without sounds');
    const updating = state([{ ...member('peer'), updating: true }]);
    assert.deepEqual(changes(reconnecting, updating).map(change => change.kind), ['updating'], 'the label follows the server');
    assert.deepEqual(changes(reconnecting, state([])).map(change => change.kind), ['leave'], 'expiry is a plain leave');
    assert.equal(departureCue('reconnecting').quiet, true);
    assert.equal(departureCue('reconnecting').soundEvent, undefined);
});

test('a desktop dropped by its fast heartbeat is announced as lost, then reconnected once', () => {
    const peer = { ...member('peer'), unique_id: 'peer-uid' };
    const before = state([peer]);
    const lost = state([{ ...peer, reconnecting: true, lost_aloud: true }]);
    const cue = change => [change.client.client_id, change.kind, change.message, change.soundEvent, change.speechEvent, !!change.quiet];
    assert.deepEqual(changes(before, lost).map(cue),
        [['peer', 'leave', 'runtime.connectionLostUser', 'user_leave', 'user_connection_lost', false]]);
    assert.deepEqual(changes(lost, lost), [], 'announced once');
    assert.deepEqual(changes(lost, before).map(cue),
        [['peer', 'join', 'runtime.reconnectedUser', 'user_join', 'user_reconnected', false]], 'the resume is a reconnect');
    assert.deepEqual(changes(before, before), [], 'reconnected once');
    assert.deepEqual(changes(lost, state([])), [], 'no return: the expiry is silent, the loss was already announced');
    assert.deepEqual(changes(lost, state([], { presenceDepartures: { peer: 'left' } })), [], 'silent whatever the expiry reason');
    const newSession = state([{ ...peer, client_id: 'peer-2' }], { presenceDepartures: { peer: 'replaced' }, presenceReturned: new Set(['peer-2']) });
    assert.deepEqual(changes(lost, newSession).map(cue),
        [['peer-2', 'join', 'runtime.reconnectedUser', 'user_join', 'user_reconnected', false]], 'a return on a new session is one reconnect');
});

test('a kept-place return plays no join or move-in cue; a real leave still announces', () => {
    const live = {};
    // Back from an update with a new session, or resumed under the same ID.
    assert.equal(keptPlaceReturn(live, { client_id: 'peer', returned: true }), true);
    assert.equal(keptPlaceReturn(live, { client_id: 'other', resumed: true }), true);
    assert.equal(keptPlaceMoveIn(live, 'peer'), true, 'its move back into the channel is quiet');
    assert.equal(keptPlaceMoveIn(live, 'peer'), false, 'a later move announces again');
    assert.equal(keptPlaceMoveIn(live, 'other'), false);
    assert.equal(keptPlaceReturn(live, { client_id: 'new' }), false, 'an ordinary join announces');
    // A move long after the return is an ordinary one.
    keptPlaceReturn(live, { client_id: 'late', returned: true }, 1000);
    assert.equal(keptPlaceMoveIn(live, 'late', 1000 + 60000), false, 'a late move announces');
    // The kept place's departure is quiet; a window that expired is a real leave.
    for (const reason of ['updating', 'reconnecting']) assert.equal(departureCue(reason).quiet, true);
    assert.equal(departureCue(undefined).soundEvent, 'user_leave');
    assert.equal(departureCue(undefined).quiet, undefined);
    // Snapshot path: the ghost turns into the returned session silently.
    const ghost = { ...member('ghost'), updating: true };
    assert.deepEqual(changes(state([ghost]), state([member('peer')], { presenceDepartures: { ghost: 'replaced' }, presenceReturned: new Set(['peer']) })), []);
    assert.deepEqual(changes(state([member('peer')]), state([], { presenceDepartures: { peer: 'left' } })).map(change => change.soundEvent), ['user_leave']);
});

test('a flapping member is announced as unstable once, then as stable again', async () => {
    const { presenceCue, settledFlaps, UNSTABLE_REPEAT_MS, STABLE_AFTER_MS } = await import('../src/channel-presence.js');
    const daniel = { client_id: 'c1', unique_id: 'd-uid', nickname: 'Daniel', channel_id: 7 };
    const s = state([daniel]);
    const lost = { kind: 'leave', message: 'runtime.connectionLostUser', speechEvent: 'user_connection_lost', client: daniel };
    const back = { kind: 'join', message: 'runtime.reconnectedUser', speechEvent: 'user_reconnected', client: daniel };
    const msg = (cue) => cue?.message ?? null;
    assert.equal(msg(presenceCue(s, lost, 1000)), 'runtime.connectionLostUser', 'a first drop announces as before');
    assert.equal(msg(presenceCue(s, back, 2000)), 'runtime.reconnectedUser', 'and so does its return');
    assert.equal(msg(presenceCue(s, lost, 20000)), 'runtime.unstableUser', 'a repeat drop announces the unstable connection');
    assert.equal(presenceCue(s, back, 21000), null, 'returns while unstable are quiet');
    assert.equal(presenceCue(s, lost, 40000), null, 'and so are further drops');
    assert.equal(msg(presenceCue(s, { kind: 'join', message: 'runtime.joined', speechEvent: 'user_join', client: { unique_id: 'x' } }, 40001)), 'runtime.joined', 'other cues pass');
    assert.deepEqual(settledFlaps(s, 40000 + STABLE_AFTER_MS - 1), [], 'not stable yet');
    s.clients[1] = { ...daniel, reconnecting: true };
    assert.deepEqual(settledFlaps(s, 40000 + STABLE_AFTER_MS), [], 'still dropped: wait');
    s.clients[1] = daniel;
    assert.deepEqual(settledFlaps(s, 40000 + STABLE_AFTER_MS).map(c => [c.message, c.speechEvent]), [['runtime.stableUser', 'user_reconnected']]);
    assert.deepEqual(settledFlaps(s, 50000 + STABLE_AFTER_MS), [], 'announced once');
    const t0 = 200000;
    assert.equal(msg(presenceCue(s, lost, t0)), 'runtime.connectionLostUser', 'a later single drop announces normally');
    assert.equal(msg(presenceCue(s, lost, t0 + UNSTABLE_REPEAT_MS)), 'runtime.connectionLostUser', 'drops further apart are not unstable');
    presenceCue(s, lost, t0 + UNSTABLE_REPEAT_MS + 1);
    s.clients.splice(1, 1);
    const settleAt = t0 + UNSTABLE_REPEAT_MS + 1 + STABLE_AFTER_MS;
    assert.deepEqual(settledFlaps(s, settleAt), [], 'absent without a server reason (maybe a hidden channel): quiet');
    presenceCue(s, lost, t0 * 2 - 10); presenceCue(s, lost, t0 * 2 - 9);
    s.presenceDepartures = { c1: 'disconnected' };
    assert.deepEqual(settledFlaps(s, t0 * 2 - 9 + STABLE_AFTER_MS).map(c => [c.message, c.client.nickname]), [['runtime.leftServer', 'Daniel']], 'gone while unstable, per the server: left the server');
    s.presenceDepartures = {};
    presenceCue(s, lost, t0 * 2 - 5); presenceCue(s, lost, t0 * 2 - 4);
    presenceCue(s, { kind: 'leave', message: 'runtime.movedOut', speechEvent: 'user_leave', client: daniel }, t0 * 2 - 3);
    assert.deepEqual(settledFlaps(s, t0 * 2 + STABLE_AFTER_MS), [], 'an announced departure ends the unstable state');
    presenceCue(s, lost, t0 * 2); presenceCue(s, lost, t0 * 2 + 1);
    s.activeTabID = 'server-b';
    assert.deepEqual(settledFlaps(s, t0 * 3), [], 'another tab drops the state silently');
});

test('unstable state ignores replayed history, follows the own channel and waits for every device', async () => {
    const { presenceCue, settledFlaps, STABLE_AFTER_MS } = await import('../src/channel-presence.js');
    const desk = { client_id: 'c1', unique_id: 'u', nickname: 'X', channel_id: 7 };
    const phone = { client_id: 'c2', unique_id: 'u', nickname: 'X', channel_id: 7 };
    const lost = { kind: 'leave', message: 'runtime.connectionLostUser', speechEvent: 'user_connection_lost', client: desk };
    const replay = state([desk], { replayingTabID: 'server-a' });
    presenceCue(replay, lost, 1); presenceCue(replay, lost, 2);
    assert.equal(replay.presenceFlaps, undefined, 'replayed drops leave no flap state');

    const s = state([phone, { ...desk, reconnecting: true }]);
    presenceCue(s, lost, 1000);
    assert.equal(presenceCue(s, lost, 2000).message, 'runtime.unstableUser');
    assert.deepEqual(settledFlaps(s, 2000 + STABLE_AFTER_MS), [], 'the desktop is still dropped although the phone is fine');
    s.clients[2] = desk;
    assert.equal(settledFlaps(s, 2000 + STABLE_AFTER_MS)[0].client.client_id, 'c1', 'the device that dropped is announced');

    presenceCue(s, lost, 10000); presenceCue(s, lost, 11000);
    s.myChannelID = 8;
    assert.deepEqual(settledFlaps(s, 11000 + STABLE_AFTER_MS), [], 'after moving to another channel the old flap ends silently');
});
