# Turbo Turbo

Turbo Turbo (`tt-cache`) runs Linux and macOS builds through Turborepo. It discovers projects from their
native metadata and generates a separate workspace in the consuming repo’s `.turboturbo/`.
Start with [main.rs](crates/tt-cache/src/main.rs) to follow a command from the CLI; [bin/tt-cache](bin/tt-cache) only starts that program.

## Where to start

| If you’re working on… | Start here |
| --- | --- |
| Project discovery, task dependencies, hashes, outputs, verification or summaries | [Generator and task runner](tt-gen/AGENTS.md) |
| The Rust program that replaces the scripts step by step: `tt-cache run` and the caches | [Rust crates](crates/AGENTS.md) |
| Remote cache access, dependency stores, Rust compilation or Docker layers | [Cache scripts](tt-cache/AGENTS.md) |
| MSBuild hooks, incremental builds or per-project C# cache hits | [.NET compile cache](tt-dotnet/AGENTS.md) |
| A small reproduction across JS, Python, Rust and .NET | [Mock monorepo](fixtures/mock-monorepo/README.md) |
| Installing: the GitHub Action, the package and its releases, which mise installs | [action.yml](action.yml) and [packaging](tt-dotnet/packaging/README.md) |
| Azure and S3 provisioning and credentials | Infrastructure scripts for [Azure](infra/azure/) and [AWS](infra/aws/), and [cache setup](tt-cache/README.md) |
| CI, and how it uses our own cache | [CI](ci/AGENTS.md) |
| Hosted benchmark runs | [Workflow](.github/workflows/tt-bench.yml) and [results](docs/reference.md#measurements) |
| Times on real open-source projects, normal build against tt-cache | [Benchmark](bench/README.md) |
| What we steer by, with targets | [KPIs](docs/kpis.md) |
| Behavior, settings and limits | [Reference](docs/reference.md) |
| Design history and scope | [Decision log](docs/decisions.md) |
| Original .NET experiments | [Prototype and benchmarks](spikes/dotnet-graph/README.md) |

## Working rules

- Work on a branch and open a pull request. Never push directly to main or release branches.
- Keep project-owned files intact. Change the generator and regenerate its output instead of editing wrappers by hand.
- Only trusted CI may write shared caches. Developers and fork builds are read-only. Keep credentials out of artifacts.
- If the cache is unavailable, let the native build continue. If inputs are uncertain, skip caching and report why.
- Record user decisions in [docs/decisions.md](docs/decisions.md), newest first. Keep clean CI and incremental local measurements separate.

Commands in these guides assume the repository root unless stated otherwise.
