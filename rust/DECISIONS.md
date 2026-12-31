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
  error offsets, `strconv` for `%q`, `strings.TrimSpace`, `time.Time`,
  Ed25519 verification, `path/filepath`, PNG decoding).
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
  `noxa-gocompat-time`, `noxa-gocompat-ed25519`, `noxa-gocompat-filepath`,
  `noxa-gocompat-png`, `noxa-gocompat-json`.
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
cases match and every other check of the gate passes, or is one of the three the tool
skips for Go (`tests`, `side effects`, `held-out`). The Rust branch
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

## ADR-010: `internal/authorization/` keeps `literals` open, with a proof of its constants

Decided 2026-12-26 by the project owner ("Open check + constants proof"),
passed on by the coordinator of the rewrite. This is not a rust-anything
waiver: no `obligations` command was run, nothing was written into
`obligations-decisions.toml`, and no `// recorded-literal:` mark was set.

Reason: `authorization-rs` checks the package through an adapter
(`rust/BRIDGE.md`). The gate's `literals` check reads the unit's own
files, which is the adapter, and not the package the adapter imports. So
the constants of `internal/authorization/` count as values the original
never spells out: 139 of them, of which the gate names five (the first
five capability keys) and prints no more in any of its outputs.

What stands in for the check is a proof that the constants of the port
are the constants of the package:

- `rust/authorization-rs/proof/constants.go` reads the Go package and
  prints every exported constant (found by type-checking the source, not
  listed by hand), every row of the capability catalog, the starter
  roles, the text of every exported error value (the list is compared
  with the source) and every text the source writes into the `Reason` of
  a decision. Its output is `constants.txt` next to it.
- `rust/tools/parity.sh` runs it again and fails when the file differs.
- The test `constants_are_those_of_the_go_package` of `noxa-authorization`
  builds the same text from the port and compares it whole with that
  file: a constant Go does not have, one missing in the port and one with
  another value all fail. In the port the keys, kinds, effects and reasons
  are declared through macros that also make the list the test reads, so
  a new one cannot be left out of it. The three limits and the ten errors
  are listed in the test by hand: one more in Go fails, one more in the
  port alone does not.

Which flagged values that covers. The gate does not list its 139: the
report, `gate --json` and `.rust-anything/last-gate.json` hold the same
five. The list here is our own reading of its rule (a text or a plain
decimal number in a recorded answer that is a literal in `port.rs` or in
a crate it depends on, and not in the adapter). It finds 144 texts and 31
numbers, more than the gate counts, and may still miss a value the gate
counts in another way. The count follows the recording: it was 185 with
the 12740 cases recorded before the thinning. Covered by the proof:

- `capabilities.rs`: the 37 keys, the 7 groups and the 73 English and
  German labels (`const Capability` and `capability` lines), and `37`, the
  length of the catalog, which is the number of `capability` lines.
- `roles.rs`: `allow`, `deny` (`const OverrideEffect`) and the eleven
  other reasons from `not_granted` to `requires` (`reason` lines).
- `error.rs`: the six texts `role change forbidden`, `authorization
  revision changed`, `invalid role change`, `authorization unavailable`,
  `policy gate busy: authorization unavailable` and `channel lifecycle
  unchanged` (`error` lines).
- `role_icons.rs`: `1024`, `32` and `128`, the factors of the three limits
  of a role picture; the test compares the products 8192, 32 and 131072
  (`const untyped int` lines).
- `views.rs`: `Member` and `Moderator`, names of starter roles (`starter`
  lines).

Not covered, each for its reason:

- `home` (`roles.rs`, Go `roles.go:226`), `public` (`channel_changes.rs`,
  Go `channel_changes.go:58`) and `@everyone` (`role_changes.rs`, Go
  `role_changes.go:122`): Go writes them inside a function and has no
  constant for them. Recorded cases with a home channel, a public parent
  and a renamed `@everyone` role hold them.
