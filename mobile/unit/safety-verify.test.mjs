import test from "node:test";
import assert from "node:assert/strict";
import { installFakeIndexedDB } from "./fake-idb.mjs";
installFakeIndexedDB();
const { Stores, putSealed, getSealed, currentFence } = await import("../src/core/db.js");
const { generateIdentity, keyFingerprint, toBase64 } = await import("../src/core/crypto.js");
const { signKeyRecord } = await import("../src/core/dm-trust.js");
const { DirectMessages, Trust } = await import("../src/core/direct.js");

const session = () => Object.assign(new EventTarget(), { conn: { open: true, send() {} }, identity: generateIdentity(), uniqueID: "me", deviceID: "me-device", nickname: "Me" });
const pem = b64 => `-----BEGIN PUBLIC KEY-----\n${b64}\n-----END PUBLIC KEY-----\n`;

test("a scan verifies only the identity whose fingerprint it compared (205)", async () => {
    const dm = new DirectMessages(session(), {}, { fence: await currentFence() });
    await dm.ready;
    const scanned = toBase64(generateIdentity().edPublic);
    const replacement = toBase64(generateIdentity().edPublic);
    await putSealed(Stores.pins, "peer", { signingKey: replacement, verified: false });
    // The scan compared the earlier identity; its replacement stays unverified.
    await assert.rejects(dm.setVerified("peer", true, { fingerprint: keyFingerprint(pem(scanned)) }), /identity changed/);
    assert.equal((await getSealed(Stores.pins, "peer")).verified, false);
    await dm.setVerified("peer", true, { fingerprint: keyFingerprint(pem(replacement)) });
    assert.equal((await getSealed(Stores.pins, "peer")).verified, true);
    // Without a fingerprint (the manual switch) the call is unchanged.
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
