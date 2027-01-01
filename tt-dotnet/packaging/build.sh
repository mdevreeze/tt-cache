#!/usr/bin/env bash
# Builds the package from one commit's files, for the system that it runs on: $SRC (read only) -> $OUT/<package>.tar.gz. package.sh starts it, on Linux
# in the build container and on macOS directly. Everything else that it writes is in $WORK.
set -euo pipefail

case $(uname -sm) in
  'Linux x86_64') platform=x86_64-linux rust_host=x86_64-unknown-linux-gnu library=libtt_dncache_native.so dotnet_host=linux-x64
    py=/opt/python/cp312-cp312/bin/python3 ;;
  'Darwin arm64') platform=aarch64-macos rust_host=aarch64-apple-darwin library=libtt_dncache_native.dylib dotnet_host=osx-arm64
    py=/usr/bin/python3 ;;
  *) echo "build.sh: no package for $(uname -sm)" >&2; exit 2 ;;
esac
check() { # <256 or 512> <checksum> <file>
  local found; found=$(if command -v sha256sum >/dev/null; then "sha$1sum" "$3"; else shasum -a "$1" "$3"; fi)
  [ "${found%% *}" = "$2" ] || { echo "build.sh: another checksum than expected: $3" >&2; exit 1; }
}

export LC_ALL=C HOME=$WORK/home CARGO_HOME=$WORK/cargo RUSTUP_HOME=$WORK/rustup
mkdir -p "$HOME"

curl -fsSL --retry 3 -o "$WORK/rustup-init" "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/$rust_host/rustup-init"
check 256 "$RUSTUP_SHA256" "$WORK/rustup-init"
chmod +x "$WORK/rustup-init"
"$WORK/rustup-init" -q -y --no-modify-path --profile minimal --default-toolchain "$RUST_VERSION" > /dev/null   # errors: stderr
export PATH=$CARGO_HOME/bin:$PATH RUSTUP_TOOLCHAIN=$RUST_VERSION
# no build path in the library
export RUSTFLAGS="--remap-path-prefix=$CARGO_HOME=/cargo --remap-path-prefix=$SRC=/tt"

cargo fetch --quiet --locked --manifest-path "$SRC/crates/Cargo.toml"
cargo build --release --locked --offline --manifest-path "$SRC/crates/Cargo.toml" --target-dir "$WORK/program"
program=$WORK/program/release/tt-cache
# the program builds the library with --locked and writes the stamp: it alone decides what the ABI and the source identity are
cargo fetch --quiet --locked --manifest-path "$SRC/tt-dotnet/native/Cargo.toml"
TT_CACHE_HOME=$SRC "$program" dotnet build-library "$WORK/native"
lib=$WORK/native/$library

if [ "$platform" = aarch64-macos ]; then
  needs="macOS $MACOSX_DEPLOYMENT_TARGET"
  # only what is in every macOS
  for file in "$lib" "$program"; do
    ! otool -L "$file" | tail -n +2 | awk '{ print $1 }' | grep -vE "^(/usr/lib/|/System/)|/$library\$" \
      || { echo "build.sh: $file needs a library that macOS does not have" >&2; exit 1; }
  done
else
  # every version counts, the weak ones too: with a weak statx@GLIBC_2.28 the library fails an immediate-binding load on glibc 2.27
  glibc=$(objdump -T "$lib" "$program" | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sed 's/GLIBC_//' | sort -uV | tail -n 1)
  [ -n "$glibc" ] && [ "$(printf '%s\n%s\n' "$glibc" "$GLIBC_MAX" | sort -V | tail -n 1)" = "$GLIBC_MAX" ] \
    || { echo "build.sh: the package needs glibc ${glibc:-?}, newer than $GLIBC_MAX" >&2; exit 1; }
  needs="glibc $glibc"
fi

name=tt-cache
root=$WORK/stage/$name
bundle=$root/tt-dotnet/prebuilt/$platform
mkdir -p "$root"
mkdir "$root/libexec"
cp "$program" "$root/libexec/tt-cache"
cp -R "$SRC"/bin "$SRC"/tt-gen "$SRC"/tt-cache "$SRC"/tt-dotnet "$SRC"/LICENSE "$root/"
# tt-dotnet/native stays: its sources are what the stamp is checked against, on every run
rm -rf "$root"/tt-{gen,cache,dotnet}/test "$root/tt-dotnet/packaging"
find "$root" -name AGENTS.md -delete
mkdir -p "$bundle"
cp "$lib" "$WORK/native/tt-dncache-native.json" "$bundle/"

# the MSBuild task, by the oldest SDK that the package is for. .NET loads it in newer ones too
curl -fsSL --retry 3 -o "$WORK/dotnet.tar.gz" "https://builds.dotnet.microsoft.com/dotnet/Sdk/$DOTNET_VERSION/dotnet-sdk-$DOTNET_VERSION-$dotnet_host.tar.gz"
check 512 "$DOTNET_SHA512" "$WORK/dotnet.tar.gz"
mkdir "$WORK/dotnet" && tar -xzf "$WORK/dotnet.tar.gz" -C "$WORK/dotnet"
(cd "$WORK/dotnet" && PATH=$WORK/dotnet:$PATH DOTNET_NOLOGO=1 DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_SYSTEM_GLOBALIZATION_INVARIANT=1 "$root/bin/tt-cache" dotnet bundle-task)
find "$root/tt-dotnet/prebuilt/msbuild" -name .lock -delete
"$root/tt-cache/install-turbo.sh"
TT_CACHE_TOOLS_DIR=$root/libexec "$root/tt-cache/install-sccache.sh"

# the licenses of what is linked into the library and the program, from the sources and the toolchain that just built it
"$py" -B -I "$NOTICES" "$root" "$SRC/tt-dotnet/native/Cargo.toml" "$SRC/crates/tt-cache/Cargo.toml"

# the check tt-cache itself makes before it loads the library, from the packaged files
"$root/bin/tt-cache" dotnet check-library "$bundle"

NEEDS=$needs "$py" -B -I - "$bundle/tt-dncache-native.json" > "$root/PACKAGE.json" <<'PY'
import json, os, sys
stamp = json.load(open(sys.argv[1]))
print(json.dumps({"version": os.environ["TT_CACHE_VERSION"], "commit": os.environ["TT_CACHE_COMMIT"], "native": stamp, "needs": os.environ["NEEDS"],
                  "rust": os.environ["RUST_VERSION"], "build_image": os.environ["BUILD_IMAGE"]}, indent=2))
PY
cat "$root/PACKAGE.json" >&2

# one order, one time, one owner and fixed modes: the same commit gives the same bytes
chmod -R u=rwX,go=rX "$root"
file=$name-$platform.tar.gz
cd "$WORK/stage"
if [ "$platform" = aarch64-macos ]; then
  find "$name" -exec touch -h -t "$(date -r "$SOURCE_DATE_EPOCH" +%Y%m%d%H%M.%S)" {} +
  # no files that only a Mac understands
  find "$name" | sort | COPYFILE_DISABLE=1 tar --format ustar --no-xattrs --uid 0 --gid 0 --uname '' --gname '' --no-recursion -cf - -T -
else
  tar --sort=name --format=gnu --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner -cf - "$name"
fi | gzip -n -9 > "$OUT/$file"
cd "$OUT" && if [ "$platform" = aarch64-macos ]; then shasum -a 256 "$file"; else sha256sum "$file"; fi > "$file.sha256"
