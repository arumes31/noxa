import { setStatusIcon } from "./icons.js";
import { maintainRelay } from "./relay-renewal.js";
import { updateStartupBlocked } from "./update-transition.js";
import { stopDisplayCapture } from "./display-capture-lease.js";
import { watchMicrophone } from "./microphone-recovery.js";
import { voiceSendEncoding, setVoiceSenderParameters } from "./voice-priority.js";
import { updateMemberMediaIndicators } from "./member-media-indicator.js";
import { voiceTransportFailed } from './voice-transport-recovery.js';
import { stopPrivateCall, applyPrivateCallAudioSettings } from "./private-calls.js";
import { disposeStudio } from "./studio-launcher.js";
import { refreshVoicePlayback } from "./voice-messages.js";
import { updateConversationDucking } from "./sounds.js";
import { startMicMeter, stopMicMeter, captureConstraints, markCaptureProfile, applyCaptureProfile, renderMicStatus } from "./audio.js";
import { microphoneSendTrack, disposeMicrophoneGate, replaceMicrophoneGate } from "./voice-gate.js";
import { videoTrackAdded, videoTrackRemoved, clearVideoGrid, setLowBandwidth, parseTrackID, SLOT_SCREEN_AUDIO, resetCameraState, renegotiate, applyVideoLimits } from "./video.js";
import { startStreamSession, stopStreamSession, streamSessionIsCurrent, receiveStreamTrack, removeStreamTrack, receiveShareAudio, removeShareAudio } from "./stream-controls.js";
import { startRemoteMedia, reconcileRemoteMedia, gatePresents } from "./remote-media.js";
import { startChannelMedia, stopChannelMedia, channelMedia, mediaErrorText } from "./channel-media.js";
import { beginVoiceJoin, markVoiceJoin } from "./voice-join-timing.js";
import { MediaKeyStartupInbox } from "../../../shared/media-keys.js";
import { remoteTrackID } from "./media-track-id.js";
import { attributeReceiver, releaseReceiver } from "./remote-receivers.js";
import { t } from "./i18n.js";
import { describeCallConnection, initialCallConnection, reduceCallConnection, trackIsFlowing } from "./call-connection-state.js";
import { renderVoiceHints } from "./workspace-ui.js";
import { $, syncTrayVoice, state, remoteAudio, applyDucking, applyOutputSettings, attachRemoteAudio, attachShareAudio, detachRemoteAudio, reconcileSpatialVoice, remoteChain, selectAudioOutput, shareAudio, trackUserReceivers, channelAudioAttached, recoverVoiceTransport, toast, uidName, microphoneSenders, mediaLimitsSequence, updateTalkBanner } from "./main.js";
import { reportSlowVoiceJoin, sysMsg } from "./main-chat.js";
import { prepareChannelMicrophone, applyVoiceState, startVoiceMonitor, stopVoiceMonitor, setPTT } from "./main-voice-controls.js";

// ---------------------------------------------------------------------------
// Voice
// ---------------------------------------------------------------------------

let voiceSessionEpoch = 0;
let voiceStartupKeys = null;
let retainedVoiceMedia = null;
const voiceMediaOwners = new WeakMap();
function stopOwnedVoiceMedia(media, owner) {
    if (channelMedia() === media && voiceMediaOwners.get(media) === owner) stopChannelMedia();
}
const voiceMediaScope = () => JSON.stringify([voiceConnectionScope(), state.myChannelID, state.myClientID]);
let intentionalVoiceDisconnectScope = "";
const voiceConnectionScope = () => JSON.stringify([state.activeTabID, state.serverGeneration, state.sessionGeneration]);

function stopVoiceForDisconnect() {
    intentionalVoiceDisconnectScope = voiceConnectionScope();
    resetVoiceSession();
}
let stopRemoteMedia = () => {};
let stopWatchingMicrophone = () => {};
let lostMicrophoneName = "";

function watchCurrentMicrophone() {
    stopWatchingMicrophone();
    const stream = state.localStream, pc = state.pc, epoch = voiceSessionEpoch;
    const track = stream?.getAudioTracks()[0];
    stopWatchingMicrophone = watchMicrophone(track, lost => {
        if (state.pc !== pc || state.localStream !== stream || voiceSessionEpoch !== epoch || !stream.getAudioTracks().includes(lost)) return;
        lostMicrophoneName = lost.label;
        const sent = microphoneSendTrack(lost);
        disposeMicrophoneGate(lost);
        lost.enabled = false;
        stream.removeTrack(lost); lost.stop();
        stopMicMeter(); stopVoiceMonitor(); setPTT(false);
        void microphoneSenders.detach(pc, sent).catch(() => {});
        setMicState("disconnected");
    });
}
let voiceStartPromise = null;
let voiceStartOwner = null;
let mediaLimitsRefresh = null;

