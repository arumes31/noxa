# ServerQuery administration

[Back to the README](../../README.md) · [All guides](README.md)

<a id="serverquery"></a>

## 💻 ServerQuery Admin Protocol

noXa exposes a line-based administrative text interface on `127.0.0.1:12335`
for host-local automation. The raw protocol is plaintext: a non-loopback bind is
rejected unless `NOXA_QUERY_ALLOW_REMOTE=true` is set explicitly. For remote
administration, enable the SSH transport on port `12339` instead. Docker Compose
does not publish either administration port by default; publish `12339` when
enabling Query SSH.

### Key ServerQuery Commands

| Command | Arguments | Description |
| :--- | :--- | :--- |
| `login` | `<unique_id_or_nickname> <password> authorization_model=roles-v1` | Authenticate an integration-enabled account; current roles determine access |
| `clientlist` | none | List currently visible connected clients |
| `channellist` | none | List currently visible channels |
| `channelinfo` | `cid=<channel_id>` | Inspect a visible channel |
| `rolelist` | `[cid=<channel_id>]` | Read the authorized role/access editor state and its revision |
| `rolechange` | `data=<escaped_JSON_with_expected_revision>` | Change roles, assignments or access under hierarchy checks |
| `membermove` | `data=<escaped_JSON_with_client_id_and_destination_channel_id>` | Move a member under current channel and hierarchy checks |
| `memberkick` | `data=<escaped_JSON_with_client_id>` | Remove a member from the server |
| `memberban` | `data=<escaped_JSON_with_client_id_and_duration_seconds>` | Ban a connected member |
| `broadcast` | `data=<escaped_JSON_with_text>` | Send a one-time encrypted alert (up to 2048 bytes of text, and the escaped command must fit the 512 KiB line limit) to every connected member allowed to view the server (server-level `view_channel`); requires `manage_server`, is audited and is not stored or replayed. Delivery is best effort, like other server-wide events |
| `ingressshield` / `ingressshieldset` | — / `data=<escaped_JSON_with_override>` | Show the anti-raid shield (mode, operator override, whether it is raised, until when, difficulty), or force it with `{"override":"on"}` / `{"override":"off"}` and return it to the configured mode with `{"override":"auto"}`; requires `manage_server`, and every change is audited |
| `messagebulkdelete` | `data=<escaped_JSON_with_channel_id_and_message_ids>` | Delete up to 100 messages of one channel (`channel_id` 0 = server chat) in one transaction and return `deleted` and `not_found` IDs. Own messages need `view_channel`, other members' messages `manage_messages` in that channel; one message the account may not delete rejects the whole request. Members get the usual delete events; deleting others' messages is audited |
| `integrationscopes` / `integrationscopesset` | `data=<escaped_JSON_with_unique_id>` / `data={"unique_id":…,"scopes":[…]}` or `{"unique_id":…,"full":true}` | Read or replace an integration account's scope ceiling (needs `manage_server`, audited) |

**Integration scopes.** An integration account can be limited to a scope
ceiling, so a bot gets only the APIs it needs. Scopes never grant anything:
every call still needs the role permission it checks. Without a ceiling an
account keeps its current access. Scopes: `server:read`, `server:manage`,
`roles:read`, `roles:manage`, `channels:manage`, `members:voice`,
`members:move`, `members:kick`, `members:ban`, `devices:manage`, `audit:read`,
`complaints:manage`, `events:read` (gRPC `Events.Subscribe` and the event
WebSocket) and `messages:manage`. Every ServerQuery command and gRPC method maps
to one scope (an empty ceiling allows nothing); signing in (`login`, gRPC
`Authenticate`) needs none. Set them with
`adduser -integration -integration-scopes messages:manage,events:read`, the
`integrationscopesset` command or the gRPC `SetIntegrationScopes` RPC. A scoped
caller can only hand out scopes it holds and cannot clear a ceiling. A change
signs the account's open integration sessions out: they must log in again.

The ceiling binds the account, not one interface. An account with a ceiling
(an empty one included) cannot sign in as a member on the control port or the
web client, by password, identity key, linked device or session resume: the
login is refused with "this account is limited to the integration interfaces",
and setting a ceiling ends the account's open member sessions. A member session
is authorized by roles alone, so it would not be limited by the scopes. A bot
that must also be a member (for example to join voice) needs an account without
a ceiling, or a second account for that purpose. Do not set a ceiling on an
account a person signs in with: only a higher-ranked account with
`manage_server` can clear it again, and nobody outranks the owner.

**Voice bots.** `internal/botvoice` reads Opus packets from an Ogg/Opus file
and paces them as RTP for a WebRTC audio track (the publisher `cmd/loadtest`
uses). It cannot publish on servers with `noxa-media-e2ee-v1`: media keys go
only to enrolled noXa devices over Olm ratchet controls, which bots do not have
yet, so `botvoice.CheckServer` refuses such servers.

Provision integration accounts offline with `adduser -integration`; this enables
login but grants no roles. Current capabilities and hierarchy apply to every
operation, including existing sessions. Retired numeric permissions and privilege
tokens have no compatibility fallback. Use `help` for the complete command list.
SSH sessions must separately negotiate `NOXA_AUTHORIZATION_MODEL=roles-v1`.

<details>
<summary><b>Click to expand ServerQuery session example</b></summary>

```text
$ telnet 127.0.0.1 12335
NOXA ServerQuery <server_version>
type 'help' for a list of commands
login <integration_nickname> <account_password> authorization_model=roles-v1
authorization_model=roles-v1
error id=0 msg=ok
quit
error id=0 msg=ok
```

Replace the angle-bracket placeholders with the provisioned account credentials
(escape spaces as `\s`). After login, run `channellist` or `rolelist` to obtain
current IDs and revisions before constructing a mutation; examples must not
assume fixed IDs or a universal administrator account.

</details>
