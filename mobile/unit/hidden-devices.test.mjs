// A device this account once verified never vanishes silently: not when the
// server leaves it out of the device list, out of both lists, lists it with
// another key or keeps its revocation to itself.
import test from "node:test";
import assert from "node:assert/strict";
import { installFakeIndexedDB } from "./fake-idb.mjs";
installFakeIndexedDB();
const { Stores, getSealed, openDB, run } = await import("../src/core/db.js");
const { ProtocolError } = await import("../src/core/connection.js");
const { DirectMessages } = await import("../src/core/direct.js");
const { deviceKeyClaimTranscript, generateIdentity, keyClaimRef, keyFingerprint, publicKeyPEM, sign, toBase64 } = await import("../src/core/crypto.js");
const { approvalTranscript, revocationTranscript, signKeyRecord } = await import("../src/core/dm-trust.js");
const { linkBindingTranscript } = await import("../src/core/link-binding.js");
const { checkedDevices, endorseDevice, newWarnings, numberOf, revokeDevice } = await import("../src/core/devices.js");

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
        if (server.refuses) throw server.refuses;
        return { action: request.action };
    } };
    const session = Object.assign(new EventTarget(), { conn, identity: phone, uniqueID: uid, deviceID: "phone", nickname: "me" });
    const open = () => new DirectMessages(session, meta);
    const drop = (from, id) => { server[from] = server[from].filter(d => d.device_id !== id); };
    return { uid, desktop, tablet, server, session, open, drop };
}
const reasons = async (dm, list) => (await dm.hiddenDevices(list)).map(d => `${d.device_id}:${d.reason}`);

test("a device missing from one list or from both is shown, also after a restart", async () => {
    const { server, open, drop } = account();
    const dm = open();
    assert.deepEqual(await reasons(dm, server.list), []);
    drop("list", "tablet");
    assert.deepEqual(await reasons(dm, server.list), ["tablet:directory"]);
    drop("directory", "tablet");
    assert.deepEqual(await reasons(dm, server.list), ["tablet:gone"]);
    assert.deepEqual(await reasons(open(), server.list), ["tablet:gone"]);
    // A list that calls it revoked proves nothing.
    assert.deepEqual(await reasons(dm, [...server.list, { device_id: "tablet", revoked_at: 5 }]), ["tablet:gone"]);
});

test("a device that comes back with another key is shown", async () => {
    const { server, open, drop } = account();
    const dm = open();
    await dm.devicesOf(dm.ownUID);
    const other = generateIdentity();
    const list = server.list.map(d => d.device_id === "tablet" ? { ...d, ed25519_public_key: publicKeyPEM(other.edPublic), x25519_public_key: toBase64(other.xPublic) } : d);
    // Only the UI can tell whether it rendered the warning in a checked row.
    assert.deepEqual(await reasons(dm, list), ["tablet:directory"]);
    assert.equal(checkedDevices(await dm.devicesOf(dm.ownUID), list).find(d => d.device_id === "tablet").otherKey, true);
    drop("directory", "tablet");
    assert.deepEqual(await reasons(dm, list), ["tablet:rekeyed"]);
});

test("the account's own desktops and a server that shares no keys do not warn", async () => {
    const { server, open } = account();
    const dm = open();
    await dm.devicesOf(dm.ownUID);
    assert.deepEqual(await reasons(dm, server.list.filter(d => d.device_id !== "desk").map(d => ({ device_id: d.device_id }))), []);
});

test("a revocation signed on another device ends the warning, a withheld or forged one does not", async () => {
    const { uid, desktop, tablet, server, open, drop } = account();
    const dm = open();
    await dm.devicesOf(uid);
    drop("list", "tablet");
    drop("directory", "tablet");
    assert.deepEqual(await reasons(dm, server.list), ["tablet:gone"], "withheld");
    const [pem, x] = [publicKeyPEM(tablet.edPublic), toBase64(tablet.xPublic)];
    const revocation = key => [{ device_id: "tablet", ed25519_public_key: pem, x25519_public_key: x, signer_device_id: "desk", signed_at: 9, reason: "user",
        signature: toBase64(sign(revocationTranscript(uid, "desk", "tablet", pem, x, 9, "user"), key.edSecret)) }];
    server.revocations = revocation(generateIdentity());
    assert.deepEqual(await reasons(dm, server.list), ["tablet:gone"], "forged");
    server.revocations = revocation(desktop);
    assert.deepEqual(await reasons(dm, server.list), []);
    server.revocations = [];
    assert.deepEqual(await reasons(open(), server.list), [], "recorded for good");
});

test("revoking a hidden device cuts it off here even when the server refuses", async () => {
    const { uid, server, session, open, drop } = account();
    const dm = open();
    await dm.devicesOf(uid);
    drop("list", "tablet");
    const [hidden] = await dm.hiddenDevices(server.list);
    server.refuses = new Error("device not found");
    await assert.rejects(revokeDevice(session, hidden, dm), { code: "revoke_refused" });
    assert.equal(server.requests[0].signature.length, 88, "signed over the verified keys, so that contacts can check it");
    assert.deepEqual((await dm.devicesOf(uid)).devices.map(d => d.deviceID), ["desk", "phone"], "the directory still has it, but nothing is sealed to it");
    assert.deepEqual(await reasons(open(), server.list), []);
});

