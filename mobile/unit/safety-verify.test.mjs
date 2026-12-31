import test from "node:test";
import assert from "node:assert/strict";
import { installFakeIndexedDB } from "./fake-idb.mjs";
installFakeIndexedDB();
const { Stores, putSealed, getSealed, currentFence } = await import("../src/core/db.js");
const { generateIdentity, toBase64 } = await import("../src/core/crypto.js");
const { signKeyRecord } = await import("../src/core/dm-trust.js");
const { DirectMessages, Trust } = await import("../src/core/direct.js");

const session = () => Object.assign(new EventTarget(), { conn: { open: true, send() {} }, identity: generateIdentity(), uniqueID: "me", deviceID: "me-device", nickname: "Me" });

test("a comparison verifies only the identity it was made with (205)", async () => {
    const dm = new DirectMessages(session(), {}, { fence: await currentFence() });
    await dm.ready;
    const scanned = generateIdentity().edPublic;
    const replacement = generateIdentity().edPublic;
    await putSealed(Stores.pins, "peer", { signingKey: toBase64(replacement), verified: false });
    // The scan compared the earlier identity; its replacement stays unverified.
    await assert.rejects(dm.setVerified("peer", true, { signingKey: scanned }), /identity changed/);
    assert.equal((await getSealed(Stores.pins, "peer")).verified, false);
    await dm.setVerified("peer", true, { signingKey: replacement });
    assert.equal((await getSealed(Stores.pins, "peer")).verified, true);
    // Verifying needs the compared key; taking it back does not.
    await assert.rejects(dm.setVerified("peer", true), /identity changed/);
    await dm.setVerified("peer", false);
    assert.equal((await getSealed(Stores.pins, "peer")).verified, false);
    dm.close();
});

test("a contact's changed key is offered for comparison but not trusted", async () => {
    const dm = new DirectMessages(session(), {}, { fence: await currentFence() });
    await dm.ready;
    const [old, fresh] = [generateIdentity(), generateIdentity()];
    // Real encryption key, foreign signature: the server's own record.
    const record = signKeyRecord("peer", old.xPublic, fresh.edSecret);
    dm.conn.request = async () => ({ unique_id: "peer", public_key: record, devices: [] });
    await putSealed(Stores.pins, "peer", { signingKey: toBase64(old.edPublic), verified: true, devices: [] });
    const entry = await dm.devicesOf("peer");
    assert.equal(entry.trust, Trust.changed);
    assert.equal(entry.signingKey, undefined);
    assert.deepEqual(entry.offeredKey, fresh.edPublic);
    assert.equal(entry.verified, false);
    assert.equal((await getSealed(Stores.pins, "peer")).verified, false);
    dm.close();
});

test("a confirmation stays visible and can be taken back while the identity is unavailable", async () => {
    const dm = new DirectMessages(session(), {}, { fence: await currentFence() });
    await dm.ready;
    dm.conn.request = async () => ({ unique_id: "peer", public_key: "", devices: [] });
    await putSealed(Stores.pins, "peer", { signingKey: toBase64(generateIdentity().edPublic), verified: true, devices: [] });
    const entry = await dm.devicesOf("peer");
    assert.equal(entry.trust, Trust.unavailable);
    assert.equal(entry.verified, true);
    await dm.setVerified("peer", false);
    assert.equal((await dm.devicesOf("peer")).verified, false);
    assert.equal((await getSealed(Stores.pins, "peer")).verified, false);
    dm.close();
});
