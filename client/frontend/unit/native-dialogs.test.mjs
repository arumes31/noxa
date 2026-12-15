import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { describe, it } from "node:test";
import { moduleSource } from "./module-source.mjs";

describe("workspace dialog actions", () => {
    it("uses shared modal prompts instead of native blocking dialogs", async () => {
        for (const source of [await readFile(new URL("../src/files-ui.js", import.meta.url), "utf8"), moduleSource("chat-ui")]) {
            assert.doesNotMatch(source, /\b(?:prompt|confirm)\s*\(/);
        }
    });
});
