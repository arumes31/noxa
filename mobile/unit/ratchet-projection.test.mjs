// Review corrections for the PWA ratchet projection (P1-2, P2-1, P2-2, P2-3,
// P2-7, P2-8 client refusal, fanout bounds). Fake IndexedDB; the product
// PG/Chromium test covers the same paths end to end.
import test from "node:test";
import assert from "node:assert/strict";
import { installFakeIndexedDB } from "./fake-idb.mjs";
installFakeIndexedDB();
const { Stores, putSealed, getSealed } = await import("../src/core/db.js");
const { DirectMessages, joinUnreadable, ratchetRetryable } = await import("../src/core/direct.js");
const { Groups } = await import("../src/core/groups.js");
const { checkFanout, latestAttempts } = await import("../src/core/ratchet-consumer.js");

let n = 0;
const session = uid => Object.assign(new EventTarget(), { conn: { open: true, send() {} }, identity: {}, uniqueID: uid, deviceID: uid + "-dev", nickname: uid });
const record = (over = {}) => ({ protocol: "noxa-olm-v1", provenance: "authenticated", scope: "direct", purpose: "chat", reference: "", transport: {}, sentAt: 10, ...over });
const consumerStub = (over = {}) => {
    const stub = { projector: null, closed: false, resets: [], project(fn) { stub.projector = fn; }, async history() { return []; }, async resetTrust(uid) { stub.resets.push(uid); }, ...over };
    return stub;
};

test("P1-2: a projection racing DirectMessages.ready keeps cached legacy history", async () => {
    const peer = "bob" + ++n;
    await putSealed(Stores.dm, peer, { peer, nickname: "Bob", messages: [1, 2, 3].map(i => ({ id: "legacy-" + i, from: peer, body: "old " + i, sentAt: i })) });
    const dm = new DirectMessages(session("alice"), {});
    const consumer = consumerStub();
    const attached = dm.attachRatchet(consumer);
    const projected = consumer.projector(record({ sender: peer, peer, logicalID: "n1", key: "k", body: { text: "new" } }), { isNew: true });
    await Promise.all([attached, projected, dm.ready]);
    await new Promise(r => setTimeout(r, 150));
    assert.deepEqual(dm.conversations.get(peer).messages.map(m => m.id), ["legacy-1", "legacy-2", "legacy-3", "n1"]);
    assert.deepEqual((await getSealed(Stores.dm, peer)).messages.map(m => m.id), ["legacy-1", "legacy-2", "legacy-3", "n1"]);
});

test("P3-1: a consumer that lost ownership no longer projects", async () => {
    const dm = new DirectMessages(session("alice"), {});
    const old = consumerStub();
    await dm.attachRatchet(old);
    old.closed = true;
    await old.projector(record({ sender: "eve", peer: "eve", logicalID: "x", key: "k", body: { text: "late" } }), { isNew: true });
    assert.equal(dm.conversations.get("eve")?.messages.length || 0, 0);
});

test("P2-1: showQueued updates the queued ratchet record instead of adding a protocol-less ghost", async () => {
    const dm = new DirectMessages(session("alice"), {});
    const committed = record({ sender: "alice", logicalID: "X", key: "k", peer: "bob", body: { text: "original A", sentAt: 1 }, sentAt: 1, self: true });
    let mode = "uncertain";
    const consumer = consumerStub({
        async send() {
            if (mode === "uncertain") throw Object.assign(new Error("ratchet: uncertain"), { code: "uncertain", committed: { record: committed, receipt: null, reused: false } });
            const rec = { ...committed, status: "accepted", transport: { message: "uuid" } };
            await consumer.projector(rec, { isNew: false });
            return { record: rec, receipt: { state: "accepted" }, reused: true };
        },
    });
    await dm.attachRatchet(consumer);
    await dm.send("bob", "original A", "", { id: "X", sentAt: 1 }).catch(e => assert.equal(e.retryable, true));
    dm.showQueued("bob", { id: "X", text: "draft B", sentAt: 1 });
    assert.deepEqual(dm.conversations.get("bob").messages.map(m => [m.protocol, m.body, !!m.queued]), [["noxa-olm-v1", "original A", true]]);
    mode = "accepted";
    await dm.send("bob", "draft B", "", { id: "X", sentAt: 1 });
    assert.deepEqual(dm.conversations.get("bob").messages.map(m => [m.protocol, m.body, !!m.queued, !!m.pending]), [["noxa-olm-v1", "original A", false, false]]);
});

