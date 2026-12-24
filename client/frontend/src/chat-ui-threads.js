import { resolveParent } from "./chat-relations.js";
import { t } from "./i18n.js";
import { $, setReply, flashMsg } from "./chat-ui.js";
import { getStore, activeKey } from "./chat-ui-helpers.js";
import { renderMsg } from "./chat-ui-render.js";
import { bindSharedLinks } from "./chat-ui-attachments.js";

let threadPanel = null; // open thread panel element (108)
let threadRootID = 0; // root message id the thread panel is showing (108)

// ---------------------------------------------------------------------------
// Threads (108)
// ---------------------------------------------------------------------------
// A thread is a reply chain reconstructed from the 107 quote prefix: rootOf
// maps every message to the head of its chain, and replies counts descendants
// per root. The index is memoized per store key and invalidated whenever that
// store's message list changes, because renderActions asks for it once per
// rendered message.

const threadCache = new Map(); // store key -> {stamp, rootOf, replies}

function threadStamp(st) {
    return st.msgs.length + ":" + (st.msgs.length ? st.msgs[0].id + "-" + st.msgs[st.msgs.length - 1].id : "");
}

function threadIndex(key) {
    const st = getStore(key);
    const stamp = threadStamp(st);
    const hit = threadCache.get(key);
    if (hit && hit.stamp === stamp) return hit;

    const rootOf = new Map(), replies = new Map();
    for (const m of st.msgs) {
        if (!m.id) continue;
        const p = resolveParent(st.msgs, m);
        if (!p) {
            rootOf.set(m.id, m.id);
            continue;
        }
        const root = rootOf.get(p.id) || p.id;
        rootOf.set(m.id, root);
        replies.set(root, (replies.get(root) || 0) + 1);
    }
    const idx = { stamp, rootOf, replies };
    threadCache.set(key, idx);
    return idx;
}

function closeThreadPanel() {
    if (threadPanel) {
        threadPanel.remove();
        threadPanel = null;
    }
    threadRootID = 0;
}

function openThread(rootID) {
    closeThreadPanel();
    threadRootID = Number(rootID) || 0;
    threadPanel = document.createElement("div");
    threadPanel.className = "chat-pop thread-panel";
    bindSharedLinks(threadPanel);
    $("chat-wrap").appendChild(threadPanel);
    renderThreadPanel();
}

// renderThreadPanel draws the chain for threadRootID. Rows reuse renderMsg so
// reactions, locks and the hover actions behave identically; the live refresh
// helpers are scoped to #chat-log, so these copies are a snapshot that this
// function redraws instead.
function renderThreadPanel() {
    if (!threadPanel) return;
    const key = activeKey();
    const st = getStore(key);
    const th = threadIndex(key);
    threadPanel.innerHTML = "";

    const head = document.createElement("div");
    head.className = "chat-pop-head";
    head.textContent = t("chat.threadCount", { count: (th.replies.get(threadRootID) || 0) + 1 });
    const x = document.createElement("button");
    x.textContent = "✕";
    x.title = t("chat.threadClose");
    x.onclick = closeThreadPanel;
    head.appendChild(x);
    threadPanel.appendChild(head);

    const chain = st.msgs.filter((m) => m.id && (th.rootOf.get(m.id) || m.id) === threadRootID);
    if (chain.length === 0) {
        const hint = document.createElement("div");
        hint.className = "set-hint";
        hint.textContent = t("chat.missingRoot");
        threadPanel.appendChild(hint);
        return;
    }
    for (const m of chain) {
        const row = document.createElement("div");
        row.className = "thread-row" + (m.id === threadRootID ? " root" : "");
        row.appendChild(renderMsg(m));
        row.onclick = () => flashMsg(m.id);
        threadPanel.appendChild(row);
    }
    const reply = document.createElement("button");
    reply.className = "thread-reply";
    reply.textContent = t("chat.replyThread");
    reply.title = t("chat.threadReply");
    reply.onclick = () => setReply(chain[chain.length - 1]);
    threadPanel.appendChild(reply);
}

// refreshThreadFor redraws the panel only when the changed message is part of
// the open chain. A redraw re-runs renderMsg, which re-downloads any
// attachment in the chain, so it must not fire on every unrelated message.
function refreshThreadFor(id) {
    if (!threadPanel || !id) return;
    if ((threadIndex(activeKey()).rootOf.get(Number(id)) || 0) !== threadRootID) return;
    renderThreadPanel();
}

export { threadCache, threadIndex, closeThreadPanel, openThread, renderThreadPanel, refreshThreadFor };
