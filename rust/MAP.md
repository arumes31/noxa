# Map of the rewrite

Every Go unit rust-anything 6.4.0 found (`analyze . --whole-app`), in import
order. Update the state in the same pull request that changes it. The
JavaScript units are added when phase 5 starts.

States: `todo`, `matches` (diff passes), `gated` (gate passes), `skip`, and
for lane C `golden (<n> lines)`: the Rust tests repeat the n lines Go printed
for the unit. That is weaker than `gated`: no canary shows that the check
can fail, the inputs are the ones the Go program lists and none are
generated, and there is no size rule. Whether the lines cover the unit is
judged by reading the Go program in `rust/golden/<unit>/`. A lane C unit
of which only a part is ported says `part (<n> lines): <what waits>`: the
same check for that part, and the unit is not done.

Lanes say how a unit is checked against Go. They come from running `bridge`
on every unit of waves 0 to 2 and from the unit's imports, not from reading
all of its code, so a lane can change when the unit is ported. `rust/BRIDGE.md`
has the exports that do not cross and the recipes. Waves 3 and later are not
sorted yet.

## How each lane is checked

- **A, crosses as is.** `rust-anything bridge` on the Go package. Every
  export crosses, or the ones that stay in Go are reached through ones that
  cross. Checked by `rust/tools/parity.sh`: record, build, diff, gate.
- **B, crosses through an adapter.** The exports use types the bridge cannot
  carry (`time.Time`, `netip.Addr`, keys, pointers, methods). A Go adapter in
  the verification crate's `testdata/` repeats every export with plain types
  and converts types only. For a type with methods the adapter takes a list
  of calls and returns the list of results. Then the same check as lane A.
  The unit's own package is fingerprinted and counted with the adapter.
- **C, stateful or bound to I/O.** Goroutines, sockets, files, a database,
  clocks, randomness, or a result that is correct without being the same
  bytes. No bridge. A Go program in `rust/golden/<unit>/` drives the
  original and prints its answers into a committed file,
  `rust/tools/golden.sh` prints them again and compares, and a Rust test
  repeats every line. The Go tests of the unit are ported as Rust tests.
  Where both sides produce data for the other (patches, encrypted records),
  each side reads what the other wrote. `rust/BRIDGE.md` has the rules.

A unit has one lane, the one its main work needs. A lane C unit whose pure
exports cross as they are can still get a verification crate for those
exports; `rust/BRIDGE.md` names them.

A unit stays at `matches` with a failing gate only by a decision of the
owner: a line in `rust/gate-open.txt` names the crate, the one check that
may fail, the ADR and everything the gate prints for that check.
`rust/tools/parity.sh` still runs the whole gate for it. It fails on any
other failing check, on any other text for the open check, on a gate that
does not print each of its 21 checks once and in order or prints another
line among them, on a gate that reports a difference, on an ADR whose
heading does not name the unit in backticks, and on a line whose gate
passes again. So far: `safecast-rs` (ADR-009).

## Known differences from Go

- `noxa-ntp`: for a time from 7 February 2036 06:28:16 UTC on, and for the
  last nanoseconds before it, where the seconds as a float are already
  2^32, Go's `ToNTP` gives a fraction of 0 on amd64 and of `0xFFFFFFFF` on
  arm64, and so the
  low 16 bits of `ToNTP32` are 0 on amd64 and `0xFFFF` on arm64. `ToTime32`
  answers the same on both, because it takes only the high 16 bits of the
  reference's seconds. Before 1900 both answer the same: the seconds wrap,
  and so does the fraction of a time that is not on a whole second (half a
  second before 1900 is 0 seconds and the fraction `0x80000001`).
  The Rust port gives the amd64 answer on every platform. Measured with Go
  1.27.5, arm64 under emulation.
- `noxa-ntp` takes and returns a time as Unix nanoseconds in an `i64`. That
  loses nothing: Go reads the time only through `UnixNano()`, so for Go's
  zero time and for a time outside the years 1678 to 2262 the caller passes
  what `UnixNano()` gives, and Go answers the same for
  `time.Unix(0, t.UnixNano())` as for `t` (measured). `ToTime` and
  `ToTime32` only return times from 1900 to 2036.
- `noxa-keyframe`: the gate has no lock of its own: `allow` takes
  `&mut self`. The time is `noxa-gocompat-time`'s `Time`, which holds every
  `time.Time` without a monotonic clock reading, Go's zero time too.
- `noxa-netguard`: Rust's `IpAddr` has no zone and no invalid value. The
  zone of an address is a second argument of `public_in_zone`; `public` is
  the same without a zone. Go's zero `netip.Addr`, which is not public,
  cannot be passed.
