# noXa desktop client

The native Rust desktop client (`noxa-client`) connects to the noXa Rust server
for voice channels, channel chat, end-to-end encrypted direct/group messages,
file transfers, role administration, and signed self-updates. Published binaries
target **Windows x64** (`noxa-client-windows-amd64.exe`). On Linux, macOS, and
phones, use the installable PWA under [`mobile/`](../mobile/).

- [Website and downloads](https://noxa.wowcraft.pw/)
- Public test server: **`wowcraft.pw`**, default control port `12333`
- [Mobile / browser PWA](https://noxa.wowcraft.pw/app/)
- [Server setup and complete feature reference](../README.md)

## Architecture

The desktop client lives in the Rust workspace under [`rust/crates/`](../rust/crates/):

- **`noxa-cmd-client` (`noxa-client`)**: native desktop executable running on
  `egui`/`eframe` (`EframeWindowHost`) with deterministic `--headless` software
  hosting for CI, `noxa://` protocol deep links, single-instance locking, and
  updater supervisor handoff.
- **`noxa-ui`**: OLED Midnight theme, locally bundled Outfit and JetBrains Mono
  fonts, channel tree, chat, activity, settings, role administration, and audio
  cue catalogs referencing the local WAV assets under `client/frontend/src/assets/`.
- **`noxa-client`**: TLS 1.3 / QUIC control client, TOFU certificate pinning,
  Olm Double Ratchet (`noxa-e2ee-ratchet` + `noxa-e2ee-durable`), encrypted
  direct/group messaging, resumable file transfers, tabs, bookmarks, and
  desktop controllers.
- **`noxa-client-win32`**: Windows-native Win32 adapters (system tray, global
  hotkeys, WinRT toasts, gaming overlay, waveOut audio cue playback, screen,
  window and camera capture, Studio rendering, Media Foundation video codecs,
  share audio, and SHA-256-verified `opus.dll` loader).
- **`noxa-client-video`**: capture-to-encoder pipeline, camera background
  effects, share quality presets, software VP8, and one decoder per watched
  stream, all in safe Rust.
- **`noxa-client-updater`**: Ed25519-signed release manifest verification, delta
  patch application, atomic handoff, and automatic startup rollback.

The video engine is a library so far: it is not yet connected to WebRTC and the
UI of the native client. Full WebRTC voice, video and screen sharing are
available today in the PWA (`mobile/`).

`noxa-client --licenses` prints the third-party notices. To save them from
PowerShell, use `noxa-client --licenses | Out-File notices.txt`: with `>`
PowerShell does not wait for a GUI program and the file stays empty.

`client/frontend/` retains the shared sound/speech WAV assets, branding icons,
and web frontend test suite (`npm run lint`, `npm run build`, `npm run test:e2e`).

## Build and development

Use **Rust 1.100+** (pinned in [`rust/rust-toolchain.toml`](../rust/rust-toolchain.toml)).

From the repository root on Windows (MSVC):

```powershell
./scripts/build.ps1 client
```

Or directly with Cargo:

```powershell
cd rust
cargo build --release --locked -p noxa-cmd-client --bin noxa-client
target\release\noxa-client.exe --version
```

Build output from `scripts/build.ps1` is written to `bin/noxa-client.exe`.
Version metadata (`NOXA_VERSION`, `NOXA_COMMIT`, `NOXA_BUILD_DATE`,
`NOXA_DIRTY`) and update trust roots (`NOXA_UPDATE_REPO`,
`NOXA_UPDATE_PUBLIC_KEYS`) are stamped at compile time. Custom builds that use
the signed updater must embed trusted **public** signing keys.

## Checks

Windows Rust desktop crates:

```powershell
cd rust
cargo clippy --locked -p noxa-client-win32 -p noxa-cmd-client --all-targets -- -D warnings
cargo test --locked -p noxa-client-win32 -p noxa-cmd-client
```

Shared frontend asset and browser tests (from `client/frontend/`):

```sh
npm ci
npm run lint
npm run build
npm run test:unit
npm run test:e2e
```

## Identity, privacy and updates

The client keeps settings, identity, local encrypted ratchet databases, and
logs under the OS user configuration directory's `noxa` folder. Treat identity
exports, local chat data, and logs as private.

Control and file-transfer connections use TLS 1.3 (and QUIC) with pinned server
certificates (TOFU). Direct messages and private groups use the Olm Double
Ratchet (`noxa-e2ee-ratchet`) with signed device directories (`noxa-olmdir`)
and admission proofs (`noxa-admission`).

The updater verifies a signed manifest and artifact SHA-256 hash, then
supervises restart. Failed startup restores the previous executable without
rolling back identity, settings, or message history.
