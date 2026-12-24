import { SafetyScan, SafetyScheme, checkSafetyScan } from "../../../shared/safety-qr.js";
import { scanQR } from "./qr-scan.js";
import { clearInlineThumbnails } from "./image-thumbs.js";
import { isPrivateGroupActive, openConversationsAt, viewedConversationID } from "./conversations.js";
import { DOWNGRADED, encModeFrom } from "./message-encryption.js";
import { escapeHTML } from "./markdown.js";
import { confirmDialog, isCurrentServerDialog, mountServerDialog } from "./modal.js";
import { parseRuntimeObject } from "./runtime-json.js";
import { captureScope, scopeIsCurrent } from "./scoped-actions.js";
import { t } from "./i18n.js";
import { channelPath } from "./ui-format.js";
import { V, $, app, PAGE, view, store, unread, chatTabs, pmTabs, groupTabs, closedGroupTabs, GROUP_TAB, chanTabs, receipts, atBottom, newCount, typers, offlineBatch, closedDMPeers, recentlyClosedChats, tabSubscriptionChanges, DM_RESTORE_TABS, flashing, setView, selectedDirectRecipient, selectDirectRecipient, resetNewCount, renderView } from "./chat-ui.js";
import { getStore, activeKey, activeChannelID, readChatServerScope, chatServerIsCurrent, channelName, subscribed } from "./chat-ui-helpers.js";
import { ensureRenderKey, renderMsg } from "./chat-ui-render.js";
import { refreshDMTimer, applyQuarantinePlaceholders } from "./chat-ui-dm.js";
import { closeQS } from "./chat-ui-quick-switcher.js";

let tabLayoutOwner = null;

// Local DM history (122). The sealed on-disk log is a DM's ONLY history — the
// server is E2EE-blind and stores nothing — so a peer's log is replayed into
// its store once per session, and a write failure is reported once rather than
// per message.
let dmPersistWarned = false;
let dmGeneration = 0;
let dmRestoreAttempt = null;
let dmOwner = null;
let dmIdentityRevision = 0n;

function readDMHistoryScope() {
    return { ...readChatServerScope(), dmGeneration };
}

function dmHistoryScopeIsCurrent(scope) {
    return scopeIsCurrent(scope, readDMHistoryScope);
}

function dmRevision(value) {
    if (typeof value !== "string" || !/^(0|[1-9]\d{0,19})$/.test(value)) return null;
    const revision = BigInt(value);
    return revision <= 18446744073709551615n ? revision : null;
}

function dmOwnerIsCurrent(owner) {
    return owner === dmOwner && dmHistoryScopeIsCurrent(owner.scope);
}

function getDMOwner() {
    if (dmOwner && dmOwnerIsCurrent(dmOwner)) return dmOwner;
    const owner = { scope: captureScope(readDMHistoryScope), revision: dmIdentityRevision, context: null };
    dmOwner = owner;
    // Handle acquisition failure immediately, even if no conversation is open.
    owner.ready = (async () => {
        try {
            const context = await app().DMHistoryContextForTab(owner.scope.tabID || "");
            if (!dmOwnerIsCurrent(owner)) throw new Error("DM history owner changed");
            const revision = dmRevision(context?.identity_revision);
            if (!context || context.tab_id !== (owner.scope.tabID || "") || typeof context.identity_uid !== "string" || !context.identity_uid ||
                dmRevision(context.activation) === null || revision === null) throw new Error("DM history context unavailable");
            if (revision !== owner.revision) {
                // A getter can enter native code after a switch but before its
                // notification. Start a new owner; never bless its old actions.
                if (revision > dmIdentityRevision) onDMIdentityChanged(context.identity_revision);
                throw new Error("DM history owner changed");
            }
            owner.context = Object.freeze({ ...context });
            V().state.myUniqueID = context.identity_uid;
            return { context: owner.context };
        } catch (error) {
            owner.failed = true;
            return { error };
        }
    })();
    return owner;
}

function callDMHistory(owner, method, ...args) {
    const invoke = context => {
        if (!dmOwnerIsCurrent(owner)) throw new Error("DM history owner changed");
        return app()[method](context, ...args);
    };
    if (owner.context) {
        try { return Promise.resolve(invoke(owner.context)); } catch (error) { return Promise.reject(error); }
    }
    return owner.ready.then(result => {
        if (result.error) throw result.error;
        return invoke(result.context);
    });
}

function resetDMOwner() {
    selectDirectRecipient("");
    dmGeneration++;
    dmOwner = null;
    tabLayoutOwner = null;
    dmRestoreAttempt = null;
    dmPersistWarned = false;
    closedDMPeers.clear();
    recentlyClosedChats.clear();
    for (const request of tabSubscriptionChanges.values()) request.finish(false);
}

function onDMIdentityChanged(value) {
    const revision = dmRevision(value);
    if (revision === null || revision <= dmIdentityRevision) return;
    dmIdentityRevision = revision;
    resetDMHistoryView();
}

function resetDMHistoryView() {
    resetDMOwner();
    pmTabs.clear();
    for (const key of store.keys()) if (key.startsWith("dm:")) store.delete(key);
    for (const key of typers.keys()) if (key.startsWith("dm:")) typers.delete(key);
    for (const batch of offlineBatch.values()) if (batch.timer) clearTimeout(batch.timer);
    offlineBatch.clear();
    receipts.clear();
    clearInlineThumbnails();
    closeQS();
    if (view.kind === "dm") {
        $("chat-scope").value = "channel";
        V().setDirectTargetVisible(false);
        resetNewCount();
        setView({ kind: "channel" });
    } else renderTabs();
    void restorePMTabs();
}

