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
- `rust/crates/noxa-gocompat-<package>` holds Go standard library behaviour
  that ports must keep byte for byte, one crate per Go package (`base64`
  error offsets, `strconv` for `%q`, `strings.TrimSpace`, `time.Time`).
- `internal/e2ee/ratchet/rust` stays where it is until Go is removed. Its
  WebAssembly build is byte-checked in CI and would change inside a
  workspace.
- The cgo bridge is for checking only. `rust-anything enable` is never run.

Changed 2026-12-26, decided by the coordinator as the layout that keeps
per-unit counts stable; it follows from the owner's per-unit size decision
(ADR-004). The gate's size check counts every file of every crate a
verification crate depends on by path. So:

- A product crate holds one Go unit (`noxa-ntp`, `noxa-update` for
  `internal/updatemanifest`).
- Go standard library behaviour is one crate per Go package:
  `noxa-gocompat-base64`, `noxa-gocompat-strconv`, `noxa-gocompat-strings`,
  `noxa-gocompat-time`.
- The tests of product crates are in `tests/`.
- A unit the bridge cannot carry gets a Go adapter in its verification
  crate's `testdata/` (`rust/BRIDGE.md`).

## ADR-004: Size exceptions are given per unit

Decided 2026-12-26 by the project owner. rust-anything's gate fails a port
that is more than three times (plus 50 lines) the size of the original. A
unit that needs the larger `noxa-gocompat-*` crates (`base64`, `strconv`,
`strings`; `time` is small) goes over that. The owner
chose a per-unit exception: each such unit gets its own entry with a `max`,
written with `rust-anything obligations size`, and its own ADR. The first
one is ADR-008. An exception is asked for unit by unit; it is never written
without the owner's yes for that unit.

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

## ADR-006: egui for the desktop UI

Decided 2026-12-26 by the project owner, after the three phase 1 spikes in
`rust/spikes/ui-*` (same screen, same reference; see each `REPORT.md`).
Slint was the recommendation; the owner chose egui, which has no licence
conditions (MIT or Apache-2.0).

What the spikes measured. All of it on a virtual machine without a GPU and
with Windows animations switched off. Slint and egui were driven with
synthetic input, iced also with the real mouse and keys. Memory is in MiB
(bytes / 1,048,576), binaries in MB (bytes / 1,000,000):

| | Slint 1.19 | iced 0.14 | egui 0.38 |
|---|---|---|---|
| Private memory, 30 / 10,000 messages | 11.8 / 13.7 MB (renderer not determined) | 83 / 85 MB with wgpu, 14.5 / 14.8 MB with the CPU renderer | 309 / 309 MB with wgpu on a software driver |
| Binary | 17.4 MB, not stripped | 15.1 MB, stripped | 16.3 MB, not stripped |
| Code for the screen, without checks | 814 lines markup + about 310 Rust | 1,043 Rust (long lines) | 1,945 Rust |
| Select message text | inside one element; across messages with own layout code (second spike) | no | yes, across messages on screen |
| Screen reader tree | yes, names by hand | none | yes, names by hand |
| Animation | declarative, not seen running (animations were off); 5% of a core with a hand-driven stand-in | per-frame code; 105-120% with wgpu, 17% CPU renderer | per-frame code, whole window repaints; 39% |
| SVG icons | built in | built in | `egui_extras` |
| Window buttons | own buttons on built-in window commands | same | same |
| Windows 11 snap-layout flyout | needs raw Win32 | needs raw Win32 | needs raw Win32 |
| Licence | GPLv3, or free with attribution, or paid | MIT | MIT or Apache-2.0 |

What follows from choosing egui, from its spike report:

- A design-system crate comes first: there is no style sheet, so colours,
  spacing, states and every base widget (buttons, inputs, menus,
  drop-downs, lists, dialogs) are our own code.
- Every animation is per-frame code, and an animation repaints the whole
  window. The cost must be measured on a real GPU.
- Accessibility names and roles are set by hand for every custom widget.
- CSS effects (filters, dotted underlines, inner shadows) have no match
  and are rebuilt case by case (full egui report in the spike session; the
  Slint and iced reports say the same of their toolkits).
- The 309 MB were measured with a software DirectX 12 driver. It is not
  known what a real PC shows. If it stays that high, the memory goal of
  the rewrite is missed for the client, and this decision is reopened.
- The Windows 11 snap-layout flyout needs raw Win32 calls. Rounded corners
  are asked for through winit; whether they and the window shadow show was
  not confirmed on the test machine.

Open: a run of the egui spike on a real PC with a GPU, a real mouse and a
screen reader. `rust/spikes/ui-slint-chatlog` (a full chat log in Slint,
shown possible) is kept as the record of the alternative.

## ADR-007: The media relay is built on `rtc` (webrtc-rs)

Decided 2026-12-26 from the phase 1 spike in `rust/spikes/relay-rtc`
(see its `REPORT.md`). Go for phase 3.

