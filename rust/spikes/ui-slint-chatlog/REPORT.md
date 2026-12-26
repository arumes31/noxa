# Slint follow-up spike: can Slint 1.19 carry a full chat log?

Date: 2026-12-26. Host: the same Windows 11 Hyper-V VM as the first spike (Xeon Gold 6126, **no GPU**), rustc 1.99.1 (MSVC), Slint 1.19.1. Other agents were building on the machine, so times are upper bounds.

## Verdict

**Yes. A full-featured chat log in Slint is realistic.** Points 1 to 4 work in this spike, point 5 (accessibility) works partly, point 6 is measured. The gaps are named per point; the two largest are the accessibility depth and that everything was driven with synthetic input, not a real mouse.

The log is not built from Slint's rich text. Rust does the text layout with **parley 0.12.0, the same crate, version and font collection Slint 1.19 uses internally**, and hands Slint a list of positioned pieces: one plain `Text` per style run per line, plus rectangles and pictures. Slint only paints. Selection, hit testing, copy, wrapping and the virtual list are Rust code that we own.

Estimate to production quality: **7 to 9 weeks for one developer** (breakdown at the end). The spike has about 1,290 lines of Rust that would stay and about 165 lines of markup.

Two findings also change the first spike's report:

1. **The first spike never drew Outfit.** The bundled `Outfit-latin-wght.ttf` registers its family as **"Outfit Thin"**. `font-family: "Outfit"` is not found and Slint silently uses Segoe UI. Checked: the file's name table has ID 1 "Outfit Thin", ID 17 "Thin" and no ID 16 (read with a small script); the font collection lists `["Outfit Thin", "JetBrains Mono"]`; a paragraph laid out for "Outfit" came back with the 960,076-byte `segoeui.ttf`; `ui-slint/screenshot-1280x800.png` next to the reference shows Segoe UI letter shapes; and the first spike's exe contains this exact font file byte for byte (the files in `ui-slint/fonts` got new time stamps during this spike, so that was checked). This spike now stops at start if a font family it names is not registered. This is what the first report described as "text sits 1px lower, glyphs look lighter". With `"Outfit Thin"` the rows match the reference (`end-of-log.png`). Better fix for the product: correct the name table of the TTF.
2. **The blank symbols (`↪ ⋯ ▾`) of the first spike are a missing fallback, fixable in one place.** fontique 0.12 on Windows has no fallback font for those characters (they are in neither Outfit nor Segoe UI). Adding "Segoe UI Symbol" as a fallback to the shared font collection (6 lines in `Fonts::new`) fixes them for our layout and for the Slint `Text` elements that draw our fragments, with no per-element font name.

## The approach, and why

**Chosen: (a) layout in Rust, positioned fragments to Slint elements.**

- Slint 1.19.1 lays out text with parley 0.12.0 and fontique 0.12.0 (`i-slint-core/textlayout/sharedparley`). The feature `unstable-fontique-012` gives the application the font collection Slint draws with (`slint::fontique_012::shared_collection()`). So our layout and Slint's `Text` shape the same text with the same fonts and the same fallback, and the widths agree.
- Proof (`--probe`, `probe.png`, `probe-words.png`): one paragraph (Outfit 14px, three lines) drawn once by a single Slint `Text` and once from our fragments, compared pixel by pixel.

  | Scale factor | One fragment per line | One fragment per word (28 fragments) |
  |---|---|---|
  | 1 | 0 of 3,479 text pixels differ | 8 pixels differ |
  | 1.25 | 70 differ (largest difference 60 of 255) | 82 differ |
  | 1.5 | 0 | 9 |
  | 1.75 | 0 | 13 |
  | 2 | 0 | 15 |

- Slint keeps doing what it is good at: glyph rasterising, colour emoji, DPI scaling, images.
- **(b) texture per message** was not built. It would make us own glyph rasterising (including colour emoji), texture memory and re-rendering on every DPI change, and the text would be a picture for Slint. It stays the fallback if the number of `Text` elements ever becomes a problem (see risks).
- **(c) custom rendered item**: Slint 1.19.1 has no public API for an application-defined item. The public surface has `set_rendering_notifier` (draw under or over the whole scene with the graphics API; the first spike got "Unsupported" from it on this machine) and the platform and renderer modules. Read from the crate source, not tried again.

Three rules had to be copied from Slint's source to make fragments land exactly. They are the coupling we would maintain; the probe (one font) and the baseline check below (two fonts) are the tests for them:

1. A `Text` centres the font's ascent+descent in the *requested* font's natural line height. A fragment's y is computed backwards from the baseline we want.
2. Layout runs in physical pixels (logical size x scale factor), like Slint's.
3. FemtoVG rounds every glyph to whole device pixels, so baselines and row origins are snapped to device pixels; otherwise two fonts in one line can round to different rows at 125% or 175%.

Two fonts on one line (`mixed-1.25.png`, `mixed-1.75.png`): on the first line of the showcase paragraph, the lowest ink row of each pixel column was collected, separately for Outfit and for the inline code (JetBrains Mono). The most common row is the baseline. It is the same row for both fonts at every scale tried:

| Scale factor | 1 | 1.25 | 1.5 | 1.75 | 2 |
|---|---|---|---|---|---|
| Baseline row, Outfit | 69 | 87 | 104 | 122 | 138 |
| Baseline row, inline code | 69 | 87 | 104 | 122 | 138 |

The full `--demo` ran at scale 1 and 1.5 only.

## Result per point

| # | Point | Result |
|---|---|---|
| 1 | Inline mixed styles in one wrapped paragraph | **Works** |
| 2 | Block elements | **Works** (simple versions) |
| 3 | Selection across messages, auto-scroll, double/triple click, Ctrl+A, Ctrl+C, survives recycling | **Works**, checked with synthetic input only |
| 4 | 10,000 messages, variable heights, stable scroll, jump to bottom, correct thumb | **Works**; the thumb is exact once the background measuring is done (a few seconds after start or a width change); 104.0px against the reference's 104px with the 30 base messages |
| 5 | Message bodies readable through UI Automation | **Partly**: every body is readable; links are not separate nodes, no text pattern |
| 6 | Memory and CPU | Measured, see below |

How it was checked: `--demo` drives the window with `Window::dispatch_event` (synthetic pointer and key events inside the app) and asserts on the state. All 18 checks pass with 10,000 messages at scale 1 and at scale 1.5. With 30 messages the checks that need rows far above the view are skipped and the rest pass. The output of the final run is in `demo-output.txt`. **The real mouse and keyboard were never used.** The real clipboard was written once, see point 3.

### 1. Inline styles: works

`inline-styles.png` (scale 1), `inline-styles-150.png` (scale 1.5), `spoiler-open.png`.

- In one wrapped paragraph: bold, italic, bold italic, strikethrough, inline code (JetBrains Mono 12px on a rounded background), link (accent colour, **dotted** underline made from a tiled 2x1 pixel image), @mention (pill), a custom emoji picture (parley inline box), Unicode colour emoji with skin tone, ZWJ family and flag sequences, and a spoiler (covered until clicked).
- Line rhythm: the showcase paragraph has 4 lines with tops at 35.0, 58.1, 81.2, 104.3, each 23.1px high (asserted). Inline code needed one rule: its span gets a line height of 19.1px, because a second font centres differently and made that line 24.6px high.
- Wrapping is parley's (the same breaking Slint uses); long URLs break anywhere. The reply chip is an inline box, so the second line starts under the chip, which the first spike could not do.
- Link: pointer cursor over it (asserted), text cursor over text, default cursor over the avatar; the click reported `link https://example.org/raids/second-boss?tab=loot`. The mention click reported `mention Daniel`. The spoiler click opened it without changing the row height.
- Other scripts in a line (`scripts-and-reply-chip.png`, judged by eye): German, Danish, Japanese and Arabic text drew; the same picture shows the reply chip with its arrow inside a wrapped paragraph.

Missing or simplified:

- The markup comes from a 60-line tokenizer (`src/rich.rs`), **not the app's Markdown rules**. Showcase messages replace base messages 15 to 22 of every 30-message cycle, because `chat-data.json` has no styled text.
- Right-to-left text that changes style in the middle of a run is not handled (comment `shortcut:` in `layout.rs`); plain Arabic words work because Slint shapes each fragment.
- A style change in the middle of a ligature would split it. Outfit has no italic; it is slanted synthetically.
- No hover style on links, no tooltips, links cannot be reached with the keyboard.
- Custom emoji are a fixed 20x20 picture; animated emoji were not tried.

### 2. Blocks: works

Code block (panel background, border, monospace, wraps), quote (bar on the left, dimmed text), image attachment (rounded), link preview card (`end-of-log.png`, sizes from `tokens.md`), reply chip, reaction chips. They are the same display list (rectangles, fragments, pictures), so they needed no extra markup.

