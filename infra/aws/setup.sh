#!/usr/bin/env bash
# S3 bucket for the tt-cache caches (the counterpart of infra/azure/setup.sh). Idempotent.
#   TT_CACHE_STORAGE_URL=https://s3.<region>.amazonaws.com/<bucket> setup.sh [--days N]
#                                    create the bucket, block public access, upsert ONE lifecycle rule
#                                    (delete objects N days after creation, default 14; drop unfinished multipart uploads after 1 day)
#   TT_CACHE_STORAGE_URL=... setup.sh policy reader|writer
#                                    print the IAM policy for developers | trusted CI; changes nothing
# Give the writer policy only to a role that trusted CI alone can assume (tt-cache/README.md, "S3").
set -euo pipefail
# shellcheck source=../../tt-cache/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/../../tt-cache/lib.sh"
[ "$TT_CACHE_ACTIVE_BACKEND" = s3 ] || { echo "set TT_CACHE_STORAGE_URL=https://s3.<region>.amazonaws.com/<bucket>" >&2; exit 2; }
B=$TT_CACHE_CONTAINER_NAME; R=$TT_CACHE_REGION
RULE=tt-cache-expire
if [ "${1:-}" = policy ]; then
  case ${2:-} in
    reader) OBJ='["s3:GetObject"]' ;;
    writer) OBJ='["s3:GetObject","s3:PutObject","s3:AbortMultipartUpload"]' ;;
    *) echo "usage: setup.sh policy reader|writer" >&2; exit 2 ;;
  esac
  # ListBucket: without it S3 answers 403 instead of 404 for a missing object, and every miss looks like an outage
  jq -n --arg b "$B" --argjson o "$OBJ" '{Version:"2012-10-17", Statement:[
    {Effect:"Allow", Action:$o, Resource:"arn:aws:s3:::\($b)/*"},
    {Effect:"Allow", Action:["s3:ListBucket"], Resource:"arn:aws:s3:::\($b)"}]}'
  exit 0
fi
DAYS=${TT_CACHE_TTL_DAYS:-14}
[ "${1:-}" = --days ] && DAYS=$2
ERR=$(mktemp); trap 'rm -f "$ERR"' EXIT

echo "== bucket $B ($R)"
if ! aws s3api head-bucket --bucket "$B" --region "$R" >/dev/null 2>"$ERR"; then
  grep -q 404 "$ERR" || { echo "abort: cannot look up $B (owned by someone else, or no access):" >&2; sed 's/^/  /' "$ERR" >&2; exit 1; }
  if [ "$R" = us-east-1 ]; then aws s3api create-bucket --bucket "$B" --region "$R" >/dev/null
  else aws s3api create-bucket --bucket "$B" --region "$R" --create-bucket-configuration "LocationConstraint=$R" >/dev/null; fi
fi
echo "== public access blocked"
aws s3api put-public-access-block --bucket "$B" --region "$R" \
  --public-access-block-configuration BlockPublicAcls=true,IgnorePublicAcls=true,BlockPublicPolicy=true,RestrictPublicBuckets=true

echo "== lifecycle rule $RULE: delete objects ${DAYS}d after creation"
# The call replaces the whole configuration: keep foreign rules, and stop if they cannot be read.
if OUT=$(aws s3api get-bucket-lifecycle-configuration --bucket "$B" --region "$R" --output json 2>"$ERR"); then
  OLD=$(printf '%s' "$OUT" | jq -ce 'if (.Rules | type) == "array" then .Rules else error("no .Rules array") end') \
    || { echo "abort: lifecycle response has no valid .Rules array (not treating as empty)" >&2; exit 1; }
elif grep -q NoSuchLifecycleConfiguration "$ERR"; then OLD='[]'
else echo "abort: could not read the existing lifecycle rules:" >&2; sed 's/^/  /' "$ERR" >&2; exit 1; fi
NEW=$(jq -cn --argjson old "$OLD" --arg r "$RULE" --argjson d "$DAYS" '{Rules: ([$old[]|select(.ID!=$r)] +
  [{ID:$r, Status:"Enabled", Filter:{Prefix:""}, Expiration:{Days:$d}, AbortIncompleteMultipartUpload:{DaysAfterInitiation:1}}])}')
aws s3api put-bucket-lifecycle-configuration --bucket "$B" --region "$R" --lifecycle-configuration "$NEW"
echo "done."
