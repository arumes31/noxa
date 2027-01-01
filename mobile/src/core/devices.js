// devices.js — managing this account's devices from the phone: listing,
// renaming, confirming a passkey-linked device for direct messages (endorse)
// and copying this phone's direct-message history to another device.
//
// Confirming signs DeviceApprovalTranscript with this device's Ed25519 key;
// the server accepts it only from a device that is itself confirmed
// (internal/server/dm_devices.go handleEndorse). The history copy mirrors
// client/dm_history_copy.go: messages newest first, packed into chunks of at
// most MaxHistoryChunk sealed bytes, each chunk a JSON array (oldest first)
// sealed as nacl/box nonce||box from this device to the target device.
import { deviceNumber } from "../../../shared/safety-qr.js";
import { deviceKeyClaimTranscript, fromBase64, keyClaimRef, publicKeyPEM, sealDM, sign, toBase64, utf8 } from "./crypto.js";
import { HISTORY_ENVELOPE_RESERVE, encodeHistoryChunk } from "./history-envelope.js";
import { ProtocolError } from "./connection.js";
import { Msg } from "./frame.js";
import { ed25519FromPEM, revocationTranscript } from "./dm-trust.js";
import { verifySignature } from "./olm-keys.js";

// internal/netproto/dm_devices.go
export const MAX_HISTORY_CHUNK = 256 << 10;
export const MAX_HISTORY_CHUNKS = 256;
export const MAX_HISTORY_BYTES = 50 << 20;
export const MAX_HISTORY_MESSAGES = 10000;
const SEAL_OVERHEAD = 24 + 16;

/** The raw signing and encryption key of a listed device as one text, or "" without usable ones. */
function keysOf(device) {
    const signing = ed25519FromPEM(device?.ed25519_public_key || "");
    return signing && device.x25519_public_key ? `${toBase64(signing)} ${device.x25519_public_key}` : "";
}

const signingKeyOf = device => toBase64(ed25519FromPEM(device?.ed25519_public_key || "") || new Uint8Array());

/** Whether a listed device is this one, by ID or key: a server can list it again under another ID and name. */
export function isThisDevice(session, device) {
    const own = session.identity?.edPublic;
    return !!device.current || (!!session.deviceID && device.device_id === session.deviceID) || (!!own && signingKeyOf(device) === toBase64(own));
}

/** The device with the keys that own (dm.devicesOf this account) verified for it. */
function withVerifiedKeys(own, device) {
    const verified = own?.devices.find(d => d.deviceID === device.device_id);
    return verified?.signingKey ? { ...device, ed25519_public_key: publicKeyPEM(verified.signingKey), x25519_public_key: toBase64(verified.x25519) } : null;
}

/**
 * The listed devices as this device can check them: own (dm.devicesOf this
 * account) says which are confirmed and with which keys, not the server's
 * list. otherKey: the server lists other keys than the confirmed ones.
 */
export function checkedDevices(own, listed) {
    return listed.map(d => {
        const verified = withVerifiedKeys(own, d);
        const otherKey = !!verified && !d.current && !!d.ed25519_public_key && keysOf(d) !== keysOf(verified);
        return { ...(otherKey ? verified : d), otherKey, confirmed: own.devices.some(t => t.deviceID === d.device_id), first_device: own.devices.some(t => t.deviceID === d.device_id && t.first) };
    });
}

/**
 * Revokes one of the account's devices (38). shown is the device as the user
 * saw it. When this device is a trusted device of the account (first or
 * confirmed) and the target's keys are known, the request carries this
 * device's signature over DeviceRevocationTranscript, so contacts can verify
 * that the account (not the server alone) revoked it. It names the keys this
 * device verified (dm); only without them those the server lists now. Nothing
 * is signed when they are no longer the shown ones. Never this device itself:
 * that would lock it out for good. The account's computers share the account's
 * key, so one of them can only be signed out at the server, not cut off here.
 * A shown device that the server hides (dm.hiddenDevices) already carries its
 * verified keys.
 */
