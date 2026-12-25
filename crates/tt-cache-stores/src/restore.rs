use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use tokio_util::sync::CancellationToken;
use tt_cache_model::ObjectName;
use tt_cache_storage::{Storage, StorageError};

use crate::unpack::{UnpackError, is_empty, unpack};

#[derive(Debug)]
pub struct Restored {
    pub bytes: u64,
    pub download: Duration,
    pub unpack: Duration,
}

/// Why the store is as empty as it was.
#[derive(Debug, thiserror::Error)]
pub enum NotRestored {
    #[error("MISS")]
    Miss,
    #[error("already populated (warm); restore skipped")]
    NotEmpty,
    #[error("download failed: {0}")]
    Download(StorageError),
    #[error("sha256 mismatch; rejected")]
    Damaged,
    #[error("{0}; rejected")]
    Unpack(UnpackError),
    #[error("cannot use the store folder ({0})")]
    Local(#[from] io::Error),
    #[error("restore budget spent; continuing without cache")]
    Stopped,
}

/// Fills the empty folder `dir` from the shared cache, all at once or not at all.
pub async fn restore(storage: &Storage, name: &ObjectName, dir: &Path, stop: &CancellationToken) -> Result<Restored, NotRestored> {
    if !is_empty(dir)? {
        return Err(NotRestored::NotEmpty);
    }
    let start = Instant::now();
    let work = tempfile::Builder::new().prefix("tt-store.").tempdir()?;
    let archive = work.path().join("store.tar.zst");
    let stored = match storage.download(name, &archive, stop).await {
        Ok(Some(stored)) => stored,
        Ok(None) => return Err(NotRestored::Miss),
        Err(StorageError::Stopped) => return Err(NotRestored::Stopped),
        Err(StorageError::Damaged) => return Err(NotRestored::Damaged),
        Err(error) => return Err(NotRestored::Download(error)),
    };
    let download = start.elapsed();
    let (dir, stop) = (dir.to_owned(), stop.clone());
    tokio::task::spawn_blocking(move || fill(&archive, dir, &stop)).await.map_err(|_| NotRestored::Stopped)??;
    Ok(Restored { bytes: stored.size, download, unpack: start.elapsed() - download })
}

fn fill(archive: &Path, dir: PathBuf, stop: &CancellationToken) -> Result<(), NotRestored> {
    let parent = dir.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    // next to the store, so that one rename puts it in place
    let staging = tempfile::Builder::new().prefix(".tt-stage.").tempdir_in(parent)?;
    let content = staging.path().join("store");
    fs::create_dir(&content)?;
    unpack(archive, &content, stop).map_err(|error| match error {
        UnpackError::Stopped => NotRestored::Stopped,
        error => NotRestored::Unpack(error),
    })?;
    if stop.is_cancelled() {
        return Err(NotRestored::Stopped);
    }
    // replaces an empty folder, and fails when somebody has filled it meanwhile
    Ok(fs::rename(&content, &dir)?)
}
