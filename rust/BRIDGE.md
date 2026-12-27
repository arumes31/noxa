# What crosses the rust-anything bridge

How each Go unit of waves 0 to 2 can be checked against its Rust port with
rust-anything 6.4.0, what the tool refuses, and what replaces the bridge
where it cannot be used. `rust/MAP.md` has the lane of every unit.

The lanes are a first sorting. They come from running `bridge` on each unit
in a throwaway copy (commit 30aa0fcd) and from the unit's imports, not from
reading all of its code.

## Lane B: a Go adapter in `testdata/`

The bridge carries plain values only: strings, booleans, integers, floats,
slices of them, and structs of plain fields declared in the unit. A type of
another package (`time.Time`, `netip.Addr`, `ed25519.PublicKey`,
`io.Reader`, `context.Context`), a pointer, a function, an interface, and
every method keep an export in Go. An adapter repeats such exports with
plain types.

Rules for an adapter:

- It lives in the verification crate, in `rust/<unit>-rs/testdata/<name>/`.
  Go's `./...` leaves `testdata` out, so the app's build, tests and linters
  do not see it. `gofmt -l .` does, so it must be formatted.
- One adapter function per export of the unit, with the same name. None is
  left out.
- It converts types and does nothing else: no clamping, no error
  rewriting, and no value of its own for anything the unit reads. Two
  things may stay at Go's zero value, and the adapter's comment names
  them: a field of another package's struct that the unit never reads
  (checked in the unit and in the functions of that package it calls, at
  the version in `go.mod`), and a parameter the unit ignores (`_`). For cc
  that is the time of the two feedback methods, and of pion's types the
  header's version, padding and marker bits, payload type and timestamp,
  and the RTCP headers, sender SSRCs and delta types; `MarshalSize`,
  `GetExtension` and `TransportCCExtension.Unmarshal` of `pion/rtp`
  v1.10.6 read none of them.
- An input that is `null`, a list element that is `null` and a struct
  without some of its fields are decoded by Go, by the rules of
  `encoding/json`, before either side is called: the Go original and the
  Rust port get the same decoded value. The port sees `null` only for a
  nil slice. Each adapter crate records such inputs.
- For a type with methods (`keyframe.FeedbackGate`) the adapter takes the
  list of calls and returns the list of results, so one recorded case is one
  life of the value.
- It keeps the `error` result of an export. `gate` asks for a recorded
  failing case of every bridged function that returns an error, so an
  adapter does not remove that check, and it is never written to get past
  it.
- A value returned next to an error is not compared. The generated wire
  carries either the answer or the error text, so where Go returns both
  (`olmdir.VerifyResetChain`: the pin it was given; its adapter: the
  fetches so far) only the error is recorded and checked. A unit whose
  callers read such a value needs it in the answer: the adapter returns
  the error as a field then, as for `framecrypt`. `rust/MAP.md` names the
  functions where this holds and that no caller reads the value.
- A clock, random numbers, the environment and files become parameters of
  the adapter function. `bridge` refuses an export that reads them; it does
  not look into what an adapter calls.
- Nothing under `internal/` changes.
- That no export is left out is checked by review: the tool compares the
  port with the adapter, not the adapter with the package.

