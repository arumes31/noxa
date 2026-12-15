// The service worker build lists the app build's scripts and styles, so the
// worker caches them at install. Only files that exist are listed: one
// missing URL would fail the whole install.
import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import config from "../vite.sw.config.js";

test("the worker build names the built scripts and styles under /app/assets/", () => {
    const outDir = mkdtempSync(join(tmpdir(), "noxa-sw-"));
    try {
        mkdirSync(join(outDir, "assets"));
        writeFileSync(join(outDir, "index.html"), "<!doctype html>");
        for (const name of ["index-abc.js", "chat-def.js", "index-ghi.css", "font-jkl.woff2"]) writeFileSync(join(outDir, "assets", name), "");
        const plugin = config.plugins.find(p => p.name === "noxa-shell-build");
        plugin.configResolved({ build: { outDir } });
        const { code } = plugin.renderChunk("const build = __SHELL_BUILD__, assets = __SHELL_ASSETS__;");
        const assets = JSON.parse(code.slice(code.indexOf("assets = ") + 9, -1));
        assert.deepEqual(assets, ["/app/assets/chat-def.js", "/app/assets/index-abc.js", "/app/assets/index-ghi.css"]);
        assert.match(code, /^const build = "[0-9a-f]{12}",/);
    } finally {
        rmSync(outDir, { recursive: true, force: true });
    }
});
