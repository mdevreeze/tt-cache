#!/usr/bin/env bash
# Package-store cache in Azure Blob or S3 (thin wrapper: restore into an EMPTY store, save a store this job built from empty):
#   store.sh restore|save|bench <pnpm|uv|nuget> <lockfile...>
#
#   switch TT_CACHE_STORE_<TOOL>=auto|on|off (default auto). auto = enabled only if the repo's committed
#          <repo>/.tt-cache/bench.json (written by `store.sh bench`) records restore+install < fresh install by
#          TT_CACHE_STORE_MARGIN_PCT (10) %. No bench record => OFF. (Hosted-runner measurements: restore loses for pnpm/uv, wins for NuGet.)
#   blob   cache/<tool>/<key>.tar.zst   (+ blob metadata sha256/size set at upload, verified on restore)
#   key    sha256 of a framed manifest (TT_CACHE_DEBUG=1 prints it): per line `kind b64(field) b64(field)...`:
#            repo-relative lockfile path + sha256, toolchain versions resolved in the lockfile's directory
#            (node+pnpm | uv+python | dotnet SDK), allowlisted env vars, os/arch. Missing toolchain => skip.
#   restore  into a FRESH private per-job store dir (mktemp under the job temp dir; or TT_CACHE_STORE_DIR if that is missing/empty - restore-only, such a store is never saved,
#          a populated TT_CACHE_STORE_DIR = warm: skipped, no marker). NuGet uses the fixed <job dir>/store-nuget/store instead of the
#          random dir when this job can create store-nuget itself (mkdir, never reused or removed), so the path is the same in every
#          job with the same job dir; otherwise the random dir. On hit AND miss it prints the env the caller must export
#          (eval it) so the installer uses that dir: pnpm npm_config_store_dir | uv UV_CACHE_DIR | nuget NUGET_PACKAGES.
#          The WHOLE operation runs under an outer `timeout --kill-after=2` (TT_CACHE_RESTORE_BUDGET 30 s + 2). download -> verify (size, sha256, zstd -t, member
#          types/names) -> extract into a sibling staging dir -> symlinks must resolve inside -> ONE rename.
#          The restore leaves a marker (job temp dir) = key + dir + device:inode of the store this job created, ONE per restored
#          dir: its name binds key + the exported value, so several restores of one key in one job dir never share a marker.
#   save   only with TT_CACHE_WRITE=1, a credential with 'w', AND the marker of the store THIS CALLER restored: the store is found
#          from the caller's own env (the value the restore exported: NUGET_PACKAGES | UV_CACHE_DIR | npm_config_store_dir),
#          never from "the latest restore of this key"; absent env, no marker for that value, or a marker whose key, value or dir
#          identity does not match => refused (so the archive is an isolated store built from the lockfile only). Allowlisted subtrees + credential filename filters as a second layer. Budget
#          TT_CACHE_SAVE_BUDGET (120 s) covers the whole operation (outer timeout +2 s); run it backgrounded after the build.
#   bench  restore + offline install-from-restored vs fresh install; merges the result into <repo>/.tt-cache/bench.json.
#   NEVER fails the build: every problem is logged and the script exits 0.
#
# Env:
#   TT_CACHE_AZURE_SAS | TT_CACHE_AZURE_SAS_FILE   SAS token (ci.sas / dev.sas)
#   TT_CACHE_AZURE_ACCOUNT | TT_CACHE_AZURE_BLOB_ENDPOINT | TT_CACHE_AZURE_CONTAINER   target override
#   TT_CACHE_BACKEND=s3 with TT_CACHE_S3_BUCKET, TT_CACHE_S3_CREDENTIALS[_FILE], ...   use S3 instead (lib.sh)
#   TT_CACHE_STORE_DIR            restore into this (missing/empty) dir instead of a job-created mktemp one; save then refuses (not job-created)
#   TT_CACHE_CONNECT_TIMEOUT (5)  TT_CACHE_SPEED_LIMIT (102400 B/s) TT_CACHE_SPEED_TIME (8 s): abort a stalled transfer
#   TT_CACHE_MAX_TIME (600, per-transfer cap, further capped by the operation budget)  TT_CACHE_META_TIME (8, HEAD)
#   TT_CACHE_PAR_THRESHOLD (8388608) TT_CACHE_PAR_PARTS (8)  parallel ranged download / block upload above this size
#   TT_CACHE_ZSTD_LEVEL (3)  TT_CACHE_TIMINGS_DIR (.tt-cache/timings)  TT_CACHE_SALT  TT_CACHE_DEBUG=1
#   TT_CACHE_DRY_RUN=1      save: pack + scan but do not upload (TT_CACHE_KEEP_ARCHIVE=<file> keeps the archive)
set +x   # secrets are handled below; never trace them
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
. "$HERE/lib.sh"

MAXT=${TT_CACHE_MAX_TIME:-600}
METAT=${TT_CACHE_META_TIME:-8}
LEVEL=${TT_CACHE_ZSTD_LEVEL:-3}
STORE_PATH=
TIMINGS=${TT_CACHE_TIMINGS_DIR:-.tt-cache/timings}
MAXPUT=${TT_CACHE_MAX_UPLOAD_BYTES:-4000000000}
PAR_THRESHOLD=${TT_CACHE_PAR_THRESHOLD:-8388608}
PAR_PARTS=${TT_CACHE_PAR_PARTS:-8}
RESTORE_BUDGET=${TT_CACHE_RESTORE_BUDGET:-30}
SAVE_BUDGET=${TT_CACHE_SAVE_BUDGET:-120}
MARGIN=${TT_CACHE_STORE_MARGIN_PCT:-10}
log() { tt_log "$*"; }
now_ms() { tt_now_ms; }

mode=${1:-}; tool=${2:-}; shift 2 2>/dev/null || true
lockfiles=("$@")
case $mode in restore|save|bench) ;; *) echo "usage: $0 restore|save|bench <pnpm|uv|nuget> <lockfile...>" >&2; exit 0 ;; esac

case $mode in
  restore|save)  # bound the WHOLE operation (key computation, probes, transfer, pack, promote); never fail the build
    if [ -z "${TT_CACHE_STORE_INNER:-}" ]; then
      b=$RESTORE_BUDGET; [ "$mode" = save ] && b=$SAVE_BUDGET
      TT_CACHE_STORE_INNER=1 timeout --kill-after=2 $((b + 2)) bash "${BASH_SOURCE[0]}" "$mode" "$tool" "${lockfiles[@]}"; exit 0
    fi
    tt_budget_start "$RESTORE_BUDGET"; [ "$mode" = save ] && tt_budget_start "$SAVE_BUDGET" ;;
