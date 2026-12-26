// Drives the client-media spike: Chromium pages (the real client modules, as
// in internal/webrtc/testdata/browser_e2ee.mjs) and the Rust client in one
// channel of the Go test bridge.
//
//   NOXA_FRONTEND=<repo>/client/frontend node scenario.mjs <bridge URL> <rust binary> <out dir> [h264]
//
// The page setup is not copied: the page templates (common, desktopPage,
// pwaPage) are cut out of browser_e2ee.mjs at run time, so the pages are
// exactly the ones of the Go test. That file is not edited.
import { createRequire } from "node:module";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { readFileSync, writeFileSync, mkdirSync } from "node:fs";
import { spawn, execFileSync } from "node:child_process";
import { createInterface } from "node:readline";

const [bridge, rustBinary, outDir, mode] = process.argv.slice(2);
const h264 = mode === "h264";
if (h264) process.env.NOXA_E2EE_TEST_CODEC = "h264"; // read by the page template
const frontend = process.env.NOXA_FRONTEND;
const repo = resolve(frontend, "../..");
const require = createRequire(join(frontend, "package.json"));
const { chromium } = require("@playwright/test");
const { createServer } = await import(pathToFileURL(require.resolve("vite")).href);
const signals = process.env.SIGNALS || "/tmp/sig";
mkdirSync(outDir, { recursive: true });

const t0 = Date.now();
const log = (...args) => console.log(((Date.now() - t0) / 1000).toFixed(1).padStart(6), ...args);
const sleep = ms => new Promise(r => setTimeout(r, ms));
const api = async (path, body) => (await fetch(bridge + path, { method: body ? "POST" : "GET", body: body ? JSON.stringify(body) : undefined })).json();
async function poll(label, fn, timeout = 40000) {
    const deadline = Date.now() + timeout;
    let last;
    for (;;) {
        try { last = await fn(); if (last?.ok) return last; } catch (error) { last = { error: String(error) }; }
        if (Date.now() > deadline) throw new Error(`${label}: timed out; last ${JSON.stringify(last)?.slice(0, 2000)}`);
        await sleep(300);
    }
}

// --- pages: the setup of browser_e2ee.mjs ---------------------------------
const vite = await createServer({ root: frontend, configFile: join(frontend, "vite.config.js"), logLevel: "error",
    server: { port: 0, host: "127.0.0.1", fs: { allow: [repo] }, proxy: { "/bridge": { target: bridge, rewrite: p => p.replace(/^\/bridge/, "") } } } });
await vite.listen();
const origin = `http://127.0.0.1:${vite.httpServer.address().port}`;
// As in the Go test, plus a file as the fake microphone of every page.
const browser = await chromium.launch({ headless: true, executablePath: process.env.NOXA_BROWSER || undefined,
    args: ["--use-fake-ui-for-media-stream", "--use-fake-device-for-media-stream", "--autoplay-policy=no-user-gesture-required",
        `--use-file-for-fake-audio-capture=${signals}/bursts.wav`] });
