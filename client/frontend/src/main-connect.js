import { joinChannelLocally } from "./local-join-intent.js";
import { updateStartupBlocked } from "./update-transition.js";
import { parseChannelInvite } from "./channel-invite-links.js";
import { connectFailureIsDefinitive, loginFailure } from './login-errors.js';
import { notePresenceRestored } from './channel-presence.js';
import { quietRestore } from './update-announcement.js';
import { reconnectAutoCheck, recommendedUpdateCheck } from "./updater.js";
import { showConnectSplash } from "./connect-splash.js";
import { playEvent, playAlert, clearSpeech } from "./sounds.js";
import * as chatUI from "./chat-ui.js";
import { t } from "./i18n.js";
import { extractPresentedFingerprint } from "./security.js";
import { mountServerDialog } from "./modal.js";
import { $, state, startQualitySampler, toast, loginFeedback, loginMemory, showLogin, showWorkspace, reconnectGeneration, shutdownNotice, tabReconnects, connectionOverlay, applyWhisperSettings, refreshPermissions } from "./main.js";
import { noteActivity } from "./main-session.js";
import { sysMsg } from "./main-chat.js";

async function connectFromLogin() {
    if (updateStartupBlocked()) return;
    const submit = $("login-connect");
    if (submit.disabled) return;
    loginFeedback.clear();
    if (!$("login-addr").value.trim()) { loginFeedback.show("server address is required"); return; }
    if (!$("login-nick").value.trim()) { loginFeedback.show("nickname is required"); return; }
    const invitation = parseChannelInvite($("login-addr").value.trim());
    if ($("login-addr").value.trim().startsWith("noxa://") && !invitation) { loginFeedback.show(t("midnight.inviteInvalid")); return; }
    const label = $("login-connect-label");
    const submitLabel = label.textContent;
    submit.disabled = true;
    label.textContent = t("login.connecting");
    document.querySelector(".login-card").setAttribute("aria-busy", "true");
    const addr = invitation?.address || $("login-addr").value.trim();
    const nick = $("login-nick").value.trim();
    const displayName = $("login-display-name").value.trim();
    // C04: the comet draws the mark while this login connects to `addr`.
    const splash = showConnectSplash(addr);
    // The new connection activates its own tab before the native call returns.
    // Keep its animation, but dismiss it for an unrelated tab activation.
    const previousTabIDs = new Set([...document.querySelectorAll("#server-tabs .srv-tab")].map(tab => tab.dataset.tabId));
    let resetRevision = 0, loginPending = true;
    const stopSplashOnTabReset = window.runtime.EventsOn("tab_reset", async tabID => {
        const revision = ++resetRevision;
        const active = await activeTabInfo();
        if (!loginPending || revision !== resetRevision) return;
        if (!active || active.id !== tabID || previousTabIDs.has(tabID) ||
            active.addr !== addr || active.nickname !== nick) splash.finish(false);
    });
    let connected = false;
    const pw = $("login-accountpw").value;
    const spw = $("login-serverpw").value;
    // A bridge call can outlive a tab switch. Only the tab/generation that
    // initiated this login may announce its eventual failure.
    const requestServerGeneration = state.serverGeneration;
    const requestTabID = state.activeTabID;
    const sameForm = loginFeedback.snapshot();
    const currentAttempt = () => requestServerGeneration === state.serverGeneration && requestTabID === state.activeTabID && sameForm();
    const playCurrentConnectionFailure = () => {
        if (currentAttempt()) {
            playEvent("connection_failed");
        }
    };
    $("login-error").textContent = "";
    // Forward the originating bookmark independently of login/display names,
    // unless the dialog was retargeted since.
    const bookmark = state.pendingBookmark?.addr === addr ? state.pendingBookmark.name : "";
    try {
        const loginRequest = await loginMemory.request();
        const { error: err, tabID, warning } = loginRequest
            ? normalizeConnectResult(await window.go.main.App.ConnectLogin({ ...loginRequest, addr, bookmark, ...(invitation ? { use_saved_account: false, use_saved_server: false } : {}) }))
            : await connectBookmarkTabWithID(bookmark, addr, nick, pw, spw, displayName);
        if (err) {
            if (!currentAttempt()) return;
            // (4a) TOFU fingerprint mismatch: prominent warning + explicit
            // trust action — never silently accepted.
            if (err.startsWith("tls fingerprint mismatch")) {
                playCurrentConnectionFailure();
                showFingerprintWarning(addr, err);
                return;
            }
            playCurrentConnectionFailure();
            loginFeedback.show(err, { ...loginRequest, displayName });
            return;
        }
        // (334) consumed: lastConnect carries the name for reconnects from
        // here on. Clearing only on success keeps the retry after a rejected
        // password identifiable.
        state.pendingBookmark = null;
        if ($("login-addr").value.trim() === addr && $("login-nick").value.trim() === nick &&
            $("login-accountpw").value === pw) $("login-accountpw").value = "";
        const connection = { addr, nick, pw, spw, bookmark, displayName };
        if (loginRequest) {
            connection.savedAccount = loginRequest.use_saved_account;
            connection.savedServer = loginRequest.use_saved_server;
            loginMemory.connected(loginRequest);
        }
        const ownsActiveTab = await rememberTabConnect(connection, null, tabID);
        if (!ownsActiveTab) return;
        const finalizationGeneration = state.serverGeneration;
        const sessionGeneration = state.sessionGeneration;
        // A legacy binding has no tab ID, so retain the direct warning path.
        // Current bindings check the exact tab from tabs.js after activation.
        const clockWarning = tabID ? "" : await certificateClockWarning(addr);
        state.reconnectAttempts = 0;
        let session;
        try {
            session = await window.go.main.App.SessionInfoForTab(tabID);
        } catch { return; }
        if (state.serverGeneration !== finalizationGeneration) return;
        if (!await tabIsActive(tabID)) return;
        if (state.serverGeneration !== finalizationGeneration || state.sessionGeneration !== sessionGeneration || !session.connected) return;
        state.myNickname = session.nickname || displayName || nick;
        state.myClientID = session.client_id;
        connectionOverlay.confirmed(state.activeTabID, finalizationGeneration, sessionGeneration, session);
        state.isGuest = session.is_guest;
        state.authorizationModel = session.authorization_model || "";
        $("conn-pill").textContent = addr;
        $("conn-pill").classList.add("up");
        $("conn-lock").classList.remove("hidden");
        showWorkspace();
        connected = true;
        void window.__noxaMobile?.refresh();
        refreshPermissions();
        applyWhisperSettings();
        chatUI.onConnect(); // (133) MOTD + myUniqueID for mentions/own-msgs
        window.__noxaFiles.loadServerIcon(); // (270) server icon in the sidebar
        window.__noxaSocial.refreshNews(); // (313) server news pane
        startQualitySampler(); // (333) connection quality pill
        noteActivity(); // (308) auto-away timer starts at connect
        playEvent("connection_connected");
        // (4a) surface the connection security as an info line.
        if (session.security) sysMsg(t("runtime.connected", { security: session.security }));
        warnCertificateClock(clockWarning, addr);
        if (warning) toast(warning, "warn");
        if (invitation) {
            try {
                await window.go.main.App.ChannelInviteForTab(tabID, { action: "resolve", channel_id: invitation.channelID, token: invitation.token });
                if (!await tabIsActive(tabID)) return;
                if (state.serverGeneration !== finalizationGeneration || state.sessionGeneration !== sessionGeneration) return;
                const error = await joinChannelLocally(tabID, invitation.channelID);
                if (error) throw new Error(error);
            } catch { if (state.serverGeneration === finalizationGeneration) toast(t("midnight.inviteJoinFailed"), "warn"); }
        }
    } catch (e) {
        playCurrentConnectionFailure();
        if (currentAttempt()) loginFeedback.show(e, { displayName });
    } finally {
        loginPending = false;
        stopSplashOnTabReset?.();
        splash.finish(connected);
        submit.disabled = false;
        label.textContent = submitLabel;
        document.querySelector(".login-card").removeAttribute("aria-busy");
    }
}