- `100` and `16` (`roles.rs`: the longest name and icon, Go `roles.go:93`
  and `:96`), `250` (`role_changes.rs`: the most roles, Go
  `role_changes.go:76`), `64` (`channel_changes.rs`: the deepest chain, Go
  `channel_changes.go:165`), `101` (`impact.rs`: the most users of a
  preview, Go `access_impact.go:67`): limits Go writes inside a function.
  Each has recorded cases at the limit and one past it.
- `15` (`authority.rs`): the seconds a commit may take, Go
  `authority.go:227`. No recorded case waits; the number is flagged
  because small numbers are in the answers.
- `context canceled` and `context deadline exceeded` (`error.rs`): the
  texts of Go's `context` package, not of this one. Recorded cases with a
  context that is over hold them.
- The empty text (`port.rs`): what a role without a picture gives.
- 6 numbers in `noxa-gocompat-base64` (26, 52, 62, 63, 18, 12) and 15 in
  `noxa-gocompat-png` (the code lengths and limits of DEFLATE): parts of
  the alphabet and of the format in crates that repeat Go's standard
  library and have their own tests against Go. They are flagged because
  the answers hold the same small numbers as ids, positions and counts.

Still checked on every run of `rust/tools/parity.sh`: the 5040 recorded
cases match, every other check of the gate passes, or is one of the three the tool
skips for Go (`tests`, `side effects`, `held-out`), the constants file is
what Go prints, and the line for `authorization-rs` in
`rust/gate-open.txt` accepts this one failing check with exactly the text
the gate prints for it: the count 139 and the five values it names with
their lines. Another count, another failing check, a reported difference
or a gate that passes again is an error. For that line the script names a
file by its path from the repository (the gate prints the folder of the
checkout before it) and takes the adapter in `testdata` as the unit this
heading names. Only the owner adds a line to that file.

Revisit with a tool version whose `literals` check reads the package an
adapter wraps. Then the line is removed and the unit becomes `gated`.

## ADR-011: `internal/e2ee/olmdir/` stays at matches, with a proof of its constants

