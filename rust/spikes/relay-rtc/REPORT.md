# Relay spike with `rtc`: report

Date: 2026-12-25 to 2026-12-26. Question: can a relay written in Rust pass
the existing encrypted-media browser test?

`S:n` means line n of `internal/webrtc/testdata/browser_e2ee.mjs`. The
script was never edited. It ran from a copy of the repository inside a
Linux container (the copy is made with `rsync`, see section b).

## a) Verdict: PASS

A Rust relay built on the crate `rtc` 0.21.5 passes the unchanged script in
both scenarios: the default (VP8) one and `NOXA_E2EE_TEST_CODEC=h264`.
The script ends with `E2EE SCENARIO PASSED` and exit code 0.

There is one limit to this verdict. The last check of the script (S:609
default, S:370 H264: "no page error") fails now and then on this loaded
machine, **for the Go relay as well as for the Rust relay, in the same
way**. Details below the table.

Current code (after the review changes and the extension-id fix), release
build, captures `rust-capture/*-v3-*`, Go captures `go-capture/*-v2.*`:

| Target | Scenario | Runs | Passed |
|---|---|---|---|
| Rust relay, current code | default (VP8) | 3 | 3 |
| Rust relay, current code | H264 | 5 | 5 |
| Go bridge (baseline) | default (VP8) | 1 | 1 |
| Go bridge (baseline) | H264 | 1 | 1 |

After the review changes, before the extension-id fix, release build,
captures `rust-capture/*-v2-*`:

| Target | Scenario | Runs | Passed |
|---|---|---|---|
| Rust relay | default (VP8) | 3 | 3 |
| Rust relay | H264 | 2 | 1 |

The failed H264 run stopped at S:327 (the page call of S:310): Chromium
refused its own offer with `A BUNDLE group contains a codec collision for
header extension id=2`. Cause and fix: section c, point 15. This failure
is the relay's (and `rtc`'s), not the machine's. It was not seen in the
6 H264 runs before, so it is rare, and 5 runs without it after the fix
are not a proof by count. The reason it is gone is that the two
extensions with the clashing ids are no longer in any SDP of the relay
(checked in `rust-capture/vp8-v3-r1.jsonl`).

Before the review changes:

| Target | Scenario | Runs | Passed |
|---|---|---|---|
| Go bridge (baseline) | default (VP8) | 4 | 3 |
| Go bridge (baseline) | H264 | 2 | 1 |
| Rust relay, release build | default (VP8) | 4 | 4 |
| Rust relay, release build | H264 | 1 | 1 |
| Rust relay, debug build (same code) | default (VP8) | 5 | 2 |
| Rust relay, debug build (same code) | H264 | 4 | 4 |
| Rust relay, first version (before the lock fix) | default (VP8) | 1 | 0 |

The captures of the first two failed Rust runs (the one before the lock
fix and the first one after it) were overwritten by the next run under the
same name `vp8`. Their outcome is known from the session only.

What passed in every Rust run that reached the end (all runs of the three
tables except the one stopped at S:327; the failures at S:609 came after
these checks), with the line of
the log message that follows the checks:

- Default scenario: unsupported runtime refused (S:378), phase 1 (S:402),
  1b (S:414), 2 (S:427), 3 (S:452), 5 MID reuse (S:472), 4 (S:481),
  6 (S:493), 6b loss (S:502), 6c self-echo (S:511), 6d reordering (S:541),
  9 keyframe requests (S:585), 10 (S:590), 11 (S:605), 8 (S:606).
- H264 scenario: every check from S:323 to S:369 (source replacement on
  stable MIDs S:349, late joiner S:356, one upload S:358, codec is H264
  S:359, removed viewer S:367, audit S:368).
- The relay's own counters (the check the Go test makes after the script):
  every tapped audio packet and video frame was encrypted, no VP9, AV1 or
  H265 in any answer.

Phase 7 (long session, S:543-557) did not run: it needs
`NOXA_E2EE_LONG_MINUTES`, which the Go test does not set either.

The failure that happens now and then (S:609 / S:370):

- The relay sends a server offer again when no answer came within 2 s (the
  timer of the Go test harness). When the answer of a PWA page takes more
  than 2 s, the page gets the offer twice, answers twice, and the second
  `/answer` gets 409. Part of the 2 s can be the relay's own delay: in the
  debug build up to 870 ms passed between creating an offer and handing it
  to the page's long poll (`rust-capture/vp8-r4.relay.log`, client G).
  The PWA page does not catch that, so the script counts a page error.
