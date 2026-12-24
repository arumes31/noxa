// Decorative motion runs on a fixed frame budget instead of the display's vsync.
// A 240 Hz monitor would otherwise drive every ambient canvas four times as
// often as the 60 Hz the effects were tuned for, for no visible benefit.
//
// Screen sharing, the video grid and camera previews deliberately do NOT go
// through this clock: their cadence follows the incoming media, not this cap.
export const ANIMATION_FPS = 30;
export const ANIMATION_FRAME_MS = 1000 / ANIMATION_FPS;

// Timer jitter means a wake-up can land a fraction early. Callers comparing
// timestamps need that slack, otherwise a 33.2 ms gap fails a 33.33 ms test and
// the effect aliases down to half rate.
export const ANIMATION_FRAME_SLACK_MS = 4;

const pending = new Map();
let nextHandle = 0;

// The timer must wake slightly before the budget expires. A timer never fires
// early, so waiting the full 33.33 ms on a 60 Hz display lands just after a
// vsync and the following requestAnimationFrame has to wait another 16.67 ms,
// yielding 20 fps rather than 30. Waking a little early lets the frame land on
// the vsync that completes the budget.
const PACED_TIMER_MS = ANIMATION_FRAME_MS - ANIMATION_FRAME_SLACK_MS;

// Drop-in replacement for requestAnimationFrame. The timer spends the frame
// budget first and only then asks for a real frame, so painting stays aligned
// to vsync (no tearing) while the wake-up rate stays at ANIMATION_FPS.
export function requestPacedFrame(callback) {
    const handle = ++nextHandle;
    const entry = { timer: 0, frame: 0 };
    pending.set(handle, entry);
    entry.timer = setTimeout(() => {
        entry.timer = 0;
        entry.frame = requestAnimationFrame(now => {
            pending.delete(handle);
            callback(now);
        });
    }, PACED_TIMER_MS);
    return handle;
}

export function cancelPacedFrame(handle) {
    const entry = pending.get(handle);
    if (!entry) return;
    if (entry.timer) clearTimeout(entry.timer);
    if (entry.frame) cancelAnimationFrame(entry.frame);
    pending.delete(handle);
}