// showFingerprintWarning displays the TOFU mismatch dialog (4a): the server
// certificate changed since the pinned fingerprint — possible MITM. The user
// may explicitly trust the new fingerprint, which updates known_servers.json
// and retries the connect.
async function showFingerprintWarning(addr, detail) {
    const presented = extractPresentedFingerprint(detail);
    const overlay = document.createElement("div");
    overlay.className = "dlg-overlay";
    overlay.innerHTML = `
        <div class="dlg share-dlg fp-warn">
            <h3></h3>
            <p class="dlg-text fp-explanation"></p>
            <p class="dlg-text mono fp-detail"></p>
            <div class="dlg-buttons">
                <button class="dlg-cancel"></button>
                <button class="dlg-ok danger-btn"></button>
            </div>
        </div>`;
    overlay.querySelector("h3").textContent = t("runtime.certificateTitle");
    overlay.querySelector(".fp-explanation").textContent = t("runtime.certificateHelp", { server: addr });
    overlay.querySelector(".dlg-cancel").textContent = t("runtime.abort");
    overlay.querySelector(".dlg-ok").textContent = t("runtime.trustNew");
    overlay.querySelector(".fp-detail").textContent = detail;
    overlay.querySelector(".dlg-cancel").onclick = () => overlay.remove();
    overlay.querySelector(".dlg-ok").onclick = async () => {
        if (!presented) {
            overlay.remove();
            $("login-error").textContent = t("runtime.trustInvalid");
            return;
        }
        const err = await window.go.main.App.TrustServerFingerprint(addr, presented);
        overlay.remove();
        if (err) {
            $("login-error").textContent = t("runtime.trustFailed", { error: err });
            return;
        }
        connectFromLogin();
    };
    mountServerDialog(overlay, { initialFocus: ".dlg-cancel" });
}

