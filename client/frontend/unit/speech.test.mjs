import assert from "node:assert/strict";
import { test } from "node:test";
import { readFileSync, readdirSync } from "node:fs";
import { createHash } from "node:crypto";
import { moduleSource } from "./module-source.mjs";
import { SpeechQueue, SPEECH_EVENTS, SPEECH_VARIANTS, speechLanguage } from "../src/speech-queue.js";
import { SPEECH_ASSETS } from "../src/speech-catalog.js";
import { SOUND_DEFINITIONS } from "../src/sound-catalog.js";
import { SPOKEN_ACTIONS, EFFECT_EVENTS } from "../src/notification-audio.js";

const NEW_ANNOUNCEMENTS = [
    "connection_connected", "connection_disconnected", "connection_reconnecting", "connection_failed", "server_error",
    "poke", "buddy_online", "channel_watch", "stream_watch_started",
];
const NOTIFICATION_ANNOUNCEMENTS = NEW_ANNOUNCEMENTS.slice(5);
const MESSAGE_EFFECTS = ["mention", "keyword", "dm", "channel_message", "whisper", "announcement"];
const SPOKEN_COOLDOWNS = {
    connection_connected: 100, connection_disconnected: 100, connection_reconnecting: 5000,
    connection_failed: 3000, disconnect_failed: 3000, server_error: 3000,
    poke: 5000, buddy_online: 5000, channel_watch: 10000, stream_watch_started: 3000,
};

function announcementFixture() {
    const f = fixture();
    // Policy tests use fixed asset metadata; the separate real catalog test
    // verifies authoring without masking queue regressions behind missing WAVs.
    f.queue.assets = Object.fromEntries(["en", "de"].map(language => [language,
        Object.fromEntries([...Object.keys(SPEECH_EVENTS), ...NEW_ANNOUNCEMENTS, "disconnect_failed"].map(event =>
            [event, { duration: 1, transcript: event }]))]));
    return f;
}

function fixture() {
    let time = 0, timer;
    const played = [], state = { settings: { spoken_messages: true, speech_volume: 80 }, activeTabID: "one" };
    let dnd = false;
    const engine = { active: new Set(), retire(entry) { this.active.delete(entry); },
        play(id, options) { played.push({ id, options }); this.active.add({ family:id }); return true; } };
    const queue = new SpeechQueue({ engine, assets:SPEECH_ASSETS, getState:()=>state, isDND:()=>dnd, now:()=>time,
        schedule:cb=>{ timer=cb; return 1; }, cancel:()=>{timer=null;} });
    return { queue, engine, state, played, dnd:value=>{dnd=value;}, advance:ms=>{time+=ms;},
        tick:ms=>{time+=ms;const cb=timer;timer=null;cb?.();} };
}

test("announcement language can override the interface without changing fallback behavior", () => {
    assert.equal(speechLanguage({ language: "de", speech_language: "en" }), "en");
    assert.equal(speechLanguage({ language: "en", speech_language: "de" }), "de");
    assert.equal(speechLanguage({ language: "system", speech_language: "interface" }, "de-AT"), "de");
    assert.equal(speechLanguage({ language: "de", speech_language: "invalid" }), "de");
    const f = fixture();
    f.state.settings.language = "de"; f.state.settings.speech_language = "en";
    f.queue.enqueue("banned", { delay: 0 });
    assert.equal(f.played[0].id, "speech_en_banned");
});

test("each fixed speech event has valid English/German PCM and no orphaned clips", () => {
    const metrics = JSON.parse(readFileSync(new URL("../src/assets/speech/metrics.json", import.meta.url)));
    const transcripts = JSON.parse(readFileSync(new URL("../../../tools/speech-lines.json", import.meta.url)));
    for (const language of ["en", "de"]) {
        const variants = Object.keys(SPEECH_VARIANTS).filter(event => Object.hasOwn(transcripts[language], event));
        assert.deepEqual(Object.keys(SPEECH_ASSETS[language]).sort(), [...Object.keys(SPEECH_EVENTS), ...variants].sort());
        const directory = new URL("../src/assets/speech/"+language+"/",import.meta.url);
        assert.equal(readdirSync(directory).filter(f=>f.endsWith(".wav")).length, Object.keys(SPEECH_EVENTS).length + variants.length);
        for (const [event, clip] of Object.entries(SPEECH_ASSETS[language])) {
            const wav = readFileSync(new URL(event+".wav", directory));
            assert.equal(wav.toString("ascii",0,4),"RIFF"); assert.equal(wav.readUInt16LE(22),1);
            assert.ok([22050,24000,48000].includes(wav.readUInt32LE(24)));
            assert.equal(wav.readInt16LE(44),0); assert.equal(wav.readInt16LE(wav.length-2),0);
            assert.ok(clip.duration >= .5 && clip.duration <= 6);
            assert.equal(clip.duration, (wav.length - 44) / 2 / wav.readUInt32LE(24));
            assert.equal(clip.transcript, transcripts[language][event]);
            assert.equal(clip.transcript, metrics[language + "/" + event].text);
            assert.equal(createHash("sha256").update(wav).digest("hex"), metrics[language + "/" + event].sha256);
            assert.ok(wav.subarray(44).some(byte => byte !== 0), "speech cannot be a silent placeholder");
            for (let i=44;i<wav.length;i+=2) assert.ok(Math.abs(wav.readInt16LE(i)/32768)<=.1151);
        }
    }
});

function renderText(text, aliases) {
    // Mirrors tools/generate-supertonic-speech.py: whole words, longest first.
    for (const word of Object.keys(aliases).sort((x, y) => y.length - x.length)) {
        text = text.replace(new RegExp(`(?<![\\p{L}\\p{N}_])${word}(?![\\p{L}\\p{N}_])`, "gu"), aliases[word]);
    }
    return text;
}

