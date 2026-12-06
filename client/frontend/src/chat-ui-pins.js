import { encryptionBadge } from "./message-encryption.js";
import { captureScope } from "./scoped-actions.js";
import { t } from "./i18n.js";
import { V, $, app, view, pinnedIDs } from "./chat-ui.js";
import { activeChannelID, readExportScope, exportScopeIsCurrent, normalize } from "./chat-ui-helpers.js";
import { encryptionBadgeElement, runChatMutation } from "./chat-ui-render.js";
import { jumpToMessage } from "./chat-ui-history.js";

let pinsPanel = null; // open pins panel element (109)
let pinsRequest = 0;

// ---------------------------------------------------------------------------
// Pins panel (109)
// ---------------------------------------------------------------------------

function closePinsPanel() {
    if (pinsPanel) {
        pinsPanel.remove();
        pinsPanel = null;
    }
}

async function togglePinsPanel() {
    if (pinsPanel) {
        closePinsPanel();
        return;
    }
    if (view.kind === "dm") return;
    pinsPanel = document.createElement("div");
    pinsPanel.className = "chat-pop pins-panel";
    // (611) a side drawer over the chat, named for assistive technology
    pinsPanel.setAttribute("role", "complementary");
    pinsPanel.setAttribute("aria-label", t("chat.pinnedTitle"));
    $("chat-wrap").appendChild(pinsPanel);
    await loadPinsPanel();
}

async function loadPinsPanel() {
    if (!pinsPanel) return;
    const panel = pinsPanel;
    const request = ++pinsRequest;
    const scope = captureScope(readExportScope);
    const current = () => pinsPanel === panel && pinsRequest === request && exportScopeIsCurrent(scope);
    if (view.kind === "channel" && !V().state.myChannelID) {
        V().toast(t("chat.joinPins"), "info", "alert");
        closePinsPanel();
        return;
    }
    const chID = view.kind === "global" ? 0 : (activeChannelID() || 0);
    pinsPanel.innerHTML = "";
    const head = document.createElement("div");
    head.className = "chat-pop-head";
    head.textContent = t("chat.pinnedTitle");
    const x = document.createElement("button");
    x.textContent = "✕";
    x.title = t("chat.closePins");
    x.setAttribute("aria-label", t("chat.closePins"));
    x.onclick = () => { if (current()) closePinsPanel(); };
    head.appendChild(x);
    pinsPanel.appendChild(head);
    let pins = [];
    try {
        // Pins decrypt through the same Go path as history, and the response
        // carries the generations it references, so bodies arrive plaintext
        // and the panel needs no extra round trip (109).
        const resp = await app().ChatPinsForTab(scope.tabID, chID);
        if (!current()) return;
        pins = resp.pins || [];
        // An authoritative refresh supersedes any still-pending preload.
        pinnedIDs.set("ch:" + chID, new Set(pins.map(p => Number(p.message_id))));
    } catch (e) {
        if (!current()) return;
        const err = document.createElement("div");
        err.className = "set-hint warn";
        err.textContent = t("chat.pinsFailed", { error: String(e) });
        pinsPanel.appendChild(err);
        return;
    }
    if (pins.length === 0) {
        const hint = document.createElement("div");
        hint.className = "set-hint";
        hint.textContent = t("chat.noPins");
        pinsPanel.appendChild(hint);
        return;
    }
    for (const p of pins) {
        const row = document.createElement("div");
        row.className = "pin-row";
        const body = document.createElement("span");
        body.className = "pin-body";
        const msg = p.message || {};
        const pinBadge = encryptionBadge(normalize(msg, chID));
        const shown = pinBadge.bodyKey ? t(pinBadge.bodyKey) : (msg.body || "").slice(0, 120);
        body.textContent = `${msg.from_nickname || "?"}: ${msg.deleted ? t("runtime.deleted") : shown}`;
        const pinLock = encryptionBadgeElement(pinBadge);
        if (pinLock) body.appendChild(pinLock);
        row.appendChild(body);
        const jump = document.createElement("button");
        jump.textContent = "↩";
        jump.title = t("chat.messageJump");
        jump.onclick = () => {
            if (!current()) return;
            void jumpToMessage(p.message_id);
        };
        row.appendChild(jump);
        const unpin = document.createElement("button");
        unpin.textContent = "✕";
        unpin.title = t("chat.unpin");
        unpin.onclick = async () => {
            if (!current() || unpin.disabled) return;
            unpin.disabled = true;
            await runChatMutation(scope, () => app().ChatPinMessageForTab(scope.tabID, chID, p.message_id, false), t("chat.unpin"), current);
            if (current()) await loadPinsPanel();
        };
        row.appendChild(unpin);
        pinsPanel.appendChild(row);
    }
}

export { pinsPanel, closePinsPanel, togglePinsPanel, loadPinsPanel };
