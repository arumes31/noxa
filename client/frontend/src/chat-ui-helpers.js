import { isPrivateGroupActive } from "./conversations.js";
import { mergeReadMarker } from "./read-markers.js";
import { sessionUserID } from "./session-identity.js";
import { encModeFrom } from "./message-encryption.js";
import { parseRuntimeObject } from "./runtime-json.js";
import { scopeIsCurrent } from "./scoped-actions.js";
import { V, $, app, view, subscriptions, store, unread, pmTabs, activeSend, pendingFiles, chatViewGeneration, reconnectAnnouncementBatches, sendMessage, reportRead } from "./chat-ui.js";
import { mentionsMe } from "./chat-ui-mentions.js";
import { renderTabs } from "./chat-ui-views.js";
import { markRead } from "./chat-ui-virtual.js";

let reconnectAnnouncementUntil = 0;

// Persist debounce for settings writes (last-read, dismissed announcement).
let persistTimer = null;

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

function getStore(key) {
    if (!store.has(key)) {
        // truncated (103): the server capped a page's key bundle, so some rows
        // in it stayed sealed for a reason that is transient, not permanent.
        store.set(key, { msgs: [], hasMore: true, end: false, loading: false, loaded: false, truncated: false });
    }
    return store.get(key);
}

// (501) Windows notification helpers. The key matches native-toast.js
// ("dm:<peer>" or "ch:<channel>"). By default only a chat that is actually on
// screen counts (not behind Files, hidden or unfocused); { visible: false }
// asks for the selected view regardless.
export function activeConversationKey({ visible = true } = {}) {
    if (isPrivateGroupActive()) return null;
    const key = activeKey();
    return !visible || chatSurfaceVisible(key) ? key : null;
}

// quickReplyToActive sends text through the normal composer if expectedKey is
// the selected view. An unsent draft (text or staged files) is never
// replaced: the reply is appended to it and left for the user. Returns
// "sent", "draft", "kept" (the send failed; the reply stays in the composer)
// or false.
export async function quickReplyToActive(expectedKey, text) {
    const input = $("chat-text");
    if (!input || activeConversationKey({ visible: false }) !== expectedKey || !String(text).trim()) return false;
    if (activeSend || input.value.trim() || pendingFiles.length) {
        // The DM/channel composer is a single-line input: join with a space.
        const separator = input.value.trim() ? (input.tagName === "TEXTAREA" ? "\n" : " ") : "";
        input.value = input.value.replace(/\s+$/, "") + separator + text;
        input.dispatchEvent(new Event("input", { bubbles: true }));
        return "draft";
    }
    input.value = text;
    input.dispatchEvent(new Event("input", { bubbles: true }));
    try {
        await sendMessage();
    } catch {
        return "kept";
    }
    const failed = !$("chat-send-error")?.classList.contains("hidden");
    return failed || input.value.includes(text) ? "kept" : "sent";
}

// markConversationSeen clears local unread state for a notification's
// conversation without opening it. Read receipts stay tied to actually
// viewing a direct conversation, so none is sent here; a channel's read
// position follows the notified message, like reading it elsewhere.
export function markConversationSeen(reference) {
    if (reference?.kind === "dm" && typeof reference.peer_id === "string") {
        const tab = pmTabs.get(reference.peer_id);
        if (!tab) return false;
        tab.unread = 0;
        renderTabs();
        return true;
    }
    if ((reference?.kind === "channel" || reference?.kind === "thread") && Number.isSafeInteger(reference.channel_id)) {
        const chID = reference.channel_id;
        const settings = V().state.settings;
        const messageID = Number(reference.message_id) || 0;
        if (settings && messageID > 0) {
            settings.last_read_channels ||= {};
            const next = mergeReadMarker(settings.last_read_channels[chID], messageID);
            if (next > (Number(settings.last_read_channels[chID]) || 0)) {
                settings.last_read_channels[chID] = next;
                persistSettings();
            }
        }
        markRead("ch:" + chID);
        unread.delete(chID);
        reportRead("channel", chID);
        V().renderTree?.();
        renderTabs();
        return true;
    }
    return false;
}

function activeKey() {
    const st = V().state;
    if (view.kind === "global") return "ch:0";
    if (view.kind === "dm") return "dm:" + view.uid;
    if (view.kind === "chan") return "ch:" + view.id;
    return "ch:" + (st.myChannelID || 0);
}
export function activeChannelID() {
    if (view.kind === "chan") return view.id;
    if (view.kind === "channel") return V().state.myChannelID || null;
    return null;
}

