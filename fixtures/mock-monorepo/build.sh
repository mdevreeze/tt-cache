#!/usr/bin/env bash
# Full clean install + build + bundle + test of every language, with per-stage timings.
# "Before" state: plain native commands, no caching layer.
set -euo pipefail
cd "$(dirname "$0")"
ROOT=$PWD

# --- clean ---
rm -rf node_modules packages/*/node_modules apps/*/node_modules packages/*/dist apps/*/dist \
       py/analytics/.venv py/analytics/dist py/analytics/schema rust/target \
       dotnet/*/bin dotnet/*/obj

TIMINGS=()
stage() { # stage <label> <cmd...>
  local label=$1; shift
  echo "::: $label"
  local s=$SECONDS t0; t0=$(date +%s.%N)
  "$@"
  local dt; dt=$(awk -v a="$t0" -v b="$(date +%s.%N)" 'BEGIN{printf "%.1f", b-a}')
  TIMINGS+=("$(printf '%-8s %-8s %8ss' "${label%%/*}" "${label##*/}" "$dt")")
}

# --- python (first: generates the JSON schema web consumes) ---
stage python/install  bash -c "cd py/analytics && uv sync --frozen"
stage python/build    bash -c "cd py/analytics && uv build && uv run --frozen analytics-schema"
stage python/test     bash -c "cd py/analytics && uv run --frozen pytest -q"

# --- js ---
stage js/install      pnpm install --frozen-lockfile
stage js/build        pnpm -r build
stage js/bundle       pnpm --filter @mock/web bundle
stage js/test         pnpm -r test

# --- rust ---
stage rust/install    bash -c "cd rust && cargo fetch --locked"
stage rust/build      bash -c "cd rust && cargo build --workspace --locked --offline"
stage rust/test       bash -c "cd rust && cargo test --workspace --locked --offline"

# --- dotnet (no test project; "test" is a smoke run of App) ---
stage dotnet/install  bash -c "cd dotnet && dotnet restore --locked-mode"
stage dotnet/build    bash -c "cd dotnet && dotnet build --no-restore -c Release"
stage dotnet/test     bash -c "cd dotnet && dotnet run --no-build -c Release --project App | grep -q Hello"

echo
echo "=== per-stage timings ==="
printf '%s\n' "${TIMINGS[@]}"
