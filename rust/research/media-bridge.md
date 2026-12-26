# Media bridge contract (browser E2EE scenario)

This document describes the HTTP "bridge" that the Go test
`TestBrowserE2EEChannelMediaThroughSFU` puts in front of the Go media relay.
A Rust relay that serves the same bridge can be judged by the unchanged script
`internal/webrtc/testdata/browser_e2ee.mjs`.

Short names used below:

- **T** = `internal/webrtc/voice_browser_e2ee_test.go`
- **S** = `internal/webrtc/testdata/browser_e2ee.mjs`
- Other paths are relative to the repository root.

Everything here was read from the code. Nothing was run. Where the Go
behaviour comes from the Pion library and is not visible in this repository,
the text says so and the point is repeated in "Open questions".

## 0. The picture in one page

- The script starts a Vite dev server for `client/frontend` and headless
  Chromium pages (S:37-44). Each page is one client. Client ids are single
  letters: `X`, `A`..`G`.
- Each page talks to the bridge through a same-origin proxy: page path
  `/bridge/<x>` is forwarded to `<bridge URL>/<x>` (S:40, S:49).
- The script itself (Node) also calls the bridge directly (S:35).
- There are two kinds of pages. "desktop" pages run
  `client/frontend/src/channel-media.js` and `video-negotiation.js`
  (S:112-237). "pwa" pages run `mobile/src/core/voice.js` (S:239-292).
- Media is end-to-end encrypted in the browser. The relay never has keys. It
  forwards encrypted frames and relays key messages (`/control`) as opaque
  JSON.
- Identity per client `ID`: principal `u-<ID>`, device `dev-<ID>` (S:125,
  S:261).
- Channel 1 is the normal channel. Channel 2 is the echo channel: a member
  receives only its own media (T:127-128, T:220).
- A "recorder tap" listens to channel 1 inside the relay (T:221).

## 1. Common HTTP rules

- Every response carries `Access-Control-Allow-Origin: *` and
  `Access-Control-Allow-Headers: content-type` (T:394-395).
- `OPTIONS` on any path returns 200 with an empty body (T:396-398).
- The request body is parsed as JSON **only for POST** (T:409-411). Parse
  errors are ignored: missing or bad fields are zero values.
- POST bodies arrive **without** a JSON content type. Both callers send a
  string body with `fetch` and set no header (S:35, S:53). Do not require
  `Content-Type: application/json`.
- The handler does not check the method for any path. In practice the script
  uses GET for `/events`, `/tap`, `/controls`, `/keyframes` and POST for the
  rest.
- Success replies are JSON with `Content-Type: application/json` (T:412).
- Error replies are **plain text** (Go `http.Error`): status 400 or 409, body
  is the error message plus a newline.
- Unknown path: 404 (T:718-719).

How callers treat replies. This matters a lot:

- **Node side** (`api()`, S:35): it never checks the status. It always parses
  the body as JSON. A plain-text error reply makes it throw, and the scenario
  fails. The only tolerated failure is the `/watch` at S:518 (it has
  `.catch`).
- **Page side** (`window.post`, S:53): a non-2xx status throws
  `Error("<path>: <body text>")`.
  - `/candidate` posts are not awaited and not caught (S:144, S:251). A
    non-2xx reply becomes an unhandled promise rejection. The script collects
    page errors (S:302) and fails on any (S:370, S:609). So `/candidate` must
    answer 200 for every candidate a browser can produce, including mDNS
    `.local` candidates and stale ones. (Whether Playwright reports an
    unhandled rejection as `pageerror` was not tested here; treat it as "yes".)
  - The PWA `/answer` post is also not caught (S:250). Same rule.
  - The error text of `/offer` is load-bearing. See 4.3.

### Request body fields

All endpoints share one body shape (T:399-408). Field names are matched
without regard to case (Go `encoding/json`), but the script always sends
exactly these names.

| Field | JSON type | Used by |
|---|---|---|
| `ID` | string | almost all |
| `Principal` | string | `/register` |
| `Device` | string | `/register` |
| `SDP` | string | `/offer`, `/answer` |
| `Candidate` | string | `/candidate` |
| `Mid` | string | `/candidate` |
| `Index` | number, 0..65535 | `/candidate` |
| `PeerGeneration` | number, unsigned 64 bit | `/offer`, `/candidate`, `/close`, `/leave` |
| `Slots` | array of `{ "track_id": string, "slot": string }` | `/offer` |
| `Channel` | number, signed 64 bit | `/join` |
| `Hide` | string | `/hide` |
| `Active` | boolean | `/loss`, `/reorder`, `/publish` |
| `Publisher` | string | `/keyframe`, `/watch` |
| `Slot` | string | `/keyframe`, `/publish`, `/watch` |
| `Generation` | **string** holding a decimal number | `/publish` (stop only) |
| `To` | string | `/control` |
| `Body` | any JSON value (an object in practice) | `/control` |

`PeerGeneration` is added by the page helper to `/offer`, `/candidate`,
`/close` and `/leave` (S:53). The Node side never sends it, so there it is 0.

## 2. State the bridge keeps

Per registered client (T:137-148):

- `id`, `principal`, `device`. Set once by `/register`.
- `generation` (number, starts at 0) and `active` (bool). See `/begin`.
- `pendingICE`: candidates that arrived before the first offer.
- `events`: the queue read by `/events`.
- `hidden`: set of member ids this client's roster must omit.
- One lock per client. `/begin`, `/offer`, `/candidate`, `/close` (and the
  close inside `/leave`) run one at a time for the same client (T:138-140).

Global (T:150-170):

- `inChannel`: client id -> channel id. This is what rosters are built from.
- `controls`: log of relayed key messages.
- `watchRevision`: counter per `viewer|publisher|slot`.
- `answers`: every SDP answer returned by `/offer`.
- Counters: candidates in and out per client, reordered datagrams, keyframe
  requests served and refused, tap counters.

Note the two layers. `inChannel` (roster) and the relay's own channel
membership (routing) are changed by different calls. `/begin` and `/close`
change routing but not the roster. `/join` and `/leave` change both.

## 3. The event stream: `GET /events?id=<ID>`

- Unknown id: reply `[]` at once (T:701-704).
- Otherwise wait until one of: an event was queued for this client, one
  second passed, or the request was cancelled (T:705-709).
- Then reply with **all** queued events as a JSON array and empty the queue
  (T:710-717). An empty queue gives `[]`, never `null`.
- Events for one client keep the order in which they were queued. There is
  no order between different clients.
- The wake-up signal can be left over from an earlier event. Then a poll
  returns `[]` early. That is harmless.
- Events are only queued for registered clients (T:262-268). Events for a
  client with no poll running stay queued without limit.
- The page polls in an endless loop and handles events one by one. It waits
  for each handler before the next poll (S:109). A desktop page finishes
  answering a server offer (including its `/answer` POST) before it polls
  again (S:127).

Event types. Every event is an object with a `type` field.

### `offer`
`{ "type": "offer", "sdp": "<SDP>" }` (T:215-218)

- A server-initiated SDP offer for this client's existing peer connection.
- Queued when the relay's set of output tracks for this client changed after
  its first answer. See 5.3 for the triggers and timing.
- The client answers with `POST /answer`.
- The same offer text may be queued again if it is not answered (5.3).

