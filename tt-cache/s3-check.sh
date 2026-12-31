#!/usr/bin/env bash
# Checks that a real bucket and its two keys do what the caches need (Cloudflare R2, AWS or another S3-compatible server). Run it by hand,
# once per bucket. It writes a few small objects under access-check/ and deletes them again; no cache reads that prefix.
#   TT_CACHE_STORAGE_URL                                      the target, as for the caches (README.md)
#   TT_CACHE_STORAGE_KEY_ID, _KEY_SECRET                      the write key
#   TT_CACHE_STORAGE_READ_KEY_ID, _READ_KEY_SECRET            the read-only key
# Exit 0: all checks passed. Keys are never printed.
set +x
set -uo pipefail
# shellcheck source=lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
[ "$TT_CACHE_ACTIVE_BACKEND" = s3 ] || { echo "s3-check: TT_CACHE_STORAGE_URL is not that of an S3 bucket" >&2; exit 1; }
[ -n "${TT_CACHE_STORAGE_KEY_SECRET:-}" ] && [ -n "${TT_CACHE_STORAGE_READ_KEY_SECRET:-}" ] \
  || { echo "s3-check: set TT_CACHE_STORAGE_KEY_ID and TT_CACHE_STORAGE_KEY_SECRET (write key), TT_CACHE_STORAGE_READ_KEY_ID and TT_CACHE_STORAGE_READ_KEY_SECRET (read-only key)" >&2; exit 2; }
command -v python3 >/dev/null || { echo "s3-check: needs python3 to sign the requests" >&2; exit 1; }
W=$(mktemp -d) || exit 1; trap 'rm -rf "${W:?}"' EXIT
P=access-check/$(date +%s)-$$-$RANDOM; bad=0
expect() { # <what> <wanted codes, a|b> <got>
  if [[ "|$2|" == *"|$3|"* ]]; then echo "ok    $1"; else echo "FAIL  $1: http $3, expected $2"; bad=1; fi
}
call() { # <method> <key> <query> [curl args...]: -> http code; body in $W/out, headers in $W/hdr
  local m=$1 k=$2 q=$3; shift 3
  [ "$m" != HEAD ] || set -- -I "$@"
  tt_curl "$(tt_blob_url "$k" "$m" "$q")" -X "$m" --max-time 60 -o "$W/out" -D "$W/hdr" -w '%{http_code}' "$@" 2>/dev/null || true
}
start() { call POST "$P/multi" uploads= --data-binary ''; id=$(sed -n 's/.*<UploadId>\([^<]*\)<.*/\1/p' "$W/out"); id=${id//+/%2B}; id=${id//\//%2F}; id=${id//=/%3D}; }
part() { call PUT "$P/multi" "partNumber=$1&uploadId=$id" -T "$2"; etag=$(tr -d '\r' < "$W/hdr" | sed -n 's/^[Ee][Tt]ag: //p' | tail -1); xml+="<Part><PartNumber>$1</PartNumber><ETag>$etag</ETag></Part>"; }

echo "s3-check: bucket $TT_CACHE_CONTAINER_NAME at $TT_CACHE_ENDPOINT (region $TT_CACHE_REGION)"
tt_load_sas; tt_sas_usable "write key" || exit 1
expect "write key: list" 200 "$(call GET "" 'list-type=2&max-keys=1')"
[ "$bad" = 0 ] || { sed -n 's/.*<Code>\([^<]*\)<.*/      the server says: \1/p' "$W/out"; exit 1; }
expect "write key: a missing object is a 404" 404 "$(call HEAD "$P/none" "")"
echo hello > "$W/small"
expect "write key: upload" 200 "$(call PUT "$P/small" "" -H 'If-None-Match: *' --data-binary "@$W/small")"
sleep 2     # R2 takes one write per second of an object
expect "write key: an existing object is not replaced" "409|412" "$(call PUT "$P/small" "" -H 'If-None-Match: *' --data-binary overwritten)"
head -c 5242880 /dev/urandom > "$W/p1"; echo end > "$W/p2"; cat "$W/p1" "$W/p2" > "$W/whole"
for round in first second; do
  xml=
  start > "$W/code"; expect "write key: start a large upload" 200 "$(cat "$W/code")"
  part 1 "$W/p1" > "$W/code"; expect "write key: part 1" 200 "$(cat "$W/code")"
  part 2 "$W/p2" > "$W/code"; expect "write key: part 2" 200 "$(cat "$W/code")"
  code=$(call POST "$P/multi" "uploadId=$id" -H 'If-None-Match: *' -H 'Content-Type: application/xml' --data-binary "<CompleteMultipartUpload>$xml</CompleteMultipartUpload>")
  if [ "$code" = 200 ] && ! grep -q '<CompleteMultipartUploadResult' "$W/out"; then code="200 with $(sed -n 's/.*<Code>\([^<]*\)<.*/\1/p' "$W/out")"; fi
  if [ "$round" = first ]; then expect "write key: commit" 200 "$code"; sleep 2
  else expect "write key: a commit does not replace an existing object" "409|412|200 with PreconditionFailed" "$code"; expect "write key: drop the parts" 204 "$(call DELETE "$P/multi" "uploadId=$id")"; fi
done

tt_load_sas_ro; tt_sas_usable "read-only key" || exit 1
expect "read-only key: list" 200 "$(call GET "" 'list-type=2&max-keys=1')"
expect "read-only key: a missing object is a 404" 404 "$(call HEAD "$P/none" "")"
expect "read-only key: download" 200 "$(call GET "$P/multi" "")"
cmp -s "$W/out" "$W/whole" || { echo "FAIL  the large object came back different"; bad=1; }
expect "read-only key: part of an object" 206 "$(call GET "$P/small" "" -H 'Range: bytes=1-3')"
expect "read-only key: an upload is refused" 403 "$(call PUT "$P/reader" "" --data-binary x)"
expect "read-only key: a large upload is refused" 403 "$(call POST "$P/reader" uploads= --data-binary '')"
expect "read-only key: a delete is refused" 403 "$(call DELETE "$P/small" "")"

tt_load_sas
for k in small multi reader; do
  code=$(call DELETE "$P/$k" "")
  case $code in 204|200|404) ;; *) echo "note  $P/$k is left behind (http $code); the bucket's expiry rule removes it" ;; esac
done
if [ "$bad" = 0 ]; then echo "s3-check: all checks passed"; else echo "s3-check: this bucket or a key is not usable as it is"; fi
exit "$bad"
