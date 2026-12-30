import assert from "node:assert/strict";
import { test } from "node:test";
import { readFileSync, readdirSync } from "node:fs";
import { createHash } from "node:crypto";
import { moduleSource } from "./module-source.mjs";
import { SOUND_DEFINITIONS, SOUND_EVENTS } from "../src/sound-catalog.js";
import { SoundEngine, soundVolume } from "../src/sound-engine.js";

function fixture(options = {}) {
    const sources = [];
    const params = () => ({ value: 1, setValueAtTime() {}, linearRampToValueAtTime() {} });
    const node = () => ({ gain: params(), connect(n) { return n; }, disconnect() { this.disconnected = true; } });
    const ctx = {
        state: "running", currentTime: 0, destination: {}, sinkId: "", sampleRate: 48000,
        createGain: node,
        createBufferSource() {
            const s = { ...node(), start() { this.started = true; }, stop() { this.onended?.(); } };
            sources.push(s); return s;
        },
        decodeAudioData: async () => ({ duration: .1 }),
        resume: async () => { ctx.state = "running"; },
        close: async () => { ctx.state = "closed"; },
        setSinkId: async (id) => { ctx.sinkId = id; },
    };
    const state = { settings: { play_sounds: true, sound_volume: 100, event_sounds: {} } };
    let now = 0;
    let dnd = false;
    const engine = new SoundEngine({
        getState: () => state, isDND: () => dnd, createContext: () => ctx,
        load: async () => new ArrayBuffer(8), now: () => now, warn() {}, ...options,
    });
    return { engine, state, ctx, sources, tick: (ms = 1000) => { now += ms; ctx.currentTime += ms / 1000; }, dnd: (v) => { dnd = v; } };
}

test("default output aliases share the system route without changing saved preferences", async () => {
    const f = fixture();
    f.state.settings.playback_device_id = "default";
    const routes = [];
    f.ctx.setSinkId = async id => { routes.push(id); };
    await f.engine.preload(["dm"]);
    await f.engine.setOutput("");
    await f.engine.setOutput(undefined);
    assert.deepEqual(routes, [""]);
    assert.equal(f.state.settings.playback_device_id, "default");
    await f.engine.setOutput("communications");
    assert.deepEqual(routes, ["", "communications"], "explicit communications output is preserved");
});

test("a trusted gesture can retry a pending startup resume synchronously and only once", async () => {
    const f = fixture();
    f.ctx.state = "suspended";
    const completions = [];
    f.ctx.resume = () => new Promise(resolve => completions.push(resolve));
    const startup = f.engine.resume();
    assert.equal(completions.length, 1, "resume is called in the caller's activation turn");
    for (let i = 0; i < 20; i++) void f.engine.resume();
    assert.equal(completions.length, 1);
    const gesture = f.engine.resume({ userGesture: true });
    assert.equal(completions.length, 2, "a pending policy-blocked attempt must not swallow the gesture");
    for (let i = 0; i < 20; i++) void f.engine.resume({ userGesture: true });
    assert.equal(completions.length, 2, "pending native calls remain bounded");
    f.ctx.state = "running";
    completions[1]();
    assert.equal(await gesture, true);
    completions[0]();
    assert.equal(await startup, true);
    assert.equal(f.sources.length, 0, "unlock does not replay an old notification");
    await f.engine.dispose();
});

test("resume failures remain retryable without overriding notification mute", async () => {
    const f = fixture();
    f.ctx.state = "suspended";
    f.state.settings.play_sounds = false;
    f.ctx.resume = () => { throw Error("activation required"); };
    assert.equal(await f.engine.resume(), false);
    f.ctx.resume = async () => { f.ctx.state = "running"; };
    assert.equal(await f.engine.resume({ userGesture: true }), true);
    await f.engine.preload(["dm"]);
    assert.equal(f.engine.play("dm"), false);
    assert.equal(f.sources.length, 0);
    await f.engine.dispose();
});

test("a rejected gesture keeps the pending startup tracked while allowing a later real gesture", async () => {
    const f = fixture();
    f.ctx.state = "suspended";
    let attempts = 0, finishStartup;
    f.ctx.resume = () => {
        attempts++;
        if (attempts === 1) return new Promise(resolve => { finishStartup = resolve; });
        if (attempts === 2) return Promise.reject(Error("activation not yet allowed"));
        f.ctx.state = "running";
        return Promise.resolve();
    };
    const startup = f.engine.resume();
    assert.equal(await f.engine.resume({ userGesture: true }), false);
    for (let i = 0; i < 100; i++) void f.engine.resume();
    assert.equal(attempts, 2, "a rejected gesture does not orphan the still-pending startup");
    assert.equal(f.engine.resumeAttempts.size, 1);
    assert.equal(await f.engine.resume({ userGesture: true }), true);
    assert.equal(attempts, 3);
    finishStartup();
    await startup;
    assert.equal(f.engine.resumeAttempts.size, 0);
    assert.equal(f.sources.length, 0);
    await f.engine.dispose();
});

