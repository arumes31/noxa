import { buildPrefix, computeWindow, createHeightCache } from "./virtual-log.js";
import { isPrivateGroupActive } from "./conversations.js";
import { t } from "./i18n.js";
import { V, $, atBottom, searchQ, scrollToBottom, virtual, placeVirtualAt, closeSearch, groupMessages, markIn } from "./chat-ui.js";
import { getStore, activeKey, persistSettings } from "./chat-ui-helpers.js";
import { logItems, renderItem } from "./chat-ui-views.js";

const rowHeights = createHeightCache();
let virtualFrame = 0;

function setVirtualRows(rows) {
    const v = virtual;
    v.visible = rows;
    v.keys = rows.map(row => row.key);
    v.index = new Map(v.keys.map((key, i) => [key, i]));
    v.prefix = buildPrefix(v.keys, rowHeights);
    v.start = v.end = 0;
}

function contentTop(log, el) {
    return el.getBoundingClientRect().top - log.getBoundingClientRect().top + log.scrollTop;
}

// measureVirtualRows caches the height of every rendered row: the distance to
// the next row (or spacer), so margins and inserted day separators count.
function measureVirtualRows() {
    const v = virtual;
    let changed = false;
    // A log without layout (hidden view) measures every row as 0 px.
    if (!$("chat-log").clientHeight) return false;
    let row = v.top.nextElementSibling;
    // The first row of a window that starts mid-list has no predecessor to
    // group with (groupMessages), so it is taller than in place: skip it.
    if (v.start > 0) {
        row = row?.nextElementSibling;
        while (row && row !== v.bottom && !row.dataset.scrollKey) row = row.nextElementSibling;
    }
    while (row && row !== v.bottom) {
        let next = row.nextElementSibling;
        while (next && next !== v.bottom && !next.dataset.scrollKey) next = next.nextElementSibling;
        const key = row.dataset.scrollKey;
        const height = next ? next.getBoundingClientRect().top - row.getBoundingClientRect().top : 0;
        if (key && height > 0) changed = rowHeights.set(key, height) || changed;
        row = next;
    }
    if (changed) v.prefix = buildPrefix(v.keys, rowHeights);
    return changed;
}

// firstVisibleRow is the first rendered row inside the viewport, or null
// when the user scrolled past the rendered rows into spacer space (then the
// scroll position, not a row, says where they are).
function firstVisibleRow(log) {
    const box = log.getBoundingClientRect();
    for (let row = virtual.top.nextElementSibling; row && row !== virtual.bottom; row = row.nextElementSibling) {
        if (!row.dataset.scrollKey) continue;
        const rect = row.getBoundingClientRect();
        if (rect.bottom > box.top) return rect.top < box.bottom ? { key: row.dataset.scrollKey, offset: rect.top - box.top } : null;
    }
    return null;
}

// renderVirtualWindow renders the rows for the current scroll position. The
// first visible row keeps its place on screen across the swap, and a log
// scrolled to the newest message stays there.
function renderVirtualWindow({ force = false, target = null } = {}) {
    const v = virtual;
    const log = $("chat-log");
    // While printing, every row stays rendered (renderVirtualForPrint).
    if (!v || v.printing || !v.top.isConnected || v.key !== activeKey()) return;
    measureVirtualRows();
    // target ({ key, offset }) is a row that must end up rendered at that
    // offset (a jump). Otherwise the first visible row keeps its place.
    const anchor = target || firstVisibleRow(log);
    // Rendering measures the new rows, which corrects the offsets the window
    // was chosen from; a second pass renders the rows those offsets name.
    for (let pass = 0; pass < 4; pass++) {
        const listTop = contentTop(log, v.top);
        // At the bottom the window ends at the last row, whatever a stale
        // scrollTop from a taller estimate says.
        // A visible anchor keeps its place in the corrected offsets: when a
        // measurement changes the estimate for rows above it, the DOM scroll
        // position is stale until the spacers are rewritten.
        const anchorIndex = anchor ? v.index.get(anchor.key) : undefined;
        const scrollTop = atBottom ? Math.max(0, v.prefix[v.keys.length] - log.clientHeight)
            : anchorIndex !== undefined ? Math.max(0, v.prefix[anchorIndex] - anchor.offset)
                : log.scrollTop - listTop;
        const win = computeWindow({ prefix: v.prefix, scrollTop, viewport: log.clientHeight });
        if (!force && win.start === v.start && win.end === v.end) {
            // Spacers above the viewport can change height (new estimate):
            // keep the anchor row, or the bottom, where it was.
            setSpacers(win.before, win.after);
            if (atBottom && v.end === v.keys.length) log.scrollTop = log.scrollHeight;
            else if (anchor) {
                const row = log.querySelector(`[data-scroll-key="${CSS.escape(anchor.key)}"]`);
                if (row) log.scrollTop += row.getBoundingClientRect().top - log.getBoundingClientRect().top - anchor.offset;
            }
            return;
        }
        // A moving window keeps the rows it already shows: rebuilding them
        // would restart their previews and change their heights again. A
        // forced render (new row list, search) rebuilds everything.
        const keep = new Map();
        if (!force) {
            for (let row = v.top.nextElementSibling; row && row !== v.bottom; row = row.nextElementSibling) {
                // Rows refreshed in place (edits, reactions) lost the flag.
                if (row.dataset.scrollKey) keep.set(row.dataset.scrollKey, row);
            }
        }
        force = false;
        while (v.top.nextSibling && v.top.nextSibling !== v.bottom) v.top.nextSibling.remove();
        const fragment = document.createDocumentFragment();
        for (let k = win.start; k < win.end; k++) {
            const el = keep.get(v.visible[k].key) || renderItem(v.visible[k]);
            el.dataset.virtualRow = "true";
            fragment.appendChild(el);
        }
        v.top.after(fragment);
        v.start = win.start;
        v.end = win.end;
        setSpacers(win.before, win.after);
        groupMessages(log); // grouping changes row heights: measure after it
        const q = searchQ.toLowerCase();
        if (q) for (const body of log.querySelectorAll("[data-virtual-row] .msg-text")) if (!body.querySelector("mark")) markIn(body, q);
        if (measureVirtualRows()) setSpacers(v.prefix[v.start], v.prefix[v.keys.length] - v.prefix[v.end]);
        if (atBottom && v.end === v.keys.length) log.scrollTop = log.scrollHeight;
        else if (anchor) {
            const row = log.querySelector(`[data-scroll-key="${CSS.escape(anchor.key)}"]`);
            if (row) log.scrollTop += row.getBoundingClientRect().top - log.getBoundingClientRect().top - anchor.offset;
            // Measuring the new rows changes the estimate for every unmeasured
            // row above, which can move a jump target out of the window it
            // was rendered for: place it again from the corrected offsets and
            // let the next pass render around it.
            else if (target && v.index.has(target.key)) log.scrollTop = contentTop(log, v.top) + v.prefix[v.index.get(target.key)] - target.offset;
        }
    }
}

