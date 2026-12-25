# Per-project .NET compiler cache spike

The simulation models a large solution on a CI worker with a clean checkout and a
warm NuGet package directory. The goal is to reuse compiles across checkouts and
still build and run the changed versions of project dependencies.

## What the prototype caches

`compile-cache/SpikeCache.targets` runs inside a single solution build. After
MSBuild resolves each project's compiler inputs, it keys the inputs for that
project, target framework, configuration and runtime identifier. Project
references use the reference assemblies supplied to the compiler. Analyzers and
source generators use their implementation assemblies.

On a hit the task restores the compiler DLL, PDB and intermediate reference
assembly just before `CoreCompile`. MSBuild can then skip `Csc` and still run its
normal output-copying targets. It resolves packages and regenerates checkout-
specific state on every run. Entries are partitioned by SDK and host platform.
An incomplete or corrupted entry falls back to compilation.

This is a fixture-only prototype. The key covers the generated projects' inputs
and the compiler options exercised by the scenarios. Arbitrary custom targets,
undeclared generator inputs, diagnostic replay and production cache transport
are outside the simulation.

## Reproduce

From this directory, the original plain-MSBuild baseline remains available in
[results.md](results.md). The prototype measurements are in
[cache-results.md](cache-results.md). Run the compiler cache simulation in a new directory.

```bash
mise exec dotnet@9 -- python3 -B simulate-cache.py /tmp/tt-net9 --tfm net9.0 --solution sln \
  --domains 3 --files 3 --methods 12 --extras
mise exec dotnet@10 -- python3 -B simulate-cache.py /tmp/tt-net10 \
  --domains 3 --files 3 --methods 12 --extras
mise exec dotnet@11 -- python3 -B simulate-cache.py /tmp/tt-net11 --tfm net11.0 \
  --domains 3 --files 3 --methods 12 --extras
```

All 17 scenarios run by default. Each pair uses fresh directories with identical
inputs. The harness compares SHA-256 digests of delivered output and reference
assemblies and runs the fixture's console tests and apps in both checkouts. It
keeps an MSBuild binlog and records actual `Csc` task-start events. Use
`--scenarios` to select cases and `--keep` to retain every build output directory.

For the Windows smoke test, run the same harness with the Windows .NET 10 SDK
and Python.

```powershell
py -3 -B simulate-cache.py C:\temp\tt-win --domains 2 --files 2 --methods 5 --workers 4 --scenarios noop leaf-internal core-internal branch-switch --extras --rid win-x64
```

```bash
NuGetAudit=false mise exec dotnet@10 -- python3 -B simulate-cache.py /tmp/tt-large \
  --domains 24 --files 8 --methods 65 --workers 8 --fresh-servers --repeats 3 \
  --scenarios noop leaf-internal mid-public-api branch-switch --modes local remote
```

Remote mode serves the same ZIP entries over loopback HTTP with simulated 20 ms
latency and 100 Mbit/s shared throughput. Empty mode measures misses against an
empty directory. Timings cover `dotnet build`, including restore, graph evaluation
and cache reads. Checkout creation, initial cache seeding, and output verification
run outside the timed interval. Raw samples are saved in `results.json`.
