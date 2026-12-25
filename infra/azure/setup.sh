#!/usr/bin/env bash
# Idempotent: create the cache container, turn off blob/container soft delete,
# and upsert ONE lifecycle rule (delete block blobs N days after creation).
# Usage: setup.sh [--days N]   (env TT_CACHE_TTL_DAYS also works; default 14)
set -euo pipefail
. "$(dirname "$0")/common.sh"
: "${TT_CACHE_SUBSCRIPTION:?Set TT_CACHE_SUBSCRIPTION to the Azure subscription}"
: "${TT_CACHE_ACCOUNT:?Set TT_CACHE_ACCOUNT to the Azure storage account}"
: "${TT_CACHE_RESOURCE_GROUP:?Set TT_CACHE_RESOURCE_GROUP to the Azure resource group}"
DAYS=${TT_CACHE_TTL_DAYS:-14}
[ "${1:-}" = "--days" ] && DAYS=$2
A=(--subscription "$TT_CACHE_SUBSCRIPTION" --account-name "$TT_CACHE_ACCOUNT")
RULE=tt-cache-expire

echo "== container $TT_CACHE_CONTAINER"
az storage container create "${A[@]}" -n "$TT_CACHE_CONTAINER" --auth-mode login -o none 2>/dev/null \
  || az storage container create "${A[@]}" -n "$TT_CACHE_CONTAINER" --auth-mode key -o none

echo "== soft delete off (blob + container)"
az storage account blob-service-properties update "${A[@]}" -g "$TT_CACHE_RESOURCE_GROUP" \
  --enable-delete-retention false --enable-container-delete-retention false -o none

echo "== lifecycle rule $RULE: delete blockBlob ${DAYS}d after creation in '$TT_CACHE_CONTAINER'"
NEW=$(jq -n --arg r "$RULE" --arg p "$TT_CACHE_CONTAINER/" --argjson d "$DAYS" '{
  enabled:true, name:$r, type:"Lifecycle",
  definition:{
    filters:{blobTypes:["blockBlob"], prefixMatch:[$p]},
    actions:{baseBlob:{delete:{daysAfterCreationGreaterThan:$d}}}}}')
# Merge by rule name: foreign rules are kept verbatim, only ours is replaced. Only the specific "no policy exists yet"
# error (ManagementPolicyNotFound) counts as empty; any other failure (auth, throttling, missing account/RG, bad JSON)
# aborts rather than risk overwriting rules we could not read.
ERR=$(mktemp); trap 'rm -f "$ERR"' EXIT
if OUT=$(az storage account management-policy show "${A[@]}" -g "$TT_CACHE_RESOURCE_GROUP" -o json 2>"$ERR"); then
  # a successful response MUST carry a rules array; anything else (null, object, missing) is not "empty" - abort
  OLD=$(printf '%s' "$OUT" | jq -ce 'if (.policy.rules | type) == "array" then .policy.rules else error("no .policy.rules array") end') \
    || { echo "abort: lifecycle policy response has no valid .policy.rules array (not treating as empty)" >&2; exit 1; }
elif grep -q 'ManagementPolicyNotFound' "$ERR"; then
  echo "no lifecycle policy yet; creating"; OLD='[]'
else
  echo "abort: could not read existing lifecycle policy (not treating as empty):" >&2; sed 's/^/  /' "$ERR" >&2; exit 1
fi
POLICY=$(jq -n --argjson old "$OLD" --argjson new "$NEW" --arg r "$RULE" \
  '{rules: ([$old[]|select(.name!=$r)] + [$new])}')
az storage account management-policy create "${A[@]}" -g "$TT_CACHE_RESOURCE_GROUP" --policy "$POLICY" -o none
echo "done."
