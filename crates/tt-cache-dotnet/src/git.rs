//! What Git knows about the checkout. Paths are bytes here: a file name can be anything.

use std::{
    ffi::OsString,
    fs,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    time::Duration,
};

use tt_cache_run::Vars;

use crate::{files::short, sdk::output};

/// `None` when Git fails.
async fn git(vars: &Vars, folder: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut command = vars.command("git", folder);
    // of a Git hook that started this build
    for (name, _) in vars.iter().filter(|(name, _)| name.as_bytes().starts_with(b"GIT_")) {
        command.env_remove(name);
    }
    Some(output(command.args(args), Duration::from_secs(60)).await?.stdout)
}

/// The files of the user: tracked, or neither tracked nor ignored. Relative to the checkout, each with a NUL at its end.
pub async fn owned(vars: &Vars, checkout: &Path) -> Option<Vec<u8>> {
    git(vars, checkout, &["ls-files", "-z", "-c", "-o", "--exclude-standard"]).await
}

/// The files that Git tracks in the whole repository, with its submodules.
pub struct Tracked {
    /// The folder of the repository. The checkout that we build can be below it.
    pub top: PathBuf,
    /// Absolute, with a NUL between them.
    pub files: Vec<u8>,
}

impl Tracked {
    pub async fn read(vars: &Vars, checkout: &Path) -> Option<Self> {
        let mut top = git(vars, checkout, &["rev-parse", "--show-toplevel"]).await?;
        if top.last() == Some(&b'\n') {
            top.pop();
        }
        let top = PathBuf::from(OsString::from_vec(top));
        let names = git(vars, &top, &["ls-files", "-z", "-c", "--recurse-submodules"]).await?;
        let files: Vec<_> =
            names.split(|byte| *byte == 0).filter(|name| !name.is_empty()).map(|name| [top.as_os_str().as_bytes(), name].join(&b'/')).collect();
        Some(Self { files: files.join(&0), top })
    }

    /// Writes the list for the checks during the build.
    pub fn write(&self, folder: &Path) -> std::io::Result<PathBuf> {
        let file = folder.join(format!("tracked.{}", short(&self.files, 12)));
        fs::write(&file, &self.files)?;
        Ok(file)
    }
}
