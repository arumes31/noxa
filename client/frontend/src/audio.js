// audio.js — voice UX helpers: mic level meter, loopback mic test, VAD
// calibration, PTT release delay, the channel capture profile, remote-chain
// limiter/per-user normalizer, and the per-user volume/mute registry.
import { cancelPacedFrame, requestPacedFrame } from "./animation-clock.js";
import { labelButton } from "./icons.js";
import { t } from "./i18n.js";
import { updateLocalSettings } from "./settings-store.js";

const V = () => window.__noxa;

// Keep quiet word endings audible in channels, private calls, and the mic preview.
export { VAD_RELEASE_MS } from "./voice-gate-core.js";

// Incoming tracks arrive outside a user gesture. Resume their WebAudio context
// explicitly and retry from user interaction if autoplay initially suspends it.
export async function resumeAudioPlayback(context) {
    if (!context || context.state === "closed" || context.state === "running") return;
    await context.resume();
}

// Chromium needs a playing media element to pull remote WebRTC audio into
// WebAudio (crbug.com/933677). Keep it muted: the processing graph owns all
// audible output, including per-user volume, deafen and device selection.
export function createRemoteAudioSource(context, track) {
    const stream = new MediaStream([track]);
    const src = context.createMediaStreamSource(stream);
    const playback = new Audio();
    playback.muted = true;
    playback.autoplay = true;
    playback.srcObject = stream;
    void playback.play().catch(() => {});
    return { src, playback };
}

// Sample decoded audio before user volume/mute. Chromium can report a zero
// RTP audioLevel when the muted media element feeds playback through WebAudio.
// The source owns this branch; disconnecting it releases the sampler input.
export function createAudioLevelSampler(context, source) {
    const analyser = context.createAnalyser();
    analyser.fftSize = 512;
    source.connect(analyser);
    const samples = new Float32Array(analyser.fftSize);
    return () => {
        if (context.state !== "running") return null;
        analyser.getFloatTimeDomainData(samples);
        return Math.min(1, Math.sqrt(samples.reduce((sum, value) => sum + value * value, 0) / samples.length));
    };
}

// Keep the voice-bar action aligned with what the next activation will do.
// A pressed mute button offers t("voice.unmute") to both pointer and screen-reader
// users instead of continuing to announce the state-changing action as Mute.
export function syncMuteButton(button, muted) {
    if (!button) return;
    button.classList.toggle("active", !!muted);
    button.setAttribute("aria-pressed", String(!!muted));
    labelButton(button, muted ? "micOff" : "mic", muted ? t("voice.micMuted") : t("voice.micOn"));
    button.title = muted ? t("voice.unmute") : t("voice.mute");
    button.setAttribute("aria-label", muted ? t("voice.unmuteMic") : t("voice.muteMic"));
}

// Render microphone capture failures with an in-context recovery action. The
// callback remains with main.js because recovery can renegotiate the live
// voice session; this helper owns only the compact status interaction.
export function renderMicStatus(container, micState, onRetry, videoOnly = true, successFocus = null, recovery = {}) {
    if (!container) return null;
    container.replaceChildren();
    const suffix = videoOnly ? t("polish.videoOnly") : "";
    const message = micState === "disconnected" ? t("audio.micDisconnected", { name: recovery.name || t("audio.micUnknown") }) : micState === "denied"
        ? t("polish.micDenied") + suffix
        : micState === "none" ? t("polish.micMissing") + suffix : "";
    if (!message) return null;

    const text = document.createElement("span");
    text.textContent = message;
    container.appendChild(text);

    const retry = document.createElement("button");
    retry.type = "button";
    retry.className = "mic-retry";
    retry.textContent = t("polish.micRetry");
    retry.onclick = async () => {
        const retryHadFocus = document.activeElement === retry;
        let recovered = false;
        retry.disabled = true;
        retry.textContent = t("polish.retrying");
        try {
            recovered = !!(await onRetry?.());
        } finally {
            if (recovered && retryHadFocus && !retry.isConnected) {
                successFocus?.focus?.({ preventScroll: true });
            }
            // Success replaces the entire status row. Restore only the still-
            // mounted failure case so the user can make another attempt.
            if (retry.isConnected) {
                retry.disabled = false;
                retry.textContent = t("polish.micRetry");
            }
        }
    };
    container.appendChild(retry);
    if (micState === "disconnected" && recovery.choose) {
        const choose = document.createElement("button");
        choose.type = "button"; choose.className = "mic-retry";
        choose.textContent = t("audio.chooseMicrophone");
        choose.title = t("audio.micRecoveryHelp");
        choose.onclick = recovery.choose;
        container.appendChild(choose);
        const help = document.createElement("span");
        help.textContent = t("audio.micRecoveryHelp");
        container.appendChild(help);
    }
    return retry;
}

