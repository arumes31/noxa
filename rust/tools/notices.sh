#!/bin/sh
# Writes the licence notices of all third-party crates in a binary to a file:
#   notices.sh <package> <output file> <target>...
# Runs in every build that ships something, so there is no file to keep current.
# It needs only the manifests and Cargo.lock.
# It fails when a crate's licence is not in about.toml or cannot be found out.
set -eu
package=$1 out=$2
shift 2

version=0.9.3
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) host=x86_64-unknown-linux-musl sum=3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4 ;;
  Linux-aarch64) host=aarch64-unknown-linux-musl sum=eb4d9ff6ebd2518152a8308729431a04b3836e71d2bd5ead7aea69f91a71162e ;;
  MINGW*-x86_64 | MSYS*-x86_64) host=x86_64-pc-windows-msvc sum=9e2942533ef1c592c4a70bdb384cae1550a3f5fc9ae40379b6662e3d2f16fe02 ;;
  *) echo "no cargo-about for this system" >&2; exit 1 ;;
esac
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
curl --fail --silent --show-error --location --retry 3 -o "$work/about.tar.gz" \
  "https://github.com/EmbarkStudios/cargo-about/releases/download/$version/cargo-about-$version-$host.tar.gz"
echo "$sum  $work/about.tar.gz" | sha256sum -c - >&2
tar -xzf "$work/about.tar.gz" -C "$work" --strip-components=1

rust=$(cd "$(dirname "$0")/.." && pwd)
for target; do set -- "$@" --target "$target"; shift; done
mkdir -p "$(dirname "$out")"
out=$(cd "$(dirname "$out")" && pwd)/$(basename "$out")
cd "$rust"
cargo fetch --locked
# Offline: the result depends on Cargo.lock only, not on what the network says.
"$work/cargo-about" generate --frozen --fail -c tools/notices/about.toml "$@" \
  -m "crates/$package/Cargo.toml" -o "$work/notices.txt" tools/notices/notices.hbs

part() {
  printf '%s\n%s\n%s\n\n' ====================================================================== \
    "$1" ======================================================================
  cat "$2"
  echo
}

# cargo-about does not know NOTICE files, nor licence files that hold several
# licences: for those it prints a standard text without the copyright lines.
sed -n 's/^  \([A-Za-z0-9_-]*\) \([0-9][^ ]*\)$/\1-\2/p' "$work/notices.txt" | tr -d '\r' | sort -u > "$work/crates"
{
  part "Rust standard library" tools/notices/rust-std.txt
  part "musl libc (Linux programs; its mathematics also in the Rust standard library)" tools/notices/musl.txt
  while read -r crate; do
    for file in "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"$crate"/*; do
      case "$crate/${file##*/}" in
        */NOTICE* | aws-lc-*/LICENSE | dpi-*/LICENSE-LIBM-MIT) part "$crate: ${file##*/}" "$file" ;;
      esac
    done
  done < "$work/crates"
} > "$work/more.txt"
# Every shipped program has it; without it the search above has gone wrong.
grep -q '^aws-lc-sys-.*: LICENSE' "$work/more.txt"
cat "$work/notices.txt" "$work/more.txt" > "$out"
echo "$out: $(wc -l < "$work/crates") crates" >&2