test("P2-2: replay keeps the newest numeric attempt per logical ID", () => {
    const e = (id, logicalID, status) => ({ id, record: { logicalID, status } });
    // Key order is lexicographic ("1:10" < "1:9"); the reseal 1:10 must win.
    const out = latestAttempts([e("1:10", "m", "accepted"), e("1:9", "m", "aborted"), e("1:2", "other", "accepted")]);
    assert.deepEqual(out.map(x => [x.id, x.record.status]).sort(), [["1:10", "accepted"], ["1:2", "accepted"]]);
});

test("P2-3: only uncertain/transient ratchet failures stay queued", () => {
    const coded = code => Object.assign(new Error(code), { code });
    for (const code of ["authority-required", "limit", "exhausted", "absent", "account-change-required", "conflict", "invalid", "recovery_required", "account_changed", "fanout_limit"])
        assert.equal(ratchetRetryable(coded(code)), false, code);
    for (const code of ["uncertain", "rate-limit", "unavailable", "local_conflict", "fenced"]) assert.equal(ratchetRetryable(coded(code)), true, code);
    assert.equal(ratchetRetryable(new Error("connection lost")), true);
    assert.equal(ratchetRetryable(Object.assign(coded("invalid"), { committed: { receipt: null } })), true, "committed without receipt is uncertain");
    assert.equal(ratchetRetryable(Object.assign(coded("aborted"), { committed: { receipt: { state: "aborted" } } })), true, "aborted may reseal the original");
    assert.equal(ratchetRetryable(Object.assign(coded("rejected"), { committed: { receipt: { state: "rejected" } } })), false);
});

test("P2-7: quarantined copies show as locked placeholders, new once, and clear when readable", async () => {
    const dm = new DirectMessages(session("alice"), {});
    let unread = 0;
    dm.addEventListener("messages", ev => { if (ev.detail.isNew && ev.detail.message && !ev.detail.message.self) unread++; });
    const consumer = consumerStub();
    await dm.attachRatchet(consumer);
    // All tests share one database: the chats of earlier ones are here too.
    const earlier = new Set(dm.list().map(c => c.peer)), peers = () => dm.list().map(c => c.peer).filter(p => !earlier.has(p)).sort();
    // Task 4 review P3-7: manifest metadata is unauthenticated, so a
    // placeholder is never attributed.
    await consumer.projector(record({ sender: "mallory", peer: "mallory", logicalID: "hello", key: "k0", body: { text: "hi" } }), { isNew: true });
    unread = 0;
    await dm.showQuarantined([{ id: "d1", sender: "mallory", peer: "mallory", scope: "direct", code: "lost_key", seenAt: 5 },
        { id: "d2", sender: "mallory", peer: "stranger", scope: "direct", code: "lost_key", seenAt: 5 }]);
    assert.deepEqual(dm.conversations.get("mallory").messages.filter(m => m.quarantined).map(m => [m.id, m.body, m.quarantined, m.from, m.self, m.unattributed]),
        [["quarantine:d1", null, "lost_key", "", false, true]]);
    // The first message ever of a chat must not be lost without a word.
    assert.deepEqual(dm.conversations.get("stranger").messages.map(m => [m.id, m.body, m.from]), [["quarantine:d2", null, ""]]);
    assert.deepEqual(peers(), ["mallory", "stranger"]);
    assert.equal(unread, 2);
    // Offered again on every poll, and one that another own device sent.
    await dm.showQuarantined([{ id: "d1", sender: "mallory", peer: "mallory", scope: "direct", code: "lost_key", seenAt: 5 },
        { id: "d2", sender: "mallory", peer: "stranger", scope: "direct", code: "lost_key", seenAt: 5 },
        { id: "d3", sender: "alice", peer: "stranger", scope: "direct", code: "lost_key", seenAt: 5 }]);
    assert.equal(unread, 2);
    await consumer.projector(record({ sender: "mallory", peer: "mallory", logicalID: "m", key: "k", body: { text: "readable now" }, transport: { delivery: "d1" } }), { isNew: true });
    assert.deepEqual(dm.conversations.get("mallory").messages.map(m => m.body), ["hi", "readable now"]);
    await dm.showQuarantined([]);
    assert.equal(dm.conversations.get("mallory").messages.length, 2);
    assert.deepEqual(peers(), ["mallory"], "nothing is left of a chat with only a placeholder");

    const groups = new Groups(session("alice"), dm);
    await groups.attachRatchet(consumerStub());
    groups.list.set("c1", { id: "c1", name: "Team" });
    groups.showQuarantined([{ id: "g1", sender: "mallory", scope: "group", conversation: "c1", code: "invalid", seenAt: 6 },
        { id: "g2", sender: "mallory", scope: "group", conversation: "unknown", code: "invalid", seenAt: 6 }]);
    assert.deepEqual(groups.messages.get("c1").map(m => [m.id, m.text, m.quarantined, m.from_unique_id, m.unattributed]), [["quarantine:g1", null, "invalid", "", true]]);
    assert.equal(groups.messages.has("unknown"), false, "no group view is created from unauthenticated metadata");
    groups.showQuarantined([]);
    assert.equal(groups.messages.get("c1").length, 0);
});

