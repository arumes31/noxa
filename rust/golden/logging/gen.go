//go:build ignore

// Drives internal/logging and prints what it answers, one call per line
// with tabs between the fields. rust/tools/golden.sh compares the output
// with golden.txt next to this file, and the tests of noxa-logging repeat
// every line.
//
//	new  dev  level (hex)  =>  ok  enabled levels  |  error  text (hex)
//
// The enabled levels are those of debug, info, warn, error, dpanic, panic
// and fatal that the logger writes, joined by commas.
//
//	entry    nanos  level  msg (hex)  fields  =>  caller (hex)  line (hex)
//	dev_entry  nanos  offset_secs  level  msg (hex)  fields  =>  caller (hex)  line (hex)
//
// One call of the production (JSON) or development (console) logger at a time
// of the program's clock, and the line it wrote to standard error, which this
// program replaced by a file. A field is key:type:value with a hex key; the
// types are s (string, hex), e (error with that text, hex), i (int64),
// u (uint64), b (bool) and f (float64, its bits in hex). The stack trace the
// logger adds (from error on in production, from warn on in development) is
// taken out of the line: it names files and addresses of this run.
//
//	sampler  id  dev  level
//	sample   id  nanos  level  msg (hex)  =>  written | dropped
//
// A logger of its own per id, and whether it wrote each call.
//
// Run from the repository root: go run rust/golden/logging/gen.go
package main

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"os"
	"strconv"
	"strings"
	"time"

	"go.uber.org/zap"
	"go.uber.org/zap/zapcore"

	"noxa/internal/logging"
)

// clock is the time the loggers see.
type clock struct {
	nanos int64
	loc   *time.Location
}

func (c *clock) Now() time.Time {
	loc := c.loc
	if loc == nil {
		loc = time.UTC
	}
	return time.Unix(0, c.nanos).In(loc)
}
func (c *clock) NewTicker(d time.Duration) *time.Ticker { return time.NewTicker(d) }

var (
	now    = &clock{}
	stderr *os.File
	read   int64
)

// logger makes a logger of the package that writes to the file and reads
// the time from the clock.
func logger(dev bool, level string) *zap.Logger {
	real := os.Stderr
	os.Stderr = stderr
	l, err := logging.New(dev, level)
	os.Stderr = real
	if err != nil {
		panic(err)
	}
	return l.WithOptions(zap.WithClock(now))
}

// written returns what the loggers wrote since the last call.
func written() []byte {
	raw, err := os.ReadFile(stderr.Name())
	if err != nil {
		panic(err)
	}
	fresh := raw[read:]
	read = int64(len(raw))
	return fresh
}

// write logs one entry and recovers from the panic of the level panic.
func write(l *zap.Logger, level zapcore.Level, msg string, fields ...zap.Field) {
	defer func() { _ = recover() }()
	l.Log(level, msg, fields...)
}

type field struct {
	key, kind string
	value     any
}

func (f field) zap() zap.Field {
	switch f.kind {
	case "s":
		return zap.String(f.key, f.value.(string))
	case "e":
		return zap.NamedError(f.key, errors.New(f.value.(string)))
	case "i":
		return zap.Int64(f.key, f.value.(int64))
	case "u":
		return zap.Uint64(f.key, f.value.(uint64))
	case "b":
		return zap.Bool(f.key, f.value.(bool))
	case "f":
		return zap.Float64(f.key, f.value.(float64))
	}
	panic("unknown kind " + f.kind)
}

func (f field) String() string {
	value := ""
	switch v := f.value.(type) {
	case string:
		value = hex.EncodeToString([]byte(v))
	case float64:
		value = strconv.FormatUint(math.Float64bits(v), 16)
	default:
		value = fmt.Sprint(v)
	}
	return hex.EncodeToString([]byte(f.key)) + ":" + f.kind + ":" + value
}

