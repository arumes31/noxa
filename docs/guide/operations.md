# Operations

[Back to the README](../../README.md) · [All guides](README.md)

## Operations

Production operators should define service-level objectives, practice backup
and restore drills, and keep their incident runbook outside the deployment being
operated. Update these local procedures when architecture, telemetry or recovery
steps change. The `docs/` directory and `docker/secrets/` are local-only and ignored
by Git; keep operator notes and credentials out of the public repository.

The image sets `GOMEMLIMIT=700MiB`, a soft Go heap limit sized for a 1 GiB
container that leaves room for one spoken-name synthesis (about 250 MB in its
own process, outside the Go heap). Raise it with the container's memory limit
(or set `GOMEMLIMIT=off`). At most three 64 MiB password checks run at once; logins
past that get `server is busy, try again in a moment` and are counted as
`noxa_auth_failures_total{reason="busy"}`.

`noxa_push_deliveries_total{result}` counts Web Push attempts: `ok`, `retry`
(a 429/5xx or network failure retried up to twice within the 20-second send
budget, honouring `Retry-After`), `gone` (expired subscription, removed) and
`failed`. Incoming webhook responses carry `X-RateLimit-Limit` (5 per
3 seconds per hook), `X-RateLimit-Remaining` and `X-RateLimit-Reset`
(seconds); a 429 also sets `Retry-After` to the real reset time.

`noxa_ingress_shield_events_total{event}` counts the anti-raid shield:
`raised` and `lowered` (also written to the audit log with their cause),
`challenged`, `solved` and `failed` logins, and `rejected` clients that cannot
solve a challenge. A raised shield with few `solved` events means a flood
that is not finishing logins.

`noxa_control_disconnects_total{transport, reason}` counts closed control
connections (`tcp` or `ws`) by fixed reason: `eof`, `unexpected_eof`,
`local_close`, `read_timeout`, `read_error`, `write_timeout`, `write_error`,
`protocol_error`, `frame_too_large`, `auth_timeout`, `preauth_rejected`,
`server_inactivity`, `kicked`, `shutdown`, `panic` and others. A rise in
`auth_timeout` or `preauth_rejected` points at stalled handshakes or a
connection flood; `protocol_error` and `frame_too_large` at incompatible or
misbehaving clients.

### Spoken names

The Docker image contains the offline TTS engine used to record the bundled
announcements: the sherpa-onnx v1.13.8 CLI (Apache-2.0) and the Supertonic 3
int8 model (OpenRAIL-M weights), both verified at build time against the
SHA-256 pins in `tools/voices/ST13.json`. The CLI is a glibc build; the image
stays on Alpine and runs it through its own glibc loader under
`/opt/noxa-speech`, used by nothing else. This adds about 172 MB to the image
(rootfs 221 MB → 393 MB; compressed pull 90 MB → 225 MB).

When a desktop client first needs a name, it asks the server by session ID;
only sessions currently on the server and visible to the asker can be voiced,
never free text. The server strips duplicate suffixes (`#2`, `#M1`), emoji
and control characters, keeps at most 32 characters, synthesizes the name once
per language (one synthesis at a time, 15 s limit, about 250 MB RAM while it
runs) and masters it like the bundled clips. Clips are stored under
`<file_root>/speech-names/<language>/`; a clip unused for 30 days is deleted
and made again when needed. Each session may send 40 requests at once, then
1 per second, and cause at most 10 new syntheses, then 1 per minute. Until a name is cached the client plays the generic
announcement, so nothing waits for the server. Builds without the engine
(`go build`, non-Docker installs) log once that spoken names are unavailable,
do not advertise the feature, and clients keep the generic announcements.

A name the voice reads wrongly can be given a spelling it reads correctly, in
`<file_root>/speech-names/pronunciations.json`, per language (upper and lower
case of the name do not matter):

```json
{
  "de": { "Dave": "Däiv", "becksn": "Becksen" },
  "en": { "Joshibär": "Yoshi bear" }
}
```

The file is read on every request, so no restart is needed: the next request
for that name makes a new clip. A desktop client that already fetched the old
clip keeps it until the app is restarted. If two entries differ only in upper
and lower case, the first in sorted order is used. A file that is not valid JSON is ignored.

### Voice diagnostics

