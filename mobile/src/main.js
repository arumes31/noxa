import { installViewport } from "./ui/viewport.js";
import { initInstallPrompt, renderInstallPrompt } from "./ui/install-prompt.js";
// main.js — boots the mobile web app: server info, stored device, router.
import "./styles.css";
import "./themes.css";
import { installLogger } from "./core/log.js";
import "./ui/appearance.js";
import { app, connect, flushNow, loadDevice, loadInfo, markRead, retryConnect, retryStart } from "./app.js";
import { get as setting, set as setSettings } from "./core/settings.js";
import { parseLinkFragment } from "./core/device.js";
import { inviteFromLocation, setPendingInvite } from "./core/invite.js";
import { t, lang } from "./i18n.js";
import { h, sheet, toast } from "./ui/dom.js";
import { afterRoute, onWideChange, screenRoot } from "./ui/layout.js";
import { holdUpdates, updatePolicy, updatesHeld } from "./core/update-policy.js";
import "./ui/call-waiting.js";

// Each screen is its own chunk, so Connect and Home load without the rest.
const screens = {
    connect: () => import("./ui/connect.js"),
    home: () => import("./ui/home.js"),
    "new-chat": () => import("./ui/new-chat.js"),
    "new-group": () => import("./ui/new-group.js"),
    servers: () => import("./ui/servers.js"),
    chat: () => import("./ui/chat.js"),
    dm: () => import("./ui/dm.js"),
    call: () => import("./ui/call.js"),
    group: () => import("./ui/group.js"),
    voice: () => import("./ui/voice.js"),
    you: () => import("./ui/you.js"),
    admin: () => import("./ui/admin.js"),
    invite: () => import("./ui/invite.js"),
    "server-info": () => import("./ui/server-tools.js"),
    members: () => import("./ui/members.js"),
    activity: () => import("./ui/activity.js"),
    files: () => import("./ui/files.js"),
    diagnostics: () => import("./ui/diagnostics.js"),
    share: () => import("./ui/share.js"),
    search: () => import("./ui/global-search.js"),
    inbox: () => import("./ui/inbox.js"),
    saved: () => import("./ui/saved.js"),
    threads: () => import("./ui/threads.js"),
    thread: () => import("./ui/threads.js"),
};

installLogger();
document.documentElement.lang = lang();
const appRoot = document.getElementById("app");
// Screens render here: #app on phones, the wide shell's centre on tablets.
let root = appRoot;
installViewport();
initInstallPrompt();
let cleanup = null;

let routeToken = 0;

async function route() {
    cleanup?.();
    cleanup = null;
    const token = ++routeToken;
    root = screenRoot(appRoot, !!app.session);
    if (!app.session) {
        app.viewing = null;
        try {
            const { renderConnect } = await screens.connect();
            if (token === routeToken) cleanup = renderConnect(root, { onSignedIn });
        } catch {
            if (token === routeToken) showRouteLoadFailure();
        }
        return;
    }
    let [, screen = "home", ...rest] = location.hash.split("/");
    let arg = "";
    try { arg = decodeURIComponent(rest.join("/")); } catch { arg = ""; }
    if (!screens[screen] || screen === "connect") screen = "home";
    if ((screen === "dm" || screen === "call" || screen === "group" || screen === "threads" || screen === "thread") && !arg) screen = "home";
    app.viewing = null;
    if (screen === "chat") app.viewing = `channel:${Number(arg) || 0}`;
    if (screen === "dm") app.viewing = `dm:${arg}`;
    if (screen === "group") app.viewing = `conversation:${arg}`;
    if (app.viewing) markRead(app.viewing);
    let module;
    try {
        module = await screens[screen]();
    } catch (error) {
        // A deploy may have removed a lazy chunk. Offer explicit recovery;
        // never leave the previous screen's controls under the new route.
        if (token === routeToken) showRouteLoadFailure();
        return;
    }
    if (token !== routeToken) return;
    switch (screen) {
        case "new-group": cleanup = module.renderNewGroup(root); break;
        case "new-chat": cleanup = module.renderNewChat(root); break;
        case "servers": module.renderServers(root); break;
        case "chat": cleanup = module.renderChat(root, Number(arg) || 0); break;
        case "dm": cleanup = module.renderDM(root, arg); break;
        case "call": cleanup = module.renderCall(root, arg); break;
        case "group": cleanup = module.renderGroup(root, arg); break;
        case "voice": cleanup = module.renderVoice(root); break;
        case "admin": cleanup = module.renderAdmin(root, arg) || null; break;
        case "invite": module.renderInvite(root, arg); break;
        case "server-info": cleanup = module.renderServerInfo(root); break;
        case "you": cleanup = module.renderYou(root); break;
        case "members": cleanup = module.renderMembers(root, Number(arg) || 0); break;
        case "activity": cleanup = module.renderActivity(root); break;
        case "files": cleanup = module.renderFiles(root, Number(arg) || 0); break;
        case "diagnostics": cleanup = module.renderDiagnostics(root); break;
        case "share": cleanup = module.renderShare(root); break;
        case "search": cleanup = module.renderSearch(root); break;
        case "inbox": cleanup = module.renderInbox(root); break;
        case "saved": cleanup = module.renderSaved(root); break;
        case "threads": cleanup = module.renderThreads(root, arg); break;
        case "thread": cleanup = module.renderThread(root, arg); break;
        default: module.renderHome(root);
    }
    afterRoute(screen, arg);
    renderBanner();
}

