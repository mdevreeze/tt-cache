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

## Try it

You need Bash, Git, Node, pnpm, Rust 1.89 or later to build tt-cache once, and the tools your repository already builds with.

```sh
git clone https://github.com/mdevreeze/tt-cache ~/tt-cache
cargo build --release --locked --manifest-path ~/tt-cache/crates/Cargo.toml
~/tt-cache/tt-cache/install-turbo.sh   # optional: else every fresh checkout installs Turborepo
cd your-repository
~/tt-cache/bin/tt-cache gen          # generate .turboturbo/, then commit it
~/tt-cache/bin/tt-cache run build    # or test, bundle, all
```

Without storage settings it uses a cache on your own machine. To share one, follow the setup for
[Azure](tt-cache/README.md#azure-configuration), [Cloudflare R2](tt-cache/README.md#cloudflare-r2) or [S3](tt-cache/README.md#s3).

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