export function resumeChatView() { setView(view); }

function knownPeerName(uid, supplied = "") {
    const live = V().state.clients?.find(client => client.unique_id === uid)?.nickname;
    const names = [live, supplied, pmTabs.get(uid)?.nick, tabLayoutOwner?.layout?.names?.["dm:" + uid]];
    const history = store.get("dm:" + uid)?.msgs || [];
    for (let i = history.length - 1; i >= 0; i--) {
        if (!history[i].self && history[i].from && history[i].from !== "?") {
            names.push(history[i].from);
            break;
        }
    }
    return (names.find(name => typeof name === "string" && name.trim() && name !== uid && name !== "?" && name !== t("chat.unknownMember")) || "").trim();
}

function peerName(uid, supplied) {
    return knownPeerName(uid, supplied) || t("chat.unknownMember");
}

function directRecipientID() {
    const value = $("chat-target")?.value.trim() || "";
    if (!value) return "";
    if (selectedDirectRecipient?.label === value) return selectedDirectRecipient.uid;
    // Typed names must resolve unambiguously. A label is never a protocol ID.
    const matches = new Set();
    for (const client of V().state.clients || []) {
        if (client.unique_id && (client.unique_id === value || client.nickname === value)) matches.add(client.unique_id);
    }
    for (const tab of pmTabs.values()) {
        if (tab.uid === value || knownPeerName(tab.uid) === value) matches.add(tab.uid);
    }
    if (matches.size) return matches.size === 1 ? [...matches][0] : "";
    // Preserve deliberate identity entry for a new/offline peer. noXa IDs
    // are canonical double-base64 SHA-256 digests, never arbitrary names.
    try {
        const digest = atob(atob(value));
        if (digest.length === 32 && btoa(btoa(digest)) === value) return value;
    } catch { /* search text is not an identity */ }
    return "";
}

export function openPM(uid, nick) {
    window.__noxaActivity?.close();
    if (!uid) return;
    // A new user action can recover failed acquisition. Pending descendants
    // retain their old owner and are never transparently retried.
    if (dmOwner?.failed && dmOwnerIsCurrent(dmOwner)) resetDMHistoryView();
    closedDMPeers.delete(uid);
    recentlyClosedChats.delete("dm:" + uid);
    const name = knownPeerName(uid, nick);
    if (!pmTabs.has(uid)) pmTabs.set(uid, { uid, nick: name, unread: 0, offline: false, pendingRead: "" });
    if (name) pmTabs.get(uid).nick = name;
    activatePM(uid);
}

function activatePM(uid) {
    // Keep the scope selector in sync so sendChat routes to the tab's user.
    $("chat-scope").value = "direct";
    selectDirectRecipient(uid);
    V().setDirectTargetVisible(true);
    setView({ kind: "dm", uid });
    void refreshDMTimer(uid); // (28) the header shows a running timer
}