How 6.4.0 supports it (`docs/how-it-works.md`, "A larger port by decision";
CHANGELOG 6.4.0, #2861; checked on `ntp-rs`):

- `rust-anything.json` has `"root": "testdata"` and `"unit": "<name>/"`. The
  root is relative to the crate folder.
- `bridge` cannot write that by itself. From the repository root it does not
  find a unit under `testdata` ("no unit or source file"), because Go
  discovery skips that folder. With `testdata` as the root it works, but the
  crate folder must be empty and it writes the root as an absolute path. So
  the adapter is bridged from a staging folder and moved in, and `root` is
  then set by hand. That is the one line of `rust-anything.json` not written
  by the tool:

  ```sh
  mkdir -p rust/stage/testdata/ntp      # put adapter.go here
  rust-anything bridge rust/stage/testdata ntp/ -o rust/ntp-rs
  mv rust/stage/testdata rust/ntp-rs/ && rmdir rust/stage
  # in rust/ntp-rs/rust-anything.json: "root": "testdata"
  ```

- `record` finds the Go module above the root. `recorded-from.json`
  fingerprints `go.mod`, `go.sum`, the adapter and the package it drives
  (`internal/mediacc/ntp/ntp.go`), so a change of the original makes the
  recording stale.
- `size` counts the adapter and every non-test file of the same-module
  packages it imports, directly or through others. The adapter's own lines
  are part of the original's count: for ntp 41 lines, 24 of them the unit.
- Size decisions are read from `<root>/rust/`, which is
  `rust/<unit>-rs/testdata/rust/obligations-decisions.toml` and
  `DECISIONS.md` there, not from `rust/` of the repository. No such file
  exists. A size exception for an adapter crate would be written there, by
  the owner's decision.

`ntp-rs` is the model: 4 exports, 4 adapter functions with a time as Unix
nanoseconds, 341 recorded cases (199 own, 142 generated), all match, gate
passed, 42 lines of Rust for 41 lines of Go. Nanoseconds are enough here:
the unit reads a time only through `UnixNano()` and returns times from 1900
to 2036.

What the recording showed about Go there: `uint32(f)` of a float outside
the range of `uint32` is not defined by the language, and `ToNTP` reaches it
for times before 1900 and from 7 February 2036 06:28:16 UTC on (and for
the last nanoseconds before it, where the seconds as a float are already
2^32). Measured
with Go 1.27.5 on linux/amd64 and on linux/arm64 (emulated), 16 times and
again with `time.Unix(-2208988801, 0)`, a year before it and Go's zero
time:

| Time | amd64 | arm64 |
| --- | --- | --- |
| 1900 to the rollover in 2036 | exact | the same |
| Before 1900, on a whole second | seconds wrap, fraction 0 | the same |
| Before 1900, between seconds | the seconds are cut towards 1900 and wrap, the fraction wraps too: half a second before 1900 is `0x80000001` | the same |
| From the rollover on | seconds wrap, fraction 0 | seconds wrap, fraction `0xFFFFFFFF` |

`ToNTP32` holds the high 16 bits of that fraction, so from the rollover on
its low 16 bits are 0 on amd64 and `0xFFFF` on arm64. `ToTime32` answers
the same on both for every reference: it takes the high 16 bits of the
reference's seconds and nothing of the fraction. One second before 1900
both give `0xFFFFFFFF00000000`, one nanosecond before it both give 0. arm64 was not measured on real hardware.

For example `ToNTP` of the last nanosecond of `int64` is
12208127759272116224 on amd64 and 12208127763567083519 on arm64. The server
image is built for both. The Rust port gives the amd64 answer on every
platform; `rust/MAP.md` lists that under "Known differences from Go".

### A type with methods: `keyframe-rs`

`internal/mediacc/keyframe/` exports the type `FeedbackGate` with two
methods and three constants, and no function. Its adapter has one function
for the type, `FeedbackGate(steps []Step) Life`: it makes the zero value,
calls `Deferred`, then `Allow` and `Deferred` for every step, and returns
all answers. A step's time is `time.Unix(NowSec, NowNsec)`, so Go's zero
time and times outside the years 1678 to 2262 are recorded too. Each
constant is a function without parameters. 523 recorded cases (330 own,
193 generated), all match, gate passed, 128 lines of Rust for 73 lines of
Go. When the adapter's struct changes, `refresh` does not write the new
shape into `rust-anything.json`; the manifest is taken from a new `bridge`
of the adapter in a staging folder, and the generated inputs are
snapshotted again.

What the tool does with such an adapter:

- A slice of a struct declared in the adapter crosses, also inside another
  struct. In `port.rs` both are `serde_json::Value`, with the Go field names
  as keys.
- The generated inputs hold `null` for a slice parameter, which Go takes as
  the nil slice. The generated `Vec` parameter refuses it, so the port's
  parameter is `Option<Vec<..>>`, followed by `rust-anything refresh`.
  `refresh` keeps the hand-set `root`.
- A function without parameters is recorded once.
- `gate` skips its held-out step for Go, so the recorded cases are the only
  inputs compared. `inputs/gen.go` has to reach every branch by itself.

What the recording showed about Go there: `Time.Sub` does not wrap. For two
times further apart than a `Duration` holds it gives the largest or the
smallest duration, so a request far after the last forwarded one is
forwarded, and the other way round it is deferred. And the gate takes Go's
zero time for "never forwarded": after a request forwarded at the zero
time, the next backlogged request is forwarded however soon it comes. The
port keeps both, with `Time::sub` and `Time::is_zero` of
`noxa-gocompat-time`.

### An address as bytes: `netguard-rs`

`netguard.Public` takes a `netip.Addr`. Its adapter takes the bytes of the
address and its IPv6 zone and builds the address with
`netip.AddrFromSlice` and `WithZone`, so there is no text to parse and no
error to repeat. Any number of bytes other than 4 and 16 is the zero
`Addr`. A `null` for the bytes is Go's nil slice and the zero `Addr` too;
the generated code hands the port an empty list for it. 550 recorded cases
(453 own, 97 generated), all match, gate passed,
55 lines of Rust for 35 lines of Go.

`record` with generated inputs left out between 1 and 3 of 218 inputs, other
ones on every run, with "the driver skipped it". That is the loss on a
loaded machine `rust/tools/parity.sh` names. The snapshot in
`inputs/generated.jsonl` was taken from a run with `--allow-dropped`, which
then dropped none: 97 inputs recorded and 121 do not fit Go's types. The
committed recording is made from the fixed files and drops nothing.

What the recording showed about Go there: an IPv6 address with a zone is
never public, also a global one such as `2606:2800:220:1:248:1893:25c8:1946%eth0`,
because `netip.Prefix.Contains` is false for every address with a zone and
the unit asks whether `2000::/3` contains the address. An IPv4-mapped IPv6
address loses its zone in `Unmap`, so `::ffff:93.184.216.34%eth0` is public.

### Errors in the life of a value: `cc-rs`

`internal/mediacc/cc/` exports `FeedbackAdapter` with three methods, two of
them returning an error, the type `Acknowledgment` with `String`, and two
constants. Its adapter has `FeedbackAdapter(steps []Step) ([]Result, error)`:
a step is the `OnSent` calls, then the `OnTransportCCFeedback` calls, then
the `OnRFC8888Feedback` calls, so every generated value is a valid life and
no method name crosses as text. The pion types are structs of the fields
the unit reads, times go in as `time.Unix(sec, nsec)` and come out as
seconds and nanoseconds (the arrivals of TWCC count from Go's zero time,
which Unix nanoseconds cannot hold), and every acknowledgment carries what
`String` prints. The port keeps such a time in `noxa-gocompat-time`, whose
tests hold what Go's `time.Unix`, `Add`, `Sub`, `UnixNano` and `IsZero`
answer, also at the ends of the range. 149 recorded cases (145 own, 4
generated), 36 of them failing lives, all match, gate passed, 582 lines of
Rust for 484 lines of Go.

What the tool does with such an adapter:

- The first error of a call ends the life and is the error of the adapter
  function. A first version went on after an error and returned its text
  in the result. All cases matched and `gate` failed `literals`: "4
  recorded values are written into the port, and the original spells out
  none of them", among them both error texts. The check reads the adapter,
  not the package it imports, and a text in a result is a recorded value,
  which the text of a returned `error` is not. So what a value does after
  a failed call is not recorded; the Rust tests check it.
- `literals` passes with a remark about one value, 48862 (`0xBEDE`), the
  profile of one-byte RTP header extensions. The Go unit takes it from
  pion's `rtp`; the port has pion's `Header.MarshalSize` and `GetExtension`
  in its own `Header`. The tool offers a `// recorded-literal:` mark for
  such a line. That is the owner's decision and is not made.
- The generator fills such nested structs badly: 4 of 202 generated inputs
  fit the Go types (the run with `--allow-dropped` dropped none). Past its nesting limit it writes `null` for a field,
  which Go reads as the zero value; `port.rs` takes such fields out before
  decoding.
- A `[]byte` field inside a struct is given as a list of numbers.
- The keys of a struct result need not be in Go's order: `port.rs` returns
  them sorted and the cases match.

What the recording showed about Go there:

- `OnSent` tests `hdrExtensionID != 0` on an interface value. That compares
  a `uint8` with an `int` and is always true, so the extension id 0 is used
  like any other id.
- The arrival of a TWCC feedback is Go's zero time plus the reference time
  and the deltas. A packet received with reference time 0 and delta 0 has
  the zero time as its arrival, which is also what "not received" looks
  like.
- `String` prints `UnixNano` in milliseconds, and `UnixNano` wraps outside
  the years 1678 to 2262: a packet sent at the zero time prints
  `DEPARTURE: -6795364578871`.
- A delta in microseconds that does not fit in nanoseconds wraps, and so
  does the size of a packet at the ends of `int`.
- The history has one key space: a packet sent without a transport
  sequence number on SSRC 0 is found by a TWCC feedback, and a packet with
  one by an RFC 8888 report for SSRC 0.
- Of two header extensions with the same id the first one counts, also when
  it is too short and the second one is not.

### Constants of the package: `authorization-rs`

`internal/authorization/` is checked through an adapter with one function
for each export: 5040 recorded cases (2871 own, 2169 generated), 3430 of
them errors, all match, error texts included. The gate fails one check:

```
FAIL  literals     139 recorded values are written into the port, and the original spells out none of them: "administrator" (rust/crates/noxa-authorization/src/capabilities.rs:42), "view_channel" (...:43), ...
```

The values are what the package exists to define: the 37 capability keys
with their groups and their English and German labels, the reasons of a
decision (`role_grant`, `member_override`, ...), the names of the starter
roles and the three limits of a role picture. The Go adapter gets all of
them from `internal/authorization` and spells out none, and `literals`
reads the unit's own files, which for an adapter unit is the adapter, not
the package it imports. (`size` does count the imported package: 2301
lines of Go with the adapter.) Two layouts were tried and fail alike: the
adapter in `testdata/` with `"root": "testdata"`, and the adapter bridged
with the repository as root. Returning numbers for keys and reasons
instead of their texts would pass the check and hide exactly what a
client reads, so it was not done.

This holds for every adapter unit whose results are constant texts or
numbers of the package: a catalog, names of kinds, limits.

The owner decided to leave the check open and to prove the constants
another way (ADR-010): `rust/authorization-rs/proof/constants.go` prints the
constants of the Go package into `constants.txt`, `rust/tools/parity.sh`
checks that the file is what the program prints, and a test of
`noxa-authorization` compares the file with the constants of the port,
whole. A unit like this one gets the same three parts and its own ADR. The
form is the same for every crate: `rust/<unit>-rs/proof/constants.go`
prints `proof/constants.txt`. `parity.sh` refuses a crate whose open check
is `literals` without that pair, and its ADR heading names the Go package
(`internal/authorization/`), not the adapter folder.

What the adapter does there:

- A method of `RoleEvaluator` takes the policy its evaluator is made of.
  `Evaluate` takes lists of users, channels and capabilities and answers
  every combination; `Evaluator` answers the other methods for a list of
  queries.
- `Authority` is one function: the first policy and a list of steps, one
  for each call of a method. The storage, the reconciliation and the
  `validate`, `commit`, `effect` and `noLiveSession` callbacks are scripted
  in the step: what each answers, and with which error. The result lists
  for each step the error, whether it is `ErrAuthorizationUnavailable`, the
  policy, and which callbacks ran with which revisions. `TryWithPolicy`
  inside the effect of `WithExclusivePolicy` gives `ErrAuthorizationBusy`
  without a second thread. What needs a second thread (a writer that waits
  behind a reader) is in the Rust tests only.
- A context is a number: live, cancelled, past its deadline. The storage
  of a step can cancel the caller's context in the middle of a commit.
- A nil list goes to Go as nil and an empty one as empty: the inputs hold
  a real `null` for every list of a policy, of a change and of the users of
  a preview. A `*string` and a `*int32` are a flag and a value.

What the adapter cannot pass, and why:

- A nil `context.Context`, a nil `effect` or `commit`, a nil
  `PolicyBackend` or `ReconcilePolicy`, a nil `*RoleEvaluator` and the zero
  `Authority{}`: Go panics or answers `ErrAuthorizationUnavailable`; the
  Rust types have no such value. A nil `validate` and a nil
  `noLiveSession` are passed.
- A string that is not UTF-8: JSON cannot carry it and a Rust `String`
  cannot hold it.
- A list that comes out of Go nil is given as empty.
- A deadline in the future, and a context cancelled by another thread
  during a call.

What the recording showed about Go there:

- Nil and empty lists behave the same in every function recorded.
- `Revision++` wraps at the largest `int64`, and so does the position of a
  role that a new role pushes up. The port wraps too.
- `png.Decode` decides whether a role picture is valid, and what it
  accepts depends on the 4096-byte buffer zlib puts around the IDAT
  reader: bytes after the end of the compressed stream are an error only
  when they are in a chunk the buffer has not read past. `noxa-gocompat-png`
  repeats that; a corpus of 6208 files with Go's verdicts checks it.
- Of the 2169 generated inputs Go accepts, 1958 end in an error, most on
  a policy that is not valid. The decisions rest on the own inputs.

Measured with a Go program and not recorded, because the port differs
there: `Authority.reload` compares the stored policy with
`reflect.DeepEqual`. Storage that answers the same policy at the same
revision with a nil list where it had an empty one, or the other way
round, is reconciled once more by `RefreshIfChanged` (measured for the
permissions of a role and for the members: one more call each; none when
the lists are the same kind). Rust has one empty list, compares with `==`
and does not reconcile. It is a known difference in `rust/MAP.md`.

The recording is kept under 20 MB (decided by the owner; it is 19.1 MB,
the own inputs 7.0 MB). Whole: every call of the Go tests, every way a
policy is refused, every limit with the value before and after it, every
kind of change by the owner where it is not one of many, the lives of an
`Authority` in the open state. Thinned, by `thin` in `inputs/gen.go`: each
actor with each change (the owner gets one in 17 of the changes that are
many of a kind, the administrator and a moderator one in 37, the others
one in 199), each actor with each channel and parent, the previews in
each scope, the evaluator's answers about each pair of users (a quarter)
and, for the policies of the tests, an eighth of the capabilities each;
one policy is still asked every capability for every user in every scope.
A call is printed a second time with `null` for its empty lists only when
its line is shorter than 4096 bytes. The Rust tests of `noxa-authorization`
are the Go tests of the package and cover the rest. Compared with the
12740 cases recorded before the thinning, no outcome is gone: the same
error texts for each function (but for the name of the capability in
one), the same kinds of change with each result, the same reasons with
both answers, and for an `Authority` the same results of each method in
each state of the context. What the thinning dropped was added again as
single calls.

### `internal/webrtc/nackgen/` stays in lane C

Checked by reading the unit, not by a run. What decides which packets are
asked for again is `collect` and `receiveLog`, both unexported, so an
adapter in `testdata/` cannot call them. The exports reach them one way
only: `Generator.BindRTCPWriter` starts a goroutine that calls `collect` on
every tick of a `time.NewTicker` and sends the result with a sender SSRC
from `rand.Uint32()`. Neither is a parameter, and neither can become one
without changing `internal/`.

A list of calls cannot make that the same on every run:

- How many ticks pass between two scripted packets is decided by the
  scheduler. With `MaxNacksPerPacket` the answer of a tick depends on how
  many ticks came before it.
- A tick with nothing to ask for writes nothing, so the adapter cannot
  count ticks, and "nothing was sent" could only be a timeout.
- Every packet carries the random sender SSRC, and the order of the packets
  of one tick is the order of a Go map.

Only the size check of `Factory.NewInterceptor` (an error for a history
that is not a power of two from 64 on) has the same answer every time.
The unit stays in lane C. A Go program outside the package meets the same
limit there; `generator_test.go`, inside the package, calls `collect` with
a fixed sender SSRC.

### Randomness a unit reads by itself

`framecrypt`, `chatcrypto` and `e2ee` take no reader: they read the global
`crypto/rand.Reader` (`rand.Int`, `rand.Read`, `io.ReadFull(rand.Reader, ..)`).
That variable can be set, so an adapter
makes the bytes a parameter without a change under `internal/`: it puts a
reader of the given bytes in place under a mutex and puts the old one back
when the call returns. Recording the same inputs twice gives the same file.

What the reader does after the given bytes is part of the adapter:

- `rand.Read` and `rand.Int` end the program when the reader fails, so the
  reader for a unit that uses them (`framecrypt`, `chatcrypto`) yields zeros
  after the given bytes.
- A unit that returns the reader's error (`e2ee`) gets a reader that ends
  with `io.EOF`, so a call with too few bytes is its recorded failing case.

The Rust product crate takes the random source as a value for the same
reason, but only with its feature `deterministic-for-parity`: the
verification crate names it in its `Cargo.toml`, the crate's own tests get
it through a dev-dependency on the crate itself, and a product crate never
turns it on, so normal callers have only the functions that read the
operating system (`getrandom`). A nonce or a key given by the caller is a
way to use one twice.

`framecrypt` draws a send count the way Go's `rand.Int` does: two bytes,
and again while the number is not below 0xffff. Go's loop has no bound
(`crypto/rand/util.go`), so the port's has none either; with a source that
only yields 0xffff both never return, which only the feature can arrange.

### What the wire does with a `[]byte`

Found on `framecrypt-rs`, and the same in the later adapter crates:

- An argument that is a `[]byte` reaches the port as a list of numbers
  where the tool gives the call its binary form (`CanonicalH264`), and as
  base64 text, null for a nil slice, where the call crosses as JSON
  (`SplitAnnexB`, whose result can be null, and `Encryptor`, which takes
  structs). The input files write a list of numbers in both cases.
- A recorded result holds a `[]byte` inside a struct as base64, and a
  `[][]byte` as lists of numbers.
- Go's nil slice is recorded as `null` and an empty slice as `[]`, and the
  comparison tells them apart. `SplitAnnexB` returns nil where there is no
  NAL unit, so the port returns `null` there.
- A function with more than one result crosses as a list of the results.
  A struct crosses with its Go field names, or its `json` tags if it has
  them.
- Which form a call takes is the tool's choice and can change with
  `refresh`. The generated `go/<unit>.go` says it: a wrapper that calls
  `rustAnythingCall` crosses as JSON, one commented "binary wire, no JSON"
  does not. In the binary form a `[]byte` is a list of numbers in both
  directions, also inside a struct; a port that answers with base64 there
  fails with "the port returned ... where the original returns a list".

### A type with methods: `framecrypt.Encryptor`

One adapter function, `Encryptor(random, calls)`, is one life of the value:
it takes the bytes `crypto/rand` yields and a list of calls (`SetKey`,
`Activate`, `Retire`, `RetireOne`, `Forget`, `Active`, `EncryptH264`,
`EncryptOpus`) and returns one result per call. The error of a call is text
in its result, with a flag for `errors.Is(err, ErrNoKey)`, because a later
call must still run; the function itself returns no error. The first send
count of an SSRC is the two random bytes read big-endian, drawn again when
they are `0xffff`, as `rand.Int(rand.Reader, 0xffff)` does.

383 recorded cases (300 own, 83 generated), all match, gate passed (with
`SplitAnnexBCount` added as a scalar-return canary adapter helper), 486
lines of Rust for 426 lines of Go (the adapter and the unit).

### `internal/chatcrypto/`: lane B for the ring, tests for the key file

Triaged as lane C because `LoadKEKRing` reads, checks and creates a key
file. The rest is pure once the ring is loaded, and `LoadKEKRing` also takes
the ring as text (the value of `NOXA_CHAT_MASTER_KEY`). So the adapter has
one function per method of `KEKRing` (`Wrap`, `Unwrap`, `NewestID`, `IDs`,
`Fingerprint`), each loading the ring from that text first, and
`WrappedLen`. Every parse error of the ring is the error of each function.
`Wrap` takes the 24 bytes `crypto/rand` yields for the nonce; `IDs` sorts,
because Go returns map order.

A first adapter drove one ring with a list of calls, like `Encryptor`. It
matched on every case and failed the gate's `literals` check: the error of a
call was text inside a result, and the check takes a result text that the
port spells out and the adapter does not ("unwrapping scope key failed
(wrong chat master key?)") for a copied answer, although the Go unit spells
it out too. As the error of a function the same text is compared and not
flagged. A ring has no state that a call changes, so one function per
method loses nothing.

What does not cross: the key file (`path`, `allowCreate`): its permission
check, creating it, refusing to create it where history exists, never
overwriting it. The tests of `noxa-chatcrypto` are the Go tests of those
paths, ported, and the scanner's limit of 64 KiB for a line, which is too
long for a recorded case.

1,246 recorded cases (448 own, 798 generated), all match, gate passed, 456
lines of Rust for 272 lines of Go. The wrapped keys in the inputs are made
by Go's `secretbox` with fixed nonces, so `Unwrap` opens what Go sealed, and
`Wrap` with the same nonce must give the same bytes.

### `internal/e2ee/`: everything but `GenerateX25519`

The adapter has one function per export and per method of `KeyRecord`; keys
of `crypto/ed25519` cross as bytes, the nonce of `EncryptFileChunk` is a
parameter. 1,944 recorded cases (870 own, 1,074 generated), all match, gate
passed, 543 lines of Rust for 307 lines of Go.

`GenerateX25519` is not in the adapter. It calls
`ecdh.X25519().GenerateKey(rand.Reader)`, and from Go 1.26 on `crypto/ecdh`
ignores the reader it is given unless the program runs with
`GODEBUG=cryptocustomrand=1`. So the key cannot be made a parameter and
the error cannot be reached, and the adapter does not set a debug switch
the product does not run with. `noxa-e2ee` has `generate_x25519_with`,
which takes the 32 random bytes; its test is the key pair of RFC 7748
section 6.1, and that the public key is what `x25519` makes of the private
one.

`EncryptFileChunk` is compared whole, because its nonce is a parameter:
same nonce, same bytes. `DecryptFileChunk` opens chunks that Go sealed.

Ed25519 is `noxa-gocompat-ed25519`, a crate of its own on `ed25519-dalek`:
Go's private key is the seed and then the public key, and Go signs with the
seed and hashes the public half as it is, whether or not the two belong
together. `ed25519-dalek`'s `SigningKey` derives the public half, so the
crate signs through `hazmat::raw_sign` with the public half given. Recorded:
halves of two keys, public halves of small order and not canonical. Not
recorded, and the one difference: a public half that is no curve point.
Go's verification is the one `ed25519-dalek` calls `verify` (not
`verify_strict`): it accepts keys of small order and refuses a signature
whose `S` is not below the group order; both are recorded.

What the adapter cannot pass: a signing key of another length than 64
bytes to `NewPreKeyBundle` (Go panics, and the Rust function takes 64 bytes
by type), and a string that is not valid UTF-8 (JSON replaces the bytes).
A nil slice is passed as JSON `null` and an empty one as `[]`, for every
slice of every function, and the port answers `null` where Go answers nil.

### An adapter must not narrow what Go can receive

A value the adapter cannot express is never recorded, and the port can
differ from Go exactly there while the gate passes. So for each parameter:

- A slice is passed as nil and as empty. The generator must print JSON
  `null` for nil: a helper that turns a `[]byte` into a list of numbers
  prints `[]` for both unless it returns nil for nil. The first generators
  of `framecrypt-rs`, `chatcrypto-rs` and `e2ee-rs` did that; they print
  `null` now, and each slice has a nil and an empty case.
- A parameter keeps Go's type and width (`uint64` epochs, `uint32` SSRC,
  `uint16` key ids, `[32]byte` keys), so every value of it can be written.