const mobileFS = "/@fs/" + repo.replace(/\\/g, "/").replace(/^\//, "") + "/mobile/src/core";
const original = readFileSync(join(repo, "internal/webrtc/testdata/browser_e2ee.mjs"), "utf8");
const templates = original.slice(original.indexOf("// Shared in-page helpers"), original.indexOf("const pages = {};"));
if (!templates.includes("const desktopPage") || !templates.includes("const pwaPage")) throw new Error("browser_e2ee.mjs changed: page templates not found");
const { desktopPage, pwaPage } = new Function("process", "mobileFS", templates + "\nreturn { desktopPage, pwaPage };")(process, mobileFS);

const pages = {};
const pageErrors = [];
async function open(id, kind, transformAPI) {
    const context = await browser.newContext();
    const page = await context.newPage();
    page.on("console", m => { const text = m.text(); if (!/^\[vite\]/.test(text)) log(`[${id}] ${text}`); });
    page.on("pageerror", e => { pageErrors.push(`[${id}] ${e}`); log(`[${id} error] ${e}`); });
    const path = `/__e2ee__/${id}`;
    await page.route(origin + path, route => route.fulfill({ contentType: "text/html", body: kind === "desktop" ? desktopPage(id, transformAPI) : pwaPage(id, transformAPI) }));
    await page.goto(origin + path);
    await page.waitForFunction(() => window.ready === true, null, { timeout: 60000 });
    pages[id] = page;
}
const call = (id, fn, ...args) => pages[id].evaluate(([fn, args]) => window.e2ee[fn](...args), [fn, args]);
const receiver = async (viewer, pid) => (await call(viewer, "report")).receivers[pid];
// The spectrum peak of a decoded remote track in a desktop page (Web Audio).
const spectrumPeaks = (viewer, pid) => pages[viewer].evaluate(async pid => {
    const mid = (await window.e2ee.report()).receivers[pid]?.mid;
    const tr = window.__noxa.state.pc.getTransceivers().find(t => t.mid === mid);
    const ctx = new AudioContext(); await ctx.resume();
    const analyser = ctx.createAnalyser(); analyser.fftSize = 8192; analyser.smoothingTimeConstant = 0;
    ctx.createMediaStreamSource(new MediaStream([tr.receiver.track])).connect(analyser);
    const bins = new Float32Array(analyser.frequencyBinCount), peaks = [];
    for (let i = 0; i < 10; i++) {
        await new Promise(r => setTimeout(r, 300));
        analyser.getFloatFrequencyData(bins);
        let best = 1; for (let k = 1; k < bins.length; k++) if (bins[k] > bins[best]) best = k;
        peaks.push([Math.round(best * ctx.sampleRate / analyser.fftSize), Math.round(bins[best])]);
    }
    const rate = ctx.sampleRate; await ctx.close();
    return { rate, binHz: rate / 8192, peaks };
}, pid);

// --- the Rust client ---------------------------------------------------------
const rust = { marks: {}, lines: [], waiters: [] };
function startRust(id, wav) {
    rust.child = spawn(rustBinary, ["call", bridge, id, wav, outDir], { stdio: ["pipe", "pipe", "inherit"] });
    rust.exit = new Promise(r => rust.child.on("exit", code => { log("rust client exit", code); r(code); }));
    createInterface({ input: rust.child.stdout }).on("line", line => {
        let event; try { event = JSON.parse(line); } catch { log("[R]", line); return; }
        rust.lines.push({ t: (Date.now() - t0) / 1000, ...event });
        if (event.ev === "mark") { rust.marks[event.name] = event.stats; rust.waiters.splice(0).forEach(w => w()); }
        else log("[R]", line.slice(0, 400));
    });
}
async function mark(name) {
    const arrived = new Promise(r => rust.waiters.push(r));
    rust.child.stdin.write(`mark ${name}\n`);
    await arrived;
    return rust.marks[name];
}
const rustStream = async pid => (await mark("probe")).streams[pid];
// What changed between two marks, per stream.
function delta(a, b) {
    const out = {};
    for (const [pid, after] of Object.entries(b.streams)) {
        const before = a.streams[pid] || {};
        const diff = (x = {}, y = {}) => Object.fromEntries(Object.entries(y).filter(([, v]) => typeof v === "number").map(([k, v]) => [k, v - (x[k] || 0)]));
        out[pid] = { packets: after.packets - (before.packets || 0), drops: diff(before.drops, after.drops) };
        if (after.audio) { out[pid].audio = diff(before.audio, after.audio); out[pid].audio.max_depth = after.audio.max_depth; out[pid].wav = [(before.audio?.samples || 0) / 48000, after.audio.samples / 48000]; }
        if (after.video) out[pid].video = diff(before.video, after.video);
    }
    return { sent: b.sent - a.sent, send_nokey: b.send_nokey - a.send_nokey, streams: out };
}
const analyze = (pid, from, to) => JSON.parse(execFileSync(rustBinary, ["analyze", `${outDir}/${pid.replaceAll("|", "_")}.wav`, String(from), String(to)], { encoding: "utf8" }));

const result = { mode: h264 ? "h264" : "vp8", bridge };
const R = "R";
try {
    await open("A", "desktop", "script");
    await open("B", "desktop", "streams");
    log("A api", await call("A", "join"), "B api", await call("B", "join"));
    startRust(R, `${signals}/tone.wav`);
    await poll("rust client joined", async () => ({ ok: rust.lines.some(l => l.ev === "connection" && l.state === "connected") }));

    // Point 2: Chromium decrypts and plays what the Rust client sends.
    for (const viewer of ["A", "B"]) {
        await poll(`${viewer} decrypts R|mic`, async () => { const r = await receiver(viewer, "R|mic"); return { ok: r?.frames >= 50, r }; });
        await call(viewer, "consumeMic", R);
    }
    await sleep(3000);
    result.send = {};
    for (const viewer of ["A", "B"]) {
        const before = await receiver(viewer, "R|mic");
        const peaks = await spectrumPeaks(viewer, "R|mic"); // takes 3 s
        const after = await receiver(viewer, "R|mic");
        result.send[viewer] = { seconds: 3, framesDecrypted: after.frames - before.frames, dropped: after.dropped, codec: after.codec,
            statsSamples: after.samples - before.samples, statsEnergy: after.energy - before.energy,
            pcmSamples: after.pcm.samples - before.pcm.samples, pcmEnergy: after.pcm.energy - before.pcm.energy,
            pcmRmsDbfs: 10 * Math.log10((after.pcm.energy - before.pcm.energy) * peaks.rate / (after.pcm.samples - before.pcm.samples)), peaks };
        log(`point 2: ${viewer} hears R`, JSON.stringify(result.send[viewer]));
    }

    // Point 3: the Rust client decrypts and decodes what Chromium sends.
    await poll("R decodes A|mic", async () => { const s = await rustStream("A|mic"); return { ok: s?.audio?.decoded > 100, s }; });
    const file0 = await mark("file-start");
    await sleep(10000);
    const file1 = await mark("file-end");
    result.receiveFile = delta(file0, file1);
    // A generated tone in place of the fake microphone (no audio processing).
    await call("A", "restartMicSource");
    await sleep(3000);
    const osc0 = await mark("osc-start");
    await sleep(8000);
    const osc1 = await mark("osc-end");
    result.receiveOscillator = delta(osc0, osc1);
    log("point 3 counters", JSON.stringify(result.receiveFile.streams["A|mic"]), JSON.stringify(result.receiveOscillator.streams["A|mic"]));

    // Point 6: video from Chromium.
    if (h264) {
        await call("A", "screen"); // the page prefers H264 for the screen (NOXA_E2EE_TEST_CODEC)
        await api("/watch", { ID: R, Publisher: "A", Slot: "screen" });
        await api("/watch", { ID: "B", Publisher: "A", Slot: "screen" });
        await poll("R decodes A|screen (H264)", async () => { const s = await rustStream("A|screen"); return { ok: s?.video?.decoded >= 130, s }; }, 90000);
    } else {
        await call("A", "camera");
        await call("A", "screen");
        for (const slot of ["cam", "screen"]) { await api("/watch", { ID: R, Publisher: "A", Slot: slot }); await api("/watch", { ID: "B", Publisher: "A", Slot: slot }); }
        await poll("R decodes A|cam (VP8)", async () => { const s = await rustStream("A|cam"); return { ok: s?.video?.decoded >= 130, s }; }, 90000);
        await poll("R decodes A|screen (VP8)", async () => { const s = await rustStream("A|screen"); return { ok: s?.video?.decoded >= 130, s }; }, 90000);
    }
    const video0 = await mark("video-start");
    await sleep(10000);
    const video1 = await mark("video-end");
    result.video = { total: Object.fromEntries(Object.entries(video1.streams).filter(([, s]) => s.video).map(([pid, s]) => [pid, s.video])), tenSeconds: delta(video0, video1),
        browserB: Object.fromEntries(await Promise.all(["A|cam", "A|screen"].map(async pid => [pid, (await receiver("B", pid))?.codec || ""]))) };
    log("point 6", JSON.stringify(result.video.total));

    // Point 4: the bridge's faults, on everything the relay sends.
    const steady0 = await mark("steady-start");
    await sleep(15000);
    const steady1 = await mark("steady-end");
    await api("/loss", { Active: true });
    const loss0 = await mark("loss-start");
    await sleep(20000);
    const loss1 = await mark("loss-end");
    await api("/loss", { Active: false });
    await sleep(2000);
    await api("/reorder", { Active: true });
    const reorder0 = await mark("reorder-start");
    await sleep(20000);
    const reorder1 = await mark("reorder-end");
    const reordered = (await api("/reorder", { Active: false })).reordered;
    result.faults = { steady: delta(steady0, steady1), loss: delta(loss0, loss1), reorder: delta(reorder0, reorder1), reorderedByBridge: reordered };
    log("point 4 loss", JSON.stringify(result.faults.loss.streams["A|mic"]), "reorder", JSON.stringify(result.faults.reorder.streams["A|mic"]), reordered);

    // Point 7: a join and a leave of another client rotate the keys.
    await sleep(2000);
    const epochs = async () => ({ A: await call("A", "epoch"), B: await call("B", "epoch"), R: (await mark("probe")).send_epoch });
    const controls = async () => (await api("/controls")).filter(c => c.from === "dev-R" || c.to === "dev-R");
    const rotation = { before: await epochs() };
    const browserBefore = { A: await receiver("A", "R|mic"), B: await receiver("B", "R|mic") };
    const join0 = await mark("join-start");
    await open("C", "desktop", "streams");
    await call("C", "join");
    await poll("C decrypts R|mic", async () => { const r = await receiver("C", "R|mic"); return { ok: r?.frames >= 100, r }; });
    await poll("R decodes C|mic", async () => { const s = await rustStream("C|mic"); return { ok: s?.audio?.decoded > 100, s }; });
    await poll("everybody moved to a new epoch after the join", async () => { const e = await epochs(); return { ok: e.A > rotation.before.A && e.B > rotation.before.B && e.R > rotation.before.R, e }; });
    await sleep(5000);
    const join1 = await mark("join-end");
    rotation.afterJoin = await epochs();
    rotation.join = delta(join0, join1);
    rotation.toC = (await api("/controls")).filter(c => c.to === "dev-C" && c.from === "dev-R");
    await call("C", "leave");
    await api("/leave", { ID: "C" });
    await poll("everybody moved to a new epoch after the leave", async () => { const e = await epochs(); return { ok: e.A > rotation.afterJoin.A && e.B > rotation.afterJoin.B && e.R > rotation.afterJoin.R, e }; });
    await sleep(6000);
    const leave1 = await mark("leave-end");
    rotation.afterLeave = await epochs();
    rotation.leave = delta(join1, leave1);
    // After the rotations both directions must still flow.
    const flow0 = await mark("flow-start");
    const flowA = await receiver("A", "R|mic");
    await sleep(5000);
    const flow1 = await mark("flow-end");
    const flowA1 = await receiver("A", "R|mic");
    rotation.after = { rust: delta(flow0, flow1), A_framesFromR: flowA1.frames - flowA.frames };
    const browserAfter = { A: await receiver("A", "R|mic"), B: await receiver("B", "R|mic") };
    rotation.browser = Object.fromEntries(["A", "B"].map(id => [id, { frames: browserAfter[id].frames - browserBefore[id].frames,
        dropped: Object.fromEntries(Object.entries(browserAfter[id].dropped).map(([k, v]) => [k, v - (browserBefore[id].dropped[k] || 0)])) }]));
    rotation.lateToC = (await api("/controls")).filter(c => c.to === "dev-C" && c.from === "dev-R" && c.epoch >= rotation.afterLeave.R);
    rotation.controlsWithR = await controls();
    rotation.keyLog = rust.lines.filter(l => ["key", "rekey", "send-epoch", "decrypt-epoch", "control-ignored"].includes(l.ev));
    result.rotation = rotation;
    log("point 7", JSON.stringify({ before: rotation.before, afterJoin: rotation.afterJoin, afterLeave: rotation.afterLeave, browser: rotation.browser, after: rotation.after.A_framesFromR }));

    result.status = { A: await call("A", "status"), B: await call("B", "status") };
    result.tap = await api("/tap");
    result.end = await mark("final");
    rust.child.stdin.write("quit\n");
    await rust.exit;

    // The recordings (written by the Rust client), by their spectrum.
    const seg = (d, pid) => d.streams[pid].wav;
    result.wav = {
        "A|mic file capture": analyze("A|mic", ...seg(result.receiveFile, "A|mic")),
        "B|mic file capture": analyze("B|mic", ...seg(result.receiveFile, "B|mic")),
        "A|mic oscillator 660 Hz": analyze("A|mic", ...seg(result.receiveOscillator, "A|mic")),
        "A|mic steady": analyze("A|mic", ...seg(result.faults.steady, "A|mic")),
        "A|mic under loss": analyze("A|mic", ...seg(result.faults.loss, "A|mic")),
        "A|mic under reordering": analyze("A|mic", ...seg(result.faults.reorder, "A|mic")),
        "A|mic across join": analyze("A|mic", ...seg(rotation.join, "A|mic")),
        "A|mic across leave": analyze("A|mic", ...seg(rotation.leave, "A|mic")),
    };
    for (const [name, a] of Object.entries(result.wav)) log("wav", name, JSON.stringify(a));
    result.pageErrors = pageErrors;
    result.ok = true;
} catch (error) {
    result.ok = false;
    result.error = error?.stack || String(error);
    log("FAILED", result.error);
    try { result.partial = await mark("failed"); } catch { /* the client is gone */ }
    rust.child?.stdin.write("quit\n");
}
result.rustLog = rust.lines.filter(l => l.ev !== "mark");
writeFileSync(join(outDir, "result.json"), JSON.stringify(result, null, 1));
log(result.ok ? "SCENARIO DONE" : "SCENARIO FAILED", "->", join(outDir, "result.json"));
await browser.close().catch(() => {});
await vite.close().catch(() => {});
process.exit(result.ok ? 0 : 1);