async function openE2EEDiagnostics() {
    const generation = V().state.serverGeneration;
    const peer = view.kind === "dm" ? view.uid : "";
    let d;
    try { d = await app().E2EEDiagnostics(peer); }
    catch (err) {
        if (generation === V().state.serverGeneration) V().toast(t("chat.diagnosticsFailed", { error: String(err) }), "warn");
        return;
    }
    if (generation !== V().state.serverGeneration) return;
    const overlay = document.createElement("div");
    overlay.className = "dlg-overlay";
    const verified = peer && d.safety_number && V().state.settings?.e2ee_verified?.[peer] === d.safety_number;
    const changed = peer && V().state.settings?.e2ee_verified?.[peer] && !verified;
    overlay.innerHTML = `<div class="dlg e2ee-diagnostics">
        <h3>${t("chat.e2ee")}</h3>
        <div class="e2ee-status ${changed ? "warn" : verified ? "ok" : ""}">${changed ? t("chat.safetyChanged") : verified ? t("chat.safetyVerifiedStatus") : peer ? t("chat.safetyUnverified") : t("chat.channelDiagnostics")}</div>
        <dl>
            <dt>${t("chat.secureMessaging")}</dt><dd>${d.active ? t("chat.secureMessagingOlm") : escapeHTML(t("chat.secureMessagingInactive", { reason: d.unavailable || t("chat.unknown") }))}</dd>
            ${d.active ? `<dt>${t("chat.cipher")}</dt><dd>${escapeHTML(d.cipher)}</dd>` : ""}
            <dt>${t("chat.cachedKeys")}</dt><dd>${d.cached_peers || 0}</dd>
            <dt>${t("chat.channelGenerations")}</dt><dd>${d.scope_keys || 0}</dd>
            <dt>${t("chat.missingKeys")}</dt><dd>${d.refused_keys || 0}</dd>
            <dt>${t("chat.pendingHandshakes")}</dt><dd>${d.pending_key_pulls || 0}</dd>
        </dl>
        ${peer ? `<label>${t("chat.safetyNumber")}</label><pre class="safety-number">${escapeHTML(d.safety_number || t("chat.keyUnavailable"))}</pre>` : ""}
        ${peer && d.safety_qr ? `<figure class="safety-qr"><img class="safety-qr-image" alt="${escapeHTML(t("chat.safetyQrAlt"))}" /><figcaption>${escapeHTML(t("chat.safetyQrHint"))}</figcaption></figure>
        <p class="safety-scan-result" role="status" hidden></p>` : ""}
        <div class="dlg-buttons">${peer && d.safety_qr && d.safety_digest && d.own_unique_id ? `<button class="dlg-btn scan-safety">${t("chat.safetyScan")}</button>` : ""}${peer && d.safety_number ? `<button class="dlg-ok verify-safety">${t("chat.markVerified")}</button>` : ""}<button class="dlg-cancel">${t("chat.close")}</button></div>
    </div>`;
    // A data URL from the native layer; set as a property, never as markup.
    const qrImage = overlay.querySelector(".safety-qr-image");
    if (qrImage && /^data:image\/png;base64,[A-Za-z0-9+/=]+$/.test(d.safety_qr)) qrImage.src = d.safety_qr;
    else overlay.querySelector(".safety-qr")?.remove();
    overlay.querySelector(".dlg-cancel").onclick = () => overlay.remove();
    overlay.onclick = (e) => { if (e.target === overlay) overlay.remove(); };
    const markVerified = async () => {
        const settings = V().state.settings;
        const previous = settings.e2ee_verified;
        settings.e2ee_verified = { ...(previous || {}), [peer]: d.safety_number };
        try {
            const err = await app().SaveSettings(settings);
            if (err) throw new Error(err);
        } catch (err) {
            settings.e2ee_verified = previous;
            if (!isCurrentServerDialog(overlay)) return;
            V().toast(t("chat.safetySaveFailed", { error: String(err) }), "warn");
            return;
        }
        if (!isCurrentServerDialog(overlay)) return;
        overlay.remove();
        V().toast(t("chat.safetyVerified"));
    };
    overlay.querySelector(".verify-safety")?.addEventListener("click", markVerified);
    // (205) Scanning the contact's code compares the full digest. Only a
    // match verifies; a mismatch is reported and never saved.
    overlay.querySelector(".scan-safety")?.addEventListener("click", async () => {
        const pair = { scheme: SafetyScheme.pairwise, me: d.own_unique_id, peer, digest: d.safety_digest };
        const messages = {
            [SafetyScan.invalid]: t("chat.safetyScanInvalid"),
            [SafetyScan.wrongPair]: t("chat.safetyScanWrongPair"),
            [SafetyScan.otherScheme]: t("chat.safetyScanOtherScheme"),
        };
        const verdict = await scanQR({
            labels: { title: t("chat.safetyScanTitle"), hint: t("chat.safetyScanHint"), cancel: t("chat.close"), unavailable: t("chat.safetyScanUnavailable") },
            // Closes with the server's dialogs, e.g. when the connection drops.
            mount: mountServerDialog,
            accept: text => {
                let result = checkSafetyScan(text, pair);
                // Every current app shows the account scheme; "o" is an older desktop.
                if (result === SafetyScan.otherScheme && d.safety_account_digest) {
                    result = checkSafetyScan(text, { ...pair, scheme: SafetyScheme.account, digest: d.safety_account_digest });
                }
                return result === SafetyScan.match || result === SafetyScan.mismatch ? { done: true, value: result } : { message: messages[result] };
            },
        });
        if (!verdict || !isCurrentServerDialog(overlay)) return;
        const result = overlay.querySelector(".safety-scan-result");
        if (verdict === SafetyScan.match) {
            await markVerified();
            return;
        }
        if (result) {
            result.hidden = false;
            result.className = "safety-scan-result warn";
            result.textContent = t("chat.safetyScanMismatch");
        }
        V().toast(t("chat.safetyScanMismatch"), "warn");
    });
    mountServerDialog(overlay);
}

function activateChannel(channelID) {
    const id = Number(channelID);
    if (!id || !subscribed(id)) return;
    recentlyClosedChats.delete("ch:" + id);
    $("chat-scope").value = "channel";
    V().setDirectTargetVisible(false);
    setView(id === V().state.myChannelID ? { kind: "channel" } : { kind: "chan", id });
}

export function isSubscribed(channelID) {
    return subscribed(channelID);
}

export async function setChannelSubscription(channelID, subscribe) {
    const id = Number(channelID);
    if (!id) return false;
    if (!subscribe && id === V().state.myChannelID) {
        V().toast(t("chat.joinedSubscribed"), "info", "alert");
        return false;
    }
    const scope = captureScope(readChatServerScope);
    let err;
    try {
        err = await app().SubscribeChannelsForTab(scope.tabID, [id], !!subscribe);
    } catch (error) {
        err = String(error);
    }
    if (!chatServerIsCurrent(scope)) return false;
    if (err) {
        V().toast(t("chat.subscriptionFailed", { error: String(err) }), "warn");
        return false;
    }
    return true;
}

