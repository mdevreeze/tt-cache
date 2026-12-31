#!/bin/sh
# Installs or updates tt-cache for this user:
#   curl -fsSL https://raw.githubusercontent.com/mdevreeze/tt-cache/main/install.sh | sh
# Downloads a release, checks its SHA-256, and puts it in its own folder with one link in the PATH. It needs no root, and changes nothing else.
#   TT_CACHE_VERSION       a release, such as v0.1.42. The default is the latest
#   TT_CACHE_INSTALL_DIR   where the versions go (~/.local/share/tt-cache)
#   TT_CACHE_BIN_DIR       where the link goes (~/.local/bin)
#   TT_CACHE_DOWNLOAD_URL  a folder with the two files of a release, instead of GitHub
# To remove tt-cache, delete these: ~/.local/share/tt-cache, ~/.local/bin/tt-cache, ~/.config/turboturbo and ~/.cache/turboturbo.
set -eu

fail() { echo "tt-cache install: $*" >&2; exit 1; }

main() {
  package=tt-cache-x86_64-linux.tar.gz
  system="$(uname -s)-$(uname -m)"
  case $system in
    Linux-x86_64) ;;
    Darwin-*) fail "macOS is not supported. tt-cache works in Linux on x86_64, also in a container or virtual machine" ;;
    *) fail "$system is not supported, only Linux on x86_64" ;;
  esac
  libc=$(getconf GNU_LIBC_VERSION 2>/dev/null) || fail "this Linux has no glibc (Alpine?), which tt-cache needs"
  libc=${libc#glibc }
  [ "$(printf '%s\n2.28\n' "$libc" | sort -V | head -n 1)" = 2.28 ] || fail "glibc $libc is too old: tt-cache needs 2.28 or later"
  for tool in bash git curl tar gzip sha256sum; do
    command -v "$tool" >/dev/null || fail "$tool is missing: install it first"
  done

  root=${TT_CACHE_INSTALL_DIR:-$HOME/.local/share/tt-cache}
  bin=${TT_CACHE_BIN_DIR:-$HOME/.local/bin}
  releases=https://github.com/mdevreeze/tt-cache/releases
  if [ -n "${TT_CACHE_DOWNLOAD_URL:-}" ]; then url=$TT_CACHE_DOWNLOAD_URL
  elif [ -n "${TT_CACHE_VERSION:-}" ]; then url=$releases/download/$TT_CACHE_VERSION
  else url=$releases/latest/download; fi

  mkdir -p "$root" "$bin"
  work=$(mktemp -d "$root/.install.XXXXXX")          # on the same disk, so that the last step is a rename
  trap 'rm -rf "$work"' EXIT
  trap 'exit 1' HUP INT TERM
  echo "tt-cache install: downloading $url/$package" >&2
  for file in "$package" "$package.sha256"; do
    curl -fsSL --retry 3 --connect-timeout 10 -o "$work/$file" "$url/$file" || fail "cannot download $url/$file"
  done
  (cd "$work" && sha256sum -c "$package.sha256" >/dev/null 2>&1) || fail "the download is damaged: wrong SHA-256"
  tar -xzf "$work/$package" -C "$work"

  version=$(sed -n 's/^  "version": "\([A-Za-z0-9._-]*\)".*/\1/p' "$work/tt-cache/PACKAGE.json")
  [ -n "$version" ] || fail "the package does not say its version"
  "$work/tt-cache/bin/tt-cache" version >/dev/null || fail "the program does not run on this machine"
  # a version that is there already can be in use, and has the same files
  [ -d "$root/$version" ] || mv "$work/tt-cache" "$root/$version"
  ln -s "$root/$version/bin/tt-cache" "$work/link"
  mv -f "$work/link" "$bin/tt-cache"

  echo "tt-cache $version is installed: $bin/tt-cache"
  case :$PATH: in
    *":$bin:"*) echo "Start with 'tt-cache run build' in a repository." ;;
    *) echo "$bin is not in your PATH. Add this line to the settings of your shell, such as ~/.bashrc:"
       echo "  export PATH=\"$bin:\$PATH\"" ;;
  esac
}

main       # at the end: half a download does nothing