test("all 33 events have unique replacement PCM assets with safe endpoints and levels", () => {
    assert.equal(SOUND_EVENTS.length, 33);
    const directory = new URL("../src/assets/sounds/", import.meta.url);
    const metrics = JSON.parse(readFileSync(new URL("metrics.json", directory), "utf8"));
    const provenance = JSON.parse(readFileSync(new URL("provenance.json", directory), "utf8"));
    const recipes = JSON.parse(readFileSync(new URL("../../../tools/effect-recipes.json", import.meta.url), "utf8"));
    assert.deepEqual(recipes.events.map(event => event.id), SOUND_EVENTS);
    assert.equal(readdirSync(directory).filter(x => x.endsWith(".wav")).length, 33);
    const hashes = new Set();
    for (const id of SOUND_EVENTS) {
        const def = SOUND_DEFINITIONS[id];
        const maxDuration = { poke: 1.1, dm: .45 }[id] ?? .3;
        assert.ok(def.duration >= .02 && def.duration <= maxDuration, `${id} duration`);
        const wav = readFileSync(new URL(`${id}.wav`, directory));
        assert.equal(createHash("sha256").update(wav).digest("hex"), metrics[id].sha256, `${id} shipped hash`);
        assert.equal(metrics[id].duration, def.duration);
        if (id === "poke") {
            const recording = recipes.events.find(event => event.id === id).recording;
            assert.equal(recording.sha256, metrics[id].sha256, "regeneration preserves the approved poke");
            assert.equal(recording.path, "client/frontend/src/assets/sounds/poke.wav");
            assert.equal(def.duration, 0.6);
            assert.equal(recording.edits[0].sequence, "Speech only; trailing double beep removed");
        }
        if (id === "dm" || id === "channel_message") {
            // The user-selected tonal cues (auditions D39 and C33) are preserved recordings.
            const recording = recipes.events.find(event => event.id === id).recording;
            assert.equal(recording.sha256, metrics[id].sha256, `regeneration preserves the selected ${id} cue`);
            assert.equal(recording.edits[0].file, id === "dm" ? "D39.wav" : "C33.wav");
        }
        assert.ok(provenance.edits[id].length > 0, `${id} source provenance`);
        for (const edit of provenance.edits[id]) {
            if (id === "poke") {
                assert.equal(edit.source, "poke_g05");
                assert.equal(provenance.sources[edit.source].voice, "Microsoft David Desktop");
                assert.equal(edit.transcript, "Wake up!");
            } else if (id === "dm" || id === "channel_message") {
                assert.equal(edit.source, "message_cues");
                assert.equal(provenance.sources[edit.source].engine, "tools/synthesize-message-cues.py");
            } else {
                assert.equal(provenance.sources[edit.source].license, "CC0-1.0");
            }
            assert.match(edit.sourceFileSha256, /^[a-f0-9]{64}$/);
            assert.ok(!["robin", "dawith"].includes(edit.source), `${id} excluded source package`);
            assert.doesNotMatch(edit.file, /glass|pluck|bong|ding|alarm|chip|dice|die-|negative/i);
        }
        assert.equal(wav.toString("ascii", 0, 4), "RIFF");
        assert.equal(wav.readUInt16LE(22), 1);
        assert.equal(wav.readUInt32LE(24), 48000);
        assert.equal(wav.readUInt16LE(34), 16);
        assert.equal(wav.length, 44 + Math.round(def.duration * 48000) * 2);
        assert.equal(wav.readInt16LE(44), 0);
        assert.equal(wav.readInt16LE(wav.length - 2), 0);
        let peak = 0, sum = 0;
        for (let i = 44; i < wav.length; i += 2) { const s = wav.readInt16LE(i) / 32768; peak = Math.max(peak, Math.abs(s)); sum += s; }
        assert.ok(peak <= .1151, `${id} peak ${peak}`);
        assert.ok(Math.abs(sum / ((wav.length - 44) / 2)) < .0001, `${id} DC`);
        hashes.add(wav.toString("base64"));
    }
    assert.equal(hashes.size, 33);
});

