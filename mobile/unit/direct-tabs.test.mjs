// Two tabs hold the same conversations: a history deleted in one stays
// deleted when the other writes, a stored conversation is announced to the
// other tabs, and an archive replay announces each conversation once.
import test from "node:test";
import assert from "node:assert/strict";
import { installFakeIndexedDB } from "./fake-idb.mjs";
installFakeIndexedDB();
// A channel the test delivers by hand: every instance hears the others at once.
const channels = [];
globalThis.BroadcastChannel = class extends EventTarget {
    constructor() { super(); channels.push(this); }
    postMessage(data) { for (const channel of channels) if (channel !== this) channel.dispatchEvent(Object.assign(new Event("message"), { data })); }
};
const { Stores, currentFence, getSealed, putSealed } = await import("../src/core/db.js");
const { generateIdentity } = await import("../src/core/crypto.js");
const { DirectMessages } = await import("../src/core/direct.js");
// The instances of this file share one channel (one page); this is "another tab".
const other = new BroadcastChannel("noxa-dm"), announced = [];
other.addEventListener("message", event => announced.push(event.data));

const session = () => Object.assign(new EventTarget(), { conn: { open: true, send() {} }, identity: generateIdentity(), uniqueID: "me", deviceID: "me-device", nickname: "Me" });
const record = (extra = {}) => ({ protocol: "noxa-olm-v1", scope: "direct", peer: "erin", sender: "erin", logicalID: "m1", key: "k", purpose: "chat",
    body: { text: "hi", sentAt: 1000 }, sentAt: 1000, status: "", transport: {}, ...extra });
// The fake database is slow under load: wait for the outcome, not for a time.
async function until(check) {
    for (let i = 0; i < 400 && !(await check()); i++) await new Promise(r => setTimeout(r, 25));
}
const storedIDs = async peer => ((await getSealed(Stores.dm, peer))?.messages || []).map(m => m.id);

async function tab(history = []) {
    const dm = new DirectMessages(session(), {}, { fence: await currentFence() });
    await dm.ready;
    const consumer = { closed: false, projector: null, project(fn) { this.projector = fn; }, history: async () => history, redact: async () => ({ found: new Set(), blocked: new Set() }) };
    await dm.attachRatchet(consumer);
    return { dm, consumer, project: (r, isNew = true) => consumer.projector(r, { isNew }) };
}

test("a history deleted in one tab stays deleted when another tab writes its older copy", async () => {
    const now = Date.now() / 1000;
    const first = await tab();
    await first.project(record({ logicalID: "old", sentAt: now - 20 }));
    await until(async () => (await storedIDs("erin")).length);
    const second = await tab();
    assert.deepEqual(second.dm.conversations.get("erin").messages.map(m => m.id), ["old"]);
    await first.dm.deleteHistory("erin");
    // The second tab still shows the old message and stores two new deliveries,
    // one of them sent before the deletion (it waited on the server).
    await second.project(record({ logicalID: "late", sentAt: now - 10 }));
    await second.project(record({ logicalID: "new", sentAt: now + 5 }));
    await until(async () => (await storedIDs("erin")).includes("new"));
    const stored = await getSealed(Stores.dm, "erin");
    assert.ok(stored.clearedAt > 0, "the deletion is still stored");
    assert.deepEqual(stored.messages.map(m => m.id), ["late", "new"]);
    assert.ok(stored.keptKeys.some(key => key.includes("late")), "the late delivery is kept by key");
    first.dm.close();
    second.dm.close();
});

test("a stored conversation is announced, and an announced one is read again", async () => {
    const now = Date.now() / 1000;
    const first = await tab(), second = await tab();
    await first.project(record({ peer: "fay", sender: "fay", logicalID: "f1", sentAt: now }));
    await until(() => announced.includes("fay"));
    assert.ok(announced.includes("fay"), "the write names its conversation");
    assert.equal(second.dm.conversations.has("fay"), false);
    const events = [];
    second.dm.addEventListener("messages", event => events.push(event.detail.peer));
    other.postMessage("fay");
    await until(() => second.dm.conversations.has("fay"));
    assert.deepEqual(second.dm.conversations.get("fay").messages.map(m => m.id), ["f1"]);
    assert.deepEqual(events, ["fay"]);
    // A change a tab has not stored yet survives the reload and is stored with the rest.
    await first.project(record({ peer: "fay", sender: "fay", logicalID: "f2", sentAt: now + 1 }));
    await second.project(record({ peer: "fay", sender: "fay", logicalID: "f3", purpose: "edit", reference: "f1", body: { text: "edited", sentAt: now + 2 }, sentAt: now + 2 }));
    other.postMessage("fay");
    const bodies = conversation => (conversation?.messages || []).map(m => m.body);
    await until(async () => bodies(await getSealed(Stores.dm, "fay")).join() === "edited,hi");
    assert.deepEqual(bodies(second.dm.conversations.get("fay")), ["edited", "hi"]);
    assert.deepEqual(bodies(await getSealed(Stores.dm, "fay")), ["edited", "hi"]);
    first.dm.close();
    second.dm.close();
});