// Invalidations carry no snapshot. Coalesce them around a fresh native read;
// an old tab/peer completion cannot update or tear down its replacement.
function refreshLiveMediaLimits() {
    const pc = state.pc;
    if (!pc) return; // Startup fetches again if its in-flight read was invalidated.
    const epoch = voiceSessionEpoch;
    const generation = state.serverGeneration;
    const session = state.sessionGeneration;
    const tabID = state.activeTabID;
    const clientID = state.myClientID;
    const ownsPeer = () => state.pc === pc && voiceSessionEpoch === epoch && state.serverGeneration === generation &&
        state.sessionGeneration === session && state.activeTabID === tabID && state.myClientID === clientID;
    if (mediaLimitsRefresh?.pc === pc && mediaLimitsRefresh.current()) return;
    const request = { pc, active: true };
    const current = () => request.active && mediaLimitsRefresh === request && ownsPeer();
    request.current = current;
    mediaLimitsRefresh = request;
    const starting = voiceStartPromise;
    let timer;
    const deadline = new Promise((_resolve, reject) => {
        timer = setTimeout(() => {
            request.active = false;
            reject(new Error(t("voice.mediaLimitsFailed")));
        }, 10000);
    });
    const update = (async () => {
        // Startup owns its initial offer and capture setup; never rebuild it
        // concurrently or reset its camera state after a live update completes.
        if (starting) await starting;
        while (current()) {
            const sequence = mediaLimitsSequence;
            const limits = await window.go.main.App.GetMediaLimitsForTab(tabID);
            if (!current()) return;
            if (sequence !== mediaLimitsSequence) continue;
            const result = await applyVideoLimits(limits, current);
            if (!current()) return;
            if (result?.dimensionsChanged) {
                // Refresh negotiated codecs while retaining the live transport;
                // the server's packet guards already enforce the new limits.
                await renegotiate(pc, generation, { iceRestart: true }, current);
            }
            request.appliedSequence = sequence;
            if (sequence === mediaLimitsSequence) return;
        }
    })();
    // Wails ignores callback promises. Contain rejection and invalidate pending
    // browser/bridge work before closing this exact peer on failure or timeout.
    void Promise.race([update, deadline]).catch(() => {
        if (mediaLimitsRefresh !== request || !ownsPeer()) return;
        request.active = false;
        resetVoiceSession();
        setVoiceStatus("voice unavailable");
        sysMsg(t("voice.mediaLimitsFailed"));
    }).finally(() => {
        clearTimeout(timer);
        request.active = false;
        if (mediaLimitsRefresh === request) {
            mediaLimitsRefresh = null;
            // An event can arrive after update resolves but before this promise
            // cleanup runs. It must not disappear into the completed request.
            if (ownsPeer() && request.appliedSequence !== mediaLimitsSequence) refreshLiveMediaLimits();
        }
    });
}

// Channel presence owns voice presence. There is deliberately no separate
// join/leave voice control: a confirmed local channel move establishes the
// session, while disconnecting or changing server tabs tears it down.
function ensureVoiceForChannel() {
    if (updateStartupBlocked()) return Promise.resolve(false);
    // A native disconnect can await transport shutdown. Retire capture now,
    // and do not let snapshots or recovery reopen it in the closing session.
    if (intentionalVoiceDisconnectScope === voiceConnectionScope()) return Promise.resolve(false);
    reconcileSpatialVoice();
    if (state.myChannelID > 0) stopPrivateCall();
    if (state.myChannelID <= 0) {
        if (state.pc || state.localStream || voiceStartPromise ||
            state.micState === "none" || state.micState === "denied") {
            resetVoiceSession();
        }
        return Promise.resolve(false);
    }
    if (voiceStartPromise) return voiceStartPromise;
    if (state.pc) {
        if (!streamSessionIsCurrent(state.pc)) {
            // A channel move retains microphone voice, but publication and
            // viewing consent belong to the channel that granted them.
            for (const track of state.localStream?.getVideoTracks() || []) { track.stop(); state.localStream.removeTrack(track); }
            stopDisplayCapture(state.shareStream);
            state.shareStream = null;
            state.screenSharing = false;
            state.shareStarting = null;
            state.shareStopping = false;
            // The Studio's captures and program belong to the channel too.
            // After screenSharing=false: the move owns the share teardown, so
            // the Studio must not start a stop/renegotiation of its own.
            disposeStudio();
            resetCameraState();
            startStreamSession(state.pc, videoTrackAdded, videoTrackRemoved);
            for (const receiver of state.pc.getReceivers()) {
                const track = receiver.track;
                const trackID = remoteTrackID(state.pc, track);
                if (!trackID) continue;
                // Same gate as remote-media: nothing unauthenticated is attached.
                const gate = channelMedia()?.media;
                // Fail closed: a channel peer without a media session (stopped
                // or failed) presents nothing.
                if (!gatePresents(gate, receiver)) { const pc = state.pc; gate?.onAuthenticated(receiver, () => reconcileRemoteMedia(pc)); continue; }
                const parsed = parseTrackID(trackID);
                const publisher = state.clients.find(c => String(c.client_id) === parsed.clientID);
                if (track.kind === "video") receiveStreamTrack(track, publisher, trackID);
                else if (parsed.slot === SLOT_SCREEN_AUDIO) receiveShareAudio(track, parsed.clientID);
            }
        }
        if (voiceTransportFailed(state.pc)) {
            scheduleICERestart(state.pc);
            setVoiceStatus("voice connecting…");
            return Promise.resolve(false);
        }
        setVoiceStatus("voice on");
        return Promise.resolve(true);
    }
    const epoch = voiceSessionEpoch;
    const owner = {};
    const cancelled = new Promise(resolve => { owner.cancel = () => resolve(false); });
    voiceStartOwner = owner;
    setVoiceStatus("voice connecting…");
    const start = (async () => {
        try {
            return await startVoice(epoch);
        } catch (e) {
            // Reset releases startup ownership immediately, even when an old
            // browser/native operation has not returned yet.
            if (voiceStartOwner !== owner || epoch !== voiceSessionEpoch) return false;
            sysMsg(t("runtime.voiceFailed", { error: String(e) }));
            toast(t("runtime.voiceStartFailed"), "warn", "conn");
            teardownVoice();
            resetVoiceUI();
            setVoiceStatus("voice unavailable");
            return false;
        }
    })();
    voiceStartPromise = Promise.race([start, cancelled]).finally(() => {
        if (voiceStartOwner === owner) {
            voiceStartOwner = null;
            voiceStartPromise = null;
        }
    });
    return voiceStartPromise;
}