function normalizeConnectResult(result) {
    if (typeof result === "string") return { tabID: "", error: result };
    return {
        tabID: String(result?.tab_id || ""),
        error: String(result?.error || ""),
        warning: String(result?.warning || ""),
    };
}

async function connectBookmarkTabWithID(bookmark, addr, nick, pw, spw, displayName = "") {
    if (displayName) {
        const named = window.go.main.App.ConnectNamedBookmarkTabWithID;
        if (typeof named !== "function") throw new Error(t("menu.displayNameUnavailable"));
        return normalizeConnectResult(await named(bookmark, addr, nick, displayName, pw, spw));
    }
    const method = window.go.main.App.ConnectBookmarkTabWithID;
    if (typeof method === "function") {
        return normalizeConnectResult(await method(bookmark, addr, nick, pw, spw));
    }
    return normalizeConnectResult(
        await window.go.main.App.ConnectBookmarkTab(bookmark, addr, nick, pw, spw));
}

async function activeTabInfo() {
    try {
        return (await window.go.main.App.ListTabs()).find((tab) => tab.active) || null;
    } catch {
        return null;
    }
}

async function tabIsActive(tabID) {
    if (!tabID) return true; // compatibility with pre-tab-ID bindings
    if (state.activeTabID && state.activeTabID !== tabID) return false;
    const active = await activeTabInfo();
    if (state.activeTabID && state.activeTabID !== tabID) return false;
    return active?.id === tabID;
}

async function certificateClockWarning(expectedAddr = "", expectedTabID = "") {
    const generation = state.serverGeneration;
    try {
        if (expectedTabID && !await tabIsActive(expectedTabID)) return "";
        const warning = String(await window.go.main.App.CertificateClockWarning() || "").trim();
        if (!expectedAddr && !expectedTabID) return warning;
        // If the user switched tabs while the bridge call was pending, do not
        // attribute the active tab's certificate warning to this server.
        const active = await activeTabInfo();
        if (generation !== state.serverGeneration) return "";
        if (expectedTabID && active?.id !== expectedTabID) return "";
        return active?.addr && expectedAddr && active.addr !== expectedAddr ? "" : warning;
    } catch {
        return "";
    }
}

