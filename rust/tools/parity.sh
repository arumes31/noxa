#!/usr/bin/env bash
# Checks every rust-anything verification crate (rust/*-rs) against the Go
# original: record Go again, build the Rust port, compare, then gate.
# Needs Go, the pinned Rust toolchain and rust-anything 6.4.0 on PATH.
set -euo pipefail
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
  rust-anything record "$crate" --count 0 --inputs "$crate/.inputs.jsonl"
  rm "$crate/.inputs.jsonl"
  # The committed recording must be what the current Go code answers.
  git diff --exit-code -- "$crate/cases.jsonl"
  rust-anything build "$crate"
  rust-anything diff "$crate"
  # The verdict is read from the checks gate prints, not from its exit code.
  report="$(rust-anything gate "$crate" | tee /dev/stderr)" || true
  fails="$(grep -E '^FAIL ' <<<"$report" | awk '{print $2}' | sort -u | tr '\n' ' ')"
  if grep -q '^Gate passed' <<<"$report"; then
    continue
  fi
  # A unit that rust/MAP.md lists as waiting for the size decision may fail
  # that one check and no other.
  if [[ "$fails" == "size " ]] && grep -q "^| \`$(basename "$crate")\` .*gate open: size" rust/MAP.md; then
    echo "::warning::$crate: only the size check fails, see rust/MAP.md"
  else
    echo "::error::$crate: gate failed: ${fails:-no check named}"
    failed=1
  fi
done
exit "$failed"
