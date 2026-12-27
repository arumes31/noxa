//go:build ignore

// Drives internal/speechnames and prints what it answers, one call per
// line with tabs between the fields. rust/tools/golden.sh compares the
// output with golden.txt next to this file, and the test golden of
// noxa-speechnames repeats every line.
//
//	normalize  nickname (hex)  =>  spoken name (hex)
//	id         language (hex)  name (hex)  =>  Key
//
// A service line is one step on a service; `new` starts a fresh one in an
// empty folder, with a synthesizer that this program and the test both
// have (fake, below). Names and file contents are hex.
//
//	service  new      ok | down
//	service  list     body | -            writes or removes pronunciations.json
//	service  clip     language  nickname  nil | allow | deny  =>  key | -  answer  asked | not asked | -
//	service  settle   language  nickname  =>  key | -  answer
//	service  release                      lets the names that start with Gate go on
//	service  calls    =>  what the synthesizer was asked for, sorted
//	service  enabled  =>  true | false
//	service  touch    nickname
//	service  put      path  seconds       a file that was last used so long ago
//	service  age      path  seconds       an existing file was last used so long ago
//	service  link     path  target
//	service  prune    seconds  =>  ok | the error    prune at now + seconds
//	service  files    =>  the folder, sorted; a folder ends with /, a link with @
//	service  outside  =>  the folder next to it, which prune must leave alone
//	service  fresh    path  =>  true | false         used in the last ten minutes
//
// An answer is `wav <bytes> <sha256>` or the text of the error. `settle`
// asks with a refused allowance until the answer is not "being
// synthesized", then once more and prints that answer: the first can see
// the service still on while the synthesis that turns it off ends, because
// Clip reads Enabled before it locks; the second sees the end state.
//
//	newengine  tts: yes | no  search path  voice.bin (hex) | -  =>  the error
//
// NewEngine with a tts file or none, with PATH set to a folder that has an
// ffmpeg (has), has none (none), has one that may not be run (notexec), has
// a folder of that name (dir) or with an empty PATH (empty).
//
//	engine  synth  language  text (hex)  =>  samples <count> <sha256 of their bits> | error <text>
//	engine  args   =>  the arguments the tts got on the last call (hex, one per line)
//	engine  ffargs =>  the arguments ffmpeg got on the last call
//	engine  left   =>  the files of the work folder afterwards
//	engine  broken tts | ffmpeg | work  =>  error <text>     a part that is not there
//
// An Engine with two shell scripts as its tts and ffmpeg. $D stands for the
// folder of the run, raw-*.wav for the file the engine made for the tts.
//
// Run from the repository root: go run rust/golden/speechnames/gen.go
package main

import (
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"fmt"
	"io/fs"
	"math"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"sort"
	"strings"
	"sync"
	"time"
	"unicode"

	"go.uber.org/zap"

	"noxa/internal/speechnames"
)

func check(err error) {
	if err != nil {
		fmt.Fprintln(os.Stderr, "gen:", err)
		os.Exit(1)
	}
}

func line(fields ...string) { fmt.Println(strings.Join(fields, "\t")) }

func hx(s string) string {
	if s == "" {
		return "-"
	}
	return hex.EncodeToString([]byte(s))
}

// --- Normalize and Key

var seen = map[string]bool{}

func normalize(nickname string) {
	if seen[nickname] {
		return
	}
	seen[nickname] = true
	line("normalize", hx(nickname), "=>", hx(speechnames.Normalize(nickname)))
}

// bounds prints, for every range of a table, a name with its first and
// last rune and a name with the runes next to them. A range with a stride
// has gaps: the runes after its first and before its last, which are not
// in it, and its second and second to last, which are.
func bounds(table *unicode.RangeTable) {
	each := func(lo, hi, stride rune) {
		normalize("x" + string(lo) + "y" + string(hi) + "z")
		normalize("x" + string(lo-1) + "y" + string(hi+1) + "z")
		if stride > 1 {
			normalize("x" + string(lo+1) + "y" + string(hi-1) + "z")
			normalize("x" + string(lo+stride) + "y" + string(hi-stride) + "z")
		}
	}
	for _, r := range table.R16 {
		each(rune(r.Lo), rune(r.Hi), rune(r.Stride))
	}
	for _, r := range table.R32 {
		each(rune(r.Lo), rune(r.Hi), rune(r.Stride))
	}
}

