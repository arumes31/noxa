#!/usr/bin/env bash
# Checks every rust-anything verification crate (rust/*-rs) against the Go
# original: record Go again, build the Rust port, compare, then gate.
# Needs Go, the pinned Rust toolchain and rust-anything 6.4.0 on PATH.
set -euo pipefail
export LC_ALL=C # the same input file order everywhere
cd "$(dirname "$0")/../.."

# Tables generated from Go must be what the Go release in go.mod produces.
go run rust/crates/noxa-gocompat-strconv/gen/isprint.go | diff -q - rust/crates/noxa-gocompat-strconv/src/isprint_table.rs

# rust/gate-open.txt: "<crate> <check name> <ADR-id> <detail>" per line.
# Prints "check<TAB>ADR<TAB>detail" for each line of one crate ($1) in that
# file (or $2); "?" three times for a line without an ADR id or a detail.
open_for() {
  awk -v c="$1" '!/^#/ && $1 == c {
    a = 0; for (i = 3; i <= NF && !a; i++) if ($i ~ /^ADR-[0-9]+$/) a = i
    if (!a || a == NF) { print "?\t?\t?"; next }
    check = $2; for (i = 3; i < a; i++) check = check " " $i
    detail = $(a + 1); for (i = a + 2; i <= NF; i++) detail = detail " " $i
    print check "\t" $a "\t" detail }' "${2:-rust/gate-open.txt}"
}

# Prints the gate's FAIL lines ($2) whose check is not in the rows ($1).
# The gate prints "FAIL  <name, padded> <detail>"; names can hold a space
# ("error cases") and the longest name has one space after it, so a line is
# matched against the listed names and not split.
unlisted_fails() {
  awk -v open="$1" 'BEGIN { n = split(open, rows, "\n"); for (i = 1; i <= n; i++) { split(rows[i], f, "\t"); if (f[1] != "") names[f[1]] = 1 } }
    /^FAIL / { rest = $0; sub(/^FAIL +/, "", rest); ok = 0
      for (name in names) if (index(rest, name " ") == 1) ok = 1
      if (!ok) { sub(/  .*/, "", rest); print rest } }' <<<"$2"
}

# Prints what a failing check ($1) names in the gate's report ($2): the
# indented lines under its FAIL line, without the advice, joined by "; ".
fail_detail() {
  awk -v check="$1" 'index($0, "FAIL  " check " ") == 1 { on = 1; next }
    on && !/^ / { exit }
    on { sub(/^ +/, ""); if ($0 !~ /^(fix|only the owner decides): /) out = out (out == "" ? "" : "; ") $0 }
    END { print out }' <<<"$2"
}

# Self-test of the parsing above, on every run.
selftest_report=$'FAIL  error cases  no recorded case reaches these error paths\n                   A fails at a.go:1\n                   FAIL  B fails at a.go:2\n                   fix: do something\nFAIL  side effects writes a file\npass  behavior     3/3\nGate failed.'
[[ "$(unlisted_fails $'error cases\tADR-000\tx' "$selftest_report")" == "side effects writes a file" ]]
[[ "$(unlisted_fails $'error cases\tADR-000\tx\nside effects\tADR-000\tx' "$selftest_report")" == "" ]]
[[ "$(unlisted_fails "" "$selftest_report" | wc -l)" -eq 2 ]]
[[ "$(fail_detail "error cases" "$selftest_report")" == "A fails at a.go:1; FAIL  B fails at a.go:2" ]]
[[ "$(fail_detail "side effects" "$selftest_report")" == "" ]]
[[ "$(open_for a-rs <(printf '# x\na-rs error cases ADR-012 A fails at a.go:1\nba-rs size ADR-013 x\na-rs size ADR-014\n'))" == $'error cases\tADR-012\tA fails at a.go:1\n?\t?\t?' ]]
# Every line must name an existing crate, a check of rust-anything 6.4.0 (no
# name is the start of another, which the matching above relies on), an ADR
# and the detail.
checks='|fmt|clippy|cargo test|unsafe|lockfile|ported|size|literals|runtime|spawns|tests|error cases|side effects|panics|build|recording|coverage|api|behavior|canary|held-out|accepted diffs|known failures|batch|app replay|obligations|'
while read -r listed _; do
  [[ -n "$listed" && "$listed" != \#* ]] || continue
  while IFS=$'\t' read -r check _; do
    [[ -d "rust/$listed" && "$checks" == *"|$check|"* ]] ||
      { echo "::error::rust/gate-open.txt: bad line for $listed"; exit 1; }
  done <<<"$(open_for "$listed")"
done < rust/gate-open.txt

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
  name="${crate##*/}"
  open="$(open_for "$name")"
  if [[ -z "$open" ]]; then
    if [[ $rc -eq 0 ]] && ! grep -q '^FAIL ' <<<"$report" && grep -q '^Gate passed' <<<"$report"; then
      continue
    fi
    echo "::error::$crate: gate failed: $(unlisted_fails "" "$report" | paste -sd, -)"
    failed=1
    continue
  fi
  # Listed in rust/gate-open.txt: the gate must have run to its end (a failed
  # gate exits 1) and fail exactly the listed checks, each with the listed
  # detail and its ADR.
  problem=""
  if grep -q '^Gate passed' <<<"$report" || ! grep -q '^Gate failed\.' <<<"$report" || [[ $rc -ne 1 ]]; then
    problem="listed in rust/gate-open.txt but its gate did not end with 'Gate failed.' (exit $rc); remove a stale entry"
  elif extra="$(unlisted_fails "$open" "$report")" && [[ -n "$extra" ]]; then
    problem="failing checks not listed in rust/gate-open.txt: $(paste -sd, - <<<"$extra")"
  fi
  while IFS=$'\t' read -r check adr detail; do
    [[ -z "$problem" ]] || break
    if ! grep -q "^FAIL  $check " <<<"$report"; then
      problem="rust/gate-open.txt lists '$check', which does not fail"
    elif got="$(fail_detail "$check" "$report")" && [[ "$got" != "$detail" ]]; then
      problem="'$check' fails with '$got', rust/gate-open.txt allows '$detail'"
    elif ! grep -Eq "^## $adr: .*${name%-rs}" rust/DECISIONS.md; then
      problem="rust/DECISIONS.md has no heading '## $adr: ...' naming ${name%-rs}"
    else
      echo "::warning::$crate: gate open: $check ($adr)"
    fi
  done <<<"$open"
  if [[ -n "$problem" ]]; then
    echo "::error::$crate: $problem"
    failed=1
  fi
done
[[ $checked -gt 0 ]] || { echo "::error::no rust/*-rs crate found"; exit 1; }
exit "$failed"
