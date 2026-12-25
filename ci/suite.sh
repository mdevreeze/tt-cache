#!/usr/bin/env bash
# Runs a test suite of this repository through its own cache: Turborepo asks the tt-cache service, which reads and writes the shared storage.
#   suite.sh lookup <suite>     replay the result if the cache has it, else say so. Needs no test toolchain
#   suite.sh run <suite>        run the suite (or replay it) and store the result if it passed
# TT_CACHE_STORAGE_*: the storage and its key (tt-cache/README.md). Without them, or when the storage is down, the suite just runs.
# TT_CACHE_CI_SERVICE: the service program. TT_CACHE_CI_FRESH=true: ignore stored results and replace them.
set +x
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd) || exit 1
mode=${1:-} suite=${2:-}
[ $# = 2 ] && [[ $mode =~ ^(lookup|run)$ ]] || { sed -n '3,4p' "${BASH_SOURCE[0]}" >&2; exit 2; }
cd "$here" || exit 1
export TURBO_TELEMETRY_DISABLED=1 DO_NOT_TRACK=1 TURBO_NO_UPDATE_NOTIFIER=1
turbo() { ./node_modules/turbo/bin/turbo "$@"; }
output() { echo "$1" >> "${GITHUB_OUTPUT:-/dev/null}"; }
summary() { echo "- **$suite**${LABEL:+ ($LABEL)}: $1" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"; }

[ -x node_modules/turbo/bin/turbo ] || npm ci --no-fund --no-audit --loglevel=error || exit 1
service=${TT_CACHE_CI_SERVICE:-$here/../crates/target/release/tt-cache}
trap '[ -z "${TT_CACHE_TURBO_NAME:-}" ] || "$service" service stop >/dev/null 2>&1' EXIT
export TT_CACHE_WRITE=1       # counts only in a trusted CI run and with a key that may write
if [ -x "$service" ]; then eval "$(TT_CACHE_OWNER_PID=$$ "$service" service start)"
else echo "suite: no cache service at $service" >&2; fi
# Rust compiles, for the suite that has any worth caching
if [ "$suite" = rust ] && [ "$mode" = run ]; then
  # shellcheck source=../tt-cache/sccache.env.sh
  TT_CACHE_SCCACHE_AUTO_INSTALL=1 . "$here/../tt-cache/sccache.env.sh"
fi
# neither Turborepo nor a test gets the key
for v in "${!TT_CACHE_STORAGE_@}"; do unset "$v"; done
: "${TURBO_CACHE:=local:rw}"; export TURBO_CACHE

plan=$(mktemp) || exit 1
turbo run "$suite" --dry=json > "$plan" || { rm -f "$plan"; exit 1; }
hit=$(jq -r '.tasks[0].cache.status' "$plan")
[ "${TT_CACHE_CI_FRESH:-}" != true ] || hit=IGNORED
if [ "$mode" = lookup ]; then
  if [ "$hit" = HIT ] && turbo run "$suite" --output-logs=full; then
    output done=true; summary "replayed from the cache"
  else
    echo "suite: no stored result for $suite ($hit)"
  fi
  rm -f "$plan"
  exit 0
fi

# The suite sees only the files that its key covers. A file that turbo.json forgot then breaks the suite here, instead of changing later
# without a new run. In CI only: a developer's checkout is not touched.
if [ "${GITHUB_ACTIONS:-}" = true ]; then
  git -C .. ls-files | LC_ALL=C sort > "$plan.all"
  jq -r '.tasks[0].inputs | keys[]' "$plan" | sed 's,^\.\./\.\./,,; t; s,^\.\./,ci/,; t; s,^,ci/suites/,' | LC_ALL=C sort > "$plan.covered"
  (cd .. && LC_ALL=C comm -23 "$plan.all" "$plan.covered" | grep -v '^\.github/actions/' | xargs -r -d '\n' rm -f --)
fi
rm -f "$plan" "$plan.all" "$plan.covered"
force=(); [ "${TT_CACHE_CI_FRESH:-}" != true ] || force=(--force)
SECONDS=0
turbo run "$suite" --output-logs=full --log-order=stream "${force[@]}"; rc=$?
if [ "$rc" = 0 ]; then summary "ran in $SECONDS s"; else summary "failed after $SECONDS s"; fi
if [ "$suite" = rust ] && [ "${RUSTC_WRAPPER:-}" = sccache ]; then sccache --show-stats; sccache --stop-server >/dev/null 2>&1; fi
exit "$rc"