async function closeChannelTab(channelID) {
    const id = Number(channelID);
    if (id === V().state.myChannelID) {
        V().toast(t("chat.moveUnsubscribe"), "info", "alert");
        return;
    }
    if (tabSubscriptionChanges.has(id)) return;
    const scope = captureScope(readDMHistoryScope), name = "# " + channelName(id);
    const result = await confirmTabSubscription(id, false, scope);
    if (!dmHistoryScopeIsCurrent(scope) || !V().state.channels.some(channel => Number(channel.ChannelID) === id)) return;
    if (!result.ok) {
        if (!result.reported) V().toast(t("chat.tabsCloseFailed", { name }), "warn");
        return;
    }
    removeTabPin("ch:" + id);
    rememberClosedChat("ch:" + id, name);
    renderTabs();
}

// Sending a subscription request does not authorize membership. Wait for the
// authoritative server reply before consuming an undo entry or opening chat.
function confirmTabSubscription(id, subscribe, scope) {
    let resolveConfirmation;
    const confirmed = new Promise(resolve => { resolveConfirmation = resolve; });
    const request = {
        subscribe, scope, timer: 0,
        finish(ok, reported = false) {
            if (tabSubscriptionChanges.get(id) !== request) return;
            clearTimeout(request.timer);
            tabSubscriptionChanges.delete(id);
            resolveConfirmation({ ok, reported });
        },
    };
    tabSubscriptionChanges.set(id, request);
    request.timer = setTimeout(() => request.finish(false), 10_000);
    void setChannelSubscription(id, subscribe).then(sent => {
        if (!sent) request.finish(false, true);
    });
    return confirmed;
}

function rememberClosedChat(key, name) {
    recentlyClosedChats.delete(key);
    recentlyClosedChats.set(key, { key, name, scope: captureScope(readDMHistoryScope), pending: false });
    while (recentlyClosedChats.size > 10) recentlyClosedChats.delete(recentlyClosedChats.keys().next().value);
}

async function reopenClosedChat(entry) {
    const current = () => recentlyClosedChats.get(entry.key) === entry && dmHistoryScopeIsCurrent(entry.scope);
    if (!current() || entry.pending) return;
    if (entry.key.startsWith("dm:")) { V().openDirectMessages?.({ uid: entry.key.slice(3), name: entry.name }); return; }
    if (entry.key.startsWith(GROUP_TAB)) {
        const groupID = entry.key.slice(GROUP_TAB.length);
        recentlyClosedChats.delete(entry.key);
        closedGroupTabs.delete(`${V().state.activeTabID}:${groupID}`);
        groupTabs.set(groupID, { id: groupID, name: entry.name, unread: 0, unreadAt: undefined, latest: 0 });
        renderTabs();
        await openConversationsAt(groupID, 0, () => dmHistoryScopeIsCurrent(entry.scope));
        return;
    }
    const id = Number(entry.key.slice(3));
    if (!V().state.channels.some(channel => Number(channel.ChannelID) === id)) {
        recentlyClosedChats.delete(entry.key); renderTabs();
        V().toast(t("chat.tabsReopenFailed", { name: entry.name }), "warn");
        return;
    }
    if (subscribed(id)) { activateChannel(id); return; }
    if (tabSubscriptionChanges.has(id)) return;
    entry.pending = true; renderTabs();
    const result = await confirmTabSubscription(id, true, entry.scope);
    if (!current()) return;
    entry.pending = false;
    if (result.ok && subscribed(id)) activateChannel(id);
    else {
        renderTabs();
        if (!result.reported) V().toast(t("chat.tabsReopenFailed", { name: entry.name }), "warn");
    }
}

// Normalize the full authoritative subscription payload before replacing the
// local model. Keeping this boundary pure makes malformed bridge events a
// no-op and lets every caller use the same sorted, deduplicated IDs.
export function normalizeSubscriptionState(json) {
    const state = parseRuntimeObject(json);
    if (!state) return null;
    return [...new Set((state.channel_ids || []).map(Number).filter((id) => id > 0))]
        .sort((a, b) => a - b);
}

// closePM closes the TAB. Dropping the in-memory window is safe now that the
// conversation is on disk sealed: the next open replays it from the local log
// instead of starting empty. Destroying that log is a separate, explicit act
// (clearPMHistory) — closing a tab must never delete a conversation (122).
function closePM(uid) {
    const tab = pmTabs.get(uid);
    if (!tab) return;
    rememberClosedChat("dm:" + uid, tab.nick);
    closedDMPeers.add(uid);
    removeTabPin("dm:" + uid);
    pmTabs.delete(uid);
    store.delete("dm:" + uid);
    if (view.kind === "dm" && view.uid === uid) {
        $("chat-scope").value = "channel";
        V().setDirectTargetVisible(false);
        setView({ kind: "channel" });
        return;
    }
    renderTabs();
}

function closeGroupTab(groupID) {
    const tab = groupTabs.get(groupID);
    if (!tab) return;
    rememberClosedChat(GROUP_TAB + groupID, tab.name);
    removeTabPin(GROUP_TAB + groupID);
    closedGroupTabs.set(`${V().state.activeTabID}:${groupID}`, tab.latest || 0);
    groupTabs.delete(groupID);
    renderTabs();
}

