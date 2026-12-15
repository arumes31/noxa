import { countdownElement, timerNotice } from "./dm-disappearing.js";
import { previewConversation, setPreviewConversation } from "./preview-privacy.js";
import { resolveParent } from "./chat-relations.js";
import { renderVoiceMessage } from "./voice-messages.js";
import { saveMessageReference } from "./message-tools.js";
import { memberTarget } from "./member-target.js";
import { mountContextMenu, closeContextMenu, contextMenuKey } from "./context-menu.js";
import { renderPoll } from "./polls.js";
import { parsePoll } from "./poll-state.js";
import { openDiscussions } from "./discussions.js";
import { encryptionBadge } from "./message-encryption.js";
import { chatEnglish } from "./chat-messages.js";
import { renderMarkdown } from "./markdown.js";
import { confirmDialog } from "./modal.js";
import { captureScope } from "./scoped-actions.js";
import { t } from "./i18n.js";
import { icon } from "./icons.js";
import { copyToClipboard } from "./clipboard.js";
import { avatarColor } from "./workspace-ui.js";
import { renderYouTubePreviews } from "./youtube-previews.js";
import { renderXPostPreviews } from "./x-previews.js";
import { renderVideoPortalPreviews } from "./video-portal-previews.js";
import { V, $, app, view, receipts, myReactions, pinnedIDs, pendingPinChanges, customEmoji, ensureCustomEmoji, emojiURL, applyCustomEmoji, setReply, flashMsg, applySearchFilter } from "./chat-ui.js";
import { getStore, activeKey, activeChannelID, readExportScope, exportScopeIsCurrent, readChatServerScope, chatServerIsCurrent, readInlineAttachmentScope, inlineAttachmentScopeIsCurrent, findMsg, fmtTime, fmtFull } from "./chat-ui-helpers.js";
import { markMentions } from "./chat-ui-mentions.js";
import { renderDMActions, confirmOwnDelete } from "./chat-ui-dm.js";
import { attachFileRef, appendContextActions } from "./chat-ui-attachments.js";
import { threadIndex, openThread } from "./chat-ui-threads.js";
import { dmOwnerIsCurrent, getDMOwner, captureScrollAnchor, restoreScrollAnchor } from "./chat-ui-views.js";
import { jumpToMessage } from "./chat-ui-history.js";

// ---------------------------------------------------------------------------
// Message rendering (91-93, 97, 99, 101/102, 106, 107)
// ---------------------------------------------------------------------------

// encryptionBadgeElement draws the badge every displayed message carries
// (message-encryption.js): lock, shield or warning.
export function encryptionBadgeElement(badge) {
    if (!badge.kind) return null;
    const lock = document.createElement("span");
    lock.className = "msg-lock";
    lock.dataset.encryption = badge.kind;
    // Legacy static-key encryption draws a key, never the Olm lock.
    lock.innerHTML = icon(badge.kind === "legacy" ? "key" : badge.kind);
    lock.setAttribute("role", "img");
    lock.setAttribute("aria-label", t(badge.label));
    lock.title = t(badge.label);
    return lock;
}

// CHAT_ENCRYPTION_HELP is the single source for what the shield actually
// promises, so the channel info panel and the README cannot drift apart.
export const CHAT_ENCRYPTION_HELP = chatEnglish["chat.encryptionHelp"];

function ensureRenderKey(m) {
    // A direct message is identified by protocol + sender + logical ID, so
    // two senders' equal client IDs stay distinct rows (601 keys rows by it).
    m.renderKey ||= m.id ? "message-" + m.id
        : m.clientMsgID ? "client-" + JSON.stringify([m.protocol || "", m.fromUID || "", m.clientMsgID])
            : crypto.randomUUID();
    return m.renderKey;
}

