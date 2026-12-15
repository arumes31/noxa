// Compare only membership the server already disclosed to this client.
export function captureChannelPresence(state) {
    return {
        scope: JSON.stringify([state.activeTabID, state.serverGeneration, state.sessionGeneration, state.myClientID]),
        selfID: state.myClientID, channelID: Number(state.myChannelID) || 0, replaying: !!state.replayingTabID,
        clients: new Map(state.clients.map(client => [client.client_id, { ...client, channel_id: Number(client.channel_id) || 0 }])),
        // Snapshot hints: why recent sessions ended, and who came back after a drop.
        departures: state.presenceDepartures || {},
        reconnected: state.presenceReconnected || new Set(),
        returned: state.presenceReturned || new Set(),
    };
}

// A member restarting into an update keeps its place: a quiet status, no sound.
const UPDATING_CUE = Object.freeze({ kind: 'updating', message: 'runtime.updatingUser', quiet: true });
// A member whose connection dropped keeps its place while it may resume.
const RECONNECTING_CUE = Object.freeze({ kind: 'reconnecting', message: 'runtime.reconnectingUser', quiet: true });
// A desktop dropped without a goodbye (lost_aloud) keeps its place too, but
// is announced like any lost connection, and its resume as a reconnect.
const LOST_KEPT_CUE = Object.freeze({ kind: 'leave', message: 'runtime.connectionLostUser', soundEvent: 'user_leave', speechEvent: 'user_connection_lost' });
const lostAloud = client => !!(client?.reconnecting && client.lost_aloud);
const keptCue = client => client?.updating ? UPDATING_CUE : lostAloud(client) ? LOST_KEPT_CUE : client?.reconnecting ? RECONNECTING_CUE : null;

/** The cue for a member leaving: a lost connection, a silent replacement, an update restart, or a plain leave. */
export function departureCue(reason, moved = false) {
    if (reason === 'replaced') return null; // the same device is already back on a new session
    if (reason === 'updating') return UPDATING_CUE;
    if (reason === 'reconnecting') return RECONNECTING_CUE;
    if (reason === 'connection_lost') {
        return { kind: 'leave', message: 'runtime.connectionLostUser', soundEvent: 'user_leave', speechEvent: 'user_connection_lost' };
    }
    if (reason === 'disconnected') {
        return { kind: 'leave', message: 'runtime.leftServer', soundEvent: 'user_leave', speechEvent: 'user_disconnected' };
    }
    return { kind: 'leave', message: moved ? 'runtime.movedOut' : 'runtime.left', soundEvent: 'user_leave', speechEvent: 'user_leave' };
}

/** The cue for a member arriving: a quiet return from an update, a reconnect after a lost connection, or a join. */
export function arrivalCue(reconnected, returned = false) {
    if (returned) return null; // back from an update: only its status clears
    return reconnected
        ? { kind: 'join', message: 'runtime.reconnectedUser', soundEvent: 'user_join', speechEvent: 'user_reconnected' }
        : { kind: 'join', message: 'runtime.joined', soundEvent: 'user_join', speechEvent: 'user_join' };
}

/**
 * Whether a live user_joined is a member back in its kept place (an update or
 * a resumed drop). It returns silently, and its move back into the channel is
 * quiet too: the returned mark is kept until keptPlaceMoveIn consumes it.
 */
export function keptPlaceReturn(state, event, now = Date.now()) {
    if (event.returned) {
        (state.presenceReturned ||= new Set()).add(event.client_id);
        (state.presenceReturnedAt ||= new Map()).set(event.client_id, now);
    }
    return !!(event.returned || event.resumed);
}

// The move back follows the return within seconds; a later move is an ordinary one.
const KEPT_PLACE_MOVE_MS = 15000;

/** Consumes a kept-place return: true once for its move back into the channel. */
export function keptPlaceMoveIn(state, clientID, now = Date.now()) {
    const at = state.presenceReturnedAt?.get(clientID);
    state.presenceReturnedAt?.delete(clientID);
    return !!state.presenceReturned?.delete(clientID) && (at === undefined || now - at <= KEPT_PLACE_MOVE_MS);
}

export function channelPresenceChanges(before, after) {
    if (!before || before.scope !== after.scope || before.replaying || after.replaying
        || !after.selfID || !after.channelID || before.channelID !== after.channelID
        || after.clients.get(after.selfID)?.channel_id !== after.channelID) return [];
    const changes = [];
    const lostReturns = new Set(); // devices of announced drops back on a new session
    for (const [id, client] of before.clients) {
        if (id === after.selfID || client.channel_id !== after.channelID) continue;
        const next = after.clients.get(id);
        if (next?.channel_id === after.channelID) {
            // The server keeps an updating or reconnecting member's place, marked
            // as such; a resumed session simply loses the mark, silently unless
            // its drop was announced.
            const kept = keptCue(next);
            if (kept && keptCue(client) !== kept) changes.push({ client, ...kept });
            else if (!kept && lostAloud(client)) changes.push({ client: next, ...arrivalCue(true) });
            continue;
        }
        if (lostAloud(client) && after.departures[id] === 'replaced' && client.unique_id) lostReturns.add(client.unique_id);
        // Its loss was already announced: the grace expiry ends it silently.
        if (lostAloud(client) && !next?.channel_id) continue;
        // A filtered snapshot can omit a private destination, so absence alone
        // does not prove disconnection: only the server's reason does.
        const cue = departureCue(after.departures[id], !!next?.channel_id);
        if (cue) changes.push({ client, ...cue });
    }
    for (const [id, client] of after.clients) {
        if (id === after.selfID || keptCue(client) || client.channel_id !== after.channelID || before.clients.get(id)?.channel_id === after.channelID) continue;
        const cue = lostReturns.has(client.unique_id) ? arrivalCue(true) : arrivalCue(after.reconnected.has(id), after.returned.has(id));
        if (cue) changes.push({ client, ...cue });
    }
    return changes;
}

