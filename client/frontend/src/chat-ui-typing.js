import { sessionUserID } from "./session-identity.js";
import { captureScope, scopeIsCurrent } from "./scoped-actions.js";
import { t } from "./i18n.js";
import { V, $, app, view, typers, startTypingSweep, readSendScope } from "./chat-ui.js";
import { activeKey, activeChannelID } from "./chat-ui-helpers.js";
import { sendChatSignal } from "./chat-ui-live.js";

let typingSentAt = 0; // last outgoing ping (throttle)
let typingScope = ""; // scope of that ping, so a scope switch re-pings at once
let typingIdle = null; // idle timer that ends the local composing session
let typingDebounce = null;

// ---------------------------------------------------------------------------
// Typing indicators (120)
// ---------------------------------------------------------------------------
// Wire contract (internal/server/chatx.go handleTyping / typingEvent):
//   send    App.SendTyping(channelID int64, toUniqueID string) -> error string
//           MsgTyping{channel_id, to_unique_id}; exactly one is set, neither
//           set = global scope.
//   receive event envelope {type:"typing", data:{client_id, unique_id,
//           nickname, channel_id}}
// Two consequences of that shape, both handled below. A channel/global relay
// reaches the SENDER too, so an event carrying my own identity is dropped.
// And the event has no to_unique_id: a DM indicator carries channel_id 0 and
// is therefore indistinguishable from a global one, so it lands on the global
// scope — the person who sees it is the DM recipient either way.
// There is no stop message: the relay is fire-and-forget, so the sender pings
// while composing and every receiver expires the entry on its own.

const TYPING_DEBOUNCE_MS = 300;
const TYPING_PING_MS = 2000; // matches the server's per-scope throttle
const TYPING_TTL_MS = 4500; // must exceed the ping interval or it flickers
const TYPING_IDLE_MS = 3000;

// typingScopeOf returns [channelID, toUniqueID] for the active view.
function typingScopeOf() {
    if (view.kind === "dm") return [0, view.uid];
    if (view.kind === "global") return [0, ""];
    return [activeChannelID() || 0, ""];
}

// resetTypingOut ends the local composing session: the next keystroke pings
// immediately instead of waiting out the throttle. Called on send, on blur,
// on an emptied input, on a scope switch and on idle (120).
function resetTypingOut() {
    typingSentAt = 0;
    typingScope = "";
    if (typingIdle) {
        clearTimeout(typingIdle);
        typingIdle = null;
    }
    if (typingDebounce) {
        clearTimeout(typingDebounce);
        typingDebounce = null;
    }
}

// noteTyping pings the relay while the user composes. An empty input is not
// typing, and the ping is throttled so a fast typist sends one frame per
// TYPING_PING_MS rather than one per keystroke.
function noteTyping() {
    if (!$("chat-text").value.trim()) {
        resetTypingOut();
        return;
    }
    const captured = captureScope(readSendScope);
    const [chID, uid] = typingScopeOf();
    const send = () => {
        if (!scopeIsCurrent(captured, readSendScope)) return;
        typingDebounce = null;
        const scope = chID + "|" + uid;
        const now = Date.now();
        if (scope !== typingScope || now - typingSentAt >= TYPING_PING_MS) {
            typingScope = scope;
            typingSentAt = now;
            void sendChatSignal(() => app().SendTypingForTab(captured.tabID, chID, uid));
        }
    };
    if (!typingDebounce) typingDebounce = setTimeout(send, TYPING_DEBOUNCE_MS);
    if (typingIdle) clearTimeout(typingIdle);
    typingIdle = setTimeout(resetTypingOut, TYPING_IDLE_MS);
}

// onTyping records one relayed indicator, keyed exactly on the scope the
// event carries: its channel_id, or the sender's DM when it is direct.
export function onTyping(d) {
    const st = V().state;
    const uid = d.unique_id || "";
    if (!uid || uid === sessionUserID(st) || d.client_id === st.myClientID) return;
    // A relay addressed to this user carries direct: true and belongs to that
    // DM; older servers omit it, which keeps the indicator in the global scope.
    const key = d.direct ? "dm:" + uid : "ch:" + (Number(d.channel_id) || 0);
    if (!typers.has(key)) typers.set(key, new Map());
    typers.get(key).set(uid, { nick: d.nickname || uid, expires: Date.now() + TYPING_TTL_MS });
    startTypingSweep();
    renderTyping();
}

// clearTyping drops a user's indicator early — their message arrived, so they
// are demonstrably no longer typing it. It sweeps every scope because a DM
// indicator is filed under the global scope (see the contract note above), so
// the arriving DM would otherwise leave it hanging until it expires.
function clearTyping(uid) {
    if (!uid) return;
    let hit = false;
    for (const m of typers.values()) hit = m.delete(uid) || hit;
    if (hit) renderTyping();
}

function renderTyping() {
    const el = $("chat-typing");
    if (!el) return;
    // "channel view without a channel" shares the store key with global, so it
    // must not borrow global's typers along with it.
    const inNoChannel = view.kind === "channel" && !V().state.myChannelID;
    const m = inNoChannel ? null : typers.get(activeKey());
    const names = m ? [...m.values()].map((t) => t.nick) : [];
    el.classList.toggle("hidden", names.length === 0);
    if (names.length === 0) {
        el.textContent = "";
        return;
    }
    el.textContent = names.length === 1 ? t("chat.typingOne", { name: names[0] })
        : names.length === 2 ? t("chat.typingTwo", { first: names[0], second: names[1] })
        : t("chat.typingMany", { count: names.length });
}

export { resetTypingOut, noteTyping, clearTyping, renderTyping };
