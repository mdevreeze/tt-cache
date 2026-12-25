use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
};

use futures_util::{StreamExt, TryStreamExt, stream};
use tokio::fs;
use tokio_util::sync::CancellationToken;
use tt_cache_model::{LayersName, ObjectName};
use tt_cache_storage::{Storage, StorageError};

use crate::{
    AT_ONCE,
    layout::{Blob, Unreadable, blobs, index, named_in},
};

/// How much a restore may take.
#[derive(Clone, Copy, Debug)]
pub struct Room {
    pub max_bytes: u64,
    /// Stays free on the disk: the build needs it more than the cache does.
    pub reserve: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Restored {
    pub blobs: usize,
    pub bytes: u64,
}

/// Why the folder has no index, so that BuildKit builds from scratch.
#[derive(Debug, thiserror::Error)]
pub enum NotRestored {
    #[error("no index (miss)")]
    Miss,
    #[error("the folder is not empty: skipped")]
    NotEmpty,
    #[error("the cache is larger than allowed ({0} bytes)")]
    TooLarge(u64),
    #[error("not enough disk: {bytes} bytes of cache, {free} free, {reserve} kept for the build")]
    NoRoom { bytes: u64, free: u64, reserve: u64 },
    #[error("blob {0} is missing")]
    Missing(String),
    #[error("blob {0} failed verification")]
    Damaged(String),
    #[error("download failed: {0}")]
    Download(StorageError),
    #[error(transparent)]
    Unreadable(#[from] Unreadable),
    #[error("cannot use the folder ({0})")]
    Local(#[from] io::Error),
    #[error("budget spent")]
    Stopped,
}

impl From<StorageError> for NotRestored {
    fn from(error: StorageError) -> Self {
        if error == StorageError::Stopped { Self::Stopped } else { Self::Download(error) }
    }
}

/// Fills the new or empty folder `layout` for `--cache-from type=local`. After an error it has no index.
pub async fn restore(storage: &Storage, name: &LayersName, layout: &Path, room: Room, stop: &CancellationToken) -> Result<Restored, NotRestored> {
    fs::create_dir_all(layout).await?;
    if fs::read_dir(layout).await?.next_entry().await?.is_some() {
        return Err(NotRestored::NotEmpty);
    }
    fs::create_dir_all(blobs(layout)).await?;
    let unfinished = unfinished(&index(layout));
    storage.download(&ObjectName::layers_index(name), &unfinished, stop).await?.ok_or(NotRestored::Miss)?;

    let (mut seen, mut bytes) = (HashSet::new(), 0);
    let mut lists = vec![unfinished.clone()];
    while !lists.is_empty() {
        let mut found = Vec::new();
        for list in &lists {
            found.extend(named_in(&fs::read(list).await?)?);
        }
        found.retain(|blob| seen.insert(blob.digest.clone()));
        let size = found.iter().fold(0, |sum: u64, blob| sum.saturating_add(blob.size));
        bytes = size.saturating_add(bytes);
        if bytes > room.max_bytes {
            return Err(NotRestored::TooLarge(bytes));
        }
        let free = free_bytes(layout)?;
        if size.saturating_add(room.reserve) > free {
            return Err(NotRestored::NoRoom { bytes, free, reserve: room.reserve });
        }
        stream::iter(&found).map(|blob| fetch(storage, blob, layout, stop)).buffer_unordered(AT_ONCE).try_collect::<()>().await?;
        lists = found.iter().filter(|blob| blob.is_list).map(|blob| blob.path(layout)).collect();
    }
    fs::write(layout.join("oci-layout"), r#"{"imageLayoutVersion":"1.0.0"}"#).await?;
    fs::rename(unfinished, index(layout)).await?;
    Ok(Restored { blobs: seen.len(), bytes })
}

async fn fetch(storage: &Storage, blob: &Blob, layout: &Path, stop: &CancellationToken) -> Result<(), NotRestored> {
    let (file, short) = (blob.path(layout), || blob.digest.as_str()[..12].to_owned());
    match storage.download_known(&ObjectName::layer(&blob.digest), &unfinished(&file), &blob.stored(), stop).await {
        Ok(true) => Ok(fs::rename(unfinished(&file), file).await?),
        Ok(false) => Err(NotRestored::Missing(short())),
        Err(StorageError::Damaged) => Err(NotRestored::Damaged(short())),
        Err(error) => Err(error.into()),
    }
}

/// A file has its own name only when it is whole.
fn unfinished(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".part");
    name.into()
}

fn free_bytes(dir: &Path) -> io::Result<u64> {
    let disk = rustix::fs::statvfs(dir)?;
    Ok(disk.f_bavail.saturating_mul(disk.f_frsize))
}
