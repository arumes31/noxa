#!/usr/bin/env bash
# Checks every rust-anything verification crate (rust/*-rs) against the Go
# original: record Go again, build the Rust port, compare, then gate.
# Needs Go, the pinned Rust toolchain and rust-anything 6.4.0 on PATH.
set -euo pipefail
export LC_ALL=C # the same input file order everywhere
# recorded-from.json holds these three too; LC_ALL=C rules either way.
unset LANG LC_CTYPE LC_MESSAGES
cd "$(dirname "$0")/../.."

# Tables generated from Go must be what the Go release in go.mod produces.
go run rust/crates/noxa-gocompat-strconv/gen/isprint.go | diff -q - rust/crates/noxa-gocompat-strconv/src/isprint_table.rs
go run rust/crates/noxa-gocompat-ed25519/gen/vectors.go | diff -q - rust/crates/noxa-gocompat-ed25519/tests/vectors.txt
go run rust/crates/noxa-gocompat-png/tests/corpus.go | diff -q - rust/crates/noxa-gocompat-png/tests/corpus.txt

# The feature `deterministic-for-parity` lets a verification crate give a
# product crate its random bytes. Product code never turns it on: it may be
# among the features of a workspace build only through a dev-dependency.
# Prints the packages that have it in the feature list of `cargo tree`
# (stdin: lines of "<package> <features>").
parity_feature_users() {
  awk '{ for (k = 2; k <= NF; k++) { n = split($k, f, ","); for (i = 1; i <= n; i++) if (f[i] == "deterministic-for-parity") print $1 } }'
}
feature_tree="$(cd rust && cargo tree --workspace --locked -e normal,build --prefix none -f '{p} {f}')"
feature_users="$(parity_feature_users <<<"$feature_tree" | sort -u | paste -sd, -)"
if [[ -n "$feature_users" ]]; then
  echo "::error::deterministic-for-parity is on outside tests: $feature_users"
  exit 1
fi
# And the product compiles without it.
(cd rust && cargo check --workspace --locked)

# The checks `rust-anything gate` 6.4.0 prints for a Go crate, in its order.
GATE_ORDER=$'fmt\nclippy\ncargo test\nunsafe\nlockfile\nported\nsize\nliterals\nruntime\nspawns\ntests\nerror cases\nside effects\npanics\nbuild\nrecording\ncoverage\napi\nbehavior\ncanary\nheld-out'
# Every check name of 6.4.0. Data reaches awk through the environment: with
# `-v` awk would read a backslash in it as an escape.
export GATE_CHECKS="$GATE_ORDER"$'\naccepted diffs\nknown failures\nbatch\napp replay\nobligations'

# The only checks that may be 'skip', each with the whole text the gate
# prints: "<crate, or * for every crate><TAB><check><TAB><text>". The first
# three the tool does not do for Go. The canary changes recorded answers and
# expects the comparison to notice; it takes only an answer that is a plain
# string, number or boolean, and framecrypt has none, so there it does not
# run (rust/MAP.md).
export GATE_SKIPS=$'*\ttests\t0 tests, 0 assertions; saved as the baseline once gate passes
*\tside effects\tnothing looked for calls that change files, use the network or start programs in Go
*\theld-out\tskipped: fuzz is only tested for TypeScript/JavaScript napi and Python PyO3 ports, and this one is Go (a JSON dispatcher); the recorded cases are the only inputs checked
framecrypt-rs\tcanary\tskipped: only a plain string, number or boolean is changed, and no recorded call that must match answers with one'
# Prints "mark check" for each line of gate_checks output (stdin) of crate
# $1 that is not 'pass', not 'FAIL' (judged where the gate is judged) and
# not one of those skips.
odd_marks() {
  CRATE="$1" awk -F'\t' 'BEGIN { n = split(ENVIRON["GATE_SKIPS"], list, "\n"); for (i = 1; i <= n; i++) ok[list[i]] = 1 }
    $1 == "pass" || $1 == "FAIL" { next }
    $1 == "skip" && (("*\t" $2 "\t" $3) in ok || (ENVIRON["CRATE"] "\t" $2 "\t" $3) in ok) { next }
    { print $1 " " $2 }'
}