function renderMsg(m) {
    // (28) A disappearing-messages setting change is a system line.
    if (m.direct && typeof m.timer === "number" && !m.deleted) return renderTimerNotice(m);
    const el = document.createElement("div");
    el.className = "msg rich";
    if (m.deleted) el.classList.add("deleted");
    if (m.mentioned) el.classList.add("mentioned");
    if (m.self) el.classList.add("own");
    if (m.direct && m.offline) el.classList.add("offline-direct");
    if (m.id) el.dataset.msgId = m.id;
    el.dataset.scrollKey = ensureRenderKey(m);
    el.dataset.ts = m.ts;
    const badge = encryptionBadge(m);
    el.dataset.authorGroup = m.deleted || !m.fromUID ? "" : JSON.stringify([m.fromUID, m.from, m.self, m.direct, m.channelID, badge.kind]);
    const avatar = document.createElement("span");
    avatar.className = "msg-avatar";
    avatar.setAttribute("aria-hidden", "true");
    avatar.textContent = (m.from || "?").slice(0, 1).toUpperCase();
    avatar.style.setProperty("--avatar-color", avatarColor(m.fromUID || m.from || ""));
    el.appendChild(avatar);

    const time = document.createElement("span");
    time.className = "msg-time mono";
    const stamp = document.createElement("span");
    stamp.className = "msg-timestamp";
    stamp.textContent = fmtTime(m.ts);
    time.appendChild(stamp);
    time.title = fmtFull(m.ts);
    el.appendChild(time);

    const from = document.createElement("span");
    from.className = "msg-from" + (m.self ? " self" : "");
    from.textContent = m.from + ":";
    memberTarget(from, m.fromUID, m.from);
    if (m.fromUID) { avatar.dataset.memberUid = m.fromUID; avatar.dataset.memberName = m.from; }
    el.appendChild(from);

    const tag = document.createElement("span");
    tag.className = "msg-tag";
    tag.textContent = t(m.direct ? (m.offline ? "polish.offlineDirect" : "polish.direct") : (m.channelID ? "polish.channel" : "polish.global"));
    el.appendChild(tag);

    // (4b/91-135) Every message shows its encryption: lock (end-to-end),
    // shield (client→server→client) or warning. A body that stayed sealed or
    // arrived as plaintext is never rendered: its refusal text replaces it.
    if (badge.kind === "warning") el.classList.add("missing-key");
    const lock = encryptionBadgeElement(badge);

    const body = document.createElement("span");
    body.className = "msg-text";
    if (m.deleted) {
        body.classList.add("tombstone");
        body.textContent = t(m.expired ? "disappear.gone" : "polish.deleted");
    } else if (badge.bodyKey) {
        body.textContent = t(badge.bodyKey);
    } else {
        renderBody(body, m);
    }
    if (lock) time.appendChild(lock);
    el.appendChild(body);
    const countdown = m.direct ? countdownElement(m) : null;
    if (countdown) time.appendChild(countdown);

    if (m.edited && !m.deleted) {
        const em = document.createElement("span");
        em.className = "msg-edited";
        em.textContent = t("polish.edited");
        el.appendChild(em);
    }

    // (124) delivery/read receipt tick on my outgoing DMs.
    if (m.self && m.direct && m.clientMsgID) {
        const tick = document.createElement("span");
        tick.className = "msg-receipt";
        tick.dataset.cmid = m.clientMsgID;
        const r = receipts.get(m.clientMsgID);
        tick.textContent = r === "read" ? "✓✓" : r === "delivered" ? "✓" : "";
        if (r === "read") tick.classList.add("read");
        el.appendChild(tick);
    }

    if (!m.deleted && m.id) {
        el.appendChild(renderReacts(m));
        const actions = renderActions(m);
        el.appendChild(actions);
        el.tabIndex = 0;
        el.setAttribute("aria-haspopup", "menu");
        const openMenu = event => {
            if (event.target.closest('[data-member-uid], input, textarea, a, video')) return;
            event.preventDefault(); event.stopPropagation();
            closeReactStrip();
            const menu = document.createElement("div"); menu.className = "ctx-menu msg-context-menu";
            const scope = captureScope(readExportScope);
            menu.appendChild(quickReactionBar(m, menu, el, scope));
            // (647) Right-clicking an attachment adds its actions first.
            const attachment = event.target?.closest?.("[data-attachment]");
            const attachmentActions = attachment?.attachmentActions?.() || [];
            if (attachmentActions.length) {
                appendContextActions(menu, attachmentActions, () => el.isConnected && exportScopeIsCurrent(scope));
                const divider = document.createElement("div");
                divider.className = "ctx-divider";
                divider.setAttribute("role", "separator");
                menu.append(divider);
            }
            for (const action of actions.querySelectorAll("button")) {
                const item = document.createElement("button"); item.className = "ctx-action";
                const reaction = action.dataset.action === "react";
                item.textContent = reaction ? t("chat.moreReactions") : action.getAttribute("aria-label") || action.title;
                item.disabled = action.disabled;
                item.onclick = event => {
                    // Closing removes the menu's propagation guard. Keep this
                    // click from immediately dismissing the newly opened picker.
                    event.stopPropagation();
                    const current = menu.isConnected && el.isConnected && exportScopeIsCurrent(scope);
                    closeContextMenu(menu, true);
                    if (!current) return;
                    if (reaction) openReactStrip(m, el);
                    else action.click();
                };
                menu.append(item);
            }
            mountContextMenu(menu, { trigger: el, x: event.clientX, y: event.clientY });
        };
        el.oncontextmenu = openMenu;
        el.onkeydown = event => { if (contextMenuKey(event)) openMenu(event); };
    }
    if (!m.deleted && m.direct && (m.clientMsgID || m.localSeq) && view.kind === "dm") {
        const peer = view.uid, owner = getDMOwner(), scope = captureScope(readExportScope);
        const save = document.createElement("button");
        save.type = "button";
        save.className = "msg-save";
        save.textContent = "☆";
        save.title = t("messages.save");
        save.setAttribute("aria-label", t("messages.save"));
        save.onclick = async () => {
            const ready = await owner.ready;
            if (ready.error || !dmOwnerIsCurrent(owner) || !exportScopeIsCurrent(scope) || !save.isConnected) return;
            await saveMessageReference({ kind: "dm", peer_id: peer, client_message_id: m.clientMsgID || "", local_seq: m.localSeq || 0 }, ready.context);
        };
        time.append(save);
    }
    if (!m.deleted && m.direct && m.self && m.clientMsgID && !m.id && view.kind === "dm") el.appendChild(renderDMActions(m, view.uid));
    return el;
}

