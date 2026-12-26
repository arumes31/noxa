# Client media spike: a Rust voice/video client without a browser engine

Phase 1 go/no-go spike, 2026-12-26. Everything here was checked without audio or video
devices (Hyper-V VM, no GPU, microphone or speakers). The Rust client talks to the
unchanged Go relay through the unchanged Go test bridge, next to real Chromium pages
that run the app's own media encryption code.

## Verdict

**A browser-free Rust media client is realistic for this app. Go, with conditions.**

The parts that could have killed the idea all work against the real relay and real
Chromium clients: connection, Opus both ways, the app's frame encryption both ways,
VP8 and H264 receive with software decode, key rotation on join and leave, and echo
cancellation in pure Rust. Nothing needed a change on the Go side.

What the spike does **not** show: anything that touches a device (capture, playback,
real echo, latency, GPU), sending video, and receive quality at the level the browser
delivers. Those are the bulk of the remaining work, not a detail.

Three biggest risks:

1. **Everything device-facing is unproven.** WASAPI capture and playback, clock drift
   between capture and playback, echo cancellation on a real echo path, end-to-end
   latency. The AEC numbers below come from a synthetic linear echo path.
2. **The receive quality the browser gave for free must be built.** The spike's fixed
   60 ms jitter buffer on one shared thread gave uneven audio on loopback: in one of
   three runs 24 % of the frames of a phase were concealed with no network fault
   active (8 % over that whole run), and which phase suffers changes from run to
   run; video under packet reorder
   lost half its frames (165 of 353 decoded) because there is no video jitter
   buffer, NACK/RTX handling or frame-reference tracking. A NetEq-grade audio
   buffer, a video jitter buffer and A/V sync are needed.
3. **Video sending and its control loop are not started.** Camera and screen capture,
   VP8/H264 encoding, bitrate adaptation / congestion control, hardware
   encode/decode. Whether `rtc` offers a bandwidth estimator was not checked.
   Related dependency risk: `vp8-decoder` is a crate that is weeks old, `rtc` is
   young, and the key engine is security-critical code that must be ported 1:1
   (the spike has a reduced version).

Rough effort for one developer, after this spike: **voice only 14 to 18 weeks
(transport, audio pipeline, key engine, part of the hardening), voice plus video
receive and send 26 to 36 weeks** (transport and signalling 3-4,
audio pipeline with devices, AEC/NS/AGC and adaptive jitter buffer 6-8, key engine
full port with tests 3-4, video receive with render and sync 4-6, video send with
capture, encoders and rate control 6-10, hardening on real devices 4). These are
estimates, not measurements.

## Result per point

| # | Point | Result | Short |
|---|-------|--------|-------|
| 1 | Connect as a peer through the bridge | works | `rtc` 0.21.5, connected first try as offerer, renegotiation answered |
| 2 | Send audio (WAV, Opus, RTP, encrypt), Chromium plays it | works | 2 pages decrypt all frames, decoded level -15.08 dBFS (source -15.1), peak 1001 Hz |
| 3 | Receive audio, decrypt, decode, WAV | works | expected 440/880 Hz bursts and 660 Hz tone found in the WAV |
| 4 | Jitter buffer under `/loss` and `/reorder` | partly | no silence, tone intact, but 0-13 % frames concealed under faults and up to 24 % in a phase without faults; buffer is minimal |
| 5 | Echo cancellation / noise suppression offline | works (offline only) | `sonora` 0.3.0, pure Rust, ERLE 27.6 dB with NS, 0.12-0.15 ms per 10 ms frame, builds on MSVC |
| 6 | Video receive, decrypt, software decode, PNG | works for receive; sending not done | VP8 cam 380/380 and screen 285/285 frames, H264 screen 281/281, PNGs show the right picture |
| 7 | Key rotation on join and leave | works, with a reduced key engine | no decrypt drop on either side across join and leave of a third client in 3 of 3 runs; audio output continuous in 2 of 3 |

Three full runs back these numbers: `out/vp8/`, `out/h264/` and `out/h264b/` (each
`result.json`, `scenario.log`, WAVs, PNGs; all ended with exit code 0). `h264b` is
a repeat of the h264 run, made to see how much results vary; numbers below are
from the first two unless `h264b` is named. Unit tests: 5 passed, in the Linux
container and on the Windows host.

