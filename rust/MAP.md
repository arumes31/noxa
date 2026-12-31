# Map of the Rust workspace

> **Cutover complete (Wave C3):** The Go server, Go operator CLIs, Go/Wails
> desktop client, and the 12 temporary Go-cgo parity harnesses (`rust/*-rs`)
> have been removed. `rust/` is now the sole implementation of the noXa server,
> operator tools, release tools, and native Windows desktop client
> (`noxa-client` via `egui`/`eframe` + `noxa-client-win32`). Committed golden
> fixtures under `rust/golden/*/golden.txt` and crate-local `constants.txt`
> proofs remain in place as regression tests.

Historical rewrite map (every Go unit originally analyzed before the Rust cutover):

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

A unit has one lane, the one its main work needs. A lane C unit gets no
verification crate for its pure exports: its golden check covers them
(`rust/BRIDGE.md`).

A unit stays at `matches` with a failing gate only by a decision of the
owner: a line in `rust/gate-open.txt` names the crate, the one check that
may fail, the ADR and everything the gate prints for that check.
`rust/tools/parity.sh` still runs the whole gate for it. It fails on any
other failing check, on any other text for the open check, on a gate that
does not print each of its 21 checks once and in order or prints another
line among them, on a gate that reports a difference, on an ADR whose
heading does not name the Go package in backticks (`internal/<path>/`),
and on a line whose gate
passes again. A crate that checks through an adapter is named in its ADR
by the Go package the adapter wraps. A crate whose open check is
`literals` must have a constants proof (`proof/constants.go`,
`proof/constants.txt`). So far: `safecast-rs` (ADR-009),
`authorization-rs` (ADR-010), `olmdir-rs` (ADR-011), `admission-rs`
(ADR-014).

One case the owner decided in advance (ADR-013): a unit that is checked
through an adapter and fails only `literals`, on constants of the Go
package the adapter wraps, is listed without asking again, with an ADR of
its own and a constants proof of its own that covers every flagged value
or explains it one by one. Another failing check, a value from outside the
package and a size failure still go to the owner.

On every crate, open or not, the script also wants the 21 checks printed
once, in the gate's order and none after its end, with `behavior`,
`recording`, `coverage` and `api` as `pass`. No check may be `warn`. A
check may be `skip` only with the text the script holds for it: `tests`,
`side effects` and `held-out`, which the tool does not do for Go. Every
verification crate runs `canary`.
`recorded-from.json` must be unchanged after recording, but for the digest
of the rust-anything binary, which differs between two builds of the same
release: it holds the fingerprints of the Go sources and the list of
exports, so a new export or a changed source fails the run even when
every answer is the same. It also fails when a product crate turns on the
feature `deterministic-for-parity` outside a dev-dependency.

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
  `time.Time` without a monotonic clock reading, Go's zero time too. Go's
  callers pass `time.Now()`, which carries a monotonic reading, so Go's
  `Sub` between two such times is not moved by a step of the wall clock.
  `Time` has no such reading: the Rust caller must pass times that come
  from a monotonic clock (one wall-clock time taken at start plus the
  monotonic time elapsed since), or a clock step shortens or lengthens the
  allowance.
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
- `noxa-framecrypt`: there is no `Encryptor` but the one `new` makes. Go's
  zero `Encryptor{}` and a nil `*Encryptor` panic on first use, and the Rust
  type has no `Default`. A nil slice and an empty one are the same slice in
  Rust; Go treats them alike in this unit, and both are recorded.
- `noxa-chatcrypto`: there is no ring but a loaded one; Go's zero
  `KEKRing{}` (the only ring for which `Wrap` fails) cannot be made in Rust.
  `KekRing::ids` returns the ids in ascending order; in Go the order is
  not specified (map order, which changes from call to call), and the
  adapter sorts Go's answer before it is compared. Go's error "chat master
  key ring is empty" is not reachable, because no ring is loaded without a
  key. Where an error of the key file quotes the operating system, the
  wording is Rust's (`No such file or directory (os error 2)`), not Go's
  (`open <path>: no such file or directory`). Where the operating system
  gives no random numbers, `wrap` and `load_kek_ring` return Go's errors
  ("generating wrap nonce: ...", "generating chat master key: ..."); Go
  1.27 itself never returns them, because its `crypto/rand.Read` ends the
  program instead. That is also why the adapter's reader yields zeros after
  the given bytes and no recorded case fails there; a test of the crate
  does. The key file: a failing close of the staging file is not reported
  (Rust's standard library does not return it; the file is synced before),
  and the directory of the key path is cleaned as Go's `filepath.Dir` does
  on Unix only (on Windows it is the parent as Rust sees it, and a
  directory is opened as Go opens it; that code compiles for Windows and
  has not been run there).
- `noxa-e2ee`: `new_pre_key_bundle` returns an error for a signing key
  whose public half is not a curve point; Go signs with it and makes a
  signature that nothing verifies. It takes the key as 64 bytes by type; Go
  panics on another length. `sign_key_record` has no difference: Go refuses
  such keys too. `generate_x25519` is not compared with Go, because Go's
  `crypto/ecdh` ignores the reader it is given; a test checks it against
  RFC 7748. A text that is not valid UTF-8 (a unique id, a conversation or
  file name) is a Go string and not a Rust `&str`, and JSON cannot carry it
  over the bridge: Go hashes or refuses its bytes, Rust cannot be given it.
  A nil slice and an empty one are the same `Vec` in Rust; where Go answers
  nil (an empty file chunk, a bundle made from a key pair without a public
  key) the Rust value is empty. A pre-key bundle has no JSON form in Go or
  in Rust. A key record counts in Go only when it is the exact text Go
  writes for it, so whatever `encoding/json` reads besides (a null, a list
  of numbers for the bytes, `\r` or `\n` or left-over bits in the base64)
  is refused by both (recorded). A key record is signed over the JSON text
  of its unique id, and the port writes that text as Go 1.27.5 does
  (measured and recorded): U+0008 and U+000C as `\b` and `\f`. Go before
  1.22 wrote `\u0008` and `\u000c`. A record that a client built with such
  a Go signed for a unique id with one of these two characters does not
  verify, in Go 1.22 and later as in the port, and a record written with
  other escapes than Go's is refused by both (recorded). No other
  character is affected.
- `noxa-gocompat-ed25519`: `verify` answers false for a public key that is
  not 32 bytes, where Go panics. `sign` returns nothing for a private key
  whose public half is not a curve point, where Go signs and makes a
  signature that nothing verifies. Everything else is Go's answer, checked
  against `tests/vectors.txt`, which `gen/vectors.go` prints from Go.
- The functions that take the random bytes from the caller
  (`Encryptor::with_random`, `deterministic::wrap` and
  `deterministic::load_kek_ring` of `noxa-chatcrypto`,
  `encrypt_file_chunk_with`, `generate_x25519_with`) do not exist in Go.
  They are compiled only with the feature `deterministic-for-parity`, which
  the verification crates and the crates' own tests turn on and no product
  crate may.
- `noxa-olmdir`:
  `Bundle::sign` and `Reset::sign` return an error for a signing key whose
  public half is not a curve point; Go signs with it and makes a signature
  that nothing verifies. The time is Unix seconds, which is all Go reads of
  its `time.Time` (the zero time is -62135596800, recorded). A text that is
  not valid UTF-8 cannot be given to Rust; Go refuses it. `fetch` of
  `verify_reset_chain` returns a page or an error; Go's can return both
  (the page is ignored) and can be nil (a panic). A nil page and an empty
  one are the same in Rust; Go only loops over it. With an error Go's
  `VerifyResetChain` also returns the pin it was given and no passed pins,
  and the adapter the list of fetches so far; the port returns the error
  alone, and a value next to an error is outside what the bridge compares
  (`rust/BRIDGE.md`). The one Go caller (`client/ratchet_trust.go`) returns
  on the error and reads neither. No export has an `int`,
  so a 32-bit Go answers the same.
  The JSON form (`Key`, `Bundle`, `Reset`, `ResetReceipt`, `ResetPin`) is
  serde's with a custom Go-compatible object visitor, made to read and write
  like `encoding/json` of Go 1.27.5 where that was measured: top-level `null`
  produces the zero value; JSON arrays (`[]`) are refused as structs; field
  names match case-insensitively (Go `EqualFold`); duplicate keys apply in
  order with `null` leaving scalar fields intact; a signature is base64 in
  which `\r` and `\n` are skipped and bits left over in the last character
  are dropped, or a list of numbers; a zero list and a zero signature are
  written as null. The package itself reads and writes no JSON, so this does
  not cross the bridge: `rust/olmdir-rs/proof/constants.go` prints what Go
  answers for 75 texts, and a test of the crate compares. For 7 of them the
  crate answers otherwise (all strictly narrower than or equal in safety to
  Go; none looser), and the test holds its answer for each:
  it refuses `-0` for an integer (Go: 0) and a text with half of a surrogate
  pair (Go: U+FFFD);
  it writes an empty list and an empty signature as null, where Go writes
  `[]` and `""` for one that is empty and not nil, which Go has after
  reading `[]`, `""` or a list without numbers;
  and it writes `<`, `>`, `&`, U+2028 and U+2029 as they are, where Go
  writes `\u003c` and so on. Nothing is signed over this JSON: the
  transcript does not depend on it. Moving `noxa-olmdir` onto
  `noxa-gocompat-json` directly requires an owner `ADR-004` size exception
  for `olmdir-rs` (currently 812/1478 lines; `noxa-gocompat-json` +
  `noxa-gocompat-strconv` add ~1,680 counted lines).
- `noxa-authorization`: a list is never nil. Go's `Authority` compares the
  policy of the storage with `reflect.DeepEqual`, so the same policy with
  a nil list in place of an empty one, or the other way round, is
  reconciled once more by `RefreshIfChanged` (measured in Go: one more
  call of the reconciliation); Rust compares with `==` and does not. A
  capability, an effect and a kind of change are types that hold any
  text, as in Go, so that a text the catalog does not know gets Go's
  error. A name is a `String`: text that is not UTF-8 cannot be passed.
  The context is the trait `Context` with one method, `check`; a commit
  and its reconciliation get a context of the crate with Go's 15 seconds.
  `RoleEvaluator::policy` lends the policy where Go copies it, and
  `RoleIconImage` is `Option::unwrap_or_default`. The position of a
  role, the answer of `highest_role` and the limit of `bounded_policy` are
  `i64` where Go has `int`: the port answers like Go on a 64-bit platform,
  and the recording is from amd64. The JSON form of the wire and policy
  types (`CapabilityInfo` serialize-only, plus `Role`, `RoleMember`,
  `RoleOverride`, `ChannelPolicy`, `RolePolicy`, `RoleDecision`,
  `RoleChange`, `ChannelTreeChange`, `AccessImpactChange`,
  `MemberAccessImpact`, `RoleAccessImpact`, `ChannelAccessImpact`,
  `RoleAppearance`, `MemberQuery`, `MemberIdentity`, `MemberPage`) is
  serde's, matching Go's JSON tags, `omitempty`, `json:"-"` and `null`-is-zero
  semantics, checked against Go-printed vectors in
  `rust/authorization-rs/proof/constants.txt` (same serde differences as
  `noxa-olmdir`: empty slices on `Role`/`RoleMember`/`ChannelPolicy`/`RolePolicy`/`RoleChange`
  write `null`, while empty slices on `MemberAccessImpact`/`RoleAccessImpact`/`ChannelAccessImpact`/`MemberPage`/`MemberIdentity`
  always write `[]` to match Go's runtime constructors and frontend `Array.isArray` checks;
  top-level `null`, `-0`, duplicate object keys, lone UTF-16 surrogates, and
  `RoleDecision` with missing/null/unknown `Reason` are refused; field names
  are case-sensitive; `<`/`>`/`&`/U+2028/U+2029 are written unescaped; arrays
  decode as tuple structs). There is no nil backend,
  callback or evaluator and no zero `Authority`; a closed `Authority` is
  the nearest state. `commit` answers a `CommitError`, which can carry the
  policy the database holds, where Go returns a policy and an error.
  A `commit` that panics closes the authority until a `reload` succeeds,
  as an ambiguous commit error does, and the panic goes on to the caller.
  Go (measured, 1.27.5) releases the locks and keeps the evaluator: when
  the caller recovers, protected operations go on with the grants from
  before the commit, also when the commit had saved a revocation. The port
  is stricter on purpose. A panic before `commit` (in `validate`) changes
  nothing in either.
  Benchmarks are not ported.
- `noxa-admission`: a text that is not valid UTF-8 (a principal, a device,
  an id) is a Go string and not a Rust `String`, and JSON cannot carry it
  over the bridge; Go refuses it in `Validate` and writes U+FFFD for its
  bytes elsewhere. Bodies, envelopes, parts and the plaintext of a payload
  cross with any bytes. Nil stays apart from empty only for the body of
  `SealPayload` and the envelope of a copy; a nil part, control body or
  plaintext is the empty one here (Go's plaintext is a string, which has
  no nil). `freeze` takes `&mut Manifest`; Go refuses a nil pointer. `decode`
  takes its limit as `usize`; Go's is an `int`, and a negative one refuses
  every input (recorded: the bridge gives the port 0 there, which refuses
  the same inputs). `decode` fills the types of this wire (`Manifest`,
  `Vec<Copy>`, `Receipt`, `PayloadContext`, `Envelope`, or a type declared
  with `decode_struct!`); Go's takes any pointer, writes into the value
  that is already there and leaves it partly written when it fails, where
  the port starts from an empty value and returns none with an error (the
  package itself only decodes into empty values and drops them on an
  error). A nil slice and an empty
  one are the same `Vec`: Go decodes `[]` to an empty slice and `null` to
  nil, and the bridge answers both as nil. Go's `int` is `i64` here (the
  length of a part). The sums `now + MaxControlTTL + ControlClockSkew`
  wrap as Go's do (recorded up to the ends of `int64`). An error is Go's
  text: "invalid Olm admission", or the text of `encoding/json` where
  `SealPayload` and the last part of `Freeze` return that error. The port
  answers `Error::Invalid` where Go's error is `ErrInvalid`; over the
  bridge only the text crosses. `RATCHET_VERSION`, `MAX_PLAINTEXT`,
  `Binding` and `Envelope` are re-exported from `noxa-e2ee-ratchet`, and
  `TestMaxControlEnvelopeFitsCap` is ported in `tests/admission.rs`. Who
  has sent an attempt before (replay) is not in this package; it is in
  `internal/e2ee/durable` and the server.
