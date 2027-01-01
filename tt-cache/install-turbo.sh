#!/usr/bin/env bash
# Puts the pinned Turborepo next to tt-cache, sha256-verified. A run then starts it from there, and installs nothing into .turboturbo/.
#   install-turbo.sh [folder]        (default: libexec/ of this tt-cache)
# Prints the program on success; exits 1 on any failure. Without it, `tt-cache run` installs Turborepo with pnpm.
set -uo pipefail
VERSION=2.11.13        # TURBO in crates/tt-cache-generate/src/render.rs
DEST=${1:-$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/.." && pwd)/libexec}
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)  T=linux-64;    SHA=cbbe20a8f75bf46aceb4c0e717e72dd35556c34480fe70ff3320df3cd8df17e1 ;;
  Linux-aarch64) T=linux-arm64; SHA=a5f877196a0898ed5b5608bc356c594d144cfab8d7de398dc8ef690ae2e78b2d ;;
  Darwin-arm64)  T=darwin-arm64; SHA=62794f247fa7b9e1744387e40d79a5fc2a52ab4c221aaebe268ebf5d017139d4 ;;
  *) echo "install-turbo: unsupported platform $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac
PROGRAM=$DEST/turbo-$VERSION
if [ -x "$PROGRAM" ]; then echo "$PROGRAM"; exit 0; fi
W=$(mktemp -d "${TMPDIR:-/tmp}/tt-turbo.XXXXXX") || exit 1
trap 'rm -rf "${W:?}"' EXIT
curl -fsSL --retry 3 --connect-timeout 5 --speed-limit 51200 --speed-time 10 --max-time 120 -o "$W/turbo.tgz" "https://registry.npmjs.org/@turbo/$T/-/$T-$VERSION.tgz" \
  || { echo "install-turbo: download failed" >&2; exit 1; }
GOT=$( (sha256sum "$W/turbo.tgz" 2>/dev/null || shasum -a 256 "$W/turbo.tgz") | cut -d' ' -f1)
[ "$GOT" = "$SHA" ] || { echo "install-turbo: sha256 mismatch; refusing" >&2; exit 1; }
tar -xzf "$W/turbo.tgz" -C "$W" --strip-components=1 || exit 1
mkdir -p "$DEST" && install -m 644 "$W/LICENSE" "$PROGRAM.LICENSE" && install -m 755 "$W/bin/turbo" "$PROGRAM.new" && mv -f "$PROGRAM.new" "$PROGRAM" || exit 1
echo "$PROGRAM"
