# Decisions for the Rust rewrite

One entry per decision the rewrite depends on. The plan is
`docs/plans/2026-12-25-rust-rewrite.md` (local file, not in git).

## ADR-001: The desktop UI becomes a native Rust UI

Decided 2026-12-25 by the project owner. No browser engine in the desktop
client. Calls, codecs, audio processing, text layout and screen-reader
support are rebuilt in Rust. The toolkit is chosen in the phase 1 spike.

Added 2026-12-25 by the project owner: the window has no Windows title bar.
Minimize, maximize and close are part of the app's own top bar, as in the
Go client today.

## ADR-002: One release line, 0.7.x, for Go and Rust

Changed 2026-12-26 by the project owner: `VERSION` moved to 0.7.1 (PR #490),
so the app, the server and the updater show 0.7.x now. This replaces the
decision of 2026-12-25 to keep 0.7.x for the Rust version only.

`rust/Cargo.toml` stays at 0.7.1 until a Rust part ships. Releases keep
coming from `VERSION` and the tags, so no second line is needed in the
version tool.

## ADR-003: Layout of `rust/`

Decided 2026-12-25.

- `rust/crates/*` is the product: one Cargo workspace, idiomatic APIs.
- `rust/<unit>-rs` is a rust-anything verification crate for one Go unit. It
  holds the generated bridge, the inputs and the recording, and its
  `src/port.rs` only adapts the bridge types to the product crate. It has its
  own workspace and lockfile and never ships.
- `rust/crates/noxa-gocompat` holds Go standard library behaviour that ports
  must keep byte for byte (base64 error offsets, `%q`, `strings.TrimSpace`).
- `internal/e2ee/ratchet/rust` stays where it is until Go is removed. Its
  WebAssembly build is byte-checked in CI and would change inside a
  workspace.
- The cgo bridge is for checking only. `rust-anything enable` is never run.

## ADR-004 (proposed, not decided): size allowance for `internal/updatemanifest/`

rust-anything's gate fails a port that is more than three times (plus 50 lines) the size of
the original. This port is far over that for 89 lines of Go: about 30 lines
are the adapter and 150 the port; the rest is `noxa-gocompat`, which rebuilds
what Go's `encoding/base64`, `strconv.Quote` (with a 745-line table of
printable characters generated from Go) and `strings.TrimSpace` do. The
recorded error texts depend on them and no crate reproduces them.

Every unit that uses `noxa-gocompat` will meet the same rule, so the decision
is really about the helper crate: accept an allowance per unit, or keep the
helper out of the count another way.

The tool leaves this decision to the project owner. If accepted, it is
recorded in `rust/obligations-decisions.toml` with a `max` for the unit. Until then the
unit is listed as "gate open" in `rust/MAP.md`.

## ADR-005: Every feature is ported

Decided 2026-12-25 by the project owner. The Rust version has every feature
the Go and JavaScript version has. `rust/FEATURES.md` is the list. A feature
is done when its row names the Rust test that proves it. A row is removed
only by a new decision in this file.

Added 2026-12-26: this includes every animation, such as the speaking
animation and the motion of the gaming overlay, with the same timing.
`rust/FEATURES.md` lists them in their own area.

Also named by the owner on 2026-12-26: every sound and every spoken
phrase, the updater, the login screen and every other screen and dialog.
The sound and speech files are reused as they are.

Also named on 2026-12-26: every setting and every theme. The owner's rule
is "everything": when it is unclear whether something is a feature, it is
listed and ported.

## ADR-006 (proposed): Slint for the desktop UI

Proposed 2026-12-26 from the three phase 1 spikes in `rust/spikes/ui-*`
(same screen, same reference, see each `REPORT.md`). Not decided: the
licence point below is the project owner's.

