//! One lock per checkout for everything that writes `.turboturbo/`: `gen`, `run` and `verify`.

use std::{os::unix::process::CommandExt, path::Path, process::Command};

use tt_cache_run::Folder;

/// Returns when this process runs under the lock. Otherwise `stage.py hold` takes its place: it waits for the lock, starts this program
/// again, and releases the lock only when every process of the run has ended.
pub fn under_lock(home: &Path, folder: &Folder, args: &[String]) -> Result<(), String> {
    if std::env::var_os("TT_CACHE_LOCKED").is_some_and(|held| held == folder.path()) {
        return Ok(());
    }
    let program = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut hold = Command::new("python3");
    hold.arg("-I").arg(home.join("tt-gen/stage.py")).arg("--gen").arg(folder.path()).args(["hold", "--"]).arg(program).args(args);
    Err(format!("cannot start python3: {}", hold.exec()))
}
