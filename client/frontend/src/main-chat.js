import { noteOverlayChat } from "./gaming-overlay.js";
import * as chatUI from "./chat-ui.js";
import { slowVoiceJoinSummary } from "./voice-join-timing.js";
import { imageDataURL, setSafeImage } from "./safe-media.js";
import { t } from "./i18n.js";
import { renderMember, cancelMemberVolumePreview } from "./workspace-ui.js";
import { $, trayUnread, state, announceLive, refreshPermissions } from "./main.js";

// ---------------------------------------------------------------------------
// Incoming voice whispers (32/33)
// ---------------------------------------------------------------------------

// activeWhisperers holds the senders currently whispering to me: the signal
// repeats (it rides every speaking transition), so notifying on the rising
// edge only keeps one burst to one sound + flash.
const activeWhisperers = new Set();

// setWhisperActive records a whisper start/stop from the server's receive-side
// whisper signal and fires the notification on the rising edge (32).
function setWhisperActive(clientID, uniqueID, nickname, active) {
    const key = clientID || uniqueID;
    if (!key) return;
    if (clientID === state.myClientID || (uniqueID && uniqueID === state.myUniqueID)) return;
    if (!active) {
        activeWhisperers.delete(key);
        return;
    }
    if (activeWhisperers.has(key)) return;
    activeWhisperers.add(key);
    onWhisperReceived(clientID, uniqueID, nickname);
}

// onWhisperReceived plays the whisper sound and flashes the taskbar through
// the notification matrix (32), and remembers the sender so the whisper-reply
// hotkey has a target (33).
function onWhisperReceived(clientID, uniqueID, nickname) {
    const c = state.clients.find((x) => x.client_id === clientID) ||
        state.clients.find((x) => x.unique_id === uniqueID);
    const uid = uniqueID || c?.unique_id || "";
    // (317) blocked users stay silent here too.
    if (uid && (state.settings?.blocked_users || []).includes(uid)) return;
    if (uid) state.lastWhispererUID = uid;
    const who = nickname || c?.nickname || uid || clientID || t("runtime.someone");
    trayMention();
    window.__noxaNotify?.notify("whisper", t("runtime.whispering", { name: who }),
        { uid, className: "messages", kind: "warn", noSound: !state.settings?.whisper_sound });
}

// (290) trayMention badges the tray for something directed at me in the ACTIVE
// tab — the backend only counts background tabs, whose frames it relays. A
// focused window means the user is already looking at it.
function trayMention() {
    if (document.hasFocus()) return;
    window.go.main.App.TrayMention();
}

// ---------------------------------------------------------------------------
// Avatars
// ---------------------------------------------------------------------------

async function fetchAvatar(uniqueID) {
    if (!uniqueID || state.avatars.has(uniqueID) || state.avatarPending.has(uniqueID)) return;
    const generation = state.serverGeneration;
    state.avatarPending.add(uniqueID);
    try {
        const data = await window.go.main.App.GetAvatarForTab(state.activeTabID, uniqueID);
        if (generation !== state.serverGeneration) return;
        state.avatars.set(uniqueID, imageDataURL(data));
    } catch {
        if (generation !== state.serverGeneration) return;
        state.avatars.set(uniqueID, null);
    } finally {
        if (generation === state.serverGeneration) state.avatarPending.delete(uniqueID);
    }
    document.querySelectorAll(`.avatar[data-uid="${CSS.escape(uniqueID)}"]`).forEach((el) => {
        const url = state.avatars.get(uniqueID);
        if (url) setSafeImage(el, url, { avatar: true });
    });
    renderClientCard();
}

// ---------------------------------------------------------------------------
// Client card (details pane)
// ---------------------------------------------------------------------------

function renderClientCard() {
    renderMember();
    void refreshPermissions();
}

// The inspector is contextual: keep the workspace wide until the user selects
// somebody or explicitly asks for server/permission details. At narrower
// widths CSS presents the same panel as a drawer instead of shrinking chat.
function setDetailsOpen(open) {
    if (!open) cancelMemberVolumePreview();
    const details = $("details");
    const toggle = $("details-toggle");
    const restoreFocus = !open && details.contains(document.activeElement);
    document.body.classList.toggle("details-collapsed", !open);
    details.setAttribute("aria-hidden", String(!open));
    toggle.setAttribute("aria-expanded", String(open));
    if (restoreFocus) toggle.focus();
}

// ---------------------------------------------------------------------------
// Chat
// ---------------------------------------------------------------------------