export async function revokeDevice(session, shown, dm = null) {
    const deviceID = shown.device_id, request = { action: "revoke", device_id: deviceID };
    const own = await dm?.devicesOf(session.uniqueID, { refresh: true }).catch(() => null);
    const { devices } = await listDevices(session.conn);
    const listed = devices.find(d => d.device_id === deviceID), verified = shown.hidden ? shown : withVerifiedKeys(own, shown);
    const target = verified || listed;
    if (!target) throw new Error("device not found");
    if (isThisDevice(session, target)) throw Object.assign(new Error("this is this device itself"), { code: "own_device" });
    if (keysOf(target) !== keysOf(shown)) throw Object.assign(new Error("the device's keys changed since the list was shown"), { code: "keys_changed" });
    const self = devices.find(d => d.device_id === session.deviceID);
    const mayVouch = own?.devices.some(d => d.deviceID === session.deviceID) || self?.first_device || self?.confirmed;
    if (session.deviceID && self && mayVouch && session.identity?.edSecret &&
        target.ed25519_public_key && validDeviceKeys(target.ed25519_public_key, target.x25519_public_key)) {
        const signedAt = Math.floor(Date.now() / 1000);
        const signature = sign(revocationTranscript(session.uniqueID, session.deviceID, target.device_id,
            target.ed25519_public_key, target.x25519_public_key, signedAt, "user"), session.identity.edSecret);
        request.signature = toBase64(signature);
        request.revoked_at = signedAt;
    }
    const shared = !!own?.signingKey && signingKeyOf(target) === toBase64(own.signingKey);
    // A server that hides the verified key refuses: this device stops sending
    // to it first, whatever the answer is.
    const hides = !shared && !!verified && (!listed || (!!listed.ed25519_public_key && keysOf(listed) !== keysOf(verified)));
    const record = async () => { if (verified && !shared) await dm.recordRevocation(deviceID, ed25519FromPEM(verified.ed25519_public_key)); };
    if (hides) await record();
    let result, refused;
    try { result = await deviceRequest(session.conn, request); } catch (error) { refused = error; }
    if (shared) {
        const kept = await dm.devicesOf(session.uniqueID, { refresh: true }).then(now => now.devices.some(d => d.deviceID === deviceID), () => true);
        if (refused || kept) throw Object.assign(refused || new Error("the server still lists it"), { code: "revoke_shared" });
    }
    if (refused) throw hides ? Object.assign(refused, { code: "revoke_refused" }) : refused;
    if (!hides) await record();
    return result;
}

function deviceRequest(conn, request, timeout = 10000) {
    return conn.request(Msg.DeviceRequest, request, Msg.DeviceResult, { accept: r => r.action === request.action, timeout });
}

/**
 * What was told when (told, by key and reason) with the hidden devices that are
 * new or were last told a week ago; null when there is nothing to tell.
 */
export function newWarnings(told, devices, now) {
    const recent = Object.fromEntries(Object.entries(told).filter(([, at]) => now >= at && now - at < 7 * 86400));
    const fresh = devices.map(d => `${d.ed25519_public_key} ${d.reason}`).filter(key => !(key in recent));
    return fresh.length ? { ...recent, ...Object.fromEntries(fresh.map(key => [key, now])) } : null;
}

export async function listDevices(conn) {
    const result = await deviceRequest(conn, { action: "list" });
    return { devices: (result.devices || []).map(cleanDevice), passkeys: (result.passkeys || []).map(key => ({ ...key, name: shownName(key.name) })) };
}

/**
 * A name from the server that is safe to show: short, without control or
 * invisible characters, and with its digits hidden when there are more than
 * eight, or five in a row, so that it cannot pass for (part of) a device
 * number. The same as device_label of the desktop.
 */
export function shownName(name) {
    const shown = Array.from(String(name || "").replace(/[\p{Cc}\p{DI}\u2028\u2029\uFFF9-\uFFFB]/gu, "").trim()).slice(0, 64).join("");
    const digits = shown.match(/\p{N}/gu)?.length || 0;
    return (digits > 8 || /\p{N}{5}/u.test(shown) ? shown.replace(/\p{N}/gu, "•") : shown) || "–";
}

