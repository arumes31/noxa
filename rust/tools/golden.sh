#!/usr/bin/env bash
# The check of lane C (rust/BRIDGE.md, "How lane C is checked").
#
# For every folder rust/golden/<unit>/:
#   1. gen.go, a Go program that drives the original package, is run and its
#      output must be golden.txt as committed (a stale file fails).
#   2. The test `golden` of the crate noxa-<unit> is run. It must print how
#      many lines of golden.txt it repeated, and that must be all of them
#      and the number in rust/MAP.md.
#   3. If gen.go has a -verify flag, it is run again on the folder the test
#      wrote to (NOXA_GOLDEN_OUT): what Rust made, read back by Go.
#   4. Each line of copies.txt, if there is one, names a folder of the Go
#      package and its copy in the crate. They must hold the same files.
#
# A lane C unit that rust/MAP.md calls `golden (<n> lines)` must have a
# folder, and a folder must have such a row. Run from anywhere; needs go
# and cargo.
set -euo pipefail
cd "$(dirname "$0")/../.."

failed=0
fail() {
  echo "::error::golden: $*"
  failed=1
}

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# name <tab> state, for the lane C rows of the map. The name of
# `internal/a/b/` is a-b, the one of `cmd/a/` is cmd-a.
rows="$(sed -n 's/^| [0-9]* | `\([^`]*\)\/` | [0-9]* | C | \(.*\) |$/\1\t\2/p' rust/MAP.md |
  sed 's/^internal\///' | awk -F'\t' -v OFS='\t' '{ gsub("/", "-", $1); print }')"
[[ -n "$rows" ]] || fail "rust/MAP.md has no lane C rows"

while IFS=$'\t' read -r name state; do
  case "$state" in
    todo* | skip*) ;;
    golden\ \(*\ lines\))
      [[ -d "rust/golden/$name" ]] || fail "$name: rust/MAP.md says '$state' and there is no rust/golden/$name/"
      ;;
    *) fail "$name: lane C has the states todo, skip and golden (<n> lines), not '$state'" ;;
  esac
done <<<"$rows"

checked=0
for dir in rust/golden/*/; do
  [[ -d "$dir" ]] || continue
  dir="${dir%/}"
  name="${dir##*/}"
  checked=$((checked + 1))
  echo "== $name"

  state="$(awk -F'\t' -v u="$name" '$1 == u { print $2 }' <<<"$rows")"
  if [[ ! "$state" =~ ^golden\ \(([0-9]+)\ lines\)$ ]]; then
    fail "$name: has a golden folder and rust/MAP.md does not say 'golden (<n> lines)' for it"
    continue
  fi
  mapped="${BASH_REMATCH[1]}"

  if [[ ! -f "$dir/gen.go" || ! -f "$dir/golden.txt" ]]; then
    fail "$name: $dir needs gen.go and golden.txt"
    continue
  fi
  if ! go run "$dir/gen.go" >"$work/golden.txt"; then
    fail "$name: go run $dir/gen.go failed"
    continue
  fi
  if ! diff -u "$dir/golden.txt" "$work/golden.txt" >"$work/diff"; then
    head -n 20 "$work/diff"
    fail "$name: $dir/golden.txt is stale: Go prints something else (go run $dir/gen.go > $dir/golden.txt)"
    continue
  fi
  lines="$(wc -l <"$dir/golden.txt")"
  lines="${lines// /}"
  [[ "$lines" -gt 0 ]] || fail "$name: $dir/golden.txt is empty"
  [[ "$lines" == "$mapped" ]] || fail "$name: rust/MAP.md says $mapped lines, $dir/golden.txt has $lines"

  crate="rust/crates/noxa-$name"
  if [[ ! -f "$crate/tests/golden.rs" ]]; then
    fail "$name: no Rust test reads the golden file ($crate/tests/golden.rs is missing)"
    continue
  fi
  rm -rf "$work/out" && mkdir "$work/out"
  if ! (cd rust && NOXA_GOLDEN_OUT="$work/out" cargo test --locked -p "noxa-$name" --test golden -- --nocapture) >"$work/test" 2>&1; then
    tail -n 30 "$work/test"
    fail "$name: the test golden of noxa-$name fails"
    continue
  fi
  read_lines="$(sed -n "s/^golden $name: \([0-9]*\) lines\$/\1/p" "$work/test")"
  if [[ "$read_lines" != "$lines" ]]; then
    fail "$name: $dir/golden.txt has $lines lines and the test repeated '${read_lines:-none}'"
    continue
  fi

  if grep -q 'flag\.String("verify"' "$dir/gen.go"; then
    if ! go run "$dir/gen.go" -verify "$work/out"; then
      fail "$name: Go does not take what the port made"
      continue
    fi
    echo "Go read back what the port made."
  fi

  if [[ -f "$dir/copies.txt" ]]; then
    while read -r original copy; do
      [[ -n "$original" ]] || continue
      if ! diff -r "$original" "$copy" >"$work/diff" 2>&1; then
        head -n 20 "$work/diff"
        fail "$name: $copy is not a copy of $original"
      fi
    done <"$dir/copies.txt"
  fi
  echo "golden: $lines lines repeated."
done
[[ $checked -gt 0 ]] || fail "no rust/golden/<unit>/ folder found"
exit "$failed"