function warnCertificateClock(warning, addr) {
    if (!warning) return;
    const context = addr ? t("runtime.clockWarningFor", { server: addr }) : t("runtime.clockWarning");
    sysMsg(context + warning);
    toast(context + warning, "warn", "alert");
}

const clockCheckedTabs = new Set();

async function checkCertificateClock(addr, tabID = "") {
    if (tabID && clockCheckedTabs.has(tabID)) return;
    const warning = await certificateClockWarning(addr, tabID);
    if (tabID) {
        if (!await tabIsActive(tabID)) return;
        clockCheckedTabs.add(tabID);
    }
    warnCertificateClock(warning, addr);
}

// rememberTabConnect files the credential record under the tab it belongs to
// (281): switching away and back must restore the record a reconnect needs,
// and only the connect call knows the password.
async function rememberTabConnect(c, expectedGeneration = null, tabID = "", current = () => true) {
    const active = await activeTabInfo();
    if (!current() || (expectedGeneration !== null && expectedGeneration !== reconnectGeneration)) return false;
    if (tabID) state.tabConnects.set(tabID, c);
    else if (active) state.tabConnects.set(active.id, c);
    void recommendedUpdateCheck(tabID || active?.id);
    if (tabID && (active?.id !== tabID || (state.activeTabID && state.activeTabID !== tabID))) return false;
    state.lastSuccessfulConnect = { ...c };
    state.lastConnect = c;
    // A fresh connection starts with no pending shutdown: a marker replayed from
    // the previous session must not suppress this one's first genuine loss.
    shutdownNotice.forget(tabID || active?.id);
    return true;
}

let reconnectRequestPending = false;

function autoReconnectEnabled() {
    // Missing settings and pre-setting-version profiles inherit the safer
    // default: recover an unexpectedly lost connection unless explicitly off.
    return state.settings?.reconnect_on_loss !== false;
}

async function completeReconnect(c, generation, tabID, current = () => true) {
    const alive = () => current() && (generation === null || generation === reconnectGeneration);
    // The backend query must precede unrelated awaits so it reads the tab the
    // reconnect just created. The message below also names that server.
    const clockWarning = tabID ? "" : await certificateClockWarning(c.addr);
    const ownsActiveTab = await rememberTabConnect(c, generation, tabID, alive);
    if (!alive()) return false;
    void reconnectAutoCheck(tabID);
    const finalizationGeneration = state.serverGeneration;
    const sessionGeneration = state.sessionGeneration;
    // A user-selected tab now owns the global UI. The reconnect still
    // succeeded in the background, so stop retrying without painting over it.
    if (!ownsActiveTab) {
        state.reconnectAttempts = 0;
        return true;
    }
    let session;
    try {
        session = await window.go.main.App.SessionInfoForTab(tabID);
    } catch { return alive(); }
    if (!alive()) return false;
    if (state.serverGeneration !== finalizationGeneration) return true;
    if (!await tabIsActive(tabID)) return true;
    if (!alive()) return false;
    if (state.serverGeneration !== finalizationGeneration) return true;
    if (state.sessionGeneration !== sessionGeneration || !session.connected) return false;
    state.reconnectAttempts = 0;
    state.myNickname = session.nickname || c.displayName || c.nick;
    state.myClientID = session.client_id;
    connectionOverlay.confirmed(state.activeTabID, finalizationGeneration, sessionGeneration, session);
    state.isGuest = session.is_guest;
    state.authorizationModel = session.authorization_model || "";
    $("conn-pill").textContent = c.addr;
    $("conn-pill").classList.add("up");
    $("conn-lock").classList.remove("hidden");
    showWorkspace();
    refreshPermissions();
    applyWhisperSettings();
    chatUI.onConnect();
    void window.__noxaMobile?.refresh();
    window.__noxaFiles?.loadServerIcon?.();
    window.__noxaSocial?.refreshNews?.();
    startQualitySampler();
    noteActivity();
    clearSpeech("connection");
    notePresenceRestored(state);
    if (!quietRestore(state)) playAlert("connection_reconnected");
    warnCertificateClock(clockWarning, c.addr);
    return alive();
}

