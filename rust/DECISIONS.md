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

## ADR-002: The Rust line starts at 0.7.1; the Go line stays on 0.6.x

Decided 2026-12-25 by the project owner. `rust/Cargo.toml` carries the
version. `VERSION` stays on the 0.6 line until a Rust part ships.

Two facts follow from the code as it is:

- `internal/version` refuses to release when a stable tag newer than the
  `VERSION` line exists. A stable `v0.7.1` tag would stop every Go release,
  so the version tool needs two lines before the first Rust release.
- Go clients install whatever GitHub marks as the latest release. 0.7.x
  releases are pre-releases until the Rust client can replace the Go client.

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

rust-anything's gate fails a port that is more than three times the size of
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
