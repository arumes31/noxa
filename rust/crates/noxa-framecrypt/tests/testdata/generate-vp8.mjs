// Writes livekit-vp8-vectors.json with the pinned LiveKit e2ee worker and the
// noXa wrapper: node generate-vp8.mjs <client/frontend/package.json with node_modules>
import { createRequire } from "node:module";
import { writeFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
globalThis.self = globalThis; globalThis.onmessage = null; globalThis.postMessage = () => {};
await import(pathToFileURL(createRequire(process.argv[2]).resolve("livekit-client/e2ee-worker")));
const { installMediaE2EEWorker } = await import("../../../../../shared/media-e2ee-core.js");
const replies = new Map();
installMediaE2EEWorker(globalThis, { reply: m => replies.get(m.seq)?.(m) });
let seq = 0;
const call = (op, data = {}) => new Promise((ok, bad) => {
    const id = ++seq; replies.set(id, m => m.ok ? ok(m.value) : bad(new Error(m.value)));
    globalThis.onmessage({ data: { op, seq: id, ...data } });
});
const hex = b => Buffer.from(b).toString("hex");
const bytes = (n, m) => Uint8Array.from({ length: n }, (_, i) => (i * m + (i >> 3)) & 255);
await call("init");
const seed = 4321; Math.random = () => (seed + 0.5) / 0xffff;
const vectors = [], material = Uint8Array.from({ length: 32 }, (_, i) => i + 1);
let push; const out = [];
const waiting = [];
globalThis.onmessage({ data: { op: "attach", id: "tx:v", operation: "encode", kind: "video",
    readable: new ReadableStream({ start(c) { push = c; } }), writable: new WritableStream({ write(f) { waiting.shift()(f); } }) } });
await call("bind", { id: "tx:v", pid: "self|cam" });
await call("key", { pid: "self|cam", epoch: 7, kid: 5, key: material });
await call("activate", { pid: "self|cam", epoch: 7 });
for (const [index, [size, type]] of [[300, "key"], [120, "delta"], [11, "key"], [4, "delta"], [1500, "delta"]].entries()) {
    const data = bytes(size, 7 + index); data[0] = type === "key" ? data[0] & 0xfe : data[0] | 1;
    const ssrc = 0x0a0b0c0d, ts = 3000 * (index + 1);
    const done = new Promise(r => waiting.push(r));
    push.enqueue({ data: data.slice().buffer, type, timestamp: ts,
        getMetadata: () => ({ synchronizationSource: ssrc, mimeType: "video/VP8", payloadType: 96, rtpTimestamp: ts }) });
    vectors.push({ key: hex(material), kid: 5, ssrc, ts, seed, index, plaintext: hex(data), ciphertext: hex(new Uint8Array((await done).data)) });
}
writeFileSync(new URL("./livekit-vp8-vectors.json", import.meta.url), JSON.stringify({ source: "livekit-client e2ee worker (vp8)", vectors }, null, 1) + "\n");
process.exit(0);
