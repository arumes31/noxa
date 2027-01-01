// connect.js — screen 01: sign in with a passkey, or link from the desktop
// by QR link (#id=…&k=…) or hidden code, then compare this device's number.
import { app, connect, newIdentity, rememberLinkedIdentity } from "../app.js";
import { beginIdentity } from "../core/identity-store.js";
import { holdUpdates } from "../core/update-policy.js";
import { Connection } from "../core/connection.js";
import { claimLink, LinkState, linkWithPasskey, passkeysSupported, waitForDecision } from "../core/device.js";
import { numberLines, numberOf } from "../core/devices.js";
import { linkBindingFromStatus, verifyLinkBinding } from "../core/link-binding.js";
import { t } from "../i18n.js";
import { h } from "./dom.js";
import { icon } from "./icons.js";
import { scanPairingQR } from "./qr-scanner.js";
import { connectExtras, restoreSection, signInMessage } from "./account.js";

// Route cleanup must follow replacement sign-in screens after cancel/failure.
const scanners = new WeakMap();

function brand() {
    return h("div", { class: "brand" },
        h("img", { src: "/app/icons/logo.png", alt: "" }),
        h("h1", {}, "noXa"),
        h("p", {}, t("app.tagline")));
}

function isIOS() {
    return /iPhone|iPad/.test(navigator.userAgent) && !navigator.standalone;
}

export function renderConnect(root, { onSignedIn, errorMessage = "" }) {
    scanners.get(root)?.abort();
    const scanner = new AbortController();
    scanners.set(root, scanner);
    const scan = h("button", { class: "btn btn-block", type: "button", onclick: async () => {
        error.textContent = "";
        try {
            const fence = await beginIdentity();
            const link = await scanPairingQR({ signal: scanner.signal });
            if (link && !scanner.signal.aborted && root.isConnected) runLink(root, link, { onSignedIn, fence });
        } catch (err) {
            if (!scanner.signal.aborted && root.isConnected) error.textContent = signInMessage(err);
        }
    } }, icon("camera"), t("connect.scan"));
    const error = h("p", { class: "error", role: "alert", tabindex: "-1" }, errorMessage);
    const code = h("input", {
        class: "input code", id: "link-code", inputmode: "text", autocomplete: "one-time-code", autocapitalize: "characters",
        spellcheck: "false", maxlength: "9", required: "", minlength: "8", placeholder: t("connect.codePlaceholder"), "aria-describedby": "link-hint",
    });
    const claim = h("button", { class: "btn btn-primary btn-block", type: "submit" }, t("connect.claim"));
    const passkey = h("button", { class: "btn btn-primary btn-block connect-passkey", type: "button", "aria-describedby": "passkey-hint" }, icon("passkey"), " ", t("connect.passkey"));
    if (!passkeysSupported()) {
        passkey.disabled = true;
        passkey.title = t("connect.noPasskeys");
    }
    passkey.onclick = async () => {
        error.textContent = "";
        passkey.disabled = true;
        try {
            const fence = await beginIdentity();
            const identity = newIdentity();
            const conn = await Connection.open();
            try {
                const result = await linkWithPasskey(conn, identity);
                if (result.state !== LinkState.approved) throw new Error(t("link.expired"));
            } finally {
                conn.close();
            }
            const committed = await rememberLinkedIdentity(identity, { via: "passkey" }, fence);
            await connect({ fence: committed });
            onSignedIn({ offerPasskey: false });
        } catch (err) {
            if (err?.name !== "NotAllowedError") error.textContent = signInMessage(err);
        } finally {
            passkey.disabled = !passkeysSupported();
        }
    };
    const form = h("form", { class: "connect-link", onsubmit: event => {
        event.preventDefault();
        if (code.value.trim().length >= 8) runLink(root, { code: code.value }, { onSignedIn });
    } },
        h("h2", {}, t("connect.link")),
        h("p", { class: "hint", id: "link-hint" }, t("connect.linkHint")),
        scan,
        h("div", { class: "field" }, h("label", { for: "link-code" }, t("connect.code")), code),
        claim);
    const guestName = h("input", { class: "input", id: "guest-name", autocomplete: "nickname", required: "", maxlength: "32", value: app.meta.guest ? app.meta.nickname || "" : "" });
    const guestPassword = h("input", { class: "input", id: "guest-password", type: "password", autocomplete: "current-password", required: "" });
    const guestButton = h("button", { class: "btn btn-block", type: "submit" }, t("connect.guest"));
    const guestForm = app.info?.guest_login ? h("details", { class: "connect-guest" },
        h("summary", {}, t("connect.guest")),
        h("form", { class: "connect-link", onsubmit: async event => {
            event.preventDefault();
            guestButton.disabled = true;
            error.textContent = "";
            try {
                await connect({ guest: { nickname: guestName.value.trim(), serverPassword: guestPassword.value } });
                onSignedIn({ offerPasskey: false });
            } catch (err) {
                error.textContent = signInMessage(err);
            } finally { guestButton.disabled = false; }
        } },
        h("p", { class: "hint" }, t("connect.guestHint")),
        h("div", { class: "field" }, h("label", { for: "guest-name" }, t("connect.nickname")), guestName),
        app.info.server_password_required ? h("div", { class: "field" }, h("label", { for: "guest-password" }, t("connect.serverPassword")), guestPassword) : null,
        guestButton)) : null;
    root.replaceChildren(h("main", { class: "connect connect-signin" },
        brand(),
        h("section", { class: "card connect-card", "aria-labelledby": "signin-heading" },
            h("div", { class: "connect-server" },
                h("div", { class: "connect-server-icon" }, icon("servers")),
                h("div", { class: "connect-server-text" },
                    h("span", { class: "hint" }, t("connect.server")),
                    h("strong", {}, app.info?.server_name || location.host),
                    h("span", { class: "hint mono" }, location.host))),
            h("h2", { id: "signin-heading" }, t("connect.title")),
            connectExtras({ onSignedIn, error }),
            passkey,
            h("p", { class: "hint", id: "passkey-hint" }, t(passkeysSupported() ? "connect.passkeyHint" : "connect.noPasskeys")),
            h("div", { class: "connect-divider" }, h("span", {}, t("connect.or"))),
            form,
            guestForm,
            restoreSection({ onSignedIn, error }),
            error),
        isIOS() ? h("p", { class: "hint connect-install" }, t("connect.install")) : null));
    if (errorMessage) error.focus();
    return () => scanners.get(root)?.abort();
}

