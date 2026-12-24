import { openExternalURL } from "./external-url.js";
import "./local-join-intent.js";
import "./dm-disappearing.js";
import { openImageEditor } from "./image-editor.js";
import { isEditable } from "./image-editor-model.js";
import "../../../shared/safety-qr.js";
import "./qr-scan.js";
import "./attachment-preview.js";
import { clipboardFiles, preparePastedFiles } from "./paste-images.js";
import { bindRichPaste } from "./rich-paste.js";
import { mountComposerFormat } from "./composer-format.js";
import { MAX_FAVORITES, MAX_RECENT, emojiIndex, recordEmojiUse, searchEmoji, storedEmoji, toggleFavorite } from "./emoji-picker-model.js";
import { previewConversation } from "./preview-privacy.js";
import "./activity-history.js";
import "./preview-source-policy.js";
// chat-ui.js — wave-5b rich chat UI: markdown messages (91-93), link preview
// cards (94), emoji picker + custom server emoji (95/96), reactions (97), file
// paste/drop/upload + inline rendering (98-100), edit/delete (101/102),
// history scrollback (103), unread badges (104), mentions (105/106), reply-to
// (107), thread panels (108), pins (109), search (110), topic/description
// header (111-113), typing indicators (120), read state (121), PM tabs +
// offline badge + receipts (122-124), export (125), display prefs (126-129),
// join/leave collapsing (131), announcement banner (132), MOTD (133), scroll
// lock (134) and the Ctrl+K quick switcher (135).
//
// Replies and direct recipients use explicit protocol identities.
import { resolveParent } from "./chat-relations.js";
import "./dm-model.js";
import { manageChatGIFPlayback } from "./chat-gif-playback.js";
import "./chat-media-lightbox.js";
import { clearInlineThumbnails } from "./image-thumbs.js";
import { createChatUploadQueue } from "./chat-upload-queue.js";
import { createUnreadTabEffects } from "./chat-unread.js";
import { createChatTabs } from "./chat-tabs.js";
import { VIRTUAL_MIN_ROWS } from "./virtual-log.js";
import { voiceMessageButton } from "./voice-messages.js";
import { initMessageTools, openHistorySearch } from "./message-tools.js";
import { roleMentionChoices, mentionFlags } from "./role-mentions.js";
import "./member-target.js";
import "./context-menu.js";
import { createPoll } from "./polls.js";
import "./poll-state.js";
import { closeDiscussions, initDiscussions, renderForumChannel, resetDiscussions } from "./discussions.js";
import { closeConversations, initConversations, isPrivateGroupActive, resetConversations } from "./conversations.js";
import "./read-markers.js";
import "./shell-model.js";
import { createChatDelivery } from "./chat-delivery.js";
import { sessionUserID } from "./session-identity.js";
import "./ratchet-projection.js";
import { encModeFrom, encryptionBadge } from "./message-encryption.js";
import "./chat-messages.js";
import { EMOJI } from "./markdown.js";
import { pickIcon } from "./image-tools.js";
import { closeDialog, mountServerDialog, promptDialog } from "./modal.js";
import { imageDataURL } from "./safe-media.js";
import { parseRuntimeObject } from "./runtime-json.js";
import { transformCustomEmoji } from "./chat-parsers.js";
import { captureScope, scopeIsCurrent } from "./scoped-actions.js";
import { t } from "./i18n.js";
import "./icons.js";
import "./clipboard.js";
import { avatarColor } from "./workspace-ui.js";
import { renderYouTubePreviews } from "./youtube-previews.js";
import { renderXPostPreviews } from "./x-previews.js";
import { renderVideoPortalPreviews } from "./video-portal-previews.js";
import { createSearchWorkspace } from "./search-workspace.js";
import "./search-synonyms.js";
import "./unified-search.css";
import "./member-picker.js";
import "./ui-format.js";
// The parts of this module. The imports above without names keep the load
// order of modules whose names only the parts use.
import { getStore, activeKey, activeChannelID, readExportScope, exportScopeIsCurrent, readChatServerScope, chatServerIsCurrent, scanProgressCount, chatSurfaceVisible, chatAnnouncementAllowed, cancelReconnectAnnouncementBatch, eligibleChatAnnouncement, subscribed, normalize, attribute, findMsg, fmtTime, persistSettings, hashStr } from "./chat-ui-helpers.js";
export { activeConversationKey, quickReplyToActive, markConversationSeen, activeChannelID, beginReconnectAnnouncementBatch, cancelReconnectAnnouncementBatch } from "./chat-ui-helpers.js";
import { MENTION_ALL_FORMS, canMentionAll, mentionsMe } from "./chat-ui-mentions.js";
import { encryptionBadgeElement, renderMsg, renderBody, closeReactStrip, scrollToQuote } from "./chat-ui-render.js";
export { encryptionBadgeElement, CHAT_ENCRYPTION_HELP } from "./chat-ui-render.js";
import { startDisappearing, onDMExpired, tickDisappearing, openDMDisappearing, sendOperations, operationIDFor, sendChatOperation, resetDMState } from "./chat-ui-dm.js";
export { onDMExpired, onDMChanged, onRatchetMessage, onRatchetTrust, onRatchetStoreFull, deviceRevokedText, onDeviceRevoked, quarantineText, quarantinePlaceholder, linkPreviewForTest, directStoreForTest, onRatchetQuarantine } from "./chat-ui-dm.js";
import { ATTACH_MAX_BYTES, expandedTextPreviews, textPreviewCache } from "./chat-ui-attachments.js";
export { renderSharedRichText, bindSharedLinks } from "./chat-ui-attachments.js";
import { threadCache, closeThreadPanel, renderThreadPanel, refreshThreadFor } from "./chat-ui-threads.js";
import { readDMHistoryScope, dmHistoryScopeIsCurrent, dmOwnerIsCurrent, getDMOwner, callDMHistory, resetDMOwner, onDMIdentityChanged, knownPeerName, peerName, directRecipientID, openPM, openE2EEDiagnostics, activateChannel, isSubscribed, setChannelSubscription, normalizeSubscriptionState, saveTabLayout, renderTabs, ensureDMHistory, restorePMTabs, showNewPill, captureScrollAnchor, restoreScrollAnchor, logItems, renderItem } from "./chat-ui-views.js";
export { resumeChatView, openPM, isSubscribed, setChannelSubscription, normalizeSubscriptionState, syncGroupTabs, liveDirectConversations, storedDirectPeers, directMessageFromEntry, directPeerName, activeDirectPeer, closeDirectConversation, clearDirectHistory } from "./chat-ui-views.js";
import { rowHeights, setVirtualRows, contentTop, renderVirtualWindow, scheduleVirtualWindow, virtualRevealMessage, virtualSearchText, refreshVirtualRows, renderVirtualForPrint, restoreVirtualAfterPrint, lastReadFor, markRead } from "./chat-ui-virtual.js";
import { ensureHistory, DETACHED_BUFFER, READING_CEILING, readingCeiling, boundHistory, dropDetached, returnToPresent, maybeLoadOlder } from "./chat-ui-history.js";
import { notificationLine, keywordText, upgradeEncryption, trimLog, routeDM, sendPendingReads } from "./chat-ui-live.js";
export { notificationLine, keywordText, upgradeEncryption, trimLog, onDelivered, onRead, onChatEdited, onChatDeleted, onChatPinned, onChatReaction } from "./chat-ui-live.js";
import { resetTypingOut, noteTyping, clearTyping, renderTyping } from "./chat-ui-typing.js";
export { onTyping } from "./chat-ui-typing.js";
import { linkCards, closeLinkCard, bindLinkCardHover, initLinkCardDismissal } from "./chat-ui-link-cards.js";
import { closePinsPanel, togglePinsPanel } from "./chat-ui-pins.js";
import { refreshHeader, fmtSlowMode, updateHeader, openDescription, exportProgressDialog, askExportPassphrase } from "./chat-ui-header.js";
export { refreshHeader } from "./chat-ui-header.js";
import { qsScore, openQS } from "./chat-ui-quick-switcher.js";
export { openNewDirectMessagePicker, openQuickSwitcher } from "./chat-ui-quick-switcher.js";
import { unreadMessageReferences, jumpMessageReference } from "./chat-ui-activity.js";
export { unreadFor, directUnreadTotal, directPeers, activeChatKey, unreadTotal, unreadMessageReferences, jumpMessageReference, activityMessages, activityHistory, renderActivityMessage, applyRemoteRead } from "./chat-ui-activity.js";

const V = () => window.__noxa;
const $ = (id) => document.getElementById(id);

let composerLimit = null;
// WebKitGTK (the Linux desktop) has no CSS field-sizing: size the composer
// to its text here. Every value change, including send and recall, ends here.
const composerAutoSize = !globalThis.CSS?.supports?.("field-sizing", "content");
function updateComposerCount() {
    const input = $("chat-text"), counter = $("chat-length");
    if (!input || !counter) return;
    if (composerAutoSize) {
        input.style.height = "auto";
        input.style.height = `${input.scrollHeight}px`; // max-height in CSS caps it
    }
    const text = input.value.trim();
    const bytes = new TextEncoder().encode(text).length;
    const limit = composerLimit && chatServerIsCurrent(composerLimit.scope) && $("chat-scope").value !== "direct" ? composerLimit.bytes : 0;
    counter.hidden = text.length === 0;
    counter.textContent = t(limit > 0 ? "wins.messageLimit" : "wins.characters", { count: [...text].length, bytes, limit });
    counter.title = t("wins.limitNote");
    counter.classList.toggle("warn", limit > 0 && bytes >= limit * 0.9);
}
const app = () => window.go.main.App;

const PAGE = 50; // history page size (103)

// ---------------------------------------------------------------------------
// Module state
// ---------------------------------------------------------------------------

// view: {kind:"channel"} (follows state.myChannelID) | {kind:"global"} |
// {kind:"dm", uid} | {kind:"chan", id} (a subscribed channel I am not in,
// 312/311). store key: "ch:<id>" ("ch:0" = global) or "dm:<uid>".
let view = { kind: "channel" };
// subscriptions is the server's authoritative set (312): every id it lists,
// including the channel I stand in, which the server adds implicitly. It is
// replaced wholesale, never merged, so the client cannot accumulate drift.
let subscriptions = [];
const store = new Map(); // key -> {msgs, hasMore, end, loading, loaded}
const unread = new Map(); // channelID -> {n, mention, unreadAt}
let unreadEffects = null;
let chatTabs = null;
const pmTabs = new Map(); // uid -> {uid, nick, unread, unreadAt, offline, pendingRead}
// Private groups appear in the same tab strip as DMs. Unread counts come from
// the server's per-member read state, so a tab is never double counted when a
// live event and a list refresh both report the same message.
const groupTabs = new Map(); // groupID -> {id, name, unread, unreadAt, latest}
const closedGroupTabs = new Map(); // tabID:groupID -> newest message id when closed
const GROUP_TAB = "grp:";
const chanTabs = new Map(); // channelID -> {id}; derived from SubscriptionState
let pendingChannelTab = 0; // activate only after the server confirms subscription
let channelTabRequest = 0;
const receipts = new Map(); // clientMsgID -> "delivered" | "read"
const myReactions = new Map(); // messageID -> Set(emoji) I toggled this session.
// NOTE (97): history only carries reaction COUNTS, not who reacted, so the
// own-reaction highlight only knows about toggles from this session.

let atBottom = true;
let newCount = 0;
let replyTo = null; // message object being replied to (107)
let replyRevision = 0;
let draftRevision = 0;
let chatDelivery = null;
let activeSend = null;
let attachmentQueue = null;
let pendingFiles = []; // {name, dataBase64, isImage, dataURL} staged for send (98/100)
let emojiPanel = null; // open emoji panel element (95)
let searchQ = ""; // live search filter (110)
let chatViewGeneration = 0;
let activeSearch = null;
let historySearchTimer = null;
let searchResultsPanel = null;
let searchChannel = "current";
let linkPreviewPreference;
let activeExport = null;
let exportAttempt = 0;

// Pinned message ids per store key (109). Loaded once per scope alongside
// history so the 📌 hover button can actually toggle instead of only pinning.
const pinnedIDs = new Map(); // store key -> Set(messageID)
const pendingPinChanges = new Map(); // per-ID events received during an initial pin read

// Typing indicators (120): store key -> Map(uniqueID -> {nick, expires}).
const typers = new Map();
let typingTimer = null; // single expiry sweep for every scope
const sentHistory = [];
let sentHistoryPos = 0;
let sentHistoryDraft = "";

