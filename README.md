![A cartoon gnome with a burning match runs past the words "turbo turbo"](docs/banner.jpg)

# Turbo Turbo Cache

`tt-cache` speeds up builds and tests by reusing results that were built before, on your machine, in CI and in the fresh folders
that AI agents work in. It runs on top of [Turborepo](https://turborepo.com) and keeps the shared cache in your own Azure Blob
Storage, Cloudflare R2 or Amazon S3.

- **No build files to write.** `tt-cache gen` reads your existing projects and generates the Turborepo setup in `.turboturbo/`.
- **JavaScript, TypeScript, Python, Rust and .NET**, with an extra cache for each Rust crate and C# project.
- **CI writes, everyone else reads.** Developers and pull requests from forks cannot change the shared cache.
- **The cache is never required.** If the storage is down, the build runs without it.

It is early software for Linux and macOS. Read the [known limits](docs/reference.md#known-limits) first.

## Start

You need Linux on x86_64 or macOS 14 or later on Apple silicon, Git, [mise](https://mise.jdx.dev/installing-mise.html), and the tools your repository already builds with. JavaScript projects need the
lockfile of pnpm, npm, Yarn or Bun in the root of the repository.

```sh
mise use -g github:mdevreeze/tt-cache
cd your-repository
tt-cache run build            # or test, bundle, lint, all
```

The first run finds your projects and writes `.turboturbo/`. There is nothing to configure. Commit that folder to spare every fresh checkout this step, or
add it to `.gitignore`. Without shared storage the cache is on your own machine.

Run `mise use github:mdevreeze/tt-cache` in the repository, without `-g`, to give everyone who works on it tt-cache through its `mise.toml`. `mise upgrade` updates it. mise
offers a release when it is a day old. Without mise, [unpack the archive](tt-dotnet/packaging/README.md#install) of a release.

### In GitHub Actions

```yaml
- uses: actions/checkout@v6
- uses: mdevreeze/tt-cache@main          # or a release
  with:
    run: build,test
    storage-url: ${{ vars.TT_CACHE_STORAGE_URL }}
    key-id: ${{ secrets.TT_CACHE_STORAGE_KEY_ID }}
    key-secret: ${{ secrets.TT_CACHE_STORAGE_KEY_SECRET }}
```

Set up the tools of your repository before it, as you do now, or let [mise](#tools-of-mise) do it. By default every branch writes to the shared cache; `write: protected` leaves that to
[protected branches](tt-cache/README.md#only-protected-branches-write). Leave out the last three lines to try it without shared storage: then every run starts empty.

### Tools of mise

If your repository has a `mise.lock`, `tt-cache run` and the GitHub Action first install the tools of your `mise.toml` that are missing, and build with them. The ones that mise compiles
come from the shared cache. There is nothing to add to the workflow above. To start:

```sh
mise lock        # again after each change of mise.toml. Commit mise.lock, and .mise/locks when there is one
```

See [which tools are cached, and how to turn this off](tt-cache/README.md#tools-of-mise).

### Share the cache

1. Make a bucket and two keys, one that writes and one that only reads: [Cloudflare R2](tt-cache/README.md#cloudflare-r2), [S3](tt-cache/README.md#s3) or
   [Azure](tt-cache/README.md#azure-configuration).
2. Give the address and the write key to GitHub Actions, as above.
3. Everyone else runs `tt-cache login <address>` once, with the read-only key.

## Measured

Clean builds of 20 open-source projects, each in a fresh container on a server with 6 CPUs, as in CI. The shared cache is on the same server.
"A new commit" is the average of five real commits of the project, most of which change code. The percentages compare with the build without tt-cache: under 100% is faster.

| What | Without | With, a new commit | With, nothing changed |
| --- | ---: | ---: | ---: |
| [TanStack Query](https://github.com/TanStack/query) (npm) | 117 s | 75 s (64%) | 8.4 s (7%) |
| [tRPC](https://github.com/trpc/trpc) (npm) | 65 s | 41 s (63%) | 2.0 s (3%) |
| [Tiptap](https://github.com/ueberdosis/tiptap) (npm) | 125 s | 48 s (38%) | 17.5 s (14%) |
| [Vue Router](https://github.com/vuejs/router) (npm) | 24 s | 25 s (107%) | 0.8 s (3%) |
| [Redux Toolkit](https://github.com/reduxjs/redux-toolkit) (npm) | 52 s | 55 s (107%) | 3.2 s (6%) |
| [Polly](https://github.com/App-vNext/Polly) (.NET) | 243 s | 179 s (73%) | 7.3 s (3%) |
| [Spectre.Console](https://github.com/spectreconsole/spectre.console) (.NET) | 57 s | 48 s (84%) | 1.9 s (3%) |
| [Serilog](https://github.com/serilog/serilog) (.NET) | 132 s | 81 s (62%) | 10.8 s (8%) |
| [FluentValidation](https://github.com/FluentValidation/FluentValidation) (.NET) | 25 s | 21 s (87%) | 1.5 s (6%) |
| [Jellyfin](https://github.com/jellyfin/jellyfin) (.NET) | 134 s | 104 s (77%) | 32 s (24%) |
| [just](https://github.com/casey/just) (Rust) | 38 s | 28 s (73%) | 2.7 s (7%) |
| [ripgrep](https://github.com/BurntSushi/ripgrep) (Rust) | 16.4 s | 10.6 s (65%) | 1.7 s (10%) |
| [bat](https://github.com/sharkdp/bat) (Rust) | 61 s | 29 s (48%) | 3.8 s (6%) |
| [Starship](https://github.com/starship/starship) (Rust) | 110 s | 75 s (68%) | 7.0 s (6%) |
| [Nushell](https://github.com/nushell/nushell) (Rust) | 654 s | 477 s (73%) | 68 s (10%) |
| [Flask](https://github.com/pallets/flask) (Python, tests) | 9.6 s | 8.3 s (86%) | 0.8 s (8%) |
| [Click](https://github.com/pallets/click) (Python, tests) | 17.7 s | 18.0 s (102%) | 1.0 s (6%) |
| [Werkzeug](https://github.com/pallets/werkzeug) (Python, tests) | 21 s | 24 s (110%) | 0.7 s (3%) |
| [Uvicorn](https://github.com/Kludex/uvicorn) (Python, tests) | 47 s | 48 s (103%) | not measured |
| [Jinja](https://github.com/pallets/jinja) (Python, tests) | 9.8 s | 9.3 s (95%) | 0.7 s (7%) |

Measured once, on December 31, 2026, with revision `8433d00`: a difference of up to about 10% can be chance. tt-cache gains little when one large task is most of
the work, because nearly every commit runs that task again. Uvicorn's missing time was lost because the server's clock was set back during that build.
See [how this is measured](bench/README.md) and [other measurements](docs/reference.md#measurements).

## More

- [Behavior, settings and limits](docs/reference.md)
- [Cache storage and credentials](tt-cache/README.md)
- [Decision log](docs/decisions.md)
- [Guide to the code](AGENTS.md)

## The name

"Turbo turbo" comes from [Kabouter Wesley](https://en.wikipedia.org/wiki/Kabouter_Wesley), the angry cartoon gnome by Jonas
Geirnaert. He meets a watering can that catches fire when someone says "turbo turbo".
[Watch the video](https://www.youtube.com/watch?v=hmmIl9aMz4I).

## License

[MIT](LICENSE)
