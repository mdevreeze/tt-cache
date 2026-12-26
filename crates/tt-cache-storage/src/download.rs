use std::{
    fs::File,
    io::{self, Read},
    ops::Range,
    path::Path,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};

use futures_util::future::try_join_all;
use reqwest::{
    Method, StatusCode,
    header::{IF_MATCH, RANGE},
};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use tt_cache_model::{Digest, ObjectName};

use crate::{
    Storage, StorageError, Stored,
    client::{Backend, Remote, etag, expect, lock},
    upload::{file_error, unless_stalled},
};

impl Storage {
    /// Fetches an object into the new file `to`, and checks it: after `Ok(Some(_))` the file is whole and matches its checksum. An object
    /// without a checksum is an error. `None` when there is no such object.
    pub async fn download(&self, name: &ObjectName, to: &Path, stop: &CancellationToken) -> Result<Option<Stored>, StorageError> {
        self.download_checked(name, to, None, stop).await
    }

    /// [`Storage::download`] for a caller who knows what the object must be, whatever the storage says about it. `false` when there is no
    /// such object.
    pub async fn download_known(&self, name: &ObjectName, to: &Path, known: &Stored, stop: &CancellationToken) -> Result<bool, StorageError> {
        Ok(self.download_checked(name, to, Some(known), stop).await?.is_some())
    }

    async fn download_checked(
        &self,
        name: &ObjectName,
        to: &Path,
        known: Option<&Stored>,
        stop: &CancellationToken,
    ) -> Result<Option<Stored>, StorageError> {
        let fetch = async {
            match &self.0 {
                Backend::Remote(remote) => remote.fetch(name, to, known).await,
                Backend::Memory(objects) => {
                    let Some((bytes, stored)) = lock(objects).get(name.as_str()).cloned() else {
                        return Ok(None);
                    };
                    let stored = expected(stored, known)?;
                    tokio::fs::write(to, bytes).await.map_err(file_error)?;
                    Ok(Some(stored))
                }
            }
        };
        let Some(stored) = stop.run_until_cancelled(fetch).await.unwrap_or(Err(StorageError::Stopped))? else {
            return Ok(None);
        };
        let (file, stop) = (to.to_owned(), stop.clone());
        let found = tokio::task::spawn_blocking(move || digest_of(&file, &stop)).await.map_err(|_| StorageError::Stopped)??;
        if stored.digest.as_ref() == Some(&found) { Ok(Some(stored)) } else { Err(StorageError::Damaged) }
    }
}

impl Remote {
    async fn fetch(&self, name: &ObjectName, to: &Path, known: Option<&Stored>) -> Result<Option<Stored>, StorageError> {
        let Some((stored, answer)) = self.lookup(Method::HEAD, name).await? else {
            return Ok(None);
        };
        let stored = expected(stored, known)?;
        // every part must be of the same object, also when somebody replaces it meanwhile
        let version = etag(&answer).ok_or(StorageError::Unusable("no ETag"))?;
        tokio::fs::File::create_new(to).await.map_err(file_error)?;
        let (whole, split) = (0..stored.size, self.limits.split);
        if stored.size < split.from_bytes || split.connections < 2 {
            self.fetch_range(name, to, version, whole, StatusCode::OK).await?;
        } else {
            let step = usize::try_from(stored.size.div_ceil(split.connections as u64)).unwrap_or(usize::MAX);
            let parts = whole.step_by(step).map(|start| start..(start + step as u64).min(stored.size));
            try_join_all(parts.map(|part| self.fetch_range(name, to, version, part, StatusCode::PARTIAL_CONTENT))).await?;
        }
        Ok(Some(stored))
    }

    async fn fetch_range(&self, name: &ObjectName, to: &Path, version: &str, range: Range<u64>, wanted: StatusCode) -> Result<(), StorageError> {
        let mut request = self.http.get(self.url(&Method::GET, Some(name), &[], &[])).header(IF_MATCH, version);
        if wanted == StatusCode::PARTIAL_CONTENT {
            request = request.header(RANGE, format!("bytes={}-{}", range.start, range.end - 1));
        }
        let moved = AtomicU64::new(0);
        unless_stalled(&self.limits, &moved, u64::MAX, async {
            let mut answer = request.send().await.map_err(|e| StorageError::transport(&e))?;
            expect(&answer, wanted)?;
            let mut file = tokio::fs::File::options().write(true).open(to).await.map_err(file_error)?;
            file.seek(io::SeekFrom::Start(range.start)).await.map_err(file_error)?;
            while let Some(part) = answer.chunk().await.map_err(|e| StorageError::transport(&e))? {
                file.write_all(&part).await.map_err(file_error)?;
                moved.fetch_add(part.len() as u64, Relaxed);
            }
            file.flush().await.map_err(file_error)
        })
        .await?;
        if moved.into_inner() == range.end - range.start { Ok(()) } else { Err(StorageError::Unreachable("connection lost")) }
    }
}

/// What the file must turn out to be. Asked before the first byte: an object of another size could fill the disk.
fn expected(stored: Stored, known: Option<&Stored>) -> Result<Stored, StorageError> {
    match known {
        Some(known) if known.size != stored.size => Err(StorageError::Damaged),
        Some(known) => Ok(known.clone()),
        None if stored.digest.is_none() => Err(StorageError::Unusable("no checksum to check it with")),
        None => Ok(stored),
    }
}

impl Stored {
    /// What the storage should know about a local file.
    pub fn of(file: &Path, stop: &CancellationToken) -> Result<Self, StorageError> {
        let size = std::fs::metadata(file).map_err(file_error)?.len();
        Ok(Self { size, digest: Some(digest_of(file, stop)?) })
    }
}

fn digest_of(file: &Path, stop: &CancellationToken) -> Result<Digest, StorageError> {
    let (mut file, mut hash, mut buffer) = (File::open(file).map_err(file_error)?, Sha256::new(), vec![0; 1 << 20]);
    loop {
        if stop.is_cancelled() {
            return Err(StorageError::Stopped);
        }
        match file.read(&mut buffer).map_err(file_error)? {
            0 => return Ok(Digest::from_bytes(hash.finalize().into())),
            size => hash.update(&buffer[..size]),
        }
    }
}
