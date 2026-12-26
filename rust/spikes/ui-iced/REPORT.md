# iced spike: report

The same screen as `../reference/chat-1280x800.png`, built with iced.
Tasks (a) to (e), real icons, the full top bar, the voice state as a bonus, and the speaking animation are done.

| | |
|---|---|
| Toolkit | iced 0.14.0 from crates.io (iced_widget 0.14.2, iced_winit 0.14.1, wgpu 27.0.1, cosmic-text 0.15.0, winit 0.30.13) |
| Licence | MIT |
| Features used | default (wgpu renderer with tiny-skia fallback) plus `image-without-codecs`, `svg`, `advanced` |
| Rust | 1.99.1, `x86_64-pc-windows-msvc` |
| Clean release build | **4 min 12 s** (`cargo clean`, then `cargo build --release`; 24 cores; other spikes were compiling on the same machine, so the number is rough; an earlier clean build without the `svg` feature took 2 min 39 s). 440 packages in `Cargo.lock` (all platforms and the test crate included) |
| Test machine | Windows 11 in a Hyper-V virtual machine, used over Remote Desktop. Windows lists two display adapters: "Microsoft Hyper-V Video" and "Microsoft Remote Display Adapter" (32 Hz). All CPU, GPU and memory numbers below are from this machine. Which adapter wgpu picked was not checked. Numbers on a normal desktop PC with its own graphics card were not measured |
| Renderer | iced has two: **wgpu** (GPU, the default, used for everything below unless it says otherwise) and **tiny-skia** (CPU). The same binary holds both; `ICED_BACKEND=tiny-skia` switches. The difference is large, see items 2, 3 and 11 |

## How to run

```sh
export RUSTUP_TOOLCHAIN=1.99.1-x86_64-pc-windows-msvc   # see "Toolchain note" at the end
cargo run --release                       # 30 messages
cargo run --release -- --messages 10000
cargo run --release -- --voice            # the state of chat-voice-1280x800.png
cargo run --release -- --speaking         # start with the speaking animation on; the S key toggles it
cargo test --release                      # 5 tests, headless
```

