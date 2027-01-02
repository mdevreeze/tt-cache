#!/usr/bin/env bash
# Local e2e for tt-cache against a mock Azure Blob and S3 server (no real storage, dummy credentials).
#   TT_CACHE_E2E_BACKEND=azure (default) | s3 | r2 (s3 with the limits of Cloudflare R2, see mock_s3.py): the storage the scopes run on (infra always tests both providers' scripts)
#   tt-cache/test/e2e.sh [store|nuget|buildkit|timeouts|service|sccache|mise|run|monorepo|infra|dotnet|all]      (all but infra and dotnet need crates/ built;
#   dotnet needs mise with dotnet@10 - TT_CACHE_E2E_DOTNET="9 10 11" for more SDKs - and Microsoft.CodeAnalysis.CSharp 4.0.0 from NuGet)
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd); TT=$(cd "$HERE/.." && pwd); REPO=$(cd "$TT/.." && pwd)
SCOPE=${1:-all}
SERVICE=$REPO/crates/target/release/tt-cache
ON_MAC=; SO=so; tmp=${TMPDIR:-/tmp}
# macOS: a short folder, because a socket path has 104 bytes at most, and that of the system is long. Its real name, because /tmp is a link
if [ "$(uname -s)" = Darwin ]; then ON_MAC=1 SO=dylib tmp=/private/tmp; export TMPDIR=$tmp; command -v sha256sum >/dev/null || sha256sum() { shasum -a 256 "$@"; }; fi
T=$(mktemp -d "$tmp/tt-e2e.XXXXXX"); PORT=${TT_CACHE_E2E_PORT:-}
# below 32768: from there on the kernel gives ports to outgoing connections, and the mock could find its port taken
while [ -z "$PORT" ]; do PORT=$((20000 + RANDOM % 12000)); (: < "/dev/tcp/127.0.0.1/$PORT") 2>/dev/null && PORT=; done
BACKEND=${TT_CACHE_E2E_BACKEND:-azure}; if [ "$BACKEND" = r2 ]; then BACKEND=s3; export MOCK_R2=1; fi
MOCK_LOG=$T/mock.log; : > "$MOCK_LOG"
python3 "$HERE/mock-blob.py" "$PORT" "$MOCK_LOG" & MOCK=$!
trap 'kill $MOCK ${PARTS_PIDS[@]:-} 2>/dev/null; rm -rf "${T:?}"' EXIT
mock_is_up() { for _ in $(seq 300); do (: < "/dev/tcp/127.0.0.1/$PORT") 2>/dev/null && return; sleep 0.1; done; echo "the mock storage did not start" >&2; exit 1; }
mock_is_up
RW='sv=2023-11-03&sp=racwl&se=2999-01-01T00%3A00%3A00Z&sig=dummyrw'
READ='sv=2023-11-03&sp=rl&se=2999-01-01T00%3A00%3A00Z&sig=dummyro'
if [ "$BACKEND" = s3 ]; then RW=dummyrw+/secret READ=dummyro+/secret; fi
RO=       # a reader has no write key: the read-only one, which every scenario has, counts
# only the suite's own dummy keys and no settings file, ever: ~/.config/turboturbo/storage is the real one of whoever runs this
for v in "${!TT_CACHE_STORAGE_@}" "${!AWS_@}"; do unset "$v"; done
export TT_CACHE_STORAGE_FILE=$T/no-file TT_CACHE_STORAGE_PROVIDER=$BACKEND TT_CACHE_STORAGE_URL=http://127.0.0.1:$PORT/cache
if [ "$BACKEND" = s3 ]; then export TT_CACHE_STORAGE_KEY_ID=AKIARW TT_CACHE_STORAGE_KEY_TOKEN=dummy/token+rw== TT_CACHE_STORAGE_KEY_EXPIRES=2999-01-01T00:00:00+00:00 TT_CACHE_STORAGE_READ_KEY_ID=AKIARO; fi
[ "${MOCK_R2:-}" != 1 ] || export TT_CACHE_STORAGE_REGION=auto
KEY=TT_CACHE_STORAGE_KEY_SECRET READ_KEY=TT_CACHE_STORAGE_READ_KEY_SECRET
export "$READ_KEY=$READ" TT_CACHE_PROBE_TIME=2 TT_CACHE_BREAKER_TTL=600
# put a blob into the mock behind tt-cache's back, always over its Azure door: both backends share one store
plant() { curl -s -o /dev/null -X PUT -H 'x-ms-blob-type: BlockBlob' "${@:3}" --data-binary "@$2" "http://127.0.0.1:$PORT/cache/$1?sp=w&sig=x"; }
at() { ( export TT_CACHE_STORAGE_URL="$1/cache"; "${@:2}" ); }     # run a test helper against another endpoint
export TT_CACHE_STORE_PNPM=on TT_CACHE_TIMINGS_DIR=$T/timings
# writes are a trusted-CI privilege (tt-cache-storage/src/writer.rs): the writer scenarios below run as an Azure Pipelines job
export TF_BUILD=True; unset SYSTEM_PULLREQUEST_ISFORK SYSTEM_PULLREQUEST_PULLREQUESTID BUILD_REASON GITHUB_ACTIONS GITHUB_EVENT_NAME GITHUB_EVENT_PATH
FAILS=0; PASS=0; PARTS_PIDS=()
ms() { perl -MTime::HiRes=time -e 'printf "%d", time * 1000'; }
edit() { sed "$1" "$2" > "$2.new" && mv "$2.new" "$2"; }       # `sed -i` has another syntax on macOS
ok() { PASS=$((PASS+1)); echo "  ok   $*"; }
bad() { FAILS=$((FAILS+1)); echo "  FAIL $*"; }
check() { local d=$1; shift; if "$@"; then ok "$d"; else bad "$d"; fi; }
ctl() { curl -s "http://127.0.0.1:$PORT/__ctl?$1" >/dev/null; }
puts() { grep -c '^PUT' "$MOCK_LOG"; }
newjob() { export TT_CACHE_JOB_DIR=$T/job$1; rm -rf "${TT_CACHE_JOB_DIR:?}"; mkdir -p -m 700 "$TT_CACHE_JOB_DIR"; }
sdir() { head -1 "$TT_CACHE_JOB_DIR"/store-pnpm-*.marker; }   # store dir this job created (marker line 1)
clearjob() { rm -f "${TT_CACHE_JOB_DIR:?}"/*; }
store() { env "$KEY=$SAS" "$SERVICE" store "$@" 2>&1; }   # $SAS chosen per test
evx() { eval "$(grep '^export ' <<<"$1")"; }   # export what a restore printed, as a caller (bin/tt-cache) does before it saves
LOCK=$REPO/fixtures/mock-monorepo/pnpm-lock.yaml
mkstore() { mkdir -p "${1:?}"; find "$1" -mindepth 1 -delete; mkdir -p "$1/files/ab" "$1/index"; head -c "${2:-30000}" /dev/urandom > "$1/files/ab/blob1"; echo '{"k":1}' > "$1/index/i.json"; ln -s ../files/ab/blob1 "$1/index/rel-link"; }
tree_sum() { (cd "$1" && find . -type f -o -type l | LC_ALL=C sort | xargs -r sha256sum 2>/dev/null | sha256sum | cut -c1-16); }
stat_has() { curl -s "http://127.0.0.1:$PORT/__stat" | grep -q "$1"; }

run_store() {
echo "== store"
[ -x "$SERVICE" ] || { bad "store: build it first (cargo build --release --locked --manifest-path crates/Cargo.toml)"; return; }
unset TT_CACHE_STORE_DIR; export TT_CACHE_PAR_THRESHOLD=100000 TT_CACHE_WRITE=1
# 1. miss on empty dir -> marker, then save (block path, 3 blocks) -> hit elsewhere (ranged)
newjob 1; SAS=$RW; ctl reset=1; : > "$MOCK_LOG"
unset npm_config_store_dir pnpm_config_store_dir; out=$(store restore pnpm "$LOCK"); check "restore on empty store = MISS" grep -q MISS <<<"$out"; evx "$out"
check "  pnpm itself uses that store ($(pnpm --version))" test "$(pnpm store path)" = "$(sdir)"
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
SAS=$RW; : > "$MOCK_LOG"; out=$(env -u TF_BUILD TT_CACHE_WRITE=1 "$KEY=$RW" "$SERVICE" store save pnpm "$LOCK" 2>&1); check "RW + flag outside CI (developer shell): save skipped" grep -q 'trusted CI' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
out=$(TF_BUILD=True SYSTEM_PULLREQUEST_ISFORK=True TT_CACHE_WRITE=1 env "$KEY=$RW" "$SERVICE" store save pnpm "$LOCK" 2>&1); check "RW + flag on a fork PR: save skipped" grep -q 'trusted CI' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
SAS=$RW; : > "$MOCK_LOG"; out=$(TT_CACHE_WRITE=0 store save pnpm "$LOCK"); check "RW + no flag: save skipped" grep -q 'TT_CACHE_WRITE' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
# 4. non-empty store: restore skipped, untouched, save refused (no marker)
before=$(tree_sum "$TT_CACHE_STORE_DIR"); newjob 3; : > "$MOCK_LOG"
out=$(store restore pnpm "$LOCK"); check "non-empty store: restore skipped" grep -q 'already populated' <<<"$out"
check "  store untouched, no request to storage" test "$(tree_sum "$TT_CACHE_STORE_DIR")" = "$before" -a "$(grep -c 'pnpm' "$MOCK_LOG")" = 0
ctl reset=1; out=$(npm_config_store_dir=$(dirname "$TT_CACHE_STORE_DIR") store save pnpm "$LOCK"); check "save without marker refused" grep -q 'save refused: this job did not create' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
out=$(env -u npm_config_store_dir "$KEY=$SAS" "$SERVICE" store save pnpm "$LOCK" 2>&1); check "save without the caller's store env refused" grep -q 'npm_config_store_dir is not set' <<<"$out"; check "  no PUT sent" test "$(puts)" = 0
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
  out=$(store save pnpm "$LOCK"); check "S3 commit: 200 with an error body is a failure" grep -q 'upload failed: storage answered 500' <<<"$out"
  check "  nothing committed, the upload aborted" bash -c '! curl -s "$1/__stat" | grep -q pnpm && [ "$(curl -s "$1/__uploads")" = "[]" ]' _ "http://127.0.0.1:$PORT"
  ctl late_error=0; rm -f "$TT_CACHE_JOB_DIR/remote-down"; ctl busy=1; out=$(store save pnpm "$LOCK"); check "S3 upload: 429 (R2: the key is being written) fails the save, no breaker" bash -c 'grep -q "too frequent" <<<"$1" && ! grep -q "circuit breaker" <<<"$1"' _ "$out"
  ctl busy=0; clearjob
fi
# 9. bogus host + breaker
newjob 12; export TT_CACHE_STORE_DIR=$T/store9; rm -rf "${TT_CACHE_STORE_DIR:?}"; SAS=$RO
s=$(ms); out=$(at http://127.0.0.1:9 store restore pnpm "$LOCK"); e1=$(( $(ms) - s ))
s=$(ms); out2=$(at http://127.0.0.1:9 store restore pnpm "$LOCK"); e2=$(( $(ms) - s ))
check "bogus host: first ${e1}ms, breaker opened" grep -q 'circuit breaker OPEN' <<<"$out"; check "  second call ${e2}ms (breaker, <500ms)" test "$e2" -lt 500
newjob 13; s=$(ms); out=$(TT_CACHE_CONNECT_TIMEOUT=2 TT_CACHE_PROBE_TIME=3 at http://192.0.2.1 store restore pnpm "$LOCK"); e3=$(( $(ms) - s ))
check "blackholed host: gives up in ${e3}ms" test "$e3" -le 4500
# 9b. all stores of a repository: one budget for everything, each its own log; 0 = no restores
newjob 16; unset TT_CACHE_STORE_DIR; ctl reset=1; local R=$T/all; mkdir -p "$R/logs"; git init -q "$R" 2>/dev/null; echo x > "$R/a.lock"; echo '{"locks":{"pnpm":["a.lock"],"uv":["a.lock"],"nuget":[]}}' > "$R/m.json"
all() { env "$KEY=$SAS" TT_CACHE_STORE_UV=on TT_CACHE_STORE_NUGET=on "$SERVICE" store "$1" "$R" "$R/m.json" "$R/logs" 2>&1; }
SAS=$RW; out=$(all restore-all); evx "$out"; check "restore-all: one export per planned store" test "$(grep -c '^export ' <<<"$out")" = 3
check "  each store has its log" bash -c 'grep -q "pnpm: MISS" "$1/store-pnpm.log" && grep -q "uv: MISS" "$1/store-uv.log" && ! [ -e "$1/store-nuget.log" ]' _ "$R/logs"
mkstore "$(sdir)" 20000000; mkdir -p "$UV_CACHE_DIR/archive-v0"; head -c 20000000 /dev/urandom > "$UV_CACHE_DIR/archive-v0/x"; all save-all >/dev/null
check "save-all: both saved" bash -c 'grep -q SAVED "$1/store-pnpm.log" && grep -q SAVED "$1/store-uv.log"' _ "$R/logs"
newjob 17; out=$(TT_CACHE_STORE_RESTORE_BUDGET=0 all restore-all); check "budget 0: no restores, not no limit" test -z "$out" -a -z "$(ls -A "$TT_CACHE_JOB_DIR")"
ctl slow=6; s=$(ms); TT_CACHE_STORE_RESTORE_BUDGET=2 all restore-all >/dev/null; e=$(( $(ms) - s )); ctl slow=0
check "two slow stores cost one 2 s budget (${e}ms)" test "$e" -le 4500; check "  and leave no part of a store" bash -c '! find "$1" -name ".tt-stage*" -o -type f -path "*/store-*" | grep -v marker | grep -q .' _ "$TT_CACHE_JOB_DIR"
unset npm_config_store_dir pnpm_config_store_dir UV_CACHE_DIR
# 10. manifest framing
newjob 14; out=$(TT_CACHE_DEBUG=1 store restore pnpm "$LOCK"); check "manifest lines are 'kind' + base64 fields" grep -Eq '\] +lock [A-Za-z0-9+/=]+ [A-Za-z0-9+/=]+$' <<<"$out"
unset npm_config_store_dir pnpm_config_store_dir
}