async function readInitialMediaLimits(tabID, stillRelevant) {
    let active = true;
    let timer;
    const deadline = new Promise((_resolve, reject) => {
        timer = setTimeout(() => {
            active = false;
            reject(new Error(t("voice.mediaLimitsFailed")));
        }, 10000);
    });
    const read = (async () => {
        while (active && stillRelevant()) {
            const sequence = mediaLimitsSequence;
            const limits = await window.go.main.App.GetMediaLimitsForTab(tabID);
            if (!active || !stillRelevant()) return null;
            if (sequence === mediaLimitsSequence) return { limits, sequence };
        }
        return null;
    })();
    try { return await Promise.race([read, deadline]); }
    finally { active = false; clearTimeout(timer); }
}

function resetVoiceSession({ retainMedia = false } = {}) {
    voiceSessionEpoch++;
    voiceStartupKeys?.keys.clear();
    voiceStartupKeys = null;
    voiceStartOwner?.cancel();
    voiceStartOwner = null;
    voiceStartPromise = null;
    teardownVoice({ retainMedia });
    resetVoiceUI();
    state.micState = "unknown";
    renderMicStatus($("mic-status"), "unknown");
}

// (25) Capture follows the joined channel's audio profile: a music channel is
// captured stereo with the browser's speech DSP off, everything else uses the
// user's own settings.
function audioConstraints() {
    return captureConstraints(state.channels.find((c) => c.ChannelID === state.myChannelID));
}

function microphoneFailureState(error) {
    return error?.name === "NotAllowedError" || error?.name === "SecurityError" ? "denied" : "none";
}

async function startVoice(expectedEpoch = voiceSessionEpoch) {
    const startup = { scope: voiceMediaScope(), keys: new MediaKeyStartupInbox() };
    voiceStartupKeys = startup;
    try { return await startVoiceAttempt(expectedEpoch, startup); }
    finally {
        startup.keys.clear();
        if (voiceStartupKeys === startup) voiceStartupKeys = null;
    }
}