### 1. Connection: works

- Stack: **`rtc` 0.21.5** (webrtc-rs sans-IO, MIT/Apache-2.0). Reason: it is the stack
  chosen for the relay (ADR-007), so client and relay would share one stack; and it
  worked at once, so there was no reason to try `str0m` (0.26.0, kept as fallback).
- The client registers, begins, joins, sends an offer with its `Slots`, exchanges
  candidates, long-polls `/events`, and answers every later offer from the relay
  (roster changes, new publications).
- Checked by: every phase of both runs depends on it; bridge tap shows candidates in
  and out for R; relay offers answered with HTTP 200.
- Limits: loopback UDP, one host candidate, no STUN/TURN/mDNS.

### 2. Send audio: works

- WAV (48 kHz mono) -> Opus 20 ms frames, 32 kbit/s, VoIP mode, in-band FEC ->
  encrypted with the app's media encryption -> RTP through `rtc`.
- Opus crate: **`opus` 0.4.0** (MIT/Apache-2.0), a binding. It pulls `opusic-sys`
  0.7.9, which builds the bundled C library libopus 1.6.1 (BSD-3-Clause) with cmake
  and a C compiler. Not pure Rust. Pure-Rust Opus crates exist (`opus-rs`,
  `opus-pure`, `rusty-opus`, `opus1`, `unsafe-libopus`); none was tried.
- Proof, measured in the browser by `tools/scenario.mjs` (own Playwright script that
  cuts the page setup out of `browser_e2ee.mjs` at run time; that file is not edited):
  - Page A (script transform API) and page B (encoded streams API) each decrypted
    153-154 frames of `R|mic` in 3 s, no drops.
  - Decoded audio in the page: RMS -15.08 dBFS (source tone -15.1 dBFS), spectrum
    peak at 1001 Hz in 10 of 10 samples (source 1000 Hz, bin width 5.4 Hz).
  - Same numbers in both runs. A third page (C) that joined later also decrypted it.
- Not usable as a check: `getStats().totalAudioEnergy` stayed 0 in headless Chromium.

### 3. Receive audio: works

- Chromium sends its fake audio capture (`--use-file-for-fake-audio-capture` with
  the bursts file: 440 Hz and 880 Hz, 300 ms on, 200 ms off), later a 660 Hz
  oscillator. The Rust client decrypts, decodes Opus and writes a WAV per stream.
- WAV analysis (`client-media analyze`), 10 s segment of `A|mic`:
  dominant frequency 440 Hz in 38-40 windows and 880 Hz in 34-38 windows, share of
  power at the peak 0.99, RMS -11.8/-11.9 dBFS (source -11.4), longest silence
  180-240 ms (source 200 ms).
- Counters for that segment: vp8 run 501 received, 494 decoded, 6 recovered by FEC,
  0 concealed, 0 late; h264 run 498 decoded, 4 FEC.
