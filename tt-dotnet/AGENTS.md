# .NET compile cache

A solution build can miss Turbo’s task cache and still reuse individual C# compilations.
Start with the [behavior and settings](../docs/reference.md#net-solution-builds).

- [dotnet](../crates/tt-cache-generate/src/dotnet.rs) in the generator selects solution members and build settings. [tt-cache-stage](../crates/tt-cache-stage/src/task.rs) controls local output reuse and MSBuild processes.
- [tt-cache-dotnet](../crates/tt-cache-dotnet/src/lib.rs) builds the task (`task.rs`), writes the MSBuild files that add it to a build (`hooks.rs`, `targets/`), protects tracked files
  without it (`guard.rs`), and writes the entries after the build (`entries.rs`).
- [TtCompileCache.cs](TtCompileCache.cs) implements the MSBuild tasks. Look at `Protect` for tracked outputs, `Restore` for key calculation and hits, `Save` for compiled outputs and `BuildState` for state shared within one build.
- [Native.cs](Native.cs) builds each lookup's hashing work as a `HashProgram` and runs it in [native/](native/src/lib.rs) (Rust) when a
  stamped library is there, else in C#. Both must give the same bytes: change them together.
- [entry.rs](native/src/entry.rs) verifies and restores entries for `Restore`: a local one from its file, a downloaded one from
  its bytes. The managed reader is `RestoreManaged`, `ReadLocal` and `Entry.Read`. It judges every entry that the library did not
  restore: change both together.
- [scan.rs](native/src/scan.rs) reads and searches files for `PathPlan` (`Prefetch`, `FileScan`). It decides nothing: each
  answer has a managed function in `PathPlan`, which also reads every file the library left alone. Change both together.
- [save.rs](native/src/save.rs) copies a compile's outputs for `Save` and writes entries for `Save`. Its
  fallbacks are `Entry.Snapshot` and `Entry.Write`. After a build, `entries.rs` of `tt-cache-dotnet` writes the entries: change the format in all of them.
- [The cache service](../crates/AGENTS.md) hands out remote entries (`ReadRemote`), and `tt-cache dotnet save` uploads new ones after the build.

Keep build-specific state out of static fields. MSBuild workers can serve multiple
checkouts. For ownership changes, exercise both the guard in the task and `guard.rs`.

In `native/`, run `cargo test --release --locked`. The unit tests `P5_NativeCompileCache` compare the library with the C# code
([NativeHarness.cs](test/NativeHarness.cs)). `tt-cache dotnet build-library <dir>` builds a stamped artifact;
with `TT_CACHE_DNCACHE_NATIVE_DIR=<dir>` the e2e suite runs every part with it.

Run `tt-cache/test/e2e.sh dotnet` with SDK 10 (the only current target) installed through
mise. [dncache_e2e.py](../tt-cache/test/dncache_e2e.py) contains the scenarios and native
build comparisons.