- `noxa-gocompat-json`: `encoding/json` as Go 1.27.5 builds it (on
  `encoding/json/v2` and `jsontext`, with the old behaviour), for what the
  admission wire uses and no more: reading tokens, `Valid`, `Compact`,
  writing a `RawMessage` and a string, and decoding strings, integers,
  booleans, slices (`Vec<T>`, and `Slice<T>` when capacity reuse across
  repeated decodes is needed), raw values and structs that refuse unknown
  names (matching exact names first and then Unicode simple case-folded
  names as in Go). The error texts and the limit of 10000 nested values are
  that version's (measured, and recorded through `SealPayload` and
  `Freeze`). Floats, maps, interfaces, the options of a `Decoder` and
  `Marshal` of a whole value are not there.
  Open: `noxa-olmdir` (serde with Go-compatible object visitor: 7 strictly
  narrower/serialization differences remain, down from 14, with JSON arrays
  now refused as structs) and `noxa-e2ee` (its own `go_json_string`) cannot
  depend on `noxa-gocompat-json` until `olmdir-rs` and `e2ee-rs` receive
  owner `ADR-004` size exceptions (`rust/BRIDGE.md`, "One `encoding/json`
  for every ported type").
- `noxa-logging`: no stack trace from warn (development) or error
  (production) on; the caller is the Rust source position; no events above
  error (`dpanic`, `panic`, `fatal`); only the field kinds of `tracing`;
  `Debug` values are written as text (`rust/BRIDGE.md`); development
  console timestamps default to UTC (`Z`) unless a fixed timezone offset
  is configured via `with_offset`.

- `noxa-quicconn`: wraps `quinn 0.11` (`quinn-proto 0.11.19+`, `rustls-aws-lc-rs`,
  zero `ring` on all native targets per ADR-012/ADR-015) as a Tokio
  `AsyncRead` + `AsyncWrite` stream (`QuicConn`) with `ALPN = "noxa-control/1"`,
  500 ms close linger (`CLOSE_LINGER`) on explicit `close()` and on `Drop`,
  idempotent `close()`, `io::ErrorKind::NotConnected` after local close, and
  dynamic `remote_addr()` across QUIC path migration. Wired into `noxa-server`
  (`TcpServer::bind_quic_endpoint`, `run_quic_listener`, `serve_quic`,
  `quic_addr`, `quic_port_shared`, QUIC Retry source-address validation,
  shared pre-auth caps & auth deadline, `"quic"` transport label) and
  `noxa-cmd-server` alongside TCP TLS 1.3.
- `noxa-tlscert`: a certificate it makes has the same fields as Go's and
  its three extensions in another order (names, key usage, extended key
  usage; Go: key usage, extended key usage, names). The key exchange groups
  are Go's three in Go's order. A client of rustls sends them in that
  order; a Go client sends its groups in an order of crypto/tls, whatever
  its list says (for these three it is the same order). Error
  texts are Go's where the package or the port's copy of `tls.X509KeyPair`
  decides; the texts of the system and of the certificate and key parsers
  are the libraries'. What Go's `x509.ParseCertificate` checks in the version,
  serial number, signature algorithms, public key and repeated extensions
  the port checks itself with Go's texts; the rest is x509-parser's (not
  compared), and its leaf exposes extensions of a version 1 or 2
  certificate and rejects malformed `[1]`/`[2]`/`[3]` fields on them, which
  Go skips. `ensure()` loads only keys `aws-lc-rs` signs with (P-256/P-384/P-521,
  Ed25519, RSA 2048–8192 bits), rejecting matching P-224 or RSA <2048/>8192
  pairs that Go's `tls.X509KeyPair` accepts. A P-256 coordinate not below p has Go's
  text of amd64/arm64. Base64 in a PEM file is read strictly, where Go takes
  a last character with unused bits set. Host names are `&str`.
- `noxa-speechnames`: a nickname is bytes, the service needs a tokio
  runtime, a synthesizer is asynchronous and is stopped by dropping its
  future where Go cancels a context, and Go's nil `*Service` is an
  `Option` that is `None`. The pronunciation list is read by `serde_json`,
  which refuses a `\ud800` escape without its other half (Go reads it as
  U+FFFD); such a list is ignored whole. The mastering multiplies and adds
  in separate steps on every platform, as Go does on amd64; Go on arm64
  may fuse them (not measured). An ffmpeg found through a relative entry
  of `PATH` is refused with the text for "not found". On Windows ffmpeg is
  looked up with `PATHEXT` as `exec.LookPath` (compiled, not run on
  Windows), without Go's look into the current folder (`ErrDot`).
- `noxa-traffic`: `Recorder` runs on tokio (`Store` returns pinned futures;
  dropping a `flush` future cancels waiting on the flush gate where Go
  cancels a `context.Context`). A nil `*Counter` is `Option<Arc<Counter>>`
  that is `None`. `CountedIo` wraps sync `Read`/`Write` and tokio
  `AsyncRead`/`AsyncWrite` (partial progress on error is counted on async
  reads only where `ReadBuf` advances; standard `io::Read::read` returns
  `Result<usize>` without bytes on `Err`). `Summary` and `Counts` match Go's
  JSON wire names (`in_bytes`, `out_bytes`, `days_7`, `days_30`, `all_time`,
  etc.) via `serde_json`.
- `noxa-webrtc-nackgen`: exposes the receive log, RFC 4585 NACK pair
  packing and `Generator::collect` directly without Pion's `interceptor`
  wrapper or background goroutine ticker (the media relay drives `collect`
  on its own timer). `collect` returns packets ordered by `media_ssrc`
  (`BTreeMap`), whereas Go iterates a map in unspecified order.
- `noxa-e2ee-ratchet`: runs pinned `vodozemac = "=0.11.2"` natively in-process
  without wazero/WASM (the byte-checked `internal/e2ee/ratchet/rust` stays
  untouched until Go is removed, ADR-003). The 2-slot concurrency cap and
  input/output size limits are enforced directly; the 5-second WASM timeout
  and 64 MiB linear-memory cap do not apply. Interoperability with Go's
  `core.wasm` is verified both ways via `testdata/interop-vector.json` and
  `golden.sh -verify`. `Envelope.message` uses `noxa_gocompat_json::RawMessage`,
  and `noxa-admission` re-exports `VERSION` (as `RATCHET_VERSION`),
  `MAX_PLAINTEXT`, `Binding` and `Envelope` from this crate.
- `noxa-e2ee-durable`: uses `redb = "5.0.1"` (pure-Rust single-file ACID B-tree,
  MIT OR Apache-2.0) in place of Go's `bbolt` for local encrypted storage, and
  Rust `std::fs::File::try_lock` / `try_lock_shared` for Unix directory and
  destroy locking (zero `unsafe`). A bbolt `.db` file of the Go client
  (<= v0.7.50) is imported once, at the same path (`go_import.rs`, read-only
  parser in `bbolt.rs`); Go cannot open the result. All wire envelopes, signed directory bundles,
  reset transitions, reset receipts, key-closure proofs, and admission
  manifests/parts/receipts remain 100% byte-for-byte interoperable with Go
  (verified both ways in `rust/golden/e2ee-durable/gen.go` and `golden.sh -verify`).
  After a simulated backend I/O error (`set_max_db_size_for_test`), `redb`
  requires closing and reopening the database before further reads/writes (where
  `bbolt` allows continuing on the same handle after clearing `MaxSize`).
  `BBoltLicense` is omitted because `noxa-e2ee-durable` does not link `bbolt`.
- `noxa-rules`: `Settings` and `Acceptance` are async traits (`Send + Sync`,
  `&self`), and `Service` methods are async (`&self`); dropping a returned
  future cancels an in-flight operation on tokio where Go cancels a
  `context.Context`. `noxa_store::Store` implements both traits natively
  against `server_settings` and `server_rules_acceptance`.
- `noxa-state`: `Client` has no `net.Conn` field (connection handles live
  in the transport layer), and timestamps (`last_spoke_at`, `connected_at`,
  `created_at`) are `Option<SystemTime>`. `list_clients`, `list_channels`,
  `channel_members` and `channel_subscribers` return entries in deterministic
  key order (`BTreeMap`/`BTreeSet`) where Go iterates maps in unspecified
  order. `Client` and `Channel` JSON serialization uses Go's `PascalCase`
  field names and skips `password_hash`, `user_id`, `channel_epoch`,
  `presence_token`, `last_spoke_at`, `e2e_public_key`, `connected_at`,
  `created_at`, and `Conn` (Go's JSON includes `ConnectedAt`, `CreatedAt`,
  and `Conn: null`).
- `noxa-client-internal-wintoast`: `register`, `show`, `remove` and
  `clear` report `Error::Unsupported` on every platform until the Windows
  WinRT/COM backend and HKCU activator are wired and tested on a real
  Windows desktop (`unsafe_code = "forbid"` in the workspace). Cross-platform
  validation (`plan_registration`, `parse_windows_guid`), the 16-entry
  `clamp_user_inputs` cap and callback storage are ported and tested.
- `noxa-client-internal-nativecapture`: all cross-platform pipeline, audio
  framing, encoder ranking, Studio compositor math, and PR #428's pure
  exclusive-fullscreen Desktop Duplication fallback state machine, cursor
  BGRA conversion and scRGB HDR-to-SDR tone mapping are ported and tested,
  while the Windows D3D11/WGC/DXGI/Media Foundation/GDI/WASAPI/libopus
  device backends wait for real Windows hardware testing (the entry points
  currently act as the non-Windows stubs). Times use `noxa-gocompat-time`'s
  `Time` (nanosecond precision without monotonic clock readings); Studio
  overlay images are passed as `OverlayImage` (RGBA8 bytes + dimensions) in
  place of Go's `*image.NRGBA`. JSON serialization uses `serde_json` and
  writes `[]` for empty `Scene.layers` (accepting `null` on decode) and
  `.0` for whole `f64` coordinates; `gen.go -verify` confirms Go's
  `encoding/json` unmarshals every Rust JSON payload back into the exact Go
  struct.
- `noxa-netproto`: strings are `&str` / `String`, so text that is not valid
  UTF-8 cannot be passed (Go's validators refuse it). `read_frame_limit_pooled`
  returns an owned `Frame` whose buffer returns to a bounded tier pool (and is
  filled with `0xA5` when poisoning is enabled) on `Frame::release`; under
  `unsafe_code = "forbid"` no dangling slice alias exists after release.
  `control_read_close_reason` and `control_write_close_reason` classify
  `FrameError` (`FrameError::Closed` for `net.ErrClosed`, `ErrorKind::TimedOut`
  for deadline timeouts) without formatting the error. `solve_pow` takes a
  cancellation predicate checked every `nonce & 0xfff == 0` instead of
  `context.Context`. `PollDefinition::validate` takes Unix seconds (`i64`)
  instead of `time.Time`, and `encode_poll` always encodes `options` as a JSON
  array (`[]` when empty; Go writes `null` for a nil slice).
  `encode_history_chunk` writes `null` for an empty signature slice (Go writes
  `""` for non-nil empty); real signatures match Go byte for byte.
  `decode_olm_directory_request` returns `OlmDirectoryError::Invalid` or
  `OlmDirectoryError::Json` rather than Go's `encoding/json` error text.
  `IntegrationScopesSet::scopes` is `Option<Vec<String>>` so omitted (`None`)
  stays distinct from an explicit empty ceiling (`Some(vec![])`). Go's `int`
  fields and arguments are `i64` (matching 64-bit Go). All 263 wire message
  structs implement Go-compatible `WireEncode`/`WireDecode` via
  `noxa-gocompat-json` (`encode`, `decode`, `decode_into`), matching Go's HTML
  escaping, `omitempty`, `,string` `uint64` quoting, sorted map keys, RFC 3339
  Nano timestamps (`noxa-gocompat-time`), embedded struct flattening, and
  `EqualFold` decode matching; empty `Vec<T>` slices serialize as `null`
  (Go's zero nil slice, except `IntegrationScopesSet.scopes` which preserves
  `Some(vec![])` as `[]`), `encode_raw` passes fixed nesting `depth = 2` to
  `noxa_gocompat_json::marshal_raw` (matching all current top-level wire
  `RawMessage` fields), and `AccessCheckResult.decision` uses
  `noxa_authorization::RoleDecision` (valid `Reason` variants only). Go↔Rust
  byte-for-byte wire parity is checked both ways by `golden.sh -verify`.
- `noxa-health`: the HTTP server runs on tokio, hyper 1, and `tokio-rustls`
  with `noxa-tlscert::provider()` (`aws-lc-rs`, ADR-012) rather than
  `net/http` and `crypto/tls`, and logs through `tracing` rather than a
  `*zap.Logger` parameter. Peer metadata (`remote_addr` and `is_tls`) is
  carried in `http::Request` extensions (`PeerInfo`), and `/healthz`
  defaults its build version to `noxa-version`'s `Metadata::default()`
  (overridable via `Server::set_version`) until Rust binary version
  stamping lands. The route mux handles exact paths and trailing-slash
  prefix subtrees without Go 1.22 method/host pattern syntax.
- `noxa-webpush`: uses `aws-lc-rs` for P-256 ECDH, ES256 VAPID signing, and
  SEC1 key serialization, `aes-gcm`/`hkdf`/`sha2` for RFC 8291 `aes128gcm`,
  and hyper 1 + `tokio-rustls` (`noxa-tlscert::provider()`) for outbound
  delivery. `DeliveryClient` validates resolved addresses with
  `noxa-netguard::public` (and `public_in_zone` for scoped IPv6) before
  connecting (and checks `proxy_target_allowed` when a proxy is selected)
  rather than via a Go `syscall.RawConn` dialer control hook, opens a fresh
  connection per delivery (no idle connection pool yet), supports `http://`
  and `https://` proxies (with `Proxy-Authorization` when configured), and
  rejects unsupported proxy schemes (`socks5://`, `socks5h://`, `ftp://`,
  etc.) with an explicit transport error. `LoadOrCreateVAPID` uses strict
  base64 inside PEM blocks (like `noxa-tlscert`) and library wording after
  `webpush: <path>: ` on malformed DER; Windows has no POSIX `0600` mode
  bits. `Message.ttl` is a non-negative `std::time::Duration` (negative Go
  durations clamp to `0`).
- `noxa-cmd-mkpatch`: CLI flags match Go's `flag.FlagSet` (`-old`, `-new`,
  `-out`, `-h`/`-help`, `--` terminator, error wording). Patch bytes differ
  between Go's klauspost encoder and libzstd, and tiny files below
  `zstd.MinWindowSize` fail self-verify on both sides (`verify patch: apply
  patch: ...`); Go↔Rust compatibility is checked via `golden.sh -verify`.
  OS file-open error messages use Rust's `io::Error` wording.
- `noxa-cmd-signrelease`: CLI flags (`-in`, `-out`, `-generate-key`,
  `-verify`, `-public-keys`, `-version`) and exclusive `0600` key/signature
  file creation match Go; 64-byte Go private keys are validated with
  `SigningKey::from_keypair_bytes` (rejecting mismatched public halves that
  Go would sign with into an unverifiable signature). Generated keys and
  detached signatures are read back by Go's `cmd/signrelease` via
  `golden.sh -verify`. OS file-open/remove error messages use Rust's
  `io::Error` wording, and file-close errors on drop are not reported after
  `sync_all()`.
- `noxa-broadcast`: `Broadcaster` runs overflow/resync watchers on tokio
  (capturing `Handle::try_current()` at construction and call time), uses
  `BTreeMap` for deterministic client order, encodes `broadcast_event`
  envelopes via `noxa-gocompat-json` (matching Go's `null` for empty
  payload, whitespace compaction, and HTML escaping), and defines a local
  serializable `RoleAppearance` convertible from
  `noxa_authorization::RoleAppearance` so `noxa-authorization` stays within
  its Lane B gate budget. Empty `root_channels`, `children`, and `clients`
  serialize as `[]` in serde JSON (Go writes `null` for nil slices);
  `ClientInfo::connected_at` and `TreeSnapshot::generated_at` are
  `Option<SystemTime>` serialized as Go RFC3339Nano UTC strings (or
  `"0001-01-01T00:00:00Z"` when `None`).
- `noxa-mediacc-gcc`: decoupled from pion's `interceptor` and `logging`
  packages (`write_rtcp` takes `RtcpPacket` carrying `noxa-cc` feedback
  structs, `add_stream` takes `StreamInfo` and an `RtpWriter`, and
  `get_stats` returns a typed `StatsSnapshot` instead of `map[string]any`).
  `on_target_bitrate_change` is invoked synchronously after releasing the
  estimator lock rather than spawning a goroutine, avoiding races in
  deterministic callers while remaining re-entrant for `get_target_bitrate`,
  `get_stats`, `is_closed`, `start_video_probe`, and `close`.
  `LeakyBucketPacer` and the default wall-clock `wall_after_func` run on
  `std::thread` with `Condvar` (joining the pacer worker on `close`/`Drop`)
  without a 1460-byte `sync.Pool`, forwarding oversized payloads intact.
  Bitrates, sizes, and nanosecond durations are `i64` (matching 64-bit Go),
  and times are `noxa-gocompat-time::Time` (without a monotonic clock
  reading). `BenchmarkSendSideBWE_WriteRTCP` is not ported.
- `noxa-version`: `current()` reads compile-time environment variables
  (`NOXA_VERSION`, `NOXA_BUILD`, `NOXA_COMMIT`, `NOXA_BUILD_DATE`,
  `NOXA_DIRTY`) instead of Go `-X` linker variables and falls back to the
  running executable's SHA-256 fingerprint (`0.7.1-dev+bin.h<12hex>`),
  because Rust binaries carry no `runtime/debug.ReadBuildInfo` VCS
  settings. Where a file or process error wraps the operating system's
  message, the inner wording is Rust's.
- `noxa-cmd-version`: `-format json` formats with `serde_json` (which
  leaves `<`, `>`, `&` unescaped; build metadata contains none of them),
  and JSON / `go.mod` parse-error details are those of `serde_json` and
  the port's `go.mod` parser rather than `encoding/json` and
  `golang.org/x/mod/modfile`. `-format runtime` prints `noxa_version::string()`
  for the Rust binary.
- `noxa-config`: YAML is parsed with pure-Rust `saphyr` (YAML 1.2) rather
  than `viper` / `yaml.v3` / `mapstructure`, so malformed-YAML and
  type-mismatch error wording is the port's, and YAML 1.1 `<<` merge keys
  are not expanded (YAML 1.2 anchors and `*alias` references are
  supported); all validation, `invalid chat_legacy_history`, HTTPS origin,
  CIDR, and warning texts match Go's. Signed nanosecond durations are
  `GoDuration` with Go's `time.ParseDuration` and `time.Duration.String`.
  `Config` is never nil in Rust, so Go's nil-receiver checks are not
  reachable.
- `noxa-metrics`: exports the same `noxa_*` families, bounded label allowlists,
  histogram buckets, scrape-time gauge callbacks, DB pool stats
  (`DbPoolStats` callback in place of Go's `*sql.DB`), Prometheus 0.0.4 and
  OpenMetrics 0.0.1 text rendering, and `METRICS_MAX_REQUESTS_IN_FLIGHT = 5`
  scrape handler (`handle_scrape(accept)` in place of `http.Handler`;
  `METRICS_HANDLER_TIMEOUT` is exported for HTTP server wiring rather than
  enforced inside the synchronous renderer). Go's
  process collector is ported (`process_*` without `process_network_*`, Linux only, added by
  `handle_scrape`); its runtime collector (`go_*`) has no counterpart;
  `Metrics::new()` populates `noxa_build_info` from `noxa_version::Metadata::default()`
  and an empty commit string until build metadata is wired via `with_build_info`.
- `noxa-botvoice`: `OggOpusReader::next_packet` returns `Result<Option<Packet>, Error>`
  (`Ok(None)` at clean EOF, `Err(Error::UnexpectedEof)` on truncated packets),
  `stream` is an async tokio function that takes a cancellation `Future` instead
  of `context.Context`, and `RtpPacket` carries the RTP header fields `Stream`
  writes without Pion's `rtp.Packet`. Schedule restarts after a stall track a
  sample epoch offset instead of subtracting from `Instant::now()` so uptime
  cannot underflow.
- `noxa-nativesender`: ports the quality `Ladder` (using `noxa_gocompat_time::Time`),
  `next_audio_timestamp`, RFC 6184 `H264Payloader`, the `Sender` state
  machine (offer metadata, ICE candidate staging, SPS/PPS caching,
  `CanonicalH264`, key-gap withholding with throttled PLI/FIR callbacks,
  monotonic RTP timestamps, `framecrypt` encryption, fail-closed `ErrDropped`,
  `Stats`, `OnConnectionStateChange`, `Close`), and the live `rtc` 0.21.5
  (`crypto-aws-lc-rs`, zero `ring`) `RtcPeerTransport` wired to
  `noxa-mediacc-gcc`'s `SendSideBwe` (TWCC / REMB / RTCP feedback -> bitrate
  estimate updates feeding `Ladder`, RFC 3550 SR/RR RTT) and live SRTCP
  PLI/FIR delivery over a pluggable `PeerTransport` trait. Sans-IO `rtc-ice`
  0.21.5 does not yet perform external STUN/TURN reflexive or relay candidate
  gathering, so `IceTransportPolicy::Relay` fails closed with an explicit error
  rather than leaking host candidates. `on_keyframe_request` runs synchronously
  after releasing `Sender`'s internal lock (rather than spawning a goroutine).
  Signaling wire structs (`TrackSlot`, `WebRtcOffer`, `WebRtcAnswer`,
  `IceCandidate`, `PEER_NATIVE`) live in this crate until unified with
  `noxa-netproto`.
- `noxa-client-media`: the media session of the native client, encoded frames
  in and out. `voice` is one channel through the SFU, `call` one private call
  over TURN relays, `keys` ports `shared/media-keys.js`, `link` binds both to
  `ConnManager` and the tab's ratchet. It gathers TURN candidates itself
  (`turn`), so relay-only works here.
- `noxa-nativesender-sendertest`: ports `decrypt` (H.264 LiveKit AES-128-GCM
  with RBSP unescaping), `decrypt_opus`, RFC 6184 `H264Depacketizer`, the
  in-process `Receiver` (`Signaling` + `PeerTransport`), and the live `rtc`
  0.21.5 (`crypto-aws-lc-rs`, zero `ring`) `RtcLoopbackReceiver` completing
  real loopback UDP ICE/DTLS/SRTP/SRTCP handshakes (including live PLI, FIR,
  and REMB transmission) against `noxa-nativesender::RtcPeerTransport`.
- `noxa-linkpreview`: `Service::preview` runs on tokio (cancelling/dropping a
  caller's future stops waiting without aborting a shared in-flight fetch or
  leaking site holds or global slots, matching Go's `context.WithoutCancel`).
  Outbound HTTPS uses `hyper` HTTP/1.1 + `tokio-rustls` with
  `noxa-tlscert::provider()` (`aws-lc-rs`, zero `ring`) and `webpki-roots`
  Mozilla root CAs instead of the OS root store; `SafeHttpsTransport` enforces
  no proxy, disabled keep-alives (`Connection: close`), single-lookup public-IP
  dialing via `noxa-netguard` (including IPv6 zone rejection), 16 KiB response
  header limit (`http1::Builder::max_buf_size`), and bounded streaming body
  reads. URL parsing uses WHATWG `url::Url` guarded with raw-authority checks
  for scheme prefix, control bytes, empty `@` userinfo, backslashes, and
  explicit `:443` vs omitted port; HTML parsing uses `html5ever` (duplicate
  attributes on the same tag follow HTML5 first-wins semantics instead of Go's
  last-wins map overwrite). Raster thumbnails decode JPEG/PNG/GIF/WebP via
  `image`, enforce `jpeg_scans_within` (64 SOS max) and bilinear resizing to
  640 px, and re-encode JPEG quality 75 (compressed JPEG bytes differ from
  Go's `image/jpeg`, while decoded format and dimensions match). JSON
  serialization of `VideoPortalPreview`, `XPostPreview`, and `YouTubePreview`
  uses `serde_json` (without Go's `\u003c`/`\u003e`/`\u0026` HTML escaping).
- `noxa-integrationevents`: defines `voicx.v1` event wire types with
  `prost::Message` using the exact field tags of `proto/events.proto` and
  `proto/control.proto` (only the three `Event` oneof payloads produced by
  this unit are included), verified byte-for-byte against Go's
  `proto.Marshal`/`proto.Unmarshal` via `golden.sh -verify`. Cancellation
  uses a caller predicate instead of `context.Context`, and `send_at`
  allows injecting an explicit millisecond timestamp.
- `noxa-devicetrust`: `Device.signing` is a fixed `[u8; 32]` rather than a
  slice (so callers cannot construct a `Device` with a non-32-byte signing
  key; `verify` still accepts `&[u8]` and rejects wrong lengths with
  `UntrustedError`). PEM decoding matches Go's `encoding/pem.Decode` with
  trailing-bit-tolerant standard base64, and `ed25519` verification uses
  `noxa-gocompat-ed25519`.
- `noxa-connectionbenchmark`: all measurement reconciliation, percentile
  rounding, `Result`/`Progress` JSON wire serialization, ICE server
  deduplication/bounding, remote candidate budgeting, pinned TLS 1.3
  (`noxa-tlscert::provider()`, `aws-lc-rs`, constant-time SHA-256),
  control-channel handshake, Echo membership guarding (`own_echo`,
  `validate_echo_frame`), signal reader, paced 20 ms RTP sender loop, and the
  live `rtc` 0.21.5 (`crypto-aws-lc-rs`, zero `ring`) `RtcMediaPeer` and
  `RtcMediaPeerFactory` backend (defaulting `run()` onto real ICE/DTLS/SRTP
  Opus exchange, trickle ICE, SDP renegotiation, and selected candidate pair
  inspection) are ported and tested end-to-end over loopback TLS 1.3 + UDP;
  external STUN/TURN server-reflexive and relay candidate gathering waits for
  sans-IO `rtc-ice` support (direct host UDP candidates work end-to-end).
- `noxa-web`: serves HTTP/1.1+HTTP/2 on tokio, hyper 1, and `tokio-rustls`
  with `noxa-tlscert::provider()` (`aws-lc-rs`, ADR-012) and logs through
  `tracing` rather than `*zap.Logger`. `/ws` and `/ft` implement RFC 6455
  server framing (`WsConn`, binary byte-stream adapter with masked client
  frames and `MaxFrameSize + 8` payload cap) directly over `hyper::upgrade::on`
  without adding external WebSocket crates. `SetWriteDeadline` on static
  file responses is not individually observable on buffered in-memory
  handlers. ACME automatic TLS (`cfg.acme = true`, matching Go's `autocert`)
  is implemented natively via RFC 8555 ACME v2 + RFC 8737 `tls-alpn-01`
  (`acme-tls/1`) using `aws-lc-rs` ES256 JWS, `rcgen`, `cap-std` confined
  atomic `DirCache` (`0600` on Unix), strict `HostWhitelist` on `cfg.rpid()`,
  singleflight order deduplication, and background renewal (< 30 days or
  < 1/3 lifetime).
- `noxa-store`: runs on `tokio` + `tokio-postgres` + `deadpool-postgres` +
  `tokio-postgres-rustls` backed by `noxa-tlscert::provider()` (`aws-lc-rs`,
  zero `ring`, ADR-012) rather than `database/sql` + `github.com/lib/pq`,
  and logs through `tracing` rather than a `*zap.Logger` parameter. Embedded
  SQL migrations are included directly from `internal/store/migrations/*.sql`
  via `build.rs` with zero SQL duplication. Migrations and `RoleProcessLease`
  open dedicated non-pooled physical connections that close on drop so
  hardened session GUCs and advisory locks never leak into the application
  pool. `Store::new` enforces `conn_max_lifetime` on connection recycle via a
  `deadpool` `pre_recycle` hook (reporting retired connections in
  `DbPoolStats::max_lifetime_closed`); `deadpool` has no separate idle-count
  cap, so a background task closes unused connections above `max_idle` every
  5 seconds (Go closed them on return; counted in `max_idle_closed`);
  `max_idle_time_closed` remains 0. `PIICipher` uses `aes-gcm` with identical 12-byte nonce +
  ciphertext + 16-byte tag format and `voicx:pii:<user_id>:<field>` AAD
  (bidirectional Go↔Rust interop verified via `golden.sh -verify`); OS
  filesystem error wording on key files is Rust's, `PIICipher::open`
  requires valid UTF-8 plaintext, and `PIICipher::seal_bytes`/`open_bytes`
  handle raw binary Web Push auth secrets (also verified Go↔Rust both ways).
  Olm pending ciphertext budgets (`OlmPendingBudgets`) and the idle-expiry
  account batch size are per-`Store` configurable (defaulting to Go's package
  globals) rather than mutable process-wide globals. `noxa-store` defines
  local structs for the four `netproto` result types not yet in
  `noxa-netproto` (`ConversationResult`, `DiscussionThread`,
  `DiscussionResult`, `ChatHistoryEntry`) and serializes `CallSession`,
  `OlmKeyLifecycle`, `admission::Receipt`, and `admission::Copy` in Go's
  exact JSON wire schema without modifying Lane B verification crates.
- `noxa-cmd-migrate`: CLI flag parsing (`-timeout`, `-h`/`-help`), usage
  text, exit codes, timeout validation, and config/logger error prefixes
  match Go's `cmd/migrate` (verified against the compiled Go binary in
  `rust/golden/cmd-migrate/`). Logger sync is handled by `tracing` directly
  without a separate `logger.Sync()` stderr fallback, and `Store::close`
  does not return an error.
- `noxa-cmd-role-setup`: CLI flag parsing (`-owner-uid`, `-query-timeout`,
  `-activate`, `-confirm`, `-chat-master-key-file`, `-h`/`-help`), usage
  text, exit codes, and narrow secret-free diagnostics match Go's
  `cmd/role-setup` (verified against the compiled Go binary in
  `rust/golden/cmd-role-setup/`). JSON report output uses `serde_json`
  2-space pretty printing with `BTreeMap`-ordered counts; `Store::close`
  does not return an error.
- `noxa-cmd-adduser`: CLI flag parsing (`-nickname`, `-password-stdin`,
  `-bot`, `-integration`, `-integration-scopes`, `-db`,
  `-migration-timeout`, `-h`/`-help`), usage text, exit codes, stdin
  password reading, and scope normalization match Go's `cmd/adduser`
  (verified against the compiled Go binary in `rust/golden/cmd-adduser/`).
  Uses pure-Rust `argon2` (`m=65536,t=3,p=4`, 16-byte salt, 32-byte key)
  and `ed25519-dalek` for identity key generation and double-base64 SHA-256
  unique IDs; Go↔Rust cryptographic interop is verified via
  `golden.sh -verify` (`auth.VerifyPassword` and
  `auth.UniqueIDFromPublicKey` accept Rust outputs). Logger sync is handled
  by `tracing` directly without a separate `logger.Sync()` fallback. Failing
  to release `RoleProcessLease` after `UserExists` exits `1` rather than
  masking the lease-release failure with exit `0`.

- `noxa-webrtc`: ports the complete `internal/webrtc/` SFU media pipeline,
  live `rtc` 0.21.5 `PeerConnection` (`default-features = false`,
  `crypto-aws-lc-rs`, zero `ring`, ADR-012), `Engine`, `Router`, and `Voice`
  signaling facade (`h264_forward`, `h265_forward`, `codec` admission/bounds/VP8+H.264+H.265+audio
  continuity, `video_reorder`, `video_gop_cache`, `media_timing`,
  `upstream_timing_diagnostic`, `media_egress`, `media_pacer`, `video_watch` + startup
  sequencing, `media_delivery`, `scopes` echo/whisper/publisher-access/video-audience,
  `remote_ice_policy`, `opus` SDP fmtp rewriting, `video_limits`, `video_preview`,
  `video_startup` + receiver recovery, `video_ingress_dispatch`, `media_feedback`
  TWCC bounding + NACK receipt filter + metered UDP, `diagnostics` keyframe/video/operator/voice/route/timing,
  wire RTP/RTCP BYE marshaling, `context_rwmutex`, `media_socket` voice-priority gate/fault/shape,
  `sdp_helpers` budget/extension-stabilization/published-video-log/native-offer/STUN,
  `peer_video_repair_rtt`, `peer`, `engine`, `router`, and `voice`) with zero
  `unsafe` and zero `ring`. Uses `rtc` 0.21.5 sans-IO `RTCPeerConnection` with
  ephemeral ECDSA P-256 DTLS certificates from `aws-lc-rs`, shared IPv4 UDP
  demultiplexing (validating both local and remote STUN ufrags + `RemoteIcePolicy`
  and refusing to hijack connected peer addresses) or per-peer UDP sockets,
  `noxa-mediacc-gcc` `SendSideBwe`, `noxa-keyframe` `FeedbackGate`,
  `noxa-traffic::Counter` metering, and `noxa-recorder` `TapRouter`-compatible
  tap methods (`add_tap`/`remove_tap`/`request_source_keyframe`). Voice
  packets carry DSCP EF through a per-packet `IP_TOS` control message on Linux
  (`nix`), and media sockets request 4 MiB buffers (`socket2`). Times use `noxa-gocompat-time::Time`
  (nanosecond precision without monotonic clock readings;
  `claim_keyframe_request` guards backwards clock steps by bypassing throttling
  and evicting future entries); `SourceTimingTable` identifies bound owners
  with an opaque non-zero `u64` token in place of Go's `any`; `MediaPacer` and
  `VideoIngressDispatch` support both deterministic manual stepping
  (`new_manual`) and background `std::thread` + `Condvar` workers (`new`)
  cleanly joined on `close`/`finish`/`Drop`; `VideoWatchManager` keeps
  publications and watches in `BTreeMap` for deterministic ordering; JPEG
  preview validation uses `image` (`zune-jpeg`) instead of Go's `image/jpeg`;
  diagnostic structs serialize via `serde_json` with Go's JSON tags (without
  Go's `\u003c`/`\u003e`/`\u0026` HTML escaping); and logging routes through
  `tracing` rather than `*zap.Logger`. Live end-to-end loopback tests verify
  multi-peer ICE/DTLS/SRTP audio & video fanout, VAD, video publish/watch/revoke,
  echo & whisper isolation, glare collision, native peer slots, video limits,
  and UDP recorder taps.
- `noxa-recorder`: ports all 8 Go files of `internal/recorder/` (`recording_root`,
  `recording_owner_{unix,windows,other}`, `tap`, `recorder`, `channel`,
  `retention`) with zero `unsafe` and zero `ring`. Capability-confined
  recording roots use `cap-std::fs::Dir` (equivalent to Go's `os.Root`) plus
  `rustix` `geteuid()` on Unix; on Linux `OsCommand::bind_recording_root`
  clears `FD_CLOEXEC` on an opened handle to `"."` and passes `/proc/self/fd/<fd>/<name>`
  to the child process without `unsafe` `pre_exec` (verified with a real child
  traversing a renamed root); cancellation uses a lightweight thread-safe
  `CancelToken` with Go `context.AfterFunc` disarm semantics; logging goes
  through `tracing` instead of `*zap.Logger`; manifest JSON timestamps use
  Go-compatible RFC3339Nano UTC strings (bidirectional Go↔Rust readback
  verified via `rust/golden/recorder/gen.go -verify`, alongside SDP, RTP, and
  RTCP BYE wire packets). OS filesystem error details use Rust's `io::Error`
  wording.
- `noxa-auth`: ports all 7 Go files of `internal/auth/` (`password`, `identity`,
  `source`, `integration_scopes`, `integration`, `limiter`, `service`) with
  zero `unsafe` and zero `ring`. Uses `argon2 0.5.3` (`m=65536,t=3,p=4`,
  16-byte CSPRNG salt, 32-byte key, `subtle::ConstantTimeEq`, zeroizing
  password/secret buffers, and clamping `memory = max(memory, 8*threads)` on
  verification to match Go's `golang.org/x/crypto/argon2.IDKey`; `argon2 0.5.3`
  also enforces tighter minimum bounds `MIN_SALT_LEN = 8` and
  `MIN_OUTPUT_LEN = 4` than Go's `IDKey`, rejecting non-standard hashes with
  shorter salts or outputs),
  `noxa-gocompat-ed25519` + `noxa-devicetrust` for Ed25519 identity/login
  challenge signatures and small-order key filtering (bidirectional Go↔Rust
  Argon2id + Ed25519 + unique-ID + bound login challenge interop verified via
  `rust/golden/auth/gen.go -verify`), and a monotonic clock + high-water clamp
  in `LoginFailureLimiter` so backwards NTP wall-clock jumps cannot bypass
  lockouts. `AuthService` is async on tokio over `noxa-store::Store::pool()`,
  offloads Argon2id hashing/verification via `tokio::task::spawn_blocking`,
  logs through `tracing` instead of `*zap.Logger`, and tracks issuer identity
  with a unique atomic `issuer_id` per `AuthService` instance.
- `noxa-channels`: ports all 5 Go files of `internal/channels/` (`types`,
  `persisted`, `manager`, `roles`, `home_channels`) with zero `unsafe` and
  zero `ring`, using a safe refcounted keyed-lock pool (`SafeKeyedPool`) and
  `RoleAuthority` / `AuthorityAdapter` bridging synchronous
  `noxa-authorization::Authority` with async `noxa-store::Store` via
  `tokio::task::spawn_blocking`. Cleanup timers use cancellable tokio tasks
  when running inside a tokio runtime (and a cancellable `Condvar` fallback
  in synchronous callers) and log through `tracing` rather than `*zap.Logger`.
- `noxa-turn`: ports all 5 Go files of `internal/turn/` (`turn`, `listener`,
  `proxy_listener`, `tcp_listener`, `managed`) plus a pure-Rust RFC 5389/5766/
  8656 STUN/TURN UDP+TCP relay server (`stun_turn`) with zero `unsafe` and
  zero `ring`. Uses `aws-lc-rs::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY` for
  coturn REST credentials and STUN `MESSAGE-INTEGRITY`, `md-5` for RFC 5389
  long-term credential keys, `crc32fast` for STUN `FINGERPRINT`, and a custom
  strictly bounded PROXY protocol v1/v2 parser (bidirectional Go↔Rust interop
  with `turn.Credentials`, `github.com/pires/go-proxyproto`, and
  `github.com/pion/stun/v4` verified via `rust/golden/turn/gen.go -verify`).
  UDP/TCP/PROXY listeners and relay sockets are async on tokio, metered via
  `noxa-traffic::Counter`, enforce `DestinationPolicy` SSRF filtering,
  per-source `/64` pre-auth TCP quotas, fixed pre-auth deadlines, and
  same-process NAT-hairpin local endpoint translation.
- `noxa-eventbus`: ports all 3 Go source files of `internal/eventbus/`
  (`bus`, `ws`, `role_ws`) with zero `unsafe` and zero `ring`. Uses bounded
  `tokio::sync::mpsc` subscriber queues (auto-unsubscribing on `Drop` without
  overwriting an existing terminal `CloseReason`), serialized publish ordering,
  consecutive-drop slow-consumer eviction, IPv6 `/64`-grouped auth rate
  limiting (`WsAuthLimiter`) + shared `noxa-auth::LoginFailureLimiter` KDF
  reservation, and hyper 1 + RFC 6455 WebSocket upgrade (`aws-lc-rs` SHA-1
  `Sec-WebSocket-Accept`, 4 KiB incoming frame cap, RAII semaphore connection
  permits, 1 s reconciliation ticker, and dropped-event resync). Roles-v1
  events serialize via `event_to_protojson` matching Go's
  `protojson.MarshalOptions{EmitUnpopulated: true}` (verified via Go's
  `protojson.Unmarshal` in `rust/golden/eventbus/gen.go -verify`). Logging
  goes through `tracing` rather than `*zap.Logger`.
- `noxa-filetransfer`: ports all 11 Go source files of `internal/filetransfer/`
  (`server`, `transfer`, `protocol`, `authorization`, `links`,
  `link_authorization`, `quota`, `ratelimit`, `resume`, `orphan_sweep`,
  `reconciliation`) with zero `unsafe` and zero `ring`. Filesystem confinement
  uses `cap-std::fs::Dir` + `same-file` generation identity + `O_NOFOLLOW` on
  Unix + `noxa-netproto::valid_file_leaf` + DOS device name filtering +
  case-insensitive alias detection (`blob_alias`), and atomic `.v1..v3`
  version rotation with full DB & disk rollback plus SHA-256 hard-link
  deduplication. Network transport runs async on tokio over TLS 1.3 via
  `noxa-tlscert::provider()` (`aws-lc-rs`, zero `ring`) or external
  `AsyncRead + AsyncWrite` streams (`serve_external_conn`), metered with
  `noxa-traffic::CountedIo`, with RAII `Drop` guards for global connection
  slots, per-source `/64` pre-auth budgets, per-principal active transfer
  slots, resumable partial ownership, and link serving counters. Wire framing
  interoperability with Go's `netproto.ReadFrame` is verified via
  `rust/golden/filetransfer/gen.go -verify`, and live PostgreSQL 17
  persistence + orphan sweep are verified against `noxa-store::Store`.
  `LinkRegistry::serve_http_request` handles single byte ranges (`Range:
  bytes=start-end`) and per-32 KiB-chunk `AccessGuard` re-authorization
  directly; OS filesystem error details use Rust's `io::Error` wording, and
  logging goes through `tracing` rather than `*zap.Logger`.
- `noxa-cmd-loadtest`: ports `cmd/loadtest` (`main.go`, `role_protocol.go`)
  including Go-compatible CLI flags (`-addr`, `-udp-addr`, `-clients`,
  `-duration`, `-ramp`, `-unique-id`, `-password`, `-channel`, `-udp`,
  `-anonymous`, `-tls`, `-tls-fingerprint`, `-tls-insecure`, `-webrtc`,
  `-ice-relay-only`, `-authorization-model`, `-h`/`-help`), exit codes, exact
  report formatting, TLS 1.3 via `noxa-tlscert::provider()` (`aws-lc-rs`, zero
  `ring`, ADR-012) with constant-time SHA-256 certificate pinning and
  loopback-only `-tls-insecure`, framed control protocol (`noxa-netproto`),
  pure-Rust NaCl `secretbox` / `box.OpenAnonymous` (bidirectional Go↔Rust
  interop verified via `NOXA_GOLDEN_IN` and `rust/golden/cmd-loadtest/gen.go -verify`),
  and live WebRTC Opus RTP publishing + renegotiation via `noxa-webrtc`
  (`rtc` 0.21.5, `crypto-aws-lc-rs`, zero `ring`). `-ice-relay-only`
  sends all media through `noxa_turn::TurnClient` (`relay.rs`) and offers only
  the relayed candidate; `turns:` URIs are skipped.
- `noxa-cmd-e2e`: ports all 8 non-test Go files of `cmd/e2e` (`main.go`,
  `role_chat_rejection.go`, `role_files.go`, `role_hierarchy.go`,
  `role_native.go`, `role_profile.go`, `role_protocol.go`, `role_scenarios.go`)
  including Go-compatible CLI flags, `$E2E_*` password-env fallback semantics,
  exit codes, TLS 1.3 via `noxa-tlscert::provider()` (`aws-lc-rs`, zero `ring`,
  ADR-012) with pinned control and file-transfer connections, bounded `hyper`
  HTTP/HTTPS health/metrics probes, UDP ping/pong, ServerQuery line protocol
  (8 MiB raw-byte limit counting `\r`, command-aware timeouts, query escaping),
  pure-Rust NaCl scope/DM/anonymous E2EE (bidirectional Go↔Rust interop
  verified via `NOXA_GOLDEN_IN` and `rust/golden/cmd-e2e/gen.go -verify`), canonical role policy
  comparison (`noxa-authorization` + `noxa-netproto::WireEncode`), and the
  11-stage `roles-v1` checklist. OS/transport error wording uses Rust's
  `io::Error` / `rustls` strings where Go surfaces `net` / `crypto/tls` text.
- `noxa-deviceproof`: ports `internal/deviceproof/passkey.go` with zero
  `unsafe` and zero `ring`. Verifies Ed25519 device approval chains against a
  pinned root via `noxa-auth` + `noxa-gocompat-ed25519`, X25519 low-order
  filtering via `curve25519-dalek` clamped scalar multiplication, and WebAuthn
  assertions across all 10 COSE algorithms (`-7`, `-35`, `-36`, `-257`, `-258`,
  `-259`, `-37`, `-38`, `-39`, `-8`) using `x509-parser` + `aws-lc-rs` (RSA
  keys are 2048–8192 bits matching `noxa-tlscert`; ECDSA curve OID must match
  the COSE hash family). Bidirectional Go↔Rust verification (ECDSA P-256 and
  Ed25519 proofs) is checked via `rust/golden/deviceproof/gen.go -verify`.
- `noxa-query`: ports the TS3-style ServerQuery line protocol, escaping,
  command parser, CIDR allowlist, global and per-source connection caps,
  bounded line reader, pre-auth/idle/write timeouts, login brute-force limiter,
  scope table, and all 39 roles-v1 read/mutation commands over async
  `QueryBackend` + `Role*Backend` traits on tokio TCP and TLS 1.3
  (`tokio-rustls` + `noxa-tlscert::provider()`, `aws-lc-rs`, zero `ring`).
  `ssh.rs` ports persistent Ed25519 PKCS#8 host-key management (with `O_EXCL`
  `0600` creation, POSIX permission check, and OpenSSH SHA-256 fingerprint
  verified by Go's `golang.org/x/crypto/ssh.ParsePrivateKey` in
  `rust/golden/query/gen.go -verify`), `exec_command`, handshake/channel
  quotas, per-channel `NOXA_AUTHORIZATION_MODEL` env negotiation, and the
  isolated `"ssh"` login-limiter namespace; the SSH-2 transport is `russh`
  with its `aws-lc-rs` backend. Only Ed25519 host keys are supported. Logging goes through
  `tracing` rather than `*zap.Logger`.
- `noxa-grpcserver`: ports `voicx.v1.Control` (all 36 active roles-v1 RPCs
  plus closed/deprecated rejections) and `voicx.v1.Events/Subscribe` directly
  on `h2 0.4` + `prost 0.14` + `tokio` + `tokio-rustls` (`aws-lc-rs`, zero
  `ring`, zero new external crates) against the shared `noxa-query` async
  backend traits and `noxa-eventbus::Bus` + `noxa-integrationevents`.
  Enforces loopback-only plaintext binds, `SETTINGS_MAX_CONCURRENT_STREAMS = 128`,
  `SETTINGS_MAX_HEADER_LIST_SIZE = 4096`, 1 MiB receive / 8 MiB response caps,
  single `noxa-authorization-model: roles-v1` header, Basic metadata auth,
  principal + shared `AccountPasswordScope` rate limiting, global (64) and
  per-account (8) stream quotas, stream lifetime expiration, panic recovery,
  and graceful/forced shutdown. HTTP/2 flow-control backpressure bounds
  per-message socket writes directly inside `h2::SendStream` rather than
  wrapping `net.Conn` with an external HTTP/2 HPACK observer. Protobuf and
  5-byte gRPC wire frame parity is verified by Go's `proto.Unmarshal` in
  `rust/golden/grpcserver/gen.go -verify`. Logging goes through `tracing`
  rather than `*zap.Logger`.
- `noxa-server` (Waves 6A + 6B + 6C-1 + 6C-2 + 6D + 6E-1 — complete port of
  `internal/server/`: core hub, devices/E2EE/Olm/push/extras,
  channels/chat/conversations/polls/webhooks/moderation,
  files/assets/avatars/link previews, media/voice/video/relay/private calls,
  and roles/admin/reconciliation/integrations):
  Wave 6A ports the core hub, lifecycle, TCP + TLS 1.3 (`noxa-tlscert::provider()`,
  `aws-lc-rs`, zero `ring`) and external stream transport, UDP ping/pong probe
  listener and per-IP rate limiter, anti-raid ingress shield and PoW pre-auth
  gate, pre-auth RAII admission caps, per-session request budgets, auth
  handshakes, session resumption, update handover, presence/reconnect tracking,
  channel subscriptions, runtime server config, overview snapshots, ban listing,
  display/spoken names, and terminal shutdown events on tokio with zero `unsafe`.
  Wave 6B adds linked devices, QR/code link ceremonies, idle-device expiry
  sweeper, signed device revocations (`noxa-devicetrust`), DM device
  directory/binding/multi-device fanout/endorsement/history transfer, WebAuthn
  passkeys (pure-Rust CBOR/COSE + `aws-lc-rs` ES256/ES384/ES512/EdDSA/RSA with
  `DeviceProofHook` delegation and zero new external crates), E2EE key
  directory, `ChatKeyManager` scope key wrapping/sealing/rotation, X3DH
  prekeys, Olm authenticated directory, admission ledger, per-device/account/
  target rate budgets and coalesced doorbells, Web Push delivery/retry/filters/
  read-sync, and avatar/icon/banner/client-info/complaint/screen-share extras.
  Wave 6C-1 adds 9 `noxa-server` modules (`channel_handlers`, `chat_handlers`,
  `chat_keys`, `chatx_handlers`, `content_ext`, `content_store`, `conversations`,
  `polls_webhooks`, `rules_moderation`) porting 19 Go server files
  (`handlers_channels.go`, `channel_invite.go`, `channel_access_preview.go`,
  `role_member_move.go`, `member_ack.go`, `handlers_chat.go`, `chat_send_ack.go`,
  `custom_role_mentions.go`, `dm_binding.go`, `chatkeys.go`, `chatmigrate.go`,
  `chatx.go`, `chat_filter_management.go`, `conversation.go`,
  `conversation_activity.go`, `conversation_call_summary.go`,
  `conversation_files.go`, `discussion.go`, `poll.go`, `webhook.go`,
  `handlers_moderation.go`, `role_member_disconnect.go`, `role_ban.go`,
  `role_session_removal.go`, `role_voice_moderation.go`, and the emoji/asset
  subset of `assets.go`/`extras.go`) via `ChatContentExtension` +
  `CompositeExtensionDispatcher` + `PgContentStore`, using pure-Rust
  XSalsa20-Poly1305 + X25519 + HSalsa20 + Blake2b-192 anonymous sealed boxes,
  `noxa-netguard` SSRF guards, strict PNG/JPEG/GIF/WebP structural/dimension
  validation, and atomic `spawn_blocking` asset storage. Wave 6C-2 adds 5
  `noxa-server` modules (`file_handlers`, `asset_handlers`, `avatar_cache`,
  `link_preview_handlers`, `files_assets_ext`) porting 10 Go server files
  (`files.go`, `file_ack.go`, `role_files.go`, `assets.go`, `asset_ack.go`,
  `asset_chunks.go`, `role_assets.go`, `avatar_animation.go`,
  `avatar_cache.go`, `linkpreview.go`, plus the asset/avatar/icon/banner
  handlers of `extras.go`) via `FilesAssetsExtension`,
  `FileTransferServerAdapter`, and weak-ref `RoleFileAccessGuard`, with
  `cap-std::fs::Dir` handle-verified confinement and handle-based `fchmod`,
  lexically normalized root/namespace lock sets, explicit `image::Limits` and
  WebP `VP8 `/`VP8L` bitstream dimension preflight, generation-stamped
  `AvatarChunkCache`, 30-day `avatars-previous` retention and daily pruner,
  shared `Arc<ConversationFileAccess>` revocations with `ChatContentExtension`,
  and bounded server-side link previews.
  Wave 6D adds 8 `noxa-server` modules (`voice_handlers`, `media_e2ee`,
  `media_limits`, `video_streams`, `stream_diagnostics`, `relay_handlers`,
  `private_calls`, `media_ext`) porting 21 Go files (`voice.go`,
  `voice_connecting.go`, `voice_diagnostics.go`, `voice_queue.go`,
  `audio_state.go`, `native_peer.go`, `role_media_controls.go`,
  `role_publishers.go`, `media_e2ee.go`, `media_seats.go`,
  `media_control_ack.go`, `recording_notice.go`, `media_limits_commit.go`,
  `media_limits_management.go`, `media_limits_publication.go`,
  `video_stream.go`, `stream_source_quality.go`, `stream_diagnostics.go`,
  `stream_operator_diagnostics.go`, `stream_operator_route.go`,
  `stream_operator_timing.go`, `relay.go`, `private_calls.go`, and
  `dm_binding.go` key-record canonicalization via `noxa-e2ee`) wired into
  `TcpServer` via `ExtensionDispatcher` (dispatch, capabilities, auth response
  stamping, internal broadcast interception, role-mode event filtering, and
  disconnect cleanup) with zero `unsafe` and zero `ring`. Local operator HTTP
  diagnostic handlers return decoupled `DiagnosticHttpResponse` values with
  `Cache-Control: no-store` and direct-loopback enforcement.
  Wave 6E-1 adds 5 decoupled `noxa-server` modules (`role_management`,
  `role_channel_api`, `role_reconcile`, `role_integrations`, `role_admin_ext`)
  exposing `RolesAdminExtension` (`ExtensionDispatcher`), `PgRoleStore`,
  `FullAuthorityHandle` / `InMemoryRoleAuthority`, and `RoleIntegrationBridge`
  (implementing all 22 `noxa-query::Role*Backend` traits on `QueryBackend` and
  `noxa-eventbus::RoleBackend`), porting the remaining roles, admin,
  reconciliation, file/media/relay authorization guards, and all 16
  `role_integration*.go` files (`roles.go`, `admin.go`, `authorization_model.go`,
  `queryadmin.go`, `custom_role_mentions.go`, `role_access.go`, `role_audit.go`,
  `role_ban.go`, `role_ban_remove.go`, `role_guest.go`, `role_presence.go`,
  `role_metadata.go`, `role_snapshot.go`, `role_channel_api.go`,
  `role_channels.go`, `role_own_channel_move.go`, `role_member_move.go`,
  `role_member_disconnect.go`, `role_voice_moderation.go`,
  `role_session_removal.go`, `role_assets.go`, `role_files.go`, `role_media.go`,
  `role_reconcile.go`, `role_chat_reconcile.go`, `role_media_reconcile.go`,
  `role_delivery.go`, and `role_integrations.go` + 15 `role_integration_*.go`).
  Async locks (`ContextMutex` on `tokio::sync::Semaphore`,
  `tokio::sync::Mutex`/`RwLock`) replace Go's blocking mutexes so no sync lock
  crosses `.await`, and `RoleAuthorityBackend`/`RolePolicyAuthority` keep
  `noxa-authorization::Authority`'s sync lock off async I/O. Clean trait hooks
  (`EventBusHook`, `DeviceProofHook`, `FileTransferBackend`,
  `ExtensionDispatcher`, `ContentServerHooks`, `ReconcileMediaHooks`,
  `RoleFileTransferOps`, `MediaLimitsBackend`, `RulesInspectBackend`,
  `AvatarReadHook`, `VoiceDiagnosticsHook`) integrate all Waves 6A–6E-1 cleanly.
- `noxa-client` (Phase 7 Waves 7A, 7C-1, 7C-2, 7D-1, 7D-2a, 7D-2b): ports core client data,
  identity (`identity`, `identity_settings`, `identity_local_data`,
  `keyprotect`), TOFU certificate pinning (`tofu`), settings schema,
  migrations, normalization, validation, atomic persistence and 3-way
  conflict-detecting edit merge (`settings`, `config_migration`,
  `gaming_overlay_colors`, `camera_background`), credential storage
  (`login_passwords`, `login_memory`), bookmark export with default secret
  stripping (`bookmark_export`), and security/session helpers (`external_url`,
  `download_destination`, `download_folder`, `log_redaction`, `logrotate`,
  `safety_qr`, `srv`, `hotkeyspec`, `lobby_privacy`, `display_name`,
  `spoken_names`, `positional`) with zero `unsafe` and zero `ring`. OS key
  protection uses a pluggable `KeyProtector` trait whose default
  `NoopKeyProtector` mirrors `keyprotect_other.go` so Windows DPAPI plugs in
  without `unsafe` in portable code. `safety_qr_image` encodes real ISO/IEC
  18004 byte-mode EC-M QR codes (versions 1–15, scale 6) to PNG data URLs via
  `image` (exact PNG bytes differ from `rsc.io/qr`, while payload formatting
  and account-pair digests match Go byte-for-byte). `DailyLogWriter` formats
  rotation timestamps in UTC via `time::OffsetDateTime` and confines writes
  with `cap-std::fs::Dir`; OS error wording is Rust's. Bidirectional Go↔Rust
  disk format compatibility for `settings.json`, `known_servers.json`,
  `identity.json`, and stripped `bookmarks.json` is verified by
  `rust/golden/client/gen.go -verify`. Wave 7C-1 adds the client Double
  Ratchet orchestration layer (`ratchet/` porting all 12 `client/ratchet_*.go`
  files: consumer, control, readiness, receive, recovery, send, session,
  store, tombstone, trust, and wire envelopes) backed by `noxa-e2ee-ratchet`,
  `noxa-e2ee-durable`, `noxa-admission`, and `noxa-olmdir`, with zero `unsafe`
  and zero `ring`. Wave 7C-2 adds the client E2EE, Media E2EE, Devices,
  Revocations, Olm Directory, and Direct Messaging layer (`e2ee/` porting all
  14 Go files: `e2e.go`, `media_e2ee.go`, `call_media_e2ee.go`, `devices.go`,
  `device_revocations.go`, `signed_device_revocations.go`, `olm_directory.go`,
  `dm_binding.go`, `dm_changes.go`, `dm_context.go`, `dm_devices.go`,
  `dm_disappearing.go`, `dm_history_copy.go`, and `dm_identity_trust.go`) using
  pure-Rust NaCl `secretbox`/`box`/`box_seal_anonymous` (`crypto_secretbox`,
  `x25519-dalek`, `salsa20`, `blake2`), `noxa-e2ee`, `noxa-devicetrust`, and
  `noxa-deviceproof` with zero `unsafe` and zero `ring`; Wave 7C-2 hardens
  `DmTrustStore` with typed `PinTarget` deletion-fenced writes, epoch-guarded
  `ScopeKeyStore`/`CallMediaStateCache`, fail-closed `disappearing_ttl`, and
  bounded DM-change worker saturation buffering. Wave 7D-1 adds the client
  control-connection, transport/probe/benchmark, session control, media
  control, stream diagnostics, managed relay, and private calls runtime layer
  (`runtime/` porting 26 Go files: `conn.go`, `conn_probe.go`, `conn_quic.go`,
  `connection_benchmark.go`, `ingress_shield.go`, `lobby_privacy.go`,
  `serverconfig.go`, `session_info.go`, `member_ack.go`, `audio_state.go`,
  `voice_diagnostics.go`, `voice_queue.go`, `video_stream.go`, `relay.go`,
  `positional.go`, `spoken_names.go`, `media_control_ack.go`,
  `media_limits_management.go`, `media_limits_update.go`, `media_roster.go`,
  `media_tabs.go`, `stream_diagnostic_export.go`, `stream_diagnostics.go`,
  `stream_source_quality.go`, `stream_video_quality.go`, and
  `private_calls.go`) on `tokio` + `tokio-rustls` (`noxa-tlscert::provider()`,
  `aws-lc-rs`, zero `ring`, zero `unsafe`) with fail-closed TOFU pinning,
  QUIC/TCP racing (`NoopQuicDialer` while `internal/quicconn` is parked per
  ADR-012), v2 bound login challenges, PoW solving, update handover,
  `(server, account)`-scoped in-memory resume tokens, cancellation-safe
  request correlation with bounded read-only drain abandonment, rules-accepted
  E2EE key republication, and dynamic relay-lease renewal. Wave 7D-2a adds the
  headless application coordinator, multi-server tabs, chat/conversations/
  discussions/tools, file transfers/grants/resume, chunked assets, admin/roles/
  moderation/invites/shield, social/polls/webhooks, and link/media previews
  layer (`app/` porting all 50 headless Go files: `app.go`, `app_close.go`,
  `tabs.go`, `tabs_reconnect.go`, `tab_requests.go`, `tab_transfers.go`,
  `tab_transfer_reconnect.go`, `meta.go`, `misc.go`, `chat.go`, `chat_ack.go`,
  `chat_activity.go`, `chat_attachment_meta.go`, `chat_attachments.go`,
  `chat_attachments_link_other.go`, `chat_attachments_link_windows.go`,
  `chat_dm_history.go`, `chat_emoji.go`, `chat_export.go`, `chat_filters.go`,
  `chat_outbox.go`, `chat_search.go`, `chat_subscriptions.go`,
  `chat_tab_layout.go`, `chat_upload_progress.go`, `chat_upload_stage.go`,
  `conversation.go`, `conversation_history_devices.go`, `discussion.go`,
  `message_tools.go`, `files.go`, `file_ack.go`, `file_grants.go`,
  `file_transfer_control.go`, `file_transfer_resume.go`,
  `file_transfer_transport.go`, `asset_ack.go`, `asset_chunks.go`, `admin.go`,
  `roles.go`, `moderation.go`, `channel_invite.go`, `ingress_shield.go`,
  `social.go`, `poll.go`, `webhook.go`, `link_preview.go`,
  `video_portal_preview.go`, `x_preview.go`, and `youtube_preview.go`) with
  zero `unsafe`, zero `ring`, and zero new external crates (pure-Rust PKZIP
  STORE log export, Argon2id + NaCl secretbox `VOICXCHAT1` encrypted exports,
  TLS 1.3 pinned data-port transfers via `noxa-tlscert::provider()`, confined
  `cap-std::fs::Dir` picker grants and atomic no-overwrite attachment/download
  publishing, and pluggable `DesktopHooks`/`FtDialer`/`RatchetAppHook`/
  `E2eeAppHook` traits without Wails/WebView2). Wave 7D-2b adds the client
  OS/desktop integration, startup bootstrap, global hotkeys & passive PTT,
  system tray & taskbar overlay, native notifications & WinToast, gaming
  overlay, native screen/call share, sender trace, and native capture pipeline
  core (`desktop/` porting 64 tracked Go files across `client/`,
  `client/internal/wintoast/`, and `client/internal/nativecapture/`:
  `desktop_integration`, `desktop_{other,windows}`, `cpu_{other,windows}`,
  `display_capture_power*`, `flash*`, `motw*`, `opacity*`, `open_folder*`,
  `priority_boost*`, `single_instance_windows`, `main`, `hotkeys`,
  `hotkeyspec*`, `ptt*`, `tray*`, `taskbar*`, `notify*`, `native_toast`,
  `wintoast*`, `activator_windows`, `gaming_overlay*` (tracked),
  `native_share*`, `native_call_share`, `sender_trace*`, and
  `nativecapture/*`) with zero `unsafe`, zero `ring`, and zero new external
  crates behind clean safe platform backend traits (`DesktopIntegrationBackend`,
  `CpuTimeBackend`, `DisplayCapturePowerBackend`, `PriorityBoostBackend`,
  `WindowControlBackend`, `MotwBackend`, `OpenFolderBackend`, `HotkeyBackend`,
  `TrayBackend`, `TaskbarBackend`, `BalloonBackend`, `ToastBackend`,
  `OverlaySurfaceBackend`, `GamingOverlayBackend`, `SenderTraceBackend`,
  `NativeCaptureBackend`), full pure-Rust SDF tray icon rasterization &
  multi-size ICO packing, Action Center toast XML escaping/activation routing,
  gaming overlay presence/fade/animation RGBA rendering, and native capture
  audio/encoder/Studio/pipeline state machines. Real Windows Win32/COM/WGC
  hardware backend adapters and the thin desktop window-host binary entrypoint
  wait for live Windows desktop integration.
- `noxa-client-updater`: ports the portable desktop auto-updater engine from
  `client/updater*.go`, `client/update_reconnect.go`,
  `client/update_transition_guard.go`, and `client/update_window.go` with zero
  `unsafe` and zero `ring`. Uses `hyper` HTTP/1.1 + `tokio-rustls` backed by
  `noxa-tlscert::provider()` (`aws-lc-rs`, ADR-012) and `webpki-roots` for
  policy-checked HTTPS downloads (per-hop redirect validation, exact-origin
  loopback test exception, bounded streaming into `cap-std::fs::Dir`),
  `noxa-update` for Ed25519 signed manifests, `noxa-updatepatch` for zstd
  delta updates with automatic full-client fallback, `noxa-version` for SemVer
  upgrade checks, a pure-Rust Windows AMD64 PE32+ structural validator,
  pure-Rust staged atomic replacement (in place of `minio/selfupdate`),
  `rustix` `renameat2(RENAME_NOREPLACE)` on Linux (`ExclusiveRename` trait
  failing closed with `Unsupported` on non-Linux until a platform adapter is
  injected), zero-handle `FileIdentity` backup/reservation checks, loopback
  40/41-byte readiness and handover-v1 signaling, and zeroized OS-protected
  reconnect envelopes (`noxa-devicetrust` public-key validation). Windows Win32
  process-supervisor handoff, DPAPI protection, `MoveFileW` mapped-exe renames,
  and `GetWindowPlacement`/`SetWindowPlacement` plug in behind portable traits
  (`ProcessLauncher`, `HandoverPlatform`, `SecretProtector`,
  `WindowPlacementBackend`, `ExclusiveRename`) without `unsafe` in portable
  code; logging goes through `tracing`.
- `noxa-client-audio`: the voice engine that the browser provided before.
  Microphone processing (echo cancellation, noise suppression, gain, voice
  activation, push-to-talk), Opus with FEC and DTX, adaptive jitter buffer,
  per-user volume, limiter, spatial mixer and microphone check. Devices are
  WASAPI streams from `noxa-client-win32`; other platforms report
  `Unsupported`. Device IDs saved by the browser client name no Windows device
  and become the default device, reported once.
- `noxa-ui` (Phase 7 Wave 7E): native `egui` 0.38.1 design-system crate and
  desktop UI shell (`#![forbid(unsafe_code)]`, pure-Rust `egui` with
  `default-features = false` so `epaint_default_fonts` / `OFL-1.1` /
  `Ubuntu-font-1.0` are excluded, zero GPU/OS dependencies in CI, zero `ring`,
  clean `cargo-deny` pass). Embeds local `Outfit` and `JetBrains Mono` variable
  fonts with LICENSE files, ports all 5 visual themes (`Midnight`, `ArcticDark`,
  `ConsoleDark`, `Light`, `HighContrast`), reusable AccessKit-labeled widgets
  (enforcing hover tooltips on icon-only buttons and omitting them on buttons
  with visible text), deterministic 30 FPS / 1.1s speaking-ring / toast /
  updater animations with reduced-motion support, full sound (33) and localized
  speech (129 EN + 129 DE) catalogs referencing existing
  `client/frontend/src/assets/{sounds,speech}` WAV files without binary
  duplication, declarative `UiState`/`UiAction` model bridging `noxa-client`,
  and complete screen/panel renderers (`top_bar` frameless chrome per ADR-001,
  `login`/TOFU/rules, `sidebar` channel tree & voice dock, virtualized
  10,000-message `chat` + DMs + rich composer, adaptive `stage`, and `modals`
  including all 10 Settings tabs, Admin/Roles/Moderation/Audit/Webhooks/Invites,
  Unified Search, Quick Switcher, and Updater). Live OS window hosting
  (`eframe`/Win32 snap-layout flyout) waits for the desktop binary host wrapper.
  Large modules are split by area so features can land in parallel: `src/model/`
  (one file per area, all re-exported from `model`; `UiState` in `state.rs`,
  `UiAction` in `actions.rs`), `src/views/chat/` (`dm`, `header`, `body`,
  `message_row`, `rich_text`, `attachments`, `poll`, `link_preview`,
  `lightbox`, `files`,
  `thread`, `composer`) and `src/views/modals/` (one file per dialog,
  `settings/` one file per page with its render and reset-defaults functions,
  `admin/` one file per tab).

- `noxa-cmd-client` (Phase 7 desktop host binary, `noxa-client`): runnable
  native Rust desktop host binary composing `noxa-client` (`App`, `EventSink`,
  `DesktopHooks`, `settings`, `identity`, `tofu`, `runtime`, `app/`, `e2ee/`,
  `ratchet/`, and `desktop/` controllers: `TrayController`, `HotkeyManager`,
  `NativeToastManager`, `GamingOverlayController`, `DisplayCapturePower`,
  `FileSingleInstanceLock`, startup bootstrap), `noxa-ui` (`NoxaUiShell`,
  `UiState`, `UiAction`, 5 themes, 33 sound + 129 EN / 129 DE speech catalogs),
  and `noxa-client-updater` (`UpdaterEngine`, `RecoveryManager`, real
  `--noxa-update-supervisor` runner awaiting child `UpdateReadiness` and
  rolling back on crash/timeout, plus post-update `StartupConfirmation::confirm`
  on relaunched clients). Ships a native GPU window host (`EframeWindowHost` /
  `NoxaEframeApp` built on `eframe 0.38.1` with `glow` + `accesskit` + `x11`
  (on Windows `wgpu` with Direct3D 12 where OpenGL does not work, ADR-020)
  and `winit/wayland-dlopen`, frameless ADR-001 `1280×800` / min `960×600`
  viewport with 5px edge resize and clean `on_exit` shutdown), deterministic
  software `egui::Context` `HeadlessWindowHost` (`--headless`), CLI parsing
  (`--version`/`-version`, `--noxa-update-supervisor`, `--data-dir`,
  `--assets-dir`, `--headless`, `--max-frames`, `--minimized`, `--connect`,
  `noxa://` protocol URLs, and secret-free `--print-diagnostics`), confined
  `cap-std::fs::Dir` local WAV cue resolution (`AudioCueResolver` +
  `AudioPlaybackBackend`), and bidirectional `ClientUiBridge` wired with real
  E2EE DM + Olm Double Ratchet hooks (`HostE2eeHooks` + `HostRatchetHook` +
  `"olm_pending"` doorbell consumer), Argon2id + XSalsa20-Poly1305 encrypted
  identity backup export (`NOXAID1\0`, `0600` atomic write), and signed
  linked-device revocation (`App::revoke_device_for_tab`), verified end-to-end
  against `noxa-server::TcpServer` (`#![forbid(unsafe_code)]`, zero `ring`,
  all transitive crate licenses inside `rust/deny.toml`). Remaining items are
  Windows Win32/COM/WGC/WASAPI OS hardware backend adapters and live desktop
  GPU/screen-reader QA.
  `ClientUiBridge` lives in `src/bridge/`: `mod.rs` holds the struct,
  constructor, accessors and event drain; `dispatch.rs` holds the exhaustive
  event, outcome and `UiAction` matches, which only route to the area modules
  (`account`, `activity`, `admin`, `channels`, `chat`, `connection`, `desktop`,
  `dialogs`, `direct_messages`, `files`, `groups`, `notifications`, `polls`,
  `previews`, `settings`, `tabs`, `updater`, `voice`); `events.rs` and `helpers.rs` are
  shared. `presence.rs` compares rosters to tell joins, leaves and (forced)
  moves apart, `speech.rs` holds the spoken announcements and their queue, and
  `cues.rs` joins both with the notification settings. New behaviour goes into
  an area module. `src/video_host.rs` keeps the inline YouTube player, a WebView2
  child window (`noxa-client-win32/src/youtube_player.rs`, ADR-019), on the place
  that `link_preview` reserves for it in the chat.
- `noxa-cmd-server` (Phase 6 Wave 6E-2, `cmd/server/`): final runnable server
  binary (`noxa-server`) composing `noxa-server` (Waves 6A–6E-1 via
  `CompositeExtensionDispatcher`: `RolesAdminExtension`, `ChatContentExtension`,
  `FilesAssetsExtension`, and `MediaExtension` sharing
  `Arc<ConversationFileAccess>`) with PostgreSQL (`noxa-store`), `roles-v1`
  authorization (`ActiveRolePolicyBackend` + `FullAuthorityHandle`), WebRTC SFU
  (`noxa-webrtc` with E2EE media policy), managed TURN (`noxa-turn` +
  `managed_turn_config`), file transfers (`noxa-filetransfer` with fail-closed
  boot upgraded to live `RoleFileAccessGuard`), `noxa-health` (`/healthz`,
  `/readyz` gated on `serving_ready`, `/metrics` with `noxa_eventbus_*`,
  `/api/v1/schema/version`, streaming `/dl/`, WebSocket upgrade `/events`,
  `/hooks/` incoming webhooks, loopback diagnostics `/debug/voice`,
  `/debug/streams`, `/debug/stream-route`, `/debug/stream-timing`, opt-in
  `/debug/pprof/*`), `noxa-query` (TCP + SSH),
  `noxa-grpcserver`, `noxa-web`, `noxa-recorder`, `noxa-speechnames`,
  `noxa-retention`, CLI entrypoints (`--version`/`-version`,
  `rewrap-chat-keys`, `--reset-chat-keys`), shutdown grace reminders with
  second-signal skip, and ordered graceful shutdown. Zero `unsafe`, zero
  `ring`; `/debug/pprof/` serves only its index and `cmdline`; the Go runtime
  profiles answer 501.

## Verification crates

| Crate | Go unit | Product crate | Cases | State |
| --- | --- | --- | ---: | --- |
| `ntp-rs` | `internal/mediacc/ntp/` through `rust/ntp-rs/testdata/ntp/` | `noxa-ntp` | 341 | gated |
| `authorization-rs` | `internal/authorization/` through `rust/authorization-rs/testdata/authorization/` | `noxa-authorization` | 5040 | matches; gate open: literals, ADR-010, with the constants proof in `rust/authorization-rs/proof/`. Kept under 20 MB: the sweeps over actors, channels and capabilities are thinned (`rust/BRIDGE.md`), the Rust unit tests cover the rest. Of the 2169 generated inputs 1958 fail in Go, most on a policy that is not valid: the decisions rest on the 2870 own inputs |
| `safecast-rs` | `internal/safecast/` | `noxa-safecast` | 342 | matches; gate open: error cases, ADR-009 |
| `keyframe-rs` | `internal/mediacc/keyframe/` through `rust/keyframe-rs/testdata/keyframe/` | `noxa-keyframe` | 523 | gated |
| `netguard-rs` | `internal/netguard/` through `rust/netguard-rs/testdata/netguard/` | `noxa-netguard` | 550 | gated |
| `cc-rs` | `internal/mediacc/cc/` through `rust/cc-rs/testdata/cc/` | `noxa-cc` | 149 | gated |
| `updatemanifest-rs` | `internal/updatemanifest/` | `noxa-update` | 350 | gated; size allowed up to 13x by ADR-008 |
| `framecrypt-rs` | `internal/framecrypt/` through `rust/framecrypt-rs/testdata/framecrypt/` | `noxa-framecrypt` | 383 | gated |
| `chatcrypto-rs` | `internal/chatcrypto/` through `rust/chatcrypto-rs/testdata/chatcrypto/` | `noxa-chatcrypto` | 1246 | gated; the key file does not cross |
| `olmdir-rs` | `internal/e2ee/olmdir/` through `rust/olmdir-rs/testdata/olmdir/` | `noxa-olmdir`, `noxa-gocompat-ed25519` | 4071 | matches; gate open: literals, ADR-011 |
| `e2ee-rs` | `internal/e2ee/` through `rust/e2ee-rs/testdata/e2ee/` | `noxa-e2ee`, `noxa-gocompat-ed25519` | 1944 | gated; `GenerateX25519` does not cross |
| `admission-rs` | `internal/e2ee/admission/` through `rust/admission-rs/testdata/admission/` | `noxa-admission`, `noxa-e2ee-ratchet`, `noxa-gocompat-json`, `noxa-olmdir` | 11521 | matches; gate open: literals, ADR-014, with the constants proof in `rust/admission-rs/proof/` |

## Units

| Wave | Unit | Lines | Lane | State |
| ---: | --- | ---: | :-: | --- |
| 0 | `client/internal/wintoast/` | 26 | C | part (20 lines): Windows WinRT/COM toast backend and HKCU registry activator wait for real Windows desktop testing |
| 0 | `client/third_party/go-webview2/pkg/edge/` | 1295 | - | skip: not needed, no WebView2 (ADR-001) |
| 0 | `cmd/fuzzdiscover/` | 240 | - | skip: Go test tooling, dropped with Go |
| 0 | `internal/authorization/` | 1752 | B | matches (`authorization-rs`); gate open: literals, ADR-010 |
| 0 | `internal/chatcrypto/` | 202 | B | gated (`chatcrypto-rs`, through an adapter; the key file by the tests of `noxa-chatcrypto`) |
| 0 | `internal/defaultavatars/` | 18 | C | golden (555 lines) |
| 0 | `internal/e2ee/` | 219 | B | gated (`e2ee-rs`, through an adapter; `GenerateX25519` by the tests of `noxa-e2ee`) |
| 0 | `internal/e2ee/olmdir/` | 309 | B | matches (`olmdir-rs`, through an adapter); gate open: literals, ADR-011 |
| 0 | `internal/e2ee/ratchet/` | 174 | C | golden (18 lines) |
| 0 | `internal/framecrypt/` | 349 | B | gated (`framecrypt-rs`, through an adapter) |
| 0 | `internal/logging/` | 31 | C | golden (1148 lines) |
| 0 | `internal/mediacc/keyframe/` | 43 | B | gated (`keyframe-rs`, through an adapter) |
| 0 | `internal/mediacc/ntp/` | 24 | B | gated (`ntp-rs`, through an adapter) |
| 0 | `internal/mediacc/sim/` | 1 | - | skip: test helper |
| 0 | `internal/netguard/` | 26 | B | gated (`netguard-rs`, through an adapter) |
| 0 | `internal/quicconn/` | 60 | - | done: ported in `noxa-quicconn` (`quinn` 0.11 + `aws-lc-rs`, ADR-015) and wired into `noxa-server` / `noxa-cmd-server` |
| 0 | `internal/retention/` | 38 | C | part (16 lines): the rounds after a tick are checked in Rust only |
| 0 | `internal/rules/` | 96 | C | golden (102 lines) |
| 0 | `internal/safecast/` | 56 | A | matches (`safecast-rs`); gate open: error cases, ADR-009 |
| 0 | `internal/speechnames/` | 505 | C | part (2556 lines): `NewEngine` with the voice of the server image (only there is the blended style checked) and `Open` wait for that image |
| 0 | `internal/state/` | 855 | C | golden (69 lines) |
| 0 | `internal/tlscert/` | 256 | C | golden (299 lines) |
| 0 | `internal/traffic/` | 306 | C | golden (60 lines) |
| 0 | `internal/updatemanifest/` | 89 | A | gated (`updatemanifest-rs`) |
| 0 | `internal/updatepatch/` | 61 | C | golden (99 lines) |
| 0 | `internal/version/` | 682 | C | golden (9391 lines) |
| 0 | `internal/webrtc/nackgen/` | 289 | C | golden (65 lines) |
| 0 | `v1/` | 9446 | - | skip: generated from `proto/`, not ported |
| 1 | `client/internal/nativecapture/` | 453 | C | part (60 lines): Windows D3D11/WGC/DXGI Desktop Duplication, Media Foundation encoder/camera, GDI thumbnails and WASAPI/libopus backends wait for real Windows hardware testing |
| 1 | `cmd/mkpatch/` | 49 | C | golden (10 lines) |
| 1 | `cmd/signrelease/` | 171 | C | golden (8 lines) |
| 1 | `cmd/version/` | 287 | C | golden (31 lines) |
| 1 | `internal/broadcast/` | 466 | C | golden (41 lines) |
| 1 | `internal/config/` | 1150 | C | golden (117 lines) |
| 1 | `internal/e2ee/admission/` | 562 | B | matches (`admission-rs`, through an adapter); gate open: literals, ADR-014 |
| 1 | `internal/health/` | 271 | C | golden (116 lines) |
| 1 | `internal/mediacc/cc/` | 268 | B | gated (`cc-rs`, through an adapter) |
| 1 | `internal/webpush/` | 375 | C | golden (88 lines) |
| 2 | `internal/e2ee/durable/` | 2149 | C | golden (17 lines) |
| 2 | `internal/integrationevents/` | 136 | C | golden (16 lines) |
| 2 | `internal/mediacc/gcc/` | 1513 | C | golden (338 lines) |
| 2 | `internal/netproto/` | 4277 | C | golden (846 lines) |
| 3 | `cmd/e2e/` | 2538 | C | golden (47 lines) |
| 3 | `cmd/loadtest/` | 1064 | C | golden (49 lines) |
| 3 | `internal/botvoice/` | 214 | C | golden (159 lines) |
| 3 | `internal/connectionbenchmark/` | 627 | C | part (9 lines): sans-IO rtc-ice 0.21.5 does not yet gather external STUN/TURN reflexive or relay candidates |
| 3 | `internal/devicetrust/` | 179 | C | golden (36 lines) |
| 3 | `internal/linkpreview/` | 879 | C | golden (82 lines) |
| 3 | `internal/metrics/` | 479 | C | golden (272 lines) |
| 3 | `internal/nativesender/` | 495 | C | part (34 lines): sans-IO rtc-ice 0.21.5 does not yet gather external STUN/TURN reflexive or relay candidates (relay-only policy fails closed) |
| 3 | `internal/nativesender/sendertest/` | 194 | C | golden (11 lines) |
| 3 | `internal/web/` | 427 | C | golden (28 lines) |
| 3 | `internal/webrtc/` | 13709 | C | golden (204 lines) |
| 4 | `internal/recorder/` | 2672 | C | golden (36 lines) |
| 4 | `internal/store/` | 9287 | C | golden (268 lines) |
| 5 | `cmd/migrate/` | 94 | C | golden (13 lines) |
| 5 | `cmd/role-setup/` | 173 | C | golden (18 lines) |
| 5 | `internal/auth/` | 1290 | C | golden (87 lines) |
| 5 | `internal/channels/` | 662 | C | golden (30 lines) |
| 6 | `cmd/adduser/` | 154 | C | golden (18 lines) |
| 6 | `internal/deviceproof/` | 211 | C | golden (20 lines) |
| 6 | `internal/eventbus/` | 775 | C | golden (32 lines) |
| 6 | `internal/filetransfer/` | 3157 | C | golden (65 lines) |
| 6 | `internal/turn/` | 875 | C | golden (43 lines) |
| 7 | `client/` | 30658 | C | part (93 lines): native `eframe` GPU window host, E2EE DM / Olm doorbell consumer, encrypted identity export, linked-device revocation, and `--noxa-update-supervisor` are wired; Windows Win32/COM/WGC/WASAPI OS hardware backend adapters and real desktop GPU/screen-reader QA wait for live Windows hardware testing |
| 7 | `internal/query/` | 2160 | C | golden (55 lines) |
| 7 | `internal/server/` | 23231 | C | golden (41 lines) |
| 8 | `internal/grpcserver/` | 2415 | C | golden (54 lines) |
| 9 | `cmd/server/` | 1241 | - | done |
