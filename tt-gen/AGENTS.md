# Generator and task runner

Follow a task from [bin/tt-cache](../bin/tt-cache) through these files.

| Question | Entry point |
| --- | --- |
| Why was a project discovered, skipped or rebuilt? | [gen.py](gen.py) reads metadata, builds the graph and writes Turbo config, wrappers and the manifest. |
| Where did a task run, and which outputs may it replace? | [stage.py](stage.py) handles locking, staging, capture, restoration and cleanup. |
| Where are state, logs and scratch files? | [layout.py](layout.py) names the folder and says why it is called `node_modules`. |
| Which files are excluded? | [policy.json](policy.json) holds the shared file policy. |
| Why did verification or reporting differ? | [verify.py](verify.py) compares sampled rebuilds. [summary.py](summary.py) reports timings and hits. |
| How does .NET fit in? | [redirect.props](redirect.props) redirects project outputs, [no-new-lock.targets](no-new-lock.targets) keeps a restore from creating lockfiles. [dncache.py](dncache.py) prepares [solution compile caching](../tt-dotnet/AGENTS.md). |

Run `tt-gen/test/run.sh` for the generator and staging suite. `TT_CACHE_TEST_PART=1/4` runs one of four parts. Use `-k` to select tests
from [test_gen.py](test/test_gen.py). Changes to the generator, staging code, policy or
redirect properties can change the fixture fingerprint. Regenerate and check it with

```sh
(cd fixtures/mock-monorepo && ../../bin/tt-cache gen && ../../bin/tt-cache gen --check)
```

Inspect the generated diff. Preserve unknown files under `.turboturbo/`.