test("global, event, DND and replay gates survive forced previews", async () => {
    const f = fixture(); await f.engine.preload();
    f.state.settings.play_sounds = false;
    assert.equal(f.engine.play("mention"), false);
    assert.equal(f.engine.play("mention", { preview: true }), true);
    f.tick(); f.state.settings.event_sounds.dm = false;
    assert.equal(f.engine.play("dm", { preview: true }), false);
    f.dnd(true); assert.equal(f.engine.play("poke", { preview: true }), false);
    f.dnd(false); f.state.settings.play_sounds = true; f.state.replayingTabID = "old";
    assert.equal(f.engine.play("poke"), false);
    assert.equal(f.engine.play("poke", { preview: true }), true);
});

test("volume clamps malformed inputs and preserves zero and 200 percent", () => {
    for (const [input, expected] of [[undefined,1],[null,1],[NaN,1],[Infinity,1],["bad",1],[-1,0],[0,0],[100,1],[200,2],[900,2]]) assert.equal(soundVolume(input), expected);
});

test("bursts are bounded, warnings are admitted and repeated PTT releases resources", async () => {
    const f = fixture(); await f.engine.preload();
    for (let i = 0; i < 100; i++) f.engine.play("user_join");
    assert.equal(f.sources.filter(s => s.started).length, 1);
    for (const name of ["mention", "dm", "poke", "connection_lost"]) f.engine.play(name);
    assert.ok(f.engine.active.size <= 4);
    for (let i = 0; i < 1000; i++) { f.tick(40); f.engine.play(i % 2 ? "ptt_off" : "ptt_on"); }
    assert.ok(f.engine.active.size <= 4);
    for (const source of f.sources) source.onended?.();
    assert.equal(f.engine.active.size, 0);
    assert.ok(f.sources.every(s => s.disconnected));
    await f.engine.dispose(); assert.equal(f.ctx.state, "closed");
});

test("unknown events, failed context creation and failed loads never throw", async () => {
    const f = fixture({ createContext() { throw new Error("unavailable"); } });
    assert.equal(f.engine.play("bogus"), false);
    assert.equal(f.engine.play("toString"), false);
    await f.engine.preload(); assert.equal(f.engine.play("dm"), false);
    const broken = fixture({ load: async () => { throw new Error("missing"); } });
    await broken.engine.preload(); assert.equal(broken.engine.play("ptt_on"), false);
    await broken.engine.dispose();
});

test("preview uses draft volume, and output routing follows selection and falls back", async () => {
    const f = fixture(); await f.engine.preload();
    assert.equal(f.engine.play("dm", { preview: true, settings: { sound_volume: 0 } }), false);
    await f.engine.setOutput("speaker"); assert.equal(f.ctx.sinkId, "speaker");
    f.ctx.setSinkId = async (id) => { if (id) throw new Error("removed"); f.ctx.sinkId = id; };
    await f.engine.setOutput("missing"); assert.equal(f.ctx.sinkId, "");
});

