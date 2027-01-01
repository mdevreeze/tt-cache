# tt-cache install package

One archive for each platform, with tt-cache, its [Rust program](../../crates/AGENTS.md), the native library and the MSBuild task of the [.NET compile cache](../AGENTS.md), built from the same
commit, with Turborepo and sccache. A machine that installs it needs no Rust toolchain or Node, and downloads nothing in a run.

```sh
tt-dotnet/packaging/package.sh --out dist --check-reproducible   # committed files of HEAD (or --ref <commit>)
tt-dotnet/packaging/smoke.sh dist/tt-cache-x86_64-linux.tar.gz
```

On Linux both need docker or podman (`CONTAINER_ENGINE` picks one) and network. On a Mac with Apple silicon the same commands build and try
`tt-cache-aarch64-macos.tar.gz`, without a container: they need the Xcode command line tools, and the smoke a .NET that has only SDK 10, and Node. `package.sh` also needs git. The
[workflow](../../.github/workflows/tt-native-package.yml) runs the two commands, and tries the [GitHub Action](../../action.yml) with the result. On `main` it then
publishes a pre-release, `v0.1.<number of the run>`, installs it with mise, and makes it the latest release.

## Install

`mise use -g github:mdevreeze/tt-cache` does it for one user. Without mise, or for a whole machine or an image:

```sh
curl -fsSLO https://github.com/mdevreeze/tt-cache/releases/latest/download/tt-cache-x86_64-linux.tar.gz
curl -fsSLO https://github.com/mdevreeze/tt-cache/releases/latest/download/tt-cache-x86_64-linux.tar.gz.sha256
sha256sum -c tt-cache-x86_64-linux.tar.gz.sha256
tar -xzf tt-cache-x86_64-linux.tar.gz -C /opt
ln -s /opt/tt-cache/bin/tt-cache /usr/local/bin/tt-cache
```

On a Mac the file is `tt-cache-aarch64-macos.tar.gz`, and `shasum -a 256 -c` checks it. The programs are not notarized. macOS asks about that only for a file that a
browser downloaded, not for one from curl or mise.

Nothing else to set: tt-cache uses the library in its own `tt-dotnet/prebuilt/` if its stamp matches the packaged sources. If it
does not, tt-cache says so and falls back to a library built earlier on that machine, else to managed code. The install can be
read only. `TT_CACHE_DNCACHE_NATIVE_DIR=<dir>` replaces the bundled library with the one in `<dir>` (no fallback to the bundled
one), and `TT_CACHE_DNCACHE_NATIVE=0` turns native code off.

| In the package | |
| --- | --- |
| `libexec/tt-cache` | The Rust program, which `bin/tt-cache` starts |
| `libexec/turbo-<version>` | Turborepo, from npm (27 MB of the download) |
| `libexec/sccache` | sccache, from its GitHub release |
| `bin/`, `tt-gen/`, `tt-cache/`, `tt-dotnet/*.cs` | tt-cache itself, without tests |
| `tt-dotnet/native/` | The library's sources. Required: tt-cache hashes them to check the library's stamp |
| `tt-dotnet/prebuilt/<platform>/` | `libtt_dncache_native.so` (`.dylib` on macOS) and its stamp, as `tt-cache dotnet build-library` wrote them |
| `tt-dotnet/prebuilt/msbuild/` | The MSBuild task, compiled with .NET SDK 10. SDK 11 loads it too. For SDK 9 tt-cache compiles its own on first use |
| `PACKAGE.json` | Version, commit, stamp, oldest glibc or macOS, Rust version and build image |
| `LICENSE`, `THIRD-PARTY-NOTICES.txt`, `THIRD-PARTY-LICENSES/` | tt-cache's license, and the [notices](#third-party-notices) of what the library and the program contain |

The library and the sources only work together. Replace the whole install when you upgrade.

## Consumer prerequisites

- Linux x86_64 with glibc 2.28 or later (RHEL/AlmaLinux 8 and newer), or macOS 14 or later on Apple silicon.
- `bash` and `git`.
- The .NET SDK the repository builds with. The package smoke uses only .NET 10.

## What is tested

| Target | State |
| --- | --- |
| AlmaLinux 8.10, glibc 2.28, .NET SDK 10.0.116, no Python, pnpm, cargo or rustc | `smoke.sh`: tt-cache finds its Rust program and the bundled library by itself; it writes entries and restores them; `TT_CACHE_DNCACHE_NATIVE_DIR` replaces it; managed code reads the entries too |
| glibc 2.27 (Ubuntu 18.04) and 2.17 (CentOS 7) | Unsupported. A forced immediate-binding load fails on `statx@GLIBC_2.28` |
| macOS 15 on Apple silicon, .NET SDK 10.0.405 | `smoke.sh`, the same checks. The runner has Python |
| macOS 14, and later than 15 | Expected to work, not tested. The library and the program are built for 14.0 |
| Intel Macs | Unsupported: no artifact and no test |
| Other glibc distributions from 2.28 on | Expected to work, not tested |
| Linux on aarch64 | Unsupported: `package.sh` refuses to build there; no artifact and no test |
| musl (Alpine) | Unsupported and not tested |