| | Slint 1.19 | iced 0.14 | egui 0.38 |
|---|---|---|---|
| Private memory, 30 / 10,000 messages | 11.8 / 13.7 MB | 83 / 85 MB (14.5 with the CPU renderer) | 309 / 309 MB |
| Binary | 16.6 MB | 15.1 MB | 15.5 MB |
| Code for the screen | 814 lines markup + 310 Rust | 1,043 Rust | 1,976 Rust |
| Select message text | inside one line only | no | yes, across messages on screen |
| Screen reader tree | yes, message body missing | none | yes, names by hand |
| Animation | declarative, follows "reduce motion" itself | per-frame code | per-frame code, whole window repaints |
| Speaking animation cost | about 5% of one core | 105-120% (17% CPU renderer) | 39% |
| SVG icons | built in | built in | extra crate |
| Embedded window buttons | built in | built in | by hand |
| Windows 11 snap-layout flyout | needs raw Win32 | needs raw Win32 | needs raw Win32 |
| Licence | GPLv3, or free with attribution, or paid | MIT | MIT / Apache-2.0 |

All numbers come from a virtual machine without a GPU and with Windows
animations switched off. They must be measured again on a real PC.

Why Slint: lowest memory by far, the least code per screen, and animation,
icons, the frameless window and "reduce motion" are built in. iced has no
text selection and no screen reader support. egui can do both but every
widget, state and animation is hand-written and each animation repaints the
whole window.

Open before this is decided:

1. The chat log. Slint text has no mixed styles in one line and no selection
   across messages. A second spike must show a chat log with inline styles,
   links, mentions, inline images and selection across messages, or Slint is
   not chosen.
2. Licence. The free licence needs Slint's attribution: its widget in an
   About screen, or its badge on a public web page.
   That is the owner's choice.
3. A run on a real PC with a GPU, with a real mouse and a screen reader.

## ADR-007: The media relay is built on `rtc` (webrtc-rs)

Decided 2026-12-26 from the phase 1 spike in `rust/spikes/relay-rtc`
(see its `REPORT.md`). Go for phase 3.

A Rust relay of 1,242 lines on `rtc` 0.21.5 passes the unchanged browser
test `internal/webrtc/testdata/browser_e2ee.mjs` with VP8 and with H264:
release build 5 of 5 runs. The last check of the script ("no page error")
fails now and then on a loaded machine for the Go relay too (Go 4 of 6
runs passed), when a slow page answers a repeated offer twice.

`rtc` did not block anywhere, so `str0m` was not tried and stays the
fallback.

Not shown by the spike, and so still to prove in phase 3: Firefox and
Safari, simulcast, hours of runtime, RTX, the relay's own congestion
control, pacer and NACK code inside `rtc`, per-viewer codec choice,
keyframe detection, external addresses, CPU per peer against Go.

Result of the second spike, 2026-12-26 (`rust/spikes/ui-slint-chatlog`,
see its `REPORT.md`): open point 1 is answered with yes. Text layout is
done in Rust with parley, the same library and font collection Slint draws
with, and Slint gets one plain `Text` per style run per line. Inline
styles, links, mentions, inline emoji, spoilers, block elements, selection
across messages with auto-scroll, word and paragraph selection, copy, and a
virtual list of 10,000 messages all work with synthetic input. Private
memory is 8.6 MB with 30 messages and 13.0 MB with 10,000. About 1,290
lines of Rust would stay. Estimate to production quality: 7 to 9 weeks.

Risks it names: it depends on Slint's feature `unstable-fontique-012` and
on copying three of Slint's text placement rules, so every Slint upgrade
needs a pixel check in CI; the screen reader gets the message text but no
text pattern; real input and a real GPU are untested.

It also found that the first spike drew Segoe UI instead of Outfit: the
bundled font file names its family "Outfit Thin". The product must fix the
font's name table.

Still open: points 2 (licence, the owner's choice) and 3 (a run on a real
PC). Work continues on the assumption that Slint is chosen.

## Phase 1 result

Written 2026-12-26, as the plan asks before phase 2 starts.

| Spike | Result |
|---|---|
| Media relay | Go (ADR-007) |
| UI toolkit | Slint proposed (ADR-006); chat log shown possible |
| Client media (microphone, echo cancellation, playback, capture) | Split in two. The part that needs no devices (a Rust client next to browser clients: Opus, media encryption, jitter buffer, echo cancellation on files, software video decode) runs in `rust/spikes/client-media`. Device capture and playback and GPU decode need a real PC. Not marked passed. |

Phases 2 and 3 do not depend on the client media spike. Phase 5 does, and
must not start before that spike has run on a real PC.
