import { directPeer } from "./chat-relations.js";
import { previewLine } from "./dm-model.js";
import { isPrivateGroupActive } from "./conversations.js";
import { sessionUserID } from "./session-identity.js";
import { DOWNGRADED, encryptionBadge, UNOPENED_BODIES } from "./message-encryption.js";
import { parseFileRef } from "./chat-parsers.js";
import { captureScope } from "./scoped-actions.js";
import { t } from "./i18n.js";
import { V, app, view, pmTabs, receipts, myReactions, searchQ, pendingPinChanges, offlineBatch, pushMsg, appendLive } from "./chat-ui.js";
import { activeKey, readChatServerScope, chatServerIsCurrent, chatSurfaceVisible, chatAnnouncementAllowed, eligibleChatAnnouncement, findMsg } from "./chat-ui-helpers.js";
import { mentionsMe } from "./chat-ui-mentions.js";
import { renderMsg, refreshReacts, refreshMsgEl, pinSet } from "./chat-ui-render.js";
import { applyPendingDMChanges } from "./chat-ui-dm.js";
import { threadCache, refreshThreadFor } from "./chat-ui-threads.js";
import { knownPeerName, renderTabs, dmRecord } from "./chat-ui-views.js";
import { renderVirtualWindow, refreshVirtualRows } from "./chat-ui-virtual.js";
import { pinsPanel, loadPinsPanel } from "./chat-ui-pins.js";

// ---------------------------------------------------------------------------
// Live incoming chat (addChat entry point, called from main.js)
// ---------------------------------------------------------------------------

// notificationLine is the toast / OS-notification text for a channel message.
// previewLine never carries an attachment's storage key or a refused or
// unopened body: files show their name, refusals their translated text.
export function notificationLine(m) {
    return (m.from || "someone") + ": " + previewLine(m);
}

// keywordText is the text keyword highlights match against: the same
// sanitized body previewLine shows (attachment references reduced to their
// file name, so a keyword never matches inside a storage key), without the
// 80-character cut. A refused, unopened, downgraded or deleted body has no
// verified user text and matches nothing — not even words of its notice.
export function keywordText(m) {
    // A downgraded DM's body is shown but never counts as verified content.
    if (!m || m.deleted || m.encMode === DOWNGRADED || encryptionBadge(m).bodyKey) return "";
    return String(m.text ?? "")
        .replace(/\[file:([^\]]+)\]/g, (_, capture) => " " + parseFileRef(capture).name + " ")
        .replace(/\s+/g, " ")
        .trim();
}

// upgradeEncryption merges the encryption evidence of a second copy of the
// same message (a live echo after a history replay, or the reverse) so the
// first copy never keeps a weaker badge than this client actually verified.
// A first copy that stayed unopened (UNOPENED_BODIES placeholder, e.g. the key
// arrived later) takes the verified copy's body as well; a verified body is
// never replaced by anything else.
export function upgradeEncryption(existing, m) {
    if (existing.deleted || !m.encVerified) return false;
    const opened = UNOPENED_BODIES.has(existing.text) && typeof m.text === "string" && !UNOPENED_BODIES.has(m.text);
    if (!opened && (existing.encVerified || existing.text !== m.text)) return false;
    if (opened) {
        existing.text = m.text;
        if (m.e2e) existing.e2e = true;
    }
    existing.enc = true;
    existing.encVerified = true;
    existing.encMode = m.encMode;
    existing.localUnverified = false;
    // The Messages list preview follows the opened body.
    if (opened && existing.direct) window.dispatchEvent(new CustomEvent("noxa-direct-changed"));
    if (!existing.renderKey) return true;
    const el = document.querySelector(`#chat-log .msg[data-scroll-key="${CSS.escape(existing.renderKey)}"]`);
    if (el) el.replaceWith(renderMsg(existing));
    return true;
}

// trimLog keeps at most max message rows in the chat log. Other children
// (the Messages view's .dm-day separators) do not count against the limit,
// and a separator left without a message after it is removed with them.
export function trimLog(log, max) {
    const isSeparator = el => !!el?.classList?.contains("dm-day");
    // (601) The virtual window manages its own rows and spacers.
    const rows = [...log.children].filter(child => !isSeparator(child) && !child.classList?.contains("chat-virtual-spacer") && !child.dataset?.virtualRow);
    for (const row of rows.slice(0, Math.max(0, rows.length - max))) row.remove();
    for (const separator of [...log.children].filter(isSeparator)) {
        const next = separator.nextElementSibling;
        if (!next || isSeparator(next)) separator.remove();
    }
}

