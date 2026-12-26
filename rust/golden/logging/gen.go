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
// Run from the repository root: go run rust/golden/logging/gen.go
package main

import (
	"encoding/hex"
	"fmt"
	"strings"

	"go.uber.org/zap/zapcore"

	"noxa/internal/logging"
)

func main() {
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
}