- Go: 2 of 6 runs failed this way (`go-capture/h264-run1-failed.*`,
  `go-capture/vp8-r5.*`). Rust debug build: 3 of 9 (`rust-capture/vp8-r2.*`,
  `vp8-r4.*` and one overwritten run). Rust release build: 0 of 5.
- In all failed runs every media check had passed before.
- The machine had a load average of about 12 during the runs (other builds
  were running). So these numbers say "both relays have the same weak
  spot", not which one is better. Five release runs without a failure are
  too few to call the release build free of it.

## b) Commands

Everything runs in one container. Run from `D:\BUILD\noxa` (Git Bash).

```sh
# once: image, container, working copy of the repository
docker build -t relayspike-base rust/spikes/relay-rtc/docker
MSYS_NO_PATHCONV=1 docker run -d --name relayspike-dev --shm-size=2g \
  -v D:/BUILD/noxa:/repo:ro -v D:/BUILD/noxa/rust/spikes/relay-rtc:/spike \
  -v relayspike-work:/work -v relayspike-go:/go \
  -v relayspike-cargo-target:/cargo-target -v relayspike-cargo-reg:/opt/cargo/registry \
  relayspike-base sleep infinity
MSYS_NO_PATHCONV=1 docker exec relayspike-dev sh /spike/tools/sync-repo.sh

# Go baseline (unchanged Go test, unchanged script)
MSYS_NO_PATHCONV=1 docker exec relayspike-dev sh /spike/tools/go-baseline.sh
MSYS_NO_PATHCONV=1 docker exec relayspike-dev sh /spike/tools/go-baseline.sh h264

# Rust relay (unchanged script)
MSYS_NO_PATHCONV=1 docker exec relayspike-dev sh /spike/tools/run-rust.sh
MSYS_NO_PATHCONV=1 docker exec relayspike-dev sh /spike/tools/run-rust.sh h264

# clean up
docker rm -f relayspike-dev
docker volume rm relayspike-work relayspike-go relayspike-cargo-target relayspike-cargo-reg
```

- A new container needs `sync-repo.sh` again: the test browser is
  installed in the container, not in a volume.
- `sync-repo.sh` copies the repository to `/work/noxa` (the mount is
  read-only), runs `npm ci` in `client/frontend` and `mobile` there and
  installs Playwright's Chromium (revision 1248). Nothing is installed in
  the host checkout.
- `go-baseline.sh [h264] [name]` runs
  `go test -tags integration -count=1 -timeout=12m -run '^TestBrowserE2EE...$' -v ./internal/webrtc`.
  No Go file is changed. To record the traffic, a wrapper named `node` is
  first on `PATH`; it starts `tools/capture-proxy.mjs`, which starts the
  unchanged script and logs every HTTP exchange.
  Output: `go-capture/<name>.jsonl` and `<name>.go-test.log`.
