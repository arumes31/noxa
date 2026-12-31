// dm-tools.js — the direct message header menu: safety number, call
// history, export and deleting this device's copy of the conversation.
import { app, startCall } from "../app.js";
import { callsWith, clearCalls } from "../core/call-log.js";
import { Trust } from "../core/direct.js";
import { formatDuration } from "../core/voice-notes.js";
import { t } from "../i18n.js";
import { clock, h, sheet, toast } from "./dom.js";
import { icon } from "./icons.js";
import { panel } from "./conversation-tools.js";
import { SafetyScan, SafetyScheme, accountPairDigest, buildSafetyPayload, checkSafetyScan, fingerprintPairDigest, safetyNumber } from "../../../shared/safety-qr.js";
import { qrSvg } from "./qr-image.js";
import { scanQR } from "./qr-scanner.js";

/**
 * The digest and the number for the pair, or null when a key is missing: a
 * number over anything else must never be shown.
 */
export async function pairSafety(me, ownKey, peer, peerKey) {
    try {
        const digest = await accountPairDigest({ uniqueID: me, signingKey: ownKey }, { uniqueID: peer, signingKey: peerKey });
        return { digest, number: safetyNumber(digest) };
    } catch {
        return null;
    }
}

/**
 * The safety number sheet: the number, its QR code and "Mark as verified".
 * onChange runs after the verification changed.
 */
export async function showSafetyNumber(peer, name, onChange) {
    const dm = app.dm;
    const session = app.session;
    const [contact, own] = await Promise.all([dm.devicesOf(peer), dm.devicesOf(session.uniqueID)]);
    const trusted = contact.trust === Trust.ok;
    const me = session.uniqueID;
    // The number and the code cover both accounts' full signing keys; the
    // desktop shows the same. legacy is the digest phones before it show.
    const safety = trusted ? await pairSafety(me, own.signingKey, peer, contact.signingKey) : null;
    const digest = safety?.digest || "";
    const input = h("input", { type: "checkbox", role: "switch", checked: trusted && contact.verified, disabled: !safety });
    input.onchange = async () => {
        input.disabled = true;
        try {
            await dm.setVerified(peer, input.checked, { fingerprint: contact.fingerprint });
            onChange?.();
        } catch (error) {
            input.checked = !input.checked;
            toast(t("common.error", { error: error.message }), "warn");
        }
        input.disabled = false;
    };
    // (205) Both phones show a code for the pair; scanning the contact's code
    // compares both keys at once. Only a match verifies.
    const legacy = digest && contact.fingerprint && own.fingerprint
        ? await fingerprintPairDigest({ uniqueID: me, fingerprint: own.fingerprint }, { uniqueID: peer, fingerprint: contact.fingerprint }).catch(() => "")
        : "";
    let code = null;
    if (digest) {
        try {
            code = qrSvg(buildSafetyPayload({ scheme: SafetyScheme.account, me, peer, digest }), t("safety.qrAlt", { name }));
        } catch { code = null; }
    }
    const result = h("p", { class: "safety-scan-result", role: "status", hidden: true });
    const scan = code ? h("button", { type: "button", class: "btn btn-block" }, t("safety.scan")) : null;
    if (scan) scan.onclick = async () => {
        const pair = { scheme: SafetyScheme.account, me, peer, digest };
        const messages = {
            [SafetyScan.invalid]: t("safety.scanInvalid"),
            [SafetyScan.wrongPair]: t("safety.scanWrongPair", { name }),
            [SafetyScan.otherScheme]: t("safety.scanOtherScheme"),
        };
        const verdict = await scanQR({
            labels: { title: t("safety.scanTitle", { name }), hint: t("safety.scanHint", { name }), cancel: t("link.cancel"), unavailable: t("safety.scanUnavailable") },
            accept: text => {
                let outcome = checkSafetyScan(text, pair);
                if (outcome === SafetyScan.otherScheme && legacy) {
                    const older = checkSafetyScan(text, { ...pair, scheme: SafetyScheme.fingerprint, digest: legacy });
                    if (older !== SafetyScan.otherScheme) outcome = older;
                }
                return outcome === SafetyScan.match || outcome === SafetyScan.mismatch ? { done: true, value: outcome } : { message: messages[outcome] };
            },
        });
        if (!verdict) return;
        result.hidden = false;
        if (verdict !== SafetyScan.match) {
            result.className = "safety-scan-result error";
            result.textContent = t("safety.scanMismatch", { name });
            return;
        }
        try {
            await dm.setVerified(peer, true, { fingerprint: contact.fingerprint });
            input.checked = true;
            result.className = "safety-scan-result ok";
            result.textContent = t("safety.scanMatch", { name });
            onChange?.();
        } catch (error) {
            toast(t("common.error", { error: error.message }), "warn");
        }
    };
    panel(t("safety.title"), h("div", { class: "safety" },
        h("p", { class: "hint" }, t("safety.hint", { name })),
        safety ? h("p", { class: "safety-number mono" }, safety.number) : null,
        safety ? h("p", { class: "hint" }, t("safety.version")) : null,
        safety ? null : h("p", { class: "error" }, own.block ? t(`dm.error.${own.block.code}`) : t(contact.trust === Trust.changed ? "safety.changed" : "safety.unavailable", { name })),
        code ? h("figure", { class: "safety-qr" }, code, h("figcaption", { class: "hint" }, t("safety.qrHint", { name }))) : null,
        scan, result,
        h("label", { class: "toggle" },
            h("span", { class: "row-main" }, h("span", { class: "row-title" }, t("safety.verify")), h("span", { class: "row-sub" }, t("safety.verifyHint"))),
            input)));
}

function callLine(record) {
    const label = t(`calls.${record.direction}.${record.outcome}`);
    const when = new Date(record.startedAt);
    return h("li", { class: "row call-record" },
        h("span", { class: `call-icon ${record.outcome}`, "aria-hidden": "true" }, icon("phone")),
        h("span", { class: "row-main" },
            h("span", { class: "row-title" }, label),
            h("span", { class: "row-sub" }, [when.toLocaleDateString(), clock(record.startedAt / 1000), record.duration ? formatDuration(record.duration) : ""].filter(Boolean).join(" · "))));
}

/** The calls with peer, newest first, with a call-back button. */
export async function showCalls(peer, name) {
    const records = [...await callsWith(peer)].reverse();
    const callBack = h("button", { class: "btn btn-primary btn-block", type: "button" }, icon("phone"), " ", t("calls.callBack", { name }));
    const view = panel(t("calls.title"), h("div", { class: "call-history" },
        callBack,
        records.length ? h("ul", { class: "list" }, records.map(callLine)) : h("p", { class: "hint" }, t("calls.empty"))));
    callBack.onclick = () => {
        view.close();
        startCall(peer).catch(error => toast(error.code ? t(`call.error.${error.code}`) : error.message, "warn"));
    };
}

/** Deletes this device's copy of the conversation and its calls after confirming. */
export async function deleteLocalHistory(peer, name) {
    const sure = await sheet(t("dmTools.deleteTitle"), t("dmTools.deleteBody", { name }), [
        { label: t("link.cancel"), value: false },
        { label: t("dmTools.deleteConfirm"), value: true, danger: true },
    ]);
    if (!sure) return false;
    await app.dm.deleteHistory(peer);
    await clearCalls(peer);
    toast(t("dmTools.deleted"));
    return true;
}
