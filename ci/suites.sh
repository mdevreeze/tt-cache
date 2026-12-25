#!/usr/bin/env bash
# What each test suite of CI runs. suite.sh calls this through Turborepo, so a result is reused while nothing in the suite's `inputs`
# (turbo.json) changed. A test that is skipped because something is missing fails the suite: a skip must not look like a pass.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 1
for v in "${!npm_@}"; do unset "$v"; done          # npm's own settings are not for the package managers under test
log=$(mktemp) || exit 1; trap 'rm -f "$log"' EXIT
no_skips() { # <pattern> <what>
  ! grep -E "$1" "$log" || { echo "::error::$2 skipped tests, see above"; return 1; }
}
failed=0
case ${1:-} in
  rust)
    cargo test --release --locked --manifest-path tt-dotnet/native/Cargo.toml || failed=1
    cargo test --locked --manifest-path crates/Cargo.toml || failed=1
    cargo clippy --all-targets --locked --manifest-path crates/Cargo.toml -- -D warnings || failed=1 ;;
  generator)
    tt-gen/test/run.sh 2>&1 | tee "$log" || failed=1
    no_skips "\.\.\. skipped '" generator || failed=1 ;;
  mock-storage)
    for scope in $TT_CACHE_CI_SCOPES; do      # one after another: some checks measure time
      tt-cache/test/e2e.sh "$scope" 2>&1 | tee "$log" || { echo "::error::$scope failed"; failed=1; }
      no_skips '^ *skip ' "$scope" || failed=1
    done ;;
  dotnet-cache)
    tt-cache/test/e2e.sh dotnet 2>&1 | tee "$log" || failed=1
    no_skips '^ *skip ' dotnet || failed=1 ;;
  *) echo "suites.sh: unknown suite '${1:-}'" >&2; exit 2 ;;
esac
exit "$failed"