// --- DM routing, tabs, offline badge, receipts (122-124) -----------------------

function routeDM(d, m) {
    const st = V().state;
    const peer = directPeer(d, m);
    if (!peer) return false;
    const tab = pmTabs.get(peer) || { uid: peer, nick: knownPeerName(peer, m.self ? "" : m.from), unread: 0, offline: false, pendingRead: "" };
    if (!pmTabs.has(peer)) pmTabs.set(peer, tab);
    tab.nick = knownPeerName(peer, m.self ? "" : m.from);

    const key = "dm:" + peer;
    if (pushMsg(key, m) === "duplicate") return false;
    if (!m.self && !m.offline) {
        // previewLine never puts an attachment's storage key or a refused
        // body into a notification: files show their name, refusals their text.
        window.__noxaNotify?.notify("dm", (m.from || "someone") + ": " + previewLine(m),
            { uid: peer, className: "messages", kind: "info", announce: false,
                reference: { kind: "dm", peer_id: peer, client_message_id: m.clientMsgID || "", local_seq: m.localSeq || 0 } });
    }
    dmRecord(peer, tab.nick, m); // (122) both directions, so a restart replays the thread
    applyPendingDMChanges(peer, m); // after recording: the Go layer applies its own pending copy

    if (m.offline && !m.self) {
        // (123) offline-spooled DM: tab badge + batched toast.
        tab.offline = true;
        const b = offlineBatch.get(peer) || { n: 0, nick: m.from, timer: null };
        b.n++;
        if (b.timer) clearTimeout(b.timer);
        b.timer = setTimeout(() => {
            offlineBatch.delete(peer);
            const summary = t("chat.offlineBatch", { count: b.n, name: b.nick });
            window.__noxaNotify?.notify("dm", summary,
                { uid: peer, className: "messages", kind: "info", announce: false,
                    reference: { kind: "dm", peer_id: peer, client_message_id: m.clientMsgID || "", local_seq: m.localSeq || 0 } });
            if (chatAnnouncementAllowed("dm", { uid: peer, className: "messages" }, key)) {
                V().announceLive(summary);
            }
        }, 700);
        offlineBatch.set(peer, b);
    }

    if (!m.self && m.clientMsgID) {
        // (124) delivery receipt immediately; read receipt when the tab is
        // visible and focused (otherwise queued for activation/focus).
        const scope = captureScope(readChatServerScope);
        void sendChatSignal(() => app().SendChatDeliveredForTab(scope.tabID, m.fromUID, m.clientMsgID));
        tab.pendingRead = { id: m.clientMsgID, scope };
        void sendPendingReads();
    }

    const live = key === activeKey() && !isPrivateGroupActive();
    if (live) {
        appendLive(m);
    } else if (!m.self) {
        tab.unread++;
        if (!st.replayingTabID) tab.unreadAt = Date.now();
    }
    renderTabs();
    return {
        added: true,
        live: live && !m.self,
        incomingDM: !m.self && !m.offline,
        announcement: eligibleChatAnnouncement(
            m,
            key,
            "dm",
            { uid: peer, className: "messages" },
            chatAnnouncementAllowed("dm", { uid: peer, className: "messages" }, key),
        ),
    };
}

async function sendChatSignal(action) {
    try { await action(); }
    catch { /* Typing and delivery are best-effort signals. */ }
}

async function sendPendingReads() {
    if (view.kind !== "dm" || !chatSurfaceVisible("dm:" + view.uid)) return;
    const tab = pmTabs.get(view.uid);
    if (!tab) return;
    const queue = tab.readQueue ||= [];
    if (tab.pendingRead) {
        const pending = tab.pendingRead;
        if (chatServerIsCurrent(pending.scope) && !queue.some(entry => entry.id === pending.id)) queue.push(pending);
        tab.pendingRead = "";
    }
    if (tab.readAttempt) return;
    while (queue.length && !chatServerIsCurrent(queue[0].scope)) queue.shift();
    const entry = queue[0];
    if (!entry) return;
    const attempt = { entry };
    tab.readAttempt = attempt;
    const current = () => pmTabs.get(tab.uid) === tab && tab.readAttempt === attempt && chatServerIsCurrent(entry.scope);
    let sent = false;
    try {
        const error = await app().SendChatReadForTab(entry.scope.tabID, tab.uid, entry.id);
        if (!current() || error) return;
        sent = true;
        if (queue[0] === entry) queue.shift();
    } catch { /* Retain this receipt for a later focus/message trigger. */ }
    finally {
        if (tab.readAttempt === attempt) tab.readAttempt = null;
        if (sent && pmTabs.get(tab.uid) === tab && chatServerIsCurrent(entry.scope) && view.kind === "dm" && view.uid === tab.uid && (queue.length || tab.pendingRead)) {
            void sendPendingReads();
        }
    }
}