test("unreadable messages in a row show as one with their number", () => {
    const m = (id, quarantined) => ({ id, ...(quarantined ? { quarantined } : {}) });
    const list = [m("a", "lost_key"), m("b", "fenced_copy"), m("c", "invalid"), m("d"), m("e", "lost_key"), m("f")];
    assert.deepEqual(joinUnreadable(list).map(x => [x.id, x.count]), [["c", 2], ["b", undefined], ["d", undefined], ["e", undefined], ["f", undefined]]);
    assert.equal(list[0].count, undefined, "the stored messages stay as they are");
});

test("placeholders neither push out messages nor stand in for a read receipt", async () => {
    const peer = "gina" + ++n, sent = [];
    const own = session("alice");
    own.conn.send = (_, data) => sent.push(data.client_msg_id);
    const dm = new DirectMessages(own, {});
    dm.shareActivity = () => true;
    const consumer = consumerStub();
    await dm.attachRatchet(consumer);
    await consumer.projector(record({ sender: peer, peer, logicalID: "hello", key: "k0", body: { text: "hi" } }), { isNew: true });
    await dm.showQuarantined(Array.from({ length: 600 }, (_, i) => ({ id: "d" + i, sender: peer, peer, scope: "direct", code: "lost_key", seenAt: 50 })));
    assert.equal(dm.conversations.get(peer).messages.length, 501);
    sent.length = 0;
    dm.markRead(peer);
    assert.deepEqual(sent, ["hello"]);
});

test("a deleted history does not get its placeholders back", async () => {
    const peer = "frank" + ++n;
    const dm = new DirectMessages(session("alice"), {});
    await dm.attachRatchet(consumerStub());
    const earlier = new Set(dm.list().map(c => c.peer)), peers = () => dm.list().map(c => c.peer).filter(p => !earlier.has(p));
    const copy = id => ({ id, sender: peer, peer, scope: "direct", code: "lost_key", seenAt: Date.now() / 1000 });
    await dm.showQuarantined([copy("d1"), { ...copy("d9"), peer: "x".repeat(5000) }]);
    assert.deepEqual(peers(), [peer]);
    await dm.deleteHistory(peer);
    assert.deepEqual(peers(), []);
    // The server offers the old one again after every start, and a new one.
    for (const offered of [[copy("d1")], [copy("d1"), copy("d2")]]) {
        await dm.showQuarantined(offered);
        assert.deepEqual(dm.conversations.get(peer).messages.map(m => m.id), offered.slice(1).map(q => "quarantine:" + q.id));
        assert.deepEqual(peers(), offered.length > 1 ? [peer] : [], "a deleted chat stays away until something new comes");
    }
});

