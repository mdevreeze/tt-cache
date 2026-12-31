//! The cache of single compiles in a .NET solution build.
//!
//! MSBuild builds a solution as a whole, so Turborepo has one task for it. This cache works inside that task: before each run of the C# compiler, an MSBuild
//! task (`tt-dotnet/TtCompileCache.cs`) looks the outputs up. This crate has what happens around the build:
//!
//! - [`Build::prepare`] writes the files that add our task to the build. The generated step imports them.
//! - [`Build::write_entries`] makes cache entries from what the task put aside.
//! - [`guard`] keeps the compiler from writing files that Git tracks, when the task could not be built.
//!
//! Nothing here fails a build: without the cache, the projects just compile.

mod core_compile;
mod entries;
mod files;
mod git;
pub mod guard;
mod hooks;
mod native;
mod parameters;
mod plain;
mod prepare;
mod sdk;
mod task;
mod xml;

use std::path::{Path, PathBuf};

use tt_cache_run::Vars;

pub use native::Sources as NativeSources;
pub use prepare::{Build, Cache};

/// Compiles the MSBuild task of the compile cache with the SDK of the current folder, into the installation of tt-cache at `home`. Returns the file.
pub async fn bundle_task(home: &Path, vars: &Vars) -> Result<PathBuf, String> {
    let sdk = sdk::Sdk::of(vars, Path::new(".")).await.ok_or("SDK not found")?;
    task::Assembly::CompileCache.bundle(home, &sdk, vars).await
}

/// Changes with every change of this crate. It is a part of every key, because this code decides what goes into one.
const VERSION: &str = env!("TT_CACHE_SOURCES");

fn say(text: &str) {
    eprintln!("tt-cache compile cache: {text}");
}
