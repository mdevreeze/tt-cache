# The generator

The generator is in the Rust program. This folder has what it and the .NET builds read, and its tests.

| Question | Entry point |
| --- | --- |
| Why was a project discovered, skipped or rebuilt? | [tt-cache-generate](../crates/tt-cache-generate/src/lib.rs) reads metadata, builds the graph and writes Turbo config, wrappers and the manifest. The tasks call the [staging code](../crates/tt-cache-stage/src/lib.rs). |
| Where are state, logs and scratch files? | [folder.rs](../crates/tt-cache-run/src/folder.rs) names the folder, and says why it is called `node_modules`. |
| Which files are excluded? | [policy.json](policy.json) holds the file policy. The Rust program is built with a copy of it. |
| How does .NET fit in? | [redirect.props](redirect.props) redirects project outputs, [no-new-lock.targets](no-new-lock.targets) keeps a restore from creating lockfiles. [tt-cache-dotnet](../crates/tt-cache-dotnet/src/lib.rs) prepares [solution compile caching](../tt-dotnet/AGENTS.md). |

Run `tt-gen/test/run.sh`: it tests the generator, and the staging code from the outside, so build the Rust program first. `TT_CACHE_TEST_PART=1/4` runs one of four parts. Use `-k` to select tests
from [test_gen.py](test/test_gen.py). Changes to `crates/tt-cache-generate`, `crates/tt-cache-stage`, the policy or
the redirect properties change the fixture fingerprint. Regenerate and check it with

```sh
(cd fixtures/mock-monorepo && ../../bin/tt-cache gen && ../../bin/tt-cache gen --check)
```

Inspect the generated diff. Preserve unknown files under `.turboturbo/`.
