# Map of the rewrite

Every Go unit rust-anything 6.4.0 found (`analyze . --whole-app`), in import
order. Update the state in the same pull request that changes it. The
JavaScript units are added when phase 5 starts.

States: `todo`, `matches` (diff passes), `gated` (gate passes), `skip`.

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
  bytes. No bridge. A Go program run against the original prints expected
  values into a committed file, `rust/tools/parity.sh` prints them again and
  compares, and Rust tests read the file. The Go tests of the unit are
  ported as Rust tests. Where both sides produce data for the other
  (patches, encrypted records), each side reads what the other wrote.

A unit has one lane, the one its main work needs. A lane C unit whose pure
exports cross as they are can still get a verification crate for those
exports; `rust/BRIDGE.md` names them.

A unit stays at `matches` with a failing gate only by a decision of the
owner: a line in `rust/gate-open.txt` names the crate, the one check that
may fail, the ADR and what the gate names under that check.
`rust/tools/parity.sh` still runs the whole gate for it and fails on any
other failing check, on any other detail, on a missing ADR and on a line
whose gate passes again. So far: `safecast-rs` (ADR-009).

## Known differences from Go

- `noxa-ntp`: for a time from 7 February 2036 06:28:16 UTC on, Go's `ToNTP`
  gives a fraction of 0 on amd64 and of `0xFFFFFFFF` on arm64. The Rust port
  gives the amd64 answer on every platform.
- `noxa-keyframe`: `FeedbackGate::allow` takes the time as Unix nanoseconds.
  Go's zero `time.Time` and times outside the years 1678 to 2262 cannot be
  passed. In Go a gate that forwarded a request at the zero time counts as
  one that never forwarded any; Rust has no such time. The gate has no lock
  of its own: `allow` takes `&mut self`.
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
  `None`.
- `noxa-authorization` (on the branch `rust-laneb-3-blocked-authorization`
  only): a list is never nil. Go's `Authority` compares the policy of the
  storage with `reflect.DeepEqual`, so the same policy with a nil list in
  place of an empty one is reconciled again; Rust compares with `==` and
  does not. A capability, an effect and a kind of change are types that
  hold any text, as in Go, so that a text the catalog does not know gets
  Go's error. A name is a `String`: text that is not UTF-8 cannot be
  passed. The context is the trait `Context` with one method, `check`; a
  commit and its reconciliation get a context of the crate with Go's 15
  seconds. `RoleEvaluator::policy` lends the policy where Go copies it, and
  `RoleIconImage` is `Option::unwrap_or_default`. There is no nil backend,
  callback or evaluator and no zero `Authority`; a closed `Authority` is
  the nearest state. `commit` answers a `CommitError`, which can carry the
  policy the database holds, where Go returns a policy and an error.
  Benchmarks are not ported.

## Verification crates

| Crate | Go unit | Product crate | Cases | State |
| --- | --- | --- | ---: | --- |
| `ntp-rs` | `internal/mediacc/ntp/` through `rust/ntp-rs/testdata/ntp/` | `noxa-ntp` | 322 | gated |
| `safecast-rs` | `internal/safecast/` | `noxa-safecast` | 342 | matches; gate open: error cases, ADR-009 |
| `keyframe-rs` | `internal/mediacc/keyframe/` through `rust/keyframe-rs/testdata/keyframe/` | `noxa-keyframe` | 385 | gated |
| `netguard-rs` | `internal/netguard/` through `rust/netguard-rs/testdata/netguard/` | `noxa-netguard` | 548 | gated |
| `cc-rs` | `internal/mediacc/cc/` through `rust/cc-rs/testdata/cc/` | `noxa-cc` | 146 | gated |
| `authorization-rs` | `internal/authorization/` through `rust/authorization-rs/testdata/authorization/` | `noxa-authorization` | 12740 | matches; the gate fails `literals` and nothing else, no decision (`rust/BRIDGE.md`). Of the 2169 generated inputs 1958 fail in Go, most on a policy that is not valid: the decisions rest on the 10571 own inputs |
| `updatemanifest-rs` | `internal/updatemanifest/` | `noxa-update` | 350 | gated; size allowed up to 13x by ADR-008 |

## Units

| Wave | Unit | Lines | Lane | State |
| ---: | --- | ---: | :-: | --- |
| 0 | `client/internal/wintoast/` | 26 | C | todo |
| 0 | `client/third_party/go-webview2/pkg/edge/` | 1295 | - | skip: not needed, no WebView2 (ADR-001) |
| 0 | `cmd/fuzzdiscover/` | 240 | - | skip: Go test tooling, dropped with Go |
| 0 | `internal/authorization/` | 1752 | C | todo; the port on branch `rust-laneb-3-blocked-authorization` matches 12740 cases through an adapter and fails the gate's `literals` check, which an adapter unit that returns the package's constant texts cannot pass (`rust/BRIDGE.md`) |
| 0 | `internal/chatcrypto/` | 202 | C | todo |
| 0 | `internal/defaultavatars/` | 18 | C | todo |
| 0 | `internal/e2ee/` | 219 | B | todo |
| 0 | `internal/e2ee/olmdir/` | 309 | B | todo |
| 0 | `internal/e2ee/ratchet/` | 174 | C | todo |
| 0 | `internal/framecrypt/` | 349 | B | todo |
| 0 | `internal/logging/` | 31 | C | todo |
| 0 | `internal/mediacc/keyframe/` | 43 | B | gated (`keyframe-rs`, through an adapter) |
| 0 | `internal/mediacc/ntp/` | 24 | B | gated (`ntp-rs`, through an adapter) |
| 0 | `internal/mediacc/sim/` | 1 | - | skip: test helper |
| 0 | `internal/netguard/` | 26 | B | gated (`netguard-rs`, through an adapter) |
| 0 | `internal/quicconn/` | 60 | C | todo |
| 0 | `internal/retention/` | 38 | C | todo |
| 0 | `internal/rules/` | 96 | C | todo |
| 0 | `internal/safecast/` | 56 | A | matches (`safecast-rs`); gate open: error cases, ADR-009 |
| 0 | `internal/speechnames/` | 505 | C | todo |
| 0 | `internal/state/` | 855 | C | todo |
| 0 | `internal/tlscert/` | 256 | C | todo |
| 0 | `internal/traffic/` | 306 | C | todo |
| 0 | `internal/updatemanifest/` | 89 | A | gated (`updatemanifest-rs`) |
| 0 | `internal/updatepatch/` | 61 | C | todo |
| 0 | `internal/version/` | 682 | C | todo |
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
| 2 | `internal/netproto/` | 4277 | C | todo; nothing ported, decided by reading, the pure file groups not tried: constant names and limits (`literals`), `encoding/json` over 264 structs, and it imports units that are not ported (`rust/BRIDGE.md`) |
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
