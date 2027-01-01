// Fix4 (review N1/N2/N5/N6, F2/F5/F6/F7): receive classification, drain
// robustness against malformed deliveries, readiness refresh backoff and
// configuration bounds of the PWA RatchetConsumer.
import test from "node:test";
import assert from "node:assert/strict";
import { RatchetConsumer, deterministic, receiveDisposition, roundStart } from "../src/core/ratchet-consumer.js";

const coded = code => Object.assign(new Error(String(code)), { code });
const relabel = async error => deterministic("invalid_evidence", () => { throw error; }).catch(e => e.code);

test("N2/F2: only allow-listed string codes pass through deterministic()", async () => {
    assert.equal(await relabel(new Error("core rejected")), "invalid_evidence", "uncoded core/verification rejection");
    let dom;
    try { atob("!!!"); } catch (e) { dom = e; }
    assert.equal(typeof dom.code, "number", "atob throws a DOMException with a numeric code");
    assert.equal(await relabel(dom), "invalid_evidence", "DOMException numeric code is relabelled");
    assert.equal(await relabel(coded(42)), "invalid_evidence");
    assert.equal(await relabel(coded("something_else")), "invalid_evidence", "unknown string code is relabelled");
    assert.equal(await relabel(new TypeError("x is undefined")), "invalid_evidence");
    for (const code of ["core_unavailable", "fenced", "rate-limit", "unavailable", "conflict", "aborted", "local_conflict"])
        assert.equal(await relabel(coded(code)), code, `transient ${code} passes through`);
    for (const code of ["lost_key", "unauthenticated", "digest_mismatch", "invalid"])
        assert.equal(await relabel(coded(code)), code, `deterministic ${code} passes through`);
});

test("N1/F5: only same-delivery races skip quarantine", () => {
    assert.equal(receiveDisposition("core_unavailable", false), "retry");
    assert.equal(receiveDisposition("rate-limit", true), "retry");
    assert.equal(receiveDisposition("lost_key", true), "skip", "another tab consumed the key for this delivery");
    assert.equal(receiveDisposition("unauthenticated", true), "skip", "another tab advanced the session for this delivery");
    assert.equal(receiveDisposition("lost_key", false), "quarantine");
    assert.equal(receiveDisposition("digest_mismatch", true), "quarantine", "a genuine mismatch is never hidden");
    assert.equal(receiveDisposition("invalid", true), "quarantine");
    assert.equal(receiveDisposition("exhausted", false), "full", "a full store is retried and reported, never quarantined");
});

function fakeStore({ authority } = {}) {
    const calls = { authority: 0 };
    return {
        calls,
        async read() { return { records: {} }; },
        async accountAuthority() { calls.authority++; return authority ? authority() : { accountID: "local", epoch: 1, blocked: false, nextAttempt: 0, fence: 1, retired: { through: 0, above: [] } }; },
        async checkAccountAuthority() {},
        async pendingRefs() { return []; },
    };
}
const consumer = (store, admission = async () => ({ deliveries: [], has_more: false }), extra = {}) => new RatchetConsumer({
    store, core: {}, namespace: { server: "tls-sha256:" + "a".repeat(64), principal: "alice", device: "a" }, admission, directory: async () => ({}),
    deviceKey: async () => new Uint8Array(32), signBundle: async b => b, assertCurrent: () => {}, ...extra,
});
const ready = c => { c.readyValue = { identity: "id", epoch: 1, expiresAt: Math.floor(Date.now() / 1000) + 86400 }; c.readiness = Promise.resolve(c.readyValue); c.readyAt = Date.now(); };

test("controls request only their named device while chat keeps full roster snapshots", async () => {
    const requests = [];
    const store = fakeStore();
    store.read = async (refs = []) => ({ records: Object.fromEntries(refs.map(ref => [JSON.stringify(ref), { revision: 0, data: null }])) });
    const c = consumer(store, async r => { requests.push(r); throw coded("unavailable"); });
    ready(c);
    await assert.rejects(c.sendControl({ logicalID: "ctl", principal: "bob", device: "b1", body: {
        kind: "media-key", scope: { type: "channel", id: "7" }, epoch: 1, expires_at: Math.floor(Date.now() / 1000) + 120,
    } }), e => e.code === "unavailable");
    await assert.rejects(c.send({ logicalID: "chat", scope: "direct", peer: "bob", body: { text: "hi" } }), e => e.code === "unavailable");
    assert.equal(requests.length, 2);
    assert.equal(requests[0].action, "snapshot");
    assert.equal(requests[0].scope, "direct");
    assert.equal(requests[0].peer, "bob");
    assert.equal(requests[0].target_device, "b1");
    assert.equal(requests[0].conversation, undefined);
    assert.equal(requests[1].target_device, undefined);
});

