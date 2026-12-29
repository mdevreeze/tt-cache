#!/usr/bin/env bash
# Makes `bench-<n>` for n = COMMITS..0: the project's commit n before the pinned one, with what a project that takes up tt-cache commits.
# SETUP installs the toolchain that a commit pins, ADOPT makes the lockfiles that the project lacks; then the settings and the generated files.
set -euo pipefail
pin=$(git rev-parse bench-pin)
for ((n = COMMITS; n >= 0; n--)); do
  git checkout -q --detach "$pin~$n"
  bash -euo pipefail -c "$SETUP"
  [ ! -s /opt/bench-turboturbo.toml ] || cp /opt/bench-turboturbo.toml turboturbo.toml
  bash -euo pipefail -c "$ADOPT"
  git clean -ffdqX                     # keeps the new files, but nothing that Git ignores
  git add -A && /opt/tt-cache/bin/tt-cache gen && git add -A && git add -f .turboturbo && git commit -q --no-verify -m "tt-cache"
  git tag "bench-$n"
  git clean -ffdqx
done
git checkout -q --detach "bench-$COMMITS"
