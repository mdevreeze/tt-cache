#!/usr/bin/env bash
# Local e2e for tt-cache against a mock Azure Blob and S3 server (no real storage, dummy credentials).
#   TT_CACHE_E2E_BACKEND=azure (default) | s3 | r2 (s3 with the limits of Cloudflare R2, see mock_s3.py): the storage the scopes run on (infra always tests both providers' scripts)
#   tt-cache/test/e2e.sh [store|nuget|buildkit|timeouts|sidecar|reader|sccache|infra|dotnet|all]      (sidecar needs docker + the pinned turbo image;
#   dotnet needs mise with dotnet@10 - TT_CACHE_E2E_DOTNET="9 10 11" for more SDKs - and Microsoft.CodeAnalysis.CSharp 4.0.0 from NuGet)
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd); TT=$(cd "$HERE/.." && pwd); REPO=$(cd "$TT/.." && pwd)
SCOPE=${1:-all}
T=$(mktemp -d "${TMPDIR:-/tmp}/tt-e2e.XXXXXX"); PORT=${TT_CACHE_E2E_PORT:-}
# below 32768: from there on the kernel gives ports to outgoing connections, and the mock could find its port taken
while [ -z "$PORT" ]; do PORT=$((20000 + RANDOM % 12000)); (: < "/dev/tcp/127.0.0.1/$PORT") 2>/dev/null && PORT=; done
BACKEND=${TT_CACHE_E2E_BACKEND:-azure}; if [ "$BACKEND" = r2 ]; then BACKEND=s3; export MOCK_R2=1; fi
MOCK_LOG=$T/mock.log; : > "$MOCK_LOG"
python3 "$HERE/mock-blob.py" "$PORT" "$MOCK_LOG" & MOCK=$!
trap 'kill $MOCK ${PARTS_PIDS[@]:-} 2>/dev/null; if [ -s "$T/started" ]; then while read -r n; do docker rm -f "$n" >/dev/null 2>&1; done < "$T/started"; fi; rm -rf "${T:?}"' EXIT
sleep 0.5
RW='sv=2023-11-03&sp=racwl&se=2999-01-01T00%3A00%3A00Z&sig=dummyrw'
RO='sv=2023-11-03&sp=rl&se=2999-01-01T00%3A00%3A00Z&sig=dummyro'
CRED=TT_CACHE_AZURE_SAS CREDF=TT_CACHE_AZURE_SAS_FILE ROCREDF=TT_CACHE_SAS_RO_FILE DEVF=TT_CACHE_DEV_SAS_FILE EP=TT_CACHE_AZURE_BLOB_ENDPOINT NAME=SAS   # what each backend calls them
if [ "$BACKEND" = s3 ]; then
  RW=$'AWS_ACCESS_KEY_ID=AKIARW\nAWS_SECRET_ACCESS_KEY=dummyrw+/secret\nAWS_SESSION_TOKEN=dummy/token+rw==\nAWS_CREDENTIAL_EXPIRATION=2999-01-01T00:00:00+00:00\nTT_CACHE_S3_ACCESS=rw'
  RO=$'AWS_ACCESS_KEY_ID=AKIARO\nAWS_SECRET_ACCESS_KEY=dummyro+/secret\nTT_S3_ACCESS=ro'
  CRED=TT_CACHE_S3_CREDENTIALS CREDF=TT_CACHE_S3_CREDENTIALS_FILE ROCREDF=TT_CACHE_S3_CREDENTIALS_RO_FILE DEVF=TT_CACHE_S3_DEV_FILE EP=TT_CACHE_S3_ENDPOINT NAME="S3 credential"