async function startVoiceAttempt(expectedEpoch, startup) {
    const mediaOwner = {};
    const generation = state.serverGeneration;
    const tabID = state.activeTabID;
    const current = () => expectedEpoch === voiceSessionEpoch && state.serverGeneration === generation && state.activeTabID === tabID && state.myChannelID > 0;
    // Joining never requests a camera. A missing/denied microphone still
    // permits receiving media, sharing a screen, and explicitly enabling video.
    let micErr = null;
    let capturedStream;
    beginVoiceJoin();
    // The relay settings do not depend on the microphone: fetch them while it opens.
    const iceServersPending = Promise.resolve().then(() => window.go.main.App.GetICEServersForTab(tabID)).catch(() => null)
        .finally(() => { if (current()) markVoiceJoin("relay_settings"); });
    try {
        capturedStream = await navigator.mediaDevices.getUserMedia({
            audio: audioConstraints(),
            video: false,
        });
    } catch (e) {
        micErr = e;
        capturedStream = new MediaStream();
    }
    if (!current()) {
        capturedStream.getTracks().forEach((track) => track.stop());
        return false;
    }
    markVoiceJoin("microphone");
    state.localStream = capturedStream;
    setMicState(micErr === null ? "ok" : microphoneFailureState(micErr));
    // (25) record which profile this capture was taken with, so a later move
    // only re-captures when the profile actually changes.
    markCaptureProfile(state.localStream.getAudioTracks()[0],
        state.channels.find((c) => c.ChannelID === state.myChannelID));
    $("local-video").srcObject = null;
    $("local-video").classList.add("hidden");

    // ICE servers delivered by the server at connect (STUN/TURN); an empty
    // list means "client defaults" (plain RTCPeerConnection).
    const iceServers = await iceServersPending; // null: fall back to client defaults
    let mediaLimits = null;
    let limitsSequence = mediaLimitsSequence;
    try {
        if (current()) {
            const snapshot = await readInitialMediaLimits(tabID, current);
            mediaLimits = snapshot?.limits;
            limitsSequence = snapshot?.sequence;
        }
    } catch {
        capturedStream.getTracks().forEach((track) => track.stop());
        if (state.localStream === capturedStream) state.localStream = null;
        if (current()) throw new Error(t("voice.mediaLimitsFailed"));
        return false;
    }
    if (!current()) {
        capturedStream.getTracks().forEach((track) => track.stop());
        if (state.localStream === capturedStream) state.localStream = null;
        return false;
    }
    state.mediaLimits = mediaLimits;
    markVoiceJoin("media_limits");
    // Encryption first: without a working encrypted-media session no peer is
    // created (explicit error, never plaintext channel media).
    let media;
    try {
        // A transport-only replacement must keep receive keys and replay
        // windows. Peers on older clients will not re-send their current key
        // merely because our DTLS peer changed while membership stayed equal.
        const retained = retainedVoiceMedia;
        media = retained?.scope === voiceMediaScope() && retained.media === channelMedia() ? retained.media : null;
        if (media) {
            // Claim before awaiting release: a retired startup must never stop
            // the session this attempt is adopting.
            voiceMediaOwners.set(media, mediaOwner);
            await retained.released;
            if (!current() || channelMedia() !== media) throw new Error(mediaErrorText(new Error("closed")));
            media.setRoster(state.clients);
        } else media = await startChannelMedia({ tabID, channelID: state.myChannelID, roster: state.clients, onError: error => {
            toast(mediaErrorText(error), "warn");
            if (state.pc) resetVoiceSession();
        } });
    } catch (error) {
        capturedStream.getTracks().forEach((track) => track.stop());
        if (state.localStream === capturedStream) state.localStream = null;
        if (current()) throw new Error(mediaErrorText(error));
        return false;
    }
    if (current()) voiceMediaOwners.set(media, mediaOwner);
    if (!current()) {
        stopOwnedVoiceMedia(media, mediaOwner);
        capturedStream.getTracks().forEach((track) => track.stop());
        if (state.localStream === capturedStream) state.localStream = null;
        return false;
    }
    markVoiceJoin("key_session_started");
    startup.keys.drain(control => media.receive(control));
    const pc = media.protectPeer(iceServers && iceServers.length
        ? new RTCPeerConnection(media.peerConfig({ iceServers }))
        : new RTCPeerConnection(media.peerConfig()));
    // A replacement peer owns a new ICE-restart ladder. Dispose the previous
    // current owner's timer before publishing the replacement; callbacks from
    // that old peer can never affect the new one.
    if (state.pc && state.pc !== pc) resetICERestart(state.pc);
    state.pc = pc;
    retainedVoiceMedia = null;
    state.voiceTabID = tabID;
    maintainRelay(pc, {
        app: window.go.main.App, tabID,
        current: () => current() && state.pc === pc,
        restart: () => renegotiate(pc, state.serverGeneration, { iceRestart: true }, () => current() && state.pc === pc),
        onFailure: () => { if (current() && state.pc === pc) scheduleICERestart(pc); },
    });
    syncTrayVoice(); // joined: the tray leaves the gray "not in a channel" state
    // A queued event can run between the read helper returning and this
    // continuation installing the peer. Reconcile it after startup's offer.
    if (limitsSequence !== mediaLimitsSequence) refreshLiveMediaLimits();

    const audioTrack = state.localStream.getAudioTracks()[0];
    if (audioTrack) {
        const sent = await prepareChannelMicrophone(audioTrack);
        if (!current() || state.pc !== pc) {
            disposeMicrophoneGate(audioTrack);
            audioTrack.stop(); pc.close();
            stopOwnedVoiceMedia(media, mediaOwner);
            return false;
        }
        microphoneSenders.remember(pc, pc.addTransceiver(sent, { direction: "sendrecv", streams: [state.localStream], sendEncodings: [voiceSendEncoding()] }));
        applyVoiceState();
    } else {
        microphoneSenders.remember(pc, pc.addTransceiver("audio", { direction: "recvonly" }));
    }
    watchCurrentMicrophone();

    pc.onicecandidate = (e) => {
        if (current() && state.pc === pc && e.candidate) {
            // A candidate can arrive while teardown has already closed the
            // control bridge. There is nothing useful to show for that race,
            // but its rejected promise must not become an unhandled one.
            void window.go.main.App.SendICECandidateForTab(
                tabID, e.candidate.candidate, e.candidate.sdpMid || "", e.candidate.sdpMLineIndex || 0,
            ).catch(() => {});
        }
    };
    // (59) ICE restart: re-offer with iceRestart on failed/disconnected,
    // backing off 1s, 2s, 5s, 15s before a bounded full-peer recovery.
    pc.oniceconnectionstatechange = () => onICEStateChange(pc);
    // (141) transport + media-flow status beside the voice label.
    resetVoiceLink();
    pc.addEventListener("connectionstatechange", () => {
        if (state.pc !== pc) return;
        updateVoiceLink({ type: "transport", state: pc.connectionState });
        syncVoiceLinkMedia();
        updateMemberMediaIndicators(state, channelMedia()?.engine?.status());
        if (voiceTransportFailed(pc)) scheduleICERestart(pc);
        else if (pc.connectionState === "connected") {
            resetICERestart(pc);
            if (state.myChannelID > 0) setVoiceStatus("voice on");
            markVoiceJoin("transport_connected");
            reportSlowVoiceJoin();
        }
    });
    updateVoiceLink({ type: "transport", state: pc.connectionState });
    stopRemoteMedia();
    startStreamSession(pc, videoTrackAdded, videoTrackRemoved);
    stopRemoteMedia = startRemoteMedia(pc, () => current() && state.pc === pc, (track, trackID) => {
        // Presentation gate (encrypted media): a new or rebound receiver is
        // neither attached nor enabled until its first authenticated frame.
        const gate = channelMedia()?.media;
        // Fail closed: no media session (stopped or failed) means no output.
        if (!gatePresents(gate, track)) { gate?.onAuthenticated(track, () => reconcileRemoteMedia(pc)); return false; }
        const { clientID, slot } = parseTrackID(trackID);
        const publisher = state.clients.find((c) => String(c.client_id) === clientID) || null;
        // Attribution follows the negotiated publisher track ID, not track.id.
        attributeReceiver(state.trackUsers, trackUserReceivers, track, trackID, clientID, publisher);
        if (track.kind === "video") {
            receiveStreamTrack(track, publisher, trackID);
            return;
        }
        if (slot === SLOT_SCREEN_AUDIO) {
            receiveShareAudio(track, clientID);
            // (70) a sharer's system audio is not a second microphone.
            attachShareAudio(track, clientID, publisher);
            return;
        }
        track.enabled = true;
        attachRemoteAudio(track, publisher, trackID);
        watchVoiceRemoteAudio(track);
    }, (track, trackID) => {
        // Only the receiver that owns this publisher track ID may drop it; a
        // duplicate browser track.id never removes another user's state.
        releaseReceiver(state.trackUsers, trackUserReceivers, track, trackID);
        if (track.kind === "video") removeStreamTrack(track, trackID);
        else if (parseTrackID(trackID).slot === SLOT_SCREEN_AUDIO) {
            const { clientID } = parseTrackID(trackID);
            removeShareAudio(track, clientID);
            if (shareAudio.get(String(clientID))?.track === track) remoteAudio.detachShareAudio(clientID);
        }
        else {
            remoteAudio.detachRemoteTrack(track);
            voiceRemoteAudioTracks.delete(track);
            syncVoiceLinkMedia();
        }
    }, (track, trackID) => { const gate = channelMedia()?.media; return gatePresents(gate, track) && (track.kind !== "audio" || parseTrackID(trackID).slot !== "" || channelAudioAttached(track, trackID)); });

    await renegotiate(pc, state.serverGeneration, undefined, () => expectedEpoch === voiceSessionEpoch);

    if (expectedEpoch !== voiceSessionEpoch || state.pc !== pc || state.myChannelID <= 0) {
        pc.close();
        stopOwnedVoiceMedia(media, mediaOwner);
        return false;
    }

    refreshChannelAudio();
    resetCameraState();
    // (88) re-apply the persisted low-bandwidth mode to the fresh session.
    if (state.settings?.low_bandwidth) setLowBandwidth(true, false);
    startVoiceMonitor();
    startMicMeter(state.localStream);
    applyVoiceState();
    setVoiceStatus("voice on");
    return true;
}