### `candidate`
`{ "type": "candidate", "candidate": "<candidate line>", "mid": "<mid>", "index": <number> }` (T:584)

- One local ICE candidate of the relay for this client's peer connection.
- Queued from the moment the first `/offer` of a peer is answered, for every
  candidate gathered, until that peer closes (T:579-585, `voice.go`:711-745).
- `mid` may be an empty string and `index` may be 0 when unknown
  (`voice.go`:731-739).
- Desktop pages apply it only when a remote description exists; otherwise
  they drop it (S:129). PWA pages buffer it until then
  (`mobile/src/core/voice.js`:848-860).

### `roster`
`{ "type": "roster", "clients": [ { "client_id", "unique_id", "media_device", "channel_id" } ] }` (T:277-297)

- `client_id` = member id, `unique_id` = its principal, `media_device` = its
  device, `channel_id` = number.
- Sent to **every registered client** after each `/join`, `/leave` and
  `/hide`. One event per client per call.
- A client's list holds the members whose channel equals the client's own
  channel, **including the client itself**, minus the ids in the client's
  `hidden` set (T:284-289).
- A client that is in no channel gets an empty list. Go encodes this empty
  list as `"clients": null`, not `[]` (T:283). Pages accept both
  (S:130, S:274), so `[]` or `null` are fine. `null` is what Go sends.
- Order inside the list is not defined.

### `control`
`{ "type": "control", "sender": "<principal>", "senderDevice": "<device>", "body": <JSON> }` (T:677)

- A key message relayed by `/control`. `sender` and `senderDevice` are taken
  from the **registered** identity of the caller, not from the body.
- Queued only for the one client whose device equals `To`.

## 4. Endpoints

### 4.1 `POST /register`
Body: `ID`, `Principal`, `Device`.

- Creates the client record if the id is new. A second call with the same id
  changes nothing (T:414-419).
- Reply 200 `{ "ok": true }`.
- No events.

### 4.2 `POST /begin`
Body: `ID`.

- 400 `unregistered peer` if the id is unknown (T:425-428).
- Otherwise, under the client lock (T:429-435):
  1. Close the client's media peer if any. In Go this also removes the client
     from the relay's channel routing and drops its publications and watches
     (`voice.go`:838-846, `router_peers.go`:241-243). The roster is not
     touched.
  2. Drop pending early candidates.
  3. `generation += 1`, `active = true`.
- Reply 200 `{ "generation": <number> }`. The first call returns 1.
- The page stores this number and sends it as `PeerGeneration` (S:139, S:278).
- Other members may get an `offer` event because this client's tracks went
  away.

### 4.3 `POST /offer`
Body: `ID`, `SDP`, `Slots`, `PeerGeneration`.

Steps (T:560-601):

1. 400 `unregistered peer` if the id is unknown.
2. 409 `stale peer` if the client is not `active` or `PeerGeneration` differs
   from the client's generation.
3. Record the slot declaration: map `track_id -> slot` from `Slots`. It
   **replaces** the previous declaration of this client. A missing `Slots`
   clears it. See 5.2.
4. Apply the offer and build the answer.
   - First offer after `/begin` (no peer yet): create the peer connection,
     attach it, create output tracks for every current channel member, answer.
   - Later offers with the same DTLS fingerprint: renegotiate on the same
     transport (`voice.go`:633-663).
   - Offer with a different DTLS fingerprint: replace the peer, keep channel
     membership (`voice.go`:666-715). The script never does this, because
     every new peer is preceded by `/begin`.
   - Any error: 409 with the error text.
5. Feed the pending early candidates into the new peer, then clear the list
   (T:590-596).
6. Remember the answer text (for the Go check in 7.3).
7. Reply 200 `{ "sdp": "<answer SDP>" }`.

Glare rule. If the relay has sent an offer that is not answered yet, a client
offer must be refused with 409 and a body that contains the exact words
**`webrtc negotiation collision`** (`voice.go`:31, `peer.go`:277-279). Both
clients retry only when they see this text:
`client/frontend/src/video-negotiation.js`:192 looks for
`webrtc negotiation collision`; `mobile/src/core/voice.js`:813 looks for
`collision`. They then answer the pending server offer and offer again.

Events: `candidate` events for this client start after the first answer.
Other members get `offer` events when this client's declaration adds a new
slot (5.2). This client gets a follow-up `offer` when the answer could not
carry all its output tracks (5.3).

### 4.4 `POST /answer`
Body: `ID`, `SDP`.

- Applies the client's answer to the outstanding server offer (T:602-607).
- There is **no** generation check and no registration check.
- Reply 200 `{ "ok": true }`.
- Error: 409 with text. Cases: no peer for this id
  (`webrtc: no peer connection for client`), or the answer cannot be applied.
- After a good answer the relay may send the next pending offer
  (`voice.go`:800-818).
- If the answer cannot be applied, Go sends the same offer again soon
  (`voice.go`:792-798).

### 4.5 `POST /candidate`
Body: `ID`, `Candidate`, `Mid`, `Index`, `PeerGeneration`.

Steps (T:608-630):

1. Count the candidate for this id (`cand_in` in `/tap`). This happens even
   for unknown ids.
2. 400 `unregistered peer` if the id is unknown.
3. If the client is not `active` or the generation differs: reply **200**
   `{ "ok": false, "code": "stale_peer" }`. Do nothing else.
4. If the peer connection exists: add the candidate (trickle ICE).
5. If no peer connection exists yet: keep the candidate in `pendingICE`. It
   is applied by the next `/offer` (step 5 there).
6. Reply 200 `{ "ok": true }`.
7. 409 with text for other errors. In Go these are: more than 64 distinct
   candidates for one peer (`peer.go`:144, 238-255) or a full internal queue
   (`peer.go`:428-435). A browser does not reach these.

Notes:

- `Mid` may be `""`. Then only `Index` identifies the media section
  (`voice.go`:827-831).
- An empty `Candidate` string (end of candidates) is accepted
  (`peer.go`:422).
- A candidate that cannot be parsed or resolved must still get 200. Go adds
  candidates in the background and only logs failures (`peer.go`:606-623).
- The test `TestE2EEHarnessRetainsEarlyICE` (T:318-391) fixes the rules:
  early candidates are kept; candidates of an old generation are refused;
  after `/close` nothing is kept; `/close` with an old generation does not
  close the new peer.

### 4.6 `POST /close`
Body: `ID`, `PeerGeneration`.

- If the client exists and `PeerGeneration` equals its generation: close the
  media peer (same effect as step 1 of `/begin`), drop pending candidates,
  set `active = false` (T:299-314).
- Otherwise do nothing.
- Always reply 200 `{ "ok": true }`, also for unknown ids (T:466-468).
- No roster event. Other members may get `offer` events because tracks went
  away.

### 4.7 `POST /join`
Body: `ID`, `Channel` (0 or absent means channel 1).

- Set `inChannel[ID] = channel` and join the relay channel. A client is in
  one channel only; joining another one leaves the first (T:436-446,
  `router.go`:474-481).