function onSignedIn({ offerPasskey: offer } = {}) {
    if (!location.hash || location.hash === "#/") location.hash = "#/home";
    else route();
    if (offer) screens.you().then(module => module.offerPasskey());
}

function renderBanner() {
    renderInstallPrompt(root);
    document.querySelector(".banner:not(.banner-update)")?.remove();
    const waiting = app.outboxWaiting ? ` · ${t("outbox.count", { count: app.outboxWaiting })}` : "";
    if (app.session && !app.online) root.prepend(h("div", { class: "banner", role: "status" }, t("offline.banner") + waiting));
}

// Re-render screens that list live state when the session changes.
let sessions = 0;
app.addEventListener("session", event => {
    const session = event.detail;
    // After a reconnect the screen must use the new session.
    if (sessions++ > 0) route();
    import("./ui/account.js").then(account => account.startSession(session));
    for (const type of ["snapshot", "subscriptions"]) {
        session.addEventListener(type, () => {
            const screen = location.hash.split("/")[1] || "home";
            if (screen === "home" || screen === "servers" || (screen === "voice" && !app.voice?.active)) route();
        });
    }
    session.addEventListener("messages", () => {
        if ((location.hash.split("/")[1] || "home") === "home") route();
    });
});
app.addEventListener("reminders", () => {
    if ((location.hash.split("/")[1] || "home") === "home") route();
});
app.addEventListener("groups", () => {
    if ((location.hash.split("/")[1] || "home") === "home") route();
});
app.addEventListener("dm", () => {
    if ((location.hash.split("/")[1] || "home") === "home") route();
});
app.addEventListener("unread", () => {
    const screen = location.hash.split("/")[1] || "home";
    if (screen === "home" || screen === "servers") route();
});
app.addEventListener("online", renderBanner);
app.addEventListener("disconnected", route);
app.addEventListener("account", () => { if ((location.hash.split("/")[1] || "home") === "home") route(); });
// The call bar follows voice state on the other screens.
// The call bar also follows private calls.
app.addEventListener("call", () => {
    const screen = location.hash.split("/")[1] || "home";
    if (screen === "call") return;
    const bottom = document.querySelector(".nav")?.closest(".bottom") || document.querySelector(".nav");
    if (bottom) import("./ui/common.js").then(({ nav }) => bottom.replaceWith(nav(screen)));
});
let voiceWasActive = false;
app.addEventListener("voice", () => {
    const screen = location.hash.split("/")[1] || "home";
    const active = !!app.voice?.active;
    const switched = active !== voiceWasActive;
    voiceWasActive = active;
    if (screen === "voice") {
        // Joining or leaving swaps the channel list and the room.
        if (switched) route();
        return;
    }
    const bar = document.querySelector(".call-bar");
    if (bar && active && !switched) {
        // Speaking and mute change often; update the bar in place.
        import("./ui/common.js").then(({ updateCallBar }) => updateCallBar(bar));
        return;
    }
    const bottom = document.querySelector(".nav")?.closest(".bottom") || document.querySelector(".nav");
    if (!bottom) return;
    import("./ui/common.js").then(({ nav }) => bottom.replaceWith(nav(screen)));
});
app.addEventListener("outbox", renderBanner);
// A tapped notification opens its conversation in the running app.
navigator.serviceWorker?.addEventListener("message", event => {
    if (event.data?.type === "flush-outbox") {
        flushNow().catch(() => {});
        return;
    }
    // "Reply" or "Mark as read" on a notification while the app is open.
    if (event.data?.type === "notification-action" && typeof event.data.tag === "string") {
        if (event.data.tag.includes(":")) markRead(event.data.tag);
        if (event.data.flush) flushNow().catch(() => {});
        return;
    }
    if (event.data?.type !== "open" || typeof event.data.url !== "string") return;
    const url = new URL(event.data.url, location.origin);
    if (url.origin === location.origin && url.pathname.startsWith("/app/")) location.hash = url.hash || "#/home";
});
// The secure-messaging upgrade is explained once per browser profile.
app.addEventListener("secure-messaging", () => {
    let seen = false;
    try { seen = !!setting("secureMessagingNoticeSeen"); } catch { /* storage blocked: show it */ }
    if (seen) return;
    try { setSettings({ secureMessagingNoticeSeen: true }); } catch { /* best effort */ }
    Promise.resolve(sheet(t("secure.noticeTitle"), t("secure.noticeBody"), [{ label: t("common.close"), value: null, primary: true }])).catch(() => {});
});
// A device that the server hides is told at once, not only on the device page.
app.addEventListener("session", event => {
    import("./ui/devices.js").then(devices => devices.warnHidden(event.detail)).catch(() => {});
});
// Without this, incoming secure messages would wait on the server unnoticed.
app.addEventListener("secure-store-full", () => toast(t("secure.storeFull"), "warn"));
function showSignInFailure(error) {
    import("./ui/account.js").then(account => toast(account.signInMessage(error), "warn"));
}
// The reconnect loop met a refusal that waiting cannot fix and stopped.
app.addEventListener("refused", event => showSignInFailure(event.detail));
app.addEventListener("signedout", () => {
    toast(t("signin.revoked"), "warn");
    route();
});
window.addEventListener("hashchange", route);
onWideChange(() => route());