// Event/startup owners report failed audio updates without an unhandled
// rejection. Explicit microphone retry and settings owners await them instead.
function refreshChannelAudio() {
    const pc = state.pc, epoch = voiceSessionEpoch;
    void applyChannelAudio().then(error => { if (error) throw error; }).catch(error => {
        if (state.pc === pc && voiceSessionEpoch === epoch) sysMsg(t("settings.audioApplyFailed", { error: error?.message || String(error) }));
    });
}

// (24) applyChannelAudio applies the current channel's Opus settings to the
// outgoing audio: a maxBitrate cap on the sender encoding (0 = server
// default 32000 bits/s, i.e. no explicit cap) and a contentHint on the local
// track ("music" for stereo channels, "speech" otherwise).
async function applyChannelAudio() {
    if (!state.pc) return;
    const ch = state.channels.find((c) => c.ChannelID === state.myChannelID);
    if (!ch) return;
    const pc = state.pc, stream = state.localStream, epoch = voiceSessionEpoch, channelID = state.myChannelID;
    const current = () => state.pc === pc && state.localStream === stream && voiceSessionEpoch === epoch && state.myChannelID === channelID;
    const sender = pc.getSenders().find((s) => s.track && s.track.kind === "audio");
    if (sender) await setVoiceSenderParameters(sender, ch.OpusBitrate || 0);
    if (!current()) return;
    // (25) A move into or out of a music channel needs a fresh capture: the
    // stereo/DSP constraints cannot be changed on a live track.
    const { track, changed, error } = await applyCaptureProfile(pc, stream, ch, {
        prepare: replaceMicrophoneGate, sendTrack: microphoneSendTrack, dispose: disposeMicrophoneGate, current,
        replace: (sender, next, valid) => microphoneSenders.replace(pc, sender, next, () => current() && valid()),
        detach: (_sender, next) => microphoneSenders.detach(pc, next),
    });
    if (!current()) return error;
    if (changed) {
        watchCurrentMicrophone();
        startVoiceMonitor();
        startMicMeter(state.localStream);
        applyVoiceState();
    }
    if (track && !changed) {
        track.contentHint = ch.OpusStereo ? "music" : "speech";
        microphoneSendTrack(track).contentHint = track.contentHint;
    }
    return error;
}

// Serialize device swaps; settings_update and the Settings save can both ask
// for the same change. The capture constraints prevent a redundant recapture.
let liveAudioSettings = Promise.resolve();
function applyLiveAudioSettings() {
    liveAudioSettings = liveAudioSettings.catch(() => {}).then(async () => {
        const error = await applyChannelAudio();
        if (error) throw error;
        await applyPrivateCallAudioSettings();
        applyVoiceState();
        if (remoteChain.ctx) await selectAudioOutput(remoteChain.ctx);
        if (remoteChain.master) {
            remoteChain.master.gain.value = state.deafened || state.handoverSilenced ? 0 : Math.min(2, (state.settings?.volume ?? 100) / 100);
        }
        // Local preview elements must stay muted to avoid microphone feedback.
        applyOutputSettings($("remote-video"));
        refreshVoicePlayback();
    });
    return liveAudioSettings;
}

// (13/14) Priority-speaker ducking: while another priority speaker in my
// channel is talking, everyone else is ducked (setDucking in audio.js);
// priority speakers themselves are exempt. Un-ducking is delayed 500 ms so
// sentence gaps don't pump the gain; the timer is cancelled when a priority
// speaker starts again.
let unduckTimer = null;

function recomputeDucking() {
    updateConversationDucking();
    const inMyChannel = state.clients.filter((c) => c.channel_id === state.myChannelID && c.channel_id !== 0);
    const prioAll = inMyChannel.filter((c) => c.priority_speaker);
    const anyOtherTalking = prioAll.some((c) => c.client_id !== state.myClientID && c.is_speaking);
    if (anyOtherTalking) {
        if (unduckTimer) {
            clearTimeout(unduckTimer);
            unduckTimer = null;
        }
        applyDucking(true, prioAll.map((c) => c.unique_id));
        return;
    }
    if (unduckTimer) clearTimeout(unduckTimer);
    unduckTimer = setTimeout(() => {
        unduckTimer = null;
        const stillTalking = state.clients.some((c) =>
            c.channel_id === state.myChannelID && c.channel_id !== 0 &&
            c.priority_speaker && c.client_id !== state.myClientID && c.is_speaking);
        if (!stillTalking) applyDucking(false, []);
    }, 500);
}

