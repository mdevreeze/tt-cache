#!/usr/bin/env bash
# Per-job sidecar for the Turborepo remote cache (upstream, unmodified):
#   ducktors/turborepo-remote-cache -> Azure Blob or S3 (lib.sh TT_CACHE_BACKEND; blobs under "turbo/<hash>").
# The blob prefix "turbo/" comes from the Turbo "team" (TURBO_TEAM=turbo): the server stores
# artefacts at <team>/<hash> inside the container named by STORAGE_PATH.
#
# Isolation: every `start` gets its own container name, a docker-assigned free loopback port and a random
# TURBO_TOKEN, so concurrent jobs/shells on one host never collide. `start` prints shell exports (eval them),
# including TT_CACHE_TURBO_NAME which `stop` uses.
#
# Writes: the sidecar is only a *writer* when TT_CACHE_WRITE=1 on a trusted CI run (lib.sh tt_trusted_ci) AND the SAS has 'w'. A non-writer sidecar is NEVER handed
# an RW SAS: it gets the read-only one (TT_CACHE_SAS_RO / TT_CACHE_SAS_RO_FILE, default ~/.config/turboturbo/dev.sas) and
# TURBO_CACHE=remote:r,local:rw. Only an RW SAS available + write flag off => no remote cache at all. An explicit
# `--cache=` flag on the turbo command line overrides TURBO_CACHE - do not pass one.
#
# Without Docker: where the container cannot run (no docker, no daemon, image not pullable: common in agent sandboxes), `start` serves
# turbo with turbo-reader.py instead, a loopback process that can only read the same blobs. It is never a writer: a CI writer
# without Docker reads through it with the read-only SAS and uploads no turbo artifacts. TT_CACHE_TURBO_SERVER picks one explicitly.
#
# Outage: the watchdog removes the sidecar after 2 consecutive failed storage probes and trips the job breaker. Turbo's
# env is fixed at start, so run `eval "$(turbo-server.sh env)"` before each turbo invocation: while the breaker is open
# it prints `export TURBO_CACHE=local:rw` (also covers a sidecar that could not be removed).
#
#   TT_CACHE_AZURE_SAS (or TT_CACHE_AZURE_SAS_FILE)  SAS token for the container (ci.sas or dev.sas)
#   TT_CACHE_SAS_RO / TT_CACHE_SAS_RO_FILE  read-only SAS used when not writing
#   TT_CACHE_AZURE_ACCOUNT / TT_CACHE_AZURE_BLOB_ENDPOINT / TT_CACHE_AZURE_CONTAINER   target override
#   S3: TT_CACHE_S3_BUCKET / TT_CACHE_S3_REGION / TT_CACHE_S3_ENDPOINT, TT_CACHE_S3_CREDENTIALS[_FILE], read-only TT_CACHE_S3_CREDENTIALS_RO[_FILE] (see README.md)
#   TT_CACHE_CONTAINER_RT  docker|podman (default docker)
#   TT_CACHE_TURBO_SERVER  auto (default: the container, else turbo-reader.py) | docker | reader
#   TT_CACHE_DOCKER_TIMEOUT (60 s, docker run incl. image start)  TT_CACHE_DOCKER_RM_TIMEOUT (15 s)  TT_CACHE_READY_DEADLINE (10 s, max 10)
#   TT_CACHE_REMOTE_BODY_LIMIT (bytes, default 2 GiB: the largest artifact the sidecar accepts; the image's own default is 100 MiB)
#   TT_CACHE_REMOTE_CACHE_TIMEOUT / TT_CACHE_REMOTE_CACHE_UPLOAD_TIMEOUT  fixed overrides (s). Unset (normal): size-aware, see `sizes`:
#     lookups/small artifacts 3 s; a planned HIT of N bytes => 3 + N / TT_CACHE_REMOTE_MIN_BPS (4 MiB/s), cap TT_CACHE_REMOTE_MAX_TIMEOUT (600);
#     uploads (writer only) 15 + max(largest planned hit, TT_CACHE_REMOTE_UPLOAD_SIZE_HINT 1 GiB) / MIN_BPS, same cap: an upload's
#     size is unknown when turbo starts, so it is bounded by the largest artifact we expect to store
# Usage: turbo-server.sh start|stop|env|sizes <hash-file>
#   sizes: HEADs turbo/<hash> for each hash (the run's planned task hashes, from turbo --dry), 16 in parallel, all within ONE
#          deadline (TT_CACHE_SIZE_DEADLINE_MS, set by tt-cache run for its whole sizing step; else now + TT_CACHE_SIZE_BUDGET, 5 s), and prints the turbo timeout exports for the largest artifact found. Any failure => the defaults.
set +x   # the SAS is handled below; never trace it
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
. "$HERE/lib.sh"

