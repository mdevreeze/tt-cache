# shellcheck shell=bash
# Shared helpers for tt-cache scripts (sourced; never executed). No secret ever touches argv or xtrace:
# callers disable xtrace before sourcing (store.sh / turbo-server.sh do `set +x`; sccache.env.sh restores it after).

# shellcheck source=old-names.sh
. "$(dirname "${BASH_SOURCE[0]:-$0}")/old-names.sh"

tt_log() { echo "[tt-cache] $*" >&2; }
tt_now_ms() { date +%s%3N; }

# ---- backend ------------------------------------------------------------------------------
# TT_CACHE_BACKEND=azure (default) | s3. Both keep the same names (<container or bucket>/<prefix>/<key>), checks and writer rules.
#   azure  TT_CACHE_AZURE_ACCOUNT | TT_CACHE_AZURE_BLOB_ENDPOINT, TT_CACHE_AZURE_CONTAINER; credential: a SAS
#   s3     TT_CACHE_S3_BUCKET (required), TT_CACHE_S3_REGION (else AWS_REGION, us-east-1), TT_CACHE_S3_ENDPOINT (S3-compatible servers); credential: an access key
#          Cloudflare R2: the endpoint its dashboard shows (a trailing /<bucket> is dropped); the region is then `auto`, whatever AWS_REGION says
# An unknown backend or a bad target never falls back to the other one: no credential is loaded, so every cache stays local.
TT_CACHE_ACTIVE_BACKEND=${TT_CACHE_BACKEND:-azure}
TT_CACHE_CRED=SAS   # what the credential is called in log lines
case $TT_CACHE_ACTIVE_BACKEND in
  azure)
    TT_CACHE_ENDPOINT=${TT_CACHE_AZURE_BLOB_ENDPOINT:-${TT_CACHE_AZURE_ACCOUNT:+https://$TT_CACHE_AZURE_ACCOUNT.blob.core.windows.net}}
    TT_CACHE_ENDPOINT=${TT_CACHE_ENDPOINT%/}
    if [ -z "$TT_CACHE_ENDPOINT" ]; then
      tt_log "azure: set TT_CACHE_AZURE_ACCOUNT or TT_CACHE_AZURE_BLOB_ENDPOINT to enable the remote cache"
      TT_CACHE_ACTIVE_BACKEND=none
    fi
    TT_CACHE_CONTAINER_NAME=${TT_CACHE_AZURE_CONTAINER:-cache} ;;
  s3)
    TT_CACHE_CRED="S3 credential"
    TT_CACHE_CONTAINER_NAME=${TT_CACHE_S3_BUCKET:-}
    TT_CACHE_ENDPOINT=${TT_CACHE_S3_ENDPOINT:-}
    TT_CACHE_ENDPOINT=${TT_CACHE_ENDPOINT%/}
    TT_CACHE_S3_KIND=aws
    case $TT_CACHE_ENDPOINT in
      '' | https://*.amazonaws.com) ;;
      https://*.r2.cloudflarestorage.com | https://*.r2.cloudflarestorage.com/"$TT_CACHE_CONTAINER_NAME") TT_CACHE_S3_KIND=r2 TT_CACHE_ENDPOINT=${TT_CACHE_ENDPOINT%"/$TT_CACHE_CONTAINER_NAME"} ;;
      *) TT_CACHE_S3_KIND=other ;;
    esac
    if [ "$TT_CACHE_S3_KIND" = r2 ]; then TT_CACHE_REGION=${TT_CACHE_S3_REGION:-auto}; else TT_CACHE_REGION=${TT_CACHE_S3_REGION:-${AWS_REGION:-us-east-1}}; fi
    TT_CACHE_ENDPOINT=${TT_CACHE_ENDPOINT:-https://s3.$TT_CACHE_REGION.amazonaws.com}
    if ! [[ $TT_CACHE_CONTAINER_NAME =~ ^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$ && $TT_CACHE_REGION =~ ^[a-z0-9-]+$ && $TT_CACHE_ENDPOINT =~ ^https?://[A-Za-z0-9.-]+(:[0-9]+)?$ ]]; then
      tt_log "s3: TT_CACHE_S3_BUCKET, TT_CACHE_S3_REGION or TT_CACHE_S3_ENDPOINT is missing or invalid: no remote cache"; TT_CACHE_ACTIVE_BACKEND=none
    fi ;;
  *) tt_log "unknown TT_CACHE_BACKEND='$TT_CACHE_ACTIVE_BACKEND' (want azure|s3): no remote cache"; TT_CACHE_ACTIVE_BACKEND=none ;;
esac
[ "$TT_CACHE_ACTIVE_BACKEND" != none ] || { TT_CACHE_ENDPOINT=; TT_CACHE_CONTAINER_NAME=; }

# ---- credential handling ------------------------------------------------------------------
# TT_CACHE_SAS holds the loaded credential of either backend, as `name=value&...` fields. Azure: the SAS itself. S3: sp (permissions, in the
# SAS's letters), se (expiry), ak, sk, st (key id, secret, session token), rg (region) - so every check below reads both.
# Sets TT_CACHE_SAS (token without leading '?'). Never fails.
tt_load_sas_from() { # <value> <file> -> TT_CACHE_SAS (value wins over file)
  TT_CACHE_SAS=${1:-}
  if [ -z "$TT_CACHE_SAS" ] && [ -n "${2:-}" ]; then TT_CACHE_SAS=$(cat -- "$2" 2>/dev/null) || TT_CACHE_SAS=; fi
  TT_CACHE_SAS=${TT_CACHE_SAS#\?}
  TT_CACHE_SAS=${TT_CACHE_SAS//[$'\r\n ']/}
  return 0
}
# S3: the lines `aws configure export-credentials --format env-no-export` prints, plus TT_CACHE_S3_ACCESS=ro|rw. An access key does not show what
# it may do, so its owner says it; a key without a (valid) TT_CACHE_S3_ACCESS counts as write-capable. The bucket's IAM policy enforces it.
tt_load_s3_from() { # <value> <file> -> TT_CACHE_SAS (value wins over file); empty if incomplete or malformed
  local text=${1:-} line k v ak= sk= st= se= sp=
  TT_CACHE_SAS=
  if [ -z "$text" ] && [ -n "${2:-}" ]; then text=$(cat -- "$2" 2>/dev/null) || text=; fi
  while IFS= read -r line; do
    line=${line//[$'\r\n\t ']/}; k=${line%%=*}; v=${line#*=}; k=${k#export}
    v=${v#[\"\']}; v=${v%[\"\']}
    case $k in AWS_ACCESS_KEY_ID|AWS_SECRET_ACCESS_KEY|AWS_SESSION_TOKEN|AWS_CREDENTIAL_EXPIRATION) ;;
      TT_CACHE_S3_ACCESS|TT_S3_ACCESS) case $v in ro) sp=rl ;; rw) sp=racwl ;; *) sp= ;; esac; continue ;;
      *) continue ;; esac
    case $v in *[!A-Za-z0-9+/=_.:~-]*) tt_log "s3: malformed $k: credential ignored"; return 0 ;; esac
    case $k in AWS_ACCESS_KEY_ID) ak=$v ;; AWS_SECRET_ACCESS_KEY) sk=$v ;; AWS_SESSION_TOKEN) st=$v ;; *) se=$v ;; esac
  done <<<"$text"
  [ -n "$ak" ] && [ -n "$sk" ] || return 0
  TT_CACHE_SAS="${sp:+sp=$sp&}${se:+se=$se&}ak=$ak&sk=$sk&${st:+st=$st&}rg=$TT_CACHE_REGION"
}
tt_s3_dev_file() { printf '%s' "${TT_CACHE_S3_DEV_FILE:-$HOME/.config/turboturbo/dev.s3}"; }
# The job's own AWS_* variables count in CI only (that is where a role login puts them): a developer's shell often holds keys for other work.
tt_load_s3() {
  if [ -n "${TT_CACHE_S3_CREDENTIALS:-}${TT_CACHE_S3_CREDENTIALS_FILE:-}" ]; then tt_load_s3_from "${TT_CACHE_S3_CREDENTIALS:-}" "${TT_CACHE_S3_CREDENTIALS_FILE:-}"
  elif [ -n "${AWS_ACCESS_KEY_ID:-}" ] && [ -n "${TF_BUILD:-}${GITHUB_ACTIONS:-}" ]; then
    tt_load_s3_from "AWS_ACCESS_KEY_ID=$AWS_ACCESS_KEY_ID
AWS_SECRET_ACCESS_KEY=${AWS_SECRET_ACCESS_KEY:-}
AWS_SESSION_TOKEN=${AWS_SESSION_TOKEN:-}
AWS_CREDENTIAL_EXPIRATION=${AWS_CREDENTIAL_EXPIRATION:-}
TT_CACHE_S3_ACCESS=${TT_CACHE_S3_ACCESS:-}"
  else tt_load_s3_from "" "$(tt_s3_dev_file)"; fi
}
tt_load_sas() {
  case $TT_CACHE_ACTIVE_BACKEND in
    azure) tt_load_sas_from "${TT_CACHE_AZURE_SAS:-}" "${TT_CACHE_AZURE_SAS_FILE:-}" ;;
    s3) tt_load_s3 ;;
    *) TT_CACHE_SAS= ;;
  esac
}
# Read-only SAS for components that must never hold write power (turbo sidecar when not writing).
tt_load_sas_ro() {
  case $TT_CACHE_ACTIVE_BACKEND in
    azure) ;;
    s3) if [ -n "${TT_CACHE_S3_CREDENTIALS_RO:-}${TT_CACHE_S3_CREDENTIALS_RO_FILE:-}" ]; then tt_load_s3_from "${TT_CACHE_S3_CREDENTIALS_RO:-}" "${TT_CACHE_S3_CREDENTIALS_RO_FILE:-}"
        else tt_load_s3_from "" "$(tt_s3_dev_file)"; fi; return 0 ;;
    *) TT_CACHE_SAS=; return 0 ;;
  esac
  local f=${TT_CACHE_SAS_RO_FILE:-}
  [ -n "${TT_CACHE_SAS_RO:-}" ] || [ -n "$f" ] || { f=${TT_CACHE_DEV_SAS_FILE:-$HOME/.config/turboturbo/dev.sas}; [ -f "$f" ] || f=; }
  tt_load_sas_from "${TT_CACHE_SAS_RO:-}" "$f"
}
tt_sas_field() { # <name> -> value of a query parameter in $TT_CACHE_SAS
  local f
  for f in ${TT_CACHE_SAS//&/ }; do case $f in "$1="*) printf '%s' "${f#*=}"; return 0 ;; esac; done
  return 0
}
tt_sas_has() { local f; for f in ${TT_CACHE_SAS//&/ }; do case $f in "$1="*|"$1") return 0 ;; esac; done; return 1; }   # key present, even if empty
# Read-only ONLY if sp= is explicit, its letters are a subset of {r,l}, and there is no stored access policy (si= in ANY form,
# even empty: its permissions we cannot see). Anything else (missing/unknown sp, si) is treated as write-capable.
tt_sas_readonly() {
  local sp; sp=$(tt_sas_field sp)
  [ -n "$sp" ] && ! tt_sas_has si && [ -z "${sp//[rl]/}" ]
}
tt_sas_can_write() { ! tt_sas_readonly; }
# Cache writes are a CI privilege. TT_CACHE_WRITE=1 counts only on a trusted CI run:
#  * Azure Pipelines (TF_BUILD): not a pull request, or a pull request whose SYSTEM_PULLREQUEST_ISFORK is explicitly False;
#  * GitHub Actions: never pull_request_target; any other pull_request* event only when the event payload (GITHUB_EVENT_PATH) proves
#    head and base are the same repository - a fork, or a missing / unreadable / ambiguous payload, is untrusted.
# A developer shell that holds a write SAS and sets the flag stays a reader.
tt_gh_same_repo_pr() {
  [ -r "${GITHUB_EVENT_PATH:-}" ] && command -v python3 >/dev/null 2>&1 || return 1
  python3 -I -c '
import json, sys
try:
    pr = json.load(open(sys.argv[1]))["pull_request"]
    h, b = pr["head"]["repo"]["full_name"], pr["base"]["repo"]["full_name"]
    ok = isinstance(h, str) and h != "" and h == b and pr["head"]["repo"].get("fork") is False
except Exception:
    ok = False
sys.exit(0 if ok else 1)' "$GITHUB_EVENT_PATH" 2>/dev/null
}
tt_trusted_ci() {
  case ${TF_BUILD:-} in
    [Tt]rue)
      if [ "${BUILD_REASON:-}" = PullRequest ] || [ -n "${SYSTEM_PULLREQUEST_PULLREQUESTID:-}${SYSTEM_PULLREQUEST_ISFORK:-}" ]; then
        case ${SYSTEM_PULLREQUEST_ISFORK:-} in [Ff]alse) return 0 ;; *) return 1 ;; esac
      fi
      return 0 ;;
  esac
  if [ "${GITHUB_ACTIONS:-}" = true ]; then
    case ${GITHUB_EVENT_NAME:-} in
      '' | pull_request_target) return 1 ;;
      pull_request*) tt_gh_same_repo_pr; return ;;
    esac
    return 0
  fi
  return 1
}
# 0 = this process may write the remote caches: flag + trusted CI + a SAS with 'w' (load the SAS first). Says why not, once.
tt_writer() {
  [ "${TT_CACHE_WRITE:-0}" = 1 ] || return 1
  if ! tt_trusted_ci; then
    [ -n "${TT_CACHE_WRITER_WARNED:-}" ] || tt_log "TT_CACHE_WRITE=1 ignored: writes need a trusted CI run (TF_BUILD / GITHUB_ACTIONS, not a fork PR)"
    export TT_CACHE_WRITER_WARNED=1; return 1
  fi
  tt_sas_can_write
}
tt_sas_expired() { # true if se= is in the past
  local se ts now
  se=$(tt_sas_field se); se=${se//%3A/:}; [ -n "$se" ] || return 1
  ts=$(date -u -d "$se" +%s 2>/dev/null) || return 1
  now=$(date +%s); [ "$ts" -le "$now" ]
}
# Returns 0 if a usable SAS is loaded (present + not expired), logging why otherwise.
tt_sas_usable() { # <label>
  [ -n "$TT_CACHE_SAS" ] || { tt_log "$1: no $TT_CACHE_CRED configured; skipping"; return 1; }
  if tt_sas_expired; then tt_log "$1: $TT_CACHE_CRED expired; skipping"; return 1; fi
  return 0
}

# ---- circuit breaker ----------------------------------------------------------------------
# First hard failure writes a marker in the job temp dir; every later cache call in the job (store.sh, turbo-server
# start, sccache env) sees it and skips the remote immediately. Marker auto-expires (TT_CACHE_BREAKER_TTL, 600 s)
# so a developer laptop does not stay disabled forever. CI: RUNNER_TEMP is per job, so no staleness at all.
tt_job_dir() {
  local d=${TT_CACHE_JOB_DIR:-}
  [ -n "$d" ] || { if [ -n "${RUNNER_TEMP:-}" ]; then d=$RUNNER_TEMP/tt-cache; else d=${TMPDIR:-/tmp}/tt-cache-$(id -u); fi; }
  [ -d "$d" ] || ( umask 077; mkdir -p -- "$d" ) 2>/dev/null || return 1
  # refuse a dir someone else owns (shared /tmp)
  [ -O "$d" ] || return 1
  printf '%s' "$d"
}
tt_breaker_open() { # true (0) if remote is considered down
  local d m ts now
  d=$(tt_job_dir) || return 1
  m=$d/remote-down; [ -f "$m" ] || return 1
  ts=$(cat -- "$m" 2>/dev/null) || return 1
  case $ts in ''|*[!0-9]*) return 1 ;; esac
  now=$(date +%s)
  [ $((now - ts)) -lt "${TT_CACHE_BREAKER_TTL:-600}" ]
}
tt_breaker_trip() { # <reason>
  local d; d=$(tt_job_dir) || return 0
  [ -f "$d/remote-down" ] || tt_log "remote failure ($1): circuit breaker OPEN - skipping remote cache for the rest of the job"
  date +%s > "$d/remote-down" 2>/dev/null || true
}
tt_breaker_reset() { local d; d=$(tt_job_dir) && rm -f -- "$d/remote-down"; return 0; }
# classify an http code (000 = transport failure/stall/timeout) -> trips breaker on outage-like codes
tt_note_code() { # <code> <what>
  case $1 in 000|5??|401|403|429) tt_breaker_trip "$2 http=$1" ;; esac
  return 0
}