run_nuget() {
echo "== nuget stable store path (SDK 10)"
[ -x "$SERVICE" ] || { bad "nuget: build it first (cargo build --release --locked --manifest-path crates/Cargo.toml)"; return; }
local sdk; sdk=$(mise where dotnet@10 2>/dev/null) && [ -x "$sdk/dotnet" ] || { bad "nuget: needs mise with dotnet@10"; return; }
local OLDPATH=$PATH; export PATH=$sdk:$PATH DOTNET_ROOT=$sdk DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1
case $(dotnet --version) in 10.*) ;; *) bad "nuget: dotnet is not SDK 10 ($(dotnet --version))"; export PATH=$OLDPATH; return ;; esac
unset TT_CACHE_STORE_DIR NUGET_PACKAGES; export TT_CACHE_STORE_NUGET=on TT_CACHE_WRITE=1 TT_CACHE_PAR_THRESHOLD=100000
local NL=("$REPO/fixtures/mock-monorepo/dotnet/App/packages.lock.json" "$REPO/fixtures/mock-monorepo/dotnet/Lib/packages.lock.json")
ns() { env "$KEY=$SAS" "$SERVICE" store "$1" nuget "${NL[@]}" 2>&1; }   # save: the caller's NUGET_PACKAGES picks the store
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
out=$(env -u TF_BUILD NUGET_PACKAGES="$p1" "$KEY=$RW" "$SERVICE" store save nuget "${NL[@]}" 2>&1); check "stable dir, developer shell: save skipped" grep -q 'trusted CI' <<<"$out"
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
out=$(env -u TF_BUILD NUGET_PACKAGES="$pB" "$KEY=$RW" TT_CACHE_WRITE=1 "$SERVICE" store save nuget "${NL[@]}" 2>&1); check "own store, developer shell: skipped" grep -q 'trusted CI' <<<"$out"
out=$(NUGET_PACKAGES=$pB SYSTEM_PULLREQUEST_ISFORK=True ns save); check "own store, fork PR: skipped" grep -q 'trusted CI' <<<"$out"
out=$(NUGET_PACKAGES=$pB env "$KEY=$RO" "$SERVICE" store save nuget "${NL[@]}" 2>&1); check "own store, read-only SAS: refused" grep -q 'read-only' <<<"$out"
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

run_service() {
echo "== cache service (Turborepo)"; export TT_CACHE_WRITE=0; ctl reset=1; newjob 60
local out tok url name code h miss s pid big
[ -x "$SERVICE" ] || { bad "service: build it first (cargo build --release --locked --manifest-path crates/Cargo.toml)"; return; }
h=$(printf 'c%.0s' {1..64}); miss=$(printf 'd%.0s' {1..64})
printf artifact-bytes > "$T/artifact"; plant "turbo/$h" "$T/artifact"
svc() { TT_CACHE_TURBO_NAME=$name TURBO_API=$url TURBO_TOKEN=$tok "$SERVICE" service "$@"; }
sstart() { out=$(env "$@" TT_CACHE_WATCHDOG_INTERVAL=1 "$SERVICE" service start 2>&1); name=$(sed -n 's/^export TT_CACHE_TURBO_NAME=//p' <<<"$out"); pid=${name##*-}
  tok=$(sed -n 's/^export TURBO_TOKEN=//p' <<<"$out"); url=$(sed -n 's/^export TURBO_API=//p' <<<"$out"); }
rq() { local a=$1; shift; curl -s -o "$T/body" -w '%{http_code}' -H "Authorization: Bearer $tok" "$@" "$url/v8/artifacts/$a?slug=turbo"; }
told() { if [ -n "$ON_MAC" ]; then ps -E -ww -o command= -p "$1"; else tr '\0' '\n' < "/proc/$1/cmdline"; tr '\0' '\n' < "/proc/$1/environ"; fi; }   # its command line and environment
sgone() { for _ in $(seq 50); do kill -0 "$1" 2>/dev/null || return 0; sleep 0.2; done; return 1; }
# reading
sstart "$KEY"="$RO"
check "a reader: read-only" grep -q '^export TURBO_CACHE=remote:r,local:rw' <<<"$out"
code=$(rq "$h"); check "  an artifact of CI arrives unchanged (http $code)" test "$code $(cat "$T/body")" = "200 artifact-bytes"
code=$(rq "$h" -I); check "  HEAD (http $code)" test "$code" = 200
code=$(rq "$miss"); check "  absent = 404 (http $code)" test "$code" = 404
code=$(rq ../index/x --path-as-is); check "  only artifact names are looked up (http $code)" test "$code" = 404
code=$(tok=wrong; rq "$h"); check "  a wrong token is refused (http $code)" test "$code" = 401
: > "$MOCK_LOG"; code=$(rq "$miss" -X PUT --data-binary x); check "  an upload is refused, nothing reaches the storage (http $code)" test "$code $(puts)" = "403 0"
check "  time limits follow the planned artifacts" grep -q '^export TURBO_REMOTE_CACHE_TIMEOUT=3$' <<<"$(echo "$h" > "$T/hashes"; svc sizes "$T/hashes" 2>/dev/null)"
svc stop >/dev/null; check "  stop ends it" sgone "$pid"
check "  and leaves no file behind" test -z "$(ls -A "$TT_CACHE_JOB_DIR")"
# who gets which credential
sstart "$KEY"="$RW"
check "RW+RO, not writing: read-only" grep -q 'TURBO_CACHE=remote:r,local:rw' <<<"$out"
: > "$MOCK_LOG"; rq "$h" >/dev/null; check "  with the read-only credential" bash -c 'grep -q "^GET.*sp=rl " "$1" && ! grep -q sp=racwl "$1"' _ "$MOCK_LOG"
check "  no credential in its command line or environment" bash -c '[ -n "$1" ] && ! grep -qE "sig=|dummy|AWS_" <<<"$1"' _ "$(told "$pid")"
svc stop >/dev/null
sstart "$KEY"="$RW" "$READ_KEY"=; check "RW credential only, not writing: no service" bash -c '! grep -q TURBO_API <<<"$1" && grep -q "no read-only key" <<<"$1"' _ "$out"
sstart -u TF_BUILD TT_CACHE_WRITE=1 "$KEY"="$RW"
check "RW+flag outside CI: read-only, and says why" bash -c 'grep -q "TURBO_CACHE=remote:r,local:rw" <<<"$1" && grep -q "trusted CI" <<<"$1"' _ "$out"; svc stop >/dev/null
sstart TT_CACHE_WRITE=1 SYSTEM_PULLREQUEST_ISFORK=True "$KEY"="$RW"; check "RW+flag on a fork pull request: read-only" grep -q 'TURBO_CACHE=remote:r,local:rw' <<<"$out"; svc stop >/dev/null
on_github=(-u TF_BUILD GITHUB_ACTIONS=true GITHUB_EVENT_NAME=push GITHUB_REF_TYPE=branch TT_CACHE_WRITE=protected "$KEY=$RW")
sstart "${on_github[@]}" GITHUB_REF_PROTECTED=false
check "only protected branches write, on another one: read-only, and says why" bash -c 'grep -q "TURBO_CACHE=remote:r,local:rw" <<<"$1" && grep -q "protected branch" <<<"$1"' _ "$out"
code=$(rq "$miss" -X PUT --data-binary hello); check "  an upload is refused (http $code)" test "$code" = 403; svc stop >/dev/null
sstart "${on_github[@]}" GITHUB_REF_PROTECTED=true; check "  on a protected one: a writer" grep -q 'TURBO_CACHE=remote:rw,local:rw' <<<"$out"; svc stop >/dev/null
# writing
sstart TT_CACHE_WRITE=1 "$KEY"="$RW"; check "trusted CI with RW: a writer" grep -q 'TURBO_CACHE=remote:rw,local:rw' <<<"$out"
code=$(rq "$miss" -X PUT --data-binary hello); check "  uploads (http $code)" test "$code" = 200; check "  blob landed in storage" stat_has "turbo/$miss"
code=$(rq "$miss"); check "  and reads back" test "$code $(cat "$T/body")" = "200 hello"
big=$(printf 'e%.0s' {1..64}); head -c 12000000 /dev/urandom > "$T/large"
code=$(rq "$big" -T "$T/large"); rq "$big" >/dev/null; check "  a 12 MB artifact too (http $code)" cmp -s "$T/body" "$T/large"
code=$(rq "$big" -T "$T/large" --limit-rate 1M -m 1); check "  an upload that is cut off stores nothing new" bash -c '[ "$(grep -c "^PUT.*$1" "$2")" = 1 ]' _ "$big" "$MOCK_LOG"
svc stop >/dev/null
sstart TT_CACHE_WRITE=1 TT_CACHE_REMOTE_BODY_LIMIT=4 "$KEY"="$RW"; code=$(rq "$h" -X PUT --data-binary hello); check "an artifact over the limit is refused (http $code)" test "$code" = 413; svc stop >/dev/null
# lifetime and outage
sleep 300 & s=$!; sstart "$KEY"="$RO" TT_CACHE_OWNER_PID=$s; kill $s; wait $s 2>/dev/null; check "the run that started it is gone: so is the service" sgone "$pid"
sstart "$KEY"="$RO" TT_CACHE_DEADLINE=$(( $(date +%s) + 2 )); sleep 4; check "it survives the start budget, breaker closed" bash -c 'kill -0 "$1" && test -z "$2"' _ "$pid" "$(svc env)"
kill $MOCK; for _ in $(seq 40); do [ -z "$(svc env)" ] || break; sleep 0.25; done
check "storage outage: env now exports TURBO_CACHE=local:rw" grep -q 'TURBO_CACHE=local:rw' <<<"$(svc env)"
s=$(ms); code=$(rq "$h"); s=$(( $(ms) - s )); check "  and lookups miss at once (http $code, $s ms)" test "$code" = 404 -a "$s" -lt 500
TT_CACHE_SIDECAR_LOG=$T/kept svc stop >/dev/null; check "  the kept log says so, without a credential" bash -c 'grep -q "storage is down" "$1" && ! grep -qE "sig=|dummy" "$1"' _ "$T/kept"
name='' ; sstart "$KEY"="$RO"; check "a later start in the job starts nothing" bash -c '! grep -q TURBO_API <<<"$1" && grep -q "earlier in this job" <<<"$1"' _ "$out"
clearjob; s=$(ms); sstart "$KEY"="$RO"; s=$(( $(ms) - s )); check "storage unreachable: no service, in $s ms" bash -c '! grep -q TURBO_API <<<"$1" && [ "$2" -lt 6000 ]' _ "$out" "$s"
python3 "$HERE/mock-blob.py" "$PORT" "$MOCK_LOG" & MOCK=$!; mock_is_up; clearjob
}

run_sccache() {
echo "== sccache"; local r s f show
[ -x "$SERVICE" ] || { bad "sccache: build it first (cargo build --release --locked --manifest-path crates/Cargo.toml)"; return; }
# a stub that notes what each call got; the server keeps its settings, as the real one does
mkdir -p "$T/bin"; cat > "$T/bin/sccache" <<'EOF'
#!/usr/bin/env bash
case $1 in
  --version) [ -z "${SC_HANG:-}" ] || exec sleep 30; echo "sccache ${SC_VERSION:-0.21.0}"; exit ;;
  --start-server) [ "${SC_FAIL:-}" != remote ] || [ -z "${SCCACHE_WEBDAV_ENDPOINT:-}" ] || exit 1; [ "${SC_FAIL:-}" != all ] || exit 1; env > "$SC_LOG.server" ;;
  --show-stats) if grep -qs '^SCCACHE_WEBDAV_ENDPOINT=' "$SC_LOG.server"; then echo "Cache location  webdav, name: , prefix: /"; else echo "Cache location  Local disk"; fi ;;