- No check that the id is registered or has a peer.
- Queue a `roster` event for every registered client.
- Reply 200 `{ "ok": true }`.
- Routing effect: for each other member, output tracks are created in both
  directions, but only towards members that already have a peer connection
  (`router_slots.go`:197-202). Those members get an `offer` event. The
  joiner's own tracks are created when its first `/offer` arrives
  (`voice.go`:685-688).
- In channel 2 (echo) the member gets output tracks for **itself**
  (`router.go`:508-514).
- Desktop pages call `/join` after creating the peer connection and before
  the first offer (S:139-148). PWA pages call it before the peer connection
  exists (`mobile/src/core/voice.js`:238, S:254). Both orders must work.

### 4.8 `POST /leave`
Body: `ID`, `PeerGeneration`.

- Remove `inChannel[ID]`, leave the relay channel, then do the same as
  `/close` with the given `PeerGeneration` (T:447-455).
- Queue a `roster` event for every registered client.
- Reply 200 `{ "ok": true }`. Works for ids that never joined (S:377).
- The script calls `/leave` from Node without `PeerGeneration` (S:377, S:460,
  S:477). So the value is 0 and the close part does nothing for a client that
  ever called `/begin`. The page has already called `/close` itself (S:225,
  S:284).
- Other members get an `offer` event that takes the leaver's tracks away.

### 4.9 `POST /hide`
Body: `ID` (the viewer), `Hide` (a member id).

- Add `Hide` to the viewer's `hidden` set. It is never removed again
  (T:456-465).
- Queue a `roster` event for every registered client.
- Reply 200 `{ "ok": true }`.
- **Routing does not change.** The hidden member keeps receiving the
  viewer's media and keeps being received.

### 4.10 `POST /publish`
Body: `ID`, `Slot`, `Active`, `Generation`.

Announces or ends a video publication (T:631-643, `video_watch.go`:70-182).

- `Slot` must be `cam` or `screen`. Anything else: 409.
- Start (`Active` true): the client must be in a channel, and must have no
  current publication for this slot. A new generation number is made and
  stored. Reply 200 `{ "generation": <number> }`. The number is not 0 and is
  never reused.
- A second start for a slot that is already published: 409
  (`video_watch.go`:101-145 with generation 0).
- Stop (`Active` false): `Generation` (a string) must parse to the current
  generation of that slot. Then the publication is removed and the reply is
  200 `{ "generation": <same number> }`. Otherwise 409.
- Error text: `video publication is no longer available`.
- Publications of a client are removed when its peer closes or it leaves the
  channel (`video_watch.go`:339-355).
- The bridge passes a codec list with every call: `["vp8"]`, or
  `["vp8","h264"]` in the H264 test (T:70-72, T:638). See 5.5.
- No events.
- The PWA page maps **every** stream control that is not `keyframe` to
  `/publish` (S:257). Such a call has no valid slot, so Go answers 409. See
  open question 8.

### 4.11 `POST /watch`
Body: `ID` (viewer), `Publisher`, `Slot`.

Marks "viewer wants this publisher's video slot" (T:644-661,
`video_watch.go`:193-240).

- The bridge looks up the current generation of the publication as seen by
  the viewer. It bumps a revision counter for `viewer|publisher|slot`.
- Conditions for success: `Slot` is `cam` or `screen`; the publication
  exists; viewer and publisher are in the same channel (not the echo
  channel).
- Reply 200 `{ "started": true, "generation": <number> }`. With this bridge
  `started` is always true on success, because the revision grows with each
  call.
- Failure: 409 `video watch request is stale or unavailable`. Remember that
  the Node side cannot read this reply, so a failed `/watch` fails the
  scenario (except at S:518).
- Effect: video of that slot is now forwarded to the viewer. See 5.6.
- Watches of a client are dropped when its peer closes or it leaves the
  channel.
- No events by itself. In the H264 test it can change the viewer's output
  track codec, which causes an `offer` event (5.5).

### 4.12 `POST /keyframe`
Body: `ID` (viewer), `Publisher`, `Slot`.

A viewer asks for a keyframe through signaling (T:485-496,
`router_keyframe.go`:148-173).

- If `ID != Publisher`: `ok` is true when the viewer has an output track for
  that publisher and slot. The relay then treats it like an RTCP PLI from
  that viewer (5.7). It only reaches the publisher when the viewer has an
  active watch.
- If `ID == Publisher`: `ok` is true when the client is in a channel, has
  published that slot, and video is arriving for it. The relay asks the
  publisher for a keyframe.
- Otherwise `ok` is false and nothing happens.
- Count the call as "served" (`ok` true) or "refused".
- Reply 200 `{ "ok": <bool> }`.

### 4.13 `GET /keyframes`
Reply 200 `{ "served": <number>, "refused": <number> }` (T:497-500).

### 4.14 `POST /control`
Body: `ID` (sender), `To` (target device), `Body`.

Relays one key message (T:662-686).

- Find the registered client whose `device` equals `To`.
- If the sender is registered: append
  `{ "from": <sender device>, "to": <To>, "epoch": <Body.epoch> }` to the
  control log. This happens even when the target is not found.
- If the sender is not registered or no target was found: reply 200
  `{ "ok": false, "code": "device_unavailable" }`.
- Otherwise queue a `control` event for the target and reply 200
  `{ "ok": true, "state": "accepted" }`.
- `Body` must be passed on unchanged as JSON. Its fields are `kind`, `scope`,
  `epoch`, `expires_at`, `data` on desktop (S:118). The relay does not need
  to understand them, except `epoch` for the log.

### 4.15 `GET /controls`
Reply 200 with the control log: a JSON array of
`{ "from", "to", "epoch" }` in the order of the calls (T:687-691).

- Go replies `null` when the log is empty. The script calls `.filter` on the
  reply (S:355, S:423, S:445, S:509). In the script's order the log is never
  empty at that point. A new relay should return `[]` for an empty log.

### 4.16 `GET /tap`
Reply 200 (T:692-695):

```json
{ "cand_in": { "<id>": n }, "cand_out": { "<id>": n },
  "audio": n, "audio_encrypted": n, "video": n, "video_encrypted": n }
```

The script only prints it (S:28, S:608). The Go test checks the same
counters itself after the script ends (7.3).

### 4.17 `POST /loss`, `POST /reorder`
See section 6.

## 5. WebRTC and SDP requirements

### 5.1 Transport

- The Go relay uses **one UDP socket** for all clients, IPv4 only. It binds
  `127.0.0.1:<random port>` and announces `127.0.0.1` as a host candidate
  (T:176, `engine.go`:172-198). With `NOXA_E2EE_TEST_HOST=<ip>` it binds that
  address instead and accepts remote ICE addresses only from `<ip>/32`
  (T:177-197).
- No STUN or TURN server on either side (T:202; pages get no ICE servers:
  S:142, S:246-247).
- The browser always makes the first offer, so the browser is the ICE
  controlling side. Go/Pion is a full ICE agent. The test logs whether the
  answer contains `ice-lite` (T:597) but does not require either.
- Browser candidates can be mDNS names (`<uuid>.local`), because the script
  grants no permissions (S:297-298). The Go relay has mDNS switched off
  (`engine.go`:137). So the relay must become connected through the
  browser's own connectivity checks arriving from addresses it was never
  told (peer-reflexive candidates). It must answer STUN checks from loopback.
