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
//	detect       scenario                =>  ok version commit build_date dirty | error text
//	next_release scenario                =>  ok version | error text
//
// Not driven: Current, String and Short of the package (the identity of
// this very program, which carries Go's runtime/debug.BuildInfo).
//
// Run from the repository root: go run rust/golden/version/gen.go
package main

import (
	"encoding/hex"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"

	"noxa/internal/version"
)

func h(s string) string { return hex.EncodeToString([]byte(s)) }

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func writeFile(path, content string, mode os.FileMode) {
	must(os.MkdirAll(filepath.Dir(path), 0o755))
	must(os.WriteFile(path, []byte(content), mode))
	must(os.Chmod(path, mode))
}

func runGit(root string, args ...string) {
	cmd := exec.Command("git", append([]string{"-C", root}, args...)...)
	env := []string{
		"PATH=" + os.Getenv("PATH"),
		"HOME=" + root,
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=" + os.DevNull,
		"GIT_OPTIONAL_LOCKS=0",
		"GIT_AUTHOR_NAME=Version Test",
		"GIT_AUTHOR_EMAIL=version-test@example.invalid",
		"GIT_COMMITTER_NAME=Version Test",
		"GIT_COMMITTER_EMAIL=version-test@example.invalid",
		"GIT_AUTHOR_DATE=2026-01-02T03:04:05+02:00",
		"GIT_COMMITTER_DATE=2026-01-02T03:04:05+02:00",
	}
	if runtime.GOOS == "windows" {
		for _, key := range []string{"SYSTEMROOT", "WINDIR", "TEMP", "TMP"} {
			if val := os.Getenv(key); val != "" {
				env = append(env, key+"="+val)
			}
		}
	}
	cmd.Env = env
	if out, err := cmd.CombinedOutput(); err != nil {
		panic(fmt.Sprintf("git %s: %v\n%s", strings.Join(args, " "), err, out))
	}
}

func initGitRepo(root, ver string) {
	writeFile(filepath.Join(root, "VERSION"), ver+"\n", 0o644)
	writeFile(filepath.Join(root, "main.go"), "package main\n", 0o644)
	writeFile(filepath.Join(root, ".gitignore"), "ignored/\n", 0o644)
	runGit(root, "init", "-b", "main")
	runGit(root, "add", ".")
	runGit(root, "commit", "-m", "initial")
}

