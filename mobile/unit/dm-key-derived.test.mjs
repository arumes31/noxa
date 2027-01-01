// A contact whose unique ID is derived from its pinned signing key (a
// key-login account) can never be given another key by the server.
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { installFakeIndexedDB } from "./fake-idb.mjs";
installFakeIndexedDB();
const { Stores, openDB, run } = await import("../src/core/db.js");
const { DirectMessages } = await import("../src/core/direct.js");
const { generateIdentity, publicKeyPEM, toBase64 } = await import("../src/core/crypto.js");
const { keyCertifiesUID, parseKeyRecord, signKeyRecord, ed25519FromPEM } = await import("../src/core/dm-trust.js"); // gitleaks:allow (import name, not a secret)
const fixture = JSON.parse(readFileSync(new URL("./fixtures/interop.json", import.meta.url)));

const session = uid => Object.assign(new EventTarget(), { conn: { open: true, send() {} }, identity: generateIdentity(), uniqueID: uid, deviceID: uid + "-dev", nickname: uid });

test("keyCertifiesUID matches the Go key-derived unique ID", () => {
    assert.equal(keyCertifiesUID(ed25519FromPEM(fixture.public_key_pem), fixture.unique_id), true);
    assert.equal(keyCertifiesUID(generateIdentity().edPublic, fixture.unique_id), false);
    assert.equal(keyCertifiesUID(null, fixture.unique_id), false);
});

async function lookups(uid, first) {
    const dm = new DirectMessages(session("me-" + Math.random().toString(36).slice(2)));
    let record = first;
    dm.conn.request = async () => ({ unique_id: uid, public_key: record, devices: [] });
    assert.equal((await dm.devicesOf(uid)).trust, "ok");
    const other = generateIdentity();
    record = signKeyRecord(uid, other.xPublic, other.edSecret);
    return { dm, entry: await dm.devicesOf(uid, { refresh: true }), other };
}

test("a key-derived contact refuses a substituted key without a change prompt", async () => {
    const { dm, entry } = await lookups(fixture.unique_id, fixture.key_record);
    assert.equal(entry.trust, "unavailable");
    await assert.rejects(dm.trustNewIdentity(fixture.unique_id, generateIdentity().edPublic), /cannot be replaced/);
});

test("a password-account contact keeps the confirmable change", async () => {
    const owner = generateIdentity();
    const { entry } = await lookups("password-peer", signKeyRecord("password-peer", owner.xPublic, owner.edSecret));
    assert.equal(entry.trust, "changed");
});

test("a saved key that cannot be read is never replaced", async () => {
    const owner = generateIdentity(), uid = "unreadable-peer";
    const { dm, other } = await lookups(uid, signKeyRecord(uid, owner.xPublic, owner.edSecret));
    const db = await openDB();
    const stored = await run(db, Stores.pins, "readonly", s => s.get(uid));
    const damaged = { ...stored, sealed: stored.sealed.map(b => b ^ 1) };
    await run(db, Stores.pins, "readwrite", s => s.put(damaged, uid));
    dm.directory.clear();
    const blocked = await dm.devicesOf(uid);
    assert.deepEqual([blocked.trust, blocked.damaged, blocked.devices], ["changed", true, []]);
    await assert.rejects(dm.setVerified(uid, true, { signingKey: other.edPublic }), { code: "pin_unreadable" });
    assert.equal(await run(db, Stores.pins, "readonly", s => s.get(uid)), damaged, "nothing was written over it");
    // Readable again, it still tells the key of the server from the saved one.
    await run(db, Stores.pins, "readwrite", s => s.put(stored, uid));
    const changed = await dm.devicesOf(uid, { refresh: true });
    assert.deepEqual([changed.trust, changed.damaged], ["changed", undefined]);

    // Damaged for good: only the key that the user compared may take its place.
    await run(db, Stores.pins, "readwrite", s => s.put(damaged, uid));
    assert.equal((await dm.trustNewIdentity(uid, owner.edPublic)).trust, "changed", "the server names another key");
    const confirmed = await dm.trustNewIdentity(uid, other.edPublic);
    assert.deepEqual([confirmed.trust, confirmed.restored], ["ok", true], "its devices have to be checked again");

    // A store that does not answer says nothing about the record.
    const get = crypto.subtle.decrypt;
    crypto.subtle.decrypt = async () => { throw new Error("busy"); };
    try {
        await assert.rejects(dm.devicesOf(uid, { refresh: true }), { code: "pin_unreadable" });
        await assert.rejects(dm.trustNewIdentity(uid, other.edPublic), { code: "pin_unreadable" });
    } finally {
        crypto.subtle.decrypt = get;
    }
    db.close();
});

test("a damaged pin is restored only by the key that the ID is derived from", async () => {
    const uid = fixture.unique_id, other = generateIdentity(), phone = generateIdentity();
    const session1 = session("me-restore"), db = await openDB();
    let record = fixture.key_record, devices = [];
    session1.conn.request = async () => ({ unique_id: uid, public_key: record, devices });
    const open = () => new DirectMessages(session1);
    const damage = async () => {
        const stored = await run(db, Stores.pins, "readonly", s => s.get(uid));
        const damaged = { ...stored, sealed: stored.sealed.map(b => b ^ 1) };
        await run(db, Stores.pins, "readwrite", s => s.put(damaged, uid));
        return damaged;
    };
    assert.equal((await open().devicesOf(uid)).trust, "ok");
    const damaged = await damage();

    // Another key for an ID that was proven to be derived: no question, no way to accept it.
    record = signKeyRecord(uid, other.xPublic, other.edSecret);
    const refused = await open().devicesOf(uid);
    assert.deepEqual([refused.trust, refused.damaged, refused.offeredKey], ["unavailable", undefined, undefined]);
    await assert.rejects(open().trustNewIdentity(uid, other.edPublic), /cannot be replaced/);
    assert.equal(await run(db, Stores.pins, "readonly", s => s.get(uid)), damaged, "nothing was written over it");

    // The right key comes back without a question, but its devices count as new.
    record = fixture.key_record;
    const first = ed25519FromPEM(fixture.public_key_pem);
    devices = [{ device_id: "desk", kind: "desktop", first_device: true, ed25519_public_key: fixture.public_key_pem, x25519_public_key: toBase64(parseKeyRecord(record, uid).encryptionKey) },
        { device_id: "stranger", kind: "web", ed25519_public_key: publicKeyPEM(phone.edPublic), x25519_public_key: toBase64(phone.xPublic) }];
    const dm = open(), restored = await dm.devicesOf(uid);
    assert.deepEqual([restored.trust, restored.restored, restored.verified], ["ok", true, false]);
    assert.deepEqual(restored.signingKey, first);
    assert.deepEqual(restored.newDevices.map(d => d.deviceID), ["desk"]);
    assert.deepEqual((await open().devicesOf(uid)).newDevices.map(d => d.deviceID), ["desk"], "also after a restart");
    await dm.acknowledgeDevices(uid, restored);
    const known = await open().devicesOf(uid);
    assert.deepEqual([known.restored, known.newDevices], [false, []]);

    // No contact can reach the note that the ID was proven.
    const note = `proven\0${uid}`, before = await run(db, Stores.pins, "readonly", s => s.get(note));
    assert.ok(before);
    await assert.rejects(dm.devicesOf(note), /invalid contact ID/);
    await assert.rejects(dm.trustNewIdentity(note, other.edPublic), /invalid contact ID/);
    assert.equal(await run(db, Stores.pins, "readonly", s => s.get(note)), before);
    db.close();
});