test("a placeholder removed while its save still runs does not come back", async () => {
    const peer = "erin" + ++n;
    const dm = new DirectMessages(session("alice"), {});
    const consumer = consumerStub();
    await dm.attachRatchet(consumer);
    await consumer.projector(record({ sender: peer, peer, logicalID: "hello", key: "k0", body: { text: "hi" } }), { isNew: true });
    await dm.showQuarantined([{ id: "d1", sender: peer, peer, scope: "direct", code: "lost_key", seenAt: 5 }]);
    // The save with the placeholder starts now and is held while it encrypts.
    const { encrypt } = crypto.subtle;
    let release, held;
    const gate = new Promise(r => { release = r; }), started = new Promise(r => { held = r; });
    crypto.subtle.encrypt = async function (...args) { held(); await gate; return encrypt.apply(this, args); };
    try {
        dm.flush();
        await started;
        await dm.showQuarantined([]);
    } finally {
        delete crypto.subtle.encrypt;
        release();
    }
    // This save waits for both of the others.
    await consumer.projector(record({ sender: peer, peer, logicalID: "next", key: "k1", body: { text: "next" } }), { isNew: true });
    assert.deepEqual((await getSealed(Stores.dm, peer)).messages.map(m => m.body), ["hi", "next"]);
    assert.deepEqual(dm.conversations.get(peer).messages.map(m => m.body), ["hi", "next"]);
});

test("P2-7: explicit changed-identity confirmation resets the consumer trust record", async () => {
    const dm = new DirectMessages(session("alice"), {});
    dm.conn.request = async () => ({ unique_id: "bob", public_key: "", devices: [] });
    const consumer = consumerStub();
    await dm.attachRatchet(consumer);
    await dm.trustNewIdentity("bob", new Uint8Array(32));
    assert.deepEqual(consumer.resets, ["bob"]);
    await assert.rejects(dm.trustNewIdentity("bob"), /confirmed key/);
});

test("P2-8: the client refuses to edit or delete someone else's ratchet message", async () => {
    const dm = new DirectMessages(session("alice"), {});
    const sent = [];
    const consumer = consumerStub({ async send(i) { sent.push(i); } });
    await dm.attachRatchet(consumer);
    await consumer.projector(record({ sender: "bob", peer: "bob", logicalID: "b1", key: "k", body: { text: "bob's" } }), { isNew: true });
    await assert.rejects(dm.editMessage("bob", "b1", "forged"), /only your sent messages/);
    await assert.rejects(dm.deleteMessage("bob", "b1"), /only your sent messages/);
    const groups = new Groups(session("alice"), dm);
    const gc = consumerStub({ async send(i) { sent.push(i); } });
    await groups.attachRatchet(gc);
    gc.projector(record({ scope: "group", conversation: "c1", sender: "bob", logicalID: "g", key: "gk", body: { text: "hi" } }), { isNew: true });
    await assert.rejects(groups.deleteMessage("c1", "olm:gk"), /only your sent messages/);
    assert.equal(sent.length, 0, "nothing reaches the consumer");
});

test("P2-8: fanout bounds are exactly 20 direct and 160 group targets", () => {
    const targets = k => Array.from({ length: k }, (_, i) => ({ device: "d" + i }));
    checkFanout("direct", targets(20));
    assert.throws(() => checkFanout("direct", targets(21)), /fanout_limit/);
    checkFanout("group", targets(160));
    assert.throws(() => checkFanout("group", targets(161)), /fanout_limit/);
    assert.throws(() => checkFanout("direct", []), /fanout_limit/);
});

test("Fix P2-3: an identity confirmation without a live consumer is stored durably and applied later", async () => {
    const peer = "carol" + ++n;
    const dm = new DirectMessages(session("alice"), {});
    dm.conn.request = async () => ({ unique_id: peer, public_key: "", devices: [] });
    await dm.trustNewIdentity(peer, new Uint8Array(32)); // offline: no consumer attached
    const token = (await getSealed(Stores.pins, peer)).ratchetReset;
    assert.match(token, /^[0-9a-f-]{36}$/, "intent persisted with the pin");
    assert.equal(await dm.ratchetResetPending(peer), "", "not applicable before the new key is pinned");
    await putSealed(Stores.pins, peer, { ...(await getSealed(Stores.pins, peer)), signingKey: "AAAA" }); // re-pinned by devicesOf
    assert.equal(await dm.ratchetResetPending(peer), token);
    await dm.clearRatchetReset(peer, "other-token");
    assert.equal(await dm.ratchetResetPending(peer), token, "compare-and-clear keeps a newer confirmation");
    await dm.clearRatchetReset(peer, token);
    assert.equal(await dm.ratchetResetPending(peer), "");
    assert.equal((await getSealed(Stores.pins, peer)).signingKey, "AAAA", "the confirmed pin is kept");
});