test("N1/F6: malformed deliveries become coded invalid placeholders and never abort the drain", async () => {
    let pages = 0;
    const page = { deliveries: [{ manifest: {} }, { id: "bad\u0000id", manifest: null }, null, { id: "x".repeat(600), copy: {} }], after: "", has_more: false };
    const c = consumer(fakeStore(), async r => { if (r.action === "deliveries") { pages++; return page; } return {}; });
    ready(c);
    const first = await c.drain();
    assert.equal(first.quarantined.length, 4);
    assert.ok(first.quarantined.every(q => q.code === "invalid" && typeof q.id === "string" && q.id.startsWith("malformed:")));
    const second = await c.drain();
    assert.equal(second.quarantined.length, 4, "quarantined once, not re-processed or duplicated");
    assert.equal(pages, 2);
});

/** A server queue of copies that cannot be read, in pages of two like the real one. */
function queue(ids) {
    const asked = [], busy = new Set();
    const c = consumer(fakeStore(), async r => {
        if (r.action !== "deliveries") return {};
        asked.push(r.after);
        const page = ids.filter(id => id > r.after).sort().slice(0, 2);
        return { deliveries: page.map(id => ({ id, get manifest() { if (busy.has(id)) throw coded("core_unavailable"); return {}; } })), after: page.at(-1) ?? r.after, has_more: page.length === 2 };
    });
    ready(c);
    const poll = async rung => { asked.length = 0; return (await c.poll(rung)).quarantined.length; };
    return { c, asked, busy, poll };
}
const placed = (seconds, n = 0) => `z${(seconds * 1_000_000 + n).toString(16).padStart(16, "0")}-00000000-0000-4000-8000-000000000000`;

test("a later round starts a minute before the newest settled copy, and only behind an ID with a place", () => {
    assert.equal(roundStart(placed(1000)), placed(940).slice(0, 17));
    assert.equal(roundStart(placed(1)), `z${"0".repeat(16)}`);
    for (const id of ["", "ffffffff-ffff-4fff-bfff-ffffffffffff", "z123-4", `z${"g".repeat(16)}-1`, `z${"0".repeat(17)}-1`]) assert.equal(roundStart(id), "", id);
});

test("copies that cannot be read are not asked for again on every poll", async () => {
    const ids = [1000, 1100, 1200, 1300, 1400].map(s => placed(s));
    const { c, asked, poll } = queue(ids);
    assert.equal(await poll(), 5);
    assert.equal(asked.length, 3);
    assert.equal(await poll(), 5);
    assert.deepEqual(asked, [roundStart(ids.at(-1))], "only what is new");
    // A message that was accepted at the same time, but became visible later.
    ids.push(placed(1399));
    assert.equal(await poll(), 6);
    // The server announced something that is not behind the start.
    ids.push("0aaaaaaa-0000-4000-8000-000000000000");
    assert.equal(await poll(), 6);
    assert.equal(await poll(true), 7, "everything is asked for at once");
    assert.ok(asked.includes(""));
    // Something new was found: no second round.
    ids.push(placed(1500));
    assert.equal(await poll(true), 8);
    assert.ok(!asked.includes(""));
    // Every ten minutes, and always for drain().
    c.fullRoundAt -= 600_000;
    await poll();
    assert.equal(asked[0], "");
    asked.length = 0;
    await c.drain();
    assert.equal(asked[0], "");
});

test("a start is never set behind a copy that must be tried again, or on an older server", async () => {
    const { c, asked, busy, poll } = queue([placed(1000), placed(2000), placed(3000)]);
    busy.add(placed(2000));
    assert.equal(await poll(), 2);
    assert.equal(await poll(), 2);
    assert.equal(asked[0], roundStart(placed(1000)));
    busy.clear();
    assert.equal(await poll(), 3);
    const old = queue(["1aaaaaaa-0000-4000-8000-000000000000", "ffffffff-ffff-4fff-bfff-ffffffffffff"]);
    await old.poll();
    await old.poll();
    assert.equal(old.asked[0], "", "random IDs have no order");
    await poll();
    assert.equal(asked[0], roundStart(placed(3000)));
    await c.resetTrust("bob");
    await poll();
    assert.equal(asked[0], "", "after a trust reset everything is tried again");
});

test("CodeRabbit: a page without a deliveries array is rejected, not treated as empty", async () => {
    for (const bad of [{ after: "", has_more: false }, { deliveries: null, after: "", has_more: false }, { deliveries: {}, has_more: false }, null]) {
        const c = consumer(fakeStore(), async r => (r.action === "deliveries" ? bad : {}));
        ready(c);
        await assert.rejects(c.drain(), e => e.code === "invalid");
    }
    const ok = consumer(fakeStore(), async r => (r.action === "deliveries" ? { deliveries: [], after: "", has_more: false } : {}));
    ready(ok);
    assert.deepEqual(await ok.drain(), { quarantined: [], full: false }, "a valid empty page still completes");
});

