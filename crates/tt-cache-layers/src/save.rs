use std::{collections::HashSet, io, path::Path, time::Duration};

use futures_util::{StreamExt, TryStreamExt, stream};
use sha2::{Digest as _, Sha256};
use tokio::{fs, time::sleep};
use tokio_util::sync::CancellationToken;
use tt_cache_model::{Digest, LayersName, ObjectName};
use tt_cache_storage::{Storage, StorageError, Stored, Writer};

use crate::{
    AT_ONCE,
    layout::{Blob, Unreadable, index, named_in},
};

/// R2 takes one write per second of an object, and another job may be storing the same layer.
const RETRIES: [Duration; 3] = [Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(4)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Saved {
    pub blobs: usize,
    pub bytes: u64,
    /// The others were in the shared cache already.
    pub uploaded_blobs: usize,
    pub uploaded_bytes: u64,
}

/// Why the shared cache still has the old index, or none.
#[derive(Debug, thiserror::Error)]
pub enum NotSaved {
    #[error("no index.json in the folder: nothing to save")]
    NoIndex,
    #[error("the cache is larger than allowed ({0} bytes): index not saved")]
    TooLarge(u64),
    #[error("local blob {0} is missing or truncated: index not saved")]
    Incomplete(String),
    #[error("upload failed: {0}")]
    Upload(StorageError),
    #[error("{0}: index not saved")]
    Unreadable(#[from] Unreadable),
    #[error("cannot read the folder ({0})")]
    Local(#[from] io::Error),
    #[error("budget spent")]
    Stopped,
}

impl From<StorageError> for NotSaved {
    fn from(error: StorageError) -> Self {
        if error == StorageError::Stopped { Self::Stopped } else { Self::Upload(error) }
    }
}

/// Uploads what `--cache-to type=local` wrote to `layout`.
pub async fn save(
    storage: &Storage,
    writer: &Writer,
    name: &LayersName,
    layout: &Path,
    max_bytes: u64,
    stop: &CancellationToken,
) -> Result<Saved, NotSaved> {
    let list = match fs::read(index(layout)).await {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(NotSaved::NoIndex),
        list => list?,
    };
    let blobs = all_blobs(&list, layout).await?;
    let bytes = blobs.iter().fold(0, |sum: u64, blob| sum.saturating_add(blob.size));
    if bytes > max_bytes {
        return Err(NotSaved::TooLarge(bytes));
    }
    let uploads = stream::iter(&blobs).map(|blob| upload(storage, writer, blob, layout, stop)).buffer_unordered(AT_ONCE);
    let uploaded: Vec<u64> = uploads.try_filter_map(async |size| Ok(size)).try_collect().await?;

    let stored = Stored { size: list.len() as u64, digest: Some(Digest::from_bytes(Sha256::digest(&list).into())) };
    let (name, file) = (ObjectName::layers_index(name), index(layout));
    patiently(stop, async || storage.put(writer, &name, &file, &stored).await).await?;
    Ok(Saved { blobs: blobs.len(), bytes, uploaded_blobs: uploaded.len(), uploaded_bytes: uploaded.iter().sum() })
}

/// Every blob that the index needs, each once and as large as it should be.
async fn all_blobs(list: &[u8], layout: &Path) -> Result<Vec<Blob>, NotSaved> {
    let (mut seen, mut blobs, mut open) = (HashSet::new(), Vec::new(), named_in(list)?);
    while let Some(blob) = open.pop() {
        if !seen.insert(blob.digest.clone()) {
            continue;
        }
        let file = blob.path(layout);
        if !fs::metadata(&file).await.is_ok_and(|found| found.is_file() && found.len() == blob.size) {
            return Err(NotSaved::Incomplete(blob.digest.as_str()[..12].to_owned()));
        }
        if blob.is_list {
            open.extend(named_in(&fs::read(file).await?)?);
        }
        blobs.push(blob);
    }
    Ok(blobs)
}

/// Returns the size of what had to be uploaded.
async fn upload(storage: &Storage, writer: &Writer, blob: &Blob, layout: &Path, stop: &CancellationToken) -> Result<Option<u64>, NotSaved> {
    let (name, file, stored) = (ObjectName::layer(&blob.digest), blob.path(layout), blob.stored());
    let found = stop.run_until_cancelled(storage.head(&name)).await.unwrap_or(Err(StorageError::Stopped))?;
    match found {
        Some(found) if found == stored => return Ok(None),
        // damaged, or from before blobs had a checksum
        Some(_) => patiently(stop, async || storage.put(writer, &name, &file, &stored).await).await?,
        None => patiently(stop, async || storage.create(writer, &name, &file, &stored, stop).await.map(|_| ())).await?,
    }
    Ok(Some(blob.size))
}

async fn patiently(stop: &CancellationToken, mut attempt: impl AsyncFnMut() -> Result<(), StorageError>) -> Result<(), StorageError> {
    let attempts = async {
        for wait in RETRIES {
            match attempt().await {
                Err(StorageError::Status(429)) => sleep(wait).await,
                result => return result,
            }
        }
        attempt().await
    };
    stop.run_until_cancelled(attempts).await.unwrap_or(Err(StorageError::Stopped))
}