func names() {
	// The cases of TestNormalize.
	for _, name := range []string{
		"Joshi", "  Joshi#2 ", "Joshi#M1", "Jo\u200dshi\u0007", "🎮 Gamer 👍🏽", "Anna\tMaria", "Ölmützer", "🔥🔥", "#2",
		"--output-filename=/etc", strings.Repeat("a", 40), "R2D2",
	} {
		normalize(name)
	}
	// The duplicate suffix.
	for _, name := range []string{
		"", " ", "#", "a#", "a#M", "a#m1", "a#1#2", "#M12", "a #2", "a# 2", "a#2 ", "a#٢", "a\n#2", "a#M", "a#MM1", "a#M1x", "a#0000000000000000000000000000000000001",
		"#2#2", "a##2", "a#M#2", "1", "a1", "a#1 #2", "a#2\u00a0", "a#2\u200b", "#M", "M1", "a#M1#M2",
	} {
		normalize(name)
	}
	// Spaces, the cut at 32 characters and what is taken out.
	for _, name := range []string{
		" \u00a0a\u3000b\u2028 ", "a\u0085b", "a\u00a0\u00a0b", "\u1680a\u2000b\u200ac\u2029d\u202fe\u205ff", "a\u200bb", "a\u180eb", "a\ufeffb",
		strings.Repeat("a", 31) + " b", strings.Repeat("a", 30) + "  bc", strings.Repeat("ä", 40), strings.Repeat("a ", 40), strings.Repeat("🔥", 40) + "a",
		strings.Repeat("-", 32) + "a", strings.Repeat("-", 31) + "a", strings.Repeat(" ", 40) + "a", strings.Repeat("\u0301", 40) + "a", strings.Repeat("語", 33),
		"e\u0301", "a\u20ddb", "a^b`c", "^`", "a©b", "™", "a+b", "+", "$", "a$", "123", "Ⅷ", "½", "٣", "²", "a\u00adb", "a\x00b", "\x00", "a\x7fb",
		"👨\u200d👩\u200d👧", "🇩🇪", "1\ufe0f\u20e3", "a\ufe0fb", "a\U000e0100b", "a\U000e0041b", "a\ue000b", "a\U000f0000b", "a\ufffdb", "\ufffd", "a\ufffcb",
		"ſ", "K", "ǅ", "ß", "ẞ", "İ", "ı", "Σ", "ς", "ʰ", "ª", "\u0345", "_", "a_b", "-", "a-b", "'", "O'Neil", "Jean-Luc", "mr.x", "x\u20e3", "a\u3099", "ー", "々", "〆", "〇",
		"\U0001d7ce", "\U0001f100", "①", "٠", "०", "１", "\U00011066",
	} {
		normalize(name)
	}
	// Bytes that are not UTF-8.
	for _, name := range []string{
		"\xff", "a\xffb", "\xc3", "a\xc3", "\xed\xa0\x80", "a\xed\xa0\x80b", "\xf4\x90\x80\x80", "\xc0\xaf", "a\xe2\x82", "\xffJoshi#2", "Joshi#2\xff", "Jo\xffshi",
		"a#\xff2", "a#2\xff", "a\x85", "\xa0a", "\x85a\x85", "a\xff\xff\xffb", strings.Repeat("\xff", 40) + "a", strings.Repeat("a\xff", 40), "a \xff b", "\xff#2",
		"a\xf0\x9f\x94", "\xf8\x88\x80\x80\x80", "a\xc3\x28b", "\xe2\x28\xa1", "ä\xc3ö",
	} {
		normalize(name)
	}
	// The ends of every range of every script, in the order of their names.
	scripts := make([]string, 0, len(unicode.Scripts))
	for name := range unicode.Scripts {
		scripts = append(scripts, name)
	}
	sort.Strings(scripts)
	for _, name := range scripts {
		table := unicode.Scripts[name]
		each := func(lo, hi, stride rune) {
			normalize(string(lo) + string(hi))
			if stride > 1 {
				normalize(string(lo+1) + string(hi-1))
				normalize(string(lo+stride) + string(hi-stride))
			}
		}
		for _, r := range table.R16 {
			each(rune(r.Lo), rune(r.Hi), rune(r.Stride))
		}
		for _, r := range table.R32 {
			each(rune(r.Lo), rune(r.Hi), rune(r.Stride))
		}
	}
	// The ends of every range of what is taken out and of the spaces.
	for _, table := range []*unicode.RangeTable{
		unicode.Cc, unicode.Cf, unicode.Co, unicode.Cs, unicode.So, unicode.Sk, unicode.Me, unicode.Variation_Selector, unicode.White_Space, unicode.Nd,
	} {
		bounds(table)
	}

	for _, pair := range [][2]string{
		{"de", "Joshi"}, {"en", "Joshi"}, {"de", ""}, {"", ""}, {"", "de\nJoshi"}, {"de\n", "Joshi"}, {"de", "\nJoshi"}, {"de", "Jo\xffshi"}, {"\xff", "\xfe"},
		{"de", "Ölmützer"}, {"de", "Dave\nDäiv"}, {"fr", strings.Repeat("語", 32)},
	} {
		line("id", hx(pair[0]), hx(pair[1]), "=>", speechnames.Key(pair[0], pair[1]))
	}
}