// Custom server emoji (95): list + data-URL cache.
let customEmoji = [];
let customDirty = true;
const emojiURLs = new Map(); // name -> dataURL | "" (failed)
const builtInEmoji = [...new Set(Object.values(EMOJI))];
const EMOJI_CATS = [
    ["chat.faces", builtInEmoji.slice(0, 30)],
    ["chat.reactions", builtInEmoji.slice(30, 49)],
    ["chat.objectsSymbols", builtInEmoji.slice(49)],
];

// Offline-DM toast batching (123).
const offlineBatch = new Map(); // uid -> {n, nick, timer}
const reconnectAnnouncementBatches = new Map(); // scope key -> {n, names, event, ctx, timer}
const closedDMPeers = new Set();
// Only explicit closes belong here; server removals never become undo actions.
const recentlyClosedChats = new Map();
const tabSubscriptionChanges = new Map();

// Restore a small recent working set in addition to explicitly pinned peers.
const DM_RESTORE_TABS = 6;

// activeChannelID returns the channel the active view reads, or null for the
// global and DM views.
export function rememberDisconnectedChannel() {
    if (view.kind === "channel" && V().state.myChannelID > 0) view = { kind: "chan", id: V().state.myChannelID };
}

function cancelChatSearch() {
    clearTimeout(historySearchTimer);
    historySearchTimer = null;
    activeSearch?.unsubscribe?.();
    activeSearch = null;
    const button = $("chat-search-server");
    if (button) { button.disabled = false; button.textContent = t("messages.run"); }
    if (searchResultsPanel) closeDialog(searchResultsPanel);
}

function invalidateChatViewWork() {
    closeLinkCard();
    $("chat-send-error").classList.add("hidden");
    chatViewGeneration++;
    exportAttempt++;
    cancelChatSearch();
    activeExport?.progress.close();
    closePinsPanel();
    closeReactStrip();
    activeSend = null;
    $("chat-send").disabled = false;
    pendingFiles = [];
    attachmentQueue?.reset();
    renderFilePreview();
    clearReply();
    resetTypingOut();
}

// ---------------------------------------------------------------------------
// Custom server emoji (95)
// ---------------------------------------------------------------------------

let customEmojiRequest = null;
async function ensureCustomEmoji() {
    if (customEmojiRequest) return customEmojiRequest;
    if (!customDirty) return;
    const generation = V().state.serverGeneration;
    const tabID = V().state.activeTabID;
    customDirty = false;
    customEmojiRequest = (async () => {
        try {
            const r = await app().EmojiListForTab(tabID);
            if (generation !== V().state.serverGeneration) return;
            customEmoji = r.emojis || [];
        } catch {
            if (generation !== V().state.serverGeneration) return;
            customEmoji = [];
        }
    })();
    try {
        await customEmojiRequest;
    } finally {
        customEmojiRequest = null;
    }
}

// In-flight image requests, shared so a button rebuilt while one loads (for
// example by a new search) still receives the image.
const emojiURLRequests = new Map();
async function emojiURL(name) {
    if (emojiURLs.has(name)) return emojiURLs.get(name);
    if (emojiURLRequests.has(name)) return emojiURLRequests.get(name);
    const generation = V().state.serverGeneration;
    const tabID = V().state.activeTabID;
    const request = (async () => {
        try {
            const d = await app().EmojiGetForTab(tabID, name);
            if (generation !== V().state.serverGeneration) return "";
            const u = imageDataURL(d);
            emojiURLs.set(name, u || ""); // "" caches a failure for this session
            return u || "";
        } catch {
            emojiURLs.set(name, "");
            return "";
        }
    })();
    emojiURLRequests.set(name, request);
    try {
        return await request;
    } finally {
        if (emojiURLRequests.get(name) === request) emojiURLRequests.delete(name);
    }
}

// applyCustomEmoji swaps :name: tokens for cached custom-emoji images. A name
// without a cached URL triggers a background load; the emoji shows up on the
// next render (messages render often enough that this is acceptable).
function applyCustomEmoji(html) {
    if (customDirty) ensureCustomEmoji();
    if (typeof html !== "string" || html.indexOf(":") === -1) return html;

    // Load image bytes only for emoji tokens present in this message.
    for (const e of customEmoji) {
        if (html.includes(`:${e.name}:`)) {
            const url = emojiURLs.get(e.name);
            if (url === undefined) emojiURL(e.name);
        }
    }
    return transformCustomEmoji(html, customEmoji, emojiURLs);
}

// --- reply-to (107) ------------------------------------------------------------
// New replies carry a stable message id. Quote-prefix parsing below keeps old
// stored messages and mixed-version servers readable.

function setReply(m) {
    replyRevision++;
    replyTo = m;
    const bar = $("reply-bar");
    bar.innerHTML = "";
    const label = document.createElement("span");
    label.className = "reply-label";
    label.textContent = "↪ " + m.from + ": " + m.text.slice(0, 80);
    const x = document.createElement("button");
    x.textContent = "✕";
    x.title = t("chat.replyCancel");
    x.onclick = clearReply;
    bar.appendChild(label);
    bar.appendChild(x);
    bar.classList.remove("hidden");
    $("chat-text").focus();
}

function clearReply() {
    replyRevision++;
    replyTo = null;
    $("reply-bar").classList.add("hidden");
}

// flashMsg scrolls a message into view and pulses it. Returns false when the
// message is not in the rendered log (scrolled out of the loaded window).
function flashMsg(id) {
    const find = () => document.querySelector(`#chat-log .msg[data-msg-id="${id}"]`);
    let el = find();
    // (601) In a long log the row may exist only in the store.
    if (!el && virtualRevealMessage(id)) el = find();
    if (!el) return false;
    // An active search may hide the target: clear it rather than report a
    // jump to an invisible row.
    if (el.classList.contains("hidden") && searchQ) {
        closeSearch();
        el = find();
    }
    if (!el || el.classList.contains("hidden")) return false;
    el.scrollIntoView({ block: "center" });
    el.classList.add("flash");
    flashing = { id: Number(id), until: Date.now() + 1200 };
    setTimeout(() => {
        el.classList.remove("flash");
        document.querySelector(`#chat-log .msg[data-msg-id="${id}"]`)?.classList.remove("flash");
    }, 1200);
    return true;
}
let flashing = null; // { id, until }: the jump highlight survives a re-render (601)

// ---------------------------------------------------------------------------
// Views, PM tabs (122) and rendering
// ---------------------------------------------------------------------------

function setView(v) {
    closeDiscussions();
    closeConversations();
    invalidateChatViewWork();
    view = v;
    searchChannel = "current";
    closeThreadPanel(); // a chain belongs to one scope (108)
    resetTypingOut(); // (120) the next keystroke pings the new scope at once
    const key = activeKey();
    if (key.startsWith("ch:")) {
        const chID = Number(key.slice(3));
        if (unread.delete(chID)) V().renderTree();
        reportRead("channel", chID);
    }
    if (v.kind === "dm") {
        const tab = pmTabs.get(v.uid);
        if (tab) {
            if (tab.unread) reportRead("dm", v.uid);
            tab.unread = 0;
            tab.unreadAt = undefined;
            tab.offline = false;
        }
    }
    renderTabs();
    renderView();
    sendPendingReads();
    window.dispatchEvent(new CustomEvent("noxa-chat-view-changed", { detail: { kind: v.kind, uid: v.uid || "" } }));
}

let selectedDirectRecipient = null;

function selectDirectRecipient(uid, nick) {
    const input = $("chat-target");
    const label = uid ? peerName(uid, nick) : "";
    selectedDirectRecipient = uid ? { uid, label } : null;
    if (input) input.value = label;
}

export async function openChannelTab(channelID) {
    window.__noxaActivity?.close();
    if (V().state.channels.some(ch => ch.ChannelID === channelID && ch.SystemKind === "home")) return;
    const id = Number(channelID);
    if (!id) return;
    if (subscribed(id)) {
        activateChannel(id);
        return;
    }
    pendingChannelTab = id;
    const request = ++channelTabRequest;
    const scope = captureScope(readChatServerScope);
    if (!await setChannelSubscription(id, true) && chatServerIsCurrent(scope) && request === channelTabRequest && pendingChannelTab === id) pendingChannelTab = 0;
}

// SubscriptionState is a full authoritative set. Replacing the local model
// makes rejection, revocation, deletion and missed events self-healing.
export function onSubscriptions(json) {
    const next = normalizeSubscriptionState(json);
    if (!next) return;
    subscriptions = next;
    chanTabs.clear();
    for (const id of subscriptions) chanTabs.set(id, { id });
    for (const [id, request] of tabSubscriptionChanges) {
        // An unrelated snapshot may precede this request's reply. A matching
        // state confirms success; rejection or a lost reply times out safely.
        if (dmHistoryScopeIsCurrent(request.scope) && subscribed(id) === request.subscribe) request.finish(true);
    }

    if (view.kind === "chan" && !subscribed(view.id)) {
        setView({ kind: "channel" });
    } else {
        renderTabs();
        updateHeader();
    }
    if (pendingChannelTab && subscribed(pendingChannelTab)) {
        const id = pendingChannelTab;
        pendingChannelTab = 0;
        activateChannel(id);
    } else if (pendingChannelTab) {
        pendingChannelTab = 0;
    }
}

function scrollToBottom() {
    const log = $("chat-log");
    atBottom = true;
    log.scrollTop = log.scrollHeight;
    if (virtual) {
        // Not forced: re-rendering unchanged rows would feed the row
        // ResizeObserver, which calls back here.
        renderVirtualWindow();
        log.scrollTop = log.scrollHeight;
    }
}

function resetNewCount() {
    newCount = 0;
    $("chat-newpill").classList.add("hidden");
}

function renderView(keepScrollFrom, { suppressMarkRead = false, skipThread = false } = {}) {
    const log = $("chat-log");
    const anchor = log.dataset.viewKey === activeKey() ? captureScrollAnchor(log) : null;
    // (601) A detached window survives only while its chat stays open:
    // coming back to the chat shows the present, so its unread state and
    // read markers stay meaningful.
    if (log.dataset.viewKey !== activeKey() && getStore(activeKey()).detached) dropDetached(getStore(activeKey()));
    virtual = null;
    log.classList.remove("chat-virtual");
    log.innerHTML = "";
    const key = activeKey();
    log.dataset.viewKey = key;
    const st = getStore(key);

    renderTyping(); // (120) drop the previous scope's indicator before anything else

    if (renderForumChannel(log, activeChannelID(), () => {
        if (activeKey() === key) renderView();
    })) { updateHeader(); return; }

    if (view.kind === "channel" && !V().state.myChannelID) {
        const hint = document.createElement("div");
        hint.className = "empty-state";
        hint.textContent = t(V().state.channels.some(ch => ch.SystemKind === "home") ? "chat.lobbyDisabled" : "chat.joinEmpty");
        log.appendChild(hint);
        updateHeader();
        return;
    }

    if (view.kind === "dm") {
        // (122) the local sealed log is this conversation's whole history.
        if (!st.loaded && !st.loading) {
            const scope = captureScope(readDMHistoryScope);
            ensureDMHistory(view.uid).then((applied) => {
                if (applied && dmHistoryScopeIsCurrent(scope) && activeKey() === key && store.get(key) === st) renderView();
            });
        }
    } else {
        if (!st.loaded && !st.loading) {
            const scope = captureScope(readChatServerScope);
            ensureHistory(key).then(() => {
                if (chatServerIsCurrent(scope) && activeKey() === key && store.get(key) === st) renderView();
            });
        }
        if (st.end && st.loaded && st.msgs.length) {
            const end = document.createElement("div");
            end.className = "chat-history-end";
            end.textContent = t("chat.historyStart");
            log.appendChild(end);
        }
        // (103) the server capped this page's key bundle, so rows in it stayed
        // sealed for a TRANSIENT reason. Left unsaid, a ⚠ placeholder reads as
        // "you will never see this" instead of "ask again".
        if (st.truncated) {
            const gap = document.createElement("div");
            gap.className = "chat-history-gap";
            gap.textContent = t("chat.historyGap");
            gap.title = t("chat.historyRetry");
            log.appendChild(gap);
        }
    }

    // (121) "— new messages —" divider at the first message newer than the
    // persisted last-read pointer (fresh loads of a channel view).
    const items = logItems(st.msgs, lastReadFor(key));
    // (601) Long logs render only the rows near the viewport.
    if (items.length >= VIRTUAL_MIN_ROWS) mountVirtual(log, key, items);
    else for (const item of items) log.appendChild(renderItem(item));

    applySearchFilter();
    updateHeader();
    if (!skipThread) renderThreadPanel(); // (108) the open chain follows the loaded window

    if (anchor) {
        if (virtual) placeVirtualAt(anchor.id, anchor.offset);
        restoreScrollAnchor(log, anchor);
    } else if (keepScrollFrom !== undefined) {
        log.scrollTop = log.scrollHeight - keepScrollFrom;
        if (virtual) {
            renderVirtualWindow({ force: true });
            log.scrollTop = log.scrollHeight - keepScrollFrom;
        }
    } else {
        scrollToBottom();
        resetNewCount();
    }
    if (st.detached) showNewPill();
    if (!suppressMarkRead && !anchor) markRead(key);
    // (501) A conversation on screen no longer needs its Windows notification.
    if (chatSurfaceVisible(key)) window.__noxaNativeToast?.viewed(V().state.activeTabID + "|" + key);
    if (view.kind === "dm") void startDisappearing(view.uid);
}