- Trickle ICE in both directions:
  - browser -> relay: `/candidate`, possibly **before** the first `/offer`
    reaches the relay (HTTP requests race; T:138-139). Keep them (4.5).
  - relay -> browser: `candidate` events (section 3). Putting candidates
    into the answer SDP as well is allowed by the clients.
- One DTLS certificate (ECDSA P-256) for the whole process
  (`engine.go`:232-252). Clients do not pin it.
- All media of one client shares one transport. A later client offer with
  the same DTLS fingerprint must keep the transport (`voice.go`:622-663).

### 5.2 Track identity: slots and MSID

Slots are `mic`, `cam`, `screen`, `screenaudio` (`router.go`:94-107). `mic`
and `screenaudio` are audio. `cam` and `screen` are video.

Inbound (client -> relay):

- The client's offer has one sending m-section per track, with
  `a=msid:<stream id> <track id>`.
- `Slots` in `/offer` maps that **track id** to a slot. Desktop builds the
  list in `client/frontend/src/video-negotiation.js`:16-36. PWA builds it in
  `mobile/src/core/voice.js`:663-674.
- The list is complete on every offer and replaces the old one
  (`router_slots.go`:258-265).
- An undeclared track goes to `mic` (audio) or `cam` (video)
  (`router_slots.go`:386-397, 625-635). Unknown slot names are ignored
  (`router_slots.go`:296-306).
- One slot has one live source. A newly declared track takes the slot over
  when the old track is no longer in the declaration
  (`router_slots.go`:434-449). The script needs this at S:203-216: the page
  stops the old microphone, sets its transceiver to `recvonly`, adds a new
  audio transceiver, and offers again with only the new track declared as
  `mic`.

Outbound (relay -> client):

- For each pair (subscriber, publisher) in the same channel the relay keeps
  one output track per slot: always `mic` and `cam`, plus `screen` and
  `screenaudio` once the publisher declared them (`router_slots.go`:44-58,
  197-228). An extra slot stays until the pair ends
  (`router_slots.go`:344-345).
- So a member gets an audio and a video m-section for every other member,
  even when that member has no camera.
- MSID of an output (`router_slots.go`:17-39):

  | Slot | stream id | track id |
  |---|---|---|
  | `mic` | `noxa-<publisher>` | `<publisher>` |
  | other | `noxa-<publisher>\|<slot>` | `<publisher>\|<slot>` |

- **The clients bind receivers by MID using only the SDP text.** After each
  remote description they read every m-section: `a=mid:`, and the second
  word of `a=msid:`. A section with port 0, or with a line that is exactly
  `a=inactive` or `a=recvonly`, counts as unbound
  (`client/frontend/src/media-session.js`:62-79 and 205-218,
  `client/frontend/src/media-track-id.js`:25-44).
- A track id without `|` means slot `mic`. The script's names such as
  `A|mic`, `A|cam`, `A|screen`, `A|screenaudio` are these bindings
  (`media-session.js`:52-59).
- Therefore every active output needs a media-level `a=msid:` line, a
  direction with a send part (`sendrecv` or `sendonly`), and a non-zero
  port. A removed output must show `a=inactive` or `a=recvonly` (or port 0)
  on its old m-section.
- A receiver that is bound to the wrong publisher drops all frames. Wrong
  MSID text means no decrypted frames.

### 5.3 Renegotiation

Client offers (`POST /offer`), in the script:

- first offer after `join` with one `sendrecv` audio transceiver (S:146,
  `mobile/src/core/voice.js`:367);
- after adding a camera track, `sendonly` (S:153-154,
  `mobile/src/core/voice.js`:718-722);
- after adding screen video and screen audio, both `sendonly` (S:161-164);
- after replacing the microphone source (S:203-216).

`replaceTrack`, camera restart and camera flip do not signal at all
(S:170, S:217, S:280).

Server offers (`offer` events). Triggers:

- another member joined, left, or its peer was created or closed
  (`router.go`:474-531, 543-558; `router_peers.go`:17-66, 340-360);
- a publisher declared a new slot (`router_slots.go`:330-362);
- an output track changed codec (`video_codec.go`:131-150);
- an answer to a client offer could not carry all output tracks, because an
  answer only has the m-sections the client offered
  (`voice.go`:648-656, 703-709).

Rules of the Go relay:

- Timing in this harness: 20 ms debounce, at most one offer per 150 ms per
  client (T:206-207).
- No server offer before the client's first offer was answered
  (`voice.go`:335-347).
- One outstanding offer per client. Changes that happen meanwhile are sent
  in the next offer, after the answer (`voice.go`:296-304, 800-818).
- An unanswered offer is sent again with the same SDP after 2 s (T:208).
  The delay doubles up to 30 s. After 5 repeats the relay closes that peer
  but keeps its channel membership (`voice.go`:79-100, 430-446, 496-511).
  In a repeated offer the MSID lines of publishers that are gone are removed
  (`publisher_access.go`:185-238).
- A client that never answers must not block other clients (S:591-605).
- A server offer must carry the **same `ice-ufrag` and `ice-pwd`** as the
  description the client already has. The desktop page silently ignores any
  other offer and sends no answer
  (`client/frontend/src/video-negotiation.js`:55-64, 102-106).
- Header extension ids: a server offer keeps every id/URI pair seen in the
  client's SDP. Extensions the client never offered get free ids counted
  down from 246, never below 16 (`peer_extensions.go`:9-71). The aim: never
  reuse an id the browser already uses for another URI.

MID lifetime (the hard part):

- **Removal.** When a publisher leaves, each viewer gets an offer in which
  that publisher's m-sections stay in place but are unbound (5.2). After the
  viewer's answer the browser reports `currentDirection == "inactive"` for
  them (S:461).
- **Reuse.** The next new output of the same kind for that viewer must be
  placed on such a freed m-section, with the new MSID. The script proves
  that a MID that carried `C|mic` later carries `D|mic` (S:463-472). The Go
  relay reuses a section only after it has applied the viewer's answer to
  the removal offer (comment at S:454-457). The script waits for that answer
  before the next join (S:458-461).
- **Stability.** When a publisher replaces its microphone source (5.2), the
  viewers' MID for `<publisher>|mic` must not change (S:341-347). The relay
  keeps one output SSRC and continues sequence numbers and timestamps across
  the source change (`audio_continuity.go`:9-13).

### 5.4 Codecs and RTP features

With the E2EE policy the Go relay registers only (`engine.go`:399-482,
`media_socket.go`:32):

| Codec | Payload type | Parameters |
|---|---|---|
| Opus | 111 | 48000 Hz, 2 channels, `minptime=10;useinbandfec=1` |
| VP8 | 96 (RTX 97) | 90000 Hz |
| H264 | 102 (RTX 103) | `level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f` |

- No VP9, H265, AV1 in any answer. The Go test fails if an answer contains
  `vp9/`, `h265/` or `av1/` in any letter case (T:119-124).
- Reason: encrypted VP8 and H264 frames keep the clear header bytes the
  relay needs to find keyframes (`engine.go`:86-91).
- H264 is accepted only as baseline `4200xx` with `packetization-mode=1`
  (`h264_profile_admission.go`:31-53). The client offers the same subset
  (`client/frontend/src/video-codecs.js`, function `relayH264`).
