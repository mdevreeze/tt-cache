#!/usr/bin/env bash
# Runs inside the consumer container that smoke.sh starts.  $1 = the package.
set -euo pipefail
die() { echo "smoke: FAIL: $*" >&2; exit 1; }

! command -v cargo >/dev/null && ! command -v rustc >/dev/null || die "this consumer has a Rust toolchain"
[ "$(dotnet --list-sdks | grep -vc '^10\.')" = 0 ] || die "this consumer has an SDK other than .NET 10"
echo "smoke: $(. /etc/os-release && echo "$PRETTY_NAME"), $(ldd --version | head -n 1), SDK $(dotnet --version)"
! command -v python3 >/dev/null || die "this consumer has Python, which tt-cache must not need"

! command -v pnpm >/dev/null || die "this consumer has pnpm, which only JavaScript projects need"

export TT_CACHE_DOWNLOAD_URL=file:///pkg
sh /install.sh > /tmp/install.log 2>&1 && sh /install.sh >> /tmp/install.log 2>&1 || { cat /tmp/install.log >&2; die "install.sh, and once more as an update"; }
grep -q 'is not in your PATH' /tmp/install.log || die "install.sh does not say what is left to do"
(mkdir /tmp/damaged && cp /pkg/* /tmp/damaged && echo x >> "/tmp/damaged/${1##*/}")
! TT_CACHE_DOWNLOAD_URL=file:///tmp/damaged sh /install.sh > /tmp/install.log 2>&1 && grep -q 'wrong SHA-256' /tmp/install.log || die "a damaged download was installed"
unset TT_CACHE_DOWNLOAD_URL
tt=$(cd "$(dirname "$(readlink -f ~/.local/bin/tt-cache)")/.." && pwd)
[ "$(ls -A ~/.local/share/tt-cache)" = "${tt##*/}" ] || die "install.sh left something behind"
~/.local/bin/tt-cache version
[ -x "$tt/libexec/sccache" ] || die "the package has no sccache"
chmod -R a-w "$tt"                                        # tt-cache never writes into its install
bundle=$tt/tt-dotnet/prebuilt/x86_64-linux
[ -f "$bundle/libtt_dncache_native.so" ] && [ -f "$bundle/tt-dncache-native.json" ] || die "the package has no bundled library"
"$tt/libexec/tt-cache" service env || die "the bundled program does not run"
grep -q '^  aws-lc-sys ' "$tt/THIRD-PARTY-NOTICES.txt" && grep -q '^  ring ' "$tt/THIRD-PARTY-NOTICES.txt" && [ -s "$tt/THIRD-PARTY-LICENSES/rust-std/COPYRIGHT-library.html" ] \
  || die "the package has no third-party notices"
# tt-cache has to find the bundled library by itself
unset TT_CACHE_DNCACHE_NATIVE_DIR TT_CACHE_DNCACHE_NATIVE XDG_CACHE_HOME
export CI=true DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 TT_CACHE_STORAGE_FILE=/nonexistent

mkdir -p /tmp/repo/Lib /tmp/repo/App && cd /tmp/repo
project='<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup>'
echo "$project</Project>" > Lib/Lib.csproj
echo 'namespace Lib; public static class Greeting { public static string Text => "from the packaged tt-cache"; }' > Lib/Greeting.cs
cat > App/App.csproj <<EOF
${project/<\/PropertyGroup>/<OutputType>Exe<\/OutputType><\/PropertyGroup>}
  <ItemGroup><ProjectReference Include="../Lib/Lib.csproj" /></ItemGroup></Project>
EOF
echo 'System.Console.WriteLine(Lib.Greeting.Text);' > App/Program.cs
echo '<Solution><Project Path="Lib/Lib.csproj" /><Project Path="App/App.csproj" /></Solution>' > All.slnx
printf '[dotnet]\nsolution = "All.slnx"\n' > turboturbo.toml
printf 'bin/\nobj/\n' > .gitignore
# MSBuild's own log says whether the task loaded the library (tt-cache's output only says that it handed one over)
echo '-flp:logfile=/tmp/msbuild.log;verbosity=normal' > Directory.Build.rsp
export GIT_AUTHOR_NAME=smoke GIT_AUTHOR_EMAIL=smoke@example.invalid GIT_COMMITTER_NAME=smoke GIT_COMMITTER_EMAIL=smoke@example.invalid
git init -q -b main && git add -A && git commit -qm fixture

stats() { "$tt/bin/tt-cache" dotnet counts .; }
run() {                                                    # <name> [turbo args]
  local name=$1; shift
  rm -rf /tmp/msbuild.log Lib/bin Lib/obj App/bin App/obj      # as on a fresh agent; tt-cache's entries stay
  "$tt/bin/tt-cache" run build "$@" > "/tmp/$name.log" 2>&1 || { cat "/tmp/$name.log" >&2; die "$name: tt-cache run"; }
  echo "smoke: $name: $(stats)"
}
expect() {                                                 # <name> <JavaScript condition over the stats s>
  stats | node -e 'const s = JSON.parse(require("fs").readFileSync(0)); process.exit(('"$2"') ? 0 : 1)' \
    || { cat "/tmp/$1.log" >&2; die "$1: expected $2"; }
}
loaded() { grep -q 'tt-cache compile cache: native code loaded' /tmp/msbuild.log; }
app() { [ "$(dotnet "$(find App/bin -name App.dll | head -n 1)")" = 'from the packaged tt-cache' ] || die "$1: the built app"; }

run first                                                  # it also sets up the repository
grep -q 'tt-cache: set up this repository: 1 projects' /tmp/first.log || die "first: the repository was not set up"
grep -q 'native code)' /tmp/first.log && loaded || { cat /tmp/first.log >&2; die "first: the native library was not used"; }
expect first 's["misses"] === 2 && s["saved"] === 2 && !s["errors"].length'
app first
! grep -q 'cache service is not built' /tmp/first.log || die "first: tt-cache did not find its bundled program"

# --force: turbo runs the solution build again instead of restoring the whole task
run second --force
loaded || die "second: the native library was not loaded"
expect second 's["hits"] === 2 && s["compiles"] === 0 && !s["errors"].length'
app second

for built in "$HOME"/.cache/turboturbo/{dnnative,dncache}; do
  [ ! -e "$built" ] || die "something was built on this consumer that is in the package ($built)"
done
[ ! -e .turboturbo/node_modules ] || die "Turborepo was installed, although it is in the package"

# an explicit directory replaces the bundled library, also one that holds none
TT_CACHE_DNCACHE_NATIVE_DIR=/nonexistent run override --force
! loaded || die "override: the bundled library was loaded although TT_CACHE_DNCACHE_NATIVE_DIR names another directory"
expect override 's["hits"] === 2 && s["compiles"] === 0 && !s["errors"].length'
app override

# the control: the managed code reads the entries the library wrote
TT_CACHE_DNCACHE_NATIVE=0 run managed --force
! loaded || die "managed: the library was loaded with TT_CACHE_DNCACHE_NATIVE=0"
expect managed 's["hits"] === 2 && s["compiles"] === 0 && !s["errors"].length'
app managed
echo "smoke: PASS"
