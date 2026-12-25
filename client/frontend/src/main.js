import { consumeLocalChannelJoin, joinChannelLocally, settleLocalChannelJoinAt } from "./local-join-intent.js";
import { presenceSpeechKey } from "./speech-variation.js";
import { initMobileAnnouncement } from "./mobile-announcement.js";
import { initReadSync } from "./read-sync.js";
import { initWindowControls } from "./window-controls.js";
import { setStatusIcon } from "./icons.js";
import { createEncryptionTooltip } from "./encryption-tooltip.js";
import { compactMediaEncryptionStatus } from "./encryption-details.js";
import "./relay-renewal.js";
import { manageAvatarPlayback } from "./avatar-playback.js";
import { closeContextMenu } from "./context-menu.js";
import { createConnectionOverlay } from "./connection-overlay.js";
import { createShutdownNotice } from "./shutdown-notice.js";
import { initializeUpdateTransition, updateStartupBlocked, refreshUpdateTransition } from "./update-transition.js";
import "./update-transition.css";
import "./display-capture-lease.js";
import { handleDeepLink } from "./channel-invite-links.js";
import { createConnectionQuality } from './connection-quality.js';
import { createLoginMemory } from './login-memory.js';
import { createLoginFeedback, connectFailureCategory, loginFailure } from './login-errors.js';
import { describeDeniedError } from './permission-denied.js';
import { initLoginBackground } from './login-background.js';
import { createMicrophoneSenderOwner } from "./microphone-recovery.js";
import "./voice-priority.js";
import { createRemoteAudio } from './remote-audio.js';
import { startVoiceDiagnostics, noteVoiceActivity } from './voice-diagnostics.js';
import { updateMemberMediaIndicators } from "./member-media-indicator.js";
import { createVoiceRecovery } from './voice-recovery.js';
import { createVoiceTransportRecovery } from './voice-transport-recovery.js';
import { createHardwareRecoveryScheduler, createVideoReceiverRecovery } from './video-hardware-recovery.js';
import { createVideoSenderRecovery } from './video-sender-hardware-recovery.js';
import { createChannelTree } from './channel-tree.js';
import { arrivalCue, captureChannelPresence, channelPresenceChanges, departureCue, keptPlaceMoveIn, keptPlaceReturn, notePresenceDrop, presenceCue, settledFlaps } from './channel-presence.js';
import './update-announcement.js';
// noxa client frontend — voice ops console (vanilla JS).
// Wails bridge: window.go.main.App.<Method>(...) calls the Go backend;
// window.runtime.EventsOn(name, cb) receives backend events.

import "@fontsource-variable/sora";
import "./streams.css";
import "./voice-diagnostics.css";
import "./polls.css";
import "./conversations.css";
import { conversationChanged, conversationRead, conversationTyping, markPrivateGroupRead, quickReplyToPrivateGroup, viewedConversationID } from "./conversations.js";
import { initNativeToasts, applyDeferredReads, forgetDeferredReads } from "./native-toast.js";
import { initDirectMessages } from "./dm-view.js";
import "./private-calls.css";
import "./call-connection.css";
import "./device-link.css";
import { privateCallChanged, privateCallSignal, stopPrivateCall, receiveCallMediaKey } from "./private-calls.js";
import { createTabReconnects, reconnectDelay } from "./tab-reconnect.js";
import { refreshPolls } from "./polls.js";

import "@fontsource-variable/outfit";
import "@fontsource-variable/jetbrains-mono";
import { initMenu } from "./menu.js";
import "./settings-store.js";
import { installSettingsLauncher } from "./settings-loader.js";
import { initGamingOverlay } from "./gaming-overlay.js";
import { initChannelUndocking } from "./call-undocking.js";
import { initStudio } from "./studio-launcher.js";
import { refreshVoicePlayback } from "./voice-messages.js";
import { discussionChanged, viewedDiscussionThread } from "./discussions.js";
import { initClientInfo } from "./clientinfo.js";
import { initUpdater, startupAutoCheck, reconnectAutoCheck } from "./updater.js";
import "./connect-splash.js";
import { playUpdateIntro } from "./update-intro.js";
import { playEvent, playAlert, clearSpeech, reconcileNotificationMute, initSounds, updateSoundOutput, soundEngine, speechQueue } from "./sounds.js";
import { initClosingAudio } from "./closing-audio.js";
import { refreshUserAudio, setUserShareVolume, setUserShareMuted, syncMuteButton } from "./audio.js";
import "./voice-gate.js";
import {
    initVideo, videoTrackRemoved, videoSpeaking,
    videoRefreshNames, shareToggle, setLowBandwidth, isLowBandwidth,
    cameraToggle,
    endShareForReconnect,
    renegotiate, answerRemoteOffer, queuePeerNegotiation, retryVideoHardware, videoPresentationDiagnostics,
} from "./video.js";
import * as chatUI from "./chat-ui.js";
import { refreshStreamUploads, streamReceiverRecoveryTarget, noteResumeWatch } from "./stream-controls.js";
import { reconcileRemoteMedia } from "./remote-media.js";
import { channelMedia, receiveMediaKey, onChannelMediaStatus } from "./channel-media.js";
import { markVoiceJoinKeys, voiceJoinTiming } from "./voice-join-timing.js";
import "../../../shared/media-keys.js";
import { remoteTrackID } from "./media-track-id.js";
import { createReceiverRegistry } from "./remote-receivers.js";
import { isClientMicrophoneMuted, publishAudioState } from "./audio-state.js";
import { isCurrentPublication } from "./stream-publication.js";
import { initPermsUI } from "./roles-access-ui.js";
import { roleChip } from "./role-presentation.js";
import { initFilesUI } from "./files-ui.js";
import { initTabs } from "./tabs.js";
import { initSocialUI } from "./social-ui.js";
import { initMetaUI } from "./meta-ui.js";
import { initPolishUI } from "./polish-ui.js";
import "./safe-media.js";
import { initNotifications } from "./notifications.js";
import { setLanguage, currentLanguage, applyStaticLabels, t } from "./i18n.js";
import { installDropGuard } from "./security.js";
import "./call-connection-state.js";
import { openContactKeyChangeDialog } from "./contact-key-change-ui.js";
import { isActivationKey } from "./a11y.js";
import { createLiveAnnouncementQueue } from "./live-announcer.js";
import { confirmDialog, dialogFocusableSelector, initModalSystem, closeServerDialogs } from "./modal.js";
import { parseRuntimeObject } from "./runtime-json.js";

import { initWorkspace, renderMember, renderVoiceHints } from "./workspace-ui.js";
import { initAppShell } from "./app-shell.js";
import { createTrayVoiceSync, createTrayUnreadModel, trayInChannel } from "./tray-state.js";
import "./presence.js";
import { captureMediaScope, mediaScopeIsCurrent, setWhisperRouting, whisperChannelsFor } from "./media-controls.js";
import { bindImagePlaceholders } from "./markdown.js";
import { createResumeDetector } from "./resume-detector.js";
import { bindCodeBlocks } from "./code-blocks.js";
// The parts of this module. The imports above without names keep the load
// order of modules whose names only the parts use.
import { connectFromLogin, checkCertificateClock, autoReconnectEnabled, completeReconnect, reconnectNotices, restoredVoiceChannels, showReconnectNotice, shutdownJitter, cancelOverlayRetries, overlayConnectionSettings, startTabReconnect, reconnectLastServerNow } from "./main-connect.js";
import { recordRecentChannel, recentChannels, noteActivity, lastKnownChannel, LAST_CHANNEL_MAX, actionSoundsSuppressed, playOwnChannelCue, syncOwnChannel, prefetchVisibleNames, applyBlockAndContacts, flattenChannel } from "./main-session.js";
import { activeWhisperers, setWhisperActive, fetchAvatar, renderClientCard, setDetailsOpen, addChat, reportSlowVoiceJoin, sysMsg, setDirectTargetVisible, hideDirectTargets, renderDirectTargets, sendChat } from "./main-chat.js";
import { voiceSessionEpoch, voiceStartupKeys, voiceMediaScope, intentionalVoiceDisconnectScope, voiceConnectionScope, stopVoiceForDisconnect, refreshLiveMediaLimits, ensureVoiceForChannel, resetVoiceSession, refreshChannelAudio, applyLiveAudioSettings, recomputeDucking, nudgeICERestart, recoverAfterResume, renderVoiceStatus, setMicState, retryMicrophoneAccess } from "./main-voice.js";
import { prepareChannelMicrophone, applyVoiceState, startVoiceMonitor, stopVoiceMonitor, setPTT } from "./main-voice-controls.js";

installDropGuard(window);

const P = () => window.__noxaPerms;
window.__noxaChat = chatUI;
// (501) Windows notification actions reach private groups through this.
window.__noxaGroups = Object.freeze({ markPrivateGroupRead, quickReplyToPrivateGroup, viewedConversationID });
window.__noxaDiscussions = Object.freeze({ viewedDiscussionThread });

const $ = (id) => document.getElementById(id);
// Server-supplied channel capacity is rendered into markup; accept only a
// non-negative safe integer so a string can never become HTML.
const channelCapacity = (value) => (Number.isSafeInteger(value) && value >= 0 ? value : 0);
const updateTransitionReady = initializeUpdateTransition();
initLoginBackground();
const publishTrayVoice = createTrayVoiceSync((...flags) => window.go.main.App.SetTrayVoiceState(...flags));

function syncTrayVoice() {
    const me = state.clients.find((client) => client.client_id === state.myClientID);
    const inChannel = trayInChannel(state);
    const speaking = !!(inChannel && me?.channel_id === state.myChannelID && me.is_speaking && !state.muted);
    publishTrayVoice(speaking, state.muted, state.deafened, inChannel);
}

// Tray unread counter: chat-ui reports the active tab's channel/DM badges,
// conversations.js private groups, tabs.js background servers.
const trayUnread = createTrayUnreadModel((count) => window.go.main.App.SetTrayUnread?.(count));
function syncTrayUnread() {
    trayUnread.set("chat", chatUI.unreadTotal());
}

const liveAnnouncements = createLiveAnnouncementQueue({
    resolveRegion: (priority) => $(priority === "assertive" ? "alert-announcer" : "chat-announcer"),
});

