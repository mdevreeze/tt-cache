# CI on our own cache

The test suites of this repository are Turborepo tasks. Their results go through the [cache service](../crates/AGENTS.md) to the shared storage, so
a suite is replayed, not run, while nothing that it reads has changed. A pull request that is up to date with `main` leaves its results for the merge.

| Part | Job |
| --- | --- |
| [turbo.json](turbo.json) | what each suite reads: its key |
| [suites.sh](suites.sh) | what each suite runs. A skipped test fails the suite. |
| [suite.sh](suite.sh) | starts the service, looks a result up or runs the suite. |
| [cache-service](../.github/actions/cache-service/action.yml) | fetches the service program from GitHub's cache: our own cache cannot serve the program that opens it |

- **Only a pass is stored.** To run everything again, start the workflow by hand with `fresh`.
- **Keys** also cover the runner image, which holds the toolchains that no file here pins. A new image runs every suite once.
- **A forgotten input fails.** In CI, `run` deletes every file outside the suite's `inputs` first. If a suite then misses a file, add it there.
- **Key.** The repository secrets `TT_CACHE_STORAGE_KEY_ID` and `TT_CACHE_STORAGE_KEY_SECRET` and the variable `TT_CACHE_STORAGE_URL`. Without them the suites
  just run. Pull requests from forks get no secrets from GitHub. Never use `pull_request_target` here: it would give them the key.
- `tt-cache run` itself is not used here: it finds projects by their metadata, and these suites are scripts that test the whole repository.
- sccache is not used here: on a GitHub runner with R2 a hit took 0.36 s on average and the compile that it saved 0.13 s, over 1,096 compiles.
- The pnpm, uv and NuGet stores are not cached: for the small fixture a fresh install is [faster](../docs/reference.md#measurements).
