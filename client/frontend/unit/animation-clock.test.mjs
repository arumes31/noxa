import test from "node:test";
import assert from "node:assert/strict";

// The scheduler asks for a real frame only after the budget has elapsed, so the
// stub resolves immediately and the measured delay comes from the timer alone.
globalThis.requestAnimationFrame = callback => { callback(performance.now()); return 1; };
globalThis.cancelAnimationFrame = () => {};

const { ANIMATION_FPS, ANIMATION_FRAME_MS, ANIMATION_FRAME_SLACK_MS, cancelPacedFrame, requestPacedFrame } =
    await import("../src/animation-clock.js");

test("decorative motion is capped at 30 fps, not the display refresh rate", () => {
    assert.equal(ANIMATION_FPS, 30);
    assert.equal(ANIMATION_FRAME_MS, 1000 / 30);
});

test("a paced frame waits out the budget instead of firing at vsync", async () => {
    const started = performance.now();
    const fired = await new Promise(resolve => requestPacedFrame(() => resolve(performance.now())));
    // The timer wakes a slack early so the real frame lands on the vsync that
    // completes the budget; waiting the full budget would miss it at 60 Hz and
    // halve the rate. A vsync-driven callback at 240 Hz would arrive in ~4 ms.
    const expected = ANIMATION_FRAME_MS - ANIMATION_FRAME_SLACK_MS;
    assert.ok(fired - started >= expected - 2,
        `fired after ${(fired - started).toFixed(1)} ms, expected at least ${expected} ms`);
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
    // The callback receives the frame timestamp, so the handle has to come from
    // the return value for this to exercise a genuinely completed entry.
    let handle = 0;
    await new Promise(resolve => { handle = requestPacedFrame(() => resolve()); });
    assert.ok(handle > 0);
    assert.doesNotThrow(() => cancelPacedFrame(handle));
    assert.doesNotThrow(() => cancelPacedFrame(0));
    assert.doesNotThrow(() => cancelPacedFrame(9999));
});