- `noxa-cc`: `FeedbackAdapter` has no lock of its own: `on_sent` takes
  `&mut self`. `on_sent` takes the id of the TWCC header extension as
  `Option<u8>` where Go takes an attribute map; a Go attribute that is not
  a `uint8` is `None`. The two feedback methods do not take the time that
  Go ignores. The RTP header and the RTCP packets are structs of the crate
  with the fields the unit reads, not pion's types; a chunk of a kind the
  unit does not know is `PacketStatusChunk::Unknown` and a nil delta is
  `None`. The size of a packet is an `i64` where Go has `int`: the port
  answers like Go on a 64-bit platform, where the sum of the sizes wraps at
  64 bits. `FeedbackAdapter` has
  `new` and no `Default`, as Go's zero value has no history and panics.
- `noxa-gocompat-base64`: `decode_std_strict` returns the error alone where
  Go also returns the bytes decoded before it (`"AAAA!"`: 3 bytes and
  `CorruptInputError(4)`). No ported caller reads those bytes.

- `noxa-tlscert`: a certificate it makes has the same fields as Go's and
  its three extensions in another order (names, key usage, extended key
  usage; Go: key usage, extended key usage, names). The key exchange groups
  are Go's three in Go's order. A client of rustls sends them in that
  order; a Go client sends its groups in an order of crypto/tls, whatever
  its list says (for these three it is the same order). Error
  texts are Go's where the package or the port's copy of `tls.X509KeyPair`
  decides; the texts of the system and of the certificate and key parsers
  are the libraries'. Base64 in a PEM file is read strictly, where Go takes
  a last character with unused bits set. Host names are `&str`.
- `noxa-speechnames`: a nickname is bytes, the service needs a tokio
  runtime, a synthesizer is asynchronous and is stopped by dropping its
  future where Go cancels a context, and Go's nil `*Service` is an
  `Option` that is `None`. The pronunciation list is read by `serde_json`,
  which refuses a `\ud800` escape without its other half (Go reads it as
  U+FFFD); such a list is ignored whole. The mastering multiplies and adds
  in separate steps on every platform, as Go does on amd64; Go on arm64
  may fuse them (not measured). An ffmpeg found through a relative entry
  of `PATH` is refused with the text for "not found".

## Verification crates

| Crate | Go unit | Product crate | Cases | State |
| --- | --- | --- | ---: | --- |
| `ntp-rs` | `internal/mediacc/ntp/` through `rust/ntp-rs/testdata/ntp/` | `noxa-ntp` | 341 | gated |
| `safecast-rs` | `internal/safecast/` | `noxa-safecast` | 342 | matches; gate open: error cases, ADR-009 |
| `keyframe-rs` | `internal/mediacc/keyframe/` through `rust/keyframe-rs/testdata/keyframe/` | `noxa-keyframe` | 521 | gated |
| `netguard-rs` | `internal/netguard/` through `rust/netguard-rs/testdata/netguard/` | `noxa-netguard` | 550 | gated |
| `cc-rs` | `internal/mediacc/cc/` through `rust/cc-rs/testdata/cc/` | `noxa-cc` | 149 | gated |
| `updatemanifest-rs` | `internal/updatemanifest/` | `noxa-update` | 350 | gated; size allowed up to 13x by ADR-008 |

## Units

