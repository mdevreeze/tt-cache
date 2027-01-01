#!/usr/bin/env bash
# Install a package of package.sh on an old, clean consumer (AlmaLinux 8: glibc 2.28, .NET 10 only, no Rust) and run a .NET
# solution build with it: the packaged native library must write the compile-cache entries and restore them.
#   smoke.sh <tt-cache-x86_64-linux.tar.gz>
# On a Mac it does the same on that Mac, with an empty home folder and the .NET SDK, Node and Git in the PATH.
#   smoke.sh <tt-cache-aarch64-macos.tar.gz>
# Needs docker or podman, and network for the consumer's packages.  No remote cache and no credentials.
set -euo pipefail

CONSUMER_BASE=docker.io/library/almalinux@sha256:768bedc30fe0a536adb0a65d2eddb7caad364e514fbddd0ae9e026975f590342   # AlmaLinux 8

[ $# -eq 1 ] && [ -f "$1" ] && [ -f "$1.sha256" ] || { sed -n '2,8p' "${BASH_SOURCE[0]}" >&2; exit 2; }
package=$(readlink -f "$1")
here=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)
if [ "$(uname -s)" = Darwin ]; then
  # only these two: what else is in their folders, such as cargo, is not for the smoke
  tools=$(mktemp -d); trap 'rm -rf -- "$tools"' EXIT
  for tool in dotnet node; do
    found=$(command -v "$tool") || { echo "smoke.sh: needs $tool" >&2; exit 2; }
    ln -s "$(readlink -f "$found")" "$tools/$tool"
  done
  env -i TMPDIR="${TMPDIR:-/tmp}" PATH="$tools:/usr/bin:/bin:/usr/sbin:/sbin" bash "$here/smoke-consumer.sh" "$package"
  exit
fi
engine=${CONTAINER_ENGINE:-}
[ -n "$engine" ] || engine=$(command -v docker || command -v podman) || { echo "smoke.sh: needs docker or podman" >&2; exit 2; }

image=tt-package-consumer:el8
"$engine" build -q -t "$image" - >/dev/null <<EOF
FROM $CONSUMER_BASE
RUN dnf -y -q module enable nodejs:22 \\
 && dnf -y -q install dotnet-sdk-10.0 git-core nodejs \\
 && dnf clean all && rm -f /usr/bin/python3 && useradd -m agent
USER agent
EOF

"$engine" run --rm --security-opt label=disable \
  -v "$package:/pkg/${package##*/}:ro" -v "$package.sha256:/pkg/${package##*/}.sha256:ro" \
  -v "$here/smoke-consumer.sh:/smoke-consumer.sh:ro" \
  "$image" bash /smoke-consumer.sh "/pkg/${package##*/}"