fi
for v in "${!TT_CACHE_S3_@}" "${!AWS_@}"; do unset "$v"; done
export TT_CACHE_BACKEND=$BACKEND TT_CACHE_S3_BUCKET=cache
[ "${MOCK_R2:-}" != 1 ] || export TT_CACHE_S3_REGION=auto
# only the suite's own dummy credentials, ever: the defaults (~/.config/turboturbo/dev.*, the RO fallback) point at files that do not exist
RWF=$T/rw.cred; ROF=$T/ro.cred; printf '%s' "$RW" > "$RWF"; printf '%s' "$RO" > "$ROF"
export TT_CACHE_DEV_SAS_FILE=$T/no-dev TT_CACHE_AZURE_SAS_FILE=$T/no-dev TT_CACHE_S3_DEV_FILE=$T/no-dev "$CREDF=$T/no-dev" "$ROCREDF=$ROF"
unset TT_CACHE_AZURE_SAS TT_CACHE_SAS_RO
export "$EP=http://127.0.0.1:$PORT" TT_CACHE_PROBE_TIME=2 TT_CACHE_BREAKER_TTL=600
# put a blob into the mock behind tt-cache's back, always over its Azure door: both backends share one store
plant() { curl -s -o /dev/null -X PUT -H 'x-ms-blob-type: BlockBlob' "${@:3}" --data-binary "@$2" "http://127.0.0.1:$PORT/cache/$1?sp=w&sig=x"; }
at() { ( export "$EP=$1"; "${@:2}" ); }     # run a test helper against another endpoint
export TT_CACHE_STORE_PNPM=on TT_CACHE_TIMINGS_DIR=$T/timings
# writes are a trusted-CI privilege (lib.sh tt_trusted_ci): the writer scenarios below run as an Azure Pipelines job
export TF_BUILD=True; unset SYSTEM_PULLREQUEST_ISFORK SYSTEM_PULLREQUEST_PULLREQUESTID BUILD_REASON GITHUB_ACTIONS GITHUB_EVENT_NAME GITHUB_EVENT_PATH
FAILS=0; PASS=0; PARTS_PIDS=()
ok() { PASS=$((PASS+1)); echo "  ok   $*"; }
bad() { FAILS=$((FAILS+1)); echo "  FAIL $*"; }
check() { local d=$1; shift; if "$@"; then ok "$d"; else bad "$d"; fi; }
ctl() { curl -s "http://127.0.0.1:$PORT/__ctl?$1" >/dev/null; }
puts() { grep -c '^PUT' "$MOCK_LOG"; }
newjob() { export TT_CACHE_JOB_DIR=$T/job$1; rm -rf "${TT_CACHE_JOB_DIR:?}"; mkdir -p -m 700 "$TT_CACHE_JOB_DIR"; }
sdir() { head -1 "$TT_CACHE_JOB_DIR"/store-pnpm-*.marker; }   # store dir this job created (marker line 1)
clearjob() { rm -f "${TT_CACHE_JOB_DIR:?}"/*; }
store() { env "$CRED=$SAS" bash "$TT/store.sh" "$@" 2>&1; }   # $SAS chosen per test
evx() { eval "$(grep '^export ' <<<"$1")"; }   # export what a restore printed, as a caller (bin/tt-cache) does before it saves
LOCK=$REPO/fixtures/mock-monorepo/pnpm-lock.yaml
mkstore() { mkdir -p "${1:?}"; find "$1" -mindepth 1 -delete; mkdir -p "$1/files/ab" "$1/index"; head -c "${2:-30000}" /dev/urandom > "$1/files/ab/blob1"; echo '{"k":1}' > "$1/index/i.json"; ln -s ../files/ab/blob1 "$1/index/rel-link"; }
tree_sum() { (cd "$1" && find . -type f -o -type l | LC_ALL=C sort | xargs -r sha256sum 2>/dev/null | sha256sum | cut -c1-16); }
stat_has() { curl -s "http://127.0.0.1:$PORT/__stat" | grep -q "$1"; }

run_store() {
echo "== store"
unset TT_CACHE_STORE_DIR; export TT_CACHE_PAR_THRESHOLD=100000 TT_CACHE_WRITE=1
# 1. miss on empty dir -> marker, then save (block path, 3 blocks) -> hit elsewhere (ranged)
newjob 1; SAS=$RW; ctl reset=1; : > "$MOCK_LOG"
unset npm_config_store_dir; out=$(store restore pnpm "$LOCK"); check "restore on empty store = MISS" grep -q MISS <<<"$out"; evx "$out"
D=$(sdir); mkstore "$D" 20000000; want=$(tree_sum "$D")
out=$(store save pnpm "$LOCK"); check "save SAVED (multi-block, Uncommitted list)" grep -q SAVED <<<"$out"
check "  >=3 blocks uploaded" test "$(grep -c ' block bid=' "$MOCK_LOG")" -ge 3
check "  all block ids same length" test "$(grep ' block bid=' "$MOCK_LOG" | grep -o 'bid=[^ ]*' | awk '{print length}' | sort -u | wc -l)" -le 1
newjob 2; SAS=$RO; export TT_CACHE_STORE_DIR=$T/store2; rm -rf "${TT_CACHE_STORE_DIR:?}"; : > "$MOCK_LOG"
out=$(store restore pnpm "$LOCK"); check "restore HIT (ranged, RO SAS)" grep -q HIT <<<"$out"
check "  restored tree identical" test "$(tree_sum "$TT_CACHE_STORE_DIR")" = "$want"
check "  ranged download used" grep -q 'range=bytes=' "$MOCK_LOG"
# 2. RO save refused, nothing PUT
: > "$MOCK_LOG"; out=$(store save pnpm "$LOCK"); check "RO SAS save refused before packing" grep -q 'is read-only' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
# 3. RW without write flag never writes
SAS=$RW; : > "$MOCK_LOG"; out=$(env -u TF_BUILD TT_CACHE_WRITE=1 "$CRED=$RW" bash "$TT/store.sh" save pnpm "$LOCK" 2>&1); check "RW + flag outside CI (developer shell): save skipped" grep -q 'trusted CI' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
out=$(TF_BUILD=True SYSTEM_PULLREQUEST_ISFORK=True TT_CACHE_WRITE=1 env "$CRED=$RW" bash "$TT/store.sh" save pnpm "$LOCK" 2>&1); check "RW + flag on a fork PR: save skipped" grep -q 'trusted CI' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
SAS=$RW; : > "$MOCK_LOG"; out=$(TT_CACHE_WRITE=0 store save pnpm "$LOCK"); check "RW + no flag: save skipped" grep -q 'TT_CACHE_WRITE' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
# 4. non-empty store: restore skipped, untouched, save refused (no marker)
before=$(tree_sum "$TT_CACHE_STORE_DIR"); newjob 3; : > "$MOCK_LOG"
out=$(store restore pnpm "$LOCK"); check "non-empty store: restore skipped" grep -q 'already populated' <<<"$out"
check "  store untouched, no request to storage" test "$(tree_sum "$TT_CACHE_STORE_DIR")" = "$before" -a "$(grep -c 'pnpm' "$MOCK_LOG")" = 0
ctl reset=1; out=$(npm_config_store_dir=$(dirname "$TT_CACHE_STORE_DIR") store save pnpm "$LOCK"); check "save without marker refused" grep -q 'save refused: this job did not create' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
out=$(env -u npm_config_store_dir "$CRED=$SAS" bash "$TT/store.sh" save pnpm "$LOCK" 2>&1); check "save without the caller's store env refused" grep -q 'npm_config_store_dir is not set' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
# 4b. a TT_CACHE_STORE_DIR override (even empty, shared) is restore-only: save refuses it
SAS=$RW; newjob 3; export TT_CACHE_STORE_DIR=$T/ovr; rm -rf "${TT_CACHE_STORE_DIR:?}"; out=$(store restore pnpm "$LOCK"); evx "$out"; mkstore "$TT_CACHE_STORE_DIR" 20000000; : > "$MOCK_LOG"
out=$(store save pnpm "$LOCK"); check "save from TT_CACHE_STORE_DIR override refused" grep -q 'supplied via TT_CACHE_STORE_DIR' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
# 5. concurrent same-key saves of two DIFFERENT archives, forced overlap (slow PUTs) -> one intact blob, unique full block ids
ctl reset=1; : > "$MOCK_LOG"; SAS=$RW; sp=(); wants=()
for i in 1 2; do
  unset TT_CACHE_STORE_DIR; export TT_CACHE_JOB_DIR=$T/cj$i; rm -rf "${TT_CACHE_JOB_DIR:?}"; mkdir -p -m 700 "$TT_CACHE_JOB_DIR"
  store restore pnpm "$LOCK" | grep '^export ' > "$T/cj$i.env"; D=$(sdir); mkstore "$D" 20000000; wants+=("$(tree_sum "$D")")
done
: > "$MOCK_LOG"; ctl slow=1
for i in 1 2; do ( export TT_CACHE_JOB_DIR=$T/cj$i; . "$T/cj$i.env"; store save pnpm "$LOCK" > "$T/save.$i" ) & sp+=($!); done; wait "${sp[@]}"; ctl slow=0
check "concurrent saves: exactly one SAVED" test "$(cat "$T"/save.? | grep -c SAVED)" = 1
bids=$(grep -o 'bid=[^ ]*' "$MOCK_LOG" | grep -v '^bid=$' | sort)
check "  block ids full-length and unique across both writers" bash -c '[ -n "$1" ] && [ "$(wc -l <<<"$1")" = "$(sort -u <<<"$1" | wc -l)" ] && ! grep -qvE "^bid=.{60}$" <<<"$1"' _ "$bids"
# real overlap: blocks of BOTH writers were in flight at the same time (mock logs per-block start/end per writer)
check "  both writers had blocks in flight simultaneously" python3 -I - "$MOCK_LOG" <<'PY'
import sys,re
b=[(m[0],float(m[1]),float(m[2])) for m in (re.findall(r"BLK writer=(\S+) t0=(\S+) t1=(\S+)",l) for l in open(sys.argv[1])) if m for m in [m[0]]]
w=sorted({x[0] for x in b})
sys.exit(0 if len(w)==2 and any(a[0]!=c[0] and a[1]<c[2] and c[1]<a[2] for a in b for c in b) else 1)
PY
check "  committed block list holds exactly one writer's ids" bash -c 'ids=$(curl -s "http://127.0.0.1:$1/__commits" | jq -r ".[]|.[]"); [ -n "$ids" ] && [ "$(while read -r i; do if [ "$2" = s3 ]; then echo "$i"; else base64 -d <<<"$i"; fi | cut -c1-36; done <<<"$ids" | sort -u | wc -l)" = 1 ]' _ "$PORT" "$BACKEND"
newjob 5; export TT_CACHE_STORE_DIR=$T/store4; rm -rf "${TT_CACHE_STORE_DIR:?}"; SAS=$RO; store restore pnpm "$LOCK" >/dev/null
got=$(tree_sum "$TT_CACHE_STORE_DIR")
check "  blob intact after the race (one writer's archive, not a mix)" test "$got" = "${wants[0]}" -o "$got" = "${wants[1]}"
# 6. corrupt / escaping archives leave the store untouched. Build the archive under the real key's blob name.
key=$(jq -r .key "$TT_CACHE_TIMINGS_DIR/pnpm.json")
upload_raw() { # <archive> [sha-override]
  local sha; sha=${2:-$(sha256sum "$1" | cut -d' ' -f1)}
  plant "pnpm/$key.tar.zst" "$1" -H "$([ "$BACKEND" = s3 ] && echo x-amz || echo x-ms)-meta-sha256: $sha"
}
inject() { # <name> <setup-fn> [sha-override]
  local d=$T/arch.$1; rm -rf "${d:?}"; mkdir -p "$d"; ( cd "$d" && "$2" )
  ( cd "$d" && tar -c -f - . 2>/dev/null | zstd -q -o "$T/arch.$1.tzst" ); upload_raw "$T/arch.$1.tzst" "${3:-}"
}
mk_escape_link() { mkdir files; ln -s /etc files/evil; echo x > files/ok; }
mk_hardlink() { mkdir files; echo x > files/a; ln files/a files/b; }
mk_fifo() { mkdir files; mkfifo files/p; }
mk_through_link() { mkdir files; ln -s /tmp files/up; mkdir -p files/up; echo x > files/ok; }
mk_plain() { mkdir files; echo x > files/a; }
SAS=$RO
for c in escape_link hardlink fifo through_link; do
  ctl reset=1; inject $c "mk_$c"
  newjob 6; export TT_CACHE_STORE_DIR=$T/store5; rm -rf "${TT_CACHE_STORE_DIR:?}"; out=$(store restore pnpm "$LOCK")
  check "archive '$c' rejected, store dir empty" bash -c '[ -z "$(ls -A "$1" 2>/dev/null)" ] && grep -q "rejected" <<<"$2"' _ "$TT_CACHE_STORE_DIR" "$out"
done
ctl reset=1; inject badsha mk_plain 0000000000000000000000000000000000000000000000000000000000000000
newjob 6; rm -rf "${TT_CACHE_STORE_DIR:?}"; out=$(store restore pnpm "$LOCK"); check "sha256 mismatch rejected" grep -q 'sha256 mismatch' <<<"$out"
d=$T/arch.dd; rm -rf "${d:?}"; mkdir -p "$d/files"; echo x > "$d/files/a"; ( cd "$d" && tar -c -P --transform='s,files/a,../evil,' -f - files/a | zstd -q -o "$T/dd.tzst" )
ctl reset=1; upload_raw "$T/dd.tzst"
newjob 6; rm -rf "${TT_CACHE_STORE_DIR:?}" "${T:?}/evil"; out=$(store restore pnpm "$LOCK"); check "'..' member rejected, nothing written outside" bash -c '[ -z "$(ls -A "$1" 2>/dev/null)" ] && ! [ -e "$2" ] && grep -q rejected <<<"$3"' _ "$TT_CACHE_STORE_DIR" "$T/evil" "$out"
# valid archive control: the same injection path with a plain archive restores fine
ctl reset=1; inject plain mk_plain; newjob 6; rm -rf "${TT_CACHE_STORE_DIR:?}"; out=$(store restore pnpm "$LOCK"); check "control: plain archive restores" grep -q HIT <<<"$out"
# 7. enable switch
export TT_CACHE_BENCH_FILE=$T/bench-case.json; rm -f "$TT_CACHE_BENCH_FILE"; BSUM=$(cat "$REPO/.tt-cache/bench.json" 2>/dev/null | sha256sum)   # never the tracked <repo>/.tt-cache/bench.json
export TT_CACHE_STORE_PNPM=auto; newjob 7; export TT_CACHE_STORE_DIR=$T/store6; rm -rf "${TT_CACHE_STORE_DIR:?}"; SAS=$RO
out=$(store restore pnpm "$LOCK"); check "auto without bench file => OFF" grep -q 'store cache OFF' <<<"$out"
BF=$TT_CACHE_BENCH_FILE
echo '{"pnpm":{"with_cache_ms":1000,"fresh_install_ms":1500}}' > "$BF"; out=$(store restore pnpm "$LOCK"); check "auto, 33% win => ON" bash -c '! grep -q "store cache OFF" <<<"$1"' _ "$out"
echo '{"pnpm":{"with_cache_ms":1400,"fresh_install_ms":1500}}' > "$BF"; out=$(store restore pnpm "$LOCK"); check "auto, 7% win (<10% margin) => OFF" grep -q 'store cache OFF' <<<"$out"
echo '{"pnpm":{"with_cache_ms":3400,"fresh_install_ms":1500}}' > "$BF"; out=$(store restore pnpm "$LOCK"); check "auto, loses => OFF" grep -q 'store cache OFF' <<<"$out"
out=$(TT_CACHE_STORE_PNPM=off store restore pnpm "$LOCK"); check "explicit off" grep -q 'OFF' <<<"$out"
rm -f "$BF"; unset TT_CACHE_BENCH_FILE
check "bench cases ran on a temp path: tracked bench.json untouched" test "$BSUM" = "$(cat "$REPO/.tt-cache/bench.json" 2>/dev/null | sha256sum)"
export TT_CACHE_STORE_PNPM=on
# 8. budgets + failure handling
unset TT_CACHE_STORE_DIR; ctl reset=1; newjob 8; SAS=$RW; out=$(store restore pnpm "$LOCK"); evx "$out"; mkstore "$(sdir)" 20000000; store save pnpm "$LOCK" >/dev/null
export TT_CACHE_STORE_DIR=$T/store7; rm -rf "${TT_CACHE_STORE_DIR:?}"; newjob 9; ctl slow=6; s=$(date +%s); out=$(TT_CACHE_RESTORE_BUDGET=3 store restore pnpm "$LOCK"); e=$(( $(date +%s) - s ))
check "restore budget 3s enforced (took ${e}s)" test "$e" -le 5 -a "$e" -ge 2; check "  falls back (no store content)" bash -c '[ ! -e "$1" ] || [ -z "$(ls -A "$1")" ]' _ "$TT_CACHE_STORE_DIR"
ctl slow=0; ctl fail_range=1; ctl slow=6; rm -rf "${TT_CACHE_STORE_DIR:?}"; newjob 10; s=$(date +%s); out=$(store restore pnpm "$LOCK"); e=$(( $(date +%s) - s ))
check "range failure kills siblings, fails fast (${e}s < 6s)" test "$e" -le 3; check "  logs failure" grep -q 'download failed' <<<"$out"
ctl slow=0; ctl reset=1; unset TT_CACHE_STORE_DIR; newjob 11; out=$(store restore pnpm "$LOCK"); evx "$out"; mkstore "$(sdir)" 20000000
ctl slow=4; s=$(date +%s); out=$(TT_CACHE_SAVE_BUDGET=3 store save pnpm "$LOCK"); e=$(( $(date +%s) - s ))
check "save budget 3s aborts cleanly (took ${e}s)" bash -c 'test "$1" -le 6 && grep -q "budget" <<<"$2"' _ "$e" "$out"
ctl slow=0; check "  nothing committed" bash -c '! curl -s http://127.0.0.1:'"$PORT"'/__stat | grep -q pnpm'
if [ "$BACKEND" = s3 ]; then   # S3 only: a commit that answers 200 and fails in the body; no failed upload leaves its parts behind
  ctl reset=1; ctl late_error=1; newjob 15; SAS=$RW; out=$(store restore pnpm "$LOCK"); evx "$out"; mkstore "$(sdir)" 20000000
  out=$(store save pnpm "$LOCK"); check "S3 commit: 200 with an error body is a failure" grep -q 'upload failed http=500' <<<"$out"
  check "  nothing committed, the upload aborted" bash -c '! curl -s "$1/__stat" | grep -q pnpm && [ "$(curl -s "$1/__uploads")" = "[]" ]' _ "http://127.0.0.1:$PORT"
  ctl late_error=0; rm -f "$TT_CACHE_JOB_DIR/remote-down"; ctl busy=1; out=$(store save pnpm "$LOCK"); check "S3 upload: 429 (R2: the key is being written) fails the save, no breaker" bash -c 'grep -q "too frequent" <<<"$1" && ! grep -q "circuit breaker" <<<"$1"' _ "$out"
  ctl busy=0; clearjob
fi
# 9. bogus host + breaker
newjob 12; export TT_CACHE_STORE_DIR=$T/store9; rm -rf "${TT_CACHE_STORE_DIR:?}"; SAS=$RO
s=$(date +%s%3N); out=$(at http://127.0.0.1:9 store restore pnpm "$LOCK"); e1=$(( $(date +%s%3N) - s ))
s=$(date +%s%3N); out2=$(at http://127.0.0.1:9 store restore pnpm "$LOCK"); e2=$(( $(date +%s%3N) - s ))
check "bogus host: first ${e1}ms, breaker opened" grep -q 'circuit breaker OPEN' <<<"$out"; check "  second call ${e2}ms (breaker, <500ms)" test "$e2" -lt 500
newjob 13; s=$(date +%s%3N); out=$(TT_CACHE_CONNECT_TIMEOUT=2 TT_CACHE_PROBE_TIME=3 at http://192.0.2.1 store restore pnpm "$LOCK"); e3=$(( $(date +%s%3N) - s ))
check "blackholed host: gives up in ${e3}ms" test "$e3" -le 4500
# 10. manifest framing
newjob 14; out=$(TT_CACHE_DEBUG=1 store restore pnpm "$LOCK"); check "manifest lines are 'kind' + base64 fields" grep -Eq '\] +lock [A-Za-z0-9+/=]+ [A-Za-z0-9+/=]+$' <<<"$out"
unset npm_config_store_dir
}

run_nuget() {
echo "== nuget stable store path (SDK 10)"
local sdk; sdk=$(mise where dotnet@10 2>/dev/null) && [ -x "$sdk/dotnet" ] || { bad "nuget: needs mise with dotnet@10"; return; }
local OLDPATH=$PATH; export PATH=$sdk:$PATH DOTNET_ROOT=$sdk DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1
case $(dotnet --version) in 10.*) ;; *) bad "nuget: dotnet is not SDK 10 ($(dotnet --version))"; export PATH=$OLDPATH; return ;; esac
unset TT_CACHE_STORE_DIR NUGET_PACKAGES; export TT_CACHE_STORE_NUGET=on TT_CACHE_WRITE=1 TT_CACHE_PAR_THRESHOLD=100000
local NL=("$REPO/fixtures/mock-monorepo/dotnet/App/packages.lock.json" "$REPO/fixtures/mock-monorepo/dotnet/Lib/packages.lock.json")
ns() { env "$CRED=$SAS" bash "$TT/store.sh" "$1" nuget "${NL[@]}" 2>&1; }   # save: the caller's NUGET_PACKAGES picks the store
npath() { sed -n 's/^export NUGET_PACKAGES=//p' <<<"$1"; }
nmark() { head -1 "$TT_CACHE_JOB_DIR"/store-nuget-*.marker 2>/dev/null; }
local J=$T/jobn1 out p1 p2 p3 want before pa pb
# 1. cold job: miss, the stable path is claimed fresh and exported, then a real SDK 10 restore fills it and the job saves it
ctl reset=1; SAS=$RW; newjob n1
out=$(ns restore); p1=$(npath "$out")
check "cold job: MISS" grep -q MISS <<<"$out"
check "  exports <job dir>/store-nuget/store" test "$p1" = "$J/store-nuget/store"
check "  fresh: empty, owner-only parent" bash -c '[ -d "$1" ] && [ -z "$(ls -A "$1")" ] && [ "$(stat -c %a "$(dirname "$1")")" = 700 ]' _ "$p1"
check "  marker = own store under the stable dir" test "$(nmark)" = "$p1"
check "  timing names the stable path" grep -q '"path":"stable"' "$T/timings/nuget.json"
rm -rf "$T/nproj"; mkdir -p "$T/nproj"; cp -r "$REPO/fixtures/mock-monorepo/dotnet/." "$T/nproj/"
if NUGET_PACKAGES=$p1 timeout 300 dotnet restore --locked-mode "$T/nproj/App/App.csproj" > "$T/nrestore1.log" 2>&1; then
  pa=$(python3 -I -c 'import json,sys;print(*json.load(open(sys.argv[1]))["packageFolders"])' "$T/nproj/App/obj/project.assets.json")
  check "  dotnet restore used the stable folder ($pa)" test "${pa%/}" = "$p1"
else
  echo "  skip real dotnet restore (no feed access?): $(tail -1 "$T/nrestore1.log")"; mkdir -p "$p1/newtonsoft.json/13.0.3"; head -c 300000 /dev/urandom > "$p1/newtonsoft.json/13.0.3/pkg.nupkg"
fi
want=$(tree_sum "$p1")
out=$(NUGET_PACKAGES=$p1 ns save); check "  trusted CI job saves it" grep -q SAVED <<<"$out"
# 2. the next job on the same agent (same job dir path, cleaned by the agent): HIT at the same path
newjob n1; SAS=$RO; out=$(ns restore); p2=$(npath "$out")
check "warm job: HIT" grep -q HIT <<<"$out"
check "  same path as the cold job" test "$p2" = "$p1"
check "  restored tree identical" test "$(tree_sum "$p2")" = "$want"
if [ -n "${pa:-}" ]; then
  rm -rf "$T/nproj"/*/obj
  NUGET_PACKAGES=$p2 timeout 300 dotnet restore --locked-mode --source "$p2" "$T/nproj/App/App.csproj" > "$T/nrestore2.log" 2>&1
  pb=$(python3 -I -c 'import json,sys;print(*json.load(open(sys.argv[1]))["packageFolders"])' "$T/nproj/App/obj/project.assets.json" 2>/dev/null)
  check "  offline SDK 10 restore from it: same packageFolders as the cold job" test "$pb" = "$pa"
fi
# 3. a second restore in the same job: the stable dir is taken; it is left as it is and a private random dir is used
before=$(tree_sum "$p2"); out=$(ns restore); p3=$(npath "$out")
check "repeat in one job: falls back to a private dir" bash -c '[ -n "$1" ] && [ "$1" != "$2" ] && case $1 in "$3"/store-nuget.*/store) true ;; *) false ;; esac' _ "$p3" "$p2" "$J"
check "  says why" grep -q 'already exists' <<<"$out"
check "  existing stable store untouched" test "$(tree_sum "$p2")" = "$before"
check "  timing names the private path" grep -q '"path":"private"' "$T/timings/nuget.json"
# 4. conflicts: whatever already sits at store-nuget (dir with content, a file, a symlink elsewhere) is never used, emptied or deleted
local kind tgt
for kind in dir file symlink; do
  newjob n2; tgt=$T/elsewhere; rm -rf "$tgt"; mkdir -p "$tgt"; echo keep > "$tgt/keep"
  case $kind in
    dir) mkdir -m 700 "$TT_CACHE_JOB_DIR/store-nuget" && echo planted > "$TT_CACHE_JOB_DIR/store-nuget/planted" ;;
    file) echo planted > "$TT_CACHE_JOB_DIR/store-nuget" ;;
    symlink) ln -s "$tgt" "$TT_CACHE_JOB_DIR/store-nuget" ;;
  esac
  before=$(find "$TT_CACHE_JOB_DIR/store-nuget" "$tgt" -printf '%p %y %s %T@ %m\n' | md5sum)
  out=$(ns restore); p3=$(npath "$out")
  check "pre-existing store-nuget ($kind): private dir used" bash -c 'case $1 in "$2"/store-nuget.*/store) true ;; *) false ;; esac' _ "$p3" "$TT_CACHE_JOB_DIR"
  check "  it and its target are untouched, nothing restored into them" test "$(find "$TT_CACHE_JOB_DIR/store-nuget" "$tgt" -printf '%p %y %s %T@ %m\n' | md5sum)" = "$before"
