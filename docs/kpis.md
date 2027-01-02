# KPIs

What tt-cache is steered by. **Projects that build faster** is the main one, because that is the promise to users. **Wrong cache results** is the hard limit: no speedup is worth one.

| KPI | Now | Target | Measured by |
| --- | --- | --- | --- |
| Wrong cache results: known cases where an old result is restored | known gaps, see the [contract](reference.md#contract) | 0 | by hand, for now |
| **Projects that build faster** on real commits | 17 of 20 | 18 of 20 | benchmark |
| Average build time saved on real commits | 21%, 30 s per build | at least 30% | benchmark |
| Slowest project, compared with a normal build | 109% (Vue Router and Werkzeug) | at most 105% | benchmark |
| Checksum time | fresh checkout: 3 of 20 projects reach the target, median 0.7 s, slowest 2.5 s (Tiptap). Repeat run: 6 of 20, median 0.7 s, slowest 2.9 s (Tiptap) | under 0.5 s, and at most 2% of a normal build | benchmark, and the summary of every run |
| Cache hit rate in our own CI | not tracked | set after two weeks of data | nothing yet |
| Time saved with a real R2 or S3 bucket | not measured | at least 80% of what the cache on the same server saves | `bench.py run --storage env` |
| Setup time: from nothing to a first cache hit in a new repository | not measured | under 10 minutes | nothing yet |

The numbers are from the full run of January 1 and 2, 2027 on the VPS, with revision `30e512c`. Every report of the [benchmark](../bench/README.md) starts with the KPIs that it measures,
next to their targets. **That run had five commits per project, and compared them all with one normal build.** The benchmark has changed since, so its next numbers do not compare with these. The
first three of those commits, which it still has, gave 15 of 20 projects, 21% and 30 s, and 110% (Werkzeug). Update this table after a full run. One round has chance in it: a difference of up to about 10% for one project says little.

## How they are calculated

- **Real commits** are the three "next commits" of each project in the benchmark. A project's time is their mean. It is compared with the normal builds of the same commits in the 11 projects that
  build in under a minute, and with the one normal build of the commit before them in the others.
- **Average build time saved** is the mean over the projects of the share that each one saves, so a large project does not count for more than a small one. The seconds are the mean
  over the projects too, and there the large ones do count for more.
- **Projects that build faster** take less time than the normal build, however little. A project whose commits all failed is not faster.
- **Checksum time** is the time from the start of `tt-cache run` until Turborepo has the keys and starts its first task. You pay it in every run, also when nothing comes from
  the cache. It has the check of the generated files, the versions of the tools, the checks of what may be cached, the start of the cache service, the questions to
  the shared cache before the build, and the hashes of the sources. It leaves out the installs: tools of mise, Turborepo, package stores and JavaScript packages. It also does not have what sccache
  and the .NET compile cache hash for each crate or project, because that happens inside a task.
- The benchmark measures checksum time with a full cache, in **a fresh checkout**, as in CI, and in **a repeat run** in the same checkout. The repeat run has the variables of CI too. On a
  developer's machine a run also notes the state of the sources, which the benchmark does not show.
