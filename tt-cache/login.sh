#!/usr/bin/env bash
# Developer login: fetch the read-only cache SAS (Key Vault secret tt-cache-sas-ro) using your existing `az login`
# and store it at ~/.config/turboturbo/dev.sas (mode 600). The token is never printed.
#   Set TT_CACHE_KV and TT_CACHE_SUBSCRIPTION_NAME (subscription name or ID). TT_CACHE_DEV_SAS_FILE overrides the output path.
# TT_CACHE_BACKEND=s3: exports the keys of your AWS profile TT_CACHE_S3_PROFILE (turboturbo-cache-ro) to ~/.config/turboturbo/dev.s3 instead, and only
# if the bucket lets them read and refuses them a write. Keys of an SSO or role profile expire within hours: run this again then.
#   --keys (always for Cloudflare R2, which has no profiles): asks for the access key ID and the secret instead, or reads them as two lines
set +x
set -uo pipefail
# shellcheck source=old-names.sh
. "$(dirname "${BASH_SOURCE[0]}")/old-names.sh"
# shellcheck source=storage-names.sh
. "$(dirname "${BASH_SOURCE[0]}")/storage-names.sh"
if [ "${TT_CACHE_BACKEND:-azure}" = s3 ]; then
  # shellcheck source=lib.sh
  . "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
  [ "$TT_CACHE_ACTIVE_BACKEND" = s3 ] || exit 1
  PROFILE=${TT_CACHE_S3_PROFILE:-turboturbo-cache-ro}
  OUT=$(tt_s3_dev_file)
  ask=0; if [ "${1:-}" = --keys ] || [ "$TT_CACHE_S3_KIND" = r2 ]; then ask=1; fi
  [ "$ask" = 1 ] || command -v aws >/dev/null || { echo "login: aws CLI (v2) not found" >&2; exit 1; }
  umask 077
  mkdir -p "$(dirname "$OUT")" && chmod 700 "$(dirname "$OUT")" || exit 1
  TMP=; trap 'rm -f -- "$TMP"' EXIT
  TMP=$(mktemp "$OUT.XXXXXX") || exit 1
  if [ "$ask" = 1 ]; then
    [ ! -t 0 ] || printf 'Access Key ID of the read-only key: ' >&2
    read -r ak || ak=
    [ ! -t 0 ] || printf 'Secret Access Key (not shown): ' >&2
    read -rs sk || [ -n "$sk" ] || sk=
    [ ! -t 0 ] || echo >&2
    printf 'AWS_ACCESS_KEY_ID=%s\nAWS_SECRET_ACCESS_KEY=%s\n' "$ak" "$sk" >"$TMP"
  elif ! timeout 60 aws configure export-credentials --profile "$PROFILE" --format env-no-export >"$TMP"; then
    echo "login: no credentials from AWS profile '$PROFILE' (TT_CACHE_S3_PROFILE; SSO: run 'aws sso login --profile $PROFILE')" >&2; exit 1
  fi
  echo "TT_CACHE_S3_ACCESS=ro" >>"$TMP"
  tt_load_s3_from "" "$TMP"
  tt_sas_usable login || exit 1
  TT_CACHE_PROBE_NOTRIP=1 tt_probe || { echo "login: these keys cannot list $TT_CACHE_CONTAINER_NAME (needs s3:ListBucket and s3:GetObject; R2: a token with 'Object Read only' on this bucket)" >&2; exit 1; }
  # A write that cannot happen: If-Match on an object that does not exist. S3 answers 403 without write permission, 404 or 412 with it.
  code=$(tt_curl "$(tt_blob_url "access-check/$(date +%s)-$$" PUT)" -X PUT -H 'If-Match: "none"' --data-binary '' --max-time 10 -o /dev/null -w '%{http_code}' 2>/dev/null) || code=000
  if [ "$code" != 403 ]; then
    echo "login: refusing: the bucket did not deny these keys a write (http $code, expected 403); use a read-only profile" >&2; exit 1
  fi
  mv -f -- "$TMP" "$OUT" || { echo "login: could not install $OUT" >&2; exit 1; }
  exp=$(tt_sas_field se)
  echo "login: wrote $OUT (read-only${exp:+, expires $exp}); tt-cache uses it by itself"
  exit 0
fi
KV=${TT_CACHE_KV:?Set TT_CACHE_KV to the Azure Key Vault name}
SUB=${TT_CACHE_SUBSCRIPTION_NAME:?Set TT_CACHE_SUBSCRIPTION_NAME to the Azure subscription name or ID}
OUT=${TT_CACHE_DEV_SAS_FILE:-$HOME/.config/turboturbo/dev.sas}
command -v az >/dev/null || { echo "login: az CLI not found" >&2; exit 1; }
umask 077
mkdir -p "$(dirname "$OUT")" && chmod 700 "$(dirname "$OUT")" || exit 1
TMP=; ERR=; TOK=
trap 'rm -f -- "$TMP" "$ERR" "$TOK"' EXIT
TMP=$(mktemp "$OUT.XXXXXX") && ERR=$(mktemp) && TOK=$(mktemp "$OUT.XXXXXX") || exit 1
if ! timeout 60 az keyvault secret show --subscription "$SUB" --vault-name "$KV" --name tt-cache-sas-ro --query value -o tsv >"$TMP" 2>"$ERR" || [ ! -s "$TMP" ]; then
  echo "login: could not read tt-cache-sas-ro from $KV (run 'az login'; need Key Vault secret 'get' access):" >&2
  sed 's/^/  /' "$ERR" >&2; exit 1
fi
# normalise: strip CR/LF, one leading '?'
tr -d '\r\n' < "$TMP" > "$TOK" || { echo "login: cannot normalise token" >&2; exit 1; }
tok=$(cat -- "$TOK") || exit 1; tok=${tok#\?}
sp=; exp=
for f in ${tok//&/ }; do case $f in sp=*) sp=${f#sp=} ;; se=*) exp=${f#se=} ;; esac; done
# exactly read+list (any order, no repeats): anything else (w/a/c/d/x/...) or a missing sp is refused
if [ "$(printf '%s' "$sp" | fold -w1 | LC_ALL=C sort | tr -d '\n')" != lr ]; then
  echo "login: refusing: secret permissions are 'sp=${sp:-<missing>}'; expected exactly read+list (rl)" >&2; exit 1
fi
printf '%s' "$tok" > "$TMP" || { echo "login: write failed" >&2; exit 1; }
chmod 600 "$TMP" || exit 1
mv -f -- "$TMP" "$OUT" || { echo "login: could not install $OUT" >&2; exit 1; }
echo "login: wrote $OUT (perms=$sp, expires ${exp//%3A/:})"
echo "use:  export TT_CACHE_AZURE_SAS_FILE=$OUT"
