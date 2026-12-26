# Slint spike: the reference chat screen

Date: 2026-12-25/26. Host: Windows 11 Pro in a Hyper-V VM (Xeon Gold 6126, 24 threads, **no GPU**: display adapters are "Microsoft Hyper-V Video" and "Microsoft Remote Display Adapter"), rustc 1.99.1 (MSVC). **Windows "Animation effects" are switched off on this machine** (matters for item 11).
Two other spikes were building on the same machine at the same time, so times are upper bounds.

## Toolkit

- **Slint 1.19.1** (`slint` and `slint-build` from crates.io, current stable).
- Default features: winit backend, AccessKit accessibility, renderers FemtoVG (OpenGL) and software. No Skia. Per the Slint source the default is FemtoVG on OpenGL, with a fallback to the software renderer. **Which of the two drew the window on this GPU-less VM could not be determined** (`opengl32.dll` is loaded in every mode; pictures and CPU numbers are the same with `SLINT_BACKEND=winit-femtovg` and `winit-software`).
- UI is written in Slint's own language (`ui/main.slint`), compiled to Rust by `build.rs`.

**Licence.** Slint is offered under three licences; you pick one (crate metadata: `GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0`):

1. **GPLv3**: free, but the application must be GPL compatible.
2. **Slint Royalty-free Desktop, Mobile, and Web Applications License 2.0**: free, also for closed-source apps, on desktop, mobile and web. Conditions (read from the licence text shipped in the crate):
   - Attribution: either show the `AboutSlint` widget in an "About" screen reachable from the top level menu (or on the splash screen if there is no About screen), **or** show the Slint attribution badge on a public web page, preferably the download page.
   - No use in embedded systems.
   - The app must not expose Slint's APIs to others.
   - Slint itself may not be distributed alone under this licence.
3. **Commercial licence** (paid, see slint.dev/pricing): the project's licence overview says it is the choice when the attribution is not wanted, and it is required for embedded systems. Its full text was not read for this report.

noXa is a desktop app, so option 2 fits if we add the About widget or the badge. If noXa is GPL-compatible open source, option 1 works too.

## How to run

```
cd rust/spikes/ui-slint
cargo build --release
set SLINT_SCALE_FACTOR=1
target\release\ui-slint.exe                       30 messages
target\release\ui-slint.exe --messages 10000      10,000 messages (scaling rule from the data file)
target\release\ui-slint.exe --voice               bonus state of chat-voice-1280x800.png
target\release\ui-slint.exe --screenshot a.png    save the window as PNG and quit
target\release\ui-slint.exe --demo                scripted check of hover, selection, typing+Enter, scrollbar drag
target\release\ui-slint.exe --demo-window         scripted check of the window buttons (maximises for a moment)
target\release\ui-slint.exe --messages 10000 --bench   wheel scrolling numbers
target\release\ui-slint.exe --speak --force-motion     speaking animation on (key S toggles it)
target\release\ui-slint.exe --force-motion --speak-shots   pictures of the animation at different phases
```

The scripted checks use Slint's `Window::dispatch_event` (synthetic input inside the app). The real mouse and keyboard were never driven.

## Tasks (a) to (e)

| Task | Result |
|---|---|
| (a) screen from `chat-data.json` | Done. Real icons from `../reference/icons`, complete top bar. See item 1 and "Could not match". |
| (b) 10,000 messages | Done. `ListView` (virtualised). Starts at the end, own 6px scrollbar can be dragged (thumb turns cyan, `--demo`). The `scaling_rule.check` is asserted at start (id 10000 shows 16:11 and has the text of message 10; id 9990 replies to a message by Daniel). Wheel bench with synthetic wheel events, 240 steps of 80px at one per 16ms: the log really moves (content-y -739075px, then -701721px after 120 steps up, back to -739075px). Gap between steps: median 16.5ms, p95 19.0-19.8ms, max 24-89ms over several runs (one run on a busy machine: p95 38ms, max 100ms). Smoothness was not judged by a person with a real mouse wheel. |
| (c) typing and Enter | Done, checked by `--demo`: text shows, Enter adds "Daniel, time now (UTC)", composer is cleared, log scrolls to the new row (`demo-5-sent.png`). Also checked with 10,000 messages. |
| (d) hover | Done, checked by `--demo`: row pixel is `#070d12` with the pointer over it and `#03070a` after it left (`demo-1-hover.png`). The small tool bar was not built. |
| (e) no OS title bar | Done, see item 9. |

