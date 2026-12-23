import { createActivityHistory } from "./activity-history.js";
import { renderVoiceMessage } from "./voice-messages.js";
import { isPrivateGroupActive, openConversationsAt } from "./conversations.js";
import { mergeReadMarker } from "./read-markers.js";
import { sessionUserID } from "./session-identity.js";
import { encryptionBadge } from "./message-encryption.js";
import { closeDialog, isCurrentServerDialog, mountServerDialog } from "./modal.js";
import { captureScope } from "./scoped-actions.js";
import { t } from "./i18n.js";
import { V, $, app, PAGE, view, store, unread, pmTabs, flashMsg, setView, openChannelTab } from "./chat-ui.js";
import { getStore, activeKey, activeChannelID, readChatServerScope, chatServerIsCurrent, subscribed, normalize, attribute, persistSettings } from "./chat-ui-helpers.js";
import { encryptionBadgeElement, renderBody } from "./chat-ui-render.js";
import { ensureHistory, jumpToMessage } from "./chat-ui-history.js";
import { renderSharedRichText, bindSharedLinks } from "./chat-ui-attachments.js";
import { readDMHistoryScope, dmHistoryScopeIsCurrent, dmOwnerIsCurrent, getDMOwner, callDMHistory, knownPeerName, peerName, openPM, renderTabs, dmMsg } from "./chat-ui-views.js";

export function unreadFor(chID) {
    return unread.get(chID) || null;
}

// Sidebar shell (app-shell.js): the "Messages" row counts direct messages;
// private groups are added from the conversation list. The quick switcher
// lists the open DM peers and resolves the chat currently on screen.
export function directUnreadTotal() {
    let total = 0;
    for (const peer of pmTabs.values()) total += peer.unread || 0;
    return total;
}
export function directPeers() {
    return [...pmTabs.values()].map(({ uid, nick, unread, unreadAt }) => ({ uid, nick, unread: unread || 0, unreadAt: unreadAt || 0 }));
}
export function activeChatKey() { return activeKey(); }

// Tray counter (main.js): the same badges unreadMessageReferences lists.
export function unreadTotal() {
    let total = 0;
    for (const [channelID, value] of unread) if (channelID === 0 || subscribed(channelID)) total += value.n || 0;
    for (const peer of pmTabs.values()) total += peer.unread || 0;
    return total;
}

export function unreadMessageReferences() {
    const channels = [...unread.entries()].filter(([channelID]) => channelID === 0 || subscribed(channelID)).map(([channelID, value]) => ({
        kind: "channel", channel_id: channelID,
        message_id: getStore(`ch:${channelID}`).msgs.filter(message => !message.self && message.id).at(-1)?.id || 0,
        name: V().state.channels.find(channel => Number(channel.ChannelID) === channelID)?.Name || (channelID ? `#${channelID}` : "Global"),
        count: value.n, mention: value.mention,
    }));
    return channels.concat([...pmTabs.values()].filter(peer => peer.unread > 0).map(peer => ({ kind: "dm", peer_id: peer.uid, name: peer.nick, count: peer.unread })));
}