func buildDetectScenario(baseDir, name string) string {
	root := filepath.Join(baseDir, name)
	must(os.MkdirAll(root, 0o755))
	switch name {
	case "archive-basic":
		writeFile(filepath.Join(root, "VERSION"), "0.4.0\n", 0o644)
		writeFile(filepath.Join(root, "main.go"), "package main\n", 0o644)
	case "archive-excluded":
		writeFile(filepath.Join(root, "VERSION"), "0.4.0\n", 0o644)
		writeFile(filepath.Join(root, "main.go"), "package main\n", 0o644)
		writeFile(filepath.Join(root, "dist", "generated.js"), "ignored", 0o644)
		writeFile(filepath.Join(root, "bin", "a"), "ignored", 0o644)
		writeFile(filepath.Join(root, "data", "b"), "ignored", 0o644)
		writeFile(filepath.Join(root, "node_modules", "c"), "ignored", 0o644)
		writeFile(filepath.Join(root, ".cache", "d"), "ignored", 0o644)
		writeFile(filepath.Join(root, "client", "build", "bin", "e"), "ignored", 0o644)
		writeFile(filepath.Join(root, "client", "frontend", "dist", "f"), "ignored", 0o644)
		writeFile(filepath.Join(root, ".test-results-full-1", "x"), "ignored", 0o644)
		writeFile(filepath.Join(root, "app.exe"), "ignored", 0o644)
		writeFile(filepath.Join(root, "foo.test"), "ignored", 0o644)
		writeFile(filepath.Join(root, ".env"), "SECRET=1", 0o644)
	case "archive-tracked-build":
		writeFile(filepath.Join(root, "VERSION"), "0.4.0\n", 0o644)
		writeFile(filepath.Join(root, "main.go"), "package main\n", 0o644)
		writeFile(filepath.Join(root, "client", "build", "info.json"), "first", 0o644)
	case "archive-exec-and-symlink":
		writeFile(filepath.Join(root, "VERSION"), "0.4.0\n", 0o644)
		writeFile(filepath.Join(root, "run.sh"), "#!/bin/sh\n", 0o755)
		must(os.Symlink("VERSION", filepath.Join(root, "link")))
	case "archive-bad-v":
		writeFile(filepath.Join(root, "VERSION"), "v1.2.3\n", 0o644)
	case "archive-bad-prerelease":
		writeFile(filepath.Join(root, "VERSION"), "1.2.3-rc.1\n", 0o644)
	case "archive-bad-incomplete":
		writeFile(filepath.Join(root, "VERSION"), "1.2\n", 0o644)
	case "archive-bad-leading-zero":
		writeFile(filepath.Join(root, "VERSION"), "01.2.3\n", 0o644)
	case "git-clean":
		initGitRepo(root, "0.4.0")
	case "git-nested-archive":
		initGitRepo(root, "0.4.0")
		nested := filepath.Join(root, "ignored", "source-archive")
		writeFile(filepath.Join(nested, "VERSION"), "0.4.0\n", 0o644)
		writeFile(filepath.Join(nested, "go.mod"), "module archive\n", 0o644)
		writeFile(filepath.Join(nested, "main.go"), "package main\n", 0o644)
		return nested
	case "git-ignored-file":
		initGitRepo(root, "0.4.0")
		writeFile(filepath.Join(root, "ignored", "output.bin"), "ignored", 0o644)
	case "git-dirty-modified":
		initGitRepo(root, "0.4.0")
		writeFile(filepath.Join(root, "main.go"), "package changed\n", 0o644)
	case "git-dirty-staged":
		initGitRepo(root, "0.4.0")
		writeFile(filepath.Join(root, "main.go"), "package changed\n", 0o644)
		runGit(root, "add", "main.go")
	case "git-dirty-untracked":
		initGitRepo(root, "0.4.0")
		writeFile(filepath.Join(root, "main.go"), "package changed\n", 0o644)
		writeFile(filepath.Join(root, "new.go"), "package main\n", 0o644)
	case "git-dirty-deleted":
		initGitRepo(root, "0.4.0")
		must(os.Remove(filepath.Join(root, "main.go")))
	case "git-tag-main-9":
		initGitRepo(root, "0.4.0")
		runGit(root, "tag", "v0.4.0-main.9")
	case "git-tag-main-10":
		initGitRepo(root, "0.4.0")
		runGit(root, "tag", "v0.4.0-main.9")
		runGit(root, "tag", "v0.4.0-main.10")
	case "git-tag-release":
		initGitRepo(root, "0.4.0")
		runGit(root, "tag", "v0.4.0-main.9")
		runGit(root, "tag", "v0.4.0-main.10")
		runGit(root, "tag", "-a", "v0.4.0", "-m", "release")
	case "git-tag-release-dirty":
		initGitRepo(root, "0.4.0")
		runGit(root, "tag", "-a", "v0.4.0", "-m", "release")
		writeFile(filepath.Join(root, "main.go"), "package changed\n", 0o644)
	case "git-tag-ambiguous":
		initGitRepo(root, "0.4.0")
		runGit(root, "tag", "v0.4.0")
		runGit(root, "tag", "v0.4.0-rc.1")
	case "git-tag-below-baseline":
		initGitRepo(root, "0.4.3")
		runGit(root, "tag", "v0.4.2")
	case "git-tag-outside-minor":
		initGitRepo(root, "0.4.0")
		runGit(root, "tag", "v0.5.0")
	case "git-tag-invalid":
		initGitRepo(root, "0.4.0")
		runGit(root, "tag", "vnot-semver")
	case "git-tag-patch-above":
		initGitRepo(root, "0.4.3")
		runGit(root, "tag", "v0.4.4")
	case "git-tag-non-v":
		initGitRepo(root, "0.4.0")
		runGit(root, "tag", "release-notes")
	default:
		panic("unknown detect scenario: " + name)
	}
	return root
}

