import { quietRestore } from './update-announcement.js';
import { playAlert, prefetchSpokenNames } from "./sounds.js";
import { refreshUserAudio } from "./audio.js";
import * as chatUI from "./chat-ui.js";
import { t } from "./i18n.js";
import { capturePresenceScope, presenceIsCurrent, desiredPresence, restorePresenceOnActivity, setPresence } from "./presence.js";
import { $, channelCapacity, syncTrayVoice, state, reconcileSpatialVoice, expandMyBranch, renderTree, refreshPermissions } from "./main.js";
import { sysMsg } from "./main-chat.js";
import { ensureVoiceForChannel, refreshChannelAudio } from "./main-voice.js";

// (320) recordRecentChannel tracks the last 5 joined channels per server
// address in settings (debounced persist).
function recordRecentChannel(channelID) {
    const s = state.settings;
    if (!s || !channelID || !state.lastConnect) return;
    s.recent_channels = s.recent_channels || {};
    const key = state.lastConnect.addr;
    const list = [channelID, ...(s.recent_channels[key] || []).filter((x) => x !== channelID)];
    s.recent_channels[key] = list.slice(0, 5);
    debouncedSaveSettings();
}

// (320) recentChannels returns the current server's recent channel IDs.
function recentChannels() {
    if (!state.lastConnect || !state.settings?.recent_channels) return [];
    return state.settings.recent_channels[state.lastConnect.addr] || [];
}

// ---------------------------------------------------------------------------
// Presence: auto-away (308)
// ---------------------------------------------------------------------------

let idleTimer = null;
let activityRevision = 0;

// noteActivity resets the idle timer; after auto_away_minutes without input or speech
// the client sets itself away, restoring on the next activity.
let inputReportedAt = 0;

function noteActivity() {
    // Linked phones hold back notifications while this desktop is in use.
    if (Date.now() - inputReportedAt > 30000) {
        inputReportedAt = Date.now();
        try { void window.go?.main?.App?.ReportInputActivity?.()?.catch?.(() => {}); } catch { /* older binding */ }
    }
    const scope = capturePresenceScope();
    const revision = ++activityRevision;
    restorePresenceOnActivity(scope);
    if (idleTimer) clearTimeout(idleTimer);
    const minutes = state.settings?.auto_away_minutes ?? 15;
    if (minutes <= 0 || !scope.clientID) return;
    idleTimer = setTimeout(async () => {
        if (revision !== activityRevision || !presenceIsCurrent(scope) || desiredPresence()) return;
        if (await setPresence("away", "auto-away", scope, true)) sysMsg(t("runtime.autoAway", { minutes }));
    }, minutes * 60000);
}

// ---------------------------------------------------------------------------
// Connection quality pill (333) + reconnect timeline (332)
// ---------------------------------------------------------------------------

// qualityFromPing classifies the connection from the smoothed RTT: good
// <100ms, fair <250ms, poor above (no RTT yet = unknown).
// Snapshot & events
// ---------------------------------------------------------------------------

// (307) client_id -> channel_id at the time of user_left: going invisible and
// coming back is announced as leave+join, and user_joined has no channel.
// Only a returning client consumes its entry and the snapshot arrives once at
// login, so the map is capped: clients that leave for good would otherwise
// accumulate for the whole session.
const lastKnownChannel = new Map();
const LAST_CHANNEL_MAX = 200;

function actionSoundsSuppressed() {
    return !!state.replayingTabID;
}
// The own channel cue, silent while an update restores this session.
function playOwnChannelCue(event, options) {
    if (!quietRestore(state)) playAlert(event, options);
}

// syncOwnChannel makes channel ownership independent of whether the snapshot
// / user_moved event or the active-tab ClientID lookup finishes first.
function syncOwnChannel({ audible = true, ownMove } = {}) {
    reconcileSpatialVoice();
    void refreshPermissions();
    if (!state.myClientID) return;
    const me = state.clients.find((c) => c.client_id === state.myClientID);
    if (!me) return;
    state.myNickname = me.nickname || state.myNickname;
    state.myStatus = me.status || "";
    state.myPriority = !!me.priority_speaker;
    $("voice-prio").classList.toggle("active", state.myPriority);
    $("voice-prio").setAttribute("aria-pressed", String(state.myPriority));
    const channelID = Number(me.channel_id) || 0;
    if (state.myChannelID === channelID) {
        // Identity can resolve while journal replay is still muted. In that
        // ordering it has already recorded our initial channel, so replay_done
        // must flush the pending new-tab join from this equality branch.
        const initialCuePending = state.pendingInitialChannelCueTabID === state.activeTabID;
        if (initialCuePending && channelID > 0 && !actionSoundsSuppressed()) {
            playOwnChannelCue("channel_join");
            state.pendingInitialChannelCueTabID = "";
        }
        ensureVoiceForChannel();
        return;
    }
    const previousChannelID = state.myChannelID;
    state.myChannelID = channelID;
    syncTrayVoice();
    // Snapshot/identity reconciliation is not an explicit request to unmute.
    // In particular, recovering a server must retain deafen and its mute state.
    const initialCuePending = state.pendingInitialChannelCueTabID === state.activeTabID;
    let playedCue = false;
    if ((audible || initialCuePending) && !actionSoundsSuppressed()) {
        if (channelID > 0) {
            const forcedMove = ownMove?.forced === true && Number(ownMove.channel_id) === channelID;
            playOwnChannelCue(forcedMove ? "moved_by_admin" : "channel_join", { effect: previousChannelID > 0 ? "own_channel_switch" : "own_channel_join" });
            playedCue = true;
        } else if (previousChannelID > 0 && !state.channels.some(ch => ch.SystemKind === "home")) {
            playOwnChannelCue("channel_leave");
            playedCue = true;
        }
    }
    if (playedCue && initialCuePending) state.pendingInitialChannelCueTabID = "";
    expandMyBranch();
    refreshChannelAudio();
    chatUI.onMyChannelChanged();
    window.__noxaFiles?.onChannelChanged?.();
    renderTree();
    ensureVoiceForChannel();
    prefetchVisibleNames();
}

