// A channel message queued before its chat key arrived is flushed again when
// a key of that channel arrives; keys of other channels start no flush.
import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs/promises";
import vm from "node:vm";
import { ChatSession } from "../src/core/chat-session.js";
import { generateIdentity } from "../src/core/crypto.js";

class FakeConnection extends EventTarget {
    open = true;
    on(type, fn) { const f = e => fn(e.detail); this.addEventListener(String(type), f); return () => this.removeEventListener(String(type), f); }
    close() { this.open = false; }
}

test("the page flushes the outbox when the key of a waiting channel message arrives", async () => {
    let flushes = 0;
    class DirectMessages extends EventTarget { ready = Promise.resolve(); async importHistory() {} close() {} }
    class Empty extends EventTarget { async refresh() {} close() {} }
    const none = () => {};
    const sources = {
        "./core/chat-session.js": { ChatSession },
        "./core/direct.js": { DirectMessages }, "./core/calls.js": { Calls: Empty }, "./core/groups.js": { Groups: Empty }, "./core/voice.js": { Voice: Empty },
        "./core/connection.js": { Connection: { open: async () => new FakeConnection() } },
        "./core/reconnect-hint.js": { noteShutdownJitter() {}, clearShutdownJitter() {}, takeShutdownJitterMs: () => 0 },
        "./core/frame.js": { Msg: {} }, "./core/olm-directory.js": { signBundle: () => ({}) }, "./core/olm-reset.js": { signReset: () => ({}) },
        "./core/link-binding.js": { verifyLinkBinding: () => "", announcedBinding: () => "" }, "./core/dm-trust.js": { signKeyRecord: () => "" },
        "./core/ratchet-consumer.js": { RatchetConsumer: class {}, connectionTransport: () => ({}) }, "./core/crypto.js": { generateIdentity },
        "./core/device.js": { signIn: async () => ({ unique_id: "alice", device_id: "phone", client_id: "c1" }) },
        "./core/identity-store.js": { assertIdentityFence: none, beginIdentity: none, clearIdentity: none, loadIdentity: none, saveIdentity: none, updateMeta: none },
        "./core/outbox.js": { enqueue: none, flush: async () => { flushes++; }, showPending: async () => {}, waitingCount: async () => 0 },
        "./core/push.js": { announceRead: none, closeAllNotifications: none, closeNotifications: none, dropPushSubscription: none, reportVisibility: none, setBadge: none, syncPush: async () => ({}) },
        "./core/settings.js": { get: () => [] }, "./core/servers.js": { addServer: () => [] },
        "./notifier.js": { notifier: { install() {}, decide() { return { count: true }; }, read() {} } },
        "./core/conversation-prefs.js": { activityShared: () => false, isMuted: () => false, syncMuted: () => {}, watchCallLog: () => {}, resetCallLog: () => {} },
        "./core/saved.js": { SavedMessages: class extends EventTarget {} },
    };
    const context = vm.createContext({ EventTarget, CustomEvent, setTimeout, clearTimeout, clearInterval, console });
    const mod = new vm.SourceTextModule(await fs.readFile(new URL("../src/app.js", import.meta.url), "utf8"), { context });
    await mod.link(spec => new vm.SyntheticModule(Object.keys(sources[spec]), function () { for (const [k, v] of Object.entries(sources[spec])) this.setExport(k, v); }, { context }));
    await mod.evaluate();
    const session = await mod.namespace.connect();
    await new Promise(r => setTimeout(r, 20));
    const keyArrives = scope => session.dispatchEvent(new CustomEvent("keys", { detail: { scope } }));
    const started = flushes;
    keyArrives(7);
    assert.equal(flushes, started, "nothing waits: no flush");
    session.showQueued(7, { clientMsgID: "waiting", text: "hello", sentAt: 1 });
    keyArrives(8);
    assert.equal(flushes, started, "another channel's key");
    keyArrives(7);
    assert.equal(flushes, started + 1);
    session.close();
});
