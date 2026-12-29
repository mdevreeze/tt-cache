#!/usr/bin/env bash
# Runs in a fresh container: checks that it is cold, makes the edit, then times each command. Usage: measure.sh <name=command>...
# The last line of the output is `@@bench <json>`.
set -uo pipefail
. /opt/bench/caches.sh
cd /src
for d in "${CACHES[@]}"; do
  [ -z "$(ls -A "$d" 2> /dev/null)" ] || { echo "measure: $d is not empty: this container is not cold" >&2; exit 90; }
done
[ -z "$(git status --porcelain --ignored)" ] || { echo "measure: the checkout has files that git does not track:" >&2; git status --porcelain --ignored >&2; exit 91; }
if [ -n "${BENCH_EDIT_FILE:-}" ]; then
  python3 -I - << 'PY' || exit 92
import os, pathlib, sys
f, old, new = (os.environ["BENCH_EDIT_" + k] for k in ("FILE", "FIND", "REPLACE"))
text = pathlib.Path(f).read_text("utf-8")
if text.count(old) != 1:
    sys.exit(f"measure: the text to edit is {text.count(old)} times in {f}, not once")
pathlib.Path(f).write_text(text.replace(old, new), "utf-8")
PY
  git commit -qa --no-verify -m "bench edit"
fi
unset BENCH_EDIT_FILE BENCH_EDIT_FIND BENCH_EDIT_REPLACE
times= rc=0
# What the build is asked for, by name: ignored files, but none that a tool keeps for itself
outputs() {
  git ls-files --others --ignored --exclude-standard | grep -E "${BENCH_OUTPUTS:-^$}" | grep -vE '(^|/)(node_modules|obj|\.turboturbo|\.turbo|\.cache)/' | LC_ALL=C sort
}
: > /tmp/fetched
for step in "$@"; do
  echo "== ${step%%=*}: ${step#*=}"
  t0=$(date +%s%3N)
  bash -o pipefail -c "${step#*=}"; rc=$?
  times+="${times:+, }\"${step%%=*}\": $(($(date +%s%3N) - t0))"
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
echo "@@outputs $(gzip -9c /tmp/outputs | base64 -w0)"
echo "@@bench {\"rc\": $rc, \"ms\": {$times}$hits}"