- Oscillator segment: 660 Hz in 79-80 of 80 windows, no silence.
- Oddity: in the first trial run (`out/try1`) page B's file-capture segment was
  silent; in both final runs it carried the bursts. Not investigated (it looks like
  Chromium's fake file capture, not the Rust side, but that is not proven).

### 4. Jitter buffer and loss: partly

The buffer (`src/jitter.rs`, 191 lines): fixed 60 ms delay, playout by wall clock,
Opus FEC from the next packet, Opus concealment when nothing is there, reset after
400 ms without packets, resync after 5 late packets in a row.

20 s per phase, `A|mic` = 660 Hz tone, about 1000 packets expected:

| Phase | Run | Received | Decoded | FEC | Concealed | Late | Skipped | WAV |
|-------|-----|---------:|--------:|----:|----------:|-----:|--------:|-----|
| steady (15 s) | vp8 | 751 | 751 | 0 | 0 | 0 | 0 | clean |
| steady (15 s) | h264 | 751 | 751 | 0 | 0 | 0 | 0 | clean |
| steady (15 s) | h264b | 724 | 697 | 0 | 32 | 26 | 0 | not analysed |
| `/loss` (every 10th datagram) | vp8 | 907 | 887 | 76 | 34 | 22 | 0 | 0 silent windows, 3 level dips |
| `/loss` | h264 | 892 | 878 | 24 | 98 | 14 | 0 | 0 silent, 0 dips |
| `/loss` | h264b | 869 | 832 | 81 | 64 | 36 | 0 | 0 silent, 7 dips |
| `/reorder` (every 7th held back) | vp8 | 997 | 962 | 0 | 34 | 34 | 0 | 0 silent, 1 dip |
| `/reorder` | h264 | 999 | 867 | 0 | 134 | 132 | 0 | 0 silent, 0 dips |
| `/reorder` | h264b | 996 | 999 | 0 | 0 | 0 | 0 | 0 silent, 0 dips |
| join of C, no fault (about 11 s) | vp8 | 563 | 562 | 0 | 0 | 0 | 0 | 0 silent, 0 dips |
| join of C, no fault | h264 | 541 | 365 | 3 | 131 | 36 | 143 | 0 silent, 22 dips |
| join of C, no fault | h264b | 562 | 561 | 0 | 1 | 1 | 0 | 0 silent, 0 dips |
| leave of C, no fault (about 8 s) | vp8 | 374 | 375 | 0 | 0 | 0 | 0 | 0 silent, 0 dips |
| leave of C, no fault | h264 | 411 | 273 | 1 | 74 | 36 | 100 | 0 silent, 11 dips |
| leave of C, no fault | h264b | 370 | 371 | 0 | 0 | 0 | 0 | 0 silent, 0 dips |

Under `/reorder` 142 packets arrived out of order in every run. "Skipped" are
packets thrown away because more than 25 were queued. The table is `A|mic`; `B|mic`
was not clean in steady state either (vp8 run: 7 concealed, 5 late, 23 skipped).

- Output: no gap of silence in any phase; the tone stays at 660 Hz in 192 of 195
  windows or better. Losses are filled by FEC or concealment; a concealed 20 ms
  frame of a steady tone is hardly visible in the level, with speech it would be
  audible.
- Honest reading: the result varies a lot between runs of the same code, and the
  trouble is not tied to the fault phases. Worst case: join phase of the h264 run,
  with no fault switched on, 131 of 541 frames concealed (24 %) and 143 skipped,
  on all three received streams at once; over that whole run 538 of 6659 frames
  concealed, 15 resyncs (vp8 run 90 of 6630; h264b 222 of 6483). The repeat run
  had a clean join and leave but late packets in the steady and loss phases.
  Skipped packets with a queue depth of 35 mean packets arrived in bursts after a
  stall, so this points at the client (or the loaded VM), not at the bridge's
  faults. The cause was not established. Likely candidates: one thread does
  network, decode, PNG writing and blocking HTTP; the buffer delay is fixed; the
  resync after a burst picks a bad playout point. It is not shown to be related
  to H264.
- Video under the same faults (vp8 run): loss: cam 366 of 370 frames decoded,
  screen 251 of 270; reorder: cam 165 of 353, screen 166 of 195 (frames given up
  after 300 ms, then waiting for a keyframe, 13 and 4 PLI sent). H264 screen was
  unaffected (295/295, 299/299), its frames are one or two packets.
- Missing for production: adaptive delay (NetEq style; the `neteq` crate 1.0.4 is a
  port and was not tried), time stretching, clock drift correction, DTX/comfort
  noise, stereo, a playout thread driven by the audio device, RTCP-based statistics;
  for video a real jitter buffer with NACK/RTX and reference tracking.

### 5. Echo cancellation and noise suppression: works offline

Details, tables and commands: `aec/RESULTS.md` (own small Cargo project in `aec/`).

- Choice: **`sonora` 0.3.0**, a pure-Rust port of the WebRTC audio processing module
  (BSD-3-Clause). Compared with the C++ original through `webrtc-audio-processing`
  2.1.0. Noise suppression alternative: `nnnoiseless` 0.5.2 (pure Rust RNNoise).
- Test: far-end signal through a known echo path (60 ms delay plus 30 ms tail,
  9.6 dB echo return loss), near-end noise and double talk added, 10 ms frames, 48 kHz.

| Measure | sonora (Rust) | C++ original |
|---------|--------------:|-------------:|
| ERLE, AEC only, noise floor -75 dBFS | 52.2 dB | 50.0 dB |
| ERLE, AEC only, noise at -40 dBFS | 16.3 dB | 15.4 dB |
| ERLE, AEC + NS moderate | 27.6 dB | 26.6 dB |
| ERLE, AEC + NS high | 31.2 dB | 30.4 dB |
| Noise reduction, NS moderate / high | 12.3 / 16.5 dB | 12.1 / 16.3 dB |
| Near-end loss in double talk (speech) | 0.1-0.6 dB | 0.4-1.2 dB |
| CPU per 10 ms frame, AEC + NS, mean | 0.12-0.15 ms | 0.40-0.50 ms |
| CPU per 10 ms frame, p99 | 0.3-0.4 ms | 1.4-1.8 ms |

- Convergence 1-2 s; with speech stable above 40 dB from the sixth second.
- Windows MSVC host (`1.99.1-x86_64-pc-windows-msvc`): `sonora` builds with the Rust
  toolchain alone and runs with the same quality; 0.135-0.185 ms mean, 0.29-0.45 ms
  p99 per frame, single stalls up to about 50 ms on this shared VM.
- The C++ binding built in Linux Docker (needs meson, ninja, pkg-config, a C++
  compiler, libclang, git and network access for abseil). It did **not** build on
  Windows MSVC in three attempts (no meson on the host; meson picked MinGW gcc;
  inside the MSVC environment it stopped after 117 of 440 files on paths longer
  than 260 characters; its build script also wants `cp`, `nm` and GCC flags). So
  the C++ binding is not a realistic Windows option; `sonora` is.
- Faked: the echo path is linear and static, no clock drift, levels only (nobody
  listened), no loudspeaker distortion.

### 6. Video receive: works; sending not done

- Path: RTP -> frame assembly (`src/video.rs`) -> decrypt -> software decode -> PNG
  for frame 1 and every 60th frame.
- VP8 decoder: **`vp8-decoder` 0.1.3**, pure Rust, licence (MIT OR Apache-2.0) AND
  BSD-3-Clause. First published 2026-11, so weeks old.
- H264 decoder: **`openh264` 0.9.10** with `openh264-sys2` (BSD-2-Clause), a binding
  that builds Cisco OpenH264 from source with a C++ compiler (nasm optional).
- Numbers:
  - vp8 run: `A|cam` 380 frames assembled = decrypted = decoded, 3 keyframes, 0
    decode errors; `A|screen` 285 / 285 / 285.
  - h264 run (`TestBrowserE2EEH264ChannelMediaThroughSFU`): `A|screen` video/H264
    281 / 281 / 281, 13 keyframes, 640x360, 0 errors. Page B confirmed codec
    `video/H264` for the same stream. An H264 **camera** stream was never
    received (the Go H264 test only carries the screen); H264 was tested on
    small one- or two-packet frames only.
- Pictures looked at: `out/try1/A_cam-vp8-0001.png` shows Chromium's fake camera,
  `out/try1/A_screen-vp8-0600.png` and `out/h264/A_screen-h264-0120.png` show the
  test page's canvas with the readable text "screen A <counter>".
- Not done: sending video (camera/screen capture, encoder, packetiser, encryption
  of VP8/H264 on the send side), simulcast, rendering, frame timing, A/V sync,
  hardware decode, CPU cost of software decode at real resolutions (only 160x90 to
  640x360 seen here).

### 7. Key handling: works with a reduced engine

- `src/keys.rs` (403 lines) follows `shared/media-keys.js`: "media-key" controls,
  per publisher / slot / epoch keys, membership digest, fresh epoch on roster change
  (debounce, activation after 2500 ms, 1000 ms on removal), ratchet successor
  (epoch+1, kid+1) pre-derived when the sender announces it, old epochs kept for the
  switch grace, replay window.
- Run: third Chromium client C joins, later leaves.
  - Join: A and B moved to the ratcheted successor epoch. The Rust client had
    pre-derived it and decrypted without waiting for a control
    (`decrypt-epoch ... predicted:true`). The Rust client made a fresh epoch and
    switched to it 2.5 s later; C received that key (`toC` in `result.json`).
  - Leave: A, B and the Rust client each made a fresh epoch; the Rust client decoded
    A's new epoch about 1 s later.
  - Chromium side: A and B decrypted about 1200-1400 `R|mic` frames across both
    rotations with zero drops, and 253-255 frames in the 5 s after.
  - Rust side: no decrypt drop on `A|mic` or `B|mic` in either run. `C|mic` lost 5
    frames as "nokey" at the start in the vp8 run (C's first frames arrived before
    its key control); 3 of about 7000 own frames were not sent for lack of a key at
    start-up.
  - WAV across join and leave, vp8 run and h264b run: 660 Hz in all windows, 0
    dips, 0 silence, 561-562 of 562-563 frames decoded. So "keeps decoding across
    a rotation" is shown by these two runs.
  - h264 run: decryption held as well (no decrypt drops), but the audio output was
    **not** continuous across the rotation: 131 of 541 frames concealed during
    join, 74 of 411 during leave, 22 and 11 level dips. Queue overflow in the
    jitter buffer, not a key problem (see point 4); whether the extra
    renegotiation work during join and leave triggers it is not known.
  - Also seen before C joined: page A moved to its ratcheted successor epoch twice
    (around second 36, when the scenario restarts A's microphone source and A
    publishes camera and screen). The Rust client followed both times through the
    pre-derived key. Which rule in the app triggers this was not traced.
- Missing compared with the app: see "Faked or simplified", key engine.

## Crates

| Crate | Version | Licence | Needs C/C++ toolchain | Used for |
|-------|---------|---------|-----------------------|----------|
| rtc | 0.21.5 | MIT/Apache-2.0 | no | ICE, DTLS, SRTP, RTP/RTCP, SDP |
| opus (+ opusic-sys 0.7.9, libopus 1.6.1) | 0.4.0 | MIT/Apache-2.0 (libopus BSD-3) | **yes: cmake + C compiler** | Opus encode/decode |
| vp8-decoder | 0.1.3 | (MIT OR Apache-2.0) AND BSD-3-Clause | no | VP8 decode |
| openh264 (+ openh264-sys2) | 0.9.10 | BSD-2-Clause | **yes: C++ compiler**, nasm optional | H264 decode |
| aes-gcm | 0.10.3 | MIT/Apache-2.0 | no | frame encryption |
| hkdf / sha2 | 0.12.4 / 0.10.9 | MIT/Apache-2.0 | no | key derivation, digest |
| base64, getrandom, bytes | 0.22.1, 0.3.4, 1.12.2 | MIT/Apache-2.0 | no | helpers |
| hound / png | 3.5.1 / 0.18.1 | Apache-2.0 / MIT/Apache-2.0 | no | WAV / PNG files (spike only) |
| ureq, serde_json | 3.6.0, 1.0.157 | MIT/Apache-2.0 | no | bridge HTTP (spike only) |
| sonora (in `aec/`) | 0.3.0 | BSD-3-Clause | no | AEC, NS |
| nnnoiseless (in `aec/`) | 0.5.2 | BSD-3-Clause | no | NS alternative |
| webrtc-audio-processing (in `aec/`, feature `cpp`) | 2.1.0 | BSD-3-Clause | yes: meson, ninja, C++, libclang; **not buildable on MSVC here** | comparison only |

`Cargo.lock` lists 242 packages; licences of the transitive ones were not audited.
H264 patent note (from general knowledge, not checked for this report): Cisco's
patent licence cover applies to Cisco's binary, not to a build from source; this
needs a decision before shipping H264 decode.

**Windows MSVC build of the main crate: works.** `cargo test --release` with
`RUSTUP_TOOLCHAIN=1.99.1-x86_64-pc-windows-msvc` built everything in 1 min 53 s and
passed the 5 tests; the binary (7.3 MB) runs (`gen`, `analyze`). Needed on the
machine: Visual Studio 2022 Build Tools (cl.exe 14.44), cmake and ninja on `PATH`
(here from `C:\Strawberry\c\bin`). Whether OpenH264 used nasm was not checked. The
`call` subcommand was not run on the host (no bridge there).

## Lines

| Part | Lines |
|------|------:|
| `src/main.rs` (client, signalling, send, receive, stats) | 609 |
| `src/keys.rs` | 403 |
| `src/jitter.rs` | 191 |
| `src/crypto.rs` | 185 |
| `src/video.rs` | 147 |
| `src/analyze.rs` | 97 |
| **Rust, main crate** | **1632** |
| `aec/src/main.rs` | 359 |
| `tools/scenario.mjs` | 276 |
| `tools/*.sh` | 37 |

## Commands

Run from `D:\BUILD\noxa` in Git Bash. Everything runs in one container built from
the relay spike's image.

```sh
# once: image (if missing), container, working copy of the repository, build tools
docker build -t relayspike-base rust/spikes/relay-rtc/docker
MSYS_NO_PATHCONV=1 docker run -d --name mediaspike-dev --shm-size=2g \
  -v D:/BUILD/noxa:/repo:ro -v D:/BUILD/noxa/rust/spikes/client-media:/spike \
  -v mediaspike-work:/work -v mediaspike-go:/go \
  -v mediaspike-cargo-target:/cargo-target -v mediaspike-cargo-reg:/opt/cargo/registry \
  relayspike-base sleep infinity
MSYS_NO_PATHCONV=1 docker exec mediaspike-dev sh /repo/rust/spikes/relay-rtc/tools/sync-repo.sh
MSYS_NO_PATHCONV=1 docker exec mediaspike-dev sh -c "apt-get update && apt-get install -y cmake nasm"

# unit tests (frame encryption against the LiveKit vectors, key engine, jitter buffer)
MSYS_NO_PATHCONV=1 docker exec -e NOXA_REPO=/repo -w /spike mediaspike-dev cargo test

# full scenario, results in rust/spikes/client-media/out/<name>/
MSYS_NO_PATHCONV=1 docker exec mediaspike-dev sh /spike/tools/run.sh vp8
MSYS_NO_PATHCONV=1 docker exec mediaspike-dev sh /spike/tools/run.sh h264

# analyse a recording by hand (seconds from, to)
MSYS_NO_PATHCONV=1 docker exec mediaspike-dev /cargo-target/release/client-media analyze /spike/out/vp8/A_mic.wav 10 20

# Windows host build and tests (no container)
cd rust/spikes/client-media
PATH="/c/Users/Daniel/.cargo/bin:/c/Strawberry/c/bin:$PATH" \
  RUSTUP_TOOLCHAIN=1.99.1-x86_64-pc-windows-msvc cargo test --release

# clean up
docker rm -f mediaspike-dev
docker volume rm mediaspike-work mediaspike-go mediaspike-cargo-target mediaspike-cargo-reg
```

One scenario run takes about 2.5 minutes. The Go test that carries the bridge ends
as FAILED afterwards because its own browser script never ran (a fake `node` parks
it); that is expected. Echo cancellation commands: `aec/RESULTS.md`.

## Faked or simplified

Environment and signals

- No devices. Audio in is a WAV file, audio out is a WAV file, video out is PNG files.
- Signals are synthetic: 1 kHz tone, 440/880 Hz bursts, a 660 Hz oscillator; no
  speech in the relay runs (speech only in the offline AEC test).
- Loopback network inside one container, one host candidate, no STUN, TURN or mDNS.
- One Chromium (Playwright headless shell 156, Linux). No Firefox, no Safari, no
  WebView2, no mobile client.
- Loss and reorder are the bridge's fixed patterns (every 10th, every 7th), not
  bursts, not delay variation.
- The Go test bridge stands in for the app's signalling: key controls travel as
  plain JSON through the bridge, not through the app's encrypted device channel.

Client

- One thread with 1 ms polling does network, crypto, decode and file writing;
  bridge HTTP calls block that thread.
- Jitter buffer: fixed 60 ms, mono, no drift correction, no time stretching, no DTX.
- Video: frames go out in arrival order, incomplete frames are given up after
  300 ms, no RTX, no reference tracking, no timing, no rendering.
- Only the microphone slot is sent. No video send, no screen audio.

Key engine (compared with `shared/media-keys.js`)

- The sender always makes fresh epochs; it never ratchets its own key.
- No per-recipient delivery tracking or retry, no removal deadline or pause logic.
- `expires_at` is not checked, no age limit for receive epochs, no bind fencing.
- The replay window is a plain set of the last 8192 IVs per slot and epoch.

Checks

- `getStats().totalAudioEnergy` read 0; the browser-side proof uses decrypt counters
  plus an analyser on the decoded track instead.
- Results differ between runs (see point 4); three runs are not statistics.
- Context7 had no entry for `rtc`; its API was read from the crate source in the
  cargo registry. Context7 was used for `ureq` only.

## Needs a real PC

Each item with a test a person can run later. Machine: Windows 11, real GPU,
headset and loudspeakers plus microphone, second machine or phone as the far end.
The targets are proposals, not requirements taken from the project.

1. **Capture and playback through WASAPI.**
   Build a small tool with `cpal` (or `wasapi`) that captures the default
   microphone and plays to the default output, both at 48 kHz through this
   spike's Opus path. Test: (a) 10 minutes loopback to a WAV, check for dropouts
   (count of 20 ms windows below -60 dBFS while a tone plays) and drift (length of
   recording vs wall clock; expect under 0.1 %); (b) unplug and replug the headset,
   change the default device, switch sample rate to 44.1 kHz in Windows settings:
   audio must continue within 1 s; (c) exclusive vs shared mode and Bluetooth
   headset (hands-free profile at 16 kHz).
2. **Real echo path.**
   Loudspeakers and open microphone, no headset. Far end plays speech
   (`tools/voices/*.wav`); record the microphone before and after `sonora`.
   Measure ERLE the same way as `aec/` (far-end-only stretch), target above 25 dB
   after 3 s; then double talk (a person speaks over it), judge by ear and by
   near-end level loss (target under 3 dB). Repeat at high loudspeaker volume
   (distortion) and after moving the microphone (path change, re-convergence
   under 2 s). Laptop built-in speakers are the hard case, test one.
3. **End-to-end latency.**
   Two PCs in a call through the real relay. Clap next to microphone A, record
   with a third device (phone) both the clap and loudspeaker B; read the distance
   in an audio editor. Target mouth-to-ear under 150 ms on LAN; compare with the
   current WebView client on the same machines. Repeat with 50 ms added delay and
   5 % loss (clumsy or `netem`).
4. **GPU / hardware video decode and render.**
   Receive 1080p30 screen share and 720p30 camera (VP8 and H264) from the current
   client. Measure CPU per stream with software decode (`vp8-decoder`, `openh264`)
   and with hardware decode (Media Foundation / D3D11VA through a binding to be
   chosen); measure frame drops and time from decode to screen in the chosen UI
   toolkit. Target: one 1080p30 stream under 15 % of one core with hardware
   decode, no visible tearing, 4 streams at once without drops.
5. **Camera and screen capture, encoding (video send).**
   Not in this spike. Test once built: Chromium receives and decrypts VP8 and
   H264 from the Rust client at 720p30; keyframe on PLI within 200 ms; bitrate
   follows a throttled link (1 Mbit/s cap) without freezing.
6. **Real network.**
   Call across NAT with STUN and TURN (UDP and TCP), Wi-Fi with real loss, a
   30-minute call for memory growth and drift, key rotation while people join
   and leave during speech (listen for clicks).
7. **Other clients.**
   Same call with the current desktop client (WebView2), Firefox and the mobile
   app, since only headless Chromium on Linux was tested.
8. **AEC extras** listed in `aec/RESULTS.md`: clock drift between capture and
   playback devices, AGC, real noise (keyboard, fan).

## Files

- `src/` main crate, `tools/` scripts, `aec/` echo cancellation project with its
  own `RESULTS.md`, `out/` results of the runs (ignored by git, about 140 MB;
  `aec/out/` about 118 MB).
- Nothing outside `rust/spikes/client-media/` was changed; no Go file and not
  `browser_e2ee.mjs`.