// (59) ICE restart ladder: on failed/disconnected, re-offer with iceRestart
// at once (failed) or after 500 ms (disconnected, which often recovers by
// itself), then after 1s, 2s, 5s and 15s; a connected/completed state resets
// the ladder. Re-offers retain the existing peer and its media keys.
// Exhaustion must create a fresh peer (new DTLS identity) rather than keep the
// failed transport forever. A network change restarts a waiting ladder.
const ICE_FIRST_RESTART_MS = { failed: 0, disconnected: 500 };
const ICE_BACKOFF_MS = [1000, 2000, 5000, 15000];
let iceFailures = 0;
let iceTimer = null;
let iceFailureNotified = false;
let iceRestartPC = null;

function ownsICERestart(pc) {
    return state.pc === pc && iceRestartPC === pc;
}

function claimICERestart(pc) {
    if (state.pc !== pc) return false;
    if (iceRestartPC === pc) return true;
    // This can only be reached by the current peer. A prior owner's timer is
    // stale at this point and must not keep the current ladder blocked.
    if (iceTimer !== null) clearTimeout(iceTimer);
    iceRestartPC = pc;
    iceFailures = 0;
    iceTimer = null;
    iceFailureNotified = false;
    return true;
}

function onICEStateChange(pc) {
    if (pc !== state.pc) return;
    const s = pc.iceConnectionState;
    if ((s === "connected" || s === "completed") && !voiceTransportFailed(pc)) {
        resetICERestart(pc);
        if (state.myChannelID > 0 && (!pc.connectionState || pc.connectionState === "connected")) setVoiceStatus("voice on");
        return;
    }
    if (voiceTransportFailed(pc)) {
        scheduleICERestart(pc);
    }
}

let iceFirstForDisconnected = false;
function resetICERestart(pc) {
    recoverVoiceTransport.cancel(pc);
    if (!ownsICERestart(pc)) return;
    if (iceTimer !== null) clearTimeout(iceTimer);
    iceFailures = 0;
    iceFailureNotified = false;
    iceTimer = null;
    iceRestartPC = null;
}

function scheduleICERestart(pc) {
    if (state.pc !== pc || !claimICERestart(pc) || !ownsICERestart(pc)) return;
    const failed = pc.connectionState === "failed" || pc.iceConnectionState === "failed";
    // A failure while the first ("disconnected") grace step waits restarts now.
    if (iceTimer !== null && failed && iceFailures === 1 && iceFirstForDisconnected) {
        clearTimeout(iceTimer);
        iceTimer = null;
        iceFailures = 0;
    }
    if (iceTimer !== null) return;
    if (iceFailures > ICE_BACKOFF_MS.length) {
        if (!iceFailureNotified) {
            iceFailureNotified = true;
            toast(t("runtime.voiceUnstable"), "warn", "conn");
        }
        recoverVoiceTransport.schedule(pc);
        return;
    }
    iceFirstForDisconnected = iceFailures === 0 && !failed;
    const delay = iceFailures === 0
        ? ICE_FIRST_RESTART_MS[failed ? "failed" : "disconnected"]
        : ICE_BACKOFF_MS[iceFailures - 1];
    iceFailures++;
    let timer = null;
    timer = setTimeout(async () => {
        if (!ownsICERestart(pc) || iceTimer !== timer) return;
        iceTimer = null;
        const s = pc.iceConnectionState;
        if (s === "closed" || ((s === "connected" || s === "completed") && !voiceTransportFailed(pc))) {
            resetICERestart(pc);
            return;
        }
        try {
            await renegotiate(pc, state.serverGeneration, { iceRestart: true }, () => ownsICERestart(pc));
        } catch {
            // Retry scheduling below owns failure feedback. Per-attempt chat
            // lines would flood the conversation during a bad network spell.
        }
        // Still not connected: oniceconnectionstatechange may not fire again
        // for a persistent failure, so chain the next backoff step explicitly.
        if (ownsICERestart(pc) && pc.iceConnectionState !== "closed" &&
            (!["connected", "completed"].includes(pc.iceConnectionState) || voiceTransportFailed(pc))) {
            scheduleICERestart(pc);
        }
    }, delay);
    if (!ownsICERestart(pc)) {
        clearTimeout(timer);
        return;
    }
    iceTimer = timer;
}

// The OS reporting a network change is the earliest sign a restart can
// succeed; a ladder waiting out a long back-off restarts from the first step.
// An exhausted ladder belongs to transport recovery and is left alone.
function nudgeICERestart() {
    const pc = state.pc;
    if (!pc || !voiceTransportFailed(pc) || !ownsICERestart(pc) || iceTimer === null) return;
    clearTimeout(iceTimer);
    iceTimer = null;
    iceFailures = 0;
    scheduleICERestart(pc);
}

// After sleep the control connection and the voice transport are usually dead
// but not yet detected (45 s read timeout, ICE consent checks). Check every
// server at once and restart ICE on the existing peer, which keeps its media
// keys; a dead control connection then reconnects through the usual path.
function recoverAfterResume() {
    window.go?.main?.App?.ProbeConnections?.()?.catch?.(() => {});
    const pc = state.pc;
    if (!pc || state.myChannelID <= 0 || pc.iceConnectionState === "closed") return;
    void renegotiate(pc, state.serverGeneration, { iceRestart: true }, () => state.pc === pc).catch(() => {});
}

