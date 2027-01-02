use std::fmt;

use crate::{Digest, PackageTool, StoreKey};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a valid cache name")]
pub struct InvalidName;

/// Turborepo's hash of one task: 1 to 128 hex digits, kept as Turborepo wrote them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TurboHash(String);

impl TurboHash {
    pub fn parse(text: &str) -> Result<Self, InvalidName> {
        let valid = (1..=128).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit());
        valid.then(|| Self(text.to_owned())).ok_or(InvalidName)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TurboHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Names the layer cache of one image: letters, digits, `.`, `_` and `-`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LayersName(String);

impl LayersName {
    pub fn parse(text: &str) -> Result<Self, InvalidName> {
        let valid = (1..=200).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        valid.then(|| Self(text.to_owned())).ok_or(InvalidName)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LayersName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where an object lies in the container or bucket: `<kind>/<key>`. There is one constructor per kind of cache, so no caller can name another
/// tool's objects.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ObjectName(String);

impl ObjectName {
    pub fn turbo(hash: &TurboHash) -> Self {
        Self(format!("turbo/{hash}"))
    }

    pub fn store(tool: PackageTool, key: &StoreKey) -> Self {
        Self(format!("{tool}/{key}.tar.zst"))
    }

    /// The folder of one tool that mise installed.
    pub fn mise(key: &StoreKey) -> Self {
        Self(format!("mise/{key}.tar.zst"))
    }

    /// pnpm's note that it checked a lockfile. `key` is the checksum of the lockfile and of what else the check depends on.
    pub fn checked_lockfile(key: &Digest) -> Self {
        Self(format!("lockfiles/{key}.jsonl"))
    }

    /// The outputs of one C# compile. `key` is the checksum of its inputs.
    pub fn dotnet(key: &Digest) -> Self {
        Self(format!("dotnet/{key}.zip"))
    }

    /// The outputs of one Rust compile, in the folders that sccache makes. `key` is sccache's own.
    pub fn sccache(key: &Digest) -> Self {
        let key = key.to_string();
        let (a, b, c) = (&key[..1], &key[1..2], &key[2..3]);
        Self(format!("sccache/{a}/{b}/{c}/{key}"))
    }

    /// One blob of a Docker image, shared by every image that has it.
    pub fn layer(digest: &Digest) -> Self {
        Self(format!("buildkit/blobs/sha256/{digest}"))
    }

    /// Which blobs the cache of one image consists of.
    pub fn layers_index(name: &LayersName) -> Self {
        Self(format!("buildkit/index/{name}.json"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ObjectName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_key_cannot_leave_its_folder() {
        let inputs = Digest::from_bytes([0xab; 32]);
        let key = StoreKey::new(&inputs, "linux", "x86_64").unwrap();
        assert_eq!(ObjectName::store(PackageTool::Nuget, &key).as_str(), format!("nuget/{}-linux-x86_64.tar.zst", "ab".repeat(16)));
        for bad in ["", "../x", "Linux", "a/b", "a b"] {
            assert!(StoreKey::new(&inputs, bad, "x86_64").is_err() && StoreKey::new(&inputs, "linux", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_layer_cache_cannot_leave_its_folder() {
        assert_eq!(ObjectName::layers_index(&LayersName::parse("web-1.0_a").unwrap()).as_str(), "buildkit/index/web-1.0_a.json");
        for bad in ["", "a/b", "a b", "a?b", "é", &"a".repeat(201)] {
            assert_eq!(LayersName::parse(bad), Err(InvalidName), "{bad}");
        }
    }

    #[test]
    fn a_turbo_hash_cannot_leave_its_folder() {
        assert_eq!(ObjectName::turbo(&TurboHash::parse("00fFa1").unwrap()).as_str(), "turbo/00fFa1");
        for bad in ["", "../x", "a/b", "a?b", "xyz", "a b", "é", &"a".repeat(129)] {
            assert_eq!(TurboHash::parse(bad), Err(InvalidName), "{bad}");
        }
    }
}