// A channel message is shown in its own log when that log is on screen or can
// be opened without a new subscription: the window around it (601) keeps the
// store free of paging gaps. Everything else opens an authenticated context
// dialog.
export async function jumpMessageReference(reference, options = {}) {
    const destinationCurrent = () => !options.isCurrent || options.isCurrent();
    if (!destinationCurrent()) return;
    if (reference.kind === "group") {
        await openConversationsAt(reference.group_id, reference.message_id || 0, destinationCurrent);
        return;
    }
    if (reference.kind === "dm") {
        if (!reference.client_message_id && !reference.local_seq) { openPM(reference.peer_id, reference.name); return; }
        const owner = getDMOwner();
        const rows = await callDMHistory(owner, "DMHistoryLoadForContext", reference.peer_id);
        if (!dmOwnerIsCurrent(owner) || !destinationCurrent()) return;
        const entry = rows.find(row => reference.client_message_id ? row.client_msg_id === reference.client_message_id : Number(row.seq) === Number(reference.local_seq));
        if (!entry) { V().toast(t("messages.notFound"), "warn", "alert", { bypassDND: !!options.continueConversation }); return; }
        const index = rows.indexOf(entry), name = pmTabs.get(reference.peer_id)?.nick || reference.peer_id;
        const context = rows.slice(Math.max(0, index - 19), index + 1).map(row => dmMsg(row, name));
        showMessageReferenceContext(`DM · ${name}`, context, context.at(-1), options.continueConversation
            ? () => { if (dmOwnerIsCurrent(owner)) openPM(reference.peer_id, name); } : null);
        return;
    }
    const scope = captureScope(readChatServerScope);
    const channelID = Number(reference.channel_id), targetID = Number(reference.message_id);
    if (!targetID) { if (channelID) await openChannelTab(channelID); else setView({ kind: "global" }); return; }
    const page = await app().ChatHistoryForTab(scope.tabID, channelID, targetID + 1, 20);
    if (!chatServerIsCurrent(scope) || !destinationCurrent()) return;
    if (!(page.messages || []).some(message => message.id === targetID && !message.deleted && message.enc_verified)) {
        V().toast(t("messages.notFound"), "warn", "alert", { bypassDND: !!options.continueConversation }); return;
    }
    // No channel on screen (a DM, the join view) is not the global chat.
    const onScreen = () => !isPrivateGroupActive() && $("chat-log").getClientRects().length
        && (channelID ? channelID === activeChannelID() : view.kind === "global");
    // A private group on screen stays: its reader did not ask to leave it.
    if (options.continueConversation && !onScreen() && !isPrivateGroupActive() && (!channelID || subscribed(channelID))) {
        if (channelID) await openChannelTab(channelID); else setView({ kind: "global" });
    }
    if (onScreen()) {
        if (flashMsg(targetID)) return;
        await ensureHistory(activeKey());
        if (!chatServerIsCurrent(scope) || !destinationCurrent()) return;
        if (onScreen() && await jumpToMessage(targetID, "", destinationCurrent)) return;
        if (!chatServerIsCurrent(scope) || !destinationCurrent()) return;
    }
    const messages = [...page.messages].reverse().map(message => attribute(normalize(message, channelID)));
    const name = V().state.channels.find(channel => Number(channel.ChannelID) === channelID)?.Name || (channelID ? `#${channelID}` : "Global");
    showMessageReferenceContext(name, messages, messages.find(message => message.id === targetID), options.continueConversation
        ? () => { if (chatServerIsCurrent(scope)) { if (channelID) void openChannelTab(channelID); else setView({ kind: "global" }); } } : null);
}

function showMessageReferenceContext(name, messages, target, continueConversation = null) {
    const overlay = document.createElement("div"); overlay.className = "dlg-overlay";
    const box = document.createElement("section"); box.className = "dlg message-tools-dialog";
    const heading = document.createElement("h2"); heading.textContent = name;
    const list = document.createElement("div"); list.className = "message-tools-list";
    bindSharedLinks(list);
    for (const message of messages) {
        const row = document.createElement("article"); row.className = "message-tool-result"; row.dataset.messageId = String(message.id);
        const author = document.createElement("strong"); author.textContent = message.from || "?";
        // The same provenance decision as the chat log: a downgraded or
        // unverified body keeps its warning badge, and a refused body is
        // replaced by its refusal text instead of being rendered.
        const badge = encryptionBadge(message);
        const lock = encryptionBadgeElement(badge);
        if (lock) author.append(" ", lock);
        if (badge.kind === "warning") row.classList.add("missing-key");
        const body = document.createElement("p");
        if (message.deleted) body.textContent = t("polish.deleted");
        else if (badge.bodyKey) body.textContent = t(badge.bodyKey);
        // Attachment secrets remain inside the existing scoped renderer.
        else renderBody(body, message);
        row.append(author, body); list.append(row);
        if (message === target) row.classList.add("message-reference-flash");
    }
    const close = document.createElement("button"); close.textContent = t("messages.close"); close.onclick = () => closeDialog(overlay);
    box.append(heading, list);
    if (continueConversation) {
        const open = document.createElement("button"); open.textContent = t("messages.openConversation");
        open.onclick = () => { if (!isCurrentServerDialog(overlay)) return; closeDialog(overlay); continueConversation(); };
        box.append(open);
    }
    box.append(close); overlay.append(box); mountServerDialog(overlay);
    list.querySelector(".message-reference-flash")?.scrollIntoView({ block: "center" });
}

