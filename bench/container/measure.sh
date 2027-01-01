#!/usr/bin/env bash
# Runs in a fresh container: checks that it is cold, takes the commit BENCH_COMMIT, then times each command. Usage: measure.sh <name=command>...
# With BENCH_AGAIN=1 the last command runs a second time, untimed, for the checksum time of a checkout that was built before.
# The last line of the output is `@@bench <json>`.
set -uo pipefail
. /opt/bench/caches.sh
cd /src
[ -z "${BENCH_COMMIT:-}" ] || git checkout -q --detach "$BENCH_COMMIT" || exit 92
again=${BENCH_AGAIN:-}
unset BENCH_COMMIT BENCH_AGAIN
for d in "${CACHES[@]}"; do
  [ -z "$(ls -A "$d" 2> /dev/null)" ] || { echo "measure: $d is not empty: this container is not cold" >&2; exit 90; }
done
[ -z "$(git status --porcelain --ignored)" ] || { echo "measure: the checkout has files that git does not track:" >&2; git status --porcelain --ignored >&2; exit 91; }
times= rc=0
# Milliseconds since the machine started. `date` is no good here: a server's clock is set right now and then, which once made a build take -0.1 s.
now() { local t; read -r t _ < /proc/uptime; echo $((10#${t/./} * 10)); }
# What the build is asked for, by name: ignored files, but none that a tool keeps for itself
outputs() {
  git ls-files --others --ignored --exclude-standard | grep -E "${BENCH_OUTPUTS:-^$}" | grep -vE '(^|/)(node_modules|obj|\.turboturbo|\.turbo|\.cache)/' | LC_ALL=C sort
}
# The seconds that tt-cache needed for the keys, as a member of the JSON object. Nothing when it did not say
checksums() { local s; s=$(cat .turboturbo/local/node_modules/state/checksums.sec 2> /dev/null) && [ -n "$s" ] && echo ", \"$1\": $s"; }
: > /tmp/fetched
for step in "$@"; do
  echo "== ${step%%=*}: ${step#*=}"
  t0=$(now)
  bash -o pipefail -c "${step#*=}"; rc=$?
  times+="${times:+, }\"${step%%=*}\": $(($(now) - t0))"
  [ $rc = 0 ] || break
  # install scripts make files too. They are no outputs of the build, and tt-cache leaves the install out when it has nothing to build
  [ "${step%%=*}" != fetch ] || outputs > /tmp/fetched
done
hits=$(python3 -I - << 'PY'
import glob, json
runs = sorted(glob.glob("/src/.turboturbo/.turbo/runs/*.json"))
if runs:
    e = json.load(open(runs[-1]))["execution"]
    print(', "tasks": %d, "cached": %d' % (e["attempted"], e["cached"]), end="")
PY
)
# What the build left behind, so that bench.py can see whether a cached run has the files of a normal build. Names only: few builds are the same to the byte.
outputs | LC_ALL=C comm -23 - /tmp/fetched > /tmp/outputs
sums=$(checksums checksums)
if [ -n "$again" ] && [ $rc = 0 ]; then
  echo "== again: ${step#*=}"
  bash -o pipefail -c "${step#*=}" && sums+=$(checksums checksums_again)     # its exit code does not count: the build above is the result
fi
echo "@@outputs $(gzip -9c /tmp/outputs | base64 -w0)"
echo "@@bench {\"rc\": $rc, \"ms\": {$times}$hits$sums}"