// --- the service

const sampleRate = speechnames.SampleRate

// samples is what the fake synthesizer says for a text: a triangle wave,
// which needs no function of a math library, in a second of silence. The
// start of the text picks the odd cases.
func samples(text string) []float64 {
	has := func(prefix string) bool { return strings.HasPrefix(text, prefix) }
	length, from, to := sampleRate, sampleRate/10, sampleRate*6/10
	amplitude, period, offset := 0.1+0.01*float64(len(text)%40), 40+len(text)%7, 0.0
	every := 1 // a tone with gaps has a high peak for its level
	switch {
	case has("Silent"):
		return make([]float64, length)
	case has("Short"):
		to = from + 100
	case has("Long"):
		length, to = 5*sampleRate, 5*sampleRate-sampleRate/10
	case has("Loud"):
		amplitude = 1
	case has("Spiky"):
		amplitude, every = 0.5, 16
	case has("Quiet"):
		amplitude = 0.004
	case has("Dc"):
		offset = 0.25
	case has("Edge"):
		from, to = 0, length
	}
	out := make([]float64, length)
	for i := range out {
		out[i] = offset
		if i >= from && i < to && i%every == 0 {
			out[i] += amplitude * (float64(i%period-period/2) / float64(period/2))
		}
	}
	switch {
	case has("Nan"):
		out[5000] = math.NaN()
	case has("Inf"):
		out[5000] = math.Inf(1)
	case has("NegInf"):
		out[5000] = math.Inf(-1)
	}
	return out
}

// fake is the synthesizer of a service. When down, every call fails as
// the engine. Else a text that starts with Crash fails as the engine, one
// with Odd fails otherwise, and one with Gate waits for release.
type fake struct {
	down    bool
	release chan struct{}
	mu      sync.Mutex
	calls   []string
}

func (f *fake) Synthesize(ctx context.Context, language, text string) ([]float64, error) {
	f.mu.Lock()
	f.calls = append(f.calls, language+":"+hx(text))
	f.mu.Unlock()
	switch {
	case f.down:
		return nil, fmt.Errorf("%w: exec: not found", speechnames.ErrEngine)
	case strings.HasPrefix(text, "Crash"):
		return nil, fmt.Errorf("%w: exit status 134", speechnames.ErrEngine)
	case strings.HasPrefix(text, "Odd"):
		return nil, errors.New("odd name")
	case strings.HasPrefix(text, "Gate"):
		select {
		case <-f.release:
		case <-ctx.Done():
			return nil, ctx.Err()
		}
	}
	return samples(text), nil
}

type run struct {
	base, dir string
	synth     *fake
	svc       *speechnames.Service
}

func (r *run) new(mode string) {
	if r.base != "" {
		check(os.RemoveAll(r.base))
	}
	base, err := os.MkdirTemp("", "golden-speechnames-")
	check(err)
	r.base, r.dir = base, filepath.Join(base, "clips")
	check(os.Mkdir(r.dir, 0o700))
	check(os.Mkdir(filepath.Join(base, "outside"), 0o700))
	old := time.Now().Add(-400 * 24 * time.Hour)
	for _, name := range []string{"old.wav", "old.tmp"} {
		path := filepath.Join(base, "outside", name)
		check(os.WriteFile(path, []byte("x"), 0o600))
		check(os.Chtimes(path, old, old))
	}
	r.synth = &fake{down: mode == "down", release: make(chan struct{})}
	r.svc = speechnames.New(r.dir, r.synth, zap.NewNop())
	line("service", "new", mode)
}

func (r *run) list(body string) {
	path := filepath.Join(r.dir, speechnames.PronunciationsFile)
	if body == "" {
		check(os.Remove(path))
	} else {
		check(os.WriteFile(path, []byte(body), 0o600))
	}
	line("service", "list", hx(body))
}

func answer(key string, wav []byte, err error) []string {
	if key == "" {
		key = "-"
	}
	if err != nil {
		return []string{key, err.Error()}
	}
	sum := sha256.Sum256(wav)
	return []string{key, fmt.Sprintf("wav %d %s", len(wav), hex.EncodeToString(sum[:]))}
}

