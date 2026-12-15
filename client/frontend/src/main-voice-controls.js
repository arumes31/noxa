import { updateStartupBlocked } from "./update-transition.js";
import { playEvent } from "./sounds.js";
import { pttRelease } from "./audio.js";
import { createMicrophoneGate, updateMicrophoneGate } from "./voice-gate.js";
import { videoSpeaking } from "./video.js";
import { t } from "./i18n.js";
import { capturePresenceScope, presenceIsCurrent } from "./presence.js";
import { captureMediaScope, mediaScopeIsCurrent } from "./media-controls.js";
import { $, state, toast, updateTalkBanner } from "./main.js";
import { noteActivity } from "./main-session.js";
import { voiceSessionEpoch, syncVoiceLinkMedia } from "./main-voice.js";

// Mute / deafen / PTT ---------------------------------------------------------

async function prepareChannelMicrophone(track) {
    return createMicrophoneGate(track, () => state, (active, _level, currentTrack) => {
        // Activity messages are UI/presence hints, never the audio gate itself.
        // A replaced microphone must not update the new session's controls.
        if (!state.localStream?.getAudioTracks().includes(currentTrack) || state.settings?.activation_mode !== "vad") return;
        if (state.pttActive === active) return;
        state.pttActive = active;
        $("ptt-btn").classList.toggle("live", active);
        $("ptt-btn").setAttribute("aria-pressed", String(active));
        void window.go.main.App.SetPTT(active).catch(() => {});
        applyVoiceState();
        updateTalkBanner();
    });
}

function applyVoiceState() {
    if (state.muted || state.deafened) {
        const me = state.clients.find(c => c.client_id === state.myClientID);
        if (me) me.is_speaking = false;
        videoSpeaking(state.myClientID, false);
    }
    if (!state.localStream) return;
    const mode = state.settings?.activation_mode || "ptt";
    let audible = !state.muted && !state.deafened && !state.handoverSilenced;
    // Keep the raw track's enablement consistent for local UI consumers.
    // The worklet independently gates the transmitted track in VAD mode.
    if (mode !== "continuous") audible = audible && state.pttActive;
    for (const t of state.localStream.getAudioTracks()) {
        t.enabled = audible;
        updateMicrophoneGate(t);
    }
    syncVoiceLinkMedia();
}

// Voice monitor: a UI-only level feed for talking-while-muted warnings,
// presence, and the talking-to-empty-channel hint.
let mutedTalkStreak = 0, emptyStreak = 0, lastEmptyWarn = 0, lastMutedWarn = 0;
let voiceMonitorTrack = null;
let voiceMonitorSource = null;

function startVoiceMonitor() {
    stopVoiceMonitor();
    const audioTrack = state.localStream?.getAudioTracks()[0];
    if (!audioTrack) return;
    try {
        // The sender track is disabled by mute/PTT/VAD. Monitoring that same
        // track hears silence after VAD closes and can never reopen the gate.
        // Keep a local-only clone enabled so capture also stays available
        // while the window is hidden. This track is never sent to a peer.
        voiceMonitorTrack = audioTrack.clone();
        voiceMonitorTrack.enabled = true;
        state.voiceMonitorCtx = new (window.AudioContext || window.webkitAudioContext)();
        const ctx = state.voiceMonitorCtx;
        const src = ctx.createMediaStreamSource(new MediaStream([voiceMonitorTrack]));
        voiceMonitorSource = src;
        const analyser = ctx.createAnalyser();
        analyser.fftSize = 512;
        src.connect(analyser);
        void ctx.resume().catch(() => {});
        const buf = new Uint8Array(analyser.frequencyBinCount);
        let lastActivity = -Infinity;
        const presenceScope = capturePresenceScope();
        state.vadMonitor = setInterval(() => {
            analyser.getByteTimeDomainData(buf);
            let sum = 0;
            for (const v of buf) sum += Math.abs(v - 128);
            const level = sum / buf.length / 128; // 0..1
            const mode = state.settings?.activation_mode || "ptt";
            const threshold = (state.settings?.vad_threshold ?? 50) / 100 * 0.2;

            // (26) talking while muted / PTT off.
            const blocked = state.muted || state.deafened || (mode !== "continuous" && !state.pttActive);
            // Count actual transmitted speech even when the app is in the
            // background. Refresh at most once a second during long speech.
            const speaking = level > threshold || state.clients.some(c => c.client_id === state.myClientID && c.channel_id === state.myChannelID && c.is_speaking);
            if (!blocked && speaking && state.myChannelID && !state.replayingTabID &&
                presenceIsCurrent(presenceScope) && Date.now() - lastActivity >= 1000) {
                lastActivity = Date.now();
                noteActivity();
            }
            if (blocked && level > threshold && state.settings?.warn_muted_talking !== false) {
                mutedTalkStreak++;
            } else {
                mutedTalkStreak = 0;
                $("mic-warning").classList.add("hidden");
            }
            if (mutedTalkStreak > 10 && (state.settings?.warn_muted_talking !== false)) {
                warnMutedTalking();
            }

            // (27) talking to an empty channel.
            const others = state.clients.filter((c) => c.channel_id === state.myChannelID && c.client_id !== state.myClientID);
            if (others.length === 0 && state.myChannelID !== 0 && level > threshold) {
                emptyStreak++;
            } else {
                emptyStreak = 0;
            }
            if (emptyStreak > 10 && (state.settings?.warn_empty_channel !== false)) {
                warnEmptyChannel();
            }
        }, 100);
    } catch {
        stopVoiceMonitor();
    }
}