// syncGroupTabs mirrors DM tab behaviour for private groups: an unread group
// message opens a tab (never activating it or taking focus), a closed tab
// returns only for a newer message, and muted groups never add a tab on their
// own. An authoritative list also removes tabs of groups the user left.
export function syncGroupTabs(tabID, generation, groups, uid, { authoritative = false } = {}) {
    const st = V().state;
    if (tabID !== st.activeTabID || generation !== st.serverGeneration || !Array.isArray(groups)) return;
    const muted = new Set(st.settings?.muted_conversations || []);
    const accepted = new Map();
    for (const group of groups) {
        const member = group?.members?.find(member => member.unique_id === uid);
        if (typeof group?.id === "string" && member && !member.pending) accepted.set(group.id, group);
    }
    let changed = false;
    if (authoritative) {
        for (const id of [...groupTabs.keys()]) {
            if (!accepted.has(id)) { groupTabs.delete(id); changed = true; }
        }
    }
    const pinned = new Set(tabLayoutOwner?.ready ? tabLayoutOwner.layout.pinned : []);
    for (const group of accepted.values()) {
        const latest = Number(group.latest_message_id) || 0;
        const count = Math.max(0, Number(group.unread_count) || 0);
        let tab = groupTabs.get(group.id);
        if (!tab) {
            const closedAt = closedGroupTabs.get(`${tabID}:${group.id}`);
            const arrived = count > 0 && !muted.has(group.id) && (closedAt === undefined || latest > closedAt);
            if (!arrived && !pinned.has(GROUP_TAB + group.id)) continue;
            closedGroupTabs.delete(`${tabID}:${group.id}`);
            recentlyClosedChats.delete(GROUP_TAB + group.id);
            tab = { id: group.id, name: group.name, unread: 0, unreadAt: undefined, latest: 0 };
            groupTabs.set(group.id, tab);
            changed = true;
        }
        if (tab.name !== group.name) { tab.name = group.name; changed = true; }
        if (tab.unread !== count) {
            if (count > tab.unread && !st.replayingTabID) tab.unreadAt = Date.now();
            if (!count) tab.unreadAt = undefined;
            tab.unread = count;
            changed = true;
        }
        tab.latest = Math.max(tab.latest, latest);
    }
    if (changed) renderTabs();
}

function tabLayoutFor(owner) {
    if (tabLayoutOwner?.owner === owner) return tabLayoutOwner;
    const record = { owner, layout: { order: [], pinned: [] }, ready: false, saved: null, pending: Promise.resolve(), revision: 0, closed: new Set() };
    tabLayoutOwner = record;
    record.loading = callDMHistory(owner, "ChatTabLayoutForContext").then(value => {
        if (tabLayoutOwner !== record || !dmOwnerIsCurrent(owner)) return;
        if (!value || !Array.isArray(value.order) || !Array.isArray(value.pinned)) throw new Error("Invalid chat layout");
        record.layout = { order: value.order, pinned: value.pinned, names: value.names || {} };
        record.saved = record.layout;
        record.ready = true;
        if (record.layout.pinned.some(key => record.closed.has(key))) {
            saveTabLayout({ ...record.layout, pinned: record.layout.pinned.filter(key => !record.closed.has(key)) });
        }
        renderTabs();
    }).catch(() => {
        // The identity/history path reports acquisition failures itself.
        if (owner.context && tabLayoutOwner === record && dmOwnerIsCurrent(owner)) V().toast(t("chat.tabsLoadFailed"), "warn");
    });
    return record;
}

function removeTabPin(key) {
    const record = tabLayoutOwner;
    if (!record || !dmOwnerIsCurrent(record.owner)) return;
    record.closed.add(key);
    if (record.ready && record.layout.pinned.includes(key)) saveTabLayout({ ...record.layout, pinned: record.layout.pinned.filter(id => id !== key) });
}

function saveTabLayout(layout) {
    const record = tabLayoutOwner;
    if (!record?.ready || !dmOwnerIsCurrent(record.owner)) return;
    // Keep human labels only for pinned DMs, in the same encrypted native file.
    const names = {};
    for (const key of layout.pinned) {
        if (!key.startsWith("dm:")) continue;
        const name = pmTabs.get(key.slice(3))?.nick || record.layout.names?.[key];
        if (typeof name !== "string") continue;
        const label = [...name.replace(/[\p{Cc}\p{Zl}\p{Zp}]/gu, "").trim()].slice(0, 64).join("");
        if (label) names[key] = label;
    }
    layout = { order: layout.order, pinned: layout.pinned, ...(Object.keys(names).length ? { names } : {}) };
    const revision = ++record.revision;
    record.layout = layout;
    renderTabs();
    // Each queued write retains the native owner it was created for.
    record.pending = record.pending.then(async () => {
        if (tabLayoutOwner !== record || !dmOwnerIsCurrent(record.owner)) return;
        try {
            const error = await callDMHistory(record.owner, "SaveChatTabLayoutForContext", layout);
            if (error) throw new Error(error);
            record.saved = layout;
        } catch {
            if (tabLayoutOwner !== record || !dmOwnerIsCurrent(record.owner) || record.revision !== revision) return;
            record.layout = record.saved;
            renderTabs();
            V().toast(t("chat.tabsSaveFailed"), "warn");
        }
    });
}

