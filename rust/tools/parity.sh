#!/usr/bin/env bash
# Checks every rust-anything verification crate (rust/*-rs) against the Go
# original: record Go again, build the Rust port, compare, then gate.
# Needs Go, the pinned Rust toolchain and rust-anything 6.4.0 on PATH.
set -euo pipefail
export LC_ALL=C # the same input file order everywhere
cd "$(dirname "$0")/../.."

# Tables generated from Go must be what the Go release in go.mod produces.
go run rust/crates/noxa-gocompat/gen/isprint.go > rust/crates/noxa-gocompat/src/isprint_table.rs
git diff --exit-code -- rust/crates/noxa-gocompat/src/isprint_table.rs

failed=0
for crate in rust/*-rs; do
  echo "== $crate"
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
  report="$(rust-anything gate "$crate" 2>&1 | tee /dev/stderr)" || rc=$?
  fails="$(awk '/^FAIL / {print $2}' <<<"$report" | sort -u | tr '\n' ' ')"
  if [[ $rc -eq 0 && -z "$fails" ]] && grep -q '^Gate passed' <<<"$report"; then
    continue
  fi
  # A unit that rust/MAP.md lists as waiting for the size decision may fail
  # that one check and no other, and gate must have run to its end.
  if [[ "$fails" == "size " ]] && grep -q '^Gate failed' <<<"$report" && grep -q "^| \`$(basename "$crate")\` .*gate open: size" rust/MAP.md; then
    echo "::warning::$crate: only the size check fails, see rust/MAP.md"
  else
    echo "::error::$crate: gate failed: ${fails:-no check named}"
    failed=1
  fi
done
exit "$failed"
