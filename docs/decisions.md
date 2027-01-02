# Decision log

One entry per decision, newest first. Each entry says what was decided, why, and what it changes. Superseded entries stay, marked as such.

## 2027-01-02 · The benchmark times a normal build of every commit in short projects, and replays three commits

Michael chose it. One normal build stood for all commits of a project. But a commit can make the tests of its project slower, and two builds of the same commit differ by a second or more:
in a build of 20 s, that decides whether tt-cache looks faster or slower.

- **Each commit has its own normal build** in the 11 projects that build in under a minute. They also have the ones that gain least. That takes about 16 minutes. The other nine would take about 80 minutes more.
- **Three commits and not five**, to make up for it: a full run gets about half an hour shorter. They are the first three of the five, so they were not picked by their results, and the
  seconds of each one still compare with older runs. The only commit that changed just documentation (Flask) is gone with the others.
- **The means and the KPIs do not compare with older runs.** With the first three commits only, the run of `30e512c` has 15 projects of 20 that build faster, and not 17.

## 2027-01-02 · pnpm checks a lockfile once in CI

Since version 11, pnpm asks the registry about every package of the lockfile: how old it is, and whether its checksum and address are right. A full install does that while it downloads.
An install of some packages, which a run in CI does, waits for it first. Every new machine paid that again. pnpm notes in its cache folder which lockfile passed, so CI now keeps that note.

- **The check stays on.** To turn it off (`trustLockfile`) would save the same time, and would let a changed lockfile bring in a package that nobody checked.
- **The name of the note has the exact lockfile**, `pnpm-workspace.yaml`, `.npmrc` and the version of pnpm. A changed lockfile finds no note, so all of it is checked. The note also
  has pnpm's own checksum of the lockfile and the rules, and pnpm compares these again. So stricter rules in the environment also give a full check.
- **Only trusted CI saves it**, after the checks that decide whether a run may write. It is less than 2 KB, and has no path or time of the machine.
- **Tried with pnpm 11.7, 11.23, 12.4, 12.15, 12.29 and 12.31**: each takes the note for the same lockfile, and checks everything again after one letter of a checksum changed.
  An older pnpm 11 keeps no note, so it checks everything, as before.
- **A machine that has a note about the lockfile keeps its own**, and a developer's run does not use the shared one.
- **A cache folder that is set elsewhere** than `XDG_CACHE_HOME`, with pnpm's `cacheDir`, gets no note. Then pnpm checks everything, as before.

## 2027-01-02 · Checksums in parallel, and one start of Turborepo less

Michael asked for the cause of the slowest checksum, Tiptap's with 2.5 to 2.9 s on the VPS, and to do the checksums in parallel. On the machine where this was measured, Tiptap took 1.5 to 1.9 s,
and now 0.6 to 0.8 s.

- **The search for names of documentation in the code runs side by side** for the projects and for the files of one project. It took 0.4 s in Tiptap, one project after the other. It also
  looks for plain text before it uses a regular expression, which is slow in files with many letters that are not English.
- **The list of files that Git does not track is made at the same time.**
- **No decision before an install that is needed anyway.** Tiptap has an install script, `prepare`, so every run installs, and the decision counts only after that.
- **Turborepo no longer makes a plan to find the largest artifact.** Its one time limit for all downloads followed from that. Now that limit is long, and the cache service, which knows
  the size of what it passes on, gives up on slow downloads: after 3 s without an answer, or 3 s and the time that the largest artifact so far takes at 4 MiB/s. This saves every
  run without a plan one start of Turborepo, in all languages. `tt-cache service sizes`, `TT_CACHE_SIZE_BUDGET` and `TT_CACHE_REMOTE_UPLOAD_SIZE_HINT` are gone.
- **What is left** in Tiptap is two starts of Turborepo: one to see which packages the install needs, and one to run the tasks.

## 2027-01-01 · Faster checksums, from JavaScript on

Michael asked for it, because every run pays that time. TanStack Query was the slowest. In a test workspace of that size, with 156 projects, the checksums took 2.4 s, and now 1.0 s. A
repeat run that found a leftover file took 3.0 s, and now 1.1 s.

- **The lockfile of pnpm is read once**, and not again for each project.
- **Node and the package manager are asked for their versions at the start of a run**, while it does other work. A pnpm that starts the version that `packageManager` names takes
  over half a second. The answer is never kept for a later run: settings outside the checkout can change it, and a wrong version in a key can give a wrong result.
- **Turborepo gets two patterns for the secrets of a folder**, and not one for each name with a class for each letter. It spent most of its time on these patterns. They leave out the same
  files, and a test asks Turborepo.
- **What may be cached is decided once** when nothing has to be installed. And pnpm is only asked where its store is when a leftover file can be in one.
- **What is left** is mostly one start of pnpm and two of Turborepo: one to look for the tasks in the cache, and one to run them.

## 2027-01-01 · KPIs, and a timer for the checksums

Michael asked for KPIs, and added the time for checksums and the average build time saved. They are in [kpis.md](kpis.md) with their targets.

- **Checksum time runs until the first task starts**, without installs. A user pays that part in every run, also when nothing comes from the cache. Turborepo does not report
  how long it hashes, but it has read all files before its first task: with 5.4 GB of new files, the first task started after 3 to 4 seconds, also when it came from the cache.
- **Every run shows it**, in the summary, and the benchmark measures it in a fresh checkout and in a repeat run.
- **The benchmark report starts with the KPIs that it measures.** It also names the CPU, the system and the disk, because a time says little without the machine.
- **The average counts each project the same.** As a share of all seconds it would depend most on Nushell, which takes a third of the time of all normal builds.

## 2026-12-31 · tt-cache runs on macOS

Michael asked for it: developers work on Macs, and until now tt-cache only ran in CI and on Linux.