const state = {
    channels: [],   // flat: {ChannelID, ParentID, Name, HasIcon, Topic, MaxClients, OpusBitrate, OpusFEC, OpusDTX, OpusStereo, SlowModeSeconds}
    clients: [],    // flat: {client_id, unique_id, nickname, channel_id, is_speaking, priority_speaker}
    myClientID: "",
    myUniqueID: "",
    myNickname: "",
    myChannelID: 0,
    isGuest: true,        // anonymous sessions cannot perform account-only actions
    authorizationModel: "", // negotiated per session; "pending" while a tab's identity is loading
    sessionGeneration: 0, // invalidates session snapshots when the connection drops
    myPriority: false, // own priority-speaker flag
    selectedClientID: "",
    pc: null,
    localStream: null,
    screenSharing: false,
    muted: false,
    deafened: false,
    pttActive: false,
    collapsedChannels: new Set(), // (302) collapsed channel IDs
    expandedVirtual: new Set(),   // (349) user-expanded channels in windowed mode
    treeFilter: "",               // (319) live tree filter
    multiSelect: new Set(),       // (306) ctrl/shift-selected client IDs
    myStatus: "",                 // (307) own presence status
    canViewAuditLog: false,
    canSetInvisible: false,       // recipient-specific role eligibility
    ownAuthority: "",            // server-reported owner/administrator/member/guest
    micState: "unknown", // ok | none | denied
    lastWhispererUID: "", // (33) last user who whispered to me (voice or DM)
    whisperArmed: false,  // (33) whisper-reply hotkey is overriding the whisper list
    whisperTargetUID: "", // confirmed reply target, independent of later incoming whispers
    whisperPrev: null,    // (33) {clients, channels, active} the hotkey replaced
    avatars: new Map(),  // unique_id -> data url | null
    avatarPending: new Set(),
    serverGeneration: 0, // invalidates async responses when the active server tab changes
    settings: null,
    activeTabID: "", // frontend-observed active tab; guards async finalizers against tab switches
    replayingTabID: "", // journal replay is view restoration, not fresh activity
    pendingInitialChannelCueTabID: "", // new tab's first own-channel cue waits for replay
    lastConnect: null,   // {addr, nick, pw, spw, bookmark} for reconnect-on-loss
    lastSuccessfulConnect: null, // in-memory only; keeps manual tray reconnect available after Disconnect
    tabConnects: new Map(), // (281) tab ID -> its own lastConnect record
    pendingBookmark: null, // (334) {name, addr} of the bookmark loaded into the login dialog
    reconnectAttempts: 0,
    reconnectInFlight: false,
    vadMonitor: null,
    voiceMonitorCtx: null,
    // Negotiated publisher track ID ("<client>" or "<client>|<slot>", from the
    // CURRENT remote MSID) -> {client_id, unique_id, nickname, track_id}. Never
    // keyed by browser track.id: a reused MID keeps its creation-time id, so two
    // live receivers can share one (see remote-receivers.js).
    trackUsers: new Map(),
    shareStream: null,     // getDisplayMedia result while screen sharing
    shareAudioSender: null, // RTCRtpSender of the optional share system-audio track
    shareVideoTransceiver: null, // dedicated screen source, independent of camera
    shareStarting: null,
    shareStopping: false,
    shareAudioTransceiver: null, // dedicated system-audio source for this share
};

const { startQualitySampler, stopQualitySampler } = createConnectionQuality({ $, state });


const remoteAudio = createRemoteAudio({ state, toast, sysMsg, voiceEpoch: () => voiceSessionEpoch });
const { selectAudioOutput, applyOutputSettings, remoteChain, reconcileSpatialVoice, attachRemoteAudio, readRemoteAudioLevel, resolveTrackUsers, shareAudio, applyDucking, applyShareAudio, setShareAudioStageGains, attachShareAudio, detachRemoteAudio } = remoteAudio;
// Attachment is judged per receiver track object and its current publisher
// MSID, never by browser track.id (two live receivers may share one).
// trackUserReceivers remembers which receiver track object owns each
// state.trackUsers key, so only that receiver's removal can drop attribution.
const trackUserReceivers = createReceiverRegistry();
const channelAudioAttached = (track, id = remoteTrackID(state.pc, track)) => remoteAudio.hasRemoteAudio(track, id) &&
    trackUserReceivers.owns(id, track) && state.trackUsers.get(id)?.track_id === id;
const recoverVoiceTransport = createVoiceTransportRecovery({ state,
    allowed: () => !updateStartupBlocked() && intentionalVoiceDisconnectScope !== voiceConnectionScope(),
    abort: () => {
        // Cancellation releases startup ownership and fences any late capture.
        endShareForReconnect();
        resetVoiceSession({ retainMedia: true });
    },
    rebuild: async (_pc, current) => {
        if (!current()) return;
        // A fresh peer refreshes ICE and E2EE; a native share ends with the
        // old peer and camera capture is never auto-started.
        endShareForReconnect();
        resetVoiceSession({ retainMedia: true });
        await ensureVoiceForChannel();
    },
});
const recoverVoice = createVoiceRecovery({ state,
        attached: channelAudioAttached,
        canReceive: publisher => channelMedia()?.engine?.publisherStatus(publisher)?.ready === true,
        repair: pc => reconcileRemoteMedia(pc),
        resync: pc => renegotiate(pc),
        rebuild: async pc => {
            if (state.pc !== pc) return;
            // Keep the channel's keys: publishers send none to a rebuilt peer
            // of the same device before their next renewal.
            endShareForReconnect();
            resetVoiceSession({ retainMedia: true });
            await ensureVoiceForChannel();
        },
    });
const hardwareRecovery = createHardwareRecoveryScheduler();
const recoverVideoSender = createVideoSenderRecovery({ state, retry: retryVideoHardware, scheduler: hardwareRecovery,
    startupReady: () => {
        const status = channelMedia()?.status();
        return status && ["encrypted", "partial"].includes(status.state) ? status.epoch : 0;
    } });
const recoverVideoReceiver = createVideoReceiverRecovery({ state, watch: streamReceiverRecoveryTarget, scheduler: hardwareRecovery,
    supported: () => window.go?.main?.App.SupportsStreamReceiverRecoveryForTab?.(state.activeTabID) ?? false });
startVoiceDiagnostics({
    state,
    recover: async (pc, stats) => {
        await recoverVoice(pc, stats);
        await Promise.all([recoverVideoSender(pc, stats), recoverVideoReceiver(pc, stats)]);
    },
    output: () => ({ state: remoteChain.ctx?.state || "unavailable", latencyMS: Number.isFinite(remoteChain.ctx?.outputLatency) ? remoteChain.ctx.outputLatency * 1000 : null }),
    bridge: (tabID, report) => window.go?.main?.App.ReportVoiceDiagnosticsForTab?.(tabID, report),
});


const { expandMyBranch, renderTree, refreshEchoChannel, setChannelExpanded, initials, clientName } = createChannelTree({ P, $, syncTrayVoice, state, toast, fetchAvatar, renderClientCard, setDetailsOpen, renderDirectTargets });


// ---------------------------------------------------------------------------
// Toasts
// ---------------------------------------------------------------------------

// (385) "social" means join/leave only: the notify_join_leave toggle is
// labelled "Toasts for join/leave", so untagged callers default to "alert"
// and are never swallowed by it.
function announceLive(text, priority = "polite") {
    return liveAnnouncements.announce(text, priority);
}

function toast(text, kind = "info", category = "alert", options = {}) {
    if (typeof category === "object") {
        options = category;
        category = "alert";
    }
    const s = state.settings;
    if (s) {
        if (category === "social" && !s.notify_join_leave) return;
        if (category === "conn" && !s.notify_connection) return;
    }
    // (346) record into the notification center; (347/348) DND suppresses
    // visible toasts but still records them silently.
    if (options.record !== false) window.__noxaPolish?.recordNotification(kind, text, {});
    if (!options.bypassDND && window.__noxaPolish?.dndActive?.()) return;
    if (options.announce !== false) announceLive(text, kind === "warn" ? "assertive" : "polite");
    const el = document.createElement("div");
    el.className = "toast " + kind;
    el.textContent = text;
    // The static live regions own announcements. Keep this visual copy out of
    // the accessibility tree so the same update is never spoken twice.
    el.setAttribute("aria-hidden", "true");
    $("toasts").appendChild(el);
    setTimeout(() => {
        el.classList.add("out");
        setTimeout(() => el.remove(), 300);
    }, 4000);
}

// ---------------------------------------------------------------------------
// Appearance (294-297): theme, accent, user CSS, UI font, compact mode.
// Applied at startup and after settings changes.
// ---------------------------------------------------------------------------

function applyAppearance() {
    const s = state.settings || {};
    const root = document.documentElement;
    // (336) language applies live (menus + static labels rebuild).
    const previousLanguage = currentLanguage();
    setLanguage(s.language || "system");
    root.lang = currentLanguage();
    applyStaticLabels();
    refreshUpdateTransition();
    if (previousLanguage !== currentLanguage()) {
        window.dispatchEvent(new Event("noxa-language-changed"));
        renderTree();
        if (state.micState === "disconnected") setMicState(state.micState);
    }
    syncMuteButton($("voice-mute"), state.muted);
    renderVoiceStatus();
    initMenu();
    // OLED Midnight is the sole built-in theme, including legacy preferences.
    s.theme = "midnight";
    root.dataset.theme = "midnight";
    // (344) reduce motion: toggle + media query both gate animations.
    root.dataset.reduceMotion = s.reduce_motion ? "1" : "";
    // (296) custom accent overrides the theme's accent.
    if (s.accent_color) root.style.setProperty("--accent", s.accent_color);
    else root.style.removeProperty("--accent");
    // (296) scoped user CSS overrides.
    let userStyle = document.getElementById("user-css");
    if (s.user_css) {
        if (!userStyle) {
            userStyle = document.createElement("style");
            userStyle.id = "user-css";
            document.head.appendChild(userStyle);
        }
        userStyle.textContent = s.user_css;
    } else if (userStyle) {
        userStyle.remove();
    }
    // (297) UI font family + base size.
    const fonts = {
        outfit: '"Outfit Variable", sans-serif',
        sora: '"Sora Variable", sans-serif',
        jetbrains: '"JetBrains Mono Variable", monospace',
    };
    root.style.setProperty("--font-body", fonts[s.ui_font] || fonts.outfit);
    root.style.fontSize = (s.ui_font_size || 14) + "px";
    // (293) restore compact mode.
    const compact = !!s.compact_mode;
    if (compact) window.__noxaFiles?.activateWorkspaceTab?.("chat", { focus: false });
    document.body.classList.toggle("compact", compact);
    if (compact) window.__noxaFiles?.restoreVisibleWorkspaceFocus?.();
}

// ---------------------------------------------------------------------------
// Login / connection
// ---------------------------------------------------------------------------

const loginFeedback = createLoginFeedback($);
const loginMemory = createLoginMemory({ $, settings: () => state.settings, clearBookmark: () => { state.pendingBookmark = null; }, onSelect: loginFeedback.clear });
const startupInitialized = (async () => {
    let settingsInitialized = false;
    try {
        await updateTransitionReady;
        state.settings = await window.go.main.App.GetSettings();
        void loginMemory.restore(state.settings);
        void updateSoundOutput();
        // (88) reflect the persisted low-bandwidth mode in the voice bar.
        if (state.settings?.low_bandwidth) setLowBandwidth(true, false);
        settingsInitialized = true;
    } catch {
        state.settings = null;
    }
    applyAppearance();
    // initTabs renders before the asynchronous native settings load completes.
    window.__noxaTabs.renderRecents();
    try {
        const uid = await window.go.main.App.IdentityUID();
        if (uid) $("login-identity").textContent = uid.slice(0, 12) + "…";
    } catch { /* identity display is best-effort */ }
    try {
        const v = await window.go.main.App.ClientVersionShort();
        $("login-version").textContent = "noXa " + v;
        state.clientVersion = v;
    } catch { /* version display is best-effort */ }
    document.querySelector(".login-card").classList.add("in");
    if (!updateStartupBlocked()) startupAutoCheck();
    return settingsInitialized;
})();

function showLogin() {
    loginFeedback.clear();
    // (334) the dialog is retargetable, so a stash from an earlier bookmark
    // must never identify the next login — a same-address login can be a
    // different account (callers loading a bookmark stash after this call).
    state.pendingBookmark = null;
    $("login-overlay").classList.remove("hidden");
    $("login-overlay").setAttribute("aria-hidden", "false");
    $("app").classList.add("hidden");
    $("app").setAttribute("aria-hidden", "true");
    $("conn-lock").classList.add("hidden");
    requestAnimationFrame(() => $("login-addr").focus({ preventScroll: true }));
}