IMAGE=${TT_CACHE_TURBO_IMAGE:-ghcr.io/ducktors/turborepo-remote-cache:3.0.4@sha256:4d369973c9adc65ab143262222dada47bd0543431d11bbd61377264841c3ed7b}
RT=${TT_CACHE_CONTAINER_RT:-docker}
DOCK_T=${TT_CACHE_DOCKER_TIMEOUT:-60}
RM_T=${TT_CACHE_DOCKER_RM_TIMEOUT:-15}
API_T=${TT_CACHE_REMOTE_CACHE_TIMEOUT:-3}
UP_T=${TT_CACHE_REMOTE_CACHE_UPLOAD_TIMEOUT:-$(tt_transfer_timeout "${TT_CACHE_REMOTE_UPLOAD_SIZE_HINT:-1073741824}" 15)}
# the image refuses request bodies over BODY_LIMIT (its default: 100 MiB) and turbo drops the upload silently: a large artifact
# (a solution build's bins, ~670 MB in one build) then never reaches the cache and misses forever
BODY=${TT_CACHE_REMOTE_BODY_LIMIT:-2147483648}

rand_hex() { head -c "$1" /dev/urandom | od -An -tx1 | tr -d ' \n'; }
# a server is called tt-turbo-<hex> (container) or tt-reader-<hex>.<pid> (turbo-reader.py)
reader_alive() { # <name>: that pid, and still our reader (a pid can be reused)
  local pid=${1##*.}
  case $pid in ''|*[!0-9]*) return 1 ;; esac
  tr '\0' ' ' 2>/dev/null <"/proc/$pid/cmdline" | grep -qF -- "turbo-reader.py ${1%.*} "
}
rm_server() {
  case $1 in
    tt-reader-*) if reader_alive "$1"; then kill "${1##*.}" 2>/dev/null; fi ;;
    *) timeout "$RM_T" "$RT" rm -f "$1" >/dev/null 2>&1 ;;
  esac
  return 0
}
server_gone() { # <name>: certainly not running any more. Other docker errors do not count
  case $1 in
    tt-reader-*) ! reader_alive "$1" ;;
    *) case $(timeout 5 "$RT" inspect -f '{{.State.Running}}' "$1" 2>&1) in false|*"No such"*) return 0 ;; esac; return 1 ;;
  esac
}
# RW SAS but not writing: swap in the read-only one. False = there is none
read_only_sas() {
  tt_sas_can_write || return 0
  tt_load_sas_ro
  if [ -n "$TT_CACHE_SAS" ] && ! tt_sas_can_write; then return 0; fi
  echo "turbo-server: only a read-write $TT_CACHE_CRED available and writes not enabled; no read-only $TT_CACHE_CRED (TT_CACHE_SAS_RO[_FILE], S3: TT_CACHE_S3_CREDENTIALS_RO[_FILE]); remote cache disabled" >&2
  return 1
}
start_container() { # sets name; false = it does not run
  command -v "$RT" >/dev/null || { echo "turbo-server: $RT not found" >&2; return 1; }
  name=tt-turbo-$(rand_hex 6)
  # secrets reach docker through its environment (inherited), never argv
  if (
    if [ "$TT_CACHE_ACTIVE_BACKEND" = s3 ]; then
      # AWS_* rather than the image's S3_ACCESS_KEY/S3_SECRET_KEY: those have no session token. READ_ONLY: the server itself refuses
      # uploads, whatever the key turns out to be allowed to do
      AWS_ACCESS_KEY_ID=$(tt_sas_field ak); AWS_SECRET_ACCESS_KEY=$(tt_sas_field sk); AWS_SESSION_TOKEN=$(tt_sas_field st)
      export AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_SESSION_TOKEN
      storage=(-e STORAGE_PROVIDER=s3 -e S3_REGION="$TT_CACHE_REGION" -e S3_ENDPOINT="$TT_CACHE_ENDPOINT" -e AWS_ACCESS_KEY_ID -e AWS_SECRET_ACCESS_KEY)
      [ -z "$AWS_SESSION_TOKEN" ] || storage+=(-e AWS_SESSION_TOKEN)
      [ "$writer" = 1 ] || storage+=(-e READ_ONLY=true)
      # by default the image's AWS SDK sends a CRC32 with every upload; R2 lists it as supported for multipart only, other servers may refuse it
      [ "$TT_CACHE_S3_KIND" = aws ] || storage+=(-e AWS_REQUEST_CHECKSUM_CALCULATION=WHEN_REQUIRED -e AWS_RESPONSE_CHECKSUM_VALIDATION=WHEN_REQUIRED)
    else
      export ABS_CONNECTION_STRING="BlobEndpoint=$TT_CACHE_ENDPOINT;SharedAccessSignature=$TT_CACHE_SAS"
      storage=(-e STORAGE_PROVIDER=azure-blob-storage -e ABS_CONNECTION_STRING)
    fi
    export TURBO_TOKEN=$token
    exec timeout "$DOCK_T" "$RT" run -d --rm --name "$name" -p 127.0.0.1::3000 \
      "${storage[@]}" -e STORAGE_PATH="$TT_CACHE_CONTAINER_NAME" -e TURBO_TOKEN -e BODY_LIMIT="$BODY" -e LOG_LEVEL=info "$IMAGE" >/dev/null 2>&1
  ); then return 0; fi
  rm_server "$name"
  echo "turbo-server: failed to start container (docker run > ${DOCK_T}s or error)" >&2
  return 1
}
start_reader() { # sets name + port; needs a read-only SAS
  local d out
  command -v python3 >/dev/null && d=$(tt_job_dir) || return 1
  name=tt-reader-$(rand_hex 6)
  # the SAS and the token go through a pipe: jq/argv would show them. Neither can hold a quote or a backslash (checked)
  case $TT_CACHE_SAS$TT_CACHE_ENDPOINT$TT_CACHE_CONTAINER_NAME$d in *[\"\\]*) return 1 ;; esac
  out=$(printf '{"backend":"%s","base":"%s","sas":"%s","token":"%s","log":"%s","owner":%s}' "$TT_CACHE_ACTIVE_BACKEND" "$TT_CACHE_ENDPOINT/$TT_CACHE_CONTAINER_NAME" "$TT_CACHE_SAS" "$token" \
      "$d/$name.log" "${TT_CACHE_OWNER_PID:-0}" | timeout 10 python3 -I "$HERE/turbo-reader.py" "$name" 2>/dev/null) || return 1
  case $out in *[!0-9\ ]*|'') return 1 ;; esac
  port=${out% *}; name=$name.${out#* }
  if [ -n "${TT_CACHE_IDLE_DIR:-}" ] && mkdir -p "$TT_CACHE_IDLE_DIR" 2>/dev/null; then echo "${out#* }" > "$TT_CACHE_IDLE_DIR/${out#* }"; fi   # no writer: see the watchdog
}

# Authenticated artifact lookup through the sidecar: 404 (absent) or 200 means the storage backend really answered.
# (the unauthenticated /status endpoint is up even when the SAS/backend is broken)
ready_probe() { # <port> <token> <max-seconds>
  local code
  code=$(printf 'url = "http://127.0.0.1:%s/v8/artifacts/%s?slug=turbo"\nheader = "Authorization: Bearer %s"\n' "$1" "$(rand_hex 32)" "$2" \
    | curl -s -K - -I -m "$3" -o /dev/null -w '%{http_code}' 2>/dev/null) || code=000
  case $code in 200|404) return 0 ;; esac
  return 1
}