func entry(l *zap.Logger, nanos int64, level zapcore.Level, msg string, fields ...field) {
	now.nanos = nanos
	var zaps []zap.Field
	var specs []string
	for _, f := range fields {
		zaps = append(zaps, f.zap())
		specs = append(specs, f.String())
	}
	write(l, level, msg, zaps...)
	line := written()
	if cut := bytes.LastIndex(line, []byte(`,"stacktrace":"`)); cut >= 0 {
		line = append(line[:cut:cut], "}\n"...)
	}
	var parsed struct{ Caller string }
	if err := json.Unmarshal(line, &parsed); err != nil {
		panic(fmt.Sprintf("not a line of JSON: %q: %v", line, err))
	}
	fmt.Printf("entry\t%d\t%s\t%s\t%s\t=>\t%s\t%s\n", nanos, level, hex.EncodeToString([]byte(msg)),
		strings.Join(specs, ","), hex.EncodeToString([]byte(parsed.Caller)), hex.EncodeToString(line))
}

func devEntry(l *zap.Logger, nanos int64, offsetSecs int, loc *time.Location, level zapcore.Level, msg string, fields ...field) {
	now.nanos = nanos
	now.loc = loc
	defer func() { now.loc = time.UTC }()
	var zaps []zap.Field
	var specs []string
	for _, f := range fields {
		zaps = append(zaps, f.zap())
		specs = append(specs, f.String())
	}
	write(l, level, msg, zaps...)
	line := written()
	if cut := bytes.Index(line, []byte("\nmain.")); cut >= 0 {
		line = line[:cut+1]
	}
	parts := bytes.SplitN(line, []byte("\t"), 4)
	if len(parts) < 4 {
		panic(fmt.Sprintf("not a console line: %q", line))
	}
	caller := parts[2]
	fmt.Printf("dev_entry\t%d\t%d\t%s\t%s\t%s\t=>\t%s\t%s\n", nanos, offsetSecs, level, hex.EncodeToString([]byte(msg)),
		strings.Join(specs, ","), hex.EncodeToString(caller), hex.EncodeToString(line))
}

var samplers int

// sampled makes a logger and returns a function that logs with it and
// prints whether the call was written.
func sampled(dev bool, level string) func(nanos int64, level zapcore.Level, msg string) {
	samplers++
	id := samplers
	l := logger(dev, level)
	fmt.Printf("sampler\t%d\t%v\t%s\n", id, dev, level)
	return func(nanos int64, level zapcore.Level, msg string) {
		now.nanos = nanos
		write(l, level, msg)
		result := "dropped"
		if len(written()) > 0 {
			result = "written"
		}
		fmt.Printf("sample\t%d\t%d\t%s\t%s\t=>\t%s\n", id, nanos, level, hex.EncodeToString([]byte(msg)), result)
	}
}

// bucket is the counter of the sampler a message falls into.
func bucket(msg string) uint32 {
	hash := uint32(2166136261)
	for i := 0; i < len(msg); i++ {
		hash ^= uint32(msg[i])
		hash *= 16777619
	}
	return hash % 4096
}

func entries() {
	l := logger(false, "debug")
	const t = int64(1766750000_123456789)
	at := t
	next := func() int64 { at += 1_000_000_007; return at }
	// Levels. Fatal ends the program and is not driven.
	for _, level := range []zapcore.Level{zapcore.DebugLevel, zapcore.InfoLevel, zapcore.WarnLevel, zapcore.ErrorLevel, zapcore.DPanicLevel, zapcore.PanicLevel} {
		entry(l, next(), level, "a message at "+level.String())
		entry(l, next(), level, "with fields", field{"dataset", "s", "chat"}, field{"error", "e", "unavailable"})
	}
	// Times.
	for _, nanos := range []int64{0, 1, -1, 999_999_999, 1_000_000_000, 1_500_000_000, t, 4102444800_000000001, -9_000_000_000_000_000_001, math.MaxInt64, math.MinInt64} {
		entry(l, nanos, zapcore.InfoLevel, "time "+strconv.FormatInt(nanos, 10))
	}
	// Messages and strings.
	texts := []string{
		"", " ", "plain", "quote \" backslash \\ slash /", "line\nfeed\rreturn\ttab", "\x00\x01\x1f\x7f", "<&>", "höflich 雪 \U0001F600",
		"\u2028\u2029", "\xff", "a\xc3", "\xed\xa0\x80", "\ufffd", strings.Repeat("x", 300),
	}
	for _, text := range texts {
		entry(l, next(), zapcore.InfoLevel, text, field{text, "s", text}, field{"error", "e", text})
	}
	// Numbers and booleans.
	entry(l, next(), zapcore.InfoLevel, "integers",
		field{"zero", "i", int64(0)}, field{"min", "i", int64(math.MinInt64)}, field{"max", "i", int64(math.MaxInt64)},
		field{"uzero", "u", uint64(0)}, field{"umax", "u", uint64(math.MaxUint64)}, field{"yes", "b", true}, field{"no", "b", false})
	for _, f := range []float64{
		0, math.Copysign(0, -1), 1, -1, 1.5, 0.1, 1e-7, 1e-5, 1e20, 1e21, 1e22, 123456789.125, 1.0 / 3.0,
		math.MaxFloat64, math.SmallestNonzeroFloat64, math.NaN(), math.Inf(1), math.Inf(-1), 1766750000.1234567,
	} {
		entry(l, next(), zapcore.InfoLevel, "float", field{"f", "f", f})
	}
	// The same key twice, and many fields.
	entry(l, next(), zapcore.WarnLevel, "twice", field{"k", "s", "first"}, field{"k", "i", int64(2)}, field{"msg", "s", "not the message"}, field{"level", "s", "x"})
}