// (28) renderTimerNotice shows a disappearing-messages setting change.
function renderTimerNotice(m) {
    const el = document.createElement("div");
    el.className = "msg system disappear-notice";
    el.dataset.scrollKey = ensureRenderKey(m);
    el.dataset.ts = m.ts;
    el.setAttribute("role", "note");
    el.textContent = "⏱ " + timerNotice(m.timer, m.self ? t("disappear.you") : (m.from || "?"));
    el.title = fmtFull(m.ts);
    return el;
}

// renderBody renders markdown text plus [file:<name>] attachment refs (99)
// and the leading reply quote (107). All user text passes through
// renderMarkdown (which escapes first); file names only ever go into
// textContent or DOM properties, never raw HTML.
function renderBody(container, m) {
    const conversation = previewConversation(m);
    setPreviewConversation(container, conversation);
    const voiceScope = captureScope(() => readInlineAttachmentScope(m.isDM ? 0 : Number(m.channelID) || 0));
    if (!m.deleted && renderVoiceMessage(container, m.text, { tabID: voiceScope.tabID, channelID: voiceScope.channelID, isCurrent: () => inlineAttachmentScopeIsCurrent(voiceScope, container) })) return;
    if (renderPoll(container, m)) return;
    const text = m.text;
    const quoteNick = m.replyToID ? (findMsg(m.replyToID)?.from || t("chat.replyMessage")) : null;
    const parts = text.split(/\[file:([^\]]+)\]/);
    let html = "";
    for (let i = 0; i < parts.length; i += 2) html += renderMarkdown(parts[i]);
    container.innerHTML = applyCustomEmoji(html);
    markMentions(container); // (106) accent the @token itself, not only the row
    if (quoteNick) {
        const q = document.createElement("span");
        q.className = "msg-quote";
        q.textContent = "↪ " + quoteNick + ":";
        q.title = t("chat.quoteJump");
        container.insertBefore(q, container.firstChild);
    }
    for (let i = 1; i < parts.length; i += 2) attachFileRef(container, m, parts[i]);
    const previewScope = captureScope(readExportScope);
    const previewOptions = {
        conversation,
        enabled: V().state.settings?.link_previews !== false,
        scope: previewScope,
        isCurrent: () => exportScopeIsCurrent(previewScope) && V().state.settings?.link_previews !== false,
    };
    renderYouTubePreviews(container, previewOptions);
    renderXPostPreviews(container, previewOptions);
    renderVideoPortalPreviews(container, previewOptions);
}

