# Configuration

[Back to the README](../../README.md) · [All guides](README.md)

<a id="configuration"></a>

## ⚙️ Configuration Reference

`NOXA_*` environment variables override `config.yaml`, which is searched first
in the working directory and then in `/etc/noxa`; missing values use built-in
defaults. Nested YAML keys use underscores in environment variables, for example
`webrtc.udp_addr` becomes `NOXA_WEBRTC_UDP_ADDR`. The server does not load `.env`
itself; Docker Compose uses it for interpolation.

Set a required native-client minimum in YAML, for example
`client_min_version: "0.6.20"`, or through `NOXA_CLIENT_MIN_VERSION`; it takes
effect after server restart. The checked-in default is `0.0.0`.
`0.0.0` keeps compatibility with older clients that omit a version or report a
non-semantic descriptive version; existing length/control-character checks remain.
With a minimum enabled, missing, malformed and older versions are rejected before
membership is published, for password, signature and anonymous logins alike.
Whatever the minimum is set to, a client that cannot make the server-bound
login proof is refused with the same wording when it asks for a login
challenge, naming the server's own version as the required one (see
[upgrading](security.md#e2ee-upgrade)).
Exactly `9.9.9` follows the running server's semantic version as a minimum,
including prerelease precedence; newer clients remain accepted. `9.9.9.9` is
invalid. Build metadata does not affect ordering. Invalid configuration or an
unparseable server version in sentinel mode prevents startup. Rejections include
the installed and required version and an update instruction, also on older
clients. This is a compatibility gate on self-reported version metadata, not
binary attestation. ServerQuery/gRPC integration sessions remain governed by their
separate authorization contract and cannot create native channel membership; an
integration account with a scope ceiling cannot sign in as a member at all
(see integration scopes).

**Soft updates.** The server also announces a recommended client version
(`client_recommended_version` / `NOXA_CLIENT_RECOMMENDED_VERSION`) together with
the minimum in its login reply. Empty (the default) recommends the server's own
release version (a development build recommends nothing); `none` turns it off.
A desktop client on an older release downloads and verifies the newest release in
the background, shows a short notice, and restarts into it right away, even
during a call; the restart restores the session. Turning off automatic
installation in the update settings disables this, and development builds never
update this way. A login refused by the hard minimum offers **Update now**.
While a member restarts into an update, others see an "updating…" badge in its
place without a leave sound; a return within two minutes clears the badge
silently, otherwise the usual leave notice follows.

**Session resume.** Every login reply carries a single-use resume token (kept in
memory only, by the server and the client). After a dropped connection or an
update restart the desktop and the web app log in as usual and present it; within
two minutes the server continues the session with the same client ID, channel,
mute/deafen state and stream watches, re-checking bans, devices and channel
access. Meanwhile others see a quiet "reconnecting…" (or "updating…") badge, and
members whose voice is still connecting (also after a normal join) show a wave
across their name (static with reduced motion). A deliberate leave, kick, ban or
expiry ends the session as before; a server restart forgets all tokens. A page
reload of the web app starts a new session. A guest without a linked device gets
no kept place after a dropped connection or an update restart and signs in
again as a new session; the update handover below still moves its session.

**Update handover.** On an updated server, a connected desktop client moves its
session to the new version before the old one exits. The new process starts
hidden and logs in with the session's resume token as the same account and
device; the server holds that login in standby (invisible, in no channel, no
presence or broadcasts, counted as a pending login, one per session, at most
20 seconds). The old process then goes silent and the new one commits: the
server moves client ID, channel and stream watches to it and closes the old
connection without a leave or join, the new window appears where the old one
was, and the new process rejoins voice and receives the current keys as usual.
If anything fails in between, the old session continues and the client falls
back to the restart with session resume. Older clients and servers keep the
restart.


This table lists commonly used settings and built-in defaults. See
[`internal/config/config.go`](../../internal/config/config.go) for the complete schema
and validation, [`config.yaml`](../../config.yaml) for a development example, and
[`docker-compose.yml`](../../docker-compose.yml) for container-specific overrides.

| Environment Variable | Default Value | Description |
| :--- | :--- | :--- |
| `NOXA_SERVER_NAME` / `NOXA_SERVER_PASSWORD` | `noXa` / empty | Displayed server name and admission password; required in production unless `NOXA_ALLOW_ANONYMOUS=true` |
| `NOXA_ALLOW_ANONYMOUS` | `false` | Acknowledge that an empty server password admits anyone, including anonymous guests, when `NOXA_DEV_MODE=false` |
| `NOXA_CLIENT_MIN_VERSION` | `0.0.0` | Native client minimum; `0.0.0` permits any version, exactly `9.9.9` requires the running server version or newer, e.g. `0.5.94` requires that release or newer |
| `NOXA_CLIENT_RECOMMENDED_VERSION` | empty | Client version desktop clients update to in the background; empty uses the server's release version, `none` disables, e.g. `0.6.3` |
| `NOXA_DEV_MODE` | `false` | Production validation by default; the checked-in development profiles explicitly opt in to `true` |
| `NOXA_TCP_ADDR` | `:12333` | Primary control TCP listener address |
| `NOXA_QUIC_ENABLED` | `true` | Also serve the control channel over QUIC (UDP). Desktop clients try it first and fall back to TCP |
| `NOXA_QUIC_ADDR` | empty | QUIC listener UDP address; empty uses `NOXA_TCP_ADDR`. Clients dial the control port number, so publish that UDP port |
| `NOXA_UDP_ADDR` | `:12334` | UDP keepalive ping/pong listener address |
| `NOXA_GRPC_ADDR` | `127.0.0.1:12338` | Plaintext gRPC administration listener; loopback is mandatory |
| `NOXA_QUERY_ADDR` | `127.0.0.1:12335` | ServerQuery admin protocol binding address |
| `NOXA_QUERY_ALLOW_REMOTE` | `false` | Explicitly permit a non-loopback raw ServerQuery bind; prefer SSH instead |
| `NOXA_QUERY_SSH_ENABLED` | `false` | Enable the SSH-wrapped ServerQuery listener |
| `NOXA_QUERY_SSH_ADDR` | `:12339` | SSH ServerQuery listener address |
| `NOXA_QUERY_ALLOWED_CIDRS` | empty | Comma-separated canonical CIDRs (e.g. `10.0.0.0/8,192.0.2.10/32`) allowed to connect to raw and SSH ServerQuery; other sources are closed before the banner. Empty allows every source the bind address reaches |
| `NOXA_FILE_ADDR` | `:12336` | File transfer upload/download listener address |
| `NOXA_HEALTH_ADDR` | `:12337` | Health/readiness HTTP listener, also serving `/events`, `/hooks/` and `/dl/` links; plaintext unless `NOXA_HEALTH_TLS_ENABLED=true`, so otherwise bind loopback or proxy it behind HTTPS |
| `NOXA_HEALTH_TLS_ENABLED` | `false` | Serve the health listener over TLS with the control certificate (requires `NOXA_TLS_ENABLED`); download links then use `https://` |
| `NOXA_METRICS_ALLOW_REMOTE` | `false` | Permit remote `/metrics` requests; without this opt-in, only IPv4/IPv6 loopback is accepted |
| `NOXA_PPROF_ENABLED` | `false` | Enable `/debug/pprof/` diagnostics (index and `cmdline`; Go runtime profiles are gone and answer `501`, use `perf` on the host); every pprof endpoint remains GET-only and direct-loopback-only |
| `NOXA_SHUTDOWN_TIMEOUT` | `30s` | Positive total grace period shared by all services during orderly shutdown |
| `NOXA_SHUTDOWN_GRACE_PERIOD` | `0s` | Announcement window before an orderly shutdown (max `10m`). After the first SIGTERM/interrupt, readiness turns unhealthy, clients get a countdown (repeated at 5 min, 1 min, 30 s and 10 s left, with a reconnect window so clients return spread over 5–60 seconds after the restart) and connected sessions keep working. New logins are refused during the period: updated clients are told when to come back and retry then, older clients see a closed connection and retry as usual; a second signal skips the rest of the wait, and the orderly shutdown then completes within `NOXA_SHUTDOWN_TIMEOUT`. Keep your orchestrator's stop timeout (e.g. Compose `stop_grace_period`) above grace period plus shutdown timeout |
| `NOXA_INGRESS_SHIELD` | `off` | Anti-raid shield: `off`, `auto` (raised by a connection surge) or `on`. While raised, every login first solves a SHA-256 proof-of-work challenge bound to its connection (desktop and web app solve it automatically, the web app in a background worker); clients without support are refused with "update noXa". The pre-auth connection caps still apply, and linking a new device waits until the shield is lowered |
| `NOXA_INGRESS_SHIELD_ARRIVALS_PER_SECOND` | `30` | `auto` surge threshold: new control connections within one second |
| `NOXA_INGRESS_SHIELD_DISTINCT_IPS` | `10` | `auto` surge threshold: distinct source addresses among them (IPv6 counted per /64) |
| `NOXA_INGRESS_SHIELD_DIFFICULTY` | `18` | Proof-of-work leading zero bits, `12`–`24` (18 ≈ 260k hashes, well under a second on a phone) |
| `NOXA_INGRESS_SHIELD_HOLD` | `5m` | How long an automatically raised shield stays up after the last surge second (`1m`–`1h`) |
| `NOXA_DATABASE_URL` | `postgres://...` | PostgreSQL connection URL |
| `NOXA_TLS_ENABLED` | `true` | Enable TLS 1.3 encryption on control port; without it desktops cannot sign in with an identity key (see [upgrading](security.md#e2ee-upgrade)) |
| `NOXA_TLS_DIR` | `./data/tls` | Directory storing the generated TLS certificate and key |
| `NOXA_TLS_CERT_FILE` / `NOXA_TLS_KEY_FILE` | empty | Custom certificate and key; both must be configured together |
| `NOXA_FILE_TLS_ENABLED` | `true` | Enable TLS 1.3 on file transfers; disabling is development-only |
| `NOXA_FILE_ROOT` | `./data/files` | Root storage path for uploaded channel files & avatars |
| `NOXA_SPEECH_NAMES` | `true` | Voice session names for desktop announcements ([Spoken names](operations.md#spoken-names)); clips live under `<file_root>/speech-names`. Off by itself when the speech engine is missing |
| `NOXA_FILE_MAX_CONNECTIONS` | `128` | Concurrent accepted file-transfer connections (1–10000) |
| `NOXA_FILE_USER_QUOTA_MB` | `0` | Per-user storage quota across uploads and moves (`0` means unlimited) |
| `NOXA_FILE_ORPHAN_CLEANUP` | `true` | Storage sweep, at most every six hours: removes upload leftovers (single-shot `.part-*` after 1 h, resumable `.part-r*` after 24 h) and blobs no files row references; never touches a referenced path, so deduplicated hard links stay intact |
| `NOXA_FILE_ORPHAN_DRY_RUN` | `false` | Log and count (`noxa_file_reconcile_total`) what the sweep would remove without removing anything |
| `NOXA_FILE_ORPHAN_GRACE` | `24h` | Minimum age of an unreferenced blob before the sweep removes it (at least `1h`) |
| `NOXA_FILE_ORPHAN_DELETE_MISSING_ROWS` | `false` | Also delete files rows whose blob is missing; by default they are only logged, since an unmounted volume looks the same |
| `NOXA_UDP_RATE_LIMIT_PPS` / `NOXA_UDP_RATE_BURST` | `200` / `400` | UDP per-source-IP packet rate limit and burst allowance for DDoS mitigation |
| `NOXA_PII_KEY_FILE` | `./data/keys/pii.key` | AES-256-GCM master key file path for PII encryption |
| `NOXA_CHANNEL_TEMP_LIFETIME_SECONDS` | `60` | Grace period before an empty temporary channel is removed |
| `NOXA_CHAT_MASTER_KEY_FILE` | `./data/keys/chat_master.key` | KEK file used to wrap persisted chat scope keys; back it up with PostgreSQL |
| `NOXA_CHAT_MASTER_KEY` | empty | Secret-injection override for the key file: one base64 32-byte key or a newline-separated `id:base64` key ring; never commit it |
| `NOXA_CHAT_LEGACY_HISTORY` | `encrypt` | One-time handling for legacy plaintext rows: `encrypt` or `purge` |
| `NOXA_CHAT_KEY_ROTATE_MIN_SECONDS` | `60` | Minimum interval used to coalesce scope-key rotations |
| `NOXA_CHAT_MAX_LENGTH` | `4096` | Maximum decrypted chat payload size in UTF-8 bytes |
| `NOXA_ECHO_CHANNEL_ENABLED` / `NOXA_ECHO_CHANNEL_NAME` | `true` / `Echo Test` | Create the network echo channel and enable isolated loopback |
| `NOXA_DEFAULT_OPUS_BITRATE` | `32000` | Default voice bitrate in bits/s |
| `NOXA_VIDEO_MAX_BITRATE` | `0` | Per-publisher video RTP ceiling in bits/s across slots/layers; `0` means unlimited |
| `NOXA_VIDEO_MAX_WIDTH` / `NOXA_VIDEO_MAX_HEIGHT` | `0` / `0` | Encoded video bounds; both zero means unlimited. Nonzero paired bounds require VP8 |
| `NOXA_WEBRTC_UDP_ADDR` | empty | Shared IPv4 WebRTC UDP listener; empty uses dynamic ports |
| `NOXA_WEBRTC_EXTERNAL_IPS` | empty | Public IPv4 addresses forwarding the fixed WebRTC UDP listener |
| `NOXA_WEBRTC_ICE_SERVERS` | `stun:stun.l.google.com:19302` | ICE server URLs for the SFU |
| `NOXA_WEBRTC_ENABLE_AV1` | `false` | Register optional AV1 video codec on the SFU engine |
| `NOXA_TURN_SECRET` / `NOXA_TURN_URIS` | empty / empty | TURN shared secret and advertised relay URIs |
| `NOXA_TURN_CREDENTIALS_TTL` | `24h` | TURN credential lifetime; must be positive and at most 30 days |
| `NOXA_RECORDING_ENABLED` / `NOXA_RECORDING_DIR` | `false` / `recordings` | Opt-in server recording; requires FFmpeg and recording permissions |
| `NOXA_RECORDING_MAX_CONCURRENT` | `16` | Server-wide budget of recorded sources (one FFmpeg process per participant mic, screen audio, camera or screen; also caps simultaneous channel recordings). A source over the limit is skipped and noted in the manifest; the recording continues |
| `NOXA_RECORDING_MAX_SECONDS` | `14400` | Longest single recording (4 h); it then ends like a normal stop. `0` = unlimited |
| `NOXA_RECORDING_WINDOWS_ACL_READY` | `false` | Acknowledge restricted, inheritable NTFS DACL provisioned on the recording directory for Windows |

`NOXA_CHAT_MASTER_KEY` takes precedence over `NOXA_CHAT_MASTER_KEY_FILE`.
Use secret injection for the override; it accepts either a single base64 32-byte
key or a newline-separated `id:base64` key ring for key rotation.

Default member assignment is managed through **Tools → Roles** in the
active `roles-v1` policy. The retired `NOXA_DEFAULT_GROUPS_ENABLED` setting does
not configure current roles. Video ceilings can also be managed through the
authorized media-limits interface.

### Join by hostname with DNS SRV

The desktop client accepts a hostname without a port in joins and bookmarks.
Publish an SRV record for service `noxa`, protocol `tcp`, pointing to the
server's **control TCP port** (including any externally mapped port):

```dns
_noxa._tcp.voice.example.com. 3600 IN SRV 0 5 23456 node.example.com.
node.example.com.             3600 IN A   203.0.113.10
```

Users enter `voice.example.com` to connect to `node.example.com:23456`.
The target must have an A and/or AAAA record. Lower priorities are tried first;
weights distribute the initial choice among targets with equal priority.
Unreachable targets are retried in resolver order within a 15-second connection
budget. Authentication and certificate trust failures stop the connection.

An explicit port, such as `voice.example.com:23456`, bypasses SRV. With no SRV
record, the client uses the entered hostname on port `12333`. IP literals also
use `12333` when their port is omitted. DNS failures are reported; an SRV target
of `.` declares the service unavailable. SRV lookups time out after 5 seconds.
Bookmarks retain the entered hostname and resolve it again on reconnect.
Certificate pins stay tied to that hostname (with default port `12333`), so
changing the SRV target does not bypass an existing pin.

After an unexpected connection loss or server restart, each server tab retries
automatically until the server returns. Attempts use exponential backoff with
jitter, capped at 30 seconds between attempts. The connection status shows the
next attempt; **Cancel reconnect**, **Disconnect**, or closing the tab stops
recovery. The reconnect-on-loss setting can disable it altogether. Authentication
rejections and certificate trust failures stop automatic recovery and require
manual attention; changed certificates are never automatically trusted.
Recovery keeps the same tab and requests its previous voice channel through the
normal permission checks. If that channel is unavailable or needs a password,
the client reports the failure and lets you choose a channel. Mute, deafen, and
voice activation mode are retained; cameras and screen sharing remain off.

This uses standard [DNS SRV records (RFC 2782)](https://www.rfc-editor.org/rfc/rfc2782)
and Go's [priority/weight-ordered SRV resolver](https://pkg.go.dev/net#Resolver.LookupSRV).

### Logging

Production logging uses Zap sampling: for each repeated message in a sampling
tick, it writes the first 100 entries and then every 10th entry thereafter.
Development logging keeps Zap's unsampled development configuration.

<a id="certificate-rotation"></a>

### Certificate trust and rotation

The generated certificate under `NOXA_TLS_DIR` is the server's persistent
identity. Back up that directory with the server data volume; replacing or
losing it changes the fingerprint seen by every client.

On first connection, the desktop client pins the control certificate's SHA-256
fingerprint. Later changes fail closed. For a planned rotation:

1. Generate or install the new certificate and record the fingerprint printed
   by the server at startup.
2. Verify that fingerprint with users over a separate trusted channel.
3. Reconnect. In the certificate-changed warning, compare the presented value
   with the verified value and choose **Trust new fingerprint** only when they
   match.
4. Reconnect once more and confirm the connection-security message reports the
   expected fingerprint. If verification fails, abort and restore the previous
   certificate and key; do not delete `known_servers.json` to bypass the check.
5. Secure messaging is bound to the pinned certificate fingerprint, so plan a
   rotation as a secure-messaging change too: readable history stays, but a
   desktop may need **Settings → Security → Recover secure messaging**
   afterwards. Each linked phone or browser holds a binding its desktop signed
   for the old certificate: it detects the change, blocks secure messaging
   and asks to be linked again. Link it again from a desktop that already
   trusts the new fingerprint (**Connections → PWA / Mobile login**). A browser
   guest instead shows the old and new fingerprints and continues only after
   its user explicitly accepts the change.

<a id="mobile"></a>

### Mobile web app

The Docker build compiles `mobile/` through Vite's production pipeline, including
its separate service-worker build. The runtime image contains the minified
JavaScript in `/web/app/assets/` and `/web/app/sw.js`; source maps and frontend
source files are not shipped. The separately hosted product website and the
Windows desktop frontend are not part of that Docker image.

The server can serve an installable web app for phones. It needs a domain name
with a publicly trusted certificate: browsers cannot pin the control
certificate, and passkeys bind to the domain.

| Key | Default | Purpose |
| :--- | :--- | :--- |
| `web.enabled` | `false` | Start the web listener |
| `web.addr` | `:12342` | Listener address (put HTTPS in front of it) |
| `web.public_url` | — | `https://` origin phones open; its host is the passkey relying party |
| `web.cert_file` / `web.key_file` | — | Native TLS with your own certificate |
| `web.acme` / `web.acme_email` / `web.acme_cache_dir` | `false` / — / `./data/acme` | Native TLS through Let's Encrypt (TLS-ALPN on :443) |
| `web.trusted_proxies` | `[]` | Exact proxy CIDRs allowed to send `X-Forwarded-For`/`-Proto` |
| `web.allowed_origins` | `[]` | Extra HTTPS origins accepted on `/ws` |
| `web.max_devices_per_account` | `10` | Linked devices per account, including the first desktop |
| `web.ws_connections_per_ip` / `web.ws_attempts_per_minute` | `8` / `30` | WebSocket admission per client IP; the first value also caps signed-in guest sessions per address (IPv4 or IPv6 /64) on every transport |
| `web.push_enabled` | `true` | Send Web Push notifications to linked phones |
| `web.push_vapid_key_file` | `./data/keys/vapid.pem` | Push signing key, created on first start; keep it to keep subscriptions |
| `web.push_subject` | `web.public_url` | `mailto:` or `https:` contact push services see |

Exactly one TLS mode is required: certificate files, ACME, or a TLS-terminating
proxy listed in `trusted_proxies`.

**Docker Compose with Caddy.** Point a DNS name at the host, then:

```bash
NOXA_WEB_DOMAIN=chat.example NOXA_WEB_ENABLED=true \
NOXA_WEB_PUBLIC_URL=https://chat.example \
docker compose --profile mobile up -d
```

**Other proxies.** The proxy must pass WebSocket upgrades on `/ws`, overwrite
`X-Forwarded-Proto` and `X-Forwarded-For`, and allow long-lived connections.
Its address must be the only entry in `web.trusted_proxies`.

```nginx
location / {
    proxy_pass http://noxa:12342;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header X-Forwarded-For $remote_addr;
    proxy_set_header X-Forwarded-Proto https;
    proxy_read_timeout 1h;
}
```

```yaml
# Traefik (Docker labels on the noxa service)
- traefik.http.routers.noxa-web.rule=Host(`chat.example`)
- traefik.http.routers.noxa-web.tls.certresolver=letsencrypt
- traefik.http.services.noxa-web.loadbalancer.server.port=12342
```

**What the app does.** The web app covers the desktop client's everyday
features:

- **Chat:** rich text (markdown, custom emoji, link previews, images in a
  lightbox, inline video), an emoji picker, replies, reactions, pins,
  editing and deleting, @mentions (users, roles, @here), keyword highlights,
  undo send, join/leave lines, a new-messages divider, blocked users' messages
  folded, channel topics and slow mode, polls, threads and forum channels,
  search inside a chat and across history, an **Inbox** of unread
  conversations and mentions, **Saved messages**, chat export (text or
  passphrase-encrypted), and a camera/photo/file attach sheet.
- **Direct messages and private groups:** end-to-end encrypted, with
  attachments, voice messages, typing and read receipts (can be turned off),
  safety numbers (compared aloud or by scanning each other's QR code), disappearing messages, muting, missed-call lines, and group management (rename,
  invite, remove, roles, owner, leave, delete).
- **Voice and calls:** voice channels with push-to-talk or voice activation,
  microphone settings and test, per-member volume, whispering, priority
  speaker, raised hands, voice-room chat, a data saver, watching cameras and
  screens on a stage, and private audio/video calls with camera switching and
  call waiting.
- **People:** status and status message, display name and profile picture,
  profile cards, a member list, contacts, private notes, blocking and pokes.
- **Notifications:** per-event and per-channel levels, do not disturb, quiet
  hours, sounds and an **Activity** list of mentions, messages, calls,
  invitations and pokes. The phone also sends these filters to the server, so
  muted pushes are not sent at all.
- **Files:** a per-channel file browser with an upload queue, rename, move,
  delete and integrity checks.
- **Settings and diagnostics:** **You** has the profile, contacts and a
  searchable list of settings (appearance with themes, accent and text size;
  chat display; notifications; voice; direct messages; language; data and
  storage; about), then the account (passkeys, devices, key backup,
  servers). **Diagnostics** shows live ping, runs a connection test and
  exports logs.
- **Administration:** owners, administrators and members with the matching
  permissions get **You → Administration**: roles and their members, bans,
  channels and their access, server settings, chat filters, webhooks, custom
  emoji, the audit log and complaints. Moderators can also move, mute, kick
  and ban members from their profile card or the Servers tab. Banning a guest
  also bans its IP address (shown as a separate IP ban, which also blocks members
  on that address); lifting the guest ban lifts both. Web guests seen only as a
  loopback or trusted-proxy address get no IP ban. The ban list (also the
  ServerQuery and gRPC ban readers) shows the address of an IP ban only to
  members who also hold **View remote addresses**; other ban managers see
  `hidden` there and can still lift the ban.
- **Tablets and desktops:** from 900 px wide the app switches to a
  three-column layout with a sidebar, chat tabs, a details panel, a voice card
  and a quick switcher (Ctrl/Cmd+K) that also opens Search, Inbox, Saved
  messages and Activity.
- **Sharing into the app:** on Android, the app appears in the system share
  sheet; shared text and files go to a chat you pick.

**Linking a phone.** In the desktop client choose **Connections → PWA / Mobile login**. Scan the QR code with the phone camera, or open the server
address on the phone and type the hidden code. The phone
shows **Number of this device**, twelve groups of five digits from its own key,
and the desktop shows the number of the device that asks. Compare all twelve
groups, with a typed code just as with the QR code: the server creates the code
and could use it itself, only the number proves that it is your phone. Approve
on the desktop only if all groups are the same. If one side shows no such number
or only two digits, deny and update noXa there. The phone can then save
a passkey, which lets a new phone sign in without the desktop. A device signs
its link or passkey request with the key it asks to have linked; the server
refuses a request without that signature, so the web app must be the version
this server serves (reload it after a server update). Administrators
list, sign out and reset devices with `devicelist`, `devicerevoke` and
`devicereset` (ServerQuery) or `ListDevices`, `RevokeDevice` and
`ResetDevices` (gRPC). Devices unused for 180 days are signed out after a
warning at 166 days; an account's first desktop never expires.

**Signed device revocations.** When you sign out one of your devices from a
desktop or phone that is itself a trusted device of the account, that device
signs the revocation (`noxa-device-revocation-v1` over the revoked device's
exact keys, the time and the reason). The server stores the statement and
lists recent revocations next to your active devices in the key directory.
Your contacts and your other devices check the signature against your device
chain and then pin the revocation: the device stays refused for direct
messages and secure messaging even if a server later lists it as active
again, its sessions end, and the conversation shows that you signed it out.
Only your first device can revoke itself. Revocations nobody signed (an
administrator's reset, idle expiry, an integration or an older app) are still
applied, but clients show them as removed by the server. Older clients ignore
the statements and keep relying on the server's device list. A revoked
device also stops vouching: devices it approved are no longer trusted until
another trusted device approves them again (the first device always stays the
anchor), and an ongoing encrypted call rekeys with a fresh media key as soon
as a device fails as revoked, so it cannot derive later keys. This release
adds migration `069_device_revocations.sql`; run the matching `migrate`
offline before starting the server.

**Several servers.** Each server serves its own copy of the app at
`https://<server>/app/`, so one installed app (home screen icon) belongs to one
server, with its own sign-in, keys and notifications. **You → Servers** (or the
⋯ menu in the Servers tab) is a per-browser bookmark list: the first open of a
server adds it, **Add server** saves another address, and choosing one opens
that server's app. Another server's name appears once it has been opened there,
because the app's content security policy only allows connections to its own
server.

**Invitations, rules and backups.** Channel invitations from the desktop
(`noxa://<host>/invite/<channel>#<token>`) open in the app as
`https://<server>/app/invite/<channel>#<token>` or `/invite/<channel>#<token>`;
a `noxa://` link can be pasted in the Servers tab's ⋯ menu. Someone not yet
signed in joins after signing in or continuing as guest. When the server has
rules, the phone shows them and stays out of channels and chat until they are
accepted. **You → Back up this device's keys** saves the phone's keys in a file
encrypted with a passphrase (AES-256-GCM with a PBKDF2-SHA256 key, 600,000
iterations; format in `mobile/src/core/backup.js`); **Restore from backup** on
the sign-in screen signs the same device in again as long as it has not been
signed out. A confirmed phone can confirm another device of the account for
direct messages, copy its direct-message history to it and rename devices
(**You → Devices**).

**Notifications.** In the phone's **You → Notifications**, turn on
notifications for direct messages, mentions, pokes and incoming calls. On
iPhone this needs iOS 16.4 or later and the app added to the Home Screen.
The server needs outbound HTTPS to the browsers' push services (Google,
Mozilla, Apple). Pushes carry only the kind of event and, unless the phone
turned on **Hide notification details**, the sender's nickname and channel
name; message text never leaves the server in a push, and direct messages stay
end-to-end encrypted. A mention reaches a phone whose app is closed when the
message names the account's stored name (its registered nickname or identity
display name); a display name chosen only for one session is matched while
that session is online. While the account's desktop has seen input in the last
two minutes, pushes for messages wait 60 seconds and are dropped if the
conversation is read in that time; calls always push at once, and **Always
notify this phone** turns the delay off. Reading a conversation on any device
clears its notification on Android and desktop browsers; iPhones clear it when
the app next opens, because iOS ends subscriptions that receive pushes without
a visible notification.

**Direct messages, voice and calls.** Direct messages are end-to-end
encrypted with Olm for every confirmed device of both people, so they reach
the desktop and the phone (see [Encryption](security.md#encryption)). Contacts verify each device against the identity they pinned: the
account's first desktop, and devices it approved. A passkey only signs a new
device in. It never gives the device your direct messages: confirm it yourself
in **Settings → Devices & E2EE Trust** on the desktop or under **You** in the web
app, after comparing its number. When you approve a phone, the desktop can copy
recent direct-message history to it (90 days by default; up to 10,000
messages and 50 MB, deleted from the server when the phone has it or after
24 hours). Copied records are marked as copied history. Disappearing messages are never copied. Updated apps send
direct messages only with end-to-end encryption; older apps can still send
legacy direct messages to a contact with a single desktop, and are asked to
update when the contact has several devices or uses the web app.

A linked phone or browser trusts its own account only through the desktop
statement it was linked with: its account root is the key of the desktop that
approved the link, never a key the server reports. Every desktop of an account
signs in with the account's one identity key, so any of them can link. If the
account's key changes (for example, a desktop with a different key signs in
with the password and rebinds the account), phones and browsers linked
earlier stop sending secure messages and ask to be linked again from a
desktop that has the current key. A typed link code, a passkey sign-in without
a link statement, or a backup from before this release also asks for a new
link.

Voice channels, watching streams and private calls use WebRTC in the
browser. Private calls are relay-only, so they need TURN (`turn.managed`);
on mobile networks that block UDP, offer TURN over TLS on port 443 as well
(configure `turn.tls_proxy_listen_addr` and exact `turn.tls_proxy_trusted_ips`
for a private PROXY-protocol backend behind the TLS proxy). A callee's desktop and phones ring
together; the device that answers takes the call. Attachments travel over
`/ft` on the web listener, end-to-end encrypted as on the desktop.

Messages written while the phone is offline wait in an encrypted outbox and
are sent when it reconnects, or by the service worker through Background
Sync on Android. Unsent messages expire after 14 days.

The web app reconnects by itself after a lost connection, a server restart, a
full or busy server, and when it was opened without network. It stops and
shows the reason when the server refuses the sign-in for good: a ban, a wrong
server password, guest sign-in turned off, an app or server version that is
too old, or a signed-out device.

**What the phone stores.** The device's Ed25519 and X25519 keys live in the
browser's IndexedDB, encrypted with a non-extractable WebCrypto key. Signing out
or revocation deletes the local device keys. Normal sign-out preserves saved
passkeys so they can be used to sign in again. Direct-message history, contacts' pinned
identities, the outbox, saved-message references, the activity list, call
history and content shared into the app are kept in IndexedDB under the same
key and are deleted on sign-out. Account-specific settings (including contacts,
notes, blocks and presence text) are cleared too; browser appearance preferences
and server bookmarks are retained. The server keeps each device's public keys, name,
creation and last-use times, and the passkey's public key and sign counter; it
never receives private keys. Channel messages are encrypted with
server-managed keys, as on the desktop.
