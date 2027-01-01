import { expect, test } from "@playwright/test";

// What the user sees when a server wants a foreign key confirmed. The number of
// the device in hand stands alone above the list and comes from its own key;
// the list shows no number, and no name can pass for one.
const cases = {
    "an honest server": {},
    "a foreign key for this device": { ownKey: "foreign", warned: true },
    "a foreign device under this device's name": { ownName: "Firefox", otherName: "Anna's phone" },
    "a foreign number as this device's name": { ownName: "FOREIGN", otherName: "Anna's phone" },
    "another device marked as this one": { swapMark: true, warned: true },
    // The server claims the foreign device is confirmed. This device is new, so
    // it cannot check that and must not show the foreign number at all.
    "a new device": { untrusted: true, confirmed: true },
    // The server lists another key than the one this account has signed.
    "a confirmed device with another listed key": { signed: true, confirmed: true },
    "this device listed a second time": { twice: true },
    // A device this account confirmed is missing from the server's list.
    "a hidden device": { hidden: true },
};
for (const [name, setup] of Object.entries(cases)) test(name, async ({ page }) => {
    // A small phone: every group of the number must be readable there.
    await page.setViewportSize({ width: 320, height: 640 });
    const readable = async locator => expect(await locator.evaluateAll(nodes => nodes.map(node => {
        const range = document.createRange();
        range.selectNodeContents(node);
        const text = range.getBoundingClientRect(), box = node.getBoundingClientRect();
        return node.scrollWidth <= node.clientWidth && node.scrollHeight <= node.clientHeight + 1
            && text.left >= 0 && text.right <= innerWidth && text.right <= box.right + 1 && text.bottom <= box.bottom + 1;
    }))).toEqual(Array(await locator.count()).fill(true));
    await page.goto("http://127.0.0.1:5175/app/ui-tests/layout.html?view=chat");
    const { own, other } = await page.evaluate(async setup => {
        const { generateIdentity, publicKeyPEM, toBase64 } = await import("/app/src/core/crypto.js");
        const { numberOf } = await import("/app/src/core/devices.js");
        const { app } = await import("/app/src/app.js");
        const { ownNumberBlock, renderDeviceList } = await import("/app/src/ui/devices.js");
        const [me, foreign, listed] = [generateIdentity(), generateIdentity(), generateIdentity()];
        const session = { uniqueID: "uid-1", deviceID: "mine", identity: me, conn: { request: async (_type, request) => ({ action: request.action, devices }) } };
        const device = (id, name, identity, extra) => ({ device_id: id, name, kind: "web", fingerprint: "abcd 1234 abcd 1234",
            ed25519_public_key: publicKeyPEM(identity.edPublic), x25519_public_key: toBase64(identity.xPublic), ...extra });
        const other = await numberOf(session, device("tablet", "", foreign));
        const devices = [
            device("mine", (setup.ownName || "This phone").replace("FOREIGN", other), setup.ownKey ? foreign : me, { current: !setup.swapMark, confirmed: true }),
            device("tablet", setup.otherName || "Tablet", setup.swapMark ? me : setup.signed ? listed : foreign, { current: !!setup.swapMark, confirmed: !!setup.confirmed }),
        ];
        if (setup.twice) devices.push(device("unknown", "Unknown PC", me, { confirmed: true }));
        const trusted = [...(setup.untrusted ? [] : [["mine", me]]), ...(setup.signed ? [["tablet", foreign]] : [])].map(([deviceID, key]) => ({ deviceID, signingKey: key.edPublic, x25519: key.xPublic }));
        app.dm = { devicesOf: async () => ({ devices: trusted }), canSend: async () => trusted.length > 0,
            hiddenDevices: async () => setup.hidden ? [{ ...device("laptop", "", listed), hidden: true, reason: "directory" }] : [] };
        const list = document.createElement("ul");
        list.id = "device-list";
        list.className = "list";
        document.body.replaceChildren(ownNumberBlock(session), list);
        await renderDeviceList(session, list, { refresh() {}, revokeButton: row => row.current ? null : Object.assign(document.createElement("button"), { textContent: "Revoke" }) });
        return { own: await numberOf(session, { current: true }), other };
    }, setup);
    expect(own).not.toBe(other);
    const block = page.getByRole("region", { name: "Number of this device" }), list = page.locator("#device-list");
    const value = block.locator(".device-number");
    await expect(value).toHaveText(own);
    await readable(value);
    expect((await value.evaluate(node => node.innerText)).split("\n").map(line => line.trim().split(" ").length)).toEqual([4, 4, 4]);
    // The only number on the page is this device's own one.
    const text = (await page.locator("body").innerText()).replace(/\s+/g, " ");
    expect(text).not.toContain(other);
    expect(text.match(/\d{5} \d{5}/g)).toHaveLength(6);
    await expect(list).not.toContainText(/abcd 1234|\d{5}/);
    await expect(list.getByRole("alert")).toHaveCount(setup.warned || setup.signed || setup.twice || setup.hidden ? 1 : 0);
    if (setup.twice) {
        const row = list.getByRole("listitem").filter({ hasText: "Unknown PC" });
        await expect(row.getByRole("alert")).toContainText("lists this device a second time");
        await expect(row.getByRole("button")).toHaveText(["Rename"]);
    }
    if (setup.hidden) {
        const row = list.getByRole("listitem").filter({ hasText: "missing from the server's list" });
        await expect(row.getByRole("alert")).toContainText("still receives your private messages");
        await expect(row.getByRole("button")).toHaveText(["Compare number", "Sign out"]);
    }
    if (setup.signed) await expect(list.getByRole("alert")).toContainText("another key for this device");
    const otherName = setup.otherName || "Tablet";
    const confirm = list.getByRole("button", { name: `Confirm ${otherName}` }), compare = list.getByRole("button", { name: `Compare the number of ${otherName}` });
    const blocked = setup.warned || setup.untrusted;
    await expect(confirm).toHaveCount(blocked || setup.signed ? 0 : 1);
    await expect(compare).toHaveCount(setup.signed ? 1 : 0);
    if (blocked) return;
    await (setup.signed ? compare : confirm).click();
    const dialog = page.getByRole("dialog");
    await expect(dialog).toContainText(other);
    await expect(dialog).toContainText("Number of this device");
    await readable(dialog.locator(".sheet-body"));
    await readable(dialog);
});