# The file $1 (stdin when there is none) without the digest of the
# rust-anything binary that recorded: two builds of one release differ in
# it, and the release and the target stay. Fails unless it is one line.
# Ends with a line "end": $(...) drops empty lines at the end, and they
# are compared too.
without_tool_digest() {
  awk '/^    "sha256": "[0-9a-f]+",?$/ { n++; next } { print } END { if (n != 1) exit 1; print "end" }' "$@"
}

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
# line up to the "Gate ..." line; a check line or a second "Gate ..." line
# after it is printed with the mark "????". The gate prints "<mark>  <name, padded>
# <text>" and then the rest of the text indented; a name can hold a space
# and the longest has one space after it, so a line is matched against the
# known names, whole. The text is everything the gate prints for the check,
# the lines joined by "; ". A line there that is neither is printed with the
# mark "????", and so is a check with a name that is not known.
gate_checks() {
  awk 'BEGIN { n = split(ENVIRON["GATE_CHECKS"], list, "\n") }
    function flush() { if (have) print mark "\t" name "\t" text; have = 0 }
    ended && /^((pass|FAIL|warn|skip)  |Gate )/ { print "????\t?\tafter the end: " $0; next }
    ended { next }
    /^Gate (passed|failed)\.$/ { flush(); ended = 1; next }
    /^(pass|FAIL|warn|skip)  / {
      flush(); mark = substr($0, 1, 4); rest = substr($0, 7); name = ""
      for (i = 1; i <= n; i++) if (index(rest, list[i] " ") == 1 && length(list[i]) > length(name)) name = list[i]
      if (name == "") { mark = "????"; name = "?"; text = rest } else { text = substr(rest, length(name) + 2); sub(/^ +/, "", text) }
      gsub(/\t/, " ", text); have = 1; started = 1; next }
    started && /^ +[^ ]/ { line = $0; sub(/^ +/, "", line); gsub(/\t/, " ", line); text = text "; " line; next }
    started { flush(); line = $0; gsub(/\t/, " ", line); print "????\t?\t" line }
    END { flush() }'
}

# Takes the path of the checkout ($1) out of a gate report (stdin). The
# gate prints some files with it; what is compared is then the same on
# every machine. Only where a path begins: the checkout can be /src, and a
# file is in .../src/ too.
strip_checkout() {
  local here
  here="$(printf '%s/' "$1" | sed 's/[][\\.*^$#]/\\&/g')"
  sed "s#\\(^\\|[^A-Za-z0-9_./-]\\)$here#\\1#g"
}

