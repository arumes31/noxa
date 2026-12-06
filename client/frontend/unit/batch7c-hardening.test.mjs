import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { describe, it } from "node:test";
import { moduleSource } from "./module-source.mjs";

async function source(path) {
    return readFile(new URL(path, import.meta.url), "utf8");
}

describe("Batch 7C frontend hardening contracts", () => {
    // Review task 4 P3-4: the page never connects to another host itself (the
    // native side owns every network connection), so injected script cannot
    // exfiltrate media keys or messages with fetch/WebSocket.
    it("restricts connect-src to the app itself", async () => {
        const html = await source("../index.html");
        const connect = html.match(/connect-src ([^;]*);/)?.[1] || "";
        assert.equal(connect, "'self' blob: data:");
        assert.doesNotMatch(connect, /https:|wss:|ws:|http:|\*/);
    });
    it("opens About links externally and makes late version updates harmless", async () => {
        const menu = await source("../src/menu.js");
        assert.match(menu, /https:\/\/github\.com\/arumes31\/noxa/);
        assert.match(menu, /https:\/\/github\.com\/arumes31\/noxa\/issues/);
        assert.match(menu, /rel="noopener noreferrer"/);
        assert.match(menu, /overlay\.isConnected\s*&&\s*versionEl\.isConnected/);
        assert.match(menu, /openExternalURL\(link\.href\)/);
    });

    it("keeps chat retries scoped and attachment previews safe and lazy", async () => {
        const chat = moduleSource("chat-ui");
        assert.match(chat, /const previewScope = captureScope\(\(\) => readInlineAttachmentScope\(chID\)\)/);
        assert.match(chat, /if \(!previewIsCurrent\(\)\) return;[\s\S]{0,120}wrap\.textContent = ""/);
        assert.match(chat, /el\.preload = "none"/);
        assert.match(chat, /el\.loading = "lazy"/);
        assert.match(chat, /el\.decoding = "async"/);
        assert.match(chat, /const retryFiles = \[\]/);
        assert.match(chat, /pendingFiles = \[\.\.\.retryFiles, \.\.\.pendingFiles\]/);
        assert.match(chat, /if \(err\) \{[\s\S]{0,120}return;/);
    });

    it("contains control-bridge errors and emits one ICE warning per outage", async () => {
        const main = moduleSource("main");
        assert.match(main, /await window\.go\.main\.App\.DisconnectTab\(sourceTabID\);[\s\S]{0,600}catch \{[\s\S]{0,600}toast\(t\("runtime.disconnectFailed"\), "warn", "conn"\)/);
        assert.match(main, /void window\.go\.main\.App\.SendICECandidateForTab\([\s\S]{0,180}\)\.catch\(\(\) => \{\}\)/);
        assert.match(main, /const ICE_BACKOFF_MS = \[1000, 2000, 5000, 15000\]/);
        assert.match(main, /const ICE_FIRST_RESTART_MS = \{ failed: 0, disconnected: 500 \}/);
        assert.match(main, /window\.addEventListener\("online", nudgeICERestart\)/);
        assert.match(main, /let iceFailureNotified = false/);
        assert.match(main, /if \(!iceFailureNotified\) \{[\s\S]{0,180}toast\(t\("runtime.voiceUnstable"\)/);
        assert.doesNotMatch(main, /sysMsg\("ice restart failed/);
    });

    it("prevents a stale checksum restoration timer from changing an old row", async () => {
        const files = await source("../src/files-ui.js");
        assert.match(files, /const current = \(\) => fileViewIsCurrent\(scope\) && tr\.isConnected && sha\?\.isConnected/);
        assert.match(files, /setTimeout\(\(\) => \{\s*if \(!current\(\)\) return;/);
    });
});