**Client Info** shows ping and reported client version for visible members.
Owners and administrators additionally see **Reception on this member's client**:
loss, received packets discarded by playout, silent/non-silent concealment,
actual/target/minimum jitter-buffer delay,
adaptive playback acceleration/deceleration, and output state as reported by that
receiver. Unsupported counters display **—**. Older clients may show an unknown version and no client report;
server-side RTCP feedback can still provide loss/jitter measurements. The discard
percentage covers the latest reporting interval; its cumulative packet count is
also included in the operator snapshot. Missing or reset counters remain unknown.
Packets can arrive and still be rejected by playout, so low network loss alone
does not prove uninterrupted audio.

The separate playback-health badge reports recent playback conditions rather
than grading ping. Unknown output, missing/truncated measurements and stale
reports cannot establish healthy playback. Selected ICE protocol and candidate
types are shown without collecting candidate addresses; these cannot identify
an underlying VPN route or relay. Owner/admin diagnostics correlate fresh
publisher SSRCs, SFU ingress/publication observations, subscriber output SSRCs
and receiver reports. Their sample windows and clocks differ, so comparisons
do not establish exact per-stage packet loss or one-way latency.

Updated receivers retain speaking transitions across the measurement interval,
instead of relying on a single instantaneous audio level. Zero RTP energy alone
does not prove silence because Chromium can report it during WebAudio playback.
Known quiet microphone intervals show a
neutral **idle** status rather than grading comfort-noise buffering or concealment
as impaired speech. Actual packet loss/discards and suspended output still surface;
missing activity measurements remain unknown. This only changes diagnostics, not VAD.
Owners/admins can inspect buffer, speech-concealment and loss timelines alongside
the accessible history table. Missing values and collection gaps remain gaps.
Voice, watched-stream, Client Info and Server Info diagnostics share peer-scoped
RTCStats collections (at most 250 ms old), retaining their own interval baselines.

When buffer delay grows, compare the target with the browser's minimum, packet
arrival timing and the selected media route. A VPN exit node or relay can affect
media even when the server has a public address. Test a different route before
changing capture settings or forcing a smaller buffer; a lower buffer preference
cannot remove delivery gaps or override the browser's network-derived minimum.

Operators can query the loopback-only health endpoint from inside the server
container. With the repository's Compose service name:

```sh
docker compose exec noxa wget -qO- 'http://127.0.0.1:12337/debug/voice?nickname=Example'
```

Use either `nickname` or `client_id`, or omit the filter for a bounded snapshot.
Reports contain counters, not audio. In addition to the latest detailed report,
the server retains up to 60 compact summary samples over five minutes in memory
per client. History is isolated by connection, channel epoch and media session;
it is cleared on the relevant lifecycle changes. Samples older than 15 seconds
are marked stale. The endpoint stays
loopback-only even if remote metrics are enabled.

### Stream operator diagnostics

To compare a publisher's stream across viewers without logging into a client:

```sh
docker compose exec noxa wget -qO- 'http://127.0.0.1:12337/debug/streams?nickname=Example'
```

This GET-only endpoint accepts direct loopback connections, including when remote
metrics are enabled. It exposes current publications, eligible viewers' watch and
output states, fresh sender reports, server ingress/forwarding counters and each
receiver's video pacing queue, feedback age and local packet-drop counters.
Pacing counters cover the recipient's entire video connection, including retries;
they are not losses for one source. Server frame rates count RTP timestamps, not
successfully decoded frames. No media payloads or network addresses are included.

For a scoped, point-in-time server view of the publisher's selected ICE pair,
use the separate loopback-only endpoint with the publisher ID, publication
`generation` and ingress `ssrc` from `/debug/streams`:

```sh
docker compose exec noxa wget -qO- 'http://127.0.0.1:12337/debug/stream-route?publisher_id=EXAMPLE&slot=screen&generation=23&ssrc=42'
```

The response includes each candidate's address, port, protocol and type, plus an
opaque `route_token`. Pass that token in subsequent requests to reject a changed
peer, ICE epoch or candidate pair with HTTP 409; stale publication or membership
scope also returns 409. Invalid scope returns 400. This is a loopback access
boundary, not endpoint authentication, even when remote metrics are enabled.
Addresses are confined to this operator response, never ordinary client stream
telemetry; ICE credentials and SDP are not returned. Candidate tuples describe
Pion's selected pair and may differ from host wire tuples after NAT or container
translation. A successful snapshot does not attest continuous route stability.

