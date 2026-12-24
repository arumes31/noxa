// Encrypted channel media, worker side (Task 2). The frame cipher is the
// pinned, maintained LiveKit FrameCryptor (AES-GCM, codec-aware clear
// header as AAD, IV = SSRC | RTP timestamp | send counter). This module owns
// everything around it, for BOTH browser transform APIs:
//
//   - every endpoint (sender or receiver) gets exactly one pipeline, set up
//     through the same function whether its streams came from
//     createEncodedStreams (posted) or RTCRtpScriptTransform (onrtctransform);
//     the library's own onrtctransform and message handler are never
//     reachable from the page, so neither path can bypass these checks;
//   - keys are per publication slot and per epoch ("pid" + epoch, never a
//     shared or per-participant key); a retired epoch can never be installed
//     or accepted again, and stale (pid, epoch) frames are dropped;
//   - an endpoint is bound to one pid at a time; rebinding (a receiver MID
//     reassigned to another publisher) drops every frame tagged with the old
//     binding and only resumes after the new keys are installed (fence);
//   - encode output must be exactly the library's encrypted frame (length
//     +30 canonical bytes, trailer, active key slot, Opus/VP8/H.264); anything else is dropped,
//     so a disabled/keyless/unknown state can never emit plaintext;
//   - decode input must carry the encrypted trailer of a live epoch, and the
//     output must be exactly the authenticated plaintext (length -30) before
//     the replay window accepts it.
//
// The page talks to this module only through {op: ...} messages.
import { hardwareProbeFrame } from "./hardware-probe-frame.js";
import { mediaFrameEnvelope } from "./media-frame-envelope.js";
import { MediaReplayWindow } from "./media-replay.js";

export const MEDIA_E2EE_VERSION = "noxa-media-e2ee-v1";
export const MEDIA_E2EE_CODEC_VERSION = "noxa-media-e2ee-h264-v1";
export const SLOTS = Object.freeze(["mic", "cam", "screen", "screenaudio"]);
const IV_LENGTH = 12;
const OVERHEAD = 16 + IV_LENGTH + 2; // GCM tag + IV + trailer
const MIN_ENCRYPTED = 1 + OVERHEAD;
const KEYRING = 16;
// previous (switch grace) + current + newly delivered + its pre-derived ratchet successor.
const MAX_LIVE_EPOCHS = 4;
const MAX_PIDS = 512;
const MAX_ENDPOINTS = 512;
const MAX_RETIRED_MARKERS = 4096;
const FENCE = "noxa-fence";
export const HARDWARE_PROOF_MS = 1000;
export const INITIAL_KEYFRAME_HOLD_MS = 1000;
// Bound the one retained plaintext frame separately from the cipher's frame limit.
export const MAX_INITIAL_KEYFRAME_BYTES = 1024 * 1024;
// 2 x the 5-minute renewal plus grace.
export const MAX_RECEIVE_EPOCH_AGE = 12 * 60 * 1000;
const PID_RE = /^[\x21-\x7e]{1,160}$/;
const ENDPOINT_RE = /^[a-z]+:[A-Za-z0-9_-]{1,64}$/;
// "replay" is an exact duplicate of an accepted frame; "replay-old" a frame
// older than the replay window; "replay-full" a full window (or source table).
const DROP_REASONS = ["unbound", "empty", "plaintext", "nokey", "codec", "stale", "unauthenticated", "replay", "replay-old", "replay-full", "replay-invalid", "unencrypted", "hardware"];

export function validPid(pid) { return typeof pid === "string" && PID_RE.test(pid); }
export function validEpoch(epoch) { return Number.isSafeInteger(epoch) && epoch > 0; }
export function validKid(kid) { return Number.isInteger(kid) && kid >= 0 && kid < KEYRING; }

