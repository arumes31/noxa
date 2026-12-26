//go:build ignore

// gen prints the hand-picked inputs for the admission port, one call per
// line. Everything is fixed, so the output is reproducible. Run it from the
// repository root, where it reads the vectors shared with the JavaScript
// client:
//
//	go run rust/admission-rs/inputs/gen.go > rust/admission-rs/inputs/own.jsonl
package main

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"strconv"
	"strings"

	"noxa/internal/e2ee/admission"
	"noxa/internal/e2ee/ratchet"
)

const (
	server  = "tls-sha256:abababababababababababababababababababababababababababababababab"
	maxSafe = 9007199254740991
)

type obj = map[string]any

// ints is a []byte as the bridge takes it: null for nil, a list of
// numbers, or base64 where the list would be long.
func ints(b []byte) any {
	if b == nil {
		return nil
	}
	if len(b) > 256 {
		return base64.StdEncoding.EncodeToString(b)
	}
	out := make([]int, len(b))
	for i, v := range b {
		out[i] = int(v)
	}
	return out
}

func emit(fn string, args ...any) {
	if args == nil {
		args = []any{}
	}
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(obj{"fn": fn, "args": args}); err != nil {
		panic(err)
	}
	fmt.Print(buf.String())
}

// list is a slice as the adapter takes it: null for nil, [] for empty.
func list[T any](in []T, convert func(T) any) any {
	if in == nil {
		return nil
	}
	out := make([]any, len(in))
	for i, v := range in {
		out[i] = convert(v)
	}
	return out
}

func target(t admission.Target) any {
	return obj{"principal": t.Principal, "device": t.Device, "account_epoch": t.AccountEpoch, "identity": t.Identity, "local": t.Local}
}

func manifest(m admission.Manifest) any {
	return obj{
		"version": m.Version, "server": m.Server, "sender": m.Sender, "device": m.Device, "account_epoch": m.AccountEpoch,
		"attempt_id": m.AttemptID, "logical_id": m.LogicalID, "purpose": m.Purpose, "reference": m.Reference, "scope": m.Scope,
		"peer": m.Peer, "conversation": m.Conversation, "revision": m.Revision, "epoch": m.Epoch, "deadline": m.Deadline,
		"rosters": list(m.Rosters, func(r admission.Roster) any { return obj{"principal": r.Principal, "version": r.Version} }),
		"targets": list(m.Targets, target),
		"parts":   list(m.Parts, func(p admission.Part) any { return obj{"digest": p.Digest, "length": p.Length} }),
	}
}

func cp(c admission.Copy) any {
	return obj{
		"principal": c.Principal, "device": c.Device, "account_epoch": c.AccountEpoch, "session_id": c.SessionID,
		"claim_id": c.ClaimID, "envelope": ints(c.Envelope),
	}
}

func parts(in [][]byte) any { return list(in, func(b []byte) any { return ints(b) }) }

// clone copies a manifest with its slices, so a change stays in the copy.
func clone(m admission.Manifest) admission.Manifest {
	m.Rosters = append([]admission.Roster(nil), m.Rosters...)
	m.Targets = append([]admission.Target(nil), m.Targets...)
	m.Parts = append([]admission.Part(nil), m.Parts...)
	return m
}

var emptyDigest = admission.Digest([]byte("[]"))

// chat is a direct chat from a/d0 to the two devices of b.
func chat() admission.Manifest {
	return admission.Manifest{
		Version: admission.Version, Server: server, Sender: "a", Device: "d0", AccountEpoch: 1, AttemptID: "1", LogicalID: "msg1",
		Purpose: "chat", Scope: "direct", Peer: "b", Deadline: 1900000000,
		Rosters: []admission.Roster{{Principal: "a", Version: 1}, {Principal: "b", Version: 2}},
		Targets: []admission.Target{
			{Principal: "a", Device: "d0", AccountEpoch: 1, Identity: "i0", Local: true},
			{Principal: "b", Device: "b1", AccountEpoch: 2, Identity: "i1"},
			{Principal: "b", Device: "b2", AccountEpoch: 3, Identity: "i2"},
		},
		Parts: []admission.Part{{Digest: emptyDigest, Length: 2}},
	}
}

// group is an edit in a group of a, b and c.
func group() admission.Manifest {
	m := chat()
	m.Purpose, m.Reference, m.Scope, m.Peer, m.Conversation, m.Revision, m.Epoch = "edit", "msg0", "group", "", "g1", 4, 5
	m.Rosters = append(m.Rosters, admission.Roster{Principal: "c", Version: 3})
	m.Targets = append(m.Targets, admission.Target{Principal: "c", Device: "c1", AccountEpoch: 4, Identity: "i3"})
	return m
}

// control is a media control from a/d0 to b/b1.
func control() admission.Manifest {
	m := chat()
	m.Purpose, m.LogicalID = "control", "ctl1"
	m.Targets = m.Targets[:2]
	return m
}

func text(c string, n int) string { return strings.Repeat(c, n) }

func size(v any) int {
	raw, err := json.Marshal(v)
	if err != nil {
		panic(err)
	}
	return len(raw)
}

// change is one difference from a base manifest. quoted marks the changes
// of a text, which are many: main records fewer functions for them.
type change struct {
	name   string
	apply  func(*admission.Manifest)
	quoted bool
}

// local is the index of the first local target, or 0.
func local(m *admission.Manifest) int {
	for i, t := range m.Targets {
		if t.Local {
			return i
		}
	}
	return 0
}

// fill adds targets up to n.
func fill(m *admission.Manifest, n int) {
	for i := len(m.Targets); i < n; i++ {
		m.Targets = append(m.Targets, admission.Target{Principal: "b", Device: fmt.Sprint("t", i), AccountEpoch: 1, Identity: "i"})
	}
}

// grow makes the manifest exactly n bytes of JSON with the identities of
// its targets: "<" is six bytes there, a letter is one.
func grow(m *admission.Manifest, n int) {
	fill(m, admission.MaxTargets)
	i := 1
	for ; i < len(m.Targets) && n-size(*m) >= 6*128; i++ {
		m.Targets[i].Identity = text("<", 128)
	}
	for ; i < len(m.Targets) && size(*m) < n; i++ {
		m.Targets[i].Identity += text("x", min(n-size(*m), 128-len(m.Targets[i].Identity)))
	}
	if size(*m) != n {
		panic(fmt.Sprint("manifest of ", size(*m), " bytes, not ", n))
	}
}