// ---------------------------------------------------------------------------
// Mic level meter (3) — animated level bar driven by an AnalyserNode on the
// local stream. The element #mic-meter exists in the voice bar.
// ---------------------------------------------------------------------------

let meterRaf = null;
let meterAnalyser = null;

export function startMicMeter(stream) {
    stopMicMeter();
    const el = document.getElementById("mic-meter");
    if (!el || !stream || stream.getAudioTracks().length === 0) {
        if (el) el.classList.add("hidden");
        return;
    }
    el.classList.remove("hidden");
    const fill = el.querySelector(".mic-fill");
    meterAnalyser = {};
    try {
        const ctx = new (window.AudioContext || window.webkitAudioContext)();
        meterAnalyser.ctx = ctx;
        const track = stream.getAudioTracks()[0].clone();
        meterAnalyser.track = track;
        track.enabled = true;
        const src = ctx.createMediaStreamSource(new MediaStream([track]));
        meterAnalyser.src = src;
        const an = ctx.createAnalyser();
        an.fftSize = 512;
        src.connect(an);
        meterAnalyser = { ctx, an, src, track };
        void ctx.resume().catch(() => {});
        const buf = new Uint8Array(an.frequencyBinCount);
        // Writing width relayouts the meter, aria-valuenow rebuilds its
        // accessibility node and className forces a style recalc. Repeating any
        // of them with an unchanged value is pure cost, so each is written only
        // when it actually changes, at the shared decorative frame rate.
        let lastWidth = -1, lastTone = "", lastValue = -1;
        const tick = () => {
            an.getByteTimeDomainData(buf);
            let sum = 0;
            for (const v of buf) sum += Math.abs(v - 128);
            const level = Math.min(1, (sum / buf.length / 128) * 5);
            // Half a percent is below the meter's visible resolution.
            const width = Math.round(level * 200) / 2;
            if (width !== lastWidth) {
                lastWidth = width;
                fill.style.width = width + "%";
            }
            const value = Math.round(level * 100);
            if (value !== lastValue) {
                lastValue = value;
                el.setAttribute("aria-valuenow", String(value));
            }
            const tone = level > 0.7 ? "hot" : level > 0.35 ? "warm" : "cool";
            if (tone !== lastTone) {
                lastTone = tone;
                fill.className = "mic-fill " + tone;
            }
            meterRaf = requestPacedFrame(tick);
        };
        tick();
    } catch {
        stopMicMeter();
    }
}

export function stopMicMeter() {
    if (meterRaf) {
        cancelPacedFrame(meterRaf);
        meterRaf = null;
    }
    if (meterAnalyser) {
        meterAnalyser.src?.disconnect();
        meterAnalyser.track?.stop();
        void meterAnalyser.ctx?.close().catch(() => {});
        meterAnalyser = null;
    }
    const el = document.getElementById("mic-meter");
    if (el) el.classList.add("hidden");
}

// ---------------------------------------------------------------------------
// Loopback mic test (4) — mic -> DelayNode -> speakers, so you hear yourself.
// ---------------------------------------------------------------------------

export async function startLoopback(stream) {
    const ctx = new (window.AudioContext || window.webkitAudioContext)();
    const src = ctx.createMediaStreamSource(stream);
    const delay = ctx.createDelay(0.5);
    delay.delayTime.value = 0.15;
    src.connect(delay).connect(ctx.destination);
    return ctx; // caller closes to stop
}

// ---------------------------------------------------------------------------
// VAD calibration wizard (5) — record ambient audio, compute noise floor,
// return the suggested VAD threshold (floor + margin).
// ---------------------------------------------------------------------------

