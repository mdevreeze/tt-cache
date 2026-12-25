# mock-monorepo

Small polyglot fixture used to exercise a cache-first build setup (Turborepo, pnpm, uv, sccache, dotnet)
before touching real repos. This is the **"before" state**: plain native commands, no Turborepo, no caching config.
Linux only.

## Layout

| Path | What | Tooling |
|---|---|---|
| `packages/utils` | TS lib (date-fns, lodash-es) | pnpm, tsc, vitest |
| `packages/ui-lib` | TS/React lib, depends on `utils` | pnpm, tsc, vitest |
| `apps/web` | App depending on both libs, bundled to `dist/bundle.js` | esbuild |
| `apps/web/Dockerfile` | **Deliberately wrong order** (`COPY . .` before install) | docker |
| `py/analytics` | numpy/pandas/pydantic package | uv, hatchling, pytest |
| `rust/` | cargo workspace: `core` (serde, tokio) and `cli` (clap, depends on `core`) | cargo |
| `dotnet/` | `Mock.sln`, `Lib` (Newtonsoft.Json), `App` (refs `Lib`); `Directory.Build.props`, lock files on | dotnet 9 |

## Cross-language link

`py/analytics` generates `py/analytics/schema/report.schema.json` (`uv run analytics-schema`, from the pydantic `Report` model).
`apps/web/build.mjs` reads that file and bakes it into the bundle, so web's bundle depends on Python output
(the schema file is gitignored and must be generated first). Changing `py/analytics/src/analytics/models.py` should invalidate the web bundle.

## Commands

Prereqs: node 22, pnpm 12, uv, cargo, dotnet 9.

```sh
./build.sh      # clean + install + build + bundle + test for everything, prints per-stage timings
```

Per language:

```sh
(cd py/analytics && uv sync --frozen && uv build && uv run analytics-schema && uv run pytest)
pnpm install --frozen-lockfile && pnpm -r build && pnpm --filter @mock/web bundle && pnpm -r test
(cd rust && cargo build --workspace --locked && cargo test --workspace --locked)
(cd dotnet && dotnet restore --locked-mode && dotnet build -c Release --no-restore)
```

Notes: the dotnet "test" stage is a smoke run of `App` (no test project). `build.sh` timings depend on warm
global stores (pnpm store, uv cache, ~/.cargo, ~/.nuget); clear them for a truly cold run.
`Directory.Build.props` disables SourceLink git queries so builds are hermetic.