esac
echo "$* uds=${SCCACHE_SERVER_UDS:+set} port=${SCCACHE_SERVER_PORT:-none} remote=${SCCACHE_WEBDAV_RW_MODE:-none}" >> "$SC_LOG"
EOF
chmod +x "$T/bin/sccache"; export SC_LOG=$T/sc.log PATH="$T/bin:$PATH" TT_CACHE_TOOLS_DIR=$T/none TT_CACHE_HOME=$REPO; ctl reset=1; newjob 20
sc() { # <credential> <code> [VAR=value...]: runs the code between start and stop of the service and sccache
  local key=$1 code=$2; shift 2; : > "$SC_LOG"; rm -f "$SC_LOG.server"
  env "$@" "$KEY=$key" bash -c 'eval "$("$1" service start 2>/dev/null)"; eval "$("$1" sccache start)"; eval "$2"; "$1" sccache stop; "$1" service stop >/dev/null' _ "$SERVICE" "$code" 2>&1; }
show='echo "uds=$SCCACHE_SERVER_UDS wrapper=${RUSTC_WRAPPER:-none}"'
r=$(sc "$RO" "$show" SCCACHE_SERVER_PORT=1)
check "a server of its own on a private socket" grep -Eq 'uds=/.+/tt-sccache\..+/s wrapper=' <<<"$r"
check "  started once, read-only, nothing foreign stopped" test "$(grep -v show-stats "$SC_LOG")" = "--start-server uds=set port=none remote=READ_ONLY"$'\n'"--stop-server uds=set port=none remote=none"
check "  its folder is gone after stop" bash -c '! [ -e "$(dirname "$1")" ]' _ "$(sed -n 's/.*uds=\([^ ]*\).*/\1/p' <<<"$r")"
r=$(sc "$RW" 'env' TT_CACHE_WRITE=1 SCCACHE_BUCKET=mine SCCACHE_DIR="$T/disk")
check "trusted CI with a RW key writes" grep -q '^SCCACHE_WEBDAV_RW_MODE=READ_WRITE' "$SC_LOG.server"
check "  the token is in the server only" bash -c 'token=$(sed -n "s/^SCCACHE_WEBDAV_TOKEN=//p" "$2"); [ -n "$token" ] && ! grep -q "$token" <<<"$1"' _ "$r" "$SC_LOG.server"
check "  the server has no storage key and no storage of the user" bash -c '! grep -qE "^TT_CACHE_STORAGE_|^SCCACHE_BUCKET|dummy" "$1" && grep -q "^SCCACHE_DIR=" "$1"' _ "$SC_LOG.server"
sc "$RW" : -u TF_BUILD TT_CACHE_WRITE=1 >/dev/null; check "a developer shell with a RW key + flag reads only" grep -q '^SCCACHE_WEBDAV_RW_MODE=READ_ONLY' "$SC_LOG.server"
r=$(sc "$RO" "$show" SC_FAIL=remote); check "the server does not start with the shared cache => local disk" bash -c 'grep -q "local disk cache only" <<<"$1" && grep -q "uds=/" <<<"$1" && ! grep -q WEBDAV "$2"' _ "$r" "$SC_LOG.server"
for f in SC_FAIL=all SC_VERSION=0.20.0 TT_CACHE_DEADLINE=1; do r=$(sc "$RO" "$show" "$f" RUSTC_WRAPPER=sccache); check "$f: a build without sccache" bash -c 'grep -q "not using sccache" <<<"$1" && grep -q "wrapper=none" <<<"$1"' _ "$r"; done
s=$(date +%s); r=$(sc "$RO" "$show" SC_HANG=1 RUSTC_WRAPPER=sccache TT_CACHE_DEADLINE=$((s + 2))); s=$(( $(date +%s) - s )); check "an sccache that hangs costs the budget only ($s s)" test "$s" -lt 6 -a "${r##*=}" = none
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
wrap() { env TT_CACHE_SCCACHE_BIN="$T/real-sccache" TT_CACHE_CHECKOUT="$c" CARGO_HOME="$h" CARGO_MANIFEST_DIR="$T/crate" ${WENV[@]+"${WENV[@]}"} "$TT/sccache-wrap/sccache" "$@"; }
crate() { wrap rustc --crate-name a --crate-type lib --out-dir "$d" -L "dependency=$d" "$@"; }
macro() { local n=$1; shift; WENV+=(MAKE_SO="$d/lib$n-$H.$SO"); wrap rustc --crate-name "$n" --crate-type proc-macro --out-dir "$d" -L "dependency=$d" -C "extra-filename=-$H" $both "$@" >/dev/null; WENV=(); }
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
r=$(crate $both --extern "m=$d/libm-$H.$SO"); check "wrapper: a macro that cannot see where it runs" grep -qF "[$c:$h]" <<<"$r"
echo changed >> "$d/libm-$H.$SO"; r=$(crate $both --extern "m=$d/libm-$H.$SO"); check "  its library changed since the verdict: not trusted" grep -qF '[]' <<<"$r"
rm -rf "$d"; mkdir -p "$d"; echo 'fn m() { std::env::var("PWD"); }' > "$T/crate/src/lib.rs"; macro m
r=$(crate $both --extern "m=$d/libm-$H.$SO"); check "wrapper: a macro that reads the environment: this folder only" grep -qF '[]' <<<"$r"
r=$(crate $both); check "  a crate that does not use it still shares" grep -qF "[$c:$h]" <<<"$r"
echo "meta -$H" > "$d/libdep-1.rmeta"; r=$(crate $both --extern "dep=$d/libdep-1.rmeta"); check "  a crate that gets it through a dependency does not" grep -qF '[]' <<<"$r"
run_sccache_real
}