export async function calibrateMic(deviceId, durationMs = 5000) {
    const stream = await navigator.mediaDevices.getUserMedia({
        audio: deviceId ? { deviceId: { exact: deviceId } } : true,
    });
    try {
        const ctx = new (window.AudioContext || window.webkitAudioContext)();
        const src = ctx.createMediaStreamSource(stream);
        const an = ctx.createAnalyser();
        an.fftSize = 512;
        src.connect(an);
        const buf = new Uint8Array(an.frequencyBinCount);
        let sum = 0, n = 0;
        const start = performance.now();
        while (performance.now() - start < durationMs) {
            an.getByteTimeDomainData(buf);
            let s = 0;
            for (const v of buf) s += Math.abs(v - 128);
            sum += s / buf.length / 128;
            n++;
            await new Promise((r) => setTimeout(r, 50));
        }
        ctx.close().catch(() => {});
        const floor = sum / Math.max(1, n); // average level 0..1
        // Suggested threshold: floor * 1.5 with a small absolute margin,
        // expressed in the slider's 1..100 scale (matching audio.js VAD).
        const suggested = Math.min(100, Math.max(1, Math.round((floor * 1.5 + 0.01) * 100)));
        return { floor, suggested };
    } finally {
        stream.getTracks().forEach((t) => t.stop());
    }
}

// ---------------------------------------------------------------------------
// PTT release delay (6) — defer the PTT-off transition so sentence ends are
// not clipped.
// ---------------------------------------------------------------------------

let releaseTimer = null;

// pttRelease returns the effective PTT state: on instantly, off after the
// configured release delay (re-arm cancels a pending release).
export function pttRelease(wantActive, apply) {
    const delay = V().state.settings?.ptt_release_delay_ms || 0;
    if (wantActive) {
        if (releaseTimer) {
            clearTimeout(releaseTimer);
            releaseTimer = null;
        }
        apply(true);
        return;
    }
    if (delay <= 0) {
        apply(false);
        return;
    }
    if (releaseTimer) clearTimeout(releaseTimer);
    releaseTimer = setTimeout(() => {
        releaseTimer = null;
        apply(false);
    }, delay);
}

// ---------------------------------------------------------------------------
// Channel capture profile (25) — a music channel is published as high-bitrate
// stereo Opus, so capturing it mono through the browser's speech DSP
// (echo cancellation / noise suppression / AGC) destroys exactly what the
// mode exists for. Ordinary channels keep the user's own capture settings.
// ---------------------------------------------------------------------------

// MUSIC_MIN_BITRATE mirrors the server's musicMinBitrate: stereo at or above
// it is a music channel (the same rule that bypasses the talk gate).
export const MUSIC_MIN_BITRATE = 96000;

// isMusicChannel reads the audio profile off a channel snapshot entry. An
// explicit profile published by the server wins; otherwise the server's own
// stereo+bitrate rule is re-derived. Both spellings are accepted so a json
// tag on the server's channel struct cannot silently drop the profile.
export function isMusicChannel(ch) {
    if (!ch) return false;
    const profile = ch.AudioProfile ?? ch.audio_profile;
    if (typeof profile === "string" && profile !== "") {
        return profile === "music" || profile === "broadcast";
    }
    const flag = ch.IsMusic ?? ch.is_music;
    if (typeof flag === "boolean") return flag;
    const stereo = ch.OpusStereo ?? ch.opus_stereo;
    const bitrate = ch.OpusBitrate ?? ch.opus_bitrate ?? 0;
    return !!stereo && bitrate >= MUSIC_MIN_BITRATE;
}

// captureConstraints builds the getUserMedia audio constraints for the
// channel: music channels force stereo with the browser's processing off,
// every other channel uses the user's settings unchanged.
export function captureConstraints(ch, s = V().state.settings || {}) {
    const device = s.capture_device_id ? { deviceId: { exact: s.capture_device_id } } : {};
    if (isMusicChannel(ch)) {
        return {
            ...device,
            channelCount: 2,
            echoCancellation: false,
            noiseSuppression: false,
            autoGainControl: false,
        };
    }
    return {
        ...device,
        echoCancellation: s.echo_cancellation !== false,
        noiseSuppression: s.noise_suppression !== false,
    };
}

// trackProfiles remembers the device and processing constraints used to capture
// each track. A same-channel settings change can require a fresh microphone.
const trackProfiles = new WeakMap();
let recapturing = false; // one getUserMedia swap at a time

function profileOf(ch) {
    return isMusicChannel(ch) ? "music" : "voice";
}

