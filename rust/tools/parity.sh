#!/usr/bin/env bash
# Checks every rust-anything verification crate (rust/*-rs) against the Go
# original: record Go again, build the Rust port, compare, then gate.
# Needs Go, the pinned Rust toolchain and rust-anything 6.4.0 on PATH.
set -euo pipefail
export LC_ALL=C # the same input file order everywhere
cd "$(dirname "$0")/../.."

# Tables generated from Go must be what the Go release in go.mod produces.
go run rust/crates/noxa-gocompat-strconv/gen/isprint.go | diff -q - rust/crates/noxa-gocompat-strconv/src/isprint_table.rs
go run rust/crates/noxa-gocompat-ed25519/gen/vectors.go | diff -q - rust/crates/noxa-gocompat-ed25519/tests/vectors.txt

# The checks `rust-anything gate` 6.4.0 prints for a Go crate, in its order.
GATE_ORDER=$'fmt\nclippy\ncargo test\nunsafe\nlockfile\nported\nsize\nliterals\nruntime\nspawns\ntests\nerror cases\nside effects\npanics\nbuild\nrecording\ncoverage\napi\nbehavior\ncanary\nheld-out'
# Every check name of 6.4.0. Data reaches awk through the environment: with
# `-v` awk would read a backslash in it as an escape.
export GATE_CHECKS="$GATE_ORDER"$'\naccepted diffs\nknown failures\nbatch\napp replay\nobligations'

# rust/gate-open.txt: "<crate> <check name> <ADR-id> <detail>" per line.
# Prints "crate<TAB>check<TAB>ADR<TAB>detail" for each line of that file (or
# $1) and fails on a line that is not of this form.
open_records() {
  awk 'BEGIN { n = split(ENVIRON["GATE_CHECKS"], list, "\n"); for (i = 1; i <= n; i++) known[list[i]] = 1 }
    /^#/ || /^[ \r]*$/ { next }
    { a = 0; for (i = 3; i <= NF && !a; i++) if ($i ~ /^ADR-[0-9]+$/) a = i
      check = $2; for (i = 3; i < a; i++) check = check " " $i
      detail = $(a + 1); for (i = a + 2; i <= NF; i++) detail = detail " " $i
      if (/[\t\r]/ || $1 !~ /^[a-z0-9][a-z0-9-]*-rs$/ || !a || a == NF || !(check in known) || $0 != $1 " " check " " $a " " detail) {
        print "::error::rust/gate-open.txt: bad line: " $0 > "/dev/stderr"; exit 1 }
      print $1 "\t" check "\t" $a "\t" detail }' "${1:-rust/gate-open.txt}"
}

# Reads a gate report and prints "mark<TAB>check<TAB>text" for each check
# line up to the "Gate ..." line. The gate prints "<mark>  <name, padded>
# <text>" and then the rest of the text indented; a name can hold a space
# and the longest has one space after it, so a line is matched against the
# known names, whole. The text is everything the gate prints for the check,
# the lines joined by "; ". A line there that is neither is printed with the
# mark "????", and so is a check with a name that is not known.
gate_checks() {
  awk 'BEGIN { n = split(ENVIRON["GATE_CHECKS"], list, "\n") }
    function flush() { if (have) print mark "\t" name "\t" text; have = 0 }
    /^Gate (passed|failed)\.$/ { flush(); exit }
    /^(pass|FAIL|warn|skip)  / {
      flush(); mark = substr($0, 1, 4); rest = substr($0, 7); name = ""
      for (i = 1; i <= n; i++) if (index(rest, list[i] " ") == 1 && length(list[i]) > length(name)) name = list[i]
      if (name == "") { mark = "????"; name = "?"; text = rest } else { text = substr(rest, length(name) + 2); sub(/^ +/, "", text) }
      gsub(/\t/, " ", text); have = 1; started = 1; next }
    started && /^ +[^ ]/ { line = $0; sub(/^ +/, "", line); gsub(/\t/, " ", line); text = text "; " line; next }
    started { flush(); line = $0; gsub(/\t/, " ", line); print "????\t?\t" line }
    END { flush() }'
}

# Tells whether rust/DECISIONS.md has a heading for ADR $1 that names the
# unit $2 in backticks, as fixed text.
adr_names_unit() {
  ADR="$1" UNIT="$2" awk 'index($0, "## " ENVIRON["ADR"] ": ") == 1 && index($0, "`" ENVIRON["UNIT"] "`") { found = 1 }
    END { exit !found }' rust/DECISIONS.md
}

# Self-test of the parsing above, on every run.
selftest_report=$'note: FAIL  fmt in a note\nFAIL  error cases  no case: add\\ninputs\n                   A fails at a.go:1\n                   FAIL  B fails at a.go:2\n                   fix: do something\nFAIL  side effects writes a file\npass  behavior     3/3\nFAIL  error cases  again\nFAIL  errors       x\n\nsomething else\nGate failed.\nFAIL  size after the end'
selftest_want=$'FAIL\terror cases\tno case: add\\ninputs; A fails at a.go:1; FAIL  B fails at a.go:2; fix: do something\nFAIL\tside effects\twrites a file\npass\tbehavior\t3/3\nFAIL\terror cases\tagain\n????\t?\terrors       x\n????\t?\t\n????\t?\tsomething else'
selftest_got="$(gate_checks <<<"$selftest_report")"
[[ "$selftest_got" == "$selftest_want" ]]
selftest_got="$(open_records <(printf '# x\n\na-rs error cases ADR-012 A fails at a.go:1; \\n x\nba-rs size ADR-013 ADR-014 x'))"
[[ "$selftest_got" == $'a-rs\terror cases\tADR-012\tA fails at a.go:1; \\n x\nba-rs\tsize\tADR-013\tADR-014 x' ]]
for bad in 'a-rs size ADR-014' 'a-rs error ADR-014 x' 'a-rs error cases x' 'a size ADR-014 x' 'a-rs  size ADR-014 x' $'a-rs size ADR-014 x\ty' 'a-rs/ size ADR-014 x' 'a-rs tests x ADR-014 x'; do
  if open_records <(printf '%s' "$bad") > /dev/null 2>&1; then
    echo "::error::self-test: a bad line of rust/gate-open.txt was accepted: $bad"
    exit 1
  fi
