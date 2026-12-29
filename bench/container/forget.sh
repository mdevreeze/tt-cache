#!/usr/bin/env bash
# Ends a step of an image build: no cache and no build product may stay behind.
set -euo pipefail
. /opt/bench/caches.sh
rm -rf "${CACHES[@]}"
cd /src && git clean -ffdqx