// Export may open two dialogs before it talks to the backend. Preserve the
// exact scope selected at the first click so a channel move cannot export a
// different conversation than the one the user confirmed.
function readExportScope() {
    const exportView = view;
    return {
        generation: V().state.serverGeneration,
        tabID: V().state.activeTabID,
        viewGeneration: chatViewGeneration,
        kind: exportView.kind,
        channelID: exportView.kind === "global" ? 0 : (activeChannelID() || 0),
        uid: exportView.kind === "dm" ? exportView.uid : "",
    };
}

function exportScopeIsCurrent(scope) {
    return scopeIsCurrent(scope, readExportScope);
}

function readChatServerScope() {
    return { generation: V().state.serverGeneration, tabID: V().state.activeTabID };
}

function chatServerIsCurrent(scope) {
    return scopeIsCurrent(scope, readChatServerScope);
}

function scanProgressCount(data, requestID) {
    const progress = parseRuntimeObject(data);
    return progress?.request_id === requestID && Number.isSafeInteger(progress.scanned) && progress.scanned >= 0
        ? progress.scanned : null;
}

function readAttachmentSaveScope(channelID) {
    return {
        generation: V().state.serverGeneration,
        tabID: V().state.activeTabID,
        viewGeneration: chatViewGeneration,
        channelID,
        viewKey: activeKey(),
    };
}

function attachmentSaveScopeIsCurrent(scope) {
    return scopeIsCurrent(scope, () => readAttachmentSaveScope(scope.channelID));
}

// Inline attachment previews are scoped to the same immutable chat identity
// as native saves. A delayed encrypted download must never populate a view the
// user has since left (or a freshly connected server using the same channel).
function readInlineAttachmentScope(channelID) {
    return readAttachmentSaveScope(channelID);
}

function inlineAttachmentScopeIsCurrent(scope, wrap) {
    return wrap.isConnected && scopeIsCurrent(scope, () => readInlineAttachmentScope(scope.channelID));
}

function chatSurfaceVisible(key) {
    const workspace = document.getElementById("app");
    const chatTab = document.getElementById("tab-chat");
    const chatPane = document.getElementById("chat-pane");
    return !isPrivateGroupActive() && key === activeKey() && document.visibilityState === "visible" && document.hasFocus() &&
        workspace && !workspace.classList.contains("hidden") && workspace.getAttribute("aria-hidden") !== "true" &&
        chatTab?.getAttribute("aria-selected") === "true" && !chatPane?.hidden;
}

function chatAnnouncementAllowed(event, ctx, key) {
    if (!chatSurfaceVisible(key)) return false;
    return window.__noxaNotify?.notificationOutputAllowed?.(event, ctx, "toast") ?? true;
}

function chatAnnouncementText(message) {
    return `${message.from || "Someone"}: ${String(message.text || "message").slice(0, 160)}`;
}

export function beginReconnectAnnouncementBatch(durationMs = 12000) {
    reconnectAnnouncementUntil = Math.max(reconnectAnnouncementUntil, Date.now() + Math.max(0, durationMs));
}

export function cancelReconnectAnnouncementBatch() {
    reconnectAnnouncementUntil = 0;
    for (const batch of reconnectAnnouncementBatches.values()) {
        if (batch.timer) clearTimeout(batch.timer);
    }
    reconnectAnnouncementBatches.clear();
}

function queueReconnectAnnouncement(key, message, event, ctx) {
    if (Date.now() >= reconnectAnnouncementUntil) return false;
    const batch = reconnectAnnouncementBatches.get(key) || {
        n: 0, names: new Set(), event, ctx, timer: null,
    };
    batch.n++;
    if (message.from) batch.names.add(message.from);
    batch.event = event;
    batch.ctx = ctx;
    if (batch.timer) clearTimeout(batch.timer);
    batch.timer = setTimeout(() => {
        reconnectAnnouncementBatches.delete(key);
        if (!chatAnnouncementAllowed(batch.event, batch.ctx, key)) return;
        const from = batch.names.size === 1 ? ` from ${[...batch.names][0]}` : "";
        V().announceLive(`${batch.n} message${batch.n === 1 ? "" : "s"}${from} received after reconnect`);
    }, 700);
    reconnectAnnouncementBatches.set(key, batch);
    return true;
}

function eligibleChatAnnouncement(message, key, event, ctx, allowed) {
    if (message.self || message.offline || !allowed) return "";
    if (queueReconnectAnnouncement(key, message, event, ctx)) return "";
    return chatAnnouncementText(message);
}

// channelName resolves a channel id to its tree name, falling back to the id
// so a tab for a channel the snapshot has not caught up with still reads.
function channelName(id) {
    const ch = V().state.channels.find((c) => c.ChannelID === id);
    return ch ? ch.Name : String(id);
}

