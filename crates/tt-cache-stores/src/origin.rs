//! Only a store that this job made from nothing may be uploaded. A restore, also one that found nothing, leaves a marker in the job's folder:
//! which folder it made, what it told the caller, and for which key. A save goes by what its own caller was told, so two restores of one
//! key in one job keep apart.

use std::{
    fs::{self, Permissions},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use sha2::{Digest as _, Sha256};
use tt_cache_model::{Digest, PackageTool, StoreKey};

/// The folder that a restore fills, and that the package manager then uses.
#[derive(Debug)]
pub struct StoreDir {
    pub dir: PathBuf,
    /// The folder around it that this job made, and which one that was. `None` for a folder that the user chose.
    made: Option<(PathBuf, String)>,
    /// NuGet only: `false` when the usual place was taken.
    pub usual_place: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NotOurs {
    #[error("this job did not create a store from empty for this key at {0} (no restore marker) - only isolated stores are published")]
    NoMarker(String),
    #[error("the restore marker for {0} does not match this key and store (stale or foreign marker)")]
    OtherMarker(String),
    #[error("store dir was supplied via TT_CACHE_STORE_DIR (not created by this job); only job-created stores are published")]
    Chosen,
    #[error("{0} is not inside the store dir this job created (missing/replaced)")]
    Replaced(PathBuf),
}

/// What a package manager must be told to use the store at `dir`.
pub fn exported_as(tool: PackageTool, dir: &Path) -> &Path {
    match tool {
        PackageTool::Pnpm => dir.parent().unwrap_or(dir), // it adds the version of its format itself
        PackageTool::Uv | PackageTool::Nuget => dir,
    }
}

impl StoreDir {
    /// Makes a new folder in the job's own. `folder` is the name of the store in it.
    ///
    /// NuGet gets the same path in every job: a .NET compile that sees the path of a package has it in its key. The path is only used by the
    /// one who can create it. What is already there may be in use, so it is never emptied.
    pub fn make(job: &Path, tool: PackageTool, folder: &str) -> io::Result<Self> {
        let usual = job.join(format!("store-{tool}"));
        let usual_place = tool == PackageTool::Nuget && fs::DirBuilder::new().mode(0o700).create(&usual).is_ok();
        let made = if usual_place {
            usual
        } else {
            tempfile::Builder::new().prefix(&format!("store-{tool}.")).permissions(Permissions::from_mode(0o700)).tempdir_in(job)?.keep()
        };
        let identity = identity(&made)?;
        Ok(Self { dir: made.join(folder), made: Some((made, identity)), usual_place })
    }

    /// A folder that the user chose. It can be restored into, but is no proof of where its content is from.
    pub fn chosen(dir: PathBuf) -> Self {
        Self { dir, made: None, usual_place: false }
    }

    pub fn is_chosen(&self) -> bool {
        self.made.is_none()
    }

    /// Makes the store's folder if the restore did not, and leaves the marker. Returns what the caller must export.
    pub fn record(&self, job: &Path, tool: PackageTool, key: &StoreKey) -> io::Result<String> {
        fs::create_dir_all(&self.dir)?;
        let text = |path: &Path| path.to_str().filter(|p| !p.contains('\n')).map(str::to_owned).ok_or(io::ErrorKind::InvalidFilename);
        let exported = text(exported_as(tool, &self.dir))?;
        let (made, identity, how) = match &self.made {
            Some((made, identity)) => (text(made)?, identity.as_str(), "own"),
            None => (String::new(), "", "override"),
        };
        let marker = marker(job, tool, key, &exported);
        let lines = format!("{}\n{made}\n{identity}\n{how}\n{key}\n{exported}\n", text(&self.dir)?);
        let whole = marker.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&whole, lines).and_then(|()| fs::rename(&whole, &marker)).inspect_err(|_| _ = fs::remove_file(&whole))?;
        Ok(exported)
    }

    /// Removes an earlier marker for the same folder.
    pub fn forget(&self, job: &Path, tool: PackageTool, key: &StoreKey) {
        if let Some(exported) = exported_as(tool, &self.dir).to_str() {
            let _ = fs::remove_file(marker(job, tool, key, exported));
        }
    }

    /// The store that the restore made whose caller was told `exported`.
    pub fn of_caller(job: &Path, tool: PackageTool, key: &StoreKey, exported: &str) -> Result<PathBuf, NotOurs> {
        let text = fs::read_to_string(marker(job, tool, key, exported)).unwrap_or_default();
        let mut lines = text.lines();
        let mut line = || lines.next().unwrap_or("");
        let (dir, made, was, how, its_key, its_exported) = (line(), line(), line(), line(), line(), line());
        if dir.is_empty() {
            return Err(NotOurs::NoMarker(exported.to_owned()));
        }
        let (dir, made) = (Path::new(dir), Path::new(made));
        if its_key != key.as_str() || its_exported != exported || exported_as(tool, dir) != Path::new(exported) {
            return Err(NotOurs::OtherMarker(exported.to_owned()));
        }
        if how != "own" || was.is_empty() {
            return Err(NotOurs::Chosen);
        }
        let is_dir = |path: &Path| fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
        let same = dir != made && dir.starts_with(made) && is_dir(dir) && is_dir(made) && identity(made).is_ok_and(|now| now == was);
        if same { Ok(dir.to_owned()) } else { Err(NotOurs::Replaced(dir.to_owned())) }
    }
}

fn marker(job: &Path, tool: PackageTool, key: &StoreKey, exported: &str) -> PathBuf {
    let digest = Digest::from_bytes(Sha256::digest(exported).into());
    job.join(format!("store-{tool}-{key}.{}.marker", &digest.as_str()[..32]))
}

fn identity(dir: &Path) -> io::Result<String> {
    let metadata = fs::symlink_metadata(dir)?;
    Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> StoreKey {
        StoreKey::new(&Digest::from_bytes([byte; 32]), "linux", "x86_64").unwrap()
    }

    #[test]
    fn a_caller_finds_its_own_store_only() {
        let job = tempfile::tempdir().unwrap();
        let (tool, key, job) = (PackageTool::Nuget, key(1), job.path());
        let (first, second) = (StoreDir::make(job, tool, "store").unwrap(), StoreDir::make(job, tool, "store").unwrap());
        assert_eq!((first.usual_place, second.usual_place), (true, false));
        assert_eq!(first.dir, job.join("store-nuget/store"));
        let (one, two) = (first.record(job, tool, &key).unwrap(), second.record(job, tool, &key).unwrap());
        assert_eq!(StoreDir::of_caller(job, tool, &key, &one), Ok(first.dir.clone()));
        assert_eq!(StoreDir::of_caller(job, tool, &key, &two), Ok(second.dir.clone()));
        assert!(matches!(StoreDir::of_caller(job, tool, &key, &format!("{one}/")), Err(NotOurs::NoMarker(_))));
        assert!(matches!(StoreDir::of_caller(job, tool, &self::key(2), &one), Err(NotOurs::NoMarker(_))));

        fs::copy(marker(job, tool, &key, &two), marker(job, tool, &key, &one)).unwrap();
        assert!(matches!(StoreDir::of_caller(job, tool, &key, &one), Err(NotOurs::OtherMarker(_))));
        first.forget(job, tool, &key);
        assert!(matches!(StoreDir::of_caller(job, tool, &key, &one), Err(NotOurs::NoMarker(_))));

        fs::rename(second.dir.parent().unwrap(), job.join("moved")).unwrap();
        fs::create_dir_all(&second.dir).unwrap();
        assert!(matches!(StoreDir::of_caller(job, tool, &key, &two), Err(NotOurs::Replaced(_))));
    }

    #[test]
    fn a_chosen_folder_is_never_published() {
        let job = tempfile::tempdir().unwrap();
        let store = StoreDir::chosen(job.path().join("shared/v11"));
        let exported = store.record(job.path(), PackageTool::Pnpm, &key(1)).unwrap();
        assert_eq!(Path::new(&exported), job.path().join("shared"));
        assert_eq!(StoreDir::of_caller(job.path(), PackageTool::Pnpm, &key(1), &exported), Err(NotOurs::Chosen));
    }
}
