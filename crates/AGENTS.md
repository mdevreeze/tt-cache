# The Rust program

It replaces the scripts step by step ([decision](../docs/decisions.md)). It has `tt-cache run`, the cache service with doors for Turborepo, sccache and the .NET
compile cache, the generator of the task graph, the package stores of pnpm, uv and NuGet, the layer cache of Docker builds, the code that runs one task and stores its outputs, the decisions of a run and its summary.
[bin/tt-cache](../bin/tt-cache) only finds and starts it.

| Crate | Job |
| --- | --- |
| [tt-cache](tt-cache/src/main.rs) | The command. The only crate that reads the environment, and the one that turns a cache failure into a warning. [run.rs](tt-cache/src/run.rs) has the order of a run. |
| [tt-cache-run](tt-cache-run/src/lib.rs) | A run of the build, apart from the caches: the state in `.turboturbo/`, the calls of Turborepo, and the summary. |
| [tt-cache-generate](tt-cache-generate/src/lib.rs) | `tt-cache gen`: finds the projects, and writes the task graph and wrappers. A module for each language, `inputs.rs` for what goes into the keys, `graph.rs` for what tasks need from each other, and `changes.rs` for when the graph is out of date. |
| [tt-cache-plan](tt-cache-plan/src/lib.rs) | What a run may cache: which tasks run uncached (secrets, refused outputs, builds of a developer, documentation includes), and whether the run may write. Which documentation files a Rust project reads (`unread.rs`). Also what the keys need to know about the tools, lockfiles and NuGet settings (`fingerprints.rs`). |
| [tt-cache-stage](tt-cache-stage/src/lib.rs) | One task: which outputs it may replace, what it stores, and the check of what was stored. `task.rs` has the order. `leaks.rs` and `archive.rs` search outputs for secrets. `opened.rs` sees which files a task opens that no key has (Linux only, the rest of the crate does not need it), and `inputs.rs` knows what a key has. |
| [tt-cache-verify](tt-cache-verify/src/lib.rs) | `tt-cache verify`: builds some tasks again in a copy, without the cache, and compares the outputs. |
| [tt-cache-service](tt-cache-service/src/lib.rs) | The service of one run. `turbo.rs` speaks Turborepo's protocol, `dotnet.rs` serves the MSBuild task, `sccache.rs` the sccache server. What every door needs is in `door.rs`, `shared.rs`, `checked.rs` and `spool.rs`. |
| [tt-cache-stores](tt-cache-stores/src/lib.rs) | The package stores: keys, archives, and the proof that a store was made by this job. |
| [tt-cache-mise](tt-cache-mise/src/lib.rs) | Which tools of mise are cached, and under which name: `identity.rs` has what is in a key, `backend.rs` which backends of mise compile. The command is [mise.rs](tt-cache/src/mise.rs). |
| [tt-cache-dotnet](tt-cache-dotnet/src/lib.rs) | What the compile cache of .NET does around a solution build. The cache itself is an MSBuild task in [tt-dotnet](../tt-dotnet/AGENTS.md). |
| [tt-cache-layers](tt-cache-layers/src/lib.rs) | The layers of Docker images, in the folder layout that BuildKit reads and writes. |
| [tt-cache-storage](tt-cache-storage/src/lib.rs) | Azure Blob and S3. The only crate that talks to the shared storage. |
| [tt-cache-model](tt-cache-model/src/lib.rs) | Checked names, digests and secrets. No IO. |

- An upload needs a `Writer`, and only `Writer::for_trusted_ci` makes one. Do not add another way.
- Never log a URL to the storage: it has the credential. `StorageError` and `Event` cannot hold one.
- A change to the text in `manifest.rs` makes every saved package store useless. Its test has the key that must stay.
- Nothing is read from or written to a cache before the checks in `Run::decide`: an install script can leave a secret or make the checkout unclean.
- `tt-cache-stage` reaches files only from a `Dir`, which follows no link: a build can put one anywhere. It removes and replaces only what the `Ledger` proves
  to be tt-cache's own.
- A change in `tt-cache-stage` is a change of every task's key, but not in its tests (`build.rs`). One in `tt-cache-generate` makes every generated
  folder out of date. Regenerate the fixture after it ([tt-gen](../tt-gen/AGENTS.md)).
- Every door has its own token. A build process never gets one that can upload.
- A change in `tt-cache-dotnet` is a change of every key of the .NET compile cache.
- pnpm's note about a checked lockfile (`checked_lockfile.rs` in tt-cache) is only for the exact lockfile. Never turn off the check of pnpm itself.
- A new tool gets a door of its own in `tt-cache-service` and a constructor in `ObjectName`.
- The native library of the .NET cache stays in [tt-dotnet/native](../tt-dotnet/native/): its sources are in every .NET cache key.

In this folder run `cargo test --locked` and `cargo clippy --all-targets --locked -- -D warnings`. After `cargo build --release --locked`, run the scopes
`store`, `nuget`, `buildkit`, `service`, `sccache`, `mise`, `run` and `timeouts` of `tt-cache/test/e2e.sh` from the repository root, on `azure`, `s3` and `r2`.