func buildNextReleaseScenario(baseDir, name string) string {
	root := filepath.Join(baseDir, name)
	must(os.MkdirAll(root, 0o755))
	switch name {
	case "next-initial":
		initGitRepo(root, "0.4.3")
	case "next-existing-lower":
		initGitRepo(root, "0.4.3")
		runGit(root, "tag", "v0.4.1")
		runGit(root, "tag", "v0.4.2")
		runGit(root, "tag", "v0.4.0-main.102")
	case "next-patch":
		initGitRepo(root, "0.4.3")
		runGit(root, "tag", "v0.4.3")
	case "next-numeric":
		initGitRepo(root, "0.4.3")
		runGit(root, "tag", "v0.4.10")
		runGit(root, "tag", "v0.4.9")
		runGit(root, "tag", "v0.4.2")
	case "next-ignore-previews":
		initGitRepo(root, "0.4.3")
		runGit(root, "tag", "v0.4.99-rc.1")
		runGit(root, "tag", "v0.4.3-main.200")
		runGit(root, "tag", "unrelated")
		runGit(root, "tag", "vbad")
	case "next-new-minor":
		initGitRepo(root, "0.5.0")
		runGit(root, "tag", "v0.4.20")
	case "next-newer-line":
		initGitRepo(root, "0.4.3")
		runGit(root, "tag", "v0.5.0")
	case "next-bad-version":
		initGitRepo(root, "0.4.3")
		writeFile(filepath.Join(root, "VERSION"), "v0.4.3\n", 0o644)
	default:
		panic("unknown next_release scenario: " + name)
	}
	return root
}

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

	tmp, err := os.MkdirTemp("", "noxa-golden-version-*")
	must(err)
	defer func() { _ = os.RemoveAll(tmp) }()

	detectScenarios := []string{
		"archive-basic",
		"archive-excluded",
		"archive-tracked-build",
		"archive-exec-and-symlink",
		"archive-bad-v",
		"archive-bad-prerelease",
		"archive-bad-incomplete",
		"archive-bad-leading-zero",
		"git-clean",
		"git-nested-archive",
		"git-ignored-file",
		"git-dirty-modified",
		"git-dirty-staged",
		"git-dirty-untracked",
		"git-dirty-deleted",
		"git-tag-main-9",
		"git-tag-main-10",
		"git-tag-release",
		"git-tag-release-dirty",
		"git-tag-ambiguous",
		"git-tag-below-baseline",
		"git-tag-outside-minor",
		"git-tag-invalid",
		"git-tag-patch-above",
		"git-tag-non-v",
	}
	for _, name := range detectScenarios {
		dir := buildDetectScenario(tmp, name)
		meta, err := version.Detect(dir)
		if err != nil {
			fmt.Printf("detect\t%s\t=>\terror\t%s\n", h(name), h(err.Error()))
		} else {
			fmt.Printf("detect\t%s\t=>\tok\t%s\t%s\t%s\t%v\n", h(name), h(meta.Version), h(meta.Commit), h(meta.BuildDate), meta.Dirty)
		}
	}

	nextScenarios := []string{
		"next-initial",
		"next-existing-lower",
		"next-patch",
		"next-numeric",
		"next-ignore-previews",
		"next-new-minor",
		"next-newer-line",
		"next-bad-version",
	}
	for _, name := range nextScenarios {
		dir := buildNextReleaseScenario(tmp, name)
		next, err := version.NextRelease(dir)
		if err != nil {
			fmt.Printf("next_release\t%s\t=>\terror\t%s\n", h(name), h(err.Error()))
		} else {
			fmt.Printf("next_release\t%s\t=>\tok\t%s\n", h(name), h(next))
		}
	}
}