## The report items

### 1. Screenshot

`screenshot-1280x800.png` (30 messages, end of log, scale factor 1), taken with Slint's own `Window::take_snapshot()`. Bonus: `screenshot-voice-1280x800.png`.

Compared with the re-captured `chat-1280x800.png` by eye and by measuring the final picture: chat log avatars (top-bottom) reference 223-254 / 430-461 / 524-555 / 636-667, spike 223-254 / 430-461 / 524-555 / 635-666; right panel avatars identical (463-494 ... 667-698). Other parts were compared by eye only; text sits about 1px lower in many places.

### 2. Private memory, 30 messages

**11.8 MB** (`PrivateMemorySize64` = 12,394,496 bytes). Working set 36.8 MB.

### 3. Private memory, 10,000 messages

**13.7 MB** (`PrivateMemorySize64` = 14,385,152 bytes). Working set 38.4 MB.

Both measured the same way: release build, start, wait 12 s without input, then `Get-Process -Id <pid> | Select PrivateMemorySize64`. MB = bytes / 1,048,576. After a UI Automation client had read the tree, an earlier build went from 11.7 to 12.5 MB.

### 4. Is text selectable?

**Yes inside one message line, no across messages.**

- Plain `Text` is not selectable. Message text is drawn with `StyledText { selectable: true }`. Checked with a synthetic drag: `demo-3-select-drag.png` shows "oot rules for ton" selected.
- The same drag went on into the next message: the selection stayed in the first element. Slint's own description says at most one element shows a selection at a time. So selecting several messages at once is **not possible** without writing an own text view.
- In this spike every line of a message is its own `StyledText` (see workaround 2), so a two-line message cannot be selected as a whole either.
- Copy: `StyledText` has a `copy()` function. **Copy (Ctrl+C) was not run**, to leave the user's clipboard alone.

### 5. Colour emoji

**Yes.** 👍🏽 is one glyph with the skin tone; 😀 👍 🎉 🕐 are in colour, with the default FemtoVG renderer. The font is the system font **Segoe UI Emoji**, found by Slint's automatic font fallback. It is **not bundled**; on a system without a colour emoji font we would have to ship one.

### 6. What a screen reader sees

**Slint exposes a UI Automation tree** (through AccessKit, on by default). Checked with a PowerShell `System.Windows.Automation` query on the spike window (not with Narrator or Accessibility Insights). Excerpt:

```
Window 'noXa Slint spike'
  Button 'Server round-trip latency 24 ms, good'
  Button 'Minimize'
  Button 'Maximize'
  Button 'Close'
  Button 'Voice channel Lobby, 4 members'
  ListItem 'Alex, away, deafened'
  ListItem 'Bene, online'
  ListItem 'Text channel Lobby'
  ListItem 'Text channel general'
  ListItem 'Bene, In voice'
  ListItem 'Joshi, Microphone muted'
  TabItem 'Chat'
  TabItem 'Files'
  List 'Messages in general'
    ListItem 'Bene, 19:38: This guide is short and clear: https://www.youtube.com/watch?v=Fvr-SJPAh7o'
    ListItem 'Joshi, 19:42: Sounds good 👍🏽 😀'
    ListItem 'Mia, 19:43: Fine with me. See you all in voice!'
  ComboBox 'Send to'
  Edit 'Message general…'
  Button 'Send'
```

(Lines copied from the query output of the final build; lines between them are left out. Inside a message row there are also `Text` nodes for author and time, an `Image` and texts for the link card, and `Button '👍 3'` for reactions; those were seen in an earlier run of the same query.)

Notes:

- Names and roles are there because the spike sets `accessible-role` and `accessible-label` on rows and buttons. `Text` and `TextInput` are exposed without extra work.
- **`StyledText` (the message body) does not appear in the tree.** The message text is only readable because the spike puts it into the label of the row.
- Only the rows that exist are in the tree: the list is virtualised, so a screen reader sees the rows in view (4 here), not all 10,000.
- The channel rows and member rows are list items without a parent "list" node; that is a spike shortcut, not a toolkit limit.

### 7. Binary size

**16.6 MB** (17,430,016 bytes), `cargo build --release`, default profile, **not stripped** (MSVC keeps debug info in a separate `.pdb`, which need not ship).

Extra files: **none for the UI.** The two TTF fonts, the SVG icons and the logo are embedded in the exe (checked: the exe runs from another folder with the `fonts` folder renamed and gives the same picture; SVG path data is inside the exe). No extra DLL had to be copied. At runtime the spike reads `chat-data.json` and `link-thumb.jpg`, which are data. It relies on the Windows fonts Segoe UI Emoji and Segoe UI Symbol.

### 8. Lines of code

- **Rust: 460 lines** (`src/main.rs`) plus 3 lines `build.rs`. About 150 of the 460 are the scripted checks, the bench and the animation pictures.
- **Slint markup: 814 lines** (`ui/main.slint`). This is where the UI is, so count it when comparing with iced and egui, where the UI is Rust. Total 1,277.

### 9. No OS title bar (task e)