function teardownVoice({ retainMedia = false } = {}) {
    stopRemoteMedia();
    stopWatchingMicrophone();
    lostMicrophoneName = "";
    stopStreamSession();
    state.mediaLimits = null;
    stopVoiceMonitor();
    stopMicMeter();
    resetICERestart(state.pc);
    resetVoiceLink();
    if (unduckTimer) {
        clearTimeout(unduckTimer);
        unduckTimer = null;
    }
    applyDucking(false, []);
    clearVideoGrid();
    if (state.shareStream) {
        stopDisplayCapture(state.shareStream);
        state.shareStream = null;
        state.shareAudioSender = null;
        state.screenSharing = false;
        $("voice-screen").classList.remove("active");
        $("voice-screen").setAttribute("aria-pressed", "false");
    }
    // the transceiver belongs to the peer connection being closed: keeping the
    // reference would make the next session's share replaceTrack a dead sender.
    state.shareAudioTransceiver = null;
    state.shareVideoTransceiver = null;
    state.shareStarting = null;
    state.shareStopping = false;
    // Studio captures, timers and canvases end with the session (its native
    // share was stopped with the share stream above).
    disposeStudio();
    detachRemoteAudio();
    const closingPeer = state.pc;
    if (closingPeer) { closingPeer.close(); state.pc = null; }
    const media = channelMedia();
    retainedVoiceMedia = retainMedia && media ? { media, scope: voiceMediaScope() } : null;
    if (retainedVoiceMedia) {
        // Retention also transfers cleanup ownership away from an old startup.
        voiceMediaOwners.set(media, retainedVoiceMedia);
        // Drop old endpoint bindings, preserving the same channel's keys and
        // replay windows. Channel moves, sign-out and server changes still
        // destroy the complete encryption session through normal teardown.
        retainedVoiceMedia.released = Promise.resolve(media.releasePeer?.(closingPeer));
        // Startup awaits this promise; keep synchronous teardown callers safe.
        void retainedVoiceMedia.released.catch(() => {});
    } else stopChannelMedia();
    state.voiceTabID = "";
    syncTrayVoice();
    if (state.localStream) {
        for (const t of state.localStream.getTracks()) { disposeMicrophoneGate(t); t.stop(); }
        state.localStream = null;
    }
    resetCameraState(); // (85)
    $("local-video").classList.add("hidden");
    $("remote-video").classList.add("hidden");
}

// Keep the transport state in the accessible label. An armed whisper reply
// also changes the visible icon because it reroutes every transmission.
let voiceStatusBase = "voice off";

function setVoiceStatus(text) {
    voiceStatusBase = text;
    renderVoiceStatus();
}

function renderVoiceStatus() {
    renderVoiceHints();
    const key = { "voice on": "voice.on", "voice off": "voice.off", "voice connecting…": "voice.connecting", "voice unavailable": "voice.unavailable" }[voiceStatusBase];
    const status = $("voice-status");
    const label = (key ? t(key) : voiceStatusBase) +
        (state.whisperArmed ? " · " + t("polish.whisper", { name: uidName(state.whisperTargetUID) }) : "");
    status.dataset.state = { "voice on": "connected", "voice connecting…": "connecting", "voice unavailable": "unavailable" }[voiceStatusBase] || "off";
    status.dataset.whisper = String(!!state.whisperArmed);
    setStatusIcon(status, state.whisperArmed ? "whisper" : { connected: "phone", connecting: "refresh", unavailable: "warning", off: "phoneOff" }[status.dataset.state], label);
    status.title = label;
    status.tabIndex = 0;
    renderVoiceLinkPhase(status);
}

// (141) Three-step transport status beside the voice label: connecting
// (peer transport not up), connected (transport up, no audio yet) and media
// (audio tracks actually flowing). The element is its own polite live region.
let voiceLink = initialCallConnection();
const voiceRemoteAudioTracks = new Set();

function updateVoiceLink(event) {
    const next = reduceCallConnection(voiceLink, event);
    if (next === voiceLink) return;
    voiceLink = next;
    renderVoiceStatus();
}

function syncVoiceLinkMedia() {
    const pc = state.pc;
    const sending = !!pc && pc.connectionState !== "closed"
        && pc.getSenders().some((sender) => sender.track?.kind === "audio" && trackIsFlowing(sender.track));
    updateVoiceLink({ type: "media", direction: "send", active: sending });
    updateVoiceLink({ type: "media", direction: "receive", active: [...voiceRemoteAudioTracks].some(trackIsFlowing) });
}

function watchVoiceRemoteAudio(track) {
    if (voiceRemoteAudioTracks.has(track)) return;
    voiceRemoteAudioTracks.add(track);
    const sync = () => syncVoiceLinkMedia();
    track.addEventListener("unmute", sync);
    track.addEventListener("mute", sync);
    track.addEventListener("ended", () => { voiceRemoteAudioTracks.delete(track); syncVoiceLinkMedia(); }, { once: true });
    syncVoiceLinkMedia();
}

function resetVoiceLink() {
    voiceRemoteAudioTracks.clear();
    voiceLink = initialCallConnection();
}

