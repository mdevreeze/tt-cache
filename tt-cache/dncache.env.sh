# Source me (bin/tt-cache, after the decisive checks):  TT_CACHE_GEN=<.turboturbo> . tt-cache/dncache.env.sh
# Configures the .NET per-project compile cache (tt-gen/dncache.py + tt-dotnet/TtCompileCache.cs) for this job. Safe under set -e,
# always returns 0, xtrace suspended while the SAS is handled. Exports:
#   TT_CACHE_DNCACHE_DIR        local entries. A writer (trusted CI + TT_CACHE_WRITE=1 + a SAS with 'w', see lib.sh tt_writer) gets an
#                         EMPTY private dir: what it uploads was compiled in this job, and what it reads comes from the shared cache
#                         only, never from an earlier (possibly dirty) build on this agent. Everyone else: $TT_CACHE_GEN/.dncache (entries
#                         not used for 14 days are pruned here).
#   TT_CACHE_DNCACHE_REMOTE     <endpoint>/<container>/dotnet  (blob prefix dotnet/, inside the container the 14-day lifecycle rule covers)
#   TT_CACHE_DNCACHE_SAS_FILE   a private (0600, job dir) copy of the READ-ONLY SAS (TT_CACHE_SAS_RO[_FILE], S3: TT_CACHE_S3_CREDENTIALS_RO[_FILE]; the main one when there is no
#                         separate one): the MSBuild processes only ever read, and never see a token in their environment
#   TT_CACHE_DNCACHE_JOB_DIR    the job's circuit-breaker dir (lib.sh): a remote outage seen by MSBuild trips it for the whole job
#   TT_CACHE_DNCACHE_WRITER=1   this run may upload its new entries (tt-cache/dncache-save.sh, after the build, off the critical path)
_tt_x=; case $- in *x*) _tt_x=1 ;; esac
set +x
_tt_dnc_setup() {
  local here jd f
  unset TT_CACHE_DNCACHE_REMOTE TT_CACHE_DNCACHE_SAS_FILE TT_CACHE_DNCACHE_JOB_DIR TT_CACHE_DNCACHE_WRITER TT_CACHE_DNCACHE_PRIVATE
  here=$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" 2>/dev/null && pwd) || return 0
  # shellcheck source=lib.sh
  . "$here/lib.sh" || return 0
  jd=$(tt_job_dir) || jd=
  export TT_CACHE_DNCACHE_JOB_DIR=$jd
  tt_load_sas
  if tt_writer && [ -n "$jd" ] && f=$(umask 077; mktemp -d "$jd/dncache.XXXXXX" 2>/dev/null); then
    export TT_CACHE_DNCACHE_DIR=$f TT_CACHE_DNCACHE_WRITER=1 TT_CACHE_DNCACHE_PRIVATE=$f
  else
    export TT_CACHE_DNCACHE_DIR=${TT_CACHE_GEN:?}/.dncache
    [ -d "$TT_CACHE_DNCACHE_DIR" ] && find "$TT_CACHE_DNCACHE_DIR" -name '*.zip' -mtime +14 -delete 2>/dev/null
  fi
  tt_load_sas_ro
  [ -n "$TT_CACHE_SAS" ] || tt_load_sas
  if [ -n "$jd" ] && tt_sas_usable "dotnet compile cache" && ! tt_breaker_open \
     && f=$(umask 077; mktemp "$jd/dncache-sas.XXXXXX" 2>/dev/null); then
    printf '%s' "$TT_CACHE_SAS" > "$f"          # S3: the fields of lib.sh tt_load_s3_from; the task signs its own requests with them
    export TT_CACHE_DNCACHE_REMOTE="$TT_CACHE_ENDPOINT/$TT_CACHE_CONTAINER_NAME/dotnet" TT_CACHE_DNCACHE_SAS_FILE=$f
  fi
  TT_CACHE_SAS=
  return 0
}
_tt_dnc_setup || true
unset -f _tt_dnc_setup
if [ -n "$_tt_x" ]; then unset _tt_x; set -x; else unset _tt_x; fi
return 0 2>/dev/null || exit 0
