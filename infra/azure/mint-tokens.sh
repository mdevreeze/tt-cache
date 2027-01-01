#!/usr/bin/env bash
# Mint container-scoped SAS tokens (signed with the account key via az; needs key access). Tokens go to files
# (mode 600) under OUT_DIR, never to stdout/argv.
#   CI        -> <out>/ci.sas   perms racwl
#   developer -> <out>/dev.sas  perms rl (read/list only)
# Usage: mint-tokens.sh <out-dir> [--days N] [--publish] [--dry-run]       (days default 90)
#   --publish  after minting: Key Vault secrets tt-cache-sas-rw (ci.sas) / tt-cache-sas-ro (dev.sas) in $TT_CACHE_KV, and the
#              GitHub secret TT_CACHE_STORAGE_KEY_SECRET on each repo in $TT_CACHE_GH_REPOS (via `gh secret set < file`).
#   --dry-run  print every action, execute none (no minting, no writes, no network).
set -euo pipefail
set +x
. "$(dirname "$0")/common.sh"
OUT=; DAYS=${TT_CACHE_SAS_DAYS:-90}; PUBLISH=0; DRY=0
while [ $# -gt 0 ]; do
  case $1 in
    --days)    DAYS=${2:?--days needs a value}; shift 2 ;;
    --publish) PUBLISH=1; shift ;;
    --dry-run) DRY=1; shift ;;
    -*) echo "unknown option $1" >&2; exit 2 ;;
    *)  [ -z "$OUT" ] || { echo "unexpected argument $1" >&2; exit 2; }; OUT=$1; shift ;;
  esac
done
[ -n "$OUT" ] || { echo "usage: $0 <out-dir> [--days N] [--publish] [--dry-run]" >&2; exit 2; }
case $DAYS in ''|*[!0-9]*) echo "--days must be a number" >&2; exit 2 ;; esac
: "${TT_CACHE_SUBSCRIPTION:?Set TT_CACHE_SUBSCRIPTION to the Azure subscription}"
: "${TT_CACHE_ACCOUNT:?Set TT_CACHE_ACCOUNT to the Azure storage account}"
if [ "$PUBLISH" = 1 ]; then
  : "${TT_CACHE_KV:?Set TT_CACHE_KV to the Azure Key Vault name}"
  : "${TT_CACHE_GH_REPOS:?Set TT_CACHE_GH_REPOS to the space-separated GitHub repositories to publish to}"
fi
EXP=$(date -u -d "+${DAYS} days" +%Y-%m-%dT%H:%MZ 2>/dev/null || date -u -v "+${DAYS}d" +%Y-%m-%dT%H:%MZ)      # GNU, macOS

# gh may not be on PATH (mise-managed)
find_gh() { command -v gh 2>/dev/null || { command -v mise >/dev/null 2>&1 && mise which gh 2>/dev/null; } || true; }
GH=; if [ "$PUBLISH" = 1 ]; then
  GH=$(find_gh)
  if [ -z "$GH" ]; then
    if [ "$DRY" = 1 ]; then GH="gh"; echo "[dry-run] note: gh not found via 'command -v gh' / 'mise which gh' (a real run would abort)"
    else echo "gh not found (tried PATH and 'mise which gh'); aborting before minting" >&2; exit 1; fi
  fi
fi

run() { if [ "$DRY" = 1 ]; then echo "[dry-run] $*"; else "$@"; fi; }
umask 077
TMPS=(); trap 'rm -f -- "${TMPS[@]}" 2>/dev/null' EXIT
if [ "$DRY" = 0 ]; then mkdir -p "$OUT" && chmod 700 "$OUT" || { echo "cannot create $OUT" >&2; exit 1; }; else echo "[dry-run] mkdir -p $OUT (700)"; fi

mint() { # name perms ; returns non-zero on any failure
  local f="$OUT/$1.sas" t1 t2
  if [ "$DRY" = 1 ]; then
    echo "[dry-run] az storage container generate-sas --subscription $TT_CACHE_SUBSCRIPTION --account-name $TT_CACHE_ACCOUNT --auth-mode key -n $TT_CACHE_CONTAINER --permissions $2 --expiry $EXP --https-only -o tsv > $f"
    return 0
  fi
  t1=$(mktemp "$OUT/.$1.XXXXXX") || return 1; TMPS+=("$t1")
  t2=$(mktemp "$OUT/.$1.XXXXXX") || return 1; TMPS+=("$t2")
  az storage container generate-sas --subscription "$TT_CACHE_SUBSCRIPTION" --account-name "$TT_CACHE_ACCOUNT" \
    --auth-mode key -n "$TT_CACHE_CONTAINER" --permissions "$2" --expiry "$EXP" --https-only --only-show-errors -o tsv > "$t1" || { echo "failed minting $1 (az error)" >&2; return 1; }
  [ -s "$t1" ] || { echo "failed minting $1 (empty token)" >&2; return 1; }
  tr -d '\r\n' < "$t1" > "$t2" || return 1       # exact token, no trailing newline
  chmod 600 "$t2" && mv -f -- "$t2" "$f" || { echo "failed installing $f" >&2; return 1; }
  echo "wrote $f (perms=$2, expires $EXP)"
}
# publish: every destination is attempted and reported; any failure => non-zero exit
FAILED=0; REPORT=()
dest() { # <label> <cmd...>
  local label=$1; shift
  if run "$@"; then if [ "$DRY" = 1 ]; then REPORT+=("DRY   $label"); else REPORT+=("OK    $label"); fi; else REPORT+=("FAIL  $label"); FAILED=1; fi
}
gh_set() { "$GH" secret set TT_CACHE_STORAGE_KEY_SECRET --repo "$1" < "$2" >/dev/null; }
publish() {
  local rw="$OUT/ci.sas" ro="$OUT/dev.sas" r
  # Key Vault: value read from the file by az itself (no argv exposure); -o none keeps it off stdout
  dest "keyvault $TT_CACHE_KV/tt-cache-sas-rw" az keyvault secret set --subscription "$TT_CACHE_SUBSCRIPTION" --vault-name "$TT_CACHE_KV" --name tt-cache-sas-rw --file "$rw" --encoding utf-8 --expires "$EXP" -o none
  dest "keyvault $TT_CACHE_KV/tt-cache-sas-ro" az keyvault secret set --subscription "$TT_CACHE_SUBSCRIPTION" --vault-name "$TT_CACHE_KV" --name tt-cache-sas-ro --file "$ro" --encoding utf-8 --expires "$EXP" -o none
  for r in $TT_CACHE_GH_REPOS; do
    if [ "$DRY" = 1 ]; then echo "[dry-run] $GH secret set TT_CACHE_STORAGE_KEY_SECRET --repo $r < $rw"; REPORT+=("DRY   github $r")
    else dest "github $r" gh_set "$r" "$rw"; fi
  done
}
if [ "$DRY" = 1 ]; then mint ci racwl; mint dev rl
else
  mint ci racwl || exit 1
  mint dev rl || exit 1
fi
if [ "$PUBLISH" = 1 ]; then
  publish
  printf 'publish report:\n'; printf '  %s\n' "${REPORT[@]}"
  [ "$FAILED" = 0 ] || { echo "publish: one or more destinations FAILED (tokens in $OUT are valid; rerun to retry)" >&2; exit 1; }
fi
