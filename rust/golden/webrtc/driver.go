//go:build ignore

package main

import (
	"fmt"

	"noxa/internal/webrtc"
)

func main() {
	for _, line := range webrtc.GoldenRun() {
		fmt.Println(line)
	}
}