function showWorkspace(focus = true) {
    const login = $("login-overlay");
    const leavingLogin = !login.classList.contains("hidden") || login.contains(document.activeElement);
    login.classList.add("hidden");
    login.setAttribute("aria-hidden", "true");
    $("app").classList.remove("hidden");
    $("app").setAttribute("aria-hidden", "false");
    if (focus || leavingLogin) requestAnimationFrame(() => $("center").focus({ preventScroll: true }));
}

// The login is a full-screen application state rather than a body-level
// modal. Keep its keyboard focus local while it is visible and explicitly
// place focus there on initial load and every return to login.
$("login-overlay").addEventListener("keydown", (event) => {
    if (event.key !== "Tab" || $("login-overlay").classList.contains("hidden")) return;
    const items = [...$("login-overlay").querySelectorAll(dialogFocusableSelector)]
        .filter((element) => !element.disabled && element.tabIndex >= 0 && element.checkVisibility());
    if (items.length === 0) return;
    const index = items.indexOf(document.activeElement);
    const next = event.shiftKey
        ? (index <= 0 ? items.length - 1 : index - 1)
        : (index < 0 || index === items.length - 1 ? 0 : index + 1);
    event.preventDefault();
    items[next].focus();
});

// Markdown images stay click-to-load on every surface (chat, DMs, forums,
// channel descriptions) so remote hosts never see unsolicited fetches.
bindImagePlaceholders(document);
bindCodeBlocks(document);

document.querySelector(".login-card").addEventListener("submit", (event) => {
    event.preventDefault();
    connectFromLogin();
});
let reconnectGeneration = 0;
let pendingIntentionalDisconnectCue = null;
window.runtime.EventsOn("tab_voice_restored", restored => {
    if (restored?.tab_id && restored.client_id && Number(restored.channel_id) > 0) {
        restoredVoiceChannels.set(restored.tab_id, { clientID: restored.client_id, channelID: Number(restored.channel_id) });
    }
});
// Marks a tab whose server announced a shutdown, so the following drop does not
// re-announce "connection lost" (the shutdown notice already covered it).
const shutdownNotice = createShutdownNotice();
window.runtime.EventsOn("tab_shutdown_hint", hint => {
    const tabID = String(hint?.tab_id || "");
    const seconds = Math.min(60, Math.max(0, Math.round(Number(hint?.reconnect_jitter) || 0)));
    const until = Math.min(600, Math.max(1, Math.round(Number(hint?.seconds) || 0)));
    if (tabID && seconds) shutdownJitter.set(tabID, { seconds, expires: Date.now() + (until + 300) * 1000 });
});
const tabReconnects = createTabReconnects({
    enabled: autoReconnectEnabled,
    delay(attempt, entry) {
        const base = reconnectDelay(attempt);
        const hint = shutdownJitter.get(entry?.tabID);
        shutdownJitter.delete(entry?.tabID); // one reconnect series uses a hint once
        const jitter = attempt === 1 && hint && hint.expires > Date.now() ? hint.seconds : 0;
        return base + Math.floor(Math.random() * jitter * 1000);
    },
    connect: (tabID, target) => window.go.main.App.ReconnectTab(tabID, target.pw || "", target.spw || ""),
    warning(tabID, error) {
        reconnectNotices.set(tabID, { key: "runtime.rejoinFailed", error });
        showReconnectNotice(tabID);
    },
    async complete(tabID, target, current) {
        const tab = (await window.go.main.App.ListTabs()).find(tab => tab.id === tabID);
        if (!current()) return false;
        if (!tab?.connected) return false;
        state.tabConnects.set(tabID, { ...target });
        if (state.activeTabID !== tabID) {
            void reconnectAutoCheck(tabID);
            return true;
        }
        return completeReconnect(target, null, tabID, current);
    },
    changed(tabID, entry) {
        connectionOverlay.progress(tabID, entry);
        if (state.activeTabID !== tabID) return;
        reconnectCancel.textContent = t("runtime.cancelReconnect");
        reconnectCancel.hidden = !entry;
        state.reconnectAttempts = entry?.attempts || 0;
        state.reconnectInFlight = !!entry?.inFlight;
        if (entry) {
            $("conn-pill").textContent = entry.inFlight ? t("runtime.reconnectAttempt", { attempt: entry.attempts })
                : t("runtime.retry", { seconds: entry.remaining, attempt: entry.attempts });
            $("conn-pill").dataset.reconnectLabel = $("conn-pill").textContent;
        } else if (!entry && $("conn-pill").textContent === $("conn-pill").dataset.reconnectLabel) {
            delete $("conn-pill").dataset.reconnectLabel;
            $("conn-pill").textContent = t("runtime.offline");
            chatUI.cancelReconnectAnnouncementBatch();
        }
    },
    scheduled(tabID, entry) {
        if (state.activeTabID !== tabID) return;
        chatUI.beginReconnectAnnouncementBatch();
        sysMsg(t("runtime.reconnectCountdown", { seconds: entry.remaining, attempt: entry.attempts }));
        if (entry.attempts === 1) playEvent("connection_reconnecting");
    },
    failed(tabID, error) {
        if (state.activeTabID === tabID) sysMsg(t("runtime.reconnectFailed", { error }));
    },
    stopped(tabID, error, cause = "terminal") {
        // (314) a rejected login stops the series; only a manual retry follows.
        const rejected = cause === "authentication" || ["authentication", "permission"].includes(connectFailureCategory(loginFailure(error)));
        connectionOverlay.terminal(tabID, error, rejected ? "authentication" : cause);
        reconnectNotices.set(tabID, { key: rejected ? "runtime.reconnectStoppedAuth" : "runtime.reconnectStopped", error });
        showReconnectNotice(tabID);
        if (state.activeTabID !== tabID) return;
        chatUI.cancelReconnectAnnouncementBatch();
        playAlert("reconnect_failed");
        $("conn-pill").textContent = t("runtime.offlineFailed");
    },
});
const connectionOverlay = createConnectionOverlay({ getState: () => state, translate: t,
    retryNow: () => { const tabID = state.activeTabID, target = state.tabConnects.get(tabID); if (!target || state.reconnectInFlight) return; tabReconnects.retryNow(tabID, target); },
    canConfigure: () => { const target = state.tabConnects.get(state.activeTabID); return !!target?.addr && !!target.nick; },
    retry: overlayConnectionSettings, cancel: cancelOverlayRetries, closeMenus: () => { closeContextMenu(); closeServerDialogs("disconnected"); } });
const reconnectCancel = document.createElement("button");
reconnectCancel.id = "reconnect-cancel";
reconnectCancel.className = "ui-button";
reconnectCancel.type = "button";
reconnectCancel.textContent = t("runtime.cancelReconnect");
reconnectCancel.hidden = true;
reconnectCancel.onclick = () => { void disconnect(); };
$("conn-pill").after(reconnectCancel);
window.addEventListener("noxa-language-changed", () => {
    reconnectCancel.textContent = t("runtime.cancelReconnect");
    tabReconnects.refresh(state.activeTabID);
});
window.runtime.EventsOn("tab_disconnected", startTabReconnect);
window.runtime.EventsOn("tab_closed", tabID => {
    tabID = String(tabID);
    forgetDeferredReads(tabID);
    tabReconnects.cancel(tabID);
    connectionOverlay.forget(tabID);
    reconnectNotices.delete(tabID);
    restoredVoiceChannels.delete(tabID);
    state.tabConnects.delete(tabID);
});
window.runtime.EventsOn("tab_reconnect_disabled", tabID => {
    tabReconnects.cancel(String(tabID));
});
window.runtime.EventsOn("tab_reset", tabID => {
    const cue = pendingIntentionalDisconnectCue;
    if (cue) {
        // The native intentional edge precedes its replacement reset. A
        // later navigation must not claim an already assigned announcement.
        if (cue.replacementTabID !== null || cue.sourceTabID !== state.activeTabID
            || cue.sourceGeneration !== state.serverGeneration) pendingIntentionalDisconnectCue = null;
        else {
            cue.replacementTabID = String(tabID || "");
            cue.replacementGeneration = (state.serverGeneration || 0) + 1;
        }
    }
    // tabs.js commits its view synchronously in the same native event batch.
    queueMicrotask(() => {
        if (state.activeTabID === tabID) tabReconnects.refresh(tabID);
        showReconnectNotice(tabID);
    });
});

window.runtime.EventsOn("tray_reconnect", () => { if (!updateStartupBlocked()) void reconnectLastServerNow(); });
window.runtime.EventsOn("tray_disconnect", () => { if (!updateStartupBlocked()) void disconnect(); });

async function disconnect() {
    // Clear reconnect intent synchronously. CloseTab owns the actual
    // intentional connection edge and publishes it before tab replacement.
    const sourceServerGeneration = state.serverGeneration;
    const sourceTabID = state.activeTabID;
    const wasVisiblyConnected = $("conn-pill").classList.contains("up");
    const ownsSource = () => sourceServerGeneration === state.serverGeneration
        && sourceTabID === state.activeTabID;
    reconnectGeneration++;
    tabReconnects.cancel(sourceTabID);
    state.lastConnect = null; // intentional disconnect: no reconnect
    chatUI.cancelReconnectAnnouncementBatch();
    stopVoiceForDisconnect();
    try {
        await window.go.main.App.DisconnectTab(sourceTabID);
    } catch {
        // The local cancellation above is still intentional even when the
        // bridge is already gone. Surface one actionable connection warning
        // instead of leaking an unhandled tray-event rejection.
        if (wasVisiblyConnected && ownsSource()) {
            toast(t("runtime.disconnectFailed"), "warn", "conn");
            playAlert("disconnect_failed", { effect: "connection_failed" });
        }
    }
}

// Go emits this before disconnecting an active connected tab and before a
// replacement tab's reset/replay batch. It centralizes menu, tray and tab-X
// teardown into one exactly-once user-facing connection edge.
window.runtime.EventsOn("intentional_disconnect", (tabID) => {
    if (String(tabID || "") !== state.activeTabID) return;
    stopVoiceForDisconnect();
    if (pendingIntentionalDisconnectCue?.sourceTabID === state.activeTabID
        && pendingIntentionalDisconnectCue.sourceGeneration === state.serverGeneration) return;
    clearSpeech();
    if (state.settings?.notify_connection !== false) toast(t("runtime.disconnected"), "info", "conn");
    pendingIntentionalDisconnectCue = { sourceTabID: state.activeTabID, sourceGeneration: state.serverGeneration,
        replacementTabID: null, replacementGeneration: null };
});
window.addEventListener("pagehide", () => { pendingIntentionalDisconnectCue = null; });

