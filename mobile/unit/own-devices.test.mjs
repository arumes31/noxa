// What this device does when the server's device list and the signed device
// directory of the same account disagree: only the signed keys count.
import test from "node:test";
import assert from "node:assert/strict";
import { installFakeIndexedDB } from "./fake-idb.mjs";
installFakeIndexedDB();
const { DirectMessages } = await import("../src/core/direct.js");
const { fromBase64, generateIdentity, keyFingerprint, publicKeyPEM, sign, toBase64 } = await import("../src/core/crypto.js");
const { approvalTranscript, revocationTranscript, signKeyRecord } = await import("../src/core/dm-trust.js");
const { linkBindingTranscript } = await import("../src/core/link-binding.js");
const { checkedDevices, isThisDevice, needsConfirmation, numberOf, revokeDevice } = await import("../src/core/devices.js");
const { verifySignature } = await import("../src/core/olm-keys.js");

const BINDING = "tls-sha256:" + "ab".repeat(32);
let n = 0;

/** This phone, its account's desktop and a tablet the phone confirmed. */
function account() {
    const uid = "alice" + ++n, desktop = generateIdentity(), phone = generateIdentity(), tablet = generateIdentity();
    const entry = (id, key, approver) => ({ device_id: id, kind: "web", ed25519_public_key: publicKeyPEM(key.edPublic), x25519_public_key: toBase64(key.xPublic),
        ...(approver ? { approved_by: approver[0], approval_signature: toBase64(sign(approvalTranscript(uid, approver[0], publicKeyPEM(key.edPublic), toBase64(key.xPublic)), approver[1].edSecret)) } : { first_device: true }) });
    const server = {
        list: [], revocations: [], refuses: "", requests: [],
        directory: [entry("desk", desktop), entry("phone", phone, ["desk", desktop]), entry("tablet", tablet, ["phone", phone])],
    };
    server.list = server.directory.map(d => ({ ...d, name: d.device_id, current: d.device_id === "phone", confirmed: true }));
    const statement = toBase64(sign(linkBindingTranscript(uid, "desk", publicKeyPEM(phone.edPublic), toBase64(phone.xPublic), BINDING), desktop.edSecret));
    const meta = { linkBinding: { binding: BINDING, signature: statement, approverDeviceID: "desk", approverKey: publicKeyPEM(desktop.edPublic), principal: uid },
        bindingAnchor: keyFingerprint(publicKeyPEM(desktop.edPublic)) };
    const conn = { open: true, send() {}, request: async (_type, request) => {
        if (!request.action) return { unique_id: uid, public_key: signKeyRecord(uid, desktop.xPublic, desktop.edSecret), devices: server.directory, revocations: server.revocations };
        if (request.action === "list") return { action: "list", devices: server.list };
        server.requests.push(request);
        if (server.refuses) throw new Error(server.refuses);
        return { action: request.action };
    } };
    const session = Object.assign(new EventTarget(), { conn, identity: phone, uniqueID: uid, deviceID: "phone", nickname: "me" });
    const open = () => new DirectMessages(session, meta);
    const relist = key => { server.list = server.list.map(d => d.device_id === "tablet" ? { ...d, ed25519_public_key: publicKeyPEM(key.edPublic), x25519_public_key: toBase64(key.xPublic) } : d); };
    const signedFor = (request, key) => verifySignature(fromBase64(request.signature),
        revocationTranscript(uid, "phone", "tablet", publicKeyPEM(key.edPublic), toBase64(key.xPublic), request.revoked_at, "user"), phone.edPublic);
    return { uid, desktop, phone, tablet, entry, server, session, open, relist, signedFor };
}
const rows = async (dm, server) => checkedDevices(await dm.devicesOf(dm.ownUID, { refresh: true }), server.list);

test("the number and the revocation belong to the signed key when the server lists another", async () => {
    const { uid, tablet, server, session, open, relist, signedFor } = account();
    const dm = open(), listed = generateIdentity();
    relist(listed);
    const row = (await rows(dm, server)).find(d => d.device_id === "tablet");
    assert.equal(row.otherKey, true);
    assert.equal(needsConfirmation(row), false, "never offered for confirmation");
    assert.equal(await numberOf(session, row), await numberOf(session, { ed25519_public_key: publicKeyPEM(tablet.edPublic) }));
    // A server that holds the other key cannot accept this signature.
    server.refuses = "the device revocation signature is invalid";
    await assert.rejects(revokeDevice(session, row, dm), { code: "revoke_refused" });
    assert.equal(signedFor(server.requests[0], tablet), true);
    assert.equal(signedFor(server.requests[0], listed), false);
    // Nothing is sealed to it any more, also under another ID (the approval names none).
    server.directory = server.directory.map(d => d.device_id === "tablet" ? { ...d, device_id: "tablet-2" } : d);
    assert.deepEqual((await open().devicesOf(uid, { refresh: true })).devices.map(d => d.deviceID), ["desk", "phone"]);
});

