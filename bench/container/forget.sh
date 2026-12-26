#!/usr/bin/env bash
# Ends a step of an image build: no cache and no build product may stay behind.
set -euo pipefail
. /opt/bench/caches.sh
rm -rf "${CACHES[@]}"
cd /src && git clean -ffdq $([ "${1:-}" = keep-new-files ] && echo -X || echo -x)       # -X: only what Git ignores
