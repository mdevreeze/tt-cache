# Behavior, settings and limits

What tt-cache promises, the settings that need explaining, and what it does not do. Storage and credentials are in the
[cache README](../tt-cache/README.md), the reasons in the [decision log](decisions.md).

## Contract

- **Keys come from declared inputs**: project files, lockfiles, toolchains, listed environment variables and the `[[link]]` entries in
  `turboturbo.toml`. tt-cache does not prove what a build reads. `tt-cache verify` samples tasks, rebuilds them without a cache and compares.
- **tt-cache names the files that it missed.** In CI and in `tt-cache verify` on Linux, it sees which files of the repository a task opens, and the summary lists those that
  are not in its key, see [Files that no key has](#files-that-no-key-has).
- **An edit during a run does not get into the cache.** Outside CI, a result is stored only if its inputs are still what they were when the run started. Otherwise the log
  names the file, the task runs a second time without the cache, and the next run stores it.
- **tt-cache does not take over files it did not create.** `created.json` in its local files (below) lists its own outputs. Anything else in the output
  folder of a task that builds in place is reported as a `COLLISION`, and the task fails before it builds. Old output of a plain build counts too:
  delete it once, with the command in the message. Local .NET solution builds keep it, see [Local builds](#local-builds).
- **Local files are in `.turboturbo/local/node_modules/`**: state, logs, build folders and Turborepo's local cache. Prettier, ESLint and TypeScript skip a
  folder with that name. `.turboturbo/state/` has only the files that Turborepo hashes.
- **Secrets are not cached.** [policy.json](../tt-gen/policy.json) applies to inputs, outputs and archive members. A task that breaks it runs uncached.
- **Tasks run in the real project folder.** Products go to a tool-owned folder where the tool has an option for it (Cargo, MSBuild, uv);
  otherwise the task writes its declared outputs in place.
- **A JavaScript build that writes more than its declared outputs is not cached**, because a hit would leave files out. tt-cache takes the outputs from
  `package.json` (entries and `files`) and the `outDir` of TypeScript. The message names the files; list them with `outputs` (below).
- **A build waits for the packages that it is built with.** A JavaScript package that uses a released version of another one in the workspace, by
  `pnpm-lock.yaml`, does not wait for that one, and any change in its sources still rebuilds it. Python tests run from the sources, without a wheel.
- **Only a clean checkout writes to the shared cache.** Files that the repository's own install scripts make are allowed: their content is in the key of the
  project that they are in, or of every project. So is the folder of Git's hooks, which is in no key.
- **In CI, a run installs only the JavaScript packages that it needs.** Nothing when the shared cache has every task of the run, because nothing is built then. Otherwise,
  with pnpm and when only JavaScript projects are built, the packages of these projects, of the projects that they use, and of the root. The log says so. Set
  `TT_CACHE_INSTALL=always` to install everything: in a job whose later steps need other packages or what install scripts make, or when a build uses a
  package that no project of the run declares. A run that fills an empty store for [`tt-cache store`](../tt-cache/README.md) installs everything by itself.
- **In CI, pnpm checks a lockfile once, and not on every machine.** Since version 11, pnpm asks the registry about every package of the lockfile, and an install of some packages
  waits for that. It notes which lockfile passed, and under which rules. Trusted CI puts that note in the shared cache, and a later run with the same `pnpm-lock.yaml`,
  `pnpm-workspace.yaml`, `.npmrc` and version of pnpm gets it. The check stays on: a changed lockfile gets all of it, and so does a run with stricter rules.
- **What an install script makes is in the keys.** So the install is never skipped when a package that the tasks need, or the root, has an install script
  of its own (other than one for Git hooks). An install script of any other package does not count. A run outside CI always installs everything, except as below for npm.
- **In CI, the work folder of a task stays** in `.turboturbo/local/` until the machine is gone or the task runs again: deleting a Python environment took 0.2 s of every run.
- **One run at a time per checkout.** `gen`, `run` and `verify` wait for each other.

Reads that no key covers, unless you declare them. tt-cache [names](#files-that-no-key-has) the files among them after the task ran in CI:

- `include_str!`, `include_bytes!` and `#[path]` of files outside the crate
- hard-coded paths in tests, build scripts, MSBuild targets, analyzers and generators
- environment variables that are not in the language's hashed list
- a new file that appears during a run, and a file that changes and is back to its old content when the task ends
- in CI, a source that one task writes while another one reads it
- old files left in an in-place output folder, which are captured with the outputs
- the commit and the state of Git, which some build scripts put into a program: after a commit that changes no input, a hit still shows the older commit
- documentation and CI settings that no code of the project names, see [Documentation and CI settings](#documentation-and-ci-settings)

## `.turboturbo/`

`tt-cache run` writes this folder when it is missing, and again when the projects or the version of tt-cache changed. It says so, and never runs on an old
graph. So CI and developers may have different versions of tt-cache, but then they share less.

- **Commit it or ignore it.** A fresh checkout with the folder skips the search for projects: 0.1 s for a small repository, and 1 to 2 s for the 196 packages of
  TanStack Query. A large .NET solution was not measured. With `tt-cache gen --check` CI can insist that the committed files are up to date.
- `tt-cache gen` writes it without a build, and shows suggestions for `turboturbo.toml`.
- A file of your own in it that Turborepo reads, such as `turbo.jsonc`, stops the run: it would change the graph.

## `turboturbo.toml`

`[[link]]` is shown in the [mock monorepo](../fixtures/mock-monorepo/turboturbo.toml). The rest:

```toml
exclude = ["examples", "fuzz"]   # folders whose projects are not part of the build, also members of a Cargo workspace

[dotnet]
solution = "All.slnx"        # build the solution as one task, with a compile cache per project
compile_cache = true         # the default
project_cache = false        # experiment, see below

[[public_env]]               # a tracked .env file that holds settings only; without this it makes projects uncached
file = ".env"
reason = "PYTHONPATH for VS Code"

[[override]]                 # a tracked key file (.pem .key .pfx .p12) that may stay out of the key
project = "src/rust"            # for Rust, the folder of the workspace
secrets = "exclude"
reason = "self-signed localhost test certificate"

[[override]]                 # what a JavaScript build writes, relative to the package, instead of what tt-cache finds
project = "packages/app"
outputs = [".next/**", "public/sw.js"]

[[override]]                 # files that no task of a project reads, relative to its folder
project = "."
unread = ["*.md", ".github/**", "docs/**"]

[[override]]                 # files that its tasks read and that tt-cache missed, relative to its folder
project = "crates/app"
inputs = ["../../assets/banner.txt", "../../schemas/**"]
```

`inputs` goes into the key of every task of the project, and so of what depends on it. It takes files in Git, anywhere in the repository, also those that tt-cache leaves out by itself.
A pattern without a file, or with a secret file, is an error.

The content of a `public_env` file goes into every project's key, and an archive in the outputs may hold a copy of it. tt-cache refuses the entry if the file looks like it holds a credential, but
that check can miss one: read the file first.

## .NET solution builds

A solution is one Turborepo task. When it misses, `dotnet build` runs and each C# project restores its compiler outputs if the compiler's inputs
match. The summary counts hits and gives a reason for every uncached project. Other languages compile as usual.

**Not cached:** a project without `Deterministic`, with `ErrorLog`, `EmitCompilerGeneratedFiles`, a compiler response file, its own
`CoreCompile` or a custom compiler, and one that writes documentation from `<include>` comments. `<TtCompileCache>false</TtCompileCache>` opts a project out.

**On a hit**, compiler warnings are not shown again.

### Local builds

Outside CI, when an earlier build is on disk, tt-cache keeps `bin/` and `obj/` and lets MSBuild skip what is up to date. It uses the cache only
where MSBuild would compile. Such a run is not stored as a task result, and nothing is uploaded. MSBuild processes are reused as in a plain
build. `TT_CACHE_DEV=0` turns this off; delete `bin/` first if a plain build made it.

**Error `TT1001`**: a local build would overwrite a compiler output that git tracks. Write the file to an ignored path, stop tracking it, or
update it on purpose with a plain `dotnet build -c Release`.

### Other checkout folders

An entry works in any folder if the compiler's output cannot depend on the folder. The summary names the reason for the others
(`reusable only at this checkout path`). Common ones are an analyzer that does not come with .NET, Razor files and `[CallerFilePath]`.
One analyzer added to every project, such as StyleCop, therefore stops all sharing between folders. Two ways around it:

- one task per project, the default without `[dotnet] solution`
- the same checkout and NuGet folder as CI. A mount does it without root on the host; the mount point must exist, and
  `NUGET_PACKAGES` must be spelled as in CI:

  ```sh
  unshare --user --map-root-user --mount bash -c '
    mount --bind "$PWD" /home/runner/work/app/app && cd /home/runner/work/app/app &&
    NUGET_PACKAGES=/home/runner/.nuget/packages/ tt-cache run build'
  ```

Shared entries show `/_/src/File.cs` in stack traces and pdbs, so a debugger needs a source mapping from `/_/` to the checkout.
`<TtPathMap>false</TtPathMap>` keeps a project's real paths and ties it to its folder.

### Native library

Hashing and entry I/O run in Rust when a library built from the same sources is present, else in C# with the same results.
The [install package](../tt-dotnet/packaging/README.md) contains one.

| Setting | Effect |
| --- | --- |
| `tt-cache dotnet build-library <dir>` | builds a library with its stamp |
| `TT_CACHE_DNCACHE_NATIVE_DIR=<dir>` | uses that library |
| `TT_CACHE_DNCACHE_NATIVE=build` | builds one into the user cache if there is none (cargo 1.89 or later) |
| `TT_CACHE_DNCACHE_NATIVE=0` | no native code |

### Project cache (experiment)

`project_cache = true` also restores whole projects, for deterministic `Microsoft.NET.Sdk` libraries on SDK 10 in clean solution builds. Entries are local
and tied to the folder. The solution must support graph builds. Web projects, custom targets and copied content fall back to the
compile cache. Try it with `TT_CACHE_DEV=0 tt-cache run build --force`, twice, and compare the outputs before you rely on it.

## Documentation and CI settings

These files change often and are seldom read, so a change in one of them runs nothing, unless the code of the project can read it:

- `*.md` and `*.rst` directly in the folder of a project or of a member of its workspace, and anywhere in `docs/` or `doc/` there
- `.github`, `.gitlab`, `.circleci`, `.vscode`, `.idea`, `.devcontainer`, `.agents`, `.claude`, `.pre-commit-config.yaml` and `.readthedocs.yaml` there

Every run looks for code that can read them, in the project and in the projects that it uses:

- A file counts when its name is in the code, also in the data of a test, or when a link in the project leads to it. For a folder, its name counts.
- All files with an ending count when the code has something like `"*.md"`, `"{name}.md"` or `"md"`.
- All of these files count when the code lists the whole folder of the project, such as `WalkDir::new(".")` or `os.walk(".")`, or when `package.json` names a tool that
  reads them by itself, such as Docusaurus or Tailwind.
- A build of Rust code only reads files in macros, attributes and build scripts, so only names there count. For its tests all of the code does.
- In `pyproject.toml` and `package.json`, what is only for publishing, linters or other scripts does not count.

They always count for `lint`, and for `build` in Python, which packs the sources with their documentation. A task also runs again when a task that it needs does.

`.turboturbo/state/named/<project>.json` has the files that count (`<project>.build.json` for a build of Rust code). If one of them is never read, or for other files, use
`unread` (above). Then a wrong pattern gives a wrong hit: nothing checks it. The search does not see a read by a script in another language, or a list of the folder under a
path that is put together in a variable.

## Files that no key has

A task can open a file that tt-cache does not know about, such as one that `include_str!` takes from outside the crate. If only that file changes, the cache gives the old result. The
summary of a run in CI, and `tt-cache verify`, name such files, with the lines for `turboturbo.toml`:

```text
  NOT IN THE KEY: rust-app#build opened assets/banner.txt
       A change in such a file can give an old result from the cache. Declare it in turboturbo.toml, with `unread` instead of `inputs` if it does not matter:
       [[override]]
       project = "crates/app"
       inputs = ["../../assets/banner.txt"]
```

It is only a message: the result is stored, and the run or `verify` does not fail for it.

- **Only tasks that run are seen**, not those from the cache. `verify` runs a sample of the tasks with outputs, so no tests.
- **Only opened files in Git count.** Not seen: whether a file exists, the list of a folder, variables, the network, and files outside the repository.
- **Opened is not always used.** A tool can open a file to look whether it matters. Files that pin tools, the lockfile of the JavaScript packages and `.gitignore` are never named: the keys have the versions, or they decide
  only what Git leaves out. Neither are the `package.json`, `.npmrc`, `pyproject.toml` and `Cargo.toml` of other projects in the same language: package managers open all of
  them. A test that reads one itself is not found.
- **Linux does not say which process opened a file.** So a file is not named when a task that ran at the same time has it in its key, or is not cached. When several could have opened it, all
  are named. `TT_CACHE_WATCH=1 tt-cache run <tasks> --force --concurrency=1` runs one at a time and misses none of these.
- **Outside CI it is off**, because editors open files too. `TT_CACHE_WATCH=1` turns it on for a run, `TT_CACHE_WATCH=0` turns it off in CI.
- **Linux only.** Elsewhere nothing is watched.

## Rust workspaces

A Cargo workspace is one project: `build` runs `cargo build --workspace` and `test` runs `cargo test --workspace`. Any change in a member runs both again,
and sccache then supplies the crates that did not change. The key has the folders of the members, the manifests and lockfile, and crates with a path outside
the workspace. When the workspace folder is a crate itself, the key has everything in it. A crate that cannot build with the others, for example because it is
for another platform, goes in `exclude`: tt-cache passes it to Cargo as `--exclude`. The project has the name of the crate in the workspace folder, else of
that folder.

## Rust and JavaScript in other folders

- A Rust crate is shared between folders only if its output cannot depend on the folder. If the
  [sccache wrapper](../tt-cache/sccache-wrap/sccache) cannot tell, the answer is no. sccache does not cache binaries, tests, build scripts and
  procedural macros. Your own `RUSTFLAGS` replaces tt-cache's path remapping, so nothing is shared then.
- A task output that contains the folder's path is refused in another folder and built there. A path that is escaped, or put together
  at run time, is not found.
- A `NODE_PATH` in your environment makes the JavaScript tasks miss.

## npm, Yarn and Bun

tt-cache uses the package manager that `packageManager` or `devEngines.packageManager` in the root `package.json` names, else the one whose lockfile is there. It never changes the
lockfile: `npm ci`, `yarn install --immutable` (`--frozen-lockfile` in Yarn 1) or `bun install --frozen-lockfile`. What differs from pnpm:

- **A change of the lockfile runs every JavaScript task again.** These package managers can put all packages in one folder, where each project also finds what others declare.
  TypeScript, for example, reads every `@types` package there. With pnpm only the projects that use a changed package run again.
- **An install is whole or left out**, for the same reason.
- **A workspace package that a project uses without declaring it is not in the key** of that project, and is not built first. pnpm does not let a project find one. Declare it.
- **A build waits for each workspace package that it names**, also when it uses a released version of it.
- **npm outside CI:** `npm ci` removes and installs everything, so a run leaves it out while the lockfile, each `package.json`, `.npmrc` and `node_modules` are as the last run left them.
  With an install script in the repository, such as `patch-package`, every run installs.
- **Files in `patches/` are in every key**, because these lockfiles do not say what is in a patch.
- **Variables in `.yarnrc.yml`** without a default, such as `${NPM_TOKEN}`, are empty in a task. The install gets the real ones.
- The [package stores](../tt-cache/README.md) are only for pnpm.

## Diagnostics

| Setting | Shows |
| --- | --- |
| `TT_CACHE_WATCH=1` | files that a task opened and that no key has, also outside CI |
| `TT_CACHE_PROFILE=1` | the time of each phase, in the summary |
| `TT_CACHE_DNCACHE_DEBUG=<dir>` | what went into each .NET compile key |
| `TT_CACHE_SCCACHE_LOG=<file>` | why each Rust crate is shared or not |

## Measurements

Measured in December 2026. Compare numbers within a row only: machines and versions differ between rows.

| What | Without | With |
| --- | ---: | ---: |
| Mock monorepo, 14 tasks, fresh folder without Docker, everything in CI's cache (one run) | 21.4 s | 4.1 s |
| OrchardCore, clean build after a one-line edit, compile cache off and on, 4 cores | 126.7 s | 102.7 s |
| OrchardCore, clean build with every compile cached, before and after the overhead fixes | 62.9 s | 43.7 s |
| 40-build C# fixture, clean, plain `dotnet build` and warm compile cache, 12 cores | 25.3 s | 9.4 s |
| Rust fixture on GitHub runners, no cache and warm sccache | 19.1 s | 7.3 s |
| pnpm install on GitHub runners, fresh and from a restored store | 1.5 s | 3.4 s |
| uv install on GitHub runners, fresh and from a restored store | 0.8 s | 4.4 s |
| `mise install` of `just` 1.45.0, compiled, and `tt-cache mise install` with it in the cache, storage on the same machine (one run) | 59.2 s | 0.1 s |

An edit to a public API recompiles every dependent project. On OrchardCore the cache was then no faster than a plain build.

## Known limits

- A build that is killed together with everything around it (`kill -9` of the whole run, a crash of the machine) leaves its half-written output.
  The next run cannot tell it from your files and refuses until you delete it. After Ctrl-C or a failed build this does not happen.
- A Mac shares task results only with Macs of the same major version of macOS, because the key holds the platform. So Linux CI does not fill the
  cache for Macs: that needs a CI job on a Mac runner. There is no package for Intel Macs.
- On macOS, a process that a task starts in a session of its own and leaves behind is not seen, so it can go on writing after the task. On Linux tt-cache
  waits for it or ends it.
- On macOS, the stored Rust programs have no line numbers in a backtrace and no sources in a debugger. That information is in object files that the program
  names by their full paths, which would tie the program to one folder. For debugging, build with plain `cargo build`.
- On macOS, `tt-cache verify` cannot check a task whose outputs name the folder that they were built in. That needs a mount that only Linux has.
- JavaScript projects are found when `package.json` and the lockfile are in the root of the repository. See [npm, Yarn and Bun](#npm-yarn-and-bun).
- The files in `.turboturbo/`, such as `manifest.json` and `turbo.json`, are not in Prettier's style. Put `.turboturbo/` in `.prettierignore`.
- A symlink in the outputs keeps the task out of the cache. A task that reads a copy of those outputs gets the linked file, but no linked folder.
- A .NET project that builds in place and refers to a project that asks for a `packages.lock.json` but has none fails. Commit the lockfile.