/**
 * Asks before a pairing link opened from a URL is claimed: any site can
 * send this browser to /link, so the account it would adopt (and the stored
 * account it would replace) needs the user's consent here. current names
 * the stored account, or is empty when this browser has none.
 */
export function confirmLink(root, { current = "" } = {}) {
    return new Promise(resolve => {
        const answer = value => resolve(value);
        root.replaceChildren(h("main", { class: "connect" }, brand(),
            h("section", { class: "card connect-card", role: "dialog", "aria-labelledby": "link-confirm-heading" },
                h("h2", { id: "link-confirm-heading" }, t("link.confirmTitle")),
                h("p", { class: "hint" }, t("link.confirmBody")),
                current ? h("p", { class: "error", role: "alert" }, t("link.confirmReplace", { name: current })) : null,
                h("button", { class: "btn btn-primary btn-block", type: "button", onclick: () => answer(true) }, t("link.confirmContinue")),
                h("button", { class: "btn btn-block", type: "button", onclick: () => answer(false) }, t("link.cancel")))));
    });
}

/** Claims a link and waits for the desktop's decision. */
export async function runLink(root, link, { onSignedIn, fence }) {
    scanners.get(root)?.abort();
    const identity = newIdentity();
    const status = h("p", { class: "hint", role: "status" }, t("link.waiting"));
    const abort = new AbortController();
    const cancel = h("button", { class: "btn btn-block", type: "button", onclick: () => { abort.abort(); renderConnect(root, { onSignedIn }); } }, t("link.cancel"));
    root.replaceChildren(h("main", { class: "connect" }, brand(), h("div", { class: "card" }, h("div", { class: "spinner", role: "progressbar", "aria-label": t("link.waiting") })), cancel));
    let conn;
    const releaseUpdates = holdUpdates();
    try {
        fence = fence || await beginIdentity();
        // From this device's own key, not from anything the server answered: a
        // server that claims the link itself cannot make the desktop show it.
        // First of all: without the number the desktop must not even be asked.
        const number = await numberOf({ identity }, { current: true });
        if (!number) throw new Error(t("link.noNumber"));
        conn = await Connection.open();
        const claim = await claimLink(conn, identity, link);
        conn.close();
        if (claim.state !== LinkState.claimed) {
            fail(expired());
            return;
        }
        // From this device's own key, not from anything the server answered: a
        // server that claims the link itself cannot make the desktop show it.
        const number = await numberOf({ identity }, { current: true });
        if (!number) throw new Error(t("link.noNumber"));
        root.replaceChildren(h("main", { class: "connect" }, brand(),
            h("div", { class: "card" },
                h("p", { class: "row-title", style: "margin:0" }, t("acct.ownNumber")),
                h("p", { class: "own-number-value mono device-number" }, numberLines(number)),
                h("p", { class: "hint" }, t("link.compare")),
                h("div", { style: "display:flex;gap:10px;align-items:center;justify-content:center;margin-top:8px" }, h("div", { class: "spinner" }), status)),
            cancel));
        let decided = null;
        const state = await waitForDecision(identity, claim.linkID, { signal: abort.signal, onDecided: result => { decided = result; } });
        if (abort.signal.aborted) return;
        if (state === LinkState.denied) return fail(t("link.denied"));
        if (state !== LinkState.approved) return fail(expired());
        // The desktop's signed server binding (its pinned TLS certificate):
        // verified for this device's keys and the approver shown while
        // linking. A statement that does not verify fails the link.
        // Anchored only by the desktop's own fingerprint in the scanned QR: a
        // typed-code link (no anchor) stores no binding, so secure messaging
        // stays blocked until the device is linked by QR.
        const linkBinding = link.approver ? linkBindingFromStatus(decided) : null;
        if (linkBinding) verifyLinkBinding(linkBinding, { identity, approverFingerprint: link.approver });
        const committed = await rememberLinkedIdentity(identity, { via: "link", approverFingerprint: claim.approverFingerprint, ...(linkBinding ? { linkBinding, bindingAnchor: link.approver } : {}) }, fence);
        await connect({ fence: committed });
        history.replaceState(null, "", "/app/#/home");
        onSignedIn({ offerPasskey: true });
    } catch (error) {
        conn?.close();
        if (error?.name !== "AbortError") fail(signInMessage(error));
    } finally {
        releaseUpdates();
    }

    // Somebody else may have used the code: then the desktop asks for them.
    function expired() {
        return `${t("link.expired")} ${t("link.denyNow")}`;
    }

    function fail(message) {
        renderConnect(root, { onSignedIn, errorMessage: message });
    }
}