// Loaded live messages supplement authenticated history without opening tabs.
function activityEntry(kind, id, name, message) {
    const reference = kind === "dm"
        ? { kind, peer_id: id, client_message_id: message.clientMsgID || "", local_seq: message.localSeq || 0 }
        : kind === "group" ? { kind, group_id: id, message_id: message.id }
        : { kind, channel_id: Number(id), message_id: message.id };
    return { key: `${kind}:${id}:${message.id || message.clientMsgID || message.localSeq}`, reference, name, message,
        cursor: kind === "dm" ? message.localSeq : message.id };
}

export function activityMessages() {
    const state = V().state;
    if (!state.myClientID || !state.myUniqueID) return [];
    const entries = [];
    for (const [key, value] of store) {
        const dm = key.startsWith("dm:"), id = key.slice(3);
        if (!dm && Number(id) !== 0 && !state.channels.some(c => c.ChannelID === Number(id) && c.SystemKind !== "home")) continue;
        for (const message of value.msgs) entries.push(activityEntry(dm ? "dm" : "channel", id,
            dm ? peerName(id) : (state.channels.find(c => c.ChannelID === Number(id))?.Name || "Global"), message));
    }
    return entries;
}

export function activityHistory(current, changed) {
    const captured = captureScope(readDMHistoryScope), owner = getDMOwner();
    const valid = () => current() && dmHistoryScopeIsCurrent(captured) && dmOwnerIsCurrent(owner);
    const request = command => app().ConversationForTab(captured.tabID, command);
    const denied = error => /permission|denied|not a member|publish an encryption key|not supported/i.test(String(error));
    return createActivityHistory({ current: valid, changed,
        async listSources() {
            const [peers, groups] = await Promise.allSettled([
                callDMHistory(owner, "DMHistoryPeersForContext"), request({ action: "list" }),
            ]);
            if (!valid()) return [];
            const channels = [{ ChannelID: 0, Name: "Global" }, ...V().state.channels.filter(channel => channel.SystemKind !== "home")];
            const result = channels.map(channel => ({ key: `channel:${channel.ChannelID}`, kind: "channel", id: channel.ChannelID, name: channel.Name }));
            for (const peer of peers.status === "fulfilled" ? peers.value || [] : []) result.push({ key: `dm:${peer.unique_id}`, kind: "dm", id: peer.unique_id, name: knownPeerName(peer.unique_id, peer.nickname) });
            for (const group of groups.status === "fulfilled" ? groups.value?.conversations || [] : []) {
                if (!group.members?.some(member => member.unique_id === sessionUserID(V().state) && !member.pending)) continue;
                result.push({ key: `group:${group.id}`, kind: "group", id: group.id, name: group.name });
            }
            const failed = [peers, groups].some(result => result.status === "rejected" && !denied(result.reason) && !/private groups unavailable|unsupported/i.test(String(result.reason)));
            return { sources: [...new Map(result.map(source => [source.key, source])).values()], failed };
        },
        async loadPage(source, before) {
            if (!valid()) throw new Error("Activity owner changed");
            let rows, messages, size = PAGE;
            try {
                if (source.kind === "channel") {
                    rows = (await app().ChatHistoryForTab(captured.tabID, source.id, before, size))?.messages || [];
                    messages = rows.map(row => attribute(normalize(row, source.id)));
                } else if (source.kind === "dm") {
                    rows = (await callDMHistory(owner, "DMHistoryLoadForContext", source.id) || [])
                        .filter(row => !before || Number(row.seq) < before).sort((a, b) => b.seq - a.seq).slice(0, size);
                    messages = rows.map(row => dmMsg(row, source.name));
                } else {
                    size = 25;
                    rows = (await request({ action: "history", id: source.id, before_id: before }))?.messages || [];
                    messages = rows.map(row => attribute(normalize({ ...row, from: peerName(row.from_unique_id), sent_at: row.created_at,
                        enc_mode: row.enc_verified ? "e2e" : "" }, null)));
                }
            } catch (error) {
                if (denied(error)) return { entries: [], denied: true };
                throw error;
            }
            const entries = messages.map(message => activityEntry(source.kind, source.id, source.name, message));
            const ids = entries.map(entry => entry.cursor).filter(id => id > 0);
            const cursor = ids.length ? Math.min(...ids) : 0;
            return { entries, cursor, more: rows.length >= size && cursor > 0 && (!before || cursor < before) };
        },
    });
}

