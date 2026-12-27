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

pub use native::Sources as NativeSources;
pub use prepare::{Build, Cache};

/// Changes with every change of this crate. It is a part of every key, because this code decides what goes into one.
const VERSION: &str = env!("TT_CACHE_SOURCES");

fn say(text: &str) {
    eprintln!("tt-cache compile cache: {text}");
}
