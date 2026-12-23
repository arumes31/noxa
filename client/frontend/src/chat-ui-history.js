import { captureScope } from "./scoped-actions.js";
import { t } from "./i18n.js";
import { V, $, app, PAGE, view, store, receipts, flashMsg, resetNewCount, renderView } from "./chat-ui.js";
import { getStore, activeKey, readChatServerScope, chatServerIsCurrent, normalize, attribute } from "./chat-ui-helpers.js";
import { ensurePins } from "./chat-ui-render.js";

// ---------------------------------------------------------------------------
// History scrollback (103)
// ---------------------------------------------------------------------------

// A caller that needs the first page (a jump) can await a load in flight.
function ensureHistory(key) {
    const st = getStore(key);
    if (st.loaded || !key.startsWith("ch:")) return Promise.resolve();
    if (st.loading) return st.firstLoad || Promise.resolve();
    st.loading = true;
    ensurePins(key); // (109) pin state for the 📌 toggle, alongside the first page
    st.firstLoad = (async () => {
        try {
            await loadPage(key, 0);
            st.loaded = true;
        } catch {
            // History unavailable (old server / no permission) — live chat works.
            st.loaded = true;
            st.end = true;
        } finally {
            st.loading = false;
            st.firstLoad = null;
        }
    })();
    return st.firstLoad;
}

async function loadPage(key, beforeID) {
    const scope = captureScope(readChatServerScope);
    const st = getStore(key);
    const epoch = st.epoch || 0;
    const before = new Map(st.msgs.map(message => [message, {
        version: message.version, deleted: message.deleted, reactionRevision: message.reactionRevision,
    }]));
    const chID = Number(key.slice(3));
    const resp = await app().ChatHistoryForTab(scope.tabID, chID, beforeID, PAGE);
    if (!chatServerIsCurrent(scope) || store.get(key) !== st || (st.epoch || 0) !== epoch) return 0;
    const page = (resp.messages || []).map((x) => attribute(normalize(x, chID))).reverse(); // newest-first → oldest-first
    if (beforeID === 0) {
        // Only changes received during this request outrank its snapshot.
        // Keep the loaded range contiguous so older-page cursors cannot skip
        // a gap left by an old cached message from an unsubscribed channel.
        const firstID = page[0]?.id || 0;
        const contentChanged = m => !before.has(m) || before.get(m).version !== m.version || before.get(m).deleted !== m.deleted;
        const reactionsChanged = m => !before.has(m) || before.get(m).reactionRevision !== m.reactionRevision;
        const currentByID = new Map(st.msgs.map(m => [m.id, m]));
        const historyIDs = new Set(page.map(m => m.id));
        const concurrent = st.msgs.filter(m => !historyIDs.has(m.id) && (!firstID || m.id >= firstID) && (contentChanged(m) || reactionsChanged(m)));
        const merged = page.map(history => {
            const live = currentByID.get(history.id);
            if (!live) return history;
            const body = contentChanged(live) && !history.deleted && (live.deleted || live.version >= history.version) ? live : history;
            const reactions = reactionsChanged(live) ? live : history;
            return { ...body, reactions: reactions.reactions, reactionRevision: reactions.reactionRevision, renderKey: live.renderKey };
        });
        st.msgs = merged.concat(concurrent)
            .sort((a, b) => a.id && b.id ? a.id - b.id : a.ts - b.ts);
        st.truncated = !!resp.truncated;
    } else {
        st.msgs = page.concat(st.msgs);
        boundHistory(st, false);
        // (103) a gap anywhere in the loaded window is still a gap in it, so
        // one truncated page keeps the notice up until the scope is reloaded.
        st.truncated = st.truncated || !!resp.truncated;
    }
    st.end = page.length < PAGE;
    return page.length;
}

// (611/635) jumpToMessage scrolls to a message, first paging older history
// into the loaded window when the message is not there yet. Paging keeps the
// window contiguous with the newest message, which live updates rely on, so
// the search is bounded to MAX_JUMP_PAGES pages.
const MAX_JUMP_PAGES = 20;
// (601) A jump further back than the loaded messages asks the server for a
// window around the target. The window is detached from the present: live
// messages wait in a bounded buffer while it pages forward (ChatHistoryAfter)
// or until "Jump to present" reloads the newest page.
const AROUND_WINDOW = 100;
const DETACHED_BUFFER = 500;
// READING_CEILING bounds scrollback kept while reading, as a multiple of the cap.
const READING_CEILING = 10;
const readingCeiling = () => Math.max(V().state.settings?.chat_max_lines || 200, PAGE) * READING_CEILING;

// boundHistory keeps a paged channel store under the reading ceiling by
// dropping the end away from the user. Dropping the newest rows detaches the
// window; forward paging (ChatHistoryAfter) fetches them again.
function boundHistory(st, keepNewest) {
    const excess = st.msgs.length - readingCeiling();
    if (excess <= 0) return;
    const dropped = keepNewest ? st.msgs.splice(0, excess) : st.msgs.splice(-excess);
    for (const m of dropped) if (m.clientMsgID) receipts.delete(m.clientMsgID);
    if (keepNewest) { st.end = false; return; }
    if (!st.detached) Object.assign(st, { detached: true, pendingLive: [], pendingOverflow: false });
}