test("German announcements use ST13 with the listened-to respellings and keep Channel wording", () => {
    const root = new URL("../../../", import.meta.url);
    const provenance = JSON.parse(readFileSync(new URL("../src/assets/speech/provenance.json", import.meta.url)));
    const voice = JSON.parse(readFileSync(new URL("tools/voices/ST13.json", root)));
    assert.equal(provenance.schema_version, 3);
    assert.equal(provenance.authoring.runtime_generation, false);
    assert.deepEqual(provenance.pronunciation_aliases, {
        en: { noXa: "Noksa" },
        de: { noXa: "Nocksa", Serveraktion: "Sörwaraktion", Server: "Sörwa", Channel: "Tschännel", online: "onlein", Ton: "Tohn", angestupst: "angeschtupst" },
    });
    for (const language of ["en", "de"]) {
        assert.equal(provenance.providers[language].engine, "supertonic");
        assert.equal(provenance.providers[language].sha256, voice.model.archive_sha256);
        assert.equal(provenance.authoring[language].voice, "ST13");
        assert.equal(provenance.authoring[language].definition, "tools/voices/ST13.json");
    }
    assert.equal(voice.id, "ST13");
    assert.deepEqual(voice.blend, { M5: 1.25, M1: -0.25 });
    assert.equal(SPEECH_ASSETS.de.user_join.transcript, "Benutzer ist dem Channel beigetreten.");
    for (const clip of Object.values(SPEECH_ASSETS.de)) assert.doesNotMatch(clip.transcript, /kanal|Tschännel|Sörwa|onlein|Nocksa|Tohn|angeschtupst/i);
    const metrics = JSON.parse(readFileSync(new URL("../src/assets/speech/metrics.json", import.meta.url)));
    assert.equal(metrics["de/user_join"].renderText, "Benutzer ist dem Tschännel beigetreten.");
    assert.equal(metrics["de/server_error"].renderText, "Die Sörwaraktion ist fehlgeschlagen.");
    assert.equal(metrics["de/buddy_online"].renderText, "Ein beobachteter Kontakt ist onlein.");
    assert.equal(metrics["de/banned"].renderText, "Du wurdest vom Sörwa gebannt.");
    assert.equal(metrics["de/stream_watch_started"].renderText, "Jemand schaut deinem Stream zu.");
    assert.equal(metrics["de/sound_muted"].renderText, "Tohn stummgeschaltet.");
    assert.equal(metrics["de/poke"].renderText, "Du wurdest angeschtupst.");
    const notice = readFileSync(new URL("../public/noxa-audio-licenses.txt", import.meta.url), "utf8");
    assert.match(notice, /ST13/);
    assert.match(notice, /Supertonic 3/);
    assert.match(notice, /OpenRAIL-M/);
    assert.match(notice, /sherpa-onnx v1\.13\.8, Apache-2\.0/);
    assert.match(notice, /MIT License/);
});

test("every announcement in both languages is a reviewed recording of its respelled text in its voice", () => {
    const provenance = JSON.parse(readFileSync(new URL("../src/assets/speech/provenance.json", import.meta.url)));
    const metrics = JSON.parse(readFileSync(new URL("../src/assets/speech/metrics.json", import.meta.url)));
    const review = JSON.parse(readFileSync(new URL("../src/assets/speech/st13-content-review.json", import.meta.url)));
    const keys = ["en", "de"].flatMap(language => Object.keys(SPEECH_ASSETS[language]).map(event => `${language}/${event}`));
    assert.deepEqual(Object.keys(review).sort(), keys.sort());
    assert.deepEqual(Object.keys(metrics).sort(), keys.sort());
    for (const key of keys) {
        const [language, event] = key.split("/");
        const clip = SPEECH_ASSETS[language][event], metric = metrics[key];
        const chosen = provenance.authoring[language].clip_voices?.[event];
        assert.equal(metric.voice, chosen?.voice ?? "ST13", key);
        if (chosen) assert.equal(JSON.parse(readFileSync(new URL("../../../" + chosen.definition, import.meta.url))).id, chosen.voice, key);
        assert.equal(metric.modelSha256, provenance.providers[language].sha256, key);
        assert.equal(metric.sampleRate, 24000, key);
        assert.equal(metric.renderText, renderText(clip.transcript, provenance.pronunciation_aliases[language]), key);
        assert.equal(review[key].sha256, metric.sha256, key);
        assert.equal(review[key].expected, clip.transcript, key);
        // A listening approval is reserved for clips where Whisper only mishears a name.
        assert.ok(["accepted-automatic-content-review", "accepted-user-listening-review"].includes(review[key].reviewStatus), key);
        if (review[key].reviewStatus === "accepted-user-listening-review") assert.match(review[key].note, /selected this exact recording after listening/, key);
    }
    assert.deepEqual(Object.keys(provenance.authoring.de.clip_voices).filter(event => !event.match(/_v\d{2}$/)), ["client_updating"]);
    assert.deepEqual(Object.keys(provenance.authoring.en.clip_voices).filter(event => !event.match(/_v\d{2}$/)), ["client_updating"]);
    for (const language of ["en", "de"]) {
        assert.equal(metrics[`${language}/client_updating`].voice, "TROLL1");
        assert.equal(metrics[`${language}/client_updating`].postprocess.kind, "cave-troll");
    }
});

test("closing picks one of twenty distinct goodbye recordings at random in both languages", async () => {
    const { closingClip } = await import("../src/sounds.js");
    const { CLOSING_SPEECH_CLIPS, SPEECH_VARIANTS } = await import("../src/speech-queue.js");
    assert.equal(CLOSING_SPEECH_CLIPS.length, 20);
    for (const clip of CLOSING_SPEECH_CLIPS.slice(1)) assert.equal(SPEECH_VARIANTS[clip], "client_closing", clip);
    for (const language of ["en", "de"]) {
        const assets = CLOSING_SPEECH_CLIPS.map(clip => SPEECH_ASSETS[language][clip]);
        assert.ok(assets.every(Boolean), `${language}: every goodbye recorded`);
        assert.equal(new Set(assets.map(clip => clip.transcript)).size, 20, `${language}: distinct goodbyes`);
        assert.equal(SPEECH_ASSETS[language].client_closing_night, undefined);
        assert.equal(closingClip(language, () => 0), "client_closing");
        assert.equal(closingClip(language, () => 0.999999), "client_closing_v19");
        assert.equal(closingClip(language, () => 1), "client_closing_v19", "out-of-range random stays in bounds");
        assert.equal(closingClip(language, () => Number.NaN), "client_closing");
        const picked = new Set(Array.from({ length: 20 }, (_, i) => closingClip(language, () => (i + 0.5) / 20)));
        assert.equal(picked.size, 20, `${language}: every goodbye reachable`);
    }
});

test("preview never interrupts a live critical announcement", () => {
    const f = fixture();
    f.queue.enqueue("banned", { delay: 0 });
    assert.equal(f.queue.enqueue("test", { preview: true, delay: 0 }), false);
    assert.equal(f.queue.current.event, "banned");
});

test("channel announcements use the selected cue, repeat after a short cooldown and yield to critical speech", () => {
    const f = fixture();
    f.state.settings.event_sounds = { user_join: false, user_move_in: true };
    assert.equal(f.queue.enqueue("user_join", { withEffect: true, effect: "user_move_in" }), true);
    assert.equal(f.played.length, 0);
    f.tick(150);
    assert.deepEqual(f.played.map(item => item.id), ["speech_en_user_join"]);
    f.played[0].options.onEnded(); f.tick(1000);
    assert.equal(f.queue.enqueue("user_join", { effect: "user_move_in", delay: 0 }), true);
    assert.equal(f.played.at(-1).id, "speech_en_user_join");
    f.queue.enqueue("banned", { delay: 0 });
    assert.equal(f.queue.current.event, "banned");
    assert.equal(f.queue.enqueue("user_leave", { delay: 0 }), false);
});

