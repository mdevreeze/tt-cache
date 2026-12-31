#!/usr/bin/env bash
# Build the install package of tt-cache: tt-cache's own files plus its Rust program, and the native library and the
# MSBuild task of the .NET compile cache, built from exactly those files. Turborepo is in it too.
# Needs git and docker or podman.  Publishes nothing.  See README.md next to this script.
#   package.sh [--ref <commit>] [--version <name>] [--out <dir>] [--check-reproducible]
set -euo pipefail

# The launcher reads these pins as data from the selected commit's package.sh.
# Keep one literal assignment per line. Update README.md and rerun smoke.sh when changing them.
: <<'PINS'
BUILD_IMAGE=quay.io/pypa/manylinux_2_28_x86_64@sha256:70ef1f19865cfe172f19bc340a8937d119f29a00822803ae3f1880a6e5ae4de7  # 2026.12.19-1
RUST_VERSION=1.100.1
RUSTUP_VERSION=1.29.4
RUSTUP_SHA256=dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13          # rustup-init, x86_64-unknown-linux-gnu
DOTNET_VERSION=10.0.116         # the oldest SDK that the MSBuild task of the package is for
DOTNET_SHA512=8b338a75393d4e3d1b0fbd9030dacfe6a4c6701c923f9734b92e8716bd44ca95dcf8c0e9278a4950b4295d51d2d1ce09009e9fbfdc5cbb3236f1e2a76b8f4e12   # dotnet-sdk, linux-x64
GLIBC_MAX=2.28                  # the newest glibc symbol version the library and the program may refer to (the build image's own)
PINS

usage() { sed -n '2,5p' "${BASH_SOURCE[0]}" >&2; exit 2; }
ref=HEAD version='' out='' twice=''
while [ $# -gt 0 ]; do
  case $1 in
    --ref) [ $# -ge 2 ] || usage; ref=$2; shift 2 ;;
    --version) [ $# -ge 2 ] || usage; version=$2; shift 2 ;;
    --out) [ $# -ge 2 ] || usage; out=$2; shift 2 ;;
    --check-reproducible) twice=1; shift ;;
    *) usage ;;
  esac
done

here=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
commit=$(git -C "$repo" rev-parse --verify "$ref^{commit}")
version=${version:-${commit:0:12}}
[[ $version =~ ^[A-Za-z0-9._-]+$ ]] || usage
epoch=$(git -C "$repo" show -s --format=%ct "$commit")
out=${out:-$PWD/dist}
[ "$(uname -m)" = x86_64 ] || { echo "package.sh: only x86_64 is supported (this is $(uname -m))" >&2; exit 2; }

engine=${CONTAINER_ENGINE:-}
[ -n "$engine" ] || engine=$(command -v docker || command -v podman) || { echo "package.sh: needs docker or podman" >&2; exit 2; }
# the container runs as the caller, so everything it writes to the mounts belongs to the caller
user=(--user "$(id -u):$(id -g)")
case $("$engine" --version) in podman*) user+=(--userns=keep-id) ;; esac

work=$(mktemp -d "${TMPDIR:-/tmp}/tt-package.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/src"
# committed files only: what is in the working tree does not reach the package
git -C "$repo" archive "$commit" bin crates tt-gen tt-cache tt-dotnet LICENSE | tar -x -C "$work/src"
recipe=$work/src/tt-dotnet/packaging
[ -f "$recipe/package.sh" ] && [ -f "$recipe/build.sh" ] \
  || { echo "package.sh: $commit has no packaging recipe" >&2; exit 1; }

pin() {                         # read one literal value before its optional comment
  local value
  value=$(sed -nE "s|^$1=([[:alnum:]./_:@-]+)([[:space:]]+#.*)?[[:space:]]*$|\\1|p" "$recipe/package.sh")
  [[ $value =~ $2 ]] || { echo "package.sh: $commit has no valid $1 pin" >&2; return 1; }
  printf '%s\n' "$value"
}
BUILD_IMAGE=$(pin BUILD_IMAGE '^[[:alnum:]./_:-]+@sha256:[0-9a-f]{64}$')
RUST_VERSION=$(pin RUST_VERSION '^[0-9]+\.[0-9]+\.[0-9]+$')
RUSTUP_VERSION=$(pin RUSTUP_VERSION '^[0-9]+\.[0-9]+\.[0-9]+$')
RUSTUP_SHA256=$(pin RUSTUP_SHA256 '^[0-9a-f]{64}$')
DOTNET_VERSION=$(pin DOTNET_VERSION '^[0-9]+\.[0-9]+\.[0-9]+$')
DOTNET_SHA512=$(pin DOTNET_SHA512 '^[0-9a-f]{128}$')
GLIBC_MAX=$(pin GLIBC_MAX '^[0-9]+\.[0-9]+$')

# Older versions of the recipe did not collect notices. When present, mount the selected revision's script.
notices=()
if [ -f "$recipe/notices.py" ]; then
  notices=(-v "$recipe/notices.py:/notices.py:ro")
fi

build() {                       # <output dir>
  mkdir "$1"
  "$engine" run --rm "${user[@]}" --security-opt label=disable \
    -v "$work/src:/src:ro" -v "$recipe/build.sh:/build.sh:ro" "${notices[@]}" -v "$1:/out" \
    -e TT_CACHE_COMMIT="$commit" -e TT_CACHE_VERSION="$version" -e SOURCE_DATE_EPOCH="$epoch" -e BUILD_IMAGE="$BUILD_IMAGE" -e GLIBC_MAX="$GLIBC_MAX" \
    -e RUST_VERSION="$RUST_VERSION" -e RUSTUP_VERSION="$RUSTUP_VERSION" -e RUSTUP_SHA256="$RUSTUP_SHA256" \
    -e DOTNET_VERSION="$DOTNET_VERSION" -e DOTNET_SHA512="$DOTNET_SHA512" \
    "$BUILD_IMAGE" bash /build.sh
}

build "$work/first"
if [ -n "$twice" ]; then
  build "$work/second"
  cmp "$work"/first/*.tar.gz "$work"/second/*.tar.gz || { echo "package.sh: two builds of $commit differ" >&2; exit 1; }
  echo "package.sh: two separate builds gave the same bytes" >&2
fi
mkdir -p "$out"
cp "$work"/first/*.tar.gz "$work"/first/*.tar.gz.sha256 "$out/"
(cd "$out" && cat "$work"/first/*.sha256)