// ---------------------------------------------------------------------------
// Virtualized log (601)
// ---------------------------------------------------------------------------
// A long log keeps every message in its store but renders only the rows near
// the viewport between two spacers whose heights stand in for the rest.
// Heights are measured after rendering and cached by row key; the maths lives
// in virtual-log.js. Off-screen rows do not exist in the DOM, so their
// attachment previews and link cards are not fetched until scrolled to.

let virtual = null; // { key, items, visible, keys, index, prefix, start, end, top, bottom, query }

function mountVirtual(log, key, items) {
    const spacer = () => {
        const el = document.createElement("div");
        el.className = "chat-virtual-spacer";
        el.setAttribute("aria-hidden", "true");
        return el;
    };
    const top = spacer();
    const bottom = spacer();
    log.append(top, bottom);
    log.classList.add("chat-virtual");
    // Heights of rows no longer loaded anywhere are dropped once the cache
    // outgrows what the loaded logs can use.
    if (rowHeights.size > Math.max(20000, items.length * 2)) {
        const live = new Set();
        for (const st of store.values()) for (const m of st.msgs) if (m.renderKey) live.add(m.renderKey);
        rowHeights.retain(live);
    }
    virtual = { key, items, visible: items, keys: [], index: new Map(), prefix: null, start: 0, end: 0, top, bottom, query: null };
    setVirtualRows(items);
    top.style.height = virtual.prefix[virtual.keys.length] + "px";
    bottom.style.height = "0px";
}

// placeVirtualAt scrolls so the row with key sits offset pixels below the top
// of the viewport, rendering the window around it. Returns false when the row
// is not in the (search-filtered) list.
function placeVirtualAt(key, offset) {
    const v = virtual;
    const i = v?.index.get(key);
    if (i === undefined) return false;
    const log = $("chat-log");
    log.scrollTop = contentTop(log, v.top) + v.prefix[i] - offset;
    atBottom = false;
    renderVirtualWindow({ force: true, target: { key, offset } });
    const row = log.querySelector(`[data-scroll-key="${CSS.escape(key)}"]`);
    if (row) log.scrollTop += row.getBoundingClientRect().top - log.getBoundingClientRect().top - offset;
    return !!row;
}

// maybeLoadNewer pages a detached window towards the present. Reaching it
// merges the buffered live messages and reattaches the store.
async function maybeLoadNewer() {
    const key = activeKey();
    const st = getStore(key);
    if (!st.detached || st.loading || view.kind === "dm") return;
    const scope = captureScope(readChatServerScope);
    const epoch = st.epoch || 0;
    const stillHere = () => chatServerIsCurrent(scope) && activeKey() === key && store.get(key) === st && (st.epoch || 0) === epoch;
    const chID = Number(key.slice(3));
    const newest = st.msgs.findLast(m => m.id)?.id || 0;
    st.loading = true;
    let resp;
    try {
        resp = await app().ChatHistoryAfterForTab(scope.tabID, chID, newest, PAGE);
    } catch {
        // Stay detached: the next scroll to the bottom retries.
        if ((st.epoch || 0) === epoch) st.loading = false;
        return;
    }
    if ((st.epoch || 0) === epoch) st.loading = false;
    if (!stillHere() || !st.detached) return;
    // A server without forward paging answers without the echo.
    if (Number(resp?.after_id) !== newest) { returnToPresent(key); return; }
    const page = (resp.messages || []).map((x) => attribute(normalize(x, chID))).reverse();
    st.truncated = st.truncated || !!resp.truncated;
    const known = new Set(st.msgs.map(m => m.id));
    st.msgs = st.msgs.concat(page.filter(m => !known.has(m.id)));
    boundHistory(st, true);
    if (page.length < PAGE) {
        if (st.pendingOverflow) { returnToPresent(key); return; }
        const all = new Set(st.msgs.map(m => m.id));
        st.msgs = st.msgs.concat((st.pendingLive || []).filter(m => !m.id || !all.has(m.id)))
            .sort((a, b) => a.id && b.id ? a.id - b.id : a.ts - b.ts);
        st.detached = false;
        st.pendingLive = [];
        newCount = 0;
    }
    atBottom = false; // keep the reading position across the render
    renderView();
}

export function addChat(d) {
    const st = V().state;
    const m = normalize(d);
    m.self = m.fromUID ? m.fromUID === sessionUserID(st) : m.from === st.myNickname;
    clearTyping(m.fromUID); // (120) their message landed; they are done typing

    if (m.direct) {
        return routeDM(d, m);
    }

    const chID = m.channelID ?? 0;
    const key = "ch:" + chID;
    const position = pushMsg(key, m);
    if (position === "duplicate") return false;
    const flags = mentionFlags(m, sessionUserID(st));
    const directMention = flags.direct && !m.self;
    const roleMention = flags.role && !m.self;
    const level = st.settings?.chat_notification_level || "all";
    let announcementAllowed = false;
    let announcementEvent = "channel_message";
    let announcementContext = { channelID: m.channelID, className: "messages" };
    let notification = null;
    if (directMention || roleMention) {
        m.mentioned = true; // (106) accent highlight
    } else if (!m.self) {
        // (388) keyword highlights: whole-word match gets mention treatment.
        const kw = window.__noxaNotify?.matchKeyword(keywordText(m));
        const keywordLevelAllowed = level === "all" || level === "channel_mentions";
        if (kw) {
            m.mentioned = true;
            if (keywordLevelAllowed) {
                notification = {
                    event: "keyword",
                    text: `[${kw}] ` + notificationLine(m),
                    context: { channelID: m.channelID, className: "mentions", kind: "warn" },
                };
            }
        }
    }
    if (!m.self) {
        const allowed = level === "all" || (level === "channel_mentions" && (directMention || roleMention)) || (level === "role_mentions" && roleMention);
        // A direct/role mention outranks a keyword; an otherwise ordinary
        // message is the fallback. Dispatch one notification per message so
        // the new per-event sound cues never overlap for the same chat line.
        if (allowed && (directMention || roleMention)) {
            const event = directMention || roleMention ? "mention" : "channel_message";
            const context = { channelID: m.channelID, className: directMention || roleMention ? "mentions" : "messages" };
            notification = {
                event,
                text: notificationLine(m),
                context: { ...context, kind: "warn" },
            };
        } else if (!notification && level === "all") {
            notification = {
                event: "channel_message",
                text: notificationLine(m),
                context: { channelID: m.channelID, className: "messages", kind: "info" },
            };
        }
    }
    if (notification) {
        const { event, text, context } = notification;
        const eventAnnouncement = chatAnnouncementAllowed(event, context, key);
        if (eventAnnouncement) {
            announcementAllowed = true;
            announcementEvent = event;
            announcementContext = context;
        }
        window.__noxaNotify?.notify(event, text, { ...context, uid: m.fromUID, announce: false,
            reference: { kind: "channel", channel_id: chID, message_id: m.id || 0 } });
    }
    const channelMuted = !!window.__noxaNotify?.channelOverride?.(chID)?.muted;
    const live = key === activeKey() && !isPrivateGroupActive();
    if (live) {
        if (position === "detached") { newCount++; showNewPill(); }
        else if (position === "append") appendLive(m);
        else renderView();
    } else if (!m.self && !channelMuted) {
        // (104) unread badge for a non-selected channel. A muted channel (387)
        // suppresses the badge too — silencing only the sound would still nag
        // through the tree.
        const u = unread.get(chID) || { n: 0, mention: false };
        u.n++;
        u.mention = u.mention || directMention || roleMention;
        u.mentions = (u.mentions || 0) + Number(directMention || roleMention);
        u.replies = (u.replies || 0) + Number(!m.self && !!m.replyToID && !!findMsg(m.replyToID)?.self);
        if (!st.replayingTabID) u.unreadAt = Date.now();
        unread.set(chID, u);
        V().renderTree();
        renderTabs();
    }
    return {
        added: true,
        // Shown in the open chat rather than badged (tray unseen counter).
        live: live && !m.self && !channelMuted,
        announcement: eligibleChatAnnouncement(
            m, key, announcementEvent, announcementContext, announcementAllowed),
    };
}

function pushMsg(key, m) {
    const st = getStore(key);
    // A client message ID is unique per sender only. A legacy direct record
    // may lack its sender, so there the conversation and direction decide.
    const duplicate = st.msgs.find((existing) => (m.id && existing.id === m.id) ||
        (m.clientMsgID && existing.clientMsgID === m.clientMsgID && existing.self === m.self &&
            (existing.protocol || "") === (m.protocol || "") && ((m.direct && !m.protocol) || existing.fromUID === m.fromUID)));
    if (duplicate) {
        upgradeEncryption(duplicate, m);
        return "duplicate";
    }
    // (601) A jump opened a window in older history: live messages wait in
    // a bounded buffer until the window pages forward to the present.
    if (st.detached) {
        st.pendingLive ||= [];
        const buffered = st.pendingLive.find(existing => (m.id && existing.id === m.id) ||
            (m.clientMsgID && existing.clientMsgID === m.clientMsgID && existing.fromUID === m.fromUID));
        if (buffered) {
            upgradeEncryption(buffered, m);
            return "duplicate";
        }
        st.pendingLive.push(m);
        if (st.pendingLive.length > DETACHED_BUFFER) { st.pendingLive.shift(); st.pendingOverflow = true; }
        return "detached";
    }
    const max = V().state.settings?.chat_max_lines || 200;
    // Scrollback the user is reading stays loaded; the cap applies again once
    // they are back at the newest message.
    const reading = key === activeKey() && !atBottom;
    // Reading must not grow the store forever (a client left scrolled up
    // overnight). Past the ceiling a channel detaches, as after a jump: the
    // rows being read stay put and scrolling down pages forward (601).
    if (reading && key.startsWith("ch:") && st.msgs.length >= readingCeiling()) {
        Object.assign(st, { detached: true, pendingLive: [m], pendingOverflow: false });
        return "detached";
    }
    const index = m.id ? st.msgs.findIndex((existing) => existing.id && existing.id > m.id) : -1;
    if (index >= 0) st.msgs.splice(index, 0, m);
    else st.msgs.push(m);
    while (st.msgs.length > Math.max(max, PAGE) * (reading ? READING_CEILING : 1)) {
        const evicted = st.msgs.shift();
        // Drop the evicted message's receipt too, else the map grows unbounded.
        if (evicted.clientMsgID) receipts.delete(evicted.clientMsgID);
    }
    return index >= 0 ? "insert" : "append";
}

function appendLive(m) {
    const log = $("chat-log");
    if (refreshVirtualRows()) {
        // (601) The row list grows; rows already in the window are reused,
        // so an inline edit or a playing video in them is not interrupted.
        refreshThreadFor(m.id);
        if (atBottom) {
            scrollToBottom();
            markRead(activeKey());
        } else {
            renderVirtualWindow();
            newCount++;
            showNewPill();
        }
        return;
    }
    if (getStore(activeKey()).msgs.length >= VIRTUAL_MIN_ROWS) {
        // The log just became long enough to virtualize: render it once.
        const wasAtBottom = atBottom;
        renderView(undefined, { suppressMarkRead: !wasAtBottom, skipThread: true });
        refreshThreadFor(m.id);
        if (!wasAtBottom) { newCount++; showNewPill(); }
        return;
    }
    const anchor = captureScrollAnchor(log);
    log.appendChild(renderMsg(m));
    const max = V().state.settings?.chat_max_lines || 200;
    // Scrollback the user is reading keeps its rows, like the store does
    // (pushMsg); the cap applies again at the newest message.
    if (atBottom) trimLog(log, max);
    applySearchFilter();
    restoreScrollAnchor(log, anchor);
    refreshThreadFor(m.id); // (108) a reply joins the open chain immediately
    if (atBottom) {
        scrollToBottom();
        markRead(activeKey());
    } else {
        newCount++;
        showNewPill(); // (134) scroll lock: user is reading scrollback
    }
}

