# Cache scripts

[bin/tt-cache](../bin/tt-cache) coordinates these scripts. See the [README](README.md) for blob
prefixes, credentials and usage on Azure Blob and S3. Start with [lib.sh](lib.sh) for shared access checks,
timeouts and failure handling.

| Layer | Entry points |
| --- | --- |
| Turborepo HTTP cache | [turbo-server.sh](turbo-server.sh) starts and stops the sidecar. [turbo-reader.py](turbo-reader.py) takes its place, read-only, where Docker cannot run. |
| pnpm, uv and NuGet | [restore-stores.sh](restore-stores.sh) selects stores. [store.sh](store.sh) restores, saves and benchmarks them. |
| Rust and container builds | [sccache.env.sh](sccache.env.sh) and [buildkit.sh](buildkit.sh) configure the native caches. [sccache-wrap/sccache](sccache-wrap/sccache) decides which Rust compiles may be shared between folders: when it cannot tell, it must say no. |
| .NET | [dncache.env.sh](dncache.env.sh) configures access. [dncache-save.sh](dncache-save.sh) uploads approved entries. See the [compiler guide](../tt-dotnet/AGENTS.md). |

Use `tt-cache/test/e2e.sh store` for a focused run against the [local mock](test/mock-blob.py);
`TT_CACHE_E2E_BACKEND=s3` runs the same scope on its [S3 half](test/mock_s3.py), `r2` on that with Cloudflare R2's limits. Run all three after a change to storage access.
Other scopes are `nuget` (the fixed NuGet store path, needs SDK 10 through mise), `timeouts`, `sidecar`, `reader` (the sidecar's replacement, needs no Docker), `sccache`, `buildkit`, `infra`, `dotnet` and `all`.
The sidecar tests need Docker and the pinned image. Keep tests off live storage.
`TT_CACHE_E2E_DOTNET_PART=1/4` runs one of four parts of the `dotnet` scope.
[CI](../.github/workflows/tt-tests.yml) runs the scopes on every push, and the long `dotnet` scope [on pull requests and `main`](../.github/workflows/tt-dotnet-tests.yml). It fails when a test is skipped.
