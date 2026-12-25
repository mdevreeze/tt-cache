# Per-project compiler cache simulation

The prototype restores compiler intermediates during a single solution build.
A preliminary test copied the entire `bin` and `obj` trees from one checkout
to another and refreshed all their timestamps. That still ran all 16 compiles
in the unchanged solution. The working prototype waits until MSBuild resolves
the inputs at the destination, restores only the artifacts of `CoreCompile`, and
lets MSBuild regenerate the remaining state and copy runtime dependencies.

## Correctness on Linux

The 18-project fixture produces 20 project/target-framework builds. All 17
scenarios passed on SDK 9.0.317 with `.sln`, 10.0.405 with `.slnx`, and 11.0.101
with `.slnx`. Within each SDK, files delivered in `bin` matched the clean
checkout byte for byte and the programs returned the same output. The .NET 11
matrix and the focused .NET 10 recovery tests also compared the reference
assemblies in `obj`.

| Change | Actual Csc invocations per SDK |
| --- | ---: |
| No change | 0 |
| Leaf method body, core method body, or core comment | 1 each |
| Core.Common public API | 15 |
| Core.Abstractions public API | 19 |
| Mid-level public API, source added, or source deleted | 5 each |
| Embedded resource | 1 |
| Generator input | 5 |
| Generator implementation | 15 |
| Project file | 1 |
| Shared build properties | 20 |
| NuGet package version | 11 |
| Public change in a multi-targeted project | 3 |
| Mixed branch change | 7 |

The leaf method-body edit left the reference assembly unchanged. The cache
reused the consuming app's compiler outputs, and the running app printed the
changed value from the new runtime DLL.

The recovery and variant checks passed on all three SDKs. A valid ZIP missing
entries triggered one compile, and the repaired cache served the next build with
zero compiles. With separate entries for each branch, fresh A → B → A checkouts
ran zero compiles at every switch. A first Release build compiled every
project/TFM. The first RID build reused just the `netstandard2.0` generator,
which is RID-independent. Both variants were all-hits on their second checkouts.

## Native Windows check

Windows Server 2025 ran in a KVM VM with .NET SDK 10.0.405. The initial
unchanged checkout recompiled three of 16 project/TFM combinations. A trace
showed that `MSBuildAllProjects` could report either the generated NuGet
`.props` or `.targets` import based on restore write order. The prototype now
hashes both files explicitly.

With that fix, the unchanged checkout ran zero compiles. The leaf and core
method-body changes ran one compile each. The mixed change ran seven. All four
matched 166 files byte for byte and returned matching runtime output. Windows
also passed incomplete-entry recovery, the A → B → A switch, and Release and
RID isolation. Five targeted Linux checks passed on each of the three SDKs
after the fix, covering no-op, leaf, shared props, package version, and mixed
changes.

## Timing method

The large simulation used 102 generated projects and 104 project/TFM builds with
.NET SDK 10.0.405. The source workload has eight model files per domain, 65
generated method groups per model class, and about 640,000 lines of generated
C#, including the generator, resource, and NuGet cases. The benchmark used eight logical CPUs on four Ryzen 5 3600X cores
and isolated the build servers for each timed run.

Each trial uses one clean control for the local and HTTP cache modes and
rotates the build order. The working directory and source-file timestamps
change between runs. NuGet packages are warm and the advisory check is
disabled. The timed build includes package restore, MSBuild graph
evaluation, hashing, cache lookup, archive verification/extraction, compilation,
and normal output copies. The paths used for cached timings are read-only.
Initial cache population, checkout creation, and output verification are
outside those timings. The baseline cache is 25.1 MB of ZIP files.

HTTP reads occur through a loopback server that simulates 20 ms of latency
per request and 100 Mbit/s of shared throughput. The simulation covers
warm-cache retrieval and local cache misses. Remote publication and a real
CI cache service require separate performance measurements.

## Median build times

Three runs per case in the initial Linux benchmark, before the Windows import fix.

| Scenario | Csc with cache | Clean | Local cache | HTTP cache | HTTP speedup |
| --- | ---: | ---: | ---: | ---: | ---: |
| Unchanged | 0/104 | 78.89 s | 14.49 s | 14.19 s | 5.56× |
| Leaf method-body edit | 1/104 | 79.92 s | 18.24 s | 18.10 s | 4.41× |
| Mid-level public API | 5/104 | 79.76 s | 23.11 s | 23.69 s | 3.37× |
| Mixed small PR | 7/104 | 78.75 s | 23.25 s | 23.46 s | 3.36× |

The mixed PR compiled all 104 project/TFM combinations with an empty cache.
Its median was 81.67 s with cache lookups and 77.50 s for its paired clean
control, a 5.4% increase. That measures lookup overhead without publication.
The individual clean samples varied. The lowest clean time was 42.03 s in
the unchanged trial. Small-PR clean times in the warm-cache comparison ranged
from 77.63 s to 82.25 s.

Each warm-cache run matched 1,398 output and reference-assembly files and
returned the same runtime results as its control. All three small-PR
scenarios exceeded the proposed 2× median speedup in both cache modes.

## Mixed PR after the Windows import fix

A first post-fix sample had high timing variance. Its clean build took 58.57 s,
the HTTP-cache build took 34.18 s, and the empty-cache build took 224.15 s.
The builds still matched the clean outputs and recorded the expected compile
counts. The following three repeats use the same fixed implementation and
reuse the populated cache from that sample.

| Trial | Clean | Local cache | HTTP cache | Empty cache |
| --- | ---: | ---: | ---: | ---: |
| 1 | 81.31 s | 22.51 s | 22.79 s | 81.21 s |
| 2 | 81.04 s | 23.00 s | 22.69 s | 78.88 s |
| 3 | 79.16 s | 23.21 s | 22.98 s | 82.30 s |
| Median | 81.04 s | 23.00 s | 22.79 s | 81.21 s |

The final code cleared the 2× warm-cache target. The mixed PR was
3.52× faster with the local cache and 3.56× faster with the simulated HTTP
cache. Both ran seven compiles in every trial. The empty cache ran all 104 and
added 0.2% to the median. All nine comparisons matched 1,398
files and the apps' runtime output.

The correctness and performance checks passed for the generated solutions.
Production CI timing and remote cache publication remain unmeasured.