func changes() []change {
	var out []change
	add := func(name string, apply func(*admission.Manifest)) {
		out = append(out, change{name, apply, strings.Contains(name, ` "`)})
	}
	add("unchanged", func(*admission.Manifest) {})
	for _, id := range []string{"0", "01", "+1", "-1", "9007199254740991", "9007199254740992", "", " 1", "1 ", "1.0", "1e3", "0x1", "１", "9223372036854775807", "9223372036854775808", "abc", "1_000", "2"} {
		add("attempt "+id, func(m *admission.Manifest) { m.AttemptID = id })
	}
	for _, v := range []string{"", "noxa-olm-admission-v2", "NOXA-OLM-ADMISSION-V1", admission.Version + " ", "noxa-olm-v1"} {
		add("version "+v, func(m *admission.Manifest) { m.Version = v })
	}
	hex := text("ab", 32)
	for _, s := range []string{
		"", "TLS-SHA256:" + hex, "tls-sha256;" + hex, "tls-sha256:" + hex[1:], "tls-sha256:" + hex + "a", "tls-sha256:" + strings.ToUpper(hex),
		"tls-sha256:" + hex[:63] + "g", "tls-sha256:" + hex[:63] + "A", "tls-sha256" + "é" + hex[:63], "tls-sha256:" + hex[:62] + "é",
		"tls-sha256:" + text("0", 64), "tls-sha256:" + text("f", 64), text("é", 37) + "a", "tls-sha256:" + hex[:63] + " ", "sha256:" + hex + "abcd",
		// The last one reaches Go as two U+FFFD: JSON carries no other bytes.
		"short", "tls-sha256:", "tls-sha256:" + hex[:62] + "\xff\xff",
	} {
		add("server "+s, func(m *admission.Manifest) { m.Server = s })
	}
	for _, n := range []int64{0, -1, 1, 2, maxSafe, maxSafe + 1, math.MaxInt64, math.MinInt64} {
		add(fmt.Sprint("account epoch ", n), func(m *admission.Manifest) { m.AccountEpoch = n })
		add(fmt.Sprint("account epoch with its device ", n), func(m *admission.Manifest) {
			m.AccountEpoch = n
			m.Targets[local(m)].AccountEpoch = n
		})
		add(fmt.Sprint("deadline ", n), func(m *admission.Manifest) { m.Deadline = n })
		add(fmt.Sprint("revision ", n), func(m *admission.Manifest) { m.Revision = n })
		add(fmt.Sprint("epoch ", n), func(m *admission.Manifest) { m.Epoch = n })
		add(fmt.Sprint("roster version ", n), func(m *admission.Manifest) { m.Rosters[1].Version = n })
		add(fmt.Sprint("target epoch ", n), func(m *admission.Manifest) { m.Targets[1].AccountEpoch = n })
		add(fmt.Sprint("part length ", n), func(m *admission.Manifest) { m.Parts[0].Length = int(n) })
	}
	for _, n := range []int{admission.MaxPartBytes - 1, admission.MaxPartBytes, admission.MaxPartBytes + 1, 3} {
		add(fmt.Sprint("part length ", n), func(m *admission.Manifest) { m.Parts[0].Length = n })
	}
	texts := []string{
		"", text("x", 128), text("x", 129), text("é", 64), text("é", 65), "\x00", "a\x1fb", "\x7f", "\u0085", "\u009f", "\u00a0", "\n",
		"\u2028", "<>&\"\\/'", "\U0001f600", " ",
	}
	for _, s := range texts {
		add(fmt.Sprintf("sender %q", s), func(m *admission.Manifest) { m.Sender = s })
		add(fmt.Sprintf("sender everywhere %q", s), func(m *admission.Manifest) {
			m.Sender, m.Rosters[0].Principal, m.Targets[local(m)].Principal = s, s, s
		})
		add(fmt.Sprintf("device %q", s), func(m *admission.Manifest) { m.Device = s })
		add(fmt.Sprintf("device everywhere %q", s), func(m *admission.Manifest) { m.Device, m.Targets[local(m)].Device = s, s })
		add(fmt.Sprintf("logical id %q", s), func(m *admission.Manifest) { m.LogicalID = s })
		add(fmt.Sprintf("reference %q", s), func(m *admission.Manifest) { m.Reference = s })
		add(fmt.Sprintf("peer %q", s), func(m *admission.Manifest) { m.Peer = s })
		add(fmt.Sprintf("peer everywhere %q", s), func(m *admission.Manifest) {
			m.Peer, m.Rosters[1].Principal = s, s
			for i := range m.Targets {
				if m.Targets[i].Principal == "b" {
					m.Targets[i].Principal = s
				}
			}
		})
		add(fmt.Sprintf("conversation %q", s), func(m *admission.Manifest) { m.Conversation = s })
		add(fmt.Sprintf("roster principal %q", s), func(m *admission.Manifest) { m.Rosters[len(m.Rosters)-1].Principal = s })
		add(fmt.Sprintf("target principal %q", s), func(m *admission.Manifest) { m.Targets[1].Principal = s })
		add(fmt.Sprintf("target device %q", s), func(m *admission.Manifest) { m.Targets[1].Device = s })
		add(fmt.Sprintf("target identity %q", s), func(m *admission.Manifest) { m.Targets[1].Identity = s })
	}
	for _, p := range []string{"chat", "edit", "delete", "control", "", "Chat", "media-key", "message", "edit ", "CONTROL"} {
		add("purpose "+p, func(m *admission.Manifest) { m.Purpose = p })
		add("purpose with a reference "+p, func(m *admission.Manifest) { m.Purpose, m.Reference = p, "ref" })
		add("purpose without a reference "+p, func(m *admission.Manifest) { m.Purpose, m.Reference = p, "" })
	}
	for _, s := range []string{"direct", "group", "", "Direct", "dm", "group "} {
		add("scope "+s, func(m *admission.Manifest) { m.Scope = s })
	}
	add("direct as a group", func(m *admission.Manifest) {
		m.Scope, m.Peer, m.Conversation, m.Revision, m.Epoch = "group", "", "g", 1, 1
	})
	add("group as direct", func(m *admission.Manifest) {
		m.Scope, m.Peer, m.Conversation, m.Revision, m.Epoch = "direct", "b", "", 0, 0
	})
	add("group as direct, two rosters", func(m *admission.Manifest) {
		m.Scope, m.Peer, m.Conversation, m.Revision, m.Epoch = "direct", "b", "", 0, 0
		m.Rosters, m.Targets = m.Rosters[:2], m.Targets[:min(3, len(m.Targets))]
	})
	add("peer is the sender", func(m *admission.Manifest) { m.Peer = "a" })
	add("peer is the sender, one roster", func(m *admission.Manifest) {
		m.Peer, m.Rosters = "a", m.Rosters[:1]
		for i := range m.Targets {
			m.Targets[i].Principal = "a"
		}
	})
	add("no rosters", func(m *admission.Manifest) { m.Rosters = nil })
	add("empty rosters", func(m *admission.Manifest) { m.Rosters = []admission.Roster{} })
	add("sender not in a roster", func(m *admission.Manifest) { m.Rosters = m.Rosters[1:] })
	add("peer not in a roster", func(m *admission.Manifest) { m.Rosters = append(m.Rosters[:1:1], m.Rosters[2:]...) })
	add("roster twice", func(m *admission.Manifest) { m.Rosters = append(m.Rosters, m.Rosters[0]) })
	add("roster twice, other version", func(m *admission.Manifest) {
		m.Rosters = append(m.Rosters, admission.Roster{Principal: "b", Version: 9})
	})
	add("third roster", func(m *admission.Manifest) {
		m.Rosters = append(m.Rosters, admission.Roster{Principal: "z", Version: 1})
	})
	for _, n := range []int{16, 17} {
		add(fmt.Sprint("rosters ", n), func(m *admission.Manifest) {
			for i := len(m.Rosters); i < n; i++ {
				m.Rosters = append(m.Rosters, admission.Roster{Principal: fmt.Sprint("p", i), Version: 1})
			}
		})
	}
	add("no targets", func(m *admission.Manifest) { m.Targets = nil })
	add("empty targets", func(m *admission.Manifest) { m.Targets = []admission.Target{} })
	add("only the local target", func(m *admission.Manifest) { m.Targets = m.Targets[:1] })
	add("two targets", func(m *admission.Manifest) { m.Targets = m.Targets[:2] })
	add("no local target", func(m *admission.Manifest) { m.Targets = m.Targets[1:] })
	add("local target last", func(m *admission.Manifest) {
		m.Targets = append(m.Targets[1:len(m.Targets):len(m.Targets)], m.Targets[0])
	})
	add("nothing local", func(m *admission.Manifest) { m.Targets[0].Local = false })
	add("two local", func(m *admission.Manifest) { m.Targets[1].Local = true })
	add("two local, the same", func(m *admission.Manifest) { m.Targets = append(m.Targets, m.Targets[0]) })
	add("two local of the sender", func(m *admission.Manifest) {
		m.Targets = append(m.Targets, admission.Target{Principal: "a", Device: "d5", AccountEpoch: 1, Identity: "i", Local: true})
	})
	add("local of another principal", func(m *admission.Manifest) { m.Targets[0].Principal = "b" })
	add("local of another device", func(m *admission.Manifest) { m.Targets[0].Device = "d9" })
	add("local of another epoch", func(m *admission.Manifest) { m.Targets[0].AccountEpoch = 2 })
	add("the other target local instead", func(m *admission.Manifest) { m.Targets[0].Local, m.Targets[1].Local = false, true })
	add("device twice", func(m *admission.Manifest) { m.Targets[1].Device = m.Targets[0].Device })
	add("device twice, same principal", func(m *admission.Manifest) {
		m.Targets = append(m.Targets, admission.Target{Principal: "b", Device: "b1", AccountEpoch: 7, Identity: "i9"})
	})
	add("target of the sender", func(m *admission.Manifest) { m.Targets[1].Principal = "a" })
	add("another device of the sender", func(m *admission.Manifest) {
		m.Targets = append(m.Targets, admission.Target{Principal: "a", Device: "d1", AccountEpoch: 1, Identity: "i8"})
	})
	add("another device of the peer", func(m *admission.Manifest) {
		m.Targets = append(m.Targets, admission.Target{Principal: "b", Device: "b3", AccountEpoch: 1, Identity: "i7"})
	})
	add("a control to a device of the sender", func(m *admission.Manifest) {
		m.Targets = []admission.Target{m.Targets[0], {Principal: "a", Device: "d1", AccountEpoch: 1, Identity: "i8"}}
	})
	for _, n := range []int{admission.MaxTargets, admission.MaxTargets + 1} {
		add(fmt.Sprint("targets ", n), func(m *admission.Manifest) { fill(m, n) })
	}
	add("no parts", func(m *admission.Manifest) { m.Parts = nil })
	add("empty parts", func(m *admission.Manifest) { m.Parts = []admission.Part{} })
	for _, n := range []int{2, admission.MaxParts, admission.MaxParts + 1} {
		add(fmt.Sprint("parts ", n), func(m *admission.Manifest) {
			for i := len(m.Parts); i < n; i++ {
				m.Parts = append(m.Parts, m.Parts[0])
			}
		})
	}
	digest := emptyDigest
	for _, d := range []string{"", strings.ToUpper(digest), digest[1:], digest + "0", digest[:63] + "g", digest[:63] + "é", text("0", 64), " " + digest[1:], digest[:62]} {
		add("part digest "+d, func(m *admission.Manifest) { m.Parts[0].Digest = d })
	}
	// The wire: the manifest and its parts together are at most 4 MiB.
	for _, over := range []int{0, 1} {
		add(fmt.Sprint("wire bytes over ", over), func(m *admission.Manifest) {
			m.Parts = nil
			for i := 0; i < admission.MaxParts; i++ {
				m.Parts = append(m.Parts, admission.Part{Digest: digest, Length: admission.MaxPartBytes})
			}
			// The last part is shorter by what the manifest takes.
			m.Parts[admission.MaxParts-1].Length -= size(*m) - over
			total := 0
			for _, p := range m.Parts {
				total += p.Length
			}
			if size(*m)+total != admission.MaxWireBytes+over {
				panic(fmt.Sprint("wire of ", size(*m)+total, " bytes"))
			}
		})
	}
	// The manifest alone is at most 128 KiB.
	for _, over := range []int{0, 1} {
		add(fmt.Sprint("manifest bytes over ", over), func(m *admission.Manifest) { grow(m, admission.MaxManifestBytes+over) })
	}
	return out
}

