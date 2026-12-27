# Glossary of the Rust rewrite

Shared vocabulary across `rust/MAP.md`, `rust/BRIDGE.md`, `rust/DECISIONS.md`,
`rust/FEATURES.md`, and the crates under `rust/crates/`.

## Verification terms

- **Lane A:** Pure Go package bridged directly by `rust-anything 6.4.0`
  without an adapter (`rust/tools/parity.sh`).
- **Lane B:** Go package whose exports use types the cgo bridge cannot carry
  (`time.Time`, `netip.Addr`, interfaces, methods). Verified by
  `rust/tools/parity.sh` through a thin type-converting Go adapter in
  `rust/<unit>-rs/testdata/<unit>/adapter.go`.
- **Lane C:** Stateful or I/O-bound unit (sockets, files, timers, async tasks,
  cryptographic nonces/keys, database, CLIs). Verified by `rust/tools/golden.sh`
  via a Go driver in `rust/golden/<unit>/gen.go`, committed `golden.txt`,
  optional `-verify` Go read-back of Rust outputs, and ported unit tests.
- **`gated`:** All 21 `rust-anything gate` checks pass (with the three
  Go-unimplemented checks `tests`, `side effects`, `held-out` skipped).
- **`matches`:** Every recorded case matches Go's answer; one specific gate
  check stays open only by an owner ADR listed in `rust/gate-open.txt`
  (plus a generated `proof/constants.txt` when the open check is `literals`).
- **`golden (<n> lines)`:** Lane C unit whose Rust golden test reproduces all
  `n` lines Go printed in `golden.txt`.
- **`part (<n> lines): <what waits>`:** Lane C unit partially ported, with
  remaining pieces explicitly listed in `rust/MAP.md`.
- **Constants proof:** A Go program `rust/<unit>-rs/proof/constants.go` that
  extracts constants/texts from the wrapped Go package into `constants.txt`,
  diffed by `parity.sh` and compared by the product crate's test suite.
- **`deterministic-for-parity`:** Cargo feature enabled only by verification
  crates and tests to supply deterministic randomness; `parity.sh` fails if
  enabled in normal/build workspace dependencies.

## Architecture & domain terms

- **Control channel:** Authenticated TLS 1.3 / QUIC (`noxa-control/1` ALPN)
  or TCP length-prefixed JSON control stream between clients and server
  (default port `12333`).
- **Media relay (SFU):** WebRTC selective forwarding unit forwarding
  end-to-end encrypted audio/video frames between channel participants
  (Rust target stack: `rtc` from webrtc-rs, ADR-007).
- **Olm double ratchet (`noxa-e2ee-ratchet`):** Pinned `vodozemac = "=0.11.2"`
  end-to-end encrypted session engine for DMs and sealed channel media-key
  delivery (`noxa-olm-v1`).
- **Olm directory (`noxa-olmdir`):** Signed per-user device key bundles and
  reset-chain verification (`noxa-olm-directory-v1`, `noxa-olm-reset-v1`).
- **Olm admission (`noxa-admission`):** Immutable delivery manifests,
  control-plane media-key sealing, and replay/TTL disposition rules
  (`noxa-olm-admission-v1`).
- **Frame encryption (`noxa-framecrypt`):** Per-frame AES-GCM / ChaCha media
  envelope encryption with generation key rotation and H.264/VP8 clear
  header preservation.
- **KEK ring (`noxa-chatcrypto`):** Rotating server-side key-encryption-key
  ring protecting at-rest chat secrets (`0600` key file).
- **Policy authority (`noxa-authorization`):** Revision-checked role/channel
  capability evaluator, hierarchy guard, and atomic commit gate.
- **Presence token:** Opaque 26-character RFC 4648 base32 token rotated on
  every channel membership transition so observers cannot infer hidden moves.
- **Lobby privacy (`HideLobbyPresence`):** Hides a user's presence while in
  channel 0 or a `home` system channel unless the viewer is an admin or the
  user themself.
- **Voice queue:** Per-channel FIFO hand-raise order (`HandRaisedOrder` /
  `HandCalled`), projected as viewer-relative ranks (`1..N`) in snapshots.
- **Spoken names (`noxa-speechnames`):** Server-side synthesized join/leave
  nickname WAV clips normalized for pronunciation, mastered to target peak,
  and cached under a `cap-std` directory root with 30-day retention.
- **Update manifest & patch (`noxa-update`, `noxa-updatepatch`):** Ed25519
  detached-signed release checksums and zstd dictionary-prefix binary patches
  for client self-updates.
- **gocompat crates (`noxa-gocompat-*`):** Small single-package crates
  reproducing exact Go standard-library behavior (`base64`, `ed25519`,
  `filepath`, `json`, `png`, `strconv`, `strings`, `time`) without bloating
  unrelated units' gate line counts (ADR-003).