async function retireReplacedTab(sourceTabID, replacementTabID, c, generation) {
    if (!sourceTabID || !replacementTabID || sourceTabID === replacementTabID) return;
    try {
        const tabs = await window.go.main.App.ListTabs();
        if (generation !== reconnectGeneration) return;
        const source = tabs?.find((tab) => tab.id === sourceTabID);
        // Explicit connections may intentionally open the same server twice.
        // Only the disconnected tab that initiated this retry is replaced.
        if (!source || source.connected || source.addr !== c.addr || source.nickname !== c.nick) return;
        await window.go.main.App.CloseTab(sourceTabID);
        state.tabConnects.delete(sourceTabID);
    } catch (error) {
        sysMsg(t("runtime.closeOldTab", { error: String(error) }));
    }
}

async function attemptReconnect(c = state.lastConnect, { sourceTabID = state.activeTabID } = {}) {
    if (!c || state.reconnectInFlight) return false;
    const generation = reconnectGeneration;
    const sourceServerGeneration = state.serverGeneration;
    const sourceSessionGeneration = state.sessionGeneration;
    state.reconnectInFlight = true;
    connectionOverlay.attempt(sourceTabID, sourceServerGeneration, sourceSessionGeneration, true);
    let err = "";
    let tabID = "";
    try {
        const result = c.savedAccount || c.savedServer
            ? normalizeConnectResult(await window.go.main.App.ConnectLogin({
                bookmark: c.bookmark || "", addr: c.addr, nickname: c.nick, display_name: c.displayName || "",
                password: c.pw, server_password: c.spw,
                use_saved_account: !!c.savedAccount, use_saved_server: !!c.savedServer,
            }))
            : await connectBookmarkTabWithID(c.bookmark || "", c.addr, c.nick, c.pw, c.spw, c.displayName);
        err = result.error;
        tabID = result.tabID;
    } catch (cause) {
        err = String(cause || "reconnect failed");
    } finally {
        state.reconnectInFlight = false;
    }
    if (generation !== reconnectGeneration) {
        // Disconnect may have run while the native connect call was pending.
        // If that stale call nevertheless opened a tab, close it before it can
        // restore credentials or paint the UI as connected again.
        if (!err && tabID) {
            try { await window.go.main.App.CloseTab(tabID); } catch { /* best-effort stale-tab cleanup */ }
        }
        return false;
    }
    if (err) {
        if (sourceTabID !== state.activeTabID || sourceServerGeneration !== state.serverGeneration) return false;
        if (connectFailureIsDefinitive(loginFailure(err))) {
            connectionOverlay.terminal(sourceTabID, err, "authentication");
            const message = t("runtime.reconnectStoppedAuth", { error: err });
            sysMsg(message); toast(message, "warn", "conn");
            playAlert("reconnect_failed");
            $("conn-pill").textContent = t("runtime.offlineFailed");
            return false;
        }
        connectionOverlay.attempt(sourceTabID, sourceServerGeneration, sourceSessionGeneration, false, err);
        sysMsg(t("runtime.reconnectFailed", { error: err }));
        toast(t("runtime.reconnectToast", { error: err }), "warn", "conn");
        return false;
    }
    const completed = await completeReconnect(c, generation, tabID);
    if (!completed && generation !== reconnectGeneration && tabID) {
        try { await window.go.main.App.CloseTab(tabID); } catch { /* best-effort stale-tab cleanup */ }
    }
    if (completed) await retireReplacedTab(sourceTabID, tabID, c, generation);
    return completed;
}

