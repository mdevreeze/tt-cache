use std::{
    path::{Path, PathBuf},
    process::Command,
};

use crate::env::Env;

/// The folder of the Git repository around this one, or the current folder.
pub fn root(dir: &Path) -> PathBuf {
    let root = line_of(Command::new("git").arg("-C").arg(dir).args(["rev-parse", "--show-toplevel"]));
    root.map_or_else(|| Path::new(".").canonicalize().unwrap_or_default(), PathBuf::from)
}

/// The measured times of the package stores, which the repository keeps.
pub fn bench_file(env: &Env, dir: &Path) -> PathBuf {
    env.path("TT_CACHE_BENCH_FILE").unwrap_or_else(|| root(dir).join(".tt-cache/bench.json"))
}

/// The first line that a command prints.
pub fn line_of(command: &mut Command) -> Option<String> {
    let output = command.stderr(std::process::Stdio::null()).output().ok()?;
    let line = String::from_utf8(output.stdout).ok()?.lines().next()?.to_owned();
    (output.status.success() && !line.is_empty()).then_some(line)
}
