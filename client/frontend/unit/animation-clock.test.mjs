import test from "node:test";
import assert from "node:assert/strict";

// The scheduler asks for a real frame only after the budget has elapsed, so the
// stub resolves immediately and the measured delay comes from the timer alone.
globalThis.requestAnimationFrame = callback => { callback(performance.now()); return 1; };
globalThis.cancelAnimationFrame = () => {};

const { ANIMATION_FPS, ANIMATION_FRAME_MS, cancelPacedFrame, requestPacedFrame } =
    await import("../src/animation-clock.js");

test("decorative motion is capped at 30 fps, not the display refresh rate", () => {
    assert.equal(ANIMATION_FPS, 30);
    assert.equal(ANIMATION_FRAME_MS, 1000 / 30);
});

test("a paced frame waits out the budget instead of firing at vsync", async () => {
    const started = performance.now();
    const fired = await new Promise(resolve => requestPacedFrame(() => resolve(performance.now())));
    // A vsync-driven callback on a 240 Hz display would arrive within ~4 ms.
    assert.ok(fired - started >= ANIMATION_FRAME_MS - 2,
        `fired after ${(fired - started).toFixed(1)} ms, expected at least ${ANIMATION_FRAME_MS} ms`);
});

test("handles are truthy so callers can use 0 as the idle sentinel", () => {
    const first = requestPacedFrame(() => {});
    const second = requestPacedFrame(() => {});
    assert.ok(first > 0 && second > 0);
    assert.notEqual(first, second);
    cancelPacedFrame(first);
    cancelPacedFrame(second);
});

test("cancelling before the budget elapses stops the callback", async () => {
    let ran = false;
    const handle = requestPacedFrame(() => { ran = true; });
    cancelPacedFrame(handle);
    await new Promise(resolve => setTimeout(resolve, ANIMATION_FRAME_MS * 3));
    assert.equal(ran, false);
});

test("cancelling an unknown or already finished handle is a no-op", async () => {
    await new Promise(resolve => requestPacedFrame(handle => { cancelPacedFrame(handle); resolve(); }));
    assert.doesNotThrow(() => cancelPacedFrame(0));
    assert.doesNotThrow(() => cancelPacedFrame(9999));
});