async function loadAroundWindow(key, st, id, scope, current) {
    if (typeof app().ChatHistoryAroundForTab !== "function") return false;
    const chID = Number(key.slice(3));
    const resp = await app().ChatHistoryAroundForTab(scope.tabID, chID, id, AROUND_WINDOW);
    if (!current()) return false;
    // Older servers answer with the latest page and no echo.
    if (Number(resp?.around_id) !== id) return false;
    const page = (resp.messages || []).map((x) => attribute(normalize(x, chID))).reverse();
    if (!page.length) return false;
    const known = new Set(st.msgs.map(m => m.id));
    const oldest = st.msgs.find(m => m.id)?.id || 0;
    if (oldest && page[page.length - 1].id >= oldest) {
        // The window reaches the loaded messages: one contiguous list.
        st.msgs = page.filter(m => !known.has(m.id)).concat(st.msgs).sort((a, b) => a.id && b.id ? a.id - b.id : a.ts - b.ts);
    } else {
        st.msgs = page;
        st.detached = true;
        st.pendingLive = [];
        st.pendingOverflow = false;
    }
    st.end = false;
    st.truncated = st.truncated || !!resp.truncated;
    return true;
}

// dropDetached resets a store showing a detached window so the next render
// loads the newest page. The epoch makes requests still in flight for the
// old window stale.
function dropDetached(st) {
    Object.assign(st, { msgs: [], loaded: false, loading: false, end: false, truncated: false, detached: false, pendingLive: [], pendingOverflow: false, epoch: (st.epoch || 0) + 1 });
}

// returnToPresent drops a detached window and reloads the newest page.
function returnToPresent(key = activeKey()) {
    const st = getStore(key);
    if (!st.detached) {
        // A jump still loading would detach the log after a send: cancel it.
        if (st.jumpPending) Object.assign(st, { jumpPending: false, loading: false, epoch: (st.epoch || 0) + 1 });
        return false;
    }
    dropDetached(st);
    resetNewCount();
    if (activeKey() === key) renderView();
    return true;
}

// wanted lets a caller withdraw the jump (a newer destination) while it loads.
async function jumpToMessage(id, unavailableKey = "chat.messageUnavailable", wanted = () => true) {
    // An empty key reports failure to the caller only (it has a fallback).
    const unavailable = () => { if (unavailableKey) V().toast(t(unavailableKey), "info", "alert"); return false; };
    if (flashMsg(id)) return true;
    if (view.kind === "dm" || !(id > 0)) return unavailable();
    const key = activeKey();
    const st = getStore(key);
    const oldestID = () => st.msgs.find(m => m.id)?.id || 0;
    // Inside the loaded range but not rendered (deleted or filtered), or no
    // older history to search.
    if (!st.loaded || st.loading || st.end || !oldestID() || id >= oldestID()) return unavailable();
    const scope = captureScope(readChatServerScope);
    const epoch = st.epoch || 0;
    const stillHere = () => wanted() && chatServerIsCurrent(scope) && activeKey() === key && store.get(key) === st && (st.epoch || 0) === epoch;
    st.loading = true;
    V().toast(t("chat.jumpLoading"), "info", "alert", { announce: false, record: false });
    let windowed = false;
    st.jumpPending = true;
    try {
        windowed = await loadAroundWindow(key, st, id, scope, stillHere);
    } catch {
        // Fall back to paging below.
    } finally {
        if ((st.epoch || 0) === epoch) st.jumpPending = false;
    }
    // A jump overtaken by "Jump to present" or a view change does nothing.
    if (!stillHere()) {
        if ((st.epoch || 0) === epoch) st.loading = false;
        return false;
    }
    if (windowed) {
        st.loading = false;
        renderView();
        return flashMsg(id) || unavailable();
    }
    try {
        for (let page = 0; page < MAX_JUMP_PAGES && !st.end; page++) {
            const loaded = await loadPage(key, oldestID());
            if (!stillHere() || !loaded || oldestID() <= id) break;
        }
    } catch {
        // Keep what loaded; the result below reports whether it was enough.
    } finally {
        st.loading = false;
    }
    if (!stillHere()) return false;
    renderView();
    return flashMsg(id) || unavailable();
}

async function maybeLoadOlder() {
    if (view.kind === "dm") return;
    const scope = captureScope(readChatServerScope);
    const key = activeKey();
    const st = getStore(key);
    if (st.loading || st.end || !st.loaded || !st.msgs.length) return;
    const epoch = st.epoch || 0;
    st.loading = true;
    const log = $("chat-log");
    const spinner = document.createElement("div");
    spinner.className = "chat-spinner";
    spinner.textContent = t("chat.loadingOlder");
    log.insertBefore(spinner, log.firstChild);
    const prevH = log.scrollHeight;
    try {
        await loadPage(key, st.msgs[0].id);
    } catch { /* keep what we have */ }
    if ((st.epoch || 0) === epoch) st.loading = false;
    if (!chatServerIsCurrent(scope) || activeKey() !== key || store.get(key) !== st || (st.epoch || 0) !== epoch) return;
    // Anchor the viewport: content was prepended, so the old scrollHeight
    // as "distance from the new bottom" lands back on the same message.
    renderView(prevH);
}

export { ensureHistory, DETACHED_BUFFER, READING_CEILING, readingCeiling, boundHistory, dropDetached, returnToPresent, jumpToMessage, maybeLoadOlder };
