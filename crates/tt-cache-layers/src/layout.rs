use std::path::{Path, PathBuf};

use serde_json::Value;
use tt_cache_model::Digest;
use tt_cache_storage::Stored;

/// Blobs of these types name further blobs.
const LISTS: [&str; 4] = [
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not an image index or manifest that tt-cache can read")]
pub struct Unreadable;

/// A blob as an index or manifest names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Blob {
    pub digest: Digest,
    pub size: u64,
    pub is_list: bool,
}

impl Blob {
    /// What the storage must have under this name.
    pub fn stored(&self) -> Stored {
        Stored { size: self.size, digest: Some(self.digest.clone()) }
    }

    pub fn path(&self, layout: &Path) -> PathBuf {
        blobs(layout).join(self.digest.as_str())
    }

    fn read(entry: &Value) -> Option<Self> {
        let digest = Digest::parse(entry["digest"].as_str()?.strip_prefix("sha256:")?)?;
        let is_list = entry["mediaType"].as_str().is_some_and(|kind| LISTS.contains(&kind));
        Some(Self { digest, size: entry["size"].as_u64()?, is_list })
    }
}

/// Every blob that an index or manifest names.
pub(crate) fn named_in(list: &[u8]) -> Result<Vec<Blob>, Unreadable> {
    let list: Value = serde_json::from_slice(list).map_err(|_| Unreadable)?;
    let entries = |name: &str| list[name].as_array().into_iter().flatten();
    let config = list.get("config").filter(|config| !config.is_null());
    entries("manifests").chain(entries("layers")).chain(config).map(|entry| Blob::read(entry).ok_or(Unreadable)).collect()
}

pub(crate) fn blobs(layout: &Path) -> PathBuf {
    layout.join("blobs/sha256")
}

pub(crate) fn index(layout: &Path) -> PathBuf {
    layout.join("index.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_digest_cannot_name_another_file() {
        let list = |digest: &str| format!(r#"{{"layers":[{{"digest":"{digest}","size":1}}],"config":null}}"#);
        assert_eq!(named_in(list(&format!("sha256:{}", "a".repeat(64))).as_bytes()).unwrap().len(), 1);
        for bad in ["sha256:../../x", "sha512:aa", "", &format!("sha256:{}", "A".repeat(64))] {
            assert_eq!(named_in(list(bad).as_bytes()), Err(Unreadable), "{bad}");
        }
        assert_eq!(named_in(b"<html>"), Err(Unreadable));
    }
}
