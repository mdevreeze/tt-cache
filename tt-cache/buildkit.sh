#!/usr/bin/env bash
# BuildKit layer cache in Azure Blob or S3 (prefix buildkit/) for builds that hold a SAS: BuildKit's own `azblob` cache backend takes only
# an account key or an Entra identity, never a SAS. The cache is BuildKit's `type=local` OCI layout, synced by content digest:
#
#   buildkit.sh key <image> <base-ref> [extra...]   print the cache name <image>-<16 hex>: sha256 over the base image's layer
#                                      identity (rootfs diff_ids, linux/amd64), the extra words (e.g. BUILD_DATE) and TT_CACHE_SALT.
#                                      A changed base finds no index, so nothing is downloaded for a build that cannot hit.
#                                      Prints nothing if the base cannot be inspected (the caller then skips the cache).
#   buildkit.sh restore <name> <dir>   index + every blob it references into <dir> for `--cache-from type=local,src=<dir>`;
#                                      each blob verified against its digest and size. Incomplete => index.json removed:
#                                      BuildKit warns "local cache import ... skipped" and builds from scratch.
#   buildkit.sh save <name> <dir>      the layout `--cache-to type=local,dest=<dir>,mode=max` wrote: blobs the store lacks first,
#                                      the index last, so a reader never sees an index whose blobs are missing.
#
#   blobs  buildkit/blobs/sha256/<hex>   content-addressed and shared by every image (a base layer is stored once)
#   index  buildkit/index/<name>.json
#
# BuildKit computes its own cache keys from the instructions, the parent layers and the COPY/ADD file checksums; the index name only
# decides which index is looked up. NEVER fails the build: every problem is logged and the script exits 0.
# Budgets (whole operation): TT_CACHE_BUILDKIT_RESTORE_BUDGET (300 s), TT_CACHE_BUILDKIT_SAVE_BUDGET (600 s). TT_CACHE_BUILDKIT_MAX_BYTES (20 GiB).
# A restore never fills the disk: it stops (no cache) unless TT_CACHE_BUILDKIT_DISK_RESERVE (8 GiB) stays free for the build.
# Writes: TT_CACHE_WRITE=1 + a trusted CI run (lib.sh tt_writer) + a SAS with 'w'. Backend and credentials: lib.sh.
set +x   # never trace the SAS
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
. "$HERE/lib.sh"

mode=${1:-}
case $mode in
  key)
    shift; img=${1:-}; base=${2:-}; shift 2 2>/dev/null || true
    [ -n "$img" ] && [ -n "$base" ] || { tt_log "usage: buildkit.sh key <image> <base-ref> [extra...]"; exit 0; }
    case $img in *[!A-Za-z0-9._-]*) tt_log "buildkit key: bad image name"; exit 0 ;; esac
    cfg=$(timeout 60 docker buildx imagetools inspect "$base" --format '{{json .Image}}' 2>/dev/null) || { tt_log "buildkit key: cannot inspect the base image: no cache"; exit 0; }
    printf '%s' "$cfg" | python3 -I -c '
import hashlib, json, sys
img, extra, salt = sys.argv[1], sys.argv[2:-1], sys.argv[-1]
try:
    c = json.load(sys.stdin)
    if "rootfs" not in c:                       # a multi-platform base: the platform the runners build
        c = c.get("linux/amd64") or {}
    ids = c["rootfs"]["diff_ids"]
    assert ids and all(isinstance(i, str) and i.startswith("sha256:") for i in ids)
except Exception:
    sys.exit(0)
h = hashlib.sha256("\n".join(["tt-buildkit-v1", *ids, "--", *extra, "--", salt]).encode()).hexdigest()[:16]
print(f"{img}-{h}")' "$img" "$@" "${TT_CACHE_SALT:-}"
    exit 0 ;;
  restore|save) ;;
  *) tt_log "usage: buildkit.sh key|restore|save ..."; exit 0 ;;
esac

name=${2:-}; dir=${3:-}
[ -n "$name" ] && [ -n "$dir" ] || { tt_log "buildkit $mode: usage: buildkit.sh $mode <name> <dir>"; exit 0; }
case $name in *[!A-Za-z0-9._-]*) tt_log "buildkit $mode: bad cache name"; exit 0 ;; esac

if [ -z "${TT_CACHE_BUILDKIT_INNER:-}" ]; then   # bound the WHOLE operation; never fail the build
  b=${TT_CACHE_BUILDKIT_RESTORE_BUDGET:-300}; [ "$mode" = save ] && b=${TT_CACHE_BUILDKIT_SAVE_BUDGET:-600}
  case $b in ''|*[!0-9]*) b=300 ;; esac
  TT_CACHE_BUILDKIT_INNER=1 TT_CACHE_BUILDKIT_DEADLINE=$(( $(date +%s) + b )) timeout --kill-after=2 $((b + 2)) bash "${BASH_SOURCE[0]}" "$@"
  rc=$?
  if [ "$mode" = restore ] && [ "$rc" != 0 ]; then rm -f -- "$dir/index.json"; tt_log "buildkit restore: stopped (rc=$rc): no cache"; fi
  exit 0
