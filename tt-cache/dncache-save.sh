#!/usr/bin/env bash
# Upload this run's new .NET compile-cache entries:  dncache-save.sh <.turboturbo> <local entries dir>
#   Only a writer (lib.sh tt_writer: TT_CACHE_WRITE=1 + trusted CI + a credential with 'w'). Uploads the keys listed in
#   <gen>/local/node_modules/state/dncache/spool (entries compiled in this run of a cacheable solution build) to cache/dotnet/<key>.zip with
#   If-None-Match:* (an existing entry is never replaced). Every entry passes the output secret scan first (tt-gen/dncache.py scan);
#   a flagged entry is skipped. Never fails the build: exit 0; result in <gen>/local/node_modules/state/dncache/upload.json.
set +x
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
. "$HERE/lib.sh"
GEN=${1:?usage: dncache-save.sh <gen> <local dir>}; LOCAL=${2:?usage: dncache-save.sh <gen> <local dir>}
SPOOL=$GEN/local/node_modules/state/dncache/spool
up=0 had=0 failed=0 flagged=0
report() { printf '{"uploaded":%s,"existed":%s,"failed":%s,"flagged":%s}\n' "$up" "$had" "$failed" "$flagged" > "$GEN/local/node_modules/state/dncache/upload.json" 2>/dev/null; exit 0; }
trap report TERM INT
[ -d "$SPOOL" ] || exit 0
tt_load_sas
tt_writer || { tt_log "dotnet compile cache: not a writer: nothing uploaded"; exit 0; }
tt_sas_usable "dotnet compile cache" || exit 0
tt_breaker_open && { tt_log "dotnet compile cache: circuit breaker open: nothing uploaded"; exit 0; }
files=()
for k in "$SPOOL"/*; do
  k=${k##*/}
  [[ $k =~ ^[0-9a-f]{64}$ ]] || continue
  f=$LOCAL/${k:0:2}/$k.zip
  [ -f "$f" ] && files+=("$f")
done
[ ${#files[@]} -gt 0 ] || report
# the scan must finish and vouch for each entry: a crashed or interrupted scanner uploads nothing
scanned=$(python3 -I "$HERE/../tt-gen/dncache.py" scan "${files[@]}" 2>/dev/null)
if [ "$(tail -n 1 <<<"$scanned")" != "done	${#files[@]}" ]; then
  flagged=${#files[@]}; tt_log "dotnet compile cache: the output secret scan did not complete: nothing uploaded"; report
fi
send=()
for f in "${files[@]}"; do
  if ! grep -qxF -- "ok	$f" <<<"$scanned"; then
    flagged=$((flagged + 1)); tt_log "dotnet compile cache: ${f##*/} holds a file the output secret scan refuses: not uploaded"
  else send+=("$f"); fi
done
[ ${#send[@]} -gt 0 ] || report
hdr=(); [ "$TT_CACHE_ACTIVE_BACKEND" != azure ] || hdr=(-H 'x-ms-blob-type: BlockBlob' -H 'x-ms-version: 2021-08-06')
mapfile -t urls < <(printf 'dotnet/%s\n' "${send[@]##*/}" | tt_blob_urls PUT)
for i in "${!send[@]}"; do
  f=${send[$i]}
  code=$(tt_curl "${urls[$i]:-}" -X PUT "${hdr[@]}" -H 'If-None-Match: *' \
          -H 'Content-Type: application/zip' --data-binary "@$f" --max-time "${TT_CACHE_MAX_TIME:-60}" -o /dev/null -w '%{http_code}' 2>/dev/null) || code=000
  case $code in
    200|201) up=$((up + 1)) ;;
    409|412) had=$((had + 1)) ;;
    429) failed=$((failed + 1)); tt_log "dotnet compile cache: upload http=429" ;;   # R2: another job is writing this key. No outage
    *) failed=$((failed + 1)); tt_note_code "$code" "dotnet upload"; tt_log "dotnet compile cache: upload http=$code"
       tt_breaker_open && break ;;
  esac
done
tt_log "dotnet compile cache: uploaded $up, already there $had, failed $failed, refused by the secret scan $flagged"
report