A Rust relay of about 1,260 lines on `rtc` 0.21.5 passes the unchanged
browser test `internal/webrtc/testdata/browser_e2ee.mjs` with VP8 and with
H264. Runs of the release build on the code in the repository: VP8 3 of 3,
H264 5 of 5. Earlier states of the code failed at times (first run 0 of
1, debug build 6 of 9, one H264 run that led to a fix, below); the run
tables are in the report. The Go relay passed 6 of
8 runs on the same loaded machine. `str0m` was not tried and stays the
fallback.

The spike is a proof, not a base. It passes the test with shortcuts the
real relay must not have. The first and last two points are from the
spike's report; the others were found by reviews of its code and are not
in that report:

- No simulcast: `rtc` 0.21.5 cannot be told which id a header extension
  gets, its default ids clash with Chromium's, and the spike dropped the
  RID extensions. Simulcast needs a change in `rtc`, version 0.22, or SDP
  rewriting.
- The UDP demultiplexer trusts the user name of an unauthenticated STUN
  packet, so any sender can take over a peer's address mapping.
- Audio on a track the client did not declare falls back to the microphone
  slot and is forwarded to the whole channel without a watch check (screen
  audio could leak that way). Undeclared video falls back to the camera
  slot and keeps its checks.
- State is left behind after leave, close, a repeated begin and the resend
  limit; a client offer can wipe pending server changes.
- One lock is held across socket reads, ticks and SDP work.
- No recorder tap tracks, RTX, keyframe detection, per-viewer codec choice,
  own congestion control, pacer or NACK code.
- The spike drops a queued copy of an offer when its answer arrives, which
  makes the double-answer failure of the test less likely. Whether Go does
  the same was not checked.

Still to prove in phase 3: Firefox and Safari, hours of runtime, external
addresses, CPU per peer against Go.

## Phase 1 result

Written 2026-12-26, as the plan asks before phase 2 starts.