// setSpacers writes spacer heights only when they change, so an unchanged
// window does not trigger resize observers.
function setSpacers(before, after) {
    const top = Math.round(before) + "px", bottom = Math.round(after) + "px";
    if (virtual.top.style.height !== top) virtual.top.style.height = top;
    if (virtual.bottom.style.height !== bottom) virtual.bottom.style.height = bottom;
}

function scheduleVirtualWindow() {
    if (!virtual || virtualFrame) return;
    virtualFrame = requestAnimationFrame(() => {
        virtualFrame = 0;
        renderVirtualWindow();
    });
}

function virtualRevealMessage(id) {
    const v = virtual;
    if (!v) return false;
    const item = v.items.find(entry => entry.m?.id === Number(id));
    if (!item) return false;
    if (!v.index.has(item.key) && searchQ) closeSearch();
    return placeVirtualAt(item.key, $("chat-log").clientHeight / 3);
}

function virtualSearchText(item) {
    const m = item.m;
    // Attachments match by display name only, as their rendered chip does;
    // the sealed storage reference and key never take part.
    const text = String(m.text || "").replace(/\[file:[^\]#]*#[^\]#]*#(?:[^\]#]*#)?([^\]]*)\]/g, " $1 ");
    return ((m.from || "") + " " + text).toLowerCase();
}

// refreshVirtualRows rebuilds the row list of a virtual log from its store
// (live append, edit or delete) and re-applies an active search. Rows that
// stay in the window are reused.
function refreshVirtualRows() {
    const v = virtual;
    if (!v || !v.top.isConnected || v.key !== activeKey()) return false;
    v.items = logItems(getStore(v.key).msgs, lastReadFor(v.key));
    const q = searchQ.toLowerCase();
    setVirtualRows(q ? v.items.filter(item => !item.divider && virtualSearchText(item).includes(q)) : v.items);
    const total = v.items.filter(item => !item.divider).length;
    if (q) $("chat-search-count").textContent = t("polish.matches", { count: v.visible.length, total });
    return true;
}

// While printing, every row of a virtual log is rendered (newest
// PRINT_MAX_ROWS), then the window is restored.
const PRINT_MAX_ROWS = 5000;
function renderVirtualForPrint() {
    const v = virtual;
    if (!v || v.printing) return;
    v.printing = { bottom: atBottom, anchor: atBottom ? null : firstVisibleRow($("chat-log")) };
    while (v.top.nextSibling && v.top.nextSibling !== v.bottom) v.top.nextSibling.remove();
    const fragment = document.createDocumentFragment();
    for (const item of v.visible.slice(-PRINT_MAX_ROWS)) {
        const el = renderItem(item);
        el.dataset.virtualRow = "true";
        fragment.appendChild(el);
    }
    v.top.after(fragment);
    v.top.style.height = v.bottom.style.height = "0px";
    v.start = v.end = -1;
}

function restoreVirtualAfterPrint() {
    const v = virtual;
    if (!v?.printing) return;
    const { bottom, anchor } = v.printing;
    v.printing = null;
    while (v.top.nextSibling && v.top.nextSibling !== v.bottom) v.top.nextSibling.remove();
    setSpacers(v.prefix[v.keys.length], 0);
    if (!bottom && anchor && placeVirtualAt(anchor.key, anchor.offset)) return;
    scrollToBottom();
}


function lastReadFor(key) {
    if (!key.startsWith("ch:")) return null;
    const lr = V().state.settings?.last_read_channels;
    if (!lr) return null;
    const v = lr[key.slice(3)];
    return v ? Number(v) : null;
}

function markRead(key) {
    if (isPrivateGroupActive()) return;
    if (!key.startsWith("ch:")) return;
    const st = getStore(key);
    if (st.detached) return; // (601) the newest messages are not loaded
    const newest = st.msgs.length ? st.msgs[st.msgs.length - 1].id : 0;
    if (!newest) return;
    const s = V().state.settings;
    if (!s) return;
    s.last_read_channels = s.last_read_channels || {};
    if ((s.last_read_channels[key.slice(3)] || 0) >= newest) return;
    s.last_read_channels[key.slice(3)] = newest;
    persistSettings();
}

export { rowHeights, setVirtualRows, contentTop, renderVirtualWindow, scheduleVirtualWindow, virtualRevealMessage, virtualSearchText, refreshVirtualRows, renderVirtualForPrint, restoreVirtualAfterPrint, lastReadFor, markRead };