test("leaving voice and reconnecting speak in both languages and respect category preferences", () => {
    for (const event of ["channel_leave", "connection_reconnected"]) {
        for (const language of ["en", "de"]) {
            const f = fixture();
            f.state.settings.speech_language = language;
            assert.equal(f.queue.enqueue(event, { delay: 0 }), true);
            assert.equal(f.played[0].id, `speech_${language}_${event}`);
            f.queue.clear();
            f.state.settings[`speech_${SPEECH_EVENTS[event].category}`] = false;
            assert.equal(f.queue.allowed(event, f.state.settings, false), false);
        }
    }
});

test("channel announcement preferences and notification matrix suppress speech", () => {
    const f = fixture();
    assert.equal(f.queue.allowed("user_join", f.state.settings, false), true);
    f.state.settings.speech_events = { user_join: false };
    assert.equal(f.queue.allowed("user_join", f.state.settings, false), false);
    assert.equal(f.queue.allowed("user_leave", f.state.settings, false), true);
    f.state.settings.notify_matrix = { join_leave: { sound: false } };
    assert.equal(f.queue.allowed("user_leave", f.state.settings, false), false);
    delete f.state.settings.notify_matrix;
    f.state.settings.event_sounds = { user_move_out: false };
    assert.equal(f.queue.allowed("user_leave", f.state.settings, false, "user_move_out"), false);
    assert.equal(f.queue.allowed("user_moved_out", f.state.settings, false), false);
    delete f.state.settings.event_sounds;
    assert.equal(f.queue.allowed("user_moved_out", f.state.settings, false), true);
    f.state.settings.notify_matrix = { join_leave: { sound: false } };
    assert.equal(f.queue.allowed("user_moved_out", f.state.settings, false), false);
});

test("channel joins, forced moves and kicks have separate recordings and preferences", () => {
    for (const event of ["channel_join", "user_kicked", "user_kicked_channel", "moved_by_admin", "user_moved_out", "user_disconnected", "user_moved"]) {
        const f = fixture();
        assert.equal(f.queue.enqueue(event, { delay: 0 }), true);
        assert.equal(f.played[0].id, `speech_en_${event}`);
        f.queue.clear();
        f.state.settings.speech_events = { [event]: false };
        assert.equal(f.queue.allowed(event, f.state.settings, false), false);
    }
    const f = fixture();
    f.state.settings.speech_removal = false;
    assert.equal(f.queue.allowed("user_kicked", f.state.settings, false), false);
    assert.equal(f.queue.allowed("user_kicked_channel", f.state.settings, false), false);
    assert.equal(f.queue.allowed("channel_join", f.state.settings, false), true);
});

test("live alerts take precedence over previews both during the effect gap and during speech", () => {
    const f = fixture();
    f.queue.enqueue("kicked");
    assert.equal(f.queue.enqueue("banned", { preview: true, delay: 0 }), false);
    f.queue.clear();
    f.queue.enqueue("banned", { preview: true, delay: 0 });
    f.queue.enqueue("connection_lost", { delay: 0 });
    assert.equal(f.queue.current.event, "connection_lost");
});

test("speech cooldown suppresses the whole announcement without adding a beep", () => {
    const f = fixture();
    f.queue.enqueue("permission_denied", { delay: 0 });
    f.played[0].options.onEnded();
    f.tick(1000);
    assert.equal(f.queue.enqueue("permission_denied", { withEffect: true }), false);
    assert.deepEqual(f.played.map(item => item.id), ["speech_en_permission_denied"]);
    assert.equal(f.queue.pending.length, 0);
});

test("speech respects master, speech, event, matrix, DND and replay gates", () => {
    const f=fixture();
    for (const field of ["play_sounds", "spoken_messages", "speech_admin"]) {
        f.state.settings[field]=false; assert.equal(f.queue.enqueue("banned"),false); delete f.state.settings[field];
    }
    f.dnd(true); assert.equal(f.queue.enqueue("test",{preview:true}),false);f.dnd(false);
    f.state.replayingTabID="old";assert.equal(f.queue.enqueue("banned"),false);delete f.state.replayingTabID;
    f.state.settings.event_sounds={ban:false};assert.equal(f.queue.enqueue("banned"),false);delete f.state.settings.event_sounds;
    f.state.settings.speech_events={banned:false};assert.equal(f.queue.enqueue("banned"),false);delete f.state.settings.speech_events;
    f.state.settings.notify_matrix={kick:{sound:false}};assert.equal(f.queue.enqueue("banned"),false);
});

test("terminal speech supersedes obsolete messages, deduplicates, and uses fixed German assets", () => {
    const f=fixture();f.state.settings.language="de";
    f.queue.enqueue("connection_lost");f.queue.enqueue("reconnect_failed");f.queue.enqueue("banned");
    assert.equal(f.queue.pending.length,1);assert.equal(f.queue.enqueue("banned"),false);
    f.tick(400);assert.equal(f.played[0].id,"speech_de_banned");assert.equal(f.played[0].options.volume,80);
    assert.equal(f.queue.enqueue("permission_denied"),false);
    f.played[0].options.onEnded();assert.equal(f.queue.current,null);assert.equal(f.queue.pending.length,0);
    assert.equal(speechLanguage({language:"system"},"de-AT"),"de");assert.equal(speechLanguage({language:"fr"}),"en");
});

test("speech cancellation prevents stale playback and late ended callbacks cannot clear a successor", () => {
    const f=fixture();f.queue.enqueue("connection_lost",{delay:0});const old=f.played[0];
    f.queue.enqueue("banned",{delay:0});old.options.onEnded();assert.equal(f.queue.current.event,"banned");
    f.queue.clear();assert.equal(f.queue.current,null);assert.equal(f.queue.pending.length,0);
    f.tick(15000);f.queue.enqueue("connection_lost");f.queue.clear("connection");f.tick(500);assert.equal(f.played.length,2);
    f.queue.engine.play=()=>false;f.queue.enqueue("test",{preview:true,delay:0});assert.equal(f.queue.current,null);
    assert.equal(f.queue.enqueue("a dynamic reason or username"),false);
});