function addChat(d) {
    // (317) blocked users' messages are hidden.
    if (d.from_unique_id && (state.settings?.blocked_users || []).includes(d.from_unique_id)) {
        return;
    }
    // File logging per scope (Chat setting) — kept from the pre-5b renderer.
    const scope = d.direct || d.e2e ? (d.offline ? "dm · offline" : "dm") : (d.channel_id ? "channel" : "chat");
    const s = state.settings;
    if (s) {
        const line = `[${scope}] ${d.from}: ${d.text}`;
        if ((scope === "channel" && s.log_channel_chat) ||
            (scope.startsWith("dm") && s.log_private_chat) ||
            (scope === "chat" && s.log_server_chat)) {
            window.go.main.App.LogChat(line);
        }
    }
    // Rendering, tabs, notification classification, badges, and receipts live
    // in chat-ui.js. Only a successfully routed E2EE message is a DM; global
    // chat also has no channel_id and must never enter the direct path.
    const result = chatUI.addChat(d);
    window.__noxaFullscreen?.chatMessage(d, result); // design 45 fullscreen chat peek / quick reply
    // In-game overlay chat peek (opt-in); it applies the notification rules.
    if (result?.added) noteOverlayChat(d);
    // A message rendered into the open chat is unseen while the window is
    // unfocused (hidden to tray, minimized, or behind another window).
    if (result?.live && !state.replayingTabID && !document.hasFocus()) trayUnread.noteUnseen();
    if (result?.incomingDM) {
        // Track the last DM sender for the Ctrl+R whisper-reply hotkey (33).
        if (d.from_client_id) {
            const sender = state.clients.find((c) => c.client_id === d.from_client_id);
            if (sender) state.lastWhispererUID = sender.unique_id;
        }
        trayMention(); // (290)
    }
    if (result?.announcement) announceLive(result.announcement);
}

// A join that took 3 s or longer leaves one line saying where the time went.
function reportSlowVoiceJoin() {
    const detail = slowVoiceJoinSummary();
    if (detail) sysMsg(t("voice.joinTiming", { detail }));
}

function sysMsg(text) {
    const log = $("chat-log");
    const el = document.createElement("div");
    el.className = "msg sys";
    el.textContent = "— " + text + " —";
    log.appendChild(el);
    log.scrollTop = log.scrollHeight;
}

function setDirectTargetVisible(visible) {
    $("chat-target-picker").classList.toggle("hidden", !visible);
    if (visible) renderDirectTargets();
    else hideDirectTargets();
}

function directTargetClients(filter = "") {
    const needle = filter.trim().toLowerCase();
    return state.clients
        .filter((client) => client.client_id !== state.myClientID && client.unique_id)
        .filter((client) => !needle || `${client.nickname || ""} ${client.unique_id}`.toLowerCase().includes(needle))
        .sort((a, b) => {
            const aHere = a.channel_id === state.myChannelID ? 0 : 1;
            const bHere = b.channel_id === state.myChannelID ? 0 : 1;
            return aHere - bHere || (a.nickname || a.unique_id).localeCompare(b.nickname || b.unique_id);
        });
}

function hideDirectTargets() {
    $("chat-target-options").classList.add("hidden");
    $("chat-target").setAttribute("aria-expanded", "false");
}

function renderDirectTargets(show = false) {
    const input = $("chat-target");
    const options = $("chat-target-options");
    const clients = directTargetClients(input.value);
    options.innerHTML = "";
    if (clients.length === 0) {
        const empty = document.createElement("div");
        empty.className = "target-empty";
        empty.textContent = state.clients.length > 1 ? t("runtime.noMatchingMembers") : t("runtime.noOtherMembers");
        options.appendChild(empty);
    }
    for (const client of clients) {
        const option = document.createElement("button");
        option.type = "button";
        option.className = "target-option" + (client.channel_id === state.myChannelID ? " same-channel" : "");
        option.setAttribute("role", "option");
        option.innerHTML = `<span class="target-option-dot" aria-hidden="true"></span><span class="target-option-copy"><strong></strong></span>`;
        option.querySelector("strong").textContent = client.nickname || t("chat.unknownMember");
        // Keep the search field focused until selection; its blur/change would
        // otherwise open a DM for the search text and rebuild this option.
        option.onpointerdown = (event) => event.preventDefault();
        option.onclick = () => {
            hideDirectTargets();
            chatUI.openPM(client.unique_id, client.nickname);
            $("chat-text").focus();
        };
        options.appendChild(option);
    }
    if (show && !$("chat-target-picker").classList.contains("hidden")) {
        options.classList.remove("hidden");
        input.setAttribute("aria-expanded", "true");
    }
}

async function sendChat() {
    // Rich send flow (reply prefix, staged file uploads, DM tabs) is in
    // chat-ui.js (wave 5b); this wrapper keeps the __noxa export stable.
    await chatUI.sendMessage();
}

export { activeWhisperers, setWhisperActive, fetchAvatar, renderClientCard, setDetailsOpen, addChat, reportSlowVoiceJoin, sysMsg, setDirectTargetVisible, hideDirectTargets, renderDirectTargets, sendChat };