export function onDelivered(d) {
    if (d.client_msg_id) {
        receipts.set(d.client_msg_id, "delivered");
        updateReceiptTick(d.client_msg_id);
    }
}

export function onRead(d) {
    if (d.client_msg_id) {
        receipts.set(d.client_msg_id, "read");
        updateReceiptTick(d.client_msg_id);
    }
}

function updateReceiptTick(cmid) {
    const r = receipts.get(cmid);
    document.querySelectorAll(`#chat-log .msg-receipt[data-cmid="${CSS.escape(cmid)}"]`).forEach((el) => {
        el.textContent = r === "read" ? "✓✓" : "✓";
        el.classList.toggle("read", r === "read");
    });
}

// ---------------------------------------------------------------------------
// Live edit/delete/pin/reaction events
// ---------------------------------------------------------------------------

export function onChatEdited(d) {
    // The Go layer unseals chat_edited before emitting it, so the new body is
    // on the event itself: no history refetch, and an edit further back than
    // one page is covered like any other (91-135).
    const m = findMsg(d.message_id);
    if (!m) return;
    m.text = d.body ?? "";
    // The native layer marks an edit body it opened itself; a refused or
    // sealed edit arrives as a placeholder and draws the warning instead.
    if (d.enc_verified) { m.enc = true; m.encVerified = true; m.encMode ||= m.direct ? "" : "server"; }
    m.edited = true;
    m.version = Number(d.version) || (m.version + 1);
    m.mentioned = !m.self && mentionsMe(m.text); // an edit can add or drop my name
    threadCache.clear(); // an edit can add or remove the reply prefix (108)
    refreshMsgEl(m);
    refreshThreadFor(m.id);
    if (searchQ && refreshVirtualRows()) renderVirtualWindow(); // (601) the match may change
}

export function onChatDeleted(d) {
    const m = findMsg(d.message_id);
    if (!m) return;
    m.deleted = true;
    m.text = "";
    threadCache.clear();
    refreshMsgEl(m); // tombstone style (102)
    refreshThreadFor(m.id);
    if (searchQ && refreshVirtualRows()) renderVirtualWindow(); // (601) no longer a match
}

export function onChatPinned(d, pinned) {
    V().sysMsg(pinned ? t("chat.wasPinned") : t("chat.wasUnpinned"));
    // (109) keep the per-scope pin set current so the 📌 hover button toggles.
    const key = "ch:" + (Number(d.channel_id) || 0);
    const id = Number(d.message_id);
    // Replay deltas over the initial snapshot without dropping unrelated pins.
    pendingPinChanges.get(key)?.set(id, pinned);
    if (pinned) pinSet(key).add(id);
    else pinSet(key).delete(id);
    const m = findMsg(id);
    if (m) refreshMsgEl(m);
    if (pinsPanel) loadPinsPanel(); // refresh the open panel (109)
}

export function onChatReaction(d) {
    const m = findMsg(d.message_id);
    if (!m) return;
    // The event carries the authoritative counts; the own-highlight only
    // tracks toggles made in this session (history has counts only, 97).
    m.reactions = d.reactions || {};
    m.reactionRevision = (m.reactionRevision || 0) + 1;
    if (d.by && d.by === sessionUserID(V().state) && typeof d.added === "boolean" && typeof d.emoji === "string" && d.emoji) {
        let own = myReactions.get(m.id);
        if (!own) { own = new Set(); myReactions.set(m.id, own); }
        if (d.added) own.add(d.emoji);
        else own.delete(d.emoji);
        m.reactionOwnRevision ??= new Map();
        m.reactionOwnRevision.set(d.emoji, (m.reactionOwnRevision.get(d.emoji) || 0) + 1);
    }
    refreshReacts(m);
}

export { routeDM, sendChatSignal, sendPendingReads };
