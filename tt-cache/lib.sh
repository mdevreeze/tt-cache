# shellcheck shell=bash
# Shared helpers for tt-cache scripts (sourced; never executed). No secret ever touches argv or xtrace:
# callers disable xtrace before sourcing (store.sh does `set +x`; sccache.env.sh restores it after).

tt_log() { echo "[tt-cache] $*" >&2; }
tt_now_ms() { date +%s%3N; }

# ---- storage ------------------------------------------------------------------------------
# The same settings for every provider (crates/tt-cache/src/storage_settings.rs reads them for the cache service: change both):
#   TT_CACHE_STORAGE_URL                              https://<host>/<bucket or container>
#   TT_CACHE_STORAGE_KEY_ID, _KEY_SECRET              the key that may write. Azure has no key ID: the secret is the SAS
#   TT_CACHE_STORAGE_READ_KEY_ID, _READ_KEY_SECRET    the key that may only read
#   ..._KEY_TOKEN, ..._KEY_EXPIRES                    of either key, when it is a temporary one with a session token
#   TT_CACHE_STORAGE_REGION                           when the URL does not show it
#   TT_CACHE_STORAGE_PROVIDER=azure|s3                when the URL does not show it: *.blob.core.windows.net is Azure, every other host S3
#   TT_CACHE_STORAGE_FILE                             a file with these settings, one per line (~/.config/turboturbo/storage; login.sh writes it).
#                                                     The environment wins, and a file for another URL does not count
# A bad setting never falls back to something else: no credential is loaded, so every cache stays local.
_tt_storage_file() { # settings of the file that the environment does not have -> shell variables, never exported: builds do not see them
  local f=${TT_CACHE_STORAGE_FILE:-${HOME:-}/.config/turboturbo/storage} line k v p url=${TT_CACHE_STORAGE_URL:-}
  local -A file=()
  [ -r "$f" ] || return 0
  while IFS= read -r line || [ -n "$line" ]; do
    line=${line//[$'\r\n\t ']/}; k=${line%%=*}
    case $k in TT_CACHE_STORAGE_*[!A-Z_]*) ;; TT_CACHE_STORAGE_?*) [ "$k" = "$line" ] || file[$k]=${line#*=} ;; esac
  done <"$f"
  url=${url//[$'\r\n\t ']/} v=${file[TT_CACHE_STORAGE_URL]:-}
  while [[ $url == */ ]]; do url=${url%/}; done; while [[ $v == */ ]]; do v=${v%/}; done
  [ -z "$url" ] || [ -z "$v" ] || [ "$url" = "$v" ] || return 0
  # a key comes whole from one place, so that half of one never meets half of another
  for p in TT_CACHE_STORAGE_KEY TT_CACHE_STORAGE_READ_KEY; do
    k=${p}_SECRET; v=${!k:-}
    for k in ID SECRET TOKEN EXPIRES; do
      if [ -n "${v//[$'\r\n\t ']/}" ]; then unset "file[${p}_$k]"; else export -n "${p}_$k="; fi
    done
  done
  for k in "${!file[@]}"; do [ -n "${!k:-}" ] || export -n "$k=${file[$k]}"; done
}
_tt_storage_target() {
  local url=${TT_CACHE_STORAGE_URL:-} provider=${TT_CACHE_STORAGE_PROVIDER:-} host
  TT_CACHE_ACTIVE_BACKEND=none TT_CACHE_ENDPOINT='' TT_CACHE_CONTAINER_NAME='' TT_CACHE_REGION=''
  url=${url//[$'\r\n\t ']/}; while [[ $url == */ ]]; do url=${url%/}; done
  [ -n "$url" ] || { tt_log "set TT_CACHE_STORAGE_URL to enable the remote cache"; return 0; }
  if ! [[ $url =~ ^(https?://([A-Za-z0-9.-]+)(:[0-9]+)?(/[A-Za-z0-9/-]+)?)/([^/]+)$ ]]; then
    tt_log "TT_CACHE_STORAGE_URL is not http(s)://<host>/<bucket or container>: no remote cache"; return 0
  fi
  local endpoint=${BASH_REMATCH[1]} path=${BASH_REMATCH[4]} bucket=${BASH_REMATCH[5]} region=${TT_CACHE_STORAGE_REGION:-}
  host=${BASH_REMATCH[2]}
  if [ -z "$provider" ]; then case $host in *.blob.core.windows.net) provider=azure ;; *) provider=s3 ;; esac; fi
  case $provider in
    azure) [[ $bucket =~ ^[A-Za-z0-9$-]+$ ]] || { tt_log "TT_CACHE_STORAGE_URL: invalid container name: no remote cache"; return 0; } ;;
    s3)
      case $host in
        *.r2.cloudflarestorage.com) region=${region:-auto} ;;
        s3.*.amazonaws.com) host=${host#s3.}; region=${region:-${host%.amazonaws.com}} ;;
      esac
      region=${region:-us-east-1}
      if [ -n "$path" ] || ! [[ $bucket =~ ^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$ && $region =~ ^[a-z0-9-]+$ ]]; then
        tt_log "TT_CACHE_STORAGE_URL or TT_CACHE_STORAGE_REGION is invalid: no remote cache"; return 0
      fi ;;
    *) tt_log "unknown TT_CACHE_STORAGE_PROVIDER='$provider' (want azure|s3): no remote cache"; return 0 ;;
  esac
  TT_CACHE_ACTIVE_BACKEND=$provider TT_CACHE_ENDPOINT=$endpoint TT_CACHE_CONTAINER_NAME=$bucket TT_CACHE_REGION=$region
}
case $- in *x*) set +x; _tt_storage_file; _tt_storage_target; set -x ;; *) _tt_storage_file; _tt_storage_target ;; esac       # a value can be a credential: never traced