test("Fix P3-2: an own edit/delete is applied only once accepted", async () => {
    const peer = "dave" + ++n;
    const dm = new DirectMessages(session("alice"), {});
    const consumer = consumerStub();
    await dm.attachRatchet(consumer);
    await consumer.projector(record({ sender: "alice", peer, logicalID: "m", key: "km", status: "accepted", body: { text: "orig" } }), { isNew: false });
    await consumer.projector(record({ sender: "alice", peer, logicalID: "d", purpose: "delete", reference: "m", referenceKey: "km", status: "aborted", body: {} }), { isNew: false });
    assert.equal(dm.conversations.get(peer).messages.find(m => m.id === "m").deleted, false, "an aborted delete is not shown");
    await consumer.projector(record({ sender: "alice", peer, logicalID: "d", purpose: "delete", reference: "m", referenceKey: "km", status: "accepted", body: {} }), { isNew: false });
    assert.equal(dm.conversations.get(peer).messages.find(m => m.id === "m").deleted, true);
});

test("Fix3 item 8: trustNewIdentity pins exactly the confirmed key", async () => {
    const { readFileSync } = await import("node:fs");
    const fixture = JSON.parse(readFileSync(new URL("./fixtures/interop.json", import.meta.url)));
    const uid = fixture.unique_id;
    const dm = new DirectMessages(session("alice"), {});
    dm.conn.request = async () => ({ unique_id: uid, public_key: fixture.key_record, devices: [] });
    // The server swapped the key after the user compared another one.
    const swapped = await dm.trustNewIdentity(uid, new Uint8Array(32));
    assert.equal(swapped.trust, "changed", "an unconfirmed key is never pinned");
    assert.equal((await getSealed(Stores.pins, uid)).signingKey, undefined);
    // Nor is a confirmation of an older version, which kept 64 bits of the key.
    await putSealed(Stores.pins, uid, { confirmed: swapped.fingerprint });
    assert.equal((await dm.devicesOf(uid, { refresh: true })).trust, "changed");
    const confirmed = await dm.trustNewIdentity(uid, swapped.offeredKey);
    assert.equal(confirmed.trust, "ok");
    assert.ok((await getSealed(Stores.pins, uid)).signingKey, "the confirmed identity is pinned");
});

// fix3 review P3-4: the accepted-via-error branch (resolve threw after an
// accepted receipt, e.g. fenced retirement) applies the same mismatch check
// and paints the ORIGINAL committed text as sent, never the changed draft.
const fencedAccepted = committed => Object.assign(new Error("ratchet: fenced"), { code: "fenced", committed: { record: committed, receipt: { state: "accepted" }, reused: true } });

test("1c-iii-a: direct accepted-via-error branch flags a changed text as mismatch", async () => {
    const peer = "erin" + ++n;
    const dm = new DirectMessages(session("alice"), {});
    const committed = record({ sender: "alice", logicalID: "R", key: "kr", peer, body: { text: "original", sentAt: 1 }, sentAt: 1, self: true });
    const consumer = consumerStub({ async send() { throw fencedAccepted(committed); } });
    await dm.attachRatchet(consumer);
    const outcome = await dm.send(peer, "changed", "", { id: "R", sentAt: 1 });
    assert.equal(outcome.mismatch, true, "a changed text on a committed ID is never reported as sent");
    assert.deepEqual(dm.conversations.get(peer).messages.map(m => [m.id, m.body, !!m.pending, !!m.queued]), [["R", "original", false, false]]);
    const same = await dm.send(peer, "original", "", { id: "R", sentAt: 1 });
    assert.equal(same.mismatch, undefined, "the same text is plain success");
});

