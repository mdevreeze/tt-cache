//! The command `tt-cache`. `bin/tt-cache` finds this program and starts it.
//!
//! A cache that cannot be used is a warning, never a failed build: the commands for one cache succeed unless they were called the wrong way.

mod access;
mod checked_lockfile;
mod compile_cache;
mod dotnet;
mod env;
mod job;
mod layers;
mod mise;
mod remote;
mod repository;
mod run;
mod sccache;
mod service;
mod shell;
mod stage;
mod stop;
mod storage_settings;
mod store;
mod summary;

use std::{
    fs,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    time::Duration,
};

use tt_cache_generate::Generator;
use tt_cache_plan::Decisions;
use tt_cache_run::{Folder, Vars};
use tt_cache_verify::Options;

use env::Env;

const USAGE: &str = "tt-cache - runs builds through Turborepo with a shared cache. Call it in the root of a repository.

  tt-cache run [--materialize] <task> [turbo args]
                                  build or test with the caches, and print a summary. This is all you need to start.
                                  It writes .turboturbo/ (turbo.json and wrappers) from the metadata of the projects.
                                  Tasks: build | test | bundle | lint | all (build,test,bundle) | a,b (several in one run).
                                  tt-cache never writes a file that you own. --materialize also copies the cached outputs
                                  to their real places, and never over your files
  tt-cache gen [--check]          only write .turboturbo/, and show suggestions. --check only compares, for CI
  tt-cache verify [--sample N] [--seed S] [--task a,b] [--keep] [--filter=!<package>]
                                  build N random tasks again without the cache, in a copy, and compare. A difference is an
                                  input that nobody declared (exit 1). By hand, when a repository starts to use tt-cache
  tt-cache summary                print the summary of the last run
  tt-cache mise install           `mise install`, with the tools that mise compiles from the shared cache. A run in a repository
                                  with a mise.lock does this by itself for the tools that are missing
  tt-cache login [<address>]      connect this computer to the shared storage, with a key that may only read
  tt-cache check-storage          try the write key and the read-only key on an S3 bucket, once, when you set it up
  tt-cache version

One cache without a run (tt-cache/README.md):
  tt-cache store restore|save|bench pnpm|uv|nuget <lockfile>...
  tt-cache layers key <image> <base-image> [word]...
  tt-cache layers restore|save <name> <folder>
  tt-cache service start|env|stop
  tt-cache sccache start|stop

Settings (more in docs/reference.md and tt-cache/README.md):
  TT_CACHE_STORAGE_URL, TT_CACHE_STORAGE_KEY_ID, TT_CACHE_STORAGE_KEY_SECRET
                                  the shared storage and its key, on any provider
  TT_CACHE_STORAGE_READ_KEY_ID, TT_CACHE_STORAGE_READ_KEY_SECRET
                                  the read-only key. CI needs it next to the other: a run that may not write reads with it
  TT_CACHE_STORAGE_FILE           a file with these settings (~/.config/turboturbo/storage)
  TT_CACHE_WRITE=1                also write. Only trusted CI can
  TT_CACHE_WRITE=protected        the same, but on GitHub's protected branches only
  TT_CACHE_OFF=1                  local caches only
  TT_CACHE_MISE=0                 use the tools in the PATH, and not those of mise.toml
  TT_CACHE_DEV=0                  build a .NET solution from clean outputs, as CI does, and not on top of bin/ and obj/
  TT_CACHE_DNCACHE=0              no compile cache for each project in a .NET solution build
  TT_CACHE_BUDGET (10), TT_CACHE_STORE_RESTORE_BUDGET (30, at most 30, 0: no restores), TT_CACHE_BACKGROUND_SAVE_BUDGET (30)
                                  seconds for the start of the caches, all restores and all uploads";