// Only codecs validated with the maintained frame cipher and SFU are admitted.
export function codecAllowed(frame, kind) {
    let mime = "";
    try { mime = String(frame.getMetadata?.().mimeType || "").toLowerCase(); } catch { mime = ""; }
    if (kind === "video") return mime === "video/vp8" || mime === "video/h264";
    return mime === "" || mime === "audio/opus";
}

export function installMediaE2EEWorker(scope, { reply } = {}) {
    const delegate = scope.onmessage;
    if (typeof delegate !== "function") throw new Error("maintained media worker missing");
    const original = typeof scope.postMessage === "function" ? scope.postMessage.bind(scope) : () => {};
    const send = reply || original;
    const fences = new Map();
    let fenceSeq = 0;
    let initialized = null;
    // The library's own replies never reach the page; only fence/init acks
    // are consumed here. Library errors become counters.
    scope.postMessage = (message) => {
        if (message?.kind === "enable" && message.data?.participantIdentity === FENCE) {
            const done = fences.get(message.data.uuid); fences.delete(message.data.uuid); done?.();
        } else if (message?.kind === "initAck") initialized?.();
        else if (message?.kind === "error") stats.cryptorErrors++;
    };
    const lk = (kind, data) => delegate({ data: { kind, data } });
    const fence = () => new Promise(resolve => {
        const uuid = `f${++fenceSeq}`;
        fences.set(uuid, resolve);
        lk("enable", { participantIdentity: FENCE, enabled: true, uuid });
    });

    const stats = { encrypted: 0, decrypted: 0, cryptorErrors: 0, dropped: Object.fromEntries(DROP_REASONS.map(r => [r, 0])) };
    const pids = new Map();      // pid -> {epochs: Map<epoch,{kid,key,fp}>, active, retired}
    const retiredMarks = new Map(); // pid -> highest retired epoch, survives forget
    // LiveKit removeTransform unassigns a cryptor but retains it. Reuse a
    // bounded set of library identities/track IDs after aborting closed pipes,
    // rather than create a new retained cryptor/key handler on every reconnect.
    const freeLibrarySlots = [];
    let librarySlots = 0;
    const endpoints = new Map(); // id -> endpoint
    const windows = new Map();   // pid#epoch -> MediaReplayWindow
    const pendingBinds = new Map(); // endpoint id -> pid, bound before its rtctransform event
    let queue = Promise.resolve();
    const serial = task => { const run = queue.then(task); queue = run.catch(() => {}); return run; };
    const drop = (ep, reason) => { stats.dropped[reason]++; if (ep) ep.dropped[reason] = (ep.dropped[reason] || 0) + 1; };

    async function junk() {
        const bytes = crypto.getRandomValues(new Uint8Array(32));
        return crypto.subtle.importKey("raw", bytes, "HKDF", false, ["deriveBits", "deriveKey"]);
    }
    function retiredThrough(pid) { return Math.max(pids.get(pid)?.retired || 0, retiredMarks.get(pid) || 0); }
    function mark(pid, epoch) {
        retiredMarks.delete(pid);
        retiredMarks.set(pid, Math.max(epoch, retiredThrough(pid)));
        while (retiredMarks.size > MAX_RETIRED_MARKERS) retiredMarks.delete(retiredMarks.keys().next().value);
    }
    function liveEpoch(pid, epoch) { return pids.get(pid)?.epochs.has(epoch) === true; }

    // Remove one epoch everywhere: maps first (frames drop synchronously),
    // then scrub the library slot with unrelated junk material.
    async function retireEpoch(pid, epoch) {
        const state = pids.get(pid); const entry = state?.epochs.get(epoch);
        if (!entry) return;
        for (const ep of endpoints.values()) if (ep.pid === pid && ep.hardwareHold?.scope.epoch === epoch) cancelHardwareHold(ep);
        state.epochs.delete(epoch);
        state.retired = Math.max(state.retired, epoch);
        if (state.active === epoch) state.active = 0;
        mark(pid, epoch);
        windows.delete(`${pid}#${epoch}`);
        for (const ep of endpoints.values()) {
            if (ep.pid !== pid || ep.kids.get(entry.kid) !== epoch) continue;
            ep.kids.delete(entry.kid);
            lk("setKey", { participantIdentity: ep.lk, key: await junk(), keyIndex: entry.kid, updateCurrentKeyIndex: false });
        }
    }

    async function installInto(ep) {
        const state = pids.get(ep.pid);
        const wanted = new Map();
        for (const [epoch, entry] of state?.epochs || []) wanted.set(entry.kid, { epoch, entry });
        for (const [kid] of ep.kids) {
            if (!wanted.has(kid) || wanted.get(kid).epoch !== ep.kids.get(kid)) {
                ep.kids.delete(kid);
                lk("setKey", { participantIdentity: ep.lk, key: await junk(), keyIndex: kid, updateCurrentKeyIndex: false });
            }
        }
        const installed = [];
        for (const [kid, { epoch, entry }] of wanted) {
            if (ep.kids.get(kid) === epoch) continue;
            lk("setKey", { participantIdentity: ep.lk, key: entry.key, keyIndex: kid, updateCurrentKeyIndex: ep.operation === "encode" && state.active === epoch });
            installed.push([kid, epoch]);
        }
        return installed;
    }

    function cancelHardwareHold(ep) { ep.hardwareHold?.finish("cancelled"); }

    function hardwareScopeCurrent(ep, scope) {
        const state = pids.get(scope.pid);
        return endpoints.get(ep.id) === ep && ep.ready && !ep.abort.signal.aborted &&
            ep.gen === scope.gen && ep.pid === scope.pid && ep.sourceTag === scope.sourceTag &&
            state?.active === scope.epoch && state.epochs.get(scope.epoch) === scope.entry &&
            ep.kids.get(scope.kid) === scope.epoch;
    }

    function dropInitialFrame(ep, input) {
        // A key change during AES can discard the IDR after pre-admission
        // cleared needsKeyframe. Revalidate hardware and request a fresh IDR
        // through the normal proof path, without another hold/probe grace.
        if (input.heldOriginal && ep.ready && !ep.abort.signal.aborted && ep.gen === input.gen &&
            ep.pid === input.pid && ep.sourceTag === input.initialScope.sourceTag) {
            ep.hardwareUntil = 0;
            ep.needsKeyframe = true;
        }
        return drop(ep, "stale");
    }
    // Stream backpressure retains one bounded original keyframe here, before
    // encryption. The independent operation queue can still deliver proof,
    // rotate keys or revoke the source; it must never await this promise.
    function waitForInitialHardwareProof(ep) {
        const state = pids.get(ep.pid), epoch = state?.active, entry = state?.epochs.get(epoch);
        const scope = { gen: ep.gen, pid: ep.pid, sourceTag: ep.sourceTag, epoch, kid: entry?.kid, entry };
        if (!entry || !hardwareScopeCurrent(ep, scope)) return Promise.resolve({ reason: "cancelled", scope });
        return new Promise(resolve => {
            let timer;
            const held = { scope, deadline: performance.now() + INITIAL_KEYFRAME_HOLD_MS, finish: null };
            const aborted = () => held.finish("cancelled");
            held.finish = reason => {
                if (ep.hardwareHold !== held) return;
                ep.hardwareHold = null;
                clearTimeout(timer);
                ep.abort.signal.removeEventListener("abort", aborted);
                resolve({ reason, scope, deadline: held.deadline });
            };
            ep.hardwareHold = held;
            ep.abort.signal.addEventListener("abort", aborted, { once: true });
            timer = setTimeout(() => held.finish("timeout"), INITIAL_KEYFRAME_HOLD_MS);
            if (ep.abort.signal.aborted) aborted();
        });
    }

    function attach(id, operation, kind, readable, writable, transformer = null, hardwareRequired = false) {
        if (typeof id !== "string" || !ENDPOINT_RE.test(id) || (operation !== "encode" && operation !== "decode") || (kind !== "audio" && kind !== "video")) throw new Error("invalid media endpoint");
        if (endpoints.has(id)) throw new Error("media endpoint already attached");
        if (endpoints.size >= MAX_ENDPOINTS) throw new Error("media endpoint capacity reached");
        const matching = freeLibrarySlots.findIndex(slot => slot.operation === operation && slot.kind === kind);
        // A fenced idle cryptor can also change operation/kind: setupTransform
        // replaces its pipeline and codec. Never exhaust capacity on idle slots.
        const available = matching >= 0 ? matching : freeLibrarySlots.length ? 0 : -1;
        const libraryID = available >= 0 ? freeLibrarySlots.splice(available, 1)[0].id : (librarySlots < MAX_ENDPOINTS ? `slot:${++librarySlots}` : "");
        if (!libraryID) throw new Error("media cryptor capacity reached");
        const abort = new AbortController();
        const ep = { id, operation, kind, libraryID, abort, lk: `ep:${libraryID}`, pid: "", gen: 0, ready: false, kids: new Map(), dropped: {}, frames: 0, authenticated: false, transformer, hardwareRequired, hardwareUntil: 0, hardwareCheckAt: 0, hardwareProbed: false, hardwareProven: false, hardwareHoldAttempted: false, hardwareHold: null, needsKeyframe: false, sourceTag: "" };
        endpoints.set(id, ep);
        if (pendingBinds.has(id)) {
            const binding = pendingBinds.get(id);
            pendingBinds.delete(id);
            serial(() => ops.bind({ id, ...binding })).catch(error => send({ event: "attach-failed", id, error: String(error?.message || error) }));
        }
        lk("enable", { participantIdentity: ep.lk, enabled: true });
        const inputs = new WeakMap();
        const pre = new TransformStream({
            async transform(frame, controller) {
                if (!ep.ready || !ep.pid) return drop(ep, "unbound");
                const n = frame.data?.byteLength || 0;
                if (n === 0) return drop(ep, "empty");
                if (!codecAllowed(frame, ep.kind)) return drop(ep, "codec");
                if (ep.operation === "encode") {
                    if (!ep.kids.size || !pids.get(ep.pid)?.active) return drop(ep, "nokey");
                    // Frame-driven checks avoid background-tab timer throttling.
                    // The page still verifies the actual encoder; a missed proof
                    // expires closed even if the page is busy or suspended.
                    if (ep.hardwareRequired && ep.pid === "self|screen" && performance.now() >= ep.hardwareCheckAt) {
                        ep.hardwareCheckAt = performance.now() + 300;
                        send({ event: "hardware-check", id: ep.id });
                    }
                    let initialScope = null, heldOriginal = false;
                    if (ep.hardwareRequired && ep.pid === "self|screen" && performance.now() >= ep.hardwareUntil &&
                        !ep.hardwareProbed && !ep.hardwareProven && !ep.hardwareHoldAttempted && frame.type === "key" &&
                        n <= MAX_INITIAL_KEYFRAME_BYTES && mediaFrameEnvelope(frame)) {
                        ep.hardwareHoldAttempted = true;
                        const outcome = await waitForInitialHardwareProof(ep);
                        if (outcome.reason === "cancelled" || !hardwareScopeCurrent(ep, outcome.scope)) return drop(ep, "stale");
                        if ((outcome.reason === "proof" && performance.now() >= outcome.deadline) ||
                            (outcome.reason !== "proof" && ep.hardwareProven)) return drop(ep, "hardware");
                        initialScope = outcome.scope;
                        heldOriginal = outcome.reason === "proof";
                    }
                    if (ep.hardwareRequired && ep.pid === "self|screen" && performance.now() >= ep.hardwareUntil) {
                        if (ep.hardwareProbed || ep.hardwareProven) return drop(ep, "hardware");
                        const probe = hardwareProbeFrame(frame);
                        if (!probe) return drop(ep, "hardware");
                        frame.data = probe.buffer;
                        ep.hardwareProbed = true;
                    } else if (ep.needsKeyframe) {
                        if (frame.type !== "key") return drop(ep, "hardware");
                        ep.needsKeyframe = false;
                    }
                    const envelope = mediaFrameEnvelope(frame);
                    if (!envelope) return drop(ep, "codec");
                    inputs.set(frame, { gen: ep.gen, pid: ep.pid, n: envelope.size, initialScope, heldOriginal });
                    return controller.enqueue(frame);
                }
                const envelope = mediaFrameEnvelope(frame, true);
                if (!envelope) return drop(ep, "codec");
                const bytes = envelope.tail;
                if (bytes.length < MIN_ENCRYPTED || bytes[bytes.length - 2] !== IV_LENGTH) return drop(ep, "plaintext");
                const kid = bytes[bytes.length - 1];
                const epoch = ep.kids.get(kid);
                if (!epoch || !liveEpoch(ep.pid, epoch)) return drop(ep, "nokey");
                // A receive epoch older than MAX_RECEIVE_EPOCH_AGE is stale: keys
                // renew every 5 minutes, and the replay window assumes an epoch
                // never lives near half the RTP timestamp range.
                // Monotonic clock: a wall-clock step never expires keys early.
                if (performance.now() - pids.get(ep.pid).epochs.get(epoch).at > MAX_RECEIVE_EPOCH_AGE) return drop(ep, "stale");
                inputs.set(frame, { gen: ep.gen, pid: ep.pid, epoch, n: envelope.size, iv: bytes.slice(bytes.length - 2 - IV_LENGTH, bytes.length - 2) });
                controller.enqueue(frame);
            },
        });
        const post = new TransformStream({
            transform(frame, controller) {
                const input = inputs.get(frame); inputs.delete(frame);
                if (!input || input.gen !== ep.gen || input.pid !== ep.pid || !ep.ready) return drop(ep, "stale");
                if (ep.operation === "encode") {
                    if (input.initialScope && (!hardwareScopeCurrent(ep, input.initialScope) ||
                        input.heldOriginal && performance.now() >= ep.hardwareUntil)) return dropInitialFrame(ep, input);
                    const envelope = mediaFrameEnvelope(frame, true);
                    if (!envelope) return drop(ep, "unencrypted");
                    const bytes = envelope.tail;
                    if (envelope.size !== input.n + OVERHEAD || bytes[bytes.length - 2] !== IV_LENGTH || !liveEpoch(ep.pid, ep.kids.get(bytes[bytes.length - 1]))) return drop(ep, "unencrypted");
                    if (input.initialScope && ep.kids.get(bytes[bytes.length - 1]) !== input.initialScope.epoch) return dropInitialFrame(ep, input);
                    stats.encrypted++; ep.frames++;
                    return controller.enqueue(frame);
                }
                if (!liveEpoch(input.pid, input.epoch)) return drop(ep, "stale");
                // The library forwards a frame unchanged when it does not
                // decrypt it; only an authenticated frame shrinks by exactly
                // the tag, IV and trailer.
                if (mediaFrameEnvelope(frame)?.size !== input.n - OVERHEAD) return drop(ep, "unauthenticated");
                const key = `${input.pid}#${input.epoch}`;
                let window = windows.get(key);
                if (!window) { window = new MediaReplayWindow(); windows.set(key, window); }
                const verdict = window.check(input.iv);
                if (verdict !== "ok") return drop(ep, verdict === "duplicate" ? "replay" : verdict === "old" ? "replay-old" : verdict === "full" ? "replay-full" : "replay-invalid");
                stats.decrypted++; ep.frames++;
                // The page keeps a new or rebound receiver's track disabled and
                // unattached until this first authenticated frame of its binding
                // (nothing decoded before the transform existed reaches a sink);
                // a keyframe request then refreshes the picture.
                if (!ep.authenticated) {
                    ep.authenticated = true;
                    send({ event: "first-frame", id: ep.id, gen: ep.gen });
                    if (ep.kind === "video") { try { ep.transformer?.sendKeyFrameRequest?.()?.catch?.(() => {}); } catch { /* not all runtimes */ } }
                }
                controller.enqueue(frame);
            },
        });
        ep.outputClosed = post.readable.pipeTo(writable, {signal:abort.signal}).catch(() => {});
        lk(operation, { participantIdentity: ep.lk, trackId: libraryID, codec: kind === "video" ? "vp8" : undefined, hasPacketTrailer: false,
            readableStream: readable.pipeThrough(pre, {signal:abort.signal}), writableStream: post.writable });
        return ep;
    }

    const ops = {
        async init() {
            if (!initialized) {
                const ready = new Promise(resolve => { initialized = resolve; });
                lk("init", { keyProviderOptions: { sharedKey: false, ratchetSalt: "LKFrameEncryptionKey", ratchetWindowSize: 0, failureTolerance: -1, keyringSize: KEYRING, keySize: 128 }, loglevel: "silent" });
                await ready;
            }
            return { version: MEDIA_E2EE_VERSION };
        },
        attach({ id, operation, kind, readable, writable, hardwareRequired = false }) { attach(id, operation, kind, readable, writable, null, hardwareRequired); return {}; },
        async detach({ id }) {
            if (typeof id !== "string" || !ENDPOINT_RE.test(id)) throw new Error("invalid media endpoint");
            pendingBinds.delete(id);
            const ep = endpoints.get(id);
            if (!ep) return {};
            cancelHardwareHold(ep);
            ep.ready = false; ep.gen++; ep.pid = ""; ep.kids.clear();
            ep.hardwareUntil = 0;
            ep.abort.abort(new DOMException("noXa endpoint detached", "AbortError"));
            await ep.outputClosed;
            // Scrub the detached library endpoint's key ring. Publication key
            // material and replay windows stay scoped to this voice session.
            const replacement = await junk();
            await Promise.all(Array.from({length:KEYRING}, (_,kid) => lk("setKey", {participantIdentity:ep.lk,key:replacement,keyIndex:kid,updateCurrentKeyIndex:false})));
            lk("removeTransform", {trackId:ep.libraryID,participantIdentity:ep.lk});
            endpoints.delete(id);
            await fence();
            freeLibrarySlots.push({id:ep.libraryID,operation:ep.operation,kind:ep.kind});
            return {};
        },
        hardwareProof({ id, pid, sourceTag = "", enabled }) {
            const ep = endpoints.get(id);
            if (!ep || ep.operation !== "encode" || ep.kind !== "video" || typeof enabled !== "boolean") throw new Error("invalid hardware proof");
            if (pid !== ep.pid || sourceTag !== ep.sourceTag) return { superseded: true };
            const wasActive = ep.hardwareUntil > performance.now();
            ep.hardwareUntil = enabled ? performance.now() + HARDWARE_PROOF_MS : 0;
            if (enabled) {
                ep.hardwareProven = true;
                const held = ep.hardwareHold;
                if (held && hardwareScopeCurrent(ep, held.scope)) held.finish(performance.now() < held.deadline ? "proof" : "timeout");
                if (!wasActive) {
                    ep.needsKeyframe = true;
                    try { ep.transformer?.generateKeyFrame?.()?.catch?.(() => {}); } catch { /* legacy API uses the owner hook */ }
                    send({ event: "hardware-ready", id: ep.id, pid: ep.pid });
                }
            }
            return {};
        },
        async bind({ id, pid, sourceTag = "" }) {
            if (typeof id !== "string" || !ENDPOINT_RE.test(id) || (pid !== "" && !validPid(pid)) || (sourceTag !== "" && !validPid(sourceTag))) throw new Error("invalid media binding");
            const ep = endpoints.get(id);
            if (!ep) {
                // RTCRtpScriptTransform attaches on the worker's rtctransform
                // event, which may arrive after this message: keep the binding
                // and apply it the moment the endpoint attaches.
                if (!pendingBinds.has(id) && pendingBinds.size >= MAX_ENDPOINTS) throw new Error("media endpoint capacity reached");
                pendingBinds.set(id, { pid, sourceTag });
                return { pending: true };
            }
            // A repeated bind reports the binding's state, so a page that lost
            // the previous reply (timeout) adopts it instead of waiting for a
            // first-frame event that was already sent (review P3-1).
            if (ep.pid === pid && ep.ready && ep.sourceTag === sourceTag) return { gen: ep.gen, authenticated: ep.authenticated };
            cancelHardwareHold(ep);
            const changed = ep.pid !== pid;
            ep.ready = false; ep.gen++; ep.hardwareUntil = 0; ep.hardwareProbed = false; ep.hardwareProven = false; ep.hardwareHoldAttempted = false; ep.needsKeyframe = false; ep.sourceTag = sourceTag; ep.pid = pid; ep.authenticated = false;
            const gen = ep.gen;
            // Key slots are only meaningful within one publication: on any pid
            // change every slot is scrubbed, so a colliding (kid, epoch) of the
            // former publication can never be mistaken for the new one.
            if (changed) {
                ep.kids.clear();
                for (let kid = 0; kid < KEYRING; kid++) lk("setKey", { participantIdentity: ep.lk, key: await junk(), keyIndex: kid, updateCurrentKeyIndex: false });
            }
            if (!pid) { await installInto(ep); return { gen }; }
            const installed = await installInto(ep);
            await fence();
            if (ep.gen !== gen) return { gen: ep.gen, superseded: true };
            for (const [kid, epoch] of installed) if (liveEpoch(pid, epoch)) ep.kids.set(kid, epoch);
            ep.ready = true;
            return { gen };
        },
        async key({ pid, epoch, kid, key }) {
            if (!validPid(pid) || !validEpoch(epoch) || !validKid(kid) || !(key instanceof Uint8Array) || key.length !== 32) throw new Error("invalid media key");
            if (epoch <= retiredThrough(pid)) throw new Error("retired media epoch");
            const fp = Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", key))).join(",");
            let state = pids.get(pid);
            const existing = state?.epochs.get(epoch);
            if (existing) {
                if (existing.fp !== fp || existing.kid !== kid) throw new Error("conflicting media key for epoch");
                return { installed: false };
            }
            if (!state) {
                if (pids.size >= MAX_PIDS) throw new Error("media key capacity reached");
                state = { epochs: new Map(), active: 0, retired: retiredThrough(pid) };
                pids.set(pid, state);
            }
            const material = await crypto.subtle.importKey("raw", key, "HKDF", false, ["deriveBits", "deriveKey"]);
            if (epoch <= retiredThrough(pid) || state.epochs.has(epoch)) throw new Error("retired media epoch");
            // A key slot is reused only by a newer epoch; whatever held it retires.
            // A key slot is only ever taken over by a NEWER epoch.
            for (const [old, entry] of state.epochs) if (entry.kid === kid && old > epoch) throw new Error("a newer media epoch holds this key slot");
            for (const [old, entry] of [...state.epochs]) if (entry.kid === kid) await retireEpoch(pid, old);
            if (state.epochs.size >= MAX_LIVE_EPOCHS && epoch < Math.min(...state.epochs.keys())) throw new Error("stale media epoch");
            while (state.epochs.size >= MAX_LIVE_EPOCHS) await retireEpoch(pid, Math.min(...state.epochs.keys()));
            state.epochs.set(epoch, { kid, key: material, fp, at: performance.now() });
            const waiting = [];
            for (const ep of endpoints.values()) {
                if (ep.pid !== pid) continue;
                lk("setKey", { participantIdentity: ep.lk, key: material, keyIndex: kid, updateCurrentKeyIndex: false });
                waiting.push(ep);
            }
            await fence();
            for (const ep of waiting) if (ep.pid === pid && liveEpoch(pid, epoch)) ep.kids.set(kid, epoch);
            return { installed: true };
        },
        async activate({ pid, epoch }) {
            const state = pids.get(pid); const entry = state?.epochs.get(epoch);
            if (!entry) throw new Error("unknown media epoch");
            if (state.active && epoch < state.active) throw new Error("media epoch is older than the active one");
            if (state.active !== epoch) for (const ep of endpoints.values()) if (ep.pid === pid) cancelHardwareHold(ep);
            state.active = epoch;
            for (const ep of endpoints.values()) {
                if (ep.pid === pid && ep.operation === "encode") lk("setKey", { participantIdentity: ep.lk, key: entry.key, keyIndex: entry.kid, updateCurrentKeyIndex: true });
            }
            await fence();
            return {};
        },
        async retire({ pid, through }) {
            if (!validPid(pid) || !Number.isSafeInteger(through)) throw new Error("invalid media retirement");
            const state = pids.get(pid);
            for (const epoch of [...(state?.epochs.keys() || [])]) if (epoch <= through) await retireEpoch(pid, epoch);
            if (through > 0) mark(pid, through);
            if (state) state.retired = Math.max(state.retired, through);
            await fence();
            return {};
        },
        // Retires exactly one epoch (older live epochs stay usable).
        async retireOne({ pid, epoch }) {
            if (!validPid(pid) || !validEpoch(epoch)) throw new Error("invalid media retirement");
            await retireEpoch(pid, epoch);
            await fence();
            return {};
        },
        async forget({ pid }) {
            if (!validPid(pid)) throw new Error("invalid media pid");
            for (const ep of endpoints.values()) if (ep.pid === pid) cancelHardwareHold(ep);
            const state = pids.get(pid);
            for (const epoch of [...(state?.epochs.keys() || [])]) await retireEpoch(pid, epoch);
            pids.delete(pid);
            await fence();
            return {};
        },
        stats({ id } = {}) {
            const ep = id ? endpoints.get(id) : null;
            return { ...structuredClone(stats), endpoint: ep ? { pid: ep.pid, ready: ep.ready, activeEpoch: pids.get(ep.pid)?.active || 0, frames: ep.frames, dropped: { ...ep.dropped }, kids: [...ep.kids.entries()] } : undefined,
                pids: pids.size, endpoints: endpoints.size, librarySlots };
        },
    };

    scope.onmessage = event => {
        const { op, seq, ...data } = event.data || {};
        const handler = Object.hasOwn(ops, op) ? ops[op] : null;
        const respond = (ok, value) => { if (seq !== undefined) send({ seq, ok, value }); };
        if (!handler) { respond(false, "unknown media operation"); return; }
        // attach must run synchronously so no frame can arrive unhandled.
        if (op === "attach") {
            try { respond(true, handler(data)); } catch (error) {
                // The page posts attach without a seq; report like onrtctransform.
                if (seq === undefined) send({ event: "attach-failed", id: data.id, error: String(error?.message || error) });
                else respond(false, String(error?.message || error));
            }
            return;
        }
        serial(() => handler(data)).then(value => respond(true, value), error => respond(false, String(error?.message || error)));
    };
    // RTCRtpScriptTransform delivers its streams here. The options carry
    // only the endpoint identity; keys and bindings come via messages.
    scope.onrtctransform = event => {
        const { transformer } = event;
        const { id, operation, kind, hardwareRequired = false } = transformer?.options || {};
        try { attach(id, operation, kind, transformer.readable, transformer.writable, transformer, hardwareRequired); }
        catch (error) { send({ event: "attach-failed", id, error: String(error?.message || error) }); }
    };
    return { stats, endpoints, pids };
}