# ---- credential handling ------------------------------------------------------------------
# TT_CACHE_SAS holds the loaded credential of either backend, as `name=value&...` fields. Azure: the SAS itself. S3: sp (permissions, in the
# SAS's letters), se (expiry), ak, sk, st (key id, secret, session token), rg (region) - so every check below reads both.
# Each sets TT_CACHE_SAS and never fails; it stays empty when the key is missing, incomplete or malformed.
_tt_load_key() { # <TT_CACHE_STORAGE_KEY | TT_CACHE_STORAGE_READ_KEY>
  local id=${1}_ID secret=${1}_SECRET token=${1}_TOKEN expires=${1}_EXPIRES v sp=racwl       # an S3 key does not show what it may do: its name says it
  TT_CACHE_SAS=
  id=${!id:-} secret=${!secret:-} token=${!token:-} expires=${!expires:-}
  id=${id//[$'\r\n\t ']/} secret=${secret//[$'\r\n\t ']/} token=${token//[$'\r\n\t ']/} expires=${expires//[$'\r\n\t ']/}
  case $TT_CACHE_ACTIVE_BACKEND in
    azure) TT_CACHE_SAS=${secret#\?} ;;
    s3)
      [ -n "$id" ] && [ -n "$secret" ] || return 0
      for v in "$id" "$secret" "$token" "$expires"; do
        case $v in *[!A-Za-z0-9+/=_.:~-]*) tt_log "malformed ${1}: ignored"; return 0 ;; esac
      done
      [ "$1" != TT_CACHE_STORAGE_READ_KEY ] || sp=rl
      TT_CACHE_SAS="sp=$sp&${expires:+se=$expires&}ak=$id&sk=$secret&${token:+st=$token&}rg=$TT_CACHE_REGION" ;;
  esac
  return 0
}
tt_load_sas() { # the key that may write, or the read-only one when that is all there is
  local v=${TT_CACHE_STORAGE_KEY_SECRET:-}
  if [ -n "${v//[$'\r\n\t ']/}" ]; then _tt_load_key TT_CACHE_STORAGE_KEY; else _tt_load_key TT_CACHE_STORAGE_READ_KEY; fi
}
tt_load_sas_ro() { _tt_load_key TT_CACHE_STORAGE_READ_KEY; }       # for components that must never hold write power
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
  [ -n "$TT_CACHE_SAS" ] || { tt_log "$1: no storage key configured; skipping"; return 1; }
  if tt_sas_expired; then tt_log "$1: storage key expired; skipping"; return 1; fi
  return 0
}

# ---- circuit breaker ----------------------------------------------------------------------
# First hard failure writes a marker in the job temp dir; every later cache call in the job (store.sh, the cache service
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