func devEntries() {
	l := logger(true, "debug")
	const t = int64(1766750000_123456789)
	at := t
	next := func() int64 { at += 1_000_000_007; return at }
	// Levels. Fatal ends the program and is not driven.
	for _, level := range []zapcore.Level{zapcore.DebugLevel, zapcore.InfoLevel, zapcore.WarnLevel, zapcore.ErrorLevel, zapcore.DPanicLevel, zapcore.PanicLevel} {
		devEntry(l, next(), 0, time.UTC, level, "a message at "+level.String())
		devEntry(l, next(), 0, time.UTC, level, "with fields", field{"dataset", "s", "chat"}, field{"error", "e", "unavailable"})
	}
	// Times in UTC and fixed timezone offsets.
	for _, nanos := range []int64{0, 1, -1, -999_999, -1_000_000, 999_999_999, 1_000_000_000, 1_500_000_000, -1_500_000_000, t, 4102444800_000000001, -9_000_000_000_000_000_001, math.MaxInt64, math.MinInt64} {
		devEntry(l, nanos, 0, time.UTC, zapcore.InfoLevel, "time "+strconv.FormatInt(nanos, 10))
	}
	for _, tz := range []struct {
		name   string
		offset int
	}{
		{"CET", 2 * 3600},
		{"EST", -5*3600 - 30*60},
		{"ZERO", 0},
	} {
		devEntry(l, t, tz.offset, time.FixedZone(tz.name, tz.offset), zapcore.InfoLevel, "tz "+tz.name)
	}
	// Messages and strings (empty, tabs, newlines, escapes, non-UTF-8).
	texts := []string{
		"", " ", "plain", "quote \" backslash \\ slash /", "line\nfeed\rreturn\ttab", "\x00\x01\x1f\x7f", "<&>", "höflich 雪 \U0001F600",
		"\u2028\u2029", "\xff", "a\xc3", "\xed\xa0\x80", "\ufffd", strings.Repeat("x", 300),
	}
	for _, text := range texts {
		devEntry(l, next(), 0, time.UTC, zapcore.InfoLevel, text, field{text, "s", text}, field{"error", "e", text})
	}
	// Numbers and booleans.
	devEntry(l, next(), 0, time.UTC, zapcore.InfoLevel, "integers",
		field{"zero", "i", int64(0)}, field{"min", "i", int64(math.MinInt64)}, field{"max", "i", int64(math.MaxInt64)},
		field{"uzero", "u", uint64(0)}, field{"umax", "u", uint64(math.MaxUint64)}, field{"yes", "b", true}, field{"no", "b", false})
	for _, f := range []float64{
		0, math.Copysign(0, -1), 1, -1, 1.5, 0.1, 1e-7, 1e-5, 1e20, 1e21, 1e22, 123456789.125, 1.0 / 3.0,
		math.MaxFloat64, math.SmallestNonzeroFloat64, math.NaN(), math.Inf(1), math.Inf(-1), 1766750000.1234567,
	} {
		devEntry(l, next(), 0, time.UTC, zapcore.InfoLevel, "float", field{"f", "f", f})
	}
	// The same key twice, and many fields.
	devEntry(l, next(), 0, time.UTC, zapcore.WarnLevel, "twice", field{"k", "s", "first"}, field{"k", "i", int64(2)}, field{"msg", "s", "not the message"}, field{"level", "s", "x"})
}