window.runtime.EventsOn("disconnected", () => {
    endShareForReconnect();
    chatUI.rememberDisconnectedChannel();
    state.sessionGeneration++;
    connectionOverlay.lost(state.activeTabID);
    const unexpected = !!state.lastConnect;
    if (unexpected) notePresenceDrop(state);
    // A drop the server already announced as a shutdown needs no second
    // "connection lost" alert: the shutdown notice said it and a reconnect is
    // scheduled. Suppress the toast and sound (not the overlay/reconnect).
    const announcedShutdown = shutdownNotice.consume(state.activeTabID);
    if (unexpected && !announcedShutdown && state.settings?.notify_connection !== false) toast(t("runtime.connectionLost"), "warn", "conn");
    if (unexpected && !announcedShutdown) playAlert("connection_lost", { delay: 1200 });
    if (!announcedShutdown) sysMsg(t("runtime.serverDisconnected"));
    // (32/33) whisper state is per-connection: client IDs and the server-side
    // whisper list do not survive a reconnect.
    activeWhisperers.clear();
    state.whisperArmed = false;
    state.whisperTargetUID = "";
    state.whisperPrev = null;
    state.myChannelID = 0;
    state.supportsVoiceQueue = false;
    state.myClientID = "";
    resetVoiceSession();
    stopPrivateCall(); // the call ended with the connection; release capture now
    state.selectedClientID = "";
    state.isGuest = true;
    state.myStatus = "";
    state.canSetInvisible = false;
    state.canViewAuditLog = false;
    window.dispatchEvent(new Event("noxa-audit-access-changed"));
    state.ownAuthority = "";
    setDetailsOpen(false);
    $("conn-pill").textContent = t("runtime.offline");
    $("conn-pill").classList.remove("up");
    stopQualitySampler();
    // The retry series belongs to the tab: see "tab_disconnected".
});

// (241) a contact's signing key changed: the Go side keeps the contact
// blocked until the dialog answers through AnswerContactIdentityChange.
window.runtime.EventsOn("contact_identity_changed", (event) => {
    try {
        openContactKeyChangeDialog(typeof event === "string" ? JSON.parse(event) : event);
    } catch { /* an unreadable event leaves the safe default: still blocked */ }
});

// (38) a device of a contact (or of this account) was revoked; signed
// revocations are verified and pinned on the Go side before this fires.
window.runtime.EventsOn("device_revoked", (event) => {
    try {
        chatUI.onDeviceRevoked(typeof event === "string" ? JSON.parse(event) : event);
    } catch { /* a notice only; the Go side already applied the revocation */ }
});

window.runtime.EventsOn("servererror", (msg) => {
    const text = String(msg).replace(/^\d+:\s*/, "");
    // (321) name the missing permission when the server (or a known message) identifies it.
    const denied = describeDeniedError(text);
    toast(denied ? `${denied} (${text})` : text || t("runtime.actionRejected"), "warn");
    if (/^insufficient permission[: ]|^permission denied\b/i.test(text)) playAlert("permission_denied");
    else playEvent("server_error");
});

// (282) the Go side maintains settings of its own (recents on every connect),
// so the merged blob it pushes is the authoritative cache — without this the
// recents list stays frozen at the value read once at startup.
window.runtime.EventsOn("settings_lobby_privacy_warning", () => {
    const message = t("settings.privacy.applyWarning");
    toast(message, "warn");
    sysMsg(message);
});
window.runtime.EventsOn("settings_update", (s) => {
    const memberStateChanged = ["muted_users", "blocked_users"].some((key) =>
        JSON.stringify(state.settings?.[key] || []) !== JSON.stringify(s?.[key] || []));
    state.settings = s;
    if (!autoReconnectEnabled()) tabReconnects.cancelAll();
    refreshUserAudio();
    if (memberStateChanged) renderTree();
    else renderMember();
    renderVoiceHints();
    void updateSoundOutput();
    prefetchVisibleNames(); // the speech language or the spoken-names setting may have changed
    void applyLiveAudioSettings().catch((error) => toast(t("runtime.audioSettings", { error: error.message }), "warn"));
});

["mousemove", "keydown", "mousedown"].forEach((ev) =>
    document.addEventListener(ev, noteActivity, { passive: true }));
let snapshotPresenceScope = '';

// A tab switch replays the other tab's journal so the view can be rebuilt.
// That history is not live join/leave activity and must never play cues.
window.runtime.EventsOn("tab_replay_done", (tabID) => {
    if (String(tabID || "") !== state.replayingTabID) return;
    state.replayingTabID = "";
    void applyDeferredReads(tabID); // "Mark as read" pressed while this tab was hidden
    syncTrayVoice();
    // Identity resolution may have won or lost the race with this marker.
    // In either case, this resolves a new tab's first own-channel cue exactly
    // once, while restored tabs have no pending cue to play.
    syncOwnChannel({ audible: false });
    prefetchVisibleNames();
    const cue = pendingIntentionalDisconnectCue;
    if (cue && cue.replacementTabID === String(tabID || "")
        && cue.replacementTabID === state.activeTabID && cue.replacementGeneration === state.serverGeneration) {
        pendingIntentionalDisconnectCue = null;
        // The native reset has cleared the closing tab's queue. Play this
        // committed edge once after replay, including an empty replacement.
        playAlert("connection_disconnected", { delay: 0 });
    }
});

function announcePresence(change) {
    window.__noxaNotify?.notify("join_leave", t(change.message, { name: change.client.nickname || t("runtime.someone") }),
        { channelID: state.myChannelID, className: "joins", kind: "info", soundEvent: change.soundEvent, speechEvent: change.speechEvent, speechKey: presenceSpeechKey(change.client, state.myChannelID), speaker: change.client, noSound: !!change.quiet });
}

// An unstable member is announced again once its connection has held.
setInterval(() => { for (const change of settledFlaps(state)) announcePresence(change); }, 5000);

window.runtime.EventsOn("snapshot", (json) => {
    const snap = parseRuntimeObject(json);
    if (!snap) return;
    const previousPresence = captureChannelPresence(state);
    state.presenceDepartures = snap.departures || {};
    state.presenceReconnected = new Set(snap.reconnected || []);
    state.presenceReturned = new Set(snap.returned || []);
    state.canSetInvisible = snap.can_set_invisible === true;
    state.canViewAuditLog = snap.can_view_audit_log === true;
    window.dispatchEvent(new Event("noxa-audit-access-changed"));
    state.supportsVoiceQueue = snap.supports_voice_queue === true;
    state.ownAuthority = ["owner", "administrator", "member", "guest"].includes(snap.own_authority) ? snap.own_authority : "";
    state.channels = [];
    state.clients = [];
    lastKnownChannel.clear(); // the snapshot is authoritative
    for (const root of snap.root_channels || []) flattenChannel(root);
    for (const client of snap.unassigned_clients || []) state.clients.push(client);
    for (const client of state.clients) {
        client.roles = (client.roles || []).map(role => ({ ...role, icon_image: snap.role_icons?.[role.id] || "" }));
        if (isClientMicrophoneMuted(client, state)) {
            client.is_speaking = false;
            videoSpeaking(client.client_id, false);
        }
    }
    void refreshEchoChannel();
    // Snapshot replay can beat the async ClientID lookup during a tab switch
    // or reconnect. Reconcile here when the identity is already known; the
    // identity completion path calls the same helper for the opposite order.
    syncOwnChannel({ ownMove: snap.own_channel_move });
    const nextPresence = captureChannelPresence(state);
    // Role-filtered servers send snapshots for membership changes. Compare the
    // live state (also updated by legacy events), never replayed tab history.
    if (snapshotPresenceScope === previousPresence.scope) {
        for (const change of channelPresenceChanges(previousPresence, nextPresence)) {
            const shown = presenceCue(state, change);
            if (shown) announcePresence(shown);
        }
    }
    snapshotPresenceScope = nextPresence.scope;
    // (317) blocked users are locally muted on sight; (318) contact nickname
    // history updates from presence; (383) buddy alerts; (389) channel watch.
    applyBlockAndContacts();
    expandMyBranch(); // (302)
    resolveTrackUsers();
    videoRefreshNames(); // (61/73) tile labels follow the refreshed client list
    window.__noxaNotify?.checkBuddyOnline();
    window.__noxaNotify?.checkChannelWatch();
    updateTalkBanner();
    recomputeDucking();
    renderTree();
    syncChannelMedia();
    prefetchVisibleNames(); // connect, renames and role-filtered roster changes
});

