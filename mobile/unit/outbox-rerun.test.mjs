// A flush asked for while one runs sends what was queued meanwhile.
import test from "node:test";
import assert from "node:assert/strict";
import { installFakeIndexedDB } from "./fake-idb.mjs";
installFakeIndexedDB();
const { enqueue, flush, pending } = await import("../src/core/outbox.js");
const { openDB, run, Stores, putSealed } = await import("../src/core/db.js");
await putSealed(Stores.device, "warmup", { ok: true });
const raw = async (store, op) => { const db = await openDB(); try { return await run(db, store, "readwrite", op); } finally { db.close(); } };
await raw(Stores.device, s => s.put({ generation: 1, active: true }, "identity-fence"));

test("an entry queued while a flush runs is sent by the same flush call", async () => {
    await raw(Stores.outbox, s => s.clear());
    await enqueue({ kind: "channel", scope: 1 }, "first", { id: "op-1" });
    const sent = [];
    let release, entered;
    const started = new Promise(r => { entered = r; });
    const session = { conn: { open: true }, showQueued() {}, async send(scope, text) { sent.push(text); if (text === "first") { entered(); await new Promise(r => { release = r; }); } } };
    const first = flush(session, null, null);
    await started;
    await enqueue({ kind: "channel", scope: 2 }, "second", { id: "op-2" });
    assert.equal(flush(session, null, null), first, "one running flush per session");
    release();
    assert.equal(await first, 2);
    assert.deepEqual(sent, ["first", "second"]);
    assert.deepEqual(await pending(), []);
});