function renderVoiceLinkPhase(status) {
    let phase = $("voice-link-phase");
    if (!phase) {
        phase = document.createElement("span");
        phase.id = "voice-link-phase";
        phase.className = "voice-link-phase";
        phase.setAttribute("role", "status");
        phase.setAttribute("aria-live", "polite");
        status.insertAdjacentElement("afterend", phase);
    }
    if (voiceStatusBase !== "voice on") {
        phase.hidden = true;
        delete phase.dataset.phase;
        delete phase.dataset.icon;
        phase.textContent = "";
        phase.removeAttribute("aria-label");
        return;
    }
    const link = describeCallConnection(voiceLink);
    const label = t(link.key) + (link.detailKey ? " · " + t(link.detailKey) : "");
    phase.hidden = false;
    phase.dataset.phase = link.phase;
    setStatusIcon(phase, link.icon, label);
    phase.title = label;
}

function resetVoiceUI() {
    setVoiceStatus("voice off");
    state.pttActive = false;
    $("ptt-btn").classList.remove("live");
    $("ptt-btn").setAttribute("aria-pressed", "false");
    state.myPriority = false;
    $("voice-prio").classList.remove("active");
    $("voice-prio").setAttribute("aria-pressed", "false");
    updateTalkBanner();
}

function setMicState(s) {
    state.micState = s;
    const el = $("mic-status");
    const videoOnly = !!state.localStream?.getVideoTracks?.().length;
    renderMicStatus(el, s, retryMicrophoneAccess, videoOnly, $("ptt-btn"), {
        name: lostMicrophoneName, choose: () => window.__noxa.openSettings("capture"),
    });
    if (s === "ok") {
        $("ptt-btn").disabled = false;
    } else if (s === "disconnected") {
        $("ptt-btn").disabled = true;
    } else if (s === "none") {
        $("ptt-btn").disabled = true;
        sysMsg(videoOnly ? t("runtime.micMissingVideo") :
            t("runtime.micMissing"));
    } else if (s === "denied") {
        $("ptt-btn").disabled = true;
        sysMsg(videoOnly ? t("runtime.micDeniedVideo") :
            t("runtime.micDenied"));
    }
}

let micRetryPromise = null;

// Retry only the missing microphone. Keeping the existing peer connection and
// local video stream avoids interrupting a working camera or screen share.
function retryMicrophoneAccess() {
    if (micRetryPromise) return micRetryPromise;
    micRetryPromise = retryMicrophoneCapture().finally(() => {
        micRetryPromise = null;
    });
    return micRetryPromise;
}

async function retryMicrophoneCapture() {
    if (state.myChannelID <= 0) return false;
    // A session where every capture device failed has no peer connection to
    // extend. In that case retry the normal audio-only capture flow.
    if (!state.pc || !state.localStream) {
        return ensureVoiceForChannel();
    }
    if (state.localStream.getAudioTracks().some(track => track.readyState !== "ended")) {
        setMicState("ok");
        return true;
    }

    const peerConnection = state.pc;
    const localStream = state.localStream;
    const expectedEpoch = voiceSessionEpoch;
    const generation = state.serverGeneration;
    const current = () => state.pc === peerConnection && state.localStream === localStream &&
        voiceSessionEpoch === expectedEpoch && state.serverGeneration === generation && state.myChannelID > 0;
    let capturedStream;
    try {
        capturedStream = await navigator.mediaDevices.getUserMedia({ audio: audioConstraints() });
    } catch (error) {
        if (current()) setMicState(microphoneFailureState(error));
        return false;
    }

    const audioTrack = capturedStream.getAudioTracks()[0];
    if (!audioTrack) {
        capturedStream.getTracks().forEach((track) => track.stop());
        if (current()) setMicState("none");
        return false;
    }
    if (!current()) {
        capturedStream.getTracks().forEach((track) => track.stop());
        return false;
    }

    audioTrack.enabled = false;
    localStream.addTrack(audioTrack);
    markCaptureProfile(audioTrack, state.channels.find((channel) => channel.ChannelID === state.myChannelID));
    let sent = null;
    try {
        sent = await prepareChannelMicrophone(audioTrack);
        if (!current()) throw new DOMException("voice session changed", "AbortError");
        await microphoneSenders.attach(peerConnection, sent, {
            direction: "sendrecv",
            streams: [localStream],
            sendEncodings: [voiceSendEncoding()],
        }, current);
        await renegotiate(peerConnection, generation);
        if (!current()) throw new DOMException("voice session changed", "AbortError");
        await applyChannelAudio();
        startVoiceMonitor();
        startMicMeter(localStream);
        applyVoiceState();
        watchCurrentMicrophone();
        setMicState("ok");
        setVoiceStatus("voice on");
        sysMsg(t("runtime.micConnected"));
        return true;
    } catch (error) {
        localStream.removeTrack(audioTrack);
        disposeMicrophoneGate(audioTrack);
        audioTrack.stop();
        if (sent) await microphoneSenders.detach(peerConnection, sent).catch(() => {});
        if (!current()) return false;
        setMicState(state.micState === "denied" ? "denied" : "none");
        sysMsg(t("runtime.micRetryFailed", { error: error?.message || error }));
        return false;
    } finally {
        for (const track of capturedStream.getTracks()) {
            if (track !== audioTrack) track.stop();
        }
    }
}

export { voiceSessionEpoch, voiceStartupKeys, voiceMediaScope, intentionalVoiceDisconnectScope, voiceConnectionScope, stopVoiceForDisconnect, refreshLiveMediaLimits, ensureVoiceForChannel, resetVoiceSession, refreshChannelAudio, applyLiveAudioSettings, recomputeDucking, nudgeICERestart, recoverAfterResume, renderVoiceStatus, syncVoiceLinkMedia, setMicState, retryMicrophoneAccess };