done
# The lines of rust/gate-open.txt; each must name a verification crate.
open_all="$(open_records)"
while IFS=$'\t' read -r listed _; do
  [[ -z "$listed" || -f "rust/$listed/rust-anything.json" ]] || { echo "::error::rust/gate-open.txt: no crate rust/$listed"; exit 1; }
done <<<"$open_all"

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
  # The constants a product crate's test compares with must be what the Go
  # package defines (ADR-011).
  if [[ -f "$crate/proof/constants.go" ]]; then
    go run "$crate/proof/constants.go" | diff -q - "$crate/proof/constants.txt"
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
  # The gate prints some files with the path of this checkout; the text
  # compared is the same on every machine without it. Only where a path
  # begins: the checkout can be /src, and a file is in .../src/ too.
  here="$(printf '%s/' "$PWD" | sed 's/[][\\.*^$#]/\\&/g')"
  checks="$(sed "s#\\(^\\|[^A-Za-z0-9_./-]\\)$here#\\1#g" <<<"$report" | gate_checks)"
  open="$(awk -F'\t' -v c="$name" '$1 == c' <<<"$open_all")"
  if [[ -z "$open" ]]; then
    if [[ $rc -eq 0 ]] && ! grep -q '^FAIL ' <<<"$report" && grep -q '^Gate passed' <<<"$report"; then
      continue
    fi
    fails="$(awk -F'\t' '$1 == "FAIL" { print $2 }' <<<"$checks" | paste -sd, -)"
    echo "::error::$crate: gate failed: ${fails:-no check named}"
    failed=1
    continue
  fi
  # Listed in rust/gate-open.txt. The gate must have run to its end and have
  # failed (exit 1), with every check there once and in the tool's order,
  # and fail exactly the listed checks, each with the listed text and with
  # an ADR that names the unit.
  problem=""
  ended="$(grep -c '^Gate failed\.$' <<<"$report" || true)"
  answer="$(grep -c '^Not ready\. No difference was found, but a check failed\.$' <<<"$report" || true)"
  unit="$(sed -n 's/^  "unit": "\(.*\)",\{0,1\}$/\1/p' "$crate/rust-anything.json")"
  printed="$(cut -f2 <<<"$checks")"
  listed_count="$(grep -c . <<<"$open")"
  root="$(sed -n 's/^  "root": "\(.*\)",\{0,1\}$/\1/p' "$crate/rust-anything.json")"
  # An adapter crate stands for the one Go package its adapter imports, and
  # that is the unit its ADR must name.
  if [[ "$root" == testdata && -n "$unit" ]]; then
    unit="$(sed -n 's|^\t"noxa/\(internal/[^"]*\)"$|\1/|p' "$crate/testdata/$unit"*.go | sort -u)"
    [[ "$unit" != *$'\n'* ]] || unit=""
  fi
  if [[ $rc -ne 1 || $ended -ne 1 || $answer -ne 1 ]] || grep -q '^Gate passed' <<<"$report"; then
    problem="listed in rust/gate-open.txt but its gate did not end with 'Gate failed.' and no difference (exit $rc); remove a stale entry"
  elif [[ "$printed" != "$GATE_ORDER" ]]; then
    problem="the gate did not print each of its checks once and in order: ${printed//$'\n'/, }"
  elif [[ ( "$root" != "../.." && "$root" != testdata ) || -z "$unit" ]]; then
    problem="rust/gate-open.txt is only for a crate whose unit is one Go package, itself or through an adapter (root '$root', unit '$unit')"
  fi
  seen=0
  while IFS=$'\t' read -r mark check text; do
    [[ -z "$problem" && "$mark" == FAIL ]] || continue
    allowed="$(awk -F'\t' -v c="$check" '$2 == c' <<<"$open")"
    adr="$(cut -f3 <<<"$allowed")"
    detail="$(cut -f4- <<<"$allowed")"
    if [[ -z "$allowed" ]]; then
      problem="failing check not listed in rust/gate-open.txt: $check"
    elif [[ "$text" != "$detail" ]]; then
      problem="'$check' fails with '$text', which is not what rust/gate-open.txt allows"
    elif ! adr_names_unit "$adr" "$unit"; then
      problem="rust/DECISIONS.md has no heading '## $adr: ...' that names \`$unit\`"
    else
      seen=$((seen + 1))
      echo "::warning::$crate: gate open: $check ($adr)"
    fi
  done <<<"$checks"
  if [[ -z "$problem" && $seen -ne $listed_count ]]; then
    problem="rust/gate-open.txt lists a check that does not fail, or one twice"
  fi
  if [[ -n "$problem" ]]; then
    echo "::error::$crate: $problem"
    failed=1
  fi
done
[[ $checked -gt 0 ]] || { echo "::error::no rust/*-rs crate found"; exit 1; }
exit "$failed"
