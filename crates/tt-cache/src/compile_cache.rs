//! `tt-cache dotnet …`: what the generated step of a solution build calls, and what the install package has for it.

use std::{
    env,
    path::{Path, PathBuf},
    process::ExitCode,
};

use tt_cache_dotnet::{Build, Cache, NativeSources, guard};
use tt_cache_run::{Folder, Vars, summary};

/// `None` for a wrong call. Only the commands for the install package can fail: without the cache, a build compiles as always.
pub async fn run(home: &Path, args: &[&str]) -> Option<Result<u8, String>> {
    let cache = match args {
        ["prepare", _, _] => Cache::On,
        ["prepare", _, _, "--no-cache"] => Cache::Off,
        ["prepare", _, _, "--projects"] => Cache::WithProjects,
        ["save-local", checkout, work] => {
            with_build(home, checkout, work, async |build| build.write_entries()).await;
            return Some(Ok(0));
        }
        ["counts", checkout] => {
            println!("{}", summary::compile_counts(&Folder::of(checkout.as_ref())));
            return Some(Ok(0));
        }
        ["bundle-task"] => {
            let file = tt_cache_dotnet::bundle_task(home, &Vars::inherited()).await.map_err(|why| format!("no MSBuild task: {why}"));
            return Some(file.map(|file| {
                println!("{}", file.display());
                0
            }));
        }
        [action @ ("build-library" | "check-library"), folder] => return Some(library(home, action, folder.as_ref()).await),
        _ => return None,
    };
    let hook = with_build(home, args[1], args[2], async |build| build.prepare(Path::new("."), cache).await).await.flatten();
    println!("{}", hook.unwrap_or_default().display());
    Some(Ok(0))
}

/// The check in front of a compile. It needs no installation: MSBuild calls it.
pub fn check(tracked: &Path, top: &Path, writes: &Path) -> ExitCode {
    guard::check(writes, tracked, top).map_or(ExitCode::SUCCESS, |why| {
        println!("{why}");
        ExitCode::FAILURE
    })
}

/// `work` is `…/pkgs/<project>/work/<task>`.
async fn with_build<T>(home: &Path, checkout: &str, work: &str, job: impl AsyncFnOnce(&Build) -> T) -> Option<T> {
    let result = (|| {
        let checkout = PathBuf::from(checkout).canonicalize().map_err(|e| format!("{checkout}: {e}"))?;
        let program = env::current_exe().map_err(|e| format!("where is this program: {e}"))?;
        let project = Path::new(work).ancestors().nth(2).and_then(Path::file_name).and_then(|name| name.to_str()).ok_or("no folder of a task")?;
        Ok::<_, String>((checkout, program, project))
    })();
    match result {
        Ok((checkout, program, project)) => {
            let (folder, vars) = (Folder::of(&checkout), Vars::inherited());
            Some(job(&Build { home, program: &program, folder, project, vars: &vars }).await)
        }
        Err(why) => {
            eprintln!("tt-cache compile cache: {why}: off");
            None
        }
    }
}

async fn library(home: &Path, action: &str, folder: &Path) -> Result<u8, String> {
    let sources = NativeSources::of(home).map_err(|e| format!("cannot read the sources of the native library: {e}"))?;
    let folder = std::path::absolute(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let checksum = if action == "build-library" { sources.build(&folder, &Vars::inherited()).await } else { sources.check(&folder) };
    println!("{}", checksum.map_err(|why| format!("no native library in {}: {why}", folder.display()))?);
    Ok(0)
}
