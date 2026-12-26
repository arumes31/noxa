//go:build ignore

// Drives internal/defaultavatars and prints what it answers, one line per
// picture and per call, with tabs between the fields. rust/tools/golden.sh
// compares the output with golden.txt next to this file, and the tests of
// noxa-defaultavatars repeat every line.
//
//	picture  number  SHA-256  bytes
//	get      id (hex)  =>  number SHA-256 | error text
//
// The package does not export its pictures, so the picture lines read the
// folder it embeds; every answer of Get must be one of them.
//
// Run from the repository root: go run rust/golden/defaultavatars/gen.go
package main

import (
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"os"
	"strconv"

	"noxa/internal/defaultavatars"
)

func main() {
	entries, err := os.ReadDir("internal/defaultavatars/portraits")
	if err != nil {
		panic(err)
	}
	if len(entries) != defaultavatars.Count {
		panic("the folder does not hold Count pictures")
	}
	numbers := map[[32]byte]string{}
	for n := 1; n <= defaultavatars.Count; n++ {
		number := fmt.Sprintf("%03d", n)
		raw, err := os.ReadFile("internal/defaultavatars/portraits/" + number + ".webp")
		if err != nil {
			panic(err)
		}
		sum := sha256.Sum256(raw)
		numbers[sum] = number
		fmt.Printf("picture\t%s\t%x\t%d\n", number, sum, len(raw))
	}

	seen := map[string]bool{}
	get := func(id string) {
		raw, err := defaultavatars.Get(id)
		if err != nil {
			fmt.Printf("get\t%s\t=>\terror\t%v\n", hex.EncodeToString([]byte(id)), err)
			return
		}
		sum := sha256.Sum256(raw)
		number, ok := numbers[sum]
		if !ok {
			panic("Get answers a picture that is not in the folder")
		}
		seen[number] = true
		fmt.Printf("get\t%s\t=>\t%s\t%x\n", hex.EncodeToString([]byte(id)), number, sum)
	}
	// The ids of the package's test, and one that is not UTF-8.
	for _, id := range []string{"user-uid", "", "../outside", "a/b", "identity-with-unicode-雪", "\xff\xfe", "\x00", " "} {
		get(id)
	}
	// Ids until every picture was answered once.
	for i := 0; len(seen) < defaultavatars.Count; i++ {
		get("account-" + strconv.Itoa(i))
	}
}