fi

tt_load_sas
tt_sas_usable "buildkit $mode" || exit 0
if [ "$mode" = save ]; then
  tt_writer || { tt_log "buildkit save: not a writer (TT_CACHE_WRITE=1 + trusted CI + a write SAS): skipped"; exit 0; }
  [ -f "$dir/index.json" ] || { tt_log "buildkit save: $dir/index.json missing: nothing to save"; exit 0; }
else
  [ ! -e "$dir" ] || [ -z "$(ls -A -- "$dir" 2>/dev/null)" ] || { tt_log "buildkit restore: $dir is not empty: skipped"; exit 0; }
fi
tt_breaker_open && { tt_log "buildkit $mode: remote marked down in this job: skipped"; exit 0; }
TT_CACHE_DEADLINE=$TT_CACHE_BUILDKIT_DEADLINE
tt_probe || exit 0

TT_CACHE_BK_URL="$TT_CACHE_ENDPOINT/$TT_CACHE_CONTAINER_NAME" TT_CACHE_BK_SAS=$TT_CACHE_SAS TT_CACHE_BK_BACKEND=$TT_CACHE_ACTIVE_BACKEND TT_CACHE_BK_LIB=$HERE exec python3 -I - "$mode" "$name" "$dir" <<'PY'
import hashlib, json, os, shutil, sys, time, urllib.error, urllib.request
from concurrent.futures import ThreadPoolExecutor

mode, name, root = sys.argv[1], sys.argv[2], sys.argv[3]
base, sas = os.environ["TT_CACHE_BK_URL"], os.environ["TT_CACHE_BK_SAS"]
del os.environ["TT_CACHE_BK_SAS"]
S3 = os.environ["TT_CACHE_BK_BACKEND"] == "s3"
if S3:
    sys.dont_write_bytecode = True
    sys.path.insert(0, os.environ["TT_CACHE_BK_LIB"])
    import s3sign
    cred = s3sign.fields(sas)
deadline = int(os.environ["TT_CACHE_BUILDKIT_DEADLINE"])
max_bytes = int(os.environ.get("TT_CACHE_BUILDKIT_MAX_BYTES", str(20 << 30)))
reserve = int(os.environ.get("TT_CACHE_BUILDKIT_DISK_RESERVE", str(8 << 30)))
JSON_TYPES = ("application/vnd.oci.image.index.v1+json", "application/vnd.oci.image.manifest.v1+json",
              "application/vnd.docker.distribution.manifest.v2+json", "application/vnd.docker.distribution.manifest.list.v2+json")
HEX = set("0123456789abcdef")


def log(m):
    print(f"[tt-cache] buildkit {mode} {name}: {m}", file=sys.stderr, flush=True)


def left():
    return max(1, deadline - int(time.time()))


def url(path, method):
    if S3:
        return s3sign.presign(method, f"{base}/{path}", cred)
    return f"{base}/{path}?{sas}"


def req(path, method="GET", data=None, headers=None):
    ms = {} if S3 else {"x-ms-version": "2021-08-06"}
    r = urllib.request.Request(url(path, method), method=method, data=data, headers={**ms, **(headers or {})})
    return urllib.request.urlopen(r, timeout=min(60, left()))


def hexof(digest):
    algo, _, h = digest.partition(":")
    if algo != "sha256" or len(h) != 64 or set(h) - HEX:
        raise ValueError(f"unsupported digest {digest!r}")
    return h


def refs(blob: bytes):
    """descriptors an index / manifest blob points at (config, layers, manifests)"""
    d = json.loads(blob)
    out = list(d.get("manifests") or []) + list(d.get("layers") or [])
    if d.get("config"):
        out.append(d["config"])
    return out


def get_blob(desc):
    h, size = hexof(desc["digest"]), int(desc["size"])
    dst = os.path.join(root, "blobs", "sha256", h)
    if os.path.isfile(dst):
        return dst, 0
    tmp = f"{dst}.part{os.getpid()}"
    sha, n = hashlib.sha256(), 0
    with req(f"buildkit/blobs/sha256/{h}") as r, open(tmp, "wb") as f:
        while True:
            if time.time() > deadline:
                raise TimeoutError("budget spent")
            b = r.read(1 << 20)
            if not b:
                break
            sha.update(b); f.write(b); n += len(b)
    if n != size or sha.hexdigest() != h:
        os.unlink(tmp)
        raise ValueError(f"blob {h[:12]} failed verification (size {n}/{size})")
    os.replace(tmp, dst)
    return dst, n


