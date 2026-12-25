# Source me:  . tt-cache/sccache.env.sh     (safe under `set -e`: always returns 0; xtrace is suspended while it runs)
# Configures sccache (pinned 0.21.0) to use Azure Blob (container cache, prefix sccache/) with a SAS token, or S3 (TT_CACHE_BACKEND=s3, lib.sh).
#   TT_CACHE_AZURE_SAS | TT_CACHE_AZURE_SAS_FILE   SAS token (ci.sas or dev.sas)
#   TT_CACHE_AZURE_ACCOUNT / TT_CACHE_AZURE_BLOB_ENDPOINT / TT_CACHE_AZURE_CONTAINER   target override
#   TT_CACHE_SCCACHE_AUTO_INSTALL=1          if sccache != 0.21.0, fetch the sha256-verified pinned build (install-sccache.sh)
# Remote is read-only unless TT_CACHE_WRITE=1 AND the SAS actually carries write ('w') permission.
# SAS unusable / storage unreachable (5 s probe) / job circuit breaker open => sccache stays on its local disk cache.
# Daemon: never reuses or stops a server of unknown config. The job gets its own (SCCACHE_SERVER_UDS in a private mktemp dir)
# and a fresh server is started with the job's settings (a previous job-owned one is stopped first); if that server fails to initialise the remote, the azure variables are
# unset and a local-only server is started instead.
# NB: sccache only accepts the SAS through the env var SCCACHE_AZURE_CONNECTION_STRING (inherited by child processes,
# never put on a command line by us). S3 settings and keys go to the job's server process only: the build's own AWS_* stay as they are.

_tt_x=; case $- in *x*) _tt_x=1 ;; esac
set +x
_tt_here=$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" 2>/dev/null && pwd) || _tt_here=

# every external call is capped by the shared cache budget (TT_CACHE_DEADLINE, epoch seconds, set by `tt-cache run`; see lib.sh tt_cap)
_tt_t() { if [ -n "${TT_CACHE_DEADLINE:-}" ]; then tt_cap "$1"; else echo "$1"; fi; }

# starts the job's server; for S3 with the bucket and the key in that process's environment (never argv: `env` would show them).
# No idle timeout there: a client that finds its server gone starts a new one, without these settings.
_tt_sccache_start() (
  if [ "${#s3env[@]}" -gt 0 ]; then
    unset AWS_PROFILE AWS_ROLE_ARN AWS_WEB_IDENTITY_TOKEN_FILE AWS_SESSION_TOKEN
    export "${s3env[@]}" SCCACHE_IDLE_TIMEOUT=0
    AWS_ACCESS_KEY_ID=$(tt_sas_field ak); AWS_SECRET_ACCESS_KEY=$(tt_sas_field sk); export AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY
    if tt_sas_has st; then AWS_SESSION_TOKEN=$(tt_sas_field st); export AWS_SESSION_TOKEN; fi
  fi
  timeout "$(_tt_t 20)" sccache --start-server >/dev/null 2>&1
)