window.runtime.EventsOn("event", (json) => {
    const env = parseRuntimeObject(json);
    if (!env) return;
    const d = env.data || {};
    switch (env.type) {
        case "user_joined": {
            // (307) the server omits channel_id on user_joined, and an
            // invisible→visible return is announced as leave+join: restore the
            // channel remembered from the leave so the user is not stranded in
            // channel 0 (t("runtime.noChannel")) until the next user_moved.
            const existing = state.clients.find((client) => client.client_id === d.client_id);
            const joinedChannel = d.channel_id ?? lastKnownChannel.get(d.client_id) ?? existing?.channel_id ?? 0;
            lastKnownChannel.delete(d.client_id);
            if (existing) {
                // Auth's join can follow a snapshot already containing self.
                // Keep presence, bot and media metadata from that snapshot.
                existing.unique_id = d.unique_id ?? existing.unique_id;
                existing.nickname = d.nickname ?? existing.nickname;
                existing.channel_id = joinedChannel;
                existing.on_mobile = !!d.on_mobile;
                existing.presence_token = d.presence_token ?? existing.presence_token;
            } else {
                state.clients.push({ client_id: d.client_id, unique_id: d.unique_id, nickname: d.nickname, channel_id: joinedChannel, presence_token: d.presence_token, is_speaking: false, on_mobile: !!d.on_mobile });
            }
            // A return from an update or a resumed session is quiet: the roster updates, nothing is announced.
            if (d.client_id !== state.myClientID && !keptPlaceReturn(state, d)) {
                const cue = arrivalCue(!!d.reconnected);
                chatUI.sysJoinLeave(d.nickname || d.unique_id || "someone", d.reconnected ? "reconnected" : "joined"); // (130/131)
                const joined = state.clients.find(client => client.client_id === d.client_id);
                const shown = joinedChannel === state.myChannelID && state.myChannelID !== 0 ? presenceCue(state, { ...cue, client: joined }) : null;
                if (shown) {
                    // (385) joins in my channel dispatch through the matrix.
                    window.__noxaNotify?.notify("join_leave", t(shown.message, { name: d.nickname || t("runtime.someone") }),
                        { channelID: state.myChannelID, className: "joins", kind: "info",
                            soundEvent: shown.soundEvent, speechEvent: d.reconnected ? shown.speechEvent : undefined,
                            speechKey: presenceSpeechKey(joined, joinedChannel), speaker: joined, noSound: actionSoundsSuppressed() });
                }
            }
            prefetchVisibleNames();
            break;
        }
        case "user_left": {
            const was = state.clients.find((c) => c.client_id === d.client_id);
            state.clients = state.clients.filter((c) => c.client_id !== d.client_id);
            activeWhisperers.delete(d.client_id); // (32) a re-join whispers afresh
            if (was) {
                if (was.channel_id) {
                    lastKnownChannel.set(d.client_id, was.channel_id);
                    // insertion order: drop the oldest unclaimed entry first.
                    while (lastKnownChannel.size > LAST_CHANNEL_MAX) {
                        lastKnownChannel.delete(lastKnownChannel.keys().next().value);
                    }
                }
                // user_left means the session is gone: without a reason, it left the server.
                const cue = departureCue(d.reason || "disconnected");
                if (cue) chatUI.sysJoinLeave(was.nickname || was.unique_id || "someone", cue.quiet ? t(cue.kind === "reconnecting" ? "runtime.reconnectingVerb" : "runtime.updatingVerb") : d.reason === "connection_lost" ? "lost the connection" : "left"); // (130/131)
                // The avatar cache follows the roster, so user churn cannot grow
                // it without bound; views that still show this user (DMs)
                // fetch it again on demand.
                if (was.unique_id && !state.clients.some((c) => c.unique_id === was.unique_id)) state.avatars.delete(was.unique_id);
                const shown = cue && was.client_id !== state.myClientID && was.channel_id === state.myChannelID && state.myChannelID !== 0
                    ? presenceCue(state, { ...cue, client: was }) : null;
                if (shown) {
                    window.__noxaNotify?.notify("join_leave", t(shown.message, { name: was.nickname || t("runtime.someone") }),
                        { channelID: state.myChannelID, className: "joins", kind: "info", soundEvent: shown.soundEvent,
                            speechEvent: shown.speechEvent,
                            speechKey: presenceSpeechKey(was, was.channel_id), speaker: was, noSound: actionSoundsSuppressed() || !!shown.quiet });
                }
            }
            videoTrackRemoved(d.client_id);
            recomputeDucking();
            break;
        }
        case "user_moved": {
            const c = state.clients.find((c) => c.client_id === d.client_id);
            const previousRemoteChannelID = Number(c?.channel_id) || 0;
            // A kept-place return silences only that member's first move after it, wherever it lands.
            const quietReturn = d.client_id !== state.myClientID && keptPlaceMoveIn(state, d.client_id);
            const nextChannelID = Number(d.channel_id) || 0;
            const previousSpeechKey = presenceSpeechKey(c, previousRemoteChannelID);
            if (c) { c.channel_id = nextChannelID; c.presence_token = d.presence_token ?? c.presence_token; }
            if (d.client_id === state.myClientID) {
                const previousChannelID = state.myChannelID;
                const restored = restoredVoiceChannels.get(state.activeTabID);
                const automaticRestore = restored?.clientID === d.client_id && restored.channelID === nextChannelID;
                // A live different move also consumes the marker; historical
                // default-channel moves during replay do not.
                if (automaticRestore || !actionSoundsSuppressed()) restoredVoiceChannels.delete(state.activeTabID);
                const forcedMove = nextChannelID > 0 && nextChannelID !== previousChannelID
                    && d.by_client_id && d.by_client_id !== state.myClientID;
                state.myChannelID = nextChannelID;
                syncTrayVoice();
                // Deafen is a local privacy control: only a join this user
                // started here may clear it, never a server-reported move.
                if (nextChannelID > 0 && nextChannelID !== previousChannelID && !actionSoundsSuppressed() && !automaticRestore
                    && consumeLocalChannelJoin(state.activeTabID, nextChannelID)) setDeafened(false);
                settleLocalChannelJoinAt(state.activeTabID, nextChannelID);
                let playedOwnCue = false;
                if (!actionSoundsSuppressed()) {
                    if (nextChannelID > 0 && nextChannelID !== previousChannelID) {
                        playOwnChannelCue(forcedMove ? "moved_by_admin" : "channel_join", { effect: previousChannelID > 0 ? "own_channel_switch" : "own_channel_join" });
                        playedOwnCue = true;
                    } else if (nextChannelID === 0 && previousChannelID > 0 && !state.channels.some(ch => ch.SystemKind === "home")) {
                        playOwnChannelCue("channel_leave");
                        playedOwnCue = true;
                    }
                }
                // A new tab can finish its replay in channel 0, then receive
                // its first live self-move. That live cue fulfills the pending
                // initial transition; leave no marker for a later equality
                // sync to replay the same join.
                if (playedOwnCue && state.pendingInitialChannelCueTabID === state.activeTabID) {
                    state.pendingInitialChannelCueTabID = "";
                }
                expandMyBranch(); // (302)
                refreshChannelAudio();
                chatUI.onMyChannelChanged(); // (103/111) load history + header for the new channel
                window.__noxaFiles?.onChannelChanged?.(); // (256) file browser follows the channel
                recordRecentChannel(nextChannelID); // (320) recent channels
                ensureVoiceForChannel();
                prefetchVisibleNames();
            } else if (c && nextChannelID === state.myChannelID && state.myChannelID !== 0
                && previousRemoteChannelID !== nextChannelID) {
                // A member back from an update or a drop rejoins its channel without a join cue.
                window.__noxaNotify?.notify("join_leave", t("runtime.movedIn", { name: c.nickname || t("runtime.someone") }),
                    { channelID: state.myChannelID, className: "joins", kind: "info",
                        soundEvent: "user_move_in", speechKey: presenceSpeechKey(c, nextChannelID), speaker: c, noSound: actionSoundsSuppressed() || quietReturn });
            } else if (c && previousRemoteChannelID === state.myChannelID && state.myChannelID !== 0
                && previousRemoteChannelID !== nextChannelID) {
                const forcedMove = nextChannelID > 0 && d.by_client_id && d.by_client_id !== d.client_id;
                window.__noxaNotify?.notify("join_leave", t("runtime.movedOut", { name: c.nickname || t("runtime.someone") }),
                    { channelID: previousRemoteChannelID, className: "joins", kind: "info",
                        speechKey: previousSpeechKey, speaker: c, soundEvent: "user_move_out", speechEvent: forcedMove ? "user_moved_out" : nextChannelID > 0 ? "user_moved" : "user_leave",
                        noSound: actionSoundsSuppressed() });
            }
            recomputeDucking();
            prefetchVisibleNames(); // a move can change the priority of a still-queued name
            break;
        }
        case "channel_created":
            state.channels.push({ ChannelID: d.channel_id, ParentID: d.parent_id || 0, Name: d.name, HasIcon: false, TextOnly: !!d.text_only });
            break;
        case "channel_deleted": {
            // New servers include the complete cascaded subtree; older ones
            // send only channel_id. Seed from every payload ID, then expand
            // through the cached tree so legacy and partial payloads remove
            // the same complete subtree. Normalize string IDs at the event
            // boundary before any state cleanup.
            const deleted = new Set([d.channel_id, ...(Array.isArray(d.channel_ids) ? d.channel_ids : [])]
                .map(Number).filter((id) => id > 0));
            if (deleted.size === 0) break;
            const childrenByParent = new Map();
            for (const channel of state.channels) {
                const channelID = Number(channel.ChannelID);
                const parentID = Number(channel.ParentID || 0);
                if (channelID <= 0) continue;
                if (!childrenByParent.has(parentID)) childrenByParent.set(parentID, []);
                childrenByParent.get(parentID).push(channelID);
            }
            const queue = [...deleted];
            for (let index = 0; index < queue.length; index++) {
                for (const childID of childrenByParent.get(queue[index]) || []) {
                    if (deleted.has(childID)) continue;
                    deleted.add(childID);
                    queue.push(childID);
                }
            }
            state.channels = state.channels.filter((channel) => !deleted.has(Number(channel.ChannelID)));
            let selfDisplaced = deleted.has(Number(state.myChannelID));
            for (const client of state.clients) {
                const channelID = Number(client.channel_id ?? client.ChannelID ?? 0);
                if (!deleted.has(channelID)) continue;
                client.channel_id = 0;
                if ("ChannelID" in client) client.ChannelID = 0;
                if (client.client_id === state.myClientID) selfDisplaced = true;
            }
            for (const [clientID, channelID] of lastKnownChannel) {
                if (deleted.has(Number(channelID))) lastKnownChannel.delete(clientID);
            }
            for (const channelID of deleted) {
                state.collapsedChannels.delete(channelID);
                state.expandedVirtual.delete(channelID);
            }
            if (selfDisplaced) {
                if (state.myChannelID > 0 && !actionSoundsSuppressed()) playAlert("channel_leave");
                state.myChannelID = 0;
            }
            chatUI.onChannelsDeleted([...deleted]);
            if (selfDisplaced) {
                chatUI.onMyChannelChanged();
                window.__noxaFiles?.onChannelChanged?.();
                ensureVoiceForChannel();
            }
            recomputeDucking();
            break;
        }
        case "channel_updated": {
            const ch = state.channels.find((c) => c.ChannelID === d.channel_id);
            if (ch) {
                ch.Recording = !!d.recording;
                ch.Topic = d.topic || "";
                ch.Description = d.description || "";
                ch.MaxClients = channelCapacity(d.max_clients);
                ch.OpusBitrate = d.opus_bitrate || 0;
                ch.OpusFEC = !!d.opus_fec;
                ch.OpusDTX = !!d.opus_dtx;
                ch.OpusStereo = !!d.opus_stereo;
                ch.SlowModeSeconds = d.slow_mode_seconds || 0; // (114)
                ch.OrderIndex = d.order_index || 0;            // (163)
                // a re-parent moves the row, so the cached ancestry has to
                // follow it or the next edit dialog offers a stale parent.
                ch.ParentID = d.parent_id || 0;
                if (d.channel_id === state.myChannelID) refreshChannelAudio();
                chatUI.refreshHeader();
            }
            break;
        }
        case "priority_speaker_changed": {
            const c = state.clients.find((c) => c.client_id === d.client_id);
            if (c) c.priority_speaker = d.active;
            if (d.client_id === state.myClientID) {
                state.myPriority = d.active;
                $("voice-prio").classList.toggle("active", d.active);
                $("voice-prio").setAttribute("aria-pressed", String(!!d.active));
            }
            sysMsg(t(d.active ? "runtime.priorityOn" : "runtime.priorityOff", { name: clientName(d.client_id) }));
            recomputeDucking();
            break;
        }
        // (307-309) presence status updates.
        case "status_changed": {
            const c = state.clients.find((c) => c.client_id === d.client_id);
            if (c) {
                c.status = d.status || "";
                c.status_message = d.message || "";
            }
            if (d.client_id === state.myClientID) state.myStatus = d.status || "";
            break;
        }
        // Incoming pokes use a persistent popup, plus the configured sound/flash.
        case "poke":
            // (385) pokes dispatch through the notification matrix.
            window.__noxaNotify?.notify("poke",
                t("runtime.pokeFrom", { name: d.from_nickname || t("runtime.someone"), message: d.message ? ": " + d.message : "" }),
                { className: "messages", kind: "warn", poke: { sender: d.from_nickname, message: d.message } });
            break;
        // (32) directed whisper signal — the server sends it only to the
        // targets of an active whisper, so its mere arrival means "whispered
        // at me". speaking_changed's broadcast whisper flag cannot say that.
        case "whisper":
            setWhisperActive(d.from_client_id || "", d.from_unique_id || "",
                d.from_nickname || "", !!d.speaking);
            break;
        case "speaking_changed": {
            const c = state.clients.find((c) => c.client_id === d.client_id);
            if (c && d.channel_id !== undefined && d.channel_id !== c.channel_id) break;
            const speaking = !!d.speaking && !!c && !isClientMicrophoneMuted(c, state);
            if (c?.is_speaking || speaking) noteVoiceActivity(state, d.client_id);
            if (c) { c.is_speaking = speaking; c.is_whispering = speaking && !!d.whisper; }
            if (speaking && d.client_id === state.myClientID && state.myChannelID &&
                d.channel_id === state.myChannelID && !state.replayingTabID && !state.muted && !state.deafened) noteActivity();
            // (343) announce speaking events to the screen-reader region.
            if (speaking) window.__noxaPolish?.announce(t("runtime.startedSpeaking", { name: c.nickname || c.unique_id }));
            updateTalkBanner();
            videoSpeaking(d.client_id, speaking);
            recomputeDucking();
            break;
        }
        case "chat":
            addChat(d);
            return;
        // wave-5b chat events — handled by chat-ui.js; no tree refresh needed
        // (chat-ui triggers renderTree itself when unread badges change).
        case "chat_edited":
            chatUI.onChatEdited(d);
            return;
        case "chat_deleted":
            chatUI.onChatDeleted(d);
            return;
        // An edit or deletion of a direct message (never a new message).
        case "dm_changed":
            chatUI.onDMChanged(d);
            return;
        // noxa-olm-v1 archive projections (test-enabled sessions only).
        case "ratchet_message":
            chatUI.onRatchetMessage(d);
            return;
        case "ratchet_quarantine":
            chatUI.onRatchetQuarantine(d);
            return;
        case "ratchet_trust":
            chatUI.onRatchetTrust(d);
            return;
        case "ratchet_store_full":
            chatUI.onRatchetStoreFull();
            return;
        case "chat_pinned":
            chatUI.onChatPinned(d, true);
            return;
        case "chat_unpinned":
            chatUI.onChatPinned(d, false);
            return;
        case "chat_reaction":
            chatUI.onChatReaction(d);
            return;
        case "poll_changed":
            refreshPolls(d);
            return;
        case "discussion_changed":
            void discussionChanged(d);
            return;
        case "conversation_changed":
            void conversationChanged(d);
            return;
        // Private-group activity: addressed relays, no content. Like typing,
        // they change nothing in the tree and return early.
        case "conversation_typing":
            conversationTyping(d);
            return;
        case "conversation_read":
            conversationRead(d);
            return;
        case "private_call":
            void privateCallChanged(d);
            void conversationChanged();
            return;
        case "private_call_signal":
            void privateCallSignal(d);
            return;
        case "position": {
            reconcileSpatialVoice();
            const member = state.clients.find(client => client.client_id === d.client_id);
            if (state.settings?.positional_audio && d.channel_id === state.myChannelID && member?.channel_id === state.myChannelID && d.client_id !== state.myClientID) {
                remoteAudio.spatialVoice?.remote(d.client_id, d);
                remoteAudio.spatialVoice?.update(true);
            }
            return;
        }
        // (120) typing relay. Returns early like the other chat events: an
        // indicator changes nothing in the tree and must not trigger a redraw
        // of it on every keystroke of every user.
        case "typing":
            chatUI.onTyping(d);
            return;
        case "dm_delivered":
            chatUI.onDelivered(d);
            return;
        case "dm_read":
            chatUI.onRead(d);
            return;
        case "emoji_added":
            chatUI.onEmojiAdded();
            return;
        case "announcement":
            chatUI.onAnnouncement(d);
            return;
        case "server_shutdown_scheduled": {
            const seconds = Math.max(1, Math.round(Number(d?.seconds) || 0));
            // Minutes only when exact, so the warning never overstates the time left.
            const text = seconds >= 60 && seconds % 60 === 0
                ? t("runtime.shutdownScheduledMinutes", { minutes: seconds / 60 })
                : t("runtime.shutdownScheduledSeconds", { seconds });
            toast(text, "warn", "conn");
            // Only the imminent server_shutdown (below) arms drop suppression:
            // the server always sends it right before closing, so an unrelated
            // network loss during a long countdown still announces normally.
            return;
        }
        case "server_shutdown":
            if (!actionSoundsSuppressed()) {
                playAlert("server_shutdown");
                toast(t("runtime.shutdown"), "warn", "conn");
                // A live shutdown's socket closes imminently, so the following
                // drop is expected and needs no second alert. Guarded by the
                // replay check: a journal replay (tab switch) must not arm a
                // marker for a connection that already dropped.
                shutdownNotice.announce(state.activeTabID, 30000);
            }
            break;
        case "kicked": {
            const self = d.client_id === state.myClientID;
            const removal = d.ban ? "banned" : d.from_server ? "kicked" : "kicked_channel";
            const description = self ? (d.ban ? t("runtime.selfBanned") : d.from_server ? t("runtime.selfKicked") : t("runtime.selfRemoved")) : t(d.ban ? "runtime.clientBanned" : "runtime.clientKicked");
            // (385) kicks dispatch through the notification matrix.
            window.__noxaNotify?.notify("kick", description + (d.reason ? t("runtime.reason", { reason: d.reason }) : ""),
                { className: "messages", kind: "warn", soundEvent: d.ban ? "ban" : "kick", noSound: self,
                    speechKey: JSON.stringify([d.client_id, d.channel_id, d.by_client_id, d.reason]),
                    speaker: state.clients.find(client => client.client_id === d.client_id),
                    speechEvent: !self && !d.ban ? (d.from_server ? "user_kicked" : "user_kicked_channel") : undefined });
            if (self && !actionSoundsSuppressed()) {
                if (d.from_server || d.ban) {
                    state.lastConnect = null;
                    reconnectGeneration++;
                }
                playAlert(removal);
            }
            if (state.settings?.sys_kick !== false) { // (130) category filter
                sysMsg(t("runtime.kicked", { id: d.client_id, reason: d.reason ? " (" + d.reason + ")" : "" }));
            }
            break;
        }
        case "stream_watch_started":
            if (!actionSoundsSuppressed() && isCurrentPublication(d)) playAlert("stream_watch_started", { eventKey: JSON.stringify([d.publisher_id, d.slot, d.generation]) });
            return;
        case "stream_upload_changed":
            refreshStreamUploads(d);
            return;
        case "stream_watch_resume":
            noteResumeWatch(d);
            return;
        case "screenshare_changed": {
            // (73) remember who is sharing: the grid labels those tiles, and
            // the camera-off detector (61) must not mistake a still desktop
            // for a switched-off camera.
            const sharer = state.clients.find((c) => c.client_id === d.client_id);
            if (sharer) {
                if (d.active && !sharer.sharing && !actionSoundsSuppressed()) {
                    window.__noxaPolish?.recordNotification("stream_started", t("runtime.shareStarted", { name: clientName(d.client_id) }), { uid: sharer.unique_id, channelID: sharer.channel_id });
                }
                sharer.sharing = !!d.active;
            }
            videoRefreshNames();
            sysMsg(t(d.active ? "runtime.shareStarted" : "runtime.shareStopped", { name: clientName(d.client_id) }));
            break;
        }
        case "avatar_changed":
            state.avatars.delete(d.unique_id);
            fetchAvatar(d.unique_id);
            videoRefreshNames();
            break;
    }
    resolveTrackUsers();
    reconcileSpatialVoice();
    // (389) the snapshot arrives once at login, so only the live join/leave/
    // move events can ever show a channel crossing its watch threshold.
    window.__noxaNotify?.checkChannelWatch();
    renderTree();
    videoRefreshNames();
    syncChannelMedia();
});