function renderTabs() {
    V()?.syncTrayUnread?.(); // every unread badge change re-renders the tab bar
    window.dispatchEvent(new CustomEvent("noxa-direct-changed"));
    const scope = captureScope(readDMHistoryScope);
    const current = () => dmHistoryScopeIsCurrent(scope);
    const items = [];
    for (const { id } of chanTabs.values()) {
        const badge = unread.get(id);
        const joined = id === V().state.myChannelID;
        items.push({
            key: "ch:" + id, name: "# " + channelName(id), fullName: "# " + (channelPath(V().state.channels, id) || channelName(id)),
            active: activeChannelID() === id && view.kind !== "global" && view.kind !== "dm",
            unread: badge?.n || 0, arrivedAt: badge?.unreadAt, mention: badge?.mention, mentions: badge?.mentions, replies: badge?.replies,
            title: t(joined ? "chat.joinedChannel" : "chat.subscribedChannel"),
            open: () => { if (current() && chanTabs.has(id)) activateChannel(id); },
            close: joined ? null : () => { if (current() && chanTabs.has(id)) closeChannelTab(id); },
        });
    }
    for (const tab of pmTabs.values()) {
        if (!(tab.unread > 0)) continue;
        const owns = () => current() && pmTabs.get(tab.uid) === tab;
        tab.nick = knownPeerName(tab.uid);
        items.push({
            key: "dm:" + tab.uid, name: peerName(tab.uid), active: view.kind === "dm" && view.uid === tab.uid,
            unread: tab.unread, arrivedAt: tab.unreadAt, offline: tab.offline,
            open: () => { if (owns()) V().openDirectMessages?.({ uid: tab.uid }); },
            close: () => { if (owns()) closePM(tab.uid); },
            clearHistory: () => { if (owns()) clearPMHistory(tab.uid, tab.nick); },
        });
    }
    for (const tab of groupTabs.values()) {
        if (!(tab.unread > 0)) continue;
        const owns = () => current() && groupTabs.get(tab.id) === tab;
        items.push({
            key: GROUP_TAB + tab.id, name: tab.name, title: t("group.tabTitle", { name: tab.name }),
            active: isPrivateGroupActive() && viewedConversationID() === tab.id,
            unread: tab.unread, arrivedAt: tab.unreadAt,
            open: () => { if (owns()) V().openDirectMessages?.({ groupID: tab.id }); },
            close: () => { if (owns()) closeGroupTab(tab.id); },
        });
    }
    const saved = items.length && V().state.activeTabID ? tabLayoutFor(getDMOwner()) : null;
    chatTabs?.render(items, saved?.layout || { order: [], pinned: [] }, {
        scope: JSON.stringify(scope), ready: !!saved?.ready,
        recentlyClosed: [...recentlyClosedChats.values()].reverse().filter(entry => dmHistoryScopeIsCurrent(entry.scope) && !items.some(item => item.key === entry.key))
            .map(entry => ({ ...entry, open: () => reopenClosedChat(entry) })),
    });
}

// --- Messages view accessors (dm-view.js) ---------------------------------------
// liveDirectConversations reports this session's DM tabs with their unread
// state and newest in-memory message; storedDirectPeers lists every sealed
// local log with its newest entry. Neither changes any state.
export function liveDirectConversations() {
    return [...pmTabs.values()].map(tab => ({
        uid: tab.uid, name: knownPeerName(tab.uid), unread: tab.unread || 0, offline: !!tab.offline,
        last: store.get("dm:" + tab.uid)?.msgs.at(-1) || null,
    }));
}

export async function storedDirectPeers() {
    const scope = captureScope(readDMHistoryScope);
    const peers = await callDMHistory(getDMOwner(), "DMHistoryPeersForContext");
    return dmHistoryScopeIsCurrent(scope) ? peers || [] : null;
}

export function directMessageFromEntry(entry) { return dmMsg(entry, ""); }
export function directPeerName(uid, supplied = "") { return peerName(uid, supplied); }
export function activeDirectPeer() { return view.kind === "dm" ? view.uid : ""; }
export function closeDirectConversation(uid) { closePM(uid); }
export function clearDirectHistory(uid) {
    if (pmTabs.has(uid)) void clearPMHistory(uid, peerName(uid));
}

// --- local DM history (122) ---------------------------------------------------
// A DM is true E2EE and the server keeps nothing, so the sealed per-peer log
// in client/chat_dm_history.go is the entire history: without these calls a conversation
// exists only until the process exits.

// dmMsg converts one stored DMEntry into the renderer's message shape. The
// local seq is deliberately NOT used as the id: an id addresses a SERVER row,
// and edit/delete/pin/react all key on it, so reusing a local counter there
// would aim those actions at an unrelated message.
function dmMsg(e, peerNick) {
    const st = V().state;
    const self = !!e.self;
    const mode = storedDMMode(e);
    const verified = mode === "e2e";
    return {
        id: 0,
        localSeq: Number(e.seq) || 0,
        from: e.from_nickname || (self ? st.myNickname : peerNick) || "?",
        fromUID: e.from_unique_id || "",
        text: e.body || "",
        ts: (Number(e.sent_at) || 0) * 1000,
        edited: !!e.edited,
        deleted: !!e.deleted,
        reactions: null,
        mentions: [],
        e2e: false,
        direct: true,
        enc: verified,
        encVerified: verified,
        encMode: mode,
        localUnverified: !verified,
        offline: !!e.offline,
        clientMsgID: e.client_msg_id || "",
        // A noxa-olm-v1 record (projected by Go from the protected archive)
        // is identified by protocol + sender + logical ID, never by number.
        protocol: e.protocol || "",
        ratchetKey: e.key || "",
        pending: !!e.protocol && self && e.status === "pending",
        failed: !!e.protocol && self && (e.status === "rejected" || e.status === "aborted"),
        channelID: null,
        self,
        mentioned: false,
        // (28) Disappearing messages, recorded by Go in the sealed log.
        ttl: Number(e.ttl) || 0,
        expiresAt: Number(e.expires_at) || 0,
        expired: !!e.expired,
        timer: typeof e.timer === "number" ? e.timer : null,
    };
}