Simplified: no syntax colours and no horizontal scrolling in code blocks; the image is a fixed 320x180 with no loading state; the card picture is not clipped to the card's corner and has no play button; reply chip, card and reaction texts are not selectable.

### 3. Selection: works (synthetic input)

`selection-across-messages.png`, `selection-after-recycle.png`.

- The selection is two positions (message, text unit, byte) kept in Rust, never in a row. Highlight rectangles are derived for the rows on screen from parley's selection geometry.
- Drag from inside "Alex:" to the middle of a word two messages later: 18 highlight rectangles over author, time, paragraph, code block and quote. The copied text was compared with a hand-written expectation (544 bytes; the long line is shortened here):

  ```
  lex: 15:18
  Plan for tonight: bold text, italic text, both, struck out, inline code, a link https://... :noxa: next to Unicode 😀 👍🏽 🎉, and a hidden spoiler ... several lines.
  Joshi: 15:20
  The config that fixed it:
  [voice]
  codec = "opus"
  bitrate = 64000   # was 32000
  Restart the client after saving.
  Jonas: 15:21
  Need before greed, and one item per boss.
  That was the rule last week too.
  Agreed, and no ex
  ```

- Auto-scroll: with the button held, the pointer was moved 45px above the log: 315 to 330px scrolled in 360 ms and the selection grew to message 9970. Then 45px below: 315 to 330px back. A 16 ms timer runs only while a drag is in progress.
- Recycling: scrolled to the top (rows 1 to 12 exist, no highlight elements exist), selection unchanged; scrolled back: the 18 rectangles are there again.
- Double-click selected `italic`; triple-click selected the paragraph line `Need before greed, and one item per boss.` (parley's word and hard-line boundaries).
- Ctrl+A then Ctrl+C with 10,000 messages: 772,013 bytes, 22,331 lines, 31 to 68 ms for both keys (building the text; the clipboard write is not in this time). Escape clears.
- **Clipboard**: no clipboard call for application code was found in Slint 1.19.1 (`slint/lib.rs` has none; `Platform::set_clipboard_text` is the hook a platform implements, and the built-in platform cannot be reached to call it). A hidden `TextInput` is used instead (`copy-to-clipboard` in the markup). This was checked **against the real clipboard** (`--clip-check`, the only use of the real clipboard): with 30 messages the clipboard then held 2,316 bytes in 67 lines, with 10,000 messages 772,013 bytes in 22,331 lines, the same text the app built. The clipboard held only plain text before; that text was saved and put back each time. `--demo` does not touch the clipboard.
- **The hidden `TextInput` is fragile.** With the 772 KB left in it, the app panicked on the next frame inside Slint (`euclid` size cast, `Option::unwrap()` on `None`), although the element is not visible. The spike empties the element right after the copy; after that both runs ended normally. A product should use a clipboard crate behind one function instead. The time of the clipboard write was not measured.

Not built or not tested: real mouse and keyboard; a drag after a double-click does not extend word by word; Shift+click is coded but not checked; no keyboard selection (Shift+arrows) and no caret; an image inside a selection adds nothing to the copied text; a closed spoiler is copied with its text.

### 4. 10,000 messages: works

- **Own virtual list**, not `ListView` (its height estimate gave the wrong thumb in the first spike). A height per message, prefix sums, and a model that holds only the rows on screen plus one on each side. Rows that stay keep their Slint elements; only the ends of the model change.
- Heights are exact, from the real layout. Rows never shown are measured in the background, newest first, 6 ms per 16 ms tick; until then they count as 69.1px. With 10,000 rows this costs about 1 to 2 s of CPU (measured); spread over ticks that is roughly 3 s of wall time (calculated, not timed). After that a fresh layout of all 10,000 rows differed from the stored heights by 0px; content 938,678px, thumb = view height squared / content height, held at a 24px minimum (so at 10,000 rows the thumb is 24px and this check only shows that the numbers agree with each other).
- **Thumb against the reference** (`thumb-30-plain.png`): the 30 base messages without the showcase rows (`--plain`), log 710x496px: content 2,365.9px, thumb **104.0px**. The reference has 104px; the first spike had about 64px.
- **Stable position**: message 4,996 (above the view) got a link card, +135.8px: row 5,001 stayed at y 18.00. A change below the view moved nothing. Making the window narrower (710 to 560px, every row re-wrapped): the first visible row was 5,007 before and after (`narrow.png`).
- Scrollbar: dragging the thumb to the middle gave scroll 468,959 of 937,918. Jump to bottom: button click, last row on screen.
- Layout cost: 80 to 140 microseconds per message row (three or more parley layouts plus the display list). A jump that replaces every row on screen costs 1.0 ms median, 2.4 ms max on the Rust side.

Not built: appending a new message, loading older history at the top, day separators, unread marker, smooth-scroll animation. Appending and prepending would use the same height bookkeeping but were not run. A scale factor change while running (window moved to another monitor) is only picked up on the next resize.

### 5. Accessibility: partly

Checked with a PowerShell `System.Windows.Automation` walk of the raw tree (`tools/uia.ps1`), not with Narrator or NVDA. Output with 10,000 messages at message 9,975 (title bar nodes left out):

```
Window 'noXa Slint chat log spike'
  List 'Messages in general'
    ListItem 'Bene, 15:17'
      Text 'I moved the old screenshots to the screenshots channel.'
    ListItem 'Alex, 15:18'
      Text 'Plan for tonight: bold text, italic text, both, struck out, inline code, a link https://example.org/raids/second-boss?tab=loot and @Daniel mentioned, custom emoji :noxa: next to Unicode 😀 👍🏽 🎉, and a (spoiler) near the end of a paragraph that is long enough to wrap over several lines.'
    ListItem 'Joshi, 15:20'
      Text 'The config that fixed it: / [voice] / codec = "opus" / bitrate = 64000   # was 32000 / Restart the client after saving.'
    ListItem 'Jonas, 15:21'
      Text 'Need before greed, and one item per boss. / That was the rule last week too. / Agreed, and no exceptions for @Joshi 😀'
    ListItem 'Daniel, 15:24'
      Text 'Screenshot of the wipe at 2%: / Image: wipe.png'
    Button 'Jump to bottom'
```

(" / " stands for a line break.) Every message is a list item named "author, time" with one text node that holds the whole body. The fragments are hidden from the tree (`accessible-role: none`), so the body is read once, not piece by piece. A closed spoiler is announced as "(spoiler)".

Missing: links and mentions are not nodes of their own and have no action; only rows that exist are in the tree (the list is virtual); there is no UI Automation text pattern, so a screen reader cannot move by word inside a message or see the selection; new messages are not announced.

### 6. Memory and CPU

Release build, `SLINT_SCALE_FACTOR=1`, window 710x560, measured like the first spike (`Get-Process`, after 12 s without input), two runs each:

| | 30 messages | 10,000 messages |
|---|---|---|
| Private memory after 12 s | **8.6 MB** (9,052,160 and 9,011,200 bytes) | **13.0 MB** (13,586,432 and 13,631,488 bytes) |
| Working set | 29.6 MB | 33.6 and 33.7 MB |
| CPU in the first 12 s (start, background measuring) | 219 and 281 ms | 1,984 and 1,078 ms |
| CPU in the next 10 s, idle | 0 ms | 0 ms |

(The first spike's whole screen: 11.8 and 13.7 MB. This window has only the chat log.)

Scrolling (`--bench`, 240 synthetic wheel steps of 80px, one per 16 ms timer tick, 10,000 messages, six runs): gap between steps median 16.4 to 16.5 ms, p95 18.8 to 20.4 ms, max 22.8 to 24.5 ms in five runs and 131.7 ms in one; **CPU 14 to 22% of one core** while scrolling (578 to 891 ms in about 4 s), 205 row layouts per run. The row layouts are about 25 ms of that; the rest is Slint drawing. As in the first spike, which renderer drew could not be determined (`SLINT_BACKEND=winit-software` and `winit-femtovg` give the same numbers and the same probe result), there is no GPU, and smoothness was not judged by a person.

Binary: 16.0 MB (16,037,888 bytes), release, not stripped. Clean release build with the crates already downloaded: 3 min 28 s.

## Cost

| Part | Lines | Stays in a product? |
|---|---|---|
| `src/layout.rs`: parley layout to display list, row layout | 467 | yes |
| `src/log.rs`: virtual list, anchoring, hit testing, selection, copy, input | 593 | yes |
| `src/rich.rs`: message model, tokenizer, copy and accessibility text, 2 unit tests | 234 | model yes; the tokenizer is replaced by the real parser |
| `src/main.rs`: data loading, wiring of callbacks and timers | 219 | partly |
| `src/check.rs`: probe, scripted demo, bench | 348 | as tests |
| `ui/chatlog.slint` | 182 | about 165 (the rest is the probe window) |

Crates (direct): `slint` 1.19.1 with the feature `unstable-fontique-012`, `parley` =0.12.0, `serde_json` 1.0.157, `image` 0.25.10 (PNG saving for the checks only). `parley` and `fontique` are already linked by Slint, so the product gets no new crate from this.

What we would have to maintain:

- The text engine and the virtual list above (about 1,300 lines now, more with the gaps closed).
- **A version lock**: `parley` must be the version Slint links, and the Slint feature is named *unstable* and after the fontique version, so it changes when Slint moves to a newer fontique. Every Slint upgrade means: bump both, run the probe.
- The three placement rules copied from Slint's source (see "The approach"). The probe catches a break.
- A symbol and emoji fallback font on systems without Segoe UI Symbol and Segoe UI Emoji.

## Faked, shortcut or not tested

- Input in every check is synthetic. Not tried with a real mouse, wheel, touchpad or keyboard, including dragging outside the *window* and what text Ctrl+C delivers from a real keyboard (the code accepts both `c` and the control character).
- Showcase messages are hand-written and tokenized by a toy parser.
- The "row stays in place" checks read the row position from the list's own numbers, not from pixels.
- The pictures were compared with the reference by eye and by row positions (`end-of-log.png`: row distances 207, 94, 111px against 207, 94, 112px in the reference), not pixel by pixel.
- Not built: sending and receiving messages, history paging, context menu, hover tool bar, tooltips, keyboard navigation, animated emoji.
- Narrator and NVDA were not run.
- Only Windows was tried.

## Remaining risks

1. **Coupling to Slint internals** (unstable feature flag, parley version, text placement rules). Mitigation: pin versions, keep the probe as a CI test. If Slint removes the shared collection, we would have to load fonts ourselves and could lose exact agreement.
2. **Real input and a real GPU are untested.** Both need an hour with a person at a normal PC before the decision is final.
3. **Element count.** A dense screen is a few hundred `Text` elements; here that costs 1 ms per full rebuild and 13 MB. A 4K window in a compact density could reach one to two thousand. Not measured. Fallback: merge runs, or draw rows to textures (approach b) behind the same Rust model.
4. **Accessibility depth.** Names and roles work; a real text pattern (word navigation, selection visible to screen readers) is not available through Slint's accessibility properties.
5. **Bidirectional text** with style changes inside a run needs more work in the fragment code.
6. The Slint licence question is unchanged from the first report.

## Estimate to production quality

| Work | Weeks |
|---|---|
| Real Markdown parser to spans; all message kinds (edits, system messages, attachments, embeds, interactive reactions) | 2 |
| Text engine: bidi, ligature edges, hover and focus states, tooltips, context menu, keyboard selection, links reachable by keyboard | 2 |
| List: append and history paging, separators, unread marker, image load reflow, smooth scrolling, scale factor changes, QA with real mouse and touchpad | 1.5 to 2 |
| Accessibility pass with Narrator and NVDA, links and actions as nodes, announcements | 1 |
| Performance (measure-only fast path, caches), tests in CI (probe, selection, anchoring), animated emoji | 1 to 1.5 |
| **Total, one developer** | **7.5 to 8.5, say 7 to 9** |

## How to run

```
cd rust/spikes/ui-slint-chatlog
set RUSTUP_TOOLCHAIN=1.99.1-x86_64-pc-windows-msvc
cargo build --release
set SLINT_SCALE_FACTOR=1
target\release\ui-slint-chatlog.exe --messages 10000              the log (default: 30 messages)
target\release\ui-slint-chatlog.exe --messages 10000 --goto 9975  start at a message id
target\release\ui-slint-chatlog.exe --messages 10000 --demo       18 scripted checks, writes the PNG files
target\release\ui-slint-chatlog.exe --messages 10000 --bench      wheel scrolling numbers
target\release\ui-slint-chatlog.exe --probe                       fragments against one Slint Text (--probe-words: one per word)
target\release\ui-slint-chatlog.exe --clip-check                  writes the real clipboard (select all, copy)
target\release\ui-slint-chatlog.exe --plain --size 710x496.4 --screenshot a.png   base messages only, prints content height and thumb
pwsh tools\uia.ps1 -ProcessId <pid>                               UI Automation tree of a running window
cargo test --release                                              tokenizer and copy text
```

Keys in the log: Ctrl+A, Ctrl+C, Escape, Home, End, Page Up, Page Down. Fonts, data, icons and the link picture are read from `../ui-slint/fonts` and `../reference`.