# Prints the unit an ADR must name for crate $1: the Go package itself, or
# for a crate that checks through an adapter the one package of this module
# its adapter imports ("noxa/internal/..."), as "internal/<package>/".
# Prints nothing when there is not exactly one.
crate_unit() {
  local unit root
  unit="$(sed -n 's/^  "unit": "\(.*\)",\{0,1\}$/\1/p' "$1/rust-anything.json")"
  root="$(sed -n 's/^  "root": "\(.*\)",\{0,1\}$/\1/p' "$1/rust-anything.json")"
  if [[ "$root" == testdata && -n "$unit" ]]; then
    unit="$(cat "$1/testdata/$unit"*.go | sed -n 's|^[[:space:]]*\([A-Za-z_.][A-Za-z0-9_]*[[:space:]]\{1,\}\)\{0,1\}"noxa/\(internal/[^"]*\)"$|\2/|p' | sort -u)"
    if [[ "$unit" == *$'\n'* ]]; then
      # Several imports (types of a neighbour package): the unit is the one named like the adapter folder.
      local folder="${1%/}"; folder="$(sed -n 's/^  "unit": "\(.*\)\/",\{0,1\}$/\1/p' "$folder/rust-anything.json")"
      unit="$(awk -v end="/${folder##*/}/" 'substr("/" $0, length($0) + 2 - length(end)) == end' <<<"$unit")"
      [[ -n "$unit" && "$unit" != *$'\n'* ]] || unit=""
    fi
  elif [[ "$root" != "../.." ]]; then
    unit=""
  fi
  printf '%s' "$unit"
}

# Tells whether rust/DECISIONS.md has a heading for ADR $1 that names the
# unit $2 in backticks, as fixed text.
adr_names_unit() {
  ADR="$1" UNIT="$2" awk 'index($0, "## " ENVIRON["ADR"] ": ") == 1 && index($0, "`" ENVIRON["UNIT"] "`") { found = 1 }
    END { exit !found }' rust/DECISIONS.md
}

# Self-test of the parsing above, on every run.
selftest_report=$'note: FAIL  fmt in a note\nFAIL  error cases  no case: add\\ninputs\n                   A fails at a.go:1\n                   FAIL  B fails at a.go:2\n                   fix: do something\nFAIL  side effects writes a file\npass  behavior     3/3\nFAIL  error cases  again\nFAIL  errors       x\n\nsomething else\nGate failed.\n\nNot ready.\nFAIL  size after the end\n  more\nGate passed.'
selftest_want=$'FAIL\terror cases\tno case: add\\ninputs; A fails at a.go:1; FAIL  B fails at a.go:2; fix: do something\nFAIL\tside effects\twrites a file\npass\tbehavior\t3/3\nFAIL\terror cases\tagain\n????\t?\terrors       x\n????\t?\t\n????\t?\tsomething else\n????\t?\tafter the end: FAIL  size after the end\n????\t?\tafter the end: Gate passed.'
selftest_got="$(gate_checks <<<"$selftest_report")"
[[ "$selftest_got" == "$selftest_want" ]]
selftest_got="$(strip_checkout /src <<<$'"x" (/src/rust/a/src/lib.rs:1), "/src/b"\n/src/c in /work/src/rust and /srcx/ and src/ and /src')"
[[ "$selftest_got" == $'"x" (rust/a/src/lib.rs:1), "b"\nc in /work/src/rust and /srcx/ and src/ and /src' ]]
selftest_got="$(strip_checkout '/a.b/c*' <<<'at /a.b/c*/x, not /aXb/c/x')"
[[ "$selftest_got" == 'at x, not /aXb/c/x' ]]
selftest_got="$(printf 'a-rs\tsize\tx\na-rs\tx\tdeterministic-for-parity\nb v1 (/p) x,deterministic-for-parity\nc v1 deterministic-for-parity-not,y\nd v1 (/p)\n' | parity_feature_users | paste -sd, -)"
[[ "$selftest_got" == 'a-rs,b' ]]
[[ "$(crate_unit rust/safecast-rs)" == internal/safecast/ && "$(crate_unit rust/ntp-rs)" == internal/mediacc/ntp/ ]]
selftest_got="$(open_records <(printf '# x\n\na-rs error cases ADR-012 A fails at a.go:1; \\n x\nba-rs size ADR-013 ADR-014 x'))"
[[ "$selftest_got" == $'a-rs\terror cases\tADR-012\tA fails at a.go:1; \\n x\nba-rs\tsize\tADR-013\tADR-014 x' ]]
selftest_got="$(printf 'pass\tsize\tx\nFAIL\tsize\tx\nskip\ttests\t0 tests, 0 assertions; saved as the baseline once gate passes\nskip\ttests\t1 test\nskip\tcanary\tskipped: only a plain string, number or boolean is changed, and no recorded call that must match answers with one\nwarn\tapi\tx\n????\t?\tx\n' | odd_marks ntp-rs | paste -sd, -)"
[[ "$selftest_got" == 'skip tests,skip canary,warn api,???? ?' ]]
selftest_got="$(printf 'skip\tcanary\tskipped: only a plain string, number or boolean is changed, and no recorded call that must match answers with one\nskip\tcoverage\tx\n' | odd_marks framecrypt-rs | paste -sd, -)"
[[ "$selftest_got" == 'skip coverage' ]]
selftest_got="$(printf '{\n  "a": {\n    "sha256": "0a",\n    "t": 1\n  },\n  "x/sha256": "0a"\n}\n' | without_tool_digest | paste -sd' ' -)"
[[ "$selftest_got" == '{   "a": {     "t": 1   },   "x/sha256": "0a" } end' ]]
for bad in '{}' $'    "sha256": "0a",\n    "sha256": "0b"'; do
  if without_tool_digest <<<"$bad" > /dev/null; then
    echo "::error::self-test: a recorded-from.json without exactly one tool digest was accepted"
    exit 1
  fi
done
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
# A recording that differs from the committed one only in the tool digest
# is put back at the end, so that a run leaves the checkout as it was.
same=()
trap 'rm -f rust/*-rs/.inputs.jsonl; [[ ${#same[@]} -eq 0 ]] || git checkout -q -- "${same[@]}"' EXIT
for crate in rust/*-rs; do
  [[ -d "$crate" ]] || continue
  echo "== $crate"
  checked=$((checked + 1))
  # The hand-picked inputs must be what their generator prints.
  if [[ -f "$crate/inputs/gen.go" ]]; then
    go run "$crate/inputs/gen.go" | diff -q - "$crate/inputs/own.jsonl"
  fi
  # The constants a product crate's test compares with must be what the Go
  # package defines (ADR-010, ADR-011). One form for every crate:
  # proof/constants.go prints proof/constants.txt.
  if [[ -e "$crate/proof/constants.go" || -e "$crate/proof/constants.txt" ]]; then
    git ls-files --error-unmatch "$crate/proof/constants.go" "$crate/proof/constants.txt" > /dev/null
  fi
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
  # The committed recording must be what the current Go code answers, and
  # be made from the current sources: recorded-from.json holds their
  # fingerprints and the exports, so a change there fails the run too.
  git diff --exit-code -- "$crate/cases.jsonl"
  committed="$(git show ":$crate/recorded-from.json" | without_tool_digest)"
  recorded="$(without_tool_digest "$crate/recorded-from.json")"
  if [[ "$committed" != "$recorded" ]]; then
    git diff -- "$crate/recorded-from.json"
    echo "::error::$crate: recorded-from.json is not the committed one"
    exit 1
  fi
  same+=("$crate/recorded-from.json")
  rust-anything build "$crate"
  rust-anything diff "$crate"
  # Passing needs exit 0, no FAIL line and the words "Gate passed".
  rc=0
  report="$(NO_COLOR=1 rust-anything gate "$crate" 2>&1)" || rc=$?
  printf '%s\n' "$report" >&2
  name="${crate##*/}"
  checks="$(strip_checkout "$PWD" <<<"$report" | gate_checks)"
  # On every crate, open or not: the gate printed each of its checks once
  # and in its order, and no check after its end; each is 'pass', a known
  # skip, or a FAIL judged below; and these four have run and passed.
  printed="$(cut -f2 <<<"$checks")"
  if [[ "$printed" != "$GATE_ORDER" ]]; then
    echo "::error::$crate: the gate did not print each of its checks once and in order, and none after its end: ${printed//$'\n'/, }"
    failed=1
    continue
  fi
  odd="$(odd_marks "$name" <<<"$checks" | paste -sd, -)"
  if [[ -n "$odd" ]]; then
    echo "::error::$crate: a check is neither 'pass' nor a skip this script knows: $odd"
    failed=1
    continue
  fi
  compared="$(awk -F'\t' '$1 == "pass" && ($2 == "behavior" || $2 == "recording" || $2 == "coverage" || $2 == "api") { print $2 }' <<<"$checks" | sort -u | grep -c . || true)"
  if [[ $compared -ne 4 ]]; then
    echo "::error::$crate: behavior, recording, coverage and api must each be 'pass'"
    failed=1
    continue
  fi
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
  # failed (exit 1), and fail exactly the listed checks, each with the listed text and with
  # an ADR that names the unit.
  problem=""
  ended="$(grep -c '^Gate failed\.$' <<<"$report" || true)"
  answer="$(grep -c '^Not ready\. No difference was found, but a check failed\.$' <<<"$report" || true)"
  unit="$(crate_unit "$crate")"
  listed_count="$(grep -c . <<<"$open")"
  if [[ $rc -ne 1 || $ended -ne 1 || $answer -ne 1 ]] || grep -q '^Gate passed' <<<"$report"; then
    problem="listed in rust/gate-open.txt but its gate did not end with 'Gate failed.' and no difference (exit $rc); remove a stale entry"
  elif [[ -z "$unit" ]]; then
    problem="rust/gate-open.txt is only for a crate whose unit is one Go package, itself or through an adapter that imports exactly one noxa/internal/... package"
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
      problem="rust/DECISIONS.md has no heading '## $adr: ...' that names the Go package as \`$unit\`"
    elif [[ "$check" == literals ]] && ! git ls-files --error-unmatch "$crate/proof/constants.go" "$crate/proof/constants.txt" > /dev/null 2>&1; then
      problem="'literals' is open without a constants proof ($crate/proof/constants.go and constants.txt)"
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