// storedDMMode maps a local DM record to its badge mode. A verified record
// without a mode predates the field, so it was end-to-end. DMs are end-to-end
// only: a record verified as "server" (the retired fallback) shows as
// downgraded, never as verified. An unverified legacy record keeps the text
// the user already saw, under a warning badge.
function storedDMMode(e) {
    if (!e.enc_verified) return encModeFrom(false, e.enc_mode);
    if (!e.enc_mode || e.enc_mode === "e2e") return "e2e";
    return e.enc_mode === "server" ? DOWNGRADED : "";
}

// ensureDMHistory replays a peer's log into its store once per session. It
// runs in FRONT of whatever already arrived live, so a message that landed
// before the tab was opened stays newest instead of being replayed twice.
async function ensureDMHistory(uid) {
    const key = "dm:" + uid;
    const st = getStore(key);
    if (st.loaded || st.loading || !uid) return false;
    const scope = captureScope(readDMHistoryScope);
    const owner = getDMOwner();
    const attempt = Symbol();
    st.dmLoadAttempt = attempt;
    const current = () => dmHistoryScopeIsCurrent(scope) && store.get(key) === st && st.dmLoadAttempt === attempt;
    st.loading = true;
    try {
        const rows = await callDMHistory(owner, "DMHistoryLoadForContext", uid);
        // A read may already hold the deleted file's contents. Wait for an
        // overlapping clear: success invalidates this load, failure keeps it.
        if (st.dmClearPending) await st.dmClearPending;
        if (!current()) return false;
        const nick = peerName(uid);
        const liveKey = (m) => m.clientMsgID ? JSON.stringify([m.protocol || "", m.protocol ? m.fromUID : "", m.clientMsgID]) : "";
        const live = new Set(st.msgs.map(liveKey).filter(Boolean));
        const older = (rows || []).map((e) => dmMsg(e, nick))
            .filter((m) => !m.clientMsgID || !live.has(liveKey(m)));
        st.msgs = older.concat(st.msgs);
        // The conversation exists now: its locked placeholders may show.
        applyQuarantinePlaceholders();
        const tab = pmTabs.get(uid);
        if (tab) tab.nick = knownPeerName(uid);
        renderTabs();
        const max = V().state.settings?.chat_max_lines || 200;
        while (st.msgs.length > Math.max(max, PAGE)) st.msgs.shift();
    } catch (e) {
        if (!current()) return false;
        V().toast(t("chat.dmUnavailable", { error: String(e) }), "warn");
    } finally {
        if (current()) {
            st.loading = false;
            st.loaded = true;
        }
    }
    return true;
}

// dmRecord writes one DM — sent or received — to the peer's sealed log. The
// Go layer de-duplicates on client_msg_id, so an offline spool replayed after
// a reconnect does not double the conversation.
function dmRecord(peer, nick, m) {
    if (!peer) return;
    const scope = captureScope(readDMHistoryScope);
    const st = store.get("dm:" + peer);
    const tab = pmTabs.get(peer);
    const owner = getDMOwner();
    const reportFailure = err => {
        if (!dmHistoryScopeIsCurrent(scope) || store.get("dm:" + peer) !== st || pmTabs.get(peer) !== tab || !err || dmPersistWarned) return;
        dmPersistWarned = true;
        V().toast(t("chat.dmNotSaved", { error: String(err) }), "warn");
    };
    callDMHistory(owner, "DMHistoryAppendForContext", peer, knownPeerName(peer, nick), {
        from_unique_id: m.fromUID,
        from_nickname: m.from,
        body: m.text,
        sent_at: Math.floor(m.ts / 1000),
        self: m.self,
        client_msg_id: m.clientMsgID,
        offline: m.offline,
        enc_verified: m.encVerified,
        enc_mode: m.encVerified ? m.encMode : encModeFrom(false, m.encMode),
    }).then(reportFailure).catch(reportFailure);
}

// clearPMHistory is the ONLY path that destroys a conversation, and it says so
// before it does: the server never had a copy to fall back on (122).
async function clearPMHistory(uid, nick) {
    const key = "dm:" + uid;
    const st = getStore(key);
    if (st.dmClearAttempt) return;
    const scope = captureScope(readDMHistoryScope);
    const owner = getDMOwner();
    const tab = pmTabs.get(uid);
    const attempt = Symbol();
    st.dmClearAttempt = attempt;
    let finishClear;
    const current = () => dmHistoryScopeIsCurrent(scope) && store.get(key) === st && pmTabs.get(uid) === tab && st.dmClearAttempt === attempt;
    try {
        const confirmed = await confirmDialog({
            title: t("chat.deleteHistoryTitle"),
            message: t("chat.dmDeleteHelp", { name: nick }),
            confirmLabel: t("chat.deleteHistoryConfirm"),
            danger: true,
            serverScoped: true,
        });
        if (!confirmed || !current()) return;
        const cleared = new Set(st.msgs);
        st.dmClearPending = new Promise(resolve => { finishClear = resolve; });
        const err = await callDMHistory(owner, "DMHistoryClearForContext", uid);
        if (!current()) return;
        if (err) throw new Error(err);
        st.msgs = st.msgs.filter(message => !cleared.has(message));
        st.dmLoadAttempt = null;
        st.loading = false;
        st.loaded = true;
        if (view.kind === "dm" && view.uid === uid) renderView();
        V().toast(t("chat.dmDeleted", { name: nick }), "info");
    } catch (err) {
        if (current()) V().toast(t("chat.dmClearFailed", { error: String(err) }), "warn");
    } finally {
        if (st.dmClearAttempt === attempt) {
            st.dmClearAttempt = null;
            st.dmClearPending = null;
        }
        finishClear?.();
    }
}