| Wave | Unit | Lines | Lane | State |
| ---: | --- | ---: | :-: | --- |
| 0 | `client/internal/wintoast/` | 26 | C | todo |
| 0 | `client/third_party/go-webview2/pkg/edge/` | 1295 | - | skip: not needed, no WebView2 (ADR-001) |
| 0 | `cmd/fuzzdiscover/` | 240 | - | skip: Go test tooling, dropped with Go |
| 0 | `internal/authorization/` | 1752 | B | todo |
| 0 | `internal/chatcrypto/` | 202 | C | todo |
| 0 | `internal/defaultavatars/` | 18 | C | golden (555 lines) |
| 0 | `internal/e2ee/` | 219 | B | todo |
| 0 | `internal/e2ee/olmdir/` | 309 | B | todo |
| 0 | `internal/e2ee/ratchet/` | 174 | C | todo |
| 0 | `internal/framecrypt/` | 349 | B | todo |
| 0 | `internal/logging/` | 31 | C | part (1084 lines): the console lines of development mode wait. Known differences: no stack trace from error on; the caller is the Rust source position; no events above error (dpanic, panic, fatal); only the field kinds of `tracing`; `Debug` values are written as text (`rust/BRIDGE.md`) |
| 0 | `internal/mediacc/keyframe/` | 43 | B | gated (`keyframe-rs`, through an adapter) |
| 0 | `internal/mediacc/ntp/` | 24 | B | gated (`ntp-rs`, through an adapter) |
| 0 | `internal/mediacc/sim/` | 1 | - | skip: test helper |
| 0 | `internal/netguard/` | 26 | B | gated (`netguard-rs`, through an adapter) |
| 0 | `internal/quicconn/` | 60 | C | todo |
| 0 | `internal/retention/` | 38 | C | part (16 lines): the rounds after a tick are checked in Rust only; API provisional (a thread): moves to tokio when the unit is completed (ADR-012) |
| 0 | `internal/rules/` | 96 | C | part (102 lines): the SQL of the acceptance table waits for the store; API provisional (synchronous traits, no cancellation): moves to tokio and async traits when the unit is completed (ADR-012) |
| 0 | `internal/safecast/` | 56 | A | matches (`safecast-rs`); gate open: error cases, ADR-009 |
| 0 | `internal/speechnames/` | 505 | C | part (2224 lines): `NewEngine` with the voice of the server image (only there is the blended style checked) and `Open` wait for that image |
| 0 | `internal/state/` | 855 | C | todo |
| 0 | `internal/tlscert/` | 256 | C | golden (158 lines) |
| 0 | `internal/traffic/` | 306 | C | todo |
| 0 | `internal/updatemanifest/` | 89 | A | gated (`updatemanifest-rs`) |
| 0 | `internal/updatepatch/` | 61 | C | golden (99 lines) |
| 0 | `internal/version/` | 682 | C | part (9345 lines): Current, Detect and NextRelease wait for the build of the binaries |
| 0 | `internal/webrtc/nackgen/` | 289 | C | todo; an adapter cannot drive it (`rust/BRIDGE.md`) |
| 0 | `v1/` | 9446 | - | skip: generated from `proto/`, not ported |
| 1 | `client/internal/nativecapture/` | 453 | C | todo |
| 1 | `cmd/mkpatch/` | 49 | C | todo |
| 1 | `cmd/signrelease/` | 171 | C | todo |
| 1 | `cmd/version/` | 287 | C | todo |
| 1 | `internal/broadcast/` | 466 | C | todo |
| 1 | `internal/config/` | 1150 | C | todo |
| 1 | `internal/e2ee/admission/` | 562 | B | todo |
| 1 | `internal/health/` | 271 | C | todo |
| 1 | `internal/mediacc/cc/` | 268 | B | gated (`cc-rs`, through an adapter) |
| 1 | `internal/webpush/` | 375 | C | todo |
| 2 | `internal/e2ee/durable/` | 2149 | C | todo |
| 2 | `internal/integrationevents/` | 136 | C | todo |
| 2 | `internal/mediacc/gcc/` | 1513 | C | todo |
| 2 | `internal/netproto/` | 4277 | B | todo |
| 3 | `cmd/e2e/` | 2538 | - | todo |
| 3 | `cmd/loadtest/` | 1064 | - | todo |
| 3 | `internal/botvoice/` | 214 | - | todo |
| 3 | `internal/connectionbenchmark/` | 627 | - | todo |
| 3 | `internal/devicetrust/` | 179 | - | todo |
| 3 | `internal/linkpreview/` | 879 | - | todo |
| 3 | `internal/metrics/` | 479 | - | todo |
| 3 | `internal/nativesender/` | 495 | - | todo |
| 3 | `internal/nativesender/sendertest/` | 194 | - | todo |
| 3 | `internal/web/` | 427 | - | todo |
| 3 | `internal/webrtc/` | 13709 | - | todo |
| 4 | `internal/recorder/` | 2672 | - | todo |
| 4 | `internal/store/` | 9287 | - | todo |
| 5 | `cmd/migrate/` | 94 | - | todo |
| 5 | `cmd/role-setup/` | 173 | - | todo |
| 5 | `internal/auth/` | 1290 | - | todo |
| 5 | `internal/channels/` | 662 | - | todo |
| 6 | `cmd/adduser/` | 154 | - | todo |
| 6 | `internal/deviceproof/` | 211 | - | todo |
| 6 | `internal/eventbus/` | 775 | - | todo |
| 6 | `internal/filetransfer/` | 3157 | - | todo |
| 6 | `internal/turn/` | 875 | - | todo |
| 7 | `client/` | 30658 | - | todo |
| 7 | `internal/query/` | 2160 | - | todo |
| 7 | `internal/server/` | 23231 | - | todo |
| 8 | `internal/grpcserver/` | 2415 | - | todo |
| 9 | `cmd/server/` | 1241 | - | todo |
