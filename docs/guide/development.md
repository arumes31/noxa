# Development

[Back to the README](../../README.md) · [All guides](README.md)

## Development and checks

Build the frontend before Go client tests so embedded assets are present:

```sh
# From the repository root
npm --prefix client/frontend ci
npm --prefix client/frontend run build
go test ./...
```

Then run client and browser checks in their respective directories:

```sh
cd client
go test -tags=integration -count=1 ./...
cd frontend
npx playwright install chromium
npm run quality
npm run test:e2e
```

CI runs once per pull-request update, plus pushes to `main` and `v*` release
tags. Browser tests run in four shards with two workers each; tests within the
same spec file can run in parallel. To reproduce one shard locally, run
`npm run test:e2e -- --shard=1/4 --workers=2` from `client/frontend` (replace `1`
with `2`, `3`, or `4`). The `frontend-e2e` check requires all four shards and the
separate frontend build, unit, and SFU browser checks to pass.

On Linux, install the desktop libraries listed above and Playwright's Chromium
system dependencies (`npx playwright install --with-deps chromium`). Headless
native-client tests in CI use `xvfb-run -a go test ./...`.

| Command | Scope |
| :--- | :--- |
| `make build` | Compile the server binary into `./bin` |
| `make client-build` | Build the Wails desktop client with embedded version metadata |
| `make run` | Run the server locally with version metadata |
| `make test` | Root and client Go tests; supplies an embed placeholder, but does not run browser tests |
| `make migrate` | Run database migrations via `./cmd/migrate` |
| `make compose-up` / `make compose-down` | Build and start/stop the detached container stack (noXa + PostgreSQL) |
| `make chaos` / `make webrtc-load` | Run database failure drills and simulate 100 authenticated Opus publishers |
| `make canary` | Run encryption rotation and plaintext-leakage security canaries |
| `make pre-push` | Run fast local checks (`gofmt`, frontend lint, version check, fast unit tests) before pushing to CI |
| `go run ./cmd/version -check` | Check synchronized baseline versions and report the current source version |
| `npm run quality` in `client/frontend` | Frontend lint, unit tests/coverage, accessibility scenarios, and production build |
| `npm run test:e2e` in `client/frontend` | Full Playwright browser regression suite |
| `go test -tags integration -run '^TestBrowserSingleCodecSwitch$' -count=1 ./internal/webrtc` | Real Chromium publishers/receiver through a local SFU; requires the frontend dependencies and installed Chromium |
| `go test ./...` in `client/third_party/go-webview2` | Standalone Windows WebView2 fork tests |
| `buf lint` / `make proto` | Lint protobuf contracts / regenerate committed Go stubs; CI pins Buf 1.72.0 |

Database-backed tests need a **disposable PostgreSQL database** through
`NOXA_TEST_DATABASE_URL`; some fixtures also create scratch databases and need
that privilege. Without a configured reachable test database, some cases skip.
Use a separate test instance, not a production database. CI starts PostgreSQL 16
and runs Go race/coverage checks (70% root-internal and 50% client
minimums), Windows client tests, browser tests, protobuf checks, lint, security
analysis, and a backup/restore drill. Passing a local subset does not replace
these gates. [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml) contains the
exact commands and live protocol fixtures. Website checks are separate in [`website/README.md`](../../website/README.md).

### Performance measurements (2026-11-07)

These measurements decided three proposals; none of them changed code. Rerun them before revisiting the decisions.

**Media frame encryption (WebCrypto vs. a WebAssembly cipher).** The script
`node client/frontend/scripts/bench-media-e2ee.mjs` measures the real pinned LiveKit
e2ee worker with the noXa wrapper. Each frame is timed from enqueue to output
(Node 26 on a Windows desktop CPU, 300 frames per case):

| Frame | Encrypt p50 / p95 | Decrypt p50 / p95 |
|---|---|---|
| Opus 20 ms (160 B) | 0.09 / 0.17 ms | 0.10 / 0.17 ms |
| VP8 1080p60 delta (16.7 KB) | 0.11 / 0.26 ms | 0.11 / 0.23 ms |
| VP8 1080p60 keyframe (133 KB) | 0.34 / 0.98 ms | 0.23 / 0.62 ms |
| VP8 1440p60 keyframe (266 KB) | 0.43 / 1.41 ms | 0.33 / 0.98 ms |

The same frames through Chromium's own WebCrypto AES-GCM take no more than 0.1 ms
at p95 for 1080p delta frames, which is Chromium's timer resolution. At p95 a 1080p60 delta frame costs
about 1.6% of the frame budget to encrypt, and about 3% to encrypt and decrypt
together. Keyframes, sent roughly every 2 s, cost under 10% for both. The
decision rule was to look at a WebAssembly cipher only if 1080p60 video frames
exceeded about 1 ms at p95. They don't, so the maintained LiveKit cryptor stays.

**Video pacing gain.** The real pacer was simulated under virtual time at gains
1.0, 1.25, 1.5 and 2.0. A modelled bottleneck link (a drop-tail queue with 100 ms of buffer)
ran at 1.0x, 1.2x and 1.5x the congestion estimate:

- A higher gain only lowers end-to-end delay when the link has spare capacity above
  the estimate. At 1.0–1.2x it produces loss at the bottleneck: 32–293 packets
  dropped per 10 s at gains 1.5–2.0.
- A lower gain avoids that loss but adds 150–280 ms of p95 queueing. At 1.0–1.25 the pacer
  starts dropping expired packets itself after the estimate falls.
- A dynamic gain cannot tell the two cases apart without the bottleneck feedback
  that GCC already turns into the estimate.
- When the estimate drops below the source rate, the queue grows to seconds at
  any gain. Fixing that is the sender's job (resolution and frame-rate adaptation).

The static gain of 1.5 therefore stays (`internal/webrtc/media_pacer.go`).

**Database indexes.** A scratch database seeded with 1M Olm messages and 2M
deliveries, of which 2,000 were pending, ran the two pending-delivery sweeps:

- Both use the existing partial index `olm_delivery_pending_sender`
  (`WHERE state='pending'`) and read only pending rows: 207 buffers.
- Warm, they take 14 ms and 10 ms. The first cold run took about 150 ms, mostly JIT start-up and uncached pages.

The other hot paths are already covered by keys:

- Chat history uses `(channel_id, id)`.
- Private conversations use `(conversation_id, from_uid, client_reference)` and `(message_id, recipient_uid)`.
- Olm copies use `(message_id, device_id)`.
- `server_traffic_buckets` is small and indexed.
- `audit_log` is pruned by monthly partitions.

No index was added.

---

## 📂 Project Structure

```
noxa/
├── client/                     # Desktop Client (Wails v2 / Go + ES6 UI)
│   ├── desktop_windows.go      # Windows COM thread affinity & tray setup
│   ├── frontend/               # Single-page UI (Vite / ES6 / Modular CSS)
│   ├── hotkeys.go              # Global hotkey registration engine
│   ├── third_party/go-webview2/ # Locally maintained WebView2 Go module
│   └── ptt_windows.go          # Win32 Virtual Key low-level PTT observer
├── cmd/
│   ├── adduser/                # Offline account provisioning
│   ├── role-setup/             # Owner selection and roles-v1 activation
│   ├── server/                 # Standalone noXa Server entrypoint
│   ├── signrelease/            # Release manifest signing and verification
│   ├── version/                # Shared build/release version calculator
│   └── migrate/                # Standalone DB migration utility
├── internal/
│   ├── auth/                   # Ed25519 challenge & Argon2id authentication
│   ├── broadcast/              # Outbound message fanout & snapshot engine
│   ├── channels/               # Active channel tree manager
│   ├── e2ee/                   # Crypto primitives, ratchet library, attachment chunks
│   ├── filetransfer/           # Token-authenticated file pipeline
│   ├── netproto/               # Binary frame codec & JSON message definitions
│   ├── authorization/          # Named roles and channel access evaluation
│   ├── query/                  # ServerQuery line-based admin protocol
│   ├── store/                  # PostgreSQL data access layer & migrations
│   └── webrtc/                 # Pion WebRTC SFU, routing and RTCP diagnostics
├── mobile/                     # Installable PWA, service worker and browser tests
├── proto/                      # Protobuf sources and Buf generation policy
├── shared/                     # JavaScript modules imported by both the desktop frontend and the PWA
├── v1/                         # Generated Go protocol code
├── website/                    # Static product/download site and its tests
├── .github/
│   └── workflows/              # GitHub Actions (CI, Security, Docker, Lint)
├── Dockerfile                  # Multi-stage production container image
├── docker-compose.yml          # Development defaults; harden before production
├── docker-compose.external-db.yml # Override for external PostgreSQL
└── README.md                   # System documentation
```

---

## Branding assets

The transparent noXa logo is used on the login screen, in the application menu,
and, redrawn as a small mark, in this README's title image
([`assets/readme/`](../../assets/readme/) holds the README's SVG images). The original turquoise artwork is preserved;
the checkerboard background has been removed from the source JPEG.

| Asset | Location |
| :--- | :--- |
| Transparent logo (732 × 732) | [`client/frontend/public/branding/logo.png`](../../client/frontend/public/branding/logo.png) |
| Browser favicon (16–256 px) | [`client/frontend/public/favicon.ico`](../../client/frontend/public/favicon.ico) |
| PNG icons (32, 180, 192, 512 px) | [`client/frontend/public/branding/`](../../client/frontend/public/branding/) |
| Desktop app icon (1024 × 1024) | [`client/build/appicon.png`](../../client/build/appicon.png) |
| Windows app and installer icon | [`client/build/windows/icon.ico`](../../client/build/windows/icon.ico) |

The system tray embeds the same mark (ICO on Windows, PNG on macOS/Linux).
The frontend includes the favicon and Apple touch icon links. Vite copies the
public assets into the frontend build; Wails uses the desktop assets when the
application is rebuilt. Keep the transparent PNG as the branding source and
resize it when replacing icons, rather than converting it back to JPEG.