// freeze is Go's own parts for a manifest and copies, for the inputs of
// Open.
func freeze(m admission.Manifest, copies []admission.Copy) (admission.Manifest, [][]byte) {
	m = clone(m)
	p, err := admission.Freeze(&m, copies)
	if err != nil {
		panic(err)
	}
	return m, p
}

// with is the manifest with the digests and lengths of the given parts.
func with(m admission.Manifest, texts ...string) (admission.Manifest, [][]byte) {
	m = clone(m)
	m.Parts = nil
	var raw [][]byte
	for _, t := range texts {
		raw = append(raw, []byte(t))
		m.Parts = append(m.Parts, admission.Part{Digest: admission.Digest([]byte(t)), Length: len(t)})
	}
	return m, raw
}

func copies(m admission.Manifest, envelope string) []admission.Copy {
	var out []admission.Copy
	for _, t := range m.Targets {
		if !t.Local {
			out = append(out, admission.Copy{Principal: t.Principal, Device: t.Device, AccountEpoch: t.AccountEpoch, SessionID: "s-" + t.Device, Envelope: json.RawMessage(envelope)})
		}
	}
	return out
}

func nested(n int) string { return text("[", n) + text("]", n) }

// documents are texts that are JSON, nearly JSON, or JSON that Go reads in
// a way of its own.
func documents() []string {
	return []string{
		``, ` `, `1`, ` 1 `, "\t\n\r 1\t\n\r ", "\f1", "\v1", "\u00a01", "\ufeff1", "\ufeff{}", "1\x00", `1 2`, `1,`, `{} {}`, `{}x`, `[]]`, `{}{}`, "{}\n", "\n[]",
		`-0`, `01`, `-01`, `1.`, `.1`, `1.5`, `1e5`, `1E+5`, `1e-5`, `1e`, `1e+`, `1e999`, `-1e999`, `1e-999`, `-`, `+1`, `0x1`, `NaN`, `Infinity`, `-Infinity`, `1_0`, `--1`, `-x`, `1.x`, `1ex`, `1e+x`,
		`123456789012345678901234567890`, `1.0`, `-0.0`, `00`, `0e0`, `1e0005`, `1.7976931348623157e308`, `1.7976931348623159e308`, `1e308`, `1e309`, `-1.8e308`, `4.9e-324`,
		`"a"`, `""`, `"\b\f\n\r\t\"\\\/"`, `"\u0000"`, `"\u00e9\u20ac"`, `"\ud800"`, `"\udc00"`, `"\ud83d\ude00"`, `"\ud800\ud800"`, `"\ud800x"`, `"\ud800\u0041"`, `"\uD83D\uDE00"`,
		`"\x41"`, `"\'"`, `"\a"`, `"\u12"`, `"\u12g4"`, `"\U0041"`, `"\u"`, `"\u12`, `"\`, `"\"`, `"\u 123"`, "\"\\u`123\"", "\"\\`\"", `"\ `, "\"\\u12é\"", "\"\\é\"", "\"\\u\xff\xff\xff\xff\"", "\"\\u000\x7f\"", `"\uD800\u12"`,
		"\"\x00\"", "\"\x01\"", "\"\x1f\"", "\"\x7f\"", "\"\t\"", "\"\n\"", "\"\xff\"", "\"\xc3\"", "\"\xc3\x28\"", "\"\xe2\x82\"", "\"\xc0\x80\"", "\"\xed\xa0\x80\"", "\"\xf4\x90\x80\x80\"", "\"\xf0\x9f\x98\x80\"", "\"é€\"", "\"\u2028\u2029<>&\"", "\"<\"",
		`"abc`, `'a'`, `'`, `"a" "b"`, "é", "\xff", "\x7f", "\x00",
		`true`, `false`, `null`, `True`, `nul`, `nulll`, `tru`, `truex`, `trux`, `nulx`, `fals`, `falsx`, `t`, `n`, `f`, `NULL`,
		`[]`, `[ ]`, `[1,]`, `[,1]`, `[1 2]`, `[1,,2]`, `[`, `]`, `[1`, `[1,`, `{`, `}`, `{}`, `{ }`, `{"a"}`, `{"a":}`, `{"a":1,}`, `{,}`, `{"a" 1}`, `{"a":1 "b":2}`, `{a:1}`, `{1:1}`, `{"a":1,"a":2}`, `{"a":1,"\u0061":2}`,
		`{"":1}`, `{"a":1}}`, `[1,2`, `{"a":[1,{"b":null}]}`, `{"a"`, `{"a":`, `{"a":1`, `{"a":1,`, `[}`, `{]`, `[1}`, `{"a":1]`, `{"a":tru}`, `[nul]`, `[nulx]`, "[\"a\" é]", "{\"a\":1 \xff}", "{\"a\"\t\x00}", "[1]\xff", "[1,\u2028]",
		"// c\n1", `/* c */1`, `1 // c`, `[1, 2 , 3]`, `{ "a" : 1 , "b" : [ ] }`, `{"a":"<>&\u2028"}`, "{\"a\":\"\xff\"}", "{\"\xff\":1,\"\xfe\":2}", `{"a":1e999}`, `[1e999]`, `{"k":"\ud800"}`,
		"{\"a\":\"x\u2028y\"}", `{"a":"\u003c"}`, `{"a":"\/"}`, `{"a":"\u00E9"}`, `{"a":1.0e+02}`, `{"A":1}`, `{"a_b":1}`, `{"a-b":1}`, `{"a1":1}`, `{"é":1}`, `{"a":{"B":1}}`, `[{"a":1},{"a":2}]`, `{"a":{"a":1},"b":{"a":2}}`, `{"a":[{"":1}]}`,
		`{"<":"<"}`, "{\"\u2028\":1}", ` { "a" : [ 1 , { "b" : "c d" } ] , "e" : " " } `, "[\n\t1,\r\n 2\n]",
		nested(15), nested(16), nested(17), nested(18), text("[", 16) + "1" + text("]", 16), text("[", 17) + "1" + text("]", 17),
		text(`{"a":`, 16) + "1" + text("}", 16), text(`{"a":`, 17) + "1" + text("}", 17), text(`{"a":`, 17) + "{}" + text("}", 17),
	}
}

type field struct{ name, kind string }

// typed are documents for a struct of the wire: every field with every
// kind of value.
func typed(fields []field) []string {
	values := []string{`null`, `"x"`, `""`, `1`, `-0`, `0`, `1.0`, `1e0`, `1E2`, `0.0`, `9007199254740991`, `9223372036854775807`, `9223372036854775808`, `-9223372036854775808`, `-9223372036854775809`,
		`123456789012345678901234567890`, `1e999`, `true`, `false`, `[]`, `[null]`, `[{}]`, `[1]`, `[[]]`, `{}`, `{"x":1}`, ` 1 `, `"\ud800\u0000<\u00e9"`, "\"\xff\xfe\"", `"1"`, `[1 , 2]`, `{"a" : [ ]}`, `"a\u0041"`}
	out := []string{`{}`, `null`, `[]`, `[{}]`, `1`, `"x"`, `true`, `{"unknown":1}`}
	var all []string
	for _, f := range fields {
		for _, v := range values {
			out = append(out, fmt.Sprintf(`{"%s":%s}`, f.name, v))
		}
		out = append(out,
			fmt.Sprintf(`{"%s":1,"%s":1}`, f.name, f.name), fmt.Sprintf(`{"%s":"a","%s":"b"}`, f.name, f.name),
			fmt.Sprintf(`{"%s":null}`, strings.ToUpper(f.name)), fmt.Sprintf(`{"%s":null}`, strings.ToUpper(f.name[:1])+f.name[1:]),
			fmt.Sprintf(`{"%s":null}`, strings.ReplaceAll(f.name, "_", "")), fmt.Sprintf(`{"\u00%02x%s":null}`, f.name[0], f.name[1:]),
			fmt.Sprintf(`{"%s ":null}`, f.name), fmt.Sprintf(`{"%s":null,"x":1}`, f.name),
		)
		good := map[string]string{"string": `"s"`, "int": `7`, "bool": `true`, "raw": `{"k": [1, "<"]}`, "list": `[]`, "struct": `{}`}[f.kind]
		all = append(all, fmt.Sprintf(`"%s":%s`, f.name, good))
	}
	return append(out, "{"+strings.Join(all, ",")+"}", "{ "+strings.Join(all, " , ")+" }", "{"+strings.Join(all, ",")+`,"zz":1}`)
}