- `run-rust.sh [h264] [name]` builds the relay (release), starts it on
  port 8790 and runs the script through the same proxy. Output:
  `rust-capture/<name>.script.log` (ends with the script's exit code and
  the relay's `/selfcheck`), `<name>.jsonl`, `<name>.relay.log`.
- `node tools/summarize-capture.mjs <file.jsonl>` prints one line per
  exchange.
- Without the proxy:
  `relay-rtc 8790 127.0.0.1` and
  `NOXA_FRONTEND=<repo>/client/frontend node internal/webrtc/testdata/browser_e2ee.mjs http://127.0.0.1:8790`.

## c) Where the Rust relay differs from the Go relay

Nothing in the relay looks at who is asking, at test names or at the order
of the script. But it is a spike, and these points are simpler than in Go
or exist only for the test. The test passes anyway, which also shows what
the test does not check.

Only there because of the test setup:

1. `/selfcheck` is an extra endpoint. The Go test checks the tap counters
   and the codecs of all answers itself, in Go, after the script
   (media-bridge.md 7.3). Here the relay reports these values about itself
   and `run-rust.sh` prints them. The script does not call it.
2. The tap only counts. Go has a real extra publisher `recorder-tap` with
   two tracks in the SDP of every main-channel client and builds whole frames. The Rust relay
   has no such tracks. It counts audio packets and video packets with the
   marker bit in channel 1, and calls one "encrypted" when the payload ends
   with the trailer of the frame encryption (`... 12, key index < 16`). For
   video only the last packet of a frame is looked at.
3. The faults `/loss` (every 10th SRTP datagram dropped) and `/reorder`
   (every 7th per destination and SSRC held back by one) and `/hide`,
   `/tap`, `/controls`, `/keyframes`, channel 2 as echo channel: these are
   test-only in Go too. They are built as the contract describes them.
   `/keyframe` answers `ok: true` and counts as served when the viewer has
   the output, also when no request went on to the publisher (not
   watching, or one was sent less than a second ago). The contract
   (media-bridge.md 4.12) reads the same way.

Simpler than Go:

4. **Keyframes after `/watch`.** The relay does not look into the video
   payload. It cannot wait for a keyframe. It forwards at once and asks the
   publisher for a keyframe at the moment of the watch, 1 s later and 3 s
   later (`shortcut:` comment in `relay.rs`). Go holds video back until a
   keyframe arrives.
5. **Codecs.** VP8 and H264 are offered on every video output from the
   start, and each packet gets the payload type that the viewer agreed to
   for that codec. Go switches the codec of an output per viewer with a new
   negotiation, and only when the viewer's `/watch` listed the codec. The
   `Codecs` field of `/watch` is ignored here. A viewer that did not agree
   to the codec gets nothing for that output. H264 profile is not checked.
6. **No RTX.** Only Opus, VP8 and H264 are registered. Lost packets are
   repaired by `rtc`'s own NACK answer from its buffer, on the same SSRC.
7. **Header extensions are not passed on.** No audio level, no MID in
   forwarded packets. `rtc` adds transport-wide CC numbers itself.
8. **A queued copy of an offer is thrown away when its answer arrives**
   (`main.rs`, `/answer`). It makes the double answer of section a less
   likely. It is not needed for a pass (the Go relay may do the same or
   not; not checked). A second answer still gets 409 as in Go.
9. **Outputs for a member exist from `/join`**, also before that member has
   a media peer, as in the Go run. But which output lands on the client's
   own microphone section differs: Go puts the tap track there, here it is
   the first publisher by name, or nothing.
10. **A removed output** is taken off with `remove_track`. The section
    then looks as in the Go run (`recvonly`, no msid). Go also strips the
    MSIDs of gone publishers when it repeats an old offer; here a repeated
    offer is the same text as before.
11. **Browser candidates are not used.** The browser only gives `.local`
    names. `rtc` with mDNS switched off drops them. The connection comes
    up because the browser's own checks reach the relay's port (shown as
    `prflx` in the logs). Whether Go resolves the names was not checked.
    Across machines this needs mDNS or a real address.
12. **Bridge details:** JSON field names must match exactly (Go ignores
    case). Empty lists are `[]`, Go sends `null`. No limit of 64 candidates
    per peer. `/publish` generations count 1, 2, 3 without Go's jumps.
    Candidate events have no `ufrag` and `generation` suffix. Error texts
    for a bad answer come from `rtc`, not from Pion.
13. **One lock, polling every 5 ms.** One thread reads the UDP socket and
    drives all peers. Enough for seven pages. Not a design for production.
14. **Placement of new outputs.** `rtc`'s `add_track` takes the first free
    section of the kind, as Pion does. It would also take a section on
    which the client only sends (camera, screen). The relay checks for that
    and creates a new section instead (`add_transceiver_from_track`). Go
    does not need this check; why Pion skips these sections was not
    looked up.

15. **No RID header extensions.** `rtc` 0.21.5 cannot be told which id a
    header extension gets (`register_header_extension` takes no id; the
    field does not exist in `MediaEngineHeaderExtension`). With
    `register_default_interceptors` it gave RID and repaired RID the ids 1
    and 2 in the relay's offers. Chromium uses 1 for audio level and 2 for
    abs-send-time, and one H264 run failed at S:327 because of it. The
    relay now registers only MID and transport-wide CC, which take the ids
    of the client's first offer (4 and 3). Go offers RID with the fixed
    ids 246 and 245. Without RID there is no simulcast.
16. **A repeated `/join` of the same channel** keeps publications and
    watches (review change). Go does the same: it leaves the old channel
    and closes the peer only when the channel differs
    (`internal/webrtc/router.go`:478, `internal/webrtc/voice.go`:892).

## d) The three gaps of `rust/research/pion-webrtc.md`

1. **Maturity with real browsers.** Partly answered, and well. Headless
   Chromium (one engine, one version) connected to `rtc` on the first try:
   ICE, DTLS, SRTP, Opus, VP8, H264. Server offers that add and remove
   tracks, MID reuse, glare, a client that never answers, and a reconnect
   all worked without a stuck negotiation. Two things needed a
   workaround: points 14 and 15 above. Point 15 matters for this gap:
   simulcast needs the RID extensions, and `rtc` 0.21.5 offers them with
   ids that Chromium can refuse.
   Not touched: Firefox, Safari, simulcast, hours of runtime, more than
   seven peers.
2. **The relay's own chain inside `rtc`.** Touched only at one place: an
   own interceptor in a slot works. It was needed, because without it
   `rtc` keeps incoming RTCP (PLI, FIR) for itself and the application
   never sees it (`DeliverRtcp` in `relay.rs`, about 40 lines, slot
   14000). `rtc`'s default NACK and report interceptors were used as they
   are. Not touched: `BandwidthEstimator`, pacer, own NACK generator, RTX,
   padding, comparison with recorded Go traffic, 0.22.
3. **Network edge on the sans-IO core.** Mostly answered, and well. One
   UDP socket for all peers with the relay's own demultiplexer works: a
   new address is tied to a peer by the name in the first STUN check. One
   shared certificate for all peers works. Faults below SRTP were easy
   because the relay owns the socket. **Fixed extension ids are not
   possible in `rtc` 0.21.5** (point 15 of section c), and the ids it
   picks by itself broke one run. This needs a change in `rtc`, a look at
   0.22, or SDP rewriting in the relay before simulcast can be offered.
   Not touched: external IP candidates, remote IP filter, a 10-year
   certificate, DSCP, CPU per peer.

`str0m` was not tried, because `rtc` did not block anywhere.

## e) Size and crates

- Rust written: 1258 lines (`src/relay.rs` 901, `src/main.rs` 357),
  including comments and blank lines.
- Helper scripts: 122 lines (`tools/`), `docker/Dockerfile` 9 lines.
- Crates: `rtc` 0.21.5 (pinned), `tiny_http` 0.12.0, `serde_json` 1.0.157,
  `bytes` 1.12.2, `parking_lot` 0.12.5. `Cargo.lock` lists 198 packages
  with all indirect ones.
- Tools: rustc 1.101.0, Go 1.27.5, Node 26.14.0, Playwright 1.64.1 with
  Chromium revision 1248, all in the container.

## f) Not built, not checked

- Not built: keyframe detection, per-viewer codec switch, RTX, simulcast,
  own congestion control and pacing, ICE-lite, external IP candidates,
  IP filter, limits, any production error handling.
- Not checked: Firefox, Safari, real phones, a run on Windows without
  Docker, more than one machine (all traffic is loopback), the long
  session (phase 7), CPU and memory, `rtc` 0.22 alpha, `str0m`.
- Context7 has no entry for the crate `rtc` (only for the older `webrtc`
  crate). The crate source in the cargo registry and its examples were
  used instead.
- The Go test's own final checks run inside the Go test. For the Rust
  relay they are replaced by `/selfcheck` (point 1 of section c).
- The failure of section a was not removed. A fix belongs in the client
  (catch the 409 of a second answer) or in a longer answer timeout; both
  are outside this spike.

## The biggest obstacles

1. `rtc` does not give incoming RTCP to the application unless an own
   interceptor marks it. Found by reading the crate source.
2. Slow delivery of server offers. The UDP loop took the one lock again
   at once, and the first run failed at S:609 with many double answers. A
   fair lock made it better but not good (debug build: 2 of 5 passed).
   Only the release build passed every time (5 of 5). How much each of
   the two changes helped was not measured apart.
3. The Go baseline is not stable on this machine, so "passes like Go" had
   to be shown with repeated runs of both.

4. Extension ids (point 15 of section c). Found only in the reruns after
   the review, in 1 of 7 H264 runs before the fix.

## Files

- `src/main.rs`: HTTP bridge and event long-poll.
- `src/relay.rs`: peers, routing, server offers, faults.
- `go-capture/`: ground truth from Go runs. `vp8.*` and `h264.*` are
  passing runs, `h264-run1-failed.*` and `vp8-r5.*` failed runs.
- `rust-capture/`: all Rust runs of the final code. `vp8.*` and `h264.*`
  are debug-build passes, `*-r5` to `*-r8` release-build runs, `*-v2-*`
  the runs after the review changes, `*-v3-*` the runs of the current code.
- Answers to the open questions: `rust/research/media-bridge.md`,
  section 11, "Answers from a Go run (2026-12-25)".
