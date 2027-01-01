# Cache scripts

The caches of tt-cache, their tests and the scripts around them. [`tt-cache run`](../crates/tt-cache/src/run.rs) puts the caches together. See the [README](README.md) for blob
prefixes, credentials and usage on Azure Blob and S3. [lib.sh](lib.sh) is only for
[login.sh](login.sh), [s3-check.sh](s3-check.sh) and the scripts in `infra/`: no cache uses it.

| Layer | Entry points |
| --- | --- |
| Turborepo HTTP cache | [The cache service](../crates/AGENTS.md), a Rust program. A run starts and stops it. |
| pnpm, uv and NuGet | `tt-cache store`, in [the Rust program](../crates/AGENTS.md). A run restores and saves all stores at once. |
| Rust builds | `tt-cache sccache`, in [the Rust program](../crates/AGENTS.md), starts sccache on the cache service. [sccache-wrap/sccache](sccache-wrap/sccache) decides which Rust compiles may be shared between folders: when it cannot tell, it must say no. |
| .NET | [The cache service](../crates/AGENTS.md) hands out entries. `tt-cache dotnet save` uploads approved ones. See the [compiler guide](../tt-dotnet/AGENTS.md). |

Build the Rust program first, then use `tt-cache/test/e2e.sh store` for a focused run against the [local mock](test/mock-blob.py);
`TT_CACHE_E2E_BACKEND=s3` runs the same scope on its [S3 half](test/mock_s3.py), `r2` on that with Cloudflare R2's limits. Run all three after a change to storage access.
Other scopes are `nuget` (the fixed NuGet store path, needs SDK 10 through mise), `service` and `timeouts` (the cache service), `sccache`, `mise` (needs mise), `run` (`tt-cache run` as a whole), `monorepo` (the mock monorepo in every language), `buildkit`, `infra`, `dotnet` and `all`.
Keep tests off live storage.
`TT_CACHE_E2E_DOTNET_PART=1/4` runs one of four parts of the `dotnet` scope.
[CI](../.github/workflows/tt-tests.yml) runs the scopes on every push, and the long `dotnet` scope [on pull requests and `main`](../.github/workflows/tt-dotnet-tests.yml). It fails when a test is skipped,
and [reuses a result](../ci/AGENTS.md) while nothing the suite reads has changed.
[On a Mac](../.github/workflows/tt-macos-tests.yml) it runs `service`, `sccache`, `mise`, `run` and `monorepo`, for pull requests and on `main`. Scripts must work with bash 3.2 and BSD tools.