test("a confirmed device is stored unless the server plainly refuses", async () => {
    const { uid, server, session, open } = account();
    const dm = open();
    await dm.devicesOf(uid);
    const laptop = generateIdentity(), pem = publicKeyPEM(laptop.edPublic), x = toBase64(laptop.xPublic);
    const target = { device_id: "laptop", name: "Laptop", ed25519_public_key: pem, x25519_public_key: x, key_claim: toBase64(sign(deviceKeyClaimTranscript(keyClaimRef(uid), pem, x), laptop.edSecret)) };
    const without = server.list;
    server.list = [...without, target];
    const number = await numberOf(session, target), confirm = () => endorseDevice(session, target, number, device => dm.rememberDevices([device]));
    server.refuses = new ProtocolError({ code: 403, message: "not now" });
    await assert.rejects(confirm(), /not now/);
    assert.deepEqual(await reasons(dm, without), [], "it never became a confirmed device");
    server.refuses = new Error("request timed out");
    await assert.rejects(confirm(), /timed out/);
    assert.deepEqual(await reasons(open(), without), ["laptop:gone"], "the server may have taken the signature and hide the device");
});

test("without the directory a missing device counts neither as gone nor as surely reached", async () => {
    const { uid, server, session, open, drop } = account(), ask = session.conn.request;
    await open().devicesOf(uid);
    drop("list", "tablet");
    session.conn.request = async (type, request) => { if (!request.action) throw new Error("request timed out"); return ask(type, request); };
    assert.deepEqual(await reasons(open(), server.list), ["tablet:unclear"]);
    const offline = open();
    offline.devicesOf = async () => ({ devices: [], trust: "unavailable" });
    assert.deepEqual(await reasons(offline, server.list), ["tablet:unclear"]);
});

test("a warning is told when it is new and again after a week", () => {
    const week = 7 * 86400, phone = { ed25519_public_key: "A", reason: "gone" }, rekeyed = { ...phone, reason: "rekeyed" };
    const first = newWarnings({}, [phone], 1000);
    assert.deepEqual(first, { "A gone": 1000 });
    assert.equal(newWarnings(first, [phone], 999 + week), null);
    assert.deepEqual(newWarnings(first, [phone, rekeyed], 2000), { "A gone": 1000, "A rekeyed": 2000 });
    assert.deepEqual(newWarnings(first, [phone], 1000 + week), { "A gone": 1000 + week });
    assert.deepEqual(newWarnings(first, [phone], 500), { "A gone": 500 }, "the clock was wrong before");
    assert.equal(newWarnings(first, [], 2000), null);
});

test("a record that cannot be read is reported and never replaced", async () => {
    const { uid, server, open } = account();
    const dm = open();
    await dm.devicesOf(uid);
    const key = `known-devices\0${uid}`;
    assert.equal((await getSealed(Stores.pins, key)).length, 1);
    await assert.rejects(dm.devicesOf(key), /invalid contact ID/, "no contact can reach the record");
    const db = await openDB();
    const broken = { iv: new Uint8Array(12), data: new Uint8Array(32) };
    await run(db, Stores.pins, "readwrite", store => store.put(broken, key));
    await assert.rejects(open().hiddenDevices(server.list));
    assert.deepEqual(await run(db, Stores.pins, "readonly", store => store.get(key)), broken);
});

test("a contact's new device, or a known one with another key, is told until the user dismisses it", async () => {
    const { session, open } = account(), ask = session.conn.request;
    const bob = generateIdentity(), pem = publicKeyPEM(bob.edPublic), x = toBase64(bob.xPublic);
    const web = id => {
        const key = generateIdentity(), ed = publicKeyPEM(key.edPublic), kx = toBase64(key.xPublic);
        return { device_id: id, kind: "web", ed25519_public_key: ed, x25519_public_key: kx, approved_by: "bob-desk",
            approval_signature: toBase64(sign(approvalTranscript("bob", "bob-desk", ed, kx), bob.edSecret)) };
    };
    let extra = [web("bob-web")];
    session.conn.request = async (type, request) => request.unique_id !== "bob" ? ask(type, request) : { unique_id: "bob",
        public_key: signKeyRecord("bob", bob.xPublic, bob.edSecret),
        devices: [{ device_id: "bob-desk", kind: "desktop", ed25519_public_key: pem, x25519_public_key: x, first_device: true }, ...extra] };
    const dm = open(), told = async () => (await dm.devicesOf("bob", { refresh: true })).newDevices.map(d => d.deviceID);
    assert.deepEqual(await told(), [], "the first list is taken as it is");
    extra = [web("bob-web")];
    assert.deepEqual(await told(), ["bob-web"], "same ID, another key");
    const shown = await dm.devicesOf("bob");
    extra = [...extra, web("bob-phone")];
    assert.deepEqual(await told(), ["bob-web", "bob-phone"]);
    dm.directory.clear();
    await dm.acknowledgeDevices("bob", { ...shown, signingKey: generateIdentity().edPublic });
    assert.deepEqual(await told(), ["bob-web", "bob-phone"], "of another identity");
    dm.directory.clear();
    await dm.acknowledgeDevices("bob", shown);
    assert.deepEqual(await told(), ["bob-phone"], "only what was shown is dismissed");
});
