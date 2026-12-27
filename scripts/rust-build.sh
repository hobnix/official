#!/usr/bin/env bash
# Builds the Rust crates of this repository as static musl programs and proves the build is reproducible.
#   scripts/rust-build.sh [--out DIR] [--install] [<crate folder>...]
# Crate folder = a folder with a Cargo.toml: extensions/<name> or capabilities/<name> (the crate of a package) or examples/<name>. No folder
# given = all of them (`binary-check.py crates`).
# Each crate is built TWICE, in two different target folders, and the sha256 of both programs must be equal (--locked, SOURCE_DATE_EPOCH, remapped paths).
# C code (ring, SQLite ...) is compiled by the nixpkgs compiler that c-compiler.toml pins, and rust-lld of the toolchain links: no compiler or linker
# of the machine reaches a program (hobnix/core#1389). Never link that compiler's C objects with another `cc`: a SQLite built so segfaulted.
# Each crate is then RUN: its tests are built for musl with the same compiler and linker, and the program is started with no input. A failing
# test or a program that a signal ends (or that does not end) is refused. The run reaches only the C code that a test or the start reaches.
# The program lands in DIR/<crate folder>/<bin name> (default DIR=built). --install copies it to the path the [[binary]] table of the package
# names, sets the executable bit and writes the sha256 into package.toml: the step of the release preparation, never of a feature pull request.
# Needs: cargo with the target x86_64-unknown-linux-musl (rust-toolchain.toml installs it), nix, python3 (3.11+).
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
cd "$here"
out=built; install=0; crates=()
while [ $# -gt 0 ]; do
  case $1 in
    --out) out=$2; shift 2 ;;
    --install) install=1; shift ;;
    -h|--help) sed -n '2,14p' "$0"; exit 0 ;;
    *) crates+=("${1%/}"); shift ;;
  esac
done
if [ ${#crates[@]} -eq 0 ]; then
  found=$(python3 -I scripts/binary-check.py crates)
  for f in $found; do crates+=("$f"); done
fi
if [ ${#crates[@]} -eq 0 ]; then echo "no Rust crate in this repository: nothing to build"; exit 0; fi

target=x86_64-unknown-linux-musl
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-1700000000}   # fixed: the build must not depend on the day it runs
export CARGO_INCREMENTAL=0
python3 -I scripts/binary-check.py toolchain --rustc "$(rustc --version)" || exit 1   # the compiler must be the one rust-toolchain.toml pins
sysroot=$(rustc --print sysroot)
cargo_home=${CARGO_HOME:-$HOME/.cargo}

# the pinned C compiler; the flags of the machine must not reach it
command -v nix-build >/dev/null || { echo "nix is needed: the C compiler is the one c-compiler.toml pins" >&2; exit 1; }
pin() { python3 -I -c 'import sys,tomllib; print(tomllib.load(open("c-compiler.toml","rb"))[sys.argv[1]])' "$1"; }
rev=$(pin rev); sum=$(pin sha256)
[[ $rev =~ ^[0-9a-f]{40}$ && $sum =~ ^sha256-[A-Za-z0-9+/]{43}=$ ]] || { echo "c-compiler.toml: rev or sha256 is malformed" >&2; exit 1; }
cc_out=$(nix-build --no-out-link -E "
  let src = builtins.fetchTarball { url = \"https://github.com/NixOS/nixpkgs/archive/$rev.tar.gz\"; sha256 = \"$sum\"; };
  in (import src { config = { }; overlays = [ ]; }).pkgsCross.musl64.stdenv.cc")
cc=$cc_out/bin/x86_64-unknown-linux-musl-gcc
[ -x "$cc" ] || { echo "no C compiler at $cc" >&2; exit 1; }
unset CC CFLAGS AR TARGET_CC TARGET_CFLAGS TARGET_AR HOST_CC
export CC_x86_64_unknown_linux_musl=$cc AR_x86_64_unknown_linux_musl=${cc%gcc}ar
export CFLAGS_x86_64_unknown_linux_musl="-ffile-prefix-map=$here=/src -ffile-prefix-map=$cargo_home=/cargo"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
echo "C compiler: $($cc --version | head -n1) (nixpkgs ${rev:0:12}), linker: rust-lld"

hash_of() { python3 -I -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$1"; }
bin_name() {   # the name of the first [[bin]] (or the package name) of the crate
  python3 -I -c '
import sys, tomllib
c = tomllib.load(open(sys.argv[1], "rb"))
bins = c.get("bin", [])
print(bins[0]["name"] if bins else c["package"]["name"])' "$1/Cargo.toml"
}
cargo_musl() {   # cargo_musl <command> <crate folder> <target folder>: one release build for the target, everything of it pinned
  # strip = no symbols; remap = the paths of the checkout, the cargo home and the toolchain become fixed names
  RUSTFLAGS="-C strip=symbols -C target-feature=+crt-static --remap-path-prefix=$here=/src --remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$sysroot=/rust" \
    cargo "$1" --release --locked --target "$target" --manifest-path "$2/Cargo.toml" --target-dir "$3" >&2
}
build_once() {   # build_once <crate folder> <target folder>: prints the sha256 of the program
  cargo_musl build "$1" "$2"
  hash_of "$2/$target/release/$(bin_name "$1")"
}
run_check() {   # run_check <crate folder> <program>: the tests on musl, then the program itself with no input
  cargo_musl test "$1" "$tmp/t/$1" || { echo "FAIL $1: its tests fail when built for $target" >&2; return 1; }
  local rc=0
  (cd "$tmp" && timeout -k 5 20 "$2" </dev/null >/dev/null 2>&1) || rc=$?
  # 124 = still running after 20 s; above 124 = not startable or ended by a signal. A usage error of the program itself is fine here
  [ "$rc" -lt 124 ] || { echo "FAIL $1: the built program does not run (exit $rc)" >&2; return 1; }
}

bad=0
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
for crate in "${crates[@]}"; do
  [ -f "$crate/Cargo.toml" ] || { echo "$crate: no Cargo.toml" >&2; bad=1; continue; }
  name=$(bin_name "$crate")
  h1=$(build_once "$crate" "$tmp/a/$crate")
  h2=$(build_once "$crate" "$tmp/b/$crate")
  if [ "$h1" != "$h2" ]; then
    echo "FAIL $crate: not reproducible, two builds differ ($h1 / $h2)" >&2; bad=1; continue
  fi
  run_check "$crate" "$tmp/a/$crate/$target/release/$name" || { bad=1; continue; }
  mkdir -p "$out/$crate"
  cp "$tmp/a/$crate/$target/release/$name" "$out/$crate/$name"
  chmod 755 "$out/$crate/$name"
  echo "ok   $crate  $name  sha256 $h1"
  if [ $install -eq 1 ]; then python3 -I scripts/binary-check.py install "$crate" "$out/$crate/$name" || bad=1; fi
done
exit $bad
