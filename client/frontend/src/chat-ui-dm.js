import { applyExpired, applyExpiries, needsStart, openDisappearingDialog, timerFallbackText, updateCountdown } from "./dm-disappearing.js";
import { previewLine } from "./dm-model.js";
import { isPrivateGroupActive } from "./conversations.js";
import { RATCHET_PROTOCOL, ratchetDMMessage, ratchetIsIncoming, sameDMMessage } from "./ratchet-projection.js";
import { encryptionBadge } from "./message-encryption.js";
import { confirmWithOption } from "./modal.js";
import { captureScope } from "./scoped-actions.js";
import { t } from "./i18n.js";
import { icon } from "./icons.js";
import { V, $, app, view, store, pmTabs, atBottom, scrollToBottom, renderView, pushMsg, appendLive, applySearchFilter } from "./chat-ui.js";
import { getStore, activeKey, readExportScope, exportScopeIsCurrent, chatSurfaceVisible, saveSettingsNow } from "./chat-ui-helpers.js";
import { renderMsg, runChatMutation } from "./chat-ui-render.js";
import { knownPeerName, renderTabs, captureScrollAnchor, restoreScrollAnchor } from "./chat-ui-views.js";
import { linkPreview } from "./chat-ui-link-cards.js";
import { updateHeader } from "./chat-ui-header.js";

// (28) Conversation timers known to this view (peer -> seconds).
const dmTimers = new Map();
function noteDMTimer(peer, seconds) {
    if (!peer || typeof seconds !== "number") return;
    dmTimers.set(peer, seconds);
    if (view.kind === "dm" && view.uid === peer) updateHeader();
}
async function refreshDMTimer(peer) {
    const api = app();
    if (!peer || typeof api.DirectDisappearingForTab !== "function") return;
    const tabID = V().state.activeTabID;
    try {
        const seconds = await api.DirectDisappearingForTab(tabID, peer);
        if (V().state.activeTabID === tabID) noteDMTimer(peer, Number(seconds) || 0);
    } catch { /* no secure session: the menu shows "off" */ }
}

// startDisappearing starts the timers of received disappearing messages once
// their conversation is really on screen (focused, chat tab visible).
const startingTimers = new Set();
async function startDisappearing(peer) {
    const st = store.get("dm:" + peer);
    const api = app();
    if (!st || !needsStart(st.msgs) || startingTimers.has(peer) || typeof api.StartDirectDisappearingForTab !== "function") return;
    if (!chatSurfaceVisible("dm:" + peer)) return;
    const tabID = V().state.activeTabID;
    startingTimers.add(peer);
    try {
        const started = await api.StartDirectDisappearingForTab(tabID, peer);
        if (V().state.activeTabID !== tabID) return;
        for (const m of applyExpiries(st.msgs, started || [])) refreshDMEl(m);
    } catch { /* retried on the next render */ } finally {
        startingTimers.delete(peer);
    }
}

// onDMExpired applies Go's expiry of messages (text already deleted on disk
// and in the protected archive) to the open views and notifications.
export function onDMExpired(d) {
    const peer = d?.peer || "";
    const st = peer && store.get("dm:" + peer);
    if (!st) return;
    const changed = applyExpired(st.msgs, Array.isArray(d.messages) ? d.messages : []);
    if (!changed.length) return;
    if (view.kind === "dm" && view.uid === peer) for (const m of changed) refreshDMEl(m);
    window.__noxaNativeToast?.viewed(V().state.activeTabID + "|dm:" + peer);
    window.dispatchEvent(new CustomEvent("noxa-direct-changed"));
}

function tickDisappearing() {
    for (const el of document.querySelectorAll("#chat-log .msg-disappear")) updateCountdown(el);
}

function openDMDisappearing(launcher) {
    if (view.kind !== "dm" || !view.uid) return;
    const peer = view.uid;
    const tabID = V().state.activeTabID;
    openDisappearingDialog({
        current: dmTimers.get(peer) || 0,
        launcher,
        onSave: async (seconds) => {
            const api = app();
            if (typeof api.SetDirectDisappearingForTab !== "function") return t("disappear.unavailable");
            const problem = await api.SetDirectDisappearingForTab(tabID, peer, seconds, timerFallbackText(seconds));
            if (!problem) noteDMTimer(peer, seconds);
            return problem || "";
        },
    });
}

