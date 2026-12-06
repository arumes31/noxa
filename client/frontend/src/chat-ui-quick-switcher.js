import { joinChannelLocally } from "./local-join-intent.js";
import { listedPrivateGroups, openConversationsAt } from "./conversations.js";
import { QUICK_SWITCH_SETTINGS } from "./shell-model.js";
import { sessionUserID } from "./session-identity.js";
import { closeDialog, mountServerDialog } from "./modal.js";
import { captureScope } from "./scoped-actions.js";
import { t } from "./i18n.js";
import { conceptScore } from "./search-synonyms.js";
import { buildMemberCandidates, openMemberPicker } from "./member-picker.js";
import { V, app, pmTabs, chanTabs, openChannelTab, openSearch } from "./chat-ui.js";
import { channelName } from "./chat-ui-helpers.js";
import { readDMHistoryScope, dmHistoryScopeIsCurrent, openPM, activatePM, activateChannel } from "./chat-ui-views.js";
import { directPeers } from "./chat-ui-activity.js";

// ---------------------------------------------------------------------------
// Quick switcher (135)
// ---------------------------------------------------------------------------

let qsOverlay = null;

function qsScore(q, s) {
    q = q.toLowerCase();
    s = s.toLowerCase();
    if (!q) return 0;
    const i = s.indexOf(q);
    if (i >= 0) return 100 - i; // substring beats subsequence
    let qi = 0;
    for (const ch of s) if (ch === q[qi]) qi++;
    return qi === q.length ? 50 - s.length * 0.05 : -1;
}

function closeQS() {
    if (qsOverlay) {
        closeDialog(qsOverlay);
    }
}

