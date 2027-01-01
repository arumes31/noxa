// dm.js — Direct message (05): end-to-end encrypted conversation with
// attachments, voice messages, typing, receipts and the header tools.
// Bodies render as rich text; attachments upload to the server-wide scope
// (as the desktop does for direct messages).
import { app, queueMessage, secureMessagingStatus, startCall } from "../app.js";
import { callLog, callsWith } from "../core/call-log.js";
import { isMuted, setMuted } from "../core/conversation-prefs.js";
import { Trust, joinUnreadable } from "../core/direct.js";
import { uploadAttachment } from "../core/files.js";
import { remove as removeQueued } from "../core/outbox.js";
import { t } from "../i18n.js";
import { avatar, clock, h, sheet, toast } from "./dom.js";
import { icon } from "./icons.js";
import { richBody, watchCustomEmoji } from "./rich-text.js";
import { header } from "./common.js";
import { presenceSub } from "./presence-ui.js";
import { menu, receiptTicks, retryProps, sendState, typingText } from "./conversation-tools.js";
import { deleteLocalHistory, pairSafety, showCalls, showSafetyNumber } from "./dm-tools.js";
import { voiceNoteButton } from "./voice-note.js";
import { announcementBanner } from "./announcement.js";
import { attachControls, emojiButton } from "./composer-extras.js";
import { actionSheet, bindMessageTaps, canShare, copyText, excerpt, saveMessage, shareText } from "./chat-actions.js";
import { aboutEncryption, confirmIdentityChange, encryptionBadge, secureBanner, lineCache, relativeTicker, timeNode, watchDisplaySettings, withDays } from "./message-view.js";
import { dmEntry } from "../core/search.js";
import { chatSearch } from "./chat-search.js";
import { DISAPPEAR_OPTIONS, durationLabel } from "../core/disappearing.js";
import { bindRichPaste } from "../core/rich-paste.js";

