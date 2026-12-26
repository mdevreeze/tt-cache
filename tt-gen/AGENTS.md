# The generator

[`tt-cache run`](../crates/tt-cache/src/run.rs) calls these files. The tasks that they generate call the [staging code](../crates/tt-cache-stage/src/lib.rs) in the Rust program.

| Question | Entry point |
| --- | --- |
| Why was a project discovered, skipped or rebuilt? | [gen.py](gen.py) reads metadata, builds the graph and writes Turbo config, wrappers and the manifest. |
| Where are state, logs and scratch files? | [layout.py](layout.py) names the folder and says why it is called `node_modules`. |
| Which files are excluded? | [policy.json](policy.json) holds the file policy. The Rust program is built with a copy of it. |
| Why did verification differ? | [verify.py](verify.py) compares sampled rebuilds. |
| How does .NET fit in? | [redirect.props](redirect.props) redirects project outputs, [no-new-lock.targets](no-new-lock.targets) keeps a restore from creating lockfiles. [dncache.py](dncache.py) prepares [solution compile caching](../tt-dotnet/AGENTS.md). |

Run `tt-gen/test/run.sh`: it tests the generator, and the staging code from the outside, so build the Rust program first. `TT_CACHE_TEST_PART=1/4` runs one of four parts. Use `-k` to select tests
from [test_gen.py](test/test_gen.py). Changes to the generator, `crates/tt-cache-stage`, the policy or
the redirect properties change the fixture fingerprint. Regenerate and check it with

```sh
(cd fixtures/mock-monorepo && ../../bin/tt-cache gen && ../../bin/tt-cache gen --check)
```

Inspect the generated diff. Preserve unknown files under `.turboturbo/`.