- What stays out is written down per unit in `rust/MAP.md` ("Known
  differences from Go"): the zero value of a type with a constructor, a nil
  pointer, a string that is not valid UTF-8, an input on which Go panics.

### `internal/e2ee/olmdir/`: `literals` stays open

Ported as `noxa-olmdir` and `rust/olmdir-rs`. 4,071 recorded cases (2,080 own, 1,991
generated), all match; 719 lines of Rust for 476 lines of Go (1.5x); every
gate check passes but one:

    FAIL  literals  6 recorded values are written into the port, and the
    original spells out none of them: "noxa-olm-directory-v1",
    "noxa-olm-v1", "tls-sha256:", "invalid Olm directory bundle",
    "noxa-olm-reset-v1", 1 more

The check takes a text that is a whole value in the recording, as an
argument or as a result, and a literal in the port or its product crate,
and asks whether the original spells it out. For an adapter unit "the
original" is the adapter folder alone: the Go package that does spell
these texts out, `internal/e2ee/olmdir`, is not read. One such text passes
(`e2ee-rs`: "noxa-dm-key-v1:"), three fail (the first `chatcrypto`
adapter).

Here the texts are the protocol: every valid bundle carries
`"version": "noxa-olm-directory-v1"` and `"protocol": "noxa-olm-v1"`,
every valid reset `"version": "noxa-olm-reset-v1"` and a reason of "lost"
or "restored", and the port must compare with them. Two of the six could
go ("invalid Olm directory bundle" is a result only of `PackageConstants`,
"tls-sha256:" alone is one input); four cannot without recording no valid
bundle. So the check cannot be met by an adapter for this unit. Nothing
was waived, and the inputs were not thinned. The owner decided (ADR-011):
the check stays open in `rust/gate-open.txt`, and
`rust/olmdir-rs/proof/constants.go` prints the constants and these texts
from the Go package into `proof/constants.txt`, which `parity.sh`
regenerates and compares and a test of `noxa-olmdir` holds the Rust
constants against. The same file holds what `encoding/json` reads and
writes for the package's types, which the package itself never does and
the adapter cannot carry (Go decodes an adapter's inputs before either
side is called); `rust/MAP.md` lists where the crate answers otherwise.

### `internal/e2ee/admission/`: `literals` stays open

Ported as `noxa-admission` and `rust/admission-rs`, with `encoding/json`
as `noxa-gocompat-json`. 11,521 recorded cases (9,161 own, 2,360
generated), all match, with the text of each of the 6,368 errors; 3,039
lines of Rust for 1,317 lines of Go (2.3x); every gate check passes but
one:

    FAIL  literals  11 recorded values are written into the port, and the
    original spells out none of them: "delivered",
    "noxa-olm-admission-v1", "invalid Olm admission", "tls-sha256:",
    "noxa-olm-v1", 6 more

It is the case of `olmdir` above. The texts are the protocol: a valid
manifest carries `"version": "noxa-olm-admission-v1"`, a purpose of
"chat", "edit", "delete" or "control" and a scope of "direct" or "group";
a valid envelope carries "noxa-olm-v1"; `ControlDisposition` answers
"delivered", "expired" or "invalid". The adapter folder spells none of
them out, and the Go package that does is not read. Nothing was waived,
and no input was taken out to meet the check. The owner decided
(ADR-014, and ADR-013 for the units that come after): the check stays
open in `rust/gate-open.txt`. The proof is there as for `olmdir`:
`rust/admission-rs/proof/constants.go` prints the constants, the two that
come from `internal/e2ee/ratchet` and these texts as the Go package shows
them into `proof/constants.txt`, which `parity.sh` regenerates and
compares and a test of `noxa-admission` holds the port against.

The gate names five of its 11 values. The other six were made visible in
a throwaway copy: a named text is taken from a longer one
(`"#delivered".split_at(1).1`), so that it is no literal, and the gate
names the next (a `concat!` does not do it, the gate reads through it).
Six of the 11 are texts of the wire: the five the gate names and
"media-key", the purpose of a binding. Five have nothing to do with the
unit: the start of an error text of Go's `encoding/json` in
`noxa-gocompat-json`, and four numbers of the generated `IsPrint` table
of `noxa-gocompat-strconv` (`0x2b73` and three more, counted as 11123
and so on). The recording keeps the line of each input, and with more
than 9,999 cases a number of five digits in any crate the port depends
on can be the line of some input. Seen here: such a number is counted
when it is written in hexadecimal too, and `86400` and the other
constants that are in the answers were not counted. ADR-014 has the
list. A unit with a recording that long should expect this, and it is
not the case ADR-013 decides in advance.

The adapter repeats the structs with their JSON names, takes a
`json.RawMessage` and the plaintext of a payload as bytes (so nil, empty
and text that is not UTF-8 cross), has one `Decode` function for each
type of the wire, and answers `Freeze` with the manifest it wrote into
and the text of its error, because Go changes the manifest before it
fails. `inputs/gen.go` gives long byte arguments as base64, which Go's
JSON reads into a `[]byte` as it reads a list. The recording is 17 MB and
its inputs 9 MB: the bounds of the wire (a part of 512 KiB, an envelope
of 24 KiB, a manifest of 128 KiB, 160 targets, JSON nested 10000 deep)
cannot be reached with little. A first list of 16,457 own inputs (37 MB)
was cut to 9,161 before anything was compared, for size alone: a change
of a text is recorded through `Validate` in every base and through the
other functions where the manifest stays valid, and the largest values
are given once. No `Freeze` that makes more than one part succeeds in the
recording (it would take 512 KiB of valid envelopes); the split shows in
the digests and lengths `Freeze` leaves in the manifest when it then
refuses the copies, and `Open` is recorded with several parts.

### One `encoding/json` for every ported type

Open work, not done yet. `noxa-gocompat-json` (written for `admission`)
reads and writes JSON as Go 1.27.5 does, for the part that unit uses.
Two crates were written before it and have their own JSON:

- `noxa-olmdir` uses serde with a custom Go-compatible object visitor that
  eliminates 7 of the original 14 JSON differences (including rejecting JSON
  arrays `[]` as structs, accepting top-level `null`, case-insensitive
  `EqualFold` field names, and duplicate-key last-non-null-wins); 7
  serde_json-inherent differences remain (all narrower or serialization-only).
  Moving `noxa-olmdir` onto `noxa-gocompat-json` directly requires an owner
  `ADR-004` size exception for `olmdir-rs` (799/1478 lines; adding
  `noxa-gocompat-json` + `noxa-gocompat-strconv` exceeds the 3x+50 cap).
- `noxa-e2ee` has its own `go_json_string` (`src/key_record.rs`) for the
  text a key record is signed over; moving it onto `noxa-gocompat-json`
  likewise requires an owner `ADR-004` size exception for `e2ee-rs`
  (543/971 lines).

And a rule for every unit from here on: a ported type that has `json`
tags in Go needs vectors printed by Go for both directions, what
`encoding/json` writes for a value and what it reads from a text, with a
Rust test that repeats them. The gate does not see this. An adapter's
arguments are JSON that Go decodes before either side is called, and its
answers are encoded by Go after, so how the port itself reads and writes
JSON never crosses the bridge. `olmdir-rs/proof/constants.go` and
`admission-rs` (through `Decode`, `SealPayload` and `Freeze`, which take
and return the bytes) show two ways to do it. `noxa-authorization` has no
JSON form yet and needs this when it gets one.

### The snapshot of generated inputs

`inputs/generated.jsonl` is made once: `rust-anything record` with its
default count, then the generated cases are copied out of `cases.jsonl`.
For an adapter with byte slices and structs the recorder drops some
generated inputs that do not decode into the Go types, and then refuses the
recording; only that throwaway run is given `--allow-dropped`. The
committed recording is made from the two input files with `--count 0`,
drops nothing, and `recorded-from.json` says `"dropped": 0`.
### `internal/netproto/`: lane C (`golden`)

Ported as `noxa-netproto` in lane C (`golden (846 lines)` in `rust/MAP.md`),
covering all 264 Go structs, framing/pooling, UDP, PoW, input validation,
transcripts, strict Olm decoders, diagnostics, and full Go-compatible JSON
`encode`/`decode`/`decode_into` over `noxa-gocompat-json` with bidirectional
Go `-verify` readback in `rust/golden/netproto/gen.go`.

What spoke against lane B for the unit as a whole:

- `Encode` and `Decode` are `json.Marshal` and `json.Unmarshal` over 264
  structs, 106 of them in `codec.go`. The bytes and the error texts are
  those of `encoding/json`: field order, `omitempty`, HTML escaping,
  numbers, unknown and repeated fields, the text of a type error. That
  needs a `noxa-gocompat-json` with values from running Go before the
  first struct is worth porting, and a bridge turns every message into a
  `serde_json::Value` on the way, which hides part of what is to be
  checked.
- It imports `authorization`, `e2ee/olmdir`,
  `e2ee/admission` (not ported) and `safecast`: 55 uses, the role and
  channel changes inside the message structs among them.
- `ReadFrameLimitPooled` with `Frame.Release` is a `sync.Pool`.
- About 160 message types with their names from `MessageType.String`, the
  UDP message types and limits such as `MaxFrameSize` are constants an
  adapter returns and a port writes. That this fails `literals` as
  `authorization` does is expected and was not tried; `cc-rs` passed with
  one such value.

The pure parts (`frame.go` over a byte list, `pow.go`, `file_name.go`,
`display_name.go`, the transcripts in `devices.go`, `call.go`,
`conversation.go`) would cross through an adapter. They can be the first
piece of work on this unit, in one verification crate for the package.

## Lane C: expected values from Go

For a unit the bridge cannot drive (goroutines, sockets, files, a database,
clocks, randomness, or a result that is right without being the same bytes).

### How lane C is checked

`rust/tools/golden.sh`, run by the CI job `parity` after `parity.sh`.

1. `rust/golden/<unit>/gen.go` (`//go:build ignore`, run from the repository
   root) drives the original package through its exports: fixed inputs,
   temporary folders, in-memory pipes, and a fixed clock and fixed seeds
   where the exports take them. It prints one line per call with the inputs
   and the result or the error text, tabs between the fields. The name of
   the folder is the unit's path without `internal/`, with `-` for `/`.
2. The output is committed as `rust/golden/<unit>/golden.txt`. `golden.sh`
   runs the program again and compares, so the file cannot drift from the
   Go code.
3. The test `golden` of the product crate (`rust/crates/noxa-<unit>/tests/golden.rs`)
   reads the file and repeats every line. A line it does not know fails it.
   It prints `golden <unit>: <n> lines`, and `golden.sh` compares n with the
   lines of the file and with the `golden (<n> lines)` of `rust/MAP.md`.
   The unit's Go tests are ported as Rust tests next to it.
4. Where the result is not the same bytes on both sides, each side reads
   what the other wrote. The lines of `golden.txt` carry what Go made. The
   Rust test writes what it made into the folder `NOXA_GOLDEN_OUT`, and
   `golden.sh` runs `gen.go -verify <folder>`, which reads it back with the
   original. This runs for a `gen.go` that has the flag.
5. Where the crate carries copies of files of the Go package,
   `rust/golden/<unit>/copies.txt` names both folders in one line, and
   `golden.sh` fails when they do not hold the same files.
6. Where Go makes something that is not the same bytes twice and that
   should not be committed (a private key), `gen.go` leaves it in the
   folder `NOXA_GOLDEN_IN` on the run that is compared with `golden.txt`,
   and the test reads it from there. `golden.sh` gives every unit a fresh
   folder. A test that is run without it repeats the other lines and must
   not print the count of all of them.

Two checks of `golden.sh` are not about one unit. Before the units it
reads `cargo tree` of the workspace: the package `ring` anywhere in it
fails, whoever asks for it, and so does a rustls without its feature
`aws_lc_rs` (ADR-012: one TLS provider). `Cargo.lock` still names
`ring`: a lock file lists every optional dependency, and rustls, rcgen and
rustls-webpki have it as one. It is not in the tree and is not built. And it runs
`rust/crates/noxa-speechnames/gen/tables.go` and compares the output with
the crate's `src/tables.rs`, as `parity.sh` does for the table of
`noxa-gocompat-strconv`.

`golden.sh` also fails when a lane C row of the map says `golden` and there
is no folder, when a folder has no such row or no test, and when a lane C
row has another state than `todo`, `skip`, `golden (<n> lines)` or
`part (<n> lines): <what waits>`. The last one is for a unit of which only
a part is ported; the check is the same and the unit is not done.

The script starts with a test of itself, as `parity.sh` does: a small map
must be read as meant (which rows are lane C, their names, which states
name a number of lines, which states are refused), and the count of a test
must only be taken from a line of the test's own. A tree of crates with
aws-lc-rs alone must pass and one with ring, with a rustls that has no
`aws_lc_rs`, or without rustls must not; a generated file that is the
committed one must pass and one that differs, is empty or is missing must
not.

What this does not have, compared with the gate of lanes A and B: no canary
(nothing shows that a wrong port would fail, beyond the self-test and the
table below), no
generated inputs (only the calls `gen.go` lists), no size rule, and no
reading of the Rust code. A reviewer reads `gen.go` to see what is covered.
A Rust test can still pass a line without comparing all of it; the tests
here panic on a line they do not know and compare every field.

Tried by breaking it on purpose (the script must exit 1):

| Change | Result |
| --- | --- |
| A line of `golden.txt` edited, its last line removed, or one more call in `gen.go` | "golden.txt is stale: Go prints something else" |
| The test stops after 90 of 99 lines | the test fails on its own count |
| The same, with the count removed from the test | "golden.txt has 99 lines and the test repeated '90'" |
| A kind of line the test does not know, printed by `gen.go` and committed | the test fails: "not a line this test knows" |
| `rust/golden/updatepatch/` removed | "rust/MAP.md says 'golden (99 lines)' and there is no rust/golden/updatepatch/" |
| `tests/golden.rs` removed, or the crate | "no Rust test reads the golden file" |
| The test does not print its count | "the test repeated 'none'" |
| One byte of a picture in the crate changed | the test fails (SHA-256) |
| One byte of a picture in the Go folder changed, or in both alike | "golden.txt is stale" |
| One more file in the crate's folder | "is not a copy of internal/defaultavatars/portraits" |
| The map says 98 lines, `todo` with a folder, or `gated` for a lane C unit | fails, each with its own text |
| `create` does not write the dictionary id; `apply` ignores the output limit; `get` picks the next picture | the test fails |
| The test writes a patch without its last byte | "Go does not take what the port made" |
| `ring` added to a crate, the lock file updated | "the package ring is in the tree" |
| The same, the lock file not updated | "cargo tree failed", "no rustls in the tree", and every test fails |
| The test of `tlscert` is run without `NOXA_GOLDEN_IN` and `NOXA_GOLDEN_OUT` | "golden.txt has 299 lines and the test repeated 'none'" |
| Without `NOXA_GOLDEN_IN` only | the test fails (it writes nothing for Go without Go's files) |
| `tlscert`: valid one day longer; the key under the label "PRIVATE KEY"; the key file with mode 0644 | the test fails on its own description of the pair |
| `tlscert`: X25519 before the hybrid group; the provider keeps the default groups of aws-lc-rs | the test fails on the line `curves` |
| `tlscert`: the test reports another fingerprint than the one of its pair; it does not write `handshakes.txt` | "Go does not take what the port made" |
| speechnames: one range of `src/tables.rs` changed | "src/tables.rs is not what ... gen/tables.go prints", and the test fails on a `normalize` line |
| speechnames: the fade divides by 144 and not 143; names compared in lower case and not as `EqualFold`; a timeout is held against the name; `prune` asks `Path::extension` (which has none for a file named `.tmp`); the name of a clip without the language | the test fails, each on a line of its own |
| speechnames: the last line of `golden.txt` removed; the map says one line less; the row says `golden` | "is stale", "rust/MAP.md says 2555 lines", "lane C has the states ..." |
| speechnames: the target level of the mastering one bit off | nothing fails: no 16-bit sample of the clips changes |
| speechnames: the peak ceiling 0.116 and not 0.115 | the test fails on the clip with the high peak |

Where the Go code needs a database, a socket or a real clock, the program
uses the fakes the Go tests already use (`rules` has an in-memory settings
table). What still cannot be driven that way (SQL against PostgreSQL, a
listening socket) is checked by the end-to-end tests of the later phases
and is named in the unit's row when it is ported.

### `internal/updatepatch/`

The requirement: a patch made by Go applies in Rust, and a patch made by
Rust applies in Go, each giving the new file exactly. The patch bytes need
not be the same, and they are not: the encoders differ.

The port (`noxa-updatepatch`) uses the `zstd` crate 0.13.6 (BSD-3-Clause)
without its default features. It wraps the C library: `zstd-sys` 2.2.1
(BSD-3-Clause and BSD-2-Clause) compiles libzstd 1.6.0 with the C compiler
of the build machine. Pure Rust does not do the job today: `ruzstd` 0.9.1
(MIT) has an encoder with the levels "uncompressed" and "fastest" only, and
it takes no dictionary or prefix and has no long-distance matching, so it
cannot make a patch. Its decoder takes dictionaries in zstd's dictionary
format; whether it can be given the old file as raw content was not tried.

The Go code gives its raw dictionary the id 1 and writes that id into the
frame. libzstd gives a raw dictionary the id 0 and refuses a frame that asks
for another one ("Dictionary mismatch"); the Go decoder uses its dictionary
only for a frame that asks for id 1 (without it: "match offset (3145728)
bigger than current history (1)"). So the port rewrites one field of the
frame header in both directions: it removes the id before decoding and adds
id 1 after encoding. The content checksum does not cover the header.

`golden.txt` (99 lines) has 10 pairs of files with the patch Go made for
each, applied at six output limits, the inputs `Create` and `Apply` refuse,
a wrong old file, a damaged and a cut patch, bytes that are no patch, two
frames, a skippable frame, and frames `Create` does not make (another
dictionary id, none, no checksum). `gen.go -verify` applies the 10 patches
the port made at the same six limits and wants the answer Go gives for its
own patch: the same file, or an error where its own patch fails too.

Differences that stay:

- Error texts. The texts of the package are the same. Of the texts of Go's
  zstd package the port repeats five, for what it decides itself as Go's
  decoder does (four from the frame header, one for a patch that ends early): "window size exceeded", "decompressed size
  exceeds configured limit", "invalid input: window size was too small",
  "unknown dictionary" and "unexpected EOF". Everything else Go refuses
  ("CRC check failed", "match offset ... bigger than current history",
  "invalid input: magic number mismatch") is refused with libzstd's text
  after "apply patch: ". The test wants an error of that kind there and
  does not compare the text.
- A new file under 1 KiB. Go refuses its own patch at the exact size as the
  limit (a window is at least 1 KiB and may not be larger than the limit).
  The port does the same with Go's patches and with its own.
- The first bytes of the old file. A patch of libzstd does not copy them,
  so the ported test changes a byte in the middle for "wrong old file"
  where Go's test changes the first one.
- Size. For the 3 MiB files of `patch_test.go` Go's patch has 395 bytes and
  the port's 327 (level 19, long-distance matching).

`golden.txt` holds patches as klauspost/compress v1.21.0 makes them. When
`go.mod` moves to another version and the patches change, `golden.sh` fails
until the file is printed again.

Not tried: files near the 512 MiB limit (the largest pair is 9 MB), and
memory use: both sides hold the old file, the new file and the patch.

### Pure exports of lane C units

These cross the bridge as they are: `rules.Hash`, `speechnames.Normalize`
and `Key`, `tlscert.FingerprintDER`, `config.ValidateHTTPSOrigin`, and
`Parse`, `Compare`, `IsPrerelease`, `IsRelease` and `ClientRecommended` of
`internal/version`. They get no verification crate: the golden check of
their unit covers them, as it does for `rules` and `version`.

### `internal/defaultavatars/` is not lane A

Tried in a throwaway copy: `Get` crosses, and 211 cases record (2.9 MB,
each result is a whole picture). A port that includes the 100 pictures
from `internal/defaultavatars/portraits/` fails the gate: `runtime` says
"Rust include outside the crate", and then `behavior` is not compared at
all. So the unit is lane C and the pictures are copied into the product
crate (`rust/crates/noxa-defaultavatars/portraits/`, 1.4 MB). `golden.txt`
(555 lines) has the SHA-256 and the size of every picture of the Go folder
and, for 455 ids, the number and the SHA-256 of the picture `Get` answers:
the ids of the Go test, the empty one, one that is not UTF-8, and
`account-<i>` until every picture was answered once. The Rust test compares
the files of the crate with the first and what `get` returns with the
second, and `golden.sh` compares the two folders.

`get` returns `None` where Go returns `fs.ErrNotExist`, and takes bytes as
well as text, since a Go string need not be UTF-8. The ported test reads
the size of a picture from its WebP header; Go's test decodes the picture.

### `internal/retention/`

The port (`noxa-retention`) runs on tokio with `Stop` / `Batch` cancellation
(ADR-012). The state in the map is `part`: the rounds after a tick are
checked in Rust only.

The port (`noxa-retention`) takes the time and the wait between two rounds
as a parameter (`Clock`), and the logger as a function that gets the name
of the task and its error. A run gets a `Batch` in place of Go's context:
its deadline, whether it is over, and a wait for that.

`golden.txt` (16 lines) has five scenarios run through Go's `Start` with a
recording logger: every task once at startup in order, a failure logged as
a warning with the fields `dataset` and `error` (also an empty error text),
stop during a task (it waits for the task, does not log its error, runs
nothing after it), a parent context that is over before the start, one
that ends during a task, and no tasks. The Rust test runs the same five.

What it cannot reach in a check that runs in seconds: the rounds after the
first. Go takes its ticker from
the runtime and the next round comes after five minutes; `tests/schedule.rs`
checks them in Rust only, with a clock that ticks at once. Not compared:
the time a task is given (Go: now in UTC, the program fails otherwise), and
that a run is over after 10 seconds without a stop (both sides check that
the deadline is 9 to 10 seconds away).

As in Go, the worker gets a stop signal of its own, derived from the
caller's (`Stop::child`): the caller's signal stops the worker, and
`Worker::stop` leaves the caller's alone; `tests/schedule.rs` checks both.
A task that ignores the deadline is not interrupted on either side.

`SystemClock` ticks as Go's ticker does for a slow receiver: one late tick
is received at once, the ones that passed meanwhile are dropped, and the
schedule stays. The expected values of its test are what Go 1.27.5 printed
for a ticker of 200 ms whose receiver slept 0, 0.5, 1.5, 2.5 and 4.25
periods first (ticks at 1 2 3 4, 1 2 3 4, 1.5 2 3 4, 2.5 3 4 5 and
4.25 5 6 7 periods). That program measures real time, so it is not in the
repository and `golden.sh` does not run it.

### `internal/rules/`

The API of the port is provisional: its traits are synchronous and take no
cancellation. It moves to tokio and async traits with cancellation when
the unit is completed with the store on tokio-postgres (ADR-012), and is
not rewritten before.

The port (`noxa-rules`) has `hash`, the settings as a trait like Go's
interface, and the acceptance table as a second trait (`Acceptance`: the
hash a user accepted, record one, count one) where Go has three SQL
statements on a `*sql.DB`. The state in the map is `part`: those three
statements wait for the store unit, which will implement the trait.

`golden.txt` (102 lines) has `Hash` for 15 texts (blank ones with Unicode
spaces, bytes that are not UTF-8) and one service driven through `Set`,
`Text`, `Pending`, `Accept`, `AcceptedCount` and `Inspect`: no rules, blank
rules, rules accepted by some users, a stale and a wrong hash, new wording,
the first wording again, a failing database, failing settings, both, and
cleared rules. The settings are a map as in the Go test. The database is a
`database/sql` driver inside `gen.go` that keeps the table in a map, so
Go's own code after the SQL runs (`sql.ErrNoRows`, the three "... rules
acceptance: %w" texts). The Rust test drives the port with the same two
fakes.

What it cannot reach: the SQL itself (the upsert, `NOW()`, the count)
against PostgreSQL. Reachable and not driven, because the port has no
counterpart yet: a context that is over (the port's traits are synchronous
and take no context) and `accepted_at`; both come with the store. Left
out because the port takes text: rules and hashes that are not UTF-8
through `Set` and `Accept` (`Hash` takes bytes on both sides).

### `internal/logging/`

Go's `New` returns a zap logger. The port (`noxa-logging`) follows ADR-012:
`new` reads the mode and the level, `Config::layer` is a `tracing` layer
that writes zap's production JSON lines, `Config::level_filter` is the
filter to put in front of it inside a `tracing_subscriber::reload::Layer`,
and `Sampler` repeats zap's sampler. The state in the map is `part`: the
console lines of development mode wait; a development configuration
writes the JSON lines, without sampling.

zap's sampler, as read from its source (`zapcore/sampler.go`, 1.28.0):
it counts per level and per counter, 4096 counters a level, the counter
of a message being its FNV-1a hash (32 bits) modulo 4096, so two messages
with the same counter are counted together. A counter's tick starts with
its first call and ends one second later; a call at or after that end
starts a new tick with the count 1, a call with a time before the start
counts on. Call n of a tick is written when n is at most 100, and after
that when n minus 100 is a multiple of 10. A call below the level is not
counted. The time is the entry's, so `gen.go` drives it with a clock of
its own (`zap.WithClock`) and no real waiting.

`golden.txt` (1084 lines):

- 72 lines `new`, as before: both modes for 36 level texts.
- 58 lines `entry`: one call of the production logger and the exact line
  it wrote (`gen.go` puts a file in the place of standard error): the
  levels debug to panic with and without fields; 11 times (0, negative,
  the largest and smallest); 14 texts as message, key, string and error
  (quotes, control characters, U+2028, bytes that are not UTF-8); integers
  at their limits, booleans; 19 floats (-0, 1e21, the largest, NaN and the
  infinities); the same key twice and keys named like the fixed ones.
  The Rust test gives the same values to `encode` and wants the same bytes.
- 954 lines `sampler` and `sample`: four loggers and whether each call was
  written: 250 of one message, another message, another level and a level
  that is off in between, the end of the second to the nanosecond, a time
  before the first call, two messages in one counter, the empty message,
  development (nothing dropped), and the level panic.

Known differences, each also in the map:

1. No stack trace. zap adds `"stacktrace"` from error on in production;
   `gen.go` takes it out of the line (it names files and addresses of the
   run) and the port writes none.
2. The caller is the position of the `tracing` macro in the Rust source,
   in zap's short form (`folder/file.rs:line`). The golden lines pass Go's
   caller text to `encode`; `tests/layer.rs` checks the Rust one.
3. `tracing` has no levels above error. A configured dpanic, panic or
   fatal lets nothing through, as in Go for the events up to error; there
   is no event that logs and then panics or exits.
4. Fields come from `tracing`: text, integers, booleans, floats and
   errors. zap's other kinds (durations, times, arrays, objects, the
   "errorVerbose" of rich errors) have no counterpart; the Go code would
   have to be read for the ones it uses when its callers are ported.
5. A value `tracing` records with `Debug` is written as its text.

What it cannot reach: the level fatal (it ends the program), the error
"building ... logger" (zap does not fail with these configurations) and
the sampling numbers as such (`loggerConfig` is not exported; the samples
show their effect). Not driven: the console lines of development mode,
which a program can read the same way.

### `internal/version/`

The port (`noxa-version`) has `parse`, `compare`, `is_prerelease`,
`is_release`, `ClientMinimum`, `client_recommended` and the text of a
`Metadata`. The state in the map is `part`: `Current`, `String` and `Short`
of the package (the identity of the running binary, from linker flags and
Go's build information), `Detect` (a source tree with Git) and `NextRelease`
(the tags of a repository) wait for the build of the Rust binaries.

`golden.txt` (9358 lines) has 85 version texts through `Parse`,
`IsPrerelease`, `IsRelease` and `Metadata.String` and `Short`, 13 more
through `Parse` only (a build number that overflows before or after a
character that is no digit), every pair
of them through `Compare` (7225 lines), and 19 configured values with 7
server versions through `NewClientMinimum` (with `Rejection` for 17 client
versions where it is valid) and `ClientRecommended`, with both error texts.
The texts include spaces Go trims (Unicode ones too), leading zeros,
numbers at and past the largest integer, and build metadata that is no
number or too large a number.

What it cannot reach: `Current`, `String` and `Short` of the package, which
answer for the program that asks. Reachable and not driven, because they
are not ported: `Detect` and `NextRelease`, which a program can run on a
temporary folder with a Git repository. Left out because the port takes
text: a version that is not UTF-8. Go takes any bytes, so the line could
not be repeated. `DECLARED_RELEASE` is
written out in the port, and the first line of `golden.txt` is Go's: after
a change of the release line `golden.sh` fails until both follow.

### `internal/tlscert/`

The requirement: a certificate with its key made by Go loads in Rust with
the same fingerprint, one made by Rust loads in Go, each side takes the
other's TLS handshake, and both negotiate the hybrid group
X25519MLKEM768. The certificate bytes are never the same twice (a new key
and serial number), so a line of `golden.txt` describes a pair of files by
what does not change.

The port (`noxa-tlscert`) follows ADR-012, item 3: rustls 0.23.49
(Apache-2.0 OR ISC OR MIT) with its feature `aws_lc_rs` and without its
default features, so the provider is aws-lc-rs 1.20.0 (ISC AND (Apache-2.0
OR ISC); aws-lc-sys 0.48.0 compiles AWS-LC with the C compiler of the build
machine). The certificate is made by rcgen 0.14.12 (MIT OR Apache-2.0,
features `crypto` and `aws_lc_rs`), read by x509-parser 0.18.1 (MIT OR
Apache-2.0; nom 7.1.3, MIT), hashed by sha2 0.11.3 (MIT OR Apache-2.0),
with the times of `time` 0.3.55 (MIT OR Apache-2.0). `provider()` is the
provider every noxa TLS endpoint takes: rustls reads the key exchange
groups from the provider, so that is where Go's `CurvePreferences` lives
(`curve_preferences()`: X25519MLKEM768, X25519, P-256). rcgen writes a key
as PKCS #8 only; the SEC 1 form Go writes ("EC PRIVATE KEY") comes from
aws-lc-rs. PEM is read by a port of Go's `pem.Decode` and written as
`pem.EncodeToMemory` writes it, and a pair is checked by a port of
`tls.X509KeyPair` with its texts.

No private key is committed. `gen.go` makes Go's pairs on every run and,
with `NOXA_GOLDEN_IN` set (`golden.sh` sets it for every unit), leaves them
in that folder for the test. Without it the test repeats the lines that
need no file and prints "N of M lines", which `golden.sh` does not take.

`golden.txt` (299 lines):

- 8 lines `fingerprint` and 1 line `curves`.
- 8 lines `make`: `Ensure` on an empty folder in three layouts (default
  names, both files named, the key in a folder of its own that is not
  there) with host lists (none, repeated, empty, upper case, not ASCII,
  IP addresses in both forms, an IPv4 address written as IPv6). A line is the description of
  the pair: the PEM block types and that each file is one block written
  as Go writes it, the modes of the files and folders, no file left over,
  version, the length of the serial number, signature algorithm, issuer
  and subject as bytes and as text, the validity relative to the call
  (one hour before, 3650 days), public key, key usage, extended key usage,
  CA or not, the names, the extensions sorted with their bytes, the form
  of the key, and that `tls.X509KeyPair` takes the pair. The Rust test
  makes its own pair and must describe it in the same words.
- 67 lines `load`: files Go made or an operator could bring, loaded by
  `Ensure`: the key as SEC 1, PKCS #8 and under other labels, RSA,
  Ed25519 and P-384 keys, a chain, text and other blocks around the
  certificate, CRLF, PEM headers, modes, one file of the two missing, a
  folder in the place of a file, a key that is too large or too open, no
  PEM, the files swapped, symbolic links to the files (followed; the mode checked is the target's; when one side is a dangling link and the other file exists, the link counts as missing so the partial-pair error is returned and no new pair is made), a key of another certificate, an X25519 key,
  broken DER and broken PEM (also a block whose END line has a colon,
  which Go reads as a header and which hides the good block after it),
  and an RSA key with bytes after its SEQUENCE, which Go ignores. An
  accepted pair has the same description and the fingerprint Go
  returned; a refused one has the error.
- 61 lines `load` `strict-*`, with 46 lines `leaf` for those Go cannot
  parse: a certificate that is the same bytes on every run (an Ed25519
  signer of a fixed seed, a P-256 key of a fixed scalar) changed in one
  place: the version (v1 written, v2, v4), the serial number (negative,
  zero, not minimal, 20 bytes), different inner and outer signature
  algorithms, an extension twice, and the public key: EC parameters
  (another curve, NULL, none, not an OID), unused bits, compressed, empty
  and infinity points; RSA without NULL, with a modulus or exponent that
  is zero, negative, not minimal or too large, cut or not a SEQUENCE;
  Ed25519 short or with parameters; X25519, DSA (valid, zero, without
  parameters, a key that is not an INTEGER), ML-DSA (valid, short, with
  parameters) and an unknown algorithm; and on P-224, P-256, P-384 and
  P-521 a valid point, one off the curve, coordinates not below p and
  one byte more. What Go checks there, the port checks itself
  (`src/strict.rs`) with Go's text, and the test wants that text.
- 96 lines `expires` and 4 other lines `leaf`: `ExpiresBy` one nanosecond
  before, at and after `NotAfter` for 32 loaded pairs, and what `Leaf`,
  `NotAfter`, `ExpiresBy` and `Fingerprint` say for a chain that is empty
  or not a certificate.
- 8 lines `handshake`: a TLS 1.3 handshake of two Go endpoints with the
  pinned groups on the server and a list of groups on the client, and the
  group they agree on or that they do not. The Rust test repeats each one
  in memory with two rustls endpoints, then with its client against a Go
  server (`gen.go -serve`) and with a Go client (`gen.go -dial`) against
  its server, over TCP on the loopback address, and writes the 16 results
  to `handshakes.txt`. Both sides report the group, and both must report
  the one of the line: 4588 (X25519MLKEM768) on the two lines where the
  client has it, one of them with X25519 listed first.

`gen.go -verify` reads back the 6 pairs the port made (the last two
`make` lines are refused and make none): Go describes each
in the words of its own, with the validity taken from the two times the
test wrote around its call; `Ensure` loads it and returns the fingerprint
the port returned; and `handshakes.txt` must have the 16 results.

Differences that stay, each also in the map:

- The order of the three extensions (rcgen: names, key usage, extended
  key usage; Go: key usage, extended key usage, names). The description
  sorts them.
- The order in which a client offers its groups. A Go client sends them
  in an order of crypto/tls (the hybrid groups, P-384, X25519, P-256)
  whatever the order of its `CurvePreferences`, so a handshake line is
  Go's answer for a set of groups. A client of rustls sends the groups of
  its provider as they are listed, with a key share for the first. For
  the pinned list both orders are the same. For the golden lines the
  test's client sorts its groups as Go does; after them the test sends
  four lists as they are (P-256 before X25519 and the reverse, X25519
  before the hybrid group, the pinned list) to its own server and to
  Go's, and both servers answer alike: the hybrid group when it is
  listed, otherwise the first of the list. The rules behind that are not
  the same code (Go's server: its own order, groups with a key share
  first, then hybrid groups first; rustls 0.23: hybrid groups first, then
  the client's order), and a client that lists one classical group first
  and sends its key share for another was not tried.
- Error texts. The text of the package is the same up to the colon. Of
  what follows, the port repeats the texts of `tls.X509KeyPair` it decides
  itself (not "tls: found unknown private key type in PKCS#8 wrapping",
  for which rustls has its own reason), "tls: unknown public key
  algorithm" for a certificate with an X25519, DSA or unknown key, the
  texts of what `x509.ParseCertificate` refuses and `src/strict.rs`
  checks, and the texts for a key file (not a regular file,
  too open, too large). The texts of the system, of the key parsers and
  of the rest of what x509-parser refuses are the libraries'; the test wants the same kind
  of error there and does not compare the text.
- `src/strict.rs` checks what Go's `x509.ParseCertificate` checks in the
  version, the serial number, the two signature algorithms, the public
  key and extensions written twice. The rest (names, times, the contents
  of extensions, unique IDs) is x509-parser's, which may take or refuse
  what Go does not (for instance, malformed `[1]`/`[2]`/`[3]` fields on
  a version 1 or 2 certificate, which Go skips); not compared. For private
  keys, `aws-lc-rs::sign::any_supported_type` supports ECDSA P-256/P-384/P-521,
  Ed25519, and RSA 2048–8192 bits, so matching P-224 or RSA <2048/>8192
  pairs accepted by Go's `tls.X509KeyPair` are rejected by `ensure()`. The texts for a P-256 coordinate not
  below p are those of Go on amd64 and arm64 (assembly); elsewhere Go
  says "invalid P256Element encoding". Go ignores the extensions of a
  version 1 or 2 certificate; the leaf of the port, from x509-parser, has
  them (the test reads names of a version 3 leaf only).
- Base64 in a PEM block is decoded strictly. Go takes a last character
  whose unused bits are set; the port refuses that block.
- Host names are `&str`; Go takes any bytes. The validity is counted from
  one reading of the clock where Go reads it twice.

What it cannot reach: the errors "creating TLS dir", "creating TLS key
dir", "writing private key", "writing certificate", "generating" and
"marshaling private key" (a folder that cannot be made, a full disk, a
random source that fails), and Windows, where the modes are not checked;
the golden test runs on Unix only.

### `internal/speechnames/`

The port (`noxa-speechnames`) has all of the package: `normalize` and
`key`, the service (`clip`, `touch`, `prune`), the mastering, the blended
voice style and the engine that runs the sherpa-onnx CLI and ffmpeg. The
state in the map is `part`, for what the golden cannot show: `NewEngine`
only succeeds with the voice.bin of the server image, whose blended style
has the pinned hash, and `Open` only with the image's fixed paths. So the
bytes of a blended style are compared with Go only by the ported test
(one small voice), and by the pinned hash when a test runs with
`NOXA_SPEECH_MODEL_DIR`.

It uses tokio 1.55.0 (MIT) for the background syntheses, their 15 seconds
and the child processes, serde_json 1.0.157 (MIT OR Apache-2.0) for the
pronunciation list, cap-std 4.0.3 (Apache-2.0 WITH LLVM-exception OR
Apache-2.0 OR MIT, with cap-primitives and rustix) for a folder that
cannot be left, which is what Go's `os.Root` is in `Prune`, sha2 and
tracing.

`Normalize` asks Go's `unicode` package what a space, a letter, a digit
and a character to take out is, and the pronunciation list compares names
with `strings.EqualFold`. Both are tables of the Go release, not of a
Unicode version a Rust crate picked: `gen/tables.go` prints
`src/tables.rs` from Go, and `golden.sh` runs it and compares.

`golden.txt` (2556 lines):

- 2021 lines `normalize` and 12 lines `id` (`Key`): the cases of the Go test;
  the duplicate suffix in some 30 forms; spaces, the cut at 32 characters,
  emoji, marks, symbols, digits of other scripts and characters whose
  case folds oddly; some 30 inputs with bytes that are not UTF-8; the two ends
  of every range of every script Go knows, and for a range with a stride
  the runes after the first and before the last (not in it) and the
  second and second to last; and the same, with the
  characters next to them, of every range of what is taken out (Cc, Cf,
  Co, Cs, So, Sk, Me, the variation selectors), of the spaces and of the
  decimal digits.
- 472 lines `service`: steps on a service with a synthesizer that
  `gen.go` and the test both have. It answers a triangle wave (no function
  of a math library, so both sides have the same samples) whose shape
  follows the text, fails as the engine or otherwise for texts that start
  with a word, and waits for texts that start with another. The steps:
  one synthesis for every form of a name while requests return at once;
  the allowance, asked only for a new synthesis; the WAV file byte for
  byte (length and SHA-256) for the shapes of samples the mastering
  takes (quiet, loud, with a peak that limits the level, with an offset,
  from the first sample to the last)
  and the six it refuses; an engine that is down and switches the
  feature off; a name the engine fails on, which does not; the answer for
  a name that failed; sixteen syntheses waiting and the seventeenth
  refused; a synthesis that is given up after its 15 seconds (really
  waited, on both sides) and tried again; the pronunciation list in some
  35 forms (a language twice, which Go replaces and does not merge;
  bytes that are not UTF-8, one U+FFFD each in Go, also in a cut
  sequence), with names that match by case in other scripts (the Kelvin
  sign among them); and `Prune` and
  `Touch` on a folder with old and new clips, leftovers, other files,
  nested folders and links that point out of the folder, to a file in it
  and nowhere, also links in a language folder that lead with `..` to
  another file of the clip folder (followed and removed, as Go's
  `os.Root` does) or out of it (left), with the listing of the folder and of the one next to it
  after each call.
- 30 lines `engine`: an `Engine` whose tts and ffmpeg are two shell
  scripts that record their arguments: the arguments in order (a text
  that looks like an option stays the last one, after `--`), the samples
  read from ffmpeg's output, the error texts for a tts that fails (with
  the last 200 bytes of its output) and an ffmpeg that fails, that the
  work folder is empty afterwards, and a tts, an ffmpeg and a work folder
  that are not there.
- 21 lines `newengine`: what `NewEngine` refuses, in its order: no tts,
  no ffmpeg in `PATH` (none, not executable, a folder, an empty `PATH`),
  no voice.bin, a short one, eight malformed ones, two without the ST13
  presets, and three well-formed ones that are not the pinned voice.

Differences that stay, each also in the map:

- A nickname is bytes (`&[u8]`), as a Go string may not be UTF-8; the
  spoken name and the text for the synthesizer are always UTF-8.
- The service needs a tokio runtime. A synthesizer is an asynchronous
  function; after 15 seconds its future is dropped, where Go cancels a
  context. The engine's children are killed then (`kill_on_drop`). `prune`
  is asynchronous and is stopped by dropping it.
- Go's nil `*Service`, which is switched off, is an `Option` that is
  `None`.
- `ffmpeg` is looked up on Windows with the extensions of `PATHEXT`, as
  `exec.LookPath`; that code is compiled for Windows and not run, and Go's
  look into the current folder first (`ErrDot`) is not there.
- The pronunciation list is read by serde_json. It refuses a string with
  a `\ud800` escape that has no second half, which Go reads as U+FFFD; the
  port then ignores the whole list, as both do for any other error.
- The mastering multiplies and adds in separate steps on every platform.
  That is Go on amd64, where `golden.txt` is made. Go on arm64 may fuse
  `sum += v * v` into one operation; whether a clip then differs in a
  sample was not measured.
- The weights of a blend are a list of pairs where Go has a map. Go adds
  in the map's order, which changes from run to run and gives the same
  sums for the two weights of ST13.
- The error texts of the system are Rust's. An ffmpeg that is found
  through a relative entry of `PATH` is refused like Go, with the text
  for "not found". A child that a signal ended is described with the
  signal's number, not its name. Temporary files are named with the
  process id and a counter where Go uses a random number.
- Log lines go to `tracing` with zap's messages.

What it cannot reach: a successful `NewEngine`, and so the style file it
writes and the engine writing it again when it is gone; `Open`; the real
CLI and ffmpeg; a name being tried again one hour after it failed and the
limit of 1024 remembered failures (both are in the ported test, which
moves tokio's clock); a synthesis that waits its whole 15 seconds for the
one slot; and `Prune` stopped half way.

### What a waiver does not do

`internal/safecast/` matches on 342 cases and fails one check of the gate,
`error cases`: `Uint32ToInt` returns an error only where Go's `int` has 32
bits, so no failing call can be recorded on a 64-bit machine. Tried in a
throwaway copy: `rust-anything obligations waive` accepts the error path of
that function, and the gate fails as before. In 6.4.0 a waiver is read
only after `error cases` has passed its first rule, one recorded failing
call for every function that returns an error.

The owner decided on 2026-12-26 to leave the unit at `matches` (ADR-009).
The way to do that is not a waiver: a line in `rust/gate-open.txt` names
the crate, the one check that may fail, the ADR and everything the gate
prints for that check, and `rust/tools/parity.sh` accepts exactly that
(`rust/MAP.md`, "How each lane is checked", lists what it fails on). Only the owner adds such a
line; a port that fails a check is otherwise reported, not listed. The one
case decided in advance is ADR-013: an adapter unit that fails only
`literals` on constants of the package it wraps, with its own ADR and
constants proof.

### Lanes that are guesses

Only `ntp`, `keyframe`, `netguard`, `mediacc/cc`, `framecrypt`,
`chatcrypto`, `e2ee` (B), `updatemanifest` and `safecast` (A) were bridged,
recorded and compared, `authorization`, `e2ee/olmdir` and
`e2ee/admission` (B) up to the gate's `literals` check, and
`defaultavatars` far enough to move it to lane C; `netproto` was read and
moved there. Every lane B unit of waves 0 to 2 is now ported. Of lane C,
`updatepatch`, `defaultavatars`, `retention`, `rules`, `logging` and
`version` were driven by a Go program; the others are sorted by what they
import. `e2ee` and `framecrypt`
use `crypto/rand`; an adapter makes its bytes a parameter ("Randomness a
unit reads by itself").

## Size: what one unit's count depends on

`gate` fails a port over 3 times the original's lines plus 50. It counts
code lines (no blank lines, no comments) of the verification crate's
`src/port.rs` and of every `.rs` file of every path dependency, whole
crates, except their `tests/`, `benches/` and `examples/`.

The tool leaves a path dependency out in two cases only, and neither fits a
product crate: it is itself a rust-anything crate whose own gate passed on
this machine for the current code (read from the git-ignored
`.rust-anything/` folder, so it depends on what ran before), or it is a
rust-anything crate with its own accepted size decision.

So the layout decides what a unit pays for:

- One product crate per Go unit. A second unit in the same crate is counted
  for the first.
- Go standard library behaviour is one crate per Go package:
  `noxa-gocompat-base64`, `noxa-gocompat-strconv`, `noxa-gocompat-strings`,
  `noxa-gocompat-time`, `noxa-gocompat-ed25519`, `noxa-gocompat-filepath`,
  `noxa-gocompat-png`, `noxa-gocompat-json`. A unit depends only on the
  packages it uses.
- Tests of product crates are in `tests/`, not in `#[cfg(test)]` modules,
  except a test of a private helper (the tick schedule of `noxa-retention`).

A unit's count still moves when a crate it uses grows. `updatemanifest`
uses all three `gocompat` crates, and 740 of its lines are the generated
table of `strconv.IsPrint`.

Measured with `gate` on `updatemanifest-rs` (89 lines of Go; ADR-008 allows
13 x 89 + 50 = 1,207 lines), same 350 cases:

| | Rust lines counted | In the port | In dependencies | Left under the limit |
| --- | ---: | ---: | ---: | ---: |
| Before: `noxa-update`, `noxa-gocompat`, tests in the modules | 1,131 | 27 | 1,104 | 76 |
| After: three `gocompat` crates, tests in `tests/` | 1,062 | 27 | 1,035 | 145 |

The 69 lines are the test modules and the old `lib.rs`. Splitting the crate
does not make this unit smaller, because it uses all three parts; it keeps a
later unit that needs only `strings` from paying for the table.

## Exports that do not cross

What `bridge` said for every unit of waves 0 to 2 that is not `skip`. "-" in
the last two columns means every export crosses. The tool lists exported
top-level functions only: methods, types, constants and variables are in
no column, and an export that crosses can still be unusable for a
recording (it reads the machine, the clock or random numbers).

| Unit | Crosses as is | Stays in Go | The tool's reason |
| --- | --- | --- | --- |
| `client/internal/wintoast/` | `Register`, `Show`, `Remove`, `Clear` | `SetCallback` | uses the type `Callback`, a defined type of `func(appID, arguments string, inputs []UserData)`: takes or returns a function |
| `internal/authorization/` | - | `PreviewChannelAccessInScope` | uses `context.Context` from another package |
|  |  | `NewAuthority` | uses `context.Context` from another package |
|  |  | `Capabilities` | uses the type `CapabilityInfo`, which is not a struct of plain fields declared in this file |
|  |  | `ApplyChannelTreeChange` | uses the type `RolePolicy`, which is not a struct of plain fields declared in this file |
|  |  | `PreviewChannelTreeInScope` | uses `context.Context` from another package |
|  |  | `RevokedReadScopes` | takes or returns a pointer (`*RoleEvaluator`) |
|  |  | `ApplyRoleChange` | uses the type `RolePolicy`, which is not a struct of plain fields declared in this file |
|  |  | `RoleIconImage` | takes or returns a pointer (`*string`) |
|  |  | `StarterRoles` | uses the type `Role`, which is not a struct of plain fields declared in this file |
|  |  | `NewRoleEvaluator` | uses the type `RolePolicy`, which is not a struct of plain fields declared in this file |
| `internal/chatcrypto/` | - | `LoadKEKRing` | takes or returns a pointer (`*KEKRing`) |
| `internal/defaultavatars/` | `Get` | - | - |
| `internal/e2ee/` | `FileChunkCiphertextOverhead`, `VerifyPreKeyBundle`, `DeriveMessageKey`, `EncryptFileChunk`, `DecryptFileChunk`, `EqualFingerprint`, `ParseKeyRecord`, `DecodeKeyRecord`, `FingerprintCertifiesUID` | `GenerateX25519` | takes nothing and reads the clock or randomness (`rand`): one recorded case is one moment |
|  |  | `NewPreKeyBundle` | uses `ed25519.PrivateKey` from another package |
|  |  | `SignKeyRecord` | uses `ed25519.PrivateKey` from another package |
| `internal/e2ee/olmdir/` | `ServerBinding`, `ValidText`, `KeyNumber`, `ValidCurve`, `ValidSigning`, `PublicationDigest` | `VerifyResetChain` | uses `ed25519.PublicKey` from another package |
| `internal/e2ee/ratchet/` | - | `New` | uses `context.Context` from another package |
| `internal/framecrypt/` | `SplitAnnexB`, `CanonicalH264` | `NewEncryptor` | takes or returns a pointer (`*Encryptor`) |
| `internal/logging/` | - | `New` | takes or returns a pointer (`*zap.Logger`) |
| `internal/mediacc/keyframe/` | - | (no top-level function) | the Go scan lists exported top-level functions only; methods and types are not listed |
| `internal/mediacc/ntp/` | - | `ToNTP` | uses `time.Time` from another package |
|  |  | `ToNTP32` | uses `time.Time` from another package |
|  |  | `ToTime` | uses `time.Time` from another package |
|  |  | `ToTime32` | uses `time.Time` from another package |
| `internal/netguard/` | - | `Public` | uses `netip.Addr` from another package |
| `internal/quicconn/` | - | `New` | takes or returns a pointer (`*quic.Conn`) |
| `internal/retention/` | - | `Start` | uses `context.Context` from another package |
| `internal/rules/` | `Hash` | `New` | uses the type `Settings`, an interface type |
| `internal/safecast/` | `Int64ToUint32`, `Int64ToUint16`, `IntToInt32`, `IntToUint32`, `IntToUint8`, `Uint32ToInt`, `Int64ToUint64`, `Int32ToUint32` | - | - |
| `internal/speechnames/` | `Normalize`, `Key` | `NewEngine` | takes or returns a pointer (`*Engine`) |
|  |  | `New` | uses the type `Synthesizer`, an interface type |
|  |  | `Open` | takes or returns a pointer (`*zap.Logger`) |
| `internal/state/` | - | `New` | takes or returns a pointer (`*zap.Logger`) |
| `internal/tlscert/` | `FingerprintDER` | `CurvePreferences` | uses `tls.CurveID` from another package |
|  |  | `Ensure` | uses `tls.Certificate` from another package |
|  |  | `Leaf` | takes or returns a pointer (`*tls.Certificate`) |
|  |  | `NotAfter` | takes or returns a pointer (`*tls.Certificate`) |
|  |  | `ExpiresBy` | takes or returns a pointer (`*tls.Certificate`) |
|  |  | `Fingerprint` | takes or returns a pointer (`*tls.Certificate`) |
| `internal/traffic/` | - | `WrapConn` | uses `net.Conn` from another package |
|  |  | `WrapListener` | uses `net.Listener` from another package |
|  |  | `WrapPacketConn` | uses `net.PacketConn` from another package |
|  |  | `NewRecorder` | uses `context.Context` from another package |
| `internal/updatemanifest/` | `Verify`, `DecodeSignature`, `VerifyVersion` | `ParsePublicKeys` | uses `ed25519.PublicKey` from another package |
| `internal/updatepatch/` | `Create` | `Apply` | uses `io.Reader` from another package |
| `internal/version/` | `ClientRecommended`, `Current`, `NextRelease`, `String`, `Short`, `Parse`, `Compare`, `IsPrerelease`, `IsRelease` | `NewClientMinimum` | uses the type `ClientMinimum`, whose field `required` is unexported, which JSON cannot carry |
|  |  | `Detect` | reads the environment (`filepath.Abs`): the recording would hold this machine's value |
| `internal/webrtc/nackgen/` | - | `Size` | uses the type `Option`, a defined type of `func(*Generator) error`: takes or returns a function |
|  |  | `MaxNacksPerPacket` | uses the type `Option`, a defined type of `func(*Generator) error`: takes or returns a function |
|  |  | `Interval` | uses `time.Duration` from another package |
|  |  | `NewFactory` | is variadic |
| `client/internal/nativecapture/` | `AudioPlan`, `Supported`, `Cameras`, `Monitors`, `ForegroundWindow`, `WindowState` | `StartAudio` | takes or returns a function |
|  |  | `Start` | uses the type `Config`, which is not a struct of plain fields declared in this file |
|  |  | `Windows` | uses the type `Window`, whose field `Handle` is tagged `json:",string"`, so JSON carries it as a string |
|  |  | `Thumbnails` | uses the type `Source`, whose field `Window` is tagged `json:",string"`, so JSON carries it as a string |
| `cmd/mkpatch/` | - | (no top-level function) | the Go scan lists exported top-level functions only; methods and types are not listed |
| `cmd/signrelease/` | - | (no top-level function) | the Go scan lists exported top-level functions only; methods and types are not listed |
| `cmd/version/` | - | (no top-level function) | the Go scan lists exported top-level functions only; methods and types are not listed |
| `internal/broadcast/` | - | `New` | takes or returns a pointer (`*zap.Logger`) |
|  |  | `BuildSnapshot` | takes or returns a pointer (`*state.Manager`) |
| `internal/config/` | `ValidateHTTPSOrigin` | `Load` | takes or returns a pointer (`*Config`) |
|  |  | `ParseQueryAllowedCIDRs` | uses `netip.Prefix` from another package |
| `internal/e2ee/admission/` | `ControlTarget`, `Digest`, `AttemptSequence`, `Context` | `ParseControlBody` | uses `json.RawMessage` from another package |
|  |  | `ControlDisposition` | uses `json.RawMessage` from another package |
|  |  | `ControlArchiveBody` | uses `json.RawMessage` from another package |
|  |  | `ValidateControlSend` | uses `json.RawMessage` from another package |
|  |  | `Freeze` | takes or returns a pointer (`*Manifest`) |
|  |  | `Open` | uses the type `Copy`, which is not a struct of plain fields declared in this file |
|  |  | `Decode` | `any`: values of any type |
|  |  | `SealPayload` | uses `json.RawMessage` from another package |
|  |  | `OpenPayload` | uses `json.RawMessage` from another package |
|  |  | `ExpectedBinding` | uses `ratchet.Binding` from another package |
|  |  | `CheckEnvelope` | uses the type `Copy`, which is not a struct of plain fields declared in this file |
| `internal/health/` | - | `SchemaVersionHandler` | takes or returns a pointer (`*zap.Logger`) |
|  |  | `New` | takes or returns a pointer (`*zap.Logger`) |
|  |  | `DirectLoopback` | takes or returns a pointer (`*http.Request`) |
|  |  | `RequireSecureCredentials` | uses `http.Handler` from another package |
| `internal/mediacc/cc/` | - | `NewFeedbackAdapter` | takes or returns a pointer (`*FeedbackAdapter`) |
| `internal/webpush/` | `Encrypt` | `LoadOrCreateVAPID` | takes or returns a pointer (`*VAPID`) |
| `internal/e2ee/durable/` | `ProbeUnlocked`, `SessionRef` | `AttemptID` | uses `admission.Manifest` from another package |
|  |  | `LockForDestroy` | takes or returns a function |
|  |  | `OpenShared` | uses the type `Protection`, which is not a struct of plain fields declared in this file |
|  |  | `IdentityProtection` | uses the type `Protection`, which is not a struct of plain fields declared in this file |
|  |  | `Open` | uses the type `Protection`, which is not a struct of plain fields declared in this file |
| `internal/integrationevents/` | - | (no top-level function) | the Go scan lists exported top-level functions only; methods and types are not listed |
| `internal/mediacc/gcc/` | - | `NewLeakyBucketPacer` | takes or returns a pointer (`*LeakyBucketPacer`) |
|  |  | `SendSideBWEClock` | takes or returns a function |
|  |  | `SendSideBWEInitialBitrate` | uses the type `Option`, a defined type of `func(*SendSideBWE) error`: takes or returns a function |
|  |  | `SendSideBWEMaxBitrate` | uses the type `Option`, a defined type of `func(*SendSideBWE) error`: takes or returns a function |
|  |  | `SendSideBWEMinBitrate` | uses the type `Option`, a defined type of `func(*SendSideBWE) error`: takes or returns a function |
|  |  | `SendSideBWEPacer` | uses the type `Pacer`, an interface type |
|  |  | `WithLoggerFactory` | uses `logging.LoggerFactory` from another package |
|  |  | `NewSendSideBWE` | is variadic |
| `internal/netproto/` | `ValidInviteToken`, `LoginBindingOrigin`, `DeviceEnvelopeKey`, `ValidConversationName`, `DeviceRevocationTranscript`, `ValidRevocationFields`, `ClockMinutes`, `KeyFingerprint`, `LinkClaimTranscript`, `DeviceKeyClaimTranscript`, `DeviceKeyClaimRef`, `DeviceApprovalTranscript`, `DeviceLinkBindingTranscript`, `ValidServerBinding`, `LinkSAS`, `LinkProof`, `NormalizeDisplayName`, `ValidDMAction`, `ValidFileLeaf`, `DeceptiveNameRune`, `ValidIdentifierText`, `HistoryChunkTranscript`, `DecodeHistoryChunk`, `IsHistoryEnvelope`, `PasskeyDeviceChallenge`, `EncodePoll`, `DecodePoll`, `PowDigest`, `PowLeadingZeroBits`, `PowSolutionValid`, `RestartingReason`, `ParseRestartingReason`, `UDPMsgName`, `ParseUDPHeader`, `ValidClientVersion` | `ControlReadCloseReason` | takes an `error` value |
|  |  | `ControlWriteCloseReason` | takes an `error` value |
|  |  | `Encode` | `any`: values of any type |
|  |  | `Decode` | takes or returns a pointer (`*Frame`) |
|  |  | `ChangeConversation` | uses the type `ConversationRequest`, whose field `DeviceID` is tagged `json:"-"` |
|  |  | `ReadFrame` | uses `io.Reader` from another package |
|  |  | `ReadFrameLimit` | uses `io.Reader` from another package |
|  |  | `WriteFrame` | uses `io.Writer` from another package |
|  |  | `SetFramePoisoning` | returns nothing: the recording only compares return values, so a port that does nothing would pass |
|  |  | `ReadFrameLimitPooled` | uses `io.Reader` from another package |
|  |  | `EncodeHistoryChunk` | takes or returns a function |
|  |  | `DecodeOlmAdmissionRequest` | takes or returns a pointer (`*Frame`) |
|  |  | `DecodeOlmDirectoryRequest` | takes or returns a pointer (`*Frame`) |
|  |  | `SolvePow` | uses `context.Context` from another package |