function showRouteLoadFailure() {
    root.replaceChildren(h("section", { class: "screen" },
        h("div", { class: "screen-body", role: "alert" },
            h("p", { class: "hint" }, t("update.loadFailed")),
            h("button", { class: "btn btn-primary", type: "button", onclick: async event => {
                event.currentTarget.disabled = true;
                try {
                    const registration = await navigator.serviceWorker?.getRegistration("/app/");
                    registration?.waiting?.postMessage("activate-update");
                } catch { /* Reload still works without service-worker access. */ }
                location.reload();
            } }, t("update.reloadPage")))));
}

// Unsent text in any field also holds a quiet reload back, so a draft is never thrown away.
const DRAFT_FIELDS = "textarea, [contenteditable]:not([contenteditable=false]), "
    + "input:not([type=checkbox], [type=radio], [type=range], [type=hidden], [type=button], [type=submit], [type=reset], [type=file], [type=color], [type=image])";
const hasDraft = () => [...document.querySelectorAll(DRAFT_FIELDS)]
    .some(field => (field.value ?? field.textContent).trim() !== "");
const inVoice = () => !!(app.voice?.active || app.calls?.active) || hasDraft() || updatesHeld();

/** Activates the waiting service worker, then reloads into the new version.
 * Automatic updates (auto) step back if a call or draft started meanwhile. */
async function applyUpdate({ auto = false } = {}) {
    try {
        const registration = await navigator.serviceWorker?.getRegistration("/app/");
        const waiting = registration?.waiting;
        if (waiting) {
            // Reload once the new worker controls the page, so the reload is served by it.
            const switched = new Promise(resolve => {
                navigator.serviceWorker.addEventListener("controllerchange", resolve, { once: true });
                setTimeout(resolve, 3000);
            });
            waiting.postMessage("activate-update");
            await switched;
        }
    } catch { /* Reload still works without service-worker access. */ }
    if (auto && inVoice()) {
        if (!pendingUpdate.ready()) showUpdateBanner(t("update.ready"));
        return;
    }
    location.reload();
}

const pendingUpdate = updatePolicy({ inVoice, reload: () => applyUpdate({ auto: true }) });
app.addEventListener("voice", () => pendingUpdate.check());
app.addEventListener("call", () => pendingUpdate.check());
for (const type of ["input", "focusout", "visibilitychange"]) document.addEventListener(type, () => pendingUpdate.check());