- **Codec choice follows the client's offer order.** The answer lists video
  codecs in the order of the offered m-line (`peer_video_bounds.go`:18-20,
  57-78). In the H264 test the page puts H264 first on the screen
  transceiver (S:162). The answer must keep H264 first so that Chromium
  sends H264.
- RTCP feedback for video: `nack` and `nack pli`
  (`engine_video_runtime.go`:128-129). Transport-wide congestion control is
  enabled for audio and video (`engine_video_runtime.go`:95-99, 152).
- RTP header extensions registered by Go: `ssrc-audio-level` for audio
  (`engine.go`:414-420), transport-wide sequence numbers for both kinds
  (`engine_video_runtime.go`:95-99), and Pion's simulcast set
  (`engine_video_runtime.go`:146). None is asserted by the script.
- **Simulcast is not used.** The clients in this repository send one
  encoding without a RID (`peer.go`:146-150). The script asserts one
  encoding and one sending SSRC for the screen (S:357-358). The relay must
  not need simulcast and must not make the browser send more than one layer.
  The Go relay can accept RID layers; that code is not exercised here.

### 5.5 Codec of a viewer's video output

- Each video output starts as VP8 (`video_codec.go`:100-105).
- The relay learns a source's real codec from its RTP stream.
- The output for one viewer changes to H264 only when the source sends
  admitted H264 **and** that viewer's `/watch` listed `h264`
  (`video_codec.go`:106-117). The bridge lists `h264` only in the H264 test
  (T:70-72, T:656).
- The change replaces the output track. The viewer gets an `offer` event
  (`video_codec.go`:131-150).
- A packet is forwarded only to outputs whose codec equals the packet's
  codec (`router_video_forward.go`:73).
- The script checks that viewers decode `video/h264` (S:359).

### 5.6 What is forwarded to whom

- The encrypted frame bytes must arrive intact. The relay never changes
  the payload (`audio_continuity.go`:9-13 for audio; the video path was not
  read to the end). RTP header fields can differ per viewer: SSRC, sequence
  number, timestamp, payload type and header extension ids.
- `mic`: to every other member of the sender's channel. No watch needed. No
  silence suppression (`router_voice_forward.go`:130-154, 190-225). The
  talk and video permission gates are always open here (T:209-210).
- `cam`, `screen`: only to viewers with an active `/watch` on the current
  publication (`video_watch.go`:377-386). Before `/publish` or without
  `/watch` nothing reaches a member.
- `screenaudio`: gated by the viewer's watch on `screen`
  (`video_watch.go`:45-53).
- A new watch must start with a keyframe. The relay sends a PLI to the
  publisher when a watch starts and retries up to 5 times, with waits of 1,
  2, 4 and 8 s (`video_watch_startup.go`:88-105). With E2EE there is no
  keyframe cache: every join and picture loss needs a fresh keyframe from
  the publisher (`router_video_read.go`:124-136).
- Echo channel (2): a member's media goes back to that member only. Nobody
  else and no tap receives it (`router_voice_forward.go`:132-134,
  `echo_scope.go`:60-62, 79-91).
- Members of different channels never get tracks for each other (T:211-213).
- `/hide` does not change any of this.
- The tap (channel 1) gets the `mic` audio of every member and one video
  slot per member: `screen` if that member declared one, else `cam`. It
  needs no watch (`router_voice_forward.go`:46-57,
  `router_video_forward.go`:79-91, `router_video_read.go`:42-51,
  `video_watch.go`:377-379).

### 5.7 RTCP

- **PLI/FIR from a viewer** on a video output: the relay sends a PLI to the
  publisher for the source SSRC, but only while that viewer has an active
  watch (`router_keyframe.go`:115-138, 178-230). At most one PLI per source
  SSRC per second (`router_keyframe.go`:64-67, 273).
- Pages with the script transform API request keyframes this way, from the
  worker (`client/frontend/src/media-e2ee.js`:267). Pages with the
  encoded-streams API cannot, so they call `/keyframe` (S:121, S:256,
  `client/frontend/src/channel-media.js`:76).
- **NACK from a viewer**: answered by the relay from its own send history
  (4096 packets per stream). It is not passed to the publisher
  (`engine_video_runtime.go`:60, 100-108, 124-131).
- **NACK to a publisher**: the relay asks publishers to resend missing video
  packets (`engine_video_runtime.go`:131).
- Receiver reports, sender reports and transport-wide feedback are sent
  (`engine_video_runtime.go`:132-152). The script does not look at them.
- The script has no direct RTCP assertion. It needs keyframes to arrive
  (video must decode within 40 s, S:313-320) and audio to survive loss and
  reordering (section 6).

## 6. Fault injection

Both faults act on the relay's **UDP send path**, below SRTP, for all
clients at once (`media_socket_fault.go`:20-41). "SRTP datagram" means: the
first byte is between 128 and 191 (`voice_chaos_test.go`:294-296). That
covers RTP and RTCP. STUN and DTLS packets are never touched. When both
faults are on, loss is applied first.

### 6.1 `POST /loss` (body: `Active`)

- `Active` true: start dropping. One **global** counter counts SRTP
  datagrams (all clients, all streams), starting at 0 on each activation.
  Every 10th datagram is not sent and the write reports an error
  (T:469-484).
- `Active` false: stop dropping.
- Reply 200 `{ "ok": true }`.
- What the script checks (S:497-502): while loss is on, B must get at least
  50 more decrypted frames of `A|mic` within 40 s. The dropped-frame
  counters are only printed.

### 6.2 `POST /reorder` (body: `Active`)

- `Active` true: start reordering, with fresh per-stream counters. A stream
  is: destination address plus bytes 8..11 of the datagram (the RTP SSRC).
  For each SRTP datagram of a stream (T:501-555):
  1. Add 1 to the stream's counter.
  2. If no datagram of this stream is held and the counter is a multiple of
     7: keep a copy, do not send it now, add 1 to the `reordered` total,
     report success.
  3. Otherwise send the datagram. If one is held for this stream, send the
     held one right after it and forget it.
- `Active` false: stop, and send every datagram that is still held.
- Reply 200 `{ "ok": true, "reordered": <total> }` in both cases. The total
  counts held datagrams since the process started (T:556-559).
- What the script checks (S:513-541):
  - S:520: B sees `A|cam` before the fault (10 frames, decoder advancing).
  - S:523: under reordering B gets 50 more decrypted `A|mic` frames.
  - S:524: and 20 more decrypted `A|cam` frames, with `framesDecoded`
    growing.
  - S:533: `reordered` in the reply to the "off" call must not be 0.
  - S:536: no `A|mic` frame was dropped as `replay`, `replay-old` or
    `replay-full`. `replay` means an exact duplicate of an accepted frame
    (`shared/media-e2ee-core.js`:50-52, 301). So the relay must never send
    an audio frame a second time under a new sequence number, and must not
    delay audio beyond the swap. Go negotiates no NACK and no RTX for Opus
    (`engine_video_runtime.go`:103-104).
  - S:539: no `A|cam` frame was dropped as `replay-old` or `replay-full`.
    Plain `replay` drops are allowed for video: a retransmission may
    deliver the same frame twice.
  - S:540: at least 20 new decrypted `A|cam` frames between the two
    reports.

### 6.3 `/keyframe` and `/keyframes`

