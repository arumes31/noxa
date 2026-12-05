// Most encrypted-media modules live once in /shared. The worker imports
// livekit-client, which resolves only from a package directory, so it and the
// modules that reach it by relative path stay as copies in both clients. This
// test keeps them identical (the path to /shared differs by one level) and
// the worker library pinned to the same version.
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const FILES = ["media-e2ee.js", "media-e2ee.worker.js", "media-session.js", "call-media-e2ee.js"];
// Imports turndown, so it stays a copy too, in src/core.
const CORE_FILES = ["rich-paste.js"];
const here = new URL("../src/core/media-e2ee/", import.meta.url);
const core = new URL("../src/core/", import.meta.url);
const desktop = new URL("../../client/frontend/src/", import.meta.url);

test("PWA media E2EE modules are identical to the desktop's", () => {
    for (const file of FILES) assert.equal(readFileSync(new URL(file, here), "utf8").replaceAll('"../../../../shared/', '"../../../shared/'), readFileSync(new URL(file, desktop), "utf8"), file);
});

test("PWA copies of the desktop's shared modules are identical", () => {
    for (const file of CORE_FILES) assert.equal(readFileSync(new URL(file, core), "utf8"), readFileSync(new URL(file, desktop), "utf8"), file);
});

test("both clients pin the same maintained LiveKit worker version", () => {
    const mobile = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8")).dependencies["livekit-client"];
    const frontend = JSON.parse(readFileSync(new URL("../../client/frontend/package.json", import.meta.url), "utf8")).dependencies["livekit-client"];
    assert.equal(mobile, "2.23.0");
    assert.equal(frontend, mobile);
});