/**
 * A device as the server describes it, with a name that is safe to show.
 * editName is the whole one, for the field that renames the device.
 */
export function cleanDevice(device) {
    return { ...device, name: shownName(device.name), editName: String(device.name || ""), kind: ["desktop", "web"].includes(device.kind) ? device.kind : "" };
}

/** Renames any device of the account (rename: device_id, name). */
export async function renameDevice(conn, deviceID, name) {
    const trimmed = String(name || "").trim();
    if (!trimmed) throw new Error("name required");
    const result = await deviceRequest(conn, { action: "rename", device_id: deviceID, name: trimmed.slice(0, 64) });
    return result.device && cleanDevice(result.device);
}

/** Whether a listed device waits for a confirmation this device could give. */
export function needsConfirmation(device) {
    return !!device && !device.current && !device.first_device && !device.confirmed && !device.revoked_at;
}

/** DeviceApprovalTranscript (internal/netproto/devices.go). */
export function approvalTranscript(principal, approverDeviceID, ed25519PEM, x25519B64) {
    return utf8(`noxa-device-approval-v1\n${principal}\n${approverDeviceID}\n${ed25519PEM}\n${x25519B64}`);
}

/**
 * Mirrors client validClaimedDeviceKeys: before signing the newline-joined
 * approval transcript, the Ed25519 key must be the canonical single-key PEM
 * (benign CRLF / missing final newline aside) and the X25519 key canonical
 * standard base64 of a non-zero 32-byte key, so no field can smuggle a line.
 */
export function validDeviceKeys(ed25519PEM, x25519B64) {
    if (typeof ed25519PEM !== "string" || typeof x25519B64 !== "string") return false;
    let benign = ed25519PEM.replaceAll("\r\n", "\n");
    if (!benign.endsWith("\n")) benign += "\n";
    const m = /^-----BEGIN PUBLIC KEY-----\n([A-Za-z0-9+/=]+)\n-----END PUBLIC KEY-----\n$/.exec(benign);
    try {
        if (!m) return false;
        const ed = fromBase64(m[1]);
        if (ed.length !== 32 || publicKeyPEM(ed) !== benign) return false;
        const x = fromBase64(x25519B64);
        return x.length === 32 && x.some(b => b !== 0) && toBase64(x) === x25519B64;
    } catch { return false; }
}

/**
 * Whether a listed device carries its own signature over its signing and
 * encryption key (key_claim, netproto.DeviceKeyClaimTranscript with
 * DeviceKeyClaimRef). The number a user compares covers the signing key
 * only; this ties the listed encryption key to it.
 */
export function hasKeyClaim(principal, device) {
    try {
        const key = ed25519FromPEM(device.ed25519_public_key);
        const claim = fromBase64(device.key_claim || "");
        return !!key && claim.length === 64 &&
            verifySignature(claim, deviceKeyClaimTranscript(keyClaimRef(principal), device.ed25519_public_key, device.x25519_public_key), key);
    } catch {
        return false;
    }
}

/**
 * Whether the server lists this device, and only this one as current, with its
 * ID and real keys. If not, somebody may want both sides to compare a foreign key.
 * A key the server leaves out is no wrong key: older servers share none.
 */
export function ownDeviceListed(session, devices) {
    const current = devices.filter(d => d.current), { edPublic, xPublic } = session.identity || {};
    if (current.length !== 1 || !edPublic || !xPublic) return false;
    if (session.deviceID && current[0].device_id !== session.deviceID) return false;
    const { ed25519_public_key: pem, x25519_public_key: x } = current[0], listed = pem && ed25519FromPEM(pem);
    return (!pem || (!!listed && toBase64(listed) === toBase64(edPublic))) && (!x || x === toBase64(xPublic));
}

/**
 * The number to compare for a device, or "" without a usable key. This device's
 * own comes from its real key, never from what the server lists.
 */
