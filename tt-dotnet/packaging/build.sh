#!/usr/bin/env bash
# Runs inside the build container that package.sh starts: /src (read only, one commit's files) -> /out/<package>.tar.gz.
set -euo pipefail

export LC_ALL=C HOME=/tmp/home CARGO_HOME=/tmp/cargo RUSTUP_HOME=/tmp/rustup
mkdir -p "$HOME"
py=/opt/python/cp312-cp312/bin/python3

curl -fsSL --retry 3 -o /tmp/rustup-init "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/x86_64-unknown-linux-gnu/rustup-init"
echo "$RUSTUP_SHA256  /tmp/rustup-init" | sha256sum -c --quiet
chmod +x /tmp/rustup-init
/tmp/rustup-init -q -y --no-modify-path --profile minimal --default-toolchain "$RUST_VERSION" > /dev/null   # errors: stderr
export PATH=$CARGO_HOME/bin:$PATH RUSTUP_TOOLCHAIN=$RUST_VERSION
# no build path of this container in the library
export RUSTFLAGS="--remap-path-prefix=$CARGO_HOME=/cargo --remap-path-prefix=/src=/tt"

cargo fetch --quiet --locked --manifest-path /src/crates/Cargo.toml
cargo build --release --locked --offline --manifest-path /src/crates/Cargo.toml --target-dir /tmp/program
program=/tmp/program/release/tt-cache
# the program builds the library with --locked and writes the stamp: it alone decides what the ABI and the source identity are
cargo fetch --quiet --locked --manifest-path /src/tt-dotnet/native/Cargo.toml
TT_CACHE_HOME=/src "$program" dotnet build-library /tmp/native
lib=/tmp/native/libtt_dncache_native.so

# every version counts, the weak ones too: with a weak statx@GLIBC_2.28 the library fails an immediate-binding load on glibc 2.27
glibc=$(objdump -T "$lib" "$program" | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sed 's/GLIBC_//' | sort -uV | tail -n 1)
[ -n "$glibc" ] && [ "$(printf '%s\n%s\n' "$glibc" "$GLIBC_MAX" | sort -V | tail -n 1)" = "$GLIBC_MAX" ] \
  || { echo "build.sh: the package needs glibc ${glibc:-?}, newer than $GLIBC_MAX" >&2; exit 1; }

name=tt-cache
root=/tmp/stage/$name
bundle=$root/tt-dotnet/prebuilt/$(uname -m)-linux
mkdir -p "$root"
mkdir "$root/libexec"
cp "$program" "$root/libexec/tt-cache"
cp -R /src/bin /src/tt-gen /src/tt-cache /src/tt-dotnet /src/LICENSE "$root/"
# tt-dotnet/native stays: its sources are what the stamp is checked against, on every run
rm -rf "$root"/tt-{gen,cache,dotnet}/test "$root/tt-dotnet/packaging"
find "$root" -name AGENTS.md -delete
mkdir -p "$bundle"
cp "$lib" /tmp/native/tt-dncache-native.json "$bundle/"

# the MSBuild task, by the oldest SDK that the package is for. .NET loads it in newer ones too
curl -fsSL --retry 3 -o /tmp/dotnet.tar.gz "https://builds.dotnet.microsoft.com/dotnet/Sdk/$DOTNET_VERSION/dotnet-sdk-$DOTNET_VERSION-linux-x64.tar.gz"
echo "$DOTNET_SHA512  /tmp/dotnet.tar.gz" | sha512sum -c --quiet
mkdir /tmp/dotnet && tar -xzf /tmp/dotnet.tar.gz -C /tmp/dotnet
(cd /tmp/dotnet && PATH=/tmp/dotnet:$PATH DOTNET_NOLOGO=1 DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_SYSTEM_GLOBALIZATION_INVARIANT=1 "$root/bin/tt-cache" dotnet bundle-task)
find "$root/tt-dotnet/prebuilt/msbuild" -name .lock -delete
"$root/tt-cache/install-turbo.sh"
TT_CACHE_TOOLS_DIR=$root/libexec "$root/tt-cache/install-sccache.sh"

# the licenses of what is linked into the library and the program, from the sources and the toolchain that just built it
"$py" -B -I /notices.py "$root" /src/tt-dotnet/native/Cargo.toml /src/crates/tt-cache/Cargo.toml

# the check tt-cache itself makes before it loads the library, from the packaged files
"$root/bin/tt-cache" dotnet check-library "$bundle"

GLIBC=$glibc "$py" -B -I - "$bundle/tt-dncache-native.json" > "$root/PACKAGE.json" <<'PY'
import json, os, sys
stamp = json.load(open(sys.argv[1]))
print(json.dumps({"version": os.environ["TT_CACHE_VERSION"], "commit": os.environ["TT_CACHE_COMMIT"], "native": stamp, "needs_glibc": os.environ["GLIBC"],
                  "rust": os.environ["RUST_VERSION"], "build_image": os.environ["BUILD_IMAGE"]}, indent=2))
PY
cat "$root/PACKAGE.json" >&2

# one order, one time, one owner and fixed modes: the same commit gives the same bytes
chmod -R u=rwX,go=rX "$root"
file=$name-x86_64-linux.tar.gz
tar --sort=name --format=gnu --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner -C /tmp/stage -cf - "$name" \
  | gzip -n -9 > "/out/$file"
cd /out && sha256sum "$file" > "$file.sha256"
