#!/usr/bin/env bash
# Verifies the Rust workspace crypto-provider policy (ADR-012, ADR-015: aws-lc-rs
# only, zero ring on all native build targets) and replays all committed golden
# test suites under rust/golden/.
set -euo pipefail
export LC_ALL=C
unset LANG LC_CTYPE LC_MESSAGES
cd "$(dirname "$0")/../.."

failed=0
fail() {
  echo "::error::golden: $*"
  failed=1
}

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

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

selftest_tree=$'noxa-tlscert v0.7.1 (/x)\nrustls feature "aws_lc_rs"\nrustls v0.23.49\nrustls feature "std"\naws-lc-rs v1.20.0 (*)\nring-compat v0.9.0\nrcgen feature "aws_lc_rs"'
[[ -z "$(provider_problem <<<"$selftest_tree")" ]] || fail "self-test: a tree with aws-lc-rs alone was refused"
for tree in "$selftest_tree"$'\nring v0.17.14' "$selftest_tree"$'\nring v0.17.14 (*)' "${selftest_tree/rustls feature \"aws_lc_rs\"/rustls feature \"ring\"}" "${selftest_tree//rustls/rustls-webpki}" 'ring v0.17.14' ''; do
  [[ -n "$(provider_problem <<<"$tree")" ]] || fail "self-test: a tree with ring, without aws_lc_rs or without rustls was accepted"
done
[[ $failed -eq 0 ]] || exit 1

for target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu x86_64-pc-windows-msvc; do
  if ! (cd rust && cargo tree --workspace --locked --target "$target" -e features --prefix none) >"$work/tree"; then
    fail "cargo tree failed for $target"
    continue
  fi
  problem="$(provider_problem <"$work/tree")"
  [[ -z "$problem" ]] || fail "$target: $problem"
done

checked=0
for dir in rust/golden/*/; do
  [[ -d "$dir" ]] || continue
  dir="${dir%/}"
  name="${dir##*/}"
  checked=$((checked + 1))
  echo "== $name"

  if [[ ! -f "$dir/golden.txt" ]]; then
    fail "$name: $dir/golden.txt is missing"
    continue
  fi

  crate="rust/crates/noxa-$name"
  if [[ ! -f "$crate/tests/golden.rs" ]]; then
    fail "$name: no Rust test reads the golden file ($crate/tests/golden.rs is missing)"
    continue
  fi
  if ! (cd rust && cargo test --locked -p "noxa-$name" --test golden -- --nocapture) >"$work/test" 2>&1; then
    tail -n 30 "$work/test"
    fail "$name: the test golden of noxa-$name fails"
    continue
  fi
  echo "golden: ok."
done
[[ $checked -gt 0 ]] || fail "no rust/golden/<unit>/ folder found"
exit "$failed"
