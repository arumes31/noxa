//go:build ignore

// Drives cmd/version by compiling it and running it on deterministic temp
// repositories, printing one call per line with tabs between fields.
// rust/tools/golden.sh compares the output with golden.txt next to this file,
// and noxa-cmd-version/tests/golden.rs repeats every line.
//
//	cmd  scenario  args(hex-comma)  =>  ok stdout | error stderr_line
//
// Run from the repository root: go run rust/golden/cmd-version/gen.go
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

func writeDeclarations(root, ver string) {
	writeFile(filepath.Join(root, "VERSION"), ver+"\n", 0o644)
	writeFile(filepath.Join(root, "go.mod"), "module noxa\n\ngo 1.27.5\n", 0o644)
	writeFile(filepath.Join(root, "client", "frontend", "package.json"), fmt.Sprintf("{\"name\":\"noxa\",\"version\":%q}\n", ver), 0o644)
	writeFile(filepath.Join(root, "client", "frontend", "package-lock.json"), fmt.Sprintf("{\"name\":\"noxa\",\"version\":%q,\"packages\":{\"\":{\"version\":%q}}}\n", ver, ver), 0o644)
	writeFile(filepath.Join(root, "client", "wails.json"), fmt.Sprintf("{\"info\":{\"productVersion\":%q}}\n", ver), 0o644)
	writeFile(filepath.Join(root, "client", "go.mod"), fmt.Sprintf("module noxa/client\n\nrequire (\n\tnoxa v%s\n)\n", ver), 0o644)
}

func buildScenario(baseDir, name string) (root string, start string) {
	root = filepath.Join(baseDir, name)
	must(os.MkdirAll(root, 0o755))
	start = root
	rel := version.DeclaredRelease
	switch name {
	case "repo-clean":
		writeDeclarations(root, rel)
		runGit(root, "init", "-b", "main")
		runGit(root, "add", ".")
		runGit(root, "commit", "-m", "initial")
	case "repo-nested":
		writeDeclarations(root, rel)
		runGit(root, "init", "-b", "main")
		runGit(root, "add", ".")
		runGit(root, "commit", "-m", "initial")
		nested := filepath.Join(root, "sub", "dir")
		must(os.MkdirAll(nested, 0o755))
		start = nested
	case "repo-release":
		writeDeclarations(root, rel)
		runGit(root, "init", "-b", "main")
		runGit(root, "add", ".")
		runGit(root, "commit", "-m", "initial")
		runGit(root, "tag", "-a", "v"+rel, "-m", "release")
	case "repo-dirty":
		writeDeclarations(root, rel)
		runGit(root, "init", "-b", "main")
		runGit(root, "add", ".")
		runGit(root, "commit", "-m", "initial")
		writeFile(filepath.Join(root, "extra.txt"), "dirty\n", 0o644)
	case "repo-archive":
		writeDeclarations(root, rel)
	case "repo-check-mismatch":
		writeDeclarations(root, rel)
		writeFile(filepath.Join(root, "client", "frontend", "package.json"), "{\"version\":\"0.0.1\"}\n", 0o644)
		writeFile(filepath.Join(root, "client", "wails.json"), "{\"info\":{\"productVersion\":\"0.0.2\"}}\n", 0o644)
	case "repo-check-lock-inconsistent":
		writeDeclarations(root, rel)
		writeFile(filepath.Join(root, "client", "frontend", "package-lock.json"), fmt.Sprintf("{\"version\":%q,\"packages\":{\"\":{\"version\":\"0.0.9\"}}}\n", rel), 0o644)
	case "repo-check-gomod-zero":
		writeDeclarations(root, rel)
		writeFile(filepath.Join(root, "client", "go.mod"), "module noxa/client\n", 0o644)
	case "repo-check-gomod-dup":
		writeDeclarations(root, rel)
		writeFile(filepath.Join(root, "client", "go.mod"), fmt.Sprintf("module noxa/client\nrequire noxa v%s\nrequire noxa v%s\n", rel, rel), 0o644)
	case "repo-check-json-multi":
		writeDeclarations(root, rel)
		writeFile(filepath.Join(root, "client", "frontend", "package.json"), fmt.Sprintf("{\"version\":%q}{}\n", rel), 0o644)
	case "repo-no-gomod":
		writeFile(filepath.Join(root, "VERSION"), rel+"\n", 0o644)
	default:
		panic("unknown scenario: " + name)
	}
	return root, start
}