test("production frontend cannot reintroduce oscillator or speech synthesis", () => {
    const root=new URL("../src/",import.meta.url);
    for (const file of readdirSync(root).filter(f=>/\.[cm]?js$/.test(f))) {
        const source=readFileSync(new URL(file,root),"utf8");
        assert.doesNotMatch(source,/createOscillator|speechSynthesis|SpeechSynthesisUtterance|from\s+["'][^"']*(?:piper|generate-speech)/,file);
    }
});

test("distinct sessions do not share critical cooldowns and stale generations are discarded", () => {
    const f = fixture();
    f.state.serverGeneration = 1;
    assert.equal(f.queue.enqueue("banned"), true);
    f.state.activeTabID = "two";
    assert.equal(f.queue.enqueue("banned"), true);
    f.tick(200);
    assert.equal(f.played.length, 1);
    f.played[0].options.onEnded();
    f.state.serverGeneration++;
    assert.equal(f.queue.enqueue("banned"), true);
    f.queue.clear();
    f.queue.enqueue("connection_lost");
    f.state.serverGeneration++;
    f.tick(200);
    assert.equal(f.played.length, 1);
});

test("spoken alerts replace effects even when both sound categories are enabled", () => {
    const f = fixture();
    f.engine.definitions = { ban: { duration: .22 } };
    assert.equal(f.queue.enqueue("banned", { withEffect: true }), true);
    f.tick(149); assert.equal(f.played.length, 0);
    f.tick(1); assert.deepEqual(f.played.map(item => item.id), ["speech_en_banned"]);
    f.queue.clear();
    f.state.activeTabID = "two";
    f.state.settings.effects_enabled = false;
    f.engine.play = (id, options) => {
        if (id === "ban") return false;
        f.played.push({ id, options }); return true;
    };
    f.queue.enqueue("banned", { withEffect: true });
    f.tick(150);
    assert.equal(f.played.at(-1).id, "speech_en_banned");
});

test("explicit speech choices override retired effect toggles without bypassing the matrix", () => {
    const f = fixture();
    f.state.settings.event_sounds = { own_channel_join: false, user_join: false };
    assert.equal(f.queue.allowed("channel_join", f.state.settings, false), false);
    f.state.settings.speech_events = { channel_join: true, user_join: true };
    assert.equal(f.queue.allowed("channel_join", f.state.settings, false), true);
    assert.equal(f.queue.allowed("user_join", f.state.settings, false), true);
    f.state.settings.notify_matrix = { join_leave: { sound: false } };
    assert.equal(f.queue.allowed("user_join", f.state.settings, false), false);
});

test("mute and deafen announcements follow the latest state without stale or duplicate effects", () => {
    for (const [muted, unmuted] of [["microphone_muted", "microphone_unmuted"], ["sound_muted", "sound_unmuted"]]) {
        const f = fixture();
        assert.equal(f.queue.enqueue(muted, { delay: 0 }), true);
        const ended = f.played[0].options.onEnded;
        assert.equal(f.queue.enqueue(unmuted, { delay: 0 }), true);
        assert.equal(f.queue.current.event, unmuted);
        ended();
        assert.equal(f.queue.current.event, unmuted);
        assert.deepEqual(f.played.map(item => item.id), [`speech_en_${muted}`, `speech_en_${unmuted}`]);
        f.queue.clear();
        assert.equal(f.queue.enqueue(muted), true);
        assert.equal(f.queue.enqueue(unmuted), true);
        f.tick(150);
        assert.equal(f.queue.current.event, unmuted);
        assert.equal(f.queue.pending.length, 0);
    }
});

test("every spoken action stays silent when disabled or unavailable, without an effect fallback", () => {
    for (const event of Object.keys(SPEECH_EVENTS)) for (const language of ["en", "de"]) {
    for (const settings of [{ spoken_messages: false }, { speech_volume: 0 }, { speech_events: { [event]: false } }]) {
        const f = fixture();
        Object.assign(f.state.settings, settings, { speech_language: language });
        assert.equal(f.queue.enqueue(event, { withEffect: true }), false, event);
        f.tick(1000);
        assert.deepEqual(f.played, [], event);
    }
    const f = fixture();
    const play = f.engine.play;
    f.engine.play = (id, options) => id.startsWith("speech_") ? false : play.call(f.engine, id, options);
    f.state.settings.speech_language = language;
    f.queue.enqueue(event, { withEffect: true });
    f.tick(150);
    assert.deepEqual(f.played, [], event);
    }
});

test("rare action effects become fixed speech while messages and push-to-talk keep their short effects", () => {
    for (const event of NEW_ANNOUNCEMENTS) {
        assert.equal(SPOKEN_ACTIONS[event], event, event);
        assert.ok(SPEECH_EVENTS[event], event);
        assert.equal(SPEECH_EVENTS[event].priority, SOUND_DEFINITIONS[event].priority, event);
        assert.equal(SPEECH_EVENTS[event].cooldown, SPOKEN_COOLDOWNS[event], event);
    }
    assert.deepEqual(EFFECT_EVENTS.slice().sort(), [...MESSAGE_EFFECTS, "ptt_on", "ptt_off"].sort());
    for (const event of MESSAGE_EFFECTS) {
        assert.equal(SPOKEN_ACTIONS[event], undefined, event);
        assert.equal(SPEECH_EVENTS[event], undefined, event);
        assert.ok(EFFECT_EVENTS.includes(event), event);
    }
    assert.equal(SPEECH_EVENTS.ptt_on, undefined);
    assert.equal(SPEECH_EVENTS.ptt_off, undefined);
    assert.equal(SPEECH_EVENTS.disconnect_failed?.effect, "connection_failed");
    assert.equal(SPEECH_EVENTS.disconnect_failed?.category, "connection");
});

test("new announcements select both languages and preserve independent silence preferences", () => {
    for (const event of [...NEW_ANNOUNCEMENTS, "disconnect_failed"]) for (const language of ["en", "de"]) {
        const f = announcementFixture();
        Object.assign(f.state.settings, { speech_language: language, effects_enabled: false });
        assert.equal(f.queue.enqueue(event, { delay: 0 }), true, event);
        assert.deepEqual(f.played.map(item => item.id), [`speech_${language}_${event}`], event);
        f.queue.clear();
        f.state.settings.event_sounds = { [SPEECH_EVENTS[event].effect]: false };
        assert.equal(f.queue.allowed(event, f.state.settings, false), false, event + " legacy opt-out");
        f.state.settings.event_sounds = {};
        f.state.settings.speech_events = { [event]: false };
        assert.equal(f.queue.allowed(event, f.state.settings, false), false, event + " speech opt-out");
        f.state.settings.speech_events = {};
        if (SPEECH_EVENTS[event].category !== "notification") {
            f.state.settings["speech_" + SPEECH_EVENTS[event].category] = false;
            assert.equal(f.queue.allowed(event, f.state.settings, false), false, event + " category opt-out");
        }
    }
});

test("new notification speech respects its matrix row and stream notices have no invented row", () => {
    for (const event of NOTIFICATION_ANNOUNCEMENTS) {
        const f = announcementFixture();
        if (event === "stream_watch_started") {
            assert.equal(SPEECH_EVENTS[event]?.matrix, undefined);
            f.state.settings.notify_matrix = { stream_watch_started: { sound: false } };
            assert.equal(f.queue.allowed(event, f.state.settings, false), true, event);
        } else {
            assert.equal(SPEECH_EVENTS[event]?.matrix, event);
            f.state.settings.speech_events = { [event]: true };
            f.state.settings.notify_matrix = { [event]: { sound: false } };
            assert.equal(f.queue.enqueue(event, { delay: 0 }), false, event);
            assert.deepEqual(f.played, [], event);
        }
    }
});

test("missing German announcement assets and failed playback stay silent without English or effect fallback", () => {
    for (const event of [...NEW_ANNOUNCEMENTS, "disconnect_failed"]) {
        const f = announcementFixture();
        f.state.settings.speech_language = "de";
        delete f.queue.assets.de[event];
        assert.ok(f.queue.assets.en[event]);
        assert.equal(f.queue.enqueue(event, { delay: 0 }), false, event);
        assert.deepEqual(f.played, [], event);
        f.queue.assets.de[event] = { duration: 1, transcript: event };
        const attempted = [];
        f.queue.engine.play = id => { attempted.push(id); return false; };
        f.queue.enqueue(event, { delay: 0 });
        assert.deepEqual(attempted, [`speech_de_${event}`], event);
        assert.equal(f.queue.current, null, event);
        assert.equal(f.queue.pending.length, 0, event);
    }
});

test("pending notification speech rechecks DND, history and preferences before playback", () => {
    for (const block of [f => f.dnd(true), f => { f.state.replayingTabID = "history"; },
        f => { f.state.settings.play_sounds = false; }, f => { f.state.settings.spoken_messages = false; },
        f => { f.state.settings.speech_events = { poke: false }; },
        f => { f.state.settings.notify_matrix = { poke: { sound: false } }; }]) {
        const f = announcementFixture();
        assert.equal(f.queue.enqueue("poke"), true);
        block(f); f.tick(150);
        assert.deepEqual(f.played, []);
        assert.equal(f.queue.pending.length, 0);
    }
});

test("new routine announcement cooldowns suppress duplicates and expire at their defined boundary", () => {
    for (const event of [...NEW_ANNOUNCEMENTS, "disconnect_failed"].filter(event => event !== "connection_reconnecting")) {
        const f = announcementFixture();
        assert.equal(f.queue.enqueue(event, { delay: 0 }), true, event);
        f.played[0].options.onEnded();
        assert.equal(f.queue.enqueue(event, { delay: 0 }), false, event);
        f.tick(SPOKEN_COOLDOWNS[event] - 1);
        assert.equal(f.queue.enqueue(event, { delay: 0 }), false, event);
        f.tick(1);
        assert.equal(f.queue.enqueue(event, { delay: 0 }), true, event);
        assert.deepEqual(f.played.map(item => item.id), [`speech_en_${event}`, `speech_en_${event}`], event);
    }
});

test("reconnecting is spoken once per outage and a new outage or server scope can announce again", () => {
    const f = announcementFixture();
    assert.equal(f.queue.enqueue("connection_reconnecting", { delay: 0 }), true);
    f.played.at(-1).options.onEnded(); f.tick(11000);
    assert.equal(f.queue.enqueue("connection_reconnecting", { delay: 0 }), false);
    assert.equal(f.queue.enqueue("connection_lost", { delay: 0 }), true);
    f.played.at(-1).options.onEnded();
    assert.equal(f.queue.enqueue("connection_reconnecting", { delay: 0 }), true);
    f.played.at(-1).options.onEnded();
    f.state.activeTabID = "another-server";
    assert.equal(f.queue.enqueue("connection_reconnecting", { delay: 0 }), true);
});

test("connection outcomes discard pending and active reconnecting without stale ended callbacks", () => {
    for (const outcome of ["connection_reconnected", "connection_lost", "connection_failed", "connection_disconnected", "server_shutdown", "reconnect_failed"]) {
        for (const delay of [0, 500]) {
            const f = announcementFixture();
            assert.equal(f.queue.enqueue("connection_reconnecting", { delay }), true, outcome);
            const old = f.played[0];
            assert.equal(f.queue.enqueue(outcome, { delay: 0 }), true, outcome);
            assert.equal(f.queue.current.event, outcome, outcome);
            old?.options.onEnded();
            assert.equal(f.queue.current.event, outcome, outcome);
            f.played.at(-1).options.onEnded(); f.tick(1000);
            assert.equal(f.queue.pending.length, 0, outcome);
            assert.equal(f.played.filter(item => item.id.endsWith("_connection_reconnecting")).length, delay === 0 ? 1 : 0, outcome);
        }
    }
});

test("recovery replaces outdated connection loss while preserving an unrelated ban announcement", () => {
    for (const delay of [0, 500]) {
        const f = announcementFixture();
        assert.equal(f.queue.enqueue("connection_lost", { delay }), true);
        assert.equal(f.queue.enqueue("connection_reconnected", { delay: 0 }), true);
        assert.equal(f.queue.current.event, "connection_reconnected");
        f.played.at(-1).options.onEnded(); f.tick(1000);
        assert.equal(f.queue.current, null);
        assert.equal(f.queue.pending.length, 0);
    }
    const f = announcementFixture();
    f.queue.enqueue("banned", { delay: 0 });
    assert.equal(f.queue.enqueue("connection_reconnected", { delay: 0 }), false);
    assert.equal(f.queue.current.event, "banned");
});

test("a muted recovery still cancels obsolete connection announcements", () => {
    for (const delay of [0, 500]) {
        const f = announcementFixture();
        assert.equal(f.queue.enqueue("connection_lost", { delay }), true);
        f.state.settings.speech_events = { connection_reconnected: false };
        assert.equal(f.queue.enqueue("connection_reconnected", { delay: 0 }), false);
        f.tick(1000);
        assert.equal(f.queue.current, null);
        assert.equal(f.queue.pending.length, 0);
        assert.equal(f.played.filter(item => item.id.endsWith("_connection_reconnected")).length, 0);
    }
});

test("unexpected loss cannot replace a terminal shutdown and previews do not consume a live outage announcement", () => {
    const f = announcementFixture();
    f.queue.enqueue("server_shutdown", { delay: 0 });
    assert.equal(f.queue.enqueue("connection_lost", { delay: 0 }), false);
    assert.equal(f.queue.current.event, "server_shutdown");
    f.queue.clear();
    assert.equal(f.queue.enqueue("connection_reconnecting", { preview: true, delay: 0 }), true);
    f.queue.clear();
    assert.equal(f.queue.enqueue("connection_reconnecting", { delay: 0 }), true);
    assert.equal(f.queue.current.preview, false);
});

test("authoritative recovery invalidates ready loss before any preview cleanup can start it", () => {
    for (const muted of [true, false]) {
        const f = announcementFixture();
        f.queue.enqueue("connection_lost", { delay: 150 });
        // A native recovery event can arrive after the deadline but before the
        // timer callback. Old state must never start during enqueue cleanup.
        f.advance(200);
        f.state.settings.speech_events = { connection_reconnected: !muted };
        assert.equal(f.queue.enqueue("connection_reconnected", { delay: 0 }), !muted);
        assert.deepEqual(f.played.map(item => item.id), muted ? [] : ["speech_en_connection_reconnected"]);
        assert.equal(f.queue.pending.length, 0);
        assert.equal(f.queue.current?.event || null, muted ? null : "connection_reconnected");
    }
});

test("a cooldown-suppressed duplicate loss cannot rearm reconnect speech in the same outage", () => {
    const f = announcementFixture();
    f.queue.enqueue("connection_lost", { delay: 0 }); f.played.at(-1).options.onEnded();
    f.queue.enqueue("connection_reconnecting", { delay: 0 }); f.played.at(-1).options.onEnded();
    f.tick(6000);
    assert.equal(f.queue.enqueue("connection_lost", { delay: 0 }), false);
    assert.equal(f.queue.enqueue("connection_reconnecting", { delay: 0 }), false);
    assert.equal(f.played.filter(item => item.id === "speech_en_connection_reconnecting").length, 1);
});

test("a recovery during its own cooldown still invalidates pending and active loss", () => {
    for (const delay of [0, 150]) {
        const f = announcementFixture();
        f.queue.enqueue("connection_reconnected", { delay: 0 });
        f.played.at(-1).options.onEnded(); f.advance(200);
        assert.equal(f.queue.enqueue("connection_lost", { delay }), true);
        f.advance(200);
        assert.equal(f.queue.enqueue("connection_reconnected", { delay: 0 }), false);
        assert.deepEqual(f.played.map(item => item.id), delay === 0
            ? ["speech_en_connection_reconnected", "speech_en_connection_lost"]
            : ["speech_en_connection_reconnected"]);
        assert.equal(f.queue.current, null);
        assert.equal(f.queue.pending.length, 0);
    }
});

test("a new loss after recovery invalidates recovery even while its recording is cooling down", () => {
    for (const delay of [0, 150]) {
        const f = announcementFixture();
        f.queue.enqueue("connection_lost", { delay: 0 });
        f.played.at(-1).options.onEnded(); f.advance(200);
        assert.equal(f.queue.enqueue("connection_reconnected", { delay }), true);
        f.advance(200);
        // Audio anti-spam still suppresses the repeated loss clip, but the
        // newer loss state makes the intervening recovery obsolete.
        assert.equal(f.queue.enqueue("connection_lost", { delay: 0 }), false);
        assert.equal(f.queue.current, null, `recovery delay ${delay}`);
        assert.equal(f.queue.pending.length, 0, `recovery delay ${delay}`);
    }
});

for (const flag of ["muted", "deafened"]) {
    test(`${flag} silences speech except poke without replaying queued notifications on unmute`, () => {
        const f = fixture();
        f.queue.enqueue("user_join", { delay: 1000 });
        f.state[flag] = true;
        for (const event of Object.keys(SPEECH_EVENTS)) assert.equal(f.queue.allowed(event, f.state.settings, false), (event === "poke" || SPEECH_EVENTS[event].muteException === true), event);
        f.queue.reconcile();
        assert.equal(f.queue.pending.length, 0);
        assert.equal(f.queue.enqueue("poke", { delay: 0 }), true);
        assert.equal(f.played[0].id, "speech_en_poke");
        f.state[flag] = false; f.tick(1000);
        assert.equal(f.played.length, 1);
    });
}


test("mute state confirmations remain audible after the actual state changes while all notification gates remain effective", () => {
    for (const [event, flags] of [["microphone_muted", { muted: true }], ["microphone_unmuted", { deafened: true }],
        ["sound_muted", { muted: true, deafened: true }], ["sound_unmuted", { muted: true }]]) {
        const f = fixture(); Object.assign(f.state, flags);
        assert.equal(f.queue.enqueue(event, { delay: 0 }), true, event);
        assert.equal(f.played[0].id, "speech_en_" + event);
        f.queue.reconcile(); assert.equal(f.queue.current.event, event);
        f.state.settings.play_sounds = false;
        assert.equal(f.queue.allowed(event, f.state.settings, false), false);
        f.state.settings.play_sounds = true; f.state.settings.spoken_messages = false;
        assert.equal(f.queue.allowed(event, f.state.settings, false), false);
        f.state.settings.spoken_messages = true; f.state.settings.speech_events = { [event]: false };
        assert.equal(f.queue.allowed(event, f.state.settings, false), false);
        f.state.settings.speech_events = {}; f.dnd(true);
        assert.equal(f.queue.allowed(event, f.state.settings, false), false);
    }
});


test("rapid full mute replaces an already playing microphone confirmation and late callbacks cannot resurrect it", () => {
    const f = fixture();
    f.queue.enqueue("microphone_unmuted", { delay: 0 });
    const stale = f.played[0].options.onEnded;
    Object.assign(f.state, { muted: true, deafened: true });
    assert.equal(f.queue.enqueue("sound_muted", { delay: 0 }), true);
    assert.equal(f.queue.current.event, "sound_muted"); stale();
    assert.equal(f.queue.current.event, "sound_muted");
    f.queue.reconcile(); assert.equal(f.queue.current.event, "sound_muted");
});

test("a cached spoken name plays before the phrase without Benutzer; otherwise the generic clip plays now", () => {
    const f = fixture(), asked = [];
    let cached = "";
    f.queue.nameClip = request => { asked.push(request); return cached; };
    f.state.settings.speech_language = "de";
    const joshi = { client_id: "c7", nickname: "Joshi" };
    f.queue.enqueue("user_join", { delay: 0, speaker: joshi });
    assert.equal(f.played[0].id, "speech_de_user_join");
    assert.deepEqual(asked, [{ language: "de", speaker: joshi, phrase: "speech_de_user_join_named" }]);
    f.played[0].options.onEnded(); f.advance(2000);
    cached = "speech_name_abc";
    f.queue.enqueue("user_leave", { delay: 0, speaker: joshi });
    assert.equal(f.played[1].id, "speech_name_abc");
    assert.equal(f.queue.current.id, "speech_name_abc");
    f.played[1].options.onEnded();
    assert.equal(f.played[2].id, "speech_de_user_leave_named");
    f.played[2].options.onEnded();
    assert.equal(f.queue.current, null);
    // Announcements about yourself and events without a named phrase stay generic.
    f.queue.enqueue("channel_join", { delay: 0, speaker: joshi });
    assert.equal(f.played[3].id, "speech_de_channel_join");
    assert.equal(asked.length, 2);
});

test("announce names off keeps the generic clip and fetches nothing", () => {
    const f = fixture();
    let asked = 0;
    f.queue.nameClip = () => { asked++; return "speech_name_abc"; };
    f.state.settings.speech_names = false;
    f.queue.enqueue("user_kicked", { delay: 0, speaker: { client_id: "c7", nickname: "Joshi" }, eventKey: "k" });
    assert.match(f.played[0].id, /^speech_en_user_kicked(_v\d\d)?$/);
    assert.equal(asked, 0);
});

const settle = () => new Promise(resolve => setTimeout(resolve, 0));
const nameEngine = () => {
    const engine = { definitions: {}, urls: {}, buffers: new Set(), preloads: [],
        preload: async ids => { engine.preloads.push(ids); for (const id of ids) engine.buffers.add(id); } };
    return engine;
};
// A pacer on a fake clock: tick() runs the next scheduled drain.
async function fakePacer(options = {}) {
    const { createNamePacer } = await import("../src/sounds.js");
    let time = 0, timer = null;
    const pacer = createNamePacer({ now: () => time, schedule: (fn, ms) => { timer = { fn, at: time + ms }; return 1; }, ...options });
    return { pacer, advance: ms => { time += ms; }, tick: () => { const next = timer; timer = null; time = Math.max(time, next.at); next.fn(); return next; },
        get timer() { return timer; } };
}

test("spoken names are fetched once per tab, language and nickname and used only once decoded", async () => {
    globalThis.window ??= {};
    const { spokenNameClip } = await import("../src/sounds.js");
    const requests = [];
    const app = { GetSpokenNameForTab: (...args) => { requests.push(args); return Promise.resolve({ key: "k1", nickname: args[1] === "c7" ? "Joshi" : "Mia", data_base64: "UklGRg==" }); } };
    const engine = nameEngine();
    const request = { language: "de", speaker: { client_id: "c7", nickname: "Joshi" }, phrase: "speech_de_user_join_named" };
    const first = spokenNameClip(request, app, engine), second = spokenNameClip(request, app, engine);
    assert.equal(typeof first.then, "function", "a miss answers with a promise to wait for");
    assert.equal(await first, "speech_name_k1");
    assert.equal(await second, "speech_name_k1");
    assert.equal(requests.length, 1);
    assert.deepEqual(requests[0].slice(1), ["c7", "de"]);
    assert.equal(engine.urls.speech_name_k1, "data:audio/wav;base64,UklGRg==");
    assert.deepEqual(engine.preloads, [["speech_name_k1", "speech_de_user_join_named"]], "decoded once");
    assert.equal(spokenNameClip(request, app, engine), "speech_name_k1", "a decoded clip is used at once");
    const failing = { GetSpokenNameForTab: () => Promise.reject(new Error("gone")) };
    const other = { ...request, speaker: { client_id: "c8", nickname: "Mia" } };
    assert.equal(await spokenNameClip(other, failing, engine), "");
    assert.equal(await spokenNameClip(other, app, engine), "speech_name_k1", "an announcement retries a failed fetch at once");
    assert.equal(requests.length, 2);
});

test("a name still being voiced is asked again; a clip for a renamed session is not cached", async () => {
    globalThis.window ??= {};
    const { spokenNameClip } = await import("../src/sounds.js");
    const engine = nameEngine();
    const replies = [{ nickname: "Ada", pending: true }, { nickname: "Ada", key: "k2", data_base64: "UklGRg==" }];
    const retries = [];
    const app = { GetSpokenNameForTab: () => Promise.resolve(replies.shift()) };
    const request = { language: "de", speaker: { client_id: "c9", nickname: "Ada" }, phrase: "speech_de_user_join_named" };
    assert.equal(await spokenNameClip(request, app, engine, fn => retries.push(fn)), "", "a clip being voiced is not waited for");
    assert.equal(retries.length, 1);
    assert.equal(await spokenNameClip(request, app, engine, fn => retries.push(fn)), "", "no duplicate fetch while pending");
    assert.equal(replies.length, 1);
    retries[0]();
    await settle();
    assert.equal(await spokenNameClip(request, app, engine), "speech_name_k2");
    // Alice was renamed to Bob before the reply: the clip is not filed under Alice.
    const renamed = { GetSpokenNameForTab: () => Promise.resolve({ nickname: "Bob", key: "k3", data_base64: "UklGRg==" }) };
    const alice = { ...request, speaker: { client_id: "c10", nickname: "Alice" } };
    assert.equal(await spokenNameClip(alice, renamed, engine), "");
    assert.equal(engine.urls.speech_name_k3, undefined);
});

test("name requests are paced: a burst, then one per second, highest priority first", async () => {
    const f = await fakePacer({ burst: 3, reserve: 0, maxInFlight: 10 });
    const ran = [];
    const job = (name, priority, extra) => ({ priority, run: () => ran.push(name), ...extra });
    for (const name of ["a", "b", "c"]) f.pacer.add(job(name, 0));
    assert.deepEqual(ran, ["a", "b", "c"], "the burst runs at once");
    const low = f.pacer.add(job("low", 0));
    f.pacer.add(job("mine", 2));
    f.pacer.add(job("gone", 1, { stale: () => true }));
    f.pacer.add(job("voice", 1));
    f.pacer.add(job("live", 3));
    f.pacer.promote(low, 3);
    assert.equal(ran.length, 3);
    await settle();
    assert.equal(f.timer.at, 1000);
    const order = [];
    while (f.timer) {
        const at = f.tick().at;
        await settle();
        if (ran.length > 3 + order.length) order.push([ran.at(-1), at]);
    }
    // The stale job is dropped without spending the token "voice" then uses.
    assert.deepEqual(order, [["live", 1000], ["low", 2000], ["mine", 3000], ["voice", 4000]]);
    assert.equal(f.pacer.size, 0);
});

test("held jobs wait without blocking the queue and run once released", async () => {
    const f = await fakePacer({ burst: 2, reserve: 0 });
    const ran = [];
    let hold = true;
    f.pacer.add({ priority: 1, held: () => hold, run: () => ran.push("held") });
    f.pacer.add({ priority: 0, run: () => ran.push("free") });
    assert.deepEqual(ran, ["free"]);
    await settle();
    assert.equal(f.timer.at, 1000, "held jobs are polled");
    f.tick();
    assert.deepEqual(ran, ["free"]);
    hold = false;
    f.tick();
    assert.deepEqual(ran, ["free", "held"]);
    await settle();
    assert.equal(f.timer, null);
});

test("an announcement takes the next free request slot and reserved tokens ahead of prefetch", async () => {
    const f = await fakePacer({ burst: 10, reserve: 8, maxInFlight: 2 });
    const ran = [], replies = {};
    const job = (name, priority) => ({ priority, run: () => { ran.push(name); return new Promise(resolve => { replies[name] = resolve; }); } });
    f.pacer.add(job("p1", 0));
    f.pacer.add(job("p2", 0));
    f.pacer.add(job("p3", 0));
    f.pacer.add(job("live", 3));
    assert.deepEqual(ran, ["p1", "p2"], "two requests open at most; p3 would dip into the reserve");
    replies.p1();
    await settle();
    assert.deepEqual(ran, ["p1", "p2", "live"]);
    replies.p2(); replies.live();
    await settle();
    assert.deepEqual(ran, ["p1", "p2", "live"], "prefetch leaves the reserve to announcements");
    assert.equal(f.pacer.size, 1);
});

test("prefetch skips cached and in-flight names, ranks my channel first and leaves new-clip budget for announcements", async () => {
    globalThis.window ??= {};
    const { prefetchSpokenNames, spokenNameClip } = await import("../src/sounds.js");
    const f = await fakePacer({ burst: 3, reserve: 1 });
    const asked = [];
    let reply = id => ({ nickname: "Pf" + id, key: "pf" + id, data_base64: "UklGRg==" });
    const app = { GetSpokenNameForTab: (_tab, id) => { asked.push(id); return Promise.resolve(reply(id)); } };
    const engine = nameEngine();
    const settings = { speech_language: "en" };
    const user = id => ({ client_id: id, nickname: "Pf" + id });
    const roster = [[user("other"), 0], [user("mine"), 2], [user("voice"), 1]];
    prefetchSpokenNames(roster, settings, { app, engine, pacer: f.pacer });
    assert.deepEqual(asked, ["mine", "voice"]);
    assert.equal(f.pacer.size, 1);
    prefetchSpokenNames(roster, settings, { app, engine, pacer: f.pacer });
    assert.deepEqual(asked, ["mine", "voice"], "in-flight names are not asked twice");
    await settle();
    assert.deepEqual(engine.preloads, [], "prefetch does not decode");
    prefetchSpokenNames(roster, settings, { app, engine, pacer: f.pacer });
    assert.equal(f.pacer.size, 1, "cached names are not queued again");
    f.tick();
    assert.deepEqual(asked, ["mine", "voice", "other"]);
    await settle();
    // An announcement for a prefetched name decodes it and plays it.
    assert.equal(await spokenNameClip({ language: "en", speaker: user("mine"), phrase: "p" }, app, engine, undefined, f.pacer), "speech_name_pfmine");
    // Unvoiced names: prefetch stops before the last two new clips of the server budget.
    const g = await fakePacer();
    asked.length = 0;
    reply = id => ({ nickname: "Pf" + id, pending: true });
    prefetchSpokenNames(Array.from({ length: 12 }, (_, index) => [user("new" + index), 0]), settings, { app, engine, pacer: g.pacer, schedule: () => {} });
    await settle();
    assert.equal(asked.length, 8, "at most eight first asks that could each start a clip");
    assert.equal(g.pacer.size, 4);
    g.tick();
    assert.equal(asked.length, 8, "spent budget holds prefetch back");
    // An announcement is never held back.
    const live = spokenNameClip({ language: "en", speaker: user("late"), phrase: "p" }, app, engine, () => {}, g.pacer);
    assert.equal(asked.at(-1), "late");
    assert.equal(await live, "");
    g.advance(60000);
    g.tick();
    assert.equal(asked.length, 10, "a refilled clip budget releases the next prefetch");
});

test("a named announcement waits briefly for a clip in flight, keeping order", async () => {
    const f = fixture();
    let deliver;
    const answers = [() => new Promise(resolve => { deliver = resolve; }), () => ""];
    f.queue.nameClip = () => answers.shift()();
    f.queue.enqueue("user_join", { delay: 0, speaker: { client_id: "c7", nickname: "Joshi" } });
    assert.equal(f.played.length, 0, "the item waits in the queue");
    // An equal-priority announcement queues behind it instead of replacing it.
    assert.equal(f.queue.enqueue("user_leave", { delay: 0, speaker: { client_id: "c8", nickname: "Mia" } }), true);
    assert.equal(f.played.length, 0);
    deliver("speech_name_abc");
    await settle();
    assert.equal(f.played[0].id, "speech_name_abc");
    f.played[0].options.onEnded();
    assert.equal(f.played[1].id, "speech_en_user_join_named");
    f.played[1].options.onEnded();
    assert.equal(f.played[2].id, "speech_en_user_leave", "the next announcement follows");
});

test("a clip that never arrives delays the next announcement by NAME_WAIT_MS at most", async () => {
    const { NAME_WAIT_MS } = await import("../src/speech-queue.js");
    const f = fixture();
    const answers = [() => new Promise(() => {}), () => ""];
    f.queue.nameClip = () => answers.shift()();
    f.queue.enqueue("user_join", { delay: 0, speaker: { client_id: "c7", nickname: "Joshi" } });
    f.queue.enqueue("user_leave", { delay: 0, speaker: { client_id: "c8", nickname: "Mia" } });
    f.tick(NAME_WAIT_MS);
    assert.equal(f.played[0].id, "speech_en_user_join");
    f.played[0].options.onEnded();
    assert.equal(f.played[1].id, "speech_en_user_leave");
});

test("a named announcement falls back to the generic clip after the wait or at once on failure", async () => {
    const { NAME_WAIT_MS } = await import("../src/speech-queue.js");
    const f = fixture();
    let deliver;
    f.queue.nameClip = () => new Promise(resolve => { deliver = resolve; });
    const joshi = { client_id: "c7", nickname: "Joshi" };
    f.queue.enqueue("user_join", { delay: 0, speaker: joshi });
    f.tick(NAME_WAIT_MS - 1);
    assert.equal(f.played.length, 0);
    f.tick(1);
    assert.equal(f.played[0].id, "speech_en_user_join", "never later than NAME_WAIT_MS");
    deliver("speech_name_late");
    await settle();
    assert.equal(f.played.length, 1, "a late clip cannot replay the announcement");
    f.played[0].options.onEnded(); f.advance(20000);
    f.queue.nameClip = () => Promise.reject(new Error("gone"));
    f.queue.enqueue("user_leave", { delay: 0, speaker: joshi });
    await settle();
    assert.equal(f.played[1].id, "speech_en_user_leave", "a failed fetch does not wait");
});

test("a queued name is not played after Announce names is turned off", () => {
    const f = fixture();
    f.queue.nameClip = () => "speech_name_abc";
    f.queue.enqueue("user_join", { delay: 150, speaker: { client_id: "c7", nickname: "Joshi" } });
    f.state.settings.speech_names = false;
    f.tick(150);
    assert.equal(f.played[0].id, "speech_en_user_join");
});

test("every join/leave announcement in main.js names its speaker", () => {
    // Role-filtered servers report membership by snapshot; that path once dropped the speaker.
    const source = moduleSource("main");
    const calls = source.split('notify("join_leave"').slice(1).map(rest => rest.slice(0, rest.indexOf("});")));
    assert.ok(calls.length >= 4);
    for (const call of calls) assert.match(call, /speaker:/);
});
