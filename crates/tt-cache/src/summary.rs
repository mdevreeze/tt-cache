use std::{io::Write, path::Path};

use tt_cache_run::{
    Folder,
    summary::{Options, summary},
};

use crate::{env::Env, repository};

/// Prints what the caches did in the last run in this folder. `wall` is how long it took, if that is known. False when there was none.
pub fn print(env: &Env, folder: &Folder, wall: Option<f64>) -> bool {
    let options = Options {
        bench_file: repository::bench_file(env, Path::new(".")),
        wall: wall.map(|seconds| format!("{seconds:.2}")),
        profile: env.get("TT_CACHE_PROFILE") == Some("1"),
    };
    let summary = summary(folder, &options);
    // nobody listens: no reason to fail
    let _ = std::io::stdout().write_all(summary.as_deref().unwrap_or("tt-cache: no turbo run summary found\n").as_bytes());
    summary.is_some()
}