| Spike | Result |
|---|---|
| Media relay | Go (ADR-007) |
| UI toolkit | egui, decided by the owner (ADR-006) |
| Client media | Device-free part: go, with conditions (`rust/spikes/client-media/REPORT.md`). A Rust client on `rtc` next to Chromium clients on the Go relay: sends and receives encrypted Opus, decodes encrypted VP8 and H264, follows key rotation, echo cancellation in pure Rust (`sonora`) reaches 27.6 dB on files. Weak: its minimal jitter buffer concealed up to 24% of frames in one run with no fault, and video under reordering lost half its frames. Not done: video sending, the full key engine. A review of the spike's code found its key and frame handling differs from the app's in places (successor keys are not verified, the replay cache is too small for a key's lifetime, the H264 clear-header parsing differs from `shared/media-frame-envelope.js`), so its media encryption is not a base for the product. Device part (capture, playback, real echo path, latency, GPU decode): needs a real PC; test plan is in the report. Not marked passed. |

Phases 2 and 3 do not depend on the client media spike. Phase 5 does: its
device-free parts (jitter buffers, NACK and RTX, codecs, key engine) can
start, its device parts wait for the run on a real PC. The spike's estimate
for phase 5 is 26 to 36 weeks for one developer, voice only 14 to 18.

## ADR-008: Allow `internal/updatemanifest/` a larger port
Status: accepted (2026-12-26)
Context: the Rust port of `internal/updatemanifest/` needs more than 3 times the original's lines, plus the fixed allowance
Decision: allow up to 13 times the original's lines, because Per-unit size exception decided by the project owner on 2026-12-26: the unit needs the shared Go-compatibility crate (exact Go base64, quoting and a generated Unicode table)
Consequences: `gate` accepts the unit's `size` check only while the port stays within this limit; a larger port still fails

Note 2026-12-26: the shared crate named above is now three,
`noxa-gocompat-base64`, `noxa-gocompat-strconv` and `noxa-gocompat-strings`
(ADR-003). The unit counts 1,062 lines of the 1,207 this decision allows.

## ADR-009: `internal/safecast/` stays at matches

Decided 2026-12-26 by the project owner ("leave safecast at matches"),
passed on by the coordinator of the rewrite. This is not a rust-anything
waiver: nothing was written with `obligations waive` or into
`obligations-decisions.toml`.

Reason: the gate's `error cases` check fails for `Uint32ToInt`. Its
overflow branch needs a Go `int` of 32 bits and the recorder runs on 64
bits, so no failing call can be recorded. rust-anything 6.4.0 wants a
recorded failing call for every bridged function that returns an error and
reads waivers only after that rule, so no waiver lifts it.

Still checked on every run of `rust/tools/parity.sh`: the 342 recorded
cases match and every other check of the gate passes. The Rust branch
(`u32_to_isize` failing) has a unit test in `noxa-safecast` that is
compiled only for 32-bit targets; it has not been run. The line for
`safecast-rs` in `rust/gate-open.txt` lets the script accept this one
failing check with exactly the text the gate prints for it, which names
the one error path (`Uint32ToInt fails at
internal/safecast/safecast.go:52`), and nothing else. Another failing
check, another or a second error path, a check that is missing from the
gate's output or printed twice, a reported difference, an ADR heading
that does not name `internal/safecast/` or a gate that passes again is
an error. Only the owner adds a
line to that file.

Revisit with a tool version that reads waivers first, or with a 32-bit
recording run. Then the line is removed and the unit becomes `gated`.

## ADR-012: Base stack of the Rust server and client

Decided 2026-12-26 by the project owner, passed on by the coordinator of
the rewrite. The versions are the ones checked that day. (ADR-010 and
ADR-011 are on the branch of pull request #495.)

1. **Async runtime and database.** tokio (1.55.0) with tokio-postgres
   (0.7.19) and deadpool-postgres (0.15.0). Plain SQL as in Go. The
   numbered migrations and the separate migrate tool are kept.
   LISTEN/NOTIFY uses one dedicated connection outside the pool. Not
   chosen: sqlx (its migrator needs a baseline step for the existing
   database) and diesel-async.
2. **Logging.** tracing (0.1.45) with tracing-subscriber (0.3.24): JSON
   output and a reload layer for level changes. The sampling is a filter
   of our own that repeats zap's "first N, then every Mth" exactly, and is
   checked against Go. Not chosen: tracing-throttle and slog.
3. **TLS.** rustls (0.23.49) with aws-lc-rs (1.20.0) as the one crypto
   provider for the whole tree. rcgen (0.14.12) makes the self-signed
   certificate with `generate_for(&PKCS_ECDSA_P256_SHA256)`; plain
   `generate()` is P-384. x509-parser reads certificates, and a
   fingerprint is the SHA-256 of the DER.

   Changed 2026-12-26 by the project owner. Earlier the same day this item
   named ring, on the coordinator's recommendation, because ring is the
   default of rtc, rcgen and quinn. The port of `internal/tlscert/` showed
   the conflict: the Go server pins the hybrid post-quantum key exchange
   X25519MLKEM768 on purpose (`CurvePreferences`, against traffic that is
   recorded now and decrypted later), and rustls 0.23 has that group only
   with aws-lc-rs. Read in the source of rustls 0.23.49:
   `rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768` exists behind the
   crate feature `aws_lc_rs` (alias `aws-lc-rs`), and
   `rustls::crypto::ring::kx_group` holds `X25519`, `SECP256R1` and
   `SECP384R1` and nothing else. The feature `prefer-post-quantum` is
   obsolete and has no effect.

   Consequences:
   - The provider's own order (`DEFAULT_KX_GROUPS`: X25519MLKEM768,
     SECP384R1, X25519, SECP256R1) is not Go's. Every endpoint takes its
     provider from `noxa-tlscert`, which sets `kx_groups` to
     X25519MLKEM768, X25519, SECP256R1.
   - Every crate that defaults to ring is configured off it: rustls with
     `default-features = false` and `aws_lc_rs`; rcgen with
     `default-features = false` and `crypto`, `aws_lc_rs` (its default is
     `ring`); quinn (0.11.12) without its default `rustls-ring`, with
     `rustls-aws-lc-rs`; rtc (0.21.5) without its default `crypto-ring`,
     with `crypto-aws-lc-rs`. The quinn and rtc features are read from
     their manifests and not built yet.
   - The build needs a C compiler. On Windows x64 it also needs NASM,
     unless the objects that aws-lc-sys ships are used: the feature
     `aws-lc-rs/prebuilt-nasm`, which the `aws_lc_rs` feature of rustls
     0.23.49 switches on, or `AWS_LC_SYS_PREBUILT_NASM=1`. A NASM that is
     found is always used. CMake is not needed (it is for the FIPS build).
   - `rust/tools/golden.sh` fails when the package `ring` is anywhere in
     the workspace's `cargo tree`, and when rustls is built without
     `aws_lc_rs` (added with `noxa-tlscert`).
   - Risk: aws-lc-sys is a large C and assembly library that is compiled
     with every clean build. Revisit if rustls 0.24 changes the provider
     setup.
4. **zstd.** The `zstd` crate, which wraps the C library. A C compiler is
   needed to build; aws-lc-rs needs one too. Pure Rust encoders cannot make
   prefix patches today (ruzstd) or are unproven (structured-zstd).

QUIC is quinn. It requires tokio, and the lockfile must resolve
quinn-proto 0.11.19 or later because of the advisories of 2026.

Consequences for units already ported: `noxa-retention` (a thread) and
`noxa-rules` (synchronous traits, no cancellation) move to tokio and async
traits with cancellation when their units are completed, not before.
`noxa-logging` gets its logger from item 2, and `noxa-updatepatch` already
uses the crate of item 4.