Publisher-facing TWCC feedback uses one worker per connection so a slow feedback
write does not block the recorder and incoming RTP reads. Pending feedback is
bounded to four batches and 64 KiB of serialized reports, plus one in-flight
batch (decoded objects add overhead). Reports retain their original arrival
measurements and order. Before admission and sending, reports pending for 250 ms
are discarded; overflow discards the oldest pending reports. This omits feedback,
not media, and does not fabricate packet loss or bandwidth. The shared audio/video
TWCC scheduling changes; audio RTP pacing and non-TWCC RTCP remain unchanged.
`upstream_feedback.dispatch` distinguishes admission, completed write attempts,
errors, queued bytes, and discarded reports. Missing dispatch data means unknown;
a successful write does not prove delivery. On shutdown pending reports are
cleared, while Pion closes the transport before waiting for the in-flight write.
This removes a reproducible feedback/read dependency; it is not by itself proof
of stable 1080p60 on a particular network.

Use either `nickname` or `publisher_id`, or omit the filter. Snapshots contain at
most 32 publications and 32 eligible viewers per publication. Filters select from
that bounded snapshot; when `truncated` or `viewers_truncated` is true, an absent
row does not establish that a stream or viewer is missing. Viewer-facing
**Stream details** keeps its existing access checks and shows only that viewer's
forwarding path.

### Data retention

The server runs bounded housekeeping at startup and every five minutes:

- Delivered offline DMs: 30 days after delivery. Undelivered messages are retained. A message waiting for an offline recipient counts as delivered once the recipient's client acknowledges it; without an acknowledgement it is sent once more at the recipient's next sign-in (clients drop the duplicate) and counts as delivered then.
- Server recordings: 30 days after the recording ends. Active recordings and processes still cleaning up are retained. Recognizable abandoned recording sets use their last manifest write time. Corrupt manifests and unrelated files are preserved for operator inspection.
- Audit events: 180 days, including daily aggregates. Daily aggregates retain the cutoff calendar day in UTC. The serving role cannot update or delete audit events: expiry runs through the owner-rights function `noxa_prune_audit_log` (migration 074), which never removes an event younger than 180 days.
- Spoken name clips: 30 days after their last use (a fetch, or a session connecting or renaming with that name).

Each pass removes at most 500 rows per database table and 128 recording files, and scans at most 128 recording directory entries. Existing backlogs therefore expire gradually. Housekeeping uses indexed queries, skips locked rows, has a bounded execution context, and runs independently of chat and audio requests. Shutdown cancels and joins the worker before closing storage. These limits apply to the live database and recording directory; independently retained backups are not rewritten.

#### Audit log partitions