// clip asks once and returns the key.
func (r *run) clip(language, nickname, allowance string) string {
	asked := "-"
	var allow func() bool
	if allowance != "nil" {
		asked = "not asked"
		allow = func() bool { asked = "asked"; return allowance == "allow" }
	}
	key, wav, err := r.svc.Clip(language, nickname, allow)
	line(append(append([]string{"service", "clip", language, hx(nickname), allowance, "=>"}, answer(key, wav, err)...), asked)...)
	return key
}

func (r *run) settle(language, nickname string) {
	for deadline := time.Now().Add(60 * time.Second); ; time.Sleep(5 * time.Millisecond) {
		key, wav, err := r.svc.Clip(language, nickname, func() bool { return false })
		if !errors.Is(err, speechnames.ErrPending) {
			key, wav, err = r.svc.Clip(language, nickname, func() bool { return false })
			line(append([]string{"service", "settle", language, hx(nickname), "=>"}, answer(key, wav, err)...)...)
			return
		}
		if time.Now().After(deadline) {
			check(errors.New("a synthesis did not finish"))
		}
	}
}

// make asks for a clip and waits for it.
func (r *run) make(language, nickname string) string {
	key := r.clip(language, nickname, "nil")
	r.settle(language, nickname)
	return key
}

func (r *run) release() {
	close(r.synth.release)
	line("service", "release")
}

func (r *run) calls() {
	r.synth.mu.Lock()
	calls := slices.Clone(r.synth.calls)
	r.synth.mu.Unlock()
	sort.Strings(calls)
	line("service", "calls", "=>", strings.Join(calls, ","))
}

func (r *run) enabled() { line("service", "enabled", "=>", fmt.Sprint(r.svc.Enabled())) }

func (r *run) touch(nickname string) {
	r.svc.Touch(nickname)
	line("service", "touch", hx(nickname))
}

func (r *run) put(path string, seconds int) {
	full := filepath.Join(r.dir, filepath.FromSlash(path))
	check(os.MkdirAll(filepath.Dir(full), 0o700))
	check(os.WriteFile(full, []byte("x"), 0o600))
	at := time.Now().Add(-time.Duration(seconds) * time.Second)
	check(os.Chtimes(full, at, at))
	line("service", "put", path, fmt.Sprint(seconds))
}

func (r *run) age(path string, seconds int) {
	at := time.Now().Add(-time.Duration(seconds) * time.Second)
	check(os.Chtimes(filepath.Join(r.dir, filepath.FromSlash(path)), at, at))
	line("service", "age", path, fmt.Sprint(seconds))
}

func (r *run) link(path, target string) {
	check(os.Symlink(target, filepath.Join(r.dir, filepath.FromSlash(path))))
	line("service", "link", path, target)
}

func (r *run) prune(seconds int) {
	result := "ok"
	if err := r.svc.Prune(context.Background(), time.Now().Add(time.Duration(seconds)*time.Second)); err != nil {
		result = err.Error()
	}
	line("service", "prune", fmt.Sprint(seconds), "=>", result)
}

func listing(dir string) string {
	var found []string
	check(filepath.WalkDir(dir, func(path string, entry fs.DirEntry, err error) error {
		if err != nil || path == dir {
			return err
		}
		rel, err := filepath.Rel(dir, path)
		switch {
		case entry.IsDir():
			rel += "/"
		case entry.Type()&fs.ModeSymlink != 0:
			rel += "@"
		}
		found = append(found, filepath.ToSlash(rel))
		return err
	}))
	sort.Strings(found)
	return strings.Join(found, ",")
}

func (r *run) files() {
	line("service", "files", "=>", listing(r.dir))
	line("service", "outside", "=>", listing(filepath.Join(r.base, "outside")))
}

func (r *run) fresh(path string) {
	info, err := os.Stat(filepath.Join(r.dir, filepath.FromSlash(path)))
	check(err)
	line("service", "fresh", path, "=>", fmt.Sprint(time.Since(info.ModTime()) < 10*time.Minute))
}

const day = 24 * 3600

