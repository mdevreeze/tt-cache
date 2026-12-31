use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tt_cache_model::{ObjectName, PackageTool};
use tt_cache_storage::{Created, Storage, StorageError, Stored, Writer};

use crate::pack::{Whole, mentions, write, write_whole};

/// An archive that is ready to upload. Its file goes when this goes.
pub struct Packed {
    dir: TempDir,
    pub stored: Stored,
    pub took: Duration,
}

impl Packed {
    pub fn file(&self) -> PathBuf {
        self.dir.path().join(ARCHIVE)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Saved {
    New,
    /// Somebody else was first, with the same key.
    AlreadyThere,
}

#[derive(Debug, thiserror::Error)]
pub enum NotSaved {
    #[error("nothing in the store that belongs in the cache")]
    Empty,
    #[error("cannot pack the store ({0})")]
    Pack(#[from] io::Error),
    #[error("upload failed: {0}")]
    Upload(StorageError),
    #[error("save budget spent; nothing was uploaded")]
    Stopped,
}

const ARCHIVE: &str = "store.tar.zst";

pub async fn pack(store: &Path, tool: PackageTool, level: i32, stop: &CancellationToken) -> Result<Packed, NotSaved> {
    let store = store.to_owned();
    pack_with(stop, move |archive, stop| write(&store, tool, archive, level, stop)).await
}

/// All of the folder `dir`, or nothing.
pub async fn pack_whole(dir: &Path, whole: Whole, level: i32, stop: &CancellationToken) -> Result<Packed, NotSaved> {
    let dir = dir.to_owned();
    pack_with(stop, move |archive, stop| write_whole(&dir, &whole, archive, level, stop)).await
}

/// Whether the folder `dir` has `text` in a file or link.
pub async fn has_inside(dir: &Path, text: &str, stop: &CancellationToken) -> Result<bool, NotSaved> {
    let (dir, text, stop) = (dir.to_owned(), text.to_owned(), stop.clone());
    let found = tokio::task::spawn_blocking(move || mentions(&dir, text.as_bytes(), &stop)).await.map_err(|_| NotSaved::Stopped)?;
    Ok(found?)
}

async fn pack_with(
    stop: &CancellationToken,
    write: impl FnOnce(&Path, &CancellationToken) -> io::Result<Option<Stored>> + Send + 'static,
) -> Result<Packed, NotSaved> {
    let start = Instant::now();
    let dir = tempfile::Builder::new().prefix("tt-store.").tempdir()?;
    let (archive, token) = (dir.path().join(ARCHIVE), stop.clone());
    let result = tokio::task::spawn_blocking(move || write(&archive, &token)).await.map_err(|_| NotSaved::Stopped)?;
    if stop.is_cancelled() {
        return Err(NotSaved::Stopped);
    }
    Ok(Packed { dir, stored: result?.ok_or(NotSaved::Empty)?, took: start.elapsed() })
}

pub async fn save(storage: &Storage, writer: &Writer, name: &ObjectName, packed: &Packed, stop: &CancellationToken) -> Result<Saved, NotSaved> {
    match storage.create(writer, name, &packed.file(), &packed.stored, stop).await {
        Ok(Created::New) => Ok(Saved::New),
        Ok(Created::AlreadyThere) => Ok(Saved::AlreadyThere),
        Err(StorageError::Stopped) => Err(NotSaved::Stopped),
        Err(error) => Err(NotSaved::Upload(error)),
    }
}