test("1c-iii-a: groups accepted-via-error branch flags mismatch and paints the original", async () => {
    const groups = new Groups(session("alice"), {});
    const committed = record({ scope: "group", conversation: "g", sender: "alice", logicalID: "R", key: "kr", body: { text: "original", sentAt: 1 }, sentAt: 1 });
    const consumer = consumerStub({ async send() { throw fencedAccepted(committed); } });
    await groups.attachRatchet(consumer);
    const outcome = await groups.send("g", "changed", { reference: "R", sentAt: 1 });
    assert.equal(outcome.mismatch, true);
    const list = groups.messages.get("g");
    assert.deepEqual(list.map(m => [m.text, !!m.pending, !!m.queued, !!m.failed]), [["original", false, false, false]]);
    groups.close();
});

test("1c-iii-a: a changed group draft never repaints a committed pending record", async () => {
    const groups = new Groups(session("alice"), {});
    let resolve;
    const consumer = consumerStub({ send: () => new Promise(r => { resolve = r; }) });
    await groups.attachRatchet(consumer);
    // The committed original is projected as own pending (local + key).
    consumer.projector(record({ scope: "group", conversation: "g", sender: "alice", logicalID: "R", key: "kr", status: "pending", body: { text: "original" } }), { isNew: false });
    assert.deepEqual(groups.messages.get("g").map(m => [m.text, !!m.pending]), [["original", true]]);
    const sending = groups.send("g", "changed", { reference: "R", sentAt: 1 });
    assert.deepEqual(groups.messages.get("g").map(m => m.text), ["original"], "the committed lookup includes pending projected records");
    groups.showQueued("g", { reference: "R", text: "changed", sentAt: 1 });
    assert.deepEqual(groups.messages.get("g").map(m => m.text), ["original"], "showQueued keeps the committed text");
    resolve({ record: { body: { text: "original" } }, receipt: { state: "accepted" }, reused: true });
    assert.equal((await sending).mismatch, true);
    groups.close();
});

test("1c-iii-a review P3-5: a queued placeholder keeps the committed key, so a changed draft is never painted", async () => {
    const groups = new Groups(session("alice"), {});
    let mode = "uncertain";
    const committedRecord = record({ scope: "group", conversation: "g", sender: "alice", logicalID: "R", key: "kr", status: "pending", body: { text: "original" } });
    const consumer = consumerStub({ async send() {
        if (mode === "uncertain") throw Object.assign(new Error("ratchet: uncertain"), { code: "uncertain", committed: { record: committedRecord, receipt: null, reused: true } });
        return new Promise(() => {});
    } });
    await groups.attachRatchet(consumer);
    consumer.projector(committedRecord, { isNew: false });
    await groups.send("g", "original", { reference: "R", sentAt: 1 }).catch(() => {});
    assert.equal(groups.messages.get("g")[0].key, "kr", "the queued placeholder keeps the committed key");
    mode = "hang";
    groups.send("g", "changed", { reference: "R", sentAt: 1 });
    assert.deepEqual(groups.messages.get("g").map(m => m.text), ["original"], "a changed draft is not painted over the committed operation");
    groups.close();
});

test("Task 4 P3-9: a transferred copy becomes authenticated once the same record is received authenticated", async () => {
    const peer = "frank" + ++n;
    await putSealed(Stores.dm, peer, { peer, nickname: "Frank", messages: [{ id: "t1", from: peer, self: false, body: "hello", sentAt: 3, copied: true,
        protocol: "noxa-olm-v1", verified: true, provenance: "transferred", origin: { provenance: "authenticated" }, source: { device: "desk" } }] });
    const dm = new DirectMessages(session("alice"), {});
    const consumer = consumerStub();
    await dm.attachRatchet(consumer);
    assert.equal(dm.conversations.get(peer).messages[0].provenance, "transferred");
    await consumer.projector(record({ sender: peer, peer, logicalID: "t1", key: "k", body: { text: "hello" } }), { isNew: false });
    const message = dm.conversations.get(peer).messages[0];
    assert.equal(dm.conversations.get(peer).messages.length, 1);
    assert.equal(message.provenance, "authenticated");
    assert.equal(message.origin, undefined);
    assert.equal(message.source, undefined);
});