// markCaptureProfile records the profile a caller captured a track with, so
// applyCaptureProfile does not re-capture a track that already matches.
export function markCaptureProfile(track, ch) {
    if (track) trackProfiles.set(track, JSON.stringify(captureConstraints(ch)));
}

// applyCaptureProfile re-captures the microphone and swaps the sender's track
// when the joined channel's profile differs from the live track's — entering a
// music channel switches to stereo/no-DSP, leaving one restores the user's
// settings. Returns {track, changed}; on any failure the working track is
// kept. The caller must restart anything holding the old track (mic meter,
// VAD monitor) and re-apply mute/PTT state when changed is true.
export async function applyCaptureProfile(pc, stream, ch, gate = null) {
    const cur = stream?.getAudioTracks()[0] || null;
    if (!cur) return { track: null, changed: false };
    const initialState = cur.readyState;
    const want = JSON.stringify(captureConstraints(ch));
    if (trackProfiles.get(cur) === want) return { track: cur, changed: false };
    // a move and a channel_updated can land together: a second capture while
    // the first is still in flight would swap the sender's track twice.
    if (recapturing) return { track: cur, changed: false };
    recapturing = true;
    try {
        let fresh = null;
        try {
            fresh = await navigator.mediaDevices.getUserMedia({ audio: captureConstraints(ch) });
        } catch (error) {
            return { track: cur, changed: false, error };
        }
        const next = fresh.getAudioTracks()[0];
        if (!next) {
            fresh.getTracks().forEach((t) => t.stop());
            return { track: cur, changed: false };
        }
        const current = () => pc?.connectionState !== "closed" && (cur.readyState !== "ended" || initialState === "ended") &&
            stream.getAudioTracks().includes(cur) && (gate?.current?.() ?? true);
        if (!current()) {
            fresh.getTracks().forEach((track) => track.stop());
            return { track: cur, changed: false };
        }
        trackProfiles.set(next, want);
        next.enabled = cur.enabled;
        next.contentHint = profileOf(ch) === "music" ? "music" : "speech";
        let sendTrack;
        try {
            sendTrack = gate ? await gate.prepare(cur, next) : next;
        } catch (error) {
            next.stop();
            return { track: cur, changed: false, error };
        }
        if (!current()) {
            gate?.dispose(next); next.stop();
            return { track: null, changed: false };
        }
        const sender = pc?.getSenders().find((s) => s.track === (gate ? gate.sendTrack(cur) : cur)) || null;
        if (sender) {
            try {
                if (gate?.replace) await gate.replace(sender, sendTrack, current);
                else await sender.replaceTrack(sendTrack);
                if (!current()) {
                    sendTrack.enabled = false;
                    if (sender.track === sendTrack) {
                        if (gate?.detach) await gate.detach(sender, sendTrack).catch(() => {});
                        else await sender.replaceTrack(null).catch(() => {});
                    }
                    gate?.dispose(next);
                    next.stop();
                    return { track: null, changed: false };
                }
            } catch (error) {
                gate?.dispose(next);
                next.stop();
                return { track: cur, changed: false, error };
            }
        }
        gate?.dispose(cur);
        cur.stop();
        stream.removeTrack(cur);
        stream.addTrack(next);
        return { track: next, changed: true };
    } finally {
        recapturing = false;
    }
}

// ---------------------------------------------------------------------------
// Per-user volume (1) & local mute (2) — registry keyed by unique ID,
// persisted in settings. Applied to per-user gain nodes in remote chains.
// The server emits one audio track per publisher (track ID = publisher client
// ID), and main.js registers a gain+mute node pair per track via
// registerUserChain, so per-sender volume/mute is audible.
// ---------------------------------------------------------------------------

const volumePreviews = new Map();
const volumeListeners = new Set();

export function onUserVolumeChange(listener) {
    volumeListeners.add(listener);
    return () => volumeListeners.delete(listener);
}

export function previewUserVolume(uid, pct, owner) {
    volumePreviews.set(uid, { volume: Math.min(200, Math.max(0, Number(pct) || 0)), owner });
    applyUserAudio(uid);
}

export function clearUserVolumePreview(uid, owner) {
    if (volumePreviews.get(uid)?.owner !== owner) return;
    volumePreviews.delete(uid);
    applyUserAudio(uid);
}

export function getUserVolume(uid) {
    const s = V().state.settings;
    return (volumePreviews.get(uid)?.volume ?? s?.user_volumes?.[uid] ?? 100) / 100;
}