Semantics are in 4.12 and 4.13. What the script checks (S:578-585):

- `served` is not 0.
- Page B (encoded-streams API) made at least one request. That count is
  kept in the page; the relay only has to answer the call.
- Pages A, D, E (script API) made none.

So at least one `/keyframe` call must get `ok: true`. B calls it for
`A|cam` or `A|screen` after its first authenticated video frame. B has
output tracks for both, so the Go relay answers true.

### 6.4 `/tap`

Semantics are in 4.16. The script prints the reply in failure reports
(S:28) and at the end (S:608). It asserts nothing about it. The Go test
does (7.3).

### 6.5 `/hide`

Semantics are in 4.9. What the script checks:

- Default mode (S:429-452), after `/hide {ID:"A", Hide:"C"}`:
  - A's roster now has exactly one other member (B). The page reports
    `recipients === 1` and a higher key epoch within 30 s (S:434). This
    needs the `roster` event to reach A with C left out.
  - C still receives A's packets: `bytesReceived` for `A|mic` grows
    (S:446-449). The relay must keep forwarding to C.
  - C decrypts nothing new, and at least 20 frames are dropped for a
    missing key in a 3 s window (S:440-441, S:450). So about 7 or more
    audio packets per second must keep arriving at C.
  - The control log has no entry from `dev-A` to `dev-C` with an epoch at or
    above the removal epoch (S:445, S:450).
  - B still hears A (S:451).
- H264 mode (S:360-367): the same idea with `A|screen`. C's decrypted frame
  count stays equal, C's `bytesReceived` grows, no late control to `dev-C`.

## 7. Assertions the relay influences

"growing" (S:313-320) means: within 40 s the viewer's decrypted-frame
counter for that binding rises by `min` (default 20). With `video: true`
the browser's `framesDecoded` must also rise. `poll` (S:20-34) has a 30 s
default timeout. In the tables, `A\|mic` is written for the binding `A|mic`.

### 7.1 Default scenario

| Lines | Check | What the relay must do |
|---|---|---|
| S:376-377 | X is refused in the page; `/leave` for X returns JSON | serve `/register`, `/events`, `/leave` for a client that never joined |
| S:390 | B: `A\|mic` growing | forward mic audio, correct MSID, `control` and `roster` events |
| S:391 | B: `A\|screenaudio` growing | extra audio slot as its own track |
| S:392-393 | B: `A\|cam`, `A\|screen` growing, min 10, video | watch, keyframe at start |
| S:394-395 | A: `B\|mic`, `B\|cam` growing | same in the other direction |
| S:398 | both pages report state `encrypted` | key relay works |
| S:407, 409, 412 | media continues after `replaceTrack`, camera restart, flip | nothing new; keep forwarding the same SSRC |
| S:421-422 | joiner C: `A\|mic`, `A\|cam` growing | join renegotiation for a third member |
| S:423-424 | all control log entries to `dev-C` have an epoch above A's epoch before the join | exact `/controls` log, rosters on join |
| S:425-426 | B: `C\|mic` growing; its MID is remembered | |
| S:434 | A re-keys and has 1 recipient after `/hide` | roster with the hidden member left out |
| S:446-450 | C gets bytes but no frames; 20+ "no key" drops; no late control | keep forwarding to the hidden member |
| S:451 | B still hears A | |
| S:458-461 | after C left: B posted and settled one more answer; the MID of `C\|mic` is `inactive` in B | removal offer to B, accept B's answer |
| S:468-471 | B: `D\|mic` growing on a MID that carried `C\|mic` | MID reuse (5.3) |
| S:479-480 | A leaves and joins again; B hears A | full close and re-create of a peer |
| S:488-492 | 3 re-keys; B keeps hearing A; at most 25 "no key" drops | steady audio forwarding, prompt `control` events |
| S:499 | 50 frames under loss | 6.1 |
| S:508 | E in channel 2: `E\|mic` growing | echo channel |
| S:509-510 | no control log entry from `dev-E` | E's roster holds only E |
| S:517-540 | reordering | 6.2; also a second `/publish` of `cam` by A after its re-join |
| S:552 | optional long run: at least 100 new `A\|mic` frames every 30 s | stay stable for `NOXA_E2EE_LONG_MINUTES` minutes |
| S:571-577 | no page has a receiver without a transform; at least one answer to a server offer was made | send server offers at all |
| S:583-584 | keyframe requests | 6.3 |
| S:588-589 | B sees A as `u-A`, A sees B as `u-B` and D as `u-D` | `unique_id` in rosters, `sender` in `control` events |
| S:595 | F: `A\|mic` growing | |
| S:600 | B: `G\|mic` growing while F is stuck | a stuck client must not block others |
| S:601 | F received one more `offer` event | offer to F when G joins |
| S:604 | F sent no answer, and logged an error | tolerate a client that never answers |
| S:370, S:609 | no page error at all | no non-2xx on uncaught posts (section 1) |

### 7.2 H264 scenario (`NOXA_E2EE_TEST_CODEC=h264`)

| Lines | Check | What the relay must do |
|---|---|---|
| S:329 | B: `A\|screen` growing, min 30, video | H264 screen path, watch with `h264` |
| S:334 | `A\|mic` on B and `B\|mic` on A growing | |
| S:337-340 | decoded PCM has samples and energy within 10 s | forward the new mic source after the first source restart |
| S:343-347 | after a second restart: same MID, 20+ new frames, more PCM samples and energy | MID stability (5.3) |
| S:353-354 | C joins and watches: `A\|screen` growing on C (30) and still on B (20) | second viewer, same single upload |
| S:355-356 | control log from `dev-A` to `dev-C` is not empty and all epochs are newer | |
| S:357-358 | A's screen sender has 1 encoding and 1 active sending SSRC | no simulcast |
| S:359 | B and C decode `video/h264` | 5.4, 5.5 |
| S:361-367 | hide C: A re-keys with 1 recipient; C gets bytes but no frames; B keeps decoding | 6.5 |
| S:368, S:370 | no unprotected receiver, no page error | |

### 7.3 Checks made by the Go test after the script ends

A Rust wrapper must repeat these itself. The script does not make them.

- The script exits with code 0 (T:98-102).
- The last output line contains `E2EE SCENARIO PASSED` (T:104).
- Tap counters (T:109-118): `audio > 0`, `video > 0`, and
  `audio == audio_encrypted`, `video == video_encrypted`. See section 10 for
  how they are counted.
- No answer SDP returned by `/offer` contains `h265/`, `vp9/` or `av1/`
  (T:119-124).

## 8. Environment variables

Read by the script:

| Variable | Meaning |
|---|---|
| argument 1 | bridge base URL, no trailing slash (S:11) |
| `NOXA_FRONTEND` | absolute path of `client/frontend`. Required. The repository root is taken as two levels up (S:12-13) |
| `NOXA_E2EE_TEST_CODEC` | empty: default scenario. Not empty: H264 scenario (S:323). The value is passed to the page as the codec to prefer for the screen (S:55, S:162). Only `h264` can pass S:359 |
| `NOXA_E2EE_LONG_MINUTES` | number of minutes for the long phase. Default 0 = skipped (S:17, S:544) |
| `NOXA_BROWSER` | path of a Chromium/Chrome binary. Default: Playwright's own Chromium (S:43) |