// After the own connection comes back the roster refills; those arrivals are
// not news, so only "reconnected to the server" plays.
export const RECONNECT_SETTLE_MS = 8000;
// Members seen before the drop stay quiet when they reappear within this time.
export const RECONNECT_KNOWN_MS = 60000;

/** Remembers the members of the own channel when the connection drops. */
export function notePresenceDrop(state) {
    const channelID = Number(state.myChannelID) || 0;
    state.presenceBeforeDrop = new Set(state.clients
        .filter(client => channelID && Number(client.channel_id) === channelID && client.unique_id)
        .map(client => client.unique_id));
    state.presenceKnownUntil = 0;
    state.presenceQuietUntil = 0;
}

/** Starts the quiet period after the own connection is restored. */
export function notePresenceRestored(state, now = Date.now()) {
    state.presenceQuietUntil = now + RECONNECT_SETTLE_MS;
    state.presenceKnownUntil = now + RECONNECT_KNOWN_MS;
}

/**
 * Reports whether a presence cue belongs to rebuilding the roster after the
 * own reconnect: inside the settle window, or a member who was already there.
 */
export function presenceCueSuppressed(state, change, now = Date.now()) {
    const uid = change.client?.unique_id;
    // A remembered member's first return is consumed in either window, so a
    // later genuine leave and rejoin still announces.
    if (change.kind === 'join' && uid && now < (state.presenceKnownUntil || 0) && state.presenceBeforeDrop?.delete(uid)) return true;
    return now < (state.presenceQuietUntil || 0);
}

// A member whose connection drops again within this time is unstable: it is
// announced once, and its further drops and returns stay quiet.
export const UNSTABLE_REPEAT_MS = 120000;
// An unstable member counts as stable again after this long without a drop.
export const STABLE_AFTER_MS = 60000;

const flapScope = state => JSON.stringify([state.activeTabID, state.serverGeneration]);

/**
 * The cue to play for a presence change after the reconnect and flap checks,
 * or null to stay silent. A repeated drop becomes one "unstable connection"
 * announcement; drops and returns while unstable are quiet.
 */
export function presenceCue(state, change, now = Date.now()) {
    if (presenceCueSuppressed(state, change, now)) return null;
    // Replayed tab history is not news: it must not count as recent drops.
    if (state.replayingTabID) return change;
    const uid = change.client?.unique_id;
    const lost = change.speechEvent === 'user_connection_lost', back = change.speechEvent === 'user_reconnected';
    // Any other departure (a leave, a move out) is announced now, so a later
    // stable or left announcement for this member would be stale.
    if (uid && change.kind === 'leave' && !lost && !change.quiet) state.presenceFlaps?.delete(uid);
    if (!uid || (!lost && !back)) return change;
    const flaps = (state.presenceFlaps ||= new Map()), scope = flapScope(state), nickname = change.client.nickname;
    let flap = flaps.get(uid);
    if (flap && flap.scope !== scope) { flaps.delete(uid); flap = undefined; }
    if (back) return flap?.unstable ? null : change;
    const clientID = change.client.client_id, channelID = Number(state.myChannelID) || 0;
    if (flap && flap.channelID !== channelID) { flaps.delete(uid); flap = undefined; }
    if (flap?.unstable) { Object.assign(flap, { lostAt: now, nickname, clientID }); return null; }
    if (flap && now - flap.lostAt < UNSTABLE_REPEAT_MS) {
        Object.assign(flap, { unstable: true, lostAt: now, nickname, clientID });
        return { ...change, message: 'runtime.unstableUser' };
    }
    flaps.set(uid, { scope, channelID, lostAt: now, unstable: false, nickname, clientID });
    return change;
}

/**
 * Ends unstable states that have been quiet long enough: a member back in the
 * own channel is announced as stable; one the server reports gone, with the
 * server's departure reason. Absence alone proves nothing: a filtered roster
 * also omits a member who moved somewhere this client cannot see.
 */
export function settledFlaps(state, now = Date.now()) {
    const cues = [], scope = flapScope(state);
    for (const [uid, flap] of state.presenceFlaps || []) {
        // Announcements belong to the channel the drops happened in.
        if (flap.scope !== scope || flap.channelID !== (Number(state.myChannelID) || 0)) { state.presenceFlaps.delete(uid); continue; }
        if (now - flap.lostAt < (flap.unstable ? STABLE_AFTER_MS : UNSTABLE_REPEAT_MS)) continue;
        const devices = state.clients.filter(c => c.unique_id === uid && c.client_id !== state.myClientID);
        // Any device still dropped and in its kept place: wait for its return or expiry.
        if (flap.unstable && devices.some(c => c.reconnecting)) continue;
        const client = devices.find(c => c.client_id === flap.clientID)
            || devices.find(c => Number(c.channel_id) === Number(state.myChannelID)) || devices[0];
        state.presenceFlaps.delete(uid);
        if (!flap.unstable || !state.myChannelID) continue;
        if (client && Number(client.channel_id) === Number(state.myChannelID)) {
            cues.push({ client, kind: 'join', message: 'runtime.stableUser', soundEvent: 'user_join', speechEvent: 'user_reconnected' });
        } else if (!client) {
            const reason = state.presenceDepartures?.[flap.clientID];
            const cue = reason && departureCue(reason);
            if (cue && !cue.quiet) cues.push({ client: { client_id: flap.clientID, unique_id: uid, nickname: flap.nickname }, ...cue });
        }
    }
    return cues;
}