- **Apple silicon and macOS 14 or later.** An Intel Mac would need another package and another runner.
- **No results shared between Linux and macOS.** The key holds the platform, and on macOS its major version. Outputs can differ, and nothing tells tt-cache which do not.
- **Processes come from the `sysinfo` crate**, not from `ps`: that is a setuid program, which the sandboxes of agents block, and it joins arguments with spaces.
- **Orphans are found by session and group.** macOS has nothing like Linux's child subreaper. A process that makes a session of its own can hide; the
  [known limits](reference.md#known-limits) say so.
- **Scripts keep to bash 3.2 and BSD tools**, which every Mac has. So nobody has to install GNU tools.
- **Tests run on GitHub's Mac runners**, for pull requests and on `main`: the Rust suite, the service, sccache, mise, `tt-cache run`, the mock monorepo and the package. The long .NET
  suite runs on Linux only; the package's smoke test covers .NET on a Mac.

## 2026-12-31 · tt-cache names the files that it missed

Michael asked for it, after mise's use of strace as an example. A task could read a file that no key has, and nobody knew before a hit gave an old result. In TanStack Query it found
one at once: the build of every package reads `scripts/getTsdownConfig.js`. This is the first part of [issue 28](https://github.com/mdevreeze/tt-cache/issues/28). The keys themselves do not follow from what a task opened.

- **inotify, not strace or a preloaded library.** The kernel says which files in a folder were opened. It needs no other program and no rights, sees static programs such as esbuild, and
  costs little: the tests of click took 7.05 s without and 7.18 s with it, on average of four runs. strace made the tests of Redux Toolkit almost three times as slow.
- **What that costs:** Linux does not say which process it was. So a run in CI does not name what a task at the same time may have read, `tt-cache verify` runs one task at a time, and
  outside CI, where editors open files too, it is off.
- **A message, not a refusal.** Tools open files that do not matter, and then every such build would run uncached.
- **`inputs` in `turboturbo.toml`** is new: until now a file outside the project could not be declared at all. Its files go into the state that already has the documentation that code
  names, so they also work for files that the patterns leave out.
- **The manifests of other projects are left out**, because package managers open all of them for every task.

## 2026-12-31 · npm, Yarn and Bun

Michael asked for them, because only projects with pnpm ran. The generator now finds the package manager once, and writes it into the manifest for all later steps.

- **The whole lockfile is in the key of every JavaScript project**, not the part that the project declares, as with pnpm. In the one `node_modules` that npm, Yarn and Bun can make, a project
  also reads what others declare: TypeScript takes in every `@types` package there without being asked. A part would give wrong hits. The price is that an update of any package builds
  all of them again.
- **No install of only some packages**, for the same reason: the result of a build would depend on what the run left out. An install that is not needed at all is still left out.
- **`npm ci` only when something changed.** It removes `node_modules` first, which on a developer's machine would happen in every run. An install script can read files that nobody
  knows, so a repository with one installs every time.
- **What `package.json` names counts before the lockfiles.** With several lockfiles and no name, the order is pnpm, Bun, Yarn, npm, and a warning says so.
- **No package stores for them.** Restoring those of pnpm and uv was slower than a fresh install on GitHub's runners.

## 2026-12-31 · An edit during a run does not get into the cache

Turborepo makes all keys before the first task. So an edit during a build stored the output of the new source under the key of the old one, and a later run with the old source
got the wrong output. The comparison with mise, which checks this, brought it up.

- **Outside CI only.** In CI nobody edits the checkout. A task there can change its own tracked source, for example the documentation file of a .NET project, but that follows from its
  inputs, so the result belongs to the key. To refuse it would build such a solution twice in every CI run. Only CI writes to the shared cache, so the check protects the local one.
- **Compared by content, with Git.** `tt-cache run` notes the commit and the checksums of what differs from it. After a task, `git diff` against that commit names the changed files, so a
  commit or a checkout during the run does not confuse it. In a repository of 20,000 files this took 0.06 s for a task.
- **A task that writes the same bytes to a source stays cached.** So a change that is undone before the task ends is not seen.
- **New files do not count**: tasks write some, and Git does not know whose they are.
- **It is a refusal like any other**: the task and what needs it run again uncached. But it is not remembered, because it says nothing about these inputs.

## 2026-12-31 · A setting that lets only protected branches write

Michael chose this after a comparison with mise, whose task cache only takes results from protected branches. In tt-cache every branch of the repository could write, if its CI
had the write key.

- **`TT_CACHE_WRITE=protected`**, a value of the setting that was there and not a new one: a typing error, or an older tt-cache, then writes nothing. In the GitHub Action
  it is `write: protected`.
- **Not the default.** Pull requests that leave their results for the merge are worth much in a repository where everyone who can push is trusted, as in this one.
- **On GitHub only a push, a schedule or a manual run counts.** `workflow_run` and `issue_comment` also run on the default branch, but often build the code of a pull request.
- **Never on Azure Pipelines**, which does not tell a job whether its branch is protected.
- **It is no security boundary**: a branch can change its own workflow. The [README](../tt-cache/README.md#only-protected-branches-write) says how to keep the write key from
  other branches.

## 2026-12-31 · A run installs the tools of mise

Michael asked for it, because the caching of mise took steps of its own. With a `mise.lock`, `tt-cache run` and the GitHub Action now install the missing tools of the repository
themselves, so developers need `login` and `run`, and CI one step.

- **The run builds with what `mise env` sets**, also in a shell that did not activate mise. So the versions of the tools, which are in the keys, are the same for everybody.
- **Only with a `mise.lock`.** It is the sign that the repository leaves its tools to mise, and without it nothing of mise is cached.
- **Only the tools of the repository.** Those in a user's own configuration are in no lockfile, and `mise install --locked` fails on them.
- **A failed install fails the run**, as with pnpm: another version of a tool would build something else. A mise that is missing or does not trust the folder is only a message,
  because the repository was built without mise's tools until now.
- **The action takes mise from mise's own action**, pinned to a commit.

## 2026-12-31 · mise installs what it only downloads

Michael chose to reuse what mise does for these tools, after a comparison with mise's own code. `tt-cache mise install` now caches only what mise compiles: `cargo:`, `go:`,
`gem:`, and a Ruby that has no compiled download.

- **The gain was small.** Node and ripgrep took 1.7 to 3.4 s with mise and 0.6 s from the cache, with the storage on the same machine. `npm:prettier` takes 0.2 to 0.7 s with mise.
  Storage at a distance costs more: on GitHub's runners, restoring the stores of pnpm and uv was slower than installing.
- **What is lost:** a fresh computer now needs the servers of each download, such as GitHub's, to be up.
- **What is gone:** the keys for downloads, `npm:` tools, and the exception for files that look private in a public download.

## 2026-12-31 · The tools that mise installs come from the shared cache

Superseded in part by the entry above: downloads are left to mise.

Michael asked for the caching of mise as the next step. This was read as: the tools that mise installs, not the results of mise's tasks, for which mise has a remote cache protocol of its own.
On 4 CPUs, with a stand-in for the storage on the same machine: `just`, compiled by the `cargo:` backend, 59.2 s with mise and 0.1 s from the cache; Node and ripgrep, which are
downloads, 1.7 to 3.4 s and 0.6 s.

- **A command, `tt-cache mise install`**, in place of `mise install`. mise takes a tool as installed when its folder is there, and makes its links and shims itself.
- **An entry for each tool, not one for the whole folder.** A new version of one tool leaves the others, and repositories share them.
- **`mise.lock` is the source of the key.** Without an entry, nobody knows before the install what a tool will be. A backend whose installs reach outside their folder, or change without a
  new version, is never cached: a list says which are known.
- **In the folders of mise itself**, not in a store of the job as for pnpm: other steps and shells must find the tools. So only what mise installed in that run is uploaded.
- **A tool with its own path in it** has a second name with that path. So it is found only where it works.

`tt-cache run` did not call it at first. It does now, see above.

## 2026-12-31 · mise installs tt-cache, not a script of our own

Michael found an install script not ideal, and chose mise first from the alternatives, also because tt-cache may later help with caching what mise installs
(see above).

- **`mise use -g github:mdevreeze/tt-cache`** installs a release straight from GitHub. mise checks its SHA-256, puts it in the PATH, updates it, and can pin it in a repository's
  `mise.toml`. `install.sh` is gone. Who has no mise unpacks the archive.
- **mise passes over releases that are less than a day old** (its `minimum_release_age`). Naming the version, as in `@0.1.42`, installs one at once.
- **A release starts as a pre-release.** The workflow installs it with mise, and only then makes it the latest.
- **The GitHub Action downloads the archive itself** and checks it, so a workflow does not need mise.
- **License notices.** Where a crate offers a choice, we use MIT, else Apache-2.0. The authors of fiat-crypto and the runtime parts of GCC and the GNU C Library are in the notices, and
  the search for copyright lines finds the ones it missed. What stays open is in the [packaging README](../tt-dotnet/packaging/README.md#third-party-notices).

## 2026-12-31 · Install with one line, and nothing to do before the first run

Michael asked to make installing and onboarding much easier, and faster. A new user had to clone this repository, build it for three minutes with a new enough Rust, install Node and
pnpm (also for a repository in Rust or Python), download Turborepo and sccache with two scripts, run `gen`, and commit the result.

- **Releases.** Every change of the package on `main` becomes a public release after its tests, `v0.1.<run>`. (It had an install script, which mise replaced: see above.) sccache is in
  the package too, because without it a Rust workspace gets little from the cache. The open points about licenses are in the entry above.
- **A GitHub Action** in this repository, which installs the release and runs the tasks. Only that step gets the keys.
- **`run` writes `.turboturbo/` itself**, when it is missing or out of date, also in CI. It refused before, and `TT_CACHE_AUTO_GEN=1` turned that off. A run never uses an old graph
  either way, and a refusal only made the user type the command that the message named. What is lost: CI does not notice by itself that the committed files are old.
  `gen --check` is there for that. So the folder may also stay out of Git.
- **No pnpm for our own workspace.** Turborepo starts each task as `pnpm run <task>`. That is now a small script, `tt-gen/start/pnpm`. A task starts 0.6 s sooner, `gen` asks no
  registry, and the generated files no longer depend on the pnpm of the machine that made them. The projects still get the real pnpm.
- **`tt-cache login <address>` and `tt-cache check-storage`** instead of paths to scripts.

Every cached result is built once more after this change, because the generated files are in the keys.

## 2026-12-30 · What tt-cache adds to a build that runs again

Michael asked for ways to speed up the eight projects of the benchmark that are slower with tt-cache, without building for edge cases. A sub-agent looked at each. In these
projects one large task takes nearly all of the time and most commits change its sources, so it has to run. What is left is what tt-cache adds. In seconds on 4 CPUs, one
next commit, the mean of three rounds; the normal build is of the same commit:

| Project | Normal | Before | After | Full cache, before and after |
| --- | ---: | ---: | ---: | ---: |
| Flask | 4.1 | 5.3 | 4.5 | 1.1, 0.4 |
| Jinja | 4.1 | 5.2 | 4.4 | 1.0, 0.5 |
| Click | 8.6 | 9.7 | 9.0 | 1.2, 0.7 |
| Werkzeug | 10.7 | 11.7 | 11.1 | 1.0, 0.4 |
| uvicorn | 38.2 | 39.1 | 38.3 | 1.2, 0.4 |
| FluentValidation | 14.3 | 15.8 | 14.5 | 1.2, 0.8 |
| Vue Router | 9.3 | 11.6 | 10.7 | 4.1, 0.6 |
| Redux Toolkit | 21.6 | 24.2 | 23.1 | 2.6, 2.0 |

- **Turborepo comes with tt-cache**, as sccache does. Every run in a fresh checkout installed it with pnpm, for 0.6 to 1.3 s. `install-turbo.sh` puts it next to tt-cache, and it is in the
  install package. Without it a run installs it as before. A job that downloads tt-cache each time now downloads these 27 MB there, and the benchmark does not count that.
- **The MSBuild task comes compiled**, made with SDK 10 for SDK 10 and newer. Each fresh machine compiled it before the first solution build, for 1.4 s.
- **pnpm only starts the tasks.** It started the version that the project pins for that, and looked for packages: `pmOnFail` and `verifyDepsBeforeRun` in the generated workspace.
- **In CI nobody waits until a work folder is deleted**, such as the environment of a Python task: 0.2 s.
- **`.agents` and `.claude` count as settings**, like `.github`. pnpm 12 can write links to skills there in an install. They were in the key of every task, so the look into the cache
  before the install found nothing, and Vue Router installed its packages with a hit for every task. The rule for files that an install makes is now the same as for files in Git.

Not done: to download packages while something else goes on (no gain in most rounds), to cache Python environments, bytecode or uv's store (as slow as a download), to run the tests of a
project in parallel or in parts (it changes what the project tests), and to give Vue Router and Redux Toolkit finer tasks (that needs to know what each step reads, issue 28).

The next commits of the benchmark are compared with the normal build of the base commit. For uvicorn that is wrong by up to 14 points either way: its tests take 28 to 40 s, depending on
how pytest-xdist spreads five slow ones. The normal build of the same commit would be the fair one, at five more builds for each project.

## 2026-12-30 · Documentation and CI settings only count when the code can read them, in every language

Michael asked why a commit that changes only documentation or CI files runs the tests again. The rule of 2026-12-28 was for Rust only, and too careful there: just, ripgrep, bat and
starship still built again for most of these files, because a test or some data had a name such as `README.md`. Of the last 200 commits of the five Python projects of the benchmark each, 13 to 39% change
only such files, and all of them ran all tests. The npm and .NET projects were mostly right already, because their documentation is outside the folders of their packages.

- **The same rule for all languages** and for `docs/`. It goes by the names in the code, as before. Only documentation counts as such, by its ending: `docs/conf.py`, or a
  setting in `docs/` that a build includes, is still an input.
- **A Rust build reads less than the tests.** Only macros, attributes and build scripts read files while something is compiled. So a build has a state of its own.
- **Not for `lint`**, which reads what it finds, **and not for `build` in Python**: the archive and the metadata have the documentation in them. That build is a copy and takes a second.

Checked in the 20 projects by a change in each kind of file: what still builds or tests again has the name in its code, such as the changelog in the program of just. The search
takes 0.5 s in TanStack Query, with 196 packages. A wrong hit is possible when code finds a file in a way that has no name and is not in the list in
[the reference](reference.md#documentation-and-ci-settings). `unread` is now for every language.

## 2026-12-29 · CI installs only what a run needs, and an artifact has each file once

Michael asked why three projects took longer with tt-cache than without on real commits, and for fixes that are not made for these projects. In seconds on 4 CPUs,
one round, the normal build, an empty cache, a full cache and the mean of five real commits: Jellyfin 76.4, 51.9, 6.4 and 30.2, tRPC 17.8, 13.6, 1.0 and
13.6, Redux Toolkit 16.2, 19.0, 2.0 and 19.2.

- **tRPC: `pnpm install`.** It installed 2,072 packages for 55 projects, and the seven builds need 842 of them. In CI, a run that builds only JavaScript now installs what
  its projects, the ones that they use, and the root declare. The two entries below left this alone because pnpm then hoists other packages and no key shows
  that. But no key shows it for a whole install either: a key has the packages that the project declares, by the lockfile, and what an unrelated project adds
  is not in it. A smaller install is closer to the key. The 368 files that tRPC builds are the same both ways.
  The cost: a build that uses a package that it does not declare can fail in CI, and a later step can miss packages. The log then names `TT_CACHE_INSTALL=always`. This
  default was chosen while the pull request was made, for Michael to review. A failed build is not tried again with everything: that would hide the mistake, and
  make every failing build slower. A run that fills an empty store for `tt-cache store` installs everything, because the key of that store is the whole lockfile.
- **Jellyfin: copies.** A solution build puts a library in the folder of every project that uses it: 6,067 files, of which 982 differ. An artifact now has a
  file with the same name and content once (`same_as` in its list). Only with the same name, because the search for secrets goes by name. Outputs are also
  put in place side by side.
- **Jellyfin: the benchmark.** It turned NuGet's audit off with a file next to `Microsoft.Common.targets`. With such a file tt-cache cannot be sure how a project is
  compiled, and it caches no compile. Every .NET result since that change was measured that way. The file is now in `Microsoft.Common.props`.
- **All:** Turborepo is installed while the stores are restored and the tools are looked up, which saves about 1 s.

Redux Toolkit stays slower. One package takes nearly all of its build time and changes in every one of these commits, so there is nothing to take from the cache.

To cache the installed `node_modules` was measured for tRPC, and not done. Installing the 842 packages takes 8.6 s: 0.7 s to put them in place and the rest to
download and unpack. An archive of `node_modules` is 223 MB and takes 4.2 s to unpack, before the time to download it. An archive of pnpm's store is 255 MB and
takes 4.7 s in total. That one exists already as `tt-cache store`, and works for every project.

## 2026-12-29 · Tasks wait only for what they use

Michael asked for faster builds with an empty cache. In seconds on 4 CPUs, before and after, with an empty cache: Redux Toolkit went from 25.4 to 20.4 (a normal
build took 17.9), Click from 10.2 to 7.6, Werkzeug from 15.6 to 11.7 and uvicorn from 47.0 to 43.4. Flask and Jinja differ more between two rounds than between
the versions. TanStack Query, tRPC, Tiptap and Vue Router, one round each, took 9 to 14% longer than a normal build, and 9 to 21% before. The .NET builds were
already faster than a normal build, so nothing changed there.

- **JavaScript.** Two packages of Redux Toolkit use a released version of a third one in the same workspace. tt-cache went by the name and built that one first.
  Now `pnpm-lock.yaml` says which one is used, and such a build starts at once. Its key has the sources of the other package instead of its hash. A test still waits,
  because it can read those sources: Redux Toolkit has one that does.
- **Python.** `test` no longer waits for the project's own `build`: uv installs the project from its sources, so nothing read the wheel. A project whose build
  has a `[[link]]` still waits. Bytecode goes to a folder of the task. It was turned off, so every Python process that a test started compiled all its imports.
- **pnpm** says where its store is only when Git finds unexpected files. That question took 0.4 s, three times in each run.

Superseded by the entry above: `pnpm install` was left alone. To install only the selected packages would be faster, but it changes what pnpm hoists, and no key shows that.

## 2026-12-29 · No `pnpm install` in CI when the cache has every task

Michael asked why trpc stayed slow with a hit for every task. `pnpm install` took 30.0 of the 32.8 s: 2,072 packages for 55 projects, most of them examples, and
no task needed any. In CI, `tt-cache run` now asks Turborepo for the hashes first and looks for them in the shared cache. When all are there, it leaves the install out.
No task can run in that state: a program without its packages could fail, or store something wrong. When an entry turns out to be damaged, the packages are
installed and the tasks run as before, without writing.

The cost: `node_modules` is missing after such a run, so a job whose later steps need it must set `TT_CACHE_INSTALL=always`. Without it, that job fails only when
everything is in the cache. This default was chosen while the pull request was made, for Michael to review. An install script of an unrelated package that
writes into a package of the run is not noticed. Installing only the packages of the selected projects was not done: pnpm would hoist others, and no key shows that (superseded, see above).

The versions of node and pnpm are now asked once for all packages where nothing chooses another version, not in each folder: 1.3 instead of 5 s for trpc.

## 2026-12-28 · Documentation and CI settings only count for Rust when the code can read them

With one task for a workspace, a change in a README ran the build and all tests again. On four cores, with every compile in sccache, that took 24 s for the build of
starship, and 12 s for the build and tests of ripgrep. Of the last 1,000 commits of ripgrep, just, bat, starship, nushell and typst, 4 to 26% change only documentation or CI
files.

No kind of file is safe by its name alone. The tests of just read its `README.md`, the program contains its `CHANGELOG.md`, and a test of bat opens
`.github/workflows/CICD.yml`. So tt-cache leaves top-level Markdown and the folders of code hosts and editors out of the inputs, and puts back what the Rust code can name.
It decides that in every run, because an edit of the code can change it. The rule prefers a needless build to a wrong hit: a name in test data counts, so for ripgrep and just
nothing changes by itself. A user who knows better says so with `unread`.

The same change gives up one thing: a program with the commit in it can show an older one, after a commit that changes no input. That already happened when a merge had
the same files as its pull request.

## 2026-12-27 · One task for a Rust workspace

Michael chose this after a trial on real projects. tt-cache built each crate of a workspace with `cargo build -p`. Cargo picks the features of the dependencies
for what it builds, so the same crate was compiled again and again: `nu-protocol` 17 times in Nushell. Now the workspace is one project, built with
`--workspace`. In seconds, one round on 4 CPUs, with an empty cache, a full cache and after an edit: typst went from 881, 12 and 344 to 364, 12 and 95, and
ripgrep from 46, 1.9 and 9.7 to 12, 1.4 and 6.1. Nushell went from 1715 to 454 with an empty cache. The tests of ripgrep went from 57 to 24 with an empty cache,
and took 17 after an edit both times. Cargo's own setting for this, `feature-unification`, is not stable.

The cost: any change in a member runs the whole build and all tests of the workspace again, with only sccache to help. A member that cannot build with the others
has to go in `exclude`. Two crates with a program of the same name make the build uncached. With all manifests in one key, Cargo's old resolver is no reason
any more to leave a build uncached. An override or link that named a crate has to name the workspace.

## 2026-12-26 · The hooks of the .NET compile cache move to Rust

The last of five parts of the fifth step of the Rust program (2026-12-23). The crate `tt-cache-dotnet` replaces `dncache.py`: it writes the MSBuild files that add
the cache to a solution build, compiles the MSBuild task, protects tracked files when that fails, and writes the entries after the build. The MSBuild files say
the same as before for SDK 9, 10 and 11. The program now always writes the entries after a build itself, so the native library is only for the MSBuild task.
A build with tt-cache needs no Python any more. All entries of the compile cache are made once more, because the code that decides what goes into a key is a part
of every key. The commands are `tt-cache dotnet prepare` and `save-local` for the generated step, and `build-library` for the native library.

## 2026-12-26 · The generator moves to Rust

The fourth of five parts of the fifth step of the Rust program (2026-12-23). The crate `tt-cache-generate` replaces `gen.py`. Before the switch, both made the
same graph for 172 test repositories, or both refused. The program knows which sources decided the graph, so `tt-cache run` checks that in its own process.
pnpm lists the packages of its workspace, also when tt-cache cannot read the patterns itself. `turboturbo.toml` is read strictly: every unknown name is an
error with its line. The manifest has only fields that something reads, and leaves empty ones out. `exclude` with a package that another one needs is now an
error also without a `pnpm-workspace.yaml`: before, the key of the other package missed it.

## 2026-12-26 · `tt-cache verify` moves to Rust

The third of five parts of the fifth step of the Rust program (2026-12-23). The crate `tt-cache-verify` replaces `verify.py`, with the same checks and
messages. The copy now also has the files of submodules. A seed picks other tasks than before. The variables `TT_CACHE_VERIFY_SAMPLE`,
`TT_CACHE_VERIFY_DIR` and `TT_CACHE_VERIFY_SAME_PATH` are gone: use `--sample` and `TMPDIR`. A check in which every task ran uncached is an error,
not a pass.

## 2026-12-26 · The checksums of tools and lockfiles move to Rust

The second of five parts of the fifth step of the Rust program (2026-12-23). `tt-cache-plan` now asks the toolchains for their versions, finds the part of
`pnpm-lock.yaml` that a package can reach, and takes the credentials out of `NuGet.config` before that goes into a key. `tt-cache run` does this in its own
process. The generator still has its own copy of the last one, for the graph, until it moves too.

## 2026-12-26 · Outputs that tt-cache does not know stop caching, not the build

The benchmark found a hit that left out 30 of 44 files: tt-cache guessed the output folder of a JavaScript package from `main` alone. It now reads every entry
of `package.json`, and compares the package folder before and after the build. When the build wrote anything else, the result is not stored and the
message names the files. Files of install scripts no longer turn off writes: they come from the lockfile and the checkout, so their content goes in the
key. A `.env` file is still never trusted by itself, but `tt-cache gen` prints the `[[public_env]]` entry for one that shows no credential. A .NET project without
`packages.lock.json` stays uncached, because nothing pins what its restore takes.

## 2026-12-26 · The decisions of a run move to Rust

The first of five parts of the fifth step of the Rust program (2026-12-23), which replaces the generator. The crate `tt-cache-plan` decides which tasks of a
run are not cached, and whether the run may write: secrets in the input trees, outputs that were refused, builds of a developer that are kept, the files
that .NET documentation comments name, and a checkout that is not clean. It only reads the generated files, so it does not depend on how the generator
finds the projects. An `<include>` with an XML entity that does not exist now runs uncached. `tt-cache decide` shows the decisions without a run, for the
tests. The other parts are the checksums of toolchains and lockfiles, `tt-cache verify`, the generator itself, and the hooks of the .NET cache.

## 2026-12-26 · Benchmarks on real projects run in fresh containers

Michael asked for about five GitHub projects per language, built in sequence on his own server, on demand, normally and with tt-cache. Every build gets a new
container that is checked to be cold, because a kept store or build folder would favour whichever side runs second. A project is chosen because
its normal build works, not because tt-cache does well on it: a failure is a result. The edits are real one-line changes, not
comments, because a comment leaves many compiler outputs the same. See [bench/](../bench/README.md).

## 2026-12-26 · The staging code moves to Rust

The last part of the fourth step of the Rust program (2026-12-23). The crate `tt-cache-stage` replaces `stage.py`: the generated tasks call the program, and
`tt-cache run` checks the stored outputs and holds the lock in its own process. The upload of .NET entries uses the same secret scan. A version of the
sources is in the program and in every key, so every task is built once more. What only served files of an older tt-cache is gone: the backups that were
restored, the move of the old folders, entries without times in the list of tt-cache's own files, and the `TT_DEP_*` variables next to `TT_CACHE_DEP_*`.
After an update, tt-cache can ask to move old outputs away once. Python is left in the generator, `tt-cache verify` and the hooks of the .NET cache,
which move in the fifth step.

## 2026-12-26 · `tt-cache run` moves to Rust

The second part of the fourth step of the Rust program (2026-12-23). `bin/tt-cache` only finds and starts the program, so every checkout has to build it
once, and nothing works without it. The program calls the generator, the staging code and the lock in Python until those move too. The caches of a run are
started in the same process, not through shell code. Uploads at the end stay processes of their own, so that a slow one cannot hold the run. Our own
arguments for Turborepo now come before those of the user, so `-- <arguments for the task>` works. The tests of the old script's text are replaced by a
scope that runs `tt-cache run` against the mock storage.

## 2026-12-26 · The summary of a run moves to Rust

The first of three parts of the fourth step of the Rust program (2026-12-23), before `tt-cache run` itself and the staging code. `tt-cache summary` replaces
`summary.py` and prints the same lines. It reads the files that the run left, and a broken one only costs its own lines. Without the Rust program there is
no summary. The generator tests now need the program, so a change in `crates/` runs them again.

## 2026-12-25 · Rust compiles go through the cache service

The last part of the third step of the Rust program (2026-12-23). `tt-cache sccache` replaces `sccache.env.sh`. sccache no longer talks to the storage: it
speaks WebDAV to a door in the cache service, with the same names in the storage. The token goes to the sccache server only, so the build has neither a
storage key, as it had on Azure, nor a way to upload. Entries from before have no checksum and are used as they are, until they expire. Without the Rust
program there is no sccache. `lib.sh` lost everything that only the caches used.

## 2026-12-25 · The .NET compile cache reads through the cache service

Part of the third step of the Rust program (2026-12-23). `dncache.env.sh` and `dncache-save.sh` are gone. The MSBuild task no longer signs storage
requests: it asks the cache service, with a token that only opens the .NET entries and cannot upload. So no storage key, not even a read-only
one, reaches a process that runs the code of the projects it builds. `tt-cache dotnet save` uploads the new entries after the build, and the
secret scan stays in Python with the other output checks until Run moves to Rust. Every .NET entry is made once more, because the
code of the MSBuild task is in its key. Without the Rust program, a build uses its local entries only.

## 2026-12-25 · CI runs on our own cache

Michael asked to use tt-cache in this repository's CI, with a bucket on Cloudflare R2. The test suites are the time in CI, not compiling, so each one is a
Turborepo task whose result is stored: it is replayed while nothing it reads has changed ([ci/](../ci/AGENTS.md)). Every branch of this repository
may write, because the merge to `main` should reuse what the pull request ran. Forks get no key. The suites use the cache service,
not `tt-cache run`, which plans from project metadata and has no place for a script that tests the whole repository, and not sccache, which was slower
than compiling.

## 2026-12-25 · One set of storage settings for every provider

Michael does not want the names of a vendor in the setup, and no older names next to the new ones: tt-cache is alpha software and may break
compatibility. The settings are `TT_CACHE_STORAGE_*` only ([tt-cache/README.md](../tt-cache/README.md#storage-settings)); the provider follows from the
address. Gone are `TT_CACHE_S3_*`, `TT_CACHE_AZURE_*`, `TT_CACHE_SAS_RO*`, `TT_CACHE_DEV_SAS_FILE` and `TT_CACHE_BACKEND`, the `TT_*` names from before
2026-12-23, and the use of the job's own `AWS_*` variables. Instead of a file per key there is one settings file, which `login.sh` writes.

## 2026-12-25 · The Docker layer cache moves to Rust

Part of the third step of the Rust program (2026-12-23). `tt-cache layers` replaces `buildkit.sh`, with the same names in the storage. It is a
command and not a door in the cache service: BuildKit runs in a daemon or container that cannot reach a service on this computer's loopback
address, and image builds do not go through `tt-cache run`. A layer that was stored without a checksum is uploaded once more, and an index without
one counts as a miss.

## 2026-12-25 · The package stores move to Rust

Second step of the Rust program (2026-12-23). `tt-cache store` replaces `store.sh` and `restore-stores.sh`. Cache keys, archives and restore
markers are the same, so stores that are already saved stay usable. A checkout has to build the Rust program to restore stores. They are a command and
not a door in the cache service: a restore runs before the install, and in a run that may write the service starts only after the clean-checkout check.
The storage and writer rules are the shared Rust ones. A restore may read with a key that can also write, as before, because it hands the key to nobody.
Archives are packed and unpacked in the program (`tar` and `zstd` crates), so `zstd`, `jq` and GNU tar are no longer needed for the stores.

## 2026-12-25 · The known issues of the CI pilot are fixed

Michael asked to fix the nine issues that were accepted on 2026-12-08 before wider use. Two fixes change what people see:

- A task that builds in place now fails before the build when its output folder has files that tt-cache did not create. Before, it saved them and put them
  back, so a killed run left them overwritten. What tt-cache's own `pnpm install`, a failed build or an interrupted build wrote is recorded as its own.
- The plan was to move the runtime state to `.git/` or the user cache. It is in `.turboturbo/local/node_modules/` instead: other tools skip that name, a
  sandbox that protects `.git/` can still write there, and it goes away with the checkout. The first run moves the state of an older version.

## 2026-12-25 · The Rust cache service replaces the Docker container and the reader

First step of the Rust program (2026-12-23). `turbo-server.sh`, the `ducktors/turborepo-remote-cache` container and `turbo-reader.py` are gone: one
service in [crates/](../crates/AGENTS.md) reads and, in trusted CI, writes Turborepo's artifacts on Azure and S3, without Docker. It replaces the
read-only reader of the entry "Share results between folders". The stored artifacts keep their names, and new ones have a checksum. The program is built, not
committed: it is in the install package, and a checkout without it uses Turborepo's local cache only. `tokio`, `reqwest` and `axum` are used, and
our own S3 signer in place of the cloud SDKs.

## 2026-12-25 · Work continues in a public repository, without the old history

Michael asked for a new public repository called `tt-cache` that starts from the current files. The earlier commits refer to private codebases,
so they stay in the old private repository. Commit hashes and branch names in the entries below refer to it.

## 2026-12-25 · Plan documents are removed

Michael asked to remove the finished phase documents and keep the important decisions here. What still applies to using tt-cache is in
[reference.md](reference.md). The entries dated 2026-12-08, 2026-12-18 (tracked outputs), 2026-12-21 (input check) and
2026-12-23 (other folders, build processes) were added from those documents. The full texts and raw timings are only in the Git history of the earlier private repository.

## 2026-12-23 · The command is called `tt-cache`

Michael: `tt` may conflict with other people's aliases. It is also a package on Homebrew, npm, crates.io and PyPI, and a command in Ubuntu's
`treetop`. The command is now `tt-cache`, every setting starts with `TT_CACHE_` (`TT_NO_CACHE` is `TT_CACHE_OFF`, `TT_SAVE_BUDGET` is
`TT_CACHE_BACKGROUND_SAVE_BUDGET`) and generated packages are `@tt-cache/...`. There is no `tt` alias. The project, `.turboturbo/` and
`turboturbo.toml` keep their names. Old settings still work for now, with a warning ([old-names.sh](../tt-cache/old-names.sh)). A repository
runs `tt-cache gen` once and rebuilds everything once. crates.io has an unrelated library called `tt-cache`, so the program cannot be
published there under that name. Entries below use the names of their time.

## 2026-12-23 · A Rust program with one cache service

Michael approved replacing the scripts, step by step, with one Rust program: Plan, Run and a local cache service that alone holds the storage
key and serves every tool. Turborepo stays. Each script is deleted once its replacement passes the same tests. The cache service with its
Turborepo connection comes first, the generator last, because a mistake there can cause wrong cache hits.

## 2026-12-23 · Share results between folders only when the output cannot depend on the folder

AI agents work in fresh folders, often without Docker, and should reuse what CI built. An artifact that contains its folder's path is refused
in another folder. A Rust crate or C# project shares its entry only if tt-cache can show that the path does not matter; when it cannot
tell, the entry stays tied to its folder. The list of trusted analyzers was not extended, so OrchardCore and Umbraco share nothing between
folders in solution mode. Without Docker, a read-only reader serves Turborepo.

## 2026-12-23 · Settings for short-lived MSBuild processes

MSBuild processes that end with the build run with `DOTNET_TieredPGO=0`, which took about a fifth off a cached OrchardCore build. Not
used: `RestoreUseStaticGraphEvaluation`, which skips targets that a project adds to restore and can resolve other packages, and `-graph` and garbage collector
settings, which gave no gain.

## 2026-12-23 · Share external assembly digests within one graph build

Michael approved sharing immutable assembly digests between the MSBuild project plugin and compile workers.
Use the same path, length and modification time checks for external SDK and NuGet DLLs in the project
key, compile key and lookup fingerprint. Keep repository inputs out of the shared memo. Start a fresh
digest directory for each graph preparation, since files can change between builds without a timestamp change.

## 2026-12-23 · Reuse the Rust hasher in the project cache

Michael approved using the existing compile-cache hash implementation in the project plugin and measuring
duplicate work between the layers. Keep the native library optional and allow either implementation to
read entries written by the other. Keep all digest reuse scoped to a build.

## 2026-12-23 · Extend the local project cache experiment

Michael requested support for multi-targeting, shared MSBuild properties, packages and project references, followed
by another benchmark. Cache supported inner builds independently. Use completed dependency snapshots to invalidate
consumers and let MSBuild handle projects that copy content or run custom targets. Keep the experiment opt-in.
**Result:** the median OrchardCore build improved by 0.3 s of 26 s; 20 small independent libraries went from 3.2 s to 1.4 s. 85 Razor projects are
the largest excluded group. Measure their metadata queries before supporting them.

## 2026-12-23 · Experiment with an MSBuild project cache alongside the compile cache

Michael requested a plugin implementation integrated with Turbo Turbo on a separate branch. The first implementation
is opt-in and local. It replays target results for simple SDK libraries and leaves consumers to MSBuild. In the
prototype, a consumer hit could restore stale copied content, and relative reference and static web asset paths broke
an OrchardCore graph build. See [how to try it](reference.md#project-cache-experiment).

## 2026-12-23 · Remove private repository references before publication

Remove internal pilot reports and use explicit configuration for Azure storage and publishing destinations. Use a fresh Git history for the public copy because earlier commits contain the removed references.

## 2026-12-23 · Cloudflare R2 is the S3 server that must work

Michael: "r2 compatibility is key". The S3 backend was written against AWS. Where the two differ, tt now follows R2's documentation, and AWS
keeps working: region `auto`, POST requests signed in headers, no CRC32 with the Turbo server's uploads, and a 429 on an upload is no
outage. The storage tests have an `r2` mode (`TT_E2E_BACKEND=r2`) with these limits, and `tt-cache/s3-check.sh` checks a real bucket.
Azure stays the default.

## 2026-12-21 · Heavy .NET compile-cache work moves to Rust

Michael asked for all heavy work of the .NET compile cache to be Rust, called from a small C# MSBuild layer. C# keeps the task
registration, parameters, items, lifecycle and every decision that needs MSBuild or SDK state. This is staged:

- Stage 1 (now): the SHA-256 work of a lookup (file digests, the key's framing and the late-change fingerprint) and the
  verification and writing of an entry's outputs run in [tt-dotnet/native](../tt-dotnet/native/src/lib.rs). Keys, entries,
  checks and writer rules are unchanged, apart from the one-time miss that any change to the task causes.
- The native library is optional. A consuming repository needs no Rust toolchain: without a library that is stamped for tt's
  current sources, or when it cannot be loaded, the same work runs in C#. No binary is committed. `dncache.py native-build`
  produces the artifact to review and distribute, and `TT_DNCACHE_NATIVE_DIR` names it.
- Stage 2 (done the same day): the snapshot of a compile's outputs and the writing of entries, from `Save` and from
  `dncache.py flush`, with the same managed fallback.
- Stage 3 (done the same day): the file reading and searching of the path analysis, in one batch per project. Its decisions,
  assembly metadata and the checks of compiled outputs stay in C#; the latter need .NET's portable PDB reader.
- Stage 4 (done the same day): the remaining bulk I/O of local entries. The library reads a local entry itself, renews its time
  and restores from it, and keeps the local copy of a downloaded one. The download stays in C#, with its deadline, SAS and
  breaker. Lookup order, events, the entry format, SHA-256 verification and the managed fallback are unchanged (ABI 4).
- Later: removing the managed copies once every runner gets the library.

This changes no runner and no deployment. See [the settings](reference.md#native-library).
**Result:** the library cut summed lookup time by 17%, but build time did not change measurably, because .NET already hashes in native code.

## 2026-12-23 · Act on the open source spike

Michael asked for changes besides the write-up of a test on pants, nx, m3, OrchardCore and Umbraco. A tracked `.env` still makes projects uncached by default; `[[public_env]]` declares one that holds settings only. `tt gen` refuses when the .NET SDK is missing. JS dev-dependency cycles are cut. Go stays unsupported.

## 2026-12-22 · Land the current work directly on main

Michael asked to merge the server fix, the Rust compile cache and `phase2/cache-infra`, and to continue directly on `main` without pull requests. `phase2/cache-infra` was merged for its history only: phase 3 had replaced its files. The rule in `AGENTS.md` stays for other work.

## 2026-12-21 · Keep the input check on every .NET cache lookup

Each lookup also fingerprints the compiler's inputs, which only a later save needs. Skipping that on hits made a warm OrchardCore build 1.5 s
(4%) faster and a cold one 0.6 s slower, and its correctness review was not finished. Not adopted.

## 2026-12-21 · Keep NuGet archive caching opt-in

Archive restore plus installation was slower than a fresh install in six warm comparisons. Keep the automatic setting, which requires an enabling benchmark record, and measure on the target project and storage before opting in.

## 2026-12-21 · One NuGet folder path for every CI job

Michael asked for the restored NuGet package store to sit at the same path in every CI job. A .NET project with an analyzer that does not come with .NET has the real NuGet folder in its compile key, and `store.sh` used a new random folder per job, so those projects missed in every CI job. `store.sh restore nuget` now uses `<job dir>/store-nuget/store`, on a hit and on a miss. It claims that folder only by creating it, so the store is still new and private to the job. If anything is already there, from an earlier run in the same job dir or another job, tt leaves it as it is, uses a random folder as before and says why. Keys, saves and the CI-only write rules are unchanged. On agents that keep `/tmp` between jobs, set `TT_CACHE_JOB_DIR` to the agent's per-job temp folder, or every job after the first falls back.

## 2026-12-21 · Focus .NET work on SDK 10

Michael chose .NET 10 as the sole target for current development, review and verification to reduce time spent testing other SDKs. Run the .NET checks on SDK 10 only. This decision leaves existing compatibility code and historical measurements intact.

## 2026-12-19 · Merge completed Turbo Turbo work into main

Michael requested that all completed work land on `main` while path-independent .NET caching continues separately.
The integration includes the phase branches through `356b03d`, the hosted benchmark workflow and the two .NET
research branches. The prototype remains under `spikes/`. This decision applies only to Turbo Turbo.

## 2026-12-18 · A local build never overwrites a tracked compiler output

If a compiler output is tracked by Git, a local `tt-cache run` fails that project with error `TT1001` before writing anything, with or without the
cache. CI is unchanged, because its checkout is disposable. See [local builds](reference.md#local-builds).

## 2026-12-16 · Return implementation to Claude Opus 5.5 at medium effort

Michael requested the switch back to Opus for implementation, starting with the three Phase 5.1c generator fixes. This supersedes the Astra assignment. Review and testing assignments stay unchanged.

## 2026-12-16 · Use GPT-6.3 Astra for implementation (superseded)

Michael chose GPT-6.3 Astra to resume implementation after the Claude run reached its usage limit. This replaces the original Claude Sonnet assignment. The reviewer and tester roles stay unchanged.

## 2026-12-16 · Local developer mode for .NET
**Decision:** tt gets a developer mode (default when tt is not the CI writer). It keeps existing `bin/obj`; per project, if MSBuild considers the outputs up to date tt leaves them alone, and only where MSBuild would compile does tt try the compile cache. Git-tracked files are never overwritten; incremental output is never uploaded or stored as a solution task entry. CI is unchanged (clean state, only writer). Path-independent keys (`PathMap`) follow, so developers can hit CI's entries.
**Why:** tt deletes the outputs it created last run (`clean_previous`) so every run behaves like clean CI. Locally that kills MSBuild's incremental build and made tt slower than plain `dotnet build`.
**Order:** after the Phase 5.1c fixes and the seven review blockers of 2026-12-16.
**Implemented:** 2026-12-18, without `PathMap`. It applies outside CI when an earlier build is on disk; `TT_DEV=0` turns it off. See [local builds](reference.md#local-builds).
**Extended:** 2026-12-18, developer builds use the same long-lived MSBuild processes as a plain `dotnet build`. CI and clean local builds still start their own.
**Path-independent entries implemented:** 2026-12-19. tt passes `Csc` its own path map, and an entry works at any checkout path only if tt can show that the output does not depend on the path. Other projects keep path-bound entries, and the summary names the reason. `<TtPathMap>false</TtPathMap>` opts a project out. See [other checkout folders](reference.md#other-checkout-folders).
**Corrected:** 2026-12-20, after review. A project with an analyzer or generator that does not come with .NET is now tied to its checkout and NuGet folder, because tt cannot show that it ignores paths. Umbraco and OrchardCore have one in every project, so the cross-path gains measured there no longer apply.
**Corrected again:** 2026-12-20. A source whose `#line` or `#pragma checksum` path can leave the checkout ties its project to the path. This is decided before the lookup, because the writer's output cannot show it. All keys change, and the timings from before are superseded.
**Corrected again:** 2026-12-20. The compiler reads the XML files of `<include>` documentation comments, and no key had them: such a project is not cached. Sources are now decoded as the compiler does, so that the files that `#line` puts into the pdb are the right ones. If tt cannot tell which they are, the project is not cached.
**Corrected again:** 2026-12-20. A source generator picks the encoding of its source and the pdb does not name it, so UTF-16 without a byte order mark hid an `<include>`. tt now stores a compile only if every generated source is in an encoding that can be nothing else.
**Corrected again:** 2026-12-20. The key of a whole .NET task did not have the files of `<include>` comments outside the project folders either. `tt run` now finds them in the sources before each lookup, and a task with one that no key can cover runs uncached. Nobody has to add `<None Include>` for them.
**Corrected again:** 2026-12-20. Two cases of that still gave old documentation: an assembly that a target names during the build was not checked for generated includes, and a file name in Windows-1252 was read as UTF-8, which can name another file. tt now checks every assembly that is no copy, and does not guess a file name: such a task runs uncached.
**Corrected again:** 2026-12-21. Three more cases gave old documentation on a clean CI agent: a git-tracked copy of the built DLL, or a package file equal to the built XML, skipped the check of the pdb; a generator that copies a source with `EmbedAllSources` was taken for that source; and a `CodePage` set by a target outside the repository changed a UTF-8 file name. tt no longer takes equal bytes as proof of a copy, and no longer trusts a file name beyond ASCII without a byte order mark. Such tasks run uncached.

## 2026-12-16 · Measure CI and local use cases separately
**Decision:** benchmarks always state the use case. CI: both sides start from a clean checkout. Local developer: both sides start from the same existing build. Never compare a clean tt run with an incremental plain build.
**Why:** earlier tables did exactly that and made tt look slower than it is in CI, while hiding the real local cost.

## 2026-12-16 · Turborepo must handle large solutions
**Decision:** tt must work on solutions of any size; a project-count limit is a bug, not a documented limitation. Solution tasks now declare at most 64 directory trees as inputs (coarser inputs only add files to the key).
**Why:** Turborepo's glob compiler failed above ~70 projects ("oversized program").

## 2026-12-16 · Test repos: OrchardCore and Umbraco-CMS
**Decision:** use OrchardCore (224 projects, scale) and Umbraco-CMS 19 (30 Release projects) as local-only .NET test repos. Nothing is pushed to them.
**Why:** the generated fixtures compile too cheaply to show realistic gains.

## 2026-12-16 · Per-project .NET compile cache instead of restoring bin/obj
**Decision:** on a solution miss, tt runs one `dotnet build` and each project restores its CoreCompile outputs from a content-keyed cache (prefix `dotnet/`, CI-only writes), productized from `spike/dotnet-graph-cache`.
**Why:** the spike showed that copying a previous `bin/obj` still recompiles everything (timestamps and absolute paths in MSBuild's own caches).
**Supersedes:** the Phase 4 report's proposal "restore the last good bin/obj".

## 2026-12-16 · Proceed with Phase 5
**Decision:** Phase 4 accepted and Phase 5 approved.

## 2026-12-11 · We only build the tool
**Decision:** access policy for adopting teams is theirs to decide. Fixes made to an adopting repo for testing stay on a test branch and are never merged.

## 2026-12-11 · MSBuildCache: no-go on Linux
**Decision:** don't use Microsoft's MSBuildCache; pursue tt-side .NET caching.
**Why:** it needs MSBuild file-access reporting, which only exists in Windows (full-framework) MSBuild. Without it the plugin caches nothing, and on Linux it failed the build without a message. Its Azure plugin also needs write access for every user. Look again if .NET's MSBuild gets file-access reporting.

## 2026-12-10 · Review scope and design rules
**Decision:** reviewers raise blockers only for things that can happen by accident on a clean CI checkout: a wrong or secret-carrying cache entry, an untrusted write, modified repo files, or a build failing because of tt. Everything else is a one-line limitation. Design rules: CI's clean checkout is the correctness boundary (CI refuses writes when inputs have untracked/ignored files; local only warns); anything unusual stays uncached with a visible reason; only a tracked standard `packages.lock.json` is cacheable for .NET; the output secret scan is a backstop. `tt verify` is manual, run once per repo when onboarding.
**Why:** open-ended "can this ever be wrong?" reviews caused endless fix rounds.

## 2026-12-08 · CI-only pilot with known issues

Michael accepted the generator for a CI-only pilot. The open issues of that review are to be fixed before developers use it widely. They were
fixed on 2026-12-25.

## 2026-12-05 · Threat model: accidents, not attackers
**Decision:** tt defends against accidents and normal use. Anyone who can write the checkout or `.turboturbo/` is trusted. Still mandatory: never touch user files, never cache secrets, honest declared-input keys, safe recovery from interrupted runs. Contract: "Turborepo standard + verify".

## Standing rules (from the start)
- Only CI writes the shared cache; developers and fork PRs are read-only.
- Cache keys are honest; when in doubt, miss.
- Zero manual config: `tt gen` derives everything; `tt gen --check` runs in CI.
- Secrets never land in the cache.
- The cache is never required: timeouts and fail-soft.
- Wrap, don't fork. Never touch owned files.
- Caching must be faster, otherwise it is switched off.
- One storage lifecycle rule: entries expire 14 days after creation.
- Every run prints a cache summary.