// 100% stays at unity. Below it, a square taper makes attenuation useful;
// above it, each 5 percentage points adds 1 dB, up to +20 dB at 200%.
export function personalVolumeGain(volume) {
    const value = Number(volume);
    const bounded = Math.min(2, Math.max(0, Number.isFinite(value) ? value : 1));
    return bounded <= 1 ? bounded ** 2 : 10 ** (bounded - 1);
}

export function isUserMuted(uid) {
    const s = V().state.settings;
    return (s?.muted_users || []).includes(uid) || (s?.blocked_users || []).includes(uid);
}

// Program audio has its own persisted preference. Muting a microphone must not
// mute the movie being shared; blocking a person still suppresses both sources.
const shareAudioListeners = new Set();
const shareVolumePending = new Map(), shareMutePending = new Map();
export function onShareAudioChange(listener) {
    shareAudioListeners.add(listener);
    return () => shareAudioListeners.delete(listener);
}
export function getUserShareVolume(uid) {
    const value = Number(shareVolumePending.get(uid)?.value ?? V().state.settings?.user_share_volumes?.[uid] ?? 100);
    return Math.min(200, Math.max(0, Number.isFinite(value) ? value : 100)) / 100;
}
export function isUserShareMuted(uid) {
    const settings = V().state.settings;
    return (shareMutePending.get(uid)?.value ?? (settings?.muted_share_users || []).includes(uid)) || (settings?.blocked_users || []).includes(uid);
}
function mutateSharePreference(uid, pending, value, mutate) {
    if (!uid) return Promise.resolve();
    const request = { value };
    pending.set(uid, request);
    for (const listener of shareAudioListeners) listener(uid);
    return updateLocalSettings(mutate).finally(() => {
        if (pending.get(uid) === request) pending.delete(uid);
        for (const listener of shareAudioListeners) listener(uid);
    });
}
export function setUserShareVolume(uid, percent) {
    const volume = Math.round(Math.min(200, Math.max(0, Number(percent) || 0)));
    return mutateSharePreference(uid, shareVolumePending, volume, settings => { settings.user_share_volumes = { ...settings.user_share_volumes, [uid]: volume }; });
}
export function setUserShareMuted(uid, muted) {
    return mutateSharePreference(uid, shareMutePending, !!muted, settings => {
        const users = new Set(settings.muted_share_users || []);
        if (muted) users.add(uid);
        else users.delete(uid);
        settings.muted_share_users = [...users];
    });
}

function mutateAudioPreference(uid, mutate) {
    return updateLocalSettings(mutate).then(() => {
        applyUserAudio(uid);
        for (const listener of shareAudioListeners) listener(uid);
    });
}

export function setUserVolume(uid, pct) {
    return mutateAudioPreference(uid, s => { s.user_volumes = { ...s.user_volumes, [uid]: pct }; }).then(() => {
        for (const listener of volumeListeners) listener(uid);
    });
}

export function setUserMuted(uid, muted) {
    return mutateAudioPreference(uid, s => {
        const users = new Set(s.muted_users || []);
        if (muted) users.add(uid);
        else users.delete(uid);
        s.muted_users = [...users];
    });
}

export function setUserBlocked(uid, blocked) {
    return mutateAudioPreference(uid, s => {
        const users = new Set(s.blocked_users || []);
        if (blocked) users.add(uid);
        else users.delete(uid);
        s.blocked_users = [...users];
    });
}

export function refreshUserAudio() {
    for (const uid of userNodes.keys()) applyUserAudio(uid);
    for (const listener of volumeListeners) listener();
    for (const listener of shareAudioListeners) listener();
}

// An identity can publish from several sessions at once. Retiring one track
// must not orphan the other sessions' personal volume and mute controls.
const userNodes = new Map();

// registerUserChain creates the per-user gain nodes for a remote audio
// chain (used when a track can be attributed to a user).
export function registerUserChain(uid, gainNode, muteNode) {
    if (!userNodes.has(uid)) userNodes.set(uid, new Map());
    userNodes.get(uid).set(gainNode, muteNode);
    applyUserAudio(uid);
}

export function unregisterUserChain(uid, gainNode) {
    const nodes = userNodes.get(uid);
    if (!nodes) return;
    nodes.delete(gainNode);
    if (!nodes.size) userNodes.delete(uid);
}

