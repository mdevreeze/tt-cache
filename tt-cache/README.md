# tt-cache

Cache layers on Azure Blob or on [S3](#s3), such as Cloudflare R2, with a 14-day expiry. Names, checks and writer rules are the same on both; where the text below says SAS, S3 has an access key.
Every script is **fail-soft**: unreachable storage, missing/expired/read-only SAS => log and continue (exit 0).

| Layer | Script | Blob prefix |
|---|---|---|
| Turbo remote cache | the cache service, `tt-cache service start\|stop` (Rust, [crates/](../crates/)): a process of its own on a random loopback port | `turbo/<hash>` |
| Rust compiles | sccache through the cache service, `tt-cache sccache start\|stop` (sccache pinned **0.21.0**; `install-sccache.sh` = sha256-verified download) | `sccache/` |
| pnpm / uv / nuget stores | `tt-cache store restore\|save\|bench <tool> <lockfile...>` (Rust, [crates/](../crates/)) | `<tool>/<key>.tar.zst` |
| pnpm's note that it checked a lockfile | `tt-cache run`, in CI (Rust, [crates/](../crates/)) | `lockfiles/<key>.jsonl` |
| tools installed by mise | [`tt-cache run`, `tt-cache mise install`](#tools-of-mise) (Rust, [crates/](../crates/)) | `mise/<key>.tar.zst` |
| .NET compile outputs (solution mode, per project/TFM) | reads through the cache service, `tt-cache dotnet save` (CI writer upload); MSBuild side: `crates/tt-cache-dotnet` + `tt-dotnet/TtCompileCache.cs` | `dotnet/<key>.zip` |

The lifecycle rule (`infra/azure/setup.sh`) matches `prefixMatch: cache/`, i.e. every blob in the container: all prefixes above expire
after 14 days. Details of the .NET compile cache: [docs/reference.md](../docs/reference.md#net-solution-builds).

## Storage settings

The same names work for every provider:

| Variable | Meaning |
|---|---|
| `TT_CACHE_STORAGE_URL` | the address with the bucket or container behind it, such as `https://<account id>.r2.cloudflarestorage.com/<bucket>`, `https://s3.<region>.amazonaws.com/<bucket>` or `https://<account>.blob.core.windows.net/<container>`. Without it, builds use local caches |
| `TT_CACHE_STORAGE_KEY_ID`, `TT_CACHE_STORAGE_KEY_SECRET` | the key that may write, for trusted CI. Azure has no key ID: the secret is the SAS |
| `TT_CACHE_STORAGE_READ_KEY_ID`, `TT_CACHE_STORAGE_READ_KEY_SECRET` | the key that may only read. A run without the right to write needs it |
| `TT_CACHE_STORAGE_KEY_TOKEN`, `TT_CACHE_STORAGE_KEY_EXPIRES`, and the same with `READ_KEY` | the session token and the end of a temporary AWS key |
| `TT_CACHE_STORAGE_REGION` | the region, when the address does not show it. The default is `auto` on R2 and `us-east-1` elsewhere |
| `TT_CACHE_STORAGE_PROVIDER` | `azure` or `s3`, for an emulator or proxy. Otherwise a `*.blob.core.windows.net` address is Azure and every other one S3 |
| `TT_CACHE_STORAGE_FILE` | a file with any of these settings, one `NAME=value` per line (`~/.config/turboturbo/storage`). `tt-cache login` writes it for developers. The environment wins, and a file for another address does not count |

**Writes need `TT_CACHE_WRITE=1` (or [`protected`](#only-protected-branches-write)), a trusted CI run _and_ the write key**, for every cache. Never commit a key. A bad setting or no key means local caches, never
another storage.

### Only protected branches write

With `TT_CACHE_WRITE=1`, every branch of the repository writes, and so do its pull requests. `TT_CACHE_WRITE=protected` (`write: protected` in the GitHub Action)
leaves that to protected branches. All other runs only read.

| Where | Writes |
|---|---|
| GitHub Actions: a push, a schedule or a manual run, on a branch with a protection rule or a ruleset | yes |
| GitHub Actions: other branches, pull requests, merge queues, tags, and other events such as `workflow_run` | no |
| Azure Pipelines, which does not tell a job whether its branch is protected | no |

- **Give CI the read-only key too** (`read-key-id` and `read-key-secret` in the action). Without it, the runs that may not write get no results of tasks from the cache either.
- **A ruleset for all branches protects all branches**, so then they all write.
- **`main` builds more itself**, because pull requests no longer leave their results for it.
- **It prevents accidents, not attacks.** Who can push a branch can also change its workflow and take the write key. To stop that, keep the key itself from other
  branches. On GitHub, make an [environment](https://docs.github.com/en/actions/reference/workflows-and-actions/deployments-and-environments) `cache` that only `main` may use, keep
  the write key only there, and the read-only key in the secrets of the repository. Private repositories need a paid plan for this.
  ```yaml
  environment: ${{ github.ref == 'refs/heads/main' && 'cache' || '' }}      # of the job
  ```
  On Azure Pipelines, put the write key in a variable group with a [branch control check](https://learn.microsoft.com/en-us/azure/devops/pipelines/process/approvals), and
  use that group, with `TT_CACHE_WRITE=1`, only in a stage for `main`.

## Azure configuration

- For provisioning, set `TT_CACHE_SUBSCRIPTION` and `TT_CACHE_ACCOUNT`. The setup script also needs `TT_CACHE_RESOURCE_GROUP`. Use `TT_CACHE_CONTAINER` if provisioning a custom container.

## Tokens
- CI / admin: `infra/azure/mint-tokens.sh <dir> [--days N] [--publish] [--dry-run]` writes `ci.sas` (racwl) and `dev.sas` (rl), mode 600.
  To publish, set `TT_CACHE_KV` and `TT_CACHE_GH_REPOS` (a space-separated list of `owner/repo` names). `--publish` stores both tokens in Key Vault
  (`tt-cache-sas-rw` and `tt-cache-sas-ro`) and sets the secret `TT_CACHE_STORAGE_KEY_SECRET` on those repositories using `gh`. `--dry-run` prints the planned steps.
- Developers: Set `TT_CACHE_KV` and `TT_CACHE_SUBSCRIPTION_NAME` (name or ID). `tt-cache login <address>` uses your `az login` to read `tt-cache-sas-ro`
  and writes `~/.config/turboturbo/storage` (mode 600).
- Use a token file: `export TT_CACHE_STORAGE_KEY_SECRET=$(cat <dir>/ci.sas)`.
- No script ever puts the SAS on a command line (curl gets its URL from a stdin config) and all scripts switch xtrace off while handling it.

## S3
A server other than AWS and R2 must honour `If-None-Match: *` on uploads.

- **Setup on R2**: see [Cloudflare R2](#cloudflare-r2) below.
- **Setup on AWS** (once, needs AWS admin rights): `TT_CACHE_STORAGE_URL=https://s3.<region>.amazonaws.com/<bucket> infra/aws/setup.sh` creates the bucket, blocks public access and
  sets the 14-day expiry. `setup.sh policy reader|writer` prints the two IAM policies; attaching them is up to you.
- **Who may write.** A SAS shows its permissions (`sp=`); an access key does not, so the name of its setting says it: `KEY` or `READ_KEY`. A job that does
  not write never hands the write key to the Turbo server. Otherwise the rules are Azure's: `TT_CACHE_WRITE=1` and a trusted CI run. **IAM enforces it**: give
  developers the reader policy only, and the writer policy only to a role that trusted CI alone can assume (GitHub OIDC: a trust condition on `sub` such as
  `repo:<owner>/<repo>:ref:refs/heads/main`).
- **CI with a role login** (`aws-actions/configure-aws-credentials`): tt-cache does not read the job's `AWS_*` variables, which may be keys for other work. Pass them on:
  ```yaml
  TT_CACHE_STORAGE_KEY_ID: ${{ env.AWS_ACCESS_KEY_ID }}          # a role that only reads: TT_CACHE_STORAGE_READ_KEY_ID, and so on
  TT_CACHE_STORAGE_KEY_SECRET: ${{ env.AWS_SECRET_ACCESS_KEY }}
  TT_CACHE_STORAGE_KEY_TOKEN: ${{ env.AWS_SESSION_TOKEN }}
  ```
- **Developers**: `tt-cache login <address>` exports an AWS profile (`turboturbo-cache-ro`, or `--profile <name>`; AWS CLI v2)
  and refuses keys that may write. SSO and role keys expire within hours; the caches are then local until the next login.
- **Check a bucket**: `tt-cache check-storage` ([s3-check.sh](s3-check.sh)) tries every kind of request the caches send, with the write key and the read-only key, and says
  what fails. It writes a few objects under `access-check/` and deletes them.
- **How**: each request is presigned for one object and 15 minutes ([s3sign.py](s3sign.py), needs `python3`); the POSTs of a multipart upload are
  signed in headers. Large uploads are multipart; the
  object appears only on completion, with `If-None-Match: *`. The build's own `AWS_*` stay as they are.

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
3. Settings, for CI and developers: `TT_CACHE_STORAGE_URL=https://<account id>.r2.cloudflarestorage.com/<bucket>` (`<account id>.eu.r2...` for an EU bucket).
4. Check it with both keys in the four `TT_CACHE_STORAGE_*KEY*` variables: `tt-cache check-storage`
5. CI: the [GitHub Action](../README.md#in-github-actions) takes both keys as inputs. Elsewhere, put the write key in the secrets `TT_CACHE_STORAGE_KEY_ID` and `TT_CACHE_STORAGE_KEY_SECRET` of trusted jobs only, and the read-only key in
   `TT_CACHE_STORAGE_READ_KEY_ID` and `TT_CACHE_STORAGE_READ_KEY_SECRET`. R2 keys do not expire by themselves unless you give the token an end date.
6. Developers: `tt-cache login <address>` asks for the read-only key, refuses one that may write, and stores it. No AWS CLI is needed.

## Usage
```sh
tt-cache login                                                # once; CI: the settings above + TT_CACHE_WRITE=1
service=crates/target/release/tt-cache                        # in the install package: libexec/tt-cache
eval "$($service service start)"                              # exports TURBO_API/TOKEN/TEAM/CACHE/timeouts + TT_CACHE_TURBO_NAME
eval "$(bin/tt-cache sccache start)"                          # after the service: takes its sccache token out of this environment again
eval "$(bin/tt-cache store restore pnpm pnpm-lock.yaml)"      # exports npm_config_store_dir and pnpm_config_store_dir / UV_CACHE_DIR / NUGET_PACKAGES
eval "$(bin/tt-cache store restore uv   py/analytics/uv.lock)"
eval "$(bin/tt-cache store restore nuget dotnet/App/packages.lock.json dotnet/Lib/packages.lock.json)"
# ... build ...   (CI only, see "Saving off the critical path"; save from this same environment)
bin/tt-cache sccache stop                                     # before the service, which its uploads need
$service service stop
```

### turbo
- [The cache service](../crates/) serves turbo on loopback, on Azure and on S3, without Docker. It alone holds the storage credential, which
  it gets over a pipe, so the credential is in no command line and not in its environment. Every start has its own port and token.
- **It is not in the checkout as a binary.** The [install package](../tt-dotnet/packaging/README.md) has it. In a checkout, build it once with
  `cargo build --release --locked --manifest-path crates/Cargo.toml`. Without it, no command works.
- It is a *writer* only when `TT_CACHE_WRITE=1`, the run is trusted CI and the credential may write. Otherwise it takes the read-only credential, or
  does not start when there is none, prints `TURBO_CACHE=remote:r,local:rw` and answers an upload with 403. Do not pass `--cache=` on the turbo
  command line (it overrides the env var).
- An upload waits in a private file until it is complete, then goes to the storage with its SHA-256. A download is checked against it: the last
  part is held back until the checksum is right, so turbo never gets a damaged artifact whole. Artifacts from before the service have no checksum and are passed on as they are.
- Limit per artifact: `TT_CACHE_REMOTE_BODY_LIMIT` (bytes, default 2 GiB).
- The .NET compile cache reads through the same service, at `/dotnet/<key>`, with a token of its own that cannot upload and cannot reach turbo's artifacts.
  A build process runs the code of the projects it builds, so it gets no storage key. New entries are uploaded after the build, by
  `tt-cache dotnet save`, and only those that the output secret scan passes.
- sccache reads and writes through the same service, at `/sccache/`, as WebDAV. Its token goes to the sccache server that `tt-cache sccache start` starts for
  this run, on a private socket, and not to the build: code that a build runs cannot upload an entry of its own. The build has no storage key either.
  When the service is not there, sccache uses its local disk cache.
- Keep secrets out of turbo's hash/artifacts: `.env*` must be neither an input nor an output. In `turbo.json`:
  `"globalDependencies": []` (do not list `.env*`), per task `"inputs": ["$TURBO_DEFAULT$", "!.env*", "!**/.env*"]` and
  `"outputs": ["dist/**", "!**/.env*", "!**/*.pem", "!**/*.key"]`; pass env via `env`/`passThroughEnv`, never by globbing the file.
  The turbo remote cache is **developer-readable**: anything a task output glob matches is published.

### Mid-build outage — timeouts, breaker, measured worst case
- `tt-cache store`: connect timeout 5 s, transfers abort when slower than 100 KB/s for 8 s (`TT_CACHE_SPEED_*`). **Circuit breaker**: the first outage-like failure (000/5xx/401/403/429) writes `remote-down` in the job temp dir
  (`$RUNNER_TEMP/tt-cache`, else `$TMPDIR/tt-cache-$UID`; expires after 600 s); all later cache calls in the job skip the remote at once
  (measured: first failing call 5.1 s, second **0.02 s**; a stalled download aborted after 4 s with `TT_CACHE_SPEED_TIME=4`).
- The cache service: connect timeout 5 s, 10 s without a byte ends a transfer, and one probe (at most 5 s, `TT_CACHE_PROBE_TIME`) before it starts.
- turbo has no breaker of its own, and ONE request timeout per run that covers a whole download. tt-cache sizes it: `tt-cache run` asks the
  service for the sizes of the planned artifacts (`service sizes`, one deadline for all) and sets 3 s + largest planned hit / 4 MiB/s (cap 600; only lookups or small
  hits => 3 s); uploads (writer only) 15 s + max(largest hit, 1 GiB hint) / 4 MiB/s. Fixed overrides: `TT_CACHE_REMOTE_CACHE_TIMEOUT`,
  `TT_CACHE_REMOTE_CACHE_UPLOAD_TIMEOUT`. Slower transfers fail and the task builds (fail-soft). Lower than ~2 s turns
  hits of large artifacts into misses (40 MB artifact: 1 s => miss, 2 s => hit in 2.1 s on this link).
- After two failures in a row, of requests or of the probe it sends every 3 s (`TT_CACHE_WATCHDOG_INTERVAL`; `TT_CACHE_TURBO_WATCHDOG=0` turns the
  probe off), the service opens the breaker and stops asking the storage. It keeps running and answers every lookup with a miss at once, so turbo
  builds and goes on with its local cache. Later starts in the job start nothing.

## Package stores: `tt-cache store`
- **Key** = first 32 hex of sha256 over a framed manifest + `-<os>-<arch>`. Manifest lines (values in Base64): `lock <repo-relative path> <sha256>`
  (sorted), toolchain `rt node|pnpm` / `rt uv|python` / `rt dotnet-sdk` (real versions), `os`, `arch`, allowlisted env
  (`TT_CACHE_SALT`, `UV_PYTHON_PREFERENCE`, `UV_COMPILE_BYTECODE`, `npm_config_node_linker`, `pnpm_config_node_linker`, `PNPM_NODE_LINKER`). A missing runtime => **skip**
  (no fallback key). Keys containing `$HOME` or the user name are refused. `TT_CACHE_DEBUG=1` prints the manifest.
- **Save** (CI): needs `TT_CACHE_WRITE=1` and `sp` containing `w` (RO SAS is rejected *before* packing). Only allowlisted subtrees are archived
  (pnpm: `files index index.db links`; uv: `archive-v* wheels-v* simple-v* built-wheels-v*`; nuget: all non-dot package dirs) and never `/`, `$HOME`,
  the repo root or cwd. Excluded by name anywhere: `.env`, `.env.*`, `*.env`, `.npmrc`, `.yarnrc*`, `nuget.config`, `.netrc`, `.pypirc`, `pip.conf`,
  `.git-credentials`, `credentials*`, `id_rsa*`/`id_ed25519*`, `*.p12|pfx|jks|keystore`, `.aws/.azure/.ssh/.gnupg`, absolute symlinks, and
  `*.pem`/`*.key` that contain a private key. **Residual risk**: package contents are archived as-is, so packages from *private* registries end up
  in a dev-readable container; pnpm's store is content-addressed (file names are hashes), so name filters cannot help there.
  Use it only for public-registry dependencies, or keep private feeds out of the CI store dir.
- **Restore**: HEAD -> download (parallel ranged, 8 parts, above 8 MB) -> verify size and `sha256` (blob metadata set at upload; a blob without it is
  rejected) -> unpack into a sibling staging dir, which refuses absolute and `..` paths, hardlinks, devices and fifos -> make the symlinks, last
  and only when every one resolves inside -> atomic rename into place. A folder that already has content is left alone.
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
  `bin/tt-cache store save pnpm pnpm-lock.yaml & bin/tt-cache store save uv ... & wait` after the build/test (or as a separate always-run job step).
  Concurrent writers: existence is checked before packing and again just before upload, and the upload uses `If-None-Match: *`; the loser still pays
  one wasted transfer (logged) but can never overwrite. Large archives use parallel Put Block + Put Block List (blob appears atomically).
- **Bench**: `tt-cache store bench <tool> <lockfile...>` (needs a saved blob): restores into an empty dir, installs from it, then runs a fresh
  install with empty caches, prints both and writes `.tt-cache/bench.json`. Fixture, this machine (fast registry link, tiny stores):
  pnpm restore 1.7 s + install 0.08 s vs fresh 0.8 s; uv 1.5 s + 0.45 s vs 0.67 s; nuget 0.44 s + 1.1 s vs 1.4 s. **For this fixture the store
  caches do not beat a fresh install**; they pay off only for big or slow-registry dependency sets. Decide per repo with `bench`.
- Timings: `.tt-cache/timings/<tool>.json` (`download_ms`, `extract_ms`, `bytes`, `hit`, `status`), `<tool>.save.json`.

## Tools of mise

With a `mise.lock` next to the `mise.toml` in the root of the repository, `tt-cache run` and `tt-cache verify` install the tools of that `mise.toml` that are missing, and build with
them. The tools go to the usual folders of [mise](https://mise.jdx.dev). The run also has what `[env]` in `mise.toml` sets, but a task sees only the variables that it always sees.

- **Tools that mise compiles come from the shared cache** when it has them. mise installs the rest: a tool that it only downloads is there about as fast without a cache.
- **The GitHub Action** installs mise first when it is not there. The write key of the action also uploads compiled tools. Later steps find the tools through mise's shims.
- **Not installed** are the tools of your own configuration of mise, and those with `lazy = true`.
- **A tool that cannot be installed fails the run.** `TT_CACHE_MISE=0` turns all of this off: the build then has the tools in the `PATH`. So it does, with a message, where mise is
  not installed or does not trust the `mise.toml` (`mise trust`).

`tt-cache mise install` does the same without a build, in place of `mise install`: for other jobs, or to have the tools in your shell. It installs all tools, also those of your own configuration.
With `TT_CACHE_WRITE=1` and the write key it uploads, too.

- **What is cached:** `cargo:` and `go:` tools, `gem:` tools, and Ruby when mise has no compiled one for the platform.
- **Not compiling is better still.** With `cargo.binstall_native = true` under `[settings]` in `mise.toml`, mise downloads a `cargo:` tool when its authors publish it compiled, and compiles
  it only when they do not. The cache takes both.
- **Every tool is an entry of its own.** Its key is its entry in `mise.lock` for this platform, its options in `mise.toml`, the settings of mise for its backend,
  the Linux distribution and the compiler flags. A new version of one tool leaves the others in the cache.
- **`mise.lock` decides.** When there is one, mise runs with `--locked`, as mise's own GitHub Action does. A tool without an entry is not cached.
- **Trusted CI uploads** (`TT_CACHE_WRITE=1` and the write key) what mise installed in that very run. The install gets no key to the storage.
- **The folder of mise** counts only for a tool that has its own path in it, such as Ruby. Such an entry works only where the folder has the same path as in CI.

The log says why a tool that is not a download is not cached. These never are:

| Tool | Why |
| --- | --- |
| `asdf:` and `vfox:` plugins, `cargo:` from Git | what they install can change without a new version |
| `gem:` without `ruby` in `mise.toml` | the version of Ruby counts too |
| a tool with `postinstall`, or a template in its options | it can depend on anything |
| Ruby with a `~/.default-gems` | the gems in it would go to everybody |

- A restored program that misses a library on this computer (`ldd`) is removed, and mise installs the tool.
- A tool from a private repository goes to the shared cache as well: everybody who can read the cache can then read the tool.
- mise trusts a tool that is already there. To compare its files with `mise.lock`, use mise's own
  [`verify_installs`](https://mise.jdx.dev/dev-tools/verify-tools.html): it also checks the tools that come from here.
- `TT_CACHE_RESTORE_BUDGET` (30) and `TT_CACHE_SAVE_BUDGET` (120) are the seconds for all downloads and all uploads. `TT_CACHE_OFF=1` turns the cache off.

## Docker image layers (prefix `buildkit/`)

BuildKit's own `azblob` cache backend authenticates only with an account key or an Entra identity, never with a SAS. `tt-cache layers`
keeps BuildKit's `type=local` cache layout in the shared container instead, synced by content digest:

```bash
name=$(tt-cache layers key <image> <base-ref> [extra words, e.g. BUILD_DATE])   # empty => skip the cache
tt-cache layers restore "$name" "$RUNNER_TEMP/bk-from"    # then: --cache-from type=local,src=$RUNNER_TEMP/bk-from
docker buildx build ... --cache-to type=local,dest=$RUNNER_TEMP/bk-to,mode=max,compression=zstd,ignore-error=true
TT_CACHE_WRITE=1 tt-cache layers save "$name" "$RUNNER_TEMP/bk-to"     # trusted CI + a write SAS only
```

* Blobs `buildkit/blobs/sha256/<hex>` are content-addressed and shared by all images (a base layer is stored once); each restored
  blob is checked against its digest and size. The index `buildkit/index/<name>.json` is uploaded last. A save replaces a stored blob that
  has another size or checksum than its name says.
* The name covers the base image's layers (rootfs diff_ids, linux/amd64), the extra words and `TT_CACHE_SALT`. BuildKit computes
  the real cache keys itself; the name only stops a build whose base changed from downloading a cache it cannot use.
* Fail-soft: a miss, a slow store (`TT_CACHE_BUILDKIT_RESTORE_BUDGET`, 300 s), a bad blob or too little disk (`TT_CACHE_BUILDKIT_DISK_RESERVE`,
  8 GiB kept free) leaves no `index.json`; BuildKit then logs "local cache import ... skipped" and builds. Exit code always 0.
* Writes: the same rule as every tt-cache cache (`TT_CACHE_WRITE=1`, a trusted CI run, a SAS with `w`).

## Notes
- Turbo prefix `turbo/` = Turbo team slug (`TURBO_TEAM=turbo`); the upstream server stores `<team>/<hash>` in the container.
- sccache runs behind [sccache-wrap/sccache](sccache-wrap/sccache), which decides per crate whether its entry may be shared with a checkout and a
  cargo home in other folders. `TT_CACHE_SCCACHE_LOG=<file>` records each decision. See [docs/reference.md](../docs/reference.md#rust-and-javascript-in-other-folders).
- sccache: pinned 0.21.0 only, which is in the install package; other versions are not used. For a tt-cache from its sources, `install-sccache.sh` or
  `TT_CACHE_SCCACHE_AUTO_INSTALL=1` puts the verified build into `~/.cache/tt-cache/bin`.
- `lifecycle`: `infra/azure/setup.sh` merges its rule by name; only a confirmed `ManagementPolicyNotFound` counts as "no policy", any other read error aborts.
