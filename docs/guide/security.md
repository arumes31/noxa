# Security and encryption

[Back to the README](../../README.md) · [All guides](README.md)

<a id="security"></a>

<p align="center">
  <img src="../../assets/readme/section-security.svg" width="100%" alt="Security: what protects the server">
</p>

## 🔒 Security

The implementation includes:

- **Authentication**: Ed25519 identity challenges and Argon2id password verification, carried over the TLS control connection.
- **Login limits**: five failed logins lock a source for five minutes. A source is one IPv4 address or one IPv6 /64 on every transport (TCP, passkey, ServerQuery, SSH, `/events`). Password failures also lock that account name. TCP, `/events`, SSH and gRPC share one budget per account, and its nickname and unique ID count together, so switching transport or name does not add guesses; only the loopback ServerQuery port counts separately, so wrong passwords on the public port cannot lock it. Ed25519 key logins are limited only per source, because a signature cannot be guessed. When the limiter is full, the source lockout that expires soonest makes room; account lockouts are never dropped. gRPC answers a locked or busy login with the retryable `RESOURCE_EXHAUSTED`, not `UNAUTHENTICATED`.
- **Connection caps before login**: at most 2048 pending logins in total and 16 per source, so many sources are needed to crowd out real users. ServerQuery over SSH allows 16 unauthenticated handshakes (2 per source); only a logged-in SSH session takes one of the 10 shared ServerQuery slots.
- **Strict TOFU Certificate Pinning**: Clients pin self-signed TLS certificates on first connect.
- **PII Storage Protection**: Sensitive user metadata columns are encrypted at rest with AES-256-GCM authenticated data.
- **Delegated Role Management**: Managers can manage only lower roles and cannot grant capabilities they do not hold. Only the owner can grant Administrator.


<a id="encryption"></a>

### Encryption in detail

**What is end-to-end encrypted.** Direct messages and private-group messages,
with their attachments, edits and deletes, between desktops and the mobile web
app:

- **Protocol.** Olm, the double ratchet as implemented by
  [vodozemac](https://github.com/matrix-org/vodozemac), compiled to
  WebAssembly and used by both clients (`noxa-olm-v1`). There is one Olm
  session per pair of devices; every device of the sender and of the
  recipients receives its own copy, and the conversation, sender, recipient
  device and message ID are authenticated inside every message. Keys ratchet
  forward with every message, so a session key stolen later cannot open
  earlier messages (copied history is the exception, see "New devices").
- **Primitives.** X25519 for the Olm handshake, AES-256-CBC with
  HMAC-SHA-256 for messages. The Olm MAC is **truncated to 64 bits**, as the
  Olm specification defines. Olm accounts are published as bundles signed by
  each device's Ed25519 noXa key; contacts verify devices against the
  identity they pinned (the account's first desktop and the devices it
  approved). Changed identities need explicit confirmation; account resets
  are accepted only through a signed reset chain.
- **Not claimed.** This is not the Signal protocol and is not wire-compatible
  with Signal or Matrix; it is not post-quantum.
- **Server role.** The server relays and stores ciphertext and enforces
  admission (complete device fanout, limits, membership) without being able
  to read messages. It still sees metadata: who talks to whom, when, message
  sizes and device lists.
- **Older history and older apps.** Direct messages from before this protocol
  used static X25519 + XSalsa20-Poly1305 (NaCl box) keys without forward
  secrecy. Updated apps never send that way. Older apps still can, and
  updated apps still show such messages, labelled as legacy encryption
  (readable, not editable). An updated app never falls back to the weaker
  encryption: if a contact has no end-to-end key yet, it does not send and
  says that the contact needs to update.
- **New devices.** Copying history to a newly linked device transfers
  readable records only (signed per transfer by the source device, never keys
  or sessions); copied records are marked as verified on the other device,
  not on the new one. The copy is sealed with the two devices' long-term
  X25519 keys (NaCl box) and kept by the server for up to 24 hours, so it has
  no forward secrecy: someone who stores it and later obtains one of those
  long-term keys can read the copied history.
- **Private-call signalling** still uses the static device keys; private-call
  media itself is end-to-end encrypted with per-call keys (see below).
- **Guests.** A guest that signs in with an identity key (desktop password-less
  logins, browser guests) uses the same protocol for direct messages: its key
  is its own account root and registers its device itself. A browser guest has
  no desktop to vouch for the server, so it pins the server's certificate on
  first use; if the certificate changes, secure messaging pauses until the
  guest explicitly reviews and accepts the new fingerprint. Sessions without an
  identity key cannot send direct or group messages.

**Channel voice, video and screen sharing (`noxa-media-e2ee-v1`).** On a
server that advertises this capability, every channel microphone, camera,
screen and screen-audio frame is encrypted on the sending device before it
reaches the server's media relay (SFU), and decrypted only on the receiving
device. The frame cipher is the maintained LiveKit FrameCryptor (AES-GCM,
pinned `livekit-client` 2.23.0) run in a dedicated worker on both browser
transform APIs (RTCRtpScriptTransform and the older encoded-streams API).
Each publication slot gets a fresh random key per epoch; keys travel only as
authenticated, expiring, single-device ratchet controls (the same
`noxa-olm-v1` sessions as direct messages, never stored at rest and never
shown as messages) to the devices the channel roster names. A new epoch starts
on every join, leave, kick, device change, reconnect and publication change
and every five minutes, so a newcomer cannot decrypt earlier media and a
departed device cannot decrypt later media. There is no unencrypted fallback:
an old client, a keyless guest session, a browser without encoded transforms
or a server without the device directory gets an explicit message and no
media. While media is encrypted the SFU negotiates Opus, VP8 and H.264
Baseline (profile 42001f); H.264 is used only by publishers that declare the
encrypted H.264 frame format (the desktop does, the mobile app publishes VP8),
and VP9, AV1 and HEVC are off. The server cannot start recordings (an existing
recording can still be stopped and keeps its files and retention), whisper is
unavailable, stream previews are not uploaded (a stream shows its picture once
watched), and the connection benchmark is unavailable. The echo test channel
returns your own encrypted media, decrypted with your own key.
Limits: the server still sees who is in a channel, packet sizes and timing,
the clear VP8 keyframe header (dimensions) and, for H.264, every NAL unit
before the first slice (SPS, PPS and SEI: profile, level, dimensions and any
encoder metadata); every participant who receives
the keys can record what they receive (the app has no call recorder, external
recorders cannot be prevented); a key is shared by everyone in the channel, so frames prove channel
membership, not which member sent them: with the server's help, any
participant could forge another participant's audio or video. Keys go only to
the members the voice room shows (the status line names who holds them and
warns when another member's view of the channel differs). Encrypted voice is
unavailable while you are invisible (invisible sessions are not in the other
members' roster). An encrypted voice channel holds at most 64 participants;
a join or move beyond that is refused ("this encrypted voice channel is full").
Like the channel member limit, the count includes invisible members, so a full
channel can hint that an invisible member is present. A second live session of
the same device counts as its own participant.

**Native media peer (`native-media-peer-v1`).** Servers advertising this
capability accept a second, publish-only WebRTC peer per session for native
desktop screen capture. It uses the same `webrtc_offer`/`webrtc_answer`/
`ice_candidate` messages with `"peer": "native"` (no `peer` = the existing
browser peer, unchanged). It may carry only declared `screen` and
`screenaudio` tracks, needs the screen-share permission and, on encrypted
servers, the same `media_e2ee` declaration; its media is treated exactly as
the session's own screen share (same slots, publications, viewers and checks)
and keyframe requests go back to it. Its `screenaudio` track is Opus with the
same frame encryption as browser share audio (one clear TOC byte) and RTP
timestamps on the video's capture clock, so receivers can synchronize them. The newest declaration of a slot on
either peer takes the slot over. It closes with the browser peer, on a channel
leave or move, when screen sharing is revoked, and on an offer with
`"peer": "native"` and an empty `sdp`.

**What stays off while channel media is encrypted, and why.**
* *Whisper* stays unavailable. A whisper would need its own key scope for an
  authorized recipient set that is not the channel, verified like channel keys;
  until that scope is built and proven, whisper is refused rather than sent
  under the channel key or in plaintext.
* *Stream previews (thumbnails)* are made locally on each device that watches
  a stream; nothing is uploaded, so the server never holds a picture.
* *Video codecs* are VP8 and H.264 Baseline (Opus for audio).
  H.264 keeps its slice headers in the clear so the SFU can packetize and
  admit keyframes; HEVC, VP9 and AV1 are not offered.
* *The connection benchmark* stays declined: it would send unencrypted test
  media through the SFU.
* *Key controls already handed to the secure-messaging transport* are not
  cancelled when a recipient is removed. Once the server accepted a control it
  owns the delivery, so a retraction could never be enforced against the
  server, and an honest server stops routing the channel's media to a removed
  member anyway. Exposure is bounded instead. When a sender's roster drops a
  device (leave, kick, move or device revocation), the sender encrypts only
  under an epoch that device never received no later than 2.2 seconds
  (200 ms to coalesce roster changes plus a 2-second activation deadline) after
  the roster update reached it. This holds however long the server delays key
  deliveries, while other rekeys (joins, publication changes, the five-minute
  renewal) are running, under repeated removals or a stream of other roster
  changes, and if the wall clock is changed (the deadline is a timer started
  at the removal); a removed device never receives an epoch created after its
  removal. If new keys cannot be set up in time (for example, the encryption
  worker keeps failing), the sender's audio and video are paused at the
  deadline instead of continuing under the old keys, and the voice status
  says so until new keys are ready. The bound starts when the
  roster update arrives: the server decides when it tells clients that
  someone left. Remaining members whose new key is still in transit get it
  when it arrives and cannot hear the sender until then (the voice status
  says so). A late control is refused by the recipient after its
  two-minute expiry, and an older epoch can never be reinstalled.

Receivers get their encryption transform before the answer that adds them is
sent, so the SFU can never route a frame to a receiver without one; a receiver
that cannot be protected aborts the negotiation. Video receivers on the older
encoded-streams path ask the SFU for a keyframe after their first decrypted
frame. Voice and video tiles show the account whose verified device delivered
the keys for that participant.

<a id="e2ee-upgrade"></a>

**Upgrading to end-to-end encryption.**

- **Upgrading from 0.7.50 or older imports the message store.** The first
  connection converts the protected message store in `noxa/ratchet` and keeps
  the original beside it as `*.db.go-backup`. The backup still contains old
  messages, including ones cleared later; delete it once your messages are
  there. Do not put it back: an old store could repeat message keys, so noXa
  refuses it. Older clients cannot open the converted store.
- **Update the server and the clients together.** A sign-in with an identity
  key signs the server's challenge together with the identity of the server
  the client itself sees: the desktop names the control-channel certificate
  of its own pinned TLS connection, the mobile web app the origin of the page
  it was loaded from. The server accepts only a proof that names itself (its
  certificate, or the `Origin` of that WebSocket handshake), so a proof made
  for one server signs nobody in at another. There is no compatibility mode:
  - A desktop without this proof gets no challenge and is refused with
    "client version rejected … update noXa to connect", which its sign-in
    screen turns into an **Update now** button; the updater needs no
    session. This also applies to its password sign-in, which asks for a
    challenge to prove its key. Tools that send only a password, and guests
    without an identity key, are not affected.
  - Updated desktops and web apps refuse a server that does not offer the
    bound challenge with "this server needs an update" and do not fall back.
  - The web app is served by the server and updates with it; reload it once
    after the server update.
  - **A server with `tls_enabled: false` has no certificate to name**, so
    desktops cannot sign in to it with an identity key (which includes
    desktop guests); they can still sign in with an account password. The
    web app is unaffected. The same holds when a proxy terminates TLS for
    the control port: the desktop then sees the proxy's certificate, not the
    server's. A reverse proxy in front of the web listener must pass the
    `Origin` header through unchanged.
- **Private calls need current apps on both ends.** Call media is end-to-end
  encrypted; a call between an updated and an older app ends with "needs to
  update noXa" instead of carrying unencrypted media. No server change is
  needed for this.
- **Secure messaging and encrypted channel voice are always on.** There is no
  setting to turn them off. They need the server's database (the signed device
  directory and admission live there) and control-channel TLS (keys are bound
  to the server's certificate fingerprint). A server without either refuses
  direct and group messages and channel voice with an explicit message, and
  logs a startup warning. **A server with `tls_enabled: false` cannot offer
  channel voice at all.**
- **Server recording cannot be started** while channel media is encrypted;
  an existing recording can still be stopped and keeps its files and
  retention. Whisper, uploaded stream previews, HEVC publication and the
  connection benchmark are unavailable (see above).
- Plan certificate rotations as a secure-messaging change too (see
  [Certificate trust and rotation](configuration.md#certificate-rotation)).

**What is not end-to-end encrypted (yet).** Channel and global chat, threads
and forum bodies use server-managed scope keys: the server can decrypt them
(it moderates at send time and stores history sealed).

**Private calls.** Direct and group calls outside channels are end-to-end
encrypted with the same frame cipher as channel media (pinned LiveKit
FrameCryptor, AES-GCM, VP8/H.264 video and Opus audio). Each participant
device creates its own key epochs for the call and sends them as
authenticated Olm controls to the devices that answered for the other
accepted participants, and only to them: someone who leaves never receives a
later epoch and someone who joins never an earlier one. The TURN relay and
the server forward only ciphertext; the desktop additionally refuses to send a
call key to any device the server's call state does not show as an accepted
participant. Both apps must be current: a participant whose app does not
announce call encryption ends the call with an "update required" message
instead of falling back to unencrypted media. The call panel shows
"End-to-end encrypted" once keys are exchanged; in one-to-one calls it links
to the contact's safety number.

**Endpoint limits.** Encryption protects messages in transit and on the
server, not on a compromised device. Readable history is stored on each device
(desktop: in a protected local store tied to the identity, destroyed when the
identity is deleted; mobile web app: in IndexedDB under a non-extractable
WebCrypto key, deleted on sign-out). Deleting a conversation's history on a
device also erases its message text from that device's store (when connected,
otherwise at the next connect; an own message still waiting for its delivery
receipt is erased once that arrives). Other devices and the contact keep
their copies. Chat exports are plain text unless you
choose a passphrase; anything you copy, export or screenshot leaves this
protection.

### Direct-message identity verification

Updated desktop clients require a signed encryption identity for direct messages,
private-group recipients and private-call device keys. The Ed25519 signature binds
an account's canonical UID to its X25519 key; signatures travel with directory
responses, live/offline DM bindings and call snapshots. The server checks signed
publication against the identity used by that authenticated session. Channel keys
continue to use the raw X25519 handshake key for server-readable channel chat.

The desktop stores the first verified signing fingerprint per local identity,
server destination and contact. This is trust on first use: compare safety numbers
through another trusted channel when establishing an important contact. A later
signing-identity change blocks the contact, including after restarting the client.
The phone offers an explicit dialog with the new safety number; Cancel keeps the
block. Rotating an encryption key under the same signing identity does
not reset trust. A damaged or unwritable trust store fails closed. Retired identities
cannot silently replace a confirmed identity through delayed message delivery.

If you use two computers with one account, copy your identity to the second one
(export the encrypted backup, then restore it there). With a separate identity on
each, contacts are asked about a changed key every time you switch.

Older peers publishing only unsigned encryption keys must update before an updated
client can exchange private messages or calls with them. Unverifiable historical
DM bindings are shown as unavailable rather than marked verified. This change does
not add forward secrecy: current message bodies still use static X25519 and
XSalsa20-Poly1305. Channel passwords restrict voice entry; chat and files use the
channel's Permissions policy.


#### Confirming your own devices

Every device shows a block **Number of this device** above its list of devices
(web app: **You**, desktop: **Settings → Devices & E2EE Trust**). Before you confirm
a phone, browser or desktop of your account, compare all twelve groups in the
question with that block on the other device. Look only at the block: names and
everything else in the list come from the server. The number covers the device's
full signing key, the same on the desktop and in the web app, and
every device computes it from its own key. If the server lists that device with
another key, the device warns and confirms nothing. Exactly the key whose number
was shown is signed; when the list changed in the meantime, nothing is.

Always reload or update noXa on the other device first. Older web apps show a text
for themselves that the server sends, so it can be anything, also a number of the
new form. Without a block **Number of this device**, confirm nothing.

Devices you confirmed earlier stay confirmed. Compare each once with **Compare
number**, which only a device that is confirmed itself offers, and revoke every
device that you do not know or whose number differs. A difference proves a problem.
Equal numbers prove that this device is the right one, not that no other device was
ever signed for your account: the server decides which devices each side sees.

If the server lists another key for a confirmed device than the one your account
signed, the row says so and shows the number of the signed key. Compare it: if it
is the same, the device is fine and the server is wrong; if not, revoke the device.
Revoking names that signed key. If the server does not confirm it, this device
still stops sending to it, but your contacts and your other devices may not, and
noXa tells you. All computers of an account share the account's key, so a single
one can be signed out but not cut off: after a theft, use a new identity.

noXa remembers every device it confirmed or saw confirmed. When the server stops
listing one, or lists it with another key, a warning stays in the list until you
revoke the device or one of your devices signed its removal. After half a year
without use the server removes a device without such a signature, so that warning
can also be harmless: revoke the device to finish it.

When a contact adds a device, or one of their devices returns with another key, the
private chat with them says so until you dismiss it.

#### Safety codes (QR)

Next to the safety number, the desktop's encryption details and the phone's
**Safety number** sheet show a QR code. **Scan their code** on the phone opens the
camera to read the contact's code; the desktop only shows its code. The code holds `noxa-sn:v1:<scheme>:<shown by>:<shown to>:<digest>`
and nothing secret. A scan verifies the contact only when the code was shown by
that contact, for you, and its SHA-256 digest equals yours; a different digest
is reported as a mismatch and never saved, and a code for another conversation
keeps the scanner open. Frames are decoded on the device (BarcodeDetector where
available, otherwise the bundled jsQR); the camera opens only from the button,
without audio, and stops when the scanner closes. Comparing the numbers aloud
stays available, also when the camera is unavailable or denied.

Every app shows the same number and the same kind of code: scheme `k`, a SHA-256
digest over both account IDs and both accounts' full signing keys. The number is
twelve groups of five digits cut from that digest, so a desktop and a phone can
be compared aloud, or by scanning with the phone. It is shown only when that signing key signed
the encryption key in use; otherwise there is no number.

Older versions show something else, so both sides need the newest one. The older
desktop number and its code `o` covered only the X25519 encryption keys, not who
signed them; the older phone code `f` covered 64 bits of each signing key. Neither
is accepted any more: scanning one asks for an update. On the desktop, contacts
compared with the old number count as not compared and the dialog asks to compare
again; pinned keys stay. On the phone an earlier verification stays, because it
is bound to the full pinned signing key.
Bundled libraries: jsQR 1.4.0 (Apache-2.0) and, on the phone, qrcode-generator
1.4.4 (MIT); their notices ship in `frontend-licenses.txt`.
