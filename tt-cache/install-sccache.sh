#!/usr/bin/env bash
# Install the pinned sccache (0.21.0) into ${TT_CACHE_TOOLS_DIR:-~/.cache/tt-cache/bin}, sha256-verified.
# Prints the install dir on success; exits 1 on any failure (callers treat that as "no sccache").
set +x
set -uo pipefail
VERSION=0.21.0
DEST=${TT_CACHE_TOOLS_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/tt-cache/bin}
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)  T=x86_64-unknown-linux-musl;  SHA=178e37c0b0d48f8f95f72b6ea9e1f2c1327be93822dc98de36d25c851dc65c80 ;;
  Linux-aarch64) T=aarch64-unknown-linux-musl; SHA=3665b29aa28a6bf40eb13cbc559a0597822d3cf6c868015de1dacd8372266918 ;;
  Darwin-x86_64) T=x86_64-apple-darwin;        SHA=6147262d206bc0ab3ceff0bae4abdcbc22e9e0ff9993aea1f1d56217b84157de ;;
  Darwin-arm64)  T=aarch64-apple-darwin;       SHA=64d017986906adbec6cadbae46d3c43ede9ce9a330c5a79fc4f00aaa80abecb1 ;;
  *) echo "install-sccache: unsupported platform $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac
if [ -x "$DEST/sccache" ] && [ "$("$DEST/sccache" --version 2>/dev/null | awk '{print $2}')" = "$VERSION" ]; then echo "$DEST"; exit 0; fi
URL=${TT_CACHE_SCCACHE_URL:-https://github.com/mozilla/sccache/releases/download/v$VERSION/sccache-v$VERSION-$T.tar.gz}
W=$(mktemp -d "${TMPDIR:-/tmp}/tt-sccache.XXXXXX") || exit 1
trap 'rm -rf "${W:?}"' EXIT
curl -fsSL --connect-timeout 5 --speed-limit 51200 --speed-time 10 --max-time 120 -o "$W/s.tgz" "$URL" || { echo "install-sccache: download failed" >&2; exit 1; }
GOT=$( (sha256sum "$W/s.tgz" 2>/dev/null || shasum -a 256 "$W/s.tgz") | cut -d' ' -f1)
[ "$GOT" = "$SHA" ] || { echo "install-sccache: sha256 mismatch (got ${GOT:0:12}, want ${SHA:0:12}); refusing" >&2; exit 1; }
tar -xzf "$W/s.tgz" -C "$W" --strip-components=1 "sccache-v$VERSION-$T/sccache" "sccache-v$VERSION-$T/LICENSE" || exit 1
mkdir -p "$DEST" && install -m 644 "$W/LICENSE" "$DEST/sccache.LICENSE" && install -m 755 "$W/sccache" "$DEST/sccache.new" && mv -f "$DEST/sccache.new" "$DEST/sccache" || exit 1
echo "$DEST"
