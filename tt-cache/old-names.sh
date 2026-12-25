# shellcheck shell=bash
# Source me. The command was called `tt` until 2026-12-23, and its settings started with TT_ instead of TT_CACHE_. Without this file a CI that
# still sets the old ones would run without its cache and nobody would notice. An old name still counts when the new one is not set, with
# a warning that names it (never its value). Remove this file, and the old forms in lib.sh, stage.py and gen.py, once nobody uses them.
# A fixed list: other tools have TT_* variables of their own.
_tt_old=(ARCHIVE_BUDGET ARCHIVE_DEPTH AUTO_GEN AZURE_ACCOUNT AZURE_BLOB_ENDPOINT AZURE_CONTAINER AZURE_SAS AZURE_SAS_FILE BENCH_FILE BENCH_PROJECT BUILDKIT_DISK_RESERVE BUILDKIT_MAX_BYTES
  BUILDKIT_RESTORE_BUDGET BUILDKIT_SAVE_BUDGET CONTAINER_RT DEV DEV_SAS_FILE DNCACHE DNCACHE_DEBUG DNCACHE_NATIVE DNCACHE_NATIVE_DIR
  DNCACHE_TIMEOUT DOCKER_RM_TIMEOUT DOCKER_TIMEOUT DOTNET_CONFIGURATION PG_WAIT PNPM_VERSION PROFILE READY_DEADLINE REMOTE_BODY_LIMIT
  REMOTE_CACHE_TIMEOUT REMOTE_CACHE_UPLOAD_TIMEOUT REMOTE_MAX_TIMEOUT REMOTE_MIN_BPS REMOTE_UPLOAD_SIZE_HINT S3_ACCESS S3_BUCKET S3_CREDENTIALS
  S3_CREDENTIALS_FILE S3_CREDENTIALS_RO S3_CREDENTIALS_RO_FILE S3_DEV_FILE S3_ENDPOINT S3_PROFILE S3_REGION SCCACHE_AUTO_INSTALL SCCACHE_URL
  SIZE_BUDGET STORE_DIR STORE_MARGIN_PCT STORE_NUGET STORE_PNPM STORE_RESTORE_BUDGET STORE_UV TOOLS_DIR TURBO_IMAGE TURBO_SERVER TURBO_WATCHDOG
  VERIFY_DIR VERIFY_SAME_PATH VERIFY_SAMPLE WATCHDOG_INTERVAL
  ACCOUNT CONTAINER GH_REPOS KV RESOURCE_GROUP SAS_DAYS SUBSCRIPTION SUBSCRIPTION_NAME
  NO_CACHE:OFF SAVE_BUDGET:BACKGROUND_SAVE_BUDGET)      # <old>:<new> where only the prefix would not do

_tt_old_names() {
  local n old new used=
  for n in "${_tt_old[@]}"; do
    old=TT_${n%:*} new=TT_CACHE_${n#*:}
    if [ -n "${!old+set}" ] && [ -z "${!new+set}" ]; then export "$new=${!old}"; used+=" $old->$new"; fi
  done
  [ -z "$used" ] || echo "[tt-cache] old setting names, please rename:$used" >&2
}
case $- in *x*) set +x; _tt_old_names; set -x ;; *) _tt_old_names ;; esac       # a value can be a credential: never traced
unset _tt_old; unset -f _tt_old_names