function openQS() {
    closeQS();
    const st = V().state;
    const { activeTabID: tabID, serverGeneration: generation } = st;
    const items = [];
    const toChat = () => window.__noxaFiles?.activateWorkspaceTab?.("chat");
    for (const ch of st.channels) {
        // Text channels have no voice: picking one opens its chat.
        if (ch.TextOnly) {
            items.push({ label: "# " + ch.Name, hint: t("shell.qs.kind.text"), concepts: ["channel"], action: () => {
                if (generation !== st.serverGeneration) return;
                toChat();
                void openChannelTab(ch.ChannelID);
            } });
            continue;
        }
        items.push({ label: "# " + ch.Name, hint: t("chat.channelHint"), concepts: ["channel", "voice"], action: async () => {
            if (generation !== st.serverGeneration) return;
            try {
                const err = await joinChannelLocally(tabID, ch.SystemKind === "home" ? 0 : ch.ChannelID);
                if (err && generation === st.serverGeneration) V().toast(err, "warn");
            } catch (err) {
                if (generation === st.serverGeneration) V().toast(String(err), "warn");
            }
        } });
    }
    for (const c of st.clients) {
        if (c.unique_id && c.unique_id !== sessionUserID(st)) {
            items.push({ label: "@ " + (c.nickname || c.unique_id), hint: t("chat.userHint"), concepts: ["member", "dm"], action: () => openPM(c.unique_id, c.nickname) });
        }
    }
    for (const tab of pmTabs.values()) {
        items.push({ label: "✉ " + tab.nick, hint: t("chat.pmTabHint"), concepts: ["dm"], action: () => activatePM(tab.uid) });
    }
    for (const tab of chanTabs.values()) {
        items.push({ label: "# " + channelName(tab.id), hint: t("chat.channelTabHint"), concepts: ["channel"], action: () => activateChannel(tab.id) });
    }
    // Commands: the Messages view, a new direct message through the member
    // picker, and the unified search. "DM", "Nachricht", "conversation" and
    // the other synonyms reach them through their concepts.
    items.push({ label: "✉ " + t("shell.qs.openMessages"), hint: t("shell.qs.kind.command"), concepts: ["dm", "group"], action: () => {
        if (generation !== st.serverGeneration) return;
        toChat();
        if (typeof V().openDirectMessages === "function") V().openDirectMessages(); else window.__noxaShell?.openDirectMessages?.();
    } });
    items.push({ label: "✉ " + t("shell.qs.newDirect"), hint: t("shell.qs.kind.command"), concepts: ["dm", "member"], action: () => {
        if (generation === st.serverGeneration) openNewDirectMessagePicker();
    } });
    items.push({ label: "🔍 " + t("shell.qs.searchAll"), hint: t("shell.qs.kind.command"), concepts: ["search", "files", "member", "channel"], action: () => {
        if (generation !== st.serverGeneration) return;
        toChat();
        openSearch();
    } });
    // Settings pages match once the user types, so they never crowd the
    // default list of channels and people.
    // The settings dialog may publish its own page list (settingsPages());
    // otherwise the shell's static list is used.
    let settingsPages = null;
    try { settingsPages = V().settingsPages?.(); } catch { settingsPages = null; }
    const pages = Array.isArray(settingsPages) && settingsPages.length
        ? settingsPages.filter((page) => page?.id).map((page) => [page.id, String(page.label || page.id)])
        : QUICK_SWITCH_SETTINGS;
    for (const [page, key] of pages) {
        const label = /^[\w-]+(\.[\w-]+)+$/.test(key) ? t(key) : key;
        items.push({ label: "⚙ " + label, hint: t("shell.qs.kind.setting"), typed: true, concepts: ["settings"], action: () => V()?.openSettings?.(page) });
    }

    qsOverlay = document.createElement("div");
    qsOverlay.className = "dlg-overlay qs-overlay";
    qsOverlay.setAttribute("aria-label", t("shell.qs.title"));
    const box = document.createElement("div");
    box.className = "qs-box";
    const input = document.createElement("input");
    input.placeholder = t("chat.switcherHint");
    input.autocomplete = "off";
    input.spellcheck = false;
    input.setAttribute("role", "combobox");
    input.setAttribute("aria-label", t("shell.qs.title"));
    input.setAttribute("aria-autocomplete", "list");
    input.setAttribute("aria-expanded", "true");
    input.setAttribute("aria-controls", "qs-list");
    input.setAttribute("aria-describedby", "qs-help");
    const list = document.createElement("div");
    list.className = "qs-list";
    list.id = "qs-list";
    list.setAttribute("role", "listbox");
    list.setAttribute("aria-label", t("shell.qs.results"));
    const help = document.createElement("p");
    help.className = "qs-help";
    help.id = "qs-help";
    help.textContent = t("shell.qs.hint");
    const status = document.createElement("p");
    status.className = "sr-only";
    status.setAttribute("role", "status");
    box.append(input, list, help, status);
    qsOverlay.appendChild(box);
    qsOverlay.onclick = (e) => {
        if (e.target === qsOverlay) closeQS();
    };
    const mountedOverlay = qsOverlay;
    const dmScope = captureScope(readDMHistoryScope);
    const currentQuickSwitcher = () => qsOverlay === mountedOverlay && mountedOverlay.isConnected && dmHistoryScopeIsCurrent(dmScope);
    mountServerDialog(qsOverlay, {
        initialFocus: input,
        onClose: () => {
            if (qsOverlay === mountedOverlay) qsOverlay = null;
        },
    });

    let sel = 0;
    let matches = [];
    const renderList = () => {
        const q = input.value.trim();
        matches = items
            .filter((it) => q || !it.typed)
            .map((it) => ({ it, score: Math.max(qsScore(q, it.label.replace(/^[#@✉⚙👥🔍] /u, "")), conceptScore(q, it, qsScore)) }))
            .filter((x) => x.score >= 0)
            .sort((a, b) => b.score - a.score)
            .slice(0, 12)
            .map((x) => x.it);
        sel = Math.min(sel, Math.max(0, matches.length - 1));
        list.innerHTML = "";
        matches.forEach((it, i) => {
            const row = document.createElement("div");
            row.className = "qs-row" + (i === sel ? " sel" : "");
            row.id = `qs-option-${i}`;
            row.setAttribute("role", "option");
            row.setAttribute("aria-selected", String(i === sel));
            const l = document.createElement("span");
            l.textContent = it.label;
            const h = document.createElement("span");
            h.className = "qs-hint";
            h.textContent = it.hint;
            row.appendChild(l);
            row.appendChild(h);
            row.onmousedown = (e) => e.preventDefault(); // keep focus in the input
            row.onclick = () => {
                if (!currentQuickSwitcher()) return;
                closeQS();
                it.action();
            };
            list.appendChild(row);
        });
        if (matches.length) {
            input.setAttribute("aria-activedescendant", `qs-option-${sel}`);
            list.querySelector(".qs-row.sel")?.scrollIntoView({ block: "nearest" });
        } else input.removeAttribute("aria-activedescendant");
        status.textContent = matches.length ? t("shell.qs.count", { count: matches.length }) : t("shell.qs.empty", { query: q });
    };
    input.oninput = () => {
        sel = 0;
        renderList();
    };
    input.onkeydown = (e) => {
        e.stopPropagation();
        if (!currentQuickSwitcher()) return;
        if (e.key === "Escape") closeQS();
        if (e.key === "ArrowDown") {
            e.preventDefault();
            sel = Math.min(sel + 1, matches.length - 1);
            renderList();
        }
        if (e.key === "ArrowUp") {
            e.preventDefault();
            sel = Math.max(sel - 1, 0);
            renderList();
        }
        if (e.key === "Home" || e.key === "End") {
            if (!e.ctrlKey) return;
            e.preventDefault();
            sel = e.key === "Home" ? 0 : Math.max(0, matches.length - 1);
            renderList();
        }
        if (e.key === "Enter" && matches[sel]) {
            closeQS();
            matches[sel].action();
        }
    };
    renderList();
    input.focus();
    // Private groups come from the server; add them when the list arrives.
    const listGroups = app().ConversationForTab;
    if (typeof listGroups === "function") void Promise.resolve().then(() => listGroups(tabID, { action: "list" })).then((result) => {
        if (!currentQuickSwitcher() || generation !== st.serverGeneration) return;
        const me = sessionUserID(st);
        for (const group of result?.conversations || []) {
            if (!group?.id || group.members?.find((member) => member.unique_id === me)?.pending) continue;
            items.push({ label: "👥 " + (group.name || group.id), hint: t("shell.qs.kind.group"), concepts: ["group", "dm"], action: () => {
                toChat();
                void openConversationsAt(group.id);
            } });
        }
        renderList();
    }).catch(() => { /* Groups are optional; channels and people still work. */ });
}

// openNewDirectMessagePicker starts a direct message through the member
// picker: members online, contacts, open conversations and private-group
// members, told apart by server, short account ID, friend and channel; an
// account ID can still be pasted under "Advanced". An existing conversation
// with the chosen member is reopened rather than duplicated (openPM reuses
// the tab).
export function openNewDirectMessagePicker({ onPick = null } = {}) {
    const st = V().state;
    const generation = st.serverGeneration;
    const me = sessionUserID(st);
    const server = document.getElementById("server-name")?.textContent?.trim() || st.lastConnect?.addr || "";
    const groups = (() => { try { return listedPrivateGroups()?.groups || []; } catch { return []; } })();
    return openMemberPicker({
        title: t("picker.newMessageTitle"), hint: t("picker.newMessageHint"),
        current: () => generation === V().state.serverGeneration,
        candidates: () => buildMemberCandidates({
            clients: st.clients, contacts: st.settings?.contacts || [], conversations: directPeers().map(peer => ({ uid: peer.uid, name: peer.nick })),
            groups, blocked: st.settings?.blocked_users || [], me, channels: st.channels, server,
        }),
        onPick: entry => {
            if (generation !== V().state.serverGeneration) return;
            if (onPick) { onPick(entry); return; }
            window.__noxaFiles?.activateWorkspaceTab?.("chat");
            openPM(entry.uid, entry.name || "");
        },
    });
}

// The top bar's "Search or jump to…" field opens the same switcher.
export function openQuickSwitcher() {
    if (!document.getElementById("app")?.classList.contains("hidden")) openQS();
}

export { qsScore, closeQS, openQS };