done
# 5. save ownership: the stable dir only counts while it is the one this job created
SAS=$RW; newjob n3; out=$(ns restore); p1=$(npath "$out"); : > "$MOCK_LOG"
mv "$TT_CACHE_JOB_DIR/store-nuget" "$TT_CACHE_JOB_DIR/moved"; mkdir -m 700 -p "$p1"; echo x > "$p1/swapped"
out=$(NUGET_PACKAGES=$p1 ns save); check "stable dir replaced after restore: save refused" grep -q 'save refused' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
newjob n3; mkdir -m 700 -p "$TT_CACHE_JOB_DIR/store-nuget/store"; echo x > "$TT_CACHE_JOB_DIR/store-nuget/store/x"
out=$(NUGET_PACKAGES=$TT_CACHE_JOB_DIR/store-nuget/store ns save); check "stable dir this job did not restore into: save refused" grep -q 'no restore marker' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
newjob n3; out=$(ns restore); p1=$(npath "$out"); : > "$MOCK_LOG"
out=$(env -u TF_BUILD NUGET_PACKAGES="$p1" "$CRED=$RW" bash "$TT/store.sh" save nuget "${NL[@]}" 2>&1); check "stable dir, developer shell: save skipped" grep -q 'trusted CI' <<<"$out"
out=$(NUGET_PACKAGES=$p1 SYSTEM_PULLREQUEST_ISFORK=True ns save); check "stable dir, fork PR: save skipped" grep -q 'trusted CI' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
# 5b. two restores of ONE key in ONE job dir (stable + private), distinct contents, saves in parallel: each caller's save packs the
#     store its own restore exported (no shared per-key marker where the last restore wins); provenance that is absent,
#     ambiguous or mismatched is refused; the CI write gates still apply per caller
SAS=$RW; ctl reset=1; newjob n8; local pA pB sA sB x
ps=(); for x in A B; do ( ns restore > "$T/nrace.$x" ) & ps+=($!); done; wait "${ps[@]}"
pA=$(npath "$(cat "$T/nrace.A")"); pB=$(npath "$(cat "$T/nrace.B")")
check "race: both restores exported a store, different dirs" bash -c '[ -d "$1" ] && [ -d "$2" ] && [ "$1" != "$2" ]' _ "$pA" "$pB"
check "  one marker per restored dir" test "$(ls "$TT_CACHE_JOB_DIR"/store-nuget-*.marker | wc -l)" = 2
for x in A B; do p3=$pA; [ $x = B ] && p3=$pB; mkdir -p "$p3/pkg.$x/1.0.0"; head -c 200000 /dev/urandom > "$p3/pkg.$x/1.0.0/pkg.$x.nupkg"; done
sA=$(tree_sum "$pA"); sB=$(tree_sum "$pB"); : > "$MOCK_LOG"
ps=(); for x in A B; do p3=$pA; [ $x = B ] && p3=$pB
  ( NUGET_PACKAGES=$p3 TT_CACHE_DRY_RUN=1 TT_CACHE_KEEP_ARCHIVE=$T/nrace.$x.tar.zst ns save > "$T/nrace.$x.save" ) & ps+=($!); done; wait "${ps[@]}"
for x in A B; do rm -rf "$T/nrace.$x.x"; mkdir -p "$T/nrace.$x.x"; zstd -dc "$T/nrace.$x.tar.zst" 2>/dev/null | tar -x -C "$T/nrace.$x.x" 2>/dev/null; done
check "  parallel dry-run saves: A's archive is A's store" test "$(tree_sum "$T/nrace.A.x")" = "$sA"
check "  parallel dry-run saves: B's archive is B's store" test "$(tree_sum "$T/nrace.B.x")" = "$sB"
check "  the two archives differ" test "$sA" != "$sB" -a -f "$T/nrace.A.x/pkg.A/1.0.0/pkg.A.nupkg" -a ! -e "$T/nrace.A.x/pkg.B" -a ! -e "$T/nrace.B.x/pkg.A"
check "  dry run sent no PUT" test "$(puts)" = 0
# real parallel uploads under the same key: the committed blob is exactly one caller's own store
ps=(); for x in A B; do p3=$pA; [ $x = B ] && p3=$pB; ( NUGET_PACKAGES=$p3 ns save > "$T/nrace.$x.put" ) & ps+=($!); done; wait "${ps[@]}"
check "  parallel saves: exactly one SAVED" test "$(cat "$T"/nrace.?.put | grep -c SAVED)" = 1
x=A; grep -q SAVED "$T/nrace.B.put" && x=B
newjob n9; SAS=$RO; out=$(ns restore); p3=$(npath "$out")
check "  restored blob = the saving caller's store ($x)" test "$(tree_sum "$p3")" = "$([ $x = A ] && echo "$sA" || echo "$sB")"
# negative controls (job n8 again: its two markers are intact); every one: refused, no PUT
SAS=$RW; ctl reset=1; export TT_CACHE_JOB_DIR=$T/jobn8; : > "$MOCK_LOG"
out=$(ns save); check "no NUGET_PACKAGES (which store?): save refused" grep -q 'NUGET_PACKAGES is not set' <<<"$out"
out=$(NUGET_PACKAGES="$pA/" ns save); check "NUGET_PACKAGES not exactly the exported path: refused" grep -q 'no restore marker' <<<"$out"
mkdir -p "$T/nother/pkg.z"; echo z > "$T/nother/pkg.z/z"
out=$(NUGET_PACKAGES=$T/nother ns save); check "NUGET_PACKAGES at a store no restore created: refused" grep -q 'no restore marker' <<<"$out"
local mA mB; mA=$(grep -lx "$pA" "$TT_CACHE_JOB_DIR"/store-nuget-*.marker | head -1); mB=$(grep -lx "$pB" "$TT_CACHE_JOB_DIR"/store-nuget-*.marker | head -1)
cp "$mA" "$T/nmarkA.bak"; cp "$mB" "$mA"
out=$(NUGET_PACKAGES=$pA ns save); check "marker naming another store (swapped): refused" grep -q 'does not match' <<<"$out"
sed '5s/$/0/' "$T/nmarkA.bak" > "$mA"
out=$(NUGET_PACKAGES=$pA ns save); check "marker for another key: refused" grep -q 'does not match' <<<"$out"
head -4 "$T/nmarkA.bak" > "$mA"
out=$(NUGET_PACKAGES=$pA ns save); check "old-format marker (no key/value): refused" grep -q 'does not match' <<<"$out"
cp "$T/nmarkA.bak" "$mA"
out=$(NUGET_PACKAGES=$pA TT_CACHE_WRITE=0 ns save); check "own store, TT_CACHE_WRITE=0: skipped" grep -q 'TT_CACHE_WRITE' <<<"$out"
out=$(env -u TF_BUILD NUGET_PACKAGES="$pB" "$CRED=$RW" TT_CACHE_WRITE=1 bash "$TT/store.sh" save nuget "${NL[@]}" 2>&1); check "own store, developer shell: skipped" grep -q 'trusted CI' <<<"$out"
out=$(NUGET_PACKAGES=$pB SYSTEM_PULLREQUEST_ISFORK=True ns save); check "own store, fork PR: skipped" grep -q 'trusted CI' <<<"$out"
out=$(NUGET_PACKAGES=$pB env "$CRED=$RO" bash "$TT/store.sh" save nuget "${NL[@]}" 2>&1); check "own store, read-only SAS: refused" grep -q 'read-only' <<<"$out"
check "  no PUT from any negative control" test "$(puts)" = 0
out=$(NUGET_PACKAGES=$pA ns save); check "control: the restored marker back in place, A saves" grep -q SAVED <<<"$out"

