# Behavior, settings and limits

What tt-cache promises, the settings that need explaining, and what it does not do. Storage and credentials are in the
[cache README](../tt-cache/README.md), the reasons in the [decision log](decisions.md).

## Contract

- **Keys come from declared inputs**: project files, lockfiles, toolchains, listed environment variables and the `[[link]]` entries in
  `turboturbo.toml`. tt-cache does not prove what a build reads. `tt-cache verify` samples tasks, rebuilds them without a cache and compares.
- **tt-cache does not take over files it did not create.** `.turboturbo/state/created.json` lists its own outputs. Anything else at an output path is
  reported as a `COLLISION`, left or put back as it was, and the task is not cached.
- **Secrets are not cached.** [policy.json](../tt-gen/policy.json) applies to inputs, outputs and archive members. A task that breaks it runs uncached.
- **Tasks run in the real project folder.** Products go to a tool-owned folder where the tool has an option for it (Cargo, MSBuild, uv);
  otherwise the task writes its declared outputs in place.
- **One run at a time per checkout.** `gen`, `run` and `verify` wait for each other.

Reads that no key covers, unless you declare them:

- `include_str!`, `include_bytes!` and `#[path]` of files outside the crate
- hard-coded paths in tests, build scripts, MSBuild targets, analyzers and generators
- environment variables that are not in the language's hashed list
- old files left in an in-place output folder, which are captured with the outputs

## `turboturbo.toml`

`[[link]]` is shown in the [mock monorepo](../fixtures/mock-monorepo/turboturbo.toml). The rest:

```toml
[dotnet]
solution = "All.slnx"        # build the solution as one task, with a compile cache per project
compile_cache = true         # the default
project_cache = false        # experiment, see below

[[public_env]]               # a tracked .env file that holds settings only; without this it makes projects uncached
file = ".env"
reason = "PYTHONPATH for VS Code"

[[override]]                 # a tracked key file (.pem .key .pfx .p12) that may stay out of the key
project = "src/rust/grpc_util"
secrets = "exclude"
reason = "self-signed localhost test certificate"
```

The content of a `public_env` file goes into every project's key. tt-cache refuses the entry if the file looks like it holds a credential, but
that check can miss one: read the file first.

## .NET solution builds

A solution is one Turborepo task. When it misses, `dotnet build` runs and each C# project restores its compiler outputs if the compiler's inputs
match. The summary counts hits and gives a reason for every uncached project. Linux only. Other languages compile as usual.

**Not cached:** a project without `Deterministic`, with `ErrorLog`, `EmitCompilerGeneratedFiles`, a compiler response file, its own
`CoreCompile` or a custom compiler, and one that writes documentation from `<include>` comments. `<TtCompileCache>false</TtCompileCache>` opts a project out.

**On a hit**, compiler warnings are not shown again.

### Local builds

Outside CI, when an earlier build is on disk, tt-cache keeps `bin/` and `obj/` and lets MSBuild skip what is up to date. It uses the cache only
where MSBuild would compile. Such a run is not stored as a task result, and nothing is uploaded. MSBuild processes are reused as in a plain
build. `TT_CACHE_DEV=0` turns this off; delete `bin/` first if a plain build made it.

**Error `TT1001`**: a local build would overwrite a compiler output that git tracks. Write the file to an ignored path, stop tracking it, or
update it on purpose with a plain `dotnet build -c Release`.

### Other checkout folders

An entry works in any folder if the compiler's output cannot depend on the folder. The summary names the reason for the others
(`reusable only at this checkout path`). Common ones are an analyzer that does not come with .NET, Razor files and `[CallerFilePath]`.
One analyzer added to every project, such as StyleCop, therefore stops all sharing between folders. Two ways around it:

- one task per project, the default without `[dotnet] solution`
- the same checkout and NuGet folder as CI. A mount does it without root on the host; the mount point must exist, and
  `NUGET_PACKAGES` must be spelled as in CI:

  ```sh
  unshare --user --map-root-user --mount bash -c '
    mount --bind "$PWD" /home/runner/work/app/app && cd /home/runner/work/app/app &&
    NUGET_PACKAGES=/home/runner/.nuget/packages/ tt-cache run build'
  ```

