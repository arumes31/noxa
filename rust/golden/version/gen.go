//go:build ignore

// Drives internal/version and prints what it answers, one call per line
// with tabs between the fields. rust/tools/golden.sh compares the output
// with golden.txt next to this file, and the tests of noxa-version repeat
// every line. Versions are hex.
//
//	declared     =>  the release line
//	parse        v                       =>  base  build
//	prerelease   v                       =>  true|false
//	release      v                       =>  true|false
//	metadata     v                       =>  String  Short
//	compare      a  b                    =>  true|false
//	minimum      configured  server      =>  ok required | error text
//	rejection    configured  server  client  =>  text
//	recommended  configured  server      =>  ok version | error text
//
// Not driven: Current, String and Short of the package (the identity of
// this very program), Detect and NextRelease (a source tree with Git).
//
// Run from the repository root: go run rust/golden/version/gen.go
package main

import (
	"encoding/hex"
	"fmt"

	"noxa/internal/version"
)

func h(s string) string { return hex.EncodeToString([]byte(s)) }

func main() {
	versions := []string{
		"", " ", "v", "x", "1.2.3", "v1.2.3", " 1.2.3 ", "\tv1.2.3\n", "1.2.3\u00a0", "\u30001.2.3", "vv1.2.3", "V1.2.3", "v 1.2.3",
		"1.2", "1.2.3.4", "1..3", ".2.3", "01.2.3", "1.02.3", "1.2.03", "1.2.0", "0.0.0", "0.0.0-dev", "0.0.1", "9.9.9",
		"-1.2.3", "+1.2.3", "1.2.-3", "1.2.3x", "１.2.3", "1.2.3-é", "1,2,3",
		"1.2.3-alpha", "1.2.3-alpha.1", "1.2.3-alpha.beta", "1.2.3-beta", "1.2.3-beta.2", "1.2.3-beta.11", "1.2.3-rc.1",
		"1.2.3-0", "1.2.3-01", "1.2.3-0a", "1.2.3-5", "1.2.3--5", "1.2.3-x-5", "1.2.3-", "1.2.3-a..b", "1.2.3-a_b",
		"1.2.3-9223372036854775807", "1.2.3-9223372036854775808", "1.2.3-ALPHA", "1.2.3-Alpha",
		"1.2.3+87", "v0.4.0+87", "1.2.3+087", "1.2.3+build.5", "1.2.3+5.build", "1.2.3+", "1.2.3+a..b", "1.2.3+a_b",
		"1.2.3++5", "1.2.3+-5", "1.2.3+99999999999999999999", "1.2.3+-99999999999999999999", "1.2.3+5x", "1.2.3-rc.1+9",
		"1.2.3-dev+g0123456789ab", "1.2.3-dev+g0123456789ab.dirty.habcdef", "1.2.3+a+b", "1.2.3-a-b+c-d",
		"0.7.1", "0.7.1-dev", "0.7.1-dev+unknown", "0.7.2", "0.10.0", "1.0.0", "1.2.4", "1.3.0", "2.0.0", "10.0.0",
		"9223372036854775807.0.0", "9223372036854775808.0.0", "99999999999999999999.0.0", "1.2.3\x00", "none",
	}
	// Builds only parsed: an overflow before the first character that is no digit.
	builds := []string{
		"1.2.3+18446744073709551616x", "1.2.3+-18446744073709551616x", "1.2.3+18446744073709551615x",
		"1.2.3+9223372036854775808x", "1.2.3+9223372036854775807x", "1.2.3+-9223372036854775808",
		"1.2.3+-9223372036854775809", "1.2.3+18446744073709551615", "1.2.3+1844674407370955162x",
		"1.2.3+184467440737095516150", "1.2.3+-", "1.2.3++", "1.2.3+00000000000000000000000001",
	}
	fmt.Printf("declared\t=>\t%s\n", version.DeclaredRelease)
	for _, v := range versions {
		base, build := version.Parse(v)
		fmt.Printf("parse\t%s\t=>\t%s\t%d\n", h(v), h(base), build)
		fmt.Printf("prerelease\t%s\t=>\t%v\n", h(v), version.IsPrerelease(v))
		fmt.Printf("release\t%s\t=>\t%v\n", h(v), version.IsRelease(v))
		m := version.Metadata{Version: v, Build: "5", Commit: "abc", BuildDate: "2026-01-01T00:00:00Z", Dirty: true}
		fmt.Printf("metadata\t%s\t=>\t%s\t%s\n", h(v), h(m.String()), h(m.Short()))
	}
	for _, v := range builds {
		base, build := version.Parse(v)
		fmt.Printf("parse\t%s\t=>\t%s\t%d\n", h(v), h(base), build)
	}
	for _, a := range versions {
		for _, b := range versions {
			fmt.Printf("compare\t%s\t%s\t=>\t%v\n", h(a), h(b), version.Compare(a, b))
		}
	}

	servers := []string{"1.2.3", "v1.2.3+87", "1.2.3-dev+g0123456789ab", "", "x", "0.0.0", "9.9.9"}
	configured := []string{
		"0.0.0", "9.9.9", "", "none", "None", "x", "1.2.3", "v1.2.3", " 1.2.3 ", "1.2.3+87", "1.2.3-rc.1", "1.3.0", "1.2", "01.2.3",
		"v0.0.0", "0.0.0+1", "v9.9.9", "9.9.9-rc.1", "2.0.0",
	}
	clients := []string{
		"", "unknown", "x", "1.2.2", "1.2.3", "v1.2.3", "1.2.3+1", "1.2.3-rc.1", "1.2.3-dev+g0123456789ab", "1.2.4", "1.3.0-rc.1",
		"2.0.0", "9.9.9", "0.0.0", "1.2", " 1.2.3 ", "1.2.3\n",
	}
	for _, c := range configured {
		for _, s := range servers {
			minimum, err := version.NewClientMinimum(c, s)
			if err != nil {
				if minimum.Required() != "" {
					panic("a minimum with an error")
				}
				fmt.Printf("minimum\t%s\t%s\t=>\terror\t%s\n", h(c), h(s), h(err.Error()))
			} else {
				fmt.Printf("minimum\t%s\t%s\t=>\tok\t%s\n", h(c), h(s), h(minimum.Required()))
				for _, client := range clients {
					fmt.Printf("rejection\t%s\t%s\t%s\t=>\t%s\n", h(c), h(s), h(client), h(minimum.Rejection(client)))
				}
			}
			recommended, err := version.ClientRecommended(c, s)
			if err != nil {
				fmt.Printf("recommended\t%s\t%s\t=>\terror\t%s\n", h(c), h(s), h(err.Error()))
			} else {
				fmt.Printf("recommended\t%s\t%s\t=>\tok\t%s\n", h(c), h(s), h(recommended))
			}
		}
	}
	if version.ClientRecommendedNone != "none" {
		panic("ClientRecommendedNone changed")
	}
}