export function onEmojiAdded() {
    customDirty = true; // re-list on next use (95)
}

// startTypingSweep runs one interval for every scope, stopping itself once
// nothing is pending so an idle client holds no timer.
function startTypingSweep() {
    if (typingTimer) return;
    typingTimer = setInterval(() => {
        const now = Date.now();
        let live = 0;
        for (const [key, m] of typers) {
            for (const [uid, t] of m) if (t.expires <= now) m.delete(uid);
            if (m.size === 0) typers.delete(key);
            else live += m.size;
        }
        renderTyping();
        if (live === 0) {
            clearInterval(typingTimer);
            typingTimer = null;
        }
    }, 1000);
}

// ---------------------------------------------------------------------------
// Sending (reply ids 601, file uploads 98/100)
// ---------------------------------------------------------------------------

function readSendScope() {
    const scope = $("chat-scope").value;
    const target = scope === "channel" ? String(activeChannelID() || "")
        : scope === "direct" ? directRecipientID() : "";
    return { ...readExportScope(), sendScope: scope, target };
}

function showSendFailure(error, scope, canRetry) {
    const panel = $("chat-send-error");
    panel.querySelector("span").textContent = t("polish.sendFailed", { error: String(error) });
    panel.classList.remove("hidden");
    const retry = $("chat-retry");
    retry.textContent = t("polish.retry");
    retry.hidden = !canRetry();
    retry.onclick = () => {
        if (!scopeIsCurrent(scope, readSendScope) || !canRetry()) {
            panel.classList.add("hidden");
            return;
        }
        void sendMessage();
    };
}

export async function sendMessage() {
    if (activeSend) return;
    const input = $("chat-text");
    const draft = input.value;
    const text = draft.trim();
    if (!text && pendingFiles.length === 0) return;
    if (pendingFiles.length && chatDelivery?.enabled() && !V().state.myClientID) {
        V().toast(t("delivery.textOnly"), "warn"); return;
    }
    $("chat-send-error").classList.add("hidden");
    $("chat-send-error").querySelector(".chat-offline-queue")?.remove();
    // (601) A sent message belongs at the present, not in an older window.
    returnToPresent();
    const captured = captureScope(readSendScope);
    if (captured.sendScope === "direct" && !captured.target) {
        V().toast(t("chat.chooseRecipient"), "warn");
        $("chat-target").focus();
        return;
    }
    const operation = { scope: captured };
    activeSend = operation;
    $("chat-send").disabled = true;
    const current = () => activeSend === operation && scopeIsCurrent(captured, readSendScope);
    const inputRevision = draftRevision;
    const parentRevision = replyRevision;
    let expectedDraft = draft, expectedParent = parentRevision, failure = null;
    const retryFiles = [];
    const canRetry = () => draftRevision === inputRevision && replyRevision === expectedParent &&
        input.value === expectedDraft && pendingFiles.length === retryFiles.length &&
        pendingFiles.every((file, index) => file === retryFiles[index]);
    const { sendScope: scope, target } = captured;
    const parentID = scope === "direct" ? 0 : (replyTo?.id || 0);
    const files = pendingFiles.splice(0);
    const jobs = files.length ? attachmentQueue.add(files, captured.tabID, async (file, job) => {
        if (!scopeIsCurrent(captured, readSendScope) || activeSend) return;
        const retryOperation = { scope: captured }; activeSend = retryOperation; $("chat-send").disabled = true;
        const retryCurrent = () => activeSend === retryOperation && scopeIsCurrent(captured, readSendScope);
        try {
            const token = await attachmentQueue.upload(job, captured.sendScope === "channel" ? captured.channelID : 0, retryCurrent);
            if (!token || !retryCurrent()) return;
            file.operationID ||= crypto.randomUUID();
            const error = await sendChatOperation(captured.tabID, captured.sendScope, captured.target, token, 0, file.operationID);
            if (!retryCurrent()) return;
            attachmentQueue.finish(job, error);
            if (!error) { pendingFiles = pendingFiles.filter(entry => entry !== file); renderFilePreview(); }
        } catch (error) { if (retryCurrent()) attachmentQueue.finish(job, error); }
        finally { if (activeSend === retryOperation) { activeSend = null; $("chat-send").disabled = false; } }
    }) : [];
    renderFilePreview();
    if (scope === "direct") {
        if (target && !pmTabs.has(target)) openPMKeepView(target);
    }
    if (!files.length && text && chatDelivery && await chatDelivery.ready) {
        const finishStage = async queueOffline => {
            await chatDelivery.stage(captured, text, parentID, queueOffline);
            if (!current()) return;
            rememberSent(text);
            if (replyRevision === parentRevision) clearReply();
            if (draftRevision === inputRevision && input.value === draft) { input.value = ""; resetTypingOut(); }
            $("chat-send-error").classList.add("hidden");
            updateComposerCount();
        };
        const offerQueue = () => {
            const panel = $("chat-send-error");
            panel.querySelector("span").textContent = t("delivery.offline");
            panel.classList.remove("hidden"); $("chat-retry").hidden = true;
            panel.querySelector(".chat-offline-queue")?.remove();
            const queue = document.createElement("button"); queue.type = "button"; queue.className = "chat-offline-queue";
            queue.textContent = t("delivery.queue"); panel.append(queue);
            queue.onclick = async () => {
                if (!scopeIsCurrent(captured, readSendScope) || !canRetry() || activeSend) return;
                activeSend = operation; queue.disabled = true;
                try { await finishStage(true); }
                catch (error) { if (current()) panel.querySelector("span").textContent = t("delivery.failed", { error: String(error) }); }
                finally { if (activeSend === operation) activeSend = null; queue.disabled = false; }
            };
        };
        try {
            if (!V().state.myClientID) offerQueue();
            else await finishStage(false);
        } catch (error) {
            if (current()) {
                if (!V().state.myClientID || /offline|not connected|connection closed/i.test(String(error))) offerQueue();
                else showSendFailure(error, captured, canRetry);
            }
        } finally {
            if (activeSend === operation) { activeSend = null; $("chat-send").disabled = false; }
        }
        return;
    }
    try {
        const chID = scope === "channel" ? captured.channelID : 0;
        for (const [index, f] of files.entries()) {
            const job = jobs[index];
            if (!current()) return;
            if (job.canceled) continue;
            let token;
            try {
                token = await attachmentQueue.upload(job, chID, current);
                if (!token) continue;
            } catch (e) {
                if (!current()) return;
                if (!job.canceled) { failure = e; retryFiles.push(f); }
                continue;
            }
            if (!current()) return;
            try {
                f.operationID ||= crypto.randomUUID();
                const err = await sendChatOperation(captured.tabID, scope, target, token, 0, f.operationID);
                if (!current()) return;
                attachmentQueue.finish(job, err);
                if (err) { failure = err; retryFiles.push(f); }
            } catch (e) {
                if (!current()) return;
                attachmentQueue.finish(job, e);
                failure = e;
                retryFiles.push(f);
            }
        }
        if (!current()) return;
        if (retryFiles.length) {
            pendingFiles = [...retryFiles, ...pendingFiles];
            renderFilePreview();
        }
        if (text) {
            let err = "";
            // Bound to this composer item (its draft revision): a retry keeps it,
            // even after some attachments were sent; a later identical text is a
            // new operation.
            const operationKey = JSON.stringify(["text", captured.tabID, scope, target, parentID, text, inputRevision]);
            try {
                err = await sendChatOperation(captured.tabID, scope, target, text, parentID, operationIDFor(operationKey));
                if (!err) sendOperations.delete(operationKey);
            } catch (e) {
                failure = e;
                return;
            }
            if (!current()) return;
            if (err) {
                failure = err;
                return;
            }
            rememberSent(text);
            if (replyRevision === parentRevision) {
                clearReply();
                expectedParent = replyRevision;
            }
            if (draftRevision === inputRevision && input.value === draft) {
                input.value = "";
                expectedDraft = "";
                resetTypingOut();
            }
        }
    } finally {
        updateComposerCount();
        if (failure !== null && current()) showSendFailure(failure, captured, canRetry);
        if (activeSend === operation) {
            activeSend = null;
            $("chat-send").disabled = false;
        }
    }
}

function rememberSent(text) {
    if (!text || sentHistory[sentHistory.length - 1] === text) return;
    sentHistory.push(text);
    if (sentHistory.length > 100) sentHistory.shift();
    sentHistoryPos = sentHistory.length;
    sentHistoryDraft = "";
}

function recallSent(e) {
    const input = $("chat-text");
    // Multi-line text: ArrowUp moves the caret until it is on the first line.
    const onFirstLine = !input.value.slice(0, input.selectionStart).includes("\n");
    if (e.key === "ArrowUp" && onFirstLine && (input.selectionStart === 0 || sentHistoryPos < sentHistory.length) && sentHistoryPos > 0) {
        e.preventDefault();
        if (sentHistoryPos === sentHistory.length) sentHistoryDraft = input.value;
        draftRevision++;
        input.value = sentHistory[--sentHistoryPos];
        input.selectionStart = input.selectionEnd = input.value.length;
    } else if (e.key === "ArrowDown" && input.selectionEnd === input.value.length && sentHistoryPos < sentHistory.length) {
        e.preventDefault();
        sentHistoryPos++;
        draftRevision++;
        input.value = sentHistoryPos === sentHistory.length ? sentHistoryDraft : sentHistory[sentHistoryPos];
        input.selectionStart = input.selectionEnd = input.value.length;
    }
}
function closeEmojiPanel() {
    if (emojiPanel) {
        emojiPanel.remove();
        emojiPanel = null;
    }
}

function openPMKeepView(uid) {
    pmTabs.set(uid, { uid, nick: knownPeerName(uid), unread: 0, offline: false, pendingRead: "" });
    renderTabs();
}

// --- file staging: paste / drop (98/100) ---------------------------------------

function stageFiles(fileList) {
    const scope = captureScope(readSendScope);
    readStagedFiles(fileList, () => scopeIsCurrent(scope, readSendScope), file => {
        pendingFiles.push(file);
        renderFilePreview();
    });
}