func main() {
	emit("PackageConstants")

	for _, b := range [][]byte{nil, {}, []byte("abc"), []byte("[]"), {0}, bytes.Repeat([]byte{0xff}, 64), []byte(text("a", 1000))} {
		emit("Digest", ints(b))
	}
	for _, id := range []string{"0", "1", "01", "+1", "-1", "-0", "9007199254740991", "9007199254740992", "9007199254740990", "", " 1", "1 ", "1.0", "1e3", "0x1", "0b1", "１", "9223372036854775807", "9223372036854775808", "-9223372036854775808", "abc", "1_000", "１２", "1\x00", "10", "00", "٣"} {
		emit("AttemptSequence", id)
	}

	// Manifests: every refusal reason and every bound, through every
	// function that takes a manifest.
	bases := []struct {
		name  string
		build func() admission.Manifest
	}{{"chat", chat}, {"group", group}, {"control", control}}
	for _, base := range bases {
		original := base.build()
		frozen, frozenParts := freeze(original, copies(original, `{"x":1}`))
		for _, c := range changes() {
			// The texts of a field are checked the same way in every base
			// but for the fields a group has.
			group := strings.HasPrefix(c.name, "conversation") || strings.HasPrefix(c.name, "reference") || strings.HasPrefix(c.name, "roster principal")
			if c.quoted && base.name != "chat" && !(group && base.name == "group") {
				continue
			}
			m := clone(original)
			c.apply(&m)
			valid, small, first := m.Validate() == nil, size(m) < 20000, base.name == "chat"
			emit("Validate", manifest(m))
			// What the other functions add to Validate shows where the
			// manifest is valid; the chat base records them for every
			// change that is not one more text.
			if valid || first && !c.quoted && small {
				emit("Bytes", manifest(m))
			}
			if small && (!c.quoted || strings.HasPrefix(c.name, "peer") || strings.HasPrefix(c.name, "target principal")) {
				emit("ControlTarget", manifest(m))
			}
			if small && (valid || first && !c.quoted || strings.Contains(c.name, "part")) {
				emit("Freeze", manifest(m), list(copies(m, `{"x": [1, "<"]}`), cp))
			}
			// The parts Go froze for the unchanged manifest, under this one.
			changed := clone(frozen)
			c.apply(&changed)
			if changed.Validate() == nil || first && !c.quoted || strings.Contains(c.name, "part") || strings.HasPrefix(c.name, "wire") {
				emit("Open", manifest(changed), parts(frozenParts))
			}
			if first && small && len(m.Targets) > 1 {
				emit("ExpectedBinding", manifest(m), target(m.Targets[1]))
				if !c.quoted {
					emit("Context", manifest(m), target(m.Targets[1]))
				}
			}
		}
	}
	// Values no manifest check stops: what Context and ExpectedBinding do
	// with them.
	var zero admission.Manifest
	weird := admission.Manifest{Version: "v", Server: "s<>&\u2028", Sender: "\"\\", Device: "\x00\x7f", AccountEpoch: math.MinInt64, AttemptID: "é", LogicalID: "\ufffd", Purpose: "p", Reference: "r", Scope: "s", Peer: "\U0001f600", Conversation: "c\n", Revision: math.MaxInt64, Epoch: -1, Deadline: -2}
	for _, m := range []admission.Manifest{zero, weird} {
		for _, t := range []admission.Target{{}, {Principal: "p<", Device: "d\u2029", AccountEpoch: math.MaxInt64, Identity: "i", Local: true}} {
			emit("Context", manifest(m), target(t))
			emit("ExpectedBinding", manifest(m), target(t))
			emit("ControlTarget", manifest(m))
			emit("Validate", manifest(m))
		}
	}
	// The conversation of a direct binding: the two principals in byte
	// order, as JSON. The last pairs are shared with the JavaScript client.
	raw, err := os.ReadFile("internal/e2ee/admission/testdata/binding-unicode.json")
	if err != nil {
		panic(err)
	}
	var vectors []struct{ Sender, Peer string }
	if err = json.Unmarshal(raw, &vectors); err != nil {
		panic(err)
	}
	pairs := [][2]string{{"b", "a"}, {"a", "b"}, {"a", "a"}, {"", "x"}, {"x", ""}, {"", ""}, {"\uffff", "\U00010000"}, {"\U00010000", "\uffff"}, {"é", "e\u0301"}, {"Z", "a"}, {"a", "B"}, {"ab", "a"}, {"\"", "\\"}, {"<", ">"}, {"\u2028", "\u2029"}, {"\x7f", "\x00"}, {"a\x01", "a"}, {"\ufffd", "\ue000"}}
	for _, v := range vectors {
		pairs = append(pairs, [2]string{v.Sender, v.Peer})
	}
	for _, p := range pairs {
		for _, scope := range []string{"direct", "group", "", "Direct"} {
			for _, purpose := range []string{"chat", "control", "edit", "delete", "", "message", "media-key", "Chat"} {
				if scope != "direct" && purpose != "chat" && p != pairs[0] {
					continue
				}
				m := admission.Manifest{Server: server, Scope: scope, Sender: p[0], Peer: p[1], Conversation: "conv<" + p[0], Device: "dev", LogicalID: "lid", Purpose: purpose}
				emit("ExpectedBinding", manifest(m), target(admission.Target{Principal: p[1], Device: "t1", AccountEpoch: 1}))
			}
		}
	}

	// Open: what a part may hold. Each text is one part; the manifest
	// carries its digest and length.
	b1 := `{"principal":"b","device":"b1","account_epoch":2,"session_id":"s1","envelope":{"x":1}}`
	b2 := `{"principal":"b","device":"b2","account_epoch":3,"session_id":"s2","claim_id":"c2","envelope":[1, 2]}`
	one := func(field, value string) string {
		fields := map[string]string{"principal": `"b"`, "device": `"b1"`, "account_epoch": `2`, "session_id": `"s1"`, "envelope": `{"x":1}`}
		if value == "" {
			delete(fields, field)
		} else {
			fields[field] = value
		}
		var out []string
		for _, name := range []string{"principal", "device", "account_epoch", "session_id", "claim_id", "envelope"} {
			if v, ok := fields[name]; ok {
				out = append(out, fmt.Sprintf(`"%s":%s`, name, v))
			}
		}
		return "{" + strings.Join(out, ",") + "}"
	}
	envelope := func(n int) string { return `"` + text("e", n-2) + `"` }
	partTexts := [][]string{
		{"[" + b1 + "," + b2 + "]"}, {"[" + b2 + "," + b1 + "]"}, {"[" + b1 + "]", "[" + b2 + "]"}, {"[" + b2 + "]", "[" + b1 + "]"}, {"[]", "[" + b1 + "," + b2 + "]"},
		{"[" + b1 + "," + b2 + "]", "[]"}, {"null", "[" + b1 + "," + b2 + "]"}, {" [ " + b1 + " , " + b2 + " ] "}, {"[" + b1 + "," + b2 + "]\n"},
		{"[]"}, {"null"}, {"[ ]"}, {"{}"}, {"[" + b1 + "]"}, {"[" + b2 + "]"}, {"[" + b1 + "," + b1 + "," + b2 + "]"}, {"[" + b1 + "," + b2 + "," + b1 + "]"}, {"[" + b1 + "," + b2 + "]", "[" + b1 + "]"},
		{"[" + b1 + "," + b2 + `,{"principal":"a","device":"d0","account_epoch":1,"session_id":"s","envelope":{}}]`},
		{"[" + b1 + "," + b2 + `,{"principal":"b","device":"b9","account_epoch":1,"session_id":"s","envelope":{}}]`},
		{"[" + b1 + "," + b2 + ",null]"}, {"[" + b1 + "," + b2 + ",{}]"}, {"[null," + b2 + "]"}, {"[" + b1 + "," + b2 + "]x"}, {"[" + b1 + "," + b2 + "][]"}, {"\ufeff[" + b1 + "," + b2 + "]"},
		{"[" + b1 + "," + b2 + "", "]"}, {"[" + b1 + ",", b2 + "]"}, {"1"}, {"12"}, {`""`}, {"[" + b1 + "," + strings.Replace(b2, `"claim_id"`, `"Claim_id"`, 1) + "]"},
		{"[" + b1 + "," + strings.Replace(b2, `"claim_id":"c2"`, `"claim_id":"c2","claim_id":"c2"`, 1) + "]"}, {"[" + b1 + "," + strings.Replace(b2, `"claim_id":"c2"`, `"claim_id":"c2","extra":1`, 1) + "]"},
		{"[" + b1 + "," + strings.Replace(b2, `"claim_id":"c2",`, ``, 1) + "]"}, {"[" + strings.Replace(b1, `"device"`, `"\u0064evice"`, 1) + "," + b2 + "]"},
	}
	values := map[string][]string{
		"principal":     {"", `null`, `"a"`, `"B"`, `"b "`, `1`, `"\u0062"`, `["b"]`},
		"device":        {"", `null`, `"b2"`, `"B1"`, `"b\u0031"`, `"d0"`, `1`, `""`, "\"b1\xff\"", `"b1\ud800"`},
		"account_epoch": {"", `null`, `1`, `3`, `2.0`, `2e0`, `"2"`, `-2`, `0`, `02`, `9223372036854775808`, ` 2 `, `true`, `20E-1`},
		"session_id":    {"", `null`, `""`, `"` + text("s", 128) + `"`, `"` + text("s", 129) + `"`, `"\u0000"`, `"\n"`, `"\u007f"`, `"\u0085"`, `"\ud800"`, "\"\xff\"", `"<>&"`, `1`, `"\u2028"`, `"é"`},
		"claim_id":      {`null`, `""`, `"c"`, `"` + text("c", 128) + `"`, `"` + text("c", 129) + `"`, `"\u0000"`, `"\u009f"`, `" "`, `1`, `[]`, `"\ud800"`},
		"envelope": {"", `null`, `1`, `12`, `""`, `{}`, `[]`, `true`, `-0`, `1e999`, `{"a":1e999}`, `[1,1e309]`, `[1e308]`, `"\ud800"`, "\"\xff\"", `{"a":1,"a":2}`, `{"A":1}`, `{"":1}`, `{"a-b":1}`, ` { "a" : 1 } `, `{"a":"<>&` + "\u2028" + `"}`,
			nested(13), nested(14), nested(15), nested(16), text("[", 14) + "1" + text("]", 14), text("[", 15) + "1" + text("]", 15),
			envelope(admission.MaxControlEnvelopeBytes), envelope(admission.MaxControlEnvelopeBytes + 1),
			envelope(admission.MaxEnvelopeBytes), envelope(admission.MaxEnvelopeBytes + 1), envelope(admission.MaxEnvelopeBytes) + " "},
	}
	for _, name := range []string{"principal", "device", "account_epoch", "session_id", "claim_id", "envelope"} {
		for _, v := range values[name] {
			partTexts = append(partTexts, []string{"[" + one(name, v) + "," + b2 + "]"})
		}
	}
	for _, texts := range partTexts {
		m, raw := with(chat(), texts...)
		emit("Open", manifest(m), parts(raw))
		for _, t := range texts {
			if len(t) <= 4096 {
				emit("DecodeCopies", ints([]byte(t)), admission.MaxPartBytes)
			}
		}
	}
	// A control has one copy and a smaller envelope; a manifest with only
	// its own device has none.
	for _, v := range values["envelope"] {
		if len(v) > admission.MaxControlEnvelopeBytes+1 {
			continue
		}
		m, raw := with(control(), "["+one("envelope", v)+"]")
		emit("Open", manifest(m), parts(raw))
	}
	alone := chat()
	alone.Targets = alone.Targets[:1]
	for _, texts := range [][]string{{"[]"}, {"null"}, {" [] "}, {"[]", "null", "[ ]"}, {"[" + b1 + "]"}, {"{}"}, {"[null]"}, {"12"}, {"[1]"}} {
		m, raw := with(alone, texts...)
		emit("Open", manifest(m), parts(raw))
	}
	// The parts themselves: missing, too many, changed.
	frozen, good := freeze(chat(), copies(chat(), `{"x":1}`))
	changedPart := append([]byte(nil), good[0]...)
	changedPart[0] ^= 1
	spaced := append(append([]byte(nil), good[0]...), ' ')
	for _, p := range [][][]byte{good, nil, {}, {nil}, {{}}, {changedPart}, {spaced}, {good[0], good[0]}, {good[0], []byte("[]")}, {good[0][:len(good[0])-1]}, {[]byte("[]")}} {
		emit("Open", manifest(frozen), parts(p))
	}

	// Freeze: the copies it is given.
	for _, base := range bases {
		m := base.build()
		good := copies(m, `{"x":1}`)
		limit := admission.MaxEnvelopeBytes
		if base.name == "control" {
			limit = admission.MaxControlEnvelopeBytes
		}
		sets := [][]admission.Copy{nil, {}, good, good[:len(good)-1], append(append([]admission.Copy(nil), good...), good[0])}
		swapped := append([]admission.Copy(nil), good...)
		swapped[0], swapped[len(swapped)-1] = swapped[len(swapped)-1], swapped[0]
		sets = append(sets, swapped)
		for _, e := range []json.RawMessage{nil, {}, json.RawMessage(`null`), json.RawMessage(`1`), json.RawMessage(`12`), json.RawMessage(` { "a" : "<>&` + "\u2028" + `\/\u00e9" , "b" : [ 1.0e+02 , -0 ] } `),
			json.RawMessage(`{"a":1,"a":2}`), json.RawMessage(`{"A":1}`), json.RawMessage(`x`), json.RawMessage(`{"a":}`), json.RawMessage(`[1,]`), json.RawMessage(`{} {}`), json.RawMessage("\"\xff\""), json.RawMessage(`"\ud800"`),
			json.RawMessage(`[1e999]`), json.RawMessage(envelope(limit)), json.RawMessage(envelope(limit + 1)), json.RawMessage(envelope(limit-1) + " "), json.RawMessage(" " + envelope(limit)),
			json.RawMessage(nested(15)), json.RawMessage(nested(16)), json.RawMessage(nested(5000))} {
			if base.name == "group" && len(e) > 4096 {
				continue
			}
			set := append([]admission.Copy(nil), good...)
			set[0].Envelope = e
			sets = append(sets, set)
		}
		for _, change := range []func(*admission.Copy){
			func(c *admission.Copy) { c.Principal = "a" }, func(c *admission.Copy) { c.Device = "zz" }, func(c *admission.Copy) { c.Device = "d0" },
			func(c *admission.Copy) { c.AccountEpoch = 9 }, func(c *admission.Copy) { c.AccountEpoch = math.MinInt64 }, func(c *admission.Copy) { c.SessionID = "" },
			func(c *admission.Copy) { c.SessionID = text("s", 128) }, func(c *admission.Copy) { c.SessionID = text("s", 129) }, func(c *admission.Copy) { c.SessionID = "\x00" },
			func(c *admission.Copy) { c.SessionID = "<>&\u2028\"\\" }, func(c *admission.Copy) { c.ClaimID = "claim" }, func(c *admission.Copy) { c.ClaimID = text("c", 129) },
			func(c *admission.Copy) { c.ClaimID = "\x7f" }, func(c *admission.Copy) { c.ClaimID = "\u2029é" }, func(c *admission.Copy) { c.Principal, c.Device = "", "" },
		} {
			set := append([]admission.Copy(nil), good...)
			change(&set[0])
			sets = append(sets, set)
		}
		for _, set := range sets {
			emit("Freeze", manifest(m), list(set, cp))
		}
	}
	// As many copies as targets allow, and one more.
	for _, n := range []int{admission.MaxTargets, admission.MaxTargets + 1} {
		m := chat()
		m.Targets = m.Targets[:1]
		fill(&m, n)
		emit("Freeze", manifest(m), list(copies(m, `{}`), cp))
		all := copies(m, `{}`)
		m.Targets = m.Targets[:admission.MaxTargets]
		emit("Freeze", manifest(m), list(all, cp))
	}
	// Where a part ends. A long claim id fills a part without a megabyte
	// of envelopes; Go then refuses the copies, but has written the parts
	// into the manifest. claim is a claim id of n bytes of JSON: "<" is
	// six bytes there.
	claim := func(n int) string { return text("<", n/6) + text("c", n%6) }
	m := chat()
	first := admission.Copy{Principal: "b", Device: "b1", AccountEpoch: 2, SessionID: "s", ClaimID: "", Envelope: json.RawMessage(`{}`)}
	second := admission.Copy{Principal: "b", Device: "b2", AccountEpoch: 3, SessionID: "s", Envelope: json.RawMessage(`{}`)}
	for _, over := range []int{-1, 0, 1} {
		// "[" first "," second "]" is MaxPartBytes+over bytes.
		filled := first
		filled.ClaimID = claim(admission.MaxPartBytes + over - 3 - size(second) - size(first) - len(`"claim_id":"",`))
		if got := 3 + size(filled) + size(second); got != admission.MaxPartBytes+over {
			panic(fmt.Sprint("part bytes ", got))
		}
		emit("Freeze", manifest(m), list([]admission.Copy{filled, second}, cp))
		if over >= 0 {
			emit("Freeze", manifest(m), list([]admission.Copy{second, filled}, cp))
		}
	}
	// One copy that is larger than a part on its own, alone and between
	// two others: three parts.
	large := first
	large.ClaimID = claim(admission.MaxPartBytes)
	emit("Freeze", manifest(m), list([]admission.Copy{large}, cp))
	emit("Freeze", manifest(m), list([]admission.Copy{second, large, second}, cp))
	// How deep an envelope may be nested for Go to write it: one level
	// less in a part than alone. At 9999 Go writes the copy and not the
	// part; a large copy after it makes Go close that part early.
	for _, depth := range []int{9998, 9999, 10000} {
		deep := first
		deep.Envelope = json.RawMessage(nested(depth))
		emit("Freeze", manifest(m), list([]admission.Copy{second, deep}, cp))
		if depth == 9999 {
			emit("Freeze", manifest(m), list([]admission.Copy{deep, second}, cp))
			large.Device = "b2"
			emit("Freeze", manifest(m), list([]admission.Copy{deep, large}, cp))
		}
	}

	// Decode: the grammar of the wire and each of its types.
	limits := []int{1 << 20, 0, -1, 1, math.MaxInt64, math.MinInt64}
	docs := documents()
	wire := map[string][]field{
		"DecodeManifest": {{"version", "string"}, {"server", "string"}, {"sender", "string"}, {"device", "string"}, {"account_epoch", "int"}, {"attempt_id", "string"}, {"logical_id", "string"}, {"purpose", "string"},
			{"reference", "string"}, {"scope", "string"}, {"peer", "string"}, {"conversation", "string"}, {"revision", "int"}, {"epoch", "int"}, {"deadline", "int"}, {"rosters", "list"}, {"targets", "list"}, {"parts", "list"}},
		"DecodeReceipt": {{"state", "string"}, {"attempt_id", "string"}, {"digest", "string"}, {"server", "string"}, {"account_epoch", "int"}, {"logical_id", "string"}, {"message_id", "string"}, {"reason", "string"}},
		"DecodeContext": {{"version", "string"}, {"server", "string"}, {"sender", "string"}, {"device", "string"}, {"account_epoch", "int"}, {"attempt_id", "string"}, {"logical_id", "string"}, {"purpose", "string"}, {"reference", "string"},
			{"scope", "string"}, {"peer", "string"}, {"conversation", "string"}, {"revision", "int"}, {"epoch", "int"}, {"target_principal", "string"}, {"target_device", "string"}, {"target_epoch", "int"}},
		"DecodeEnvelope": {{"version", "string"}, {"session_id", "string"}, {"binding", "struct"}, {"message", "raw"}},
	}
	for _, fn := range []string{"DecodeManifest", "DecodeCopies", "DecodeReceipt", "DecodeContext", "DecodeEnvelope"} {
		for _, d := range docs {
			emit(fn, ints([]byte(d)), limits[0])
		}
		for _, d := range typed(wire[fn]) {
			emit(fn, ints([]byte(d)), limits[0])
		}
		// The limit: the text is three bytes long.
		for _, max := range append(limits, 2, 3, 4) {
			emit(fn, ints([]byte(` {}`)), max)
			emit(fn, ints([]byte(`[ ]`)), max)
			emit(fn, ints(nil), max)
			emit(fn, ints([]byte{}), max)
		}
	}
	for _, d := range []string{
		`{"rosters":[{"principal":"p","version":1},null,{}],"targets":[{"principal":"p","device":"d","account_epoch":1,"identity":"i","local":true},{"local":false},{"local":null}],"parts":[{"digest":"d","length":2}]}`,
		`{"rosters":[{"principal":1}]}`, `{"rosters":[{"version":"1"}]}`, `{"rosters":[{"extra":1}]}`, `{"rosters":[[]]}`, `{"rosters":[1]}`, `{"rosters":{}}`, `{"rosters":[{"principal":"p","principal":"q"}]}`,
		`{"targets":[{"local":1}]}`, `{"targets":[{"local":"true"}]}`, `{"targets":[{"local":[]}]}`, `{"targets":[{"Local":true}]}`, `{"targets":[{"account_epoch":1.5}]}`,
		`{"parts":[{"length":1.0}]}`, `{"parts":[{"length":9223372036854775807}]}`, `{"parts":[{"length":9223372036854775808}]}`, `{"parts":[{"length":-9223372036854775808}]}`, `{"parts":[{"length":-0}]}`, `{"parts":[{"length":null,"digest":null}]}`,
		`{"parts":[{"length":2147483648}]}`, `{"parts":[{"length":"2"}]}`, `{"rosters":[],"targets":[],"parts":[]}`, `{"rosters":null,"targets":null,"parts":null}`, `{"rosters":[null],"targets":[null],"parts":[null]}`,
	} {
		emit("DecodeManifest", ints([]byte(d)), limits[0])
	}
	for _, d := range []string{
		`[{"principal":"p","device":"d","account_epoch":1,"session_id":"s","claim_id":"c","envelope": {"a" : [1 , "<"]} },null,{},{"envelope":null},{"envelope":"\ud800"}]`,
		`[{"envelope":1e999}]`, `[{"envelope":{"A":1}}]`, `[{"envelope":` + nested(14) + `}]`, `[{"envelope":` + nested(15) + `}]`, `[[]]`, `[1]`, `[{"principal":1}]`, `[{"extra":1}]`, `[{"account_epoch":"1"}]`, `[{"claim_id":null,"session_id":null}]`,
	} {
		emit("DecodeCopies", ints([]byte(d)), limits[0])
	}
	binding := `{"server":"s","conversation":"c","sender":"a","sender_device":"d","recipient":"r","recipient_device":"rd","message_id":"m","purpose":"p"}`
	for _, d := range []string{
		`{"version":"v","session_id":"s","binding":` + binding + `,"message":{"type":0,"body":"AAAA"}}`, `{"binding":null}`, `{"binding":{}}`, `{"binding":[]}`, `{"binding":{"server":1}}`, `{"binding":{"extra":""}}`,
		`{"binding":{"server":"a","server":"b"}}`, `{"binding":{"Server":"a"}}`, `{"binding":{"purpose":null}}`, `{"message":  [1 , {"a" : "<"}]  }`, `{"message":1e999}`, `{"message":{"A":1}}`,
		`{"message":` + nested(15) + `}`, `{"message":` + nested(16) + `}`, `{"message":` + nested(17) + `}`,
		`{"message":` + text(`{"a":`, 15) + "1" + text("}", 15) + `}`, `{"message":` + text(`{"a":`, 16) + "1" + text("}", 16) + `}`,
	} {
		emit("DecodeEnvelope", ints([]byte(d)), limits[0])
	}

	// Payloads.
	chatManifest := chat()
	t1 := chatManifest.Targets[1]
	bodies := []json.RawMessage{nil, {}}
	for _, d := range docs {
		bodies = append(bodies, json.RawMessage(d))
	}
	for _, d := range []string{`{"mentions":{"User-1":1,"é":2}}`, text("[", 20) + "0" + text("]", 20), `{"key":1,"key":2}`, nested(9999), nested(10000)} {
		bodies = append(bodies, json.RawMessage(d))
	}
	for _, body := range bodies {
		emit("SealPayload", manifest(chatManifest), target(t1), ints(body))
	}
	for _, m := range []admission.Manifest{zero, weird, group(), control()} {
		for _, body := range []json.RawMessage{nil, json.RawMessage(`{"text":"hello"}`), json.RawMessage(`x`)} {
			emit("SealPayload", manifest(m), target(admission.Target{Principal: "p<", Device: "d\u2029", AccountEpoch: math.MaxInt64, Identity: "ignored", Local: true}), ints(body))
		}
	}
	seal := func(m admission.Manifest, t admission.Target, body string) string {
		plain, err := admission.SealPayload(m, t, json.RawMessage(body))
		if err != nil {
			panic(err)
		}
		return plain
	}
	plain := seal(chatManifest, t1, `{"text":"hello","n":[1, 2]}`)
	open := func(m admission.Manifest, t admission.Target, plaintext string) {
		emit("OpenPayload", manifest(m), target(t), ints([]byte(plaintext)))
	}
	open(chatManifest, t1, plain)
	emit("OpenPayload", manifest(chatManifest), target(t1), nil)
	// Every part of the context binds: the same plaintext under a manifest
	// or a target that differs in one of them.
	for _, change := range []func(*admission.Manifest){
		func(m *admission.Manifest) { m.Server += "x" }, func(m *admission.Manifest) { m.Sender = "A" }, func(m *admission.Manifest) { m.Device = "d1" },
		func(m *admission.Manifest) { m.AccountEpoch++ }, func(m *admission.Manifest) { m.AttemptID = "2" }, func(m *admission.Manifest) { m.LogicalID = "msg2" },
		func(m *admission.Manifest) { m.Purpose = "edit" }, func(m *admission.Manifest) { m.Reference = "r" }, func(m *admission.Manifest) { m.Scope = "group" },
		func(m *admission.Manifest) { m.Peer = "c" }, func(m *admission.Manifest) { m.Conversation = "g" }, func(m *admission.Manifest) { m.Revision = 1 },
		func(m *admission.Manifest) { m.Epoch = 1 },
		// These are not in the context.
		func(m *admission.Manifest) { m.Version = "other" }, func(m *admission.Manifest) { m.Deadline++ }, func(m *admission.Manifest) { m.Rosters = nil },
		func(m *admission.Manifest) { m.Targets = nil }, func(m *admission.Manifest) { m.Parts = nil },
	} {
		m := clone(chatManifest)
		change(&m)
		open(m, t1, plain)
	}
	for _, change := range []func(*admission.Target){
		func(t *admission.Target) { t.Principal = "c" }, func(t *admission.Target) { t.Device = "b2" }, func(t *admission.Target) { t.AccountEpoch++ },
		func(t *admission.Target) { t.Identity = "other" }, func(t *admission.Target) { t.Local = true },
	} {
		t := t1
		change(&t)
		open(chatManifest, t, plain)
	}
	context := plain[len(`{"context":`):strings.Index(plain, `,"body":`)]
	body := `{"text":"hello"}`
	replace := func(old, new string) string {
		if !strings.Contains(context, old) {
			panic(old)
		}
		return strings.Replace(context, old, new, 1)
	}
	for _, p := range []string{
		`{"context":` + context + `,"body":` + body + `}`, `{"body":` + body + `,"context":` + context + `}`, ` { "context" : ` + context + ` , "body" : ` + body + ` } `,
		`{"context":` + context + `}`, `{"body":` + body + `}`, `{}`, `{"context":` + context + `,"body":` + body + `,"body":` + body + `}`,
		`{"context":` + context + `,"context":` + context + `,"body":` + body + `}`, `{"context":` + context + `,"body":` + body + `,"extra":1}`, `{"Context":` + context + `,"body":` + body + `}`,
		`{"\u0063ontext":` + context + `,"\u0062ody":` + body + `}`, `{"context":` + context + `,"body":` + body + `}x`, `{"context":` + context + `,"body":` + body + `}{}`, `{"context":` + context + `,"body":` + body + `,}`,
		`[{"context":` + context + `,"body":` + body + `}]`, `{"context":null,"body":` + body + `}`, `{"context":{},"body":` + body + `}`, `{"context":[],"body":` + body + `}`, `{"context":1,"body":` + body + `}`,
		`{"context":` + context + `,"body":null}`, `{"context":` + context + `,"body":1}`, `{"context":` + context + `,"body":1e999}`, `{"context":` + context + `,"body":}`, `{"context":` + context + `,"body":"\ud800"}`,
		"{\"context\":" + context + ",\"body\":\"\xff<\u2028\"}", `{"context":` + context + `,"body": [ 1 , {"A" : 1, "A" : 2, "" : 3} ] }`, `{"context":` + context + `,"body":` + nested(17) + `}`,
		`{"context":` + context + `,"body":` + nested(9999) + `}`, `{"context":` + context + `,"body":` + nested(10000) + `}`,
		`{"context":` + replace(`"account_epoch":1`, `"account_epoch":1.0`) + `,"body":1}`, `{"context":` + replace(`"account_epoch":1`, `"account_epoch":1e0`) + `,"body":1}`,
		`{"context":` + replace(`"account_epoch":1`, `"account_epoch": 1 `) + `,"body":1}`, `{"context":` + replace(`"account_epoch":1`, `"account_epoch":"1"`) + `,"body":1}`,
		`{"context":` + replace(`"revision":0`, `"revision":-0`) + `,"body":1}`, `{"context":` + replace(`"revision":0`, `"revision":null`) + `,"body":1}`, `{"context":` + replace(`"revision":0,`, ``) + `,"body":1}`,
		`{"context":` + replace(`"reference":""`, `"reference":null`) + `,"body":1}`, `{"context":` + replace(`"reference":"",`, ``) + `,"body":1}`, `{"context":` + replace(`"sender":"a"`, `"sender":"\u0061"`) + `,"body":1}`,
		`{"context":` + replace(`"sender":"a"`, `"Sender":"a"`) + `,"body":1}`, `{"context":` + replace(`"sender":"a"`, `"sender":"a","sender":"a"`) + `,"body":1}`, `{"context":` + replace(`"sender":"a"`, `"sender":"a","extra":1`) + `,"body":1}`,
		`{"context":` + replace(`"sender":"a"`, `"sender":"a","target_epoch":1e999`) + `,"body":1}`, `{"context":` + replace(`"sender":"a"`, `"sender":"A"`) + `,"body":1}`, `{"context":` + replace(`"version":"`, `"version":" `) + `,"body":1}`,
		`{"context":` + replace(`"target_epoch":2`, `"target_epoch":3`) + `,"body":1}`, ``, ` `, `null`, `"x"`, `{"context":`,
		`{"context":` + context + `,"":1}`, `{"context":` + context + `,"body":1,"\ud800":2}`, "{\"context\":" + context + ",\"body\":1,\"\xff\":2}",
	} {
		open(chatManifest, t1, p)
	}
	// The longest plaintext, and one byte more.
	for _, over := range []int{0, 1} {
		head := `{"context":` + context + `,"body":"`
		open(chatManifest, t1, head+text("b", ratchet.MaxPlaintext+over-len(head)-2)+`"}`)
	}
	// Without a manifest the context is only the version.
	for _, p := range []string{`{"context":{"version":"` + admission.Version + `"},"body":0}`, `{"context":{},"body":0}`, `{"context":null,"body":0}`, seal(zero, admission.Target{}, `null`), seal(weird, t1, `[]`)} {
		open(zero, admission.Target{}, p)
		open(weird, t1, p)
	}

	// The envelope of a copy.
	for _, base := range bases {
		m := base.build()
		t := m.Targets[1]
		expected := admission.ExpectedBinding(m, t)
		env := func(version, session string, b ratchet.Binding, message string) json.RawMessage {
			raw, err := json.Marshal(b)
			if err != nil {
				panic(err)
			}
			return json.RawMessage(fmt.Sprintf(`{"version":%s,"session_id":%s,"binding":%s%s}`, strconv.Quote(version), strconv.Quote(session), raw, message))
		}
		c := admission.Copy{Principal: t.Principal, Device: t.Device, AccountEpoch: t.AccountEpoch, SessionID: "s1"}
		check := func(envelope json.RawMessage) {
			c := c
			c.Envelope = envelope
			emit("CheckEnvelope", manifest(m), cp(c))
		}
		message := `,"message":{"type":0,"body":"AAAA"}`
		check(env(ratchet.Version, "s1", expected, message))
		for _, e := range []json.RawMessage{nil, {}, json.RawMessage(`null`), json.RawMessage(`{}`), json.RawMessage(`[]`), json.RawMessage(`x`)} {
			check(e)
		}
		check(env("noxa-olm-v2", "s1", expected, message))
		check(env("", "s1", expected, message))
		check(env(ratchet.Version, "s2", expected, message))
		check(env(ratchet.Version, "", expected, message))
		for i := 0; i < 8; i++ {
			b := expected
			field := []*string{&b.Server, &b.Conversation, &b.Sender, &b.SenderDevice, &b.Recipient, &b.RecipientDevice, &b.MessageID, &b.Purpose}[i]
			*field += "x"
			check(env(ratchet.Version, "s1", b, message))
			*field = ""
			check(env(ratchet.Version, "s1", b, message))
		}
		for _, purpose := range []string{"chat", "message", "control", "media-key", "edit", "delete"} {
			b := expected
			b.Purpose = purpose
			check(env(ratchet.Version, "s1", b, message))
		}
		for _, msg := range []string{``, `,"message":null`, `,"message":1`, `,"message":12`, `,"message":""`, `,"message":{}`, `,"message": 1 `, `,"message":[1 ]`, `,"message":{"A":1}`, `,"message":1e999`, `,"message":"\ud800"`,
			`,"message":` + nested(15), `,"message":` + nested(16), `,"extra":1` + message, message + message, `,"Message":1`} {
			check(env(ratchet.Version, "s1", expected, msg))
		}
		// The longest envelope: 24 KiB, for a control as well.
		head := string(env(ratchet.Version, "s1", expected, `,"message":"`))
		head = head[:len(head)-1]
		for _, over := range []int{0, 1} {
			if base.name == "group" || over == 1 && base.name != "chat" {
				continue
			}
			check(json.RawMessage(head + text("m", admission.MaxEnvelopeBytes+over-len(head)-2) + `"}`))
		}
		// The copy says who it is for; the manifest's targets are not read.
		for _, change := range []func(*admission.Copy){
			func(c *admission.Copy) { c.Principal = "zz" }, func(c *admission.Copy) { c.Device = "zz" }, func(c *admission.Copy) { c.AccountEpoch = -5 },
			func(c *admission.Copy) { c.SessionID = "s2" }, func(c *admission.Copy) { c.ClaimID = "\x00" },
		} {
			changed := c
			changed.Envelope = env(ratchet.Version, "s1", expected, message)
			change(&changed)
			emit("CheckEnvelope", manifest(m), cp(changed))
			changed.Envelope = env(ratchet.Version, changed.SessionID, admission.ExpectedBinding(m, admission.Target{Principal: changed.Principal, Device: changed.Device}), message)
			emit("CheckEnvelope", manifest(m), cp(changed))
		}
	}
	emit("CheckEnvelope", manifest(zero), cp(admission.Copy{}))
	emit("CheckEnvelope", manifest(weird), cp(admission.Copy{Envelope: json.RawMessage(`{"version":"` + ratchet.Version + `","binding":{"conversation":"group:c\n","server":"s<>&\u2028","sender":"\"\\","sender_device":"\u0000\u007f","message_id":"\ufffd","purpose":"p"},"message":[]}`)}))

	// Controls. The first bodies are the vectors shared with the
	// JavaScript client, at their own time.
	raw, err = os.ReadFile("internal/e2ee/admission/testdata/control-vectors.json")
	if err != nil {
		panic(err)
	}
	var shared []struct {
		Body string `json:"body"`
		Now  int64  `json:"now"`
	}
	if err = json.Unmarshal(raw, &shared); err != nil {
		panic(err)
	}
	ctl := func(body string, times ...int64) {
		b := ints([]byte(body))
		emit("ParseControlBody", b)
		emit("ControlArchiveBody", b)
		for _, now := range times {
			emit("ControlDisposition", b, now)
			emit("ValidateControlSend", b, now)
		}
	}
	for _, v := range shared {
		ctl(v.Body, v.Now)
	}
	for _, b := range [][]byte{nil, {}} {
		emit("ParseControlBody", ints(b))
		emit("ControlArchiveBody", ints(b))
		emit("ControlDisposition", ints(b), 1000)
		emit("ValidateControlSend", ints(b), 1000)
	}
	fields := func(change func(map[string]string)) string {
		f := map[string]string{"kind": `"media-key"`, "scope": `{"type":"call","id":"c"}`, "epoch": `1`, "expires_at": `1100`}
		change(f)
		var out []string
		for _, name := range []string{"kind", "scope", "epoch", "expires_at", "data"} {
			if v, ok := f[name]; ok {
				out = append(out, fmt.Sprintf(`"%s":%s`, name, v))
			}
		}
		return "{" + strings.Join(out, ",") + "}"
	}
	set := func(name, value string) string {
		return fields(func(f map[string]string) {
			if value == "" {
				delete(f, name)
			} else {
				f[name] = value
			}
		})
	}
	valid := set("kind", `"media-key"`)
	// The time against an expiry of 1100: every bound, and sums that wrap.
	ctl(valid, 1099, 1100, 1101, 800, 799, 500, 499, 0, -1, math.MaxInt64, math.MaxInt64-299, math.MaxInt64-300, math.MaxInt64-599, math.MaxInt64-600, math.MaxInt64-601, math.MinInt64, math.MinInt64+600)
	ctl(set("expires_at", `9007199254740991`), maxSafe, maxSafe-1, maxSafe-300, maxSafe-301, maxSafe-600, maxSafe-601, math.MaxInt64, math.MaxInt64-600, math.MinInt64)
	ctl(set("expires_at", `1`), 0, 1, -299, -300, -599, -600, math.MinInt64)
	words := []string{`""`, `"a"`, `"` + text("k", 64) + `"`, `"` + text("k", 65) + `"`, `"abcdefghijklmnopqrstuvwxyz0123456789-_."`, `"Media"`, `"a b"`, `"a/b"`, `"é"`, `"\u0061"`, `"\u00e9"`, `"a\u0000"`, `"A"`, `"a:b"`, `"a+b"`,
		`null`, `1`, `true`, `[]`, `{}`, ``, `"a\n"`, "\"\xff\"", `"\ud800"`, `" a"`, `"-"`, `"."`, `"_"`, `"0"`}
	for _, w := range words {
		ctl(set("kind", w), 1000)
		ctl(fields(func(f map[string]string) { f["scope"] = `{"type":` + w + `,"id":"c"}` }), 1000)
	}
	for _, id := range []string{`""`, `"` + text("i", 128) + `"`, `"` + text("i", 129) + `"`, `"` + text("é", 64) + `"`, `"` + text("é", 65) + `"`, `"\u0000"`, `"\n"`, `"\u007f"`, `"\u0085"`, `"\u009f"`, `"\u00a0"`, `"\ud800"`, `"\ud83d\ude00"`,
		"\"\xff\"", "\"\xc2\x85\"", `"<>&"`, `"\u2028\u2029"`, `"\"\\\/"`, `"A b"`, `null`, `1`, `[]`, `{}`, `true`, `"\ufffd"`, `"\t"`} {
		ctl(fields(func(f map[string]string) { f["scope"] = `{"type":"call","id":` + id + `}` }), 1000)
	}
	for _, scope := range []string{``, `null`, `[]`, `{}`, `"call"`, `1`, `{"type":"call"}`, `{"id":"c"}`, `{"id":"c","type":"call"}`, `{"type":"call","id":"c","extra":1}`, `{"type":"call","type":"call","id":"c"}`, `{"type":"call","id":"c","id":"c"}`,
		`{"Type":"call","id":"c"}`, `{"type":"call","ID":"c"}`, `{"\u0074ype":"call","id":"c"}`, ` { "type" : "call" , "id" : "c" } `, `{"type":"call","id":"c",}`, `[{"type":"call","id":"c"}]`, `{"type":null,"id":null}`,
		`{"type":"call","id":"c"} `, `{"type":"call","id":"c"}{}`, `{"type":"call","id":"c"}x`} {
		ctl(set("scope", scope), 1000)
	}
	integers := []string{``, `0`, `-0`, `1`, `-1`, `2`, `9007199254740991`, `9007199254740992`, `-9007199254740991`, `9223372036854775807`, `9223372036854775808`, `-9223372036854775808`, `-9223372036854775809`, `123456789012345678901234567890`,
		`1.0`, `1e2`, `1E2`, `1e0`, `0.0`, `-0.0`, `1.5`, `"1"`, `null`, `true`, `[]`, `{}`, `01`, `+1`, ` 1 `, `1e999`, `0x1`, `--1`, `1100`, `1101`, `1600`, `1601`, `1000`, `999`}
	for _, n := range integers {
		ctl(set("epoch", n), 1000)
		ctl(set("expires_at", n), 1000, 0)
	}
	padded := func(inner int) string { return `"` + text("d", inner-2) + `"` }
	for _, data := range []string{`null`, `{}`, `[]`, `"s"`, `1`, `-0`, `true`, `1e999`, `{"key":"k"}`, `{"a":1,"a":2}`, `{"A":{"":[]}}`, `"\ud800"`, "\"\xff\"", `"<>&` + "\u2028" + `"`, ` { "k" : [ 1 , 2 ] } `, nested(100), nested(500),
		padded(admission.MaxControlData - 1), padded(admission.MaxControlData), padded(admission.MaxControlData + 1),
		`[` + text(" ", 900) + padded(admission.MaxControlData-2) + `]`, `[` + text(" ", 900) + padded(admission.MaxControlData-1) + `]`,
		`{"k":` + text("\n", 500) + padded(admission.MaxControlData-6) + `}`, `{"k":` + text("\t", 500) + padded(admission.MaxControlData-5) + `}`,
		`x`, `{"a":}`, `[1,]`, `tru`, `"\x"`, ``} {
		ctl(set("data", data), 1000)
	}
	// The whole body is at most the data bound and 1024 bytes.
	for _, over := range []int{-1, 0, 1} {
		b := set("data", `"d"`)
		ctl(b+text(" ", admission.MaxControlData+1024+over-len(b)), 1000)
		b = set("data", padded(admission.MaxControlData))
		ctl(text("\n", admission.MaxControlData+1024+over-len(b))+b, 1000)
	}
	withData := set("data", `1`)
	for _, b := range []string{``, ` `, `null`, `[]`, `{}`, `[1]`, `"x"`, `1`, valid + `x`, valid + valid, valid + ` `, "\ufeff" + valid, ` ` + valid, "\n\t" + valid + "\r\n", `[` + valid + `]`,
		strings.Replace(valid, `"kind"`, `"Kind"`, 1), strings.Replace(valid, `"kind"`, `"KIND"`, 1), strings.Replace(valid, `"kind"`, `"\u006bind"`, 1), strings.Replace(valid, `"epoch"`, `"Epoch"`, 1),
		strings.Replace(valid, `"expires_at"`, `"expiresAt"`, 1), strings.Replace(valid, `"expires_at"`, `"expires_at "`, 1), strings.Replace(valid, `"expires_at"`, `"Expires_At"`, 1),
		strings.Replace(valid, `{"kind"`, `{"kind":"x","kind"`, 1), strings.Replace(valid, `"epoch":1`, `"epoch":1,"epoch":1`, 1), strings.Replace(valid, `"expires_at":1100`, `"expires_at":1100,"expires_at":1100`, 1),
		strings.Replace(valid, `"scope"`, `"scope":{"type":"call","id":"c"},"scope"`, 1), withData, strings.Replace(withData, `"data":1`, `"data":1,"data":2`, 1), strings.Replace(withData, `"data"`, `"Data"`, 1),
		strings.Replace(valid, `}`, `,"x":1}`, 1), valid[:len(valid)-1] + `,"x":1}`, strings.Replace(valid, `"epoch":1`, `"epoch":1,"":1`, 1), strings.Replace(valid, `{"kind"`, "{\"\xff\":1,\"kind\"", 1), strings.Replace(valid, `,"epoch":1`, ``, 1),
		`{"expires_at":1100,"epoch":1,"scope":{"id":"c","type":"call"},"kind":"media-key"}`, strings.Replace(valid, `:`, ` : `, -1), strings.Replace(valid, `,`, ` , `, -1), valid[:len(valid)-1], valid[1:], strings.Replace(valid, `"media-key"`, `"media-key`, 1),
		valid[:len(valid)-1] + `,}`, valid + `}`, valid + `,`, valid + "\x00", valid + ` {}`, valid + ` null`,
		`{"kind":"media-key","scope":{"type":"channel","id":"42"},"epoch":3,"expires_at":1800000060,"data":{"key":"abc"}}`, `{"kind":"media-key","scope":{"type":"call","id":"c"},"epoch":0,"expires_at":5}`} {
		ctl(b, 1000, 1800000000)
	}
}
