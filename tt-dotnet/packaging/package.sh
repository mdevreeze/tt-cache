#!/usr/bin/env bash
# Build the install package of tt-cache: tt-cache's own files plus its Rust program, and the native library and the
# MSBuild task of the .NET compile cache, built from exactly those files. Turborepo is in it too.
# Needs git, and docker or podman on Linux. On a Mac with Apple silicon it builds the package for that, with the Xcode command line tools.
# Publishes nothing.  See README.md next to this script.
#   package.sh [--ref <commit>] [--version <name>] [--out <dir>] [--check-reproducible]
set -euo pipefail

# The launcher reads these pins as data from the selected commit's package.sh.
# Keep one literal assignment per line. Update README.md and rerun smoke.sh when changing them.
: <<'PINS'
BUILD_IMAGE=quay.io/pypa/manylinux_2_28_x86_64@sha256:70ef1f19865cfe172f19bc340a8937d119f29a00822803ae3f1880a6e5ae4de7  # 2026.12.19-1
RUST_VERSION=1.100.1
RUSTUP_VERSION=1.29.4
RUSTUP_SHA256=dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13          # rustup-init, x86_64-unknown-linux-gnu
RUSTUP_SHA256_MACOS=217d1f3386b158fa54c14e234bf59b060abfb955d511e2603e94ace0467796f8    # rustup-init, aarch64-apple-darwin
DOTNET_VERSION=10.0.116         # the oldest SDK that the MSBuild task of the package is for
DOTNET_SHA512=8b338a75393d4e3d1b0fbd9030dacfe6a4c6701c923f9734b92e8716bd44ca95dcf8c0e9278a4950b4295d51d2d1ce09009e9fbfdc5cbb3236f1e2a76b8f4e12   # dotnet-sdk, linux-x64
DOTNET_SHA512_MACOS=8f6a01049c7c03bc63c9f879493526974d0de5a40f55f2fbba00189bdeab2d8390a022a2756a744570e31056f81ae848f06e6217e7eba85c46c7a3dc255acbc4   # dotnet-sdk, osx-arm64
MACOS_MIN=14.0                  # the oldest macOS that the library and the program are for
GLIBC_MAX=2.28                  # the newest glibc symbol version the library and the program may refer to (the build image's own)
PINS

usage() { sed -n '2,6p' "${BASH_SOURCE[0]}" >&2; exit 2; }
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
case $(uname -sm) in 'Linux x86_64' | 'Darwin arm64') ;; *) echo "package.sh: no package for $(uname -sm)" >&2; exit 2 ;; esac

is_mac=''; [ "$(uname -s)" != Darwin ] || is_mac=1
if [ -z "$is_mac" ]; then
  engine=${CONTAINER_ENGINE:-}
  [ -n "$engine" ] || engine=$(command -v docker || command -v podman) || { echo "package.sh: needs docker or podman" >&2; exit 2; }
  # the container runs as the caller, so everything it writes to the mounts belongs to the caller
  user=(--user "$(id -u):$(id -g)")
  case $("$engine" --version) in podman*) user+=(--userns=keep-id) ;; esac
fi

work=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/tt-package.XXXXXX")" && pwd -P)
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
RUSTUP_SHA256=$(pin "RUSTUP_SHA256${is_mac:+_MACOS}" '^[0-9a-f]{64}$')
DOTNET_VERSION=$(pin DOTNET_VERSION '^[0-9]+\.[0-9]+\.[0-9]+$')
DOTNET_SHA512=$(pin "DOTNET_SHA512${is_mac:+_MACOS}" '^[0-9a-f]{128}$')
MACOS_MIN=$(pin MACOS_MIN '^[0-9]+\.[0-9]+$')
GLIBC_MAX=$(pin GLIBC_MAX '^[0-9]+\.[0-9]+$')

build() {                       # <output dir>
  mkdir "$1"
  local settings=(TT_CACHE_COMMIT="$commit" TT_CACHE_VERSION="$version" SOURCE_DATE_EPOCH="$epoch" RUST_VERSION="$RUST_VERSION" RUSTUP_VERSION="$RUSTUP_VERSION"
    RUSTUP_SHA256="$RUSTUP_SHA256" DOTNET_VERSION="$DOTNET_VERSION" DOTNET_SHA512="$DOTNET_SHA512")
  if [ -n "$is_mac" ]; then
    # one folder for every build: its path must make no difference, but a tool can put it somewhere
    rm -rf "$work/build" && mkdir "$work/build"
    env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin TMPDIR="$work/build" "${settings[@]}" MACOSX_DEPLOYMENT_TARGET="$MACOS_MIN" \
      BUILD_IMAGE="macOS $(sw_vers -productVersion), SDK $(xcrun --show-sdk-version)" \
      SRC="$work/src" OUT="$1" WORK="$work/build" NOTICES="$recipe/notices.py" bash "$recipe/build.sh"
    return
  fi
  "$engine" run --rm "${user[@]}" --security-opt label=disable \
    -v "$work/src:/src:ro" -v "$recipe/build.sh:/build.sh:ro" -v "$recipe/notices.py:/notices.py:ro" -v "$1:/out" \
    "${settings[@]/#/--env=}" --env=BUILD_IMAGE="$BUILD_IMAGE" --env=GLIBC_MAX="$GLIBC_MAX" \
    --env=SRC=/src --env=OUT=/out --env=WORK=/tmp --env=NOTICES=/notices.py "$BUILD_IMAGE" bash /build.sh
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