// --- reactions (97) -----------------------------------------------------------

const QUICK_REACTS = ["👍", "❤️", "😂", "😮", "😢", "🎉", "🔥", "👀"];

function quickReactionBar(m, menu, trigger, scope) {
    const bar = document.createElement("div");
    bar.className = "msg-quick-reactions";
    bar.setAttribute("role", "group");
    bar.setAttribute("aria-label", t("chat.reactions"));
    for (const emoji of QUICK_REACTS) {
        const button = document.createElement("button");
        button.type = "button";
        button.textContent = emoji;
        button.setAttribute("aria-label", t("chat.reactWith", { emoji }));
        button.onclick = event => {
            event.stopPropagation();
            if (!menu.isConnected || !trigger.isConnected || !exportScopeIsCurrent(scope)) return;
            closeContextMenu(menu, true);
            void toggleReaction(m, emoji);
        };
        bar.appendChild(button);
    }
    bar.onkeydown = event => {
        if (!["ArrowLeft", "ArrowRight"].includes(event.key)) return;
        event.preventDefault(); event.stopPropagation();
        const buttons = [...bar.children], index = buttons.indexOf(document.activeElement);
        buttons[(index + (event.key === "ArrowRight" ? 1 : -1) + buttons.length) % buttons.length].focus();
    };
    return bar;
}

function renderReacts(m) {
    const scope = captureScope(readExportScope);
    const row = document.createElement("span");
    row.className = "msg-reacts";
    const rx = m.reactions || {};
    for (const [emoji, count] of Object.entries(rx)) {
        if (!count) continue;
        const chip = document.createElement("button");
        chip.className = "react-chip";
        if (myReactions.get(m.id)?.has(emoji)) chip.classList.add("own");
        chip.textContent = `${emoji} ${count}`;
        chip.title = t("chat.reactionToggle");
        chip.setAttribute("aria-label", t("midnight.reactionCount", { emoji, count }));
        chip.setAttribute("aria-pressed", String(!!myReactions.get(m.id)?.has(emoji)));
        chip.onclick = (e) => {
            e.stopPropagation();
            if (!exportScopeIsCurrent(scope)) return;
            toggleReaction(m, emoji);
        };
        row.appendChild(chip);
    }
    return row;
}

async function toggleReaction(m, emoji) {
    const scope = captureScope(readExportScope);
    if (!await runChatMutation(scope, () => app().ChatReactForTab(scope.tabID, m.id, emoji), "reaction")) return;
    if (!exportScopeIsCurrent(scope)) return;
    // The authoritative event supplies counts and ownership, before or after
    // the acknowledgement.
}

function refreshReacts(m) {
    const el = document.querySelector(`#chat-log .msg[data-msg-id="${m.id}"]`);
    if (!el) return;
    const old = el.querySelector(".msg-reacts");
    if (old) old.replaceWith(renderReacts(m));
}

let reactStrip = null;

function closeReactStrip() {
    if (reactStrip) {
        reactStrip.remove();
        reactStrip = null;
    }
}