/** A persistent banner with an Update button (tap = activate + reload). */
function showUpdateBanner(message) {
    if (document.querySelector(".banner-update")) return;
    const bar = h("div", { class: "banner banner-update", role: "alert" }, message, " ",
        h("button", { class: "btn", onclick: event => {
            event.currentTarget.disabled = true;
            applyUpdate();
        } }, t("update.reload")));
    document.body.prepend(bar);
}

async function registerServiceWorker() {
    if (!("serviceWorker" in navigator) || location.protocol !== "https:") return;
    try {
        const registration = await navigator.serviceWorker.register("/app/sw.js", { scope: "/app/" });
        registration.addEventListener("updatefound", () => {
            const worker = registration.installing;
            worker?.addEventListener("statechange", () => {
                if (worker.state === "installed" && navigator.serviceWorker.controller) {
                    // Outside voice the update applies quietly; resume-v1 restores the session.
                    if (!pendingUpdate.ready()) showUpdateBanner(t("update.ready"));
                }
            });
        });
    } catch {
        // The app works without offline support.
    }
}

// The control protocol this build speaks (internal/web.ProtocolVersion).
const PROTOCOL_VERSION = 1;
const FORCED_RELOAD_KEY = "noxa-update-required-reload";

/**
 * A cached older app met a newer server: it cannot work, so it reloads at
 * once, even in voice. A second mismatch right after that reload (stale
 * bundle) falls back to the banner instead of a reload loop.
 * Returns true when a reload is under way.
 */
async function updateRequired() {
    let recent = false;
    try {
        recent = Date.now() - Number(sessionStorage.getItem(FORCED_RELOAD_KEY) || 0) < 60000;
        if (!recent) sessionStorage.setItem(FORCED_RELOAD_KEY, String(Date.now()));
    } catch { /* Without storage, the banner is the safe choice. */ recent = true; }
    if (recent) {
        showUpdateBanner(t("update.required"));
        return false;
    }
    try {
        const registration = await navigator.serviceWorker?.getRegistration("/app/");
        await registration?.update();
        // update() can resolve while the new worker is still installing.
        const worker = registration?.installing;
        if (worker) await new Promise(resolve => {
            worker.addEventListener("statechange", () => { if (worker.state !== "installing") resolve(); });
            setTimeout(resolve, 10000);
        });
    } catch { /* Reload still fetches the current bundle from the network. */ }
    await applyUpdate();
    return true;
}

async function boot() {
    try {
        await loadInfo();
    } catch (error) {
        root.replaceChildren(h("main", { class: "connect" }, h("p", { class: "error" }, t("common.error", { error: error.message }))));
        // Opened without network from the cached shell: start again when it returns.
        retryStart(boot);
        return;
    }
    registerServiceWorker();
    // Stop before the invite or link fragment is consumed, so the reload keeps it.
    if (app.info.protocol_version !== PROTOCOL_VERSION && await updateRequired()) return;
    // An invitation waits for the session; its token must not stay in the URL.
    const invite = inviteFromLocation();
    if (invite) {
        setPendingInvite(invite);
        history.replaceState(null, "", "/app/");
    }
    const link = location.pathname === "/link" ? parseLinkFragment(location.hash) : null;
    if (link?.outdated) {
        history.replaceState(null, "", "/app/");
        await sheet(t("link.outdatedTitle"), t("link.outdated"), [{ label: t("common.close"), value: null, primary: true }]);
    } else if (link) {
        // The secret must not linger in history or be re-claimed on reload.
        history.replaceState(null, "", "/app/");
        // Nothing is claimed until the user confirms, naming the stored
        // account the link would replace. An unreadable stored identity
        // must not block re-linking.
        // The link now lives only in memory: no automatic update reload until it is decided.
        const releaseUpdates = holdUpdates();
        try {
            await loadDevice().catch(() => null);
            const { confirmLink, runLink } = await screens.connect();
            const current = app.identity ? (app.meta.nickname || app.meta.uniqueID || "?") : "";
            if (await confirmLink(root, { current })) {
                await runLink(root, link, { onSignedIn });
                return;
            }
        } finally {
            releaseUpdates();
        }
    }
    await loadDevice();
    if (app.identity && (app.meta.linked || (app.meta.guest && app.info.guest_login && !app.info.server_password_required))) {
        try {
            await connect();
        } catch (error) {
            if (!error.revoked) showSignInFailure(error);
            // A restarting or busy server is retried in the background; the
            // first session does not route by itself.
            if (retryConnect(error)) app.addEventListener("session", () => onSignedIn(), { once: true });
        }
    }
    route();
}

boot();