// Encrypted channel media (Task 2): the roster names each member's media
// device; keys are only ever sent to, and accepted from, those devices.
// A move of the same peer into another channel is a new key scope.
function syncChannelMedia() {
    const media = channelMedia();
    if (!media) return;
    if (state.myChannelID > 0 && media.identity && state.myChannelID !== media.identity.channelID) media.rescope(state.myChannelID);
    media.setRoster(state.clients);
}
// Delivered media-key controls (authenticated ratchet controls; never chat,
// activity, notifications or history).
window.runtime.EventsOn("media_key", payload => {
    const event = parseRuntimeObject(payload);
    if (!event) return;
    // (#12) Private-call keys belong to the call, never to channel voice.
    if (event.scope?.type === "call-media") { receiveCallMediaKey(event); return; }
    const result = receiveMediaKey(event);
    const startup = voiceStartupKeys;
    if (result?.reason === "inactive" && startup?.scope === voiceMediaScope()) {
        startup.keys.receive({ ...event, senderDevice: event.sender_device, expiresAt: event.expires_at }, state.myChannelID);
    }
});
const encryptionContext = () => ({ tabID: state.activeTabID, generation: state.serverGeneration, sessionGeneration: state.sessionGeneration });
const connectionEncryptionTooltip = createEncryptionTooltip($("conn-lock"), { context: encryptionContext });
const voiceEncryptionTooltip = createEncryptionTooltip($("voice-e2ee"), { context: encryptionContext, voiceOnly: true });
for (const event of ["tab_reset", "disconnected", "tab_disconnected"]) window.runtime.EventsOn(event, () => {
    connectionEncryptionTooltip.close();
    voiceEncryptionTooltip.close();
});
export function renderVoiceEncryptionStatus(status) {
    updateMemberMediaIndicators(state, status);
    const element = $("voice-e2ee");
    if (!element) return;
    const text = compactMediaEncryptionStatus(status);
    setStatusIcon(element, "lock", text || t("security.details.title"));
    element.hidden = !text;
    element.dataset.state = status?.state || "off";
    connectionEncryptionTooltip.update();
    voiceEncryptionTooltip.update();
    videoRefreshNames(); // tiles follow the verified key accounts
}
onChannelMediaStatus(renderVoiceEncryptionStatus);
onChannelMediaStatus(status => { markVoiceJoinKeys(status); reportSlowVoiceJoin(); });

// ---------------------------------------------------------------------------
// Channel tree
// ---------------------------------------------------------------------------

// (303) recomputeClientCounts derives the [n/max] badge counts from the live
// client list: the snapshot's ClientCount is a point-in-time value that
// user_joined/left/moved never refresh. The hover card (8b) and windowed mode
// (349) read the same field.
// uidName resolves a unique ID to a nickname (whisper targets are addressed by
// unique ID, not client ID).
function uidName(uniqueID) {
    const c = state.clients.find((c) => c.unique_id === uniqueID);
    return c ? (c.nickname || c.unique_id) : uniqueID;
}

window.addEventListener("focus", () => {
    window.go.main.App.TrayClearMentions();
    trayUnread.clearUnseen();
});

$("details-close").onclick = () => setDetailsOpen(false);
$("details-toggle").onclick = () => {
    if (document.body.classList.contains("details-collapsed")) { state.selectedClientID = ""; renderClientCard(); setDetailsOpen(true); }
    else setDetailsOpen(false);
};
document.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && !document.body.classList.contains("details-collapsed") &&
        !document.querySelector(".dlg-overlay")) {
        setDetailsOpen(false);
    }
});

$("chat-target").addEventListener("focus", () => renderDirectTargets(true));
$("chat-target").addEventListener("input", () => renderDirectTargets(true));
$("chat-target-toggle").onpointerdown = (event) => event.preventDefault();
$("chat-target-toggle").onclick = () => {
    const opening = $("chat-target-options").classList.contains("hidden");
    if (!opening) { hideDirectTargets(); return; }
    renderDirectTargets(true);
    $("chat-target").focus();
};
document.addEventListener("pointerdown", (event) => {
    if (!event.target.closest("#chat-target-picker")) hideDirectTargets();
});

$("chat-scope").onchange = () => setDirectTargetVisible($("chat-scope").value === "direct");

$("chat-send").onclick = sendChat;
$("chat-text").addEventListener("keydown", (e) => {
    if (e.key !== "Enter" || e.shiftKey || e.isComposing) return;
    e.preventDefault();
    sendChat();
});
const microphoneSenders = createMicrophoneSenderOwner();
let mediaLimitsSequence = 0;

