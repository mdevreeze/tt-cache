use std::{fmt, str::FromStr};

use crate::{Digest, InvalidName};

/// A package manager whose store of downloaded packages is cached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PackageTool {
    Pnpm,
    Uv,
    Nuget,
}

impl PackageTool {
    pub const ALL: [Self; 3] = [Self::Pnpm, Self::Uv, Self::Nuget];

    pub fn name(self) -> &'static str {
        match self {
            Self::Pnpm => "pnpm",
            Self::Uv => "uv",
            Self::Nuget => "nuget",
        }
    }
}

impl fmt::Display for PackageTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for PackageTool {
    type Err = InvalidName;

    fn from_str(text: &str) -> Result<Self, InvalidName> {
        Self::ALL.into_iter().find(|tool| tool.name() == text).ok_or(InvalidName)
    }
}

/// Names one state of a package store: `<32 hex digits>-<system>-<processor>`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StoreKey(String);

impl StoreKey {
    /// `inputs` is the checksum of everything that decides what is in the store.
    pub fn new(inputs: &Digest, system: &str, processor: &str) -> Result<Self, InvalidName> {
        let plain = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        let valid = plain(system) && plain(processor);
        valid.then(|| Self(format!("{}-{system}-{processor}", &inputs.as_str()[..32]))).ok_or(InvalidName)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StoreKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