// --- direct-message edit / delete (dm_devices_v1) ------------------------------
// Own direct messages are changed by per-device copies the Go layer seals; the
// change comes back as a "dm_changed" event (the sender's echo included), and
// only that event updates the conversation.

function renderDMActions(m, peer) {
    const scope = captureScope(readExportScope);
    const acts = document.createElement("span");
    acts.className = "msg-actions";
    const mk = (glyph, title, fn) => {
        const b = document.createElement("button");
        b.innerHTML = icon(glyph);
        b.title = title;
        b.setAttribute("aria-label", title);
        b.onclick = (e) => {
            e.stopPropagation();
            if (exportScopeIsCurrent(scope)) fn();
        };
        acts.appendChild(b);
    };
    // Legacy records are read-only: only Olm messages can be changed.
    if (m.protocol !== RATCHET_PROTOCOL) return acts;
    // Attachments and voice messages carry tokens that an edit would break.
    if (!encryptionBadge(m).bodyKey && !/\[(file|voice):/.test(m.text || "")) mk("edit", t("chat.action.edit"), () => startDMEdit(m, peer));
    mk("trash", t("chat.action.delete"), () => deleteDM(m, peer));
    return acts;
}

function dmMsgEl(m) {
    return m.renderKey ? document.querySelector(`#chat-log .msg[data-scroll-key="${CSS.escape(m.renderKey)}"]`) : null;
}

function refreshDMEl(m) {
    const log = $("chat-log");
    const el = dmMsgEl(m);
    if (!el) return;
    const anchor = captureScrollAnchor(log);
    el.replaceWith(renderMsg(m));
    applySearchFilter();
    restoreScrollAnchor(log, anchor);
}

function startDMEdit(m, peer) {
    const scope = captureScope(readExportScope);
    const el = dmMsgEl(m);
    const body = el?.querySelector(".msg-text");
    if (!body) return;
    const input = document.createElement("input");
    input.className = "msg-edit-input";
    input.value = m.text;
    body.replaceWith(input);
    input.focus();
    input.setSelectionRange(input.value.length, input.value.length);
    const finish = () => {
        input.onblur = null;
        if (exportScopeIsCurrent(scope) && input.isConnected) refreshDMEl(m);
    };
    input.onkeydown = async (e) => {
        e.stopPropagation();
        if (!exportScopeIsCurrent(scope) || !input.isConnected) return;
        if (e.key === "Escape") finish();
        if (e.key !== "Enter") return;
        const text = input.value.trim();
        finish(); // the dm_changed echo refreshes the text
        if (text && text !== m.text) {
            await runChatMutation(scope, () => app().EditDirectMessageForTab(scope.tabID, peer, m.clientMsgID, text), t("chat.action.edit"));
        }
    };
    input.onblur = finish;
}

// confirmOwnDelete asks before deleting one of your own messages, offering
// "Don't ask again"; the choice is reversible in Settings > Chat.
async function confirmOwnDelete(dialog) {
    const settings = V().state.settings;
    if (settings?.skip_own_delete_confirm) return true;
    const answer = await confirmWithOption({ ...dialog, optionLabel: t("chat.deleteDontAsk") });
    if (answer.confirmed && answer.checked) {
        // Save at once: a settings_update from another connection during the
        // usual persist delay would replace the object and drop the choice.
        const current = V().state.settings;
        if (current) {
            current.skip_own_delete_confirm = true;
            saveSettingsNow();
        }
    }
    return answer.confirmed;
}

async function deleteDM(m, peer) {
    const scope = captureScope(readExportScope);
    const confirmed = await confirmOwnDelete({
        title: t("chat.deleteTitle"),
        message: t("chat.dmDeleteMessageHelp"),
        confirmLabel: t("chat.deleteConfirm"),
        danger: true,
        serverScoped: true,
    });
    if (!confirmed) return;
    await runChatMutation(scope, () => app().DeleteDirectMessageForTab(scope.tabID, peer, m.clientMsgID), t("chat.action.delete"));
}

// Changes whose message is not in memory yet (an offline spool can deliver a
// change before its original) wait briefly; the Go layer persists them alike.
const pendingDMChanges = new Map();
const DM_CHANGE_WAIT_MS = 10 * 60 * 1000;

function applyDMChange(m, d) {
    if (m.deleted || m.fromUID !== d.from_unique_id) return false;
    if (d.action === "edit") {
        m.text = d.body ?? "";
        m.edited = true;
        m.encVerified = true;
        m.enc = true;
        m.encMode = "e2e";
        m.localUnverified = false;
    } else if (d.action === "delete") {
        m.deleted = true;
        m.text = "";
    } else {
        return false;
    }
    return true;
}

// onDMChanged applies an edit or deletion of a direct message. Only the
// original's sender may change it; anything else is ignored.
export function onDMChanged(d) {
    const peer = d?.peer || "";
    const ref = d?.ref_client_msg_id || "";
    if (!peer || !ref || !d.from_unique_id) return;
    const st = store.get("dm:" + peer);
    const m = st?.msgs.find((x) => x.clientMsgID === ref && x.fromUID === d.from_unique_id && !x.protocol);
    if (!m) {
        const now = Date.now();
        for (const [key, waiting] of pendingDMChanges) if (waiting.at + DM_CHANGE_WAIT_MS < now) pendingDMChanges.delete(key);
        if (pendingDMChanges.size >= 256) pendingDMChanges.clear();
        const key = peer + "|" + ref;
        pendingDMChanges.set(key, { at: now, changes: [...(pendingDMChanges.get(key)?.changes || []), d] });
        return;
    }
    if (!applyDMChange(m, d)) return;
    if (view.kind === "dm" && view.uid === peer) refreshDMEl(m);
    window.dispatchEvent(new CustomEvent("noxa-direct-changed"));
}

// onRatchetMessage projects one authoritative noxa-olm-v1 record (Go
// "ratchet_message"). Go already merged it into the sealed DM log, so nothing
// is re-recorded here and legacy receipts are not sent. Only a durable NEW
// receive (is_new, not own, not a linked copy) counts as unread or notifies.
// One stable operation ID per user operation (attachment, text sent with
// attachments, voice message): a retry after an uncertain new-protocol send
// passes the SAME ID, so the original resolves instead of a second send.
const sendOperations = new Map();
// An uncertain send survives a restart as an "uncertain" outbox entry under
// the same operation ID (backend); its explicit Retry resolves the original.
function operationIDFor(key) {
    let id = sendOperations.get(key);
    if (!id) {
        // Bounded FIFO: only the oldest operation is forgotten, never all.
        if (sendOperations.size >= 512) sendOperations.delete(sendOperations.keys().next().value);
        id = crypto.randomUUID();
        sendOperations.set(key, id);
    }
    return id;
}
function sendChatOperation(tabID, scope, target, text, parent, operationID) {
    const api = app();
    if (typeof api.SendChatOperationForTab === "function") return api.SendChatOperationForTab(tabID, scope, target, text, parent || 0, operationID);
    return parent ? api.SendChatReplyForTab(tabID, scope, target, text, parent) : api.SendChatForTab(tabID, scope, target, text);
}

export function onRatchetMessage(d) {
    if (!d || d.protocol !== RATCHET_PROTOCOL) return false;
    if (d.scope === "group") {
        window.dispatchEvent(new CustomEvent("noxa-ratchet-group", { detail: d }));
        return false;
    }
    const peer = d.peer || "";
    if (d.scope !== "direct" || !peer) return false;
    const key = "dm:" + peer;
    const st = getStore(key);
    if (d.purpose === "edit" || d.purpose === "delete") {
        // An own change shows only once accepted; a linked copy carries no status.
        if (d.self && d.status && d.status !== "accepted") return false;
        const change = { action: d.purpose, from_unique_id: d.sender, body: d.body?.text ?? "", peer, ref_client_msg_id: d.reference };
        const target = st.msgs.find((x) => x.protocol === RATCHET_PROTOCOL && x.fromUID === d.sender && x.clientMsgID === d.reference);
        if (!target) {
            const waitKey = peer + "|olm|" + d.reference;
            if (pendingDMChanges.size >= 256) pendingDMChanges.clear();
            pendingDMChanges.set(waitKey, { at: Date.now(), changes: [...(pendingDMChanges.get(waitKey)?.changes || []), change] });
            return false;
        }
        if (applyDMChange(target, change) && view.kind === "dm" && view.uid === peer) refreshDMEl(target);
        window.dispatchEvent(new CustomEvent("noxa-direct-changed"));
        return false;
    }
    if (d.purpose !== "chat") return false;
    // (28) A setting change moves the conversation timer (newest wins in Go).
    if (typeof d.body?.disappearing === "number") void refreshDMTimer(peer);
    const tab = pmTabs.get(peer) || { uid: peer, nick: knownPeerName(peer, ""), unread: 0, offline: false, pendingRead: "" };
    if (!pmTabs.has(peer)) pmTabs.set(peer, tab);
    const m = ratchetDMMessage(d, d.self ? V().state.myNickname : knownPeerName(peer, ""));
    st.msgs = st.msgs.filter((x) => x.clientMsgID !== "quarantine:" + (d.transport?.delivery_id || ""));
    const existing = st.msgs.find((x) => sameDMMessage(x, m));
    if (existing) {
        // The committed original is authoritative: only its status moves.
        Object.assign(existing, { pending: m.pending, failed: m.failed });
        if (view.kind === "dm" && view.uid === peer) refreshDMEl(existing);
        return false;
    }
    if (pushMsg(key, m) === "duplicate") return false;
    const waitKey = peer + "|olm|" + m.clientMsgID;
    for (const change of pendingDMChanges.get(waitKey)?.changes || []) applyDMChange(m, change);
    pendingDMChanges.delete(waitKey);
    const incoming = ratchetIsIncoming(d);
    if (incoming) {
        window.__noxaNotify?.notify("dm", (m.from || "someone") + ": " + previewLine(m),
            { uid: peer, className: "messages", kind: "info", announce: false,
                reference: { kind: "dm", peer_id: peer, client_message_id: m.clientMsgID, local_seq: 0 } });
    }
    const live = key === activeKey() && !isPrivateGroupActive();
    if (live) {
        appendLive(m);
        if (m.ttl > 0 && !m.self) void startDisappearing(peer);
    } else if (incoming) {
        tab.unread++;
        if (!V().state.replayingTabID) tab.unreadAt = Date.now();
    }
    if (incoming) {
        window.__noxaOverlayChat?.({
            direct: true,
            from: m.from || "someone",
            from_unique_id: m.fromUID || d.sender || "",
            text: m.text || "",
            enc: !!m.enc,
            enc_verified: !!m.encVerified,
            enc_mode: m.encMode || "",
            deleted: !!m.deleted,
            offline: !!m.offline,
        });
    }
    renderTabs();
    return true;
}

// onRatchetTrust tells the user why secure messaging with a contact is held:
// a changed identity needs explicit confirmation, or a confirmed change is
// still being applied. Nothing is adopted without that confirmation.
const ratchetTrustNoticeAt = new Map();
export function onRatchetTrust(d) {
    const contact = d?.contact || "";
    const key = { confirmation_required: "chat.secureConfirmIdentity", blocked: "chat.secureIdentityBlocked", pending: "chat.secureResetPending" }[d?.state];
    if (!contact || !key) return;
    const noticeKey = contact + "|" + d.state;
    if (Date.now() - (ratchetTrustNoticeAt.get(noticeKey) || 0) < 60000) return;
    ratchetTrustNoticeAt.set(noticeKey, Date.now());
    V().toast(t(key, { name: knownPeerName(contact, "") || contact }), "warn");
}

// onRatchetStoreFull warns once per tab that this device's secure message
// store reached its quota. The event is replayed on every tab switch.
const ratchetStoreFullTabs = new Set();
export function onRatchetStoreFull() {
    const tab = V().state.activeTabID || "";
    if (ratchetStoreFullTabs.has(tab)) return;
    ratchetStoreFullTabs.add(tab);
    const message = t("chat.secureStoreFull");
    V().toast(message, "warn");
    V().sysMsg(message);
}

// onDeviceRevoked (38) reports that a device of an account was revoked. A
// signed revocation was made by one of that account's own devices and is now
// pinned: the device stays refused whatever the server lists later. An
// unsigned one is the server's decision alone (an administrator, idle expiry
// or an older app). The notice also appears in the open direct conversation
// with that contact.
export function deviceRevokedText(d, ownUID, name) {
    if (d.unique_id === ownUID) return t(d.signed ? "chat.ownDeviceRevokedSigned" : "chat.ownDeviceRevokedServer");
    return t(d.signed ? "chat.deviceRevokedSigned" : "chat.deviceRevokedServer", { name });
}
export function onDeviceRevoked(d) {
    if (!d || typeof d.unique_id !== "string" || !d.unique_id) return;
    const name = knownPeerName(d.unique_id, "") || d.unique_id;
    const text = deviceRevokedText(d, V().state.myUniqueID, name);
    V().toast(text, d.signed ? "info" : "warn");
    if (view.kind === "dm" && view.uid === d.unique_id) {
        const el = document.createElement("div");
        el.className = "msg sys device-revoked";
        el.textContent = "— " + text + " —";
        $("chat-log")?.appendChild(el);
        if (atBottom) scrollToBottom();
    }
}

// onRatchetQuarantine shows truthful locked placeholders for new-protocol
// copies that could not be opened. They are never unread and disappear once
// the copy opens or is no longer quarantined.
// quarantineText is the truthful placeholder: a copy sent to keys this device
// no longer has (fenced_copy, e.g. after a recovery) or whose key is gone
// (lost_key) can never be opened; anything else failed verification.
export function quarantineText(code) {
    if (code === "fenced_copy") return t("quarantine.previousKeys");
    if (code === "lost_key") return t("quarantine.lostKey");
    return t("quarantine.unverified");
}
// A placeholder's sender, peer and conversation are unauthenticated manifest
// metadata (the copy could not be opened): a placeholder is labelled
// neutrally, never attributed to a sender, and only shown in a direct
// conversation that already exists (an open tab or loaded messages); it never
// creates one.
let ratchetPlaceholders = [];
export function quarantinePlaceholder(q) {
    return { id: 0, localSeq: 0, protocol: RATCHET_PROTOCOL, from: t("quarantine.sender"), fromUID: "",
        text: quarantineText(q.code), ts: Math.round((Number(q.seen_at) || Date.now() / 1000) * 1000), edited: false, deleted: false,
        reactions: null, mentions: [], e2e: false, direct: true, enc: false, encVerified: false, encMode: "", quarantined: q.code || "",
        offline: false, clientMsgID: "quarantine:" + q.id, channelID: null, self: false, mentioned: false };
}
function applyQuarantinePlaceholders() {
    const current = new Set();
    for (const q of ratchetPlaceholders) {
        if (q?.scope !== "direct" || typeof q.peer !== "string" || !q.peer || !q.id) continue;
        const key = "dm:" + q.peer;
        // No conversation with this peer yet: a placeholder never creates one.
        if (!pmTabs.has(q.peer) && !store.get(key)?.msgs.some((x) => !x.quarantined)) continue;
        const id = "quarantine:" + q.id;
        current.add(id);
        if (!getStore(key).msgs.some((x) => x.clientMsgID === id)) pushMsg(key, quarantinePlaceholder(q));
    }
    for (const [key, st] of store) {
        if (!key.startsWith("dm:")) continue;
        const keep = st.msgs.filter((x) => !x.quarantined || current.has(x.clientMsgID));
        if (keep.length !== st.msgs.length) st.msgs = keep;
    }
}
// Test view of one direct conversation's in-memory store (create: start an
// empty one, as an opened conversation would).
export function linkPreviewForTest(url) { return linkPreview(url, new AbortController()); }
export function directStoreForTest(uid, create = false) { return create ? getStore("dm:" + uid) : store.get("dm:" + uid) || null; }
export function onRatchetQuarantine(d) {
    const list = Array.isArray(d?.placeholders) ? d.placeholders : [];
    ratchetPlaceholders = list;
    applyQuarantinePlaceholders();
    if (view.kind === "dm") renderView();
    window.dispatchEvent(new CustomEvent("noxa-ratchet-quarantine", { detail: list }));
}

function applyPendingDMChanges(peer, m) {
    if (!m.clientMsgID || !pendingDMChanges.size) return;
    const key = peer + "|" + m.clientMsgID;
    const waiting = pendingDMChanges.get(key);
    if (!waiting) return;
    pendingDMChanges.delete(key);
    if (waiting.at + DM_CHANGE_WAIT_MS < Date.now()) return;
    for (const d of waiting.changes) applyDMChange(m, d);
}

export function resetDMState() {
    dmTimers.clear();
    startingTimers.clear();
    pendingDMChanges.clear();
    ratchetTrustNoticeAt.clear();
    ratchetStoreFullTabs.clear();
}

export { dmTimers, refreshDMTimer, startDisappearing, tickDisappearing, openDMDisappearing, renderDMActions, confirmOwnDelete, sendOperations, operationIDFor, sendChatOperation, applyQuarantinePlaceholders, applyPendingDMChanges };