Decided 2026-12-26 by the project owner ("Same: open check + constants
proof", the treatment chosen for `internal/authorization/`), passed on by
the coordinator of the rewrite. ADR-010 is left for that unit. This is not
a rust-anything waiver: nothing was written with an `obligations` command
or into `obligations-decisions.toml`, and no line carries a
`// recorded-literal:` comment.

Reason: the gate's `literals` check fails for `olmdir-rs`. The unit is
compared through an adapter (`rust/olmdir-rs/testdata/olmdir/`), and for
such a crate the check reads only the adapter as "the original", not the
package it wraps. A text that is a whole value in the recording and a
literal in the port then counts as a copied answer although
`internal/e2ee/olmdir` spells it out. The gate names five of six:

| Text | In Go | Why it is in the recording |
| --- | --- | --- |
| `noxa-olm-directory-v1` | `const Version` | field `version` of every valid bundle |
| `noxa-olm-v1` | `const Protocol` | field `protocol` of every valid bundle |
| `noxa-olm-reset-v1` | `const ResetVersion` | field `version` of every valid reset |
| `invalid Olm directory bundle` | `ErrInvalid` | `PackageConstants` returns its text |
| `tls-sha256:` | a literal in `ServerBinding`, `Transcript` | a server that is the prefix alone, as an input |
| "1 more" | not named by the gate | see below |

The sixth is not printed. The texts that are both a literal of the port
and a whole value of the recording are these five, the empty string and
the two reasons of a reset, `lost` and `restored` (a literal in
`Reset.Transcript`, the field `reason` of every valid reset); the text of
an error a function returns is not counted (`chatcrypto-rs` passes with
such texts). So the sixth is one of the reasons, most likely `restored`,
`lost` being shorter than what the check seems to count. The proof below
covers both.

In place of the check, the proof: `rust/olmdir-rs/proof/constants.go`
imports the Go package and prints every exported constant (`Version`,
`Protocol`, `MaxKeys`, `MaxBytes`, `MaxLifetime`, `DeliveryGrace`,
`ResetVersion`, `MaxResetChainPages`), the text of `ErrInvalid`, the
prefix `ServerBinding` puts before a fingerprint, and for eight reasons
whether a reset that is valid otherwise has a transcript. Its output is
`rust/olmdir-rs/proof/constants.txt`. `rust/tools/parity.sh` runs the
program and fails if the file differs, and the test
`constants_are_what_the_go_package_defines` of `noxa-olmdir` reads the file
and fails if a Rust constant, the error text, the prefix or the answer for
a reason differs, or if the file has a line the test does not know.

Still checked on every run of `rust/tools/parity.sh`: the 4,071 recorded
cases match and every other check of the gate passes, or is one of the three the tool
skips for Go (`tests`, `side effects`, `held-out`). The line for
`olmdir-rs` in `rust/gate-open.txt` accepts this one failing check with
exactly the text the gate prints for it, which names the five texts with
file and line, and nothing else; a change of those lines of the product
crate changes the text and needs the line written again. For this the
script takes an adapter crate in that file: its ADR must name the one Go
package the adapter imports. Only the owner adds a line.

Revisit with a tool version whose `literals` check reads the package an
adapter wraps, or when the unit is compared without an adapter. Then the
line is removed and the unit becomes `gated`; the proof can stay.

## ADR-012: Base stack of the Rust server and client

Decided 2026-12-26 by the project owner, passed on by the coordinator of
the rewrite. The versions are the ones checked that day.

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
   - `rust/tools/golden.sh` is to fail when the package `ring` is
     anywhere in the workspace's `cargo tree`, and when rustls is built
     without `aws_lc_rs`. That check comes with `noxa-tlscert`, the first
     TLS unit; until then no crate of the workspace uses TLS and the
     script does not look.
   - Risk: aws-lc-sys is a large C and assembly library that is compiled
     with every clean build. Revisit if rustls 0.24 changes the provider
     setup.
4. **zstd.** The `zstd` crate, which wraps the C library. A C compiler is
   needed to build; aws-lc-rs needs one too. Pure Rust encoders cannot make
   prefix patches today (ruzstd) or are unproven (structured-zstd).

QUIC is quinn. It requires tokio, and the lockfile must resolve
quinn-proto 0.11.19 or later because of the advisories of 2026.

Consequences for units already ported: `noxa-retention` has since moved to
tokio (with `Stop` / `Batch` cancellation), while `noxa-rules` (synchronous
traits, no cancellation) moves to tokio and async traits when completed.
`noxa-logging` gets its logger from item 2, and `noxa-updatepatch` already
uses the crate of item 4.

## ADR-013: Open `literals` with a constants proof is the rule for adapter units

Decided 2026-12-26 by the project owner ("Make it the rule"), passed on by
the coordinator of the rewrite. The question came up three times in a row
(`internal/authorization/`, ADR-010; `internal/e2ee/olmdir/`, ADR-011;
`internal/e2ee/admission/`, ADR-014) and was answered the same way each
time. From here on it is not asked again for a unit that meets all of
this:

- The unit is checked through an adapter (lane B, `rust/BRIDGE.md`).
- Its gate fails the `literals` check and no other.
- Every value the check flags is a constant or a text of the one Go
  package the adapter wraps. The check flags them because it reads the
  adapter as "the original" and not the package behind it.

Such a unit is listed in `rust/gate-open.txt` and stays at `matches`.
What it must bring, each unit for itself:

- An ADR of its own in this file, written by hand, whose heading names
  the Go package in backticks. No `rust-anything obligations` command is
  run, nothing is written into `obligations-decisions.toml`, and no line
  gets a `// recorded-literal:` comment.
- A proof of its own: `rust/<unit>-rs/proof/constants.go` prints the
  constants and texts from the Go package into `proof/constants.txt`,
  `rust/tools/parity.sh` prints the file again and compares, and a test
  of the product crate holds the port against the file.
- In that ADR, for every value the gate flags, either where the proof
  covers it or, one by one, why it does not. Where the gate names only
  some of its values, the ADR says how the others were found.
- The line in `rust/gate-open.txt` with exactly what the gate prints.

Everything else still goes to the owner before anything is listed:
another failing check, alone or next to `literals`; a flagged value that
comes from outside the wrapped package (another unit, a library, the
standard library); a `size` failure; a unit that is not checked through
an adapter; and a line the script refuses for any reason.

`rust/tools/parity.sh` is not changed by this. It accepts an open check
only with the text listed for it, an ADR whose heading names the unit,
and for `literals` the two proof files, and it does not know who wrote
the line. The rule says who may write it.

Revisit with a tool version whose `literals` check reads the package an
adapter wraps. Then these lines are removed and the units become `gated`.

## ADR-014: `internal/e2ee/admission/` stays at matches, with a proof of its constants

Decided 2026-12-26 by the project owner, in the answer that also made
the rule of ADR-013 ("Make it the rule"), passed on by the coordinator of
the rewrite. The question first said that all 11 values were constants
of the package; after the correction (six are, five match by chance,
see below) the owner kept the decision the same day ("Yes, keep it
open"). This is not a rust-anything waiver: no `obligations` command
was run, nothing was written into `obligations-decisions.toml`, and no
line carries a `// recorded-literal:` comment.

Reason: the gate's `literals` check fails for `admission-rs`, and no
other check does. The unit is compared through an adapter
(`rust/admission-rs/testdata/admission/`), and the check reads the
adapter as "the original", not the package it wraps (ADR-010, ADR-011).
It counts 11 values and names five.

How the other six were found. The gate prints five values and a count,
in the report, in `gate --json` and in `.rust-anything/last-gate.json`
alike. In a throwaway copy the named texts were taken from a longer text
(`"#delivered".split_at(1).1`; a `concat!` is seen through), so that
they were no literals, and the gate named the next ones. After two
rounds it had printed all eleven. Nothing of that copy is committed.

Six are texts of the wire. Five of them are written in the package, one
in `internal/e2ee/ratchet/`. The proof covers all six:

| Value | In the port | In Go | Line of `proof/constants.txt` |
| --- | --- | --- | --- |
| `delivered` | `noxa-admission/src/control.rs:157` | `control.go:167`, an answer of `ControlDisposition` | `ControlDisposition=1000 delivered` |
| `noxa-olm-admission-v1` | `src/lib.rs:19` | `manifest.go:15`, `const Version` | `Version=` |
| `invalid Olm admission` | `src/lib.rs:42` | `manifest.go:23`, `ErrInvalid` | `ErrInvalid=` |
| `tls-sha256:` | `src/lib.rs:331` | `manifest.go:96`, a literal in the check of a manifest | the four `Server=` lines: the prefix is accepted, and `TLS-SHA256:`, `tls-sha256;` and `sha256:` are refused |
| `media-key` | `src/payload.rs:148` | `payload.go:104`, a literal in `ExpectedBinding` | `BindingPurpose=control media-key` |
| `noxa-olm-v1` | `noxa-e2ee-ratchet/src/lib.rs:20` | `internal/e2ee/ratchet/engine.go:23`, `const Version` | `RatchetVersion=`, and the `Envelope=` line, which `CheckEnvelope` accepts |

`noxa-olm-v1` is not a constant of this package. `CheckEnvelope` compares
the version of an envelope with `ratchet.Version`, which `noxa-admission`
re-exports from `noxa-e2ee-ratchet` as `RATCHET_VERSION` alongside
`MAX_PLAINTEXT`, `Binding` and `Envelope` (previously stand-ins in
`noxa-admission` before `noxa-e2ee-ratchet` was ported).
`proof/constants.go` prints it from the Go ratchet package itself.

Five are not values of the package at all. They are in crates the port
depends on, and the proof does not cover them. One by one:

- `json: error calling MarshalJSON for type *jsontext.Value: `
  (`noxa-gocompat-json/src/lib.rs:501`) is a text of Go's
  `encoding/json`, the start of the error `SealPayload` returns for a
  body that is not JSON. It is no constant that could be printed from
  the package. What holds it is the recording: 211 recorded calls of
  `SealPayload` fail with it, and the comparison takes the whole text of
  an error.
- `11123`, `11126`, `11507` and `11513`
  (`noxa-gocompat-strconv/src/isprint_table.rs:259` to `261`, written
  there as `0x2b73`, `0x2b76`, `0x2cf3` and `0x2cf9`) are bounds of
  ranges in the table of `strconv.IsPrint`. No argument and no answer of
  the recording holds them. The recording keeps for each case the line
  of its input, there are 11,521 cases, and these four numbers are lines
  11123, 11126, 11507 and 11513. The match is by chance and says nothing
  about the port. The table is generated: `rust/tools/parity.sh` runs
  `gen/isprint.go` and fails if the file differs. `noxa-gocompat-json`
  reaches the table through `is_print` and `quote` of
  `noxa-gocompat-strconv`.

These five were found after the decision, which rested on what the gate
prints: the five names and "6 more". ADR-013 sends a value from outside
the package to the owner, so for a later unit they would be a question
and not a line. For this unit they were reported to the owner with this
record.

The texts the check does not count are in the proof too: the purposes
`chat`, `edit`, `delete` and `control`, the scopes `direct` and `group`,
`message`, `expired` and `invalid`, and every exported constant.

In place of the check, the proof:
`rust/admission-rs/proof/constants.go` imports the Go package and prints
its 14 exported constants and the text of `ErrInvalid`, `Version` and
`MaxPlaintext` of the ratchet, and what the package does with the texts
it does not export: which server, purpose and scope a manifest is valid
with, the purpose and conversation of a binding, the JSON of a manifest,
a payload, a part, an envelope and a receipt, and the three answers of
`ControlDisposition`. Its output is `rust/admission-rs/proof/constants.txt`
(63 lines). `rust/tools/parity.sh` runs the program and fails if the file
differs, and the test `constants_are_what_the_go_package_defines` of
`noxa-admission` reads the file, repeats every line with the port and
fails on a difference, on a line it does not know and on another number
of lines.

Still checked on every run of `rust/tools/parity.sh`: the 11,521 recorded
cases match, with the text of each of the 6,368 errors, and every other
check of the gate passes, or is one of the three the tool skips for Go
(`tests`, `side effects`, `held-out`). The line for `admission-rs` in
`rust/gate-open.txt` accepts this one failing check with exactly the
text the gate prints for it: the count 11 and the five texts it names
with file and line. A change of those lines of the product crate changes
the text, and so can a recording of another length, which moves the
numbers that match by chance; then the line is written again, after
looking at what the gate counts.

Revisit with a tool version whose `literals` check reads the package an
adapter wraps, or when the unit is compared without an adapter. Then the
line is removed and the unit becomes `gated`; the proof can stay.

## ADR-015: Native-target scoping of the `ring` ban for `quinn-proto`

Decided 2026-12-29 as part of full Rust server/client QUIC failover (authorized
by the project owner selecting full Rust failover on top of ADR-012).

Context: ADR-012 chose `quinn` (0.11.12) with `rustls-aws-lc-rs` (and
`default-features = false`, resolving `quinn-proto >= 0.11.19`) for the QUIC
control transport, while keeping `aws-lc-rs` as the single TLS crypto provider
and banning `ring` across the workspace.

When `noxa-quicconn` added `quinn = { version = "0.11.12", default-features = false, features = ["runtime-tokio", "rustls-aws-lc-rs"] }`,
`Cargo.lock` resolved `quinn-proto 0.11.19`. On every native build target,
`ring` is completely absent (`cargo tree --workspace --locked --target <t> -i ring`
is empty for `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, and
`x86_64-pc-windows-msvc`). However, `quinn-proto 0.11.19`'s `Cargo.toml`
declares an unconditional `wasm32`-only dependency:

```toml
[target.'cfg(all(target_family = "wasm", target_os = "unknown"))'.dependencies.ring]
version = "0.17"
features = ["wasm32_unknown_unknown_js"]
```

Because `cargo tree --target all` and an unscoped `rust/deny.toml` `[graph]`
evaluate every target in `Cargo.toml` (including `wasm32-unknown-unknown`,
which the Rust workspace does not build; `internal/e2ee/ratchet/rust` is
outside the workspace per ADR-003), they flag that `wasm32`-only edge even
though `ring` is never resolved, compiled, or linked on any native target.

Decision:
- Scope `rust/deny.toml` `[graph]` to the workspace's three native targets:
  `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, and
  `x86_64-pc-windows-msvc`. Keep `ring` denied in `[bans].deny`.
- Update `rust/tools/golden.sh` to run `provider_problem` over `cargo tree`
  for each of those three native targets (instead of `--target all`), keeping
  `ring` 100% forbidden and `rustls` feature `aws_lc_rs` required on every
  native target.

Consequences:
- `aws-lc-rs` remains the sole TLS/QUIC crypto provider on every shipped
  target (`X25519MLKEM768`, `X25519`, `secp256r1` via `noxa-tlscert::provider()`).
- Adding a new native target requires adding it to both `rust/deny.toml`
  `[graph].targets` and the target loop in `rust/tools/golden.sh`.
- Revisit if a future `quinn-proto` release gates its `wasm32` `ring`
  dependency behind the optional `ring` feature; the workspace can then return
  to target-independent checks.

## ADR-016: Isolated Windows FFI crate (`noxa-client-win32`)

Decided 2026-12-29 as part of Wave C2A (Windows native OS desktop backends).

Context: The workspace sets `[workspace.lints.rust] unsafe_code = "forbid"` in
`rust/Cargo.toml` so every portable crate (`noxa-client`, `noxa-ui`,
`noxa-cmd-client`, `noxa-client-updater`, protocol, server, E2EE, and media
logic) stays 100% safe Rust. Shipping the Windows desktop client requires real
Win32 API calls that have no safe standard-library equivalents: DPAPI
(`CryptProtectData` / `CryptUnprotectData`), atomic no-replace rename
(`MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`), system tray
(`Shell_NotifyIconW`, message-only HWND, popup menu), global hotkeys & passive
push-to-talk (`RegisterHotKey` / `GetAsyncKeyState`), HKCU registry autostart
and `noxa://` protocol registration, display-capture keep-awake
(`SetThreadExecutionState`), process priority boost (`GetPriorityClass` /
`SetPriorityClass`), host CPU sampling (`GetSystemTimes`), layered window
opacity (`WS_EX_LAYERED` + `SetLayeredWindowAttributes`), taskbar icons
(`WM_SETICON`), silent balloons / toast registration, and the topmost
click-through gaming overlay (`CreateDIBSection` + `UpdateLayeredWindow` +
`SetWindowDisplayAffinity(WDA_EXCLUDE_FROM_CAPTURE)`).

Decision:
- Create one dedicated, narrow FFI crate `rust/crates/noxa-client-win32` that
  implements the portable backend traits already defined in `noxa-client` and
  `noxa-client-updater`, and exposes cross-platform factory constructors.
- Keep `[workspace.lints.rust] unsafe_code = "forbid"` unchanged for all
  existing crates (`noxa-client`, `noxa-ui`, `noxa-cmd-client`,
  `noxa-client-updater`, etc.).
- Configure `rust/crates/noxa-client-win32/Cargo.toml` with
  `[lints.rust] unsafe_code = "deny"` (instead of inheriting `forbid`), with
  tight `#[allow(unsafe_code)]` and `// SAFETY:` comments strictly on
  `#[cfg(target_os = "windows")]` leaf FFI functions. On non-Windows targets,
  `noxa-client-win32` compiles with zero `unsafe` and returns portable fallback
  implementations.
- Depend solely on `windows-sys` (`0.61.2`, already in `rust/Cargo.lock`,
  `MIT OR Apache-2.0`) under `[target.'cfg(windows)'.dependencies]` — adding
  zero new external crates or non-MIT/Apache dependencies.

Consequences:
- Every unsafe Win32 call in the client is isolated to one auditable crate with
  documented safety invariants and zero unsafe leakage into business logic,
  cryptography, networking, or UI rendering.
- `noxa-cmd-client` remains `#![forbid(unsafe_code)]` while wiring real Windows
  desktop backends on Windows and clean portable fallbacks on Linux/macOS.

## ADR-017: Dependencies of the native video engine

Decided 2026-12-30. Amends the last decision of ADR-016.

Context: screen capture, Direct3D 11, Media Foundation and WASAPI process
loopback are COM and WinRT interfaces. `windows-sys` has plain functions only.
Every video peer must also be able to use VP8, which Windows does not encode.

Decision:
- `noxa-client-win32` also uses `windows` and `windows-core` 0.62 (`MIT OR
  Apache-2.0`, by Microsoft), only in its `media` module. Hand-written vtables
  would be more unsafe code, not less.
- Media Foundation functions are looked up at run time: Windows N editions have
  no such DLLs, and noXa must still start there.
- `noxa-client-video` is a new crate in safe Rust with the platform-independent
  part. It uses `vp8-encoder` and `vp8-decoder` 0.1.3 (`(MIT OR Apache-2.0) AND
  BSD-3-Clause`), pinned exactly because both are young. They are pure Rust, so
  no C toolchain or libvpx DLL is needed.
- Camera backgrounds run the MediaPipe Selfie Segmenter model (Apache-2.0),
  the one the web client uses, with a small interpreter for just its operators
  instead of a machine-learning runtime.

Consequences:
- Binary releases must reproduce the BSD-3-Clause notices of the VP8 crates and
  the Apache-2.0 licence of the model. A client release is a single file, so all
  notices are in it: `noxa_client::notices`, printed by `noxa-client --licenses`.
  Those of all other crates come from `tools/notices.sh` (cargo-about) in each
  build that ships, for the server image too. Nothing generated is committed; a
  licence missing in `tools/notices/about.toml` stops the build.
- `vp8-decoder` has `unsafe` SSE2/NEON loop filters. `RUSTFLAGS="--cfg
  vp8_portable"` leaves them out; decoding then takes about twice as long. The
  damaged-stream tests found no memory fault, so SIMD stays on.

## ADR-018: Dependencies of the native voice engine

Decided 2026-12-30 while adding `noxa-client-audio`.

Context: The browser gave the old client its microphone access, echo
cancellation, noise suppression, gain control and jitter buffer. The native
client needs all of them itself.

Decision:
- `windows` 0.62.2 (MIT OR Apache-2.0, already in `rust/Cargo.lock`) for WASAPI
  in `noxa-client-win32`. This changes the "solely `windows-sys`" rule of
  ADR-016: `windows-sys` has no COM interfaces, so WASAPI would need
  hand-written vtables. Everything that is not COM stays on `windows-sys`, and
  `unsafe` stays in that crate.
- `sonora` 0.3.0 (BSD-3-Clause) for echo cancellation, noise suppression and
  gain control. It is a pure Rust port of WebRTC's audio processing, the same
  algorithms the browser used. In `rust/spikes/client-media/aec` it matched the
  C++ library within 1 to 2 dB at a third of the CPU time; the C++ library did
  not build with MSVC.
- No resampler crate: WASAPI's shared-mode converter delivers 48 kHz.
- libopus stays the pinned, reproducible `opus.dll`. `noxa-client-win32`
  embeds it, because the updater replaces only the exe. It is written to
  `%LocalAppData%\noxa\native` and hashed again on every load. Release builds
  fail without it; debug builds only lose voice.

Consequences:
- A release build on Windows needs `opus.dll` from `tools/libopus/build.sh` or
  from the `libopus` artifact of a CI run.
- Echo cancellation was measured on generated files only. A test with a real
  loudspeaker and microphone in a room is still open.

## ADR-019: Inline YouTube player in WebView2

Decided 2026-12-31. Narrows ADR-001: the interface stays native, one card may
show web content.

Context: the user asked for a YouTube player inside the chat. YouTube allows
playback in other programs only through its own embed page, so a browser engine
is needed. The old client showed a card and opened the browser.

Decision:
- `webview2-com` 0.39 (MIT) in `noxa-client-win32`. It is made for the
  `windows` 0.62 that ADR-017 added. It links Microsoft's static WebView2
  loader (BSD-3-Clause, notice in `noxa_client::notices`); the runtime itself
  is part of Windows 11 and is not shipped.
- Nothing is loaded from YouTube before the user presses play. There is one
  video at a time.
- The video is a frame with `https://www.youtube-nocookie.com/embed/<ID>`, a
  checked 11-character ID, in a page the app serves from memory. Every other
  navigation of the page is cancelled; frames may load Google hosts only. Links
  the user clicks open in the browser, https only.
- The browser gets a private profile in its own folder, deleted when the video
  ends. No host objects, web messages, permissions, downloads, new windows,
  dialogs, developer tools or sign-in with the Windows account.
- YouTube refuses players without a referrer (error 153), and ignores a
  `Referer` header set by the app. The page around the video therefore has the
  address `https://desktop-app.invalid/`, which names no user and no server.
- Other systems, and Windows without the runtime, open the browser and say so.

Consequences:
- YouTube sees the user's address once play is pressed, as in a browser.
- The video is a window on top of the egui surface. `video_host` cuts out what
  lies above it and hides it behind dialogs.
- While the pointer is over the video, the mouse wheel belongs to the player.

## ADR-020: Direct3D where OpenGL does not work

Decided 2026-12-31.

Context: the client drew with OpenGL only. Remote desktops, virtual machines
and broken graphics drivers offer no OpenGL 2.0; there the client closed at
once and showed nothing.

Decision:
- OpenGL stays the first choice. Only if its window cannot be made, and before
  the app was handed to a window, the client opens the window again with
  eframe's `wgpu` renderer, on Windows and with Direct3D 12 only. Without a
  graphics card that is WARP, the software renderer of Windows; the client then
  behaves as with reduced motion, because every frame costs processor time.
- Before that the client asks the driver for a pixel format itself (`glutin`,
  which eframe uses anyway): eframe panics when there is none, and winit cannot
  open a window again after a panic.
- `wgpu` 30 was already in the lock file; new there are `gpu-allocator`,
  `presser`, `range-alloc`, `pollster`, `allocator-api2` and `hashbrown` 0.16
  (all MIT OR Apache-2.0). Other systems do not build them.
- If both fail, or the client cannot start for another reason, a message box
  says why. Not after an update: the updater then restores the old version.

## ADR-021: Accepted network limits of the Rust media stack

Decided 2026-12-31. Both differ from the Go version and stay as they are.

- With `webrtc.udp_addr` empty (dynamic ports) the server offers no IPv6
  addresses, and on Windows and macOS only the address of the default route.
- The voice part of the connection benchmark uses direct addresses only, no STUN
  or TURN, so it can fail behind a strict NAT. It runs only on servers without
  media E2EE.