_tt_sccache_setup() {
  local want=0.21.0 ver bin dir remote= where=azblob s3env=()
  [ "${TT_CACHE_BACKEND:-azure}" = azure ] || unset SCCACHE_BUCKET SCCACHE_REGION SCCACHE_ENDPOINT SCCACHE_S3_RW_MODE SCCACHE_S3_KEY_PREFIX SCCACHE_S3_USE_SSL SCCACHE_S3_NO_CREDENTIALS
  unset SCCACHE_AZURE_CONNECTION_STRING SCCACHE_AZURE_BLOB_CONTAINER SCCACHE_AZURE_KEY_PREFIX SCCACHE_AZURE_RW_MODE
  [ -n "$_tt_here" ] && [ -f "$_tt_here/lib.sh" ] || { echo "sccache: tt-cache/lib.sh not found -> local only" >&2; return 0; }
  # shellcheck source=lib.sh
  . "$_tt_here/lib.sh" || return 0
  if [ -n "${TT_CACHE_DEADLINE:-}" ] && ! tt_budget_ok; then
    echo "sccache: cache budget already spent -> not using sccache" >&2; [ "${RUSTC_WRAPPER:-}" = sccache ] && unset RUSTC_WRAPPER; return 0
  fi
  PATH=:$PATH:; PATH=${PATH//":$_tt_here/sccache-wrap:"/:}; PATH=${PATH#:}; PATH=${PATH%:}    # sourced before: look past our own wrapper
  # pinned binary: prefer the tool dir, accept PATH sccache only if it is exactly the pinned version
  dir=${TT_CACHE_TOOLS_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/tt-cache/bin}
  [ -x "$dir/sccache" ] && case ":$PATH:" in *":$dir:"*) ;; *) PATH="$dir:$PATH" ;; esac
  ver=$(timeout "$(_tt_t 5)" sccache --version 2>/dev/null | awk '{print $2}')
  if [ "$ver" != "$want" ] && [ "${TT_CACHE_SCCACHE_AUTO_INSTALL:-0}" = 1 ]; then
    if dir=$(timeout "$(_tt_t 120)" bash "$_tt_here/install-sccache.sh" 2>/dev/null) && [ -n "$dir" ]; then
      PATH="$dir:$PATH"; ver=$(timeout "$(_tt_t 5)" sccache --version 2>/dev/null | awk '{print $2}')
    fi
  fi
  if [ "$ver" != "$want" ]; then
    echo "sccache: ${ver:+found $ver, }need exactly $want (run tt-cache/install-sccache.sh or set TT_CACHE_SCCACHE_AUTO_INSTALL=1) -> not using sccache" >&2
    [ "${RUSTC_WRAPPER:-}" = sccache ] && unset RUSTC_WRAPPER
    return 0
  fi
  # cargo runs sccache through sccache-wrap/, which lets compiles hit in another checkout folder where that is safe (TT_CACHE_CHECKOUT, set by
  # `tt-cache run`; without it the wrapper changes nothing)
  TT_CACHE_SCCACHE_BIN=$(command -v sccache) && export TT_CACHE_SCCACHE_BIN
  if [ -x "$_tt_here/sccache-wrap/sccache" ]; then PATH="$_tt_here/sccache-wrap:$PATH"; fi
  if command -v cargo >/dev/null 2>&1; then export RUSTC_WRAPPER=sccache CARGO_INCREMENTAL=0; fi
  tt_load_sas
  if tt_sas_usable sccache && ! tt_breaker_open && tt_probe; then
    remote=1
    if [ "$TT_CACHE_ACTIVE_BACKEND" = s3 ]; then
      where="s3, "
      s3env=(SCCACHE_BUCKET="$TT_CACHE_CONTAINER_NAME" SCCACHE_REGION="$TT_CACHE_REGION" SCCACHE_ENDPOINT="$TT_CACHE_ENDPOINT" SCCACHE_S3_KEY_PREFIX=sccache SCCACHE_S3_RW_MODE=READ_ONLY)
      if tt_writer; then s3env[4]=SCCACHE_S3_RW_MODE=READ_WRITE; fi
      echo "sccache: s3 remote (${s3env[4]#*=})" >&2
    else
      export SCCACHE_AZURE_CONNECTION_STRING="BlobEndpoint=${TT_CACHE_ENDPOINT};SharedAccessSignature=${TT_CACHE_SAS}"
      export SCCACHE_AZURE_BLOB_CONTAINER=$TT_CACHE_CONTAINER_NAME
      export SCCACHE_AZURE_KEY_PREFIX=sccache
      if tt_writer; then export SCCACHE_AZURE_RW_MODE=READ_WRITE; else export SCCACHE_AZURE_RW_MODE=READ_ONLY; fi
      echo "sccache: azure remote (${SCCACHE_AZURE_RW_MODE})" >&2
    fi
  else
    echo "sccache: remote unavailable/unconfigured -> local disk cache only" >&2
  fi
  # Job-owned server on a unix socket inside a FRESH private mktemp dir (never a shared per-user path). The ownership record
  # (.tt-owner) lives in that same dir; TT_CACHE_SCCACHE_DIR (exported) lets a re-source in the same job stop our previous server.
  # A daemon of unknown config on any other endpoint is never reused or stopped.
  local sd=${TT_CACHE_SCCACHE_DIR:-}
  if [ -n "$sd" ] && [ -d "$sd" ] && [ ! -L "$sd" ] && [ -O "$sd" ] && [ -f "$sd/.tt-owner" ]; then
    SCCACHE_SERVER_UDS="$sd/s" timeout "$(_tt_t 10)" sccache --stop-server >/dev/null 2>&1
    rm -rf -- "$sd"
  fi
  sd=$(umask 077; mktemp -d "${TMPDIR:-/tmp}/tt-sccache.XXXXXX" 2>/dev/null) && : > "$sd/.tt-owner" || sd=
  export TT_CACHE_SCCACHE_DIR=$sd
  if [ -z "$sd" ]; then
    echo "sccache: cannot create a job-private server dir -> not using sccache" >&2
    unset SCCACHE_AZURE_CONNECTION_STRING SCCACHE_AZURE_BLOB_CONTAINER SCCACHE_AZURE_KEY_PREFIX SCCACHE_AZURE_RW_MODE RUSTC_WRAPPER; return 0
  fi
  unset SCCACHE_SERVER_PORT; export SCCACHE_SERVER_UDS="$sd/s"
  if ! _tt_sccache_start; then
    if [ -n "$remote" ]; then
      echo "sccache: server failed to start with the $TT_CACHE_ACTIVE_BACKEND remote -> remote disabled for this job" >&2
      unset SCCACHE_AZURE_CONNECTION_STRING SCCACHE_AZURE_BLOB_CONTAINER SCCACHE_AZURE_KEY_PREFIX SCCACHE_AZURE_RW_MODE
      timeout "$(_tt_t 20)" sccache --start-server >/dev/null 2>&1 && return 0
    fi
    echo "sccache: server failed to start -> not using sccache" >&2; unset RUSTC_WRAPPER; return 0
  fi
  # sccache reports the azure backend as "azblob", S3 as "s3"
  if [ -n "$remote" ] && ! timeout "$(_tt_t 10)" sccache --show-stats 2>/dev/null | grep -qi "$where"; then
    echo "sccache: $TT_CACHE_ACTIVE_BACKEND remote did not initialise -> remote disabled for this job (local disk only)" >&2
    timeout "$(_tt_t 10)" sccache --stop-server >/dev/null 2>&1   # our own job server only
    unset SCCACHE_AZURE_CONNECTION_STRING SCCACHE_AZURE_BLOB_CONTAINER SCCACHE_AZURE_KEY_PREFIX SCCACHE_AZURE_RW_MODE
    timeout "$(_tt_t 20)" sccache --start-server >/dev/null 2>&1 || unset RUSTC_WRAPPER
  fi
  return 0
}
_tt_sccache_setup || true
unset -f _tt_sccache_setup _tt_sccache_start _tt_t
unset _tt_here
if [ -n "$_tt_x" ]; then unset _tt_x; set -x; else unset _tt_x; fi
return 0 2>/dev/null || exit 0