// (13) Priority-speaker self toggle in the voice bar.
let priorityRequest = null;
$("voice-prio").onclick = async () => {
    if (priorityRequest && mediaScopeIsCurrent(priorityRequest)) return;
    const scope = captureMediaScope();
    const active = !state.myPriority;
    priorityRequest = scope;
    let err;
    try { err = await window.go.main.App.SetPrioritySpeakerForTab(scope.tabID, active); }
    catch (error) { err = String(error); }
    if (priorityRequest !== scope) return;
    priorityRequest = null;
    if (!mediaScopeIsCurrent(scope)) return;
    if (err) {
        sysMsg(t("runtime.priorityFailed", { error: err }));
        return;
    }
    // The authoritative role event/snapshot updates local state.
};
window.addEventListener("online", nudgeICERestart);
navigator.connection?.addEventListener?.("change", nudgeICERestart);
createResumeDetector({ onResume: recoverAfterResume });

// Server->client ICE and renegotiation.
window.runtime.EventsOn("media_limits_changed", () => {
    mediaLimitsSequence++;
    refreshLiveMediaLimits();
});

window.runtime.EventsOn("ice", (json) => {
    const pc = state.pc;
    if (!pc) return;
    const c = parseRuntimeObject(json);
    if (!c) return;
    const generation = state.serverGeneration;
    // Native ICE events may beat the offer's asynchronous answer. Queue them
    // behind that negotiation so the remote description exists before adding
    // candidates, and discard work belonging to a replaced voice session.
    void queuePeerNegotiation(pc, async () => {
        if (state.pc !== pc || state.serverGeneration !== generation || !pc.remoteDescription) return;
        await pc.addIceCandidate({
            candidate: c.candidate,
            sdpMid: c.sdp_mid || null,
            sdpMLineIndex: c.sdp_mline_index ?? null,
        });
    }).catch(() => {});
});

window.runtime.EventsOn("offer", (json) => {
    const pc = state.pc;
    const o = parseRuntimeObject(json);
    if (!pc || !o || typeof o.sdp !== "string") return;
    const generation = state.serverGeneration;
    // Wails does not observe a returned event-handler promise. Contain every
    // async rejection here so a failed renegotiation cannot surface globally.
    // A tab reset may replace both the active backend and its peer while the
    // offer is pending, so never answer through the new backend for old SDP.
    void answerRemoteOffer(pc, generation, o.sdp).catch(() => {
        if (state.pc !== pc || state.serverGeneration !== generation) return;
        // Exhausted SDP retries require a fresh media transport. Retain audio
        // preferences and the channel's keys (see the audio recovery rebuild);
        // teardown stops camera/screen capture before recovery.
        endShareForReconnect();
        resetVoiceSession({ retainMedia: true });
        void ensureVoiceForChannel();
    });
});

$("ptt-btn").addEventListener("mousedown", (e) => { e.preventDefault(); setPTT(true); });
["mouseup", "mouseleave"].forEach((ev) => $("ptt-btn").addEventListener(ev, () => setPTT(false)));
$("ptt-btn").addEventListener("keydown", (event) => {
    if (!isActivationKey(event.key) || event.repeat) return;
    event.preventDefault();
    setPTT(true);
});
$("ptt-btn").addEventListener("keyup", (event) => {
    if (!isActivationKey(event.key)) return;
    event.preventDefault();
    setPTT(false);
});
$("ptt-btn").addEventListener("blur", () => setPTT(false));

$("voice-mute").onclick = () => {
    if (state.deafened) {
        setDeafened(false);
        state.muted = true; // An explicit unmute overrides the pre-deafen state.
    }
    state.muted = !state.muted;
    reconcileNotificationMute();
    syncMuteButton($("voice-mute"), state.muted);
    window.go.main.App.SetMuted(state.muted);
    if (state.muted) playEvent("mic_off");
    else playEvent("mic_on");
    applyVoiceState();
    renderTree();
    publishAudioState();
};
syncMuteButton($("voice-mute"), state.muted);

let mutedBeforeDeafen = false;
window.runtime.EventsOn("update_connection_restoring", audio => {
    state.deafened = audio?.deafened === true;
    state.muted = audio?.muted === true || state.deafened;
    mutedBeforeDeafen = audio?.muted_before_deafen === true;
    reconcileNotificationMute();
    syncMuteButton($("voice-mute"), state.muted);
    $("remote-video").muted = state.deafened;
    applyVoiceState();
    refreshVoicePlayback();
    renderTree();
});
// Update handover: the updated app takes over this session, so this one goes
// silent at once. The silence is its own gate, separate from the user's mute
// and deafen state (which the server keeps), so no toggle can lift it; it
// ends only if the handover is abandoned.
window.runtime.EventsOn("update_handover", phase => {
    if (phase !== "commit" && phase !== "abandon") return;
    state.handoverSilenced = phase === "commit";
    applyVoiceState();
    applyOutputSettings($("remote-video"));
    refreshVoicePlayback();
});
function setDeafened(on) {
    if (updateStartupBlocked()) return;
    if (state.deafened === on) return;
    if (on) { mutedBeforeDeafen = state.muted; state.muted = true; }
    else state.muted = mutedBeforeDeafen;
    state.deafened = on;
    reconcileNotificationMute();
    syncMuteButton($("voice-mute"), state.muted);
    window.go.main.App.SetMuted(state.muted);
    applyVoiceState();
    refreshVoicePlayback();
    applyOutputSettings($("remote-video")); // keeps every output gate, handover silence included
    playEvent(on ? "deafen_on" : "deafen_off");
    renderTree();
    publishAudioState();
}

function isEditableElement(el) {
    if (!el || el === document.body) return false;
    if (el.isContentEditable || el.tagName === "TEXTAREA" || el.tagName === "SELECT") return true;
    if (el.tagName !== "INPUT") return false;
    return !["button", "checkbox", "radio", "range", "color", "file", "submit", "reset", "image"].includes((el.type || "text").toLowerCase());
}

let whisperReplyRequest = null;
window.runtime.EventsOn("hotkey", async (action) => {
    if (updateStartupBlocked()) return;
    if (["ptt_down", "ptt_up"].includes(action)) {
        const preview = new CustomEvent("noxa-mic-test-ptt", { detail: action, cancelable: true });
        if (!window.dispatchEvent(preview)) { setPTT(false); return; }
    }
    if (action === "mute_toggle") {
        $("voice-mute").click();
        return;
    }
    if (action === "deafen_toggle") {
        const { state, setDeafened, sysMsg } = window.__noxa;
        setDeafened(!state.deafened);
        sysMsg(state.deafened ? t("runtime.deafened") : t("runtime.undeafened"));
        return;
    }
    // (293) compact mode toggle.
    if (action === "compact_toggle") {
        toggleCompact();
        return;
    }
    // (341) zen mode toggle.
    if (action === "zen_toggle") {
        window.__noxaPolish?.toggleZen();
        return;
    }
    // (33) Whisper reply: arm whisper at the last whisperer, re-press restores
    // the whisper list it replaced (arming permanently would silently reroute
    // every later transmission).
    if (action === "whisper_reply") {
        if (whisperReplyRequest && mediaScopeIsCurrent(whisperReplyRequest)) return;
        const scope = captureMediaScope();
        if (state.whisperArmed) {
            const prev = state.whisperPrev || { clients: [], channels: [], active: false };
            whisperReplyRequest = scope;
            const error = await setWhisperRouting(prev, scope);
            if (whisperReplyRequest === scope) whisperReplyRequest = null;
            if (error === null) return;
            if (error) { sysMsg(t("runtime.whisperFailed", { error })); return; }
            state.whisperArmed = false;
            state.whisperTargetUID = "";
            state.whisperPrev = null;
            renderVoiceStatus();
            sysMsg(t("runtime.whisperDisarmed"));
            return;
        }
        if (!state.lastWhispererUID) {
            toast(t("runtime.noWhisper"), "info", "alert");
            return;
        }
        const s = state.settings || {};
        const previous = {
            clients: [...(s.whisper_clients || [])], channels: whisperChannelsFor(s, state.lastConnect?.addr), active: !!s.whisper_active,
        };
        const target = state.lastWhispererUID;
        whisperReplyRequest = scope;
        const error = await setWhisperRouting({ clients: [target], channels: [], active: true }, scope);
        if (whisperReplyRequest === scope) whisperReplyRequest = null;
        if (error === null) return;
        if (error) { sysMsg(t("runtime.whisperFailed", { error })); return; }
        state.whisperPrev = previous;
        state.whisperTargetUID = target;
        state.whisperArmed = true;
        renderVoiceStatus();
        sysMsg(t("runtime.whisperArmed", { name: uidName(target) }));
        return;
    }
    // Typing in any text field (chat, login, settings, filters) never opens
    // the microphone. A release is always honoured, so focusing a field while
    // talking cannot leave the microphone stuck open.
    if (action === "ptt_down" && document.hasFocus() && isEditableElement(document.activeElement)) return;
    if (state.micState === "none" || state.micState === "denied") return;
    if ((state.settings?.activation_mode || "ptt") !== "ptt") return;
    setPTT(action === "ptt_down");
});

// (293) compact mode: mini window with the voice bar and current speaker
// only. Toggled from the View menu or the compact hotkey.
function toggleCompact() {
    const on = !document.body.classList.contains("compact");
    if (on) window.__noxaFiles?.activateWorkspaceTab?.("chat", { focus: false });
    document.body.classList.toggle("compact", on);
    window.__noxaFiles?.restoreVisibleWorkspaceFocus?.();
    if (state.settings) {
        state.settings.compact_mode = on;
        window.go.main.App.SaveSettings(state.settings);
    }
}

// (298) keyboard navigation pass: Esc closes the topmost dialog/menu;
// arrow keys move through the channel tree; Enter joins the focused channel.
document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
        const ctx = document.querySelector(".ctx-menu");
        if (ctx) {
            ctx.remove();
            e.stopPropagation();
            return;
        }
        return;
    }
    // Arrow navigation in the channel tree (when it or a row has focus).
    if (!["ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight", "Enter", " "].includes(e.key)) return;
    const tree = $("channel-tree");
    const rows = [...tree.querySelectorAll(".channel, .client")];
    if (rows.length === 0) return;
    const activeEl = document.activeElement;
    const idx = rows.indexOf(activeEl);
    if (isActivationKey(e.key)) {
        if (idx >= 0) {
            e.preventDefault();
            activeEl.click();
        }
        return;
    }
    if (!tree.contains(activeEl) && idx < 0) return;
    if ((e.key === "ArrowLeft" || e.key === "ArrowRight") && idx >= 0) {
        e.preventDefault();
        if (activeEl.classList.contains("channel")) {
            const channelID = Number(activeEl.dataset.chid);
            const expanded = activeEl.getAttribute("aria-expanded");
            if (e.key === "ArrowRight" && expanded === "false") {
                setChannelExpanded(channelID, true);
                tree.querySelector(`.channel[data-chid="${channelID}"]`)?.focus();
            } else if (e.key === "ArrowRight" && expanded === "true") {
                activeEl.closest(".channel-node")?.querySelector(
                    ":scope > .channel-members > .client, :scope > .channel-children > .channel-node > .channel")?.focus();
            } else if (e.key === "ArrowLeft" && expanded === "true") {
                setChannelExpanded(channelID, false);
                tree.querySelector(`.channel[data-chid="${channelID}"]`)?.focus();
            } else if (e.key === "ArrowLeft") {
                activeEl.closest(".channel-children")?.closest(".channel-node")
                    ?.querySelector(":scope > .channel")?.focus();
            }
        } else if (e.key === "ArrowLeft") {
            activeEl.closest(".channel-members")?.closest(".channel-node")
                ?.querySelector(":scope > .channel")?.focus();
        }
        return;
    }
    e.preventDefault();
    const next = e.key === "ArrowDown" ? Math.min(rows.length - 1, idx + 1) : Math.max(0, idx - 1);
    rows[next < 0 ? 0 : next].focus();
});