# 6. isolation: concurrent restores in ONE job dir get one stable and one private dir; separate job dirs each get their own stable path
SAS=$RO; newjob n4; local i ps=()
for i in 1 2 3; do ( ns restore > "$T/nconc.$i" ) & ps+=($!); done; wait "${ps[@]}"
check "concurrent, one job dir: exactly one claims the stable path" test "$(cat "$T"/nconc.? | grep -c "^export NUGET_PACKAGES=$TT_CACHE_JOB_DIR/store-nuget/store\$")" = 1
check "  three distinct dirs" test "$(cat "$T"/nconc.? | grep '^export NUGET_PACKAGES=' | sort -u | wc -l)" = 3
ps=(); for i in 1 2; do ( newjob n5$i; ns restore > "$T/nsep.$i" ) & ps+=($!); done; wait "${ps[@]}"
check "concurrent, separate job dirs: each gets its own stable path" bash -c 'grep -qx "export NUGET_PACKAGES=$1/jobn51/store-nuget/store" "$1/nsep.1" && grep -qx "export NUGET_PACKAGES=$1/jobn52/store-nuget/store" "$1/nsep.2"' _ "$T"
# 7. fail soft: an unreachable remote still gives the stable path (cold path = warm path)
newjob n6; out=$(at http://127.0.0.1:9 ns restore); p1=$(npath "$out")
check "remote down: stable path still exported, empty" bash -c '[ "$1" = "$2/store-nuget/store" ] && [ -d "$1" ] && [ -z "$(ls -A "$1")" ]' _ "$p1" "$TT_CACHE_JOB_DIR"
# 8. other tools keep their random private dirs
newjob n7; out=$(store restore pnpm "$LOCK"); check "pnpm still uses a random private dir" bash -c '! [ -e "$1/store-pnpm" ]' _ "$TT_CACHE_JOB_DIR"
export PATH=$OLDPATH; unset DOTNET_ROOT TT_CACHE_STORE_NUGET
}

run_sidecar() {
echo "== turbo sidecar"; export TT_CACHE_WRITE=0
docker image inspect ghcr.io/ducktors/turborepo-remote-cache:3.0.4 >/dev/null 2>&1 || { echo "  skip (image not present)"; return; }
GW=$(docker network inspect bridge -f '{{(index .IPAM.Config 0).Gateway}}' 2>/dev/null) || GW=172.17.0.1
# every container the sidecar tests start is recorded by name: assertions (and clean-up) concern those only, never other containers
export TT_CACHE_E2E_STARTED=$T/started; touch "$TT_CACHE_E2E_STARTED"      # append-only ledger: the EXIT trap removes every name in it
cat > "$T/rec-docker" <<'DEOF'
#!/usr/bin/env bash
if [ "$1" = run ]; then a=("$@"); for i in "${!a[@]}"; do [ "${a[$i]}" = --name ] && echo "${a[$((i+1))]}" >> "$TT_CACHE_E2E_STARTED"; done; fi
exec docker "$@"
DEOF
chmod +x "$T/rec-docker"; export TT_CACHE_CONTAINER_RT=$T/rec-docker
export "$EP=http://$GW:$PORT" TT_CACHE_JOB_DIR=$T/jobs; rm -rf "${TT_CACHE_JOB_DIR:?}"; mkdir -m 700 -p "$TT_CACHE_JOB_DIR"; ctl reset=1
sas_in_container() { docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$1" 2>/dev/null | grep -c "$2"; }
out=$(env "$CREDF=$RWF" "$ROCREDF=" "$DEVF=/nonexistent" bash "$TT/turbo-server.sh" start 2>&1); check "RW only + flag off => no remote cache, no container" bash -c '! grep -q TURBO_API <<<"$1" && grep -q "no read-only $2" <<<"$1"' _ "$out" "$NAME"
out=$(env "$CREDF=$RWF" "$ROCREDF=$ROF" bash "$TT/turbo-server.sh" start 2>/dev/null); name=$(sed -n 's/^export TT_CACHE_TURBO_NAME=//p' <<<"$out")
check "RW+RO, flag off: sidecar up read-only" grep -q 'TURBO_CACHE=remote:r,local:rw' <<<"$out"
romark=sp=rl rwmark=sp=racwl; [ "$BACKEND" = azure ] || romark=AKIARO rwmark=AKIARW
check "  sidecar env holds the RO credential, not RW" test "$(sas_in_container "$name" $romark)" = 1 -a "$(sas_in_container "$name" $rwmark)" = 0
tok=$(sed -n 's/^export TURBO_TOKEN=//p' <<<"$out"); port=$(sed -n 's/^export TURBO_API=http:\/\/127.0.0.1://p' <<<"$out"); : > "$MOCK_LOG"
code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $tok" -H 'Content-Type: application/octet-stream' --data-binary hello "http://127.0.0.1:$port/v8/artifacts/$(printf 'a%.0s' {1..64})?slug=turbo")
check "write through RO sidecar fails (http $code); any PUT carried the RO sp only" bash -c '[ "${1:0:1}" != 2 ] && [ "$(grep -c "^PUT.*sp=racwl" "$2")" = 0 ]' _ "$code" "$MOCK_LOG"
TT_CACHE_TURBO_NAME=$name bash "$TT/turbo-server.sh" stop >/dev/null
clearjob; out=$(TT_CACHE_WRITE=1 env "$CREDF=$RWF" bash "$TT/turbo-server.sh" start 2>/dev/null); name=$(sed -n 's/^export TT_CACHE_TURBO_NAME=//p' <<<"$out")
tok=$(sed -n 's/^export TURBO_TOKEN=//p' <<<"$out"); port=$(sed -n 's/^export TURBO_API=http:\/\/127.0.0.1://p' <<<"$out")
code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $tok" -H 'Content-Type: application/octet-stream' --data-binary hello "http://127.0.0.1:$port/v8/artifacts/$(printf 'b%.0s' {1..64})?slug=turbo")
check "writer sidecar (RW+flag) uploads (http $code)" test "${code:0:1}" = 2; check "  blob landed in storage" stat_has turbo
got=$(curl -s -H "Authorization: Bearer $tok" "http://127.0.0.1:$port/v8/artifacts/$(printf 'b%.0s' {1..64})?slug=turbo"); check "  and reads back" test "$got" = hello
head -c 12000000 /dev/urandom > "$T/large"
code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $tok" -H 'Content-Type: application/octet-stream' --data-binary "@$T/large" "http://127.0.0.1:$port/v8/artifacts/$(printf 'd%.0s' {1..64})?slug=turbo")
check "  a 12 MB artifact too (http $code)" bash -c 'curl -s -H "Authorization: Bearer $1" "$2" | cmp -s - "$3"' _ "$tok" "http://127.0.0.1:$port/v8/artifacts/$(printf 'd%.0s' {1..64})?slug=turbo" "$T/large"
TT_CACHE_TURBO_NAME=$name bash "$TT/turbo-server.sh" stop >/dev/null
# RW SAS + flag in a developer shell (no trusted CI): a reader with the RO SAS, never a writer
clearjob; out=$(env -u TF_BUILD TT_CACHE_WRITE=1 env "$CREDF=$RWF" "$ROCREDF=$ROF" bash "$TT/turbo-server.sh" start 2>&1); name=$(sed -n 's/^export TT_CACHE_TURBO_NAME=//p' <<<"$out")
check "RW+flag outside CI => read-only sidecar" bash -c 'grep -q "export TURBO_CACHE=remote:r,local:rw" <<<"$1" && grep -q "trusted CI" <<<"$1"' _ "$out"
[ -n "$name" ] && TT_CACHE_TURBO_NAME=$name bash "$TT/turbo-server.sh" stop >/dev/null
# watchdog: the START budget (TT_CACHE_DEADLINE) is spent long before a build ends; it must not turn into "outage" in the watchdog
clearjob; out=$(TT_CACHE_DEADLINE=$(( $(date +%s) + 4 )) TT_CACHE_WATCHDOG_INTERVAL=1 env "$CREDF=$RWF" "$ROCREDF=$ROF" bash "$TT/turbo-server.sh" start 2>/dev/null); name=$(sed -n 's/^export TT_CACHE_TURBO_NAME=//p' <<<"$out")
sleep 9; check "watchdog: healthy sidecar survives past the start deadline, breaker closed" bash -c 'docker inspect "$1" >/dev/null 2>&1 && test -z "$(bash "$2/turbo-server.sh" env)"' _ "$name" "$TT"
TT_CACHE_TURBO_NAME=$name bash "$TT/turbo-server.sh" stop >/dev/null; clearjob
# watchdog: a failing docker CLI must NOT kill; a storage outage (2 consecutive failed probes) must
cat > "$T/flaky-docker" <<DEOF
#!/usr/bin/env bash
[ "\$1" = inspect ] && { echo "Cannot connect to the Docker daemon" >&2; exit 1; }
exec "$T/rec-docker" "\$@"
DEOF
chmod +x "$T/flaky-docker"
clearjob; out=$(TT_CACHE_CONTAINER_RT=$T/flaky-docker TT_CACHE_WATCHDOG_INTERVAL=1 env "$CREDF=$RWF" "$ROCREDF=$ROF" bash "$TT/turbo-server.sh" start 2>/dev/null); name=$(sed -n 's/^export TT_CACHE_TURBO_NAME=//p' <<<"$out")
sleep 5; check "watchdog: failing 'docker inspect' does not kill the sidecar" bash -c 'docker inspect "$1" >/dev/null 2>&1' _ "$name"
kill $MOCK; sleep 0.3
for _ in 1 2 3 4 5 6 7 8 9 10; do docker inspect "$name" >/dev/null 2>&1 || break; sleep 1; done
check "watchdog: storage outage (2 failed probes) removes sidecar" bash -c '! docker inspect "$1" >/dev/null 2>&1' _ "$name"
check "  env now exports TURBO_CACHE=local:rw (breaker marker)" grep -q 'TURBO_CACHE=local:rw' <<<"$(bash "$TT/turbo-server.sh" env)"
python3 "$HERE/mock-blob.py" "$PORT" "$MOCK_LOG" & MOCK=$!; sleep 0.5; clearjob
cat > "$T/norm-docker" <<DEOF
#!/usr/bin/env bash
[ "\$1" = rm ] && exit 1
exec "$T/rec-docker" "\$@"
DEOF
chmod +x "$T/norm-docker"
out=$(TT_CACHE_CONTAINER_RT=$T/norm-docker TT_CACHE_WATCHDOG_INTERVAL=1 env "$CREDF=$RWF" "$ROCREDF=$ROF" bash "$TT/turbo-server.sh" start 2>/dev/null); name=$(sed -n 's/^export TT_CACHE_TURBO_NAME=//p' <<<"$out")
check "(pre) breaker closed: env prints nothing" test -z "$(bash "$TT/turbo-server.sh" env)"
kill $MOCK; sleep 9
check "rm fails: sidecar survives but env => TURBO_CACHE=local:rw" bash -c 'docker inspect "$1" >/dev/null 2>&1 && grep -q "TURBO_CACHE=local:rw" <<<"$2"' _ "$name" "$(bash "$TT/turbo-server.sh" env)"
docker rm -f "$name" >/dev/null 2>&1
python3 "$HERE/mock-blob.py" "$PORT" "$MOCK_LOG" & MOCK=$!; sleep 0.5; clearjob
# readiness deadline: backend unreachable from the container (127.0.0.1 = its own loopback) but fine for the host probe
MARK=$(wc -l < "$TT_CACHE_E2E_STARTED"); s=$(date +%s%3N); out=$(TT_CACHE_READY_DEADLINE=10 env "$EP=http://127.0.0.1:$PORT" "$CREDF=$RWF" "$ROCREDF=$ROF" bash "$TT/turbo-server.sh" start 2>&1); e=$(( $(date +%s%3N) - s ))
check "bad backend: no authenticated 200/404 => not ready, remote disabled (${e}ms incl. container start)" bash -c 'grep -q "not ready" <<<"$1" && ! grep -q TURBO_API <<<"$1" && [ "$2" -le 16000 ]' _ "$out" "$e"
gone() { local new; new=$(tail -n +"$((MARK + 1))" "$TT_CACHE_E2E_STARTED"); [ -n "$new" ] || return 1; local n; while read -r n; do ! docker inspect "$n" >/dev/null 2>&1 || return 1; done <<<"$new"; }
for _ in 1 2 3 4 5 6 7 8 9 10; do gone && break; sleep 0.5; done
check "  no container of this suite left behind" gone
unset TT_CACHE_CONTAINER_RT
}

# the same blobs without Docker: turbo-reader.py takes the container's place
run_reader() {
echo "== turbo reader (no Docker)"; export TT_CACHE_WRITE=0; ctl reset=1; newjob 60
local out tok port name code h miss s
h=$(printf 'c%.0s' {1..64}); miss=$(printf 'd%.0s' {1..64})
printf artifact-bytes > "$T/artifact"; plant "turbo/$h" "$T/artifact"
# a docker CLI without a daemon, as in many agent sandboxes
printf '#!/bin/sh\necho "Cannot connect to the Docker daemon" >&2; exit 1\n' > "$T/no-daemon"; chmod +x "$T/no-daemon"; export TT_CACHE_CONTAINER_RT=$T/no-daemon
rstart() { out=$(env "$@" TT_CACHE_WATCHDOG_INTERVAL=1 bash "$TT/turbo-server.sh" start 2>&1); name=$(sed -n 's/^export TT_CACHE_TURBO_NAME=//p' <<<"$out")
  tok=$(sed -n 's/^export TURBO_TOKEN=//p' <<<"$out"); port=$(sed -n 's/^export TURBO_API=http:\/\/127.0.0.1://p' <<<"$out"); }
rq() { curl -s -o "$T/body" -w '%{http_code}' -H "Authorization: Bearer $tok" "$@"; }
rgone() { for _ in $(seq 50); do kill -0 "${1##*.}" 2>/dev/null || return 0; sleep 0.2; done; return 1; }
rstart "$CREDF"="$ROF"
check "no daemon: the reader serves, read-only" bash -c 'grep -q "^export TT_CACHE_TURBO_NAME=tt-reader-" <<<"$1" && grep -q "TURBO_CACHE=remote:r,local:rw" <<<"$1"' _ "$out"
code=$(rq "http://127.0.0.1:$port/v8/artifacts/$h?slug=turbo"); check "  an artifact of CI arrives unchanged (http $code)" test "$code $(cat "$T/body")" = "200 artifact-bytes"
code=$(rq -I "http://127.0.0.1:$port/v8/artifacts/$h"); check "  HEAD (http $code)" test "$code" = 200
code=$(rq "http://127.0.0.1:$port/v8/artifacts/$miss"); check "  absent = 404 (http $code)" test "$code" = 404
code=$(rq "http://127.0.0.1:$port/v8/artifacts/../index/x" --path-as-is); check "  only artifact names are looked up (http $code)" test "$code" = 404
code=$(curl -s -o /dev/null -w '%{http_code}' -H 'Authorization: Bearer wrong' "http://127.0.0.1:$port/v8/artifacts/$h"); check "  a wrong token is refused (http $code)" test "$code" = 401
: > "$MOCK_LOG"; code=$(rq -X PUT --data-binary x "http://127.0.0.1:$port/v8/artifacts/$miss"); check "  an upload is refused, nothing reaches the storage (http $code)" test "$code $(puts)" = "403 0"
check "  the credential is in no command line and no environment" bash -c '! tr "\0" "\n" < "/proc/$1/cmdline" | grep -qE "sig=|dummyro" && ! tr "\0" "\n" < "/proc/$1/environ" | grep -q dummyro' _ "${name##*.}"
TT_CACHE_TURBO_NAME=$name bash "$TT/turbo-server.sh" stop >/dev/null; check "  stop ends it" rgone "$name"
clearjob; rstart "$CREDF"="$RWF" "$ROCREDF"=
check "RW credential only, not writing: no reader" bash -c '! grep -q TURBO_API <<<"$1" && grep -q "no read-only $2" <<<"$1"' _ "$out" "$NAME"
clearjob; rstart TT_CACHE_WRITE=1 "$CREDF"="$RWF"
check "trusted CI writer without Docker: reads, and says that it uploads nothing" bash -c 'grep -q "uploads no turbo artifacts" <<<"$1" && grep -q "TURBO_CACHE=remote:r,local:rw" <<<"$1"' _ "$out"
: > "$MOCK_LOG"; rq "http://127.0.0.1:$port/v8/artifacts/$h" >/dev/null; check "  with the read-only credential" bash -c 'grep -q "^GET.*sp=rl " "$1" && ! grep -q sp=racwl "$1"' _ "$MOCK_LOG"
TT_CACHE_TURBO_NAME=$name bash "$TT/turbo-server.sh" stop >/dev/null
clearjob; rstart "$CREDF"="$ROF" TT_CACHE_TURBO_SERVER=docker; check "TT_CACHE_TURBO_SERVER=docker: no reader" bash -c '! grep -q TURBO_API <<<"$1"' _ "$out"
clearjob; sleep 300 & s=$!; rstart "$CREDF"="$ROF" TT_CACHE_OWNER_PID=$s; kill $s; wait $s 2>/dev/null
check "the run that started it is gone: so is the reader" rgone "$name"
clearjob; rstart "$CREDF"="$ROF"; kill $MOCK; check "storage outage: the watchdog removes it" rgone "$name"
check "  env now exports TURBO_CACHE=local:rw" grep -q 'TURBO_CACHE=local:rw' <<<"$(bash "$TT/turbo-server.sh" env)"
python3 "$HERE/mock-blob.py" "$PORT" "$MOCK_LOG" & MOCK=$!; sleep 0.5; clearjob; unset TT_CACHE_CONTAINER_RT
}

run_sccache() {
echo "== sccache"
mkdir -p "$T/bin"; cat > "$T/bin/sccache" <<'EOF'
#!/usr/bin/env bash
[ -z "${SCCACHE_BUCKET:-}" ] || SCCACHE_AZURE_CONNECTION_STRING="s3 $SCCACHE_S3_RW_MODE $AWS_ACCESS_KEY_ID ${AWS_SESSION_TOKEN:-none}"
case $1 in --start-server) printf '%s\n' "${SCCACHE_AZURE_CONNECTION_STRING:-}" > "$SC_LOG.remote" ;; *) SCCACHE_AZURE_CONNECTION_STRING=$(cat "$SC_LOG.remote" 2>/dev/null) ;; esac
echo "$* uds=${SCCACHE_SERVER_UDS:+set} port=${SCCACHE_SERVER_PORT:-none} az=$([ -n "${SCCACHE_AZURE_CONNECTION_STRING:-}" ] && echo 1 || echo 0)" >> "$SC_LOG"
case $1 in
  --version) echo "sccache 0.21.0" ;;
  --start-server) [ "${SC_FAIL_AZ:-0}" = 1 ] && [ -n "${SCCACHE_AZURE_CONNECTION_STRING:-}" ] && exit 1; exit 0 ;;
  --show-stats) [ -n "${SCCACHE_AZURE_CONNECTION_STRING:-}" ] && echo "Cache location                  $(case $SCCACHE_AZURE_CONNECTION_STRING in s3*) echo s3 ;; *) echo azblob ;; esac), name: cache" || echo "Cache location Local disk" ;;