test("nothing is revoked when the keys are no longer the ones that were shown", async () => {
    const { phone, server, session, open, relist } = account();
    const dm = open(), swapped = generateIdentity(), id = device => device.device_id === "tablet";
    const verified = (await rows(dm, server)).find(id);
    // The verified entry changed.
    const pem = publicKeyPEM(swapped.edPublic), x = toBase64(swapped.xPublic), before = server.directory;
    const approval_signature = toBase64(sign(approvalTranscript(dm.ownUID, "phone", pem, x), phone.edSecret));
    server.directory = before.map(d => id(d) ? { ...d, ed25519_public_key: pem, x25519_public_key: x, approval_signature } : d);
    await assert.rejects(revokeDevice(session, verified, dm), { code: "keys_changed" });
    // There is no verified entry, only the server's list.
    server.directory = before.filter(d => !id(d));
    const unverified = (await rows(dm, server)).find(id);
    assert.equal(unverified.confirmed, false);
    relist(swapped);
    await assert.rejects(revokeDevice(session, unverified, dm), { code: "keys_changed" });
    assert.equal(server.requests.length, 0);
});

test("an ordinary revocation is signed, and kept even if the server hides it", async () => {
    const { uid, tablet, server, session, open, signedFor } = account();
    const dm = open(), row = (await rows(dm, server)).find(d => d.device_id === "tablet");
    assert.equal(row.otherKey, false);
    server.refuses = "busy";
    await assert.rejects(revokeDevice(session, row, dm), error => !error.code && /busy/.test(error.message));
    assert.equal((await dm.devicesOf(uid, { refresh: true })).devices.length, 3, "a failed one changes nothing");
    server.refuses = "";
    await revokeDevice(session, row, dm);
    assert.equal(signedFor(server.requests[1], tablet), true);
    assert.deepEqual((await open().devicesOf(uid)).devices.map(d => d.deviceID), ["desk", "phone"]);
});

test("this device listed a second time under another name is never revoked", async () => {
    const { uid, desktop, phone, entry, server, session, open } = account();
    const dm = open(), again = entry("unknown-pc", phone, ["desk", desktop]);
    server.directory.push(again);
    server.list.push({ ...again, name: "Unknown PC", confirmed: true });
    const row = (await rows(dm, server)).find(d => d.device_id === "unknown-pc");
    assert.equal(isThisDevice(session, row), true);
    assert.equal(isThisDevice(session, (await rows(dm, server)).find(d => d.device_id === "tablet")), false);
    await assert.rejects(revokeDevice(session, row, dm), { code: "own_device" });
    // Nor under its own ID with another key.
    await assert.rejects(revokeDevice(session, { ...server.list.find(d => d.device_id === "tablet"), device_id: "phone" }, null), { code: "own_device" });
    assert.equal(server.requests.length, 0);
    assert.ok((await open().devicesOf(uid, { refresh: true })).devices.some(d => d.deviceID === "phone"), "not blocked here");
});

test("a second computer shares the account's key, so it is only signed out, never reported as cut off", async () => {
    const { uid, desktop, entry, server, session, open } = account();
    const dm = open(), laptop = entry("laptop", desktop, ["desk", desktop]);
    const ids = async () => (await open().devicesOf(uid, { refresh: true })).devices.map(d => d.deviceID);
    server.directory.push(laptop);
    server.list.push({ ...laptop, name: "Laptop", confirmed: true });
    const row = (await rows(dm, server)).find(d => d.device_id === "laptop");
    server.refuses = "busy";
    await assert.rejects(revokeDevice(session, row, dm), error => error.code === "revoke_shared" && /busy/.test(error.message));
    // The server says yes and goes on listing it.
    server.refuses = "";
    await assert.rejects(revokeDevice(session, row, dm), { code: "revoke_shared" });
    assert.deepEqual(await ids(), ["desk", "phone", "tablet", "laptop"], "the account's key is not blocked");
    server.directory = server.directory.filter(d => d.device_id !== "laptop");
    await revokeDevice(session, row, dm);
    assert.deepEqual(await ids(), ["desk", "phone", "tablet"]);
});