export async function numberOf(session, device) {
    const key = device.current ? session.identity?.edPublic : ed25519FromPEM(device.ed25519_public_key || "");
    return key ? deviceNumber(key).catch(() => "") : "";
}

/** A device number in three lines of four groups, so that it is easy to compare. */
export const numberLines = number => number.replace(/((?:\d+ ){3}\d+) /g, "$1\n");

/**
 * Confirms another device of the account for direct messages. number is what
 * the user compared with the one that device shows: exactly the key behind it
 * is signed. The encryption key must carry that device's own key claim.
 * remember stores the device, so that the server cannot hide it.
 */
export async function endorseDevice(session, target, number, remember = async () => {}) {
    if (!session.deviceID) throw new Error("this device is not registered yet");
    if (!target || target.current || target.device_id === session.deviceID || target.first_device || target.revoked_at) throw new Error("this device can no longer be confirmed");
    if (!target.ed25519_public_key || !target.x25519_public_key) throw new Error("the server does not share this device's keys");
    if (!validDeviceKeys(target.ed25519_public_key, target.x25519_public_key)) throw new Error("the device's keys are invalid");
    if (!number || await numberOf(session, target) !== number) throw new Error("the device's key does not match the number you compared");
    if (!hasKeyClaim(session.uniqueID, target)) throw new Error("this device has not proven its encryption key; sign in on it with an up-to-date noXa, then confirm it again");
    const { devices } = await listDevices(session.conn);
    if (!ownDeviceListed(session, devices)) throw new Error("the server lists a wrong key for this device; nothing was confirmed");
    const now = devices.find(d => d.device_id === target.device_id);
    if (now && (now.revoked_at || now.first_device || now.current)) throw new Error("this device can no longer be confirmed");
    if (now?.ed25519_public_key !== target.ed25519_public_key || now.x25519_public_key !== target.x25519_public_key) {
        throw new Error("the device's keys changed since its number was shown; compare it again");
    }
    const signature = sign(approvalTranscript(session.uniqueID, session.deviceID, target.ed25519_public_key, target.x25519_public_key), session.identity.edSecret);
    let binary = "";
    for (const byte of signature) binary += String.fromCharCode(byte);
    let result, failed;
    try { result = await deviceRequest(session.conn, { action: "endorse", device_id: target.device_id, signature: btoa(binary) }); } catch (error) { failed = error; }
    // Only a plain refusal says that the signature is not in use. Without an
    // answer the server may have taken it and hide the device.
    if (!(failed instanceof ProtocolError)) {
        // What cannot be stored now stays in memory and is stored with the next lookup.
        await remember({ deviceID: target.device_id, kind: target.kind, signingKey: ed25519FromPEM(target.ed25519_public_key), x25519: fromBase64(target.x25519_public_key) }).catch(() => {});
    }
    if (failed) throw failed;
    return result.device;
}

/**
 * Collects stored direct messages sent at or after since (seconds; 0 for
 * everything), newest first, capped at MAX_HISTORY_MESSAGES.
 * conversations: iterable of {peer, nickname, messages[]} (core/direct.js).
 */
export function historyMessagesSince(conversations, since = 0, ownUID = "") {
    const out = [];
    for (const conversation of conversations) {
        for (const m of conversation.messages || []) {
            if (typeof m.body !== "string" || !m.body || m.deleted || m.failed || m.queued || m.pending || m.verified === false) continue;
            // A disappearing message never travels: the history format has no
            // timer, so the new device would keep it forever.
            if (m.ttl > 0 || m.expiresAt || m.expired) continue;
            // A new-protocol record travels only as a readable record of the
            // authenticated archive (or one already transferred), with its
            // provenance; placeholders and unknown protocols never do.
            if (m.protocol && (m.protocol !== "noxa-olm-v1" || m.quarantined)) continue;
            const sentAt = Math.floor(Number(m.sentAt) || 0);
            if (sentAt < since) continue;
            out.push({
                // A legacy record without a sender is from this account (self)
                // or from the conversation's peer.
                peer: conversation.peer, peer_nickname: conversation.nickname || undefined, from: m.from || (m.self ? ownUID : conversation.peer), from_nickname: m.fromNickname || undefined,
                body: m.body, sent_at: sentAt, self: !!m.self || undefined, client_msg_id: m.id || undefined,
                ...(m.protocol ? { protocol: m.protocol, provenance: m.provenance === "transferred" ? "transferred" : "authenticated" } : {}),
            });
        }
    }
    out.sort((a, b) => b.sent_at - a.sent_at);
    return out.slice(0, MAX_HISTORY_MESSAGES);
}