esac
EOF
chmod +x "$T/bin/sccache"; export SC_LOG=$T/sc.log PATH="$T/bin:$PATH" TT_CACHE_TOOLS_DIR=$T/none; : > "$SC_LOG"; ctl reset=1; newjob 20
r=$(env "$CRED=$RO" bash -c ". '$TT/sccache.env.sh'; echo \"uds=\${SCCACHE_SERVER_UDS:-} az=\${SCCACHE_AZURE_RW_MODE:-}\"" 2>/dev/null)
[ "$BACKEND" = azure ] || r="$r$(cut -d' ' -f2 "$SC_LOG.remote")"      # S3: the mode is the server's, not in the shell
check "job-owned UDS endpoint, remote RO ($r)" grep -Eq 'uds=/.+/tt-sccache\..+/s az=READ_ONLY' <<<"$r"; check "  nothing foreign stopped (fresh endpoint)" bash -c '! grep -q stop-server "$1"' _ "$SC_LOG"
check "  fresh server started on that endpoint" grep -Eq '^--start-server uds=set port=none az=1' "$SC_LOG"
: > "$SC_LOG"; r=$(SC_FAIL_AZ=1 env "$CRED=$RO" bash -c ". '$TT/sccache.env.sh'; echo \"az=\${SCCACHE_AZURE_CONNECTION_STRING:+set}\"" 2>/dev/null)
check "azure init fails => remote disabled for the job, local server started" bash -c 'grep -q "^az=$" <<<"$1" && grep -Eq "start-server.* az=0" "$2"' _ "$r" "$SC_LOG"
# sccache-wrap: which compiles may share their entry between folders.  The stub shows what the real sccache would get
local c=$T/co d=$T/co/target/debug/deps h=$T/ch both; mkdir -p "$d" "$h" "$T/crate/src" "$T/gen"
cat > "$T/real-sccache" <<'EOF'
#!/usr/bin/env bash
[ -z "${MAKE_SO:-}" ] || echo so > "$MAKE_SO"
echo "[${SCCACHE_BASEDIRS-unset}] ,${SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS:-}, primary=${CARGO_PRIMARY_PACKAGE:-}"
EOF
chmod +x "$T/real-sccache"; echo 'pub fn a() {}' > "$T/crate/src/lib.rs"
both="--remap-path-prefix=$c=/tt --remap-path-prefix=$h=/cargo"
# shellcheck disable=SC2086
wrap() { env TT_CACHE_SCCACHE_BIN="$T/real-sccache" TT_CACHE_CHECKOUT="$c" CARGO_HOME="$h" CARGO_MANIFEST_DIR="$T/crate" "${WENV[@]}" "$TT/sccache-wrap/sccache" "$@"; }
crate() { wrap rustc --crate-name a --crate-type lib --out-dir "$d" -L "dependency=$d" "$@"; }
macro() { local n=$1; shift; WENV+=(MAKE_SO="$d/lib$n-$H.so"); wrap rustc --crate-name "$n" --crate-type proc-macro --out-dir "$d" -L "dependency=$d" -C "extra-filename=-$H" $both "$@" >/dev/null; WENV=(); }
local WENV=() H=0123456789abcdef
r=$(crate $both); check "wrapper: a plain crate shares its entry between folders" grep -qF "[$c:$h]" <<<"$r"
r=$(crate "--remap-path-prefix=$c=/tt"); check "  not when the cargo home is not remapped" grep -qF '[]' <<<"$r"
r=$(crate $both @args); check "  not with a response file" grep -qF '[]' <<<"$r"
r=$(wrap cc -c x.c); check "  another compiler goes through untouched" grep -qF '[unset]' <<<"$r"
WENV=(FOO_DIR="$c/x"); r=$(crate $both); check "  every variable stays in the key as it is" grep -qF ',FOO_DIR,' <<<"$r"
echo 'include!(concat!(env!("OUT_DIR"), "/a.rs"));' > "$T/crate/src/lib.rs"; WENV=(OUT_DIR="$T/gen"); r=$(crate $both)
check "  OUT_DIR only names an included file: out of the key" bash -c 'grep -qF "[$2]" <<<"$1" && ! grep -qF ",OUT_DIR," <<<"$1"' _ "$r" "$c:$h"
echo 'pub const D: &str = env!("OUT_DIR");' >> "$T/crate/src/lib.rs"; r=$(crate $both); check "  OUT_DIR as a value: in the key" grep -qF ',OUT_DIR,' <<<"$r"
WENV=(CARGO_PRIMARY_PACKAGE=1); r=$(crate $both); check "  CARGO_PRIMARY_PACKAGE dropped when the crate does not name it" grep -q 'primary=$' <<<"$r"
echo 'pub const P: Option<&str> = option_env!("CARGO_PRIMARY_PACKAGE");' > "$T/crate/src/lib.rs"; r=$(crate $both); check "  kept when it does" grep -q 'primary=1$' <<<"$r"
WENV=(); echo '#[proc_macro] pub fn m(i: TokenStream) -> TokenStream { i }' > "$T/crate/src/lib.rs"; macro m
r=$(crate $both --extern "m=$d/libm-$H.so"); check "wrapper: a macro that cannot see where it runs" grep -qF "[$c:$h]" <<<"$r"
echo changed >> "$d/libm-$H.so"; r=$(crate $both --extern "m=$d/libm-$H.so"); check "  its library changed since the verdict: not trusted" grep -qF '[]' <<<"$r"
rm -rf "$d"; mkdir -p "$d"; echo 'fn m() { std::env::var("PWD"); }' > "$T/crate/src/lib.rs"; macro m
r=$(crate $both --extern "m=$d/libm-$H.so"); check "wrapper: a macro that reads the environment: this folder only" grep -qF '[]' <<<"$r"
r=$(crate $both); check "  a crate that does not use it still shares" grep -qF "[$c:$h]" <<<"$r"
echo "meta -$H" > "$d/libdep-1.rmeta"; r=$(crate $both --extern "dep=$d/libdep-1.rmeta"); check "  a crate that gets it through a dependency does not" grep -qF '[]' <<<"$r"
if [ "$BACKEND" = s3 ]; then
  r=$(AWS_SESSION_TOKEN=mine AWS_ACCESS_KEY_ID=MINE TT_CACHE_WRITE=1 env "$CRED=$RO" bash -c ". '$TT/sccache.env.sh'; echo \"\$AWS_ACCESS_KEY_ID \$AWS_SESSION_TOKEN \${SCCACHE_BUCKET:-unset}\"" 2>/dev/null)
  check "S3: the shell keeps its own AWS_* and gets no bucket ($r)" test "$r" = "MINE mine unset"
  check "  the server has the cache key and no foreign token" grep -qx 's3 READ_ONLY AKIARO none' "$SC_LOG.remote"
  TT_CACHE_WRITE=1 env "$CRED=$RW" bash -c ". '$TT/sccache.env.sh'" 2>/dev/null; check "S3: trusted CI with a RW key writes" grep -q '^s3 READ_WRITE AKIARW dummy/token' "$SC_LOG.remote"
  env -u TF_BUILD TT_CACHE_WRITE=1 "$CRED=$RW" bash -c ". '$TT/sccache.env.sh'" 2>/dev/null; check "S3: a developer shell with a RW key + flag reads only" grep -q '^s3 READ_ONLY' "$SC_LOG.remote"