func service() {
	r := &run{}
	defer func() { check(os.RemoveAll(r.base)) }()

	// One synthesis for every form of a name, and no request waits for it.
	r.new("ok")
	for _, nickname := range []string{"Gate Joshi", "Gate Joshi#2", "Gate Joshi#M1", "  Gate\tJoshi ", "Gate Joshi"} {
		r.clip("de", nickname, "nil")
	}
	r.clip("de", "Gate Joshi", "deny")
	r.clip("de", "Gate Joshi", "allow")
	r.release()
	r.settle("de", "Gate Joshi#2")
	r.clip("de", "Gate Joshi", "nil")
	r.make("en", "Gate Joshi")
	r.clip("de", "🔥", "nil")
	r.clip("de", "", "nil")
	r.clip("de", "\xff", "allow")
	r.clip("fr", "Joshi", "nil")
	r.clip("", "Joshi", "nil")
	r.clip("DE", "Joshi", "nil")
	r.clip("fr", "🔥", "deny")
	r.calls()
	r.enabled()
	r.files()

	// The allowance is asked only for a new synthesis.
	r.new("ok")
	r.clip("de", "Joshi", "deny")
	r.calls()
	r.clip("de", "Joshi", "allow")
	r.settle("de", "Joshi")
	r.clip("de", "Joshi", "deny")
	r.clip("de", "Joshi#2", "allow")
	r.calls()

	// What the mastering makes of the samples, and what it refuses.
	r.new("ok")
	for _, nickname := range []string{
		"Joshi", "Mia", "Ölmützer", "Loud one", "Spiky one", "Quiet one", "Dc offset", "Edge to edge", "Silent", "Short", "Long", "Nan", "Inf", "NegInf",
		strings.Repeat("語", 40), "a", "Jo\xffshi", "--output-filename=/etc",
	} {
		r.make("de", nickname)
	}
	r.make("en", "Mia")
	r.calls()
	r.enabled()
	r.files()

	// A broken engine switches the feature off, for every name.
	r.new("down")
	r.enabled()
	r.make("de", "Joshi")
	r.enabled()
	r.clip("de", "Mia", "nil")
	r.clip("de", "🔥", "nil")
	r.calls()
	r.files()

	// One name the engine fails on does not: it still says a known word.
	r.new("ok")
	r.make("de", "Crash Joshi")
	r.enabled()
	r.make("de", "Odd Joshi")
	r.enabled()
	r.make("de", "Mia")
	r.make("de", "Silent")
	// A failed name gets a final answer without a new synthesis.
	for range 3 {
		r.clip("de", "Crash Joshi#2", "nil")
		r.clip("de", "Odd Joshi#M7", "allow")
		r.clip("de", "Silent", "nil")
	}
	r.clip("de", "Silent#2", "deny")
	r.clip("en", "Crash Joshi", "deny")
	r.calls()
	r.files()

	// Sixteen syntheses at most are waiting or running.
	r.new("ok")
	r.make("de", "Stored")
	for i := range 16 {
		r.clip("de", fmt.Sprint("Gate ", i), "allow")
	}
	r.clip("de", "Gate 16", "allow")
	r.clip("de", "Mia", "nil")
	r.clip("de", "Gate 3", "deny")
	r.clip("de", "Stored", "deny")
	r.clip("de", "🔥", "nil")
	r.release()
	for i := range 16 {
		r.settle("de", fmt.Sprint("Gate ", i))
	}
	r.make("de", "Gate 16")
	r.calls()

	// A synthesis that takes more than its 15 seconds is given up and not
	// held against the name.
	r.new("ok")
	r.clip("de", "Gate slow", "nil")
	r.settle("de", "Gate slow")
	r.calls()
	r.clip("de", "Gate slow", "nil")
	r.release()
	r.settle("de", "Gate slow")
	r.calls()
	r.files()

	// The pronunciation list.
	r.new("ok")
	r.make("en", "Dave")
	r.list(`{"de": {"dave": "Däiv", "DAVE": "Däiv"}}`)
	r.make("de", "Dave#2")
	r.clip("de", "dAVE", "nil")
	r.clip("en", "Dave", "nil")
	r.list(`{"de": {"Dave": "Dejv"}}`)
	r.make("de", "Dave")
	r.list(`{"de": {"dave": "Zwei", "Dave": "Eins"}}`)
	r.make("de", "Dave")
	r.list(`{"de": `)
	r.make("de", "Dave")
	for _, body := range []string{
		`{"de": {"Dave": "Dave"}}`, `{"de": {"Dave": "🔥"}}`, `{"de": {"Dave": ""}}`, `{"de": {"Dave": null}}`, `{"de": {"Dave": 5}}`,
		`{"de": null, "en": {"Dave": "Dayv"}}`, `null`, `[]`, `{}`, `{"de": {"Dave": "Eins"}} x`, ` {"de": {"Dave": "Eins"}} ` + "\n",
		"\xef\xbb\xbf" + `{"de": {"Dave": "Eins"}}`, `{"de": {"Dave": "Eins"}, "de": {"Dave": "Zwei"}}`, `{"de": {"Dave": "Eins", "Dave": "Zwei"}}`,
		`{"de": {"Dave#2": "Drei"}}`, `{"de": {" Dave ": "Vier#2"}}`, `{"de": {"Da ve": "Nein"}}`, `{"DE": {"Dave": "Nein"}}`, `{"de": {"Dave": "  Fünf\tSechs "}}`,
		`{"de": {"Dave": "D` + "\xff" + `iv"}}`, `{"de": {"Da` + "\xff" + `ve": "Sieben"}}`, `{"de": {"Dave": "Acht\u00e4\ud83d\udd25"}}`, `{"de": {"🔥Dave": "Neun"}}`,
		`{"de": {"dave": "Zehn"}, "en": {"DAVE": "Ten"}}`, `{"de": {"Dave": "` + strings.Repeat("Elf ", 20) + `"}}`, `{"de": {"Dave": {"a": "b"}}}`, `{"de": ["Dave"]}`,
		`{"de": {"Dave": "Eins"}, "en": 5}`, `{"de": {"DAVE": "B", "dave": "C", "Dave": "A", "dAVE": "🔥"}}`,
		// A language twice: merged or replaced. Bytes that are not UTF-8,
		// one U+FFFD each or one for a cut sequence.
		`{"de": {"Dave": "Eins"}, "de": {"Other": "Zwei"}}`, `{"de": {"Other": "Zwei"}, "de": {"Dave": "Eins"}}`, `{"de": {"Dave": "Eins"}, "de": null}`,
		`{"de": {"Dave` + "\xff" + `": "Eins", "Dave` + "\xe2\x82" + `": "Zwei"}}`, `{"de": {"Dave` + "\xe2\x82\xff" + `": "Eins", "Dave` + "\xff\xff\xff" + `": "Zwei"}}`,
	} {
		r.list(body)
		r.make("de", "Dave")
		r.make("en", "Dave")
	}
	// Case in other scripts, as strings.EqualFold has it.
	r.list(`{"de": {"STRASSE": "eins", "ÄNNA": "zwei", "ſam": "drei", "\u212aelvin": "vier", "ΣΊΣΥΦΟΣ": "fünf", "İstanbul": "sechs", "ǅemal": "sieben", "ΐ": "acht"}}`)
	for _, nickname := range []string{"Straße", "strasse", "änna", "Änna", "sam", "Sam", "SAM", "kelvin", "Kelvin", "\u212aelvin", "σίσυφος", "σίσυφοσ", "istanbul", "i\u0307stanbul", "ıstanbul", "ǆemal", "Ǆemal", "ΐ", "\u1fd3"} {
		r.make("de", nickname)
	}
	r.list("")
	r.make("de", "Dave")
	r.calls()

	// Prune and Touch.
	r.new("ok")
	old, fresh, touched := r.make("de", "Old"), r.make("de", "Fresh"), r.make("de", "Touched")
	english := r.make("en", "Touched")
	r.list(`{"de": {"Listed": "Gelistet"}}`)
	listed := r.make("de", "Listed")
	stale := 31 * day
	for _, key := range []string{old, touched, listed} {
		r.age("de/"+key+".wav", stale)
	}
	r.age("en/"+english+".wav", stale)
	r.age("de/"+fresh+".wav", 29*day)
	r.age(speechnames.PronunciationsFile, stale)
	r.put("de/clip-1.tmp", stale)
	r.put("de/clip-2.tmp", 60)
	r.put("de/notes.txt", stale)
	r.put("de/wav", stale)
	r.put("de/a.WAV", stale)
	r.put("de/b.wav.bak", stale)
	r.put("old.wav", stale)
	r.put("fr/deep/er/x.wav", stale)
	r.put("fr/deep/er/y.tmp", 30*day-60)
	r.put("fr/deep/z.wav", 30*day+60)
	r.put("fr/kept.wav", 3600)
	r.put(".tmp", stale)
	r.put("de/.wav", stale)
	r.link("escape", "../outside")
	r.link("escape.wav", "../outside")
	r.link("out.wav", "../outside/old.wav")
	r.link("gone.wav", "nowhere.wav")
	r.link("in.wav", "old.wav")
	r.link("in-fresh.wav", "fr/kept.wav")
	// Links in a folder are followed from the folder, inside the clip folder.
	r.link("de/up.wav", "../old.wav")
	r.link("de/up-fresh.wav", "../fr/kept.wav")
	r.link("de/across.wav", "../en/"+english+".wav")
	r.link("de/out.wav", "../../outside/old.wav")
	r.link("fr/deep/er/up.wav", "../../../old.wav")
	r.link("fr/deep/er/up-fresh.wav", "../../kept.wav")
	r.touch("Touched#2")
	r.touch("Listed")
	r.touch("🔥")
	r.touch("Nobody")
	r.fresh("de/" + touched + ".wav")
	r.fresh("en/" + english + ".wav")
	r.fresh("de/" + listed + ".wav")
	r.fresh("de/" + old + ".wav")
	r.files()
	r.prune(-2 * day)
	r.files()
	r.prune(0)
	r.files()
	r.clip("de", "Old", "deny")
	r.clip("de", "Fresh", "deny")
	// Reading a clip counts as using it.
	r.age("de/"+touched+".wav", stale)
	r.clip("de", "Touched", "deny")
	r.fresh("de/" + touched + ".wav")
	r.prune(0)
	r.prune(29 * day)
	r.files()
	r.prune(31 * day)
	r.files()

	// A folder that is not there.
	r.new("ok")
	check(os.RemoveAll(r.dir))
	r.prune(0)
	r.touch("Joshi")
	r.make("de", "Joshi")
	r.files()
}

