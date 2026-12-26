use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
};

use rustix::fs::{FlockOperation, Mode, OFlags, flock, openat};
use serde::{Deserialize, Serialize};
use tt_cache_model::Digest;

use crate::{
    checkout::{Checkout, Task},
    dir::{Dir, Identity, Meta, split},
    error::Result,
};

const NAME: &str = "created.json";

/// The files in the checkout that tt-cache created: outputs of its builds, and those it copied there from the cache. It removes or replaces a file
/// only when that is listed here and still is the very same file. Everything else is the user's.
pub struct Ledger {
    files: BTreeMap<String, Entry>,
    is_changed: bool,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Entry {
    /// The task that made it, also when a task that reads it had it copied here.
    owner: String,
    #[serde(flatten)]
    id: Identity,
    #[serde(flatten)]
    content: Content,
}

/// The identity alone is not enough: a write through a memory map that was already open does not change the times.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
enum Content {
    #[serde(rename = "sha256")]
    File(String),
    /// What the link says.
    #[serde(rename = "link")]
    Link(String),
}

impl Ledger {
    /// Only one process at a time works with the list. What `work` changed is written down also when it fails halfway.
    pub fn open<T>(checkout: &Checkout, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let state = checkout.local("state")?;
        let _lock = lock(&state, "created.lock")?;
        // an entry that cannot be read is not ours any more: that file stays
        let files: BTreeMap<String, serde_json::Value> =
            state.read(NAME).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default();
        let files = files.into_iter().filter_map(|(path, entry)| Some((path, serde_json::from_value(entry).ok()?))).collect();
        let mut ledger = Self { files, is_changed: false };
        let result = work(&mut ledger);
        if ledger.is_changed {
            let text = serde_json::to_vec(&ledger.files).map_err(std::io::Error::from)?;
            state.replace(NAME, &text)?;
        }
        result
    }

    /// Listed, and nobody has written to it since, as far as the kernel knows.
    pub fn is_same(&self, path: &str, id: &Identity) -> bool {
        self.files.get(path).is_some_and(|entry| entry.id == *id && matches!(entry.content, Content::File(_)))
    }

    pub fn has_digest(&self, path: &str, digest: &Digest) -> bool {
        self.files.get(path).is_some_and(|entry| entry.content == Content::File(digest.to_string()))
    }

    /// Whether the file there is still exactly what tt-cache created. The bytes are read only when all else fits.
    pub fn is_ours(&self, path: &str, dir: &Dir, meta: &Meta) -> bool {
        meta.is_file() && self.is_same(path, &meta.id) && dir.checksum(split(path).1).is_ok_and(|digest| self.has_digest(path, &digest))
    }

    pub fn add(&mut self, path: &str, owner: &Task, id: Identity, digest: &Digest) {
        self.insert(path, Entry { owner: owner.to_string(), id, content: Content::File(digest.to_string()) });
    }

    /// Does nothing when there is no link.
    pub fn add_link(&mut self, path: &str, owner: &Task, root: &Dir) -> Result<()> {
        let (folder, name) = split(path);
        let Some(dir) = root.below(folder)? else { return Ok(()) };
        if let (Some(meta), Some(text)) = (dir.meta(name)?.filter(Meta::is_link), dir.link_text(name)) {
            self.insert(path, Entry { owner: owner.to_string(), id: meta.id, content: Content::Link(text) });
        }
        Ok(())
    }

    fn insert(&mut self, path: &str, entry: Entry) {
        self.files.insert(path.to_owned(), entry);
        self.is_changed = true;
    }

    pub fn forget(&mut self, path: &str) {
        self.is_changed |= self.files.remove(path).is_some();
    }

    /// The links that a build of this task made, and that are still as it made them.
    pub fn links_of(&self, owner: &Task, root: &Dir) -> BTreeSet<String> {
        let is_same = |path: &str, entry: &Entry| {
            let Content::Link(text) = &entry.content else { return None };
            let (folder, name) = split(path);
            let dir = root.below(folder).ok()??;
            Some(dir.meta(name).ok()??.id == entry.id && dir.link_text(name)? == *text)
        };
        self.of(owner).filter(|(path, entry)| is_same(path, entry) == Some(true)).map(|(path, _)| path.clone()).collect()
    }

    fn of(&self, owner: &Task) -> impl Iterator<Item = (&String, &Entry)> {
        let owner = owner.to_string();
        self.files.iter().filter(move |(_, entry)| entry.owner == owner)
    }

    pub fn paths_of(&self, owner: &Task) -> Vec<String> {
        self.of(owner).map(|(path, _)| path.clone()).collect()
    }

    pub fn is_foreign(&self, path: &str, owner: &Task) -> bool {
        self.files.get(path).is_some_and(|entry| entry.owner != owner.to_string())
    }

    /// The files of all other tasks.
    pub fn foreign(&self, owner: &Task) -> BTreeSet<String> {
        self.files.keys().filter(|path| self.is_foreign(path, owner)).cloned().collect()
    }
}

/// Held until the file is dropped. The file itself stays: a lock on a removed file is worth nothing. No program that is started here inherits it.
pub fn lock(dir: &Dir, name: &str) -> Result<File> {
    let file = openat(dir, name, OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::RUSR | Mode::WUSR)?;
    rustix::io::retry_on_intr(|| flock(&file, FlockOperation::LockExclusive))?;
    Ok(file.into())
}
