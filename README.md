![A cartoon gnome with a burning match runs past the words "turbo turbo"](docs/banner.jpg)

# Turbo Turbo Cache

`tt-cache` speeds up builds and tests by reusing results that were built before, on your machine, in CI and in the fresh folders
that AI agents work in. It runs on top of [Turborepo](https://turborepo.com) and keeps the shared cache in your own Azure Blob
Storage, Cloudflare R2 or Amazon S3.

- **No build files to write.** `tt-cache gen` reads your existing projects and generates the Turborepo setup in `.turboturbo/`.
- **JavaScript, TypeScript, Python, Rust and .NET**, with an extra cache for each Rust crate and C# project.
- **CI writes, everyone else reads.** Developers and pull requests from forks cannot change the shared cache.
- **The cache is never required.** If the storage is down, the build runs without it.

It is early software and runs on Linux only. Read the [known limits](docs/reference.md#known-limits) first.

## Start

You need Linux on x86_64, Git, [mise](https://mise.jdx.dev/installing-mise.html), and the tools your repository already builds with. JavaScript projects need a
`pnpm-lock.yaml`.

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

Set up the tools of your repository before it, as you do now. By default every branch writes to the shared cache; `write: protected` leaves that to
[protected branches](tt-cache/README.md#only-protected-branches-write). Leave out the last three lines to try it without shared storage: then every run starts empty.

### Tools of mise

With shared storage, `tt-cache mise install` does what `mise install` does, but takes the tools from the cache. Most is saved on tools that mise compiles. It needs a `mise.lock`.
See [which tools, and how it works in CI](tt-cache/README.md#tools-of-mise-tt-cache-mise-install).

### Share the cache

1. Make a bucket and two keys, one that writes and one that only reads: [Cloudflare R2](tt-cache/README.md#cloudflare-r2), [S3](tt-cache/README.md#s3) or
   [Azure](tt-cache/README.md#azure-configuration).
2. Give the address and the write key to GitHub Actions, as above.
3. Everyone else runs `tt-cache login <address>` once, with the read-only key.

## Measured

| What | Without | With |
| --- | ---: | ---: |
| Sample repository in four languages, fresh folder, everything already built by CI | 21.4 s | 4.1 s |
| OrchardCore (.NET), clean build after a one-line edit | 126.7 s | 102.7 s |

Small package installs can get slower. See [all measurements](docs/reference.md#measurements).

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