// --- the engine

const ttsScript = `#!/bin/sh
here=$(dirname "$0")
for a in "$@"; do printf '%s\n' "$a"; done >"$here/args"
out=
for a in "$@"; do
  case "$a" in
    --) break ;;
    --output-filename=*) out=${a#--output-filename=} ;;
  esac
done
for a in "$@"; do text=$a; done
case "$text" in
  crash) printf 'out '; printf 'err ' >&2; exit 134 ;;
  noisy) i=0; while [ $i -lt 30 ]; do printf '0123456789'; i=$((i+1)); done; exit 1 ;;
  badwav) printf 'bad' >"$out"; exit 0 ;;
esac
printf '%s' "$text" >"$out"
`

const ffmpegScript = `#!/bin/sh
here=$(dirname "$0")
for a in "$@"; do printf '%s\n' "$a"; done >"$here/ffargs"
case "$(cat "$5")" in
  bad*) echo nope >&2; exit 3 ;;
esac
cat "$here/pcm"
`

var rawFile = regexp.MustCompile(`raw-[0-9]+\.wav`)

// pcm is what the ffmpeg script answers: seven float32 and three bytes
// too many.
var pcm = []byte{
	0, 0, 0, 0, 0, 0, 0, 0x3f, 0, 0, 0x80, 0xbf, 0x6f, 0x12, 0x83, 0x3a, 0xff, 0xff, 0x7f, 0x7f, 0, 0, 0xc0, 0x7f, 1, 0, 0, 0,
	1, 2, 3,
}

