#!/usr/bin/env bash
# Run the full scenario bench on .NET 9 (system or mise), 10 and 11 via mise, one after another.
# usage: bench-all.sh WORKDIR   -> WORKDIR/bench-net{9,10,11}.md
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); out=${1:?workdir}; mkdir -p "$out"
run() {  # sdk tfm solution
  local d="$out/sln-$2"; rm -rf "$d"
  mise exec "dotnet@$1" -- python3 "$here/scenarios.py" init "$d" --tfm "$2" --solution "$3"
  mise exec "dotnet@$1" -- python3 "$here/scenarios.py" bench "$d" > "$out/bench-$2.md" 2>&1
}
run 9 net9.0 sln
run 10 net10.0 slnx
run 11 net11.0 slnx
