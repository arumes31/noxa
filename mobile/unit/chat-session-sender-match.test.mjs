// A client message ID is unique per sender only: a message of another member
// that carries the same ID is a separate message, while the echo and the
// acknowledgement of an own message still merge into one row.
import test from "node:test";
import assert from "node:assert/strict";
import { ChatSession } from "../src/core/chat-session.js";
import { Msg } from "../src/core/frame.js";

class FakeConnection extends EventTarget {
    open = true;
    on(type, fn) { const f = e => fn(e.detail); this.addEventListener(String(type), f); return () => this.removeEventListener(String(type), f); }
    deliver(type, detail) { this.dispatchEvent(new CustomEvent(String(type), { detail })); }
    async request(type, body) { return { client_msg_id: body.client_msg_id, message_id: 3 }; }
    close() { this.open = false; }
}
const chat = (conn, data) => conn.deliver(Msg.Event, { type: "chat", data: { channel_id: 7, ...data } });

test("the same client message ID from another sender does not replace a message", () => {
    const conn = new FakeConnection();
    const session = new ChatSession(conn, {}, { client_id: "c", unique_id: "u", nickname: "me" });
    chat(conn, { id: 1, client_msg_id: "same", from_unique_id: "alice", from: "Alice" });
    chat(conn, { id: 2, client_msg_id: "same", from_unique_id: "bob", from: "Bob" });
    assert.deepEqual(session.messages.get(7).map(m => [m.id, m.fromUniqueID]), [[1, "alice"], [2, "bob"]]);
});

test("an own message stays one row over echo and acknowledgement", async () => {
    const conn = new FakeConnection();
    const session = new ChatSession(conn, {}, { client_id: "c", unique_id: "u", nickname: "me" });
    session.keys.set(7, new Map([[1, new Uint8Array(32)]]));
    session.current.set(7, 1);
    const sending = session.send(7, "hello", { clientMsgID: "mine" });
    chat(conn, { id: 2, client_msg_id: "mine", from_unique_id: "bob", from: "Bob" });
    await sending;
    chat(conn, { id: 3, client_msg_id: "mine", from_unique_id: "u", from: "me" });
    const list = session.messages.get(7);
    assert.deepEqual(list.map(m => [m.id, m.fromUniqueID]).sort(), [[2, "bob"], [3, "u"]]);
    assert.equal(list.find(m => m.id === 3).pending, false);
});