const reconnectNotices = new Map();
const restoredVoiceChannels = new Map();
function showReconnectNotice(tabID) {
    const notice = reconnectNotices.get(tabID);
    if (!notice || state.activeTabID !== tabID) return;
    reconnectNotices.delete(tabID);
    const message = t(notice.key, { error: notice.error });
    sysMsg(message);
    toast(message, "warn");
}
// (#52) A scheduled shutdown names a jitter window; the first reconnect after
// it waits a random part of that window so clients do not all return at once.
// Hints come from every tab, also background ones (tab_shutdown_hint), and
// expire a few minutes after the announced shutdown.
const shutdownJitter = new Map(); // tabID -> { seconds, expires }
function cancelOverlayRetries() {
    const tabID = state.activeTabID;
    if (state.reconnectInFlight) return;
    tabReconnects.cancel(tabID);
    connectionOverlay.progress(tabID, null);
    chatUI.cancelReconnectAnnouncementBatch();
}
function overlayConnectionSettings() {
    const target = state.tabConnects.get(state.activeTabID);
    if (!target?.addr || !target.nick || state.reconnectInFlight) return;
    // Never use another tab's global last-successful connection here.
    const profile = { addr: target.addr, nickname: target.nick, display_name: target.displayName || "" };
    cancelOverlayRetries(); showLogin(); void loginMemory.select(profile);
}
function startTabReconnect(tabID) {
    // A background tab's drop is handled here, not by "disconnected"; clear any
    // shutdown marker so it cannot carry into a later, unrelated loss.
    shutdownNotice.forget(String(tabID));
    connectionOverlay.lost(String(tabID));
    tabReconnects.start(String(tabID), state.tabConnects.get(String(tabID)));
}

async function reconnectLastServerNow() {
    // The native menu is disabled while connected. Keep this guard for a
    // delayed menu click already queued by the operating system.
    if (state.reconnectInFlight || reconnectRequestPending) return;
    reconnectRequestPending = true;
    const sourceTabID = state.activeTabID;
    const serverGeneration = state.serverGeneration;
    const sessionGeneration = state.sessionGeneration;
    const generation = reconnectGeneration;
    const previous = state.lastSuccessfulConnect;
    const target = previous ? { ...previous } : null;
    const fallbackTarget = target ? null : window.__noxaTabs?.quickConnectTarget?.();
    const current = () => sourceTabID === state.activeTabID && serverGeneration === state.serverGeneration &&
        sessionGeneration === state.sessionGeneration && generation === reconnectGeneration && previous === state.lastSuccessfulConnect;
    try {
        if ($("conn-pill").classList.contains("up")) return;
        let tabs;
        try { tabs = await window.go.main.App.ListTabs(); }
        catch {
            if (current()) toast(t("runtime.connectionUnknown"), "warn", "conn");
            return;
        }
        if (!current() || state.reconnectInFlight || !Array.isArray(tabs)) return;
        const active = tabs.find(tab => tab.active);
        if ((active?.id || "") !== (sourceTabID || "") || active?.connected) return;

        tabReconnects.cancel(sourceTabID);
        const c = target;
        if (!c) {
            await window.__noxaTabs?.quickConnectLast?.(fallbackTarget || null,
                () => generation !== reconnectGeneration || sessionGeneration !== state.sessionGeneration);
            return;
        }
        // Intentional Disconnect clears lastConnect to suppress automatic
        // reconnect. Restore only the in-memory successful record after the
        // user explicitly chooses the tray action.
        state.lastConnect = { ...c };
        chatUI.beginReconnectAnnouncementBatch();
        $("conn-pill").textContent = t("runtime.reconnectingNow");
        const connected = await attemptReconnect(state.lastConnect, { sourceTabID });
        if (connected) return;
        if (!current()) return;
        chatUI.cancelReconnectAnnouncementBatch();
        // This is an explicit retry after a user disconnect or terminal error:
        // a failure returns to the login form, never to automatic retries.
        showLogin();
    } finally {
        reconnectRequestPending = false;
    }
}

export { connectFromLogin, checkCertificateClock, autoReconnectEnabled, completeReconnect, reconnectNotices, restoredVoiceChannels, showReconnectNotice, shutdownJitter, cancelOverlayRetries, overlayConnectionSettings, startTabReconnect, reconnectLastServerNow };