/// The exit code of `tt-cache decide` when a run that wants to write may not.
const NOT_A_WRITER: u8 = 10;

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["run", ..] => {
            return with_checkout(async |home, folder| {
                match stage::under_lock(folder, &args)? {
                    Some(code) => Ok(code),
                    None => Ok(run::run(home, folder, &args[1..]).await),
                }
            })
            .await;
        }
        ["gen", "--check"] => {
            return with_checkout(async |home, folder| {
                let is_same = Generator { home, folder, vars: &Vars::inherited() }.check().await.map_err(|why| format!("gen --check: {why}"))?;
                Ok(if is_same { 0 } else { 1 })
            })
            .await;
        }
        ["gen"] => {
            return with_checkout(async |home, folder| match stage::under_lock(folder, &args)? {
                Some(code) => Ok(code),
                None => Generator { home, folder, vars: &Vars::inherited() }.write().await.map(|()| 0).map_err(|why| format!("gen: {why}")),
            })
            .await;
        }
        ["verify", ..] => {
            return with_checkout(async |home, folder| {
                let options = Options::parse(&args[1..])?;
                if let Some(code) = stage::under_lock(folder, &args)? {
                    return Ok(code);
                }
                let verify = async {
                    let mut vars = Vars::inherited();
                    vars.apply(mise::for_checkout(folder.checkout()).await?);
                    vars.set("TT_CACHE_MISE", "0"); // the runs in it have the tools, and mise does not know the folder of the copy
                    tt_cache_verify::verify(home, folder, &vars, &options).await
                };
                // a signal must not leave the copy behind
                tokio::select! {
                    biased;
                    code = run::ended() => Ok(code),
                    is_same = verify => is_same.map(|is_same| if is_same { 0 } else { 1 }),
                }
            })
            .await;
        }
        ["summary"] if !summary::print(&Env::read(), &Folder::of(Path::new(".")), None) => return ExitCode::FAILURE,
        ["summary"] => {}
        ["login", ref rest @ ..] => return script("login.sh", rest),
        ["check-storage"] => return script("s3-check.sh", &[]),
        ["version" | "--version"] => println!("tt-cache {}", version()),
        ["help" | "--help" | "-h"] => println!("{USAGE}"),
        ["mise", "install"] => return ExitCode::from(mise::install().await),
        ["stage", ref step @ ..] => {
            if let Some(code) = stage::run(step) {
                return code;
            }
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
        ["decide"] => {
            // the tests ask what a run would decide, without one
            return with_checkout(async |_, folder| {
                let decisions = Decisions::of(folder.checkout(), Vars::inherited());
                decisions.find_uncached()?;
                Ok(if decisions.may_write()? { 0 } else { NOT_A_WRITER })
            })
            .await;
        }
        // only for the tests, too: the check at the start of a run
        ["is-current"] => {
            return with_checkout(async |home, folder| {
                let is_current = Generator { home, folder, vars: &Vars::inherited() }.is_current().await;
                Ok(if is_current { 0 } else { 1 })
            })
            .await;
        }
        ["fingerprint"] => {
            return with_checkout(async |home, folder| {
                let changes = tt_cache_plan::write_fingerprints(home, folder, &Vars::inherited(), None).await?;
                changes.iter().for_each(|change| eprintln!("tt-cache: {change}"));
                Ok(0)
            })
            .await;
        }
        ["service", "start"] => {
            let started = service::start(&Env::read());
            started.said.iter().for_each(|line| eprintln!("{line}"));
            shell::print(&started.changes);
        }
        ["service", "serve"] => service::serve().await,
        ["service", "stop"] => println!("tt-cache service: {}", service::stop(&Env::read())),
        ["service", "env"] if service::storage_is_down(&Env::read()) => println!("export TURBO_CACHE=local:rw"),
        ["service", "env"] => {}
        ["service", "sizes", file] => {
            let (env, Ok(list)) = (Env::read(), fs::read_to_string(file)) else { return ExitCode::SUCCESS };
            let hashes: Vec<_> = list.lines().map(str::to_owned).collect();
            let sizes = service::sizes(&env, &hashes, Duration::from_secs(env.number("TT_CACHE_SIZE_BUDGET", 5))).await;
            eprintln!("tt-cache service: {}", sizes.said);
            shell::print(&sizes.changes);
        }
        ["store", action, ..] if store::run(action, &args[2..]).await => {}
        ["dotnet", "guard", tracked, top, writes] => return compile_cache::check(tracked.as_ref(), top.as_ref(), writes.as_ref()),
        ["dotnet", "prepare" | "save-local" | "counts" | "bundle-task" | "build-library" | "check-library", ..] => {
            return with_checkout(async |home, _| {
                let args: Vec<_> = args[1..].iter().map(String::as_str).collect();
                compile_cache::run(home, &args).await.unwrap_or_else(|| Err(USAGE.to_owned()))
            })
            .await;
        }
        ["dotnet", "save", run, entries] => dotnet::save(&Env::read(), run.as_ref(), entries.as_ref()).await,
        ["sccache", "start"] => shell::print(&sccache::start(&Env::read()).await),
        ["sccache", "stop"] => sccache::stop(&Env::read()).await,
        ["layers", action, ..] if layers::run(action, &args[2..]).await => {}
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}

/// One of the scripts of this install takes the place of this process.
fn script(name: &str, args: &[&str]) -> ExitCode {
    let path = std::env::var_os("TT_CACHE_HOME").map(PathBuf::from).unwrap_or_default().join("tt-cache").join(name);
    eprintln!("tt-cache: cannot start {}: {}", path.display(), Command::new(&path).args(args).exec());
    ExitCode::from(2)
}

/// The release, which only the install package knows.
fn version() -> String {
    let home = std::env::var_os("TT_CACHE_HOME").map(PathBuf::from).unwrap_or_default();
    let package = tt_cache_run::json(&home.join("PACKAGE.json"));
    let part = |name: &str| package[name].as_str().map(str::to_owned);
    part("version").zip(part("commit")).map_or_else(|| format!("from the sources in {}", home.display()), |(version, commit)| format!("{version} ({commit})"))
}

/// For a command that works on the whole checkout: the installation of tt-cache and the current folder. An error is a wrong set-up.
async fn with_checkout(command: impl AsyncFnOnce(&Path, &Folder) -> Result<u8, String>) -> ExitCode {
    let home = std::env::var_os("TT_CACHE_HOME").map(PathBuf::from).ok_or("TT_CACHE_HOME is not set, call it as bin/tt-cache".to_owned());
    let checkout = std::env::current_dir().map_err(|e| format!("no current folder: {e}"));
    let result = match home.and_then(|home| Ok((home, checkout?))) {
        Ok((home, checkout)) => command(&home, &Folder::of(&checkout)).await,
        Err(why) => Err(why),
    };
    result.map_or_else(
        |why| {
            eprintln!("tt-cache: {why}");
            ExitCode::from(2)
        },
        ExitCode::from,
    )
}