`audit_log` is partitioned by month (UTC) since migration `068_audit_log_partitions.sql`. **Upgrading to this release needs the offline `/out/migrate` run described under [Runtime database privilege separation](#runtime-database-privilege-separation)** — the server refuses to start against the old schema. The migration copies every audit row into the partitioned table inside one transaction (same ids, same id sequence; the table is locked while it runs, which takes about a second per few hundred thousand rows) and fails if the row count differs.

The serving role cannot create tables, so `/out/migrate` maintains the partitions: every run creates the partitions for the current month and the next 12 months, and moves any rows that reached the `audit_log_default` partition into a monthly partition of their own. Inserts never fail for a missing month; they land in the default partition, and the server logs a daily warning (`audit_log needs partition maintenance`) when next month's partition is missing or the default partition holds rows. Running `/out/migrate` at least once a year, as every upgrade does, is enough.

`audit_partition_retention_months` (default `0`, keep every partition) lets `/out/migrate` drop whole monthly partitions that ended more than that many months before the current month; it must be `0` or at least `6`, so it never removes audit rows the 180-day row retention above would keep. Each dropped partition is recorded in the audit log (`audit.partition_dropped`, with the number of rows it held). Chat messages are not partitioned: reactions, pins, polls and discussions reference messages by id, and PostgreSQL only allows such references to a partitioned table through a key that includes the partition column.

Migrations `070_olm_session_initial_delivery.sql` and `071_olm_session_target.sql` add two indexes to `olm_sessions` (built `CONCURRENTLY`, so the table stays writable), used by every delivered DM copy's acknowledgement and by admission. **Upgrading to this release needs the offline `/out/migrate` run**, as for 068.

### Readiness probe

Readiness (`/readyz`) shares one probe result per second across callers, so a
burst of requests costs at most one database check per second. Route `/readyz`
and the other monitoring paths only to monitoring clients; the same listener also
serves download links and integration routes, which must stay reachable.

### Runtime database privilege separation


Production (`dev_mode=false`) checks the complete migration ledger and its
checksums before opening listeners. It never applies migrations at startup and
refuses superuser, database/schema owner, privileged role membership, schema
creation, temporary-table creation, or writable migration-ledger permissions.
Development mode also requires offline migrations; it only relaxes the runtime
privilege check for local tooling.

Stop the server and take a verified backup before an upgrade. Run `/out/migrate`
from the `noxa-operator` tools profile with the offline owner's credentials.
`NOXA_MIGRATION_DATABASE_URL_FILE` supplies a separate owner URL for external
PostgreSQL. The serving container receives only `NOXA_COMPOSE_DATABASE_URL_FILE`
(the runtime URL) or the dedicated `NOXA_RUNTIME_DB_PASSWORD_FILE` secret for
`noxa_runtime`; it does not mount the owner's password.

After the initial migration, provision the dedicated runtime and read-only
backup roles as the database owner. The SQL script also sets default grants
for future tables/sequences created by that owner, protects the schema ledger,
and removes inherited role memberships. Run it against this application's
dedicated database only. Passwords must be distinct and at least 24 characters:

```bash
read -r -s -p 'Runtime database password: ' NOXA_RUNTIME_PASSWORD; printf '\n'
read -r -s -p 'Backup database password: ' NOXA_BACKUP_PASSWORD; printf '\n'
export NOXA_RUNTIME_PASSWORD NOXA_BACKUP_PASSWORD
docker compose exec -T -e NOXA_RUNTIME_PASSWORD -e NOXA_BACKUP_PASSWORD postgres \
  psql -U "${POSTGRES_USER:-noxa}" -d "${POSTGRES_DB:-noxa}" \
  < scripts/provision-database-roles.sql
unset NOXA_RUNTIME_PASSWORD NOXA_BACKUP_PASSWORD
```

Store the runtime password in `NOXA_RUNTIME_DB_PASSWORD_FILE` (or use a complete
runtime URL), and the backup password in `BACKUP_POSTGRES_PASSWORD_FILE` with
`BACKUP_PGUSER=noxa_backup`. Keep the owner credential exclusively in the
operator tools and PostgreSQL service. For external PostgreSQL, run the same
SQL using the owner connection and `sslmode=verify-full`. Re-run provisioning
after migrations that intentionally replace protected tables. The script
updates credentials for the named dedicated service roles; do not use them
for other databases.


### Encrypted database backups

The backup profile publishes only `.tar.gz.age` files. Set
`BACKUP_AGE_RECIPIENTS_FILE` to a public age recipient file (an SSH public key is
also supported); keep the corresponding private identity off the server.
Each encrypted bundle contains `database.dump`, `keys/pii.key`, the complete
`keys/chat_master.key` ring, and a format manifest. The backup container reads
`noxadata` read-only as UID 10001, matching the application's private key files.
For a custom deployment, mount the actual configured keys; an environment-only
key override must also be supplied to this protected backup source.

Plaintext staging requires tmpfs and is removed on success or failure. Allow
RAM for both the compressed dump and archive; Compose supplies `/tmp` as tmpfs.
If encryption fails, a key changes during the dump, or a required key is missing,
no archive is published or uploaded. Seven-day local retention applies to the
new encrypted archives. Existing plaintext backups require a separate verified
conversion; uploaded objects and unrelated host backups are not rewritten by
this script. Uploaded files and recordings need the separate full data-volume
backup as well.

The script expires local archives only. Remote copies are never deleted by the
backup job, so configure a lifecycle rule on the destination (for example an
S3 expiration rule that also expires noncurrent versions) matching your
retention. Every archive holds the database and both application keys, so an
unexpired remote copy keeps erased data recoverable by anyone with the age
identity: keep that identity offline, rotate the recipient if it may be exposed,
and test a restore after changing either.

Restore on a trusted machine using `age -d -i <private-identity> -o bundle.tar.gz
<archive.tar.gz.age>`, extract into a private directory, and restore
`database.dump` with `pg_restore --exit-on-error --no-owner`. Restore both key
files to the configured application paths with owner-only access before
starting the matching server version. The CI image test performs this complete
round trip and compares both key files and relational fixture data.

### Remote ICE address policy

The SFU rejects remote loopback, private and shared-address-space candidates by
 default, across SDP, trickle ICE and peer-reflexive discovery. mDNS resolution
is disabled. For intentional LAN/VPN clients, set `webrtc.allowed_remote_cidrs`
(or `NOXA_WEBRTC_ALLOWED_REMOTE_CIDRS`) to the specific client subnets. An
explicit loopback-only UDP listener permits loopback for local testing.
Link-local/metadata, multicast and unspecified addresses remain blocked even
with an allowlist. Public server-reflexive and TURN relay candidates continue
to work; operator-configured STUN/TURN discovery servers are unaffected.