function stopVoiceMonitor() {
    if (state.vadMonitor) {
        clearInterval(state.vadMonitor);
        state.vadMonitor = null;
    }
    if (voiceMonitorSource) {
        voiceMonitorSource.disconnect();
        voiceMonitorSource = null;
    }
    if (voiceMonitorTrack) {
        voiceMonitorTrack.stop();
        voiceMonitorTrack = null;
    }
    if (state.voiceMonitorCtx) {
        void state.voiceMonitorCtx.close().catch(() => {});
        state.voiceMonitorCtx = null;
    }
    mutedTalkStreak = 0;
    $("mic-warning").classList.add("hidden");
    emptyStreak = 0;
}

// (26) Keep the blocked-speech warning beside the microphone control.
function warnMutedTalking() {
    const b = $("mic-warning");
    // One reminder per 30 minutes: it stays until the speech stops, then keeps quiet.
    // A visible reminder still follows a change between muted and push-to-talk.
    if (b.classList.contains("hidden")) {
        if (mutedTalkStreak !== 11 || Date.now() - lastMutedWarn < 30 * 60000) return;
        lastMutedWarn = Date.now();
    }
    b.textContent = t(state.muted ? "polish.mutedSpeech" : "polish.pttSpeech");
    b.classList.remove("hidden");
}

// (27) Talking-to-empty-channel hint.
function warnEmptyChannel() {
    if (Date.now() - lastEmptyWarn < 30000) return;
    lastEmptyWarn = Date.now();
    toast(t("runtime.nobody"), "info", "alert");
}

function setPTT(active) {
    if (updateStartupBlocked()) return;
    const scope = captureMediaScope();
    const epoch = voiceSessionEpoch;
    // (6) PTT release delay: PTT-up is deferred by the configured delay so
    // sentence ends aren't clipped. pttRelease handles cancel-on-repress.
    pttRelease(active, (effective) => {
        if (!mediaScopeIsCurrent(scope) || voiceSessionEpoch !== epoch) return;
        if (state.pttActive === effective) return;
        state.pttActive = effective;
        $("ptt-btn").classList.toggle("live", effective);
        $("ptt-btn").setAttribute("aria-pressed", String(effective));
        window.go.main.App.SetPTT(effective);
        applyVoiceState();
        // VAD continuously changes pttActive as speech starts and stops; only
        // physical push-to-talk actions earn an audible confirmation.
        if ((state.settings?.activation_mode || "ptt") === "ptt") {
            playEvent(effective ? "ptt_on" : "ptt_off");
        }
        updateTalkBanner();
    });
}

export { prepareChannelMicrophone, applyVoiceState, startVoiceMonitor, stopVoiceMonitor, setPTT };
