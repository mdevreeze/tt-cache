#!/usr/bin/env bash
# regression tests for tt-cache gen and the staging code (stdlib only; needs cargo, dotnet, uv, pnpm for the fixture-based ones)
# TT_CACHE_TEST_PART=<i>/<n>: one of n parts, to run side by side. The whole suite in one process can exceed the time limit.
cd "$(dirname "$0")/../.." && exec timeout 900 python3 -B -m unittest discover -v -s tt-gen/test -p "test_*.py" "$@"