window.runtime.EventsOn("hotkey_binding", (binding) => {
    if (binding.action !== "ptt") return;
    state.pttShortcutStatus = { spec: binding.spec };
    renderVoiceHints();
});
window.runtime.EventsOn("hotkey_status", (st) => {
    if (st.action === "ptt") {
        state.pttShortcutStatus = { ...state.pttShortcutStatus, ...st };
        renderVoiceHints();
    }
    const el = $("hotkey-status");
    const action = { mute_toggle: t("runtime.actionMute"), deafen_toggle: t("runtime.actionDeafen"), ptt: t("runtime.actionPTT") }[st.action] || String(st.action || t("runtime.actionVoice")).replaceAll("_", " ");
    if (st.registered) {
        el.textContent = t("runtime.shortcutActive", { action });
        el.classList.remove("err");
        el.title = t("runtime.hotkeyActive", { action: st.action });
    } else {
        el.textContent = t("runtime.shortcutUnavailable", { action });
        el.classList.add("err");
        el.title = t("runtime.hotkeyFailed", { action: st.action, error: st.error || "" });
        toast(t("runtime.hotkeyToast", { action: st.action, error: st.error || t("runtime.registrationFailed") }), "warn", "conn");
    }
});

// TALK banner: visible whenever PTT is live or we are speaking.
function updateTalkBanner() {
    const me = state.clients.find((c) => c.client_id === state.myClientID);
    const talking = !state.muted && (state.pttActive || !!(me && me.is_speaking));
    $("talk-banner").textContent = "● " + t("polish.talking");
    $("talk-banner").classList.toggle("hidden", !talking);
}

// Screen share (69-72, 85) + low-bandwidth mode (88) — implemented in video.js.

$("voice-video").onclick = () => cameraToggle();

$("voice-screen").onclick = () => shareToggle();

$("voice-lowbw").onclick = () => setLowBandwidth(!isLowBandwidth(), true);

// Whisper (re-applied from settings after connect) -----------------------------

async function applyWhisperSettings() {
    const s = state.settings;
    if (!s || !s.whisper_active) return;
    const channels = whisperChannelsFor(s, state.lastConnect?.addr);
    if ((s.whisper_clients?.length || 0) === 0 && channels.length === 0) return;
    const error = await setWhisperRouting({ clients: s.whisper_clients || [], channels, active: true });
    if (error) sysMsg(t("runtime.whisperConfig", { error }));
}

// ---------------------------------------------------------------------------
// Permissions
// ---------------------------------------------------------------------------

async function refreshPermissions() {
    const area = $("perm-area");
    const targetID = state.selectedClientID || state.myClientID;
    const target = state.clients.find(client => client.client_id === targetID);
    const self = targetID === state.myClientID;
    if (state.authorizationModel === "pending" || (state.selectedClientID && !target)) {
        area.replaceChildren();
        return;
    }
    const heading = document.createElement("h3");
    heading.textContent = self ? t("roles.myRoles") : t("roles.memberRoles", { name: target.nickname || target.unique_id });
    const help = document.createElement("p");
    help.textContent = !self ? t("roles.memberAccessHelp") : t(state.ownAuthority === "owner" ? "roles.ownerAccessHelp" :
        state.ownAuthority === "administrator" ? "roles.administratorAccessHelp" : "roles.ownAccessHelp");
    area.replaceChildren(heading, help);
    if (self && (state.ownAuthority === "owner" || state.ownAuthority === "administrator")) {
        const authority = document.createElement("strong");
        authority.className = "role-chip";
        authority.textContent = t(`roles.authority.${state.ownAuthority}`);
        area.appendChild(authority);
    }
    const roles = target?.roles || [];
    for (const role of [...roles].sort((a, b) => b.position - a.position)) area.appendChild(roleChip(role));
    if (!self && roles.length === 0) {
        const empty = document.createElement("p");
        empty.textContent = t("roles.noAssignedRoles");
        area.appendChild(empty);
    }
}

// ---------------------------------------------------------------------------
// Shared namespace for menu.js and settings-ui.js
// ---------------------------------------------------------------------------

window.__noxa = {
    voiceJoinTiming,
    videoPresentationDiagnostics, connectionOverlay,
    prefillLogin: loginMemory.select,
    soundEngine,
    speechQueue,
    startupInitialized,
    updateStartupConfirmed: () => updateStartupConfirmed,
    updateReconnectAudio: () => ({ muted: state.muted, deafened: state.deafened, mutedBeforeDeafen }),
    completeUpdateReconnect: result => completeReconnect({ addr: result.addr, nick: result.nick,
        displayName: result.displayName || "", bookmark: result.bookmark || "", pw: "", spw: "" }, null, result.tab_id),
    startTabReconnect,
    state, $, toast, announceLive, sysMsg, showLogin, showWorkspace, disconnect, sendChat, setPTT, noteActivity,
    setDeafened, joinChannelLocally, refreshPermissions, applyVoiceState, applyOutputSettings, applyLiveAudioSettings,
    startVADMonitor: startVoiceMonitor, stopVADMonitor: stopVoiceMonitor, prepareChannelMicrophone, readRemoteAudioLevel,
    connectFromLogin, renderTree, setChannelExpanded, setDetailsOpen, setDirectTargetVisible,
    trayUnread, syncTrayUnread,
    clientName, initials, fetchAvatar,
    verifiedMediaAccount: clientID => channelMedia()?.verifiedAccount?.(clientID) || "",
    applyAppearance, toggleCompact, recentChannels, syncOwnChannel,
    playConnectionCue: (event = "connection_connected") => playEvent(event),
    startQualitySampler, stopQualitySampler,
    voiceOutputDevice: () => ({ active: !!remoteChain.ctx && remoteChain.ctx.state !== "closed", id: typeof remoteChain.ctx?.sinkId === "string" ? remoteChain.ctx.sinkId : "" }),
    checkCertificateClock,
    ensureVoiceForChannel, resetVoiceSession, retryMicrophoneAccess, renderVoiceStatus,
    stopPrivateCall,
    // (70) shared system audio controls for the screen tile's context menu.
    shareAudioCtl: {
        get: (clientID) => {
            const n = shareAudio.get(String(clientID));
            return n ? { muted: n.muted, volume: n.volume } : null;
        },
        setMuted: (clientID, muted) => {
            const n = shareAudio.get(String(clientID));
            if (!n) return;
            if (n.uid) {
                void setUserShareMuted(n.uid, muted).catch(error => sysMsg(String(error)));
                return;
            }
            n.muted = !!muted;
            applyShareAudio(clientID);
        },
        setVolume: (clientID, pct) => {
            const n = shareAudio.get(String(clientID));
            if (!n) return;
            if (n.uid) {
                void setUserShareVolume(n.uid, pct).catch(error => sysMsg(String(error)));
                return;
            }
            n.volume = Math.max(0, Math.min(200, pct | 0));
            applyShareAudio(clientID);
        },
        // Multiview ducking: scales screen-share audio only, never voice.
        setStageGains: setShareAudioStageGains,
    },
};

void initWindowControls();
initModalSystem();
initSounds();
initClosingAudio();
initMenu();
installSettingsLauncher();
void initGamingOverlay();
initChannelUndocking();
initStudio();
initClientInfo();
initVideo();
initUpdater();
initPermsUI(); // roles-v1 access and moderation UI
initFilesUI(); // wave-7 file browser/transfers (registers window.__noxaFiles)
initMobileAnnouncement();
initReadSync();
initTabs();    // wave-8a server tabs (registers window.__noxaTabs)
initSocialUI(); // wave-8b presence/contacts/hover (registers window.__noxaSocial)
initMetaUI();   // wave-8b debug/stats/onboarding (registers window.__noxaMeta)
initPolishUI(); // wave-8c polish/a11y (registers window.__noxaPolish)
initNotifications(); // wave-9 notification matrix (registers window.__noxaNotify)
initNativeToasts(); // (501) Windows Action Center notifications
chatUI.initChat(); // wave-5b chat UI (must run after __noxa exists)
initDirectMessages(); // Direct › Messages view (after the chat composer exists)
initWorkspace();
initAppShell(); // top bar search/ping, sidebar sections, voice card

// A replacement is ready only once native settings and all UI modules have
// initialized. A startup exception leaves the old app's recovery guard active.
const updateStartupConfirmed = startupInitialized.then(async ready => {
    if (!ready) return false;
    await window.go.main.App.ConfirmUpdateStartup();
    return true;
}).catch(error => { console.warn("Update startup confirmation failed", error); return false; });

// (90) noxa:// invites from the OS: confirmed here, then joined through the
// login form exactly like a pasted invite. One prompt at a time.
let deepLinkPrompt = false;
async function openDeepLink(url) {
    if (deepLinkPrompt) return;
    deepLinkPrompt = true;
    try {
        await handleDeepLink(url, {
            confirm: invite => confirmDialog({ title: t("midnight.deepLinkTitle"),
                message: t("midnight.deepLinkConfirm", { channel: invite.channelID, address: invite.address }),
                confirmLabel: t("midnight.deepLinkOpen"), cancelLabel: t("common.cancel") }),
            join: async link => {
                // A login already in flight would swallow this one: refuse it visibly.
                if ($("login-connect").disabled) { toast(t("midnight.deepLinkBusy"), "warn"); return; }
                showLogin();
                // select() clears typed and saved passwords, so no secret for
                // another server reaches the invite's server; the nickname stays.
                await loginMemory.select({ addr: link, nickname: $("login-nick").value.trim(), display_name: $("login-display-name").value.trim() });
                // The user retargeted the form during the lookup: leave it to them.
                if ($("login-addr").value.trim() === link) void connectFromLogin();
            },
        });
    } finally { deepLinkPrompt = false; }
}
window.runtime?.EventsOn?.("deep_link", url => { void openDeepLink(url); });
// Drained even when the settings read failed, so later links are not held.
void startupInitialized.catch(() => false).then(async () => {
    await openDeepLink(await window.go.main.App.TakeDeepLink());
}).catch(error => console.warn("Deep link failed", error));

// C20: the first start after an update restart greets with the wordmark.
void Promise.resolve(window.go?.main?.App?.StartedAfterUpdate?.())
    .then(async afterUpdate => {
        if (afterUpdate === true && await startupInitialized && !updateStartupBlocked()) playUpdateIntro();
    })
    .catch(() => { /* An older native side has no flag: no intro. */ });

const stopAvatarPlayback = manageAvatarPlayback(document.body);
window.addEventListener("pagehide", stopAvatarPlayback, { once: true });

export { $, channelCapacity, syncTrayVoice, trayUnread, state, startQualitySampler, remoteAudio, applyDucking, applyOutputSettings, attachRemoteAudio, attachShareAudio, detachRemoteAudio, reconcileSpatialVoice, remoteChain, selectAudioOutput, shareAudio, trackUserReceivers, channelAudioAttached, recoverVoiceTransport, expandMyBranch, renderTree, announceLive, toast, loginFeedback, loginMemory, showLogin, showWorkspace, reconnectGeneration, shutdownNotice, tabReconnects, connectionOverlay, uidName, microphoneSenders, mediaLimitsSequence, updateTalkBanner, applyWhisperSettings, refreshPermissions };