func engine() {
	dir, err := os.MkdirTemp("", "golden-speechnames-")
	check(err)
	defer func() { check(os.RemoveAll(dir)) }()
	bin, work := filepath.Join(dir, "bin"), filepath.Join(dir, "work")
	check(os.Mkdir(bin, 0o700))
	check(os.Mkdir(work, 0o700))
	check(os.WriteFile(filepath.Join(bin, "tts"), []byte(ttsScript), 0o700))
	check(os.WriteFile(filepath.Join(bin, "ffmpeg"), []byte(ffmpegScript), 0o700))
	check(os.WriteFile(filepath.Join(bin, "pcm"), pcm, 0o600))
	// With $D for the folder and raw-*.wav for the file of the call.
	plain := func(text string) string {
		return rawFile.ReplaceAllString(strings.ReplaceAll(text, dir, "$D"), "raw-*.wav")
	}
	result := func(samples []float64, err error) string {
		if err != nil {
			return "error " + plain(err.Error())
		}
		bits := make([]byte, 0, 8*len(samples))
		for _, v := range samples {
			bits = binary.LittleEndian.AppendUint64(bits, math.Float64bits(v))
		}
		sum := sha256.Sum256(bits)
		return fmt.Sprintf("samples %d %s", len(samples), hex.EncodeToString(sum[:]))
	}
	recorded := func(name string) {
		data, err := os.ReadFile(filepath.Join(bin, name))
		check(err)
		line("engine", name, "=>", hx(plain(string(data))))
	}
	e := &speechnames.Engine{TTS: filepath.Join(bin, "tts"), ModelDir: "/m", Style: filepath.Join(work, "st13-style.bin"), FFmpeg: filepath.Join(bin, "ffmpeg")}
	for _, call := range [][2]string{
		{"de", "Joshi"}, {"en", "--output-filename=/x"}, {"de", "Ölmützer & Söhne"}, {"de", "crash"}, {"de", "noisy"}, {"de", "badwav"}, {"xx", "a b"},
	} {
		line("engine", "synth", call[0], hx(call[1]), "=>", result(e.Synthesize(context.Background(), call[0], call[1])))
		recorded("args")
		if call[1] != "crash" && call[1] != "noisy" {
			recorded("ffargs")
		}
		line("engine", "left", "=>", listing(work))
	}
	for _, part := range []string{"tts", "ffmpeg", "work"} {
		broken := *e
		switch part {
		case "tts":
			broken.TTS = filepath.Join(bin, "missing")
		case "ffmpeg":
			broken.FFmpeg = filepath.Join(bin, "missing")
		case "work":
			broken.Style = filepath.Join(dir, "missing", "st13-style.bin")
		}
		line("engine", "broken", part, "=>", result(broken.Synthesize(context.Background(), "de", "Joshi")))
	}
	line("engine", "left", "=>", listing(work))

	// NewEngine.
	voice := func(dims [6]uint64, floats int, extra int) string {
		var out []byte
		for _, d := range dims {
			out = binary.LittleEndian.AppendUint64(out, d)
		}
		for i := range floats {
			out = binary.LittleEndian.AppendUint32(out, math.Float32bits(float32(i)/8))
		}
		return string(append(out, make([]byte, extra)...))
	}
	search := map[string]string{"has": bin, "none": work, "notexec": filepath.Join(dir, "notexec"), "dir": filepath.Join(dir, "dir"), "empty": ""}
	check(os.MkdirAll(filepath.Join(dir, "dir", "ffmpeg"), 0o700))
	check(os.Mkdir(filepath.Join(dir, "notexec"), 0o700))
	check(os.WriteFile(filepath.Join(dir, "notexec", "ffmpeg"), []byte(ffmpegScript), 0o600))
	ten := [6]uint64{10, 1, 2, 10, 1, 1}
	cases := []struct{ tts, search, voice string }{
		{"no", "none", ""},
		{"no", "has", voice(ten, 30, 0)},
		{"yes", "none", ""},
		{"yes", "empty", voice(ten, 30, 0)},
		{"yes", "notexec", voice(ten, 30, 0)},
		{"yes", "dir", voice(ten, 30, 0)},
		{"yes", "has", ""},
		{"yes", "has", strings.Repeat("\x01", 47)},
		{"yes", "has", string(make([]byte, 48))},
		{"yes", "has", voice([6]uint64{10, 1, 2, 10, 1, 0}, 20, 0)},
		{"yes", "has", voice([6]uint64{10, 1, 4097, 10, 1, 1}, 30, 0)},
		{"yes", "has", voice([6]uint64{10, 1, 1 << 63, 10, 1, 1}, 30, 0)},
		{"yes", "has", voice([6]uint64{10, 1, 2, 9, 1, 1}, 29, 0)},
		{"yes", "has", voice([6]uint64{10, 1, 2, 11, 1, 1}, 31, 0)},
		{"yes", "has", voice(ten, 29, 3)},
		{"yes", "has", voice([6]uint64{2, 1, 2, 2, 1, 1}, 6, 0)},
		{"yes", "has", voice([6]uint64{9, 1, 2, 9, 1, 1}, 27, 0)},
		{"yes", "has", voice([6]uint64{1, 4096, 4096, 1, 1, 1}, 0, 0)},
		{"yes", "has", voice(ten, 30, 0)},
		{"yes", "has", voice(ten, 30, 5)},
		{"yes", "has", voice([6]uint64{11, 3, 2, 11, 2, 2}, 110, 0)},
	}
	model := filepath.Join(dir, "model")
	check(os.Mkdir(model, 0o700))
	for _, c := range cases {
		tts := filepath.Join(bin, "tts")
		if c.tts == "no" {
			tts = filepath.Join(bin, "missing")
		}
		_ = os.Remove(filepath.Join(model, "voice.bin"))
		if c.voice != "" {
			check(os.WriteFile(filepath.Join(model, "voice.bin"), []byte(c.voice), 0o600))
		}
		check(os.Setenv("PATH", search[c.search]))
		_, err := speechnames.NewEngine(tts, model, filepath.Join(dir, "made"))
		if err == nil {
			check(errors.New("NewEngine took a voice that is not the pinned one"))
		}
		line("newengine", c.tts, c.search, hx(c.voice), "=>", plain(err.Error()))
	}
	if _, err := os.Stat(filepath.Join(dir, "made")); err == nil {
		check(errors.New("NewEngine made its work folder for a voice it refused"))
	}
}

func main() {
	path := os.Getenv("PATH")
	names()
	service()
	engine()
	check(os.Setenv("PATH", path))
}
