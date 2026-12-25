#!/usr/bin/env bash
# Checks every rust-anything verification crate (rust/*-rs) against the Go
# original: record Go again, build the Rust port, compare, then gate.
# Needs Go, the pinned Rust toolchain and rust-anything 6.4.0 on PATH.
set -euo pipefail
cd "$(dirname "$0")/../.."

failed=0
for crate in rust/*-rs; do
  echo "== $crate"
  rust-anything record "$crate" --inputs "$crate/inputs/inputs.jsonl"
  # The committed recording must be what the current Go code answers.
  git diff --exit-code -- "$crate/cases.jsonl"
  rust-anything build "$crate"
  rust-anything diff "$crate"
  # gate prints "Gate failed." and still exits 0, so read its verdict.
  if ! rust-anything gate "$crate" | tee /dev/stderr | grep -q '^Gate passed'; then
    # Units listed in rust/MAP.md as waiting for a decision may fail the gate.
    if grep -q "^| \`$(basename "$crate")\` .*gate open" rust/MAP.md; then
      echo "::warning::$crate: gate is open, see rust/MAP.md"
    else
      failed=1
    fi
  fi
done
exit "$failed"
