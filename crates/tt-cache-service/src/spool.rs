use std::{io, path::Path};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt;
use tt_cache_model::Digest;
use tt_cache_storage::Stored;

/// A complete upload in a private temporary file, which is deleted with this value. The checksum has to be known before the storage gets the
/// first byte, and an upload that a tool abandons must never reach it.
pub(crate) struct Spooled {
    file: NamedTempFile,
    stored: Stored,
}

pub(crate) enum SpoolError {
    TooLarge,
    /// The tool stopped sending.
    Incomplete,
    Disk(io::Error),
}

impl From<io::Error> for SpoolError {
    fn from(error: io::Error) -> Self {
        Self::Disk(error)
    }
}

impl Spooled {
    pub async fn receive<E>(dir: &Path, limit: u64, mut body: impl Stream<Item = Result<Bytes, E>> + Unpin) -> Result<Self, SpoolError> {
        let file = NamedTempFile::with_prefix_in("upload-", dir)?;
        let mut out = tokio::fs::File::from_std(file.reopen()?);
        let (mut size, mut hash) = (0, Sha256::new());
        while let Some(part) = body.next().await {
            let part = part.map_err(|_| SpoolError::Incomplete)?;
            size += part.len() as u64;
            if size > limit {
                return Err(SpoolError::TooLarge);
            }
            hash.update(&part);
            out.write_all(&part).await?;
        }
        out.flush().await?;
        Ok(Self { file, stored: Stored { size, digest: Some(Digest::from_bytes(hash.finalize().into())) } })
    }

    pub fn path(&self) -> &Path {
        self.file.path()
    }

    pub fn stored(&self) -> &Stored {
        &self.stored
    }
}
