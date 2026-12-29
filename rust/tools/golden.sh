#!/usr/bin/env bash
# The check of lane C (rust/BRIDGE.md, "How lane C is checked").
#
# For every folder rust/golden/<unit>/:
#   1. gen.go, a Go program that drives the original package, is run and its
#      output must be golden.txt as committed (a stale file fails). It may
#      leave files for the test in the folder NOXA_GOLDEN_IN: what Go made
#      on this run and cannot be the same bytes twice (a key pair).
#   2. The test `golden` of the crate noxa-<unit> is run. It must print how
#      many lines of golden.txt it repeated, and that must be all of them
#      and the number in rust/MAP.md.
#   3. If gen.go has a -verify flag, it is run again on the folder the test
#      wrote to (NOXA_GOLDEN_OUT): what Rust made, read back by Go.
#   4. Each line of copies.txt, if there is one, names a folder of the Go
#      package and its copy in the crate. They must hold the same files.
#
# A lane C unit that rust/MAP.md calls `golden (<n> lines)`, or
# `part (<n> lines): <what waits>` when only a part of it is ported, must
# have a folder, and a folder must have such a row.
#
# Before the units: the workspace has one TLS crypto provider, aws-lc-rs
# (ADR-012, ADR-015). The package ring anywhere in `cargo tree` for any
# native build target fails, and so does a rustls without aws_lc_rs.
#
# The Unicode tables of noxa-speechnames are the ones Go's unicode package
# gives: its generator is run and must print the committed file.
#
# The script starts with a test of itself. Run from anywhere; needs go and
# cargo.
set -euo pipefail
export LC_ALL=C # the same folder order and file comparison everywhere, as in parity.sh
unset LANG LC_CTYPE LC_MESSAGES
cd "$(dirname "$0")/../.."

