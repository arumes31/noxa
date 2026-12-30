// 1c-iii-b item 3: explicitly targeted, expiring media controls (mirror of
// internal/e2ee/admission/control.go and control_test.go).
import test from "node:test";
import assert from "node:assert/strict";
import { validateManifest, expectedBinding, controlTarget, parseControlBody, validateControlSend, controlDisposition, controlArchiveBody, judgeControl, MAX_CONTROL_TTL } from "../src/core/olm-admission.js";

const manifest = () => ({
    version: "noxa-olm-admission-v1", server: "tls-sha256:" + "a".repeat(64), sender: "a", device: "d0", account_epoch: 1, attempt_id: "1", logical_id: "ctl1",
    purpose: "control", scope: "direct", peer: "b", deadline: 1900000000, rosters: [{ principal: "a", version: 1 }, { principal: "b", version: 1 }],
    targets: [{ principal: "a", device: "d0", account_epoch: 1, identity: "i0", local: true }, { principal: "b", device: "b1", account_epoch: 2, identity: "i1" }],
    parts: [{ digest: "c".repeat(64), length: 2 }],
});

test("a control manifest names exactly one non-local device of the peer", () => {
    const m = manifest();
    validateManifest(m);
    assert.equal(controlTarget(m).device, "b1");
    assert.equal(expectedBinding(m, m.targets[1]).purpose, "media-key");
    const own = manifest();
    own.peer = "a"; own.rosters = [{ principal: "a", version: 1 }]; own.targets[1].principal = "a";
    validateManifest(own);
    const bad = {
        fanout: m => m.targets.push({ principal: "b", device: "b2", account_epoch: 1, identity: "i2" }),
        ownBesidePeer: m => { m.targets[1] = { principal: "a", device: "d1", account_epoch: 1, identity: "i3" }; },
        noTarget: m => { m.targets = m.targets.slice(0, 1); },
        reference: m => { m.reference = "msg"; },
        group: m => { m.scope = "group"; delete m.peer; m.conversation = "g"; m.revision = 1; m.epoch = 1; },
    };
    for (const [name, mutate] of Object.entries(bad)) {
        const x = manifest();
        mutate(x);
        assert.throws(() => validateManifest(x), undefined, name);
    }
});

test("control body: shape, expiry window and disposition", () => {
    const now = 1_800_000_000;
    const ok = { kind: "media-key", scope: { type: "channel", id: "42" }, epoch: 3, expires_at: now + 60, data: { key: "abc" } };
    assert.equal(validateControlSend(ok, now).kind, "media-key");
    for (const [name, body] of Object.entries({
        expired: { ...ok, expires_at: now },
        tooLong: { ...ok, expires_at: now + MAX_CONTROL_TTL + 1 },
        unknown: { ...ok, x: 1 },
        badKind: { ...ok, kind: "Media Key" },
        noScopeID: { ...ok, scope: { type: "channel", id: "" } },
        hugeData: { ...ok, data: "a".repeat(4096) },
        array: [1],
    })) assert.throws(() => validateControlSend(body, now), undefined, name);
    assert.equal(parseControlBody({ kind: "media-key", scope: { type: "call", id: "c" }, epoch: 0, expires_at: 5 }).epoch, 0);
    assert.equal(controlDisposition(ok, now), "delivered");
    assert.equal(controlDisposition({ ...ok, expires_at: now }, now), "expired");
    assert.equal(controlDisposition({ nope: 1 }, now), "invalid");
});

test("review b46: parity (case-sensitive names, safe epoch), expiry bound on receive, no data at rest", () => {
    const now = 1_800_000_000;
    for (const body of [
        { Kind: "media-key", scope: { type: "call", id: "c" }, epoch: 1, expires_at: now + 60 },
        { kind: "media-key", scope: { Type: "call", id: "c" }, epoch: 1, expires_at: now + 60 },
        { kind: "media-key", scope: { type: "call", id: "c" }, epoch: 2 ** 53, expires_at: now + 60 },
    ]) assert.throws(() => parseControlBody(body), undefined, JSON.stringify(body));
    const far = { kind: "media-key", scope: { type: "call", id: "c" }, epoch: 1, expires_at: now + MAX_CONTROL_TTL + 301 };
    assert.equal(controlDisposition(far, now), "invalid");
    const archived = controlArchiveBody({ kind: "media-key", scope: { type: "call", id: "c" }, epoch: 1, expires_at: 5, data: { key: "secret" } });
    assert.deepEqual(archived, { kind: "media-key", scope: { type: "call", id: "c" }, epoch: 1, expires_at: 5 });
});