func encodeArgs(args []string) string {
	if len(args) == 0 {
		return "-"
	}
	parts := make([]string, len(args))
	for i, a := range args {
		parts[i] = h(a)
	}
	return strings.Join(parts, ",")
}

func main() {
	tmp, err := os.MkdirTemp("", "noxa-golden-cmd-version-*")
	must(err)
	defer func() { _ = os.RemoveAll(tmp) }()

	bin := filepath.Join(tmp, "version-bin")
	build := exec.Command("go", "build", "-o", bin, "./cmd/version")
	if out, err := build.CombinedOutput(); err != nil {
		panic(fmt.Sprintf("go build ./cmd/version: %v\n%s", err, out))
	}

	type testCase struct {
		scenario string
		args     []string
	}
	cases := []testCase{
		{"repo-clean", []string{"-format", "version"}},
		{"repo-clean", []string{"-format", "base"}},
		{"repo-clean", []string{"-format", "next-release"}},
		{"repo-clean", []string{"-format", "json"}},
		{"repo-clean", []string{"-format", "ldflags"}},
		{"repo-clean", []string{"-format", "github"}},
		{"repo-clean", []string{"-format", "docker"}},
		{"repo-clean", []string{"-check", "-format", "version"}},
		{"repo-nested", []string{"-format", "version"}},
		{"repo-release", []string{"-format", "version"}},
		{"repo-release", []string{"-format", "base"}},
		{"repo-release", []string{"-format", "next-release"}},
		{"repo-release", []string{"-format", "json"}},
		{"repo-release", []string{"-format", "github"}},
		{"repo-release", []string{"-format", "docker"}},
		{"repo-dirty", []string{"-format", "version"}},
		{"repo-dirty", []string{"-format", "json"}},
		{"repo-dirty", []string{"-format", "ldflags"}},
		{"repo-dirty", []string{"-format", "github"}},
		{"repo-archive", []string{"-format", "version"}},
		{"repo-archive", []string{"-format", "json"}},
		{"repo-archive", []string{"-format", "base"}},
		{"repo-archive", []string{"-check"}},
		{"repo-check-mismatch", []string{"-check"}},
		{"repo-check-lock-inconsistent", []string{"-check"}},
		{"repo-check-gomod-zero", []string{"-check"}},
		{"repo-check-gomod-dup", []string{"-check"}},
		{"repo-check-json-multi", []string{"-check"}},
		{"repo-clean", []string{"-format", "bogus"}},
		{"repo-clean", []string{"extra-arg"}},
		{"repo-no-gomod", []string{"-format", "version"}},
	}

	built := map[string][2]string{}
	for _, tc := range cases {
		paths, ok := built[tc.scenario]
		if !ok {
			r, s := buildScenario(tmp, tc.scenario)
			paths = [2]string{r, s}
			built[tc.scenario] = paths
		}
		root, start := paths[0], paths[1]
		fullArgs := append([]string{"-root", start}, tc.args...)
		cmd := exec.Command(bin, fullArgs...)
		var stdout, stderr strings.Builder
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		err := cmd.Run()
		if err == nil {
			fmt.Printf("cmd\t%s\t%s\t=>\tok\t%s\n", h(tc.scenario), encodeArgs(tc.args), h(stdout.String()))
		} else {
			errText := strings.ReplaceAll(stderr.String(), root, "<root>")
			fmt.Printf("cmd\t%s\t%s\t=>\terror\t%s\n", h(tc.scenario), encodeArgs(tc.args), h(errText))
		}
	}
}