## Pins and reproducibility

The build image (`manylinux_2_28`, by digest), `rustup-init` (by SHA-256) and the Rust version are at the top of
[package.sh](package.sh), with the .NET SDK (by SHA-512) that compiles the MSBuild task. Turborepo and sccache are pinned in
[install-turbo.sh](../../tt-cache/install-turbo.sh) and [install-sccache.sh](../../tt-cache/install-sccache.sh) (by SHA-256). Crates come from `Cargo.lock` (`--locked`). The consumer's base image is pinned by digest in
[smoke.sh](smoke.sh); the packages installed on it are not pinned.

The selected commit supplies the application sources, toolchain pins, build script and notice generator.
`--check-reproducible` builds in two fresh containers and compares the archives byte for byte. On a Mac it builds twice in the same folder, with the installed
Xcode tools, which are not pinned. That covers one commit on one host. Builds on different hosts or days have not been compared. A commit that changes no source still gets another archive,
because the archive carries the commit id and time.

## Third-party notices

[notices.py](notices.py) writes them inside the build container, from what built the library:

- `THIRD-PARTY-NOTICES.txt`: each crate that `cargo metadata --locked` links into the library or program on that platform (normal
  dependencies; no build or dev dependencies, no proc macros), with its license expression, every license and notice file of
  its published source, and the copyright lines of its source file headers.
- `THIRD-PARTY-LICENSES/rust-std/`: the pinned toolchain's `COPYRIGHT-library.html` and the license texts for the statically
  linked Rust standard library.

Turborepo (MIT) and sccache (Apache-2.0) are not linked in. Their licenses are `libexec/turbo-<version>.LICENSE` and `libexec/sccache.LICENSE`.

The build fails on a new crate without a license file, and on a license expression that is not in `REVIEWED` in notices.py.
"Reviewed" means someone listed it here, not that a lawyer did. This is a collection of upstream texts, not legal advice.

Expressions that are not the usual MIT or Apache-2.0 choice, as of the current `Cargo.lock`:

| Crate | Expression | Note |
| --- | --- | --- |
| `ring` | `Apache-2.0 AND ISC` | Both apply; there is no choice. It includes code from BoringSSL, fiat-crypto and once_cell, each with its own file |
| `untrusted` | `ISC` | |
| `zlib-rs` | `Zlib` | |
| `constant_time_eq` | `CC0-1.0 OR MIT-0 OR Apache-2.0` | |
| `memchr` | `Unlicense OR MIT` | |
| `aws-lc-sys`, `aws-lc-rs` | several, all of them apply (`ISC AND ... AND BSD-3-Clause ...`) | TLS of the Rust program. Amazon's fork of BoringSSL, C and assembly |
| `subtle`, `matchit` | `BSD-3-Clause`, `MIT AND BSD-3-Clause` | |
| `libbz2-rs-sys` | `bzip2-1.0.6` | The license of bzip2, like BSD |
| `fiemap` | `BSD-2-Clause` | |
| `adler2`, `miniz_oxide` | `0BSD OR MIT OR Apache-2.0`, `MIT OR Zlib OR Apache-2.0` | |
| `liblzma-sys` | `MIT OR Apache-2.0` | It contains liblzma in C, which is `0BSD`. Its GPL files are for tools that are not built |
| `objc2-core-foundation`, `objc2-io-kit` | `Zlib OR Apache-2.0 OR MIT` | macOS only. The published crates hold no license text, so notices.py adds that of MIT |
| `icu_*`, `zerovec` and related | `Unicode-3.0` | Host names in URLs |

Where a license offers a choice, tt-cache uses the crate under MIT if that is offered, else under Apache-2.0. All the texts are included.

Parts that are not crates:

- `ring` and `aws-lc-sys` contain fiat-crypto, whose license refers to an `AUTHORS` file that the crates do not hold. notices.py adds it.
- On Linux the C toolchain links small parts of GCC's runtime (startup objects, `libgcc`). The
  [GCC Runtime Library Exception](https://github.com/gcc-mirror/gcc/blob/releases/gcc-14/COPYING.RUNTIME) lets the result be distributed under any terms if it was compiled
  with GCC and GPL-compatible software, or without anything based on GCC. The C code is compiled by GCC alone and the Rust code by rustc. The startup objects of the
  GNU C Library carry a similar permission in their sources. The notices name both.
- The Rust project's document is not filtered by target, so it names code that neither file can contain, for example an MPL-2.0 crate for the SGX target.

One open point: Turborepo and sccache are the unchanged programs that their projects publish. They contain some 540 and 300 crates of others, and
their projects ship no notices for those, only their own license. So this package has none either.
