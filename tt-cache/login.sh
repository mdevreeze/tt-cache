#!/usr/bin/env bash
# Developer login: gets the read-only storage key, checks that it cannot write, and stores it with TT_CACHE_STORAGE_URL in
# ~/.config/turboturbo/storage (mode 600; TT_CACHE_STORAGE_FILE overrides the path). tt-cache then uses it by itself. The key is never printed.
#   tt-cache login [<address of the storage>] [--profile <aws profile>] [--keys]
# The address (README.md) can also be in TT_CACHE_STORAGE_URL. A later login takes it from the file; the first one asks for it.
#   Azure: reads the SAS with your existing `az login` from the Key Vault secret tt-cache-sas-ro. Set TT_CACHE_KV and
#          TT_CACHE_SUBSCRIPTION_NAME (subscription name or ID)
#   AWS:   exports the keys of an AWS profile: --profile <name> (turboturbo-cache-ro). Those of an SSO or role profile expire within hours: run
#          this again then
#   --keys (always for S3 servers that are not AWS, such as Cloudflare R2): asks for the access key ID and the secret, or reads them as two lines
set +x
set -uo pipefail
usage() { echo "usage: tt-cache login [<address of the storage>] [--profile <aws profile>] [--keys]" >&2; exit 2; }
PROFILE=turboturbo-cache-ro ask=''
while [ $# -gt 0 ]; do
  case $1 in
    --profile) PROFILE=${2:?--profile needs a name} ask=0; shift 2 ;;
    --keys) ask=1; shift ;;
    http://* | https://*) TT_CACHE_STORAGE_URL=$1; shift ;;
    *) usage ;;
  esac
done
OUT=${TT_CACHE_STORAGE_FILE:-$HOME/.config/turboturbo/storage}
if [ -z "${TT_CACHE_STORAGE_URL:-}" ] && [ -t 0 ] && ! grep -qs '^TT_CACHE_STORAGE_URL=.' "$OUT"; then
  printf 'Address of the storage, such as https://<account id>.r2.cloudflarestorage.com/<bucket>: ' >&2
  read -r TT_CACHE_STORAGE_URL || true
fi
# shellcheck source=lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
[ "$TT_CACHE_ACTIVE_BACKEND" != none ] || exit 1
if [ -z "$ask" ]; then case $TT_CACHE_ACTIVE_BACKEND:$TT_CACHE_ENDPOINT in azure:* | s3:https://*.amazonaws.com) ask=0 ;; *) ask=1 ;; esac; fi
[ "$TT_CACHE_ACTIVE_BACKEND" != s3 ] || command -v python3 >/dev/null || { echo "login: needs python3 to sign requests to an S3 server" >&2; exit 1; }
ID='' SECRET='' TOKEN='' EXPIRES='' TMP='' ERR=''
umask 077
trap 'rm -f -- "$TMP" "$ERR"' EXIT

