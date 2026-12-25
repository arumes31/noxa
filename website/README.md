# noXa product website

A static product and Windows-download page using the client's OLED Midnight
palette, hosted at <https://noxa.wowcraft.pw/>. The same origin serves the PWA
at `/app/` through HTTPS port 443. Windows download links point directly to
the latest release asset on GitHub. The desktop public test server address
is `wowcraft.pw`.

## Files and local preview

Only `public/` is deployed. It contains semantic HTML, CSS, a small browser
script and local branding/screenshots. There is no application
server, analytics, remote font request, or service worker. Guide content is
rendered to ordinary HTML by `npm run build`; the committed `public/` artifact
can also be served directly without Node.js.
Tests, tooling, this document, and design references are not published.

Use Node.js 24 (the CI version), or a supported Node.js version of at least 22:

```sh
cd website
npm ci
npx playwright install chromium
npm run build
npm run preview
```

Open <http://127.0.0.1:4173/noxa/>. The same static content is served
at `/` and `/noxa/`; verify `/noxa/` before publishing. Links to assets use
relative paths so the page works at either base path. Downloads and navigation
remain ordinary links when JavaScript is disabled. Screenshot links open their
full-size images without JavaScript; JavaScript adds an enlargement dialog.

## Validation

```sh
npm test
npm run check:release
```

The deterministic suite validates the public artifact and uses Chromium for
both base paths. It covers 320, 390, 768, 1440, and 1920 pixel widths, including
the primary download in the 390 by 844 first viewport. It checks local
resources, anchors, repeated download links, overflow, menu and dialog keyboard
behavior, no-JavaScript fallbacks, reduced motion, and browser errors.
Authoring checks cover obsolete-guide removal without changing unrelated public
files and rejection of an invalid screenshot source before existing captures change.
Linux CI installs Chromium dependencies with
`npx playwright install --with-deps chromium`.

`check:release` is a separate network integration check against GitHub's latest
release API. It checks the asset metadata without downloading the executable.
A missing expected asset fails the check; an unavailable network is reported
separately. The deterministic browser suite does not depend on that API.

Playwright keeps failures and traces under `test-results/`; its CI HTML report
is under `playwright-report/`. Those local outputs are ignored by Git and are
outside the published directory.

## Product screenshot provenance

`public/assets/screenshots/app-chat.png` and `app-roles.png` are captures of
the actual noXa frontend at application commit
`b2cf8d062249316dfe0a823ce5f38f6665da97d9`. They use fictional local demo
messages, members, channels, roles, and the reserved `community.example`
hostname. The page identifies the images as demo data. They are browser
captures with native API fixtures, not a connection to a production server
or proof of an active voice or encrypted session.

The chat image captures the 1280 by 800 client viewport. The roles image is a
crop of the real Roles dialog at a 1280 by 1100 viewport. `scripts/capture-manifest.json` records the
application source commit, Chromium version, viewport, locale, timezone, and
capture timestamp. The supplied concept mockups are not used as app captures.

To refresh from the checked-out application source, run from the repository
root:

```sh
npm --prefix client/frontend ci
npm --prefix client/frontend exec -- playwright install chromium
node website/scripts/capture-client.mjs
```

The capture script starts the actual frontend on `127.0.0.1:12367`, injects
the fictional native API fixtures, blocks external network requests, captures
the two images, and refreshes the manifest. Inspect both images and the
manifest before committing them, then run the website tests and compare
desktop/mobile previews. The script and fixture data stay outside `public/`.
Update the application commit recorded above when replacing these captures.

`public/assets/screenshots/pwa-chat.png`, `pwa-you.png`, and `pwa-connect.png`
capture the current mobile Chat, You, and sign-in components at 390 × 844 with
fictional local data. Run `node website/scripts/capture-mobile.mjs` after
installing `mobile/` dependencies and Chromium to refresh them. The script checks
that the composer, Send button, navigation and sign-in action fit in the viewport.
Their source revision and browser are recorded in `scripts/capture-mobile-manifest.json`.
Both capture scripts accept `PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH` for an existing
Chromium browser and `NOXA_CAPTURE_SOURCE_ROOT` for a separate Git source checkout.
They validate the source revision before replacing any images.
External requests and service workers are blocked during both capture workflows.

## Download contract

Every Windows download points to:

```text
https://github.com/arumes31/noxa/releases/latest/download/noxa-client-windows-amd64.exe
```

The release marked **Latest** must contain an asset named exactly
`noxa-client-windows-amd64.exe`. This is the Windows x64 client, not the server.
The executable is downloaded directly from GitHub; no NPM download redirect
or server-side copy is needed. Authenticated file-transfer routes under
`/dl/` are separate from these public release links.

Changing the release asset name requires updating the page and its download
tests together. No release version is embedded in the page, and download links
do not require browser-side API calls or JavaScript.