export function renderDM(root, peer) {
    const session = app.session;
    const dm = app.dm;
    const tag = `dm:${peer}`;
    const nickname = () => dm.conversations.get(peer)?.nickname || session.clients().find(c => c.unique_id === peer)?.nickname || t("dm.someone");
    const name = nickname();
    const log = h("div", { class: "chat-log", role: "log", "aria-live": "polite", "aria-label": name });
    const banner = secureBanner(secureMessagingStatus());
    const notice = h("div");
    const deviceNotice = h("div");
    const typing = h("div", { class: "typing", role: "status" });
    const input = h("textarea", { rows: "1", "aria-label": t("dm.placeholder", { name }), placeholder: t("dm.placeholder", { name }), enterkeyhint: "send" });
    bindRichPaste(input); // formatted paste keeps its formatting as markdown
    const sendButton = h("button", { class: "send", type: "submit", "aria-label": t("chat.send") }, icon("send"));
    // The attach sheet (file, photo, camera) of composer-extras.js; DM files live
    // in the server-wide scope (channel 0), as on the desktop.
    const { button: attachButton, picker } = attachControls(async file => {
        try {
            const token = await uploadAttachment(session.conn, 0, file);
            const caption = input.value.trim();
            input.value = "";
            await sendText(caption ? `${caption} ${token}` : token);
        } catch (error) {
            toast(t("file.uploadFailed", { error: error.code ? t(`dm.error.${error.code}`) : error.message }), "warn");
            if (error.code) checkTrust();
        }
    });
    let calls = [];
    // --- Messages ------------------------------------------------------------------
    function retryActions(message) {
        return {
            retry: async () => {
                dm.showQueued(peer, { id: message.id, text: message.body || "", sentAt: message.sentAt });
                await queueMessage({ kind: "dm", peer, nickname: name }, message.body || "", { id: message.id, sentAt: message.sentAt });
            },
            discard: async () => {
                await removeQueued(message.id).catch(() => {});
                dm.discardLocal(peer, message.id);
            },
        };
    }

    // (28) Disappearing messages: timer names and the countdown on a line.
    const timerName = seconds => DISAPPEAR_OPTIONS.includes(seconds) ? t(`disappear.opt.${seconds}`) : durationLabel(seconds);
    const countdownText = message => message.expiresAt ? durationLabel(message.expiresAt - Date.now() / 1000) : durationLabel(message.ttl);
    const countdown = message => {
        if (!(message.ttl > 0) || message.deleted) return null;
        const title = message.expiresAt ? t("disappear.remaining", { time: countdownText(message) }) : t("disappear.afterRead", { timer: timerName(message.ttl) });
        return h("span", { class: "msg-disappear", title, "aria-label": title, dataset: { expiresAt: String(message.expiresAt || 0), ttl: String(message.ttl) } }, "⏱ " + countdownText(message));
    };
    const line = lineCache(message => {
        if (typeof message.timer === "number" && !message.deleted) {
            const who = message.self ? t("disappear.you") : (message.fromNickname || name);
            return h("div", { class: "msg-system disappear-notice", role: "note" }, "⏱ " + (message.timer > 0
                ? t("disappear.noticeOn", { name: who, timer: timerName(message.timer) })
                : t("disappear.noticeOff", { name: who })));
        }
        const classes = ["msg", message.self ? "own" : "", message.pending ? "pending" : "", message.queued ? "queued" : "", message.failed ? "failed" : ""].join(" ");
        const body = message.deleted ? h("span", { class: "msg-deleted" }, t(message.expired ? "disappear.gone" : "chat.deleted"))
            : message.body === null || message.body === undefined
                ? h("span", { class: "msg-locked" }, t((message.quarantined === "fenced_copy" ? "chat.lockedPreviousKeys" : "chat.locked") + (message.count ? "Many" : ""), { count: message.count }))
                : richBody(message.body, { conversation: "direct", session, conn: session.conn, channelID: 0 });
        // A locked placeholder's sender is unauthenticated: never attributed.
        const from = message.unattributed ? t("chat.lockedSender") : message.self ? session.nickname : (message.fromNickname || name);
        // Not sent: tapping offers Retry or Delete; otherwise the action sheet (bindMessageTaps).
        const retry = message.failed ? retryProps(message, retryActions(message)) : { tabindex: message.deleted ? null : "0", "aria-haspopup": message.deleted ? null : "dialog" };
        const el = h("div", { class: classes, dataset: { id: String(message.id ?? "") }, ...retry },
            timeNode(message.sentAt),
            avatar(from, "sm", message.unattributed ? "" : message.self ? session.uniqueID : peer),
            h("div", { class: "msg-body" },
                h("span", { class: "msg-from" }, from),
                message.deleted ? null : encryptionBadge("e2e", message),
                body,
                message.edited ? h("span", { class: "msg-edited" }, t("chat.edited")) : null,
                countdown(message),
                // Transferred history: shown as copied from another device of this
                // account, never as authenticated on this device.
                message.provenance === "transferred" ? h("span", { class: "msg-edited", title: t(message.origin?.provenance === "transferred" ? "chat.transferredCopyHint" : "chat.transferredHint") }, t("chat.transferred")) : null,
                message.self && !message.deleted ? receiptTicks(message.receipt) : null,
                sendState(message)));
        el.noxaMessage = message.deleted || message.failed ? null : message;
        return el;
    });
    bindMessageTaps(log, message => messageActions(message));

    function callLine(record) {
        return h("div", { class: "msg-system" }, icon("phone"),
            h("span", {}, t("calls.missedLine", { name, time: clock(record.startedAt / 1000) })),
            h("button", { class: "btn btn-small", type: "button", onclick: () => startCall(peer).catch(error => toast(error.code ? t(`call.error.${error.code}`) : error.message, "warn")) }, t("calls.callBackShort")));
    }

    function render() {
        const atBottom = log.scrollHeight - log.scrollTop - log.clientHeight < 40;
        const messages = joinUnreadable(dm.conversations.get(peer)?.messages || []);
        // Missed calls appear in the conversation at their time.
        const missed = calls.filter(r => r.direction === "in" && r.outcome === "missed").map(r => ({ at: r.startedAt / 1000, node: () => callLine(r) }));
        const items = [...messages.map(m => ({ at: m.sentAt, node: () => line(m) })), ...missed].sort((a, b) => a.at - b.at);
        log.replaceChildren(...(items.length ? withDays(items, item => item.at, item => item.node()) : [h("p", { class: "hint conv-empty" }, t("dm.empty"))]));
        if (atBottom || messages.at(-1)?.self) log.scrollTop = log.scrollHeight;
        readNow();
    }

    // Read receipts go out while the conversation is on screen; received
    // disappearing messages start their timers then too.
    function readNow() {
        if (document.visibilityState !== "visible" || app.viewing !== tag) return;
        dm.markRead(peer);
        dm.startDisappearing(peer).catch(() => {});
    }

    function tickCountdowns() {
        for (const el of log.querySelectorAll(".msg-disappear")) {
            const at = Number(el.dataset.expiresAt) || 0;
            if (!at) continue;
            const left = durationLabel(at - Date.now() / 1000);
            // The log is a live region: only rewrite a changed label.
            if (el.textContent === "⏱ " + left) continue;
            el.textContent = "⏱ " + left;
            el.title = t("disappear.remaining", { time: left });
            el.setAttribute("aria-label", el.title);
        }
    }

    async function chooseDisappearing() {
        const current = dm.disappearing(peer);
        const choice = await actionSheet({ title: t("disappear.title"), subtitle: t("disappear.help"), actions: DISAPPEAR_OPTIONS.map(seconds => ({
            label: (seconds === current ? "✓ " : "") + timerName(seconds), value: String(seconds),
        })) });
        if (choice === undefined || choice === null || Number(choice) === current) return;
        const seconds = Number(choice);
        const fallback = seconds > 0 ? t("disappear.fallbackOn", { timer: timerName(seconds) }) : t("disappear.fallbackOff");
        try {
            await dm.setDisappearing(peer, seconds, fallback);
        } catch (error) {
            toast(t("disappear.failed", { error: error.code ? t(`dm.error.${error.code}`) : error.message }), "warn");
        }
    }

    function renderTyping() {
        const typer = dm.typingName(peer);
        typing.textContent = typer === null ? "" : typingText([typer || name]);
    }

    function setNotice(text, action) {
        notice.replaceChildren(text ? h("div", { class: "card notice", role: "status" }, h("p", { class: "hint" }, text), action || null) : "");
    }

    function paintBanner(contact) {
        // No end-to-end claim while no secure path is active: keep the
        // explanation secureBanner() painted (CodeRabbit b46 finding 4).
        if (!secureMessagingStatus().active) return;
        const verified = contact.trust === Trust.ok && contact.verified;
        banner.replaceChildren(icon(verified ? "shield" : "lock"), " ",
            t("dm.encrypted"),
            ...(verified ? [h("span", { class: "verified-badge" }, t("safety.verified"))] : []));
        banner.classList.toggle("verified", verified);
    }

    function paintDevices(contact) {
        if (contact.trust !== Trust.ok || !contact.newDevices?.length) {
            deviceNotice.replaceChildren();
            return;
        }
        deviceNotice.replaceChildren(h("div", { class: "device-notice", role: "status" },
            h("span", {}, t(contact.restored ? "dm.pinRestored" : "dm.newDevice", { name, count: contact.devices.length })),
            h("button", { class: "btn btn-small", type: "button", onclick: async () => {
                await dm.acknowledgeDevices(peer, contact).catch(() => {});
                deviceNotice.replaceChildren();
            } }, t("call.dismiss"))));
    }

    async function checkTrust() {
        try {
            const [contact, own] = await Promise.all([dm.devicesOf(peer, { refresh: true }), dm.devicesOf(session.uniqueID, { refresh: true })]);
            paintBanner(contact);
            paintDevices(contact);
            let blocked = true;
            if (contact.trust === Trust.changed) {
                // Without a number there is nothing to compare and nothing to trust.
                const safety = await pairSafety(session.uniqueID, own.signingKey, peer, contact.offeredKey);
                setNotice(own.block ? t(`dm.error.${own.block.code}`) : t(contact.damaged ? "dm.pinDamaged" : "dm.identityChanged", { name }), safety && h("button", { class: "btn", onclick: async () => {
                    // The sheet shows the number of exactly the key that is pinned on confirm.
                    if (await confirmIdentityChange(name, safety.number, contact.damaged)) { await dm.trustNewIdentity(peer, contact.offeredKey); checkTrust(); }
                } }, t(contact.damaged ? "dm.useKey" : "dm.trust")));
            } else if (!contact.devices.length) {
                setNotice(t("dm.unavailable", { name }));
            } else if (own.block) {
                // This account's own key is not the one the linking desktop vouched for.
                setNotice(t(`dm.error.${own.block.code}`));
            } else if (!own.devices.some(d => d.deviceID === session.deviceID)) {
                setNotice(t("dm.unconfirmed"));
            } else {
                setNotice("");
                blocked = false;
            }
            input.disabled = sendButton.disabled = attachButton.disabled = blocked;
        } catch (error) {
            setNotice(t("common.error", { error: error.message }));
        }
    }

    // Editing reuses the composer; Cancel returns it to sending.
    let editing = null;
    const editBar = h("div", { class: "edit-bar", hidden: true }, h("span", {}, t("dm.editing")),
        h("button", { class: "btn", type: "button", onclick: () => stopEditing() }, t("link.cancel")));
    function stopEditing() {
        editing = null;
        editBar.hidden = true;
        input.value = "";
    }
    async function messageActions(message) {
        // Legacy records are read-only: only Olm messages can be changed.
        const changeable = message.self && message.protocol === "noxa-olm-v1" && !message.deleted && !message.pending && !message.queued && !message.failed;
        const hasText = typeof message.body === "string" && !!message.body;
        const sent = !message.pending && !message.queued && !message.failed;
        const actions = [
            hasText ? { label: t("act.copy"), value: "copy" } : null,
            hasText && canShare() ? { label: t("act.share"), value: "share" } : null,
            sent ? { label: t("act.save"), value: "save" } : null,
            changeable ? { label: t("dm.edit"), value: "edit" } : null,
            changeable ? { label: t("dm.delete"), value: "delete", danger: true } : null,
        ].filter(Boolean);
        if (!actions.length) return;
        const choice = await actionSheet({ title: t("dm.messageActions"), subtitle: excerpt(message.body, 160), actions });
        if (choice === "copy") copyText(message.body);
        else if (choice === "share") shareText(message.body);
        else if (choice === "save") saveMessage({ kind: "dm", peer, clientMsgID: message.id }).catch(error => toast(t("act.failed", { error: error.message }), "warn"));
        else if (choice === "edit") {
            editing = message.id;
            editBar.hidden = false;
            input.value = message.body || "";
            input.focus();
        } else if (choice === "delete") {
            const sure = await sheet(t("dm.deleteTitle"), t("dm.deleteBody"), [{ label: t("dm.delete"), value: true, danger: true }, { label: t("link.cancel"), value: false }]);
            if (sure) await dm.deleteMessage(peer, message.id).catch(error => toast(t("chat.sendFailed", { error: error.message }), "warn"));
        }
    }

    /** Sends text; a lost connection keeps it in the outbox with the same ID. */
    async function sendText(text) {
        const id = crypto.randomUUID();
        const sentAt = Date.now() / 1000;
        const ttl = dm.disappearing(peer);
        try {
            await dm.send(peer, text, name, { id, sentAt, ttl });
        } catch (error) {
            if (error.retryable) {
                await queueMessage({ kind: "dm", peer, nickname: name, ttl }, text, { id, sentAt });
                return;
            }
            toast(t("chat.sendFailed", { error: error.code ? t(`dm.error.${error.code}`) : error.message }), "warn");
            checkTrust();
        }
    }

    const voiceButton = voiceNoteButton({
        upload: file => uploadAttachment(session.conn, 0, file),
        send: token => sendText(token),
        disabled: () => input.disabled,
    });

    const form = h("form", { class: "composer", onsubmit: async event => {
        event.preventDefault();
        const text = input.value.trim();
        if (!text) return;
        input.value = "";
        input.style.height = "";
        if (editing) {
            const ref = editing;
            stopEditing();
            await dm.editMessage(peer, ref, text).catch(error => toast(t("chat.sendFailed", { error: error.message }), "warn"));
            return;
        }
        await sendText(text);
    } }, attachButton, emojiButton(input, session), picker, input, voiceButton, sendButton);
    input.addEventListener("keydown", event => {
        if (event.key === "Enter" && !event.shiftKey) {
            event.preventDefault();
            form.requestSubmit();
        }
    });
    input.addEventListener("input", () => {
        input.style.height = "";
        input.style.height = `${Math.min(input.scrollHeight, 140)}px`;
        if (input.value.trim() && !editing) dm.sendTyping(peer);
    });

    const exportLoad = async () => ({
        messages: (dm.conversations.get(peer)?.messages || []).filter(m => !m.pending && !m.queued && !m.failed).map(m => ({
            id: m.id, from: m.self ? session.nickname : (m.fromNickname || name), fromUniqueID: m.from, sentAt: m.sentAt,
            text: m.deleted ? "" : m.body, deleted: !!m.deleted, edited: !!m.edited, encryption: "e2e",
        })),
        complete: true,
    });
    // --- Header menu -------------------------------------------------------------------
    const more = h("button", { class: "icon-btn", type: "button", "aria-label": t("conv.more"), "aria-haspopup": "menu" }, icon("more"));
    more.onclick = async () => {
        const muted = isMuted(tag);
        const choice = await menu(name, [
            { label: t("safety.title"), value: "safety" },
            { label: t("calls.title"), value: "calls" },
            { label: t("disappear.title") + (dm.disappearing(peer) ? ` (${timerName(dm.disappearing(peer))})` : ""), value: "disappearing" },
            { label: t(muted ? "conv.unmute" : "conv.mute"), value: "mute" },
            { label: t("rich.exportHistory"), value: "export" },
            { label: t("rich.aboutEncryption"), value: "encryption" },
            { label: t("dmTools.delete"), value: "delete", danger: true },
        ]);
        if (choice === "safety") showSafetyNumber(peer, name, () => dm.devicesOf(peer).then(paintBanner)).catch(error => toast(t("common.error", { error: error.message }), "warn"));
        else if (choice === "calls") showCalls(peer, name);
        else if (choice === "disappearing") chooseDisappearing();
        else if (choice === "mute") { setMuted(tag, !muted); paintTitle(); toast(t(muted ? "conv.unmuted" : "conv.muted", { name })); }
        else if (choice === "export") import("./export.js").then(({ openExport }) => openExport({ title: name, kind: "dm", load: exportLoad }));
        else if (choice === "encryption") aboutEncryption();
        else if (choice === "delete" && await deleteLocalHistory(peer, name)) { calls = []; render(); }
    };
    const call = h("button", { class: "icon-btn", type: "button", "aria-label": t("call.start", { name }), onclick: () => startCall(peer).catch(error => toast(error.code ? t(`call.error.${error.code}`) : error.message, "warn")) }, icon("phone"));
    const top = header(name, { back: "#/home", sub: presenceSub(peer), action: h("span", { class: "header-actions" }, call, more) });
    function paintTitle() {
        top.querySelector("h1 .muted-mark")?.remove();
        if (isMuted(tag)) top.querySelector("h1").append(h("span", { class: "muted-mark", role: "img", "aria-label": t("conv.mutedLabel") }, icon("bellOff")));
    }
    paintTitle();

    // Direct messages all live on the phone: nothing older to load.
    const search = chatSearch({
        tag: `dm:${peer}`, log,
        entries: () => (dm.conversations.get(peer)?.messages || []).filter(m => !m.pending && !m.queued && !m.failed)
            .map(m => dmEntry(peer, m, { selfName: session.nickname, selfUID: session.uniqueID, peerName: nickname() })),
        loadOlder: async () => false,
    });
    const progress = h("div", { class: "history-progress", role: "status" });
    const onMessages = event => { if (event.detail.peer === peer) render(); };
    const onHistory = event => {
        const { done, total, skipped } = event.detail;
        progress.textContent = done < total ? t("dm.historyCopying", { done, total }) : skipped ? t("dm.historySkipped", { count: skipped }) : "";
        render();
    };
    let typingTimer = 0;
    const onTyping = event => {
        if (event.detail.peer !== peer) return;
        renderTyping();
        clearTimeout(typingTimer);
        typingTimer = setTimeout(renderTyping, 5100);
    };
    const onCalls = async event => {
        if (event.detail.peer !== peer) return;
        calls = await callsWith(peer);
        render();
    };
    const onVisible = () => readNow();
    // (38) A device of this contact was revoked: signed by one of their own
    // devices (verified and pinned), or by the server alone.
    const onDeviceRevoked = event => {
        if (event.detail.peer !== peer) return;
        const text = t(event.detail.signed ? "dm.deviceRevokedSigned" : "dm.deviceRevokedServer", { name: nickname() });
        toast(text, event.detail.signed ? "info" : "warn");
        log.append(h("div", { class: "system-line device-revoked", role: "status" }, text));
    };
    dm.addEventListener("device-revoked", onDeviceRevoked);
    dm.addEventListener("messages", onMessages);
    dm.addEventListener("receipt", onMessages);
    dm.addEventListener("history", onHistory);
    dm.addEventListener("typing", onTyping);
    callLog.addEventListener("change", onCalls);
    document.addEventListener("visibilitychange", onVisible);
    const rerender = () => { line.clear(); render(); };
    const countdownTimer = setInterval(tickCountdowns, 1000);
    const stops = [watchCustomEmoji(session, rerender), watchDisplaySettings(rerender), relativeTicker(log), search.stop, () => clearInterval(countdownTimer)];
    top.querySelector(".header-actions").prepend(search.button);
    root.replaceChildren(h("section", { class: "screen chat" },
        top, banner, announcementBanner(session), notice, deviceNotice, search.bar, progress, log, typing, editBar, form));
    dm.ready.then(render);
    callsWith(peer).then(list => { calls = list; render(); }).catch(() => {});
    checkTrust();
    return () => {
        clearTimeout(typingTimer);
        dm.removeEventListener("device-revoked", onDeviceRevoked);
        dm.removeEventListener("messages", onMessages);
        dm.removeEventListener("receipt", onMessages);
        dm.removeEventListener("history", onHistory);
        dm.removeEventListener("typing", onTyping);
        callLog.removeEventListener("change", onCalls);
        document.removeEventListener("visibilitychange", onVisible);
        stops.forEach(stop => stop());
    };
}
