// device.js — linking this browser to an account and signing in with it.
//   1. claim a link (QR secret or hidden code) before authentication,
//   2. poll until the creating desktop approves or denies,
//   3. sign in with this device's own Ed25519 key.
// Passkeys sign in a fresh device without a desktop.
import { solvePow } from "./pow.js";
import { Connection, ProtocolError } from "./connection.js";
import {
    deviceKeyClaimTranscript, fromBase64URL, keyClaimRef, keyFingerprint, linkClaimTranscript, linkProof, normalizeLinkCode, publicKeyPEM, sign,
    toBase64, toBase64URL, uniqueIDFromPublicKey, utf8,
} from "./crypto.js";
import { Msg } from "./frame.js";
import { signInError } from "./login-errors.js";

export const LinkState = Object.freeze({ pending: "pending", claimed: "claimed", approved: "approved", denied: "denied", expired: "expired" });

/**
 * Reads #id=…&k=…[&a=…] from a link URL fragment, or null. a is the full digest
 * of the creating desktop's key, put into the QR by that desktop itself. The 64
 * bits older desktops write are refused with {outdated: true}: a server could
 * find another key for them.
 */
export function parseLinkFragment(hash) {
    const params = new URLSearchParams(hash.replace(/^#/, ""));
    // Exactly the keys the desktop writes, each at most once: a duplicate
    // (e.g. a server-injected second a=) or unknown key rejects the link.
    const seen = new Set();
    for (const key of params.keys()) {
        if (!["id", "k", "a"].includes(key) || seen.has(key)) return null;
        seen.add(key);
    }
    const id = params.get("id");
    const k = params.get("k");
    if (!id || !k) return null;
    try {
        const secret = fromBase64URL(k);
        const approver = params.get("a") || "";
        if (/^[0-9a-f]{4}( [0-9a-f]{4}){3}$/.test(approver)) return { outdated: true };
        if (params.has("a") && !/^[0-9a-f]{64}$/.test(approver)) return null;
        return secret.length === 32 ? { linkID: id, secret, ...(approver ? { approver } : {}) } : null;
    } catch {
        return null;
    }
}

export function devicePublicKeys(identity) {
    return { pem: publicKeyPEM(identity.edPublic), x25519: toBase64(identity.xPublic) };
}

export function platformName(nav = globalThis.navigator) {
    const ua = nav?.userAgent || "";
    const os = /iPhone/.test(ua) ? "iPhone" : /iPad/.test(ua) ? "iPad" : /Android/.test(ua) ? "Android" : /Mac/.test(ua) ? "Mac" : /Windows/.test(ua) ? "Windows" : "Browser";
    const browser = /EdgA?\//.test(ua) ? "Edge" : /Firefox|FxiOS/.test(ua) ? "Firefox" : /CriOS|Chrome/.test(ua) ? "Chrome" : /Safari/.test(ua) ? "Safari" : "";
    return browser ? `${os} · ${browser}` : os;
}

/**
 * Claims a link. Pass {linkID, secret} from a QR link or {code} typed by
 * hand. Resolves with {linkID, state, approverFingerprint}.
 */
export async function claimLink(conn, identity, link) {
    const { pem, x25519 } = devicePublicKeys(identity);
    const request = { action: "link_claim", ed25519_public_key: pem, x25519_public_key: x25519, platform: platformName() };
    if (link.code) {
        request.code = normalizeLinkCode(link.code);
    } else {
        request.link_id = link.linkID;
        request.proof = toBase64(linkProof(link.secret, linkClaimTranscript(link.linkID, pem, x25519)));
    }
    // Proves this device holds the key it asks to have linked.
    const ref = link.code ? `code:${request.code}` : `link:${link.linkID}`;
    request.signature = toBase64(sign(deviceKeyClaimTranscript(ref, pem, x25519), identity.edSecret));
    const result = await conn.request(Msg.DeviceRequest, request, Msg.DeviceResult, { accept: r => r.action === "link_claim" });
    if (result.state !== LinkState.claimed) return { linkID: result.link_id || "", state: result.state || LinkState.expired };
    // The scanned QR names the desktop that showed it: a claim answered for
    // any other approver is refused (the server re-routed the link).
    if (link.approver && String(result.approver_fingerprint).replaceAll(" ", "") !== link.approver.slice(0, 16)) {
        throw Object.assign(new Error("this link was answered for a different desktop than the one that showed the QR code"), { code: "approver_mismatch" });
    }
    return {
        linkID: result.link_id,
        state: result.state,
        expiresAt: result.expires_at,
        approverFingerprint: result.approver_fingerprint,
    };
}

/**
 * Polls link_status until the link is decided or expires. Pre-auth
 * connections close after a few seconds, so the poll reconnects as needed.
 * onDecided receives the deciding result (an approval carries the desktop's
 * signed server binding, see link-binding.js).
 */
export async function waitForDecision(identity, linkID, { open = () => Connection.open(), interval = 2000, signal, onDecided = null } = {}) {
    const { pem } = devicePublicKeys(identity);
    let conn = null;
    try {
        for (;;) {
            if (signal?.aborted) throw new DOMException("aborted", "AbortError");
            if (!conn?.open) conn = await open();
            try {
                const result = await conn.request(Msg.DeviceRequest, { action: "link_status", link_id: linkID, ed25519_public_key: pem },
                    Msg.DeviceResult, { accept: r => r.action === "link_status" });
                if (result.state !== LinkState.claimed) {
                    onDecided?.(result);
                    return result.state;
                }
            } catch (error) {
                if (error instanceof ProtocolError) throw error;
                conn = null;
            }
            await new Promise(resolve => setTimeout(resolve, interval));
        }
    } finally {
        conn?.close();
    }
}

/** auth.LoginChallengeSize / auth.LoginChallengeDomain (internal/auth). */
export const LOGIN_CHALLENGE_SIZE = 32;
export const LOGIN_CHALLENGE_SCHEME = "noxa-auth-challenge-v2";
export const SERVER_LOGIN_OUTDATED = "this server needs an update: it does not support secure sign-in; ask the administrator to update the server";
export const LOGIN_CHALLENGE_DOMAIN = "noxa-auth-challenge-v2\n";

/**
 * The server a login proof from this page is for: the page's own origin
 * (netproto.LoginBindingOrigin). A browser cannot see the certificate, so the
 * origin it loaded the app from is the server identity it observed itself;
 * the server compares it with the Origin of this connection's handshake.
 * Never a value from the challenge or from /api/v1/web/info.
 */
export function pageServerBinding(location = globalThis.location) {
    const origin = location?.origin;
    return origin && origin !== "null" ? `origin:${origin}` : "";
}

/**
 * What a login signature covers: LOGIN_CHALLENGE_DOMAIN || serverBinding ||
 * "\n" || challenge (auth.LoginChallengeMessage). Refuses a missing binding,
 * and anything but exactly LOGIN_CHALLENGE_SIZE bytes not starting with
 * "noxa-", so a server can never obtain this device's signature over a
 * transcript of its choosing (device approvals, passkey delegations, Olm
 * bundles...) or one that signs this device in to another server.
 */
export function loginChallengeMessage(serverBinding, challenge) {
    if (typeof serverBinding !== "string" || !serverBinding || serverBinding.length > 512 || /[\r\n]/.test(serverBinding)) {
        throw Object.assign(new Error("signing in with an identity key needs a known server origin"), { code: "no_server_binding" });
    }
    const prefix = utf8("noxa-");
    if (!(challenge instanceof Uint8Array) || challenge.length !== LOGIN_CHALLENGE_SIZE || prefix.every((b, i) => challenge[i] === b)) {
        throw Object.assign(new Error("the server sent an invalid login challenge; refusing to sign it"), { code: "unsafe_challenge" });
    }
    const head = utf8(`${LOGIN_CHALLENGE_DOMAIN}${serverBinding}\n`), out = new Uint8Array(head.length + challenge.length);
    out.set(head);
    out.set(challenge, head.length);
    return out;
}

/**
 * Signs in with this device's key. Resolves with the AuthResponse; rejects
 * with the server's reason, e.g. a revoked device, classified in error.kind
 * (core/login-errors.js).
 */
// Optional behaviour announced to the server (internal/netproto/pow.go).
export const CLIENT_FEATURE_POW = "pow-v1";
export const CLIENT_FEATURE_RETRY_HINT = "retry-hint-v1";
// The app retries "server is busy" (netproto.ReasonServerBusy).
export const CLIENT_FEATURE_BUSY = "busy-v1";
// The app sends Msg.Goodbye before a deliberate close (internal/netproto/goodbye.go);
// short worker sessions do not announce it and keep the legacy reading.
export const CLIENT_FEATURE_GOODBYE = "goodbye-v1";
// The app presents its resume token on reconnect (internal/netproto/goodbye.go).
export const CLIENT_FEATURE_RESUME = "resume-v1";
// The login proof is bound to the server (netproto.ClientFeatureBoundLogin);
// the server issues no challenge to a client that does not announce it.
export const CLIENT_FEATURE_BOUND_LOGIN = "login-bound-v2";

// keyClaim: after signing in, publish this device's signature over its own
// signing and encryption key. The account's other devices verify it before
// they confirm this device (core/devices.js endorseDevice). Best effort.
export async function signIn(conn, identity, { version, nickname = "", serverPassword = "", goodbye = false, resumeToken = "", serverBinding = pageServerBinding(), keyClaim = false } = {}) {
    const uniqueID = uniqueIDFromPublicKey(identity.edPublic);
    const x25519 = toBase64(identity.xPublic);
    const authenticate = {
        client_version: version, authorization_models: ["roles-v1"], username: uniqueID, anonymous: true,
        nickname, server_password: serverPassword, x25519_public_key: x25519,
        client_features: [CLIENT_FEATURE_POW, CLIENT_FEATURE_RETRY_HINT, CLIENT_FEATURE_BUSY, CLIENT_FEATURE_BOUND_LOGIN, ...(goodbye ? [CLIENT_FEATURE_GOODBYE, CLIENT_FEATURE_RESUME] : [])],
        ...(resumeToken ? { resume_token: resumeToken } : {}),
    };
    let first = await conn.request(Msg.Authenticate, authenticate, [Msg.AuthChallenge, Msg.AuthResponse, Msg.PowChallenge], { timeout: 10000 });
    if (first.algorithm) {
        // (#7) The server's anti-raid shield is raised: solve its challenge
        // (in a worker) and repeat the login on the same connection.
        // A closed connection or cancelled login stops the search at once.
        const abort = new AbortController();
        const stop = () => abort.abort();
        conn.addEventListener?.("close", stop, { once: true });
        let nonce;
        try {
            nonce = await solvePow(first, { signal: abort.signal });
        } finally {
            conn.removeEventListener?.("close", stop);
        }
        first = await conn.request(Msg.Authenticate, { ...authenticate, pow_prefix: first.prefix, pow_nonce: String(nonce) },
            [Msg.AuthChallenge, Msg.AuthResponse, Msg.PowChallenge], { timeout: 10000 });
        if (first.algorithm) throw signInError("proof of work rejected");
    }
    if (!first.challenge) throw signInError(first.reason);
    // Strict: sign only the advertised server-bound scheme; a server that
    // offers another gets no signature (never an unbound or raw fallback).
    if (first.scheme !== LOGIN_CHALLENGE_SCHEME) {
        conn.close?.();
        throw signInError(SERVER_LOGIN_OUTDATED);
    }
    const signature = sign(loginChallengeMessage(serverBinding, Uint8Array.from(atob(first.challenge), c => c.charCodeAt(0))), identity.edSecret);
    const response = await conn.request(Msg.AuthSignature, {
        unique_id: "", public_key: publicKeyPEM(identity.edPublic), signature: toBase64(signature), x25519_public_key: x25519,
    }, Msg.AuthResponse);
    if (!response.ok) throw signInError(response.reason);
    if (keyClaim && response.device_id && typeof response.unique_id === "string" && !/[\r\n]/.test(response.unique_id)) {
        const claim = sign(deviceKeyClaimTranscript(keyClaimRef(response.unique_id), publicKeyPEM(identity.edPublic), x25519), identity.edSecret);
        conn.request(Msg.DeviceRequest, { action: "key_claim", signature: toBase64(claim) }, Msg.DeviceResult, { accept: r => r.action === "key_claim" }).catch(() => {});
    }
    return response;
}

// --- Passkeys ----------------------------------------------------------------

function creationOptions(json) {
    const options = json.publicKey;
    if (globalThis.PublicKeyCredential?.parseCreationOptionsFromJSON) {
        return PublicKeyCredential.parseCreationOptionsFromJSON(options);
    }
    return {
        ...options,
        challenge: fromBase64URL(options.challenge),
        user: { ...options.user, id: fromBase64URL(options.user.id) },
        excludeCredentials: (options.excludeCredentials || []).map(c => ({ ...c, id: fromBase64URL(c.id) })),
    };
}

function requestOptions(json) {
    const options = json.publicKey;
    if (globalThis.PublicKeyCredential?.parseRequestOptionsFromJSON) {
        return PublicKeyCredential.parseRequestOptionsFromJSON(options);
    }
    return {
        ...options,
        challenge: fromBase64URL(options.challenge),
        allowCredentials: (options.allowCredentials || []).map(c => ({ ...c, id: fromBase64URL(c.id) })),
    };
}

function b64u(buffer) {
    return buffer ? toBase64URL(new Uint8Array(buffer)) : undefined;
}

/** Serializes a PublicKeyCredential the way the server parses it. */
export function credentialJSON(credential) {
    if (typeof credential.toJSON === "function") return credential.toJSON();
    const response = credential.response;
    const out = { id: credential.id, rawId: b64u(credential.rawId), type: credential.type, clientExtensionResults: credential.getClientExtensionResults?.() || {}, response: { clientDataJSON: b64u(response.clientDataJSON) } };
    if (response.attestationObject) {
        out.response.attestationObject = b64u(response.attestationObject);
        out.response.transports = response.getTransports?.() || [];
    } else {
        Object.assign(out.response, { authenticatorData: b64u(response.authenticatorData), signature: b64u(response.signature), userHandle: b64u(response.userHandle) });
    }
    return out;
}

export function passkeysSupported() {
    return typeof globalThis.PublicKeyCredential === "function" && !!globalThis.navigator?.credentials;
}

/** Saves a passkey for the signed-in account on this linked device. */
export async function registerPasskey(conn, name, credentials = globalThis.navigator.credentials, session = null) {
    const begin = await conn.request(Msg.DeviceRequest, { action: "passkey_register_begin" }, Msg.DeviceResult, { accept: r => r.action === "passkey_register_begin" });
    const publicKey = creationOptions(begin.webauthn);
    // Use only extensions negotiated by the server. An unsolicited PRF output
    // makes strict WebAuthn registration fail (notably with iCloud passkeys).
    const credential = await credentials.create({ publicKey });
    let dmCertificate;
    const template = begin.dm_certificate;
    const spki = credential.response?.getPublicKey?.();
    const algorithm = credential.response?.getPublicKeyAlgorithm?.();
    if (session?.identity && template && spki && [-7,-35,-36,-257,-258,-259,-37,-38,-39,-8].includes(algorithm) && template.principal === session.uniqueID && template.issuer === session.deviceID && template.rp_id === publicKey.rp.id) {
        dmCertificate = { ...template, algorithm, origin: location.origin, credential_id: b64u(credential.rawId), public_key: toBase64(new Uint8Array(spki)) };
        const transcript = ["noxa-passkey-delegation-v1", dmCertificate.principal, dmCertificate.issuer, dmCertificate.credential_id, dmCertificate.public_key, dmCertificate.rp_id, dmCertificate.origin, String(algorithm)].join("\n");
        dmCertificate.signature = toBase64(sign(utf8(transcript), session.identity.edSecret));
    }
    const finish = await conn.request(Msg.DeviceRequest, { action: "passkey_register_finish", name, webauthn: credentialJSON(credential), ...(dmCertificate ? { dm_certificate: dmCertificate } : {}) },
        Msg.DeviceResult, { accept: r => r.action === "passkey_register_finish" });
    return finish.passkeys || [];
}

/**
 * Signs a fresh device in with a synced passkey: the passkey links this
 * device's keys to its account, then the device signs in with its own key.
 */
export async function linkWithPasskey(conn, identity, credentials = globalThis.navigator.credentials) {
    const { pem, x25519 } = devicePublicKeys(identity);
    const begin = await conn.request(Msg.DeviceRequest, { action: "passkey_login_begin", ed25519_public_key: pem, x25519_public_key: x25519 }, Msg.DeviceResult, { accept: r => r.action === "passkey_login_begin" });
    // Signed before the options are decoded: the challenge as the server sent it.
    const signature = toBase64(sign(deviceKeyClaimTranscript(`passkey:${begin.webauthn.publicKey.challenge}`, pem, x25519), identity.edSecret));
    const assertion = await credentials.get({ publicKey: requestOptions(begin.webauthn) });
    return conn.request(Msg.DeviceRequest, {
        action: "passkey_login_finish", webauthn: credentialJSON(assertion), ed25519_public_key: pem, x25519_public_key: x25519, platform: platformName(), signature,
    }, Msg.DeviceResult, { accept: r => r.action === "passkey_login_finish" });
}

export { keyFingerprint };
