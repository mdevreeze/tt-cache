#!/usr/bin/env bash
# Makes the packages.lock.json of the projects that are not in the solution. tt-cache caches nothing that depends on a project without one.
set -euo pipefail
git ls-files -z '*.csproj' '*.fsproj' '*.vbproj' | while IFS= read -r -d '' p; do
  [ -e "$(dirname "$p")/packages.lock.json" ] || dotnet restore "$p" -p:Configuration=Release -p:RestorePackagesWithLockFile=true < /dev/null || echo "lock-dotnet: $p does not restore" >&2
done
# .NET projects often ignore *.lock.json
git ls-files -z --others -- '*packages.lock.json' | xargs -0r git add -f
