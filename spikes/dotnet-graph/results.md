# Results: plain MSBuild baseline, 54-project solution (56 project-TFM builds)

One sample per cell, 12-core Fedora box, warm NuGet cache, build servers shut down
before each cold build. Raw output: `results/bench-net{9.0,10.0,11.0}.md`
(SDK 9.0.317 `.sln`, 10.0.405 `.slnx`, 11.0.101 `.slnx`). Every scenario passed its tests
and compiled the same projects on all three SDKs.

| scenario | compiled | incr 9 | incr 10 | incr 11 | cold 9 | cold 10 | cold 11 |
|---|---|---|---|---|---|---|---|
| noop | 0 | 2.7 | 6.1 | 3.7 | 25.9 | 40.6 | 49.9 |
| leaf-internal | 1 | 2.6 | 5.2 | 5.2 | 25.8 | 52.7 | 50.6 |
| core-internal | 1 | 3.0 | 6.0 | 6.4 | 26.2 | 40.4 | 39.3 |
| core-comment | 1 | 3.0 | 4.5 | 10.6 | 27.4 | 65.9 | 71.9 |
| mid-public-api | 5 | 3.4 | 6.6 | 10.4 | 55.1 | 74.8 | 71.7 |
| add-file | 5 | 10.1 | 5.4 | 4.5 | 48.5 | 39.7 | 46.6 |
| delete-file | 5 | 3.6 | 5.6 | 8.6 | 32.9 | 75.5 | 70.8 |
| embedded-resource | 1 | 3.3 | 13.8 | 5.9 | 46.3 | 55.9 | 41.4 |
| generator-input | 5 | 9.6 | 5.3 | 4.5 | 58.4 | 54.2 | 46.7 |
| csproj-edit | 1 | 6.1 | 10.3 | 3.6 | 31.7 | 67.3 | 41.0 |
| multi-target-public | 3 | 12.0 | 5.6 | 2.5 | 25.5 | 78.1 | 41.9 |
| branch-switch | 7 | 3.6 | 9.0 | 5.9 | 47.2 | 78.8 | 74.1 |
| core-public-api | 51 | 9.4 | 22.1 | 12.6 | 26.4 | 72.8 | 75.8 |
| abstractions-public-api | 55 | 9.7 | 14.1 | 11.1 | 26.2 | 40.4 | 41.7 |
| generator-code | 51 | 24.2 | 37.0 | 29.8 | 29.4 | 50.8 | 38.8 |
| shared-props | 56 | 14.5 | 21.4 | 28.1 | 35.2 | 36.7 | 62.4 |
| package-bump | 56 | 13.3 | 17.8 | 13.3 | 33.5 | 44.5 | 37.3 |

## Reading

- **Typical PR (≤7 projects compile): incremental 3–10 s vs cold 26–79 s.** That gap is
  the ceiling for the cache: ~5–10x on a clean CI checkout, before cache-restore cost.
- Wide changes (shared props, package bump, generator, root public API) gain little or
  nothing, as expected.
- **Noise is large** (same cold work ranges 26–58 s on SDK 9, 37–79 s on 10/11): single
  samples, background load. Need ≥3 runs per cell before quoting numbers.
- Cold on SDK 10/11 looks ~1.5x slower than 9. Not trusted yet (noise; 10/11 also build
  the previous-major TFM from targeting packs). Re-measure before concluding.
- Next: prototype tt's part (key per project from evaluation, restore bin/obj for hits,
  one solution build) and add a `cache` column measured the same way.