The page links to [all releases](https://github.com/arumes31/noxa/releases),
[latest release details](https://github.com/arumes31/noxa/releases/latest), and
the generated [server setup guide](public/guides/server-setup/index.html)
(`guides/server-setup/` on the site).
“Latest” does not imply stable; the product remains labeled Public alpha.

## Guides and SEO

The landing page uses the user-selected **Signal room** direction from Impeccable
Overdrive. `assets/js/signal-room.js` adds a pointer-driven WebGL field around the
real client capture. Its critically damped movement settles completely; the pixel
budget is capped at 500,000. Rendering stops off screen, in background tabs and
when paused. Touch layouts, reduced-motion preferences, data-saving mode and
unavailable/lost WebGL contexts retain the still SVG composition. No microphone,
audio, telemetry or external runtime is used by the effect. The guide library
remains a reading surface with static screenshots and full written instructions.

Hallmark's audit covers the live homepage and all 13 guide routes. Marketing word
budgets and one-line navigation rules require interpretation for long technical
documents; raw linter counts are not a count of broken pages. The follow-up fixes
address numbered tables of contents, reading measure, small labels and screenshot
captions. See `seo-audit.json` for the evidence and measurement limits.

The guide library lives at `/guides/`. Edit `scripts/guides/clients.mjs` or
`scripts/guides/server.mjs`, then run `npm run build`. The generator writes
the guide index, individual HTML pages, and `public/sitemap.xml`. Generated
HTML is committed and checked for drift in CI. The homepage links to the guide
library and uses SoftwareApplication metadata; guides have article and
breadcrumb metadata. `public/robots.txt` advertises the canonical sitemap.

`seo-audit.json` records the 1 November 2026 audit evidence, fixes and measurement
limits, using the public Claude SEO single-page checklist. No ranking, field
Core Web Vitals, or indexing score is claimed without the corresponding data.

Refresh guide screenshots using `node scripts/capture-client.mjs --guides-only`.
They show the actual frontend with fictional local data, no live server or
hardware capture. `scripts/capture-guides-manifest.json` records their source
commit and browser. The additional captures show the connection screen,
Audio and voice settings, Channel access, Desktop Studio, and a separate current
Roles capture (`app-roles-guide.png`). Guide refreshes preserve the homepage's
original Roles capture and its recorded provenance. All published
guide screenshots open full size and work without JavaScript.

## Hosting and validation

The [Website workflow](../.github/workflows/website.yml) validates pull requests,
builds and smoke-tests the website image. The main-only publisher builds a
non-deployment candidate tag with provenance and SBOM, pulls and scans its
exact digest (Critical findings block publication; High findings are reported),
then smoke-tests the same digest before publishing the commit lookup tag
`ghcr.io/arumes31/noxa-website:sha-<full-commit>`.
Commit and candidate tags are mutable lookup references, not deployment IDs.
Deploy only the verified `ghcr.io/arumes31/noxa-website@sha256:<digest>` recorded
in the successful workflow summary and `noxa-website-image.ref` artifact.
`Dockerfile` serves only the validated public artifact using Caddy on port 8080;
local sync-conflict copies, tooling and node_modules are excluded from its context.
Use `compose.yaml` behind the existing HTTPS proxy, setting
`NOXA_WEBSITE_IMAGE` to the verified digest reference (never a tag). The example joins
the existing `npm_default` proxy network and exposes the `noxa-website` network alias.
Override `NOXA_WEBSITE_NETWORK` when the proxy uses another network. It does not
publish a host port. Proxy the site's default route to `http://noxa-website:8080`.
Keep the `/app/`, `/ws`, API and file-transfer routes directed to the noXa web
listener, and the exact Windows download route redirected to GitHub Releases.
The website image is separate from the noXa server image. Updating it does not
require restarting the voice server or PostgreSQL. Keep the previous verified image
digest and proxy configuration for rollback before recreating the website container.

Validate before copying the static files to the host. Keep a copy of the
previous public directory for rollback; deploy only `public/`, never the
repository, test fixtures or operator files.

## Updating the page

Keep the Signature composition and product claims grounded in the current
client and repository documentation. Check desktop and mobile screenshots
after layout changes. Keep actual app captures distinct from illustrative UI,
and inspect every published image for private messages, production hostnames,
tokens, and personal information. A new screenshot must document its source,
application commit, capture method, and refresh procedure.

The canonical URL and social metadata use <https://noxa.wowcraft.pw/>.
Update those values and browser tests together if the public domain changes.

## README demo GIF

`assets/readme/demo.gif` is a recording of the actual frontend with the same
kind of fictional, local-only native API fixtures: a self-update, connecting
to `community.example`, joining a voice channel with several speakers, channel
chat, watching a member's channel screen stream, an encrypted direct message
and an accepted private call. The channel stream catalogue is mocked; the call
connects to a real in-page WebRTC peer that shares a screen while the caller
turns on the camera. Shared screens play a clip of Big Buck Bunny
((c) Blender Foundation, CC BY 3.0), downloaded once to `~/.cache/noxa-demo`.
Regenerate it from the repository root (Docker is used for ffmpeg):

```sh
node website/scripts/record-demo.mjs
```