# ---- operation budget ---------------------------------------------------------------------
# tt_budget_start <secs>; tt_budget_left prints remaining whole seconds (>=0); tt_budget_ok is false when spent.
# tt_cap <secs> = min(secs, remaining), at least 1: use it for every curl --max-time so one operation can never overrun.
tt_budget_start() { TT_CACHE_DEADLINE=$(( $(date +%s) + $1 )); }
tt_budget_left() { local l=$(( ${TT_CACHE_DEADLINE:-0} - $(date +%s) )); [ "$l" -gt 0 ] || l=0; echo "$l"; }
tt_budget_ok() { [ "$(tt_budget_left)" -gt 0 ]; }
tt_cap() { local l c=$1; case $c in ''|*[!0-9]*) c=1 ;; esac; [ "$c" -ge 1 ] || c=1; l=$(tt_budget_left); [ "$l" -ge 1 ] || l=1; [ "$c" -le "$l" ] && echo "$c" || echo "$l"; }   # never 0 (curl --max-time 0 = unlimited)

# ---- curl ---------------------------------------------------------------------------------
# URL (incl. SAS or S3 signature) is given via a stdin config (-K -) so it never appears in `ps`. Stalls abort fast:
# <TT_CACHE_SPEED_LIMIT B/s for TT_CACHE_SPEED_TIME s. TT_CACHE_MAX_TIME is only the absolute cap.
# A signed S3 request that carries its signature in headers has them behind the URL, tab separated (s3sign.py).
tt_curl_config() { # <url-with-sas>
  local h f
  IFS=$'\t' read -ra f <<<"$1"
  printf 'url = "%s"\n' "${f[0]:-}"
  for h in "${f[@]:1}"; do printf 'header = "%s"\n' "$h"; done
}
tt_curl() { # <url-with-sas> [curl args...]
  local url=$1; shift
  tt_curl_config "$url" | curl -sS -K - --connect-timeout "${TT_CACHE_CONNECT_TIMEOUT:-5}" \
    --speed-limit "${TT_CACHE_SPEED_LIMIT:-102400}" --speed-time "${TT_CACHE_SPEED_TIME:-8}" "$@"
}
# Same, but replaces the calling (sub)shell with curl, so `( tt_curl_exec ... ) &` yields a pid that can be killed.
tt_curl_exec() { # <url-with-sas> [curl args...]
  local url=$1; shift
  exec curl -sS -K <(tt_curl_config "$url") --connect-timeout "${TT_CACHE_CONNECT_TIMEOUT:-5}" \
    --speed-limit "${TT_CACHE_SPEED_LIMIT:-102400}" --speed-time "${TT_CACHE_SPEED_TIME:-8}" "$@"
}
# The URL of one request on a blob, credential included (for tt_curl). S3 signs the method, the query and every x-amz-* header the request will carry.
tt_blob_url() { # <blob> [method=GET] [query] ['x-amz-name: value'...]
  if [ "$TT_CACHE_ACTIVE_BACKEND" = azure ]; then printf '%s/%s/%s?%s%s' "$TT_CACHE_ENDPOINT" "$TT_CACHE_CONTAINER_NAME" "$1" "${3:+$3&}" "$TT_CACHE_SAS"; return; fi
  local line="${2:-GET}"$'\t'"$1"$'\t'"${3:-}" h
  for h in "${@:4}"; do line+=$'\t'$h; done
  printf '%s\n' "$line" | tt_s3_sign
}
tt_blob_urls() { # <method>: blob names on stdin -> their URLs, one per line (one signer process for all)
  local b
  if [ "$TT_CACHE_ACTIVE_BACKEND" = azure ]; then while IFS= read -r b; do tt_blob_url "$b"; echo; done
  else while IFS= read -r b; do printf '%s\t%s\t\n' "$1" "$b"; done | tt_s3_sign; fi
}
TT_CACHE_LIB_DIR=$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" 2>/dev/null && pwd)
tt_s3_sign() { TT_CACHE_S3SIGN_CRED=$TT_CACHE_SAS TT_CACHE_S3SIGN_ENDPOINT=$TT_CACHE_ENDPOINT TT_CACHE_S3SIGN_BUCKET=$TT_CACHE_CONTAINER_NAME python3 -I "$TT_CACHE_LIB_DIR/s3sign.py" 2>/dev/null; }
# 3 s reachability/auth probe against the container; trips the breaker on failure.
tt_probe() {
  local code url t=${TT_CACHE_PROBE_TIME:-5}
  if [ -n "${TT_CACHE_DEADLINE:-}" ]; then tt_budget_ok || { tt_log "probe: budget spent"; return 1; }; t=$(tt_cap "$t"); fi
  if [ "$TT_CACHE_ACTIVE_BACKEND" = s3 ]; then url=$(tt_blob_url "" GET 'list-type=2&max-keys=1')
  else url="$TT_CACHE_ENDPOINT/$TT_CACHE_CONTAINER_NAME?restype=container&comp=list&maxresults=1&$TT_CACHE_SAS"; fi
  code=$(tt_curl "$url" \
          --max-time "$t" -o /dev/null -w '%{http_code}' 2>/dev/null) || code=000
  case $code in 200) return 0 ;; esac
  [ -n "${TT_CACHE_PROBE_NOTRIP:-}" ] || tt_note_code "$code" probe
  tt_log "probe failed http=$code"
  return 1
}

# ---- size-aware transfer timeouts ---------------------------------------------------------------
# turbo has ONE request timeout per run (TURBO_REMOTE_CACHE_TIMEOUT) that covers a whole artifact download, and one for uploads.
# tt_transfer_timeout <bytes> <base-secs>: base + bytes at the slowest throughput we still accept (TT_CACHE_REMOTE_MIN_BPS, default
# 4 MiB/s), capped at TT_CACHE_REMOTE_MAX_TIMEOUT (600 s). Slower than that = the transfer fails and the task builds (fail-soft).
tt_transfer_timeout() {
  local b=${1:-0} base=${2:-3} bps=${TT_CACHE_REMOTE_MIN_BPS:-4194304} max=${TT_CACHE_REMOTE_MAX_TIMEOUT:-600} t
  case $b in ''|*[!0-9]*) b=0 ;; esac
  case $bps in ''|*[!0-9]*|0) bps=4194304 ;; esac
  t=$(( base + b / bps ))
  [ "$t" -le "$max" ] || t=$max
  [ "$t" -ge "$base" ] || t=$base
  echo "$t"
}