fi
run_sccache_real
}

# the pinned sccache itself against the mock: a trusted CI run fills the cache, a reader with an empty local cache gets a hit
run_sccache_real() {
[ "$BACKEND" = s3 ] || return 0      # (the mock's Azure half answers only what tt-cache's own scripts send)
command -v rustc >/dev/null 2>&1 || { echo "  skip real sccache (no rustc)"; return; }
local tools; tools=$(TT_CACHE_TOOLS_DIR=$T/tools bash "$TT/install-sccache.sh" 2>/dev/null) || { echo "  skip real sccache (no download)"; return; }
ctl reset=1; newjob 21; mkdir -p "$T/crate"; echo 'pub fn f() -> u32 { 42 }' > "$T/crate/lib.rs"
sc_run() { # <credential> [VAR=value...]: compile once with a fresh server and an empty local disk cache -> its stats
  rm -rf "$T/crate/out" "$T/scdisk"; mkdir -p "$T/crate/out"
  env "$CRED=$1" "${@:2}" TT_CACHE_TOOLS_DIR="$tools" SCCACHE_DIR="$T/scdisk" PATH="$tools:$PATH" bash -c '. "$1/sccache.env.sh"; cd "$2" || exit 1
    sccache rustc --crate-name c --crate-type lib --emit=metadata,link,dep-info --out-dir out lib.rs || echo COMPILE-FAILED
    sleep 1; sccache --show-stats; sccache --stop-server >/dev/null 2>&1' _ "$TT" "$T/crate" 2>&1; }
out=$(sc_run "$RW" TT_CACHE_WRITE=1); check "real sccache: trusted CI compiles and uploads" bash -c 'grep -Eq "^Cache misses  *1( |$)" <<<"$1" && curl -s "$2/__stat" | grep -q "sccache/[0-9a-f]/"' _ "$out" "http://127.0.0.1:$PORT"
out=$(sc_run "$RO"); check "  a reader with an empty disk cache hits it" bash -c 'grep -Eq "^Cache hits  *1( |$)" <<<"$1" && ! grep -q COMPILE-FAILED <<<"$1"' _ "$out"
echo 'pub fn f() -> u32 { 43 }' > "$T/crate/lib.rs"; : > "$MOCK_LOG"
out=$(sc_run "$RO"); check "  a reader's miss compiles and uploads nothing" bash -c 'grep -Eq "^Cache misses  *1( |$)" <<<"$1" && ! grep -q "^PUT" "$2"' _ "$out" "$MOCK_LOG"
}

run_infra() {
echo "== infra scripts"
local -x TT_CACHE_BACKEND=azure
local -x TT_CACHE_SUBSCRIPTION=test-subscription TT_CACHE_ACCOUNT=teststorage TT_CACHE_RESOURCE_GROUP=test-group
local -x TT_CACHE_KV=test-vault TT_CACHE_SUBSCRIPTION_NAME="$TT_CACHE_SUBSCRIPTION"
check "azure: a token without a configured endpoint leaves the cache local" \
  env -u TT_CACHE_AZURE_ACCOUNT -u TT_CACHE_AZURE_BLOB_ENDPOINT TT_CACHE_AZURE_SAS='sp=rl&sig=test' bash -eu -c \
  '. "$1"; tt_load_sas; test "$TT_CACHE_ACTIVE_BACKEND" = none && test -z "$TT_CACHE_ENDPOINT" && test -z "$TT_CACHE_SAS"' _ "$TT/lib.sh"
mkdir -p "$T/fake"; export FAKE_DIR=$T/fake
cat > "$T/fake/az" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  *"management-policy show"*) case ${AZ_MODE:-} in ok) echo '{"policy":{"rules":[{"name":"x"}]}}' ;; null) echo '{"policy":null}' ;; obj) echo '{"policy":{"rules":{}}}' ;; empty) echo '' ;; esac ;;
  *"management-policy create"*) echo CREATED >> "$FAKE_DIR/created" ;;
esac
exit 0
EOF
chmod +x "$T/fake/az"
for m in null obj empty; do rm -f "$T/fake/created"; AZ_MODE=$m PATH="$T/fake:$PATH" bash "$REPO/infra/azure/setup.sh" >/dev/null 2>&1; rc=$?
  check "setup.sh: response '$m' aborts (rc=$rc), policy not written" test "$rc" != 0 -a ! -e "$T/fake/created"; done
rm -f "$T/fake/created"; AZ_MODE=ok PATH="$T/fake:$PATH" bash "$REPO/infra/azure/setup.sh" >/dev/null 2>&1; check "setup.sh: valid rules array proceeds" test -e "$T/fake/created"
cat > "$T/fake/az" <<'EOF'
#!/usr/bin/env bash
printf '%s' "$AZ_TOKEN"
EOF
for tc in '?sv=1&sp=rl&se=2999&sig=a:OK' 'sv=1&se=2999&sp=lr&sig=a:OK' 'sv=1&sp=rwl&sig=a:BAD' 'sv=1&sp=r&sig=a:BAD' 'sv=1&sig=a:BAD' '?sp=rl&sig=a:OK'; do
  tok=${tc%:*}; want=${tc##*:}; dd=$T/devdir.$RANDOM; o=$dd/dev.sas
  PATH="$T/fake:$PATH" AZ_TOKEN=$tok TT_CACHE_DEV_SAS_FILE=$o bash "$REPO/tt-cache/login.sh" >/dev/null 2>&1; rc=$?
  if [ "$want" = OK ]; then check "login.sh accepts '${tok%%&sig*}'" bash -c 'test "$1" = 0 && test -f "$2" && ! grep -q "^?" "$2" && [ "$(stat -c %a "$2")" = 600 ]' _ "$rc" "$o"
  else check "login.sh refuses '${tok%%&sig*}'" bash -c 'test "$1" != 0 && ! test -f "$2"' _ "$rc" "$o"; fi
  check "  no temp files left" test "$(ls -A "$dd" | grep -vc '^dev.sas$')" = 0
done
cat > "$T/fake/az" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  *generate-sas*) case "$*" in *"$AZ_FAIL_MINT"*) [ -n "${AZ_FAIL_MINT:-}" ] && exit 1 ;; esac; printf 'sv=1&sp=x&sig=tok' ;;
esac
exit 0
EOF
cat > "$T/fake/gh" <<'EOF'
#!/usr/bin/env bash
case "$*" in *example/failing*) exit 1 ;; esac; exit 0
EOF
chmod +x "$T/fake/az" "$T/fake/gh"
o=$T/mint-no-repos; out=$(PATH="$T/fake:$PATH" TT_CACHE_GH_REPOS= bash "$REPO/infra/azure/mint-tokens.sh" "$o" --publish 2>&1); rc=$?
check "mint: publishing requires explicit GitHub destinations before minting" bash -c 'test "$1" != 0 && test ! -e "$2" && grep -q TT_CACHE_GH_REPOS <<<"$3"' _ "$rc" "$o" "$out"
o=$T/mint1; out=$(PATH="$T/fake:$PATH" TT_CACHE_GH_REPOS="example/failing example/working" bash "$REPO/infra/azure/mint-tokens.sh" "$o" --publish 2>&1); rc=$?
check "mint: failed destination => non-zero + per-destination report" bash -c 'test "$1" != 0 && grep -q "FAIL  github example/failing" <<<"$2" && grep -q "OK    github example/working" <<<"$2" && grep -q "OK    keyvault.*rw" <<<"$2"' _ "$rc" "$out"
check "  tokens 600, no temp leftovers" bash -c '[ "$(stat -c %a "$1/ci.sas")" = 600 ] && [ -z "$(ls -A "$1" | grep "^\.")" ]' _ "$o"
o=$T/mint2; PATH="$T/fake:$PATH" AZ_FAIL_MINT=racwl bash "$REPO/infra/azure/mint-tokens.sh" "$o" >/dev/null 2>&1; rc=$?
check "mint: az failure propagates (rc=$rc), no partial/temp files" bash -c 'test "$1" != 0 && [ -z "$(ls -A "$2")" ]' _ "$rc" "$o"
# AWS: the bucket script (a stub `aws`) and the developer login (stub `aws`, the mock's bucket)
cat > "$T/fake/aws" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  *head-bucket*) [ "${AWS_MODE:-}" != new ] || { echo "An error occurred (404)" >&2; exit 254; } ;;
  *get-bucket-lifecycle*) case ${AWS_MODE:-} in new) echo "An error occurred (NoSuchLifecycleConfiguration)" >&2; exit 254 ;; denied) echo "An error occurred (AccessDenied)" >&2; exit 254 ;;
     null) echo '{"Rules":null}' ;; ok) echo '{"Rules":[{"ID":"theirs"},{"ID":"tt-cache-expire","Expiration":{"Days":99}}]}' ;; esac ;;
  *put-bucket-lifecycle*) printf '%s' "${@: -1}" > "$FAKE_DIR/lifecycle" ;;
  *put-public-access-block*) touch "$FAKE_DIR/blocked" ;;
  *create-bucket*) echo "$*" > "$FAKE_DIR/bucket" ;;
  *export-credentials*) [ -n "$AWS_KEYS" ] || exit 255; printf '%s\n' "$AWS_KEYS" ;;