function subscribed(channelID) {
    return subscriptions.includes(Number(channelID));
}

// normalize converts a live ChatBroadcast or a ChatHistoryEntry into the
// message shape the renderer uses.
function normalize(d, chID) {
    let ts = Date.now();
    if (typeof d.sent_at === "number") ts = d.sent_at < 1e12 ? d.sent_at * 1000 : d.sent_at;
    else if (typeof d.sent_at === "string" && d.sent_at) ts = Date.parse(d.sent_at) || ts;
    const channelID = chID !== undefined ? chID
        : (d.channel_id !== undefined && d.channel_id !== null && d.channel_id !== "" ? Number(d.channel_id) : null);
    return {
        id: Number(d.id) || 0,
        from: d.from ?? d.from_nickname ?? "?",
        fromUID: d.from_unique_id || "",
        text: d.text ?? d.body ?? "",
        ts,
        edited: !!(d.edited_at || d.edited),
        deleted: !!d.deleted,
        reactions: d.reactions || null,
        mentions: d.mentions || [],
        role_mentions: d.role_mentions || [],
        e2e: !!d.e2e,
        direct: !!d.direct || !!d.e2e,
        // enc_verified is set by the Go layer after it opened the body itself:
        // without it a history message would draw no badge at all and look
        // exactly like one the server handed over in the clear (91-135).
        enc: !!d.enc || !!d.enc_verified,
        encVerified: !!d.enc_verified,
        encMode: encModeFrom(!!d.enc_verified, d.enc_mode),
        offline: !!d.offline,
        clientMsgID: d.client_msg_id || "",
        replyToID: Number(d.reply_to_id) || 0,
        version: Number(d.version) || 1,
        channelID,
        self: false,
        mentioned: false,
    };
}

// attribute fills the two flags the live path derives from the broadcast but
// a history entry cannot: it carries no mentions list and no "is this mine".
// Without this, own messages replayed from history lose edit/delete and every
// mention of me loses its highlight the moment it is reloaded (106).
function attribute(m) {
    const st = V().state;
    m.self = m.fromUID ? m.fromUID === sessionUserID(st) : m.from === st.myNickname;
    m.mentioned = !m.self && !m.deleted && mentionsMe(m.text);
    return m;
}

function findMsg(id) {
    for (const st of store.values()) {
        // (601) Live messages buffered behind a detached window count too, so
        // edits and deletes reach them before they are merged.
        const m = st.msgs.find((x) => x.id === Number(id)) || st.pendingLive?.find((x) => x.id === Number(id));
        if (m) return m;
    }
    return null;
}

function fmtTime(ts) {
    const mode = V().state.settings?.chat_timestamps || "absolute";
    if (mode === "off") return "";
    const d = new Date(ts);
    if (mode === "relative") {
        const s = Math.max(0, Math.floor((Date.now() - ts) / 1000));
        if (s < 60) return "now";
        if (s < 3600) return Math.floor(s / 60) + "m";
        if (s < 86400) return Math.floor(s / 3600) + "h";
        return Math.floor(s / 86400) + "d";
    }
    const hm = String(d.getHours()).padStart(2, "0") + ":" + String(d.getMinutes()).padStart(2, "0");
    if (d.toDateString() === new Date().toDateString()) return hm;
    return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")} ${hm}`;
}

function fmtFull(ts) {
    const d = new Date(ts);
    return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")} ` +
        `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
}

// persistSettings saves state.settings (debounced) after silent mutations
// like last-read pointers (121) or a dismissed announcement (132).
function persistSettings() {
    if (persistTimer) clearTimeout(persistTimer);
    persistTimer = setTimeout(() => {
        persistTimer = null;
        const s = V().state.settings;
        if (s) app().SaveSettings(s);
    }, 1200);
}

function saveSettingsNow() {
    if (persistTimer) clearTimeout(persistTimer);
    persistTimer = null;
    const s = V().state.settings;
    if (s) app().SaveSettings(s);
}

function hashStr(s) {
    let h = 5381;
    for (let i = 0; i < s.length; i++) h = ((h << 5) + h + s.charCodeAt(i)) >>> 0;
    return h.toString(16);
}

export { getStore, activeKey, readExportScope, exportScopeIsCurrent, readChatServerScope, chatServerIsCurrent, scanProgressCount, readAttachmentSaveScope, attachmentSaveScopeIsCurrent, readInlineAttachmentScope, inlineAttachmentScopeIsCurrent, chatSurfaceVisible, chatAnnouncementAllowed, eligibleChatAnnouncement, channelName, subscribed, normalize, attribute, findMsg, fmtTime, fmtFull, persistSettings, saveSettingsNow, hashStr };