| Thing | Result | How checked |
|---|---|---|
| Window without OS decorations | Works. `no-frame: true` on the Slint `Window`. Client area = whole window (window rect 1280x800 = client rect 1280x800) | Win32 query |
| Minimise, maximise/restore, close buttons | **Work.** Slint's `Window` has built-in `minimized` and `maximized` properties and `close()`; no Rust code needed. Maximised size was 2560x1392 = the working area of the 2560x1440 screen, so the task bar stays free. Hover colour checked for close: background `#c42b1c` (`demo-8-close-hover.png`); the other two hover colours are set but were not read back | `--demo-window`, `--demo`, screen query |
| Double click on the top bar | **Works** (a `TouchArea` with `double-clicked` inside the move area) | `--demo-window` |
| Dragging the top bar | Built with Slint's `WindowMoveArea` element (the OS does the move). **Not run**: needs a real mouse drag on the user's desktop. In the spike the whole bar is the drag area, also under the menu items and the search button, which the reference says should not drag | - |
| Resize from the edges | Built with `resize-border-width: 5px` (winit backend only). **Not run** with a real mouse. The layout does follow the window size (seen when maximised) | - |
| Snap by dragging to a screen edge, Win+arrow keys | **Not run** (needs real input on the user's desktop). The window keeps `WS_CAPTION`, `WS_THICKFRAME`, `WS_MINIMIZEBOX`, `WS_MAXIMIZEBOX`, but that does not prove it | style bits read with Win32 |
| Windows 11 snap-layout flyout on the maximise button | **Does not work as built.** The flyout needs the window to answer `WM_NCHITTEST` with `HTMAXBUTTON` over the button. Measured: the window answers `HTCLIENT` (1) at the maximise button, on the empty top bar, at the left edge, at the bottom-right corner and in the chat area. Slint has no setting for this; it would need raw Win32 subclassing. (The edges also answer `HTCLIENT`, so Slint handles edge resize itself, not through Windows hit testing.) | `SendMessage(WM_NCHITTEST)` |
| Shadow and rounded corners | **Square corners, no shadow seen.** A screen capture of the top-left corner shows a sharp corner and no shadow. Setting the DWM corner preference through the raw window handle was not tried | 48x48px screen capture |

What it needed: only built-in Slint API (`no-frame`, `resize-border-width`, `WindowMoveArea`, `maximized`, `minimized`, `close()`). No winit or Win32 calls. Raw Win32 would be needed for the snap-layout flyout, and probably for rounded corners and shadow.

### 10. SVG icons

- **Built in.** `Image { source: @image-url("icon.svg") }` loads SVG. No extra crate in our `Cargo.toml`, no conversion. The files are embedded in the exe at build time. All icons of `icons.md` used on the screen come from `../reference/icons/*.svg`; the window buttons use `window-*.svg`.
- **Sharp at 125% and 150%**: checked with screenshots at `SLINT_SCALE_FACTOR=1.25` and `1.5`; the icons are drawn again at the target pixel size and the lines stay crisp.
- **Recolouring**: the `colorize` property of `Image` paints the whole icon in one colour. Hover and active states are normal property bindings, for example `c: touch.has-hover ? text : dim`. Checked: the bell button on hover gets a white icon and a cyan border (`demo-7-icon-hover.png`); the window buttons work the same way. One file per icon is enough. Limit: `colorize` is one colour for the whole icon.
- The SVG files use `stroke="currentColor"`; they needed no change because `colorize` replaces the colour.
- `@image-url` needs a fixed path at compile time. An icon chosen at runtime must come from Rust or from an `image` field in the model.

### 11. Animation

What was built: the speaking animation of `client/frontend/src/speaking-avatar.css` on one member of the sidebar voice list (Bene), toggled with the **S** key (while the composer does not have the focus) or `--speak`.

- CSS: `.client.speaking .speaking-avatar > .avatar` runs `speaking-avatar-light 1.1s ease-in-out infinite alternate`, from `filter: brightness(1.12) saturate(1.04)` to `brightness(1.32) saturate(1.12)`; a fixed ring comes from `::after` (1px ring of accent mixed with white, glow `0 0 7px` accent at 60%). With reduced motion the animation is off and the still filter `brightness(1.22) saturate(1.08)` stays.
- **How Slint expresses it: declaratively.** A state with a transition: `animate phase { duration: 1100ms; easing: ease-in-out; iteration-count: -1; direction: alternate; }`, and the avatar colour is bound to `phase`. No per-frame code. Slint's `ease-in-out` is the same curve as CSS.
- **Slint has no CSS-like `filter`.** The avatar here is a plain colour, so Rust computes the two end colours with the CSS filter formulas (8 lines) and Slint mixes between them. For a picture avatar this would not work; that would need another approach (not tried). The ring uses `border` and `drop-shadow`. The inset glow, the radial highlight and the moving "plasma" canvas of `speaking-avatar.js` were not built.
- **Reduce motion: built in, and it was active on this machine.** Slint's winit backend reads the Windows setting (`SPI_GETCLIENTAREAANIMATION`) and switches every `animate` off by itself. Seen here: with the plain `--speak-shots` run all five samples had the same colour `#83edae` (the still form). There is no Slint property to read the setting in markup, so to show the CSS still form (the middle value, not the end value) the spike reads the same Windows setting itself (10 lines of Rust, one Win32 call).
- **Because of that, the declarative animation could not be watched running on this machine.** To show motion anyway, `--force-motion` drives the same colour from Slint's `animation-tick()` in a binding (a 2.2s saw tooth with smoothstep in place of ease-in-out). Result, pixel inside the avatar every 275ms after key S: `#80e7a9`, `#7cdda2`, `#7cdea3`, `#81e8aa`, `#87f5b4` (CSS end colours for this avatar: `#7edd9f` and `#8effb9`). Pictures: `speaking-275ms.png`, `speaking-1100ms.png`. So: duration and colours match; the exact easing of the declarative version was **not measured**, and the forced version only approximates it.
- **CPU**: process CPU time over 10 s. Idle: 0 ms (0.0% of one core). Animation running (`--speak --force-motion`): 438-516 ms (4.4-5.2% of one core) in three runs. **GPU: not measurable**, the VM has no GPU and Windows shows no GPU counters for the process.
- **Does the whole window repaint each frame?** Not determined. No test was found that shows the repainted area.
- **Message row hover transition:** the CSS has none. `.msg.rich:hover { background: ... }` has no `transition`, so the change is instant in the app, and it is instant in the spike. If one is wanted, Slint writes it as `animate background { duration: 120ms; easing: ease-out; }` on the row (not run).

## Could not match, or only with a workaround

1. **No inline spans in `Text`.** A link inside a sentence needs `StyledText` with Markdown, so the app turns message text into escaped Markdown (`styled_line`, 15 lines). The link has a **solid** underline; the dotted underline of the reference cannot be set.
2. **`StyledText` has no line height setting** (`Text` has `line-height-factor`, `StyledText` does not; it also has no font weight property). Workaround: one `StyledText` per line of a message, each at least 23.1px high. Explicit line breaks match the reference; a long line that wraps by itself would get the font's natural line height, not 23.1px.
3. **Reply chip is not inline.** It sits in a row layout before the first line. If the text wraps, the second line starts under the text, not under the chip.
4. **Symbol font fallback is incomplete.** `↪ ⋯ ▾` were blank with the automatic fallback (emoji and `▶` worked). Workaround: those texts, and `✕ ☷ ▥`, name the font "Segoe UI Symbol".
5. **Custom scrollbar.** The spike switches the `ListView` scrollbar off and draws its own 6px bar from `content-y`, `content-height`, `visible-height` (about 25 lines). The list is virtualised and rows have different heights, so the content height is an estimate: the thumb is about 64px where the reference has 104px.
6. **Fonts: WOFF2 is not supported** (`.ttf`, `.ttc`, `.otf` only). The WOFF2 files from `@fontsource-variable` were converted once to TTF with fontTools (`fonts/Outfit-latin-wght.ttf`, `fonts/JetBrainsMono-latin-wght.ttf`, still variable fonts). Weights 400 to 700 work. The latin-ext file was not added. Sora is not used on this screen.
7. **Text sits about 1px lower** than in Chromium in most places, and glyphs look a little lighter. No setting found.
8. **Downscaled JPEG looks rougher**: edges in the link card picture show steps (same with the software renderer). `image-rendering: smooth` did not change it.
9. `set_rendering_notifier` returned "Unsupported", so frame times could not be read; the bench measures timer gaps on the UI thread instead.
10. Not built: the red `▶` in "▶ YouTube" (drawn in the text colour), the `⌄` next to the gear, the moon cut in the "away" dot, the open quarter of the key exchange ring (voice state; drawn as a full ring), the glow in the room picture, the message tool bar on hover, tooltips.
11. Voice state (bonus): close to the picture, but the sidebar is not scrolled by 26px as in the reference and its rows stay 273px wide.
12. The top bar drag area covers the whole bar (see item 9), and the linked-chat row and key exchange ring of the voice state are simplified.
13. Names in `.slint` can clash: an element named `list` hid the enum value `list`, and own `maximized`/`close` clash with the built-in ones (compiler messages, easy to fix).

## Build time

Clean `cargo build --release` (after `cargo clean`, crates already downloaded; measured before tasks (e), 10 and 11 were added): **3 min 45 s**, 553 packages in `Cargo.lock`. A rebuild after a change in `main.slint` or `main.rs`: 20-30 s. Debug build from scratch: 2 min 33 s.

## Judgement: 80 screens in Slint

Doable, and pleasant for the layout work. This screen took about 814 lines of markup and about 310 lines of Rust glue; idle memory is 12-14 MB; the 10,000-row list kept up with a 16ms wheel timer; SVG icons, a frameless window with working buttons, colour emoji, a UI Automation tree, declarative animations and automatic "reduce motion" all came from built-in features. Custom looks are easy because everything here is made from rectangles, text and touch areas; the price is that we would build our own widget set (buttons, menus, dialogs, scrollbars, tooltips) in the noXa style, which this spike did not try. The weak spot is what a chat app needs most: rich text. `Text` has no inline spans; `StyledText` is thin (no line height, no weight, solid underline only, not in the accessibility tree); text cannot be selected across messages; inline images, custom emoji or mentions inside a line have no clean answer that we found. There is no CSS-like filter (brightness, blur) for the app's effects. The snap-layout flyout, rounded corners and shadow of the frameless window need raw Win32 work, and window drag, edge resize and snap still have to be tried by hand. So most of the 80 screens (settings, dialogs, lists, panels) should be straightforward, but the chat log itself would need compromises or an own text component, and that risk should be tested before choosing Slint. The licence is fine for a desktop app if we show the Slint attribution.