esac
EOF
chmod +x "$T/fake/aws"
aws_setup() { rm -f "$T"/fake/{lifecycle,bucket,blocked}; AWS_MODE=$1 PATH="$T/fake:$PATH" TT_CACHE_S3_REGION=eu-west-1 bash "$REPO/infra/aws/setup.sh" >/dev/null 2>&1; }
aws_setup new; check "aws setup: new bucket in its region, public access blocked, one lifecycle rule" bash -c 'grep -q LocationConstraint=eu-west-1 "$1/bucket" && [ -e "$1/blocked" ] && jq -e ".Rules|length==1 and .[0].Expiration.Days==14" "$1/lifecycle" >/dev/null' _ "$T/fake"
aws_setup ok; check "aws setup: foreign lifecycle rules kept, ours replaced, bucket not recreated" bash -c 'jq -e "([.Rules[]|.ID]==[\"theirs\",\"tt-cache-expire\"]) and .Rules[1].Expiration.Days==14" "$1/lifecycle" >/dev/null && [ ! -e "$1/bucket" ]' _ "$T/fake"
for m in null denied; do aws_setup $m; rc=$?; check "aws setup: lifecycle read '$m' aborts (rc=$rc), rules not written" test "$rc" != 0 -a ! -e "$T/fake/lifecycle"; done
pol() { bash "$REPO/infra/aws/setup.sh" policy "$1"; }
check "aws policies: the reader's has no write action, the writer's has" bash -c '! grep -q "Put\|Delete\|Abort" <<<"$1" && grep -q GetObject <<<"$1" && grep -q PutObject <<<"$2"' _ "$(pol reader)" "$(pol writer)"
aws_login() { o=$T/s3dev.$RANDOM/dev.s3; PATH="$T/fake:$PATH" AWS_KEYS=$1 TT_CACHE_BACKEND=s3 TT_CACHE_S3_ENDPOINT=http://127.0.0.1:$PORT TT_CACHE_S3_DEV_FILE=$o bash "$REPO/tt-cache/login.sh" >/dev/null 2>&1; }
local rokeys=$'AWS_ACCESS_KEY_ID=AKIARO\nAWS_SECRET_ACCESS_KEY=dummyro+/secret' rwkeys=$'AWS_ACCESS_KEY_ID=AKIARW\nAWS_SECRET_ACCESS_KEY=dummyrw+/secret\nAWS_SESSION_TOKEN=dummy/token+rw=='
aws_login "$rokeys"; rc=$?; check "S3 login: read-only keys accepted, stored as ro, mode 600" bash -c 'test "$1" = 0 && grep -qx TT_CACHE_S3_ACCESS=ro "$2" && [ "$(stat -c %a "$2")" = 600 ] && [ "$(ls -A "$(dirname "$2")")" = dev.s3 ]' _ "$rc" "$o"
aws_login "$rwkeys"; rc=$?; check "S3 login: keys that may write are refused, nothing stored or uploaded" bash -c 'test "$1" != 0 && [ -z "$(ls -A "$(dirname "$2")")" ] && ! curl -s "$3/__stat" | grep -q access-check' _ "$rc" "$o" "http://127.0.0.1:$PORT"
aws_login "${rokeys/dummyro/wrong}"; rc=$?; check "S3 login: keys the bucket rejects are refused" test "$rc" != 0 -a ! -e "$o"
key_login() { o=$T/s3dev.$RANDOM/dev.s3; printf '%s\n' "$@" | PATH="$T/fake:$PATH" AWS_KEYS= TT_CACHE_BACKEND=s3 TT_CACHE_S3_ENDPOINT=http://127.0.0.1:$PORT TT_CACHE_S3_DEV_FILE=$o bash "$REPO/tt-cache/login.sh" --keys >/dev/null 2>&1; }
key_login AKIARO dummyro+/secret; rc=$?; check "S3 login --keys: a typed read-only key is stored as ro, no aws CLI" bash -c 'test "$1" = 0 && grep -qx TT_CACHE_S3_ACCESS=ro "$2" && [ "$(stat -c %a "$2")" = 600 ]' _ "$rc" "$o"
key_login "" ""; rc=$?; check "S3 login --keys: nothing typed, no file" test "$rc" != 0 -a ! -e "$o"
s3check() { out=$(TT_CACHE_S3_ENDPOINT=http://127.0.0.1:$PORT TT_CACHE_S3_CREDENTIALS=$1 TT_CACHE_S3_CREDENTIALS_RO=$2 bash "$REPO/tt-cache/s3-check.sh" 2>&1); }
s3check "$rwkeys" "$rokeys"; rc=$?; check "s3-check: a good bucket passes and keeps no test object" bash -c 'test "$1" = 0 && ! grep -q FAIL <<<"$2" && ! grep -q secret <<<"$2" && ! curl -s "$3/__stat" | grep -q access-check && [ "$(curl -s "$3/__uploads")" = "[]" ]' _ "$rc" "$out" "http://127.0.0.1:$PORT"
s3check "$rwkeys" "$rwkeys"; rc=$?; check "s3-check: a 'read-only' key that may write fails" bash -c 'test "$1" != 0 && grep -q "FAIL  read-only key: an upload is refused" <<<"$2"' _ "$rc" "$out"
s3check "${rwkeys/dummyrw/wrong}" "$rokeys"; rc=$?; check "s3-check: a wrong secret stops with the server's reason" bash -c 'test "$1" != 0 && grep -q SignatureDoesNotMatch <<<"$2"' _ "$rc" "$out"
aws_login ""; rc=$?; check "S3 login: no profile, no file" test "$rc" != 0 -a ! -e "$o"
}

run_timeouts() {
echo "== timeouts (size-aware turbo request timeouts; no docker)"
export TT_CACHE_WRITE=0; unset "$CRED" TT_CACHE_STORE_DIR   # a reader, whatever earlier scopes exported
. "$TT/lib.sh"
check "lookup / unknown size => 3 s" test "$(tt_transfer_timeout 0 3)" = 3
check "670 MB at 4 MiB/s => 3 + 159 s" test "$(tt_transfer_timeout 670000000 3)" = 162
check "1 MiB artifact => 4 s" test "$(TT_CACHE_REMOTE_MIN_BPS=1048576 tt_transfer_timeout 1048576 3)" = 4
check "capped at TT_CACHE_REMOTE_MAX_TIMEOUT" test "$(TT_CACHE_REMOTE_MAX_TIMEOUT=60 tt_transfer_timeout 99999999999 3)" = 60
check "garbage size => base" test "$(tt_transfer_timeout abc 15)" = 15
newjob 40; ctl reset=1
big=$(printf 'a%.0s' {1..64}); small=$(printf 'b%.0s' {1..64}); miss=$(printf 'c%.0s' {1..64})
head -c 9000000 /dev/zero > "$T/big"; plant "turbo/$big" "$T/big"; printf x > "$T/small"; plant "turbo/$small" "$T/small"
hf=$T/hashes; printf '%s\n%s\n%s\nnot-a-hash;rm\n' "$small" "$miss" "$big" > "$hf"
out=$(TT_CACHE_REMOTE_MIN_BPS=1000000 bash "$TT/turbo-server.sh" sizes "$hf" 2>&1)
check "sizes: largest planned hit (9 MB @1 MB/s) => 3 + 9 s download" grep -q 'TURBO_REMOTE_CACHE_TIMEOUT=12$' <<<"$out"
check "  reader: RO SAS used (no write power for sizing)" grep -q "HEAD .* sp=rl " "$MOCK_LOG"
check "  upload bounded by the 1 GiB hint, capped at 600" grep -q 'TURBO_REMOTE_CACHE_UPLOAD_TIMEOUT=600$' <<<"$out"
printf '%s\n' "$small" "$miss" > "$hf"
out=$(bash "$TT/turbo-server.sh" sizes "$hf" 2>/dev/null)
check "sizes: only small hits/misses => short 3 s lookup timeout" grep -q 'TURBO_REMOTE_CACHE_TIMEOUT=3$' <<<"$out"
out=$(TT_CACHE_REMOTE_CACHE_TIMEOUT=77 bash "$TT/turbo-server.sh" sizes "$hf" 2>/dev/null)
check "sizes: explicit TT_CACHE_REMOTE_CACHE_TIMEOUT wins (no export)" bash -c '! grep -q TURBO_REMOTE_CACHE_TIMEOUT <<<"$1"' _ "$out"
ctl slow_head=4; printf '%s\n' "$big" > "$hf"; s0=$(date +%s)
out=$(TT_CACHE_SIZE_BUDGET=1 TT_CACHE_REMOTE_MIN_BPS=1000000 bash "$TT/turbo-server.sh" sizes "$hf" 2>/dev/null); ctl slow_head=0
check "sizes: slow storage => budget respected (<=3 s), falls back to 3 s" bash -c 'test $(( $(date +%s) - $2 )) -le 3 && grep -q "TURBO_REMOTE_CACHE_TIMEOUT=3$" <<<"$1"' _ "$out" "$s0"
# ONE deadline for all HEADs: 33 stalled hashes with a 1 s budget used to take ~4 s (1 s per batch of 16)
ctl slow_head=4; : > "$hf"; for i in $(seq 1 33); do printf '%064x\n' "$i" >> "$hf"; done; s0=$(date +%s%3N)
out=$(TT_CACHE_SIZE_BUDGET=1 bash "$TT/turbo-server.sh" sizes "$hf" 2>&1); ctl slow_head=0; el=$(( $(date +%s%3N) - s0 ))
check "sizes: 33 stalled HEADs, 1 s budget => one deadline (${el} ms <= 1800), defaults kept" bash -c 'test "$2" -le 1800 && ! grep -q "TURBO_REMOTE_CACHE_TIMEOUT=[0-9]" <<<"$1"' _ "$out" "$el"
s0=$(date +%s%3N); out=$(TT_CACHE_SIZE_DEADLINE_MS=$(( s0 - 1 )) bash "$TT/turbo-server.sh" sizes "$hf" 2>&1); el=$(( $(date +%s%3N) - s0 ))
check "sizes: a deadline already spent (tt-cache run's whole-step deadline) => no HEAD, defaults (${el} ms)" bash -c 'test "$2" -le 500 && grep -q "deadline reached after 0" <<<"$1"' _ "$out" "$el"
TT_CACHE_JOB_DIR=$TT_CACHE_JOB_DIR bash -c '. "$1/lib.sh"; tt_breaker_trip test' _ "$TT" 2>/dev/null
out=$(bash "$TT/turbo-server.sh" sizes "$hf" 2>/dev/null)
check "sizes: breaker open => prints nothing (turbo is local-only anyway)" test -z "$out"
check "sizes: missing hash file => nothing, rc 0" bash -c 'out=$(bash "$1/turbo-server.sh" sizes /nonexistent 2>/dev/null); test $? = 0 -a -z "$out"' _ "$TT"
clearjob
}

# a BuildKit `type=local` cache layout (index -> manifest -> config + 2 layers), made without docker
mklayout() { python3 -I - "$1" "${2:-0}" <<'PYL'
import hashlib, json, os, sys
root, dup = sys.argv[1], int(sys.argv[2]); b = os.path.join(root, "blobs", "sha256"); os.makedirs(b, exist_ok=True)
def put(data, mt):
    h = hashlib.sha256(data).hexdigest(); open(os.path.join(b, h), "wb").write(data)
    return {"mediaType": mt, "digest": "sha256:" + h, "size": len(data)}
layers = [put(os.urandom(n), "application/vnd.oci.image.layer.v1.tar+gzip") for n in (300000, 2000)]
cfg = put(b'{"layers":[]}', "application/vnd.buildkit.cacheconfig.v0")
man = put(json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json", "config": cfg, "layers": layers[:1] * dup + layers}).encode(),
          "application/vnd.oci.image.manifest.v1+json")
json.dump({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": [man]}, open(os.path.join(root, "index.json"), "w"))
open(os.path.join(root, "oci-layout"), "w").write('{"imageLayoutVersion":"1.0.0"}')
PYL
}
bk() { env "$CRED=$SAS" bash "$TT/buildkit.sh" "$@" 2>&1; }

run_buildkit() {
echo "== buildkit (BuildKit type=local layout <-> buildkit/ prefix)"
export TT_CACHE_WRITE=1 TT_CACHE_BUILDKIT_DISK_RESERVE=0; unset TT_CACHE_STORE_DIR; newjob 50; ctl reset=1; : > "$MOCK_LOG"   # reserve 0: independent of this machine's free disk (the reserve case sets its own)
L=$T/bk-src; rm -rf "$L"; mklayout "$L"; nblobs=$(ls "$L/blobs/sha256" | wc -l)
SAS=$RW; out=$(env -u TF_BUILD "$CRED=$RW" TT_CACHE_WRITE=1 bash "$TT/buildkit.sh" save img-a "$L" 2>&1)
check "save outside trusted CI (developer shell, RW SAS + flag): refused" grep -q 'not a writer' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
SAS=$RO; out=$(bk save img-a "$L"); check "save with a read-only SAS: refused" grep -q 'not a writer' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
SAS=$RW; : > "$MOCK_LOG"; out=$(bk save img-a "$L"); check "trusted save: every blob uploaded" grep -q "saved: $nblobs/$nblobs blobs" <<<"$out"
check "  index PUT last (a reader never sees an index before its blobs)" bash -c 'grep "^PUT" "$1" | tail -1 | grep -q "/cache/buildkit/index/img-a.json "' _ "$MOCK_LOG"
check "  blobs content-addressed under buildkit/blobs/sha256/" test "$(grep -c '^PUT /cache/buildkit/blobs/sha256/[0-9a-f]\{64\} ' "$MOCK_LOG")" = "$nblobs"
: > "$MOCK_LOG"; out=$(bk save img-b "$L"); check "second image with the same layers: only its index uploaded (dedup)" grep -q "saved: 0/$nblobs blobs" <<<"$out"
check "  exactly one PUT" test "$(puts)" = 1
SAS=$RO; R=$T/bk-r1; rm -rf "$R"; : > "$MOCK_LOG"; out=$(bk restore img-a "$R")
check "restore (RO SAS): hit" grep -q "hit: $nblobs blobs" <<<"$out"
check "  restored layout identical" test "$(tree_sum "$R")" = "$(tree_sum "$L")"
check "  only reads (no PUT)" test "$(puts)" = 0
R=$T/bk-r2; rm -rf "$R"; out=$(bk restore nothing-here "$R"); check "restore of an unknown name: miss, no index.json" bash -c 'grep -q "no index (miss)" <<<"$1" && test ! -e "$2/index.json"' _ "$out" "$R"
out=$(bk restore img-a "$T/bk-r1"); check "restore into a non-empty dir: skipped" grep -q 'is not empty' <<<"$out"
# a corrupted blob in the store (same name, other bytes): verification fails, the layout gets no index (BuildKit then skips it)
victim=$(cd "$L/blobs/sha256" && ls -S | head -1)
printf 'tampered' > "$T/tampered"; plant "buildkit/blobs/sha256/$victim" "$T/tampered"
R=$T/bk-r3; rm -rf "$R"; out=$(bk restore img-a "$R")
check "tampered blob: verification fails, no index.json, rc 0" bash -c 'grep -q "failed verification" <<<"$1" && test ! -e "$2/index.json"' _ "$out" "$R"
check "  the SAS never printed" bash -c '! grep -q "dummy" <<<"$1"' _ "$out"
# slow storage: the budget stops the restore, the layout gets no index, the build never waits longer than the budget
if [ "$BACKEND" = s3 ]; then ctl busy=2; SAS=$RW; L4=$T/bk-src4; mklayout "$L4"; out=$(bk save img-f "$L4"); check "S3 429 (R2: another job is writing the layer): retried, saved" grep -q "saved: " <<<"$out"; ctl busy=0; fi
SAS=$RW; bk save img-a "$L" >/dev/null; : # (re-upload is dedup'd: the tampered blob stays; use a fresh name for the slow case)
ctl reset=1; bk save img-c "$L" >/dev/null; ctl slow=3; SAS=$RO; R=$T/bk-r4; rm -rf "$R"; s0=$(date +%s)
out=$(TT_CACHE_BUILDKIT_RESTORE_BUDGET=2 bk restore img-c "$R"); el=$(( $(date +%s) - s0 )); ctl slow=0
check "slow storage: budget (2 s) respected (${el} s <= 5), no index.json" bash -c 'test "$2" -le 5 && test ! -e "$3/index.json"' _ "$out" "$el" "$R"
R=$T/bk-r5; rm -rf "$R"; out=$(TT_CACHE_BUILDKIT_DISK_RESERVE=$((1 << 62)) bk restore img-c "$R")
check "restore that would eat the build's disk reserve: no cache, no index.json" bash -c 'grep -q "not enough disk" <<<"$1" && test ! -e "$2/index.json"' _ "$out" "$R"
# an index whose blob is missing locally is never saved
newjob 51; L2=$T/bk-src2; rm -rf "$L2"; mklayout "$L2"; rm -f "$L2/blobs/sha256/$(cd "$L2/blobs/sha256" && ls -S | head -1)"
SAS=$RW; : > "$MOCK_LOG"; out=$(bk save img-d "$L2"); check "local blob missing: index not saved" bash -c 'grep -q "index not saved" <<<"$1" && ! grep -q "index/img-d" "$2"' _ "$out" "$MOCK_LOG"
# a manifest naming the same layer several times: one download per digest (two workers on one temp file crashed), bytes counted once
newjob 52; L3=$T/bk-src3; rm -rf "$L3"; mklayout "$L3" 6; SAS=$RW; bk save img-e "$L3" >/dev/null
real=$(du -cb "$L3"/blobs/sha256/* | tail -1 | cut -f1); SAS=$RO; R=$T/bk-r6; rm -rf "$R"; : > "$MOCK_LOG"
out=$(TT_CACHE_BUILDKIT_MAX_BYTES=$real bk restore img-e "$R")
check "repeated layer digest: hit, each blob fetched once, counted once" bash -c 'grep -q "hit: $3 blobs" <<<"$1" && test -e "$2/index.json" && test -z "$(grep "^GET /cache/buildkit/blobs" "$4" | cut -d" " -f2 | cut -d"?" -f1 | sort | uniq -d)"' _ "$out" "$R" "$(ls "$L3/blobs/sha256" | wc -l)" "$MOCK_LOG"
# key: names are derived from the base image's layers + extra words + salt (docker-free: a stub `docker`)
mkdir -p "$T/bin"; cat > "$T/bin/docker" <<'D'
#!/bin/sh
case "$*" in *base-a*) echo '{"linux/amd64":{"rootfs":{"diff_ids":["sha256:aaaa"]}},"linux/arm64":{"rootfs":{"diff_ids":["sha256:ffff"]}}}' ;;
  *base-b*) echo '{"rootfs":{"diff_ids":["sha256:bbbb"]}}' ;; *) exit 1 ;; esac
D
chmod +x "$T/bin/docker"
k() { PATH=$T/bin:$PATH bash "$TT/buildkit.sh" key "$@" 2>/dev/null; }
check "key: <image>-<16 hex>" bash -c '[[ "$1" =~ ^kinoite-[0-9a-f]{16}$ ]]' _ "$(k kinoite base-a stable)"
check "key: same base layers + words => same name" test "$(k kinoite base-a stable)" = "$(k kinoite base-a stable)"
check "key: other base layers => other name" test "$(k kinoite base-a stable)" != "$(k kinoite base-b stable)"
check "key: BUILD_DATE word => other name" test "$(k kinoite base-a stable)" != "$(k kinoite base-a 2026-12-07)"
check "key: TT_CACHE_SALT => other name" test "$(k kinoite base-a stable)" != "$(TT_CACHE_SALT=x k kinoite base-a stable)"
check "key: uninspectable base => nothing (caller skips the cache)" test -z "$(k kinoite base-zzz stable)"
check "key: bad image name => nothing" test -z "$(k 'a/b' base-a stable)"
clearjob; unset TT_CACHE_BUILDKIT_DISK_RESERVE
}

run_dotnet() {
echo "== dotnet compile cache"
if ! command -v mise >/dev/null 2>&1; then echo "  skip (no mise)"; return; fi
local v p out n=0 parts='' remote='' all="base native native-reuse roots-kinds roots-native-1 roots-native-2 roots-native-3 roots-native-4 roots-line-1 roots-line-2 roots-line-3 roots-line-4 xml-include-source xml-include-other xml-include-encoding embed-encoding roots-dev roots-coverage dev-reuse-server-1 dev-reuse-server-2 dev-reuse-worker-1 dev-reuse-worker-2 dev-edits dev-branches dev-controls dev-tracked-1 dev-tracked-2 dev-tracked-3 dev-tracked-4 dev-tracked-5 dev-tracked-6 dev-tracked-7 dev-tracked-8 dev-tracked-9 dev-tracked-10 dev-tracked-11 late inherited custom-core custom-tool custom-task-1 custom-task-2 custom-task-3"
# TT_CACHE_E2E_DOTNET_PART=<i>/<n>: every n-th part from the i-th on, to spread the scope over n machines; the remote part is in the first
local part=${TT_CACHE_E2E_DOTNET_PART:-1/1}
[[ $part =~ ^([1-9][0-9]*)/([1-9][0-9]*)$ ]] && [ "${BASH_REMATCH[1]}" -le "${BASH_REMATCH[2]}" ] || { bad "TT_CACHE_E2E_DOTNET_PART=$part: not <i>/<n>"; return; }
# everything but `remote` never touches storage: it runs once, with the azure run
[ "$BACKEND" = azure ] || all=
for p in $all; do [ $((n++ % ${part#*/} + 1)) != "${part%/*}" ] || parts+=" $p"; done
[ "${part%/*}" != 1 ] || remote=remote
for v in ${TT_CACHE_E2E_DOTNET:-10}; do
  # independent parts, each with its own checkout and cache, side by side; the remote part (it measures timeouts) runs alone after them
  for p in $parts; do
    while [ "$(jobs -pr | wc -l)" -gt "${TT_CACHE_E2E_JOBS:-6}" ]; do sleep 0.5; done      # (the mock server is one of the jobs)
    env -u TF_BUILD -u TT_CACHE_WRITE python3 -B "$HERE/dncache_e2e.py" --work "$T/dotnet$v-$p" --sdk "$v" --only $p > "$T/dn$v-$p.log" 2>&1 &
    PARTS_PIDS+=($!)
  done
  [ ${#PARTS_PIDS[@]} = 0 ] || wait "${PARTS_PIDS[@]}"; PARTS_PIDS=()
  ctl reset=1; newjob dn$v
  # S3: a read-only session key, as a developer's SSO login gives (the task signs with its token)
  [ "$BACKEND" = azure ] || { ROF=$T/ro-session.cred; printf 'AWS_ACCESS_KEY_ID=AKIAST\nAWS_SECRET_ACCESS_KEY=dummyst+/secret\nAWS_SESSION_TOKEN=dummy/token+st==\nTT_S3_ACCESS=ro\n' > "$ROF"; }
  [ -z "$remote" ] || env -u TF_BUILD -u TT_CACHE_WRITE python3 -B "$HERE/dncache_e2e.py" --work "$T/dotnet$v-remote" --sdk "$v" --only remote --backend "$BACKEND" \
    --endpoint "http://127.0.0.1:$PORT" --ro "$ROF" --rw "$RWF" > "$T/dn$v-remote.log" 2>&1
  for p in $parts $remote; do
    out=$(cat "$T/dn$v-$p.log")
    echo "$out" | grep -E '^ *(ok|FAIL)|^==' | sed 's/^/  /'
    PASS=$((PASS + $(grep -c '^  ok' <<<"$out"))); FAILS=$((FAILS + $(grep -c '^  FAIL' <<<"$out")))
    grep -q 'e2e: PASS' <<<"$out" || { bad "dotnet $v $p: did not finish or failed"; echo "$out" | tail -20; }
  done
done
}

case $SCOPE in
  store) run_store ;; nuget) run_nuget ;; buildkit) run_buildkit ;; timeouts) run_timeouts ;; sidecar) run_sidecar ;; reader) run_reader ;; sccache) run_sccache ;; infra) run_infra ;; dotnet) run_dotnet ;;
  all) run_store; run_nuget; run_buildkit; run_timeouts; run_reader; run_sccache; run_infra; run_dotnet; run_sidecar ;;
esac
echo "== $PASS passed, $FAILS failed"; [ "$FAILS" = 0 ]