test("a tab's older copy never undoes a message another tab changed or added", async () => {
    const now = Date.now() / 1000, bodies = conversation => (conversation?.messages || []).map(m => m.body);
    const first = await tab(), second = await tab();
    await first.project(record({ peer: "hal", sender: "hal", logicalID: "h1", sentAt: now }));
    await until(async () => (await storedIDs("hal")).length);
    other.postMessage("hal");
    await until(() => second.dm.conversations.has("hal"));
    // The second tab stores an edit; the first then stores a new message with its unedited copy.
    await second.project(record({ peer: "hal", sender: "hal", logicalID: "h2", purpose: "edit", reference: "h1", body: { text: "edited", sentAt: now + 1 }, sentAt: now + 1 }));
    second.dm.flush();
    await until(async () => bodies(await getSealed(Stores.dm, "hal")).join() === "edited");
    await first.project(record({ peer: "hal", sender: "hal", logicalID: "h3", body: { text: "three", sentAt: now + 2 }, sentAt: now + 2 }));
    first.dm.flush();
    await until(async () => (await storedIDs("hal")).includes("h3"));
    assert.deepEqual(bodies(await getSealed(Stores.dm, "hal")), ["edited", "three"]);
    assert.deepEqual(bodies(first.dm.conversations.get("hal")), ["edited", "three"], "the writer shows the merged copy");
    // The second tab, which never read h3, stores another message without dropping it.
    await second.project(record({ peer: "hal", sender: "hal", logicalID: "h4", body: { text: "four", sentAt: now + 3 }, sentAt: now + 3 }));
    second.dm.flush();
    await until(async () => (await storedIDs("hal")).includes("h4"));
    assert.deepEqual(bodies(await getSealed(Stores.dm, "hal")), ["edited", "three", "four"]);
    first.dm.close();
    second.dm.close();
});

test("an archive replay announces a changed conversation once and an unchanged one not at all", async () => {
    const archive = [record({ peer: "gus", sender: "gus", logicalID: "g1", sentAt: 1000 }), record({ peer: "gus", sender: "gus", logicalID: "g2", sentAt: 1001 }),
        record({ peer: "gus", sender: "gus", logicalID: "g3", purpose: "edit", reference: "g1", body: { text: "edited", sentAt: 1002 }, sentAt: 1002 })];
    const { dm, consumer } = await tab();
    const events = [];
    dm.addEventListener("messages", event => events.push(event.detail.peer));
    consumer.history = async () => archive;
    await dm.attachRatchet(consumer);
    assert.deepEqual(events, ["gus"]);
    assert.deepEqual(dm.conversations.get("gus").messages.map(m => m.body), ["edited", "hi"]);
    await dm.attachRatchet(consumer);
    assert.deepEqual(events, ["gus"], "nothing changed: no event");
    dm.close();
});

test("another tab's copy of a new message never replaces it while its first save runs", async () => {
    const peer = "ivy", now = Date.now() / 1000;
    const { dm, project } = await tab();
    // Holds the first save while it encrypts; later ones run.
    const { encrypt } = crypto.subtle;
    let release, held, first = true;
    const gate = new Promise(r => { release = r; }), started = new Promise(r => { held = r; });
    crypto.subtle.encrypt = async function (...args) { if (first) { first = false; held(); await gate; } return encrypt.apply(this, args); };
    try {
        const saved = project(record({ peer, sender: peer, logicalID: "i1", sentAt: now }));
        await started;
        const mine = dm.conversations.get(peer).messages[0];
        assert.equal(mine.provenance, "authenticated");
        await putSealed(Stores.dm, peer, { peer, nickname: "", messages: [{ ...mine, body: "copied", provenance: "transferred" }] });
        const read = new Promise(r => dm.addEventListener("messages", r, { once: true }));
        other.postMessage(peer);
        await read;
        const shown = () => dm.conversations.get(peer).messages.map(m => [m.body, m.provenance]);
        assert.deepEqual(shown(), [["hi", "authenticated"]]);
        release();
        await saved;
        // This save waits for the others.
        await project(record({ peer, sender: peer, logicalID: "i2", sentAt: now + 1 }));
        assert.deepEqual(shown(), [["hi", "authenticated"], ["hi", "authenticated"]]);
        assert.deepEqual((await getSealed(Stores.dm, peer)).messages.map(m => m.provenance), ["authenticated", "authenticated"]);
    } finally {
        delete crypto.subtle.encrypt;
        release();
    }
    dm.close();
});