// ---------------------------------------------------------------------------
// Priority-speaker ducking (13/14) — while a priority speaker in my channel
// talks, all non-priority publishers are ducked to 25% (-12 dB). Priority
// speakers themselves are exempt. main.js decides when ducking applies.
// ---------------------------------------------------------------------------

const DUCK_FACTOR = 0.25;

let duckActive = false;
let duckExempt = new Set();

// setDucking toggles ducking; exceptUIDs lists the unique IDs exempt from it.
export function setDucking(active, exceptUIDs) {
    duckActive = active;
    duckExempt = new Set(exceptUIDs || []);
    for (const uid of userNodes.keys()) applyUserAudio(uid);
}

function duckMultiplier(uid) {
    return duckActive && !duckExempt.has(uid) ? DUCK_FACTOR : 1;
}

export function applyUserAudio(uid) {
    const nodes = userNodes.get(uid);
    if (!nodes) return;
    // gain and mute are in series, so the duck factor belongs on exactly one
    // of them — applying it to both squares it (14: -24 dB, not -12 dB).
    const muted = isUserMuted(uid);
    for (const [gain, mute] of nodes) {
        gain.gain.value = (muted ? 0 : personalVolumeGain(getUserVolume(uid))) * duckMultiplier(uid);
        mute.gain.value = muted ? 0 : 1;
    }
}

// ---------------------------------------------------------------------------
// Voice limiter (52) & gain normalization (53) — remote chain processors.
// ---------------------------------------------------------------------------

export function makeLimiter(ctx) {
    const comp = ctx.createDynamicsCompressor();
    // Protect loud peaks without compressing ordinary conversation levels.
    // The old wide knee at -12 dB reduced personal volume adjustments.
    // Leave headroom for the +20 dB personal boost and the master volume.
    comp.threshold.value = -6;
    comp.knee.value = 0;
    comp.ratio.value = 20;
    comp.attack.value = 0.003;
    comp.release.value = 0.2;
    return comp;
}

// makeNormalizer returns a GainNode plus a tick() that adapts gain toward a
// target RMS level (cap 4x, smooth attack/release).
export function makeNormalizer(ctx, analyser) {
    const gain = ctx.createGain();
    const buf = new Uint8Array(analyser.frequencyBinCount);
    const target = 0.1; // target RMS level
    const tick = () => {
        analyser.getByteTimeDomainData(buf);
        let sum = 0;
        for (const v of buf) sum += (v - 128) * (v - 128);
        const rms = Math.sqrt(sum / buf.length) / 128;
        if (rms > 0.001) {
            const want = Math.min(4, target / rms);
            gain.gain.value += (want - gain.gain.value) * 0.05;
        }
    };
    return { gain, tick };
}

// userNorms maps a chain key (the remote track ID) -> {analyser, gain, tick}.
// One 100 ms ticker drives every publisher's normalizer.
const userNorms = new Map();
let normTimer = null;

// attachUserNormalizer inserts one publisher's normalizer directly behind its
// source and returns the node to continue the chain from. It sits before the
// per-user volume/mute nodes: normalizing after them would fight the volume
// slider back up to the target. Returns src unchanged when the optional
// gain_normalize setting is off.
export function attachUserNormalizer(ctx, key, src) {
    detachUserNormalizer(key);
    if (!V().state.settings?.gain_normalize) return src;
    const analyser = ctx.createAnalyser();
    analyser.fftSize = 512;
    src.connect(analyser); // tap only: the analyser feeds nothing onward
    const { gain, tick } = makeNormalizer(ctx, analyser);
    src.connect(gain);
    userNorms.set(key, { analyser, gain, tick });
    if (!normTimer) normTimer = setInterval(tickUserNormalizers, 100);
    return gain;
}

function tickUserNormalizers() {
    for (const n of userNorms.values()) n.tick();
}

export function detachUserNormalizer(key) {
    const n = userNorms.get(key);
    if (!n) return;
    userNorms.delete(key);
    try {
        n.gain.disconnect();
        n.analyser.disconnect();
    } catch { /* already disconnected */ }
    if (userNorms.size === 0 && normTimer) {
        clearInterval(normTimer);
        normTimer = null;
    }
}

// detachAllUserNormalizers stops the ticker when voice ends.
export function detachAllUserNormalizers() {
    for (const key of [...userNorms.keys()]) detachUserNormalizer(key);
}
