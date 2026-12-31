// Writes media-key-vectors.json from the web client's key code: node generate-keys.mjs
import { writeFileSync } from "node:fs";
import { SLOTS } from "../../../../../shared/media-e2ee-core.js";
import { buildMediaKeyBody, membershipDigest, ratchetKeys } from "../../../../../shared/media-keys.js";
const hex = b => Buffer.from(b).toString("hex");
const keys = Object.fromEntries(SLOTS.map((s, n) => [s, Uint8Array.from({ length: 32 }, (_, i) => (i * 5 + n * 31) & 255)]));
const all = k => Object.fromEntries(SLOTS.map(s => [s, hex(k[s])]));
const next = await ratchetKeys(keys);
const members = [{ principal: "zed", device: "d1" }, { principal: "anna", device: "d2" }, { principal: "anna", device: "d10" }, { principal: "zed", device: "d1" }];
const digest = await membershipDigest(members);
writeFileSync(new URL("./media-key-vectors.json", import.meta.url), JSON.stringify({
    keys: all(keys), ratcheted: all(next), twice: all(await ratchetKeys(next)), members, digest,
    body: buildMediaKeyBody({ channelID: 5, epoch: 1700000000123, nowSeconds: 1700000000, client: "c7", session: "abc.r1", kid: 3, members: digest, count: 3, keys }),
}, null, 1) + "\n");