func samples() {
	const s = int64(1_000_000_000)
	t := int64(1766750000) * s
	info, warn, errorLevel, debug := zapcore.InfoLevel, zapcore.WarnLevel, zapcore.ErrorLevel, zapcore.DebugLevel

	// The first 100 of a message in a second, then every 10th.
	log := sampled(false, "info")
	for i := int64(0); i < 250; i++ {
		log(t+i, info, "same")
	}
	// Another message, another level and a level that is off count apart.
	for i := int64(0); i < 105; i++ {
		log(t+300+i, info, "other")
		log(t+300+i, warn, "same")
		log(t+300+i, debug, "same")
	}
	log(t+500, info, "same")
	// The second ends for a message one second after its first call.
	log(t+s-1, info, "same")
	log(t+s, info, "same")
	for i := int64(0); i < 102; i++ {
		log(t+s+1+i, info, "same")
	}
	// A time before the first call counts on; one far later starts anew.
	log(t-5*s, info, "same")
	log(t+10*s, info, "same")
	log(t+10*s, info, "same")

	// Two messages in one counter share it.
	log = sampled(false, "debug")
	twin := ""
	for i := 0; twin == ""; i++ {
		if candidate := "message " + strconv.Itoa(i); bucket(candidate) == bucket("message") {
			twin = candidate
		}
	}
	for i := int64(0); i < 60; i++ {
		log(t+i, errorLevel, "message")
		log(t+i, errorLevel, twin)
	}
	for i := int64(0); i < 12; i++ {
		log(t+100+i, zapcore.DPanicLevel, "")
		log(t+100+i, debug, "\xff")
	}
	// Development: nothing is dropped, and the level still counts.
	log = sampled(true, "warn")
	for i := int64(0); i < 130; i++ {
		log(t+i, warn, "same")
	}
	log(t+200, info, "same")
	// A level above error: what the port's four levels never reach.
	log = sampled(false, "panic")
	log(t, errorLevel, "same")
	log(t, zapcore.PanicLevel, "same")
}

func main() {
	file, err := os.CreateTemp("", "noxa-golden-logging")
	if err != nil {
		panic(err)
	}
	defer os.Remove(file.Name())
	stderr = file

	levels := []string{
		"debug", "info", "warn", "warning", "error", "dpanic", "panic", "fatal", "",
		"DEBUG", "Info", "WARN", "Warning", "eRRor", "DPANIC", "Panic", "FATAL",
		"invalid-level", "trace", " info", "info ", "inf", "information", "\x00", "\xff", "inf\xffo",
		"\u0130NFO", "\u0131nfo", "PAN\u0130C", "war\u212a", "ｉｎｆｏ", "a\"b\\c\n", "雪", "\u200b", "-1", "0",
	}
	all := []zapcore.Level{zapcore.DebugLevel, zapcore.InfoLevel, zapcore.WarnLevel, zapcore.ErrorLevel, zapcore.DPanicLevel, zapcore.PanicLevel, zapcore.FatalLevel}
	for _, dev := range []bool{false, true} {
		for _, level := range levels {
			logger, err := logging.New(dev, level)
			if err != nil {
				if logger != nil {
					panic("a logger with an error")
				}
				fmt.Printf("new\t%v\t%s\t=>\terror\t%s\n", dev, hex.EncodeToString([]byte(level)), hex.EncodeToString([]byte(err.Error())))
				continue
			}
			var enabled []string
			for _, l := range all {
				if logger.Core().Enabled(l) {
					enabled = append(enabled, l.String())
				}
			}
			fmt.Printf("new\t%v\t%s\t=>\tok\t%s\n", dev, hex.EncodeToString([]byte(level)), strings.Join(enabled, ","))
		}
	}
	entries()
	devEntries()
	samples()
}