test("review b7 P3-5: control handlers run serialized in commit order, never interleaved", async () => {
    const { serialDispatcher } = await import("../src/core/ratchet-consumer.js");
    const dispatch = serialDispatcher(), log = [];
    const slow = async v => { log.push(`a-start-${v}`); await new Promise(r => setTimeout(r, 20)); log.push(`a-end-${v}`); };
    const fast = async v => { log.push(`b-${v}`); };
    dispatch([slow, fast], 1);
    await dispatch([slow, fast], 2);
    assert.deepEqual(log, ["a-start-1", "a-end-1", "b-1", "a-start-2", "a-end-2", "b-2"]);
});

test("review b7 P3-1: shared Go/JS control vectors give the same disposition (raw text)", async () => {
    const { readFile } = await import("node:fs/promises");
    const vectors = JSON.parse(await readFile(new URL("../../internal/e2ee/admission/testdata/control-vectors.json", import.meta.url), "utf8"));
    assert.ok(vectors.length >= 20);
    for (const v of vectors) assert.equal(controlDisposition(v.body, v.now), v.want, v.name);
});

test("review b8 P3-2: a control is parsed once from its raw bytes; handlers and archive get that parse", async () => {
    const { readFile } = await import("node:fs/promises");
    const vectors = JSON.parse(await readFile(new URL("../../internal/e2ee/admission/testdata/control-vectors.json", import.meta.url), "utf8"));
    for (const v of vectors) {
        const judged = judgeControl(v.body, v.now);
        assert.equal(judged.status, v.want, v.name);
        if (v.want === "invalid") { assert.equal(judged.body, null, v.name); continue; }
        // What #emitControl hands out and what the archive keeps come from
        // this single parse (no JSON.stringify round trip, no second check).
        assert.equal(typeof judged.body, "object", v.name);
        assert.notEqual(controlArchiveBody(judged.body), null, v.name);
    }
    // The review repro: 1000 exponent literals pass the raw 4096-byte bound
    // (Go delivers) although JSON.stringify would expand them past it.
    const now = 1_800_000_000;
    const data = "[" + Array(1000).fill("1e9").join(",") + "]";
    const raw = `{"kind":"media-key","scope":{"type":"call","id":"c"},"epoch":1,"expires_at":${now + 60},"data":${data}}`;
    assert.equal(raw.length, 4096);
    const judged = judgeControl(raw, now);
    assert.equal(judged.status, "delivered");
    assert.equal(judged.body.data.length, 1000, "handlers receive the data");
    assert.ok(JSON.stringify(judged.body.data).length > 4096, "a re-check of the re-serialized body would have dropped it");
    assert.deepEqual(controlArchiveBody(judged.body), { kind: "media-key", scope: { type: "call", id: "c" }, epoch: 1, expires_at: now + 60 });
    const src = await readFile(new URL("../src/core/ratchet-consumer.js", import.meta.url), "utf8");
    assert.ok(!src.includes("parseControlBody("), "the consumer never re-parses a received control");
});

test("the frame rate-limit text matches noxa-netproto REQUEST_RATE_LIMIT_MESSAGE", async () => {
    const { readFile } = await import("node:fs/promises");
    const { REQUEST_RATE_LIMIT } = await import("../src/core/ratchet-consumer.js");
    const rs = await readFile(new URL("../../rust/crates/noxa-netproto/src/olm.rs", import.meta.url), "utf8");
    assert.ok(rs.includes(`pub const REQUEST_RATE_LIMIT_MESSAGE: &str = ${JSON.stringify(REQUEST_RATE_LIMIT)};`));
});