test("production triggers only use registered events and obsolete sound paths are absent", () => {
    const sources = ["notifications.js", "sounds.js", "settings-ui.js"];
    const text = [moduleSource("main"), moduleSource("chat-ui"), ...sources.map(name => readFileSync(new URL("../src/" + name, import.meta.url), "utf8"))].join("\n");
    for (const match of text.matchAll(/(?:playEvent|notify)\("([a-z_]+)"/g)) {
        assert.ok(SOUND_EVENTS.includes(match[1]), match[1]);
    }
    assert.doesNotMatch(text, /createOscillator|channel_join\.mp3|playChannelJoin|custom_sounds|function beep|const CUES|const PACKS/);
    assert.ok(!readdirSync(new URL("../src/assets/", import.meta.url)).includes("channel_join.mp3"));
    const defaults = readFileSync(new URL("../../../rust/crates/noxa-client/src/settings.rs", import.meta.url), "utf8");
    for (const id of SOUND_EVENTS) assert.ok(defaults.includes('"' + id + '"'), id);
});

test("suspended playback is not queued and a later resumed PTT press works", async () => {
    const f = fixture(); await f.engine.preload();
    f.ctx.state = "suspended";
    let finish;
    f.ctx.resume = () => new Promise(resolve => { finish = () => { f.ctx.state = "running"; resolve(); }; });
    assert.equal(f.engine.play("ptt_on"), false);
    assert.equal(f.sources.length, 0);
    await Promise.resolve();
    finish(); await Promise.resolve();
    assert.equal(f.sources.length, 0);
    assert.equal(f.engine.play("ptt_off"), true);
    await f.engine.dispose();
});

test("dispose during decoding cannot repopulate buffers", async () => {
    let finish;
    const data = new Promise(resolve => { finish = resolve; });
    const f = fixture({ load: () => data });
    const loading = f.engine.preload();
    await f.engine.dispose();
    finish(new ArrayBuffer(8)); await loading;
    assert.equal(f.engine.buffers.size, 0);
    assert.equal(f.engine.play("ptt_on"), false);
});

test("rapid replacement reserves fading slots without stacking live sources", async () => {
    const f = fixture(); await f.engine.preload();
    f.ctx.createBufferSource = () => {
        const source = { connect(n) { return n; }, disconnect() {}, start(at) { this.at = at; }, stop(at) { this.until = at; } };
        return source;
    };
    for (const name of ["mention", "dm", "poke", "announcement"]) f.engine.play(name);
    for (let i = 0; i < 1000; i++) f.engine.play("connection_lost", { preview: true });
    assert.equal(f.engine.active.size, 4);
    assert.equal(f.engine.retiring.size, 1);
    const entry = [...f.engine.active].find(e => e.family === "connection_lost");
    assert.equal(entry.startAt, .003);
    assert.ok([...f.engine.retiring].every(e => e.stopAt <= entry.startAt));
    const completed = [...f.engine.retiring][0];
    f.ctx.currentTime = .01;
    f.engine.play("ptt_on");
    assert.equal(f.engine.retiring.has(completed), false, "reclaim fades while ended events wait for the main thread");
    await f.engine.dispose();
    assert.equal(f.engine.retiring.size, 0);
});

test("resume failures are deduplicated and malformed JSON volume is harmless", async () => {
    let attempts = 0;
    const f = fixture(); f.ctx.state = "suspended";
    f.ctx.resume = async () => { attempts++; throw Error("autoplay"); };
    await Promise.all(Array.from({ length: 100 }, () => f.engine.resume()));
    assert.equal(attempts, 1);
    assert.equal(f.engine.warnings.size, 1);
    for (const input of [false, [], {}, { valueOf: null }]) assert.equal(soundVolume(input), 1);
    await f.engine.dispose();
});

test("effects switch preserves master silence and does not silence speech", async () => {
    const f = fixture({ definitions: { ...SOUND_DEFINITIONS, speech_en_banned: { category: "Speech", priority: 7, cooldown: 0 } } });
    await f.engine.preload();
    f.state.settings.effects_enabled = false;
    assert.equal(f.engine.play("ban"), false);
    assert.equal(f.engine.play("speech_en_banned", { volume: 80 }), true);
    f.state.settings.play_sounds = false;
    assert.equal(f.engine.play("speech_en_banned"), false);
});

test("preload accepts a subset, and retiring a source resolves completion exactly once", async () => {
    const f = fixture(); await f.engine.preload(["ptt_on"]);
    assert.deepEqual([...f.engine.buffers.keys()], ["ptt_on"]);
    let ended = 0;
    f.engine.play("ptt_on", { onEnded: () => ended++ });
    const entry = [...f.engine.active][0];
    f.engine.release(entry);
    assert.equal(ended, 1);
    f.engine.release(entry);
    assert.equal(ended, 1);
});

test("failed asset loads can retry while concurrent attempts share one load", async () => {
    let attempts = 0;
    const f = fixture({ load: async () => { if (++attempts === 1) throw Error("temporary failure"); return new ArrayBuffer(8); } });
    await f.engine.preload(["dm"]);
    assert.equal(f.engine.play("dm"), false);
    await Promise.all([f.engine.preload(["dm"]), f.engine.preload(["dm"])]);
    assert.equal(attempts, 2);
    assert.equal(f.engine.play("dm"), true);
    await f.engine.preload(["dm"]);
    assert.equal(attempts, 2);
});

test("optional conversation ducking lowers routine effects but preserves critical alerts", async () => {
    const f = fixture(); await f.engine.preload();
    Object.assign(f.state, { myChannelID: 7, clients: [{ channel_id: 7, is_speaking: true }] });
    f.state.settings.duck_effects_while_speaking = true;
    f.engine.play("dm");
    assert.equal([...f.engine.active][0].volume, .35);
    f.engine.play("ban");
    assert.equal([...f.engine.active].find(e => e.family === "ban").volume, 1);
    f.state.clients[0].is_speaking = false;
    f.engine.updateDucking();
    assert.equal([...f.engine.active].find(e => e.family === "dm").volume, 1);
    f.tick(); f.state.clients[0] = { channel_id: 8, is_speaking: true };
    f.engine.play("dm");
    assert.equal([...f.engine.active].find(e => e.family === "dm").volume, 1);
    f.state.clients[0].channel_id = 7;
    f.state.settings.duck_effects_while_speaking = false;
    f.engine.updateDucking();
    assert.equal([...f.engine.active].find(e => e.family === "dm").volume, 1);
});

test("audio blocking reasons explain policy, volume and output failures", async () => {
    const f = fixture(); await f.engine.preload();
    assert.equal(f.engine.blockReason("dm"), "");
    f.state.settings.play_sounds = false;
    assert.equal(f.engine.blockReason("dm"), "master_muted");
    assert.equal(f.engine.blockReason("dm", { preview: true }), "");
    f.state.settings.play_sounds = true; f.dnd(true);
    assert.equal(f.engine.blockReason("dm"), "dnd");
    f.dnd(false); f.state.settings.event_sounds.dm = false;
    assert.equal(f.engine.blockReason("dm"), "event_disabled");
    delete f.state.settings.event_sounds.dm; f.state.settings.sound_volume = 0;
    assert.equal(f.engine.blockReason("dm"), "volume_zero");
    f.state.settings.sound_volume = 100;
    f.ctx.setSinkId = async () => { throw Error("no output"); };
    await f.engine.setOutput("missing");
    assert.equal(f.engine.blockReason("dm"), "output_unavailable");
});

test("a device change cannot leak a cue to the previous output while routing is pending", async () => {
    const f = fixture(); await f.engine.preload();
    let routed;
    f.ctx.setSinkId = () => new Promise(resolve => { routed = resolve; });
    f.state.settings.playback_device_id = "headset";
    assert.equal(f.engine.play("ban"), false);
    await Promise.resolve();
    routed(); await f.engine.output;
    assert.equal(f.engine.play("ban"), true);
});

for (const selection of ["same sink", "A to B to A"]) test(`overlapping ${selection} output requests wait for the newest native route`, async () => {
    const f = fixture(); await f.engine.preload(["dm"]);
    const first = Promise.withResolvers(), latest = Promise.withResolvers();
    const firstStarted = Promise.withResolvers(), latestStarted = Promise.withResolvers();
    const routes = [];
    f.ctx.setSinkId = id => {
        routes.push(id);
        if (routes.length === 1) { firstStarted.resolve(); return first.promise; }
        latestStarted.resolve(); return latest.promise;
    };
    f.state.settings.playback_device_id = "A";
    const original = f.engine.setOutput("A");
    await firstStarted.promise;
    if (selection === "A to B to A") void f.engine.setOutput("B");
    const replacement = f.engine.setOutput("A", { retry: true });
    first.resolve();
    await latestStarted.promise;
    assert.deepEqual(routes, ["A", "A"], "obsolete queued selections are not applied");
    assert.equal(f.engine.outputState, "routing", "an old success cannot publish readiness for a pending route");
    assert.equal(f.engine.outputReady, false);
    assert.equal(f.engine.play("dm"), false);
    latest.resolve(); await Promise.all([original, replacement]);
    assert.equal(f.engine.outputState, "ready");
    assert.equal(f.sources.length, 0, "a blocked notification is not replayed");
    assert.equal(f.engine.play("dm"), true);
    await f.engine.dispose();
});

test("an obsolete selected and fallback failure cannot replace the newest routing status", async () => {
    const f = fixture(); await f.engine.preload(["dm"]);
    const first = Promise.withResolvers(), fallback = Promise.withResolvers(), latest = Promise.withResolvers();
    const firstStarted = Promise.withResolvers(), fallbackStarted = Promise.withResolvers(), latestStarted = Promise.withResolvers();
    const routes = [];
    f.ctx.setSinkId = id => {
        routes.push(id);
        if (routes.length === 1) { firstStarted.resolve(); return first.promise; }
        if (routes.length === 2) { fallbackStarted.resolve(); return fallback.promise; }
        latestStarted.resolve(); return latest.promise;
    };
    f.state.settings.playback_device_id = "A";
    const original = f.engine.setOutput("A");
    await firstStarted.promise;
    first.reject(Error("selected device unavailable"));
    await fallbackStarted.promise;
    const replacement = f.engine.setOutput("A", { retry: true });
    fallback.reject(Error("fallback unavailable"));
    await latestStarted.promise;
    assert.deepEqual(routes, ["A", "", "A"]);
    assert.equal(f.engine.outputState, "routing", "an old failure cannot mark the newest request unavailable");
    assert.equal(f.engine.outputReady, false);
    latest.resolve(); await Promise.all([original, replacement]);
    assert.equal(f.engine.outputState, "ready");
    assert.equal(f.engine.play("dm"), true);
    await f.engine.dispose();
});

test("failure of both selected and fallback outputs remains silent", async () => {
    const f = fixture(); await f.engine.preload();
    f.ctx.setSinkId = async () => { throw Error("device lost"); };
    f.state.settings.playback_device_id = "removed-headset";
    await f.engine.setOutput("removed-headset");
    assert.equal(f.engine.play("ban"), false);
    assert.equal(f.sources.length, 0);
});

test("an explicit output retry recovers a device without requiring a selection change", async () => {
    const f = fixture(); await f.engine.preload();
    f.state.settings.playback_device_id = "headset";
    f.ctx.setSinkId = async () => { throw Error("temporarily unavailable"); };
    await f.engine.setOutput("headset");
    assert.equal(f.engine.outputState, "unavailable");
    f.ctx.setSinkId = async id => { f.ctx.sinkId = id; };
    await f.engine.setOutput("headset", { retry: true });
    assert.equal(f.engine.outputState, "ready");
    assert.equal(f.ctx.sinkId, "headset");
    assert.equal(f.engine.play("dm"), true);
});

for (const fallbackWorks of [false, true]) test(`live notifications recover a failed selected output (fallback=${fallbackWorks}) without replaying old cues`, async () => {
    const f = fixture();
    f.state.settings.playback_device_id = "headset";
    const routes = [];
    let available = false;
    f.ctx.setSinkId = async id => {
        routes.push(id);
        if (!available && (id || !fallbackWorks)) throw Error("temporarily unavailable");
        f.ctx.sinkId = id;
    };
    await f.engine.preload(["dm"]);
    assert.equal(f.engine.outputState, fallbackWorks ? "fallback" : "unavailable");
    for (let i = 0; i < 20; i++) await f.engine.setOutput("headset");
    assert.deepEqual(routes, ["headset", ""], "failed routes do not spin on every event");
    available = true; f.tick(2000);
    assert.equal(f.engine.play("dm"), fallbackWorks, "only an already-working fallback plays during recovery");
    await Promise.all(Array.from({ length: 20 }, () => f.engine.setOutput("headset")));
    assert.equal(f.engine.outputState, "ready");
    assert.deepEqual(routes, ["headset", "", "headset"]);
    assert.equal(f.sources.length, fallbackWorks ? 1 : 0, "recovery must not replay old notifications");
    f.tick();
    assert.equal(f.engine.play("dm"), true);
    f.tick(2000); await f.engine.setOutput("headset");
    assert.equal(routes.length, 3, "healthy output remains cached");
    await f.engine.dispose();
});

test("a missing headset keeps notifications audible on fallback across retries", async () => {
    const f = fixture();
    f.state.settings.playback_device_id = "missing-headset";
    f.ctx.setSinkId = async id => { if (id) throw Error("device removed"); };
    await f.engine.preload(["dm"]);
    for (let i = 0; i < 3; i++) {
        f.tick(3000);
        assert.equal(f.engine.play("dm"), true);
        await f.engine.output;
        assert.equal(f.engine.outputState, "fallback");
        assert.equal(f.engine.outputReady, true);
    }
    await f.engine.dispose();
});

for (const flag of ["muted", "deafened"]) {
    test(`${flag} suppresses every live effect except poke and drops active audio`, async () => {
        const f = fixture(); await f.engine.preload();
        assert.equal(f.engine.play("dm"), true);
        f.state[flag] = true;
        f.engine.reconcile();
        assert.equal(f.engine.active.size, 0);
        for (const event of SOUND_EVENTS) assert.equal(f.engine.allowed(event), event === "poke", event);
        assert.equal(f.engine.play("poke"), true);
        f.state.settings.play_sounds = false;
        assert.equal(f.engine.allowed("poke"), false, "poke must still respect explicit sound preferences");
        f.state.settings.play_sounds = true; f.state[flag] = false;
        assert.equal(f.engine.allowed("dm"), true);
        await f.engine.dispose();
    });
}