// readStagedFiles applies the chat attachment rules (25 MiB cap, safe unique
// display names, image previews) for every composer, including groups.
export function readStagedFiles(fileList, isCurrent, onFile) {
    for (const f of fileList) {
        if (f.size > ATTACH_MAX_BYTES) {
            V().toast(t("chat.attachmentTooLarge", { name: f.name || t("chat.file"), size: Math.round(ATTACH_MAX_BYTES / 1048576) }), "warn");
            continue;
        }
        const reader = new FileReader();
        reader.onload = () => {
            if (!isCurrent()) return;
            const dataURL = reader.result;
            const rawName = (f.name || "image.png").replace(/[\[\]#]/g, "_");
            const extIdx = rawName.lastIndexOf(".");
            const uniqueId = Date.now().toString(36) + "_" + Math.random().toString(36).slice(2, 6);
            let uniqueName = rawName;
            if (extIdx > 0) {
                uniqueName = rawName.slice(0, extIdx) + "_" + uniqueId + rawName.slice(extIdx);
            } else {
                uniqueName = rawName + "_" + uniqueId;
            }
            onFile({
                name: uniqueName,
                dataBase64: dataURL.split(",")[1] || "",
                isImage: f.type.startsWith("image/"),
                dataURL: f.type.startsWith("image/") ? dataURL : null,
            });
        };
        reader.onerror = () => { if (isCurrent()) V().toast(t("chat.readFileFailed", { name: f.name || t("chat.file") }), "warn"); };
        reader.readAsDataURL(f);
    }
}

function renderFilePreview() {
    const row = $("file-preview-row");
    row.innerHTML = "";
    row.classList.toggle("hidden", pendingFiles.length === 0);
    pendingFiles.forEach((f, i) => {
        const item = document.createElement("div");
        item.className = "file-preview";
        if (f.dataURL) {
            const img = document.createElement("img");
            img.src = f.dataURL;
            img.alt = f.name;
            item.appendChild(img);
        } else {
            const chip = document.createElement("span");
            chip.className = "file-chip";
            chip.textContent = "📎 " + f.name;
            item.appendChild(chip);
        }
        if (isEditable(f)) item.appendChild(editStagedButton(f));
        const x = document.createElement("button");
        x.textContent = "✕";
        x.title = t("chat.remove");
        x.onclick = () => {
            pendingFiles.splice(i, 1);
            renderFilePreview();
        };
        item.appendChild(x);
        row.appendChild(item);
    });
}

// (605) Edit opens the image editor for a staged image; the result replaces
// that staged file only while it is still staged in the same conversation.
const editingStaged = new WeakSet();
function editStagedButton(f) {
    const edit = document.createElement("button");
    edit.className = "file-preview-edit";
    edit.textContent = "✎";
    edit.title = t("chat.imageEditor.edit", { name: f.name });
    edit.setAttribute("aria-label", edit.title);
    edit.onclick = async () => {
        // One editor per staged file; a second click while it loads or is
        // open does nothing.
        if (editingStaged.has(f)) return;
        editingStaged.add(f);
        const scope = captureScope(readSendScope);
        let edited;
        try {
            edited = await openImageEditor(f, {
                maxBytes: ATTACH_MAX_BYTES,
                isCurrent: () => scopeIsCurrent(scope, readSendScope) && pendingFiles.includes(f),
                toast: (message, kind) => V().toast(message, kind),
            });
        } finally {
            editingStaged.delete(f);
        }
        const at = pendingFiles.indexOf(f);
        if (!edited || at < 0 || !scopeIsCurrent(scope, readSendScope)) return;
        pendingFiles[at] = edited;
        renderFilePreview();
    };
    return edit;
}

function insertAtCursor(text, input = $("chat-text")) {
    const main = input === $("chat-text");
    if (main) draftRevision++;
    const pos = input.selectionStart ?? input.value.length;
    input.value = input.value.slice(0, pos) + text + input.value.slice(input.selectionEnd ?? pos);
    input.selectionStart = input.selectionEnd = pos + text.length;
    if (main) updateComposerCount();
    else input.dispatchEvent(new Event("input", { bubbles: true }));
    input.focus();
}

// toggleSharedEmojiPanel opens the chat emoji picker (built-in and server
// emoji) for another composer, such as a private group.
export function toggleSharedEmojiPanel(input, anchor) {
    toggleEmojiPanel({ input, anchor });
}

function toggleEmojiPanel(target = null) {
    if (emojiPanel) {
        closeEmojiPanel();
        return;
    }
    const insert = text => { if (!target || target.input.isConnected) insertAtCursor(text, target?.input); };
    emojiPanel = document.createElement("div");
    const panel = emojiPanel;
    const panelGeneration = V().state.serverGeneration;
    const currentPanel = () => emojiPanel === panel && panelGeneration === V().state.serverGeneration;
    emojiPanel.className = "emoji-panel";
    emojiPanel.onclick = (e) => e.stopPropagation();

    // (607) Search, favorites and recents. Right-click (or Alt+click) an
    // emoji to pin or unpin it as a favorite.
    // Settings can be replaced while the picker is open (settings_update), so
    // every action reads the current object.
    const prefs = () => V().state.settings || {};
    const sections = document.createElement("div");
    sections.className = "emoji-sections";
    const results = document.createElement("div");
    results.className = "emoji-grid emoji-results hidden";
    // Server emoji names belong to one server, so only unicode emoji are
    // remembered across servers in recents and favorites.
    const remembered = e => !/^:[^:\s]+:$/.test(e);
    const choose = e => {
        insert(e);
        if (!remembered(e)) return;
        const settings = prefs();
        settings.emoji_recents = recordEmojiUse(settings.emoji_recents, e);
        persistSettings();
    };
    const emojiButton = (e, title) => {
        const b = document.createElement("button");
        b.type = "button";
        b.className = "emoji-choice";
        b.dataset.emoji = e;
        const custom = /^:[^:\s]+:$/.test(e);
        if (custom) {
            const img = document.createElement("img");
            img.alt = e;
            b.appendChild(img);
            void emojiURL(e.slice(1, -1)).then(url => { if (url && currentPanel()) img.src = url; });
        } else {
            b.textContent = e;
        }
        const code = custom ? "" : Object.entries(EMOJI).find(([, v]) => v === e)?.[0];
        b.title = title || (custom ? e : code ? `:${code}:` : e);
        b.onclick = event => {
            if (event.altKey && remembered(e)) { toggleFav(e); return; }
            choose(e);
        };
        if (remembered(e)) b.oncontextmenu = event => { event.preventDefault(); toggleFav(e); };
        return b;
    };
    const section = (label, list, className = "") => {
        if (!list.length) return;
        const head = document.createElement("div");
        head.className = "emoji-cat";
        head.textContent = label;
        const grid = document.createElement("div");
        grid.className = "emoji-grid" + (className ? " " + className : "");
        for (const e of list) grid.appendChild(emojiButton(e));
        sections.append(head, grid);
    };
    const renderSections = () => {
        sections.replaceChildren();
        const settings = prefs();
        section(t("chat.emojiFavorites"), storedEmoji(settings.emoji_favorites, MAX_FAVORITES).filter(remembered), "emoji-favorites");
        section(t("chat.emojiRecent"), storedEmoji(settings.emoji_recents, MAX_RECENT).filter(remembered), "emoji-recent");
        for (const [cat, list] of EMOJI_CATS) section(t(cat), list);
    };
    const toggleFav = e => {
        const settings = prefs();
        const current = storedEmoji(settings.emoji_favorites, MAX_FAVORITES);
        const pinned = current.includes(e);
        if (!pinned && current.length >= MAX_FAVORITES) {
            V().toast(t("chat.emojiFavoritesFull", { max: MAX_FAVORITES }), "warn");
            return;
        }
        settings.emoji_favorites = toggleFavorite(current, e);
        persistSettings();
        V().toast(t(pinned ? "chat.emojiUnpinned" : "chat.emojiPinned", { emoji: e }));
        renderSections();
    };
    const search = document.createElement("input");
    search.type = "search";
    search.className = "emoji-search";
    search.placeholder = t("chat.emojiSearch");
    search.setAttribute("aria-label", t("chat.emojiSearch"));
    search.title = t("chat.emojiFavoriteHint");
    const runSearch = () => {
        const query = search.value.trim();
        results.classList.toggle("hidden", !query);
        sections.classList.toggle("hidden", !!query);
        results.replaceChildren();
        if (!query) return;
        const index = emojiIndex(EMOJI, customEmoji.map(e => e.name));
        const found = searchEmoji(index, query).slice(0, 80);
        if (!found.length) {
            const none = document.createElement("div");
            none.className = "set-hint";
            none.textContent = t("chat.emojiNoResults");
            results.appendChild(none);
        }
        for (const entry of found) results.appendChild(emojiButton(entry.emoji, ":" + entry.codes[0] + ":"));
    };
    search.addEventListener("input", runSearch);
    search.addEventListener("keydown", event => {
        if (event.key !== "Enter") return;
        event.preventDefault();
        results.querySelector(".emoji-choice")?.click();
    });
    emojiPanel.append(search, results, sections);
    renderSections();
    queueMicrotask(() => { if (currentPanel()) search.focus(); });

    // Custom server emoji, cached as data URLs.
    const head = document.createElement("div");
    head.className = "emoji-cat";
    head.textContent = t("chat.serverEmoji");
    emojiPanel.appendChild(head);
    // (96) upload is permission-gated server-side, so the button is always
    // offered and a denial comes back as an error frame.
    const up = document.createElement("button");
    up.className = "emoji-upload";
    up.textContent = t("desktop.upload");
    up.title = t("chat.uploadEmojiHint");
    up.onclick = async (ev) => {
        ev.stopPropagation();
        const generation = V().state.serverGeneration;
        const tabID = V().state.activeTabID;
        const img = await pickIcon(128, 0.9);
        if (!img?.dataBase64 || generation !== V().state.serverGeneration) return;
        const name = (await promptDialog({
            title: t("chat.uploadEmojiTitle"),
            label: t("chat.emojiShortcode"),
            confirmLabel: t("chat.upload"),
            serverScoped: true,
        }) || "").trim();
        if (!name || generation !== V().state.serverGeneration) return;
        try {
            const err = await app().EmojiUploadForTab(tabID, name, img.dataBase64);
            if (generation !== V().state.serverGeneration) return;
            if (err) {
                V().toast(t("chat.emojiFailed", { error: String(err) }), "warn");
                return;
            }
            customDirty = true; // refetch so the new one appears in the picker
            V().toast(t("chat.emojiRequested", { name }));
        } catch (err) {
            if (generation === V().state.serverGeneration) V().toast(t("chat.emojiFailed", { error: String(err) }), "warn");
        }
    };
    head.appendChild(up);
    const grid = document.createElement("div");
    grid.className = "emoji-grid";
    emojiPanel.appendChild(grid);
    ensureCustomEmoji().then(() => {
        if (!currentPanel()) return;
        // A search typed before the server list arrived now includes it.
        if (search.value.trim()) runSearch();
        if (customEmoji.length === 0) {
            const hint = document.createElement("div");
            hint.className = "set-hint";
            hint.textContent = t("chat.noEmoji");
            grid.appendChild(hint);
            return;
        }
        for (const e of customEmoji) {
            const slot = document.createElement("span");
            slot.hidden = true;
            grid.appendChild(slot);
            emojiURL(e.name).then(url => {
                if (!currentPanel() || !url) { slot.remove(); return; }
                slot.replaceWith(emojiButton(":" + e.name + ":"));
            });
        }
    });

    const r = (target?.anchor || $("chat-emoji")).getBoundingClientRect();
    emojiPanel.style.right = Math.max(8, window.innerWidth - r.right) + "px";
    emojiPanel.style.bottom = (window.innerHeight - r.top + 8) + "px";
    document.body.appendChild(emojiPanel);
}

// ---------------------------------------------------------------------------
// Search (110)
// ---------------------------------------------------------------------------

function openSearch() {
    $("chat-search-row").classList.remove("hidden");
    $("chat-search-btn").setAttribute("aria-expanded", "true");
    $("chat-search").focus();
}

function closeSearch() {
    cancelChatSearch();
    $("chat-search-row").classList.add("hidden");
    $("chat-search-btn").setAttribute("aria-expanded", "false");
    $("chat-search").value = "";
    searchQ = "";
    searchChannel = "current";
    applySearchFilter();
    $("chat-search-btn").focus();
}

function applySearchFilter() {
    const log = $("chat-log");
    const q = searchQ.toLowerCase();
    if (virtual && !virtual.top.isConnected) virtual = null; // the log was cleared elsewhere
    if (virtual) {
        // (601) Filter the rows themselves: hidden rows would still need to
        // exist in the DOM. Matches cover author, text and attachment names.
        const total = virtual.items.filter(item => !item.divider).length;
        if (virtual.query !== q) {
            virtual.query = q;
            setVirtualRows(q ? virtual.items.filter(item => !item.divider && virtualSearchText(item).includes(q)) : virtual.items);
            if (q) { log.scrollTop = log.scrollHeight; atBottom = true; }
            renderVirtualWindow({ force: true });
        }
        const count = $("chat-search-count");
        count.textContent = t("polish.matches", { count: q ? virtual.visible.length : total, total });
        count.classList.toggle("hidden", !q);
        return;
    }
    clearMarks(log);
    let matches = 0;
    const messages = log.querySelectorAll(".msg.rich");
    messages.forEach((el) => {
        const show = !q || el.textContent.toLowerCase().includes(q);
        el.classList.toggle("hidden", !show);
        if (show) matches++;
        if (show && q) {
            const body = el.querySelector(".msg-text");
            if (body) markIn(body, q);
        }
    });
    const count = $("chat-search-count");
    count.textContent = t("polish.matches", { count: matches, total: messages.length });
    count.classList.toggle("hidden", !q);
    groupMessages(log);
}

function groupMessages(log) {
    let previous = null;
    for (const row of log.children) {
        const stamp = Number(row.dataset.ts);
        const priorStamp = Number(previous?.dataset.ts);
        const eligible = row.matches(".msg.rich:not(.hidden):not(.deleted)");
        const sameAuthor = eligible && previous && row.dataset.authorGroup && row.dataset.authorGroup === previous.dataset.authorGroup;
        const together = sameAuthor && stamp >= priorStamp && stamp - priorStamp < 5 * 60 * 1000 &&
            new Date(stamp).toDateString() === new Date(priorStamp).toDateString();
        row.classList.toggle("grouped", !!together);
        previous = eligible ? row : null;
    }
}

function clearMarks(root) {
    root.querySelectorAll("mark").forEach((mk) => {
        const parent = mk.parentNode;
        parent.replaceChild(document.createTextNode(mk.textContent), mk);
        parent.normalize();
    });
}

function markIn(el, q) {
    const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
    const nodes = [];
    while (walker.nextNode()) nodes.push(walker.currentNode);
    for (const node of nodes) {
        const text = node.nodeValue;
        const folded = text.toLowerCase();
        let start = 0;
        let idx = folded.indexOf(q);
        if (idx < 0) continue;
        const fragment = document.createDocumentFragment();
        while (idx >= 0) {
            fragment.append(document.createTextNode(text.slice(start, idx)));
            const mark = document.createElement("mark");
            mark.textContent = text.slice(idx, idx + q.length);
            fragment.append(mark);
            start = idx + q.length;
            idx = folded.indexOf(q, start);
        }
        fragment.append(document.createTextNode(text.slice(start)));
        node.replaceWith(fragment);
    }
}

// SEARCH_MAX mirrors the server's chat_search_max_messages default; the Go
// layer applies its own cap, this is only what we ask for.
const SEARCH_MAX = 2000;


// searchAll runs the full-history search. It is CLIENT-side: App.ChatSearch
// pages the scope in Go and matches over bodies it decrypted itself, because
// the server stores only ciphertext and cannot match on content (110).
async function searchAll() {
    const scope = captureScope(readExportScope);
    const dm = scope.kind === "dm" ? getDMOwner() : null;
    const q = $("chat-search").value.trim();
    if (!q) return;
    const btn = $("chat-search-server");
    if (btn && btn.disabled) return;
    if (view.kind === "channel" && !V().state.myChannelID) {
        V().toast(t("polish.joinSearch"), "info", "alert");
        return;
    }
    cancelChatSearch();
    const operation = { id: crypto.randomUUID(), scope, unsubscribe: null, scanned: 0 };
    activeSearch = operation;
    const current = () => activeSearch === operation && exportScopeIsCurrent(scope);
    btn.disabled = true;
    btn.textContent = t("polish.searching", { count: "" });
    // The paging loop lives in Go now: the keys never cross into the webview
    // and a page can use the store's cap of 200 instead of the UI's 50 (110).
    operation.unsubscribe = window.runtime.EventsOn("chatsearch:progress", data => {
        const count = scanProgressCount(data, operation.id);
        if (current() && count !== null) btn.textContent = t("polish.searching", { count: operation.scanned + count });
    });
    let res = null;
    try {
        if (scope.kind === "dm") res = await callDMHistory(dm, "DMSearchForContext", scope.uid, q, SEARCH_MAX);
        else {
            const visible = V().state.channels.map(channel => Number(channel.ChannelID)).filter(id => Number.isSafeInteger(id) && id > 0);
            const targets = searchChannel === "all" ? [...new Set([scope.channelID, 0, ...visible])]
                : searchChannel === "current" ? [scope.channelID] : [Number(searchChannel)];
            res = { messages: [], scanned: 0, undecryptable: 0, failed: 0, complete: true };
            for (const [index, channelID] of targets.entries()) {
                if (!current()) return;
                if (res.scanned >= SEARCH_MAX) { res.complete = false; break; }
                if (channelID !== 0 && channelID !== scope.channelID && !visible.includes(channelID)) throw new Error("channel unavailable");
                try {
                    operation.scanned = res.scanned;
                    const page = await app().ChatSearchForTab(scope.tabID, operation.id, channelID, q, SEARCH_MAX - res.scanned);
                    if (!current()) return;
                    res.messages.push(...(page.messages || []).map(message => ({ ...message, channel_id: channelID })));
                    res.scanned += page.scanned || 0; res.undecryptable += page.undecryptable || 0;
                    if (page.complete === false) res.complete = false;
                } catch (error) {
                    if (targets.length === 1) throw error;
                    res.failed++; res.complete = false;
                }
                if (index < targets.length - 1 && res.scanned >= SEARCH_MAX) res.complete = false;
            }
        }
    } catch (e) {
        if (current()) V().toast(t("polish.searchFailed", { error: String(e) }), "warn");
    }
    operation.unsubscribe?.();
    if (!current()) return;
    cancelChatSearch();
    if (res) showSearchResults(q, res, scope);
}

export function searchEncryptionBadge(message, direct = false) {
    const verified = !!message.enc_verified;
    return encryptionBadge({ text: message.body, direct, enc: verified, encVerified: verified, encMode: encModeFrom(verified, message.enc_mode), protocol: message.protocol || "" });
}

function showSearchResults(q, response, scope) {
    const results = response.messages || [], scanned = response.scanned || 0, undecryptable = response.undecryptable || 0;
    const channels = [{ id: "current", name: t("midnight.searchCurrent") }];
    if (scope.kind !== "dm") channels.push({ id: "all", name: t("midnight.searchAllChannels") }, { id: 0, name: t("chat.globalTitle") },
        ...V().state.channels.map(channel => ({ id: channel.ChannelID, name: channel.Name })));
    let summary = (undecryptable ? t("polish.searchPartial", { count: results.length, missing: undecryptable }) : t("polish.searchMatches", { count: results.length })) + " · " + t("polish.searched", { count: scanned });
    if (scanned >= SEARCH_MAX) summary += " · " + t("polish.searchCap", { count: SEARCH_MAX });
    else if (response.complete === false) summary += " · " + t("midnight.searchIncomplete");
    if (response.failed) summary += " · " + t("midnight.searchPartial", { count: response.failed });
    const current = () => exportScopeIsCurrent(scope);
    const overlay = createSearchWorkspace({ query: q, results, summary, channels, selectedChannel: searchChannel, current,
        highlight: markIn,
        unified: {
            members: V().state.clients, channels: V().state.channels, me: sessionUserID(V().state), blocked: V().state.settings?.blocked_users || [], avatars: V().state.avatars, avatarColor,
            // Files: the current channel's storage (there is no cross-channel file search on the server).
            loadFiles: scope.kind === "dm" ? null : async () => { const page = await app().FileListForTab(scope.tabID, scope.channelID, ""); return current() ? (page?.entries || []).map(entry => ({ ...entry, channel_id: scope.channelID })) : []; },
            onOpenMember: hit => { if (current()) openPM(hit.uid, hit.name); },
            onOpenChannel: hit => { if (current()) { window.__noxaFiles?.activateWorkspaceTab?.("chat"); void openChannelTab(hit.id); } },
            onOpenFile: () => { if (current()) window.__noxaFiles?.activateWorkspaceTab?.("files", { focus: true }); },
        },
        renderBadge: message => encryptionBadgeElement(searchEncryptionBadge(message, scope.kind === "dm")),
        onAdvanced: scope.kind !== "dm" ? openHistorySearch : null,
        renderBody: (container, message) => renderBody(container, { ...normalize(message, Number(message.channel_id ?? scope.channelID)), isDM: scope.kind === "dm" }),
        onSearch: (query, channel) => { $("chat-search").value = query; searchChannel = channel; searchQ = query; applySearchFilter(); void searchAll(); },
        onOpen: (message, panel) => {
            closeDialog(panel);
            void jumpMessageReference(scope.kind === "dm" ? { kind: "dm", peer_id: scope.uid, client_message_id: message.client_msg_id, local_seq: message.seq || message.id }
                : { kind: "channel", channel_id: message.channel_id ?? scope.channelID, message_id: message.id }, { isCurrent: current, continueConversation: true });
        },
        loadContext: async message => {
            if (scope.kind === "dm") {
                const owner = getDMOwner();
                const rows = await callDMHistory(owner, "DMHistoryLoadForContext", scope.uid);
                if (!current() || !dmOwnerIsCurrent(owner)) return [];
                const index = rows.findIndex(row => Number(row.seq) === Number(message.id));
                return index < 0 ? [] : rows.slice(Math.max(0, index - 2), index + 3).map(row => ({ ...row, id: row.seq }));
            }
            const page = await app().ChatHistoryForTab(scope.tabID, message.channel_id ?? scope.channelID, Number(message.id) + 1, 6);
            if (!current()) return [];
            return (page.messages || []).filter(entry => entry.enc_verified && !entry.deleted).reverse();
        },
    });
    overlay.addEventListener("click", event => {
        const link = event.target.closest(".md-link[data-url]");
        if (link && current()) { event.preventDefault(); void openExternalURL(link.dataset.url).catch(() => {}); }
    });
    searchResultsPanel = overlay;
    mountServerDialog(overlay, { onClose: () => { if (searchResultsPanel === overlay) searchResultsPanel = null; } });
}

// exportChat writes the WHOLE stored history out. The transcript is built in
// Go — ChatExportHistory pages and decrypts the entire scope, DMExportHistory
// reads the sealed local log — because the view holds only the window it
// happened to scroll through, and an export of that window silently drops
// everything else (125/122). Everything it produces is decrypted, so a plain
// export is the one place this client can undo the storage guarantee: it takes
// an explicit confirm, and the encrypted container is offered first.
async function exportChat() {
    const attempt = ++exportAttempt;
    activeExport?.progress.close();
    const exportScope = captureScope(readExportScope);
    const dm = exportScope.kind === "dm" ? getDMOwner() : null;
    const attemptIsCurrent = () => attempt === exportAttempt && exportScopeIsCurrent(exportScope);
    // Without a joined channel the channel view has no scope of its own, and
    // channel id 0 is GLOBAL: exporting it here would hand over a different
    // conversation than the one on screen.
    if (exportScope.kind === "channel" && !exportScope.channelID) {
        V().toast(t("chat.joinExport"), "info", "alert");
        return;
    }
    const name = exportScope.kind === "dm" ? "dm-" + exportScope.uid.slice(0, 8)
        : exportScope.kind === "global" ? "global"
        : (V().state.channels.find((c) => c.ChannelID === exportScope.channelID)?.Name || "channel");

    const pass = await askExportPassphrase();
    if (pass === null || !attemptIsCurrent()) return;

    const prog = exportProgressDialog();
    const operation = { id: crypto.randomUUID(), progress: prog };
    activeExport = operation;
    const current = () => activeExport === operation && attemptIsCurrent();
    let unsub = window.runtime.EventsOn("chatexport:progress", data => {
        const count = scanProgressCount(data, operation.id);
        if (current() && count !== null) prog.update(count);
    });
    prog.setCleanup(() => {
        if (activeExport === operation) activeExport = null;
        if (!unsub) return;
        unsub();
        unsub = null;
    });
    let res = null;
    try {
        res = exportScope.kind === "dm"
            ? await callDMHistory(dm, "DMExportHistoryForContext", exportScope.uid)
            : await app().ChatExportHistoryForTab(exportScope.tabID, operation.id, exportScope.channelID, 0);
    } catch (e) {
        if (current()) V().toast(t("chat.exportFailed", { error: String(e) }), "warn");
    }
    const ready = current();
    prog.close();
    if (!ready || !res || !attemptIsCurrent()) return;

    const contents = res.text || "";
    if (pass !== "") {
        try {
            await app().ExportChatEncrypted(`noxa-${name}.noxachat`, contents, pass);
            if (!attemptIsCurrent()) return;
        } catch (e) {
            if (!attemptIsCurrent()) return;
            V().toast(t("chat.exportFailed", { error: String(e) }), "warn");
            return;
        }
    } else {
        const err = await app().ExportChat(`noxa-${name}.txt`, contents);
        if (!attemptIsCurrent()) return;
        if (err) {
            V().toast(t("chat.exportFailed", { error: String(err) }), "warn");
            return;
        }
    }
    // The same notice rides inside the file; repeating it here is what stops a
    // partial transcript from being taken for a whole one before it is opened.
    if (res.complete === false || res.undecryptable > 0) {
        V().toast(t("chat.exportCount", { count: res.messages }) +
            (res.undecryptable > 0 ? t("chat.exportUnreadable", { count: res.undecryptable }) : "") +
            (res.complete === false ? t("chat.exportLimit") : ""), "warn");
    }
}

// ---------------------------------------------------------------------------
// Announcement banner (132) + MOTD (133)
// ---------------------------------------------------------------------------

export function onAnnouncement(d) {
    // A transient broadcast is a one-time alert: notify, but keep the stored
    // announcement banner as it is.
    if (d.transient) {
        const alert = d.text || "";
        // Not stored anywhere else, so the notification keeps the full text
        // (the server caps a broadcast at 2048 bytes).
        if (alert) window.__noxaNotify?.notify("announcement", t("chat.announcement", { message: alert }), { className: "messages", kind: "warn" });
        return;
    }
    const box = $("banner-box");
    box.innerHTML = "";
    const text = d.text || "";
    if (!text) return;
    // (385) announcements go through the notification matrix.
    window.__noxaNotify?.notify("announcement", t("chat.announcement", { message: text.slice(0, 100) }), { className: "messages", kind: "warn" });
    const h = hashStr(text);
    const s = V().state.settings;
    if (s?.dismissed_announcement === h) return; // already dismissed
    const b = document.createElement("div");
    b.className = "announce-banner";
    const announcementText = document.createElement("span");
    announcementText.textContent = "📢 " + text;
    const x = document.createElement("button");
    x.textContent = "✕";
    x.title = t("chat.dismiss");
    x.onclick = () => {
        b.remove();
        if (s) {
            s.dismissed_announcement = h;
            persistSettings();
        }
    };
    b.appendChild(announcementText);
    b.appendChild(x);
    box.appendChild(b);
}

export async function onConnect() {
    initConversations();
    const st = V().state;
    const { activeTabID: tabID, serverGeneration: generation } = st;
    const current = () => tabID === st.activeTabID && generation === st.serverGeneration;
    composerLimit = null;
    updateComposerCount();
    const limitScope = readChatServerScope();
    void Promise.resolve().then(() => app().ServerInfoForTab(tabID)).then(info => {
        if (!current() || !chatServerIsCurrent(limitScope)) return;
        composerLimit = { scope: limitScope, bytes: Number.isSafeInteger(info?.chat_max_bytes) ? info.chat_max_bytes : 0 };
        updateComposerCount();
    }).catch(() => {});
    // The context resolves the connection's key, which may differ from the
    // identity selected for the next connection. Acquisition sets myUniqueID.
    await getDMOwner().ready;
    if (!current()) return;
    restorePMTabs(); // (122) conversations that survived the last restart
    try {
        const channelIDs = await app().SubscriptionsForTab(tabID);
        if (!current()) return;
        onSubscriptions({ channel_ids: channelIDs });
    } catch { /* the live authoritative event is still the primary path */ }
    if (!current()) return;
    // (133) surface the server MOTD once per connect. It is a server notice,
    // not a message: styling it as one would put it next to a shield or a lock
    // it has not earned.
    try {
        const motd = await app().MOTDForTab(tabID);
        if (!current()) return;
        if (motd) V().sysMsg(t("chat.serverNotice", { message: motd }));
    } catch { /* MOTD is best-effort */ }
}

// reportRead tells the server this desktop read a conversation, so the
// account's phones clear its notification. Best effort.
function reportRead(scope, id) {
    if (id === undefined || id === null || id === "") return;
    try { void app().ReportReadForTab?.(V().state.activeTabID || "", scope, String(id), "")?.catch?.(() => {}); } catch { /* older binding */ }
}

export function onMyChannelChanged() {
    const st = V().state;
    if (view.kind === "channel") invalidateChatViewWork();
    if (unread.delete(st.myChannelID)) V().renderTree();
    reportRead("channel", st.myChannelID);
    if (view.kind === "chan" && view.id === st.myChannelID) {
        setView({ kind: "channel" });
    } else if (view.kind === "channel") renderView();
    else updateHeader();
    renderTabs();
}

// Channel deletion can remove a whole subtree in one event. Purge every
// channel-owned cache immediately instead of waiting for a later subscription
// snapshot, and leave a deleted subscribed-channel view for the joined scope.
export function onChannelsDeleted(channelIDs) {
    const removed = new Set((channelIDs || []).map(Number).filter((id) => id > 0));
    if (removed.size === 0) return;
    subscriptions = subscriptions.filter((id) => !removed.has(id));
    for (const id of removed) {
        recentlyClosedChats.delete("ch:" + id);
        tabSubscriptionChanges.get(id)?.finish(false);
        chanTabs.delete(id);
        unread.delete(id);
        store.delete("ch:" + id);
        pinnedIDs.delete("ch:" + id);
        pendingPinChanges.delete("ch:" + id);
    }
    if (removed.has(pendingChannelTab)) pendingChannelTab = 0;
    if (view.kind === "chan" && removed.has(view.id)) {
        $("chat-scope").value = "channel";
        V().setDirectTargetVisible(false);
        setView({ kind: "channel" });
        return;
    }
    renderTabs();
    updateHeader();
}

// resetView clears all per-server chat state (281 tab switch): message
// stores, unread badges, PM tabs, and the rendered panes. The tab journal
// replay rebuilds the view from server frames afterwards.
export function resetView(options = {}) {
    resetDiscussions();
    composerLimit = null;
    updateComposerCount();
    resetConversations();
    resetDMOwner();
    V().state.myUniqueID = "";
    invalidateChatViewWork();
    closeEmojiPanel();
    closeReactStrip();
    view = { kind: "channel" };
    store.clear();
    unread.clear();
    pmTabs.clear();
    groupTabs.clear();
    chanTabs.clear();
    subscriptions = [];
    pendingChannelTab = 0;
    replyTo = null;
    pendingFiles = [];
    attachmentQueue?.reset();
    newCount = 0;
    jl.verb = null;
    jl.names = [];
    jl.el = null;
    customEmoji = [];
    emojiURLs.clear();
    textPreviewCache.clear();
    clearInlineThumbnails();
    expandedTextPreviews.clear();
    emojiURLRequests.clear(); // late replies from the old server stay with their callers
    customDirty = true;
    for (const b of offlineBatch.values()) {
        if (b.timer) clearTimeout(b.timer);
    }
    offlineBatch.clear();
    if (!options.preserveReconnectAnnouncements) cancelReconnectAnnouncementBatch();
    linkCards.clear();
    receipts.clear();
    myReactions.clear();
    pinnedIDs.clear();
    pendingPinChanges.clear();
    threadCache.clear();
    resetDMState();
    closeThreadPanel();
    closePinsPanel();
    typers.clear();
    resetTypingOut();
    if (typingTimer) {
        clearInterval(typingTimer);
        typingTimer = null;
    }
    renderTyping();
    virtual = null;
    flashing = null;
    rowHeights.clear();
    $("chat-log").classList.remove("chat-virtual");
    $("chat-log").innerHTML = "";
    $("pm-tabs").innerHTML = "";
    $("pm-tabs").classList.add("hidden");
    $("reply-bar").classList.add("hidden");
    $("file-preview-row").classList.add("hidden");
    $("chat-head-title").textContent = t("desktop.chat");
    $("chat-topic").classList.add("hidden");
    renderTabs();
    // (122) DM logs are sealed to the IDENTITY, not to a server, so the same
    // conversations belong on the tab that was just switched to.
    restorePMTabs();
}

// ---------------------------------------------------------------------------
// Join/leave system lines with collapsing (130/131)
// ---------------------------------------------------------------------------

const jl = { verb: null, names: [], more: 0, ts: 0, el: null };
// A collapsed burst names at most this many people, then counts the rest.
const JOIN_LEAVE_NAMES = 20;

export function sysJoinLeave(nick, verb) {
    const s = V().state.settings;
    if (s && s.sys_join_leave === false) return; // (130) category filter
    const now = Date.now();
    // (131) consecutive same-verb lines inside 60s collapse into one line.
    if (jl.verb === verb && jl.el && jl.el.isConnected && now - jl.ts < 60000) {
        if (jl.names.length < JOIN_LEAVE_NAMES) jl.names.push(nick);
        else jl.more++;
        jl.ts = now;
        jl.el.textContent = "— " + jl.names.join(", ") + (jl.more ? ` +${jl.more}` : "") + " " + verb + " —";
        return;
    }
    jl.verb = verb;
    jl.names = [nick];
    jl.more = 0;
    jl.ts = now;
    const el = document.createElement("div");
    el.className = "msg sys";
    el.textContent = "— " + nick + " " + verb + " —";
    const log = $("chat-log");
    log.appendChild(el);
    // Presence churn obeys the same row cap as chat messages.
    trimLog(log, s?.chat_max_lines || 200);
    jl.el = el;
    if (atBottom) scrollToBottom();
}

// ---------------------------------------------------------------------------
// Display prefs (126-129)
// ---------------------------------------------------------------------------

export function applyChatPrefs() {
    const s = V().state.settings || {};
    const log = $("chat-log");
    log.classList.toggle("chat-compact", (s.chat_density || "comfortable") === "compact");
    log.classList.toggle("chat-bubbles", (s.chat_layout || "irc") === "bubbles");
    log.style.setProperty("--chat-font-size", (s.chat_font_size || 14) + "px");
    const previewsEnabled = s.link_previews !== false;
    if (linkPreviewPreference !== previewsEnabled) {
        linkPreviewPreference = previewsEnabled;
        if (!previewsEnabled) { closeLinkCard(); document.querySelectorAll(".youtube-preview, .x-post-preview, .video-portal-preview").forEach(card => card.remove()); }
        else {
            const scope = captureScope(readExportScope);
            for (const message of getStore(activeKey()).msgs) {
                const body = log.querySelector(`[data-scroll-key="${CSS.escape(message.renderKey || "")}"] .msg-text`);
                if (body && !body.querySelector(".youtube-preview")) renderYouTubePreviews(body, { enabled: true, conversation: previewConversation(message), scope, isCurrent: () => exportScopeIsCurrent(scope) && V().state.settings?.link_previews !== false });
                if (body && !body.querySelector(".x-post-preview")) renderXPostPreviews(body, { enabled: true, conversation: previewConversation(message), scope, isCurrent: () => exportScopeIsCurrent(scope) && V().state.settings?.link_previews !== false });
                if (body && !body.querySelector(".video-portal-preview")) renderVideoPortalPreviews(body, { enabled: true, conversation: previewConversation(message), scope, isCurrent: () => exportScopeIsCurrent(scope) && V().state.settings?.link_previews !== false });
            }
        }
    }
    // Timestamps re-render live when the mode changes (126).
    log.querySelectorAll(".msg[data-ts]").forEach((el) => {
        const t = el.querySelector(".msg-timestamp");
        if (t) t.textContent = fmtTime(Number(el.dataset.ts));
    });
}

// Export the pure message and switcher boundaries for compatibility coverage;
// UI event handlers continue to use these same implementations above.
export { fmtSlowMode, mentionsMe, normalize, qsScore, resolveParent };

// ---------------------------------------------------------------------------
// @nickname tab-completion in the chat input (105/106)
// ---------------------------------------------------------------------------

let tabCycle = null; // {start, end, base, matches, idx}

function handleTabComplete(e) {
    const input = $("chat-text");
    const pos = input.selectionStart ?? input.value.length;
    if (tabCycle && pos === tabCycle.end) {
        e.preventDefault();
        tabCycle.idx = (tabCycle.idx + 1) % tabCycle.matches.length;
        const pick = tabCycle.matches[tabCycle.idx];
        draftRevision++;
        input.value = input.value.slice(0, tabCycle.start) + pick + " " + input.value.slice(tabCycle.end);
        tabCycle.end = tabCycle.start + pick.length + 1;
        input.selectionStart = input.selectionEnd = tabCycle.end;
        return;
    }
    const before = input.value.slice(0, pos);
    const m = before.match(/@([\w-]*)$/);
    if (!m) {
        tabCycle = null;
        return;
    }
    const base = m[1].toLowerCase();
    const names = V().state.clients
        .filter((c) => c.client_id !== V().state.myClientID)
        .map((c) => c.nickname || c.unique_id)
        .filter((n) => n && n.toLowerCase().startsWith(base)).map(n => "@" + n);
    if (view.kind !== "dm") names.push(...roleMentionChoices(V().state.clients, base).map(role => role.token));
    if (canMentionAll()) {
        for (const f of MENTION_ALL_FORMS) if (f.startsWith(base)) names.push("@" + f);
    }
    if (names.length === 0) {
        tabCycle = null;
        return;
    }
    e.preventDefault();
    const start = pos - m[0].length;
    const pick = names[0];
    const end = start + pick.length + 1;
    tabCycle = { start, end, base, matches: names, idx: 0 };
    draftRevision++;
    input.value = input.value.slice(0, start) + pick + " " + input.value.slice(pos);
    input.selectionStart = input.selectionEnd = end;
}

// ---------------------------------------------------------------------------
// init
// ---------------------------------------------------------------------------

export function initChat() {
    chatDelivery = createChatDelivery({ app, state: () => V().state, readScope: readSendScope, restore: entry => {
        const input = $("chat-text");
        draftRevision++;
        input.value = entry.text + (input.value ? (input.tagName === "TEXTAREA" ? "\n" : " ") + input.value : "");
        if (entry.reply_to_id) setReply({ id: entry.reply_to_id, from: "#"+entry.reply_to_id, text: "" });
        updateComposerCount(); input.focus();
    } });
    chatTabs?.dispose();
    unreadEffects?.dispose();
    const uploadHost = document.createElement("div"); uploadHost.className = "chat-upload-queue"; uploadHost.hidden = true;
    $("file-preview-row").after(uploadHost);
    attachmentQueue = createChatUploadQueue({ app, currentTab: () => V().state.activeTabID, container: uploadHost });
    window.runtime.EventsOn("ft_progress", event => attachmentQueue.progress(event));
    unreadEffects = createUnreadTabEffects($("pm-tabs"));
    chatTabs = createChatTabs($("pm-tabs"), { onLayoutChange: saveTabLayout, onRefresh: () => unreadEffects?.refresh() });
    initMessageTools({ unread: unreadMessageReferences, jump: jumpMessageReference });
    initDiscussions(() => activeChannelID());
    $("chat-text").addEventListener("input", updateComposerCount);
    $("chat-text").addEventListener("keyup", updateComposerCount);
    window.addEventListener("noxa-language-changed", updateComposerCount);
    window.runtime.EventsOn("subscriptions", onSubscriptions);
    window.runtime.EventsOn("dm_history_identity_changed", onDMIdentityChanged);
    // (28) Disappearing messages: Go expires them; the view follows.
    window.runtime.EventsOn("dm_expired", onDMExpired);
    setInterval(tickDisappearing, 1000);
    const startVisible = () => { if (view.kind === "dm") void startDisappearing(view.uid); };
    window.addEventListener("focus", startVisible);
    document.addEventListener("visibilitychange", startVisible);
    window.runtime.EventsOn("tab_identity", data => {
        const identity = parseRuntimeObject(data);
        if (identity?.tab_id === V().state.activeTabID && typeof identity.identity_uid === "string") {
            V().state.myUniqueID = identity.identity_uid;
        }
    });
    const log = $("chat-log");

    applyChatPrefs();
    const stopGIFPlayback = manageChatGIFPlayback(document.body, ".msg img, .lightbox img, .msg video.msg-video, .lightbox video, .group-message-body img, .group-message-body video.msg-video");

    // Attachments, wrapped text and viewport changes can grow the conversation
    // after appendLive has scrolled. Keep following the newest message until
    // the user scrolls into history; observe rows as well as the viewport.
    let lastViewportHeight = log.clientHeight, lastContentHeight = log.scrollHeight;
    const rememberChatLayout = () => { lastViewportHeight = log.clientHeight; lastContentHeight = log.scrollHeight; };
    const followLatest = () => {
        if (atBottom) scrollToBottom();
        else scheduleVirtualWindow(); // (601) a row changed height
        rememberChatLayout();
    };
    const chatResize = new ResizeObserver(followLatest);
    chatResize.observe(log);
    const chatRows = new MutationObserver(records => {
        for (const record of records) {
            for (const node of record.removedNodes) if (node.nodeType === 1) chatResize.unobserve(node);
            for (const node of record.addedNodes) if (node.nodeType === 1) chatResize.observe(node);
        }
    });
    chatRows.observe(log, { childList: true });
    log.addEventListener("load", followLatest, true);
    log.addEventListener("loadedmetadata", followLatest, true);
    window.addEventListener("pagehide", () => { chatResize.disconnect(); chatRows.disconnect(); stopGIFPlayback(); chatTabs?.dispose(); unreadEffects?.dispose(); }, { once: true });

    // Scope selector drives the active view (channel/global/direct).
    $("chat-scope").addEventListener("change", () => {
        const scope = $("chat-scope").value;
        if (scope === "global") setView({ kind: "global" });
        else if (scope === "channel") setView({ kind: "channel" });
        else {
            // Entering direct mode from a channel starts a new selection.
            // An already-open private chat keeps its own recipient.
            selectDirectRecipient(view.kind === "dm" ? view.uid : "");
            invalidateChatViewWork();
        }
    });
    $("chat-target").addEventListener("input", () => {
        selectedDirectRecipient = null;
        invalidateChatViewWork();
    });
    $("chat-target").addEventListener("change", () => {
        const uid = directRecipientID();
        if ($("chat-scope").value === "direct" && uid) openPM(uid);
        else { selectedDirectRecipient = null; invalidateChatViewWork(); }
    });

    // (134) scroll lock + (103) scroll-up history paging.
    log.addEventListener("scroll", () => {
        // Layout can dispatch scroll before ResizeObserver. That does not mean
        // the user chose to leave the bottom of the conversation.
        if (atBottom && (log.clientHeight !== lastViewportHeight || log.scrollHeight !== lastContentHeight)) scrollToBottom();
        atBottom = log.scrollHeight - log.scrollTop - log.clientHeight < 30;
        rememberChatLayout();
        if (atBottom) {
            resetNewCount();
            markRead(activeKey());
        }
        if (log.scrollTop < 40) maybeLoadOlder();
        if (atBottom && getStore(activeKey()).detached) void maybeLoadNewer();
        scheduleVirtualWindow();
    });
    $("chat-newpill").onclick = () => {
        if (returnToPresent()) return;
        scrollToBottom();
        resetNewCount();
        atBottom = true;
    };
    window.addEventListener("beforeprint", renderVirtualForPrint);
    window.addEventListener("afterprint", restoreVirtualAfterPrint);

    // Click delegation: external links (93), reply quotes (107).
    log.addEventListener("click", (e) => {
        const link = e.target.closest(".md-link");
        if (link) {
            e.preventDefault();
            const url = link.getAttribute("data-url");
            if (url) void openExternalURL(url).catch(() => {});
            return;
        }
        const q = e.target.closest(".msg-quote");
        if (q) scrollToQuote(q);
    });
    // (94) hover preview cards.
    bindLinkCardHover(log);
    initLinkCardDismissal();

    // Header buttons.
    $("chat-pins-btn").onclick = togglePinsPanel;
    $("chat-info-btn").onclick = openDescription;
    $("chat-e2ee-btn").onclick = openE2EEDiagnostics;
    $("chat-export-btn").onclick = exportChat;
    const disappearBtn = $("chat-disappear-btn");
    if (disappearBtn) disappearBtn.onclick = () => openDMDisappearing(disappearBtn);
    $("chat-search-btn").onclick = () => $("chat-search-row").classList.contains("hidden") ? openSearch() : closeSearch();
    $("chat-search-close").onclick = closeSearch;
    $("chat-search").addEventListener("input", () => {
        cancelChatSearch();
        searchQ = $("chat-search").value.trim();
        applySearchFilter();
        if (searchQ) historySearchTimer = setTimeout(() => { historySearchTimer = null; void searchAll(); }, 450);
    });
    $("chat-search").addEventListener("keydown", (e) => {
        e.stopPropagation();
        if (e.key === "Escape") closeSearch();
        if (e.key === "Enter") { clearTimeout(historySearchTimer); void searchAll(); }
    });
    $("chat-search-server").onclick = searchAll;

    // Emoji picker (95).
    const pollButton = document.createElement("button");
    pollButton.id = "chat-poll";
    pollButton.className = "icon-btn";
    pollButton.textContent = "▥";
    pollButton.title = t("poll.create");
    pollButton.setAttribute("aria-label", t("poll.create"));
    pollButton.onclick = () => {
        if (view.kind === "dm" || (view.kind === "channel" && !V().state.myChannelID)) {
            V().toast(t("poll.channelOnly"), "warn");
            return;
        }
        createPoll(view.kind === "global" ? "global" : "channel", view.kind === "global" ? "" : String(activeChannelID()));
    };
    $("chat-emoji").before(pollButton);
    $("chat-emoji").onclick = (e) => {
        e.stopPropagation();
        toggleEmojiPanel();
    };
    document.addEventListener("click", () => {
        closeEmojiPanel();
        closeReactStrip();
    });

    // File paste + drop + picker (98/100).
    bindRichPaste($("chat-text"));
    $("chat-text").addEventListener("paste", (e) => {
        const files = clipboardFiles(e.clipboardData);
        if (!files.length) return;
        e.preventDefault();
        // (529) Screenshots become lossless WebP first; the chat must still be
        // the one the user pasted into when conversion finishes.
        const scope = captureScope(readSendScope);
        void preparePastedFiles(files).then(converted => {
            if (scopeIsCurrent(scope, readSendScope)) stageFiles(converted);
        });
    });
    const wrap = $("chat-wrap");
    let dragDepth = 0; // dragenter/leave fire per child; a counter avoids flicker
    wrap.addEventListener("dragover", (e) => e.preventDefault());
    wrap.addEventListener("dragenter", (e) => {
        e.preventDefault();
        if (++dragDepth === 1) wrap.classList.add("drop-target");
    });
    wrap.addEventListener("dragleave", () => {
        if (--dragDepth <= 0) {
            dragDepth = 0;
            wrap.classList.remove("drop-target");
        }
    });
    wrap.addEventListener("drop", (e) => {
        e.preventDefault();
        dragDepth = 0;
        wrap.classList.remove("drop-target");
        if (e.dataTransfer?.files?.length) stageFiles(e.dataTransfer.files);
    });
    $("chat-attach").onclick = () => $("chat-file").click();
    $("chat-attach").after(voiceMessageButton(() => {
        const scope = captureScope(readSendScope);
        const parent = scope.sendScope === "direct" ? 0 : replyTo?.id || 0;
        return {
            tabID: scope.tabID, channelID: scope.sendScope === "channel" ? scope.channelID : 0,
            isCurrent: () => scopeIsCurrent(scope, readSendScope),
            send: async token => {
                // The recording keeps its uploaded token across retries.
                const key = JSON.stringify(["voice", scope.tabID, scope.target, token]);
                const error = await sendChatOperation(scope.tabID, scope.sendScope, scope.target, token, parent, operationIDFor(key));
                if (!error) sendOperations.delete(key);
                return error;
            },
        };
    }));
    $("chat-file").addEventListener("change", (e) => {
        if (e.target.files?.length) stageFiles(e.target.files);
        e.target.value = ""; // picking the same file twice must re-stage it
    });

    // @nick completion (106) + typing indicator (120).
    $("chat-text").addEventListener("keydown", (e) => {
        if (e.key === "ArrowUp" || e.key === "ArrowDown") recallSent(e);
        if (e.key === "Tab") handleTabComplete(e);
        else tabCycle = null;
    });
    $("chat-text").addEventListener("input", () => {
        draftRevision++;
        $("chat-send-error").classList.add("hidden");
        noteTyping();
    });
    $("chat-text").addEventListener("blur", resetTypingOut);
    // (619) Formatting toolbar for selected text, above the composer row.
    const formatBar = mountComposerFormat($("chat-text"), id => t(`chat.format.${id}`));
    $("chat-input-row").before(formatBar);

    // Read receipts need a focused window (124).
    window.addEventListener("focus", sendPendingReads);
    document.addEventListener("visibilitychange", sendPendingReads);

    // Ctrl+F search (110), Ctrl+K quick switcher (135).
    document.addEventListener("keydown", (e) => {
        if (e.ctrlKey && !e.shiftKey && !e.altKey && e.key.toLowerCase() === "f") {
            e.preventDefault();
            openSearch();
        }
        if (e.ctrlKey && !e.shiftKey && !e.altKey && e.key.toLowerCase() === "k") {
            e.preventDefault();
            openQS();
        }
    });

    // Share helpers through the module namespace (clientinfo.js pattern).
    Object.assign(window.__noxa, {
        openPM,
        applyChatPrefs,
        chatUnread: (chID) => unread.get(chID) || null,
        refreshHeader,
        openChannelTab,
        setChannelSubscription,
        isSubscribed,
    });

    window.addEventListener("noxa-language-changed", () => {
        pollButton.title = t("poll.create");
        pollButton.setAttribute("aria-label", t("poll.create"));
        const log = $("chat-log");
        const bottomOffset = log.scrollHeight - log.scrollTop;
        const pending = newCount;
        const pillWasVisible = !$("chat-newpill").classList.contains("hidden");
        renderTabs();
        renderView(bottomOffset, { suppressMarkRead: pillWasVisible });
        requestAnimationFrame(() => {
            newCount = pending;
            if (pillWasVisible && newCount) showNewPill();
        });
    });
    renderTabs();
    renderView();
}

export { V, $, updateComposerCount, app, PAGE, view, subscriptions, store, unread, chatTabs, pmTabs, groupTabs, closedGroupTabs, GROUP_TAB, chanTabs, receipts, myReactions, atBottom, newCount, activeSend, pendingFiles, searchQ, chatViewGeneration, pinnedIDs, pendingPinChanges, typers, customEmoji, offlineBatch, reconnectAnnouncementBatches, closedDMPeers, recentlyClosedChats, tabSubscriptionChanges, DM_RESTORE_TABS, ensureCustomEmoji, emojiURL, applyCustomEmoji, setReply, flashMsg, flashing, setView, selectedDirectRecipient, selectDirectRecipient, scrollToBottom, resetNewCount, renderView, virtual, placeVirtualAt, pushMsg, appendLive, startTypingSweep, readSendScope, openSearch, closeSearch, applySearchFilter, groupMessages, markIn, reportRead };
