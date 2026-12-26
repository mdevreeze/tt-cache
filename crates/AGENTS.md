# The Rust program

It replaces the scripts step by step ([decision](../docs/decisions.md)). So far it has the cache service with doors for Turborepo, sccache and the .NET
compile cache, the package stores of pnpm, uv and NuGet, the layer cache of Docker builds, and the summary of a run. [bin/tt-cache](../bin/tt-cache) still plans and runs,
and calls it.

| Crate | Job |
| --- | --- |
| [tt-cache](tt-cache/src/main.rs) | The command. The only crate that reads the environment, and the one that turns a cache failure into a warning. |
| [tt-cache-run](tt-cache-run/src/lib.rs) | A run of the build. So far its summary, from the files that the run left in `.turboturbo/`. |
| [tt-cache-service](tt-cache-service/src/lib.rs) | The service of one run. `turbo.rs` speaks Turborepo's protocol, `dotnet.rs` serves the MSBuild task, `sccache.rs` the sccache server. What every door needs is in `door.rs`, `shared.rs`, `checked.rs` and `spool.rs`. |
| [tt-cache-stores](tt-cache-stores/src/lib.rs) | The package stores: keys, archives, and the proof that a store was made by this job. |
| [tt-cache-layers](tt-cache-layers/src/lib.rs) | The layers of Docker images, in the folder layout that BuildKit reads and writes. |
| [tt-cache-storage](tt-cache-storage/src/lib.rs) | Azure Blob and S3. The only crate that talks to the shared storage. |
| [tt-cache-model](tt-cache-model/src/lib.rs) | Checked names, digests and secrets. No IO. |

- An upload needs a `Writer`, and only `Writer::for_trusted_ci` makes one. Do not add another way.
- Never log a URL to the storage: it has the credential. `StorageError` and `Event` cannot hold one.
- A change to the text in `manifest.rs` makes every saved package store useless. Its test has the key that must stay.
- Every door has its own token. A build process never gets one that can upload.
- A new tool gets a door of its own in `tt-cache-service` and a constructor in `ObjectName`.
- The native library of the .NET cache stays in [tt-dotnet/native](../tt-dotnet/native/): its sources are in every .NET cache key.

In this folder run `cargo test --locked` and `cargo clippy --all-targets --locked -- -D warnings`. After `cargo build --release --locked`, run the scopes
`store`, `nuget`, `buildkit`, `service`, `sccache` and `timeouts` of `tt-cache/test/e2e.sh` from the repository root, on `azure`, `s3` and `r2`.