/**
 * Packs messages (newest first) into sealed chunks, oldest chunk first, each
 * holding its messages oldest first. Returns {chunks: [base64 nonce||box],
 * kept}. Limits as in client/dm_history_copy.go buildHistoryChunks.
 */
// envelope {source, target, transfer, edSecret}: every chunk is a signed
// history envelope (history-envelope.js) bound to this transfer.
export function buildHistoryChunks(messages, recipientX25519, senderXSecret, { maxChunk = MAX_HISTORY_CHUNK, envelope } = {}) {
    if (!envelope) throw new Error("history chunks need a transfer envelope");
    const maxPlain = maxChunk - SEAL_OVERHEAD - HISTORY_ENVELOPE_RESERVE;
    const encoder = new TextEncoder();
    const groups = [];
    let current = [];
    let size = 2;
    let total = 0;
    let kept = 0;
    const flush = () => {
        if (current.length) {
            groups.push(current);
            total += size + SEAL_OVERHEAD;
        }
        current = [];
        size = 2;
    };
    for (const message of messages) {
        const raw = JSON.stringify(message);
        const length = encoder.encode(raw).length;
        if (length + 2 > maxPlain) continue;
        let add = length + (current.length ? 1 : 0);
        if (size + add > maxPlain) {
            flush();
            add = length;
        }
        if (!current.length && groups.length >= MAX_HISTORY_CHUNKS) break;
        if (total + size + add + SEAL_OVERHEAD > MAX_HISTORY_BYTES) break;
        current.push(raw);
        size += add;
        kept++;
    }
    flush();
    const chunks = [];
    for (let i = groups.length - 1; i >= 0; i--) {
        const records = `[${[...groups[i]].reverse().join(",")}]`;
        const plain = encodeHistoryChunk({ source: envelope.source, target: envelope.target, transfer: envelope.transfer, seq: groups.length - 1 - i, total: groups.length }, records, envelope.edSecret);
        chunks.push(sealDM(plain, recipientX25519, senderXSecret));
    }
    return { chunks, kept };
}

/**
 * Copies this phone's direct-message history of the last days days (-1:
 * everything) to another confirmed device of the account. The target's key
 * comes from the verified device directory, never from the caller.
 * onProgress({sent, total, messages}).
 */
export async function copyHistory(session, dm, deviceID, days, onProgress = () => {}) {
    if (!deviceID || deviceID === session.deviceID) throw new Error("choose another device");
    await dm.ready;
    const own = await dm.devicesOf(session.uniqueID, { refresh: true });
    if (!own.devices.some(d => d.deviceID === session.deviceID)) throw new Error("confirm this device before copying history");
    const target = own.devices.find(d => d.deviceID === deviceID);
    if (!target) throw new Error("this device is not confirmed for direct messages");
    const since = days > 0 ? Math.floor(Date.now() / 1000) - days * 86400 : 0;
    const { chunks, kept } = buildHistoryChunks(historyMessagesSince(dm.conversations.values(), since, session.uniqueID), target.x25519, session.identity.xSecret,
        { envelope: { source: session.deviceID, target: deviceID, transfer: crypto.randomUUID(), edSecret: session.identity.edSecret } });
    for (let seq = 0; seq < chunks.length; seq++) {
        await deviceRequest(session.conn, { action: "history_put", device_id: deviceID, history: { seq, total: chunks.length, data: chunks[seq] } }, 30000);
        onProgress({ sent: seq + 1, total: chunks.length, messages: kept });
    }
    return { total: chunks.length, messages: kept };
}