print_env() { # <port> <token> <name> <writer 0|1>
  local cache=remote:r,local:rw; [ "$4" = 1 ] && cache=remote:rw,local:rw
  cat <<E
export TURBO_API=http://127.0.0.1:$1
export TURBO_TOKEN=$2
export TURBO_TEAM=turbo
export TURBO_CACHE=$cache
export TURBO_REMOTE_CACHE_TIMEOUT=$API_T
export TURBO_REMOTE_CACHE_UPLOAD_TIMEOUT=$UP_T
export TT_CACHE_TURBO_NAME=$3
E
}

case "${1:-}" in
  start)
    tt_load_sas
    writer=0; if tt_writer; then writer=1; fi
    if [ "$writer" = 0 ]; then read_only_sas || exit 0; fi
    tt_sas_usable turbo-server || exit 0
    if tt_breaker_open; then echo "turbo-server: circuit breaker open (remote failed earlier in this job); remote cache disabled" >&2; exit 0; fi
    # reachability probe (<=5 s): if the account is down/unreachable, start nothing -> turbo runs local-only
    if [ -z "${TT_CACHE_SKIP_PROBE:-}" ] && ! tt_probe; then
      echo "turbo-server: storage unreachable; remote cache disabled (turbo runs local-only)" >&2; exit 0
    fi
    if [ -n "${TT_CACHE_DEADLINE:-}" ]; then   # shared cache budget (tt-cache run): docker start and readiness never outlive it
      tt_budget_ok || { echo "turbo-server: cache budget already spent; remote cache disabled" >&2; exit 0; }
      DOCK_T=$(tt_cap "$DOCK_T")
    fi
    token=$(rand_hex 16) name='' port=''
    kind=${TT_CACHE_TURBO_SERVER:-auto}
    case $kind in auto|docker|reader) ;; *) echo "turbo-server: bad TT_CACHE_TURBO_SERVER='$kind' (want auto|docker|reader); using auto" >&2; kind=auto ;; esac
    if [ "$kind" = reader ] || ! start_container; then
      [ "$kind" != docker ] || { echo "turbo-server: remote cache disabled (TT_CACHE_TURBO_SERVER=docker)" >&2; exit 0; }
      if [ "$writer" = 1 ]; then
        echo "turbo-server: no container: this run uploads no turbo artifacts" >&2
        writer=0; read_only_sas || exit 0
      fi
      start_reader || { echo "turbo-server: turbo-reader.py did not start either; remote cache disabled" >&2; exit 0; }
    fi
    # readiness: a real authenticated artifact lookup must answer 200/404, within ONE total deadline (<=10 s)
    ready_t=${TT_CACHE_READY_DEADLINE:-10}; [ "$ready_t" -le 10 ] || ready_t=10
    if [ -n "${TT_CACHE_DEADLINE:-}" ]; then ready_t=$(tt_cap "$ready_t"); fi
    deadline=$(( $(date +%s%3N) + ready_t * 1000 ))
    ms_left() { echo $(( deadline - $(date +%s%3N) )); }
    secs_for() { local ms=$1; [ "$ms" -le $(( $2 * 1000 )) ] || ms=$(( $2 * 1000 )); printf '%d.%03d' $(( ms / 1000 )) $(( ms % 1000 )); }   # remaining ms (capped) as fractional seconds: never exceeds the deadline
    nap() { local r; r=$(ms_left); [ "$r" -gt 0 ] || return 0; [ "$r" -le 200 ] || r=200; sleep "$(printf '0.%03d' "$r")"; }
    while [ "$(ms_left)" -gt 0 ]; do
      if [ -z "$port" ]; then
        port=$(timeout "$(secs_for "$(ms_left)" 2)" "$RT" port "$name" 3000/tcp 2>/dev/null | head -1 | sed 's/.*://')
        case $port in ''|*[!0-9]*) port=; nap; continue ;; esac
      fi
      rem=$(ms_left); [ "$rem" -gt 0 ] || break
      left=$(secs_for "$rem" 2)
      if ready_probe "$port" "$token" "$left"; then
        echo "turbo-server: $name up on 127.0.0.1:$port ($([ "$writer" = 1 ] && echo read-write || echo read-only))" >&2
        d=$(tt_job_dir) && echo "$name" > "$d/turbo-server.last"
        # Watchdog = circuit breaker for the mid-build outage case. Only 2 CONSECUTIVE failed storage probes count; a failing
        # docker CLI never kills anything. On 2 failures: trip the job breaker (turbo-server.sh env => TURBO_CACHE=local:rw)
        # and remove the sidecar so turbo's later requests fail instantly.
        if [ "${TT_CACHE_TURBO_WATCHDOG:-1}" = 1 ]; then
          set -m                                # its own process group: it is no writer, `tt-cache` must not wait for it
          ( fails=0; unset TT_CACHE_DEADLINE          # the start budget is long spent by the time a build is running: not for the watchdog
            # register as a non-writer: the checkout lock is released without waiting for it (stage.py tracks PIDs, not names)
            if [ -n "${TT_CACHE_IDLE_DIR:-}" ] && mkdir -p "$TT_CACHE_IDLE_DIR" 2>/dev/null; then echo "$BASHPID" > "$TT_CACHE_IDLE_DIR/$BASHPID"; fi
            while sleep "${TT_CACHE_WATCHDOG_INTERVAL:-3}"; do
              if server_gone "$name"; then exit 0; fi      # stopped: done. Other docker errors: ignore, keep probing.
              if TT_CACHE_PROBE_NOTRIP=1 TT_CACHE_PROBE_TIME=2 tt_probe >/dev/null 2>&1; then fails=0; else fails=$((fails+1)); fi
              if [ "$fails" -ge 2 ]; then tt_breaker_trip "turbo watchdog"; rm_server "$name"; exit 0; fi
            done ) </dev/null >/dev/null 2>&1 &
          disown 2>/dev/null || true
          set +m
        fi
        print_env "$port" "$token" "$name" "$writer"; exit 0
      fi
      nap
    done
    rm_server "$name"
    echo "turbo-server: backend not ready (no authenticated 200/404 within ${ready_t}s); remote cache disabled" >&2; exit 0 ;;
  stop)
    name=${TT_CACHE_TURBO_NAME:-}
    if [ -z "$name" ]; then d=$(tt_job_dir) && name=$(cat "$d/turbo-server.last" 2>/dev/null); fi
    if [ -n "$name" ] && [ -n "${TT_CACHE_SIDECAR_LOG:-}" ]; then
      # turbo hides failed uploads: keep the sidecar's warnings/errors, 4xx/5xx responses, every upload request and any abort
      # (bounded, SAS-like values redacted)
      case $name in tt-reader-*) d=$(tt_job_dir) && cat -- "$d/${name%.*}.log" 2>/dev/null ;; *) timeout 10 "$RT" logs "$name" 2>&1 ;; esac | grep -iE '"level":(40|50|60)|"statusCode":[45][0-9][0-9]|"method":"(PUT|POST)"|abort|timeout|ECONN|too large|^turbo-reader: ' \
        | sed -E -e 's/("?authorization"?[=:][ "]*)[^"]*/\1REDACTED/Ig' -e 's/(Bearer +)[^ ",]+/\1REDACTED/Ig' \
              -e 's/((sig|SharedAccessSignature|AccountKey|token|Signature|Credential|SecretAccessKey|AccessKeyId)"?[=:][ "]*)[^&";, ]+/\1REDACTED/Ig' \
        | cut -c1-400 | tail -n 80 > "$TT_CACHE_SIDECAR_LOG" 2>/dev/null || true
    fi
    if [ -n "$name" ]; then rm_server "$name"; fi
    case $name in tt-reader-*) d=$(tt_job_dir) && rm -f -- "$d/${name%.*}.log" ;; esac
    echo "turbo-server: stopped ${name:-(nothing to stop)}"; exit 0 ;;
  sizes)  # size-aware turbo timeouts for this run's planned hashes (stdout: exports; never fails)
    hf=${2:-}; [ -r "$hf" ] || exit 0
    tt_breaker_open && exit 0
    tt_load_sas
    if ! tt_writer && tt_sas_can_write; then tt_load_sas_ro; tt_sas_can_write && exit 0; fi
    [ -n "$TT_CACHE_SAS" ] || exit 0
    # ONE wall-clock deadline for the whole step (TT_CACHE_SIZE_DEADLINE_MS from tt-cache run, else now + TT_CACHE_SIZE_BUDGET s): each HEAD gets
    # only the time that is left, none starts after it; at the deadline the stragglers are dropped and the defaults stay
    budget=${TT_CACHE_SIZE_BUDGET:-5}; case $budget in ''|*[!0-9]*) budget=5 ;; esac
    dl=${TT_CACHE_SIZE_DEADLINE_MS:-}; case $dl in ''|*[!0-9]*) dl=$(( $(date +%s%3N) + budget * 1000 )) ;; esac
    sd=$(mktemp -d) || exit 0
    n=0; late=0; pids=()
    mapfile -t hashes < <(grep -xE '[0-9a-fA-F]+' "$hf")
    mapfile -t urls < <(printf 'turbo/%s\n' "${hashes[@]}" | tt_blob_urls HEAD)
    for i in "${!hashes[@]}"; do
      h=${hashes[$i]}
      rem=$(( dl - $(date +%s%3N) )); [ "$rem" -gt 50 ] || { late=1; break; }
      n=$((n+1))
      ( tt_curl "${urls[$i]:-}" -I --max-time "$(printf '%d.%03d' $((rem / 1000)) $((rem % 1000)))" \
          -o "$sd/$h.hdr" -w '%{http_code}' >"$sd/$h" 2>/dev/null || true ) &   # %header{} needs curl 7.84
      pids+=($!)
      if [ ${#pids[@]} -ge 16 ]; then wait "${pids[0]}"; pids=("${pids[@]:1}"); fi    # at most 16 in flight
    done
    wait
    if [ "$late" = 1 ] || [ "$(date +%s%3N)" -gt "$((dl + 500))" ]; then
      rm -rf "$sd"; echo "turbo-server: sizes: deadline reached after $n HEAD(s): default timeouts kept" >&2; exit 0
    fi
    max=0; hits=0
    for f in "$sd"/*; do                # parsing shares the deadline: past it, the defaults stay
      if [ "$(date +%s%3N)" -gt "$((dl + 500))" ]; then
        rm -rf "$sd"; echo "turbo-server: sizes: deadline reached while reading $n response(s): default timeouts kept" >&2; exit 0
      fi
      case $f in *.hdr) continue ;; esac; [ -f "$f" ] || continue
      code=$(cat "$f" 2>/dev/null)
      [ "$code" = 200 ] && [ -f "$f.hdr" ] || continue   # a stalled HEAD leaves no .hdr: skipped silently
      len=$(tr -d '\r' < "$f.hdr" 2>/dev/null | sed -n 's/^[Cc]ontent-[Ll]ength: *//p' | tail -1)
      case $len in ''|*[!0-9]*) continue ;; esac
      hits=$((hits+1)); [ "$len" -le "$max" ] || max=$len
    done
    rm -rf "$sd"
    [ -n "${TT_CACHE_REMOTE_CACHE_TIMEOUT:-}" ] || echo "export TURBO_REMOTE_CACHE_TIMEOUT=$(tt_transfer_timeout "$max" 3)"
    if [ -z "${TT_CACHE_REMOTE_CACHE_UPLOAD_TIMEOUT:-}" ]; then
      hint=${TT_CACHE_REMOTE_UPLOAD_SIZE_HINT:-1073741824}; [ "$max" -le "$hint" ] || hint=$max
      echo "export TURBO_REMOTE_CACHE_UPLOAD_TIMEOUT=$(tt_transfer_timeout "$hint" 15)"
    fi
    echo "turbo-server: sizes: $n planned, $hits remote hits, largest $max bytes" >&2
    exit 0 ;;
  env)  # eval before every turbo run: breaker open (outage, even if the sidecar could not be removed) => local only
    if tt_breaker_open; then echo "export TURBO_CACHE=local:rw"; fi ;;
  *) echo "usage: $0 start|stop|env|sizes <hash-file>" >&2; exit 2 ;;
esac