Shared entries show `/_/src/File.cs` in stack traces and pdbs, so a debugger needs a source mapping from `/_/` to the checkout.
`<TtPathMap>false</TtPathMap>` keeps a project's real paths and ties it to its folder.

### Native library

Hashing and entry I/O run in Rust when a library built from the same sources is present, else in C# or Python with the same results.
The [install package](../tt-dotnet/packaging/README.md) contains one.

| Setting | Effect |
| --- | --- |
| `python3 tt-gen/dncache.py native-build --out <dir>` | builds a library with its stamp |
| `TT_CACHE_DNCACHE_NATIVE_DIR=<dir>` | uses that library |
| `TT_CACHE_DNCACHE_NATIVE=build` | builds one into the user cache if there is none (cargo 1.89 or later) |
| `TT_CACHE_DNCACHE_NATIVE=0` | no native code |

### Project cache (experiment)

`project_cache = true` also restores whole projects, for deterministic `Microsoft.NET.Sdk` libraries on SDK 10 in clean solution builds. Entries are local
and tied to the folder. The solution must support graph builds. Web projects, custom targets and copied content fall back to the
compile cache. Try it with `TT_CACHE_DEV=0 tt-cache run build --force`, twice, and compare the outputs before you rely on it.

## Rust and JavaScript in other folders

- A Rust crate is shared between folders only if its output cannot depend on the folder. If the
  [sccache wrapper](../tt-cache/sccache-wrap/sccache) cannot tell, the answer is no. sccache does not cache binaries, tests, build scripts and
  procedural macros. Your own `RUSTFLAGS` replaces tt-cache's path remapping, so nothing is shared then.
- A task output that contains the folder's path is refused in another folder and built there. A path that is escaped, or put together
  at run time, is not found.
- A `NODE_PATH` in your environment makes the JavaScript tasks miss.

## Diagnostics

| Setting | Shows |
| --- | --- |
| `TT_CACHE_PROFILE=1` | the time of each phase, in the summary |
| `TT_CACHE_DNCACHE_DEBUG=<dir>` | what went into each .NET compile key |
| `TT_CACHE_SCCACHE_LOG=<file>` | why each Rust crate is shared or not |

## Measurements

Measured in December 2026. Compare numbers within a row only: machines and versions differ between rows.

| What | Without | With |
| --- | ---: | ---: |
| Mock monorepo, 14 tasks, fresh folder without Docker, everything in CI's cache (one run) | 21.4 s | 4.1 s |
| OrchardCore, clean build after a one-line edit, compile cache off and on, 4 cores | 126.7 s | 102.7 s |
| OrchardCore, clean build with every compile cached, before and after the overhead fixes | 62.9 s | 43.7 s |
| 40-build C# fixture, clean, plain `dotnet build` and warm compile cache, 12 cores | 25.3 s | 9.4 s |
| Rust fixture on GitHub runners, no cache and warm sccache | 19.1 s | 7.3 s |
| pnpm install on GitHub runners, fresh and from a restored store | 1.5 s | 3.4 s |
| uv install on GitHub runners, fresh and from a restored store | 0.8 s | 4.4 s |

An edit to a public API recompiles every dependent project. On OrchardCore the cache was then no faster than a plain build.

## Known issues

Accepted for the CI-only pilot on 2026-12-08, to fix before developers use tt-cache widely. The first four are still in the code as of 2026-12-25. The others
were not checked again.

1. An ignored file at an output path is saved, overwritten by the build and put back. If the run is killed, it stays overwritten until the next run,
   and a save by an editor during the build can be lost. Planned: refuse before the build.
2. Runtime state is inside the repository, so tools such as Prettier can list files under `.turboturbo/`. Planned: move it to `.git/` or the user cache.
3. `tsc --outDir "shared out"`, quoted with a space, is guarded as `shared`.
4. A leftover process whose command line contains `sccache` is taken for the idle server and not waited for.
5. A .NET restore can recreate a missing `packages.lock.json` in a referenced project.
6. The output scan accepts JSON with a quoted `_authToken`, and the log redactor misses folded YAML values.
7. An output that is a symlink inside the repository blocks the uncached retry.
8. ESLint can see `.js` files under `.turboturbo/` while consumers run.
9. After `--materialize`, a Python edit makes the wheel a `COLLISION`.