function openReactStrip(m, anchorEl) {
    closeReactStrip();
    reactStrip = document.createElement("div");
    const strip = reactStrip;
    const scope = captureScope(readExportScope);
    const currentStrip = () => reactStrip === strip && exportScopeIsCurrent(scope);
    reactStrip.className = "react-strip";
    for (const emoji of QUICK_REACTS) {
        const b = document.createElement("button");
        b.textContent = emoji;
        b.onclick = () => {
            if (!currentStrip()) return;
            closeReactStrip();
            toggleReaction(m, emoji);
        };
        reactStrip.appendChild(b);
    }
    // Custom server emoji join the strip once loaded.
    ensureCustomEmoji().then(() => {
        if (!currentStrip()) return;
        // Images load in parallel so one slow emoji does not hold back the
        // rest; each fills its own slot to keep the server's order.
        for (const e of customEmoji.slice(0, 8)) {
            const b = document.createElement("button");
            b.hidden = true;
            strip.appendChild(b);
            emojiURL(e.name).then(url => {
                if (!currentStrip() || !url) { b.remove(); return; }
                const img = document.createElement("img");
                img.src = url;
                img.alt = ":" + e.name + ":";
                b.appendChild(img);
                b.onclick = () => {
                    if (!currentStrip()) return;
                    closeReactStrip();
                    toggleReaction(m, ":" + e.name + ":");
                };
                b.hidden = false;
            });
        }
    });
    const r = anchorEl.getBoundingClientRect();
    reactStrip.style.left = Math.min(r.left, window.innerWidth - 320) + "px";
    reactStrip.style.top = Math.max(8, r.top - 44) + "px";
    reactStrip.onclick = (e) => e.stopPropagation();
    document.body.appendChild(reactStrip);
}

// --- hover actions (97/101/102/107/109) --------------------------------------

function renderActions(m) {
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
            if (!exportScopeIsCurrent(scope)) return;
            fn();
        };
        acts.appendChild(b);
        return b;
    };
    const copy = mk("copy", t("wins.copyMessage"), async () => {
        const current = () => acts.isConnected && exportScopeIsCurrent(scope);
        if (await copyToClipboard(m.text || "", { success: t("wins.messageCopied"), isCurrent: current }) && current()) {
            copy.textContent = t("wins.messageCopied");
            copy.setAttribute("aria-label", t("wins.messageCopied"));
            const feedback = document.createElement("span");
            feedback.className = "sr-only";
            feedback.setAttribute("role", "status");
            acts.append(feedback);
            feedback.textContent = t("wins.messageCopied");
            setTimeout(() => { feedback.remove(); if (copy.isConnected) { copy.innerHTML = icon("copy"); copy.setAttribute("aria-label", t("wins.copyMessage")); } }, 2500);
        }
    });
    mk("smile", t("chat.action.react"), () => openReactStrip(m, acts)).dataset.action = "react";
    mk("reply", t("chat.action.reply"), () => setReply(m));
    if (!m.direct && m.id) mk("pin", t("messages.save"), () => saveMessageReference({ kind: "channel", channel_id: scope.channelID, message_id: m.id }));
    // (108) only messages that are actually part of a chain get the affordance
    // — on everything else a thread button would open a panel of one.
    const th = threadIndex(activeKey());
    const root = th.rootOf.get(m.id) || m.id;
    if (th.replies.get(root)) mk("thread", t("chat.action.thread"), () => openThread(root));
    if (!m.direct && activeChannelID() > 0) mk("thread", t("discussion.start"), () => openDiscussions(activeChannelID(), m));
    if (m.self && !m.direct && !parsePoll(m.text)) mk("edit", t("chat.action.edit"), () => startEdit(m));
    const canModerate = !m.direct && ["owner", "administrator"].includes(V().state.ownAuthority);
    if (m.self || canModerate) mk("trash", t("chat.action.delete"), () => deleteMsg(m));
    if (!m.direct) {
        const pinned = isPinned(m);
        mk("pin", pinned ? t("chat.action.unpin") : t("chat.action.pin"), () => pinMsg(m));
    }
    return acts;
}

function refreshMsgEl(m) {
    const log = $("chat-log");
    const anchor = captureScrollAnchor(log);
    const el = document.querySelector(`#chat-log .msg[data-msg-id="${m.id}"]`);
    if (el) el.replaceWith(renderMsg(m));
    applySearchFilter();
    restoreScrollAnchor(log, anchor);
}

// --- edit / delete (101/102) ---------------------------------------------------

async function runChatMutation(scope, action, label, stillCurrent = () => true) {
    const current = () => exportScopeIsCurrent(scope) && stillCurrent();
    if (!current()) return false;
    let error;
    try { error = await action(); }
    catch (e) { error = String(e); }
    if (!current()) return false;
    if (error) V().toast(t("chat.mutationFailed", { action: label, error }), "warn");
    return !error;
}