Read by the Go test:

| Variable | Meaning |
|---|---|
| `NOXA_E2EE_TEST_HOST` | IPv4 address of this machine to bind the media socket to, instead of 127.0.0.1 (T:174-197). For Windows hosts where the browser offers no loopback candidate |

Set by the Go test for the script: `NOXA_FRONTEND` and
`NOXA_E2EE_TEST_CODEC` (`""` or `h264`), on top of the inherited environment
(T:78). The working directory is `internal/webrtc` (T:77).

The Go test needs the build tag `integration` (T:1). It is skipped when
`node` is not on the path or `client/frontend/node_modules/vite` is missing
(T:61-68). No other `NOXA_*` variable is read by either file.

## 9. Running the script by hand

Prerequisites:

1. Node.js (the script uses global `fetch` and top-level `await`).
2. `npm install` (or `npm ci`) in `client/frontend`. The script loads `vite`
   and `@playwright/test` from there (S:14-16).
   `client/frontend/src/media-e2ee.worker.js`:4 imports
   `livekit-client/e2ee-worker` from there.
3. `npm install` in `mobile`. The PWA page loads `mobile/src/core/*.js`
   through Vite's `/@fs/` path (S:45, S:241-242).
   `mobile/src/core/media-e2ee/media-e2ee.worker.js`:4 imports
   `livekit-client/e2ee-worker`, which resolves in `mobile/node_modules`
   (T:51-52).
4. A Chromium for Playwright: `npx playwright install chromium` in
   `client/frontend`, or set `NOXA_BROWSER`.
5. The whole source tree. Vite serves source files directly. **No frontend
   build is needed** and no generated file is needed. The pages are built
   as strings by the script and injected with `page.route` (S:304). The
   modules they import live in `client/frontend/src`, `mobile/src/core`,
   `mobile/src/core/media-e2ee` and `shared` (checked by walking the static
   imports: 82 files, none missing). `client/frontend/vite.config.js` also
   imports `tools/media-e2ee-notices.mjs` and `tools/frontend-notices.mjs`.
   Both import only Node built-ins.
6. The bridge must be reachable from this machine by plain HTTP. The relay's
   media socket must be reachable from the browser (loopback is the normal
   case).

Command (any working directory, because `NOXA_FRONTEND` is absolute):

```sh
NOXA_FRONTEND=/abs/path/noxa/client/frontend \
NOXA_E2EE_TEST_CODEC= \
node /abs/path/noxa/internal/webrtc/testdata/browser_e2ee.mjs http://127.0.0.1:PORT
```

PowerShell:

```powershell
$env:NOXA_FRONTEND = "D:\BUILD\noxa\client\frontend"
$env:NOXA_E2EE_TEST_CODEC = ""
& "C:\Program Files\nodejs\node.exe" D:\BUILD\noxa\internal\webrtc\testdata\browser_e2ee.mjs http://127.0.0.1:PORT
```

- Success: exit code 0 and the last line contains `E2EE SCENARIO PASSED`.
- Failure: exit code 1 and a line with `FAILED` plus a state dump (S:27-30,
  S:614-619).
- Use a fresh relay process for each run. The script reuses ids `A`..`G`
  and `X`, and the control log and counters are never reset.
- For the H264 run set `NOXA_E2EE_TEST_CODEC=h264`. The browser must be able
  to encode H264 baseline.

## 10. Things the Go harness does through internals

A foreign relay has to rebuild these inside its own bridge.

1. **Tap on channel 1** (T:221, T:226-260). A subscriber with no peer
   connection. It sees RTP packets after the relay's routing decision.
   - Audio: every packet with a non-empty payload counts in `audio`.
   - Video: every packet with the marker bit and a non-empty payload counts
     in `video` (one per frame).
   - A packet is "encrypted" when the payload has at least 31 bytes, the
     second-last byte is 12 and the last byte is below 16 (T:232-237). This
     is the frame trailer `IV (12 bytes) | 12 | key index` added by the
     browser's encryption.
   - The tap gets mic audio and one video slot per member (5.6).
2. **Peer generations** (T:137-148, T:299-314, T:421-435). A counter per
   client that makes late `/offer`, `/candidate`, `/close` calls of an old
   peer harmless.
3. **Early ICE buffer** (T:138-141, T:590-596, T:623-626).
4. **Offer delivery hook** (T:215-218): the relay's "send this offer to
   client X" callback becomes an `offer` event.
5. **Local candidate hook** (T:579-585): every gathered candidate becomes a
   `candidate` event and adds 1 to `cand_out`.
6. **Short timers** (T:206-208): 20 ms debounce, 150 ms rate limit, 2 s
   answer timeout. Production uses 200 ms, 2 s and 8 s
   (`voice.go`:79-86).
7. **Open gates** (T:209-214): everybody may talk and send video. Two
   clients see each other only when both are in the same channel above 0.
8. **Echo channel** set to 2 (T:220).
9. **Codec lists** for `/publish` and `/watch`: `vp8`, plus `h264` in the
   H264 test (T:70-72, T:203, T:638, T:656).
10. **Watch session and revision** (T:645-656). The bridge supplies the
    publication generation, a growing revision and the viewer's session
    itself. A foreign relay only needs "this viewer watches this slot now".
11. **Socket faults** (T:469-559, `media_socket_fault.go`). Hooks on the UDP
    send call, after SRTP protection.
12. **No ICE servers and a loopback socket** (T:176, T:202).
13. **Stored answers and the banned-codec scan** (T:598-600, T:119-124).
14. **Roster from bridge state**, not from the relay (T:277-297). The relay
    knows nothing about principals, devices or hidden members.
15. **Counters**: `cand_in`, `cand_out`, `reordered`, keyframes served and
    refused, control log.

## 11. Open questions

These points were not traced to the end. Points 1 to 6 are behaviour of
the Pion library, whose source is not in this repository. The sibling file
`rust/research/pion-webrtc.md` does not answer them either. The tests
`reneg_test.go` and `browser_sdp_test.go` contain no check of `inactive`,
`recvonly` or MID reuse. Check these points with a running Go relay (log the
SDP) before relying on them.

1. **Which output rides on the client's own m-sections.** The client's mic
   transceiver is `sendrecv`. Pion may pair it with one output track in the
   first answer; the rest follow in a server offer (`voice.go`:648-651,
   703-709). Which track Pion picks is not visible here. Note S:461 needs
   the MID of `C|mic` in B to become `inactive`. That only works when
   `C|mic` is not on the section B sends its own microphone on.
2. **Exact SDP of a removed output.** The clients accept `a=inactive`,
   `a=recvonly` or port 0 (5.2). Which one Pion writes was not checked.
   S:461 needs the browser to end with `currentDirection == "inactive"`.
3. **Exact MID reuse rule of Pion.** Known: reuse happens only after the
   removal was answered (S:454-457), and the reused section has the same
   media kind. The order of choice among several free sections is unknown.
4. **`mid` and `index` in `candidate` events.** Go passes on what Pion
   reports, or `""` and 0 (`voice.go`:731-739). The real values were not
   observed. The test logs them (T:583).
5. **Candidates inside the answer SDP.** Go returns the answer right after
   setting it and logs how many candidates it holds (T:597). The usual
   count was not observed.