Other flags: `--screenshot <png>` (takes the picture with iced's own screenshot call and exits), `--delay <ms>`,
`--scale <factor>`, `--no-window` (build all rows, to compare), `--timing`, `--force-motion`.
Set `ICED_BACKEND=tiny-skia` to use the CPU renderer.
`measure.ps1` holds every measurement of this report.

The data, the link picture, the icons and the logo are read at run time from `../reference/`.
The two fonts are compiled into the program.

## The eleven items

### 1. Screenshot

- `screenshot-1280x800.png`: 30 messages, at the end, pointer outside. 1280x800, scale factor 1 (the program prints `screenshot 1280x800 scale 1`). The window has no OS frame, so the picture is the whole window.
- `screenshot-voice-1280x800.png`: the bonus voice state.
- `screenshot-10000-end.png`: 10,000 messages at the end. The last row is the copy of message 10 with the time 16:11, as the scaling rule says.
- `screenshot-tiny-skia-1280x800.png`: the main picture drawn by the CPU renderer. It looks the same.
- `hover-evidence.png`: the close button and a message row with the pointer on them (item 9 and task d).
- Taken with iced's own `window::screenshot`. I looked at all of them, and at the first two next to the reference and as a red/cyan overlay.

Result: columns, bars, rows, cards, icons and texts are in the same places. Most text and rows are within 1 to 2 pixels of the reference (judged by eye on the overlay, not counted). The list of differences is in "What did not match" below.

### 2. and 3. Private memory

| State | PrivateMemorySize64, wgpu (default) | Runs | tiny-skia (one run) |
|---|---|---|---|
| 30 messages, idle | about **83 MB** | 81.7, 84.6, 83.0 | 14.5 MB |
| 10,000 messages, idle | about **85 MB** | 84.4, 86.4, 84.1 | 14.8 MB |

How: `measure.ps1 -Mode mem`. It starts the release build, waits 12 seconds (about 2 to settle, 10 idle), then reads `Get-Process -Id <pid>` `PrivateMemorySize64`. Same way for both.

The two numbers are almost the same because only the rows near the viewport are built (see task (b) below). About 68 MB of the 83 MB belong to the wgpu renderer: the same program with the CPU renderer needs 15 MB. An earlier build without the SVG feature gave 83 MB and 65 MB on single runs, so one run can be off by 20 MB.

### 4. Is text selectable?

**No.** Message text cannot be selected with the mouse, not in one message and not across messages. iced 0.14 `text` and `rich_text` have no selection code (read in the source: `iced_widget/src/text/rich.rs`, `iced_core/src/widget/text.rs`). Not tried by hand; there is nothing to try.

The only selectable text is inside `text_input` and `text_editor`. A read-only `text_editor` per message would give selection inside one message, never across messages; I did not build that. Selection across messages needs a custom chat-log widget.

### 5. Do emoji render in colour?

**Yes.** 👍🏽 is one glyph with the skin tone; 😀 👍 🎉 and 🕐 are in colour (looked at in the screenshot). The font is the system font **Segoe UI Emoji**, found by cosmic-text's font fallback. It is **not bundled**; on a system without a colour emoji font there would be no emoji.

Side effect: characters such as ↪ ▶ ✕ ☷ ▥ also fall back to the emoji font and come out as blue emoji pictures. The spike names "Segoe UI Symbol" for those (a Windows system font). A real app must bundle a symbol font or use SVG icons for them.

### 6. What a screen reader sees

**Nothing.** iced 0.14 has no accessibility tree. No iced 0.14 crate uses AccessKit (searched the sources). UI Automation query (`measure.ps1 -Mode uia`):

```
root: name="noXa iced spike" type=ControlType.Window class=Window Class
descendants: 0
```

So a screen reader gets the window title and nothing else: no messages, no channel list, no member list, no composer. Not checked with Narrator itself; the empty UIA tree already answers it.

### 7. Binary size

**15.1 MB** (15,101,440 bytes), release build, stripped (`strip = true` in `Cargo.toml`), no LTO, default `opt-level`.

- Inside the binary: Outfit and JetBrains Mono (variable TTF, 167 KB together).
- Outside, read at run time in this spike: `chat-data.json`, `link-thumb.jpg`, 38 SVG icons, `logo.png`. A real app would compile them in.
- No extra DLLs were copied; the program starts from `target/release` alone. It uses the graphics API of the system (wgpu). I did not list its DLL imports with a tool.
- Not bundled: the emoji font and the symbol font (item 5).

### 8. Lines of code

| File | Lines |
|---|---|
| `src/main.rs` without tests | 909 |
| `src/data.rs` without tests | 134 |
| **Spike code** | **1,043** |
| Tests in both files | 114 |
| `measure.ps1` (PowerShell, not Rust) | 245 |

Lines are long (up to about 200 characters); with a normal 100 column format it would be about 1,600 lines.

### 9. Window without the OS title bar (task e)

Checked with `measure.ps1 -Mode frame`. It moves the real mouse and presses real keys on the spike window and reads the window state back.

| Thing | Result | Evidence |
|---|---|---|
| Minimise button | works | `click minimize button zoomed=False iconic=True` |
| Maximise / restore button | works | `zoomed=True rect=-8,-8 2576x1408 client=2560x1392`, then back to 1280x800. The client area is exactly the work area; the taskbar stays visible |
| Restore icon while maximised | built (the app asks the window after every resize), not looked at in a picture | |
| Close button | works | `process exited = True` |
| Drag by the top bar | works | window moved by +80,+50 |
| Double-click on the top bar | works, **after a workaround** | maximised, then restored |
| Resize from the edges | works, **with own code** | width 1280 to 1340 after a drag on the right edge |
| Snap by dragging to the top edge | works | `zoomed=True` after the drag |
| Snap with Win+Left | works | `rect=0,0 1280x1392` on a 2560x1392 work area |
| Win+Up | **not tested** | the Snap Assist picker took the keyboard focus, so the script did not send the key |
| Windows 11 snap-layout flyout on the maximise button | **does not work** | the hit test over the button returns `HTCLIENT` (1); the flyout needs `HTMAXBUTTON` (9). iced and winit give no way to answer the hit test |
| Rounded corners | **asked for, not seen** | `DWMWA_WINDOW_CORNER_PREFERENCE` reads back 2 (round), but a desktop capture shows square corners with a 1px grey line. This is a Remote Desktop session; it must be checked again on a real desktop |
| Shadow | asked for (`undecorated_shadow: true`), **could not be judged** | the desktop behind the window was dark in the capture |
| Hover colours of the window buttons | close button looked at: red `#c42b1c` with a white icon (`hover-evidence.png`). Minimise and maximise use the same code with the grey hover colour and were not looked at | see item 10 for a limit that was found here |

What it needed:

- Built-in iced API only, no raw Win32 for the window: `window::Settings { decorations: false, platform_specific: { undecorated_shadow, corner_preference } }` and the tasks `window::drag`, `drag_resize`, `toggle_maximize`, `minimize`, `close`, `is_maximized`.
- **Resize grips are own code.** An undecorated winit window has no resize border, so the spike lays eight invisible 4px strips over the window edges (`grips()`); each starts `window::drag_resize`.
- **Double-click is own code.** The first press starts the OS move loop, and that loop eats the rest of the click, so `mouse_area.on_double_click` never fires on the bar (tried). The spike counts two presses within 400 ms itself. When the window is maximised, the first press already starts a drag, so the window comes back at a slightly different place.
- The whole top bar drags, also the menu texts and the search box; in the app those do not drag. They are not buttons in the spike.
- The snap-layout flyout would need a subclassed window procedure outside iced.

### 10. SVG icons

- **How:** built in. The `svg` feature gives an `svg` widget; it uses resvg and draws the file into a texture. No conversion step. The spike loads the 38 files from `../reference/icons/` at run time (`svg::Handle::from_path`); `from_memory` works too (used for the room picture, which is generated as SVG text).
- **Sizes and colours** are the ones from `icons.md` and `icons/index.json`, per icon. The text symbols of `icons.md` section 6 are drawn as text.
- **Sharp at 125% and 150%?** Yes. Checked with `--scale 1.25` and `--scale 1.5` and screenshots (1600x1000 and 1920x1200): the icons are drawn again at the larger pixel size, the lines stay clean, nothing is stretched. Checked with the app scale factor, not with a Windows display set to 125%.
- **Recolouring:** the widget has a style function `|theme, status| svg::Style { color }`. The colour replaces the colour of every drawn pixel (a filter). For a selected or active state the view passes another colour (Chat tab cyan, Files tab grey). For hover the status is `Hovered` or `Idle`.
- **Limits found:**
  1. The filter is one colour for the whole icon. `headphonesOff` and `phoneOff` have a red slash, so for these two the spike writes the stroke colour into the SVG text and uses no filter. Ten lines, but it must be known.
  2. The hover status is for the pointer over the icon itself, not over the button around it. Seen in a picture: with the pointer on the edge of the close button the background was red but the icon stayed grey; it turned white only with the pointer on the 12px glyph. Fixed in the spike by keeping the hover of the three window buttons in the app state (`mouse_area` around each button, 8 lines). Every icon button with a hover colour needs this, or a custom button widget.
  3. Without the filter `currentColor` is black.

### 11. Animation

**Speaking animation** on Bene in the sidebar voice list. Rules from `client/frontend/src/speaking-avatar.css`:
`filter: brightness(1.12) saturate(1.04)` to `brightness(1.32) saturate(1.12)`, 1.1 s, ease-in-out, infinite, alternate; a 1px ring (accent mixed with 15% white) and a 7px accent glow; with reduced motion no animation and the fixed `brightness(1.22) saturate(1.08)`. Also `.client.speaking { color: var(--text) }` for the name.

- **Toggle:** the S key (when the composer does not have the keyboard: click somewhere else first), or start with `--speaking`. Checked with a real key press: the log shows `speaking true, speaking false`.
- **How iced expresses it:** an animation API plus a frame subscription. There are no declarative keyframes.
  `iced::Animation::new(false).duration(1100 ms).easing(Custom(css_ease_in_out)).repeat_forever().auto_reverse()` holds the timing; `window::frames()` sends a message every frame while it runs; the view asks `animation.interpolate(0.0, 1.0, now)` and computes the colours. About 45 lines for this one animation.
- **Timing and easing:** duration, alternate direction and endless repeat match. iced's own `EaseInOut` is a cosine, not the CSS curve, so the spike passes the CSS `cubic-bezier(0.42, 0, 0.58, 1)` as a custom easing function (a unit test checks it at five points). The CSS filter is not a filter in iced: the spike computes the same brightness and saturation maths for the avatar colour and the letter colour. That works here because the avatar is a flat colour; for a picture avatar iced has no brightness or saturation filter.
- **Evidence:** `speaking-1500.png`, `speaking-2050.png`, `speaking-2600.png` (phases 0.20, 0.82, 0.97; avatar pixel 128,227,163 / 138,253,179 / 142,255,185), `speaking-reduced-motion.png` (134,242,173, fixed), and `speaking-phases.png` with these four avatars and the idle one (115,197,144) side by side.
- **CPU and GPU** (`measure.ps1 -Mode anim` and one more run per renderer; 10 seconds each; CPU is process time as a share of one core; GPU is the sum of the `\GPU Engine(pid_...)\Utilization Percentage` counters):

  | State | Renderer | CPU | GPU "3D" | `view()` calls |
  |---|---|---|---|---|
  | Idle | wgpu | 0 to 2% | 0.2% | 0 per second |
  | Speaking, reduced motion (no animation) | wgpu | 0 to 5% | 0.9% | 0 per second |
  | Speaking animation running | wgpu | **105 to 120%** | **42 to 45%** | 31 per second (the display is 32 Hz) |
  | Idle | tiny-skia | 0.5% | 0 | 0 per second |
  | Speaking animation running | tiny-skia | **17%** | 0 | about 119 per second (2,384 in 20 s) |

  Idle is really idle with both: no frames are built when nothing changes.
  The wgpu numbers are high. This is a virtual machine in a Remote Desktop session; I do not know how much of the cost comes from that, and it was not measured on a normal PC.
- **What repaints:** every animation frame runs `view()` for the whole screen (about 1 ms here) and lays it out again; that is the same for both renderers. What is drawn differs. Measured: the wgpu renderer costs more than a full core and 42 to 45% GPU for one 26px avatar. Read in the source, not measured apart: the tiny-skia renderer compares each frame with the last one and draws only the changed rectangles (`iced_tiny_skia/src/window/compositor.rs`, `damage::diff`), and I found no such code in `iced_wgpu`, which draws the whole window. The numbers fit that reading.
- **Reduce motion:** iced has no API for it. The spike makes one Win32 call (`SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION)`, 10 lines with `unsafe`, read once at start) and then shows the fixed colours and asks for no frames. This test machine has the Windows setting "Animation effects" off, so the first run showed exactly that (`reduce motion true`); `--force-motion` was added to measure the animation anyway. A change of the setting while the app runs is not noticed.
- **Hover transition of the message row:** the CSS has **none**. `.msg.rich:hover` only sets `background`; the `.msg.rich` block (`style.css` line 2459) has no `transition`, no CSS line with `msg` in it has one, and the `*` rule sets none. So the spike switches at once too. A fade would be the same pattern as above: one `Animation<bool>` per row and frames while it runs.
- **Not ported from the speaking effect:** the accent border colour and the wide soft shadow (`0 0 0 2px` and `0 0 12px`, cyan at 18%) that `style.css` line 2354 also puts on a speaking avatar, the soft radial highlight on the avatar (iced has only linear gradients), the inner 6px glow (no inset shadows), and the 58px canvas that the app draws around the avatar with JavaScript.

## The tasks

- **(a) Screen:** done, see item 1.
- **(b) 10,000 messages:** works, **with a workaround**. iced has no virtual list. The spike computes every row height itself (from `tokens.md`), keeps a running sum, and builds only the rows within 300px of the viewport; two spacers stand for the rest. Measured with the real wheel, 120 notches in 4.4 s (`measure.ps1 -Mode scroll`):

  | List | `view()` time | Updates in 4.4 s |
  |---|---|---|
  | 10,000 messages, rows near the viewport only | average 0.95 ms, longest 1.8 ms | 155 |
  | 30 messages | average 0.95 ms, longest 1.5 ms | 47 |
  | 10,000 messages, all rows built (`--no-window`) | average 87 ms, longest 127 ms | 11 |

  So without the workaround iced is not usable at 10,000 rows. The numbers are the time to build the widget tree, not full frame times. I did not watch the scrolling with my own eyes (remote session). Dragging the scrollbar thumb with the real mouse works: after a 250px drag the view shows messages from 10:36 with every row filled, no blank band (looked at in a picture; `measure.ps1 -Mode look`). With tiny-skia the same wheel test gave 139 updates, average 1.25 ms, longest 6.4 ms. The log starts at the end (`screenshot-10000-end.png`). The 6px scrollbar with its three thumb colours is the built-in scrollable with a style function.
  The price of the workaround: row heights must be known before layout. Real messages wrap, so the real app must measure text itself. The spike estimates wrapped lines at 7px per character (marked `shortcut:` in `data.rs`).
- **(c) Typing and sending:** works. Headless test `typing_and_enter_send_a_message` types "hi!", presses Enter, and checks the new last message (Daniel), the empty composer and the scroll offset at the new end. Also done in the real window with real key presses (`measure.ps1 -Mode look`): the picture shows the new row "Daniel: hi" as the last row above the composer.
- **(d) Hover:** works. Headless test `hover_follows_the_pointer`: the row under the pointer gets the state and loses it when the pointer leaves. In the real window with the real pointer the row gets the raised background (`hover-evidence.png`). The tool bar was not built.
- **(e) Frameless window:** item 9.

## What did not match, or needed a workaround

Could not do:

1. **No text selection** in messages (item 4).
2. **No accessibility tree** (item 6).
3. **Font weight 650** (channel title): iced's `Weight` is a list of nine fixed steps. Drawn at 700.
4. **Letter spacing** (section headings 0.5px, room name -0.5px): no such setting.
5. **Dotted underline** of links: only a solid underline.
6. **`text-overflow: ellipsis`**: none. The voice bar status line is cut by hand and "…" added.
7. **Snap-layout flyout** on the maximise button (item 9).
8. **Radial gradients, inset shadows, filters** on widgets (item 11).
9. **Partial redraw with the GPU renderer**: not found in the source; one small animation cost a full core here (item 11). The CPU renderer has it.

Needed a workaround:

10. **Virtual list** for the chat log: own code (task b).
11. **One-sided borders** (under bars, between columns, left edge of the reply chip and of selected rows): a border is all four sides or nothing. Every such line is its own 1px box.
12. **Negative margins, absolute positions**: none. The room picture and the "Room details" tab are placed with `stack` and padding.
13. **Resize grips and double-click** of the frameless window: own code (item 9).
14. **Hover of a parent for a child icon** and **two-colour icons** (item 10).
15. **Symbols fall back to the emoji font** (item 5).
16. **WOFF2 fonts cannot be loaded.** The two fonts were converted to variable TTF with Python fontTools (`fonts/`, with their OFL licence files). The Outfit file names its family "Outfit Thin"; the name was changed to "Outfit" in the TTF so that font matching finds it. The variable weight axis works (400, 500, 600, 700 are visibly different). Sora is not used on this screen and was not converted.
17. **"Reduce motion"**: one Win32 call (item 11).
18. **`Process.MainWindowHandle` returns winit's hidden helper window**, not the app window. Tools that look for the window must search by title.

Small differences left in the picture:

- Text sits 1 to 2 pixels lower than in the reference in some rows, and looks a little lighter than Chromium's.
- The away presence dot is a plain amber dot (no moon cut). The key exchange ring of the voice picture is a full ring (the app leaves a quarter open and spins it).
- The glow of the green latency dot is not drawn.
- The arrow of the "This channel" select is the chevron icon, not a native select arrow.
- The room picture is redrawn as generated SVG from the CSS numbers; close, not pixel equal.
- The scrollbar thumb has no 28px minimum length setting.
- Rows that follow a message of the same author within 5 minutes are drawn as the app does (30px, no avatar, no header; rule from `chat-ui.js`). Message 6 is such a row. It is not in view in any reference picture, so it was not compared.
- The reference log is 28px taller than the sum of its rows (`scrollHeight` 2357). Something sits above the first message; it is in no picture and the spike does not have it.
- In the voice picture the sidebar scroll offset of 26px is a fixed number in the spike (`shortcut:` in `main.rs`).
- New messages show the time in UTC, like the reference clock.

## Toolchain note

`rust/rust-toolchain.toml` pins 1.100.1. The first `cargo` call in this folder made rustup try to install or update that toolchain, and it failed once with `detected conflict: 'bin\rust-gdb'` (probably two spikes at the same moment). The toolchain itself works (`cargo 1.100.1`, checked by its full path). The spike was built with `RUSTUP_TOOLCHAIN=1.99.1-x86_64-pc-windows-msvc`, as the task said.

## Judgement

Eighty screens in iced are possible, but a lot of it would be work against the toolkit. Layout and styling went well: rows, columns, stacks and one style closure per widget gave this screen in about a thousand lines within a pixel or two; SVG icons, colour emoji, variable fonts, the frameless window and screenshots are built in; and the Elm-style state made typing, sending and hover easy to test without a window. Plain screens (settings, dialogs, lists) would each be a day or a few days. But much of what a chat app needs beyond forms is missing and would be our own code: no text selection in messages, no accessibility at all, no virtual list, no letter spacing, no ellipsis, no one-sided borders, no snap-layout flyout, and animations are per-frame code, so porting every CSS animation means writing each one by hand. The default GPU renderer also needed 83 MB and a full core for one small animation on this test machine, while the CPU renderer needed 15 MB and 17% for the same picture; that choice must be measured on a normal PC before any decision. iced is also still a 0.x library without a stable API. The chat log (selection and copy across messages, wrapping with exact heights, 10,000 rows) and a screen reader tree would be custom widget projects of their own, and without them the app would be a step back from today's web UI. I would choose iced only if accessibility and message text selection are allowed to wait for upstream.