test("F7: a failed refresh keeps the valid readiness and backs off; recovery_required is sticky", async () => {
    let failing = false;
    const store = fakeStore({ authority: () => { if (failing) throw coded("unavailable"); return { accountID: "local", epoch: 1, blocked: false, nextAttempt: 0, fence: 1, retired: { through: 0, above: [] } }; } });
    const c = consumer(store, undefined, { refreshMS: 1000 });
    ready(c);
    c.readyAt = Date.now() - 2000; // refresh due
    failing = true;
    const before = store.calls.authority;
    assert.equal((await c.ready()).identity, "id", "previous readiness is served");
    await c.refreshing?.catch(() => {});
    await new Promise(r => setTimeout(r, 0));
    assert.ok(store.calls.authority > before, "a refresh was attempted");
    const afterFailure = store.calls.authority;
    assert.equal((await c.ready()).identity, "id");
    assert.equal(store.calls.authority, afterFailure, "no immediate re-refresh after a failure (backoff)");
    assert.ok(Date.now() - c.readyAt < 1000, "next refresh scheduled for later");

    const blocked = fakeStore({ authority: () => ({ accountID: "local", epoch: 1, blocked: true, nextAttempt: 0, fence: 1 }) });
    const r = consumer(blocked);
    await assert.rejects(r.ready(), e => e.code === "recovery_required");
    const n = blocked.calls.authority;
    await assert.rejects(r.ready(), e => e.code === "recovery_required");
    await assert.rejects(r.send({ logicalID: "x", scope: "direct", peer: "bob", body: {} }), e => e.code === "recovery_required");
    assert.equal(blocked.calls.authority, n, "sticky: no repeated work");
});

test("N6: attemptTTL must exceed the abort margin and let a fresh claim cover a resend", () => {
    assert.throws(() => consumer(fakeStore(), undefined, { attemptTTL: 30 }), e => e.code === "invalid_config");
    assert.throws(() => consumer(fakeStore(), undefined, { attemptTTL: 3600 }), e => e.code === "invalid_config");
    assert.throws(() => consumer(fakeStore(), undefined, { attemptTTL: 120.5 }), e => e.code === "invalid_config");
    assert.equal(consumer(fakeStore(), undefined, { attemptTTL: 300 }).attemptTTL, 300);
});

test("Fix P2-3: a durable confirmed identity reset is applied before the trust check (no account_changed)", async () => {
    const trustID = JSON.stringify(["bob", "b1"]);
    const saved = { revoked: false, value: { principal: "bob", device: "b1", noxa: "OLD", pin: { epoch: 1, identity: "bi", signing: "s" } } };
    const writes = [];
    const run = async withHook => {
        let pending = withHook, done = 0;
        saved.value = { principal: "bob", device: "b1", noxa: "OLD", pin: { epoch: 1, identity: "bi", signing: "s" } };
        writes.length = 0;
        const store = {
            ...fakeStore(),
            async pendingRefs(kind) { return kind === "trust" ? [["trust", trustID]] : []; },
            async read(refs = []) { const records = {}; for (const r of refs) records[JSON.stringify(r)] = r[0] === "trust" ? { revision: 1, data: new TextEncoder().encode(JSON.stringify(saved)) } : { revision: 0, data: null }; return { records }; },
            async setTrust(s, id, value) { writes.push(value); saved.value = value; },
        };
        const roster = { revision: 0, epoch: 0, rosters: [{ principal: "alice", version: 1 }, { principal: "bob", version: 1 }],
            targets: [{ principal: "alice", device: "a", account_epoch: 1, identity: "id", local: true }, { principal: "bob", device: "b1", account_epoch: 1, identity: "bi" }] };
        const c = consumer(store, async r => (r.action === "snapshot" ? roster : {}), {
            deviceKey: async () => new Uint8Array(32).fill(7),
            ...(withHook ? { trustReset: async () => (pending ? "tok" : ""), trustResetDone: async (p, token) => { assert.equal(token, "tok"); pending = false; done++; } } : {}),
        });
        ready(c);
        c.identity = "id";
        const error = await c.send({ logicalID: "x", scope: "direct", peer: "bob", body: {} }).then(() => null, e => e);
        return { code: error?.code ?? String(error), done };
    };
    const without = await run(false);
    assert.equal(without.code, "account_changed", "without the durable intent the changed key blocks");
    const withReset = await run(true);
    assert.notEqual(withReset.code, "account_changed");
    assert.equal(withReset.done, 1, "the intent is cleared once applied");
    assert.equal(writes[0].noxa, null, "old pins dropped first");
    assert.equal(writes[1].noxa, Buffer.from(new Uint8Array(32).fill(7)).toString("base64"), "the newly confirmed chain key is pinned, Olm pin re-adopted later");
    assert.equal(writes[1].pin, undefined);
});
