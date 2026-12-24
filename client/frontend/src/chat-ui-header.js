import { timerLabel } from "./dm-disappearing.js";
import { renderMarkdown } from "./markdown.js";
import { bindSharedLinks } from "./chat-ui-attachments.js";
import { closeDialog, confirmDialog, isCurrentServerDialog, mountServerDialog } from "./modal.js";
import { t } from "./i18n.js";
import { renderWorkspace } from "./workspace-ui.js";
import { V, $, updateComposerCount, view, selectedDirectRecipient, selectDirectRecipient } from "./chat-ui.js";
import { activeChannelID } from "./chat-ui-helpers.js";
import { dmTimers } from "./chat-ui-dm.js";
import { peerName, renderTabs } from "./chat-ui-views.js";
import { sendPendingReads } from "./chat-ui-live.js";

// ---------------------------------------------------------------------------
// Header: topic (111), description (112/113), export (125)
// ---------------------------------------------------------------------------

export function refreshHeader() {
    renderTabs();
    updateHeader();
    void sendPendingReads();
}

// fmtSlowMode renders a slow-mode interval the way a person reads it.
function fmtSlowMode(sec) {
    if (sec % 3600 === 0) return sec / 3600 + "h";
    if (sec % 60 === 0) return sec / 60 + "m";
    return sec + "s";
}

function updateHeader() {
    updateComposerCount();
    const st = V().state;
    const filesOpen = $("files-pane")?.hidden === false;
    let title = st.myChannelID === 0 && st.channels.some(ch => ch.SystemKind === "home") ? "Lobby" : "Chat", topic = "";
    let showChanBtns = false;
    let slow = 0;
    if (filesOpen) {
        const channel = st.channels.find((c) => c.ChannelID === st.myChannelID);
        title = channel?.Name || "Files";
        topic = channel?.Topic || "";
    } else if (view.kind === "global") {
        title = t("chat.globalTitle");
    } else if (view.kind === "dm") {
        title = "DM — " + peerName(view.uid);
        if (selectedDirectRecipient?.uid === view.uid && $("chat-target").value === selectedDirectRecipient.label) selectDirectRecipient(view.uid);
    } else {
        const ch = st.channels.find((c) => c.ChannelID === activeChannelID());
        if (ch) {
            title = ch.Name;
            topic = ch.Topic || "";
            slow = ch.SlowModeSeconds || 0;
            showChanBtns = true;
        }
    }
    $("chat-head-title").textContent = title;
    // (28) Disappearing messages: button in DMs, badge while a timer is on.
    const disappearBtn = $("chat-disappear-btn");
    if (disappearBtn) disappearBtn.classList.toggle("hidden", view.kind !== "dm" || filesOpen);
    const timer = view.kind === "dm" && !filesOpen ? dmTimers.get(view.uid) || 0 : 0;
    if (timer > 0) {
        const badge = document.createElement("span");
        badge.className = "disappear-indicator";
        badge.textContent = "⏱ " + timerLabel(timer);
        badge.title = t("disappear.active", { timer: timerLabel(timer) });
        $("chat-head-title").append(badge);
    }
    const recordingChannel = filesOpen ? st.myChannelID : ["channel", "chan"].includes(view.kind) ? activeChannelID() : 0;
    if (st.channels.some(channel => channel.ChannelID === recordingChannel && channel.Recording)) {
        const badge = document.createElement("span");
        badge.className = "recording-indicator";
        badge.textContent = t("runtime.recordingActive");
        $("chat-head-title").append(badge);
    }
    $("chat-search-btn").classList.toggle("hidden", filesOpen);
    $("chat-head-actions").querySelector(".channel-actions").hidden = filesOpen;
    const directView = view.kind === "dm" && $("center")?.classList.contains("dm-view-active");
    $("chat-text").placeholder = view.kind === "channel" || view.kind === "chan" ? t("workspace.compose", { name: title }) : directView ? t("dm.composer", { name: peerName(view.uid) }) : view.kind === "dm" ? t("workspace.compose", { name: peerName(view.uid) }) : t("workspace.composeAll");
    const topicEl = $("chat-topic");
    topicEl.textContent = topic;
    topicEl.title = topic; // (111) tooltip carries the full topic
    topicEl.classList.toggle("hidden", !topic);
    // (114) slow mode is enforced by the server and rejects the send, so a user
    // who cannot see the limit only ever learns about it from a failure.
    const slowEl = $("chat-slowmode");
    slowEl.textContent = slow > 0 ? "🐢 " + fmtSlowMode(slow) : "";
    slowEl.title = slow > 0
        ? t("chat.slowModeHelp", { interval: fmtSlowMode(slow) })
        : "";
    slowEl.classList.toggle("hidden", slow <= 0);
    $("chat-pins-btn").classList.toggle("hidden", view.kind === "dm");
    $("chat-info-btn").classList.toggle("hidden", !showChanBtns);
    renderWorkspace();
}

