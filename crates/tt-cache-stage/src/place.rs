//! Puts files from artifacts at their real places in the checkout. It never replaces a file that tt-cache did not create.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::{
    artifact::{Artifact, Entry},
    checkout::{Checkout, Restore, Task},
    dir::{Dir, Meta, split, temporary},
    error::{Error, Result, stop},
    git, glob,
    ledger::Ledger,
    outputs::refuse_links,
};

/// Whether the file at this place is the one of the artifact already.
fn is_there(dir: &Dir, name: &str, meta: &Meta, entry: &Entry) -> bool {
    meta.is_file() && meta.id.size == entry.size && dir.checksum(name).is_ok_and(|digest| digest == entry.digest)
}

/// Copies a file to its place, and notes it as ours. `old` is ours too, or nothing. `false` when somebody else made a file there meanwhile.
fn put(artifact: &Artifact, path: &str, entry: &Entry, dir: &Dir, old: Option<&Meta>, ledger: &mut Ledger) -> Result<bool> {
    let (name, new) = (split(path).1, temporary(split(path).1));
    let (digest, _) = dir.write_new(&new, &mut artifact.file(path)?, entry.mode)?;
    let placed = if digest != entry.digest {
        Err(Error::Invalid(format!("{}: {path} changed while placing it", artifact.task)))
    } else if old.is_some() {
        dir.rename(&new, name).map(|()| true).map_err(Error::from)
    } else {
        // unlike a rename, this never replaces a file
        match dir.link(&new, name) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error.into()),
        }
    };
    let _ = dir.unlink(&new);
    if placed? {
        if let Some(meta) = dir.meta(name)?.filter(Meta::is_file) {
            ledger.add(path, &artifact.task, meta.id, &digest);
        }
        return Ok(true);
    }
    Ok(false)
}

/// Gives an in-place task the outputs that it reads, where it reads them. Returns these paths: they are not outputs of that task.
pub fn place(checkout: &Checkout, restores: &[Restore]) -> Result<BTreeSet<String>> {
    let (root, mut placed) = (checkout.open_root()?, BTreeSet::new());
    if restores.is_empty() {
        return Ok(placed);
    }
    Ledger::open(checkout, |ledger| {
        for restore in restores {
            let task = restore.task()?;
            let artifact = Artifact::open(checkout, &task)?;
            let files: BTreeMap<_, _> = artifact.load(true)?.into_iter().filter(|(path, _)| restore.wants(path)).collect();
            // the producer built in place: its links are there, and the copies of them are for others
            let links = ledger.links_of(&task, &root);
            let roots = glob::roots(checkout.project(&task.project)?.outputs(&task.name));
            roots.iter().try_for_each(|path| refuse_links(checkout, path, &links))?;
            git::refuse_owned(checkout, &roots)?;
            placed.extend(files.keys().cloned());
            let owned = git::owned(checkout, &files.keys().collect::<Vec<_>>())?;
            let mut folders = HashMap::new();
            for (path, entry) in files.iter().filter(|(path, _)| !links.contains(*path)) {
                let (folder, name) = split(path);
                if !folders.contains_key(folder) {
                    folders.insert(folder, root.below_or_new(folder, 0o755)?);
                }
                let dir = &folders[folder];
                let old = dir.meta(name)?;
                if old.is_some_and(|old| is_there(dir, name, &old, entry)) {
                    continue;
                }
                if old.is_some_and(|old| owned.contains(path) || !ledger.is_ours(path, dir, &old)) {
                    stop!(
                        Fatal,
                        "COLLISION {path}: exists with different content and tt-cache did not create it: left untouched (remove it, or let {task} \
                         rebuild it)"
                    );
                }
                if !put(&artifact, path, entry, dir, old.as_ref(), ledger)? {
                    stop!(Fatal, "COLLISION {path}: appeared while placing it: left untouched");
                }
            }
        }
        Ok(placed)
    })
}

#[derive(Default)]
pub struct Published {
    pub written: usize,
    pub same: usize,
    /// The path, and why it was left alone.
    pub collisions: Vec<(String, String)>,
}

/// Copies the outputs of these tasks to their real places, as far as that takes nothing from the user.
pub fn publish(checkout: &Checkout, tasks: &[Task]) -> Result<Published> {
    let (root, mut result) = (checkout.open_root()?, Published::default());
    Ledger::open(checkout, |ledger| {
        for task in tasks {
            let artifact = Artifact::open(checkout, task)?;
            let files = artifact.load(true)?;
            let tracked = git::tracked(checkout, &files.keys().collect::<Vec<_>>())?;
            for (path, entry) in &files {
                let mut collision = |why: &str| result.collisions.push((path.clone(), why.to_owned()));
                if tracked.contains(path) {
                    collision("git-tracked (owned) file");
                    continue;
                }
                let (folder, name) = split(path);
                let dir = match root.below_or_new(folder, 0o755) {
                    Ok(dir) => dir,
                    Err(error) => {
                        collision(&error.to_string());
                        continue;
                    }
                };
                let old = dir.meta(name)?;
                if old.is_some_and(|old| is_there(&dir, name, &old, entry)) {
                    result.same += 1;
                } else if old.is_some_and(|old| !ledger.is_ours(path, &dir, &old)) {
                    collision("exists with different content (or is not a plain file)");
                } else if put(&artifact, path, entry, &dir, old.as_ref(), ledger)? {
                    result.written += 1;
                } else {
                    collision("appeared while materializing");
                }
            }
        }
        Ok(())
    })?;
    Ok(result)
}