azure_key() {
  local kv=${TT_CACHE_KV:?Set TT_CACHE_KV to the Azure Key Vault name} sub=${TT_CACHE_SUBSCRIPTION_NAME:?Set TT_CACHE_SUBSCRIPTION_NAME to the Azure subscription name or ID} sp
  command -v az >/dev/null || { echo "login: az CLI not found" >&2; return 1; }
  ERR=$(mktemp) || return 1
  if ! SECRET=$(tt_at_most 60 az keyvault secret show --subscription "$sub" --vault-name "$kv" --name tt-cache-sas-ro --query value -o tsv 2>"$ERR") || [ -z "$SECRET" ]; then
    echo "login: could not read tt-cache-sas-ro from $kv (run 'az login'; need Key Vault secret 'get' access):" >&2
    sed 's/^/  /' "$ERR" >&2; return 1
  fi
  SECRET=${SECRET//[$'\r\n']/}; SECRET=${SECRET#\?}
  TT_CACHE_SAS=$SECRET; sp=$(tt_sas_field sp)
  # exactly read+list (any order, no repeats): anything else (w/a/c/d/x/...) or a missing sp is refused
  case $sp in rl | lr) ;; *) echo "login: refusing: secret permissions are 'sp=${sp:-<missing>}'; expected exactly read+list (rl)" >&2; return 1 ;; esac
}
s3_key() {
  local lines line code
  if [ "$ask" = 1 ]; then
    [ ! -t 0 ] || printf 'Access Key ID of the read-only key: ' >&2
    read -r ID || true
    [ ! -t 0 ] || printf 'Secret Access Key (not shown): ' >&2
    read -rs SECRET || true
    [ ! -t 0 ] || echo >&2
  else
    command -v aws >/dev/null || { echo "login: aws CLI (v2) not found" >&2; return 1; }
    lines=$(tt_at_most 60 aws configure export-credentials --profile "$PROFILE" --format env-no-export) \
      || { echo "login: no credentials from AWS profile '$PROFILE' (--profile <name>; SSO: run 'aws sso login --profile $PROFILE')" >&2; return 1; }
    while IFS= read -r line; do
      case $line in AWS_ACCESS_KEY_ID=*) ID=${line#*=} ;; AWS_SECRET_ACCESS_KEY=*) SECRET=${line#*=} ;; AWS_SESSION_TOKEN=*) TOKEN=${line#*=} ;;
        AWS_CREDENTIAL_EXPIRATION=*) EXPIRES=${line#*=} ;; esac
    done <<<"$lines"
  fi
  # shellcheck disable=SC2034     # read by tt_load_sas_ro
  TT_CACHE_STORAGE_READ_KEY_ID=$ID TT_CACHE_STORAGE_READ_KEY_SECRET=$SECRET TT_CACHE_STORAGE_READ_KEY_TOKEN=$TOKEN TT_CACHE_STORAGE_READ_KEY_EXPIRES=$EXPIRES
  tt_load_sas_ro
  tt_sas_usable login || return 1
  tt_probe || { echo "login: these keys cannot list $TT_CACHE_CONTAINER_NAME (needs s3:ListBucket and s3:GetObject; R2: a token with 'Object Read only' on this bucket)" >&2; return 1; }
  # A write that cannot happen: If-Match on an object that does not exist. S3 answers 403 without write permission, 404 or 412 with it.
  code=$(tt_curl "$(tt_blob_url "access-check/$(date +%s)-$$" PUT)" -X PUT -H 'If-Match: "none"' --data-binary '' --max-time 10 -o /dev/null -w '%{http_code}' 2>/dev/null) || code=000
  [ "$code" = 403 ] || { echo "login: refusing: the bucket did not deny these keys a write (http $code, expected 403); use a read-only key" >&2; return 1; }
}
"${TT_CACHE_ACTIVE_BACKEND}_key" || exit 1

mkdir -p "$(dirname "$OUT")" && TMP=$(mktemp "$OUT.XXXXXX") || exit 1
setting() { [ -z "$2" ] || printf '%s=%s\n' "$1" "${2//[$'\r\n\t ']/}"; }
{
  setting TT_CACHE_STORAGE_URL "$TT_CACHE_ENDPOINT/$TT_CACHE_CONTAINER_NAME"
  setting TT_CACHE_STORAGE_PROVIDER "${TT_CACHE_STORAGE_PROVIDER:-}"
  setting TT_CACHE_STORAGE_REGION "${TT_CACHE_STORAGE_REGION:-}"
  setting TT_CACHE_STORAGE_READ_KEY_ID "$ID"
  setting TT_CACHE_STORAGE_READ_KEY_SECRET "$SECRET"
  setting TT_CACHE_STORAGE_READ_KEY_TOKEN "$TOKEN"
  setting TT_CACHE_STORAGE_READ_KEY_EXPIRES "$EXPIRES"
} >"$TMP" && mv -f -- "$TMP" "$OUT" || { echo "login: could not install $OUT" >&2; exit 1; }
exp=$(tt_sas_field se)
echo "login: wrote $OUT (read-only${exp:+, expires ${exp//%3A/:}}); tt-cache uses it by itself"