def restore():
    os.makedirs(os.path.join(root, "blobs", "sha256"), exist_ok=True)
    try:
        with req(f"buildkit/index/{name}.json") as r:
            index = r.read(1 << 20)
    except urllib.error.HTTPError as e:
        log("no index (miss)" if e.code == 404 else f"index http={e.code}: no cache")
        return
    t0, total, seen, todo = time.time(), 0, set(), refs(index)
    with ThreadPoolExecutor(8) as ex:
        while todo:
            batch = list({d["digest"]: d for d in todo if d["digest"] not in seen}.values())   # one worker per blob: a repeated digest would share its temp file
            seen |= {d["digest"] for d in batch}
            total += sum(int(d["size"]) for d in batch)
            if total > max_bytes:
                raise ValueError(f"cache larger than TT_CACHE_BUILDKIT_MAX_BYTES ({total} bytes)")
            free = shutil.disk_usage(root).free
            if sum(int(d["size"]) for d in batch) + reserve > free:    # the build itself needs the disk more than the cache
                raise ValueError(f"not enough disk: {total / 2**30:.1f} GiB cache, {free / 2**30:.1f} GiB free, "
                                 f"{reserve / 2**30:.0f} GiB kept for the build (TT_CACHE_BUILDKIT_DISK_RESERVE)")
            todo = []
            for d, (path, _) in zip(batch, ex.map(get_blob, batch)):
                if d.get("mediaType") in JSON_TYPES:
                    with open(path, "rb") as f:
                        todo += refs(f.read())
    with open(os.path.join(root, "oci-layout"), "w") as f:
        f.write('{"imageLayoutVersion":"1.0.0"}')
    with open(os.path.join(root, "index.json"), "wb") as f:       # last: an index only with every blob it names
        f.write(index)
    log(f"hit: {len(seen)} blobs, {total / 2**20:.0f} MiB in {time.time() - t0:.1f}s")


def exists(h):
    try:
        with req(f"buildkit/blobs/sha256/{h}", method="HEAD"):
            return True
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return False
        raise


def put(path, blobpath, size):
    for wait in (1, 2, 4, 0):
        try:
            with open(path, "rb") as f:
                req(blobpath, method="PUT", data=f, headers={**({} if S3 else {"x-ms-blob-type": "BlockBlob"}),
                                                             "Content-Length": str(size), "Content-Type": "application/octet-stream"}).close()
            return
        except urllib.error.HTTPError as e:       # R2 takes one write per second of an object: another job is storing the same layer
            if e.code != 429 or not wait or time.time() + wait > deadline:
                raise
            time.sleep(wait)


def save():
    with open(os.path.join(root, "index.json"), "rb") as f:
        index = f.read()
    blobs, todo = {}, refs(index)
    while todo:
        d = todo.pop()
        h = hexof(d["digest"])
        if h in blobs:
            continue
        p = os.path.join(root, "blobs", "sha256", h)
        if not os.path.isfile(p) or os.path.getsize(p) != int(d["size"]):
            raise ValueError(f"local blob {h[:12]} missing or truncated: index not saved")
        blobs[h] = (p, int(d["size"]))
        if d.get("mediaType") in JSON_TYPES:
            with open(p, "rb") as f:
                todo += refs(f.read())
    total = sum(s for _, s in blobs.values())
    if total > max_bytes:
        raise ValueError(f"cache larger than TT_CACHE_BUILDKIT_MAX_BYTES ({total} bytes): not saved")
    t0 = time.time()
    with ThreadPoolExecutor(8) as ex:
        missing = [h for h, e in zip(blobs, ex.map(exists, blobs)) if not e]
        list(ex.map(lambda h: put(blobs[h][0], f"buildkit/blobs/sha256/{h}", blobs[h][1]), missing))
    up = sum(blobs[h][1] for h in missing)
    put_index = os.path.join(root, "index.json")
    put(put_index, f"buildkit/index/{name}.json", os.path.getsize(put_index))
    log(f"saved: {len(missing)}/{len(blobs)} blobs uploaded ({up / 2**20:.0f} of {total / 2**20:.0f} MiB) in {time.time() - t0:.1f}s")


try:
    restore() if mode == "restore" else save()
except Exception as e:                                   # fail-soft; the message never carries the SAS (paths only)
    msg = str(e).replace(sas, "<sas>") if sas else str(e)
    log(f"failed ({type(e).__name__}: {msg[:200]}): {'no cache' if mode == 'restore' else 'not saved'}")
    if mode == "restore":
        try:
            os.unlink(os.path.join(root, "index.json"))
        except OSError:
            pass
PY