export function renderActivityMessage(container, entry) {
    if (entry.reference.kind !== "group") {
        renderBody(container, { ...entry.message, isDM: entry.reference.kind === "dm" });
        return;
    }
    const scope = captureScope(readChatServerScope), id = entry.reference.group_id;
    const current = () => container.isConnected && chatServerIsCurrent(scope);
    const download = ref => app().DownloadConversationAttachmentForTab(scope.tabID, id, ref.storage, ref.key);
    const voiceDownload = ref => download(ref).catch(error => {
        if (!ref.key || !current()) throw error;
        return app().DownloadChatAttachmentForTab(scope.tabID, 0, ref.storage, ref.key);
    });
    if (renderVoiceMessage(container, entry.message.text, { tabID: scope.tabID, channelID: 0, isCurrent: current, download: voiceDownload })) return;
    renderSharedRichText(container, entry.message.text, {
        download,
        previewCurrent: current, saveCurrent: current,
        save: (ref, name) => app().SaveConversationAttachmentForTab(scope.tabID, id, ref.storage, ref.key, name),
    });
}

// (458) applyRemoteRead merges a read position another device of this account
// reported (read-sync.js). Positions only move forward: a channel marker with
// an id advances last_read_channels to max(local, remote) and clears the badge
// only when nothing newer is known here; a marker without an id (the other
// device opened the chat) clears the badge the way our own view would.
export function applyRemoteRead(marker) {
    if (!marker || !marker.id) return;
    if (marker.scope === "channel") {
        const chID = Number(marker.id);
        if (!Number.isFinite(chID) || chID < 0) return; // 0 is global chat
        const s = V().state.settings;
        if (marker.messageID && s) {
            s.last_read_channels = s.last_read_channels || {};
            const next = mergeReadMarker(s.last_read_channels[chID], marker.messageID);
            if (next > (Number(s.last_read_channels[chID]) || 0)) { s.last_read_channels[chID] = next; persistSettings(); }
        }
        if (!unread.has(chID)) return;
        const msgs = store.get(`ch:${chID}`)?.msgs || [];
        const newest = msgs.length ? msgs[msgs.length - 1].id : 0;
        if (marker.messageID && newest > marker.messageID) return;
        unread.delete(chID);
        V().renderTree();
        renderTabs();
        return;
    }
    if (marker.scope === "dm") {
        const tab = pmTabs.get(marker.id);
        if (!tab?.unread) return;
        tab.unread = 0;
        tab.unreadAt = undefined;
        renderTabs();
    }
}