function startEdit(m) {
    const scope = captureScope(readExportScope);
    const el = document.querySelector(`#chat-log .msg[data-msg-id="${m.id}"]`);
    if (!el) return;
    const body = el.querySelector(".msg-text");
    const input = document.createElement("input");
    input.className = "msg-edit-input";
    input.value = m.text;
    body.replaceWith(input);
    input.focus();
    input.setSelectionRange(input.value.length, input.value.length);
    const finish = () => {
        input.onblur = null;
        if (exportScopeIsCurrent(scope) && input.isConnected) refreshMsgEl(m);
    };
    input.onkeydown = async (e) => {
        e.stopPropagation();
        if (!exportScopeIsCurrent(scope) || !input.isConnected) return;
        if (e.key === "Escape") finish();
        if (e.key !== "Enter") return;
        const text = input.value.trim();
        finish(); // the chat_edited broadcast refreshes the text
        if (text && text !== m.text) {
            await runChatMutation(scope, () => app().ChatEditMessageForTab(scope.tabID, m.channelID ?? 0, m.id, text, m.version || 1), t("chat.action.edit"));
        }
    };
    input.onblur = finish;
}

async function deleteMsg(m) {
    const scope = captureScope(readExportScope);
    const dialog = {
        title: t("chat.deleteTitle"),
        message: t("chat.deleteHelp"),
        confirmLabel: t("chat.deleteConfirm"),
        danger: true,
        serverScoped: true,
    };
    // Moderating someone else's message always asks.
    if (!(m.self ? await confirmOwnDelete(dialog) : await confirmDialog(dialog))) return;
    await runChatMutation(scope, () => app().ChatDeleteMessageForTab(scope.tabID, m.id), t("chat.action.delete"));
    // The chat_deleted broadcast renders the tombstone.
}

// --- pin state (109) -----------------------------------------------------------

function pinSet(key) {
    if (!pinnedIDs.has(key)) pinnedIDs.set(key, new Set());
    return pinnedIDs.get(key);
}

function isPinned(m) {
    return pinSet("ch:" + (m.channelID ?? 0)).has(m.id);
}

// pinMsg toggles. The hover button used to always send pinned=true, so it
// could pin but never unpin despite saying so (109).
async function pinMsg(m) {
    const scope = captureScope(readExportScope);
    const chID = m.channelID ?? 0;
    await runChatMutation(scope, () => app().ChatPinMessageForTab(scope.tabID, chID, m.id, !isPinned(m)), "pin");
    // The chat_pinned/chat_unpinned broadcast updates the set and the button.
}

// ensurePins loads a scope's pin set once, so every message knows whether it
// is pinned without the panel being open.
async function ensurePins(key) {
    if (pinnedIDs.has(key) || !key.startsWith("ch:")) return;
    const scope = captureScope(readChatServerScope);
    const set = pinSet(key);
    const changes = new Map();
    pendingPinChanges.set(key, changes);
    try {
        const resp = await app().ChatPinsForTab(scope.tabID, Number(key.slice(3)));
        if (!chatServerIsCurrent(scope) || pinnedIDs.get(key) !== set) return;
        set.clear();
        for (const p of resp.pins || []) set.add(Number(p.message_id));
        for (const [id, pinned] of changes) {
            if (pinned) set.add(id);
            else set.delete(id);
        }
    } catch { /* no membership / old server: pins stay unknown, button pins */ }
    finally {
        if (pendingPinChanges.get(key) === changes) pendingPinChanges.delete(key);
    }
}

function scrollToQuote(quoteEl) {
    const msgEl = quoteEl.closest(".msg");
    const id = Number(msgEl?.dataset.msgId) || 0;
    const st = getStore(activeKey());
    const self = st.msgs.find((x) => x.id === id);
    const target = self ? resolveParent(st.msgs, self) : null;
    if (target) {
        flashMsg(target.id);
        return;
    }
    // The parent may be older than the loaded window.
    if (self?.replyToID > 0) void jumpToMessage(self.replyToID, "chat.quoteUnavailable");
    else V().toast(t("chat.quoteUnavailable"), "info", "alert");
}

export { ensureRenderKey, renderMsg, renderBody, refreshReacts, closeReactStrip, refreshMsgEl, runChatMutation, pinSet, ensurePins, scrollToQuote };