failed=0
fail() {
  echo "::error::golden: $*"
  failed=1
}

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# name <tab> state, for the lane C rows of a map on stdin. The name of
# `internal/a/b/` is a-b, the one of `cmd/a/` is cmd-a. Tolerates extra
# or missing spaces around `|` so an oddly spaced row is never skipped
# silently.
map_rows() {
  awk -F'|' -v OFS='\t' '
    function trim(s) { gsub(/^[[:space:]]+|[[:space:]]+$/, "", s); return s }
    NF >= 7 && trim($1) == "" && trim($NF) == "" {
      wave = trim($2)
      unit = trim($3)
      lines = trim($4)
      lane = trim($5)
      state = $6
      for (i = 7; i < NF; i++) state = state "|" $i
      state = trim(state)
      if (wave ~ /^[0-9]+$/ && lines ~ /^[0-9]+$/ && lane == "C" && unit ~ /^`[^`]+\/`$/) {
        gsub(/^`|\/`$/, "", unit)
        sub(/^internal\//, "", unit)
        gsub(/\//, "-", unit)
        print unit, state
      }
    }
  '
}

# The number of lines a state names: `golden (<n> lines)` for a whole unit,
# `part (<n> lines): <what waits>` for a part of one. Nothing for another state.
state_lines() {
  if [[ "$1" =~ ^golden\ \(([0-9]+)\ lines\)$ || "$1" =~ ^part\ \(([0-9]+)\ lines\):\ .+$ ]]; then
    echo "${BASH_REMATCH[1]}"
  fi
}

# What is wrong with a row of lane C, if anything.
row_problem() {
  local name="$1" state="$2"
  case "$state" in
    todo | todo\;* | skip | skip:*) ;;
    *)
      if [[ -z "$(state_lines "$state")" ]]; then
        echo "$name: lane C has the states todo, skip, golden (<n> lines) and part (<n> lines): <what waits>, not '$state'"
      elif [[ ! -d "rust/golden/$name" ]]; then
        echo "$name: rust/MAP.md says '$state' and there is no rust/golden/$name/"
      fi
      ;;
  esac
}

# The number of lines the test of a unit says it repeated, from its output
# on stdin.
repeated() {
  # libtest may print "test golden ... " before it on the same line.
  sed -n "s/^\(test golden \.\.\. \)\{0,1\}golden $1: \([0-9]*\) lines\$/\2/p"
}

# What is wrong with the crypto providers of a workspace, from the lines of
# `cargo tree -e features --prefix none` on stdin. Nothing when aws-lc-rs
# is the only one.
provider_problem() {
  awk '
    $1 == "ring" && $2 ~ /^v[0-9]/ { ring = 1 }
    $1 == "rustls" && $2 ~ /^v[0-9]/ { rustls = 1 }
    $1 == "rustls" && $2 == "feature" && $3 == "\"aws_lc_rs\"" { aws = 1 }
    END {
      if (ring) print "the package ring is in the tree (cargo tree --workspace --target <target> -i ring shows who asks for it); ADR-012/ADR-015 have aws-lc-rs as the one provider on native targets"
      else if (!rustls) print "no rustls in the tree: the check of the crypto provider reads nothing"
      else if (!aws) print "rustls is built without its feature aws_lc_rs"
    }'
}

# What is wrong with a generated file of a crate, if anything: the
# generator's output ($1) must be the committed file ($2).
generated_problem() {
  cmp -s "$1" "$2" || echo "$2 is not what $3 prints (go run $3 > $2)"
}

# Self-test: the map is read as meant, and the count of a test is only
# taken from a line of its own.
selftest_map=$'| 0 | `internal/a/` | 18 | C | golden (555 lines) |\n| 1 | `internal/b/c/` | 9 | C | todo; later (`x`) |\n| 0 | `cmd/d/` | 1 | C | part (7 lines): the SQL waits |\n| 0 | `internal/e/` | 2 | B | gated |\n| 0 | `internal/f/` | 2 | C | gated |\n|0|`internal/g/`|5|C|golden (3 lines)|\n|  0  |  `internal/h/`  |  5  |  C  |  golden (4 lines)  |\n| 0 | `internal/i/` | 5 | C | part (5 lines): a \\| b |\n text | C | golden (1 lines) |'
selftest_want=$'a\tgolden (555 lines)\nb-c\ttodo; later (`x`)\ncmd-d\tpart (7 lines): the SQL waits\nf\tgated\ng\tgolden (3 lines)\nh\tgolden (4 lines)\ni\tpart (5 lines): a \\| b'
[[ "$(map_rows <<<"$selftest_map")" == "$selftest_want" ]] || fail "self-test: the lane C rows of a map are not read as meant"
for state in 'golden (555 lines)=555' 'part (7 lines): the SQL waits=7' 'golden (5 lines) =' 'golden (x lines)=' 'golden=' 'part (7 lines)=' 'part (7 lines): =' 'gated (5 lines)=' 'todo=' ' golden (5 lines)='; do
  [[ "$(state_lines "${state%=*}")" == "${state##*=}" ]] || fail "self-test: state '${state%=*}' is not read as '${state##*=}' lines"
done
for state in todo 'todo; later' skip 'skip: not needed'; do
  [[ -z "$(row_problem no-such-unit "$state")" ]] || fail "self-test: the state '$state' was refused"
done
for state in gated matches 'golden (5 lines)' 'part (5 lines): x' 'golden (5 lines); gate open' todoo ''; do
  [[ -n "$(row_problem no-such-unit "$state")" ]] || fail "self-test: the state '$state' was accepted for a unit without a folder"
done
selftest_out=$'running 1 test\ngolden a: 12 lines\ntest x ... ok\n// golden b: 3 lines\ngolden bb: 4 lines\ngolden c: lines\ngolden a: 12 lines repeated'
[[ "$(repeated a <<<"$selftest_out")" == 12 && -z "$(repeated b <<<"$selftest_out")" && "$(repeated c <<<"$selftest_out")" == "" ]] &&
  [[ "$(repeated d <<<$'test golden ... golden d: 5 lines\ntest golden ... golden dd: 6 lines\nxtest golden ... golden d: 7 lines')" == 5 ]] ||
  fail "self-test: the count of a test is not read as meant"
selftest_tree=$'noxa-tlscert v0.7.1 (/x)\nrustls feature "aws_lc_rs"\nrustls v0.23.49\nrustls feature "std"\naws-lc-rs v1.20.0 (*)\nring-compat v0.9.0\nrcgen feature "aws_lc_rs"'
[[ -z "$(provider_problem <<<"$selftest_tree")" ]] || fail "self-test: a tree with aws-lc-rs alone was refused"
for tree in "$selftest_tree"$'\nring v0.17.14' "$selftest_tree"$'\nring v0.17.14 (*)' "${selftest_tree/rustls feature \"aws_lc_rs\"/rustls feature \"ring\"}" "${selftest_tree//rustls/rustls-webpki}" 'ring v0.17.14' ''; do
  [[ -n "$(provider_problem <<<"$tree")" ]] || fail "self-test: a tree with ring, without aws_lc_rs or without rustls was accepted"
done
printf 'a\n' >"$work/same" && printf 'a\n' >"$work/same2" && printf 'b\n' >"$work/other" && : >"$work/empty"
[[ -z "$(generated_problem "$work/same" "$work/same2" gen.go)" ]] || fail "self-test: a generated file that is up to date was refused"
for other in "$work/other" "$work/empty" "$work/missing"; do
  [[ -n "$(generated_problem "$work/same" "$other" gen.go)" && -n "$(generated_problem "$other" "$work/same" gen.go)" ]] ||
    fail "self-test: a generated file that differs, is empty or is missing was accepted"
done
[[ $failed -eq 0 ]] || exit 1

tables=rust/crates/noxa-speechnames
if ! go run "$tables/gen/tables.go" >"$work/tables.rs"; then
  fail "go run $tables/gen/tables.go failed"
else
  problem="$(generated_problem "$work/tables.rs" "$tables/src/tables.rs" "$tables/gen/tables.go")"
  [[ -z "$problem" ]] || fail "$problem"
fi

for target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu x86_64-pc-windows-msvc; do
  if ! (cd rust && cargo tree --workspace --locked --target "$target" -e features --prefix none) >"$work/tree"; then
    fail "cargo tree failed for $target"
    continue
  fi
  problem="$(provider_problem <"$work/tree")"
  [[ -z "$problem" ]] || fail "$target: $problem"
done

rows="$(map_rows <rust/MAP.md)"
[[ -n "$rows" ]] || fail "rust/MAP.md has no lane C rows"

while IFS=$'\t' read -r name state; do
  problem="$(row_problem "$name" "$state")"
  [[ -z "$problem" ]] || fail "$problem"
done <<<"$rows"

checked=0
for dir in rust/golden/*/; do
  [[ -d "$dir" ]] || continue
  dir="${dir%/}"
  name="${dir##*/}"
  checked=$((checked + 1))
  echo "== $name"

  state="$(awk -F'\t' -v u="$name" '$1 == u { print $2 }' <<<"$rows")"
  mapped="$(state_lines "$state")"
  if [[ -z "$mapped" ]]; then
    fail "$name: has a golden folder and rust/MAP.md does not say 'golden (<n> lines)' or 'part (<n> lines): ...' for it"
    continue
  fi

  if [[ ! -f "$dir/gen.go" || ! -f "$dir/golden.txt" ]]; then
    fail "$name: $dir needs gen.go and golden.txt"
    continue
  fi
  rm -rf "$work/in" "$work/out" && mkdir "$work/in" "$work/out"
  if ! NOXA_GOLDEN_IN="$work/in" go run "$dir/gen.go" >"$work/golden.txt"; then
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
  if ! (cd rust && NOXA_GOLDEN_IN="$work/in" NOXA_GOLDEN_OUT="$work/out" cargo test --locked -p "noxa-$name" --test golden -- --nocapture) >"$work/test" 2>&1; then
    tail -n 30 "$work/test"
    fail "$name: the test golden of noxa-$name fails"
    continue
  fi
  read_lines="$(repeated "$name" <"$work/test")"
  if [[ "$read_lines" != "$lines" ]]; then
    fail "$name: $dir/golden.txt has $lines lines and the test repeated '${read_lines:-none}'"
    continue
  fi

  if grep -q '"verify"' "$dir/gen.go"; then
    if ! go run "$dir/gen.go" -verify "$work/out"; then
      fail "$name: Go does not take what the port made"
      continue
    fi
    echo "Go read back what the port made."
  fi

  if [[ -f "$dir/copies.txt" ]]; then
    while read -r original copy || [[ -n "$original" ]]; do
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
