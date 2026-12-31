import { expect, test } from "@playwright/test";

// Task 4 review P3-8: the identity-change sheet shows the safety number with
// the key that a confirmation pins (dm.trustNewIdentity), not only the contact's name.
test("the identity-change sheet shows the safety number being confirmed", async ({ page }) => {
    await page.goto("http://127.0.0.1:5175/app/ui-tests/layout.html?view=chat");
    const number = "11111 22222 33333 44444 55555 00001 11111 22222 33333 44444 55555 00002";
    const result = page.evaluate(async value => {
        const { confirmIdentityChange } = await import("/app/src/ui/message-view.js");
        return confirmIdentityChange("Bob", value);
    }, number);
    const dialog = page.getByRole("dialog");
    await expect(dialog).toContainText("Bob");
    await expect(dialog.locator(".trust-number")).toHaveText(`New safety number: ${number}`);
    await dialog.getByRole("button", { name: "Trust new identity" }).click();
    expect(await result).toBe(true);
});

test("cancelling the identity-change sheet trusts nothing", async ({ page }) => {
    await page.goto("http://127.0.0.1:5175/app/ui-tests/layout.html?view=chat");
    const result = page.evaluate(async () => {
        const { confirmIdentityChange } = await import("/app/src/ui/message-view.js");
        return confirmIdentityChange("Bob", "ffff");
    });
    await page.getByRole("dialog").getByRole("button", { name: "Cancel" }).click();
    expect(await result).toBe(false);
});
