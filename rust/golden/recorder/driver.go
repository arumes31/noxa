//go:build ignore

package main

import (
	"flag"
	"fmt"
	"os"

	"noxa/internal/recorder"
)

func main() {
	verifyDir := flag.String("verify", "", "directory with Rust-generated artifacts")
	flag.Parse()
	if *verifyDir != "" {
		if err := recorder.GoldenVerify(*verifyDir); err != nil {
			fmt.Fprintf(os.Stderr, "verify failed: %v\n", err)
			os.Exit(1)
		}
		return
	}
	for _, line := range recorder.GoldenRun() {
		fmt.Println(line)
	}
}
