# egui spike report (short form)

The spike agent could not write this file itself; its full report is in the
session that ran it. This is the summary, written by the coordinator.

egui / eframe 0.38.1 (MIT OR Apache-2.0), wgpu renderer, release build, on a
Hyper-V machine without a GPU (software DirectX 12, 32 Hz remote display).

| Item | Result |
|---|---|
| Screenshot | `screenshot-1280x800.png`, matches the reference to about 1px; 2.3% of pixels differ, mostly text edges |
| Private memory | 308.6 MB with 30 messages, 309.4 MB with 10,000 (301-318 over runs); working set 95 MB |
| Text selection | works, also across two messages on screen (injected events) |
| Colour emoji | works; needs the `color_fonts` feature of `epaint` and the system font |
| Accessibility | UI Automation tree with 126 elements; names and roles written by hand; only rows on screen |
| Binary | 15.5 MiB, no DLLs |
| Lines of Rust | 2,173 (main.rs 1,976) |
| Frameless window | buttons and double-click work; drag, resize, snap not tested; snap-layout flyout does not work |
| SVG icons | `egui_extras` + resvg, sharp at 1.25 and 1.5, tinted; two-colour icons cannot be tinted |
| Animation | per-frame code; whole window repaints (152 frames in 5 s against 3 idle); 38.9% of one core |
| Reduce motion | one Win32 call at start |
| Clean build | 3 min 46 s |

Not done: the voice screenshot, real mouse and keyboard checks, a real GPU,
a real screen reader, the JavaScript canvas layer of the speaking avatar.

Judgement of the spike: possible but heavy. Positions, states, the virtual
list, accessibility names, the window frame and every animation are written
by hand, and there is no style sheet.