function openDescription() {
    const st = V().state;
    const ch = st.channels.find((c) => c.ChannelID === activeChannelID());
    const overlay = document.createElement("div");
    overlay.className = "dlg-overlay";
    const dlg = document.createElement("div");
    dlg.className = "dlg dlg-wide chan-desc";
    const h = document.createElement("h3");
    h.textContent = ch ? "# " + ch.Name : t("chat.channelLabel");
    dlg.appendChild(h);
    const body = document.createElement("div");
    body.className = "chan-desc-body";
    if (ch && ch.Description) {
        body.innerHTML = renderMarkdown(ch.Description); // escaped inside (112/113)
        bindSharedLinks(body);
    } else {
        body.classList.add("set-hint");
        body.textContent = t("chat.noDescription");
    }
    dlg.appendChild(body);
    // (91-135) one source for the encryption story, so the client and the
    // README cannot drift apart on what the shield actually promises.
    const encH = document.createElement("h4");
    encH.textContent = t("chat.encryptionTitle");
    dlg.appendChild(encH);
    const enc = document.createElement("div");
    enc.className = "set-hint";
    enc.textContent = t("chat.encryptionHelp");
    dlg.appendChild(enc);
    const btns = document.createElement("div");
    btns.className = "dlg-buttons";
    const ok = document.createElement("button");
    ok.className = "dlg-ok";
    ok.textContent = t("chat.close");
    ok.onclick = () => overlay.remove();
    btns.appendChild(ok);
    dlg.appendChild(btns);
    overlay.appendChild(dlg);
    overlay.onclick = (e) => {
        if (e.target === overlay) overlay.remove();
    };
    mountServerDialog(overlay);
}

// exportProgressDialog reports how far a running export got. Paging a whole
// scope takes long enough that a silent window looks hung, and the header
// button is too small to carry a running count (125).
function exportProgressDialog() {
    const overlay = document.createElement("div");
    overlay.className = "dlg-overlay";
    const dlg = document.createElement("div");
    dlg.className = "dlg";
    const h = document.createElement("h3");
    h.textContent = t("chat.exportProgressTitle");
    const p = document.createElement("div");
    p.className = "set-hint";
    p.textContent = t("chat.decrypting");
    dlg.appendChild(h);
    dlg.appendChild(p);
    overlay.appendChild(dlg);
    let cleanup = null;
    mountServerDialog(overlay, { onClose: () => cleanup?.() });
    return {
        update: (n) => { p.textContent = t("chat.decryptedCount", { count: n }); },
        close: () => closeDialog(overlay),
        setCleanup: (fn) => { cleanup = fn; },
    };
}

// askExportPassphrase resolves to a passphrase (encrypted export), "" (plain
// export, explicitly confirmed) or null (cancelled).
function askExportPassphrase() {
    return new Promise((resolve) => {
        let result = null;
        let settled = false;
        let confirmingPlainExport = false;
        const overlay = document.createElement("div");
        overlay.className = "dlg-overlay";
        const dlg = document.createElement("div");
        dlg.className = "dlg";
        const h = document.createElement("h3");
        h.textContent = t("chat.exportTitle");
        dlg.appendChild(h);
        const warn = document.createElement("div");
        warn.className = "set-hint warn";
        warn.textContent = t("chat.exportWarning");

        dlg.appendChild(warn);
        const inp = document.createElement("input");
        inp.type = "password";
        inp.placeholder = t("chat.passphraseHint");
        dlg.appendChild(inp);
        const btns = document.createElement("div");
        btns.className = "dlg-buttons";
        const done = (value) => {
            result = value;
            closeDialog(overlay, value === null ? "cancel" : "close");
        };
        const cancel = document.createElement("button");
        cancel.textContent = t("chat.cancel");
        cancel.onclick = () => done(null);
        const ok = document.createElement("button");
        ok.className = "dlg-ok";
        ok.textContent = t("chat.export");
        ok.onclick = async () => {
            const p = inp.value;
            if (p === "") {
                if (confirmingPlainExport) return;
                confirmingPlainExport = true;
                const confirmed = await confirmDialog({
                    title: t("chat.exportPlainTitle"),
                    message: t("chat.exportPlainHelp"),
                    confirmLabel: t("chat.exportPlainConfirm"),
                    danger: true,
                    serverScoped: true,
                });
                confirmingPlainExport = false;
                if (!confirmed || !isCurrentServerDialog(overlay)) return;
            }
            done(p);
        };
        btns.appendChild(cancel);
        btns.appendChild(ok);
        dlg.appendChild(btns);
        overlay.appendChild(dlg);
        overlay.onclick = (e) => { if (e.target === overlay) done(null); };
        mountServerDialog(overlay, {
            initialFocus: inp,
            onCancel: () => { result = null; },
            onClose: () => {
                if (settled) return;
                settled = true;
                resolve(result);
            },
        });
    });
}

export { fmtSlowMode, updateHeader, openDescription, exportProgressDialog, askExportPassphrase };
