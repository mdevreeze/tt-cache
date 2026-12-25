#!/usr/bin/env bash
# Restore every enabled package store (pnpm, uv, nuget) under ONE shared deadline, in parallel.
#   restore-stores.sh <repo root> <generated root>      prints the `export ...` lines of the restores that succeeded (to eval)
# TT_CACHE_STORE_RESTORE_BUDGET seconds (default 30, hard cap 30) bound the WHOLE phase: all restores start together and ONE group
# deadline kills whatever is still running, so three slow or dead stores cost <= budget (+1 s kill grace) in total, never 3 x.
# 0 means "skip the restores" (never "no timeout").  A restore that fails or times out exports nothing (local stores).
# TT_CACHE_STORE_SH overrides the store.sh used (tests).
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=old-names.sh
. "$HERE/old-names.sh"
ROOT=$1; GEN=$2
STORE=${TT_CACHE_STORE_SH:-$HERE/store.sh}
B=${TT_CACHE_STORE_RESTORE_BUDGET:-30}
case $B in '' | *[!0-9]*) B=30 ;; esac
B=$((10#$B))
[ "$B" -gt 30 ] && B=30
[ "$B" -eq 0 ] && exit 0                       # budget 0 = skip every store restore (timeout(1) would read 0 as "no limit")
mkdir -p "$GEN/state"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/tt-stores.XXXXXX") || exit 0
trap 'rm -rf "$tmp"' EXIT
cd "$ROOT" || exit 0
pids=()
for tool in pnpm uv nuget; do
  read -r -a locks <<<"$(python3 -I -c 'import json,sys;m=json.load(open(sys.argv[1]));print(*m["locks"][sys.argv[2]])' "$GEN/manifest.json" "$tool" 2>/dev/null)"
  [ ${#locks[@]} -gt 0 ] || continue
  ( timeout -k 1 "$B" "$STORE" restore "$tool" "${locks[@]}" >"$tmp/$tool.env" 2>>"$GEN/state/store-$tool.log"; echo $? >"$tmp/$tool.rc" ) &
  pids+=($!)
done
[ ${#pids[@]} -gt 0 ] || exit 0
# one group deadline: poll until every restore finished or the budget is spent, then stop the stragglers (each child also runs
# under its own `timeout`, so nothing outlives the group even if this loop were interrupted)
end=$((SECONDS + B))
while :; do
  alive=0
  for p in "${pids[@]}"; do kill -0 "$p" 2>/dev/null && alive=1; done
  [ "$alive" = 0 ] && break
  if [ "$SECONDS" -ge "$end" ]; then
    for p in "${pids[@]}"; do kill -TERM "$p" 2>/dev/null; done
    sleep 1
    for p in "${pids[@]}"; do kill -KILL "$p" 2>/dev/null; done
    break
  fi
  sleep 0.1
done
[ ${#pids[@]} -gt 0 ] && wait "${pids[@]}" 2>/dev/null
for tool in pnpm uv nuget; do
  [ "$(cat "$tmp/$tool.rc" 2>/dev/null)" = 0 ] && cat "$tmp/$tool.env"
done
exit 0