// Every visible online user's spoken name is fetched before any announcement:
// a departed session can no longer be fetched, and a first join should not
// say "user". Cached and in-flight names are skipped, so this runs on every
// roster change; my channel goes first, then voice channels.
function prefetchVisibleNames() {
    if (actionSoundsSuppressed()) return;
    const voice = new Set(state.channels.filter(ch => !ch.TextOnly).map(ch => ch.ChannelID));
    prefetchSpokenNames(state.clients.filter(client => client.client_id !== state.myClientID).map(client => [client,
        state.myChannelID > 0 && client.channel_id === state.myChannelID ? 2 : voice.has(client.channel_id) ? 1 : 0]));
}

// applyBlockAndContacts mutes blocked users locally and records contact
// nickname history from the fresh snapshot (317/318). Settings persist is
// debounced.
function applyBlockAndContacts() {
    const s = state.settings;
    if (!s) return;
    refreshUserAudio();
    let dirty = false;
    for (const contact of s.contacts || []) {
        const online = state.clients.find((c) => c.unique_id === contact.unique_id);
        if (!online || !online.nickname) continue;
        contact.nick_history = contact.nick_history || [];
        if (contact.nick_history[contact.nick_history.length - 1] !== online.nickname) {
            contact.nick_history.push(online.nickname);
            if (contact.nick_history.length > 8) contact.nick_history.shift();
            dirty = true;
        }
    }
    if (dirty) debouncedSaveSettings();
}

let saveSettingsTimer = null;

// debouncedSaveSettings persists settings at most once per 2s (318/320).
function debouncedSaveSettings() {
    if (saveSettingsTimer) clearTimeout(saveSettingsTimer);
    saveSettingsTimer = setTimeout(() => {
        if (state.settings) window.go.main.App.SaveSettings(state.settings);
    }, 2000);
}

function flattenChannel(node) {
    state.channels.push({
        ChannelID: node.ChannelID,
        ParentID: node.ParentID,
        Name: node.Name,
        HasIcon: !!node.HasIcon,
        Recording: !!node.Recording,
        // (304) lock icon — the field is read under both spellings so a json
        // tag on the server's Channel struct cannot silently drop the lock.
        HasPassword: !!(node.has_password ?? node.HasPassword),
        // Text channels (chat only, no voice) list in the sidebar's Text
        // section; older servers omit the field and every channel is voice.
        TextOnly: !!(node.text_only ?? node.TextOnly),
        SystemKind: node.SystemKind || "",
        Access: node.access || null,
        ClientCount: node.ClientCount || 0, // (303) [n/max]
        Topic: node.Topic || "",
        Description: node.Description || "",
        MaxClients: channelCapacity(node.MaxClients),
        OpusBitrate: node.OpusBitrate || 0,
        OpusFEC: !!node.OpusFEC,
        OpusDTX: !!node.OpusDTX,
        OpusStereo: !!node.OpusStereo,
        // (114) the snapshot marshals Go field names, so slow mode arrives as
        // SlowModeSeconds. Dropping it here is why the client could never show
        // or edit the rate limit it is subject to.
        SlowModeSeconds: node.SlowModeSeconds || 0,
        OrderIndex: node.OrderIndex || 0,
    });
    for (const c of node.clients || []) state.clients.push(c);
    for (const child of node.children || []) flattenChannel(child);
}

export { recordRecentChannel, recentChannels, noteActivity, lastKnownChannel, LAST_CHANNEL_MAX, actionSoundsSuppressed, playOwnChannelCue, syncOwnChannel, prefetchVisibleNames, applyBlockAndContacts, flattenChannel };
