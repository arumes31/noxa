#!/usr/bin/env bash
# Checks every rust-anything verification crate (rust/*-rs) against the Go
# original: record Go again, build the Rust port, compare, then gate.
# Needs Go, the pinned Rust toolchain and rust-anything 6.4.0 on PATH.
set -euo pipefail
export LC_ALL=C # the same input file order everywhere
cd "$(dirname "$0")/../.."

# Tables generated from Go must be what the Go release in go.mod produces.
go run rust/crates/noxa-gocompat-strconv/gen/isprint.go | diff -q - rust/crates/noxa-gocompat-strconv/src/isprint_table.rs

failed=0
checked=0
trap 'rm -f rust/*-rs/.inputs.jsonl' EXIT
for crate in rust/*-rs; do
  [[ -d "$crate" ]] || continue
  echo "== $crate"
  checked=$((checked + 1))
  # The hand-picked inputs must be what their generator prints.
  if [[ -f "$crate/inputs/gen.go" ]]; then
    go run "$crate/inputs/gen.go" | diff -q - "$crate/inputs/own.jsonl"
  fi
  git ls-files --error-unmatch "$crate/cases.jsonl" > /dev/null
  # inputs/own.jsonl is hand-picked; inputs/generated.jsonl is a snapshot of
  # the inputs rust-anything generated that Go accepted. Generating them again
  # on every run is not reliable: on a loaded machine the recorder loses some.
  cat "$crate"/inputs/*.jsonl > "$crate/.inputs.jsonl"
  rc=0
  rust-anything record "$crate" --count 0 --inputs "$crate/.inputs.jsonl" || rc=$?
  rm "$crate/.inputs.jsonl"
  [[ $rc -eq 0 ]]
  # The committed recording must be what the current Go code answers.
  git diff --exit-code -- "$crate/cases.jsonl"
  rust-anything build "$crate"
  rust-anything diff "$crate"
  # Passing needs exit 0, no FAIL line and the words "Gate passed".
  rc=0
  report="$(NO_COLOR=1 rust-anything gate "$crate" 2>&1)" || rc=$?
  printf '%s\n' "$report" >&2
  fails="$(awk '/^FAIL / {print $2}' <<<"$report" | sort -u | tr '\n' ' ')"
  if [[ $rc -eq 0 && -z "$fails" ]] && grep -q '^Gate passed' <<<"$report"; then
    continue
  fi
  echo "::error::$crate: gate failed: ${fails:-no check named}"
  failed=1
done
[[ $checked -gt 0 ]] || { echo "::error::no rust/*-rs crate found"; exit 1; }
exit "$failed"
