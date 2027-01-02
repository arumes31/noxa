<div align="center">

<img src="assets/readme/hero.svg" width="100%" alt="noXa: self-hosted voice, video, screen sharing and chat on a server you run yourself. Rust server, Windows desktop client, installable web app, PostgreSQL." />

[![Release](https://img.shields.io/github/v/release/arumes31/noxa?style=flat-square&labelColor=black&logo=github)](https://github.com/arumes31/noxa/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/arumes31/noxa/ci.yml?branch=main&style=flat-square&labelColor=black&logo=githubactions&label=CI)](https://github.com/arumes31/noxa/actions/workflows/ci.yml)
[![Rust CI](https://img.shields.io/github/actions/workflow/status/arumes31/noxa/rust.yml?branch=main&style=flat-square&labelColor=black&logo=githubactions&label=Rust)](https://github.com/arumes31/noxa/actions/workflows/rust.yml)
[![Security](https://img.shields.io/github/actions/workflow/status/arumes31/noxa/security.yml?branch=main&style=flat-square&labelColor=black&logo=githubactions&label=security)](https://github.com/arumes31/noxa/actions/workflows/security.yml)
[![GHCR](https://img.shields.io/badge/ghcr.io-arumes31%2Fnoxa-2496ED?style=flat-square&labelColor=black&logo=docker)](https://github.com/arumes31/noxa/pkgs/container/noxa)
[![Rust](https://img.shields.io/badge/Rust-1.100-DEA584?style=flat-square&labelColor=black&logo=rust)](https://www.rust-lang.org/)
[![License](https://img.shields.io/github/license/arumes31/noxa?style=flat-square&labelColor=black)](LICENSE)

[Try it](#try-it) • [What you can do](#what-you-can-do) • [What is encrypted](#what-is-encrypted) • [Set up a server](#set-up-a-server) • [Use the client](#use-the-client) • [Documentation](#documentation)

---

<img src=".github/assets/demo.webp" width="100%" alt="noXa demo: the client updates itself, connects to a server, joins a voice channel where several people talk, chats in the channel, watches a channel screen stream, sends an end-to-end encrypted direct message and accepts a private call with a screen share and camera." />

*The real client UI with fictional demo data: self-update, connect, voice channel, channel chat, channel stream, private message, private call with screen share.
Shared screens show [Big Buck Bunny](https://peach.blender.org/) (c) Blender Foundation, CC BY 3.0.
[Original full-length GIF](assets/readme/demo.gif). Regenerate with `node website/scripts/record-demo.mjs`; see [README assets](.github/assets/README.md) for the WebP encoding command.*

</div>

## What noXa is

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/how-it-works-dark.svg">
  <img src=".github/assets/how-it-works-light.svg" width="100%" alt="Run or join a server; Connect with a client; Talk, share or chat">
</picture>


noXa is a voice, video and chat app that you host yourself: voice channels,
camera and screen sharing, direct and group conversations, and forums. It has
a Windows desktop client and an installable web app for phones and browsers.
The server is one Rust binary with PostgreSQL.

## Why

- **Your server, your data.** Accounts, messages and files live on a machine you control; there is no central account service.
- **Private by design.** Direct messages, private groups, calls and channel media are end-to-end encrypted; see [what is encrypted](#what-is-encrypted).
- **Disappearing messages.** In a one-to-one desktop chat, choose **Timer** to set how long new messages from both people last. Choose **Off** to stop timing future messages.
- **Built for groups that talk.** Low-latency Opus voice, screen sharing that keeps its frame rate in games, roles and channel permissions for communities.

<a id="try-it"></a>

## Try it

| Open | Address |
| :--- | :--- |
| Website and downloads | [noxa.wowcraft.pw](https://noxa.wowcraft.pw/) |
| Web app (phone or browser) | [Launch the PWA](https://noxa.wowcraft.pw/app/) |
| Windows x64 client | [Download](https://github.com/arumes31/noxa/releases/latest/download/noxa-client-windows-amd64.exe) |
| Public test server | `wowcraft.pw` (default control port `12333`) |

This is a public **test server** for trying noXa. Link your account through
**Connections → PWA / Mobile login** in the desktop client, or continue as a
guest when the server permits it. On macOS, use Safari's Add to Dock where
available or Chrome's install option. Browser features and system permissions
determine the available voice, camera and notification tools.

<details>
<summary>More current interface screenshots</summary>

![Desktop client chat in OLED Midnight with fictional demo conversations](website/public/assets/screenshots/app-chat.png)

![Role management with fictional demo roles](website/public/assets/screenshots/app-roles.png)

<img src="website/public/assets/screenshots/pwa-chat.png" width="390" alt="Mobile PWA chat with fictional demo messages" />

</details>

## What you can do

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/features-dark.svg">
  <img src=".github/assets/features-light.svg" width="100%" alt="Voice and video, Screen sharing, Channels, Private messages, Windows client, Installable web app">
</picture>


- **Talk:** voice channels with push-to-talk or voice activation, separate voice and share volume controls when you right-click a channel member, priority speaker, whisper, a raise-hand queue, positional audio.
- **Share:** Preview a screen, window or area before sharing it. Adjust quality while live and set the volume for each stream you watch. Camera, application or system audio, Studio mixing and private calls are also available.
- **Chat:** direct messages, private groups, channel chat and forums with replies, reactions, polls, pins, voice messages, markdown, file sharing with resumable uploads, search.
- **Run a community:** named roles, per-channel access rules with an access checker, moderation tools, word and domain filters, an anti-raid shield, audit log, invites.
- **Automate:** incoming webhooks, the ServerQuery text protocol, gRPC, an event WebSocket.
- **On the desktop:** several servers in tabs, a speaker overlay for games, global hotkeys, Windows notifications with inline reply, signed automatic updates.

More detail: [Features](docs/guide/features.md) and the other [guides](#documentation).

## What is encrypted

<p align="center">
  <img src="assets/readme/encryption.svg" width="100%" alt="End-to-end encrypted: direct messages and private groups with their attachments, edits and deletes, channel voice, video and screen sharing, and private calls. Readable by the server: channel and global chat, forum posts, and metadata such as who talks to whom and when.">
</p>

| End-to-end encrypted (the server cannot read it) | Readable by the server |
| :--- | :--- |
| Direct messages and private groups, with attachments, edits and deletes (Olm) | Channel and server-wide chat (encrypted in transit and at rest with server-managed keys) |
| Voice, video and screen sharing in channels | Forum posts |
| Private calls, direct and group | Metadata: who talks to whom, when, message sizes and device lists |

Every connection uses TLS 1.3; the desktop client pins the server's certificate
on first use. Details and upgrade notes: [Security and encryption](docs/guide/security.md).

## Quick start

To try the client without operating a server, use the [public test instance](#try-it).
To self-host, first read the [server setup guide](docs/guide/server-setup.md)
and [database-role requirements](docs/guide/operations.md#runtime-database-privilege-separation).
The server and the one-time operator tools below both run from the published
server image configured by `NOXA_IMAGE`; no local build is needed.

## Set up a server

You need a Linux host with Docker Engine and the Compose plugin. The server
image is published for `linux/amd64` and `linux/arm64` at
[`ghcr.io/arumes31/noxa`](https://github.com/arumes31/noxa/pkgs/container/noxa).
The repository provides the Compose file and setup scripts. The published
Linux server image supports amd64 and arm64. The browser and Windows client
are separate from the server container.

| Image reference | Intended use |
| --- | --- |
| `ghcr.io/arumes31/noxa:main` | Moving server build; the example below follows it. |
| A verified `ghcr.io/arumes31/noxa@sha256:…` | Pin a known server build before a planned deployment. |

Back up the database, data volume and keys before an upgrade, and review the
[operations guide](docs/guide/operations.md) before updating a running server.

```bash
git clone https://github.com/arumes31/noxa.git && cd noxa
cp .env.example .env
echo 'NOXA_IMAGE=ghcr.io/arumes31/noxa:main' >> .env    # use the published image instead of building

docker compose pull noxa
docker compose up -d postgres

# One-time setup, with the server stopped: schema, owner account, roles.
docker compose --profile tools run --rm --no-deps noxa-operator /out/migrate
read -r -s -p 'Owner password: ' OWNER_PASSWORD; printf '\n'
printf '%s\n' "$OWNER_PASSWORD" | docker compose --profile tools run -T --rm --no-deps noxa-operator \
  /out/adduser -nickname owner -password-stdin
unset OWNER_PASSWORD
docker compose --profile tools run --rm --no-deps noxa-operator /out/role-setup \
  -owner-uid '<unique_id printed by adduser>' \
  -activate -confirm ACTIVATE-ROLES-V1 \
  -chat-master-key-file /data/keys/chat_master.key -query-timeout 30s
```

Before the first start, create the two restricted database roles and put their
passwords in `.env`: [Runtime database privilege separation](docs/guide/operations.md#runtime-database-privilege-separation).
Then start the server and check it:

```bash
docker compose up -d noxa
docker compose exec noxa wget -qO- http://127.0.0.1:12337/readyz
```

`.env.example` is a development setup. Before other people can reach the
server, set `NOXA_DEV_MODE=false`, a server password, your own database
credentials and verified database TLS:
[Prepare the server for other users](docs/guide/server-setup.md#5-prepare-the-server-for-other-users).
The full walkthrough, including building from source, is in
[Server setup](docs/guide/server-setup.md); the web app for phones needs a
domain with a trusted certificate, see [Mobile web app](docs/guide/configuration.md#mobile).

## Use the client

1. Download the [Windows client](https://github.com/arumes31/noxa/releases/latest/download/noxa-client-windows-amd64.exe) and start it. It updates itself from signed releases.
2. Enter the server's address (for example `voice.example.org`; port `12333` is the default), your account name and password. The server's join password, if it has one, is a separate field.
3. On the first connection, compare the certificate fingerprint the client shows with the one in the server's startup log, then trust it.
4. Click a voice channel to join. Choose push-to-talk or voice activation and test your microphone under **Settings → Capture**.
5. To use your phone, open **Connections → PWA / Mobile login** in the desktop client and scan the QR code. On Android install from Chrome; on iPhone open in Safari and add to the Home Screen.

Open the pin list in a channel to jump to a pinned message. Day and unread
markers separate chat history, and the down arrow returns to the latest messages.

Message search scans up to 2,000 messages in the client. A channel filter
limits the search to that channel. Searching in a direct conversation uses
its local history.

The published desktop build is for Windows x64. Linux and macOS code exists in
the source but no builds are published; use the web app there. More in the
[client README](client/README.md).

## Documentation

| Guide | Contents |
| :--- | :--- |
| [Features](docs/guide/features.md) | Everything the apps do, including Studio and roles |
| [Server setup](docs/guide/server-setup.md) | Quick start, first owner, roles, going public |
| [Configuration](docs/guide/configuration.md) | All settings, DNS SRV, certificates, mobile web app |
| [Operations](docs/guide/operations.md) | Diagnostics, data retention, database roles, backups |
| [Security and encryption](docs/guide/security.md) | Threat boundaries, encryption in detail, identity verification |
| [ServerQuery administration](docs/guide/serverquery.md) | Text protocol, integration scopes, bots |
| [Architecture](docs/guide/architecture.md) | Components, ports and protocols |
| [Development](docs/guide/development.md) | Building, tests, project structure, branding assets |
| [Rust workspace map](rust/MAP.md) | Rust rewrite status, crates and golden parity |

## Building from source (Rust workspace)

`rust/` contains the complete noXa Rust workspace (Rust 2024 edition,
`#![forbid(unsafe_code)]` on all portable crates with scoped `#[allow(unsafe_code)]`
for Win32 FFI in `noxa-client-win32`, `aws-lc-rs`, zero `ring`) powering the server,
operator tools, release tooling, and native Windows desktop client:

- **Server & operator CLIs:** `noxa-server` (`noxa-cmd-server`), `noxa-migrate`
  (`noxa-cmd-migrate`), `noxa-adduser` (`noxa-cmd-adduser`), `noxa-role-setup`
  (`noxa-cmd-role-setup`), `noxa-loadtest` (`noxa-cmd-loadtest`), `noxa-e2e`
  (`noxa-cmd-e2e`), `noxa-cmd-signrelease`, `noxa-cmd-mkpatch`, `noxa-cmd-version`
- **Windows desktop client:** `noxa-client` (`noxa-cmd-client`) built on
  `egui`/`eframe`, `noxa-ui`, `noxa-client`, `noxa-client-updater`, and
  `noxa-client-win32` (Win32 tray, hotkeys, toasts, overlay, audio playback,
  screen/window/camera/share-audio capture, video codecs, and verified
  `opus.dll` loader) with `noxa-client-video` (video pipeline and effects).
  The video engine is not yet connected to WebRTC and the UI; full WebRTC voice,
  video and screen sharing are available in the installable PWA (`mobile/`).

```bash
cd rust
cargo test --workspace --locked
cargo run --locked -p noxa-cmd-server --bin noxa-server -- --version
cargo run --locked -p noxa-cmd-client --bin noxa-client -- --version
```

See [rust/MAP.md](rust/MAP.md) and [rust/DECISIONS.md](rust/DECISIONS.md) for
crate architecture notes and remaining desktop media work.

## License

The project code is licensed under the **MIT License**; see [LICENSE](LICENSE).
The Rust crates in the programs keep their own licenses: `noxa-client --licenses`
prints them, and the server image has them in `/out/THIRD_PARTY_LICENSES.txt`.
Bundled third-party assets retain their own terms. In particular, German spoken
announcements include CC BY 4.0 attribution; see the
[speech asset notes](client/frontend/src/assets/speech/README.md) and bundled
[audio notices](client/frontend/public/noxa-audio-licenses.txt).
The server image redistributes the Supertonic 3 model under the BigScience
OpenRAIL-M license, including its use restrictions
([docker/speech/SUPERTONIC-3-OPENRAIL-M-LICENSE.txt](docker/speech/SUPERTONIC-3-OPENRAIL-M-LICENSE.txt),
with the sherpa-onnx (Apache-2.0) and ONNX Runtime (MIT) licenses in
`/opt/noxa-speech/licenses` of the image), and the Debian glibc and C++ runtime
libraries (LGPL and GPL with runtime exception; copyright files beside them in
`/opt/noxa-speech/lib`).