// restorePMTabs gives conversations with a stored log their tab back, so a
// restart shows them without waiting for the peer to speak first.
async function restorePMTabs() {
    const scope = captureScope(readDMHistoryScope);
    const owner = getDMOwner();
    const attempt = Symbol();
    dmRestoreAttempt = attempt;
    let peers = [];
    const saved = V().state.activeTabID ? tabLayoutFor(owner) : null;
    try {
        peers = await callDMHistory(owner, "DMHistoryPeersForContext");
        await saved?.loading;
    } catch {
        return; // no local storage path yet
    }
    if (!dmHistoryScopeIsCurrent(scope) || dmRestoreAttempt !== attempt) return;
    let added = false;
    const pinned = new Set(saved?.layout.pinned.filter(key => key.startsWith("dm:")).map(key => key.slice(3)) || []);
    const peerByID = new Map((peers || []).map(peer => [peer.unique_id, peer]));
    const members = new Map((V().state.clients || []).map(member => [member.unique_id, member]));
    const restored = [...pinned].map(uid => ({
        unique_id: uid, nickname: members.get(uid)?.nickname || peerByID.get(uid)?.nickname || saved.layout.names?.["dm:" + uid],
    })).concat((peers || []).filter(peer => !pinned.has(peer.unique_id)).slice(0, DM_RESTORE_TABS));
    for (const p of restored) {
        if (!p.unique_id || pmTabs.has(p.unique_id) || closedDMPeers.has(p.unique_id)) continue;
        pmTabs.set(p.unique_id, {
            uid: p.unique_id, nick: knownPeerName(p.unique_id, p.nickname),
            unread: 0, offline: false, pendingRead: "",
        });
        added = true;
    }
    if (added) renderTabs();
}

function showNewPill() {
    const pill = $("chat-newpill");
    if (getStore(activeKey()).detached && !newCount) {
        // (601) Viewing a window of older history.
        pill.textContent = t("chat.jumpPresent") + " ↓";
        pill.setAttribute("aria-label", t("chat.jumpPresent"));
    } else {
        pill.textContent = t(newCount === 1 ? "chat.newOne" : "chat.newMany", { count: newCount }) + " ↓";
        pill.setAttribute("aria-label", t("chat.jumpNew", { count: newCount }));
    }
    pill.classList.remove("hidden");
}

function captureScrollAnchor(log) {
    if (atBottom) return null;
    const top = log.getBoundingClientRect().top;
    const row = [...log.querySelectorAll(".msg[data-scroll-key]:not(.hidden)")].find(el => el.getBoundingClientRect().bottom > top);
    return row ? { id: row.dataset.scrollKey, offset: row.getBoundingClientRect().top - top, scrollTop: log.scrollTop } : null;
}

function restoreScrollAnchor(log, anchor) {
    if (!anchor) return;
    const row = [...log.querySelectorAll(".msg[data-scroll-key]")].find(el => el.dataset.scrollKey === anchor.id);
    if (row) log.scrollTop += row.getBoundingClientRect().top - log.getBoundingClientRect().top - anchor.offset;
    else log.scrollTop = anchor.scrollTop;
}

// logItems lists the rows of a log in order: messages, plus the "— new
// messages —" divider (121) before the first message newer than the
// persisted last-read pointer.
function logItems(msgs, lastRead) {
    const items = [];
    let dividerPlaced = false;
    for (const m of msgs) {
        if (!dividerPlaced && lastRead !== null && m.id > lastRead && !m.self) {
            items.push({ key: "chat-new-divider", divider: true });
            dividerPlaced = true;
        }
        items.push({ key: ensureRenderKey(m), m });
    }
    return items;
}

function renderItem(item) {
    if (!item.divider) {
        const el = renderMsg(item.m);
        // A row re-rendered during its jump highlight keeps it.
        if (flashing && flashing.id === item.m.id && Date.now() < flashing.until) el.classList.add("flash");
        return el;
    }
    const div = document.createElement("div");
    div.className = "chat-new-divider";
    div.dataset.scrollKey = item.key;
    div.textContent = t("polish.newMessages");
    return div;
}

export { readDMHistoryScope, dmHistoryScopeIsCurrent, dmOwnerIsCurrent, getDMOwner, callDMHistory, resetDMOwner, onDMIdentityChanged, knownPeerName, peerName, directRecipientID, activatePM, openE2EEDiagnostics, activateChannel, saveTabLayout, renderTabs, dmMsg, ensureDMHistory, dmRecord, restorePMTabs, showNewPill, captureScrollAnchor, restoreScrollAnchor, logItems, renderItem };
