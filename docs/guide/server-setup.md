# Server setup

[Back to the README](../../README.md) · [All guides](README.md)

<a id="quick-start"></a>

<p align="center">
  <img src="../../assets/readme/section-quick-start.svg" width="100%" alt="Quick start: run it in a few minutes">
</p>

## ⚡ Quick Start

For the desktop client, download `noxa-client-windows-amd64.exe` from
[GitHub Releases](https://github.com/arumes31/noxa/releases/latest).
Releases also include `noxa-server-linux-amd64`, checksums, and a signed manifest.
Container builds publish `linux/amd64` and `linux/arm64` images to
[`ghcr.io/arumes31/noxa`](https://github.com/arumes31/noxa/pkgs/container/noxa).
The desktop updater verifies the signed manifest using its embedded trusted keys.
Each release also ships signed delta patches
(`noxa-client-windows-amd64-from-<version>.patch`, zstd with the old executable as
dictionary, built by `cmd/mkpatch`) from the three previous releases. The updater
uses a patch only when its result matches the full executable's signed checksum;
otherwise it downloads the full executable, so every version can still update.

> [!TIP]
> The fastest way to run noXa is using **Docker Compose**.

### Option 1: Docker Compose (Recommended)

1. Clone the repository:
   ```bash
   git clone https://github.com/arumes31/noxa.git
   cd noxa
   ```

2. Create an explicit development environment, build the server image,
   and start its database:
   ```bash
   cp .env.example .env
   docker compose build noxa
   docker compose up -d postgres
   ```

   The sample uses development credentials and publishes ports on all host
   interfaces. Restrict it with host bindings/firewall rules during setup. Before exposing a
   deployment, set `NOXA_DEV_MODE=false`, replace the sample PostgreSQL
   credential, and set `POSTGRES_SSLMODE` to `verify-full` (or supply `NOXA_COMPOSE_DATABASE_URL` with that sslmode).
   The bundled `postgres` service has no TLS certificate, so this also needs
   a certificate configured on it or a TLS-enabled database; see
   [Prepare the server for other users](#5-prepare-the-server-for-other-users).
   Each Compose secret also supports an `_FILE` counterpart; configure exactly
   one non-empty source. Set an `_FILE` value to a readable host path; Compose
   mounts it read-only at `/run/secrets/...`. Prefer a path outside the
   repository—`docker/empty-secret` is only the checked-in empty fallback.
   On Linux, keep the source directory root-owned `0700` and each source file
   root-owned `0444`; Compose mounts individual files, never the directory.
   This permits the non-root service reader without exposing host traversal.
   Production startup rejects the sample credential and plaintext database
   transport. It also requires `NOXA_SERVER_PASSWORD` (or an explicit
   `NOXA_ALLOW_ANONYMOUS=true` for an open server).

   For an external PostgreSQL URL, use both Compose files on every command:
   `docker compose -f docker-compose.yml -f docker-compose.external-db.yml ...`.
   The override removes the bundled database dependency; skip the
   `docker compose up -d postgres` step and ensure the external database is ready.

   **Upgrading from a release that used Redis.** Redis was only pinged for
   readiness and has been removed. After updating, delete the `redis` service
   and its `redisdata` volume from your Compose file (with the supplied file:
   `docker compose up -d --remove-orphans`, then `docker volume rm noxa-redisdata`),
   and remove `REDIS_PASSWORD`, `REDIS_PASSWORD_FILE`, every `NOXA_REDIS_*`
   variable and every `redis_*` key in `config.yaml`. Leftover settings are
   ignored with one warning that names them. A `redis` service left in your own
   Compose file must go in the same step: its entrypoint script no longer
   exists, so it cannot start.

3. Follow [New server setup](#new-server-setup) below to create the owner,
   activate roles, and start the server. Admin privilege tokens have been retired.

### Option 2: Building from Source

Successful `main` builds publish signed stable releases
and mark them **Latest** for the client updater. Each new commit advances the
highest stable patch tag; rerunning a published commit reuses its tag.
`VERSION` and the package declarations set the minimum version on that major/minor
release line. CI stamps the actual release patch into the binaries, Windows
package resources, and signed manifest. Prerelease tags do not advance the stable
sequence. Change the synchronized baseline declarations to start a new release line.

The desktop updater shows download, verification, installation and restart stages.
Downloads can be cancelled before verification begins. **Restart now** keeps the
current app open until the replacement confirms startup; failed startup restores
the previous executable without rolling back settings, identity or chat history.
This automatic recovery applies to the supervised restart, not a later manual
launch after closing the app. A uniquely named `.noxa-previous-*.exe` backup is
retained beside the executable for manual recovery.

#### Prerequisites

* **Go**: `>= 1.27.3` for the root and client modules; the separately tested WebView2 fork declares its own version.
* **Node.js**: `>= 24`
* **Wails CLI**: `go install github.com/wailsapp/wails/v2/cmd/wails@v2.17.0` (match `client/go.mod`)
* **PostgreSQL**: `>= 16`
* **Desktop platform dependencies**: WebView2 on Windows; GTK 3, WebKitGTK 4.1, Ayatana AppIndicator, X11/XTest development libraries on Linux. The [CI workflow](../../.github/workflows/ci.yml) lists the Linux packages it installs.
* **Optional services**: TURN for restrictive NATs, and FFmpeg for server recording (included in the Docker image).

#### Build Backend Server

```bash
# Build the standalone server with automatic Git version metadata
make build

# Inspect the exact version embedded by this source state
make version

# After creating the owner and activating roles (see New server setup below),
# start a local-development server. Use your configured database URL.
NOXA_DEV_MODE=true NOXA_DATABASE_URL="postgres://noxa:noxa@localhost:5432/noxa?sslmode=disable" ./bin/noxa
```

On Windows PowerShell, use the equivalent native wrapper:

```powershell
./scripts/build.ps1 version
./scripts/build.ps1 server
```

`make build` writes `bin/noxa`; the PowerShell server wrapper writes
`bin/noxa-server.exe`.

#### Build Desktop Client

```bash
# From the repository root
make client-build
```

```powershell
./scripts/build.ps1 client
```

Stable versions come from `vMAJOR.MINOR.PATCH` tags. Untagged commits and
dirty trees receive deterministic commit/content metadata automatically.
Plain `go build` and `wails build`
also use Go's embedded VCS information, while the Make targets additionally
stamp the exact dirty-tree fingerprint into the binary.

The client build writes to `client/build/bin/`. Custom builds that need the
signed updater must embed trusted public keys using `NOXA_UPDATE_PUBLIC_KEYS`
for Make or `-UpdatePublicKeys` for the PowerShell wrapper. The private signing key is never part
of the client build.

---

## New server setup

Use a fresh PostgreSQL database and matching current server/client versions.
These steps initialize a new installation; do not run them to reset an existing
server. The examples use Bash and the repository's Compose service name `noxa`.
Keep the development stack restricted to your machine while setting it up; the
sample Compose file publishes ports on all host interfaces.

### 1. Create the first account and make it the owner

After the Docker build and dependency startup above, keep the server stopped
while running the offline setup commands:

```bash
docker compose stop noxa
docker compose --profile tools run --rm --no-deps noxa-operator /out/migrate
read -r -s -p 'Choose an owner account password: ' OWNER_PASSWORD; printf '\n'
printf '%s\n' "$OWNER_PASSWORD" | docker compose --profile tools run -T --rm --no-deps noxa-operator /out/adduser \
  -nickname owner -password-stdin
unset OWNER_PASSWORD
```

Store the password securely and copy the exact `unique_id` printed by `adduser`.
The password is passed through standard input, so it is absent from command-line
arguments and shell history.
`adduser` initializes the fresh schema and creates an account; it does not grant
administrative rights by itself. If it reports that the account already exists,
it has not changed that account's password.

Replace the placeholder below with that exact ID, not the nickname:

```bash
docker compose --profile tools run --rm --no-deps noxa-operator /out/role-setup \
  -owner-uid '<unique_id from adduser>' \
  -activate -confirm ACTIVATE-ROLES-V1 \
  -chat-master-key-file /data/keys/chat_master.key \
  -query-timeout 30s
```

Before starting, complete [Runtime database privilege separation](operations.md#runtime-database-privilege-separation)
to provision `noxa_runtime` and `noxa_backup`, and configure their distinct password
files in `.env`. This is also required for the development Compose stack.

```bash
docker compose up -d noxa
docker compose logs --tail=50 noxa
docker compose exec noxa wget -qO- http://127.0.0.1:12337/readyz
```

Confirm the setup report says `active: true` and readiness returns `ok`.
Activation is a one-time operation and refuses to run alongside a serving
server. The selected account becomes **Server owner**, with full administrative
access. There is no first-join admin claim or privilege token.

For a source installation, build `go build -o bin/adduser ./cmd/adduser` and
`go build -o bin/role-setup ./cmd/role-setup`. With the server stopped, export
your `NOXA_DATABASE_URL` and run those binaries with the same arguments. Set
`-chat-master-key-file` to the server's actual key path (default
`./data/keys/chat_master.key`) and share the same configured key override, if any.
Use `role-setup -h` to inspect the setup and activation options.

### 2. Connect as owner and grant administrators

Open the desktop client, connect to `localhost:12333` (or your server's hostname),
and enter `owner` as the **Account login / guest name** and the chosen **Account password**. A server
join password, if configured, is separate from the account password. Compare the
server certificate fingerprint with its startup log before trusting it.

To appear as `Daniel`, enter it in the optional **Display name** field. Everyone
on the server sees that name; the `owner` login, identity, and roles stay the same.
Use **Settings → Change display name** to change it during a session. The login form
restores the server, account and optional display name from the last successful
connection. A new installation starts with empty fields; a bookmark's **Display
name override** applies when loading that bookmark. Names must contain 1–64 characters without control characters.
Live changes require a server version that supports display names.

Under **Optional details**, **Remember passwords for this connection** stores
account and server passwords separately from settings, protected by Windows
DPAPI for the current OS account. It is opt-in per server/account pair. Uncheck it
to delete that pair's saved passwords immediately. Failed connections do not
replace the remembered profile or passwords. Platforms without OS protection
can remember connection details but do not store passwords.

Open **Tools → Roles**, then **Members**. Find a registered member,
select the **Administrator** role and choose **Add role** to grant admin access.
Only the owner can grant Administrator or transfer ownership. Keep this role
limited to trusted operators; use Moderator for routine moderation.

In **Tools → Roles**, the owner can enable **Protect from deletion** for
important roles. Administrator roles start protected. To delete a protected
role, the owner must turn protection off and save first. Deletion then requires
confirmation in a modal and removes the role's assignments and channel overrides.

To provision another password account, stop the server, run `adduser` with a
different nickname/password, then start the server again. Grant its role through
the owner account. Ownership transfer is available in the Members view; it gives
the recipient ownership and removes your owner protection.

### 3. Configure roles and member defaults

The initial policy is closed: `@everyone` has no grants, the Member, Moderator
and Administrator roles are unassigned, and no default member role is selected.

1. In **Tools → Roles**, select an existing role or **Create role**. Use
   **Start from a template** for Member or Moderator, adjust the permissions,
   and save. Roles add permissions together; a role's name alone grants nothing.
2. Order roles with **Move role up/down**. Managers can only manage roles and
   moderate members below their permitted hierarchy; a permission checkbox
   alone does not bypass that hierarchy.
3. Use **Members → Add role** for existing registered accounts. As owner, set
   **Role for new members** if future registrations should automatically receive
   Member. This saves immediately and does not change existing accounts or
   guests; Administrator cannot be assigned automatically.
   You can also right-click a member and choose **Assign roles…**; this appears
   only when your permissions and role hierarchy allow managing that member.
   This also works for guests using a saved client identity. Adding their first
   role registers that identity for persistent assignments, applies the role
   immediately and retains it on reconnect. Opening the menu changes nothing.
   Ephemeral guests without an identity key cannot retain role assignments.
   Update the server as well as the client to use guest role assignment and
   public display names (including display names for the owner account).
4. Configure `@everyone` only for access you intend every member and guest to
   have. Keep moderation and server-management permissions in dedicated roles.

### 4. Open channels and verify access

Right-click a channel and choose **Channel access**. Existing channels
start with **View channel → Deny** for `@everyone`, so assigning Member alone
does not make them visible.

**Edit channel** also opens **Channel access** and lets you keep, replace, or
remove the channel password. Access rules are edited separately; save metadata
first or confirm discarding unsaved edits when opening access settings.

Use **Preview role changes** before saving an access draft. Each role is checked
with `@everyone`. Search by name or unique ID to inspect a member's saved and
proposed permissions, including their combined roles and individual overrides.

- For a members-only channel, keep that deny and add a Member role override
  allowing **View channel**, along with the desired chat/voice permissions and
  their prerequisites.
- For a public channel, use the **Public** preset and review its `@everyone`
  permissions before saving. Presets change `@everyone`; other exceptions still
  apply.
- Use **Sync with parent** for child channels that should follow the parent's
  access policy, or **Customize this channel** for separate rules. Changes to a
  parent's policy also affect its synced children.
- Save, then use **Check access** for a regular member and a guest. It checks
  saved permissions, not unsaved edits, passwords, bans or resource limits.
  Also connect with a non-admin account to check joining, chat and voice;
  owner/admin access bypasses configurable channel overrides.

### 5. Prepare the server for other users

Before exposing it, configure production database credentials and PostgreSQL
TLS, set `NOXA_DEV_MODE=false`, and choose your server admission policy. Setting
`POSTGRES_SSLMODE` alone does not enable TLS on PostgreSQL: configure its
certificate/key or use a TLS-enabled database. In Compose, explicitly pass any
additional `NOXA_*` settings in the `noxa.environment` section; entries in `.env`
are only used where the Compose file references them.

Publish the control TCP port `12333`, file-transfer TCP port `12336`, the UDP
keepalive port configured by `NOXA_UDP_ADDR` (default UDP `12334`), and the
configured WebRTC media ports. WebRTC needs reachable ICE candidates and suitable
NAT/firewall or TURN configuration; UDP `12334` alone is not the voice transport.
Keep administration and health ports private. See the
[configuration reference](configuration.md#configuration) for listener settings.

For a Docker bridge or port-forwarded host, a fixed WebRTC UDP port is easier to
publish than the default dynamic ports. For example, add the following to the
`noxa` service in a Compose override, replacing the documentation IP with your
public IPv4 address:

```yaml
services:
  noxa:
    environment:
      NOXA_WEBRTC_UDP_ADDR: ":12367"
      NOXA_WEBRTC_EXTERNAL_IPS: "203.0.113.10"
    ports:
      - "12367:12367/udp"
```

Forward/allow that same UDP port at the router and firewall. External IP
advertising requires a fixed UDP listener; it does not create a port forwarding
rule. Configure STUN/TURN for your network as needed. The bundled `turn` profile
and its relay-port settings are described in [`.env.example`](../../.env.example).
The bundled coturn shares only the dedicated `noxa-turn-net` network with the
noxa container, disables TCP relays and refuses to relay to loopback, private,
CGNAT, link-local and ULA addresses except noxa's fixed address on that network
(`TURN_NOXA_IP` in `TURN_NETWORK_SUBNET`), so TURN credentials cannot reach
PostgreSQL or other internal services. If clients relay to another
private noxa media address (LAN-only deployments), allow exactly that address
with `TURN_ALLOWED_PEER_IP`.

Back up PostgreSQL together with the matching chat/PII keys, uploaded files,
recordings, TLS identity and configuration. Verify a restore before relying on
the installation.