esac
trap 'exit 0' TERM INT
tt_load_sas
WORK=$(mktemp -d "${TMPDIR:-/tmp}/tt-store.XXXXXX" 2>/dev/null) || exit 0
chmod 700 "$WORK" 2>/dev/null
trap 'kill $(jobs -rp) 2>/dev/null; rm -rf "${WORK:?}"' EXIT

write_timing() { # op status hit download_ms extract_ms bytes
  mkdir -p "$TIMINGS" 2>/dev/null || return 0
  local f="$TIMINGS/$tool.json"; [ "$1" = save ] && f="$TIMINGS/$tool.save.json"
  printf '{"tool":"%s","op":"%s","status":"%s","hit":%s,"key":"%s","download_ms":%s,"extract_ms":%s,"bytes":%s%s}\n' \
    "$tool" "$1" "$2" "$3" "${KEY:-}" "$4" "$5" "$6" "${STORE_PATH:+,\"path\":\"$STORE_PATH\"}" > "$f" 2>/dev/null || true
}

# ---- tool specifics -----------------------------------------------------------------------
lockdir() { dirname -- "${lockfiles[0]}"; }
tool_dir() { # resolved in the lockfile's directory (project .npmrc / .python-version / global.json apply)
  case $tool in
    pnpm)  ( cd -- "$(lockdir)" && pnpm store path 2>/dev/null ) || echo "${XDG_DATA_HOME:-$HOME/.local/share}/pnpm/store" ;;
    uv)    ( cd -- "$(lockdir)" && uv cache dir 2>/dev/null ) || echo "${XDG_CACHE_HOME:-$HOME/.cache}/uv" ;;
    nuget) echo "${NUGET_PACKAGES:-$HOME/.nuget/packages}" ;;
  esac
}
# Allowlist: top-level entries of the store that may be archived (globs relative to the store dir).
allow_globs() {
  case $tool in
    pnpm)  echo "files index index.db links" ;;
    uv)    echo "archive-v* wheels-v* simple-v* built-wheels-v*" ;;
    nuget) echo "[!.]*" ;;
  esac
}
# env vars that change store layout/contents (values must not be host paths)
ENV_ALLOW=(TT_CACHE_SALT UV_PYTHON_PREFERENCE UV_COMPILE_BYTECODE npm_config_node_linker PNPM_NODE_LINKER)

repo_root() { git -C "${1:-.}" rev-parse --show-toplevel 2>/dev/null || pwd -P; }