6. **Payload type numbers in server offers.** Table 5.4 is what Go
   registers. Which numbers appear after a browser offered its own numbers
   is Pion behaviour and was not checked.
7. **Unhandled promise rejections as page errors.** Section 1 assumes a
   failed `/candidate` or PWA `/answer` post ends as a Playwright
   `pageerror`. This was not tested. A PWA answer that arrives after its
   peer was closed gets 409 from Go too, so this race exists today.
8. **PWA stream controls other than `keyframe` and `publish`.** The page
   sends them to `/publish` (S:257). Whether `mobile/src/core/voice.js`
   issues `list` or `watch` controls during this scenario, and how it
   treats the 409, was not traced.
9. **ICE-lite.** Not used by Go. Whether the scenario passes with an
   ICE-lite relay is untested.
10. **Stricter than needed?** The script never checks that video or screen
    audio is *absent* without a watch, or that the hidden member is absent
    from anything but the roster. The gating in 5.6 is Go behaviour, not a
    script requirement.
11. **`/begin` while in a channel.** Go removes the client from routing but
    leaves the roster entry (4.2). The script always calls `/join` after
    `/begin`, so the difference never shows.
12. **Empty-list encoding.** Go sends `null` for an empty roster and an
    empty control log. That the pages accept `[]` for rosters was read from
    S:130 and S:274, not run.
13. **H264 encoder in the browser.** Whether Playwright's bundled Chromium
    can encode H264 baseline, or `NOXA_BROWSER` must point to Chrome, was
    not checked.
14. **Generation of `/publish`.** Go uses one process-wide counter shared
    with watch bookkeeping (`video_watch.go`:143-150). The script needs
    only: not 0, and the PWA sends it back as a string to stop (S:257).

### Answers from a Go run (2026-12-25)

Source: one passing run of each Go test in a Linux container, with a logging
proxy between the script and the Go bridge. No Go file was changed. The
captures and the commands are in `rust/spikes/relay-rtc/go-capture/`
(`*.jsonl` = every HTTP exchange, `*.summary.txt` = one line per exchange,
`*.go-test.log` = `go test -v` output). Times below are milliseconds in
`vp8.summary.txt` unless a file is named.

One fact was missing from the sections above: **the recorder tap is a
publisher in the SDP of every client in the main channel** (not the client
in the echo channel). Each client gets two output tracks
`recorder-tap` (audio) and `recorder-tap|cam` (video) with stream ids
`noxa-recorder-tap` and `noxa-recorder-tap|cam`. Nothing is ever sent on
them. The script does not look at them.

1. **Which output rides on the client's own m-sections.** The first audio
   output the relay adds takes the client's `sendrecv` microphone section
   (mid 0) in the first answer. Which one is first is not fixed. Seen:
   `recorder-tap` (A, B, C, F, G in the default run), `B` (D at 37680),
   `E` itself (echo channel, 48565), `A` (B in the H264 run). When the
   client is alone the tap track is the only candidate. All other outputs
   come in a server offer 20 to 100 ms later. A client section that the
   client only sends on (`sendonly` camera, screen, screen audio) never got
   an output. A former microphone section that the client had set to
   `recvonly` did get one (`h264.summary.txt`: `C` on B's mid 7 and on A's
   mid 8).
2. **Exact SDP of a removed output.** The section stays, with the same mid
   and a non-zero port (`m=audio 9 ...`). It has `a=recvonly` and no
   `a=msid` and no `a=ssrc` lines. The browser answers `a=inactive`. In
   later server offers the section is written as `a=inactive` (23678, mids
   2 and 3 for A). So S:461 holds through the browser's answer.
3. **MID reuse.** A new output takes the first free section of its kind in
   m-line order. "Free" means: no output on it, the client is not sending
   on it, and the viewer's answer to the removal was applied. Seen: C's
   outputs on B moved from mids 7/8 to 9/10 when C's peer was created
   (remove and add in one step, so 7/8 were still in flight); after C left,
   D got 7/8 (37027), and moved to 9/10 when D's own peer was created
   (37710). So one publisher can change MIDs on a viewer without leaving.
4. **`mid` and `index` in `candidate` events.** Always `"mid": "0"` and
   `"index": 0`. The candidate text is
   `candidate:2878742611 1 udp 2130706431 127.0.0.1 <port> typ host ufrag <relay ufrag> generation 0`.
   One event per media peer. The port is the same for all clients.
5. **Candidates inside the answer SDP.** 0 or 2 (the same host candidate,
   components 1 and 2), depending on whether gathering finished before the
   answer was returned. Default run: 8 answers with 0 and 4 with 2. The
   clients work with both.
6. **Payload type numbers in server offers.** Audio `111`. Video
   `96 97 102 103` (VP8, RTX, H264, RTX), on every video section, also when
   only VP8 is in use. After a client listed H264 first in its own offer or
   answer, the relay's later offers to that client use `102 103 96 97`. The
   numbers are the ones Go registers; Chromium uses the same numbers for
   these codecs. Header extension ids in server offers: `1` audio level, `3`
   transport-wide CC, `4` MID, `246` RID, `245` repaired RID.
7. **Unhandled promise rejections as page errors.** Confirmed: they are
   page errors and fail the script. The first Go H264 run failed for this
   reason at S:370 (`h264-run1-failed.*`): the relay sent its offer to the
   PWA page C again after 2 s, C answered both copies, the second
   `/answer` got 409 `setting remote answer: InvalidModificationError ...
   stable->SetRemote(answer)->stable`. All media checks of that run had
   passed. The second run passed. So the Go baseline itself is flaky on a
   slow machine.
8. **PWA stream controls other than `keyframe` and `publish`.** None
   reached the bridge. The only PWA call to `/publish` was the camera start
   (`{"Slot":"cam","Active":true,"Generation":"0"}`, reply 200). No request
   of the three runs got a non-2xx reply, except one collision 409 on
   `/offer` (`h264-run1-failed.summary.txt`, client A) and the 409 of
   point 7.
9. **ICE-lite.** Still untested. Go answers without `ice-lite`. The Rust
   spike relay is a full ICE agent too.
10. **Stricter than needed?** Not tested.
11. **`/begin` while in a channel.** Does not happen in the script.
12. **Empty-list encoding.** Go sends `"clients":null`. The Rust spike
    relay sends `[]` for empty rosters and for an empty control log, and
    all pages worked with it.
13. **H264 encoder in the browser.** Playwright's own Chromium (headless
    shell, revision 1248, Linux) encodes and decodes H264 baseline. No
    `NOXA_BROWSER` is needed.
14. **Generation of `/publish`.** Seen: 1, 2, 3, and 11 for A's second
    camera publication. So the counter is shared with other bookkeeping, as
    read from the code.

Also seen, and useful for a new relay:

- Timing of server offers after `/join`: 30 to 130 ms.
- The glare rule is used in practice: `h264-run1-failed.summary.txt` has
  a client offer refused with 409 `webrtc negotiation collision`, followed
  by the client's answer and a second offer.
- A publisher is given to viewers already at `/join` (before its peer
  exists), and again when its peer is created.
- The Go relay answered a client offer with H264 first
  (`6:v:recvonly [102,103,96,97]`), keeping the client's order.