# the pinned sccache itself against the mock: a trusted CI run fills the cache, a reader with an empty local cache gets a hit
run_sccache_real() {
command -v rustc >/dev/null 2>&1 || { echo "  skip real sccache (no rustc)"; return; }
local tools; tools=$(TT_CACHE_TOOLS_DIR=$T/tools bash "$TT/install-sccache.sh" 2>/dev/null) || { echo "  skip real sccache (no download)"; return; }
ctl reset=1; newjob 21; mkdir -p "$T/crate"; echo 'pub fn f() -> u32 { 42 }' > "$T/crate/lib.rs"
sc_run() { # <credential> [VAR=value...]: compile once with a fresh server and an empty local disk cache -> its stats
  rm -rf "$T/crate/out" "$T/scdisk"; mkdir -p "$T/crate/out"
  sc "$1" 'cd "$CRATE" || exit 1; sccache rustc --crate-name c --crate-type lib --emit=metadata,link,dep-info --out-dir out lib.rs || echo COMPILE-FAILED
    sccache --show-stats' "${@:2}" CRATE="$T/crate" TT_CACHE_TOOLS_DIR="$tools" SCCACHE_DIR="$T/scdisk"; }
out=$(sc_run "$RW" TT_CACHE_WRITE=1); check "real sccache: trusted CI compiles and uploads" bash -c 'grep -Eq "^Cache misses  *1( |$)" <<<"$1" && curl -s "$2/__stat" | grep -q "sccache/[0-9a-f]/"' _ "$out" "http://127.0.0.1:$PORT"
out=$(sc_run "$RO"); check "  a reader with an empty disk cache hits it" bash -c 'grep -Eq "^Cache hits  *1( |$)" <<<"$1" && ! grep -q COMPILE-FAILED <<<"$1"' _ "$out"
echo 'pub fn f() -> u32 { 43 }' > "$T/crate/lib.rs"; : > "$MOCK_LOG"
out=$(sc_run "$RO"); check "  a reader's miss compiles and uploads nothing" bash -c 'grep -Eq "^Cache misses  *1( |$)" <<<"$1" && ! grep -q "^PUT" "$2"' _ "$out" "$MOCK_LOG"
}

run_infra() {
echo "== infra scripts"
unset "${!TT_CACHE_STORAGE_@}"; export TT_CACHE_STORAGE_FILE=$T/no-file       # each script gets its own below
local -x TT_CACHE_SUBSCRIPTION=test-subscription TT_CACHE_ACCOUNT=teststorage TT_CACHE_RESOURCE_GROUP=test-group
local -x TT_CACHE_KV=test-vault TT_CACHE_SUBSCRIPTION_NAME="$TT_CACHE_SUBSCRIPTION"
check "a key without a storage URL leaves the cache local" \
  env TT_CACHE_STORAGE_KEY_SECRET='sp=rl&sig=test' bash -eu -c \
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
  tok=${tc%:*}; want=${tc##*:}; dd=$T/devdir.$RANDOM; o=$dd/storage
  PATH="$T/fake:$PATH" AZ_TOKEN=$tok TT_CACHE_STORAGE_URL=https://acc.blob.core.windows.net/cache TT_CACHE_STORAGE_FILE=$o bash "$REPO/tt-cache/login.sh" >/dev/null 2>&1; rc=$?
  if [ "$want" = OK ]; then check "login.sh accepts '${tok%%&sig*}'" bash -c 'test "$1" = 0 && grep -q "^TT_CACHE_STORAGE_READ_KEY_SECRET=[^?]" "$2" && grep -qx TT_CACHE_STORAGE_URL=https://acc.blob.core.windows.net/cache "$2" && [ "$(stat -c %a "$2")" = 600 ]' _ "$rc" "$o"
  else check "login.sh refuses '${tok%%&sig*}'" bash -c 'test "$1" != 0 && ! test -f "$2"' _ "$rc" "$o"; fi
  check "  no temp files left" test "$(ls -A "$dd" | grep -vc '^storage$')" = 0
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
aws_setup() { rm -f "$T"/fake/{lifecycle,bucket,blocked}; AWS_MODE=$1 PATH="$T/fake:$PATH" TT_CACHE_STORAGE_URL=https://s3.eu-west-1.amazonaws.com/cache bash "$REPO/infra/aws/setup.sh" >/dev/null 2>&1; }
aws_setup new; check "aws setup: new bucket in its region, public access blocked, one lifecycle rule" bash -c 'grep -q LocationConstraint=eu-west-1 "$1/bucket" && [ -e "$1/blocked" ] && jq -e ".Rules|length==1 and .[0].Expiration.Days==14" "$1/lifecycle" >/dev/null' _ "$T/fake"
aws_setup ok; check "aws setup: foreign lifecycle rules kept, ours replaced, bucket not recreated" bash -c 'jq -e "([.Rules[]|.ID]==[\"theirs\",\"tt-cache-expire\"]) and .Rules[1].Expiration.Days==14" "$1/lifecycle" >/dev/null && [ ! -e "$1/bucket" ]' _ "$T/fake"
for m in null denied; do aws_setup $m; rc=$?; check "aws setup: lifecycle read '$m' aborts (rc=$rc), rules not written" test "$rc" != 0 -a ! -e "$T/fake/lifecycle"; done
pol() { TT_CACHE_STORAGE_URL=https://s3.eu-west-1.amazonaws.com/cache bash "$REPO/infra/aws/setup.sh" policy "$1"; }
check "aws policies: the reader's has no write action, the writer's has" bash -c '! grep -q "Put\|Delete\|Abort" <<<"$1" && grep -q GetObject <<<"$1" && grep -q PutObject <<<"$2"' _ "$(pol reader)" "$(pol writer)"
s3login() { o=$T/s3dev.$RANDOM/storage; PATH="$T/fake:$PATH" TT_CACHE_STORAGE_URL=http://127.0.0.1:$PORT/cache TT_CACHE_STORAGE_FILE=$o bash "$REPO/tt-cache/login.sh" "$@" >/dev/null 2>&1; }
aws_login() { AWS_KEYS=$1 s3login --profile cache; }
local rokeys=$'AWS_ACCESS_KEY_ID=AKIARO\nAWS_SECRET_ACCESS_KEY=dummyro+/secret' rwkeys=$'AWS_ACCESS_KEY_ID=AKIARW\nAWS_SECRET_ACCESS_KEY=dummyrw+/secret\nAWS_SESSION_TOKEN=dummy/token+rw=='
aws_login "$rokeys"; rc=$?; check "S3 login: read-only keys accepted, stored as ro, mode 600" bash -c 'test "$1" = 0 && grep -qx TT_CACHE_STORAGE_READ_KEY_ID=AKIARO "$2" && [ "$(stat -c %a "$2")" = 600 ] && [ "$(ls -A "$(dirname "$2")")" = storage ]' _ "$rc" "$o"
aws_login "$rwkeys"; rc=$?; check "S3 login: keys that may write are refused, nothing stored or uploaded" bash -c 'test "$1" != 0 && [ -z "$(ls -A "$(dirname "$2")")" ] && ! curl -s "$3/__stat" | grep -q access-check' _ "$rc" "$o" "http://127.0.0.1:$PORT"
aws_login "${rokeys/dummyro/wrong}"; rc=$?; check "S3 login: keys the bucket rejects are refused" test "$rc" != 0 -a ! -e "$o"
key_login() { s3login --keys <<<"$1"$'\n'"$2"; }
key_login AKIARO dummyro+/secret; rc=$?; check "S3 login --keys: a typed read-only key is stored as ro, no aws CLI" bash -c 'test "$1" = 0 && grep -qx TT_CACHE_STORAGE_READ_KEY_ID=AKIARO "$2" && [ "$(stat -c %a "$2")" = 600 ]' _ "$rc" "$o"
o=$T/s3dev.address/storage; TT_CACHE_HOME=$REPO TT_CACHE_STORAGE_URL= TT_CACHE_STORAGE_FILE=$o "$SERVICE" login "http://127.0.0.1:$PORT/cache" --keys <<<$'AKIARO\ndummyro+/secret' >/dev/null 2>&1; rc=$?
check "tt-cache login <address>: stored with the key" bash -c 'test "$1" = 0 && grep -qx "TT_CACHE_STORAGE_URL=$3" "$2" && grep -qx TT_CACHE_STORAGE_READ_KEY_ID=AKIARO "$2"' _ "$rc" "$o" "http://127.0.0.1:$PORT/cache"
key_login "" ""; rc=$?; check "S3 login --keys: nothing typed, no file" test "$rc" != 0 -a ! -e "$o"
s3check() { # <secret of the write key> <id and secret of the read-only key>
  out=$(TT_CACHE_STORAGE_URL=http://127.0.0.1:$PORT/cache TT_CACHE_STORAGE_KEY_ID=AKIARW TT_CACHE_STORAGE_KEY_TOKEN=dummy/token+rw== TT_CACHE_STORAGE_KEY_SECRET=$1 \
    TT_CACHE_STORAGE_READ_KEY_ID=$2 TT_CACHE_STORAGE_READ_KEY_SECRET=$3 TT_CACHE_STORAGE_READ_KEY_TOKEN=${4:-} bash "$REPO/tt-cache/s3-check.sh" 2>&1); }
s3check dummyrw+/secret AKIARO dummyro+/secret; rc=$?; check "s3-check: a good bucket passes and keeps no test object" bash -c 'test "$1" = 0 && ! grep -q FAIL <<<"$2" && ! grep -q secret <<<"$2" && ! curl -s "$3/__stat" | grep -q access-check && [ "$(curl -s "$3/__uploads")" = "[]" ]' _ "$rc" "$out" "http://127.0.0.1:$PORT"
s3check dummyrw+/secret AKIARW dummyrw+/secret dummy/token+rw==; rc=$?; check "s3-check: a 'read-only' key that may write fails" bash -c 'test "$1" != 0 && grep -q "FAIL  read-only key: an upload is refused" <<<"$2"' _ "$rc" "$out"
s3check wrong+/secret AKIARO dummyro+/secret; rc=$?; check "s3-check: a wrong secret stops with the server's reason" bash -c 'test "$1" != 0 && grep -q SignatureDoesNotMatch <<<"$2"' _ "$rc" "$out"
aws_login ""; rc=$?; check "S3 login: no profile, no file" test "$rc" != 0 -a ! -e "$o"
}

run_timeouts() {
echo "== timeouts (Turborepo's time limits follow the planned artifacts)"
export TT_CACHE_WRITE=0; unset "$KEY" TT_CACHE_STORE_DIR   # a reader, whatever earlier scopes exported
local big small miss hf out el s0 v
[ -x "$SERVICE" ] || { bad "service: build it first (cargo build --release --locked --manifest-path crates/Cargo.toml)"; return; }
newjob 40; ctl reset=1; : > "$MOCK_LOG"
big=$(printf 'a%.0s' {1..64}); small=$(printf 'b%.0s' {1..64}); miss=$(printf 'c%.0s' {1..64})
head -c 9000000 /dev/zero > "$T/big"; plant "turbo/$big" "$T/big"; printf x > "$T/small"; plant "turbo/$small" "$T/small"
out=$(env "$KEY=$RO" TT_CACHE_TURBO_WATCHDOG=0 "$SERVICE" service start 2>/dev/null); evx "$out"
check "lookups => 3 s until the planned artifacts are known" test "$TURBO_REMOTE_CACHE_TIMEOUT" = 3
sizes() { "$SERVICE" service sizes "${1:-$hf}" 2>&1; }
hf=$T/hashes; printf '%s\n%s\n%s\nnot-a-hash;rm\n' "$small" "$miss" "$big" > "$hf"
out=$(TT_CACHE_REMOTE_MIN_BPS=1000000 sizes)
check "largest planned hit (9 MB @1 MB/s) => 3 + 9 s download" grep -q 'TURBO_REMOTE_CACHE_TIMEOUT=12$' <<<"$out"
check "  upload bounded by the 1 GiB hint, capped at 600" grep -q 'TURBO_REMOTE_CACHE_UPLOAD_TIMEOUT=600$' <<<"$out"
check "  3 planned, 2 hits" grep -q '3 planned, 2 remote hits' <<<"$out"
check "  nothing was downloaded for it" bash -c '! grep -q "^GET.*turbo/" "$1"' _ "$MOCK_LOG"
check "TT_CACHE_REMOTE_MAX_TIMEOUT caps" grep -q 'TURBO_REMOTE_CACHE_TIMEOUT=60$' <<<"$(TT_CACHE_REMOTE_MIN_BPS=1000 TT_CACHE_REMOTE_MAX_TIMEOUT=60 sizes)"
check "an explicit TT_CACHE_REMOTE_CACHE_TIMEOUT wins" grep -q 'TURBO_REMOTE_CACHE_TIMEOUT=77$' <<<"$(TT_CACHE_REMOTE_CACHE_TIMEOUT=77 sizes)"
printf '%s\n' "$small" "$miss" > "$hf"; check "only small hits and misses => 3 s" grep -q 'TURBO_REMOTE_CACHE_TIMEOUT=3$' <<<"$(sizes)"
ctl slow_head=4; for i in $(seq 1 33); do printf '%064x\n' "$i"; done > "$hf"; s0=$(ms)
out=$(TT_CACHE_SIZE_BUDGET=1 sizes); el=$(( $(ms) - s0 ))
check "33 stalled lookups, 1 s budget => one deadline (${el} ms <= 1800), defaults kept" bash -c 'test "$2" -le 1800 && ! grep -q "^export" <<<"$1" && grep -q "deadline reached" <<<"$1"' _ "$out" "$el"
ctl slow_head=0; check "no hash file => nothing, rc 0" bash -c 'out=$("$1" service sizes /nonexistent 2>/dev/null); test $? = 0 -a -z "$out"' _ "$SERVICE"
"$SERVICE" service stop >/dev/null; for v in API TOKEN TEAM CACHE REMOTE_CACHE_TIMEOUT REMOTE_CACHE_UPLOAD_TIMEOUT; do unset "TURBO_$v"; done; unset TT_CACHE_TURBO_NAME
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
bk() { env "$KEY=$SAS" "$SERVICE" layers "$@" 2>&1; }

run_buildkit() {
echo "== buildkit (BuildKit type=local layout <-> buildkit/ prefix)"
[ -x "$SERVICE" ] || { bad "buildkit: build it first (cargo build --release --locked --manifest-path crates/Cargo.toml)"; return; }
export TT_CACHE_WRITE=1 TT_CACHE_BUILDKIT_DISK_RESERVE=0; unset TT_CACHE_STORE_DIR; newjob 50; ctl reset=1; : > "$MOCK_LOG"   # reserve 0: independent of this machine's free disk (the reserve case sets its own)
L=$T/bk-src; rm -rf "$L"; mklayout "$L"; nblobs=$(ls "$L/blobs/sha256" | wc -l)
SAS=$RW; out=$(env -u TF_BUILD "$KEY=$RW" TT_CACHE_WRITE=1 "$SERVICE" layers save img-a "$L" 2>&1)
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
k() { PATH=$T/bin:$PATH "$SERVICE" layers key "$@" 2>/dev/null; }
check "key: <image>-<16 hex>" bash -c '[[ "$1" =~ ^kinoite-[0-9a-f]{16}$ ]]' _ "$(k kinoite base-a stable)"
check "key: same base layers + words => same name" test "$(k kinoite base-a stable)" = "$(k kinoite base-a stable)"
check "key: other base layers => other name" test "$(k kinoite base-a stable)" != "$(k kinoite base-b stable)"
check "key: BUILD_DATE word => other name" test "$(k kinoite base-a stable)" != "$(k kinoite base-a 2026-12-07)"
check "key: TT_CACHE_SALT => other name" test "$(k kinoite base-a stable)" != "$(TT_CACHE_SALT=x k kinoite base-a stable)"
check "key: uninspectable base => nothing (caller skips the cache)" test -z "$(k kinoite base-zzz stable)"
check "key: bad image name => nothing" test -z "$(k 'a/b' base-a stable)"
clearjob; unset TT_CACHE_BUILDKIT_DISK_RESERVE
}

run_mise() {
echo "== mise"
[ -x "$SERVICE" ] || { bad "mise: build it first (cargo build --release --locked --manifest-path crates/Cargo.toml)"; return; }
command -v mise >/dev/null || { echo "  skip mise is not installed"; return; }
local M=$T/mise web lib out v; mkdir -p "$M/repo" "$M/www" "$M/fake" "$M/lib"
# a download, which is mise's own work
mkdir -p "$M/pack/hello/bin"; printf '#!/bin/sh\necho hello 1.0.0\n' > "$M/pack/hello/bin/hello"; chmod +x "$M/pack/hello/bin/hello"
tar -czf "$M/www/hello.tar.gz" -C "$M/pack" hello
python3 "$HERE/serve.py" "$M/www" > "$M/web.log" 2>&1 & PARTS_PIDS+=($!)
for _ in $(seq 300); do web=$(grep -o 'port [0-9]*' "$M/web.log" | head -1 | cut -d' ' -f2); [ -z "$web" ] || break; sleep 0.1; done
# a stand-in for cargo: `plain` works anywhere, `tied` has its own path in it, `linked` needs a library of this computer, `secret` has a private file
lib=$M/lib/libttgone.$SO; echo 'int f(void){return 0;}' | cc -shared -x c -o "$lib" - ; echo 'int f(void);int main(void){return f();}' | cc -x c -o "$M/linked" - -L"$M/lib" -lttgone
cat > "$M/fake/cargo" <<EOF
#!/usr/bin/env bash
case \$1 in install) ;; *) echo "cargo 1.89.0"; exit ;; esac
echo "\$*" >> "$M/cargo.log"; env | grep -c '^TT_CACHE_STORAGE_' >> "$M/keys.log"
while [ \$# -gt 0 ]; do case \$1 in --root) root=\$2; shift ;; --root=*) root=\${1#*=} ;; plain*|tied*|linked*|secret*) name=\${1%@*} ;; esac; shift; done
mkdir -p "\$root/bin"; printf '#!/bin/sh\necho %s\n' "\$name" > "\$root/bin/\$name"
[ "\$name" != tied ] || echo "# \$root" >> "\$root/bin/tied"; [ "\$name" != linked ] || cp "$M/linked" "\$root/bin/linked"; [ "\$name" != secret ] || echo x > "\$root/.netrc"
chmod +x "\$root/bin/\$name"
EOF
chmod +x "$M/fake/cargo"
{ echo '[tools]'; echo "\"http:hello\" = { version = \"1.0.0\", url = \"http://127.0.0.1:$web/hello.tar.gz\" }"
  for v in plain tied linked secret; do echo "\"cargo:$v\" = \"1.0.0\""; done; echo '"cargo:unlocked" = "1.0.0"'; } > "$M/repo/mise.toml"
{ echo 'lockfile_version = 5'; printf '[[tools."http:hello"]]\nversion = "1.0.0"\nbackend = "http:hello"\nspecifiers = ["1.0.0"]\n'
  for v in linux-x64 linux-arm64 macos-arm64; do printf '[tools."http:hello"."platforms.%s"]\nchecksum = "sha256:%s"\nurl = "http://127.0.0.1:%s/hello.tar.gz"\n' "$v" "$(sha256sum "$M/www/hello.tar.gz" | cut -d' ' -f1)" "$web"; done
  for v in plain tied linked secret; do printf '[[tools."cargo:%s"]]\nversion = "1.0.0"\nbackend = "cargo:%s"\nspecifiers = ["1.0.0"]\n' "$v" "$v"; done; } > "$M/repo/mise.lock"
edit '/unlocked/d' "$M/repo/mise.toml"
# on <computer> <command>: every computer has its own folders of mise
on() { ( local d=$M/$1; shift; mkdir -p "$d/home"; cd "$M/repo" && env -u MISE_OFFLINE -u GITHUB_TOKEN HOME="$d/home" PATH="$M/fake:$PATH" MISE_DATA_DIR="$d/data" MISE_CACHE_DIR="$d/cache" MISE_STATE_DIR="$d/state" \
  MISE_CONFIG_DIR="$d/config" MISE_TRUSTED_CONFIG_PATHS="$M/repo" MISE_LOCKFILE=1 MISE_CARGO_BINSTALL=0 MISE_YES=1 LD_LIBRARY_PATH="$M/lib" "$@" 2>&1 ); }
install() { on "$1" env "$KEY=$SAS" "$SERVICE" mise install; }
compiled() { grep -c "$1" "$M/cargo.log"; }

# 1. trusted CI fills the cache
export TT_CACHE_WRITE=1; SAS=$RW; newjob m1; ctl reset=1; : > "$MOCK_LOG"; : > "$M/cargo.log"
out=$(install ci); check "an empty cache: mise installs everything" test $? = 0 -a "$(compiled .)" = 4
check "  a download is left to mise, without a word" bash -c '! grep -q "tt-cache mise: http:hello" <<<"$1"' _ "$out"
for v in cargo:plain cargo:tied cargo:linked; do check "  $v is uploaded" grep -q "$v@1.0.0: uploaded" <<<"$out"; done
check "  a file with a private name in a build keeps the tool out, by name" grep -q 'secret@1.0.0: not uploaded: .*\.netrc looks private' <<<"$out"
check "  three entries" test "$(curl -s "http://127.0.0.1:$PORT/__stat" | grep -o '"mise/' | wc -l)" -eq 3
check "  the install had no key to the storage" test "$(sort -u "$M/keys.log")" = 0
[ "$FAILS" = 0 ] || echo "$out" | tail -30
# 2. another computer with other folders, which may only read
export TT_CACHE_WRITE=0; SAS=$RO; newjob m2; : > "$MOCK_LOG"; : > "$M/cargo.log"
out=$(install dev); check "another folder: from the cache" test $? = 0 -a "$(grep -c 'from the cache' <<<"$out")" = 2
check "  only what cannot move is built" test "$(compiled .)" = 2 -a "$(compiled tied)" = 1
check "  the tools run" test "$(on dev mise x -- sh -c 'hello; plain; tied; linked && echo linked')" = "$(printf 'hello 1.0.0\nplain\ntied\nlinked')"
check "  the folder is as mise made it" diff -r "$M/ci/data/installs/cargo-plain" "$M/dev/data/installs/cargo-plain"
check "  mise knows the tool outside the project, too" bash -c 'grep -q "cargo:plain" <<<"$1"' _ "$(cd / && env HOME="$M/dev/home" MISE_DATA_DIR="$M/dev/data" MISE_CACHE_DIR="$M/dev/cache" MISE_STATE_DIR="$M/dev/state" MISE_CONFIG_DIR="$M/dev/config" mise ls 2>&1)"
check "  nothing uploaded" test "$(puts)" = 0
: > "$MOCK_LOG"; out=$(install dev); check "again: nothing to do, no request" test $? = 0 -a "$(grep -c '/mise/' "$MOCK_LOG")" = 0
# 3. the same folder as CI: also the tool with its path in it
newjob m3; mv "$M/ci" "$M/ci-before"; : > "$M/cargo.log"
out=$(install ci); check "the folder of CI: also the tool that has its path in it" bash -c 'grep -q "tied@1.0.0: from the cache" <<<"$1"' _ "$out"; check "  only the refused tool is built" test "$(compiled .)" = 1
# 4. a computer without a library
newjob m4; mv "$lib" "$lib.gone"; : > "$M/cargo.log"
out=$(install bare); check "a missing library: mise builds the tool" bash -c 'grep -q "linked@1.0.0: this computer misses a library" <<<"$1"' _ "$out"; check "  and nothing is left of the cached one" test "$(compiled linked)" = 1; mv "$lib.gone" "$lib"
# 5. storage that is down, wrong bytes, and a mise that fails
newjob m5; : > "$M/cargo.log"; out=$(at http://127.0.0.1:9 install down); check "no storage: mise installs everything" test $? = 0 -a "$(compiled .)" = 4
newjob m6; v=$(curl -s "http://127.0.0.1:$PORT/__stat" | tr -d '[]" ' | tr , '\n' | grep '^mise/'); echo junk > "$M/junk"; for v in $v; do plant "$v" "$M/junk" -H "$([ "$BACKEND" = s3 ] && echo x-amz || echo x-ms)-meta-sha256: $(printf '0%.0s' $(seq 64))"; done
out=$(install damaged); check "damaged entries: mise installs everything" test $? = 0 -a "$(grep -c 'sha256 mismatch' <<<"$out")" -ge 2; check "  and the tools run" test "$(on damaged mise x -- plain)" = plain
newjob m7; edit 's/^checksum = .*/checksum = "sha256:'"$(printf '0%.0s' $(seq 64))"'"/' "$M/repo/mise.lock"
out=$(install wrong); check "a download with a wrong checksum fails as in mise" test $? != 0
}

run_run() {
echo "== tt-cache run (a small Rust workspace, real Turborepo and sccache)"
[ -x "$SERVICE" ] || { bad "run: build it first (cargo build --release --locked --manifest-path crates/Cargo.toml)"; return; }
local w=$T/run out rc pid v
for v in $(compgen -e | grep -E '^(TURBO_|TT_CACHE_(TURBO|SCCACHE|DNCACHE|STORE|PAR)_)'); do unset "$v"; done
unset "$KEY" RUSTC_WRAPPER npm_config_store_dir pnpm_config_store_dir UV_CACHE_DIR; ctl reset=1
TT_CACHE_TOOLS_DIR=$(unset TT_CACHE_TOOLS_DIR; "$TT/install-sccache.sh") || { bad "run: no sccache"; return; }; export TT_CACHE_TOOLS_DIR
export TMPDIR=$w/tmp; mkdir -p "$TMPDIR" "$w/new/a/src"
printf '[workspace]\nmembers = ["a"]\nresolver = "2"\n' > "$w/new/Cargo.toml"; printf '/target/\n*.local\n' > "$w/new/.gitignore"
printf '[package]\nname = "a"\nversion = "0.1.0"\nedition = "2021"\n' > "$w/new/a/Cargo.toml"; echo 'fn main() { println!("one {}", a::X); }' > "$w/new/a/src/main.rs"; echo 'pub const X: u8 = 1;' > "$w/new/a/src/lib.rs"
commit() { git -C "$1" add -A; git -C "$1" -c user.name=t -c user.email=t@example.invalid commit -qm x; }
tt() { (cd "$w/$1" && shift && TT_CACHE_HOME=$REPO exec "$SERVICE" "$@"); }
(cd "$w/new" && cargo generate-lockfile --offline -q && git init -q)
commit "$w/new"
# the first run, without pnpm: this one says when somebody asks for it
mkdir -p "$w/nopnpm"; printf '#!/bin/sh\necho "$*" >> "%s/pnpm.log"; exit 1\n' "$w" > "$w/nopnpm/pnpm"; chmod +x "$w/nopnpm/pnpm"
newjob run0; out=$(PATH=$w/nopnpm:$PATH; export PATH SCCACHE_DIR=$T/run0.disk; tt new run build 2>&1); rc=$?
check "a repository that never saw tt-cache: the first run sets it up and builds" bash -c 'test "$2" = 0 && grep -q "set up this repository: 1 projects (rust)" <<<"$1" && grep -Eq "MISS rust-a#build" <<<"$1"' _ "$out" "$rc"
[ "$rc" = 0 ] || echo "$out" | tail -40
check "  without pnpm" test ! -e "$w/pnpm.log"
commit "$w/new"
checkout() { git clone -q "$w/new" "$w/$1"; }
# <checkout> <job> [VAR=value...]: a run, with a job folder and a local sccache of its own. Sets out and rc
job() { local dir=$1; newjob "$2"; shift 2; : > "$MOCK_LOG"; out=$(export "$@" SCCACHE_DIR="$TT_CACHE_JOB_DIR.disk"; tt "$dir" run build 2>&1); rc=$?; }
turbo_puts() { grep -c '^PUT[^ ]* /cache/turbo/' "$MOCK_LOG"; }
nothing_left() { ! compgen -G "$TMPDIR/tt-sccache.*" >/dev/null && ! compgen -G "$TT_CACHE_JOB_DIR/service-*" >/dev/null; }
checkout ci; job ci run1 TT_CACHE_WRITE=1 "$KEY=$RW"
check "trusted CI, clean checkout: the build succeeds" test "$rc" = 0; [ "$rc" = 0 ] || echo "$out" | tail -40
check "  the summary says that it writes" grep -q 'CACHE WRITES enabled, remote reads on: checkout clean' <<<"$out"
check "  the task and its compile are stored" bash -c 'grep -q "^PUT[^ ]* /cache/turbo/" "$1" && grep -q "^PUT[^ ]* /cache/sccache/" "$1"' _ "$MOCK_LOG"
check "  the service and the sccache server are gone" nothing_left
checkout reader; job reader run2
check "a reader in another folder: a hit from the shared cache" bash -c 'test "$2" = 0 && grep -Eq "HIT  rust-a#build +remote" <<<"$1"' _ "$out" "$rc"
check "  the program runs" test "$("$w/reader/.turboturbo/pkgs/rust-a/out/build/files/target/debug/a.tt-blob")" = "one 1"
check "  time limits from the planned artifacts" grep -Eq 'remote request timeout [0-9]+s, upload [0-9]+s \(sized in' <<<"$out"
check "  nothing written" test "$(puts)" = 0
git -C "$w/ci" reset -q --hard; echo 'fn main() { println!("two"); }' > "$w/ci/a/src/main.rs"; commit "$w/ci"; echo x > "$w/ci/a/note.local"
job ci run3 TT_CACHE_WRITE=1 "$KEY=$RW"
check "trusted CI, a file that Git ignores: built, but nothing written" bash -c 'test "$2" = 0 -a "$3" = 0 && grep -q "CACHE WRITES DISABLED (checkout not clean), remote reads on" <<<"$1"' _ "$out" "$rc" "$(puts)"
job reader run4 TT_CACHE_STORAGE_URL=http://127.0.0.1:1/cache
check "storage that is down: the run goes on with the local cache" bash -c 'test "$2" = 0 && grep -q "remote reads OFF" <<<"$1" && grep -Eq "HIT  rust-a#build +local" <<<"$1"' _ "$out" "$rc"
job reader run5 TT_CACHE_OFF=1
check "TT_CACHE_OFF=1: no caches but the local one" bash -c 'test "$2" = 0 && grep -q "remote reads off (TT_CACHE_OFF=1" <<<"$1" && ! grep -q cache/ "$3"' _ "$out" "$rc" "$MOCK_LOG"
# a JavaScript package: in CI, a run that finds every task in the cache does not install the packages, and another run installs what it needs. That is not b
mkdir -p "$w/js/a" "$w/js/b"; printf 'dist/\nnode_modules/\n' > "$w/js/.gitignore"; printf 'packages:\n  - a\n  - b\n' > "$w/js/pnpm-workspace.yaml"
echo '{"name": "root", "private": true}' > "$w/js/package.json"; echo '{"name": "a", "version": "1.0.0", "main": "dist/a.js", "scripts": {"build": "node build.js"}}' > "$w/js/a/package.json"
echo '{"name": "b", "private": true, "dependencies": {"a": "workspace:*"}}' > "$w/js/b/package.json"
echo 'const fs = require("fs"); fs.mkdirSync("dist", { recursive: true }); fs.writeFileSync("dist/a.js", "1");' > "$w/js/a/build.js"
(cd "$w/js" && pnpm install --lockfile-only >/dev/null 2>&1 && git init -q); out=$(tt js gen 2>&1) || bad "run: gen of the package: $out"; commit "$w/js"
fresh() { git clone -q "$w/js" "$w/$1"; }
left_out() { grep -q 'pnpm install left out' <<<"$out"; }
installed() { grep -q 'pnpm install (workspace)' <<<"$out" && ! left_out; }
whole() { installed && test -e "$w/$1/b/node_modules"; }
fresh js1; job js1 js1 TT_CACHE_WRITE=1 "$KEY=$RW"; v=$(grep -oE '^PUT[^ ]* /cache/turbo/[0-9a-f]+' "$MOCK_LOG" | head -1); v=${v##*/}
check "a JavaScript package that is not in the cache: installed, built and stored" test "$rc" = 0 -a -n "$v"; check "  installed" installed; check "  but not for a package that it does not need" test ! -e "$w/js1/b/node_modules"; [ "$rc" = 0 ] || echo "$out" | tail -40
fresh js2; job js2 js2
check "every task in the cache: a hit without an install" bash -c 'test "$2" = 0 && grep -Eq "HIT  js-a#build +remote" <<<"$1"' _ "$out" "$rc"
check "  left out" left_out; check "  no packages" test ! -e "$w/js2/node_modules"
fresh js3; job js3 js3 TT_CACHE_WRITE=1 "$KEY=$RW"
check "the same for a run that may write: it writes nothing" test "$rc" = 0 -a "$(turbo_puts)" = 0; check "  left out" left_out
fresh js4; job js4 js4 TT_CACHE_INSTALL=always; check "TT_CACHE_INSTALL=always: all packages" whole js4
fresh js5; job js5 js5 TF_BUILD= CI=; check "a developer gets all packages" whole js5
echo damaged > "$w/damaged"; plant "turbo/$v" "$w/damaged"
fresh js6; job js6 js6 TT_CACHE_WRITE=1 "$KEY=$RW"
check "a damaged entry: installed after all, and built" bash -c 'test "$2" = 0 && grep -q "installing the JavaScript packages now" <<<"$1" && grep -Eq "MISS js-a#build" <<<"$1"' _ "$out" "$rc"
check "  the summary says that it was installed" grep -q 'pnpm install (workspace)' <<<"$out"; check "  all packages" test -e "$w/js6/b/node_modules"
[ "$rc" = 0 ] || echo "$out" | tail -40
fresh js7; echo 'process.exit(1)' > "$w/js7/a/build.js"; job js7 js7
check "a failed build: says that not all packages were installed" bash -c 'test "$2" != 0 && grep -q "only the packages that these projects declare were installed" <<<"$1"' _ "$out" "$rc"
fresh js8; echo '// new' >> "$w/js8/a/build.js"; job js8 js8 TT_CACHE_STORE_PNPM=on
check "a run that fills the shared store of pnpm: all packages" whole js8
# an edit while the task runs. Stored under the key of the old source, a later run with that source would get the output of the new one
fresh js9; echo 1 > "$w/js9/a/in.txt"
echo 'const fs = require("fs"); if (fs.existsSync("'"$w/edit"'")) fs.writeFileSync("in.txt", "2\n"); fs.mkdirSync("dist", { recursive: true }); fs.copyFileSync("in.txt", "dist/a.js");' > "$w/js9/a/build.js"
commit "$w/js9"; git clone -q "$w/js9" "$w/js10"; touch "$w/edit"; job js9 js9 TF_BUILD= CI=
check "a developer edits a source during a build: built" test "$rc" = 0 -a "$(cat "$w/js9/a/dist/a.js")" = 2; [ "$rc" = 0 ] || echo "$out" | tail -40
check "  the log names the file" grep -q 'an input changed after the run started.*: a/in.txt' <<<"$out"
rm "$w/edit"; echo 1 > "$w/js9/a/in.txt"; job js9 js9b TF_BUILD= CI=; check "  the old source again: built, no hit with the output of the new one" bash -c 'test "$2" = 0 && grep -Eq "MISS js-a#build" <<<"$1"' _ "$out" "$rc"
check "  its own output" test "$(cat "$w/js9/a/dist/a.js")" = 1
touch "$w/edit"; job js10 js10 TT_CACHE_WRITE=1 "$KEY=$RW"; rm "$w/edit"
check "in CI, a build that changes its own source: built once and stored" bash -c 'test "$2" = 0 -a "$3" -gt 0 && ! grep -q "re-running refused" <<<"$1"' _ "$out" "$rc" "$(turbo_puts)"
# pnpm's check of the lockfile, which every new machine would do again. Each run here is one: it has no caches of its own. pnpm logs as JSON, which says how it checked
git clone -q "$w/js" "$w/lock"; echo '{"name": "root", "private": true, "packageManager": "pnpm@12.29.0"}' > "$w/lock/package.json"
uses() { echo '{"name": "a", "version": "1.0.0", "main": "dist/a.js", "scripts": {"build": "node build.js"}, "dependencies": {"is-number": "'"$1"'"}}' > "$w/lock/a/package.json"; (cd "$w/lock" && XDG_CACHE_HOME=$w/lock.cache pnpm install --lockfile-only --no-frozen-lockfile >/dev/null 2>&1); out=$(tt lock gen 2>&1); commit "$w/lock"; }
# <checkout> [VAR=value...]: with a source of its own, so that there is something to build
machine() { local dir=$1; shift; git clone -q "$w/lock" "$w/$dir"; echo "// $dir" >> "$w/$dir/a/build.js"; [ -z "${change:-}" ] || edit "$change" "$w/$dir/pnpm-lock.yaml"; commit "$w/$dir"; job "$dir" "$dir" XDG_CACHE_HOME="$w/$dir.cache" pnpm_config_reporter=ndjson pnpm_config_fetch_retries=0 "$@"; }
how() { grep '"pnpm:lockfile-verification"' "$w/$1/.turboturbo/local/node_modules/state/js-install.log" | grep -oE '"status":"(started|cached)"' | head -1; }     # pnpm also says `cached` after a check
checked() { [ "$(how "$1")" = '"status":"started"' ]; }
from_note() { [ "$(how "$1")" = '"status":"cached"' ] && grep -q "pnpm checked this lockfile in an earlier run" <<<"$out"; }
note_puts() { grep -c '^PUT[^ ]* /cache/lockfiles/' "$MOCK_LOG"; }
uses 7.0.0
machine lock1; check "a lockfile that pnpm never checked, in a run that may not write: the full check" test "$rc" = 0; check "  done" checked lock1; check "  its note is not stored" test "$(puts)" = 0; [ "$rc" = 0 ] || echo "$out" | tail -40
machine lock2 TT_CACHE_WRITE=1 "$KEY=$RW" SYSTEM_PULLREQUEST_ISFORK=True; check "  nor by a fork" test "$rc" = 0 -a "$(puts)" = 0
machine lock3 TT_CACHE_WRITE=1 "$KEY=$RW"; check "trusted CI: the full check, and its note is stored" test "$rc" = 0 -a "$(note_puts)" -gt 0; check "  done" checked lock3
# a new machine has one line: what pnpm noted when it installed the version of `packageManager`
mkdir -p "$w/lock4.cache/pnpm"; sed 's/"hash":"[^"]*"/"hash":"00"/; s/"size":[0-9]*/"size":1/' "$w/lock3.cache/pnpm/lockfile-verified.jsonl" | tail -1 > "$w/lock4.cache/pnpm/lockfile-verified.jsonl"
machine lock4; check "another machine: pnpm finds the note and does not check again" from_note lock4; check "  built, nothing stored" test "$rc" = 0 -a "$(puts)" = 0; [ "$rc" = 0 ] || echo "$out" | tail -40
machine lock5 pnpm_config_minimum_release_age=5000000; check "stricter rules on that machine: the full check, which fails" test "$rc" != 0; check "  done" checked lock5
change='/is-number@7.0.0/,/integrity/s/sha512-./sha512-X/' machine lock6; check "one letter of a checksum in the lockfile changed: the full check, which fails" test "$rc" != 0; check "  done" checked lock6
uses 6.0.0; machine lock7 TT_CACHE_WRITE=1 "$KEY=$RW"; check "a new lockfile: the full check, and a note of its own" test "$rc" = 0 -a "$(note_puts)" -gt 0; check "  done" checked lock7
# the other package managers, with a package in the root that has everything in its key: also what an install of Yarn leaves there
local m n=20
for m in npm yarn bun; do
  command -v $m >/dev/null 2>&1 || { echo "  skip $m is not installed"; continue; }
  mkdir -p "$w/$m/a"; printf 'dist/\nnode_modules/\n.pnp.*\n.yarn/\n.turboturbo/\n' > "$w/$m/.gitignore"; echo '{"name": "a", "version": "1.0.0"}' > "$w/$m/a/package.json"
  echo '{"name": "root", "version": "1.0.0", "main": "dist/a.js", "dependencies": {"a": "file:./a"}, "scripts": {"build": "node build.js"}}' > "$w/$m/package.json"
  cp "$w/js/a/build.js" "$w/$m/build.js"
  case $m in npm) v="npm install --package-lock-only" ;; *) v="$m install" ;; esac     # Yarn 2 and later change no lockfile in CI by themselves
  (cd "$w/$m" && git init -q && YARN_ENABLE_IMMUTABLE_INSTALLS=false $v >/dev/null 2>&1; rm -rf node_modules .pnp.* .yarn); commit "$w/$m"
  git clone -q "$w/$m" "$w/$m.1"; job "$m.1" run$((n++)) TT_CACHE_WRITE=1 "$KEY=$RW"
  check "$m: installed, built and stored" test "$rc" = 0 -a "$(turbo_puts)" -gt 0; check "  installed" grep -q "$m install (workspace)" <<<"$out"; [ "$rc" = 0 ] || echo "$out" | tail -40
  git clone -q "$w/$m" "$w/$m.2"; job "$m.2" run$((n++))
  check "  another checkout: a hit without an install" bash -c 'test "$2" = 0 && grep -Eq "HIT  js-root#build +remote" <<<"$1" && grep -q "$3 install left out" <<<"$1"' _ "$out" "$rc" $m
  job "$m.1" run$((n++)) TF_BUILD= CI=
  check "  a developer runs it again" bash -c 'test "$2" = 0 && grep -Eq "HIT  js-root#build" <<<"$1"' _ "$out" "$rc"
  edit 's/1.0.0/1.0.1/' "$w/$m.1/a/package.json"; [ $m = npm ] && { edit '/"a": {/,/}/s/1.0.0/1.0.1/' "$w/$m.1/package-lock.json"; job "$m.1" run$((n++)) TF_BUILD= CI=; check "  a new lockfile: installed and built" bash -c 'test "$2" = 0 && grep -Eq "MISS js-root#build" <<<"$1" && grep -q "npm install (workspace)" <<<"$1"' _ "$out" "$rc"; }
done
# a run that somebody stops while it builds. The build says its process id and then takes a minute
printf 'fn main() { std::fs::write("%s", std::process::id().to_string()).unwrap(); std::thread::sleep(std::time::Duration::from_secs(60)); }\n' "$w/building" > "$w/reader/a/build.rs"
commit "$w/reader"; out=$(tt reader gen 2>&1); commit "$w/reader"; newjob run6
(cd "$w/reader" && TT_CACHE_HOME=$REPO SCCACHE_DIR=$T/run6.disk exec "$SERVICE" run build > "$w/stopped.log" 2>&1) & pid=$!
for _ in $(seq 150); do [ -s "$w/building" ] && break; sleep 0.2; done
builds() { [ -s "$w/building" ] && kill -0 "$(cat "$w/building")" 2>/dev/null; }
check "stopped while it builds: it was building" builds; builds || { echo "$out"; tail -40 "$w/stopped.log"; }
kill -TERM "$pid"; wait "$pid"; rc=$?
check "  ends with an error ($rc)" test "$rc" != 0
check "  leaves no build" bash -c '! kill -0 "$(cat "$1")" 2>/dev/null' _ "$w/building"
check "  the service and the sccache server are gone" nothing_left
export TMPDIR=${T%/*}; clearjob
# the tools of mise.toml: one that mise downloads and one that it compiles, both only in its own folders. The build needs them
if command -v mise >/dev/null; then
local M=$w/mise web; mkdir -p "$M/pack/hello/bin" "$M/www" "$M/fake"
printf '#!/bin/sh\necho hello 1.0.0\n' > "$M/pack/hello/bin/hello"; chmod +x "$M/pack/hello/bin/hello"; tar -czf "$M/www/hello.tar.gz" -C "$M/pack" hello
python3 "$HERE/serve.py" "$M/www" > "$M/web.log" 2>&1 & PARTS_PIDS+=($!)
for _ in $(seq 300); do web=$(grep -o 'port [0-9]*' "$M/web.log" | head -1 | cut -d' ' -f2); [ -z "$web" ] || break; sleep 0.1; done
cat > "$M/fake/cargo" <<EOF
#!/usr/bin/env bash
case \$1 in install) ;; *) echo "cargo 1.89.0"; exit ;; esac
echo "\$*" >> "$M/cargo.log"
while [ \$# -gt 0 ]; do case \$1 in --root) root=\$2; shift ;; --root=*) root=\${1#*=} ;; esac; shift; done
mkdir -p "\$root/bin"; printf '#!/bin/sh\necho plain\n' > "\$root/bin/plain"; chmod +x "\$root/bin/plain"
EOF
chmod +x "$M/fake/cargo"; : > "$M/cargo.log"
fresh tools
echo 'const { execSync } = require("child_process"), fs = require("fs"); fs.mkdirSync("dist", { recursive: true }); fs.writeFileSync("dist/a.js", execSync("hello; plain"));' > "$w/tools/a/build.js"
printf '[tools]\n"http:hello" = { version = "1.0.0", url = "http://127.0.0.1:%s/hello.tar.gz" }\n"cargo:plain" = "1.0.0"\n"cargo:later" = { version = "1.0.0", lazy = true }\n' "$web" > "$w/tools/mise.toml"
{ echo 'lockfile_version = 5'; printf '[[tools."http:hello"]]\nversion = "1.0.0"\nbackend = "http:hello"\nspecifiers = ["1.0.0"]\n'
  for v in linux-x64 linux-arm64 macos-arm64; do printf '[tools."http:hello"."platforms.%s"]\nchecksum = "sha256:%s"\nurl = "http://127.0.0.1:%s/hello.tar.gz"\n' "$v" "$(sha256sum "$M/www/hello.tar.gz" | cut -d' ' -f1)" "$web"; done
  for v in plain later; do printf '[[tools."cargo:%s"]]\nversion = "1.0.0"\nbackend = "cargo:%s"\nspecifiers = ["1.0.0"]\n' "$v" "$v"; done; } > "$w/tools/mise.lock"
commit "$w/tools"; for v in tools2 tools3 tools4 tools5; do git clone -q "$w/tools" "$w/$v"; done
# <checkout> <job> <computer> [VAR=value...]: every computer has its own folders of mise, and in its configuration a tool that no lockfile has
job_with() { local d=$M/$3 dir=$1 name=$2; shift 3; mkdir -p "$d/config"; printf '[tools]\n"cargo:own" = "1.0.0"\n' > "$d/config/config.toml"
  job "$dir" "$name" MISE_OFFLINE= PATH="$M/fake:$PATH" MISE_DATA_DIR="$d/data" MISE_CACHE_DIR="$d/cache" MISE_STATE_DIR="$d/state" MISE_CONFIG_DIR="$d/config" MISE_CARGO_BINSTALL=0 MISE_LOCKFILE=1 MISE_TRUSTED_CONFIG_PATHS="$w:$d" "$@"; }
job_with tools tools1 ci TT_CACHE_WRITE=1 "$KEY=$RW"
check "a mise.lock: the run installs the tools, and the build has them" test "$rc" = 0 -a "$(cat "$w/tools/a/dist/a.js" 2>/dev/null)" = "$(printf 'hello 1.0.0\nplain')"; [ "$rc" = 0 ] || echo "$out" | tail -40
check "  the compiled one is uploaded" grep -q 'cargo:plain@1.0.0: uploaded' <<<"$out"
check "  not a lazy one, nor one of the user's own" bash -c '! grep -qE "later|own" "$1"' _ "$M/cargo.log"
job_with tools tools1b ci; check "  again: nothing to install" bash -c 'test "$2" = 0 && ! grep -q "tt-cache mise:" <<<"$1"' _ "$out" "$rc"
: > "$M/cargo.log"; job_with tools2 tools2 dev
check "another computer: the compiled tool and the task are from the cache" bash -c 'test "$2" = 0 && grep -q "cargo:plain@1.0.0: from the cache" <<<"$1" && grep -Eq "HIT  js-a#build +remote" <<<"$1"' _ "$out" "$rc"; check "  nothing compiled" test ! -s "$M/cargo.log"
job_with tools3 tools3 none TT_CACHE_MISE=0; check "TT_CACHE_MISE=0: mise is left alone" test ! -e "$M/none/data/installs" -a "$rc" = 0
printf '[env]\nX = "1"\n' >> "$w/tools4/mise.toml"; job_with tools4 tools4 stranger MISE_TRUSTED_CONFIG_PATHS= MISE_PARANOID=1 # else mise trusts every folder in CI
check "a folder that mise does not trust: says so, and goes on" bash -c 'test "$2" = 0 && grep -q "mise trust" <<<"$1"' _ "$out" "$rc"; [ "$rc" = 0 ] || echo "$out" | tail -40
edit 's/^checksum = .*/checksum = "sha256:'"$(printf '0%.0s' $(seq 64))"'"/' "$w/tools5/mise.lock"; job_with tools5 tools5 broken
check "a tool that cannot be installed: the run fails" bash -c 'test "$2" != 0 && grep -q "mise could not install the tools" <<<"$1"' _ "$out" "$rc"
else echo "  skip the tools of mise: mise is not installed"; fi
}

# the mock monorepo, with every language: a trusted CI run fills the shared cache, and a reader in another folder with empty local caches uses it
run_monorepo() {
echo "== the mock monorepo"
[ -x "$SERVICE" ] || { bad "monorepo: build it first (cargo build --release --locked --manifest-path crates/Cargo.toml)"; return; }
local w=$T/mono out rc v l; for v in pnpm uv cargo dotnet node; do command -v "$v" >/dev/null || { echo "  skip the mock monorepo: no $v"; return; }; done
for v in $(compgen -e | grep -E '^(TURBO_|TT_CACHE_(TURBO|SCCACHE|DNCACHE|STORE|PAR)_)'); do unset "$v"; done
unset "$KEY" RUSTC_WRAPPER npm_config_store_dir pnpm_config_store_dir UV_CACHE_DIR; ctl reset=1
TT_CACHE_TOOLS_DIR=$(unset TT_CACHE_TOOLS_DIR; "$TT/install-sccache.sh") || { bad "monorepo: no sccache"; return; }; export TT_CACHE_TOOLS_DIR
export TMPDIR=$w/tmp; mkdir -p "$TMPDIR" "$w/new"
commit() { git -C "$1" add -A; git -C "$1" -c user.name=t -c user.email=t@example.invalid commit -qm x; }
(cd "$REPO/fixtures/mock-monorepo" && git ls-files -z | xargs -0 tar -cf -) | tar -xf - -C "$w/new"
git -C "$w/new" init -q; commit "$w/new"
# <checkout> <job> <tasks> [VAR=value...]: every checkout has its own local caches
job() { local dir=$1 tasks=$3; newjob "$2"; shift 3; : > "$MOCK_LOG"
  out=$(cd "$w/$dir" && env "$@" XDG_CACHE_HOME="$w/$dir.cache" SCCACHE_DIR="$w/$dir.sccache" TT_CACHE_HOME="$REPO" "$SERVICE" run "$tasks" 2>&1); rc=$?; }
shown() { [ "$FAILS" = "$1" ] || echo "$out" | tail -80; }
git clone -q "$w/new" "$w/ci"; v=$FAILS; job ci mono1 build,bundle,test TT_CACHE_WRITE=1 "$KEY=$RW"
check "trusted CI: every language is built and tested" test "$rc" = 0
for l in js py rust dotnet; do check "  $l is stored" grep -Eq "MISS $l-" <<<"$out"; done; check "  Rust crates, too" grep -q '^PUT[^ ]* /cache/sccache/' "$MOCK_LOG"; shown "$v"
git clone -q "$w/new" "$w/dev"; v=$FAILS; job dev mono2 build,bundle,test TF_BUILD= CI=
check "a developer in another folder: every task is from the shared cache" bash -c 'test "$2" = 0 && grep -Eq "HIT  rust-" <<<"$1" && ! grep -Eq "MISS " <<<"$1"' _ "$out" "$rc"
check "  nothing written" test "$(puts)" = 0; check "  the Rust program runs" bash -c '"$1" --help >/dev/null' _ "$w/dev/.turboturbo/pkgs/rust-rust/out/build/files/rust/target/debug/mock-cli.tt-blob"; shown "$v"
v=$FAILS; echo '// changed' >> "$w/dev/rust/cli/src/main.rs"; job dev mono3 build TF_BUILD= CI=
check "a changed Rust source: only Rust is built" bash -c 'test "$2" = 0 && grep -Eq "MISS rust-" <<<"$1" && ! grep -Eq "MISS (js|py|dotnet)-" <<<"$1"' _ "$out" "$rc"
check "  its crates are from the shared cache" bash -c 'test "$(grep -c "^GET[^ ]* /cache/sccache/" "$1")" -gt 20' _ "$MOCK_LOG"; echo "$out" | grep -iE 'sccache|crate' | tail -5
shown "$v"; export TMPDIR=${T%/*}; clearjob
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
  if [ "$BACKEND" = azure ]; then printf 'TT_CACHE_STORAGE_READ_KEY_SECRET=%s\n' "$READ" > "$T/ro.settings"
  else printf 'TT_CACHE_STORAGE_READ_KEY_ID=AKIAST\nTT_CACHE_STORAGE_READ_KEY_SECRET=dummyst+/secret\nTT_CACHE_STORAGE_READ_KEY_TOKEN=dummy/token+st==\n' > "$T/ro.settings"; fi
  { cat "$T/ro.settings"; printf 'TT_CACHE_STORAGE_KEY_SECRET=%s\n' "$RW"; env | grep -E '^TT_CACHE_STORAGE_KEY_(ID|TOKEN|EXPIRES)='; } > "$T/rw.settings"
  [ -z "$remote" ] || env -u TF_BUILD -u TT_CACHE_WRITE python3 -B "$HERE/dncache_e2e.py" --work "$T/dotnet$v-remote" --sdk "$v" --only remote --backend "$BACKEND" \
    --endpoint "http://127.0.0.1:$PORT" --ro "$T/ro.settings" --rw "$T/rw.settings" > "$T/dn$v-remote.log" 2>&1
  for p in $parts $remote; do
    out=$(cat "$T/dn$v-$p.log")
    echo "$out" | grep -E '^ *(ok|FAIL)|^==' | sed 's/^/  /'
    PASS=$((PASS + $(grep -c '^  ok' <<<"$out"))); FAILS=$((FAILS + $(grep -c '^  FAIL' <<<"$out")))
    grep -q 'e2e: PASS' <<<"$out" || { bad "dotnet $v $p: did not finish or failed"; echo "$out" | tail -20; }
  done
done
}

case $SCOPE in
  store) run_store ;; nuget) run_nuget ;; buildkit) run_buildkit ;; timeouts) run_timeouts ;; service) run_service ;; sccache) run_sccache ;; mise) run_mise ;; run) run_run ;; monorepo) run_monorepo ;; infra) run_infra ;; dotnet) run_dotnet ;;
  all) run_store; run_nuget; run_buildkit; run_timeouts; run_service; run_sccache; run_mise; run_run; run_monorepo; run_infra; run_dotnet ;;
esac
echo "== $PASS passed, $FAILS failed"; [ "$FAILS" = 0 ]