# Manifest line = `kind b64(f1) b64(f2) ...` (base64 has no spaces/newlines, so values can never blur field boundaries).
# Refuses (returns 1) any value that leaks $HOME or the user name.
mline() {
  local out=$1 v usr; shift; usr=$(id -un 2>/dev/null)
  for v in "$@"; do
    case $v in *"$HOME"*) [ "${#HOME}" -gt 1 ] && return 1 ;; esac
    if [ "${#usr}" -ge 3 ]; then case $v in *"$usr"*) return 1 ;; esac; fi
    out+=" $(printf '%s' "$v" | base64 -w0)"
  done
  printf '%s\n' "$out"
}
# Real toolchain versions as manifest lines; returns 1 if a required runtime is missing. Runs in the lockfile's dir.
toolchain() {
  local a b py u
  case $tool in
    pnpm)  a=$(node -v 2>/dev/null) && b=$(pnpm --version 2>/dev/null) && [ -n "$a" ] && [ -n "$b" ] || return 1
           mline rt node "$a" && mline rt pnpm "$b" ;;
    uv)    u=$(uv --version 2>/dev/null | awk '{print $2}') && [ -n "$u" ] || return 1
           py=$(uv python find 2>/dev/null | head -1) && [ -n "$py" ] || return 1
           a=$("$py" -c 'import platform;print(platform.python_implementation()+platform.python_version())' 2>/dev/null) && [ -n "$a" ] || return 1
           mline rt uv "$u" && mline rt python "$a" ;;
    nuget) a=$(dotnet --version 2>/dev/null) && [ -n "$a" ] || return 1
           mline rt dotnet-sdk "$a" ;;
  esac
}
manifest() { # prints the manifest; returns 1 if it cannot be built safely
  local f root abs rel sha v tc l lines=()
  root=$(repo_root "$(lockdir)")
  for f in "${lockfiles[@]}"; do
    abs=$(realpath -- "$f" 2>/dev/null) || return 1
    case $abs in "$root"/*) rel=${abs#"$root"/} ;; *) log "lockfile $f outside repo root; skipping"; return 1 ;; esac
    sha=$(sha256sum -- "$f" | cut -d' ' -f1) || return 1
    l=$(mline lock "$rel" "$sha") || return 1; lines+=("$l")
  done
  tc=$( cd -- "$(lockdir)" && toolchain ) || { log "$tool: required runtime missing/unreadable (or leaks host identity); no cache (skip)"; return 1; }
  printf 'tt-cache-manifest-v3\n'; mline tool "$tool" || return 1
  printf '%s\n' "${lines[@]}" | LC_ALL=C sort
  printf '%s\n' "$tc"
  mline os "$(uname -s | tr '[:upper:]' '[:lower:]')" || return 1; mline arch "$(uname -m)" || return 1
  for v in "${ENV_ALLOW[@]}"; do if [ -n "${!v:-}" ]; then mline env "$v" "${!v}" || return 1; fi; done
  return 0
}
compute_key() {
  local m h
  m=$(manifest) || return 1
  if [ -n "${TT_CACHE_DEBUG:-}" ]; then echo "[tt-cache] manifest for $tool:" >&2; printf '%s\n' "$m" | sed 's/^/[tt-cache]   /' >&2; fi
  h=$(printf '%s\n' "$m" | sha256sum | cut -c1-32)
  KEY="$h-$(uname -s | tr '[:upper:]' '[:lower:]')-$(uname -m)"
}

# ---- enable switch (per store, per repo, from measurement) ------------------------------------------
bench_file() { [ -n "${TT_CACHE_BENCH_FILE:-}" ] && { printf '%s' "$TT_CACHE_BENCH_FILE"; return; }; printf '%s/.tt-cache/bench.json' "$(repo_root "$(lockdir)")"; }
store_enabled() {
  local v=TT_CACHE_STORE_${tool^^} f
  v=${!v:-auto}
  case $v in
    on) return 0 ;; off) log "$tool: store cache OFF (TT_CACHE_STORE_${tool^^}=off)"; return 1 ;;
    auto) ;;
    *) log "$tool: bad TT_CACHE_STORE_${tool^^}='$v' (want auto|on|off); OFF"; return 1 ;;
  esac
  f=$(bench_file)
  if [ -f "$f" ] && command -v jq >/dev/null 2>&1 \
     && jq -e --arg t "$tool" --argjson m "$MARGIN" '.[$t] | (.with_cache_ms*100) < (.fresh_install_ms*(100-$m))' "$f" >/dev/null 2>&1; then
    return 0
  fi
  log "$tool: store cache OFF (auto: no bench record in $f showing >${MARGIN}% win; run 'store.sh bench' and commit it, or TT_CACHE_STORE_${tool^^}=on)"
  return 1
}

# ---- provenance marker: "this job created this store dir (key, dir, device:inode)" ----------------------
store_empty() { [ ! -d "$DIR" ] || [ -z "$(ls -A -- "$DIR" 2>/dev/null)" ]; }
# One marker per restored dir, named after key + the exact value the restore exported (the env var the caller's installer
# and save see), so concurrent restores of one key in one job dir each keep their own and a save finds only its caller's.
export_var() { case $tool in pnpm) echo npm_config_store_dir ;; uv) echo UV_CACHE_DIR ;; nuget) echo NUGET_PACKAGES ;; esac; }
export_val() { if [ "$tool" = pnpm ]; then dirname -- "$1"; else printf '%s\n' "$1"; fi; }   # <store DIR> -> exported value
marker_path() { # <exported value>
  local d h; d=$(tt_job_dir) || return 1
  h=$(printf '%s' "$1" | sha256sum | cut -c1-32) || return 1
  printf '%s/store-%s-%s.%s.marker' "$d" "$tool" "$KEY" "$h"
}
dir_ident() { stat -c %d:%i -- "$1" 2>/dev/null; }

# ---- remote primitives ----------------------------------------------------------------------
# head_blob -> sets H_CODE H_LEN H_SHA H_ETAG
head_blob() {
  H_CODE=000; H_LEN=; H_SHA=; H_ETAG=
  tt_budget_ok || return 0
  H_CODE=$(tt_curl "$(tt_blob_url "$BLOB" HEAD)" -I --max-time "$(tt_cap "$METAT")" -D "$WORK/h" -o /dev/null -w '%{http_code}' 2>/dev/null) || H_CODE=000
  if [ "$H_CODE" = 200 ]; then
    H_LEN=$(tr -d '\r' < "$WORK/h" | awk -F': ' 'tolower($1)=="content-length"{print $2}' | tail -1)
    H_SHA=$(tr -d '\r' < "$WORK/h" | awk -F': ' 'tolower($1)~/^x-(ms|amz)-meta-sha256$/{print $2}' | tail -1)
    H_ETAG=$(tr -d '\r' < "$WORK/h" | awk -F': ' 'tolower($1)=="etag"{print $2}' | tail -1)
  fi
}
# Parallel-transfer helpers. Each job is `( tt_curl_exec ... -w '%{http_code}' > X.rc ) &`.
par_bad() { # <expected> <rcfile...> : true (and PAR_BAD set) if any finished job reported another code
  local e=$1 f c; shift
  for f in "$@"; do [ -s "$f" ] || continue; c=$(cat -- "$f"); [ "$c" = "$e" ] || { PAR_BAD=$c; return 0; }; done
  return 1
}
par_abort() { kill $(jobs -rp) 2>/dev/null; wait 2>/dev/null; }
par_wait() { # <expected> <rcfile...>: first failure kills all siblings and fails fast
  local e=$1 f; shift
  while :; do
    if par_bad "$e" "$@"; then par_abort; return 1; fi
    [ -n "$(jobs -rp)" ] || break
    wait -n 2>/dev/null
  done
  for f in "$@"; do [ "$(cat -- "$f" 2>/dev/null)" = "$e" ] || { PAR_BAD=$(cat -- "$f" 2>/dev/null); PAR_BAD=${PAR_BAD:-000}; return 1; }; done
}
download() { # -> $WORK/a.tar.zst ; uses H_LEN/H_ETAG ; returns 0 ok
  local out=$WORK/a.tar.zst code max n=$PAR_PARTS size=$H_LEN i s e chunk url
  tt_budget_ok || { log "$tool: restore budget spent"; R_STATUS=budget; return 1; }
  max=$(tt_cap "$MAXT"); url=$(tt_blob_url "$BLOB")
  if [ "$size" -lt "$PAR_THRESHOLD" ] || [ "$n" -lt 2 ]; then
    code=$(tt_curl "$url" --max-time "$max" -H "If-Match: $H_ETAG" -o "$out" -w '%{http_code}' 2>"$WORK/err") || code=000
    [ "$code" = 200 ] && return 0
    PAR_BAD=$code
  else
    chunk=$(( (size + n - 1) / n ))
    for ((i=0;i<n;i++)); do
      s=$((i*chunk)); e=$((s+chunk-1)); [ "$e" -ge $((size-1)) ] && e=$((size-1)); [ "$s" -gt "$e" ] && continue
      : > "$WORK/part.$(printf %02d "$i").rc"   # exist before par_wait globs them
      ( tt_curl_exec "$url" --max-time "$max" -r "$s-$e" -H "If-Match: $H_ETAG" \
          -o "$WORK/part.$(printf %02d "$i")" -w '%{http_code}' > "$WORK/part.$(printf %02d "$i").rc" 2>/dev/null ) &
    done
    if par_wait 206 "$WORK"/part.??.rc; then cat "$WORK"/part.?? > "$out" && rm -f "$WORK"/part.*; return; fi
    code=$PAR_BAD; rm -f "$WORK"/part.*
  fi
  if tt_budget_ok; then tt_note_code "$code" download; fi
  log "$tool: download failed http=$code"; return 1
}

# validate archive members: only regular files, dirs, symlinks; no absolute/.. names; no member below a symlink
validate_archive() {
  zstd -dc -q "$1" | tar -t --quoting-style=escape > "$WORK/names" 2>/dev/null || { log "$tool: archive unreadable"; return 1; }
  zstd -dc -q "$1" | tar -tv --quoting-style=escape 2>/dev/null | cut -c1 > "$WORK/types" || return 1
  [ "$(wc -l < "$WORK/names")" = "$(wc -l < "$WORK/types")" ] || { log "$tool: archive listing inconsistent; rejected"; return 1; }
  if grep -q '[^-dl]' "$WORK/types"; then log "$tool: archive has hardlinks/devices/fifos; rejected"; return 1; fi
  if grep -Eq '^/|(^|/)\.\.(/|$)' "$WORK/names"; then log "$tool: archive has absolute or '..' paths; rejected"; return 1; fi
  paste -d '\t' "$WORK/types" "$WORK/names" | awk -F'\t' '
    { n=$2; sub(/^(\.\/)+/,"",n); sub(/\/+$/,"",n); nm[NR]=n; if ($1=="l") L[n]=1 }
    END { for (i=1;i<=NR;i++) { s=nm[i]; while (match(s,/\/[^\/]*$/)) { s=substr(s,1,RSTART-1); if (s in L) exit 1 } } }' \
    || { log "$tool: archive writes through a symlink; rejected"; return 1; }
}
# after extraction: every symlink must fully resolve inside the staging root
validate_links() { # <staging>
  local root; root=$(realpath -- "$1") || return 1
  find "$1" -type l -print0 | xargs -0 -r readlink -m -- | awk -v r="$root" '$0!=r && index($0,r "/")!=1{bad=1} END{exit bad}'
}

do_restore() { # uses DIR BLOB; sets R_* for timing; returns 0 on hit. Caller guarantees DIR is empty/missing + budget started.
  R_STATUS=error; R_DL=0; R_EX=0; R_BYTES=0
  local t0 t1 t2 stage parent
  t0=$(now_ms)
  head_blob
  if [ "$H_CODE" != 200 ]; then
    R_DL=$(( $(now_ms)-t0 ))
    if [ "$H_CODE" = 404 ]; then R_STATUS=miss; log "$tool: MISS ($BLOB) in ${R_DL}ms"
    elif ! tt_budget_ok; then R_STATUS=budget; log "$tool: restore budget spent; continuing without cache"
    else tt_note_code "$H_CODE" head; log "$tool: restore failed http=$H_CODE in ${R_DL}ms; continuing"; fi
    return 1
  fi
  case ${H_LEN:-} in ''|*[!0-9]*) log "$tool: no content-length; rejected"; return 1 ;; esac
  [ -n "$H_SHA" ] || { log "$tool: blob has no sha256 metadata (unverifiable); rejected"; R_STATUS=unverifiable; return 1; }
  download || { R_DL=$(( $(now_ms)-t0 )); [ "$R_STATUS" = error ] && R_STATUS=download-error; return 1; }
  t1=$(now_ms); R_DL=$((t1-t0))
  R_BYTES=$(stat -c %s "$WORK/a.tar.zst" 2>/dev/null || echo 0)
  if [ "$R_BYTES" != "$H_LEN" ]; then log "$tool: size mismatch ($R_BYTES != $H_LEN); rejected"; R_STATUS=corrupt; return 1; fi
  if [ "$(sha256sum "$WORK/a.tar.zst" | cut -d' ' -f1)" != "$H_SHA" ]; then log "$tool: sha256 mismatch; rejected"; R_STATUS=corrupt; return 1; fi
  zstd -tq "$WORK/a.tar.zst" 2>/dev/null || { log "$tool: zstd -t failed; rejected"; R_STATUS=corrupt; return 1; }
  validate_archive "$WORK/a.tar.zst" || { R_STATUS=rejected; return 1; }
  tt_budget_ok || { log "$tool: restore budget spent before extract; skipping"; R_STATUS=budget; return 1; }
  parent=$(dirname -- "$DIR"); mkdir -p -- "$parent" 2>/dev/null || { log "$tool: cannot create $parent"; return 1; }
  stage=$(mktemp -d "$parent/.tt-stage.XXXXXX") || { log "$tool: cannot create staging dir"; return 1; }
  if ! { zstd -dc -T0 -q "$WORK/a.tar.zst" | tar -x -C "$stage" --no-same-owner --no-same-permissions; }; then
    log "$tool: extract failed; store untouched"; rm -rf "${stage:?}"; R_STATUS=extract-error; return 1; fi
  if ! validate_links "$stage"; then log "$tool: symlink escapes root; rejected"; rm -rf "${stage:?}"; R_STATUS=rejected; return 1; fi
  tt_budget_ok || { log "$tool: restore budget spent before promote; store untouched"; rm -rf "${stage:?}"; R_STATUS=budget; return 1; }
  rmdir -- "$DIR" 2>/dev/null   # empty dir -> gone (fails harmlessly if missing or populated meanwhile)
  mv -T -- "$stage" "$DIR" 2>/dev/null || { rm -rf "${stage:?}"; log "$tool: promote failed (store populated meanwhile?); store untouched"; R_STATUS=promote-error; return 1; }
  t2=$(now_ms); R_EX=$((t2-t1)); R_STATUS=hit
  log "$tool: HIT $BLOB ${R_BYTES}B download=${R_DL}ms verify+extract=${R_EX}ms -> $DIR"
  return 0
}
cmd_restore() {
  local mk root rid= mode=own d val
  tt_job_dir >/dev/null || { log "$tool: no job temp dir; cannot track store provenance; skipping"; R_STATUS=no-jobdir; return 1; }
  if [ -n "${TT_CACHE_STORE_DIR:-}" ]; then
    DIR=$TT_CACHE_STORE_DIR; root=; mode=override   # restore-only: a shared dir is never proof of an isolated store, so save refuses it
    if ! store_empty; then log "$tool: store $DIR already populated (warm); restore skipped, will not be saved"; R_STATUS=skipped-warm; return 1; fi
  else
    d=$(tt_job_dir) || { log "$tool: no job temp dir; skipping"; R_STATUS=no-jobdir; return 1; }
    # NuGet: the same path in every job (keys of .NET compiles that see real package paths name the folder). Claimed only by an
    # atomic mkdir of a dir that does not exist yet, so it is still fresh and private; never reused, emptied or deleted. Taken
    # (an earlier run of this job dir, a concurrent job, anything already there) => a random private dir as before.
    root=
    if [ "$tool" = nuget ]; then
      if ( umask 077; mkdir -- "$d/store-nuget" ) 2>/dev/null; then root=$d/store-nuget; STORE_PATH=stable
      else STORE_PATH=private; log "$tool: stable store dir $d/store-nuget already exists (earlier run in this job dir or a concurrent job); left untouched, using a private random dir - .NET compile keys that name the NuGet folder will not match other jobs"; fi
    fi
    [ -n "$root" ] || root=$(mktemp -d "$d/store-$tool.XXXXXX") || { log "$tool: cannot create a private store dir; skipping"; R_STATUS=no-jobdir; return 1; }
    rid=$(dir_ident "$root")   # identity recorded at creation; the store lives in a child so restore never replaces $root
    DIR=$root/store; [ "$tool" = pnpm ] && DIR=$root/$(basename -- "$(tool_dir)")
  fi
  val=$(export_val "$DIR"); mk=$(marker_path "$val") || { log "$tool: no job temp dir; cannot track store provenance; skipping"; R_STATUS=no-jobdir; return 1; }
  rm -f -- "$mk"   # only ever this dir's own marker (a reused TT_CACHE_STORE_DIR path); markers of other dirs are never touched
  do_restore; local rc=$?
  [ -d "$DIR" ] || mkdir -p -- "$DIR" 2>/dev/null
  if [ -d "$DIR" ] && [ ! -L "$DIR" ]; then
    # written whole then renamed, so a concurrent save never reads half a marker
    if printf '%s\n%s\n%s\n%s\n%s\n%s\n' "$DIR" "$root" "$rid" "$mode" "$KEY" "$val" > "$mk.$$.tmp" 2>/dev/null && mv -f -- "$mk.$$.tmp" "$mk"; then
      printf 'export %s=%q\n' "$(export_var)" "$val"
    else rm -f -- "$mk.$$.tmp"; log "$tool: cannot write the restore marker; store not exported"; fi
  fi
  return $rc
}

# ---- save -------------------------------------------------------------------------------------
# credential-ish names never archived, wherever they appear (find -iname patterns)
SECRET_NAMES=( '.env' '.env.*' '*.env' '.npmrc' '.yarnrc' '.yarnrc.yml' '.pnpmrc' 'nuget.config' '.netrc' '_netrc' '.pypirc'
  'pip.conf' '.git-credentials' 'credentials' 'credentials.*' '*.credentials' '.dockercfg' '.htpasswd' 'id_rsa*' 'id_ed25519*'
  'id_ecdsa*' '*.p12' '*.pfx' '*.jks' '*.keystore' 'secrets.*' '*.secret' '*.secrets' '.aws' '.azure' '.ssh' '.gnupg' )
protected_dir() { # refuse to archive /, $HOME, the repo root, cwd, or any ancestor of them
  local d p
  d=$(realpath -m -- "$1") || return 0
  for p in / "$HOME" "$PWD" "$(repo_root .)"; do
    p=$(realpath -m -- "$p" 2>/dev/null) || continue
    case "$p/" in "$d"/*) return 0 ;; esac
  done
  return 1
}
build_list() { # writes NUL-separated relative paths allowed into the archive -> $WORK/list
  local g e entries=() prune=() n
  ( cd -- "$DIR" || exit 1
    shopt -s nullglob
    for g in $(allow_globs); do for e in $g; do printf '%s\0' "$e"; done; done ) > "$WORK/entries" 2>/dev/null
  mapfile -d '' entries < "$WORK/entries"
  [ ${#entries[@]} -gt 0 ] || return 1
  for n in "${SECRET_NAMES[@]}"; do prune+=( -iname "$n" -o ); done
  prune+=( -name $'*\n*' )
  ( cd -- "$DIR" && find "${entries[@]}" \( "${prune[@]}" \) -prune -o \
      \( -type f -o -type d -o -type l \) ! \( -type l -lname '/*' \) -print0 ) > "$WORK/list" 2>/dev/null
  # key material: drop *.pem / *.key files that actually contain a private key (certs such as certifi's bundle stay)
  ( cd -- "$DIR" && find "${entries[@]}" \( -iname '*.pem' -o -iname '*.key' \) -type f -print0 \
      | xargs -0 -r grep -lZ -e 'PRIVATE KEY-----' -- 2>/dev/null ) > "$WORK/keyfiles" 2>/dev/null || true
  if [ -s "$WORK/keyfiles" ]; then
    tr '\0' '\n' < "$WORK/keyfiles" > "$WORK/keyfiles.txt"
    grep -zvxFf "$WORK/keyfiles.txt" "$WORK/list" > "$WORK/list2" 2>/dev/null || true
    mv "$WORK/list2" "$WORK/list"
  fi
  [ -s "$WORK/list" ]
}
# S3 upload, same contract as put_blob (S3's 200 is reported as 201, a create). The object only appears with the final request, which
# carries If-None-Match:* like Azure's block-list commit; an upload that does not get there is aborted (else S3 keeps, and bills, its parts
# until the bucket's lifecycle rule removes them).
put_blob_s3() { # file size sha
  local f=$1 size=$2 sha=$3 meta=("x-amz-meta-sha256: $3" "x-amz-meta-size: $2") mh url code id b i=0 bs broke=0 etag err urls=() parts=()
  mh=(-H "${meta[0]}" -H "${meta[1]}" -H 'Content-Type: application/octet-stream')
  tt_budget_ok || { echo budget; return; }
  if [ "$size" -lt "$PAR_THRESHOLD" ]; then
    url=$(tt_blob_url "$BLOB" PUT "" "${meta[@]}")
    code=$(tt_curl "$url" --max-time "$(tt_cap "$MAXT")" -X PUT "${mh[@]}" -H 'If-None-Match: *' -H 'Expect:' -T "$f" -o /dev/null -w '%{http_code}' 2>/dev/null) || code=000
    if [ "$code" = 000 ] && ! tt_budget_ok; then code=budget; fi
    [ "$code" != 200 ] || code=201
    echo "$code"; return
  fi
  url=$(tt_blob_url "$BLOB" POST uploads= "${meta[@]}")
  code=$(tt_curl "$url" --max-time "$(tt_cap "$METAT")" -X POST "${mh[@]}" --data-binary '' -o "$WORK/mpu.xml" -w '%{http_code}' 2>/dev/null) || code=000
  id=$(sed -n 's/.*<UploadId>\([^<]*\)<.*/\1/p' "$WORK/mpu.xml" 2>/dev/null | head -1)
  case $id in ''|*[!A-Za-z0-9._~+/=-]*) [ "$code" != 200 ] || code=000; echo "$code"; return ;; esac
  id=${id//+/%2B}; id=${id//\//%2F}; id=${id//=/%3D}
  bs=$(( (size + 48) / 49 )); [ "$bs" -lt 8388608 ] && bs=8388608      # <=49 parts of >=8 MiB (S3's minimum is 5 MiB), PAR_PARTS in flight
  if split -b "$bs" -d -a 5 -- "$f" "$WORK/blk."; then parts=("$WORK"/blk.[0-9]*); else broke=1; fi
  mapfile -t urls < <(for b in "${parts[@]}"; do i=$((i+1)); printf 'PUT\t%s\tpartNumber=%s&uploadId=%s\n' "$BLOB" "$i" "$id"; done | tt_s3_sign)
  for i in "${!parts[@]}"; do
    b=${parts[$i]}
    while [ "$(jobs -rp | wc -l)" -ge "$PAR_PARTS" ]; do wait -n 2>/dev/null; done
    if par_bad 200 "$WORK"/blk.*.rc || ! tt_budget_ok; then broke=1; break; fi
    : > "$b.rc"   # exist before par_wait globs them
    ( tt_curl_exec "${urls[$i]:-}" --max-time "$(tt_cap "$MAXT")" -X PUT -H 'Expect:' -T "$b" -D "$b.hdr" -o /dev/null -w '%{http_code}' > "$b.rc" 2>/dev/null ) &
  done
  if [ "$broke" = 1 ] || ! par_wait 200 "$WORK"/blk.*.rc; then
    par_abort; code=${PAR_BAD:-000}
  else
    { printf '<CompleteMultipartUpload xmlns="http://s3.amazonaws.com/doc/2006-03-01/">'
      for i in "${!parts[@]}"; do
        etag=$(tr -d '\r' < "${parts[$i]}.hdr" | awk -F': ' 'tolower($1)=="etag"{print $2}' | tail -1)
        printf '<Part><PartNumber>%s</PartNumber><ETag>%s</ETag></Part>' "$((i+1))" "$etag"
      done
      printf '</CompleteMultipartUpload>'; } > "$WORK/complete.xml"
    url=$(tt_blob_url "$BLOB" POST "uploadId=$id"); code=000
    if tt_budget_ok; then
      code=$(tt_curl "$url" --max-time "$(tt_cap "$MAXT")" -X POST -H 'If-None-Match: *' -H 'Content-Type: application/xml' \
        --data-binary "@$WORK/complete.xml" -o "$WORK/complete.out" -w '%{http_code}' 2>/dev/null) || code=000
    fi
    if [ "$code" = 200 ]; then      # S3 may answer 200 first and report the failure in the body
      if grep -q '<CompleteMultipartUploadResult' "$WORK/complete.out"; then echo 201; return; fi
      err=$(sed -n 's/.*<Code>\([^<]*\)<.*/\1/p' "$WORK/complete.out" | head -1)
      case $err in PreconditionFailed) code=412 ;; ConditionalRequestConflict) code=409 ;; *) code=500 ;; esac
    fi
  fi
  tt_budget_ok || code=budget
  tt_curl "$(tt_blob_url "$BLOB" DELETE "uploadId=$id")" --max-time 2 -X DELETE -o /dev/null 2>/dev/null
  echo "$code"
}
put_blob() { # file size sha -> echoes http code (or "budget" if the operation budget ran out)
  if [ "$TT_CACHE_ACTIVE_BACKEND" = s3 ]; then put_blob_s3 "$@"; return; fi
  local f=$1 size=$2 sha=$3 bs xml b id idq idx=0 uid code broke=0
  if [ "$size" -lt "$PAR_THRESHOLD" ]; then
    tt_budget_ok || { echo budget; return; }
    code=$(tt_curl "$(tt_blob_url "$BLOB")" --max-time "$(tt_cap "$MAXT")" -X PUT -H 'x-ms-blob-type: BlockBlob' -H 'x-ms-version: 2023-11-03' \
      -H 'If-None-Match: *' -H "x-ms-meta-sha256: $sha" -H "x-ms-meta-size: $size" -H 'Expect:' -T "$f" -o /dev/null -w '%{http_code}' 2>/dev/null) || code=000
    if [ "$code" = 000 ] && ! tt_budget_ok; then echo budget; else echo "$code"; fi
    return
  fi
  # Block-list upload: <=49 blocks (>=8 MiB), PAR_PARTS in flight. Block IDs are fixed length and unique to this upload
  # (base64 of "<uuid>-<index>") so concurrent writers of the same key can never mix blocks; the commit lists them as
  # <Uncommitted> explicitly and uses If-None-Match:* so the first committer wins atomically.
  bs=$(( (size + 48) / 49 )); [ "$bs" -lt 8388608 ] && bs=8388608
  split -b "$bs" -d -a 5 -- "$f" "$WORK/blk." || { echo 000; return; }
  uid=$(cat /proc/sys/kernel/random/uuid 2>/dev/null || uuidgen)
  xml='<?xml version="1.0" encoding="utf-8"?><BlockList>'
  for b in "$WORK"/blk.[0-9]*; do
    case $b in *.rc) continue ;; esac
    while [ "$(jobs -rp | wc -l)" -ge "$PAR_PARTS" ]; do wait -n 2>/dev/null; done
    if par_bad 201 "$WORK"/blk.*.rc; then broke=1; break; fi
    id=$(printf '%s-%06d' "$uid" "$idx" | base64 -w0); idx=$((idx+1))
    idq=${id//+/%2B}; idq=${idq//\//%2F}; idq=${idq//=/%3D}
    xml+="<Uncommitted>$id</Uncommitted>"
    tt_budget_ok || { broke=1; break; }
    : > "$b.rc"   # exist before par_wait globs them
    ( tt_curl_exec "$TT_CACHE_ENDPOINT/$TT_CACHE_CONTAINER_NAME/$BLOB?comp=block&blockid=$idq&$TT_CACHE_SAS" --max-time "$(tt_cap "$MAXT")" -X PUT \
        -H 'x-ms-version: 2023-11-03' -H 'Expect:' -T "$b" -o /dev/null -w '%{http_code}' > "$b.rc" 2>/dev/null ) &
  done
  if [ "$broke" = 1 ] || ! par_wait 201 "$WORK"/blk.*.rc; then
    par_abort; if tt_budget_ok; then echo "${PAR_BAD:-000}"; else echo budget; fi; return
  fi
  rm -f "$WORK"/blk.[0-9]*
  xml+='</BlockList>'
  printf '%s' "$xml" > "$WORK/blocklist.xml"
  tt_budget_ok || { echo budget; return; }
  code=$(tt_curl "$TT_CACHE_ENDPOINT/$TT_CACHE_CONTAINER_NAME/$BLOB?comp=blocklist&$TT_CACHE_SAS" --max-time "$(tt_cap "$MAXT")" -X PUT -H 'x-ms-version: 2023-11-03' \
    -H 'If-None-Match: *' -H "x-ms-meta-sha256: $sha" -H "x-ms-meta-size: $size" -H 'Content-Type: application/xml' \
    --data-binary "@$WORK/blocklist.xml" -o /dev/null -w '%{http_code}' 2>/dev/null) || code=000
  echo "$code"
}
do_save() {
  if [ "${TT_CACHE_WRITE:-0}" != 1 ]; then log "$tool: save skipped (TT_CACHE_WRITE!=1)"; return 0; fi
  if ! tt_trusted_ci; then log "$tool: save skipped: TT_CACHE_WRITE=1 needs a trusted CI run (TF_BUILD / GITHUB_ACTIONS, not a fork PR)"; return 0; fi
  if ! tt_sas_can_write; then log "$tool: save skipped: $TT_CACHE_CRED is read-only (sp=$(tt_sas_field sp)); nothing packed"; write_timing save readonly false 0 0 0; return 0; fi
  # the store of THIS caller: the value its restore exported, read back from the caller's own environment
  local mk root ident mode mkey mval var val; var=$(export_var); val=${!var:-}
  if [ -z "$val" ] || [[ $val == *$'\n'* ]]; then
    log "$tool: save refused: $var is not set in this environment, so the store this caller restored is unknown (eval the restore output in the shell that saves) - only the caller's own restored store is published"
    write_timing save no-env false 0 0 0; return 0
  fi
  mk=$(marker_path "$val") || { log "$tool: no job temp dir; save refused"; return 0; }
  DIR=; { read -r DIR; read -r root; read -r ident; read -r mode; read -r mkey; read -r mval; } < "$mk" 2>/dev/null
  if [ -z "${DIR:-}" ]; then
    log "$tool: save refused: this job did not create a store from empty for this key at $var=$val (no restore marker) - only isolated stores are published"
    write_timing save no-marker false 0 0 0; return 0
  fi
  if [ "${mkey:-}" != "$KEY" ] || [ "${mval:-}" != "$val" ] || [ "$(export_val "$DIR")" != "$val" ]; then
    log "$tool: save refused: the restore marker for $var=$val does not match this key and store (stale or foreign marker)"
    write_timing save no-marker false 0 0 0; return 0
  fi
  if [ "${mode:-}" != own ] || [ -z "$root" ] || [ -z "$ident" ]; then
    log "$tool: save refused: store dir was supplied via TT_CACHE_STORE_DIR (not created by this job); only job-created stores are published"; write_timing save no-marker false 0 0 0; return 0
  fi
  case $DIR in "$root"/*) ;; *) root= ;; esac
  if [ -z "$root" ] || [ ! -d "$root" ] || [ -L "$root" ] || [ "$(dir_ident "$root")" != "$ident" ] || [ ! -d "$DIR" ] || [ -L "$DIR" ]; then
    log "$tool: save refused: $DIR is not inside the store dir this job created (missing/replaced)"; write_timing save no-marker false 0 0 0; return 0
  fi
  if protected_dir "$DIR" && [ -z "${TT_CACHE_ALLOW_BROAD_DIR:-}" ]; then log "$tool: refusing to archive $DIR (it is/contains \$HOME, the repo or cwd)"; return 0; fi
  head_blob
  if [ "$H_CODE" = 200 ]; then log "$tool: key exists, skip save ($BLOB)"; write_timing save exists true 0 0 0; return 0; fi
  if [ "$H_CODE" != 404 ]; then tt_budget_ok && tt_note_code "$H_CODE" head; log "$tool: existence check failed http=$H_CODE; skipping save"; write_timing save error false 0 0 0; return 0; fi
  local t0 t1 t2 bytes sha code
  t0=$(now_ms)
  build_list || { log "$tool: no allowlisted content under $DIR; nothing to save"; return 0; }
  tt_budget_ok || { log "$tool: save budget spent; aborted"; return 0; }
  if ! ( set -o pipefail; tar -c --null --no-recursion -C "$DIR" -T "$WORK/list" 2>/dev/null | zstd -T0 "-$LEVEL" -q -o "$WORK/a.tar.zst" ); then
    log "$tool: pack failed or save budget spent; aborted"; return 0; fi
  bytes=$(stat -c %s "$WORK/a.tar.zst"); sha=$(sha256sum "$WORK/a.tar.zst" | cut -d' ' -f1)
  t1=$(now_ms)
  if [ -n "${TT_CACHE_DRY_RUN:-}" ]; then
    log "$tool: DRY RUN packed ${bytes}B sha=${sha:0:12} pack=$((t1-t0))ms (not uploaded)"
    if [ -n "${TT_CACHE_KEEP_ARCHIVE:-}" ]; then cp "$WORK/a.tar.zst" "$TT_CACHE_KEEP_ARCHIVE"; fi
    return 0
  fi
  if [ "$bytes" -gt "$MAXPUT" ]; then log "$tool: archive ${bytes}B > limit; skipping save"; return 0; fi
  head_blob; if [ "$H_CODE" = 200 ]; then log "$tool: key appeared during pack; skip upload"; return 0; fi
  tt_budget_ok || { log "$tool: save budget spent before upload; aborted"; return 0; }
  code=$(put_blob "$WORK/a.tar.zst" "$bytes" "$sha"); t2=$(now_ms)
  case $code in
    201) log "$tool: SAVED $BLOB ${bytes}B pack=$((t1-t0))ms upload=$((t2-t1))ms"; write_timing save saved false "$((t2-t1))" "$((t1-t0))" "$bytes" ;;
    409|412) log "$tool: key appeared concurrently; ok (wasted upload ${bytes}B)" ;;
    429) log "$tool: storage refused the upload as too frequent (429; R2: another job is writing this key); continuing"; write_timing save error false 0 0 0 ;;
    403) log "$tool: save refused (403); continuing"; write_timing save refused false 0 0 0 ;;
    budget) log "$tool: save budget (${SAVE_BUDGET}s) exhausted; upload aborted, nothing committed"; write_timing save budget false 0 0 0 ;;
    *)   tt_note_code "$code" upload; log "$tool: upload failed http=$code; continuing"; write_timing save error false 0 0 0 ;;
  esac
}

# ---- bench ----------------------------------------------------------------------------------------
ms_since() { echo $(( $(now_ms) - $1 )); }
# time_cmd <logfile> <cmd...>: sets TC_MS; a failing command is reported (a failed install must not look fast)
time_cmd() {
  local lf=$1 t; shift
  t=$(now_ms); "$@" >"$lf" 2>&1; local rc=$?
  TC_MS=$(ms_since "$t")
  if [ $rc -ne 0 ]; then log "bench $tool: command failed rc=$rc: $(tail -3 "$lf" | tr '\n' ' ')"; BENCH_FAIL=1; fi
}
# the project/solution the bench restores: TT_CACHE_BENCH_PROJECT (repo-relative) | the single csproj next to the lockfile(s)
# | nearest single .sln above the first lockfile. Echoes a path inside $1 (the repo copy).
nuget_target() { # <copy> <pdir>
  local copy=$1 d=$2 p=
  [ -n "${TT_CACHE_BENCH_PROJECT:-}" ] && { echo "$copy/$TT_CACHE_BENCH_PROJECT"; return; }
  if [ ${#lockfiles[@]} -eq 1 ]; then set -- "$d"/*.csproj; [ $# -eq 1 ] && [ -e "$1" ] && { echo "$1"; return; }; fi
  while :; do
    set -- "$d"/*.sln; [ $# -eq 1 ] && [ -e "$1" ] && { echo "$1"; return; }
    [ "$d" = "$copy" ] && break; d=$(dirname -- "$d")
  done
  return 1
}
do_bench() {
  local T proj copy t r_ms warm_ms=0 fresh_ms=0 d pdir with prj bf cur
  T=$(mktemp -d "${TMPDIR:-/tmp}/tt-bench.XXXXXX") || return 0
  proj=$(repo_root "$(lockdir)")
  DIR=$T/restored
  # pnpm's --store-dir is the parent of the versioned store dir that `pnpm store path` reports (e.g. .../store/v11)
  if [ "$tool" = pnpm ]; then DIR=$T/restored/$(basename -- "$(tool_dir)"); fi
  tt_budget_start "$RESTORE_BUDGET"
  t=$(now_ms); do_restore; r_ms=$(ms_since "$t")
  if [ "$R_STATUS" != hit ]; then log "bench $tool: no cache hit ($R_STATUS); populate it first (save with a write SAS)"; rm -rf "${T:?}"; return 0; fi
  copy=$T/src; mkdir -p "$copy"
  ( cd "$proj" && tar -c --exclude=node_modules --exclude=target --exclude=bin --exclude=obj --exclude=.venv --exclude=.git --exclude=.tt-cache . ) | tar -x -C "$copy"
  d=$(dirname -- "$(realpath -- "${lockfiles[0]}")"); d=${d#"$proj"}; pdir=$copy$d
  BENCH_FAIL=0
  case $tool in
    pnpm)  time_cmd "$T/log1" bash -c 'cd "$1" && pnpm install --frozen-lockfile --offline --ignore-scripts --store-dir "$2"' _ "$pdir" "$T/restored"; warm_ms=$TC_MS
           find "$copy" -name node_modules -type d -prune -exec rm -rf {} + 2>/dev/null
           time_cmd "$T/log2" bash -c 'cd "$1" && pnpm install --frozen-lockfile --ignore-scripts --store-dir "$2" --config.cache-dir="$3"' _ "$pdir" "$T/fresh" "$T/pcache"; fresh_ms=$TC_MS ;;
    uv)    time_cmd "$T/log1" bash -c 'cd "$1" && UV_PROJECT_ENVIRONMENT="$3/venv1" uv sync --frozen --offline --cache-dir "$2"' _ "$pdir" "$T/restored" "$T"; warm_ms=$TC_MS
           time_cmd "$T/log2" bash -c 'cd "$1" && UV_PROJECT_ENVIRONMENT="$3/venv2" uv sync --frozen --cache-dir "$2"' _ "$pdir" "$T/fresh" "$T"; fresh_ms=$TC_MS ;;
    nuget) prj=$(nuget_target "$copy" "$pdir") && [ -e "$prj" ] || { log "bench nuget: no unambiguous project/solution for the lockfile(s); set TT_CACHE_BENCH_PROJECT"; rm -rf "${T:?}"; return 0; }
           # warm = offline: the only source is the restored folder (nothing to fetch from the network)
           time_cmd "$T/log1" env NUGET_PACKAGES="$T/restored" dotnet restore --locked-mode --no-http-cache --source "$T/restored" "$prj"; warm_ms=$TC_MS
           find "$copy" -name obj -type d -prune -exec rm -rf {} + 2>/dev/null
           time_cmd "$T/log2" env NUGET_PACKAGES="$T/fresh" dotnet restore --locked-mode --no-http-cache "$prj"; fresh_ms=$TC_MS ;;
  esac
  if [ "$BENCH_FAIL" = 1 ]; then log "bench $tool: INVALID (a command failed)"; rm -rf "${T:?}"; return 0; fi
  with=$((r_ms+warm_ms))
  log "bench $tool: restore=${r_ms}ms + install-from-restored=${warm_ms}ms = ${with}ms  vs  fresh-install=${fresh_ms}ms  ($(awk -v a="$with" -v b="$fresh_ms" 'BEGIN{printf "%.2fx", b/(a>0?a:1)}') speedup)"
  bf=$(bench_file)
  if command -v jq >/dev/null 2>&1 && mkdir -p "$(dirname -- "$bf")"; then
    cur='{}'; [ -f "$bf" ] && cur=$(cat -- "$bf"); [ -n "$cur" ] || cur='{}'
    if printf '%s' "$cur" | jq --arg t "$tool" --argjson r "$r_ms" --argjson w "$warm_ms" --argjson c "$with" --argjson f "$fresh_ms" --argjson b "$R_BYTES" \
         '.[$t]={restore_ms:$r,install_after_restore_ms:$w,with_cache_ms:$c,fresh_install_ms:$f,bytes:$b}' > "$bf.tmp" 2>/dev/null; then
      mv -f "$bf.tmp" "$bf"; log "bench $tool: recorded in $bf (commit it; TT_CACHE_STORE_${tool^^}=auto then decides)"
    else rm -f "$bf.tmp"; log "bench $tool: could not update $bf"; fi
  fi
  rm -rf "${T:?}"
}

# ---- main -----------------------------------------------------------------------------------------
case $tool in pnpm|uv|nuget) ;; *) log "unknown tool '$tool'"; exit 0 ;; esac
[ ${#lockfiles[@]} -gt 0 ] || { log "no lockfiles given"; exit 0; }
for f in "${lockfiles[@]}"; do [ -f "$f" ] || { log "lockfile missing: $f - skipping"; exit 0; }; done
if ! { command -v zstd && command -v curl && command -v tar && command -v sha256sum && command -v base64; } >/dev/null; then log "need zstd+curl+tar+sha256sum+base64; skipping"; exit 0; fi
[ "$mode" = bench ] || store_enabled || exit 0
if [ -z "${TT_CACHE_DRY_RUN:-}" ]; then
  tt_sas_usable "$tool" || { [ "$mode" = save ] || write_timing restore no-sas false 0 0 0; exit 0; }
  if tt_breaker_open; then log "$tool: circuit breaker open (remote failed earlier in this job); skipping $mode"; write_timing "$mode" breaker false 0 0 0; exit 0; fi
fi
compute_key || { log "$tool: cannot compute key; skipping"; exit 0; }
BLOB="$tool/$KEY.tar.zst"

case $mode in
  restore) DIR=; if cmd_restore; then hit=true; else hit=false; fi; write_timing restore "$R_STATUS" "$hit" "${R_DL:-0}" "${R_EX:-0}" "${R_BYTES:-0}" ;;
  save)    do_save ;;
  bench)   do_bench ;;
esac
exit 0
