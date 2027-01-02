# Benchmark on real projects

[bench.py](bench.py) builds open-source projects without and with tt-cache and compares the times. It runs on demand, on any Linux x86_64
machine with Docker, Git and Python 3.11 or later, with 20 GB of free disk.

```sh
git clone https://github.com/mdevreeze/tt-cache && cd tt-cache
bench/bench.py check                              # the normal builds only: does every project build on this machine?
nohup bench/bench.py run > bench.log 2>&1 &       # everything, three rounds. Takes hours: it goes on after you log out
bench/bench.py run --only just ripgrep --repeat 1 # a quick look
bench/bench.py report                             # the table of the newest results
```

Results, the output of every build and `report.md` are in `~/.local/share/tt-bench/results/` (`--work` or `TT_BENCH_DIR` changes the folder).

## What is measured

Each round of a project has six builds, one after the other, and nine in a project with short builds. The first three build the project at its pinned `base` commit:

| Build | What it does |
| --- | --- |
| normal build | the project's own commands (`fetch`, then `build`) |
| empty cache | `tt-cache run` in the role of trusted CI, writing to an empty shared cache: what tt-cache costs |
| full cache | the same commit again, only reading: the best case. Then once more in the same checkout, untimed, for the checksum time of a repeat run |
| next commits | three real commits of the project itself, each on top of the cache of the ones before, as CI on the main branch: the everyday case |
| normal build of the next commits | only for the 11 projects whose normal build takes under a minute (`normal_each`), right before the one of tt-cache |

The commits are picked by hand in [projects.toml](projects.toml), so that each tests something else: code in different places, and at most one dependency
update per project. The commits in between are left out: each picked commit is applied on top of the
one before. The report starts with the [KPIs](../docs/kpis.md) that a run measures, next to their targets. It has the mean of the three, a table with the checksum times, and one with each commit.

In a short build, a second of chance or a commit that makes the tests slower changes the percentage most. So there each commit is compared with its own normal build. In the other nine
projects that would take about 80 minutes more, and the normal build of `base` counts for all commits: their percentages are rougher.

**Reports from before January 2, 2027 have five commits**, and compare them all with `base`. Their means and KPIs do not compare with newer ones. The three commits are the first three of those
five, on the same cache, so the seconds of each commit do.

With a full cache tt-cache leaves out `pnpm install` ([why](../docs/reference.md#contract)), so the npm projects have their outputs then, but no `node_modules` and no files
of install scripts. Files that `fetch` makes do not count as outputs of the normal build.

Python projects run their tests, because building pure Python is a copy. The others build.

## Why the numbers can be trusted

- **Nothing is kept between builds.** Each one gets a new container, without mounts. Before the clock starts, [measure.sh](container/measure.sh) stops
  if any package or compiler cache has content, or if the checkout has a file that Git does not track. Only the shared cache passes from one tt-cache build to the next.
- **Downloads count** on both sides. Toolchains do not: they are in the image. Neither does tt-cache itself, with sccache and Turborepo (27 MB): a CI
  job downloads those once if its image does not have them, and the times here do not show that.
- **One build at a time.** A second `bench.py` on the machine refuses to start. Before each build the runner waits until the CPUs are quiet, up to two
  minutes. If something else still uses more than 10%, the table marks the build as noisy. It cannot see work that starts during a build: leave the machine alone.
- **Same environment.** All builds see the same variables, as in CI. As root, the runner also empties the kernel's file cache before each build.
- **Missing files are reported.** A cached run that does not deliver the files of the normal build says so in the table. Its time does not count. The next commits are not checked: they can have other files.
- **Pinned.** Projects and their commits are pinned, and each result names the tt-cache commit. `--ref` measures another one; only committed files count.

The shared cache is an S3 server ([versitygw](https://github.com/versity/versitygw)) on the same machine, so reading is faster than from a real bucket.
`--storage env` uses the bucket in the `TT_CACHE_STORAGE_*` [settings](../tt-cache/README.md#storage-settings) instead, with a new salt per round, and
never deletes anything from it.

The builds run code of other people's projects. They run as a normal user in a container on a network of their own, without your files or keys. With
`--storage env` the first build of a round gets the write key: use a bucket for this benchmark only.

## Projects

[projects.toml](projects.toml) lists them. To add one, copy an entry of the same language, pin a `base` and three `commits`, set `normal_each` when its normal build takes under a minute, and run `check`, then `run --repeat 1`. A project needs a
lockfile that tt-cache reads: `pnpm-lock.yaml`, `Cargo.lock` or `uv.lock`; a .NET project needs a solution.
What tt-cache asks of a project that takes it up goes in `config` (its `turboturbo.toml`) and `adopt` (a command). The .NET projects get their missing
`packages.lock.json` files that way, on the tt-cache side only. Compare the same work on both sides: `tt_args` leaves out what the normal build leaves out, such as examples.
