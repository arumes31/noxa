import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import decode from "jsqr";
import { SafetyScan, SafetyScheme, buildSafetyPayload, checkSafetyScan, accountPairDigest, deviceNumber, safetyNumber } from "../../shared/safety-qr.js";
import { qrModules } from "../src/ui/qr-image.js";
import { fileURLToPath } from "node:url";
import { MOBILE_PACKAGES, frontendNotices } from "../../tools/frontend-notices.mjs";

// Renders modules into RGBA pixels with a quiet zone, as a camera would see
// the code, and decodes them with the same jsQR the scanner uses.
function decodeModules(modules, scale = 4, quiet = 4) {
    const size = (modules.length + quiet * 2) * scale;
    const pixels = new Uint8ClampedArray(size * size * 4).fill(255);
    modules.forEach((row, y) => row.forEach((dark, x) => {
        if (!dark) return;
        for (let dy = 0; dy < scale; dy++) for (let dx = 0; dx < scale; dx++) {
            const at = (((y + quiet) * scale + dy) * size + (x + quiet) * scale + dx) * 4;
            pixels[at] = pixels[at + 1] = pixels[at + 2] = 0;
        }
    }));
    return decode(pixels, size, size)?.data ?? null;
}

test("a rendered safety code decodes back to its payload", async () => {
    const digest = await accountPairDigest({ uniqueID: "YWxpY2U=", signingKey: new Uint8Array(32).fill(1) }, { uniqueID: "Ym9i", signingKey: new Uint8Array(32).fill(2) });
    const payload = buildSafetyPayload({ scheme: SafetyScheme.account, me: "Ym9i", peer: "YWxpY2U=", digest });
    const scanned = decodeModules(qrModules(payload));
    assert.equal(scanned, payload);
    assert.equal(checkSafetyScan(scanned, { scheme: SafetyScheme.account, me: "YWxpY2U=", peer: "Ym9i", digest }), SafetyScan.match);
    // The code of older phones covers 64 bits of each key: never a match.
    const older = buildSafetyPayload({ scheme: SafetyScheme.fingerprint, me: "Ym9i", peer: "YWxpY2U=", digest });
    assert.equal(checkSafetyScan(older, { scheme: SafetyScheme.account, me: "YWxpY2U=", peer: "Ym9i", digest }), SafetyScan.otherScheme);
});

test("the safety number is the desktop's and covers the signing keys", async () => {
    const vector = JSON.parse(readFileSync(new URL("../../shared/safety-number-vector.json", import.meta.url), "utf8"));
    const account = ({ unique_id: uniqueID, signing_key: key }) => ({ uniqueID, signingKey: Uint8Array.from(Buffer.from(key, "hex")) });
    const alice = account(vector.alice), bob = account(vector.bob);
    const digest = await accountPairDigest(alice, bob);
    assert.equal(digest, vector.digest);
    assert.equal(safetyNumber(digest), vector.number);
    assert.equal(safetyNumber(await accountPairDigest(bob, alice)), vector.number);
    const foreign = account({ ...vector.bob, signing_key: vector.foreign_signing_key });
    assert.equal(safetyNumber(await accountPairDigest(alice, foreign)), vector.foreign_number);
    assert.notEqual(vector.foreign_number, vector.number);
    assert.equal(await deviceNumber(bob.signingKey), vector.bob_device_number);
    assert.equal(await deviceNumber(foreign.signingKey), vector.foreign_device_number);
    await assert.rejects(deviceNumber(new Uint8Array(31)), TypeError);
    for (const bad of ["", undefined, "ab", digest.toUpperCase()]) assert.throws(() => safetyNumber(bad), TypeError);
    // A separator inside an account ID could stand for another pair.
    for (const uniqueID of ["", "a|b", undefined]) await assert.rejects(accountPairDigest(alice, { ...bob, uniqueID }), TypeError);
});

test("third-party notices cover the QR libraries the app bundles", () => {
    const notices = frontendNotices(fileURLToPath(new URL("../node_modules/", import.meta.url)), MOBILE_PACKAGES);
    assert.match(notices, /^jsqr 1\.4\.0 \(Apache-2\.0\)$/m);
    assert.match(notices, /^qrcode-generator 2\.0\.4 \(MIT\)$/m);
    assert.match(notices, /Copyright \(c\) 2009 Kazuhiko Arase/);
    assert.match(notices, /Permission is hereby granted/);
});
