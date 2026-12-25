# tt-cache

Cache layers on Azure Blob (the default backend, with container `cache` and 14-day lifecycle expiry) or on
[S3](#s3). Names, checks and writer rules are the same on both; where the text below says SAS, S3 has an access key.
Every script is **fail-soft**: unreachable storage, missing/expired/read-only SAS => log and continue (exit 0).

| Layer | Script | Blob prefix |
|---|---|---|
| Turbo remote cache | `turbo-server.sh start\|stop` (upstream `ducktors/turborepo-remote-cache` 3.0.4 pinned by digest, per-job sidecar on a random loopback port; without Docker `turbo-reader.py`, read-only) | `turbo/<hash>` |
| Rust compiles | `. tt-cache/sccache.env.sh` (sccache pinned **0.21.0**; `install-sccache.sh` = sha256-verified download) | `sccache/` |
| pnpm / uv / nuget stores | `store.sh restore\|save\|bench <tool> <lockfile...>` | `<tool>/<key>.tar.zst` |
| .NET compile outputs (solution mode, per project/TFM) | `dncache.env.sh` (sourced by `bin/tt-cache`), `dncache-save.sh` (CI writer upload); MSBuild side: `tt-gen/dncache.py` + `tt-dotnet/TtCompileCache.cs` | `dotnet/<key>.zip` |

The lifecycle rule (`infra/azure/setup.sh`) matches `prefixMatch: cache/`, i.e. every blob in the container: all prefixes above expire
after 14 days. Details of the .NET compile cache: [docs/reference.md](../docs/reference.md#net-solution-builds).

## Old names

The command was `tt` and its settings started with `TT_` until 2026-12-23. An old setting still works when the new one is not set, with a
warning that names both. The prefix is the only change, except `TT_NO_CACHE` (now `TT_CACHE_OFF`) and `TT_SAVE_BUDGET` (now
`TT_CACHE_BACKGROUND_SAVE_BUDGET`). To move a repository: call `tt-cache` instead of `tt`, run `tt-cache gen`, commit the result, and
change `@tt/` to `@tt-cache/` in Turbo filters. Everything is rebuilt once.

## Azure configuration

- Set `TT_CACHE_AZURE_ACCOUNT` to your storage account name, or `TT_CACHE_AZURE_BLOB_ENDPOINT` to a custom endpoint. Without either, builds use local caches.
- Set `TT_CACHE_AZURE_CONTAINER` if you use a container other than `cache`. For the hosted benchmark, set these values as GitHub repository variables.
- For provisioning, set `TT_CACHE_SUBSCRIPTION` and `TT_CACHE_ACCOUNT`. The setup script also needs `TT_CACHE_RESOURCE_GROUP`. Use `TT_CACHE_CONTAINER` if provisioning a custom container.

## Tokens
- CI / admin: `infra/azure/mint-tokens.sh <dir> [--days N] [--publish] [--dry-run]` writes `ci.sas` (racwl) and `dev.sas` (rl), mode 600.
  To publish, set `TT_CACHE_KV` and `TT_CACHE_GH_REPOS` (a space-separated list of `owner/repo` names). `--publish` stores both tokens in Key Vault
  (`tt-cache-sas-rw` and `tt-cache-sas-ro`) and sets `TT_CACHE_SAS_RW` on those repositories using `gh`. `--dry-run` prints the planned steps.
- Developers: Set `TT_CACHE_KV` and `TT_CACHE_SUBSCRIPTION_NAME` (name or ID). `tt-cache/login.sh` uses your `az login` to read `tt-cache-sas-ro`
  and writes `~/.config/turboturbo/dev.sas` (mode 600).
- Use: `export TT_CACHE_AZURE_SAS_FILE=<file>` (or `TT_CACHE_AZURE_SAS`). **Writes need `TT_CACHE_WRITE=1` _and_ a SAS with `w`** — everywhere (turbo, sccache, store). Never commit tokens.
- No script ever puts the SAS on a command line (curl gets its URL from a stdin config; docker/sccache inherit it via env) and all scripts switch xtrace off while handling it.

## S3
`export TT_CACHE_BACKEND=s3` switches every cache above to a bucket. Nothing falls back to Azure: with a bad setting or no key, tt-cache uses its
local caches.

| Variable | Meaning |
|---|---|
| `TT_CACHE_S3_BUCKET` | the bucket (required) |
| `TT_CACHE_S3_REGION` | its region; else `AWS_REGION`, else `us-east-1`. On R2 always `auto` unless set |
| `TT_CACHE_S3_ENDPOINT` | another S3-compatible server, `http(s)://host[:port]`; it must honour `If-None-Match: *` on uploads |
| `TT_CACHE_S3_CREDENTIALS[_FILE]` | the key, one setting per line: `AWS_ACCESS_KEY_ID=`, `AWS_SECRET_ACCESS_KEY=`, `TT_CACHE_S3_ACCESS=ro` or `rw`, optional `AWS_SESSION_TOKEN=` and `AWS_CREDENTIAL_EXPIRATION=` |
| `TT_CACHE_S3_CREDENTIALS_RO[_FILE]` | the read-only key: for CI jobs that do not write, and for MSBuild, which only reads |
| `TT_CACHE_S3_DEV_FILE` | the developer's key, used when none of the above is set (`~/.config/turboturbo/dev.s3`) |

- **Setup on R2**: see [Cloudflare R2](#cloudflare-r2) below.
- **Setup on AWS** (once, needs AWS admin rights): `TT_CACHE_S3_BUCKET=<b> TT_CACHE_S3_REGION=<r> infra/aws/setup.sh` creates the bucket, blocks public access and
  sets the 14-day expiry. `setup.sh policy reader|writer` prints the two IAM policies; attaching them is up to you.
- **Who may write.** A SAS shows its permissions (`sp=`); an access key does not. Its owner states them in `TT_CACHE_S3_ACCESS`, and a key without
  it counts as write-capable, so a job that does not write never hands it to the Turbo server. Otherwise the rules are Azure's:
  `TT_CACHE_WRITE=1` and a trusted CI run. **IAM enforces it**: give developers the reader policy only, and the writer policy only to a role
  that trusted CI alone can assume (GitHub OIDC: a trust condition on `sub` such as `repo:<owner>/<repo>:ref:refs/heads/main`).
- **CI**: after a role login (`aws-actions/configure-aws-credentials`) the job's `AWS_*` variables are used; set `TT_CACHE_S3_ACCESS=rw` or `ro` next to
  them. Outside CI tt-cache ignores `AWS_*`, because a developer's shell often holds keys for other work.
- **Developers**: `TT_CACHE_BACKEND=s3 TT_CACHE_S3_BUCKET=<b> tt-cache/login.sh` exports the AWS profile `TT_CACHE_S3_PROFILE` (`turboturbo-cache-ro`; AWS CLI v2)
  and refuses keys that may write. SSO and role keys expire within hours; the caches are then local until the next login.
- **Check a bucket**: [s3-check.sh](s3-check.sh) tries every kind of request the caches send, with the write key and the read-only key, and says
  what fails. It writes a few objects under `access-check/` and deletes them.
- **How**: each request is presigned for one object and 15 minutes ([s3sign.py](s3sign.py), needs `python3`); the POSTs of a multipart upload are
  signed in headers. Large uploads are multipart; the
  object appears only on completion, with `If-None-Match: *`. sccache's server alone gets the key; the build's own `AWS_*` stay as they are.

### Cloudflare R2
R2 is the S3 server tt-cache is built to work with first. It differs from AWS in four ways that tt-cache handles: the region is `auto`; POST requests are
signed in headers, because R2 documents presigned URLs for GET, HEAD, PUT and DELETE only; the Turbo server sends no CRC32 with its uploads, which R2
supports in part; and an upload refused with 429 (R2 takes one write per second of an object) is not treated as an outage.

1. Bucket, with the 14-day expiry of the other backends:
   ```sh
   npx wrangler r2 bucket create <bucket>
   npx wrangler r2 bucket lifecycle add <bucket> tt-cache-expire --expire-days 14
   ```
   A new bucket is private. Do not turn on its `r2.dev` address or a custom domain: tt-cache does not use them.
2. Two R2 API tokens in the dashboard (R2, *Manage API tokens*), each limited to this bucket: **Object Read & Write** for trusted CI and
   **Object Read only** for everyone else. Each shows an access key ID and a secret access key. The tokens enforce who may write.
3. Settings, for CI and developers: `TT_CACHE_BACKEND=s3`, `TT_CACHE_S3_BUCKET=<bucket>` and `TT_CACHE_S3_ENDPOINT=https://<account id>.r2.cloudflarestorage.com`
   (`<account id>.eu.r2...` for an EU bucket; the URL with `/<bucket>` behind it works too).
4. Check it, with one file per key (the format of `TT_CACHE_S3_CREDENTIALS` above): `TT_CACHE_S3_CREDENTIALS_FILE=rw TT_CACHE_S3_CREDENTIALS_RO_FILE=ro tt-cache/s3-check.sh`
5. CI: put the write key in the secret `TT_CACHE_S3_CREDENTIALS` of trusted jobs only, with `TT_CACHE_S3_ACCESS=rw`, and the read-only key in
   `TT_CACHE_S3_CREDENTIALS_RO`, with `TT_CACHE_S3_ACCESS=ro`. R2 keys do not expire by themselves unless you give the token an end date.
6. Developers: `tt-cache/login.sh` asks for the read-only key, refuses one that may write, and stores it. No AWS CLI is needed.

## Usage
```sh
export TT_CACHE_AZURE_SAS_FILE=~/.config/turboturbo/dev.sas        # CI: ci.sas + TT_CACHE_WRITE=1
eval "$(tt-cache/turbo-server.sh start)"                      # exports TURBO_API/TOKEN/TEAM/CACHE/timeouts + TT_CACHE_TURBO_NAME
. tt-cache/sccache.env.sh                                     # safe under set -e; always returns 0
eval "$(tt-cache/store.sh restore pnpm pnpm-lock.yaml)"       # exports npm_config_store_dir / UV_CACHE_DIR / NUGET_PACKAGES
eval "$(tt-cache/store.sh restore uv   py/analytics/uv.lock)"
eval "$(tt-cache/store.sh restore nuget dotnet/App/packages.lock.json dotnet/Lib/packages.lock.json)"
# ... build ...   (CI only, see "Saving off the critical path"; save from this same environment)
tt-cache/turbo-server.sh stop
```

### turbo
- The sidecar is a *writer* only when `TT_CACHE_WRITE=1` and the SAS has `w`. Otherwise `start` prints `TURBO_CACHE=remote:r,local:rw`, so turbo
  reads the remote cache but never uploads — even with an RW SAS (verified: RW SAS without the flag => 0 new blobs; control without
  `TURBO_CACHE` => uploads). Do not pass `--cache=` on the turbo command line (it overrides the env var).
- **Without Docker** (no CLI, no daemon, or the image cannot be pulled) `start` serves turbo with [turbo-reader.py](turbo-reader.py), a loopback
  process that needs only python3. It reads the same blobs, on Azure and on S3, and has no code that writes: an upload gets 403. It only ever gets a read-only
  SAS, over a pipe, so the SAS is in no command line and no environment. A trusted CI writer without Docker reads through it too, uploads no turbo artifacts and
  says so. `TT_CACHE_TURBO_SERVER=docker` or `reader` picks one; the default is `auto`. `stop`, the watchdog and the breaker treat both alike.
- Container name, host port (docker-assigned) and `TURBO_TOKEN` are random per `start`; concurrent jobs never collide. `stop` uses `TT_CACHE_TURBO_NAME`.
- Keep secrets out of turbo's hash/artifacts: `.env*` must be neither an input nor an output. In `turbo.json`:
  `"globalDependencies": []` (do not list `.env*`), per task `"inputs": ["$TURBO_DEFAULT$", "!.env*", "!**/.env*"]` and
  `"outputs": ["dist/**", "!**/.env*", "!**/*.pem", "!**/*.key"]`; pass env via `env`/`passThroughEnv`, never by globbing the file.
  The turbo remote cache is **developer-readable**: anything a task output glob matches is published.

### Mid-build outage — timeouts, breaker, measured worst case
- `store.sh`/`sccache.env.sh`/`turbo-server.sh start`: connect timeout 5 s, transfers abort when slower than 100 KB/s for 8 s (`TT_CACHE_SPEED_*`),
  absolute cap 600 s. **Circuit breaker**: the first outage-like failure (000/5xx/401/403/429) writes `remote-down` in the job temp dir
  (`$RUNNER_TEMP/tt-cache`, else `$TMPDIR/tt-cache-$UID`; expires after 600 s); all later cache calls in the job skip the remote at once
  (measured: first failing call 5.1 s, second **0.02 s**; a stalled download aborted after 4 s with `TT_CACHE_SPEED_TIME=4`).
- docker is bounded: `run` 60 s, `rm` 15 s, readiness 10 s, probes 5 s.
- turbo has no breaker of its own, and ONE request timeout per run that covers a whole download. tt-cache sizes it: `tt-cache run` HEADs the
  planned task hashes (`turbo-server.sh sizes`, <= 5 s) and sets 3 s + largest planned hit / 4 MiB/s (cap 600; only lookups or small
  hits => 3 s); uploads (writer only) 15 s + max(largest hit, 1 GiB hint) / 4 MiB/s. Fixed overrides: `TT_CACHE_REMOTE_CACHE_TIMEOUT`,
  `TT_CACHE_REMOTE_CACHE_UPLOAD_TIMEOUT`. Slower transfers fail and the task builds (fail-soft). Lower than ~2 s turns
  hits of large artifacts into misses (40 MB artifact: 1 s => miss, 2 s => hit in 2.1 s on this link). Measured with the account blackholed
  *after* sidecar start (3 independent tasks, 1 at a time): turbo gives up on the remote itself after ~3 tasks — 3 tasks 20.2 s, 11 tasks 20.4 s
  (timeout 1 s: 12.2 s; 5 s: 28.2 s for 3 tasks). A **watchdog** (on by default, `TT_CACHE_TURBO_WATCHDOG=0` to disable) probes every 3 s and
  removes the sidecar after 2 failures, which trips the job breaker and makes turbo's requests fail instantly: 11 tasks 10.4 s.
  **Remaining worst case: ~10 s (watchdog) to ~20 s (without) per `turbo run` invocation**, plus up to the upload timeout (15 s) at the end of
  a writer run.  After the breaker is open, later `turbo-server.sh start` calls in the job start nothing, so later `turbo run`s are local-only at no cost.

## store.sh
- **Key** = first 32 hex of sha256 over a framed manifest + `-<os>-<arch>`. Manifest lines (tab separated): `lock <repo-relative path> <sha256>`
  (sorted), toolchain `rt node|pnpm` / `rt uv|python` / `rt dotnet-sdk` (real versions), `os`, `arch`, allowlisted env
  (`TT_CACHE_SALT`, `UV_PYTHON_PREFERENCE`, `UV_COMPILE_BYTECODE`, `npm_config_node_linker`, `PNPM_NODE_LINKER`). A missing runtime => **skip**
  (no fallback key). Keys containing `$HOME` or the user name are refused. `TT_CACHE_DEBUG=1` prints the manifest.
- **Save** (CI): needs `TT_CACHE_WRITE=1` and `sp` containing `w` (RO SAS is rejected *before* packing). Only allowlisted subtrees are archived
  (pnpm: `files index index.db links`; uv: `archive-v* wheels-v* simple-v* built-wheels-v*`; nuget: all non-dot package dirs) and never `/`, `$HOME`,
  the repo root or cwd. Excluded by name anywhere: `.env`, `.env.*`, `*.env`, `.npmrc`, `.yarnrc*`, `nuget.config`, `.netrc`, `.pypirc`, `pip.conf`,
  `.git-credentials`, `credentials*`, `id_rsa*`/`id_ed25519*`, `*.p12|pfx|jks|keystore`, `.aws/.azure/.ssh/.gnupg`, absolute symlinks, and
  `*.pem`/`*.key` that contain a private key. **Residual risk**: package contents are archived as-is, so packages from *private* registries end up
  in a dev-readable container; pnpm's store is content-addressed (file names are hashes), so name filters cannot help there.
  Use it only for public-registry dependencies, or keep private feeds out of the CI store dir.
- **Restore**: HEAD -> download (parallel ranged, 8 parts, above 8 MB) -> verify size, `sha256` (blob metadata set at upload; a blob without it is
  rejected), `zstd -t`, entry names (no absolute/`..`), hardlink targets, no device/fifo entries -> extract into a sibling staging dir -> every
  symlink must resolve inside the root -> atomic rename into place (an existing store is swapped aside and merged back without clobbering).
  Any failure leaves the live store untouched (tested with a corrupt blob, a missing-metadata blob, a `../` archive and an escaping symlink).
- **NuGet path**: NuGet is restored into `<job dir>/store-nuget/store` (hit or miss), so `NUGET_PACKAGES` is the same in every job and .NET
  compile keys that name the NuGet folder can hit between jobs. The job dir is `TT_CACHE_JOB_DIR`, else `$RUNNER_TEMP/tt-cache`, else
  `${TMPDIR:-/tmp}/tt-cache-<uid>`. tt-cache claims `store-nuget` only with `mkdir`: if it already exists (an earlier run in this job dir, a concurrent
  job, a file or a link) it is left as it is and the restore uses a random `store-nuget.XXXXXX` as before, with a log line and `"path":"private"`
  in `timings/nuget.json`. Saving still needs the restore marker and the same folder identity (see **Save provenance**). On self-hosted agents that keep `/tmp`,
  set `TT_CACHE_JOB_DIR` to the per-job temp folder (Azure Pipelines: `$(Agent.TempDirectory)/tt-cache`). pnpm and uv keep random folders.
- **Save provenance**: each restore writes its own marker in the job dir, named after the key and the exact value it exported
  (`NUGET_PACKAGES`, `UV_CACHE_DIR`, `npm_config_store_dir`), holding key, store dir and the folder identity. `save` reads that variable from
  its own environment and packs only the store whose marker matches it: two restores of one key in one job dir (stable + private NuGet dir,
  run in parallel) each save their own store. No variable, a value no restore of this job exported (also a different spelling, e.g. a
  trailing `/`), or a marker whose key, value or folder identity differs => refused, nothing packed. So `save` must run in the environment
  where the restore output was `eval`ed (`tt-cache run` does this). Markers of older tt-cache versions are not accepted.
- **Saving off the critical path**: packing + upload are CPU/network only and need nothing from the build; run them as a trailing step, e.g.
  `tt-cache/store.sh save pnpm pnpm-lock.yaml & tt-cache/store.sh save uv ... & wait` after the build/test (or as a separate always-run job step).
  Concurrent writers: existence is checked before packing and again just before upload, and the upload uses `If-None-Match: *`; the loser still pays
  one wasted transfer (logged) but can never overwrite. Large archives use parallel Put Block + Put Block List (blob appears atomically).
- **Bench**: `store.sh bench <tool> <lockfile...>` (needs a saved blob): restores into an empty dir, runs the offline install from it, then a fresh
  install with empty caches, prints both and writes `.tt-cache/timings/<tool>.bench.json`. Fixture, this machine (fast registry link, tiny stores):
  pnpm restore 1.7 s + install 0.08 s vs fresh 0.8 s; uv 1.5 s + 0.45 s vs 0.67 s; nuget 0.44 s + 1.1 s vs 1.4 s. **For this fixture the store
  caches do not beat a fresh install**; they pay off only for big or slow-registry dependency sets. Decide per repo with `bench`.
- Timings: `.tt-cache/timings/<tool>.json` (`download_ms`, `extract_ms`, `bytes`, `hit`, `status`), `<tool>.save.json`.

## buildkit.sh (Docker image layer cache, prefix `buildkit/`)

BuildKit's own `azblob` cache backend authenticates only with an account key or an Entra identity, never with a SAS. `buildkit.sh`
keeps BuildKit's `type=local` cache layout in the shared container instead, synced by content digest:

```bash
name=$(tt-cache/buildkit.sh key <image> <base-ref> [extra words, e.g. BUILD_DATE])   # empty => skip the cache
tt-cache/buildkit.sh restore "$name" "$RUNNER_TEMP/bk-from"    # then: --cache-from type=local,src=$RUNNER_TEMP/bk-from
docker buildx build ... --cache-to type=local,dest=$RUNNER_TEMP/bk-to,mode=max,compression=zstd,ignore-error=true
TT_CACHE_WRITE=1 tt-cache/buildkit.sh save "$name" "$RUNNER_TEMP/bk-to"     # trusted CI + a write SAS only
```

* Blobs `buildkit/blobs/sha256/<hex>` are content-addressed and shared by all images (a base layer is stored once); each restored
  blob is checked against its digest and size. The index `buildkit/index/<name>.json` is uploaded last.
* The name covers the base image's layers (rootfs diff_ids, linux/amd64), the extra words and `TT_CACHE_SALT`. BuildKit computes
  the real cache keys itself; the name only stops a build whose base changed from downloading a cache it cannot use.
* Fail-soft: a miss, a slow store (`TT_CACHE_BUILDKIT_RESTORE_BUDGET`, 300 s), a bad blob or too little disk (`TT_CACHE_BUILDKIT_DISK_RESERVE`,
  8 GiB kept free) leaves no `index.json`; BuildKit then logs "local cache import ... skipped" and builds. Exit code always 0.
* Writes: the same rule as every tt-cache cache (`TT_CACHE_WRITE=1`, a trusted CI run, a SAS with `w`).

## Notes
- Turbo prefix `turbo/` = Turbo team slug (`TURBO_TEAM=turbo`); the upstream server stores `<team>/<hash>` in the container.
- Transport for stores is `curl` against the Blob REST API (no azcopy/az needed): hard timeouts, stall detection, parallel ranges.
- sccache runs behind [sccache-wrap/sccache](sccache-wrap/sccache), which decides per crate whether its entry may be shared with a checkout and a
  cargo home in other folders. `TT_CACHE_SCCACHE_LOG=<file>` records each decision. See [docs/reference.md](../docs/reference.md#rust-and-javascript-in-other-folders).
- sccache: pinned 0.21.0 only (`TT_CACHE_SCCACHE_AUTO_INSTALL=1` installs the verified build into `~/.cache/tt-cache/bin`); other versions are not used.
- `lifecycle`: `infra/azure/setup.sh` merges its rule by name; only a confirmed `ManagementPolicyNotFound` counts as "no policy", any other read error aborts.
